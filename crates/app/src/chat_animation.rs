//! One shared frame sequence per URL. Weak token models let trimmed or replaced rows drop normally.
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};

use sb_twitch::AnimatedRgba;
use slint::{Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, VecModel};

use crate::{ChatLine, ChatToken};

const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;
const MAX_CLIPS: usize = 128;

/// The persistent list keeps poster frames. Only delegates materialized by the virtualized
/// ListView own playback models, so scrolling a row away releases its animation subscription.
#[derive(Clone)]
pub(super) struct ChatRow {
    pub line: ChatLine,
    pub animated_tokens: Vec<(usize, String)>,
}

impl ChatRow {
    pub(super) fn present(mut self, animations: &RefCell<ChatAnimations>) -> ChatLine {
        if !self.animated_tokens.is_empty() {
            let tokens = Rc::new(VecModel::from(self.line.tokens.iter().collect::<Vec<_>>()));
            let mut animations = animations.borrow_mut();
            for (index, url) in self.animated_tokens {
                animations.attach(&url, &tokens, index);
            }
            self.line.tokens = ModelRc::from(tokens);
        }
        self.line
    }
}

#[derive(Default)]
pub(super) struct ChatAnimations {
    clips: HashMap<String, Clip>,
}

struct Clip {
    frames: Vec<Image>,
    // Exclusive end of each frame relative to the beginning of a loop.
    ends: Vec<Duration>,
    bytes: usize,
    start: Instant,
    current: usize,
    tokens: Vec<(Weak<VecModel<ChatToken>>, usize)>,
}

impl Clip {
    fn frame_at(&self, elapsed: Duration) -> (usize, Duration) {
        // The decoder caps both the number of frames and each frame's delay.
        let cycle = self.ends.last().unwrap().as_nanos();
        let phase = Duration::from_nanos((elapsed.as_nanos() % cycle) as u64);
        let index = self.ends.partition_point(|end| *end <= phase);
        (index, self.ends[index] - phase)
    }
}

impl ChatAnimations {
    pub(super) fn contains(&self, url: &str) -> bool {
        self.clips.contains_key(url)
    }

    /// Counters for the test script's `dump`.
    pub(super) fn dump_json(&self) -> serde_json::Value {
        serde_json::json!({
            "clips": self.clips.len(),
            "bytes": self.clips.values().map(|clip| clip.bytes).sum::<usize>(),
            "visible_tokens": self
                .clips
                .values()
                .flat_map(|clip| &clip.tokens)
                .filter(|(model, _)| model.strong_count() > 0)
                .count(),
        })
    }

    pub(super) fn is_empty(&self) -> bool {
        self.clips.is_empty()
    }

    pub(super) fn clear(&mut self) {
        self.clips.clear();
    }

    pub(super) fn retain(&mut self, urls: &HashSet<String>) {
        self.clips.retain(|url, _| urls.contains(url));
    }

    pub(super) fn detach_all(&mut self) {
        for clip in self.clips.values_mut() {
            clip.tokens.clear();
        }
    }

    pub(super) fn insert(&mut self, url: &str, animation: &AnimatedRgba, first: &Image) {
        let bytes = animation.byte_len();
        let used: usize = self.clips.values().map(|clip| clip.bytes).sum();
        if self.clips.len() >= MAX_CLIPS || bytes > MAX_FRAME_BYTES - used {
            return; // The ordinary image cache still holds the poster frame.
        }
        let mut frames = vec![first.clone()];
        frames.extend(animation.frames.iter().skip(1).map(|rgba| {
            Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
                &rgba.data,
                rgba.width,
                rgba.height,
            ))
        }));
        let mut total = Duration::ZERO;
        let ends = animation
            .delays_ms
            .iter()
            .map(|delay| {
                total += Duration::from_millis(u64::from(*delay));
                total
            })
            .collect();
        self.clips.insert(
            url.to_owned(),
            Clip {
                frames,
                ends,
                bytes,
                start: Instant::now(),
                current: 0,
                tokens: Vec::new(),
            },
        );
    }

    fn attach(&mut self, url: &str, model: &Rc<VecModel<ChatToken>>, index: usize) {
        if let Some(clip) = self.clips.get_mut(url) {
            clip.tokens.retain(|(model, _)| model.strong_count() > 0);
            if clip.tokens.is_empty() {
                clip.start = Instant::now();
                clip.current = 0;
            } else if clip.current != 0
                && let Some(mut token) = model.row_data(index)
            {
                token.image = clip.frames[clip.current].clone();
                model.set_row_data(index, token);
            }
            clip.tokens.push((Rc::downgrade(model), index));
        }
    }

    pub(super) fn advance(&mut self, now: Instant) -> Option<Instant> {
        let mut next = None;
        for clip in self.clips.values_mut() {
            let (index, remaining) = clip.frame_at(now.saturating_duration_since(clip.start));
            clip.tokens.retain(|(model, row)| {
                let Some(model) = model.upgrade() else {
                    return false;
                };
                if index != clip.current
                    && let Some(mut token) = model.row_data(*row)
                {
                    token.image = clip.frames[index].clone();
                    model.set_row_data(*row, token);
                }
                true
            });
            clip.current = index;
            if !clip.tokens.is_empty() {
                let deadline = now + remaining;
                next = Some(next.map_or(deadline, |old: Instant| old.min(deadline)));
            }
        }
        next
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sb_twitch::Rgba;

    fn animation() -> AnimatedRgba {
        AnimatedRgba {
            frames: vec![
                Rgba {
                    width: 1,
                    height: 1,
                    data: vec![255; 4]
                };
                2
            ],
            delays_ms: vec![30, 110],
        }
    }

    #[test]
    fn deadlines_follow_frame_delays_and_skip_missed_loops() {
        let mut cache = ChatAnimations::default();
        cache.insert("a", &animation(), &Image::default());
        let model = Rc::new(VecModel::from(vec![ChatToken::default(); 2]));
        cache.attach("a", &model, 1);
        let start = cache.clips["a"].start;
        for (elapsed, frame, deadline) in [(0, 0, 30), (30, 1, 140), (451, 1, 560), (560, 0, 590)] {
            assert_eq!(
                cache.advance(start + Duration::from_millis(elapsed)),
                Some(start + Duration::from_millis(deadline))
            );
            assert_eq!(cache.clips["a"].current, frame);
            assert_eq!(
                model.row_data(1).unwrap().image,
                cache.clips["a"].frames[frame]
            );
            assert_eq!(model.row_data(0).unwrap().image, Image::default());
        }
        drop(model);
        assert_eq!(cache.advance(start + Duration::from_secs(1)), None);
    }

    #[test]
    fn only_materialized_chat_rows_subscribe_and_the_poster_stays_unchanged() {
        let animations = RefCell::new(ChatAnimations::default());
        animations
            .borrow_mut()
            .insert("a", &animation(), &Image::default());
        let row = ChatRow {
            line: ChatLine {
                tokens: ModelRc::from([ChatToken::default()]),
                ..Default::default()
            },
            animated_tokens: vec![(0, "a".into())],
        };
        assert_eq!(animations.borrow_mut().advance(Instant::now()), None);
        let visible = row.clone().present(&animations);
        let start = animations.borrow().clips["a"].start;
        let now = start + Duration::from_millis(40);
        assert!(animations.borrow_mut().advance(now).is_some());
        assert_ne!(visible.tokens.row_data(0).unwrap().image, Image::default());
        assert_eq!(row.line.tokens.row_data(0).unwrap().image, Image::default());
        let second = row.clone().present(&animations);
        assert_eq!(
            visible.tokens.row_data(0).unwrap().image,
            second.tokens.row_data(0).unwrap().image
        );
        drop((visible, second));
        assert_eq!(animations.borrow_mut().advance(now), None);
    }

    #[test]
    fn full_cache_keeps_new_emotes_static_until_space_is_released() {
        let mut cache = ChatAnimations::default();
        cache.insert("a", &animation(), &Image::default());
        cache.clips.get_mut("a").unwrap().bytes = MAX_FRAME_BYTES;
        cache.insert("b", &animation(), &Image::default());
        assert!(!cache.contains("b"));
        cache.retain(&HashSet::new());
        cache.insert("b", &animation(), &Image::default());
        assert!(cache.contains("b"));
        assert_eq!(cache.advance(Instant::now()), None);
    }
}
