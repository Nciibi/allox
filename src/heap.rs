//! Global page heap: per-size-class partial-page lists, each under its own
//! mutex (lock sharding: contention spreads across 64 independent locks).
//!
//! All mutation of a page's `free_head` happens while holding that page
//! class' mutex, so thread caches only ever own *detached* block chains.
//! A page is unmapped exactly when its `used` count drops to zero, which by
//! construction cannot happen while any thread still caches one of its
//! blocks. No code path ever holds two class locks at once.

#[cfg(feature = "telemetry")]
use crate::classes::TOTAL_CLASSES;
#[cfg(all(any(unix, windows), feature = "std"))]
use crate::classes::{big_span_pages_for, NUM_BIG};
use crate::classes::{medium_capacity_for, span_pages_for, NUM_CLASSES, NUM_MEDIUM};
#[cfg(all(any(unix, windows), feature = "std"))]
use crate::page::BigMaster;
use crate::page::{
    next_of, pop_block, set_next, PageHeader, SpanMaster, FLAG_IN_PARTIAL, FLAG_NEEDS_REINIT,
    FLAG_VIRGIN, PAGE_SIZE,
};
#[cfg(debug_assertions)]
use crate::sys::MutexGuard;
use crate::sys::{self, Mutex};
use core::mem::MaybeUninit;
use core::ptr;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// Blocks moved from pages into a thread cache in one batch.
pub(crate) const REFILL_BATCH: u32 = 64;

/// Fully-freed pages kept mapped per size class before unmapping.
/// Avoids map/unmap syscalls on alloc/free churn; worst-case retention is
/// `64 classes x CAP x 64 KiB` (~16 MiB).
const EMPTY_PAGE_CACHE_PER_CLASS: u32 = 4;

/// Process-wide cap on *hot* (still-mapped) retained empty pages/spans
/// across all tiers. The per-class caps above multiply out to
/// ~100+ MiB of mapped-but-idle memory in the worst case (13 medium
/// classes x 8 MiB, big classes similarly); demoting overflow to the cold
/// tier keeps the virtual reservation for reuse while dropping RSS.
/// Accounting is cold-path only (park/pop already hold the class lock), so
/// one relaxed atomic per park/pop costs nothing measurable.
pub(crate) static HOT_RETAINED_BYTES: AtomicUsize = AtomicUsize::new(0);
const GLOBAL_HOT_CAP_BYTES: usize = 64 * 1024 * 1024;

/// Try to charge `bytes` against the global hot-retention cap. On failure
/// the charge is rolled back and the caller demotes to cold/unmap.
#[inline]
fn try_retain_hot(bytes: usize) -> bool {
    let prev = HOT_RETAINED_BYTES.fetch_add(bytes, Ordering::Relaxed);
    if prev + bytes <= GLOBAL_HOT_CAP_BYTES {
        true
    } else {
        HOT_RETAINED_BYTES.fetch_sub(bytes, Ordering::Relaxed);
        false
    }
}

/// Release a hot-retention charge (saturating: drift must never wrap the
/// counter to a huge value and disable the cap or panic).
#[inline]
fn release_hot(bytes: usize) {
    let _ = HOT_RETAINED_BYTES.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
        Some(v.saturating_sub(bytes))
    });
}

/// Cold-page array slots per small class. Values (page bases), never
/// intrusive links: discard zeroes page contents including any link fields
/// (same lesson as medium spans). 256 × 64 KiB = 16 MiB, matching the byte
/// cap so either bound can bite first.
const MAX_COLD_PAGE_SLOTS: usize = 256;
/// Cold (discarded, virtually retained) bytes per small class. Deep on
/// 64-bit where virtual is free; shallow on 32-bit address spaces.
#[cfg(target_pointer_width = "64")]
const MAX_COLD_PAGE_BYTES_PER_CLASS: usize = 16 * 1024 * 1024;
#[cfg(not(target_pointer_width = "64"))]
const MAX_COLD_PAGE_BYTES_PER_CLASS: usize = 2 * 1024 * 1024;

pub(crate) static MAPPED_PAGES: AtomicU64 = AtomicU64::new(0);
pub(crate) static MAP_CALLS: AtomicU64 = AtomicU64::new(0);
pub(crate) static UNMAP_CALLS: AtomicU64 = AtomicU64::new(0);
/// Diagnostic split of MAP_CALLS by path (spans vs directly-mapped large).
/// Read via `allox::__debug_map_split` (hidden; for tuning, see ROADMAP P2).
pub(crate) static SPAN_MAP_CALLS: AtomicU64 = AtomicU64::new(0);
pub(crate) static SPAN_UNMAP_CALLS: AtomicU64 = AtomicU64::new(0);
pub(crate) static SMALL_MAP_CALLS: AtomicU64 = AtomicU64::new(0);
pub(crate) static SMALL_UNMAP_CALLS: AtomicU64 = AtomicU64::new(0);
/// Diagnostic split for big-span takes/disposals (see `__debug_map_split`
/// extension). Arena targets only (big spans don't exist elsewhere).
#[cfg(all(any(unix, windows), feature = "std"))]
pub(crate) static BIG_MAP_CALLS: AtomicU64 = AtomicU64::new(0);
#[cfg(all(any(unix, windows), feature = "std"))]
pub(crate) static BIG_UNMAP_CALLS: AtomicU64 = AtomicU64::new(0);

/// Global telemetry counters, written in batches from thread-local
/// accumulators (see `cache.rs`) so the hot path stays contention-free.
#[cfg(feature = "telemetry")]
pub(crate) struct TelemetryCounters {
    pub(crate) total_allocs: AtomicU64,
    pub(crate) total_frees: AtomicU64,
    pub(crate) bytes_in: AtomicU64,
    pub(crate) bytes_out: AtomicU64,
    pub(crate) peak_live_bytes: AtomicU64,
    pub(crate) large_allocs: AtomicU64,
    /// Small classes at 0..NUM_CLASSES, medium classes after.
    pub(crate) per_class: [AtomicU64; TOTAL_CLASSES],
}

#[cfg(feature = "telemetry")]
pub(crate) static TELEMETRY: TelemetryCounters = TelemetryCounters {
    total_allocs: AtomicU64::new(0),
    total_frees: AtomicU64::new(0),
    bytes_in: AtomicU64::new(0),
    bytes_out: AtomicU64::new(0),
    peak_live_bytes: AtomicU64::new(0),
    large_allocs: AtomicU64::new(0),
    per_class: [const { AtomicU64::new(0) }; TOTAL_CLASSES],
};

pub(crate) struct ListHead {
    /// Partial pages (spare free blocks), doubly linked via prev/next.
    head: *mut PageHeader,
    /// Fully free pages held for reuse instead of unmapping; singly linked
    /// via `next`. Retired pages may carry a reinitialization marker.
    empty: *mut PageHeader,
    empty_count: u32,
    /// Cold pages: physical dropped, virtual retained, stored as base values
    /// so the purge cannot destroy the linkage. Re-carved on reuse.
    ///
    /// The two `cold_*` flag arrays live here rather than in the page header
    /// because of what the purge actually does to the page. On unix
    /// `MADV_DONTNEED` zeroes it; on Windows `MEM_DECOMMIT` leaves it
    /// *unreadable* until it is recommitted. Either way the page cannot be
    /// trusted to hold its own purge state — and worse, the bit describing
    /// "this page is gone" would be stored inside the thing that is gone.
    /// So the bookkeeping is out here, next to the pointer it describes.
    cold: [*mut PageHeader; MAX_COLD_PAGE_SLOTS],
    /// Cold entries whose physical pages were dropped, so the pop path must
    /// `sys::recommit` before touching the page. No-op on unix.
    cold_decommitted: [bool; MAX_COLD_PAGE_SLOTS],
    /// Cold entries the backend *proved* now read as zero, which is what
    /// lets a recycled page serve `calloc` without a memset. Never set on a
    /// backend that cannot prove it (Windows, wasm), so `calloc` stays
    /// correct everywhere.
    cold_zeroed: [bool; MAX_COLD_PAGE_SLOTS],
    cold_len: u32,
    cold_bytes: usize,
}

// Raw pointers are only manipulated while holding the enclosing Mutex.
unsafe impl Send for ListHead {}

impl ListHead {
    pub(crate) const fn new() -> Self {
        ListHead {
            head: ptr::null_mut(),
            empty: ptr::null_mut(),
            empty_count: 0,
            cold: [ptr::null_mut(); MAX_COLD_PAGE_SLOTS],
            cold_decommitted: [false; MAX_COLD_PAGE_SLOTS],
            cold_zeroed: [false; MAX_COLD_PAGE_SLOTS],
            cold_len: 0,
            cold_bytes: 0,
        }
    }
}

pub(crate) struct GlobalHeap {
    classes: [Mutex<ListHead>; NUM_CLASSES],
}

unsafe fn link_partial(list: &mut *mut PageHeader, p: *mut PageHeader) {
    (*p).prev = ptr::null_mut();
    (*p).next = *list;
    if !(*list).is_null() {
        (**list).prev = p;
    }
    *list = p;
    (*p).flags |= FLAG_IN_PARTIAL;
}

/// Returns true if the page was linked and has been removed.
unsafe fn unlink_partial(list: &mut *mut PageHeader, p: *mut PageHeader) -> bool {
    if (*p).flags & FLAG_IN_PARTIAL == 0 {
        return false;
    }
    let prev = (*p).prev;
    let next = (*p).next;
    if !prev.is_null() {
        (*prev).next = next;
    } else {
        *list = next;
    }
    if !next.is_null() {
        (*next).prev = prev;
    }
    (*p).prev = ptr::null_mut();
    (*p).next = ptr::null_mut();
    (*p).flags &= !FLAG_IN_PARTIAL;
    true
}

/// Pop up to REFILL_BATCH blocks from the pages of one partial list,
/// building a detached chain. Caller must hold the class' lock.
/// `*virgin` stays true only if every contributing page is still OS-zero.
unsafe fn fill_from_list(
    list: &mut *mut PageHeader,
    chain: &mut *mut u8,
    count: &mut u32,
    virgin: &mut bool,
) {
    while *count < REFILL_BATCH {
        let page = *list;
        if page.is_null() {
            break;
        }
        if (*page).flags & FLAG_VIRGIN == 0 {
            *virgin = false;
        }
        let before = *count;
        loop {
            if *count >= REFILL_BATCH {
                break;
            }
            match pop_block(&mut (*page).free_head) {
                Some(b) => {
                    set_next(b, *chain);
                    *chain = b;
                    *count += 1;
                    (*page).free_count -= 1;
                    (*page).used += 1;
                    if (*page).free_count == 0
                        && (*page).used as usize + (*page).free_count as usize >= (*page).capacity()
                    {
                        unlink_partial(list, page);
                        break;
                    }
                }
                None => {
                    let materialized = (*page).used as usize + (*page).free_count as usize;
                    let capacity = (*page).capacity();
                    if materialized < capacity {
                        let want = (REFILL_BATCH - *count) as usize;
                        if (*page).provision(want) == 0 {
                            unlink_partial(list, page);
                            break;
                        }
                        continue;
                    }
                    unlink_partial(list, page);
                    break;
                }
            }
        }
        if *count == before && *list == page {
            // No block moved and the page is still the list head: it is
            // unusable or bookkeeping is inconsistent. Unlink it so the outer
            // loop can advance; if it cannot be unlinked, stop rather than
            // re-reading the same head forever.
            if !unlink_partial(list, page) {
                break;
            }
        }
    }
}

/// Post-lock fate of a released page: kept (nothing to do), parked cold
/// (caller discards outside the lock), or over caps (caller unmaps).
#[derive(Clone, Copy)]
enum PageFate {
    Keep,
    Cold,
    Unmap,
}

const MAX_PAGE_RELEASE_GROUPS: usize = 2056;
const PAGE_RELEASE_RETIRED: u16 = 0x8000;

#[derive(Clone, Copy)]
pub(crate) struct PageReleaseChunk {
    pub(crate) page: *mut PageHeader,
    pub(crate) head: *mut u8,
    pub(crate) tail: *mut u8,
    pub(crate) n: u16,
}

/// Splice `head..=tail` (n blocks of `page`) back onto the page. Lock-only
/// core; syscalls happen in the caller, outside the lock.
unsafe fn release_inner(
    list: &mut ListHead,
    page: *mut PageHeader,
    head: *mut u8,
    tail: *mut u8,
    n: u16,
) -> PageFate {
    // Freed blocks are dirty by definition.
    (*page).flags &= !FLAG_VIRGIN;
    set_next(tail, (*page).free_head);
    (*page).free_head = head;
    (*page).free_count += n;
    (*page).used -= n;
    if (*page).used == 0 {
        park_empty_page(list, page)
    } else {
        if (*page).flags & FLAG_IN_PARTIAL == 0 {
            link_partial(&mut list.head, page);
        }
        PageFate::Keep
    }
}

unsafe fn park_empty_page(list: &mut ListHead, page: *mut PageHeader) -> PageFate {
    unlink_partial(&mut list.head, page);
    if list.empty_count < EMPTY_PAGE_CACHE_PER_CLASS && try_retain_hot(PAGE_SIZE) {
        // Delayed reclamation: keep the page mapped for reuse.
        (*page).next = list.empty;
        list.empty = page;
        list.empty_count += 1;
        PageFate::Keep
    } else if (list.cold_len as usize) < MAX_COLD_PAGE_SLOTS
        && list.cold_bytes + PAGE_SIZE <= MAX_COLD_PAGE_BYTES_PER_CLASS
    {
        // Cold: drop physical, keep virtual. Array-stored base so the
        // purge can't destroy the linkage. Re-carved on reuse.
        //
        // The purge runs UNDER the lock: the page is exclusively
        // ours (used==0 observed above, unlinked from every list, and
        // the cold entry is not visible until unlock), so no concurrent
        // pop can hand out blocks mid-purge and lose user writes.
        // Purging after unlock raced exactly so: a taker could pop,
        // re-carve, and hand out the page before our purge landed,
        // zeroing live blocks and headers (use-after-purge leading to
        // short free lists, magic mismatches, and wild splices).
        // Same discipline as medium spans and large regions.
        //
        // Everything the pop path needs is recorded here, and the page is
        // not touched again after the call: on Windows the page is now
        // unreadable, so even reading its flags would fault.
        let idx = list.cold_len as usize;
        list.cold[idx] = page;
        list.cold_len += 1;
        list.cold_bytes += PAGE_SIZE;
        let discarded = sys::discard(page.cast::<u8>(), PAGE_SIZE);
        // `zeroed` is the backend's *proof* that the page reads as zero
        // again, which is what lets a recycled cold page serve `calloc`
        // without a memset. Only Windows `MEM_DECOMMIT` (physical gone,
        // contents unknown) and wasm (no purge at all) report false, so
        // `calloc` stays correct on both at the cost of a memset.
        list.cold_zeroed[idx] = discarded.zeroed;
        list.cold_decommitted[idx] = discarded.physical;
        PageFate::Cold
    } else {
        PageFate::Unmap
    }
}

unsafe fn retire_page_inner(list: &mut ListHead, page: *mut PageHeader) -> PageFate {
    (*page).flags &= !FLAG_VIRGIN;
    (*page).flags |= FLAG_NEEDS_REINIT;
    (*page).free_head = ptr::null_mut();
    (*page).free_count = 0;
    (*page).used = 0;
    park_empty_page(list, page)
}

unsafe fn act_page_fate(page: *mut PageHeader, fate: PageFate) {
    match fate {
        PageFate::Keep => {}
        PageFate::Cold => {}
        PageFate::Unmap => {
            #[cfg(all(any(unix, windows), feature = "std"))]
            {
                if crate::arena::contains(page.cast::<u8>(), PAGE_SIZE) {
                    crate::arena::release(page.cast::<u8>(), 1);
                    return;
                }
            }
            if sys::unmap(page.cast::<u8>(), PAGE_SIZE) {
                MAPPED_PAGES.fetch_sub(1, Ordering::Relaxed);
                UNMAP_CALLS.fetch_add(1, Ordering::Relaxed);
                SMALL_UNMAP_CALLS.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

impl GlobalHeap {
    pub(crate) const fn new() -> Self {
        GlobalHeap {
            classes: [const { Mutex::new(ListHead::new()) }; NUM_CLASSES],
        }
    }

    /// Acquire up to REFILL_BATCH free blocks of `class` as an intrusive chain.
    /// The `virgin` flag is true when every returned block is guaranteed to
    /// still be OS-zero (never allocated since its page was carved).
    /// Returns `(null, 0, _)` only when the OS refuses us memory.
    pub(crate) unsafe fn take_blocks(&self, class: usize) -> (*mut u8, u32, bool) {
        let mut chain: *mut u8 = ptr::null_mut();
        let mut count: u32 = 0;
        let mut virgin = true;

        {
            let mut list = self.classes[class].lock();
            fill_from_list(&mut list.head, &mut chain, &mut count, &mut virgin);

            if count == 0 && !list.empty.is_null() {
                // Recycle a cached empty page of the same class instead of
                // asking the OS. Retired pages are reinitialized before use.
                let page = list.empty;
                list.empty = (*page).next;
                (*page).next = ptr::null_mut();
                list.empty_count -= 1;
                release_hot(PAGE_SIZE);
                if (*page).flags & FLAG_NEEDS_REINIT != 0 {
                    (*page).init(class);
                    (*page).flags &= !FLAG_VIRGIN;
                    virgin = false;
                } else if (*page).flags & FLAG_VIRGIN == 0 {
                    virgin = false;
                }
                link_partial(&mut list.head, page);
                fill_from_list(&mut list.head, &mut chain, &mut count, &mut virgin);
            }

            if count == 0 && list.cold_len > 0 {
                // Cold page: virtual survived. If the backend's purge
                // actually landed *and* was proven to leave zeros, the page
                // is virgin once more and `calloc` can skip the memset.
                // Where that cannot be proven (Windows `MEM_DECOMMIT`, wasm
                // no-purge) we treat it as dirty and memset — sound on every
                // backend, not just the ones where purge proves zeroing.
                list.cold_len -= 1;
                let cidx = list.cold_len as usize;
                let page = list.cold[cidx];
                list.cold[cidx] = ptr::null_mut();
                list.cold_bytes -= PAGE_SIZE;
                // Read the bookkeeping before clearing it. It lives in this
                // list, not in the page, because on Windows the page is
                // unreadable until recommitted and reading its own flags
                // would fault.
                let provably_zero = list.cold_zeroed[cidx];
                let decommitted = list.cold_decommitted[cidx];
                list.cold_zeroed[cidx] = false;
                list.cold_decommitted[cidx] = false;
                if decommitted {
                    // The backend dropped the physical pages, so the range is
                    // not readable until recommitted. On unix this is a no-op
                    // (the mapping survived and will fault in a zero page);
                    // on Windows it is the `VirtualAlloc(MEM_COMMIT)` that
                    // makes `MEM_DECOMMIT` usable at all. Must precede any
                    // access to the page, and runs under the same class lock
                    // that made this page exclusively ours.
                    sys::recommit(page.cast::<u8>(), PAGE_SIZE);
                }
                (*page).init(class);
                if provably_zero {
                    // `init` already set FLAG_VIRGIN; keep it.
                    virgin = true;
                } else {
                    (*page).flags &= !FLAG_VIRGIN;
                    virgin = false;
                }
                link_partial(&mut list.head, page);
                fill_from_list(&mut list.head, &mut chain, &mut count, &mut virgin);
            }
        }

        if count == 0 {
            let (raw, fresh) = map_heap_pages(1);
            if !raw.is_null() {
                let page = raw.cast::<PageHeader>();
                (*page).init(class);
                if fresh {
                    MAPPED_PAGES.fetch_add(1, Ordering::Relaxed);
                }
                MAP_CALLS.fetch_add(1, Ordering::Relaxed);
                SMALL_MAP_CALLS.fetch_add(1, Ordering::Relaxed);
                let mut list = self.classes[class].lock();
                link_partial(&mut list.head, page);
                fill_from_list(&mut list.head, &mut chain, &mut count, &mut virgin);
            } else {
                virgin = false;
            }
        }

        (chain, count, virgin)
    }

    /// Return a chain of `n` blocks, all belonging to `page`, to that page.
    pub(crate) unsafe fn release_blocks(&self, page: *mut PageHeader, chain: *mut u8, n: u16) {
        self.release_blocks_with_tail(page, chain, chain, n);
    }

    pub(crate) unsafe fn release_blocks_with_tail(
        &self,
        page: *mut PageHeader,
        head: *mut u8,
        tail: *mut u8,
        n: u16,
    ) {
        let class = (*page).class as usize;
        let fate = {
            let mut list = self.classes[class].lock();
            release_inner(&mut list, page, head, tail, n)
        };
        act_page_fate(page, fate);
    }

    pub(crate) unsafe fn release_many(&self, class: usize, chunks: &[PageReleaseChunk]) {
        if chunks.is_empty() {
            return;
        }
        const BATCH: usize = 128;
        for batch in chunks.chunks(BATCH) {
            let mut fates = [PageFate::Keep; BATCH];
            {
                let mut list = self.classes[class].lock();
                for (i, chunk) in batch.iter().enumerate() {
                    debug_assert_eq!((*chunk.page).class as usize, class);
                    fates[i] = if chunk.n == (*chunk.page).used {
                        retire_page_inner(&mut list, chunk.page)
                    } else {
                        release_inner(&mut list, chunk.page, chunk.head, chunk.tail, chunk.n)
                    };
                }
            }
            for (chunk, fate) in batch.iter().zip(fates.iter()) {
                act_page_fate(chunk.page, *fate);
            }
        }
    }

    pub(crate) unsafe fn release_bin_chunks(
        &self,
        class: usize,
        chain: *mut u8,
        len: u32,
        chunks: &mut [PageReleaseChunk],
    ) {
        if len == 0 || chunks.is_empty() {
            return;
        }
        debug_assert!(chunks.len() <= MAX_PAGE_RELEASE_GROUPS);
        // Only `0..chunks.len()` is ever read below, but the array is still
        // initialized in full — 2056 bytes memset on every flush. `MaybeUninit`
        // avoids that; each slot is written before it is read.
        let mut fate_storage: [MaybeUninit<PageFate>; MAX_PAGE_RELEASE_GROUPS] =
            [const { MaybeUninit::uninit() }; MAX_PAGE_RELEASE_GROUPS];
        let mut partial = false;
        {
            let mut list = self.classes[class].lock();
            for g in chunks.iter_mut() {
                debug_assert_eq!((*g.page).class as usize, class);
                g.head = ptr::null_mut();
                g.tail = ptr::null_mut();
                let count = g.n & !PAGE_RELEASE_RETIRED;
                let retire = count == (*g.page).used;
                g.n = count | if retire { PAGE_RELEASE_RETIRED } else { 0 };
                partial |= !retire;
            }
            if partial {
                // Walk the chain once, routing each block to its page's slot.
                //
                // This used to be `while chunks[slot].page != page { slot += 1 }`
                // with no bound: an out-of-bounds read if the caller's grouping
                // ever disagreed with the chain. Now it is bounded, and a block
                // whose page is not in `chunks` is dropped rather than walked
                // off the end. The last hit is memoised because blocks freed
                // together are usually free-run by page, which turns most of
                // this into a single compare.
                //
                // Worst case is still O(len x groups). That is deliberate: this
                // only runs on the thread-exit flush (`flush_bin`, the hot
                // trim path, goes through `release_many`), and an O(1) page
                // index would cost more stack and complexity than the scan
                // saves on a cold path.
                let mut last_page: *mut PageHeader = ptr::null_mut();
                let mut last_slot = 0usize;
                let mut cursor = chain;
                for _ in 0..len {
                    let next = next_of(cursor);
                    let page = PageHeader::of(cursor);
                    let mut slot = last_slot;
                    if last_page != page {
                        slot = match chunks.iter().position(|g| g.page == page) {
                            Some(found) => found,
                            None => {
                                // Not ours: leave the link alone rather than
                                // reading past the end of `chunks`.
                                debug_assert!(false, "released block's page missing from chunks");
                                cursor = next;
                                continue;
                            }
                        };
                        last_page = page;
                        last_slot = slot;
                    }
                    let g = &mut chunks[slot];
                    if g.n & PAGE_RELEASE_RETIRED == 0 {
                        if g.head.is_null() {
                            g.head = cursor;
                        } else {
                            set_next(g.tail, cursor);
                        }
                        g.tail = cursor;
                        set_next(cursor, ptr::null_mut());
                    }
                    cursor = next;
                }
            }
            for (i, g) in chunks.iter().enumerate() {
                let fate = if g.n & PAGE_RELEASE_RETIRED != 0 {
                    retire_page_inner(&mut list, g.page)
                } else {
                    release_inner(
                        &mut list,
                        g.page,
                        g.head,
                        g.tail,
                        g.n & !PAGE_RELEASE_RETIRED,
                    )
                };
                fate_storage[i].write(fate);
            }
        }
        for (g, slot) in chunks.iter().zip(fate_storage.iter_mut()) {
            // Safe: every `0..chunks.len()` slot was written just above,
            // under the same iteration bound.
            let fate = unsafe { slot.assume_init() };
            act_page_fate(g.page, fate);
        }
    }

    /// Lock access to a class' partial list for external validation
    /// (debug double-free detection).
    #[cfg(debug_assertions)]
    pub(crate) fn debug_lock(&self, class: usize) -> MutexGuard<'_, ListHead> {
        self.classes[class].lock()
    }
}

pub(crate) static HEAP: GlobalHeap = GlobalHeap::new();

// ---------------------------------------------------------------------------
// Medium-span heap: one partial-span list per medium class, same sharding
// discipline as the small heap (no path ever holds two class locks). Spans
// are multi-page runs carved into medium blocks; refill batches are capped by
// the selected span's actual capacity.
// ---------------------------------------------------------------------------

/// Blocks moved from spans into a thread cache per slow-path take.
/// 16 (64 measured & rejected 2026-09-23: mixed-all 13.6M → 10.6M —
/// huge medium batches hoard cache budget and thrash trim/flush).
pub(crate) const MEDIUM_REFILL_BATCH: u32 = 16;

pub(crate) const fn medium_refill_batch(mclass: usize) -> u32 {
    let block = crate::classes::MEDIUM_CLASSES[mclass];
    let capacity = medium_capacity_for(block, span_pages_for(block));
    if capacity < MEDIUM_REFILL_BATCH as usize {
        capacity as u32
    } else {
        MEDIUM_REFILL_BATCH
    }
}

/// Fully-freed spans kept mapped per medium class before unmapping. Spans
/// are large (up to ~16 pages); the cap is byte-scaled in release_blocks
/// (see MAX_EMPTY_SPAN_BYTES) so small-medium classes keep several spans
/// while 60 KiB-class spans don't blow RSS.
/// 32 (was 8): mixed-all probe showed ~1000 SPAN_MAP_CALLS/s vs mimalloc's
/// 0 — the count cap bound long before the 2 MiB byte cap, so nearly-empty
/// spans were discarded instead of reused on the next take_blocks.
const EMPTY_SPAN_CACHE_PER_CLASS: u32 = 32;
/// Cap on retained empty-span bytes per medium class.
const MAX_EMPTY_SPAN_BYTES_PER_CLASS: usize = 8 * 1024 * 1024;
/// Cap on cold (discarded-physical, retained-virtual) span bytes per class.
/// Sized to swallow harness drain bursts (~96 MiB live freed at once across
/// ~13 classes) so steady-state churn re-carves instead of mmap/munmap.
#[cfg(target_pointer_width = "64")]
const MAX_COLD_SPAN_BYTES_PER_CLASS: usize = 256 * 1024 * 1024;
/// 32-bit address space can't afford deep virtual retention; keep cold as a
/// small burst buffer and unmap the rest (physical is what matters there).
#[cfg(not(target_pointer_width = "64"))]
const MAX_COLD_SPAN_BYTES_PER_CLASS: usize = 16 * 1024 * 1024;

/// Cold-span array slots per medium class. The byte cap binds first for big
/// spans; slots bound small-span counts (256 × 192 KiB ≈ 49 MiB).
const MAX_COLD_SPAN_SLOTS: usize = 256;

pub(crate) struct MSpanList {
    /// Partial spans (spare free blocks), doubly linked via prev/next.
    head: *mut SpanMaster,
    /// Fully free spans held for reuse; singly linked via `next`.
    /// Never discarded, so intrusive links stay valid.
    empty: *mut SpanMaster,
    empty_count: u32,
    empty_bytes: usize,
    /// Cold spans: virtual reservation retained, physical dropped via
    /// discard (madvise). Stored as (base, npages) VALUES — never intrusive
    /// links, because discard zeroes everything inside the span including
    /// any link fields. Re-carved on reuse.
    cold: [(*mut u8, u32); MAX_COLD_SPAN_SLOTS],
    cold_len: u32,
    cold_bytes: usize,
}

// Raw pointers are only manipulated while holding the enclosing Mutex.
unsafe impl Send for MSpanList {}

impl MSpanList {
    pub(crate) const fn new() -> Self {
        MSpanList {
            head: ptr::null_mut(),
            empty: ptr::null_mut(),
            empty_count: 0,
            empty_bytes: 0,
            cold: [(ptr::null_mut(), 0); MAX_COLD_SPAN_SLOTS],
            cold_len: 0,
            cold_bytes: 0,
        }
    }
}

pub(crate) struct MediumHeap {
    classes: [Mutex<MSpanList>; NUM_MEDIUM],
}

unsafe fn mlink_partial(list: &mut *mut SpanMaster, s: *mut SpanMaster) {
    (*s).prev = ptr::null_mut();
    (*s).next = *list;
    if !(*list).is_null() {
        (**list).prev = s;
    }
    *list = s;
    (*s).flags |= FLAG_IN_PARTIAL;
}

/// Returns true if the span was linked and has been removed.
unsafe fn munlink_partial(list: &mut *mut SpanMaster, s: *mut SpanMaster) -> bool {
    if (*s).flags & FLAG_IN_PARTIAL == 0 {
        return false;
    }
    let prev = (*s).prev;
    let next = (*s).next;
    if !prev.is_null() {
        (*prev).next = next;
    } else {
        *list = next;
    }
    if !next.is_null() {
        (*next).prev = prev;
    }
    (*s).prev = ptr::null_mut();
    (*s).next = ptr::null_mut();
    (*s).flags &= !FLAG_IN_PARTIAL;
    true
}

/// Pop up to `cap` blocks from the spans of one partial list. Caller must
/// hold the class' lock. `*virgin` stays true only if every contributing
/// span is still OS-zero.
unsafe fn mfill_from_list(
    list: &mut *mut SpanMaster,
    chain: &mut *mut u8,
    count: &mut u32,
    virgin: &mut bool,
    cap: u32,
) {
    while *count < cap {
        let span = *list;
        if span.is_null() {
            break;
        }
        if (*span).flags & FLAG_VIRGIN == 0 {
            *virgin = false;
        }
        match pop_block(&mut (*span).free_head) {
            Some(b) => {
                set_next(b, *chain);
                *chain = b;
                *count += 1;
                (*span).free_count -= 1;
                (*span).used += 1;
                if (*span).free_count == 0 {
                    munlink_partial(list, span);
                }
            }
            None => {
                // Empty span must never be on the partial list; recover anyway.
                munlink_partial(list, span);
            }
        }
    }
}

/// Post-lock fate of a released span: kept (nothing more to do) or over
/// caps (caller unmaps). Cold parking discards inline (see below).
#[derive(Clone, Copy)]
enum SpanFate {
    Keep,
    Unmap(usize),
}

/// One same-class span group for [`MediumHeap::release_many`]: the span
/// plus a pre-terminated chain (`head` linked through to `tail`, null at
/// tail) and its length. Built by `flush_mbin` while grouping.
#[derive(Clone, Copy)]
pub(crate) struct ReleaseChunk {
    pub(crate) span: *mut SpanMaster,
    pub(crate) head: *mut u8,
    pub(crate) tail: *mut u8,
    pub(crate) n: u32,
}

/// Splice `head..=tail` (n blocks of `span`) back onto the span. Tail is
/// supplied by the caller (flush groups track it; single frees use head)
/// so the hot path never walks the chain under the lock — that walk was
/// pure pointer-chasing on top of the cold `mclass` load at entry (perf
/// annotate: 85% of `release_blocks` stalled on `(*span).mclass`).
/// Syscalls happen in the caller, outside locks.
unsafe fn mrelease_inner(
    list: &mut MSpanList,
    span: *mut SpanMaster,
    head: *mut u8,
    tail: *mut u8,
    n: u32,
) -> SpanFate {
    // Freed blocks are dirty by definition.
    (*span).flags &= !FLAG_VIRGIN;
    set_next(tail, (*span).free_head);
    (*span).free_head = head;
    (*span).free_count += n;
    (*span).used -= n;
    if (*span).used == 0 {
        munlink_partial(&mut list.head, span);
        let span_bytes = (*span).mapped_bytes();
        // Byte-scaled retention: count cap AND byte cap. Keeps several
        // spans for small-medium classes, at most ~2 MiB per class hot.
        if list.empty_count < EMPTY_SPAN_CACHE_PER_CLASS
            && list.empty_bytes + span_bytes <= MAX_EMPTY_SPAN_BYTES_PER_CLASS
        {
            // Delayed reclamation: keep the span mapped for reuse.
            (*span).next = list.empty;
            list.empty = span;
            list.empty_count += 1;
            list.empty_bytes += span_bytes;
            SpanFate::Keep
        } else if (list.cold_len as usize) < MAX_COLD_SPAN_SLOTS
            && list.cold_bytes + span_bytes <= MAX_COLD_SPAN_BYTES_PER_CLASS
        {
            // Cold: drop physical, keep virtual. Array-stored (base,
            // npages) so the discard can't destroy the linkage.
            // Discard runs UNDER the lock: the span is exclusively
            // ours until unlock (used==0 observed above), so no
            // concurrent pop can hand out blocks mid-discard and lose
            // user writes. Discarding after unlock raced exactly so.
            let idx = list.cold_len as usize;
            list.cold[idx] = (span.cast::<u8>(), (*span).npages);
            list.cold_len += 1;
            list.cold_bytes += span_bytes;
            sys::discard(span.cast::<u8>(), span_bytes);
            SpanFate::Keep
        } else {
            #[cfg(all(any(unix, windows), feature = "std"))]
            if crate::arena::contains(span.cast::<u8>(), span_bytes) {
                crate::arena::medium_table_clear(span.cast::<u8>(), (*span).npages);
            }
            SpanFate::Unmap(span_bytes)
        }
    } else {
        if (*span).flags & FLAG_IN_PARTIAL == 0 {
            mlink_partial(&mut list.head, span);
        }
        SpanFate::Keep
    }
}

unsafe fn mact_fate(base: *mut u8, fate: SpanFate) {
    match fate {
        SpanFate::Keep => {}
        SpanFate::Unmap(bytes) => {
            // Arena-owned slices park in holes (no syscall, counters stay
            // balanced); legacy mappings need the true unmap + decrements.
            // Same shape as `crate::unmap_or_return` for large regions, but
            // with the span counter split.
            #[cfg(all(any(unix, windows), feature = "std"))]
            {
                if crate::arena::contains(base, bytes) {
                    crate::arena::release(base, bytes / PAGE_SIZE);
                    return;
                }
            }
            if sys::unmap(base, bytes) {
                MAPPED_PAGES.fetch_sub(1, Ordering::Relaxed);
                UNMAP_CALLS.fetch_add(1, Ordering::Relaxed);
                SPAN_UNMAP_CALLS.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

/// Map fresh heap pages (small pages or medium spans): arena commit first
/// (1 VMA op, 64 KiB-aligned by construction), legacy over-map-trim
/// fallback when the arena is unavailable. Fresh zeros either way, so the
/// caller keeps `FLAG_VIRGIN` set exactly as for legacy maps (carving
/// dirties only freelist-link words — the virgin invariant).
///
/// Returns `(base, fresh)`: `fresh` is true for genuinely new virtual
/// (arena bump or legacy map) and false for recommitted arena holes. The
/// caller counts one mapping op (`MAP_CALLS` + class split) per non-null
/// return but live virtual (`MAPPED_PAGES`) only when `fresh` is set,
/// mirroring `map_large_region`.
#[inline]
unsafe fn map_heap_pages(pages: usize) -> (*mut u8, bool) {
    #[cfg(all(any(unix, windows), feature = "std"))]
    {
        debug_assert_eq!(PAGE_SIZE, crate::arena::ARENA_ALIGN);
        let (base, fresh) = crate::arena::commit(pages);
        if !base.is_null() {
            debug_assert_eq!(base as usize & (PAGE_SIZE - 1), 0);
            return (base, fresh);
        }
    }
    let base = sys::map(pages * PAGE_SIZE);
    (base, !base.is_null())
}

impl MediumHeap {
    pub(crate) const fn new() -> Self {
        MediumHeap {
            classes: [const { Mutex::new(MSpanList::new()) }; NUM_MEDIUM],
        }
    }

    /// Acquire up to MEDIUM_REFILL_BATCH free blocks of `mclass` as an
    /// intrusive chain. Returns `(null, 0, _)` only on OS exhaustion.
    pub(crate) unsafe fn take_blocks(&self, mclass: usize) -> (*mut u8, u32, bool) {
        debug_assert!(mclass < NUM_MEDIUM);
        let refill_cap = medium_refill_batch(mclass);
        debug_assert!(refill_cap > 0);
        let mut chain: *mut u8 = ptr::null_mut();
        let mut count: u32 = 0;
        let mut virgin = true;

        {
            let mut list = self.classes[mclass].lock();
            mfill_from_list(
                &mut list.head,
                &mut chain,
                &mut count,
                &mut virgin,
                refill_cap,
            );

            if count == 0 && !list.empty.is_null() {
                let span = list.empty;
                list.empty = (*span).next;
                (*span).next = ptr::null_mut();
                list.empty_count -= 1;
                list.empty_bytes -= (*span).mapped_bytes();
                if (*span).flags & FLAG_VIRGIN == 0 {
                    virgin = false;
                }
                mlink_partial(&mut list.head, span);
                mfill_from_list(
                    &mut list.head,
                    &mut chain,
                    &mut count,
                    &mut virgin,
                    refill_cap,
                );
            }

            if count == 0 && list.cold_len > 0 {
                // Cold span: virtual reservation survived, contents didn't
                // (discard zeroes headers too — npages comes from the array,
                // never from inside the span). Re-carve (no syscalls) and
                // treat as non-virgin so calloc always memsets — safe even
                // if the discard was a no-op.
                list.cold_len -= 1;
                let cidx = list.cold_len as usize;
                let (base, pages) = list.cold[cidx];
                list.cold[cidx] = (ptr::null_mut(), 0);
                list.cold_bytes -= pages as usize * PAGE_SIZE;
                let span = base.cast::<SpanMaster>();
                // The cold park may have dropped the physical pages, which
                // leaves the range unreadable until it is recommitted (a
                // no-op on unix, where the mapping survived; on Windows the
                // `VirtualAlloc(MEM_COMMIT)` that makes the decommit usable).
                // Must happen before `init` writes the master header, and
                // under the same class lock that made the span ours.
                sys::recommit(base, pages as usize * PAGE_SIZE);
                (*span).init(mclass, pages);
                (*span).flags &= !FLAG_VIRGIN;
                virgin = false;
                mlink_partial(&mut list.head, span);
                mfill_from_list(
                    &mut list.head,
                    &mut chain,
                    &mut count,
                    &mut virgin,
                    refill_cap,
                );
            }
        }

        if count == 0 {
            let pages = span_pages_for(crate::classes::MEDIUM_CLASSES[mclass]);
            let (raw, fresh) = map_heap_pages(pages);
            if !raw.is_null() {
                let span = raw.cast::<SpanMaster>();
                (*span).init(mclass, pages as u32);
                #[cfg(all(any(unix, windows), feature = "std"))]
                if crate::arena::contains(raw, pages * PAGE_SIZE) {
                    crate::arena::medium_table_set(raw, pages as u32, span);
                }
                if fresh {
                    MAPPED_PAGES.fetch_add(1, Ordering::Relaxed);
                }
                MAP_CALLS.fetch_add(1, Ordering::Relaxed);
                SPAN_MAP_CALLS.fetch_add(1, Ordering::Relaxed);
                let mut list = self.classes[mclass].lock();
                mlink_partial(&mut list.head, span);
                mfill_from_list(
                    &mut list.head,
                    &mut chain,
                    &mut count,
                    &mut virgin,
                    refill_cap,
                );
            } else {
                virgin = false;
            }
        }

        (chain, count, virgin)
    }

    /// Return a chain of `n` blocks, all belonging to `span`, to that span.
    /// `mclass` and `tail` are caller-supplied: flush groups already know
    /// both; `free()`-style single frees pass `head == tail`. Avoids the
    /// cold header load and chain walk that dominated this fn under perf.
    pub(crate) unsafe fn release_blocks(
        &self,
        mclass: usize,
        span: *mut SpanMaster,
        head: *mut u8,
        tail: *mut u8,
        n: u32,
    ) {
        debug_assert!(mclass < NUM_MEDIUM);
        debug_assert!((*span).mclass as usize == mclass);
        let base = span.cast::<u8>();
        let fate = {
            let mut list = self.classes[mclass].lock();
            mrelease_inner(&mut list, span, head, tail, n)
        };
        mact_fate(base, fate);
    }

    /// Release several same-class span groups under one lock. Used by
    /// `flush_mbin`, which already grouped by master — one lock+unlock for
    /// the whole chunk instead of one per group. Fates are applied after
    /// unlock so unmapping never runs under the class lock.
    pub(crate) unsafe fn release_many(&self, mclass: usize, chunks: &[ReleaseChunk]) {
        debug_assert!(mclass < NUM_MEDIUM);
        if chunks.is_empty() {
            return;
        }
        // Stack fates: flush caps groups at MAX_MFLUSH_GROUPS (260).
        debug_assert!(chunks.len() <= 260);
        let mut fates = [SpanFate::Keep; 264];
        {
            let mut list = self.classes[mclass].lock();
            for (i, c) in chunks.iter().enumerate() {
                debug_assert!((*c.span).mclass as usize == mclass);
                fates[i] = mrelease_inner(&mut list, c.span, c.head, c.tail, c.n);
            }
        }
        for (c, fate) in chunks.iter().zip(fates.iter()) {
            mact_fate(c.span.cast::<u8>(), *fate);
        }
    }

    /// Lock access to a class' partial list for external validation
    /// (debug double-free detection).
    #[cfg(debug_assertions)]
    pub(crate) fn debug_lock_medium(&self, mclass: usize) -> MutexGuard<'_, MSpanList> {
        self.classes[mclass].lock()
    }
}

pub(crate) static MEDIUM_HEAP: MediumHeap = MediumHeap::new();

// ---------------------------------------------------------------------------
// Big-span heap: one partial-span list per big class, mirroring MediumHeap
// deliberately instead of sharing code (the medium invariants around
// sub-headers, carving, and cold reuse were hard-won; see
// DESIGN_SPANS_BIG.md §5.4). Big spans hold blocks past the 64 KiB chunk
// cap from one meta chunk plus pure data chunks; lookup goes through the
// arena side table, never masking. Arena targets only.
// ---------------------------------------------------------------------------

/// Blocks moved from big spans into a thread cache per slow-path take.
/// Smaller than the medium batch: big blocks are huge (up to 1 MiB), so
/// 4 per refill already moves ~4 MiB; measure 2/4/8 during tuning.
#[cfg(all(any(unix, windows), feature = "std"))]
pub(crate) const BIG_REFILL_BATCH: u32 = 4;

/// Fully-freed big spans kept mapped per big class before unmapping.
/// Byte-scaled like the medium caps (a few big spans hot; spans run to
/// ~8 MiB, so the count cap alone would retain far too little).
#[cfg(all(any(unix, windows), feature = "std"))]
const EMPTY_BIG_SPAN_CACHE_PER_CLASS: u32 = 4;
#[cfg(all(any(unix, windows), feature = "std"))]
const MAX_EMPTY_BIG_SPAN_BYTES_PER_CLASS: usize = 8 * 1024 * 1024;
/// Cap on cold (discarded-physical, retained-virtual) big-span bytes per
/// class. Deep on 64-bit where virtual is free (starting values; tune by
/// bench with RSS assertions — see DESIGN_SPANS_BIG.md open question 3).
#[cfg(all(target_pointer_width = "64", any(unix, windows), feature = "std"))]
const MAX_COLD_BIG_SPAN_BYTES_PER_CLASS: usize = 256 * 1024 * 1024;
#[cfg(all(not(target_pointer_width = "64"), any(unix, windows), feature = "std"))]
const MAX_COLD_BIG_SPAN_BYTES_PER_CLASS: usize = 16 * 1024 * 1024;

/// Cold big-span array slots per class (values, never intrusive links —
/// same discard lesson as medium spans).
#[cfg(all(any(unix, windows), feature = "std"))]
const MAX_COLD_BIG_SPAN_SLOTS: usize = 256;

#[cfg(all(any(unix, windows), feature = "std"))]
pub(crate) struct BSpanList {
    /// Partial spans (spare free blocks), doubly linked via prev/next.
    head: *mut BigMaster,
    /// Fully free spans held for reuse; singly linked via `next`.
    /// Never discarded, so intrusive links stay valid.
    empty: *mut BigMaster,
    empty_count: u32,
    empty_bytes: usize,
    /// Cold spans: virtual reservation retained, physical dropped via
    /// discard. Stored as (base, npages) VALUES — never intrusive links,
    /// because discard zeroes everything inside the span. Re-carved (no
    /// side-table rewrite: entries still point at the same master) on
    /// reuse.
    cold: [(*mut u8, u32); MAX_COLD_BIG_SPAN_SLOTS],
    cold_len: u32,
    cold_bytes: usize,
}

// Raw pointers are only manipulated while holding the enclosing Mutex.
#[cfg(all(any(unix, windows), feature = "std"))]
unsafe impl Send for BSpanList {}

#[cfg(all(any(unix, windows), feature = "std"))]
impl BSpanList {
    pub(crate) const fn new() -> Self {
        BSpanList {
            head: ptr::null_mut(),
            empty: ptr::null_mut(),
            empty_count: 0,
            empty_bytes: 0,
            cold: [(ptr::null_mut(), 0); MAX_COLD_BIG_SPAN_SLOTS],
            cold_len: 0,
            cold_bytes: 0,
        }
    }
}

#[cfg(all(any(unix, windows), feature = "std"))]
pub(crate) struct BigHeap {
    classes: [Mutex<BSpanList>; NUM_BIG],
}

#[cfg(all(any(unix, windows), feature = "std"))]
unsafe fn blink_partial(list: &mut *mut BigMaster, s: *mut BigMaster) {
    (*s).prev = ptr::null_mut();
    (*s).next = *list;
    if !(*list).is_null() {
        (**list).prev = s;
    }
    *list = s;
    (*s).flags |= FLAG_IN_PARTIAL;
}

/// Returns true if the span was linked and has been removed.
#[cfg(all(any(unix, windows), feature = "std"))]
unsafe fn bunlink_partial(list: &mut *mut BigMaster, s: *mut BigMaster) -> bool {
    if (*s).flags & FLAG_IN_PARTIAL == 0 {
        return false;
    }
    let prev = (*s).prev;
    let next = (*s).next;
    if !prev.is_null() {
        (*prev).next = next;
    } else {
        *list = next;
    }
    if !next.is_null() {
        (*next).prev = prev;
    }
    (*s).prev = ptr::null_mut();
    (*s).next = ptr::null_mut();
    (*s).flags &= !FLAG_IN_PARTIAL;
    true
}

/// Pop up to `cap` blocks from the spans of one partial list. Caller must
/// hold the class' lock. `*virgin` stays true only if every contributing
/// span is still OS-zero.
#[cfg(all(any(unix, windows), feature = "std"))]
unsafe fn bfill_from_list(
    list: &mut *mut BigMaster,
    chain: &mut *mut u8,
    count: &mut u32,
    virgin: &mut bool,
    cap: u32,
) {
    while *count < cap {
        let span = *list;
        if span.is_null() {
            break;
        }
        if (*span).flags & FLAG_VIRGIN == 0 {
            *virgin = false;
        }
        match pop_block(&mut (*span).free_head) {
            Some(b) => {
                set_next(b, *chain);
                *chain = b;
                *count += 1;
                (*span).free_count -= 1;
                (*span).used += 1;
                if (*span).free_count == 0 {
                    bunlink_partial(list, span);
                }
            }
            None => {
                // Empty span must never be on the partial list; recover anyway.
                bunlink_partial(list, span);
            }
        }
    }
}

/// Post-lock fate of a released big span: kept (nothing more to do) or
/// over caps (caller unmaps or parks in arena holes). Cold parking
/// discards inline (see below).
#[cfg(all(any(unix, windows), feature = "std"))]
enum BigSpanFate {
    Keep,
    Unmap(usize),
}

/// Splice `chain` (n blocks of `span`) back onto the span. Syscalls happen
/// in the caller, outside locks — except the cold discard, which runs
/// UNDER the lock (exclusive ownership pre-unlock; same race medium spans
/// hit the hard way), and the side-table clear on Unmap, which also runs
/// under the lock so no concurrent lookup can observe a parked-then-gone
/// span (see below).
#[cfg(all(any(unix, windows), feature = "std"))]
unsafe fn brelease_inner(
    list: &mut BSpanList,
    span: *mut BigMaster,
    chain: *mut u8,
    n: u32,
) -> BigSpanFate {
    // Freed blocks are dirty by definition.
    (*span).flags &= !FLAG_VIRGIN;
    let mut tail = chain;
    while !next_of(tail).is_null() {
        tail = next_of(tail);
    }
    set_next(tail, (*span).free_head);
    (*span).free_head = chain;
    (*span).free_count += n;
    (*span).used -= n;
    if (*span).used == 0 {
        bunlink_partial(&mut list.head, span);
        let span_bytes = (*span).mapped_bytes();
        // Byte-scaled retention: count cap AND byte cap.
        if list.empty_count < EMPTY_BIG_SPAN_CACHE_PER_CLASS
            && list.empty_bytes + span_bytes <= MAX_EMPTY_BIG_SPAN_BYTES_PER_CLASS
        {
            // Delayed reclamation: keep the span mapped for reuse.
            // Side-table entries stay valid (still mapped, same master).
            (*span).next = list.empty;
            list.empty = span;
            list.empty_count += 1;
            list.empty_bytes += span_bytes;
            BigSpanFate::Keep
        } else if (list.cold_len as usize) < MAX_COLD_BIG_SPAN_SLOTS
            && list.cold_bytes + span_bytes <= MAX_COLD_BIG_SPAN_BYTES_PER_CLASS
        {
            // Cold: drop physical, keep virtual. Array-stored (base,
            // npages); table entries stay valid (same master on
            // re-carve — never rewritten, never stale).
            // Discard runs UNDER the lock: exclusive ownership
            // pre-unlock, same discipline as medium spans.
            let idx = list.cold_len as usize;
            list.cold[idx] = (span.cast::<u8>(), (*span).npages);
            list.cold_len += 1;
            list.cold_bytes += span_bytes;
            sys::discard(span.cast::<u8>(), span_bytes);
            BigSpanFate::Keep
        } else {
            // Over caps: forget the side-table entries NOW (under lock),
            // before the caller unmaps or parks the slice in arena holes.
            // After this point no lookup may resolve into this span.
            crate::arena::big_table_clear(span.cast::<u8>(), (*span).npages);
            BigSpanFate::Unmap(span_bytes)
        }
    } else {
        if (*span).flags & FLAG_IN_PARTIAL == 0 {
            blink_partial(&mut list.head, span);
        }
        BigSpanFate::Keep
    }
}

#[cfg(all(any(unix, windows), feature = "std"))]
unsafe fn bact_fate(base: *mut u8, fate: BigSpanFate) {
    match fate {
        BigSpanFate::Keep => {}
        BigSpanFate::Unmap(bytes) => {
            // Table already cleared under the lock in brelease_inner.
            // Arena-owned slices park in holes (no syscall, counters stay
            // balanced); legacy mappings need the true unmap + decrements.
            if crate::arena::contains(base, bytes) {
                crate::arena::release(base, bytes / PAGE_SIZE);
                return;
            }
            if sys::unmap(base, bytes) {
                MAPPED_PAGES.fetch_sub(1, Ordering::Relaxed);
                UNMAP_CALLS.fetch_add(1, Ordering::Relaxed);
                BIG_UNMAP_CALLS.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

#[cfg(all(any(unix, windows), feature = "std"))]
impl BigHeap {
    pub(crate) const fn new() -> Self {
        BigHeap {
            classes: [const { Mutex::new(BSpanList::new()) }; NUM_BIG],
        }
    }

    /// Acquire up to BIG_REFILL_BATCH free blocks of `bclass` as an
    /// intrusive chain. Returns `(null, 0, _)` when the arena is
    /// unavailable (callers fall back to the large path — big spans exist
    /// only in the arena, so there is no legacy-mapped fallback here) or
    /// on OS exhaustion.
    pub(crate) unsafe fn take_blocks(&self, bclass: usize) -> (*mut u8, u32, bool) {
        let mut chain: *mut u8 = ptr::null_mut();
        let mut count: u32 = 0;
        let mut virgin = true;

        {
            let mut list = self.classes[bclass].lock();
            bfill_from_list(
                &mut list.head,
                &mut chain,
                &mut count,
                &mut virgin,
                BIG_REFILL_BATCH,
            );

            if count == 0 && !list.empty.is_null() {
                let span = list.empty;
                list.empty = (*span).next;
                (*span).next = ptr::null_mut();
                list.empty_count -= 1;
                list.empty_bytes -= (*span).mapped_bytes();
                if (*span).flags & FLAG_VIRGIN == 0 {
                    virgin = false;
                }
                blink_partial(&mut list.head, span);
                bfill_from_list(
                    &mut list.head,
                    &mut chain,
                    &mut count,
                    &mut virgin,
                    BIG_REFILL_BATCH,
                );
            }

            if count == 0 && list.cold_len > 0 {
                // Cold big span: virtual survived, contents didn't (discard
                // zeroes headers too — npages comes from the array, never
                // from inside the span). Re-carve (no syscalls, no table
                // rewrite — entries still point at this master) and treat
                // as non-virgin so calloc always memsets.
                list.cold_len -= 1;
                let cidx = list.cold_len as usize;
                let (base, pages) = list.cold[cidx];
                list.cold[cidx] = (ptr::null_mut(), 0);
                list.cold_bytes -= pages as usize * PAGE_SIZE;
                let span = base.cast::<BigMaster>();
                // See the medium cold pop: recommit before the first write to
                // the master header.
                sys::recommit(base, pages as usize * PAGE_SIZE);
                (*span).init(bclass, pages);
                (*span).flags &= !FLAG_VIRGIN;
                virgin = false;
                blink_partial(&mut list.head, span);
                bfill_from_list(
                    &mut list.head,
                    &mut chain,
                    &mut count,
                    &mut virgin,
                    BIG_REFILL_BATCH,
                );
            }
        }

        if count == 0 {
            let pages = big_span_pages_for(crate::classes::BIG_CLASSES[bclass]);
            let (raw, fresh) = crate::arena::commit(pages);
            if !raw.is_null() {
                let span = raw.cast::<BigMaster>();
                (*span).init(bclass, pages as u32);
                // Record every page in the side table BEFORE the span
                // becomes visible (still under no other lock, but no other
                // thread can reach it yet — it is exclusively ours until
                // linked below).
                crate::arena::big_table_set(raw, pages as u32, span);
                if fresh {
                    MAPPED_PAGES.fetch_add(1, Ordering::Relaxed);
                }
                MAP_CALLS.fetch_add(1, Ordering::Relaxed);
                BIG_MAP_CALLS.fetch_add(1, Ordering::Relaxed);
                let mut list = self.classes[bclass].lock();
                blink_partial(&mut list.head, span);
                bfill_from_list(
                    &mut list.head,
                    &mut chain,
                    &mut count,
                    &mut virgin,
                    BIG_REFILL_BATCH,
                );
            } else {
                virgin = false;
            }
        }

        (chain, count, virgin)
    }

    /// Return a chain of `n` blocks, all belonging to `span`, to that span.
    pub(crate) unsafe fn release_blocks(&self, span: *mut BigMaster, chain: *mut u8, n: u32) {
        let bclass = (*span).bclass as usize;
        let base = span.cast::<u8>();
        let fate = {
            let mut list = self.classes[bclass].lock();
            brelease_inner(&mut list, span, chain, n)
        };
        bact_fate(base, fate);
    }

    /// Lock access to a class' partial list for external validation
    /// (debug double-free detection).
    #[cfg(debug_assertions)]
    pub(crate) fn debug_lock_big(&self, bclass: usize) -> MutexGuard<'_, BSpanList> {
        self.classes[bclass].lock()
    }
}

#[cfg(all(any(unix, windows), feature = "std"))]
pub(crate) static BIG_HEAP: BigHeap = BigHeap::new();

#[cfg(test)]
mod tests {
    use super::*;

    fn take_and_release(heap: &GlobalHeap, class: usize) -> (u32, usize, bool) {
        unsafe {
            let (chain, count, virgin) = heap.take_blocks(class);
            assert!(!chain.is_null(), "take_blocks returned no memory");
            assert!(count > 0);
            let page = PageHeader::of(chain);
            assert!(!page.is_null());
            let capacity = (*page).capacity();
            heap.release_blocks(page, chain, count as u16);
            (count, capacity, virgin)
        }
    }

    #[test]
    fn fresh_page_refill_fills_batch() {
        // Regression: fill_from_list used to stop after the first block of a
        // freshly mapped page, so a refill returned one block instead of a
        // batch. A class-0 page has room for far more than REFILL_BATCH.
        let heap = GlobalHeap::new();
        let (count, _, virgin) = take_and_release(&heap, 0);
        assert_eq!(count, REFILL_BATCH);
        assert!(virgin, "a freshly mapped page must be reported as OS-zero");
    }

    #[test]
    fn refill_respects_page_capacity() {
        // 8 KiB blocks leave room for seven blocks in a 64 KiB page. The
        // refill must stop at capacity instead of claiming REFILL_BATCH.
        let class = crate::classes::class_for_size(8192);
        let heap = GlobalHeap::new();
        let (count, capacity, _) = take_and_release(&heap, class);
        assert_eq!(count as usize, capacity);
        assert!(capacity < REFILL_BATCH as usize);
    }
}
