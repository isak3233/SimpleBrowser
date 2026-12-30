//! I/O-free Twitch line selection. Time is elapsed since a caller-owned epoch.

use std::collections::VecDeque;
use std::time::Duration;

use crate::ad_watcher::{Poll, PollError, retry_delay};
use crate::media_playlist::Content;

const MIN_OPEN_INTERVAL: Duration = Duration::from_secs(3);
const FRESH: Duration = Duration::from_secs(8);
const OPEN_TIMEOUT: Duration = Duration::from_secs(30);
const HISTORY: usize = 32;
/// A player starts about three segments behind the newest one, so the main line is only
/// clean when this many of its last segments are; otherwise the end of the ad would show.
const CLEAN_TAIL: usize = 4;

/// IDs are unique for the lifetime of a controller, including across Reset.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum Line {
    Main(u64),
    Backup(u64),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum State {
    Main,
    Finding,
    OnBackup(Line),
    Fallback(Line),
    Ended,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Command {
    OpenLine(Line),
    CloseLine(Line),
    SwitchTo(Line),
    ReturnToMain,
    /// Keep this line playing while waiting for recovery or another attempt.
    GiveUp(Line),
}

#[derive(Clone, Copy, Debug)]
pub enum Event {
    Tick,
    /// Timestamp of the observation on the same clock as handle().
    Observed {
        line: Line,
        at: Duration,
        poll: Poll,
    },
    /// Supply !paused && (visible || audible).
    Active(bool),
    /// A new channel or quality. Caller supplies its existing main line.
    Reset,
    /// The player could not show the line of the last SwitchTo; it still shows
    /// `shown`, which may be a line that has been closed since.
    SwitchFailed {
        shown: Line,
    },
}

#[derive(Clone, Copy, Debug)]
pub struct SwitchConfig {
    pub initial_clean_window: Duration,
    pub prepare_ahead: Duration,
    pub max_opens_per_break: u16,
}

impl Default for SwitchConfig {
    fn default() -> Self {
        Self {
            initial_clean_window: Duration::from_secs(5),
            prepare_ahead: Duration::from_secs(2),
            max_opens_per_break: 60,
        }
    }
}

#[derive(Clone, Copy, Default, Debug)]
pub struct Diagnostics {
    pub ad_breaks: u64,
    pub switches: u64,
    /// Playlist-based estimates; intervals with stale/unknown evidence are excluded.
    pub ad_avoided: Duration,
    pub ad_shown: Duration,
}

#[derive(Clone, Copy, Debug)]
struct Sample {
    at: Duration,
    content: Content,
}

impl Sample {
    fn until(self) -> Duration {
        self.at.saturating_add(FRESH)
    }
    fn fresh(self, now: Duration) -> Content {
        if now < self.until() {
            self.content
        } else {
            Content::Unknown
        }
    }
}

#[derive(Debug)]
struct Backup {
    id: Line,
    opened: Duration,
    sample: Option<Sample>,
    first_clean: Option<Duration>,
    clean_time: Duration,
    prepared: bool,
    measured: bool,
}

#[derive(Debug)]
pub struct AdSwitch {
    config: SwitchConfig,
    state: State,
    main: Line,
    playing: Line,
    next_id: u64,
    now: Duration,
    active_since: Option<Duration>,
    in_break: bool,
    main_sample: Option<Sample>,
    clean_polls: u8,
    opens: u16,
    next_open: Duration,
    failures: u32,
    clean_window: Duration,
    backups: Vec<Backup>,
    history: VecDeque<(Line, Duration)>,
    counters: Diagnostics,
}

impl AdSwitch {
    pub fn new(config: SwitchConfig) -> Self {
        let main = Line::Main(0);
        Self {
            config,
            state: State::Main,
            main,
            playing: main,
            next_id: 1,
            now: Duration::ZERO,
            active_since: Some(Duration::ZERO),
            in_break: false,
            main_sample: None,
            clean_polls: 0,
            opens: 0,
            next_open: Duration::ZERO,
            failures: 0,
            clean_window: config.initial_clean_window,
            backups: Vec::new(),
            history: VecDeque::new(),
            counters: Diagnostics::default(),
        }
    }

    pub fn main_line(&self) -> Line {
        self.main
    }
    pub fn playing(&self) -> Line {
        self.playing
    }
    pub fn state(&self) -> State {
        self.state
    }
    pub fn diagnostics(&self) -> Diagnostics {
        self.counters
    }
    pub fn clean_window(&self) -> Duration {
        self.clean_window
    }
    /// An ad break of the main line is going on.
    pub fn in_break(&self) -> bool {
        self.in_break
    }

    /// Recently closed lines (oldest first), then open lines. Durations accrue even in standby.
    pub fn backup_clean_times(&self) -> impl Iterator<Item = (Line, Duration)> + '_ {
        self.history
            .iter()
            .copied()
            .chain(self.backups.iter().map(|b| (b.id, b.clean_time)))
    }

    pub fn handle(&mut self, now: Duration, event: Event) -> Vec<Command> {
        let now = now.max(self.now);
        self.account(now);
        self.now = now;
        let mut out = Vec::new();
        match event {
            Event::Reset => {
                self.retire_backups(&mut out);
                self.main = Line::Main(self.take_id());
                self.playing = self.main;
                self.end_break();
                self.main_sample = None;
                self.clean_window = self.config.initial_clean_window;
            }
            Event::Active(active) => {
                if self.active_since.is_some() != active {
                    self.active_since = active.then_some(now);
                    self.clean_polls = 0;
                    self.main_sample = None;
                    self.retire_backups(&mut out);
                    if self.state != State::Ended {
                        self.state = State::Main;
                    }
                }
            }
            Event::SwitchFailed { shown } => self.switch_failed(shown, &mut out),
            Event::Observed { line, at, poll }
                if self.state != State::Ended
                    && self.active_since.is_some_and(|start| at >= start)
                    && at <= now =>
            {
                if line == self.main {
                    self.observe_main(at, poll, &mut out);
                } else if let Some(i) = self.backups.iter().position(|b| b.id == line) {
                    self.observe_backup(i, at, poll, &mut out);
                }
            }
            _ => {}
        }
        if self.in_break && self.active_since.is_some() && self.main_sample.is_some() {
            self.select(&mut out);
        }
        out
    }

    fn account(&mut self, now: Duration) {
        let main = self.main_sample;
        let playing = if self.playing == self.main {
            main
        } else {
            self.backups
                .iter()
                .find(|b| b.id == self.playing)
                .and_then(|b| b.sample)
        };
        if let Some(s) = playing {
            let until = now.min(s.until());
            if s.content == Content::Ad {
                self.counters.ad_shown = self
                    .counters
                    .ad_shown
                    .saturating_add(until.saturating_sub(self.now));
            } else if s.content == Content::Live
                && let Some(m) = main
                && m.content == Content::Ad
            {
                self.counters.ad_avoided = self
                    .counters
                    .ad_avoided
                    .saturating_add(until.min(m.until()).saturating_sub(self.now));
            }
        }
        for b in &mut self.backups {
            if let Some(s) = b.sample
                && s.content == Content::Live
            {
                b.clean_time = b
                    .clean_time
                    .saturating_add(now.min(s.until()).saturating_sub(self.now));
            }
        }
    }

    fn observe_main(&mut self, at: Duration, poll: Poll, out: &mut Vec<Command>) {
        if self.main_sample.is_some_and(|s| at <= s.at) {
            return;
        }
        let clean_tail = match poll {
            Poll::Playlist(report) => report.trailing_clean_segments >= CLEAN_TAIL,
            _ => false,
        };
        let content = match poll {
            Poll::Ended => {
                self.retire_backups(out);
                self.end_break();
                self.main_sample = None;
                self.state = State::Ended;
                return;
            }
            Poll::Failed(error) => {
                if self.in_break {
                    self.back_off(error);
                }
                Content::Unknown
            }
            Poll::Playlist(report) => report.edge,
        };
        let sample = Sample { at, content };
        if self.main_sample.is_some_and(|s| s.until() <= at) {
            self.clean_polls = 0;
        }
        self.main_sample = Some(sample);
        match sample.fresh(self.now) {
            Content::Ad if !self.in_break => {
                self.in_break = true;
                self.counters.ad_breaks += 1;
            }
            // The ad is still within reach of a new player: keep the backup.
            Content::Live if self.in_break && !clean_tail => {}
            Content::Live if self.in_break => {
                self.clean_polls += 1;
                if self.clean_polls == 2 {
                    self.retire_backups(out);
                    self.end_break();
                }
            }
            _ => {
                self.clean_polls = 0;
            }
        }
    }

    fn observe_backup(&mut self, i: usize, at: Duration, poll: Poll, out: &mut Vec<Command>) {
        let b = &mut self.backups[i];
        if at < b.opened || b.sample.is_some_and(|s| at <= s.at) {
            return;
        }
        let content = match poll {
            Poll::Playlist(r) => r.edge,
            _ => Content::Unknown,
        };
        b.sample = Some(Sample { at, content });
        if content == Content::Live {
            b.first_clean.get_or_insert(at);
        }
        if content == Content::Ad
            && !b.measured
            && let Some(start) = b.first_clean
        {
            // Smooth only completed clean windows. An indefinitely clean or closed
            // line is a censored observation and must not shorten the prediction.
            self.clean_window = self.clean_window / 2 + at.saturating_sub(start) / 2;
            b.measured = true;
        }
        let playing = b.id == self.playing;
        if let Poll::Failed(error) = poll {
            self.back_off(error);
        }
        if !playing && content != Content::Live {
            if matches!(poll, Poll::Playlist(_) | Poll::Ended) {
                self.back_off(PollError::InvalidPlaylist);
            }
            self.close(i, out);
        } else if playing && poll == Poll::Ended {
            let ready = self.ready();
            if let Some(id) = ready {
                self.switch(id, out);
            } else {
                self.return_to_main(out);
            }
            self.close(i, out);
        }
    }

    fn ready(&self) -> Option<Line> {
        self.backups
            .iter()
            .find(|b| {
                b.id != self.playing && b.sample.is_some_and(|s| s.fresh(self.now) == Content::Live)
            })
            .map(|b| b.id)
    }

    fn select(&mut self, out: &mut Vec<Command>) {
        // Reclaim a stalled open or an unresponsive standby without disturbing playback.
        if let Some(i) = self.backups.iter().position(|b| {
            b.id != self.playing
                && b.sample
                    .map_or(self.now.saturating_sub(b.opened) >= OPEN_TIMEOUT, |s| {
                        s.until() <= self.now
                    })
        }) {
            self.close(i, out);
            self.back_off(PollError::Network);
        }
        let current = self.backups.iter().position(|b| b.id == self.playing);
        let clean_backup = current.is_some_and(|i| {
            self.backups[i]
                .sample
                .is_some_and(|s| s.fresh(self.now) == Content::Live)
        });
        if !clean_backup && let Some(ready) = self.ready() {
            self.switch(ready, out);
            if let Some(i) = current {
                self.close(i, out);
            }
            return;
        }
        let standby = self.backups.iter().any(|b| b.id != self.playing);
        let can_open =
            self.now >= self.next_open && self.opens < self.config.max_opens_per_break && !standby;
        if clean_backup {
            self.state = State::OnBackup(self.playing);
            if let Some(b) = current.map(|i| &mut self.backups[i])
                && can_open
                && !b.prepared
                && self.now.saturating_sub(b.first_clean.unwrap_or(self.now))
                    >= self.clean_window.saturating_sub(self.config.prepare_ahead)
            {
                b.prepared = true;
                self.open(out);
            }
        } else if self.clean_polls > 0 {
            // Wait for main confirmation instead of buying a line on a likely break end.
        } else if can_open {
            self.open(out);
            self.state = State::Finding;
        } else if standby {
            self.state = State::Finding;
        } else if self.state != State::Fallback(self.playing) {
            self.state = State::Fallback(self.playing);
            out.push(Command::GiveUp(self.playing));
        }
    }

    fn open(&mut self, out: &mut Vec<Command>) {
        let id = Line::Backup(self.take_id());
        self.backups.push(Backup {
            id,
            opened: self.now,
            sample: None,
            first_clean: None,
            clean_time: Duration::ZERO,
            prepared: false,
            measured: false,
        });
        self.opens += 1;
        self.next_open = self.now.saturating_add(MIN_OPEN_INTERVAL);
        out.push(Command::OpenLine(id));
    }

    fn switch(&mut self, id: Line, out: &mut Vec<Command>) {
        out.push(Command::SwitchTo(id));
        self.playing = id;
        self.state = State::OnBackup(id);
        self.counters.switches += 1;
        self.failures = 0;
    }

    fn switch_failed(&mut self, shown: Line, out: &mut Vec<Command>) {
        if self.playing == shown || self.state == State::Ended {
            return;
        }
        if let Some(i) = self.backups.iter().position(|b| b.id == self.playing) {
            self.close(i, out);
        }
        self.playing = shown;
        self.counters.switches = self.counters.switches.saturating_sub(1);
        self.state = if self.in_break {
            State::Finding
        } else {
            State::Main
        };
        self.back_off(PollError::Network);
    }

    fn back_off(&mut self, error: PollError) {
        self.failures = self.failures.saturating_add(1);
        self.next_open = self
            .next_open
            .max(self.now.saturating_add(retry_delay(error, self.failures)));
    }

    fn close(&mut self, i: usize, out: &mut Vec<Command>) {
        let b = self.backups.swap_remove(i);
        if self.history.len() == HISTORY {
            self.history.pop_front();
        }
        self.history.push_back((b.id, b.clean_time));
        out.push(Command::CloseLine(b.id));
    }

    fn return_to_main(&mut self, out: &mut Vec<Command>) {
        if self.playing != self.main {
            out.push(Command::ReturnToMain);
            self.playing = self.main;
            self.counters.switches += 1;
        }
    }

    fn retire_backups(&mut self, out: &mut Vec<Command>) {
        self.return_to_main(out);
        while !self.backups.is_empty() {
            self.close(0, out);
        }
    }

    fn end_break(&mut self) {
        self.in_break = false;
        self.clean_polls = 0;
        self.opens = 0;
        self.failures = 0;
        self.state = State::Main;
    }

    fn take_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }
}
