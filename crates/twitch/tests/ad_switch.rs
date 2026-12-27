use std::collections::BTreeMap;
use std::time::Duration;

use sb_twitch::ad_watcher::{Poll, PollError};
use sb_twitch::ads::{AdSwitch, Command, Event, Line, State, SwitchConfig};
use sb_twitch::media_playlist::{Content, EdgeReport};

fn sec(n: u64) -> Duration {
    Duration::from_secs(n)
}
fn edge(content: Content) -> Poll {
    Poll::Playlist(EdgeReport {
        edge: content,
        clean_before_ad: (content == Content::Ad).then_some(Duration::ZERO),
        trailing_clean_segments: if content == Content::Live { 14 } else { 0 },
    })
}

/// A mock player and line opener. Check each command against the resources the
/// player actually has, including the order of handoff and release.
struct Player {
    machine: AdSwitch,
    playing: Line,
    // Backup id -> (opened, latest response).
    open: BTreeMap<u64, (u64, Option<(u64, Poll)>)>,
    opens: Vec<u64>,
    switches: Vec<(u64, Line)>,
    fallbacks: usize,
    cap: usize,
}

impl Player {
    fn new(config: SwitchConfig) -> Self {
        let machine = AdSwitch::new(config);
        Self {
            playing: machine.main_line(),
            machine,
            open: BTreeMap::new(),
            opens: vec![],
            switches: vec![],
            fallbacks: 0,
            cap: config.max_opens_per_break.into(),
        }
    }

    fn event(&mut self, now: u64, event: Event) {
        if let Event::Observed {
            line: Line::Backup(id),
            at,
            poll,
        } = event
            && let Some((_, last)) = self.open.get_mut(&id)
            && last.is_none_or(|(t, _)| t < at.as_secs())
        {
            *last = Some((at.as_secs(), poll));
        }
        for cmd in self.machine.handle(sec(now), event) {
            match cmd {
                Command::OpenLine(Line::Backup(id)) => {
                    assert!(self.opens.last().is_none_or(|last| now - last >= 3));
                    self.opens.push(now);
                    assert!(self.opens.len() <= self.cap);
                    assert!(self.open.insert(id, (now, None)).is_none());
                    assert!(self.open.len() <= 2);
                }
                Command::SwitchTo(line @ Line::Backup(id)) => {
                    let (at, poll) = self.open[&id].1.unwrap();
                    assert!(now - at < 8);
                    assert_eq!(poll, edge(Content::Live));
                    self.playing = line;
                    self.switches.push((now, line));
                }
                Command::ReturnToMain => {
                    self.playing = self.machine.main_line();
                    self.switches.push((now, self.playing));
                }
                Command::CloseLine(line @ Line::Backup(id)) => {
                    assert_ne!(self.playing, line);
                    assert!(self.open.remove(&id).is_some());
                }
                Command::GiveUp(line) => {
                    assert_eq!(line, self.playing);
                    self.fallbacks += 1;
                }
                _ => panic!("unexpected main line operation"),
            }
        }
        if matches!(event, Event::Reset) {
            self.playing = self.machine.main_line();
        }
        assert_eq!(self.playing, self.machine.playing());
        if let Line::Backup(id) = self.playing {
            assert!(self.open.contains_key(&id));
        }
    }

    fn poll(&mut self, t: u64, line: Line, poll: Poll) {
        self.event(
            t,
            Event::Observed {
                line,
                at: sec(t),
                poll,
            },
        );
    }

    fn run(&mut self, ad_seconds: u64, backup: impl Fn(u64) -> Poll) {
        let main = self.machine.main_line();
        for t in 0..=ad_seconds + 1 {
            self.poll(
                t,
                main,
                edge(if t < ad_seconds {
                    Content::Ad
                } else {
                    Content::Live
                }),
            );
            let lines: Vec<_> = self
                .open
                .iter()
                .map(|(&id, &(born, _))| (id, born))
                .collect();
            for (id, born) in lines {
                self.poll(t, Line::Backup(id), backup(t - born));
            }
            self.event(t, Event::Tick);
        }
        assert_eq!(self.machine.state(), State::Main);
        assert!(self.open.is_empty());
        assert_eq!(self.machine.diagnostics().ad_breaks, 1);
        assert_eq!(
            self.machine.diagnostics().switches as usize,
            self.switches.len()
        );
    }
}

#[test]
fn five_second_lines_prepare_before_ad_then_reuse_main() {
    let mut p = Player::new(SwitchConfig::default());
    p.run(19, |age| {
        edge(if age < 5 { Content::Live } else { Content::Ad })
    });
    assert_eq!(&p.opens[..2], &[0, 3]);
    assert_eq!(p.switches[1].0, 5);
    assert_eq!(p.switches.last(), Some(&(20, p.machine.main_line())));
    assert_eq!(p.machine.diagnostics().ad_avoided, sec(19));
    assert_eq!(p.machine.diagnostics().ad_shown, sec(0));
    assert_eq!(p.machine.backup_clean_times().next().unwrap().1, sec(5));
}

#[test]
fn indefinite_clean_line_is_kept_with_one_standby() {
    let mut p = Player::new(SwitchConfig::default());
    p.run(180, |_| edge(Content::Live));
    assert_eq!(p.opens, [0, 3]);
    assert_eq!(p.switches.len(), 2);
    assert_eq!(p.switches[1].0, 181);
    assert_eq!(p.machine.diagnostics().ad_avoided, sec(180));
}

#[test]
fn all_lines_with_ads_exhaust_cap_and_main_can_return_late() {
    let mut p = Player::new(SwitchConfig {
        max_opens_per_break: 4,
        ..SwitchConfig::default()
    });
    p.run(240, |_| edge(Content::Ad));
    assert_eq!(p.opens, [0, 3, 9, 21]);
    assert!(p.switches.is_empty());
    assert!(p.fallbacks > 0);
    assert_eq!(p.machine.diagnostics().ad_shown, sec(240));
}

#[test]
fn error_backoff_and_retry_after_are_observed_with_main_still_playing() {
    for (error, openings) in [
        (PollError::Network, [0, 3, 9, 21]),
        (
            PollError::RateLimited {
                retry_after: sec(15),
            },
            [0, 15, 30, 54],
        ),
    ] {
        let mut p = Player::new(SwitchConfig {
            max_opens_per_break: 4,
            ..SwitchConfig::default()
        });
        p.run(90, |_| Poll::Failed(error));
        assert_eq!(p.opens, openings);
        assert!(p.switches.is_empty());
    }
}

#[test]
fn learns_a_different_clean_window_from_completed_observations() {
    let mut p = Player::new(SwitchConfig {
        initial_clean_window: sec(8),
        ..SwitchConfig::default()
    });
    p.run(26, |age| {
        edge(if age < 6 { Content::Live } else { Content::Ad })
    });
    assert!((sec(6)..sec(7)).contains(&p.machine.clean_window()));
}

#[test]
fn pause_hide_resume_quality_channel_change_and_end_ignore_old_work() {
    let mut p = Player::new(SwitchConfig::default());
    let main = p.machine.main_line();
    p.poll(0, main, edge(Content::Ad));
    let first = Line::Backup(1);
    p.poll(1, first, edge(Content::Live));
    p.event(2, Event::Active(false));
    p.poll(3, main, edge(Content::Ad));
    p.event(60, Event::Active(true));
    p.event(
        60,
        Event::Observed {
            line: main,
            at: sec(3),
            poll: edge(Content::Ad),
        },
    );
    p.poll(60, first, edge(Content::Live));
    assert_eq!(p.opens, [0]);
    p.poll(61, main, edge(Content::Ad));
    assert_eq!(p.opens, [0, 61]);
    assert_eq!(p.machine.diagnostics().ad_avoided, sec(1));
    assert_eq!(p.machine.diagnostics().ad_breaks, 1);
    p.event(62, Event::Reset);
    p.poll(63, main, Poll::Ended);
    let new_main = p.machine.main_line();
    assert_ne!(main, new_main);
    p.poll(63, new_main, edge(Content::Ad));
    p.event(64, Event::Tick);
    assert_eq!(p.opens, [0, 61, 64]);
    let backup = Line::Backup(*p.open.keys().next().unwrap());
    p.poll(65, backup, edge(Content::Live));
    p.poll(66, new_main, Poll::Ended);
    p.poll(70, backup, edge(Content::Ad));
    p.poll(71, new_main, edge(Content::Ad));
    assert!(p.open.is_empty());
    assert_eq!(p.machine.state(), State::Ended);
    p.event(72, Event::Reset);
    assert_eq!(p.machine.state(), State::Main);
}

#[test]
fn two_fresh_main_polls_required_after_error_and_old_ads() {
    let mut p = Player::new(SwitchConfig::default());
    let main = p.machine.main_line();
    p.poll(0, main, edge(Content::Ad));
    p.poll(0, Line::Backup(1), edge(Content::Live));
    p.poll(1, main, edge(Content::Live));
    p.poll(2, main, Poll::Failed(PollError::Network));
    p.poll(3, main, edge(Content::Live));
    p.event(
        4,
        Event::Observed {
            line: main,
            at: sec(3),
            poll: edge(Content::Live),
        },
    );
    assert_ne!(p.playing, main);
    p.poll(13, main, edge(Content::Live));
    assert_ne!(p.playing, main);
    p.poll(14, main, edge(Content::Live));
    assert_eq!(p.playing, main);
    assert!(p.machine.backup_clean_times().all(|(_, d)| d <= sec(8)));
}

#[test]
fn a_line_that_gives_no_picture_is_dropped_and_another_one_is_tried() {
    let mut m = AdSwitch::new(SwitchConfig::default());
    let main = m.main_line();
    let observe = |m: &mut AdSwitch, t: u64, line: Line, content: Content| {
        m.handle(
            sec(t),
            Event::Observed {
                line,
                at: sec(t),
                poll: edge(content),
            },
        )
    };
    let first = Line::Backup(1);
    assert_eq!(
        observe(&mut m, 0, main, Content::Ad),
        [Command::OpenLine(first)]
    );
    assert_eq!(
        observe(&mut m, 1, first, Content::Live),
        [Command::SwitchTo(first)]
    );
    assert_eq!(
        m.handle(sec(7), Event::SwitchFailed { shown: main }),
        [Command::CloseLine(first), Command::GiveUp(main)]
    );
    assert_eq!(m.playing(), main);
    assert_eq!(m.diagnostics().switches, 0);
    // Not at once: a failed line backs off like any other error.
    assert_eq!(observe(&mut m, 8, main, Content::Ad), []);
    assert_eq!(
        observe(&mut m, 11, main, Content::Ad),
        [Command::OpenLine(Line::Backup(2))]
    );
    assert!(m.in_break());

    // The player may show a line that was closed at the switch: the next clean
    // one replaces it, and the break's end still brings main back.
    observe(&mut m, 12, Line::Backup(2), Content::Live);
    observe(&mut m, 13, Line::Backup(2), Content::Ad);
    observe(&mut m, 14, main, Content::Ad);
    observe(&mut m, 17, main, Content::Ad);
    let third = Line::Backup(3);
    assert_eq!(
        observe(&mut m, 18, third, Content::Live),
        [
            Command::SwitchTo(third),
            Command::CloseLine(Line::Backup(2))
        ]
    );
    m.handle(
        sec(20),
        Event::SwitchFailed {
            shown: Line::Backup(2),
        },
    );
    observe(&mut m, 21, main, Content::Live);
    let out = observe(&mut m, 22, main, Content::Live);
    assert!(out.contains(&Command::ReturnToMain));
    assert!(!m.in_break());
    assert_eq!(m.playing(), main);
}

#[test]
fn main_line_returns_only_when_the_ad_is_out_of_reach_of_a_new_player() {
    let mut p = Player::new(SwitchConfig::default());
    let main = p.machine.main_line();
    let seen = |line, at, poll| Event::Observed {
        line,
        at: sec(at),
        poll,
    };
    p.event(1, seen(main, 1, edge(Content::Ad)));
    p.event(2, seen(Line::Backup(1), 2, edge(Content::Live)));
    assert_eq!(p.playing, Line::Backup(1));
    for t in 3..=6 {
        let tail = Poll::Playlist(EdgeReport {
            edge: Content::Live,
            clean_before_ad: Some(Duration::ZERO),
            trailing_clean_segments: 3,
        });
        p.event(t, seen(main, t, tail));
        assert_eq!(p.playing, Line::Backup(1), "the ad is three segments away");
    }
    p.event(7, seen(main, 7, edge(Content::Live)));
    p.event(8, seen(main, 8, edge(Content::Live)));
    assert_eq!(p.playing, main);
}
