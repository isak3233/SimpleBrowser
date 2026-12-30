//! Ad breaks on Twitch: runs `sb_twitch`'s line selection for every channel tab that plays and,
//! when it picks another line, hands the video over to a second mpv without a gap.
//!
//! Level-triggered: the selection says which line should be on screen, the tab remembers which
//! one the visible player has, and [`TwitchController::ads_step`] closes the difference. The
//! second player loads hidden below the visible one, is shown there once it has a picture, and
//! only then comes in front. A user action that loads a new main line resets all of it.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fs;
use std::io::Write as _;
use std::path::Path;
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use sb_twitch::ad_watcher::{Observation, PlaylistWatcher, Poll, PollError};
use sb_twitch::ads::{AdSwitch, Command, Event, Line, State, SwitchConfig};
use sb_twitch::hls_proxy::HlsAdProxy;
use sb_twitch::media_playlist::{Content, EdgeReport};
use sb_twitch::{TwitchClient, TwitchError};

use super::{TwitchController, TwitchStatus};
use crate::memory::app_data_dir;
use crate::player::{MpvPlayer, live_player_count, reap_teardowns};
use crate::twitch_account::AccountEvent;
use crate::twitch_util::match_preferred_quality;

/// A new line that has no picture after this long has failed.
const HANDOFF_TIMEOUT: Duration = Duration::from_secs(6);
/// How long the new player draws below the old one before it comes in front.
const COVER_TIME: Duration = Duration::from_millis(300);
/// How long the old, muted player stays below the new one.
const RETIRE_TIME: Duration = Duration::from_millis(300);
/// How long after parking to release free heap a second time, once background teardown settles.
const IDLE_SETTLE_RELEASE: Duration = Duration::from_secs(12);
/// How long an idle second player is kept for reuse after the last switch.
const IDLE_KEEP_TIME: Duration = Duration::from_secs(5 * 60);
const LOG_NAME: &str = "twitch-annonser.log";
const LOG_CAP: usize = 64 * 1024;
/// Where `twitch-ad-broken` points new lines: an address that never answers.
const DEAD_URL: &str = "https://10.255.255.1/none.m3u8";

/// A playlist watcher whose drop, which joins its thread, never runs on the UI thread.
struct Watcher(Option<PlaylistWatcher>);

impl Watcher {
    fn start(url: &str) -> Option<Self> {
        PlaylistWatcher::start(url).ok().map(|w| Self(Some(w)))
    }

    fn drain(&self, into: &mut Vec<(Line, Observation)>, line: Line) {
        if let Some(watcher) = &self.0 {
            into.extend(watcher.updates().try_iter().map(|o| (line, o)));
        }
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        if let Some(watcher) = self.0.take() {
            TwitchController::spawn_worker("sb-ad-stop", move || drop(watcher));
        }
    }
}

/// What the worker that opens a backup line comes back with.
enum Opened {
    Ready { url: String, watcher: Watcher },
    Failed(PollError),
}

/// A backup line. Its URL is never printed: nothing here implements `Debug`.
#[derive(Default)]
struct AdLine {
    opening: Option<Receiver<Opened>>,
    url: Option<String>,
    watcher: Option<Watcher>,
    first_poll: Option<Instant>,
}

struct Standby {
    line: Line,
    player: Rc<MpvPlayer>,
    since: Instant,
    /// Set once it has a picture and lies shown below the visible player.
    covered: Option<Instant>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct IdlePolicy {
    released_on_idle: bool,
    released_after_settle: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct IdleStep {
    release_heap: bool,
    drop_player: bool,
}

impl IdlePolicy {
    fn step(&mut self, elapsed: Duration, is_idle: bool) -> IdleStep {
        if elapsed >= IDLE_KEEP_TIME {
            return IdleStep {
                release_heap: false,
                drop_player: true,
            };
        }
        let mut release_heap = false;
        if is_idle && !self.released_on_idle {
            self.released_on_idle = true;
            release_heap = true;
        }
        if is_idle && elapsed >= IDLE_SETTLE_RELEASE && !self.released_after_settle {
            self.released_after_settle = true;
            release_heap = true;
        }
        IdleStep {
            release_heap,
            drop_player: false,
        }
    }
}

/// A retired player stopped and kept hidden so the next switch reuses its core.
struct IdlePlayer {
    player: Rc<MpvPlayer>,
    since: Instant,
    policy: IdlePolicy,
}

struct AdTab {
    switch: AdSwitch,
    epoch: Instant,
    main_url: String,
    main_watcher: Option<Watcher>,
    lines: HashMap<Line, AdLine>,
    /// The line the visible player has loaded.
    shown: Line,
    standby: Option<Standby>,
    retiring: Option<(Rc<MpvPlayer>, Instant)>,
    idle: Option<IdlePlayer>,
    break_since: Option<Instant>,
}

/// What a step leaves to do with players, outside every `RefCell` borrow.
enum Handoff {
    Keep,
    Start { line: Line, url: String },
    Swap,
    Failed(Line),
}

/// What the step needs to know about a channel tab with a stream.
struct Playing {
    tab_id: i32,
    login: String,
    quality_id: String,
    url: String,
    audio_only: bool,
    paused: bool,
    muted: bool,
}

/// Test hooks of the script: simulated ads on real streams.
#[derive(Clone, Copy, Default)]
struct Fake {
    main_ad_until: Option<Instant>,
    backup_clean: Option<Duration>,
    background_audible: bool,
    /// New lines never give a picture.
    broken_lines: bool,
}

impl Fake {
    /// `age` is how long the backup line has been polled.
    fn apply(self, poll: Poll, backup_age: Option<Duration>, now: Instant) -> Poll {
        let ad = match backup_age {
            None => self.main_ad_until.is_some_and(|until| now < until),
            Some(age) => self.backup_clean.is_some_and(|clean| age >= clean),
        };
        match poll {
            Poll::Playlist(_) if ad => Poll::Playlist(EdgeReport {
                edge: Content::Ad,
                clean_before_ad: Some(Duration::ZERO),
                trailing_clean_segments: 0,
            }),
            other => other,
        }
    }
}

/// Process-wide shared loopback HLS proxy (at most one tiny acceptor thread across all windows).
fn shared_proxy() -> Result<&'static HlsAdProxy, String> {
    use std::sync::OnceLock;
    static PROXY: OnceLock<Result<HlsAdProxy, String>> = OnceLock::new();
    PROXY.get_or_init(HlsAdProxy::start).as_ref().map_err(Clone::clone)
}

pub(super) struct AdState {
    enabled: Cell<bool>,
    tabs: RefCell<HashMap<i32, AdTab>>,
    routes: RefCell<HashMap<i32, String>>,
    route_urls: RefCell<HashMap<i32, String>>,
    fake: Cell<Fake>,
}

impl Default for AdState {
    fn default() -> Self {
        Self {
            enabled: Cell::new(true),
            tabs: RefCell::default(),
            routes: RefCell::default(),
            route_urls: RefCell::default(),
            fake: Cell::default(),
        }
    }
}

fn line_name(line: Line) -> String {
    match line {
        Line::Main(_) => "main".to_string(),
        Line::Backup(id) => format!("backup {id}"),
    }
}

fn poll_error(err: &TwitchError) -> PollError {
    match err {
        TwitchError::Protocol(message) if message.ends_with("HTTP 429") => PollError::RateLimited {
            retry_after: Duration::ZERO,
        },
        TwitchError::Network(_) => PollError::Network,
        _ => PollError::InvalidPlaylist,
    }
}

/// A new playback token and playlist URL, the same quality, and a watcher for it.
fn open_line(client: TwitchClient, login: String, quality_id: String) -> Receiver<Opened> {
    let (send, receive) = mpsc::channel();
    TwitchController::spawn_worker("sb-ad-line", move || {
        let opened = match client.playback(&login) {
            Ok(playback) => {
                if playback.identity.auth_rejected {
                    crate::app::post_account_event_from_bg(AccountEvent::WebAuthRejected);
                }
                match_preferred_quality(&playback.qualities, &quality_id)
                    .and_then(|q| {
                        Watcher::start(&q.url).map(|watcher| Opened::Ready {
                            url: q.url.clone(),
                            watcher,
                        })
                    })
                    .unwrap_or(Opened::Failed(PollError::InvalidPlaylist))
            }
            Err(err) => Opened::Failed(poll_error(&err)),
        };
        // Nobody listens any more: the watcher is dropped here.
        let _ = send.send(opened);
    });
    receive
}

/// The end of `text`, whole lines only, at most `max` bytes.
fn tail_lines(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let from = text.len() - max;
    // The newline before the first kept line may be the byte just ahead of the cut.
    match text.as_bytes()[from.saturating_sub(1)..]
        .iter()
        .position(|&b| b == b'\n')
    {
        Some(i) => &text[from.saturating_sub(1) + i + 1..],
        None => "",
    }
}

/// Appends `line`; a file that would pass `cap` bytes loses its oldest quarter first.
fn append_capped(path: &Path, line: &str, cap: usize) {
    let len = fs::metadata(path).map_or(0, |m| m.len() as usize);
    if len + line.len() <= cap {
        if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(path) {
            let _ = file.write_all(line.as_bytes());
        }
        return;
    }
    let old = fs::read(path).unwrap_or_default();
    let old = String::from_utf8_lossy(&old);
    let keep = tail_lines(&old, (cap - cap / 4).saturating_sub(line.len()));
    let _ = fs::write(path, format!("{keep}{line}"));
}

impl AdTab {
    fn new(main_url: String) -> Self {
        let switch = AdSwitch::new(SwitchConfig::default());
        Self {
            shown: switch.main_line(),
            switch,
            epoch: Instant::now(),
            main_url,
            main_watcher: None,
            lines: HashMap::new(),
            standby: None,
            retiring: None,
            idle: None,
            break_since: None,
        }
    }

    /// The visible player has the main line at `main_url` (again). Returns the players to drop.
    fn reset(&mut self, main_url: String, log: &mut Vec<String>) -> Vec<Rc<MpvPlayer>> {
        self.abandon_break("the stream was loaded again", log);
        let commands = self.switch.handle(self.epoch.elapsed(), Event::Reset);
        self.run(commands, None, log);
        self.note_break(log);
        self.lines.clear();
        self.main_watcher = None;
        self.main_url = main_url;
        self.shown = self.switch.main_line();
        self.drop_players()
    }

    fn drop_players(&mut self) -> Vec<Rc<MpvPlayer>> {
        let standby = self.standby.take().map(|s| s.player);
        let retiring = self.retiring.take().map(|r| r.0);
        let idle = self.idle.take().map(|i| i.player);
        standby.into_iter().chain(retiring).chain(idle).collect()
    }

    /// Stops and keeps `player` hidden for the next switch.
    fn park(&mut self, player: Rc<MpvPlayer>, dropped: &mut Vec<Rc<MpvPlayer>>) {
        player.park_standby();
        let prev = self.idle.replace(IdlePlayer {
            player,
            since: Instant::now(),
            policy: IdlePolicy::default(),
        });
        dropped.extend(prev.map(|i| i.player));
    }

    /// Carries out the selection's commands. Switching needs none: see the module comment.
    fn run(&mut self, commands: Vec<Command>, playing: Option<&Opener<'_>>, log: &mut Vec<String>) {
        for command in commands {
            match command {
                Command::OpenLine(line) => {
                    if let Some(opener) = playing {
                        let entry = AdLine {
                            opening: Some(opener.open()),
                            ..AdLine::default()
                        };
                        self.lines.insert(line, entry);
                    }
                }
                Command::CloseLine(line) => {
                    if self
                        .lines
                        .remove(&line)
                        .is_some_and(|l| l.first_poll.is_some())
                        && let Some((_, clean)) =
                            self.switch.backup_clean_times().find(|(id, _)| *id == line)
                    {
                        log.push(format!(
                            "{} closed, clean for {} s",
                            line_name(line),
                            clean.as_secs()
                        ));
                    }
                }
                Command::GiveUp(line) => {
                    log.push(format!("no clean line, {} plays on", line_name(line)));
                }
                Command::SwitchTo(_) | Command::ReturnToMain => {}
            }
        }
    }

    fn handle(&mut self, event: Event, opener: Option<&Opener<'_>>, log: &mut Vec<String>) {
        let commands = self.switch.handle(self.epoch.elapsed(), event);
        self.note_break(log);
        self.run(commands, opener, log);
    }

    fn note_break(&mut self, log: &mut Vec<String>) {
        match (self.switch.in_break(), self.break_since) {
            (true, None) => {
                self.break_since = Some(Instant::now());
                log.push("ad started".to_string());
            }
            (false, Some(since)) => {
                self.break_since = None;
                log.push(format!("ad ended after {} s", since.elapsed().as_secs()));
            }
            _ => {}
        }
    }

    /// Logs that an ad break was not seen to its end.
    fn abandon_break(&mut self, why: &str, log: &mut Vec<String>) {
        if let Some(since) = self.break_since.take() {
            log.push(format!(
                "ad break left after {} s: {why}",
                since.elapsed().as_secs()
            ));
        }
    }

    /// Reads the workers and lets the selection act on what they saw.
    fn observe(&mut self, opener: &Opener<'_>, fake: Fake, log: &mut Vec<String>) {
        self.handle(Event::Active(true), Some(opener), log);
        if self.main_watcher.is_none() && self.switch.state() != State::Ended {
            self.main_watcher = Watcher::start(&self.main_url);
        }

        let mut failed = Vec::new();
        for (&line, entry) in &mut self.lines {
            let Some(opening) = &entry.opening else {
                continue;
            };
            match opening.try_recv() {
                Ok(Opened::Ready { url, watcher }) => {
                    entry.url = Some(url);
                    entry.watcher = Some(watcher);
                    entry.opening = None;
                }
                Ok(Opened::Failed(error)) => failed.push((line, error)),
                Err(TryRecvError::Disconnected) => failed.push((line, PollError::Network)),
                Err(TryRecvError::Empty) => {}
            }
        }
        for (line, error) in failed {
            log.push(format!("{} could not be opened", line_name(line)));
            let at = self.epoch.elapsed();
            let poll = Poll::Failed(error);
            self.handle(Event::Observed { line, at, poll }, Some(opener), log);
        }

        let mut seen = Vec::new();
        let main = self.switch.main_line();
        if let Some(watcher) = &self.main_watcher {
            watcher.drain(&mut seen, main);
        }
        for (&line, entry) in &self.lines {
            if let Some(watcher) = &entry.watcher {
                watcher.drain(&mut seen, line);
            }
        }
        for (line, observation) in seen {
            let age = (line != main).then(|| {
                self.lines.get_mut(&line).map_or(Duration::ZERO, |l| {
                    observation
                        .at
                        .saturating_duration_since(*l.first_poll.get_or_insert(observation.at))
                })
            });
            let poll = fake.apply(observation.poll, age, observation.at);
            if line != main && matches!(poll, Poll::Failed(_)) {
                log.push(format!("{} failed", line_name(line)));
            }
            let at = observation.at.saturating_duration_since(self.epoch);
            self.handle(Event::Observed { line, at, poll }, Some(opener), log);
        }
        self.handle(Event::Tick, Some(opener), log);
    }

    fn url_of(&self, line: Line) -> Option<String> {
        if line == self.switch.main_line() {
            Some(self.main_url.clone())
        } else {
            self.lines.get(&line).and_then(|l| l.url.clone())
        }
    }

    /// The next thing to do for the player to show the selected line. `may_start` is false
    /// while another second player exists or is still being torn down.
    fn handoff(
        &mut self,
        current: &MpvPlayer,
        audio_only: bool,
        may_start: bool,
        dropped: &mut Vec<Rc<MpvPlayer>>,
        release_heap: &mut bool,
    ) -> Handoff {
        if let Some((_, since)) = &self.retiring
            && (since.elapsed() >= RETIRE_TIME || !current.is_shown())
            && let Some((old, _)) = self.retiring.take()
        {
            self.park(old, dropped);
        }
        let target = self.switch.playing();
        if self.standby.as_ref().is_some_and(|s| s.line != target)
            && let Some(standby) = self.standby.take()
        {
            self.park(standby.player, dropped);
        }
        if let Some(idle) = &mut self.idle {
            let is_idle = idle.player.is_idle();
            let step = idle.policy.step(idle.since.elapsed(), is_idle);
            if step.release_heap {
                *release_heap = true;
            }
            if step.drop_player {
                dropped.extend(self.idle.take().map(|i| i.player));
            }
        }
        let Some(standby) = &mut self.standby else {
            if target != self.shown
                && may_start
                && self.retiring.is_none()
                && let Some(url) = self.url_of(target)
            {
                return Handoff::Start { line: target, url };
            }
            return Handoff::Keep;
        };
        standby.player.follow(current);
        match standby.covered {
            Some(at) => {
                standby.player.show_below(current.is_shown());
                if at.elapsed() >= COVER_TIME {
                    return Handoff::Swap;
                }
            }
            None if standby.player.has_first_frame(audio_only) => {
                // Nothing to cover for a tab in the background.
                if !current.is_shown() {
                    return Handoff::Swap;
                }
                standby.player.show_below(true);
                standby.covered = Some(Instant::now());
            }
            None => {
                let state = standby.player.poll_state();
                if state.end_file_seen || standby.since.elapsed() >= HANDOFF_TIMEOUT {
                    return Handoff::Failed(standby.line);
                }
            }
        }
        Handoff::Keep
    }
}

/// What it takes to open a backup line for one tab.
struct Opener<'a> {
    client: &'a TwitchClient,
    playing: &'a Playing,
}

impl Opener<'_> {
    fn open(&self) -> Receiver<Opened> {
        open_line(
            self.client.clone(),
            self.playing.login.clone(),
            self.playing.quality_id.clone(),
        )
    }
}

/// The ad-switching state of one tab, on its way to another window.
pub(super) struct MovedAds {
    tab: Option<AdTab>,
    route: Option<(String, String)>,
    /// Script runs only: a simulated ad goes on in the new window.
    fake: Fake,
}

impl TwitchController {
    pub(super) fn ads_take(&self, tab_id: i32) -> MovedAds {
        let token = self.ads.routes.borrow_mut().remove(&tab_id);
        let url = self.ads.route_urls.borrow_mut().remove(&tab_id);
        MovedAds {
            tab: self.ads.tabs.borrow_mut().remove(&tab_id),
            route: token.zip(url),
            fake: self.ads.fake.get(),
        }
    }

    /// Moves the hidden players under `hwnd` and takes over the switch in progress.
    pub(super) fn ads_insert(&self, tab_id: i32, moved: MovedAds, hwnd: isize) {
        self.ads.fake.set(moved.fake);
        if let Some((token, url)) = moved.route {
            self.ads.routes.borrow_mut().insert(tab_id, token);
            self.ads.route_urls.borrow_mut().insert(tab_id, url);
        }
        let Some(tab) = moved.tab else {
            return;
        };
        let players = tab
            .retiring
            .iter()
            .map(|(player, _)| player)
            .chain(tab.standby.iter().map(|standby| &standby.player))
            .chain(tab.idle.iter().map(|idle| &idle.player));
        for player in players {
            if let Err(e) = player.reparent(hwnd) {
                crate::memory::log_ram_line(&format!("[twitch] {e}"));
            }
            let post = Rc::clone(&self.post_event);
            player.set_on_overlay_action(move |action| {
                post(super::TwitchEvent::Overlay(tab_id, action));
            });
        }
        self.ads.tabs.borrow_mut().insert(tab_id, tab);
    }

    /// Returns the URL `mpv` should load: the local ad-filtering HLS proxy route when
    /// Twitch ad blocking is enabled, or `main_url` directly otherwise.
    pub(super) fn ads_playback_url(
        &self,
        tab_id: i32,
        login: &str,
        quality_id: &str,
        main_url: &str,
    ) -> String {
        if !self.ads.enabled.get() || main_url.is_empty() {
            self.unregister_proxy_route(tab_id);
            return main_url.to_string();
        }
        let Some(client) = self.client.borrow().clone() else {
            return main_url.to_string();
        };
        let proxy = match shared_proxy() {
            Ok(proxy) => proxy,
            Err(err) => {
                crate::memory::log_ram_line(&format!("[twitch] {err}"));
                return main_url.to_string();
            }
        };
        let existing_token = self.ads.routes.borrow().get(&tab_id).cloned();
        if let Some(token) = existing_token {
            proxy.update_main(&token, quality_id.to_string(), main_url.to_string());
            if let Some(url) = self.ads.route_urls.borrow().get(&tab_id).cloned() {
                return url;
            }
        }
        let read_only = self.read_only;
        let log_sink = std::sync::Arc::new(move |entry: String| {
            if !read_only {
                write_ad_log_entry(&entry);
            }
        });
        let (token, url) = proxy.register(
            client,
            login.to_string(),
            quality_id.to_string(),
            main_url.to_string(),
            Some(log_sink),
        );
        self.ads.routes.borrow_mut().insert(tab_id, token);
        self.ads.route_urls.borrow_mut().insert(tab_id, url.clone());
        url
    }

    fn unregister_proxy_route(&self, tab_id: i32) {
        let token = self.ads.routes.borrow_mut().remove(&tab_id);
        self.ads.route_urls.borrow_mut().remove(&tab_id);
        if let (Some(token), Ok(proxy)) = (token, shared_proxy()) {
            proxy.unregister(&token);
        }
    }

    /// "Blockera reklam på Twitch". Off: no proxy/watcher and no extra traffic.
    pub fn set_block_ads(&self, on: bool) {
        let was_on = self.ads.enabled.replace(on);
        if was_on == on {
            return;
        }
        if !on {
            let route_ids: Vec<i32> = self.ads.routes.borrow().keys().copied().collect();
            for tab_id in &route_ids {
                self.unregister_proxy_route(*tab_id);
            }
            let tabs: Vec<(i32, AdTab)> = self.ads.tabs.borrow_mut().drain().collect();
            let had_tabs = !tabs.is_empty();
            let mut log = Vec::new();
            for (tab_id, mut tab) in tabs {
                tab.abandon_break("the setting was turned off", &mut log);
                if tab.shown != tab.switch.main_line() {
                    self.ads_load_main(tab_id, &tab.main_url);
                }
            }
            for tab_id in route_ids {
                let main_url = self
                    .channels
                    .borrow()
                    .get(&tab_id)
                    .filter(|c| c.status == TwitchStatus::Live)
                    .and_then(|c| c.current_quality().map(|q| q.url.clone()));
                if let Some(url) = main_url {
                    self.ads_load_main(tab_id, &url);
                }
            }
            if had_tabs {
                crate::player::release_memory_after_teardowns();
            }
            self.ads_log(&log);
            return;
        }
        // Turned back on: switch live tabs onto the local ad-filtering proxy.
        let live: Vec<(i32, String, String, String)> = self
            .channels
            .borrow()
            .iter()
            .filter(|(id, ch)| {
                ch.status == TwitchStatus::Live
                    && !ch.awaiting_play
                    && self.players.borrow().contains_key(*id)
            })
            .filter_map(|(&tab_id, ch)| {
                let q = ch.current_quality().filter(|q| !q.url.is_empty())?;
                Some((tab_id, ch.login.clone(), q.id.clone(), q.url.clone()))
            })
            .collect();
        for (tab_id, login, qid, url) in live {
            let play_url = self.ads_playback_url(tab_id, &login, &qid, &url);
            self.ads_load_main(tab_id, &play_url);
        }
    }

    /// Script: the main line reports an ad for `seconds` from now.
    pub fn fake_ad(&self, seconds: u64) {
        let mut fake = self.ads.fake.get();
        let until = Instant::now() + Duration::from_secs(seconds);
        fake.main_ad_until = Some(until);
        self.ads.fake.set(fake);
        if let Ok(proxy) = shared_proxy() {
            for token in self.ads.routes.borrow().values() {
                proxy.set_fake_ad(token, Some(until));
            }
        }
    }

    /// Script: every backup line reports an ad after `clean` seconds; `None` for never.
    pub fn fake_ad_backup(&self, clean: Option<u64>) {
        let mut fake = self.ads.fake.get();
        let dur = clean.map(Duration::from_secs);
        fake.backup_clean = dur;
        self.ads.fake.set(fake);
        if let Ok(proxy) = shared_proxy() {
            for token in self.ads.routes.borrow().values() {
                proxy.set_fake_backup_clean(token, dur);
            }
        }
    }

    /// Script: background tabs count as audible, which a muted test run otherwise never has.
    pub fn fake_ad_audible(&self, on: bool) {
        let mut fake = self.ads.fake.get();
        fake.background_audible = on;
        self.ads.fake.set(fake);
    }

    /// Script: new lines never give a picture.
    pub fn fake_ad_broken(&self, on: bool) {
        let mut fake = self.ads.fake.get();
        fake.broken_lines = on;
        self.ads.fake.set(fake);
    }

    /// Run by the 125 ms flush timer.
    pub(super) fn ads_step(&self) {
        if !self.ads.enabled.get() {
            return;
        }
        // Tabs handled by the local HLS ad-filtering proxy do not run a second mpv player.
        if !self.ads.routes.borrow().is_empty() {
            let live_ids: std::collections::HashSet<i32> = self
                .ads_playing()
                .into_iter()
                .map(|p| p.tab_id)
                .collect();
            let stale: Vec<i32> = self
                .ads
                .routes
                .borrow()
                .keys()
                .copied()
                .filter(|id| !live_ids.contains(id))
                .collect();
            for id in stale {
                self.unregister_proxy_route(id);
            }
            return;
        }
        let playing = self.ads_playing();
        let gone: Vec<AdTab> = {
            let mut tabs = self.ads.tabs.borrow_mut();
            let ids: Vec<i32> = tabs
                .keys()
                .copied()
                .filter(|id| !playing.iter().any(|p| p.tab_id == *id))
                .collect();
            ids.iter().filter_map(|id| tabs.remove(id)).collect()
        };
        drop(gone);
        if playing.is_empty() {
            return;
        }
        let Some(client) = self.client.borrow().clone() else {
            return;
        };
        let volume = self.current_settings().volume;
        for tab in &playing {
            self.ads_step_tab(&client, tab, volume);
        }
    }

    fn ads_playing(&self) -> Vec<Playing> {
        let players = self.players.borrow();
        self.channels
            .borrow()
            .iter()
            .filter(|(id, ch)| {
                ch.status == TwitchStatus::Live && !ch.awaiting_play && players.contains_key(*id)
            })
            .filter_map(|(&tab_id, ch)| {
                let quality = ch.current_quality().filter(|q| !q.url.is_empty())?;
                Some(Playing {
                    tab_id,
                    login: ch.login.clone(),
                    quality_id: quality.id.clone(),
                    url: quality.url.clone(),
                    audio_only: quality.audio_only,
                    paused: ch.paused,
                    muted: ch.muted,
                })
            })
            .collect()
    }

    fn ads_step_tab(&self, client: &TwitchClient, playing: &Playing, volume: f32) {
        let tab_id = playing.tab_id;
        let Some(current) = self.players.borrow().get(&tab_id).cloned() else {
            return;
        };
        let fake = self.ads.fake.get();
        let visible = self.active_tab_id.get() == Some(tab_id) && !current.window_minimized();
        let audible = !(self.env_muted || playing.muted || volume <= 0.001);
        let active = !playing.paused && (visible || audible || fake.background_audible);
        let others_switching = self
            .ads
            .tabs
            .borrow()
            .iter()
            .any(|(&id, t)| id != tab_id && (t.standby.is_some() || t.retiring.is_some()));

        let may_start = !others_switching && reap_teardowns() == 0;
        let mut log = Vec::new();
        let mut dropped = Vec::new();
        let mut release_heap = false;
        let mut restore_main = None;
        let handoff = {
            let mut tabs = self.ads.tabs.borrow_mut();
            let tab = tabs
                .entry(tab_id)
                .or_insert_with(|| AdTab::new(playing.url.clone()));
            if tab.main_url != playing.url {
                dropped.extend(tab.reset(playing.url.clone(), &mut log));
            }
            if active {
                let opener = Opener { client, playing };
                tab.observe(&opener, fake, &mut log);
                tab.handoff(
                    &current,
                    playing.audio_only,
                    may_start,
                    &mut dropped,
                    &mut release_heap,
                )
            } else {
                tab.handle(Event::Active(false), None, &mut log);
                tab.main_watcher = None;
                dropped.extend(tab.drop_players());
                // A paused player keeps its picture; resuming loads the main line.
                if !playing.paused && tab.shown != tab.switch.main_line() {
                    tab.shown = tab.switch.main_line();
                    restore_main = Some(tab.main_url.clone());
                    log.push("back to main, the tab is hidden and silent".to_string());
                }
                Handoff::Keep
            }
        };
        if !dropped.is_empty() {
            drop(dropped);
            crate::player::release_memory_after_teardowns();
        }
        if release_heap {
            crate::adblock::release_free_heap_memory();
        }
        if let Some(url) = restore_main {
            self.ads_load_main(tab_id, &url);
        }
        match handoff {
            Handoff::Keep => {}
            Handoff::Start { line, url } => self.ads_start(tab_id, line, &url, &current, volume),
            Handoff::Swap => self.ads_swap(tab_id, current, volume, &mut log),
            Handoff::Failed(line) => self.ads_failed(tab_id, line, &mut log),
        }
        self.ads_log(&log);
    }

    /// Loads the second player, hidden and muted, reusing the tab's kept idle core when present.
    fn ads_start(&self, tab_id: i32, line: Line, url: &str, current: &MpvPlayer, volume: f32) {
        let url = if self.ads.fake.get().broken_lines {
            DEAD_URL
        } else {
            url
        };
        let reused = self
            .ads
            .tabs
            .borrow_mut()
            .get_mut(&tab_id)
            .and_then(|t| t.idle.take())
            .map(|i| i.player);
        let player = match reused {
            Some(player) => {
                player.prepare_standby(current);
                let post = Rc::clone(&self.post_event);
                player.set_on_overlay_action(move |action| {
                    post(super::TwitchEvent::Overlay(tab_id, action));
                });
                let _ = player.set_volume(volume);
                match player.load_standby(url) {
                    Ok(()) => Ok(player),
                    Err(e) => Err((Some(player), e)),
                }
            }
            None => MpvPlayer::new_standby(current, &self.mpv_opts)
                .and_then(|player| {
                    let post = Rc::clone(&self.post_event);
                    player.set_on_overlay_action(move |action| {
                        post(super::TwitchEvent::Overlay(tab_id, action));
                    });
                    let _ = player.set_volume(volume);
                    player.load_standby(url)?;
                    Ok(Rc::new(player))
                })
                .map_err(|e| (None, e)),
        };
        let mut tabs = self.ads.tabs.borrow_mut();
        let Some(tab) = tabs.get_mut(&tab_id) else {
            drop(tabs);
            drop(player);
            return;
        };
        match player {
            Ok(player) => {
                tab.standby = Some(Standby {
                    line,
                    player,
                    since: Instant::now(),
                    covered: None,
                });
            }
            Err((failed_reused, _)) => {
                let mut dropped = Vec::new();
                if let Some(p) = failed_reused {
                    tab.park(p, &mut dropped);
                }
                drop(tabs);
                drop(dropped);
                let mut log = Vec::new();
                self.ads_failed(tab_id, line, &mut log);
                self.ads_log(&log);
            }
        }
    }

    /// The second player takes the first one's place, sound and overlay.
    fn ads_swap(&self, tab_id: i32, old: Rc<MpvPlayer>, volume: f32, log: &mut Vec<String>) {
        let Some(standby) = self
            .ads
            .tabs
            .borrow_mut()
            .get_mut(&tab_id)
            .and_then(|t| t.standby.take())
        else {
            return;
        };
        let new = standby.player;
        let (muted, video) = {
            let mut channels = self.channels.borrow_mut();
            let Some(ch) = channels.get_mut(&tab_id) else {
                return;
            };
            // Whatever the old line's trouble was, it is not the new one's.
            ch.mpv_loaded_at = Some(Instant::now());
            ch.mpv_healthy_since = None;
            ch.mpv_stalled_since = None;
            ch.retry.next_retry_at = None;
            if !ch.retry.checking_offline {
                ch.fetch_started = None;
            }
            (self.env_muted || ch.muted, ch.vid_enabled)
        };
        let _ = new.set_volume(volume);
        // A background tab whose video track is off keeps it off.
        if !video {
            let _ = new.set_video_enabled(false);
        }
        new.take_over_from(&old);
        // In this order: never two voices.
        let _ = old.set_mute(true);
        let _ = new.set_mute(muted);
        self.players.borrow_mut().insert(tab_id, new);
        if let Some(tab) = self.ads.tabs.borrow_mut().get_mut(&tab_id) {
            tab.shown = standby.line;
            tab.retiring = Some((old, Instant::now()));
            log.push(format!(
                "switched to {} after {} ms",
                line_name(standby.line),
                standby.since.elapsed().as_millis()
            ));
        }
        self.sync_overlay(tab_id);
    }

    /// The line gave no picture: park the standby core and tell the selection.
    fn ads_failed(&self, tab_id: i32, line: Line, log: &mut Vec<String>) {
        let mut dropped = Vec::new();
        let mut restore_main = None;
        if let Some(tab) = self.ads.tabs.borrow_mut().get_mut(&tab_id) {
            if let Some(standby) = tab.standby.take() {
                tab.park(standby.player, &mut dropped);
            }
            log.push(format!("{} gave no picture", line_name(line)));
            if line == tab.switch.main_line() {
                // Back to main the plain way, in the player that is there.
                tab.shown = line;
                restore_main = Some(tab.main_url.clone());
            } else {
                let shown = tab.shown;
                tab.handle(Event::SwitchFailed { shown }, None, log);
            }
        }
        if !dropped.is_empty() {
            drop(dropped);
            crate::player::release_memory_after_teardowns();
        }
        if let Some(url) = restore_main {
            self.ads_load_main(tab_id, &url);
        }
    }

    fn ads_load_main(&self, tab_id: i32, url: &str) {
        let player = self.players.borrow().get(&tab_id).cloned();
        if let Some(player) = player {
            let _ = player.load_url(url);
        }
        if let Some(ch) = self.channels.borrow_mut().get_mut(&tab_id) {
            ch.mpv_loaded_at = Some(Instant::now());
            ch.mpv_stalled_since = None;
        }
    }

    /// Resuming has loaded the main line again, the same one: a switch under way is called
    /// off, and an ad break goes on where it was.
    pub(super) fn ads_resumed(&self, tab_id: i32) {
        let mut dropped = Vec::new();
        if let Some(tab) = self.ads.tabs.borrow_mut().get_mut(&tab_id) {
            dropped = tab.drop_players();
            tab.shown = tab.switch.main_line();
        }
        if !dropped.is_empty() {
            drop(dropped);
            crate::player::release_memory_after_teardowns();
        }
    }

    /// The visible player has just been given a new main line (start, retry, reload, quality):
    /// a switch under way is called off and the selection starts over.
    pub(super) fn ads_main_loaded(&self, tab_id: i32) {
        let url = self
            .channels
            .borrow()
            .get(&tab_id)
            .and_then(|ch| ch.current_quality().map(|q| q.url.clone()));
        let mut log = Vec::new();
        let dropped = match (url, self.ads.tabs.borrow_mut().get_mut(&tab_id)) {
            (Some(url), Some(tab)) => tab.reset(url, &mut log),
            _ => Vec::new(),
        };
        if !dropped.is_empty() {
            drop(dropped);
            crate::player::release_memory_after_teardowns();
        }
        self.ads_log(&log);
    }

    /// The tab's player is going away: so does everything of its ad switching.
    pub(super) fn ads_drop(&self, tab_id: i32) {
        self.unregister_proxy_route(tab_id);
        let tab = self.ads.tabs.borrow_mut().remove(&tab_id);
        if let Some(mut tab) = tab {
            let mut log = Vec::new();
            tab.abandon_break("tab closed, channel changed or stream ended", &mut log);
            self.ads_log(&log);
        }
    }

    pub(super) fn ads_clear(&self) {
        let route_ids: Vec<i32> = self.ads.routes.borrow().keys().copied().collect();
        for tab_id in route_ids {
            self.unregister_proxy_route(tab_id);
        }
        let tabs: Vec<AdTab> = self.ads.tabs.borrow_mut().drain().map(|(_, t)| t).collect();
        drop(tabs);
    }

    /// The visible player was moved, shown or hidden: the others go along at once.
    pub(super) fn ads_follow(&self, tab_id: i32) {
        let Some(current) = self.players.borrow().get(&tab_id).cloned() else {
            return;
        };
        let mut dropped = Vec::new();
        if let Some(tab) = self.ads.tabs.borrow_mut().get_mut(&tab_id) {
            if let Some(standby) = &tab.standby {
                standby.player.follow(&current);
                standby
                    .player
                    .show_below(standby.covered.is_some() && current.is_shown());
            }
            // Below a hidden player it would be the one seen.
            if !current.is_shown()
                && let Some((old, _)) = tab.retiring.take()
            {
                tab.park(old, &mut dropped);
            }
        }
        if !dropped.is_empty() {
            drop(dropped);
            crate::player::release_memory_after_teardowns();
        }
    }

    /// A second player is loading: the stall and retry logic waits for it.
    pub(super) fn ads_switching(&self, tab_id: i32) -> bool {
        self.ads
            .tabs
            .borrow()
            .get(&tab_id)
            .is_some_and(|t| t.standby.is_some())
    }

    pub(super) fn ads_dump(&self, tab_id: i32, val: &mut serde_json::Value) {
        val["mpv_players"] = serde_json::json!(live_player_count());
        let enabled = self.ads.enabled.get();
        if let Some(token) = self.ads.routes.borrow().get(&tab_id).cloned()
            && let Ok(proxy) = shared_proxy()
            && let Some(d) = proxy.diagnostics(&token)
        {
            val["ads"] = serde_json::json!({
                "enabled": enabled,
                "mode": "hls_proxy",
                "proxy_active": true,
                "in_break": d.in_break,
                "active_profile": d.active_profile,
                "ad_breaks": d.ad_breaks,
                "switches": d.switches,
                "backup_opens": d.backup_opens,
                "ad_segments_stripped": d.ad_segments_stripped,
                "fallback_active": d.fallback_active,
            });
            return;
        }
        let tabs = self.ads.tabs.borrow();
        let Some(tab) = tabs.get(&tab_id) else {
            val["ads"] = serde_json::json!({ "enabled": enabled });
            return;
        };
        let d = tab.switch.diagnostics();
        let state = match tab.switch.state() {
            State::Main => "main",
            State::Finding => "finding",
            State::OnBackup(_) => "backup",
            State::Fallback(_) => "fallback",
            State::Ended => "ended",
        };
        val["ads"] = serde_json::json!({
            "enabled": enabled,
            "state": state,
            "watching": tab.main_watcher.is_some(),
            "in_break": tab.switch.in_break(),
            "shown_line": line_name(tab.shown),
            "switching": tab.standby.is_some(),
            "idle_player": tab.idle.is_some(),
            "open_lines": tab.lines.len(),
            "ad_breaks": d.ad_breaks,
            "switches": d.switches,
            "ad_avoided_s": d.ad_avoided.as_secs(),
            "ad_shown_s": d.ad_shown.as_secs(),
            "backup_clean_s": tab
                .switch
                .backup_clean_times()
                .map(|(_, clean)| clean.as_secs())
                .collect::<Vec<_>>(),
        });
    }

    /// The local log: times, lines by number and seconds. No channel, URL or account.
    fn ads_log(&self, entries: &[String]) {
        if self.read_only || entries.is_empty() {
            return;
        }
        for entry in entries {
            write_ad_log_entry(entry);
        }
    }
}

fn write_ad_log_entry(entry: &str) {
    let now = crate::app::now_unix_secs() + crate::app::local_utc_offset_secs();
    let (year, month, day) = crate::app::civil_from_days(now.div_euclid(86_400));
    let secs = now.rem_euclid(86_400);
    let path = app_data_dir().join(LOG_NAME);
    let line = format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02} {entry}\n",
        secs / 3600,
        secs / 60 % 60,
        secs % 60
    );
    append_capped(&path, &line, LOG_CAP);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tail_keeps_whole_lines_only() {
        let text = "one\ntwo\nthree\n";
        assert_eq!(tail_lines(text, 100), text);
        assert_eq!(tail_lines(text, 10), "two\nthree\n");
        assert_eq!(tail_lines(text, 9), "three\n");
        assert_eq!(tail_lines(text, 3), "");
        // A cut inside a multi-byte character must not panic.
        assert_eq!(tail_lines("åäö\nx\n", 5), "x\n");
    }

    #[test]
    fn the_log_stays_below_its_cap_and_loses_the_oldest_lines() {
        let path = std::env::temp_dir().join(format!("sb-adlog-{}.log", std::process::id()));
        let _ = fs::remove_file(&path);
        for i in 0..200 {
            append_capped(&path, &format!("entry {i:03}\n"), 400);
            assert!(fs::metadata(&path).unwrap().len() <= 400);
        }
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.ends_with("entry 199\n"));
        assert!(!text.contains("entry 000"));
        assert!(
            text.lines()
                .all(|l| l.len() == 9 && l.starts_with("entry "))
        );
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn simulated_ads_hit_the_main_line_for_a_while_and_backups_after_a_while() {
        let live = Poll::Playlist(EdgeReport {
            edge: Content::Live,
            clean_before_ad: None,
            trailing_clean_segments: 3,
        });
        let now = Instant::now();
        let fake = Fake {
            main_ad_until: Some(now + Duration::from_secs(20)),
            backup_clean: Some(Duration::from_secs(5)),
            background_audible: false,
            broken_lines: false,
        };
        let is_ad = |poll| matches!(poll, Poll::Playlist(r) if r.edge == Content::Ad);
        assert!(is_ad(fake.apply(live, None, now)));
        assert!(!is_ad(fake.apply(
            live,
            None,
            now + Duration::from_secs(20)
        )));
        assert!(!is_ad(fake.apply(live, Some(Duration::from_secs(4)), now)));
        assert!(is_ad(fake.apply(live, Some(Duration::from_secs(5)), now)));
        assert_eq!(fake.apply(Poll::Ended, None, now), Poll::Ended);
        assert_eq!(Fake::default().apply(live, None, now), live);
    }

    #[test]
    fn idle_policy_releases_heap_at_idle_and_settle_then_drops_after_keep_time() {
        let mut p = IdlePolicy::default();
        // Still stopping: do nothing.
        assert_eq!(
            p.step(Duration::from_millis(100), false),
            IdleStep {
                release_heap: false,
                drop_player: false,
            }
        );
        // Becomes idle: release heap once.
        assert_eq!(
            p.step(Duration::from_millis(250), true),
            IdleStep {
                release_heap: true,
                drop_player: false,
            }
        );
        // Subsequent ticks before settle: no repeat release.
        assert_eq!(
            p.step(Duration::from_secs(5), true),
            IdleStep {
                release_heap: false,
                drop_player: false,
            }
        );
        // Settle point reached: release heap once more.
        assert_eq!(
            p.step(IDLE_SETTLE_RELEASE, true),
            IdleStep {
                release_heap: true,
                drop_player: false,
            }
        );
        // After settle and before keep limit: quiet.
        assert_eq!(
            p.step(IDLE_KEEP_TIME - Duration::from_secs(1), true),
            IdleStep {
                release_heap: false,
                drop_player: false,
            }
        );
        // Keep limit reached: drop the idle core.
        assert_eq!(
            p.step(IDLE_KEEP_TIME, true),
            IdleStep {
                release_heap: false,
                drop_player: true,
            }
        );
    }
}
