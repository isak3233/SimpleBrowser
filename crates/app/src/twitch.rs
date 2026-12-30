//! Native Twitch controller: manages Twitch channel and browse tabs, lazy API/image/chat/mpv
//! resources, the shared live-channel sidebar, batched chat rendering, the player overlay, stream
//! retries, and full teardown when the last Twitch tab closes.

#[path = "chat_animation.rs"]
mod chat_animation;
use chat_animation::{ChatAnimations, ChatRow};
#[path = "twitch_rewards.rs"]
mod rewards;
use rewards::ChannelRewards;
#[path = "twitch_ads.rs"]
mod ad_switching;

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::rc::Rc;
use std::thread;
use std::time::{Duration, Instant};

use sb_twitch::{
    AnnouncementColor, BadgeMap, Category, ChannelAbout, ChannelChatCards, ChannelContent,
    ChannelInfo, ChannelPoints, ChatConnection, ChatEvent, ChatMessage, ContentLabel, EmoteMap,
    FollowAge, Fragment, ImageLoader, ImageLookup, Playback, Quality, ResizeMode, RoomState,
    SearchSuggestion, SearchSuggestionKind, SearchVideo, StreamCard, SystemKind, TwitchClient,
    TwitchError, TwitchRoute, UserProfile, WebError, apply_third_party, emote_large_url,
    emote_provider_from_url, extract_chat_link, format_localized_display_name, notice_text_sv,
    parse_irc_event, twitch_emote_url,
};
use slint::{
    Color, ComponentHandle, Image, Model, ModelExt, ModelRc, Rgba8Pixel, SharedPixelBuffer,
    SharedString, Timer, TimerMode, VecModel, Weak,
};

use crate::twitch_account::AccountEvent;
use crate::twitch_hover::{HoverAnchor, HoverCardController, HoverCardData};
use crate::twitch_integrity::CachedIntegrity;
use crate::twitch_login::Secret;
use crate::adblock::trim_process_memory;
use crate::memory::{self, app_data_dir};
use crate::player::{
    MpvPlaybackState, MpvPlayer, preload_library, release_preloaded_library, trim_after_teardowns,
};
#[cfg(test)]
use crate::player_overlay::StreamMarker;
use crate::player_overlay::{OverlayAction, OverlayState};
use crate::twitch_util::{
    RetryDecision, SettingsWriter, StreamRetryState, TwitchSettings, format_short_sv,
    format_uptime, format_viewers_sv, local_hhmm, localize_category_sv, match_preferred_quality,
    name_color_rgb, name_color_rgb_opt, parse_rfc3339_utc_secs, pick_quality, quality_label,
};
use crate::web::PhysicalBounds;
use crate::{
    CategoryInfo, ChannelMediaItem, ChannelPanelItem, ChannelSocialLink, ChatBadge,
    ChatCardOption, ChatHeaderCard, ChatLeaderboardEntry, ChatLine, ChatSuggestion,
    ChatThreadMessage, ChatToken, ChatTokenKind, ChatUserCard, ChatViewerGroup, MainWindow,
    QualityOption, ScheduleItem, SearchVideoItem, SidebarChannel, StreamCardInfo, TwitchChannel,
    TwitchHome, TwitchSearchSuggestion, TwitchShell, TwitchStatus, TwitchView, window_ops,
};

const WORKER_STACK_SIZE: usize = 256 * 1024;
// Only a hand-over buffer: what is shown lives in the Slint copies, so keep it small.
const IMAGE_LOADER_CAP_BYTES: usize = 2 * 1024 * 1024;
/// A playback or offline-check fetch that never answered is given up after this long.
const FETCH_LOST_AFTER: Duration = Duration::from_secs(60);
const CHAT_FLUSH_INTERVAL: Duration = Duration::from_millis(125); // ~8 UI updates/sec max
const CHAT_EMOTE_WAIT_MAX: Duration = Duration::from_secs(1);
const CHAT_EMOTE_QUEUE_MAX: usize = 60;
const CHAT_CARDS_POLL_IDLE: Duration = Duration::from_secs(15);
const CHAT_CARDS_POLL_ACTIVE: Duration = Duration::from_secs(5);
const MAX_DISMISSED_CARDS: usize = 32;
const CHAT_CAP_NORMAL: usize = 150;
const CHAT_CAP_SCROLLED_UP: usize = 300;
const LIVE_META_REFRESH: Duration = Duration::from_secs(60);
const OFFLINE_META_REFRESH: Duration = Duration::from_secs(5 * 60);
const HOME_STALE_REFRESH: Duration = Duration::from_secs(5 * 60);
const STREAM_LOAD_GRACE: Duration = Duration::from_secs(4);
const STREAM_STALL_GRACE: Duration = Duration::from_secs(10);
const STREAM_STALL_THRESHOLD: Duration = Duration::from_secs(12);
const STREAM_HEALTHY_RESET: Duration = Duration::from_secs(15);
const SETTINGS_SAVE_DEBOUNCE: Duration = Duration::from_millis(300);

const BADGE_DIM: (u32, u32) = (18, 18);
const EMOTE_DIM: (u32, u32) = (84, 28);
const EMOTE_PREVIEW_DIM: (u32, u32) = (192, 64);
const EMOTE_PREVIEW_CACHE_CAP: usize = 16;

// Image sizes in logical pixels, as shown; `exact_physical_size` scales them to physical pixels.
const TAB_AVATAR: f32 = 16.0;
const SIDEBAR_AVATAR: f32 = 30.0;
const CARD_AVATAR: f32 = 40.0;
const FEATURED_AVATAR: f32 = 48.0;
const CHANNEL_AVATAR: f32 = 64.0;
const CARD_THUMB: (f32, f32) = (296.0, 167.0);
const FEATURED_THUMB: (f32, f32) = (540.0, 304.0);
const BOX_ART: (f32, f32) = (174.0, 232.0);
const CATEGORY_HERO_ART: (f32, f32) = (132.0, 176.0);
const MEDIA_THUMB: (f32, f32) = (256.0, 144.0);
const OFFLINE_BANNER: (f32, f32) = (640.0, 360.0);
const MAX_STREAM_MARKERS: usize = 16;

/// Cards that keep their images, more than any window shows at once; the longest unseen go first.
const STREAM_IMAGE_CAP: usize = 40;
const CATEGORY_IMAGE_CAP: usize = 48;

const SIDEBAR_CHANNELS: u32 = 12;
const SIDEBAR_REFRESH: Duration = Duration::from_secs(60);
const HOME_STREAM_LIMIT: u32 = 10;
const HOME_STREAM_STEP: u32 = 20;
const HOME_CATEGORIES: u32 = 8;
const BROWSE_CATEGORIES: u32 = 60;
const STREAMS_PER_PAGE: u32 = 30;
/// Twitch gives anonymous viewers no more than this of the top list (paging needs a login).
const MAX_TOP_STREAMS: u32 = 30;
const MAX_CATEGORY_STREAMS: u32 = 100;
const MAX_SEARCH_RESULTS: u32 = 50;
const MAX_SEARCH_CHARS: usize = 100;
const MAX_DESCRIPTION_CHARS: usize = 500;
const MAX_TAGS: usize = 6;

/// Events entering the Twitch controller through `AppController`'s reentrancy-safe event queue.
#[derive(Debug)]
pub enum TwitchEvent {
    // UI callbacks (Channel)
    SelectQuality(String),
    TogglePause,
    SetVolume(f32),
    ToggleMute,
    ToggleFullscreen,
    OpenAsWeb,
    Retry,
    LayoutChanged,
    ToggleChat,
    ToggleTheater,
    OpenGame,
    RequestEmotePreview(String),
    DismissChatCard(String),
    OpenWebUrl(String),
    ToggleNotifications,
    CarouselChanged(i32),
    BrowseFilterChanged(String),
    BrowseSortChanged(i32),
    BrowseTagSelected(String),
    ToggleCategoryFollow,
    SearchEdited(String),
    ClearSearchSuggestions,
    SearchSuggestionsLoaded {
        generation: u64,
        items: Vec<SearchSuggestion>,
    },
    AcknowledgeContentWarning,
    LeaveContentWarning,
    ChannelSectionChanged(i32),
    CreateClip,
    MiniLayoutChanged,
    MiniReturn,
    MiniTogglePause,
    MiniToggleMute,
    MiniClose,
    OpenUserCard {
        login: String,
        display_name: String,
    },
    CloseUserCard,
    OpenReplyThread(String),
    CloseReplyThread,
    ToggleViewerList(bool),
    UpdateChatSettings {
        timestamps: bool,
        font_size: i32,
        animated_emotes: bool,
        readable_colors: bool,
        pause_on_hover: bool,
        show_deleted: bool,
        filter_words: String,
    },
    PopoutChat,
    RecordEmoteUsed(String),
    ChatInputEdited(String),
    ApplyChatSuggestion(String),

    // UI callbacks (navigation and browse pages)
    Open(TwitchRoute),
    HomeSearch(String),
    HomeOpenChannel(String),
    HomeRefresh,
    LoadMore,
    ImageWanted {
        kind: i32,
        index: i32,
        columns: i32,
    },
    CardSizesChanged,
    SidebarRowHovered {
        section: i32,
        index: i32,
        sidebar_right: f32,
        row_y: f32,
        row_height: f32,
        collapsed: bool,
    },
    SidebarRowUnhovered {
        section: i32,
        index: i32,
    },
    SidebarHoverClear,

    /// A control in the player overlay of the tab's video.
    Overlay(i32, OverlayAction),

    // Worker thread completions (tagged with tab_id + generation)
    ChannelLoaded {
        tab_id: i32,
        generation: u64,
        is_refresh: bool,
        is_offline_check: bool,
        result: Result<ChannelInfo, TwitchError>,
    },
    PlaybackLoaded {
        tab_id: i32,
        generation: u64,
        is_retry: bool,
        result: Result<Playback, TwitchError>,
    },
    /// "Hämta bonus".
    ClaimPoints,
    PointsLoaded {
        tab_id: i32,
        generation: u64,
        web_epoch: u64,
        result: Result<Option<ChannelPoints>, WebError>,
    },
    ClaimDone {
        tab_id: i32,
        generation: u64,
        web_epoch: u64,
        /// Claim id, whether the user clicked, and whether the token was fetched for it.
        claim: (String, bool, bool),
        result: Result<(), WebError>,
    },
    WatchReported {
        tab_id: i32,
        generation: u64,
        web_epoch: u64,
        ok: bool,
    },
    BadgesLoaded {
        tab_id: i32,
        generation: u64,
        result: Result<BadgeMap, TwitchError>,
    },
    EmotesLoaded {
        tab_id: i32,
        generation: u64,
        emotes: EmoteMap,
    },
    ChatCardsLoaded {
        tab_id: i32,
        generation: u64,
        result: Result<Box<ChannelChatCards>, TwitchError>,
    },
    ChannelAboutLoaded {
        tab_id: i32,
        generation: u64,
        result: Result<Box<ChannelAbout>, TwitchError>,
    },
    ChannelContentLoaded {
        tab_id: i32,
        generation: u64,
        result: Result<Box<ChannelContent>, TwitchError>,
    },
    UserProfileLoaded {
        tab_id: i32,
        generation: u64,
        login: String,
        result: Result<Box<UserProfile>, TwitchError>,
    },
    HomeLoaded {
        tab_id: i32,
        generation: u64,
        data: Box<HomeData>,
    },
    SidebarLoaded {
        epoch: u64,
        result: Result<Vec<StreamCard>, TwitchError>,
    },
    PartnerLoaded {
        login: String,
        partner: bool,
    },
    Chat {
        tab_id: i32,
        generation: u64,
        event: ChatEvent,
    },
    ImageReady(String),
}

impl TwitchEvent {
    /// Tab that owns this event when it is tab-scoped; routed by current tab owner in SharedApp.
    pub fn tab_id(&self) -> Option<i32> {
        match self {
            Self::Overlay(tab_id, _)
            | Self::ChannelLoaded { tab_id, .. }
            | Self::PlaybackLoaded { tab_id, .. }
            | Self::PointsLoaded { tab_id, .. }
            | Self::ClaimDone { tab_id, .. }
            | Self::WatchReported { tab_id, .. }
            | Self::BadgesLoaded { tab_id, .. }
            | Self::EmotesLoaded { tab_id, .. }
            | Self::ChatCardsLoaded { tab_id, .. }
            | Self::ChannelAboutLoaded { tab_id, .. }
            | Self::ChannelContentLoaded { tab_id, .. }
            | Self::UserProfileLoaded { tab_id, .. }
            | Self::HomeLoaded { tab_id, .. }
            | Self::Chat { tab_id, .. } => Some(*tab_id),
            Self::SelectQuality(_)
            | Self::TogglePause
            | Self::SetVolume(_)
            | Self::ToggleMute
            | Self::ToggleFullscreen
            | Self::OpenAsWeb
            | Self::Retry
            | Self::LayoutChanged
            | Self::ToggleChat
            | Self::ToggleTheater
            | Self::OpenGame
            | Self::RequestEmotePreview(_)
            | Self::DismissChatCard(_)
            | Self::OpenWebUrl(_)
            | Self::ToggleNotifications
            | Self::CarouselChanged(_)
            | Self::BrowseFilterChanged(_)
            | Self::BrowseSortChanged(_)
            | Self::BrowseTagSelected(_)
            | Self::ToggleCategoryFollow
            | Self::SearchEdited(_)
            | Self::ClearSearchSuggestions
            | Self::SearchSuggestionsLoaded { .. }
            | Self::AcknowledgeContentWarning
            | Self::LeaveContentWarning
            | Self::ChannelSectionChanged(_)
            | Self::CreateClip
            | Self::MiniLayoutChanged
            | Self::MiniReturn
            | Self::MiniTogglePause
            | Self::MiniToggleMute
            | Self::MiniClose
            | Self::OpenUserCard { .. }
            | Self::CloseUserCard
            | Self::OpenReplyThread(_)
            | Self::CloseReplyThread
            | Self::ToggleViewerList(_)
            | Self::UpdateChatSettings { .. }
            | Self::PopoutChat
            | Self::RecordEmoteUsed(_)
            | Self::ChatInputEdited(_)
            | Self::ApplyChatSuggestion(_)
            | Self::Open(_)
            | Self::HomeSearch(_)
            | Self::HomeOpenChannel(_)
            | Self::HomeRefresh
            | Self::LoadMore
            | Self::ImageWanted { .. }
            | Self::CardSizesChanged
            | Self::SidebarRowHovered { .. }
            | Self::SidebarRowUnhovered { .. }
            | Self::SidebarHoverClear
            | Self::ClaimPoints
            | Self::SidebarLoaded { .. }
            | Self::PartnerLoaded { .. }
            | Self::ImageReady(_) => None,
        }
    }
}

/// What the account needs to know about the visible Twitch page.
#[derive(Debug, PartialEq, Eq)]
pub enum AccountView {
    /// No Twitch page is visible.
    None,
    Home,
    /// The Following page, with the version of the list it has been given (0 = none yet).
    Following { fed: u64 },
    /// `channel_id` is empty until the channel has loaded.
    Channel { tab_id: i32, channel_id: String },
}

/// Glue actions requested by `TwitchController` for `AppController` to apply.
#[derive(Debug)]
pub enum TwitchAction {
    UpdateTabMeta {
        tab_id: i32,
        title: Option<String>,
        loading: Option<bool>,
        audible: Option<bool>,
        muted: Option<bool>,
    },
    SetTabAvatar {
        tab_id: i32,
        image: Image,
    },
    NavigateRoute {
        tab_id: i32,
        route: TwitchRoute,
        push_history: bool,
    },
    OpenAsWeb {
        tab_id: i32,
        url: String,
    },
    OpenExternalWeb(String),
    PopoutPlayer {
        url: String,
    },
    PopoutChat {
        url: String,
    },
    ToggleFullscreen,
    /// A claim waits for a `Client-Integrity` token.
    NeedIntegrity {
        login: String,
        clicked: bool,
    },
}

#[derive(Clone)]
struct CachedSlintImage {
    image: Image,
    width: u32,
    height: u32,
}

struct PendingChatEvent {
    event: ChatEvent,
    arrived: Instant,
    third_party_applied: bool,
}

struct StoredChatLine {
    msg: ChatMessage,
    timestamp: String,
    is_notice: bool,
    deleted: bool,
    third_party_applied: bool,
    /// Image URLs referenced by this line (badges + emotes) so ImageReady patches only affected rows.
    image_urls: Vec<String>,
}

struct ChannelTabState {
    generation: u64,
    login: String,
    /// Twitch's id of the channel; empty until loaded.
    channel_id: String,
    display_name: String,
    avatar_url: Option<String>,
    avatar_applied: bool,
    status: TwitchStatus,
    message: String,
    title: String,
    game: String,
    game_slug: String,
    viewers: u64,
    prev_viewers_text: String,
    viewers_dir: i32,
    viewers_seq: i32,
    started_at: String,
    followers: String,
    description: String,
    tags: Vec<String>,
    partner: bool,
    /// Video and chat only, without navigation, sidebar and info row.
    theater: bool,
    /// Where the page was scrolled to when the tab was left.
    page_scroll: f32,
    qualities: Vec<Quality>,
    selected_quality_id: String,
    auto_quality: bool,
    paused: bool,
    pub muted: bool,
    vid_enabled: bool,
    /// Set while a tab that has been shown is in the background.
    hidden_since: Option<Instant>,
    mpv_loaded_at: Option<Instant>,
    mpv_healthy_since: Option<Instant>,
    mpv_stalled_since: Option<Instant>,
    mpv_state: MpvPlaybackState,
    retry: StreamRetryState,
    /// A playback fetch or offline check is in flight; no new retry is started meanwhile.
    fetch_started: Option<Instant>,
    /// Opened by a page without a user gesture: no stream until the user presses play.
    awaiting_play: bool,
    /// Opened in the background by a link: the stream starts the first time the tab is shown.
    play_when_shown: bool,
    simulated_retry_failures: usize,
    last_meta_refresh: Instant,
    badges: BadgeMap,
    emotes: EmoteMap,
    chat_conn: Option<ChatConnection>,
    chat_connected: bool,
    chat_status: String,
    room_state: RoomState,
    follow_age: FollowAge,
    followers_only_expires_at: Option<i64>,
    stored_chat: VecDeque<StoredChatLine>,
    pending_chat: VecDeque<PendingChatEvent>,
    chat_cards: ChannelChatCards,
    chat_cards_fetched_at: Option<Instant>,
    chat_cards_in_flight: bool,
    last_cards_poll: Option<Instant>,
    dismissed_cards: HashSet<String>,
    about: ChannelAbout,
    content: ChannelContent,
    active_section: i32,
    stream_markers: Vec<(Instant, String)>,
    seen_marker_events: HashSet<String>,
    gift_leaders: HashMap<String, (String, u64)>,
    bits_leaders: HashMap<String, (String, u64)>,
    leaders_dirty: bool,
    chatters: HashMap<String, (String, u8)>,
    user_card_login: Option<String>,
    user_card_display: String,
    user_card_profile: Option<UserProfile>,
    user_card_loading: bool,
    thread_root_id: Option<String>,
    viewer_list_open: bool,
    warning_paused_player: bool,
    rewards: ChannelRewards,
}

/// Where the video window goes. `video` may start above the line `top`, where the page it lies
/// on begins: it keeps its size, and the second value is how many of its rows are scrolled out.
/// The size never depends on how far the page is scrolled.
fn place_video(client: (i32, i32), video: PhysicalBounds, top: i32) -> (PhysicalBounds, i32) {
    let x = video.x.clamp(0, client.0);
    let bounds = PhysicalBounds {
        x,
        y: video.y,
        width: video.width.min(client.0 - x).max(0),
        height: video.height.min(client.1 - top).max(0),
    };
    (bounds, top.saturating_sub(video.y).clamp(0, bounds.height))
}

/// Default delay before a muted or paused background tab stops decoding video.
const HIDDEN_VIDEO_GRACE: Duration = Duration::from_secs(60);

fn hidden_video_expired(
    hidden_since: Option<Instant>,
    unheard: bool,
    grace: Option<Duration>,
    now: Instant,
) -> bool {
    let Some(grace) = grace else {
        return false;
    };
    unheard && hidden_since.is_some_and(|t| now.duration_since(t) >= grace)
}

impl ChannelTabState {
    fn new(login: String, generation: u64) -> Self {
        Self {
            generation,
            display_name: login.clone(),
            login,
            channel_id: String::new(),
            avatar_url: None,
            avatar_applied: false,
            status: TwitchStatus::Loading,
            message: "Laddar kanal…".to_string(),
            title: String::new(),
            game: String::new(),
            game_slug: String::new(),
            viewers: 0,
            prev_viewers_text: String::new(),
            viewers_dir: 0,
            viewers_seq: 0,
            started_at: String::new(),
            followers: String::new(),
            description: String::new(),
            tags: Vec::new(),
            partner: false,
            theater: false,
            page_scroll: 0.0,
            qualities: Vec::new(),
            selected_quality_id: String::new(),
            auto_quality: true,
            paused: false,
            muted: false,
            vid_enabled: true,
            hidden_since: None,
            mpv_loaded_at: None,
            mpv_healthy_since: None,
            mpv_stalled_since: None,
            mpv_state: MpvPlaybackState::default(),
            retry: StreamRetryState::default(),
            fetch_started: None,
            awaiting_play: false,
            play_when_shown: false,
            simulated_retry_failures: 0,
            last_meta_refresh: Instant::now(),
            badges: BadgeMap::new(),
            emotes: EmoteMap::new(),
            chat_conn: None,
            chat_connected: false,
            chat_status: "Ansluter till chatten…".to_string(),
            room_state: RoomState::default(),
            follow_age: FollowAge::LoggedOut,
            followers_only_expires_at: None,
            stored_chat: VecDeque::with_capacity(CHAT_CAP_NORMAL),
            pending_chat: VecDeque::new(),
            chat_cards: ChannelChatCards::default(),
            chat_cards_fetched_at: None,
            chat_cards_in_flight: false,
            last_cards_poll: None,
            dismissed_cards: HashSet::new(),
            about: ChannelAbout::default(),
            content: ChannelContent::default(),
            active_section: 0,
            stream_markers: Vec::new(),
            seen_marker_events: HashSet::new(),
            gift_leaders: HashMap::new(),
            bits_leaders: HashMap::new(),
            leaders_dirty: false,
            chatters: HashMap::new(),
            user_card_login: None,
            user_card_display: String::new(),
            user_card_profile: None,
            user_card_loading: false,
            thread_root_id: None,
            viewer_list_open: false,
            warning_paused_player: false,
            rewards: ChannelRewards::default(),
        }
    }

    fn current_quality(&self) -> Option<&Quality> {
        self.qualities
            .iter()
            .find(|q| q.id == self.selected_quality_id)
            .or_else(|| self.qualities.first())
    }
}

/// Compact state kept when a live channel player stays docked over a Twitch browse page.
#[derive(Debug, Clone)]
struct MiniPlayerState {
    login: String,
    display_name: String,
    game: String,
    title: String,
    paused: bool,
    muted: bool,
}

fn should_keep_mini_player_from_channel(
    status: TwitchStatus,
    awaiting_play: bool,
    has_player: bool,
) -> bool {
    status == TwitchStatus::Live && !awaiting_play && has_player
}

fn mini_audible(paused: bool, env_muted: bool, muted: bool) -> bool {
    !paused && !env_muted && !muted
}

/// A browse tab: any native Twitch page other than a channel.
struct HomeTabState {
    generation: u64,
    route: TwitchRoute,
    loading: bool,
    message: String,
    /// The page's streams; on the home view the first one is the featured channel.
    cards: Vec<StreamCard>,
    categories: Vec<Category>,
    category: Option<Category>,
    displayed_streams: Vec<StreamCard>,
    displayed_categories: Vec<Category>,
    search_videos: Vec<SearchVideo>,
    browse_filter: String,
    browse_sort: i32,
    browse_tag: String,
    /// Streams asked for.
    limit: u32,
    /// Live channels shown on the home view before "Visa mer".
    home_limit: u32,
    loaded_at: Option<Instant>,
    /// Model rows that were last on screen and keep their images, most recent last.
    wanted_streams: VecDeque<usize>,
    wanted_categories: VecDeque<usize>,
    /// The Following page only, whose cards come from the account: the version it has.
    fed: u64,
    /// Optional docked live player preserved when navigating from a live channel page.
    mini_player: Option<MiniPlayerState>,
}

impl HomeTabState {
    fn new(route: TwitchRoute, generation: u64) -> Self {
        Self {
            generation,
            route,
            loading: true,
            message: String::new(),
            cards: Vec::new(),
            categories: Vec::new(),
            category: None,
            displayed_streams: Vec::new(),
            displayed_categories: Vec::new(),
            search_videos: Vec::new(),
            browse_filter: String::new(),
            browse_sort: 0,
            browse_tag: String::new(),
            limit: STREAMS_PER_PAGE,
            home_limit: HOME_STREAM_LIMIT,
            loaded_at: None,
            wanted_streams: VecDeque::new(),
            wanted_categories: VecDeque::new(),
            fed: 0,
            mini_player: None,
        }
    }

    fn featured(&self) -> Option<&StreamCard> {
        match self.route {
            TwitchRoute::Home => self.cards.first(),
            _ => None,
        }
    }

    /// The cards listed in the stream model.
    fn streams(&self) -> &[StreamCard] {
        if self.has_browse_filter() {
            &self.displayed_streams
        } else {
            match self.route {
                TwitchRoute::Home => self.cards.get(1..).unwrap_or(&[]),
                _ => &self.cards,
            }
        }
    }

    fn visible_categories(&self) -> &[Category] {
        if self.has_browse_filter() {
            &self.displayed_categories
        } else {
            &self.categories
        }
    }

    fn has_browse_filter(&self) -> bool {
        matches!(
            self.route,
            TwitchRoute::Categories | TwitchRoute::AllChannels | TwitchRoute::Category(_)
        ) && (!self.browse_filter.trim().is_empty()
            || self.browse_sort != 0
            || !self.browse_tag.is_empty())
    }

    fn rebuild_displayed(&mut self) {
        self.displayed_streams = filter_and_sort_streams(
            &self.cards,
            &self.browse_filter,
            &self.browse_tag,
            self.browse_sort,
        );
        self.displayed_categories = filter_and_sort_categories(
            &self.categories,
            &self.browse_filter,
            &self.browse_tag,
            self.browse_sort,
        );
    }

    fn max_streams(&self) -> u32 {
        match self.route {
            TwitchRoute::Home | TwitchRoute::AllChannels => MAX_TOP_STREAMS,
            TwitchRoute::Category(_) => MAX_CATEGORY_STREAMS,
            TwitchRoute::Search(_) => MAX_SEARCH_RESULTS,
            _ => 0,
        }
    }

    /// Whether asking for more streams is likely to bring more. Twitch may return a few less than
    /// asked for even when there are more.
    fn can_fetch_more(&self) -> bool {
        self.limit < self.max_streams() && self.cards.len() as u32 >= self.limit * 3 / 4
    }

    fn view(&self) -> TwitchView {
        match self.route {
            TwitchRoute::Following => TwitchView::Following,
            TwitchRoute::Categories => TwitchView::Categories,
            TwitchRoute::AllChannels => TwitchView::Channels,
            TwitchRoute::Category(_) => TwitchView::Category,
            TwitchRoute::Search(_) => TwitchView::Search,
            TwitchRoute::Home | TwitchRoute::Channel(_) => TwitchView::Home,
        }
    }

    fn title(&self) -> String {
        match &self.route {
            TwitchRoute::Following => "Följer – Twitch".to_string(),
            TwitchRoute::Categories => "Kategorier – Twitch".to_string(),
            TwitchRoute::AllChannels => "Livekanaler – Twitch".to_string(),
            TwitchRoute::Category(slug) => {
                let name = self.category.as_ref().map_or(slug.as_str(), |c| c.name.as_str());
                format!("{name} – Twitch")
            }
            TwitchRoute::Search(term) => format!("{term} – Twitch"),
            TwitchRoute::Home | TwitchRoute::Channel(_) => "Twitch".to_string(),
        }
    }
}

/// What a browse page fetched; only the parts its route needs are present.
#[derive(Debug, Default)]
pub struct HomeData {
    streams: Option<Result<Vec<StreamCard>, TwitchError>>,
    categories: Option<Result<Vec<Category>, TwitchError>>,
    category: Option<Result<Category, TwitchError>>,
    videos: Option<Vec<SearchVideo>>,
}

/// What a window holds for one Twitch tab, on its way to another window.
pub struct TwitchTabState {
    channel: Option<ChannelTabState>,
    home: Option<HomeTabState>,
    player: Option<Rc<MpvPlayer>>,
    ads: ad_switching::MovedAds,
    settings: Option<TwitchSettings>,
}

/// The "Livekanaler" list shared by all Twitch tabs.
#[derive(Default)]
struct Sidebar {
    cards: Vec<StreamCard>,
    fetched_at: Option<Instant>,
    in_flight: bool,
    /// Bumped on teardown so that a late answer is dropped.
    epoch: u64,
}

/// Forwards the Twitch pages' callbacks as events. `TwitchShell.login`/`logout` are not handled here.
pub fn wire_ui(ui: &MainWindow, post: EventPoster) {
    macro_rules! on {
        ($global:ident . $callback:ident ( $($arg:ident),* ) => $event:expr) => {{
            let post = Rc::clone(&post);
            ui.global::<$global>().$callback(move |$($arg),*| post($event));
        }};
    }
    use TwitchEvent as E;
    on!(TwitchChannel.on_select_quality(q) => E::SelectQuality(q.into()));
    on!(TwitchChannel.on_toggle_pause() => E::TogglePause);
    on!(TwitchChannel.on_set_volume(v) => E::SetVolume(v));
    on!(TwitchChannel.on_toggle_mute() => E::ToggleMute);
    on!(TwitchChannel.on_claim_points() => E::ClaimPoints);
    on!(TwitchChannel.on_toggle_fullscreen() => E::ToggleFullscreen);
    on!(TwitchChannel.on_open_as_web() => E::OpenAsWeb);
    on!(TwitchChannel.on_retry() => E::Retry);
    on!(TwitchChannel.on_layout_changed() => E::LayoutChanged);
    on!(TwitchChannel.on_open_game() => E::OpenGame);
    on!(TwitchChannel.on_request_emote_preview(url) => E::RequestEmotePreview(url.into()));
    on!(TwitchChannel.on_dismiss_chat_card(id) => E::DismissChatCard(id.into()));
    on!(TwitchChannel.on_open_web_url(url) => E::OpenWebUrl(url.into()));
    on!(TwitchChannel.on_toggle_notifications() => E::ToggleNotifications);
    on!(TwitchChannel.on_acknowledge_content_warning() => E::AcknowledgeContentWarning);
    on!(TwitchChannel.on_leave_content_warning() => E::LeaveContentWarning);
    on!(TwitchChannel.on_section_changed(idx) => E::ChannelSectionChanged(idx));
    on!(TwitchChannel.on_open_user_card(login, name) => E::OpenUserCard {
        login: login.into(),
        display_name: name.into(),
    });
    on!(TwitchChannel.on_close_user_card() => E::CloseUserCard);
    on!(TwitchChannel.on_open_reply_thread(id) => E::OpenReplyThread(id.into()));
    on!(TwitchChannel.on_close_reply_thread() => E::CloseReplyThread);
    on!(TwitchChannel.on_toggle_viewer_list(open) => E::ToggleViewerList(open));
    on!(TwitchChannel.on_update_chat_settings(ts, fs, anim, read, pause, show_del, filt) => E::UpdateChatSettings {
        timestamps: ts,
        font_size: fs,
        animated_emotes: anim,
        readable_colors: read,
        pause_on_hover: pause,
        show_deleted: show_del,
        filter_words: filt.into(),
    });
    on!(TwitchChannel.on_popout_chat() => E::PopoutChat);
    on!(TwitchChannel.on_record_emote_used(name) => E::RecordEmoteUsed(name.into()));
    on!(TwitchChannel.on_chat_input_edited(text) => E::ChatInputEdited(text.into()));
    on!(TwitchChannel.on_apply_chat_suggestion(ins) => E::ApplyChatSuggestion(ins.into()));
    on!(TwitchShell.on_open_home() => E::Open(TwitchRoute::Home));
    on!(TwitchShell.on_open_following() => E::Open(TwitchRoute::Following));
    on!(TwitchShell.on_open_browse() => E::Open(TwitchRoute::Categories));
    on!(TwitchShell.on_open_all_channels() => E::Open(TwitchRoute::AllChannels));
    on!(TwitchShell.on_open_category(slug) => E::Open(TwitchRoute::Category(slug.into())));
    on!(TwitchShell.on_search(term) => E::HomeSearch(term.into()));
    on!(TwitchShell.on_search_edited(term) => E::SearchEdited(term.into()));
    on!(TwitchShell.on_clear_search_suggestions() => E::ClearSearchSuggestions);
    on!(TwitchShell.on_open_channel(login) => E::HomeOpenChannel(login.into()));
    on!(TwitchShell.on_open_as_web() => E::OpenAsWeb);
    on!(TwitchShell.on_open_web_url(url) => E::OpenWebUrl(url.into()));
    on!(TwitchHome.on_refresh() => E::HomeRefresh);
    on!(TwitchHome.on_load_more() => E::LoadMore);
    on!(TwitchHome.on_carousel_changed(idx) => E::CarouselChanged(idx));
    on!(TwitchHome.on_browse_filter_changed(f) => E::BrowseFilterChanged(f.into()));
    on!(TwitchHome.on_browse_sort_changed(s) => E::BrowseSortChanged(s));
    on!(TwitchHome.on_browse_tag_selected(t) => E::BrowseTagSelected(t.into()));
    on!(TwitchHome.on_toggle_category_follow() => E::ToggleCategoryFollow);
    on!(TwitchHome.on_image_wanted(kind, index, columns) => E::ImageWanted { kind, index, columns });
    on!(TwitchHome.on_card_sizes_changed() => E::CardSizesChanged);
    on!(TwitchHome.on_mini_layout_changed() => E::MiniLayoutChanged);
    on!(TwitchHome.on_mini_return() => E::MiniReturn);
    on!(TwitchHome.on_mini_toggle_pause() => E::MiniTogglePause);
    on!(TwitchHome.on_mini_toggle_mute() => E::MiniToggleMute);
    on!(TwitchHome.on_mini_close() => E::MiniClose);
    on!(TwitchShell.on_sidebar_row_hovered(section, index, sidebar_right, row_y, row_height, collapsed) => E::SidebarRowHovered {
        section,
        index,
        sidebar_right,
        row_y,
        row_height,
        collapsed,
    });
    on!(TwitchShell.on_sidebar_row_unhovered(section, index) => E::SidebarRowUnhovered { section, index });
    on!(TwitchShell.on_sidebar_hover_clear() => E::SidebarHoverClear);
}

/// Invokes a callback of the Twitch pages by name (test scripts).
pub fn invoke_ui(ui: &MainWindow, action: &str, arg: &str) {
    let shell = ui.global::<TwitchShell>();
    let home = ui.global::<TwitchHome>();
    let channel = ui.global::<TwitchChannel>();
    match action {
        "open-home" => shell.invoke_open_home(),
        "open-following" => shell.invoke_open_following(),
        "open-browse" => shell.invoke_open_browse(),
        "open-all" => shell.invoke_open_all_channels(),
        "open-category" => shell.invoke_open_category(arg.into()),
        "search" => shell.invoke_search(arg.into()),
        "open-channel" => shell.invoke_open_channel(arg.into()),
        "open-as-web" => shell.invoke_open_as_web(),
        "open-game" => channel.invoke_open_game(),
        "toggle-following" => channel.invoke_toggle_following(),
        "claim-points" => channel.invoke_claim_points(),
        "load-more" => home.invoke_load_more(),
        "collapse-sidebar" => shell.set_sidebar_collapsed(arg != "off"),
        "hover-sidebar" => {
            if let Ok(idx) = arg.parse::<i32>() {
                if idx < 0 {
                    shell.invoke_sidebar_hover_clear();
                } else {
                    let collapsed = shell.get_sidebar_collapsed();
                    let sidebar_right = if collapsed { 50.0 } else { 240.0 };
                    let header_h = if collapsed { 36.0 } else { 34.0 };
                    let row_y = ui.get_chrome_height() + 50.0 + 6.0 + header_h + (idx as f32) * 45.0;
                    shell.invoke_sidebar_row_hovered(1, idx, sidebar_right, row_y, 45.0, collapsed);
                }
            }
        }
        _ => eprintln!("script: unknown twitch-ui action '{action}'"),
    }
}

/// The route as its canonical URL reads back, or `None` for one that is not a valid Twitch page.
/// Names and slugs come from the network.
fn checked_route(route: TwitchRoute) -> Option<TwitchRoute> {
    let route = match route {
        TwitchRoute::Search(term) => {
            TwitchRoute::Search(term.trim().chars().take(MAX_SEARCH_CHARS).collect())
        }
        other => other,
    };
    let parsed = sb_twitch::parse_route(&sb_twitch::canonical_url(&route))?;
    (std::mem::discriminant(&parsed) == std::mem::discriminant(&route)).then_some(parsed)
}

/// Marks `index` as last seen; returns the indices that no longer keep their images.
fn mark_wanted(wanted: &mut VecDeque<usize>, index: usize, cap: usize) -> Vec<usize> {
    if let Some(at) = wanted.iter().position(|&i| i == index) {
        wanted.remove(at);
    }
    wanted.push_back(index);
    let excess = wanted.len().saturating_sub(cap);
    wanted.drain(..excess).collect()
}

/// Replaces the model's rows in place, so that the view keeps its scroll position.
fn replace_rows<T: Clone + 'static>(model: &VecModel<T>, rows: Vec<T>) {
    let new_len = rows.len();
    for (i, row) in rows.into_iter().enumerate() {
        if i < model.row_count() {
            model.set_row_data(i, row);
        } else {
            model.push(row);
        }
    }
    while model.row_count() > new_len {
        model.remove(model.row_count() - 1);
    }
}

fn tag_model(tags: &[String]) -> ModelRc<SharedString> {
    let tags: Vec<SharedString> = tags.iter().take(MAX_TAGS).map(SharedString::from).collect();
    ModelRc::from(Rc::new(VecModel::from(tags)))
}

fn uptime_chars_model(uptime: &str) -> ModelRc<SharedString> {
    let chars: Vec<SharedString> = uptime.chars().map(SharedString::from).collect();
    ModelRc::from(Rc::new(VecModel::from(chars)))
}

/// Converts a logical pixel size to exact physical pixels at the given scale factor.
fn exact_physical_size(logical: (f32, f32), scale: f32) -> (u32, u32) {
    let scale = if scale.is_finite() {
        scale.clamp(1.0, 4.0)
    } else {
        1.0
    };
    (
        (logical.0 * scale).round().max(1.0) as u32,
        (logical.1 * scale).round().max(1.0) as u32,
    )
}

/// Requests a higher-resolution Twitch preview image when the featured hero exceeds 640px physical width.
fn featured_thumb_url(url: &str, phys_w: u32) -> Cow<'_, str> {
    if phys_w > 640 && url.ends_with("-640x360.jpg") {
        Cow::Owned(format!("{}-854x480.jpg", &url[..url.len() - "-640x360.jpg".len()]))
    } else {
        Cow::Borrowed(url)
    }
}

pub type EventPoster = Rc<dyn Fn(TwitchEvent)>;

/// Width, height and fit an image was asked for.
type RequestedSize = (u32, u32, ResizeMode);

pub struct TwitchController {
    window_id: u64,
    ui: Weak<MainWindow>,
    env_muted: bool,
    read_only: bool,
    mpv_opts: Vec<(String, String)>,
    post_event: EventPoster,

    // Lazy shared resources (None until first Twitch tab opens; dropped when last closes)
    client: RefCell<Option<TwitchClient>>,
    image_loader: RefCell<Option<ImageLoader>>,
    settings: RefCell<Option<TwitchSettings>>,
    settings_dirty: Cell<bool>,
    settings_timer: RefCell<Timer>,
    settings_writer: SettingsWriter,

    // Shared Slint image cache (one SharedPixelBuffer per unique (url, max_w, max_h, mode))
    slint_images: RefCell<HashMap<(String, u32, u32, ResizeMode), CachedSlintImage>>,
    pending_image_urls: RefCell<HashSet<String>>,
    /// Sizes asked for and not yet converted, by URL.
    requested_images: RefCell<HashMap<String, Vec<RequestedSize>>>,
    /// Owned top-level sidebar hover card (shown above mpv video, lazily created).
    hover: HoverCardController,
    /// Small bounded LRU cache of 2x/3x emote images loaded only on hover/click.
    emote_preview_cache: RefCell<VecDeque<(String, Image, u32, u32)>>,
    active_emote_preview_url: RefCell<Option<String>>,

    // Per-tab Twitch state
    channels: RefCell<HashMap<i32, ChannelTabState>>,
    homes: RefCell<HashMap<i32, HomeTabState>>,
    players: RefCell<HashMap<i32, Rc<MpvPlayer>>>,

    // Persistent Slint models (attached once, mutated in-place)
    chat_model: Rc<VecModel<ChatRow>>,
    animations: Rc<RefCell<ChatAnimations>>,
    animation_timer: Timer,
    chat_model_attached: Cell<bool>,
    home_model: Rc<VecModel<StreamCardInfo>>,
    category_model: Rc<VecModel<CategoryInfo>>,
    home_model_attached: Cell<bool>,
    sidebar: RefCell<Sidebar>,
    sidebar_model: Rc<VecModel<SidebarChannel>>,
    sidebar_model_attached: Cell<bool>,
    also_watched_model: Rc<VecModel<SidebarChannel>>,
    also_watched_model_attached: Cell<bool>,
    known_partners: RefCell<HashMap<String, bool>>,
    partners_in_flight: Cell<bool>,
    carousel_index: Cell<i32>,
    search_suggest_gen: Cell<u64>,
    /// Tells the browse page that its lists show something else.
    image_session: Cell<i32>,
    chat_revision: Cell<i32>,
    /// Bumped when the chat shows another tab or channel.
    chat_session: Cell<i32>,

    // UI batching timer (~8 Hz) — runs ONLY while at least one Twitch tab exists
    flush_timer: RefCell<Timer>,
    flush_running: Cell<bool>,

    // Currently active tab id and cached mpv bounds
    active_tab_id: Cell<Option<i32>>,
    last_mpv_bounds: Cell<Option<(PhysicalBounds, i32)>>,
    fullscreen_active: Cell<bool>,
    low_latency: Cell<bool>,
    show_stats: Cell<bool>,
    acknowledged_warnings: RefCell<HashSet<String>>,

    // For the account: the images it shows, and whom to tell when new ones have arrived.
    account_images: RefCell<HashSet<String>>,
    account_image_sink: RefCell<Option<Box<dyn Fn()>>>,

    /// The web session for logged-in playback: token, user id and device id.
    web_auth: RefCell<Option<(Secret, String, Option<String>)>>,
    web_epoch: Cell<u64>,
    /// Kept while the app runs, so that a new client needs no new page.
    integrity: RefCell<Option<CachedIntegrity>>,
    auto_claim: Cell<bool>,
    hidden_video_grace: Cell<Option<Duration>>,
    /// Channel ids being followed or unfollowed, for `dump`.
    following_busy: RefCell<HashSet<String>>,
    shown_order: Cell<u64>,
    /// Ad breaks: line selection and the second player of a switch.
    ads: ad_switching::AdState,
}

impl TwitchController {
    pub fn new(
        window_id: u64,
        ui: Weak<MainWindow>,
        env_muted: bool,
        read_only: bool,
        mpv_opts: Vec<(String, String)>,
        post_event: EventPoster,
    ) -> Rc<Self> {
        Rc::new(Self {
            window_id,
            ui,
            env_muted,
            read_only,
            mpv_opts,
            post_event,
            client: RefCell::new(None),
            image_loader: RefCell::new(None),
            settings: RefCell::new(None),
            settings_dirty: Cell::new(false),
            settings_timer: RefCell::new(Timer::default()),
            settings_writer: SettingsWriter::default(),
            slint_images: RefCell::new(HashMap::new()),
            pending_image_urls: RefCell::new(HashSet::new()),
            requested_images: RefCell::new(HashMap::new()),
            hover: HoverCardController::new(),
            emote_preview_cache: RefCell::new(VecDeque::with_capacity(EMOTE_PREVIEW_CACHE_CAP)),
            active_emote_preview_url: RefCell::new(None),
            channels: RefCell::new(HashMap::new()),
            homes: RefCell::new(HashMap::new()),
            players: RefCell::new(HashMap::new()),
            chat_model: Rc::new(VecModel::default()),
            animations: Rc::default(),
            animation_timer: Timer::default(),
            chat_model_attached: Cell::new(false),
            home_model: Rc::new(VecModel::default()),
            category_model: Rc::new(VecModel::default()),
            home_model_attached: Cell::new(false),
            sidebar: RefCell::default(),
            sidebar_model: Rc::new(VecModel::default()),
            sidebar_model_attached: Cell::new(false),
            also_watched_model: Rc::new(VecModel::default()),
            also_watched_model_attached: Cell::new(false),
            known_partners: RefCell::new(HashMap::new()),
            partners_in_flight: Cell::new(false),
            carousel_index: Cell::new(0),
            search_suggest_gen: Cell::new(0),
            image_session: Cell::new(0),
            chat_revision: Cell::new(0),
            chat_session: Cell::new(0),
            flush_timer: RefCell::new(Timer::default()),
            flush_running: Cell::new(false),
            active_tab_id: Cell::new(None),
            last_mpv_bounds: Cell::new(None),
            fullscreen_active: Cell::new(false),
            low_latency: Cell::new(true),
            show_stats: Cell::new(false),
            acknowledged_warnings: RefCell::new(HashSet::new()),
            account_images: RefCell::new(HashSet::new()),
            account_image_sink: RefCell::new(None),
            web_auth: RefCell::new(None),
            web_epoch: Cell::new(0),
            integrity: RefCell::new(None),
            auto_claim: Cell::new(false),
            hidden_video_grace: Cell::new(Some(HIDDEN_VIDEO_GRACE)),
            following_busy: RefCell::default(),
            shown_order: Cell::new(0),
            ads: Default::default(),
        })
    }

    pub fn set_hidden_video_grace(&self, grace: Option<Duration>) {
        self.hidden_video_grace.set(grace);
    }

    pub fn set_owner_hwnd(&self, hwnd: isize) {
        self.hover.set_owner_hwnd(hwnd);
    }

    pub fn close_hover_for_exit(&self) {
        self.hover.close_for_exit();
    }

    pub fn has_any_tabs(&self) -> bool {
        !self.channels.borrow().is_empty() || !self.homes.borrow().is_empty()
    }

    pub fn is_channel_tab(&self, tab_id: i32) -> bool {
        self.channels.borrow().contains_key(&tab_id)
    }

    /// Unique in the whole process: a tab keeps its generation when it moves to another
    /// window, where no later request may get the same one.
    fn alloc_generation(&self) -> u64 {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        NEXT.fetch_add(1, Ordering::Relaxed)
    }

    fn settings_path() -> PathBuf {
        app_data_dir().join("twitch-settings.json")
    }

    fn load_settings(&self) {
        if self.settings.borrow().is_none() {
            let loaded = TwitchSettings::load(&Self::settings_path());
            if let Some(ui) = self.ui.upgrade() {
                ui.global::<TwitchShell>()
                    .set_sidebar_collapsed(loaded.sidebar_collapsed);
            }
            *self.settings.borrow_mut() = Some(loaded);
        }
    }

    fn install_device_id(&self, renew: bool) -> String {
        self.load_settings();
        let mut slot = self.settings.borrow_mut();
        let settings = slot.as_mut().expect("settings loaded");
        if !renew && let Some(id) = &settings.device_id {
            return id.clone();
        }
        let id = sb_twitch::new_device_id();
        settings.device_id = Some(id.clone());
        drop(slot);
        self.settings_dirty.set(true);
        self.flush_settings_now();
        id
    }

    pub fn renew_device_id(&self) {
        let id = self.install_device_id(true);
        if let Some(client) = self.client.borrow().as_ref() {
            client.set_device_id(Some(id));
        }
    }

    fn ensure_resources(self: &Rc<Self>) -> TwitchClient {
        let existing = self.client.borrow().clone();
        let client = existing.unwrap_or_else(|| {
            let client = TwitchClient::new();
            client.set_device_id(Some(self.install_device_id(false)));
            self.equip_client(&client);
            *self.client.borrow_mut() = Some(client.clone());
            client
        });
        if self.image_loader.borrow().is_none() {
            let bg = self.bg_sender();
            let loader = ImageLoader::new(
                IMAGE_LOADER_CAP_BYTES,
                Box::new(move |url| {
                    bg(TwitchEvent::ImageReady(url));
                }),
            );
            *self.image_loader.borrow_mut() = Some(loader);
        }
        self.ensure_flush_timer();
        client
    }

    fn ensure_flush_timer(self: &Rc<Self>) {
        if self.flush_running.replace(true) {
            return;
        }
        let weak = Rc::downgrade(self);
        self.flush_timer
            .borrow()
            .start(TimerMode::Repeated, CHAT_FLUSH_INTERVAL, move || {
                if let Some(this) = weak.upgrade() {
                    this.on_flush_tick();
                }
            });
    }

    fn current_settings(&self) -> TwitchSettings {
        self.settings
            .borrow()
            .clone()
            .unwrap_or_else(|| TwitchSettings::load(&Self::settings_path()))
    }

    fn mutate_settings(self: &Rc<Self>, f: impl FnOnce(&mut TwitchSettings)) {
        {
            let mut slot = self.settings.borrow_mut();
            let s = slot.get_or_insert_with(|| TwitchSettings::load(&Self::settings_path()));
            f(s);
            s.sanitize();
        }
        self.settings_dirty.set(true);
        let weak = Rc::downgrade(self);
        self.settings_timer
            .borrow()
            .start(TimerMode::SingleShot, SETTINGS_SAVE_DEBOUNCE, move || {
                if let Some(this) = weak.upgrade() {
                    this.flush_settings_now();
                }
            });
    }

    /// Hands unsaved settings to the writer thread.
    fn flush_settings_now(&self) {
        if !self.settings_dirty.replace(false) || self.read_only {
            return;
        }
        let settings = self.settings.borrow().clone();
        if let Some(settings) = settings {
            self.settings_writer.save(Self::settings_path(), settings);
        }
    }

    /// Creates a `Send + Sync` closure forwarding events to the UI thread via `invoke_from_event_loop`.
    fn bg_sender(&self) -> impl Fn(TwitchEvent) + Send + Sync + 'static {
        let window_id = self.window_id;
        move |ev| {
            crate::app::post_twitch_event_from_bg(window_id, ev);
        }
    }

    // -----------------------------------------------------------------------
    // Tab lifecycle: open, show, hide, close, reload, shutdown
    // -----------------------------------------------------------------------

    pub fn open_channel(
        self: &Rc<Self>,
        tab_id: i32,
        login: String,
        is_active: bool,
        parent_hwnd: Option<isize>,
        autoplay: bool,
    ) -> Vec<TwitchAction> {
        let login = login.trim().to_ascii_lowercase();
        let client = self.ensure_resources();

        // Remove any previous home state for this tab, and stop/hide any previous mpv on it.
        self.homes.borrow_mut().remove(&tab_id);
        self.destroy_player(tab_id);

        let generation = self.alloc_generation();
        let mut state = ChannelTabState::new(login.clone(), generation);
        state.awaiting_play = !autoplay;
        state.paused = !autoplay;

        // Start anonymous IRC chat immediately (for both live and offline channels).
        let bg = self.bg_sender();
        let conn = ChatConnection::connect(
            &login,
            Box::new(move |event| {
                bg(TwitchEvent::Chat {
                    tab_id,
                    generation,
                    event,
                });
            }),
        );
        state.chat_conn = Some(conn);

        let fetch_cards = is_active && self.is_chat_panel_shown();
        if fetch_cards {
            state.chat_cards_in_flight = true;
            state.last_cards_poll = Some(Instant::now());
        }

        let title = format!("{login} – Twitch");
        let prev = self.channels.borrow_mut().insert(tab_id, state);
        drop(prev);

        self.spawn_channel_fetch(client.clone(), tab_id, generation, login.clone(), false, false);
        self.spawn_channel_about_fetch(client.clone(), tab_id, generation, login.clone());
        self.spawn_channel_content_fetch(client.clone(), tab_id, generation, login.clone());
        if fetch_cards {
            self.spawn_chat_cards_fetch(client, tab_id, generation, login);
        }

        let mut actions = vec![TwitchAction::UpdateTabMeta {
            tab_id,
            title: Some(title),
            loading: Some(true),
            audible: Some(false),
            muted: None,
        }];

        if is_active {
            self.active_tab_id.set(Some(tab_id));
            self.mark_shown(tab_id);
            self.clear_home_model();
            self.sync_active_channel_ui(tab_id, true, parent_hwnd, &mut actions);
            self.prune_unused_slint_images();
        }

        actions
    }

    /// Opens a browse page; `route` is any route but a channel.
    /// If leaving a live channel (or another browse page with a live miniplayer), preserves the
    /// main `MpvPlayer` docked in the bottom-right miniplayer.
    pub fn open_home(
        self: &Rc<Self>,
        tab_id: i32,
        route: TwitchRoute,
        is_active: bool,
        parent_hwnd: Option<isize>,
    ) -> Vec<TwitchAction> {
        let client = self.ensure_resources();

        let prev_ch = self.channels.borrow_mut().remove(&tab_id);
        let prev_home = self.homes.borrow_mut().remove(&tab_id);
        let has_player = self.players.borrow().contains_key(&tab_id);

        let mini = if let Some(ch) = prev_ch {
            let keep = should_keep_mini_player_from_channel(ch.status, ch.awaiting_play, has_player);
            if keep {
                self.ads_drop(tab_id);
                let m = MiniPlayerState {
                    login: ch.login.clone(),
                    display_name: ch.display_name.clone(),
                    game: ch.game.clone(),
                    title: ch.title.clone(),
                    paused: ch.paused,
                    muted: ch.muted,
                };
                drop(ch);
                Some(m)
            } else {
                drop(ch);
                self.destroy_player(tab_id);
                None
            }
        } else if let Some(prev_mini) = prev_home.and_then(|h| h.mini_player)
            && has_player
        {
            Some(prev_mini)
        } else {
            self.destroy_player(tab_id);
            None
        };

        let generation = self.alloc_generation();
        let mut state = HomeTabState::new(route.clone(), generation);
        // Followed channels need an account: there is nothing to fetch anonymously.
        let fetch = route != TwitchRoute::Following;
        if !fetch {
            state.loading = false;
        }
        let audible = mini
            .as_ref()
            .is_some_and(|m| mini_audible(m.paused, self.env_muted, m.muted));
        let has_mini = mini.is_some();
        state.mini_player = mini;
        let title = state.title();
        let limit = state.limit;
        self.homes.borrow_mut().insert(tab_id, state);

        if fetch {
            self.spawn_home_fetch(client, tab_id, generation, route, limit);
        }

        if is_active {
            self.active_tab_id.set(Some(tab_id));
            self.clear_chat_model();
            self.clear_avatar();
            self.clear_page_input();
            self.sync_active_home_ui(tab_id, true);
            if has_mini {
                self.sync_overlay(tab_id);
                self.sync_active_mpv_bounds(parent_hwnd, true);
                let post = Rc::clone(&self.post_event);
                Timer::single_shot(Duration::ZERO, move || {
                    post(TwitchEvent::MiniLayoutChanged);
                });
            }
            self.prune_unused_slint_images();
        }

        vec![TwitchAction::UpdateTabMeta {
            tab_id,
            title: Some(title),
            loading: Some(fetch),
            audible: Some(audible),
            muted: None,
        }]
    }

    pub fn on_tab_hidden(&self, tab_id: i32, next_is_twitch: bool) {
        self.hover.hide();
        self.sync_settings_from_ui();

        // Only the window is hidden. Turning the video track off and on again makes mpv seek (audible
        // gap) and wait for the next key frame (seconds of black), so that is left to
        // `stop_unheard_hidden_video`.
        if let Some(ch) = self.channels.borrow_mut().get_mut(&tab_id) {
            ch.hidden_since = Some(Instant::now());
            // Events queued for the next UI flush belong in storage, ahead of later ones.
            for entry in std::mem::take(&mut ch.pending_chat) {
                Self::apply_chat_event_to_storage(ch, entry.event, CHAT_CAP_NORMAL);
            }
            while ch.stored_chat.len() > CHAT_CAP_NORMAL {
                ch.stored_chat.pop_front();
            }
        }
        let player = self.players.borrow().get(&tab_id).cloned();
        if let Some(player) = player {
            player.set_visible(false);
            self.ads_follow(tab_id);
        }

        // Kept for when the tab is shown again.
        if self.active_tab_id.get() == Some(tab_id)
            && let Some(ui) = self.ui.upgrade()
            && let Some(ch) = self.channels.borrow_mut().get_mut(&tab_id)
        {
            ch.page_scroll = ui.global::<TwitchChannel>().get_page_scroll();
        }

        // Release UI chat/home models so hidden tabs hold zero Slint image buffers. Nothing is
        // active until the next Twitch tab is shown, so events go straight to storage.
        if self.active_tab_id.get() == Some(tab_id) {
            self.clear_chat_model();
            self.clear_home_model();
            self.clear_avatar();
            self.active_tab_id.set(None);
        }

        if !next_is_twitch {
            self.active_tab_id.set(None);
            replace_rows(&self.sidebar_model, Vec::new());
            self.requested_images.borrow_mut().clear();
            self.slint_images.borrow_mut().clear();
            self.animations.borrow_mut().clear();
            self.emote_preview_cache.borrow_mut().clear();
            *self.active_emote_preview_url.borrow_mut() = None;
            if let Some(loader) = self.image_loader.borrow().as_ref() {
                loader.clear();
            }
        }
    }

    /// Holds back the stream of a channel opened in a background tab until the tab is shown.
    pub fn defer_play_until_shown(&self, tab_id: i32) {
        if let Some(ch) = self.channels.borrow_mut().get_mut(&tab_id) {
            ch.awaiting_play = true;
            ch.paused = true;
            ch.play_when_shown = true;
        }
    }

    pub fn on_tab_shown(
        self: &Rc<Self>,
        tab_id: i32,
        parent_hwnd: Option<isize>,
    ) -> Vec<TwitchAction> {
        self.active_tab_id.set(Some(tab_id));
        self.last_mpv_bounds.set(None);
        self.mark_shown(tab_id);

        let mut actions = Vec::new();
        if self.channels.borrow().contains_key(&tab_id) {
            let start_now = self
                .channels
                .borrow_mut()
                .get_mut(&tab_id)
                .is_some_and(|ch| {
                    if !std::mem::take(&mut ch.play_when_shown) || !ch.awaiting_play {
                        return false;
                    }
                    if ch.status == TwitchStatus::Live {
                        return true;
                    }
                    // The first channel fetch is still running and starts the stream itself.
                    ch.awaiting_play = false;
                    ch.paused = false;
                    false
                });
            if start_now {
                actions.extend(self.start_awaited_stream(tab_id));
            }
            // Re-enable video decoding on the visible channel tab (stays paused if user paused it).
            let (is_live, is_paused, video_was_off) = {
                let mut map = self.channels.borrow_mut();
                if let Some(ch) = map.get_mut(&tab_id) {
                    ch.hidden_since = None;
                    let was_off = !std::mem::replace(&mut ch.vid_enabled, true);
                    (ch.status == TwitchStatus::Live, ch.paused, was_off)
                } else {
                    (false, false, false)
                }
            };
            let player = self.players.borrow().get(&tab_id).cloned();
            if let Some(player) = player {
                if video_was_off {
                    let _ = player.set_video_enabled(true);
                }
                if is_paused {
                    let _ = player.set_paused(true);
                }
                if !is_live {
                    player.set_visible(false);
                }
            }

            self.sync_active_channel_ui(tab_id, true, parent_hwnd, &mut actions);
            self.prune_unused_slint_images();

            // Schedule a post-layout bounds sync in case Slint layout settles on the next frame.
            let post = Rc::clone(&self.post_event);
            Timer::single_shot(Duration::ZERO, move || {
                post(TwitchEvent::LayoutChanged);
            });
        } else if self.homes.borrow().contains_key(&tab_id) {
            let (needs_refresh, mini_paused) = self
                .homes
                .borrow()
                .get(&tab_id)
                .map(|h| {
                    let refresh = !h.loading
                        && h.route != TwitchRoute::Following
                        && h.loaded_at
                            .is_none_or(|t| t.elapsed() >= HOME_STALE_REFRESH);
                    (refresh, h.mini_player.as_ref().map(|m| m.paused))
                })
                .unwrap_or((false, None));
            if needs_refresh {
                actions.extend(self.refetch_home(tab_id));
            }
            self.clear_page_input();
            self.sync_active_home_ui(tab_id, true);
            if let Some(paused) = mini_paused {
                if let Some(player) = self.players.borrow().get(&tab_id).cloned() {
                    let _ = player.set_video_enabled(true);
                    if paused {
                        let _ = player.set_paused(true);
                    }
                }
                self.sync_overlay(tab_id);
                self.sync_active_mpv_bounds(parent_hwnd, true);
                let post = Rc::clone(&self.post_event);
                Timer::single_shot(Duration::ZERO, move || {
                    post(TwitchEvent::MiniLayoutChanged);
                });
            }
            self.prune_unused_slint_images();
        }

        actions
    }

    /// Called for every tab that closes or leaves Twitch; does nothing for other tabs.
    pub fn close_tab(&self, tab_id: i32) {
        if !self.channels.borrow().contains_key(&tab_id)
            && !self.homes.borrow().contains_key(&tab_id)
            && !self.players.borrow().contains_key(&tab_id)
        {
            return;
        }
        self.hover.hide();
        self.sync_settings_from_ui();
        let removed_ch = self.channels.borrow_mut().remove(&tab_id);
        let removed_home = self.homes.borrow_mut().remove(&tab_id);
        drop(removed_ch);
        drop(removed_home);
        self.destroy_player(tab_id);

        if self.active_tab_id.get() == Some(tab_id) {
            self.active_tab_id.set(None);
            self.clear_chat_model();
            self.clear_home_model();
            // Filled again when a Twitch tab is next shown.
            replace_rows(&self.sidebar_model, Vec::new());
        }

        if !self.has_any_tabs() {
            self.teardown_all_resources();
        } else {
            self.prune_unused_slint_images();
        }
    }

    // -----------------------------------------------------------------------
    // Moving a tab to another window: state, player and chat go on as they are
    // -----------------------------------------------------------------------

    /// Takes everything kept for a tab, for [`Self::insert_tab_state`] in another window.
    /// `next_is_twitch` tells whether this window goes on to show a Twitch page. Call
    /// [`Self::release_if_unused`] once the tab has arrived.
    pub fn take_tab_state(&self, tab_id: i32, next_is_twitch: bool) -> Option<TwitchTabState> {
        if !self.channels.borrow().contains_key(&tab_id)
            && !self.homes.borrow().contains_key(&tab_id)
        {
            return None;
        }
        self.hover.hide();
        if self.active_tab_id.get() == Some(tab_id) {
            // Keeps the scroll position and queued chat, and empties this window's models.
            self.on_tab_hidden(tab_id, next_is_twitch);
            if let Some(ui) = self.ui.upgrade() {
                ui.global::<TwitchChannel>().set_theater(false);
            }
        }
        self.sync_settings_from_ui();
        self.flush_settings_now();
        let mut channel = self.channels.borrow_mut().remove(&tab_id);
        if let Some(ch) = channel.as_mut() {
            ch.theater = false;
        }
        Some(TwitchTabState {
            channel,
            home: self.homes.borrow_mut().remove(&tab_id),
            player: self.players.borrow_mut().remove(&tab_id),
            ads: self.ads_take(tab_id),
            settings: self.settings.borrow().clone(),
        })
    }

    /// Takes in a tab from another window; [`Self::on_tab_shown`] then draws it here.
    pub fn insert_tab_state(self: &Rc<Self>, tab_id: i32, state: TwitchTabState, hwnd: isize) {
        // Volume, chat and sidebar choices are the user's, not the window's: the ones the tab
        // has been playing with are the latest.
        if let Some(settings) = state.settings {
            if let Some(ui) = self.ui.upgrade() {
                ui.global::<TwitchShell>()
                    .set_sidebar_collapsed(settings.sidebar_collapsed);
            }
            *self.settings.borrow_mut() = Some(settings);
        }
        self.ensure_resources();
        if let Some(channel) = state.channel {
            self.channels.borrow_mut().insert(tab_id, channel);
        }
        if let Some(home) = state.home {
            self.homes.borrow_mut().insert(tab_id, home);
        }
        // Retiring and standby players lie below the visible one: moved first, they stay there.
        self.ads_insert(tab_id, state.ads, hwnd);
        if let Some(player) = state.player {
            if let Err(e) = player.reparent(hwnd) {
                memory::log_ram_line(&format!("[twitch] {e}"));
            }
            self.players.borrow_mut().insert(tab_id, player);
        }
    }

    /// Frees what only Twitch tabs need, after the last one has left this window.
    pub fn release_if_unused(&self) {
        if self.client.borrow().is_none() {
            return;
        }
        if self.has_any_tabs() {
            self.prune_unused_slint_images();
        } else {
            self.teardown_all_resources();
        }
    }

    /// A new window counts web sessions like the others, so that answers asked for in one
    /// window still fit after their tab has moved.
    pub fn adopt_web_epoch(&self, epoch: u64) {
        self.web_epoch.set(epoch);
    }

    pub fn reload_tab(
        self: &Rc<Self>,
        tab_id: i32,
        parent_hwnd: Option<isize>,
    ) -> Vec<TwitchAction> {
        // Bound to locals first: a `Ref` in the `if let` would live through the body, and
        // opening borrows the maps mutably.
        let ch_info = self.channels.borrow().get(&tab_id).map(|c| {
            let live_q = (c.status == TwitchStatus::Live)
                .then(|| c.current_quality().map(|q| (q.id.clone(), q.url.clone())))
                .flatten()
                .filter(|(_, u)| !u.is_empty());
            (c.login.clone(), c.muted, live_q)
        });
        if let Some((login, prev_muted, live_q)) = ch_info {
            let is_active = self.active_tab_id.get() == Some(tab_id);
            let existing_player = self.players.borrow().get(&tab_id).cloned();
            let play_url = live_q
                .map(|(qid, url)| self.ads_playback_url(tab_id, &login, &qid, &url));
            if let (Some(url), Some(player)) = (play_url, existing_player)
                && player.load_url(&url).is_ok()
            {
                self.ads_main_loaded(tab_id);
                let (generation, chat_reconnect_login) = {
                    let mut channels = self.channels.borrow_mut();
                    let Some(ch) = channels.get_mut(&tab_id) else {
                        return Vec::new();
                    };
                    ch.paused = false;
                    ch.retry.reset();
                    ch.fetch_started = None;
                    ch.mpv_loaded_at = Some(Instant::now());
                    ch.mpv_healthy_since = None;
                    ch.mpv_stalled_since = None;
                    ch.last_meta_refresh = Instant::now();
                    let reconnect = (!ch.chat_connected || ch.chat_conn.is_none()).then(|| {
                        ch.chat_connected = false;
                        ch.chat_status = "Ansluter till chatten…".to_string();
                        ch.login.clone()
                    });
                    (ch.generation, reconnect)
                };
                if let Some(chat_login) = chat_reconnect_login {
                    let bg = self.bg_sender();
                    let conn = ChatConnection::connect(
                        &chat_login,
                        Box::new(move |event| {
                            bg(TwitchEvent::Chat {
                                tab_id,
                                generation,
                                event,
                            });
                        }),
                    );
                    if let Some(ch) = self.channels.borrow_mut().get_mut(&tab_id)
                        && ch.generation == generation
                    {
                        ch.chat_conn = Some(conn);
                    }
                }
                let client = self.ensure_resources();
                self.spawn_channel_fetch(client, tab_id, generation, login, true, false);
                let eff_muted = self.env_muted || prev_muted;
                let mut actions = vec![TwitchAction::UpdateTabMeta {
                    tab_id,
                    title: None,
                    loading: Some(false),
                    audible: Some(!eff_muted),
                    muted: None,
                }];
                if is_active {
                    self.sync_active_channel_ui(tab_id, false, parent_hwnd, &mut actions);
                    self.sync_active_mpv_bounds(parent_hwnd, true);
                }
                return actions;
            }
            let mut actions = self.open_channel(tab_id, login, is_active, parent_hwnd, true);
            if prev_muted {
                actions.extend(self.set_tab_muted(tab_id, true));
            }
            return actions;
        }
        let route = self.homes.borrow().get(&tab_id).map(|h| h.route.clone());
        if let Some(route) = route {
            let is_active = self.active_tab_id.get() == Some(tab_id);
            return self.open_home(tab_id, route, is_active, parent_hwnd);
        }
        Vec::new()
    }

    pub fn set_fullscreen_state(&self, active: bool, parent_hwnd: Option<isize>) {
        if active {
            self.hover.hide();
            self.animation_timer.stop();
        }
        self.fullscreen_active.set(active);
        self.last_mpv_bounds.set(None);
        if let Some(ui) = self.ui.upgrade() {
            let is_ch = self
                .active_tab_id
                .get()
                .is_some_and(|id| self.channels.borrow().contains_key(&id));
            ui.global::<TwitchChannel>().set_fullscreen(active && is_ch);
        }
        if let Some(id) = self.active_tab_id.get() {
            self.sync_overlay(id);
        }
        self.sync_active_mpv_bounds(parent_hwnd, true);
    }

    /// Whether the visible channel is in theatre mode (and not covered by fullscreen).
    pub fn in_theater(&self) -> bool {
        !self.fullscreen_active.get()
            && self.active_tab_id.get().is_some_and(|id| {
                self.channels.borrow().get(&id).is_some_and(|c| c.theater)
            })
    }

    pub fn relayout(&self, parent_hwnd: Option<isize>, force: bool) {
        self.sync_settings_from_ui();
        self.sync_active_mpv_bounds(parent_hwnd, force);
    }

    pub fn shutdown(&self) {
        self.hover.close_for_exit();
        self.ads_clear();
        self.sync_settings_from_ui();
        self.flush_settings_now();
        self.settings_writer.finish();
        self.settings_timer.borrow().stop();
        self.flush_timer.borrow().stop();
        self.flush_running.set(false);

        let players: Vec<Rc<MpvPlayer>> = self
            .players
            .borrow_mut()
            .drain()
            .map(|(_, p)| p)
            .collect();
        drop(players);

        let channels: Vec<ChannelTabState> = self
            .channels
            .borrow_mut()
            .drain()
            .map(|(_, c)| c)
            .collect();
        drop(channels);
        self.homes.borrow_mut().clear();

        self.teardown_all_resources();
    }

    fn teardown_all_resources(&self) {
        self.hover.hide();
        self.ads_clear();
        self.flush_settings_now();
        self.settings_timer.borrow().stop();
        self.flush_timer.borrow().stop();
        self.flush_running.set(false);
        self.active_tab_id.set(None);
        self.last_mpv_bounds.set(None);

        self.clear_chat_model();
        self.clear_home_model();
        replace_rows(&self.sidebar_model, Vec::new());
        {
            let mut sidebar = self.sidebar.borrow_mut();
            *sidebar = Sidebar {
                epoch: sidebar.epoch.wrapping_add(1),
                ..Sidebar::default()
            };
        }
        self.following_busy.borrow_mut().clear();
        self.pending_image_urls.borrow_mut().clear();
        self.requested_images.borrow_mut().clear();
        self.slint_images.borrow_mut().clear();
        self.animations.borrow_mut().clear();
        self.emote_preview_cache.borrow_mut().clear();
        *self.active_emote_preview_url.borrow_mut() = None;
        self.clear_page_input();

        if let Some(ui) = self.ui.upgrade() {
            let tc = ui.global::<TwitchChannel>();
            tc.set_avatar(Image::default());
            tc.set_has_avatar(false);
            tc.set_chat_modes(SharedString::default());
            tc.set_emote_preview_url(SharedString::default());
            tc.set_emote_preview_image(Image::default());
            tc.set_emote_preview_width(0.0);
            tc.set_emote_preview_height(0.0);
            tc.set_qualities(ModelRc::default());
            tc.set_quality_id(SharedString::default());
            tc.set_quality_menu_open(false);
            tc.set_theater(false);
            tc.set_fullscreen(false);
            tc.set_tags(ModelRc::default());
            tc.set_description(SharedString::default());
            tc.set_followers(SharedString::default());
            tc.set_url(SharedString::default());
            tc.set_offline_image(Image::default());
            tc.set_has_offline_image(false);
            tc.set_hosted_login(SharedString::default());
            tc.set_hosted_name(SharedString::default());
            tc.set_hosted_title(SharedString::default());
            tc.set_hosted_game(SharedString::default());
            tc.set_hosted_viewers(SharedString::default());
            tc.set_schedule_items(ModelRc::default());
            tc.set_video_items(ModelRc::default());
            tc.set_clip_items(ModelRc::default());
            tc.set_active_section(0);
            tc.set_gift_leaders(ModelRc::default());
            tc.set_bits_leaders(ModelRc::default());
            tc.set_chat_viewer_groups(ModelRc::default());
            tc.set_chat_viewer_total(0);
            tc.set_viewer_list_open(false);
            tc.set_user_card(ChatUserCard::default());
            tc.set_thread_open(false);
            tc.set_thread_title(SharedString::default());
            tc.set_thread_messages(ModelRc::default());
            let th = ui.global::<TwitchHome>();
            th.set_loading(false);
            th.set_message(SharedString::default());
            th.set_mini_active(false);
            th.set_mini_login(SharedString::default());
            th.set_mini_name(SharedString::default());
            th.set_mini_game(SharedString::default());
            th.set_mini_paused(false);
            th.set_mini_muted(false);
        }

        let loader = self.image_loader.borrow_mut().take();
        drop(loader);
        let client = self.client.borrow_mut().take();
        drop(client);
        sb_twitch::release_idle();
        release_preloaded_library();
        trim_after_teardowns();

        memory::log_ram_line("[twitch] released last Twitch tab and all resources");
        trim_process_memory();
    }

    fn destroy_player(&self, tab_id: i32) {
        self.ads_drop(tab_id);
        let removed = self.players.borrow_mut().remove(&tab_id);
        drop(removed);
        if self.active_tab_id.get() == Some(tab_id) {
            self.last_mpv_bounds.set(None);
        }
    }

    // -----------------------------------------------------------------------
    // Event handling (invoked one-by-one from AppController::handle_event)
    // -----------------------------------------------------------------------

    pub fn handle_event(
        self: &Rc<Self>,
        event: TwitchEvent,
        parent_hwnd: Option<isize>,
    ) -> Vec<TwitchAction> {
        match event {
            TwitchEvent::SelectQuality(id_or_name) => {
                self.handle_select_quality(&id_or_name, parent_hwnd)
            }
            TwitchEvent::TogglePause => self.handle_toggle_pause(),
            TwitchEvent::SetVolume(vol) => self.handle_set_volume(vol),
            TwitchEvent::ToggleMute => self.handle_toggle_mute(),
            TwitchEvent::ToggleFullscreen => vec![TwitchAction::ToggleFullscreen],
            TwitchEvent::OpenAsWeb => self.handle_open_as_web(),
            TwitchEvent::Retry => {
                if let Some(tab_id) = self.active_tab_id.get() {
                    self.reload_tab(tab_id, parent_hwnd)
                } else {
                    Vec::new()
                }
            }
            TwitchEvent::LayoutChanged => {
                self.sync_chat_visible_from_ui();
                self.sync_active_mpv_bounds(parent_hwnd, false);
                Vec::new()
            }
            TwitchEvent::Open(route) => self.navigate(route),
            TwitchEvent::OpenGame => {
                let slug = self.active_tab_id.get().and_then(|id| {
                    self.channels.borrow().get(&id).map(|c| c.game_slug.clone())
                });
                match slug {
                    Some(slug) => self.navigate(TwitchRoute::Category(slug)),
                    None => Vec::new(),
                }
            }
            TwitchEvent::ToggleTheater => self.toggle_theater(),
            TwitchEvent::RequestEmotePreview(url) => {
                self.handle_request_emote_preview(url);
                Vec::new()
            }
            TwitchEvent::DismissChatCard(id) => {
                if let Some(tab_id) = self.active_tab_id.get() {
                    let changed = {
                        let mut channels = self.channels.borrow_mut();
                        if let Some(ch) = channels.get_mut(&tab_id) {
                            if ch.dismissed_cards.len() >= MAX_DISMISSED_CARDS {
                                ch.dismissed_cards.clear();
                            }
                            ch.dismissed_cards.insert(id)
                        } else {
                            false
                        }
                    };
                    if changed {
                        self.sync_chat_cards_ui(tab_id);
                    }
                }
                Vec::new()
            }
            TwitchEvent::OpenWebUrl(url) => {
                if let Some(valid) = sanitize_twitch_action_url(&url) {
                    vec![TwitchAction::OpenExternalWeb(valid)]
                } else {
                    Vec::new()
                }
            }
            TwitchEvent::ToggleNotifications => {
                self.handle_toggle_notifications();
                Vec::new()
            }
            TwitchEvent::CarouselChanged(idx) => {
                self.carousel_index.set(idx.max(0));
                if let Some(tab_id) = self.active_tab_id.get()
                    && self.homes.borrow().contains_key(&tab_id)
                {
                    self.sync_home_header(tab_id);
                }
                Vec::new()
            }
            TwitchEvent::BrowseFilterChanged(filter) => {
                if let Some(tab_id) = self.active_tab_id.get() {
                    if let Some(home) = self.homes.borrow_mut().get_mut(&tab_id) {
                        home.browse_filter = filter;
                        home.rebuild_displayed();
                        home.wanted_streams.clear();
                        home.wanted_categories.clear();
                    }
                    self.sync_active_home_ui(tab_id, true);
                }
                Vec::new()
            }
            TwitchEvent::BrowseSortChanged(sort) => {
                if let Some(tab_id) = self.active_tab_id.get() {
                    if let Some(home) = self.homes.borrow_mut().get_mut(&tab_id) {
                        home.browse_sort = sort.clamp(0, 2);
                        home.rebuild_displayed();
                        home.wanted_streams.clear();
                        home.wanted_categories.clear();
                    }
                    self.sync_active_home_ui(tab_id, true);
                }
                Vec::new()
            }
            TwitchEvent::BrowseTagSelected(tag) => {
                if let Some(tab_id) = self.active_tab_id.get() {
                    if let Some(home) = self.homes.borrow_mut().get_mut(&tab_id) {
                        home.browse_tag = tag;
                        home.rebuild_displayed();
                        home.wanted_streams.clear();
                        home.wanted_categories.clear();
                    }
                    self.sync_active_home_ui(tab_id, true);
                }
                Vec::new()
            }
            TwitchEvent::ToggleCategoryFollow => {
                self.handle_toggle_category_follow();
                Vec::new()
            }
            TwitchEvent::SearchEdited(term) => {
                self.handle_search_edited(term);
                Vec::new()
            }
            TwitchEvent::ClearSearchSuggestions => {
                self.search_suggest_gen
                    .set(self.search_suggest_gen.get().wrapping_add(1));
                if let Some(ui) = self.ui.upgrade() {
                    ui.global::<TwitchShell>()
                        .set_search_suggestions(ModelRc::default());
                }
                Vec::new()
            }
            TwitchEvent::SearchSuggestionsLoaded { generation, items } => {
                if self.search_suggest_gen.get() == generation
                    && let Some(ui) = self.ui.upgrade()
                {
                    let rows: Vec<TwitchSearchSuggestion> = items
                        .into_iter()
                        .map(|s| TwitchSearchSuggestion {
                            kind: match s.kind {
                                SearchSuggestionKind::Channel => 0,
                                SearchSuggestionKind::Category => 1,
                                SearchSuggestionKind::Query => 2,
                            },
                            text: SharedString::from(s.text.as_str()),
                            login: SharedString::from(s.login.as_str()),
                            slug: SharedString::from(s.slug.as_str()),
                            is_live: s.is_live,
                            is_verified: s.is_verified,
                        })
                        .collect();
                    ui.global::<TwitchShell>()
                        .set_search_suggestions(ModelRc::from(Rc::new(VecModel::from(rows))));
                }
                Vec::new()
            }
            TwitchEvent::AcknowledgeContentWarning => {
                if let Some(tab_id) = self.active_tab_id.get() {
                    let resume_player = {
                        let mut channels = self.channels.borrow_mut();
                        if let Some(ch) = channels.get_mut(&tab_id) {
                            self.acknowledged_warnings
                                .borrow_mut()
                                .insert(ch.login.clone());
                            let was_paused_by_warning = ch.warning_paused_player;
                            ch.warning_paused_player = false;
                            if was_paused_by_warning {
                                ch.paused = false;
                            }
                            was_paused_by_warning
                        } else {
                            false
                        }
                    };
                    if let Some(ui) = self.ui.upgrade() {
                        let tc = ui.global::<TwitchChannel>();
                        self.sync_channel_about_ui(tab_id, &tc);
                        if resume_player {
                            tc.set_paused(false);
                        }
                    }
                    if resume_player
                        && let Some(player) = self.players.borrow().get(&tab_id).cloned()
                    {
                        let _ = player.set_paused(false);
                    }
                    self.sync_active_mpv_bounds(parent_hwnd, true);
                }
                Vec::new()
            }
            TwitchEvent::LeaveContentWarning => self.navigate(TwitchRoute::Home),
            TwitchEvent::ChannelSectionChanged(idx) => {
                if let Some(tab_id) = self.active_tab_id.get() {
                    if let Some(ch) = self.channels.borrow_mut().get_mut(&tab_id) {
                        ch.active_section = idx.clamp(0, 3);
                    }
                    if let Some(ui) = self.ui.upgrade() {
                        let tc = ui.global::<TwitchChannel>();
                        self.sync_channel_content_ui(tab_id, &tc);
                    }
                }
                Vec::new()
            }
            TwitchEvent::CreateClip => self.handle_create_clip(),
            TwitchEvent::MiniLayoutChanged => {
                self.sync_active_mpv_bounds(parent_hwnd, false);
                Vec::new()
            }
            TwitchEvent::MiniReturn => self.handle_mini_return(),
            TwitchEvent::MiniTogglePause => self.handle_toggle_pause(),
            TwitchEvent::MiniToggleMute => self.handle_toggle_mute(),
            TwitchEvent::MiniClose => self.handle_mini_close(),
            TwitchEvent::OpenUserCard {
                login,
                display_name,
            } => {
                self.handle_open_user_card(login, display_name);
                Vec::new()
            }
            TwitchEvent::CloseUserCard => {
                if let Some(tab_id) = self.active_tab_id.get()
                    && let Some(ch) = self.channels.borrow_mut().get_mut(&tab_id)
                {
                    ch.user_card_login = None;
                    ch.user_card_profile = None;
                    ch.user_card_loading = false;
                }
                if let Some(ui) = self.ui.upgrade() {
                    ui.global::<TwitchChannel>()
                        .set_user_card(ChatUserCard::default());
                }
                Vec::new()
            }
            TwitchEvent::UserProfileLoaded {
                tab_id,
                generation,
                login,
                result,
            } => {
                self.handle_user_profile_loaded(tab_id, generation, login, result);
                Vec::new()
            }
            TwitchEvent::OpenReplyThread(root_id) => {
                if let Some(tab_id) = self.active_tab_id.get() {
                    if let Some(ch) = self.channels.borrow_mut().get_mut(&tab_id) {
                        ch.thread_root_id = (!root_id.is_empty()).then_some(root_id);
                    }
                    if let Some(ui) = self.ui.upgrade() {
                        let tc = ui.global::<TwitchChannel>();
                        self.sync_reply_thread_ui(tab_id, &tc);
                    }
                }
                Vec::new()
            }
            TwitchEvent::CloseReplyThread => {
                if let Some(tab_id) = self.active_tab_id.get()
                    && let Some(ch) = self.channels.borrow_mut().get_mut(&tab_id)
                {
                    ch.thread_root_id = None;
                }
                if let Some(ui) = self.ui.upgrade() {
                    let tc = ui.global::<TwitchChannel>();
                    tc.set_thread_open(false);
                    tc.set_thread_title(SharedString::default());
                    tc.set_thread_messages(ModelRc::default());
                }
                Vec::new()
            }
            TwitchEvent::ToggleViewerList(open) => {
                if let Some(tab_id) = self.active_tab_id.get() {
                    if let Some(ch) = self.channels.borrow_mut().get_mut(&tab_id) {
                        ch.viewer_list_open = open;
                    }
                    if open && let Some(ui) = self.ui.upgrade() {
                        let tc = ui.global::<TwitchChannel>();
                        self.sync_viewer_list_ui(tab_id, &tc);
                    }
                }
                Vec::new()
            }
            TwitchEvent::UpdateChatSettings {
                timestamps,
                font_size,
                animated_emotes,
                readable_colors,
                pause_on_hover,
                show_deleted,
                filter_words,
            } => {
                let fs = font_size.clamp(12, 18) as u8;
                self.mutate_settings(|s| {
                    s.chat_timestamps = timestamps;
                    s.chat_font_size = fs;
                    s.chat_animated_emotes = animated_emotes;
                    s.chat_readable_colors = readable_colors;
                    s.chat_pause_on_hover = pause_on_hover;
                    s.chat_show_deleted = show_deleted;
                    s.chat_filter_words = filter_words.clone();
                });
                if !animated_emotes {
                    self.animation_timer.stop();
                }
                if let Some(tab_id) = self.active_tab_id.get()
                    && self.channels.borrow().contains_key(&tab_id)
                {
                    if let Some(ui) = self.ui.upgrade() {
                        let tc = ui.global::<TwitchChannel>();
                        tc.set_chat_timestamps(timestamps);
                        tc.set_chat_font_size(fs as f32);
                        tc.set_chat_animated_emotes(animated_emotes);
                        tc.set_chat_readable_colors(readable_colors);
                        tc.set_chat_pause_on_hover(pause_on_hover);
                        tc.set_chat_show_deleted(show_deleted);
                        tc.set_chat_filter_words(SharedString::from(filter_words.as_str()));
                    }
                    self.repopulate_chat_model_for_tab(tab_id);
                    if let Some(ui) = self.ui.upgrade() {
                        self.bump_chat_revision(&ui);
                    }
                }
                Vec::new()
            }
            TwitchEvent::PopoutChat => {
                let Some(tab_id) = self.active_tab_id.get() else {
                    return Vec::new();
                };
                let login = self
                    .channels
                    .borrow()
                    .get(&tab_id)
                    .map(|ch| ch.login.clone());
                match login {
                    Some(login) => vec![TwitchAction::PopoutChat {
                        url: format!("https://www.twitch.tv/popout/{login}/chat?popout="),
                    }],
                    None => Vec::new(),
                }
            }
            TwitchEvent::RecordEmoteUsed(name) => {
                let trimmed = name.trim().to_string();
                if !trimmed.is_empty() {
                    self.mutate_settings(|s| {
                        s.frequent_emotes.retain(|e| e != &trimmed);
                        s.frequent_emotes.insert(0, trimmed);
                        s.frequent_emotes.truncate(24);
                    });
                }
                Vec::new()
            }
            TwitchEvent::ChatInputEdited(text) => {
                if let Some(tab_id) = self.active_tab_id.get()
                    && let Some(ui) = self.ui.upgrade()
                {
                    let sugs = self
                        .channels
                        .borrow()
                        .get(&tab_id)
                        .map(|ch| compute_chat_suggestions(&text, &ch.chatters, &ch.emotes))
                        .unwrap_or_default();
                    ui.global::<TwitchChannel>()
                        .set_chat_suggestions(ModelRc::from(Rc::new(VecModel::from(sugs))));
                }
                Vec::new()
            }
            TwitchEvent::ApplyChatSuggestion(insert) => {
                if let Some(ui) = self.ui.upgrade() {
                    let tc = ui.global::<TwitchChannel>();
                    let cur = tc.get_chat_input().to_string();
                    let next = apply_suggestion_to_input(&cur, &insert);
                    tc.set_chat_input(SharedString::from(next.as_str()));
                    tc.set_chat_suggestions(ModelRc::default());
                }
                Vec::new()
            }
            TwitchEvent::LoadMore => self.load_more(),
            TwitchEvent::ImageWanted {
                kind,
                index,
                columns,
            } => {
                self.image_wanted(kind, index, columns);
                Vec::new()
            }
            TwitchEvent::CardSizesChanged => {
                if let Some(tab_id) = self.active_tab_id.get()
                    && self.homes.borrow().contains_key(&tab_id)
                {
                    self.sync_active_home_ui(tab_id, false);
                }
                Vec::new()
            }
            TwitchEvent::SidebarRowHovered {
                section,
                index,
                sidebar_right,
                row_y,
                row_height,
                collapsed,
            } => {
                self.handle_sidebar_row_hovered(
                    section,
                    index,
                    sidebar_right,
                    row_y,
                    row_height,
                    collapsed,
                );
                Vec::new()
            }
            TwitchEvent::SidebarRowUnhovered { section, index } => {
                self.hover.unhover((section, index));
                Vec::new()
            }
            TwitchEvent::SidebarHoverClear => {
                self.hover.hide();
                Vec::new()
            }
            TwitchEvent::Overlay(tab_id, action) => {
                self.handle_overlay_action(tab_id, action, parent_hwnd)
            }
            TwitchEvent::ToggleChat => {
                if let Some(ui) = self.ui.upgrade() {
                    let tc = ui.global::<TwitchChannel>();
                    let next = !tc.get_chat_visible();
                    tc.set_chat_visible(next);
                    if !next {
                        self.animation_timer.stop();
                    }
                    self.mutate_settings(|s| s.chat_visible = next);
                }
                self.sync_active_mpv_bounds(parent_hwnd, true);
                Vec::new()
            }
            TwitchEvent::HomeSearch(query) => {
                self.search_suggest_gen
                    .set(self.search_suggest_gen.get().wrapping_add(1));
                if let Some(ui) = self.ui.upgrade() {
                    ui.global::<TwitchShell>()
                        .set_search_suggestions(ModelRc::default());
                }
                // An emptied search box (the X button) stays on the page.
                if query.trim().is_empty() {
                    Vec::new()
                } else {
                    self.navigate(TwitchRoute::Search(query))
                }
            }
            TwitchEvent::HomeOpenChannel(login) => {
                self.navigate(TwitchRoute::Channel(login.trim().to_string()))
            }
            TwitchEvent::HomeRefresh => {
                if let Some(tab_id) = self.active_tab_id.get() {
                    self.reload_tab(tab_id, parent_hwnd)
                } else {
                    Vec::new()
                }
            }
            TwitchEvent::ChannelLoaded {
                tab_id,
                generation,
                is_refresh,
                is_offline_check,
                result,
            } => self.handle_channel_loaded(
                tab_id,
                generation,
                is_refresh,
                is_offline_check,
                result,
                parent_hwnd,
            ),
            TwitchEvent::PlaybackLoaded {
                tab_id,
                generation,
                is_retry,
                result,
            } => self.handle_playback_loaded(tab_id, generation, is_retry, result, parent_hwnd),
            TwitchEvent::ClaimPoints => self.claim_clicked(),
            TwitchEvent::PointsLoaded {
                tab_id,
                generation,
                web_epoch,
                result,
            } => self.points_loaded(tab_id, generation, web_epoch, result),
            TwitchEvent::ClaimDone {
                tab_id,
                generation,
                web_epoch,
                claim,
                result,
            } => self.claim_done(tab_id, generation, web_epoch, claim, result),
            TwitchEvent::WatchReported {
                tab_id,
                generation,
                web_epoch,
                ok,
            } => {
                self.watch_reported(tab_id, generation, web_epoch, ok);
                Vec::new()
            }
            TwitchEvent::BadgesLoaded {
                tab_id,
                generation,
                result,
            } => {
                self.handle_badges_loaded(tab_id, generation, result);
                Vec::new()
            }
            TwitchEvent::EmotesLoaded {
                tab_id,
                generation,
                emotes,
            } => {
                self.handle_emotes_loaded(tab_id, generation, emotes);
                Vec::new()
            }
            TwitchEvent::ChatCardsLoaded {
                tab_id,
                generation,
                result,
            } => {
                self.handle_chat_cards_loaded(tab_id, generation, result);
                Vec::new()
            }
            TwitchEvent::ChannelAboutLoaded {
                tab_id,
                generation,
                result,
            } => {
                self.handle_channel_about_loaded(tab_id, generation, result, parent_hwnd);
                Vec::new()
            }
            TwitchEvent::ChannelContentLoaded {
                tab_id,
                generation,
                result,
            } => {
                self.handle_channel_content_loaded(tab_id, generation, result);
                Vec::new()
            }
            TwitchEvent::HomeLoaded {
                tab_id,
                generation,
                data,
            } => self.handle_home_loaded(tab_id, generation, *data),
            TwitchEvent::SidebarLoaded { epoch, result } => {
                self.handle_sidebar_loaded(epoch, result);
                Vec::new()
            }
            TwitchEvent::PartnerLoaded { login, partner } => {
                self.handle_partner_loaded(login, partner);
                Vec::new()
            }
            TwitchEvent::Chat {
                tab_id,
                generation,
                event,
            } => {
                self.handle_chat_event(tab_id, generation, event);
                Vec::new()
            }
            TwitchEvent::ImageReady(url) => {
                // Convert now, before the small loader cache can push the image out again.
                let sizes = self.requested_images.borrow_mut().remove(&url);
                if let Some(sizes) = sizes
                    && self.active_tab_id.get().is_some()
                {
                    for (w, h, mode) in sizes {
                        self.get_or_request_image_mode(&url, w, h, mode);
                    }
                }
                self.pending_image_urls.borrow_mut().insert(url);
                Vec::new()
            }
        }
    }

    /// Stops video decoding in background tabs nobody listens to (muted or paused) to save memory.
    fn stop_unheard_hidden_video(&self, now: Instant) {
        let grace = self.hidden_video_grace.get();
        let settings = self.current_settings();
        let vol_zero = settings.volume <= 0.001;
        let stop: Vec<i32> = self
            .channels
            .borrow_mut()
            .iter_mut()
            .filter(|(_, ch)| {
                let unheard = self.env_muted || ch.muted || vol_zero || ch.paused;
                ch.vid_enabled && hidden_video_expired(ch.hidden_since, unheard, grace, now)
            })
            .map(|(&id, ch)| {
                ch.vid_enabled = false;
                id
            })
            .collect();
        for id in stop {
            let player = self.players.borrow().get(&id).cloned();
            if let Some(player) = player {
                let _ = player.set_video_enabled(false);
            }
        }
    }

    // -----------------------------------------------------------------------
    // Periodic 1s tick: mpv health/retry, metadata refresh, uptime, diagnostics
    // -----------------------------------------------------------------------

    pub fn on_periodic_tick(
        self: &Rc<Self>,
        tick: u64,
        parent_hwnd: Option<isize>,
    ) -> Vec<TwitchAction> {
        let mut actions = Vec::new();
        if !self.has_any_tabs() {
            return actions;
        }

        let now = Instant::now();
        let active_id = self.active_tab_id.get();

        self.stop_unheard_hidden_video(now);
        self.sync_settings_from_ui();
        if active_id.is_some() {
            self.refresh_sidebar_if_due(now);
        }

        // 1. Poll mpv players (no RefCell borrow held on players map while calling mpv!)
        let player_pairs: Vec<(i32, Rc<MpvPlayer>)> = self
            .players
            .borrow()
            .iter()
            .map(|(&id, p)| (id, Rc::clone(p)))
            .collect();

        let mut states = Vec::with_capacity(player_pairs.len());
        for (id, player) in &player_pairs {
            let st = player.poll_state();
            if tick.is_multiple_of(5)
                && Some(*id) == active_id
                && let Some(diag) = player.diagnostics_summary()
            {
                memory::log_ram_line(&diag);
            }
            states.push((*id, st));
        }

        // 2. Evaluate EOF/stall retries & periodic metadata refreshes
        let mut due_playback_retries: Vec<(i32, u64, String, usize)> = Vec::new();
        let mut due_offline_checks: Vec<(i32, u64, String)> = Vec::new();
        let mut due_meta_refreshes: Vec<(i32, u64, String)> = Vec::new();
        let mut due_chat_cards: Vec<(i32, u64, String)> = Vec::new();
        let mut mini_ended: Vec<i32> = Vec::new();
        let mut update_active_uptime = false;
        let mut update_active_chat_cards = false;
        let chat_panel_shown = self.is_chat_panel_shown();

        {
            let mut channels = self.channels.borrow_mut();
            let homes = self.homes.borrow();
            for (tab_id, st) in states {
                let Some(ch) = channels.get_mut(&tab_id) else {
                    if homes.get(&tab_id).is_some_and(|h| h.mini_player.is_some())
                        && (st.eof_reached || st.end_file_seen)
                    {
                        mini_ended.push(tab_id);
                    }
                    continue;
                };
                ch.mpv_state = st;

                let in_flight = ch
                    .fetch_started
                    .is_some_and(|t| now.duration_since(t) < FETCH_LOST_AFTER);
                // A line switch under way has its own time limit.
                let switching = self.ads_switching(tab_id);
                if ch.status == TwitchStatus::Live && !ch.paused && !in_flight && !switching {
                    if ch.retry.is_due(now) {
                        ch.retry.next_retry_at = None;
                        ch.fetch_started = Some(now);
                        let sim_fail = ch.simulated_retry_failures;
                        if ch.simulated_retry_failures > 0 {
                            ch.simulated_retry_failures -= 1;
                        }
                        due_playback_retries.push((tab_id, ch.generation, ch.login.clone(), sim_fail));
                    } else if ch.retry.next_retry_at.is_none() {
                        let since_load = ch
                            .mpv_loaded_at
                            .map(|t| now.duration_since(t))
                            .unwrap_or(Duration::ZERO);
                        let eof_or_dead = since_load >= STREAM_LOAD_GRACE
                            && (st.eof_reached || st.idle_active || st.end_file_seen);

                        // End of file before stall: an ended stream is also "core idle".
                        let stalled = st.core_idle && since_load >= STREAM_STALL_GRACE;
                        if eof_or_dead || stalled {
                            ch.mpv_healthy_since = None;
                            let give_up = eof_or_dead
                                || now.duration_since(*ch.mpv_stalled_since.get_or_insert(now))
                                    >= STREAM_STALL_THRESHOLD;
                            if give_up {
                                ch.mpv_stalled_since = None;
                                let what = if eof_or_dead { "EOF/idle" } else { "stall" };
                                match ch.retry.schedule_next(now) {
                                    RetryDecision::RetryAfter(d) => {
                                        memory::log_ram_line(&format!(
                                            "[twitch] stream {what} on {}, retry #{} in {}s",
                                            ch.login,
                                            ch.retry.attempt,
                                            d.as_secs()
                                        ));
                                    }
                                    RetryDecision::CheckOffline => {
                                        ch.fetch_started = Some(now);
                                        due_offline_checks.push((
                                            tab_id,
                                            ch.generation,
                                            ch.login.clone(),
                                        ));
                                    }
                                }
                            }
                        } else if !st.core_idle && !st.eof_reached && !st.idle_active {
                            ch.mpv_stalled_since = None;
                            let healthy_for = now.duration_since(
                                *ch.mpv_healthy_since.get_or_insert(now),
                            );
                            if healthy_for >= STREAM_HEALTHY_RESET && ch.retry.attempt > 0 {
                                ch.retry.reset();
                            }
                        }
                    }
                }
            }

            // Periodic metadata refresh for the visible channel tab (60s live, 5m offline)
            if let Some(aid) = active_id
                && let Some(ch) = channels.get_mut(&aid)
            {
                let interval = match ch.status {
                    TwitchStatus::Live => Some(LIVE_META_REFRESH),
                    TwitchStatus::Offline => Some(OFFLINE_META_REFRESH),
                    _ => None,
                };
                if let Some(iv) = interval
                    && now.duration_since(ch.last_meta_refresh) >= iv
                {
                    ch.last_meta_refresh = now;
                    due_meta_refreshes.push((aid, ch.generation, ch.login.clone()));
                }
                update_active_uptime =
                    ch.status == TwitchStatus::Live && !ch.started_at.is_empty();

                if chat_panel_shown {
                    let cards_interval = if ch.chat_cards.has_live_event() {
                        CHAT_CARDS_POLL_ACTIVE
                    } else {
                        CHAT_CARDS_POLL_IDLE
                    };
                    let cards_timed_out = ch.chat_cards_in_flight
                        && ch.last_cards_poll
                            .is_some_and(|t| now.duration_since(t) >= FETCH_LOST_AFTER);
                    if cards_timed_out {
                        ch.chat_cards_in_flight = false;
                    }
                    if !ch.chat_cards_in_flight
                        && ch.last_cards_poll
                            .is_none_or(|t| now.duration_since(t) >= cards_interval)
                    {
                        ch.chat_cards_in_flight = true;
                        ch.last_cards_poll = Some(now);
                        due_chat_cards.push((aid, ch.generation, ch.login.clone()));
                    }
                    update_active_chat_cards = ch.chat_cards.has_live_event();
                }
            }
        }

        if update_active_chat_cards
            && let Some(aid) = active_id
        {
            self.sync_chat_cards_ui(aid);
        }

        if update_active_uptime
            && let Some(aid) = active_id
            && let Some(ui) = self.ui.upgrade()
            && let Some(ch) = self.channels.borrow().get(&aid)
        {
            let uptime = format_uptime(&ch.started_at);
            let tc = ui.global::<TwitchChannel>();
            tc.set_uptime(SharedString::from(uptime.as_str()));
            tc.set_uptime_chars(uptime_chars_model(&uptime));
        }

        if self.show_stats.get()
            && let Some(aid) = active_id
        {
            self.sync_overlay(aid);
        }

        let client = self.client.borrow().clone();
        if let Some(client) = client {
            for (tab_id, generation, login, sim_fail) in due_playback_retries {
                if sim_fail > 0 {
                    let bg = self.bg_sender();
                    bg(TwitchEvent::PlaybackLoaded {
                        tab_id,
                        generation,
                        is_retry: true,
                        result: Err(TwitchError::Network("simulerat spellistefel".into())),
                    });
                } else {
                    self.spawn_playback_fetch(client.clone(), tab_id, generation, login, true);
                }
            }
            for (tab_id, generation, login) in due_offline_checks {
                self.spawn_channel_fetch(client.clone(), tab_id, generation, login, false, true);
            }
            for (tab_id, generation, login) in due_meta_refreshes {
                self.spawn_channel_fetch(client.clone(), tab_id, generation, login, true, false);
            }
            for (tab_id, generation, login) in due_chat_cards {
                self.spawn_chat_cards_fetch(client.clone(), tab_id, generation, login);
            }
        }

        if tick.is_multiple_of(30) {
            self.prune_unused_slint_images();
        }
        for tab_id in mini_ended {
            actions.extend(self.close_mini_player_for_tab(tab_id));
        }
        actions.extend(self.rewards_tick(now));
        let _ = parent_hwnd;
        actions.extend(self.flush_avatar_if_ready());
        actions
    }

    // -----------------------------------------------------------------------
    // Script / test helpers + dump JSON
    // -----------------------------------------------------------------------

    pub fn simulate_stream_failure(&self, fail_retries: usize) {
        let Some(tab_id) = self.active_tab_id.get() else {
            return;
        };
        let now = Instant::now();
        {
            let mut channels = self.channels.borrow_mut();
            let Some(ch) = channels.get_mut(&tab_id) else {
                return;
            };
            ch.simulated_retry_failures = fail_retries;
            ch.mpv_loaded_at = Some(now - Duration::from_secs(30));
            ch.mpv_healthy_since = None;
            ch.retry.reset();
            let _ = ch.retry.schedule_next(now);
        }
        let player = self.players.borrow().get(&tab_id).cloned();
        if let Some(player) = player {
            player.stop();
        }
    }

    /// Posts a click to the visible video window, where the player overlay takes it.
    pub fn click_video_for_script(&self, x: i32, y: i32) {
        let player = self
            .active_tab_id
            .get()
            .and_then(|id| self.players.borrow().get(&id).cloned());
        if let Some(player) = player {
            window_ops::post_click(player.hwnd(), x, y);
        }
    }

    pub fn scroll_chat_for_script(&self, notches: i32) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let tc = ui.global::<TwitchChannel>();
        if !tc.get_chat_visible() || tc.get_fullscreen() {
            return;
        }
        let scale = f64::from(ui.window().scale_factor()).max(0.5);
        let size = ui.window().size();
        let win_w = (f64::from(size.width) / scale) as f32;
        let win_h = (f64::from(size.height) / scale) as f32;
        let chrome_h = ui.get_chrome_height();
        let video_w = tc.get_video_width();
        let video_h = tc.get_video_height();

        let (x, y) = if win_w >= 800.0 {
            // Side chat on the right
            let chat_left = video_w.max(win_w - 340.0);
            ((chat_left + win_w) * 0.5, chrome_h + (win_h - chrome_h) * 0.5)
        } else {
            // Bottom chat
            (win_w * 0.5, (chrome_h + video_h + 130.0).min(win_h - 40.0))
        };

        let pos = slint::LogicalPosition::new(x, y);
        ui.window()
            .dispatch_event(slint::platform::WindowEvent::PointerMoved { position: pos });
        let step = if notches > 0 { 60.0 } else { -60.0 };
        for _ in 0..notches.unsigned_abs() {
            ui.window()
                .dispatch_event(slint::platform::WindowEvent::PointerScrolled {
                    position: pos,
                    delta_x: 0.0,
                    delta_y: step,
                });
        }
    }

    /// Feeds a raw IRC line (e.g. `ROOMSTATE`, `NOTICE`, `PRIVMSG`) into the active channel's
    /// chat through the normal IRC parser, for test scripts. Since `SIMPLEBROWSER_SCRIPT` splits
    /// commands on `;`, `|` inside the leading `@tags` prefix is accepted as a tag separator.
    pub fn inject_chat_irc_for_script(&self, raw_line: &str) {
        let Some(tab_id) = self.active_tab_id.get() else {
            return;
        };
        let Some(generation) = self.channels.borrow().get(&tab_id).map(|c| c.generation) else {
            return;
        };
        let normalized = normalize_script_irc_line(raw_line);
        let Some(event) = parse_irc_event(&normalized) else {
            eprintln!("script: ignored twitch-irc line: {raw_line}");
            return;
        };
        self.handle_chat_event(tab_id, generation, event);
        self.flush_active_channel_chat(tab_id);
    }

    /// Dispatches a logical pointer move or click on the main window without touching the real
    /// cursor, for test scripts.
    pub fn dispatch_pointer_for_script(&self, action: &str, x: f32, y: f32) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let pos = slint::LogicalPosition::new(x, y);
        ui.window()
            .dispatch_event(slint::platform::WindowEvent::PointerMoved { position: pos });
        let button = match action {
            "left" => Some(slint::platform::PointerEventButton::Left),
            "right" => Some(slint::platform::PointerEventButton::Right),
            _ => None,
        };
        if let Some(button) = button {
            ui.window()
                .dispatch_event(slint::platform::WindowEvent::PointerPressed {
                    position: pos,
                    button,
                });
            ui.window()
                .dispatch_event(slint::platform::WindowEvent::PointerReleased {
                    position: pos,
                    button,
                });
        }
    }

    pub fn format_dump_json(&self, active_tab_id: i32) -> Option<String> {
        let total_twitch_tabs = self.channels.borrow().len() + self.homes.borrow().len();
        let img_cache_entries = self.slint_images.borrow().len();
        let has_client = self.client.borrow().is_some();
        let has_image_loader = self.image_loader.borrow().is_some();

        if let Some(ch) = self.channels.borrow().get(&active_tab_id) {
            let status_str = match ch.status {
                TwitchStatus::Loading => "loading",
                TwitchStatus::Live => "live",
                TwitchStatus::Offline => "offline",
                TwitchStatus::Error => "error",
            };
            let settings = self.current_settings();
            let chat_at_bottom = self
                .ui
                .upgrade()
                .map(|ui| ui.global::<TwitchChannel>().get_chat_at_bottom())
                .unwrap_or(true);
            let theater = self
                .ui
                .upgrade()
                .map(|ui| ui.global::<TwitchChannel>().get_theater())
                .unwrap_or(false);
            let quality_ids: Vec<&str> = ch.qualities.iter().map(|q| q.id.as_str()).collect();
            let quality_name = ch
                .current_quality()
                .map(|q| quality_label(&ch.qualities, q))
                .unwrap_or_default();

            let mut val = serde_json::json!({
                "kind": "channel",
                "login": ch.login,
                "status": status_str,
                "message": ch.message,
                "quality": ch.selected_quality_id,
                "quality_name": quality_name,
                "qualities": quality_ids,
                "paused": ch.paused,
                "awaiting_play": ch.awaiting_play,
                "muted": self.env_muted || ch.muted,
                "user_muted": ch.muted,
                "volume": settings.volume,
                "theater": theater,
                "fullscreen": self.fullscreen_active.get(),
                "followers": ch.followers,
                "description_chars": ch.description.chars().count(),
                "tags": ch.tags,
                "partner": ch.partner,
                "game": ch.game,
                "viewers": ch.viewers,
                "has_uptime": !ch.started_at.is_empty(),
                "sidebar": self.sidebar_dump(),
                "chat_visible": settings.chat_visible,
                "chat_at_bottom": chat_at_bottom,
                "chat_rows": self.chat_model.row_count(),
                "chat_stored": ch.stored_chat.len(),
                "chat_animations": self.animations.borrow().dump_json(),
                "chat_connected": ch.chat_connected,
                "chat_status": ch.chat_status,
                "mpv_width": ch.mpv_state.width,
                "mpv_height": ch.mpv_state.height,
                "mpv_core_idle": ch.mpv_state.core_idle,
                "mpv_eof_reached": ch.mpv_state.eof_reached,
                "mpv_idle_active": ch.mpv_state.idle_active,
                "mpv_vid_enabled": ch.vid_enabled,
                "generation": ch.generation,
                "retry_attempt": ch.retry.attempt,
                "twitch_tabs": total_twitch_tabs,
                "image_cache_entries": img_cache_entries,
                "has_client": has_client,
                "has_image_loader": has_image_loader,
            });
            val["chat_modes"] = serde_json::json!(
                ch.room_state
                    .format_modes_sv_for(ch.follow_age, now_unix_secs())
            );
            val["emote_preview_cache"] = serde_json::json!(self.emote_preview_cache.borrow().len());
            val["page_scroll"] = serde_json::json!(self.ui.upgrade().map(|ui| {
                let tc = ui.global::<TwitchChannel>();
                [tc.get_page_scroll(), tc.get_page_scroll_max()]
            }));
            // x, y, width, height and the rows scrolled out at the top.
            val["video_window"] = serde_json::json!(
                self.last_mpv_bounds
                    .get()
                    .map(|(b, clipped)| [b.x, b.y, b.width, b.height, clipped])
            );
            self.rewards_dump(ch, &mut val);
            self.ads_dump(active_tab_id, &mut val);
            return Some(val.to_string());
        }

        if let Some(home) = self.homes.borrow().get(&active_tab_id) {
            let rows: Vec<StreamCardInfo> = (0..self.home_model.row_count())
                .filter_map(|i| self.home_model.row_data(i))
                .collect();
            let status_str = if home.loading {
                "loading"
            } else if !home.message.is_empty() && home.cards.is_empty() {
                "error"
            } else {
                "ready"
            };
            let featured = self
                .ui
                .upgrade()
                .filter(|ui| ui.global::<TwitchHome>().get_has_featured())
                .map(|ui| ui.global::<TwitchHome>().get_featured());
            let art_loaded = (0..self.category_model.row_count())
                .filter_map(|i| self.category_model.row_data(i))
                .filter(|c| c.has_art)
                .count();
            let val = serde_json::json!({
                "kind": "home",
                "status": status_str,
                "message": home.message,
                "route": sb_twitch::canonical_url(&home.route),
                "home_streams": rows.len(),
                "home_thumbnails_loaded": rows.iter().filter(|c| c.has_thumbnail).count(),
                "home_avatars_loaded": rows.iter().filter(|c| c.has_avatar).count(),
                "featured": featured.as_ref().map(|f| f.login.as_str()),
                "featured_has_images": featured.as_ref().map(|f| f.has_thumbnail && f.has_avatar),
                "categories": home.categories.len(),
                "category_art_loaded": art_loaded,
                "category": home.category.as_ref().map(|c| c.name.as_str()),
                "first_login": rows.first().map(|c| c.login.as_str()),
                "first_category": home.categories.first().map(|c| c.slug.as_str()),
                "home_limit": home.home_limit,
                "fetch_limit": home.limit,
                "can_load_more": home.can_fetch_more(),
                "wanted_streams": home.wanted_streams.len(),
                "wanted_categories": home.wanted_categories.len(),
                "sidebar": self.sidebar_dump(),
                "generation": home.generation,
                "twitch_tabs": total_twitch_tabs,
                "image_cache_entries": img_cache_entries,
                "has_client": has_client,
                "has_image_loader": has_image_loader,
                "mpv_players": crate::player::live_player_count(),
            });
            return Some(val.to_string());
        }

        if total_twitch_tabs > 0 || has_client || has_image_loader || img_cache_entries > 0 {
            let bg_channels: Vec<serde_json::Value> = self
                .channels
                .borrow()
                .iter()
                .map(|(&id, ch)| {
                    serde_json::json!({
                        "tab_id": id,
                        "login": ch.login,
                        "vid_enabled": ch.vid_enabled,
                        "paused": ch.paused,
                        "mpv_core_idle": ch.mpv_state.core_idle,
                        "mpv_width": ch.mpv_state.width,
                        "mpv_height": ch.mpv_state.height,
                        "chat_stored": ch.stored_chat.len(),
                        "chat_connected": ch.chat_connected,
                        "generation": ch.generation,
                    })
                })
                .collect();
            let val = serde_json::json!({
                "kind": "background",
                "twitch_tabs": total_twitch_tabs,
                "image_cache_entries": img_cache_entries,
                "has_client": has_client,
                "has_image_loader": has_image_loader,
                "background_channels": bg_channels,
                "mpv_players": crate::player::live_player_count(),
            });
            return Some(val.to_string());
        }

        None
    }

    fn sidebar_dump(&self) -> serde_json::Value {
        let avatars = (0..self.sidebar_model.row_count())
            .filter_map(|i| self.sidebar_model.row_data(i))
            .filter(|c| c.has_avatar)
            .count();
        serde_json::json!({
            "channels": self.sidebar_model.row_count(),
            "avatars": avatars,
            "collapsed": self.ui.upgrade().map(|ui| {
                ui.global::<TwitchShell>().get_sidebar_collapsed()
            }),
            "hover_visible": self.hover.is_visible(),
            "hover_alive": self.hover.is_window_alive(),
        })
    }

    // -----------------------------------------------------------------------
    // Internal handlers for UI commands & worker completions
    // -----------------------------------------------------------------------

    fn handle_select_quality(
        self: &Rc<Self>,
        id_or_name: &str,
        parent_hwnd: Option<isize>,
    ) -> Vec<TwitchAction> {
        let Some(tab_id) = self.active_tab_id.get() else {
            return Vec::new();
        };
        let is_auto = id_or_name.eq_ignore_ascii_case("auto");
        let video_phys_h = self.current_video_physical_height(parent_hwnd);
        let (chosen, ch_muted) = {
            let mut channels = self.channels.borrow_mut();
            let Some(ch) = channels.get_mut(&tab_id) else {
                return Vec::new();
            };
            let picked = if is_auto {
                pick_quality(&ch.qualities, None, video_phys_h).cloned()
            } else {
                match_preferred_quality(&ch.qualities, id_or_name).cloned()
            };
            let Some(q) = picked else {
                return Vec::new();
            };
            ch.auto_quality = is_auto;
            ch.selected_quality_id = q.id.clone();
            ch.paused = false;
            ch.retry.reset();
            ch.fetch_started = None;
            ch.mpv_loaded_at = Some(Instant::now());
            ch.mpv_stalled_since = None;
            (q, ch.muted)
        };

        self.mutate_settings(|s| {
            s.preferred_quality = if is_auto {
                None
            } else {
                Some(chosen.id.clone())
            };
        });

        if let Some(ui) = self.ui.upgrade() {
            let tc = ui.global::<TwitchChannel>();
            tc.set_quality_id(SharedString::from(chosen.id.as_str()));
            tc.set_paused(false);
        }
        self.sync_overlay(tab_id);

        let player = self.players.borrow().get(&tab_id).cloned();
        if let Some(player) = player {
            let login = self
                .channels
                .borrow()
                .get(&tab_id)
                .map(|c| c.login.clone())
                .unwrap_or_default();
            let play_url = self.ads_playback_url(tab_id, &login, &chosen.id, &chosen.url);
            let _ = player.load_url(&play_url);
            self.ads_main_loaded(tab_id);
            self.sync_active_mpv_bounds(parent_hwnd, true);
        }

        let audible = !self.env_muted && !ch_muted;
        vec![TwitchAction::UpdateTabMeta {
            tab_id,
            title: None,
            loading: None,
            audible: Some(audible),
            muted: None,
        }]
    }

    fn handle_toggle_pause(self: &Rc<Self>) -> Vec<TwitchAction> {
        let Some(tab_id) = self.active_tab_id.get() else {
            return Vec::new();
        };
        if self
            .channels
            .borrow()
            .get(&tab_id)
            .is_some_and(|c| c.awaiting_play && c.status == TwitchStatus::Live)
        {
            return self.start_awaited_stream(tab_id);
        }
        let (paused, resume_info, ch_muted) = {
            let mut channels = self.channels.borrow_mut();
            if let Some(ch) = channels.get_mut(&tab_id) {
                if ch.status != TwitchStatus::Live {
                    return Vec::new();
                }
                ch.paused = !ch.paused;
                let resume_info = if !ch.paused {
                    ch.retry.reset();
                    ch.fetch_started = None;
                    ch.mpv_loaded_at = Some(Instant::now());
                    ch.mpv_stalled_since = None;
                    ch.current_quality()
                        .map(|q| (ch.login.clone(), q.id.clone(), q.url.clone()))
                } else {
                    None
                };
                (ch.paused, resume_info, ch.muted)
            } else {
                drop(channels);
                let mut homes = self.homes.borrow_mut();
                let Some(mini) = homes.get_mut(&tab_id).and_then(|h| h.mini_player.as_mut()) else {
                    return Vec::new();
                };
                mini.paused = !mini.paused;
                let (paused, muted) = (mini.paused, mini.muted);
                drop(homes);
                if let Some(player) = self.players.borrow().get(&tab_id).cloned() {
                    let _ = player.set_paused(paused);
                }
                if let Some(ui) = self.ui.upgrade() {
                    ui.global::<TwitchHome>().set_mini_paused(paused);
                }
                self.sync_overlay(tab_id);
                return vec![TwitchAction::UpdateTabMeta {
                    tab_id,
                    title: None,
                    loading: None,
                    audible: Some(mini_audible(paused, self.env_muted, muted)),
                    muted: None,
                }];
            }
        };

        let player = self.players.borrow().get(&tab_id).cloned();
        if let Some(player) = player {
            if paused {
                let _ = player.set_paused(true);
            } else if let Some((login, qid, url)) = resume_info {
                // Jump to live edge on resume by reloading the variant stream URL.
                let play_url = self.ads_playback_url(tab_id, &login, &qid, &url);
                let _ = player.load_url(&play_url);
                self.ads_resumed(tab_id);
            } else {
                let _ = player.set_paused(false);
            }
        }

        if let Some(ui) = self.ui.upgrade() {
            ui.global::<TwitchChannel>().set_paused(paused);
        }
        self.sync_overlay(tab_id);

        let audible = !paused && !self.env_muted && !ch_muted;
        vec![TwitchAction::UpdateTabMeta {
            tab_id,
            title: None,
            loading: None,
            audible: Some(audible),
            muted: None,
        }]
    }

    /// The first press of play on a channel that a page opened without a user gesture.
    fn start_awaited_stream(self: &Rc<Self>, tab_id: i32) -> Vec<TwitchAction> {
        let (generation, login) = {
            let mut channels = self.channels.borrow_mut();
            let Some(ch) = channels.get_mut(&tab_id) else {
                return Vec::new();
            };
            ch.awaiting_play = false;
            ch.paused = false;
            ch.status = TwitchStatus::Loading;
            ch.message = "Hämtar videoström…".to_string();
            ch.fetch_started = Some(Instant::now());
            (ch.generation, ch.login.clone())
        };
        let client = self.ensure_resources();
        self.spawn_playback_fetch(client, tab_id, generation, login, false);

        let mut actions = vec![TwitchAction::UpdateTabMeta {
            tab_id,
            title: None,
            loading: Some(true),
            audible: Some(false),
            muted: None,
        }];
        self.sync_active_channel_ui(tab_id, false, None, &mut actions);
        actions
    }

    fn handle_set_volume(self: &Rc<Self>, vol: f32) -> Vec<TwitchAction> {
        let Some(tab_id) = self.active_tab_id.get() else {
            return Vec::new();
        };
        let clamped = if vol.is_finite() {
            vol.clamp(0.0, 1.0)
        } else {
            0.8
        };
        self.mutate_settings(|s| {
            s.volume = clamped;
        });

        let (was_muted, new_muted, is_live_unpaused, is_mini) = {
            let mut channels = self.channels.borrow_mut();
            if let Some(ch) = channels.get_mut(&tab_id) {
                let was = ch.muted;
                if clamped > 0.001 && ch.muted {
                    ch.muted = false;
                }
                (was, ch.muted, ch.status == TwitchStatus::Live && !ch.paused, false)
            } else {
                drop(channels);
                let mut homes = self.homes.borrow_mut();
                let Some(mini) = homes.get_mut(&tab_id).and_then(|h| h.mini_player.as_mut()) else {
                    return Vec::new();
                };
                let was = mini.muted;
                if clamped > 0.001 && mini.muted {
                    mini.muted = false;
                }
                (was, mini.muted, !mini.paused, true)
            }
        };
        let eff_muted = self.env_muted || new_muted;

        if let Some(ui) = self.ui.upgrade() {
            if is_mini {
                ui.global::<TwitchHome>().set_mini_muted(eff_muted);
            } else {
                let tc = ui.global::<TwitchChannel>();
                tc.set_volume(clamped);
                tc.set_muted(eff_muted);
            }
        }

        if let Some(player) = self.players.borrow().get(&tab_id).cloned() {
            let _ = player.set_volume(clamped);
            let _ = player.set_mute(eff_muted);
        }
        self.sync_overlay(tab_id);

        // Raising the volume unmutes: this tab's sound icon follows.
        if was_muted != new_muted {
            vec![TwitchAction::UpdateTabMeta {
                tab_id,
                title: None,
                loading: None,
                audible: Some(is_live_unpaused && !eff_muted),
                muted: Some(new_muted),
            }]
        } else {
            Vec::new()
        }
    }

    /// Sets per-tab mute for a Twitch channel or miniplayer (active or background) and emits
    /// metadata updates only for `tab_id`.
    pub fn set_tab_muted(&self, tab_id: i32, muted: bool) -> Vec<TwitchAction> {
        let Some((is_live, is_paused, is_mini)) = ({
            let mut channels = self.channels.borrow_mut();
            if let Some(ch) = channels.get_mut(&tab_id) {
                ch.muted = muted;
                Some((ch.status == TwitchStatus::Live, ch.paused, false))
            } else {
                drop(channels);
                self.homes
                    .borrow_mut()
                    .get_mut(&tab_id)
                    .and_then(|h| h.mini_player.as_mut())
                    .map(|mini| {
                        mini.muted = muted;
                        (true, mini.paused, true)
                    })
            }
        }) else {
            return Vec::new();
        };

        let eff_muted = self.env_muted || muted;
        if let Some(player) = self.players.borrow().get(&tab_id).cloned() {
            let _ = player.set_mute(eff_muted);
        }
        if self.active_tab_id.get() == Some(tab_id)
            && let Some(ui) = self.ui.upgrade()
        {
            if is_mini {
                ui.global::<TwitchHome>().set_mini_muted(eff_muted);
            } else {
                ui.global::<TwitchChannel>().set_muted(eff_muted);
            }
        }
        self.sync_overlay(tab_id);

        vec![TwitchAction::UpdateTabMeta {
            tab_id,
            title: None,
            loading: None,
            audible: Some(is_live && !is_paused && !eff_muted),
            muted: Some(muted),
        }]
    }

    fn handle_toggle_mute(self: &Rc<Self>) -> Vec<TwitchAction> {
        let Some(tab_id) = self.active_tab_id.get() else {
            return Vec::new();
        };
        let next_muted = {
            let channels = self.channels.borrow();
            if let Some(ch) = channels.get(&tab_id) {
                !ch.muted
            } else {
                drop(channels);
                let homes = self.homes.borrow();
                let Some(mini) = homes.get(&tab_id).and_then(|h| h.mini_player.as_ref()) else {
                    return Vec::new();
                };
                !mini.muted
            }
        };
        self.set_tab_muted(tab_id, next_muted)
    }

    fn handle_mini_return(&self) -> Vec<TwitchAction> {
        let Some(tab_id) = self.active_tab_id.get() else {
            return Vec::new();
        };
        let login = self
            .homes
            .borrow()
            .get(&tab_id)
            .and_then(|h| h.mini_player.as_ref().map(|m| m.login.clone()));
        match login {
            Some(login) => self.navigate(TwitchRoute::Channel(login)),
            None => Vec::new(),
        }
    }

    fn handle_mini_close(&self) -> Vec<TwitchAction> {
        let Some(tab_id) = self.active_tab_id.get() else {
            return Vec::new();
        };
        self.close_mini_player_for_tab(tab_id)
    }

    fn close_mini_player_for_tab(&self, tab_id: i32) -> Vec<TwitchAction> {
        let cleared = {
            let mut homes = self.homes.borrow_mut();
            if let Some(home) = homes.get_mut(&tab_id)
                && home.mini_player.take().is_some()
            {
                true
            } else {
                false
            }
        };
        if !cleared {
            return Vec::new();
        }
        self.destroy_player(tab_id);
        if self.active_tab_id.get() == Some(tab_id) {
            self.sync_mini_player_ui(tab_id);
        }
        vec![TwitchAction::UpdateTabMeta {
            tab_id,
            title: None,
            loading: None,
            audible: Some(false),
            muted: None,
        }]
    }

    fn sync_mini_player_ui(&self, tab_id: i32) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let th = ui.global::<TwitchHome>();
        let mini = self
            .homes
            .borrow()
            .get(&tab_id)
            .and_then(|h| h.mini_player.clone());
        if let Some(mini) = mini {
            th.set_mini_active(true);
            th.set_mini_login(SharedString::from(mini.login.as_str()));
            th.set_mini_name(SharedString::from(mini.display_name.as_str()));
            th.set_mini_game(SharedString::from(mini.game.as_str()));
            th.set_mini_paused(mini.paused);
            th.set_mini_muted(self.env_muted || mini.muted);
        } else {
            th.set_mini_active(false);
            th.set_mini_login(SharedString::default());
            th.set_mini_name(SharedString::default());
            th.set_mini_game(SharedString::default());
            th.set_mini_paused(false);
            th.set_mini_muted(false);
        }
    }

    fn handle_open_as_web(&self) -> Vec<TwitchAction> {
        let Some(tab_id) = self.active_tab_id.get() else {
            return Vec::new();
        };
        if let Some(ch) = self.channels.borrow().get(&tab_id) {
            let url = sb_twitch::canonical_url(&TwitchRoute::Channel(ch.login.clone()));
            return vec![TwitchAction::OpenAsWeb { tab_id, url }];
        }
        if let Some(home) = self.homes.borrow().get(&tab_id) {
            let url = sb_twitch::canonical_url(&home.route);
            return vec![TwitchAction::OpenAsWeb { tab_id, url }];
        }
        Vec::new()
    }

    /// Goes to `route` in the visible Twitch tab, with a new history entry.
    fn navigate(&self, route: TwitchRoute) -> Vec<TwitchAction> {
        let Some(tab_id) = self.active_tab_id.get() else {
            return Vec::new();
        };
        let Some(route) = checked_route(route) else {
            return Vec::new();
        };
        let current = match self.channels.borrow().get(&tab_id) {
            Some(ch) => Some(TwitchRoute::Channel(ch.login.clone())),
            None => self.homes.borrow().get(&tab_id).map(|h| h.route.clone()),
        };
        // A click on the page that is already open adds nothing to the history.
        if current.as_ref() == Some(&route) {
            return Vec::new();
        }
        vec![TwitchAction::NavigateRoute {
            tab_id,
            route,
            push_history: true,
        }]
    }

    fn toggle_theater(&self) -> Vec<TwitchAction> {
        let Some(tab_id) = self.active_tab_id.get() else {
            return Vec::new();
        };
        if self.fullscreen_active.get() {
            return Vec::new();
        }
        let theater = {
            let mut channels = self.channels.borrow_mut();
            let Some(ch) = channels.get_mut(&tab_id) else {
                return Vec::new();
            };
            ch.theater = !ch.theater;
            ch.theater
        };
        if let Some(ui) = self.ui.upgrade() {
            ui.global::<TwitchChannel>().set_theater(theater);
        }
        self.sync_overlay(tab_id);
        let post = Rc::clone(&self.post_event);
        Timer::single_shot(Duration::ZERO, move || {
            post(TwitchEvent::LayoutChanged);
        });
        Vec::new()
    }

    fn handle_overlay_action(
        self: &Rc<Self>,
        tab_id: i32,
        action: OverlayAction,
        parent_hwnd: Option<isize>,
    ) -> Vec<TwitchAction> {
        // A click that was queued before the tab was left must not act on another one.
        if self.active_tab_id.get() != Some(tab_id) {
            return Vec::new();
        }
        let is_mini = self
            .homes
            .borrow()
            .get(&tab_id)
            .is_some_and(|h| h.mini_player.is_some());
        if is_mini {
            return match action {
                OverlayAction::TogglePause => self.handle_toggle_pause(),
                OverlayAction::ToggleMute => self.handle_toggle_mute(),
                OverlayAction::SetVolume(vol) => self.handle_set_volume(vol),
                OverlayAction::ToggleFullscreen | OverlayAction::ToggleTheater => {
                    self.handle_mini_return()
                }
                _ => Vec::new(),
            };
        }
        match action {
            OverlayAction::TogglePause => self.handle_toggle_pause(),
            OverlayAction::ToggleMute => self.handle_toggle_mute(),
            OverlayAction::SetVolume(vol) => self.handle_set_volume(vol),
            OverlayAction::SelectQuality(id) => self.handle_select_quality(&id, parent_hwnd),
            OverlayAction::ToggleLowLatency => {
                let next = !self.low_latency.get();
                self.low_latency.set(next);
                if let Some(tab_id) = self.active_tab_id.get() {
                    if let Some(player) = self.players.borrow().get(&tab_id).cloned() {
                        player.set_low_latency(next);
                    }
                    self.sync_overlay(tab_id);
                }
                Vec::new()
            }
            OverlayAction::ToggleVideoStats => {
                let next = !self.show_stats.get();
                self.show_stats.set(next);
                if let Some(tab_id) = self.active_tab_id.get() {
                    self.sync_overlay(tab_id);
                }
                Vec::new()
            }
            OverlayAction::PopoutPlayer => {
                let Some(tab_id) = self.active_tab_id.get() else {
                    return Vec::new();
                };
                let pop = {
                    let mut channels = self.channels.borrow_mut();
                    let Some(ch) = channels.get_mut(&tab_id) else {
                        return Vec::new();
                    };
                    ch.paused = true;
                    let url = ch
                        .current_quality()
                        .map(|q| format!("simple://video?{}", q.url))
                        .unwrap_or_else(|| {
                            sb_twitch::canonical_url(&TwitchRoute::Channel(ch.login.clone()))
                        });
                    (url, ch.display_name.clone())
                };
                if let Some(player) = self.players.borrow().get(&tab_id).cloned() {
                    let _ = player.set_paused(true);
                }
                if let Some(ui) = self.ui.upgrade() {
                    ui.global::<TwitchChannel>().set_paused(true);
                }
                self.sync_overlay(tab_id);
                vec![TwitchAction::PopoutPlayer {
                    url: pop.0,
                }]
            }
            OverlayAction::CreateClip => self.handle_create_clip(),
            OverlayAction::ToggleFullscreen => vec![TwitchAction::ToggleFullscreen],
            OverlayAction::ToggleTheater => self.toggle_theater(),
            // The menu lives in the overlay itself.
            OverlayAction::OpenQualityMenu(_) => Vec::new(),
            OverlayAction::ScrollPage(delta) => {
                if let Some(ui) = self.ui.upgrade() {
                    // 60 px a notch, as the wheel does over the rest of the page.
                    ui.global::<TwitchChannel>()
                        .invoke_scroll_page(delta as f32 / 2.0);
                }
                Vec::new()
            }
        }
    }

    fn handle_create_clip(&self) -> Vec<TwitchAction> {
        let Some(tab_id) = self.active_tab_id.get() else {
            return Vec::new();
        };
        let login = {
            let channels = self.channels.borrow();
            let Some(ch) = channels.get(&tab_id) else {
                return Vec::new();
            };
            if ch.status != TwitchStatus::Live {
                return Vec::new();
            }
            ch.login.clone()
        };
        let url = sb_twitch::canonical_url(&TwitchRoute::Channel(login));
        match sanitize_twitch_action_url(&url) {
            Some(valid) => vec![TwitchAction::OpenExternalWeb(valid)],
            None => Vec::new(),
        }
    }

    fn sync_overlay(&self, tab_id: i32) {
        let Some(player) = self.players.borrow().get(&tab_id).cloned() else {
            return;
        };
        let show_stats = self.show_stats.get();
        let low_latency = self.low_latency.get();
        let video_stats = if show_stats {
            Some(player.video_stats())
        } else {
            None
        };
        let settings = self.current_settings();
        let state = {
            let channels = self.channels.borrow();
            if let Some(ch) = channels.get(&tab_id) {
                let live = ch.status == TwitchStatus::Live;
                OverlayState {
                    playing: live && !ch.paused,
                    muted: self.env_muted || ch.muted,
                    volume: settings.volume,
                    qualities: ch
                        .qualities
                        .iter()
                        .map(|q| (q.id.clone(), quality_label(&ch.qualities, q)))
                        .collect(),
                    quality_id: ch.selected_quality_id.clone(),
                    auto_quality: ch.auto_quality,
                    low_latency,
                    show_stats,
                    video_stats,
                    fullscreen: self.fullscreen_active.get(),
                    theater: ch.theater,
                    live,
                    title: ch.title.clone(),
                    channel: ch.display_name.clone(),
                    viewers: if live {
                        format_viewers_sv(ch.viewers)
                    } else {
                        String::new()
                    },
                    markers: Vec::new(),
                }
            } else {
                drop(channels);
                let homes = self.homes.borrow();
                let Some(mini) = homes.get(&tab_id).and_then(|h| h.mini_player.as_ref()) else {
                    return;
                };
                OverlayState {
                    playing: !mini.paused,
                    muted: self.env_muted || mini.muted,
                    volume: settings.volume,
                    live: true,
                    title: mini.title.clone(),
                    channel: mini.display_name.clone(),
                    ..OverlayState::default()
                }
            }
        };
        player.set_overlay_state(state);
    }

    fn handle_channel_loaded(
        self: &Rc<Self>,
        tab_id: i32,
        generation: u64,
        is_refresh: bool,
        is_offline_check: bool,
        result: Result<ChannelInfo, TwitchError>,
        parent_hwnd: Option<isize>,
    ) -> Vec<TwitchAction> {
        let mut actions = Vec::new();
        let mut start_playback_for: Option<String> = None;
        let mut fetch_badges_emotes_for: Option<(String, String)> = None;
        let mut stop_mpv = false;
        let mut drop_chat = false;

        {
            let mut channels = self.channels.borrow_mut();
            let Some(ch) = channels.get_mut(&tab_id) else {
                return actions;
            };
            if ch.generation != generation {
                return actions;
            }
            // A manual load since the offline check was started makes it an ordinary refresh.
            let (is_refresh, is_offline_check) = if is_offline_check && !ch.retry.checking_offline {
                (true, false)
            } else {
                (is_refresh, is_offline_check)
            };
            if is_offline_check {
                ch.fetch_started = None;
            }

            match result {
                Ok(info) => {
                    ch.display_name = info.display_name.clone();
                    ch.followers = info.followers.map(format_short_sv).unwrap_or_default();
                    ch.description = info.description.chars().take(MAX_DESCRIPTION_CHARS).collect();
                    ch.partner = info.partner;
                    self.known_partners
                        .borrow_mut()
                        .insert(info.login.clone(), info.partner);
                    ch.channel_id.clone_from(&info.id);
                    if ch.avatar_url != info.avatar_url {
                        ch.avatar_url = info.avatar_url.clone();
                        ch.avatar_applied = false;
                    }
                    ch.last_meta_refresh = Instant::now();
                    actions.push(TwitchAction::UpdateTabMeta {
                        tab_id,
                        title: Some(format!("{} – Twitch", info.display_name)),
                        loading: None,
                        audible: None,
                        muted: None,
                    });

                    if !is_refresh && !is_offline_check {
                        fetch_badges_emotes_for = Some((info.login.clone(), info.id.clone()));
                    }

                    if let Some(live) = info.live {
                        let game_changed = ch.game != live.game && !live.game.trim().is_empty();
                        ch.title = live.title;
                        ch.game = live.game;
                        ch.game_slug = live.game_slug;
                        ch.tags = live.tags;
                        let was_live = ch.status == TwitchStatus::Live;
                        if !was_live && ch.stream_markers.is_empty() {
                            let label = if ch.game.is_empty() {
                                "Sändning live".to_string()
                            } else {
                                format!("Start: {}", ch.game)
                            };
                            push_stream_marker(ch, "live-start", label);
                        } else if was_live && game_changed {
                            let key = format!("game:{}", ch.game);
                            push_stream_marker(ch, &key, format!("Kategori: {}", ch.game));
                        }
                        apply_viewer_delta(ch, was_live, live.viewers);
                        ch.started_at = live.started_at;
                        ch.rewards.broadcast_id = live.broadcast_id;

                        if is_offline_check {
                            // Retries exhausted, channel still reports live -> surface error + retry button.
                            ch.retry.checking_offline = false;
                            ch.status = TwitchStatus::Error;
                            ch.message =
                                "Sändningen avbröts. Försök igen eller öppna som webbsida."
                                    .to_string();
                            stop_mpv = true;
                            actions.push(TwitchAction::UpdateTabMeta {
                                tab_id,
                                title: None,
                                loading: Some(false),
                                audible: Some(false),
                                muted: None,
                            });
                        } else if ch.status != TwitchStatus::Live && ch.awaiting_play {
                            // Show the channel as live and paused; start nothing.
                            ch.status = TwitchStatus::Live;
                            ch.paused = true;
                            ch.message.clear();
                            actions.push(TwitchAction::UpdateTabMeta {
                                tab_id,
                                title: None,
                                loading: Some(false),
                                audible: Some(false),
                                muted: None,
                            });
                        } else if ch.status != TwitchStatus::Live && ch.fetch_started.is_none() {
                            // Initial load or channel just came online from offline refresh!
                            ch.fetch_started = Some(Instant::now());
                            ch.status = TwitchStatus::Loading;
                            ch.message = "Hämtar videoström…".to_string();
                            start_playback_for = Some(info.login);
                        }
                    } else {
                        // Channel is offline.
                        ch.retry.reset();
                        ch.fetch_started = None;
                        ch.status = TwitchStatus::Offline;
                        ch.message.clear();
                        ch.title.clear();
                        ch.game.clear();
                        ch.game_slug.clear();
                        ch.tags.clear();
                        ch.viewers = 0;
                        ch.prev_viewers_text.clear();
                        ch.viewers_dir = 0;
                        ch.started_at.clear();
                        ch.stream_markers.clear();
                        ch.seen_marker_events.clear();
                        ch.rewards.broadcast_id.clear();
                        ch.qualities.clear();
                        ch.selected_quality_id.clear();
                        ch.paused = false;
                        stop_mpv = true;
                        actions.push(TwitchAction::UpdateTabMeta {
                            tab_id,
                            title: None,
                            loading: Some(false),
                            audible: Some(false),
                            muted: None,
                        });
                    }
                }
                Err(TwitchError::NotFound) => {
                    ch.retry.reset();
                    ch.status = TwitchStatus::Error;
                    ch.message = TwitchError::NotFound.user_message_sv();
                    ch.chat_conn = None;
                    ch.chat_connected = false;
                    ch.chat_status = "Kanalen finns inte".to_string();
                    drop_chat = true;
                    stop_mpv = true;
                    actions.push(TwitchAction::UpdateTabMeta {
                        tab_id,
                        title: None,
                        loading: Some(false),
                        audible: Some(false),
                        muted: None,
                    });
                }
                Err(err) => {
                    if is_refresh {
                        // Silent on background metadata refresh; keep playback uninterrupted.
                        return actions;
                    }
                    ch.retry.checking_offline = false;
                    ch.status = TwitchStatus::Error;
                    ch.message = err.user_message_sv();
                    stop_mpv = true;
                    actions.push(TwitchAction::UpdateTabMeta {
                        tab_id,
                        title: None,
                        loading: Some(false),
                        audible: Some(false),
                        muted: None,
                    });
                }
            }
        }

        let _ = drop_chat;
        if stop_mpv {
            self.destroy_player(tab_id);
        }

        if let Some(client) = self.client.borrow().clone() {
            if let Some(login) = start_playback_for {
                self.spawn_playback_fetch(client.clone(), tab_id, generation, login, false);
            }
            if let Some((login, channel_id)) = fetch_badges_emotes_for {
                self.spawn_badges_and_emotes_fetch(client, tab_id, generation, login, channel_id);
            }
        }

        if self.active_tab_id.get() == Some(tab_id) {
            self.sync_active_channel_ui(tab_id, false, parent_hwnd, &mut actions);
        }
        actions
    }

    fn handle_playback_loaded(
        self: &Rc<Self>,
        tab_id: i32,
        generation: u64,
        is_retry: bool,
        result: Result<Playback, TwitchError>,
        parent_hwnd: Option<isize>,
    ) -> Vec<TwitchAction> {
        let mut actions = Vec::new();
        let is_active = self.active_tab_id.get() == Some(tab_id);

        if let Some(ch) = self.channels.borrow_mut().get_mut(&tab_id)
            && ch.generation == generation
        {
            // A retry that a manual load has since replaced.
            if is_retry && (ch.fetch_started.is_none() || ch.status != TwitchStatus::Live) {
                return actions;
            }
            ch.fetch_started = None;
        }

        match result {
            Ok(Playback { qualities, identity }) => {
                // The core has already forgotten a refused token; the account must too.
                if identity.auth_rejected {
                    crate::app::post_account_event_from_bg(AccountEvent::WebAuthRejected);
                }
                let video_phys_h = self.current_video_physical_height(parent_hwnd);
                let preferred = self.current_settings().preferred_quality;
                let Some(chosen) = pick_quality(&qualities, preferred.as_deref(), video_phys_h).cloned()
                else {
                    return self.handle_playback_loaded(
                        tab_id,
                        generation,
                        false,
                        Err(TwitchError::Offline),
                        parent_hwnd,
                    );
                };

                let (paused, vid_enabled, ch_muted) = {
                    let mut channels = self.channels.borrow_mut();
                    let Some(ch) = channels.get_mut(&tab_id) else {
                        return actions;
                    };
                    if ch.generation != generation {
                        return actions;
                    }
                    ch.qualities = qualities;
                    ch.rewards.identity = Some(identity);
                    ch.selected_quality_id = chosen.id.clone();
                    ch.status = TwitchStatus::Live;
                    ch.message.clear();
                    ch.retry.next_retry_at = None;
                    ch.mpv_loaded_at = Some(Instant::now());
                    ch.mpv_stalled_since = None;
                    ch.vid_enabled = is_active || (ch.hidden_since.is_some() && ch.vid_enabled);
                    (ch.paused, ch.vid_enabled, ch.muted)
                };

                // Lazily create MpvPlayer with ZERO RefCell borrows held!
                let player = match self.ensure_player(tab_id, parent_hwnd) {
                    Ok(p) => p,
                    Err(err) => {
                        if let Some(ch) = self.channels.borrow_mut().get_mut(&tab_id)
                            && ch.generation == generation
                        {
                            ch.status = TwitchStatus::Error;
                            ch.message = err;
                        }
                        actions.push(TwitchAction::UpdateTabMeta {
                            tab_id,
                            title: None,
                            loading: Some(false),
                            audible: Some(false),
                            muted: None,
                        });
                        if is_active {
                            self.sync_active_channel_ui(tab_id, false, parent_hwnd, &mut actions);
                        }
                        return actions;
                    }
                };

                // Re-check generation after MpvPlayer::new (just in case).
                let still_valid = self
                    .channels
                    .borrow()
                    .get(&tab_id)
                    .is_some_and(|c| c.generation == generation);
                if !still_valid {
                    self.destroy_player(tab_id);
                    return actions;
                }

                let settings = self.current_settings();
                let eff_muted = self.env_muted || ch_muted;
                let login = self
                    .channels
                    .borrow()
                    .get(&tab_id)
                    .map(|c| c.login.clone())
                    .unwrap_or_default();
                let play_url = self.ads_playback_url(tab_id, &login, &chosen.id, &chosen.url);
                let _ = player.set_volume(settings.volume);
                let _ = player.set_mute(eff_muted);
                let _ = player.set_video_enabled(vid_enabled);
                let _ = player.load_url(&play_url);
                if paused {
                    let _ = player.set_paused(true);
                }
                self.ads_main_loaded(tab_id);

                if is_active {
                    self.sync_active_channel_ui(tab_id, false, parent_hwnd, &mut actions);
                    self.sync_active_mpv_bounds(parent_hwnd, true);
                    let post = Rc::clone(&self.post_event);
                    Timer::single_shot(Duration::ZERO, move || {
                        post(TwitchEvent::LayoutChanged);
                    });
                } else {
                    player.set_visible(false);
                }

                let audible = !paused && !eff_muted;
                actions.push(TwitchAction::UpdateTabMeta {
                    tab_id,
                    title: None,
                    loading: Some(false),
                    audible: Some(audible),
                    muted: None,
                });
            }
            Err(TwitchError::Offline) => {
                let valid = {
                    let mut channels = self.channels.borrow_mut();
                    if let Some(ch) = channels.get_mut(&tab_id)
                        && ch.generation == generation
                    {
                        ch.retry.reset();
                        ch.status = TwitchStatus::Offline;
                        ch.message.clear();
                        ch.qualities.clear();
                        ch.selected_quality_id.clear();
                        ch.paused = false;
                        true
                    } else {
                        false
                    }
                };
                if valid {
                    self.destroy_player(tab_id);
                    actions.push(TwitchAction::UpdateTabMeta {
                        tab_id,
                        title: None,
                        loading: Some(false),
                        audible: Some(false),
                        muted: None,
                    });
                    if is_active {
                        self.sync_active_channel_ui(tab_id, false, parent_hwnd, &mut actions);
                    }
                }
            }
            Err(err) => {
                let mut check_offline_login: Option<String> = None;
                let mut surface_error = false;
                {
                    let mut channels = self.channels.borrow_mut();
                    let Some(ch) = channels.get_mut(&tab_id) else {
                        return actions;
                    };
                    if ch.generation != generation {
                        return actions;
                    }
                    if is_retry {
                        match ch.retry.schedule_next(Instant::now()) {
                            RetryDecision::RetryAfter(d) => {
                                memory::log_ram_line(&format!(
                                    "[twitch] playback retry failed on {}: {err}; next retry #{} in {}s",
                                    ch.login,
                                    ch.retry.attempt,
                                    d.as_secs()
                                ));
                            }
                            RetryDecision::CheckOffline => {
                                ch.fetch_started = Some(Instant::now());
                                check_offline_login = Some(ch.login.clone());
                            }
                        }
                    } else {
                        ch.status = TwitchStatus::Error;
                        ch.message = err.user_message_sv();
                        surface_error = true;
                    }
                }

                if let Some(login) = check_offline_login
                    && let Some(client) = self.client.borrow().clone()
                {
                    self.spawn_channel_fetch(client, tab_id, generation, login, false, true);
                }

                if surface_error {
                    self.destroy_player(tab_id);
                    actions.push(TwitchAction::UpdateTabMeta {
                        tab_id,
                        title: None,
                        loading: Some(false),
                        audible: Some(false),
                        muted: None,
                    });
                    if is_active {
                        self.sync_active_channel_ui(tab_id, false, parent_hwnd, &mut actions);
                    }
                }
            }
        }

        actions
    }

    fn handle_badges_loaded(
        &self,
        tab_id: i32,
        generation: u64,
        result: Result<BadgeMap, TwitchError>,
    ) {
        let Ok(badges) = result else {
            return;
        };
        let is_active = self.active_tab_id.get() == Some(tab_id);
        {
            let mut channels = self.channels.borrow_mut();
            let Some(ch) = channels.get_mut(&tab_id) else {
                return;
            };
            if ch.generation != generation {
                return;
            }
            ch.badges = badges;
        }
        if is_active {
            self.rebuild_active_chat_rows_in_place(tab_id, None);
        }
    }

    fn handle_emotes_loaded(&self, tab_id: i32, generation: u64, emotes: EmoteMap) {
        let is_active = self.active_tab_id.get() == Some(tab_id);
        {
            let mut channels = self.channels.borrow_mut();
            let Some(ch) = channels.get_mut(&tab_id) else {
                return;
            };
            if ch.generation != generation {
                return;
            }
            ch.emotes = emotes;
            for line in &mut ch.stored_chat {
                if !line.third_party_applied {
                    apply_third_party(&mut line.msg, &ch.emotes);
                    line.third_party_applied = true;
                }
            }
        }
        if is_active {
            self.rebuild_active_chat_rows_in_place(tab_id, None);
        }
    }

    fn handle_home_loaded(
        &self,
        tab_id: i32,
        generation: u64,
        data: HomeData,
    ) -> Vec<TwitchAction> {
        let title = {
            let mut homes = self.homes.borrow_mut();
            let Some(home) = homes.get_mut(&tab_id) else {
                return Vec::new();
            };
            if home.generation != generation {
                return Vec::new();
            }
            home.loading = false;
            home.loaded_at = Some(Instant::now());

            // What fails keeps what was shown before, under a message.
            let mut error = None;
            match data.categories {
                Some(Ok(categories)) => home.categories = categories,
                // On the home view the categories row is only extra.
                Some(Err(err)) if home.route != TwitchRoute::Home => error = Some(err),
                _ => {}
            }
            match data.streams {
                Some(Ok(cards)) => home.cards = cards,
                Some(Err(err)) => error = Some(err),
                None => {}
            }
            match data.category {
                Some(Ok(category)) => home.category = Some(category),
                Some(Err(err)) => error = Some(err),
                None => {}
            }
            if let Some(videos) = data.videos {
                home.search_videos = videos;
            }
            home.rebuild_displayed();
            home.message = match error {
                Some(TwitchError::NotFound) => "Kategorin finns inte.".to_string(),
                Some(err) => err.user_message_sv(),
                None => String::new(),
            };
            home.category.as_ref().map(|_| home.title())
        };

        if self.active_tab_id.get() == Some(tab_id) {
            self.sync_active_home_ui(tab_id, false);
        }
        let logins: Vec<String> = self
            .homes
            .borrow()
            .get(&tab_id)
            .map(|h| h.cards.iter().take(8).map(|c| c.login.clone()).collect())
            .unwrap_or_default();
        self.enqueue_partner_checks(logins);

        vec![TwitchAction::UpdateTabMeta {
            tab_id,
            title,
            loading: Some(false),
            audible: None,
            muted: None,
        }]
    }

    /// Fetches the tab's page again, keeping what it shows meanwhile.
    fn refetch_home(self: &Rc<Self>, tab_id: i32) -> Vec<TwitchAction> {
        let generation = self.alloc_generation();
        let (route, limit) = {
            let mut homes = self.homes.borrow_mut();
            let Some(home) = homes.get_mut(&tab_id) else {
                return Vec::new();
            };
            home.generation = generation;
            home.loading = true;
            home.message.clear();
            (home.route.clone(), home.limit)
        };
        let client = self.ensure_resources();
        self.spawn_home_fetch(client, tab_id, generation, route, limit);
        vec![TwitchAction::UpdateTabMeta {
            tab_id,
            title: None,
            loading: Some(true),
            audible: None,
            muted: None,
        }]
    }

    /// "Visa mer": more live channels on the home view, a longer list elsewhere.
    fn load_more(self: &Rc<Self>) -> Vec<TwitchAction> {
        let Some(tab_id) = self.active_tab_id.get() else {
            return Vec::new();
        };
        let fetch = {
            let mut homes = self.homes.borrow_mut();
            let Some(home) = homes.get_mut(&tab_id) else {
                return Vec::new();
            };
            if home.loading {
                return Vec::new();
            }
            if home.route == TwitchRoute::Home {
                // Everything there is was fetched with the page; show more of it.
                home.home_limit = (home.home_limit + HOME_STREAM_STEP).min(MAX_TOP_STREAMS);
                false
            } else if home.can_fetch_more() {
                home.limit = (home.limit * 2).min(home.max_streams());
                true
            } else {
                false
            }
        };
        let actions = if fetch {
            self.refetch_home(tab_id)
        } else {
            Vec::new()
        };
        self.sync_active_home_ui(tab_id, false);
        actions
    }

    fn handle_sidebar_loaded(&self, epoch: u64, result: Result<Vec<StreamCard>, TwitchError>) {
        {
            let mut sidebar = self.sidebar.borrow_mut();
            if sidebar.epoch != epoch {
                return;
            }
            sidebar.in_flight = false;
            // A failed fetch keeps the old list and waits for the next round like any other.
            sidebar.fetched_at = Some(Instant::now());
            match result {
                Ok(cards) => sidebar.cards = cards,
                Err(_) => return,
            }
        }
        if self.active_tab_id.get().is_some() {
            self.sync_sidebar();
        }
    }

    /// At most once a minute, and only while a Twitch tab is visible (callers check that).
    fn refresh_sidebar_if_due(&self, now: Instant) {
        let Some(client) = self.client.borrow().clone() else {
            return;
        };
        let epoch = {
            let mut sidebar = self.sidebar.borrow_mut();
            let fresh = sidebar
                .fetched_at
                .is_some_and(|t| now.duration_since(t) < SIDEBAR_REFRESH);
            if fresh || sidebar.in_flight {
                return;
            }
            sidebar.in_flight = true;
            sidebar.epoch
        };
        let bg = self.bg_sender();
        Self::spawn_worker("sb-twitch-side", move || {
            let result = client.top_streams(SIDEBAR_CHANNELS);
            bg(TwitchEvent::SidebarLoaded { epoch, result });
        });
    }

    /// Fills the sidebar of the visible Twitch page.
    fn sync_sidebar(&self) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let shell = ui.global::<TwitchShell>();
        if !self.sidebar_model_attached.replace(true) {
            shell.set_recommended(ModelRc::from(Rc::clone(&self.sidebar_model)));
        }
        if !self.also_watched_model_attached.replace(true) {
            shell.set_also_watched(ModelRc::from(Rc::clone(&self.also_watched_model)));
        }
        let cards = self.sidebar.borrow().cards.clone();
        let active_channel = self.active_tab_id.get().and_then(|id| {
            self.channels.borrow().get(&id).map(|ch| {
                let hype = ch.chat_cards.hype_train.is_some();
                (ch.login.clone(), ch.display_name.clone(), ch.game.clone(), hype)
            })
        });
        let rows = cards
            .iter()
            .map(|c| {
                let hype = active_channel
                    .as_ref()
                    .is_some_and(|(login, _, _, h)| *h && login == &c.login);
                self.build_sidebar_channel(c, hype)
            })
            .collect();
        replace_rows(&self.sidebar_model, rows);

        if let Some((cur_login, cur_name, cur_game, _)) = active_channel {
            let mut same_game: Vec<StreamCard> = Vec::new();
            let mut others: Vec<StreamCard> = Vec::new();
            for c in &cards {
                if c.login == cur_login {
                    continue;
                }
                if !cur_game.is_empty() && c.game.eq_ignore_ascii_case(&cur_game) {
                    same_game.push(c.clone());
                } else {
                    others.push(c.clone());
                }
            }
            same_game.extend(others);
            same_game.truncate(8);
            let label = if cur_name.is_empty() {
                cur_login
            } else {
                cur_name
            };
            shell.set_also_watched_channel(SharedString::from(label.as_str()));
            let also_rows = same_game
                .iter()
                .map(|c| self.build_sidebar_channel(c, false))
                .collect();
            replace_rows(&self.also_watched_model, also_rows);
        } else {
            shell.set_also_watched_channel(SharedString::default());
            replace_rows(&self.also_watched_model, Vec::new());
        }

        self.refresh_sidebar_if_due(Instant::now());
    }

    fn build_sidebar_channel(&self, card: &StreamCard, has_hype_train: bool) -> SidebarChannel {
        let (avatar, has_avatar) = self.image_or_blank_mode(
            card.avatar_url.as_deref(),
            self.avatar_size(SIDEBAR_AVATAR),
            ResizeMode::Circle,
        );
        SidebarChannel {
            login: SharedString::from(card.login.as_str()),
            name: SharedString::from(card.display_name.as_str()),
            title: SharedString::from(card.title.as_str()),
            game: SharedString::from(localize_category_sv(card.game.as_str())),
            viewers: SharedString::from(if card.live {
                format_short_sv(card.viewers)
            } else {
                String::new()
            }),
            live: card.live,
            avatar,
            has_avatar,
            has_hype_train,
            shared_count: 0,
        }
    }

    fn enqueue_partner_checks(&self, logins: Vec<String>) {
        if self.partners_in_flight.get() {
            return;
        }
        let Some(client) = self.client.borrow().clone() else {
            return;
        };
        let to_check: Vec<String> = {
            let known = self.known_partners.borrow();
            let mut out = Vec::new();
            for login in logins {
                let norm = login.trim().to_ascii_lowercase();
                if norm.is_empty() || known.contains_key(&norm) || out.contains(&norm) {
                    continue;
                }
                out.push(norm);
                if out.len() >= 8 {
                    break;
                }
            }
            out
        };
        if to_check.is_empty() {
            return;
        }
        self.partners_in_flight.set(true);
        let bg = self.bg_sender();
        Self::spawn_worker("sb-twitch-partners", move || {
            for login in to_check {
                if let Ok(partner) = client.is_partner(&login) {
                    bg(TwitchEvent::PartnerLoaded { login, partner });
                }
            }
            bg(TwitchEvent::PartnerLoaded {
                login: String::new(),
                partner: false,
            });
        });
    }

    fn handle_partner_loaded(&self, login: String, partner: bool) {
        if login.is_empty() {
            self.partners_in_flight.set(false);
            return;
        }
        self.known_partners
            .borrow_mut()
            .insert(login.clone(), partner);
        if !partner {
            return;
        }
        let Some(tab_id) = self.active_tab_id.get() else {
            return;
        };
        if !self.homes.borrow().contains_key(&tab_id) {
            return;
        }
        let matches: Vec<usize> = self
            .homes
            .borrow()
            .get(&tab_id)
            .map(|h| {
                h.streams()
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| c.login == login)
                    .map(|(i, _)| i)
                    .collect()
            })
            .unwrap_or_default();
        for i in matches {
            let wanted = self
                .homes
                .borrow()
                .get(&tab_id)
                .is_some_and(|h| h.wanted_streams.contains(&i));
            self.update_home_row(tab_id, 0, i, wanted);
        }
        let in_header = self.homes.borrow().get(&tab_id).is_some_and(|h| {
            h.route == TwitchRoute::Home && h.cards.iter().take(5).any(|c| c.login == login)
        });
        if in_header {
            self.sync_home_header(tab_id);
        }
    }

    fn handle_toggle_category_follow(&self) {
        let Some(tab_id) = self.active_tab_id.get() else {
            return;
        };
        let slug = self
            .homes
            .borrow()
            .get(&tab_id)
            .and_then(|h| match &h.route {
                TwitchRoute::Category(s) => Some(s.to_ascii_lowercase()),
                _ => h.category.as_ref().map(|c| c.slug.to_ascii_lowercase()),
            });
        let Some(slug) = slug else {
            return;
        };
        let mut followed = false;
        if let Some(s) = self.settings.borrow_mut().as_mut() {
            if let Some(pos) = s.followed_categories.iter().position(|x| x == &slug) {
                s.followed_categories.remove(pos);
                followed = false;
            } else {
                s.followed_categories.push(slug);
                followed = true;
            }
            s.sanitize();
        }
        self.settings_dirty.set(true);
        self.flush_settings_now();
        if let Some(ui) = self.ui.upgrade() {
            ui.global::<TwitchHome>().set_category_followed(followed);
        }
    }

    fn handle_search_edited(&self, raw: String) {
        let next_gen = self.search_suggest_gen.get().wrapping_add(1);
        self.search_suggest_gen.set(next_gen);
        let q = raw.trim().to_string();
        if q.chars().count() < 2 {
            if let Some(ui) = self.ui.upgrade() {
                ui.global::<TwitchShell>()
                    .set_search_suggestions(ModelRc::default());
            }
            return;
        }
        let Some(client) = self.client.borrow().clone() else {
            return;
        };
        let bg = self.bg_sender();
        Self::spawn_worker("sb-twitch-suggest", move || {
            let items = client.search_suggestions(&q).unwrap_or_default();
            bg(TwitchEvent::SearchSuggestionsLoaded {
                generation: next_gen,
                items,
            });
        });
    }

    fn handle_toggle_notifications(&self) {
        let Some(tab_id) = self.active_tab_id.get() else {
            return;
        };
        let login = match self.channels.borrow().get(&tab_id) {
            Some(ch) => ch.login.clone(),
            None => return,
        };
        let mut enabled = true;
        if let Some(s) = self.settings.borrow_mut().as_mut() {
            if let Some(pos) = s.muted_notifications.iter().position(|l| l == &login) {
                s.muted_notifications.remove(pos);
                enabled = true;
            } else {
                s.muted_notifications.push(login);
                enabled = false;
            }
            s.sanitize();
        }
        self.settings_dirty.set(true);
        self.flush_settings_now();
        if let Some(ui) = self.ui.upgrade() {
            ui.global::<TwitchChannel>()
                .set_notifications_enabled(enabled);
        }
    }

    fn handle_sidebar_row_hovered(
        &self,
        section: i32,
        index: i32,
        sidebar_right: f32,
        row_y: f32,
        row_height: f32,
        collapsed: bool,
    ) {
        let Ok(idx) = usize::try_from(index) else {
            self.hover.hide();
            return;
        };
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let shell = ui.global::<TwitchShell>();
        let row = if section == 0 {
            shell.get_followed().row_data(idx)
        } else if section == 2 {
            shell.get_also_watched().row_data(idx)
        } else {
            shell.get_recommended().row_data(idx)
        };
        let Some(row) = row else {
            self.hover.hide();
            return;
        };
        let name = if row.name.is_empty() {
            row.login.to_string()
        } else {
            row.name.to_string()
        };
        let data = HoverCardData {
            name,
            game: row.game.to_string(),
            title: row.title.to_string(),
            viewers: row.viewers.to_string(),
            live: row.live,
            collapsed,
        };
        self.hover.hover(
            (section, index),
            HoverAnchor {
                sidebar_right,
                row_y,
                row_height,
            },
            data,
        );
    }

    /// A card is on screen (or next to it): its images are loaded, and those of the cards that
    /// have been away the longest are let go.
    fn image_wanted(&self, kind: i32, index: i32, columns: i32) {
        let Some(tab_id) = self.active_tab_id.get() else {
            return;
        };
        let Ok(index) = usize::try_from(index) else {
            return;
        };
        let columns = columns.clamp(1, 8) as usize;
        let mut dropped = Vec::new();
        {
            let mut homes = self.homes.borrow_mut();
            let Some(home) = homes.get_mut(&tab_id) else {
                return;
            };
            let (len, cap) = if kind == 0 {
                (home.streams().len(), STREAM_IMAGE_CAP)
            } else {
                (home.categories.len(), CATEGORY_IMAGE_CAP)
            };
            let wanted = if kind == 0 {
                &mut home.wanted_streams
            } else {
                &mut home.wanted_categories
            };
            // The card below is "near"; the reported one is marked last.
            for i in [index + columns, index] {
                if i < len {
                    dropped.extend(mark_wanted(wanted, i, cap));
                }
            }
        }
        for i in dropped {
            self.update_home_row(tab_id, kind, i, false);
        }
        for i in [index, index + columns] {
            self.update_home_row(tab_id, kind, i, true);
        }
    }

    /// Rebuilds one stream or category row with or without its images.
    fn update_home_row(&self, tab_id: i32, kind: i32, index: usize, with_images: bool) {
        if kind == 0 {
            if index >= self.home_model.row_count() {
                return;
            }
            let Some(card) = self
                .homes
                .borrow()
                .get(&tab_id)
                .and_then(|h| h.streams().get(index).cloned())
            else {
                return;
            };
            if !with_images && let Some(url) = card.thumbnail_url.as_deref() {
                self.slint_images.borrow_mut().retain(|(u, _, _, _), _| u != url);
            }
            self.home_model
                .set_row_data(index, self.build_stream_card_info(&card, with_images));
        } else {
            if index >= self.category_model.row_count() {
                return;
            }
            let Some(category) = self
                .homes
                .borrow()
                .get(&tab_id)
                .and_then(|h| h.visible_categories().get(index).cloned())
            else {
                return;
            };
            if !with_images && let Some(url) = category.box_art_url.as_deref() {
                self.slint_images.borrow_mut().retain(|(u, _, _, _), _| u != url);
            }
            self.category_model
                .set_row_data(index, self.build_category_info(&category, with_images));
        }
    }

    fn handle_chat_event(&self, tab_id: i32, generation: u64, event: ChatEvent) {
        let is_active = self.active_tab_id.get() == Some(tab_id);
        let mut channels = self.channels.borrow_mut();
        let Some(ch) = channels.get_mut(&tab_id) else {
            return;
        };
        if ch.generation != generation {
            return;
        }

        if is_active {
            // Queue for batched ~8 Hz UI flush (held briefly while emotes load).
            ch.pending_chat.push_back(PendingChatEvent {
                event,
                arrived: Instant::now(),
                third_party_applied: false,
            });
        } else {
            // Background tab: maintain parsed buffer capped at 150, build ZERO Slint rows/images.
            Self::apply_chat_event_to_storage(ch, event, CHAT_CAP_NORMAL);
        }
    }

    fn apply_chat_event_to_storage(
        ch: &mut ChannelTabState,
        event: ChatEvent,
        cap: usize,
    ) -> Option<ChatBatchOp> {
        match event {
            ChatEvent::Connected => {
                ch.chat_connected = true;
                ch.chat_status = "Ansluten".to_string();
                Some(ChatBatchOp::StatusOnly)
            }
            ChatEvent::Disconnected { retry_in_secs } => {
                ch.chat_connected = false;
                ch.chat_status = format!("Återansluter om {retry_in_secs} s…");
                ch.room_state = RoomState::default();
                Some(ChatBatchOp::StatusAndModes)
            }
            ChatEvent::RoomState(update) => {
                ch.room_state.apply(&update);
                Some(ChatBatchOp::ModesOnly)
            }
            ChatEvent::Notice { msg_id, text } => {
                let sv = notice_text_sv(msg_id.as_deref(), &text);
                if sv.is_empty() {
                    return None;
                }
                ch.stored_chat.push_back(StoredChatLine {
                    msg: ChatMessage {
                        id: String::new(),
                        login: String::new(),
                        display_name: String::new(),
                        color: None,
                        badges: Vec::new(),
                        fragments: Vec::new(),
                        is_action: false,
                        reply_to: None,
                        reply_parent_id: None,
                        reply_body: None,
                        is_highlight: false,
                        bits: 0,
                        system_text: Some(sv),
                        system_kind: SystemKind::None,
                        gift_count: 0,
                        announcement: None,
                    },
                    timestamp: local_hhmm(),
                    is_notice: true,
                    deleted: false,
                    third_party_applied: true,
                    image_urls: Vec::new(),
                });
                let mut trimmed = 0usize;
                while ch.stored_chat.len() > cap {
                    ch.stored_chat.pop_front();
                    trimmed += 1;
                }
                Some(ChatBatchOp::Appended { trimmed })
            }
            ChatEvent::ClearAll => {
                for line in &mut ch.stored_chat {
                    line.deleted = true;
                }
                Some(ChatBatchOp::Deleted)
            }
            ChatEvent::ClearUser { login } => {
                for line in &mut ch.stored_chat {
                    if line.msg.login.eq_ignore_ascii_case(&login) {
                        line.deleted = true;
                    }
                }
                Some(ChatBatchOp::Deleted)
            }
            ChatEvent::DeleteMessage { id } => {
                for line in &mut ch.stored_chat {
                    if !line.msg.id.is_empty() && line.msg.id == id {
                        line.deleted = true;
                    }
                }
                Some(ChatBatchOp::Deleted)
            }
            ChatEvent::Message(mut msg) => {
                let applied = !ch.emotes.is_empty();
                if applied {
                    apply_third_party(&mut msg, &ch.emotes);
                }
                if !msg.login.is_empty() {
                    let login_lc = msg.login.to_ascii_lowercase();
                    let role = chatter_role_rank(&msg.badges);
                    let display = format_localized_display_name(&msg.display_name, &msg.login);
                    if ch.chatters.contains_key(&login_lc) || ch.chatters.len() < 400 {
                        let entry = ch.chatters.entry(login_lc.clone()).or_insert((display.clone(), role));
                        if role < entry.1 {
                            entry.1 = role;
                        }
                        if !display.is_empty() {
                            entry.0 = display.clone();
                        }
                    }
                    if msg.gift_count > 0 {
                        let e = ch.gift_leaders.entry(login_lc.clone()).or_insert((display.clone(), 0));
                        e.0 = display.clone();
                        e.1 = e.1.saturating_add(u64::from(msg.gift_count));
                        ch.leaders_dirty = true;
                    }
                    if msg.bits > 0 {
                        let e = ch.bits_leaders.entry(login_lc).or_insert((display.clone(), 0));
                        e.0 = display;
                        e.1 = e.1.saturating_add(u64::from(msg.bits));
                        ch.leaders_dirty = true;
                    }
                }
                ch.stored_chat.push_back(StoredChatLine {
                    msg,
                    timestamp: local_hhmm(),
                    is_notice: false,
                    deleted: false,
                    third_party_applied: applied,
                    image_urls: Vec::new(),
                });
                let mut trimmed = 0usize;
                while ch.stored_chat.len() > cap {
                    ch.stored_chat.pop_front();
                    trimmed += 1;
                }
                Some(ChatBatchOp::Appended { trimmed })
            }
        }
    }

    // -----------------------------------------------------------------------
    // Batched ~8 Hz UI flush (chat messages + newly loaded images)
    // -----------------------------------------------------------------------

    fn on_flush_tick(self: &Rc<Self>) {
        self.ads_step();
        let Some(active_id) = self.active_tab_id.get() else {
            self.pending_image_urls.borrow_mut().clear();
            return;
        };

        // 1. Flush batched chat events for active channel tab
        if self.channels.borrow().contains_key(&active_id) {
            self.flush_active_channel_chat(active_id);
        }

        // 2. Flush newly loaded images (emotes, badges, avatar, home thumbnails)
        let ready_urls: HashSet<String> = self.pending_image_urls.borrow_mut().drain().collect();
        if !ready_urls.is_empty() {
            let sidebar_ready = self.sidebar.borrow().cards.iter().any(|c| {
                c.avatar_url
                    .as_ref()
                    .is_some_and(|url| ready_urls.contains(url))
            });
            if sidebar_ready {
                self.sync_sidebar();
            }
            if self.channels.borrow().contains_key(&active_id) {
                self.apply_ready_images_to_channel(active_id, &ready_urls);
                if let Some(preview_url) = self.active_emote_preview_url.borrow().clone()
                    && ready_urls.contains(&preview_url)
                {
                    self.try_load_emote_preview(&preview_url);
                }
            } else if self.homes.borrow().contains_key(&active_id) {
                self.apply_ready_images_to_home(active_id, &ready_urls);
            }
            if let Some(sink) = self.account_image_sink.borrow().as_ref() {
                sink();
            }
        }
        self.schedule_chat_animation();
    }

    fn schedule_chat_animation(self: &Rc<Self>) {
        if self.animations.borrow().is_empty() {
            self.animation_timer.stop();
            return;
        }
        let visible = self.ui.upgrade().is_some_and(|ui| {
            let channel = ui.global::<TwitchChannel>();
            self.active_tab_id
                .get()
                .is_some_and(|id| self.is_channel_tab(id))
                && channel.get_chat_visible()
                && !channel.get_fullscreen()
                && ui.window().is_visible()
                && !ui.window().is_minimized()
        });
        if !visible {
            self.animation_timer.stop();
            return;
        }
        let now = Instant::now();
        if let Some(deadline) = self.animations.borrow_mut().advance(now) {
            let controller = Rc::downgrade(self);
            self.animation_timer.start(
                TimerMode::SingleShot,
                deadline.saturating_duration_since(Instant::now()),
                move || {
                    if let Some(controller) = controller.upgrade() {
                        controller.schedule_chat_animation();
                    }
                },
            );
        } else {
            self.animation_timer.stop();
        }
    }

    fn flush_active_channel_chat(&self, tab_id: i32) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let tc = ui.global::<TwitchChannel>();
        let at_bottom = tc.get_chat_at_bottom();
        let cap = if at_bottom {
            CHAT_CAP_NORMAL
        } else {
            CHAT_CAP_SCROLLED_UP
        };

        let mut appended_lines: Vec<ChatRow> = Vec::new();
        let mut status_text: Option<String> = None;
        let mut modes_text: Option<String> = None;
        let mut need_full_refresh = false;
        let mut trim_front = 0usize;

        {
            let mut channels = self.channels.borrow_mut();
            let Some(ch) = channels.get_mut(&tab_id) else {
                return;
            };
            if ch.pending_chat.is_empty() {
                // If user scrolled back to bottom after accumulating >150 rows, trim smoothly.
                if at_bottom && ch.stored_chat.len() > CHAT_CAP_NORMAL {
                    while ch.stored_chat.len() > CHAT_CAP_NORMAL {
                        ch.stored_chat.pop_front();
                        trim_front += 1;
                    }
                } else if ch
                    .followers_only_expires_at
                    .is_some_and(|exp| now_unix_secs() >= exp)
                {
                    modes_text = Some(formatted_modes_now(ch));
                } else {
                    return;
                }
            } else {
                // Pass 1: apply third-party emote replacements and request emote images for all queued messages.
                for entry in ch.pending_chat.iter_mut() {
                    if let ChatEvent::Message(msg) = &mut entry.event {
                        if !entry.third_party_applied && !ch.emotes.is_empty() {
                            apply_third_party(msg, &ch.emotes);
                            entry.third_party_applied = true;
                        }
                        for frag in &msg.fragments {
                            match frag {
                                Fragment::Emote { id, .. } => {
                                    let _ = self.emote_image_ready(&twitch_emote_url(id));
                                }
                                Fragment::ImageEmote { url, .. } => {
                                    let _ = self.emote_image_ready(url);
                                }
                                Fragment::Text(_) => {}
                            }
                        }
                    }
                }

                // Pass 2: release FIFO prefix up to the first message still waiting on an emote.
                let now = Instant::now();
                let release = pending_release_count(
                    &ch.pending_chat,
                    now,
                    CHAT_EMOTE_WAIT_MAX,
                    CHAT_EMOTE_QUEUE_MAX,
                    |ev| self.chat_event_emotes_ready(ev),
                );
                if release == 0 {
                    return;
                }

                let events: Vec<ChatEvent> = ch
                    .pending_chat
                    .drain(..release)
                    .map(|e| e.event)
                    .collect();
                let mut appended_count = 0usize;
                for ev in events {
                    match Self::apply_chat_event_to_storage(ch, ev, cap) {
                        Some(ChatBatchOp::StatusOnly) => {
                            status_text = Some(ch.chat_status.clone());
                        }
                        Some(ChatBatchOp::ModesOnly) => {
                            modes_text = Some(formatted_modes_now(ch));
                        }
                        Some(ChatBatchOp::StatusAndModes) => {
                            status_text = Some(ch.chat_status.clone());
                            modes_text = Some(formatted_modes_now(ch));
                        }
                        Some(ChatBatchOp::Deleted) => {
                            need_full_refresh = true;
                        }
                        Some(ChatBatchOp::Appended { trimmed }) => {
                            appended_count += 1;
                            trim_front += trimmed;
                        }
                        None => {}
                    }
                }

                if !need_full_refresh && appended_count > 0 {
                    let settings = self.current_settings();
                    let start = ch.stored_chat.len().saturating_sub(appended_count);
                    let badges = ch.badges.clone();
                    for idx in start..ch.stored_chat.len() {
                        if matches_chat_filter(&ch.stored_chat[idx], &settings.chat_filter_words) {
                            continue;
                        }
                        let (line, urls) = self.build_chat_line(&ch.stored_chat[idx], &badges);
                        ch.stored_chat[idx].image_urls = urls;
                        appended_lines.push(line);
                    }
                }
            }
        }

        if let Some(st) = status_text {
            tc.set_chat_status(SharedString::from(st.as_str()));
        }
        if let Some(modes) = modes_text {
            tc.set_chat_modes(SharedString::from(modes.as_str()));
        }

        if need_full_refresh {
            self.reconcile_active_chat_model(tab_id);
            self.bump_chat_revision(&ui);
            return;
        }

        for line in appended_lines {
            self.chat_model.push(line);
        }
        while self.chat_model.row_count() > cap {
            self.chat_model.remove(0);
        }
        let _ = trim_front;
        let sync_leaders = {
            let mut channels = self.channels.borrow_mut();
            channels.get_mut(&tab_id).is_some_and(|ch| {
                if ch.leaders_dirty {
                    ch.leaders_dirty = false;
                    true
                } else {
                    false
                }
            })
        };
        if sync_leaders {
            self.sync_chat_leaders_ui(tab_id, &tc);
        }
        let viewer_open = self
            .channels
            .borrow()
            .get(&tab_id)
            .is_some_and(|ch| ch.viewer_list_open);
        if viewer_open {
            self.sync_viewer_list_ui(tab_id, &tc);
        }
        if self.chat_model.row_count() > 0 {
            self.bump_chat_revision(&ui);
        }
    }

    fn apply_ready_images_to_channel(&self, tab_id: i32, ready_urls: &HashSet<String>) {
        // 1. Avatar
        let avatar_url = self
            .channels
            .borrow()
            .get(&tab_id)
            .and_then(|c| c.avatar_url.clone());
        if let Some(url) = avatar_url
            && ready_urls.contains(&url)
            && let Some((img, _, _)) = self.channel_avatar(&url)
            && let Some(ui) = self.ui.upgrade()
        {
            let tc = ui.global::<TwitchChannel>();
            tc.set_avatar(img);
            tc.set_has_avatar(true);
        }

        // 2. Patch only chat rows whose badges/emotes match `ready_urls`.
        self.rebuild_active_chat_rows_in_place(tab_id, Some(ready_urls));

        // 3. Refresh offline banner / active VOD or clip thumbnails if any arrived.
        let content_hit = self.channels.borrow().get(&tab_id).is_some_and(|ch| {
            let offline_hit = ch.status == TwitchStatus::Offline
                && ch
                    .content
                    .offline_image_url
                    .as_ref()
                    .is_some_and(|u| ready_urls.contains(u));
            let videos_hit = ch.active_section == 2
                && ch.content.videos.iter().any(|v| {
                    v.thumbnail_url
                        .as_ref()
                        .is_some_and(|u| ready_urls.contains(u))
                });
            let clips_hit = ch.active_section == 3
                && ch.content.clips.iter().any(|c| {
                    c.thumbnail_url
                        .as_ref()
                        .is_some_and(|u| ready_urls.contains(u))
                });
            offline_hit || videos_hit || clips_hit
        });
        if content_hit && let Some(ui) = self.ui.upgrade() {
            let tc = ui.global::<TwitchChannel>();
            self.sync_channel_content_ui(tab_id, &tc);
        }

        // 4. Refresh user card avatar if it arrived.
        let uc_hit = self.channels.borrow().get(&tab_id).is_some_and(|ch| {
            ch.user_card_profile
                .as_ref()
                .and_then(|p| p.avatar_url.as_ref())
                .is_some_and(|u| ready_urls.contains(u))
        });
        if uc_hit && let Some(ui) = self.ui.upgrade() {
            let tc = ui.global::<TwitchChannel>();
            self.sync_user_card_ui(tab_id, &tc);
        }
    }

    fn flush_avatar_if_ready(&self) -> Vec<TwitchAction> {
        let mut actions = Vec::new();
        let candidates: Vec<(i32, String)> = self
            .channels
            .borrow()
            .iter()
            .filter(|(_, ch)| !ch.avatar_applied && ch.avatar_url.is_some())
            .filter_map(|(&id, ch)| ch.avatar_url.clone().map(|u| (id, u)))
            .collect();

        for (tab_id, url) in candidates {
            if let Some((tab_img, _, _)) = self.tab_avatar(&url) {
                if let Some(ch) = self.channels.borrow_mut().get_mut(&tab_id) {
                    ch.avatar_applied = true;
                }
                actions.push(TwitchAction::SetTabAvatar {
                    tab_id,
                    image: tab_img,
                });
            }
            if self.active_tab_id.get() == Some(tab_id)
                && let Some((img, _, _)) = self.channel_avatar(&url)
                && let Some(ui) = self.ui.upgrade()
            {
                let tc = ui.global::<TwitchChannel>();
                tc.set_avatar(img);
                tc.set_has_avatar(true);
            }
        }
        actions
    }

    fn apply_ready_images_to_home(&self, tab_id: i32, ready_urls: &HashSet<String>) {
        let ready = |url: &Option<String>| url.as_ref().is_some_and(|u| ready_urls.contains(u));
        let (streams, categories, header) = {
            let homes = self.homes.borrow();
            let Some(home) = homes.get(&tab_id) else {
                return;
            };
            let streams: Vec<usize> = home
                .wanted_streams
                .iter()
                .copied()
                .filter(|&i| {
                    home.streams()
                        .get(i)
                        .is_some_and(|c| ready(&c.thumbnail_url) || ready(&c.avatar_url))
                })
                .collect();
            let categories: Vec<usize> = home
                .wanted_categories
                .iter()
                .copied()
                .filter(|&i| {
                    home.visible_categories()
                        .get(i)
                        .is_some_and(|c| ready(&c.box_art_url))
                })
                .collect();
            let videos_ready = matches!(home.route, TwitchRoute::Search(_))
                && home.search_videos.iter().any(|v| ready(&v.thumbnail_url));
            let header = videos_ready
                || (home.route == TwitchRoute::Home
                    && home.cards.iter().take(5).any(|c| {
                        ready(&c.thumbnail_url)
                            || ready(&c.avatar_url)
                            || c.thumbnail_url.as_deref().is_some_and(|u| {
                                let hi = featured_thumb_url(u, 854);
                                ready_urls.contains(hi.as_ref())
                            })
                    }))
                || home
                    .category
                    .as_ref()
                    .is_some_and(|c| ready(&c.box_art_url));
            (streams, categories, header)
        };

        for i in streams {
            self.update_home_row(tab_id, 0, i, true);
        }
        for i in categories {
            self.update_home_row(tab_id, 1, i, true);
        }
        if header {
            self.sync_home_header(tab_id);
        }
    }

    // -----------------------------------------------------------------------
    // UI synchronization & Slint model helpers
    // -----------------------------------------------------------------------

    fn sync_active_channel_ui(
        &self,
        tab_id: i32,
        rebuild_chat: bool,
        parent_hwnd: Option<isize>,
        actions: &mut Vec<TwitchAction>,
    ) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let tc = ui.global::<TwitchChannel>();
        self.sync_channel_details(tab_id, &tc);
        self.sync_chat_cards_ui(tab_id);
        self.sync_sidebar();
        if !self.chat_model_attached.replace(true) {
            let animations = Rc::clone(&self.animations);
            let rows = Rc::clone(&self.chat_model).map(move |row| row.present(&animations));
            tc.set_chat(ModelRc::new(rows));
        }

        let settings = self.current_settings();
        let (snapshot, viewer_meta) = {
            let mut channels = self.channels.borrow_mut();
            let Some(ch) = channels.get_mut(&tab_id) else {
                return;
            };
            let quals: Vec<QualityOption> = ch
                .qualities
                .iter()
                .map(|q| QualityOption {
                    id: SharedString::from(q.id.as_str()),
                    name: SharedString::from(quality_label(&ch.qualities, q).as_str()),
                })
                .collect();
            (
                (
                    ch.status,
                    ch.message.clone(),
                    ch.display_name.clone(),
                    ch.title.clone(),
                    ch.game.clone(),
                    if ch.status == TwitchStatus::Live {
                        format_viewers_sv(ch.viewers)
                    } else {
                        String::new()
                    },
                    if ch.status == TwitchStatus::Live {
                        format_uptime(&ch.started_at)
                    } else {
                        String::new()
                    },
                    ch.avatar_url.clone(),
                    quals,
                    ch.selected_quality_id.clone(),
                    ch.paused,
                    ch.muted,
                    ch.chat_status.clone(),
                    formatted_modes_now(ch),
                    ch.awaiting_play,
                ),
                (
                    ch.login.clone(),
                    ch.prev_viewers_text.clone(),
                    ch.viewers_dir,
                    ch.viewers_seq,
                ),
            )
        };

        let (
            status,
            message,
            name,
            title,
            game,
            viewers,
            uptime,
            avatar_url,
            quals,
            quality_id,
            paused,
            ch_muted,
            chat_status,
            chat_modes,
            awaiting_play,
        ) = snapshot;
        let (login, prev_viewers, viewers_dir, viewers_seq) = viewer_meta;

        tc.set_status(status);
        tc.set_message(SharedString::from(message.as_str()));
        tc.set_name(SharedString::from(name.as_str()));
        tc.set_login(SharedString::from(login.as_str()));
        tc.set_title(SharedString::from(title.as_str()));
        tc.set_game(SharedString::from(game.as_str()));
        tc.set_viewers(SharedString::from(viewers.as_str()));
        tc.set_prev_viewers(SharedString::from(prev_viewers.as_str()));
        tc.set_viewers_dir(viewers_dir);
        tc.set_viewers_seq(viewers_seq);
        tc.set_uptime(SharedString::from(uptime.as_str()));
        tc.set_uptime_chars(uptime_chars_model(&uptime));
        tc.set_qualities(ModelRc::from(Rc::new(VecModel::from(quals))));
        tc.set_quality_id(SharedString::from(quality_id.as_str()));
        tc.set_paused(paused);
        tc.set_awaiting_play(awaiting_play);
        tc.set_volume(settings.volume);
        tc.set_muted(self.env_muted || ch_muted);
        tc.set_chat_visible(settings.chat_visible);
        tc.set_chat_status(SharedString::from(chat_status.as_str()));
        tc.set_chat_modes(SharedString::from(chat_modes.as_str()));
        tc.set_fullscreen(self.fullscreen_active.get());
        self.sync_overlay(tab_id);
        self.sync_rewards_ui();

        if let Some(url) = avatar_url {
            if let Some((img, _, _)) = self.channel_avatar(&url) {
                tc.set_avatar(img);
                tc.set_has_avatar(true);
            } else {
                tc.set_avatar(Image::default());
                tc.set_has_avatar(false);
            }
            if let Some((tab_img, _, _)) = self.tab_avatar(&url) {
                if let Some(ch) = self.channels.borrow_mut().get_mut(&tab_id) {
                    ch.avatar_applied = true;
                }
                actions.push(TwitchAction::SetTabAvatar {
                    tab_id,
                    image: tab_img,
                });
            }
        } else {
            tc.set_avatar(Image::default());
            tc.set_has_avatar(false);
        }

        if rebuild_chat {
            // Another tab or channel: the chat starts at the bottom again, and nothing typed
            // on the previous page stays.
            self.clear_page_input();
            tc.set_page_scroll_glides(false);
            tc.set_page_scroll(
                self.channels
                    .borrow()
                    .get(&tab_id)
                    .map_or(0.0, |ch| ch.page_scroll),
            );
            self.chat_session.set(self.chat_session.get().wrapping_add(1));
            tc.set_chat_session(self.chat_session.get());
            self.repopulate_chat_model_for_tab(tab_id);
            self.bump_chat_revision(&ui);
        }

        self.sync_active_mpv_bounds(parent_hwnd, false);
    }

    fn sync_channel_details(&self, tab_id: i32, tc: &TwitchChannel) {
        let channels = self.channels.borrow();
        let Some(ch) = channels.get(&tab_id) else {
            return;
        };
        let url = sb_twitch::canonical_url(&TwitchRoute::Channel(ch.login.clone()));
        tc.set_login(SharedString::from(ch.login.as_str()));
        tc.set_url(SharedString::from(url.as_str()));
        tc.set_followers(SharedString::from(ch.followers.as_str()));
        tc.set_description(SharedString::from(ch.description.as_str()));
        tc.set_tags(tag_model(&ch.tags));
        tc.set_partner(ch.partner);
        tc.set_following_known(false);
        tc.set_follow_toggle(false);
        tc.set_following_busy(false);
        tc.set_follow_error(SharedString::default());
        tc.set_theater(ch.theater);
        let notif_on = !self
            .current_settings()
            .muted_notifications
            .iter()
            .any(|l| l == &ch.login);
        tc.set_notifications_enabled(notif_on);
        drop(channels);
        let s = self.current_settings();
        tc.set_chat_timestamps(s.chat_timestamps);
        tc.set_chat_font_size(s.chat_font_size as f32);
        tc.set_chat_animated_emotes(s.chat_animated_emotes);
        tc.set_chat_readable_colors(s.chat_readable_colors);
        tc.set_chat_pause_on_hover(s.chat_pause_on_hover);
        tc.set_chat_show_deleted(s.chat_show_deleted);
        tc.set_chat_filter_words(SharedString::from(s.chat_filter_words.as_str()));
        self.sync_channel_about_ui(tab_id, tc);
        self.sync_channel_content_ui(tab_id, tc);
        self.sync_chat_leaders_ui(tab_id, tc);
        self.sync_viewer_list_ui(tab_id, tc);
        self.sync_user_card_ui(tab_id, tc);
        self.sync_reply_thread_ui(tab_id, tc);
    }

    fn handle_open_user_card(&self, raw_login: String, display_name: String) {
        let cleaned = raw_login.trim().trim_start_matches('@').to_ascii_lowercase();
        if cleaned.is_empty()
            || !cleaned
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            return;
        }
        let Some(tab_id) = self.active_tab_id.get() else {
            return;
        };
        let generation = {
            let mut channels = self.channels.borrow_mut();
            let Some(ch) = channels.get_mut(&tab_id) else {
                return;
            };
            ch.user_card_login = Some(cleaned.clone());
            ch.user_card_display = if display_name.trim().is_empty() {
                cleaned.clone()
            } else {
                display_name.trim().trim_start_matches('@').to_string()
            };
            ch.user_card_profile = None;
            ch.user_card_loading = true;
            ch.generation
        };
        if let Some(ui) = self.ui.upgrade() {
            let tc = ui.global::<TwitchChannel>();
            self.sync_user_card_ui(tab_id, &tc);
        }
        if let Some(client) = self.client.borrow().clone() {
            let bg = self.bg_sender();
            Self::spawn_worker("sb-twitch-uprof", move || {
                let result = client.user_profile(&cleaned).map(Box::new);
                bg(TwitchEvent::UserProfileLoaded {
                    tab_id,
                    generation,
                    login: cleaned,
                    result,
                });
            });
        }
    }

    fn handle_user_profile_loaded(
        &self,
        tab_id: i32,
        generation: u64,
        login: String,
        result: Result<Box<UserProfile>, TwitchError>,
    ) {
        let is_active = self.active_tab_id.get() == Some(tab_id);
        let updated = {
            let mut channels = self.channels.borrow_mut();
            let Some(ch) = channels.get_mut(&tab_id) else {
                return;
            };
            if ch.generation != generation || ch.user_card_login.as_deref() != Some(login.as_str()) {
                return;
            }
            ch.user_card_loading = false;
            if let Ok(profile) = result {
                ch.user_card_profile = Some(*profile);
            }
            true
        };
        if updated && is_active && let Some(ui) = self.ui.upgrade() {
            let tc = ui.global::<TwitchChannel>();
            self.sync_user_card_ui(tab_id, &tc);
        }
    }

    fn sync_chat_leaders_ui(&self, tab_id: i32, tc: &TwitchChannel) {
        let (gifts, bits) = {
            let channels = self.channels.borrow();
            let Some(ch) = channels.get(&tab_id) else {
                tc.set_gift_leaders(ModelRc::default());
                tc.set_bits_leaders(ModelRc::default());
                return;
            };
            (
                build_top_leaders(&ch.gift_leaders, true),
                build_top_leaders(&ch.bits_leaders, false),
            )
        };
        tc.set_gift_leaders(ModelRc::from(Rc::new(VecModel::from(gifts))));
        tc.set_bits_leaders(ModelRc::from(Rc::new(VecModel::from(bits))));
    }

    fn sync_viewer_list_ui(&self, tab_id: i32, tc: &TwitchChannel) {
        let (groups, total, open) = {
            let channels = self.channels.borrow();
            let Some(ch) = channels.get(&tab_id) else {
                tc.set_chat_viewer_groups(ModelRc::default());
                tc.set_chat_viewer_total(0);
                tc.set_viewer_list_open(false);
                return;
            };
            let grouped = group_chatters_by_role(&ch.chatters);
            let total = ch.viewers.max(ch.chatters.len() as u64).min(i32::MAX as u64) as i32;
            (grouped, total, ch.viewer_list_open)
        };
        let models: Vec<ChatViewerGroup> = groups
            .into_iter()
            .map(|(role, users)| ChatViewerGroup {
                role: SharedString::from(role),
                users: ModelRc::from(Rc::new(VecModel::from(
                    users
                        .into_iter()
                        .map(|u| SharedString::from(u.as_str()))
                        .collect::<Vec<_>>(),
                ))),
            })
            .collect();
        tc.set_chat_viewer_groups(ModelRc::from(Rc::new(VecModel::from(models))));
        tc.set_chat_viewer_total(total);
        tc.set_viewer_list_open(open);
    }

    fn sync_user_card_ui(&self, tab_id: i32, tc: &TwitchChannel) {
        let snap = {
            let channels = self.channels.borrow();
            let Some(ch) = channels.get(&tab_id) else {
                tc.set_user_card(ChatUserCard::default());
                return;
            };
            let Some(login) = ch.user_card_login.clone() else {
                tc.set_user_card(ChatUserCard::default());
                return;
            };
            let mut recent = Vec::new();
            let mut user_badges = Vec::new();
            for stored in ch.stored_chat.iter().rev() {
                if stored.deleted || !stored.msg.login.eq_ignore_ascii_case(&login) {
                    continue;
                }
                if user_badges.is_empty() && !stored.msg.badges.is_empty() {
                    user_badges = stored.msg.badges.clone();
                }
                let text = chat_message_plain_text(&stored.msg);
                if !text.is_empty() && recent.len() < 5 {
                    recent.push(text);
                }
                if recent.len() >= 5 && !user_badges.is_empty() {
                    break;
                }
            }
            recent.reverse();
            (
                login,
                ch.user_card_display.clone(),
                ch.user_card_profile.clone(),
                ch.user_card_loading,
                ch.badges.clone(),
                user_badges,
                recent,
            )
        };
        let (login, fallback_display, profile, loading, badge_map, user_badges, recent) = snap;
        let (avatar, has_avatar) = profile
            .as_ref()
            .and_then(|p| p.avatar_url.as_deref())
            .map(|u| self.image_or_blank_mode(Some(u), self.avatar_size(46.0), ResizeMode::Circle))
            .unwrap_or((Image::default(), false));
        let display_name = profile
            .as_ref()
            .map(|p| format_localized_display_name(&p.display_name, &p.login))
            .unwrap_or(fallback_display);
        let created_label = profile
            .as_ref()
            .map(|p| format_date_short(&p.created_at))
            .filter(|d| !d.is_empty())
            .map(|d| format!("Konto skapat {d}"))
            .unwrap_or_default();
        let badges: Vec<ChatBadge> = user_badges
            .iter()
            .filter_map(|(set, ver)| {
                let url = badge_map.get(set, ver)?;
                let (img, _, _) = self.get_or_request_image(url, BADGE_DIM.0, BADGE_DIM.1)?;
                let title = localize_badge_title_sv(set, badge_map.title(set, ver));
                Some(ChatBadge {
                    image: img,
                    title: SharedString::from(title.as_str()),
                })
            })
            .collect();
        tc.set_user_card(ChatUserCard {
            open: true,
            loading,
            login: SharedString::from(login.as_str()),
            display_name: SharedString::from(display_name.as_str()),
            avatar,
            has_avatar,
            partner: profile.as_ref().is_some_and(|p| p.partner),
            created_label: SharedString::from(created_label.as_str()),
            description: SharedString::from(
                profile
                    .as_ref()
                    .map(|p| p.description.as_str())
                    .unwrap_or(""),
            ),
            badges: ModelRc::from(Rc::new(VecModel::from(badges))),
            recent_messages: ModelRc::from(Rc::new(VecModel::from(
                recent
                    .into_iter()
                    .map(|m| SharedString::from(m.as_str()))
                    .collect::<Vec<_>>(),
            ))),
        });
    }

    fn sync_reply_thread_ui(&self, tab_id: i32, tc: &TwitchChannel) {
        let snap = {
            let channels = self.channels.borrow();
            let Some(ch) = channels.get(&tab_id) else {
                tc.set_thread_open(false);
                tc.set_thread_messages(ModelRc::default());
                return;
            };
            let Some(root_id) = ch.thread_root_id.clone() else {
                tc.set_thread_open(false);
                tc.set_thread_messages(ModelRc::default());
                return;
            };
            let mut msgs = Vec::new();
            let mut title = String::new();
            for stored in &ch.stored_chat {
                if stored.deleted {
                    continue;
                }
                let is_root = !stored.msg.id.is_empty() && stored.msg.id == root_id;
                let is_reply = stored.msg.reply_parent_id.as_deref() == Some(root_id.as_str());
                if is_root || is_reply {
                    let [r, g, b] = name_color_rgb(&stored.msg.login, stored.msg.color);
                    let name = format_localized_display_name(
                        &stored.msg.display_name,
                        &stored.msg.login,
                    );
                    if is_root && title.is_empty() {
                        title = format!("Tråd · {name}");
                    }
                    let body = chat_message_plain_text(&stored.msg);
                    if !body.is_empty() {
                        msgs.push(ChatThreadMessage {
                            name: SharedString::from(name.as_str()),
                            name_color: Color::from_rgb_u8(r, g, b),
                            body: SharedString::from(body.as_str()),
                        });
                    }
                }
            }
            if title.is_empty() {
                title = "Svarstråd".to_string();
            }
            (title, msgs)
        };
        tc.set_thread_open(true);
        tc.set_thread_title(SharedString::from(snap.0.as_str()));
        tc.set_thread_messages(ModelRc::from(Rc::new(VecModel::from(snap.1))));
    }

    fn sync_channel_content_ui(&self, tab_id: i32, tc: &TwitchChannel) {
        let snap = {
            let channels = self.channels.borrow();
            let Some(ch) = channels.get(&tab_id) else {
                return;
            };
            (
                ch.status == TwitchStatus::Offline,
                ch.active_section,
                ch.content.clone(),
            )
        };
        let (is_offline, active_section, content) = snap;

        // Only decode offline banner when channel is actually offline.
        if is_offline {
            let (img, has_img) = self.image_or_blank_mode(
                content.offline_image_url.as_deref(),
                self.physical_size(OFFLINE_BANNER),
                ResizeMode::Cover,
            );
            tc.set_offline_image(img);
            tc.set_has_offline_image(has_img);
        } else {
            tc.set_offline_image(Image::default());
            tc.set_has_offline_image(false);
        }

        if let Some(host) = &content.hosting {
            tc.set_hosted_login(SharedString::from(host.login.as_str()));
            tc.set_hosted_name(SharedString::from(host.display_name.as_str()));
            tc.set_hosted_title(SharedString::from(host.title.as_str()));
            tc.set_hosted_game(SharedString::from(host.game.as_str()));
            tc.set_hosted_viewers(SharedString::from(if host.viewers > 0 {
                format_viewers_sv(host.viewers)
            } else {
                String::new()
            }));
        } else {
            tc.set_hosted_login(SharedString::default());
            tc.set_hosted_name(SharedString::default());
            tc.set_hosted_title(SharedString::default());
            tc.set_hosted_game(SharedString::default());
            tc.set_hosted_viewers(SharedString::default());
        }

        let schedule_items: Vec<ScheduleItem> = content
            .schedule
            .iter()
            .map(|s| ScheduleItem {
                title: SharedString::from(s.title.as_str()),
                time_label: SharedString::from(format_schedule_time_sv(&s.start_at, &s.end_at).as_str()),
            })
            .collect();
        tc.set_schedule_items(ModelRc::from(Rc::new(VecModel::from(schedule_items))));

        // Only decode VOD / clip thumbnails when that tab is currently selected.
        let load_video_thumbs = active_section == 2;
        let video_items: Vec<ChannelMediaItem> = content
            .videos
            .iter()
            .map(|v| {
                let (thumbnail, has_thumbnail) = if load_video_thumbs {
                    self.image_or_blank_mode(
                        v.thumbnail_url.as_deref(),
                        self.physical_size(MEDIA_THUMB),
                        ResizeMode::Cover,
                    )
                } else {
                    (Image::default(), false)
                };
                let date = format_date_short(&v.published_at);
                let views = format!("{} visningar", format_short_sv(v.views));
                let meta = if date.is_empty() {
                    views
                } else {
                    format!("{views} · {date}")
                };
                ChannelMediaItem {
                    title: SharedString::from(v.title.as_str()),
                    meta: SharedString::from(meta.as_str()),
                    duration: SharedString::from(format_duration_hms(v.length_secs).as_str()),
                    game: SharedString::from(v.game.as_str()),
                    url: SharedString::from(v.url.as_str()),
                    thumbnail,
                    has_thumbnail,
                }
            })
            .collect();
        tc.set_video_items(ModelRc::from(Rc::new(VecModel::from(video_items))));

        let load_clip_thumbs = active_section == 3;
        let clip_items: Vec<ChannelMediaItem> = content
            .clips
            .iter()
            .map(|c| {
                let (thumbnail, has_thumbnail) = if load_clip_thumbs {
                    self.image_or_blank_mode(
                        c.thumbnail_url.as_deref(),
                        self.physical_size(MEDIA_THUMB),
                        ResizeMode::Cover,
                    )
                } else {
                    (Image::default(), false)
                };
                let date = format_date_short(&c.created_at);
                let views = format!("{} visningar", format_short_sv(c.views));
                let meta = if date.is_empty() {
                    views
                } else {
                    format!("{views} · {date}")
                };
                ChannelMediaItem {
                    title: SharedString::from(c.title.as_str()),
                    meta: SharedString::from(meta.as_str()),
                    duration: SharedString::from(format_duration_hms(c.duration_secs).as_str()),
                    game: SharedString::from(c.game.as_str()),
                    url: SharedString::from(c.url.as_str()),
                    thumbnail,
                    has_thumbnail,
                }
            })
            .collect();
        tc.set_clip_items(ModelRc::from(Rc::new(VecModel::from(clip_items))));
        tc.set_active_section(active_section);
    }

    fn is_warning_open_for(&self, login: &str, about: &ChannelAbout) -> bool {
        !about.content_labels.is_empty() && !self.acknowledged_warnings.borrow().contains(login)
    }

    fn sync_channel_about_ui(&self, tab_id: i32, tc: &TwitchChannel) {
        let channels = self.channels.borrow();
        let Some(ch) = channels.get(&tab_id) else {
            return;
        };
        let socials: Vec<ChannelSocialLink> = ch
            .about
            .social_links
            .iter()
            .map(|s| ChannelSocialLink {
                title: SharedString::from(s.title.as_str()),
                url: SharedString::from(s.url.as_str()),
            })
            .collect();
        let panels: Vec<ChannelPanelItem> = ch
            .about
            .panels
            .iter()
            .map(|p| ChannelPanelItem {
                title: SharedString::from(p.title.as_str()),
                description: SharedString::from(p.description.as_str()),
                link_url: SharedString::from(p.link_url.as_deref().unwrap_or("")),
            })
            .collect();
        let warning_open = self.is_warning_open_for(&ch.login, &ch.about);
        let warning_labels: Vec<SharedString> = if warning_open {
            ch.about
                .content_labels
                .iter()
                .map(|l| SharedString::from(localize_content_label_sv(l).as_str()))
                .collect()
        } else {
            Vec::new()
        };
        tc.set_team_name(SharedString::from(ch.about.team_name.as_str()));
        tc.set_team_slug(SharedString::from(ch.about.team_slug.as_str()));
        tc.set_social_links(ModelRc::from(Rc::new(VecModel::from(socials))));
        tc.set_panels(ModelRc::from(Rc::new(VecModel::from(panels))));
        tc.set_content_warning_open(warning_open);
        tc.set_content_warning_labels(ModelRc::from(Rc::new(VecModel::from(warning_labels))));
        let rules: Vec<SharedString> = self
            .channels
            .borrow()
            .get(&tab_id)
            .map(|ch| {
                ch.about
                    .chat_rules
                    .iter()
                    .map(|r| SharedString::from(r.as_str()))
                    .collect()
            })
            .unwrap_or_default();
        tc.set_chat_rules(ModelRc::from(Rc::new(VecModel::from(rules))));
    }

    /// Shows the browse tab. `switched` is set when the lists showed something else before.
    fn sync_active_home_ui(&self, tab_id: i32, switched: bool) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let th = ui.global::<TwitchHome>();
        if !self.home_model_attached.replace(true) {
            th.set_streams(ModelRc::from(Rc::clone(&self.home_model)));
            th.set_categories(ModelRc::from(Rc::clone(&self.category_model)));
        }

        let (streams, categories) = {
            let homes = self.homes.borrow();
            let Some(home) = homes.get(&tab_id) else {
                return;
            };
            th.set_view(home.view());
            th.set_loading(home.loading);
            th.set_message(SharedString::from(home.message.as_str()));
            th.set_home_stream_limit(home.home_limit as i32);
            th.set_can_load_more(home.can_fetch_more() && !home.loading);
            if switched {
                let query = match &home.route {
                    TwitchRoute::Search(term) => term.as_str(),
                    _ => "",
                };
                ui.global::<TwitchShell>().set_query(query.into());
                th.set_search_section(0);
            }
            th.set_browse_filter(SharedString::from(home.browse_filter.as_str()));
            th.set_browse_sort(home.browse_sort);
            th.set_browse_tag(SharedString::from(home.browse_tag.as_str()));
            let avail_tags = match home.route {
                TwitchRoute::Categories => {
                    collect_top_tags(home.categories.iter().flat_map(|c| c.tags.iter()))
                }
                TwitchRoute::AllChannels | TwitchRoute::Category(_) => {
                    collect_top_tags(home.cards.iter().flat_map(|c| c.tags.iter()))
                }
                _ => Vec::new(),
            };
            th.set_browse_available_tags(tag_model(&avail_tags));
            let streams: Vec<(StreamCard, bool)> = home
                .streams()
                .iter()
                .enumerate()
                .map(|(i, c)| (c.clone(), home.wanted_streams.contains(&i)))
                .collect();
            let categories: Vec<(Category, bool)> = home
                .visible_categories()
                .iter()
                .enumerate()
                .map(|(i, c)| (c.clone(), home.wanted_categories.contains(&i)))
                .collect();
            (streams, categories)
        };

        self.sync_home_header(tab_id);
        self.sync_mini_player_ui(tab_id);
        self.sync_sidebar();

        replace_rows(
            &self.home_model,
            streams
                .iter()
                .map(|(card, wanted)| self.build_stream_card_info(card, *wanted))
                .collect(),
        );
        replace_rows(
            &self.category_model,
            categories
                .iter()
                .map(|(category, wanted)| self.build_category_info(category, *wanted))
                .collect(),
        );
        if switched {
            // Cards that stayed in place now show something else: let them report again.
            self.image_session
                .set(self.image_session.get().wrapping_add(1) & 0xFFFF);
            th.set_image_session(self.image_session.get());
        }
    }

    /// The featured channel of the home view and the heading of a category page.
    fn sync_home_header(&self, tab_id: i32) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let th = ui.global::<TwitchHome>();
        let (featured, carousel_cards, category) = {
            let homes = self.homes.borrow();
            let Some(home) = homes.get(&tab_id) else {
                return;
            };
            let carousel_cards: Vec<StreamCard> = if home.route == TwitchRoute::Home {
                home.cards.iter().take(5).cloned().collect()
            } else {
                Vec::new()
            };
            (home.featured().cloned(), carousel_cards, home.category.clone())
        };
        let logical = (
            th.get_featured_thumb_w().max(1.0),
            th.get_featured_thumb_h().max(1.0),
        );
        let thumb = self.physical_size(if logical.0 > 10.0 {
            logical
        } else {
            FEATURED_THUMB
        });
        let avatar = self.avatar_size(FEATURED_AVATAR);
        let cur_idx = if carousel_cards.is_empty() {
            0
        } else {
            self.carousel_index
                .get()
                .clamp(0, (carousel_cards.len() - 1) as i32)
        };
        self.carousel_index.set(cur_idx);
        let carousel_items: Vec<StreamCardInfo> = carousel_cards
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let len = carousel_cards.len();
                let active = cur_idx as usize;
                let adjacent = i == active
                    || (len > 1 && i == (active + 1) % len)
                    || (len > 1 && i == (active + len - 1) % len);
                self.build_card(c, adjacent.then_some((thumb, avatar)), true)
            })
            .collect();
        th.set_has_featured(featured.is_some());
        th.set_carousel(ModelRc::from(Rc::new(VecModel::from(carousel_items))));
        th.set_carousel_index(cur_idx);
        th.set_featured(
            featured
                .map(|c| self.build_card(&c, Some((thumb, avatar)), true))
                .unwrap_or_default(),
        );
        let cat_slug = category.as_ref().map(|c| c.slug.to_ascii_lowercase());
        let cat_followed = cat_slug.as_deref().is_some_and(|slug| {
            self.current_settings()
                .followed_categories
                .iter()
                .any(|x| x == slug)
        });
        th.set_category_followed(cat_followed);
        th.set_category(
            category
                .map(|c| self.build_category_hero_info(&c))
                .unwrap_or_default(),
        );
        let search_videos: Vec<SearchVideoItem> = self
            .homes
            .borrow()
            .get(&tab_id)
            .filter(|h| matches!(h.route, TwitchRoute::Search(_)))
            .map(|h| {
                let thumb_sz = self.physical_size(CARD_THUMB);
                h.search_videos
                    .iter()
                    .map(|v| {
                        let (thumbnail, has_thumbnail) = self.image_or_blank_mode(
                            v.thumbnail_url.as_deref(),
                            thumb_sz,
                            ResizeMode::Cover,
                        );
                        let duration = if v.duration_secs > 0 {
                            let h = v.duration_secs / 3600;
                            let m = (v.duration_secs % 3600) / 60;
                            let s = v.duration_secs % 60;
                            if h > 0 {
                                format!("{h}:{m:02}:{s:02}")
                            } else {
                                format!("{m}:{s:02}")
                            }
                        } else {
                            String::new()
                        };
                        let meta = if v.views > 0 {
                            format!("{} visningar", format_short_sv(v.views))
                        } else {
                            String::new()
                        };
                        SearchVideoItem {
                            title: SharedString::from(v.title.as_str()),
                            channel: SharedString::from(v.channel_name.as_str()),
                            game: SharedString::from(localize_category_sv(v.game.as_str())),
                            meta: SharedString::from(meta.as_str()),
                            duration: SharedString::from(duration.as_str()),
                            url: SharedString::from(v.url.as_str()),
                            thumbnail,
                            has_thumbnail,
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        th.set_search_videos(ModelRc::from(Rc::new(VecModel::from(search_videos))));
    }

    fn build_stream_card_info(&self, card: &StreamCard, with_images: bool) -> StreamCardInfo {
        let sizes = with_images.then(|| {
            let logical = self
                .ui
                .upgrade()
                .map(|ui| {
                    let th = ui.global::<TwitchHome>();
                    (th.get_card_thumb_w(), th.get_card_thumb_h())
                })
                .filter(|(w, h)| *w > 10.0 && *h > 10.0)
                .unwrap_or(CARD_THUMB);
            (
                self.physical_size(logical),
                self.avatar_size(CARD_AVATAR),
            )
        });
        self.build_card(card, sizes, false)
    }

    /// `sizes` are the thumbnail and avatar sizes, or `None` for a card without images.
    fn build_card(
        &self,
        card: &StreamCard,
        sizes: Option<((u32, u32), (u32, u32))>,
        is_featured: bool,
    ) -> StreamCardInfo {
        let (thumbnail, has_thumbnail, avatar, has_avatar) = match sizes {
            Some((thumb_size, avatar_size)) => {
                // Offline search hits have no preview, only a small picture of the channel.
                let thumb_url = card
                    .thumbnail_url
                    .as_deref()
                    .filter(|_| card.live)
                    .map(|u| {
                        if is_featured {
                            featured_thumb_url(u, thumb_size.0)
                        } else {
                            Cow::Borrowed(u)
                        }
                    });
                let (thumb, has_thumb) =
                    self.image_or_blank_mode(thumb_url.as_deref(), thumb_size, ResizeMode::Cover);
                let (avatar, has_avatar) = self.image_or_blank_mode(
                    card.avatar_url.as_deref(),
                    avatar_size,
                    ResizeMode::Circle,
                );
                (thumb, has_thumb, avatar, has_avatar)
            }
            None => (Image::default(), false, Image::default(), false),
        };
        let partner = card.partner
            || self
                .known_partners
                .borrow()
                .get(&card.login)
                .copied()
                .unwrap_or(false);
        let uptime = if card.live && !card.started_at.is_empty() {
            format_uptime(&card.started_at)
        } else {
            String::new()
        };
        StreamCardInfo {
            login: SharedString::from(card.login.as_str()),
            name: SharedString::from(card.display_name.as_str()),
            title: SharedString::from(card.title.as_str()),
            game: SharedString::from(if card.live {
                localize_category_sv(card.game.as_str())
            } else {
                "Offline"
            }),
            viewers: SharedString::from(if card.live {
                format_short_sv(card.viewers)
            } else {
                String::new()
            }),
            live: card.live,
            thumbnail,
            has_thumbnail,
            avatar,
            has_avatar,
            tags: tag_model(&card.tags),
            partner,
            uptime: SharedString::from(uptime.as_str()),
        }
    }

    fn build_category_info(&self, category: &Category, with_images: bool) -> CategoryInfo {
        let url = category.box_art_url.as_deref().filter(|_| with_images);
        let logical = self
            .ui
            .upgrade()
            .map(|ui| {
                let th = ui.global::<TwitchHome>();
                (th.get_cat_art_w(), th.get_cat_art_h())
            })
            .filter(|(w, h)| *w > 10.0 && *h > 10.0)
            .unwrap_or(BOX_ART);
        let (art, has_art) =
            self.image_or_blank_mode(url, self.physical_size(logical), ResizeMode::Cover);
        CategoryInfo {
            slug: SharedString::from(category.slug.as_str()),
            name: SharedString::from(category.name.as_str()),
            viewers: SharedString::from(format_short_sv(category.viewers)),
            tags: tag_model(&category.tags),
            art,
            has_art,
        }
    }

    fn build_category_hero_info(&self, category: &Category) -> CategoryInfo {
        let (art, has_art) = self.image_or_blank_mode(
            category.box_art_url.as_deref(),
            self.physical_size(CATEGORY_HERO_ART),
            ResizeMode::Cover,
        );
        CategoryInfo {
            slug: SharedString::from(category.slug.as_str()),
            name: SharedString::from(category.name.as_str()),
            viewers: SharedString::from(format_short_sv(category.viewers)),
            tags: tag_model(&category.tags),
            art,
            has_art,
        }
    }

    /// Logical size at the window's scale, matching the exact drawn physical pixel size.
    fn physical_size(&self, logical: (f32, f32)) -> (u32, u32) {
        let scale = self
            .ui
            .upgrade()
            .map_or(1.0, |ui| ui.window().scale_factor());
        exact_physical_size(logical, scale)
    }

    fn avatar_size(&self, logical: f32) -> (u32, u32) {
        self.physical_size((logical, logical))
    }

    fn channel_avatar(&self, url: &str) -> Option<(Image, u32, u32)> {
        let logical = self
            .ui
            .upgrade()
            .map(|ui| ui.global::<TwitchChannel>().get_avatar_size())
            .filter(|&s| s > 10.0)
            .unwrap_or(CHANNEL_AVATAR);
        let (w, h) = self.avatar_size(logical);
        self.get_or_request_image_mode(url, w, h, ResizeMode::Circle)
    }

    fn tab_avatar(&self, url: &str) -> Option<(Image, u32, u32)> {
        let (w, h) = self.avatar_size(TAB_AVATAR);
        self.get_or_request_image_mode(url, w, h, ResizeMode::Circle)
    }

    /// The image if it is here already; otherwise a blank one, and the image is fetched.
    fn image_or_blank_mode(
        &self,
        url: Option<&str>,
        (w, h): (u32, u32),
        mode: ResizeMode,
    ) -> (Image, bool) {
        match url.and_then(|url| self.get_or_request_image_mode(url, w, h, mode)) {
            Some((image, _, _)) => (image, true),
            None => (Image::default(), false),
        }
    }

    fn repopulate_chat_model_for_tab(&self, tab_id: i32) {
        self.clear_chat_model();
        let filter_words = self.current_settings().chat_filter_words;
        let rows: Vec<ChatRow> = {
            let mut channels = self.channels.borrow_mut();
            let Some(ch) = channels.get_mut(&tab_id) else {
                return;
            };
            let badges = ch.badges.clone();
            ch.stored_chat
                .iter_mut()
                .filter(|stored| !matches_chat_filter(stored, &filter_words))
                .map(|stored| {
                    let (line, urls) = self.build_chat_line(stored, &badges);
                    stored.image_urls = urls;
                    line
                })
                .collect()
        };
        for row in rows {
            self.chat_model.push(row);
        }
    }

    fn reconcile_active_chat_model(&self, tab_id: i32) {
        let filter_words = self.current_settings().chat_filter_words;
        let built: Vec<ChatRow> = {
            let mut channels = self.channels.borrow_mut();
            let Some(ch) = channels.get_mut(&tab_id) else {
                return;
            };
            let badges = ch.badges.clone();
            ch.stored_chat
                .iter_mut()
                .filter(|stored| !matches_chat_filter(stored, &filter_words))
                .map(|stored| {
                    let (line, urls) = self.build_chat_line(stored, &badges);
                    stored.image_urls = urls;
                    line
                })
                .collect()
        };
        let new_len = built.len();
        let cur_len = self.chat_model.row_count();
        for (idx, line) in built.into_iter().enumerate() {
            if idx < cur_len {
                self.chat_model.set_row_data(idx, line);
            } else {
                self.chat_model.push(line);
            }
        }
        while self.chat_model.row_count() > new_len {
            self.chat_model.remove(self.chat_model.row_count() - 1);
        }
    }

    fn rebuild_active_chat_rows_in_place(&self, tab_id: i32, filter_urls: Option<&HashSet<String>>) {
        let patches: Vec<(usize, ChatRow)> = {
            let mut channels = self.channels.borrow_mut();
            let Some(ch) = channels.get_mut(&tab_id) else {
                return;
            };
            let badges = ch.badges.clone();
            let model_len = self.chat_model.row_count();
            let stored_len = ch.stored_chat.len();
            // Stored chat and chat_model are aligned at the tail.
            let offset = stored_len.saturating_sub(model_len);
            let mut out = Vec::new();
            for (model_idx, stored_idx) in (offset..stored_len).enumerate() {
                if let Some(urls) = filter_urls
                    && !ch.stored_chat[stored_idx]
                        .image_urls
                        .iter()
                        .any(|u| urls.contains(u))
                {
                    continue;
                }
                let (line, referenced) = self.build_chat_line(&ch.stored_chat[stored_idx], &badges);
                ch.stored_chat[stored_idx].image_urls = referenced;
                out.push((model_idx, line));
            }
            out
        };

        for (idx, line) in patches {
            if idx < self.chat_model.row_count() {
                self.chat_model.set_row_data(idx, line);
            }
        }
    }

    fn build_chat_line(
        &self,
        stored: &StoredChatLine,
        badge_map: &BadgeMap,
    ) -> (ChatRow, Vec<String>) {
        let msg = &stored.msg;
        let settings = self.current_settings();
        let [r, g, b] = name_color_rgb_opt(&msg.login, msg.color, settings.chat_readable_colors);
        let animate_emotes = settings.chat_animated_emotes && !stored.deleted;
        let show_deleted = settings.chat_show_deleted;
        let mut referenced_urls = Vec::new();

        let mut badge_items = Vec::new();
        for (set, version) in &msg.badges {
            if let Some(url) = badge_map.get(set, version) {
                referenced_urls.push(url.to_string());
                if let Some((img, _, _)) =
                    self.get_or_request_image(url, BADGE_DIM.0, BADGE_DIM.1)
                {
                    let title = localize_badge_title_sv(set, badge_map.title(set, version));
                    badge_items.push(ChatBadge {
                        image: img,
                        title: SharedString::from(title.as_str()),
                    });
                }
            }
        }

        let mut tokens = Vec::new();
        let mut animated_tokens = Vec::new();
        if !stored.deleted || show_deleted {
            for frag in &msg.fragments {
                match frag {
                    Fragment::Text(text) => {
                        for word in text.split_whitespace() {
                            if let Some((leading, display, url, trailing)) = extract_chat_link(word)
                            {
                                if !leading.is_empty() {
                                    tokens.push(plain_chat_token(leading));
                                }
                                tokens.push(ChatToken {
                                    kind: ChatTokenKind::Link,
                                    text: SharedString::from(display),
                                    image: Image::default(),
                                    width: 0.0,
                                    height: 0.0,
                                    url: SharedString::from(url.as_str()),
                                    source: SharedString::default(),
                                });
                                if !trailing.is_empty() {
                                    tokens.push(plain_chat_token(trailing));
                                }
                            } else {
                                let is_mention = word.starts_with('@') && word.len() >= 2;
                                tokens.push(ChatToken {
                                    kind: if is_mention {
                                        ChatTokenKind::Mention
                                    } else {
                                        ChatTokenKind::Text
                                    },
                                    text: SharedString::from(word),
                                    image: Image::default(),
                                    width: 0.0,
                                    height: 0.0,
                                    url: SharedString::default(),
                                    source: SharedString::default(),
                                });
                            }
                        }
                    }
                    Fragment::Emote { id, name } => {
                        let url = twitch_emote_url(id);
                        referenced_urls.push(url.clone());
                        tokens.push(self.build_emote_token(name, &url));
                        if animate_emotes && self.animations.borrow().contains(&url) {
                            animated_tokens.push((tokens.len() - 1, url.clone()));
                        }
                    }
                    Fragment::ImageEmote { name, url } => {
                        referenced_urls.push(url.clone());
                        tokens.push(self.build_emote_token(name, url));
                        if animate_emotes && self.animations.borrow().contains(url) {
                            animated_tokens.push((tokens.len() - 1, url.clone()));
                        }
                    }
                }
            }
        }

        let self_user = self
            .ui
            .upgrade()
            .map(|ui| ui.global::<TwitchShell>().get_user_name().to_string())
            .unwrap_or_default();
        let is_self_mention = !stored.deleted && message_mentions_user(&msg.fragments, &self_user);

        // A sub or raid notice without a message of its own has no "Name:" line.
        // Announcements always show the sender's badges, name and body.
        let bodyless = (stored.is_notice || msg.system_text.is_some())
            && msg.announcement.is_none()
            && !has_body(&msg.fragments);
        let localized_name = if bodyless {
            String::new()
        } else {
            format_localized_display_name(&msg.display_name, &msg.login)
        };
        let (announcement_color, announcement_color_end) = msg
            .announcement
            .map(announcement_gradient_colors)
            .unwrap_or((Color::default(), Color::default()));
        let system_kind = match msg.system_kind {
            SystemKind::None => 0,
            SystemKind::Sub => 1,
            SystemKind::Gift => 2,
            SystemKind::Raid => 3,
            SystemKind::Other => 4,
        };
        let bits_label = if msg.bits > 0 {
            format!("{} Bits", msg.bits)
        } else {
            String::new()
        };
        let line = ChatLine {
            id: SharedString::from(msg.id.as_str()),
            timestamp: SharedString::from(stored.timestamp.as_str()),
            name: SharedString::from(localized_name.as_str()),
            name_color: Color::from_rgb_u8(r, g, b),
            badges: ModelRc::from(Rc::new(VecModel::from(badge_items))),
            tokens: ModelRc::from(Rc::new(VecModel::from(tokens))),
            is_action: msg.is_action,
            is_system: !stored.is_notice && msg.system_text.is_some(),
            is_notice: stored.is_notice,
            system_text: SharedString::from(msg.system_text.as_deref().unwrap_or("")),
            system_kind,
            reply_to: SharedString::from(msg.reply_to.as_deref().unwrap_or("")),
            reply_body: SharedString::from(msg.reply_body.as_deref().unwrap_or("")),
            reply_parent_id: SharedString::from(msg.reply_parent_id.as_deref().unwrap_or("")),
            deleted: stored.deleted && !bodyless,
            login: SharedString::from(msg.login.as_str()),
            is_highlight: msg.is_highlight,
            bits_label: SharedString::from(bits_label.as_str()),
            is_self_mention,
            is_announcement: msg.announcement.is_some(),
            announcement_color,
            announcement_color_end,
            can_reply: !stored.deleted
                && !stored.is_notice
                && msg.system_text.is_none()
                && msg.announcement.is_none()
                && !msg.id.is_empty(),
        };

        (
            ChatRow { line, animated_tokens },
            referenced_urls,
        )
    }

    fn build_emote_token(&self, name: &str, url: &str) -> ChatToken {
        let large_url = emote_large_url(url);
        let source = emote_provider_from_url(url);
        if let Some((img, w, h)) = self.get_or_request_image(url, EMOTE_DIM.0, EMOTE_DIM.1) {
            let dh = (h.clamp(18, 28)) as f32;
            let dw = if h > 0 {
                ((w as f32) * (dh / (h as f32))).clamp(18.0, 84.0)
            } else {
                28.0
            };
            ChatToken {
                kind: ChatTokenKind::Image,
                text: SharedString::from(name),
                image: img,
                width: dw,
                height: dh,
                url: SharedString::from(large_url.as_str()),
                source: SharedString::from(source),
            }
        } else {
            ChatToken {
                kind: ChatTokenKind::Text,
                text: SharedString::from(name),
                image: Image::default(),
                width: 0.0,
                height: 0.0,
                url: SharedString::default(),
                source: SharedString::default(),
            }
        }
    }

    /// Loads a 2x/3x emote preview image on demand when hovered or clicked, backed by a small
    /// bounded LRU cache so unhovered emotes never allocate extra image data.
    fn handle_request_emote_preview(&self, url: String) {
        if url.is_empty() {
            return;
        }
        *self.active_emote_preview_url.borrow_mut() = Some(url.clone());

        let cached = {
            let mut cache = self.emote_preview_cache.borrow_mut();
            if let Some(pos) = cache.iter().position(|(u, _, _, _)| u == &url) {
                let entry = cache.remove(pos).expect("position valid");
                let hit = (entry.1.clone(), entry.2, entry.3);
                cache.push_back(entry);
                Some(hit)
            } else {
                None
            }
        };

        if let Some((img, w, h)) = cached {
            self.apply_emote_preview_to_ui(&url, img, w, h);
            return;
        }

        if let Some(ui) = self.ui.upgrade() {
            let tc = ui.global::<TwitchChannel>();
            tc.set_emote_preview_url(SharedString::default());
        }
        self.try_load_emote_preview(&url);
    }

    fn try_load_emote_preview(&self, url: &str) {
        let decoded = self
            .image_loader
            .borrow()
            .as_ref()
            .and_then(|loader| loader.get_decoded(url, EMOTE_PREVIEW_DIM.0, EMOTE_PREVIEW_DIM.1));
        let Some(decoded) = decoded else {
            return;
        };
        let frame = decoded.first_frame();
        if frame.width == 0 || frame.height == 0 {
            return;
        }
        let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
            &frame.data,
            frame.width,
            frame.height,
        );
        let img = Image::from_rgba8(buf);
        {
            let mut cache = self.emote_preview_cache.borrow_mut();
            if let Some(pos) = cache.iter().position(|(u, _, _, _)| u == url) {
                cache.remove(pos);
            }
            while cache.len() >= EMOTE_PREVIEW_CACHE_CAP {
                cache.pop_front();
            }
            cache.push_back((url.to_string(), img.clone(), frame.width, frame.height));
        }
        if self.active_emote_preview_url.borrow().as_deref() == Some(url) {
            self.apply_emote_preview_to_ui(url, img, frame.width, frame.height);
        }
    }

    fn apply_emote_preview_to_ui(&self, url: &str, img: Image, w: u32, h: u32) {
        if let Some(ui) = self.ui.upgrade() {
            let tc = ui.global::<TwitchChannel>();
            tc.set_emote_preview_image(img);
            tc.set_emote_preview_width(w as f32);
            tc.set_emote_preview_height(h as f32);
            tc.set_emote_preview_url(SharedString::from(url));
        }
    }

    fn clear_avatar(&self) {
        if let Some(ui) = self.ui.upgrade() {
            let tc = ui.global::<TwitchChannel>();
            tc.set_avatar(Image::default());
            tc.set_has_avatar(false);
        }
    }

    fn clear_chat_model(&self) {
        self.animation_timer.stop();
        self.animations.borrow_mut().detach_all();
        while self.chat_model.row_count() > 0 {
            self.chat_model.remove(self.chat_model.row_count() - 1);
        }
        if let Some(ui) = self.ui.upgrade() {
            ui.global::<TwitchChannel>()
                .set_chat_cards(ModelRc::default());
        }
    }

    /// Empties the browse page, so that it holds no images.
    fn clear_home_model(&self) {
        replace_rows(&self.home_model, Vec::new());
        replace_rows(&self.category_model, Vec::new());
        if let Some(ui) = self.ui.upgrade() {
            let th = ui.global::<TwitchHome>();
            th.set_has_featured(false);
            th.set_featured(StreamCardInfo::default());
            th.set_carousel(ModelRc::default());
            th.set_carousel_index(0);
            th.set_category(CategoryInfo::default());
            th.set_mini_active(false);
            th.set_mini_login(SharedString::default());
            th.set_mini_name(SharedString::default());
            th.set_mini_game(SharedString::default());
            th.set_mini_paused(false);
            th.set_mini_muted(false);
        }
    }

    /// Another page takes over: what was typed into the last one is gone with it.
    fn clear_page_input(&self) {
        if let Some(ui) = self.ui.upgrade() {
            let shell = ui.global::<TwitchShell>();
            shell.set_query(SharedString::default());
            shell.set_text_focused(false);
        }
    }

    /// Saves what the pages themselves change: chat shown or hidden, sidebar collapsed.
    fn sync_settings_from_ui(&self) {
        self.sync_chat_visible_from_ui();
        if self.settings.borrow().is_none() {
            return;
        }
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let collapsed = ui.global::<TwitchShell>().get_sidebar_collapsed();
        if self.current_settings().sidebar_collapsed != collapsed {
            if let Some(s) = self.settings.borrow_mut().as_mut() {
                s.sidebar_collapsed = collapsed;
            }
            self.settings_dirty.set(true);
            self.flush_settings_now();
        }
    }

    fn bump_chat_revision(&self, ui: &MainWindow) {
        let next = self.chat_revision.get().wrapping_add(1);
        self.chat_revision.set(next);
        ui.global::<TwitchChannel>().set_chat_revision(next);
    }

    fn sync_chat_visible_from_ui(&self) {
        if self.settings.borrow().is_none() {
            return;
        }
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        if !self
            .active_tab_id
            .get()
            .is_some_and(|id| self.channels.borrow().contains_key(&id))
        {
            return;
        }
        let ui_vis = ui.global::<TwitchChannel>().get_chat_visible();
        if !ui_vis {
            self.animation_timer.stop();
        }
        let cur = self.current_settings().chat_visible;
        if ui_vis != cur {
            if let Some(s) = self.settings.borrow_mut().as_mut() {
                s.chat_visible = ui_vis;
            }
            self.settings_dirty.set(true);
            self.flush_settings_now();
        }
    }

    // -----------------------------------------------------------------------
    // Shared Slint image cache (one SharedPixelBuffer per unique emote/badge/thumb)
    // -----------------------------------------------------------------------

    fn get_or_request_image(
        &self,
        url: &str,
        max_w: u32,
        max_h: u32,
    ) -> Option<(Image, u32, u32)> {
        self.get_or_request_image_mode(url, max_w, max_h, ResizeMode::Fit)
    }

    fn get_or_request_image_mode(
        &self,
        url: &str,
        max_w: u32,
        max_h: u32,
        mode: ResizeMode,
    ) -> Option<(Image, u32, u32)> {
        match self.lookup_or_request_image_mode(url, max_w, max_h, mode) {
            ImageCacheState::Ready(hit) => Some(hit),
            ImageCacheState::Pending | ImageCacheState::Failed => None,
        }
    }

    fn emote_image_ready(&self, url: &str) -> bool {
        !matches!(
            self.lookup_or_request_image_mode(url, EMOTE_DIM.0, EMOTE_DIM.1, ResizeMode::Fit),
            ImageCacheState::Pending
        )
    }

    fn chat_event_emotes_ready(&self, event: &ChatEvent) -> bool {
        let ChatEvent::Message(msg) = event else {
            return true;
        };
        for frag in &msg.fragments {
            let ready = match frag {
                Fragment::Emote { id, .. } => self.emote_image_ready(&twitch_emote_url(id)),
                Fragment::ImageEmote { url, .. } => self.emote_image_ready(url),
                Fragment::Text(_) => true,
            };
            if !ready {
                return false;
            }
        }
        true
    }

    fn lookup_or_request_image_mode(
        &self,
        url: &str,
        max_w: u32,
        max_h: u32,
        mode: ResizeMode,
    ) -> ImageCacheState {
        let key = (url.to_string(), max_w, max_h, mode);
        if let Some(hit) = self.slint_images.borrow().get(&key) {
            return ImageCacheState::Ready((hit.image.clone(), hit.width, hit.height));
        }

        let lookup = {
            let loader_ref = self.image_loader.borrow();
            let Some(loader) = loader_ref.as_ref() else {
                return ImageCacheState::Failed;
            };
            loader.lookup_decoded_with_mode(url, max_w, max_h, mode)
        };
        let decoded = match lookup {
            ImageLookup::Ready(decoded) => decoded,
            ImageLookup::Failed => return ImageCacheState::Failed,
            ImageLookup::Pending => {
                let mut requested = self.requested_images.borrow_mut();
                let sizes = requested.entry(url.to_string()).or_default();
                if !sizes.contains(&(max_w, max_h, mode)) {
                    sizes.push((max_w, max_h, mode));
                }
                return ImageCacheState::Pending;
            }
        };

        let rgba = match &decoded {
            sb_twitch::DecodedImage::Static(frame) => frame,
            sb_twitch::DecodedImage::Animated(anim) => match anim.frames.first() {
                Some(frame) => frame,
                None => return ImageCacheState::Failed,
            },
        };
        if rgba.width == 0 || rgba.height == 0 {
            return ImageCacheState::Failed;
        }

        let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
            &rgba.data,
            rgba.width,
            rgba.height,
        );
        let img = Image::from_rgba8(buf);
        if mode == ResizeMode::Fit
            && (max_w, max_h) == EMOTE_DIM
            && let sb_twitch::DecodedImage::Animated(anim) = &decoded
        {
            self.animations.borrow_mut().insert(url, anim, &img);
        }
        let cached = CachedSlintImage {
            image: img.clone(),
            width: rgba.width,
            height: rgba.height,
        };
        self.slint_images.borrow_mut().insert(key, cached);
        ImageCacheState::Ready((img, rgba.width, rgba.height))
    }

    fn prune_unused_slint_images(&self) {
        let Some(active_id) = self.active_tab_id.get() else {
            self.slint_images.borrow_mut().clear();
            self.animations.borrow_mut().clear();
            self.emote_preview_cache.borrow_mut().clear();
            *self.active_emote_preview_url.borrow_mut() = None;
            return;
        };

        let mut keep: HashSet<String> = HashSet::new();
        if let Some(ch) = self.channels.borrow().get(&active_id) {
            if let Some(ref av) = ch.avatar_url {
                keep.insert(av.clone());
            }
            keep.extend(ch.rewards.points_icon().cloned());
            for line in &ch.stored_chat {
                for url in &line.image_urls {
                    keep.insert(url.clone());
                }
            }
        } else if let Some(home) = self.homes.borrow().get(&active_id) {
            let shown = home
                .wanted_streams
                .iter()
                .filter_map(|&i| home.streams().get(i));
            for card in shown.chain(home.featured()) {
                if let Some(ref url) = card.thumbnail_url {
                    keep.insert(url.clone());
                    let hi = featured_thumb_url(url, 854);
                    if let Cow::Owned(hi_url) = hi {
                        keep.insert(hi_url);
                    }
                }
                keep.extend(card.avatar_url.clone());
            }
            let categories = home
                .wanted_categories
                .iter()
                .filter_map(|&i| home.categories.get(i));
            for category in categories.chain(home.category.as_ref()) {
                keep.extend(category.box_art_url.clone());
            }
        }
        for card in &self.sidebar.borrow().cards {
            keep.extend(card.avatar_url.clone());
        }
        keep.extend(self.account_images.borrow().iter().cloned());

        self.animations.borrow_mut().retain(&keep);
        self.slint_images
            .borrow_mut()
            .retain(|(url, _, _, _), _| keep.contains(url));
    }

    // -----------------------------------------------------------------------
    // mpv creation & exact video rect placement
    // -----------------------------------------------------------------------

    fn ensure_player(
        &self,
        tab_id: i32,
        parent_hwnd: Option<isize>,
    ) -> Result<Rc<MpvPlayer>, String> {
        if let Some(existing) = self.players.borrow().get(&tab_id).cloned() {
            return Ok(existing);
        }
        let Some(hwnd) = parent_hwnd else {
            return Err("Huvudfönstret är inte redo än.".to_string());
        };
        let (bounds, clipped) = self.compute_video_bounds(hwnd).unwrap_or((
            PhysicalBounds {
                x: 0,
                y: 84,
                width: 640,
                height: 360,
            },
            0,
        ));
        let ch_muted = self.channels.borrow().get(&tab_id).is_some_and(|ch| ch.muted);
        let player = MpvPlayer::new(hwnd, bounds, self.env_muted || ch_muted, &self.mpv_opts)?;
        let post = Rc::clone(&self.post_event);
        player.set_on_overlay_action(move |action| {
            post(TwitchEvent::Overlay(tab_id, action));
        });
        // Also turns a double click into an overlay action (fullscreen).
        player.set_overlay_enabled(true);
        // A scrolled page: the new window must not show above it.
        if clipped > 0 {
            let _ = player.place(bounds, clipped);
        }
        let player = Rc::new(player);
        self.players.borrow_mut().insert(tab_id, Rc::clone(&player));
        Ok(player)
    }

    fn current_video_physical_height(&self, parent_hwnd: Option<isize>) -> u32 {
        if let Some(hwnd) = parent_hwnd
            && let Some((bounds, _)) = self.compute_video_bounds(hwnd)
            && bounds.height > 0
        {
            return bounds.height as u32;
        }
        720
    }

    /// The video window's rectangle and how many rows at its top are scrolled out of the page.
    fn compute_video_bounds(&self, parent_hwnd: isize) -> Option<(PhysicalBounds, i32)> {
        let (client_w, client_h) = window_ops::client_size(parent_hwnd);
        if client_w <= 0 || client_h <= 0 {
            return None;
        }
        if self.fullscreen_active.get() {
            let bounds = PhysicalBounds {
                x: 0,
                y: 0,
                width: client_w,
                height: client_h,
            };
            return Some((bounds, 0));
        }
        let ui = self.ui.upgrade()?;
        let scale = f64::from(ui.window().scale_factor());
        let scale = if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            1.0
        };
        let chrome_px = (f64::from(ui.get_chrome_height()) * scale).round() as i32;

        let active_is_mini = self
            .active_tab_id
            .get()
            .is_some_and(|id| self.homes.borrow().get(&id).is_some_and(|h| h.mini_player.is_some()));
        if active_is_mini {
            let th = ui.global::<TwitchHome>();
            let vx = (f64::from(th.get_mini_video_x()) * scale).round() as i32;
            let vy = (f64::from(th.get_mini_video_y()) * scale).round() as i32;
            let vw = (f64::from(th.get_mini_video_w()) * scale).round() as i32;
            let vh = (f64::from(th.get_mini_video_h()) * scale).round() as i32;
            if vw <= 1 || vh <= 1 {
                return None;
            }
            return Some(place_video(
                (client_w, client_h),
                PhysicalBounds {
                    x: vx,
                    y: chrome_px + vy,
                    width: vw,
                    height: vh,
                },
                chrome_px,
            ));
        }

        let tc = ui.global::<TwitchChannel>();
        let vx = (f64::from(tc.get_video_x()) * scale).round() as i32;
        let vy = (f64::from(tc.get_video_y()) * scale).round() as i32;
        let vw = (f64::from(tc.get_video_width()) * scale).round() as i32;
        let vh = (f64::from(tc.get_video_height()) * scale).round() as i32;
        if vw <= 1 || vh <= 1 {
            return None;
        }

        let clip_y = (f64::from(tc.get_video_clip_y()) * scale).round() as i32;
        Some(place_video(
            (client_w, client_h),
            PhysicalBounds {
                x: vx,
                y: chrome_px + vy,
                width: vw,
                height: vh,
            },
            chrome_px + clip_y,
        ))
    }

    fn sync_active_mpv_bounds(&self, parent_hwnd: Option<isize>, force: bool) {
        let Some(active_id) = self.active_tab_id.get() else {
            return;
        };
        let is_live = self
            .channels
            .borrow()
            .get(&active_id)
            .is_some_and(|c| c.status == TwitchStatus::Live)
            || self
                .homes
                .borrow()
                .get(&active_id)
                .is_some_and(|h| h.mini_player.is_some());
        let player = self.players.borrow().get(&active_id).cloned();
        let Some(player) = player else {
            return;
        };

        if !is_live {
            player.set_visible(false);
            return;
        }

        let Some(hwnd) = parent_hwnd else {
            return;
        };
        let Some((bounds, clipped)) = self.compute_video_bounds(hwnd) else {
            player.set_visible(false);
            return;
        };
        if force || self.last_mpv_bounds.get() != Some((bounds, clipped)) {
            self.last_mpv_bounds.set(Some((bounds, clipped)));
            let _ = player.place(bounds, clipped);
        }
        // Scrolled out entirely: hidden, and the sound goes on.
        player.set_visible(clipped < bounds.height);
        self.ads_follow(active_id);
    }

    // -----------------------------------------------------------------------
    // Panic-safe background worker spawns (256 KiB stack)
    // -----------------------------------------------------------------------

    fn spawn_worker(name: &str, task: impl FnOnce() + Send + 'static) {
        let _ = thread::Builder::new()
            .name(name.to_string())
            .stack_size(WORKER_STACK_SIZE)
            .spawn(move || {
                let _ = catch_unwind(AssertUnwindSafe(task));
            });
    }

    fn spawn_channel_fetch(
        &self,
        client: TwitchClient,
        tab_id: i32,
        generation: u64,
        login: String,
        is_refresh: bool,
        is_offline_check: bool,
    ) {
        let bg = self.bg_sender();
        Self::spawn_worker("sb-twitch-ch", move || {
            let result = client.channel(&login);
            bg(TwitchEvent::ChannelLoaded {
                tab_id,
                generation,
                is_refresh,
                is_offline_check,
                result,
            });
        });
    }

    fn is_chat_panel_shown(&self) -> bool {
        self.ui.upgrade().is_some_and(|ui| {
            let tc = ui.global::<TwitchChannel>();
            tc.get_chat_visible() && !tc.get_fullscreen()
        })
    }

    fn spawn_channel_about_fetch(
        &self,
        client: TwitchClient,
        tab_id: i32,
        generation: u64,
        login: String,
    ) {
        let bg = self.bg_sender();
        Self::spawn_worker("sb-twitch-about", move || {
            let result = client.channel_about(&login).map(Box::new);
            bg(TwitchEvent::ChannelAboutLoaded {
                tab_id,
                generation,
                result,
            });
        });
    }

    fn handle_channel_about_loaded(
        &self,
        tab_id: i32,
        generation: u64,
        result: Result<Box<ChannelAbout>, TwitchError>,
        parent_hwnd: Option<isize>,
    ) {
        let Ok(about) = result else {
            return;
        };
        let is_active = self.active_tab_id.get() == Some(tab_id);
        let should_pause = {
            let mut channels = self.channels.borrow_mut();
            let Some(ch) = channels.get_mut(&tab_id) else {
                return;
            };
            if ch.generation != generation {
                return;
            }
            let warn = self.is_warning_open_for(&ch.login, &about);
            ch.about = *about;
            if warn && !ch.paused {
                ch.paused = true;
                ch.warning_paused_player = true;
                true
            } else {
                false
            }
        };
        if should_pause && let Some(player) = self.players.borrow().get(&tab_id).cloned() {
            let _ = player.set_paused(true);
        }
        if is_active {
            if let Some(ui) = self.ui.upgrade() {
                let tc = ui.global::<TwitchChannel>();
                self.sync_channel_about_ui(tab_id, &tc);
                if should_pause {
                    tc.set_paused(true);
                }
            }
            if should_pause {
                self.sync_active_mpv_bounds(parent_hwnd, true);
            }
        }
    }

    fn spawn_channel_content_fetch(
        &self,
        client: TwitchClient,
        tab_id: i32,
        generation: u64,
        login: String,
    ) {
        let bg = self.bg_sender();
        Self::spawn_worker("sb-twitch-content", move || {
            let result = client.channel_content(&login).map(Box::new);
            bg(TwitchEvent::ChannelContentLoaded {
                tab_id,
                generation,
                result,
            });
        });
    }

    fn handle_channel_content_loaded(
        &self,
        tab_id: i32,
        generation: u64,
        result: Result<Box<ChannelContent>, TwitchError>,
    ) {
        let Ok(content) = result else {
            return;
        };
        let is_active = self.active_tab_id.get() == Some(tab_id);
        {
            let mut channels = self.channels.borrow_mut();
            let Some(ch) = channels.get_mut(&tab_id) else {
                return;
            };
            if ch.generation != generation {
                return;
            }
            ch.content = *content;
        }
        if is_active && let Some(ui) = self.ui.upgrade() {
            let tc = ui.global::<TwitchChannel>();
            self.sync_channel_content_ui(tab_id, &tc);
        }
    }

    fn spawn_chat_cards_fetch(
        &self,
        client: TwitchClient,
        tab_id: i32,
        generation: u64,
        login: String,
    ) {
        let bg = self.bg_sender();
        Self::spawn_worker("sb-twitch-cards", move || {
            let result = client.channel_chat_cards(&login).map(Box::new);
            bg(TwitchEvent::ChatCardsLoaded {
                tab_id,
                generation,
                result,
            });
        });
    }

    fn handle_chat_cards_loaded(
        &self,
        tab_id: i32,
        generation: u64,
        result: Result<Box<ChannelChatCards>, TwitchError>,
    ) {
        let is_active = self.active_tab_id.get() == Some(tab_id);
        let (updated, marker_added) = {
            let mut channels = self.channels.borrow_mut();
            let Some(ch) = channels.get_mut(&tab_id) else {
                return;
            };
            if ch.generation != generation {
                return;
            }
            ch.chat_cards_in_flight = false;
            match result {
                Ok(cards) => {
                    let mut added = false;
                    if let Some(pred) = &cards.prediction
                        && pred.status == "ACTIVE"
                    {
                        let key = format!("pred:{}", pred.id);
                        added |= push_stream_marker(
                            ch,
                            &key,
                            format!("Förutsägelse: {}", pred.title),
                        );
                    }
                    if let Some(poll) = &cards.poll
                        && poll.status == "ACTIVE"
                    {
                        let key = format!("poll:{}", poll.id);
                        added |=
                            push_stream_marker(ch, &key, format!("Omröstning: {}", poll.title));
                    }
                    if let Some(ht) = &cards.hype_train {
                        let key = format!("ht:{}:{}", ht.id, ht.level);
                        added |= push_stream_marker(
                            ch,
                            &key,
                            format!("Hype Train nivå {}", ht.level),
                        );
                    }
                    ch.chat_cards = *cards;
                    ch.chat_cards_fetched_at = Some(Instant::now());
                    (true, added)
                }
                Err(_) => (false, false),
            }
        };
        if updated && is_active {
            self.sync_chat_cards_ui(tab_id);
            if marker_added {
                self.sync_overlay(tab_id);
            }
        }
    }

    fn sync_chat_cards_ui(&self, tab_id: i32) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let now = Instant::now();
        let now_unix = now_unix_secs();
        let rows = {
            let channels = self.channels.borrow();
            let Some(ch) = channels.get(&tab_id) else {
                return;
            };
            build_chat_header_cards(
                &ch.chat_cards,
                &ch.dismissed_cards,
                ch.chat_cards_fetched_at,
                now,
                now_unix,
            )
        };
        let tc = ui.global::<TwitchChannel>();
        tc.set_chat_cards(ModelRc::from(Rc::new(VecModel::from(rows))));
    }

    fn spawn_playback_fetch(
        &self,
        client: TwitchClient,
        tab_id: i32,
        generation: u64,
        login: String,
        is_retry: bool,
    ) {
        let bg = self.bg_sender();
        Self::spawn_worker("sb-twitch-hls", move || {
            // libmpv loads alongside the request, so the player is created without that wait.
            let library = thread::spawn(preload_library);
            let result = client.playback(&login);
            let _ = library.join();
            bg(TwitchEvent::PlaybackLoaded {
                tab_id,
                generation,
                is_retry,
                result,
            });
        });
    }

    fn spawn_badges_and_emotes_fetch(
        &self,
        client: TwitchClient,
        tab_id: i32,
        generation: u64,
        login: String,
        channel_id: String,
    ) {
        let bg1 = self.bg_sender();
        let client1 = client.clone();
        Self::spawn_worker("sb-twitch-bdg", move || {
            let result = client1.badges(&login);
            bg1(TwitchEvent::BadgesLoaded {
                tab_id,
                generation,
                result,
            });
        });

        let bg2 = self.bg_sender();
        Self::spawn_worker("sb-twitch-emo", move || {
            let emotes = client.third_party_emotes(&channel_id);
            bg2(TwitchEvent::EmotesLoaded {
                tab_id,
                generation,
                emotes,
            });
        });
    }

    fn spawn_home_fetch(
        &self,
        client: TwitchClient,
        tab_id: i32,
        generation: u64,
        route: TwitchRoute,
        limit: u32,
    ) {
        let bg = self.bg_sender();
        Self::spawn_worker("sb-twitch-home", move || {
            let data = Box::new(fetch_home(&client, &route, limit));
            bg(TwitchEvent::HomeLoaded {
                tab_id,
                generation,
                data,
            });
        });
    }

    // -----------------------------------------------------------------------
    // For the account (twitch_account.rs)
    // -----------------------------------------------------------------------

    pub fn account_view(&self) -> AccountView {
        let Some(tab_id) = self.active_tab_id.get() else {
            return AccountView::None;
        };
        if let Some(ch) = self.channels.borrow().get(&tab_id) {
            return AccountView::Channel {
                tab_id,
                channel_id: ch.channel_id.clone(),
            };
        }
        match self.homes.borrow().get(&tab_id) {
            Some(home) if home.route == TwitchRoute::Following => {
                AccountView::Following { fed: home.fed }
            }
            Some(_) => AccountView::Home,
            None => AccountView::None,
        }
    }

    /// Gives the visible Following page the followed channels that are live.
    pub fn feed_following(
        &self,
        cards: &[StreamCard],
        loading: bool,
        message: &str,
        version: u64,
    ) {
        let Some(tab_id) = self.active_tab_id.get() else {
            return;
        };
        {
            let mut homes = self.homes.borrow_mut();
            let Some(home) = homes.get_mut(&tab_id) else {
                return;
            };
            if home.route != TwitchRoute::Following {
                return;
            }
            home.fed = version;
            home.cards = cards.to_vec();
            home.loading = loading;
            home.message = message.to_string();
        }
        self.sync_active_home_ui(tab_id, false);
        self.prune_unused_slint_images();
    }

    /// Updates the viewer's follow age for all open tabs showing `channel_id`
    /// and refreshes the active channel's chat modes row if affected.
    pub fn set_channel_follow_age(&self, channel_id: &str, age: FollowAge) {
        let active_id = self.active_tab_id.get();
        let mut active_modes = None;
        {
            let mut channels = self.channels.borrow_mut();
            for (&tab_id, ch) in channels.iter_mut() {
                if ch.channel_id == channel_id && ch.follow_age != age {
                    ch.follow_age = age;
                    let modes = formatted_modes_now(ch);
                    if active_id == Some(tab_id) {
                        active_modes = Some(modes);
                    }
                }
            }
        }
        if let Some(modes) = active_modes
            && let Some(ui) = self.ui.upgrade()
        {
            ui.global::<TwitchChannel>()
                .set_chat_modes(SharedString::from(modes.as_str()));
        }
    }

    /// Resets the viewer's follow age across all open channel tabs (e.g. on login or logout).
    pub fn set_all_channels_follow_age(&self, age: FollowAge) {
        let active_id = self.active_tab_id.get();
        let mut active_modes = None;
        {
            let mut channels = self.channels.borrow_mut();
            for (&tab_id, ch) in channels.iter_mut() {
                if ch.follow_age != age {
                    ch.follow_age = age;
                    let modes = formatted_modes_now(ch);
                    if active_id == Some(tab_id) {
                        active_modes = Some(modes);
                    }
                }
            }
        }
        if let Some(modes) = active_modes
            && let Some(ui) = self.ui.upgrade()
        {
            ui.global::<TwitchChannel>()
                .set_chat_modes(SharedString::from(modes.as_str()));
        }
    }

    /// Name and text of a chat message, for the reply bar.
    pub fn reply_preview(&self, tab_id: i32, message_id: &str) -> Option<(String, String)> {
        if message_id.is_empty() {
            return None;
        }
        let channels = self.channels.borrow();
        let line = channels
            .get(&tab_id)?
            .stored_chat
            .iter()
            .rev()
            .find(|line| line.msg.id == message_id && !line.deleted)?;
        let text = line
            .msg
            .fragments
            .iter()
            .map(|f| match f {
                Fragment::Text(text) => text.as_str(),
                Fragment::Emote { name, .. } | Fragment::ImageEmote { name, .. } => name.as_str(),
            })
            .collect::<Vec<_>>()
            .join("");
        Some((line.msg.display_name.clone(), text))
    }

    /// The id of the message `back` places from the end of the chat (test automation).
    pub fn recent_message_id(&self, tab_id: i32, back: usize) -> Option<String> {
        let channels = self.channels.borrow();
        let mut ids = channels
            .get(&tab_id)?
            .stored_chat
            .iter()
            .rev()
            .filter(|line| !line.msg.id.is_empty());
        ids.nth(back).map(|line| line.msg.id.clone())
    }

    pub fn third_party_emotes(&self, tab_id: i32) -> EmoteMap {
        self.channels
            .borrow()
            .get(&tab_id)
            .map(|ch| ch.emotes.clone())
            .unwrap_or_default()
    }

    /// An image for the account's models, or `None` while it is being fetched.
    pub fn account_image(&self, url: &str, dim: (u32, u32)) -> Option<Image> {
        self.get_or_request_image(url, dim.0, dim.1)
            .map(|(image, _, _)| image)
    }

    /// Circular 30px-logical avatar scaled to exact physical pixels for sidebar/nav account avatars.
    pub fn sidebar_avatar_image(&self, url: &str) -> Option<Image> {
        let (w, h) = self.avatar_size(SIDEBAR_AVATAR);
        self.get_or_request_image_mode(url, w, h, ResizeMode::Circle)
            .map(|(image, _, _)| image)
    }

    pub fn set_account_images(&self, urls: HashSet<String>) {
        *self.account_images.borrow_mut() = urls;
    }

    pub fn set_account_image_sink(&self, sink: Box<dyn Fn()>) {
        *self.account_image_sink.borrow_mut() = Some(sink);
    }

    pub fn drop_unused_images(&self) {
        self.prune_unused_slint_images();
    }
}

/// The requests a browse page needs; two run side by side.
fn fetch_home(client: &TwitchClient, route: &TwitchRoute, limit: u32) -> HomeData {
    let mut data = HomeData::default();
    match route {
        TwitchRoute::Home => thread::scope(|scope| {
            let categories = thread::Builder::new()
                .stack_size(WORKER_STACK_SIZE)
                .spawn_scoped(scope, || client.top_categories(HOME_CATEGORIES));
            data.streams = Some(client.top_streams(limit));
            data.categories = categories.ok().and_then(|t| t.join().ok());
        }),
        TwitchRoute::Categories => {
            data.categories = Some(client.top_categories(BROWSE_CATEGORIES));
        }
        TwitchRoute::AllChannels => data.streams = Some(client.top_streams(limit)),
        TwitchRoute::Category(slug) => thread::scope(|scope| {
            let category = thread::Builder::new()
                .stack_size(WORKER_STACK_SIZE)
                .spawn_scoped(scope, || client.category(slug));
            data.streams = Some(client.category_streams(slug, limit));
            data.category = category.ok().and_then(|t| t.join().ok());
        }),
        TwitchRoute::Search(term) => match client.search_grouped(term, limit) {
            Ok(grouped) => {
                data.streams = Some(Ok(grouped.channels));
                data.categories = Some(Ok(grouped.categories));
                data.videos = Some(grouped.videos);
            }
            Err(err) => {
                data.streams = Some(Err(err));
            }
        },
        TwitchRoute::Following | TwitchRoute::Channel(_) => {}
    }
    data
}

fn filter_and_sort_streams(
    cards: &[StreamCard],
    filter: &str,
    tag: &str,
    sort: i32,
) -> Vec<StreamCard> {
    let q = filter.trim().to_ascii_lowercase();
    let tag_lower = tag.trim().to_ascii_lowercase();
    let mut out: Vec<StreamCard> = cards
        .iter()
        .filter(|c| {
            let matches_q = q.is_empty()
                || c.title.to_ascii_lowercase().contains(&q)
                || c.display_name.to_ascii_lowercase().contains(&q)
                || c.login.to_ascii_lowercase().contains(&q)
                || c.game.to_ascii_lowercase().contains(&q)
                || localize_category_sv(&c.game).to_ascii_lowercase().contains(&q)
                || c.tags.iter().any(|t| t.to_ascii_lowercase().contains(&q));
            let matches_tag = tag_lower.is_empty()
                || c.tags.iter().any(|t| t.to_ascii_lowercase() == tag_lower);
            matches_q && matches_tag
        })
        .cloned()
        .collect();
    match sort {
        1 => out.sort_by_key(|c| c.viewers),
        2 => out.sort_by(|a, b| {
            a.display_name
                .to_ascii_lowercase()
                .cmp(&b.display_name.to_ascii_lowercase())
        }),
        _ => out.sort_by_key(|a| std::cmp::Reverse(a.viewers)),
    }
    out
}

fn filter_and_sort_categories(
    categories: &[Category],
    filter: &str,
    tag: &str,
    sort: i32,
) -> Vec<Category> {
    let q = filter.trim().to_ascii_lowercase();
    let tag_lower = tag.trim().to_ascii_lowercase();
    let mut out: Vec<Category> = categories
        .iter()
        .filter(|c| {
            let matches_q = q.is_empty()
                || c.name.to_ascii_lowercase().contains(&q)
                || localize_category_sv(&c.name).to_ascii_lowercase().contains(&q)
                || c.slug.contains(&q)
                || c.tags.iter().any(|t| t.to_ascii_lowercase().contains(&q));
            let matches_tag = tag_lower.is_empty()
                || c.tags.iter().any(|t| t.to_ascii_lowercase() == tag_lower);
            matches_q && matches_tag
        })
        .cloned()
        .collect();
    match sort {
        1 => out.sort_by_key(|c| c.viewers),
        2 => out.sort_by(|a, b| {
            a.name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
        }),
        _ => out.sort_by_key(|a| std::cmp::Reverse(a.viewers)),
    }
    out
}

fn collect_top_tags<'a>(tags: impl Iterator<Item = &'a String>) -> Vec<String> {
    let mut counts: HashMap<String, (usize, String)> = HashMap::new();
    for t in tags {
        let trimmed = t.trim();
        if trimmed.is_empty() {
            continue;
        }
        let key = trimmed.to_ascii_lowercase();
        let entry = counts.entry(key).or_insert_with(|| (0, trimmed.to_string()));
        entry.0 += 1;
    }
    let mut ranked: Vec<(usize, String)> = counts.into_values().collect();
    ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    ranked.into_iter().take(10).map(|(_, t)| t).collect()
}

/// Whether a message has anything to show after the name.
fn has_body(fragments: &[Fragment]) -> bool {
    fragments.iter().any(|f| match f {
        Fragment::Text(text) => !text.trim().is_empty(),
        Fragment::Emote { .. } | Fragment::ImageEmote { .. } => true,
    })
}

fn normalize_script_irc_line(raw: &str) -> String {
    if let Some(after_at) = raw.strip_prefix('@')
        && let Some((tags, rest)) = after_at.split_once(' ')
    {
        return format!("@{} {rest}", tags.replace('|', ";"));
    }
    raw.to_string()
}

fn plain_chat_token(text: &str) -> ChatToken {
    ChatToken {
        kind: ChatTokenKind::Text,
        text: SharedString::from(text),
        image: Image::default(),
        width: 0.0,
        height: 0.0,
        url: SharedString::default(),
        source: SharedString::default(),
    }
}

fn fallback_badge_title(set: &str) -> String {
    match set {
        "broadcaster" => "Sändare".to_string(),
        "moderator" => "Moderator".to_string(),
        "vip" => "VIP".to_string(),
        "subscriber" => "Prenumerant".to_string(),
        "founder" => "Grundare".to_string(),
        "premium" => "Prime Gaming".to_string(),
        "turbo" => "Twitch Turbo".to_string(),
        "staff" => "Twitch-personal".to_string(),
        "partner" => "Verifierad".to_string(),
        "sub-gifter" => "Prenumerationsgivare".to_string(),
        "bits" => "Bits".to_string(),
        other => other.replace(['-', '_'], " "),
    }
}

fn localize_badge_title_sv(set: &str, raw_title: Option<&str>) -> String {
    match set {
        "broadcaster" | "moderator" | "vip" | "partner" | "premium" | "turbo" | "staff" => {
            fallback_badge_title(set)
        }
        _ => raw_title
            .filter(|t| !t.trim().is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| fallback_badge_title(set)),
    }
}

fn chatter_role_rank(badges: &[(String, String)]) -> u8 {
    let mut rank = 3u8;
    for (set, _) in badges {
        let r = match set.as_str() {
            "broadcaster" => 0,
            "moderator" => 1,
            "vip" => 2,
            _ => 3,
        };
        rank = rank.min(r);
    }
    rank
}

fn group_chatters_by_role(chatters: &HashMap<String, (String, u8)>) -> Vec<(&'static str, Vec<String>)> {
    let mut buckets: [Vec<String>; 4] = Default::default();
    for (name, role) in chatters.values() {
        let idx = (*role as usize).min(3);
        buckets[idx].push(name.clone());
    }
    let labels = ["Sändare", "Moderatorer", "VIP", "Användare"];
    let mut out = Vec::new();
    for (idx, mut users) in buckets.into_iter().enumerate() {
        if users.is_empty() {
            continue;
        }
        users.sort_unstable_by_key(|a| a.to_ascii_lowercase());
        out.push((labels[idx], users));
    }
    out
}

fn build_top_leaders(
    leaders: &HashMap<String, (String, u64)>,
    is_gifts: bool,
) -> Vec<ChatLeaderboardEntry> {
    let mut items: Vec<(&str, &str, u64)> = leaders
        .iter()
        .map(|(login, (name, score))| (login.as_str(), name.as_str(), *score))
        .collect();
    items.sort_unstable_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(b.0)));
    items
        .into_iter()
        .take(3)
        .enumerate()
        .map(|(idx, (login, name, score))| {
            let label = if is_gifts {
                if score == 1 {
                    "1 gåva".to_string()
                } else {
                    format!("{score} gåvor")
                }
            } else {
                format!("{} Bits", format_short_sv(score))
            };
            ChatLeaderboardEntry {
                rank: (idx + 1) as i32,
                login: SharedString::from(login),
                name: SharedString::from(name),
                score: SharedString::from(label.as_str()),
            }
        })
        .collect()
}

fn message_mentions_user(fragments: &[Fragment], user_name: &str) -> bool {
    let target = user_name.trim();
    if target.is_empty() {
        return false;
    }
    for frag in fragments {
        if let Fragment::Text(text) = frag {
            for word in text.split_whitespace() {
                if let Some(rest) = word.strip_prefix('@') {
                    let clean = rest.trim_end_matches([',', '.', '!', '?', ':', ';']);
                    if clean.eq_ignore_ascii_case(target) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn chat_message_plain_text(msg: &ChatMessage) -> String {
    let mut out = String::new();
    for frag in &msg.fragments {
        match frag {
            Fragment::Text(t) => out.push_str(t),
            Fragment::Emote { name, .. } | Fragment::ImageEmote { name, .. } => out.push_str(name),
        }
    }
    out.trim().to_string()
}

fn matches_chat_filter(stored: &StoredChatLine, filter_words: &str) -> bool {
    if stored.is_notice || stored.msg.system_text.is_some() || stored.deleted {
        return false;
    }
    let raw = filter_words.trim();
    if raw.is_empty() {
        return false;
    }
    let body = chat_message_plain_text(&stored.msg).to_lowercase();
    let author = stored.msg.login.to_lowercase();
    raw.split(',')
        .map(|w| w.trim().to_lowercase())
        .filter(|w| !w.is_empty())
        .any(|needle| body.contains(&needle) || author == needle)
}

fn trailing_completion_token(input: &str) -> Option<(char, &str)> {
    let word = input.rsplit_once(char::is_whitespace).map_or(input, |(_, w)| w);
    let mut chars = word.chars();
    let sigil = chars.next()?;
    if sigil != '@' && sigil != ':' {
        return None;
    }
    let query = chars.as_str();
    if query.is_empty() {
        return None;
    }
    Some((sigil, query))
}

fn compute_chat_suggestions(
    input: &str,
    chatters: &HashMap<String, (String, u8)>,
    emotes: &EmoteMap,
) -> Vec<ChatSuggestion> {
    let Some((sigil, query)) = trailing_completion_token(input) else {
        return Vec::new();
    };
    let q = query.to_lowercase();
    let mut out = Vec::new();
    if sigil == '@' {
        let mut matches: Vec<(&str, &str)> = chatters
            .iter()
            .filter(|(login, (disp, _))| {
                login.to_lowercase().starts_with(&q) || disp.to_lowercase().starts_with(&q)
            })
            .map(|(login, (disp, _))| (login.as_str(), disp.as_str()))
            .collect();
        matches.sort_unstable_by_key(|(login, _)| login.to_lowercase());
        for (login, disp) in matches.into_iter().take(6) {
            out.push(ChatSuggestion {
                label: SharedString::from(disp),
                insert: SharedString::from(format!("@{login} ").as_str()),
                detail: SharedString::from("Användare"),
            });
        }
    } else {
        let mut matches: Vec<&str> = emotes
            .iter()
            .map(|(name, _)| name)
            .filter(|name| name.to_lowercase().starts_with(&q))
            .collect();
        matches.sort_unstable_by_key(|n| n.to_lowercase());
        for name in matches.into_iter().take(6) {
            out.push(ChatSuggestion {
                label: SharedString::from(name),
                insert: SharedString::from(format!("{name} ").as_str()),
                detail: SharedString::from("Emote"),
            });
        }
    }
    out
}

fn apply_suggestion_to_input(current: &str, insert: &str) -> String {
    match current.rsplit_once(char::is_whitespace) {
        Some((head, _)) => format!("{head} {insert}"),
        None => insert.to_string(),
    }
}

enum ChatBatchOp {
    StatusOnly,
    ModesOnly,
    StatusAndModes,
    Appended { trimmed: usize },
    Deleted,
}

enum ImageCacheState {
    Ready((Image, u32, u32)),
    Pending,
    Failed,
}

/// Counts how many leading queued chat events may be flushed while preserving FIFO order.
/// Releases everything once the queue exceeds `max_queue`, and releases any event that has
/// waited at least `max_wait` or has all of its emotes ready/failed.
fn pending_release_count<F>(
    entries: &VecDeque<PendingChatEvent>,
    now: Instant,
    max_wait: Duration,
    max_queue: usize,
    mut is_ready: F,
) -> usize
where
    F: FnMut(&ChatEvent) -> bool,
{
    if entries.len() > max_queue {
        return entries.len();
    }
    let mut count = 0usize;
    for entry in entries {
        let non_message = !matches!(entry.event, ChatEvent::Message(_));
        let timed_out = now.saturating_duration_since(entry.arrived) >= max_wait;
        if non_message || timed_out || is_ready(&entry.event) {
            count += 1;
        } else {
            break;
        }
    }
    count
}

fn announcement_gradient_colors(color: AnnouncementColor) -> (Color, Color) {
    match color {
        AnnouncementColor::Primary => (
            Color::from_rgb_u8(0xde, 0xde, 0xe3),
            Color::from_rgb_u8(0xad, 0xad, 0xb8),
        ),
        AnnouncementColor::Blue => (
            Color::from_rgb_u8(0x00, 0xd6, 0xd6),
            Color::from_rgb_u8(0x91, 0x46, 0xff),
        ),
        AnnouncementColor::Green => (
            Color::from_rgb_u8(0x00, 0xdb, 0x84),
            Color::from_rgb_u8(0x57, 0xbe, 0xe6),
        ),
        AnnouncementColor::Orange => (
            Color::from_rgb_u8(0xff, 0xb3, 0x1a),
            Color::from_rgb_u8(0xe0, 0xe0, 0x00),
        ),
        AnnouncementColor::Purple => (
            Color::from_rgb_u8(0x91, 0x46, 0xff),
            Color::from_rgb_u8(0xff, 0x75, 0xe6),
        ),
    }
}

fn now_unix_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn formatted_modes_at(ch: &mut ChannelTabState, now: i64) -> String {
    ch.followers_only_expires_at = ch.room_state.followers_only_expires_at(ch.follow_age, now);
    ch.room_state.format_modes_sv_for(ch.follow_age, now)
}

fn formatted_modes_now(ch: &mut ChannelTabState) -> String {
    formatted_modes_at(ch, now_unix_secs())
}

fn localize_content_label_sv(label: &ContentLabel) -> String {
    match label.id.as_str() {
        "ViolentGraphic" => "Våldsamt och grafiskt innehåll".to_string(),
        "MatureGame" => "Spel för vuxen publik".to_string(),
        "ProfanityVulgarity" => "Grovt språk och svordomar".to_string(),
        "SexualThemes" => "Sexuella teman".to_string(),
        "DrugsIntoxication" => "Droger, berusning eller tobak".to_string(),
        "Gambling" => "Hasardspel".to_string(),
        "DebatedSocialIssuesAndPolitics" => "Politik och känsliga samhällsfrågor".to_string(),
        _ if !label.name.is_empty() => label.name.clone(),
        _ => label.id.clone(),
    }
}

fn format_duration_hms(secs: u64) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

fn format_date_short(iso: &str) -> String {
    let s = iso.trim();
    if s.len() >= 10
        && s.as_bytes()[4] == b'-'
        && s.as_bytes()[7] == b'-'
        && s[..4].bytes().all(|b| b.is_ascii_digit())
        && s[5..7].bytes().all(|b| b.is_ascii_digit())
        && s[8..10].bytes().all(|b| b.is_ascii_digit())
    {
        s[..10].to_string()
    } else {
        String::new()
    }
}

fn format_hm_utc(iso: &str) -> Option<&str> {
    let s = iso.trim();
    let t_idx = s.find('T')?;
    let hm = s.get(t_idx + 1..t_idx + 6)?;
    if hm.as_bytes()[2] == b':'
        && hm[..2].bytes().all(|b| b.is_ascii_digit())
        && hm[3..5].bytes().all(|b| b.is_ascii_digit())
    {
        Some(hm)
    } else {
        None
    }
}

fn format_schedule_time_sv(start_at: &str, end_at: &str) -> String {
    let date = format_date_short(start_at);
    let start_hm = format_hm_utc(start_at);
    let end_hm = format_hm_utc(end_at);
    match (date.is_empty(), start_hm, end_hm) {
        (false, Some(s), Some(e)) => format!("{date} · {s}–{e} UTC"),
        (false, Some(s), None) => format!("{date} · {s} UTC"),
        (false, None, _) => date,
        _ => start_at.trim().to_string(),
    }
}

fn push_stream_marker(ch: &mut ChannelTabState, key: &str, label: String) -> bool {
    if !ch.seen_marker_events.insert(key.to_string()) {
        return false;
    }
    let clean: String = label.trim().chars().take(64).collect();
    if clean.is_empty() {
        return false;
    }
    ch.stream_markers.push((Instant::now(), clean));
    if ch.stream_markers.len() > MAX_STREAM_MARKERS {
        ch.stream_markers.remove(0);
    }
    true
}

#[cfg(test)]
fn build_overlay_markers(events: &[(Instant, String)]) -> Vec<StreamMarker> {
    if events.is_empty() {
        return Vec::new();
    }
    if events.len() == 1 {
        return vec![StreamMarker {
            label: events[0].1.clone(),
            position: 0.95,
        }];
    }
    let first = events[0].0;
    let last = events[events.len() - 1].0;
    let total_secs = last.saturating_duration_since(first).as_secs_f32();
    let count = events.len();
    events
        .iter()
        .enumerate()
        .map(|(i, (t, label))| {
            let frac = if total_secs >= 1.0 {
                t.saturating_duration_since(first).as_secs_f32() / total_secs
            } else {
                i as f32 / (count - 1) as f32
            };
            StreamMarker {
                label: label.clone(),
                position: (0.08 + frac * 0.87).clamp(0.08, 0.95),
            }
        })
        .collect()
}

fn sanitize_twitch_action_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.len() > 2000
        || !trimmed.starts_with("https://")
        || trimmed
            .chars()
            .any(|c| c.is_ascii_control() || c.is_whitespace())
    {
        return None;
    }
    Some(trimmed.to_string())
}

fn apply_viewer_delta(ch: &mut ChannelTabState, was_live: bool, new_viewers: u64) {
    let old = ch.viewers;
    if was_live && old > 0 && new_viewers != old {
        ch.prev_viewers_text = format_viewers_sv(old);
        ch.viewers_dir = if new_viewers > old { 1 } else { -1 };
        ch.viewers_seq = ch.viewers_seq.wrapping_add(1);
    } else if !was_live {
        ch.prev_viewers_text.clear();
        ch.viewers_dir = 0;
    }
    ch.viewers = new_viewers;
}

fn format_countdown_sv(remaining_secs: u64) -> String {
    let mins = remaining_secs / 60;
    let secs = remaining_secs % 60;
    format!("{mins}:{secs:02}")
}

fn prediction_outcome_color(color: &str) -> Color {
    match color {
        "BLUE" => Color::from_rgb_u8(0x38, 0x7a, 0xff),
        "PINK" => Color::from_rgb_u8(0xf5, 0x00, 0x9b),
        _ => Color::from_rgb_u8(0xa9, 0x70, 0xff),
    }
}

/// Builds the header cards above Twitch chat in strict order:
/// Pinned (0) -> Prediction (1) -> Poll (2) -> Hype Train (3) -> Raid (4).
fn build_chat_header_cards(
    cards: &ChannelChatCards,
    dismissed: &HashSet<String>,
    fetched_at: Option<Instant>,
    now: Instant,
    now_unix: i64,
) -> Vec<ChatHeaderCard> {
    let mut out = Vec::new();
    let elapsed_ms = fetched_at
        .map(|t| now.saturating_duration_since(t).as_millis() as u64)
        .unwrap_or(0);

    // 0: Pinned message
    if let Some(pin) = &cards.pinned {
        let id = format!("pin:{}", pin.id);
        if !dismissed.contains(&id) {
            let badge = if pin.pinned_by.is_empty() {
                "Fäst meddelande".to_string()
            } else {
                format!("Fäst av {}", pin.pinned_by)
            };
            let [r, g, b] = pin.sender_color.unwrap_or([0xa9, 0x70, 0xff]);
            out.push(ChatHeaderCard {
                id: SharedString::from(id.as_str()),
                kind: 0,
                badge: SharedString::from(badge.as_str()),
                title: SharedString::default(),
                subtitle: SharedString::default(),
                sender: SharedString::from(pin.sender_name.as_str()),
                sender_color: Color::from_rgb_u8(r, g, b),
                body: SharedString::from(pin.text.as_str()),
                progress: 0.0,
                target_login: SharedString::default(),
                options: ModelRc::default(),
            });
        }
    }

    // 1: Prediction
    if let Some(pred) = &cards.prediction {
        let id = format!("pred:{}", pred.id);
        if !dismissed.contains(&id) {
            let total_points: u64 = pred.outcomes.iter().map(|o| o.points).sum();
            let total_users: u64 = pred.outcomes.iter().map(|o| o.users).sum();
            let subtitle = match pred.status.as_str() {
                "ACTIVE" => {
                    if let Some(created) = parse_rfc3339_utc_secs(&pred.created_at) {
                        let end = created.saturating_add(i64::from(pred.window_secs));
                        let rem = end.saturating_sub(now_unix).max(0) as u64;
                        format_countdown_sv(rem)
                    } else if total_users > 0 {
                        format!("{} deltagare", format_short_sv(total_users))
                    } else {
                        String::new()
                    }
                }
                "LOCKED" => "Låst".to_string(),
                "RESOLVED" => "Avgjord".to_string(),
                "CANCELED" => "Avbruten".to_string(),
                _ => String::new(),
            };
            let options: Vec<ChatCardOption> = pred
                .outcomes
                .iter()
                .map(|o| {
                    let frac = if total_points > 0 {
                        (o.points as f32 / total_points as f32).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    let pct = (frac * 100.0).round() as u32;
                    let meta = if o.points > 0 {
                        format!("{}% · {}", pct, format_short_sv(o.points))
                    } else {
                        format!("{}%", pct)
                    };
                    ChatCardOption {
                        title: SharedString::from(o.title.as_str()),
                        meta: SharedString::from(meta.as_str()),
                        percent: frac,
                        accent: prediction_outcome_color(&o.color),
                    }
                })
                .collect();
            out.push(ChatHeaderCard {
                id: SharedString::from(id.as_str()),
                kind: 1,
                badge: SharedString::from("Förutsägelse"),
                title: SharedString::from(pred.title.as_str()),
                subtitle: SharedString::from(subtitle.as_str()),
                sender: SharedString::default(),
                sender_color: Color::from_rgb_u8(0, 0, 0),
                body: SharedString::default(),
                progress: 0.0,
                target_login: SharedString::default(),
                options: ModelRc::from(Rc::new(VecModel::from(options))),
            });
        }
    }

    // 2: Poll
    if let Some(poll) = &cards.poll {
        let id = format!("poll:{}", poll.id);
        if !dismissed.contains(&id) {
            let total_votes: u64 = poll.choices.iter().map(|c| c.votes).sum();
            let subtitle = if poll.status == "ACTIVE" {
                let rem_ms = poll.remaining_ms.saturating_sub(elapsed_ms);
                format_countdown_sv(rem_ms.div_ceil(1000))
            } else {
                format!("Avslutad · {} röster", format_short_sv(total_votes))
            };
            let poll_accent = Color::from_rgb_u8(0x91, 0x47, 0xff);
            let options: Vec<ChatCardOption> = poll
                .choices
                .iter()
                .map(|c| {
                    let frac = if total_votes > 0 {
                        (c.votes as f32 / total_votes as f32).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    let pct = (frac * 100.0).round() as u32;
                    let meta = format!("{}% · {}", pct, format_short_sv(c.votes));
                    ChatCardOption {
                        title: SharedString::from(c.title.as_str()),
                        meta: SharedString::from(meta.as_str()),
                        percent: frac,
                        accent: poll_accent,
                    }
                })
                .collect();
            out.push(ChatHeaderCard {
                id: SharedString::from(id.as_str()),
                kind: 2,
                badge: SharedString::from("Omröstning"),
                title: SharedString::from(poll.title.as_str()),
                subtitle: SharedString::from(subtitle.as_str()),
                sender: SharedString::default(),
                sender_color: Color::from_rgb_u8(0, 0, 0),
                body: SharedString::default(),
                progress: 0.0,
                target_login: SharedString::default(),
                options: ModelRc::from(Rc::new(VecModel::from(options))),
            });
        }
    }

    // 3: Hype Train
    if let Some(ht) = &cards.hype_train {
        let id = format!("hype:{}", ht.id);
        if !dismissed.contains(&id) {
            let progress = if ht.goal > 0 {
                (ht.progression as f32 / ht.goal as f32).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let pct = (progress * 100.0).round() as u32;
            let subtitle = parse_rfc3339_utc_secs(&ht.expires_at)
                .map(|exp| format_countdown_sv(exp.saturating_sub(now_unix).max(0) as u64))
                .unwrap_or_default();
            let title = if ht.goal > 0 {
                format!("{pct}% · Totalt {}", format_short_sv(ht.total))
            } else {
                format!("Totalt {}", format_short_sv(ht.total))
            };
            out.push(ChatHeaderCard {
                id: SharedString::from(id.as_str()),
                kind: 3,
                badge: SharedString::from(format!("Hype Train · Nivå {}", ht.level).as_str()),
                title: SharedString::from(title.as_str()),
                subtitle: SharedString::from(subtitle.as_str()),
                sender: SharedString::default(),
                sender_color: Color::from_rgb_u8(0, 0, 0),
                body: SharedString::default(),
                progress,
                target_login: SharedString::default(),
                options: ModelRc::default(),
            });
        }
    }

    // 4: Raid
    if let Some(raid) = &cards.raid {
        let id = format!("raid:{}", raid.id);
        if !dismissed.contains(&id) {
            let title = if raid.viewer_count > 0 {
                format!(
                    "Raidar {} ({} tittare)",
                    raid.target_name,
                    format_short_sv(raid.viewer_count)
                )
            } else {
                format!("Raidar {}", raid.target_name)
            };
            out.push(ChatHeaderCard {
                id: SharedString::from(id.as_str()),
                kind: 4,
                badge: SharedString::from("Raid"),
                title: SharedString::from(title.as_str()),
                subtitle: SharedString::default(),
                sender: SharedString::default(),
                sender_color: Color::from_rgb_u8(0, 0, 0),
                body: SharedString::default(),
                progress: 0.0,
                target_login: SharedString::from(raid.target_login.as_str()),
                options: ModelRc::default(),
            });
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_physical_image_sizes_at_100_125_150_percent() {
        for (scale, exp_tab, exp_side, exp_card, exp_ch) in [
            (1.0f32, 16u32, 30u32, 40u32, 64u32),
            (1.25f32, 20, 38, 50, 80),
            (1.5f32, 24, 45, 60, 96),
        ] {
            assert_eq!(exact_physical_size((TAB_AVATAR, TAB_AVATAR), scale), (exp_tab, exp_tab));
            assert_eq!(exact_physical_size((SIDEBAR_AVATAR, SIDEBAR_AVATAR), scale), (exp_side, exp_side));
            assert_eq!(exact_physical_size((CARD_AVATAR, CARD_AVATAR), scale), (exp_card, exp_card));
            assert_eq!(exact_physical_size((CHANNEL_AVATAR, CHANNEL_AVATAR), scale), (exp_ch, exp_ch));
        }
        assert_eq!(
            featured_thumb_url("https://static-cdn.jtvnw.net/previews-ttv/live_user_a-640x360.jpg", 540),
            "https://static-cdn.jtvnw.net/previews-ttv/live_user_a-640x360.jpg"
        );
        assert_eq!(
            featured_thumb_url("https://static-cdn.jtvnw.net/previews-ttv/live_user_a-640x360.jpg", 810),
            "https://static-cdn.jtvnw.net/previews-ttv/live_user_a-854x480.jpg"
        );
    }

    #[test]
    fn scrolled_video_keeps_its_size_and_loses_rows_at_the_top() {
        let video = |y| PhysicalBounds {
            x: 240,
            y,
            width: 1000,
            height: 562,
        };
        let client = (1600, 900);
        // Not scrolled, partly, entirely and far past.
        assert_eq!(place_video(client, video(134), 134), (video(134), 0));
        assert_eq!(place_video(client, video(-16), 134), (video(-16), 150));
        assert_eq!(place_video(client, video(-428), 134), (video(-428), 562));
        assert_eq!(place_video(client, video(-900), 134).1, 562);
        // A window too small for the video caps it the same at every position.
        let small = (1600, 400);
        assert_eq!(place_video(small, video(134), 134).0.height, 266);
        assert_eq!(place_video(small, video(34), 134).0.height, 266);
        assert_eq!(place_video(small, video(34), 134).1, 100);
    }

    #[test]
    fn hidden_video_stops_only_when_unheard_for_a_while() {
        let start = Instant::now();
        let grace = Some(HIDDEN_VIDEO_GRACE);
        let later = start + HIDDEN_VIDEO_GRACE;
        assert!(!hidden_video_expired(None, true, grace, later));
        assert!(!hidden_video_expired(Some(start), false, grace, later));
        assert!(!hidden_video_expired(Some(start), true, grace, start));
        assert!(hidden_video_expired(Some(start), true, grace, later));
        // "Aldrig" (`None`) never disables background video decoding.
        assert!(!hidden_video_expired(
            Some(start),
            true,
            None,
            start + Duration::from_secs(24 * 3600)
        ));
        // Custom 5 minute timeout.
        let five_min = Some(Duration::from_secs(5 * 60));
        assert!(!hidden_video_expired(
            Some(start),
            true,
            five_min,
            start + Duration::from_secs(299)
        ));
        assert!(hidden_video_expired(
            Some(start),
            true,
            five_min,
            start + Duration::from_secs(300)
        ));
    }

    #[test]
    fn a_message_of_blank_text_has_no_body() {
        assert!(!has_body(&[]));
        assert!(!has_body(&[Fragment::Text("  ".into())]));
        assert!(has_body(&[Fragment::Text("hej".into())]));
        assert!(has_body(&[Fragment::Emote {
            id: "25".into(),
            name: "Kappa".into(),
        }]));
    }

    #[test]
    fn read_only_device_id_is_reused_until_cookies_are_cleared() {
        let ctrl =
            TwitchController::new(1, Weak::default(), false, true, Vec::new(), Rc::new(|_| {}));
        *ctrl.settings.borrow_mut() = Some(TwitchSettings::default());
        let first = ctrl.install_device_id(false);
        assert!(sb_twitch::is_valid_device_id(&first));
        assert!(ctrl.install_device_id(false) == first);
        ctrl.renew_device_id();
        let second = ctrl.install_device_id(false);
        assert!(sb_twitch::is_valid_device_id(&second));
        assert!(second != first);
    }

    #[test]
    fn per_tab_twitch_mute_only_affects_target_channel() {
        let ctrl =
            TwitchController::new(1, Weak::default(), false, true, Vec::new(), Rc::new(|_| {}));
        {
            let mut channels = ctrl.channels.borrow_mut();
            let mut ch_a = ChannelTabState::new("channel_a".into(), 1);
            ch_a.status = TwitchStatus::Live;
            ch_a.hidden_since = Some(Instant::now() - HIDDEN_VIDEO_GRACE);
            let mut ch_b = ChannelTabState::new("channel_b".into(), 2);
            ch_b.status = TwitchStatus::Live;
            ch_b.hidden_since = Some(Instant::now() - HIDDEN_VIDEO_GRACE);
            channels.insert(10, ch_a);
            channels.insert(20, ch_b);
        }
        ctrl.active_tab_id.set(Some(10));

        // Muting active tab 10 via ToggleMute emits UpdateTabMeta ONLY for tab 10 and leaves tab 20 unmuted.
        let actions = ctrl.handle_toggle_mute();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            TwitchAction::UpdateTabMeta {
                tab_id,
                audible,
                muted,
                ..
            } => {
                assert_eq!(*tab_id, 10);
                assert_eq!(*audible, Some(false));
                assert_eq!(*muted, Some(true));
            }
            other => panic!("unexpected action: {other:?}"),
        }
        assert!(ctrl.channels.borrow().get(&10).unwrap().muted);
        assert!(!ctrl.channels.borrow().get(&20).unwrap().muted);

        // stop_unheard_hidden_video disables video only for muted tab 10, keeping tab 20 enabled.
        *ctrl.settings.borrow_mut() = Some(TwitchSettings::default());
        ctrl.stop_unheard_hidden_video(Instant::now());
        assert!(!ctrl.channels.borrow().get(&10).unwrap().vid_enabled);
        assert!(ctrl.channels.borrow().get(&20).unwrap().vid_enabled);

        // set_tab_muted works on background tab 20 without mutating tab 10.
        let bg_actions = ctrl.set_tab_muted(20, true);
        assert_eq!(bg_actions.len(), 1);
        match &bg_actions[0] {
            TwitchAction::UpdateTabMeta {
                tab_id,
                audible,
                muted,
                ..
            } => {
                assert_eq!(*tab_id, 20);
                assert_eq!(*audible, Some(false));
                assert_eq!(*muted, Some(true));
            }
            other => panic!("unexpected action: {other:?}"),
        }
        assert!(ctrl.channels.borrow().get(&10).unwrap().muted);
        assert!(ctrl.channels.borrow().get(&20).unwrap().muted);

        // Unmuting tab 10 leaves tab 20 muted.
        let unmute_actions = ctrl.set_tab_muted(10, false);
        assert_eq!(unmute_actions.len(), 1);
        match &unmute_actions[0] {
            TwitchAction::UpdateTabMeta {
                tab_id,
                audible,
                muted,
                ..
            } => {
                assert_eq!(*tab_id, 10);
                assert_eq!(*audible, Some(true));
                assert_eq!(*muted, Some(false));
            }
            other => panic!("unexpected action: {other:?}"),
        }
        assert!(!ctrl.channels.borrow().get(&10).unwrap().muted);
        assert!(ctrl.channels.borrow().get(&20).unwrap().muted);
    }

    #[test]
    fn notice_appends_grey_line_without_overwriting_connected_status() {
        let mut ch = ChannelTabState::new("xqc".into(), 1);
        TwitchController::apply_chat_event_to_storage(&mut ch, ChatEvent::Connected, 150);
        assert_eq!(ch.chat_status, "Ansluten");
        assert!(ch.chat_connected);

        let op = TwitchController::apply_chat_event_to_storage(
            &mut ch,
            ChatEvent::Notice {
                msg_id: Some("emote_only_on".into()),
                text: "This room is now in emote-only mode.".into(),
            },
            150,
        );
        assert!(matches!(op, Some(ChatBatchOp::Appended { trimmed: 0 })));
        assert_eq!(ch.chat_status, "Ansluten");
        assert!(ch.chat_connected);
        assert_eq!(ch.stored_chat.len(), 1);
        let line = &ch.stored_chat[0];
        assert!(line.is_notice);
        assert_eq!(
            line.msg.system_text.as_deref(),
            Some("Chatten är nu i läget endast emotes.")
        );
    }

    #[test]
    fn roomstate_updates_and_clears_chat_modes() {
        let mut ch = ChannelTabState::new("xqc".into(), 1);
        let ev1 = parse_irc_event(
            "@emote-only=1;followers-only=10;slow=30;subs-only=0;r9k=0 :tmi.twitch.tv ROOMSTATE #xqc",
        )
        .unwrap();
        let op1 = TwitchController::apply_chat_event_to_storage(&mut ch, ev1, 150);
        assert!(matches!(op1, Some(ChatBatchOp::ModesOnly)));
        assert_eq!(
            ch.room_state.format_modes_sv(),
            "Chatt med endast emotes · Chatt endast för följare (10 minuter) · Långsam chatt (30 s)"
        );

        let ev2 = parse_irc_event("@emote-only=0;followers-only=-1;slow=0 :tmi.twitch.tv ROOMSTATE #xqc")
            .unwrap();
        TwitchController::apply_chat_event_to_storage(&mut ch, ev2, 150);
        assert_eq!(ch.room_state.format_modes_sv(), "");
    }

    #[test]
    fn formatted_modes_hides_followers_only_once_duration_is_met() {
        let mut ch = ChannelTabState::new("xqc".into(), 1);
        let ev = parse_irc_event("@followers-only=10;slow=30 :tmi.twitch.tv ROOMSTATE #xqc").unwrap();
        TwitchController::apply_chat_event_to_storage(&mut ch, ev, 150);

        let followed_at = 1_700_000_000i64;
        ch.follow_age = FollowAge::FollowingSince(Some(followed_at));
        assert_eq!(
            formatted_modes_at(&mut ch, followed_at + 599),
            "Chatt endast för följare (10 minuter) · Långsam chatt (30 s)"
        );
        assert_eq!(ch.followers_only_expires_at, Some(followed_at + 600));

        assert_eq!(
            formatted_modes_at(&mut ch, followed_at + 600),
            "Långsam chatt (30 s)"
        );
        assert_eq!(ch.followers_only_expires_at, None);
    }

    #[test]
    fn script_irc_normalizes_pipe_separators_only_in_tags() {
        let norm = normalize_script_irc_line(
            "@emote-only=1|slow=30 :tmi.twitch.tv ROOMSTATE #xqc",
        );
        assert_eq!(norm, "@emote-only=1;slow=30 :tmi.twitch.tv ROOMSTATE #xqc");
        let privmsg = normalize_script_irc_line(
            "@id=1|display-name=A :a!a@a PRIVMSG #xqc :hello | world",
        );
        assert_eq!(
            privmsg,
            "@id=1;display-name=A :a!a@a PRIVMSG #xqc :hello | world"
        );
    }

    #[test]
    fn pending_release_count_holds_fifo_respects_timeout_and_caps_queue() {
        let now = Instant::now();
        let make_msg = |id: &str, arrived: Instant| PendingChatEvent {
            event: ChatEvent::Message(ChatMessage {
                id: id.into(),
                login: "u".into(),
                display_name: "U".into(),
                color: None,
                badges: Vec::new(),
                fragments: vec![Fragment::Text("hi".into())],
                is_action: false,
                reply_to: None,
                reply_parent_id: None,
                reply_body: None,
                is_highlight: false,
                bits: 0,
                system_text: None,
                system_kind: SystemKind::None,
                gift_count: 0,
                announcement: None,
            }),
            arrived,
            third_party_applied: true,
        };

        // Plain/ready messages release immediately.
        let mut q = VecDeque::from([make_msg("1", now), make_msg("2", now)]);
        assert_eq!(pending_release_count(&q, now, CHAT_EMOTE_WAIT_MAX, 60, |_| true), 2);

        // Pending front message blocks itself and later ready messages (FIFO).
        let ready = |ev: &ChatEvent| matches!(ev, ChatEvent::Message(m) if m.id != "1");
        assert_eq!(pending_release_count(&q, now, CHAT_EMOTE_WAIT_MAX, 60, ready), 0);

        // Once front message waits >= 1s, both front and ready follower release.
        q[0].arrived = now - CHAT_EMOTE_WAIT_MAX;
        assert_eq!(pending_release_count(&q, now, CHAT_EMOTE_WAIT_MAX, 60, ready), 2);

        // Queue exceeding cap releases all immediately regardless of readiness.
        let big: VecDeque<_> = (0..61).map(|i| make_msg(&i.to_string(), now)).collect();
        assert_eq!(pending_release_count(&big, now, CHAT_EMOTE_WAIT_MAX, 60, |_| false), 61);
    }

    fn sample_chat_cards() -> ChannelChatCards {
        use sb_twitch::{
            HypeTrainCard, PinnedChatCard, PollCard, PollChoice, PredictionCard, PredictionOutcome,
            RaidCard,
        };
        ChannelChatCards {
            pinned: Some(PinnedChatCard {
                id: "p1".into(),
                sender_name: "Alice".into(),
                sender_color: Some([0x12, 0x34, 0x56]),
                pinned_by: "Mod".into(),
                text: "Hello!".into(),
            }),
            prediction: Some(PredictionCard {
                id: "pr1".into(),
                title: "Win?".into(),
                status: "ACTIVE".into(),
                created_at: "2026-01-01T10:00:00Z".into(),
                locked_at: None,
                window_secs: 120,
                outcomes: vec![
                    PredictionOutcome {
                        id: "o1".into(),
                        title: "Yes".into(),
                        color: "BLUE".into(),
                        users: 2,
                        points: 300,
                    },
                    PredictionOutcome {
                        id: "o2".into(),
                        title: "No".into(),
                        color: "PINK".into(),
                        users: 1,
                        points: 100,
                    },
                ],
            }),
            poll: Some(PollCard {
                id: "po1".into(),
                title: "Next game?".into(),
                status: "ACTIVE".into(),
                duration_secs: 60,
                remaining_ms: 45_000,
                started_at: "2026-01-01T10:00:00Z".into(),
                ended_at: None,
                choices: vec![
                    PollChoice {
                        id: "c1".into(),
                        title: "A".into(),
                        votes: 3,
                    },
                    PollChoice {
                        id: "c2".into(),
                        title: "B".into(),
                        votes: 1,
                    },
                ],
            }),
            hype_train: Some(HypeTrainCard {
                id: "ht1".into(),
                level: 2,
                progression: 250,
                goal: 500,
                total: 1200,
                expires_at: "2026-01-01T10:03:00Z".into(),
            }),
            raid: Some(RaidCard {
                id: "r1".into(),
                target_login: "target".into(),
                target_name: "Target".into(),
                viewer_count: 50,
            }),
        }
    }

    #[test]
    fn build_chat_header_cards_orders_dismisses_and_ticks_countdowns() {
        let base_unix = parse_rfc3339_utc_secs("2026-01-01T10:00:00Z").unwrap();
        let fetched = Instant::now();
        let now = fetched + Duration::from_secs(10);
        let cards = sample_chat_cards();

        let built = build_chat_header_cards(&cards, &HashSet::new(), Some(fetched), now, base_unix + 30);
        let kinds: Vec<i32> = built.iter().map(|c| c.kind).collect();
        assert_eq!(kinds, vec![0, 1, 2, 3, 4]);
        // Prediction: 120s window - 30s elapsed = 1:30
        assert_eq!(built[1].subtitle.as_str(), "1:30");
        // Poll: 45s remaining - 10s elapsed since fetch = 0:35
        assert_eq!(built[2].subtitle.as_str(), "0:35");
        // Hype train: expires at +180s - 30s = 2:30, 50% progress
        assert_eq!(built[3].subtitle.as_str(), "2:30");
        assert!((built[3].progress - 0.5).abs() < 0.001);
        assert_eq!(built[4].target_login.as_str(), "target");

        // Dismissal hides only matching card IDs.
        let dismissed = HashSet::from(["pin:p1".to_string(), "poll:po1".to_string()]);
        let filtered = build_chat_header_cards(&cards, &dismissed, Some(fetched), now, base_unix + 30);
        let filtered_kinds: Vec<i32> = filtered.iter().map(|c| c.kind).collect();
        assert_eq!(filtered_kinds, vec![1, 3, 4]);
    }

    #[test]
    fn build_chat_header_cards_handles_zero_totals_without_nan() {
        use sb_twitch::{HypeTrainCard, PollCard, PollChoice, PredictionCard, PredictionOutcome};
        let cards = ChannelChatCards {
            pinned: None,
            prediction: Some(PredictionCard {
                id: "pr0".into(),
                title: "Empty".into(),
                status: "ACTIVE".into(),
                created_at: "2026-01-01T10:00:00Z".into(),
                locked_at: None,
                window_secs: 60,
                outcomes: vec![PredictionOutcome {
                    id: "o1".into(),
                    title: "A".into(),
                    color: "UNKNOWN".into(),
                    users: 0,
                    points: 0,
                }],
            }),
            poll: Some(PollCard {
                id: "po0".into(),
                title: "Empty poll".into(),
                status: "ENDED".into(),
                duration_secs: 60,
                remaining_ms: 0,
                started_at: "2026-01-01T10:00:00Z".into(),
                ended_at: None,
                choices: vec![PollChoice {
                    id: "c1".into(),
                    title: "A".into(),
                    votes: 0,
                }],
            }),
            hype_train: Some(HypeTrainCard {
                id: "ht0".into(),
                level: 1,
                progression: 0,
                goal: 0,
                total: 0,
                expires_at: "bad-timestamp".into(),
            }),
            raid: None,
        };
        let built = build_chat_header_cards(&cards, &HashSet::new(), None, Instant::now(), 0);
        assert_eq!(built.len(), 3);
        let pred_opt = built[0].options.row_data(0).unwrap();
        assert_eq!(pred_opt.percent, 0.0);
        assert!(!pred_opt.percent.is_nan());
        let poll_opt = built[1].options.row_data(0).unwrap();
        assert_eq!(poll_opt.percent, 0.0);
        assert!(!poll_opt.percent.is_nan());
        assert_eq!(built[2].progress, 0.0);
        assert!(!built[2].progress.is_nan());
    }

    #[test]
    fn viewer_delta_tracks_increases_decreases_and_resets() {
        let mut ch = ChannelTabState::new("demo".into(), 1);
        // Initial live load sets count without animating.
        apply_viewer_delta(&mut ch, false, 100);
        assert_eq!(ch.viewers, 100);
        assert_eq!(ch.viewers_dir, 0);
        assert_eq!(ch.viewers_seq, 0);

        // Increase animates upward.
        apply_viewer_delta(&mut ch, true, 150);
        assert_eq!(ch.prev_viewers_text, "100");
        assert_eq!(ch.viewers_dir, 1);
        assert_eq!(ch.viewers_seq, 1);

        // Same count does not bump sequence.
        apply_viewer_delta(&mut ch, true, 150);
        assert_eq!(ch.viewers_seq, 1);

        // Decrease animates downward.
        apply_viewer_delta(&mut ch, true, 90);
        assert_eq!(ch.prev_viewers_text, "150");
        assert_eq!(ch.viewers_dir, -1);
        assert_eq!(ch.viewers_seq, 2);

        // Transition back from offline clears delta.
        apply_viewer_delta(&mut ch, false, 50);
        assert_eq!(ch.viewers_dir, 0);
        assert!(ch.prev_viewers_text.is_empty());
    }

    #[test]
    fn sanitize_twitch_action_url_allows_only_clean_https() {
        assert_eq!(
            sanitize_twitch_action_url("https://www.twitch.tv/subs/demo?gift=5").as_deref(),
            Some("https://www.twitch.tv/subs/demo?gift=5")
        );
        assert_eq!(sanitize_twitch_action_url("http://www.twitch.tv/subs/demo"), None);
        assert_eq!(sanitize_twitch_action_url("javascript:alert(1)"), None);
        assert_eq!(sanitize_twitch_action_url("https://evil.com/a b"), None);
    }

    #[test]
    fn localize_content_label_maps_known_ids_and_falls_back() {
        assert_eq!(
            localize_content_label_sv(&ContentLabel {
                id: "MatureGame".into(),
                name: "Mature-Rated Game".into(),
            }),
            "Spel för vuxen publik"
        );
        assert_eq!(
            localize_content_label_sv(&ContentLabel {
                id: "DebatedSocialIssuesAndPolitics".into(),
                name: "Politics".into(),
            }),
            "Politik och känsliga samhällsfrågor"
        );
        assert_eq!(
            localize_content_label_sv(&ContentLabel {
                id: "CustomId".into(),
                name: "Custom Label".into(),
            }),
            "Custom Label"
        );
        assert_eq!(
            localize_content_label_sv(&ContentLabel {
                id: "OnlyId".into(),
                name: String::new(),
            }),
            "OnlyId"
        );
    }

    #[test]
    fn formats_media_durations_dates_and_schedule_times() {
        assert_eq!(format_duration_hms(29), "0:29");
        assert_eq!(format_duration_hms(754), "12:34");
        assert_eq!(format_duration_hms(3661), "1:01:01");
        assert_eq!(format_date_short("2026-12-29T19:00:00Z"), "2026-12-29");
        assert_eq!(format_date_short("bad"), "");
        assert_eq!(
            format_schedule_time_sv("2026-12-29T19:00:00Z", "2026-12-30T07:00:00Z"),
            "2026-12-29 · 19:00–07:00 UTC"
        );
        assert_eq!(
            format_schedule_time_sv("2026-12-29T19:00:00Z", ""),
            "2026-12-29 · 19:00 UTC"
        );
    }

    #[test]
    fn stream_markers_deduplicate_cap_and_normalize_positions() {
        let mut ch = ChannelTabState::new("demo".into(), 1);
        assert!(push_stream_marker(&mut ch, "live-start", "Sändning live".into()));
        assert!(!push_stream_marker(&mut ch, "live-start", "Duplicate".into()));
        let single = build_overlay_markers(&ch.stream_markers);
        assert_eq!(single.len(), 1);
        assert!((single[0].position - 0.95).abs() < 0.001);

        for i in 0..20 {
            push_stream_marker(&mut ch, &format!("ev-{i}"), format!("Event {i}"));
        }
        assert_eq!(ch.stream_markers.len(), MAX_STREAM_MARKERS);
        let multi = build_overlay_markers(&ch.stream_markers);
        assert_eq!(multi.len(), MAX_STREAM_MARKERS);
        assert!(multi[0].position >= 0.08 && multi[0].position <= 0.95);
        assert!(multi.last().unwrap().position >= multi[0].position);
    }

    #[test]
    fn mini_player_preservation_and_audible_rules() {
        assert!(should_keep_mini_player_from_channel(TwitchStatus::Live, false, true));
        assert!(!should_keep_mini_player_from_channel(TwitchStatus::Live, true, true));
        assert!(!should_keep_mini_player_from_channel(TwitchStatus::Offline, false, true));
        assert!(!should_keep_mini_player_from_channel(TwitchStatus::Live, false, false));

        assert!(mini_audible(false, false, false));
        assert!(!mini_audible(true, false, false));
        assert!(!mini_audible(false, true, false));
        assert!(!mini_audible(false, false, true));
    }

    #[test]
    fn leaderboard_grouping_mentions_and_badge_localization() {
        let mut gifts = HashMap::new();
        gifts.insert("b".into(), ("Bob".into(), 1));
        gifts.insert("a".into(), ("Alice".into(), 10));
        gifts.insert("c".into(), ("Carl".into(), 5));
        gifts.insert("d".into(), ("Dan".into(), 2));
        let top = build_top_leaders(&gifts, true);
        assert_eq!(top.len(), 3);
        assert_eq!(top[0].name.as_str(), "Alice");
        assert_eq!(top[0].score.as_str(), "10 gåvor");
        assert_eq!(top[1].name.as_str(), "Carl");
        assert_eq!(top[2].name.as_str(), "Dan");

        let mut chatters = HashMap::new();
        chatters.insert("mod1".into(), ("ModOne".into(), 1));
        chatters.insert("host".into(), ("Host".into(), 0));
        chatters.insert("v1".into(), ("ViewerB".into(), 3));
        chatters.insert("v2".into(), ("ViewerA".into(), 3));
        let groups = group_chatters_by_role(&chatters);
        assert_eq!(groups[0].0, "Sändare");
        assert_eq!(groups[1].0, "Moderatorer");
        assert_eq!(groups[2].0, "Användare");
        assert_eq!(groups[2].1, vec!["ViewerA", "ViewerB"]);

        assert!(message_mentions_user(
            &[Fragment::Text("hej @Isak!".into())],
            "isak"
        ));
        assert!(!message_mentions_user(
            &[Fragment::Text("hej @Other!".into())],
            "isak"
        ));

        assert_eq!(localize_badge_title_sv("broadcaster", Some("Broadcaster")), "Sändare");
        assert_eq!(localize_badge_title_sv("subscriber", Some("6-Month Subscriber")), "6-Month Subscriber");
    }

    #[test]
    fn deleted_messages_keep_original_fragments_for_bttv_toggle() {
        let mut ch = ChannelTabState::new("demo".into(), 1);
        let msg = ChatMessage {
            id: "m1".into(),
            login: "alice".into(),
            display_name: "Alice".into(),
            color: None,
            badges: Vec::new(),
            fragments: vec![Fragment::Text("borttaget men synligt".into())],
            is_action: false,
            reply_to: None,
            reply_parent_id: None,
            reply_body: None,
            is_highlight: false,
            bits: 0,
            system_text: None,
            system_kind: SystemKind::None,
            gift_count: 0,
            announcement: None,
        };
        let mut msg2 = msg.clone();
        msg2.id = "m2".into();
        msg2.login = "bob".into();
        msg2.display_name = "Bob".into();
        msg2.fragments = vec![Fragment::Text("rensad användare".into())];

        let _ = TwitchController::apply_chat_event_to_storage(&mut ch, ChatEvent::Message(msg), 100);
        let _ = TwitchController::apply_chat_event_to_storage(&mut ch, ChatEvent::Message(msg2), 100);
        let _ = TwitchController::apply_chat_event_to_storage(
            &mut ch,
            ChatEvent::DeleteMessage { id: "m1".into() },
            100,
        );
        let _ = TwitchController::apply_chat_event_to_storage(
            &mut ch,
            ChatEvent::ClearUser {
                login: "bob".into(),
            },
            100,
        );
        assert!(ch.stored_chat[0].deleted);
        assert_eq!(
            ch.stored_chat[0].msg.fragments,
            vec![Fragment::Text("borttaget men synligt".into())]
        );
        assert!(ch.stored_chat[1].deleted);
        assert_eq!(
            ch.stored_chat[1].msg.fragments,
            vec![Fragment::Text("rensad användare".into())]
        );
    }

    #[test]
    fn chat_filter_and_autocomplete_helpers() {
        let stored = StoredChatLine {
            msg: ChatMessage {
                id: "1".into(),
                login: "spammer".into(),
                display_name: "Spammer".into(),
                color: None,
                badges: Vec::new(),
                fragments: vec![Fragment::Text("free coins here".into())],
                is_action: false,
                reply_to: None,
                reply_parent_id: None,
                reply_body: None,
                is_highlight: false,
                bits: 0,
                system_text: None,
                system_kind: SystemKind::None,
                gift_count: 0,
                announcement: None,
            },
            timestamp: "12:00".into(),
            is_notice: false,
            deleted: false,
            third_party_applied: true,
            image_urls: Vec::new(),
        };
        assert!(matches_chat_filter(&stored, "bad, free coins"));
        assert!(matches_chat_filter(&stored, "spammer"));
        assert!(!matches_chat_filter(&stored, "unrelated"));

        let mut chatters = HashMap::new();
        chatters.insert("alice".into(), ("Alice".into(), 3));
        chatters.insert("bob".into(), ("Bob".into(), 3));
        let emotes = EmoteMap::from_map(
            [("Kappa".into(), "https://static-cdn.jtvnw.net/1".into())]
                .into_iter()
                .collect(),
        );
        let at = compute_chat_suggestions("hej @al", &chatters, &emotes);
        assert_eq!(at.len(), 1);
        assert_eq!(at[0].insert.as_str(), "@alice ");
        assert_eq!(apply_suggestion_to_input("hej @al", "@alice "), "hej @alice ");

        let col = compute_chat_suggestions(":ka", &chatters, &emotes);
        assert_eq!(col.len(), 1);
        assert_eq!(col[0].insert.as_str(), "Kappa ");
        assert_eq!(apply_suggestion_to_input(":ka", "Kappa "), "Kappa ");
    }

    #[test]
    fn filters_and_sorts_browse_lists_and_collects_tags() {
        let c1 = Category {
            slug: "just-chatting".into(),
            name: "Just Chatting".into(),
            viewers: 500,
            box_art_url: None,
            tags: vec!["IRL".into(), "Svenska".into()],
        };
        let c2 = Category {
            slug: "chess".into(),
            name: "Chess".into(),
            viewers: 100,
            box_art_url: None,
            tags: vec!["Strategy".into(), "Svenska".into()],
        };
        let cats = vec![c1, c2];
        assert_eq!(
            filter_and_sort_categories(&cats, "bara chatta", "", 0)[0].slug,
            "just-chatting"
        );
        assert_eq!(
            filter_and_sort_categories(&cats, "", "svenska", 1)[0].slug,
            "chess"
        );
        assert_eq!(
            filter_and_sort_categories(&cats, "", "", 2)[0].slug,
            "chess"
        );
        let top = collect_top_tags(cats.iter().flat_map(|c| c.tags.iter()));
        assert_eq!(top[0], "Svenska");

        let s1 = StreamCard {
            login: "b".into(),
            display_name: "Beta".into(),
            title: "Play".into(),
            game: "Chess".into(),
            game_slug: "chess".into(),
            viewers: 20,
            live: true,
            started_at: String::new(),
            tags: vec!["Svenska".into()],
            thumbnail_url: None,
            avatar_url: None,
            partner: false,
        };
        let s2 = StreamCard {
            login: "a".into(),
            display_name: "Alpha".into(),
            title: "Chat".into(),
            game: "Just Chatting".into(),
            game_slug: "just-chatting".into(),
            viewers: 80,
            live: true,
            started_at: String::new(),
            tags: vec!["IRL".into()],
            thumbnail_url: None,
            avatar_url: None,
            partner: false,
        };
        let streams = vec![s1, s2];
        assert_eq!(filter_and_sort_streams(&streams, "", "", 0)[0].login, "a");
        assert_eq!(filter_and_sort_streams(&streams, "", "", 1)[0].login, "b");
        assert_eq!(filter_and_sort_streams(&streams, "", "svenska", 0).len(), 1);
        assert_eq!(filter_and_sort_streams(&streams, "bara chatta", "", 0)[0].login, "a");
    }
}
