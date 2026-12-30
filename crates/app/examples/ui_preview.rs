#[path = "../src/chrome.rs"]
mod chrome;

use std::cell::{Cell, RefCell};
use std::env;
use std::rc::Rc;
use std::time::Duration;

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use slint::winit_030::winit::dpi::{PhysicalPosition, PhysicalSize};
use slint::winit_030::winit::event::WindowEvent;
use slint::winit_030::{EventResult, WinitWindowAccessor};
use slint::{
    BackendSelector, ComponentHandle, Image, Rgba8Pixel, SharedPixelBuffer, Timer, TimerMode,
    VecModel,
};

slint::include_modules!();

#[derive(Clone)]
struct MockTabState {
    id: i32,
    title: String,
    url: String,
    page_kind: PageKind,
    secure: bool,
    loading: bool,
    audible: bool,
    native: bool,
    can_go_back: bool,
    can_go_forward: bool,
    error_text: String,
    favicon: Option<Image>,
    adblock_site: String,
    adblock_active: bool,
    adblock_blocked_count: i32,
}

impl MockTabState {
    fn to_tab_info(&self) -> TabInfo {
        TabInfo {
            id: self.id,
            title: self.title.as_str().into(),
            favicon: self.favicon.clone().unwrap_or_default(),
            has_favicon: self.favicon.is_some(),
            loading: self.loading,
            audible: self.audible,
            muted: false,
            native: self.native,
        }
    }
}

struct PreviewConfig {
    renderer: String,
    tab_count: usize,
    window_pos: (i32, i32),
    window_size: (u32, u32),
    page_override: Option<PageKind>,
    active_index: Option<usize>,
    hover_tab_index: Option<usize>,
    focus_address: bool,
    ram_expanded: bool,
    force_loading: bool,
    max_hover: bool,
    resize_bench: bool,
    exit_after_secs: Option<f64>,
}

fn env_flag(name: &str) -> bool {
    env::var(name)
        .ok()
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
        .unwrap_or(false)
}

fn parse_pair<T: std::str::FromStr>(raw: &str) -> Option<(T, T)> {
    let (a, b) = raw.split_once(',')?;
    Some((a.trim().parse().ok()?, b.trim().parse().ok()?))
}

impl PreviewConfig {
    fn from_env() -> Self {
        let renderer = env::var("SIMPLEBROWSER_RENDERER")
            .ok()
            .map(|v| v.trim().to_ascii_lowercase())
            .filter(|v| matches!(v.as_str(), "skia" | "software"))
            .unwrap_or_else(|| "software".to_string());

        let tab_count = env::var("SIMPLEBROWSER_PREVIEW_TABS")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .map(|n| n.clamp(1, 40))
            .unwrap_or(4);

        // Contract defaults: secondary monitor (2560, 139), size 950x1000.
        let window_pos = env::var("SIMPLEBROWSER_WINDOW_POS")
            .ok()
            .and_then(|v| parse_pair::<i32>(&v))
            .unwrap_or((2560, 139));
        let window_size = env::var("SIMPLEBROWSER_WINDOW_SIZE")
            .ok()
            .and_then(|v| parse_pair::<u32>(&v))
            .unwrap_or((950, 1000));

        let page_override = env::var("SIMPLEBROWSER_PREVIEW_PAGE")
            .ok()
            .and_then(|v| match v.trim().to_ascii_lowercase().as_str() {
                "web" => Some(PageKind::Web),
                "new-tab" | "newtab" => Some(PageKind::NewTab),
                "video" => Some(PageKind::Video),
                "error" => Some(PageKind::Error),
                "settings" => Some(PageKind::Settings),
                _ => None,
            });

        let active_index = env::var("SIMPLEBROWSER_PREVIEW_ACTIVE")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok());

        let hover_tab_index = env::var("SIMPLEBROWSER_PREVIEW_HOVER_TAB")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok());

        let exit_after_secs = env::var("SIMPLEBROWSER_PREVIEW_EXIT_AFTER")
            .ok()
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|&s| s.is_finite() && s > 0.0);

        Self {
            renderer,
            tab_count,
            window_pos,
            window_size,
            page_override,
            active_index,
            hover_tab_index,
            focus_address: env_flag("SIMPLEBROWSER_PREVIEW_FOCUS_ADDRESS"),
            ram_expanded: env_flag("SIMPLEBROWSER_PREVIEW_RAM_EXPANDED"),
            force_loading: env_flag("SIMPLEBROWSER_PREVIEW_LOADING"),
            max_hover: env_flag("SIMPLEBROWSER_PREVIEW_MAX_HOVER"),
            resize_bench: env_flag("SIMPLEBROWSER_PREVIEW_RESIZE_BENCH"),
            exit_after_secs,
        }
    }
}

/// Generates a clean 16x16 rounded colored badge icon so previews exercise real favicon images.
fn make_badge_favicon(r: u8, g: u8, b: u8) -> Image {
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(16, 16);
    let pixels = buf.make_mut_slice();
    for y in 0..16i32 {
        for x in 0..16i32 {
            let dx = (x as f32) - 7.5;
            let dy = (y as f32) - 7.5;
            let dist = (dx * dx + dy * dy).sqrt();
            let idx = (y * 16 + x) as usize;
            if dist <= 6.2 {
                let is_center = dist <= 2.4;
                pixels[idx] = if is_center {
                    Rgba8Pixel::new(255, 255, 255, 255)
                } else {
                    Rgba8Pixel::new(r, g, b, 255)
                };
            } else if dist <= 7.1 {
                let alpha = ((7.1 - dist) / 0.9 * 255.0).clamp(0.0, 255.0) as u8;
                pixels[idx] = Rgba8Pixel::new(r, g, b, alpha);
            } else {
                pixels[idx] = Rgba8Pixel::new(0, 0, 0, 0);
            }
        }
    }
    Image::from_rgba8(buf)
}

struct TabTemplate {
    title: &'static str,
    url: &'static str,
    page_kind: PageKind,
    secure: bool,
    loading: bool,
    audible: bool,
    native: bool,
    favicon_rgb: Option<(u8, u8, u8)>,
    adblock_site: &'static str,
    adblock_active: bool,
    adblock_blocked_count: i32,
}

fn build_mock_tabs(count: usize, force_loading: bool) -> Vec<MockTabState> {
    let templates = [
        TabTemplate {
            title: "Ny flik",
            url: "",
            page_kind: PageKind::NewTab,
            secure: false,
            loading: false,
            audible: false,
            native: false,
            favicon_rgb: None,
            adblock_site: "",
            adblock_active: true,
            adblock_blocked_count: 0,
        },
        TabTemplate {
            title: "Twitch — GamesDoneQuick (Live 1080p60)",
            url: "https://www.twitch.tv/gamesdonequick",
            page_kind: PageKind::Video,
            secure: true,
            loading: false,
            audible: true,
            native: true,
            favicon_rgb: Some((145, 70, 255)),
            adblock_site: "",
            adblock_active: true,
            adblock_blocked_count: 0,
        },
        TabTemplate {
            title: "Rust Programming Language — Dokumentation och paket",
            url: "https://www.rust-lang.org/learn",
            page_kind: PageKind::Web,
            secure: true,
            loading: true,
            audible: false,
            native: false,
            favicon_rgb: Some((251, 84, 43)),
            adblock_site: "rust-lang.org",
            adblock_active: true,
            adblock_blocked_count: 0,
        },
        TabTemplate {
            title: "Expressen — Senaste nyheterna just nu i Sverige och världen",
            url: "https://www.expressen.se",
            page_kind: PageKind::Web,
            secure: true,
            loading: false,
            audible: false,
            native: false,
            favicon_rgb: None, // exercises generic globe fallback
            adblock_site: "expressen.se",
            adblock_active: true,
            adblock_blocked_count: 24,
        },
        TabTemplate {
            title: "YouTube — Lofi beats to code to",
            url: "https://www.youtube.com/watch?v=jfKfPfyJRdk",
            page_kind: PageKind::Web,
            secure: true,
            loading: false,
            audible: true,
            native: false,
            favicon_rgb: Some((217, 48, 37)),
            adblock_site: "youtube.com",
            adblock_active: true,
            adblock_blocked_count: 112,
        },
        TabTemplate {
            title: "GitHub — SimpleBrowser / Fas 1 UI",
            url: "https://github.com/simplebrowser/app",
            page_kind: PageKind::Web,
            secure: true,
            loading: false,
            audible: false,
            native: false,
            favicon_rgb: Some((88, 96, 112)),
            adblock_site: "github.com",
            adblock_active: false,
            adblock_blocked_count: 0,
        },
        TabTemplate {
            title: "Wikipedia — Webbläsare och renderingsmotorer",
            url: "https://sv.wikipedia.org/wiki/Webbl%C3%A4sare",
            page_kind: PageKind::Web,
            secure: true,
            loading: false,
            audible: false,
            native: false,
            favicon_rgb: None,
            adblock_site: "wikipedia.org",
            adblock_active: true,
            adblock_blocked_count: 1,
        },
        TabTemplate {
            title: "Reddit — r/rust diskussioner",
            url: "https://www.reddit.com/r/rust/",
            page_kind: PageKind::Web,
            secure: true,
            loading: false,
            audible: false,
            native: false,
            favicon_rgb: Some((255, 69, 0)),
            adblock_site: "reddit.com",
            adblock_active: true,
            adblock_blocked_count: 18,
        },
    ];

    (0..count)
        .map(|i| {
            let tpl = &templates[i % templates.len()];
            let label = if i < templates.len() {
                tpl.title.to_string()
            } else {
                format!("{} ({})", tpl.title, i + 1)
            };
            MockTabState {
                id: (i + 1) as i32,
                title: label,
                url: tpl.url.to_string(),
                page_kind: tpl.page_kind,
                secure: tpl.secure,
                loading: tpl.loading || (force_loading && i == 0),
                audible: tpl.audible,
                native: tpl.native,
                can_go_back: i > 0,
                can_go_forward: i % 2 == 1,
                error_text: "Kunde inte nå servern (ERR_NAME_NOT_RESOLVED). Kontrollera webbadressen eller nätverksanslutningen.".to_string(),
                favicon: tpl.favicon_rgb.map(|(r, g, b)| make_badge_favicon(r, g, b)),
                adblock_site: tpl.adblock_site.to_string(),
                adblock_active: tpl.adblock_active,
                adblock_blocked_count: tpl.adblock_blocked_count,
            }
        })
        .collect()
}

fn sync_chrome_rects(ui: &MainWindow, hwnd: isize) {
    let scale = ui.window().scale_factor().max(0.5);
    let to_px = |logical: f32| (logical * scale).round() as i32;

    let strip_h = to_px(ui.get_tab_strip_height());
    let tabs_l = to_px(ui.get_tabs_area_left());
    let tabs_r = to_px(ui.get_tabs_area_right());
    let win_l = to_px(ui.get_window_buttons_left());
    let win_r = to_px(ui.get_window_buttons_right());
    let max_l = to_px(ui.get_max_button_left());
    let max_r = to_px(ui.get_max_button_right());

    let interactive = [(tabs_l, 0, tabs_r, strip_h), (win_l, 0, win_r, strip_h)];
    chrome::set_interactive_rects(hwnd, strip_h, &interactive);
    chrome::set_max_button_rect(hwnd, Some((max_l, 0, max_r, strip_h)));
}

fn apply_active_tab_to_ui(
    ui: &MainWindow,
    tabs: &[MockTabState],
    active_id: i32,
    page_override: Option<PageKind>,
) {
    let Some(tab) = tabs.iter().find(|t| t.id == active_id).or_else(|| tabs.first()) else {
        return;
    };
    ui.set_active_tab_id(tab.id);
    let page = page_override.unwrap_or(tab.page_kind);
    ui.set_page_kind(page);
    ui.set_address_text(tab.url.as_str().into());
    ui.set_secure(tab.secure);
    ui.set_loading(tab.loading);
    ui.set_can_go_back(tab.can_go_back);
    ui.set_can_go_forward(tab.can_go_forward);
    ui.set_error_text(tab.error_text.as_str().into());
    let shield_vis = page == PageKind::Web && !tab.adblock_site.is_empty();
    ui.set_adblock_visible(shield_vis);
    ui.set_adblock_active(tab.adblock_active);
    ui.set_adblock_blocked_count(if tab.adblock_active {
        tab.adblock_blocked_count
    } else {
        0
    });
    ui.set_adblock_site(tab.adblock_site.as_str().into());
}

fn refresh_tab_model(model: &Rc<VecModel<TabInfo>>, tabs: &[MockTabState]) {
    let items: Vec<TabInfo> = tabs.iter().map(MockTabState::to_tab_info).collect();
    model.set_vec(items);
}

/// The settings page with an open version list, all made up.
fn fill_settings_page(ui: &MainWindow, light: bool) {
    ui.global::<Theme>().set_light(light);
    ui.set_settings_data(SettingsData {
        search_engine: "google".into(),
        app_version: "0.4.1".into(),
        light_theme: light,
        ..Default::default()
    });
    let view = ui.global::<UpdateView>();
    view.set_installed(true);
    view.set_automatic(true);
    view.set_status("Du har den senaste versionen".into());
    view.set_versions_open(true);
    let rows: Vec<VersionRow> = [
        ("0.4.1", "2026-12-20"),
        ("0.4.0", "2026-12-02"),
        ("0.3.3", "2026-11-14"),
    ]
    .iter()
    .enumerate()
    .map(|(i, (version, date))| VersionRow {
        version: (*version).into(),
        date: (*date).into(),
        installed: i == 0,
        older: i > 0,
    })
    .collect();
    view.set_versions(Rc::new(VecModel::from(rows)).into());
    view.on_action(|action| println!("update action: {action}"));
}

fn main() {
    let cfg = PreviewConfig::from_env();
    let init_pos = cfg.window_pos;
    let init_size = cfg.window_size;

    let selector = BackendSelector::new()
        .backend_name("winit".into())
        .renderer_name(cfg.renderer.clone())
        .with_winit_window_attributes_hook(move |attrs| {
            attrs
                .with_position(PhysicalPosition::new(init_pos.0, init_pos.1))
                .with_inner_size(PhysicalSize::new(init_size.0, init_size.1))
                .with_active(false)
        });

    if let Err(err) = selector.select() {
        eprintln!(
            "Failed to initialize Slint backend ({}): {err}",
            cfg.renderer
        );
        return;
    }

    let ui = MainWindow::new().expect("Failed to create MainWindow");

    let initial_tabs = build_mock_tabs(cfg.tab_count, cfg.force_loading);
    let active_idx = cfg
        .active_index
        .unwrap_or(0)
        .min(initial_tabs.len().saturating_sub(1));
    let initial_active_id = initial_tabs[active_idx].id;
    let next_tab_id = Rc::new(Cell::new((initial_tabs.len() as i32) + 1));

    let tabs_state = Rc::new(RefCell::new(initial_tabs));
    let tab_model = Rc::new(VecModel::<TabInfo>::default());
    refresh_tab_model(&tab_model, &tabs_state.borrow());
    ui.set_tabs(tab_model.clone().into());

    ui.set_ram_text("172 MB".into());
    ui.set_ram_details("App: 42 MB | WebView2 (6 proc): 130 MB | Totalt: 172 MB".into());
    ui.set_ram_expanded(cfg.ram_expanded);

    apply_active_tab_to_ui(
        &ui,
        &tabs_state.borrow(),
        initial_active_id,
        cfg.page_override,
    );

    if let Some(hover_idx) = cfg.hover_tab_index
        && let Some(tab) = tabs_state.borrow().get(hover_idx)
    {
        ui.set_preview_hover_tab_id(tab.id);
    }

    if cfg.focus_address {
        ui.set_preview_address_focused(true);
        ui.invoke_focus_address();
    }

    if cfg.max_hover {
        ui.set_max_button_hovered(true);
    }

    if cfg.page_override == Some(PageKind::Settings) {
        fill_settings_page(&ui, env_flag("SIMPLEBROWSER_PREVIEW_LIGHT"));
    }

    let hwnd_cell: Rc<Cell<Option<isize>>> = Rc::new(Cell::new(None));

    // Keep hit-test rects and maximized state updated on resize & DPI change.
    {
        let ui_weak = ui.as_weak();
        let hwnd_cell = Rc::clone(&hwnd_cell);
        ui.window().on_winit_window_event(move |_winit_win, event| {
            if matches!(
                event,
                WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. }
            ) && let Some(hwnd) = hwnd_cell.get()
                && let Some(ui) = ui_weak.upgrade()
            {
                ui.set_window_maximized(chrome::is_maximized(hwnd));
                sync_chrome_rects(&ui, hwnd);
            }
            EventResult::Propagate
        });
    }

    // Install custom Win32 chrome subclass once winit creates the HWND.
    {
        let ui_weak = ui.as_weak();
        let hwnd_cell = Rc::clone(&hwnd_cell);
        let init_pos = cfg.window_pos;
        let init_size = cfg.window_size;
        slint::spawn_local(async move {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let Ok(winit_win) = ui.window().winit_window().await else {
                return;
            };
            let _ = winit_win.request_inner_size(PhysicalSize::new(init_size.0, init_size.1));
            winit_win.set_outer_position(PhysicalPosition::new(init_pos.0, init_pos.1));

            let hwnd = match winit_win.window_handle() {
                Ok(h) => match h.as_raw() {
                    RawWindowHandle::Win32(w) => w.hwnd.get(),
                    _ => return,
                },
                Err(_) => return,
            };
            drop(winit_win);

            hwnd_cell.set(Some(hwnd));
            if let Err(err) = chrome::install(hwnd) {
                eprintln!("chrome::install failed: {err}");
            }

            let ui_for_max = ui.as_weak();
            chrome::set_max_button_state_callback(hwnd, move |hovered, pressed| {
                let ui_weak = ui_for_max.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_max_button_hovered(hovered);
                        ui.set_max_button_pressed(pressed);
                    }
                });
            });

            ui.set_window_maximized(chrome::is_maximized(hwnd));
            sync_chrome_rects(&ui, hwnd);
        })
        .expect("spawn_local failed");
    }

    // Tab strip & toolbar mock interactions
    {
        let ui_weak = ui.as_weak();
        let tabs_state = Rc::clone(&tabs_state);
        let tab_model = Rc::clone(&tab_model);
        let next_tab_id = Rc::clone(&next_tab_id);
        let hwnd_cell = Rc::clone(&hwnd_cell);
        ui.on_new_tab(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let id = next_tab_id.get();
            next_tab_id.set(id + 1);
            let mut tabs = tabs_state.borrow_mut();
            tabs.push(MockTabState {
                id,
                title: "Ny flik".to_string(),
                url: String::new(),
                page_kind: PageKind::NewTab,
                secure: false,
                loading: false,
                audible: false,
                native: false,
                can_go_back: false,
                can_go_forward: false,
                error_text: String::new(),
                favicon: None,
                adblock_site: String::new(),
                adblock_active: true,
                adblock_blocked_count: 0,
            });
            refresh_tab_model(&tab_model, &tabs);
            apply_active_tab_to_ui(&ui, &tabs, id, None);
            if let Some(hwnd) = hwnd_cell.get() {
                sync_chrome_rects(&ui, hwnd);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let tabs_state = Rc::clone(&tabs_state);
        let tab_model = Rc::clone(&tab_model);
        let next_tab_id = Rc::clone(&next_tab_id);
        let hwnd_cell = Rc::clone(&hwnd_cell);
        ui.on_close_tab(move |id| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let mut tabs = tabs_state.borrow_mut();
            let Some(pos) = tabs.iter().position(|t| t.id == id) else {
                return;
            };
            let was_active = ui.get_active_tab_id() == id;
            tabs.remove(pos);
            if tabs.is_empty() {
                let new_id = next_tab_id.get();
                next_tab_id.set(new_id + 1);
                tabs.push(MockTabState {
                    id: new_id,
                    title: "Ny flik".to_string(),
                    url: String::new(),
                    page_kind: PageKind::NewTab,
                    secure: false,
                    loading: false,
                    audible: false,
                    native: false,
                    can_go_back: false,
                    can_go_forward: false,
                    error_text: String::new(),
                    favicon: None,
                    adblock_site: String::new(),
                    adblock_active: true,
                    adblock_blocked_count: 0,
                });
            }
            let next_active = if was_active {
                tabs[pos.min(tabs.len() - 1)].id
            } else {
                ui.get_active_tab_id()
            };
            refresh_tab_model(&tab_model, &tabs);
            apply_active_tab_to_ui(&ui, &tabs, next_active, None);
            if let Some(hwnd) = hwnd_cell.get() {
                sync_chrome_rects(&ui, hwnd);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let tabs_state = Rc::clone(&tabs_state);
        ui.on_activate_tab(move |id| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            apply_active_tab_to_ui(&ui, &tabs_state.borrow(), id, None);
        });
    }

    {
        let tabs_state = Rc::clone(&tabs_state);
        let tab_model = Rc::clone(&tab_model);
        ui.on_move_tab(move |id, new_idx| {
            let mut tabs = tabs_state.borrow_mut();
            let Some(old_idx) = tabs.iter().position(|t| t.id == id) else {
                return;
            };
            let target = (new_idx.max(0) as usize).min(tabs.len().saturating_sub(1));
            if old_idx != target {
                let item = tabs.remove(old_idx);
                tabs.insert(target, item);
                refresh_tab_model(&tab_model, &tabs);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let tabs_state = Rc::clone(&tabs_state);
        let tab_model = Rc::clone(&tab_model);
        ui.on_navigate(move |raw| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return;
            }
            let active_id = ui.get_active_tab_id();
            let mut tabs = tabs_state.borrow_mut();
            if let Some(tab) = tabs.iter_mut().find(|t| t.id == active_id) {
                let url = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                    trimmed.to_string()
                } else if trimmed.contains('.') && !trimmed.contains(' ') {
                    format!("https://{trimmed}")
                } else {
                    format!("https://duckduckgo.com/?q={trimmed}")
                };
                tab.secure = url.starts_with("https://");
                tab.url = url.clone();
                tab.title = trimmed.to_string();
                tab.page_kind = if trimmed.contains("error") {
                    PageKind::Error
                } else {
                    PageKind::Web
                };
                tab.adblock_site = if tab.page_kind == PageKind::Web {
                    trimmed.to_string()
                } else {
                    String::new()
                };
                tab.adblock_active = true;
                tab.adblock_blocked_count = 7;
                tab.can_go_back = true;
                tab.loading = false;
                refresh_tab_model(&tab_model, &tabs);
                apply_active_tab_to_ui(&ui, &tabs, active_id, None);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let tabs_state = Rc::clone(&tabs_state);
        let tab_model = Rc::clone(&tab_model);
        ui.on_reload(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let active_id = ui.get_active_tab_id();
            let mut tabs = tabs_state.borrow_mut();
            if let Some(tab) = tabs.iter_mut().find(|t| t.id == active_id) {
                tab.loading = true;
                refresh_tab_model(&tab_model, &tabs);
                apply_active_tab_to_ui(&ui, &tabs, active_id, None);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let tabs_state = Rc::clone(&tabs_state);
        let tab_model = Rc::clone(&tab_model);
        ui.on_stop_loading(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let active_id = ui.get_active_tab_id();
            let mut tabs = tabs_state.borrow_mut();
            if let Some(tab) = tabs.iter_mut().find(|t| t.id == active_id) {
                tab.loading = false;
                refresh_tab_model(&tab_model, &tabs);
                apply_active_tab_to_ui(&ui, &tabs, active_id, None);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let tabs_state = Rc::clone(&tabs_state);
        ui.on_toggle_adblock_site(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let active_id = ui.get_active_tab_id();
            let mut tabs = tabs_state.borrow_mut();
            if let Some(tab) = tabs.iter_mut().find(|t| t.id == active_id) {
                tab.adblock_active = !tab.adblock_active;
                if tab.adblock_active && tab.adblock_blocked_count == 0 {
                    tab.adblock_blocked_count = 12;
                }
            }
            apply_active_tab_to_ui(&ui, &tabs, active_id, None);
        });
    }

    {
        let hwnd_cell = Rc::clone(&hwnd_cell);
        ui.on_window_minimize(move || {
            if let Some(hwnd) = hwnd_cell.get() {
                chrome::minimize(hwnd);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let hwnd_cell = Rc::clone(&hwnd_cell);
        ui.on_window_toggle_maximize(move || {
            if let Some(hwnd) = hwnd_cell.get() {
                chrome::toggle_maximize(hwnd);
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_window_maximized(chrome::is_maximized(hwnd));
                }
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        ui.on_window_close(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let _ = ui.hide();
            }
        });
    }

    // Continuous programmatic resize benchmark timer (no global input, stays on secondary monitor).
    let resize_timer = Timer::default();
    if cfg.resize_bench {
        let ui_weak = ui.as_weak();
        let step = Cell::new(0u32);
        let base_h = cfg.window_size.1.max(500);
        resize_timer.start(TimerMode::Repeated, Duration::from_millis(16), move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let t = step.get();
            step.set(t.wrapping_add(1));
            // Smoothly oscillate width between 520 px and 1120 px (fits comfortably on secondary monitor).
            let phase = (f64::from(t) * 0.08).sin();
            let w = (820.0 + phase * 300.0).round() as u32;
            let h = (f64::from(base_h) + (f64::from(t) * 0.05).cos() * 60.0).round() as u32;
            ui.window().set_size(slint::PhysicalSize::new(w, h.max(460)));
        });
    }

    // Optional clean self-exit timer for automated screenshot & benchmark runs.
    let exit_timer = Timer::default();
    if let Some(secs) = cfg.exit_after_secs {
        let ui_weak = ui.as_weak();
        exit_timer.start(
            TimerMode::SingleShot,
            Duration::from_secs_f64(secs),
            move || {
                if let Some(ui) = ui_weak.upgrade() {
                    let _ = ui.hide();
                }
                let _ = slint::quit_event_loop();
            },
        );
    }

    let _ = ui.run();
    resize_timer.stop();
    exit_timer.stop();
}
