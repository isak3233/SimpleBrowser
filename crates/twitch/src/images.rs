//! Bounded image loader: fetch from known CDNs, decode, downscale, LRU cache.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Cursor;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use ureq::http::header::LOCATION;
use zune_jpeg::zune_core::bytestream::ZCursor;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;

use crate::http::{self, redirect_target};

/// Hosts images may be fetched from, redirects included.
const ALLOWED_HOSTS: &[&str] = &[
    "static-cdn.jtvnw.net",
    "cdn.7tv.app",
    "cdn.betterttv.net",
    "cdn.frankerfacez.com",
    "cdn2.frankerfacez.com",
];

const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;
/// Checked before any pixel buffer is allocated.
const MAX_DIMENSION: u32 = 2048;
const DECODER_MEMORY_LIMIT: usize = 32 * 1024 * 1024;
const MAX_REDIRECTS: usize = 3;

/// Longer or heavier animations are thinned out to fit.
const MAX_ANIM_FRAMES: usize = 120;
const MAX_ANIM_BYTES: usize = 1_500_000;
/// Bound the decode work for one image; beyond these only frame 0 is shown.
const MAX_SOURCE_FRAMES: usize = 1000;
const MAX_SOURCE_PIXELS: u64 = 400_000_000;
const MIN_FRAME_DELAY_MS: u16 = 20;
const DEFAULT_FRAME_DELAY_MS: u16 = 100;
const MAX_FRAME_DELAY_MS: u16 = 2000;

const MAX_WORKERS: usize = 3;
/// Reserved, not committed; the decoders keep their buffers on the heap.
const WORKER_STACK_SIZE: usize = 512 * 1024;
const WORKER_IDLE: Duration = Duration::from_secs(10);
const MAX_QUEUE: usize = 512;

const MAX_FAILED: usize = 1024;
/// A broken or refused image is not retried for a long time, a network hiccup soon.
const RETRY_BAD: Duration = Duration::from_secs(10 * 60);
const RETRY_NETWORK: Duration = Duration::from_secs(30);
/// Keeps the answer to the sink's call from queueing a dropped image again at once.
const RETRY_DROPPED: Duration = Duration::from_secs(5);

/// A decoded image: straight (not premultiplied) alpha, 4 bytes per pixel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rgba {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

/// A decoded multi-frame animation: straight RGBA frames with per-frame delays in milliseconds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnimatedRgba {
    pub frames: Vec<Rgba>,
    pub delays_ms: Vec<u16>,
}

impl AnimatedRgba {
    /// Total decoded RGBA byte length across all frames.
    pub fn byte_len(&self) -> usize {
        self.frames.iter().map(|f| f.data.len()).sum()
    }

    /// Number of frames in this animation.
    pub fn frame_count(&self) -> usize {
        self.frames.len()
    }
}

/// A decoded image ready for caching and rendering: either static or animated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodedImage {
    Static(Arc<Rgba>),
    Animated(Arc<AnimatedRgba>),
}

impl DecodedImage {
    /// Returns frame 0 (or the sole frame for static images).
    pub fn first_frame(&self) -> Arc<Rgba> {
        match self {
            Self::Static(frame) => Arc::clone(frame),
            Self::Animated(anim) => Arc::new(anim.frames.first().cloned().unwrap_or(Rgba {
                width: 0,
                height: 0,
                data: Vec::new(),
            })),
        }
    }

    /// Total decoded RGBA byte length stored in this image.
    pub fn byte_len(&self) -> usize {
        match self {
            Self::Static(frame) => frame.data.len(),
            Self::Animated(anim) => anim.byte_len(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Failure {
    Network,
    Bad,
}

/// Result of checking the image cache without blocking on I/O.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageLookup {
    Ready(DecodedImage),
    Pending,
    Failed,
}

/// How a decoded image is fitted into the requested physical pixel size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ResizeMode {
    /// Scale down to fit within `max_w x max_h`, keeping aspect ratio; never scales up.
    Fit,
    /// Center-crop to `max_w : max_h` and scale to exact `max_w x max_h`.
    Cover,
    /// Center-crop square, scale to exact `max_w x max_h`, and apply an anti-aliased circular mask.
    Circle,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Key {
    url: Arc<str>,
    max_w: u32,
    max_h: u32,
    mode: ResizeMode,
}

struct Cached {
    image: DecodedImage,
    used: u64,
}

#[derive(Default)]
struct State {
    cache: HashMap<Key, Cached>,
    /// Sum of [`cost`] over `cache`.
    bytes: usize,
    tick: u64,
    /// Negative cache: not to be retried before the instant.
    failed: HashMap<Key, Instant>,
    /// Queued or being loaded.
    pending: HashSet<Key>,
    queue: VecDeque<Key>,
    /// Pushed out of a full queue, to be reported to the sink by a worker.
    dropped: VecDeque<Arc<str>>,
    workers: usize,
    idle_workers: usize,
    /// Bumped by `clear` so that loads in flight are discarded.
    generation: u64,
    closed: bool,
}

type Fetch = Box<dyn Fn(&str) -> Result<Vec<u8>, Failure> + Send + Sync>;

struct Shared {
    state: Mutex<State>,
    wake: Condvar,
    max_bytes: usize,
    idle: Duration,
    /// [`WORKER_STACK_SIZE`], except in tests that need spawning to fail.
    stack_size: usize,
    /// Enforces `ALLOWED_HOSTS` before queueing in production loaders.
    check_host: bool,
    fetch: Fetch,
    sink: Box<dyn Fn(String) + Send + Sync>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        // Nothing that can panic runs under the lock.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Loads images in the background and caches them, at most `max_bytes` in total.
///
/// Up to three worker threads, which exit after ten seconds without work.
pub struct ImageLoader {
    shared: Arc<Shared>,
}

impl ImageLoader {
    /// `sink(url)` is called on a worker thread when a requested image has been
    /// loaded or has failed; call [`request`](Self::request) again to tell which.
    pub fn new(max_bytes: usize, sink: Box<dyn Fn(String) + Send + Sync>) -> Self {
        Self::with_options(max_bytes, sink, Box::new(fetch_image), WORKER_IDLE, true)
    }

    #[cfg(test)]
    fn with_fetch(
        max_bytes: usize,
        sink: Box<dyn Fn(String) + Send + Sync>,
        fetch: Fetch,
        idle: Duration,
    ) -> Self {
        Self::with_options(max_bytes, sink, fetch, idle, false)
    }

    fn with_options(
        max_bytes: usize,
        sink: Box<dyn Fn(String) + Send + Sync>,
        fetch: Fetch,
        idle: Duration,
        check_host: bool,
    ) -> Self {
        Self {
            shared: Arc::new(Shared {
                state: Mutex::new(State::default()),
                wake: Condvar::new(),
                max_bytes,
                idle,
                stack_size: WORKER_STACK_SIZE,
                check_host,
                fetch,
                sink,
            }),
        }
    }

    /// Returns the decoded static or animated image if it is cached. Otherwise returns
    /// `None` and, unless it recently failed, loads it in the background. Each frame is
    /// scaled down to fit within `max_w` x `max_h`, keeping its aspect ratio; it is
    /// never scaled up.
    ///
    /// Never blocks on I/O.
    pub fn get_decoded(&self, url: &str, max_w: u32, max_h: u32) -> Option<DecodedImage> {
        self.get_decoded_with_mode(url, max_w, max_h, ResizeMode::Fit)
    }

    /// Like [`get_decoded`](Self::get_decoded), with an explicit [`ResizeMode`].
    pub fn get_decoded_with_mode(
        &self,
        url: &str,
        max_w: u32,
        max_h: u32,
        mode: ResizeMode,
    ) -> Option<DecodedImage> {
        match self.lookup_decoded_with_mode(url, max_w, max_h, mode) {
            ImageLookup::Ready(img) => Some(img),
            ImageLookup::Pending | ImageLookup::Failed => None,
        }
    }

    /// Checks whether an image is cached, currently loading, or recently failed.
    /// Queues a background fetch on a cache miss when allowed. Never blocks on I/O.
    pub fn lookup_decoded_with_mode(
        &self,
        url: &str,
        max_w: u32,
        max_h: u32,
        mode: ResizeMode,
    ) -> ImageLookup {
        if self.shared.check_host && !is_allowed_image_url(url) {
            return ImageLookup::Failed;
        }
        let key = Key {
            url: url.into(),
            max_w: max_w.clamp(1, MAX_DIMENSION),
            max_h: max_h.clamp(1, MAX_DIMENSION),
            mode,
        };
        let mut guard = self.shared.lock();
        let state = &mut *guard;

        if let Some(entry) = state.cache.get_mut(&key) {
            state.tick += 1;
            entry.used = state.tick;
            return ImageLookup::Ready(entry.image.clone());
        }
        if state.pending.contains(&key) {
            return ImageLookup::Pending;
        }
        if let Some(until) = state.failed.get(&key) {
            if Instant::now() < *until {
                return ImageLookup::Failed;
            }
            state.failed.remove(&key);
        }

        // The oldest request is the least likely to still be on screen.
        if state.queue.len() >= MAX_QUEUE
            && let Some(dropped) = state.queue.pop_front()
        {
            state.pending.remove(&dropped);
            state.dropped.push_back(Arc::clone(&dropped.url));
            remember_failure(state, dropped, RETRY_DROPPED);
        }
        state.pending.insert(key.clone());
        state.queue.push_back(key);

        if state.queue.len() > state.idle_workers && state.workers < MAX_WORKERS {
            let shared = Arc::clone(&self.shared);
            let spawned = thread::Builder::new()
                .name("sb-twitch-img".to_string())
                .stack_size(self.shared.stack_size)
                .spawn(move || worker(&shared));
            if spawned.is_ok() {
                state.workers += 1;
            } else if state.workers == 0
                && let Some(key) = state.queue.pop_back()
            {
                // Nobody would ever load it.
                state.pending.remove(&key);
                remember_failure(state, key, RETRY_NETWORK);
                return ImageLookup::Failed;
            }
        }
        self.shared.wake.notify_one();
        ImageLookup::Pending
    }

    /// Returns frame 0 if the image is cached. Otherwise queues background loading and
    /// returns `None`.
    pub fn get(&self, url: &str, max_w: u32, max_h: u32) -> Option<Arc<Rgba>> {
        self.get_decoded(url, max_w, max_h)
            .map(|decoded| decoded.first_frame())
    }

    /// Backwards-compatible alias for [`get`](Self::get).
    pub fn request(&self, url: &str, max_w: u32, max_h: u32) -> Option<Arc<Rgba>> {
        self.get(url, max_w, max_h)
    }

    /// Frees all cached images and forgets queued and failed requests.
    pub fn clear(&self) {
        let mut state = self.shared.lock();
        state.cache = HashMap::new();
        state.failed = HashMap::new();
        state.pending = HashSet::new();
        state.queue = VecDeque::new();
        state.dropped = VecDeque::new();
        state.bytes = 0;
        state.generation += 1;
    }
}

impl Drop for ImageLoader {
    fn drop(&mut self) {
        self.clear();
        self.shared.lock().closed = true;
        self.shared.wake.notify_all();
    }
}

fn worker(shared: &Shared) {
    let mut state = shared.lock();
    loop {
        if state.closed {
            break;
        }
        if let Some(url) = state.dropped.pop_front() {
            drop(state);
            let _ = catch_unwind(AssertUnwindSafe(|| (shared.sink)(url.to_string())));
            state = shared.lock();
            continue;
        }
        let Some(key) = state.queue.pop_front() else {
            state.idle_workers += 1;
            let (guard, result) = shared
                .wake
                .wait_timeout_while(state, shared.idle, |s| s.queue.is_empty() && !s.closed)
                .unwrap_or_else(|e| e.into_inner());
            state = guard;
            state.idle_workers -= 1;
            if result.timed_out() && state.queue.is_empty() {
                break;
            }
            continue;
        };
        let generation = state.generation;
        drop(state);

        // A decoder bug on hostile input must not take the worker down.
        let result = catch_unwind(AssertUnwindSafe(|| {
            let bytes = (shared.fetch)(&key.url)?;
            decode_image(&bytes, key.max_w, key.max_h, key.mode).ok_or(Failure::Bad)
        }))
        .unwrap_or(Err(Failure::Bad));

        state = shared.lock();
        if generation != state.generation {
            continue;
        }
        state.pending.remove(&key);
        let url = key.url.to_string();
        match result {
            Ok(image) if cost(&key, &image) <= shared.max_bytes => {
                insert(&mut state, key, image, shared.max_bytes);
            }
            // Caching it would break the cap, and not remembering it would make the
            // caller load it again and again.
            Ok(_) => remember_failure(&mut state, key, RETRY_BAD),
            Err(Failure::Bad) => remember_failure(&mut state, key, RETRY_BAD),
            Err(Failure::Network) => remember_failure(&mut state, key, RETRY_NETWORK),
        }
        drop(state);
        let _ = catch_unwind(AssertUnwindSafe(|| (shared.sink)(url)));
        state = shared.lock();
    }
    state.workers -= 1;
}

fn cost(key: &Key, image: &DecodedImage) -> usize {
    let extra = match image {
        DecodedImage::Static(_) => 0,
        DecodedImage::Animated(anim) => anim.delays_ms.len() * std::mem::size_of::<u16>(),
    };
    image.byte_len() + extra + key.url.len() + 128
}

fn insert(state: &mut State, key: Key, image: DecodedImage, max_bytes: usize) {
    let added = cost(&key, &image);
    while state.bytes + added > max_bytes {
        let Some(oldest) = state
            .cache
            .iter()
            .min_by_key(|(_, entry)| entry.used)
            .map(|(key, _)| key.clone())
        else {
            break;
        };
        if let Some(entry) = state.cache.remove(&oldest) {
            state.bytes -= cost(&oldest, &entry.image);
        }
    }
    state.tick += 1;
    state.bytes += added;
    let entry = Cached {
        image,
        used: state.tick,
    };
    state.cache.insert(key, entry);
}

fn remember_failure(state: &mut State, key: Key, retry_after: Duration) {
    let now = Instant::now();
    if state.failed.len() >= MAX_FAILED {
        state.failed.retain(|_, until| *until > now);
        if state.failed.len() >= MAX_FAILED {
            state.failed.clear();
        }
    }
    state.failed.insert(key, now + retry_after);
}

// --- Fetching ---

fn is_allowed_image_url(url: &str) -> bool {
    if !url.bytes().all(|b| b.is_ascii_graphic() && b != b'\\') {
        return false;
    }
    let Some(host) = http::https_host(url) else {
        return false;
    };
    ALLOWED_HOSTS
        .iter()
        .any(|allowed| host.eq_ignore_ascii_case(allowed))
}

fn fetch_image(url: &str) -> Result<Vec<u8>, Failure> {
    let mut url = url.to_string();
    for _ in 0..=MAX_REDIRECTS {
        if !is_allowed_image_url(&url) {
            return Err(Failure::Bad);
        }
        // The agent follows no redirects: every hop is checked here.
        let response = http::agent()
            .get(&url)
            .call()
            .map_err(|_| Failure::Network)?;
        match response.status().as_u16() {
            200 => {
                return http::read_limited_body(response.into_body(), MAX_BODY_BYTES).map_err(|e| {
                    match e {
                        crate::TwitchError::Network(_) => Failure::Network,
                        _ => Failure::Bad,
                    }
                });
            }
            301 | 302 | 303 | 307 | 308 => {
                url = response
                    .headers()
                    .get(LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|location| redirect_target(&url, location))
                    .ok_or(Failure::Bad)?;
            }
            429 | 500..=599 => return Err(Failure::Network),
            _ => return Err(Failure::Bad),
        }
    }
    Err(Failure::Bad)
}

// --- Decoding ---

fn dimensions_ok(width: u32, height: u32) -> bool {
    (1..=MAX_DIMENSION).contains(&width) && (1..=MAX_DIMENSION).contains(&height)
}

fn verify_rgba_len(image: &Rgba) -> Option<()> {
    let expected = (image.width as usize)
        .checked_mul(image.height as usize)?
        .checked_mul(4)?;
    (image.data.len() == expected).then_some(())
}

fn normalize_delay_ms(delay_ms: u32) -> u16 {
    if delay_ms < u32::from(MIN_FRAME_DELAY_MS) {
        DEFAULT_FRAME_DELAY_MS
    } else {
        delay_ms.min(u32::from(MAX_FRAME_DELAY_MS)) as u16
    }
}

fn finalize_animation(frames: Vec<Rgba>, delays_ms: Vec<u16>) -> Option<DecodedImage> {
    if frames.is_empty() {
        return None;
    }
    if frames.len() == 1 {
        return Some(DecodedImage::Static(Arc::new(frames.into_iter().next()?)));
    }
    Some(DecodedImage::Animated(Arc::new(AnimatedRgba {
        frames,
        delays_ms,
    })))
}

/// Collects the frames of an animation, keeping every `stride`th one so that it
/// fits the caps. Dropped frames lend their delay to the kept one before them,
/// which preserves the loop time.
struct FrameSink {
    frames: Vec<Rgba>,
    delays_ms: Vec<u16>,
    bytes: usize,
    stride: usize,
    /// Source frames pushed so far.
    seen: usize,
}

impl FrameSink {
    fn new() -> Self {
        Self {
            frames: Vec::new(),
            delays_ms: Vec::new(),
            bytes: 0,
            stride: 1,
            seen: 0,
        }
    }

    /// Takes the next source frame, calling `scale` only if it may be kept.
    /// `false` means not even two frames fit, so the image has to be static.
    fn push(&mut self, delay_ms: u16, scale: impl FnOnce() -> Rgba) -> bool {
        let index = self.seen;
        self.seen += 1;
        if !index.is_multiple_of(self.stride) {
            self.extend_last(delay_ms);
            return true;
        }
        let frame = scale();
        while !self.frames.is_empty()
            && (self.frames.len() >= MAX_ANIM_FRAMES
                || self.bytes.saturating_add(frame.data.len()) > MAX_ANIM_BYTES)
        {
            if self.frames.len() == 1 {
                return false;
            }
            self.halve();
            if !index.is_multiple_of(self.stride) {
                self.extend_last(delay_ms);
                return true;
            }
        }
        self.bytes += frame.data.len();
        self.frames.push(frame);
        self.delays_ms.push(delay_ms);
        true
    }

    fn extend_last(&mut self, delay_ms: u16) {
        if let Some(last) = self.delays_ms.last_mut() {
            *last = last.saturating_add(delay_ms);
        }
    }

    /// Drops every other kept frame.
    fn halve(&mut self) {
        let mut index = 0;
        self.frames.retain(|_| {
            index += 1;
            index % 2 == 1
        });
        self.delays_ms = self
            .delays_ms
            .chunks(2)
            .map(|pair| pair.iter().fold(0, |sum: u16, &d| sum.saturating_add(d)))
            .collect();
        self.bytes = self.frames.iter().map(|f| f.data.len()).sum();
        self.stride *= 2;
    }

    fn into_static(self) -> Option<DecodedImage> {
        let first = self.frames.into_iter().next()?;
        Some(DecodedImage::Static(Arc::new(first)))
    }

    fn finish(self) -> Option<DecodedImage> {
        finalize_animation(self.frames, self.delays_ms)
    }
}

/// Decodes PNG, JPEG, WebP (static or animated), or GIF (static or animated),
/// scaling each stored frame according to `mode` and `max_w` x `max_h`.
fn decode_image(bytes: &[u8], max_w: u32, max_h: u32, mode: ResizeMode) -> Option<DecodedImage> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        let image = decode_png(bytes)?;
        verify_rgba_len(&image)?;
        return Some(DecodedImage::Static(Arc::new(resize_rgba(
            image, max_w, max_h, mode,
        ))));
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        let image = decode_jpeg(bytes)?;
        verify_rgba_len(&image)?;
        return Some(DecodedImage::Static(Arc::new(resize_rgba(
            image, max_w, max_h, mode,
        ))));
    }
    if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        return decode_webp_image(bytes, max_w, max_h, mode);
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return decode_gif_image(bytes, max_w, max_h, mode);
    }
    None
}

#[cfg(test)]
/// PNG, JPEG, WebP, or GIF to RGBA. Animations give their first frame unscaled.
fn decode(bytes: &[u8]) -> Option<Rgba> {
    decode_image(bytes, MAX_DIMENSION, MAX_DIMENSION, ResizeMode::Fit)
        .map(|d| (*d.first_frame()).clone())
}

fn decode_png(bytes: &[u8]) -> Option<Rgba> {
    use png::{ColorType, Transformations};

    let limits = png::Limits {
        bytes: DECODER_MEMORY_LIMIT,
    };
    let mut decoder = png::Decoder::new_with_limits(Cursor::new(bytes), limits);
    let header = decoder.read_header_info().ok()?;
    if !dimensions_ok(header.width, header.height) {
        return None;
    }
    decoder.set_transformations(
        Transformations::EXPAND | Transformations::STRIP_16 | Transformations::ALPHA,
    );
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size()?];
    let frame = reader.next_frame(&mut buf).ok()?;
    buf.truncate(frame.buffer_size());

    let data = match frame.color_type {
        ColorType::Rgba => buf,
        ColorType::Rgb => buf
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|p| [p[0], p[1], p[2], 255])
            .collect(),
        ColorType::GrayscaleAlpha => buf
            .as_chunks::<2>()
            .0
            .iter()
            .flat_map(|p| [p[0], p[0], p[0], p[1]])
            .collect(),
        ColorType::Grayscale => buf.iter().flat_map(|&v| [v, v, v, 255]).collect(),
        ColorType::Indexed => return None,
    };
    Some(Rgba {
        width: frame.width,
        height: frame.height,
        data,
    })
}

fn decode_jpeg(bytes: &[u8]) -> Option<Rgba> {
    let options = DecoderOptions::default()
        .set_max_width(MAX_DIMENSION as usize)
        .set_max_height(MAX_DIMENSION as usize)
        .jpeg_set_out_colorspace(ColorSpace::RGBA);
    let mut decoder = zune_jpeg::JpegDecoder::new_with_options(ZCursor::new(bytes), options);
    decoder.decode_headers().ok()?;
    let (width, height) = decoder.output_dimensions()?;
    let (width, height) = (u32::try_from(width).ok()?, u32::try_from(height).ok()?);
    if !dimensions_ok(width, height) {
        return None;
    }
    let data = decoder.decode().ok()?;
    Some(Rgba {
        width,
        height,
        data,
    })
}

/// Splits off a RIFF chunk header: kind, declared size and everything after it.
fn split_chunk(data: &[u8]) -> Option<(&[u8], usize, &[u8])> {
    let (header, payload) = data.split_first_chunk::<8>()?;
    let size = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as usize;
    Some((&data[..4], size, payload))
}

/// What follows a chunk of `size` bytes, which is padded to an even length.
fn after_chunk(payload: &[u8], size: usize) -> &[u8] {
    payload
        .get(size.saturating_add(size & 1)..)
        .unwrap_or_default()
}

fn vp8_header_ok(chunk: &[u8]) -> bool {
    chunk.get(6..10).is_some_and(|d| {
        let width = u16::from_le_bytes([d[0], d[1]]) & 0x3FFF;
        let height = u16::from_le_bytes([d[2], d[3]]) & 0x3FFF;
        dimensions_ok(width.into(), height.into())
    })
}

fn vp8l_header_ok(chunk: &[u8]) -> bool {
    chunk.get(1..5).is_some_and(|d| {
        let bits = u32::from_le_bytes([d[0], d[1], d[2], d[3]]);
        dimensions_ok((bits & 0x3FFF) + 1, ((bits >> 14) & 0x3FFF) + 1)
    })
}

/// An animation frame: a 16 byte header, then exactly `VP8L`, `VP8 ` or `ALPH`
/// directly followed by `VP8 `.
///
/// `image-webp` decodes whatever follows `ALPH` as VP8, regardless of its name.
fn anmf_ok(frame: &[u8]) -> bool {
    let Some((mut kind, mut size, mut payload)) = frame.get(16..).and_then(split_chunk) else {
        return false;
    };
    if kind == b"ALPH" {
        if payload.len() < size {
            return false;
        }
        let Some(next) = split_chunk(after_chunk(payload, size)) else {
            return false;
        };
        (kind, size, payload) = next;
        if kind != b"VP8 " {
            return false;
        }
    }
    let Some(body) = payload.get(..size) else {
        return false;
    };
    let header_ok = match kind {
        b"VP8 " => vp8_header_ok(body),
        b"VP8L" => vp8l_header_ok(body),
        _ => false,
    };
    header_ok && after_chunk(payload, size).is_empty()
}

/// Checks the size in every bitstream header of a WebP file.
///
/// `image-webp` allocates from these before comparing them with the size of the
/// image, so a small canvas can hide a 16383 x 16383 frame. Also rejects a `VP8X`
/// animation flag with no `ANMF` chunks so `WebPDecoder::new` cannot panic.
fn webp_frames_ok(mut chunks: &[u8]) -> bool {
    let mut vp8x_animated = false;
    let mut has_anmf = false;
    while let Some((kind, size, payload)) = split_chunk(chunks) {
        let body = &payload[..size.min(payload.len())];
        let ok = match kind {
            b"VP8 " => vp8_header_ok(body),
            b"VP8L" => vp8l_header_ok(body),
            b"VP8X" => {
                if body.len() == size && !body.is_empty() && (body[0] & 0x02) != 0 {
                    vp8x_animated = true;
                }
                true
            }
            b"ANMF" => {
                has_anmf = true;
                body.len() == size && anmf_ok(body)
            }
            b"ALPH" => split_chunk(after_chunk(payload, size))
                .is_some_and(|(next, ..)| next == b"VP8 "),
            _ => true,
        };
        if !ok {
            return false;
        }
        chunks = after_chunk(payload, size);
    }
    !vp8x_animated || has_anmf
}

fn rgb_into_rgba(rgb: &[u8], out: &mut [u8]) {
    for (src, dst) in rgb
        .as_chunks::<3>()
        .0
        .iter()
        .zip(out.as_chunks_mut::<4>().0.iter_mut())
    {
        dst[0] = src[0];
        dst[1] = src[1];
        dst[2] = src[2];
        dst[3] = 255;
    }
}

fn webp_buf_to_rgba(width: u32, height: u32, has_alpha: bool, buf: Vec<u8>) -> Option<Rgba> {
    let rgba_len = (width as usize).checked_mul(height as usize)?.checked_mul(4)?;
    let data = if has_alpha {
        if buf.len() != rgba_len {
            return None;
        }
        buf
    } else {
        let rgb_len = (width as usize).checked_mul(height as usize)?.checked_mul(3)?;
        if buf.len() != rgb_len {
            return None;
        }
        let mut out = vec![0u8; rgba_len];
        rgb_into_rgba(&buf, &mut out);
        out
    };
    Some(Rgba {
        width,
        height,
        data,
    })
}

fn decode_webp_image(
    bytes: &[u8],
    max_w: u32,
    max_h: u32,
    mode: ResizeMode,
) -> Option<DecodedImage> {
    if !webp_frames_ok(bytes.get(12..)?) {
        return None;
    }
    let mut decoder = image_webp::WebPDecoder::new(Cursor::new(bytes)).ok()?;
    decoder.set_memory_limit(DECODER_MEMORY_LIMIT);
    let (width, height) = decoder.dimensions();
    if !dimensions_ok(width, height) {
        return None;
    }
    let has_alpha = decoder.has_alpha();
    let buf_size = decoder.output_buffer_size()?;
    if buf_size > DECODER_MEMORY_LIMIT {
        return None;
    }
    let mut buf = vec![0; buf_size];

    let num_frames = decoder.num_frames() as usize;
    let source_pixels = (u64::from(width) * u64::from(height)).checked_mul(num_frames as u64);
    if !decoder.is_animated()
        || num_frames <= 1
        || num_frames > MAX_SOURCE_FRAMES
        || source_pixels.is_none_or(|pixels| pixels > MAX_SOURCE_PIXELS)
    {
        decoder.read_image(&mut buf).ok()?;
        let rgba = webp_buf_to_rgba(width, height, has_alpha, buf)?;
        return Some(DecodedImage::Static(Arc::new(resize_rgba(
            rgba, max_w, max_h, mode,
        ))));
    }

    let rgba_len = (width as usize).checked_mul(height as usize)?.checked_mul(4)?;
    let mut rgba_scratch = if has_alpha {
        Vec::new()
    } else {
        vec![0u8; rgba_len]
    };

    let mut sink = FrameSink::new();
    for _ in 0..num_frames {
        let delay = decoder.read_frame(&mut buf).ok()?;
        let expected = if has_alpha {
            rgba_len
        } else {
            (width as usize) * (height as usize) * 3
        };
        if buf.len() != expected {
            return None;
        }
        let fits = sink.push(normalize_delay_ms(delay), || {
            let rgba = if has_alpha {
                &buf
            } else {
                rgb_into_rgba(&buf, &mut rgba_scratch);
                &rgba_scratch
            };
            resize_rgba_ref(width, height, rgba, max_w, max_h, mode)
        });
        if !fits {
            return sink.into_static();
        }
    }

    sink.finish()
}

#[derive(Clone, Copy)]
struct FrameRect {
    left: u32,
    top: u32,
    width: u32,
    height: u32,
}

fn apply_gif_disposal(
    canvas: &mut [u8],
    prev_canvas: Option<&[u8]>,
    canvas_w: u32,
    canvas_h: u32,
    method: gif::DisposalMethod,
    rect: FrameRect,
) {
    match method {
        gif::DisposalMethod::Any | gif::DisposalMethod::Keep => {}
        gif::DisposalMethod::Background => {
            let x_end = rect.left.saturating_add(rect.width).min(canvas_w);
            let y_end = rect.top.saturating_add(rect.height).min(canvas_h);
            if rect.left >= x_end || rect.top >= y_end {
                return;
            }
            for y in rect.top..y_end {
                let row_start = ((y * canvas_w + rect.left) as usize) * 4;
                let row_end = ((y * canvas_w + x_end) as usize) * 4;
                canvas[row_start..row_end].fill(0);
            }
        }
        gif::DisposalMethod::Previous => {
            if let Some(prev) = prev_canvas
                && prev.len() == canvas.len()
            {
                canvas.copy_from_slice(prev);
            }
        }
    }
}

fn blit_gif_frame(
    canvas: &mut [u8],
    canvas_w: u32,
    canvas_h: u32,
    frame: &[u8],
    rect: FrameRect,
) {
    let x_end = rect.left.saturating_add(rect.width).min(canvas_w);
    let y_end = rect.top.saturating_add(rect.height).min(canvas_h);
    if rect.left >= x_end || rect.top >= y_end {
        return;
    }
    let copy_w = (x_end - rect.left) as usize;
    for dy in 0..(y_end - rect.top) {
        let sy = dy as usize;
        let cy = (rect.top + dy) as usize;
        let src_row_start = sy * (rect.width as usize) * 4;
        let dst_row_start = (cy * (canvas_w as usize) + rect.left as usize) * 4;
        for dx in 0..copy_w {
            let si = src_row_start + dx * 4;
            let di = dst_row_start + dx * 4;
            let px = &frame[si..si + 4];
            if px[3] != 0 {
                canvas[di..di + 4].copy_from_slice(px);
            }
        }
    }
}

fn decode_gif_image(
    bytes: &[u8],
    max_w: u32,
    max_h: u32,
    mode: ResizeMode,
) -> Option<DecodedImage> {
    let mut options = gif::DecodeOptions::new();
    options.set_color_output(gif::ColorOutput::RGBA);
    options.set_memory_limit(gif::MemoryLimit::Bytes(
        std::num::NonZeroU64::new(DECODER_MEMORY_LIMIT as u64)?,
    ));
    let mut decoder = options.read_info(Cursor::new(bytes)).ok()?;
    let width = u32::from(decoder.width());
    let height = u32::from(decoder.height());
    if !dimensions_ok(width, height) {
        return None;
    }

    let canvas_len = (width as usize).checked_mul(height as usize)?.checked_mul(4)?;
    if canvas_len > DECODER_MEMORY_LIMIT {
        return None;
    }
    let mut canvas = vec![0u8; canvas_len];
    let mut prev_canvas: Option<Vec<u8>> = None;
    let mut frame_buf = Vec::new();
    let mut sink = FrameSink::new();
    let mut source_pixels = 0u64;
    let mut prev_dispose: Option<(gif::DisposalMethod, FrameRect)> = None;

    while let Some(info) = decoder.next_frame_info().ok()? {
        let rect = FrameRect {
            left: u32::from(info.left),
            top: u32::from(info.top),
            width: u32::from(info.width),
            height: u32::from(info.height),
        };
        if !dimensions_ok(rect.width, rect.height) {
            return None;
        }
        let delay = info.delay;
        let dispose = info.dispose;

        // A frame may be larger than the canvas, and decoding it costs its own size.
        let pixels = (u64::from(width) * u64::from(height))
            .max(u64::from(rect.width) * u64::from(rect.height));
        source_pixels = source_pixels.saturating_add(pixels);
        if sink.seen >= MAX_SOURCE_FRAMES || source_pixels > MAX_SOURCE_PIXELS {
            return sink.into_static();
        }

        let buf_size = decoder.buffer_size();
        if buf_size > DECODER_MEMORY_LIMIT
            || buf_size != (rect.width as usize) * (rect.height as usize) * 4
        {
            return None;
        }
        frame_buf.resize(buf_size, 0);
        decoder.read_into_buffer(&mut frame_buf).ok()?;

        if let Some((method, prev_rect)) = prev_dispose {
            apply_gif_disposal(
                &mut canvas,
                prev_canvas.as_deref(),
                width,
                height,
                method,
                prev_rect,
            );
        }

        if dispose == gif::DisposalMethod::Previous {
            let prev = prev_canvas.get_or_insert_with(|| vec![0u8; canvas_len]);
            prev.copy_from_slice(&canvas);
        }

        blit_gif_frame(&mut canvas, width, height, &frame_buf, rect);

        let fits = sink.push(normalize_delay_ms(u32::from(delay) * 10), || {
            resize_rgba_ref(width, height, &canvas, max_w, max_h, mode)
        });
        if !fits {
            return sink.into_static();
        }
        prev_dispose = Some((dispose, rect));
    }

    sink.finish()
}

// --- Scaling (Lanczos-3 in linear light with premultiplied alpha) ---

fn srgb_to_linear_lut() -> &'static [f32; 256] {
    static LUT: OnceLock<[f32; 256]> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut table = [0.0f32; 256];
        for (i, slot) in table.iter_mut().enumerate() {
            let v = i as f32 / 255.0;
            *slot = if v <= 0.040_45 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            };
        }
        table
    })
}

fn linear_to_srgb_u8(v: f32) -> u8 {
    let v = v.clamp(0.0, 1.0);
    let s = if v <= 0.003_130_8 {
        12.92 * v
    } else {
        1.055 * v.powf(1.0 / 2.4) - 0.055
    };
    (s * 255.0 + 0.5).clamp(0.0, 255.0) as u8
}

fn lanczos3(x: f32) -> f32 {
    let ax = x.abs();
    if ax < 1e-6 {
        return 1.0;
    }
    if ax >= 3.0 {
        return 0.0;
    }
    let px = std::f32::consts::PI * ax;
    let px3 = px / 3.0;
    (px.sin() / px) * (px3.sin() / px3)
}

struct AxisTaps {
    start: usize,
    weights: Vec<f32>,
}

fn build_axis_taps(src_len: u32, dst_len: u32, crop_start: f32, crop_span: f32) -> Vec<AxisTaps> {
    let step = crop_span / dst_len as f32;
    let filter_scale = step.max(1.0);
    let radius = 3.0 * filter_scale;
    let inv_scale = 1.0 / filter_scale;
    let max_idx = src_len.saturating_sub(1) as i32;

    let mut taps = Vec::with_capacity(dst_len as usize);
    for d in 0..dst_len {
        let center = crop_start + (d as f32 + 0.5) * step - 0.5;
        let lo = (center - radius).floor().max(0.0) as i32;
        let hi = (center + radius).ceil().min(max_idx as f32) as i32;
        let mut weights = Vec::with_capacity((hi - lo + 1).max(1) as usize);
        let mut sum = 0.0f32;
        for s in lo..=hi {
            let w = lanczos3((s as f32 - center) * inv_scale);
            weights.push(w);
            sum += w;
        }
        if sum.abs() > 1e-6 {
            let inv = 1.0 / sum;
            for w in &mut weights {
                *w *= inv;
            }
        } else if let Some(first) = weights.first_mut() {
            *first = 1.0;
        }
        taps.push(AxisTaps {
            start: lo as usize,
            weights,
        });
    }
    taps
}

/// 4x4 supersampled anti-aliased circular mask in straight alpha.
fn apply_circle_mask(width: u32, height: u32, rgba: &mut [u8]) {
    let cx = width as f32 * 0.5;
    let cy = height as f32 * 0.5;
    let r = (width.min(height) as f32) * 0.5;
    let r_sq = r * r;
    for y in 0..height {
        let py = y as f32;
        for x in 0..width {
            let px = x as f32;
            let dx = (px + 0.5) - cx;
            let dy = (py + 0.5) - cy;
            let dist = dx.hypot(dy);
            if dist <= r - 1.0 {
                continue;
            }
            let off = ((y * width + x) as usize) * 4 + 3;
            if dist >= r + 1.0 {
                rgba[off] = 0;
                continue;
            }
            let mut hits = 0u32;
            for sy in 0..4 {
                let sdy = (py + (sy as f32 + 0.5) * 0.25) - cy;
                for sx in 0..4 {
                    let sdx = (px + (sx as f32 + 0.5) * 0.25) - cx;
                    if sdx * sdx + sdy * sdy <= r_sq {
                        hits += 1;
                    }
                }
            }
            let cov = hits as f32 / 16.0;
            rgba[off] = ((rgba[off] as f32) * cov + 0.5).clamp(0.0, 255.0) as u8;
        }
    }
}

/// Resizes `image` into the target dimensions using linear-light Lanczos-3 filtering.
pub fn resize_rgba(mut image: Rgba, max_w: u32, max_h: u32, mode: ResizeMode) -> Rgba {
    let (mw, mh) = (max_w.max(1), max_h.max(1));
    match mode {
        ResizeMode::Fit if image.width <= mw && image.height <= mh => return image,
        ResizeMode::Cover if image.width == mw && image.height == mh => return image,
        ResizeMode::Circle if image.width == mw && image.height == mh => {
            apply_circle_mask(image.width, image.height, &mut image.data);
            return image;
        }
        _ => {}
    }
    resize_rgba_ref(image.width, image.height, &image.data, mw, mh, mode)
}

/// Resizes a borrowed straight-RGBA buffer using linear-light Lanczos-3 filtering.
fn resize_rgba_ref(
    width: u32,
    height: u32,
    src: &[u8],
    max_w: u32,
    max_h: u32,
    mode: ResizeMode,
) -> Rgba {
    let (mw, mh) = (max_w.max(1), max_h.max(1));
    let (sw, sh) = (width, height);
    if sw == 0 || sh == 0 {
        return Rgba {
            width: 0,
            height: 0,
            data: Vec::new(),
        };
    }

    let (dw, dh, crop_x, crop_y, crop_w, crop_h) = match mode {
        ResizeMode::Fit => {
            if sw <= mw && sh <= mh {
                return Rgba {
                    width: sw,
                    height: sh,
                    data: src.to_vec(),
                };
            }
            let (sw64, sh64, mw64, mh64) = (
                u64::from(sw),
                u64::from(sh),
                u64::from(mw),
                u64::from(mh),
            );
            let (dw, dh) = if sw64 * mh64 >= sh64 * mw64 {
                (mw64 as u32, ((sh64 * mw64 + sw64 / 2) / sw64).max(1) as u32)
            } else {
                (((sw64 * mh64 + sh64 / 2) / sh64).max(1) as u32, mh64 as u32)
            };
            (dw, dh, 0.0, 0.0, sw as f32, sh as f32)
        }
        ResizeMode::Cover | ResizeMode::Circle => {
            if sw == mw && sh == mh {
                let mut data = src.to_vec();
                if mode == ResizeMode::Circle {
                    apply_circle_mask(sw, sh, &mut data);
                }
                return Rgba {
                    width: sw,
                    height: sh,
                    data,
                };
            }
            let swf = sw as f32;
            let shf = sh as f32;
            let src_aspect = swf / shf;
            let dst_aspect = mw as f32 / mh as f32;
            if src_aspect > dst_aspect {
                let cw = (shf * dst_aspect).min(swf);
                (mw, mh, (swf - cw) * 0.5, 0.0, cw, shf)
            } else {
                let ch = (swf / dst_aspect).min(shf);
                (mw, mh, 0.0, (shf - ch) * 0.5, swf, ch)
            }
        }
    };

    let lut = srgb_to_linear_lut();
    let h_taps = build_axis_taps(sw, dw, crop_x, crop_w);
    let v_taps = build_axis_taps(sh, dh, crop_y, crop_h);

    // Only horizontally resample the source rows actually touched by vertical taps.
    let min_row = v_taps.iter().map(|t| t.start).min().unwrap_or(0);
    let max_row = v_taps
        .iter()
        .map(|t| t.start + t.weights.len())
        .max()
        .unwrap_or(0)
        .min(sh as usize);
    let used_rows = max_row.saturating_sub(min_row);

    let dw_usize = dw as usize;
    let sw_stride = (sw as usize) * 4;
    let mut horiz = vec![[0.0f32; 4]; used_rows * dw_usize];

    for rel_y in 0..used_rows {
        let src_row = &src[(min_row + rel_y) * sw_stride..][..sw_stride];
        let dst_row = &mut horiz[rel_y * dw_usize..][..dw_usize];
        for (dst_px, tap) in dst_row.iter_mut().zip(&h_taps) {
            let mut acc = [0.0f32; 4];
            for (k, &w) in tap.weights.iter().enumerate() {
                let p = &src_row[(tap.start + k) * 4..][..4];
                let a = p[3] as f32 * (1.0 / 255.0);
                let aw = a * w;
                acc[0] += lut[p[0] as usize] * aw;
                acc[1] += lut[p[1] as usize] * aw;
                acc[2] += lut[p[2] as usize] * aw;
                acc[3] += aw;
            }
            *dst_px = acc;
        }
    }

    let mut data = Vec::with_capacity((dw as usize) * (dh as usize) * 4);
    for tap in &v_taps {
        for x in 0..dw_usize {
            let mut acc = [0.0f32; 4];
            for (k, &w) in tap.weights.iter().enumerate() {
                let px = horiz[(tap.start + k - min_row) * dw_usize + x];
                acc[0] += px[0] * w;
                acc[1] += px[1] * w;
                acc[2] += px[2] * w;
                acc[3] += px[3] * w;
            }
            let a = acc[3].clamp(0.0, 1.0);
            if a > 1e-6 {
                let inv_a = 1.0 / a;
                data.push(linear_to_srgb_u8(acc[0] * inv_a));
                data.push(linear_to_srgb_u8(acc[1] * inv_a));
                data.push(linear_to_srgb_u8(acc[2] * inv_a));
            } else {
                data.extend_from_slice(&[0, 0, 0]);
            }
            data.push((a * 255.0 + 0.5).clamp(0.0, 255.0) as u8);
        }
    }

    if mode == ResizeMode::Circle {
        apply_circle_mask(dw, dh, &mut data);
    }

    Rgba {
        width: dw,
        height: dh,
        data,
    }
}

#[cfg(test)]
fn downscale(image: Rgba, max_w: u32, max_h: u32) -> Rgba {
    resize_rgba(image, max_w, max_h, ResizeMode::Fit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn png_bytes(width: u32, height: u32, color: png::ColorType, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(color);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(data).unwrap();
        writer.finish().unwrap();
        out
    }

    fn webp_bytes(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        image_webp::WebPEncoder::new(&mut out)
            .encode(rgba, width, height, image_webp::ColorType::Rgba8)
            .unwrap();
        out
    }

    #[test]
    fn decodes_png_and_webp_to_rgba() {
        let rgb = png_bytes(2, 1, png::ColorType::Rgb, &[1, 2, 3, 4, 5, 6]);
        assert_eq!(decode(&rgb).unwrap().data, [1, 2, 3, 255, 4, 5, 6, 255]);

        let gray = png_bytes(1, 1, png::ColorType::Grayscale, &[9]);
        assert_eq!(decode(&gray).unwrap().data, [9, 9, 9, 255]);

        let pixels = [10, 20, 30, 40, 50, 60, 70, 255];
        let image = decode(&webp_bytes(2, 1, &pixels)).unwrap();
        assert_eq!((image.width, image.height), (2, 1));
        assert_eq!(image.data, pixels);
    }

    #[test]
    fn rejects_oversized_and_broken_images() {
        let wide = png_bytes(2049, 1, png::ColorType::Grayscale, &[0; 2049]);
        assert!(decode(&wide).is_none());
        assert!(decode(&webp_bytes(2049, 1, &[0; 2049 * 4])).is_none());

        // A lossy bitstream claiming 16383 x 16383, plain and inside a frame.
        let mut vp8 = b"VP8 \x0a\0\0\0\x10\0\0\x9d\x01\x2a\xff\x3f\xff\x3f".to_vec();
        assert!(!webp_frames_ok(&vp8));
        let mut frame = b"ANMF\x22\0\0\0".to_vec();
        frame.extend_from_slice(&[0; 16]);
        frame.append(&mut vp8);
        assert!(!webp_frames_ok(&frame));

        let good = png_bytes(4, 4, png::ColorType::Rgba, &[7; 64]);
        for len in 0..good.len() - 12 {
            let _ = decode(&good[..len]);
        }
        for bytes in [
            &b""[..],
            b"GIF89a",
            b"\xff\xd8\xff\xe0garbage",
            b"RIFF\0\0\0\0WEBPVP8 ",
        ] {
            assert!(decode(bytes).is_none());
        }
    }

    fn chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut out = kind.to_vec();
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(data);
        out.resize(out.len() + (data.len() & 1), 0);
        out
    }

    fn anmf(chunks: &[&[u8]]) -> Vec<u8> {
        let mut data = vec![0; 16];
        data.extend(chunks.concat());
        chunk(b"ANMF", &data)
    }

    #[test]
    fn webp_frames_allow_only_known_bitstreams() {
        let vp8 = chunk(b"VP8 ", &[0x10, 0, 0, 0x9d, 1, 0x2a, 4, 0, 4, 0]);
        let huge = chunk(b"JUNK", &[0x10, 0, 0, 0x9d, 1, 0x2a, 0xff, 0x3f, 0xff, 0x3f]);
        let vp8l = chunk(b"VP8L", &[0x2f, 3, 0xc0, 0, 0]);
        let alph = chunk(b"ALPH", &[0, 1, 2]);

        for good in [
            anmf(&[&vp8]),
            anmf(&[&vp8l]),
            anmf(&[&alph, &vp8]),
            [alph.clone(), vp8.clone()].concat(),
            chunk(b"EXIF", b"x"),
        ] {
            assert!(webp_frames_ok(&good), "{good:?}");
        }
        let mut short_frame = anmf(&[&vp8]);
        short_frame.pop();
        for bad in [
            anmf(&[&alph, &huge]),
            anmf(&[&alph]),
            anmf(&[&alph, &vp8l]),
            anmf(&[&alph, &alph, &vp8]),
            anmf(&[&huge]),
            anmf(&[&vp8, &huge]),
            anmf(&[]),
            anmf(&[&vp8[..12]]),
            anmf(&[&chunk(b"VP8 ", &[0; 4])]),
            anmf(&[&chunk(b"VP8L", &[0x2f])]),
            short_frame,
            chunk(b"ANMF", &[0; 8]),
            chunk(b"VP8 ", &[0; 4]),
            chunk(b"VP8L", &[]),
            [alph.clone(), huge.clone()].concat(),
            alph.clone(),
        ] {
            assert!(!webp_frames_ok(&bad), "{bad:?}");
        }
    }

    #[test]
    fn requests_dropped_from_a_full_queue_reach_the_sink() {
        let (tx, rx) = mpsc::channel();
        let gate = Arc::new(Mutex::new(()));
        let held = gate.lock().unwrap();
        let block = Arc::clone(&gate);
        let loader = ImageLoader::with_fetch(
            1000,
            Box::new(move |url| {
                let _ = tx.send(url);
            }),
            Box::new(move |_| {
                drop(block.lock());
                Err(Failure::Bad)
            }),
            Duration::from_millis(100),
        );
        // Occupy every worker, then overflow the queue by one.
        for i in 0..MAX_WORKERS {
            loader.request(&format!("busy{i}"), 8, 8);
        }
        let start = Instant::now();
        while !loader.shared.lock().queue.is_empty() {
            assert!(start.elapsed() < Duration::from_secs(5));
            thread::sleep(Duration::from_millis(5));
        }
        for i in 0..=MAX_QUEUE {
            loader.request(&format!("q{i}"), 8, 8);
        }
        drop(held);
        let urls: HashSet<String> = (0..MAX_WORKERS + MAX_QUEUE + 1)
            .map(|_| rx.recv_timeout(Duration::from_secs(5)).unwrap())
            .collect();
        assert!(urls.contains("q0"));
        // Asking again right away does not queue it again.
        assert!(loader.request("q0", 8, 8).is_none());
        assert!(loader.shared.lock().pending.is_empty());
    }

    #[test]
    fn failing_to_spawn_a_worker_leaves_nothing_pending() {
        let (mut loader, _rx) = test_loader(1000);
        Arc::get_mut(&mut loader.shared).unwrap().stack_size = 1 << 60;
        assert!(loader.request("a", 8, 8).is_none());
        let state = loader.shared.lock();
        assert_eq!((state.workers, state.queue.len()), (0, 0));
        assert!(state.pending.is_empty());
        assert_eq!(state.failed.len(), 1);
    }

    #[test]
    fn downscale_respects_alpha_and_linear_light() {
        // Opaque red next to transparent green: colour stays red, alpha is halved.
        let image = Rgba {
            width: 2,
            height: 1,
            data: vec![200, 0, 0, 255, 0, 255, 0, 0],
        };
        assert_eq!(downscale(image, 1, 1).data, [200, 0, 0, 128]);

        // Linear-light blend of black and white is ~188 sRGB (0.5 linear), not 128.
        let bw = Rgba {
            width: 2,
            height: 1,
            data: vec![0, 0, 0, 255, 255, 255, 255, 255],
        };
        let mid = downscale(bw, 1, 1);
        assert_eq!((mid.width, mid.height), (1, 1));
        assert!((184..=190).contains(&mid.data[0]), "got {}", mid.data[0]);
        assert_eq!(mid.data[3], 255);
    }

    #[test]
    fn cover_and_circle_match_exact_physical_sizes_and_antialias_edge() {
        // 300x300 source downscaled to sidebar/card/channel physical sizes at 100%, 125%, 150%.
        let avatar_src = Rgba {
            width: 300,
            height: 300,
            data: [180u8, 120, 240, 255].repeat(300 * 300),
        };
        for side in [16u32, 20, 24, 30, 38, 40, 45, 50, 60, 64, 80, 96] {
            let out = resize_rgba(avatar_src.clone(), side, side, ResizeMode::Circle);
            assert_eq!((out.width, out.height), (side, side));
            // Top-left corner is outside the circle (alpha 0).
            assert_eq!(out.data[3], 0, "corner must be transparent at {side}px");
            // Center pixel is fully opaque (alpha 255).
            let center = ((side / 2 * side + side / 2) as usize) * 4;
            assert_eq!(out.data[center + 3], 255, "center must be opaque at {side}px");
            // Circle edge has intermediate anti-aliased alpha values.
            let aa_pixels = out
                .data
                .as_chunks::<4>().0.iter()
                .filter(|px| (1..=254).contains(&px[3]))
                .count();
            assert!(aa_pixels > 0, "expected anti-aliased edge pixels at {side}px");
        }

        // 640x360 thumbnail cover-scaled to exact drawn sizes (even with 1px aspect rounding).
        let thumb_src = Rgba {
            width: 640,
            height: 360,
            data: [40u8, 80, 120, 255].repeat(640 * 360),
        };
        for (w, h) in [(308, 173), (385, 216), (462, 260), (540, 304)] {
            let out = resize_rgba(thumb_src.clone(), w, h, ResizeMode::Cover);
            assert_eq!((out.width, out.height), (w, h));
            assert!(out.data.as_chunks::<4>().0.iter().all(|px| px[3] == 255));
        }
    }

    #[test]
    fn downscale_keeps_aspect_and_never_scales_up() {
        let image = Rgba {
            width: 112,
            height: 28,
            data: vec![255; 112 * 28 * 4],
        };
        let same = downscale(image.clone(), 200, 200);
        assert_eq!(same, image);
        let small = downscale(image, 56, 56);
        assert_eq!((small.width, small.height), (56, 14));
        assert!(small.data.iter().all(|&b| b == 255));
    }

    #[test]
    fn allows_only_known_https_hosts() {
        assert!(is_allowed_image_url("https://static-cdn.jtvnw.net/a.png"));
        assert!(is_allowed_image_url("https://cdn.7tv.app/emote/x/1x.webp"));
        for url in [
            "http://cdn.7tv.app/a",
            "https://example.com/a",
            "https://cdn.7tv.app.example.com/a",
            "https://cdn.7tv.app@example.com/a",
            "https://cdn.7tv.app:444/a",
            "https://example.com\\@cdn.7tv.app/a",
            "file:///c:/windows/win.ini",
        ] {
            assert!(!is_allowed_image_url(url), "{url}");
        }
        assert_eq!(
            redirect_target("https://static-cdn.jtvnw.net/a/b", "/c").as_deref(),
            Some("https://static-cdn.jtvnw.net/c")
        );
        assert_eq!(redirect_target("https://cdn.7tv.app/a", "b"), None);
    }

    /// A loader whose "network" returns a 4x4 PNG, or an error for URLs with "bad".
    fn test_loader(max_bytes: usize) -> (ImageLoader, mpsc::Receiver<String>) {
        let (tx, rx) = mpsc::channel();
        let png = png_bytes(4, 4, png::ColorType::Rgba, &[7; 64]);
        let loader = ImageLoader::with_fetch(
            max_bytes,
            Box::new(move |url| {
                let _ = tx.send(url);
            }),
            Box::new(move |url| {
                if url.contains("bad") {
                    Err(Failure::Network)
                } else {
                    Ok(png.clone())
                }
            }),
            Duration::from_millis(100),
        );
        (loader, rx)
    }

    fn load(loader: &ImageLoader, rx: &mpsc::Receiver<String>, url: &str) {
        assert!(loader.request(url, 8, 8).is_none());
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), url);
    }

    #[test]
    fn loads_caches_and_evicts_least_recently_used() {
        // Room for two images of 4*4*4 bytes plus overhead, not three.
        let (loader, rx) = test_loader(450);
        load(&loader, &rx, "a");
        load(&loader, &rx, "b");
        assert_eq!(loader.request("a", 8, 8).unwrap().width, 4);
        load(&loader, &rx, "c");
        assert!(loader.shared.lock().bytes <= 450);
        assert!(loader.request("a", 8, 8).is_some());
        assert!(loader.request("c", 8, 8).is_some());
        assert!(loader.request("b", 8, 8).is_none());
    }

    #[test]
    fn failures_and_oversized_results_are_not_retried_at_once() {
        let (loader, rx) = test_loader(1000);
        load(&loader, &rx, "bad");
        assert!(loader.request("bad", 8, 8).is_none());
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());

        let (tiny, rx) = test_loader(10);
        load(&tiny, &rx, "a");
        assert!(tiny.request("a", 8, 8).is_none());
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
        assert_eq!(tiny.shared.lock().bytes, 0);
    }

    #[test]
    fn clear_frees_everything_and_workers_exit_when_idle() {
        let (loader, rx) = test_loader(10_000);
        for url in ["a", "b", "c", "d", "e"] {
            assert!(loader.request(url, 8, 8).is_none());
        }
        for _ in 0..5 {
            rx.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        loader.clear();
        assert_eq!(loader.shared.lock().bytes, 0);
        assert!(loader.shared.lock().cache.is_empty());

        let start = Instant::now();
        while loader.shared.lock().workers > 0 {
            assert!(start.elapsed() < Duration::from_secs(2), "workers still alive");
            thread::sleep(Duration::from_millis(10));
        }
        // A new request starts a new worker.
        load(&loader, &rx, "a");
    }

    fn animated_webp_bytes(width: u32, height: u32, frames: &[(&[u8], u32)]) -> Vec<u8> {
        let mut body = Vec::new();
        let w_m1 = (width - 1).to_le_bytes();
        let h_m1 = (height - 1).to_le_bytes();
        let mut vp8x = Vec::with_capacity(10);
        // Flags: alpha (0x10) + animation (0x02).
        vp8x.extend_from_slice(&[0x12, 0, 0, 0]);
        vp8x.extend_from_slice(&w_m1[..3]);
        vp8x.extend_from_slice(&h_m1[..3]);
        body.extend_from_slice(&chunk(b"VP8X", &vp8x));
        body.extend_from_slice(&chunk(b"ANIM", &[0, 0, 0, 0, 0, 0]));

        for &(rgba, delay_ms) in frames {
            let single = webp_bytes(width, height, rgba);
            let mut anmf_payload = Vec::new();
            anmf_payload.extend_from_slice(&[0, 0, 0]); // frame_x / 2
            anmf_payload.extend_from_slice(&[0, 0, 0]); // frame_y / 2
            anmf_payload.extend_from_slice(&w_m1[..3]);
            anmf_payload.extend_from_slice(&h_m1[..3]);
            anmf_payload.extend_from_slice(&delay_ms.to_le_bytes()[..3]);
            anmf_payload.push(0x02); // do not blend
            anmf_payload.extend_from_slice(&single[12..]);
            body.extend_from_slice(&chunk(b"ANMF", &anmf_payload));
        }

        let mut out = Vec::with_capacity(12 + body.len());
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&((4 + body.len()) as u32).to_le_bytes());
        out.extend_from_slice(b"WEBP");
        out.extend_from_slice(&body);
        out
    }

    struct GifFrameSpec<'a> {
        left: u16,
        top: u16,
        width: u16,
        height: u16,
        delay_cs: u16,
        dispose: gif::DisposalMethod,
        palette: &'a [u8],
        transparent: Option<u8>,
        pixels: &'a [u8],
    }

    fn encode_gif(width: u16, height: u16, frames: &[GifFrameSpec<'_>]) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut encoder = gif::Encoder::new(&mut out, width, height, &[]).unwrap();
            encoder.set_repeat(gif::Repeat::Infinite).unwrap();
            for spec in frames {
                let frame = gif::Frame {
                    delay: spec.delay_cs,
                    dispose: spec.dispose,
                    transparent: spec.transparent,
                    left: spec.left,
                    top: spec.top,
                    width: spec.width,
                    height: spec.height,
                    palette: Some(spec.palette.to_vec()),
                    buffer: std::borrow::Cow::Borrowed(spec.pixels),
                    ..Default::default()
                };
                encoder.write_frame(&frame).unwrap();
            }
        }
        out
    }

    #[test]
    fn normalizes_frame_delays() {
        assert_eq!(normalize_delay_ms(0), 100);
        assert_eq!(normalize_delay_ms(10), 100);
        assert_eq!(normalize_delay_ms(19), 100);
        assert_eq!(normalize_delay_ms(20), 20);
        assert_eq!(normalize_delay_ms(150), 150);
        assert_eq!(normalize_delay_ms(2000), 2000);
        assert_eq!(normalize_delay_ms(5000), 2000);
    }

    #[test]
    fn decodes_multiframe_gif_with_disposal_subrects_and_delays() {
        // Palette: index 0 = transparent, 1 = red, 2 = green, 3 = blue.
        let palette = [0, 0, 0, 255, 0, 0, 0, 255, 0, 0, 0, 255];
        // Frame 0: full 2x2 red, Keep, delay 0 -> 100ms
        // Frame 1: 1x1 green at (1,0), Previous, delay 5 -> 50ms
        // Frame 2: 1x1 blue at (0,1), Background, delay 300 -> 2000ms
        // Frame 3: 1x1 transparent at (0,0), Keep, delay 1 -> 100ms (after Background clears (0,1))
        let gif = encode_gif(
            2,
            2,
            &[
                GifFrameSpec {
                    left: 0,
                    top: 0,
                    width: 2,
                    height: 2,
                    delay_cs: 0,
                    dispose: gif::DisposalMethod::Keep,
                    palette: &palette,
                    transparent: Some(0),
                    pixels: &[1, 1, 1, 1],
                },
                GifFrameSpec {
                    left: 1,
                    top: 0,
                    width: 1,
                    height: 1,
                    delay_cs: 5,
                    dispose: gif::DisposalMethod::Previous,
                    palette: &palette,
                    transparent: Some(0),
                    pixels: &[2],
                },
                GifFrameSpec {
                    left: 0,
                    top: 1,
                    width: 1,
                    height: 1,
                    delay_cs: 300,
                    dispose: gif::DisposalMethod::Background,
                    palette: &palette,
                    transparent: Some(0),
                    pixels: &[3],
                },
                GifFrameSpec {
                    left: 0,
                    top: 0,
                    width: 1,
                    height: 1,
                    delay_cs: 1,
                    dispose: gif::DisposalMethod::Any,
                    palette: &palette,
                    transparent: Some(0),
                    pixels: &[0],
                },
            ],
        );

        let decoded = decode_image(&gif, 16, 16, ResizeMode::Fit).unwrap();
        let DecodedImage::Animated(anim) = decoded else {
            panic!("expected animated GIF");
        };
        assert_eq!(anim.frame_count(), 4);
        assert_eq!(anim.delays_ms, vec![100, 50, 2000, 100]);
        assert_eq!(anim.byte_len(), 4 * 2 * 2 * 4);

        let r = [255, 0, 0, 255];
        let g = [0, 255, 0, 255];
        let b = [0, 0, 255, 255];
        let t = [0, 0, 0, 0];

        assert_eq!(anim.frames[0].data, [r, r, r, r].concat());
        assert_eq!(anim.frames[1].data, [r, g, r, r].concat());
        // Previous disposal restored frame 0 before frame 2 drew blue at (0, 1).
        assert_eq!(anim.frames[2].data, [r, r, b, r].concat());
        // Background disposal cleared (0, 1) to transparent before frame 3's transparent pixel.
        assert_eq!(anim.frames[3].data, [r, r, t, r].concat());

        // Single-frame GIF returns Static.
        let single_gif = encode_gif(
            2,
            2,
            &[GifFrameSpec {
                left: 0,
                top: 0,
                width: 2,
                height: 2,
                delay_cs: 10,
                dispose: gif::DisposalMethod::Keep,
                palette: &palette,
                transparent: None,
                pixels: &[1, 1, 1, 1],
            }],
        );
        assert!(matches!(
            decode_image(&single_gif, 16, 16, ResizeMode::Fit).unwrap(),
            DecodedImage::Static(_)
        ));
    }

    fn total_delay_ms(anim: &AnimatedRgba) -> u32 {
        anim.delays_ms.iter().map(|&d| u32::from(d)).sum()
    }

    /// A GIF of `count` identical square frames of 50 ms each.
    fn uniform_gif(side: u16, count: usize) -> Vec<u8> {
        let pixels = vec![0u8; usize::from(side) * usize::from(side)];
        let frames: Vec<GifFrameSpec<'_>> = (0..count)
            .map(|_| GifFrameSpec {
                left: 0,
                top: 0,
                width: side,
                height: side,
                delay_cs: 5,
                dispose: gif::DisposalMethod::Keep,
                palette: &[255, 0, 0, 0, 255, 0],
                transparent: None,
                pixels: &pixels,
            })
            .collect();
        encode_gif(side, side, &frames)
    }

    #[test]
    fn byte_cap_thins_frames_and_too_many_source_frames_give_static() {
        // 360_000 bytes per frame: only four fit.
        let DecodedImage::Animated(anim) =
            decode_image(&uniform_gif(300, 8), 300, 300, ResizeMode::Fit).unwrap()
        else {
            panic!("expected thinned animation");
        };
        assert_eq!(anim.delays_ms, vec![100; 4]);
        assert!(anim.byte_len() <= MAX_ANIM_BYTES);

        let endless = uniform_gif(1, MAX_SOURCE_FRAMES + 1);
        assert!(matches!(
            decode_image(&endless, 16, 16, ResizeMode::Fit).unwrap(),
            DecodedImage::Static(_)
        ));
    }

    #[test]
    fn gif_safety_caps_fall_back_to_static_frame0() {
        let palette = [255, 0, 0, 0, 255, 0];

        // Over the frame cap -> every other frame is dropped, the loop time stays.
        let many_frames: Vec<GifFrameSpec<'_>> = (0..=MAX_ANIM_FRAMES)
            .map(|i| GifFrameSpec {
                left: 0,
                top: 0,
                width: 2,
                height: 2,
                delay_cs: 5,
                dispose: gif::DisposalMethod::Keep,
                palette: &palette,
                transparent: None,
                pixels: if i % 2 == 0 {
                    &[0, 0, 0, 0]
                } else {
                    &[1, 1, 1, 1]
                },
            })
            .collect();
        let over_frame_cap = encode_gif(2, 2, &many_frames);
        let decoded = decode_image(&over_frame_cap, 16, 16, ResizeMode::Fit).unwrap();
        let DecodedImage::Animated(thinned) = decoded else {
            panic!("expected thinned animation when exceeding frame cap");
        };
        assert!(thinned.frame_count() <= MAX_ANIM_FRAMES);
        assert_eq!(total_delay_ms(&thinned), (MAX_ANIM_FRAMES as u32 + 1) * 50);
        assert_eq!(&thinned.frames[0].data[..4], &[255, 0, 0, 255]);

        // Exceeds 1_500_000 decoded RGBA bytes across 2 frames when unscaled (600x400x4 = 960_000/frame),
        // but succeeds as Animated when downscaled to 28x28!
        let big_pixels0 = vec![0u8; 600 * 400];
        let big_pixels1 = vec![1u8; 600 * 400];
        let over_byte_cap = encode_gif(
            600,
            400,
            &[
                GifFrameSpec {
                    left: 0,
                    top: 0,
                    width: 600,
                    height: 400,
                    delay_cs: 5,
                    dispose: gif::DisposalMethod::Keep,
                    palette: &palette,
                    transparent: None,
                    pixels: &big_pixels0,
                },
                GifFrameSpec {
                    left: 0,
                    top: 0,
                    width: 600,
                    height: 400,
                    delay_cs: 5,
                    dispose: gif::DisposalMethod::Keep,
                    palette: &palette,
                    transparent: None,
                    pixels: &big_pixels1,
                },
            ],
        );
        assert!(matches!(
            decode_image(&over_byte_cap, 2048, 2048, ResizeMode::Fit).unwrap(),
            DecodedImage::Static(_)
        ));
        let DecodedImage::Animated(downscaled_anim) =
            decode_image(&over_byte_cap, 28, 28, ResizeMode::Fit).unwrap()
        else {
            panic!("expected animated after downscale");
        };
        assert_eq!(downscaled_anim.frame_count(), 2);
        assert!(downscaled_anim.frames[0].width <= 28);
        assert!(downscaled_anim.frames[0].height <= 28);
    }

    #[test]
    fn decodes_multiframe_webp_downscales_and_enforces_frame_cap() {
        let red_4x4 = [255, 0, 0, 255].repeat(16);
        let blue_4x4 = [0, 0, 255, 255].repeat(16);
        let webp = animated_webp_bytes(4, 4, &[(&red_4x4, 10), (&blue_4x4, 120)]);

        let decoded = decode_image(&webp, 2, 2, ResizeMode::Fit).unwrap();
        let DecodedImage::Animated(anim) = decoded else {
            panic!("expected animated WebP");
        };
        assert_eq!(anim.frame_count(), 2);
        assert_eq!(anim.delays_ms, vec![100, 120]);
        assert_eq!((anim.frames[0].width, anim.frames[0].height), (2, 2));
        assert_eq!(anim.frames[0].data, [255, 0, 0, 255].repeat(4));
        assert_eq!(anim.frames[1].data, [0, 0, 255, 255].repeat(4));
        assert_eq!(anim.byte_len(), 2 * 2 * 2 * 4);

        // Over the frame cap -> thinned, starting with frame 0.
        let green_2x2 = [0, 255, 0, 255].repeat(4);
        let red_2x2 = [255, 0, 0, 255].repeat(4);
        let many: Vec<(&[u8], u32)> = (0..=MAX_ANIM_FRAMES)
            .map(|i| {
                if i == 0 {
                    (&red_2x2[..], 40)
                } else {
                    (&green_2x2[..], 40)
                }
            })
            .collect();
        let over_cap = animated_webp_bytes(2, 2, &many);
        let DecodedImage::Animated(thinned) =
            decode_image(&over_cap, 16, 16, ResizeMode::Fit).unwrap()
        else {
            panic!("expected thinned WebP animation");
        };
        assert!(thinned.frame_count() <= MAX_ANIM_FRAMES);
        assert_eq!(total_delay_ms(&thinned), (MAX_ANIM_FRAMES as u32 + 1) * 40);
        assert_eq!(thinned.frames[0].data, red_2x2);

        // VP8X animation bit with no ANMF chunks is rejected without panicking.
        let mut bad_vp8x = Vec::new();
        bad_vp8x.extend_from_slice(b"RIFF\x16\0\0\0WEBP");
        bad_vp8x.extend_from_slice(&chunk(b"VP8X", &[0x02, 0, 0, 0, 1, 0, 0, 1, 0, 0]));
        assert!(decode_image(&bad_vp8x, 16, 16, ResizeMode::Fit).is_none());
    }

    #[test]
    fn loader_get_decoded_returns_animated_and_get_returns_frame0() {
        let palette = [255, 0, 0, 0, 0, 255];
        let gif = encode_gif(
            2,
            2,
            &[
                GifFrameSpec {
                    left: 0,
                    top: 0,
                    width: 2,
                    height: 2,
                    delay_cs: 4,
                    dispose: gif::DisposalMethod::Keep,
                    palette: &palette,
                    transparent: None,
                    pixels: &[0, 0, 0, 0],
                },
                GifFrameSpec {
                    left: 0,
                    top: 0,
                    width: 2,
                    height: 2,
                    delay_cs: 8,
                    dispose: gif::DisposalMethod::Keep,
                    palette: &palette,
                    transparent: None,
                    pixels: &[1, 1, 1, 1],
                },
            ],
        );

        let (tx, rx) = mpsc::channel();
        let loader = ImageLoader::with_fetch(
            10_000,
            Box::new(move |url| {
                let _ = tx.send(url);
            }),
            Box::new(move |_| Ok(gif.clone())),
            Duration::from_millis(100),
        );

        assert!(loader.get_decoded("anim", 8, 8).is_none());
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), "anim");

        let decoded = loader.get_decoded("anim", 8, 8).unwrap();
        let DecodedImage::Animated(ref anim) = decoded else {
            panic!("expected DecodedImage::Animated");
        };
        assert_eq!(anim.frame_count(), 2);
        assert_eq!(anim.delays_ms, vec![40, 80]);
        assert_eq!(decoded.byte_len(), 2 * 2 * 2 * 4);

        let frame0 = loader.get("anim", 8, 8).unwrap();
        assert_eq!(*frame0, anim.frames[0]);
        assert_eq!(*decoded.first_frame(), anim.frames[0]);
        assert_eq!(*loader.request("anim", 8, 8).unwrap(), anim.frames[0]);
    }

    #[test]
    fn lookup_decoded_reports_pending_ready_and_failed() {
        let (tx, rx) = mpsc::channel();
        let loader = ImageLoader::with_fetch(
            10_000,
            Box::new(move |url| {
                let _ = tx.send(url);
            }),
            Box::new(|url| {
                if url == "ok" {
                    Ok(png_bytes(2, 2, png::ColorType::Rgba, &[255; 16]))
                } else {
                    Err(Failure::Bad)
                }
            }),
            Duration::from_millis(100),
        );

        assert_eq!(
            loader.lookup_decoded_with_mode("ok", 8, 8, ResizeMode::Fit),
            ImageLookup::Pending
        );
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), "ok");
        assert!(matches!(
            loader.lookup_decoded_with_mode("ok", 8, 8, ResizeMode::Fit),
            ImageLookup::Ready(_)
        ));

        assert_eq!(
            loader.lookup_decoded_with_mode("bad", 8, 8, ResizeMode::Fit),
            ImageLookup::Pending
        );
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), "bad");
        assert_eq!(
            loader.lookup_decoded_with_mode("bad", 8, 8, ResizeMode::Fit),
            ImageLookup::Failed
        );

        let strict = ImageLoader::new(10_000, Box::new(|_| {}));
        assert_eq!(
            strict.lookup_decoded_with_mode("https://example.com/nope.png", 8, 8, ResizeMode::Fit),
            ImageLookup::Failed
        );
    }
}
