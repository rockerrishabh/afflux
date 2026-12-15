use crate::ids::{DownloadId, Generation, SegmentId};
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum SegmentError {
    #[error("stale generation: expected {expected:?}, got {actual:?}")]
    StaleGeneration {
        expected: Generation,
        actual: Generation,
    },
    #[error(
        "write outside authorized range [{start}, {end_exclusive}): offset={offset}, len={len}"
    )]
    OutOfRange {
        start: u64,
        end_exclusive: u64,
        offset: u64,
        len: usize,
    },
    #[error("non-contiguous or backward write: expected offset {expected}, got {actual}")]
    NonContiguousWrite { expected: u64, actual: u64 },
    #[error(
        "invalid segment bounds: start={start}, end_exclusive={end_exclusive}, cursor={committed_cursor}"
    )]
    InvalidBounds {
        start: u64,
        end_exclusive: u64,
        committed_cursor: u64,
    },
    #[error(
        "split point {split_at} is not strictly inside remaining range ({min_exclusive}, {end_exclusive})"
    )]
    CannotSplit {
        split_at: u64,
        min_exclusive: u64,
        end_exclusive: u64,
    },
}

/// Fenced half-open range `[start, end_exclusive)` owned by a single segment worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SegmentLease {
    pub download_id: DownloadId,
    pub segment_id: SegmentId,
    pub generation: Generation,
    pub start: u64,
    pub end_exclusive: u64,
    pub committed_cursor: u64,
}

impl SegmentLease {
    pub fn new(
        download_id: DownloadId,
        segment_id: SegmentId,
        generation: Generation,
        start: u64,
        end_exclusive: u64,
        committed_cursor: u64,
    ) -> Result<Self, SegmentError> {
        if start > end_exclusive || committed_cursor < start || committed_cursor > end_exclusive {
            return Err(SegmentError::InvalidBounds {
                start,
                end_exclusive,
                committed_cursor,
            });
        }
        Ok(Self {
            download_id,
            segment_id,
            generation,
            start,
            end_exclusive,
            committed_cursor,
        })
    }

    #[must_use]
    pub fn remaining(&self) -> u64 {
        self.end_exclusive.saturating_sub(self.committed_cursor)
    }

    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.committed_cursor == self.end_exclusive
    }

    /// Validates an incoming write against generation and authorized half-open bounds.
    pub fn authorize_write(
        &self,
        generation: Generation,
        offset: u64,
        len: usize,
        expected_cursor: u64,
    ) -> Result<u64, SegmentError> {
        if generation != self.generation {
            return Err(SegmentError::StaleGeneration {
                expected: self.generation,
                actual: generation,
            });
        }
        if offset != expected_cursor {
            return Err(SegmentError::NonContiguousWrite {
                expected: expected_cursor,
                actual: offset,
            });
        }
        let Some(write_end) = offset.checked_add(len as u64) else {
            return Err(SegmentError::OutOfRange {
                start: self.start,
                end_exclusive: self.end_exclusive,
                offset,
                len,
            });
        };
        if offset < self.start || write_end > self.end_exclusive {
            return Err(SegmentError::OutOfRange {
                start: self.start,
                end_exclusive: self.end_exclusive,
                offset,
                len,
            });
        }
        Ok(write_end)
    }

    /// Splits the unacknowledged tail strictly ahead of `acknowledged_or_buffered_cursor`.
    pub fn split_at(
        &mut self,
        acknowledged_or_buffered_cursor: u64,
        split_at: u64,
        new_segment_id: SegmentId,
    ) -> Result<SegmentLease, SegmentError> {
        if acknowledged_or_buffered_cursor < self.committed_cursor
            || acknowledged_or_buffered_cursor > self.end_exclusive
        {
            return Err(SegmentError::InvalidBounds {
                start: self.start,
                end_exclusive: self.end_exclusive,
                committed_cursor: acknowledged_or_buffered_cursor,
            });
        }
        if split_at <= acknowledged_or_buffered_cursor || split_at >= self.end_exclusive {
            return Err(SegmentError::CannotSplit {
                split_at,
                min_exclusive: acknowledged_or_buffered_cursor,
                end_exclusive: self.end_exclusive,
            });
        }

        let old_end = self.end_exclusive;
        self.end_exclusive = split_at;
        SegmentLease::new(
            self.download_id,
            new_segment_id,
            self.generation,
            split_at,
            old_end,
            split_at,
        )
    }
}

/// Partitions `[0, total_len)` into up to `parts` static half-open segments.
#[must_use]
pub fn partition_static(
    download_id: DownloadId,
    generation: Generation,
    total_len: u64,
    parts: u32,
) -> Vec<SegmentLease> {
    if total_len == 0 || parts == 0 {
        return Vec::new();
    }
    let parts = (parts as u64).min(total_len);
    let base = total_len / parts;
    let rem = total_len % parts;

    let mut out = Vec::with_capacity(parts as usize);
    let mut cursor = 0u64;
    for idx in 0..parts {
        let size = base + u64::from(idx < rem);
        let end = cursor + size;
        out.push(SegmentLease {
            download_id,
            segment_id: SegmentId(idx as u32),
            generation,
            start: cursor,
            end_exclusive: end,
            committed_cursor: cursor,
        });
        cursor = end;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn rejects_stale_generation_and_out_of_range() {
        let lease =
            SegmentLease::new(DownloadId(1), SegmentId(0), Generation(2), 100, 200, 100).unwrap();

        assert_eq!(
            lease.authorize_write(Generation(1), 100, 10, 100),
            Err(SegmentError::StaleGeneration {
                expected: Generation(2),
                actual: Generation(1),
            })
        );
        assert_eq!(
            lease.authorize_write(Generation(2), 195, 10, 195),
            Err(SegmentError::OutOfRange {
                start: 100,
                end_exclusive: 200,
                offset: 195,
                len: 10,
            })
        );
        assert_eq!(lease.authorize_write(Generation(2), 100, 50, 100), Ok(150));
    }

    proptest! {
        #[test]
        fn static_partition_covers_exact_range_without_gaps_or_overlaps(
            total_len in 1u64..10_000_000,
            parts in 1u32..32
        ) {
            let segs = partition_static(DownloadId(1), Generation(1), total_len, parts);
            prop_assert!(!segs.is_empty());
            prop_assert_eq!(segs.first().unwrap().start, 0);
            prop_assert_eq!(segs.last().unwrap().end_exclusive, total_len);
            for w in segs.windows(2) {
                prop_assert_eq!(w[0].end_exclusive, w[1].start);
                prop_assert!(w[0].start < w[0].end_exclusive);
            }
        }

        #[test]
        fn split_preserves_disjoint_coverage(
            total_len in 4u64..1_000_000,
            buffered_frac in 0.0f64..0.5,
            split_frac in 0.51f64..0.99
        ) {
            let mut left = SegmentLease::new(
                DownloadId(1),
                SegmentId(0),
                Generation(1),
                0,
                total_len,
                0,
            ).unwrap();
            let buffered = ((total_len as f64) * buffered_frac) as u64;
            let split_at = ((total_len as f64) * split_frac) as u64;
            if split_at > buffered && split_at < total_len {
                let right = left.split_at(buffered, split_at, SegmentId(1)).unwrap();
                prop_assert_eq!(left.start, 0);
                prop_assert_eq!(left.end_exclusive, right.start);
                prop_assert_eq!(right.end_exclusive, total_len);
                prop_assert!(buffered < left.end_exclusive);
            }
        }
    }
}
