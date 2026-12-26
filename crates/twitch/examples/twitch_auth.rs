//! Manual test tool for Twitch OAuth Device Code Grant Flow + Helix `me` / `followed_live`.
//!
//! Tokens stay strictly in memory and are never printed or written to disk.
//!
//! Usage:
//!   `scripts\build.cmd run --release -p sb-twitch --example twitch_auth -- <client_id> [--revoke]`

use std::thread;
use std::time::{Duration, Instant};

use sb_twitch::{
    HelixClient, PollResult, poll_token, request_device_code, revoke, validate,
};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut client_id: Option<&str> = None;
    let mut should_revoke = false;

    for arg in &args {
        if arg == "--revoke" {
            should_revoke = true;
        } else if client_id.is_none() && !arg.starts_with('-') {
            client_id = Some(arg.as_str());
        } else {
            eprintln!("usage: twitch_auth <client_id> [--revoke]");
            std::process::exit(2);
        }
    }

    let Some(client_id) = client_id else {
        eprintln!("usage: twitch_auth <client_id> [--revoke]");
        std::process::exit(2);
    };

    let device = match request_device_code(client_id) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("device code request failed: {e} ({})", e.user_message_sv());
            std::process::exit(1);
        }
    };

    println!("Open in browser: {}", device.verification_uri);
    println!("Enter code:      {}", device.user_code);
    println!(
        "Waiting for approval (expires in {} s)...",
        device.expires_in.as_secs()
    );

    let deadline = Instant::now() + device.expires_in;
    let mut interval = device.interval.max(Duration::from_secs(1));

    let tokens = loop {
        if Instant::now() >= deadline {
            eprintln!("device code expired before authorization completed");
            std::process::exit(1);
        }
        thread::sleep(interval);

        match poll_token(client_id, &device.device_code) {
            Ok(PollResult::Pending) => {}
            Ok(PollResult::SlowDown) => {
                interval += Duration::from_secs(5);
            }
            Ok(PollResult::Denied) => {
                eprintln!("authorization denied by user");
                std::process::exit(1);
            }
            Ok(PollResult::Expired) => {
                eprintln!("device code expired");
                std::process::exit(1);
            }
            Ok(PollResult::Done(t)) => break t,
            Err(e) => {
                eprintln!("poll failed: {e} ({})", e.user_message_sv());
                std::process::exit(1);
            }
        }
    };

    let validated = match validate(&tokens.access) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("token validation failed: {e} ({})", e.user_message_sv());
            std::process::exit(1);
        }
    };
    println!(
        "Authenticated as {} (id={}, scopes={:?}, expires_in={}s)",
        validated.login,
        validated.user_id,
        validated.scopes,
        validated.expires_in.as_secs()
    );

    let revoke_token = should_revoke.then(|| tokens.access.clone());

    let helix = HelixClient::new(
        client_id.to_string(),
        tokens,
        validated.user_id,
        Box::new(|new_tokens| {
            // Never print access or refresh tokens.
            println!(
                "Tokens refreshed in memory (expires_at_unix={}, scopes={})",
                new_tokens.expires_at_unix,
                new_tokens.scopes.len()
            );
        }),
    );

    match helix.me() {
        Ok(me) => {
            println!(
                "me(): {} ({}) id={} avatar={}",
                me.display_name,
                me.login,
                me.id,
                me.avatar_url.as_deref().unwrap_or("-")
            );
        }
        Err(e) => {
            eprintln!("me() failed: {e} ({})", e.user_message_sv());
            std::process::exit(1);
        }
    }

    match helix.followed_live() {
        Ok(streams) => {
            println!("followed_live(): {} live channel(s)", streams.len());
            for s in &streams {
                println!(
                    "  {:<20} {:>7} | {} | {}",
                    s.login,
                    s.viewers,
                    s.game,
                    s.title.chars().take(60).collect::<String>(),
                );
            }
        }
        Err(e) => {
            eprintln!("followed_live() failed: {e} ({})", e.user_message_sv());
            std::process::exit(1);
        }
    }

    if let Some(access) = revoke_token {
        match revoke(client_id, &access) {
            Ok(()) => println!("Token revoked."),
            Err(e) => {
                eprintln!("revoke failed: {e}");
                std::process::exit(1);
            }
        }
    }
}
