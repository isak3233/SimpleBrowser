//! Native Twitch core for SimpleBrowser: routing, API client, chat and images.
//!
//! No UI and no async runtime: blocking calls plus a few small threads. Everything
//! from the network is treated as untrusted.

#![forbid(unsafe_code)]

pub mod ad_watcher;
pub mod ads;
mod auth;
mod chat;
mod client;
mod endpoints;
mod error;
mod helix;
mod hls;
pub mod hls_proxy;
mod http;
mod images;
pub mod media_playlist;
#[cfg(test)]
mod mock_tests;
mod route;
mod tls;
mod web_session;

pub use auth::{
    AuthError, DeviceCode, OAUTH_SCOPES, PollResult, Tokens, Validated, poll_token, refresh,
    request_device_code, revoke, validate,
};
pub use chat::{
    AnnouncementColor, ChatConnection, ChatEvent, ChatMessage, FollowAge, Fragment, RoomState,
    RoomStateUpdate, SystemKind, apply_third_party, emote_large_url, emote_provider_from_url,
    extract_chat_link, format_localized_display_name, notice_text_sv, parse_irc_event,
    twitch_emote_url,
};
pub use client::{
    BackupPlayerType, BadgeMap, Category, ChannelAbout, ChannelChatCards, ChannelClip,
    ChannelContent, ChannelInfo, ChannelPanel, ChannelVideo, ContentLabel, EmoteMap,
    GroupedSearchResults, HostedChannel, HypeTrainCard, LiveInfo, PinnedChatCard, Playback,
    PollCard, PollChoice, PredictionCard, PredictionOutcome, RaidCard, ScheduleSegment,
    SearchSuggestion, SearchSuggestionKind, SearchVideo, SocialLink, StreamCard, TwitchClient,
    UserProfile, slugify_category_name,
};
pub use endpoints::Endpoints;
pub use error::TwitchError;
pub use helix::{Account, FollowedChannel, HelixClient, HelixError, SendError, UserEmote};
pub use hls::Quality;
pub use http::release_idle;
pub use images::{
    AnimatedRgba, DecodedImage, ImageLoader, ImageLookup, ResizeMode, Rgba, resize_rgba,
};
pub use route::{TwitchRoute, canonical_url, parse_route};
pub use web_session::{
    ChannelPoints, Integrity, PlaybackIdentity, WatchReport, WebAuth, WebChatError, WebError,
    WebFollow,
    is_valid_device_id, new_device_id,
};
