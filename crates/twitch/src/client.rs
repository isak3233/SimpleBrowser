//! Blocking HTTP/GraphQL client for Twitch, Usher HLS, and 7TV/BTTV/FFZ emotes.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use serde_json::{Value, json};

use crate::error::TwitchError;
use crate::hls::{Quality, parse_master_playlist};
use crate::http;
use crate::route::{is_valid_category_slug, is_valid_channel_login, percent_encode};
use crate::web_session::{PlaybackIdentity, Session, WebError, is_numeric_id, playback_identity};

const GQL_URL: &str = "https://gql.twitch.tv/gql";
const USHER_URL: &str = "https://usher.ttvnw.net";
/// Where the site sends its viewing events.
const SPADE_URL: &str = "https://spade.twitch.tv/track";
const TWITCH_CLIENT_ID: &str = "kimne78kx3ncx6brgo4mv6wki5h1ko";
const MAX_GQL_BYTES: usize = 2 * 1024 * 1024;
const MAX_PLAYLIST_BYTES: usize = 512 * 1024;
/// 7TV answers are verbose: a channel with a thousand emotes is several MB.
const MAX_EMOTE_JSON_BYTES: usize = 8 * 1024 * 1024;
const FETCH_STACK_SIZE: usize = 256 * 1024;
const GLOBAL_CACHE_TTL: Duration = Duration::from_secs(30 * 60);
const MAX_TAGS: usize = 5;
const MAX_TAG_CHARS: usize = 64;
const MAX_DESCRIPTION_CHARS: usize = 4096;

/// (set, version, image URL, title)
type BadgeEntry = (Box<str>, Box<str>, Box<str>, Box<str>);
type BadgeKey = (Box<str>, Box<str>);
type BadgeValue = (Box<str>, Box<str>);

static RNG_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Channel metadata returned by [`TwitchClient::channel`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelInfo {
    pub id: String,
    pub login: String,
    pub display_name: String,
    pub avatar_url: Option<String>,
    pub followers: Option<u64>,
    pub description: String,
    pub partner: bool,
    pub last_broadcast: Option<String>,
    pub live: Option<LiveInfo>,
}

/// Live broadcast metadata for an online channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveInfo {
    pub title: String,
    pub game: String,
    pub game_slug: String,
    pub box_art_url: Option<String>,
    pub tags: Vec<String>,
    pub viewers: u64,
    pub started_at: String,
    /// Empty if Twitch did not say.
    pub broadcast_id: String,
}

/// Alternate anonymous player identities used to obtain ad-free backup playlists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BackupPlayerType {
    Embed,
    Popout,
    Frontpage,
    Thunderdome,
    Autoplay,
    SiteAnon,
}

impl BackupPlayerType {
    pub const ALL: [BackupPlayerType; 6] = [
        Self::Embed,
        Self::Popout,
        Self::Frontpage,
        Self::Thunderdome,
        Self::Autoplay,
        Self::SiteAnon,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Embed => "embed",
            Self::Popout => "popout",
            Self::Frontpage => "frontpage",
            Self::Thunderdome => "thunderdome",
            Self::Autoplay => "autoplay",
            Self::SiteAnon => "site",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Embed => "embed",
            Self::Popout => "popout",
            Self::Frontpage => "frontpage",
            Self::Thunderdome => "thunderdome",
            Self::Autoplay => "autoplay",
            Self::SiteAnon => "site-anon",
        }
    }
}

/// What is needed to play a live channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Playback {
    /// Sorted best-first.
    pub qualities: Vec<Quality>,
    pub identity: PlaybackIdentity,
}

/// A pinned chat message shown above chat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedChatCard {
    pub id: String,
    pub sender_name: String,
    pub sender_color: Option<[u8; 3]>,
    pub pinned_by: String,
    pub text: String,
}

/// One outcome in a Twitch Channel Points prediction card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PredictionOutcome {
    pub id: String,
    pub title: String,
    pub color: String,
    pub users: u64,
    pub points: u64,
}

/// Active or locked prediction shown above chat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PredictionCard {
    pub id: String,
    pub title: String,
    pub status: String,
    pub created_at: String,
    pub locked_at: Option<String>,
    pub window_secs: u32,
    pub outcomes: Vec<PredictionOutcome>,
}

/// One choice in a Twitch poll card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PollChoice {
    pub id: String,
    pub title: String,
    pub votes: u64,
}

/// Active or recently completed poll shown above chat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PollCard {
    pub id: String,
    pub title: String,
    pub status: String,
    pub duration_secs: u32,
    pub remaining_ms: u64,
    pub started_at: String,
    pub ended_at: Option<String>,
    pub choices: Vec<PollChoice>,
}

/// Active Hype Train progress shown above chat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HypeTrainCard {
    pub id: String,
    pub level: u32,
    pub progression: u64,
    pub goal: u64,
    pub total: u64,
    pub expires_at: String,
}

/// Active outgoing raid banner shown above chat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RaidCard {
    pub id: String,
    pub target_login: String,
    pub target_name: String,
    pub viewer_count: u64,
}

/// Snapshot of header cards displayed above Twitch chat (works anonymously and logged in).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChannelChatCards {
    pub pinned: Option<PinnedChatCard>,
    pub prediction: Option<PredictionCard>,
    pub poll: Option<PollCard>,
    pub hype_train: Option<HypeTrainCard>,
    pub raid: Option<RaidCard>,
}

impl ChannelChatCards {
    pub fn has_live_event(&self) -> bool {
        self.prediction
            .as_ref()
            .is_some_and(|p| p.status == "ACTIVE" || p.status == "LOCKED")
            || self.poll.as_ref().is_some_and(|p| p.status == "ACTIVE")
            || self.hype_train.is_some()
            || self.raid.is_some()
    }

    pub fn is_empty(&self) -> bool {
        self.pinned.is_none()
            && self.prediction.is_none()
            && self.poll.is_none()
            && self.hype_train.is_none()
            && self.raid.is_none()
    }
}

/// Social media link displayed in a channel's About card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SocialLink {
    pub title: String,
    pub url: String,
}

/// Panel card displayed beneath a channel's About card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelPanel {
    pub id: String,
    pub title: String,
    pub description: String,
    pub link_url: Option<String>,
}

/// Content classification label attached to a live stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentLabel {
    pub id: String,
    pub name: String,
}

/// Extended channel metadata fetched separately to stay within anonymous GQL cost limits.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChannelAbout {
    pub team_name: String,
    pub team_slug: String,
    pub social_links: Vec<SocialLink>,
    pub panels: Vec<ChannelPanel>,
    pub content_labels: Vec<ContentLabel>,
    pub chat_rules: Vec<String>,
}

/// Upcoming broadcast entry in a channel's schedule.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScheduleSegment {
    pub id: String,
    pub title: String,
    pub start_at: String,
    pub end_at: String,
}

/// Recent archived broadcast (VOD) on a channel page.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChannelVideo {
    pub id: String,
    pub title: String,
    pub length_secs: u64,
    pub views: u64,
    pub published_at: String,
    pub game: String,
    pub thumbnail_url: Option<String>,
    pub url: String,
}

/// Popular recent clip on a channel page.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChannelClip {
    pub id: String,
    pub slug: String,
    pub title: String,
    pub duration_secs: u64,
    pub views: u64,
    pub created_at: String,
    pub game: String,
    pub thumbnail_url: Option<String>,
    pub url: String,
}

/// Live channel currently hosted by an offline channel.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostedChannel {
    pub login: String,
    pub display_name: String,
    pub title: String,
    pub game: String,
    pub viewers: u64,
}

/// Extra channel page content fetched with separate small anonymous GQL queries.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChannelContent {
    pub offline_image_url: Option<String>,
    pub hosting: Option<HostedChannel>,
    pub schedule: Vec<ScheduleSegment>,
    pub videos: Vec<ChannelVideo>,
    pub clips: Vec<ChannelClip>,
}

/// Compact user profile displayed in chat user cards.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UserProfile {
    pub id: String,
    pub login: String,
    pub display_name: String,
    pub avatar_url: Option<String>,
    pub created_at: String,
    pub description: String,
    pub partner: bool,
}

/// Summary card for the Twitch home page, directory, following, or search results.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamCard {
    pub login: String,
    pub display_name: String,
    pub title: String,
    pub game: String,
    pub game_slug: String,
    pub viewers: u64,
    pub live: bool,
    pub started_at: String,
    pub tags: Vec<String>,
    pub thumbnail_url: Option<String>,
    pub avatar_url: Option<String>,
    pub partner: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchSuggestionKind {
    Channel,
    Category,
    Query,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchSuggestion {
    pub kind: SearchSuggestionKind,
    pub text: String,
    pub login: String,
    pub slug: String,
    pub is_live: bool,
    pub is_verified: bool,
    pub box_art_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchVideo {
    pub id: String,
    pub title: String,
    pub channel_login: String,
    pub channel_name: String,
    pub game: String,
    pub views: u64,
    pub duration_secs: u64,
    pub thumbnail_url: Option<String>,
    pub url: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GroupedSearchResults {
    pub channels: Vec<StreamCard>,
    pub categories: Vec<Category>,
    pub videos: Vec<SearchVideo>,
}

/// Converts a Twitch category display name into a directory slug (e.g. `"Just Chatting"` -> `"just-chatting"`).
pub fn slugify_category_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut prev_dash = true;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

/// Directory category / game metadata returned by [`TwitchClient::top_categories`] and [`TwitchClient::category`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Category {
    pub slug: String,
    pub name: String,
    pub viewers: u64,
    pub box_art_url: Option<String>,
    pub tags: Vec<String>,
}

/// Compact, cheaply cloneable lookup table mapping `(badge_set, version)` -> image URL.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BadgeMap {
    // Sorted by (set, version) for zero-allocation binary search and minimal memory overhead.
    entries: Arc<[BadgeEntry]>,
}

impl BadgeMap {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_map(map: HashMap<(Box<str>, Box<str>), Box<str>>) -> Self {
        let mut entries: Vec<BadgeEntry> = map
            .into_iter()
            .map(|((set, ver), url)| (set, ver, url, Box::from("")))
            .collect();
        entries.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        Self {
            entries: Arc::from(entries.into_boxed_slice()),
        }
    }

    pub fn from_entries(map: HashMap<BadgeKey, BadgeValue>) -> Self {
        let mut entries: Vec<BadgeEntry> = map
            .into_iter()
            .map(|((set, ver), (url, title))| (set, ver, url, title))
            .collect();
        entries.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        Self {
            entries: Arc::from(entries.into_boxed_slice()),
        }
    }

    pub fn get(&self, set: &str, version: &str) -> Option<&str> {
        self.entries
            .binary_search_by(|(s, v, _, _)| {
                s.as_ref().cmp(set).then_with(|| v.as_ref().cmp(version))
            })
            .ok()
            .map(|idx| self.entries[idx].2.as_ref())
    }

    pub fn title(&self, set: &str, version: &str) -> Option<&str> {
        self.entries
            .binary_search_by(|(s, v, _, _)| {
                s.as_ref().cmp(set).then_with(|| v.as_ref().cmp(version))
            })
            .ok()
            .map(|idx| self.entries[idx].3.as_ref())
            .filter(|t| !t.is_empty())
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = ((&str, &str), &str)> {
        self.entries
            .iter()
            .map(|(s, v, u, _)| ((s.as_ref(), v.as_ref()), u.as_ref()))
    }
}

/// Compact, cheaply cloneable lookup table mapping emote code -> image URL.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EmoteMap {
    // Sorted by name: smaller than a hash table and cheap to search.
    entries: Arc<[(Box<str>, Box<str>)]>,
}

impl EmoteMap {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_map(map: HashMap<Box<str>, Box<str>>) -> Self {
        let mut entries: Vec<(Box<str>, Box<str>)> = map.into_iter().collect();
        entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        Self {
            entries: entries.into(),
        }
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.entries
            .binary_search_by(|(k, _)| k.as_ref().cmp(name))
            .ok()
            .map(|i| self.entries[i].1.as_ref())
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.entries.iter().map(|(k, v)| (k.as_ref(), v.as_ref()))
    }
}

impl FromIterator<(String, String)> for EmoteMap {
    fn from_iter<T: IntoIterator<Item = (String, String)>>(iter: T) -> Self {
        let map: HashMap<Box<str>, Box<str>> = iter
            .into_iter()
            .map(|(k, v)| (k.into_boxed_str(), v.into_boxed_str()))
            .collect();
        Self::from_map(map)
    }
}

type EmoteList = Vec<(Box<str>, Box<str>)>;

#[derive(Default)]
struct GlobalEmotesCache {
    ffz: Option<(Instant, EmoteList)>,
    bttv: Option<(Instant, EmoteList)>,
    seven_tv: Option<(Instant, EmoteList)>,
}

struct ClientInner {
    gql_url: String,
    usher_url: String,
    spade_url: String,
    session: Mutex<Session>,
    global_emotes: Mutex<GlobalEmotesCache>,
}

/// Blocking Twitch API client. Cheap to clone (`Arc`), `Send + Sync`.
#[derive(Clone)]
pub struct TwitchClient {
    inner: Arc<ClientInner>,
}

impl Default for TwitchClient {
    fn default() -> Self {
        Self::new()
    }
}

impl TwitchClient {
    /// Creates a new client. All clients share one HTTP connection pool.
    pub fn new() -> Self {
        Self::with_urls(GQL_URL.into(), USHER_URL.into(), SPADE_URL.into())
    }

    pub(crate) fn with_gql_url(gql_url: String) -> Self {
        Self::with_urls(gql_url, USHER_URL.into(), SPADE_URL.into())
    }

    #[cfg(test)]
    pub(crate) fn with_test_gql_url(gql_url: String) -> Self {
        Self::with_urls(gql_url, USHER_URL.into(), SPADE_URL.into())
    }

    /// Every address of the client on one mock server.
    #[cfg(test)]
    pub(crate) fn with_test_origin(origin: &str) -> Self {
        Self::with_urls(
            format!("{origin}/gql"),
            origin.to_string(),
            format!("{origin}/track"),
        )
    }

    fn with_urls(gql_url: String, usher_url: String, spade_url: String) -> Self {
        Self {
            inner: Arc::new(ClientInner {
                gql_url,
                usher_url,
                spade_url,
                session: Mutex::new(Session::default()),
                global_emotes: Mutex::new(GlobalEmotesCache::default()),
            }),
        }
    }

    pub(crate) fn session_lock(&self) -> &Mutex<Session> {
        &self.inner.session
    }

    pub(crate) fn spade_url(&self) -> &str {
        &self.inner.spade_url
    }

    /// Fetches channel metadata and current live status for `login`.
    pub fn channel(&self, login: &str) -> Result<ChannelInfo, TwitchError> {
        let login = normalize_login(login)?;
        const QUERY: &str = "query($login: String!) { \
            user(login: $login) { \
                id login displayName profileImageURL(width: 300) description \
                roles { isPartner } \
                followers { totalCount } \
                lastBroadcast { startedAt } \
                stream { \
                    id title viewersCount createdAt \
                    freeformTags { name } \
                    game { name displayName slug boxArtURL(width: 360, height: 480) } \
                } \
            } \
        }";

        let resp: GqlResponse<ChannelData> =
            self.gql_query(QUERY, json!({ "login": login }))?;

        channel_info(resp)
    }

    /// Fetches top currently live streams.
    pub fn top_streams(&self, limit: u32) -> Result<Vec<StreamCard>, TwitchError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        // The API rejects more than 30 for this list.
        let first = limit.min(30);
        const QUERY: &str = "query($first: Int!) { \
            streams(first: $first) { \
                edges { \
                    node { \
                        title viewersCount createdAt \
                        previewImageURL(width: 640, height: 360) \
                        freeformTags { name } \
                        broadcaster { login displayName profileImageURL(width: 300) } \
                        game { name displayName slug } \
                    } \
                } \
            } \
        }";

        let resp: GqlResponse<TopStreamsData> =
            self.gql_query(QUERY, json!({ "first": first }))?;

        let Some(streams) = resp.data.and_then(|d| d.streams) else {
            return Err(gql_failure(&resp.errors)
                .unwrap_or_else(|| TwitchError::Protocol("no streams in response".into())));
        };

        Ok(stream_cards_from_edges(streams.edges))
    }

    /// Fetches top categories (games) sorted by viewer count.
    pub fn top_categories(&self, limit: u32) -> Result<Vec<Category>, TwitchError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let first = limit.min(100);
        const QUERY: &str = "query($first: Int!) { \
            games(first: $first) { \
                edges { \
                    node { \
                        slug name displayName viewersCount \
                        boxArtURL(width: 360, height: 480) \
                        tags(tagType: CONTENT) { localizedName tagName } \
                    } \
                } \
            } \
        }";

        let resp: GqlResponse<TopGamesData> =
            self.gql_query(QUERY, json!({ "first": first }))?;

        let Some(games) = resp.data.and_then(|d| d.games) else {
            return Err(gql_failure(&resp.errors)
                .unwrap_or_else(|| TwitchError::Protocol("no categories in response".into())));
        };

        Ok(games
            .edges
            .into_iter()
            .filter_map(|e| e.node)
            .filter_map(category_from_node)
            .collect())
    }

    /// Fetches metadata for a single category identified by its URL `slug`.
    pub fn category(&self, slug: &str) -> Result<Category, TwitchError> {
        let slug = normalize_slug(slug)?;
        const QUERY: &str = "query($slug: String!) { \
            game(slug: $slug) { \
                slug name displayName viewersCount \
                boxArtURL(width: 360, height: 480) \
                tags(tagType: CONTENT) { localizedName tagName } \
            } \
        }";

        let resp: GqlResponse<GameBySlugData> =
            self.gql_query(QUERY, json!({ "slug": slug }))?;

        let Some(game) = resp.data.and_then(|d| d.game) else {
            return Err(gql_failure(&resp.errors).unwrap_or(TwitchError::NotFound));
        };

        category_from_node(game)
            .ok_or_else(|| TwitchError::Protocol("invalid category in response".into()))
    }

    /// Fetches top live streams in the category identified by its URL `slug`.
    pub fn category_streams(&self, slug: &str, limit: u32) -> Result<Vec<StreamCard>, TwitchError> {
        let slug = normalize_slug(slug)?;
        if limit == 0 {
            return Ok(Vec::new());
        }
        let first = limit.min(100);
        const QUERY: &str = "query($slug: String!, $first: Int!) { \
            game(slug: $slug) { \
                streams(first: $first) { \
                    edges { \
                        node { \
                            title viewersCount createdAt \
                            previewImageURL(width: 640, height: 360) \
                            freeformTags { name } \
                            broadcaster { login displayName profileImageURL(width: 300) } \
                            game { name displayName slug } \
                        } \
                    } \
                } \
            } \
        }";

        let resp: GqlResponse<GameStreamsData> =
            self.gql_query(QUERY, json!({ "slug": slug, "first": first }))?;

        let Some(game) = resp.data.and_then(|d| d.game) else {
            return Err(gql_failure(&resp.errors).unwrap_or(TwitchError::NotFound));
        };
        let Some(streams) = game.streams else {
            return Err(gql_failure(&resp.errors)
                .unwrap_or_else(|| TwitchError::Protocol("no streams in response".into())));
        };

        Ok(stream_cards_from_edges(streams.edges))
    }

    /// Fetches cards shown above a channel's chat (pinned message, prediction, poll, hype train, raid).
    /// Works both anonymously and when logged in.
    pub fn channel_chat_cards(&self, login: &str) -> Result<ChannelChatCards, TwitchError> {
        let login = normalize_login(login)?;
        const QUERY: &str = "query($login: String!) { \
            channel(name: $login) { \
                id \
                pinnedChatMessages(first: 1) { \
                    edges { \
                        node { \
                            id \
                            pinnedBy { displayName login } \
                            pinnedMessage { \
                                id \
                                sender { login displayName chatColor } \
                                content { text } \
                            } \
                        } \
                    } \
                } \
                activePredictionEvents { \
                    id title status predictionWindowSeconds createdAt lockedAt \
                    outcomes { id title color totalUsers totalPoints } \
                } \
                lockedPredictionEvents { \
                    id title status predictionWindowSeconds createdAt lockedAt \
                    outcomes { id title color totalUsers totalPoints } \
                } \
                hypeTrain { \
                    execution { \
                        id \
                        progress { \
                            level { value goal } \
                            progression \
                            goal \
                            total \
                        } \
                        expiresAt \
                    } \
                } \
            } \
            user(login: $login) { \
                id \
                viewablePoll { \
                    id title status durationSeconds remainingDurationMilliseconds startedAt endedAt \
                    choices { id title totalVoters } \
                } \
                raid { \
                    id \
                    targetChannel { login displayName } \
                    viewerCount \
                } \
            } \
        }";

        let resp: GqlResponse<Value> = self.gql_query(QUERY, json!({ "login": login }))?;
        let data = resp.data.unwrap_or(Value::Null);
        Ok(parse_channel_chat_cards(&data))
    }

    /// Fetches extended About metadata (team, social links, panels) and active stream content
    /// classification labels using two separate small anonymous GQL queries so Twitch's anonymous
    /// complexity budget is never exceeded.
    pub fn channel_about(&self, login: &str) -> Result<ChannelAbout, TwitchError> {
        let login = normalize_login(login)?;
        const ABOUT_QUERY: &str = "query($login: String!) { \
            user(login: $login) { \
                primaryTeam { id name displayName } \
                channel { socialMedias { id name title url } } \
                panels { ... on DefaultPanel { id title description imageURL linkURL } } \
            } \
        }";
        const LABELS_QUERY: &str = "query($login: String!) { \
            user(login: $login) { \
                stream { id contentClassificationLabels { id localizedName } } \
            } \
        }";

        let about_resp: GqlResponse<Value> =
            self.gql_query(ABOUT_QUERY, json!({ "login": login }))?;
        let mut about = parse_channel_about_payload(&about_resp.data.unwrap_or(Value::Null));

        // Content labels are best-effort so a hiccup there never hides the About section.
        if let Ok(labels_resp) = self.gql_query::<Value>(LABELS_QUERY, json!({ "login": login })) {
            about.content_labels =
                parse_content_labels_payload(&labels_resp.data.unwrap_or(Value::Null));
        }

        const RULES_QUERY: &str = "query($login: String!) { \
            user(login: $login) { chatSettings { rules } } \
        }";
        if let Ok(rules_resp) = self.gql_query::<Value>(RULES_QUERY, json!({ "login": login })) {
            about.chat_rules = parse_chat_rules_payload(&rules_resp.data.unwrap_or(Value::Null));
        }

        Ok(about)
    }

    /// Fetches offline banner, live host target, schedule segments, recent VODs, and recent clips
    /// using four separate small anonymous GQL queries to stay inside Twitch's complexity budget.
    pub fn channel_content(&self, login: &str) -> Result<ChannelContent, TwitchError> {
        let login = normalize_login(login)?;
        const OFFLINE_HOST_QUERY: &str = "query($login: String!) { \
            user(login: $login) { \
                offlineImageURL \
                hosting { login displayName stream { title viewersCount game { name } } } \
            } \
        }";
        // Do not request `categories` inside `segments`: Twitch's anonymous budget returns empty data.
        const SCHEDULE_QUERY: &str = "query($login: String!) { \
            user(login: $login) { \
                channel { schedule { segments { id title startAt endAt } } } \
            } \
        }";
        const VIDEOS_QUERY: &str = "query($login: String!) { \
            user(login: $login) { \
                videos(first: 8, type: ARCHIVE) { \
                    edges { node { id title lengthSeconds viewCount publishedAt previewThumbnailURL(width: 320, height: 180) game { name } } } \
                } \
            } \
        }";
        const CLIPS_QUERY: &str = "query($login: String!) { \
            user(login: $login) { \
                clips(first: 8, criteria: { period: LAST_MONTH }) { \
                    edges { node { id slug title durationSeconds viewCount createdAt thumbnailURL url game { name } } } \
                } \
            } \
        }";

        let mut content = ChannelContent::default();
        let vars = json!({ "login": login });
        let mut any_ok = false;
        let mut first_err: Option<TwitchError> = None;

        match self.gql_query::<Value>(OFFLINE_HOST_QUERY, vars.clone()) {
            Ok(resp) => {
                any_ok = true;
                parse_channel_offline_host_payload(
                    &resp.data.unwrap_or(Value::Null),
                    &mut content,
                );
            }
            Err(err) => first_err = Some(err),
        }

        match self.gql_query::<Value>(SCHEDULE_QUERY, vars.clone()) {
            Ok(resp) => {
                any_ok = true;
                content.schedule =
                    parse_channel_schedule_payload(&resp.data.unwrap_or(Value::Null));
            }
            Err(err) => {
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        }

        match self.gql_query::<Value>(VIDEOS_QUERY, vars.clone()) {
            Ok(resp) => {
                any_ok = true;
                content.videos = parse_channel_videos_payload(&resp.data.unwrap_or(Value::Null));
            }
            Err(err) => {
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        }

        match self.gql_query::<Value>(CLIPS_QUERY, vars) {
            Ok(resp) => {
                any_ok = true;
                content.clips = parse_channel_clips_payload(&resp.data.unwrap_or(Value::Null));
            }
            Err(err) => {
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        }

        if any_ok {
            Ok(content)
        } else {
            Err(first_err.unwrap_or(TwitchError::NotFound))
        }
    }

    /// Fetches a compact public user profile for the chat user card.
    pub fn user_profile(&self, login: &str) -> Result<UserProfile, TwitchError> {
        let login = normalize_login(login)?;
        const QUERY: &str = "query($login: String!) { \
            user(login: $login) { \
                id login displayName profileImageURL(width: 150) createdAt description roles { isPartner } \
            } \
        }";
        let resp: GqlResponse<Value> = self.gql_query(QUERY, json!({ "login": login }))?;
        let data = resp.data.unwrap_or(Value::Null);
        parse_user_profile_payload(&data).ok_or(TwitchError::NotFound)
    }

    /// Checks whether `login` is a Twitch partner (verified badge).
    pub fn is_partner(&self, login: &str) -> Result<bool, TwitchError> {
        let login = normalize_login(login)?;
        const QUERY: &str = "query($login: String!) { user(login: $login) { roles { isPartner } } }";
        let resp: GqlResponse<Value> = self.gql_query(QUERY, json!({ "login": login }))?;
        let is_partner = resp
            .data
            .as_ref()
            .and_then(|d| d.get("user"))
            .and_then(|u| u.get("roles"))
            .and_then(|r| r.get("isPartner"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        Ok(is_partner)
    }

    /// Searches channels by query term.
    pub fn search(&self, term: &str, limit: u32) -> Result<Vec<StreamCard>, TwitchError> {
        let term = term.trim();
        if term.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let first = limit.min(50);
        const QUERY: &str = "query($q: String!, $first: Int!) { \
            searchUsers(userQuery: $q, first: $first) { \
                edges { \
                    node { \
                        login displayName profileImageURL(width: 300) \
                        stream { \
                            title viewersCount createdAt \
                            previewImageURL(width: 640, height: 360) \
                            freeformTags { name } \
                            game { name displayName slug } \
                        } \
                    } \
                } \
            } \
        }";

        let resp: GqlResponse<SearchUsersData> =
            self.gql_query(QUERY, json!({ "q": term, "first": first }))?;

        let Some(found) = resp.data.and_then(|d| d.search_users) else {
            return Err(gql_failure(&resp.errors)
                .unwrap_or_else(|| TwitchError::Protocol("no results in response".into())));
        };

        let mut cards = Vec::with_capacity(found.edges.len());
        for edge in found.edges {
            let Some(node) = edge.node else { continue };
            let Some(login) = node.login.filter(|l| is_valid_channel_login(l)) else {
                continue;
            };
            let display_name = node.display_name.unwrap_or_else(|| login.clone());
            let avatar = node.profile_image_url.filter(|u| !u.is_empty());
            cards.push(match node.stream {
                Some(stream) => {
                    let (game, game_slug) = game_name_and_slug(stream.game);
                    StreamCard {
                        login,
                        display_name,
                        title: stream.title.unwrap_or_default(),
                        game,
                        game_slug,
                        viewers: stream.viewers_count.unwrap_or(0),
                        live: true,
                        started_at: stream.created_at.unwrap_or_default(),
                        tags: extract_freeform_tags(stream.freeform_tags),
                        thumbnail_url: stream
                            .preview_image_url
                            .filter(|u| !u.is_empty())
                            .or_else(|| avatar.clone()),
                        avatar_url: avatar,
                        partner: false,
                    }
                }
                None => StreamCard {
                    login,
                    display_name,
                    title: String::new(),
                    game: String::new(),
                    game_slug: String::new(),
                    viewers: 0,
                    live: false,
                    started_at: String::new(),
                    tags: Vec::new(),
                    thumbnail_url: avatar.clone(),
                    avatar_url: avatar,
                    partner: false,
                },
            });
        }

        Ok(cards)
    }

    /// Fetches live search suggestions while typing using Twitch's anonymous `searchSuggestions` query.
    pub fn search_suggestions(&self, fragment: &str) -> Result<Vec<SearchSuggestion>, TwitchError> {
        let q = fragment.trim();
        if q.is_empty() {
            return Ok(Vec::new());
        }
        const QUERY: &str = "query($q: String!) { \
            searchSuggestions(queryFragment: $q) { \
                edges { \
                    node { \
                        text \
                        content { \
                            __typename \
                            ... on SearchSuggestionChannel { login isVerified isLive } \
                            ... on SearchSuggestionCategory { id boxArtURL } \
                        } \
                    } \
                } \
            } \
        }";
        let resp: GqlResponse<Value> = self.gql_query(QUERY, json!({ "q": q }))?;
        let data = resp.data.unwrap_or(Value::Null);
        Ok(parse_search_suggestions_payload(&data))
    }

    /// Searches channels, matching categories, and recent videos from the top matched channels.
    pub fn search_grouped(&self, term: &str, limit: u32) -> Result<GroupedSearchResults, TwitchError> {
        let term = term.trim();
        if term.is_empty() || limit == 0 {
            return Ok(GroupedSearchResults::default());
        }
        let mut channels = self.search(term, limit)?;
        let suggestions = self.search_suggestions(term).unwrap_or_default();

        let mut categories: Vec<Category> = Vec::new();
        let mut seen_slugs: std::collections::HashSet<String> = std::collections::HashSet::new();

        for s in &suggestions {
            if s.kind == SearchSuggestionKind::Channel && s.is_verified {
                for ch in &mut channels {
                    if ch.login == s.login {
                        ch.partner = true;
                    }
                }
            } else if s.kind == SearchSuggestionKind::Category
                && !s.slug.is_empty()
                && seen_slugs.insert(s.slug.clone())
                && categories.len() < 8
            {
                if let Ok(cat) = self.category(&s.slug) {
                    categories.push(cat);
                } else {
                    let art = s
                        .box_art_url
                        .as_deref()
                        .map(|u| u.replace("{width}", "360").replace("{height}", "480"));
                    categories.push(Category {
                        slug: s.slug.clone(),
                        name: s.text.clone(),
                        viewers: 0,
                        box_art_url: art,
                        tags: Vec::new(),
                    });
                }
            }
        }

        if categories.len() < 8
            && let Ok(top_cats) = self.top_categories(60)
        {
            let term_lower = term.to_ascii_lowercase();
            for cat in top_cats {
                if categories.len() >= 8 {
                    break;
                }
                if (cat.name.to_ascii_lowercase().contains(&term_lower)
                    || cat.slug.contains(&term_lower))
                    && seen_slugs.insert(cat.slug.clone())
                {
                    categories.push(cat);
                }
            }
        }

        let mut videos: Vec<SearchVideo> = Vec::new();
        for ch in channels.iter().take(2) {
            if videos.len() >= 6 {
                break;
            }
            if let Ok(content) = self.channel_content(&ch.login) {
                for v in content.videos.into_iter().take(3) {
                    if videos.len() >= 6 {
                        break;
                    }
                    videos.push(SearchVideo {
                        id: v.id,
                        title: v.title,
                        channel_login: ch.login.clone(),
                        channel_name: ch.display_name.clone(),
                        game: v.game,
                        views: v.views,
                        duration_secs: v.length_secs,
                        thumbnail_url: v.thumbnail_url,
                        url: v.url,
                    });
                }
            }
        }

        Ok(GroupedSearchResults {
            channels,
            categories,
            videos,
        })
    }

    /// Fetches playable HLS stream qualities for `login`, as the web login if there is one.
    /// A login that fails never stops playback: it goes on anonymously.
    pub fn playback(&self, login: &str) -> Result<Playback, TwitchError> {
        let login = normalize_login(login)?;
        let (token, auth_rejected) = self.playback_token(&login)?;

        check_token_restrictions(&token.value)?;

        // `token` is what Twitch signed for this playback, never the web token.
        let p = next_random_u32() % 9_000_000 + 1_000_000;
        let url = format!(
            "{usher}/api/channel/hls/{login}.m3u8\
             ?sig={sig}&token={tok}&allow_source=true&allow_audio_only=true\
             &fast_bread=true&playlist_include_framerate=true\
             &supported_codecs={codecs}&p={p}&player_backend=mediaplayer",
            usher = self.inner.usher_url,
            sig = percent_encode(&token.signature),
            tok = percent_encode(&token.value),
            // HEVC and AV1 are how the variants above 1080p are offered.
            codecs = percent_encode("av1,h265,h264"),
        );

        let (status, bytes) = http::get(&url, MAX_PLAYLIST_BYTES)?;
        let body = String::from_utf8_lossy(&bytes);
        check_usher_status(status, &body)?;

        let mut identity = playback_identity(&token.value);
        identity.auth_rejected = auth_rejected;
        Ok(Playback {
            qualities: playlist_qualities(&body)?,
            identity,
        })
    }

    /// Fetches playable HLS stream qualities using an anonymous backup `playerType`.
    /// Never sends the user's OAuth token or device ID so Twitch cannot tie ad state
    /// back to the main viewer session.
    pub fn playback_backup(
        &self,
        login: &str,
        profile: BackupPlayerType,
    ) -> Result<Playback, TwitchError> {
        let login = normalize_login(login)?;
        const QUERY: &str = "query($login: String!, $pt: String!) { \
            streamPlaybackAccessToken( \
                channelName: $login, \
                params: { platform: \"web\", playerBackend: \"mediaplayer\", playerType: $pt } \
            ) { value signature } \
        }";
        let resp: GqlResponse<PlaybackTokenData> = self.gql_query_with_device_id(
            QUERY,
            json!({ "login": login, "pt": profile.as_str() }),
            None,
        )?;
        let Some(token) = resp.data.and_then(|d| d.stream_playback_access_token) else {
            return Err(gql_failure(&resp.errors).unwrap_or(TwitchError::NotFound));
        };
        check_token_restrictions(&token.value)?;

        let p = next_random_u32() % 9_000_000 + 1_000_000;
        let url = format!(
            "{usher}/api/channel/hls/{login}.m3u8\
             ?sig={sig}&token={tok}&allow_source=true&allow_audio_only=true\
             &fast_bread=true&playlist_include_framerate=true\
             &supported_codecs={codecs}&p={p}&player_backend=mediaplayer",
            usher = self.inner.usher_url,
            sig = percent_encode(&token.signature),
            tok = percent_encode(&token.value),
            codecs = percent_encode("av1,h265,h264"),
        );

        let (status, bytes) = http::get(&url, MAX_PLAYLIST_BYTES)?;
        let body = String::from_utf8_lossy(&bytes);
        check_usher_status(status, &body)?;

        let mut identity = playback_identity(&token.value);
        identity.auth_rejected = false;
        Ok(Playback {
            qualities: playlist_qualities(&body)?,
            identity,
        })
    }

    /// The signed token Usher wants, and whether the web login was refused on the way.
    fn playback_token(&self, login: &str) -> Result<(GqlPlaybackToken, bool), TwitchError> {
        const QUERY: &str = "query($login: String!) { \
            streamPlaybackAccessToken( \
                channelName: $login, \
                params: { platform: \"web\", playerBackend: \"mediaplayer\", playerType: \"site\" } \
            ) { value signature } \
        }";
        let variables = json!({ "login": login });

        let mut auth_rejected = false;
        if let Some(auth) = self.web_auth() {
            match self.authed_query::<PlaybackTokenData>(&auth, None, QUERY, variables.clone()) {
                Ok(resp) => {
                    if let Some(token) = resp.data.and_then(|d| d.stream_playback_access_token) {
                        return Ok((token, false));
                    }
                }
                Err(e) => auth_rejected = e == WebError::AuthRejected,
            }
        }

        let resp: GqlResponse<PlaybackTokenData> =
            self.gql_query_with_device_id(QUERY, variables, self.device_id())?;
        match resp.data.and_then(|d| d.stream_playback_access_token) {
            Some(token) => Ok((token, auth_rejected)),
            // Offline channels get a token too (Usher then says 404).
            None => Err(gql_failure(&resp.errors).unwrap_or(TwitchError::NotFound)),
        }
    }

    /// Fetches global badges merged with channel broadcast badges for `login`.
    pub fn badges(&self, login: &str) -> Result<BadgeMap, TwitchError> {
        let login = normalize_login(login)?;
        const QUERY: &str = "query($login: String!) { \
            badges { setID version title imageURL(size: NORMAL) } \
            user(login: $login) { broadcastBadges { setID version title imageURL(size: NORMAL) } } \
        }";

        let resp: GqlResponse<BadgesData> =
            self.gql_query(QUERY, json!({ "login": login }))?;

        let Some(data) = resp.data else {
            return Err(gql_failure(&resp.errors)
                .unwrap_or_else(|| TwitchError::Protocol("no badges in response".into())));
        };

        let mut map: HashMap<BadgeKey, BadgeValue> = HashMap::new();

        // Channel badges come last and replace global ones with the same key.
        let channel = data.user.and_then(|u| u.broadcast_badges).unwrap_or_default();
        for b in data.badges.unwrap_or_default().into_iter().chain(channel).flatten() {
            if let (Some(set), Some(version), Some(url)) = (b.set_id, b.version, b.image_url)
                && !set.is_empty()
                && !version.is_empty()
                && !url.is_empty()
            {
                let title = b.title.unwrap_or_default();
                map.insert(
                    (set.into_boxed_str(), version.into_boxed_str()),
                    (url.into_boxed_str(), title.into_boxed_str()),
                );
            }
        }

        Ok(BadgeMap::from_entries(map))
    }

    /// Fetches global + channel emotes from 7TV, BTTV, and FFZ.
    ///
    /// The providers are queried in parallel; a failing one is silently skipped.
    /// Precedence on equal names: channel over global, then 7TV, BTTV, FFZ.
    pub fn third_party_emotes(&self, channel_id: &str) -> EmoteMap {
        let id = Some(channel_id)
            .filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()));

        type Provider = fn(&TwitchClient, Option<&str>) -> (EmoteList, EmoteList);
        let providers: [Provider; 3] = [
            |c, id| {
                (
                    c.cached_global(|g| &mut g.ffz, fetch_ffz_global),
                    id.and_then(|i| fetch_ffz_channel(i).ok()).unwrap_or_default(),
                )
            },
            |c, id| {
                (
                    c.cached_global(|g| &mut g.bttv, fetch_bttv_global),
                    id.and_then(|i| fetch_bttv_channel(i).ok()).unwrap_or_default(),
                )
            },
            |c, id| {
                (
                    c.cached_global(|g| &mut g.seven_tv, fetch_7tv_global),
                    id.and_then(|i| fetch_7tv_channel(i).ok()).unwrap_or_default(),
                )
            },
        ];

        let results: Vec<(EmoteList, EmoteList)> = thread::scope(|scope| {
            let handles = providers.map(|provider| {
                thread::Builder::new()
                    .stack_size(FETCH_STACK_SIZE)
                    .spawn_scoped(scope, move || provider(self, id))
                    .ok()
            });
            handles
                .into_iter()
                .map(|h| h.and_then(|h| h.join().ok()).unwrap_or_default())
                .collect()
        });

        let (globals, channels): (Vec<_>, Vec<_>) = results.into_iter().unzip();
        let mut combined: HashMap<Box<str>, Box<str>> = HashMap::new();
        combined.extend(globals.into_iter().flatten());
        combined.extend(channels.into_iter().flatten());
        EmoteMap::from_map(combined)
    }

    fn cached_global(
        &self,
        slot: fn(&mut GlobalEmotesCache) -> &mut Option<(Instant, EmoteList)>,
        fetch: fn() -> Result<EmoteList, TwitchError>,
    ) -> EmoteList {
        if let Ok(mut cache) = self.inner.global_emotes.lock()
            && let Some((at, list)) = slot(&mut cache)
            && at.elapsed() < GLOBAL_CACHE_TTL
        {
            return list.clone();
        }
        let fetched = fetch().unwrap_or_default();
        if !fetched.is_empty()
            && let Ok(mut cache) = self.inner.global_emotes.lock()
        {
            *slot(&mut cache) = Some((Instant::now(), fetched.clone()));
        }
        fetched
    }

    /// One POST to the GQL address. Redirects are never followed (see [`http::agent_for`]),
    /// so `headers` cannot end up anywhere else.
    pub(crate) fn send_gql(
        &self,
        query: &str,
        variables: Value,
        headers: &[(&str, String)],
    ) -> Result<(u16, Vec<u8>), TwitchError> {
        let payload = json!({
            "query": query,
            "variables": variables,
        });
        self.send_gql_payload(payload, headers)
    }

    /// As [`Self::send_gql`], with the whole request body given.
    pub(crate) fn send_gql_payload(
        &self,
        payload: Value,
        headers: &[(&str, String)],
    ) -> Result<(u16, Vec<u8>), TwitchError> {
        let body_bytes = serde_json::to_vec(&payload)
            .map_err(|e| TwitchError::Protocol(format!("serialize gql: {e}")))?;

        let mut request = http::agent_for(&self.inner.gql_url)
            .post(&self.inner.gql_url)
            .header("Client-ID", TWITCH_CLIENT_ID)
            .header("Accept-Language", "sv-SE,sv;q=0.9")
            .header("Content-Type", "application/json");
        for (name, value) in headers {
            let mut value = ureq::http::HeaderValue::from_str(value)
                .map_err(|_| TwitchError::Protocol("invalid GQL header".into()))?;
            value.set_sensitive(true);
            request = request.header(*name, value);
        }
        let resp = request.send(&body_bytes).map_err(http::map_ureq_error)?;

        let status = resp.status().as_u16();
        let bytes = http::read_limited_body(resp.into_body(), MAX_GQL_BYTES)?;
        Ok((status, bytes))
    }

    /// An anonymous query.
    fn gql_query<T: for<'de> Deserialize<'de>>(
        &self,
        query: &str,
        variables: Value,
    ) -> Result<GqlResponse<T>, TwitchError> {
        self.gql_query_with_device_id(query, variables, None)
    }

    fn gql_query_with_device_id<T: for<'de> Deserialize<'de>>(
        &self,
        query: &str,
        variables: Value,
        device_id: Option<String>,
    ) -> Result<GqlResponse<T>, TwitchError> {
        let header = device_id.map(|id| ("X-Device-Id", id));
        let (status, bytes) = self.send_gql(query, variables, header.as_slice())?;

        if !(200..300).contains(&status) {
            return Err(TwitchError::Protocol(format!("GQL HTTP {status}")));
        }

        let parsed = GqlResponse::parse(&bytes, header.as_ref().map(|(_, id)| id.as_str()))?;

        if parsed.data.is_none()
            && let Some(error) = gql_failure(&parsed.errors)
        {
            return Err(error);
        }

        Ok(parsed)
    }
}

fn channel_info(resp: GqlResponse<ChannelData>) -> Result<ChannelInfo, TwitchError> {
    let Some(user) = resp.data.and_then(|d| d.user) else {
        return Err(gql_failure(&resp.errors).unwrap_or(TwitchError::NotFound));
    };

    // `stream: null` means offline only if fetching the stream did not fail.
    if user.stream.is_none()
        && let Some(error) = resp.errors.iter().flatten().find(|e| e.concerns_stream())
    {
        return Err(error.to_error());
    }

    let live = user.stream.map(|s| {
        let box_art_url = s
            .game
            .as_ref()
            .and_then(|g| g.box_art_url.as_deref())
            .filter(|u| !u.is_empty())
            .map(str::to_string);
        let (game, game_slug) = game_name_and_slug(s.game);
        LiveInfo {
            title: s.title.unwrap_or_default(),
            game,
            game_slug,
            box_art_url,
            tags: extract_freeform_tags(s.freeform_tags),
            viewers: s.viewers_count.unwrap_or(0),
            started_at: s.created_at.unwrap_or_default(),
            broadcast_id: s.id.filter(|id| is_numeric_id(id)).unwrap_or_default(),
        }
    });

    let description = user
        .description
        .unwrap_or_default()
        .chars()
        .take(MAX_DESCRIPTION_CHARS)
        .collect();

    Ok(ChannelInfo {
        id: user.id,
        login: user.login,
        display_name: user.display_name,
        avatar_url: user.profile_image_url.filter(|u| !u.is_empty()),
        followers: user.followers.and_then(|f| f.total_count),
        description,
        partner: user.roles.and_then(|r| r.is_partner).unwrap_or(false),
        last_broadcast: user
            .last_broadcast
            .and_then(|b| b.started_at)
            .filter(|s| !s.is_empty()),
        live,
    })
}

fn stream_cards_from_edges(edges: Vec<GqlStreamEdge>) -> Vec<StreamCard> {
    let mut cards = Vec::with_capacity(edges.len());
    for edge in edges {
        let Some(node) = edge.node else { continue };
        let Some(b) = node.broadcaster else { continue };
        let Some(login) = b.login.filter(|l| is_valid_channel_login(l)) else {
            continue;
        };
        let (game, game_slug) = game_name_and_slug(node.game);
        cards.push(StreamCard {
            display_name: b.display_name.unwrap_or_else(|| login.clone()),
            login,
            title: node.title.unwrap_or_default(),
            game,
            game_slug,
            viewers: node.viewers_count.unwrap_or(0),
            live: true,
            started_at: node.created_at.unwrap_or_default(),
            tags: extract_freeform_tags(node.freeform_tags),
            thumbnail_url: node.preview_image_url.filter(|u| !u.is_empty()),
            avatar_url: b.profile_image_url.filter(|u| !u.is_empty()),
            partner: false,
        });
    }
    cards
}

fn category_from_node(node: GqlGameNode) -> Option<Category> {
    let slug = node.slug?.trim().to_ascii_lowercase();
    if !is_valid_category_slug(&slug) {
        return None;
    }
    let name = node
        .display_name
        .filter(|s| !s.is_empty())
        .or_else(|| node.name.filter(|s| !s.is_empty()))
        .unwrap_or_else(|| slug.clone());
    let tags = sanitize_tags(
        node.tags
            .unwrap_or_default()
            .into_iter()
            .flatten()
            .filter_map(|t| {
                t.localized_name
                    .filter(|s| !s.trim().is_empty())
                    .or(t.tag_name)
            }),
    );
    Some(Category {
        slug,
        name,
        viewers: node.viewers_count.unwrap_or(0),
        box_art_url: node.box_art_url.filter(|u| !u.is_empty()),
        tags,
    })
}

pub(crate) fn sanitize_tags<I>(iter: I) -> Vec<String>
where
    I: IntoIterator<Item = String>,
{
    let mut out = Vec::with_capacity(MAX_TAGS);
    for raw in iter {
        if out.len() >= MAX_TAGS {
            break;
        }
        let cleaned: String = raw
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(MAX_TAG_CHARS)
            .collect();
        if !cleaned.is_empty() {
            out.push(cleaned);
        }
    }
    out
}

fn extract_freeform_tags(tags: Option<Vec<Option<GqlFreeformTag>>>) -> Vec<String> {
    sanitize_tags(
        tags.unwrap_or_default()
            .into_iter()
            .flatten()
            .filter_map(|t| t.name),
    )
}

/// The qualities in a playlist that Usher served with status 200.
fn playlist_qualities(body: &str) -> Result<Vec<Quality>, TwitchError> {
    if !body.starts_with("#EXTM3U") {
        return Err(TwitchError::Protocol(
            "Usher response is not an HLS playlist".to_string(),
        ));
    }
    let qualities = parse_master_playlist(body);
    if qualities.is_empty() {
        // Offline is a 404; this is a playlist we cannot use.
        return Err(TwitchError::Protocol(
            "no playable variant in the playlist".to_string(),
        ));
    }
    Ok(qualities)
}

pub(crate) fn gql_failure(errors: &Option<Vec<GqlError>>) -> Option<TwitchError> {
    Some(errors.as_ref()?.first()?.to_error())
}

fn fetch_json<T: for<'de> Deserialize<'de>>(url: &str) -> Result<T, TwitchError> {
    let (status, bytes) = http::get_api(url, MAX_EMOTE_JSON_BYTES)?;
    if !(200..300).contains(&status) {
        return Err(TwitchError::Protocol(format!("HTTP {status}")));
    }
    serde_json::from_slice(&bytes).map_err(|e| TwitchError::Protocol(format!("emote json: {e}")))
}

fn fetch_7tv_global() -> Result<EmoteList, TwitchError> {
    let set: SevenTvEmoteSet = fetch_json("https://7tv.io/v3/emote-sets/global")?;
    Ok(extract_7tv_emotes(set.emotes))
}

fn fetch_7tv_channel(channel_id: &str) -> Result<EmoteList, TwitchError> {
    let user: SevenTvUser = fetch_json(&format!("https://7tv.io/v3/users/twitch/{channel_id}"))?;
    Ok(user
        .emote_set
        .map(|s| extract_7tv_emotes(s.emotes))
        .unwrap_or_default())
}

fn fetch_bttv_global() -> Result<EmoteList, TwitchError> {
    let emotes: Vec<BttvEmote> = fetch_json("https://api.betterttv.net/3/cached/emotes/global")?;
    Ok(extract_bttv_emotes(emotes))
}

fn fetch_bttv_channel(channel_id: &str) -> Result<EmoteList, TwitchError> {
    let url = format!("https://api.betterttv.net/3/cached/users/twitch/{channel_id}");
    let user: BttvUser = fetch_json(&url)?;
    let mut out = extract_bttv_emotes(user.channel_emotes);
    out.extend(extract_bttv_emotes(user.shared_emotes));
    Ok(out)
}

fn fetch_ffz_global() -> Result<EmoteList, TwitchError> {
    let global: FfzGlobal = fetch_json("https://api.frankerfacez.com/v1/set/global")?;
    let mut out = Vec::new();
    for set_id in global.default_sets {
        if let Some(set) = global.sets.get(&set_id.to_string()) {
            out.extend(extract_ffz_emotes(&set.emoticons));
        }
    }
    Ok(out)
}

fn fetch_ffz_channel(channel_id: &str) -> Result<EmoteList, TwitchError> {
    let url = format!("https://api.frankerfacez.com/v1/room/id/{channel_id}");
    let room: FfzRoom = fetch_json(&url)?;
    let mut out = Vec::new();
    if let Some(set_id) = room.room.and_then(|r| r.set) {
        if let Some(set) = room.sets.get(&set_id.to_string()) {
            out.extend(extract_ffz_emotes(&set.emoticons));
        }
    } else {
        for set in room.sets.values() {
            out.extend(extract_ffz_emotes(&set.emoticons));
        }
    }
    Ok(out)
}

pub(crate) fn normalize_login(login: &str) -> Result<String, TwitchError> {
    let trimmed = login.trim();
    if !is_valid_channel_login(trimmed) {
        return Err(TwitchError::NotFound);
    }
    Ok(trimmed.to_ascii_lowercase())
}

fn normalize_slug(slug: &str) -> Result<String, TwitchError> {
    let trimmed = slug.trim();
    if !is_valid_category_slug(trimmed) {
        return Err(TwitchError::NotFound);
    }
    Ok(trimmed.to_ascii_lowercase())
}

fn game_name_and_slug(game: Option<GqlGame>) -> (String, String) {
    let Some(g) = game else {
        return (String::new(), String::new());
    };
    let name = if let Some(dn) = g.display_name
        && !dn.is_empty()
    {
        dn
    } else {
        g.name.unwrap_or_default()
    };
    let slug = g
        .slug
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| is_valid_category_slug(s))
        .unwrap_or_default();
    (name, slug)
}

fn check_token_restrictions(token_json: &str) -> Result<(), TwitchError> {
    let Ok(val) = serde_json::from_str::<Value>(token_json) else {
        return Ok(());
    };

    if val
        .get("authorization")
        .and_then(|a| a.get("forbidden"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let reason = val
            .get("authorization")
            .and_then(|a| a.get("reason"))
            .and_then(Value::as_str)
            .unwrap_or("forbidden")
            .to_string();
        return Err(TwitchError::Restricted(reason));
    }

    if let Some(geo) = val.get("geoblock_reason").and_then(Value::as_str)
        && !geo.is_empty()
    {
        return Err(TwitchError::Restricted(format!("geoblocked: {geo}")));
    }

    if val
        .get("private")
        .and_then(|p| p.get("allowed_to_view"))
        .and_then(Value::as_bool)
        == Some(false)
    {
        return Err(TwitchError::Restricted("private stream".to_string()));
    }

    Ok(())
}

/// Turns a non-200 answer from Usher into an error. Restrictions are only reported,
/// never worked around.
fn check_usher_status(status: u16, body: &str) -> Result<(), TwitchError> {
    if status == 200 {
        return Ok(());
    }
    // Errors look like `[{"error": "...", "error_code": "...", "type": "error"}]`.
    let code = serde_json::from_str::<Value>(body).ok().and_then(|v| {
        v.get(0)?
            .get("error_code")?
            .as_str()
            .map(|s| s.chars().take(80).collect::<String>())
    });
    match status {
        404 => Err(TwitchError::Offline),
        401 | 403 | 451 => Err(TwitchError::Restricted(
            code.unwrap_or_else(|| format!("Usher HTTP {status}")),
        )),
        _ => Err(TwitchError::Protocol(format!(
            "unexpected Usher HTTP status {status}"
        ))),
    }
}

pub(crate) fn next_random_u32() -> u32 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9E37_79B9_7F4A_7C15);
    let seq = RNG_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut x = nanos ^ seq.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    // SplitMix64 mixing step
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    (x ^ (x >> 31)) as u32
}

// --- GraphQL response DTOs ---

#[derive(Deserialize)]
pub(crate) struct GqlResponse<T> {
    pub(crate) data: Option<T>,
    pub(crate) errors: Option<Vec<GqlError>>,
}

impl<T: for<'de> Deserialize<'de>> GqlResponse<T> {
    pub(crate) fn parse(bytes: &[u8], device_id: Option<&str>) -> Result<Self, TwitchError> {
        let mut parsed: Self = serde_json::from_slice(bytes).map_err(|e| {
            let message = e.to_string();
            let message = match device_id {
                Some(id) => message.replace(id, "<redacted>"),
                None => message,
            };
            TwitchError::Protocol(format!("parse gql json: {message}"))
        })?;
        if let Some(id) = device_id {
            for error in parsed.errors.iter_mut().flatten() {
                error.message = error.message.replace(id, "<redacted>");
            }
        }
        Ok(parsed)
    }
}

#[derive(Deserialize)]
pub(crate) struct GqlError {
    message: String,
    /// Field names and list indices leading to what failed.
    path: Option<Vec<Value>>,
    extensions: Option<GqlExtensions>,
}

#[derive(Deserialize)]
struct GqlExtensions {
    code: Option<String>,
}

impl GqlError {
    pub(crate) fn code(&self) -> Option<&str> {
        self.extensions.as_ref()?.code.as_deref()
    }

    fn to_error(&self) -> TwitchError {
        let message: String = self.message.chars().take(200).collect();
        TwitchError::Protocol(format!("GQL error: {message}"))
    }

    fn concerns_stream(&self) -> bool {
        matches!(
            self.path.as_deref(),
            Some([user, stream, ..]) if user == "user" && stream == "stream"
        )
    }
}

#[derive(Deserialize)]
struct ChannelData {
    user: Option<GqlUser>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GqlUser {
    id: String,
    login: String,
    display_name: String,
    #[serde(rename = "profileImageURL")]
    profile_image_url: Option<String>,
    description: Option<String>,
    roles: Option<GqlUserRoles>,
    followers: Option<GqlFollowers>,
    last_broadcast: Option<GqlLastBroadcast>,
    stream: Option<GqlStream>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GqlUserRoles {
    is_partner: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GqlFollowers {
    total_count: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GqlLastBroadcast {
    started_at: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GqlStream {
    /// Only asked for where the broadcast id is needed.
    id: Option<String>,
    title: Option<String>,
    viewers_count: Option<u64>,
    created_at: Option<String>,
    #[serde(rename = "previewImageURL")]
    preview_image_url: Option<String>,
    freeform_tags: Option<Vec<Option<GqlFreeformTag>>>,
    game: Option<GqlGame>,
}

#[derive(Deserialize)]
struct GqlFreeformTag {
    name: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GqlGame {
    name: Option<String>,
    display_name: Option<String>,
    slug: Option<String>,
    #[serde(rename = "boxArtURL")]
    box_art_url: Option<String>,
}

#[derive(Deserialize)]
struct TopStreamsData {
    streams: Option<GqlStreamConnection>,
}

#[derive(Deserialize)]
struct GqlStreamConnection {
    #[serde(default)]
    edges: Vec<GqlStreamEdge>,
}

#[derive(Deserialize)]
struct GqlStreamEdge {
    node: Option<GqlStreamNode>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GqlStreamNode {
    title: Option<String>,
    viewers_count: Option<u64>,
    created_at: Option<String>,
    #[serde(rename = "previewImageURL")]
    preview_image_url: Option<String>,
    freeform_tags: Option<Vec<Option<GqlFreeformTag>>>,
    broadcaster: Option<GqlBroadcaster>,
    game: Option<GqlGame>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GqlBroadcaster {
    login: Option<String>,
    display_name: Option<String>,
    #[serde(rename = "profileImageURL")]
    profile_image_url: Option<String>,
}

#[derive(Deserialize)]
struct TopGamesData {
    games: Option<GqlGameConnection>,
}

#[derive(Deserialize)]
struct GqlGameConnection {
    #[serde(default)]
    edges: Vec<GqlGameEdge>,
}

#[derive(Deserialize)]
struct GqlGameEdge {
    node: Option<GqlGameNode>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GqlGameNode {
    slug: Option<String>,
    name: Option<String>,
    display_name: Option<String>,
    viewers_count: Option<u64>,
    #[serde(rename = "boxArtURL")]
    box_art_url: Option<String>,
    tags: Option<Vec<Option<GqlContentTag>>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GqlContentTag {
    localized_name: Option<String>,
    tag_name: Option<String>,
}

#[derive(Deserialize)]
struct GameBySlugData {
    game: Option<GqlGameNode>,
}

#[derive(Deserialize)]
struct GameStreamsData {
    game: Option<GqlGameWithStreams>,
}

#[derive(Deserialize)]
struct GqlGameWithStreams {
    streams: Option<GqlStreamConnection>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SearchUsersData {
    search_users: Option<GqlSearchUsersConnection>,
}

#[derive(Deserialize)]
struct GqlSearchUsersConnection {
    #[serde(default)]
    edges: Vec<GqlSearchUserEdge>,
}

#[derive(Deserialize)]
struct GqlSearchUserEdge {
    node: Option<GqlSearchUserNode>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GqlSearchUserNode {
    login: Option<String>,
    display_name: Option<String>,
    #[serde(rename = "profileImageURL")]
    profile_image_url: Option<String>,
    stream: Option<GqlStream>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PlaybackTokenData {
    stream_playback_access_token: Option<GqlPlaybackToken>,
}

#[derive(Deserialize)]
struct GqlPlaybackToken {
    value: String,
    signature: String,
}

#[derive(Deserialize)]
struct BadgesData {
    badges: Option<Vec<Option<GqlBadge>>>,
    user: Option<GqlBadgeUser>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GqlBadgeUser {
    broadcast_badges: Option<Vec<Option<GqlBadge>>>,
}

#[derive(Deserialize)]
struct GqlBadge {
    #[serde(rename = "setID")]
    set_id: Option<String>,
    version: Option<String>,
    title: Option<String>,
    #[serde(rename = "imageURL")]
    image_url: Option<String>,
}

// --- Third-party emote DTOs ---

#[derive(Deserialize)]
struct SevenTvUser {
    emote_set: Option<SevenTvEmoteSet>,
}

#[derive(Deserialize)]
struct SevenTvEmoteSet {
    #[serde(default)]
    emotes: Vec<SevenTvActiveEmote>,
}

#[derive(Deserialize)]
struct SevenTvActiveEmote {
    name: String,
    data: Option<SevenTvEmoteData>,
}

#[derive(Deserialize)]
struct SevenTvEmoteData {
    host: Option<SevenTvHost>,
}

#[derive(Deserialize)]
struct SevenTvHost {
    url: String,
    #[serde(default)]
    files: Vec<SevenTvFile>,
}

#[derive(Deserialize)]
struct SevenTvFile {
    name: String,
    #[serde(default)]
    static_name: String,
    #[serde(default)]
    format: String,
}

fn extract_7tv_emotes(emotes: Vec<SevenTvActiveEmote>) -> Vec<(Box<str>, Box<str>)> {
    let mut out = Vec::with_capacity(emotes.len());
    for emote in emotes {
        if emote.name.is_empty() {
            continue;
        }
        let Some(host) = emote.data.and_then(|d| d.host) else {
            continue;
        };
        let base = normalize_https_url(&host.url);
        if base.is_empty() {
            continue;
        }
        let filename = pick_7tv_1x(&host.files);
        let url = format!("{base}/{filename}");
        out.push((emote.name.into_boxed_str(), url.into_boxed_str()));
    }
    out
}

fn pick_7tv_1x(files: &[SevenTvFile]) -> &str {
    fn pick_file(f: &SevenTvFile) -> &str {
        if !f.name.is_empty() {
            &f.name
        } else if !f.static_name.is_empty() {
            &f.static_name
        } else {
            "1x.webp"
        }
    }
    // Prefer 1x WEBP (animated or static, e.g. `1x.webp`).
    if let Some(f) = files
        .iter()
        .find(|f| f.name == "1x.webp" || (f.name.starts_with("1x") && f.format == "WEBP"))
    {
        return pick_file(f);
    }
    // Next prefer 1x PNG.
    if let Some(f) = files
        .iter()
        .find(|f| f.name == "1x.png" || (f.name.starts_with("1x") && f.format == "PNG"))
    {
        return pick_file(f);
    }
    // Fallback to any WEBP/PNG file.
    if let Some(f) = files
        .iter()
        .find(|f| f.format == "WEBP" || f.format == "PNG")
    {
        return pick_file(f);
    }
    "1x.webp"
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BttvUser {
    #[serde(default)]
    channel_emotes: Vec<BttvEmote>,
    #[serde(default)]
    shared_emotes: Vec<BttvEmote>,
}

#[derive(Deserialize)]
struct BttvEmote {
    id: String,
    code: String,
}

fn extract_bttv_emotes(emotes: Vec<BttvEmote>) -> Vec<(Box<str>, Box<str>)> {
    let mut out = Vec::with_capacity(emotes.len());
    for emote in emotes {
        if emote.code.is_empty()
            || emote.id.is_empty()
            || !emote.id.bytes().all(|b| b.is_ascii_alphanumeric())
        {
            continue;
        }
        let url = format!("https://cdn.betterttv.net/emote/{}/1x.webp", emote.id);
        out.push((emote.code.into_boxed_str(), url.into_boxed_str()));
    }
    out
}

#[derive(Deserialize)]
struct FfzGlobal {
    #[serde(default)]
    default_sets: Vec<u64>,
    #[serde(default)]
    sets: HashMap<String, FfzSet>,
}

#[derive(Deserialize)]
struct FfzRoom {
    room: Option<FfzRoomInfo>,
    #[serde(default)]
    sets: HashMap<String, FfzSet>,
}

#[derive(Deserialize)]
struct FfzRoomInfo {
    set: Option<u64>,
}

#[derive(Deserialize)]
struct FfzSet {
    #[serde(default)]
    emoticons: Vec<FfzEmoticon>,
}

#[derive(Deserialize)]
struct FfzEmoticon {
    name: String,
    #[serde(default)]
    urls: HashMap<String, String>,
}

fn extract_ffz_emotes(emoticons: &[FfzEmoticon]) -> Vec<(Box<str>, Box<str>)> {
    let mut out = Vec::with_capacity(emoticons.len());
    for emote in emoticons {
        if emote.name.is_empty() {
            continue;
        }
        let picked = emote
            .urls
            .get("1")
            .or_else(|| emote.urls.get("2"))
            .or_else(|| emote.urls.get("4"));
        let Some(raw_url) = picked else { continue };
        let url = normalize_https_url(raw_url);
        if !url.is_empty() {
            out.push((emote.name.clone().into_boxed_str(), url.into_boxed_str()));
        }
    }
    out
}

fn normalize_https_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if let Some(rest) = trimmed.strip_prefix("//") {
        format!("https://{rest}")
    } else if trimmed.starts_with("https://") {
        trimmed.to_string()
    } else {
        String::new()
    }
}

fn parse_rgb_hex(raw: &str) -> Option<[u8; 3]> {
    let hex = raw.trim().strip_prefix('#')?;
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
    Some([r, g, b])
}

fn non_empty_str<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn truncate_card_text(raw: &str, max_chars: usize) -> String {
    let mut chars = raw.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{collected}…")
    } else {
        collected
    }
}

/// Parses a `channel_chat_cards` GQL `data` object into [`ChannelChatCards`].
pub(crate) fn parse_channel_chat_cards(data: &Value) -> ChannelChatCards {
    let channel = data.get("channel");
    let user = data.get("user");

    let pinned = channel
        .and_then(|c| c.pointer("/pinnedChatMessages/edges/0/node"))
        .and_then(|node| {
            let msg = node.get("pinnedMessage")?;
            let text = msg
                .pointer("/content/text")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())?;
            let sender = msg.get("sender");
            let sender_name = sender
                .and_then(|s| non_empty_str(s, "displayName").or_else(|| non_empty_str(s, "login")))
                .unwrap_or("")
                .to_string();
            let sender_color = sender
                .and_then(|s| non_empty_str(s, "chatColor"))
                .and_then(parse_rgb_hex);
            let pinned_by = node
                .get("pinnedBy")
                .and_then(|p| non_empty_str(p, "displayName").or_else(|| non_empty_str(p, "login")))
                .unwrap_or("")
                .to_string();
            let id = non_empty_str(node, "id")
                .or_else(|| non_empty_str(msg, "id"))
                .unwrap_or("pinned")
                .to_string();
            Some(PinnedChatCard {
                id,
                sender_name,
                sender_color,
                pinned_by,
                text: truncate_card_text(text, 500),
            })
        });

    let parse_prediction = |ev: &Value| -> Option<PredictionCard> {
        let id = non_empty_str(ev, "id")?.to_string();
        let title = non_empty_str(ev, "title")?.to_string();
        let status = non_empty_str(ev, "status")
            .unwrap_or("ACTIVE")
            .to_ascii_uppercase();
        let created_at = non_empty_str(ev, "createdAt").unwrap_or("").to_string();
        let locked_at = non_empty_str(ev, "lockedAt").map(str::to_string);
        let window_secs = ev
            .get("predictionWindowSeconds")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            .min(u32::MAX as u64) as u32;
        let outcomes = ev
            .get("outcomes")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .take(8)
                    .filter_map(|o| {
                        let oid = non_empty_str(o, "id")?.to_string();
                        let otitle = non_empty_str(o, "title")?.to_string();
                        let color = non_empty_str(o, "color")
                            .unwrap_or("PURPLE")
                            .to_ascii_uppercase();
                        let users = o.get("totalUsers").and_then(Value::as_u64).unwrap_or(0);
                        let points = o.get("totalPoints").and_then(Value::as_u64).unwrap_or(0);
                        Some(PredictionOutcome {
                            id: oid,
                            title: truncate_card_text(&otitle, 80),
                            color,
                            users,
                            points,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        Some(PredictionCard {
            id,
            title: truncate_card_text(&title, 120),
            status,
            created_at,
            locked_at,
            window_secs,
            outcomes,
        })
    };

    let prediction = channel
        .and_then(|c| c.get("activePredictionEvents"))
        .and_then(Value::as_array)
        .and_then(|arr| arr.iter().find_map(parse_prediction))
        .or_else(|| {
            channel
                .and_then(|c| c.get("lockedPredictionEvents"))
                .and_then(Value::as_array)
                .and_then(|arr| arr.iter().find_map(parse_prediction))
        });

    let poll = user.and_then(|u| u.get("viewablePoll")).and_then(|p| {
        let id = non_empty_str(p, "id")?.to_string();
        let title = non_empty_str(p, "title")?.to_string();
        let status = non_empty_str(p, "status")?.to_ascii_uppercase();
        if status != "ACTIVE" && status != "COMPLETED" {
            return None;
        }
        let duration_secs = p
            .get("durationSeconds")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            .min(u32::MAX as u64) as u32;
        let remaining_ms = p
            .get("remainingDurationMilliseconds")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let started_at = non_empty_str(p, "startedAt").unwrap_or("").to_string();
        let ended_at = non_empty_str(p, "endedAt").map(str::to_string);
        let choices = p
            .get("choices")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .take(8)
                    .filter_map(|c| {
                        let cid = non_empty_str(c, "id")?.to_string();
                        let ctitle = non_empty_str(c, "title")?.to_string();
                        let votes = c.get("totalVoters").and_then(Value::as_u64).unwrap_or(0);
                        Some(PollChoice {
                            id: cid,
                            title: truncate_card_text(&ctitle, 80),
                            votes,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        Some(PollCard {
            id,
            title: truncate_card_text(&title, 120),
            status,
            duration_secs,
            remaining_ms,
            started_at,
            ended_at,
            choices,
        })
    });

    let hype_train = channel
        .and_then(|c| c.pointer("/hypeTrain/execution"))
        .and_then(|ex| {
            let id = non_empty_str(ex, "id")?.to_string();
            let progress = ex.get("progress")?;
            let level = progress
                .pointer("/level/value")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                .min(u32::MAX as u64) as u32;
            if level == 0 {
                return None;
            }
            let progression = progress.get("progression").and_then(Value::as_u64).unwrap_or(0);
            let goal = progress
                .get("goal")
                .and_then(Value::as_u64)
                .or_else(|| progress.pointer("/level/goal").and_then(Value::as_u64))
                .unwrap_or(0);
            let total = progress.get("total").and_then(Value::as_u64).unwrap_or(0);
            let expires_at = non_empty_str(ex, "expiresAt").unwrap_or("").to_string();
            Some(HypeTrainCard {
                id,
                level,
                progression,
                goal,
                total,
                expires_at,
            })
        });

    let raid = user.and_then(|u| u.get("raid")).and_then(|r| {
        let target = r.get("targetChannel")?;
        let target_login = non_empty_str(target, "login")?.to_ascii_lowercase();
        if !is_valid_channel_login(&target_login) {
            return None;
        }
        let target_name = non_empty_str(target, "displayName")
            .unwrap_or(&target_login)
            .to_string();
        let id = non_empty_str(r, "id")
            .unwrap_or(&target_login)
            .to_string();
        let viewer_count = r.get("viewerCount").and_then(Value::as_u64).unwrap_or(0);
        Some(RaidCard {
            id,
            target_login,
            target_name,
            viewer_count,
        })
    });

    ChannelChatCards {
        pinned,
        prediction,
        poll,
        hype_train,
        raid,
    }
}

fn sanitize_about_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 512
        || trimmed
            .chars()
            .any(|c| c.is_ascii_control() || c.is_whitespace())
    {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("https://") || lower.starts_with("http://") {
        Some(trimmed.to_string())
    } else {
        None
    }
}

pub(crate) fn parse_channel_about_payload(data: &Value) -> ChannelAbout {
    let Some(user) = data.get("user").filter(|v| v.is_object()) else {
        return ChannelAbout::default();
    };
    let mut out = ChannelAbout::default();

    if let Some(team) = user.get("primaryTeam").filter(|v| v.is_object()) {
        out.team_slug = team
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_string();
        out.team_name = team
            .get("displayName")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| out.team_slug.clone());
    }

    if let Some(socials) = user
        .get("channel")
        .and_then(|c| c.get("socialMedias"))
        .and_then(Value::as_array)
    {
        for item in socials {
            if out.social_links.len() >= 8 {
                break;
            }
            let Some(url) = item
                .get("url")
                .and_then(Value::as_str)
                .and_then(sanitize_about_url)
            else {
                continue;
            };
            let title = item
                .get("title")
                .and_then(Value::as_str)
                .or_else(|| item.get("name").and_then(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("Länk")
                .chars()
                .take(40)
                .collect::<String>();
            out.social_links.push(SocialLink { title, url });
        }
    }

    if let Some(panels) = user.get("panels").and_then(Value::as_array) {
        for item in panels {
            if out.panels.len() >= 12 {
                break;
            }
            let title = item
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default()
                .chars()
                .take(80)
                .collect::<String>();
            let description = item
                .get("description")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default()
                .chars()
                .take(400)
                .collect::<String>();
            if title.is_empty() && description.is_empty() {
                continue;
            }
            let link_url = item
                .get("linkURL")
                .and_then(Value::as_str)
                .and_then(sanitize_about_url);
            let id = item
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default()
                .to_string();
            out.panels.push(ChannelPanel {
                id,
                title,
                description,
                link_url,
            });
        }
    }

    out
}

pub(crate) fn parse_content_labels_payload(data: &Value) -> Vec<ContentLabel> {
    let Some(arr) = data
        .get("user")
        .and_then(|u| u.get("stream"))
        .and_then(|s| s.get("contentClassificationLabels"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in arr {
        if out.len() >= 8 {
            break;
        }
        let id = item
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_string();
        let name = item
            .get("localizedName")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_string();
        if id.is_empty() {
            continue;
        }
        out.push(ContentLabel { id, name });
    }
    out
}

pub(crate) fn parse_chat_rules_payload(data: &Value) -> Vec<String> {
    let Some(arr) = data
        .get("user")
        .and_then(|u| u.get("chatSettings"))
        .and_then(|c| c.get("rules"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in arr {
        if out.len() >= 12 {
            break;
        }
        let Some(text) = item.as_str() else {
            continue;
        };
        let clean = truncate_chars(text, 200);
        if !clean.is_empty() {
            out.push(clean);
        }
    }
    out
}

fn valid_https_url(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.starts_with("https://") && trimmed.len() <= 2048 {
        Some(trimmed.to_string())
    } else {
        None
    }
}

fn valid_clip_slug(slug: &str) -> bool {
    !slug.is_empty()
        && slug.len() <= 200
        && slug
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn truncate_chars(raw: &str, max_chars: usize) -> String {
    let trimmed = raw.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_string()
    } else {
        trimmed.chars().take(max_chars).collect()
    }
}

pub(crate) fn parse_channel_offline_host_payload(data: &Value, content: &mut ChannelContent) {
    let Some(user) = data.get("user") else {
        return;
    };
    content.offline_image_url = valid_https_url(user.get("offlineImageURL").and_then(Value::as_str));

    if let Some(hosting) = user.get("hosting")
        && let Some(stream) = hosting.get("stream").filter(|s| !s.is_null())
        && let Some(login) = hosting
            .get("login")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|l| is_valid_channel_login(l))
    {
        let display_name = hosting
            .get("displayName")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(login)
            .to_string();
        let title = stream
            .get("title")
            .and_then(Value::as_str)
            .map(|s| truncate_chars(s, 140))
            .unwrap_or_default();
        let game = stream
            .get("game")
            .and_then(|g| g.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_string();
        let viewers = stream
            .get("viewersCount")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        content.hosting = Some(HostedChannel {
            login: login.to_ascii_lowercase(),
            display_name,
            title,
            game,
            viewers,
        });
    } else {
        content.hosting = None;
    }
}

pub(crate) fn parse_channel_schedule_payload(data: &Value) -> Vec<ScheduleSegment> {
    let Some(segments) = data
        .get("user")
        .and_then(|u| u.get("channel"))
        .and_then(|c| c.get("schedule"))
        .and_then(|s| s.get("segments"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for seg in segments {
        if out.len() >= 7 {
            break;
        }
        let start_at = seg
            .get("startAt")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_string();
        if start_at.is_empty() {
            continue;
        }
        let id = seg
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_string();
        let title = seg
            .get("title")
            .and_then(Value::as_str)
            .map(|s| truncate_chars(s, 120))
            .unwrap_or_default();
        let end_at = seg
            .get("endAt")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_string();
        out.push(ScheduleSegment {
            id,
            title,
            start_at,
            end_at,
        });
    }
    out
}

pub(crate) fn parse_channel_videos_payload(data: &Value) -> Vec<ChannelVideo> {
    let Some(edges) = data
        .get("user")
        .and_then(|u| u.get("videos"))
        .and_then(|v| v.get("edges"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for edge in edges {
        if out.len() >= 8 {
            break;
        }
        let Some(node) = edge.get("node") else {
            continue;
        };
        let Some(id) = node
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| is_numeric_id(id))
        else {
            continue;
        };
        let title = node
            .get("title")
            .and_then(Value::as_str)
            .map(|s| truncate_chars(s, 140))
            .unwrap_or_default();
        let length_secs = node
            .get("lengthSeconds")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let views = node.get("viewCount").and_then(Value::as_u64).unwrap_or(0);
        let published_at = node
            .get("publishedAt")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_string();
        let game = node
            .get("game")
            .and_then(|g| g.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_string();
        let thumbnail_url =
            valid_https_url(node.get("previewThumbnailURL").and_then(Value::as_str))
                .filter(|u| !u.contains("_404/404_processing"));
        out.push(ChannelVideo {
            id: id.to_string(),
            title,
            length_secs,
            views,
            published_at,
            game,
            thumbnail_url,
            url: format!("https://www.twitch.tv/videos/{id}"),
        });
    }
    out
}

pub(crate) fn parse_channel_clips_payload(data: &Value) -> Vec<ChannelClip> {
    let Some(edges) = data
        .get("user")
        .and_then(|u| u.get("clips"))
        .and_then(|c| c.get("edges"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for edge in edges {
        if out.len() >= 8 {
            break;
        }
        let Some(node) = edge.get("node") else {
            continue;
        };
        let Some(slug) = node
            .get("slug")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| valid_clip_slug(s))
        else {
            continue;
        };
        let id = node
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_string();
        let title = node
            .get("title")
            .and_then(Value::as_str)
            .map(|s| truncate_chars(s, 140))
            .unwrap_or_default();
        let duration_secs = node
            .get("durationSeconds")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let views = node.get("viewCount").and_then(Value::as_u64).unwrap_or(0);
        let created_at = node
            .get("createdAt")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_string();
        let game = node
            .get("game")
            .and_then(|g| g.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_string();
        let thumbnail_url = valid_https_url(node.get("thumbnailURL").and_then(Value::as_str));
        let url = valid_https_url(node.get("url").and_then(Value::as_str))
            .filter(|u| {
                u.starts_with("https://clips.twitch.tv/")
                    || u.starts_with("https://www.twitch.tv/")
            })
            .unwrap_or_else(|| format!("https://clips.twitch.tv/{slug}"));
        out.push(ChannelClip {
            id,
            slug: slug.to_string(),
            title,
            duration_secs,
            views,
            created_at,
            game,
            thumbnail_url,
            url,
        });
    }
    out
}

pub(crate) fn parse_search_suggestions_payload(data: &Value) -> Vec<SearchSuggestion> {
    let Some(edges) = data
        .get("searchSuggestions")
        .and_then(|s| s.get("edges"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(edges.len().min(10));
    for edge in edges {
        let Some(node) = edge.get("node") else {
            continue;
        };
        let Some(text) = node
            .get("text")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let content = node.get("content").filter(|c| !c.is_null());
        let typename = content
            .and_then(|c| c.get("__typename"))
            .and_then(Value::as_str)
            .unwrap_or("");
        match typename {
            "SearchSuggestionChannel" => {
                let Some(login) = content
                    .and_then(|c| c.get("login"))
                    .and_then(Value::as_str)
                    .map(|l| l.trim().to_ascii_lowercase())
                    .filter(|l| is_valid_channel_login(l))
                else {
                    continue;
                };
                out.push(SearchSuggestion {
                    kind: SearchSuggestionKind::Channel,
                    text: text.to_string(),
                    login,
                    slug: String::new(),
                    is_live: content
                        .and_then(|c| c.get("isLive"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    is_verified: content
                        .and_then(|c| c.get("isVerified"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    box_art_url: None,
                });
            }
            "SearchSuggestionCategory" => {
                let slug = slugify_category_name(text);
                if slug.is_empty() || !is_valid_category_slug(&slug) {
                    continue;
                }
                let raw_art = content
                    .and_then(|c| c.get("boxArtURL"))
                    .and_then(Value::as_str)
                    .filter(|u| u.starts_with("https://static-cdn.jtvnw.net/"))
                    .map(str::to_string);
                out.push(SearchSuggestion {
                    kind: SearchSuggestionKind::Category,
                    text: text.to_string(),
                    login: String::new(),
                    slug,
                    is_live: false,
                    is_verified: false,
                    box_art_url: raw_art,
                });
            }
            _ => {
                out.push(SearchSuggestion {
                    kind: SearchSuggestionKind::Query,
                    text: text.to_string(),
                    login: String::new(),
                    slug: String::new(),
                    is_live: false,
                    is_verified: false,
                    box_art_url: None,
                });
            }
        }
        if out.len() >= 10 {
            break;
        }
    }
    out
}

pub(crate) fn parse_user_profile_payload(data: &Value) -> Option<UserProfile> {
    let user = data.get("user").filter(|u| !u.is_null())?;
    let login = user
        .get("login")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|l| is_valid_channel_login(l))?
        .to_ascii_lowercase();
    let id = user
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_string();
    let display_name = user
        .get("displayName")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&login)
        .to_string();
    let avatar_url = valid_https_url(user.get("profileImageURL").and_then(Value::as_str));
    let created_at = user
        .get("createdAt")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_string();
    let description = user
        .get("description")
        .and_then(Value::as_str)
        .map(|s| truncate_chars(s, 240))
        .unwrap_or_default();
    let partner = user
        .get("roles")
        .and_then(|r| r.get("isPartner"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Some(UserProfile {
        id,
        login,
        display_name,
        avatar_url,
        created_at,
        description,
        partner,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn badge_map_lookup_and_override() {
        let mut raw = HashMap::new();
        raw.insert(
            ("moderator".into(), "1".into()),
            "https://static-cdn.jtvnw.net/badges/v1/mod/1".into(),
        );
        raw.insert(
            ("subscriber".into(), "0".into()),
            "https://static-cdn.jtvnw.net/badges/v1/sub0/1".into(),
        );
        raw.insert(
            ("subscriber".into(), "12".into()),
            "https://static-cdn.jtvnw.net/badges/v1/sub12/1".into(),
        );
        let map = BadgeMap::from_map(raw);
        assert_eq!(map.len(), 3);
        assert_eq!(
            map.get("moderator", "1"),
            Some("https://static-cdn.jtvnw.net/badges/v1/mod/1")
        );
        assert_eq!(
            map.get("subscriber", "12"),
            Some("https://static-cdn.jtvnw.net/badges/v1/sub12/1")
        );
        assert_eq!(map.get("subscriber", "6"), None);
    }

    #[test]
    fn badge_map_stores_and_returns_titles() {
        let mut raw = HashMap::new();
        raw.insert(
            ("moderator".into(), "1".into()),
            (
                "https://static-cdn.jtvnw.net/badges/v1/mod/1".into(),
                "Moderator".into(),
            ),
        );
        raw.insert(
            ("subscriber".into(), "12".into()),
            (
                "https://static-cdn.jtvnw.net/badges/v1/sub12/1".into(),
                "1-Year Subscriber".into(),
            ),
        );
        raw.insert(
            ("vip".into(), "1".into()),
            (
                "https://static-cdn.jtvnw.net/badges/v1/vip/1".into(),
                "".into(),
            ),
        );
        let map = BadgeMap::from_entries(raw);
        assert_eq!(map.title("moderator", "1"), Some("Moderator"));
        assert_eq!(map.title("subscriber", "12"), Some("1-Year Subscriber"));
        assert_eq!(map.title("vip", "1"), None);
    }

    #[test]
    fn seven_tv_prefers_1x_webp_name_over_static_name() {
        let files = vec![
            SevenTvFile {
                name: "1x.webp".into(),
                static_name: "1x_static.webp".into(),
                format: "WEBP".into(),
            },
            SevenTvFile {
                name: "1x.png".into(),
                static_name: "1x.png".into(),
                format: "PNG".into(),
            },
        ];
        assert_eq!(pick_7tv_1x(&files), "1x.webp");

        let fallback = vec![SevenTvFile {
            name: String::new(),
            static_name: "1x_static.webp".into(),
            format: "WEBP".into(),
        }];
        assert_eq!(pick_7tv_1x(&fallback), "1x_static.webp");
    }

    #[test]
    fn bttv_uses_non_static_1x_webp_for_animated_and_static_emotes() {
        let emotes: Vec<BttvEmote> = serde_json::from_str(
            r#"[
                {"id": "5f1b0186cf6d2144653d2970", "code": "catJAM", "animated": true},
                {"id": "5e9c6c187e090362f8b0b9e8", "code": "KEKW", "animated": false}
            ]"#,
        )
        .unwrap();
        let extracted = extract_bttv_emotes(emotes);
        assert_eq!(
            extracted,
            vec![
                (
                    "catJAM".into(),
                    "https://cdn.betterttv.net/emote/5f1b0186cf6d2144653d2970/1x.webp".into()
                ),
                (
                    "KEKW".into(),
                    "https://cdn.betterttv.net/emote/5e9c6c187e090362f8b0b9e8/1x.webp".into()
                ),
            ]
        );
    }

    #[test]
    fn token_restriction_detection() {
        assert!(check_token_restrictions(
            r#"{"authorization":{"forbidden":false,"reason":""},"geoblock_reason":"","private":{"allowed_to_view":true}}"#
        ).is_ok());

        assert!(matches!(
            check_token_restrictions(
                r#"{"authorization":{"forbidden":true,"reason":"subscriber_only"}}"#
            ),
            Err(TwitchError::Restricted(_))
        ));

        assert!(matches!(
            check_token_restrictions(r#"{"geoblock_reason":"country"}"#),
            Err(TwitchError::Restricted(_))
        ));

        assert!(matches!(
            check_token_restrictions(r#"{"private":{"allowed_to_view":false}}"#),
            Err(TwitchError::Restricted(_))
        ));
    }

    #[test]
    fn usher_status_mapping() {
        assert!(check_usher_status(200, "#EXTM3U").is_ok());
        assert_eq!(check_usher_status(404, "[]"), Err(TwitchError::Offline));
        assert_eq!(
            check_usher_status(403, r#"[{"error_code":"unauthorized_entitlements"}]"#),
            Err(TwitchError::Restricted("unauthorized_entitlements".into()))
        );
        assert!(matches!(
            check_usher_status(403, "garbage"),
            Err(TwitchError::Restricted(_))
        ));
        assert!(matches!(
            check_usher_status(500, ""),
            Err(TwitchError::Protocol(_))
        ));
    }

    #[test]
    fn a_failed_stream_field_is_not_offline() {
        let answer = |errors: &str| {
            let json = format!(
                r#"{{"data":{{"user":{{"id":"1","login":"a","displayName":"A","stream":null}}}},"errors":{errors}}}"#
            );
            channel_info(serde_json::from_str(&json).unwrap())
        };
        for errors in [
            r#"[{"message":"timeout","path":["user","stream"]}]"#,
            r#"[{"message":"x"},{"message":"timeout","path":["user","stream","game"]}]"#,
        ] {
            assert!(matches!(answer(errors), Err(TwitchError::Protocol(_))));
        }
        for errors in [
            "null",
            "[]",
            r#"[{"message":"x","path":["user","profileImageURL"]}]"#,
        ] {
            assert_eq!(answer(errors).unwrap().live, None);
        }
    }

    #[test]
    fn a_playlist_without_variants_is_not_offline() {
        for body in ["#EXTM3U\n", "<html>"] {
            assert!(matches!(
                playlist_qualities(body),
                Err(TwitchError::Protocol(_))
            ));
        }
    }

    #[test]
    fn emote_map_lookup() {
        let map: EmoteMap = [("b", "2"), ("a", "1"), ("c", "3")]
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .into_iter()
            .collect();
        assert_eq!(map.len(), 3);
        assert_eq!(map.get("a"), Some("1"));
        assert_eq!(map.get("c"), Some("3"));
        assert_eq!(map.get("d"), None);
        assert_eq!(map.clone(), map);
    }

    #[test]
    fn unreachable_host_fails_quickly_without_hanging() {
        // Invalid/non-routable local port fails fast with Network error.
        let client = TwitchClient::with_test_gql_url("https://127.0.0.1:1/gql".into());
        let start = Instant::now();
        let err = client.channel("shroud").unwrap_err();
        assert!(matches!(err, TwitchError::Network(_)), "got {err:?}");
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn parses_all_channel_chat_cards_and_empty_payload() {
        let full = serde_json::json!({
            "channel": {
                "pinnedChatMessages": {
                    "edges": [{
                        "node": {
                            "id": "pin-1",
                            "pinnedBy": { "displayName": "ModOne", "login": "modone" },
                            "pinnedMessage": {
                                "id": "m-1",
                                "sender": { "login": "alice", "displayName": "Alice", "chatColor": "#9A36EB" },
                                "content": { "text": "Read the rules!" }
                            }
                        }
                    }]
                },
                "activePredictionEvents": [],
                "lockedPredictionEvents": [{
                    "id": "pred-1",
                    "title": "Who wins?",
                    "status": "LOCKED",
                    "predictionWindowSeconds": 120,
                    "createdAt": "2026-12-28T23:00:00Z",
                    "lockedAt": "2026-12-28T23:02:00Z",
                    "outcomes": [
                        { "id": "o1", "title": "Yes", "color": "BLUE", "totalUsers": 10, "totalPoints": 5000 },
                        { "id": "o2", "title": "No", "color": "PINK", "totalUsers": 20, "totalPoints": 15000 }
                    ]
                }],
                "hypeTrain": {
                    "execution": {
                        "id": "ht-1",
                        "progress": {
                            "level": { "value": 8, "goal": 25100 },
                            "progression": 1080,
                            "goal": 5900,
                            "total": 20280
                        },
                        "expiresAt": "2026-12-28T23:36:40Z"
                    }
                }
            },
            "user": {
                "viewablePoll": {
                    "id": "poll-1",
                    "title": "Next game?",
                    "status": "ACTIVE",
                    "durationSeconds": 120,
                    "remainingDurationMilliseconds": 107540,
                    "startedAt": "2026-12-28T23:31:33Z",
                    "endedAt": null,
                    "choices": [
                        { "id": "c1", "title": "Siege", "totalVoters": 513 },
                        { "id": "c2", "title": "Valorant", "totalVoters": 1395 }
                    ]
                },
                "raid": {
                    "id": "raid-1",
                    "targetChannel": { "login": "friend_tv", "displayName": "FriendTV" },
                    "viewerCount": 420
                }
            }
        });

        let cards = parse_channel_chat_cards(&full);
        assert!(cards.has_live_event());
        assert!(!cards.is_empty());

        let pin = cards.pinned.unwrap();
        assert_eq!(pin.id, "pin-1");
        assert_eq!(pin.sender_name, "Alice");
        assert_eq!(pin.sender_color, Some([0x9a, 0x36, 0xeb]));
        assert_eq!(pin.pinned_by, "ModOne");
        assert_eq!(pin.text, "Read the rules!");

        let pred = cards.prediction.unwrap();
        assert_eq!(pred.id, "pred-1");
        assert_eq!(pred.status, "LOCKED");
        assert_eq!(pred.outcomes.len(), 2);
        assert_eq!(pred.outcomes[0].color, "BLUE");

        let poll = cards.poll.unwrap();
        assert_eq!(poll.id, "poll-1");
        assert_eq!(poll.remaining_ms, 107_540);
        assert_eq!(poll.choices[1].votes, 1395);

        let ht = cards.hype_train.unwrap();
        assert_eq!(ht.level, 8);
        assert_eq!(ht.progression, 1080);
        assert_eq!(ht.goal, 5900);

        let raid = cards.raid.unwrap();
        assert_eq!(raid.target_login, "friend_tv");
        assert_eq!(raid.viewer_count, 420);

        let empty = parse_channel_chat_cards(&serde_json::json!({}));
        assert!(empty.is_empty());
        assert!(!empty.has_live_event());
    }

    #[test]
    fn parses_channel_about_and_content_labels_safely() {
        let payload = serde_json::json!({
            "user": {
                "primaryTeam": {
                    "id": "1",
                    "name": "loadedllc",
                    "displayName": "Loaded"
                },
                "channel": {
                    "socialMedias": [
                        { "title": "Instagram", "url": "https://www.instagram.com/demo" },
                        { "title": "Bad", "url": "javascript:alert(1)" },
                        { "title": "Empty", "url": "" }
                    ]
                },
                "panels": [
                    { "id": "p1", "title": "Rules", "description": "Be kind", "linkURL": "https://example.com/rules" },
                    { "id": "p2", "title": "", "description": "   ", "linkURL": "https://example.com" },
                    { "id": "p3", "title": "Bad link", "description": "Desc", "linkURL": "file:///c:/x" }
                ]
            }
        });
        let about = parse_channel_about_payload(&payload);
        assert_eq!(about.team_name, "Loaded");
        assert_eq!(about.team_slug, "loadedllc");
        assert_eq!(about.social_links.len(), 1);
        assert_eq!(about.social_links[0].title, "Instagram");
        assert_eq!(about.panels.len(), 2);
        assert_eq!(about.panels[0].link_url.as_deref(), Some("https://example.com/rules"));
        assert_eq!(about.panels[1].link_url, None);

        let labels_payload = serde_json::json!({
            "user": {
                "stream": {
                    "id": "123",
                    "contentClassificationLabels": [
                        { "id": "MatureGame", "localizedName": "Mature-Rated Game" },
                        { "id": "", "localizedName": "Ignored" }
                    ]
                }
            }
        });
        let labels = parse_content_labels_payload(&labels_payload);
        assert_eq!(labels.len(), 1);
        assert_eq!(labels[0].id, "MatureGame");

        let rules_payload = serde_json::json!({
            "user": {
                "chatSettings": {
                    "rules": ["Be respectful", "  ", "No spam"]
                }
            }
        });
        let rules = parse_chat_rules_payload(&rules_payload);
        assert_eq!(rules, vec!["Be respectful", "No spam"]);
    }

    #[test]
    fn parses_channel_offline_host_schedule_videos_and_clips() {
        let mut content = ChannelContent::default();
        let offline_payload = serde_json::json!({
            "user": {
                "offlineImageURL": "https://static-cdn.jtvnw.net/offline.png",
                "hosting": {
                    "login": "Friend_TV",
                    "displayName": "FriendTV",
                    "stream": {
                        "title": "Late night stream",
                        "viewersCount": 321,
                        "game": { "name": "Just Chatting" }
                    }
                }
            }
        });
        parse_channel_offline_host_payload(&offline_payload, &mut content);
        assert_eq!(
            content.offline_image_url.as_deref(),
            Some("https://static-cdn.jtvnw.net/offline.png")
        );
        let host = content.hosting.clone().unwrap();
        assert_eq!(host.login, "friend_tv");
        assert_eq!(host.display_name, "FriendTV");
        assert_eq!(host.game, "Just Chatting");
        assert_eq!(host.viewers, 321);

        // Non-https offline image and offline hosted channel are rejected.
        let bad_offline = serde_json::json!({
            "user": {
                "offlineImageURL": "http://insecure.example/a.png",
                "hosting": { "login": "friend_tv", "displayName": "FriendTV", "stream": null }
            }
        });
        parse_channel_offline_host_payload(&bad_offline, &mut content);
        assert!(content.offline_image_url.is_none());
        assert!(content.hosting.is_none());

        // Schedule caps at 7 and skips missing startAt.
        let mut segs = vec![serde_json::json!({ "id": "skip", "title": "No start" })];
        for i in 0..9 {
            segs.push(serde_json::json!({
                "id": format!("s{i}"),
                "title": format!("Show {i}"),
                "startAt": "2026-12-29T19:00:00Z",
                "endAt": "2026-12-29T22:00:00Z"
            }));
        }
        let schedule = parse_channel_schedule_payload(&serde_json::json!({
            "user": { "channel": { "schedule": { "segments": segs } } }
        }));
        assert_eq!(schedule.len(), 7);
        assert_eq!(schedule[0].title, "Show 0");

        // Videos validate numeric IDs, cap at 8, and ignore 404 processing thumbnails.
        let mut v_edges = vec![serde_json::json!({
            "node": { "id": "not-numeric", "title": "Bad" }
        })];
        for i in 0..10 {
            let thumb = if i == 0 {
                "https://vod-secure.twitch.tv/_404/404_processing_320x180.png"
            } else {
                "https://static-cdn.jtvnw.net/thumb.jpg"
            };
            v_edges.push(serde_json::json!({
                "node": {
                    "id": format!("29000{i}"),
                    "title": format!("VOD {i}"),
                    "lengthSeconds": 3661,
                    "viewCount": 1200,
                    "publishedAt": "2026-12-28T19:00:00Z",
                    "previewThumbnailURL": thumb,
                    "game": { "name": "Counter-Strike" }
                }
            }));
        }
        let videos = parse_channel_videos_payload(&serde_json::json!({
            "user": { "videos": { "edges": v_edges } }
        }));
        assert_eq!(videos.len(), 8);
        assert_eq!(videos[0].url, "https://www.twitch.tv/videos/290000");
        assert!(videos[0].thumbnail_url.is_none());
        assert_eq!(
            videos[1].thumbnail_url.as_deref(),
            Some("https://static-cdn.jtvnw.net/thumb.jpg")
        );

        // Clips validate slug and URL host, falling back to canonical clips.twitch.tv URL.
        let c_edges = vec![
            serde_json::json!({
                "node": { "id": "1", "slug": "bad/slug!", "title": "Ignored" }
            }),
            serde_json::json!({
                "node": {
                    "id": "2",
                    "slug": "AwesomeClip-123",
                    "title": "Big play",
                    "durationSeconds": 29,
                    "viewCount": 420,
                    "createdAt": "2026-12-27T12:00:00Z",
                    "thumbnailURL": "https://clips-media-assets2.twitch.tv/clip.jpg",
                    "url": "https://evil.example/phish",
                    "game": { "name": "Valorant" }
                }
            }),
        ];
        let clips = parse_channel_clips_payload(&serde_json::json!({
            "user": { "clips": { "edges": c_edges } }
        }));
        assert_eq!(clips.len(), 1);
        assert_eq!(clips[0].url, "https://clips.twitch.tv/AwesomeClip-123");
        assert_eq!(clips[0].game, "Valorant");
    }

    #[test]
    fn parses_user_profile_safely() {
        let payload = serde_json::json!({
            "user": {
                "id": "42",
                "login": "DemoUser",
                "displayName": "DemoUser",
                "profileImageURL": "https://static-cdn.jtvnw.net/avatar.png",
                "createdAt": "2018-03-23T20:06:49Z",
                "description": "Hello world",
                "roles": { "isPartner": true }
            }
        });
        let p = parse_user_profile_payload(&payload).unwrap();
        assert_eq!(p.login, "demouser");
        assert!(p.partner);
        assert_eq!(
            p.avatar_url.as_deref(),
            Some("https://static-cdn.jtvnw.net/avatar.png")
        );
        assert!(parse_user_profile_payload(&serde_json::json!({ "user": null })).is_none());
    }

    #[test]
    fn parses_search_suggestions_and_slugifies_categories() {
        assert_eq!(slugify_category_name("Just Chatting"), "just-chatting");
        assert_eq!(slugify_category_name("Counter-Strike 2"), "counter-strike-2");
        assert_eq!(slugify_category_name("  Food & Drink! "), "food-drink");

        let payload = serde_json::json!({
            "searchSuggestions": {
                "edges": [
                    { "node": { "text": "VALORANT", "content": {
                        "__typename": "SearchSuggestionCategory",
                        "id": "516575",
                        "boxArtURL": "https://static-cdn.jtvnw.net/ttv-boxart/516575-{width}x{height}.jpg"
                    }}},
                    { "node": { "text": "ExtraEmily", "content": {
                        "__typename": "SearchSuggestionChannel",
                        "login": "ExtraEmily",
                        "isVerified": true,
                        "isLive": true
                    }}},
                    { "node": { "text": "valheim", "content": null } }
                ]
            }
        });
        let items = parse_search_suggestions_payload(&payload);
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].kind, SearchSuggestionKind::Category);
        assert_eq!(items[0].slug, "valorant");
        assert_eq!(items[1].kind, SearchSuggestionKind::Channel);
        assert_eq!(items[1].login, "extraemily");
        assert!(items[1].is_verified && items[1].is_live);
        assert_eq!(items[2].kind, SearchSuggestionKind::Query);
        assert_eq!(items[2].text, "valheim");
    }
}
