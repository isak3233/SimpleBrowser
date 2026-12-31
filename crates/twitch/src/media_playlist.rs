//! Bounded parser for one complete Twitch HLS media playlist snapshot.

use std::{collections::HashMap, fmt, time::Duration};

use crate::hls::parse_attr_list;

pub(crate) const MAX_BYTES: usize = 256 * 1024;
const MAX_SEGMENTS: usize = 512;
const MAX_RANGES: usize = 64;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Content {
    Live,
    Ad,
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ParseError {
    InvalidPlaylist,
    LimitExceeded,
}

pub struct Segment<'a> {
    pub uri: &'a str,
    /// The attributes of the `#EXT-X-MAP` in force: where the init section is that fMP4
    /// segments cannot be decoded without. MPEG-TS has none.
    pub map: Option<&'a str>,
    pub duration: Option<Duration>,
    pub title: &'a str,
    /// UTC Unix milliseconds, inferred from adjacent durations when possible.
    pub program_date_time: Option<i64>,
    pub prefetch: bool,
    pub content: Content,
    pub discontinuity: bool,
}

impl fmt::Debug for Segment<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Segment")
            .field("duration", &self.duration)
            .field("content", &self.content)
            .field("prefetch", &self.prefetch)
            .finish_non_exhaustive()
    }
}

#[derive(Default)]
pub struct DateRange {
    pub id: Option<String>,
    pub class: Option<String>,
    /// UTC Unix milliseconds.
    pub start_date: Option<i64>,
    pub end_date: Option<i64>,
    pub duration: Option<Duration>,
    pub planned_duration: Option<Duration>,
    /// Full X-TV-TWITCH-AD-* keys, including roll type, pod length and position.
    pub ad_attributes: HashMap<String, String>,
    at_segment: usize,
}

impl fmt::Debug for DateRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DateRange")
            .field("duration", &self.duration)
            .field("stitched_ad", &self.stitched_ad())
            .finish_non_exhaustive()
    }
}

impl DateRange {
    pub fn stitched_ad(&self) -> bool {
        self.class.as_deref() == Some("twitch-stitched-ad")
            || !self.ad_attributes.is_empty()
            || self
                .id
                .as_deref()
                .is_some_and(|id| id.to_ascii_lowercase().contains("stitched-ad"))
    }
}

#[derive(Debug)]
pub struct MediaPlaylist<'a> {
    pub media_sequence: u64,
    pub target_duration: Option<Duration>,
    pub segments: Vec<Segment<'a>>,
    pub date_ranges: Vec<DateRange>,
    pub end_list: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EdgeReport {
    pub edge: Content,
    /// Confirmed clean duration from the start of this window to its first ad.
    pub clean_before_ad: Option<Duration>,
    pub trailing_clean_segments: usize,
}

impl MediaPlaylist<'_> {
    pub fn report(&self) -> EdgeReport {
        // A bare prefetch URI promises bytes, but gives no evidence about their content.
        let visible = |s: &&Segment<'_>| !s.prefetch || s.content != Content::Unknown;
        let mut tail = self.segments.iter().rev().filter(visible).peekable();
        let edge = tail.peek().map_or(Content::Unknown, |s| s.content);
        let trailing_clean_segments = tail.take_while(|s| s.content == Content::Live).count();
        let first_ad = self.segments.iter().position(|s| s.content == Content::Ad);
        let clean_before_ad = first_ad.and_then(|i| {
            self.segments[..i]
                .iter()
                .try_fold(Duration::ZERO, |sum, s| {
                    (s.content == Content::Live).then_some(sum + s.duration?)
                })
        });
        EdgeReport {
            edge,
            clean_before_ad,
            trailing_clean_segments,
        }
    }

    pub fn has_any_ad(&self) -> bool {
        self.segments.iter().any(|s| s.content == Content::Ad)
            || self.date_ranges.iter().any(DateRange::stitched_ad)
    }
}

#[derive(Default)]
struct Pending<'a> {
    title: &'a str,
    duration: Option<Duration>,
    time: Option<i64>,
    discontinuity: bool,
    extinf: bool,
}

pub fn parse_media_playlist(text: &str) -> Result<MediaPlaylist<'_>, ParseError> {
    if text.len() > MAX_BYTES {
        return Err(ParseError::LimitExceeded);
    }
    let mut lines = text
        .trim_start_matches('\u{feff}')
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if lines.next() != Some("#EXTM3U") {
        return Err(ParseError::InvalidPlaylist);
    }
    let mut list = MediaPlaylist {
        media_sequence: 0,
        target_duration: None,
        segments: Vec::new(),
        date_ranges: Vec::new(),
        end_list: false,
    };
    let mut pending = Pending::default();
    // Unlike the pending tags it applies to every segment until the next one.
    let mut map = None;
    for line in lines {
        if line.len() > 16 * 1024 {
            return Err(ParseError::LimitExceeded);
        }
        if let Some(value) = line.strip_prefix("#EXTINF:") {
            let (duration, title) = value.split_once(',').unwrap_or((value, ""));
            pending.extinf = true;
            pending.duration = seconds(duration);
            pending.title = title.trim();
        } else if let Some(value) = line.strip_prefix("#EXT-X-TARGETDURATION:") {
            list.target_duration = seconds(value);
        } else if let Some(value) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            list.media_sequence = value.parse().map_err(|_| ParseError::InvalidPlaylist)?;
        } else if let Some(value) = line.strip_prefix("#EXT-X-PROGRAM-DATE-TIME:") {
            pending.time = timestamp(value);
        } else if let Some(value) = line.strip_prefix("#EXT-X-DATERANGE:") {
            update_range(&mut list.date_ranges, value, list.segments.len())?;
        } else if let Some(value) = line.strip_prefix("#EXT-X-MAP:") {
            map = Some(value);
        } else if line == "#EXT-X-DISCONTINUITY" {
            pending.discontinuity = true;
        } else if line == "#EXT-X-ENDLIST" {
            list.end_list = true;
        } else {
            let prefetch = line.strip_prefix("#EXT-X-TWITCH-PREFETCH:");
            if prefetch.is_none() && line.starts_with('#') {
                continue;
            }
            if list.segments.len() == MAX_SEGMENTS {
                return Err(ParseError::LimitExceeded);
            }
            if prefetch.is_none() && !pending.extinf || prefetch.is_some_and(str::is_empty) {
                return Err(ParseError::InvalidPlaylist);
            }
            list.segments.push(Segment {
                uri: prefetch.unwrap_or(line),
                map,
                prefetch: prefetch.is_some(),
                duration: pending.duration,
                title: pending.title,
                program_date_time: pending.time,
                discontinuity: pending.discontinuity,
                content: if pending.title.is_empty() {
                    Content::Unknown
                } else if pending.title.eq_ignore_ascii_case("live") {
                    Content::Live
                } else {
                    Content::Ad
                },
            });
            pending = Pending::default();
        }
    }
    if pending.extinf || list.segments.is_empty() && !list.end_list {
        return Err(ParseError::InvalidPlaylist);
    }
    classify_ranges(&mut list);
    Ok(list)
}

fn update_range(ranges: &mut Vec<DateRange>, text: &str, at: usize) -> Result<(), ParseError> {
    let mut attrs = parse_attr_list(text);
    let id = attrs.remove("ID");
    let existing = id
        .as_ref()
        .and_then(|id| ranges.iter().position(|r| r.id.as_ref() == Some(id)));
    let range = if let Some(i) = existing {
        &mut ranges[i]
    } else {
        if ranges.len() == MAX_RANGES {
            return Err(ParseError::LimitExceeded);
        }
        ranges.push(DateRange {
            id,
            at_segment: at,
            ..DateRange::default()
        });
        ranges.last_mut().expect("just inserted")
    };
    if let Some(class) = attrs.remove("CLASS") {
        range.class = Some(class);
    }
    range.start_date = attrs
        .get("START-DATE")
        .and_then(|v| timestamp(v))
        .or(range.start_date);
    range.end_date = attrs
        .get("END-DATE")
        .and_then(|v| timestamp(v))
        .or(range.end_date);
    range.duration = attrs
        .get("DURATION")
        .and_then(|v| seconds(v))
        .or(range.duration);
    range.planned_duration = attrs
        .get("PLANNED-DURATION")
        .and_then(|v| seconds(v))
        .or(range.planned_duration);
    range.ad_attributes.extend(
        attrs
            .into_iter()
            .filter(|(k, _)| k.starts_with("X-TV-TWITCH-AD-")),
    );
    Ok(())
}

fn classify_ranges(list: &mut MediaPlaylist<'_>) {
    let mut next = None;
    for s in &mut list.segments {
        if s.discontinuity {
            next = None;
        }
        s.program_date_time = s.program_date_time.or(next);
        next = s
            .program_date_time
            .zip(s.duration)
            .map(|(t, d)| t + millis(d));
    }
    next = None;
    for s in list.segments.iter_mut().rev() {
        if s.program_date_time.is_none() {
            s.program_date_time = next.zip(s.duration).map(|(t, d)| t - millis(d));
        }
        next = if s.discontinuity {
            None
        } else {
            s.program_date_time
        };
    }
    for range in list.date_ranges.iter().filter(|r| r.stitched_ad()) {
        let duration = range.duration.or(range.planned_duration);
        let mut offset = Some(0);
        for (i, s) in list.segments.iter_mut().enumerate() {
            let overlaps = if let (Some(t), Some(start)) = (s.program_date_time, range.start_date) {
                let end = range
                    .end_date
                    .or_else(|| duration.map(|d| start + millis(d)));
                end.is_none_or(|end| t < end && start < end)
                    && (t >= start || s.duration.is_some_and(|d| t + millis(d) > start))
            } else if i >= range.at_segment {
                // No common wall clock. Use only the declared length at the tag;
                // an undated, unbounded tag cannot identify subsequent segments.
                let inside = offset.zip(duration).is_some_and(|(o, d)| o < millis(d));
                offset = offset.zip(s.duration).map(|(o, d)| o + millis(d));
                inside
            } else {
                false
            };
            if overlaps {
                s.content = Content::Ad;
            }
        }
    }
}

fn seconds(s: &str) -> Option<Duration> {
    // Twitch segments and ranges are short; cap before doing timestamp arithmetic.
    let n: f64 = s.trim().parse().ok()?;
    (0.0..=86_400.0)
        .contains(&n)
        .then(|| Duration::from_secs_f64(n))
}

fn millis(d: Duration) -> i64 {
    d.as_millis() as i64
}

/// RFC 3339 including fractional seconds and numeric UTC offsets.
fn timestamp(s: &str) -> Option<i64> {
    if !s.is_ascii() || s.len() < 20 {
        return None;
    }
    let num = |s: &str| {
        s.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| s.parse::<i64>().ok())
            .flatten()
    };
    let (year, month, day) = (num(&s[..4])?, num(&s[5..7])?, num(&s[8..10])?);
    let (hour, minute, second) = (num(&s[11..13])?, num(&s[14..16])?, num(&s[17..19])?);
    if &s[4..5] != "-"
        || &s[7..8] != "-"
        || !s[10..11].eq_ignore_ascii_case("T")
        || &s[13..14] != ":"
        || &s[16..17] != ":"
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let month_days = [
        31,
        28 + i64::from(leap),
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    let earlier = month_days.get(..usize::try_from(month - 1).ok()?)?;
    if day == 0 || day > *month_days.get(earlier.len())? {
        return None;
    }
    let y = year - 1;
    let days = 365 * y + y.div_euclid(4) - y.div_euclid(100)
        + y.div_euclid(400)
        + earlier.iter().sum::<i64>()
        + day
        - 1
        - 719_162;
    let mut tail = &s[19..];
    let mut fraction = 0;
    if let Some(rest) = tail.strip_prefix('.') {
        let n = rest.bytes().take_while(u8::is_ascii_digit).count();
        if n == 0 {
            return None;
        }
        for (digit, weight) in rest.bytes().take(n.min(3)).zip([100, 10, 1]) {
            fraction += i64::from(digit - b'0') * weight;
        }
        tail = &rest[n..];
    }
    let offset = if tail.eq_ignore_ascii_case("Z") {
        0
    } else {
        if tail.len() != 6 || &tail[3..4] != ":" {
            return None;
        }
        let sign = match &tail[..1] {
            "+" => 1,
            "-" => -1,
            _ => return None,
        };
        let (h, m) = (num(&tail[1..3])?, num(&tail[4..])?);
        if h > 23 || m > 59 {
            return None;
        }
        sign * (h * 3600 + m * 60)
    };
    Some(((days * 24 + hour) * 3600 + minute * 60 + second - offset) * 1000 + fraction)
}
