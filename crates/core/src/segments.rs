use serde::{Deserialize, Serialize};

/// Default overlap verified on in-session retries when no validator is present (32 KiB).
pub const IN_SESSION_OVERLAP_BYTES: u64 = 32 * 1024;

/// Default overlap verified on `Refresh Expired Link` per segment tail (64 KiB).
pub const REFRESH_OVERLAP_BYTES: u64 = 64 * 1024;

/// Default minimum segment size when splitting initially or stealing work (256 KiB).
pub const DEFAULT_MIN_SEGMENT_SIZE: u64 = 256 * 1024;

/// A contiguous byte range assigned to a single download worker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SegmentRecord {
    pub index: u32,
    pub start: u64,
    /// Inclusive end byte (`None` only for unknown-length single-stream downloads).
    pub end: Option<u64>,
    /// Number of durable bytes written starting from `start`.
    pub downloaded: u64,
    pub completed: bool,
}

impl SegmentRecord {
    pub fn current_offset(&self) -> u64 {
        self.start.saturating_add(self.downloaded)
    }

    pub fn total_len(&self) -> Option<u64> {
        self.end.map(|e| e - self.start + 1)
    }

    pub fn remaining(&self) -> Option<u64> {
        self.total_len()
            .map(|len| len.saturating_sub(self.downloaded))
    }

    pub fn is_done(&self) -> bool {
        if self.completed {
            return true;
        }
        match self.total_len() {
            Some(len) => self.downloaded >= len,
            None => false,
        }
    }
}

/// Plans initial contiguous, non-overlapping segments covering `[0, total_bytes)`.
pub fn plan_initial_segments(
    total_bytes: u64,
    max_connections: u8,
    min_segment_size: u64,
) -> Vec<SegmentRecord> {
    if total_bytes == 0 {
        return vec![SegmentRecord {
            index: 0,
            start: 0,
            end: None,
            downloaded: 0,
            completed: true,
        }];
    }
    let min_seg = min_segment_size.max(1);
    let max_conn = (max_connections.max(1)) as u64;
    let count = (total_bytes / min_seg).clamp(1, max_conn);

    let base = total_bytes / count;
    let rem = total_bytes % count;
    let mut cursor = 0u64;
    let mut out = Vec::with_capacity(count as usize);

    for i in 0..count {
        let len = base + u64::from(i < rem);
        let start = cursor;
        let end = start + len - 1;
        out.push(SegmentRecord {
            index: i as u32,
            start,
            end: Some(end),
            downloaded: 0,
            completed: false,
        });
        cursor = end + 1;
    }
    out
}

/// Computes `(overlap_start, overlap_len)` ending right at `current_offset` (exclusive).
pub fn overlap_range(segment_start: u64, downloaded: u64, max_overlap: u64) -> Option<(u64, u64)> {
    if downloaded == 0 || max_overlap == 0 {
        return None;
    }
    let overlap_len = downloaded.min(max_overlap);
    let overlap_start = segment_start + downloaded - overlap_len;
    Some((overlap_start, overlap_len))
}

/// Attempts dynamic work-stealing by bisecting the remaining bytes of the largest
/// incomplete segment (when remaining >= `2 * min_segment_size`).
///
/// Mutates the donor segment's `end` in place and returns the newly created segment.
pub fn steal_work(
    segments: &mut [SegmentRecord],
    next_index: u32,
    min_segment_size: u64,
) -> Option<SegmentRecord> {
    let min_seg = min_segment_size.max(1);
    let threshold = min_seg.saturating_mul(2);

    let (donor_idx, donor_rem) = segments
        .iter()
        .enumerate()
        .filter_map(|(i, s)| {
            if s.is_done() {
                return None;
            }
            let rem = s.remaining()?;
            (rem >= threshold).then_some((i, rem))
        })
        .max_by_key(|(_, rem)| *rem)?;

    let donor = &mut segments[donor_idx];
    let old_end = donor.end?;
    let current = donor.current_offset();
    let keep = donor_rem / 2;
    let new_start = current + keep;
    if new_start <= current || new_start > old_end {
        return None;
    }
    donor.end = Some(new_start - 1);

    Some(SegmentRecord {
        index: next_index,
        start: new_start,
        end: Some(old_end),
        downloaded: 0,
        completed: false,
    })
}

/// Total durable bytes across all segments.
pub fn total_downloaded(segments: &[SegmentRecord]) -> u64 {
    segments.iter().map(|s| s.downloaded).sum()
}

/// Returns `true` iff every segment covers a known range and is complete.
pub fn all_segments_complete(segments: &[SegmentRecord], total_bytes: Option<u64>) -> bool {
    if segments.is_empty() {
        return false;
    }
    if total_bytes == Some(0) {
        return segments.iter().all(|s| s.completed);
    }
    if !segments.iter().all(SegmentRecord::is_done) {
        return false;
    }
    match total_bytes {
        Some(total) => total_downloaded(segments) == total,
        None => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn steal_work_preserves_exact_coverage() {
        let mut segs = plan_initial_segments(2 * 1024 * 1024, 1, DEFAULT_MIN_SEGMENT_SIZE);
        let stolen = steal_work(&mut segs, 1, DEFAULT_MIN_SEGMENT_SIZE).expect("should split");
        segs.push(stolen);
        segs.sort_by_key(|s| s.start);

        assert_eq!(segs[0].start, 0);
        assert_eq!(segs[0].end.unwrap() + 1, segs[1].start);
        assert_eq!(segs[1].end.unwrap() + 1, 2 * 1024 * 1024);
    }

    #[test]
    fn overlap_range_clamps_to_downloaded() {
        assert_eq!(overlap_range(100, 0, 64), None);
        assert_eq!(overlap_range(100, 20, 64), Some((100, 20)));
        assert_eq!(overlap_range(100, 200, 64), Some((236, 64)));
    }

    proptest! {
        #[test]
        fn planned_segments_tile_range_without_gaps_or_overlaps(
            total in 1u64..50_000_000u64,
            conns in 1u8..=16u8,
            min_seg in 1u64..2_000_000u64,
        ) {
            let segs = plan_initial_segments(total, conns, min_seg);
            prop_assert!(!segs.is_empty());
            prop_assert!(segs.len() <= conns as usize);
            prop_assert_eq!(segs[0].start, 0);
            let mut expected_next = 0u64;
            for seg in &segs {
                prop_assert_eq!(seg.start, expected_next);
                let end = seg.end.unwrap();
                prop_assert!(end >= seg.start);
                expected_next = end + 1;
            }
            prop_assert_eq!(expected_next, total);
        }

        #[test]
        fn work_stealing_keeps_exact_partition(
            total in 1024u64..10_000_000u64,
            conns in 1u8..=8u8,
            min_seg in 256u64..100_000u64,
        ) {
            let mut segs = plan_initial_segments(total, conns, min_seg);
            let next_idx = segs.len() as u32;
            if let Some(stolen) = steal_work(&mut segs, next_idx, min_seg) {
                segs.push(stolen);
            }
            segs.sort_by_key(|s| s.start);
            let mut expected = 0u64;
            for s in &segs {
                prop_assert_eq!(s.start, expected);
                let end = s.end.unwrap();
                prop_assert!(end >= s.start);
                expected = end + 1;
            }
            prop_assert_eq!(expected, total);
        }
    }
}
