//! One playlist-only worker per watched quality. All public messages are URL-free.

use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::hls::is_allowed_stream_url;
use crate::http;
use crate::media_playlist::{EdgeReport, MAX_BYTES, parse_media_playlist};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PollError {
    Network,
    Http(u16),
    RateLimited { retry_after: Duration },
    InvalidPlaylist,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Poll {
    Playlist(EdgeReport),
    Failed(PollError),
    Ended,
}

#[derive(Clone, Copy, Debug)]
pub struct Observation {
    pub at: Instant,
    pub poll: Poll,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WatchError {
    InvalidUrl,
    SpawnFailed,
}

/// Drop or stop joins the worker. Dropping the receiver unblocks a pending send,
/// and the stop signal interrupts sleeps, including Retry-After.
pub struct PlaylistWatcher {
    updates: Option<Receiver<Observation>>,
    stop: Sender<()>,
    worker: Option<JoinHandle<()>>,
}

impl PlaylistWatcher {
    pub fn start(url: &str) -> Result<Self, WatchError> {
        if url.len() > 16 * 1024 || !is_allowed_stream_url(url) {
            return Err(WatchError::InvalidUrl);
        }
        let url = url.to_owned();
        Self::spawn(move || fetch(&url))
    }

    fn spawn(
        mut fetch: impl FnMut() -> Result<(Poll, Duration), PollError> + Send + 'static,
    ) -> Result<Self, WatchError> {
        let (stop, wake) = mpsc::channel();
        let (send, updates) = mpsc::sync_channel(1);
        let worker = thread::Builder::new()
            .name("ad-playlist".into())
            .spawn(move || {
                let jitter = RandomState::new();
                let mut failures = 0u32;
                while wake.try_recv() == Err(TryRecvError::Empty) {
                    let (poll, delay) = match fetch() {
                        Ok(result) => {
                            failures = 0;
                            result
                        }
                        Err(error) => {
                            failures = failures.saturating_add(1);
                            (Poll::Failed(error), retry_delay(error, failures))
                        }
                    };
                    let at = Instant::now();
                    if send.send(Observation { at, poll }).is_err() || poll == Poll::Ended {
                        break;
                    }
                    let delay =
                        delay.saturating_add(Duration::from_millis(jitter.hash_one(at) % 251));
                    if wake.recv_timeout(delay) != Err(RecvTimeoutError::Timeout) {
                        break;
                    }
                }
            })
            .map_err(|_| WatchError::SpawnFailed)?;
        Ok(Self {
            updates: Some(updates),
            stop,
            worker: Some(worker),
        })
    }

    pub fn updates(&self) -> &Receiver<Observation> {
        self.updates.as_ref().expect("receiver present until drop")
    }

    pub fn stop(self) {
        drop(self);
    }
}

impl Drop for PlaylistWatcher {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        drop(self.updates.take());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl std::fmt::Debug for PlaylistWatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlaylistWatcher").finish_non_exhaustive()
    }
}

pub(crate) fn retry_delay(error: PollError, failures: u32) -> Duration {
    let base = match error {
        PollError::RateLimited { .. } => 6,
        _ => 3,
    };
    let delay = Duration::from_secs((base << failures.saturating_sub(1).min(5)).min(60));
    if let PollError::RateLimited { retry_after } = error {
        delay.max(retry_after)
    } else {
        delay
    }
}

fn fetch(url: &str) -> Result<(Poll, Duration), PollError> {
    // The crate agent sends no credentials and follows no redirects. Keep the
    // total request (including the body) short enough to join on tab teardown.
    let response = http::agent()
        .get(url)
        .config()
        .timeout_global(Some(Duration::from_millis(1500)))
        .build()
        .call()
        .map_err(|_| PollError::Network)?;
    let status = response.status().as_u16();
    if status == 429 {
        let seconds = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or_default();
        return Err(PollError::RateLimited {
            retry_after: Duration::from_secs(seconds.into()),
        });
    }
    if status != 200 {
        return Err(PollError::Http(status));
    }
    let bytes =
        http::read_limited_body(response.into_body(), MAX_BYTES).map_err(|_| PollError::Network)?;
    let text = std::str::from_utf8(&bytes).map_err(|_| PollError::InvalidPlaylist)?;
    let list = parse_media_playlist(text).map_err(|_| PollError::InvalidPlaylist)?;
    let delay = list
        .target_duration
        .unwrap_or(Duration::from_secs(2))
        .clamp(Duration::from_secs(1), Duration::from_secs(3));
    let poll = if list.end_list {
        Poll::Ended
    } else {
        Poll::Playlist(list.report())
    };
    Ok((poll, delay))
}
