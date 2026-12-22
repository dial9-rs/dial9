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
//! address shares the slot); that free looks the address up in the map and
//! finds nothing.

use std::sync::atomic::{AtomicU8, Ordering};

/// A locking map rather than `scc::HashIndex`. `HashIndex` keeps a removed
/// entry's slot until the `sdd` epoch has advanced past the removal, and the
/// epoch only advances as threads drop guards. Once the filter lets most
/// frees skip the map, few guards are dropped, so removed slots pile up in
/// overflow links that every later lookup in the bucket walks. `HashMap`
/// frees a slot as soon as its entry is removed, so a bucket's chain only
/// ever holds live entries. (An emptied overflow link is unlinked at once;
/// only its memory waits for the epoch.) `take` and `insert` take the
/// bucket's exclusive lock and `peek` a shared one; the filter keeps all but
/// sampled frees and false positives away from the map.
type Map = scc::HashMap<u64, (u64, u64), dial9_trace_format::encoder::FxBuildHasher>;

/// log2 of the filter's slot count: 2^16 one-byte counters, 64 KiB per
/// process. At ~20K live entries (a 10 GiB live heap at the default rate)
/// about a quarter of frees still reach the map; at a few hundred, under 1%.
const FILTER_BITS: u32 = 16;

/// The map's minimum capacity, in entries. `scc` sizes the array with
/// headroom, so 32 entries gets its smallest bucket array (64 slots).
const MIN_CAPACITY: usize = 32;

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
            // A nonzero minimum keeps the bucket array when the map empties.
            // At zero, `scc` retires the array on the last removal and
            // allocates a new one on the next insert, and retired arrays
            // wait for the epoch like removed slots do.
            map: Map::with_capacity_and_hasher(MIN_CAPACITY, Default::default()),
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
    /// **Stale-entry handling.** The address space is reused by the OS
    /// allocator, so a stale entry can be present in two cases:
    ///   1. The matching dealloc was skipped during thread-teardown by the
    ///      OPT_OUT sentinel (see `opt_out.rs`).
    ///   2. The matching dealloc's `RawFree` was dropped because the free
    ///      queue was full (`MemoryProfileOverflowEvent` was emitted).
    ///
    /// In both cases we'd otherwise emit a `FreeEvent` later carrying the
    /// *old* allocation's `(size, ts_ns)` — wrong data. `upsert_sync`
    /// overwrites a stale entry under the bucket lock and returns it.
    ///
    /// The slot is counted before the entry becomes visible, and an
    /// overwrite gives the count back, so the counter never drops below the
    /// entries in its slot, whatever removals race with this insert.
    pub(crate) fn insert(&self, addr: u64, val: (u64, u64)) {
        self.count_added(addr);
        if self.map.upsert_sync(addr, val).is_some() {
            self.count_removed(addr);
        }
    }

    /// Atomically read and remove the liveset entry for `addr`, returning its
    /// `(size, alloc_ts_ns)`.
    ///
    /// Callers check [`Self::may_contain`] first, so only possible hits get
    /// here: sampled addresses and filter false positives. The removal runs
    /// under the bucket lock, so the returned metadata always describes the
    /// entry that was actually removed. A concurrent remove or the shutdown
    /// drain reads as a miss. A false positive takes the exclusive lock and
    /// finds nothing; at about 20K live entries, checking under the shared
    /// lock first measured no faster.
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
    /// The map can allocate or free here (an overflow link, a rehash step,
    /// epoch reclamation); the caller's `SAMPLE_STATE` borrow keeps those
    /// out of sampling. See the `hook` module docs.
    #[inline]
    pub(crate) fn take(&self, addr: u64) -> Option<(u64, u64)> {
        let (_, val) = self.map.remove_sync(&addr)?;
        self.count_removed(addr);
        Some(val)
    }

    /// The entry for `addr`, without removing it.
    pub(crate) fn peek(&self, addr: u64) -> Option<(u64, u64)> {
        self.map.read_sync(&addr, |_, v| *v)
    }

    /// Remove the entry for `addr`. Returns whether there was one.
    pub(crate) fn remove(&self, addr: u64) -> bool {
        let removed = self.map.remove_sync(&addr).is_some();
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

    /// Inserts and removals racing on one address (the shutdown drain removes
    /// addresses it does not own) take both `insert` paths, fresh and
    /// overwrite. The slot must end up counting exactly its entries and never
    /// hide a neighbour on the way.
    #[test]
    fn racing_insert_and_remove_keep_the_count_exact() {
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
                let mut hidden = 0u64;
                while !done.load(Ordering::Relaxed) {
                    hidden += u64::from(!liveset.may_contain(neighbour));
                }
                hidden
            })
        };
        let remover = {
            let liveset = Arc::clone(&liveset);
            std::thread::spawn(move || {
                for _ in 0..20_000 {
                    liveset.remove(raced);
                }
            })
        };
        for round in 0..20_000 {
            liveset.insert(raced, (16, round));
        }
        remover.join().unwrap();
        done.store(true, Ordering::Relaxed);
        assert_eq!(checker.join().unwrap(), 0, "the neighbour was hidden");
        let entries = 1 + u8::from(liveset.peek(raced).is_some());
        assert_eq!(liveset.counts[11].load(Ordering::Relaxed), entries);
    }
}
