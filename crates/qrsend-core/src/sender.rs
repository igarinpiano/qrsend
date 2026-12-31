//! Turns a session's segments into an endless stream of frames.

use std::collections::VecDeque;
use std::io;

use crate::fec::{SegmentEncoder, max_segment_len, source_symbol_count};
use crate::feedback::Feedback;
use crate::frame::{
    Frame, FrameHeader, MAX_SEG_SHIFT, MAX_SYMBOL_SIZE, MAX_U24, META_INDEX, MIN_SEG_SHIFT,
    MIN_SYMBOL_SIZE,
};
use crate::schedule::{ScheduleConfig, Scheduler};

/// Random access to the bytes of each segment (0 = meta).
pub trait SegmentSource {
    fn segment(&mut self, index: u32) -> io::Result<Vec<u8>>;
}

/// Static description of a session as seen on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionLayout {
    pub session_id: u32,
    pub flags: u8,
    pub seg_shift: u8,
    pub meta_len: u32,
    pub body_len: u64,
    pub symbol_size: usize,
}

/// Why a session cannot be sent with a layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum LayoutError {
    /// Every receiver drops frames with symbols of this size (PROTOCOL §3).
    #[error(
        "codes that carry {0} bytes each are outside what QRSend frames allow ({MIN_SYMBOL_SIZE} to {MAX_SYMBOL_SIZE})"
    )]
    SymbolSize(usize),
    /// Segments of `1 << seg_shift` bytes are outside what frames allow.
    #[error(
        "segments of 2^{0} bytes are outside what QRSend frames allow (2^{MIN_SEG_SHIFT} to 2^{MAX_SEG_SHIFT})"
    )]
    SegShift(u8),
    /// More segments than a frame can number.
    #[error("the transfer takes more segments than QRSend frames can number")]
    TooManySegments,
    /// No meta segment: there is always one (the file list).
    #[error("a transfer without a file list")]
    NoMeta,
    /// The meta segment takes more source symbols than one block holds.
    #[error("the file list is too large for codes this small")]
    MetaTooLarge,
    /// A body segment takes more source symbols than one block holds.
    #[error("the segments are too large for codes this small")]
    SegmentTooLarge,
}

impl SessionLayout {
    /// Checks that every frame sent with this layout is one a receiver takes
    /// (PROTOCOL §3, §3.1): a symbol size and a segment size that frames
    /// allow, a segment count that they can number, a meta segment, and no
    /// segment (meta or body) of more source symbols than one RaptorQ block
    /// holds. `only` is the body segments that are sent, as for
    /// [`Sender::new`] (resume): the others are not looked at. A layout that
    /// fails would make codes that no receiver reads, or stop the sender when
    /// it comes to the first segment that does not fit.
    pub fn check(&self, only: Option<&[u32]>) -> Result<(), LayoutError> {
        if !(MIN_SYMBOL_SIZE..=MAX_SYMBOL_SIZE).contains(&self.symbol_size) {
            return Err(LayoutError::SymbolSize(self.symbol_size));
        }
        if !(MIN_SEG_SHIFT..=MAX_SEG_SHIFT).contains(&self.seg_shift) {
            return Err(LayoutError::SegShift(self.seg_shift));
        }
        let seg_count = self.body_len.div_ceil(1u64 << self.seg_shift);
        if seg_count > MAX_U24 as u64 {
            return Err(LayoutError::TooManySegments);
        }
        if self.meta_len == 0 {
            return Err(LayoutError::NoMeta);
        }
        let max = max_segment_len(self.symbol_size);
        if self.meta_len as u64 > max {
            return Err(LayoutError::MetaTooLarge);
        }
        // The longest body segment sent. (All but the last are full, so with
        // every segment sent that is the first.)
        let longest = match only {
            None if seg_count > 0 => self.seg_len(1),
            None => 0,
            Some(only) => only
                .iter()
                .filter(|&&i| (1..=seg_count).contains(&(i as u64)))
                .map(|&i| self.seg_len(i))
                .max()
                .unwrap_or(0),
        };
        if longest as u64 > max {
            return Err(LayoutError::SegmentTooLarge);
        }
        Ok(())
    }

    pub fn seg_count(&self) -> u32 {
        self.body_len.div_ceil(1u64 << self.seg_shift) as u32
    }

    pub fn seg_len(&self, index: u32) -> u32 {
        if index == META_INDEX {
            return self.meta_len;
        }
        let nominal = 1u64 << self.seg_shift;
        let start = (index as u64 - 1) * nominal;
        (self.body_len - start).min(nominal) as u32
    }

    pub fn k(&self, index: u32) -> u32 {
        source_symbol_count(self.seg_len(index), self.symbol_size)
    }

    pub(crate) fn header(&self, seg_index: u32, esi: u32) -> FrameHeader {
        FrameHeader {
            flags: self.flags,
            session_id: self.session_id,
            seg_shift: self.seg_shift,
            seg_count: self.seg_count(),
            seg_index,
            seg_len: self.seg_len(seg_index),
            esi,
        }
    }
}

pub struct Sender<S> {
    layout: SessionLayout,
    source: S,
    scheduler: Scheduler,
    cache: VecDeque<(u32, SegmentEncoder)>,
    cache_size: usize,
    /// The latest feedback from the receiver, while it is answering.
    feedback: Option<Feedback>,
    /// See `set_from_the_end`.
    from_the_end: bool,
}

impl<S: SegmentSource> Sender<S> {
    /// `only` restricts body segments (resume); meta is always sent.
    pub fn new(
        layout: SessionLayout,
        source: S,
        config: ScheduleConfig,
        only: Option<&[u32]>,
    ) -> Self {
        // (A set: looked up once per segment, and both a transfer and a list
        // of what is missing of it can run to millions of segments.)
        let only: Option<std::collections::HashSet<u32>> =
            only.map(|o| o.iter().copied().collect());
        let segments = (1..=layout.seg_count())
            .filter(|i| only.as_ref().is_none_or(|o| o.contains(i)))
            .map(|i| (i, layout.k(i)))
            .collect();
        let cache_size = config.window + 2;
        let meta_k = layout.k(META_INDEX);
        Sender {
            layout,
            source,
            scheduler: Scheduler::new(config, meta_k, segments),
            cache: VecDeque::new(),
            cache_size,
            feedback: None,
            from_the_end: false,
        }
    }

    /// Takes what the receiver reports into account: from now on only what it
    /// still lacks is sent. Returns false for feedback about another session.
    pub fn apply_feedback(&mut self, feedback: Feedback) -> bool {
        if feedback.session_id != self.layout.session_id {
            return false;
        }
        if self.feedback.as_ref() != Some(&feedback) {
            self.scheduler.set_needed(|i| feedback.needs(i));
            self.feedback = Some(feedback);
        }
        self.scheduler.wait_for_receiver(true);
        true
    }

    /// The receiver has not been heard from for a moment (its code is out of
    /// view): keep leaving out what it has, but stop waiting for its answers.
    pub fn receiver_quiet(&mut self) {
        self.scheduler.wait_for_receiver(false);
    }

    /// The receiver has not been heard from for a long time: assume nothing
    /// about what it has.
    pub fn forget_receiver(&mut self) {
        if self.feedback.take().is_some() {
            self.scheduler.forget_receiver();
        }
    }

    /// Sends the body from its end toward its start (see
    /// `Scheduler::set_backwards`).
    pub fn set_backwards(&mut self, backwards: bool) {
        self.scheduler.set_backwards(backwards);
    }

    /// Sends the file list often for now (see `Scheduler::set_meta_urgent`).
    pub fn set_meta_urgent(&mut self, on: bool) {
        self.scheduler.set_meta_urgent(on);
    }

    /// The latest feedback, unless the receiver was forgotten.
    pub fn feedback(&self) -> Option<&Feedback> {
        self.feedback.as_ref()
    }

    /// Source symbols of the whole session (meta included), i.e. the codes a
    /// receiver needs when none is lost.
    pub fn total_symbols(&self) -> u64 {
        (0..=self.layout.seg_count())
            .map(|i| self.layout.k(i) as u64)
            .sum()
    }

    pub fn layout(&self) -> &SessionLayout {
        &self.layout
    }

    pub fn pass(&self) -> u64 {
        self.scheduler.pass()
    }

    pub fn frames_per_pass(&self) -> u64 {
        self.scheduler.frames_per_pass()
    }

    fn encoder(&mut self, index: u32) -> io::Result<&SegmentEncoder> {
        if let Some(pos) = self.cache.iter().position(|(i, _)| *i == index) {
            let entry = self.cache.remove(pos).unwrap();
            self.cache.push_back(entry);
        } else {
            let data = self.source.segment(index)?;
            if data.len() != self.layout.seg_len(index) as usize {
                return Err(io::Error::other(format!(
                    "segment {index} has unexpected length"
                )));
            }
            let enc = SegmentEncoder::new(&data, self.layout.symbol_size);
            if self.cache.len() >= self.cache_size {
                self.cache.pop_front();
            }
            self.cache.push_back((index, enc));
        }
        Ok(&self.cache.back().unwrap().1)
    }

    /// Sends each segment's own (source) symbols last to first instead of
    /// first to last. For a receiver that is continuing: it stopped somewhere
    /// in the usual order, so what it has of a segment is mostly the beginning,
    /// and from the end every symbol is new to it at once. It costs nothing:
    /// they are the same symbols, and a receiver that has none of them is
    /// served just as well. (Not the default, so that senders which know
    /// nothing of their receiver all send alike.)
    pub fn set_from_the_end(&mut self, on: bool) {
        self.from_the_end = on;
    }

    pub fn next_frame(&mut self) -> io::Result<Frame> {
        let slot = self.scheduler.next_slot();
        let k = self.layout.k(slot.seg_index) as u64;
        let j = match self.from_the_end && slot.j < k {
            true => k - 1 - slot.j,
            false => slot.j,
        };
        let (esi, symbol) = self.encoder(slot.seg_index)?.symbol(j);
        Ok(Frame {
            header: self.layout.header(slot.seg_index, esi),
            symbol,
        })
    }
}

/// In-memory segment source (tests, small transfers, WASM).
pub struct MemorySource {
    pub meta: Vec<u8>,
    pub body: Vec<u8>,
    pub seg_shift: u8,
}

impl SegmentSource for MemorySource {
    fn segment(&mut self, index: u32) -> io::Result<Vec<u8>> {
        if index == META_INDEX {
            return Ok(self.meta.clone());
        }
        let nominal = 1usize << self.seg_shift;
        let start = (index as usize - 1) * nominal;
        let end = (start + nominal).min(self.body.len());
        self.body
            .get(start..end)
            .map(<[u8]>::to_vec)
            .ok_or_else(|| io::Error::other("segment out of range"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(symbol_size: usize, meta_len: u32, body_len: u64) -> SessionLayout {
        SessionLayout {
            session_id: 1,
            flags: 0,
            seg_shift: 20,
            meta_len,
            body_len,
            symbol_size,
        }
    }

    #[test]
    fn a_layout_is_checked_against_what_receivers_take() {
        // A usual transfer: 1 MiB segments in codes of 1 kB.
        assert_eq!(layout(1024, 300, 5 << 20).check(None), Ok(()));
        // Codes too small for a frame (QR version 3 with ECC M carries 14
        // bytes): every receiver drops them.
        assert_eq!(
            layout(14, 300, 1000).check(None),
            Err(LayoutError::SymbolSize(14))
        );
        assert_eq!(
            layout(0, 300, 1000).check(None),
            Err(LayoutError::SymbolSize(0))
        );
        // 16 bytes a code is a frame, but a 1 MiB segment is 65536 of them,
        // more than one block holds: the sender used to panic there.
        assert_eq!(layout(16, 300, 1000).check(None), Ok(()));
        assert_eq!(
            layout(16, 300, 1 << 20).check(None),
            Err(LayoutError::SegmentTooLarge)
        );
        // 18 bytes a code (QR version 4 with ECC Q): a body of exactly what
        // one block holds goes, a byte more does not (as the only segment,
        // and as the first of several). 19 bytes hold a full segment.
        let max = max_segment_len(18);
        assert_eq!(layout(18, 300, max).check(None), Ok(()));
        assert_eq!(
            layout(18, 300, max + 1).check(None),
            Err(LayoutError::SegmentTooLarge)
        );
        assert_eq!(
            layout(18, 300, 3 << 20).check(None),
            Err(LayoutError::SegmentTooLarge)
        );
        assert_eq!(layout(19, 300, 3 << 20).check(None), Ok(()));
        assert_eq!(
            layout(16, max_segment_len(16) as u32 + 1, 0).check(None),
            Err(LayoutError::MetaTooLarge)
        );
        // An empty body has no segment at all.
        assert_eq!(layout(16, 300, 0).check(None), Ok(()));
    }

    #[test]
    fn a_resume_is_checked_by_the_segments_it_sends() {
        // 1.1 MB in 1 MiB segments with codes of 18 bytes: the first segment
        // does not fit one block, but the second (about 51 kB) does, and a
        // resume that sends only that one goes.
        let l = layout(18, 300, 1_100_000);
        assert_eq!(l.check(None), Err(LayoutError::SegmentTooLarge));
        assert_eq!(l.check(Some(&[2])), Ok(()));
        assert_eq!(l.check(Some(&[1, 2])), Err(LayoutError::SegmentTooLarge));
        // Only the meta segment, and segments that are not there (the
        // sender leaves them out too).
        assert_eq!(l.check(Some(&[])), Ok(()));
        assert_eq!(l.check(Some(&[0, 3, 99])), Ok(()));
        // The file list is sent with every resume.
        let l = layout(16, max_segment_len(16) as u32 + 1, 1_100_000);
        assert_eq!(l.check(Some(&[2])), Err(LayoutError::MetaTooLarge));
    }

    #[test]
    fn a_layout_is_one_that_frames_can_carry() {
        let shifted = |seg_shift| SessionLayout {
            seg_shift,
            ..layout(1024, 300, 5 << 20)
        };
        assert_eq!(shifted(11).check(None), Err(LayoutError::SegShift(11)));
        assert_eq!(shifted(31).check(None), Err(LayoutError::SegShift(31)));
        assert_eq!(shifted(64).check(None), Err(LayoutError::SegShift(64)));
        assert_eq!(shifted(12).check(None), Ok(()));
        // 2^24 segments of 4 kB: one more than a frame numbers.
        let many = SessionLayout {
            seg_shift: 12,
            ..layout(1024, 300, (MAX_U24 as u64 + 1) << 12)
        };
        assert_eq!(many.check(None), Err(LayoutError::TooManySegments));
        let most = SessionLayout {
            seg_shift: 12,
            ..layout(1024, 300, (MAX_U24 as u64) << 12)
        };
        assert_eq!(most.check(None), Ok(()));
        assert_eq!(layout(1024, 0, 1000).check(None), Err(LayoutError::NoMeta));
    }
}
