use std::fmt;

use serde::{Deserialize, Serialize};

use crate::error::OptMemError;

/// An aligned power-of-two range `[lo, hi)` over `LOG.txt` indices.
///
/// Display and OptMem user-facing IDs are inclusive (`#<lo>-<hi-1>` for
/// multi-entry blocks, or `#<lo>` when `hi - lo == 1`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct BlockRange {
    pub lo: u64,
    pub hi: u64,
}

impl BlockRange {
    /// Constructs a validated aligned block (`len >= 1`, `len.is_power_of_two()`,
    /// `lo % len == 0`).
    pub fn new(lo: u64, hi: u64) -> Result<Self, OptMemError> {
        let len = hi.saturating_sub(lo);
        if hi <= lo || !len.is_power_of_two() || lo % len != 0 {
            return Err(OptMemError::InvalidRange(format!(
                "{lo}-{}",
                hi.saturating_sub(1)
            )));
        }
        Ok(Self { lo, hi })
    }

    /// Parses an inclusive `<lo>-<hi>` block id (e.g., `"0-1"`, `"16-31"`).
    /// Requires block size >= 2 (`hi > lo`) matching OptMem tree nodes.
    pub fn parse_tree_id(raw: &str) -> Result<Self, OptMemError> {
        let trimmed = raw.trim().trim_start_matches('#');
        let Some((lo_s, hi_s)) = trimmed.split_once('-') else {
            return Err(OptMemError::InvalidRange(raw.to_owned()));
        };
        if lo_s.is_empty()
            || hi_s.is_empty()
            || !lo_s.bytes().all(|b| b.is_ascii_digit())
            || !hi_s.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(OptMemError::InvalidRange(raw.to_owned()));
        }
        let lo: u64 = lo_s
            .parse()
            .map_err(|_| OptMemError::InvalidRange(raw.to_owned()))?;
        let hi_incl: u64 = hi_s
            .parse()
            .map_err(|_| OptMemError::InvalidRange(raw.to_owned()))?;
        let hi = hi_incl
            .checked_add(1)
            .ok_or_else(|| OptMemError::InvalidRange(raw.to_owned()))?;
        let range = Self::new(lo, hi).map_err(|_| OptMemError::InvalidRange(raw.to_owned()))?;
        if range.size() < 2 {
            return Err(OptMemError::InvalidRange(raw.to_owned()));
        }
        Ok(range)
    }

    pub const fn size(self) -> u64 {
        self.hi - self.lo
    }

    pub const fn is_leaf(self) -> bool {
        self.size() == 1
    }

    pub const fn mid(self) -> u64 {
        self.lo + (self.hi - self.lo) / 2
    }

    pub const fn left(self) -> Self {
        Self {
            lo: self.lo,
            hi: self.mid(),
        }
    }

    pub const fn right(self) -> Self {
        Self {
            lo: self.mid(),
            hi: self.hi,
        }
    }

    /// Inclusive end index (`hi - 1`).
    pub const fn hi_inclusive(self) -> u64 {
        self.hi - 1
    }

    /// Slot index inside `TREE/<size>` (`lo / size`).
    pub const fn slot(self) -> u64 {
        self.lo / self.size()
    }

    /// Inclusive id string without leading `#` (e.g. `"16-31"` or `"42"`).
    pub fn id_str(self) -> String {
        if self.is_leaf() {
            self.lo.to_string()
        } else {
            format!("{}-{}", self.lo, self.hi_inclusive())
        }
    }
}

impl fmt::Display for BlockRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_leaf() {
            write!(f, "#{}", self.lo)
        } else {
            write!(f, "#{}-{}", self.lo, self.hi_inclusive())
        }
    }
}

fn cover_for_alpha(total: u64, alpha: f64) -> Vec<BlockRange> {
    let mut root = 1u64;
    while root < total {
        root = match root.checked_mul(2) {
            Some(next) => next,
            None => break,
        };
    }
    let mut out = Vec::new();
    let mut stack = vec![BlockRange { lo: 0, hi: root }];
    while let Some(block) = stack.pop() {
        if block.lo >= total {
            continue;
        }
        let size = block.size();
        let age = total - block.lo;
        if size > 1 && (block.hi > total || (size as f64) > alpha * (age as f64)) {
            stack.push(block.right());
            stack.push(block.left());
        } else {
            out.push(block);
        }
    }
    out.sort_by_key(|b| b.lo);
    out
}

/// Computes OptMem's O(log N) memory cover of `[0, total)` within `budget` lines,
/// keeping newest entries finest (1:1 leaves) and collapsing older spans into
/// aligned power-of-two blocks.
pub fn cover(total: u64, budget: usize) -> Vec<BlockRange> {
    if total == 0 || budget == 0 {
        return Vec::new();
    }
    if total <= budget as u64 {
        return (0..total)
            .map(|i| BlockRange { lo: i, hi: i + 1 })
            .collect();
    }
    let mut lo = 0.0_f64;
    let mut hi = 1.0_f64;
    for _ in 0..60 {
        let mid = 0.5 * (lo + hi);
        if cover_for_alpha(total, mid).len() > budget {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    let mut out = cover_for_alpha(total, hi);
    // Spend any slack under `budget` splitting the newest (rightmost) multi-entry block.
    while out.len() < budget {
        let Some(idx) = out.iter().rposition(|b| !b.is_leaf()) else {
            break;
        };
        let block = out[idx];
        out.splice(idx..=idx, [block.left(), block.right()]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_aligned_tree_ids_and_rejects_unaligned() {
        assert_eq!(
            BlockRange::parse_tree_id("0-1").unwrap(),
            BlockRange { lo: 0, hi: 2 }
        );
        assert_eq!(
            BlockRange::parse_tree_id("#16-31").unwrap(),
            BlockRange { lo: 16, hi: 32 }
        );
        assert!(BlockRange::parse_tree_id("4-5").is_ok());
        assert!(BlockRange::parse_tree_id("5-6").is_err());
        assert!(BlockRange::parse_tree_id("0-2").is_err());
        assert!(BlockRange::parse_tree_id("3-3").is_err());
        assert!(BlockRange::parse_tree_id("abc").is_err());
    }

    #[test]
    fn cover_keeps_small_logs_verbatim_and_bounds_large_logs() {
        assert!(cover(0, 96).is_empty());
        let small = cover(10, 96);
        assert_eq!(small.len(), 10);
        assert!(small.iter().all(|b| b.is_leaf()));

        for total in [97u64, 256, 1_000, 10_000, 1_000_000] {
            let blocks = cover(total, 96);
            assert!(blocks.len() <= 96, "total={total} got {}", blocks.len());
            assert_eq!(blocks.first().unwrap().lo, 0);
            assert_eq!(blocks.last().unwrap().hi, total);
            for w in blocks.windows(2) {
                assert_eq!(w[0].hi, w[1].lo, "contiguous cover");
            }
            // Most recent entry is always a 1:1 raw leaf.
            assert!(blocks.last().unwrap().is_leaf());
        }
    }
}
