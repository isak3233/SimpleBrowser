use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

use crate::store::WindowPlace;
use crate::memory::{RamSnapshot, bytes_to_mb};
use crate::tabs::TabStore;

#[derive(Debug, Clone, PartialEq)]
pub enum ScriptCommand {
    Open(String),
    NewTab,
    NewWindow,
    FocusWindow(u64),
    /// `movetab <id> <window id|new>`; `None` is a new window.
    MoveTabToWindow { tab: i32, window: Option<u64> },
    Navigate(String),
    Activate(usize),
    ActivateId(i32),
    Close(usize),
    CloseActive,
    Move(usize, usize),
    Reopen,
    NextTab,
    PrevTab,
    Back,
    Forward,
    Reload,
    Stop,
    Fullscreen,
    ToggleAdblock,
    Eval(String),
    Resize(u32, u32),
    /// Moves the window to an outer position on screen.
    MoveWindow(i32, i32),
    /// Closes the window as its close button does.
    CloseWindow,
    Screenshot(String),
    TwitchSetQuality(String),
    TwitchTogglePause,
    TwitchToggleMute,
    TwitchVolume(f32),
    TwitchToggleChat,
    TwitchToggleFullscreen,
    TwitchOpenAsWeb,
    TwitchOpenChannel(String),
    TwitchHomeSearch(String),
    TwitchHomeRefresh,
    TwitchChatScroll(i32),
    /// Feeds a raw IRC line into the active Twitch channel's chat (`ROOMSTATE`, `NOTICE`, etc.).
    TwitchChatIrc(String),
    /// Dispatches a Slint logical pointer event (`move`, `left`, `right`) at `(x, y)`.
    TwitchPointer(String, f32, f32),
    /// Scrolls the channel page, in logical pixels; positive is down.
    Scroll(i32),
    TwitchSimulateFail(usize),
    /// `twitch-ad <seconds>`: the main line reports an ad for that long.
    TwitchAd(u64),
    /// `twitch-ad-backup <seconds|off>`: backup lines report an ad after that long.
    TwitchAdBackup(Option<u64>),
    /// `twitch-ad-audible <on|off>`: background tabs count as audible in a muted test.
    TwitchAdAudible(bool),
    /// `twitch-ad-broken <on|off>`: new lines never give a picture.
    TwitchAdBroken(bool),
    /// A callback of the Twitch pages, as a click there would invoke it.
    TwitchUi(String, String),
    /// A click in the video, in physical pixels; negative counts from the right or bottom edge.
    TwitchClick(i32, i32),
    /// A key press posted to the own window (`escape`, `f`, `m`, `up`, `down`, `enter`).
    PostKey(char),
    /// `mouse <main|popup|video|web> <left|right|back|forward|wheel-up|wheel-down> [x y]`: a
    /// button or a wheel notch posted to one of the own windows at client coordinates in physical
    /// pixels.
    PostMouse(String, String, i32, i32),
    TypeAddress(String),
    AddressFocus,
    AddressBlur,
    AddressKey(String),
    BookmarkToggle,
    BookmarkBarToggle,
    MenuToggle,
    MenuAction(String),
    OpenHistory,
    OpenBookmarks,
    OpenSettings,
    OpenDownloads,
    OpenExtensions,
    ExtensionAdd(String),
    ExtensionSetEnabled(String, bool),
    ExtensionRemove(String),
    ExtensionOpenPopup(String),
    HistorySearch(String),
    HistoryDelete(String),
    HistoryClear(String),
    BookmarkRename(usize, String),
    BookmarkDelete(usize),
    BookmarkMove(usize, String),
    SettingSet(String, String),
    AdblockRemoveSite(String),
    ClearBrowsingData(String, String),
    DownloadPause(usize),
    DownloadResume(usize),
    DownloadCancel(usize),
    DownloadRemove(usize),
    DownloadClear,
    DownloadOpen(usize, bool),
    RequestClose,
    ConfirmClose,
    CancelClose,
    Zoom(String),
    Find,
    PopupHide,
    FlushStore,
    Wait(f64),
    /// `tabdrag <tab id> <screen x> <screen y> <drop|hold|esc>`: drags a tab without the mouse.
    TabDrag {
        tab: i32,
        x: i32,
        y: i32,
        end: DragEnd,
    },
    /// A picture of the card that follows a dragged tab.
    DragShot(String),
    Dump(Option<String>),
    /// `twitch-account <action> [argument]`: what the Twitch buttons do, for tests.
    TwitchAccount(String),
    Quit,
}

/// How a scripted tab drag goes on at its last point.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DragEnd {
    Drop,
    Hold,
    Esc,
}

pub fn parse_script(raw: &str) -> Result<Vec<ScriptCommand>, String> {
    let mut commands = Vec::new();
    for segment in raw.split(';') {
        let trimmed = segment.trim();
        if trimmed.is_empty() {
            continue;
        }
        let (verb, arg) = match trimmed.split_once(char::is_whitespace) {
            Some((v, a)) => (v.to_ascii_lowercase(), a.trim()),
            None => (trimmed.to_ascii_lowercase(), ""),
        };

        let cmd = match verb.as_str() {
            "open" => {
                if arg.is_empty() {
                    return Err("script: 'open' requires an argument".into());
                }
                ScriptCommand::Open(arg.to_string())
            }
            "newtab" => ScriptCommand::NewTab,
            "newwindow" | "new-window" | "new_window" => ScriptCommand::NewWindow,
            "focuswindow" | "focus-window" | "focus_window" => {
                let id = arg
                    .parse::<u64>()
                    .map_err(|_| format!("script: invalid focuswindow id '{arg}'"))?;
                ScriptCommand::FocusWindow(id)
            }
            "movetab" => {
                let invalid = || format!("script: 'movetab' needs <id> <window|new>, got '{arg}'");
                let mut parts = arg.split_whitespace();
                let tab = parts.next().and_then(|t| t.parse().ok()).ok_or_else(invalid)?;
                let window = match parts.next().ok_or_else(invalid)? {
                    "new" => None,
                    id => Some(id.parse().map_err(|_| invalid())?),
                };
                ScriptCommand::MoveTabToWindow { tab, window }
            }
            "tabdrag" => {
                let invalid = || {
                    format!("script: 'tabdrag' needs <id> <x> <y> <drop|hold|esc>, got '{arg}'")
                };
                let parts: Vec<&str> = arg.split_whitespace().collect();
                let [tab, x, y, end] = parts[..] else {
                    return Err(invalid());
                };
                ScriptCommand::TabDrag {
                    tab: tab.parse().map_err(|_| invalid())?,
                    x: x.parse().map_err(|_| invalid())?,
                    y: y.parse().map_err(|_| invalid())?,
                    end: match end {
                        "drop" => DragEnd::Drop,
                        "hold" => DragEnd::Hold,
                        "esc" => DragEnd::Esc,
                        _ => return Err(invalid()),
                    },
                }
            }
            "dragshot" => {
                if arg.is_empty() {
                    return Err("script: 'dragshot' requires a file path".into());
                }
                ScriptCommand::DragShot(arg.to_string())
            }
            "navigate" => {
                if arg.is_empty() {
                    return Err("script: 'navigate' requires an argument".into());
                }
                ScriptCommand::Navigate(arg.to_string())
            }
            "activate" => {
                let idx = arg
                    .parse::<usize>()
                    .map_err(|_| format!("script: invalid activate index '{arg}'"))?;
                ScriptCommand::Activate(idx)
            }
            "activate_id" => {
                let id = arg
                    .parse::<i32>()
                    .map_err(|_| format!("script: invalid activate_id '{arg}'"))?;
                ScriptCommand::ActivateId(id)
            }
            "close" => {
                if arg.is_empty() {
                    ScriptCommand::CloseActive
                } else {
                    let idx = arg
                        .parse::<usize>()
                        .map_err(|_| format!("script: invalid close index '{arg}'"))?;
                    ScriptCommand::Close(idx)
                }
            }
            "close_active" => ScriptCommand::CloseActive,
            "move" => {
                let mut parts = arg.split_whitespace();
                let from = parts
                    .next()
                    .ok_or_else(|| "script: 'move' requires <from> <to>".to_string())?
                    .parse::<usize>()
                    .map_err(|_| format!("script: invalid move source '{arg}'"))?;
                let to = parts
                    .next()
                    .ok_or_else(|| "script: 'move' requires <from> <to>".to_string())?
                    .parse::<usize>()
                    .map_err(|_| format!("script: invalid move target '{arg}'"))?;
                ScriptCommand::Move(from, to)
            }
            "reopen" => ScriptCommand::Reopen,
            "next_tab" => ScriptCommand::NextTab,
            "prev_tab" => ScriptCommand::PrevTab,
            "back" => ScriptCommand::Back,
            "forward" => ScriptCommand::Forward,
            "reload" => ScriptCommand::Reload,
            "stop" => ScriptCommand::Stop,
            "fullscreen" => ScriptCommand::Fullscreen,
            "toggle_adblock" => ScriptCommand::ToggleAdblock,
            "twitch-account" => {
                if arg.is_empty() {
                    return Err("script: 'twitch-account' requires an action".into());
                }
                ScriptCommand::TwitchAccount(arg.to_string())
            }
            "eval" => {
                if arg.is_empty() {
                    return Err("script: 'eval' requires JS code".into());
                }
                ScriptCommand::Eval(arg.to_string())
            }
            "resize" => {
                let mut parts = arg.split_whitespace();
                let w = parts
                    .next()
                    .ok_or_else(|| "script: 'resize' requires <width> <height>".to_string())?
                    .parse::<u32>()
                    .map_err(|_| format!("script: invalid resize width '{arg}'"))?;
                let h = parts
                    .next()
                    .ok_or_else(|| "script: 'resize' requires <width> <height>".to_string())?
                    .parse::<u32>()
                    .map_err(|_| format!("script: invalid resize height '{arg}'"))?;
                ScriptCommand::Resize(w, h)
            }
            "movewindow" => {
                let (x, y) = arg
                    .split_once(' ')
                    .and_then(|(x, y)| Some((x.trim().parse().ok()?, y.trim().parse().ok()?)))
                    .ok_or_else(|| "script: 'movewindow' requires <x> <y>".to_string())?;
                ScriptCommand::MoveWindow(x, y)
            }
            "closewindow" => ScriptCommand::CloseWindow,
            "screenshot" => {
                if arg.is_empty() {
                    return Err("script: 'screenshot' requires a file path".into());
                }
                ScriptCommand::Screenshot(arg.to_string())
            }
            "twitch-set-quality" | "twitch_set_quality" => {
                if arg.is_empty() {
                    return Err("script: 'twitch-set-quality' requires a quality id/name".into());
                }
                ScriptCommand::TwitchSetQuality(arg.to_string())
            }
            "twitch-toggle-pause" | "twitch_toggle_pause" => ScriptCommand::TwitchTogglePause,
            "twitch-toggle-mute" | "twitch_toggle_mute" => ScriptCommand::TwitchToggleMute,
            "twitch-volume" | "twitch_volume" => {
                let vol = arg
                    .parse::<f32>()
                    .map_err(|_| format!("script: invalid twitch-volume '{arg}'"))?;
                if !vol.is_finite() {
                    return Err(format!("script: invalid twitch-volume '{arg}'"));
                }
                ScriptCommand::TwitchVolume(vol)
            }
            "twitch-toggle-chat" | "twitch_toggle_chat" => ScriptCommand::TwitchToggleChat,
            "twitch-toggle-fullscreen" | "twitch_toggle_fullscreen" => {
                ScriptCommand::TwitchToggleFullscreen
            }
            "twitch-open-as-web" | "twitch_open_as_web" => ScriptCommand::TwitchOpenAsWeb,
            "twitch-open-channel" | "twitch_open_channel" => {
                if arg.is_empty() {
                    return Err("script: 'twitch-open-channel' requires a login".into());
                }
                ScriptCommand::TwitchOpenChannel(arg.to_string())
            }
            "twitch-home-search" | "twitch_home_search" => {
                ScriptCommand::TwitchHomeSearch(arg.to_string())
            }
            "twitch-home-refresh" | "twitch_home_refresh" => ScriptCommand::TwitchHomeRefresh,
            "twitch-chat-scroll" | "twitch_chat_scroll" => {
                let notches = if arg.is_empty() {
                    6
                } else {
                    arg.parse::<i32>()
                        .map_err(|_| format!("script: invalid twitch-chat-scroll '{arg}'"))?
                };
                ScriptCommand::TwitchChatScroll(notches)
            }
            "twitch-irc" | "twitch_irc" => {
                if arg.is_empty() {
                    return Err("script: 'twitch-irc' requires a raw IRC line".into());
                }
                ScriptCommand::TwitchChatIrc(arg.to_string())
            }
            "twitch-pointer" | "twitch_pointer" => {
                let parts: Vec<&str> = arg.split_whitespace().collect();
                let valid = parts.len() == 3 && matches!(parts[0], "move" | "left" | "right");
                match (
                    valid,
                    parts.get(1).and_then(|v| v.parse::<f32>().ok()),
                    parts.get(2).and_then(|v| v.parse::<f32>().ok()),
                ) {
                    (true, Some(x), Some(y)) if x.is_finite() && y.is_finite() => {
                        ScriptCommand::TwitchPointer(parts[0].to_string(), x, y)
                    }
                    _ => return Err(format!("script: invalid twitch-pointer '{arg}'")),
                }
            }
            "scroll" => ScriptCommand::Scroll(
                arg.parse::<i32>()
                    .map_err(|_| format!("script: invalid scroll '{arg}'"))?,
            ),
            "twitch-ad" => ScriptCommand::TwitchAd(
                arg.parse()
                    .map_err(|_| format!("script: invalid twitch-ad '{arg}'"))?,
            ),
            "twitch-ad-backup" => ScriptCommand::TwitchAdBackup(match arg {
                "off" => None,
                _ => Some(
                    arg.parse()
                        .map_err(|_| format!("script: invalid twitch-ad-backup '{arg}'"))?,
                ),
            }),
            "twitch-ad-audible" => ScriptCommand::TwitchAdAudible(arg == "on"),
            "twitch-ad-broken" => ScriptCommand::TwitchAdBroken(arg == "on"),
            "twitch-simulate-fail" | "twitch_simulate_fail" | "twitch-simulate-eof" => {
                let fails = if arg.is_empty() {
                    0
                } else {
                    arg.parse::<usize>()
                        .map_err(|_| format!("script: invalid twitch-simulate-fail '{arg}'"))?
                };
                ScriptCommand::TwitchSimulateFail(fails)
            }
            "twitch-ui" | "twitch_ui" => {
                let (action, rest) = arg.split_once(char::is_whitespace).unwrap_or((arg, ""));
                if action.is_empty() {
                    return Err("script: 'twitch-ui' requires an action".into());
                }
                ScriptCommand::TwitchUi(action.to_ascii_lowercase(), rest.trim().to_string())
            }
            "twitch-click" | "twitch_click" => {
                let mut parts = arg.split_whitespace().map(str::parse::<i32>);
                match (parts.next(), parts.next()) {
                    (Some(Ok(x)), Some(Ok(y))) => ScriptCommand::TwitchClick(x, y),
                    _ => return Err(format!("script: invalid twitch-click '{arg}'")),
                }
            }
            "post-key" | "post_key" => match arg.to_ascii_lowercase().as_str() {
                "escape" | "esc" => ScriptCommand::PostKey('\u{1b}'),
                "f" => ScriptCommand::PostKey('f'),
                "m" => ScriptCommand::PostKey('m'),
                "up" => ScriptCommand::PostKey('\u{2191}'),
                "down" => ScriptCommand::PostKey('\u{2193}'),
                "enter" => ScriptCommand::PostKey('\r'),
                _ => return Err("script: 'post-key' requires <escape|f|m|up|down|enter>".into()),
            },
            "mouse" => {
                let parts: Vec<&str> = arg.split_whitespace().collect();
                let valid = matches!(parts.len(), 2 | 4)
                    && matches!(parts[0], "main" | "popup" | "video" | "web")
                    && matches!(parts[1], "left" | "right" | "back" | "forward" | "wheel-up" | "wheel-down");
                let coord = |i: usize| parts.get(i).map_or(Ok(10), |v| v.parse::<i32>());
                match (valid, valid.then(|| (coord(2), coord(3)))) {
                    (true, Some((Ok(x), Ok(y)))) => {
                        ScriptCommand::PostMouse(parts[0].into(), parts[1].into(), x, y)
                    }
                    _ => return Err(format!("script: invalid mouse '{arg}'")),
                }
            }
            "type-address" | "type_address" => ScriptCommand::TypeAddress(arg.to_string()),
            "address-focus" | "address_focus" => ScriptCommand::AddressFocus,
            "address-blur" | "address_blur" => ScriptCommand::AddressBlur,
            "address-key" | "address_key" => {
                if arg.is_empty() {
                    return Err("script: 'address-key' requires <down|up|enter|esc|shift-del>".into());
                }
                ScriptCommand::AddressKey(arg.to_ascii_lowercase())
            }
            "bookmark-toggle" | "bookmark_toggle" => ScriptCommand::BookmarkToggle,
            "bookmark-bar-toggle" | "bookmark_bar_toggle" => ScriptCommand::BookmarkBarToggle,
            "menu-toggle" | "menu_toggle" => ScriptCommand::MenuToggle,
            "menu-action" | "menu_action" => {
                if arg.is_empty() {
                    return Err("script: 'menu-action' requires an action name".into());
                }
                ScriptCommand::MenuAction(arg.to_ascii_lowercase())
            }
            "open-history" | "open_history" => ScriptCommand::OpenHistory,
            "open-bookmarks" | "open_bookmarks" => ScriptCommand::OpenBookmarks,
            "open-settings" | "open_settings" => ScriptCommand::OpenSettings,
            "open-downloads" | "open_downloads" => ScriptCommand::OpenDownloads,
            "open-extensions" | "open_extensions" => ScriptCommand::OpenExtensions,
            "ext-add" | "ext_add" => {
                if arg.is_empty() {
                    return Err("script: 'ext-add' requires a folder path".into());
                }
                ScriptCommand::ExtensionAdd(arg.to_string())
            }
            "ext-toggle" | "ext_toggle" => {
                let (id, state) = arg
                    .split_once(char::is_whitespace)
                    .ok_or_else(|| "script: 'ext-toggle' requires <id> <on|off>".to_string())?;
                let on = match state.trim().to_ascii_lowercase().as_str() {
                    "1" | "true" | "on" | "yes" => true,
                    "0" | "false" | "off" | "no" => false,
                    _ => return Err("script: 'ext-toggle' state must be on or off".into()),
                };
                ScriptCommand::ExtensionSetEnabled(id.trim().to_string(), on)
            }
            "ext-remove" | "ext_remove" => {
                if arg.is_empty() {
                    return Err("script: 'ext-remove' requires an extension id".into());
                }
                ScriptCommand::ExtensionRemove(arg.to_string())
            }
            "ext-popup" | "ext_popup" => {
                if arg.is_empty() {
                    return Err("script: 'ext-popup' requires an extension id".into());
                }
                ScriptCommand::ExtensionOpenPopup(arg.to_string())
            }
            "setting-set" | "setting_set" => {
                let (key, val) = match arg.split_once(char::is_whitespace) {
                    Some((k, v)) => (k.trim().to_ascii_lowercase(), v.trim().to_string()),
                    None => {
                        return Err("script: 'setting-set' requires <key> <value>".into());
                    }
                };
                ScriptCommand::SettingSet(key, val)
            }
            "adblock-remove-site" | "adblock_remove_site" => {
                if arg.is_empty() {
                    return Err("script: 'adblock-remove-site' requires a domain".into());
                }
                ScriptCommand::AdblockRemoveSite(arg.to_string())
            }
            "clear-browsing-data" | "clear_browsing_data" => {
                let mut parts = arg.split_whitespace();
                let targets = parts
                    .next()
                    .unwrap_or("all")
                    .to_ascii_lowercase();
                let range = parts
                    .next()
                    .unwrap_or("all")
                    .to_ascii_lowercase();
                ScriptCommand::ClearBrowsingData(targets, range)
            }
            "download-pause" | "download_pause" => {
                let idx = if arg.is_empty() {
                    0
                } else {
                    arg.parse::<usize>()
                        .map_err(|_| format!("script: invalid download-pause index '{arg}'"))?
                };
                ScriptCommand::DownloadPause(idx)
            }
            "download-resume" | "download_resume" => {
                let idx = if arg.is_empty() {
                    0
                } else {
                    arg.parse::<usize>()
                        .map_err(|_| format!("script: invalid download-resume index '{arg}'"))?
                };
                ScriptCommand::DownloadResume(idx)
            }
            "download-cancel" | "download_cancel" => {
                let idx = if arg.is_empty() {
                    0
                } else {
                    arg.parse::<usize>()
                        .map_err(|_| format!("script: invalid download-cancel index '{arg}'"))?
                };
                ScriptCommand::DownloadCancel(idx)
            }
            "download-remove" | "download_remove" => {
                let idx = if arg.is_empty() {
                    0
                } else {
                    arg.parse::<usize>()
                        .map_err(|_| format!("script: invalid download-remove index '{arg}'"))?
                };
                ScriptCommand::DownloadRemove(idx)
            }
            "download-clear" | "download_clear" => ScriptCommand::DownloadClear,
            "download-open" | "download_open" => {
                let mut parts = arg.split_whitespace();
                let idx = parts
                    .next()
                    .and_then(|s| s.parse::<usize>().ok())
                    .unwrap_or(0);
                let confirm = parts
                    .next()
                    .is_some_and(|s| matches!(s.to_ascii_lowercase().as_str(), "confirm" | "1" | "true"));
                ScriptCommand::DownloadOpen(idx, confirm)
            }
            "request-close" | "request_close" => ScriptCommand::RequestClose,
            "confirm-close" | "confirm_close" => ScriptCommand::ConfirmClose,
            "cancel-close" | "cancel_close" => ScriptCommand::CancelClose,
            "history-search" | "history_search" => ScriptCommand::HistorySearch(arg.to_string()),
            "history-delete" | "history_delete" => {
                if arg.is_empty() {
                    return Err("script: 'history-delete' requires a url".into());
                }
                ScriptCommand::HistoryDelete(arg.to_string())
            }
            "history-clear" | "history_clear" => {
                let range = if arg.is_empty() {
                    "all".to_string()
                } else {
                    arg.to_ascii_lowercase()
                };
                ScriptCommand::HistoryClear(range)
            }
            "bookmark-rename" | "bookmark_rename" => {
                let (idx_s, title) = arg
                    .split_once(char::is_whitespace)
                    .ok_or_else(|| "script: 'bookmark-rename' requires <index> <title>".to_string())?;
                let idx = idx_s
                    .parse::<usize>()
                    .map_err(|_| format!("script: invalid bookmark-rename index '{arg}'"))?;
                ScriptCommand::BookmarkRename(idx, title.trim().to_string())
            }
            "bookmark-delete" | "bookmark_delete" => {
                let idx = arg
                    .parse::<usize>()
                    .map_err(|_| format!("script: invalid bookmark-delete index '{arg}'"))?;
                ScriptCommand::BookmarkDelete(idx)
            }
            "bookmark-move" | "bookmark_move" => {
                let mut parts = arg.split_whitespace();
                let idx = parts
                    .next()
                    .ok_or_else(|| "script: 'bookmark-move' requires <index> <up|down>".to_string())?
                    .parse::<usize>()
                    .map_err(|_| format!("script: invalid bookmark-move index '{arg}'"))?;
                let dir = parts
                    .next()
                    .ok_or_else(|| "script: 'bookmark-move' requires <index> <up|down>".to_string())?
                    .to_ascii_lowercase();
                ScriptCommand::BookmarkMove(idx, dir)
            }
            "zoom" => {
                if arg.is_empty() {
                    return Err("script: 'zoom' requires <in|out|reset>".into());
                }
                ScriptCommand::Zoom(arg.to_ascii_lowercase())
            }
            "find" => ScriptCommand::Find,
            "popup-hide" | "popup_hide" => ScriptCommand::PopupHide,
            "flush-store" | "flush_store" => ScriptCommand::FlushStore,
            "wait" => {
                let secs = arg
                    .parse::<f64>()
                    .map_err(|_| format!("script: invalid wait duration '{arg}'"))?;
                if !secs.is_finite() || secs < 0.0 {
                    return Err(format!("script: invalid wait duration '{arg}'"));
                }
                ScriptCommand::Wait(secs)
            }
            "dump" => {
                let label = if arg.is_empty() {
                    None
                } else {
                    Some(arg.to_string())
                };
                ScriptCommand::Dump(label)
            }
            "quit" => ScriptCommand::Quit,
            other => return Err(format!("script: unknown command '{other}'")),
        };

        commands.push(cmd);
    }
    Ok(commands)
}

pub struct WindowDumpInfo {
    pub id: u64,
    pub active: bool,
    pub tab_ids: Vec<i32>,
    pub active_tab: i32,
    /// Outer position and client size when not maximized, and whether it is maximized.
    pub place: Option<(WindowPlace, bool)>,
}

pub struct DumpContext<'a> {
    pub label: Option<&'a str>,
    pub tabs: &'a TabStore,
    pub windows: &'a [WindowDumpInfo],
    pub browser_pids: &'a HashMap<i32, u32>,
    pub ram: &'a RamSnapshot,
    pub fullscreen: bool,
    pub mpv_diag: Option<&'a str>,
    pub adblock_json: Option<&'a str>,
    pub twitch_json: Option<&'a str>,
    pub phase5_json: Option<&'a str>,
    pub settings_json: Option<&'a str>,
    pub downloads_json: Option<&'a str>,
    pub extensions_json: Option<&'a str>,
}

pub fn format_dump_json_line(ctx: &DumpContext<'_>) -> String {
    let DumpContext {
        label,
        tabs,
        windows,
        browser_pids,
        ram,
        fullscreen,
        mpv_diag,
        adblock_json,
        twitch_json,
        phase5_json,
        settings_json,
        downloads_json,
        extensions_json,
    } = *ctx;
    let mut out = String::with_capacity(512);
    out.push('{');
    if let Some(lbl) = label {
        out.push_str("\"label\":");
        push_json_str(&mut out, lbl);
        out.push(',');
    }
    out.push_str(&format!("\"active_tab_id\":{},", tabs.active_id()));
    out.push_str(&format!("\"fullscreen\":{fullscreen},"));

    out.push_str("\"windows\":[");
    for (idx, win) in windows.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push_str(&format!(
            "{{\"id\":{},\"active\":{},\"tab_ids\":[",
            win.id, win.active
        ));
        for (tidx, tab_id) in win.tab_ids.iter().enumerate() {
            if tidx > 0 {
                out.push(',');
            }
            out.push_str(&tab_id.to_string());
        }
        out.push_str(&format!("],\"active_tab\":{}", win.active_tab));
        if let Some((p, maximized)) = win.place {
            out.push_str(&format!(
                ",\"place\":[{},{},{},{}],\"maximized\":{maximized}",
                p.x, p.y, p.width, p.height
            ));
        }
        out.push('}');
    }
    out.push_str("],");

    out.push_str("\"tabs\":[");
    for (idx, tab) in tabs.tabs().iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push('{');
        out.push_str(&format!("\"id\":{},", tab.id));
        out.push_str(&format!("\"order\":{idx},"));
        out.push_str("\"kind\":");
        push_json_str(&mut out, tab.kind.as_str());
        out.push_str(",\"url\":");
        push_json_str(&mut out, &tab.url);
        out.push_str(",\"title\":");
        push_json_str(&mut out, &tab.title);
        out.push_str(&format!(
            ",\"active\":{},\"loading\":{},\"audible\":{},\"suspended\":{},\"unloaded\":{},\"zoom_percent\":{},\"can_go_back\":{},\"can_go_forward\":{},\"has_favicon\":{},\"native\":{},\"secure\":{}",
            tab.id == tabs.active_id(),
            tab.loading,
            tab.audible,
            tab.suspended,
            tab.unloaded,
            tab.zoom_percent,
            tab.can_go_back,
            tab.can_go_forward,
            tab.has_favicon,
            tab.is_native(),
            tab.is_secure(),
        ));
        if let Some(&pid) = browser_pids.get(&tab.id) {
            out.push_str(&format!(",\"browser_pid\":{pid}"));
        }
        out.push('}');
    }
    out.push_str("],");

    out.push_str(&format!(
        "\"descendant_procs\":{},\"webview2_procs\":{},",
        ram.descendant_procs, ram.webview2_procs
    ));
    out.push_str(&format!(
        "\"ram\":{{\"app_pws_mb\":{},\"webview2_pws_mb\":{},\"total_pws_mb\":{},\"app_commit_mb\":{},\"webview2_commit_mb\":{},\"total_commit_mb\":{}}}",
        bytes_to_mb(ram.app_working_set),
        bytes_to_mb(ram.descendant_working_set),
        bytes_to_mb(ram.total_working_set),
        bytes_to_mb(ram.app_private_bytes),
        bytes_to_mb(ram.descendant_private_bytes),
        bytes_to_mb(ram.total_private_bytes),
    ));

    if let Some(diag) = mpv_diag {
        out.push_str(",\"mpv_diag\":");
        push_json_str(&mut out, diag);
    }

    if let Some(adblock) = adblock_json {
        out.push_str(",\"adblock\":");
        out.push_str(adblock);
    }

    if let Some(twitch) = twitch_json {
        out.push_str(",\"twitch\":");
        out.push_str(twitch);
    }

    if let Some(phase5) = phase5_json {
        out.push_str(",\"phase5\":");
        out.push_str(phase5);
    }

    if let Some(settings) = settings_json {
        out.push_str(",\"settings\":");
        out.push_str(settings);
    }

    if let Some(downloads) = downloads_json {
        out.push_str(",\"downloads\":");
        out.push_str(downloads);
    }

    if let Some(extensions) = extensions_json {
        out.push_str(",\"extensions\":");
        out.push_str(extensions);
    }

    out.push('}');
    out
}

pub fn append_dump_line(path: &Path, line: &str) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create script log dir {}: {e}", parent.display()))?;
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| format!("Failed to open script log {}: {e}", path.display()))?;
    writeln!(file, "{line}")
        .map_err(|e| format!("Failed to write script log {}: {e}", path.display()))
}

fn push_json_str(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_script_commands() {
        let cmds = parse_script(
            "open https://example.com;wait 3;newtab;navigate wikipedia rust;wait 2;activate 0;close 1;back;move 0 1;reopen;dump step1;quit",
        )
        .unwrap();
        assert_eq!(
            cmds,
            vec![
                ScriptCommand::Open("https://example.com".into()),
                ScriptCommand::Wait(3.0),
                ScriptCommand::NewTab,
                ScriptCommand::Navigate("wikipedia rust".into()),
                ScriptCommand::Wait(2.0),
                ScriptCommand::Activate(0),
                ScriptCommand::Close(1),
                ScriptCommand::Back,
                ScriptCommand::Move(0, 1),
                ScriptCommand::Reopen,
                ScriptCommand::Dump(Some("step1".into())),
                ScriptCommand::Quit,
            ]
        );
    }

    #[test]
    fn formats_valid_json_line_with_escaping() {
        let mut store = TabStore::new();
        store.active_tab_mut().unwrap().title = "Hello \"World\"\nLine2".into();
        let pids = HashMap::new();
        let ram = RamSnapshot {
            app_working_set: 64 * 1_048_576,
            total_working_set: 64 * 1_048_576,
            ..Default::default()
        };
        let windows = vec![
            WindowDumpInfo {
                id: 1,
                active: true,
                tab_ids: vec![1],
                active_tab: 1,
                place: Some((
                    WindowPlace {
                        x: 2660,
                        y: 239,
                        width: 800,
                        height: 600,
                    },
                    false,
                )),
            },
            WindowDumpInfo {
                id: 2,
                active: false,
                tab_ids: vec![2, 3],
                active_tab: 3,
                place: None,
            },
        ];
        let line = format_dump_json_line(&DumpContext {
            label: Some("init"),
            tabs: &store,
            windows: &windows,
            browser_pids: &pids,
            ram: &ram,
            fullscreen: false,
            mpv_diag: None,
            adblock_json: None,
            twitch_json: Some("{\"status\":\"live\",\"chat_rows\":12}"),
            phase5_json: Some("{\"popup_visible\":false}"),
            settings_json: Some("{\"search_engine\":\"google\"}"),
            downloads_json: Some("{\"active_count\":0}"),
            extensions_json: Some("{\"enabled\":false}"),
        });
        assert!(!line.contains('\n'));
        assert!(line.contains("\"label\":\"init\""));
        assert!(line.contains("\"windows\":[{\"id\":1,\"active\":true,\"tab_ids\":[1],\"active_tab\":1,\"place\":[2660,239,800,600],\"maximized\":false},{\"id\":2,\"active\":false,\"tab_ids\":[2,3],\"active_tab\":3}]"));
        assert!(line.contains("\"title\":\"Hello \\\"World\\\"\\nLine2\""));
        assert!(line.contains("\"webview2_procs\":0"));
        assert!(line.contains("\"total_pws_mb\":64"));
        assert!(line.contains("\"twitch\":{\"status\":\"live\",\"chat_rows\":12}"));
        assert!(line.contains("\"phase5\":{\"popup_visible\":false}"));
    }

    #[test]
    fn parses_mouse_and_menu_key_commands() {
        assert_eq!(
            parse_script("mouse web back;mouse main right 40 12;post-key down").unwrap(),
            vec![
                ScriptCommand::PostMouse("web".into(), "back".into(), 10, 10),
                ScriptCommand::PostMouse("main".into(), "right".into(), 40, 12),
                ScriptCommand::PostKey('\u{2193}'),
            ]
        );
        assert!(parse_script("mouse tray left").is_err());
        assert!(parse_script("mouse main left 4").is_err());
    }

    #[test]
    fn parses_phase5_script_commands() {
        let cmds = parse_script(
            "type-address rust;address-key down;address-key enter;bookmark-toggle;menu-action history;open-history;history-clear all;zoom in",
        )
        .unwrap();
        assert_eq!(
            cmds,
            vec![
                ScriptCommand::TypeAddress("rust".into()),
                ScriptCommand::AddressKey("down".into()),
                ScriptCommand::AddressKey("enter".into()),
                ScriptCommand::BookmarkToggle,
                ScriptCommand::MenuAction("history".into()),
                ScriptCommand::OpenHistory,
                ScriptCommand::HistoryClear("all".into()),
                ScriptCommand::Zoom("in".into()),
            ]
        );
    }

    #[test]
    fn parses_tab_drag_commands() {
        assert_eq!(
            parse_script("tabdrag 3 -20 400 hold;tabdrag 3 1 2 drop").unwrap(),
            vec![
                ScriptCommand::TabDrag { tab: 3, x: -20, y: 400, end: DragEnd::Hold },
                ScriptCommand::TabDrag { tab: 3, x: 1, y: 2, end: DragEnd::Drop },
            ]
        );
        assert!(parse_script("tabdrag 3 1 2 throw").is_err());
        assert!(parse_script("tabdrag 3 1 drop").is_err());
    }

    #[test]
    fn parses_twitch_script_commands() {
        let cmds = parse_script(
            "twitch-set-quality 720p60;twitch-toggle-pause;twitch-volume 0.5;twitch-open-as-web;twitch-chat-scroll 8;twitch-simulate-fail 2;resize 1000 800;screenshot out.png",
        )
        .unwrap();
        assert_eq!(
            cmds,
            vec![
                ScriptCommand::TwitchSetQuality("720p60".into()),
                ScriptCommand::TwitchTogglePause,
                ScriptCommand::TwitchVolume(0.5),
                ScriptCommand::TwitchOpenAsWeb,
                ScriptCommand::TwitchChatScroll(8),
                ScriptCommand::TwitchSimulateFail(2),
                ScriptCommand::Resize(1000, 800),
                ScriptCommand::Screenshot("out.png".into()),
            ]
        );
        assert_eq!(
            parse_script("newwindow;focuswindow 2;dump w").unwrap(),
            vec![
                ScriptCommand::NewWindow,
                ScriptCommand::FocusWindow(2),
                ScriptCommand::Dump(Some("w".into())),
            ]
        );
        assert!(parse_script("focuswindow abc").is_err());
        assert_eq!(
            parse_script("movetab 3 2;movetab 4 new").unwrap(),
            vec![
                ScriptCommand::MoveTabToWindow { tab: 3, window: Some(2) },
                ScriptCommand::MoveTabToWindow { tab: 4, window: None },
            ]
        );
        assert!(parse_script("movetab 3").is_err());
    }
}
