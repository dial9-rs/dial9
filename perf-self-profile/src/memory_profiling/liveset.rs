#![deny(clippy::arithmetic_side_effects)]
//! Producer-side liveset: sampled allocation address → `(size, timestamp_ns)`,
//! with a counting filter in front of the map for the free path.
//!
//! With liveset tracking on, every `dealloc` and `realloc` asks whether its
//! address was sampled. Almost none were (the map holds about one entry per
//! 512 KiB of live heap at the default rate), but a map lookup is not cheap
//! even on a miss: `scc` pins an epoch guard, which is a full memory barrier,
//! then hashes and scans a bucket. The filter answers most of those questions
//! with one relaxed byte load instead, and only a possible hit reaches the map.
//!
//! The filter has one saturating counter per slot. Each counter is at least
//! the number of map entries whose address hashes to its slot, so a zero
//! means no entry: a free that reads zero skips the map, with no false
//! negatives. A nonzero counter can be a false positive (another sampled
//! address shares the slot); that free does the map lookup it always did.

use scc::hash_index::Entry;
use std::sync::atomic::{AtomicU8, Ordering};

type Map = scc::HashIndex<u64, (u64, u64), dial9_trace_format::encoder::FxBuildHasher>;

/// log2 of the filter's slot count: 2^16 one-byte counters, 64 KiB per
/// process. At ~20K live entries (a 10 GiB live heap at the default rate)
/// about a quarter of frees still reach the map; at a few hundred, under 1%.
const FILTER_BITS: u32 = 16;

/// A counter that reaches this value stays there: once increments could have
/// been dropped, a decrement could undercount, so the slot always answers
/// "maybe" from then on.
const SATURATED: u8 = u8::MAX;

/// Odd multiplier for Fibonacci hashing (2^64 / golden ratio). The slot is the
/// product's top bits, which depend on every bit of the address.
const SLOT_MULTIPLIER: u64 = 0x9E37_79B9_7F4A_7C15;

/// The liveset map plus its free-path filter.
///
/// Every mutation goes through these methods so the filter stays in step with
/// the map. The filter allocates nothing after construction; the map
/// allocates only as `scc` always has, under the hooks' re-entrancy guard
/// (see the `hook` module docs).
///
/// **Why the filter has no false negatives.** A slot is incremented before
/// an entry is inserted and decremented after one is removed, so it never
/// counts fewer entries than its slot holds; every update is an atomic
/// read-modify-write, so none is lost. The increment happens before the
/// allocation is handed out. A free of a sampled address happens after that:
/// on the same thread by program order, on another because the application
/// had to hand it the pointer, the happens-before the map lookup relies on
/// too. So the free's relaxed load sees the increment, or a later value,
/// which still counts the entry. Saturated slots never change.
pub(crate) struct Liveset {
    map: Map,
    counts: Box<[AtomicU8]>,
}

impl Liveset {
    pub(crate) fn new() -> Self {
        Self {
            map: Map::with_capacity_and_hasher(0, Default::default()),
            counts: (0..1usize << FILTER_BITS)
                .map(|_| AtomicU8::new(0))
                .collect(),
        }
    }

    fn slot(&self, addr: u64) -> &AtomicU8 {
        let index = addr.wrapping_mul(SLOT_MULTIPLIER) >> (u64::BITS - FILTER_BITS);
        &self.counts[index as usize]
    }

    /// Whether `addr` may have an entry. `false` is exact: the address was
    /// never sampled, or its entry is gone, so the caller can skip the map.
    #[inline]
    pub(crate) fn may_contain(&self, addr: u64) -> bool {
        self.slot(addr).load(Ordering::Relaxed) != 0
    }

    fn count_added(&self, addr: u64) {
        let _ = self
            .slot(addr)
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |c| {
                (c != SATURATED).then(|| c.saturating_add(1))
            });
    }

    fn count_removed(&self, addr: u64) {
        let _ = self
            .slot(addr)
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |c| {
                if c == SATURATED {
                    None
                } else {
                    // Every removal follows its own increment.
                    debug_assert_ne!(c, 0, "liveset filter slot underflow");
                    c.checked_sub(1)
                }
            });
    }

    /// Record a sampled allocation, overwriting any stale entry for `addr`.
    ///
    /// The caller must still own `addr`: it has not been handed out yet, or
    /// (after a failed realloc) not released. So no free of it can read the
    /// filter before this returns.
    ///
    /// **Stale-entry handling.** `scc::HashIndex::insert_sync` returns `Err`
    /// and does NOT overwrite when the key already exists. The address space
    /// is reused by the OS allocator, so a stale entry can land here in two
    /// cases:
    ///   1. The matching dealloc was skipped during thread-teardown by the
    ///      OPT_OUT sentinel (see `opt_out.rs`).
    ///   2. The matching dealloc's `RawFree` was dropped because the free
    ///      queue was full (`MemoryProfileOverflowEvent` was emitted).
    ///
    /// In both cases we'd otherwise emit a `FreeEvent` later carrying the
    /// *old* allocation's `(size, ts_ns)` — wrong data. Detect the failure
    /// and fall through to the `entry()` API to atomically overwrite (or
    /// insert, if a concurrent dealloc cleared the entry between our
    /// `insert` and `entry`). The hot path stays on the cheap lock-free
    /// `insert`; only the rare stale case pays the bucket-lock cost.
    ///
    /// The slot is counted before the entry becomes visible, and an
    /// overwrite gives the count back, so the counter never drops below the
    /// entries in its slot, whatever removals race with this insert.
    pub(crate) fn insert(&self, addr: u64, val: (u64, u64)) {
        self.count_added(addr);
        if let Err((k, v)) = self.map.insert_sync(addr, val) {
            match self.map.entry_sync(k) {
                Entry::Occupied(mut o) => {
                    o.update(v);
                    self.count_removed(addr);
                }
                Entry::Vacant(ve) => {
                    let _ = ve.insert_entry(v);
                }
            }
        }
    }

    /// Atomically read and remove the liveset entry for `addr`, returning its
    /// `(size, alloc_ts_ns)`.
    ///
    /// Callers check [`Self::may_contain`] first, so only possible hits get
    /// here. Misses (filter false positives) take a lock-free `peek_with` and
    /// return early: `entry()` would take the bucket write lock and reserve a
    /// vacant entry before the caller could observe the miss. This mirrors
    /// [`Self::insert`], whose hot path stays on the lock-free `insert_sync`.
    ///
    /// Hits then re-resolve through `entry()`, so the read and the remove stay
    /// atomic with respect to anything else mutating that bucket, and the
    /// returned metadata always describes the entry that was actually removed.
    /// An entry can go vacant between the peek and the `entry()` — a concurrent
    /// remove, or the shutdown drain — which reads as a miss, exactly as it
    /// would have before the peek was added.
    ///
    /// Note what this atomicity does *not* buy: it does not rule out popping a
    /// different allocation's entry for the same address. Only the caller
    /// invariant below does that.
    ///
    /// **Caller invariant: exclusive ownership of `addr`.** Atomicity alone does
    /// not make the popped entry belong to the allocation being freed — if the
    /// address has already been released to the inner allocator, another thread
    /// can have been handed it and overwritten the entry, and we would pop the
    /// *new* allocation's metadata. Every caller must still exclusively own the
    /// address:
    /// - `on_dealloc` runs before `Dial9Allocator::dealloc` forwards to the
    ///   inner allocator, so `ptr` has not been released yet.
    /// - `on_realloc_before` runs before `Dial9Allocator::realloc` forwards, for
    ///   the same reason. See `hook::ReallocState`.
    ///
    /// Must be called with the `SAMPLE_STATE` re-entrancy guard held and after
    /// `check_shutdown()` — see the callers in `hook.rs`.
    ///
    /// SAFETY: must be allocation-free — see the `hook` module docs.
    #[inline]
    pub(crate) fn take(&self, addr: u64) -> Option<(u64, u64)> {
        self.map.peek_with(&addr, |_, _| ())?;
        self.take_sampled(addr)
    }

    // The lock-free peek filtered the common miss; only sampled addresses get here.
    #[cold]
    #[inline(never)]
    fn take_sampled(&self, addr: u64) -> Option<(u64, u64)> {
        if let Entry::Occupied(o) = self.map.entry_sync(addr) {
            let val = *o.get();
            o.remove_entry();
            self.count_removed(addr);
            Some(val)
        } else {
            None
        }
    }

    /// The entry for `addr`, without removing it.
    pub(crate) fn peek(&self, addr: u64) -> Option<(u64, u64)> {
        self.map.peek_with(&addr, |_, v| *v)
    }

    /// Remove the entry for `addr` only if it still holds `expected`, as read
    /// by an earlier [`Self::peek`]. Returns whether it removed one.
    ///
    /// The shutdown drain removes addresses it does not own: the dying thread
    /// has already released the block, so another thread can have been handed
    /// the address and sampled it after the peek. The comparison runs under
    /// the bucket lock, so a rewritten entry stays for its own free, and the
    /// slot is given back only for an entry this call removed.
    pub(crate) fn remove_if_unchanged(&self, addr: u64, expected: (u64, u64)) -> bool {
        let removed = self.map.remove_if_sync(&addr, |v| *v == expected);
        if removed {
            self.count_removed(addr);
        }
        removed
    }

    /// Remove the entry for `addr`. Returns whether there was one.
    // No non-test caller; kept so `Liveset`'s API stays unchanged.
    #[allow(dead_code)]
    pub(crate) fn remove(&self, addr: u64) -> bool {
        let removed = self.map.remove_sync(&addr);
        if removed {
            self.count_removed(addr);
        }
        removed
    }
}

/// `n` distinct addresses that all land in filter slot `slot`.
#[cfg(test)]
pub(crate) fn addresses_in_slot(slot: u64, n: u64) -> Vec<u64> {
    // Newton's iteration for the inverse of an odd number mod 2^64.
    let mut inverse = SLOT_MULTIPLIER;
    for _ in 0..6 {
        inverse = inverse.wrapping_mul(2u64.wrapping_sub(SLOT_MULTIPLIER.wrapping_mul(inverse)));
    }
    assert_eq!(SLOT_MULTIPLIER.wrapping_mul(inverse), 1);
    (1..=n)
        .map(|low| ((slot << (u64::BITS - FILTER_BITS)) | low).wrapping_mul(inverse))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn slot_index(addr: u64) -> u64 {
        addr.wrapping_mul(SLOT_MULTIPLIER) >> (u64::BITS - FILTER_BITS)
    }

    #[test]
    fn addresses_in_slot_share_that_slot() {
        let addrs = addresses_in_slot(0x1234, 300);
        assert!(addrs.iter().all(|&a| slot_index(a) == 0x1234));
        let mut distinct = addrs.clone();
        distinct.sort_unstable();
        distinct.dedup();
        assert_eq!(distinct.len(), addrs.len());
    }

    #[test]
    fn filter_follows_insert_and_take() {
        let liveset = Liveset::new();
        let addr = 0x7f00_1234_5670;
        assert!(!liveset.may_contain(addr));
        assert_eq!(liveset.take(addr), None);

        liveset.insert(addr, (64, 1));
        assert!(liveset.may_contain(addr));
        assert_eq!(liveset.take(addr), Some((64, 1)));
        assert!(
            !liveset.may_contain(addr),
            "removing the only entry clears its slot"
        );
        assert_eq!(liveset.take(addr), None);
    }

    /// Overwriting a stale entry must not count it twice, or the slot would
    /// stay set after the entry's one removal.
    #[test]
    fn stale_overwrite_counts_the_entry_once() {
        let liveset = Liveset::new();
        let addr = 0x7f00_0000_1000;
        liveset.insert(addr, (100, 1));
        liveset.insert(addr, (200, 2));
        assert_eq!(liveset.peek(addr), Some((200, 2)));
        assert_eq!(liveset.take(addr), Some((200, 2)));
        assert!(!liveset.may_contain(addr));
    }

    #[test]
    fn remove_reports_and_clears_only_real_entries() {
        let liveset = Liveset::new();
        let addr = 0x7f00_0000_2000;
        assert!(!liveset.remove(addr));
        liveset.insert(addr, (8, 3));
        assert!(liveset.remove(addr));
        assert!(!liveset.may_contain(addr));
        assert!(!liveset.remove(addr), "a second remove finds nothing");
    }

    /// A conditional removal takes only the entry it was given. A rewritten
    /// entry stays, and so does its count.
    #[test]
    fn remove_if_unchanged_keeps_a_rewritten_entry() {
        let liveset = Liveset::new();
        let addr = 0x7f00_0000_3000;
        assert!(
            !liveset.remove_if_unchanged(addr, (8, 3)),
            "nothing to remove"
        );
        liveset.insert(addr, (8, 3));
        liveset.insert(addr, (16, 4));
        assert!(!liveset.remove_if_unchanged(addr, (8, 3)));
        assert_eq!(liveset.peek(addr), Some((16, 4)));
        assert!(
            liveset.may_contain(addr),
            "the rewritten entry keeps its slot"
        );
        assert!(liveset.remove_if_unchanged(addr, (16, 4)));
        assert!(!liveset.may_contain(addr));
        assert_eq!(liveset.peek(addr), None);
    }

    /// Entries sharing a slot keep it set until the last one goes.
    #[test]
    fn shared_slot_stays_set_until_the_last_entry_goes() {
        let liveset = Liveset::new();
        let addrs = addresses_in_slot(7, 3);
        for (i, &a) in addrs.iter().enumerate() {
            liveset.insert(a, (16, i as u64));
        }
        for &a in &addrs[..2] {
            assert!(liveset.take(a).is_some());
            assert!(liveset.may_contain(addrs[2]));
        }
        assert!(liveset.take(addrs[2]).is_some());
        assert!(!liveset.may_contain(addrs[2]));
    }

    /// Past 255 entries a slot saturates and answers "maybe" forever, even
    /// once every entry is gone: dropped increments make decrements unsafe.
    #[test]
    fn saturated_slot_never_reports_absent() {
        let liveset = Liveset::new();
        let addrs = addresses_in_slot(9, 300);
        for &a in &addrs {
            liveset.insert(a, (16, 0));
        }
        for &a in &addrs[..299] {
            assert!(liveset.take(a).is_some());
            assert!(
                liveset.may_contain(addrs[299]),
                "the last entry must stay visible"
            );
        }
        assert!(liveset.take(addrs[299]).is_some());
        assert!(liveset.may_contain(addrs[299]), "saturated slots stay set");
        assert_eq!(liveset.take(addrs[299]), None, "the map itself is empty");
    }

    /// Concurrent inserts and removals on shared slots never leave an entry
    /// behind a zero counter.
    #[test]
    fn concurrent_updates_never_hide_a_live_entry() {
        let liveset = Arc::new(Liveset::new());
        // 8 threads over 4 slots of 64 addresses: every slot is shared by all
        // threads and stays below saturation, so a lost update would show as
        // a zero slot behind a live entry.
        let addrs: Vec<u64> = (0..4)
            .flat_map(|slot| addresses_in_slot(slot, 64))
            .collect();
        let threads: Vec<_> = (0..8)
            .map(|t| {
                let liveset = Arc::clone(&liveset);
                let mine: Vec<u64> = addrs.iter().copied().skip(t).step_by(8).collect();
                std::thread::spawn(move || {
                    for round in 0..500u64 {
                        for &a in &mine {
                            liveset.insert(a, (1, round));
                        }
                        // Every other address stays live after the last round.
                        for (i, &a) in mine.iter().enumerate() {
                            if round < 499 || i % 2 == 0 {
                                assert!(liveset.take(a).is_some());
                            }
                        }
                    }
                    mine
                })
            })
            .collect();
        for t in threads {
            for (i, a) in t.join().unwrap().into_iter().enumerate() {
                let live = i % 2 == 1;
                assert_eq!(liveset.peek(a).is_some(), live);
                assert!(liveset.may_contain(a), "each slot keeps live entries");
            }
        }
        for slot in 0..4 {
            assert_eq!(
                liveset.counts[slot].load(Ordering::Relaxed),
                32,
                "slot {slot} must count exactly its 32 live entries"
            );
        }
    }

    fn remove_any(liveset: &Liveset, addr: u64) {
        liveset.remove(addr);
    }

    /// The shutdown drain's removal: a peek, then a removal that fails
    /// whenever an insert rewrote the entry in between.
    fn remove_peeked(liveset: &Liveset, addr: u64) {
        if let Some(seen) = liveset.peek(addr) {
            liveset.remove_if_unchanged(addr, seen);
        }
    }

    /// Inserts and removals racing on one address (the shutdown drain removes
    /// addresses it does not own) take every `insert` path: fresh, overwrite,
    /// and vacated between the two lookups. The slot must end up counting
    /// exactly its entries and never hide a neighbour on the way.
    #[rstest::rstest]
    #[case::remove(remove_any)]
    #[case::remove_if_unchanged(remove_peeked)]
    fn racing_insert_and_remove_keep_the_count_exact(#[case] remove: fn(&Liveset, u64)) {
        use std::sync::atomic::AtomicBool;
        let liveset = Arc::new(Liveset::new());
        let [neighbour, raced] = addresses_in_slot(11, 2)[..] else {
            unreachable!()
        };
        liveset.insert(neighbour, (8, 0));
        let done = Arc::new(AtomicBool::new(false));
        let checker = {
            let (liveset, done) = (Arc::clone(&liveset), Arc::clone(&done));
            std::thread::spawn(move || {
                let mut hidden = false;
                while !done.load(Ordering::Relaxed) {
                    hidden |= !liveset.may_contain(neighbour);
                }
                hidden
            })
        };
        let remover = {
            let liveset = Arc::clone(&liveset);
            std::thread::spawn(move || {
                for _ in 0..20_000 {
                    remove(&liveset, raced);
                }
            })
        };
        for round in 0..20_000 {
            liveset.insert(raced, (16, round));
        }
        remover.join().unwrap();
        done.store(true, Ordering::Relaxed);
        assert!(!checker.join().unwrap(), "the neighbour was hidden");
        let entries = if liveset.peek(raced).is_some() { 2 } else { 1 };
        assert_eq!(liveset.counts[11].load(Ordering::Relaxed), entries);
    }
}
