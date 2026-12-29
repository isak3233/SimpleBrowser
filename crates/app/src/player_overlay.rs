//! Pure layout, hit-testing, interaction state machine, ASS escaping, and vector rendering
//! for the mpv `osd-overlay` (`ass-events`) player controls.
//!
//! No Win32 or libmpv calls live in this module so every layout rule, DPI scale, breakpoint,
//! pointer interaction, cursor policy, and hostile-text escaping case can be unit-tested.

use std::f32::consts::PI;
use std::fmt::Write as _;
use std::time::Duration;

/// Default auto-hide timeout after the last pointer activity (also used for fullscreen cursor hide).
pub const OVERLAY_AUTO_HIDE: Duration = Duration::from_secs(3);

/// Font installed on every Windows system; avoids libass DirectWrite fallback font-collection scans.
pub const OVERLAY_FONT: &str = "Segoe UI";

const VOLUME_WHEEL_STEP: f32 = 0.05;
const MAX_TITLE_CHARS: usize = 96;
const MAX_CHANNEL_CHARS: usize = 40;
const MAX_VIEWERS_CHARS: usize = 32;
const MAX_QUALITY_LABEL_CHARS: usize = 32;
const MAX_QUALITY_ITEMS: usize = 16;

/// Compact playback telemetry shown in the video statistics HUD.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct VideoStats {
    pub resolution: String,
    pub codec: String,
    pub hwdec: String,
    pub buffer_secs: String,
    pub dropped_frames: u64,
}

/// Active submenu inside the player's settings popup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SettingsView {
    #[default]
    Root,
    Quality,
    Advanced,
    Shortcuts,
}

/// Action triggered by clicking a row inside the settings popup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingsRowAction {
    OpenQuality,
    OpenAdvanced,
    OpenShortcuts,
    PopoutPlayer,
    SelectQuality(String),
    ToggleLowLatency,
    ToggleVideoStats,
    InfoOnly,
}

/// One laid-out row inside the settings popup.
#[derive(Debug, Clone, PartialEq)]
pub struct SettingsMenuRow {
    pub rect: Rect,
    pub label: String,
    pub value: String,
    pub checked: bool,
    pub action: SettingsRowAction,
}

/// Observed stream event marker displayed along the bottom timeline strip.
#[derive(Debug, Clone, PartialEq)]
pub struct StreamMarker {
    pub label: String,
    /// Normalized position in `0.0..=1.0` along the stream timeline strip.
    pub position: f32,
}

/// State pushed from the browser / Twitch controller into the player's OSD overlay.
#[derive(Debug, Clone, PartialEq)]
pub struct OverlayState {
    pub playing: bool,
    pub muted: bool,
    pub volume: f32,
    pub qualities: Vec<(String, String)>,
    pub quality_id: String,
    pub auto_quality: bool,
    pub low_latency: bool,
    pub show_stats: bool,
    pub video_stats: Option<VideoStats>,
    pub fullscreen: bool,
    pub theater: bool,
    pub live: bool,
    pub title: String,
    pub channel: String,
    pub viewers: String,
    pub markers: Vec<StreamMarker>,
}

impl Default for OverlayState {
    fn default() -> Self {
        Self {
            playing: false,
            muted: false,
            volume: 1.0,
            qualities: Vec::new(),
            quality_id: String::new(),
            auto_quality: true,
            low_latency: true,
            show_stats: false,
            video_stats: None,
            fullscreen: false,
            theater: false,
            live: false,
            title: String::new(),
            channel: String::new(),
            viewers: String::new(),
            markers: Vec::new(),
        }
    }
}

/// Actions emitted by the overlay when the user interacts with the player surface.
#[derive(Debug, Clone, PartialEq)]
pub enum OverlayAction {
    TogglePause,
    ToggleMute,
    SetVolume(f32),
    SelectQuality(String),
    ToggleLowLatency,
    ToggleVideoStats,
    PopoutPlayer,
    CreateClip,
    ToggleFullscreen,
    ToggleTheater,
    OpenQualityMenu(bool),
    /// The wheel turned over the video away from the volume control, in wheel deltas
    /// (120 a notch, positive is up): the page under the video scrolls.
    ScrollPage(i32),
}

/// Physical pixel dimensions and DPI scale factor (`dpi / 96.0`) of the mpv child window.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OverlayViewport {
    pub width: i32,
    pub height: i32,
    pub dpi_scale: f32,
}

impl Default for OverlayViewport {
    fn default() -> Self {
        Self {
            width: 0,
            height: 0,
            dpi_scale: 1.0,
        }
    }
}

impl OverlayViewport {
    pub fn clamped_scale(self) -> f32 {
        if self.dpi_scale.is_finite() && self.dpi_scale > 0.0 {
            self.dpi_scale.clamp(0.5, 4.0)
        } else {
            1.0
        }
    }

    pub fn is_valid(self) -> bool {
        self.width > 0 && self.height > 0
    }
}

/// Axis-aligned rectangle in physical pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    pub fn right(self) -> f32 {
        self.x + self.w
    }

    pub fn bottom(self) -> f32 {
        self.y + self.h
    }

    pub fn center_x(self) -> f32 {
        self.x + self.w * 0.5
    }

    pub fn center_y(self) -> f32 {
        self.y + self.h * 0.5
    }

    pub fn contains(self, px: f32, py: f32) -> bool {
        self.w > 0.0
            && self.h > 0.0
            && px >= self.x
            && px < self.x + self.w
            && py >= self.y
            && py < self.y + self.h
    }

    pub fn intersects(self, other: Self) -> bool {
        self.w > 0.0
            && self.h > 0.0
            && other.w > 0.0
            && other.h > 0.0
            && self.x < other.right()
            && self.right() > other.x
            && self.y < other.bottom()
            && self.bottom() > other.y
    }
}

/// Interactive hit-test targets on the overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HitTarget {
    PlayPause,
    VolumeButton,
    VolumeSlider,
    Clip,
    Settings,
    Theater,
    Fullscreen,
    Marker(usize),
    SettingsHeader,
    SettingsRow(usize),
    QualityMenuBackdrop,
    CenterPlay,
}

impl HitTarget {
    /// True when the pointer should switch to the hand cursor.
    pub fn is_clickable(self) -> bool {
        !matches!(self, Self::QualityMenuBackdrop | Self::Marker(_))
    }
}

/// Computed physical-pixel layout for all visible overlay elements.
#[derive(Debug, Clone, PartialEq)]
pub struct OverlayLayout {
    pub viewport: OverlayViewport,
    pub scale: f32,
    pub controls_visible: bool,
    pub bottom_scrim: Option<Rect>,
    pub top_scrim: Option<Rect>,
    pub play_pause: Option<Rect>,
    pub volume_button: Option<Rect>,
    pub volume_slider_hit: Option<Rect>,
    pub volume_slider_track: Option<Rect>,
    pub volume_hover_zone: Option<Rect>,
    pub clip: Option<Rect>,
    pub settings: Option<Rect>,
    pub theater: Option<Rect>,
    pub fullscreen: Option<Rect>,
    pub marker_track: Option<Rect>,
    pub marker_dots: Vec<(Rect, usize)>,
    pub center_play: Option<Rect>,
    pub live_badge: Option<Rect>,
    pub viewers_anchor: Option<(f32, f32, f32)>, // (x, center_y, max_w)
    pub top_title_area: Option<Rect>,
    pub quality_menu: Option<QualityMenuLayout>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct QualityMenuLayout {
    pub view: SettingsView,
    pub panel: Rect,
    pub header: Rect,
    pub header_back: bool,
    pub rows: Vec<SettingsMenuRow>,
}

impl OverlayLayout {
    pub fn compute(
        viewport: OverlayViewport,
        state: &OverlayState,
        controls_visible: bool,
        volume_expanded: bool,
        quality_menu_open: bool,
    ) -> Self {
        Self::compute_view(
            viewport,
            state,
            controls_visible,
            volume_expanded,
            quality_menu_open,
            SettingsView::Root,
        )
    }

    pub fn compute_view(
        viewport: OverlayViewport,
        state: &OverlayState,
        controls_visible: bool,
        volume_expanded: bool,
        quality_menu_open: bool,
        settings_view: SettingsView,
    ) -> Self {
        let scale = viewport.clamped_scale();
        let vw = viewport.width.max(0) as f32;
        let vh = viewport.height.max(0) as f32;

        let mut layout = Self {
            viewport,
            scale,
            controls_visible,
            bottom_scrim: None,
            top_scrim: None,
            play_pause: None,
            volume_button: None,
            volume_slider_hit: None,
            volume_slider_track: None,
            volume_hover_zone: None,
            clip: None,
            settings: None,
            theater: None,
            fullscreen: None,
            marker_track: None,
            marker_dots: Vec::new(),
            center_play: None,
            live_badge: None,
            viewers_anchor: None,
            top_title_area: None,
            quality_menu: None,
        };

        if !viewport.is_valid() {
            return layout;
        }

        let logical_w = vw / scale;
        let logical_h = vh / scale;
        let px = |logical: f32| (logical * scale).round();

        // Large center play button whenever paused / awaiting play.
        if !state.playing {
            let max_diam = (logical_w * 0.42).min(logical_h * 0.45).max(28.0);
            let diam_logical = 68.0_f32.min(max_diam);
            let diam = px(diam_logical).min(vw).min(vh);
            if diam >= 16.0 {
                let cx = ((vw - diam) * 0.5).floor();
                let cy = ((vh - diam) * 0.5).floor();
                layout.center_play = Some(Rect::new(cx, cy, diam, diam));
            }
        }

        if !controls_visible {
            return layout;
        }

        // Bottom gradient scrim and bar geometry.
        let btn_logical = if logical_h < 90.0 { 24.0 } else { 30.0 };
        let btn_size = px(btn_logical).min(vw.max(1.0)).min(vh.max(1.0));
        let gap = px(4.0);
        let pad_x = px(if logical_w < 320.0 { 6.0 } else { 10.0 });
        let pad_bottom = px(if logical_h < 90.0 { 4.0 } else { 8.0 });
        let bar_y = (vh - pad_bottom - btn_size).max(0.0);

        let scrim_h = px(92.0)
            .min((vh * 0.48).round())
            .max(btn_size + pad_bottom * 2.0)
            .min(vh);
        layout.bottom_scrim = Some(Rect::new(0.0, (vh - scrim_h).max(0.0), vw, scrim_h));

        // Responsive visibility rules for small windows (>= 300 logical px hides least important).
        let show_fullscreen = logical_w >= 90.0;
        let show_theater = !state.fullscreen && logical_w >= 360.0;
        let show_settings = logical_w >= 210.0;
        let show_clip = state.live && logical_w >= 420.0;
        let show_volume = logical_w >= 160.0;
        let slider_logical_w = if logical_w >= 460.0 {
            84.0
        } else if logical_w >= 360.0 {
            64.0
        } else if logical_w >= 300.0 {
            52.0
        } else {
            0.0
        };

        // Right-aligned controls (placed right-to-left).
        let mut right_cursor = (vw - pad_x).max(0.0);
        if show_fullscreen && right_cursor >= btn_size {
            let x = (right_cursor - btn_size).max(0.0);
            layout.fullscreen = Some(Rect::new(x, bar_y, btn_size, btn_size));
            right_cursor = x - gap;
        }
        if show_theater && right_cursor >= btn_size {
            let x = (right_cursor - btn_size).max(0.0);
            layout.theater = Some(Rect::new(x, bar_y, btn_size, btn_size));
            right_cursor = x - gap;
        }
        if show_settings && right_cursor >= btn_size {
            let x = (right_cursor - btn_size).max(0.0);
            layout.settings = Some(Rect::new(x, bar_y, btn_size, btn_size));
            right_cursor = x - gap;
        }
        if show_clip && right_cursor >= btn_size {
            let x = (right_cursor - btn_size).max(0.0);
            layout.clip = Some(Rect::new(x, bar_y, btn_size, btn_size));
            right_cursor = x - gap;
        }

        // Stream markers strip directly above the bottom control row.
        if state.live && !state.markers.is_empty() && logical_w >= 260.0 && logical_h >= 120.0 {
            let track_h = px(3.0).max(2.0);
            let track_y = (bar_y - px(9.0) - track_h).max(0.0);
            let track_w = (vw - pad_x * 2.0).max(1.0);
            layout.marker_track = Some(Rect::new(pad_x, track_y, track_w, track_h));
            let dot_sz = px(10.0).max(6.0);
            for (idx, m) in state.markers.iter().take(16).enumerate() {
                let pos = if m.position.is_finite() {
                    m.position.clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let cx = pad_x + track_w * pos;
                let cy = track_y + track_h * 0.5;
                let max_x = (vw - pad_x - dot_sz).max(pad_x);
                let dx = (cx - dot_sz * 0.5).clamp(pad_x, max_x);
                let dy = (cy - dot_sz * 0.5).max(0.0);
                layout.marker_dots.push((Rect::new(dx, dy, dot_sz, dot_sz), idx));
            }
        }

        // Left-aligned controls (placed left-to-right, guaranteed never to overlap right group).
        let mut left_cursor = pad_x;
        let left_limit = right_cursor.max(left_cursor);
        if left_cursor + btn_size <= left_limit + 0.5 || layout.fullscreen.is_none() {
            let x = left_cursor.min((vw - btn_size).max(0.0));
            layout.play_pause = Some(Rect::new(x, bar_y, btn_size, btn_size));
            left_cursor = x + btn_size + gap;
        }

        if show_volume && left_cursor + btn_size <= left_limit + 0.5 {
            let vol_btn = Rect::new(left_cursor, bar_y, btn_size, btn_size);
            layout.volume_button = Some(vol_btn);
            left_cursor = vol_btn.right() + gap;

            let avail_slider = left_limit - left_cursor;
            let want_slider = px(slider_logical_w);
            let can_show_slider = want_slider > 0.0 && avail_slider >= px(36.0);
            if can_show_slider {
                let sw = want_slider.min(avail_slider);
                let slider_hit = Rect::new(left_cursor, bar_y, sw, btn_size);
                layout.volume_hover_zone = Some(Rect::new(
                    vol_btn.x,
                    bar_y,
                    slider_hit.right() - vol_btn.x,
                    btn_size,
                ));
                if volume_expanded {
                    let track_pad = px(6.0).min(sw * 0.2);
                    let track_h = px(4.0).max(2.0);
                    let track_w = (sw - track_pad * 2.0).max(4.0);
                    let track_y = bar_y + ((btn_size - track_h) * 0.5).round();
                    layout.volume_slider_hit = Some(slider_hit);
                    layout.volume_slider_track = Some(Rect::new(
                        left_cursor + track_pad,
                        track_y,
                        track_w,
                        track_h,
                    ));
                }
            } else {
                layout.volume_hover_zone = Some(vol_btn);
            }
        }

        // Top bar (LIVE badge, viewer count, and channel/title in fullscreen).
        let has_live = state.live;
        let has_viewers = has_live && !state.viewers.trim().is_empty() && logical_w >= 240.0;
        let has_fs_meta = state.fullscreen
            && (!state.channel.trim().is_empty() || !state.title.trim().is_empty())
            && logical_w >= 260.0;
        let show_top = (has_live || has_fs_meta) && logical_h >= 110.0;

        if show_top {
            let top_pad_x = px(14.0).min(vw * 0.08);
            let top_pad_y = px(12.0).min(vh * 0.08);
            let top_scrim_h = px(if has_fs_meta { 92.0 } else { 64.0 })
                .min((vh * 0.36).round())
                .min(bar_y);
            if top_scrim_h > 0.0 {
                layout.top_scrim = Some(Rect::new(0.0, 0.0, vw, top_scrim_h));
            }

            let mut right_limit = vw - top_pad_x;
            let row_h = px(20.0);
            if has_live {
                let badge_w = px(42.0).min((vw - top_pad_x * 2.0).max(24.0));
                let badge_x = (vw - top_pad_x - badge_w).max(top_pad_x);
                let badge = Rect::new(badge_x, top_pad_y, badge_w, row_h);
                layout.live_badge = Some(badge);
                right_limit = (badge.x - px(10.0)).max(top_pad_x);
            }

            if has_viewers {
                let max_w = (right_limit - top_pad_x).max(0.0);
                if max_w >= px(40.0) {
                    layout.viewers_anchor = Some((top_pad_x, top_pad_y + row_h * 0.5, max_w));
                }
            }

            if has_fs_meta {
                let (title_y, title_w) = if has_viewers {
                    (top_pad_y + row_h + px(6.0), (vw - top_pad_x * 2.0).max(0.0))
                } else {
                    (top_pad_y, (right_limit - top_pad_x).max(0.0))
                };
                let title_h = px(22.0);
                if title_w >= px(80.0) && title_y + title_h < bar_y {
                    layout.top_title_area = Some(Rect::new(top_pad_x, title_y, title_w, title_h));
                }
            }
        }

        // Settings / quality menu popup anchored above the settings cog.
        if quality_menu_open && let Some(cog) = layout.settings {
            let margin = px(8.0);
            let header_h = px(28.0);
            let row_h = px(28.0);
            let pad_v = px(4.0);
            let avail_h = (bar_y - margin * 2.0).max(0.0);
            let max_rows = (((avail_h - header_h - pad_v * 2.0) / row_h).floor() as usize)
                .min(MAX_QUALITY_ITEMS);

            let current_q_label = if state.auto_quality {
                "Automatisk".to_string()
            } else {
                state
                    .qualities
                    .iter()
                    .find(|(id, _)| *id == state.quality_id)
                    .map(|(id, raw)| display_quality_label(id, raw))
                    .unwrap_or_else(|| "Automatisk".to_string())
            };

            type RawMenuRow = (String, String, bool, SettingsRowAction);
            let (panel_logical_w, header_back, raw_rows): (f32, bool, Vec<RawMenuRow>) =
                match settings_view {
                SettingsView::Root => (
                    224.0,
                    false,
                    vec![
                        (
                            "Kvalitet".into(),
                            current_q_label,
                            false,
                            SettingsRowAction::OpenQuality,
                        ),
                        (
                            "Avancerat".into(),
                            "›".into(),
                            false,
                            SettingsRowAction::OpenAdvanced,
                        ),
                        (
                            "Kortkommandon".into(),
                            "›".into(),
                            false,
                            SettingsRowAction::OpenShortcuts,
                        ),
                        (
                            "Pop-out-spelare".into(),
                            String::new(),
                            false,
                            SettingsRowAction::PopoutPlayer,
                        ),
                    ],
                ),
                SettingsView::Quality => {
                    let mut rows = vec![(
                        "Automatisk".to_string(),
                        String::new(),
                        state.auto_quality,
                        SettingsRowAction::SelectQuality("auto".into()),
                    )];
                    let mut non_auto: Vec<(String, String)> = state
                        .qualities
                        .iter()
                        .filter(|(id, _)| !id.eq_ignore_ascii_case("auto"))
                        .cloned()
                        .collect();
                    if max_rows > 1 && non_auto.len() > max_rows - 1 {
                        let idxs = select_visible_quality_indices(
                            &non_auto,
                            &state.quality_id,
                            max_rows - 1,
                        );
                        non_auto = idxs
                            .into_iter()
                            .filter_map(|i| non_auto.get(i).cloned())
                            .collect();
                    }
                    for (id, raw) in non_auto {
                        let label = display_quality_label(&id, &raw);
                        let checked = !state.auto_quality && id == state.quality_id;
                        rows.push((label, String::new(), checked, SettingsRowAction::SelectQuality(id)));
                    }
                    (208.0, true, rows)
                }
                SettingsView::Advanced => (
                    224.0,
                    true,
                    vec![
                        (
                            "Låg latens".into(),
                            if state.low_latency { "På" } else { "Av" }.into(),
                            state.low_latency,
                            SettingsRowAction::ToggleLowLatency,
                        ),
                        (
                            "Videostatistik".into(),
                            if state.show_stats { "På" } else { "Av" }.into(),
                            state.show_stats,
                            SettingsRowAction::ToggleVideoStats,
                        ),
                    ],
                ),
                SettingsView::Shortcuts => (
                    246.0,
                    true,
                    vec![
                        ("Spela / Pausa".into(), "Mellanslag".into(), false, SettingsRowAction::InfoOnly),
                        ("Ljud på / av".into(), "M".into(), false, SettingsRowAction::InfoOnly),
                        ("Helskärm".into(), "F".into(), false, SettingsRowAction::InfoOnly),
                        ("Teaterläge".into(), "Alt+T".into(), false, SettingsRowAction::InfoOnly),
                        ("Skapa klipp".into(), "Alt+X".into(), false, SettingsRowAction::InfoOnly),
                        ("Avsluta läge".into(), "Esc".into(), false, SettingsRowAction::InfoOnly),
                        ("Volym".into(), "Mushjul".into(), false, SettingsRowAction::InfoOnly),
                    ],
                ),
            };

            let row_count = raw_rows.len().min(max_rows);
            if row_count > 0 {
                let panel_w = px(panel_logical_w).min((vw - margin * 2.0).max(px(120.0)).min(vw));
                let panel_h = header_h + pad_v * 2.0 + row_h * (row_count as f32);
                let panel_x = (cog.right() - panel_w)
                    .clamp(
                        margin.min((vw - panel_w).max(0.0)),
                        (vw - panel_w - margin).max(0.0),
                    )
                    .max(0.0);
                let panel_y = (bar_y - margin - panel_h)
                    .max(margin.min((bar_y - panel_h).max(0.0)))
                    .max(0.0);
                let panel = Rect::new(panel_x, panel_y, panel_w.min(vw), panel_h.min(bar_y));
                let header = Rect::new(panel.x, panel.y, panel.w, header_h.min(panel.h));

                let mut rows = Vec::with_capacity(row_count);
                for (slot, (label, value, checked, action)) in
                    raw_rows.into_iter().take(row_count).enumerate()
                {
                    let iy = panel.y + header_h + pad_v + (slot as f32) * row_h;
                    if iy + row_h <= panel.bottom() + 0.5 {
                        rows.push(SettingsMenuRow {
                            rect: Rect::new(panel.x, iy, panel.w, row_h),
                            label,
                            value,
                            checked,
                            action,
                        });
                    }
                }

                layout.quality_menu = Some(QualityMenuLayout {
                    view: settings_view,
                    panel,
                    header,
                    header_back,
                    rows,
                });
            }
        }

        // Hide center play hit target if the quality menu overlaps it on tiny viewports.
        if let (Some(cp), Some(qm)) = (layout.center_play, layout.quality_menu.as_ref())
            && cp.intersects(qm.panel)
        {
            layout.center_play = None;
        }

        layout
    }

    /// Hit-tests physical client coordinates `(px, py)`.
    pub fn hit_test(&self, px: f32, py: f32) -> Option<HitTarget> {
        if let Some(qm) = &self.quality_menu {
            if qm.header_back && qm.header.contains(px, py) {
                return Some(HitTarget::SettingsHeader);
            }
            for (idx, row) in qm.rows.iter().enumerate() {
                if row.rect.contains(px, py) {
                    return Some(if row.action == SettingsRowAction::InfoOnly {
                        HitTarget::QualityMenuBackdrop
                    } else {
                        HitTarget::SettingsRow(idx)
                    });
                }
            }
            if qm.panel.contains(px, py) {
                return Some(HitTarget::QualityMenuBackdrop);
            }
        }

        if let Some(r) = self.play_pause
            && r.contains(px, py)
        {
            return Some(HitTarget::PlayPause);
        }
        if let Some(r) = self.volume_button
            && r.contains(px, py)
        {
            return Some(HitTarget::VolumeButton);
        }
        if let Some(r) = self.volume_slider_hit
            && r.contains(px, py)
        {
            return Some(HitTarget::VolumeSlider);
        }
        if let Some(r) = self.clip
            && r.contains(px, py)
        {
            return Some(HitTarget::Clip);
        }
        if let Some(r) = self.settings
            && r.contains(px, py)
        {
            return Some(HitTarget::Settings);
        }
        if let Some(r) = self.theater
            && r.contains(px, py)
        {
            return Some(HitTarget::Theater);
        }
        if let Some(r) = self.fullscreen
            && r.contains(px, py)
        {
            return Some(HitTarget::Fullscreen);
        }
        for &(r, idx) in &self.marker_dots {
            if r.contains(px, py) {
                return Some(HitTarget::Marker(idx));
            }
        }
        if let Some(r) = self.center_play
            && r.contains(px, py)
        {
            return Some(HitTarget::CenterPlay);
        }

        None
    }

    pub fn is_in_volume_hover_zone(&self, px: f32, py: f32) -> bool {
        self.volume_hover_zone
            .is_some_and(|zone| zone.contains(px, py))
    }

    pub fn volume_ratio_from_x(&self, px: f32) -> Option<f32> {
        let track = self.volume_slider_track?;
        if track.w <= 0.0 {
            return None;
        }
        Some(((px - track.x) / track.w).clamp(0.0, 1.0))
    }

    /// Returns all interactive button/item hit rectangles (used by tests to verify non-overlap).
    #[cfg(test)]
    pub fn interactive_rects(&self) -> Vec<Rect> {
        let mut out = Vec::new();
        for r in [
            self.play_pause,
            self.volume_button,
            self.volume_slider_hit,
            self.clip,
            self.settings,
            self.theater,
            self.fullscreen,
            self.center_play,
        ]
        .into_iter()
        .flatten()
        {
            out.push(r);
        }
        if let Some(qm) = &self.quality_menu {
            for row in &qm.rows {
                out.push(row.rect);
            }
        }
        out
    }
}

fn select_visible_quality_indices(
    qualities: &[(String, String)],
    selected_id: &str,
    max_rows: usize,
) -> Vec<usize> {
    if qualities.len() <= max_rows {
        return (0..qualities.len()).collect();
    }
    let mut indices: Vec<usize> = (0..max_rows).collect();
    if let Some(sel) = qualities.iter().position(|(id, _)| id == selected_id)
        && sel >= max_rows
        && !indices.is_empty()
    {
        *indices.last_mut().unwrap() = sel;
    }
    indices
}

/// Desired mouse cursor over the mpv child window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorState {
    Arrow,
    Hand,
    Hidden,
}

/// Timer update requested by the overlay state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimerCommand {
    Keep,
    Start(Duration),
    Stop,
}

/// Mouse capture update requested by the overlay state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureCommand {
    Keep,
    Acquire,
    Release,
}

/// What should be sent to mpv's `osd-overlay` command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenderDelta {
    Unchanged,
    Clear,
    Draw {
        res_x: i32,
        res_y: i32,
        ass_data: String,
    },
}

/// Pure output of an overlay event, applied by `player.rs` after dropping any `RefCell` borrows.
#[derive(Debug, Clone, PartialEq)]
pub struct OverlayOutput {
    pub actions: Vec<OverlayAction>,
    pub render: RenderDelta,
    pub timer: TimerCommand,
    pub cursor: CursorState,
    pub capture: CaptureCommand,
    pub trigger_legacy_double_click: bool,
}

impl Default for OverlayOutput {
    fn default() -> Self {
        Self {
            actions: Vec::new(),
            render: RenderDelta::Unchanged,
            timer: TimerCommand::Keep,
            cursor: CursorState::Arrow,
            capture: CaptureCommand::Keep,
            trigger_legacy_double_click: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SentOverlay {
    res_x: i32,
    res_y: i32,
    ass_data: String,
}

/// Pure interaction and rendering state machine for one `MpvPlayer`.
pub struct OverlayController {
    enabled: bool,
    window_visible: bool,
    viewport: OverlayViewport,
    state: OverlayState,
    controls_visible: bool,
    hover_target: Option<HitTarget>,
    pressed_target: Option<HitTarget>,
    volume_expanded: bool,
    dragging_volume: bool,
    quality_menu_open: bool,
    settings_view: SettingsView,
    cursor_hidden: bool,
    /// The latest press picked a quality, so the menu under it is gone.
    picked_quality: bool,
    last_mouse_pos: Option<(f32, f32)>,
    last_sent: Option<SentOverlay>,
}

impl OverlayController {
    pub fn new(viewport: OverlayViewport) -> Self {
        Self {
            enabled: false,
            window_visible: true,
            viewport,
            state: OverlayState::default(),
            controls_visible: false,
            hover_target: None,
            pressed_target: None,
            volume_expanded: false,
            dragging_volume: false,
            quality_menu_open: false,
            settings_view: SettingsView::Root,
            cursor_hidden: false,
            picked_quality: false,
            last_mouse_pos: None,
            last_sent: None,
        }
    }

    #[allow(dead_code)]
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    #[allow(dead_code)]
    pub fn is_controls_visible(&self) -> bool {
        self.controls_visible
    }

    #[allow(dead_code)]
    pub fn is_quality_menu_open(&self) -> bool {
        self.quality_menu_open
    }

    #[allow(dead_code)]
    pub fn is_cursor_hidden(&self) -> bool {
        self.cursor_hidden
    }

    #[allow(dead_code)]
    pub fn is_dragging_volume(&self) -> bool {
        self.dragging_volume
    }

    pub fn cursor_state(&self) -> CursorState {
        if self.enabled && self.window_visible && self.cursor_hidden {
            return CursorState::Hidden;
        }
        if !self.enabled || !self.window_visible {
            return CursorState::Arrow;
        }
        if self.dragging_volume || self.hover_target.is_some_and(HitTarget::is_clickable) {
            CursorState::Hand
        } else {
            CursorState::Arrow
        }
    }

    pub fn layout(&self) -> OverlayLayout {
        OverlayLayout::compute_view(
            self.viewport,
            &self.state,
            self.controls_visible,
            self.volume_expanded || self.dragging_volume,
            self.quality_menu_open,
            self.settings_view,
        )
    }

    pub fn set_enabled(&mut self, enabled: bool) -> OverlayOutput {
        if self.enabled == enabled {
            return self.idle_output();
        }
        self.enabled = enabled;
        let mut out = OverlayOutput::default();
        if !enabled {
            let had_capture = self.dragging_volume;
            self.reset_transient_state(&mut out.actions);
            self.cursor_hidden = false;
            out.timer = TimerCommand::Stop;
            if had_capture {
                out.capture = CaptureCommand::Release;
            }
        }
        out.render = self.compute_render_delta();
        out.cursor = self.cursor_state();
        out
    }

    pub fn set_window_visible(&mut self, visible: bool) -> OverlayOutput {
        if self.window_visible == visible {
            return self.idle_output();
        }
        self.window_visible = visible;
        let mut out = OverlayOutput::default();
        if !visible {
            let had_capture = self.dragging_volume;
            self.reset_transient_state(&mut out.actions);
            self.cursor_hidden = false;
            self.last_mouse_pos = None;
            out.timer = TimerCommand::Stop;
            if had_capture {
                out.capture = CaptureCommand::Release;
            }
        }
        out.render = self.compute_render_delta();
        out.cursor = self.cursor_state();
        out
    }

    pub fn set_viewport(&mut self, viewport: OverlayViewport) -> OverlayOutput {
        if self.viewport == viewport {
            return self.idle_output();
        }
        self.viewport = viewport;
        let mut out = OverlayOutput::default();
        if !self.enabled || !self.window_visible {
            out.cursor = self.cursor_state();
            return out;
        }
        if let Some((mx, my)) = self.last_mouse_pos {
            let layout = self.layout();
            self.hover_target = layout.hit_test(mx, my);
            if !self.dragging_volume {
                self.volume_expanded =
                    self.controls_visible && layout.is_in_volume_hover_zone(mx, my);
            }
        }
        out.render = self.compute_render_delta();
        out.cursor = self.cursor_state();
        out
    }

    pub fn set_state(&mut self, mut state: OverlayState) -> OverlayOutput {
        if !state.volume.is_finite() {
            state.volume = 1.0;
        } else {
            state.volume = state.volume.clamp(0.0, 1.0);
        }
        let mut out = OverlayOutput::default();
        // While the user drags the slider, a late state from the player must not move the thumb.
        if self.dragging_volume {
            state.volume = self.state.volume;
            state.muted = self.state.muted;
        }
        let entered_fullscreen = !self.state.fullscreen && state.fullscreen;
        let exited_fullscreen = self.state.fullscreen && !state.fullscreen;
        if self.state == state {
            out.cursor = self.cursor_state();
            return out;
        }
        // Item indices refer to the old list.
        if self.state.qualities != state.qualities {
            if matches!(self.hover_target, Some(HitTarget::SettingsRow(_))) {
                self.hover_target = None;
            }
            if matches!(self.pressed_target, Some(HitTarget::SettingsRow(_))) {
                self.pressed_target = None;
            }
        }
        self.state = state;

        if exited_fullscreen && self.cursor_hidden {
            self.cursor_hidden = false;
        }

        if !self.enabled || !self.window_visible {
            out.cursor = self.cursor_state();
            return out;
        }

        // Entering fullscreen with the pointer at rest: no move will come, yet the cursor must go.
        if entered_fullscreen {
            self.controls_visible = true;
            out.timer = if self.quality_menu_open {
                TimerCommand::Stop
            } else {
                TimerCommand::Start(OVERLAY_AUTO_HIDE)
            };
        }
        out.render = self.compute_render_delta();
        out.cursor = self.cursor_state();
        out
    }

    #[allow(dead_code)]
    pub fn show_for(&mut self, duration: Duration) -> OverlayOutput {
        let mut out = OverlayOutput::default();
        if !self.enabled || !self.window_visible {
            out.cursor = self.cursor_state();
            return out;
        }
        self.controls_visible = true;
        out.timer = if self.quality_menu_open || self.dragging_volume {
            TimerCommand::Stop
        } else {
            TimerCommand::Start(duration.max(Duration::from_millis(50)))
        };
        out.render = self.compute_render_delta();
        out.cursor = self.cursor_state();
        out
    }

    pub fn on_mouse_move(&mut self, px: f32, py: f32) -> OverlayOutput {
        let mut out = OverlayOutput::default();
        // Windows also sends moves when a window changes under a pointer that is at rest.
        if self.last_mouse_pos == Some((px, py)) && !self.dragging_volume {
            return self.idle_output();
        }
        self.last_mouse_pos = Some((px, py));
        if !self.enabled || !self.window_visible {
            out.cursor = self.cursor_state();
            return out;
        }

        self.controls_visible = true;
        self.cursor_hidden = false;

        if self.dragging_volume {
            self.volume_expanded = true;
            let layout = self.layout();
            self.hover_target = Some(HitTarget::VolumeSlider);
            if let Some(ratio) = layout.volume_ratio_from_x(px) {
                self.apply_local_volume(ratio, &mut out.actions);
            }
            out.timer = TimerCommand::Stop;
            out.render = self.compute_render_delta();
            out.cursor = self.cursor_state();
            return out;
        }

        // First compute with current expansion to see if pointer stays in or enters volume zone.
        let layout_before = self.layout();
        let in_vol_zone = layout_before.is_in_volume_hover_zone(px, py);
        if self.volume_expanded != in_vol_zone {
            self.volume_expanded = in_vol_zone;
        }
        let layout = self.layout();
        self.hover_target = layout.hit_test(px, py);

        // If cursor is now hovering over a newly-appearing quality menu item on top of volume zone,
        // keep volume collapsed.
        if matches!(
            self.hover_target,
            Some(
                HitTarget::SettingsHeader
                    | HitTarget::SettingsRow(_)
                    | HitTarget::QualityMenuBackdrop
            )
        ) {
            self.volume_expanded = false;
        }

        out.timer = if self.quality_menu_open {
            TimerCommand::Stop
        } else {
            TimerCommand::Start(OVERLAY_AUTO_HIDE)
        };
        out.render = self.compute_render_delta();
        out.cursor = self.cursor_state();
        out
    }

    pub fn on_mouse_leave(&mut self) -> OverlayOutput {
        let mut out = OverlayOutput::default();
        self.last_mouse_pos = None;
        self.cursor_hidden = false;
        if !self.enabled || !self.window_visible {
            out.cursor = self.cursor_state();
            return out;
        }
        if self.dragging_volume {
            // Keep dragging smoothly while captured even when the cursor leaves the child rect.
            out.cursor = self.cursor_state();
            return out;
        }
        self.reset_transient_state(&mut out.actions);
        out.timer = TimerCommand::Stop;
        out.render = self.compute_render_delta();
        out.cursor = self.cursor_state();
        out
    }

    pub fn on_left_down(&mut self, px: f32, py: f32) -> OverlayOutput {
        let mut out = OverlayOutput::default();
        self.picked_quality = false;
        self.last_mouse_pos = Some((px, py));
        if !self.enabled || !self.window_visible {
            out.cursor = self.cursor_state();
            return out;
        }

        let was_visible = self.controls_visible;
        self.controls_visible = true;
        self.cursor_hidden = false;

        // If controls were already visible, hit-test against them; if hidden, still allow CenterPlay.
        let mut layout = if was_visible {
            self.layout()
        } else {
            OverlayLayout::compute(self.viewport, &self.state, false, false, false)
        };
        if was_visible
            && !self.volume_expanded
            && layout.is_in_volume_hover_zone(px, py)
            && !matches!(
                layout.hit_test(px, py),
                Some(
                    HitTarget::SettingsHeader
                        | HitTarget::SettingsRow(_)
                        | HitTarget::QualityMenuBackdrop
                        | HitTarget::VolumeButton
                )
            )
        {
            self.volume_expanded = true;
            layout = self.layout();
        }
        let target = layout.hit_test(px, py);
        self.hover_target = target;

        // A press outside the quality menu closes it (the cog toggles it on release).
        if self.quality_menu_open
            && !matches!(
                target,
                Some(
                    HitTarget::SettingsHeader
                        | HitTarget::SettingsRow(_)
                        | HitTarget::QualityMenuBackdrop
                        | HitTarget::Settings
                )
            )
        {
            self.quality_menu_open = false;
            self.settings_view = SettingsView::Root;
            out.actions.push(OverlayAction::OpenQualityMenu(false));
        }

        match target {
            Some(HitTarget::VolumeSlider) => {
                self.dragging_volume = true;
                self.volume_expanded = true;
                self.pressed_target = Some(HitTarget::VolumeSlider);
                if let Some(ratio) = layout.volume_ratio_from_x(px) {
                    self.apply_local_volume(ratio, &mut out.actions);
                }
                out.capture = CaptureCommand::Acquire;
                out.timer = TimerCommand::Stop;
            }
            Some(HitTarget::QualityMenuBackdrop) => {
                self.pressed_target = None;
                out.timer = TimerCommand::Stop;
            }
            Some(t) => {
                self.pressed_target = Some(t);
                out.timer = if self.quality_menu_open {
                    TimerCommand::Stop
                } else {
                    TimerCommand::Start(OVERLAY_AUTO_HIDE)
                };
            }
            None => {
                self.pressed_target = None;
                out.timer = TimerCommand::Start(OVERLAY_AUTO_HIDE);
            }
        }

        out.render = self.compute_render_delta();
        out.cursor = self.cursor_state();
        out
    }

    pub fn on_left_up(&mut self, px: f32, py: f32) -> OverlayOutput {
        let mut out = OverlayOutput::default();
        self.last_mouse_pos = Some((px, py));
        if !self.enabled || !self.window_visible {
            out.cursor = self.cursor_state();
            return out;
        }

        if self.dragging_volume {
            let layout = self.layout();
            if let Some(ratio) = layout.volume_ratio_from_x(px) {
                self.apply_local_volume(ratio, &mut out.actions);
            }
            self.dragging_volume = false;
            self.pressed_target = None;
            self.volume_expanded = layout.is_in_volume_hover_zone(px, py);
            self.hover_target = self.layout().hit_test(px, py);
            out.capture = CaptureCommand::Release;
            let outside = px < 0.0
                || py < 0.0
                || px >= self.viewport.width as f32
                || py >= self.viewport.height as f32;
            if outside {
                // The leave that happened during the drag was held back; act on it now.
                self.last_mouse_pos = None;
                self.reset_transient_state(&mut out.actions);
                out.timer = TimerCommand::Stop;
                out.render = self.compute_render_delta();
                out.cursor = self.cursor_state();
                return out;
            }
            out.timer = if self.quality_menu_open {
                TimerCommand::Stop
            } else {
                TimerCommand::Start(OVERLAY_AUTO_HIDE)
            };
            out.render = self.compute_render_delta();
            out.cursor = self.cursor_state();
            return out;
        }

        let pressed = self.pressed_target.take();
        let layout = self.layout();
        let released = layout.hit_test(px, py);
        self.hover_target = released;

        if let (Some(p), Some(r)) = (pressed, released)
            && p == r
        {
            self.activate_target(r, &mut out.actions);
        }

        out.timer = if self.quality_menu_open {
            TimerCommand::Stop
        } else if self.controls_visible {
            TimerCommand::Start(OVERLAY_AUTO_HIDE)
        } else {
            TimerCommand::Stop
        };
        out.render = self.compute_render_delta();
        out.cursor = self.cursor_state();
        out
    }

    pub fn on_left_double_click(&mut self, px: f32, py: f32) -> OverlayOutput {
        let mut out = OverlayOutput::default();
        self.last_mouse_pos = Some((px, py));
        if !self.enabled {
            out.trigger_legacy_double_click = true;
            return out;
        }
        if !self.window_visible || self.picked_quality {
            return out;
        }

        let layout = self.layout();
        let target = layout.hit_test(px, py);
        let in_unexpanded_vol_slot = self.controls_visible
            && !self.volume_expanded
            && layout.is_in_volume_hover_zone(px, py)
            && !matches!(
                target,
                Some(
                    HitTarget::SettingsHeader
                        | HitTarget::SettingsRow(_)
                        | HitTarget::QualityMenuBackdrop
                )
            );
        if target.is_some() || in_unexpanded_vol_slot {
            // Double-clicking a button/slider/menu item acts like a second click, never fullscreen.
            return self.on_left_down(px, py);
        }

        // Bare video area double-click toggles fullscreen.
        self.controls_visible = true;
        self.cursor_hidden = false;
        if self.quality_menu_open {
            self.quality_menu_open = false;
            out.actions.push(OverlayAction::OpenQualityMenu(false));
        }
        out.actions.push(OverlayAction::ToggleFullscreen);
        out.timer = TimerCommand::Start(OVERLAY_AUTO_HIDE);
        out.render = self.compute_render_delta();
        out.cursor = self.cursor_state();
        out
    }

    /// Handles mouse wheel delta (in notches, e.g. `+1.0` for one notch up, `-1.0` for down).
    /// Returns `(handled, OverlayOutput)`.
    pub fn on_mouse_wheel(&mut self, px: f32, py: f32, notches: f32) -> (bool, OverlayOutput) {
        if !self.enabled || !self.window_visible || !notches.is_finite() || notches == 0.0 {
            return (false, self.idle_output());
        }
        let layout = self.layout();
        if !self.controls_visible || !layout.is_in_volume_hover_zone(px, py) {
            return (false, self.idle_output());
        }

        let mut out = OverlayOutput::default();
        self.last_mouse_pos = Some((px, py));
        self.volume_expanded = true;
        self.cursor_hidden = false;

        let base = if self.state.muted {
            0.0
        } else {
            self.state.volume
        };
        // Scrolling down while muted keeps the volume that unmuting brings back.
        if !self.state.muted || notches > 0.0 {
            let next = ((base + notches * VOLUME_WHEEL_STEP) * 100.0).round() / 100.0;
            self.apply_local_volume(next.clamp(0.0, 1.0), &mut out.actions);
        }

        out.timer = if self.quality_menu_open {
            TimerCommand::Stop
        } else {
            TimerCommand::Start(OVERLAY_AUTO_HIDE)
        };
        out.render = self.compute_render_delta();
        out.cursor = self.cursor_state();
        (true, out)
    }

    pub fn on_hide_timer(&mut self) -> OverlayOutput {
        let mut out = OverlayOutput {
            timer: TimerCommand::Stop,
            ..OverlayOutput::default()
        };
        if !self.enabled || !self.window_visible {
            self.cursor_hidden = false;
            out.cursor = self.cursor_state();
            return out;
        }
        if self.dragging_volume || self.quality_menu_open {
            out.cursor = self.cursor_state();
            return out;
        }

        self.controls_visible = false;
        self.hover_target = None;
        self.pressed_target = None;
        self.volume_expanded = false;
        // Harmless with the pointer elsewhere: the cursor is only hidden over the video.
        if self.state.fullscreen {
            self.cursor_hidden = true;
        }
        out.render = self.compute_render_delta();
        out.cursor = self.cursor_state();
        out
    }

    pub fn on_capture_lost(&mut self) -> OverlayOutput {
        let mut out = OverlayOutput::default();
        if self.dragging_volume {
            self.dragging_volume = false;
            self.pressed_target = None;
            out.timer = if self.controls_visible && !self.quality_menu_open {
                TimerCommand::Start(OVERLAY_AUTO_HIDE)
            } else {
                TimerCommand::Stop
            };
            out.render = self.compute_render_delta();
        }
        out.cursor = self.cursor_state();
        out
    }

    /// The controller now draws into another video window (the stream was switched to another
    /// line): everything it shows has to be drawn again there.
    pub fn moved_to_new_window(
        &mut self,
        viewport: OverlayViewport,
        visible: bool,
    ) -> OverlayOutput {
        self.viewport = viewport;
        self.window_visible = visible;
        // A drag ends with the old window, which had the mouse captured.
        self.dragging_volume = false;
        self.pressed_target = None;
        self.last_sent = None;
        OverlayOutput {
            render: self.compute_render_delta(),
            timer: if self.controls_visible && !self.quality_menu_open {
                TimerCommand::Start(OVERLAY_AUTO_HIDE)
            } else {
                TimerCommand::Stop
            },
            cursor: self.cursor_state(),
            ..OverlayOutput::default()
        }
    }

    /// Another window is in front: the cursor must show.
    pub fn restore_cursor(&mut self) {
        self.cursor_hidden = false;
    }

    fn activate_target(&mut self, target: HitTarget, actions: &mut Vec<OverlayAction>) {
        match target {
            HitTarget::PlayPause | HitTarget::CenterPlay => {
                actions.push(OverlayAction::TogglePause);
            }
            HitTarget::VolumeButton => {
                actions.push(OverlayAction::ToggleMute);
            }
            HitTarget::VolumeSlider | HitTarget::QualityMenuBackdrop | HitTarget::Marker(_) => {}
            HitTarget::Clip => {
                if self.quality_menu_open {
                    self.quality_menu_open = false;
                    self.settings_view = SettingsView::Root;
                    actions.push(OverlayAction::OpenQualityMenu(false));
                }
                actions.push(OverlayAction::CreateClip);
            }
            HitTarget::Settings => {
                self.quality_menu_open = !self.quality_menu_open;
                self.settings_view = SettingsView::Root;
                if self.quality_menu_open {
                    self.volume_expanded = false;
                }
                actions.push(OverlayAction::OpenQualityMenu(self.quality_menu_open));
            }
            HitTarget::Theater => {
                if self.quality_menu_open {
                    self.quality_menu_open = false;
                    self.settings_view = SettingsView::Root;
                    actions.push(OverlayAction::OpenQualityMenu(false));
                }
                actions.push(OverlayAction::ToggleTheater);
            }
            HitTarget::Fullscreen => {
                if self.quality_menu_open {
                    self.quality_menu_open = false;
                    self.settings_view = SettingsView::Root;
                    actions.push(OverlayAction::OpenQualityMenu(false));
                }
                actions.push(OverlayAction::ToggleFullscreen);
            }
            HitTarget::SettingsHeader => {
                self.settings_view = SettingsView::Root;
            }
            HitTarget::SettingsRow(idx) => {
                let action = self
                    .layout()
                    .quality_menu
                    .and_then(|qm| qm.rows.get(idx).map(|r| r.action.clone()));
                if let Some(action) = action {
                    match action {
                        SettingsRowAction::OpenQuality => {
                            self.settings_view = SettingsView::Quality;
                        }
                        SettingsRowAction::OpenAdvanced => {
                            self.settings_view = SettingsView::Advanced;
                        }
                        SettingsRowAction::OpenShortcuts => {
                            self.settings_view = SettingsView::Shortcuts;
                        }
                        SettingsRowAction::PopoutPlayer => {
                            self.quality_menu_open = false;
                            self.settings_view = SettingsView::Root;
                            actions.push(OverlayAction::OpenQualityMenu(false));
                            actions.push(OverlayAction::PopoutPlayer);
                        }
                        SettingsRowAction::SelectQuality(id) => {
                            self.state.auto_quality = id.eq_ignore_ascii_case("auto");
                            if !self.state.auto_quality {
                                self.state.quality_id = id.clone();
                            }
                            self.quality_menu_open = false;
                            self.settings_view = SettingsView::Root;
                            self.picked_quality = true;
                            actions.push(OverlayAction::SelectQuality(id));
                            actions.push(OverlayAction::OpenQualityMenu(false));
                        }
                        SettingsRowAction::ToggleLowLatency => {
                            self.state.low_latency = !self.state.low_latency;
                            actions.push(OverlayAction::ToggleLowLatency);
                        }
                        SettingsRowAction::ToggleVideoStats => {
                            self.state.show_stats = !self.state.show_stats;
                            actions.push(OverlayAction::ToggleVideoStats);
                        }
                        SettingsRowAction::InfoOnly => {}
                    }
                }
            }
        }
    }

    fn apply_local_volume(&mut self, ratio: f32, actions: &mut Vec<OverlayAction>) {
        let clamped = ratio.clamp(0.0, 1.0);
        let quantized = (clamped * 100.0).round() / 100.0;
        let changed = (self.state.volume - quantized).abs() >= 0.005
            || (self.state.muted && quantized > 0.001);
        self.state.volume = quantized;
        if quantized > 0.001 {
            self.state.muted = false;
        }
        if changed {
            actions.push(OverlayAction::SetVolume(quantized));
        }
    }

    fn reset_transient_state(&mut self, actions: &mut Vec<OverlayAction>) {
        self.controls_visible = false;
        self.hover_target = None;
        self.pressed_target = None;
        self.volume_expanded = false;
        self.dragging_volume = false;
        if self.quality_menu_open {
            self.quality_menu_open = false;
            actions.push(OverlayAction::OpenQualityMenu(false));
        }
    }

    fn idle_output(&self) -> OverlayOutput {
        OverlayOutput {
            cursor: self.cursor_state(),
            ..OverlayOutput::default()
        }
    }

    fn should_draw(&self) -> bool {
        self.enabled
            && self.window_visible
            && self.viewport.is_valid()
            && (self.controls_visible || !self.state.playing)
    }

    fn compute_render_delta(&mut self) -> RenderDelta {
        if !self.should_draw() {
            if self.last_sent.take().is_some() {
                return RenderDelta::Clear;
            }
            return RenderDelta::Unchanged;
        }

        let layout = self.layout();
        let ass_data = render_ass_overlay(
            &layout,
            &self.state,
            self.hover_target,
            self.pressed_target,
            self.quality_menu_open,
        );
        let next = SentOverlay {
            res_x: self.viewport.width,
            res_y: self.viewport.height,
            ass_data,
        };
        if self.last_sent.as_ref() == Some(&next) {
            return RenderDelta::Unchanged;
        }
        let delta = RenderDelta::Draw {
            res_x: next.res_x,
            res_y: next.res_y,
            ass_data: next.ass_data.clone(),
        };
        self.last_sent = Some(next);
        delta
    }
}

// ---------------------------------------------------------------------------
// Untrusted text sanitization & ASS escaping
// ---------------------------------------------------------------------------

fn is_bidi_or_bom(c: char) -> bool {
    matches!(
        c,
        '\u{061C}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
            | '\u{FEFF}'
    )
}

fn is_line_or_tab_whitespace(c: char) -> bool {
    matches!(
        c,
        '\n' | '\r' | '\t' | '\u{000B}' | '\u{000C}' | '\u{0085}' | '\u{2028}' | '\u{2029}'
    )
}

/// Sanitizes untrusted text for safe single-line ASS `osd-overlay` rendering:
/// - turns line breaks/tabs into spaces and collapses repeated spaces,
/// - strips control chars (including NUL, C0/C1) and BiDi override controls,
/// - caps length to `max_chars` (appending `…` if truncated),
/// - escapes `\`, `{`, `}` so ASS override tags and `\N`/`\n`/`\h` can never be injected.
pub fn escape_ass_text(raw: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }

    let mut clean = String::with_capacity(raw.len().min(max_chars * 4));
    let mut prev_space = true;
    let mut kept = 0usize;
    for ch in raw.chars() {
        // One past the limit is enough to know that the text was cut.
        if kept > max_chars {
            break;
        }
        if is_line_or_tab_whitespace(ch) || ch == ' ' {
            if !prev_space {
                clean.push(' ');
                kept += 1;
                prev_space = true;
            }
            continue;
        }
        if ch.is_control() || is_bidi_or_bom(ch) {
            continue;
        }
        clean.push(ch);
        kept += 1;
        prev_space = false;
    }
    if clean.ends_with(' ') {
        clean.pop();
    }

    let mut truncated: String = clean.chars().take(max_chars).collect();
    if clean.chars().nth(max_chars).is_some() {
        truncated.pop();
        while truncated.ends_with(' ') {
            truncated.pop();
        }
        truncated.push('…');
    }

    let mut escaped = String::with_capacity(truncated.len() + 8);
    for ch in truncated.chars() {
        match ch {
            // Word-joiner/ZWNBSP after `\` prevents libass from parsing `\N`, `\n`, `\h`, `\{`, `\}`.
            '\\' => {
                escaped.push('\\');
                escaped.push('\u{FEFF}');
            }
            '{' => escaped.push_str("\\{"),
            '}' => escaped.push_str("\\}"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

/// Swedish display label for a quality `(id, label)` pair.
pub fn display_quality_label(id: &str, label: &str) -> String {
    let trimmed = label.trim();
    if trimmed.is_empty() {
        if id.trim().eq_ignore_ascii_case("auto") {
            return "Automatiskt".to_string();
        }
        if id.trim().eq_ignore_ascii_case("chunked") || id.trim().eq_ignore_ascii_case("source") {
            return "Källa".to_string();
        }
        return id.trim().to_string();
    }
    if trimmed.eq_ignore_ascii_case("auto") {
        return "Automatiskt".to_string();
    }
    if trimmed.eq_ignore_ascii_case("source") || trimmed.eq_ignore_ascii_case("chunked") {
        return "Källa".to_string();
    }
    trimmed.to_string()
}

// ---------------------------------------------------------------------------
// ASS vector drawing & overlay renderer
// ---------------------------------------------------------------------------

/// Converts `(r, g, b)` to ASS `&HBBGGRR&` color format.
const fn ass_bgr(r: u8, g: u8, b: u8) -> u32 {
    ((b as u32) << 16) | ((g as u32) << 8) | (r as u32)
}

const COL_BLACK: u32 = ass_bgr(0x00, 0x00, 0x00);
const COL_WHITE: u32 = ass_bgr(0xEF, 0xEF, 0xF1);
const COL_SECONDARY: u32 = ass_bgr(0xAD, 0xAD, 0xB8);
const COL_SURFACE: u32 = ass_bgr(0x18, 0x18, 0x1B);
const COL_BORDER: u32 = ass_bgr(0x3A, 0x3A, 0x44);
const COL_ACCENT: u32 = ass_bgr(0x91, 0x47, 0xFF);
const COL_ACCENT_BRIGHT: u32 = ass_bgr(0xA9, 0x70, 0xFF);
const COL_LIVE_RED: u32 = ass_bgr(0xEB, 0x04, 0x00);
const COL_DARK_BADGE: u32 = ass_bgr(0x0E, 0x0E, 0x10);

/// Scales a coordinate into `\p4` (1/8 px) integer units.
#[inline]
fn s8(v: f32) -> i32 {
    (v * 8.0).round() as i32
}

fn push_line(out: &mut String) {
    if !out.is_empty() {
        out.push('\n');
    }
}

fn emit_shape(out: &mut String, color: u32, alpha: u8, path: &str) {
    push_line(out);
    let _ = write!(
        out,
        "{{\\an7\\pos(0,0)\\bord0\\shad0\\blur0\\1c&H{color:06X}&\\1a&H{alpha:02X}&\\p4}}{path}{{\\p0}}"
    );
}

fn emit_rect(out: &mut String, r: Rect, color: u32, alpha: u8) {
    if r.w <= 0.0 || r.h <= 0.0 {
        return;
    }
    let mut path = String::with_capacity(64);
    push_rect_cw(&mut path, r.x, r.y, r.w, r.h);
    emit_shape(out, color, alpha, &path);
}

fn emit_rounded_rect(out: &mut String, r: Rect, radius: f32, color: u32, alpha: u8) {
    if r.w <= 0.0 || r.h <= 0.0 {
        return;
    }
    let mut path = String::with_capacity(160);
    push_rounded_rect_cw(&mut path, r.x, r.y, r.w, r.h, radius);
    emit_shape(out, color, alpha, &path);
}

fn push_rect_cw(path: &mut String, x: f32, y: f32, w: f32, h: f32) {
    let (x0, y0, x1, y1) = (s8(x), s8(y), s8(x + w), s8(y + h));
    let _ = write!(path, "m {x0} {y0} l {x1} {y0} {x1} {y1} {x0} {y1} ");
}

fn push_rect_ccw(path: &mut String, x: f32, y: f32, w: f32, h: f32) {
    let (x0, y0, x1, y1) = (s8(x), s8(y), s8(x + w), s8(y + h));
    let _ = write!(path, "m {x0} {y0} l {x0} {y1} {x1} {y1} {x1} {y0} ");
}

fn push_rounded_rect_cw(path: &mut String, x: f32, y: f32, w: f32, h: f32, radius: f32) {
    let r = radius.clamp(0.0, (w * 0.5).min(h * 0.5));
    if r < 0.25 {
        push_rect_cw(path, x, y, w, h);
        return;
    }
    let k = r * 0.552_284_8;
    let x0 = x;
    let y0 = y;
    let x1 = x + w;
    let y1 = y + h;

    let _ = write!(
        path,
        "m {} {} l {} {} b {} {} {} {} {} {} l {} {} b {} {} {} {} {} {} l {} {} b {} {} {} {} {} {} l {} {} b {} {} {} {} {} {} ",
        s8(x0 + r),
        s8(y0),
        s8(x1 - r),
        s8(y0),
        s8(x1 - r + k),
        s8(y0),
        s8(x1),
        s8(y0 + r - k),
        s8(x1),
        s8(y0 + r),
        s8(x1),
        s8(y1 - r),
        s8(x1),
        s8(y1 - r + k),
        s8(x1 - r + k),
        s8(y1),
        s8(x1 - r),
        s8(y1),
        s8(x0 + r),
        s8(y1),
        s8(x0 + r - k),
        s8(y1),
        s8(x0),
        s8(y1 - r + k),
        s8(x0),
        s8(y1 - r),
        s8(x0),
        s8(y0 + r),
        s8(x0),
        s8(y0 + r - k),
        s8(x0 + r - k),
        s8(y0),
        s8(x0 + r),
        s8(y0),
    );
}

fn push_circle_cw(path: &mut String, cx: f32, cy: f32, r: f32) {
    push_rounded_rect_cw(path, cx - r, cy - r, r * 2.0, r * 2.0, r);
}

fn push_circle_ccw(path: &mut String, cx: f32, cy: f32, r: f32) {
    if r <= 0.1 {
        return;
    }
    let k = r * 0.552_284_8;
    let _ = write!(
        path,
        "m {} {} b {} {} {} {} {} {} b {} {} {} {} {} {} b {} {} {} {} {} {} b {} {} {} {} {} {} ",
        s8(cx),
        s8(cy - r),
        s8(cx - k),
        s8(cy - r),
        s8(cx - r),
        s8(cy - k),
        s8(cx - r),
        s8(cy),
        s8(cx - r),
        s8(cy + k),
        s8(cx - k),
        s8(cy + r),
        s8(cx),
        s8(cy + r),
        s8(cx + k),
        s8(cy + r),
        s8(cx + r),
        s8(cy + k),
        s8(cx + r),
        s8(cy),
        s8(cx + r),
        s8(cy - k),
        s8(cx + k),
        s8(cy - r),
        s8(cx),
        s8(cy - r),
    );
}

fn emit_vertical_gradient(
    out: &mut String,
    area: Rect,
    steps: usize,
    top_opacity: f32,
    bottom_opacity: f32,
) {
    if area.w <= 0.0 || area.h <= 0.0 || steps == 0 {
        return;
    }
    let y_start = area.y.round() as i32;
    let y_end = area.bottom().round() as i32;
    let total_h = (y_end - y_start).max(1);

    for i in 0..steps {
        let y0 = y_start + (total_h * i as i32) / steps as i32;
        let y1 = y_start + (total_h * (i + 1) as i32) / steps as i32;
        if y1 <= y0 {
            continue;
        }
        let t = (i as f32 + 0.5) / (steps as f32);
        // Smooth quadratic ease toward the opaque edge (avoids visible top edge line).
        let eased = if bottom_opacity > top_opacity {
            t * t
        } else {
            let u = 1.0 - t;
            1.0 - u * u
        };
        let opacity = (top_opacity + (bottom_opacity - top_opacity) * eased).clamp(0.0, 1.0);
        if opacity < 0.01 {
            continue;
        }
        let alpha = ((1.0 - opacity) * 255.0).round() as u8;
        emit_rect(
            out,
            Rect::new(area.x, y0 as f32, area.w, (y1 - y0) as f32),
            COL_BLACK,
            alpha,
        );
    }
}

fn emit_button_bg(
    out: &mut String,
    r: Rect,
    scale: f32,
    hovered: bool,
    pressed: bool,
    active: bool,
) {
    let alpha = if pressed {
        0xB0 // ~31% white
    } else if hovered {
        0xCC // ~20% white
    } else if active {
        0xD8 // ~15% white
    } else {
        return;
    };
    emit_rounded_rect(out, r, 4.0 * scale, COL_WHITE, alpha);
}

/// Maps normalized icon coordinates `(nx, ny)` in `0.0..=24.0` into an icon box centered in `btn`.
struct IconBox {
    ox: f32,
    oy: f32,
    unit: f32,
}

impl IconBox {
    fn centered(btn: Rect, icon_px: f32) -> Self {
        let ox = btn.x + (btn.w - icon_px) * 0.5;
        let oy = btn.y + (btn.h - icon_px) * 0.5;
        Self {
            ox,
            oy,
            unit: icon_px / 24.0,
        }
    }

    #[inline]
    fn x(&self, nx: f32) -> f32 {
        self.ox + nx * self.unit
    }

    #[inline]
    fn y(&self, ny: f32) -> f32 {
        self.oy + ny * self.unit
    }

    fn poly_cw(&self, path: &mut String, pts: &[(f32, f32)]) {
        if let Some(&(x0, y0)) = pts.first() {
            let _ = write!(path, "m {} {} l ", s8(self.x(x0)), s8(self.y(y0)));
            for &(x, y) in &pts[1..] {
                let _ = write!(path, "{} {} ", s8(self.x(x)), s8(self.y(y)));
            }
        }
    }
}

fn emit_play_icon(out: &mut String, btn: Rect, icon_px: f32, color: u32) {
    let b = IconBox::centered(btn, icon_px);
    let mut path = String::with_capacity(64);
    b.poly_cw(&mut path, &[(6.5, 4.5), (19.5, 12.0), (6.5, 19.5)]);
    emit_shape(out, color, 0x00, &path);
}

fn emit_pause_icon(out: &mut String, btn: Rect, icon_px: f32, color: u32) {
    let b = IconBox::centered(btn, icon_px);
    let mut path = String::with_capacity(128);
    let r = 1.0 * b.unit;
    push_rounded_rect_cw(
        &mut path,
        b.x(5.5),
        b.y(4.5),
        4.2 * b.unit,
        15.0 * b.unit,
        r,
    );
    push_rounded_rect_cw(
        &mut path,
        b.x(14.3),
        b.y(4.5),
        4.2 * b.unit,
        15.0 * b.unit,
        r,
    );
    emit_shape(out, color, 0x00, &path);
}

fn emit_thick_arc(
    path: &mut String,
    b: &IconBox,
    cx: f32,
    cy: f32,
    radius: f32,
    half_thick: f32,
    angle_deg: f32,
) {
    let steps = 8usize;
    let a0 = -angle_deg.to_radians();
    let a1 = angle_deg.to_radians();
    let r_out = radius + half_thick;
    let r_in = (radius - half_thick).max(0.2);

    let mut pts = Vec::with_capacity((steps + 1) * 2);
    for i in 0..=steps {
        let a = a0 + (a1 - a0) * (i as f32 / steps as f32);
        pts.push((cx + r_out * a.cos(), cy + r_out * a.sin()));
    }
    for i in (0..=steps).rev() {
        let a = a0 + (a1 - a0) * (i as f32 / steps as f32);
        pts.push((cx + r_in * a.cos(), cy + r_in * a.sin()));
    }
    b.poly_cw(path, &pts);
}

fn emit_volume_icon(
    out: &mut String,
    btn: Rect,
    icon_px: f32,
    muted: bool,
    volume: f32,
    color: u32,
) {
    let b = IconBox::centered(btn, icon_px);
    let mut path = String::with_capacity(384);

    // Speaker cone.
    b.poly_cw(
        &mut path,
        &[
            (3.0, 9.2),
            (7.4, 9.2),
            (12.6, 4.6),
            (12.6, 19.4),
            (7.4, 14.8),
            (3.0, 14.8),
        ],
    );

    if muted || volume <= 0.001 {
        // Muted cross (two clean diagonal strokes centered at (18.4, 12.0)).
        let cx = 18.4_f32;
        let cy = 12.0_f32;
        let d = 2.8_f32;
        let t = 0.85_f32;
        b.poly_cw(
            &mut path,
            &[
                (cx - d + t, cy - d),
                (cx + d, cy + d - t),
                (cx + d - t, cy + d),
                (cx - d, cy - d + t),
            ],
        );
        b.poly_cw(
            &mut path,
            &[
                (cx + d - t, cy - d),
                (cx + d, cy - d + t),
                (cx - d + t, cy + d),
                (cx - d, cy + d - t),
            ],
        );
    } else if volume < 0.5 {
        emit_thick_arc(&mut path, &b, 13.2, 12.0, 3.6, 0.9, 48.0);
    } else {
        emit_thick_arc(&mut path, &b, 13.2, 12.0, 3.6, 0.9, 46.0);
        emit_thick_arc(&mut path, &b, 13.2, 12.0, 6.8, 0.9, 52.0);
    }

    emit_shape(out, color, 0x00, &path);
}

fn emit_cog_icon(out: &mut String, btn: Rect, icon_px: f32, color: u32) {
    let b = IconBox::centered(btn, icon_px);
    let mut path = String::with_capacity(512);

    let cx = 12.0_f32;
    let cy = 12.0_f32;
    let teeth = 8usize;
    let r_outer = 9.4_f32;
    let r_root = 6.7_f32;
    let mut pts = Vec::with_capacity(teeth * 4);
    for i in 0..teeth {
        let base = (i as f32) * (2.0 * PI / teeth as f32);
        let step = 2.0 * PI / teeth as f32;
        let a0 = base - step * 0.24;
        let a1 = base - step * 0.14;
        let a2 = base + step * 0.14;
        let a3 = base + step * 0.24;
        pts.push((cx + r_root * a0.cos(), cy + r_root * a0.sin()));
        pts.push((cx + r_outer * a1.cos(), cy + r_outer * a1.sin()));
        pts.push((cx + r_outer * a2.cos(), cy + r_outer * a2.sin()));
        pts.push((cx + r_root * a3.cos(), cy + r_root * a3.sin()));
    }
    b.poly_cw(&mut path, &pts);
    // Hollow center circle (CCW cutout).
    push_circle_ccw(&mut path, b.x(cx), b.y(cy), 3.1 * b.unit);
    emit_shape(out, color, 0x00, &path);
}

fn emit_clip_icon(out: &mut String, btn: Rect, icon_px: f32, color: u32) {
    let b = IconBox::centered(btn, icon_px);
    let mut path = String::with_capacity(256);
    // Clapperboard body (rounded rect).
    push_rounded_rect_cw(
        &mut path,
        b.x(3.0),
        b.y(9.2),
        18.0 * b.unit,
        11.0 * b.unit,
        1.4 * b.unit,
    );
    // Slight hollow play triangle cutout inside the body.
    b.poly_cw(
        &mut path,
        &[
            (10.0, 12.2),
            (10.0, 17.2),
            (15.2, 14.7),
        ],
    );
    // Angled top clapper bar.
    b.poly_cw(
        &mut path,
        &[
            (3.0, 6.2),
            (19.8, 3.3),
            (20.6, 7.6),
            (3.8, 9.2),
        ],
    );
    emit_shape(out, color, 0x00, &path);
}

fn emit_theater_icon(out: &mut String, btn: Rect, icon_px: f32, theater: bool, color: u32) {
    let b = IconBox::centered(btn, icon_px);
    let mut path = String::with_capacity(256);

    // Outer frame CW.
    push_rounded_rect_cw(
        &mut path,
        b.x(2.5),
        b.y(5.0),
        19.0 * b.unit,
        14.0 * b.unit,
        1.5 * b.unit,
    );
    if theater {
        // Exit theatre: single hollow wide frame (represents returning to default layout).
        push_rect_ccw(&mut path, b.x(4.7), b.y(7.2), 14.6 * b.unit, 9.6 * b.unit);
    } else {
        // Enter theatre: hollow video pane on left + narrow chat pane cutout on right.
        push_rect_ccw(&mut path, b.x(4.6), b.y(7.1), 10.0 * b.unit, 9.8 * b.unit);
        push_rect_ccw(&mut path, b.x(16.4), b.y(7.1), 3.0 * b.unit, 9.8 * b.unit);
    }

    emit_shape(out, color, 0x00, &path);
}

fn emit_fullscreen_icon(out: &mut String, btn: Rect, icon_px: f32, fullscreen: bool, color: u32) {
    let b = IconBox::centered(btn, icon_px);
    let mut path = String::with_capacity(320);

    if !fullscreen {
        // 4 outward corner brackets.
        // Top-left
        b.poly_cw(
            &mut path,
            &[
                (4.0, 4.0),
                (10.0, 4.0),
                (10.0, 6.2),
                (6.2, 6.2),
                (6.2, 10.0),
                (4.0, 10.0),
            ],
        );
        // Top-right
        b.poly_cw(
            &mut path,
            &[
                (14.0, 4.0),
                (20.0, 4.0),
                (20.0, 10.0),
                (17.8, 10.0),
                (17.8, 6.2),
                (14.0, 6.2),
            ],
        );
        // Bottom-right
        b.poly_cw(
            &mut path,
            &[
                (17.8, 14.0),
                (20.0, 14.0),
                (20.0, 20.0),
                (14.0, 20.0),
                (14.0, 17.8),
                (17.8, 17.8),
            ],
        );
        // Bottom-left
        b.poly_cw(
            &mut path,
            &[
                (4.0, 14.0),
                (6.2, 14.0),
                (6.2, 17.8),
                (10.0, 17.8),
                (10.0, 20.0),
                (4.0, 20.0),
            ],
        );
    } else {
        // 4 inward corner brackets (exit fullscreen).
        // Top-left pointing inward
        b.poly_cw(
            &mut path,
            &[
                (7.8, 4.0),
                (10.0, 4.0),
                (10.0, 10.0),
                (4.0, 10.0),
                (4.0, 7.8),
                (7.8, 7.8),
            ],
        );
        // Top-right pointing inward
        b.poly_cw(
            &mut path,
            &[
                (14.0, 4.0),
                (16.2, 4.0),
                (16.2, 7.8),
                (20.0, 7.8),
                (20.0, 10.0),
                (14.0, 10.0),
            ],
        );
        // Bottom-right pointing inward
        b.poly_cw(
            &mut path,
            &[
                (14.0, 14.0),
                (20.0, 14.0),
                (20.0, 16.2),
                (16.2, 16.2),
                (16.2, 20.0),
                (14.0, 20.0),
            ],
        );
        // Bottom-left pointing inward
        b.poly_cw(
            &mut path,
            &[
                (4.0, 14.0),
                (10.0, 14.0),
                (10.0, 20.0),
                (7.8, 20.0),
                (7.8, 16.2),
                (4.0, 16.2),
            ],
        );
    }

    emit_shape(out, color, 0x00, &path);
}

fn emit_checkmark_icon(out: &mut String, area: Rect, icon_px: f32, color: u32) {
    let b = IconBox::centered(area, icon_px);
    let mut path = String::with_capacity(96);
    b.poly_cw(
        &mut path,
        &[
            (4.2, 12.2),
            (5.9, 10.5),
            (9.8, 14.4),
            (18.1, 6.1),
            (19.8, 7.8),
            (9.8, 17.8),
        ],
    );
    emit_shape(out, color, 0x00, &path);
}

fn emit_center_play(out: &mut String, area: Rect, hovered: bool, pressed: bool) {
    let cx = area.center_x();
    let cy = area.center_y();
    let r = area.w * 0.5;

    // Circular translucent backdrop.
    let (bg_col, bg_alpha) = if pressed {
        (COL_ACCENT, 0x20)
    } else if hovered {
        (COL_ACCENT, 0x30)
    } else {
        (COL_DARK_BADGE, 0x48)
    };
    let mut bg = String::with_capacity(160);
    push_circle_cw(&mut bg, cx, cy, r);
    emit_shape(out, bg_col, bg_alpha, &bg);

    // Subtle crisp ring border.
    let ring_w = (r * 0.055).clamp(1.2, 2.5);
    let mut ring = String::with_capacity(280);
    push_circle_cw(&mut ring, cx, cy, r);
    push_circle_ccw(&mut ring, cx, cy, (r - ring_w).max(1.0));
    emit_shape(out, COL_WHITE, if hovered { 0x60 } else { 0xAA }, &ring);

    // Large optically centered Play triangle (+4% right shift so triangle looks centered).
    let tri_box = Rect::new(area.x + area.w * 0.04, area.y, area.w, area.h);
    emit_play_icon(out, tri_box, area.w * 0.48, COL_WHITE);
}

#[allow(clippy::too_many_arguments)]
fn emit_text(
    out: &mut String,
    align: u8,
    x: f32,
    y: f32,
    font_size: f32,
    bold: bool,
    color: u32,
    alpha: u8,
    shadow: bool,
    clip: Option<Rect>,
    escaped_text: &str,
) {
    if escaped_text.is_empty() {
        return;
    }
    push_line(out);
    let b = i32::from(bold);
    let fs = font_size.round().max(8.0) as i32;
    let xi = x.round() as i32;
    let yi = y.round() as i32;
    let shad = if shadow {
        "\\shad1\\4c&H000000&\\4a&H50&"
    } else {
        "\\shad0"
    };
    if let Some(c) = clip {
        let _ = write!(
            out,
            "{{\\an{align}\\pos({xi},{yi})\\clip({},{},{},{})\\fn{OVERLAY_FONT}\\fs{fs}\\b{b}\\q2\\bord0{shad}\\blur0\\1c&H{color:06X}&\\1a&H{alpha:02X}&}}{escaped_text}",
            c.x.floor() as i32,
            c.y.floor() as i32,
            c.right().ceil() as i32,
            c.bottom().ceil() as i32,
        );
    } else {
        let _ = write!(
            out,
            "{{\\an{align}\\pos({xi},{yi})\\fn{OVERLAY_FONT}\\fs{fs}\\b{b}\\q2\\bord0{shad}\\blur0\\1c&H{color:06X}&\\1a&H{alpha:02X}&}}{escaped_text}",
        );
    }
}

/// Swedish tooltip label (with keyboard shortcut) for a player control button.
pub fn tooltip_text_for(target: HitTarget, state: &OverlayState) -> Option<&'static str> {
    match target {
        HitTarget::PlayPause => Some(if state.playing {
            "Pausa (Mellanslag)"
        } else {
            "Spela (Mellanslag)"
        }),
        HitTarget::VolumeButton => Some(if state.muted || state.volume <= 0.001 {
            "Slå på ljud (M)"
        } else {
            "Stäng av ljud (M)"
        }),
        HitTarget::Clip => Some("Skapa klipp (Alt+X)"),
        HitTarget::Settings => Some("Inställningar"),
        HitTarget::Theater => Some(if state.theater {
            "Avsluta teaterläge (Alt+T)"
        } else {
            "Teaterläge (Alt+T)"
        }),
        HitTarget::Fullscreen => Some(if state.fullscreen {
            "Avsluta helskärm (F)"
        } else {
            "Helskärm (F)"
        }),
        _ => None,
    }
}

/// Computes the clamped pill rect above the hovered button for a tooltip.
pub fn tooltip_rect_for(layout: &OverlayLayout, target: HitTarget, text: &str) -> Option<Rect> {
    let scale = layout.scale;
    let vw = layout.viewport.width.max(0) as f32;
    if vw < 160.0 * scale {
        return None;
    }
    let btn = match target {
        HitTarget::PlayPause => layout.play_pause?,
        HitTarget::VolumeButton => layout.volume_button?,
        HitTarget::Clip => layout.clip?,
        HitTarget::Settings => layout.settings?,
        HitTarget::Theater => layout.theater?,
        HitTarget::Fullscreen => layout.fullscreen?,
        _ => return None,
    };
    let h = (24.0 * scale).round();
    let est_w = (text.chars().count() as f32 * 6.4 + 18.0) * scale;
    let margin = (6.0 * scale).round();
    let w = est_w.round().min((vw - margin * 2.0).max(24.0));
    let y = btn.y - (6.0 * scale).round() - h;
    if y < 0.0 {
        return None;
    }
    let desired_x = btn.center_x() - w * 0.5;
    let max_x = (vw - w - margin).max(margin);
    let x = desired_x.clamp(margin, max_x).round();
    Some(Rect::new(x, y.round(), w, h))
}

/// Renders the entire visible overlay into an ASS `ass-events` payload for mpv `osd-overlay`.
pub fn render_ass_overlay(
    layout: &OverlayLayout,
    state: &OverlayState,
    hover: Option<HitTarget>,
    pressed: Option<HitTarget>,
    quality_menu_open: bool,
) -> String {
    let mut out = String::with_capacity(6144);
    let scale = layout.scale;

    // 1. Smooth gradients (drawn first, behind everything).
    if let Some(scrim) = layout.bottom_scrim {
        let steps = ((scrim.h / (2.5 * scale).max(1.0)).round() as usize).clamp(16, 40);
        emit_vertical_gradient(&mut out, scrim, steps, 0.0, 0.86);
    }
    if let Some(scrim) = layout.top_scrim {
        let steps = ((scrim.h / (2.5 * scale).max(1.0)).round() as usize).clamp(14, 34);
        let top_op = if layout.top_title_area.is_some() {
            0.80
        } else {
            0.68
        };
        emit_vertical_gradient(&mut out, scrim, steps, top_op, 0.0);
    }

    // 2. Large center play icon when paused / awaiting play.
    if let Some(cp) = layout.center_play {
        emit_center_play(
            &mut out,
            cp,
            hover == Some(HitTarget::CenterPlay),
            pressed == Some(HitTarget::CenterPlay),
        );
    }

    // 2b. Video statistics HUD (stays visible even when controls auto-hide).
    if state.show_stats {
        let vw = layout.viewport.width.max(0) as f32;
        let vh = layout.viewport.height.max(0) as f32;
        if vw >= 260.0 * scale && vh >= 150.0 * scale {
            let hud_x = (12.0 * scale).round();
            let hud_y = if layout.controls_visible {
                (44.0 * scale).round()
            } else {
                (12.0 * scale).round()
            };
            let hud_w = (224.0 * scale).round().min((vw - hud_x * 2.0).max(160.0));
            let hud_h = (116.0 * scale).round();
            let hud = Rect::new(hud_x, hud_y, hud_w, hud_h);
            emit_rounded_rect(&mut out, hud, 6.0 * scale, COL_SURFACE, 0x24);
            let pad_x = (10.0 * scale).round();
            let line_h = (16.5 * scale).round();
            let stats = state.video_stats.as_ref();
            let res = stats.map(|s| s.resolution.as_str()).unwrap_or("-");
            let codec = stats.map(|s| s.codec.as_str()).unwrap_or("-");
            let hwdec = stats.map(|s| s.hwdec.as_str()).unwrap_or("no");
            let buf = stats.map(|s| s.buffer_secs.as_str()).unwrap_or("-");
            let drops = stats.map(|s| s.dropped_frames).unwrap_or(0);
            let ll = if state.low_latency { "På" } else { "Av" };
            let lines = [
                ("Videostatistik".to_string(), true, COL_ACCENT_BRIGHT),
                (format!("Upplösning: {res}"), false, COL_WHITE),
                (format!("Kodek: {codec} ({hwdec})"), false, COL_WHITE),
                (format!("Buffert / latens: {buf}"), false, COL_WHITE),
                (format!("Tappade rutor: {drops}"), false, COL_WHITE),
                (format!("Låg latens: {ll}"), false, COL_WHITE),
            ];
            for (i, (text, bold, col)) in lines.iter().enumerate() {
                let escaped = escape_ass_text(text, 64);
                let ly = hud.y + (10.0 * scale).round() + (i as f32) * line_h + line_h * 0.5;
                emit_text(
                    &mut out,
                    4,
                    hud.x + pad_x,
                    ly,
                    11.5 * scale,
                    *bold,
                    *col,
                    0x00,
                    false,
                    Some(hud),
                    &escaped,
                );
            }
        }
    }

    if !layout.controls_visible {
        return out;
    }

    // 3. Top bar: LIVE badge, viewer count, and channel/title in fullscreen.
    if let Some(badge) = layout.live_badge {
        emit_rounded_rect(&mut out, badge, 4.0 * scale, COL_LIVE_RED, 0x00);
        emit_text(
            &mut out,
            5,
            badge.center_x(),
            badge.center_y(),
            12.0 * scale,
            true,
            COL_WHITE,
            0x00,
            false,
            Some(badge),
            "LIVE",
        );
    }

    if let Some((vx, vy, max_w)) = layout.viewers_anchor {
        let viewers_text = escape_ass_text(&state.viewers, MAX_VIEWERS_CHARS);
        if !viewers_text.is_empty() {
            // Subtle red status dot next to viewer count.
            let dot_r = (3.5 * scale).max(2.0);
            let mut dot = String::with_capacity(128);
            push_circle_cw(&mut dot, vx + dot_r, vy, dot_r);
            emit_shape(&mut out, COL_LIVE_RED, 0x00, &dot);

            let text_x = vx + dot_r * 2.0 + 5.0 * scale;
            let clip = Rect::new(
                text_x,
                vy - 12.0 * scale,
                (max_w - (text_x - vx)).max(0.0),
                24.0 * scale,
            );
            emit_text(
                &mut out,
                4,
                text_x,
                vy,
                13.0 * scale,
                true,
                COL_WHITE,
                0x00,
                true,
                Some(clip),
                &viewers_text,
            );
        }
    }

    if let Some(area) = layout.top_title_area {
        let chan = escape_ass_text(&state.channel, MAX_CHANNEL_CHARS);
        let title = escape_ass_text(&state.title, MAX_TITLE_CHARS);
        let combined = match (chan.is_empty(), title.is_empty()) {
            (false, false) => format!("{chan}  —  {title}"),
            (false, true) => chan,
            (true, false) => title,
            (true, true) => String::new(),
        };
        if !combined.is_empty() {
            emit_text(
                &mut out,
                4,
                area.x,
                area.center_y(),
                14.0 * scale,
                false,
                COL_WHITE,
                0x00,
                true,
                Some(area),
                &combined,
            );
        }
    }

    // 4. Bottom control bar icons & expandable volume slider.
    let icon_px = (19.0 * scale).round();

    if let Some(btn) = layout.play_pause {
        emit_button_bg(
            &mut out,
            btn,
            scale,
            hover == Some(HitTarget::PlayPause),
            pressed == Some(HitTarget::PlayPause),
            false,
        );
        if state.playing {
            emit_pause_icon(&mut out, btn, icon_px, COL_WHITE);
        } else {
            emit_play_icon(&mut out, btn, icon_px, COL_WHITE);
        }
    }

    if let Some(btn) = layout.volume_button {
        emit_button_bg(
            &mut out,
            btn,
            scale,
            hover == Some(HitTarget::VolumeButton),
            pressed == Some(HitTarget::VolumeButton),
            false,
        );
        emit_volume_icon(&mut out, btn, icon_px, state.muted, state.volume, COL_WHITE);
    }

    if let Some(track) = layout.volume_slider_track {
        let fill_ratio = if state.muted {
            0.0
        } else {
            state.volume.clamp(0.0, 1.0)
        };
        let track_r = track.h * 0.5;
        // Unfilled track.
        emit_rounded_rect(&mut out, track, track_r, COL_WHITE, 0xB0);
        // Filled portion.
        let fill_w = (track.w * fill_ratio).round();
        if fill_w >= 1.0 {
            let fill_rect = Rect::new(track.x, track.y, fill_w, track.h);
            emit_rounded_rect(&mut out, fill_rect, track_r, COL_ACCENT_BRIGHT, 0x00);
        }
        // Circular thumb.
        let thumb_r =
            if hover == Some(HitTarget::VolumeSlider) || pressed == Some(HitTarget::VolumeSlider) {
                (6.5 * scale).round()
            } else {
                (5.5 * scale).round()
            };
        let thumb_cx = track.x + track.w * fill_ratio;
        let thumb_cy = track.center_y();
        let mut thumb = String::with_capacity(140);
        push_circle_cw(&mut thumb, thumb_cx, thumb_cy, thumb_r);
        emit_shape(&mut out, COL_WHITE, 0x00, &thumb);
    }

    if let Some(btn) = layout.clip {
        emit_button_bg(
            &mut out,
            btn,
            scale,
            hover == Some(HitTarget::Clip),
            pressed == Some(HitTarget::Clip),
            false,
        );
        emit_clip_icon(&mut out, btn, icon_px, COL_WHITE);
    }

    if let Some(track) = layout.marker_track {
        emit_rounded_rect(&mut out, track, track.h * 0.5, COL_WHITE, 0xC8);
        for &(dot, idx) in &layout.marker_dots {
            let is_hovered = hover == Some(HitTarget::Marker(idx));
            let r = if is_hovered {
                dot.w * 0.5
            } else {
                dot.w * 0.36
            };
            let mut path = String::with_capacity(140);
            push_circle_cw(&mut path, dot.center_x(), dot.center_y(), r);
            emit_shape(
                &mut out,
                if is_hovered { COL_WHITE } else { COL_ACCENT_BRIGHT },
                0x00,
                &path,
            );
        }
    }

    if let Some(btn) = layout.settings {
        emit_button_bg(
            &mut out,
            btn,
            scale,
            hover == Some(HitTarget::Settings),
            pressed == Some(HitTarget::Settings),
            quality_menu_open,
        );
        emit_cog_icon(
            &mut out,
            btn,
            icon_px,
            if quality_menu_open {
                COL_ACCENT_BRIGHT
            } else {
                COL_WHITE
            },
        );
    }

    if let Some(btn) = layout.theater {
        emit_button_bg(
            &mut out,
            btn,
            scale,
            hover == Some(HitTarget::Theater),
            pressed == Some(HitTarget::Theater),
            state.theater,
        );
        emit_theater_icon(
            &mut out,
            btn,
            icon_px,
            state.theater,
            if state.theater {
                COL_ACCENT_BRIGHT
            } else {
                COL_WHITE
            },
        );
    }

    if let Some(btn) = layout.fullscreen {
        emit_button_bg(
            &mut out,
            btn,
            scale,
            hover == Some(HitTarget::Fullscreen),
            pressed == Some(HitTarget::Fullscreen),
            false,
        );
        emit_fullscreen_icon(&mut out, btn, icon_px, state.fullscreen, COL_WHITE);
    }

    // 4b. Hover tooltip above bottom control buttons or hovered stream marker.
    if !quality_menu_open && let Some(h) = hover {
        if let HitTarget::Marker(idx) = h {
            if let Some(marker) = state.markers.get(idx)
                && let Some(&(dot, _)) = layout.marker_dots.iter().find(|&&(_, i)| i == idx)
            {
                let escaped = escape_ass_text(&marker.label, 48);
                if !escaped.is_empty() {
                    let vw = layout.viewport.width.max(0) as f32;
                    let tip_h = (24.0 * scale).round();
                    let est_w = (marker.label.chars().count() as f32 * 6.4 + 18.0) * scale;
                    let margin = (6.0 * scale).round();
                    let tip_w = est_w.round().min((vw - margin * 2.0).max(24.0));
                    let tip_y = dot.y - (8.0 * scale).round() - tip_h;
                    if tip_y >= 0.0 {
                        let max_x = (vw - tip_w - margin).max(margin);
                        let tip_x = (dot.center_x() - tip_w * 0.5).clamp(margin, max_x).round();
                        let rect = Rect::new(tip_x, tip_y.round(), tip_w, tip_h);
                        emit_rounded_rect(&mut out, rect, 4.0 * scale, COL_SURFACE, 0x14);
                        emit_text(
                            &mut out,
                            5,
                            rect.center_x(),
                            rect.center_y(),
                            11.5 * scale,
                            false,
                            COL_WHITE,
                            0x00,
                            false,
                            Some(rect),
                            &escaped,
                        );
                    }
                }
            }
        } else if let Some(text) = tooltip_text_for(h, state)
            && let Some(rect) = tooltip_rect_for(layout, h, text)
        {
            let escaped = escape_ass_text(text, 64);
            emit_rounded_rect(&mut out, rect, 4.0 * scale, COL_SURFACE, 0x14);
            emit_text(
                &mut out,
                5,
                rect.center_x(),
                rect.center_y(),
                11.5 * scale,
                false,
                COL_WHITE,
                0x00,
                false,
                Some(rect),
                &escaped,
            );
        }
    }

    // 5. Settings / quality menu popup (topmost layer).
    if let Some(qm) = &layout.quality_menu {
        // Subtle 1px outer border + surface card.
        let border_w = (1.0 * scale).max(1.0);
        let outer = Rect::new(
            qm.panel.x - border_w,
            qm.panel.y - border_w,
            qm.panel.w + border_w * 2.0,
            qm.panel.h + border_w * 2.0,
        );
        emit_rounded_rect(&mut out, outer, 6.0 * scale, COL_BORDER, 0x20);
        emit_rounded_rect(&mut out, qm.panel, 6.0 * scale, COL_SURFACE, 0x10);

        // Header + divider line.
        let pad_x = (12.0 * scale).round();
        let header_hovered = qm.header_back && hover == Some(HitTarget::SettingsHeader);
        if header_hovered {
            let inset = (4.0 * scale).round();
            emit_rounded_rect(
                &mut out,
                Rect::new(
                    qm.header.x + inset,
                    qm.header.y + (2.0 * scale).round(),
                    (qm.header.w - inset * 2.0).max(0.0),
                    (qm.header.h - (4.0 * scale).round()).max(0.0),
                ),
                4.0 * scale,
                COL_WHITE,
                0xDC,
            );
        }
        let header_title = match qm.view {
            SettingsView::Root => "Inställningar",
            SettingsView::Quality => "‹ Kvalitet",
            SettingsView::Advanced => "‹ Avancerat",
            SettingsView::Shortcuts => "‹ Kortkommandon",
        };
        emit_text(
            &mut out,
            4,
            qm.header.x + pad_x,
            qm.header.center_y(),
            12.0 * scale,
            true,
            if header_hovered { COL_WHITE } else { COL_SECONDARY },
            0x00,
            false,
            Some(qm.header),
            header_title,
        );
        emit_rect(
            &mut out,
            Rect::new(
                qm.panel.x + 1.0,
                qm.header.bottom() - (1.0 * scale).max(1.0),
                (qm.panel.w - 2.0).max(0.0),
                (1.0 * scale).max(1.0),
            ),
            COL_BORDER,
            0x60,
        );

        let check_w = (20.0 * scale).round();
        let has_checks = matches!(qm.view, SettingsView::Quality | SettingsView::Advanced);
        for (idx, row) in qm.rows.iter().enumerate() {
            let rect = row.rect;
            let interactive = row.action != SettingsRowAction::InfoOnly;
            let is_hovered = interactive && hover == Some(HitTarget::SettingsRow(idx));
            let is_pressed = interactive && pressed == Some(HitTarget::SettingsRow(idx));

            if is_pressed || is_hovered {
                let inset = (4.0 * scale).round();
                let hi = Rect::new(
                    rect.x + inset,
                    rect.y + (1.0 * scale).round(),
                    (rect.w - inset * 2.0).max(0.0),
                    (rect.h - (2.0 * scale).round()).max(0.0),
                );
                emit_rounded_rect(
                    &mut out,
                    hi,
                    4.0 * scale,
                    COL_WHITE,
                    if is_pressed { 0xB8 } else { 0xD8 },
                );
            }

            if row.checked {
                let check_box = Rect::new(rect.x + pad_x - 2.0 * scale, rect.y, check_w, rect.h);
                emit_checkmark_icon(
                    &mut out,
                    check_box,
                    (14.0 * scale).round(),
                    COL_ACCENT_BRIGHT,
                );
            }

            let text_x = rect.x + pad_x + if has_checks { check_w } else { 0.0 };
            let right_reserve = if row.value.is_empty() {
                pad_x
            } else {
                pad_x + (row.value.chars().count() as f32 * 6.5 + 10.0) * scale
            };
            let label_clip = Rect::new(
                text_x,
                rect.y,
                (rect.right() - text_x - right_reserve).max(0.0),
                rect.h,
            );
            let escaped = escape_ass_text(&row.label, MAX_QUALITY_LABEL_CHARS);
            emit_text(
                &mut out,
                4,
                text_x,
                rect.center_y(),
                12.5 * scale,
                row.checked && matches!(qm.view, SettingsView::Quality),
                if row.checked && matches!(qm.view, SettingsView::Quality) {
                    COL_ACCENT_BRIGHT
                } else {
                    COL_WHITE
                },
                0x00,
                false,
                Some(label_clip),
                &escaped,
            );

            if !row.value.is_empty() {
                let val_escaped = escape_ass_text(&row.value, MAX_QUALITY_LABEL_CHARS);
                emit_text(
                    &mut out,
                    6,
                    rect.right() - pad_x,
                    rect.center_y(),
                    12.0 * scale,
                    false,
                    COL_SECONDARY,
                    0x00,
                    false,
                    Some(rect),
                    &val_escaped,
                );
            }
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_state() -> OverlayState {
        OverlayState {
            playing: true,
            muted: false,
            volume: 0.75,
            qualities: vec![
                ("auto".into(), "Automatiskt".into()),
                ("1080p60".into(), "1080p60 (Källa)".into()),
                ("720p60".into(), "720p60".into()),
                ("480p".into(), "480p".into()),
                ("360p".into(), "360p".into()),
            ],
            quality_id: "1080p60".into(),
            auto_quality: false,
            low_latency: true,
            show_stats: false,
            video_stats: None,
            fullscreen: false,
            theater: false,
            live: true,
            title: "Spelar spel i hög fart!".into(),
            channel: "TestKanal".into(),
            viewers: "12 340 tittare".into(),
            markers: Vec::new(),
        }
    }

    fn vp(w: i32, h: i32, dpi_scale: f32) -> OverlayViewport {
        OverlayViewport {
            width: w,
            height: h,
            dpi_scale,
        }
    }

    #[test]
    fn ass_escaping_neutralizes_hostile_tags_newlines_and_controls() {
        let hostile = "{\\p1}m 0 0 l 9999 9999{\\p0}\n{\\fs999\\c&H0000FF&}SPOOF\r\n\\N\\n\\h\0\x07\u{202E}rtl";
        let out = escape_ass_text(hostile, 96);

        assert!(
            !out.contains('\n'),
            "newline must never enter ass-events: {out:?}"
        );
        assert!(!out.contains('\r'));
        assert!(!out.contains('\0'));
        assert!(!out.contains('\x07'));
        assert!(!out.contains('\u{202E}'));

        // Every '{' and '}' must be preceded by '\', and every original '\' must be followed by U+FEFF.
        assert!(
            !out.contains("\\N"),
            "\\N must be broken by ZWNBSP: {out:?}"
        );
        assert!(
            !out.contains("\\n"),
            "\\n must be broken by ZWNBSP: {out:?}"
        );
        assert!(
            !out.contains("\\h"),
            "\\h must be broken by ZWNBSP: {out:?}"
        );
        assert!(out.contains("\\{"));
        assert!(out.contains("\\}"));
        assert!(out.contains("\\\u{FEFF}p1"));
    }

    #[test]
    fn ass_escaping_limits_length_with_ellipsis_on_unicode_boundaries() {
        let long = "ÅÄÖ🔥".repeat(40);
        let out = escape_ass_text(&long, 20);
        assert!(out.ends_with('…'));
        assert_eq!(out.chars().count(), 20);

        let exact = "Hej världen";
        assert_eq!(escape_ass_text(exact, 20), exact);
    }

    #[test]
    fn layout_across_dpi_and_sizes_never_overlaps_or_escapes_viewport() {
        let dpis = [1.0_f32, 1.25, 1.5, 2.0];
        let logical_sizes = [
            (1920, 1080),
            (1280, 720),
            (800, 450),
            (460, 260),
            (360, 220),
            (320, 200),
            (300, 180),
            (220, 150),
            (140, 100),
            (400, 700), // vertical letterbox container
        ];

        for &scale in &dpis {
            for &(lw, lh) in &logical_sizes {
                let pw = (lw as f32 * scale).round() as i32;
                let ph = (lh as f32 * scale).round() as i32;
                for &playing in &[true, false] {
                    for &vol_exp in &[false, true] {
                        for &menu_open in &[false, true] {
                            let mut st = sample_state();
                            st.playing = playing;
                            let layout = OverlayLayout::compute(
                                vp(pw, ph, scale),
                                &st,
                                true,
                                vol_exp,
                                menu_open,
                            );
                            let rects = layout.interactive_rects();
                            for (i, r) in rects.iter().enumerate() {
                                assert!(
                                    r.x >= -0.5
                                        && r.y >= -0.5
                                        && r.right() <= pw as f32 + 0.5
                                        && r.bottom() <= ph as f32 + 0.5,
                                    "rect {r:?} out of bounds {pw}x{ph} @ {scale}x"
                                );
                                for (j, other) in rects.iter().enumerate().skip(i + 1) {
                                    assert!(
                                        !r.intersects(*other),
                                        "rects {i} ({r:?}) and {j} ({other:?}) overlap at {lw}x{lh} @ {scale}x"
                                    );
                                }
                            }
                            if let Some(zone) = layout.volume_hover_zone {
                                assert!(
                                    zone.x >= -0.5
                                        && zone.y >= -0.5
                                        && zone.right() <= pw as f32 + 0.5
                                        && zone.bottom() <= ph as f32 + 0.5,
                                    "volume hover zone {zone:?} out of bounds {pw}x{ph} @ {scale}x"
                                );
                                for other in [
                                    layout.play_pause,
                                    layout.settings,
                                    layout.theater,
                                    layout.fullscreen,
                                ]
                                .into_iter()
                                .flatten()
                                {
                                    assert!(
                                        !zone.intersects(other),
                                        "volume hover zone {zone:?} overlaps control {other:?} at {lw}x{lh} @ {scale}x"
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn small_window_hides_least_important_controls_and_fullscreen_hides_theater() {
        let st = sample_state();

        // Standard width: all controls present.
        let full = OverlayLayout::compute(vp(960, 540, 1.0), &st, true, true, false);
        assert!(full.play_pause.is_some());
        assert!(full.volume_button.is_some());
        assert!(full.volume_slider_hit.is_some());
        assert!(full.settings.is_some());
        assert!(full.theater.is_some());
        assert!(full.fullscreen.is_some());

        // 320px wide (>= 300px): theatre hidden, core controls & compact slider still present.
        let small = OverlayLayout::compute(vp(320, 200, 1.0), &st, true, true, false);
        assert!(small.play_pause.is_some());
        assert!(small.volume_button.is_some());
        assert!(small.volume_slider_hit.is_some());
        assert!(small.settings.is_some());
        assert!(small.theater.is_none());
        assert!(small.fullscreen.is_some());

        // 200% DPI on 640px physical == 320px logical -> same compact rule.
        let small_hidpi = OverlayLayout::compute(vp(640, 400, 2.0), &st, true, true, false);
        assert!(small_hidpi.theater.is_none());
        assert!(small_hidpi.play_pause.is_some());
        assert_eq!(small_hidpi.play_pause.unwrap().w, 60.0); // 30 logical * 2.0

        // Fullscreen hides theatre button.
        let mut fs = st.clone();
        fs.fullscreen = true;
        let fs_layout = OverlayLayout::compute(vp(1920, 1080, 1.0), &fs, true, false, false);
        assert!(fs_layout.theater.is_none());
        assert!(fs_layout.top_title_area.is_some());
    }

    #[test]
    fn hit_test_and_button_clicks_emit_expected_actions() {
        let mut ctrl = OverlayController::new(vp(1280, 720, 1.0));
        ctrl.set_enabled(true);
        ctrl.set_state(sample_state());

        // Wake controls with mouse move on video.
        let out = ctrl.on_mouse_move(500.0, 300.0);
        assert!(matches!(out.render, RenderDelta::Draw { .. }));
        assert_eq!(out.timer, TimerCommand::Start(OVERLAY_AUTO_HIDE));

        // Moving elsewhere on empty video must NOT redraw.
        let out2 = ctrl.on_mouse_move(520.0, 310.0);
        assert_eq!(out2.render, RenderDelta::Unchanged);
        assert_eq!(out2.cursor, CursorState::Arrow);

        // Hover and click Play/Pause.
        let play_r = ctrl.layout().play_pause.unwrap();
        let hover = ctrl.on_mouse_move(play_r.center_x(), play_r.center_y());
        assert_eq!(hover.cursor, CursorState::Hand);
        assert!(matches!(hover.render, RenderDelta::Draw { .. }));

        ctrl.on_left_down(play_r.center_x(), play_r.center_y());
        let up = ctrl.on_left_up(play_r.center_x(), play_r.center_y());
        assert_eq!(up.actions, vec![OverlayAction::TogglePause]);

        // Open settings menu -> Kvalitet -> pick 720p60.
        let cog_r = ctrl.layout().settings.unwrap();
        ctrl.on_left_down(cog_r.center_x(), cog_r.center_y());
        let open = ctrl.on_left_up(cog_r.center_x(), cog_r.center_y());
        assert_eq!(open.actions, vec![OverlayAction::OpenQualityMenu(true)]);
        assert_eq!(open.timer, TimerCommand::Stop);

        let root_menu = ctrl.layout().quality_menu.unwrap();
        assert_eq!(root_menu.view, SettingsView::Root);
        let q_row = root_menu.rows[0].rect;
        click(&mut ctrl, q_row);
        let qm = ctrl.layout().quality_menu.unwrap();
        assert_eq!(qm.view, SettingsView::Quality);
        assert_eq!(qm.rows[0].label, "Automatisk");
        let item_720 = qm.rows[2].rect;
        ctrl.on_left_down(item_720.center_x(), item_720.center_y());
        let picked = ctrl.on_left_up(item_720.center_x(), item_720.center_y());
        assert_eq!(
            picked.actions,
            vec![
                OverlayAction::SelectQuality("720p60".into()),
                OverlayAction::OpenQualityMenu(false),
            ]
        );
        assert!(!ctrl.is_quality_menu_open());
    }

    #[test]
    fn volume_hover_expand_drag_capture_and_wheel() {
        let mut ctrl = OverlayController::new(vp(1280, 720, 1.0));
        ctrl.set_enabled(true);
        ctrl.set_state(sample_state());
        ctrl.on_mouse_move(500.0, 300.0);
        assert!(ctrl.layout().volume_slider_hit.is_none());

        // Hover over volume button -> slider expands.
        let vol_btn = ctrl.layout().volume_button.unwrap();
        ctrl.on_mouse_move(vol_btn.center_x(), vol_btn.center_y());
        let slider = ctrl
            .layout()
            .volume_slider_hit
            .expect("slider should expand");
        let track = ctrl.layout().volume_slider_track.unwrap();

        // Start drag at 25% of track.
        let down = ctrl.on_left_down(track.x + track.w * 0.25, slider.center_y());
        assert_eq!(down.capture, CaptureCommand::Acquire);
        assert_eq!(down.actions, vec![OverlayAction::SetVolume(0.25)]);
        assert!(ctrl.is_dragging_volume());

        // Drag outside the window horizontally -> clamps to 1.0, keeps dragging on mouse leave.
        let leave = ctrl.on_mouse_leave();
        assert!(ctrl.is_dragging_volume());
        assert_eq!(leave.render, RenderDelta::Unchanged);

        let mv = ctrl.on_mouse_move(track.right() + 200.0, slider.center_y());
        assert_eq!(mv.actions, vec![OverlayAction::SetVolume(1.0)]);

        // Release capture.
        let up = ctrl.on_left_up(track.x + track.w * 0.5, slider.center_y());
        assert_eq!(up.capture, CaptureCommand::Release);
        assert!(!ctrl.is_dragging_volume());
        assert_eq!(up.actions, vec![OverlayAction::SetVolume(0.5)]);

        // Mouse wheel on volume zone adjusts by 5% per notch.
        let (handled, wh) = ctrl.on_mouse_wheel(vol_btn.center_x(), vol_btn.center_y(), -2.0);
        assert!(handled);
        assert_eq!(wh.actions, vec![OverlayAction::SetVolume(0.4)]);

        // Mouse wheel away from volume is not swallowed.
        let (handled_video, _) = ctrl.on_mouse_wheel(640.0, 200.0, 1.0);
        assert!(!handled_video);
    }

    #[test]
    fn double_click_video_toggles_fullscreen_but_double_click_button_does_not() {
        let mut ctrl = OverlayController::new(vp(1280, 720, 1.0));
        ctrl.set_enabled(true);
        ctrl.set_state(sample_state());
        ctrl.on_mouse_move(640.0, 360.0);

        let vol_btn = ctrl.layout().volume_button.unwrap();
        let dbl_btn = ctrl.on_left_double_click(vol_btn.center_x(), vol_btn.center_y());
        assert!(!dbl_btn.actions.contains(&OverlayAction::ToggleFullscreen));

        let dbl_vid = ctrl.on_left_double_click(640.0, 300.0);
        assert_eq!(dbl_vid.actions, vec![OverlayAction::ToggleFullscreen]);
    }

    #[test]
    fn fullscreen_cursor_hides_after_timer_and_restores_on_every_exit_path() {
        let mut ctrl = OverlayController::new(vp(1920, 1080, 1.0));
        ctrl.set_enabled(true);
        let mut st = sample_state();
        st.fullscreen = true;
        ctrl.set_state(st.clone());

        ctrl.on_mouse_move(960.0, 540.0);
        let hide = ctrl.on_hide_timer();
        assert_eq!(hide.cursor, CursorState::Hidden);
        assert_eq!(hide.render, RenderDelta::Clear);
        assert_eq!(hide.timer, TimerCommand::Stop);

        // Restore on mouse move.
        let wake = ctrl.on_mouse_move(965.0, 540.0);
        assert_eq!(wake.cursor, CursorState::Arrow);

        // Hide again, then restore on window hide (tab switch).
        ctrl.on_hide_timer();
        assert!(ctrl.is_cursor_hidden());
        let hidden_tab = ctrl.set_window_visible(false);
        assert_eq!(hidden_tab.cursor, CursorState::Arrow);
        assert!(!ctrl.is_cursor_hidden());

        // While tab is hidden, state updates do zero render work!
        st.viewers = "99 999 tittare".into();
        let no_work = ctrl.set_state(st.clone());
        assert_eq!(no_work.render, RenderDelta::Unchanged);
        assert_eq!(no_work.timer, TimerCommand::Keep);

        // Show tab again, hide cursor, then restore on deactivation (another window opens).
        ctrl.set_window_visible(true);
        ctrl.on_mouse_move(960.0, 540.0);
        ctrl.on_hide_timer();
        assert!(ctrl.is_cursor_hidden());
        ctrl.restore_cursor();
        assert_eq!(ctrl.cursor_state(), CursorState::Arrow);
        assert!(!ctrl.is_cursor_hidden());

        // Hide cursor, then restore on exiting fullscreen.
        ctrl.on_mouse_move(960.0, 540.0);
        ctrl.on_hide_timer();
        assert!(ctrl.is_cursor_hidden());
        st.fullscreen = false;
        let exit_fs = ctrl.set_state(st);
        assert_eq!(exit_fs.cursor, CursorState::Arrow);
    }

    #[test]
    fn paused_keeps_center_play_visible_and_clickable_without_timers() {
        let mut ctrl = OverlayController::new(vp(1280, 720, 1.0));
        ctrl.set_enabled(true);
        let mut st = sample_state();
        st.playing = true;
        let playing_out = ctrl.set_state(st.clone());
        assert_eq!(playing_out.render, RenderDelta::Clear);

        st.playing = false;
        let out = ctrl.set_state(st);
        assert!(matches!(out.render, RenderDelta::Draw { .. }));
        assert_eq!(out.timer, TimerCommand::Keep);

        let cp = ctrl
            .layout()
            .center_play
            .expect("center play shown when paused");
        ctrl.on_left_down(cp.center_x(), cp.center_y());
        let up = ctrl.on_left_up(cp.center_x(), cp.center_y());
        assert_eq!(up.actions, vec![OverlayAction::TogglePause]);
    }

    #[test]
    fn ass_render_uses_segoe_ui_and_never_embeds_unescaped_hostile_title() {
        let mut st = sample_state();
        st.fullscreen = true;
        st.title = "Hostile {\\fs999}Title\n{\\pos(0,0)}Injected\\NLine".into();
        let layout = OverlayLayout::compute_view(
            vp(1280, 720, 1.0),
            &st,
            true,
            true,
            true,
            SettingsView::Quality,
        );
        let ass = render_ass_overlay(&layout, &st, Some(HitTarget::Settings), None, true);

        assert!(ass.contains("\\fnSegoe UI"));
        assert!(ass.contains("Kvalitet"));
        assert!(ass.contains("Automatisk"));
        assert!(ass.contains("1080p60 (Källa)"));
        assert!(!ass.contains("{\\fs999}"));
        assert!(!ass.contains("{\\pos(0,0)}Injected"));
        for line in ass.lines() {
            assert!(
                line.starts_with('{'),
                "every ASS event must start with our controlled override tag block: {line}"
            );
        }
    }

    fn playing_controller() -> OverlayController {
        let mut ctrl = OverlayController::new(vp(1280, 720, 1.0));
        ctrl.set_enabled(true);
        ctrl.set_state(sample_state());
        ctrl.on_mouse_move(500.0, 300.0);
        ctrl
    }

    fn click(ctrl: &mut OverlayController, r: Rect) -> Vec<OverlayAction> {
        let mut actions = ctrl.on_left_down(r.center_x(), r.center_y()).actions;
        actions.extend(ctrl.on_left_up(r.center_x(), r.center_y()).actions);
        actions
    }

    #[test]
    fn entering_fullscreen_with_a_resting_pointer_hides_the_cursor() {
        let mut ctrl = OverlayController::new(vp(1920, 1080, 1.0));
        ctrl.set_enabled(true);
        let mut st = sample_state();
        ctrl.set_state(st.clone());
        st.fullscreen = true;
        let entered = ctrl.set_state(st);
        assert_eq!(entered.timer, TimerCommand::Start(OVERLAY_AUTO_HIDE));
        assert_eq!(ctrl.on_hide_timer().cursor, CursorState::Hidden);
        // A keyboard shortcut shows the controls, not the cursor.
        assert_eq!(ctrl.show_for(OVERLAY_AUTO_HIDE).cursor, CursorState::Hidden);
    }

    #[test]
    fn a_move_without_movement_does_not_wake_the_controls() {
        let mut ctrl = playing_controller();
        ctrl.on_hide_timer();
        let same = ctrl.on_mouse_move(500.0, 300.0);
        assert_eq!(same.render, RenderDelta::Unchanged);
        assert_eq!(same.timer, TimerCommand::Keep);
        assert!(!ctrl.is_controls_visible());
    }

    #[test]
    fn late_state_during_a_drag_keeps_the_dragged_volume() {
        let mut ctrl = playing_controller();
        let button = ctrl.layout().volume_button.unwrap();
        ctrl.on_mouse_move(button.center_x(), button.center_y());
        let track = ctrl.layout().volume_slider_track.unwrap();
        ctrl.on_left_down(track.x, track.center_y());
        let mut late = sample_state();
        late.viewers = "1 tittare".into();
        ctrl.set_state(late);
        assert_eq!(ctrl.state.volume, 0.0);
    }

    #[test]
    fn releasing_a_drag_outside_the_video_hides_the_controls() {
        let mut ctrl = playing_controller();
        let button = ctrl.layout().volume_button.unwrap();
        ctrl.on_mouse_move(button.center_x(), button.center_y());
        let track = ctrl.layout().volume_slider_track.unwrap();
        ctrl.on_left_down(track.x, track.center_y());
        ctrl.on_mouse_leave();
        let up = ctrl.on_left_up(-20.0, -20.0);
        assert_eq!(up.capture, CaptureCommand::Release);
        assert_eq!(up.render, RenderDelta::Clear);
        assert_eq!(up.timer, TimerCommand::Stop);
    }

    #[test]
    fn scrolling_down_while_muted_keeps_the_volume() {
        let mut ctrl = playing_controller();
        let mut st = sample_state();
        st.muted = true;
        ctrl.set_state(st);
        let button = ctrl.layout().volume_button.unwrap();
        let (handled, out) = ctrl.on_mouse_wheel(button.center_x(), button.center_y(), -1.0);
        assert!(handled);
        assert!(out.actions.is_empty());
        assert_eq!(ctrl.state.volume, 0.75);
    }

    #[test]
    fn volume_hover_zone_expands_slider_from_slider_slot_directly() {
        let mut ctrl = playing_controller();
        assert!(ctrl.layout().volume_slider_hit.is_none());
        let vol_btn = ctrl.layout().volume_button.unwrap();
        let hover_zone = ctrl
            .layout()
            .volume_hover_zone
            .expect("volume hover zone should include the slider slot");
        assert!(hover_zone.right() > vol_btn.right() + 36.0);

        let slot_x = vol_btn.right() + (hover_zone.right() - vol_btn.right()) * 0.5;
        let slot_y = vol_btn.center_y();

        // Hover directly over the empty slider slot -> expands immediately with hand cursor.
        let hover = ctrl.on_mouse_move(slot_x, slot_y);
        assert_eq!(hover.cursor, CursorState::Hand);
        assert!(ctrl.layout().volume_slider_hit.is_some());
        let track = ctrl.layout().volume_slider_track.unwrap();

        // Drag and wheel work immediately in the expanded slider slot.
        let drag = ctrl.on_left_down(track.x + track.w * 0.25, slot_y);
        assert_eq!(drag.capture, CaptureCommand::Acquire);
        assert_eq!(drag.actions, vec![OverlayAction::SetVolume(0.25)]);
        ctrl.on_left_up(track.x + track.w * 0.25, slot_y);

        let (handled, wheel) = ctrl.on_mouse_wheel(slot_x, slot_y, 2.0);
        assert!(handled);
        assert_eq!(wheel.actions, vec![OverlayAction::SetVolume(0.35)]);

        // Moving away collapses the slider.
        ctrl.on_mouse_move(640.0, 200.0);
        assert!(ctrl.layout().volume_slider_hit.is_none());

        // Mouse wheel directly on the unexpanded slider slot expands and adjusts volume.
        let (handled2, wheel2) = ctrl.on_mouse_wheel(slot_x, slot_y, -1.0);
        assert!(handled2);
        assert!(ctrl.layout().volume_slider_hit.is_some());
        assert_eq!(wheel2.actions, vec![OverlayAction::SetVolume(0.3)]);

        // Direct click-drag on the unexpanded slider slot (without prior hover) expands and drags.
        ctrl.on_mouse_move(640.0, 200.0);
        assert!(ctrl.layout().volume_slider_hit.is_none());
        let direct_down = ctrl.on_left_down(track.x + track.w * 0.75, slot_y);
        assert_eq!(direct_down.capture, CaptureCommand::Acquire);
        assert!(ctrl.layout().volume_slider_hit.is_some());
        assert_eq!(direct_down.actions, vec![OverlayAction::SetVolume(0.75)]);
        ctrl.on_left_up(track.x + track.w * 0.75, slot_y);

        // When a quality menu overlaps the slider slot, hovering it does NOT expand the slider.
        let mut narrow = OverlayController::new(vp(320, 220, 1.0));
        narrow.set_enabled(true);
        narrow.set_state(sample_state());
        narrow.on_mouse_move(160.0, 110.0);
        let cog = narrow.layout().settings.unwrap();
        click(&mut narrow, cog);
        let n_btn = narrow.layout().volume_button.unwrap();
        let n_zone = narrow.layout().volume_hover_zone.unwrap();
        if let Some(qm) = narrow.layout().quality_menu {
            let n_slot_x = n_btn.right() + (n_zone.right() - n_btn.right()) * 0.5;
            let n_slot_y = n_btn.center_y();
            if qm.panel.contains(n_slot_x, n_slot_y) {
                narrow.on_mouse_move(n_slot_x, n_slot_y);
                assert!(narrow.layout().volume_slider_hit.is_none());
            }
        }
    }

    #[test]
    fn quality_menu_closes_on_outside_press_and_picking_never_toggles_fullscreen() {
        let mut ctrl = playing_controller();
        let cog = ctrl.layout().settings.unwrap();
        click(&mut ctrl, cog);
        let play = ctrl.layout().play_pause.unwrap();
        assert_eq!(
            click(&mut ctrl, play),
            vec![
                OverlayAction::OpenQualityMenu(false),
                OverlayAction::TogglePause
            ]
        );

        click(&mut ctrl, cog);
        let q_row = ctrl.layout().quality_menu.unwrap().rows[0].rect;
        click(&mut ctrl, q_row);
        let item = ctrl.layout().quality_menu.unwrap().rows[0].rect;
        click(&mut ctrl, item);
        let second = ctrl.on_left_double_click(item.center_x(), item.center_y());
        assert!(second.actions.is_empty());
    }

    #[test]
    fn extended_settings_submenus_popout_and_stats_hud() {
        let mut ctrl = playing_controller();
        let cog = ctrl.layout().settings.unwrap();
        click(&mut ctrl, cog);

        // Advanced -> toggle low latency & video stats (menu stays open).
        let adv_row = ctrl.layout().quality_menu.unwrap().rows[1].rect;
        click(&mut ctrl, adv_row);
        assert_eq!(ctrl.layout().quality_menu.unwrap().view, SettingsView::Advanced);
        let ll_row = ctrl.layout().quality_menu.unwrap().rows[0].rect;
        assert_eq!(click(&mut ctrl, ll_row), vec![OverlayAction::ToggleLowLatency]);
        let stats_row = ctrl.layout().quality_menu.unwrap().rows[1].rect;
        assert_eq!(click(&mut ctrl, stats_row), vec![OverlayAction::ToggleVideoStats]);
        assert!(ctrl.is_quality_menu_open());

        // Back header returns to Root.
        let hdr = ctrl.layout().quality_menu.unwrap().header;
        click(&mut ctrl, hdr);
        assert_eq!(ctrl.layout().quality_menu.unwrap().view, SettingsView::Root);

        // Shortcuts submenu renders labels.
        let sc_row = ctrl.layout().quality_menu.unwrap().rows[2].rect;
        click(&mut ctrl, sc_row);
        let sc_layout = ctrl.layout();
        let sc_ass = render_ass_overlay(&sc_layout, &ctrl.state, None, None, true);
        assert!(sc_ass.contains("Kortkommandon"));
        assert!(sc_ass.contains("Mellanslag"));

        // Back -> Pop-out closes menu and emits PopoutPlayer.
        let back_hdr = ctrl.layout().quality_menu.unwrap().header;
        click(&mut ctrl, back_hdr);
        let pop_row = ctrl.layout().quality_menu.unwrap().rows[3].rect;
        assert_eq!(
            click(&mut ctrl, pop_row),
            vec![OverlayAction::OpenQualityMenu(false), OverlayAction::PopoutPlayer]
        );
        assert!(!ctrl.is_quality_menu_open());

        // Video stats HUD renders even when controls are hidden.
        let mut st = sample_state();
        st.show_stats = true;
        st.low_latency = false;
        st.video_stats = Some(VideoStats {
            resolution: "1920×1080".into(),
            codec: "h264".into(),
            hwdec: "d3d11va".into(),
            buffer_secs: "1.4 s".into(),
            dropped_frames: 3,
        });
        let hidden_layout = OverlayLayout::compute(vp(1280, 720, 1.0), &st, false, false, false);
        let hud_ass = render_ass_overlay(&hidden_layout, &st, None, None, false);
        assert!(hud_ass.contains("Videostatistik"));
        assert!(hud_ass.contains("1920×1080"));
        assert!(hud_ass.contains("h264 (d3d11va)"));
        assert!(hud_ass.contains("1.4 s"));
    }

    #[test]
    fn live_badge_is_top_right_and_never_overlaps_viewers_or_title() {
        for width in [300, 640, 1280, 1920] {
            let mut st = sample_state();
            st.fullscreen = true;
            st.live = true;
            st.viewers = "12 345".into();
            st.channel = "Kanal".into();
            st.title = "En mycket lång sändningstitel".into();
            let layout = OverlayLayout::compute(vp(width, 720, 1.0), &st, true, false, false);
            let badge = layout.live_badge.expect("live_badge must exist");
            assert!(
                badge.right() > (width as f32) * 0.75,
                "width={width}: badge should be top-right, got {badge:?}"
            );
            if let Some((vx, vy, max_w)) = layout.viewers_anchor {
                assert!(
                    vx + max_w <= badge.x,
                    "width={width}: viewers overlapped badge (vx={vx}, max_w={max_w}, badge={badge:?}, vy={vy})"
                );
            }
            if let Some(title_area) = layout.top_title_area {
                assert!(
                    !title_area.intersects(badge),
                    "width={width}: title overlapped badge"
                );
            }
        }
    }

    #[test]
    fn tooltip_labels_clamping_and_ass_rendering() {
        let mut st = sample_state();
        st.playing = true;
        st.muted = false;
        st.volume = 0.8;
        st.theater = false;
        st.fullscreen = false;
        assert_eq!(
            tooltip_text_for(HitTarget::PlayPause, &st),
            Some("Pausa (Mellanslag)")
        );
        assert_eq!(
            tooltip_text_for(HitTarget::VolumeButton, &st),
            Some("Stäng av ljud (M)")
        );
        assert_eq!(
            tooltip_text_for(HitTarget::Settings, &st),
            Some("Inställningar")
        );
        assert_eq!(
            tooltip_text_for(HitTarget::Theater, &st),
            Some("Teaterläge (Alt+T)")
        );
        assert_eq!(
            tooltip_text_for(HitTarget::Fullscreen, &st),
            Some("Helskärm (F)")
        );

        st.playing = false;
        st.muted = true;
        st.theater = true;
        st.fullscreen = true;
        assert_eq!(
            tooltip_text_for(HitTarget::PlayPause, &st),
            Some("Spela (Mellanslag)")
        );
        assert_eq!(
            tooltip_text_for(HitTarget::VolumeButton, &st),
            Some("Slå på ljud (M)")
        );
        assert_eq!(
            tooltip_text_for(HitTarget::Theater, &st),
            Some("Avsluta teaterläge (Alt+T)")
        );
        assert_eq!(
            tooltip_text_for(HitTarget::Fullscreen, &st),
            Some("Avsluta helskärm (F)")
        );

        st.fullscreen = false;
        let layout = OverlayLayout::compute(vp(640, 360, 1.0), &st, true, false, false);
        let play_rect =
            tooltip_rect_for(&layout, HitTarget::PlayPause, "Spela (Mellanslag)").unwrap();
        assert!(play_rect.x >= 6.0 && play_rect.y >= 0.0);
        let fs_rect =
            tooltip_rect_for(&layout, HitTarget::Fullscreen, "Helskärm (F)").unwrap();
        assert!(fs_rect.right() <= 634.0 && fs_rect.y >= 0.0);

        let ass_hover = render_ass_overlay(&layout, &st, Some(HitTarget::PlayPause), None, false);
        assert!(ass_hover.contains("Spela (Mellanslag)"));

        let ass_menu = render_ass_overlay(&layout, &st, Some(HitTarget::PlayPause), None, true);
        assert!(!ass_menu.contains("Spela (Mellanslag)"));
    }

    #[test]
    fn clip_button_layout_tooltip_and_action() {
        let mut st = sample_state();
        st.live = true;
        let narrow = OverlayLayout::compute(vp(360, 240, 1.0), &st, true, false, false);
        assert!(narrow.clip.is_none());

        let wide = OverlayLayout::compute(vp(1280, 720, 1.0), &st, true, false, false);
        let clip_rect = wide.clip.expect("clip button visible on wide live viewport");
        let settings_rect = wide.settings.expect("settings cog visible");
        assert!(!clip_rect.intersects(settings_rect));
        assert_eq!(
            tooltip_text_for(HitTarget::Clip, &st),
            Some("Skapa klipp (Alt+X)")
        );

        st.live = false;
        let offline = OverlayLayout::compute(vp(1280, 720, 1.0), &st, true, false, false);
        assert!(offline.clip.is_none());

        let mut ctrl = OverlayController::new(vp(1280, 720, 1.0));
        ctrl.set_enabled(true);
        ctrl.set_state(sample_state());
        ctrl.on_mouse_move(clip_rect.center_x(), clip_rect.center_y());
        assert_eq!(ctrl.cursor_state(), CursorState::Hand);
        ctrl.on_left_down(clip_rect.center_x(), clip_rect.center_y());
        let out = ctrl.on_left_up(clip_rect.center_x(), clip_rect.center_y());
        assert_eq!(out.actions, vec![OverlayAction::CreateClip]);
    }

    #[test]
    fn stream_markers_render_and_escape_tooltip() {
        let mut st = sample_state();
        st.markers = vec![
            StreamMarker {
                label: "{\\fs99}Hostile\nMarker".into(),
                position: 0.25,
            },
            StreamMarker {
                label: "Kategori: Valorant".into(),
                position: 0.85,
            },
        ];
        let layout = OverlayLayout::compute(vp(1280, 720, 1.0), &st, true, false, false);
        assert!(layout.marker_track.is_some());
        assert_eq!(layout.marker_dots.len(), 2);
        let (dot0, idx0) = layout.marker_dots[0];
        assert_eq!(idx0, 0);
        assert_eq!(
            layout.hit_test(dot0.center_x(), dot0.center_y()),
            Some(HitTarget::Marker(0))
        );
        assert!(!HitTarget::Marker(0).is_clickable());

        let ass = render_ass_overlay(&layout, &st, Some(HitTarget::Marker(0)), None, false);
        assert!(ass.contains("\\{"));
        assert!(!ass.contains("{\\fs99}"));
        assert!(ass.contains("Hostile Marker"));
    }
}
