//! What a logged-in web session adds to the channel tabs: channel points, claiming the bonus
//! and reporting watched minutes. Everything is driven by the 1 s tick and by worker answers;
//! there are no timers of its own.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use sb_twitch::{ChannelPoints, PlaybackIdentity, TwitchClient, WatchReport, WebAuth, WebError};
use slint::{ComponentHandle, Image, SharedString};

use super::{
    ChannelTabState, FETCH_LOST_AFTER, TwitchAction, TwitchController, TwitchEvent,
};
use crate::twitch_account::AccountEvent;
use crate::twitch_integrity::CachedIntegrity;
use crate::twitch_login::Secret;
use crate::twitch_util::format_viewers_sv;
use crate::{TwitchChannel, TwitchStatus};

const POINTS_ACTIVE: Duration = Duration::from_secs(120);
const POINTS_BACKGROUND: Duration = Duration::from_secs(300);
/// Seconds of playback per watch report.
const WATCH_MINUTE: u32 = 60;
/// Twitch counts at most this many streams at the same time.
const MAX_WATCHED: usize = 2;
/// Background tabs have no other metadata refresh; a restarted stream has a new broadcast id.
const BACKGROUND_META: Duration = Duration::from_secs(5 * 60);
const ICON_DIM: (u32, u32) = (40, 40);

/// The rewards state of one channel tab.
#[derive(Default)]
pub(super) struct ChannelRewards {
    pub identity: Option<PlaybackIdentity>,
    /// Of the live stream; empty if unknown.
    pub broadcast_id: String,
    /// Higher = shown more recently; 0 = never.
    pub shown: u64,
    points: Option<ChannelPoints>,
    /// A points request is in flight.
    points_asked: Option<Instant>,
    /// When points were last asked for; `None` = ask at once.
    points_at: Option<Instant>,
    claim: Claim,
    /// A new answer from Twitch may hold a bonus that auto claim has not acted on yet.
    claim_due: bool,
    watched_secs: u32,
    reports_sent: u32,
    reports_failed: u32,
}

impl ChannelRewards {
    /// Forgets what belongs to the web session.
    fn forget_session(&mut self) {
        *self = Self {
            identity: self.identity.take(),
            broadcast_id: std::mem::take(&mut self.broadcast_id),
            shown: self.shown,
            ..Self::default()
        };
    }

    pub fn points_icon(&self) -> Option<&String> {
        self.points.as_ref()?.icon_url.as_ref()
    }

    /// The bonus that waits and has not been asked for.
    fn open_claim(&self) -> Option<&str> {
        let id = self.points.as_ref()?.claim_id.as_deref()?;
        self.claim.is_open(id).then_some(id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Attempt {
    id: String,
    /// The user pressed the button.
    clicked: bool,
    /// The integrity token was fetched for this claim.
    fresh: bool,
}

/// One claim per claim id.
#[derive(Debug, Default)]
struct Claim {
    /// The id that has been sent to Twitch.
    done: Option<String>,
    /// Waiting for an integrity token.
    waiting: Option<Attempt>,
    sending: bool,
}

impl Claim {
    fn is_open(&self, id: &str) -> bool {
        !self.sending && self.waiting.is_none() && self.done.as_deref() != Some(id)
    }

    /// Takes on a claim, unless one is under way or this id has been sent.
    fn begin(&mut self, id: &str, clicked: bool) -> bool {
        if !self.is_open(id) {
            return false;
        }
        self.waiting = Some(Attempt {
            id: id.to_string(),
            clicked,
            fresh: false,
        });
        true
    }

    /// There is a token: what to send now.
    fn send(&mut self) -> Option<Attempt> {
        let attempt = self.waiting.take()?;
        self.done = Some(attempt.id.clone());
        self.sending = true;
        Some(attempt)
    }

    /// Twitch has answered. Returns true if a new token is wanted for another try.
    fn answered(&mut self, attempt: Attempt, result: &Result<(), WebError>) -> bool {
        self.sending = false;
        match result {
            Ok(()) => false,
            // A cached token may have gone stale: one new one, never more.
            Err(WebError::IntegrityRequired) if !attempt.fresh => {
                self.done = None;
                self.waiting = Some(Attempt {
                    fresh: true,
                    ..attempt
                });
                true
            }
            Err(_) => {
                // The user may press the button again.
                if attempt.clicked {
                    self.done = None;
                }
                false
            }
        }
    }
}

/// A channel tab as the report rule sees it.
struct Watching<'a> {
    tab_id: i32,
    channel_id: &'a str,
    playing: bool,
    active: bool,
    shown: u64,
}

/// The tabs whose playback counts now: playing ones, the active tab first and then the most
/// recently shown, at most two different channels.
fn report_targets(tabs: &[Watching<'_>]) -> Vec<i32> {
    let mut playing: Vec<&Watching<'_>> = tabs
        .iter()
        .filter(|t| t.playing && !t.channel_id.is_empty())
        .collect();
    playing.sort_by_key(|t| (!t.active, std::cmp::Reverse(t.shown), t.tab_id));
    let mut channels = HashSet::new();
    playing
        .into_iter()
        .filter(|t| channels.insert(t.channel_id))
        .take(MAX_WATCHED)
        .map(|t| t.tab_id)
        .collect()
}

/// Whether the stream is really playing in this app.
fn is_playing(ch: &ChannelTabState, has_player: bool) -> bool {
    let mpv = &ch.mpv_state;
    has_player
        && ch.status == TwitchStatus::Live
        && !ch.paused
        && !ch.awaiting_play
        && !mpv.core_idle
        && !mpv.eof_reached
        && !mpv.idle_active
        && !mpv.end_file_seen
}

impl TwitchController {
    // -----------------------------------------------------------------------
    // The web session and the integrity token
    // -----------------------------------------------------------------------

    /// Streams that already play go on; the next request uses the new value.
    pub fn set_web_auth(&self, auth: Option<(Secret, String, Option<String>)>) {
        let changed = self.web_auth.borrow().as_ref().map(|a| &a.0) != auth.as_ref().map(|a| &a.0);
        *self.web_auth.borrow_mut() = auth;
        let client = self.client.borrow().clone();
        if let Some(client) = client {
            client.set_web_auth(self.core_web_auth());
        }
        if !changed {
            return;
        }
        // Answers still on their way belong to the old session.
        self.web_epoch.set(self.web_epoch.get().wrapping_add(1));
        *self.integrity.borrow_mut() = None;
        self.following_busy.borrow_mut().clear();
        for ch in self.channels.borrow_mut().values_mut() {
            ch.rewards.forget_session();
        }
        self.sync_rewards_ui();
    }

    fn core_web_auth(&self) -> Option<WebAuth> {
        self.web_auth.borrow().as_ref().map(|(token, user, device)| {
            WebAuth::new(token.expose().to_string(), user.clone(), device.clone())
        })
    }

    /// Gives a new client what the previous one had.
    pub(super) fn equip_client(&self, client: &TwitchClient) {
        client.set_web_auth(self.core_web_auth());
        let integrity = self.integrity.borrow().as_ref().and_then(CachedIntegrity::to_core);
        client.set_integrity(integrity);
    }

    pub fn has_web_session(&self) -> bool {
        self.web_auth.borrow().is_some()
    }

    /// Changes with every change of the web session.
    pub fn web_epoch(&self) -> u64 {
        self.web_epoch.get()
    }

    pub fn client(&self) -> Option<TwitchClient> {
        self.client.borrow().clone()
    }

    pub fn has_integrity(&self) -> bool {
        match self.client() {
            Some(client) => client.has_integrity(),
            None => self
                .integrity
                .borrow()
                .as_ref()
                .is_some_and(CachedIntegrity::is_current),
        }
    }

    /// The token for another client of the same web session.
    pub fn core_integrity(&self) -> Option<sb_twitch::Integrity> {
        self.integrity.borrow().as_ref().and_then(CachedIntegrity::to_core)
    }

    pub fn set_integrity(&self, integrity: CachedIntegrity) {
        if let Some(client) = self.client() {
            client.set_integrity(integrity.to_core());
        }
        *self.integrity.borrow_mut() = Some(integrity);
    }

    /// Twitch refused the token.
    pub fn forget_integrity(&self) {
        *self.integrity.borrow_mut() = None;
        if let Some(client) = self.client() {
            client.set_integrity(None);
        }
    }

    pub fn set_following_busy(&self, channel_id: &str, busy: bool) {
        let mut set = self.following_busy.borrow_mut();
        if busy {
            set.insert(channel_id.to_string());
        } else {
            set.remove(channel_id);
        }
    }

    pub fn channel_login(&self, tab_id: i32) -> Option<String> {
        self.channels.borrow().get(&tab_id).map(|c| c.login.clone())
    }

    pub(super) fn mark_shown(&self, tab_id: i32) {
        let order = self.shown_order.get() + 1;
        self.shown_order.set(order);
        if let Some(ch) = self.channels.borrow_mut().get_mut(&tab_id) {
            ch.rewards.shown = order;
        }
    }

    // -----------------------------------------------------------------------
    // Channel points, claims and watch reports
    // -----------------------------------------------------------------------

    fn tab_is_playing(&self, tab_id: i32) -> bool {
        let has_player = self.players.borrow().contains_key(&tab_id);
        self.channels
            .borrow()
            .get(&tab_id)
            .is_some_and(|ch| is_playing(ch, has_player))
    }

    /// Once a second, after mpv has been polled.
    pub(super) fn rewards_tick(&self, now: Instant) -> Vec<TwitchAction> {
        if !self.has_web_session() {
            return Vec::new();
        }
        let Some(client) = self.client() else {
            return Vec::new();
        };
        let active = self.active_tab_id.get();
        let auto = self.auto_claim.get();
        let with_player: HashSet<i32> = self.players.borrow().keys().copied().collect();

        let mut points = Vec::new();
        let mut reports = Vec::new();
        let mut metadata = Vec::new();
        let mut claims = Vec::new();
        {
            let mut channels = self.channels.borrow_mut();
            let targets = {
                let tabs: Vec<Watching<'_>> = channels
                    .iter()
                    .map(|(&tab_id, ch)| Watching {
                        tab_id,
                        channel_id: &ch.channel_id,
                        playing: is_playing(ch, with_player.contains(&tab_id)),
                        active: active == Some(tab_id),
                        shown: ch.rewards.shown,
                    })
                    .collect();
                report_targets(&tabs)
            };
            for (&tab_id, ch) in channels.iter_mut() {
                let is_active = active == Some(tab_id);
                let playing = is_playing(ch, with_player.contains(&tab_id));
                if targets.contains(&tab_id) {
                    let rewards = &mut ch.rewards;
                    rewards.watched_secs = (rewards.watched_secs + 1).min(WATCH_MINUTE);
                    if rewards.watched_secs == WATCH_MINUTE && !rewards.broadcast_id.is_empty() {
                        rewards.watched_secs = 0;
                        reports.push((
                            tab_id,
                            ch.generation,
                            WatchReport {
                                channel_login: ch.login.clone(),
                                channel_id: ch.channel_id.clone(),
                                broadcast_id: rewards.broadcast_id.clone(),
                            },
                        ));
                    }
                    let wait = if ch.rewards.broadcast_id.is_empty() {
                        Some(super::LIVE_META_REFRESH)
                    } else {
                        (!is_active).then_some(BACKGROUND_META)
                    };
                    if wait.is_some_and(|w| now.duration_since(ch.last_meta_refresh) >= w) {
                        ch.last_meta_refresh = now;
                        metadata.push((tab_id, ch.generation, ch.login.clone()));
                    }
                }

                if auto && playing && ch.rewards.claim_due {
                    claims.push(tab_id);
                }

                let interval = if is_active {
                    POINTS_ACTIVE
                } else {
                    POINTS_BACKGROUND
                };
                let wanted = ch.status == TwitchStatus::Live && (is_active || (auto && playing));
                let rewards = &mut ch.rewards;
                let in_flight = rewards
                    .points_asked
                    .is_some_and(|t| now.duration_since(t) < FETCH_LOST_AFTER);
                if wanted
                    && !in_flight
                    && rewards
                        .points_at
                        .is_none_or(|t| now.duration_since(t) >= interval)
                {
                    rewards.points_at = Some(now);
                    rewards.points_asked = Some(now);
                    points.push((tab_id, ch.generation, ch.login.clone()));
                }
            }
        }

        let web_epoch = self.web_epoch.get();
        for (tab_id, generation, login) in points {
            let (bg, client) = (self.bg_sender(), client.clone());
            Self::spawn_worker("sb-twitch-pts", move || {
                let result = client.channel_points(&login);
                bg(TwitchEvent::PointsLoaded {
                    tab_id,
                    generation,
                    web_epoch,
                    result,
                });
            });
        }
        for (tab_id, generation, report) in reports {
            let (bg, client) = (self.bg_sender(), client.clone());
            Self::spawn_worker("sb-twitch-watch", move || {
                let ok = client.report_watching(&report).is_ok();
                bg(TwitchEvent::WatchReported {
                    tab_id,
                    generation,
                    web_epoch,
                    ok,
                });
            });
        }
        for (tab_id, generation, login) in metadata {
            self.spawn_channel_fetch(client.clone(), tab_id, generation, login, true, false);
        }
        let mut actions = Vec::new();
        for tab_id in claims {
            // The stream was not playing yet when the bonus became known.
            actions.extend(self.auto_claim_step(tab_id));
        }
        self.sync_rewards_ui();
        actions
    }

    /// The tab's state, unless the answer is for an earlier stream or web session.
    fn with_rewards<T>(
        &self,
        tab_id: i32,
        generation: u64,
        web_epoch: u64,
        f: impl FnOnce(&mut ChannelRewards) -> T,
    ) -> Option<T> {
        if web_epoch != self.web_epoch.get() {
            return None;
        }
        self.channels
            .borrow_mut()
            .get_mut(&tab_id)
            .filter(|ch| ch.generation == generation)
            .map(|ch| f(&mut ch.rewards))
    }

    fn web_rejected(result_is_rejection: bool) {
        if result_is_rejection {
            crate::app::post_account_event_from_bg(AccountEvent::WebAuthRejected);
        }
    }

    pub(super) fn points_loaded(
        &self,
        tab_id: i32,
        generation: u64,
        web_epoch: u64,
        result: Result<Option<ChannelPoints>, WebError>,
    ) -> Vec<TwitchAction> {
        Self::web_rejected(matches!(result, Err(WebError::AuthRejected)));
        let known = self.with_rewards(tab_id, generation, web_epoch, |rewards| {
            rewards.points_asked = None;
            // A failed request keeps what is shown until the next one.
            if let Ok(points) = result {
                rewards.points = points;
                rewards.claim_due = true;
            }
        });
        if known.is_none() {
            return Vec::new();
        }
        let actions = self.auto_claim_step(tab_id);
        self.sync_rewards_ui();
        actions
    }

    pub(super) fn watch_reported(&self, tab_id: i32, generation: u64, web_epoch: u64, ok: bool) {
        self.with_rewards(tab_id, generation, web_epoch, |rewards| {
            if ok {
                rewards.reports_sent += 1;
            } else {
                rewards.reports_failed += 1;
            }
        });
    }

    fn auto_claim_step(&self, tab_id: i32) -> Vec<TwitchAction> {
        if !self.auto_claim.get() {
            return Vec::new();
        }
        self.begin_claim(tab_id, false)
    }

    /// The button beside the balance.
    pub(super) fn claim_clicked(&self) -> Vec<TwitchAction> {
        let Some(tab_id) = self.active_tab_id.get() else {
            return Vec::new();
        };
        let actions = self.begin_claim(tab_id, true);
        self.sync_rewards_ui();
        actions
    }

    /// Claims only for a stream that is really playing here.
    fn begin_claim(&self, tab_id: i32, clicked: bool) -> Vec<TwitchAction> {
        if !self.has_web_session() || !self.tab_is_playing(tab_id) {
            return Vec::new();
        }
        let begun = {
            let mut channels = self.channels.borrow_mut();
            channels.get_mut(&tab_id).is_some_and(|ch| {
                let id = ch.rewards.open_claim().map(str::to_string);
                let begun = id.is_some_and(|id| ch.rewards.claim.begin(&id, clicked));
                if begun {
                    ch.rewards.claim_due = false;
                }
                begun
            })
        };
        if begun {
            self.continue_claim(tab_id)
        } else {
            Vec::new()
        }
    }

    /// Sends the waiting claim, or asks for the token it needs.
    fn continue_claim(&self, tab_id: i32) -> Vec<TwitchAction> {
        if !self.has_integrity() {
            let channels = self.channels.borrow();
            return channels
                .get(&tab_id)
                .and_then(|ch| {
                    let attempt = ch.rewards.claim.waiting.as_ref()?;
                    Some(TwitchAction::NeedIntegrity {
                        login: ch.login.clone(),
                        clicked: attempt.clicked,
                    })
                })
                .into_iter()
                .collect();
        }
        let Some(client) = self.client() else {
            return Vec::new();
        };
        let job = {
            let mut channels = self.channels.borrow_mut();
            channels.get_mut(&tab_id).and_then(|ch| {
                let attempt = ch.rewards.claim.send()?;
                Some((ch.generation, ch.channel_id.clone(), attempt))
            })
        };
        if let Some((generation, channel_id, attempt)) = job {
            let bg = self.bg_sender();
            let web_epoch = self.web_epoch.get();
            Self::spawn_worker("sb-twitch-claim", move || {
                let result = client.claim_points(&channel_id, &attempt.id);
                bg(TwitchEvent::ClaimDone {
                    tab_id,
                    generation,
                    web_epoch,
                    claim: (attempt.id, attempt.clicked, attempt.fresh),
                    result,
                });
            });
        }
        Vec::new()
    }

    pub(super) fn claim_done(
        &self,
        tab_id: i32,
        generation: u64,
        web_epoch: u64,
        (id, clicked, fresh): (String, bool, bool),
        result: Result<(), WebError>,
    ) -> Vec<TwitchAction> {
        Self::web_rejected(matches!(result, Err(WebError::AuthRejected)));
        if web_epoch == self.web_epoch.get() && result == Err(WebError::IntegrityRequired) {
            self.forget_integrity();
        }
        let attempt = Attempt { id, clicked, fresh };
        let again = self.with_rewards(tab_id, generation, web_epoch, |rewards| {
            if result.is_ok() {
                if let Some(points) = rewards.points.as_mut() {
                    points.claim_id = None;
                }
                // Ask for the new balance at once.
                rewards.points_at = None;
            }
            rewards.claim.answered(attempt, &result)
        });
        let actions = if again == Some(true) {
            self.continue_claim(tab_id)
        } else {
            Vec::new()
        };
        self.sync_rewards_ui();
        actions
    }

    /// An integrity token has been fetched, or could not be.
    pub fn integrity_done(&self, ok: bool) -> Vec<TwitchAction> {
        let waiting: Vec<i32> = self
            .channels
            .borrow()
            .iter()
            .filter(|(_, ch)| ch.rewards.claim.waiting.is_some())
            .map(|(&id, _)| id)
            .collect();
        for tab_id in waiting {
            let send = ok && self.has_integrity() && self.tab_is_playing(tab_id);
            {
                let mut channels = self.channels.borrow_mut();
                let Some(ch) = channels.get_mut(&tab_id) else {
                    continue;
                };
                // Switched off meanwhile: only a clicked claim goes on.
                let auto = self.auto_claim.get();
                match ch.rewards.claim.waiting.as_mut() {
                    Some(attempt) if send && (auto || attempt.clicked) => attempt.fresh = true,
                    _ => ch.rewards.claim.waiting = None,
                }
            }
            if send {
                self.continue_claim(tab_id);
            }
        }
        self.sync_rewards_ui();
        Vec::new()
    }

    /// The setting "hämta bonus automatiskt"; takes effect at once.
    pub fn set_auto_claim(&self, on: bool) -> Vec<TwitchAction> {
        let was = self.auto_claim.replace(on);
        let mut actions = Vec::new();
        if on && !was {
            let tabs: Vec<i32> = self.channels.borrow().keys().copied().collect();
            for tab_id in tabs {
                actions.extend(self.auto_claim_step(tab_id));
            }
        }
        self.sync_rewards_ui();
        actions
    }

    /// Points and the claim button of the visible channel tab.
    pub(super) fn sync_rewards_ui(&self) {
        let Some(tab_id) = self.active_tab_id.get() else {
            return;
        };
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let playing = self.tab_is_playing(tab_id);
        let shown = {
            let channels = self.channels.borrow();
            let Some(ch) = channels.get(&tab_id) else {
                return;
            };
            ch.rewards.points.as_ref().map(|points| {
                (
                    format_viewers_sv(points.balance),
                    points.icon_url.clone(),
                    !self.auto_claim.get() && playing && ch.rewards.open_claim().is_some(),
                )
            })
        };
        let (text, icon_url, claim) = match &shown {
            Some((text, url, claim)) => (text.as_str(), url.as_deref(), *claim),
            None => ("", None, false),
        };
        let icon = icon_url.and_then(|url| self.account_image(url, ICON_DIM));
        let tc = ui.global::<TwitchChannel>();
        tc.set_points(SharedString::from(text));
        tc.set_points_has_icon(icon.is_some());
        tc.set_points_icon(icon.unwrap_or_else(Image::default));
        tc.set_claim_available(claim);
    }

    /// The rewards part of the channel's `dump`.
    pub(super) fn rewards_dump(&self, ch: &ChannelTabState, out: &mut serde_json::Value) {
        let rewards = &ch.rewards;
        out["identity"] = rewards.identity.as_ref().map_or(serde_json::Value::Null, |i| {
            serde_json::json!({
                "logged_in": i.logged_in,
                "subscriber": i.subscriber,
                "turbo": i.turbo,
                "shows_ads": i.shows_ads,
                "max_resolution": i.max_resolution,
            })
        });
        out["points"] = rewards.points.as_ref().map(|p| p.balance).into();
        out["claim_ready"] = rewards
            .points
            .as_ref()
            .is_some_and(|p| p.claim_id.is_some())
            .into();
        out["watch_reports"] = rewards.reports_sent.into();
        out["watch_failed"] = rewards.reports_failed.into();
        out["has_integrity"] = self.has_integrity().into();
        out["following_busy"] = self.following_busy.borrow().contains(&ch.channel_id).into();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tab(tab_id: i32, channel_id: &str, playing: bool, active: bool, shown: u64) -> Watching<'_> {
        Watching {
            tab_id,
            channel_id,
            playing,
            active,
            shown,
        }
    }

    #[test]
    fn reports_go_to_the_active_tab_then_the_latest_shown_at_most_two_channels() {
        assert!(report_targets(&[]).is_empty());
        let tabs = [
            tab(1, "10", true, false, 5),
            tab(2, "20", true, false, 9),
            tab(3, "30", true, true, 1),
        ];
        assert_eq!(report_targets(&tabs), [3, 2]);
        // A paused active tab gets nothing and leaves room for the others.
        let tabs = [
            tab(1, "10", true, false, 5),
            tab(2, "20", true, false, 9),
            tab(3, "30", false, true, 10),
        ];
        assert_eq!(report_targets(&tabs), [2, 1]);
        // The same channel in two tabs counts once; an unloaded channel not at all.
        let tabs = [
            tab(1, "10", true, true, 3),
            tab(2, "10", true, false, 2),
            tab(3, "", true, false, 9),
            tab(4, "40", true, false, 1),
        ];
        assert_eq!(report_targets(&tabs), [1, 4]);
    }

    #[test]
    fn a_claim_is_sent_once() {
        let mut claim = Claim::default();
        assert!(claim.begin("a", false));
        assert!(!claim.begin("a", false), "waiting");
        let attempt = claim.send().expect("waiting");
        assert!(claim.send().is_none());
        assert!(!claim.begin("b", false), "sending");
        assert!(!claim.answered(attempt, &Ok(())));
        assert!(!claim.begin("a", false));
        assert!(!claim.begin("a", true));
        assert!(claim.begin("b", false));
    }

    #[test]
    fn a_refused_token_gets_one_new_try() {
        let refused = Err(WebError::IntegrityRequired);
        let mut claim = Claim::default();
        assert!(claim.begin("a", false));
        let attempt = claim.send().unwrap();
        assert!(claim.answered(attempt, &refused));
        let attempt = claim.send().unwrap();
        assert!(attempt.fresh);
        assert!(!claim.answered(attempt, &refused));
        assert!(!claim.begin("a", false), "no automatic loop");

        // A click that failed may be repeated.
        let mut claim = Claim::default();
        assert!(claim.begin("a", true));
        let attempt = claim.send().unwrap();
        assert!(!claim.answered(attempt, &Err(WebError::NotLoggedIn)));
        assert!(claim.begin("a", true));
    }

    #[test]
    fn only_real_playback_counts() {
        let mut ch = ChannelTabState::new("a".into(), 1);
        assert!(!is_playing(&ch, true), "still loading");
        ch.status = TwitchStatus::Live;
        assert!(is_playing(&ch, true));
        assert!(!is_playing(&ch, false));
        ch.paused = true;
        assert!(!is_playing(&ch, true));
        ch.paused = false;
        ch.awaiting_play = true;
        assert!(!is_playing(&ch, true));
        ch.awaiting_play = false;
        ch.mpv_state.core_idle = true;
        assert!(!is_playing(&ch, true));
        ch.mpv_state.core_idle = false;
        ch.mpv_state.eof_reached = true;
        assert!(!is_playing(&ch, true));
    }
}
