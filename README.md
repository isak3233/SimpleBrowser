# SimpleBrowser

Lightweight hybrid web browser written in Rust for Windows 11, built with Slint 1.19, wry/WebView2, and embedded libmpv. The browser UI is currently in Swedish.

- Dark interface with custom Win32 tab strip (drag, Snap Layouts, window buttons)
- Tab engine with lazy WebView2 startup (0 WebView2 processes until a web tab is opened)
- Built-in ad blocking (Brave `adblock` in Rust) with per-site shield toggle, isolated cosmetic filtering, and clean-room MIT scriptlets
- Built-in Twitch client (see below): `twitch.tv` opens in a native Rust view with login, chat, sidebar, and custom player controls
- History, address-bar suggestions, bookmarks with a bookmark bar, downloads (`simple://nedladdningar`), settings (`simple://installningar`), and tab session restore
- Single instance per data directory: launching it again opens the link in the existing window
- Embedded libmpv video player (`simple://video`) and live RAM meter
- Per-user installer (`SimpleBrowser-Setup.exe`) requiring no administrator privileges

## Download

Download [SimpleBrowser-Setup.exe](https://github.com/isak3233/SimpleBrowser/releases/latest/download/SimpleBrowser-Setup.exe) and run it. After installation, the browser updates itself automatically.

## Prerequisites & libmpv

- Windows 11 (WebView2 Runtime is included)
- Rust stable (MSVC) and Visual Studio 2022 Build Tools

Download `libmpv-2.dll` into `third_party/mpv/` (copied next to the `.exe` automatically at build time):

```powershell
.\scripts\fetch-mpv.ps1
```

## Build and Run

Build via `scripts\build.cmd` (initializes the VS 2022 Build Tools environment):

```powershell
scripts\build.cmd build --release
scripts\build.cmd test --release
scripts\build.cmd clippy --release --all-targets -- -D warnings
```

Start the browser:

```powershell
.\target\release\simplebrowser.exe
```

## Installer (`SimpleBrowser-Setup.exe`)

Build a standalone installer (with compressed `simplebrowser.exe` and `libmpv-2.dll` packed inside):

```powershell
scripts\build-setup.cmd
```

The file is created at `target\release\SimpleBrowser-Setup.exe`. It installs for the current user in `%LOCALAPPDATA%\Programs\SimpleBrowser` without administrator privileges, creates a Start Menu shortcut (plus an optional Desktop shortcut), adds an entry under **Installed apps**, and registers SimpleBrowser as an available browser in Windows. SimpleBrowser does not change your default browser automatically — use the **Standardwebbläsare** button after installation or Windows Settings.

> **Windows SmartScreen:** The program is not code-signed with a certificate. Windows SmartScreen may therefore show a warning the first time you run `SimpleBrowser-Setup.exe` or `simplebrowser.exe`. Choose **More info → Run anyway** if you built or trust the file.

### Flags and Exit Codes

| Flag | Function |
|---|---|
| `/S` | Silent run without a window |
| `/uninstall` | Uninstall an existing installation |
| `/D=<dir>` | Custom installation folder (full path) |
| `/noregister` | Skip shortcuts and registry entries (e.g. for testing) |
| `/deletedata` | Also delete user data (only together with `/uninstall /S`) |
| `/update` | Silently update an existing installation: waits up to 60 s for the browser to close. Requires `/D=<dir>` |
| `/relaunch` | Restart the browser with the same tabs once `/update` finishes (even if the update fails) |

Exit codes: `0` OK, `1` error, `2` invalid arguments, `3` SimpleBrowser is running, `4` invalid directory, `5` damaged/missing payload, `6` cancelled by user, `7` another installation is already running.

## Updates

The installed browser checks [GitHub Releases](https://github.com/isak3233/SimpleBrowser/releases) for a newer version shortly after startup and then every six hours. A newer version is downloaded in the background, verified against the release SHA-256 checksum, and installed when you close the browser — or immediately via **Starta om och uppdatera** in the menu. Automatic checks can be turned off under **Inställningar → Uppdateringar**; the **Sök efter uppdateringar** button still works. Builds run from `target` and copies without the installer do not self-update.

All that is sent to GitHub is a plain HTTPS request for the latest release and, if newer, the download of the installer file. No cookies, accounts, IDs, or information about your computer or version are sent. The app only identifies itself as `SimpleBrowser`, and as with any web traffic GitHub sees your IP address.

To publish a new release: bump `version` in `Cargo.toml`, commit and push, then run `scripts\release.ps1` (builds and prints what would be done) and `scripts\release.ps1 -Publish -NotesFile <file>`.

## Twitch

`twitch.tv`, Following, Browse, categories, search, and `twitch.tv/<channel>` are rendered by a native module (`crates/twitch`): video in libmpv with custom player controls overlaid on top of the video (including theater mode and fullscreen), login via Twitch's standard sign-in page, and chat over IRC/Helix with Twitch, 7TV, and BTTV emotes. Clips, past broadcasts (VODs), account settings, etc. open as regular web pages, and the "Öppna som webbsida" button switches a channel to Chromium.

Same channel at 720p60 with chat: approx. 106 MB (private working set) vs. approx. 780–790 MB as a web page in the same browser.

Limitations: Twitch's own embedded stream ads may play. Stream playback relies on Twitch's unofficial web API, which can change without notice.

When playing logged out, the player sends a device ID to Twitch that is shared across the installation and only rotated when you clear cookies.

Twitch and the Twitch logo are trademarks of Twitch Interactive, Inc.; SimpleBrowser is not affiliated with or endorsed by Twitch.

### Logged-In Playback, Channel Points, and Following

After clicking "Logga in" (or "Koppla uppspelning" in Settings), the web session from `twitch.tv` is also used. In that mode:

- **Playback** runs as your account. Whatever Twitch allows (e.g. subscriptions, Turbo, and qualities above 1080p) is decided by Twitch; ads are not bypassed.
- **Follow/Following** on the channel page updates directly. Ctrl-, middle-, and right-click still open the web page.
- **Channel points** appear next to the chat status. Bonuses are claimed automatically (can be disabled in Settings; a "Hämta bonus" button is then shown).
- **Watch time** is reported once per minute played, only for streams actually playing in a tab here, and for at most two channels at a time. Paused and ended streams do not count; audio may be muted.

Risks to be aware of:

- All of this is unofficial. Twitch can change or stop it at any time, and use outside the official website is at your own risk for your account.
- The web session token grants full access to your account. It is stored solely encrypted with Windows DPAPI, sent only to Twitch, and forgotten on logout.
- Following or claiming a bonus requires an integrity token generated by `twitch.tv` scripts. When needed, the app loads a hidden, muted page from your web profile for up to 30 seconds, temporarily using roughly 400 MB of working memory. If it fails, no new automatic attempt is made for 15 minutes.

## Keyboard Shortcuts

| Shortcut | Action |
|---|---|
| `Ctrl+T` | New tab (focuses the address bar) |
| `Ctrl+W` | Close active tab (opens a new tab if it was the last one) |
| `Ctrl+Shift+T` | Reopen last closed tab |
| `Ctrl+Tab` / `Ctrl+Shift+Tab` | Next / previous tab |
| `Ctrl+1`–`Ctrl+8` / `Ctrl+9` | Jump to tab 1–8 / last tab |
| `Ctrl+L` / `F6` / `Alt+D` | Focus and select the address bar |
| `Esc` | Restore the current URL and leave the address bar |
| `F5` / `Ctrl+R` | Reload tab |
| `Ctrl+M` | Mute / unmute tab (or click the speaker icon in the tab) |
| `Ctrl`+click / middle-click / right-click on a link | Open in a new background tab (also on SimpleBrowser's native pages) |
| `Alt+Left` / `Alt+Right` | Back / forward |
| `F11` | Toggle fullscreen |
| `Ctrl+D` | Add / remove bookmark |
| `Ctrl+H` | History |
| `Ctrl+J` | Downloads |
| `Ctrl+,` | Settings |
| `Ctrl+Shift+O` | Bookmarks |
| `Ctrl+Shift+B` | Show / hide the bookmark bar |

## Environment Variables

| Variable | Description |
|---|---|
| `SIMPLEBROWSER_RENDERER` | Slint renderer: `software` (default) or `skia` |
| `SIMPLEBROWSER_WINDOW_POS` | Initial window position in physical px, e.g. `2560,139` |
| `SIMPLEBROWSER_WINDOW_SIZE` | Initial window size in physical px, e.g. `950,1000` |
| `SIMPLEBROWSER_MUTE` | `1` mutes audio in both WebView2 and libmpv |
| `SIMPLEBROWSER_NO_ACTIVATE` | `1` prevents the window from taking focus on startup/control |
| `SIMPLEBROWSER_ADBLOCK` | `off` disables built-in ad blocking (enabled by default) |
| `SIMPLEBROWSER_ADBLOCK_LIST_BASE_URL` | Test override for the filter list download base URL (HTTPS only) |
| `SIMPLEBROWSER_DATA_DIR` | Custom data directory for the WebView2 profile, filter lists, and logs |
| `SIMPLEBROWSER_SUSPEND_SECS` | Seconds before hidden muted web tabs are suspended (default `300`) |
| `SIMPLEBROWSER_RAM_LOG` | `1` writes RAM measurements every second to `ram.log` |
| `SIMPLEBROWSER_MPV_OPTS` | Extra libmpv options (`key=value;...`) |
| `SIMPLEBROWSER_SCRIPT` | Semicolon-separated test script (`open`, `newtab`, `navigate`, `activate`, `close`, `fullscreen`, `wait`, `dump`, `quit`, etc.) |
| `SIMPLEBROWSER_SCRIPT_LOG` | File for JSON output from `dump` in test scripts |

## Ad Blocking

SimpleBrowser includes built-in ad and tracker blocking (enabled by default; can be disabled with `SIMPLEBROWSER_ADBLOCK=off`) powered by the Rust crate [`adblock`](https://github.com/brave/adblock-rust) (MPL-2.0):

- **How it works:** Filter lists are fetched automatically over HTTPS (WinHTTP with certificate validation, 20 MB cap, and ETag/If-Modified-Since) on a background thread on first launch and refreshed according to each list's `Expires` header (at least daily, checked at startup and every 12 hours). Lists are compiled off the UI thread into a version-keyed cache (`<data_dir>/adblock/engine.cache`). The engine is only loaded while at least one web tab is open (~4 ms) and is released completely when the last web tab closes.
- **Network & cosmetics:** Blocks network requests (including iframes/workers via WebView2 source kinds, `$popup` rules, and built-in empty `$redirect` placeholders) with CORS-safe responses. Cosmetic element hiding (site-specific + generic class/id hiding) runs in an isolated CDP world (`sb_cosmetic_world`) without exposing any host objects or IPC functions to the page.
- **Scriptlets (`##+js(...)`):** Clean-room MIT-licensed scriptlets (`set-constant`, `json-prune`, `json-prune-fetch-response`, `json-prune-xhr-response`, `nano-setTimeout-booster`, `no-setTimeout-if`, `abort-on-property-read`, `abort-current-script`, and permission-gated `trusted-*` scriptlets for the uBlock Origin lists and SimpleBrowser's own list) are injected into the page's main world before page scripts via `AddScriptToExecuteOnDocumentCreated`, only on sites with matching rules, and respecting per-site pause.
- **Per-site toggle:** The shield button in the toolbar shows the blocked request count (up to `99+`) and pauses/resumes blocking for the current registrable domain (`<data_dir>/adblock/disabled-sites.txt`).
- **Limitations:** WebView2 does not always pass WebSocket upgrades through `WebResourceRequested`, so `$websocket` rules have limited coverage. YouTube rules that depend on advanced scriptlets not yet implemented may still vary over time.

### Filter Lists and Licenses

Lists are downloaded directly from their official sources at runtime (no third-party filter lists are checked into the repository):

| List | Source | License |
|---|---|---|
| EasyList | `https://easylist.to/easylist/easylist.txt` | GPLv3 / CC BY-SA 3.0 |
| EasyPrivacy | `https://easylist.to/easylist/easyprivacy.txt` | GPLv3 / CC BY-SA 3.0 |
| Frellwit's Swedish Filter | `https://raw.githubusercontent.com/lassekongo83/Frellwits-filter-lists/master/Frellwits-Swedish-Filter.txt` | GPLv3 |
| uBlock filters | `https://raw.githubusercontent.com/uBlockOrigin/uAssets/master/filters/filters.txt` | GPLv3 |
| uBlock filters – Unbreak | `https://raw.githubusercontent.com/uBlockOrigin/uAssets/master/filters/unbreak.txt` | GPLv3 |
| uBlock filters – Quick fixes | `https://raw.githubusercontent.com/uBlockOrigin/uAssets/master/filters/quick-fixes.txt` | GPLv3 |
| SimpleBrowser polish rules | `crates/app/assets/simplebrowser-filters.txt` | Same as SimpleBrowser |

## Renderer Selection

SimpleBrowser uses Slint's **`software`** renderer by default for the UI shell (web pages and video are still GPU-accelerated in WebView2 and libmpv respectively). In measurements during development, this saved ~50 MB PWS, ~218 MB Commit, and ~120–142 MB VRAM while reducing CPU usage compared to Skia.

If needed, Skia can be enabled via an environment variable:

```powershell
$env:SIMPLEBROWSER_RENDERER = "skia"
.\target\release\simplebrowser.exe
```

## License

SimpleBrowser's own source code is [MIT-licensed](LICENSE). Slint, libmpv, and other components carry their own licenses, so the compiled binaries are distributed as a whole under GPL-3.0. See [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).

[![Made with Slint](https://raw.githubusercontent.com/slint-ui/slint/master/logo/MadeWithSlint-logo-whitebg.png)](https://slint.dev)
