//! Anonymous measurement: cargo run -p sb-twitch --example ad_probe -- CHANNEL SECONDS

use std::process::ExitCode;
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

use sb_twitch::TwitchClient;
use sb_twitch::ad_watcher::{PlaylistWatcher, Poll};

fn run() -> Result<(), &'static str> {
    let mut args = std::env::args().skip(1);
    let login = args.next().ok_or("Usage: ad_probe CHANNEL SECONDS")?;
    let seconds: u32 = args
        .next()
        .and_then(|s| s.parse().ok())
        .filter(|n| *n > 0)
        .ok_or("Supply a positive number of seconds")?;
    if args.next().is_some() {
        return Err("Usage: ad_probe CHANNEL SECONDS");
    }
    let playback = TwitchClient::new()
        .playback(&login)
        .map_err(|_| "Anonymous playback unavailable")?;
    let quality = playback.qualities.first().ok_or("No playable quality")?;
    let watcher = PlaylistWatcher::start(&quality.url).map_err(|_| "Watcher unavailable")?;
    let start = Instant::now();
    let duration = Duration::from_secs(seconds.into());
    while let Some(left) = duration.checked_sub(start.elapsed()) {
        match watcher.updates().recv_timeout(left) {
            Ok(event) => {
                println!(
                    "{:.1}s {:?}",
                    event.at.saturating_duration_since(start).as_secs_f32(),
                    event.poll
                );
                if event.poll == Poll::Ended {
                    break;
                }
            }
            Err(RecvTimeoutError::Timeout) => break,
            Err(RecvTimeoutError::Disconnected) => return Err("Watcher stopped"),
        }
    }
    watcher.stop();
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}
