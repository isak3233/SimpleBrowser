//! Command line front end for trying `sb-twitch` against the real services.
//!
//! `scripts\build.cmd run --release -p sb-twitch --example twitch_cli -- top`

use std::collections::{BTreeMap, BTreeSet};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use sb_twitch::*;

const USAGE: &str = "usage: twitch_cli <command>
  route <url>
  channel <login>
  top
  categories
  category <slug>
  search <term>
  playback <login>
  badges <login>
  emotes <login>
  chat <login> <seconds>
  image <url>
  ram <login> [images]";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args[..] {
        ["route", url] => {
            match parse_route(url) {
                Some(route) => println!("{route:?} -> {}", canonical_url(&route)),
                None => println!("web page"),
            }
            Ok(())
        }
        ["channel", login] => channel(login),
        ["top"] => TwitchClient::new().top_streams(12).map(print_cards),
        ["categories"] => TwitchClient::new().top_categories(12).map(print_categories),
        ["category", slug] => TwitchClient::new().category_streams(slug, 12).map(print_cards),
        ["search", term] => TwitchClient::new().search(term, 8).map(print_cards),
        ["playback", login] => playback(login),
        ["badges", login] => badges(login),
        ["emotes", login] => emotes(login),
        ["chat", login, seconds] => chat(login, seconds.parse().unwrap_or(30)),
        ["image", url] => {
            images(&BTreeSet::from([url.to_string()]), 440, 248);
            Ok(())
        }
        ["ram", login] => ram(login, false),
        ["ram", login, "images"] => ram(login, true),
        _ => {
            eprintln!("{USAGE}");
            std::process::exit(2);
        }
    };
    if let Err(e) = result {
        println!("error: {e} ({})", e.user_message_sv());
        std::process::exit(1);
    }
}

fn channel(login: &str) -> Result<(), TwitchError> {
    let start = Instant::now();
    let info = TwitchClient::new().channel(login)?;
    println!("{info:#?}\n{} ms", start.elapsed().as_millis());
    Ok(())
}

fn print_categories(categories: Vec<Category>) {
    for c in &categories {
        println!(
            "{:<30} {:>8} | {} | tags={:?} | art: {}",
            c.slug,
            c.viewers,
            c.name,
            c.tags,
            c.box_art_url.as_deref().unwrap_or("-"),
        );
    }
    println!("{} categor(y/ies)", categories.len());
}

fn print_cards(cards: Vec<StreamCard>) {
    for c in &cards {
        println!(
            "{:<20} {:>7} {} | {} | {} | thumbnail: {}",
            c.login,
            c.viewers,
            if c.live { "live" } else { "off " },
            c.game,
            c.title.chars().take(50).collect::<String>(),
            c.thumbnail_url.as_deref().unwrap_or("-"),
        );
    }
    println!("{} result(s)", cards.len());
}

fn playback(login: &str) -> Result<(), TwitchError> {
    let playback = TwitchClient::new().playback(login)?;
    println!("{:?}", playback.identity);
    let qualities = playback.qualities;
    for q in &qualities {
        let host = q.url.split('/').nth(2).unwrap_or("?");
        println!(
            "{:<12} {:<18} {:>4}p{:<3} {:>9} bit/s source={} audio_only={} {} [{host}]",
            q.id, q.name, q.height, q.fps, q.bandwidth, q.is_source, q.audio_only, q.codecs
        );
    }
    // The media playlist behind each variant must be fetchable.
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .tls_config(
            ureq::tls::TlsConfig::builder()
                .provider(ureq::tls::TlsProvider::NativeTls)
                .root_certs(ureq::tls::RootCerts::PlatformVerifier)
                .build(),
        )
        .timeout_global(Some(Duration::from_secs(15)))
        .build()
        .into();
    for q in &qualities {
        match agent
            .get(&q.url)
            .call()
            .and_then(|r| r.into_body().read_to_string())
        {
            Ok(body) => println!(
                "  {}: {} bytes, {} segments, playlist={}",
                q.id,
                body.len(),
                body.lines().filter(|l| l.starts_with("#EXTINF")).count(),
                body.starts_with("#EXTM3U")
            ),
            Err(e) => println!("  {}: fetch failed: {e}", q.id),
        }
    }
    Ok(())
}

fn badges(login: &str) -> Result<(), TwitchError> {
    let map = TwitchClient::new().badges(login)?;
    println!("{} badges", map.len());
    for ((set, version), url) in map
        .iter()
        .filter(|((s, _), _)| ["moderator", "subscriber", "broadcaster"].contains(s))
    {
        println!("  {set}/{version} {url}");
    }
    let sample = map.iter().take(20).map(|(_, url)| url.to_string()).collect();
    images(&sample, 18, 18);
    Ok(())
}

fn provider(url: &str) -> &str {
    url.split('/').nth(2).unwrap_or("?")
}

fn emotes(login: &str) -> Result<(), TwitchError> {
    let client = TwitchClient::new();
    let info = client.channel(login)?;
    let start = Instant::now();
    let map = client.third_party_emotes(&info.id);
    let took = start.elapsed().as_millis();
    let mut by_host: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (_, url) in map.iter() {
        by_host.entry(provider(url)).or_default().push(url);
    }
    println!("{} emotes in {took} ms", map.len());
    let mut sample = BTreeSet::new();
    for (host, urls) in &by_host {
        println!("  {host}: {} e.g. {}", urls.len(), urls[0]);
        sample.extend(urls.iter().step_by(urls.len() / 25 + 1).map(|u| u.to_string()));
    }
    images(&sample, 28, 28);
    Ok(())
}

/// Loads `urls` through an [`ImageLoader`] and reports the outcome per host.
fn images(urls: &BTreeSet<String>, max_w: u32, max_h: u32) {
    let (tx, rx) = mpsc::channel();
    let loader = ImageLoader::new(
        64 * 1024 * 1024,
        Box::new(move |url| {
            let _ = tx.send(url);
        }),
    );
    let start = Instant::now();
    for url in urls {
        loader.request(url, max_w, max_h);
    }
    let mut ok: BTreeMap<String, usize> = BTreeMap::new();
    let mut failed = Vec::new();
    for _ in 0..urls.len() {
        let Ok(url) = rx.recv_timeout(Duration::from_secs(30)) else {
            println!("  timed out waiting for images");
            break;
        };
        match loader.request(&url, max_w, max_h) {
            Some(image) => {
                if urls.len() == 1 {
                    let clear = image.data.chunks(4).filter(|p| p[3] < 255).count();
                    println!(
                        "  {}x{}, {clear} pixels not opaque",
                        image.width, image.height
                    );
                }
                *ok.entry(provider(&url).to_string()).or_default() += 1;
            }
            None => failed.push(url),
        }
    }
    println!(
        "images: {ok:?} ok, {} failed, {} ms",
        failed.len(),
        start.elapsed().as_millis()
    );
    for url in failed.iter().take(5) {
        println!("  failed: {url}");
    }
}

fn connect(login: &str) -> (ChatConnection, mpsc::Receiver<ChatEvent>) {
    let (tx, rx) = mpsc::channel();
    let conn = ChatConnection::connect(
        login,
        Box::new(move |event| {
            let _ = tx.send(event);
        }),
    );
    (conn, rx)
}

#[derive(Default)]
struct ChatStats {
    messages: usize,
    system: usize,
    actions: usize,
    replies: usize,
    twitch_emotes: usize,
    third_party: usize,
    /// Twitch emotes not delimited by spaces: a sign of wrong index arithmetic.
    misaligned: usize,
    /// Twitch emotes preceded by a character outside the BMP (emoji and such).
    after_emoji: usize,
    badges: usize,
    unknown_badges: usize,
}

fn render(fragments: &[Fragment]) -> String {
    fragments
        .iter()
        .map(|f| match f {
            Fragment::Text(t) => t.clone(),
            Fragment::Emote { id, name } => format!("[{name}#{id}]"),
            Fragment::ImageEmote { name, .. } => format!("{{{name}}}"),
        })
        .collect()
}

fn plain(fragment: &Fragment) -> &str {
    match fragment {
        Fragment::Text(t) => t,
        Fragment::Emote { name, .. } | Fragment::ImageEmote { name, .. } => name,
    }
}

fn chat(login: &str, seconds: u64) -> Result<(), TwitchError> {
    let client = TwitchClient::new();
    let info = client.channel(login)?;
    let badge_map = client.badges(login)?;
    let emote_map = client.third_party_emotes(&info.id);
    println!(
        "{} badges, {} third-party emotes",
        badge_map.len(),
        emote_map.len()
    );

    let (conn, rx) = connect(login);
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let mut stats = ChatStats::default();
    let mut printed = 0;
    let mut samples = BTreeSet::new();
    while let Ok(event) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        let ChatEvent::Message(mut msg) = event else {
            println!("event: {event:?}");
            continue;
        };
        apply_third_party(&mut msg, &emote_map);
        stats.messages += 1;
        stats.system += usize::from(msg.system_text.is_some());
        stats.actions += usize::from(msg.is_action);
        stats.replies += usize::from(msg.reply_to.is_some());
        for (set, version) in &msg.badges {
            match badge_map.get(set, version) {
                Some(url) => {
                    stats.badges += 1;
                    if samples.len() < 150 {
                        samples.insert(url.to_string());
                    }
                }
                None => stats.unknown_badges += 1,
            }
        }
        let mut before = String::new();
        let mut emoji_case = false;
        for (i, fragment) in msg.fragments.iter().enumerate() {
            match fragment {
                Fragment::Emote { id, .. } => {
                    stats.twitch_emotes += 1;
                    let after = msg.fragments.get(i + 1).map(plain).unwrap_or("");
                    let spaced = (before.is_empty() || before.ends_with(char::is_whitespace))
                        && (after.is_empty() || after.starts_with(char::is_whitespace));
                    stats.misaligned += usize::from(!spaced);
                    if before.chars().any(|c| c.len_utf16() == 2) {
                        stats.after_emoji += 1;
                        emoji_case = true;
                    }
                    if samples.len() < 150 {
                        samples.insert(twitch_emote_url(id));
                    }
                }
                Fragment::ImageEmote { url, .. } => {
                    stats.third_party += 1;
                    if samples.len() < 150 {
                        samples.insert(url.clone());
                    }
                }
                Fragment::Text(_) => {}
            }
            before.push_str(plain(fragment));
        }
        let has_emote = msg.fragments.iter().any(|f| !matches!(f, Fragment::Text(_)));
        if emoji_case || (has_emote && printed < 8) {
            printed += 1;
            println!("  {}", render(&msg.fragments));
        }
    }
    let dropping = Instant::now();
    drop(conn);
    println!("drop took {:?}", dropping.elapsed());
    println!(
        "messages={} system={} actions={} replies={} twitch_emotes={} third_party={} \
         misaligned={} after_emoji={} badges={} unknown_badges={}",
        stats.messages,
        stats.system,
        stats.actions,
        stats.replies,
        stats.twitch_emotes,
        stats.third_party,
        stats.misaligned,
        stats.after_emoji,
        stats.badges,
        stats.unknown_badges
    );
    images(&samples, 28, 28);
    Ok(())
}

/// Private working set and private commit of this process, in KiB.
fn memory() -> (usize, usize) {
    use windows::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX2,
    };
    use windows::Win32::System::Threading::GetCurrentProcess;

    let mut counters = PROCESS_MEMORY_COUNTERS_EX2::default();
    let size = size_of::<PROCESS_MEMORY_COUNTERS_EX2>() as u32;
    // SAFETY: the buffer is a PROCESS_MEMORY_COUNTERS_EX2 and `size` says so.
    let ok = unsafe {
        GetProcessMemoryInfo(
            GetCurrentProcess(),
            (&raw mut counters).cast::<PROCESS_MEMORY_COUNTERS>(),
            size,
        )
    };
    match ok {
        Ok(()) => (
            counters.PrivateWorkingSetSize / 1024,
            counters.PrivateUsage / 1024,
        ),
        Err(_) => (0, 0),
    }
}

fn report(label: &str) {
    let (working_set, commit) = memory();
    println!("{label:<34} private WS {working_set:>6} KiB   commit {commit:>6} KiB");
}

fn ram(login: &str, with_images: bool) -> Result<(), TwitchError> {
    report("start");
    let client = TwitchClient::new();
    let info = client.channel(login)?;
    report("after channel (TLS loaded)");
    let badge_map = client.badges(login)?;
    let emote_map = client.third_party_emotes(&info.id);
    report("after badges and emotes");
    println!("  {} badges, {} emotes", badge_map.len(), emote_map.len());

    let loader = ImageLoader::new(8 * 1024 * 1024, Box::new(|_| {}));
    let (conn, rx) = connect(login);
    let start = Instant::now();
    let mut messages = 0;
    let mut urls = BTreeSet::new();
    for tick in 1..=6 {
        while let Some(left) = (Duration::from_secs(tick * 10)).checked_sub(start.elapsed()) {
            let Ok(event) = rx.recv_timeout(left) else {
                break;
            };
            let ChatEvent::Message(mut msg) = event else {
                continue;
            };
            apply_third_party(&mut msg, &emote_map);
            messages += 1;
            if !with_images {
                continue;
            }
            let badges = msg
                .badges
                .iter()
                .filter_map(|(s, v)| badge_map.get(s, v))
                .map(str::to_string);
            let emotes = msg.fragments.iter().filter_map(|f| match f {
                Fragment::Emote { id, .. } => Some(twitch_emote_url(id)),
                Fragment::ImageEmote { url, .. } => Some(url.clone()),
                Fragment::Text(_) => None,
            });
            for url in badges.chain(emotes) {
                loader.request(&url, 28, 28);
                urls.insert(url);
            }
        }
        report(&format!("chat {}0 s, {messages} messages", tick));
    }
    if with_images {
        let cached: usize = urls
            .iter()
            .filter_map(|u| loader.request(u, 28, 28))
            .map(|i| i.data.len())
            .sum();
        println!(
            "  {} distinct images, {} KiB of pixels cached",
            urls.len(),
            cached / 1024
        );
    }
    drop(conn);
    loader.clear();
    // Longer than the idle time of the image workers.
    thread::sleep(Duration::from_secs(12));
    report("after drop, clear and 12 s idle");
    release_idle();
    report("after release_idle");
    Ok(())
}
