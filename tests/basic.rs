use allox::{aligned_alloc, calloc, free, malloc, realloc, usable_size};
use std::alloc::{GlobalAlloc, Layout};

#[test]
fn zero_size_family_is_sound() {
    unsafe {
        // C-flavored free fns return null for zero size (conforming), so
        // every downstream entry point (free/realloc/usable_size) stays on
        // its null contract instead of probing headers of dangling pointers.
        assert!(malloc(0).is_null());
        assert!(calloc(0, 16).is_null());
        assert!(calloc(16, 0).is_null());
        assert!(aligned_alloc(16, 0).is_null());
        free(core::ptr::null_mut()); // noop, always sound
        assert_eq!(usable_size(core::ptr::null_mut()), 0);
        // realloc(null, n) == malloc(n).
        let p = realloc(core::ptr::null_mut(), 8);
        assert!(!p.is_null());
        core::ptr::write_bytes(p, 0xAB, 8);
        free(p);
        // realloc(live, 0) frees and returns null (C semantics).
        let q = malloc(64);
        assert!(!q.is_null());
        assert!(realloc(q, 0).is_null());
    }
}

#[test]
fn tiny_budget_churn_never_underflows() {
    // Guards the trim accounting invariant (cached_bytes == retained bytes).
    // Restores the default budget on drop so parallel tests are unaffected.
    struct RestoreBudget;
    impl Drop for RestoreBudget {
        fn drop(&mut self) {
            allox::set_thread_cache_budget(32 * 1024 * 1024);
        }
    }
    let _guard = RestoreBudget;
    unsafe {
        // Zero budget: every dealloc trips trim, usually with no single bin
        // over the 64-block trim threshold. The old code lied
        // `cached_bytes = target` on those epochs, lagging actual retention
        // until a later pop drove the counter below zero (debug panic in
        // `alloc`, silent wrap + over-trim storm in release).
        allox::set_thread_cache_budget(0);
        let mut live = Vec::with_capacity(256);
        for i in 0..5000usize {
            let size = 16 + (i * 37) % 4096;
            let p = allox::malloc(size);
            assert!(!p.is_null());
            core::ptr::write_bytes(p, 0xAB, size.min(4096));
            live.push(p);
            if live.len() > 64 {
                allox::free(live.remove(0));
            }
        }
        for p in live {
            allox::free(p);
        }
        allox::flush_current_thread();
    }
}

#[test]
fn global_realloc_zero_layout_grows_fresh() {
    unsafe {
        let a = allox::Allox;
        // Zero-size allocs are dangling by Rust convention; growing one to a
        // nonzero size must hand out fresh memory, never the dangling
        // pointer back (same-class identity must not fire on size 0).
        let l0 = Layout::from_size_align(0, 16).unwrap();
        let p = a.alloc(l0);
        assert_eq!(allox::usable_size(p), 0);
        let q = a.realloc(p, l0, 8);
        assert_ne!(
            q, p,
            "realloc must not return the zero-size dangling pointer"
        );
        assert!(!q.is_null());
        core::ptr::write_bytes(q, 0xAB, 8);
        a.dealloc(q, Layout::from_size_align(8, 16).unwrap());
        // Shrinking to zero still frees and yields a (dangling) pointer.
        let r = a.alloc(Layout::from_size_align(32, 8).unwrap());
        assert!(!r.is_null());
        let z = a.realloc(r, Layout::from_size_align(32, 8).unwrap(), 0);
        assert!(!z.is_null());
    }
}

#[test]
fn large_realloc_grows_without_copy_loss() {
    // Doubling growth 64 KiB -> 1 MiB: contents must survive every step
    // whether the kernel grows in place or relocates (or falls back to
    // alloc-copy-free on non-Linux / arena regions). The original 64 KiB
    // keeps its pattern; grown tails keep the 0x5A written each step.
    unsafe {
        const ORIG: usize = 65536;
        let mut size = ORIG;
        let mut p = malloc(size);
        assert!(!p.is_null());
        for i in 0..size {
            *p.add(i) = (i % 251) as u8;
        }
        while size < 1048576 {
            let nsize = size * 2;
            let np = realloc(p, nsize);
            assert!(!np.is_null());
            for i in 0..ORIG {
                assert_eq!(*np.add(i), (i % 251) as u8, "lost byte at {}", i);
            }
            for i in ORIG..size {
                assert_eq!(*np.add(i), 0x5A, "lost tail byte at {}", i);
            }
            assert!(usable_size(np) >= nsize);
            // Fresh tail is writable.
            core::ptr::write_bytes(np.add(size), 0x5A, nsize - size);
            p = np;
            size = nsize;
        }
        // Shrink path keeps the prefix and stays usable (prefix is inside
        // the original 64 KiB, so it still holds the initial pattern).
        let sp = realloc(p, 4096);
        assert!(!sp.is_null());
        for i in 0..4096 {
            assert_eq!(*sp.add(i), (i % 251) as u8, "shrink byte at {}", i);
        }
        free(sp);
    }
}

#[test]
fn global_realloc_large_grows_without_copy_loss() {
    use std::alloc::{GlobalAlloc, Layout};
    unsafe {
        let a = allox::Allox;
        const ORIG: usize = 70000; // large tier, odd size (not class-round)
        let mut size = ORIG;
        let mut layout = Layout::from_size_align(size, 16).unwrap();
        let mut p = a.alloc(layout);
        assert!(!p.is_null());
        for i in 0..size {
            *p.add(i) = (i % 251) as u8;
        }
        for _ in 0..3 {
            let nsize = size * 2 + 123;
            let np = a.realloc(p, layout, nsize);
            assert!(!np.is_null());
            for i in 0..ORIG {
                assert_eq!(*np.add(i), (i % 251) as u8, "lost byte at {}", i);
            }
            for i in ORIG..size {
                assert_eq!(*np.add(i), 0x5A, "lost tail byte at {}", i);
            }
            assert!(np as usize % 16 == 0, "alignment lost");
            core::ptr::write_bytes(np.add(size), 0x5A, nsize - size);
            p = np;
            layout = Layout::from_size_align(nsize, 16).unwrap();
            size = nsize;
        }
        a.dealloc(p, layout);
    }
}

#[test]
fn malloc_free_all_sizes_roundtrip() {
    unsafe {
        for batch_start in (1..=64 * 1024usize).step_by(256) {
            let batch_end = (batch_start + 256).min(64 * 1024 + 1);
            let mut ptrs = Vec::with_capacity(batch_end - batch_start);
            for size in batch_start..batch_end {
                let p = malloc(size);
                assert!(!p.is_null(), "size {}", size);
                core::ptr::write_bytes(p, 0xAB, size);
                assert_eq!(*p.add(size - 1), 0xAB);
                ptrs.push((p, size));
            }
            for (p, size) in ptrs {
                assert_eq!(*p.add(size - 1), 0xAB);
                free(p);
            }
        }
    }
}

#[test]
fn calloc_is_zeroed() {
    unsafe {
        for size in [1usize, 16, 100, 4096, 20000] {
            let p = calloc(1, size);
            assert!(!p.is_null());
            for i in 0..size {
                assert_eq!(*p.add(i), 0, "offset {} size {}", i, size);
            }
            free(p);
        }
        let big = calloc(1024, 1024); // 1 MiB
        assert!(!big.is_null());
        free(big);
    }
}

#[test]
fn realloc_preserves_contents() {
    unsafe {
        let mut cap = 16usize;
        let mut p = malloc(cap);
        assert!(!p.is_null());
        let mut expected: Vec<u8> = (0..cap).map(|i| (i % 251) as u8).collect();
        core::ptr::copy_nonoverlapping(expected.as_ptr(), p, cap);
        while cap < 300_000 {
            let new_cap = cap * 2 + 7;
            let np = realloc(p, new_cap);
            assert!(!np.is_null());
            assert_eq!(core::slice::from_raw_parts(np, cap), &expected[..]);
            for i in cap..new_cap {
                // fresh bytes are writable
                *np.add(i) = 1;
            }
            expected.resize(new_cap, 1);
            p = np;
            cap = new_cap;
        }
        free(p);

        // shrink path through same class must be identity-safe
        let q = malloc(32);
        let q2 = realloc(q, 24);
        assert_eq!(q, q2);
        free(q2);
    }
}

#[test]
fn over_aligned_allocations_work() {
    unsafe {
        for align in [32usize, 64, 256, 4096, 65536] {
            let p = aligned_alloc(align, 1234);
            assert!(!p.is_null());
            assert_eq!(p as usize % align, 0, "align {}", align);
            core::ptr::write_bytes(p, 0x5A, 1234);
            free(p);
        }
    }
}

#[test]
fn aligned_realloc_preserves_alignment() {
    unsafe {
        for align in [32usize, 256, 4096, 65536] {
            let p = aligned_alloc(align, 1234);
            assert!(!p.is_null(), "align {}", align);
            assert_eq!(p as usize % align, 0, "initial align {}", align);
            for i in 0..1234 {
                *p.add(i) = (i as u8).wrapping_add(align as u8);
            }
            let np = realloc(p, 8192);
            assert!(!np.is_null(), "realloc align {}", align);
            assert_eq!(np as usize % align, 0, "realloc align {}", align);
            for i in 0..1234 {
                assert_eq!(*np.add(i), (i as u8).wrapping_add(align as u8));
            }
            free(np);
        }
    }
}

#[cfg(all(any(unix, windows), feature = "std"))]
#[test]
fn forged_large_header_does_not_steal_medium_free() {
    #[repr(C, align(16))]
    struct FakeHeader {
        magic: u64,
        mapped: usize,
        base: *mut u8,
        requested: usize,
        next: *mut u8,
    }

    unsafe {
        let mut blocks = [core::ptr::null_mut(); 16];
        for p in &mut blocks {
            *p = malloc(28000);
            assert!(!p.is_null());
        }
        blocks.sort_unstable();
        let index = blocks
            .iter()
            .position(|p| {
                let address = *p as usize;
                let page = address & !65535;
                (address & 65535) >= 128 && *(page as *const u64) != 0xA110_CCA7_5EED_5A11
            })
            .expect("medium block with a user-data predecessor");
        let second = blocks[index];
        let first = blocks[index - 1];
        let header_size = core::mem::size_of::<FakeHeader>();
        assert!(second as usize - first as usize >= header_size);
        let header = (second as usize - header_size) as *mut FakeHeader;
        (*header).magic = 0x00B1_0C5A_6E0F_F1CE;
        (*header).mapped = 65536;
        (*header).base = second.sub(128);
        (*header).requested = 28000;
        (*header).next = core::ptr::null_mut();
        *((second as usize & !65535) as *mut u8).cast::<u64>() = 0xA110_CCA7_E5A1_1E5D;
        assert!(usable_size(second) >= 28000);
        for p in blocks {
            free(p);
        }
    }
}

#[test]
fn usable_size_covers_request() {
    unsafe {
        let p = malloc(100);
        assert!(usable_size(p) >= 100);
        free(p);
        let big = malloc(1 << 20);
        assert!(usable_size(big) >= 1 << 20);
        free(big);
    }
}

#[test]
fn many_small_churn() {
    unsafe {
        let mut live: Vec<(Vec<*mut u8>, usize)> = Vec::new();
        for round in 0..1000 {
            let size = (round * 37) % 4096 + 1;
            let mut batch = Vec::with_capacity(16);
            for _ in 0..16 {
                let p = malloc(size);
                assert!(!p.is_null());
                *p.add(size - 1) = 42;
                batch.push(p);
            }
            if round % 3 == 0 && !live.is_empty() {
                let (old, osz) = live.pop().unwrap();
                for &p in &old {
                    assert_eq!(*p.add(osz - 1), 42);
                    free(p);
                }
            }
            live.push((batch, size));
        }
        for (batch, osz) in live {
            for &p in &batch {
                assert_eq!(*p.add(osz - 1), 42);
                free(p);
            }
        }
    }
}

/// The small-tier `realloc` fast path resolves the size class once and serves
/// the relocation from a single thread-cache visit (one TLS read, one bin pop
/// and one bin push) instead of routing through the generic
/// allocate/copy/free pair. This pins the two properties that split makes
/// load-bearing: the contents survive every step of a doubling chain that
/// crosses classes on both sides, and the pointer really does move (so the
/// test would still notice if the identity test grew too eager).
#[test]
fn global_realloc_small_class_chain_preserves_contents() {
    unsafe {
        let a = allox::Allox;
        // 8 B is a class-0 block; doubling walks class 0 -> 1 -> 3 -> 7 -> 11,
        // i.e. every step is a genuine cross-class relocation inside the small
        // tier (16 KiB cap), which is exactly the path under test.
        let mut size = 8usize;
        let mut p = a.alloc(Layout::from_size_align(size, 16).unwrap());
        assert!(!p.is_null());
        let mut expected: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
        core::ptr::copy_nonoverlapping(expected.as_ptr(), p, size);

        let mut moved = 0usize;
        while size < 8192 {
            let new_size = size * 2;
            let np = a.realloc(p, Layout::from_size_align(size, 16).unwrap(), new_size);
            assert!(!np.is_null());
            assert_eq!(
                core::slice::from_raw_parts(np, size),
                &expected[..],
                "contents lost growing {size} -> {new_size}"
            );
            if np != p {
                moved += 1;
            }
            // The tail is ours to write; fill it so the next step's copy has
            // to move real data rather than zeros.
            core::ptr::write_bytes(np.add(size), 0x5A, new_size - size);
            expected.resize(new_size, 0x5A);
            p = np;
            size = new_size;
        }
        assert!(
            moved >= 3,
            "doubling chain should relocate repeatedly, moved {moved}"
        );
        a.dealloc(p, Layout::from_size_align(size, 16).unwrap());
    }
}

/// A small block grown past the small cap leaves the single-visit fast path
/// mid-chain and lands on the generic allocate/copy/free route; the tail must
/// still be relocated correctly, and shrinking back across the tier boundary
/// must not lose what is still live. This is the boundary case between the two
/// routes, not coverage of the fast path itself (see
/// `global_realloc_small_class_chain_preserves_contents` for that).
#[test]
fn global_realloc_small_to_medium_and_back() {
    unsafe {
        let a = allox::Allox;
        let mut size = 4096usize;
        let mut p = a.alloc(Layout::from_size_align(size, 16).unwrap());
        let mut expected: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
        core::ptr::copy_nonoverlapping(expected.as_ptr(), p, size);

        // 4 KiB -> 32 KiB: crosses the small cap, so the class changes tier.
        let np = a.realloc(p, Layout::from_size_align(size, 16).unwrap(), 32 * 1024);
        assert!(!np.is_null());
        assert_eq!(core::slice::from_raw_parts(np, size), &expected[..]);
        core::ptr::write_bytes(np.add(size), 0x33, 32 * 1024 - size);
        expected.resize(32 * 1024, 0x33);
        p = np;
        size = 32 * 1024;

        // Back down into the small tier, keeping the first 8 KiB live.
        let np = a.realloc(p, Layout::from_size_align(size, 16).unwrap(), 8 * 1024);
        assert!(!np.is_null());
        assert_eq!(core::slice::from_raw_parts(np, 8 * 1024), &expected[..8192]);
        a.dealloc(np, Layout::from_size_align(8 * 1024, 16).unwrap());
    }
}

/// A cross-class `realloc` **must relocate**, even when it is a shrink that
/// wastes less than half the block.
///
/// mimalloc returns the same pointer in that case (`newsize <= size &&
/// newsize >= size/2`). allox deliberately cannot, and this test is the pin
/// that keeps it from "fixing" that gap later: allox's free path is
/// *layout-routed* (the class comes from the caller's size, never from a
/// header load -- that was ~48% of free cycles on `mixed-all`, DESIGN 6), so
/// after a `realloc` returns `p` the caller frees with a layout sized to
/// `new_size`, and the free must still route to the block's own class.
///
/// Returning `p` for a 33248-byte class-5 medium block shrunk to 24576
/// (class 3) would make the caller's `dealloc` route to `mbins[3]`; the
/// `debug_assertions` validator catches that immediately as a corrupt
/// pointer, and in release it would corrupt `bin.virgin` accounting and can
/// hand OS-dirty memory to a later `alloc_zeroed`. The small tier has the
/// same hazard through `bins[]` and `SmallBin::virgin`.
///
/// So: same class is identity, everything else copies. mimalloc is immune
/// because it resolves the owning page from the pointer itself rather than
/// trusting a caller-supplied size. See REMAINING_PLAN 4d.
#[test]
fn realloc_cross_class_shrink_relocates_so_the_free_still_routes() {
    unsafe {
        let a = allox::Allox;

        // Small tier: 64 B is class 3, 48 B is class 2. Must move, and the
        // post-realloc free below must not trip the layout/class validator.
        let l64 = Layout::from_size_align(64, 16).unwrap();
        let p = a.alloc(l64);
        core::ptr::write_bytes(p, 0x33, 64);
        let q = a.realloc(p, l64, 48);
        assert_ne!(q, p, "64 -> 48 crosses a class and must relocate");
        assert_eq!(
            core::slice::from_raw_parts(q, 48),
            &vec![0x33u8; 48][..],
            "relocating shrink must preserve the live prefix"
        );
        a.dealloc(q, Layout::from_size_align(48, 16).unwrap());

        // Medium tier: 32768 B is class 5 (33248), 24576 B is class 3 (26256).
        let big = Layout::from_size_align(32 * 1024, 16).unwrap();
        let p = a.alloc(big);
        core::ptr::write_bytes(p, 0x11, 32 * 1024);
        let q = a.realloc(p, big, 24 * 1024);
        assert_ne!(q, p, "medium cross-class shrink must relocate");
        assert_eq!(
            core::slice::from_raw_parts(q, 24 * 1024),
            &vec![0x11u8; 24 * 1024][..]
        );
        a.dealloc(q, Layout::from_size_align(24 * 1024, 16).unwrap());

        // Free-function realloc: same rule, class from the block header.
        let p = malloc(64);
        let q = realloc(p, 48);
        assert_ne!(q, p, "free-fn 64 -> 48 must relocate");
        free(q);

        // Sanity: a *same-class* resize is still identity, which is the whole
        // reason growth within a class is free today.
        let l48 = Layout::from_size_align(48, 16).unwrap();
        let p = a.alloc(l48);
        let q = a.realloc(p, l48, 48);
        assert_eq!(q, p, "same-class resize must be identity");
        a.dealloc(q, l48);
    }
}
