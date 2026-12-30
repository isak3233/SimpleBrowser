//! Updates an installed copy from the public GitHub releases: looks, downloads, verifies and,
//! when the browser closes, hands the file to its own `/update` switch.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use sb_setup::manifest::Manifest;
use sb_setup::process::running_from;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use url::Url;

const REPO: &str = "https://github.com/isak3233/SimpleBrowser";
const LATEST: &str = "https://api.github.com/repos/isak3233/SimpleBrowser/releases/latest";
const RELEASES: &str =
    "https://api.github.com/repos/isak3233/SimpleBrowser/releases?per_page=30";
const TAGGED: &str = "https://api.github.com/repos/isak3233/SimpleBrowser/releases/tags/v";
const ASSET: &str = "SimpleBrowser-Setup.exe";
const LIMIT: u64 = 200 * 1024 * 1024;
const VERSION: &str = env!("CARGO_PKG_VERSION");
const FIRST_CHECK: Duration = Duration::from_secs(30);
const INTERVAL: Duration = Duration::from_secs(6 * 3600);
/// Look again soon while a setup program from an earlier run is still at work.
const PENDING_RETRY: Duration = Duration::from_secs(90);

fn failure(message: impl Into<String>) -> io::Error {
    io::Error::other(message.into())
}

/// Offline and rate limits: not worth mentioning unless the user asked.
fn offline(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::NotConnected, message)
}

fn quiet(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::NotConnected
}

fn version(text: &str) -> Option<[u64; 3]> {
    let mut parts = text.split('.');
    let mut result = [0; 3];
    for number in &mut result {
        let p = parts.next()?;
        if !p.bytes().all(|b| b.is_ascii_digit()) || p.len() > 1 && p.starts_with('0') {
            return None;
        }
        *number = p.parse().ok()?;
    }
    parts.next().is_none().then_some(result)
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<Asset>,
    #[serde(default)]
    published_at: Option<String>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    size: u64,
    digest: Option<String>,
}

#[derive(Clone, Debug)]
struct Download {
    version: String,
    size: u64,
    hash: [u8; 32],
}

/// The version of a published, stable release.
fn finished(release: &Release) -> Option<String> {
    let tag = release.tag_name.strip_prefix('v')?;
    (!release.draft && !release.prerelease && version(tag).is_some()).then(|| tag.to_owned())
}

/// The release to move to, or `None` if it is not a newer, finished one.
fn metadata(body: &[u8]) -> io::Result<Option<Download>> {
    let release: Release = serde_json::from_slice(body)
        .map_err(|_| failure("GitHub lämnade ett svar som inte går att läsa."))?;
    match finished(&release) {
        Some(tag) if version(&tag) > version(VERSION) => verified(tag, release.assets).map(Some),
        _ => Ok(None),
    }
}

/// What every download needs: the setup file, a sane size and a SHA-256 digest.
fn verified(tag: String, assets: Vec<Asset>) -> io::Result<Download> {
    let asset = assets
        .into_iter()
        .find(|a| a.name == ASSET)
        .ok_or_else(|| failure("Installationsfilen saknas i utgåvan."))?;
    if !(1..=LIMIT).contains(&asset.size) {
        return Err(failure("Installationsfilen har ogiltig storlek."));
    }
    let digest = asset
        .digest
        .as_deref()
        .and_then(|d| d.strip_prefix("sha256:"))
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| failure("Utgåvan saknar en giltig SHA-256-kontrollsumma."))?;
    let mut hash = [0; 32];
    for (i, b) in hash.iter_mut().enumerate() {
        *b = u8::from_str_radix(&digest[i * 2..i * 2 + 2], 16).map_err(io::Error::other)?;
    }
    Ok(Download {
        version: tag,
        size: asset.size,
        hash,
    })
}

/// A release the user can choose on the settings page.
#[derive(Debug, PartialEq)]
pub struct Listed {
    pub version: String,
    /// `YYYY-MM-DD`, empty if GitHub gave none.
    pub date: String,
}

/// The releases that pass the same checks as an update, newest version first.
fn listing(body: &[u8]) -> io::Result<Vec<Listed>> {
    let releases: Vec<serde_json::Value> = serde_json::from_slice(body)
        .map_err(|_| failure("GitHub lämnade ett svar som inte går att läsa."))?;
    let mut listed: Vec<Listed> = releases
        .into_iter()
        .filter_map(|value| {
            let release: Release = serde_json::from_value(value).ok()?;
            let tag = finished(&release)?;
            let date = release
                .published_at
                .as_deref()
                .and_then(|d| d.get(..10))
                .unwrap_or_default()
                .to_owned();
            let download = verified(tag, release.assets).ok()?;
            Some(Listed {
                version: download.version,
                date,
            })
        })
        .collect();
    listed.sort_by_key(|l| std::cmp::Reverse(version(&l.version)));
    Ok(listed)
}

fn read_body(response: Response, limit: u64) -> io::Result<Vec<u8>> {
    let mut body = Vec::new();
    response.body.take(limit + 1).read_to_end(&mut body)?;
    if body.len() as u64 > limit {
        return Err(failure("Utgåvans information är för stor."));
    }
    Ok(body)
}

struct Response {
    status: u16,
    location: Option<String>,
    body: Box<dyn Read>,
}

trait Http {
    fn get(&self, url: &Url) -> io::Result<Response>;
}

/// A lost connection while reading is being offline, not a broken disk.
struct Body<R>(R);

impl<R: Read> Read for Body<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf).map_err(|e| match e.kind() {
            io::ErrorKind::Interrupted => e,
            _ => offline("Anslutningen till GitHub bröts."),
        })
    }
}

impl Http for ureq::Agent {
    fn get(&self, url: &Url) -> io::Result<Response> {
        let response = self
            .get(url.as_str())
            .call()
            .map_err(|_| offline("Kunde inte nå GitHub."))?;
        Ok(Response {
            status: response.status().as_u16(),
            location: response
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned),
            body: Box::new(Body(response.into_body().into_reader())),
        })
    }
}

fn agent() -> ureq::Agent {
    use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
    ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .tls_config(
                TlsConfig::builder()
                    .provider(TlsProvider::NativeTls)
                    .root_certs(RootCerts::PlatformVerifier)
                    .build(),
            )
            // Followed by `fetch`, which checks every address first.
            .max_redirects(0)
            .https_only(true)
            .http_status_as_error(false)
            .timeout_connect(Some(Duration::from_secs(10)))
            .timeout_recv_response(Some(Duration::from_secs(30)))
            .timeout_recv_body(Some(Duration::from_secs(30 * 60)))
            .user_agent("SimpleBrowser")
            .build(),
    )
}

fn allowed(url: &Url) -> bool {
    url.scheme() == "https"
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url.host_str().is_some_and(|h| {
            matches!(h, "github.com" | "api.github.com") || h.ends_with(".githubusercontent.com")
        })
}

/// GET that only ever talks HTTPS with GitHub, also after redirects.
fn fetch(http: &impl Http, address: &str) -> io::Result<Response> {
    let mut url = Url::parse(address).map_err(io::Error::other)?;
    for _ in 0..=5 {
        if !allowed(&url) {
            return Err(failure("GitHub hänvisade till en otillåten adress."));
        }
        let response = http.get(&url)?;
        if matches!(response.status, 403 | 429) {
            return Err(offline(
                "GitHub tar inte emot fler förfrågningar just nu. Försök igen senare.",
            ));
        }
        if !matches!(response.status, 301 | 302 | 303 | 307 | 308) {
            return Ok(response);
        }
        url = response
            .location
            .as_deref()
            .and_then(|to| url.join(to).ok())
            .ok_or_else(|| failure("GitHub lämnade en ogiltig omdirigering."))?;
    }
    Err(failure("För många omdirigeringar från GitHub."))
}

impl Download {
    fn path(&self, dir: &Path) -> PathBuf {
        dir.join(format!("v{}-setup.exe", self.version))
    }

    /// Downloads from the fixed address; the file appears only if size and hash are right.
    fn fetch_into(&self, http: &impl Http, dir: &Path) -> io::Result<()> {
        let response = fetch(
            http,
            &format!("{REPO}/releases/download/v{}/{ASSET}", self.version),
        )?;
        if response.status != 200 {
            return Err(failure("Kunde inte hämta installationsfilen."));
        }
        self.save(dir, response.body)
    }

    /// Checks the file and returns it open, so that nobody can change or replace it meanwhile.
    fn verify(&self, path: &Path) -> io::Result<File> {
        // FILE_SHARE_READ only: no writing, renaming or deleting while the handle lives.
        let mut file = OpenOptions::new().read(true).share_mode(1).open(path)?;
        if file.metadata()?.len() != self.size {
            return Err(failure("Installationsfilens storlek stämmer inte."));
        }
        let mut hash = Sha256::new();
        let mut chunk = vec![0; 64 * 1024];
        loop {
            let count = file.read(&mut chunk)?;
            if count == 0 {
                break;
            }
            hash.update(&chunk[..count]);
        }
        if hash.finalize().as_slice() != self.hash {
            return Err(failure("Installationsfilens kontrollsumma stämmer inte."));
        }
        Ok(file)
    }

    /// Streams to a partial file that gets the real name only when size and hash are right.
    fn save(&self, dir: &Path, body: impl Read) -> io::Result<()> {
        let partial = dir.join("setup.partial");
        let _ = fs::remove_file(&partial);
        let result = (|| {
            let mut file = OpenOptions::new()
                .create_new(true)
                .write(true)
                .share_mode(0)
                .open(&partial)?;
            if io::copy(&mut body.take(self.size + 1), &mut file)? != self.size {
                return Err(failure("Installationsfilens storlek stämmer inte."));
            }
            file.sync_all()?;
            drop(file);
            self.verify(&partial)?;
            fs::rename(&partial, self.path(dir))
        })();
        if result.is_err() {
            let _ = fs::remove_file(partial);
        }
        result
    }
}

/// Only a copy that the setup program installed, and that is not running a test.
fn eligible(exe: &Path, disabled: bool) -> bool {
    !disabled
        && exe
            .file_name()
            .is_some_and(|n| n.eq_ignore_ascii_case(sb_setup::APP_EXE))
        && !exe
            .components()
            .any(|c| c.as_os_str().eq_ignore_ascii_case("target"))
        && exe.parent().and_then(Manifest::read).is_some_and(|m| {
            m.version == VERSION
                && m.files
                    .iter()
                    .any(|f| f.eq_ignore_ascii_case(sb_setup::APP_EXE))
        })
}

/// Removes downloads, except `keep` and those for which `unwanted` says no.
fn clean(dir: &Path, keep: Option<&Path>, unwanted: impl Fn([u64; 3]) -> bool) {
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let download = name
            .strip_prefix('v')
            .and_then(|s| s.strip_suffix("-setup.exe"))
            .and_then(version);
        if (name == "setup.partial" || download.is_some_and(&unwanted))
            && Some(entry.path().as_path()) != keep
        {
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn read_version(path: &Path) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .filter(|v| version(v).is_some())
}

#[derive(Debug, PartialEq)]
enum Outcome {
    /// No install is waiting for an answer.
    Settled,
    /// The setup program is still at work.
    Pending,
    Failed(String),
    /// A chosen older version did not get installed.
    DowngradeFailed { version: String, restore_auto: bool },
}

/// Written beside `attempt` for a deliberate downgrade: the version that was left and whether
/// automatic updates were on. Older versions ignore it.
const DOWNGRADE: &str = "downgrade";

fn read_downgrade(dir: &Path) -> Option<(String, bool)> {
    let text = fs::read_to_string(dir.join(DOWNGRADE)).ok()?;
    let (from, auto) = text.split_once('\n')?;
    version(from)?;
    Some((from.into(), auto == "1"))
}

/// What became of the last install started from here. A failure is returned once and the
/// version is remembered in `failed`, so that it is not tried again by itself.
fn settle(dir: &Path) -> Outcome {
    let failed = dir.join("failed");
    if read_version(&failed).is_some_and(|v| version(&v) <= version(VERSION)) {
        let _ = fs::remove_file(&failed);
    }
    let attempt = dir.join("attempt");
    let Some(tried) = read_version(&attempt) else {
        // An older version has settled the attempt that this belonged to.
        let _ = fs::remove_file(dir.join(DOWNGRADE));
        return Outcome::Settled;
    };
    let downgrade = read_downgrade(dir).filter(|(from, _)| version(from) > version(&tried));
    // Written by the setup program when it is done (see crates/setup/src/main.rs).
    let result = dir.join(format!("v{tried}-setup.result"));
    let code = fs::read_to_string(&result)
        .ok()
        .and_then(|s| s.trim().parse::<i32>().ok());
    // Going down, "not newer than this one" says nothing: we must no longer be the one we left.
    let installed = match &downgrade {
        Some((from, _)) => from != VERSION,
        None => version(&tried) <= version(VERSION),
    };
    // The browser was opened again before the setup was done: try again at the next close.
    let postponed = matches!(
        code,
        Some(sb_setup::exit::APP_RUNNING | sb_setup::exit::SETUP_RUNNING)
    );
    if !installed && !postponed {
        if code.is_none() && !running_from(dir).is_empty() {
            return Outcome::Pending;
        }
        if downgrade.is_none() {
            let _ = fs::write(&failed, &tried);
        }
    }
    let _ = fs::remove_file(attempt);
    let _ = fs::remove_file(result);
    let _ = fs::remove_file(dir.join(DOWNGRADE));
    if let Some((_, restore_auto)) = downgrade
        && !installed
    {
        // Also when postponed: a chosen version is not tried again by itself.
        Outcome::DowngradeFailed {
            version: tried,
            restore_auto,
        }
    } else if installed || postponed {
        Outcome::Settled
    } else {
        Outcome::Failed(tried)
    }
}

/// Starts the verified download as the setup program.
fn launch(dir: &Path, install: &Path, asset: &Download, relaunch: bool) -> io::Result<()> {
    let path = asset.path(dir);
    // Written first: whatever goes wrong from here on is reported at the next start.
    fs::write(dir.join("attempt"), &asset.version)?;
    fs::write(path.with_extension("result"), "")?;
    let _verified = asset.verify(&path).inspect_err(|_| {
        let _ = fs::remove_file(&path);
    })?;
    let mut setup = Command::new(&path);
    setup
        .arg("/update")
        .arg(format!("/D={}", install.display()))
        .current_dir(dir)
        // CREATE_NO_WINDOW
        .creation_flags(0x0800_0000);
    if relaunch {
        setup.arg("/relaunch");
    }
    setup.spawn()?;
    Ok(())
}

/// What concerns the version list, apart from the state of the normal update.
pub enum VersionEvent {
    List(Vec<Listed>),
    Busy(String),
    Failed(String),
    /// The chosen version is verified: restart to install it.
    Ready,
    /// A downgrade failed: turn automatic updates on again.
    RestoreAuto,
}

#[derive(Clone)]
pub enum Status {
    /// Not an installed copy.
    Unavailable(String),
    Idle(String),
    Available(String),
    Busy(String),
    Ready(String),
    /// Also shown once below the toolbar.
    InstallFailed(String),
}

impl Status {
    pub fn message(&self) -> &str {
        match self {
            Self::Unavailable(s)
            | Self::Idle(s)
            | Self::Available(s)
            | Self::Busy(s)
            | Self::Ready(s)
            | Self::InstallFailed(s) => s,
        }
    }
}

/// Puts the status on the settings page. Returns a text that should also be shown as a notice.
pub fn show_status(ui: &crate::MainWindow, status: &Status) -> Option<String> {
    use slint::ComponentHandle;
    let view = ui.global::<crate::UpdateView>();
    view.set_installed(!matches!(status, Status::Unavailable(_)));
    view.set_busy(matches!(status, Status::Busy(_)));
    view.set_ready(matches!(status, Status::Ready(_)));
    view.set_available(matches!(status, Status::Available(_)));
    view.set_status(status.message().into());
    match status {
        Status::InstallFailed(message) => Some(message.clone()),
        _ => None,
    }
}

/// Puts the fetched versions in an open list.
pub fn show_versions(view: &crate::UpdateView, list: &[Listed]) {
    let rows: Vec<crate::VersionRow> = list
        .iter()
        .map(|l| crate::VersionRow {
            version: l.version.as_str().into(),
            date: l.date.as_str().into(),
            installed: l.version == VERSION,
            older: version(&l.version) < version(VERSION),
        })
        .collect();
    view.set_versions_message(if rows.is_empty() {
        "Det finns inga versioner att välja mellan.".into()
    } else {
        Default::default()
    });
    view.set_versions(slint::ModelRc::new(slint::VecModel::from(rows)));
    view.set_versions_busy(false);
}

/// Closes the list and frees it.
pub fn close_versions(view: &crate::UpdateView) {
    view.set_versions_open(false);
    view.set_versions_busy(false);
    view.set_versions_message(Default::default());
    view.set_versions(Default::default());
}

enum Action {
    Check,
    Download,
    Auto(bool),
    List,
    Switch(String),
}

#[derive(Clone)]
struct Ready {
    asset: Download,
    /// The user pressed "Ladda ner": install at close also without automatic updates.
    requested: bool,
}

pub struct Updater {
    actions: mpsc::Sender<Action>,
    pub events: mpsc::Receiver<Status>,
    pub versions: mpsc::Receiver<VersionEvent>,
    ready: Arc<Mutex<Option<Ready>>>,
    /// The version chosen by the user, to be installed by the next restart.
    switch: Arc<Mutex<Option<Download>>>,
    dir: PathBuf,
    install: PathBuf,
}

impl Updater {
    pub fn new(data: &Path, disabled: bool, auto: bool) -> Self {
        let (actions, inbox) = mpsc::channel();
        let (events, receiver) = mpsc::channel();
        let (version_events, versions) = mpsc::channel();
        let exe = std::env::current_exe().unwrap_or_default();
        let updater = Self {
            actions,
            events: receiver,
            versions,
            ready: Default::default(),
            switch: Default::default(),
            dir: data.join("updates"),
            install: exe.parent().unwrap_or(Path::new("")).into(),
        };
        let disabled =
            disabled || cfg!(test) || std::env::var_os("SIMPLEBROWSER_DATA_DIR").is_some();
        if !eligible(&exe, disabled) {
            let _ = events.send(Status::Unavailable(
                "Uppdateringar fungerar bara i den installerade versionen.".into(),
            ));
            return updater;
        }
        let mut worker = Worker::new(updater.dir.clone(), updater.ready.clone(), events, auto);
        worker.switch = updater.switch.clone();
        worker.versions = version_events;
        std::thread::spawn(move || worker.run(&agent(), &inbox));
        updater
    }

    pub fn auto(&self, on: bool) {
        let _ = self.actions.send(Action::Auto(on));
    }

    pub fn check(&self) {
        let _ = self.actions.send(Action::Check);
    }

    pub fn download(&self) {
        let _ = self.actions.send(Action::Download);
    }

    /// Fetches the releases that can be chosen.
    pub fn list_versions(&self) {
        let _ = self.actions.send(Action::List);
    }

    /// Downloads and verifies a chosen release; `VersionEvent::Ready` follows.
    pub fn switch_to(&self, version: &str) {
        let _ = self.actions.send(Action::Switch(version.into()));
    }

    /// The restart that would have installed the chosen version is off.
    pub fn cancel_switch(&self) {
        *self.switch.lock().unwrap() = None;
    }

    /// Why nothing can be installed right now.
    pub fn blocker(&self) -> Option<&'static str> {
        (!running_from(&self.install).is_empty()).then_some(
            "Stäng de andra SimpleBrowser-fönstren först, så kan uppdateringen installeras.",
        )
    }

    /// Call when everything else is closed and saved, right before the process ends.
    /// `set_auto` saves the automatic update setting at once.
    pub fn install(
        &self,
        relaunch: bool,
        auto: bool,
        set_auto: impl Fn(bool) -> io::Result<()>,
    ) -> io::Result<()> {
        // Held while starting, so that the worker does not judge an attempt half made.
        let ready = self.ready.lock().unwrap();
        // A chosen version is only installed by the restart it asked for.
        let chosen = self.switch.lock().unwrap().take().filter(|_| relaunch);
        let free = self.blocker().is_none() && running_from(&self.dir).is_empty();
        let result = match (chosen, ready.as_ref()) {
            (Some(asset), _) if free => self
                .launch_chosen(&asset, auto, set_auto)
                .map(|()| true),
            (None, Some(ready)) if (relaunch || auto || ready.requested) && free => {
                let _ = fs::remove_file(self.dir.join(DOWNGRADE));
                launch(&self.dir, &self.install, &ready.asset, relaunch).map(|()| true)
            }
            _ => Ok(false),
        };
        drop(ready);
        // "Starta om" must bring the browser back even if nothing could be installed.
        if relaunch && !matches!(result, Ok(true)) {
            Command::new(self.install.join(sb_setup::APP_EXE))
                .arg(sb_setup::RESTORE_ARG)
                .current_dir(&self.install)
                .spawn()?;
        }
        result.map(drop)
    }

    /// Going to an older version turns automatic updates off first, so that it stays.
    fn launch_chosen(
        &self,
        asset: &Download,
        auto: bool,
        set_auto: impl Fn(bool) -> io::Result<()>,
    ) -> io::Result<()> {
        let marker = self.dir.join(DOWNGRADE);
        let _ = fs::remove_file(&marker);
        if version(&asset.version) > version(VERSION) {
            return launch(&self.dir, &self.install, asset, true);
        }
        fs::write(&marker, format!("{VERSION}\n{}", u8::from(auto)))?;
        let off = if auto { set_auto(false) } else { Ok(()) };
        let result = off.and_then(|()| launch(&self.dir, &self.install, asset, true));
        if result.is_err() {
            // So that the next start says what happened.
            let _ = fs::write(self.dir.join("attempt"), &asset.version);
            if auto {
                let _ = set_auto(true);
            }
        }
        result
    }
}

struct Worker {
    dir: PathBuf,
    ready: Arc<Mutex<Option<Ready>>>,
    events: mpsc::Sender<Status>,
    auto: bool,
    offered: Option<Download>,
    /// Held so that only one running browser handles the folder.
    lock: Option<File>,
    pending: bool,
    switch: Arc<Mutex<Option<Download>>>,
    versions: mpsc::Sender<VersionEvent>,
}

impl Worker {
    fn new(
        dir: PathBuf,
        ready: Arc<Mutex<Option<Ready>>>,
        events: mpsc::Sender<Status>,
        auto: bool,
    ) -> Self {
        Self {
            dir,
            ready,
            events,
            auto,
            offered: None,
            lock: None,
            pending: false,
            switch: Default::default(),
            versions: mpsc::channel().0,
        }
    }

    fn run(mut self, http: &impl Http, inbox: &mpsc::Receiver<Action>) {
        self.send(Status::Idle("Ingen sökning gjord ännu.".into()));
        self.acquire();
        let mut next = Instant::now() + FIRST_CHECK;
        loop {
            let action = match inbox.recv_timeout(next.saturating_duration_since(Instant::now())) {
                Ok(action) => Some(action),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            };
            if action.is_none() {
                next = Instant::now() + INTERVAL;
            }
            self.handle(http, action);
            if self.pending {
                next = next.min(Instant::now() + PENDING_RETRY);
            }
        }
    }

    /// `None` is the timer.
    fn handle(&mut self, http: &impl Http, action: Option<Action>) {
        self.pending = false;
        match &action {
            Some(Action::List) => {
                let event = match self.fetch_list(http) {
                    Ok(list) => VersionEvent::List(list),
                    Err(e) => VersionEvent::Failed(format!("Kunde inte hämta versionerna. {e}")),
                };
                let _ = self.versions.send(event);
                return;
            }
            Some(Action::Switch(to)) => {
                let event = match self.prepare_switch(http, to) {
                    Ok(()) => VersionEvent::Ready,
                    Err(e) => VersionEvent::Failed(format!("Kunde inte byta version. {e}")),
                };
                let _ = self.versions.send(event);
                return;
            }
            _ => {}
        }
        if let Some(Action::Auto(on)) = action {
            self.auto = on;
            if !on {
                return;
            }
        }
        let manual = matches!(action, Some(Action::Check | Action::Download));
        if !self.acquire() {
            if manual {
                self.send(Status::Idle(
                    "En annan SimpleBrowser sköter uppdateringen just nu.".into(),
                ));
            }
            return;
        }
        let result = match action {
            Some(Action::Download) => self.download(http, true),
            Some(Action::Check) => self.check(http, true),
            _ if self.auto => self.check(http, false),
            _ => {
                // Also without automatic updates: an install may still be waiting for an answer.
                self.settle();
                self.sweep(None, |v| Some(v) <= version(VERSION));
                Ok(())
            }
        };
        if let Err(e) = result {
            self.report(&e, manual);
        }
    }

    fn fetch_list(&self, http: &impl Http) -> io::Result<Vec<Listed>> {
        let response = fetch(http, RELEASES)?;
        match response.status {
            200 => listing(&read_body(response, 4 * 1024 * 1024)?),
            404 => Ok(Vec::new()),
            status => Err(failure(format!("GitHub svarade med HTTP {status}."))),
        }
    }

    /// Looks the release up again, checks it like an update and fetches its setup file.
    fn prepare_switch(&mut self, http: &impl Http, to: &str) -> io::Result<()> {
        *self.switch.lock().unwrap() = None;
        if version(to).is_none() || to == VERSION {
            return Err(failure("Versionen går inte att välja."));
        }
        if !self.acquire() {
            return Err(failure(
                "En annan SimpleBrowser sköter uppdateringen just nu.",
            ));
        }
        if !self.settle() {
            return Err(failure("En uppdatering installeras."));
        }
        let _ = self
            .versions
            .send(VersionEvent::Busy(format!("Laddar ner version {to}…")));
        let response = fetch(http, &format!("{TAGGED}{to}"))?;
        let unavailable = || failure("Versionen finns inte längre.");
        match response.status {
            200 => {}
            404 => return Err(unavailable()),
            status => return Err(failure(format!("GitHub svarade med HTTP {status}."))),
        }
        let release: Release = serde_json::from_slice(&read_body(response, 1024 * 1024)?)
            .map_err(|_| failure("GitHub lämnade ett svar som inte går att läsa."))?;
        if finished(&release).as_deref() != Some(to) {
            return Err(unavailable());
        }
        let asset = verified(to.into(), release.assets)?;
        let path = asset.path(&self.dir);
        if asset.verify(&path).is_err() {
            if path.exists() {
                fs::remove_file(&path)?;
            }
            asset.fetch_into(http, &self.dir)?;
        }
        *self.switch.lock().unwrap() = Some(asset);
        Ok(())
    }

    /// `clean`, but never the version the user has just chosen.
    fn sweep(&self, keep: Option<&Path>, unwanted: impl Fn([u64; 3]) -> bool) {
        let chosen = self.switch.lock().unwrap();
        let chosen = chosen.as_ref().and_then(|a| version(&a.version));
        clean(&self.dir, keep, |v| Some(v) != chosen && unwanted(v));
    }

    fn acquire(&mut self) -> bool {
        if self.lock.is_some() {
            return true;
        }
        let lock = fs::create_dir_all(&self.dir).and_then(|()| {
            OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .share_mode(0)
                .open(self.dir.join("lock"))
        });
        self.lock = lock.ok();
        if self.lock.is_some() {
            clean(&self.dir, None, |v| Some(v) <= version(VERSION));
            self.settle();
        }
        self.lock.is_some()
    }

    fn send(&self, status: Status) {
        let _ = self.events.send(status);
    }

    /// False while a setup program is still at work.
    fn settle(&mut self) -> bool {
        let outcome = {
            let _not_while_launching = self.ready.lock().unwrap();
            settle(&self.dir)
        };
        match outcome {
            Outcome::Settled => true,
            Outcome::Pending => {
                self.pending = true;
                false
            }
            Outcome::Failed(v) => {
                self.send(Status::InstallFailed(format!(
                    "Version {v} kunde inte installeras. Den tidigare versionen används."
                )));
                true
            }
            Outcome::DowngradeFailed {
                version,
                restore_auto,
            } => {
                let mut message = format!(
                    "Version {version} kunde inte installeras. Den tidigare versionen används."
                );
                if restore_auto {
                    message.push_str(" Automatiska uppdateringar är på igen.");
                    let _ = self.versions.send(VersionEvent::RestoreAuto);
                }
                self.send(Status::InstallFailed(message));
                true
            }
        }
    }

    /// Errors stay on the settings page, and being offline is only said if the user asked.
    fn report(&self, e: &io::Error, manual: bool) {
        let ready = self.ready.lock().unwrap().clone();
        let text = (manual || !quiet(e)).then(|| format!("Uppdateringen misslyckades. {e}"));
        match (&ready, &self.offered) {
            (Some(ready), _) => self.send(Status::Ready(text.unwrap_or_else(|| {
                format!("Version {} är klar att installeras", ready.asset.version)
            }))),
            (None, Some(asset)) => {
                self.send(Status::Available(text.unwrap_or_else(|| {
                    format!("Version {} finns att ladda ner.", asset.version)
                })))
            }
            (None, None) => {
                if let Some(text) = text {
                    self.send(Status::Idle(text));
                }
            }
        }
    }

    fn check(&mut self, http: &impl Http, manual: bool) -> io::Result<()> {
        if !self.settle() {
            if manual {
                self.send(Status::Idle("En uppdatering installeras.".into()));
            }
            return Ok(());
        }
        if manual {
            self.send(Status::Busy("Söker efter uppdateringar…".into()));
        }
        let response = fetch(http, LATEST)?;
        let found = match response.status {
            // No release has been published yet.
            404 => None,
            200 => {
                metadata(&read_body(response, 1024 * 1024)?)?
            }
            status => return Err(failure(format!("GitHub svarade med HTTP {status}."))),
        };
        let Some(asset) = found else {
            self.discard();
            self.send(Status::Idle("Du har den senaste versionen".into()));
            return Ok(());
        };
        let failed = self.dir.join("failed");
        if read_version(&failed).as_deref() == Some(&asset.version) {
            // Asking again is a new try. By itself the same version is never retried.
            if !manual {
                self.discard();
                self.send(Status::Idle(format!(
                    "Installationen av version {} misslyckades tidigare.",
                    asset.version
                )));
                return Ok(());
            }
            let _ = fs::remove_file(failed);
        }
        self.offered = Some(asset.clone());
        if self.auto || asset.verify(&asset.path(&self.dir)).is_ok() {
            return self.download(http, false);
        }
        // Superseded.
        *self.ready.lock().unwrap() = None;
        self.sweep(None, |_| true);
        self.send(Status::Available(format!(
            "Version {} finns att ladda ner.",
            asset.version
        )));
        Ok(())
    }

    fn discard(&mut self) {
        self.offered = None;
        *self.ready.lock().unwrap() = None;
        self.sweep(None, |_| true);
    }

    /// Makes the offered release ready, fetching it unless it is already here. An older ready
    /// download stays usable until the newer one is complete.
    fn download(&mut self, http: &impl Http, requested: bool) -> io::Result<()> {
        let Some(asset) = self.offered.clone() else {
            return Ok(());
        };
        let path = asset.path(&self.dir);
        if asset.verify(&path).is_err() {
            if path.exists() {
                fs::remove_file(&path)?;
            }
            self.send(Status::Busy(format!(
                "Laddar ner version {}…",
                asset.version
            )));
            asset.fetch_into(http, &self.dir)?;
        }
        let version = asset.version.clone();
        {
            let mut ready = self.ready.lock().unwrap();
            let requested = requested || ready.as_ref().is_some_and(|r| r.requested);
            *ready = Some(Ready { asset, requested });
        }
        self.sweep(Some(&path), |_| true);
        self.send(Status::Ready(format!(
            "Version {version} är klar att installeras"
        )));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::cell::RefCell;

    const NEW: &str = "999.10.1";

    struct Temp(PathBuf);

    impl Temp {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "sb-update-{}",
                sb_setup::win::random_hex().unwrap()
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn release_of(tag: &str, content: &[u8]) -> Value {
        json!({"tag_name": tag, "draft": false, "prerelease": false, "assets": [{
            "name": ASSET,
            "size": content.len(),
            "digest": format!("sha256:{}", sb_setup::payload::hex(&Sha256::digest(content))),
        }]})
    }

    fn release() -> Value {
        release_of(&format!("v{NEW}"), b"abc")
    }

    fn parse(value: &Value) -> io::Result<Option<Download>> {
        metadata(value.to_string().as_bytes())
    }

    fn reply(status: u16, body: impl Into<Vec<u8>>) -> io::Result<Response> {
        Ok(Response {
            status,
            location: None,
            body: Box::new(io::Cursor::new(body.into())),
        })
    }

    fn redirect(to: &str) -> io::Result<Response> {
        Ok(Response {
            status: 302,
            location: Some(to.into()),
            body: Box::new(io::empty()),
        })
    }

    /// Answers with `answer` and notes every address asked for.
    struct Fake<F> {
        answer: F,
        asked: RefCell<Vec<String>>,
    }

    impl<F: Fn(&str) -> io::Result<Response>> Http for Fake<F> {
        fn get(&self, url: &Url) -> io::Result<Response> {
            self.asked.borrow_mut().push(url.to_string());
            (self.answer)(url.as_str())
        }
    }

    fn fake<F: Fn(&str) -> io::Result<Response>>(answer: F) -> Fake<F> {
        Fake {
            answer,
            asked: Default::default(),
        }
    }

    /// A GitHub with one release whose setup file has the given content.
    fn github(
        tag: &str,
        content: &'static [u8],
    ) -> Fake<impl Fn(&str) -> io::Result<Response> + use<>> {
        let latest = release_of(tag, content).to_string();
        fake(move |url| {
            if url == LATEST {
                reply(200, latest.clone())
            } else {
                reply(200, content)
            }
        })
    }

    fn worker(dir: &Path, auto: bool) -> (Worker, mpsc::Receiver<Status>) {
        let (events, receiver) = mpsc::channel();
        let worker = Worker::new(dir.into(), Default::default(), events, auto);
        (worker, receiver)
    }

    fn last(events: &mpsc::Receiver<Status>) -> Option<Status> {
        events.try_iter().last()
    }

    fn ready(worker: &Worker) -> Option<(String, bool)> {
        let ready = worker.ready.lock().unwrap();
        ready
            .as_ref()
            .map(|r| (r.asset.version.clone(), r.requested))
    }

    fn files(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n != "lock")
            .collect();
        names.sort();
        names
    }

    #[test]
    fn compares_three_numeric_components() {
        assert!(version("2.10.0") > version("2.9.99"));
        for bad in [
            "v2.0.0",
            "1.0",
            "1.0.0.0",
            "1.0.0-beta",
            "1.+2.0",
            "1.02.0",
            "1.2.",
        ] {
            assert!(version(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn ignores_old_same_and_unstable_releases() {
        for tag in [
            format!("v{VERSION}"),
            "v0.0.1".into(),
            "v999.0.0-rc1".into(),
            "999.0.0".into(),
        ] {
            assert!(parse(&release_of(&tag, b"abc")).unwrap().is_none(), "{tag}");
        }
        for flag in ["draft", "prerelease"] {
            let mut r = release();
            r[flag] = json!(true);
            assert!(parse(&r).unwrap().is_none());
        }
    }

    #[test]
    fn requires_expected_asset_size_and_sha256() {
        assert_eq!(parse(&release()).unwrap().unwrap().version, NEW);
        let mut r = release();
        r["assets"] = json!([]);
        assert!(parse(&r).is_err());
        for digest in [
            Value::Null,
            json!("sha256:xyz"),
            json!(format!("sha1:{}", "a".repeat(64))),
            json!(format!("sha256:{}", "z".repeat(64))),
        ] {
            let mut r = release();
            r["assets"][0]["digest"] = digest;
            assert!(parse(&r).is_err());
        }
        for size in [0, LIMIT + 1] {
            let mut r = release();
            r["assets"][0]["size"] = json!(size);
            assert!(parse(&r).is_err());
        }
        assert!(metadata(b"<html>").is_err());
    }

    #[test]
    fn wrong_length_or_hash_leaves_no_file_and_a_verified_one_is_locked() {
        let dir = Temp::new();
        let asset = parse(&release()).unwrap().unwrap();
        // Longer than announced, same length but other content, shorter.
        for bad in ["abcde", "zzz", "ab"] {
            assert!(asset.save(&dir.0, bad.as_bytes()).is_err());
            assert!(files(&dir.0).is_empty());
        }
        asset.save(&dir.0, &b"abc"[..]).unwrap();
        let path = asset.path(&dir.0);
        let lock = asset.verify(&path).unwrap();
        assert!(fs::remove_file(&path).is_err());
        assert!(fs::rename(&path, dir.0.join("moved")).is_err());
        assert!(OpenOptions::new().write(true).open(&path).is_err());
        drop(lock);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn redirects_stay_on_github_over_https() {
        for to in [
            "http://github.com/x",
            "https://evil.example/x",
            "https://github.com.evil.example",
            "https://evilgithubusercontent.com/x",
            "https://github.com@evil.example",
            "https://github.com:8443/x",
            "//evil.example/x",
        ] {
            let http = fake(|_| redirect(to));
            assert!(fetch(&http, LATEST).is_err(), "{to}");
            // Refused before anything is sent there.
            assert_eq!(http.asked.borrow().len(), 1);
        }
        let http = fake(|url| match url {
            LATEST => redirect("https://release-assets.githubusercontent.com/file?sig=1"),
            _ => reply(200, "ok"),
        });
        assert_eq!(fetch(&http, LATEST).unwrap().status, 200);
        assert_eq!(http.asked.borrow().len(), 2);
        let http = fake(|_| redirect("/again"));
        assert!(fetch(&http, LATEST).is_err());
    }

    #[test]
    fn only_an_installed_copy_is_eligible() {
        let dir = Temp::new();
        let exe = dir.0.join(sb_setup::APP_EXE);
        assert!(!eligible(&exe, false));
        let mut manifest = Manifest {
            version: VERSION.into(),
            files: vec![sb_setup::APP_EXE.into()],
            ..Default::default()
        };
        manifest.write(&dir.0).unwrap();
        assert!(eligible(&exe, false));
        assert!(!eligible(&exe, true));
        assert!(!eligible(&dir.0.join("other.exe"), false));
        let target = dir.0.join("target");
        fs::create_dir(&target).unwrap();
        manifest.write(&target).unwrap();
        assert!(!eligible(&target.join(sb_setup::APP_EXE), false));
        manifest.version = "0.0.1".into();
        manifest.write(&dir.0).unwrap();
        assert!(!eligible(&exe, false));
    }

    #[test]
    fn automatic_check_downloads_from_the_fixed_address() {
        let dir = Temp::new();
        let (mut worker, events) = worker(&dir.0, true);
        let http = github(&format!("v{NEW}"), b"abc");
        worker.handle(&http, None);
        assert_eq!(
            *http.asked.borrow(),
            [
                LATEST.to_string(),
                format!("{REPO}/releases/download/v{NEW}/{ASSET}")
            ]
        );
        assert_eq!(ready(&worker), Some((NEW.into(), false)));
        assert!(matches!(last(&events), Some(Status::Ready(_))));
        // The next look finds the file and does not fetch it again.
        worker.handle(&http, None);
        assert_eq!(http.asked.borrow().len(), 3);
        assert_eq!(files(&dir.0), [format!("v{NEW}-setup.exe")]);
        // A release that is withdrawn takes its download with it.
        worker.handle(&github("v0.0.1", b"abc"), None);
        assert_eq!(ready(&worker), None);
        assert!(files(&dir.0).is_empty());
    }

    #[test]
    fn without_automatic_updates_nothing_is_fetched_until_asked() {
        let dir = Temp::new();
        let (mut worker, events) = worker(&dir.0, false);
        let http = github(&format!("v{NEW}"), b"abc");
        worker.handle(&http, None);
        assert!(http.asked.borrow().is_empty());
        worker.handle(&http, Some(Action::Check));
        assert!(matches!(last(&events), Some(Status::Available(_))));
        assert_eq!(*http.asked.borrow(), [LATEST]);
        worker.handle(&http, Some(Action::Download));
        assert_eq!(ready(&worker), Some((NEW.into(), true)));
    }

    #[test]
    fn a_newer_release_replaces_the_download_only_when_complete() {
        let dir = Temp::new();
        let (mut worker, _events) = worker(&dir.0, true);
        worker.handle(&github("v998.0.0", b"one"), None);
        let broken = release_of(&format!("v{NEW}"), b"two").to_string();
        let broken = fake(move |url| match url {
            LATEST => reply(200, broken.clone()),
            _ => reply(200, "bad"),
        });
        worker.handle(&broken, None);
        assert_eq!(ready(&worker), Some(("998.0.0".into(), false)));
        assert_eq!(files(&dir.0), ["v998.0.0-setup.exe"]);
        worker.handle(&github(&format!("v{NEW}"), b"two"), None);
        assert_eq!(ready(&worker), Some((NEW.into(), false)));
        assert_eq!(files(&dir.0), [format!("v{NEW}-setup.exe")]);
    }

    #[test]
    fn offline_rate_limit_and_no_release_are_quiet_unless_asked() {
        let dir = Temp::new();
        let (mut worker, events) = worker(&dir.0, true);
        assert!(worker.acquire());
        let down = fake(|_| Err(offline("Kunde inte nå GitHub.")));
        let limited = fake(|_| reply(429, ""));
        let forbidden = fake(|_| reply(403, ""));
        for http in [&down as &dyn Http, &limited, &forbidden] {
            worker.handle(&Dyn(http), None);
            assert!(last(&events).is_none());
            worker.handle(&Dyn(http), Some(Action::Check));
            assert!(last(&events).unwrap().message().contains("misslyckades"));
        }
        worker.handle(&fake(|_| reply(404, "")), None);
        assert_eq!(
            last(&events).unwrap().message(),
            "Du har den senaste versionen"
        );
        worker.handle(&fake(|_| reply(500, "")), None);
        assert!(last(&events).unwrap().message().contains("500"));
    }

    struct Dyn<'a>(&'a dyn Http);

    impl Http for Dyn<'_> {
        fn get(&self, url: &Url) -> io::Result<Response> {
            self.0.get(url)
        }
    }

    #[test]
    fn only_one_browser_handles_the_folder() {
        let dir = Temp::new();
        let (mut first, _first_events) = worker(&dir.0, true);
        let (mut second, events) = worker(&dir.0, true);
        assert!(first.acquire());
        let http = github(&format!("v{NEW}"), b"abc");
        second.handle(&http, None);
        second.handle(&http, Some(Action::Check));
        assert!(http.asked.borrow().is_empty());
        assert!(last(&events).unwrap().message().contains("En annan"));
        // It takes over when the first one is gone.
        drop(first);
        second.handle(&http, None);
        assert_eq!(http.asked.borrow().len(), 2);
    }

    #[test]
    fn a_failed_version_is_reported_once_and_only_retried_when_asked() {
        let dir = Temp::new();
        fs::write(dir.0.join("attempt"), NEW).unwrap();
        fs::write(dir.0.join(format!("v{NEW}-setup.result")), "1").unwrap();
        let (mut first, events) = worker(&dir.0, true);
        assert!(first.acquire());
        assert!(matches!(last(&events), Some(Status::InstallFailed(_))));
        drop(first);

        // The next start says nothing and does not fetch the version again.
        let (mut worker, events) = worker(&dir.0, true);
        let http = github(&format!("v{NEW}"), b"abc");
        worker.handle(&http, None);
        worker.handle(&http, None);
        assert!(
            !events
                .try_iter()
                .any(|s| matches!(s, Status::InstallFailed(_)))
        );
        assert_eq!(*http.asked.borrow(), [LATEST, LATEST]);
        assert_eq!(ready(&worker), None);

        worker.handle(&http, Some(Action::Check));
        assert_eq!(ready(&worker), Some((NEW.into(), false)));
    }

    #[test]
    fn reads_what_the_setup_program_left_behind() {
        let dir = Temp::new();
        let attempt = |version: &str, code: &str| {
            let _ = fs::remove_file(dir.0.join("failed"));
            fs::write(dir.0.join("attempt"), version).unwrap();
            fs::write(dir.0.join(format!("v{version}-setup.result")), code).unwrap();
            settle(&dir.0)
        };
        // The browser was opened again too early: not a failure.
        for code in ["3", "7"] {
            assert_eq!(attempt(NEW, code), Outcome::Settled);
            assert!(files(&dir.0).is_empty());
        }
        // It failed, gave no answer, or claims success without the new version running.
        for code in ["1", "", "0"] {
            assert_eq!(attempt(NEW, code), Outcome::Failed(NEW.into()));
            assert_eq!(files(&dir.0), ["failed"]);
            assert_eq!(settle(&dir.0), Outcome::Settled);
        }
        // This is the version that was tried: it worked, whatever the file says.
        assert_eq!(attempt(VERSION, ""), Outcome::Settled);
        assert!(files(&dir.0).is_empty());
    }

    /// A program that stays for a few seconds, in place of the setup program.
    fn program() -> Vec<u8> {
        let system = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap();
        fs::read(system.join("System32/ping.exe")).unwrap()
    }

    #[test]
    fn launches_the_verified_file_and_waits_for_the_answer() {
        let dir = Temp::new();
        let content = program();
        let asset = parse(&release_of(&format!("v{NEW}"), &content))
            .unwrap()
            .unwrap();
        asset.save(&dir.0, &content[..]).unwrap();
        // ping.exe does not know the switches and ends at once, but it was started while the
        // verified file was held open.
        launch(&dir.0, &dir.0, &asset, true).unwrap();
        assert_eq!(read_version(&dir.0.join("attempt")), Some(NEW.into()));
        let result = asset.path(&dir.0).with_extension("result");
        assert_eq!(fs::read_to_string(result).unwrap(), "");

        // While it runs, nothing is concluded and nothing new is looked for.
        let mut running = Command::new(asset.path(&dir.0))
            .args(["-n", "3", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .creation_flags(0x0800_0000)
            .spawn()
            .unwrap();
        assert_eq!(settle(&dir.0), Outcome::Pending);
        let (mut worker, _events) = worker(&dir.0, true);
        let http = github(&format!("v{NEW}"), b"abc");
        worker.handle(&http, None);
        assert!(http.asked.borrow().is_empty() && worker.pending);
        running.wait().unwrap();
        assert_eq!(settle(&dir.0), Outcome::Failed(NEW.into()));
    }

    #[test]
    fn a_changed_file_is_not_started_and_is_reported() {
        let dir = Temp::new();
        let asset = parse(&release()).unwrap().unwrap();
        fs::write(asset.path(&dir.0), "xyz").unwrap();
        assert!(launch(&dir.0, &dir.0, &asset, false).is_err());
        assert!(!asset.path(&dir.0).exists());
        assert_eq!(settle(&dir.0), Outcome::Failed(NEW.into()));
    }

    #[test]
    fn installs_by_itself_only_if_wanted() {
        let dir = Temp::new();
        let asset = parse(&release()).unwrap().unwrap();
        asset.save(&dir.0, &b"abc"[..]).unwrap();
        let (actions, _inbox) = mpsc::channel();
        let updater = updater(&dir.0, actions);
        *updater.ready.lock().unwrap() = Some(Ready {
            asset,
            requested: false,
        });
        let keep = |_| panic!("the setting is left alone");
        updater.install(false, false, keep).unwrap();
        assert!(!dir.0.join("attempt").exists());
        // Not a program, so starting it fails; that it was tried is what counts here.
        assert!(updater.install(false, true, keep).is_err());
        assert!(dir.0.join("attempt").exists());
    }

    fn updater(dir: &Path, actions: mpsc::Sender<Action>) -> Updater {
        Updater {
            actions,
            events: mpsc::channel().1,
            versions: mpsc::channel().1,
            ready: Default::default(),
            switch: Default::default(),
            dir: dir.into(),
            install: dir.join("app"),
        }
    }

    const OLD: &str = "0.0.2";

    /// A GitHub where every tag asked for has a setup file with the given content.
    fn tagged(content: &'static [u8]) -> Fake<impl Fn(&str) -> io::Result<Response> + use<>> {
        fake(move |url| match url.strip_prefix(TAGGED) {
            Some(tag) => reply(200, release_of(&format!("v{tag}"), content).to_string()),
            None => reply(200, content),
        })
    }

    fn switching(dir: &Path) -> (Worker, mpsc::Receiver<VersionEvent>) {
        let (mut worker, _events) = worker(dir, true);
        let (versions, receiver) = mpsc::channel();
        worker.versions = versions;
        (worker, receiver)
    }

    fn chosen(worker: &Worker) -> Option<String> {
        worker.switch.lock().unwrap().as_ref().map(|a| a.version.clone())
    }

    #[test]
    fn lists_only_releases_that_could_be_installed() {
        let mut dated = release_of("v0.3.0", b"abc");
        dated["published_at"] = json!("2026-10-02T12:00:00Z");
        let mut draft = release_of("v0.5.0", b"abc");
        draft["draft"] = json!(true);
        let mut pre = release_of("v0.6.0", b"abc");
        pre["prerelease"] = json!(true);
        let mut no_asset = release_of("v0.7.0", b"abc");
        no_asset["assets"] = json!([]);
        let mut no_digest = release_of("v0.8.0", b"abc");
        no_digest["assets"][0]["digest"] = Value::Null;
        let mut huge = release_of("v0.9.0", b"abc");
        huge["assets"][0]["size"] = json!(LIMIT + 1);
        let body = json!([
            release_of("v0.2.0", b"abc"),
            dated,
            draft,
            pre,
            no_asset,
            no_digest,
            huge,
            release_of("nightly", b"abc"),
            {"unexpected": true},
            release_of("v0.10.0", b"abc"),
        ])
        .to_string();
        let list = listing(body.as_bytes()).unwrap();
        let versions: Vec<&str> = list.iter().map(|l| l.version.as_str()).collect();
        assert_eq!(versions, ["0.10.0", "0.3.0", "0.2.0"]);
        assert_eq!(list[1].date, "2026-10-02");
        assert!(listing(b"<html>").is_err());

        let dir = Temp::new();
        let (mut worker, events) = switching(&dir.0);
        let http = fake(move |_| reply(200, body.clone()));
        worker.handle(&http, Some(Action::List));
        assert_eq!(*http.asked.borrow(), [RELEASES]);
        assert!(matches!(events.try_recv(), Ok(VersionEvent::List(l)) if l.len() == 3));
        worker.handle(&fake(|_| reply(403, "")), Some(Action::List));
        assert!(matches!(events.try_recv(), Ok(VersionEvent::Failed(m)) if m.contains("senare")));
    }

    #[test]
    fn a_chosen_older_version_is_downloaded_verified_and_kept() {
        let dir = Temp::new();
        let (mut worker, events) = switching(&dir.0);
        let http = tagged(b"abc");
        worker.handle(&http, Some(Action::Switch(OLD.into())));
        assert_eq!(
            *http.asked.borrow(),
            [
                format!("{TAGGED}{OLD}"),
                format!("{REPO}/releases/download/v{OLD}/{ASSET}")
            ]
        );
        assert!(matches!(events.try_iter().last(), Some(VersionEvent::Ready)));
        assert_eq!(chosen(&worker), Some(OLD.into()));
        // The cleaning of old downloads spares it.
        worker.auto = false;
        worker.handle(&http, None);
        assert_eq!(files(&dir.0), [format!("v{OLD}-setup.exe")]);
        // Once it is no longer chosen it is a leftover like any other: removed, never ready.
        *worker.switch.lock().unwrap() = None;
        worker.handle(&http, None);
        assert!(files(&dir.0).is_empty());
        assert_eq!(ready(&worker), None);
    }

    #[test]
    fn a_chosen_version_with_the_wrong_hash_is_rejected() {
        let dir = Temp::new();
        let (mut worker, events) = switching(&dir.0);
        let latest = release_of(&format!("v{OLD}"), b"abc").to_string();
        let http = fake(move |url| match url.starts_with(TAGGED) {
            true => reply(200, latest.clone()),
            false => reply(200, "xyz"),
        });
        worker.handle(&http, Some(Action::Switch(OLD.into())));
        assert!(matches!(
            events.try_iter().last(),
            Some(VersionEvent::Failed(m)) if m.contains("kontrollsumma")
        ));
        assert_eq!(chosen(&worker), None);
        assert!(files(&dir.0).is_empty());
    }

    #[test]
    fn the_automatic_path_never_goes_down() {
        let dir = Temp::new();
        let (mut worker, _events) = worker(&dir.0, true);
        // A leftover from a downgrade that never happened.
        fs::write(dir.0.join(format!("v{OLD}-setup.exe")), "abc").unwrap();
        let http = github(&format!("v{OLD}"), b"abc");
        worker.handle(&http, None);
        worker.handle(&http, Some(Action::Check));
        worker.handle(&http, Some(Action::Download));
        assert_eq!(ready(&worker), None);
        assert!(files(&dir.0).is_empty());
        assert!(http.asked.borrow().iter().all(|u| u == LATEST));
    }

    /// The setting as it was saved, call by call.
    fn choose_and_install(dir: &Path, content: &[u8], auto: bool) -> (io::Result<()>, Vec<bool>) {
        let asset = verified(
            OLD.into(),
            vec![Asset {
                name: ASSET.into(),
                size: content.len() as u64,
                digest: Some(format!(
                    "sha256:{}",
                    sb_setup::payload::hex(&Sha256::digest(content))
                )),
            }],
        )
        .unwrap();
        asset.save(dir, content).unwrap();
        let updater = updater(dir, mpsc::channel().0);
        *updater.switch.lock().unwrap() = Some(asset);
        let saved = RefCell::new(Vec::new());
        let result = updater.install(true, auto, |on| {
            saved.borrow_mut().push(on);
            Ok(())
        });
        (result, saved.into_inner())
    }

    #[test]
    fn automatic_updates_are_off_after_a_downgrade_and_on_again_if_it_fails() {
        // Starting it fails. `install` also tries to relaunch, which fails here too.
        let dir = Temp::new();
        let (result, saved) = choose_and_install(&dir.0, b"abc", true);
        assert!(result.is_err());
        assert_eq!(saved, [false, true]);

        // It starts, so the setting stays off.
        let dir = Temp::new();
        let (_, saved) = choose_and_install(&dir.0, &program(), true);
        assert_eq!(saved, [false]);
        assert_eq!(read_version(&dir.0.join("attempt")), Some(OLD.into()));
        // Started again, still as the newer version: the setup program did not do it.
        for code in ["1", "7", "0"] {
            fs::write(dir.0.join("attempt"), OLD).unwrap();
            fs::write(dir.0.join(DOWNGRADE), format!("{VERSION}\n1")).unwrap();
            fs::write(dir.0.join(format!("v{OLD}-setup.result")), code).unwrap();
            let (mut worker, versions) = switching(&dir.0);
            // The stand-in may still be running.
            while !running_from(&dir.0).is_empty() {
                std::thread::sleep(Duration::from_millis(100));
            }
            assert!(worker.acquire());
            assert!(matches!(versions.try_recv(), Ok(VersionEvent::RestoreAuto)));
            assert!(!dir.0.join("failed").exists() && !dir.0.join(DOWNGRADE).exists());
        }
    }

    #[test]
    fn a_downgrade_that_worked_leaves_nothing_behind() {
        let dir = Temp::new();
        // The running version is the one that was asked for.
        fs::write(dir.0.join("attempt"), VERSION).unwrap();
        fs::write(dir.0.join(DOWNGRADE), "999.0.0\n1").unwrap();
        assert_eq!(settle(&dir.0), Outcome::Settled);
        assert!(files(&dir.0).is_empty());
        // The older version has settled the attempt itself and left the marker.
        fs::write(dir.0.join(DOWNGRADE), "999.0.0\n1").unwrap();
        assert_eq!(settle(&dir.0), Outcome::Settled);
        assert!(files(&dir.0).is_empty());
    }
}
