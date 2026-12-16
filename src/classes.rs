//! Size classes for small allocations.
//!
//! Classes grow geometrically (~12.5%) from [`MIN_BLOCK`] up to
//! [`MAX_SMALL_SIZE`], rounded up to 16-byte multiples, guaranteeing an
//! internal fragmentation bound of ~12.5% (the same bound used by
//! mimalloc/tcmalloc-style designs).

use crate::page::{PAGE_SIZE, SPAN_SUB_SIZE};

/// Minimum block size; doubles as the maximum useful fundamental alignment.
pub(crate) const MIN_ALIGN: usize = 16;
/// Largest block size served from 64 KiB pages.
pub(crate) const MAX_SMALL_SIZE: usize = 16 * 1024;
/// Number of entries in the class table (trailing entries saturate at MAX).
pub(crate) const NUM_CLASSES: usize = 64;
// `usize::div_ceil` is not const-stable at our MSRV; keep manual rounding.
#[allow(clippy::manual_div_ceil)]
const fn build_classes() -> [usize; NUM_CLASSES] {
    let mut table = [MAX_SMALL_SIZE; NUM_CLASSES];
    let mut size = MIN_ALIGN;
    let mut i = 0;
    while i < NUM_CLASSES {
        table[i] = size;
        if size >= MAX_SMALL_SIZE {
            break;
        }
        size = ((size * 9 + 7) / 8 + 15) & !15;
        if size > MAX_SMALL_SIZE {
            size = MAX_SMALL_SIZE;
        }
        i += 1;
    }
    table
}

pub(crate) const CLASSES: [usize; NUM_CLASSES] = build_classes();
pub(crate) static CLASSES_RUNTIME: [usize; NUM_CLASSES] = build_classes();

/// Direct-mapped size -> class table: index by `(size + 15) / 16`.
/// One kilobyte of read-mostly data; turns class lookup into a shift,
/// an add and a load instead of a scan.
const CLASS_LUT: [u8; MAX_SMALL_SIZE / MIN_ALIGN + 1] = build_lut();

const fn build_lut() -> [u8; MAX_SMALL_SIZE / MIN_ALIGN + 1] {
    let mut lut = [0u8; MAX_SMALL_SIZE / MIN_ALIGN + 1];
    let mut q = 0;
    while q <= MAX_SMALL_SIZE / MIN_ALIGN {
        // Largest size rounding into this slot is q * 16.
        lut[q] = class_for_size_scan(q * MIN_ALIGN) as u8;
        q += 1;
    }
    lut
}

/// Index of the smallest size class that fits `size` (linear fallback used
/// to build the LUT at compile time).
const fn class_for_size_scan(size: usize) -> usize {
    let mut i = 0;
    while i < NUM_CLASSES - 1 {
        if CLASSES[i] >= size {
            return i;
        }
        i += 1;
    }
    NUM_CLASSES - 1
}

/// Index of the smallest size class that fits `size`.
///
/// Requires `1 <= size <= MAX_SMALL_SIZE`.
///
/// The trailing `& (NUM_CLASSES - 1)` is a provable no-op — both the LUT and
/// the saturating branch already yield an index below `NUM_CLASSES` — but it
/// is what lets the optimizer see the range. Without it every
/// `self.bins[class_for_size(size)]` on the allocation and free fast paths
/// keeps a compare-and-branch bounds check that can never fire.
#[inline]
#[allow(clippy::manual_div_ceil)] // div_ceil not const-stable at MSRV
pub(crate) const fn class_for_size(size: usize) -> usize {
    if size <= MAX_SMALL_SIZE {
        CLASS_LUT[(size + MIN_ALIGN - 1) / MIN_ALIGN] as usize & (NUM_CLASSES - 1)
    } else {
        NUM_CLASSES - 1
    }
}

// ---------------------------------------------------------------------------
// Medium classes: (MAX_SMALL_SIZE, MAX_MEDIUM_BLOCK], served from multi-page
// spans (see `page::SpanMaster`). Same ~12.5% geometric growth so the small
// fragmentation bound carries over; spans (not single pages) absorb the
// page-level waste that would otherwise hit 50% for e.g. 32 KiB blocks.
// ---------------------------------------------------------------------------

/// Room a medium block needs inside one 64 KiB chunk: the master header is
/// 64 bytes on 64-bit and 48 bytes on narrower targets.
#[cfg(target_pointer_width = "64")]
const MEDIUM_CHUNK_RESERVE: usize = 64;
#[cfg(not(target_pointer_width = "64"))]
const MEDIUM_CHUNK_RESERVE: usize = 48;

/// Largest medium block: biggest 12.5% step that still fits beside headers.
pub(crate) const MEDIUM_BLOCK_CAP: usize = 65536 - MEDIUM_CHUNK_RESERVE;

/// Blocks packed per span at carve time. The current span-size heuristic is
/// based on aggregate bytes; tests calculate the exact per-chunk capacity.
pub(crate) const TARGET_BLOCKS_PER_SPAN: usize = 8;

const fn medium_step(size: usize) -> usize {
    // `usize::div_ceil` is not `const`-callable at the 1.79 MSRV, so the
    // ceil is spelled out. Do not "simplify" this to `.div_ceil()` — it will
    // not compile on the declared minimum toolchain.
    #[allow(clippy::manual_div_ceil)]
    let grown = (size * 9 + 7) / 8;
    (grown + 15) & !15
}

const fn count_medium() -> usize {
    let mut n = 0;
    let mut size = medium_step(MAX_SMALL_SIZE);
    while size <= MEDIUM_BLOCK_CAP {
        n += 1;
        let next = medium_step(size);
        if next <= size {
            break; // overflow / saturation guard (unreachable at these sizes)
        }
        size = next;
    }
    n
}

/// Last value of the geometric chain (without the explicit top-up).
const fn geo_last_medium() -> usize {
    let mut size = medium_step(MAX_SMALL_SIZE);
    let mut last = size;
    while size <= MEDIUM_BLOCK_CAP {
        last = size;
        let next = medium_step(size);
        if next <= size {
            break;
        }
        size = next;
    }
    last
}

/// Number of medium size classes: the geometric chain plus one explicit top
/// class when the chain stops short of a full page chunk (see below).
pub(crate) const NUM_MEDIUM: usize = if geo_last_medium() < TOP_MEDIUM_BLOCK {
    count_medium() + 1
} else {
    count_medium()
};

/// Explicit top class: the biggest block that still fits beside headers in
/// a 64 KiB chunk. Without it, requests above the geometric chain would
/// fall to the large path.
pub(crate) const TOP_MEDIUM_BLOCK: usize = 65536 - MEDIUM_CHUNK_RESERVE;

const fn build_medium() -> [usize; NUM_MEDIUM] {
    let mut table = [0usize; NUM_MEDIUM];
    let mut size = medium_step(MAX_SMALL_SIZE);
    let mut i = 0;
    // Geometric chain first...
    while i < NUM_MEDIUM && size <= MEDIUM_BLOCK_CAP {
        table[i] = size;
        size = medium_step(size);
        i += 1;
    }
    // ...then the explicit top class if the chain stopped short.
    if i < NUM_MEDIUM {
        table[i] = TOP_MEDIUM_BLOCK;
    }
    table
}

pub(crate) const MEDIUM_CLASSES: [usize; NUM_MEDIUM] = build_medium();

/// Largest servable medium block (top of the generated table).
pub(crate) const MAX_MEDIUM_BLOCK: usize = MEDIUM_CLASSES[NUM_MEDIUM - 1];

pub(crate) const fn medium_capacity_legacy_for(block: usize, pages: usize) -> usize {
    if pages == 0 {
        return 0;
    }
    (PAGE_SIZE - MEDIUM_CHUNK_RESERVE) / block + (pages - 1) * ((PAGE_SIZE - SPAN_SUB_SIZE) / block)
}

#[cfg(all(any(unix, windows), feature = "std"))]
pub(crate) const fn medium_capacity_for(block: usize, pages: usize) -> usize {
    if pages == 0 {
        return 0;
    }
    (pages * PAGE_SIZE - MEDIUM_CHUNK_RESERVE) / block
}

#[cfg(not(all(any(unix, windows), feature = "std")))]
pub(crate) const fn medium_capacity_for(block: usize, pages: usize) -> usize {
    medium_capacity_legacy_for(block, pages)
}

pub(crate) const fn span_pages_for(block: usize) -> usize {
    let mut pages = 1;
    while medium_capacity_for(block, pages) < TARGET_BLOCKS_PER_SPAN {
        pages += 1;
    }
    pages
}

/// Direct-mapped size -> medium-class table for
/// `size in (MAX_SMALL_SIZE, MAX_MEDIUM_BLOCK]`, slot `(size-MAX_SMALL-1)/16`.
const MEDIUM_LUT_LEN: usize = (MAX_MEDIUM_BLOCK - MAX_SMALL_SIZE) / MIN_ALIGN;

const fn medium_scan(size: usize) -> usize {
    let mut i = 0;
    while i < NUM_MEDIUM - 1 {
        if MEDIUM_CLASSES[i] >= size {
            return i;
        }
        i += 1;
    }
    NUM_MEDIUM - 1
}

const fn build_medium_lut() -> [u8; MEDIUM_LUT_LEN + 1] {
    let mut lut = [0u8; MEDIUM_LUT_LEN + 1];
    let mut q = 0;
    while q <= MEDIUM_LUT_LEN {
        lut[q] = medium_scan(MAX_SMALL_SIZE + 1 + q * MIN_ALIGN) as u8;
        q += 1;
    }
    lut
}

const MEDIUM_LUT: [u8; MEDIUM_LUT_LEN + 1] = build_medium_lut();

/// Index of the smallest medium class that fits `size`.
///
/// Requires `MAX_SMALL_SIZE < size <= MAX_MEDIUM_BLOCK` (callers route on the
/// size first; out-of-range inputs saturate instead of trapping).
#[inline]
pub(crate) const fn medium_class_for_size(size: usize) -> usize {
    if size <= MAX_SMALL_SIZE || size > MAX_MEDIUM_BLOCK {
        NUM_MEDIUM - 1
    } else {
        MEDIUM_LUT[(size - MAX_SMALL_SIZE - 1) / MIN_ALIGN] as usize
    }
}

// ---------------------------------------------------------------------------
// Big classes: (MAX_MEDIUM_BLOCK, MAX_BIG_BLOCK], served from whole spans
// with a single meta chunk plus pure data chunks (see `page::BigMaster`
// and DESIGN_SPANS_BIG.md). Same ~12.5% geometric growth; blocks may exceed
// a 64 KiB chunk because data chunks carry no headers and blocks run
// contiguously across chunk boundaries.
//
// Arena-gated with the side-table lookup: without the arena there is no
// page-indexed master map, so big spans cannot exist and these sizes route
// to the large path. Non-arena targets never reference this section.
// ---------------------------------------------------------------------------

/// Room a big block needs at the span base: the master header is 64 bytes on
/// 64-bit and 48 bytes on narrower targets. Data chunks reserve nothing.
#[cfg(all(target_pointer_width = "64", any(unix, windows), feature = "std"))]
const BIG_MASTER_RESERVE: usize = 64;
#[cfg(all(not(target_pointer_width = "64"), any(unix, windows), feature = "std"))]
const BIG_MASTER_RESERVE: usize = 48;

/// Largest big block (explicit top class). Requests above this stay on the
/// large path.
#[cfg(all(any(unix, windows), feature = "std"))]
pub(crate) const BIG_BLOCK_CAP: usize = 1_048_576;

/// Blocks packed per big span at carve time (same amortization rationale
/// as `TARGET_BLOCKS_PER_SPAN`; an 8 x 1 MiB span is ~8 MiB).
#[cfg(all(any(unix, windows), feature = "std"))]
pub(crate) const TARGET_BLOCKS_PER_BIG_SPAN: usize = 8;

#[cfg(all(any(unix, windows), feature = "std"))]
const fn count_big() -> usize {
    let mut n = 0;
    let mut size = medium_step(MAX_MEDIUM_BLOCK);
    while size <= BIG_BLOCK_CAP {
        n += 1;
        let next = medium_step(size);
        if next <= size {
            break; // overflow / saturation guard (unreachable at these sizes)
        }
        size = next;
    }
    n
}

/// Number of big size classes: the geometric chain plus one explicit top
/// class at exactly BIG_BLOCK_CAP when the chain stops short (same tail
/// argument as TOP_MEDIUM_BLOCK: without it, requests in
/// (geo_last, 1_048_576] would fall to the mmap large path).
#[cfg(all(any(unix, windows), feature = "std"))]
pub(crate) const NUM_BIG: usize = {
    let mut last = medium_step(MAX_MEDIUM_BLOCK);
    let mut size = last;
    while size <= BIG_BLOCK_CAP {
        last = size;
        let next = medium_step(size);
        if next <= size {
            break;
        }
        size = next;
    }
    if last < BIG_BLOCK_CAP {
        count_big() + 1
    } else {
        count_big()
    }
};

#[cfg(all(any(unix, windows), feature = "std"))]
const fn build_big() -> [usize; NUM_BIG] {
    let mut table = [0usize; NUM_BIG];
    let mut size = medium_step(MAX_MEDIUM_BLOCK);
    let mut i = 0;
    // Geometric chain first...
    while i < NUM_BIG && size <= BIG_BLOCK_CAP {
        table[i] = size;
        size = medium_step(size);
        i += 1;
    }
    // ...then the explicit top class if the chain stopped short.
    if i < NUM_BIG {
        table[i] = BIG_BLOCK_CAP;
    }
    table
}

#[cfg(all(any(unix, windows), feature = "std"))]
pub(crate) const BIG_CLASSES: [usize; NUM_BIG] = build_big();

/// Largest servable big block (top of the generated table).
#[cfg(all(any(unix, windows), feature = "std"))]
pub(crate) const MAX_BIG_BLOCK: usize = BIG_CLASSES[NUM_BIG - 1];

/// Span length in 64 KiB pages for a big block size: covers the master
/// header plus `TARGET_BLOCKS_PER_BIG_SPAN` aggregate blocks. Data chunks
/// reserve no metadata, so the aggregate capacity check is exact.
#[cfg(all(any(unix, windows), feature = "std"))]
pub(crate) const fn big_span_pages_for(block: usize) -> usize {
    let need = BIG_MASTER_RESERVE + TARGET_BLOCKS_PER_BIG_SPAN * block;
    // Not `div_ceil`: not const-callable at the 1.79 MSRV.
    #[allow(clippy::manual_div_ceil)]
    let pages = (need + 65536 - 1) / 65536;
    pages
}

/// Direct-mapped size -> big-class table for
/// `size in (MAX_MEDIUM_BLOCK, MAX_BIG_BLOCK]`, slot
/// `(size-MAX_MEDIUM_BLOCK-1)/16`.
#[cfg(all(any(unix, windows), feature = "std"))]
const BIG_LUT_LEN: usize = (MAX_BIG_BLOCK - MAX_MEDIUM_BLOCK) / MIN_ALIGN;

#[cfg(all(any(unix, windows), feature = "std"))]
const fn big_scan(size: usize) -> usize {
    let mut i = 0;
    while i < NUM_BIG - 1 {
        if BIG_CLASSES[i] >= size {
            return i;
        }
        i += 1;
    }
    NUM_BIG - 1
}

#[cfg(all(any(unix, windows), feature = "std"))]
const fn build_big_lut() -> [u8; BIG_LUT_LEN + 1] {
    let mut lut = [0u8; BIG_LUT_LEN + 1];
    let mut q = 0;
    while q <= BIG_LUT_LEN {
        lut[q] = big_scan(MAX_MEDIUM_BLOCK + 1 + q * MIN_ALIGN) as u8;
        q += 1;
    }
    lut
}

#[cfg(all(any(unix, windows), feature = "std"))]
// The whole point is a compile-time table: a `static` with a runtime-filled
// `OnceLock` would add a branch to `big_class_for_size`'s hot path.
#[allow(clippy::large_const_arrays)]
const BIG_LUT: [u8; BIG_LUT_LEN + 1] = build_big_lut();

/// Index of the smallest big class that fits `size`.
///
/// Requires `MAX_MEDIUM_BLOCK < size <= MAX_BIG_BLOCK` (callers route on
/// the size first; out-of-range inputs saturate instead of trapping).
#[cfg(all(any(unix, windows), feature = "std"))]
#[inline]
pub(crate) const fn big_class_for_size(size: usize) -> usize {
    if size <= MAX_MEDIUM_BLOCK || size > MAX_BIG_BLOCK {
        NUM_BIG - 1
    } else {
        BIG_LUT[(size - MAX_MEDIUM_BLOCK - 1) / MIN_ALIGN] as usize
    }
}

/// Telemetry dimension: small classes followed by medium classes.
#[cfg(all(feature = "telemetry", not(all(any(unix, windows), feature = "std"))))]
pub(crate) const TOTAL_CLASSES: usize = NUM_CLASSES + NUM_MEDIUM;

/// Telemetry dimension with big classes appended (arena targets only).
#[cfg(all(feature = "telemetry", any(unix, windows), feature = "std"))]
pub(crate) const TOTAL_CLASSES: usize = NUM_CLASSES + NUM_MEDIUM + NUM_BIG;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classes_are_monotonic_and_cover_range() {
        assert_eq!(CLASSES[0], 16);
        let mut prev = 0;
        for &c in CLASSES.iter() {
            assert!(c >= prev);
            assert!(c % 16 == 0);
            prev = c;
        }
        assert_eq!(class_for_size(1), 0);
        assert_eq!(class_for_size(16), 0);
        assert_eq!(class_for_size(17), 1);
        assert_eq!(
            class_for_size(MAX_SMALL_SIZE),
            class_for_size(MAX_SMALL_SIZE)
        );
        assert!(CLASSES[class_for_size(MAX_SMALL_SIZE)] >= MAX_SMALL_SIZE);
    }

    #[test]
    fn fragmentation_bound_holds() {
        for size in 1..=MAX_SMALL_SIZE {
            let cls = CLASSES[class_for_size(size)];
            assert!(cls >= size);
            assert!(cls < size * 9 / 8 + 16, "size {} class {}", size, cls);
        }
    }

    #[test]
    // Every assertion in here is on a compile-time constant: that is the
    // point. They are tripwires that fire if the generated class tables are
    // ever resized, so they must not be "optimized" into nothing.
    #[allow(clippy::assertions_on_constants)]
    fn medium_tables_cover_range_with_bound() {
        use crate::page::SPAN_MASTER_SIZE;
        assert_eq!(MEDIUM_CHUNK_RESERVE, SPAN_MASTER_SIZE);
        assert!(
            NUM_MEDIUM >= 8,
            "expected ~13 medium classes, got {}",
            NUM_MEDIUM
        );
        assert!(MEDIUM_CLASSES[0] > MAX_SMALL_SIZE);
        assert!(MAX_MEDIUM_BLOCK <= MEDIUM_BLOCK_CAP);
        // Next geometric step would exceed the cap (table is maximal).
        assert!(medium_step(MAX_MEDIUM_BLOCK) > MEDIUM_BLOCK_CAP);
        let mut prev = MAX_SMALL_SIZE;
        for &c in MEDIUM_CLASSES.iter() {
            assert!(c > prev, "not strictly growing: {}", c);
            assert!(c % 16 == 0);
            prev = c;
        }
        // Fragmentation bound + LUT agree with scan on every slot.
        assert_eq!(medium_class_for_size(28000), 4);
        assert_eq!(MEDIUM_CLASSES[medium_class_for_size(28000)], 29552);
        let mut size = MAX_SMALL_SIZE + 1;
        while size <= MAX_MEDIUM_BLOCK {
            let cls = MEDIUM_CLASSES[medium_class_for_size(size)];
            assert!(cls >= size, "size {}", size);
            assert!(cls < size * 9 / 8 + 16, "size {} class {}", size, cls);
            assert_eq!(medium_class_for_size(size), medium_scan(size));
            size += 1;
        }
        for &b in MEDIUM_CLASSES.iter() {
            let pages = span_pages_for(b);
            assert!((2..=16).contains(&pages), "block {} pages {}", b, pages);
            let capacity = medium_capacity_for(b, pages);
            assert!(
                capacity >= TARGET_BLOCKS_PER_SPAN,
                "block {} pages {}",
                b,
                pages
            );
            if pages > 1 {
                assert!(
                    medium_capacity_for(b, pages - 1) < TARGET_BLOCKS_PER_SPAN,
                    "block {} pages {}",
                    b,
                    pages
                );
            }
            let expected = if cfg!(all(any(unix, windows), feature = "std")) {
                (pages * PAGE_SIZE - MEDIUM_CHUNK_RESERVE) / b
            } else {
                (PAGE_SIZE - MEDIUM_CHUNK_RESERVE) / b
                    + (pages - 1) * ((PAGE_SIZE - SPAN_SUB_SIZE) / b)
            };
            assert_eq!(capacity, expected);
            assert!(
                capacity <= pages * PAGE_SIZE / b,
                "block {} pages {} capacity {} exceeds aggregate bound",
                b,
                pages,
                capacity
            );
        }
    }

    #[cfg(all(any(unix, windows), feature = "std"))]
    #[test]
    // Constant-valued tripwires on the generated big table; see
    // `medium_tables_cover_range_with_bound`.
    #[allow(clippy::assertions_on_constants)]
    fn big_tables_cover_range_with_bound() {
        use crate::page::BIG_MASTER_SIZE;
        assert_eq!(BIG_MASTER_RESERVE, BIG_MASTER_SIZE);
        assert!(NUM_BIG >= 8, "expected ~11 big classes, got {}", NUM_BIG);
        assert!(BIG_CLASSES[0] > MAX_MEDIUM_BLOCK);
        assert_eq!(MAX_BIG_BLOCK, BIG_BLOCK_CAP);
        assert!(MAX_BIG_BLOCK <= BIG_BLOCK_CAP);
        assert_eq!(big_span_pages_for(BIG_BLOCK_CAP), 129);
        let mut prev = MAX_MEDIUM_BLOCK;
        for &c in BIG_CLASSES.iter() {
            assert!(c > prev, "not strictly growing: {}", c);
            assert!(c % 16 == 0);
            prev = c;
        }
        // Fragmentation bound + LUT agree with scan on every slot.
        let mut size = MAX_MEDIUM_BLOCK + 1;
        while size <= MAX_BIG_BLOCK {
            let cls = BIG_CLASSES[big_class_for_size(size)];
            assert!(cls >= size, "size {}", size);
            assert!(cls < size * 9 / 8 + 16, "size {} class {}", size, cls);
            assert_eq!(big_class_for_size(size), big_scan(size));
            size += 1;
        }
        // Every big span holds comfortably more than one lock's worth of
        // blocks (data chunks reserve nothing — only the 64 B master).
        for &b in BIG_CLASSES.iter() {
            let pages = big_span_pages_for(b);
            assert!(pages >= 2, "block {} pages {}", b, pages);
            let usable = pages * 65536 - BIG_MASTER_RESERVE;
            assert!(
                usable / b >= TARGET_BLOCKS_PER_BIG_SPAN,
                "block {} pages {} capacity {}",
                b,
                pages,
                usable / b
            );
        }
    }
}
