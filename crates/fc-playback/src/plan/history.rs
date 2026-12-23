//! Decoded pictures kept after they were shown or passed over, so that going back to one
//! decodes nothing: stepping back, dragging to and fro, playing the same seconds again.
//!
//! A picture is kept with the presentation time of the one after it, both from the decoder,
//! which proves the times it shows at; nothing is inferred from a frame rate. Pictures are
//! ungraded, so grades, trims and splits leave them valid, and they belong to a [`SourceId`],
//! so another file, proxy or graphics device never gets them.
//!
//! Pictures in memory are bounded by bytes. Ones on the GPU hold a surface of their decoder's
//! fixed pool, so [`super::CursorPool`] keeps only as many as the decoder's reservation leaves
//! over, and lets go of them before anything else needs one.

use std::collections::BTreeMap;
use std::sync::Arc;

use fc_core::Time;
use fc_media::{FrameData, VideoFrame, VideoSessionInfo};

use super::{FrameLease, SourceId};

/// The most pictures kept, however small they are.
const MAX_PICTURES: usize = 1024;

#[derive(Debug)]
enum Held {
    /// In memory, charged by its bytes.
    Memory(VideoFrame, u64),
    /// A surface of the decoder session that reserved it.
    Surface(FrameLease, u64),
}

#[derive(Debug)]
struct Entry {
    held: Held,
    /// When the picture after it shows; `None` for the last of the stream.
    until: Option<Time>,
    /// How it was decoded.
    decoded: Arc<VideoSessionInfo>,
    last_use: u64,
}

/// A picture found in the history.
#[derive(Debug)]
pub(super) struct Found<'a> {
    pub frame: &'a VideoFrame,
    pub until: Option<Time>,
    pub decoded: &'a Arc<VideoSessionInfo>,
}

/// The least recently used pictures go first.
#[derive(Debug, Default)]
pub(super) struct History {
    entries: BTreeMap<(SourceId, Time), Entry>,
    /// Bytes pictures in memory may take; 0 keeps nothing at all.
    budget: u64,
    bytes: u64,
    clock: u64,
}

impl History {
    /// Another budget, applied now. 0 keeps nothing, on the GPU neither.
    pub fn set_budget(&mut self, budget: u64) {
        self.budget = budget;
        if budget == 0 {
            self.clear();
        }
        self.trim();
    }

    pub fn is_on(&self) -> bool {
        self.budget > 0
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    fn bytes(&self) -> u64 {
        self.bytes
    }

    /// The picture `source` shows at `wanted`, if it is kept.
    pub fn find(&mut self, source: SourceId, wanted: Time) -> Option<Found<'_>> {
        let (&(of, _), entry) = self.entries.range_mut(..=(source, wanted)).next_back()?;
        if of != source || entry.until.is_some_and(|until| until <= wanted) {
            return None;
        }
        self.clock += 1;
        entry.last_use = self.clock;
        Some(Found {
            frame: match &entry.held {
                Held::Memory(frame, _) => frame,
                Held::Surface(lease, _) => lease.frame(),
            },
            until: entry.until,
            decoded: &entry.decoded,
        })
    }

    /// Keeps a picture in memory, shown until `until`.
    pub fn keep(
        &mut self,
        source: SourceId,
        frame: &VideoFrame,
        until: Option<Time>,
        decoded: &Arc<VideoSessionInfo>,
    ) {
        let bytes = bytes_of(frame);
        if self.is_on() && bytes <= self.budget {
            let held = Held::Memory(frame.clone(), bytes);
            self.insert(source, frame.pts, until, held, decoded);
        }
    }

    /// Keeps a picture on the GPU, whose surface `owner` reserved.
    pub fn keep_surface(
        &mut self,
        source: SourceId,
        lease: FrameLease,
        owner: u64,
        until: Option<Time>,
        decoded: &Arc<VideoSessionInfo>,
    ) {
        if self.is_on() {
            let pts = lease.frame().pts;
            self.insert(source, pts, until, Held::Surface(lease, owner), decoded);
        }
    }

    fn insert(
        &mut self,
        source: SourceId,
        pts: Time,
        until: Option<Time>,
        held: Held,
        decoded: &Arc<VideoSessionInfo>,
    ) {
        // Of pictures with the same time only the last one ever shows.
        if until.is_some_and(|until| until <= pts) {
            return;
        }
        if let Held::Memory(_, bytes) = held {
            self.bytes += bytes;
        }
        self.clock += 1;
        let entry = Entry {
            held,
            until,
            decoded: Arc::clone(decoded),
            last_use: self.clock,
        };
        if let Some(old) = self.entries.insert((source, pts), entry) {
            self.let_go(&old);
        }
        self.trim();
    }

    /// Lets go of the picture on the GPU used longest ago of those `owner` reserved. Returns
    /// whether there was one.
    pub fn drop_surface(&mut self, owner: u64) -> bool {
        self.drop_oldest(|e| matches!(e.held, Held::Surface(_, o) if o == owner))
    }

    /// Lets go of every picture `owner` reserved the surface of: its decoder closes.
    pub fn drop_owner(&mut self, owner: u64) {
        self.retain_owners(|o| o != owner);
    }

    /// Lets go of the pictures on the GPU whose surface was reserved by one `keep` rejects.
    pub fn retain_owners(&mut self, keep: impl Fn(u64) -> bool) {
        self.entries
            .retain(|_, e| !matches!(e.held, Held::Surface(_, o) if !keep(o)));
    }

    /// Lets go of the pictures of sources `keep` rejects.
    pub fn retain(&mut self, keep: impl Fn(SourceId) -> bool) {
        self.entries.retain(|(source, _), _| keep(*source));
        self.bytes = self.entries.values().map(memory).sum();
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.bytes = 0;
    }

    fn trim(&mut self) {
        while self.bytes > self.budget && self.drop_oldest(|e| matches!(e.held, Held::Memory(..))) {
        }
        while self.entries.len() > MAX_PICTURES && self.drop_oldest(|_| true) {}
    }

    fn drop_oldest(&mut self, which: impl Fn(&Entry) -> bool) -> bool {
        let oldest = self
            .entries
            .iter()
            .filter(|(_, e)| which(e))
            .min_by_key(|(_, e)| e.last_use)
            .map(|(key, _)| *key);
        let Some(entry) = oldest.and_then(|key| self.entries.remove(&key)) else {
            return false;
        };
        self.let_go(&entry);
        true
    }

    fn let_go(&mut self, entry: &Entry) {
        self.bytes -= memory(entry);
    }
}

fn memory(entry: &Entry) -> u64 {
    match entry.held {
        Held::Memory(_, bytes) => bytes,
        Held::Surface(..) => 0,
    }
}

/// What a picture takes in memory, padding of its rows included.
fn bytes_of(frame: &VideoFrame) -> u64 {
    match &frame.data {
        FrameData::Cpu(planes) => (0..planes.plane_count())
            .map(|i| planes.plane(i).len() as u64)
            .sum(),
        FrameData::Gpu(_) => 0,
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::sync::Arc;

    use fc_media::{ChromaSubsampling, ColorTags, CpuPlanes, PixelLayout, Rect};

    use super::*;

    #[derive(Debug)]
    struct Bytes(Vec<u8>);

    impl CpuPlanes for Bytes {
        fn plane_count(&self) -> usize {
            2
        }
        fn plane(&self, index: usize) -> &[u8] {
            // Luma, and half as much chroma.
            let (y, c) = self.0.split_at(self.0.len() * 2 / 3);
            if index == 0 { y } else { c }
        }
        fn stride(&self, _: usize) -> usize {
            1
        }
    }

    pub fn ms(n: i64) -> Time {
        Time::from_ticks(n, fc_core::TimeBase::new(1, 1000))
    }

    /// A picture of `bytes` bytes shown from `pts`.
    pub fn picture(pts: Time, bytes: usize) -> VideoFrame {
        VideoFrame {
            stream: 0,
            pts,
            duration: None,
            width: 1,
            height: 1,
            visible: Rect {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            },
            layout: PixelLayout {
                format: String::new(),
                bit_depth: 8,
                chroma: ChromaSubsampling::Cs420,
                planar: true,
                alpha: false,
            },
            color: ColorTags::UNKNOWN,
            data: FrameData::Cpu(Arc::new(Bytes(vec![0; bytes]))),
        }
    }

    pub fn decoded() -> Arc<VideoSessionInfo> {
        Arc::new(VideoSessionInfo {
            provider: "test",
            decoder: "fake".into(),
            path: fc_media::DecodePath::Software { threads: 1 },
            fallback_reason: None,
        })
    }

    fn found(h: &mut History, source: u32, at: i64) -> Option<Time> {
        h.find(SourceId(source), ms(at)).map(|f| f.frame.pts)
    }

    #[test]
    fn a_picture_is_found_only_while_it_is_proven_to_show() {
        let mut h = History::default();
        h.keep(SourceId(1), &picture(ms(0), 0), Some(ms(40)), &decoded());
        assert_eq!(h.len(), 0, "off until it has a budget");
        h.set_budget(1000);
        // Variable frame rate, with a hole after 90 and nothing after 500.
        h.keep(SourceId(1), &picture(ms(10), 3), Some(ms(40)), &decoded());
        h.keep(SourceId(1), &picture(ms(40), 3), Some(ms(90)), &decoded());
        h.keep(SourceId(1), &picture(ms(500), 3), None, &decoded());
        h.keep(SourceId(3), &picture(ms(0), 3), Some(ms(1000)), &decoded());
        let at = |h: &mut History, t| found(h, 1, t);
        assert_eq!(at(&mut h, 9), None, "before the first");
        assert_eq!(at(&mut h, 10), Some(ms(10)));
        assert_eq!(at(&mut h, 39), Some(ms(10)));
        assert_eq!(at(&mut h, 40), Some(ms(40)));
        assert_eq!(at(&mut h, 90), None, "not decoded: not guessed");
        assert_eq!(at(&mut h, 499), None);
        assert_eq!(at(&mut h, 99_999), Some(ms(500)), "the last one stays");
        assert_eq!(found(&mut h, 2, 20), None, "another source");
        assert_eq!(found(&mut h, 3, 20), Some(ms(0)));
        h.retain(|s| s == SourceId(3));
        assert_eq!((h.len(), h.bytes()), (1, 3));
    }

    #[test]
    fn of_pictures_with_the_same_time_the_last_shows() {
        let mut h = History::default();
        h.set_budget(1000);
        let (first, second) = (picture(ms(20), 3), picture(ms(20), 6));
        h.keep(SourceId(1), &first, Some(ms(20)), &decoded());
        h.keep(SourceId(1), &second, Some(ms(30)), &decoded());
        h.keep(SourceId(1), &first, Some(ms(20)), &decoded());
        assert_eq!((h.len(), h.bytes()), (1, 6));
        assert_eq!(found(&mut h, 1, 25), Some(ms(20)));
        // Decoded again, it replaces itself.
        h.keep(SourceId(1), &second, Some(ms(30)), &decoded());
        assert_eq!((h.len(), h.bytes()), (1, 6));
    }

    #[test]
    fn the_budget_holds_and_the_least_recently_used_go_first() {
        let mut h = History::default();
        h.set_budget(300);
        for n in 0..10 {
            h.keep(
                SourceId(1),
                &picture(ms(n), 90),
                Some(ms(n + 1)),
                &decoded(),
            );
            assert!(h.bytes() <= 300);
        }
        assert_eq!((h.len(), h.bytes()), (3, 270));
        assert_eq!(found(&mut h, 1, 7), Some(ms(7)));
        h.keep(SourceId(1), &picture(ms(20), 90), Some(ms(21)), &decoded());
        assert_eq!(found(&mut h, 1, 8), None, "7 was used since");
        assert_eq!(found(&mut h, 1, 7), Some(ms(7)));
        // Larger than everything it may take: the others stay.
        h.keep(SourceId(1), &picture(ms(30), 301), Some(ms(31)), &decoded());
        assert_eq!(h.len(), 3);
        h.set_budget(100);
        assert_eq!((h.len(), h.bytes()), (1, 90));
        assert_eq!(found(&mut h, 1, 7), Some(ms(7)));
        h.set_budget(0);
        assert_eq!((h.len(), h.bytes()), (0, 0));
    }

    #[test]
    fn small_pictures_are_bounded_by_number() {
        let mut h = History::default();
        h.set_budget(u64::MAX);
        for n in 0..MAX_PICTURES as i64 + 10 {
            h.keep(SourceId(1), &picture(ms(n), 0), Some(ms(n + 1)), &decoded());
        }
        assert_eq!(h.len(), MAX_PICTURES);
        assert_eq!(found(&mut h, 1, 0), None);
    }
}
