//! Anonymous Twitch IRC chat client over TLS with pure IRCv3 parsing.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use native_tls::{TlsConnector, TlsStream};

use crate::client::{EmoteMap, next_random_u32};
use crate::route::is_valid_channel_login;

const TWITCH_IRC_HOST: &str = "irc.chat.twitch.tv";
const TWITCH_IRC_PORT: u16 = 6697;

const CHAT_STACK_SIZE: usize = 256 * 1024;
const MAX_LINE_BYTES: usize = 16 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
/// Handshake, writes and the server's first answer.
const IO_TIMEOUT: Duration = Duration::from_secs(8);
const OPEN_DEADLINE: Duration = Duration::from_secs(20);
const POLL_INTERVAL: Duration = Duration::from_millis(150);
const STABLE_SESSION: Duration = Duration::from_secs(30);
const KEEPALIVE_IDLE: Duration = Duration::from_secs(6 * 60);
const KEEPALIVE_PONG_TIMEOUT: Duration = Duration::from_secs(10);
const BACKOFF_SECS: &[u64] = &[1, 2, 5, 10, 30];

/// Events delivered by [`ChatConnection`] to its callback sink.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatEvent {
    Connected,
    Message(ChatMessage),
    ClearAll,
    ClearUser { login: String },
    DeleteMessage { id: String },
    Notice(String),
    Disconnected { retry_in_secs: u64 },
}

/// A parsed Twitch chat or system message (`PRIVMSG` / `USERNOTICE`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatMessage {
    pub id: String,
    pub login: String,
    pub display_name: String,
    pub color: Option<[u8; 3]>,
    pub badges: Vec<(String, String)>,
    pub fragments: Vec<Fragment>,
    pub is_action: bool,
    pub reply_to: Option<String>,
    pub system_text: Option<String>,
}

/// A single rendered segment within a [`ChatMessage`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fragment {
    Text(String),
    Emote { id: String, name: String },
    ImageEmote { name: String, url: String },
}

/// Returns the default 1.0-scale URL (animated GIF when available, otherwise PNG)
/// for a Twitch emote ID.
pub fn twitch_emote_url(id: &str) -> String {
    format!("https://static-cdn.jtvnw.net/emoticons/v2/{id}/default/dark/1.0")
}

/// Replaces whole whitespace-delimited words in [`Fragment::Text`] segments that match
/// an entry in `map` with [`Fragment::ImageEmote`].
pub fn apply_third_party(msg: &mut ChatMessage, map: &EmoteMap) {
    if map.is_empty() || msg.fragments.is_empty() {
        return;
    }

    let old = std::mem::take(&mut msg.fragments);
    let mut out = Vec::with_capacity(old.len());

    for frag in old {
        match frag {
            Fragment::Text(text) => {
                let mut pending = String::new();
                let mut pos = 0;
                while pos < text.len() {
                    let rest = &text[pos..];
                    let ch = rest.chars().next().unwrap();
                    if ch.is_whitespace() {
                        let ws_len = rest
                            .find(|c: char| !c.is_whitespace())
                            .unwrap_or(rest.len());
                        pending.push_str(&rest[..ws_len]);
                        pos += ws_len;
                    } else {
                        let word_len = rest
                            .find(|c: char| c.is_whitespace())
                            .unwrap_or(rest.len());
                        let word = &rest[..word_len];
                        if let Some(url) = map.get(word) {
                            if !pending.is_empty() {
                                out.push(Fragment::Text(std::mem::take(&mut pending)));
                            }
                            out.push(Fragment::ImageEmote {
                                name: word.to_string(),
                                url: url.to_string(),
                            });
                        } else {
                            pending.push_str(word);
                        }
                        pos += word_len;
                    }
                }
                if !pending.is_empty() {
                    out.push(Fragment::Text(pending));
                }
            }
            other => out.push(other),
        }
    }

    msg.fragments = out;
}

/// The socket of the current connect attempt or session.
#[derive(Default)]
struct SocketSlot {
    /// Only the helper of this attempt may store a socket.
    attempt: u64,
    socket: Option<TcpStream>,
}

impl SocketSlot {
    fn close(&mut self) {
        if let Some(sock) = self.socket.take() {
            let _ = sock.shutdown(Shutdown::Both);
        }
    }
}

/// Shared between the handle, the chat thread and the connect helper.
struct ChatControl {
    stop: AtomicBool,
    socket: Mutex<SocketSlot>,
    wake_lock: Mutex<()>,
    wake_cv: Condvar,
}

impl ChatControl {
    fn new() -> Self {
        Self {
            stop: AtomicBool::new(false),
            socket: Mutex::new(SocketSlot::default()),
            wake_lock: Mutex::new(()),
            wake_cv: Condvar::new(),
        }
    }

    fn is_stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    fn request_stop(&self) {
        self.stop.store(true, Ordering::Release);
        self.close_socket();
        // Taking the lock first means a sleeper cannot miss the notification.
        drop(self.wake_lock.lock());
        self.wake_cv.notify_all();
    }

    fn slot(&self) -> MutexGuard<'_, SocketSlot> {
        self.socket.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn close_socket(&self) {
        self.slot().close();
    }

    /// Starts a connect attempt, which supersedes all earlier ones.
    fn begin_attempt(&self) -> u64 {
        let mut slot = self.slot();
        slot.close();
        slot.attempt += 1;
        slot.attempt
    }

    /// Gives up on `attempt`: its socket is closed and it cannot store another.
    fn cancel_attempt(&self, attempt: u64) {
        let mut slot = self.slot();
        if slot.attempt == attempt {
            slot.close();
            slot.attempt += 1;
        }
    }

    fn is_cancelled(&self, attempt: u64) -> bool {
        self.is_stopped() || self.slot().attempt != attempt
    }

    /// Stores the socket so that it can be shut down from outside. Returns `false`,
    /// without touching the current one, if `attempt` is no longer wanted.
    fn set_socket(&self, attempt: u64, stream: TcpStream) -> bool {
        let mut slot = self.slot();
        // `request_stop` sets the flag before taking this lock.
        if self.is_stopped() || slot.attempt != attempt {
            let _ = stream.shutdown(Shutdown::Both);
            return false;
        }
        slot.socket = Some(stream);
        true
    }

    /// Returns `false` if a stop was requested.
    fn sleep(&self, duration: Duration) -> bool {
        if let Ok(guard) = self.wake_lock.lock() {
            let _unused = self
                .wake_cv
                .wait_timeout_while(guard, duration, |_| !self.is_stopped());
        }
        !self.is_stopped()
    }
}

/// Active anonymous Twitch IRC chat connection.
///
/// Dropping [`ChatConnection`] signals shutdown and returns immediately without joining
/// the background thread; the thread ends and the socket closes within ~1 second. A
/// DNS lookup or TCP connect that is in progress at that moment finishes (at most a
/// few seconds) on a short-lived helper thread, which then closes the socket.
///
/// The sink runs on the chat thread. A call already in progress when the handle is
/// dropped completes; no new events are delivered after that.
pub struct ChatConnection {
    ctrl: Arc<ChatControl>,
}

impl ChatConnection {
    /// Connects asynchronously on a dedicated low-stack background thread to `login`'s chat.
    pub fn connect(login: &str, sink: Box<dyn Fn(ChatEvent) + Send>) -> Self {
        Self::connect_to(TWITCH_IRC_HOST, TWITCH_IRC_PORT, login, sink)
    }

    fn connect_to(
        host: &str,
        port: u16,
        login: &str,
        sink: Box<dyn Fn(ChatEvent) + Send>,
    ) -> Self {
        let ctrl = Arc::new(ChatControl::new());
        let channel = login.trim().to_ascii_lowercase();
        let host = host.to_string();
        let ctrl_bg = Arc::clone(&ctrl);

        // If the thread cannot be spawned there is nothing to report it on: the
        // sink moved into it.
        let _ = thread::Builder::new()
            .name("sb-twitch-chat".to_string())
            .stack_size(CHAT_STACK_SIZE)
            .spawn(move || {
                let emit = |event: ChatEvent| {
                    if !ctrl_bg.is_stopped() {
                        sink(event);
                    }
                };
                if is_valid_channel_login(&channel) {
                    run_chat_loop(&host, port, &channel, &ctrl_bg, &emit);
                } else {
                    emit(ChatEvent::Notice("Ogiltigt kanalnamn.".to_string()));
                }
            });

        Self { ctrl }
    }
}

impl Drop for ChatConnection {
    fn drop(&mut self) {
        self.ctrl.request_stop();
    }
}

fn run_chat_loop(
    host: &str,
    port: u16,
    channel: &str,
    ctrl: &Arc<ChatControl>,
    emit: &dyn Fn(ChatEvent),
) {
    let mut attempt: usize = 0;

    while !ctrl.is_stopped() {
        let end = run_session(host, port, channel, ctrl, emit);
        ctrl.close_socket();

        if ctrl.is_stopped() {
            break;
        }

        let delay_ms = reconnect_delay_ms(&end, &mut attempt);
        emit(ChatEvent::Disconnected {
            retry_in_secs: delay_ms.div_ceil(1000).max(1),
        });
        if !ctrl.sleep(Duration::from_millis(delay_ms)) {
            break;
        }
    }
}

/// How long to wait before reconnecting. `attempt` counts the failures in a row.
fn reconnect_delay_ms(end: &SessionEnd, attempt: &mut usize) -> u64 {
    if end.stable {
        *attempt = 0;
        // A routine server restart: come back quickly.
        if end.server_asked {
            return 1000;
        }
    }
    let delay = backoff_with_jitter_ms(*attempt);
    *attempt = attempt.saturating_add(1);
    delay
}

struct SessionEnd {
    /// The server sent RECONNECT.
    server_asked: bool,
    /// The session was joined long enough to reset the backoff.
    stable: bool,
}

type Tls = TlsStream<TcpStream>;

/// DNS, TCP and TLS. None of these can be interrupted, so they run on a helper
/// thread that is simply abandoned if a stop is requested or it takes too long.
fn open_connection(host: &str, port: u16, ctrl: &Arc<ChatControl>) -> Option<Tls> {
    let (tx, rx) = mpsc::sync_channel(1);
    let host = host.to_string();
    let helper_ctrl = Arc::clone(ctrl);
    let attempt = ctrl.begin_attempt();
    let deadline = Instant::now() + OPEN_DEADLINE;
    thread::Builder::new()
        .name("sb-twitch-connect".to_string())
        .stack_size(CHAT_STACK_SIZE)
        .spawn(move || {
            let _ = tx.send(connect_blocking(
                &host,
                port,
                &helper_ctrl,
                attempt,
                deadline,
            ));
        })
        .ok()?;

    while !ctrl.is_stopped() && Instant::now() < deadline {
        match rx.recv_timeout(POLL_INTERVAL) {
            Ok(Some(tls)) => return Some(tls),
            Ok(None) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
    ctrl.cancel_attempt(attempt);
    None
}

/// `deadline` bounds all address attempts together.
fn connect_blocking(
    host: &str,
    port: u16,
    ctrl: &ChatControl,
    attempt: u64,
    deadline: Instant,
) -> Option<Tls> {
    let mut addrs = (host, port).to_socket_addrs().ok()?;
    let tcp = loop {
        let addr = addrs.next()?;
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() || ctrl.is_cancelled(attempt) {
            return None;
        }
        if let Ok(tcp) = TcpStream::connect_timeout(&addr, left.min(CONNECT_TIMEOUT)) {
            break tcp;
        }
    };
    let _ = tcp.set_nodelay(true);
    tcp.set_read_timeout(Some(IO_TIMEOUT)).ok()?;
    tcp.set_write_timeout(Some(IO_TIMEOUT)).ok()?;
    if !ctrl.set_socket(attempt, tcp.try_clone().ok()?) {
        return None;
    }
    TlsConnector::new().ok()?.connect(host, tcp).ok()
}

/// Writes in blocking mode (with the write timeout), then returns to polling mode.
fn send(tls: &mut Tls, data: &str) -> io::Result<()> {
    tls.get_ref().set_nonblocking(false)?;
    tls.write_all(data.as_bytes())?;
    tls.flush()?;
    tls.get_ref().set_nonblocking(true)
}

fn run_session(
    host: &str,
    port: u16,
    channel: &str,
    ctrl: &Arc<ChatControl>,
    emit: &dyn Fn(ChatEvent),
) -> SessionEnd {
    let mut joined_at: Option<Instant> = None;
    let server_asked = match open_connection(host, port, ctrl) {
        Some(tls) => read_session(tls, channel, ctrl, emit, &mut joined_at),
        None => false,
    };
    SessionEnd {
        server_asked,
        stable: joined_at.is_some_and(|at| at.elapsed() >= STABLE_SESSION),
    }
}

/// Runs until the connection is lost. Returns `true` if the server asked for a reconnect.
///
/// The socket is non-blocking and polled: a blocking read that times out leaves a
/// Windows socket in an undefined state.
fn read_session(
    mut tls: Tls,
    channel: &str,
    ctrl: &ChatControl,
    emit: &dyn Fn(ChatEvent),
    joined_at: &mut Option<Instant>,
) -> bool {
    let nick = format!("justinfan{}", 10000 + (next_random_u32() % 900_000));
    let handshake = format!(
        "CAP REQ :twitch.tv/tags twitch.tv/commands\r\nNICK {nick}\r\nJOIN #{channel}\r\n"
    );
    if send(&mut tls, &handshake).is_err() {
        return false;
    }

    let mut read_buf = [0u8; 4096];
    let mut lines = LineBuffer::default();
    let started = Instant::now();
    let mut last_rx: Option<Instant> = None;
    let mut ping_sent_at: Option<Instant> = None;

    while !ctrl.is_stopped() {
        match tls.read(&mut read_buf) {
            Ok(0) => break,
            Ok(n) => {
                last_rx = Some(Instant::now());
                ping_sent_at = None;

                let flow = lines.push(&read_buf[..n], |line| {
                    match handle_irc_line(line, &nick, joined_at, emit) {
                        LineAction::None => ControlFlow::Continue(()),
                        LineAction::Pong(payload) => {
                            let reply = format!("PONG :{payload}\r\n");
                            match send(&mut tls, &reply) {
                                Ok(()) => ControlFlow::Continue(()),
                                Err(_) => ControlFlow::Break(false),
                            }
                        }
                        LineAction::Reconnect => ControlFlow::Break(true),
                    }
                });
                if let ControlFlow::Break(server_asked) = flow {
                    return server_asked;
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                match (ping_sent_at, last_rx) {
                    (Some(sent), _) if sent.elapsed() >= KEEPALIVE_PONG_TIMEOUT => break,
                    (None, None) if started.elapsed() >= IO_TIMEOUT => break,
                    (None, Some(rx)) if rx.elapsed() >= KEEPALIVE_IDLE => {
                        if send(&mut tls, "PING :sb-keepalive\r\n").is_err() {
                            break;
                        }
                        ping_sent_at = Some(Instant::now());
                    }
                    _ => {}
                }
                ctrl.sleep(POLL_INTERVAL);
            }
            Err(_) => break,
        }
    }

    false
}

/// Splits the byte stream into lines. Lines over [`MAX_LINE_BYTES`] are dropped whole.
#[derive(Default)]
struct LineBuffer {
    line: Vec<u8>,
    discarding: bool,
}

impl LineBuffer {
    fn push<B>(
        &mut self,
        data: &[u8],
        mut on_line: impl FnMut(&str) -> ControlFlow<B>,
    ) -> ControlFlow<B> {
        for &b in data {
            if b == b'\n' {
                if !std::mem::take(&mut self.discarding) {
                    let line = self.line.strip_suffix(b"\r").unwrap_or(&self.line);
                    if !line.is_empty() {
                        let flow = on_line(&String::from_utf8_lossy(line));
                        if flow.is_break() {
                            self.line.clear();
                            return flow;
                        }
                    }
                }
                self.line.clear();
            } else if !self.discarding {
                if self.line.len() >= MAX_LINE_BYTES {
                    self.discarding = true;
                    self.line.clear();
                } else {
                    self.line.push(b);
                }
            }
        }
        ControlFlow::Continue(())
    }
}

enum LineAction {
    None,
    Pong(String),
    Reconnect,
}

fn handle_irc_line(
    line: &str,
    our_nick: &str,
    joined_at: &mut Option<Instant>,
    emit: &dyn Fn(ChatEvent),
) -> LineAction {
    let Some(parsed) = parse_irc_line(line) else {
        return LineAction::None;
    };

    let joined = match parsed.command.as_str() {
        "PING" => return LineAction::Pong(parsed.trailing.unwrap_or_default()),
        "PONG" => return LineAction::None,
        "RECONNECT" => return LineAction::Reconnect,
        "JOIN" => parsed
            .prefix_nick()
            .is_some_and(|n| n.eq_ignore_ascii_case(our_nick)),
        "ROOMSTATE" => true,
        _ => {
            if let Some(event) = irc_to_chat_event(&parsed) {
                emit(event);
            }
            return LineAction::None;
        }
    };

    if joined && joined_at.is_none() {
        *joined_at = Some(Instant::now());
        emit(ChatEvent::Connected);
    }

    LineAction::None
}

fn backoff_with_jitter_ms(attempt: usize) -> u64 {
    let base_secs = BACKOFF_SECS[attempt.min(BACKOFF_SECS.len() - 1)];
    let base_ms = base_secs * 1000;
    // ±20% jitter
    let span = (base_ms / 5).max(1);
    let rand_offset = (next_random_u32() as u64) % (span * 2 + 1);
    (base_ms - span + rand_offset).max(500)
}

// --- Pure IRCv3 parser ---

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IrcLine {
    pub tags: HashMap<String, String>,
    pub prefix: Option<String>,
    pub command: String,
    pub params: Vec<String>,
    pub trailing: Option<String>,
}

impl IrcLine {
    pub fn prefix_nick(&self) -> Option<&str> {
        let p = self.prefix.as_deref()?;
        let end = p.find(['!', '@']).unwrap_or(p.len());
        let nick = &p[..end];
        if nick.is_empty() { None } else { Some(nick) }
    }
}

/// Parses a single IRCv3 line (without trailing CRLF) into tags, prefix, command, and params.
pub(crate) fn parse_irc_line(raw: &str) -> Option<IrcLine> {
    let mut rest = raw.trim_end_matches(['\r', '\n']);
    if rest.is_empty() {
        return None;
    }

    let mut tags = HashMap::new();
    if let Some(after_at) = rest.strip_prefix('@') {
        let (tag_str, next) = match after_at.split_once(' ') {
            Some((t, r)) => (t, r.trim_start_matches(' ')),
            None => return None,
        };
        parse_tags_into(tag_str, &mut tags);
        rest = next;
    }

    let mut prefix = None;
    if let Some(after_colon) = rest.strip_prefix(':') {
        let (pref, next) = match after_colon.split_once(' ') {
            Some((p, r)) => (p, r.trim_start_matches(' ')),
            None => return None,
        };
        prefix = Some(pref.to_string());
        rest = next;
    }

    if rest.is_empty() {
        return None;
    }

    let (cmd, mut args) = match rest.split_once(' ') {
        Some((c, r)) => (c, r.trim_start_matches(' ')),
        None => (rest, ""),
    };

    if cmd.is_empty() {
        return None;
    }

    let mut params = Vec::new();
    let mut trailing = None;

    while !args.is_empty() {
        if let Some(after_colon) = args.strip_prefix(':') {
            trailing = Some(after_colon.to_string());
            break;
        }
        match args.split_once(' ') {
            Some((p, next)) => {
                if !p.is_empty() {
                    params.push(p.to_string());
                }
                args = next.trim_start_matches(' ');
            }
            None => {
                params.push(args.to_string());
                break;
            }
        }
    }

    Some(IrcLine {
        tags,
        prefix,
        command: cmd.to_ascii_uppercase(),
        params,
        trailing,
    })
}

fn parse_tags_into(tag_str: &str, out: &mut HashMap<String, String>) {
    for part in tag_str.split(';') {
        if part.is_empty() {
            continue;
        }
        let (k, v) = match part.split_once('=') {
            Some((k, v)) => (k, unescape_tag_value(v)),
            None => (part, String::new()),
        };
        if !k.is_empty() {
            out.insert(k.to_string(), v);
        }
    }
}

/// Unescapes an IRCv3 tag value (`\:` -> `;`, `\s` -> ` `, `\\` -> `\`, `\r` -> `\r`, `\n` -> `\n`).
pub(crate) fn unescape_tag_value(val: &str) -> String {
    if !val.contains('\\') {
        return val.to_string();
    }
    let mut out = String::with_capacity(val.len());
    let mut chars = val.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some(':') => out.push(';'),
                Some('s') => out.push(' '),
                Some('\\') => out.push('\\'),
                Some('r') => out.push('\r'),
                Some('n') => out.push('\n'),
                Some(other) => out.push(other),
                None => {} // lone trailing backslash ignored per IRCv3 spec
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Converts a parsed IRC line into a [`ChatEvent`] if it maps to one.
pub(crate) fn irc_to_chat_event(line: &IrcLine) -> Option<ChatEvent> {
    match line.command.as_str() {
        "PRIVMSG" => {
            let raw_text = line.trailing.as_deref().unwrap_or("");
            let (text, is_action) = unwrap_ctcp_action(raw_text);
            let login = line
                .prefix_nick()
                .map(str::to_string)
                .unwrap_or_default();
            let display_name = non_empty_tag(&line.tags, "display-name")
                .map(str::to_string)
                .unwrap_or_else(|| login.clone());
            let id = line.tags.get("id").cloned().unwrap_or_default();
            let color = line.tags.get("color").and_then(|c| parse_hex_color(c));
            let badges = line
                .tags
                .get("badges")
                .map(|b| parse_badges_tag(b))
                .unwrap_or_default();
            let emotes_tag = line.tags.get("emotes").map(String::as_str).unwrap_or("");
            let fragments = split_twitch_emotes(text, emotes_tag);
            let reply_to = non_empty_tag(&line.tags, "reply-parent-display-name")
                .or_else(|| non_empty_tag(&line.tags, "reply-parent-user-login"))
                .map(str::to_string);

            Some(ChatEvent::Message(ChatMessage {
                id,
                login,
                display_name,
                color,
                badges,
                fragments,
                is_action,
                reply_to,
                system_text: None,
            }))
        }
        "USERNOTICE" => {
            let system_text = non_empty_tag(&line.tags, "system-msg").map(str::to_string);
            let raw_text = line.trailing.as_deref().unwrap_or("");
            let (text, is_action) = unwrap_ctcp_action(raw_text);
            if system_text.is_none() && text.is_empty() {
                return None;
            }
            let login = non_empty_tag(&line.tags, "login")
                .or_else(|| line.prefix_nick())
                .unwrap_or_default()
                .to_string();
            let display_name = non_empty_tag(&line.tags, "display-name")
                .map(str::to_string)
                .unwrap_or_else(|| login.clone());
            let id = line.tags.get("id").cloned().unwrap_or_default();
            let color = line.tags.get("color").and_then(|c| parse_hex_color(c));
            let badges = line
                .tags
                .get("badges")
                .map(|b| parse_badges_tag(b))
                .unwrap_or_default();
            let emotes_tag = line.tags.get("emotes").map(String::as_str).unwrap_or("");
            let fragments = if text.is_empty() {
                Vec::new()
            } else {
                split_twitch_emotes(text, emotes_tag)
            };

            Some(ChatEvent::Message(ChatMessage {
                id,
                login,
                display_name,
                color,
                badges,
                fragments,
                is_action,
                reply_to: None,
                system_text,
            }))
        }
        "CLEARCHAT" => match line.trailing.as_deref().filter(|s| !s.is_empty()) {
            Some(login) => Some(ChatEvent::ClearUser {
                login: login.to_string(),
            }),
            None => Some(ChatEvent::ClearAll),
        },
        "CLEARMSG" => {
            let id = non_empty_tag(&line.tags, "target-msg-id")?.to_string();
            Some(ChatEvent::DeleteMessage { id })
        }
        "NOTICE" => {
            let text = line.trailing.as_deref()?.trim();
            if text.is_empty() {
                None
            } else {
                Some(ChatEvent::Notice(text.to_string()))
            }
        }
        _ => None,
    }
}

fn non_empty_tag<'a>(tags: &'a HashMap<String, String>, key: &str) -> Option<&'a str> {
    tags.get(key).map(String::as_str).filter(|v| !v.is_empty())
}

fn unwrap_ctcp_action(text: &str) -> (&str, bool) {
    if let Some(rest) = text.strip_prefix("\x01ACTION ") {
        let stripped = rest.strip_suffix('\x01').unwrap_or(rest);
        (stripped, true)
    } else {
        (text, false)
    }
}

fn parse_hex_color(s: &str) -> Option<[u8; 3]> {
    let hex = s.strip_prefix('#')?;
    if hex.len() != 6 || !hex.is_ascii() {
        return None;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
    Some([r, g, b])
}

fn parse_badges_tag(tag: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for entry in tag.split(',') {
        if let Some((set, version)) = entry.split_once('/')
            && !set.is_empty()
            && !version.is_empty()
        {
            out.push((set.to_string(), version.to_string()));
        }
    }
    out
}

/// Splits `text` using Twitch's `emotes` tag where indices count Unicode code points
/// (`char` indices, 0-based inclusive `start-end`).
///
/// Malformed, out-of-bounds, reversed, or overlapping ranges are ignored without panicking.
pub(crate) fn split_twitch_emotes(text: &str, emotes_tag: &str) -> Vec<Fragment> {
    if text.is_empty() {
        return Vec::new();
    }
    if emotes_tag.is_empty() {
        return vec![Fragment::Text(text.to_string())];
    }

    // Map each char index -> UTF-8 byte offset, plus sentinel text.len() at index char_count.
    let mut char_offsets: Vec<usize> = text.char_indices().map(|(b, _)| b).collect();
    let char_count = char_offsets.len();
    char_offsets.push(text.len());

    let mut spans: Vec<(usize, usize, &str)> = Vec::new();
    for group in emotes_tag.split('/') {
        let Some((id, ranges)) = group.split_once(':') else {
            continue;
        };
        // The id ends up in a URL.
        if id.is_empty()
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            continue;
        }
        for range in ranges.split(',') {
            let Some((start_s, end_s)) = range.split_once('-') else {
                continue;
            };
            let (Ok(start), Ok(end)) = (start_s.parse::<usize>(), end_s.parse::<usize>()) else {
                continue;
            };
            if start <= end && end < char_count {
                spans.push((start, end, id));
            }
        }
    }

    if spans.is_empty() {
        return vec![Fragment::Text(text.to_string())];
    }

    spans.sort_unstable_by_key(|&(start, end, _)| (start, end));

    let mut fragments = Vec::with_capacity(spans.len() * 2 + 1);
    let mut cursor_char = 0usize;

    for (start, end, id) in spans {
        if start < cursor_char {
            // Overlapping range: skip safely.
            continue;
        }
        if start > cursor_char {
            let slice = &text[char_offsets[cursor_char]..char_offsets[start]];
            if !slice.is_empty() {
                fragments.push(Fragment::Text(slice.to_string()));
            }
        }
        let name = &text[char_offsets[start]..char_offsets[end + 1]];
        fragments.push(Fragment::Emote {
            id: id.to_string(),
            name: name.to_string(),
        });
        cursor_char = end + 1;
    }

    if cursor_char < char_count {
        let tail = &text[char_offsets[cursor_char]..];
        if !tail.is_empty() {
            fragments.push(Fragment::Text(tail.to_string()));
        }
    }

    fragments
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unescapes_ircv3_tags() {
        assert_eq!(unescape_tag_value(r"a\:b\sc\\d\re\nf"), "a;b c\\d\re\nf");
        assert_eq!(unescape_tag_value(r"trailing\"), "trailing");
        assert_eq!(unescape_tag_value("plain"), "plain");
    }

    #[test]
    fn parses_privmsg_with_unicode_emoji_before_emote() {
        // '🔥' is 4 UTF-8 bytes (2 UTF-16 code units), 1 Unicode scalar value.
        // Chars: 0='🔥', 1=' ', 2..=6="Kappa", 7=' ', 8='🎉', 9=' ', 10..=14="Kappa"
        let line = "@badge-info=;badges=moderator/1,subscriber/12;color=#1E90FF;\
            display-name=Alice;emotes=25:2-6,10-14;id=msg-1;\
            reply-parent-display-name=Bob :alice!alice@alice.tmi.twitch.tv \
            PRIVMSG #test :🔥 Kappa 🎉 Kappa";
        let parsed = parse_irc_line(line).unwrap();
        let event = irc_to_chat_event(&parsed).unwrap();

        match event {
            ChatEvent::Message(msg) => {
                assert_eq!(msg.id, "msg-1");
                assert_eq!(msg.login, "alice");
                assert_eq!(msg.display_name, "Alice");
                assert_eq!(msg.color, Some([0x1E, 0x90, 0xFF]));
                assert_eq!(
                    msg.badges,
                    vec![
                        ("moderator".into(), "1".into()),
                        ("subscriber".into(), "12".into())
                    ]
                );
                assert_eq!(msg.reply_to.as_deref(), Some("Bob"));
                assert!(!msg.is_action);
                assert_eq!(
                    msg.fragments,
                    vec![
                        Fragment::Text("🔥 ".into()),
                        Fragment::Emote {
                            id: "25".into(),
                            name: "Kappa".into()
                        },
                        Fragment::Text(" 🎉 ".into()),
                        Fragment::Emote {
                            id: "25".into(),
                            name: "Kappa".into()
                        },
                    ]
                );
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn parses_action_privmsg() {
        let line = "@display-name=Bob;emotes=25:6-10 :bob!bob@bob.tmi.twitch.tv \
            PRIVMSG #test :\x01ACTION waves Kappa\x01";
        let parsed = parse_irc_line(line).unwrap();
        let Some(ChatEvent::Message(msg)) = irc_to_chat_event(&parsed) else {
            panic!("expected message");
        };
        assert!(msg.is_action);
        assert_eq!(
            msg.fragments,
            vec![
                Fragment::Text("waves ".into()),
                Fragment::Emote {
                    id: "25".into(),
                    name: "Kappa".into()
                }
            ]
        );
    }

    #[test]
    fn parses_usernotice_clearchat_clearmsg_notice_ping_reconnect() {
        let un = parse_irc_line(
            r"@id=u1;login=charlie;display-name=Charlie;system-msg=Charlie\ssubscribed\sfor\s3\smonths! :tmi.twitch.tv USERNOTICE #test :hype!",
        )
        .unwrap();
        match irc_to_chat_event(&un) {
            Some(ChatEvent::Message(m)) => {
                assert_eq!(
                    m.system_text.as_deref(),
                    Some("Charlie subscribed for 3 months!")
                );
                assert_eq!(m.fragments, vec![Fragment::Text("hype!".into())]);
            }
            other => panic!("unexpected: {other:?}"),
        }

        let cc_all = parse_irc_line(":tmi.twitch.tv CLEARCHAT #test").unwrap();
        assert_eq!(irc_to_chat_event(&cc_all), Some(ChatEvent::ClearAll));

        let cc_user = parse_irc_line(":tmi.twitch.tv CLEARCHAT #test :baduser").unwrap();
        assert_eq!(
            irc_to_chat_event(&cc_user),
            Some(ChatEvent::ClearUser {
                login: "baduser".into()
            })
        );

        let cm = parse_irc_line("@target-msg-id=dead-beef :tmi.twitch.tv CLEARMSG #test :hi")
            .unwrap();
        assert_eq!(
            irc_to_chat_event(&cm),
            Some(ChatEvent::DeleteMessage {
                id: "dead-beef".into()
            })
        );

        let notice = parse_irc_line(":tmi.twitch.tv NOTICE #test :Slow mode enabled").unwrap();
        assert_eq!(
            irc_to_chat_event(&notice),
            Some(ChatEvent::Notice("Slow mode enabled".into()))
        );

        let mut joined = None;
        let ping_action =
            handle_irc_line("PING :tmi.twitch.tv", "justinfan1", &mut joined, &|_| {});
        assert!(matches!(ping_action, LineAction::Pong(ref s) if s == "tmi.twitch.tv"));

        let reconnect_action =
            handle_irc_line(":tmi.twitch.tv RECONNECT", "justinfan1", &mut joined, &|_| {});
        assert!(matches!(reconnect_action, LineAction::Reconnect));
    }

    #[test]
    fn emote_parser_never_panics_on_overlapping_or_invalid_ranges() {
        let frags = split_twitch_emotes(
            "héllo world",
            "1:0-4,2-6/2:99-120/3:5-2/4:bad-range/:1-2/5:0-0",
        );
        // Span 0-0 (id=5) comes first, then 0-4 overlaps (skipped), 2-6 starts at 2 >= 1 so valid!
        assert!(!frags.is_empty());
        // Completely out-of-bounds / garbage emotes tag falls back to plain text.
        assert_eq!(
            split_twitch_emotes("hi 🚀", "99:10-20/x:a-b"),
            vec![Fragment::Text("hi 🚀".into())]
        );
    }

    #[test]
    fn applies_third_party_emotes_preserving_whitespace_and_twitch_emotes() {
        let map: EmoteMap = vec![
            (
                "KEKW".to_string(),
                "https://cdn.7tv.app/emote/1/1x_static.webp".to_string(),
            ),
            (
                "Pog".to_string(),
                "https://cdn.betterttv.net/emote/2/1x.webp".to_string(),
            ),
        ]
        .into_iter()
        .collect();

        let mut msg = ChatMessage {
            id: "1".into(),
            login: "u".into(),
            display_name: "U".into(),
            color: None,
            badges: vec![],
            fragments: vec![
                Fragment::Text("yo KEKW  notKEKW ".into()),
                Fragment::Emote {
                    id: "25".into(),
                    name: "Kappa".into(),
                },
                Fragment::Text(" Pog".into()),
            ],
            is_action: false,
            reply_to: None,
            system_text: None,
        };

        apply_third_party(&mut msg, &map);
        assert_eq!(
            twitch_emote_url("25"),
            "https://static-cdn.jtvnw.net/emoticons/v2/25/default/dark/1.0"
        );
        assert_eq!(
            msg.fragments,
            vec![
                Fragment::Text("yo ".into()),
                Fragment::ImageEmote {
                    name: "KEKW".into(),
                    url: "https://cdn.7tv.app/emote/1/1x_static.webp".into(),
                },
                Fragment::Text("  notKEKW ".into()),
                Fragment::Emote {
                    id: "25".into(),
                    name: "Kappa".into(),
                },
                Fragment::Text(" ".into()),
                Fragment::ImageEmote {
                    name: "Pog".into(),
                    url: "https://cdn.betterttv.net/emote/2/1x.webp".into(),
                },
            ]
        );
    }

    #[test]
    fn line_buffer_joins_split_reads_and_drops_overlong_lines() {
        let mut lines = LineBuffer::default();
        let mut seen = Vec::new();
        let mut long = vec![b'x'; MAX_LINE_BYTES + 100];
        long.extend_from_slice(b"\r\nafter\r\n");
        for chunk in [&b"he"[..], b"llo\r", b"\n\r\nsecond\n", &long, b"tail"] {
            let _ = lines.push(chunk, |line| {
                seen.push(line.to_string());
                ControlFlow::<()>::Continue(())
            });
        }
        assert_eq!(seen, ["hello", "second", "after"]);
    }

    #[test]
    fn connected_is_emitted_once() {
        let events = Mutex::new(Vec::new());
        let emit = |e| events.lock().unwrap().push(e);
        let mut joined = None;
        for line in [
            ":justinfan1!justinfan1@justinfan1.tmi.twitch.tv JOIN #test",
            "@room-id=1 :tmi.twitch.tv ROOMSTATE #test",
        ] {
            handle_irc_line(line, "justinfan1", &mut joined, &emit);
        }
        assert_eq!(*events.lock().unwrap(), [ChatEvent::Connected]);
    }

    /// Waits for the chat thread to end, which drops the sink and its token.
    fn assert_thread_ends(token: &Arc<()>) {
        let start = Instant::now();
        while Arc::strong_count(token) > 1 {
            assert!(start.elapsed() < Duration::from_secs(1), "thread still alive");
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn connect_with_token(host: &str, port: u16) -> (ChatConnection, Arc<()>) {
        let token = Arc::new(());
        let held = Arc::clone(&token);
        let sink = Box::new(move |_| {
            let _ = &held;
        });
        (
            ChatConnection::connect_to(host, port, "testchan", sink),
            token,
        )
    }

    fn assert_drop_is_quick(conn: ChatConnection) {
        let start = Instant::now();
        drop(conn);
        assert!(
            start.elapsed() < Duration::from_millis(50),
            "Drop took {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn reconnect_is_quick_only_after_a_stable_session() {
        let end = |server_asked, stable| SessionEnd {
            server_asked,
            stable,
        };
        let mut attempt = 0;
        // RECONNECT over and over without a stable session backs off.
        let delays: Vec<u64> = (0..5)
            .map(|_| reconnect_delay_ms(&end(true, false), &mut attempt))
            .collect();
        assert_eq!(attempt, 5);
        assert!(delays[4] >= 24_000, "{delays:?}");
        assert_eq!(reconnect_delay_ms(&end(true, true), &mut attempt), 1000);
        assert_eq!(attempt, 0);
    }

    #[test]
    fn an_abandoned_attempt_cannot_replace_the_socket() {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = server.local_addr().unwrap();
        let ctrl = ChatControl::new();

        let old = ctrl.begin_attempt();
        ctrl.cancel_attempt(old);
        let new = ctrl.begin_attempt();
        let live = TcpStream::connect(addr).unwrap();
        let live_port = live.local_addr().unwrap().port();
        assert!(ctrl.set_socket(new, live));

        assert!(!ctrl.set_socket(old, TcpStream::connect(addr).unwrap()));
        ctrl.cancel_attempt(old);
        let slot = ctrl.slot();
        let kept = slot.socket.as_ref().unwrap().local_addr().unwrap();
        assert_eq!(kept.port(), live_port);
    }

    #[test]
    fn connecting_stops_at_the_deadline() {
        let ctrl = ChatControl::new();
        let attempt = ctrl.begin_attempt();
        let past = Instant::now();
        assert!(connect_blocking("127.0.0.1", 1, &ctrl, attempt, past).is_none());
    }

    #[test]
    fn drop_while_connecting_returns_immediately() {
        // TEST-NET-2: the TCP connect hangs until its timeout.
        let (conn, token) = connect_with_token("198.51.100.1", 6697);
        thread::sleep(Duration::from_millis(100));
        assert_drop_is_quick(conn);
        assert_thread_ends(&token);
    }

    #[test]
    fn drop_during_tls_handshake_closes_thread_and_socket() {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = server.local_addr().unwrap().port();
        let (conn, token) = connect_with_token("127.0.0.1", port);
        // Accept, read the ClientHello and never answer.
        let (mut peer, _) = server.accept().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut buf = [0u8; 4096];
        assert!(peer.read(&mut buf).unwrap() > 0);

        assert_drop_is_quick(conn);
        assert_thread_ends(&token);
        let start = Instant::now();
        while matches!(peer.read(&mut buf), Ok(n) if n > 0) {}
        assert!(start.elapsed() < Duration::from_secs(1), "socket left open");
    }
}
