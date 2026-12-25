//! alm native runtime — the Rust twin of the JS backend's `runtime.js`.
//!
//! This is a standalone file compiled by `build.rs` into a static library
//! (`libalm_runtime.a`) and linked into every native binary the compiler
//! produces. It is NOT a module of the compiler crate.
//!
//! Every Elm value is a boxed [`Value`] behind a raw pointer, matching the
//! uniform representation the LLVM codegen assumes. Values are immutable
//! with ONE exception: `sbytes` flattens a `StrCat` rope node into a plain
//! `Str` in place, exactly once — the write-once discipline its borrow
//! soundness depends on. All the entry points the generated code calls are
//! `extern "C"` with the exact signatures declared in `generate::native`.
//! Memory is managed by the Boehm conservative GC (see below).
//!
//! Compiled with `panic = abort`, so a Rust panic never unwinds across the
//! C ABI boundary into generated code.

#![allow(non_upper_case_globals, non_snake_case, static_mut_refs)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::UnsafeCell;
use std::ffi::CStr;
use std::io::Write as _;
use std::time::{SystemTime, UNIX_EPOCH};

// ALLOCATOR
//
// Native: the custom Immix-lite garbage collector (see below). The runtime
// holds Elm values as raw `u64` pointers with no ownership tracking and reads
// them through fabricated lifetimes, so a precise collector would need
// codegen-registered roots. A *conservative* collector needs none of that: it
// scans the stack, registers, and statics treating any word that looks like a
// heap pointer as a root. Elm ints are tagged (`w & 1`, i.e. odd), so they are
// never mistaken for pointers. Everything — Elm objects and the runtime's own
// Rust `Vec`/`Box` (via the global allocator) — lives in this one heap, so it is
// fully self-referentially scannable. `dealloc` is a no-op; the collector
// reclaims. Wasm: no collector, a leak-only bump allocator.

struct Bump;

// --- Custom Immix-lite GC ---
//
// A contiguous, lazily-paged mmap'd heap with an inlined bump allocator (no
// C-ABI call, no framework overhead — reaches the raw-bump ceiling MMTk
// couldn't) plus a conservative, non-moving, block-reclaiming mark-sweep
// collector. Layout: BLOCK-sized (32 KiB) bump regions; each object is preceded
// by an 8-byte size header (so marking knows its exact extent) and its start
// granule is flagged in the object-start bitmap. Collection: spill registers
// (setjmp), conservatively scan the stack `[sp, stack_base)` and the `__DATA`
// segment (memoized-constant globals live there), mark reachable objects, and
// free blocks with no survivors (recycled for bump). Non-moving (conservative:
// can't relocate). Collects only past a heap threshold, so churn workloads
// (tiny live set) rarely trigger it and stay near the bump ceiling.
extern "C" {
    fn mmap(addr: *mut u8, len: usize, prot: i32, flags: i32, fd: i32, offset: i64) -> *mut u8;
    fn pthread_self() -> *mut u8;
    fn pthread_get_stackaddr_np(t: *mut u8) -> *mut u8;
    fn getsegbyname(name: *const i8) -> *const ImmixSegCmd64;
    fn _dyld_get_image_vmaddr_slide(idx: u32) -> isize;
    fn getenv(name: *const i8) -> *const i8;
    // Spills callee-saved registers (setjmp) then calls immix_mark_and_sweep
    // with the current stack pointer. Defined in immix_gc.c.
    fn immix_collect_roots();
}
static mut IMMIX_INITED: bool = false;

// The prefix of macOS `struct segment_command_64` we need (vmaddr/vmsize).
#[repr(C)]
struct ImmixSegCmd64 {
    cmd: u32,
    cmdsize: u32,
    segname: [u8; 16],
    vmaddr: u64,
    vmsize: u64,
    // (fileoff, filesize, maxprot, initprot, nsects, flags follow — unused)
}

const IMMIX_HEAP_MAX: usize = 4 << 30;
const IMMIX_BLOCK: usize = 32 << 10; // 32 KiB
const IMMIX_N_BLOCKS: usize = IMMIX_HEAP_MAX / IMMIX_BLOCK;
/// The most objects the heap can hold: the smallest is a size word and a word.
const IMMIX_WL_ENTRIES: usize = IMMIX_HEAP_MAX / 16;

/// What an allocation reads and writes when there is room in the current
/// block, which is nearly every time. Generated code allocates there itself
/// (`alm.alloc` in the code generator, which is `immix_alloc_as` again and
/// knows this layout), so these are together, in this order, under a name it
/// can link to.
#[repr(C)]
pub struct AlmHeap {
    /// The bump cursor in the current block.
    cur: usize,
    /// The end of the current block.
    cur_end: usize,
    /// Bytes allocated since the last collection, counted where a block is
    /// taken (`immix_alloc_slow`).
    since_gc: usize,
    /// The object-start bits.
    obj_bm: *mut u8,
    base: usize,
}
#[no_mangle]
pub static mut ALM_HEAP: AlmHeap =
    AlmHeap { cur: 0, cur_end: 0, since_gc: 0, obj_bm: std::ptr::null_mut(), base: 0 };
static mut IMMIX_NEXT_FRESH: usize = 0; // next never-used block index
static mut IMMIX_MARK_BM: *mut u8 = std::ptr::null_mut(); // mark bits
static mut IMMIX_BSTATE: *mut u8 = std::ptr::null_mut(); // 0 free,1 small,2 large-cont,3 large-head
static mut IMMIX_FREE: *mut u32 = std::ptr::null_mut(); // reclaimed free-block stack
static mut IMMIX_FREE_TOP: usize = 0;
static mut IMMIX_WL: *mut usize = std::ptr::null_mut(); // mark worklist (object addrs)
static mut IMMIX_WL_TOP: usize = 0;
static mut IMMIX_STACK_BASE: usize = 0;
static mut IMMIX_DATA_LO: usize = 0;
static mut IMMIX_DATA_HI: usize = 0;
/// How much is allocated between collections. A collection sets it, from
/// what it found alive (`immix_pace`), unless `ALM_IMMIX_GC_MB` fixed it.
static mut IMMIX_THRESHOLD: usize = IMMIX_PACE_MIN;
static mut IMMIX_THRESHOLD_FIXED: bool = false;
/// The least and the most allocated between collections, and how many times
/// what is alive it is in between. Memory a collection has just freed is
/// memory the processor still has close by: a program whose data is short
/// lived runs in a few megabytes of it over and over, where at a fixed 256 MB
/// every allocation was of memory not touched for a long time (a loop
/// updating a record took a third longer). That only works while those few
/// megabytes fit in the processor's cache, and a collection costs what is
/// alive: so the pace goes up steeply with what is alive, and a program with
/// more than a few megabytes of it collects as rarely as it always did. The
/// first collection comes at the least of them, when nothing is known yet
/// about how much is alive: it is the one that finds out, and costs a
/// program that builds a few megabytes and keeps them about a millisecond.
/// (Any later and a program allocating less than that in all, which most
/// short ones do, never gets a pace of its own.)
const IMMIX_PACE_MIN: usize = 16 << 20;
const IMMIX_PACE_MAX: usize = 256 << 20;
const IMMIX_PACE_TIMES: usize = 64;

/// Sets how much is allocated before the next collection, after one that
/// left `alive` bytes: the blocks still in use, and the stack it read (deep
/// recursion is a cost of each collection like live data is).
unsafe fn immix_pace(alive: usize) {
    if !IMMIX_THRESHOLD_FIXED {
        IMMIX_THRESHOLD =
            alive.saturating_mul(IMMIX_PACE_TIMES).clamp(IMMIX_PACE_MIN, IMMIX_PACE_MAX);
    }
}
/// The heap is at most this many blocks: all of them, or `ALM_IMMIX_HEAP_MB`.
static mut IMMIX_LIMIT: usize = IMMIX_N_BLOCKS;

/// A count of megabytes in the environment, in bytes. Allocation-free:
/// `getenv`, not `std::env::var` (see `immix_ensure_init`).
unsafe fn immix_env_mb(name: &[u8]) -> Option<usize> {
    let mut p = getenv(name.as_ptr() as *const i8);
    if p.is_null() || *p == 0 {
        return None;
    }
    let mut n: usize = 0;
    while *p != 0 {
        let c = *p as u8;
        if !c.is_ascii_digit() {
            return None;
        }
        n = n.saturating_mul(10).saturating_add((c - b'0') as usize);
        p = p.add(1);
    }
    Some(n.saturating_mul(1 << 20))
}

unsafe fn immix_mmap(len: usize) -> *mut u8 {
    const PROT_RW: i32 = 0x1 | 0x2;
    const MAP_PA: i32 = 0x1000 | 0x0002; // MAP_ANON | MAP_PRIVATE (macOS)
    let p = mmap(std::ptr::null_mut(), len, PROT_RW, MAP_PA, -1, 0);
    assert!(p as isize != -1, "immix: mmap failed");
    p
}

/// Initialize the immix heap on first use. MUST be allocation-free: it backs
/// the global allocator, so any Rust allocation here (e.g. `std::env::var`,
/// `String`) would re-enter this and recurse. Everything below is a raw libc/
/// dyld call (`getenv`, `mmap`, `pthread`, `getsegbyname`) — no Rust heap.
#[inline]
unsafe fn immix_ensure_init() {
    if IMMIX_INITED {
        return;
    }
    IMMIX_INITED = true;
    ALM_HEAP.base = immix_mmap(IMMIX_HEAP_MAX) as usize;
    // 1 bit per 8-byte granule.
    ALM_HEAP.obj_bm = immix_mmap(IMMIX_HEAP_MAX / 8 / 8);
    IMMIX_MARK_BM = immix_mmap(IMMIX_HEAP_MAX / 8 / 8);
    IMMIX_BSTATE = immix_mmap(IMMIX_N_BLOCKS);
    IMMIX_FREE = immix_mmap(IMMIX_N_BLOCKS * 4) as *mut u32;
    // The mark stack: an object goes on it once in a collection, when it is
    // marked, so room for as many objects as the heap can hold is room
    // enough. That much address space, of which only what a collection uses
    // is ever touched. (It held 8M, and the backing of a list of more
    // elements than that, each an object, was more than it held.)
    IMMIX_WL = immix_mmap(IMMIX_WL_ENTRIES * 8) as *mut usize;
    IMMIX_NEXT_FRESH = 0;
    ALM_HEAP.cur = 0;
    ALM_HEAP.cur_end = 0;
    // How much is allocated between collections, and how large the heap may
    // get: a collection is tried before it is given up on.
    if let Some(bytes) = immix_env_mb(b"ALM_IMMIX_GC_MB\0") {
        IMMIX_THRESHOLD = bytes;
        IMMIX_THRESHOLD_FIXED = true;
    }
    if let Some(bytes) = immix_env_mb(b"ALM_IMMIX_HEAP_MB\0") {
        IMMIX_LIMIT = (bytes / IMMIX_BLOCK).clamp(1, IMMIX_N_BLOCKS);
    }
    FLAG_ARG_CHECK = !getenv(b"ALM_ARG_CHECK\0".as_ptr() as *const i8).is_null();
    // __DATA segment (memoized-constant globals holding heap pointers). The
    // stack base is captured per-collection on the collecting thread.
    let seg = getsegbyname(b"__DATA\0".as_ptr() as *const i8);
    if !seg.is_null() {
        let slide = _dyld_get_image_vmaddr_slide(0) as usize;
        IMMIX_DATA_LO = (*seg).vmaddr as usize + slide;
        IMMIX_DATA_HI = IMMIX_DATA_LO + (*seg).vmsize as usize;
    }
}

/// Grab a fresh/recycled block and point the bump cursor at it.
#[inline(never)]
unsafe fn immix_new_block() {
    if ALM_HEAP.since_gc >= IMMIX_THRESHOLD {
        immix_collect_roots();
        ALM_HEAP.since_gc = 0;
    }
    let idx = loop {
        if IMMIX_FREE_TOP == 0 {
            let i = IMMIX_NEXT_FRESH;
            if i >= IMMIX_LIMIT && ALM_HEAP.since_gc > 0 {
                // No room: collect, whatever has been allocated since the
                // last time, and look again.
                immix_collect_roots();
                ALM_HEAP.since_gc = 0;
                continue;
            }
            assert!(i < IMMIX_LIMIT, "immix: heap exhausted");
            IMMIX_NEXT_FRESH += 1;
            break i as u32;
        }
        IMMIX_FREE_TOP -= 1;
        let i = *IMMIX_FREE.add(IMMIX_FREE_TOP);
        // The list is what was free at the last sweep. A large object may
        // have taken the block since.
        if *IMMIX_BSTATE.add(i as usize) == 0 {
            break i;
        }
    };
    *IMMIX_BSTATE.add(idx as usize) = 1; // small-occupied
    ALM_HEAP.cur = ALM_HEAP.base + idx as usize * IMMIX_BLOCK;
    ALM_HEAP.cur_end = ALM_HEAP.cur + IMMIX_BLOCK;
}

/// Where the search for a run of free blocks starts: after the last one found,
/// and at the bottom of the heap again after a sweep.
static mut IMMIX_LARGE_HINT: usize = 0;

/// The first of `nblocks` free blocks in a row among blocks `from..to`.
unsafe fn immix_free_run(nblocks: usize, from: usize, to: usize) -> Option<usize> {
    let mut run = 0;
    for idx in from..to {
        if *IMMIX_BSTATE.add(idx) == 0 {
            run += 1;
            if run == nblocks {
                return Some(idx + 1 - nblocks);
            }
        } else {
            run = 0;
        }
    }
    None
}

/// Objects larger than a block: a span of blocks to itself, in a row. The
/// backing of a list of a few thousand elements is one, and so is any long
/// string, so these are not rare, and a program that builds them over and
/// over needs them back: they are swept like any other object, and the span
/// comes from blocks a sweep freed when enough of those are in a row. (They
/// were never reclaimed, and always in blocks nothing had used: such a program
/// grew by every large object it had ever made, until the heap ran out.)
#[inline(never)]
unsafe fn immix_large(total: usize) -> *mut u8 {
    // An allocation is where a collection can happen, and for a program that
    // makes nothing small this is the only one.
    if ALM_HEAP.since_gc >= IMMIX_THRESHOLD {
        immix_collect_roots();
        ALM_HEAP.since_gc = 0;
    }
    let nblocks = (total + IMMIX_BLOCK - 1) / IMMIX_BLOCK;
    let head = loop {
        // The free list is at least as long as the number of free blocks.
        let reused = if IMMIX_FREE_TOP >= nblocks {
            let hint = IMMIX_LARGE_HINT.min(IMMIX_NEXT_FRESH);
            immix_free_run(nblocks, hint, IMMIX_NEXT_FRESH)
                .or_else(|| immix_free_run(nblocks, 0, (hint + nblocks).min(IMMIX_NEXT_FRESH)))
        } else {
            None
        };
        if let Some(head) = reused {
            IMMIX_LARGE_HINT = head + nblocks;
            break head;
        }
        if IMMIX_NEXT_FRESH + nblocks <= IMMIX_LIMIT {
            let head = IMMIX_NEXT_FRESH;
            IMMIX_NEXT_FRESH += nblocks;
            break head;
        }
        // No room: collect, unless that has just been done, and look again.
        assert!(ALM_HEAP.since_gc > 0, "immix: heap exhausted (large)");
        immix_collect_roots();
        ALM_HEAP.since_gc = 0;
    };
    *IMMIX_BSTATE.add(head) = 3; // large-head
    for k in 1..nblocks {
        *IMMIX_BSTATE.add(head + k) = 2; // large-cont
    }
    (ALM_HEAP.base + head * IMMIX_BLOCK) as *mut u8
}

#[inline]
unsafe fn immix_set_obj_bit(obj: usize) {
    let g = (obj - ALM_HEAP.base) >> 3;
    *ALM_HEAP.obj_bm.add(g >> 3) |= 1 << (g & 7);
}

/// Allocate `size` bytes preceded by an 8-byte size header, with the object
/// aligned to `align` (>= 8); returns the object pointer (after the header).
/// Bump within the current block; fall to a slow path at block boundaries and
/// for large objects. This is the whole runtime's allocator — Elm objects and
/// the Rust global allocator both route here.
#[inline]
unsafe fn immix_alloc(size: usize, align: usize) -> *mut u8 {
    immix_alloc_as(size, align, 0)
}

/// Set in an object's size word: nothing in it points anywhere, so a
/// collection has no reason to read it. The text of a string is such an
/// object, and a long one was read a word at a time, each word looked up as
/// though it were an address, at every collection it lived through.
const IMMIX_NO_POINTERS: usize = 1 << 63;

/// The size an object's header says it has.
#[inline]
unsafe fn immix_size(obj: usize) -> usize {
    *((obj - 8) as *const usize) & !IMMIX_NO_POINTERS
}

/// `immix_alloc`, with `flag` either 0 or `IMMIX_NO_POINTERS`.
#[inline]
unsafe fn immix_alloc_as(size: usize, align: usize, flag: usize) -> *mut u8 {
    // Nothing here asks whether the heap is set up: until it is, the current
    // block is empty (both ends 0), nothing fits, and the slow path sets it
    // up. Asking was a call, at every allocation.
    let align = if align < 8 { 8 } else { align };
    let cur = *std::ptr::addr_of!(ALM_HEAP.cur);
    let obj = (cur + 8 + align - 1) & !(align - 1); // 8-byte header, then aligned
    let new = (obj + size + 7) & !7;
    if new <= *std::ptr::addr_of!(ALM_HEAP.cur_end) {
        *((obj - 8) as *mut usize) = size | flag;
        immix_set_obj_bit(obj);
        *std::ptr::addr_of_mut!(ALM_HEAP.cur) = new;
        return obj as *mut u8;
    }
    immix_alloc_slow(size, align, flag)
}

/// What generated code calls when its own allocation finds no room.
#[no_mangle]
pub unsafe extern "C" fn rt_alloc_slow(size: u64) -> u64 {
    immix_alloc_slow(size as usize, 8, 0) as u64
}

#[inline(never)]
unsafe fn immix_alloc_slow(size: usize, align: usize, flag: usize) -> *mut u8 {
    immix_ensure_init();
    // What has been allocated since the last collection is counted here, a
    // block at a time for small objects, and not at each of them: the count
    // is only read where a block is taken, and adding to it was a load, an
    // add and a store in every allocation there is.
    if size + 8 + align >= IMMIX_BLOCK {
        ALM_HEAP.since_gc += size + 8;
        let base = immix_large(size + 8 + align) as usize;
        let obj = (base + 8 + align - 1) & !(align - 1);
        *((obj - 8) as *mut usize) = size | flag;
        immix_set_obj_bit(obj);
        return obj as *mut u8;
    }
    ALM_HEAP.since_gc += IMMIX_BLOCK;
    immix_new_block();
    let obj = (ALM_HEAP.cur + 8 + align - 1) & !(align - 1);
    *((obj - 8) as *mut usize) = size | flag;
    immix_set_obj_bit(obj);
    ALM_HEAP.cur = (obj + size + 7) & !7;
    obj as *mut u8
}

#[inline]
unsafe fn immix_test_obj_bit(g: usize) -> bool {
    *ALM_HEAP.obj_bm.add(g >> 3) & (1 << (g & 7)) != 0
}
#[inline]
unsafe fn immix_test_mark(g: usize) -> bool {
    *IMMIX_MARK_BM.add(g >> 3) & (1 << (g & 7)) != 0
}
#[inline]
unsafe fn immix_set_mark(g: usize) {
    *IMMIX_MARK_BM.add(g >> 3) |= 1 << (g & 7);
}

/// Conservatively consider a word: if it points at or into an object in the
/// heap that is not yet marked, mark the object and push it for scanning.
///
/// A pointer INTO an object keeps it alive, not only a pointer to its start.
/// A `HashMap` refers to its table by a pointer to the middle of it, a `&str`
/// or an iterator by one into a buffer, and compiled code may keep only the
/// address of a field it is about to read: with any of those as the last
/// reference, the object was left unmarked, and its block went back on the
/// free list while still in use.
///
/// Ints and floats held in a value word are not 8-aligned, and neither is a
/// pointer into a byte buffer, so alignment no longer says "not a pointer".
/// A number that happens to lie in the heap's address range retains whatever
/// it points into; that is a few objects kept too long, never one lost.
#[inline]
unsafe fn immix_try_mark(word: usize) {
    if word < ALM_HEAP.base {
        return;
    }
    let top = ALM_HEAP.base + IMMIX_NEXT_FRESH * IMMIX_BLOCK;
    if word >= top {
        // Just past the end of the heap is just past the end of its last
        // object, if that ends there.
        if word < top + 8 && IMMIX_NEXT_FRESH > 0 {
            immix_mark_ending_at(IMMIX_NEXT_FRESH);
        }
        return;
    }
    let g = (word - ALM_HEAP.base) >> 3;
    if word & 7 == 0 && immix_test_obj_bit(g) {
        immix_mark_object(word, g);
        return;
    }
    immix_mark_interior(word, g);
}

#[inline]
unsafe fn immix_mark_object(obj: usize, g: usize) {
    if immix_test_mark(g) {
        return;
    }
    immix_set_mark(g);
    *IMMIX_WL.add(IMMIX_WL_TOP) = obj;
    IMMIX_WL_TOP += 1;
    debug_assert!(IMMIX_WL_TOP <= IMMIX_WL_ENTRIES, "immix: mark stack overflow");
}

/// The granule a large object starts at, given a block of its span: the one
/// start in the first block of the span.
unsafe fn immix_large_start(block: usize) -> Option<usize> {
    const PER_BLOCK: usize = IMMIX_BLOCK >> 3;
    let mut head = block;
    while *IMMIX_BSTATE.add(head) == 2 {
        if head == 0 {
            return None;
        }
        head -= 1;
    }
    if *IMMIX_BSTATE.add(head) != 3 {
        return None;
    }
    let first = head * PER_BLOCK;
    (first..first + PER_BLOCK).find(|&at| immix_test_obj_bit(at))
}

/// Where an object's allocation ends: the first address that is not its.
#[inline]
unsafe fn immix_end(obj: usize) -> usize {
    (obj + immix_size(obj).max(1) + 7) & !7
}

/// Mark the object that ends exactly where `block` starts, if one does: a
/// pointer to the start of a block is a pointer just past the end of it.
#[inline(never)]
unsafe fn immix_mark_ending_at(block: usize) {
    const PER_BLOCK: usize = IMMIX_BLOCK >> 3;
    let before = block - 1;
    let start = match *IMMIX_BSTATE.add(before) {
        // The last object of a block of small ones.
        1 => {
            let first_byte = (before * PER_BLOCK) >> 3;
            let mut byte = ((block * PER_BLOCK) >> 3) - 1;
            loop {
                let bits = *ALM_HEAP.obj_bm.add(byte);
                if bits != 0 {
                    break (byte << 3) + 7 - bits.leading_zeros() as usize;
                }
                if byte == first_byte {
                    return;
                }
                byte -= 1;
            }
        }
        2 | 3 => match immix_large_start(before) {
            Some(start) => start,
            None => return,
        },
        _ => return,
    };
    let obj = ALM_HEAP.base + (start << 3);
    if immix_end(obj) == ALM_HEAP.base + block * IMMIX_BLOCK {
        immix_mark_object(obj, start);
    }
}

/// `word` is in the heap but is not the start of an object: mark the object
/// it points into, if it points into one. `g` is its granule.
///
/// "Into" reaches one word either way: the word before the object, where its
/// size is kept, and the word after its last. A loop over a buffer whose start
/// nothing needs any longer is compiled to keep only what it steps with, and
/// that is as often a pointer one element before the start (a loop that goes
/// backwards, counting from one) or the pointer to the end (a loop that goes
/// forwards and has just read the last element) as a pointer into the buffer.
/// Either was the only reference left to a buffer still being read, and it
/// was collected: `List.foldr` over a list of several chunks, with a function
/// that allocates. A word between two objects is taken for both.
#[inline(never)]
unsafe fn immix_mark_interior(word: usize, g: usize) {
    const PER_BLOCK: usize = IMMIX_BLOCK >> 3;
    let block = g / PER_BLOCK;
    if g % PER_BLOCK == 0 && block > 0 {
        immix_mark_ending_at(block);
    }
    let start = match *IMMIX_BSTATE.add(block) {
        // A block of small objects.
        1 => {
            // The word before the object that starts at the next granule.
            if (g + 1) % PER_BLOCK != 0 && immix_test_obj_bit(g + 1) {
                immix_mark_object(ALM_HEAP.base + ((g + 1) << 3), g + 1);
            }
            // The nearest start at or before `word`. Objects do not cross
            // blocks, so the search ends at this one's first granule, a byte
            // of the bitmap at a time.
            let first_byte = (block * PER_BLOCK) >> 3;
            let mut byte = g >> 3;
            let mut bits = *ALM_HEAP.obj_bm.add(byte) & (0xFFu8 >> (7 - (g & 7)));
            loop {
                if bits != 0 {
                    break (byte << 3) + 7 - bits.leading_zeros() as usize;
                }
                if byte == first_byte {
                    return;
                }
                byte -= 1;
                bits = *ALM_HEAP.obj_bm.add(byte);
            }
        }
        // A span of blocks holding one large object.
        2 | 3 => match immix_large_start(block) {
            Some(start) => start,
            None => return,
        },
        _ => return,
    };
    let obj = ALM_HEAP.base + (start << 3);
    if word + 8 >= obj && word < immix_end(obj) + 8 {
        immix_mark_object(obj, start);
    }
}

/// Conservatively scan a word range for heap pointers.
unsafe fn immix_scan_range(lo: usize, hi: usize) {
    let mut a = (lo + 7) & !7;
    while a + 8 <= hi {
        immix_try_mark(*(a as *const usize));
        a += 8;
    }
}

/// Entry from the C register-spill trampoline: `sp` is the lowest live stack
/// address. Marks from roots (stack + __DATA), drains the worklist scanning each
/// live object's fields (extent from its size header), then sweeps.
#[no_mangle]
pub unsafe extern "C" fn immix_mark_and_sweep(sp: *mut u8) {
    // Clear mark bits over the used range.
    let used_bytes = (IMMIX_NEXT_FRESH * IMMIX_BLOCK) / 8 / 8 + 1;
    std::ptr::write_bytes(IMMIX_MARK_BM, 0, used_bytes);
    IMMIX_WL_TOP = 0;

    // Roots: the live stack, then the main image's __DATA (memoized globals).
    // Capture the stack base of THIS (the collecting) thread — the Elm
    // computation runs on a big-stack worker thread, so an init-time base from
    // another thread would scan the wrong range and miss roots.
    let base = pthread_get_stackaddr_np(pthread_self()) as usize;
    immix_scan_range(sp as usize, base);
    if IMMIX_DATA_LO != 0 {
        immix_scan_range(IMMIX_DATA_LO, IMMIX_DATA_HI);
    }

    // Transitive mark: scan each live object's fields (exact extent via header).
    while IMMIX_WL_TOP > 0 {
        IMMIX_WL_TOP -= 1;
        let obj = *IMMIX_WL.add(IMMIX_WL_TOP);
        let header = *((obj - 8) as *const usize);
        if header & IMMIX_NO_POINTERS != 0 {
            continue;
        }
        // A word that points into the object it is in says nothing new: a
        // value kept with its items in one allocation (`alloc_behind`) has
        // one, to where the items are.
        let size = header;
        let mut at = obj;
        while at + 8 <= obj + size {
            let word = *(at as *const usize);
            if word.wrapping_sub(obj) >= size {
                immix_try_mark(word);
            }
            at += 8;
        }
    }

    // Sweep. A block of small objects none of which is marked is free, and so
    // are the blocks of a large object that is not. A block's marks are 64
    // words of the bitmap, read as words: bit by bit, this loop was most of a
    // collection when little was alive.
    const WORDS: usize = (IMMIX_BLOCK >> 3) / 64;
    let marks = IMMIX_MARK_BM as *const u64;
    let mut idx = 0;
    while idx < IMMIX_NEXT_FRESH {
        let state = *IMMIX_BSTATE.add(idx);
        let bstart = ALM_HEAP.base + idx * IMMIX_BLOCK;
        // Free and continuation blocks have nothing to decide; and the block
        // being bumped into stays.
        let decide = match state {
            1 => !(ALM_HEAP.cur >= bstart && ALM_HEAP.cur < bstart + IMMIX_BLOCK),
            3 => true,
            _ => false,
        };
        if decide {
            let mut live = false;
            for w in 0..WORDS {
                if *marks.add(idx * WORDS + w) != 0 {
                    live = true;
                    break;
                }
            }
            if !live {
                // Its object starts go, and it is free. A large object has
                // its one start in its first block.
                std::ptr::write_bytes(ALM_HEAP.obj_bm.add(idx * WORDS * 8), 0, WORDS * 8);
                *IMMIX_BSTATE.add(idx) = 0;
                if state == 3 {
                    while idx + 1 < IMMIX_NEXT_FRESH && *IMMIX_BSTATE.add(idx + 1) == 2 {
                        idx += 1;
                        *IMMIX_BSTATE.add(idx) = 0;
                    }
                }
            }
        }
        idx += 1;
    }
    // Free blocks at the top of the heap are no longer part of it.
    while IMMIX_NEXT_FRESH > 0 && *IMMIX_BSTATE.add(IMMIX_NEXT_FRESH - 1) == 0 {
        IMMIX_NEXT_FRESH -= 1;
    }
    // The free list, made again from what is free now, lowest block on top:
    // it may hold blocks a large object took since the last sweep, and a
    // block must never be on it twice.
    IMMIX_FREE_TOP = 0;
    let mut idx = IMMIX_NEXT_FRESH;
    while idx > 0 {
        idx -= 1;
        if *IMMIX_BSTATE.add(idx) == 0 {
            *IMMIX_FREE.add(IMMIX_FREE_TOP) = idx as u32;
            IMMIX_FREE_TOP += 1;
        }
    }
    IMMIX_LARGE_HINT = 0;
    let in_use = (IMMIX_NEXT_FRESH - IMMIX_FREE_TOP) * IMMIX_BLOCK;
    immix_pace(in_use + base.saturating_sub(sp as usize));
}

#[inline]
unsafe fn gc_ensure_init() {
    immix_ensure_init();
}

// Wasm-only leak-everything bump allocator.

unsafe impl GlobalAlloc for Bump {
    // Native: everything — Elm objects and the runtime's own Rust allocations —
    // goes through the immix GC heap, so it's a single conservatively-scanned
    // heap. `dealloc` is a no-op (the collector reclaims); the default
    // `realloc` (alloc + copy + dealloc) is therefore exactly right.
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // What is aligned to a byte is bytes: the text of a string, a buffer
        // of them. Nothing that holds an address is.
        let flag = if layout.align() == 1 { IMMIX_NO_POINTERS } else { 0 };
        immix_alloc_as(layout.size().max(1), layout.align(), flag)
    }

    #[cfg(target_arch = "wasm32")]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let align = layout.align().max(1);
        let size = layout.size();
        let mut p = (BUMP_CUR + align - 1) & !(align - 1);
        if p + size > BUMP_END {
            let chunk = BUMP_CHUNK.max(size + align);
            let base = System.alloc(Layout::from_size_align_unchecked(chunk, 4096));
            if base.is_null() {
                return std::ptr::null_mut();
            }
            BUMP_CUR = base as usize;
            BUMP_END = BUMP_CUR + chunk;
            p = (BUMP_CUR + align - 1) & !(align - 1);
        }
        BUMP_CUR = p + size;
        p as *mut u8
    }

    unsafe fn dealloc(&self, _ptr: *mut u8, _layout: Layout) {
        // Native: the GC reclaims. Wasm: leak. Either way, nothing to do.
    }
}

#[global_allocator]
static ALLOCATOR: Bump = Bump;

// VALUES

/// Laid out as C would lay it out (`repr(u8)`): a byte that says which, then
/// the fields in the order written. Generated code reads a constructor's
/// index and arguments where that puts them (`CTOR_*` in the code generator,
/// checked by `ctor_layout_check`), which the default layout, the
/// compiler's to choose, could not be counted on for.
#[repr(u8)]
pub enum Value {
    Float(f64),
    Char(u32),
    Bool(bool),
    Unit,
    Str(Vec<u8>),
    /// A lazy string concatenation (rope node): `a ++ b` in O(1). `len` is
    /// the total byte length. The first read (via `sbytes`) flattens the
    /// tree into a plain `Str` IN PLACE, so repeated `acc ++ x` string
    /// building is amortized O(total) instead of O(total²) — matching V8's
    /// rope strings, which is what the JS backend leans on.
    StrCat { left: u64, right: u64, len: usize },
    /// A substring view: `off..off + len` bytes into `base` (a `Str` or a
    /// rope that flattens on first read). O(1) `String.slice`/`dropLeft`/
    /// `uncons` — matching V8's sliced strings, which is what makes
    /// char-by-char string recursion linear on the JS backend.
    StrSlice { base: u64, off: usize, len: usize },
    /// A non-empty list: an UNROLLED (chunked) list — a view `[off, off+len)`
    /// into a shared dense backing (`LBack`), plus `next` (another `List` chunk
    /// or `Nil`). No cons cells: bulk builders pack one dense chunk (iterated by
    /// the kernels below), and `cons` fills the backing's front slack in place
    /// when it owns the frontmost slot (`LBack.hd`), so a run of conses shares
    /// one backing — amortized O(1) allocation — and cons-after-tail starts a
    /// fresh chunk (no O(n) copy). Same structure as the JS/typed/wasmgc targets.
    List {
        data: u64,
        off: u32,
        len: u32,
        next: u64,
    },
    /// A list chunk's backing: `hd` is the frontmost index any list owns (the
    /// in-place-cons guard); `buf` holds the elements, a chunk's live window
    /// being `buf[off .. off+len)` head-first.
    LBack {
        hd: u32,
        buf: Vec<u64>,
    },
    /// The empty list. A single shared instance lives in `NIL`.
    Nil,
    /// Its number is the one generated code tests for: `CTOR_TAG`.
    Ctor {
        name: *const u8,
        index: u32,
        argc: u32,
        // The first argument is stored inline so 0- and 1-argument
        // constructors (Maybe/Result/most custom types) allocate once
        // rather than also heap-allocating an argument array. `rest` holds
        // arguments 1.. and stays unallocated (empty Vec) for argc <= 1.
        arg0: u64,
        rest: Vec<u64>,
    } = 10,
    Closure {
        func: *const (),
        arity: u32,
        applied: u32,
        args: Vec<u64>,
    },
    /// A record: how many fields it has and what they are called, in order
    /// of name, and behind those two words the value of each (`record_fields`).
    /// The names are one array for every record of a shape that generated
    /// code makes, so they also say which shape it is: a read of `.x` from a
    /// record whose type is known is a look at that pointer and a load.
    /// Its number is the one generated code writes: `RECORD_TAG`.
    Record {
        len: u32,
        names: *const *const u8,
    } = 12,
    Tuple(Vec<u64>),
    /// A dictionary: the root of a persistent weight-balanced tree keyed by
    /// `value_cmp` (0 = empty). Immutable; updates path-copy O(log n) nodes and
    /// share the rest, so building N entries in a loop is O(N log N), not O(N²).
    Dict(u64),
    /// A set: the root of a persistent weight-balanced tree (0 = empty); the
    /// node's value slot is unused.
    Set(u64),
    /// A persistent array, the shape Elm's own has: the elements that fill
    /// whole leaves of 32 in a 32-way tree (`tree`, 0 if there are none; its
    /// root is `shift` bits above the leaves' elements), and the rest in
    /// `tail` (0 if there are none). A read is one step for each level, and
    /// `set` and `push` copy one node of each. See `anode_new`.
    Array { len: u32, shift: u32, tree: u64, tail: u64 },
    /// A double-ended queue (robinheghan/elm-deque): elements front-to-back.
    /// The library implements a chunked finger-tree whose TYPE is non-regular
    /// (`Deque a` recurses at `Deque (Buffer a)`), which monomorphization
    /// cannot compile — so alm treats `Deque a` as this opaque sequence and
    /// maps `Deque.*` to native kernels, never compiling the library source
    /// (the same treatment as Dict/Set/Array). Holds uniform element words; the
    /// backing `Vec` is GC-allocated (global allocator is the collector), so its
    /// element pointers are scanned exactly like `Tuple(Vec<u64>)`.
    Deque(Vec<u64>),
    /// An `elm/bytes` `Bytes` value: an immutable byte buffer. Mirrors the JS
    /// runtime's `DataView`; `encode` fills one, `read_*` read from it.
    Bytes(Vec<u8>),
    /// A linear-algebra vector or matrix (elm-explorations/linear-algebra):
    /// the native twin of the JS kernel's Float64Array, len 2/3/4/16.
    Floats(Vec<f64>),
    /// A `Json.Encode.Value` / `Json.Decode.Value` — an opaque JSON tree. In
    /// the JS runtime these are raw JS values; natively they are this tree.
    Json(JsonValue),
    /// A `Json.Decode.Decoder a` — reified as data and run by `run_decoder`,
    /// avoiding a closure per combinator. Sub-decoders and functions are held
    /// as uniform value words.
    Decoder(Decoder),
    /// A compiled `Regex.Regex` — an opaque pointer into the `alm-regex` glue
    /// (`fancy-regex`). Never freed (bump-allocator model).
    Regex(*const core::ffi::c_void),
}

// Native: the elm/regex engine lives in the `alm-regex` glue, linked into each
// program. On wasm that glue is not linked, so provide aborting/empty stubs to
// keep the wasm runtime self-contained — `fromStringWith` there yields `null`,
// so regex degrades to "never compiles" (unsupported on wasm for now).
extern "C" {
    fn alm_rx_compile(pat: *const u8, plen: usize, ci: bool, ml: bool) -> *const core::ffi::c_void;
    fn alm_rx_contains(re: *const core::ffi::c_void, txt: *const u8, tlen: usize) -> i32;
    fn alm_rx_find(
        re: *const core::ffi::c_void,
        txt: *const u8,
        tlen: usize,
        limit: i64,
        out_len: *mut usize,
    ) -> *mut i64;
    fn alm_rx_split(
        re: *const core::ffi::c_void,
        txt: *const u8,
        tlen: usize,
        limit: i64,
        out_len: *mut usize,
    ) -> *mut i64;
    fn alm_rx_free(ptr: *mut i64, len: usize);
}


/// `null`, a JSON array or a JSON object. Every other JSON value is the Elm
/// value it holds, and so is every item of an array and every key and value
/// of an object: see the notes at `jkind`. Object fields keep insertion
/// order (as `JSON.stringify` does), matching the JS runtime's object-key
/// iteration.
pub enum JsonValue {
    Null,
    JArray(Vec<u64>),
    JObject(Vec<(u64, u64)>),
}

/// A reified decoder. Word fields point to other `Value::Decoder`s or to
/// uniform closures/values, interpreted by [`run_decoder`].
pub enum Decoder {
    Str,
    Int,
    Float,
    Bool,
    /// `Json.Decode.value` — yield the raw JSON unchanged.
    JsonVal,
    /// `null fallback` — succeed with `fallback` on JSON null.
    Null(u64),
    Succeed(u64),
    /// `fail message`: the message, a String.
    Fail(u64),
    /// `field name sub`. `name` is a flat String. `seen_key` and `seen_at`
    /// are the key that was the name and where it was, in the object this
    /// decoder last found its field in: see `object_find`.
    Field {
        name: u64,
        sub: u64,
        seen_key: std::cell::Cell<u64>,
        seen_at: std::cell::Cell<u32>,
    },
    Index(usize, u64),
    List(u64),
    Array(u64),
    KeyValuePairs(u64),
    Dict(u64),
    Maybe(u64),
    Nullable(u64),
    OneOf(Vec<u64>),
    OneOrMore(u64, u64),
    /// `map f d`.
    Map(u64, u64),
    /// `map2..map8 f d1 d2..` — run each decoder on the same value, then apply
    /// the curried `f` to the results in order.
    MapMany(u64, Vec<u64>),
    AndThen(u64, u64),
    /// `lazy thunk` — force `thunk ()` to a decoder, then run it.
    Lazy(u64),
}

/// Diagnostic env flag, read once at collector init.
static mut FLAG_ARG_CHECK: bool = false;

/// Allocate a `Value` on the immix heap and return it as a value word.
///
/// Inlined, so that the value is written where it will be. As a function it
/// was handed the value on the stack, written there a field at a time, and
/// copied it out sixteen bytes at a time: loads the processor cannot serve
/// from stores narrower than they are, so each waited for the stores to land.
#[inline(always)]
fn alloc(value: Value) -> u64 {
    unsafe {
        let p = immix_alloc(std::mem::size_of::<Value>(), std::mem::align_of::<Value>());
        std::ptr::write(p as *mut Value, value);
        p as u64
    }
}


/// Room for a `Value` and, behind it in the same allocation, for the `n`
/// items of the `Vec` it holds: a tuple, a closure, a record, a constructor
/// of several arguments and a string literal are each one object, where they
/// were two. The `Vec` made over those items works as any other. Nothing
/// frees here (the collector reclaims whole objects, and a pointer into one
/// keeps it), so a `Vec` that outgrows its place just moves out of it.
///
/// The caller writes the `Value` and every item before anything else can
/// allocate.
#[inline(always)]
unsafe fn alloc_behind<T>(n: usize) -> (*mut Value, *mut T) {
    const HEAD: usize = std::mem::size_of::<Value>();
    const _: () = assert!(HEAD % 8 == 0);
    let p = immix_alloc(HEAD + n * std::mem::size_of::<T>(), std::mem::align_of::<Value>());
    (p as *mut Value, p.add(HEAD) as *mut T)
}

/// Copies `n` words: a handful, nearly always. A copy of a length not known
/// until it runs compiles to a call of `memcpy`, which costs more than moving
/// three words does; the writes here are ones the compiler leaves as they are.
#[inline(always)]
unsafe fn copy_words(from: *const u64, to: *mut u64, n: usize) {
    if n > 8 {
        std::ptr::copy_nonoverlapping(from, to, n);
        return;
    }
    let mut i = 0;
    while i < n {
        to.add(i).write_volatile(*from.add(i));
        i += 1;
    }
}

/// A tuple of the given items. This is the one place a tuple is made, and
/// generated code counts on what it does: the items are behind the `Value`,
/// where a pattern reads them without asking (`Step::TupleField`).
#[inline(always)]
unsafe fn tuple_of(items: &[u64]) -> u64 {
    let n = items.len();
    let (value, behind) = alloc_behind::<u64>(n);
    copy_words(items.as_ptr(), behind, n);
    std::ptr::write(value, Value::Tuple(Vec::from_raw_parts(behind, n, n)));
    value as u64
}

/// Raw 8-byte-aligned allocation for the typed backend's unboxed heap objects
/// (tagged constructors, boxed recursive fields), never individually freed —
/// the collector reclaims.
#[no_mangle]
pub unsafe extern "C" fn alm_alloc(size: u64) -> *mut u8 {
    // Fixed-width u64 (not usize) so the ABI matches the typed backend's i64
    // declaration on every target — usize is 32-bit on wasm32, which would
    // otherwise make the linked call invalid.
    let size = (size as usize).max(1);
    {
        return immix_alloc(size, 8);
    }
    #[cfg(target_arch = "wasm32")]
    std::alloc::alloc(Layout::from_size_align(size, 8).unwrap())
}

// Typed list backing for the monomorphized backend: a header
// `[cap: i64][used: i64]` followed by `cap` unboxed elements of `esize`
// bytes each. Elements are stored REVERSED (the list head is last), so a
// list value `{backing, len}` has its head at element `len - 1`; `tail` is
// the same backing with `len - 1` (O(1)), and `cons` appends at the back
// (O(1) amortized). Appends never disturb other views' visible range, so
// sharing is sound without refcounting. (The uniform backend used the same
// scheme before it switched to cons cells; this typed variant remains.)

/// Allocate a list backing with `count` elements (cap = used = count); the
/// caller fills the data. `esize` is the element size in bytes.
#[no_mangle]
pub unsafe extern "C" fn alm_list_alloc(count: i64, esize: i64) -> *mut u8 {
    let count = count.max(0) as usize;
    let esize = esize.max(1) as usize;
    let p = alm_alloc((16 + count * esize).max(16) as u64);
    let hdr = p as *mut i64;
    *hdr = count as i64;
    *hdr.add(1) = count as i64;
    p
}

/// Prepend `elem` (esize bytes) to the list `{backing, len}`, returning the
/// backing to use (the same one grown in place, or a fresh copy). The new
/// length is always `len + 1`.
#[no_mangle]
pub unsafe extern "C" fn alm_list_cons(
    backing: *mut u8,
    len: i64,
    elem: *const u8,
    esize: i64,
) -> *mut u8 {
    let esize = esize.max(1) as usize;
    let len = len.max(0) as usize;
    if !backing.is_null() {
        let hdr = backing as *mut i64;
        let cap = *hdr as usize;
        let used = *hdr.add(1) as usize;
        if len == used && used < cap {
            let data = backing.add(16);
            std::ptr::copy_nonoverlapping(elem, data.add(used * esize), esize);
            *hdr.add(1) = (used + 1) as i64;
            return backing;
        }
    }
    // Copy path: build a fresh backing holding the caller's `len` elements plus
    // the new head. Size it by `len` (amortized doubling), NOT the source
    // backing's capacity: consing onto a short view of a large shared backing
    // (e.g. `[] = tail [x]`, whose backing has capacity from the tip list) must
    // not inherit — and repeatedly double — that unrelated capacity, which grew
    // it exponentially (1→4→8→…→2^40) until the allocation failed.
    let new_cap = ((len + 1) * 2).max(4);
    let np = alm_alloc((16 + new_cap * esize) as u64);
    let nhdr = np as *mut i64;
    *nhdr = new_cap as i64;
    *nhdr.add(1) = (len + 1) as i64;
    let ndata = np.add(16);
    if !backing.is_null() && len > 0 {
        std::ptr::copy_nonoverlapping(backing.add(16), ndata, len * esize);
    }
    std::ptr::copy_nonoverlapping(elem, ndata.add(len * esize), esize);
    np
}

// ---------------------------------------------------------------------------
// Unrolled (chunked) list spine for the typed backend. A list value is a
// header `{ i64 len, ptr backing, ptr next }`: `len` is the number of live
// elements in THIS chunk's `backing` (reversed as above — head at
// `data[len-1]`), and `next` is the following chunk (or the shared empty list,
// whose `len` is 0). This matches the JS backend's unrolled representation:
// cons prepends a fresh chunk (no cons-after-tail copy), bulk builders pack one
// dense chunk, and chunk boundaries are invisible to element order. `alm_list_*`
// above operate on a single chunk's backing; the helpers below walk the spine.

#[repr(C)]
pub struct TList {
    len: i64,
    backing: *mut u8,
    next: *mut TList,
}

/// Total logical length of a chunked list (sum of live elements per chunk).
/// O(number of chunks). The empty list has `len == 0` and terminates the walk.
#[no_mangle]
pub unsafe extern "C" fn alm_list_total_len(list: *const TList) -> i64 {
    let mut n = 0i64;
    let mut cur = list;
    while !cur.is_null() && (*cur).len != 0 {
        n += (*cur).len;
        cur = (*cur).next;
    }
    n
}

/// Return a single dense backing holding the list's live elements in the
/// reversed storage order (head at `data[total-1]`). A single-chunk list
/// returns its existing backing (zero-copy — the common case); a multi-chunk
/// list is flattened into a fresh backing. `esize` is the element size in bytes.
/// Callers pair this with `alm_list_total_len` for the element count (a
/// single-chunk tail view has `len < backing.used`, so the backing's own `used`
/// field must not be trusted).
#[no_mangle]
pub unsafe extern "C" fn alm_list_flatten(list: *const TList, esize: i64) -> *mut u8 {
    if list.is_null() || (*list).len == 0 {
        return alm_list_alloc(0, esize);
    }
    let next = (*list).next;
    if next.is_null() || (*next).len == 0 {
        return (*list).backing; // single chunk: reuse it, caller uses `len`
    }
    let esize_u = esize.max(1) as usize;
    let total = alm_list_total_len(list) as usize;
    let np = alm_list_alloc(total as i64, esize);
    let ndata = np.add(16);
    // Place the head chunk at the top so global order stays reversed
    // (head at data[total-1]); each chunk's own [0..len) segment is already
    // reversed, so a raw block copy preserves within-chunk order.
    let mut top = total;
    let mut cur = list;
    while !cur.is_null() && (*cur).len != 0 {
        let clen = (*cur).len as usize;
        let cdata = (*cur).backing.add(16);
        std::ptr::copy_nonoverlapping(cdata, ndata.add((top - clen) * esize_u), clen * esize_u);
        top -= clen;
        cur = (*cur).next;
    }
    np
}

/// Append `elem` to the tip of a chunk's `backing` in place, iff this list owns
/// the tip (`len == used`), there is spare capacity, and the chunk is still
/// under the `kcap` element limit. Returns the backing on success, or null to
/// tell the caller to start a fresh chunk instead (cons-after-tail, a full
/// chunk, or a chunk that has reached `kcap`). Never copies — the fresh-chunk
/// path is what bounds cons to O(1).
#[no_mangle]
pub unsafe extern "C" fn alm_list_cons_inplace(
    backing: *mut u8,
    len: i64,
    elem: *const u8,
    esize: i64,
    kcap: i64,
) -> *mut u8 {
    if backing.is_null() {
        return std::ptr::null_mut();
    }
    let esize = esize.max(1) as usize;
    let len = len.max(0) as usize;
    let hdr = backing as *mut i64;
    let cap = *hdr as usize;
    let used = *hdr.add(1) as usize;
    let kcap = kcap.max(1) as usize;
    if len == used && used < cap && used < kcap {
        let data = backing.add(16);
        std::ptr::copy_nonoverlapping(elem, data.add(used * esize), esize);
        *hdr.add(1) = (used + 1) as i64;
        return backing;
    }
    std::ptr::null_mut()
}

/// Allocate a fresh chunk backing with capacity `cap` and one live element
/// (`used = 1`); the caller stores the new head at `data[0]`. Sizing the cap
/// above 1 lets a run of conses fill the chunk in place (amortized O(1)) rather
/// than allocating a chunk per element.
#[no_mangle]
pub unsafe extern "C" fn alm_list_chunk_backing(cap: i64, esize: i64) -> *mut u8 {
    let cap = cap.max(1) as usize;
    let esize = esize.max(1) as usize;
    let p = alm_alloc((16 + cap * esize) as u64);
    let hdr = p as *mut i64;
    *hdr = cap as i64;
    *hdr.add(1) = 1;
    p
}

/// Prepend `elem` to `tail`, returning the new list header. Extends the head
/// chunk's tip in place when this list owns it (O(1)); otherwise starts a fresh
/// chunk whose `next` is the whole `tail` (also O(1) — no cons-after-tail copy).
/// A fresh chunk's backing is sized geometrically (up to `kcap`) so a run of
/// conses packs densely. `esize` is the element size in bytes.
#[no_mangle]
pub unsafe extern "C" fn alm_list_cons_chunked(
    tail: *mut TList,
    elem: *const u8,
    esize: i64,
    kcap: i64,
) -> *mut TList {
    let esize_u = esize.max(1) as usize;
    // In-place tip extension when we own the head chunk's tip.
    if !tail.is_null() && (*tail).len != 0 {
        let grown = alm_list_cons_inplace((*tail).backing, (*tail).len, elem, esize, kcap);
        if !grown.is_null() {
            let nh = alm_alloc(std::mem::size_of::<TList>() as u64) as *mut TList;
            (*nh).len = (*tail).len + 1;
            (*nh).backing = grown;
            (*nh).next = (*tail).next;
            return nh;
        }
    }
    // Fresh chunk holding just `elem`, linked in front of the whole tail.
    let tlen = if tail.is_null() { 0 } else { (*tail).len };
    let mut cap = (2 * tlen).max(4);
    let kcap = kcap.max(1);
    if cap > kcap {
        cap = kcap;
    }
    let nb = alm_list_chunk_backing(cap, esize);
    std::ptr::copy_nonoverlapping(elem, nb.add(16), esize_u);
    let nh = alm_alloc(std::mem::size_of::<TList>() as u64) as *mut TList;
    (*nh).len = 1;
    (*nh).backing = nb;
    (*nh).next = tail;
    nh
}

/// Unbox a uniform int/float value word into a raw machine value — the
/// typed backend's boundary conversion when a uniform runtime kernel
/// returns a value it wants unboxed. The inverses of `rt_int`/`rt_float`.
#[no_mangle]
pub unsafe extern "C" fn rt_unint(w: u64) -> i64 {
    int_val(w)
}

/// Unbox a uniform Char value word to its raw codepoint.
#[no_mangle]
pub unsafe extern "C" fn rt_unchr(w: u64) -> i32 {
    match deref(w) {
        Value::Char(c) => *c as i32,
        _ => 0,
    }
}

/// The constructor index (tag) of a uniform Ctor value.
#[no_mangle]
pub unsafe extern "C" fn rt_ctor_tag(w: u64) -> i32 {
    match deref(w) {
        Value::Ctor { index, .. } => *index as i32,
        _ => 0,
    }
}

#[no_mangle]
pub unsafe extern "C" fn rt_unfloat(w: u64) -> f64 {
    // A polymorphic number literal in a float position can be boxed as an
    // immediate `Int` (its `number` type defaulted to Int) yet consumed as a
    // `Float` — e.g. `(x, y, 0)` typed `(Float, Float, Float)` at the use site.
    // Coerce it (elm treats all numbers as f64) rather than dereferencing the
    // tagged immediate as a pointer, which segfaults.
    if is_int(w) {
        return int_val(w) as f64;
    }
    if is_fimm(w) {
        return fimm_val(w);
    }
    match deref(w) {
        Value::Float(f) => *f,
        _ => 0.0,
    }
}

/// View a pointer value word as a `&Value`. Only valid for non-integer
/// words (`is_int` false); the cast truncates to the target pointer width.
#[inline]
unsafe fn deref<'a>(w: u64) -> &'a Value {
    if w & 7 != 0 {
        return deref_fimm(w);
    }
    &*(w as *mut Value)
}

// FLOATS IN THE VALUE WORD
//
// A Float was always an allocation: every `+` on two of them called the
// allocator, and a loop of float arithmetic spent nearly all its time there.
// Now almost every Float is the value word itself, as an Int is.
//
// The top twelve bits of a double are its sign and exponent. Add a constant
// to those (mod 4096) and the three leading bits say which eighth of that
// range the number is in; rotate them to the bottom of the word and they are
// a tag. A pointer's tag is 000 and an Int's has the low bit set, which
// leaves 010, 100 and 110, and the constant is chosen so that those are:
//
//   110  positive, 2^-256 <= x < 2^256
//   010  negative, the same magnitudes
//   100  +0.0 and positive numbers below 2^-768 (and negative ones of 2^768
//        and up, with -inf)
//
// Every other double (-0.0, +inf, NaN, magnitudes around 1e-100 or 1e100)
// is a `Value::Float` on the heap as before, so a Float has two forms and
// everything that reads one goes through `is_fimm`. Nothing is lost: the
// rotation keeps all 64 bits.
//
// The collector skips these words as it skips Ints: neither is 8-aligned.
const FIMM_SHIFT: u64 = 2305 << 52;

/// Is `w` a Float held in the word itself?
#[inline]
fn is_fimm(w: u64) -> bool {
    w & 1 == 0 && w & 6 != 0
}
#[inline]
fn fimm_val(w: u64) -> f64 {
    f64::from_bits(w.rotate_right(3).wrapping_sub(FIMM_SHIFT))
}
/// The value word of `f`: the float itself where its form allows.
#[inline]
fn mk_float(f: f64) -> u64 {
    let w = f.to_bits().wrapping_add(FIMM_SHIFT).rotate_left(3);
    if is_fimm(w) {
        w
    } else {
        alloc(Value::Float(f))
    }
}

/// `deref` of a Float that is its own word: a `Value::Float` to read it
/// from, so that code matching on `deref(w)` needs no case of its own for
/// it. The reference is to one of a ring of slots and is good until that many
/// more such floats have been looked at this way — far more than any match
/// holds at once (the number helpers, which is where floats are read in bulk,
/// do not come here).
#[cold]
#[inline(never)]
unsafe fn deref_fimm<'a>(w: u64) -> &'a Value {
    const SLOTS: usize = 64;
    const EMPTY: Value = Value::Float(0.0);
    static mut RING: [Value; SLOTS] = [EMPTY; SLOTS];
    static mut AT: usize = 0;
    if !is_fimm(w) {
        rt_crash(b"an Int where a heap value was expected\0".as_ptr());
    }
    let at = *std::ptr::addr_of!(AT);
    *std::ptr::addr_of_mut!(AT) = (at + 1) % SLOTS;
    let slot = (std::ptr::addr_of_mut!(RING) as *mut Value).add(at);
    std::ptr::write(slot, Value::Float(fimm_val(w)));
    &*slot
}
#[inline]
unsafe fn deref_mut<'a>(w: u64) -> &'a mut Value {
    &mut *(w as *mut Value)
}

/// The variant of a value word, for crash messages: a kernel that finds the
/// wrong variant should say what it FOUND, not just what it wanted.
unsafe fn variant_name(w: u64) -> &'static str {
    if w == 0 {
        return "null";
    }
    if is_int(w) {
        return "Int (immediate)";
    }
    if is_fimm(w) {
        return "Float";
    }
    match deref(w) {
        Value::Float(_) => "Float",
        Value::Char(_) => "Char",
        Value::Bool(_) => "Bool",
        Value::Unit => "Unit",
        Value::LBack { .. } => "List (backing)",
        Value::Str(_) | Value::StrCat { .. } | Value::StrSlice { .. } => "Str",
        Value::List { .. } | Value::Nil => "List",
        Value::Ctor { name, .. } => {
            // A static constructor name is 'static by construction.
            cname(*name)
        }
        Value::Closure { .. } => "Closure",
        Value::Record { .. } => "Record",
        Value::Tuple(_) => "Tuple",
        Value::Dict(_) => "Dict",
        Value::Set(_) => "Set",
        Value::Array { .. } => "Array",
        Value::Deque(_) => "Deque",
        Value::Bytes(_) => "Bytes",
        Value::Floats(_) => "Floats",
        Value::Json(_) => "Json",
        Value::Decoder(_) => "Decoder",
        Value::Regex(_) => "Regex",
    }
}

// VALUE WORD
//
// A value is a 64-bit word (`u64`), independent of the target's pointer
// width. Integers are unboxed tagged immediates (OCaml/V8-SMI style): heap
// allocations are 8-aligned so a pointer value's low bit is 0, and a low bit
// of 1 marks a 63-bit immediate integer. Pointer values hold the address in
// the low bits (32 on wasm32, 64 on the host); `deref` truncates back to a
// real pointer. This gives full-width integers on every target. The LLVM
// codegen moves values opaquely as i64 and never inspects them.

#[inline]
fn is_int(w: u64) -> bool {
    w & 1 == 1
}
#[inline]
fn mk_int(n: i64) -> u64 {
    ((n << 1) | 1) as u64
}
#[inline]
fn int_val(w: u64) -> i64 {
    (w as i64) >> 1
}

/// An exported global holding a `u64`, set once during startup and
/// read by generated code as a plain `ptr`. `repr(transparent)` so its
/// symbol is exactly the pointer.
#[repr(transparent)]
struct Global(UnsafeCell<u64>);
unsafe impl Sync for Global {}
impl Global {
    const NULL: Global = Global(UnsafeCell::new(0u64));
    #[inline]
    unsafe fn set(&self, value: u64) {
        *self.0.get() = value;
    }
    #[inline]
    unsafe fn get(&self) -> u64 {
        *self.0.get()
    }
}

// The three singletons generated code loads directly.
#[export_name = "rt_true_v"]
static RT_TRUE: Global = Global::NULL;
#[export_name = "rt_false_v"]
static RT_FALSE: Global = Global::NULL;
#[export_name = "rt_unit_v"]
static RT_UNIT: Global = Global::NULL;

// Runtime singletons filled in by `runtime_init`. These MUST be exported (not
// plain `static`s): the backend merges the runtime bitcode into each program
// for cross-module inlining, and an *internal* global is DUPLICATED by that
// merge — the inlined copy of e.g. `array_get` would then read the program's
// private, never-initialized copy of `NOTHING` (0/NULL) while `runtime_init`
// (linked from the static lib) fills in the library's separate copy. Exporting
// them makes each a single symbol the merge marks `available_externally`,
// resolving every reference to the one instance the runtime initializes. (Same
// reason the `rt_*_v` singletons above are exported.)
#[export_name = "alm_NIL"]
static NIL: Global = Global::NULL;
#[export_name = "alm_NOTHING"]
static NOTHING: Global = Global::NULL;
#[export_name = "alm_LT"]
static LT: Global = Global::NULL;
#[export_name = "alm_EQ"]
static EQ: Global = Global::NULL;
#[export_name = "alm_GT"]
static GT: Global = Global::NULL;

unsafe fn tru() -> u64 {
    RT_TRUE.get()
}
unsafe fn fls() -> u64 {
    RT_FALSE.get()
}
unsafe fn unit() -> u64 {
    RT_UNIT.get()
}
unsafe fn nil() -> u64 {
    NIL.get()
}
unsafe fn nothing() -> u64 {
    NOTHING.get()
}
unsafe fn rt_bool(b: bool) -> u64 {
    if b {
        tru()
    } else {
        fls()
    }
}

// CRASH

#[no_mangle]
pub unsafe extern "C" fn rt_crash(message: *const u8) -> ! {
    let text = CStr::from_ptr(message as *const i8).to_bytes();
    let stderr = std::io::stderr();
    let mut handle = stderr.lock();
    let _ = handle.write_all(b"alm: ");
    let _ = handle.write_all(text);
    let _ = handle.write_all(b"\n");
    let _ = handle.flush();
    std::process::exit(1);
}

macro_rules! crash {
    ($msg:literal) => {
        rt_crash(concat!($msg, "\0").as_ptr())
    };
}

// ACCESSORS / HELPERS

#[inline]
unsafe fn is_num(p: u64) -> bool {
    // `is_int` short-circuits so an immediate is never dereferenced.
    is_int(p) || is_fimm(p) || matches!(deref(p), Value::Float(_))
}

#[inline]
unsafe fn is_float(p: u64) -> bool {
    !is_int(p) && (is_fimm(p) || matches!(deref(p), Value::Float(_)))
}

#[inline]
unsafe fn num(p: u64) -> f64 {
    if is_int(p) {
        return int_val(p) as f64;
    }
    if is_fimm(p) {
        return fimm_val(p);
    }
    match deref(p) {
        Value::Float(f) => *f,
        Value::Char(c) => *c as f64,
        Value::Bool(b) => *b as u8 as f64,
        _ => crash!("expected a number"),
    }
}

#[inline]
unsafe fn as_int(p: u64) -> i64 {
    if is_int(p) {
        return int_val(p);
    }
    if is_fimm(p) {
        return fimm_val(p) as i64;
    }
    match deref(p) {
        Value::Char(c) => *c as i64,
        Value::Bool(b) => *b as i64,
        Value::Float(f) => *f as i64,
        _ => crash!("expected an int"),
    }
}

#[inline]
unsafe fn sbytes<'a>(p: u64) -> &'a [u8] {
    if let Value::Str(b) = deref(p) {
        return b.as_slice();
    }
    sbytes_of_view(p)
}

/// `sbytes` of a string that is a rope or a view of another.
#[inline(never)]
unsafe fn sbytes_of_view<'a>(p: u64) -> &'a [u8] {
    match deref(p) {
        Value::Str(b) => b.as_slice(),
        Value::StrCat { len, .. } => {
            // Flatten the rope into a plain Str, overwriting this node so
            // the next read is O(1). Iterative right-spine stack: append
            // trees are left-deep, so recurse-on-left would overflow.
            let mut flat = Vec::with_capacity(*len);
            let mut stack = vec![p];
            while let Some(node) = stack.pop() {
                match deref(node) {
                    Value::Str(b) => flat.extend_from_slice(b),
                    Value::StrCat { left, right, .. } => {
                        stack.push(*right);
                        stack.push(*left);
                    }
                    // A slice leaf: read its subrange (flattening ITS base
                    // if needed) without touching the node itself.
                    Value::StrSlice { .. } => flat.extend_from_slice(sbytes(node)),
                    _ => crash!("expected a string"),
                }
            }
            *deref_mut(p) = Value::Str(flat);
            match deref(p) {
                Value::Str(b) => b.as_slice(),
                _ => unreachable!(),
            }
        }
        Value::StrSlice { base, off, len } => {
            let (base, off, len) = (*base, *off, *len);
            let b = sbytes(base); // flattens a rope base in place
            &b[off..off + len]
        }
        _ => crash!("expected a string"),
    }
}

#[inline]
unsafe fn is_str_value(v: u64) -> bool {
    !is_int(v)
        && matches!(
            deref(v),
            Value::Str(_) | Value::StrCat { .. } | Value::StrSlice { .. }
        )
}

/// A substring view of `s` covering byte range `from..to` (caller-validated,
/// on char boundaries). Tiny results are copied — a view that pins a large
/// base alive isn't worth 16 bytes.
unsafe fn mkslice(s: u64, from: usize, to: usize) -> u64 {
    if to <= from {
        return mkstr(Vec::new());
    }
    if to - from <= 16 {
        return mkstr_copy(&sbytes(s)[from..to]);
    }
    // Compose with an existing view so bases never nest.
    if let Value::StrSlice { base, off, .. } = deref(s) {
        return alloc(Value::StrSlice {
            base: *base,
            off: *off + from,
            len: to - from,
        });
    }
    alloc(Value::StrSlice {
        base: s,
        off: from,
        len: to - from,
    })
}

/// A string's byte length without flattening.
unsafe fn str_len_bytes(p: u64) -> usize {
    match deref(p) {
        Value::Str(b) => b.len(),
        Value::StrCat { len, .. } | Value::StrSlice { len, .. } => *len,
        _ => crash!("expected a string"),
    }
}

unsafe fn sstr<'a>(p: u64) -> &'a str {
    // Elm strings are UTF-8 and every runtime operation preserves that.
    std::str::from_utf8_unchecked(sbytes(p))
}

fn mkstr(bytes: Vec<u8>) -> u64 {
    alloc(Value::Str(bytes))
}

/// A string of these bytes, its text kept with it: one allocation, where
/// `mkstr` of a `Vec` made for it is two.
#[inline]
unsafe fn mkstr_copy(bytes: &[u8]) -> u64 {
    rt_str(bytes.as_ptr(), bytes.len() as i64)
}

/// A string of `n` bytes, every one of which `fill` writes, its text kept
/// with it. Nothing points out of it, so that `fill` may allocate.
#[inline]
unsafe fn mkstr_with(n: usize, fill: impl FnOnce(&mut [u8])) -> u64 {
    const HEAD: usize = std::mem::size_of::<Value>();
    let value =
        immix_alloc_as(HEAD + n, std::mem::align_of::<Value>(), IMMIX_NO_POINTERS) as *mut Value;
    let behind = (value as *mut u8).add(HEAD);
    // A string with no text yet, for a collection that `fill` sets off.
    std::ptr::write(value, Value::Str(Vec::from_raw_parts(behind, 0, 0)));
    fill(std::slice::from_raw_parts_mut(behind, n));
    std::ptr::write(value, Value::Str(Vec::from_raw_parts(behind, n, n)));
    value as u64
}

/// The strings `parts` one after the other, as one string.
unsafe fn mkstr_of(parts: &[&[u8]]) -> u64 {
    let total = parts.iter().map(|part| part.len()).sum();
    mkstr_with(total, |out| {
        let mut at = 0;
        for part in parts {
            out[at..at + part.len()].copy_from_slice(part);
            at += part.len();
        }
    })
}

/// Where `needle` first is in `hay` at or after `from`. Both are UTF-8, in
/// which a run of bytes equal to a string's is that string. A short needle or
/// a short text is looked through a byte at a time: preparing a search that is
/// linear at worst costs more than such a search does.
#[inline]
fn find_bytes(hay: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    let n = needle.len();
    if n == 0 {
        return Some(from);
    }
    if hay.len() < from + n {
        return None;
    }
    if n > 8 && hay.len() - from > 256 {
        let (text, sub) = unsafe {
            (std::str::from_utf8_unchecked(&hay[from..]), std::str::from_utf8_unchecked(needle))
        };
        return text.find(sub).map(|at| at + from);
    }
    let (first, rest) = (needle[0], &needle[1..]);
    let last = hay.len() - n;
    let mut at = from;
    while at <= last {
        if hay[at] == first && &hay[at + 1..at + n] == rest {
            return Some(at);
        }
        at += 1;
    }
    None
}

/// Words gathered a few at a time: on the stack while they are few.
struct Words {
    few: [u64; 16],
    n: usize,
    many: Vec<u64>,
}

impl Words {
    fn new() -> Words {
        Words { few: [0; 16], n: 0, many: Vec::new() }
    }
    #[inline]
    fn push(&mut self, word: u64) {
        if self.many.is_empty() && self.n < self.few.len() {
            self.few[self.n] = word;
            self.n += 1;
        } else {
            if self.many.is_empty() {
                self.many.extend_from_slice(&self.few[..self.n]);
            }
            self.many.push(word);
        }
    }
    fn all(&self) -> &[u64] {
        if self.many.is_empty() {
            &self.few[..self.n]
        } else {
            &self.many
        }
    }
}

/// Max size of a chunk grown by `cons`; bulk builders make single chunks of any
/// size, so this only bounds cons-grown chunks (amortized O(1) allocation).
const LIST_CHUNK_CAP: usize = 8192;

#[inline]
unsafe fn list_len(v: u64) -> usize {
    let mut n = 0;
    let mut cur = v;
    while let Value::List { len, next, .. } = deref(cur) {
        n += *len as usize;
        cur = *next;
    }
    n
}

/// Prepend `head`: fill the head chunk's front slack in place when this list
/// owns the frontmost slot (`hd == off`), else start a fresh geometrically-sized
/// chunk linking the whole tail. A run of conses shares one backing.
#[inline]
unsafe fn cons(head: u64, tail: u64) -> u64 {
    if let Value::List { data, off, len, next } = deref(tail) {
        let (data, off, len, next) = (*data, *off, *len, *next);
        if off > 0 {
            if let Value::LBack { hd, buf } = deref_mut(data) {
                if *hd == off {
                    buf[(off - 1) as usize] = head;
                    *hd = off - 1;
                    return alloc(Value::List { data, off: off - 1, len: len + 1, next });
                }
            }
        }
    }
    let prev = if let Value::List { len, .. } = deref(tail) { *len as usize } else { 0 };
    let cap = (prev * 2).max(8).min(LIST_CHUNK_CAP);
    let mut buf = vec![0u64; cap];
    buf[cap - 1] = head;
    let data = alloc(Value::LBack { hd: (cap - 1) as u32, buf });
    alloc(Value::List { data, off: (cap - 1) as u32, len: 1, next: tail })
}

/// Calls `visit` on each element of `xs`, head first, until it answers
/// `false`. `true` when it never did. Copies nothing.
///
/// `visit` may allocate, and so collect. A chunk's elements are read where
/// they are, through a pointer to the first of them that is found once: the
/// collector keeps an object for a pointer anywhere into it (and one word
/// before, and just past the end, which is what a loop like this one is
/// compiled to hold), nothing moves, and a backing that grows in the meantime
/// (a `cons` onto it) leaves the elements a list already has where they were,
/// in a buffer that stays as long as something points into it. This asked the
/// chunk for its backing and the backing for its buffer at every element.
#[inline(always)]
unsafe fn list_each(xs: u64, mut visit: impl FnMut(u64) -> bool) -> bool {
    let mut cur = xs;
    while let Value::List { data, off, len, next } = deref(cur) {
        let (data, off, len, next) = (*data, *off as usize, *len as usize, *next);
        if let Value::LBack { buf, .. } = deref(data) {
            let items = buf.as_ptr().add(off);
            for i in 0..len {
                if !visit(*items.add(i)) {
                    return false;
                }
            }
        }
        cur = next;
    }
    true
}

/// A function value that is about to be given one argument, many times: what
/// `ap1` finds out at every call (that it is a closure, of how many, with
/// what captured) found out once. `call` is then the call of the function on
/// what it captured and the argument, and `ap1` only for a function that is
/// not waiting for exactly one more.
struct Call1 {
    f: u64,
    func: *const (),
    captured: [u64; 3],
    /// How many words the function takes, 0 if `ap1` is to work that out.
    takes: u8,
}

impl Call1 {
    #[inline(always)]
    unsafe fn of(f: u64) -> Call1 {
        let mut call = Call1 { f, func: std::ptr::null(), captured: [0; 3], takes: 0 };
        if let Value::Closure { func, arity, applied, args } = deref(f) {
            let had = *applied as usize;
            if !*std::ptr::addr_of!(FLAG_ARG_CHECK) && *arity as usize == had + 1 && had <= 3 && args.len() >= had {
                call.func = *func;
                copy_words(args.as_ptr(), call.captured.as_mut_ptr(), had);
                call.takes = had as u8 + 1;
            }
        }
        call
    }

    #[inline(always)]
    unsafe fn call(&self, a: u64) -> u64 {
        let c = &self.captured;
        match self.takes {
            1 => (std::mem::transmute::<_, Fn1>(self.func))(a),
            2 => (std::mem::transmute::<_, Fn2>(self.func))(c[0], a),
            3 => (std::mem::transmute::<_, Fn3>(self.func))(c[0], c[1], a),
            4 => (std::mem::transmute::<_, Fn4>(self.func))(c[0], c[1], c[2], a),
            _ => ap1(self.f, a),
        }
    }
}

/// `Call1`, for two arguments.
struct Call2 {
    f: u64,
    func: *const (),
    captured: [u64; 2],
    takes: u8,
}

impl Call2 {
    #[inline(always)]
    unsafe fn of(f: u64) -> Call2 {
        let mut call = Call2 { f, func: std::ptr::null(), captured: [0; 2], takes: 0 };
        if let Value::Closure { func, arity, applied, args } = deref(f) {
            let had = *applied as usize;
            if !*std::ptr::addr_of!(FLAG_ARG_CHECK) && *arity as usize == had + 2 && had <= 2 && args.len() >= had {
                call.func = *func;
                copy_words(args.as_ptr(), call.captured.as_mut_ptr(), had);
                call.takes = had as u8 + 2;
            }
        }
        call
    }

    #[inline(always)]
    unsafe fn call(&self, a: u64, b: u64) -> u64 {
        let c = &self.captured;
        match self.takes {
            2 => (std::mem::transmute::<_, Fn2>(self.func))(a, b),
            3 => (std::mem::transmute::<_, Fn3>(self.func))(c[0], a, b),
            4 => (std::mem::transmute::<_, Fn4>(self.func))(c[0], c[1], a, b),
            _ => ap2(self.f, a, b),
        }
    }
}

/// Appends the elements of `xs` to `out`, head first. Allocates only if `out`
/// has to grow, so reserve first.
unsafe fn list_extend(out: &mut Vec<u64>, xs: u64) {
    let mut cur = xs;
    while let Value::List { data, off, len, next } = deref(cur) {
        if let Value::LBack { buf, .. } = deref(*data) {
            out.extend_from_slice(&buf[*off as usize..(*off + *len) as usize]);
        }
        cur = *next;
    }
}

/// Elm-order elements (head first), in a `Vec` of exactly their number.
unsafe fn to_vec(xs: u64) -> Vec<u64> {
    // Reserved before anything is borrowed from the list (see `list_each`).
    let mut out = Vec::with_capacity(list_len(xs));
    list_extend(&mut out, xs);
    out
}

/// `list_from_slice` for elements that are already in a `Vec` of their own:
/// the `Vec` becomes the backing, and they are not copied a second time.
unsafe fn list_from_vec(mut items: Vec<u64>) -> u64 {
    if items.is_empty() {
        return nil();
    }
    // A `Vec` grown by pushing can be half empty, and the list may live long.
    if items.capacity() > items.len() + items.len() / 2 + 8 {
        items.shrink_to_fit();
    }
    let len = items.len() as u32;
    let data = alloc(Value::LBack { hd: 0, buf: items });
    alloc(Value::List { data, off: 0, len, next: nil() })
}

/// Build a list from elements in Elm order (head first) as one dense chunk.
/// The backing and its elements are one object (`alloc_behind`): nothing is
/// ever put in front of them there (`cons` wants room before the first, and
/// there is none), so the `Vec` over them stays where it is.
unsafe fn list_from_slice(items: &[u64]) -> u64 {
    if items.is_empty() {
        return nil();
    }
    let n = items.len();
    let (data, behind) = alloc_behind::<u64>(n);
    copy_words(items.as_ptr(), behind, n);
    std::ptr::write(data, Value::LBack { hd: 0, buf: Vec::from_raw_parts(behind, n, n) });
    alloc(Value::List { data: data as u64, off: 0, len: n as u32, next: nil() })
}

unsafe fn collect(args: *const u64, n: i32) -> Vec<u64> {
    if n <= 0 || args.is_null() {
        return Vec::new();
    }
    (0..n as usize).map(|i| *args.add(i)).collect()
}

unsafe fn cname<'a>(name: *const u8) -> &'a str {
    CStr::from_ptr(name as *const i8).to_str().unwrap_or("?")
}

/// Whether two names are the same name. A record is looked through for a
/// field, and every field that is not the one asked for answers no here:
/// by its first letter or two, not by measuring both names first.
#[inline(always)]
unsafe fn ceq(a: *const u8, b: *const u8) -> bool {
    if a == b {
        return true;
    }
    let mut i = 0;
    loop {
        let (x, y) = (*a.add(i), *b.add(i));
        if x != y {
            return false;
        }
        if x == 0 {
            return true;
        }
        i += 1;
    }
}

// CONSTRUCTION (called from generated code)

#[no_mangle]
#[inline]
pub unsafe extern "C" fn rt_int(n: i64) -> u64 {
    mk_int(n)
}

#[no_mangle]
#[inline]
pub unsafe extern "C" fn rt_float(f: f64) -> u64 {
    mk_float(f)
}

/// The double a number is. Generated code that holds a `Float` as a double
/// reads a value word itself when the Float is that word, or an Int; this is
/// for the Floats that are allocated.
#[no_mangle]
pub unsafe extern "C" fn rt_num(p: u64) -> f64 {
    num(p)
}

#[no_mangle]
#[inline]
pub unsafe extern "C" fn rt_chr(c: i32) -> u64 {
    // One of each ASCII Char, made when first asked for: a Char is only ever
    // read, and taking a string apart made one for every character of it.
    // (The table is the program's data, which a collection starts from.)
    if (c as u32) < 128 {
        let slot = std::ptr::addr_of_mut!(ASCII_CHARS[c as usize]);
        if *slot == 0 {
            *slot = alloc(Value::Char(c as u32));
        }
        return *slot;
    }
    alloc(Value::Char(c as u32))
}
static mut ASCII_CHARS: [u64; 128] = [0; 128];

#[no_mangle]
pub unsafe extern "C" fn rt_str(ptr: *const u8, len: i64) -> u64 {
    let n = len.max(0) as usize;
    // The one address in a string kept with its text is that of the text.
    const HEAD: usize = std::mem::size_of::<Value>();
    let value =
        immix_alloc_as(HEAD + n, std::mem::align_of::<Value>(), IMMIX_NO_POINTERS) as *mut Value;
    let behind = (value as *mut u8).add(HEAD);
    if n > 0 {
        std::ptr::copy_nonoverlapping(ptr, behind, n);
    }
    std::ptr::write(value, Value::Str(Vec::from_raw_parts(behind, n, n)));
    value as u64
}

unsafe fn ctor(name: *const u8, index: u32, args: Vec<u64>) -> u64 {
    rt_ctor(name, index as i32, args.len() as i32, args.as_ptr())
}

// Generated code tests a constructor's index and reads its arguments where
// they are (`CTOR_*` in the code generator): the index and the first argument
// in the `Value`, the others behind it. Every constructor is made by `ctor0`,
// `ctor1` or `rt_ctor*`, which put them there.
const _: () = assert!(std::mem::size_of::<Value>() == 56);

/// A constructor is laid out as generated code takes it to be.
unsafe fn ctor_layout_check() {
    let made = rt_ctor(b"layout\0".as_ptr(), 0x1234_5678, 3, [0x11u64, 0x22, 0x33].as_ptr());
    let at = made as *const u8;
    if *at != 10
        || *(at.add(16) as *const u32) != 0x1234_5678
        || *(at.add(24) as *const u64) != 0x11
        || *(at.add(56) as *const u64) != 0x22
        || *(at.add(64) as *const u64) != 0x33
    {
        crash!("a constructor is not laid out as generated code expects");
    }
}

/// Allocate a 0- or 1-argument constructor without building an argument
/// Vec (the common case: Nothing, Just, Ok, Err, …).
#[inline]
unsafe fn ctor0(name: *const u8, index: u32) -> u64 {
    alloc(Value::Ctor {
        name,
        index,
        argc: 0,
        arg0: 0u64,
        rest: Vec::new(),
    })
}
#[inline]
unsafe fn ctor1(name: *const u8, index: u32, arg0: u64) -> u64 {
    alloc(Value::Ctor {
        name,
        index,
        argc: 1,
        arg0,
        rest: Vec::new(),
    })
}

/// The i-th argument of a constructor value (arg0 inline, rest spilled).
#[inline]
unsafe fn ctor_get(v: u64, i: usize) -> u64 {
    match deref(v) {
        Value::Ctor { arg0, rest, .. } => {
            if i == 0 {
                *arg0
            } else {
                rest[i - 1]
            }
        }
        _ => {
            eprintln!("alm: not a constructor, found {}", variant_name(v));
            if std::env::var("ALM_CRASH_BT").is_ok() {
                eprintln!("{}", std::backtrace::Backtrace::force_capture());
            }
            crash!("not a constructor")
        }
    }
}

#[no_mangle]
#[inline]
pub unsafe extern "C" fn rt_ctor(
    name: *const u8,
    index: i32,
    argc: i32,
    args: *const u64,
) -> u64 {
    // Read arguments directly into the inline slot + spill; no intermediate
    // Vec, so 0/1-argument constructors allocate only the Value itself.
    let argc = argc.max(0) as usize;
    let arg0 = if argc >= 1 {
        *args
    } else {
        0u64
    };
    if argc < 2 {
        return alloc(Value::Ctor {
            name,
            index: index as u32,
            argc: argc as u32,
            arg0,
            rest: Vec::new(),
        });
    }
    let (value, behind) = alloc_behind::<u64>(argc - 1);
    copy_words(args.add(1), behind, argc - 1);
    std::ptr::write(
        value,
        Value::Ctor {
            name,
            index: index as u32,
            argc: argc as u32,
            arg0,
            rest: Vec::from_raw_parts(behind, argc - 1, argc - 1),
        },
    );
    value as u64
}

/// `rt_ctor` for one, two and three arguments, which is nearly every
/// constructor there is: the arguments come as they are, not in an array the
/// caller filled, and nothing asks how many there are.
#[no_mangle]
pub unsafe extern "C" fn rt_ctor1(name: *const u8, index: i32, a: u64) -> u64 {
    alloc(Value::Ctor { name, index: index as u32, argc: 1, arg0: a, rest: Vec::new() })
}

#[no_mangle]
pub unsafe extern "C" fn rt_ctor2(name: *const u8, index: i32, a: u64, b: u64) -> u64 {
    let (value, behind) = alloc_behind::<u64>(1);
    behind.write(b);
    std::ptr::write(
        value,
        Value::Ctor {
            name,
            index: index as u32,
            argc: 2,
            arg0: a,
            rest: Vec::from_raw_parts(behind, 1, 1),
        },
    );
    value as u64
}

#[no_mangle]
pub unsafe extern "C" fn rt_ctor3(name: *const u8, index: i32, a: u64, b: u64, c: u64) -> u64 {
    let (value, behind) = alloc_behind::<u64>(2);
    behind.write(b);
    behind.add(1).write(c);
    std::ptr::write(
        value,
        Value::Ctor {
            name,
            index: index as u32,
            argc: 3,
            arg0: a,
            rest: Vec::from_raw_parts(behind, 2, 2),
        },
    );
    value as u64
}

#[no_mangle]
pub unsafe extern "C" fn rt_list(n: i32, items: *const u64) -> u64 {
    // The elements are copied once, from where the caller has them to where
    // they stay: this made two `Vec`s of them on the way.
    if n <= 0 || items.is_null() {
        return nil();
    }
    list_from_slice(std::slice::from_raw_parts(items, n as usize))
}

#[no_mangle]
#[inline]
pub unsafe extern "C" fn rt_cons(head: u64, tail: u64) -> u64 {
    cons(head, tail)
}

// LIST CURSORS
//
// A function that walks a list by hand holds it as a cursor: the chunk it is
// in (`n`, a list value), the index in that chunk's backing of the element it
// is at (`o`), and the index the chunk ends at (`e`). The indexes are bare
// machine words, not values. `o == e` only for the empty list, so the
// generated code tells a cons from a nil, and steps along a chunk, without
// coming here; it comes here for an element, and to get to the next chunk. The
// view that `rt_list_tail` builds for every step is never built.

/// The chunk a cursor over `xs` starts in: `xs`, unless it is a chunk with
/// nothing in it.
#[no_mangle]
pub unsafe extern "C" fn rt_cur_norm(xs: u64) -> u64 {
    let mut cur = xs;
    while let Value::List { len: 0, next, .. } = deref(cur) {
        cur = *next;
    }
    cur
}

// A cursor is three words: the chunk it is in, the address of the element it
// is at, and the address the chunk's elements end at (the two are the same
// only for the empty list, where both are 0). Generated code reads the
// element, steps to the next and goes on to the next chunk itself (`LIST_*`
// in the code generator), so a chunk and its backing are laid out as it takes
// them to be: `Value` as C would lay it out, and a `Vec` beginning with the
// address of its elements. The second is the compiler's to choose, so it is
// checked here, where a compiler that chose otherwise does not get past, and
// again by `list_layout_check` when a program starts.
//
// The addresses are into the backing's buffer, which they keep alive: the
// collector takes a pointer into an object, or just past it, for one to it.
// Nothing moves or frees a buffer that a list has been made of (consing in
// place writes below where any list starts), so they stay good.
const _: () = {
    // The address in a `Vec` with nothing in it is its alignment, and its
    // other two words are 0.
    let words: [usize; 3] = unsafe { std::mem::transmute(Vec::<u64>::new()) };
    assert!(words[0] == std::mem::align_of::<u64>() && words[1] == 0 && words[2] == 0);
};

/// A chunk and its backing are laid out as generated code takes them to be.
unsafe fn list_layout_check() {
    let made = cons(0x33, cons(0x55, nil()));
    let at = made as *const u8;
    let data = *(at.add(8) as *const u64) as *const u8;
    let (off, len) = (*(at.add(16) as *const u32), *(at.add(20) as *const u32));
    let items = *(data.add(8) as *const u64) as *const u64;
    if *at != 7
        || *data != 8
        || len != 2
        || *(at.add(24) as *const u64) != nil()
        || *items.add(off as usize) != 0x33
        || *items.add(off as usize + 1) != 0x55
        || rt_cur_off(made) != items.add(off as usize) as u64
        || rt_cur_end(made) != items.add(off as usize + 2) as u64
    {
        crash!("a list is not laid out as generated code expects");
    }
}

/// Where the elements of a chunk are, if `n` is one.
#[inline]
unsafe fn chunk_items(n: u64) -> Option<(*const u64, usize, usize)> {
    match deref(n) {
        Value::List { data, off, len, .. } => match deref(*data) {
            Value::LBack { buf, .. } => Some((buf.as_ptr(), *off as usize, *len as usize)),
            _ => crash!("a list chunk without a backing"),
        },
        _ => None,
    }
}

/// The address of the first element of the chunk `n`. `0` for the empty list.
#[no_mangle]
pub unsafe extern "C" fn rt_cur_off(n: u64) -> u64 {
    match chunk_items(n) {
        Some((items, off, _)) => items.add(off) as u64,
        None => 0,
    }
}

/// The address the elements of the chunk `n` end at. `0` for the empty list.
#[no_mangle]
pub unsafe extern "C" fn rt_cur_end(n: u64) -> u64 {
    match chunk_items(n) {
        Some((items, off, len)) => items.add(off + len) as u64,
        None => 0,
    }
}

/// The chunk after `n`.
#[no_mangle]
pub unsafe extern "C" fn rt_cur_next(n: u64) -> u64 {
    match deref(n) {
        Value::List { next, .. } => rt_cur_norm(*next),
        _ => crash!("the chunk after the empty list"),
    }
}

/// The element a cursor is at.
#[no_mangle]
pub unsafe extern "C" fn rt_cur_head(_n: u64, o: u64) -> u64 {
    *(o as *const u64)
}

/// The list a cursor stands for, as a value: the view that was not built
/// while it was only being walked.
#[no_mangle]
pub unsafe extern "C" fn rt_cur_list(n: u64, o: u64) -> u64 {
    match deref(n) {
        Value::List { data, off, len, next } => {
            let Some((items, _, _)) = chunk_items(n) else { return n };
            let o = ((o as usize - items as usize) / 8) as u32;
            if o == *off {
                n
            } else {
                alloc(Value::List { data: *data, off: o, len: *off + *len - o, next: *next })
            }
        }
        _ => n,
    }
}

/// `x` at the end of the buffer a function that conses onto its own result
/// fills on its way round (see `TailCtx::Loop::onto` in the lowering). The
/// buffer is the backing of the chunk it will become, or `()` until the first
/// element arrives, so a call that never conses allocates nothing for it.
#[no_mangle]
pub unsafe extern "C" fn rt_listbuf_push(buf: u64, x: u64) -> u64 {
    if is_unit(buf) {
        let mut items = Vec::with_capacity(8);
        items.push(x);
        return alloc(Value::LBack { hd: 0, buf: items });
    }
    match deref_mut(buf) {
        Value::LBack { buf: items, .. } => items.push(x),
        _ => crash!("not a list buffer"),
    }
    buf
}

/// The list that is the buffer's elements and then `tail`: one chunk over the
/// buffer, copying nothing.
#[no_mangle]
pub unsafe extern "C" fn rt_listbuf_done(buf: u64, tail: u64) -> u64 {
    if is_unit(buf) {
        return tail;
    }
    let len = match deref_mut(buf) {
        Value::LBack { buf: items, .. } => {
            // A `Vec` grown by pushing can be half empty, and the list may live long.
            if items.capacity() > items.len() + items.len() / 2 + 8 {
                items.shrink_to_fit();
            }
            items.len() as u32
        }
        _ => crash!("not a list buffer"),
    };
    alloc(Value::List { data: buf, off: 0, len, next: tail })
}

/// A pair and a triple, their items given as they are.
#[no_mangle]
pub unsafe extern "C" fn rt_tuple2(a: u64, b: u64) -> u64 {
    tuple_of(&[a, b])
}

#[no_mangle]
pub unsafe extern "C" fn rt_tuple3(a: u64, b: u64, c: u64) -> u64 {
    tuple_of(&[a, b, c])
}

#[no_mangle]
pub unsafe extern "C" fn rt_tuple(n: i32, items: *const u64) -> u64 {
    if n <= 0 || items.is_null() {
        return tuple_of(&[]);
    }
    tuple_of(std::slice::from_raw_parts(items, n as usize))
}

#[no_mangle]
pub unsafe extern "C" fn rt_closure(
    func: *const (),
    arity: i32,
    ncaps: i32,
    caps: *const u64,
) -> u64 {
    let arity = arity as usize;
    let ncaps = ncaps as usize;
    let (value, behind) = alloc_behind::<u64>(arity);
    let given = if caps.is_null() { 0 } else { ncaps.min(arity) };
    copy_words(caps, behind, given);
    let mut i = given;
    while i < arity {
        // As in `copy_words`: not a call of `memset` for a word or two.
        behind.add(i).write_volatile(0);
        i += 1;
    }
    std::ptr::write(
        value,
        Value::Closure {
            func,
            arity: arity as u32,
            applied: ncaps as u32,
            args: Vec::from_raw_parts(behind, arity, arity),
        },
    );
    value as u64
}

/// `rt_closure` of one captured value and of two, which is most closures
/// that capture anything: the values come as they are, not in an array the
/// caller filled. `arity` is at least the number captured.
#[no_mangle]
pub unsafe extern "C" fn rt_closure1(func: *const (), arity: i32, a: u64) -> u64 {
    let arity = arity as usize;
    let (value, behind) = alloc_behind::<u64>(arity);
    behind.write(a);
    let mut i = 1;
    while i < arity {
        behind.add(i).write_volatile(0);
        i += 1;
    }
    std::ptr::write(
        value,
        Value::Closure {
            func,
            arity: arity as u32,
            applied: 1,
            args: Vec::from_raw_parts(behind, arity, arity),
        },
    );
    value as u64
}

#[no_mangle]
pub unsafe extern "C" fn rt_closure2(func: *const (), arity: i32, a: u64, b: u64) -> u64 {
    let arity = arity as usize;
    let (value, behind) = alloc_behind::<u64>(arity);
    behind.write(a);
    behind.add(1).write(b);
    let mut i = 2;
    while i < arity {
        behind.add(i).write_volatile(0);
        i += 1;
    }
    std::ptr::write(
        value,
        Value::Closure {
            func,
            arity: arity as u32,
            applied: 2,
            args: Vec::from_raw_parts(behind, arity, arity),
        },
    );
    value as u64
}

// Generated code calls a function value itself where the value is a function
// nothing has been applied to and the call gives it all it takes (`CLOSURE_*`
// in the code generator): what says so, and the function, are in the `Value`.
/// A closure is laid out as generated code takes it to be.
unsafe fn closure_layout_check() {
    let made = rt_closure(0x1234_5678usize as *const (), 3, 1, [0x11u64].as_ptr());
    let at = made as *const u8;
    if *at != 11
        || *(at.add(8) as *const u64) != 0x1234_5678
        || *(at.add(16) as *const u64) != 3 | 1 << 32
        || *(at.add(56) as *const u64) != 0x11
    {
        crash!("a closure is not laid out as generated code expects");
    }
}

// --- DEBUG: closure arity checker (only wired when the typed backend is
// built with ALM_ARITY_CHECK set). Registers each closure wrapper's true LLVM
// parameter count at creation and verifies it at every typed application, to
// catch a closure of one arity being invoked through a slot of another. ---
#[export_name = "alm_ARITY_MAP"]
static mut ARITY_MAP: Option<std::collections::HashMap<usize, u32>> = None;

#[no_mangle]
pub unsafe extern "C" fn alm_dbg_reg(fnptr: u64, arity: u32) {
    let m = ARITY_MAP.get_or_insert_with(std::collections::HashMap::new);
    m.insert(fnptr as usize, arity);
}

#[no_mangle]
pub unsafe extern "C" fn alm_dbg_check(fnptr: u64, argc: u32) {
    if let Some(m) = &*std::ptr::addr_of!(ARITY_MAP) {
        if let Some(&ar) = m.get(&(fnptr as usize)) {
            if ar != argc {
                eprintln!(
                    "\n=== ARITY MISMATCH: fnptr={:#x} registered={} called_with={} ===",
                    fnptr, ar, argc
                );
                eprintln!("{}", std::backtrace::Backtrace::force_capture());
                std::process::abort();
            }
        }
    }
}

// Exported like NIL/NOTHING (see the singleton comment above): the bitcode
// merge would otherwise DUPLICATE this static — generated code registering
// into one copy while inlined runtime code consults the other, silently
// disabling (or, for diagnostics, falsifying) trampoline identification.
#[export_name = "alm_BOX_TRAMPS"]
static mut BOX_TRAMPS: Option<std::collections::HashSet<usize>> = None;

/// Register a `box_closure` trampoline's function pointer so `unbox_closure`
/// can recognize a boxed typed closure and recover the original — making
/// box∘unbox identity-preserving (a function that round-trips through the
/// uniform representation stays the same value, so `==` on it still matches
/// Elm's reference equality).
#[no_mangle]
pub unsafe extern "C" fn alm_reg_box_tramp(fnptr: u64) {
    BOX_TRAMPS
        .get_or_insert_with(std::collections::HashSet::new)
        .insert(fnptr as usize);
}

/// If `w` is a uniform closure produced by `box_closure` (its function is a
/// registered trampoline), return the original captured typed-closure word;
/// otherwise 0.
#[no_mangle]
pub unsafe extern "C" fn alm_recover_boxed(w: u64) -> u64 {
    if is_int(w) {
        return 0;
    }
    if let Value::Closure { func, applied, args, .. } = deref(w) {
        // Only a *freshly* boxed closure — exactly its captured typed-closure
        // word, no user arguments applied yet (`applied == 1`). One that has
        // since been partially applied carries extra args that recovering the
        // original would drop, so leave it to be wrapped normally.
        if *applied == 1 {
            if let Some(set) = &*std::ptr::addr_of!(BOX_TRAMPS) {
                if set.contains(&(*func as usize)) {
                    return args[0];
                }
            }
        }
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn rt_closure_set(closure: u64, i: i32, value: u64) {
    if let Value::Closure { args, .. } = deref_mut(closure) {
        args[i as usize] = value;
    }
}

// Generated code makes records, and reads and writes their fields where they
// are (`RECORD_*` in the code generator): the `Value`, which is the number of
// fields and the names, and then a value word for each field. A record was a
// `Vec` of pairs of a name and a value behind a whole `Value`: 96 bytes for
// `{ x, y }` with the allocator's word, where this is 64, and 144 for one of
// five fields, where this is 64 too.
const _: () = assert!(std::mem::size_of::<Value>() == 56);
const RECORD_VALUES_AT: usize = 16;

/// The size of a record of `n` fields: never less than a `Value`, so that a
/// reference to one is a reference to memory that is all its own.
#[inline(always)]
fn record_size(n: usize) -> usize {
    (RECORD_VALUES_AT + 8 * n).max(std::mem::size_of::<Value>())
}

/// The names and the values of the fields of a record, in order of name;
/// nothing for a word that is not a record.
#[inline(always)]
unsafe fn record_fields<'a>(record: u64) -> Option<(&'a [*const u8], &'a mut [u64])> {
    if let Value::Record { len, names } = deref(record) {
        let n = *len as usize;
        return Some((
            std::slice::from_raw_parts(*names, n),
            std::slice::from_raw_parts_mut((record as usize + RECORD_VALUES_AT) as *mut u64, n),
        ));
    }
    None
}

/// Room for a record of `n` fields called `names`, its values yet to be
/// written: the caller writes every one before anything else can allocate.
///
/// The size the allocator is told the record has is that of what it uses,
/// which for a record of few fields is less than the room it has. The
/// collector reads all of an object, by that size, and takes every word that
/// looks like a pointer for one; what a record does not use is what the
/// memory last held, which in a block that is being used again is as often
/// as not the fields of a record that is dead. Read as part of this one,
/// each dead record kept so kept others, and a program that made nothing but
/// short-lived records spent four fifths of its time collecting.
#[inline(always)]
unsafe fn record_alloc(n: usize, names: *const *const u8) -> u64 {
    let record = immix_alloc(record_size(n), std::mem::align_of::<Value>());
    *(record as *mut usize).sub(1) = RECORD_VALUES_AT + 8 * n;
    std::ptr::write(record as *mut Value, Value::Record { len: n as u32, names });
    record as u64
}

/// The layout generated code takes a record to have.
unsafe fn record_layout_check() {
    let record = rt_record_new(2);
    rt_record_set(record, 0, b"a\0".as_ptr(), 0x33);
    rt_record_set(record, 1, b"b\0".as_ptr(), 0x55);
    let words = record as *const u64;
    let names = *words.add(1) as *const *const u8;
    let good = *(record as *const u8) == 12
        && *(record as *const u32).add(1) == 2
        && *names.add(1) == b"b\0".as_ptr()
        && *words.add(2) == 0x33
        && *words.add(3) == 0x55
        && rt_access(record, b"b\0".as_ptr()) == 0x55;
    if !good {
        crash!("a record is not laid out as generated code expects");
    }
}

/// A record of `n` fields with no names yet and no values: the runtime's own
/// way of making one, a field at a time with `rt_record_set`. Its names are
/// an array of its own, where a record generated code makes shares one.
#[no_mangle]
pub unsafe extern "C" fn rt_record_new(n: i32) -> u64 {
    let n = n.max(0) as usize;
    let names: *mut *const u8 = if n == 0 {
        std::ptr::NonNull::dangling().as_ptr()
    } else {
        immix_alloc(n * 8, 8) as *mut *const u8
    };
    for i in 0..n {
        *names.add(i) = std::ptr::null();
    }
    let record = record_alloc(n, names);
    let values = (record as usize + RECORD_VALUES_AT) as *mut u64;
    for i in 0..n {
        *values.add(i) = 0;
    }
    record
}

#[no_mangle]
pub unsafe extern "C" fn rt_record_set(
    record: u64,
    i: i32,
    name: *const u8,
    value: u64,
) {
    if let Some((names, values)) = record_fields(record) {
        let i = i as usize;
        // The names of a record made here are this record's to write.
        if names[i] != name {
            *(names.as_ptr() as *mut *const u8).add(i) = name;
        }
        values[i] = value;
    }
}

/// Make `record`, whose type says it has the `n` fields `shape` names, a
/// record of that shape: one that points to those very names, with its
/// values in their order. Generated code asks for this where it finds a
/// record that points to other names, which is one the runtime made (a URL,
/// a regex match, a vector); from then on the record is read like any other
/// of its type. Nothing can tell: the names are the same names, and a
/// record is not changed after it is made, so what order its values are
/// kept in is nobody's to see.
///
/// A record of other fields than its type gives it is a mistake of the
/// compiler's, and says so here.
#[no_mangle]
pub unsafe extern "C" fn rt_record_adopt(record: u64, shape: *const *const u8, n: u64) {
    let n = n as usize;
    let Some((names, values)) = record_fields(record) else {
        crash!("record: not a record");
    };
    if names.len() != n {
        crash!("record: not of the shape its type gives it");
    }
    let shape = std::slice::from_raw_parts(shape, n);
    let same = |a: *const u8, b: *const u8| a == b || ceq(a, b);
    if !names.iter().zip(shape).all(|(&a, &b)| same(a, b)) {
        // The same fields in another order.
        let mut ordered = Vec::with_capacity(n);
        for &name in shape {
            match names.iter().position(|&held| same(held, name)) {
                Some(i) => ordered.push(values[i]),
                None => crash!("record: not of the shape its type gives it"),
            }
        }
        values.copy_from_slice(&ordered);
    }
    *((record as usize + 8) as *mut *const *const u8) = shape.as_ptr();
}

#[no_mangle]
pub unsafe extern "C" fn rt_record_clone(record: u64) -> u64 {
    match deref(record) {
        Value::Record { len, names } => {
            let (n, names) = (*len as usize, *names);
            let clone = record_alloc(n, names);
            copy_words(
                (record as usize + RECORD_VALUES_AT) as *const u64,
                (clone as usize + RECORD_VALUES_AT) as *mut u64,
                n,
            );
            clone
        }
        _ => crash!("record clone: not a record"),
    }
}

#[no_mangle]
pub unsafe extern "C" fn rt_record_replace(record: u64, name: *const u8, value: u64) {
    if let Some((names, values)) = record_fields(record) {
        for (i, &field_name) in names.iter().enumerate() {
            if ceq(field_name, name) {
                values[i] = value;
                return;
            }
        }
    }
    crash!("record update: unknown field");
}

// ACCESS

/// `rt_access`, looking first where this mention of the field found it last
/// time (`at` is the mention's own word, 0 to begin with). A name the
/// program wrote is one string wherever it is written, so the name there
/// being this very string is all that is asked; any other answer is found
/// the long way and remembered.
#[no_mangle]
pub unsafe extern "C" fn rt_access_at(record: u64, name: *const u8, at: *mut usize) -> u64 {
    if let Some((names, values)) = record_fields(record) {
        let guess = *at;
        if guess < names.len() && *names.get_unchecked(guess) == name {
            return *values.get_unchecked(guess);
        }
        for (i, &field_name) in names.iter().enumerate() {
            if ceq(field_name, name) {
                *at = i;
                return values[i];
            }
        }
    }
    crash!("record access: unknown field");
}

/// `rt_record_replace`, with the same memory of where the field was.
#[no_mangle]
pub unsafe extern "C" fn rt_record_replace_at(
    record: u64,
    name: *const u8,
    value: u64,
    at: *mut usize,
) {
    if let Some((names, values)) = record_fields(record) {
        let guess = *at;
        if guess < names.len() && *names.get_unchecked(guess) == name {
            *values.get_unchecked_mut(guess) = value;
            return;
        }
        for (i, &field_name) in names.iter().enumerate() {
            if ceq(field_name, name) {
                values[i] = value;
                *at = i;
                return;
            }
        }
    }
    crash!("record update: unknown field");
}

#[no_mangle]
#[inline]
pub unsafe extern "C" fn rt_access(record: u64, name: *const u8) -> u64 {
    if let Some((names, values)) = record_fields(record) {
        for (i, &field_name) in names.iter().enumerate() {
            if ceq(field_name, name) {
                return values[i];
            }
        }
    }
    crash!("record access: unknown field");
}

#[no_mangle]
#[inline]
pub unsafe extern "C" fn rt_ctor_arg(v: u64, i: i32) -> u64 {
    ctor_get(v, i as usize)
}

#[no_mangle]
#[inline]
pub unsafe extern "C" fn rt_tuple_item(v: u64, i: i32) -> u64 {
    match deref(v) {
        Value::Tuple(items) => items[i as usize],
        _ => {
            eprintln!("alm: not a tuple, found {}", variant_name(v));
            if std::env::var("ALM_CRASH_BT").is_ok() {
                eprintln!("{}", std::backtrace::Backtrace::force_capture());
            }
            crash!("not a tuple")
        }
    }
}

#[no_mangle]
#[inline]
pub unsafe extern "C" fn rt_list_head(v: u64) -> u64 {
    match deref(v) {
        Value::List { data, off, .. } => match deref(*data) {
            Value::LBack { buf, .. } => buf[*off as usize],
            _ => crash!("head of an empty list"),
        },
        _ => crash!("head of an empty list"),
    }
}

/// The typed backend's `modBy 0` crash — elm/core's kernel crashes here.
#[no_mangle]
pub unsafe extern "C" fn rt_mod_by_zero() -> u64 {
    crash!("modBy 0 is undefined");
}

#[no_mangle]
pub unsafe extern "C" fn rt_list_tail(v: u64) -> u64 {
    match deref(v) {
        // Within the chunk while it holds more than one element; else advance to
        // the next chunk. (A per-step view alloc here is why the bulk kernels
        // iterate the backing directly instead of via tail recursion.)
        Value::List { data, off, len, next } => {
            if *len > 1 {
                alloc(Value::List { data: *data, off: *off + 1, len: *len - 1, next: *next })
            } else {
                *next
            }
        }
        _ => crash!("tail of an empty list"),
    }
}

// TESTS

#[no_mangle]
#[inline]
pub unsafe extern "C" fn rt_is_true(v: u64) -> bool {
    !is_int(v) && matches!(deref(v), Value::Bool(true))
}

#[no_mangle]
#[inline]
pub unsafe extern "C" fn rt_is_ctor(v: u64, index: i32) -> bool {
    !is_int(v) && matches!(deref(v), Value::Ctor { index: i, .. } if *i == index as u32)
}

#[no_mangle]
#[inline]
pub unsafe extern "C" fn rt_is_bool(v: u64, b: bool) -> bool {
    !is_int(v) && matches!(deref(v), Value::Bool(x) if *x == b)
}

#[no_mangle]
#[inline]
pub unsafe extern "C" fn rt_is_int(v: u64, n: i64) -> bool {
    is_int(v) && int_val(v) == n
}

#[no_mangle]
#[inline]
pub unsafe extern "C" fn rt_is_chr(v: u64, c: i32) -> bool {
    !is_int(v) && matches!(deref(v), Value::Char(x) if *x == c as u32)
}

#[no_mangle]
pub unsafe extern "C" fn rt_is_str(v: u64, ptr: *const u8, len: i64) -> bool {
    if is_int(v) {
        return false;
    }
    match deref(v) {
        Value::Str(_) | Value::StrCat { .. } | Value::StrSlice { .. } => {
            let b = sbytes(v);
            b.len() == len as usize && b == std::slice::from_raw_parts(ptr, len as usize)
        }
        _ => false,
    }
}

#[no_mangle]
#[inline]
pub unsafe extern "C" fn rt_is_cons(v: u64) -> bool {
    !is_int(v) && matches!(deref(v), Value::List { .. })
}

#[no_mangle]
#[inline]
pub unsafe extern "C" fn rt_is_nil(v: u64) -> bool {
    !is_int(v) && matches!(deref(v), Value::Nil)
}

// CURRYING — the Rust twin of the JS F/A helpers.

type Fn1 = unsafe extern "C" fn(u64) -> u64;
type Fn2 = unsafe extern "C" fn(u64, u64) -> u64;
type Fn3 = unsafe extern "C" fn(u64, u64, u64) -> u64;
type Fn4 = unsafe extern "C" fn(u64, u64, u64, u64) -> u64;
type Fn5 = unsafe extern "C" fn(u64, u64, u64, u64, u64) -> u64;
type Fn6 = unsafe extern "C" fn(
    u64, u64, u64, u64, u64, u64,
) -> u64;
type Fn7 = unsafe extern "C" fn(
    u64, u64, u64, u64, u64, u64, u64,
) -> u64;
type Fn8 = unsafe extern "C" fn(
    u64, u64, u64, u64, u64, u64, u64, u64,
) -> u64;
type Fn9 = unsafe extern "C" fn(
    u64, u64, u64, u64, u64, u64, u64, u64,
    u64,
) -> u64;
type Fn10 = unsafe extern "C" fn(
    u64, u64, u64, u64, u64, u64, u64, u64,
    u64, u64,
) -> u64;
type Fn11 = unsafe extern "C" fn(
    u64, u64, u64, u64, u64, u64, u64, u64,
    u64, u64, u64,
) -> u64;
type Fn12 = unsafe extern "C" fn(
    u64, u64, u64, u64, u64, u64, u64, u64,
    u64, u64, u64, u64,
) -> u64;
type Fn13 = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type Fn14 = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type Fn15 = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type Fn16 = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type Fn17 = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type Fn18 = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type Fn19 = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type Fn20 = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type Fn21 = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type Fn22 = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type Fn23 = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type Fn24 = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type Fn25 = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type Fn26 = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type Fn27 = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type Fn28 = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type Fn29 = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type Fn30 = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type Fn31 = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type Fn32 = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type Fn33 = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type Fn34 = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type Fn35 = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type Fn36 = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type Fn37 = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type Fn38 = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type Fn39 = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type Fn40 = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type Fn41 = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type Fn42 = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type Fn43 = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type Fn44 = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type Fn45 = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type Fn46 = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type Fn47 = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type Fn48 = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type Fn49 = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type Fn50 = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type Fn51 = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type Fn52 = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type Fn53 = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type Fn54 = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type Fn55 = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type Fn56 = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type Fn57 = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type Fn58 = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type Fn59 = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type Fn60 = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type Fn61 = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type Fn62 = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type Fn63 = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
type Fn64 = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;

/// `call_fn` for the arguments at `a`: a function of up to four is called
/// here, without the table of every arity.
#[inline(always)]
unsafe fn call_few(func: *const (), arity: usize, a: *const u64) -> u64 {
    if !*std::ptr::addr_of!(FLAG_ARG_CHECK) {
        match arity {
            1 => return (std::mem::transmute::<_, Fn1>(func))(*a),
            2 => return (std::mem::transmute::<_, Fn2>(func))(*a, *a.add(1)),
            3 => return (std::mem::transmute::<_, Fn3>(func))(*a, *a.add(1), *a.add(2)),
            4 => {
                return (std::mem::transmute::<_, Fn4>(func))(*a, *a.add(1), *a.add(2), *a.add(3))
            }
            _ => {}
        }
    }
    call_fn(func, arity, std::slice::from_raw_parts(a, arity))
}

#[inline]
unsafe fn call_fn(func: *const (), arity: usize, a: &[u64]) -> u64 {
    // DIAG (ALM_ARG_CHECK=1): every application funnels through here —
    // validate each argument word (int-tagged, or a plausible heap pointer
    // with a sane discriminant) and abort with context on the first bad
    // one. Trampoline closures carry ONE raw typed-closure word as their
    // first (captured) argument; it is exempt.
    if *std::ptr::addr_of!(FLAG_ARG_CHECK) {
        let tramp = if let Some(set) = &*std::ptr::addr_of!(BOX_TRAMPS) {
            set.contains(&(func as usize))
        } else {
            false
        };
        // Heuristic upper bound on a live `Value`'s enum discriminant (its first
        // byte). A word that isn't a tagged int, is too small to be a pointer,
        // is misaligned, or whose tag exceeds this is almost certainly not a
        // Value. Diagnostic-only (ALM_ARG_CHECK); raise if `Value` grows past it.
        const MAX_VALUE_TAG: u8 = 40;
        for (i, &w) in a.iter().enumerate() {
            if tramp && i == 0 {
                continue;
            }
            let bad = !is_int(w)
                && !is_fimm(w)
                && (w < 0x1_0000 || w % 8 != 0 || (*(w as *const u8)) > MAX_VALUE_TAG);
            if bad {
                eprintln!(
                    "=== ALM ARG CHECK (call_fn): bad a[{}]={:#x} arity={} func={:#x} ===",
                    i, w, arity, func as usize
                );
                for (k, &v) in a.iter().enumerate() {
                    eprintln!("  a[{}] = {:#x}", k, v);
                }
                eprintln!("a[{}]'s first 6 words:", i);
                for k in 0..6u64 {
                    if w >= 0x7000_0000_0000 {
                        eprintln!("  (unmapped-looking; skipping reads)");
                        break;
                    }
                    let v = *((w + k * 8) as *const u64);
                    let is_tramp = if let Some(set) = &*std::ptr::addr_of!(BOX_TRAMPS) {
                        set.contains(&(v as usize))
                    } else {
                        false
                    };
                    eprintln!("  +{:#04x}: {:#018x}{}", k * 8, v, if is_tramp { "  <-- REGISTERED TRAMPOLINE" } else { "" });
                }
                eprintln!("call_fn's own addr for slide calc: {:#x}", call_fn as usize);
                // Fault on purpose so ALM_SEGV_DUMP prints registers (lr/fp
                // give the caller); abort() would bypass the handler's info.
                std::ptr::read_volatile(8 as *const u64);
                std::process::abort();
            }
        }
    }

    use std::mem::transmute;
    match arity {
        1 => (transmute::<_, Fn1>(func))(a[0]),
        2 => (transmute::<_, Fn2>(func))(a[0], a[1]),
        3 => (transmute::<_, Fn3>(func))(a[0], a[1], a[2]),
        4 => (transmute::<_, Fn4>(func))(a[0], a[1], a[2], a[3]),
        5 => (transmute::<_, Fn5>(func))(a[0], a[1], a[2], a[3], a[4]),
        6 => (transmute::<_, Fn6>(func))(a[0], a[1], a[2], a[3], a[4], a[5]),
        7 => (transmute::<_, Fn7>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6]),
        8 => (transmute::<_, Fn8>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7]),
        9 => (transmute::<_, Fn9>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8]),
        10 => (transmute::<_, Fn10>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9]),
        11 => (transmute::<_, Fn11>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10]),
        12 => (transmute::<_, Fn12>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11]),
        13 => (transmute::<_, Fn13>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12]),
        14 => (transmute::<_, Fn14>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13]),
        15 => (transmute::<_, Fn15>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13], a[14]),
        16 => (transmute::<_, Fn16>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15]),
        17 => (transmute::<_, Fn17>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15], a[16]),
        18 => (transmute::<_, Fn18>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15], a[16], a[17]),
        19 => (transmute::<_, Fn19>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15], a[16], a[17], a[18]),
        20 => (transmute::<_, Fn20>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15], a[16], a[17], a[18], a[19]),
        21 => (transmute::<_, Fn21>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15], a[16], a[17], a[18], a[19], a[20]),
        22 => (transmute::<_, Fn22>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15], a[16], a[17], a[18], a[19], a[20], a[21]),
        23 => (transmute::<_, Fn23>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15], a[16], a[17], a[18], a[19], a[20], a[21], a[22]),
        24 => (transmute::<_, Fn24>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15], a[16], a[17], a[18], a[19], a[20], a[21], a[22], a[23]),
        25 => (transmute::<_, Fn25>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15], a[16], a[17], a[18], a[19], a[20], a[21], a[22], a[23], a[24]),
        26 => (transmute::<_, Fn26>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15], a[16], a[17], a[18], a[19], a[20], a[21], a[22], a[23], a[24], a[25]),
        27 => (transmute::<_, Fn27>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15], a[16], a[17], a[18], a[19], a[20], a[21], a[22], a[23], a[24], a[25], a[26]),
        28 => (transmute::<_, Fn28>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15], a[16], a[17], a[18], a[19], a[20], a[21], a[22], a[23], a[24], a[25], a[26], a[27]),
        29 => (transmute::<_, Fn29>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15], a[16], a[17], a[18], a[19], a[20], a[21], a[22], a[23], a[24], a[25], a[26], a[27], a[28]),
        30 => (transmute::<_, Fn30>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15], a[16], a[17], a[18], a[19], a[20], a[21], a[22], a[23], a[24], a[25], a[26], a[27], a[28], a[29]),
        31 => (transmute::<_, Fn31>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15], a[16], a[17], a[18], a[19], a[20], a[21], a[22], a[23], a[24], a[25], a[26], a[27], a[28], a[29], a[30]),
        32 => (transmute::<_, Fn32>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15], a[16], a[17], a[18], a[19], a[20], a[21], a[22], a[23], a[24], a[25], a[26], a[27], a[28], a[29], a[30], a[31]),
        33 => (transmute::<_, Fn33>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15], a[16], a[17], a[18], a[19], a[20], a[21], a[22], a[23], a[24], a[25], a[26], a[27], a[28], a[29], a[30], a[31], a[32]),
        34 => (transmute::<_, Fn34>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15], a[16], a[17], a[18], a[19], a[20], a[21], a[22], a[23], a[24], a[25], a[26], a[27], a[28], a[29], a[30], a[31], a[32], a[33]),
        35 => (transmute::<_, Fn35>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15], a[16], a[17], a[18], a[19], a[20], a[21], a[22], a[23], a[24], a[25], a[26], a[27], a[28], a[29], a[30], a[31], a[32], a[33], a[34]),
        36 => (transmute::<_, Fn36>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15], a[16], a[17], a[18], a[19], a[20], a[21], a[22], a[23], a[24], a[25], a[26], a[27], a[28], a[29], a[30], a[31], a[32], a[33], a[34], a[35]),
        37 => (transmute::<_, Fn37>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15], a[16], a[17], a[18], a[19], a[20], a[21], a[22], a[23], a[24], a[25], a[26], a[27], a[28], a[29], a[30], a[31], a[32], a[33], a[34], a[35], a[36]),
        38 => (transmute::<_, Fn38>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15], a[16], a[17], a[18], a[19], a[20], a[21], a[22], a[23], a[24], a[25], a[26], a[27], a[28], a[29], a[30], a[31], a[32], a[33], a[34], a[35], a[36], a[37]),
        39 => (transmute::<_, Fn39>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15], a[16], a[17], a[18], a[19], a[20], a[21], a[22], a[23], a[24], a[25], a[26], a[27], a[28], a[29], a[30], a[31], a[32], a[33], a[34], a[35], a[36], a[37], a[38]),
        40 => (transmute::<_, Fn40>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15], a[16], a[17], a[18], a[19], a[20], a[21], a[22], a[23], a[24], a[25], a[26], a[27], a[28], a[29], a[30], a[31], a[32], a[33], a[34], a[35], a[36], a[37], a[38], a[39]),
        41 => (transmute::<_, Fn41>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15], a[16], a[17], a[18], a[19], a[20], a[21], a[22], a[23], a[24], a[25], a[26], a[27], a[28], a[29], a[30], a[31], a[32], a[33], a[34], a[35], a[36], a[37], a[38], a[39], a[40]),
        42 => (transmute::<_, Fn42>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15], a[16], a[17], a[18], a[19], a[20], a[21], a[22], a[23], a[24], a[25], a[26], a[27], a[28], a[29], a[30], a[31], a[32], a[33], a[34], a[35], a[36], a[37], a[38], a[39], a[40], a[41]),
        43 => (transmute::<_, Fn43>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15], a[16], a[17], a[18], a[19], a[20], a[21], a[22], a[23], a[24], a[25], a[26], a[27], a[28], a[29], a[30], a[31], a[32], a[33], a[34], a[35], a[36], a[37], a[38], a[39], a[40], a[41], a[42]),
        44 => (transmute::<_, Fn44>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15], a[16], a[17], a[18], a[19], a[20], a[21], a[22], a[23], a[24], a[25], a[26], a[27], a[28], a[29], a[30], a[31], a[32], a[33], a[34], a[35], a[36], a[37], a[38], a[39], a[40], a[41], a[42], a[43]),
        45 => (transmute::<_, Fn45>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15], a[16], a[17], a[18], a[19], a[20], a[21], a[22], a[23], a[24], a[25], a[26], a[27], a[28], a[29], a[30], a[31], a[32], a[33], a[34], a[35], a[36], a[37], a[38], a[39], a[40], a[41], a[42], a[43], a[44]),
        46 => (transmute::<_, Fn46>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15], a[16], a[17], a[18], a[19], a[20], a[21], a[22], a[23], a[24], a[25], a[26], a[27], a[28], a[29], a[30], a[31], a[32], a[33], a[34], a[35], a[36], a[37], a[38], a[39], a[40], a[41], a[42], a[43], a[44], a[45]),
        47 => (transmute::<_, Fn47>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15], a[16], a[17], a[18], a[19], a[20], a[21], a[22], a[23], a[24], a[25], a[26], a[27], a[28], a[29], a[30], a[31], a[32], a[33], a[34], a[35], a[36], a[37], a[38], a[39], a[40], a[41], a[42], a[43], a[44], a[45], a[46]),
        48 => (transmute::<_, Fn48>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15], a[16], a[17], a[18], a[19], a[20], a[21], a[22], a[23], a[24], a[25], a[26], a[27], a[28], a[29], a[30], a[31], a[32], a[33], a[34], a[35], a[36], a[37], a[38], a[39], a[40], a[41], a[42], a[43], a[44], a[45], a[46], a[47]),
        49 => (transmute::<_, Fn49>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15], a[16], a[17], a[18], a[19], a[20], a[21], a[22], a[23], a[24], a[25], a[26], a[27], a[28], a[29], a[30], a[31], a[32], a[33], a[34], a[35], a[36], a[37], a[38], a[39], a[40], a[41], a[42], a[43], a[44], a[45], a[46], a[47], a[48]),
        50 => (transmute::<_, Fn50>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15], a[16], a[17], a[18], a[19], a[20], a[21], a[22], a[23], a[24], a[25], a[26], a[27], a[28], a[29], a[30], a[31], a[32], a[33], a[34], a[35], a[36], a[37], a[38], a[39], a[40], a[41], a[42], a[43], a[44], a[45], a[46], a[47], a[48], a[49]),
        51 => (transmute::<_, Fn51>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15], a[16], a[17], a[18], a[19], a[20], a[21], a[22], a[23], a[24], a[25], a[26], a[27], a[28], a[29], a[30], a[31], a[32], a[33], a[34], a[35], a[36], a[37], a[38], a[39], a[40], a[41], a[42], a[43], a[44], a[45], a[46], a[47], a[48], a[49], a[50]),
        52 => (transmute::<_, Fn52>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15], a[16], a[17], a[18], a[19], a[20], a[21], a[22], a[23], a[24], a[25], a[26], a[27], a[28], a[29], a[30], a[31], a[32], a[33], a[34], a[35], a[36], a[37], a[38], a[39], a[40], a[41], a[42], a[43], a[44], a[45], a[46], a[47], a[48], a[49], a[50], a[51]),
        53 => (transmute::<_, Fn53>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15], a[16], a[17], a[18], a[19], a[20], a[21], a[22], a[23], a[24], a[25], a[26], a[27], a[28], a[29], a[30], a[31], a[32], a[33], a[34], a[35], a[36], a[37], a[38], a[39], a[40], a[41], a[42], a[43], a[44], a[45], a[46], a[47], a[48], a[49], a[50], a[51], a[52]),
        54 => (transmute::<_, Fn54>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15], a[16], a[17], a[18], a[19], a[20], a[21], a[22], a[23], a[24], a[25], a[26], a[27], a[28], a[29], a[30], a[31], a[32], a[33], a[34], a[35], a[36], a[37], a[38], a[39], a[40], a[41], a[42], a[43], a[44], a[45], a[46], a[47], a[48], a[49], a[50], a[51], a[52], a[53]),
        55 => (transmute::<_, Fn55>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15], a[16], a[17], a[18], a[19], a[20], a[21], a[22], a[23], a[24], a[25], a[26], a[27], a[28], a[29], a[30], a[31], a[32], a[33], a[34], a[35], a[36], a[37], a[38], a[39], a[40], a[41], a[42], a[43], a[44], a[45], a[46], a[47], a[48], a[49], a[50], a[51], a[52], a[53], a[54]),
        56 => (transmute::<_, Fn56>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15], a[16], a[17], a[18], a[19], a[20], a[21], a[22], a[23], a[24], a[25], a[26], a[27], a[28], a[29], a[30], a[31], a[32], a[33], a[34], a[35], a[36], a[37], a[38], a[39], a[40], a[41], a[42], a[43], a[44], a[45], a[46], a[47], a[48], a[49], a[50], a[51], a[52], a[53], a[54], a[55]),
        57 => (transmute::<_, Fn57>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15], a[16], a[17], a[18], a[19], a[20], a[21], a[22], a[23], a[24], a[25], a[26], a[27], a[28], a[29], a[30], a[31], a[32], a[33], a[34], a[35], a[36], a[37], a[38], a[39], a[40], a[41], a[42], a[43], a[44], a[45], a[46], a[47], a[48], a[49], a[50], a[51], a[52], a[53], a[54], a[55], a[56]),
        58 => (transmute::<_, Fn58>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15], a[16], a[17], a[18], a[19], a[20], a[21], a[22], a[23], a[24], a[25], a[26], a[27], a[28], a[29], a[30], a[31], a[32], a[33], a[34], a[35], a[36], a[37], a[38], a[39], a[40], a[41], a[42], a[43], a[44], a[45], a[46], a[47], a[48], a[49], a[50], a[51], a[52], a[53], a[54], a[55], a[56], a[57]),
        59 => (transmute::<_, Fn59>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15], a[16], a[17], a[18], a[19], a[20], a[21], a[22], a[23], a[24], a[25], a[26], a[27], a[28], a[29], a[30], a[31], a[32], a[33], a[34], a[35], a[36], a[37], a[38], a[39], a[40], a[41], a[42], a[43], a[44], a[45], a[46], a[47], a[48], a[49], a[50], a[51], a[52], a[53], a[54], a[55], a[56], a[57], a[58]),
        60 => (transmute::<_, Fn60>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15], a[16], a[17], a[18], a[19], a[20], a[21], a[22], a[23], a[24], a[25], a[26], a[27], a[28], a[29], a[30], a[31], a[32], a[33], a[34], a[35], a[36], a[37], a[38], a[39], a[40], a[41], a[42], a[43], a[44], a[45], a[46], a[47], a[48], a[49], a[50], a[51], a[52], a[53], a[54], a[55], a[56], a[57], a[58], a[59]),
        61 => (transmute::<_, Fn61>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15], a[16], a[17], a[18], a[19], a[20], a[21], a[22], a[23], a[24], a[25], a[26], a[27], a[28], a[29], a[30], a[31], a[32], a[33], a[34], a[35], a[36], a[37], a[38], a[39], a[40], a[41], a[42], a[43], a[44], a[45], a[46], a[47], a[48], a[49], a[50], a[51], a[52], a[53], a[54], a[55], a[56], a[57], a[58], a[59], a[60]),
        62 => (transmute::<_, Fn62>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15], a[16], a[17], a[18], a[19], a[20], a[21], a[22], a[23], a[24], a[25], a[26], a[27], a[28], a[29], a[30], a[31], a[32], a[33], a[34], a[35], a[36], a[37], a[38], a[39], a[40], a[41], a[42], a[43], a[44], a[45], a[46], a[47], a[48], a[49], a[50], a[51], a[52], a[53], a[54], a[55], a[56], a[57], a[58], a[59], a[60], a[61]),
        63 => (transmute::<_, Fn63>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15], a[16], a[17], a[18], a[19], a[20], a[21], a[22], a[23], a[24], a[25], a[26], a[27], a[28], a[29], a[30], a[31], a[32], a[33], a[34], a[35], a[36], a[37], a[38], a[39], a[40], a[41], a[42], a[43], a[44], a[45], a[46], a[47], a[48], a[49], a[50], a[51], a[52], a[53], a[54], a[55], a[56], a[57], a[58], a[59], a[60], a[61], a[62]),
        64 => (transmute::<_, Fn64>(func))(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15], a[16], a[17], a[18], a[19], a[20], a[21], a[22], a[23], a[24], a[25], a[26], a[27], a[28], a[29], a[30], a[31], a[32], a[33], a[34], a[35], a[36], a[37], a[38], a[39], a[40], a[41], a[42], a[43], a[44], a[45], a[46], a[47], a[48], a[49], a[50], a[51], a[52], a[53], a[54], a[55], a[56], a[57], a[58], a[59], a[60], a[61], a[62], a[63]),
        _ => crash!("function arity too large (max 64)"),
    }
}

#[no_mangle]
pub unsafe extern "C" fn rt_apply(mut f: u64, n: i32, mut args: *const u64) -> u64 {
    let mut n = n as usize;
    while n > 0 {
        let (func, arity, applied) = match deref(f) {
            Value::Closure { func, arity, applied, .. } => {
                (*func, *arity as usize, *applied as usize)
            }
            _ => crash!("applied a non-function"),
        };
        let missing = arity - applied;
        // A function nothing has been applied to yet, given all it takes: a
        // call through a value of a function that captures nothing, which is
        // what a call of a kernel function is. Its arguments are handed over
        // where they stand.
        if applied == 0 && n >= arity {
            f = call_few(func, arity, args);
            args = args.add(arity);
            n -= arity;
            continue;
        }
        let take = n.min(missing);
        // Build the argument list on the stack — closure application is
        // extremely hot, so this must not allocate, and it writes no more
        // than the words it hands on. Arity is bounded by call_fn's max (64;
        // a wide record alias constructor curried through a decode pipeline
        // can exceed 32 — elm-mastodon's entities).
        let mut buffer = std::mem::MaybeUninit::<[u64; 64]>::uninit();
        let all = buffer.as_mut_ptr() as *mut u64;
        if let Value::Closure { args: caps, .. } = deref(f) {
            copy_words(caps.as_ptr(), all, applied);
        }
        copy_words(args, all.add(applied), take);
        if take < missing {
            return rt_closure(func, arity as i32, (applied + take) as i32, all);
        }
        f = call_few(func, arity, all);
        args = args.add(take);
        n -= take;
    }
    f
}

/// Apply a one-argument call. Where that is all the function still takes
/// (nearly every call: this is what `List.map` and `foldl` do with theirs),
/// the function is called here, on what it captured and the argument, with no
/// array made of them and no question of how many are left over.
#[inline(always)]
unsafe fn ap1(f: u64, a: u64) -> u64 {
    if let Value::Closure { func, arity, applied, args } = deref(f) {
        if !*std::ptr::addr_of!(FLAG_ARG_CHECK) {
            let (func, caps) = (*func, args.as_ptr());
            match (*arity, *applied) {
                (1, 0) => return (std::mem::transmute::<_, Fn1>(func))(a),
                (2, 1) => return (std::mem::transmute::<_, Fn2>(func))(*caps, a),
                (3, 2) => return (std::mem::transmute::<_, Fn3>(func))(*caps, *caps.add(1), a),
                (4, 3) => {
                    return (std::mem::transmute::<_, Fn4>(func))(
                        *caps,
                        *caps.add(1),
                        *caps.add(2),
                        a,
                    )
                }
                _ => {}
            }
        }
        // Fewer than a function nothing was applied to takes (`max 0`, the
        // `f >> g` that is `composeR f g`): the closure of it and this.
        if *applied == 0 && *arity > 1 {
            return rt_closure1(*func, *arity as i32, a);
        }
    }
    rt_apply(f, 1, [a].as_ptr())
}

#[inline(always)]
unsafe fn ap2(f: u64, a: u64, b: u64) -> u64 {
    if let Value::Closure { func, arity, applied, args } = deref(f) {
        if !*std::ptr::addr_of!(FLAG_ARG_CHECK) {
            let (func, caps) = (*func, args.as_ptr());
            match (*arity, *applied) {
                (2, 0) => return (std::mem::transmute::<_, Fn2>(func))(a, b),
                (3, 1) => return (std::mem::transmute::<_, Fn3>(func))(*caps, a, b),
                (4, 2) => {
                    return (std::mem::transmute::<_, Fn4>(func))(*caps, *caps.add(1), a, b)
                }
                _ => {}
            }
        }
        if *applied == 0 && *arity > 2 {
            return rt_closure2(*func, *arity as i32, a, b);
        }
    }
    rt_apply(f, 2, [a, b].as_ptr())
}

#[inline(always)]
unsafe fn ap3(f: u64, a: u64, b: u64, c: u64) -> u64 {
    if let Value::Closure { func, arity, applied, args } = deref(f) {
        if !*std::ptr::addr_of!(FLAG_ARG_CHECK) {
            let (func, caps) = (*func, args.as_ptr());
            match (*arity, *applied) {
                (3, 0) => return (std::mem::transmute::<_, Fn3>(func))(a, b, c),
                (4, 1) => return (std::mem::transmute::<_, Fn4>(func))(*caps, a, b, c),
                _ => {}
            }
        }
    }
    rt_apply(f, 3, [a, b, c].as_ptr())
}

/// What generated code calls a function value with, for one, two and three
/// arguments, where it does not call the function itself.
#[no_mangle]
pub unsafe extern "C" fn rt_apply1(f: u64, a: u64) -> u64 {
    ap1(f, a)
}

#[no_mangle]
pub unsafe extern "C" fn rt_apply2(f: u64, a: u64, b: u64) -> u64 {
    ap2(f, a, b)
}

#[no_mangle]
pub unsafe extern "C" fn rt_apply3(f: u64, a: u64, b: u64, c: u64) -> u64 {
    ap3(f, a, b, c)
}

// NUMBERS
//
// Elm number literals are polymorphic and the IR is untyped, so an
// Int-boxed literal can flow into a Float operation. Float ops coerce with
// `num`, and int/float dispatch treats "either side is a float" as float
// (matching JS, where every number is a double).

// Arithmetic and comparisons: a tiny inlinable fast path for the common
// case of two integers, with the float handling pushed out-of-line so LLVM
// inlines the hot path into generated code. The fast path goes through
// `int_val`/`mk_int` so it is correct for both the unboxed (host) and boxed
// (wasm) integer representations.

// One inlinable comparison operator: int fast path, else `value_cmp`.
macro_rules! cmp_op {
    ($name:ident, $op:tt) => {
        #[no_mangle]
        #[inline]
        pub unsafe extern "C" fn $name(a: u64, b: u64) -> u64 {
            if is_int(a) && is_int(b) {
                return rt_bool(int_val(a) $op int_val(b));
            }
            // Two numbers, a Float among them: the comparison of the two
            // doubles, which is what JavaScript's is — through `value_cmp`
            // a NaN compared as equal to everything, and `nan <= 1` was True.
            if is_num(a) && is_num(b) {
                return rt_bool(num(a) $op num(b));
            }
            rt_bool(value_cmp(a, b) $op 0)
        }
    };
}

// One inlinable arithmetic operator: wrapping-int fast path, float out-of-line.
macro_rules! arith_op {
    ($name:ident, $slow:ident, $wrapping:ident, $op:tt) => {
        #[no_mangle]
        #[inline]
        pub unsafe extern "C" fn $name(a: u64, b: u64) -> u64 {
            if is_int(a) && is_int(b) {
                return mk_int(int_val(a).$wrapping(int_val(b)));
            }
            $slow(a, b)
        }
        #[inline(never)]
        unsafe fn $slow(a: u64, b: u64) -> u64 {
            rt_float(num(a) $op num(b))
        }
    };
}

arith_op!(rt_add, rt_add_slow, wrapping_add, +);
arith_op!(rt_sub, rt_sub_slow, wrapping_sub, -);
arith_op!(rt_mul, rt_mul_slow, wrapping_mul, *);

#[no_mangle]
#[inline]
pub unsafe extern "C" fn rt_fdiv(a: u64, b: u64) -> u64 {
    rt_float(num(a) / num(b))
}

#[no_mangle]
#[inline]
pub unsafe extern "C" fn rt_idiv(a: u64, b: u64) -> u64 {
    // Match Elm's JS semantics: x // 0 == 0.
    let d = as_int(b);
    if d == 0 {
        rt_int(0)
    } else {
        rt_int(as_int(a) / d)
    }
}

#[no_mangle]
#[inline]
pub unsafe extern "C" fn rt_pow(a: u64, b: u64) -> u64 {
    if is_float(a) || is_float(b) {
        rt_float(num(a).powf(num(b)))
    } else {
        rt_int((as_int(a) as f64).powf(as_int(b) as f64) as i64)
    }
}

#[no_mangle]
#[inline]
pub unsafe extern "C" fn rt_neg(a: u64) -> u64 {
    if is_float(a) {
        rt_float(-num(a))
    } else {
        rt_int(-as_int(a))
    }
}

// EQUALITY AND ORDERING

#[inline]
/// Structural equality of two JSON trees, matching how JS `==`
/// (`_Utils_eq`) compares the raw values a `Json.*.Value` wraps: arrays
/// element-wise, objects by key/value with keys matched by name (order
/// independent).
unsafe fn json_eq(a: &JsonValue, b: &JsonValue) -> bool {
    use JsonValue::*;
    match (a, b) {
        (Null, Null) => true,
        (JArray(x), JArray(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(p, q)| json_word_eq(*p, *q))
        }
        (JObject(x), JObject(y)) => {
            x.len() == y.len()
                && x.iter().all(|(k, v)| {
                    let key = str_slice(*k);
                    y.iter()
                        .find(|(k2, _)| str_slice(*k2) == key)
                        .map_or(false, |(_, v2)| json_word_eq(*v, *v2))
                })
        }
        _ => false,
    }
}

/// Whether two JSON values are the same. They may be of any two kinds, which
/// two values `value_eq` is given are not: it takes them to have one type.
unsafe fn json_word_eq(a: u64, b: u64) -> bool {
    match (jkind(a), jkind(b)) {
        (JKind::Null, JKind::Null) => true,
        (JKind::Bool(x), JKind::Bool(y)) => x == y,
        (JKind::Int(_) | JKind::Float(_), JKind::Int(_) | JKind::Float(_)) => num(a) == num(b),
        (JKind::Str, JKind::Str) => sbytes(a) == sbytes(b),
        (JKind::Array(_), JKind::Array(_)) | (JKind::Object(_), JKind::Object(_)) => value_eq(a, b),
        // Embedded Elm values (HtmlAsJson taggers/decoders): same notion of
        // equality as any function/opaque value.
        (JKind::Opaque, JKind::Opaque) => value_eq(a, b),
        _ => false,
    }
}

unsafe fn value_eq(a: u64, b: u64) -> bool {
    // Numbers first: this also handles a polymorphic-literal Int flowing
    // into a Float comparison (immediate int vs boxed float).
    if is_num(a) && is_num(b) {
        return num(a) == num(b);
    }
    if a == b {
        return true;
    }
    if is_int(a) || is_int(b) || is_fimm(a) || is_fimm(b) {
        // One side is a number held in the word, the other a non-number
        // pointer: two JSON values (`Encode.float 1.5 == Encode.string "a"`).
        return false;
    }
    match (deref(a), deref(b)) {
        (Value::Char(x), Value::Char(y)) => x == y,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Unit, Value::Unit) => true,
        (
            Value::Str(_) | Value::StrCat { .. } | Value::StrSlice { .. },
            Value::Str(_) | Value::StrCat { .. } | Value::StrSlice { .. },
        ) => sbytes(a) == sbytes(b),
        // `Json.Encode.Value`/`Json.Decode.Value` wrap raw JS values in Elm, so
        // `==` compares them structurally (deep-equal, with object keys matched
        // by name regardless of order — matching JS `_Utils_eq`).
        (Value::Json(x), Value::Json(y)) => json_eq(x, y),
        (Value::Nil, Value::Nil) => true,
        // Chunk boundaries are not part of a list's identity, so compare the
        // logical element sequences (a cons-built list equals a dense one).
        (Value::List { .. }, Value::List { .. }) => {
            let (xs, ys) = (to_vec(a), to_vec(b));
            xs.len() == ys.len() && xs.iter().zip(&ys).all(|(&p, &q)| value_eq(p, q))
        }
        (Value::Ctor { index: i1, argc: n1, .. }, Value::Ctor { index: i2, argc: n2, .. }) => {
            i1 == i2 && n1 == n2 && (0..*n1 as usize).all(|i| value_eq(ctor_get(a, i), ctor_get(b, i)))
        }
        (Value::Tuple(x), Value::Tuple(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(&p, &q)| value_eq(p, q))
        }
        (Value::Record { names: a_names, .. }, Value::Record { names: b_names, .. }) => {
            let same_shape = a_names == b_names;
            let (Some((names, values)), Some((_, others))) = (record_fields(a), record_fields(b)) else {
                return false;
            };
            if same_shape {
                // Field for field: they are in the same places.
                values.iter().zip(others.iter()).all(|(&p, &q)| value_eq(p, q))
            } else {
                names.iter().zip(values.iter()).all(|(&name, &value)| value_eq(value, rt_access(b, name)))
            }
        }
        // Dict/Set are balanced trees whose shape isn't canonical (same
        // contents, different rotations), so compare by in-order contents.
        (Value::Dict(x), Value::Dict(y)) => {
            if tsize(*x) != tsize(*y) {
                return false;
            }
            let (mut px, mut py) = (Vec::new(), Vec::new());
            tcollect(*x, &mut px);
            tcollect(*y, &mut py);
            px.iter()
                .zip(&py)
                .all(|((k1, v1), (k2, v2))| value_eq(*k1, *k2) && value_eq(*v1, *v2))
        }
        (Value::Set(x), Value::Set(y)) => {
            if tsize(*x) != tsize(*y) {
                return false;
            }
            let (mut px, mut py) = (Vec::new(), Vec::new());
            tcollect(*x, &mut px);
            tcollect(*y, &mut py);
            px.iter().zip(&py).all(|((k1, _), (k2, _))| value_eq(*k1, *k2))
        }
        (Value::Array { len: lx, .. }, Value::Array { len: ly, .. }) => {
            if lx != ly {
                return false;
            }
            let (px, py) = (arr_elems(a), arr_elems(b));
            px.iter().zip(&py).all(|(&p, &q)| value_eq(p, q))
        }
        (Value::Deque(x), Value::Deque(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(&p, &q)| value_eq(p, q))
        }
        (Value::Bytes(x), Value::Bytes(y)) => x == y,
        // linear-algebra vectors/matrices: element-wise float equality,
        // matching JS `_Utils_eq` over Float64Array contents.
        (Value::Floats(x), Value::Floats(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(p, q)| p == q)
        }
        // Functions: Elm's `==` short-circuits to `true` for the same function
        // reference (and errors otherwise). Native builds a fresh closure value
        // per reference, so pointer identity of the closure value fails even for
        // the same source function; compare by the underlying function pointer
        // plus the already-applied capture *words* by raw identity. The captures
        // of a boxed closure are raw pointers (e.g. a wrapped typed closure),
        // not uniform values, so they must NOT be recursed into with `value_eq`
        // — raw-word equality is both safe and the right notion of "same
        // reference". Canonical top-level-function closures (a shared global)
        // make this hold for e.g. a shared `Dict`/model comparator.
        (
            Value::Closure { func: f1, applied: n1, args: a1, .. },
            Value::Closure { func: f2, applied: n2, args: a2, .. },
        ) => f1 == f2 && n1 == n2 && a1[..*n1 as usize] == a2[..*n2 as usize],
        _ => false,
    }
}

#[inline]
unsafe fn value_cmp(a: u64, b: u64) -> i32 {
    // Two tagged ints: compare directly as i64 — no f64 round-trip (which also
    // lost precision past 2^53). The hottest comparison (Dict/Set/sort keys).
    if is_int(a) && is_int(b) {
        let (x, y) = (int_val(a), int_val(b));
        return (x > y) as i32 - (x < y) as i32;
    }
    if is_num(a) && is_num(b) {
        let (x, y) = (num(a), num(b));
        return if x < y {
            -1
        } else if x > y {
            1
        } else {
            0
        };
    }
    match (deref(a), deref(b)) {
        (Value::Char(x), Value::Char(y)) => (*x as i64 - *y as i64).signum() as i32,
        (
            Value::Str(_) | Value::StrCat { .. } | Value::StrSlice { .. },
            Value::Str(_) | Value::StrCat { .. } | Value::StrSlice { .. },
        ) => match sbytes(a).cmp(sbytes(b)) {
            std::cmp::Ordering::Less => -1,
            std::cmp::Ordering::Equal => 0,
            std::cmp::Ordering::Greater => 1,
        },
        (Value::Nil, Value::Nil) => 0,
        (Value::Nil, Value::List { .. }) => -1,
        (Value::List { .. }, Value::Nil) => 1,
        (Value::List { .. }, Value::List { .. }) => {
            // Lexicographic in Elm order (head first); chunk-agnostic.
            let (xs, ys) = (to_vec(a), to_vec(b));
            for (&p, &q) in xs.iter().zip(&ys) {
                let c = value_cmp(p, q);
                if c != 0 {
                    return c;
                }
            }
            (xs.len() as i32 - ys.len() as i32).signum()
        }
        (Value::Tuple(x), Value::Tuple(y)) => {
            for (&p, &q) in x.iter().zip(y) {
                let c = value_cmp(p, q);
                if c != 0 {
                    return c;
                }
            }
            0
        }
        _ => crash!("cannot order these values"),
    }
}

// The two-integer case is a fast path through `int_val` (correct for both
// the unboxed and boxed representations), with structural eq/cmp out-of-line.

#[no_mangle]
#[inline]
pub unsafe extern "C" fn rt_eq(a: u64, b: u64) -> u64 {
    if is_int(a) && is_int(b) {
        return rt_bool(int_val(a) == int_val(b));
    }
    rt_bool(value_eq(a, b))
}
#[no_mangle]
#[inline]
pub unsafe extern "C" fn rt_neq(a: u64, b: u64) -> u64 {
    if is_int(a) && is_int(b) {
        return rt_bool(int_val(a) != int_val(b));
    }
    rt_bool(!value_eq(a, b))
}
cmp_op!(rt_lt, <);
cmp_op!(rt_le, <=);
cmp_op!(rt_gt, >);
cmp_op!(rt_ge, >=);

// APPEND — strings and lists.

#[no_mangle]
pub unsafe extern "C" fn rt_append_n(n: i32, items: *const u64) -> u64 {
    // `a ++ b ++ c`, all its operands at once: short strings make one string
    // in one allocation, where appending them two at a time made n - 1.
    let items = std::slice::from_raw_parts(items, n as usize);
    if is_str_value(items[0]) {
        let total: usize = items.iter().map(|&item| str_len_bytes(item)).sum();
        if total <= 64 {
            return mkstr_with(total, |out| {
                let mut at = 0;
                for &item in items {
                    let part = sbytes(item);
                    out[at..at + part.len()].copy_from_slice(part);
                    at += part.len();
                }
            });
        }
    }
    let mut all = items[items.len() - 1];
    for &item in items[..items.len() - 1].iter().rev() {
        all = rt_append(item, all);
    }
    all
}

#[no_mangle]
pub unsafe extern "C" fn rt_append(a: u64, b: u64) -> u64 {
    match deref(a) {
        Value::Str(_) | Value::StrCat { .. } | Value::StrSlice { .. } => {
            let (la, lb) = (str_len_bytes(a), str_len_bytes(b));
            if la == 0 {
                return b;
            }
            if lb == 0 {
                return a;
            }
            // Short result: concatenate eagerly (a rope node costs more than
            // the copy). Long result: O(1) rope node, flattened on first read.
            if la + lb <= 64 {
                mkstr_of(&[sbytes(a), sbytes(b)])
            } else {
                alloc(Value::StrCat { left: a, right: b, len: la + lb })
            }
        }
        Value::Nil => b,
        Value::List { .. } => list_append(a, b),
        _ => {
            eprintln!("alm: ++ on a non-appendable, found {}", variant_name(a));
            if std::env::var("ALM_CRASH_BT").is_ok() {
                eprintln!("{}", std::backtrace::Backtrace::force_capture());
            }
            crash!("++ on a non-appendable")
        }
    }
}

// BUILTIN CTOR HELPERS — indices match `builtins.rs`:
// Just=0/Nothing=1, Ok=0/Err=1, LT=0/EQ=1/GT=2.

unsafe fn just(v: u64) -> u64 {
    ctor1(b"Just\0".as_ptr(), 0, v)
}
unsafe fn res_ok(v: u64) -> u64 {
    ctor1(b"Ok\0".as_ptr(), 0, v)
}
unsafe fn res_err(v: u64) -> u64 {
    ctor1(b"Err\0".as_ptr(), 1, v)
}
unsafe fn is_ctor0(v: u64) -> bool {
    matches!(deref(v), Value::Ctor { index: 0, .. })
}
unsafe fn pair(a: u64, b: u64) -> u64 {
    tuple_of(&[a, b])
}

// FLOAT FORMATTING — Rust's shortest round-tripping decimal matches JS
// `String(n)` for all non-exponential magnitudes (the range Elm programs
// use); NaN/Infinity/-0 are special-cased to Elm's spellings.

fn fmt_float(x: f64) -> String {
    if x.is_nan() {
        return "NaN".to_string();
    }
    if x.is_infinite() {
        return if x < 0.0 { "-Infinity" } else { "Infinity" }.to_string();
    }
    if x == 0.0 {
        return "0".to_string();
    }
    // Match JS/Elm `String(x)` (ECMAScript Number::toString): Rust's `{}` never
    // uses exponential notation (so 1e21 -> "1000…", 1e-7 -> "0.0000001"), but JS
    // does past certain magnitudes. Extract the shortest round-tripping digits +
    // base-10 exponent (both Rust `{:e}` and JS use the unique shortest form, so
    // the digits agree), then apply the spec's notation rules.
    let neg = x < 0.0;
    let sci = format!("{:e}", x.abs()); // e.g. "1.2345e3", "5e0", "1e-7"
    let (mantissa, exp_str) = sci.split_once('e').expect("`{:e}` always has 'e'");
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let k = digits.len() as i32; // significant-digit count
    let n = exp_str.parse::<i32>().expect("exponent") + 1; // decimal point position
    let body = if k <= n && n <= 21 {
        // Integer: all digits, then (n-k) trailing zeros.
        format!("{}{}", digits, "0".repeat((n - k) as usize))
    } else if 0 < n && n <= 21 {
        // Point falls inside the digits.
        format!("{}.{}", &digits[..n as usize], &digits[n as usize..])
    } else if -6 < n && n <= 0 {
        // Small: "0." then (-n) leading zeros then the digits.
        format!("0.{}{}", "0".repeat((-n) as usize), digits)
    } else {
        // Exponential (n > 21 or n <= -6).
        let e = n - 1;
        let (esign, eabs) = if e >= 0 { ("+", e) } else { ("-", -e) };
        if k == 1 {
            format!("{}e{}{}", digits, esign, eabs)
        } else {
            format!("{}.{}e{}{}", &digits[..1], &digits[1..], esign, eabs)
        }
    };
    if neg {
        format!("-{body}")
    } else {
        body
    }
}

// BASICS

unsafe extern "C" fn basics_identity(a: u64) -> u64 {
    a
}
unsafe extern "C" fn basics_always(a: u64, _b: u64) -> u64 {
    a
}
unsafe extern "C" fn basics_not(b: u64) -> u64 {
    rt_bool(!rt_is_true(b))
}
unsafe extern "C" fn basics_xor(a: u64, b: u64) -> u64 {
    rt_bool(rt_is_true(a) != rt_is_true(b))
}
// `&&` / `||` as point-free function values (`Basics.and` / `Basics.or`, e.g.
// `List.map2 and xs ys`). Total — no short-circuit is observable in Elm.
unsafe extern "C" fn basics_and(a: u64, b: u64) -> u64 {
    rt_bool(rt_is_true(a) && rt_is_true(b))
}
unsafe extern "C" fn basics_or(a: u64, b: u64) -> u64 {
    rt_bool(rt_is_true(a) || rt_is_true(b))
}
#[export_name = "rtb$Basics$modBy"]
unsafe extern "C" fn basics_mod_by(m: u64, n: u64) -> u64 {
    let m = as_int(m);
    if m == 0 {
        // elm/core's kernel CRASHES on modBy 0 (unlike remainderBy, whose
        // NaN result flows on) — match it.
        crash!("modBy 0 is undefined");
    }
    if m == -1 {
        // i64::MIN % -1 overflows in Rust; x mod -1 == 0 for every x.
        return rt_int(0);
    }
    let mut r = as_int(n) % m;
    if (r > 0 && m < 0) || (r < 0 && m > 0) {
        r += m;
    }
    rt_int(r)
}
#[export_name = "rtb$Basics$remainderBy"]
unsafe extern "C" fn basics_remainder_by(m: u64, n: u64) -> u64 {
    let m = as_int(m);
    if m == 0 {
        // JS: n % 0 is NaN, which every later comparison treats as false —
        // 0 reproduces that comparison behavior in i64 (select-list's fuzz
        // tests do `remainderBy (List.length xs) n` on possibly-empty xs).
        return rt_int(0);
    }
    if m == -1 {
        // i64::MIN % -1 overflows in Rust; the result is 0 for every x.
        return rt_int(0);
    }
    rt_int(as_int(n) % m)
}
unsafe extern "C" fn basics_abs(a: u64) -> u64 {
    if is_float(a) {
        rt_float(num(a).abs())
    } else {
        rt_int(as_int(a).abs())
    }
}
unsafe extern "C" fn basics_min(a: u64, b: u64) -> u64 {
    if value_cmp(a, b) < 0 {
        a
    } else {
        b
    }
}
unsafe extern "C" fn basics_max(a: u64, b: u64) -> u64 {
    // Elm `max a b = if a < b then b else a`: pick `a` unless a < b, i.e. when
    // cmp >= 0. On a tie/NaN (cmp == 0) that means `a`, matching JS.
    if value_cmp(a, b) >= 0 {
        a
    } else {
        b
    }
}
#[export_name = "rtb$Basics$clamp"]
unsafe extern "C" fn basics_clamp(lo: u64, hi: u64, x: u64) -> u64 {
    if value_cmp(x, lo) < 0 {
        lo
    } else if value_cmp(x, hi) > 0 {
        hi
    } else {
        x
    }
}
unsafe extern "C" fn basics_compare(a: u64, b: u64) -> u64 {
    match value_cmp(a, b) {
        c if c < 0 => LT.get(),
        c if c > 0 => GT.get(),
        _ => EQ.get(),
    }
}
unsafe extern "C" fn basics_to_float(n: u64) -> u64 {
    rt_float(num(n))
}
/// Convert a float to the integer word, clamped to the representable tagged
/// range. Ints are 63-bit tagged immediates (`(n << 1) | 1`), so a value at or
/// beyond ±2^62 overflows the tag bit and wraps to garbage. `Basics.round (1 /
/// 0)` is a real idiom (elm-review's `infinity : Int` sentinel): on JS
/// `round Infinity` stays `Infinity` and compares larger than every real value,
/// so clamp to the tagged max/min to preserve that ordering rather than wrap.
#[inline]
fn f64_to_int_word(f: f64) -> i64 {
    const HI: f64 = (1i64 << 62) as f64 - 1.0;
    const LO: f64 = -((1i64 << 62) as f64);
    if f.is_nan() {
        0
    } else if f >= HI {
        (1i64 << 62) - 1
    } else if f <= LO {
        -(1i64 << 62)
    } else {
        f as i64
    }
}
unsafe extern "C" fn basics_round(x: u64) -> u64 {
    // Math.round: half rounds toward +infinity.
    rt_int(f64_to_int_word((num(x) + 0.5).floor()))
}
unsafe extern "C" fn basics_floor(x: u64) -> u64 {
    rt_int(f64_to_int_word(num(x).floor()))
}
unsafe extern "C" fn basics_ceiling(x: u64) -> u64 {
    rt_int(f64_to_int_word(num(x).ceil()))
}
unsafe extern "C" fn basics_truncate(x: u64) -> u64 {
    rt_int(f64_to_int_word(num(x)))
}
unsafe extern "C" fn basics_sqrt(x: u64) -> u64 {
    rt_float(num(x).sqrt())
}
unsafe extern "C" fn basics_log_base(base: u64, x: u64) -> u64 {
    rt_float(num(x).ln() / num(base).ln())
}
// `<<` and `>>` differ only in argument order (note the swapped `f`/`g`
// parameters); both compute `g (f x)`, so the bodies are intentionally
// identical. They stay separate functions to keep their distinct kernel
// symbols.
unsafe extern "C" fn basics_compose_l(g: u64, f: u64, x: u64) -> u64 {
    ap1(g, ap1(f, x))
}
unsafe extern "C" fn basics_compose_r(f: u64, g: u64, x: u64) -> u64 {
    ap1(g, ap1(f, x))
}
unsafe extern "C" fn basics_ap_l(f: u64, x: u64) -> u64 {
    ap1(f, x)
}
unsafe extern "C" fn basics_ap_r(x: u64, f: u64) -> u64 {
    ap1(f, x)
}
unsafe extern "C" fn basics_never(_n: u64) -> u64 {
    crash!("Basics.never was called (this is impossible in well-typed code)");
}

// LIST

/// The most room `++` leaves free in front of a new chunk.
const APPEND_SLACK: usize = 64;

/// `a ++ b` for a non-empty `a`: `b` is shared, never copied, and `a`'s
/// elements are copied once, as a block.
///
/// They go into the unused front of `b`'s backing when `b` owns that front and
/// there is room — the rule by which `cons` extends a list in place — and into
/// a new chunk that links to `b` otherwise. The room left in front of a new
/// chunk doubles with the chunk it is put before, up to `APPEND_SLACK`, so a
/// list built a piece at a time comes out in chunks of about that size. This
/// consed `a`'s elements onto `b` one by one: an allocation for each.
unsafe fn list_append(a: u64, b: u64) -> u64 {
    let Value::List { data, off, len, next } = deref(b) else { return a };
    let (data, off, len, next) = (*data, *off as usize, *len as usize, *next);
    let n = list_len(a);
    if n == 0 {
        return b;
    }
    let fits = matches!(deref(data), Value::LBack { hd, .. } if *hd as usize == off && off >= n);
    if fits {
        // Raw pointers: `a` may be a view of this very backing.
        let Value::LBack { hd, buf } = deref_mut(data) else { return a };
        let mut dst = buf.as_mut_ptr().add(off - n);
        let mut cur = a;
        while let Value::List { data: from, off: from_off, len: from_len, next: from_next } = deref(cur) {
            if let Value::LBack { buf: from_buf, .. } = deref(*from) {
                std::ptr::copy(from_buf.as_ptr().add(*from_off as usize), dst, *from_len as usize);
                dst = dst.add(*from_len as usize);
            }
            cur = *from_next;
        }
        *hd = (off - n) as u32;
        return alloc(Value::List { data, off: (off - n) as u32, len: (len + n) as u32, next });
    }
    let slack = (len * 2).min(APPEND_SLACK);
    // Reserved before anything is borrowed from `a` (see `list_each`).
    let mut buf: Vec<u64> = Vec::with_capacity(slack + n);
    buf.resize(slack, 0);
    list_extend(&mut buf, a);
    let chunk = alloc(Value::LBack { hd: slack as u32, buf });
    alloc(Value::List { data: chunk, off: slack as u32, len: n as u32, next: b })
}

unsafe extern "C" fn list_singleton(x: u64) -> u64 {
    list_from_vec(vec![x])
}
#[export_name = "rtb$List$repeat"]
unsafe extern "C" fn list_repeat(n: u64, x: u64) -> u64 {
    list_from_vec(vec![x; as_int(n).max(0) as usize])
}
#[export_name = "rtb$List$range"]
unsafe extern "C" fn list_range(lo: u64, hi: u64) -> u64 {
    let (lo, hi) = (as_int(lo), as_int(hi));
    if hi < lo {
        return nil();
    }
    list_from_vec((lo..=hi).map(mk_int).collect())
}
#[export_name = "rtb$List$map"]
unsafe extern "C" fn list_map(f: u64, xs: u64) -> u64 {
    let mut out: Vec<u64> = Vec::with_capacity(list_len(xs));
    let f = Call1::of(f);
    list_each(xs, |x| {
        out.push(f.call(x));
        true
    });
    list_from_vec(out)
}
#[export_name = "rtb$List$indexedMap"]
unsafe extern "C" fn list_indexed_map(f: u64, xs: u64) -> u64 {
    let mut out: Vec<u64> = Vec::with_capacity(list_len(xs));
    list_each(xs, |x| {
        out.push(ap2(f, mk_int(out.len() as i64), x));
        true
    });
    list_from_vec(out)
}
#[export_name = "rtb$List$foldl"]
unsafe extern "C" fn list_foldl(f: u64, mut acc: u64, xs: u64) -> u64 {
    let f = Call2::of(f);
    list_each(xs, |x| {
        acc = f.call(x, acc);
        true
    });
    acc
}
#[export_name = "rtb$List$foldr"]
unsafe extern "C" fn list_foldr(f: u64, mut acc: u64, xs: u64) -> u64 {
    // Right fold visits last-to-first. One chunk is read where it is (see
    // `list_each` for why through `data` each time); several are gathered.
    if let Value::List { data, off, len, next } = deref(xs) {
        if rt_is_nil(*next) {
            let (data, off, len) = (*data, *off as usize, *len as usize);
            for i in (off..off + len).rev() {
                let Value::LBack { buf, .. } = deref(data) else { break };
                acc = ap2(f, buf[i], acc);
            }
            return acc;
        }
    }
    for &x in to_vec(xs).iter().rev() {
        acc = ap2(f, x, acc);
    }
    acc
}
#[export_name = "rtb$List$filter"]
unsafe extern "C" fn list_filter(is_good: u64, xs: u64) -> u64 {
    let mut out: Vec<u64> = Vec::new();
    // There is one `True`, and generated code answers with it.
    let (is_good, yes) = (Call1::of(is_good), tru());
    list_each(xs, |x| {
        if is_good.call(x) == yes {
            out.push(x);
        }
        true
    });
    list_from_vec(out)
}
#[export_name = "rtb$List$filterMap"]
unsafe extern "C" fn list_filter_map(f: u64, xs: u64) -> u64 {
    let mut out: Vec<u64> = Vec::new();
    let f = Call1::of(f);
    list_each(xs, |x| {
        let m = f.call(x);
        if is_ctor0(m) {
            out.push(rt_ctor_arg(m, 0));
        }
        true
    });
    list_from_vec(out)
}
#[export_name = "rtb$List$length"]
unsafe extern "C" fn list_length(xs: u64) -> u64 {
    rt_int(list_len(xs) as i64)
}
#[export_name = "rtb$List$reverse"]
unsafe extern "C" fn list_reverse(xs: u64) -> u64 {
    let mut v = to_vec(xs);
    v.reverse();
    list_from_vec(v)
}
#[export_name = "rtb$List$member"]
unsafe extern "C" fn list_member(y: u64, xs: u64) -> u64 {
    // An Int is the one that is looked for if it is the same word, and is
    // not if it is another Int: no need to ask what either is, which is what
    // `value_eq` begins by doing. Anything else (a Float that is that whole
    // number, among them) is its to say.
    if is_int(y) {
        return rt_bool(!list_each(xs, |x| x != y && (is_int(x) || !value_eq(y, x))));
    }
    rt_bool(!list_each(xs, |x| !value_eq(y, x)))
}
unsafe extern "C" fn list_all(is_good: u64, xs: u64) -> u64 {
    let (is_good, yes) = (Call1::of(is_good), tru());
    rt_bool(list_each(xs, |x| is_good.call(x) == yes))
}
unsafe extern "C" fn list_any(is_good: u64, xs: u64) -> u64 {
    let (is_good, yes) = (Call1::of(is_good), tru());
    rt_bool(!list_each(xs, |x| is_good.call(x) != yes))
}
/// The element that `keep(candidate, best)` holds on to, or `Nothing`.
#[inline(always)]
unsafe fn list_best(xs: u64, keep: impl Fn(u64, u64) -> bool) -> u64 {
    let mut best: Option<u64> = None;
    list_each(xs, |x| {
        if best.map_or(true, |b| keep(x, b)) {
            best = Some(x);
        }
        true
    });
    match best {
        Some(b) => just(b),
        None => nothing(),
    }
}
// Two Ints are in the order their value words are.
unsafe extern "C" fn list_maximum(xs: u64) -> u64 {
    list_best(xs, |x, best| {
        if is_int(x) && is_int(best) {
            (x as i64) > (best as i64)
        } else {
            value_cmp(x, best) > 0
        }
    })
}
unsafe extern "C" fn list_minimum(xs: u64) -> u64 {
    list_best(xs, |x, best| {
        if is_int(x) && is_int(best) {
            (x as i64) < (best as i64)
        } else {
            value_cmp(x, best) < 0
        }
    })
}
#[export_name = "rtb$List$sum"]
unsafe extern "C" fn list_sum(xs: u64) -> u64 {
    if !list_each(xs, |x| !is_float(x)) {
        let mut total = 0.0;
        list_each(xs, |x| {
            total += num(x);
            true
        });
        rt_float(total)
    } else {
        let mut total: i64 = 0;
        list_each(xs, |x| {
            total = total.wrapping_add(as_int(x));
            true
        });
        rt_int(total)
    }
}
#[export_name = "rtb$List$product"]
unsafe extern "C" fn list_product(xs: u64) -> u64 {
    if !list_each(xs, |x| !is_float(x)) {
        let mut total = 1.0;
        list_each(xs, |x| {
            total *= num(x);
            true
        });
        rt_float(total)
    } else {
        let mut total: i64 = 1;
        list_each(xs, |x| {
            total = total.wrapping_mul(as_int(x));
            true
        });
        rt_int(total)
    }
}
#[export_name = "rtb$List$concat"]
unsafe extern "C" fn list_concat(xss: u64) -> u64 {
    let mut total = 0;
    list_each(xss, |xs| {
        total += list_len(xs);
        true
    });
    // All of it reserved at once, so nothing below allocates.
    let mut out: Vec<u64> = Vec::with_capacity(total);
    list_each(xss, |xs| {
        list_extend(&mut out, xs);
        true
    });
    list_from_vec(out)
}
unsafe extern "C" fn list_concat_map(f: u64, xs: u64) -> u64 {
    list_concat(list_map(f, xs))
}
unsafe extern "C" fn list_intersperse(sep: u64, xs: u64) -> u64 {
    let mut out: Vec<u64> = Vec::with_capacity((list_len(xs) * 2).saturating_sub(1));
    list_each(xs, |x| {
        if !out.is_empty() {
            out.push(sep);
        }
        out.push(x);
        true
    });
    list_from_vec(out)
}
// List.mapN family: zip N lists to the shortest length, applying `f`.
macro_rules! list_mapn {
    ($(#[$attr:meta])* $vis:vis $name:ident, $ap:ident, $($arg:ident),+) => {
        $(#[$attr])*
        $vis unsafe extern "C" fn $name(f: u64, $($arg: u64),+) -> u64 {
            $(let $arg = to_vec($arg);)+
            let n = [$($arg.len()),+].into_iter().min().unwrap();
            let out: Vec<u64> = (0..n).map(|i| $ap(f, $($arg[i]),+)).collect();
            list_from_vec(out)
        }
    };
}
list_mapn!(#[export_name = "rtb$List$map2"] list_map2, ap2, a, b);
list_mapn!(#[no_mangle] pub list_map3, ap3, a, b, c);
list_mapn!(#[no_mangle] pub list_map4, ap4, a, b, c, d);
list_mapn!(#[no_mangle] pub list_map5, ap5, a, b, c, d, e);
#[export_name = "rtb$List$isEmpty"]
unsafe extern "C" fn list_is_empty(xs: u64) -> u64 {
    rt_bool(rt_is_nil(xs))
}
#[export_name = "rtb$List$head"]
unsafe extern "C" fn list_head(xs: u64) -> u64 {
    match deref(xs) {
        Value::List { .. } => just(rt_list_head(xs)),
        _ => nothing(),
    }
}
#[export_name = "rtb$List$tail"]
unsafe extern "C" fn list_tail(xs: u64) -> u64 {
    match deref(xs) {
        Value::List { .. } => just(rt_list_tail(xs)),
        _ => nothing(),
    }
}
/// The first `n` elements, as one chunk. Reads no further than it takes: this
/// copied the whole list first, so taking ten from the front of a list of a
/// million cost a million.
#[export_name = "rtb$List$take"]
unsafe extern "C" fn list_take(n: u64, xs: u64) -> u64 {
    let total = list_len(xs);
    let count = (as_int(n).max(0) as usize).min(total);
    if count == 0 {
        return nil();
    }
    if count == total {
        if let Value::List { next, .. } = deref(xs) {
            if rt_is_nil(*next) {
                // All of a list that is one chunk already: the list itself.
                return xs;
            }
        }
    }
    // The one allocation that can collect comes before anything is borrowed
    // from the list: the collector takes a pointer to the start of an object
    // as a root, and a reference into a chunk's backing is not one.
    let mut out: Vec<u64> = Vec::with_capacity(count);
    let mut cur = xs;
    while out.len() < count {
        let Value::List { data, off, len, next } = deref(cur) else { break };
        let Value::LBack { buf, .. } = deref(*data) else { break };
        let taken = (count - out.len()).min(*len as usize);
        out.extend_from_slice(&buf[*off as usize..*off as usize + taken]);
        cur = *next;
    }
    list_from_vec(out)
}
/// The list without its first `n` elements: a view of the chunk the cut falls
/// in, sharing everything after it. Nothing is copied — this copied the whole
/// list twice, which made the usual take/drop loop quadratic in time and, with
/// the copies waiting for a collection, in memory.
#[export_name = "rtb$List$drop"]
unsafe extern "C" fn list_drop(n: u64, xs: u64) -> u64 {
    let mut left = as_int(n).max(0) as usize;
    let mut cur = xs;
    while left > 0 {
        let Value::List { data, off, len, next } = deref(cur) else { break };
        if left < *len as usize {
            let skipped = left as u32;
            return alloc(Value::List { data: *data, off: *off + skipped, len: *len - skipped, next: *next });
        }
        left -= *len as usize;
        cur = *next;
    }
    cur
}
unsafe extern "C" fn list_partition(is_good: u64, xs: u64) -> u64 {
    let (mut yes, mut no): (Vec<u64>, Vec<u64>) = (Vec::new(), Vec::new());
    list_each(xs, |x| {
        if rt_is_true(ap1(is_good, x)) {
            yes.push(x);
        } else {
            no.push(x);
        }
        true
    });
    let yes = list_from_vec(yes);
    pair(yes, list_from_vec(no))
}
unsafe extern "C" fn list_unzip(pairs: u64) -> u64 {
    let n = list_len(pairs);
    let (mut xs, mut ys): (Vec<u64>, Vec<u64>) = (Vec::with_capacity(n), Vec::with_capacity(n));
    list_each(pairs, |p| {
        if let Value::Tuple(items) = deref(p) {
            xs.push(items[0]);
            ys.push(items[1]);
        }
        true
    });
    let xs = list_from_vec(xs);
    pair(xs, list_from_vec(ys))
}

/// Sort modes: 0 = plain, 1 = by key, 2 = by an Order-returning function.
unsafe fn sort_list(xs: u64, mode: u8, f: u64) -> u64 {
    if mode == 1 {
        // Each key is worked out once: asking for both keys in every
        // comparison called `f` a couple of dozen times per element.
        let mut keyed: Vec<(u64, u64)> = Vec::with_capacity(list_len(xs));
        list_each(xs, |x| {
            keyed.push((ap1(f, x), x));
            true
        });
        keyed.sort_by(|a, b| value_cmp(a.0, b.0).cmp(&0));
        return list_from_vec(keyed.into_iter().map(|(_, x)| x).collect());
    }
    let mut items = to_vec(xs);
    items.sort_by(|&a, &b| {
        let c = match mode {
            0 => value_cmp(a, b),
            _ => match deref(ap2(f, a, b)) {
                Value::Ctor { index: 0, .. } => -1,
                Value::Ctor { index: 1, .. } => 0,
                _ => 1,
            },
        };
        c.cmp(&0)
    });
    list_from_vec(items)
}
unsafe extern "C" fn list_sort(xs: u64) -> u64 {
    sort_list(xs, 0, 0u64)
}
unsafe extern "C" fn list_sort_by(f: u64, xs: u64) -> u64 {
    sort_list(xs, 1, f)
}
unsafe extern "C" fn list_sort_with(f: u64, xs: u64) -> u64 {
    sort_list(xs, 2, f)
}

// STRING

/// The whitespace set JavaScript's `String.prototype.trim` removes — which
/// Elm's `String.trim`/`trimLeft`/`trimRight` delegate to. It is the
/// ECMAScript `WhiteSpace` set (tab, vertical tab, form feed, space, NBSP, the
/// Unicode `Zs` "space separator" category, and the BOM) plus `LineTerminator`
/// (LF, CR, line/paragraph separators). Notably wider than ASCII whitespace:
/// e.g. `String.trim "\u{00A0}"` is empty in Elm.
fn trim_space(c: char) -> bool {
    matches!(
        c,
        '\u{0009}' | '\u{000A}' | '\u{000B}' | '\u{000C}' | '\u{000D}'
            | '\u{0020}'
            | '\u{00A0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200A}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202F}'
            | '\u{205F}'
            | '\u{3000}'
            | '\u{FEFF}'
    )
}

/// Byte offset of the `idx`-th codepoint, clamped to the string length.
fn char_byte(s: &str, idx: usize) -> usize {
    s.char_indices().nth(idx).map(|(b, _)| b).unwrap_or(s.len())
}

/// Byte offset of the `cp`-th codepoint in a UTF-8 byte slice, clamped to the
/// slice length. The byte-slice twin of [`char_byte`], used by the elm/parser
/// primitives whose offsets are codepoint indices (so they stay consistent
/// with `String.slice`, which is codepoint-based). O(cp); parser inputs are
/// short or ASCII in practice.
fn cp_byte(s: &[u8], cp: usize) -> usize {
    let mut o = 0;
    let mut n = 0;
    while n < cp && o < s.len() {
        let (_, len) = decode_char(s, o);
        o += len;
        n += 1;
    }
    o
}

/// [`cp_byte`] with a per-string cache for the parser primitives, which call
/// it once per parse step: a fresh O(offset) rescan each step made parsing an
/// N-char source O(N²) (elm-syntax's module-sized inputs timed out). ASCII
/// sources (checked once per string) convert in O(1); others advance a
/// monotonic (codepoint, byte) cursor and only rescan on backtrack. The
/// mutator is single-threaded and string bytes are immutable (a rope flatten
/// preserves content), so plain statics are sound. Keying by the value word
/// is safe against address reuse: the word stored in the static is itself a
/// scanned GC root, so the cached string cannot be collected — and its
/// address cannot be recycled — while it is the cache key.
unsafe fn parser_cp_byte(sword: u64, s: &[u8], cp: usize) -> usize {
    static mut ASCII: [(u64, bool); 4] = [(0, false); 4];
    static mut ASCII_NEXT: usize = 0;
    static mut CURSOR: (u64, usize, usize) = (0, 0, 0);
    // Key the ASCII flag by the slice's BASE string: code that recurses on
    // `String.slice`d tails creates a fresh view per step, and a per-view
    // scan would stay O(n²). ASCII-ness of the base covers every subrange,
    // the base word is stable across the whole walk, and a few entries
    // cover code walking a couple of strings in lockstep. Cached words are
    // GC roots (see below), so keys are never stale.
    // Tiny strings: scan inline — caching them would evict the entries
    // that matter (a loop slicing 4-char groups off a megabyte source must
    // not push the source's entry out and force a full rescan per group).
    let is_ascii = if s.len() <= 64 {
        s.is_ascii()
    } else {
        let key = match deref(sword) {
            Value::StrSlice { base, .. } => *base,
            _ => sword,
        };
        let ascii_cache = &mut *std::ptr::addr_of_mut!(ASCII);
        match ascii_cache.iter().find(|e| e.0 == key) {
            Some(e) => e.1,
            None => {
                let a = sbytes(key).iter().all(|b| b & 0x80 == 0);
                let slot = &mut *std::ptr::addr_of_mut!(ASCII_NEXT);
                ascii_cache[*slot] = (key, a);
                *slot = (*slot + 1) % 4;
                a
            }
        }
    };
    if is_ascii {
        return cp.min(s.len());
    }
    let cursor = &mut *std::ptr::addr_of_mut!(CURSOR);
    let (mut n, mut o) = if cursor.0 == sword && cursor.1 <= cp {
        (cursor.1, cursor.2)
    } else {
        (0, 0)
    };
    while n < cp && o < s.len() {
        let (_, len) = decode_char(s, o);
        o += len;
        n += 1;
    }
    *cursor = (sword, cp.min(n), o);
    o
}

/// Number of codepoints in a UTF-8 byte slice.
fn cp_count(s: &[u8]) -> usize {
    let mut o = 0;
    let mut n = 0;
    while o < s.len() {
        let (_, len) = decode_char(s, o);
        o += len;
        n += 1;
    }
    n
}

unsafe fn slice_cp(p: u64, mut start: i64, mut end: i64) -> u64 {
    let s = sstr(p);
    // Count chars (O(n)) only when an index is negative (from-the-end);
    // `char_byte` clamps past-the-end indices, so a huge `end` needs no
    // count. Keeps `dropLeft`/`left` walks linear instead of quadratic.
    if start < 0 || end < 0 {
        let len = s.chars().count() as i64;
        if start < 0 {
            start += len;
        }
        if end < 0 {
            end += len;
        }
    }
    start = start.max(0);
    if end <= start {
        return mkstr(Vec::new());
    }
    // Cached conversion: ParserFast-style code slices per character
    // (`String.slice o (o+1) src`), and a fresh O(offset) walk per call made
    // that O(n²) over the source.
    let from = parser_cp_byte(p, s.as_bytes(), start as usize);
    // Whole-tail slice (the `dropLeft` shape): skip the second walk.
    let to = if end >= i64::MAX / 2 || end as usize >= s.len() {
        s.len()
    } else {
        parser_cp_byte(p, s.as_bytes(), end as usize)
    };
    mkslice(p, from, to)
}

#[export_name = "rtb$String$fromInt"]
unsafe extern "C" fn string_from_int(n: u64) -> u64 {
    let n = as_int(n);
    let mut digits = [0u8; 20];
    let (mut at, mut left) = (digits.len(), n.unsigned_abs());
    loop {
        at -= 1;
        digits[at] = b'0' + (left % 10) as u8;
        left /= 10;
        if left == 0 {
            break;
        }
    }
    if n < 0 {
        at -= 1;
        digits[at] = b'-';
    }
    mkstr_copy(&digits[at..])
}
#[export_name = "rtb$String$fromFloat"]
unsafe extern "C" fn string_from_float(n: u64) -> u64 {
    mkstr(fmt_float(num(n)).into_bytes())
}
#[export_name = "rtb$String$length"]
unsafe extern "C" fn string_length(s: u64) -> u64 {
    // Elm/JS strings are UTF-16: length counts code UNITS, so an astral char
    // (surrogate pair) counts as 2. Native stores UTF-8, so derive it.
    // A character is a unit, or two where it takes four bytes: so, the bytes
    // that begin a character, and again those that begin one of four.
    let mut units = 0usize;
    for &byte in sbytes(s) {
        units += (byte & 0xC0 != 0x80) as usize + (byte >= 0xF0) as usize;
    }
    rt_int(units as i64)
}
unsafe extern "C" fn string_is_empty(s: u64) -> u64 {
    rt_bool(str_len_bytes(s) == 0)
}
unsafe extern "C" fn string_reverse(s: u64) -> u64 {
    mkstr(sstr(s).chars().rev().collect::<String>().into_bytes())
}
unsafe extern "C" fn string_repeat(n: u64, s: u64) -> u64 {
    let count = as_int(n);
    if count < 1 {
        return mkstr(Vec::new());
    }
    let text = sbytes(s);
    let Some(total) = text.len().checked_mul(count as usize) else {
        crash!("String.repeat: a string too long to make")
    };
    mkstr_with(total, |out| {
        for piece in out.chunks_exact_mut(text.len().max(1)) {
            piece.copy_from_slice(text);
        }
    })
}
unsafe extern "C" fn string_concat(xs: u64) -> u64 {
    string_join_bytes(&[], xs)
}
/// The strings of the list `xs` with `sep` between them: measured, then
/// written where they are to be.
unsafe fn string_join_bytes(sep: &[u8], xs: u64) -> u64 {
    let items = to_vec(xs);
    let mut total = sep.len() * items.len().saturating_sub(1);
    for &item in &items {
        total += sbytes(item).len();
    }
    mkstr_with(total, |out| {
        let mut at = 0;
        for (i, &item) in items.iter().enumerate() {
            if i > 0 {
                out[at..at + sep.len()].copy_from_slice(sep);
                at += sep.len();
            }
            let text = sbytes(item);
            out[at..at + text.len()].copy_from_slice(text);
            at += text.len();
        }
    })
}
#[export_name = "rtb$String$join"]
unsafe extern "C" fn string_join(sep: u64, xs: u64) -> u64 {
    string_join_bytes(sbytes(sep), xs)
}
unsafe extern "C" fn string_split(sep: u64, s: u64) -> u64 {
    let (sep_text, text) = (sbytes(sep), sbytes(s));
    if sep_text.is_empty() {
        let parts: Vec<u64> =
            sstr(s).chars().map(|c| mkstr(c.to_string().into_bytes())).collect();
        return list_from_slice(&parts);
    }
    let mut parts = Words::new();
    let mut at = 0;
    while let Some(found) = find_bytes(text, sep_text, at) {
        parts.push(mkstr_copy(&text[at..found]));
        at = found + sep_text.len();
    }
    // A string its separator is not in is all there is of it.
    parts.push(if at == 0 { s } else { mkstr_copy(&text[at..]) });
    list_from_slice(parts.all())
}
unsafe extern "C" fn string_replace(before: u64, after: u64, s: u64) -> u64 {
    let (old, new, text) = (sbytes(before), sbytes(after), sbytes(s));
    if old.is_empty() {
        return string_join(after, string_split(before, s));
    }
    // Counted, then written: no list of the pieces between.
    let Some(first) = find_bytes(text, old, 0) else {
        return s;
    };
    let (mut count, mut at) = (1, first + old.len());
    while let Some(found) = find_bytes(text, old, at) {
        count += 1;
        at = found + old.len();
    }
    mkstr_with(text.len() - count * old.len() + count * new.len(), |out| {
        let (mut from, mut to, mut next) = (0, 0, Some(first));
        while let Some(found) = next {
            out[to..to + found - from].copy_from_slice(&text[from..found]);
            to += found - from;
            out[to..to + new.len()].copy_from_slice(new);
            to += new.len();
            from = found + old.len();
            next = find_bytes(text, old, from);
        }
        out[to..].copy_from_slice(&text[from..]);
    })
}
unsafe extern "C" fn string_words(s: u64) -> u64 {
    let parts: Vec<u64> = sstr(s)
        .split_whitespace()
        .map(|w| mkstr_copy(w.as_bytes()))
        .collect();
    list_from_slice(&parts)
}
unsafe extern "C" fn string_lines(s: u64) -> u64 {
    // Match JS/Elm `s.split(/\r\n|\r|\n/)`: break on \r\n, lone \r, and \n.
    // (\r and \n are ASCII, never inside a multi-byte UTF-8 sequence.)
    let normalized = sstr(s).replace("\r\n", "\n").replace('\r', "\n");
    let parts: Vec<u64> = normalized
        .split('\n')
        .map(|l| mkstr_copy(l.as_bytes()))
        .collect();
    list_from_slice(&parts)
}
unsafe extern "C" fn string_slice(a: u64, b: u64, s: u64) -> u64 {
    slice_cp(s, as_int(a), as_int(b))
}
unsafe extern "C" fn string_left(n: u64, s: u64) -> u64 {
    if as_int(n) < 1 {
        mkstr(Vec::new())
    } else {
        slice_cp(s, 0, as_int(n))
    }
}
unsafe extern "C" fn string_right(n: u64, s: u64) -> u64 {
    let n = as_int(n);
    if n < 1 {
        mkstr(Vec::new())
    } else {
        slice_cp(s, -n, i64::MAX)
    }
}
unsafe extern "C" fn string_drop_left(n: u64, s: u64) -> u64 {
    if as_int(n) < 1 {
        s
    } else {
        slice_cp(s, as_int(n), i64::MAX)
    }
}
unsafe extern "C" fn string_drop_right(n: u64, s: u64) -> u64 {
    if as_int(n) < 1 {
        s
    } else {
        slice_cp(s, 0, -as_int(n))
    }
}
unsafe extern "C" fn string_contains(sub: u64, s: u64) -> u64 {
    rt_bool(find_bytes(sbytes(s), sbytes(sub), 0).is_some())
}
unsafe extern "C" fn string_starts_with(sub: u64, s: u64) -> u64 {
    rt_bool(sstr(s).starts_with(sstr(sub)))
}
unsafe extern "C" fn string_ends_with(sub: u64, s: u64) -> u64 {
    rt_bool(sstr(s).ends_with(sstr(sub)))
}
unsafe extern "C" fn string_indexes(sub: u64, s: u64) -> u64 {
    let (sub, text) = (sbytes(sub), sbytes(s));
    if sub.is_empty() {
        return nil();
    }
    // Where each is, in characters: those before it, counted on from the
    // one found last.
    let mut out = Words::new();
    let (mut at, mut counted, mut chars) = (0, 0, 0i64);
    while let Some(found) = find_bytes(text, sub, at) {
        chars += text[counted..found].iter().filter(|&&byte| byte & 0xC0 != 0x80).count() as i64;
        counted = found;
        out.push(rt_int(chars));
        at = found + sub.len();
    }
    list_from_slice(out.all())
}
#[no_mangle]
pub unsafe extern "C" fn string_to_int(s: u64) -> u64 {
    let bytes = sbytes(s);
    let (mut i, negative) = match bytes.first() {
        Some(b'+') => (1, false),
        Some(b'-') => (1, true),
        _ => (0, false),
    };
    // elm accepts an optional sign then one or more digits, leading zeros
    // included ("007" -> Just 7); only empty / bare-sign / non-digit is Nothing.
    let start = i;
    let mut n: i64 = 0;
    while i < bytes.len() {
        let d = bytes[i];
        if !d.is_ascii_digit() {
            return nothing();
        }
        n = n * 10 + (d - b'0') as i64;
        i += 1;
    }
    if i == start {
        return nothing();
    }
    just(rt_int(if negative { -n } else { n }))
}
#[no_mangle]
pub unsafe extern "C" fn string_to_float(s: u64) -> u64 {
    let text = sstr(s);
    if text.is_empty()
        || !text
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'+' | b'-' | b'.' | b'e' | b'E'))
    {
        return nothing();
    }
    match text.parse::<f64>() {
        Ok(f) => just(rt_float(f)),
        Err(_) => nothing(),
    }
}
unsafe extern "C" fn string_from_char(c: u64) -> u64 {
    let ch = char::from_u32(as_int(c) as u32).unwrap_or('\u{fffd}');
    mkstr(ch.to_string().into_bytes())
}
unsafe extern "C" fn string_cons(c: u64, s: u64) -> u64 {
    rt_append(string_from_char(c), s)
}
unsafe extern "C" fn string_uncons(s: u64) -> u64 {
    match sstr(s).chars().next() {
        None => nothing(),
        Some(ch) => {
            let blen = sbytes(s).len();
            let rest = mkslice(s, ch.len_utf8(), blen);
            just(pair(rt_chr(ch as i32), rest))
        }
    }
}
unsafe extern "C" fn string_to_list(s: u64) -> u64 {
    let chars: Vec<u64> = sstr(s).chars().map(|c| rt_chr(c as i32)).collect();
    list_from_slice(&chars)
}
unsafe extern "C" fn string_from_list(chars: u64) -> u64 {
    let mut out = String::new();
    for c in to_vec(chars) {
        out.push(char::from_u32(as_int(c) as u32).unwrap_or('\u{fffd}'));
    }
    mkstr(out.into_bytes())
}
unsafe extern "C" fn string_to_upper(s: u64) -> u64 {
    // Full Unicode, like JS String.prototype.toUpperCase.
    let text = sbytes(s);
    if text.is_ascii() {
        return mkstr_with(text.len(), |out| {
            for (to, from) in out.iter_mut().zip(text) {
                *to = from.to_ascii_uppercase();
            }
        });
    }
    mkstr(sstr(s).to_uppercase().into_bytes())
}
unsafe extern "C" fn string_to_lower(s: u64) -> u64 {
    let text = sbytes(s);
    if text.is_ascii() {
        return mkstr_with(text.len(), |out| {
            for (to, from) in out.iter_mut().zip(text) {
                *to = from.to_ascii_lowercase();
            }
        });
    }
    mkstr(sstr(s).to_lowercase().into_bytes())
}
unsafe extern "C" fn string_trim(s: u64) -> u64 {
    let (text, kept) = (sstr(s), sstr(s).trim_matches(trim_space));
    // Nothing to take off: the string it was.
    if kept.len() == text.len() {
        return s;
    }
    mkstr_copy(kept.as_bytes())
}
unsafe extern "C" fn string_trim_left(s: u64) -> u64 {
    let (text, kept) = (sstr(s), sstr(s).trim_start_matches(trim_space));
    // Nothing to take off: the string it was.
    if kept.len() == text.len() {
        return s;
    }
    mkstr_copy(kept.as_bytes())
}
unsafe extern "C" fn string_trim_right(s: u64) -> u64 {
    let (text, kept) = (sstr(s), sstr(s).trim_end_matches(trim_space));
    // Nothing to take off: the string it was.
    if kept.len() == text.len() {
        return s;
    }
    mkstr_copy(kept.as_bytes())
}
unsafe extern "C" fn string_pad_left(n: u64, c: u64, s: u64) -> u64 {
    let ch = char::from_u32(as_int(c) as u32).unwrap_or(' ');
    let deficit = as_int(n) - sstr(s).chars().count() as i64;
    let mut out = String::new();
    for _ in 0..deficit.max(0) {
        out.push(ch);
    }
    out.push_str(sstr(s));
    mkstr(out.into_bytes())
}
unsafe extern "C" fn string_pad_right(n: u64, c: u64, s: u64) -> u64 {
    let ch = char::from_u32(as_int(c) as u32).unwrap_or(' ');
    let deficit = as_int(n) - sstr(s).chars().count() as i64;
    let mut out = String::from(sstr(s));
    for _ in 0..deficit.max(0) {
        out.push(ch);
    }
    mkstr(out.into_bytes())
}
unsafe extern "C" fn string_pad(n: u64, c: u64, s: u64) -> u64 {
    // `pad n char string`: center, extra padding on the right for an odd
    // deficit — `repeat (ceil half) c ++ string ++ repeat (floor half) c`.
    let ch = char::from_u32(as_int(c) as u32).unwrap_or(' ');
    let deficit = (as_int(n) - sstr(s).chars().count() as i64).max(0);
    let left = (deficit + 1) / 2;
    let right = deficit / 2;
    let mut out = String::new();
    for _ in 0..left {
        out.push(ch);
    }
    out.push_str(sstr(s));
    for _ in 0..right {
        out.push(ch);
    }
    mkstr(out.into_bytes())
}
unsafe extern "C" fn string_map(f: u64, s: u64) -> u64 {
    let mut out = String::new();
    for ch in sstr(s).chars() {
        let mapped = ap1(f, rt_chr(ch as i32));
        out.push(char::from_u32(as_int(mapped) as u32).unwrap_or('\u{fffd}'));
    }
    mkstr(out.into_bytes())
}
unsafe extern "C" fn string_filter(is_good: u64, s: u64) -> u64 {
    let mut out = String::new();
    for ch in sstr(s).chars() {
        if rt_is_true(ap1(is_good, rt_chr(ch as i32))) {
            out.push(ch);
        }
    }
    mkstr(out.into_bytes())
}
unsafe extern "C" fn string_any(is_good: u64, s: u64) -> u64 {
    rt_bool(sstr(s).chars().any(|ch| rt_is_true(ap1(is_good, rt_chr(ch as i32)))))
}
unsafe extern "C" fn string_all(is_good: u64, s: u64) -> u64 {
    rt_bool(sstr(s).chars().all(|ch| rt_is_true(ap1(is_good, rt_chr(ch as i32)))))
}

// CHAR (ASCII case only, matching the JS backend for the tested range)

unsafe extern "C" fn char_to_code(c: u64) -> u64 {
    rt_int(as_int(c))
}
unsafe extern "C" fn char_from_code(n: u64) -> u64 {
    rt_chr(as_int(n) as i32)
}
// Char membership in an inclusive ASCII byte range.
macro_rules! char_range {
    ($name:ident, $lo:literal, $hi:literal) => {
        unsafe extern "C" fn $name(c: u64) -> u64 {
            let n = as_int(c);
            rt_bool(($lo as i64..=$hi as i64).contains(&n))
        }
    };
}
char_range!(char_is_digit, b'0', b'9');
char_range!(char_is_oct_digit, b'0', b'7');
char_range!(char_is_upper, b'A', b'Z');
char_range!(char_is_lower, b'a', b'z');
unsafe extern "C" fn char_is_alpha(c: u64) -> u64 {
    let n = as_int(c);
    rt_bool((b'a' as i64..=b'z' as i64).contains(&n) || (b'A' as i64..=b'Z' as i64).contains(&n))
}
unsafe extern "C" fn char_to_upper(c: u64) -> u64 {
    // JS kernel: String.prototype.toUpperCase — full Unicode, not ASCII
    // (elm-syntax's Char.Extra relies on Greek letters case-mapping).
    // KNOWN LIMIT: expansion mappings ('ß' → "SS") truncate to their first
    // char — a native Char is one codepoint, JS's is a string.
    match char::from_u32(as_int(c) as u32) {
        Some(ch) => rt_chr(ch.to_uppercase().next().unwrap_or(ch) as i32),
        None => c,
    }
}
unsafe extern "C" fn char_to_lower(c: u64) -> u64 {
    match char::from_u32(as_int(c) as u32) {
        Some(ch) => rt_chr(ch.to_lowercase().next().unwrap_or(ch) as i32),
        None => c,
    }
}

// MAYBE

unsafe extern "C" fn maybe_with_default(fallback: u64, m: u64) -> u64 {
    if is_ctor0(m) {
        rt_ctor_arg(m, 0)
    } else {
        fallback
    }
}
unsafe extern "C" fn maybe_map(f: u64, m: u64) -> u64 {
    if is_ctor0(m) {
        just(ap1(f, rt_ctor_arg(m, 0)))
    } else {
        m
    }
}
// Maybe.mapN family: apply `f` only when every argument is `Just`.
macro_rules! maybe_mapn {
    ($(#[$attr:meta])* $vis:vis $name:ident, $ap:ident, $($arg:ident),+) => {
        $(#[$attr])*
        $vis unsafe extern "C" fn $name(f: u64, $($arg: u64),+) -> u64 {
            if $(is_ctor0($arg))&&+ {
                just($ap(f, $(rt_ctor_arg($arg, 0)),+))
            } else {
                nothing()
            }
        }
    };
}
maybe_mapn!(maybe_map2, ap2, a, b);
maybe_mapn!(#[no_mangle] pub maybe_map3, ap3, a, b, c);
maybe_mapn!(#[no_mangle] pub maybe_map4, ap4, a, b, c, d);
maybe_mapn!(#[no_mangle] pub maybe_map5, ap5, a, b, c, d, e);
unsafe extern "C" fn maybe_and_then(f: u64, m: u64) -> u64 {
    if is_ctor0(m) {
        ap1(f, rt_ctor_arg(m, 0))
    } else {
        m
    }
}

// RESULT

unsafe extern "C" fn result_with_default(fallback: u64, r: u64) -> u64 {
    if is_ctor0(r) {
        rt_ctor_arg(r, 0)
    } else {
        fallback
    }
}
unsafe extern "C" fn result_map(f: u64, r: u64) -> u64 {
    if is_ctor0(r) {
        res_ok(ap1(f, rt_ctor_arg(r, 0)))
    } else {
        r
    }
}
unsafe extern "C" fn result_map_error(f: u64, r: u64) -> u64 {
    if is_ctor0(r) {
        r
    } else {
        res_err(ap1(f, rt_ctor_arg(r, 0)))
    }
}
unsafe extern "C" fn result_and_then(f: u64, r: u64) -> u64 {
    if is_ctor0(r) {
        ap1(f, rt_ctor_arg(r, 0))
    } else {
        r
    }
}
unsafe extern "C" fn result_to_maybe(r: u64) -> u64 {
    if is_ctor0(r) {
        just(rt_ctor_arg(r, 0))
    } else {
        nothing()
    }
}
unsafe extern "C" fn result_from_maybe(e: u64, m: u64) -> u64 {
    if is_ctor0(m) {
        res_ok(rt_ctor_arg(m, 0))
    } else {
        res_err(e)
    }
}

// TUPLE

unsafe extern "C" fn tuple_pair(a: u64, b: u64) -> u64 {
    pair(a, b)
}
unsafe extern "C" fn tuple_first(t: u64) -> u64 {
    rt_tuple_item(t, 0)
}
unsafe extern "C" fn tuple_second(t: u64) -> u64 {
    rt_tuple_item(t, 1)
}
unsafe extern "C" fn tuple_map_first(f: u64, t: u64) -> u64 {
    pair(ap1(f, rt_tuple_item(t, 0)), rt_tuple_item(t, 1))
}
unsafe extern "C" fn tuple_map_second(f: u64, t: u64) -> u64 {
    pair(rt_tuple_item(t, 0), ap1(f, rt_tuple_item(t, 1)))
}
unsafe extern "C" fn tuple_map_both(f: u64, g: u64, t: u64) -> u64 {
    pair(ap1(f, rt_tuple_item(t, 0)), ap1(g, rt_tuple_item(t, 1)))
}

// DEBUG — mirrors runtime.js's _Debug_toString formatting.

fn debug_string(out: &mut String, bytes: &[u8], is_char: bool) {
    // Elm strings are UTF-8; render them as characters (not per-byte, which
    // would re-encode multi-byte scalars) so non-ASCII prints faithfully.
    // Escaping matches elm's addSlashes: only \ \n \t \r \v \0 and the quote —
    // other control chars pass through raw. Chars use single quotes.
    let text = unsafe { std::str::from_utf8_unchecked(bytes) };
    let quote = if is_char { '\'' } else { '"' };
    out.push(quote);
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            '\u{0B}' => out.push_str("\\v"),
            '\0' => out.push_str("\\0"),
            '\'' if is_char => out.push_str("\\'"),
            '"' if !is_char => out.push_str("\\\""),
            c => out.push(c),
        }
    }
    out.push(quote);
}

unsafe fn debug_fmt(out: &mut String, v: u64) {
    if is_int(v) {
        out.push_str(&int_val(v).to_string());
        return;
    }
    match deref(v) {
        Value::Float(f) => out.push_str(&fmt_float(*f)),
        Value::Bool(b) => out.push_str(if *b { "True" } else { "False" }),
        Value::Unit => out.push_str("()"),
        // Chars render with single quotes, like elm (and the JS backend, which
        // boxes chars to distinguish them from one-char strings).
        Value::Char(c) => {
            let s = char::from_u32(*c).unwrap_or('\u{fffd}').to_string();
            debug_string(out, s.as_bytes(), true);
        }
        Value::Str(_) | Value::StrCat { .. } | Value::StrSlice { .. } => debug_string(out, sbytes(v), false),
        Value::List { .. } | Value::Nil => {
            out.push('[');
            for (i, x) in to_vec(v).into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                debug_fmt(out, x);
            }
            out.push(']');
        }
        // A list-chunk backing is never itself a user value.
        Value::LBack { .. } => {}
        Value::Tuple(items) => {
            out.push('(');
            for (i, &x) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                debug_fmt(out, x);
            }
            out.push(')');
        }
        Value::Record { .. } => {
            // elm renders record fields in alphabetical order, not definition order.
            let (names, values) = record_fields(v).unwrap();
            if names.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push_str("{ ");
            let mut sorted: Vec<(*const u8, u64)> =
                names.iter().copied().zip(values.iter().copied()).collect();
            sorted.sort_by(|a, b| cname(a.0).cmp(cname(b.0)));
            for (i, &(name, value)) in sorted.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push_str(cname(name));
                out.push_str(" = ");
                debug_fmt(out, value);
            }
            out.push_str(" }");
        }
        Value::Ctor { name, argc, .. } => {
            out.push_str(cname(*name));
            for i in 0..*argc as usize {
                out.push(' ');
                let mut inner = String::new();
                debug_fmt(&mut inner, ctor_get(v, i));
                let head = inner.chars().next().unwrap_or(' ');
                let wrap = inner.contains(' ') && !matches!(head, '"' | '{' | '(' | '[');
                if wrap {
                    out.push('(');
                }
                out.push_str(&inner);
                if wrap {
                    out.push(')');
                }
            }
        }
        Value::Closure { .. } => out.push_str("<function>"),
        Value::Regex(_) => out.push_str("<internals>"),
        Value::Floats(_) => out.push_str("<internals>"),
        Value::Dict(root) => {
            let mut pairs = Vec::new();
            tcollect(*root, &mut pairs);
            out.push_str("Dict.fromList [");
            for (i, (k, val)) in pairs.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push('(');
                debug_fmt(out, *k);
                out.push(',');
                debug_fmt(out, *val);
                out.push(')');
            }
            out.push(']');
        }
        Value::Set(root) => {
            let mut pairs = Vec::new();
            tcollect(*root, &mut pairs);
            out.push_str("Set.fromList [");
            for (i, (x, _)) in pairs.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                debug_fmt(out, *x);
            }
            out.push(']');
        }
        Value::Array { len, shift, tree, tail } => {
            let els = arr_elems_of(*len, *shift, *tree, *tail);
            out.push_str("Array.fromList [");
            for (i, &x) in els.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                debug_fmt(out, x);
            }
            out.push(']');
        }
        Value::Deque(els) => {
            out.push_str("Deque.fromList [");
            for (i, &x) in els.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                debug_fmt(out, x);
            }
            out.push(']');
        }
        Value::Bytes(bytes) => {
            out.push('<');
            out.push_str(&bytes.len().to_string());
            out.push_str(" bytes>");
        }
        // A decoder is opaque; a JSON value renders as the JS backend does when
        // Debug.toString hits a raw JS value (arrays as numeric-key objects,
        // null as `<internal>`, object keys sorted) — see debug_json.
        Value::Decoder(_) => out.push_str("<internals>"),
        Value::Json(j) => debug_json(out, j),
    }
}

unsafe fn debug_json(out: &mut String, j: &JsonValue) {
    match j {
        JsonValue::Null => out.push_str("<internal>"),
        JsonValue::JArray(items) => {
            if items.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push_str("{ ");
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push_str(&i.to_string());
                out.push_str(" = ");
                debug_fmt(out, *item);
            }
            out.push_str(" }");
        }
        JsonValue::JObject(fields) => {
            if fields.is_empty() {
                out.push_str("{}");
                return;
            }
            let mut sorted: Vec<(&[u8], u64)> =
                fields.iter().map(|(k, v)| (str_slice(*k), *v)).collect();
            sorted.sort_by(|a, b| a.0.cmp(b.0));
            out.push_str("{ ");
            for (i, (k, v)) in sorted.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push_str(&String::from_utf8_lossy(k));
                out.push_str(" = ");
                debug_fmt(out, *v);
            }
            out.push_str(" }");
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn debug_to_string(v: u64) -> u64 {
    let mut out = String::new();
    debug_fmt(&mut out, v);
    mkstr(out.into_bytes())
}
unsafe extern "C" fn debug_log(label: u64, v: u64) -> u64 {
    let rendered = debug_to_string(v);
    let mut line = sbytes(label).to_vec();
    line.extend_from_slice(b": ");
    line.extend_from_slice(sbytes(rendered));
    out_line(&line);
    v
}
unsafe extern "C" fn debug_todo(message: u64) -> u64 {
    let mut text = b"TODO: ".to_vec();
    text.extend_from_slice(sbytes(message));
    text.push(0);
    rt_crash(text.as_ptr());
}

// TASK / CMD / SUB / TIME / PLATFORM — see the TEA section below.

const TT_SUCCEED: u32 = 0;
const TT_FAIL: u32 = 1;
const TT_AND_THEN: u32 = 2;
const TT_ON_ERROR: u32 = 3;
const TT_SLEEP: u32 = 4;
const TT_NOW: u32 = 5;
const TT_SEND_APP: u32 = 6;
const TT_SEND_SELF: u32 = 7;
const TT_SPAWN: u32 = 8;
/// `Elm.Kernel.Time.setInterval interval task`: a task that, when spawned,
/// registers a repeating timer firing `task` every `interval` ms. Never
/// completes; cancellable via `Process.kill` (see `run_task`).
const TT_SET_INTERVAL: u32 = 9;
/// `Process.kill processId`: stop the timer the process's binding registered.
const TT_KILL: u32 = 10;
/// `Elm.Kernel.Http.toTask`/`task` on native: a task that never completes
/// (native has no HTTP client). `run_task` stops without delivering.
const TT_HTTP_NEVER: u32 = 11;

/// Effect-manager leaf (`command`/`subscription` value). A distinct ctor tag
/// shared by the Cmd and Sub bag walkers so it never collides with a `CT_`/`ST_`
/// or user-union index.
const LEAF: u32 = 200;

const CT_NONE: u32 = 0;
const CT_BATCH: u32 = 1;
const CT_MAP: u32 = 2;
const CT_TASK: u32 = 3;
const CT_WRITE: u32 = 4;
const CT_PORT: u32 = 5;
const CT_NAV: u32 = 6;
const CT_LOAD: u32 = 7;
const CT_RELOAD: u32 = 8;

const ST_NONE: u32 = 0;
const ST_BATCH: u32 = 1;
const ST_MAP: u32 = 2;
const ST_PORT: u32 = 4;
const ST_DOM: u32 = 5;
const ST_ANIM: u32 = 6;

unsafe fn ctor_index(v: u64) -> u32 {
    match deref(v) {
        Value::Ctor { index, .. } => *index,
        _ => crash!("expected a constructor"),
    }
}

unsafe fn closure(func: *const (), arity: i32, caps: &[u64]) -> u64 {
    let ptr = if caps.is_empty() {
        std::ptr::null()
    } else {
        caps.as_ptr()
    };
    rt_closure(func, arity, caps.len() as i32, ptr)
}

// Task constructors.
#[no_mangle]
pub unsafe extern "C" fn task_succeed(v: u64) -> u64 {
    ctor(b"TaskSucceed\0".as_ptr(), TT_SUCCEED, vec![v])
}
#[no_mangle]
pub unsafe extern "C" fn task_fail(e: u64) -> u64 {
    ctor(b"TaskFail\0".as_ptr(), TT_FAIL, vec![e])
}
#[no_mangle]
pub unsafe extern "C" fn task_and_then(f: u64, t: u64) -> u64 {
    ctor(b"TaskAndThen\0".as_ptr(), TT_AND_THEN, vec![f, t])
}
#[no_mangle]
pub unsafe extern "C" fn task_on_error(f: u64, t: u64) -> u64 {
    ctor(b"TaskOnError\0".as_ptr(), TT_ON_ERROR, vec![f, t])
}

unsafe extern "C" fn task_map_step(f: u64, a: u64) -> u64 {
    task_succeed(ap1(f, a))
}
#[no_mangle]
pub unsafe extern "C" fn task_map(f: u64, t: u64) -> u64 {
    task_and_then(closure(task_map_step as *const (), 2, &[f]), t)
}
unsafe extern "C" fn task_map2_inner(f: u64, a: u64, b: u64) -> u64 {
    ap2(f, a, b)
}
unsafe extern "C" fn task_map2_step(f: u64, tb: u64, a: u64) -> u64 {
    task_map(closure(task_map2_inner as *const (), 3, &[f, a]), tb)
}
#[no_mangle]
pub unsafe extern "C" fn task_map2(f: u64, ta: u64, tb: u64) -> u64 {
    task_and_then(closure(task_map2_step as *const (), 3, &[f, tb]), ta)
}
unsafe extern "C" fn task_map_error_step(f: u64, e: u64) -> u64 {
    task_fail(ap1(f, e))
}
#[no_mangle]
pub unsafe extern "C" fn task_map_error(f: u64, t: u64) -> u64 {
    task_on_error(closure(task_map_error_step as *const (), 2, &[f]), t)
}
unsafe extern "C" fn task_sequence_cons(v: u64, vs: u64) -> u64 {
    cons(v, vs)
}
unsafe extern "C" fn task_sequence_step(rest: u64, v: u64) -> u64 {
    task_map(closure(task_sequence_cons as *const (), 2, &[v]), task_sequence(rest))
}
#[no_mangle]
pub unsafe extern "C" fn task_sequence(tasks: u64) -> u64 {
    if rt_is_nil(tasks) {
        task_succeed(nil())
    } else {
        let head = rt_list_head(tasks);
        let tail = rt_list_tail(tasks);
        task_and_then(closure(task_sequence_step as *const (), 2, &[tail]), head)
    }
}
#[no_mangle]
pub unsafe extern "C" fn task_perform(to_msg: u64, t: u64) -> u64 {
    ctor(b"CmdTask\0".as_ptr(), CT_TASK, vec![task_map(to_msg, t)])
}
unsafe extern "C" fn task_attempt_ok(v: u64) -> u64 {
    task_succeed(res_ok(v))
}
unsafe extern "C" fn task_attempt_err(e: u64) -> u64 {
    task_succeed(res_err(e))
}
#[no_mangle]
pub unsafe extern "C" fn task_attempt(to_msg: u64, t: u64) -> u64 {
    let wrapped = task_on_error(
        closure(task_attempt_err as *const (), 1, &[]),
        task_and_then(closure(task_attempt_ok as *const (), 1, &[]), t),
    );
    ctor(b"CmdTask\0".as_ptr(), CT_TASK, vec![task_map(to_msg, wrapped)])
}

#[no_mangle]
pub unsafe extern "C" fn process_sleep(ms: u64) -> u64 {
    ctor(b"TaskSleep\0".as_ptr(), TT_SLEEP, vec![ms])
}

// Time kernel primitives (`Elm.Kernel.Time.*`). Posix/Zone/Month/Weekday and
// all calendar math now come from the bundled Time effect module
// (builtin_src/Time.elm); only these four are kernel. `now` builds the source
// ctor rep by applying the module's own `millisToPosix` to the current clock,
// deferred through a `TaskNow` task so the memoized `Time.now` CAF still reads
// the clock afresh on each run. `here`/`getZoneName` yield UTC (offset 0 —
// native has no host-timezone facility). `setInterval` is a cancellable
// repeating timer (registered/killed in `run_task`, fired by the event loop).
unsafe extern "C" fn kernel_time_now(millis_to_posix: u64) -> u64 {
    ctor(b"TaskNow\0".as_ptr(), TT_NOW, vec![millis_to_posix])
}
unsafe extern "C" fn kernel_time_here(_unit: u64) -> u64 {
    // Zone = Zone Int (List Era); UTC has offset 0 and no eras.
    task_succeed(ctor(b"Zone\0".as_ptr(), 0, vec![rt_int(0), nil()]))
}
unsafe extern "C" fn kernel_time_get_zone_name(_unit: u64) -> u64 {
    // ZoneName = Name String | Offset Int; report a 0-minute offset.
    task_succeed(ctor(b"Offset\0".as_ptr(), 1, vec![rt_int(0)]))
}
unsafe extern "C" fn kernel_time_set_interval(interval: u64, task: u64) -> u64 {
    ctor(b"SetInterval\0".as_ptr(), TT_SET_INTERVAL, vec![interval, task])
}

#[no_mangle]
pub unsafe extern "C" fn cmd_batch(cmds: u64) -> u64 {
    ctor(b"CmdBatch\0".as_ptr(), CT_BATCH, vec![cmds])
}
#[no_mangle]
pub unsafe extern "C" fn cmd_map(f: u64, cmd: u64) -> u64 {
    ctor(b"CmdMap\0".as_ptr(), CT_MAP, vec![f, cmd])
}
#[no_mangle]
pub unsafe extern "C" fn sub_batch(subs: u64) -> u64 {
    ctor(b"SubBatch\0".as_ptr(), ST_BATCH, vec![subs])
}
#[no_mangle]
pub unsafe extern "C" fn sub_map(f: u64, sub: u64) -> u64 {
    ctor(b"SubMap\0".as_ptr(), ST_MAP, vec![f, sub])
}
// A `Program` value's ctor index records which flavor it is, so the entry
// point (headless `tea_run`) and the browser driver (`alm_browser_start`) can
// dispatch on it. All flavors carry the single `impl` record as arg0.
const PROG_WORKER: u32 = 0;
const PROG_SANDBOX: u32 = 1;
const PROG_ELEMENT: u32 = 2;
const PROG_DOCUMENT: u32 = 3;
const PROG_APPLICATION: u32 = 4;

#[no_mangle]
pub unsafe extern "C" fn platform_worker(impl_: u64) -> u64 {
    ctor(b"Program\0".as_ptr(), PROG_WORKER, vec![impl_])
}
#[no_mangle]
pub unsafe extern "C" fn browser_sandbox(impl_: u64) -> u64 {
    ctor(b"Program\0".as_ptr(), PROG_SANDBOX, vec![impl_])
}
#[no_mangle]
pub unsafe extern "C" fn browser_element(impl_: u64) -> u64 {
    ctor(b"Program\0".as_ptr(), PROG_ELEMENT, vec![impl_])
}
#[no_mangle]
pub unsafe extern "C" fn browser_document(impl_: u64) -> u64 {
    ctor(b"Program\0".as_ptr(), PROG_DOCUMENT, vec![impl_])
}
#[no_mangle]
pub unsafe extern "C" fn browser_application(impl_: u64) -> u64 {
    ctor(b"Program\0".as_ptr(), PROG_APPLICATION, vec![impl_])
}

// Browser.Events subscriptions. Document-level listeners become `SubDom`
// (name + decoder); animation frames become `SubAnimation` (delta? + toMsg).
unsafe fn sub_dom(name: &[u8], decoder: u64) -> u64 {
    ctor(b"SubDom\0".as_ptr(), ST_DOM, vec![mkstr_copy(name), decoder])
}
#[no_mangle]
pub unsafe extern "C" fn bevents_on_keydown(d: u64) -> u64 {
    sub_dom(b"keydown", d)
}
#[no_mangle]
pub unsafe extern "C" fn bevents_on_keyup(d: u64) -> u64 {
    sub_dom(b"keyup", d)
}
#[no_mangle]
pub unsafe extern "C" fn bevents_on_keypress(d: u64) -> u64 {
    sub_dom(b"keypress", d)
}
#[no_mangle]
pub unsafe extern "C" fn bevents_on_click(d: u64) -> u64 {
    sub_dom(b"click", d)
}
#[no_mangle]
pub unsafe extern "C" fn bevents_on_mousemove(d: u64) -> u64 {
    sub_dom(b"mousemove", d)
}
#[no_mangle]
pub unsafe extern "C" fn bevents_on_mousedown(d: u64) -> u64 {
    sub_dom(b"mousedown", d)
}
#[no_mangle]
pub unsafe extern "C" fn bevents_on_mouseup(d: u64) -> u64 {
    sub_dom(b"mouseup", d)
}
#[no_mangle]
pub unsafe extern "C" fn bevents_on_anim_delta(to_msg: u64) -> u64 {
    ctor(b"SubAnimation\0".as_ptr(), ST_ANIM, vec![rt_bool(true), to_msg])
}
#[no_mangle]
pub unsafe extern "C" fn bevents_on_anim(to_msg: u64) -> u64 {
    ctor(b"SubAnimation\0".as_ptr(), ST_ANIM, vec![rt_bool(false), to_msg])
}

// Browser.Navigation commands. The `Key` is inert here (there is no history
// object to hold); the host performs the actual navigation.
#[no_mangle]
pub unsafe extern "C" fn nav_push_url(_key: u64, url: u64) -> u64 {
    ctor(b"CmdNav\0".as_ptr(), CT_NAV, vec![mk_int(0), url, mk_int(0)])
}
#[no_mangle]
pub unsafe extern "C" fn nav_replace_url(_key: u64, url: u64) -> u64 {
    ctor(b"CmdNav\0".as_ptr(), CT_NAV, vec![mk_int(1), url, mk_int(0)])
}
#[no_mangle]
pub unsafe extern "C" fn nav_back(_key: u64, n: u64) -> u64 {
    ctor(b"CmdNav\0".as_ptr(), CT_NAV, vec![mk_int(2), unit(), mk_int(-int_val(n))])
}
#[no_mangle]
pub unsafe extern "C" fn nav_forward(_key: u64, n: u64) -> u64 {
    ctor(b"CmdNav\0".as_ptr(), CT_NAV, vec![mk_int(2), unit(), n])
}
#[no_mangle]
pub unsafe extern "C" fn nav_load(url: u64) -> u64 {
    ctor(b"CmdLoad\0".as_ptr(), CT_LOAD, vec![url])
}
#[no_mangle]
pub unsafe extern "C" fn nav_reload() -> u64 {
    ctor(b"CmdReload\0".as_ptr(), CT_RELOAD, Vec::new())
}

// Ports. An outgoing port carries its payload (a `Json.Value` — the supported
// payload kind) straight through; the browser loop serializes it to JSON. An
// incoming port carries an identity converter (the delivered value is already a
// `Json.Value`) plus the user's `toMsg`.
#[no_mangle]
pub unsafe extern "C" fn platform_outgoing_port(name: u64, value: u64) -> u64 {
    ctor(b"CmdPort\0".as_ptr(), CT_PORT, vec![name, value])
}
#[no_mangle]
pub unsafe extern "C" fn platform_incoming_port(name: u64, to_msg: u64) -> u64 {
    ctor(b"SubPort\0".as_ptr(), ST_PORT, vec![name, identity(), to_msg])
}
#[no_mangle]
pub unsafe extern "C" fn terminal_write_line(s: u64) -> u64 {
    ctor(b"CmdWrite\0".as_ptr(), CT_WRITE, vec![s])
}

// ADDITIONAL PURE KERNELS (audit gap-fillers)

unsafe fn ap4(f: u64, a: u64, b: u64, c: u64, d: u64) -> u64 {
    let args = [a, b, c, d];
    rt_apply(f, 4, args.as_ptr())
}
unsafe fn ap5(f: u64, a: u64, b: u64, c: u64, d: u64, e: u64) -> u64 {
    let args = [a, b, c, d, e];
    rt_apply(f, 5, args.as_ptr())
}
unsafe fn tuple_xy(v: u64) -> (f64, f64) {
    if let Value::Tuple(t) = deref(v) {
        (num(t[0]), num(t[1]))
    } else {
        (0.0, 0.0)
    }
}

// -- Basics: trigonometry and float predicates --

// `tan` ported verbatim from V8's src/base/ieee754.cc (fdlibm: __kernel_tan,
// __ieee754_rem_pio2, tan) — the implementation behind `Math.tan` — so native
// results are bit-identical to the JS backend. The host libm (Apple's)
// differs from fdlibm by 1 ulp on some inputs (e.g. tan(pi/8)). Two caveats:
//
// * node/V8 is compiled by clang with its default `-ffp-contract=on`, which
//   fuses every single-use `a*b` feeding an add/sub into an FMA. Rust never
//   contracts, so those exact contractions are spelled out here with
//   `f64::mul_add` — verified bit-identical to this machine's node on a large
//   sweep. A plain (uncontracted) transcription differs from node by 1 ulp on
//   ~1.4% of arguments.
// * Arguments at or above 2^20*(pi/2) fall back to the host libm: full
//   reduction would need fdlibm's multi-precision `__kernel_rem_pio2`, and
//   such inputs keep today's (host-libm) behavior.

/// fdlibm `__kernel_tan` on ~[-pi/4, pi/4]; `y` is the tail of `x`;
/// `iy == 1` returns tan, `iy == -1` returns -1/tan.
fn k_tan(mut x: f64, mut y: f64, iy: i32) -> f64 {
    const T: [f64; 13] = [
        3.33333333333334091986e-01,  /* 3FD55555, 55555563 */
        1.33333333333201242699e-01,  /* 3FC11111, 1110FE7A */
        5.39682539762260521377e-02,  /* 3FABA1BA, 1BB341FE */
        2.18694882948595424599e-02,  /* 3F9664F4, 8406D637 */
        8.86323982359930005737e-03,  /* 3F8226E3, E96E8493 */
        3.59207910759131235356e-03,  /* 3F6D6D22, C9560328 */
        1.45620945432529025516e-03,  /* 3F57DBC8, FEE08315 */
        5.88041240820264096874e-04,  /* 3F4344D8, F2F26501 */
        2.46463134818469906812e-04,  /* 3F3026F7, 1A8D1068 */
        7.81794442939557092300e-05,  /* 3F147E88, A03792A6 */
        7.14072491382608190305e-05,  /* 3F12B80F, 32F0A7E9 */
        -1.85586374855275456654e-05, /* BEF375CB, DB605373 */
        2.59073051863633712884e-05,  /* 3EFB2A70, 74BF7AD4 */
    ];
    const ONE: f64 = 1.0;
    const PIO4: f64 = 7.85398163397448278999e-01; /* 3FE921FB, 54442D18 */
    const PIO4_LO: f64 = 3.06161699786838301793e-17; /* 3C81A626, 33145C07 */
    fn zero_low_word(x: f64) -> f64 {
        f64::from_bits(f64::to_bits(x) & 0xFFFF_FFFF_0000_0000)
    }

    let hx = (f64::to_bits(x) >> 32) as i32;
    let ix = hx & 0x7fffffff;
    if ix < 0x3E300000 {
        /* x < 2**-28 */
        if x as i64 == 0 {
            let low = f64::to_bits(x) as u32;
            if ((ix as u32 | low) | (iy + 1) as u32) == 0 {
                return ONE / x.abs();
            } else if iy == 1 {
                return x;
            } else {
                /* compute -1 / (x+y) carefully */
                let w = x + y;
                let z = zero_low_word(w);
                let v = y - (z - x);
                let a = -ONE / w;
                let t = zero_low_word(a);
                let s = t.mul_add(z, ONE);
                return a.mul_add(t.mul_add(v, s), t);
            }
        }
    }
    let big = ix >= 0x3FE59428; /* |x| >= 0.6744 */
    if big {
        if hx < 0 {
            x = -x;
            y = -y;
        }
        let z = PIO4 - x;
        let w = PIO4_LO - y;
        x = z + w;
        y = 0.0;
    }
    let z = x * x;
    let w = z * z;
    let r = w.mul_add(
        w.mul_add(w.mul_add(w.mul_add(w.mul_add(T[11], T[9]), T[7]), T[5]), T[3]),
        T[1],
    );
    let vi = w.mul_add(
        w.mul_add(w.mul_add(w.mul_add(w.mul_add(T[12], T[10]), T[8]), T[6]), T[4]),
        T[2],
    );
    let s = z * x;
    /* r = y + z*(s*(r+v)+y); r += T[0]*s — with v = z*vi and clang's fusions */
    let r = z.mul_add(s.mul_add(z.mul_add(vi, r), y), y);
    let r = T[0].mul_add(s, r);
    let w = x + r;
    if big {
        let v = iy as f64;
        let sgn = (1 - ((hx >> 30) & 2)) as f64;
        return sgn * (-2.0f64).mul_add(x - (w * w / (w + v) - r), v);
    }
    if iy == 1 {
        return w;
    }
    /* compute -1.0/(x+r) accurately */
    let z = zero_low_word(w);
    let v = r - (z - x); /* z+v = r+x */
    let a = -1.0 / w;
    let t = zero_low_word(a);
    let s = t.mul_add(z, 1.0);
    a.mul_add(t.mul_add(v, s), t)
}

/// fdlibm/V8 `__ieee754_rem_pio2`: x rem pi/2 as (n, y0, y1). The caller
/// handles |x| ~<= pi/4 and |x| >= 2^20*(pi/2) (the `__kernel_rem_pio2` case).
fn rem_pio2(x: f64) -> (i32, f64, f64) {
    const HALF: f64 = 0.5;
    /// 53 bits of 2/pi
    const INV_PIO2: f64 = 6.36619772367581382433e-01; /* 0x3FE45F30, 0x6DC9C883 */
    /// first 33 bits of pi/2
    const PIO2_1: f64 = 1.57079632673412561417e+00; /* 0x3FF921FB, 0x54400000 */
    /// pi/2 - PIO2_1
    const PIO2_1T: f64 = 6.07710050650619224932e-11; /* 0x3DD0B461, 0x1A626331 */
    /// second 33 bits of pi/2
    const PIO2_2: f64 = 6.07710050630396597660e-11; /* 0x3DD0B461, 0x1A600000 */
    /// pi/2 - (PIO2_1+PIO2_2)
    const PIO2_2T: f64 = 2.02226624879595063154e-21; /* 0x3BA3198A, 0x2E037073 */
    /// third 33 bits of pi/2
    const PIO2_3: f64 = 2.02226624871116645580e-21; /* 0x3BA3198A, 0x2E000000 */
    /// pi/2 - (PIO2_1+PIO2_2+PIO2_3)
    const PIO2_3T: f64 = 8.47842766036889956997e-32; /* 0x397B839A, 0x252049C1 */
    const NPIO2_HW: [u32; 32] = [
        0x3FF921FB, 0x400921FB, 0x4012D97C, 0x401921FB, 0x401F6A7A, 0x4022D97C, 0x4025FDBB,
        0x402921FB, 0x402C463A, 0x402F6A7A, 0x4031475C, 0x4032D97C, 0x40346B9C, 0x4035FDBB,
        0x40378FDB, 0x403921FB, 0x403AB41B, 0x403C463A, 0x403DD85A, 0x403F6A7A, 0x40407E4C,
        0x4041475C, 0x4042106C, 0x4042D97C, 0x4043A28C, 0x40446B9C, 0x404534AC, 0x4045FDBB,
        0x4046C6CB, 0x40478FDB, 0x404858EB, 0x404921FB,
    ];

    let hx = (f64::to_bits(x) >> 32) as i32;
    let ix = (hx & 0x7fffffff) as u32;

    if ix < 0x4002D97C {
        /* |x| < 3pi/4, special case with n=+-1 */
        if hx > 0 {
            let mut z = x - PIO2_1;
            if ix != 0x3FF921FB {
                /* 33+53 bit pi is good enough */
                let y0 = z - PIO2_1T;
                let y1 = (z - y0) - PIO2_1T;
                return (1, y0, y1);
            } else {
                /* near pi/2, use 33+33+53 bit pi */
                z -= PIO2_2;
                let y0 = z - PIO2_2T;
                let y1 = (z - y0) - PIO2_2T;
                return (1, y0, y1);
            }
        } else {
            /* negative x */
            let mut z = x + PIO2_1;
            if ix != 0x3FF921FB {
                let y0 = z + PIO2_1T;
                let y1 = (z - y0) + PIO2_1T;
                return (-1, y0, y1);
            } else {
                z += PIO2_2;
                let y0 = z + PIO2_2T;
                let y1 = (z - y0) + PIO2_2T;
                return (-1, y0, y1);
            }
        }
    }
    /* |x| ~<= 2^19*(pi/2), medium size (the caller excludes larger x) */
    let t = x.abs();
    let n = t.mul_add(INV_PIO2, HALF) as i32;
    let f_n = n as f64;
    let mut r = (-f_n).mul_add(PIO2_1, t); /* t - fn*pio2_1 (exact product) */
    let mut w = f_n * PIO2_1T; /* 1st round good to 85 bits */
    let mut y0;
    if n < 32 && ix != NPIO2_HW[(n - 1) as usize] {
        y0 = r - w; /* quick check no cancellation */
    } else {
        let j = (ix >> 20) as i32;
        y0 = r - w;
        let high = (f64::to_bits(y0) >> 52) as i32 & 0x7ff;
        if j - high > 16 {
            /* 2nd iteration needed, good to 118 */
            let t2 = r;
            w = f_n * PIO2_2;
            r = t2 - w;
            w = f_n.mul_add(PIO2_2T, -((t2 - r) - w));
            y0 = r - w;
            let high = (f64::to_bits(y0) >> 52) as i32 & 0x7ff;
            if j - high > 49 {
                /* 3rd iteration needed, 151 bits acc */
                let t3 = r;
                w = f_n * PIO2_3;
                r = t3 - w;
                w = f_n.mul_add(PIO2_3T, -((t3 - r) - w));
                y0 = r - w;
            }
        }
    }
    let y1 = (r - y0) - w;
    if hx < 0 {
        (-n, -y0, -y1)
    } else {
        (n, y0, y1)
    }
}

/// fdlibm/V8 `Math.tan`.
fn js_tan(x: f64) -> f64 {
    let ix = (f64::to_bits(x) >> 32) as u32 & 0x7fffffff;
    /* |x| ~< pi/4 */
    if ix <= 0x3FE921FB {
        return k_tan(x, 0.0, 1);
    }
    /* tan(Inf or NaN) is NaN */
    if ix >= 0x7FF00000 {
        return x - x;
    }
    if ix > 0x413921FB {
        /* beyond 2^20*(pi/2): host-libm fallback (see module comment) */
        return x.tan();
    }
    /* argument reduction */
    let (n, y0, y1) = rem_pio2(x);
    /* 1 -> n even, -1 -> n odd */
    k_tan(y0, y1, 1 - ((n & 1) << 1))
}

// A unary f64 method wrapped as a runtime float op.
macro_rules! unary_float {
    ($name:ident, $method:ident) => {
        #[no_mangle]
        pub unsafe extern "C" fn $name(x: u64) -> u64 {
            rt_float(num(x).$method())
        }
    };
}
unary_float!(basics_cos, cos);
unary_float!(basics_sin, sin);
#[no_mangle]
pub unsafe extern "C" fn basics_tan(x: u64) -> u64 {
    rt_float(js_tan(num(x)))
}
unary_float!(basics_acos, acos);
unary_float!(basics_asin, asin);
unary_float!(basics_atan, atan);
#[no_mangle]
pub unsafe extern "C" fn basics_atan2(y: u64, x: u64) -> u64 {
    rt_float(num(y).atan2(num(x)))
}
#[no_mangle]
pub unsafe extern "C" fn basics_degrees(d: u64) -> u64 {
    rt_float(num(d) * std::f64::consts::PI / 180.0)
}
#[no_mangle]
pub unsafe extern "C" fn basics_radians(r: u64) -> u64 {
    rt_float(num(r))
}
#[no_mangle]
pub unsafe extern "C" fn basics_turns(t: u64) -> u64 {
    rt_float(num(t) * 2.0 * std::f64::consts::PI)
}
#[no_mangle]
pub unsafe extern "C" fn basics_from_polar(p: u64) -> u64 {
    let (r, theta) = tuple_xy(p);
    pair(rt_float(r * theta.cos()), rt_float(r * theta.sin()))
}
#[no_mangle]
pub unsafe extern "C" fn basics_to_polar(p: u64) -> u64 {
    let (x, y) = tuple_xy(p);
    pair(rt_float((x * x + y * y).sqrt()), rt_float(y.atan2(x)))
}
#[no_mangle]
pub unsafe extern "C" fn basics_is_nan(x: u64) -> u64 {
    rt_bool(num(x).is_nan())
}
#[no_mangle]
pub unsafe extern "C" fn basics_is_infinite(x: u64) -> u64 {
    rt_bool(num(x).is_infinite())
}

// -- Bitwise: 32-bit, matching JS semantics --
macro_rules! bit_binop {
    ($name:ident, $op:tt) => {
        #[no_mangle]
        pub unsafe extern "C" fn $name(a: u64, b: u64) -> u64 {
            mk_int(((int_val(a) as i32) $op (int_val(b) as i32)) as i64)
        }
    };
}
bit_binop!(bitwise_and, &);
bit_binop!(bitwise_or, |);
bit_binop!(bitwise_xor, ^);
#[no_mangle]
pub unsafe extern "C" fn bitwise_complement(a: u64) -> u64 {
    mk_int((!(int_val(a) as i32)) as i64)
}
#[no_mangle]
pub unsafe extern "C" fn bitwise_shift_left_by(offset: u64, a: u64) -> u64 {
    mk_int(((int_val(a) as i32) << (int_val(offset) as u32 & 31)) as i64)
}
#[no_mangle]
pub unsafe extern "C" fn bitwise_shift_right_by(offset: u64, a: u64) -> u64 {
    mk_int(((int_val(a) as i32) >> (int_val(offset) as u32 & 31)) as i64)
}
#[no_mangle]
pub unsafe extern "C" fn bitwise_shift_right_zf_by(offset: u64, a: u64) -> u64 {
    mk_int(((int_val(a) as u32) >> (int_val(offset) as u32 & 31)) as i64)
}

// -- Char --
#[no_mangle]
pub unsafe extern "C" fn char_is_alpha_num(c: u64) -> u64 {
    let n = as_int(c);
    rt_bool(
        (b'a' as i64..=b'z' as i64).contains(&n)
            || (b'A' as i64..=b'Z' as i64).contains(&n)
            || (b'0' as i64..=b'9' as i64).contains(&n),
    )
}
#[no_mangle]
pub unsafe extern "C" fn char_is_hex_digit(c: u64) -> u64 {
    let n = as_int(c);
    rt_bool(
        (b'0' as i64..=b'9' as i64).contains(&n)
            || (b'a' as i64..=b'f' as i64).contains(&n)
            || (b'A' as i64..=b'F' as i64).contains(&n),
    )
}

// Result.mapN family: return the first `Err`, else apply `f` to the `Ok`s.
macro_rules! result_mapn {
    ($(#[$attr:meta])* $vis:vis $name:ident, $ap:ident, $($arg:ident),+) => {
        $(#[$attr])*
        $vis unsafe extern "C" fn $name(f: u64, $($arg: u64),+) -> u64 {
            for r in [$($arg),+] {
                if !is_ctor0(r) {
                    return r;
                }
            }
            res_ok($ap(f, $(rt_ctor_arg($arg, 0)),+))
        }
    };
}
result_mapn!(#[no_mangle] pub result_map2, ap2, a, b);
result_mapn!(#[no_mangle] pub result_map3, ap3, a, b, c);
result_mapn!(#[no_mangle] pub result_map4, ap4, a, b, c, d);
result_mapn!(#[no_mangle] pub result_map5, ap5, a, b, c, d, e);

// -- String folds --
#[no_mangle]
pub unsafe extern "C" fn string_foldl(f: u64, init: u64, s: u64) -> u64 {
    let text: String = String::from_utf8_lossy(sbytes(s)).into_owned();
    let mut acc = init;
    for ch in text.chars() {
        acc = ap2(f, rt_chr(ch as i32), acc);
    }
    acc
}
#[no_mangle]
pub unsafe extern "C" fn string_foldr(f: u64, init: u64, s: u64) -> u64 {
    let text: String = String::from_utf8_lossy(sbytes(s)).into_owned();
    let mut acc = init;
    for ch in text.chars().rev() {
        acc = ap2(f, rt_chr(ch as i32), acc);
    }
    acc
}

// -- Set/Array extras --
#[no_mangle]
pub unsafe extern "C" fn set_partition(f: u64, s: u64) -> u64 {
    let mut yes = Vec::new();
    let mut no = Vec::new();
    for x in set_elems(s) {
        if rt_is_true(ap1(f, x)) {
            yes.push((x, 0));
        } else {
            no.push((x, 0));
        }
    }
    pair(mk_set(tbuild(&yes)), mk_set(tbuild(&no)))
}
#[no_mangle]
pub unsafe extern "C" fn array_append(a: u64, b: u64) -> u64 {
    let mut els = arr_elems(a);
    els.extend(arr_elems(b));
    arr_from_slice(&els)
}
#[no_mangle]
pub unsafe extern "C" fn array_to_indexed_list(a: u64) -> u64 {
    let items: Vec<u64> = arr_elems(a)
        .iter()
        .enumerate()
        .map(|(i, &x)| pair(mk_int(i as i64), x))
        .collect();
    list_from_slice(&items)
}

// DICT / SET / ARRAY
//
// Immutable collections over uniform value words. Dict and Set keep their
// contents sorted by `value_cmp` (so `comparable` keys work for any type);
// Array keeps insertion order. Operations copy — bump-allocated, never freed
// like everything here. O(n) inserts (a sorted Vec, not a balanced tree) —
// simple and correct; the tree can come later if it matters.

// PERSISTENT WEIGHT-BALANCED TREE (Adams' variant, delta=3 gamma=2), keyed by
// `value_cmp`. Backs both Dict and Set. Nodes are immutable and bump-allocated;
// an update path-copies the O(log n) nodes on the search path and shares the
// rest, so a fold that builds N entries allocates O(N log N) nodes rather than
// copying an O(n) array N times (O(N²)). Not freed yet — reference counting is
// a later stage; this stage removes the per-update copy that caused the OOMs.

struct TNode {
    key: u64,
    val: u64,
    size: u32,
    left: u64,
    right: u64,
}
const WBT_DELTA: u32 = 3;
const WBT_GAMMA: u32 = 2;

#[inline]
unsafe fn tref<'a>(n: u64) -> &'a TNode {
    &*(n as *const TNode)
}
#[inline]
unsafe fn tsize(n: u64) -> u32 {
    if n == 0 {
        0
    } else {
        tref(n).size
    }
}
unsafe fn tnode(key: u64, val: u64, left: u64, right: u64) -> u64 {
    let size = 1 + tsize(left) + tsize(right);
    // Allocate through the pooled `alm_alloc` (amortized GC lock) rather than
    // `Box::new` (plain GC_malloc, locked per node) — Dict/Set/Array building
    // path-copies O(log n) nodes per update, so the per-node lock dominated.
    let p = alm_alloc(core::mem::size_of::<TNode>() as u64) as *mut TNode;
    p.write(TNode { key, val, size, left, right });
    p as u64
}
unsafe fn t_single_l(k: u64, v: u64, l: u64, r: u64) -> u64 {
    let rr = tref(r);
    tnode(rr.key, rr.val, tnode(k, v, l, rr.left), rr.right)
}
unsafe fn t_single_r(k: u64, v: u64, l: u64, r: u64) -> u64 {
    let ll = tref(l);
    tnode(ll.key, ll.val, ll.left, tnode(k, v, ll.right, r))
}
unsafe fn t_double_l(k: u64, v: u64, l: u64, r: u64) -> u64 {
    let (rr, rl) = (tref(r), tref(tref(r).left));
    tnode(
        rl.key,
        rl.val,
        tnode(k, v, l, rl.left),
        tnode(rr.key, rr.val, rl.right, rr.right),
    )
}
unsafe fn t_double_r(k: u64, v: u64, l: u64, r: u64) -> u64 {
    let (ll, lr) = (tref(l), tref(tref(l).right));
    tnode(
        lr.key,
        lr.val,
        tnode(ll.key, ll.val, ll.left, lr.left),
        tnode(k, v, lr.right, r),
    )
}
unsafe fn tbalance(k: u64, v: u64, l: u64, r: u64) -> u64 {
    let (ln, rn) = (tsize(l), tsize(r));
    if ln + rn <= 1 {
        tnode(k, v, l, r)
    } else if rn > WBT_DELTA * ln {
        let rr = tref(r);
        if tsize(rr.left) < WBT_GAMMA * tsize(rr.right) {
            t_single_l(k, v, l, r)
        } else {
            t_double_l(k, v, l, r)
        }
    } else if ln > WBT_DELTA * rn {
        let ll = tref(l);
        if tsize(ll.right) < WBT_GAMMA * tsize(ll.left) {
            t_single_r(k, v, l, r)
        } else {
            t_double_r(k, v, l, r)
        }
    } else {
        tnode(k, v, l, r)
    }
}
/// Key comparison for the ordered-collection trees, with an inlined fast path
/// for two tagged ints (a direct i64 compare) so the hot Dict/Set/Array loops
/// avoid a call into the large general `value_cmp` per node.
#[inline]
unsafe fn key_cmp(a: u64, b: u64) -> i32 {
    if is_int(a) && is_int(b) {
        let (x, y) = (int_val(a), int_val(b));
        return (x > y) as i32 - (x < y) as i32;
    }
    value_cmp(a, b)
}
unsafe fn tinsert(n: u64, k: u64, v: u64) -> u64 {
    if n == 0 {
        return tnode(k, v, 0, 0);
    }
    let nd = tref(n);
    match key_cmp(k, nd.key) {
        c if c < 0 => tbalance(nd.key, nd.val, tinsert(nd.left, k, v), nd.right),
        c if c > 0 => tbalance(nd.key, nd.val, nd.left, tinsert(nd.right, k, v)),
        _ => tnode(k, v, nd.left, nd.right),
    }
}
unsafe fn tfind(n: u64, k: u64) -> Option<u64> {
    let mut cur = n;
    while cur != 0 {
        let nd = tref(cur);
        match key_cmp(k, nd.key) {
            c if c < 0 => cur = nd.left,
            c if c > 0 => cur = nd.right,
            _ => return Some(nd.val),
        }
    }
    None
}
unsafe fn t_min(n: u64) -> (u64, u64) {
    let mut cur = n;
    loop {
        let nd = tref(cur);
        if nd.left == 0 {
            return (nd.key, nd.val);
        }
        cur = nd.left;
    }
}
unsafe fn t_delmin(n: u64) -> u64 {
    let nd = tref(n);
    if nd.left == 0 {
        nd.right
    } else {
        tbalance(nd.key, nd.val, t_delmin(nd.left), nd.right)
    }
}
unsafe fn t_glue(l: u64, r: u64) -> u64 {
    if l == 0 {
        r
    } else if r == 0 {
        l
    } else {
        let (mk, mv) = t_min(r);
        tbalance(mk, mv, l, t_delmin(r))
    }
}
unsafe fn tremove(n: u64, k: u64) -> u64 {
    if n == 0 {
        return 0;
    }
    let nd = tref(n);
    match key_cmp(k, nd.key) {
        c if c < 0 => tbalance(nd.key, nd.val, tremove(nd.left, k), nd.right),
        c if c > 0 => tbalance(nd.key, nd.val, nd.left, tremove(nd.right, k)),
        _ => t_glue(nd.left, nd.right),
    }
}
unsafe fn tcollect(n: u64, out: &mut Vec<(u64, u64)>) {
    if n == 0 {
        return;
    }
    let nd = tref(n);
    tcollect(nd.left, out);
    out.push((nd.key, nd.val));
    tcollect(nd.right, out);
}
/// A balanced tree from already-sorted, deduplicated pairs, in O(n).
unsafe fn tbuild(items: &[(u64, u64)]) -> u64 {
    if items.is_empty() {
        return 0;
    }
    let mid = items.len() / 2;
    let (k, v) = items[mid];
    tnode(k, v, tbuild(&items[..mid]), tbuild(&items[mid + 1..]))
}
unsafe fn tmap(n: u64, f: u64) -> u64 {
    if n == 0 {
        return 0;
    }
    let nd = tref(n);
    // Post-order-ish; keys and shape unchanged, only values remapped.
    let left = tmap(nd.left, f);
    let val = ap2(f, nd.key, nd.val);
    let right = tmap(nd.right, f);
    tnode(nd.key, val, left, right)
}

// Distinct accessors per variant: keeping them separate (rather than one that
// matches both Dict and Set) is also what stops LLVM's function-merging pass
// from folding the identical-looking set_*/dict_* wrappers into thunks with
// external linkage — which duplicated symbols against the runtime archive.
#[inline]
unsafe fn dict_root(v: u64) -> u64 {
    match deref(v) {
        Value::Dict(r) => *r,
        _ => 0,
    }
}
#[inline]
unsafe fn set_root(v: u64) -> u64 {
    match deref(v) {
        Value::Set(r) => *r,
        _ => 0,
    }
}
unsafe fn troot_pairs(root: u64) -> Vec<(u64, u64)> {
    let mut out = Vec::with_capacity(tsize(root) as usize);
    tcollect(root, &mut out);
    out
}
unsafe fn dict_pairs(v: u64) -> Vec<(u64, u64)> {
    troot_pairs(dict_root(v))
}
unsafe fn set_elems(v: u64) -> Vec<u64> {
    troot_pairs(set_root(v)).into_iter().map(|(k, _)| k).collect()
}
#[inline]
unsafe fn mk_dict(root: u64) -> u64 {
    alloc(Value::Dict(root))
}
#[inline]
unsafe fn mk_set(root: u64) -> u64 {
    alloc(Value::Set(root))
}

// Array = Elm's own: a 32-way tree of the elements that fill whole leaves,
// and a tail of the ones left over (fewer than 32). A node — of the tree, a
// leaf, the tail — is a count and then that many words, allocated as it is:
// the collector reads it a word at a time like anything else.
const ARR_WIDTH: usize = 32;

/// A node with room for `n` words, none of them written yet: the caller
/// writes them all before anything else can allocate.
#[inline(always)]
unsafe fn anode_new(n: usize) -> *mut u64 {
    let node = immix_alloc((n + 1) * 8, 8) as *mut u64;
    *node = n as u64;
    node
}
#[inline(always)]
unsafe fn anode_len(node: u64) -> usize {
    if node == 0 {
        0
    } else {
        *(node as *const u64) as usize
    }
}
#[inline(always)]
unsafe fn anode_at(node: u64, i: usize) -> u64 {
    *(node as *const u64).add(1 + i)
}
unsafe fn anode_items<'a>(node: u64) -> &'a [u64] {
    if node == 0 {
        &[]
    } else {
        std::slice::from_raw_parts((node as *const u64).add(1), anode_len(node))
    }
}
unsafe fn anode_of(items: &[u64]) -> u64 {
    let node = anode_new(items.len());
    std::ptr::copy_nonoverlapping(items.as_ptr(), node.add(1), items.len());
    node as u64
}
/// A copy of `node` with room for `extra` more words after its own, which
/// the caller writes.
unsafe fn anode_copy(node: u64, extra: usize) -> *mut u64 {
    let n = anode_len(node);
    let copy = anode_new(n + extra);
    if n > 0 {
        std::ptr::copy_nonoverlapping((node as *const u64).add(1), copy.add(1), n);
    }
    copy
}

#[inline(always)]
unsafe fn arr_parts(v: u64) -> (u32, u32, u64, u64) {
    match deref(v) {
        Value::Array { len, shift, tree, tail } => (*len, *shift, *tree, *tail),
        _ => (0, 5, 0, 0),
    }
}
#[inline]
unsafe fn mk_array(len: u32, shift: u32, tree: u64, tail: u64) -> u64 {
    alloc(Value::Array { len, shift, tree, tail })
}
/// Where the tail starts: the elements before it fill whole leaves.
#[inline(always)]
fn arr_tail_start(len: u32) -> u32 {
    (len >> 5) << 5
}
unsafe fn arr_from_slice(items: &[u64]) -> u64 {
    let len = items.len();
    let start = (len >> 5) << 5;
    let tail = if start < len { anode_of(&items[start..]) } else { 0 };
    if start == 0 {
        return mk_array(len as u32, 5, 0, tail);
    }
    // The leaves, then the nodes over them, level by level until there is
    // one: the root. `shift` is that of the level being made.
    let mut level: Vec<u64> = items[..start].chunks(ARR_WIDTH).map(|chunk| anode_of(chunk)).collect();
    let mut shift = 5;
    loop {
        let over: Vec<u64> = level.chunks(ARR_WIDTH).map(|chunk| anode_of(chunk)).collect();
        if over.len() == 1 {
            return mk_array(len as u32, shift, over[0], tail);
        }
        level = over;
        shift += 5;
    }
}
unsafe fn arr_collect(node: u64, shift: u32, out: &mut Vec<u64>) {
    let items = anode_items(node);
    if shift == 0 {
        out.extend_from_slice(items);
    } else {
        for &child in items {
            arr_collect(child, shift - 5, out);
        }
    }
}
unsafe fn arr_elems_of(len: u32, shift: u32, tree: u64, tail: u64) -> Vec<u64> {
    let mut out = Vec::with_capacity(len as usize);
    if tree != 0 {
        arr_collect(tree, shift, &mut out);
    }
    out.extend_from_slice(anode_items(tail));
    out
}
unsafe fn arr_elems(v: u64) -> Vec<u64> {
    let (len, shift, tree, tail) = arr_parts(v);
    arr_elems_of(len, shift, tree, tail)
}
/// The node `node` with element `i` under it replaced: a copy of it, and of
/// the one node on the way down at each level below.
unsafe fn arr_set_under(node: u64, shift: u32, i: u32, v: u64) -> u64 {
    let copy = anode_copy(node, 0);
    if shift == 0 {
        *copy.add(1 + (i & 31) as usize) = v;
    } else {
        let at = ((i >> shift) & 31) as usize;
        *copy.add(1 + at) = arr_set_under(anode_at(node, at), shift - 5, i, v);
    }
    copy as u64
}
/// The nodes from one at `shift` down to `leaf`, each with one child.
unsafe fn arr_path(shift: u32, leaf: u64) -> u64 {
    if shift == 5 {
        anode_of(&[leaf])
    } else {
        let below = arr_path(shift - 5, leaf);
        anode_of(&[below])
    }
}
/// The node `node` (at `shift`) with `leaf` added as leaf number `index` of
/// the tree: the next one, so it goes at the right-hand edge.
unsafe fn arr_add_leaf(node: u64, shift: u32, index: u32, leaf: u64) -> u64 {
    let n = anode_len(node);
    if shift == 5 {
        let copy = anode_copy(node, 1);
        *copy.add(1 + n) = leaf;
        return copy as u64;
    }
    let at = ((index >> (shift - 5)) & 31) as usize;
    if at < n {
        let copy = anode_copy(node, 0);
        *copy.add(1 + at) = arr_add_leaf(anode_at(node, at), shift - 5, index, leaf);
        copy as u64
    } else {
        let below = arr_path(shift - 5, leaf);
        let copy = anode_copy(node, 1);
        *copy.add(1 + n) = below;
        copy as u64
    }
}

// -- Dict --

#[no_mangle]
pub unsafe extern "C" fn dict_singleton(k: u64, v: u64) -> u64 {
    mk_dict(tnode(k, v, 0, 0))
}
#[no_mangle]
pub unsafe extern "C" fn dict_insert(k: u64, v: u64, d: u64) -> u64 {
    mk_dict(tinsert(dict_root(d), k, v))
}
#[no_mangle]
pub unsafe extern "C" fn dict_get(k: u64, d: u64) -> u64 {
    match tfind(dict_root(d), k) {
        Some(v) => just(v),
        None => nothing(),
    }
}
#[no_mangle]
pub unsafe extern "C" fn dict_remove(k: u64, d: u64) -> u64 {
    mk_dict(tremove(dict_root(d), k))
}
#[no_mangle]
pub unsafe extern "C" fn dict_member(k: u64, d: u64) -> u64 {
    rt_bool(tfind(dict_root(d), k).is_some())
}
#[no_mangle]
pub unsafe extern "C" fn dict_is_empty(d: u64) -> u64 {
    rt_bool(dict_root(d) == 0)
}
#[no_mangle]
pub unsafe extern "C" fn dict_size(d: u64) -> u64 {
    mk_int(tsize(dict_root(d)) as i64)
}
#[no_mangle]
pub unsafe extern "C" fn dict_keys(d: u64) -> u64 {
    let ks: Vec<u64> = dict_pairs(d).iter().map(|(k, _)| *k).collect();
    list_from_slice(&ks)
}
#[no_mangle]
pub unsafe extern "C" fn dict_values(d: u64) -> u64 {
    let vs: Vec<u64> = dict_pairs(d).iter().map(|(_, v)| *v).collect();
    list_from_slice(&vs)
}
#[no_mangle]
pub unsafe extern "C" fn dict_to_list(d: u64) -> u64 {
    let items: Vec<u64> = dict_pairs(d).iter().map(|(k, v)| pair(*k, *v)).collect();
    list_from_slice(&items)
}
#[no_mangle]
pub unsafe extern "C" fn dict_from_list(list: u64) -> u64 {
    let mut root = 0u64;
    // Head-first: later entries override earlier (Elm semantics).
    for p in to_vec(list) {
        if let Value::Tuple(kv) = deref(p) {
            root = tinsert(root, kv[0], kv[1]);
        }
    }
    mk_dict(root)
}
/// Fold `f` over element words in order (`rev` = right fold, tail-to-head).
/// Backs the `foldl`/`foldr` kernels for Set/Array/Deque.
unsafe fn fold_words(elems: Vec<u64>, init: u64, f: u64, rev: bool) -> u64 {
    let mut acc = init;
    if rev {
        for &x in elems.iter().rev() {
            acc = ap2(f, x, acc);
        }
    } else {
        for &x in &elems {
            acc = ap2(f, x, acc);
        }
    }
    acc
}
/// Fold `f` over key/value pairs in order (`rev` = right fold). Backs the
/// Dict `foldl`/`foldr` kernels, which pass both key and value to `f`.
unsafe fn fold_pairs(pairs: Vec<(u64, u64)>, init: u64, f: u64, rev: bool) -> u64 {
    let mut acc = init;
    if rev {
        for &(k, v) in pairs.iter().rev() {
            acc = ap3(f, k, v, acc);
        }
        // A loop that goes backwards may keep, of the buffer, only a pointer
        // one element before it, and the collector takes that for a reference
        // when the element is a word (see `immix_mark_interior`). These are
        // two: this keeps the buffer's owner in the frame for as long as the
        // loop runs.
        std::hint::black_box(&pairs);
    } else {
        for &(k, v) in &pairs {
            acc = ap3(f, k, v, acc);
        }
    }
    acc
}
#[no_mangle]
pub unsafe extern "C" fn dict_foldl(f: u64, init: u64, d: u64) -> u64 {
    fold_pairs(dict_pairs(d), init, f, false)
}
#[no_mangle]
pub unsafe extern "C" fn dict_foldr(f: u64, init: u64, d: u64) -> u64 {
    fold_pairs(dict_pairs(d), init, f, true)
}
#[no_mangle]
pub unsafe extern "C" fn dict_map(f: u64, d: u64) -> u64 {
    mk_dict(tmap(dict_root(d), f))
}
#[no_mangle]
pub unsafe extern "C" fn dict_filter(f: u64, d: u64) -> u64 {
    let kept: Vec<(u64, u64)> = dict_pairs(d)
        .into_iter()
        .filter(|&(k, v)| rt_is_true(ap2(f, k, v)))
        .collect();
    mk_dict(tbuild(&kept))
}
#[no_mangle]
pub unsafe extern "C" fn dict_update(k: u64, f: u64, d: u64) -> u64 {
    match tupdate(dict_root(d), k, f) {
        Some(root) => mk_dict(root),
        None => dict_remove(k, d),
    }
}
/// `Dict.update` in one walk where `alter` gives a value to keep (counting,
/// the commonest use, always does): the walk is `tinsert`'s, and what is at
/// the key is handed to `alter` at the bottom of it. `None` where `alter`
/// gave `Nothing`, which is for `tremove`. (Looking the key up and then
/// putting it in compared the key with every node on the way down twice.)
unsafe fn tupdate(n: u64, k: u64, alter: u64) -> Option<u64> {
    let kept = |result: u64| match deref(result) {
        Value::Ctor { index: 0, .. } => Some(ctor_get(result, 0)),
        _ => None,
    };
    if n == 0 {
        return Some(tnode(k, kept(ap1(alter, nothing()))?, 0, 0));
    }
    let nd = tref(n);
    match key_cmp(k, nd.key) {
        c if c < 0 => Some(tbalance(nd.key, nd.val, tupdate(nd.left, k, alter)?, nd.right)),
        c if c > 0 => Some(tbalance(nd.key, nd.val, nd.left, tupdate(nd.right, k, alter)?)),
        _ => Some(tnode(k, kept(ap1(alter, just(nd.val)))?, nd.left, nd.right)),
    }
}
#[no_mangle]
pub unsafe extern "C" fn dict_union(a: u64, b: u64) -> u64 {
    // Keep all keys; on conflict `a` wins (insert a's entries over b).
    let mut root = dict_root(b);
    for &(k, v) in &dict_pairs(a) {
        root = tinsert(root, k, v);
    }
    mk_dict(root)
}
#[no_mangle]
pub unsafe extern "C" fn dict_intersect(a: u64, b: u64) -> u64 {
    let broot = dict_root(b);
    let kept: Vec<(u64, u64)> = dict_pairs(a)
        .into_iter()
        .filter(|&(k, _)| tfind(broot, k).is_some())
        .collect();
    mk_dict(tbuild(&kept))
}
#[no_mangle]
pub unsafe extern "C" fn dict_diff(a: u64, b: u64) -> u64 {
    let broot = dict_root(b);
    let kept: Vec<(u64, u64)> = dict_pairs(a)
        .into_iter()
        .filter(|&(k, _)| tfind(broot, k).is_none())
        .collect();
    mk_dict(tbuild(&kept))
}
#[no_mangle]
pub unsafe extern "C" fn dict_partition(f: u64, d: u64) -> u64 {
    let mut yes = Vec::new();
    let mut no = Vec::new();
    for (k, v) in dict_pairs(d) {
        if rt_is_true(ap2(f, k, v)) {
            yes.push((k, v));
        } else {
            no.push((k, v));
        }
    }
    pair(mk_dict(tbuild(&yes)), mk_dict(tbuild(&no)))
}
#[no_mangle]
pub unsafe extern "C" fn dict_merge(
    left_step: u64,
    both_step: u64,
    right_step: u64,
    left: u64,
    right: u64,
    initial: u64,
) -> u64 {
    // Collect first: the step closures allocate.
    let la = dict_pairs(left);
    let ra = dict_pairs(right);
    let mut acc = initial;
    let (mut i, mut j) = (0usize, 0usize);
    while i < la.len() && j < ra.len() {
        let (lk, lv) = la[i];
        let (rk, rv) = ra[j];
        match value_cmp(lk, rk) {
            c if c < 0 => {
                acc = ap3(left_step, lk, lv, acc);
                i += 1;
            }
            c if c > 0 => {
                acc = ap3(right_step, rk, rv, acc);
                j += 1;
            }
            _ => {
                acc = ap4(both_step, lk, lv, rv, acc);
                i += 1;
                j += 1;
            }
        }
    }
    while i < la.len() {
        acc = ap3(left_step, la[i].0, la[i].1, acc);
        i += 1;
    }
    while j < ra.len() {
        acc = ap3(right_step, ra[j].0, ra[j].1, acc);
        j += 1;
    }
    acc
}

// -- Set --

#[no_mangle]
pub unsafe extern "C" fn set_singleton(x: u64) -> u64 {
    mk_set(tnode(x, 0, 0, 0))
}
#[no_mangle]
pub unsafe extern "C" fn set_insert(x: u64, s: u64) -> u64 {
    mk_set(tinsert(set_root(s), x, 0))
}
#[no_mangle]
pub unsafe extern "C" fn set_remove(x: u64, s: u64) -> u64 {
    mk_set(tremove(set_root(s), x))
}
#[no_mangle]
pub unsafe extern "C" fn set_member(x: u64, s: u64) -> u64 {
    rt_bool(tfind(set_root(s), x).is_some())
}
#[no_mangle]
pub unsafe extern "C" fn set_is_empty(s: u64) -> u64 {
    rt_bool(set_root(s) == 0)
}
#[no_mangle]
pub unsafe extern "C" fn set_size(s: u64) -> u64 {
    mk_int(tsize(set_root(s)) as i64)
}
#[no_mangle]
pub unsafe extern "C" fn set_to_list(s: u64) -> u64 {
    list_from_slice(&set_elems(s))
}
#[no_mangle]
pub unsafe extern "C" fn set_from_list(list: u64) -> u64 {
    let mut root = 0u64;
    for x in to_vec(list) {
        root = tinsert(root, x, 0);
    }
    mk_set(root)
}
#[no_mangle]
pub unsafe extern "C" fn set_union(a: u64, b: u64) -> u64 {
    let mut root = set_root(b);
    for &x in &set_elems(a) {
        root = tinsert(root, x, 0);
    }
    mk_set(root)
}
#[no_mangle]
pub unsafe extern "C" fn set_intersect(a: u64, b: u64) -> u64 {
    let broot = set_root(b);
    let kept: Vec<(u64, u64)> = set_elems(a)
        .into_iter()
        .filter(|&x| tfind(broot, x).is_some())
        .map(|x| (x, 0))
        .collect();
    mk_set(tbuild(&kept))
}
#[no_mangle]
pub unsafe extern "C" fn set_diff(a: u64, b: u64) -> u64 {
    let broot = set_root(b);
    let kept: Vec<(u64, u64)> = set_elems(a)
        .into_iter()
        .filter(|&x| tfind(broot, x).is_none())
        .map(|x| (x, 0))
        .collect();
    mk_set(tbuild(&kept))
}
#[no_mangle]
pub unsafe extern "C" fn set_foldl(f: u64, init: u64, s: u64) -> u64 {
    fold_words(set_elems(s), init, f, false)
}
#[no_mangle]
pub unsafe extern "C" fn set_foldr(f: u64, init: u64, s: u64) -> u64 {
    fold_words(set_elems(s), init, f, true)
}
#[no_mangle]
pub unsafe extern "C" fn set_map(f: u64, s: u64) -> u64 {
    let mut root = 0u64;
    for &x in &set_elems(s) {
        root = tinsert(root, ap1(f, x), 0);
    }
    mk_set(root)
}
#[no_mangle]
pub unsafe extern "C" fn set_filter(f: u64, s: u64) -> u64 {
    let kept: Vec<(u64, u64)> = set_elems(s)
        .into_iter()
        .filter(|&x| rt_is_true(ap1(f, x)))
        .map(|x| (x, 0))
        .collect();
    mk_set(tbuild(&kept))
}

// -- Array --

#[no_mangle]
pub unsafe extern "C" fn array_is_empty(a: u64) -> u64 {
    rt_bool(arr_parts(a).0 == 0)
}
#[no_mangle]
pub unsafe extern "C" fn array_length(a: u64) -> u64 {
    mk_int(arr_parts(a).0 as i64)
}
#[no_mangle]
pub unsafe extern "C" fn array_initialize(n: u64, f: u64) -> u64 {
    let n = int_val(n).max(0);
    let els: Vec<u64> = (0..n).map(|i| ap1(f, mk_int(i))).collect();
    arr_from_slice(&els)
}
#[no_mangle]
pub unsafe extern "C" fn array_repeat(n: u64, x: u64) -> u64 {
    let n = int_val(n).max(0) as usize;
    arr_from_slice(&vec![x; n])
}
#[no_mangle]
pub unsafe extern "C" fn array_from_list(list: u64) -> u64 {
    let els: Vec<u64> = to_vec(list);
    arr_from_slice(&els)
}
#[no_mangle]
pub unsafe extern "C" fn array_to_list(a: u64) -> u64 {
    list_from_slice(&arr_elems(a))
}
#[no_mangle]
pub unsafe extern "C" fn array_get(i: u64, a: u64) -> u64 {
    let (len, shift, tree, tail) = arr_parts(a);
    let i = int_val(i);
    if i < 0 || i >= len as i64 {
        return nothing();
    }
    let i = i as u32;
    let start = arr_tail_start(len);
    if i >= start {
        return just(anode_at(tail, (i - start) as usize));
    }
    let mut node = tree;
    let mut at = shift;
    while at > 0 {
        node = anode_at(node, ((i >> at) & 31) as usize);
        at -= 5;
    }
    just(anode_at(node, (i & 31) as usize))
}
#[no_mangle]
pub unsafe extern "C" fn array_set(i: u64, v: u64, a: u64) -> u64 {
    let (len, shift, tree, tail) = arr_parts(a);
    let i = int_val(i);
    if i < 0 || i >= len as i64 {
        return a;
    }
    let i = i as u32;
    let start = arr_tail_start(len);
    if i >= start {
        let copy = anode_copy(tail, 0);
        *copy.add(1 + (i - start) as usize) = v;
        return mk_array(len, shift, tree, copy as u64);
    }
    let tree = arr_set_under(tree, shift, i, v);
    mk_array(len, shift, tree, tail)
}
#[no_mangle]
pub unsafe extern "C" fn array_push(v: u64, a: u64) -> u64 {
    let (len, shift, tree, tail) = arr_parts(a);
    let n = anode_len(tail);
    let grown = anode_copy(tail, 1);
    *grown.add(1 + n) = v;
    if n + 1 < ARR_WIDTH {
        return mk_array(len + 1, shift, tree, grown as u64);
    }
    // The tail is a whole leaf now, and goes into the tree: as its next
    // leaf, under a new root if the tree is full.
    let leaf = grown as u64;
    let index = len >> 5;
    if tree == 0 {
        let root = anode_of(&[leaf]);
        return mk_array(len + 1, 5, root, 0);
    }
    if index >= 1u32 << shift {
        let beside = arr_path(shift, leaf);
        let root = anode_of(&[tree, beside]);
        return mk_array(len + 1, shift + 5, root, 0);
    }
    let tree = arr_add_leaf(tree, shift, index, leaf);
    mk_array(len + 1, shift, tree, 0)
}
#[no_mangle]
pub unsafe extern "C" fn array_foldl(f: u64, init: u64, a: u64) -> u64 {
    fold_words(arr_elems(a), init, f, false)
}
#[no_mangle]
pub unsafe extern "C" fn array_foldr(f: u64, init: u64, a: u64) -> u64 {
    fold_words(arr_elems(a), init, f, true)
}
#[no_mangle]
pub unsafe extern "C" fn array_map(f: u64, a: u64) -> u64 {
    let els: Vec<u64> = arr_elems(a).iter().map(|&x| ap1(f, x)).collect();
    arr_from_slice(&els)
}
#[no_mangle]
pub unsafe extern "C" fn array_indexed_map(f: u64, a: u64) -> u64 {
    let els: Vec<u64> = arr_elems(a)
        .iter()
        .enumerate()
        .map(|(i, &x)| ap2(f, mk_int(i as i64), x))
        .collect();
    arr_from_slice(&els)
}
#[no_mangle]
pub unsafe extern "C" fn array_filter(f: u64, a: u64) -> u64 {
    let els: Vec<u64> = arr_elems(a).into_iter().filter(|&x| rt_is_true(ap1(f, x))).collect();
    arr_from_slice(&els)
}
#[no_mangle]
pub unsafe extern "C" fn array_slice(from: u64, to: u64, a: u64) -> u64 {
    let arr = arr_elems(a);
    let len = arr.len() as i64;
    let norm = |i: i64| -> i64 {
        let i = if i < 0 { len + i } else { i };
        i.clamp(0, len)
    };
    let (lo, hi) = (norm(int_val(from)), norm(int_val(to)));
    let els = if lo < hi {
        &arr[lo as usize..hi as usize]
    } else {
        &[][..]
    };
    arr_from_slice(els)
}

// -- robinheghan/elm-deque : native double-ended queue --
//
// See `Value::Deque`. The library's chunked finger-tree type is non-regular
// (polymorphic recursion the monomorphizer can't compile), so alm treats a
// deque as an opaque front-to-back sequence and routes `Deque.*` here, never
// compiling the library source (like Dict/Set/Array). Elements are uniform
// words; end operations are O(n) (immutable clone), which is fine for
// conformance — every observable result matches the JS finger-tree.

unsafe fn deque_elems(d: u64) -> Vec<u64> {
    match deref(d) {
        Value::Deque(v) => v.clone(),
        _ => Vec::new(),
    }
}
#[inline]
unsafe fn mk_deque(v: Vec<u64>) -> u64 {
    alloc(Value::Deque(v))
}
/// Clamp a possibly-negative count into `0..=len`.
fn clamp_len(n: i64, len: usize) -> usize {
    n.clamp(0, len as i64) as usize
}

#[no_mangle]
pub unsafe extern "C" fn deque_empty() -> u64 {
    mk_deque(Vec::new())
}
#[no_mangle]
pub unsafe extern "C" fn deque_singleton(x: u64) -> u64 {
    mk_deque(vec![x])
}
#[no_mangle]
pub unsafe extern "C" fn deque_is_empty(d: u64) -> u64 {
    rt_bool(deque_elems(d).is_empty())
}
#[no_mangle]
pub unsafe extern "C" fn deque_length(d: u64) -> u64 {
    mk_int(deque_elems(d).len() as i64)
}
#[no_mangle]
pub unsafe extern "C" fn deque_push_front(x: u64, d: u64) -> u64 {
    let mut v = deque_elems(d);
    v.insert(0, x);
    mk_deque(v)
}
#[no_mangle]
pub unsafe extern "C" fn deque_push_back(x: u64, d: u64) -> u64 {
    let mut v = deque_elems(d);
    v.push(x);
    mk_deque(v)
}
#[no_mangle]
pub unsafe extern "C" fn deque_pop_front(d: u64) -> u64 {
    let mut v = deque_elems(d);
    if v.is_empty() {
        pair(nothing(), mk_deque(v))
    } else {
        let h = v.remove(0);
        pair(just(h), mk_deque(v))
    }
}
#[no_mangle]
pub unsafe extern "C" fn deque_pop_back(d: u64) -> u64 {
    let mut v = deque_elems(d);
    match v.pop() {
        None => pair(nothing(), mk_deque(v)),
        Some(x) => pair(just(x), mk_deque(v)),
    }
}
#[no_mangle]
pub unsafe extern "C" fn deque_first(d: u64) -> u64 {
    match deque_elems(d).first() {
        Some(&x) => just(x),
        None => nothing(),
    }
}
#[no_mangle]
pub unsafe extern "C" fn deque_last(d: u64) -> u64 {
    match deque_elems(d).last() {
        Some(&x) => just(x),
        None => nothing(),
    }
}
#[no_mangle]
pub unsafe extern "C" fn deque_from_list(xs: u64) -> u64 {
    mk_deque(to_vec(xs))
}
#[no_mangle]
pub unsafe extern "C" fn deque_to_list(d: u64) -> u64 {
    list_from_slice(&deque_elems(d))
}
#[no_mangle]
pub unsafe extern "C" fn deque_append(a: u64, b: u64) -> u64 {
    let mut v = deque_elems(a);
    v.extend(deque_elems(b));
    mk_deque(v)
}
#[no_mangle]
pub unsafe extern "C" fn deque_member(x: u64, d: u64) -> u64 {
    rt_bool(deque_elems(d).iter().any(|&e| value_eq(e, x)))
}
#[no_mangle]
pub unsafe extern "C" fn deque_equals(a: u64, b: u64) -> u64 {
    let (x, y) = (deque_elems(a), deque_elems(b));
    rt_bool(x.len() == y.len() && x.iter().zip(&y).all(|(&p, &q)| value_eq(p, q)))
}
#[no_mangle]
pub unsafe extern "C" fn deque_initialize(n: u64, f: u64) -> u64 {
    let n = int_val(n).max(0);
    mk_deque((0..n).map(|i| ap1(f, mk_int(i))).collect())
}
#[no_mangle]
pub unsafe extern "C" fn deque_repeat(n: u64, x: u64) -> u64 {
    let n = int_val(n).max(0) as usize;
    mk_deque(vec![x; n])
}
#[no_mangle]
pub unsafe extern "C" fn deque_range(from: u64, to: u64) -> u64 {
    let (from, to) = (int_val(from), int_val(to));
    let v: Vec<u64> = if to < from {
        Vec::new()
    } else {
        (from..=to).map(mk_int).collect()
    };
    mk_deque(v)
}
#[no_mangle]
pub unsafe extern "C" fn deque_left(qty: u64, d: u64) -> u64 {
    let v = deque_elems(d);
    let k = clamp_len(int_val(qty), v.len());
    mk_deque(v[..k].to_vec())
}
#[no_mangle]
pub unsafe extern "C" fn deque_right(qty: u64, d: u64) -> u64 {
    let v = deque_elems(d);
    let k = clamp_len(int_val(qty), v.len());
    mk_deque(v[v.len() - k..].to_vec())
}
#[no_mangle]
pub unsafe extern "C" fn deque_drop_left(n: u64, d: u64) -> u64 {
    let v = deque_elems(d);
    let k = clamp_len(int_val(n), v.len());
    mk_deque(v[k..].to_vec())
}
#[no_mangle]
pub unsafe extern "C" fn deque_drop_right(n: u64, d: u64) -> u64 {
    let v = deque_elems(d);
    let k = clamp_len(int_val(n), v.len());
    mk_deque(v[..v.len() - k].to_vec())
}
#[no_mangle]
pub unsafe extern "C" fn deque_foldl(f: u64, init: u64, d: u64) -> u64 {
    fold_words(deque_elems(d), init, f, false)
}
#[no_mangle]
pub unsafe extern "C" fn deque_foldr(f: u64, init: u64, d: u64) -> u64 {
    fold_words(deque_elems(d), init, f, true)
}
#[no_mangle]
pub unsafe extern "C" fn deque_map(f: u64, d: u64) -> u64 {
    mk_deque(deque_elems(d).iter().map(|&x| ap1(f, x)).collect())
}
#[no_mangle]
pub unsafe extern "C" fn deque_filter(f: u64, d: u64) -> u64 {
    mk_deque(deque_elems(d).into_iter().filter(|&x| rt_is_true(ap1(f, x))).collect())
}
#[no_mangle]
pub unsafe extern "C" fn deque_filter_map(f: u64, d: u64) -> u64 {
    let mut out = Vec::new();
    for x in deque_elems(d) {
        let m = ap1(f, x);
        if let Value::Ctor { index: 0, .. } = deref(m) {
            out.push(ctor_get(m, 0));
        }
    }
    mk_deque(out)
}
#[no_mangle]
pub unsafe extern "C" fn deque_partition(f: u64, d: u64) -> u64 {
    let (mut yes, mut no) = (Vec::new(), Vec::new());
    for x in deque_elems(d) {
        if rt_is_true(ap1(f, x)) {
            yes.push(x);
        } else {
            no.push(x);
        }
    }
    pair(mk_deque(yes), mk_deque(no))
}

// -- elm/bytes --
//
// `Bytes` is a `Value::Bytes(Vec<u8>)` (the JS runtime uses a DataView).
// `encode` walks the alm-generated `Encoder` tree — a uniform tagged value
// whose constructor names match `Bytes.Encode` (`I8`/`U8`/`I16`/…/`Bytes`) —
// exactly as the JS kernel does, so it does not depend on the (dead-code-
// eliminated) Elm `Bytes.Encode.write`. A `Decoder` is a function
// `Bytes -> Int -> (Int, a)`; `decode` runs it at offset 0. Out-of-range
// reads set a sticky failure flag (the analogue of the JS `DataView` throwing)
// which `decode` turns into `Nothing`.

// Decode failure — the analogue of the JS `DataView` throwing — is threaded
// through the decoder's *offset* rather than a shared flag: a failed read
// returns this sentinel offset, which is negative so every subsequent read's
// bounds check fails too (propagating it), and `decode` reports `Nothing`
// whenever the final offset is negative. Real offsets are always in
// `0..=len`, so a negative offset is unambiguous, and threading it through
// the value the decoder already returns is robust under any optimization.
#[allow(dead_code)] // used on the wasm sentinel path only
const BYTES_FAIL_OFFSET: i64 = i64::MIN / 2;

unsafe fn as_bytes<'a>(v: u64) -> &'a [u8] {
    match deref(v) {
        Value::Bytes(b) => b.as_slice(),
        _ => crash!("expected Bytes"),
    }
}

/// The constructor name of an `Encoder`/`Endianness` value.
unsafe fn enc_name<'a>(v: u64) -> &'a str {
    match deref(v) {
        Value::Ctor { name, .. } => cname(*name),
        _ => "?",
    }
}

/// `Endianness` is `LE | BE`; little-endian is constructor index 0.
unsafe fn enc_is_le(endianness: u64) -> bool {
    match deref(endianness) {
        Value::Ctor { index, .. } => *index == 0,
        _ => true,
    }
}

/// Total encoded width, in bytes, of an `Encoder` tree.
unsafe fn encoder_width(enc: u64) -> usize {
    match enc_name(enc) {
        "I8" | "U8" => 1,
        "I16" | "U16" => 2,
        "I32" | "U32" | "F32" => 4,
        "F64" => 8,
        "Seq" => to_vec(ctor_get(enc, 1)).into_iter().map(|e| encoder_width(e)).sum(),
        "Utf8" => sbytes(ctor_get(enc, 1)).len(),
        "Bytes" => as_bytes(ctor_get(enc, 0)).len(),
        _ => 0,
    }
}

/// Append the encoding of `enc` to `buf`.
unsafe fn write_encoder(buf: &mut Vec<u8>, enc: u64) {
    match enc_name(enc) {
        "I8" | "U8" => buf.push(int_val(ctor_get(enc, 0)) as u8),
        "I16" | "U16" => {
            let le = enc_is_le(ctor_get(enc, 0));
            let n = int_val(ctor_get(enc, 1)) as u16;
            let b = n.to_le_bytes();
            if le {
                buf.extend_from_slice(&b);
            } else {
                buf.extend_from_slice(&[b[1], b[0]]);
            }
        }
        "I32" | "U32" => {
            let le = enc_is_le(ctor_get(enc, 0));
            let n = int_val(ctor_get(enc, 1)) as u32;
            if le {
                buf.extend_from_slice(&n.to_le_bytes());
            } else {
                buf.extend_from_slice(&n.to_be_bytes());
            }
        }
        "F32" => {
            let le = enc_is_le(ctor_get(enc, 0));
            let f = rt_unfloat(ctor_get(enc, 1)) as f32;
            if le {
                buf.extend_from_slice(&f.to_le_bytes());
            } else {
                buf.extend_from_slice(&f.to_be_bytes());
            }
        }
        "F64" => {
            let le = enc_is_le(ctor_get(enc, 0));
            let f = rt_unfloat(ctor_get(enc, 1));
            if le {
                buf.extend_from_slice(&f.to_le_bytes());
            } else {
                buf.extend_from_slice(&f.to_be_bytes());
            }
        }
        "Seq" => {
            for e in to_vec(ctor_get(enc, 1)) {
                write_encoder(buf, e);
            }
        }
        "Utf8" => buf.extend_from_slice(sbytes(ctor_get(enc, 1))),
        "Bytes" => buf.extend_from_slice(as_bytes(ctor_get(enc, 0))),
        _ => {}
    }
}

#[no_mangle]
pub unsafe extern "C" fn bytes_encode(enc: u64) -> u64 {
    let mut buf = Vec::with_capacity(encoder_width(enc));
    write_encoder(&mut buf, enc);
    alloc(Value::Bytes(buf))
}

// The TYPED Bytes.Encode.Encoder tree, walked directly — the boxing wrapper
// that converted whole encoder trees to uniform ctors per `encode` call was
// flate's dominant cost. Layout mirrors the typed backend's ctor structs
// ({i32 tag, fields...} with natural alignment) for elm/bytes' declaration
// order: 0=I8[Int] 1=I16[E,Int] 2=I32[E,Int] 3=U8 4=U16 5=U32 6=F32[E,F]
// 7=F64[E,F] 8=Seq[Int,List] 9=Utf8[Int,String] 10=Bytes[Bytes]; Endianness
// is Layout::Enum i32 at +4 (LE=0), scalars at +8, second fields at +16;
// typed lists are {i64 len, ptr backing} with reversed elements at
// backing+16. Any layout change in the typed backend must update this.
unsafe fn tenc_tag(e: *const u8) -> u32 {
    *(e as *const u32)
}
unsafe fn tenc_i64(e: *const u8, off: usize) -> i64 {
    *(e.add(off) as *const i64)
}
unsafe fn tenc_is_le(e: *const u8) -> bool {
    *(e.add(4) as *const u32) == 0
}

unsafe fn typed_encoder_width(e: *const u8) -> usize {
    match tenc_tag(e) {
        0 | 3 => 1,
        1 | 4 => 2,
        2 | 5 | 6 => 4,
        7 => 8,
        8 => {
            // `Bytes.Encode.sequence` over a `List Encoder`. The list may span
            // several chunks; flatten the whole spine to one dense backing (a
            // single-chunk list is returned as-is) and sum every element. The
            // elements are encoder pointers, so the chunk stride is a pointer
            // (4 bytes on wasm32, 8 on native) — NOT a fixed 8.
            let list = tenc_i64(e, 16) as *const TList;
            let total = alm_list_total_len(list) as usize;
            let backing = alm_list_flatten(list, std::mem::size_of::<*const u8>() as i64);
            let mut w = 0;
            for i in 0..total {
                let child = *(backing.add(16) as *const *const u8).add(i);
                w += typed_encoder_width(child);
            }
            w
        }
        9 => sbytes(tenc_i64(e, 16) as u64).len(),
        10 => as_bytes(tenc_i64(e, 8) as u64).len(),
        _ => 0,
    }
}

unsafe fn write_typed_encoder(buf: &mut Vec<u8>, e: *const u8) {
    match tenc_tag(e) {
        0 | 3 => buf.push(tenc_i64(e, 8) as u8),
        1 | 4 => {
            let b = (tenc_i64(e, 8) as u16).to_le_bytes();
            if tenc_is_le(e) {
                buf.extend_from_slice(&b);
            } else {
                buf.extend_from_slice(&[b[1], b[0]]);
            }
        }
        2 | 5 => {
            let n = tenc_i64(e, 8) as u32;
            if tenc_is_le(e) {
                buf.extend_from_slice(&n.to_le_bytes());
            } else {
                buf.extend_from_slice(&n.to_be_bytes());
            }
        }
        6 => {
            let f = *(e.add(8) as *const f64) as f32;
            if tenc_is_le(e) {
                buf.extend_from_slice(&f.to_le_bytes());
            } else {
                buf.extend_from_slice(&f.to_be_bytes());
            }
        }
        7 => {
            let f = *(e.add(8) as *const f64);
            if tenc_is_le(e) {
                buf.extend_from_slice(&f.to_le_bytes());
            } else {
                buf.extend_from_slice(&f.to_be_bytes());
            }
        }
        8 => {
            // `Bytes.Encode.sequence`: flatten the (possibly chunked) encoder
            // list to one dense backing, then write head-first. Reversed
            // storage means Elm order is index total-1 down to 0. Elements are
            // encoder pointers → pointer stride (4 on wasm32, 8 on native).
            let list = tenc_i64(e, 16) as *const TList;
            let total = alm_list_total_len(list) as usize;
            let backing = alm_list_flatten(list, std::mem::size_of::<*const u8>() as i64);
            for i in (0..total).rev() {
                let child = *(backing.add(16) as *const *const u8).add(i);
                write_typed_encoder(buf, child);
            }
        }
        9 => buf.extend_from_slice(sbytes(tenc_i64(e, 16) as u64)),
        10 => buf.extend_from_slice(as_bytes(tenc_i64(e, 8) as u64)),
        _ => {}
    }
}

/// `Bytes.Encode.encode` over the TYPED encoder tree (no boxing).
#[no_mangle]
pub unsafe extern "C" fn bytes_encode_typed(root: *const u8) -> u64 {
    let mut buf = Vec::with_capacity(typed_encoder_width(root));
    write_typed_encoder(&mut buf, root);
    alloc(Value::Bytes(buf))
}

#[no_mangle]
pub unsafe extern "C" fn bytes_width(b: u64) -> u64 {
    mk_int(as_bytes(b).len() as i64)
}

#[no_mangle]
pub unsafe extern "C" fn bytes_get_string_width(s: u64) -> u64 {
    // Elm strings are stored UTF-8, so the byte length is the width.
    mk_int(sbytes(s).len() as i64)
}

/// `getHostEndianness le be` — the host is little-endian; succeed with `le`.
#[no_mangle]
pub unsafe extern "C" fn bytes_get_host_endianness(le: u64, _be: u64) -> u64 {
    task_succeed(le)
}

/// A `read_*` helper: the `width` bytes at `off`, or `None` on an out-of-range
/// (or already-failed, i.e. negative) offset.
unsafe fn read_at(b: u64, off: i64, width: usize) -> Option<&'static [u8]> {
    let buf = as_bytes(b);
    if off < 0 || off as usize + width > buf.len() {
        return None;
    }
    Some(&buf[off as usize..off as usize + width])
}

/// Build the `(newOffset, value)` result of a successful decoder read.
unsafe fn read_result(off: i64, width: usize, value: u64) -> u64 {
    pair(mk_int(off + width as i64), value)
}

// Bytes.Decode failure — non-local exit, the twin of the JS runtime throwing
// from `_Bytes_read_*` and `_Bytes_decode` catching. elm/bytes' combinators
// (`map`/`andThen`/`loop`, plain Elm) apply user callbacks unconditionally,
// relying on a failed read aborting the whole decode; returning a sentinel
// instead would hand a dummy value to code that inspects it at an arbitrary
// (unboxed) layout — dereferencing a tagged int as a pointer. The jump lives in
// a C shim (`bytes_jmp.c`) because `setjmp` needs `returns_twice` codegen.
//
// Wasm has no shim linked (and no longjmp), so it keeps the sentinel encoding —
// `(BYTES_FAIL_OFFSET, dummy)` — which is correct on the uniform (boxed) wasm
// path where the dummy is never read at a concrete layout.
extern "C" {
    fn alm_bytes_try(
        run: unsafe extern "C" fn(u64, u64) -> u64,
        decoder: u64,
        bytes: u64,
        failed: *mut u64,
    ) -> u64;
    fn alm_bytes_fail() -> !;
}

unsafe fn bytes_fail(_dummy: impl FnOnce() -> u64) -> u64 {
    alm_bytes_fail()
}

#[no_mangle]
pub unsafe extern "C" fn bytes_read_i8(b: u64, off: u64) -> u64 {
    let off = int_val(off);
    match read_at(b, off, 1) {
        Some(s) => read_result(off, 1, mk_int(s[0] as i8 as i64)),
        None => bytes_fail(|| mk_int(0)),
    }
}
#[no_mangle]
pub unsafe extern "C" fn bytes_read_u8(b: u64, off: u64) -> u64 {
    let off = int_val(off);
    match read_at(b, off, 1) {
        Some(s) => read_result(off, 1, mk_int(s[0] as i64)),
        None => bytes_fail(|| mk_int(0)),
    }
}

macro_rules! read_int {
    ($name:ident, $width:literal, $ty:ty) => {
        #[no_mangle]
        pub unsafe extern "C" fn $name(is_le: u64, b: u64, off: u64) -> u64 {
            let off = int_val(off);
            match read_at(b, off, $width) {
                Some(s) => {
                    let mut a = [0u8; $width];
                    a.copy_from_slice(s);
                    let v = if rt_is_true(is_le) {
                        <$ty>::from_le_bytes(a)
                    } else {
                        <$ty>::from_be_bytes(a)
                    };
                    read_result(off, $width, mk_int(v as i64))
                }
                None => bytes_fail(|| mk_int(0)),
            }
        }
    };
}
read_int!(bytes_read_i16, 2, i16);
read_int!(bytes_read_u16, 2, u16);
read_int!(bytes_read_i32, 4, i32);
read_int!(bytes_read_u32, 4, u32);

macro_rules! read_float {
    ($name:ident, $width:literal, $ty:ty) => {
        #[no_mangle]
        pub unsafe extern "C" fn $name(is_le: u64, b: u64, off: u64) -> u64 {
            let off = int_val(off);
            match read_at(b, off, $width) {
                Some(s) => {
                    let mut a = [0u8; $width];
                    a.copy_from_slice(s);
                    let v = if rt_is_true(is_le) {
                        <$ty>::from_le_bytes(a)
                    } else {
                        <$ty>::from_be_bytes(a)
                    };
                    read_result(off, $width, rt_float(v as f64))
                }
                None => bytes_fail(|| rt_float(0.0)),
            }
        }
    };
}
read_float!(bytes_read_f32, 4, f32);
read_float!(bytes_read_f64, 8, f64);

#[no_mangle]
pub unsafe extern "C" fn bytes_read_bytes(len: u64, b: u64, off: u64) -> u64 {
    let off = int_val(off);
    let len = int_val(len).max(0) as usize;
    match read_at(b, off, len) {
        Some(s) => read_result(off, len, alloc(Value::Bytes(s.to_vec()))),
        None => bytes_fail(|| alloc(Value::Bytes(Vec::new()))),
    }
}

#[no_mangle]
pub unsafe extern "C" fn bytes_read_string(len: u64, b: u64, off: u64) -> u64 {
    // Exact port of elm/bytes' JS `_Bytes_read_string`: decode UTF-8 by
    // hand, where continuation bytes are read PAST the requested slice (a
    // multi-byte sequence near the end advances the offset beyond
    // `off + len`), and a read past the BUFFER end fails the whole decode
    // (JS: DataView RangeError caught by `_Bytes_decode`). A plain
    // "copy the slice" version silently accepted truncated/invalid
    // sequences that JS rejects (bbase64's InvalidByteSequence tests).
    let off0 = int_val(off);
    let len = int_val(len).max(0) as usize;
    let buf = as_bytes(b);
    if off0 < 0 {
        return bytes_fail(|| mkstr(Vec::new()));
    }
    let mut o = off0 as usize;
    let end = o + len;
    // Fast path: a byte range that is entire, in-bounds, valid UTF-8 — the
    // overwhelmingly common case — is a straight copy (matches JS, which
    // yields the same string when every sequence decodes cleanly).
    if end <= buf.len() {
        if let Ok(v) = std::str::from_utf8(&buf[o..end]) {
            return read_result(off0, len, mkstr_copy(v.as_bytes()));
        }
    }
    let mut out = String::new();
    macro_rules! next {
        () => {{
            if o >= buf.len() {
                return bytes_fail(|| mkstr(Vec::new()));
            }
            let v = buf[o];
            o += 1;
            v as u32
        }};
    }
    while o < end {
        let byte = next!();
        let cp = if byte < 128 {
            byte
        } else if byte & 0xE0 == 0xC0 {
            (byte & 0x1F) << 6 | (next!() & 0x3F)
        } else if byte & 0xF0 == 0xE0 {
            (byte & 0xF) << 12 | (next!() & 0x3F) << 6 | (next!() & 0x3F)
        } else {
            (byte & 0x7) << 18 | (next!() & 0x3F) << 12 | (next!() & 0x3F) << 6 | (next!() & 0x3F)
        };
        // JS builds UTF-16 code units (garbage sequences can yield lone
        // surrogates); UTF-8 storage renders those as replacement chars,
        // like a JS string printed to the outside world.
        out.push(char::from_u32(cp).unwrap_or('\u{fffd}'));
    }
    read_result(off0, o - off0 as usize, mkstr(out.into_bytes()))
}

/// `Bytes.Decode.fail` — always fails.
#[no_mangle]
pub unsafe extern "C" fn bytes_decode_failure(_b: u64, _off: u64) -> u64 {
    bytes_fail(|| mk_int(0))
}

unsafe extern "C" fn bytes_run_decoder(decoder: u64, bytes: u64) -> u64 {
    ap2(decoder, bytes, mk_int(0))
}

#[no_mangle]
pub unsafe extern "C" fn bytes_decode(decoder: u64, bytes: u64) -> u64 {
    let result = {
        let mut failed: u64 = 0;
        let r = alm_bytes_try(bytes_run_decoder, decoder, bytes, &mut failed);
        if failed != 0 {
            return nothing();
        }
        r
    };
    #[cfg(target_arch = "wasm32")]
    let result = bytes_run_decoder(decoder, bytes);
    // `result` is `(offset, value)`; a negative offset means a read ran past
    // the end (wasm's sentinel path — a native failure longjmp'd above).
    match deref(result) {
        Value::Tuple(items) if items.len() == 2 && int_val(items[0]) >= 0 => just(items[1]),
        _ => nothing(),
    }
}

// RANDOM — elm/random's PCG-XSH-RR, ported byte-identically from runtime.js
// so generated sequences (and thus fuzz-test inputs) match elm/JS bit-for-bit.
// A Seed is the uniform ctor `Seed a b` (index 0, two uint32 ints) and a
// Generator is the uniform ctor `Generator gen` (index 0) wrapping a
// `seed -> (value, seed)` closure — exactly the representation the typed
// backend's box/unbox produces for elm/random's `type Seed = Seed Int Int`
// and `type Generator a = Generator (Seed -> ( a, Seed ))`, so kernel-built
// and Elm-built generators interoperate across the boxed boundary.

/// ECMAScript `ToUint32` of an f64: truncate toward zero, then take mod 2^32.
/// The PCG `word` multiply overflows 2^53, so JS's `>>> 0` recovers the low
/// 32 bits of the f64's exact integer value — an `i64` cast reproduces that
/// exactly (the product magnitude stays well under 2^63).
fn to_uint32(f: f64) -> u32 {
    if !f.is_finite() {
        return 0;
    }
    (f as i64 as u64 & 0xFFFF_FFFF) as u32
}

unsafe fn seed_a(seed: u64) -> u32 {
    int_val(rt_ctor_arg(seed, 0)) as u32
}
unsafe fn seed_b(seed: u64) -> u32 {
    int_val(rt_ctor_arg(seed, 1)) as u32
}
unsafe fn mk_seed(a: u32, b: u32) -> u64 {
    ctor(b"Seed\0".as_ptr(), 0, vec![rt_int(a as i64), rt_int(b as i64)])
}
unsafe fn mk_generator(gen: u64) -> u64 {
    ctor1(b"Generator\0".as_ptr(), 0, gen)
}

fn random_peel(a: u32) -> u32 {
    // RXS-M-XS output permutation, mirroring `_Random_peel` op-for-op.
    let shift = (a >> 28) + 4; // 4..=19
    let inner = (a as i32) ^ ((a >> shift) as i32);
    let word = to_uint32((inner as f64) * 277803737.0);
    ((word >> 22) as i32 ^ word as i32) as u32
}

unsafe fn random_next_seed(seed: u64) -> u64 {
    let a = seed_a(seed);
    let b = seed_b(seed);
    // `a * 1664525 + b` stays under 2^53, so the u64 arithmetic is exact and
    // truncating to u32 matches JS's `>>> 0`.
    let na = ((a as u64) * 1664525 + b as u64) as u32;
    mk_seed(na, b)
}

unsafe extern "C" fn random_initial_seed(x: u64) -> u64 {
    let seed1 = random_next_seed(mk_seed(0, 1013904223));
    let state2 = to_uint32(seed_a(seed1) as f64 + int_val(x) as f64);
    random_next_seed(mk_seed(state2, seed_b(seed1)))
}

unsafe extern "C" fn random_int(a: u64, b: u64) -> u64 {
    mk_generator(closure(random_int_gen as *const (), 3, &[a, b]))
}
unsafe extern "C" fn random_int_gen(a: u64, b: u64, seed0: u64) -> u64 {
    let av = int_val(a);
    let bv = int_val(b);
    let lo = av.min(bv);
    let hi = av.max(bv);
    let range = hi - lo + 1;
    if ((range - 1) as i32) & (range as i32) == 0 {
        // Power-of-two range: one peel masked to the low bits (via ToInt32),
        // then `>>> 0` and `+ lo`.
        let masked = ((range - 1) as i32) & (random_peel(seed_a(seed0)) as i32);
        return pair(rt_int(masked as u32 as i64 + lo), random_next_seed(seed0));
    }
    let neg = to_uint32(-(range as f64));
    let threshold = (neg as u64 % range as u64) as u32;
    let mut seed = seed0;
    loop {
        let x = random_peel(seed_a(seed));
        let seed_n = random_next_seed(seed);
        if x < threshold {
            seed = seed_n;
            continue;
        }
        let val = (x as u64 % range as u64) as i64 + lo;
        return pair(rt_int(val), seed_n);
    }
}

unsafe extern "C" fn random_float(a: u64, b: u64) -> u64 {
    mk_generator(closure(random_float_gen as *const (), 3, &[a, b]))
}
unsafe extern "C" fn random_float_gen(a: u64, b: u64, seed0: u64) -> u64 {
    let af = num(a);
    let seed1 = random_next_seed(seed0);
    let n0 = random_peel(seed_a(seed0));
    let n1 = random_peel(seed_a(seed1));
    let hi = (n0 & 0x03FF_FFFF) as f64;
    let lo = (n1 & 0x07FF_FFFF) as f64;
    let val = (hi * 134217728.0 + lo) / 9007199254740992.0;
    let range = (num(b) - af).abs();
    pair(rt_float(val * range + af), random_next_seed(seed1))
}

unsafe extern "C" fn random_constant(x: u64) -> u64 {
    mk_generator(closure(random_constant_gen as *const (), 2, &[x]))
}
unsafe extern "C" fn random_constant_gen(x: u64, seed: u64) -> u64 {
    pair(x, seed)
}

unsafe extern "C" fn random_map(f: u64, g: u64) -> u64 {
    mk_generator(closure(random_map_gen as *const (), 3, &[f, g]))
}
unsafe extern "C" fn random_map_gen(f: u64, g: u64, seed: u64) -> u64 {
    let r = ap1(rt_ctor_arg(g, 0), seed);
    pair(ap1(f, rt_tuple_item(r, 0)), rt_tuple_item(r, 1))
}

// Random.mapN family: generator wrapper + seed-threading `_gen` twin per arity.
macro_rules! random_mapn {
    (
        $wrap:ident, $gen:ident, $ap:ident, $size:literal,
        $(#[$genattr:meta])* ($($g:ident => $r:ident),+)
    ) => {
        unsafe extern "C" fn $wrap(f: u64, $($g: u64),+) -> u64 {
            mk_generator(closure($gen as *const (), $size, &[f, $($g),+]))
        }
        $(#[$genattr])*
        unsafe extern "C" fn $gen(f: u64, $($g: u64),+, seed: u64) -> u64 {
            let mut seed = seed;
            $(
                let $r = ap1(rt_ctor_arg($g, 0), seed);
                seed = rt_tuple_item($r, 1);
            )+
            pair($ap(f, $(rt_tuple_item($r, 0)),+), seed)
        }
    };
}
random_mapn!(random_map2, random_map2_gen, ap2, 4, (ga => ra, gb => rb));
random_mapn!(random_map3, random_map3_gen, ap3, 5, (ga => ra, gb => rb, gc => rc));
random_mapn!(random_map4, random_map4_gen, ap4, 6, (ga => ra, gb => rb, gc => rc, gd => rd));
random_mapn!(
    random_map5, random_map5_gen, ap5, 7,
    #[allow(clippy::too_many_arguments)]
    (ga => ra, gb => rb, gc => rc, gd => rd, ge => re)
);

unsafe extern "C" fn random_and_then(f: u64, g: u64) -> u64 {
    mk_generator(closure(random_and_then_gen as *const (), 3, &[f, g]))
}
unsafe extern "C" fn random_and_then_gen(f: u64, g: u64, seed: u64) -> u64 {
    let r = ap1(rt_ctor_arg(g, 0), seed);
    let g2 = ap1(f, rt_tuple_item(r, 0));
    ap1(rt_ctor_arg(g2, 0), rt_tuple_item(r, 1))
}

// `Random.lazy (\() -> gen)` — defer building the generator until stepping,
// mirroring `_Random_gen(seed => thunk(unit).gen(seed))` in runtime.js.
unsafe extern "C" fn random_lazy(thunk: u64) -> u64 {
    mk_generator(closure(random_lazy_gen as *const (), 2, &[thunk]))
}
unsafe extern "C" fn random_lazy_gen(thunk: u64, seed: u64) -> u64 {
    let g = ap1(thunk, unit());
    ap1(rt_ctor_arg(g, 0), seed)
}

unsafe extern "C" fn random_pair(ga: u64, gb: u64) -> u64 {
    mk_generator(closure(random_pair_gen as *const (), 3, &[ga, gb]))
}
unsafe extern "C" fn random_pair_gen(ga: u64, gb: u64, seed: u64) -> u64 {
    let ra = ap1(rt_ctor_arg(ga, 0), seed);
    let rb = ap1(rt_ctor_arg(gb, 0), rt_tuple_item(ra, 1));
    pair(
        pair(rt_tuple_item(ra, 0), rt_tuple_item(rb, 0)),
        rt_tuple_item(rb, 1),
    )
}

// `Random.weighted (w0, v0) [ (w1, v1), .. ]` — pick a value with probability
// proportional to |weight|, mirroring `_Random_weighted` in runtime.js: draw a
// float in `[0, total)` and walk the cumulative weights.
unsafe extern "C" fn random_weighted(first: u64, others: u64) -> u64 {
    let mut total = num(rt_tuple_item(first, 0)).abs();
    for p in to_vec(others) {
        total += num(rt_tuple_item(p, 0)).abs();
    }
    let float_gen = random_float(rt_float(0.0), rt_float(total));
    let picker = closure(random_weighted_pick as *const (), 3, &[first, others]);
    random_map(picker, float_gen)
}
unsafe extern "C" fn random_weighted_pick(first: u64, others: u64, countdown: u64) -> u64 {
    let c = num(countdown);
    let mut acc = num(rt_tuple_item(first, 0)).abs();
    if c <= acc {
        return rt_tuple_item(first, 1);
    }
    let os = to_vec(others);
    for p in &os {
        acc += num(rt_tuple_item(*p, 0)).abs();
        if c <= acc {
            return rt_tuple_item(*p, 1);
        }
    }
    match os.last() {
        Some(p) => rt_tuple_item(*p, 1),
        None => rt_tuple_item(first, 1),
    }
}

// `Random.uniform v0 [ v1, .. ]` — each value equally likely; a weighted pick
// with every weight equal to 1.
unsafe extern "C" fn random_uniform(head: u64, rest: u64) -> u64 {
    let vals = to_vec(rest);
    let n = (1 + vals.len()) as f64;
    let float_gen = random_float(rt_float(0.0), rt_float(n));
    let picker = closure(random_uniform_pick as *const (), 3, &[head, rest]);
    random_map(picker, float_gen)
}
unsafe extern "C" fn random_uniform_pick(head: u64, rest: u64, countdown: u64) -> u64 {
    let c = num(countdown);
    let mut acc = 1.0;
    if c <= acc {
        return head;
    }
    let rs = to_vec(rest);
    for v in &rs {
        acc += 1.0;
        if c <= acc {
            return *v;
        }
    }
    match rs.last() {
        Some(v) => *v,
        None => head,
    }
}

unsafe extern "C" fn random_list(n: u64, g: u64) -> u64 {
    mk_generator(closure(random_list_gen as *const (), 3, &[n, g]))
}
unsafe extern "C" fn random_list_gen(n: u64, g: u64, seed0: u64) -> u64 {
    // elm's listHelp prepends each value (so the result is in reverse
    // generation order) — mirror it exactly for reproducible fuzz inputs.
    let count = int_val(n);
    let gen = rt_ctor_arg(g, 0);
    let mut seed = seed0;
    let mut out: Vec<u64> = Vec::new();
    let mut i = 0i64;
    while i < count {
        let r = ap1(gen, seed);
        out.insert(0, rt_tuple_item(r, 0));
        seed = rt_tuple_item(r, 1);
        i += 1;
    }
    pair(list_from_slice(&out), seed)
}

unsafe extern "C" fn random_step(g: u64, seed: u64) -> u64 {
    // The gen closure already returns the `( value, seed )` 2-tuple elm's
    // `step` produces, so forward it unchanged.
    ap1(rt_ctor_arg(g, 0), seed)
}

unsafe extern "C" fn random_independent_seed_gen(seed0: u64) -> u64 {
    let gen = rt_ctor_arg(random_int(rt_int(0), rt_int(0xFFFF_FFFF)), 0);
    let r1 = ap1(gen, seed0);
    let r2 = ap1(gen, rt_tuple_item(r1, 1));
    let r3 = ap1(gen, rt_tuple_item(r2, 1));
    let r1_0 = int_val(rt_tuple_item(r1, 0)) as u32;
    let r2_0 = int_val(rt_tuple_item(r2, 0)) as u32;
    let r3_0 = int_val(rt_tuple_item(r3, 0)) as u32;
    let b = (1i32 | ((r2_0 as i32) ^ (r3_0 as i32))) as u32;
    let new_seed = random_next_seed(mk_seed(r1_0, b));
    pair(new_seed, rt_tuple_item(r3, 1))
}

// TEST — elm-explorations/test's `Elm.Kernel.Test.runThunk`: run a `() -> a`
// thunk and wrap its result in `Ok`. Native crashes abort rather than throw,
// so (unlike JS) a failing thunk cannot be caught into `Err`; the success
// path — all this API needs — matches JS exactly.
unsafe extern "C" fn test_run_thunk(thunk: u64) -> u64 {
    res_ok(ap1(thunk, unit()))
}

// JSON — Json.Decode / Json.Encode, ported from the JS runtime's `_Json_*`.
//
// A JSON value is a value word, and most of them are the Elm value they
// hold: a string is the `String`, a number the `Int` or `Float`, a boolean
// the `Bool`. Only `null`, an array and an object are things of their own
// (`Value::Json`), and what an array or an object holds are value words
// again. So `Json.Encode.string` is the identity, as it is in JavaScript,
// `Json.Decode.string` hands back the word it was given, and a value put in
// an array or an object is referred to there, not copied. (A JSON value was
// a tree of its own kind, which every `Encode.list`, `Encode.object` and
// `Decode.value` copied whole, as did every error a decoder made on its way
// to an answer that was not one.) Anything else in a tree, a function or a
// decoder, is an Elm value carried along: only `HtmlAsJson` makes those.
//
// A `Decoder` is reified data run by `run_decoder`, so no closure is
// allocated per combinator. The decode `Error` type is
// `Field String Error | Index Int Error | OneOf (List Error) | Failure String Value`
// (constructor indices 0..3, matching elm/json's declaration order).

/// What a JSON value word is.
enum JKind<'a> {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str,
    Array(&'a [u64]),
    Object(&'a [(u64, u64)]),
    /// Not JSON: an Elm value carried in a tree.
    Opaque,
}

#[inline]
unsafe fn jkind<'a>(w: u64) -> JKind<'a> {
    if is_int(w) {
        return JKind::Int(int_val(w));
    }
    if is_fimm(w) {
        return JKind::Float(fimm_val(w));
    }
    match deref(w) {
        Value::Str(_) | Value::StrCat { .. } | Value::StrSlice { .. } => JKind::Str,
        Value::Json(JsonValue::JObject(fields)) => JKind::Object(fields),
        Value::Json(JsonValue::JArray(items)) => JKind::Array(items),
        Value::Json(JsonValue::Null) => JKind::Null,
        Value::Bool(b) => JKind::Bool(*b),
        Value::Float(f) => JKind::Float(*f),
        _ => JKind::Opaque,
    }
}

unsafe fn jnull() -> u64 {
    G_JSONE_NULL.get()
}

/// The JSON number `n`: an `Int` where it is one that a double holds exactly.
unsafe fn jnumber(n: f64) -> u64 {
    if n.fract() == 0.0 && n.abs() < 9007199254740992.0 && !(n == 0.0 && n.is_sign_negative()) {
        rt_int(n as i64)
    } else {
        rt_float(n)
    }
}

/// A string of the given bytes.
unsafe fn jbytes(bytes: &[u8]) -> u64 {
    rt_str(bytes.as_ptr(), bytes.len() as i64)
}

/// An array of the given items, in one allocation.
unsafe fn jarray(items: &[u64]) -> u64 {
    let n = items.len();
    let (value, behind) = alloc_behind::<u64>(n);
    std::ptr::copy_nonoverlapping(items.as_ptr(), behind, n);
    std::ptr::write(value, Value::Json(JsonValue::JArray(Vec::from_raw_parts(behind, n, n))));
    value as u64
}

/// An object of the given fields, whose keys are taken to differ, in one
/// allocation.
unsafe fn jobject(fields: &[(u64, u64)]) -> u64 {
    let n = fields.len();
    let (value, behind) = alloc_behind::<(u64, u64)>(n);
    std::ptr::copy_nonoverlapping(fields.as_ptr(), behind, n);
    std::ptr::write(value, Value::Json(JsonValue::JObject(Vec::from_raw_parts(behind, n, n))));
    value as u64
}

/// A number from the first bytes of a key and its length: to index a table
/// of strings met before, and to pick the one bit in 64 that says a key like
/// this one may already be in an object.
#[inline]
fn short_hash(bytes: &[u8]) -> u64 {
    let mut hash = bytes.len() as u64;
    for chunk in bytes[..bytes.len().min(24)].chunks(8) {
        let mut word = 0u64;
        for (at, &byte) in chunk.iter().enumerate() {
            word |= (byte as u64) << (8 * at);
        }
        hash = (hash ^ word).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        hash ^= hash >> 29;
    }
    hash
}

/// More fields than this and an object in the making keeps an index of its
/// keys: the 64 bits no longer tell a new key from one seen.
const FIELDS_INDEXED_FROM: usize = 40;

/// The fields of an object in the making. A key given twice keeps its first
/// place and takes the last value, as a JavaScript object does. Nearly every
/// key is a new one, and a bit says so without a look at the others.
struct Fields {
    out: Vec<(u64, u64)>,
    mask: u64,
    index: Option<std::collections::HashMap<&'static [u8], usize>>,
}

impl Fields {
    fn with_capacity(n: usize) -> Fields {
        Fields { out: Vec::with_capacity(n), mask: 0, index: None }
    }

    unsafe fn put(&mut self, key: u64, value: u64) {
        let bytes = str_slice(key);
        if let Some(index) = &mut self.index {
            match index.get(bytes) {
                Some(&at) => self.out[at].1 = value,
                None => {
                    index.insert(bytes, self.out.len());
                    self.out.push((key, value));
                }
            }
            return;
        }
        let bit = 1u64 << (short_hash(bytes) & 63);
        if self.mask & bit != 0 {
            let same = |field: &&mut (u64, u64)| field.0 == key || str_slice(field.0) == bytes;
            if let Some(field) = self.out.iter_mut().find(same) {
                field.1 = value;
                return;
            }
        }
        self.mask |= bit;
        self.out.push((key, value));
        if self.out.len() == FIELDS_INDEXED_FROM {
            self.index =
                Some(self.out.iter().enumerate().map(|(at, field)| (str_slice(field.0), at)).collect());
        }
    }

    unsafe fn object(self) -> u64 {
        alloc(Value::Json(JsonValue::JObject(self.out)))
    }
}

unsafe fn mk_decoder(d: Decoder) -> u64 {
    alloc(Value::Decoder(d))
}

/// `field name sub`. The name is kept as one flat string, which is what an
/// object's keys are compared with.
unsafe fn field_decoder(name: u64, sub: u64) -> Decoder {
    let name = match deref(name) {
        Value::Str(_) => name,
        _ => jbytes(str_slice(name)),
    };
    Decoder::Field {
        name,
        sub,
        seen_key: std::cell::Cell::new(0),
        seen_at: std::cell::Cell::new(0),
    }
}

/// Why a decoder failed. It is made into the `Error` the program sees only
/// if it is the outcome: most are not (`oneOf` goes on to its next decoder,
/// `maybe` to `Nothing`), and an `Error` is a message put together and two
/// allocations or more.
enum DecodeError {
    /// `Failure ("Expecting " ++ what) value`
    Expecting(&'static str, u64),
    /// No field of this name in the value.
    NoField(u64, u64),
    /// Index wanted, entries there are, the value.
    Short(usize, usize, u64),
    /// `fail message`, on this value.
    Fail(u64, u64),
    Field(u64, Box<DecodeError>),
    Index(usize, Box<DecodeError>),
    OneOf(Vec<DecodeError>),
}

unsafe fn json_failure(message: String, value: u64) -> u64 {
    ctor(b"Failure\0".as_ptr(), 3, vec![mkstr(message.into_bytes()), value])
}

unsafe fn decode_error_value(error: &DecodeError) -> u64 {
    match error {
        DecodeError::Expecting(what, value) => json_failure(format!("Expecting {}", what), *value),
        DecodeError::NoField(name, value) => json_failure(
            format!(
                "Expecting an OBJECT with a field named `{}`",
                String::from_utf8_lossy(str_slice(*name))
            ),
            *value,
        ),
        DecodeError::Short(index, entries, value) => json_failure(
            format!(
                "Expecting a LONGER array. Need index {} but only see {} entries",
                index, entries
            ),
            *value,
        ),
        DecodeError::Fail(message, value) => {
            ctor(b"Failure\0".as_ptr(), 3, vec![*message, *value])
        }
        DecodeError::Field(name, inner) => {
            let inner = decode_error_value(inner);
            ctor(b"Field\0".as_ptr(), 0, vec![*name, inner])
        }
        DecodeError::Index(index, inner) => {
            let inner = decode_error_value(inner);
            ctor(b"Index\0".as_ptr(), 1, vec![rt_int(*index as i64), inner])
        }
        DecodeError::OneOf(errors) => {
            let mut values = Vec::with_capacity(errors.len());
            for error in errors {
                values.push(decode_error_value(error));
            }
            ctor(b"OneOf\0".as_ptr(), 2, vec![list_from_vec(values)])
        }
    }
}

/// Where the field `name` is among `fields`. A key that is the very string
/// the name is, or the one this decoder found last time, needs no reading:
/// the objects of one parse share their keys, and a key written in the
/// program is one string however many objects it is put in.
unsafe fn object_find(fields: &[(u64, u64)], name: u64, seen: u64) -> Option<usize> {
    if let Some(at) = fields.iter().position(|field| field.0 == name || field.0 == seen) {
        return Some(at);
    }
    let name = str_slice(name);
    fields.iter().position(|field| str_slice(field.0) == name)
}

/// The items of a JSON array, each run through `sub`.
unsafe fn decode_items(sub: u64, jv: u64, what: &'static str) -> Result<Vec<u64>, DecodeError> {
    match jkind(jv) {
        JKind::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for (i, item) in items.iter().enumerate() {
                match run_decoder(sub, *item) {
                    Ok(v) => out.push(v),
                    Err(e) => return Err(DecodeError::Index(i, Box::new(e))),
                }
            }
            Ok(out)
        }
        _ => Err(DecodeError::Expecting(what, jv)),
    }
}

/// The fields of a JSON object as pairs, each value run through `sub`.
unsafe fn decode_pairs(sub: u64, jv: u64) -> Result<Vec<u64>, DecodeError> {
    match jkind(jv) {
        JKind::Object(fields) => {
            let mut out = Vec::with_capacity(fields.len());
            for (key, value) in fields {
                match run_decoder(sub, *value) {
                    Ok(v) => out.push(pair(*key, v)),
                    Err(e) => return Err(DecodeError::Field(*key, Box::new(e))),
                }
            }
            Ok(out)
        }
        _ => Err(DecodeError::Expecting("an OBJECT", jv)),
    }
}

/// Interpret a reified decoder against a JSON value. `Ok` carries the decoded
/// Elm value word.
unsafe fn run_decoder(dec_w: u64, jv: u64) -> Result<u64, DecodeError> {
    use DecodeError::*;
    let dec = match deref(dec_w) {
        Value::Decoder(d) => d,
        _ => crash!("expected a Decoder"),
    };
    match dec {
        Decoder::Str => match jkind(jv) {
            JKind::Str => Ok(jv),
            _ => Err(Expecting("a STRING", jv)),
        },
        Decoder::Int => match jkind(jv) {
            JKind::Int(_) => Ok(jv),
            JKind::Float(n) if n.is_finite() && n.fract() == 0.0 => Ok(rt_int(n as i64)),
            _ => Err(Expecting("an INT", jv)),
        },
        Decoder::Float => match jkind(jv) {
            JKind::Int(n) => Ok(rt_float(n as f64)),
            JKind::Float(_) => Ok(jv),
            _ => Err(Expecting("a FLOAT", jv)),
        },
        Decoder::Bool => match jkind(jv) {
            JKind::Bool(_) => Ok(jv),
            _ => Err(Expecting("a BOOL", jv)),
        },
        Decoder::JsonVal => Ok(jv),
        Decoder::Null(fallback) => match jkind(jv) {
            JKind::Null => Ok(*fallback),
            _ => Err(Expecting("null", jv)),
        },
        Decoder::Succeed(v) => Ok(*v),
        Decoder::Fail(message) => Err(Fail(*message, jv)),
        Decoder::Field { name, sub, seen_key, seen_at } => {
            let found = match jkind(jv) {
                JKind::Object(fields) => {
                    // Where this decoder found its field last time, it most
                    // likely is again.
                    let at = seen_at.get() as usize;
                    let at = if at < fields.len() && fields[at].0 == seen_key.get() {
                        Some(at)
                    } else {
                        object_find(fields, *name, seen_key.get())
                    };
                    at.map(|at| {
                        seen_at.set(at as u32);
                        seen_key.set(fields[at].0);
                        fields[at].1
                    })
                }
                // In JS a JSON array is an object, so `field name` delegates to
                // `name in array`: `field "length"` reads the array's length and a
                // numeric field name indexes it. Elm code relies on this (e.g. a
                // `requireLength` combinator decoding `field "length" int`).
                JKind::Array(items) => {
                    let name = str_slice(*name);
                    if name == b"length" {
                        Some(rt_int(items.len() as i64))
                    } else {
                        std::str::from_utf8(name)
                            .ok()
                            .and_then(|s| s.parse::<usize>().ok())
                            .and_then(|i| items.get(i).copied())
                    }
                }
                _ => None,
            };
            match found {
                Some(value) => match run_decoder(*sub, value) {
                    Ok(v) => Ok(v),
                    Err(e) => Err(Field(*name, Box::new(e))),
                },
                None => Err(NoField(*name, jv)),
            }
        }
        Decoder::Index(i, sub) => match jkind(jv) {
            JKind::Array(items) => match items.get(*i) {
                Some(item) => match run_decoder(*sub, *item) {
                    Ok(v) => Ok(v),
                    Err(e) => Err(Index(*i, Box::new(e))),
                },
                None => Err(Short(*i, items.len(), jv)),
            },
            _ => Err(Expecting("an ARRAY", jv)),
        },
        Decoder::List(sub) => Ok(list_from_vec(decode_items(*sub, jv, "a LIST")?)),
        Decoder::Array(sub) => Ok(arr_from_slice(&decode_items(*sub, jv, "a LIST")?)),
        Decoder::KeyValuePairs(sub) => Ok(list_from_vec(decode_pairs(*sub, jv)?)),
        Decoder::Dict(sub) => Ok(dict_from_list(list_from_vec(decode_pairs(*sub, jv)?))),
        Decoder::Maybe(sub) => match run_decoder(*sub, jv) {
            Ok(v) => Ok(just(v)),
            Err(_) => Ok(nothing()),
        },
        // `oneOf [ null Nothing, map Just sub ]`, which is what it is in
        // elm/json, without the two decoders and the error for the first.
        Decoder::Nullable(sub) => {
            if let JKind::Null = jkind(jv) {
                return Ok(nothing());
            }
            match run_decoder(*sub, jv) {
                Ok(v) => Ok(just(v)),
                Err(e) => Err(OneOf(vec![Expecting("null", jv), e])),
            }
        }
        Decoder::OneOf(decs) => {
            let mut errors = Vec::new();
            for d in decs {
                match run_decoder(*d, jv) {
                    Ok(v) => return Ok(v),
                    Err(e) => errors.push(e),
                }
            }
            Err(OneOf(errors))
        }
        Decoder::OneOrMore(to_value, sub) => {
            let items = decode_items(*sub, jv, "a LIST")?;
            if items.is_empty() {
                Err(Expecting("a JSON ARRAY with at least ONE element", jv))
            } else {
                Ok(ap2(*to_value, items[0], list_from_slice(&items[1..])))
            }
        }
        Decoder::Map(f, sub) => {
            let v = run_decoder(*sub, jv)?;
            Ok(ap1(*f, v))
        }
        // Every decoder run on the same value, and the function called once
        // with what they made (it was applied to one at a time: a closure
        // made for each but the last).
        Decoder::MapMany(f, decs) => {
            let mut values = [0u64; 8];
            for (at, d) in decs.iter().enumerate() {
                values[at] = run_decoder(*d, jv)?;
            }
            Ok(rt_apply(*f, decs.len() as i32, values.as_ptr()))
        }
        Decoder::AndThen(f, sub) => {
            let v = run_decoder(*sub, jv)?;
            run_decoder(ap1(*f, v), jv)
        }
        Decoder::Lazy(thunk) => run_decoder(ap1(*thunk, unit()), jv),
    }
}

unsafe fn run_to_result(dec_w: u64, jv: u64) -> u64 {
    match run_decoder(dec_w, jv) {
        Ok(v) => res_ok(v),
        Err(e) => res_err(decode_error_value(&e)),
    }
}

// --- decoder combinators (values) ---
unsafe extern "C" fn json_null(fallback: u64) -> u64 {
    mk_decoder(Decoder::Null(fallback))
}
unsafe extern "C" fn json_succeed(x: u64) -> u64 {
    mk_decoder(Decoder::Succeed(x))
}
unsafe extern "C" fn json_fail(msg: u64) -> u64 {
    mk_decoder(Decoder::Fail(msg))
}
unsafe extern "C" fn json_field(name: u64, dec: u64) -> u64 {
    mk_decoder(field_decoder(name, dec))
}
unsafe extern "C" fn json_at(path: u64, dec: u64) -> u64 {
    // Fold right: at [a,b] d == field a (field b d).
    let names = to_vec(path);
    let mut result = dec;
    for &n in names.iter().rev() {
        result = mk_decoder(field_decoder(n, result));
    }
    result
}
unsafe extern "C" fn json_index(i: u64, dec: u64) -> u64 {
    mk_decoder(Decoder::Index(int_val(i) as usize, dec))
}
unsafe extern "C" fn json_list_dec(dec: u64) -> u64 {
    mk_decoder(Decoder::List(dec))
}
unsafe extern "C" fn json_array_dec(dec: u64) -> u64 {
    mk_decoder(Decoder::Array(dec))
}
unsafe extern "C" fn json_key_value_pairs(dec: u64) -> u64 {
    mk_decoder(Decoder::KeyValuePairs(dec))
}
unsafe extern "C" fn json_dict_dec(dec: u64) -> u64 {
    mk_decoder(Decoder::Dict(dec))
}
unsafe extern "C" fn json_maybe(dec: u64) -> u64 {
    mk_decoder(Decoder::Maybe(dec))
}
unsafe extern "C" fn json_nullable(dec: u64) -> u64 {
    mk_decoder(Decoder::Nullable(dec))
}
unsafe extern "C" fn json_one_of(decoders: u64) -> u64 {
    mk_decoder(Decoder::OneOf(to_vec(decoders)))
}
unsafe extern "C" fn json_one_or_more(to_value: u64, dec: u64) -> u64 {
    mk_decoder(Decoder::OneOrMore(to_value, dec))
}
unsafe extern "C" fn json_lazy(thunk: u64) -> u64 {
    mk_decoder(Decoder::Lazy(thunk))
}
unsafe extern "C" fn json_map(f: u64, dec: u64) -> u64 {
    mk_decoder(Decoder::Map(f, dec))
}
// Json.Decode mapN family: one macro over the argument arity.
macro_rules! json_mapn {
    ($(#[$attr:meta])* $name:ident, $($arg:ident),+) => {
        $(#[$attr])*
        unsafe extern "C" fn $name(f: u64, $($arg: u64),+) -> u64 {
            mk_decoder(Decoder::MapMany(f, vec![$($arg),+]))
        }
    };
}
json_mapn!(json_map2, a, b);
json_mapn!(json_map3, a, b, c);
json_mapn!(json_map4, a, b, c, d);
json_mapn!(json_map5, a, b, c, d, e);
json_mapn!(json_map6, a, b, c, d, e, g);
json_mapn!(json_map7, a, b, c, d, e, g, h);
json_mapn!(#[allow(clippy::too_many_arguments)] json_map8, a, b, c, d, e, g, h, i);
unsafe extern "C" fn json_and_then(f: u64, dec: u64) -> u64 {
    mk_decoder(Decoder::AndThen(f, dec))
}
unsafe extern "C" fn json_decode_value(dec: u64, value: u64) -> u64 {
    run_to_result(dec, value)
}
unsafe extern "C" fn json_decode_string(dec: u64, s: u64) -> u64 {
    match json_parse(str_slice(s)) {
        Ok(value) => run_to_result(dec, value),
        Err(msg) => res_err(json_failure(format!("This is not valid JSON! {}", msg), s)),
    }
}

/// `str_bytes` reads a String value's UTF-8 bytes.
unsafe fn str_bytes(w: u64) -> Vec<u8> {
    match deref(w) {
        Value::Str(b) => b.clone(),
        Value::StrCat { .. } | Value::StrSlice { .. } => sbytes(w).to_vec(),
        _ => {
            eprintln!("alm: expected a String, found {}", variant_name(w));
            crash!("expected a String")
        }
    }
}

/// A String's UTF-8 bytes, borrowed (values are never freed, so 'a is sound).
unsafe fn str_slice<'a>(w: u64) -> &'a [u8] {
    match deref(w) {
        Value::Str(b) => b,
        Value::StrCat { .. } | Value::StrSlice { .. } => sbytes(w),
        _ => {
            eprintln!("alm: expected a String, found {}", variant_name(w));
            if std::env::var("ALM_CRASH_BT").is_ok() {
                eprintln!("{}", std::backtrace::Backtrace::force_capture());
            }
            crash!("expected a String")
        }
    }
}

// PARSER — Elm.Kernel.Parser string-scanning primitives (elm/parser), ported
// from the JS runtime. Offsets are opaque to Elm code (only these primitives
// interpret them), so they are byte offsets into the UTF-8 string here, while
// row/col count characters (Unicode scalars) — self-consistent, and identical
// to the JS backend for ASCII input.

unsafe fn triple(a: u64, b: u64, c: u64) -> u64 {
    tuple_of(&[a, b, c])
}

/// Decode the UTF-8 scalar at byte `o` and its byte length. Assumes valid
/// UTF-8 with `o` on a leading byte and enough bytes following.
fn decode_char(b: &[u8], o: usize) -> (u32, usize) {
    let c0 = b[o];
    if c0 < 0x80 {
        (c0 as u32, 1)
    } else if c0 >> 5 == 0b110 {
        (((c0 as u32 & 0x1F) << 6) | (b[o + 1] as u32 & 0x3F), 2)
    } else if c0 >> 4 == 0b1110 {
        (
            ((c0 as u32 & 0x0F) << 12)
                | ((b[o + 1] as u32 & 0x3F) << 6)
                | (b[o + 2] as u32 & 0x3F),
            3,
        )
    } else {
        (
            ((c0 as u32 & 0x07) << 18)
                | ((b[o + 1] as u32 & 0x3F) << 12)
                | ((b[o + 2] as u32 & 0x3F) << 6)
                | (b[o + 3] as u32 & 0x3F),
            4,
        )
    }
}

unsafe extern "C" fn parser_is_sub_string(
    small: u64,
    offset: u64,
    row: u64,
    col: u64,
    big: u64,
) -> u64 {
    // Offsets are CODEPOINT indices (consistent with `String.slice`, which
    // elm/parser's `getChompedString` uses): a byte-offset scheme would slice
    // the wrong substring for multi-byte input. `char_byte` maps the codepoint
    // offset to a byte position; the returned offset is again a codepoint index.
    let s = str_slice(small);
    let b = str_slice(big);
    let co = int_val(offset) as usize;
    let mut bo = parser_cp_byte(big, b, co);
    let mut new_co = co;
    let mut r = int_val(row);
    let mut c = int_val(col);
    let mut si = 0usize;
    let mut good = true;
    while si < s.len() {
        if bo >= b.len() {
            good = false;
            break;
        }
        let (sc, sl) = decode_char(s, si);
        let (bc, bl) = decode_char(b, bo);
        if sc != bc {
            good = false;
            break;
        }
        if sc == 0x0A {
            r += 1;
            c = 1;
        } else {
            c += 1;
        }
        bo += bl;
        si += sl;
        new_co += 1;
    }
    triple(rt_int(if good { new_co as i64 } else { -1 }), rt_int(r), rt_int(c))
}

// All parser offsets below are CODEPOINT indices (see `parser_is_sub_string`):
// `char_byte` maps a codepoint offset to a byte position; digits/ASCII are one
// byte each so the codepoint offset advances by the number matched.
unsafe extern "C" fn parser_is_sub_char(predicate: u64, offset: u64, string: u64) -> u64 {
    let s = str_slice(string);
    let co = int_val(offset) as usize;
    let bo = parser_cp_byte(string, s, co);
    if s.len() <= bo {
        return rt_int(-1);
    }
    let (cp, _len) = decode_char(s, bo);
    if !rt_is_true(ap1(predicate, rt_chr(cp as i32))) {
        return rt_int(-1);
    }
    if cp == 0x0A {
        rt_int(-2)
    } else {
        rt_int((co + 1) as i64)
    }
}

unsafe extern "C" fn parser_is_ascii_code(code: u64, offset: u64, string: u64) -> u64 {
    let s = str_slice(string);
    let bo = parser_cp_byte(string, s, int_val(offset) as usize);
    let byte = if bo < s.len() { s[bo] as i64 } else { -1 };
    rt_bool(byte == int_val(code))
}

unsafe extern "C" fn parser_chomp_base10(offset: u64, string: u64) -> u64 {
    let s = str_slice(string);
    let co = int_val(offset) as usize;
    let mut bo = parser_cp_byte(string, s, co);
    let mut n = co;
    while bo < s.len() && (0x30..=0x39).contains(&s[bo]) {
        bo += 1;
        n += 1;
    }
    rt_int(n as i64)
}

unsafe extern "C" fn parser_consume_base(base: u64, offset: u64, string: u64) -> u64 {
    let s = str_slice(string);
    let base = int_val(base);
    let co = int_val(offset) as usize;
    let mut bo = parser_cp_byte(string, s, co);
    let mut n = co;
    let mut total: i64 = 0;
    while bo < s.len() {
        let digit = s[bo] as i64 - 0x30;
        if digit < 0 || base <= digit {
            break;
        }
        total = base * total + digit;
        bo += 1;
        n += 1;
    }
    pair(rt_int(n as i64), rt_int(total))
}

unsafe extern "C" fn parser_consume_base16(offset: u64, string: u64) -> u64 {
    let s = str_slice(string);
    let co = int_val(offset) as usize;
    let mut bo = parser_cp_byte(string, s, co);
    let mut n = co;
    let mut total: i64 = 0;
    while bo < s.len() {
        let code = s[bo];
        let d = match code {
            0x30..=0x39 => (code - 0x30) as i64,
            0x41..=0x46 => (code - 55) as i64,
            0x61..=0x66 => (code - 87) as i64,
            _ => break,
        };
        total = 16 * total + d;
        bo += 1;
        n += 1;
    }
    pair(rt_int(n as i64), rt_int(total))
}

unsafe extern "C" fn parser_find_sub_string(
    small: u64,
    offset: u64,
    row: u64,
    col: u64,
    big: u64,
) -> u64 {
    // Codepoint offsets (see `parser_is_sub_string`). Find `small` by bytes,
    // then report the match position as a codepoint offset.
    let s = str_slice(small);
    let b = str_slice(big);
    let o0 = int_val(offset) as usize;
    let bo0 = parser_cp_byte(big, b, o0);
    let bmatch: i64 = if s.is_empty() {
        bo0.min(b.len()) as i64
    } else if bo0 <= b.len() {
        b[bo0..]
            .windows(s.len())
            .position(|w| w == s)
            .map(|p| (bo0 + p) as i64)
            .unwrap_or(-1)
    } else {
        -1
    };
    let new_offset: i64 = if bmatch < 0 {
        -1
    } else {
        (o0 + cp_count(&b[bo0..bmatch as usize])) as i64
    };
    let target = if bmatch < 0 {
        b.len()
    } else {
        bmatch as usize + s.len()
    };
    let mut o = bo0;
    let mut r = int_val(row);
    let mut c = int_val(col);
    while o < target {
        let (cp, len) = decode_char(b, o);
        if cp == 0x0A {
            c = 1;
            r += 1;
        } else {
            c += 1;
        }
        o += len;
    }
    triple(rt_int(new_offset), rt_int(r), rt_int(c))
}

// --- errorToString (faithful port of elm/json) ---
fn json_indent_err(s: &str) -> String {
    s.replace('\n', "\n    ")
}
unsafe fn error_to_string_help(err: u64, context: &[String]) -> String {
    let (idx, name) = match deref(err) {
        Value::Ctor { index, name, .. } => (*index, cname(*name)),
        _ => return String::new(),
    };
    match name {
        "Field" => {
            let f = String::from_utf8_lossy(&str_bytes(ctor_get(err, 0))).to_string();
            let simple = !f.is_empty()
                && f.as_bytes()[0].is_ascii_alphabetic()
                && f.bytes().skip(1).all(|c| c.is_ascii_alphanumeric());
            let field_name = if simple {
                format!(".{}", f)
            } else {
                format!("['{}']", f)
            };
            let mut ctx = vec![field_name];
            ctx.extend_from_slice(context);
            error_to_string_help(ctor_get(err, 1), &ctx)
        }
        "Index" => {
            let i = int_val(ctor_get(err, 0));
            let mut ctx = vec![format!("[{}]", i)];
            ctx.extend_from_slice(context);
            error_to_string_help(ctor_get(err, 1), &ctx)
        }
        "OneOf" => {
            let errors = to_vec(ctor_get(err, 0));
            let path: String = context.iter().rev().cloned().collect();
            if errors.is_empty() {
                return if context.is_empty() {
                    "Ran into a Json.Decode.oneOf with no possibilities!".to_string()
                } else {
                    format!("Ran into a Json.Decode.oneOf with no possibilities at json{}", path)
                };
            }
            if errors.len() == 1 {
                return error_to_string_help(errors[0], context);
            }
            let starter = if context.is_empty() {
                "Json.Decode.oneOf".to_string()
            } else {
                format!("The Json.Decode.oneOf at json{}", path)
            };
            let mut parts = vec![format!(
                "{} failed in the following {} ways:",
                starter,
                errors.len()
            )];
            for (i, &e) in errors.iter().enumerate() {
                parts.push(format!(
                    "\n\n({}) {}",
                    i + 1,
                    json_indent_err(&error_to_string_help(e, &[]))
                ));
            }
            parts.join("\n\n")
        }
        _ => {
            // Failure.
            let _ = idx;
            let msg = String::from_utf8_lossy(&str_bytes(ctor_get(err, 0))).to_string();
            let rendered = json_serialize(ctor_get(err, 1), 4);
            let intro = if context.is_empty() {
                "Problem with the given value:\n\n".to_string()
            } else {
                let path: String = context.iter().rev().cloned().collect();
                format!("Problem with the value at json{}:\n\n    ", path)
            };
            format!("{}{}\n\n{}", intro, json_indent_err(&rendered), msg)
        }
    }
}
unsafe extern "C" fn json_error_to_string(err: u64) -> u64 {
    mkstr(error_to_string_help(err, &[]).into_bytes())
}

// --- encoders ---
//
// A string, a number and a boolean are JSON values as they are.
unsafe extern "C" fn encode_string(s: u64) -> u64 {
    s
}
unsafe extern "C" fn encode_int(n: u64) -> u64 {
    n
}
unsafe extern "C" fn encode_float(n: u64) -> u64 {
    n
}
unsafe extern "C" fn encode_bool(b: u64) -> u64 {
    b
}
/// The array of what `f` makes of each of `items`.
unsafe fn encode_each(f: u64, mut items: Vec<u64>) -> u64 {
    for item in items.iter_mut() {
        *item = ap1(f, *item);
    }
    alloc(Value::Json(JsonValue::JArray(items)))
}
unsafe extern "C" fn encode_list(f: u64, items: u64) -> u64 {
    encode_each(f, to_vec(items))
}
unsafe extern "C" fn encode_array(f: u64, arr: u64) -> u64 {
    encode_each(f, arr_elems(arr))
}
unsafe extern "C" fn encode_set(f: u64, set: u64) -> u64 {
    encode_each(f, set_elems(set))
}
unsafe extern "C" fn encode_object(pairs: u64) -> u64 {
    let pairs = to_vec(pairs);
    let mut fields = Fields::with_capacity(pairs.len());
    for p in pairs {
        fields.put(rt_tuple_item(p, 0), rt_tuple_item(p, 1));
    }
    fields.object()
}
unsafe extern "C" fn encode_dict(to_key: u64, to_value: u64, dict: u64) -> u64 {
    let entries = dict_pairs(dict);
    let mut fields = Fields::with_capacity(entries.len());
    for (k, v) in entries {
        let key = ap1(to_key, k);
        fields.put(key, ap1(to_value, v));
    }
    fields.object()
}
unsafe extern "C" fn encode_encode(indent: u64, value: u64) -> u64 {
    let mut out = Vec::with_capacity(64);
    json_write(value, int_val(indent).max(0) as usize, 0, &mut out);
    mkstr(out)
}

// --- JSON serializer, matching JSON.stringify(value, null, indent) ---
unsafe fn json_serialize(jv: u64, indent: usize) -> String {
    let mut out = Vec::new();
    json_write(jv, indent, 0, &mut out);
    String::from_utf8_lossy(&out).into_owned()
}
fn json_number_str(n: f64) -> String {
    if !n.is_finite() {
        return "null".to_string();
    }
    if n == 0.0 {
        return "0".to_string(); // normalizes -0
    }
    fmt_float(n)
}
/// An Int as JSON has it. JavaScript's numbers are doubles, and past what a
/// double holds exactly it writes the double.
fn json_write_int(n: i64, out: &mut Vec<u8>) {
    if n.unsigned_abs() >= 1 << 53 {
        out.extend_from_slice(json_number_str(n as f64).as_bytes());
        return;
    }
    let mut digits = [0u8; 20];
    let mut at = digits.len();
    let mut rest = n.unsigned_abs();
    loop {
        at -= 1;
        digits[at] = b'0' + (rest % 10) as u8;
        rest /= 10;
        if rest == 0 {
            break;
        }
    }
    if n < 0 {
        at -= 1;
        digits[at] = b'-';
    }
    out.extend_from_slice(&digits[at..]);
}
unsafe fn json_write(jv: u64, indent: usize, depth: usize, out: &mut Vec<u8>) {
    match jkind(jv) {
        // An embedded Elm value has no JSON serialization (it is never encoded;
        // HtmlAsJson trees are decoded, not stringified). Emit null defensively.
        JKind::Opaque | JKind::Null => out.extend_from_slice(b"null"),
        JKind::Bool(b) => out.extend_from_slice(if b { b"true" } else { b"false" }),
        JKind::Int(n) => json_write_int(n, out),
        JKind::Float(n) => out.extend_from_slice(json_number_str(n).as_bytes()),
        JKind::Str => json_str_utf8(str_slice(jv), out),
        JKind::Array(items) => {
            if items.is_empty() {
                out.extend_from_slice(b"[]");
                return;
            }
            out.push(b'[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                json_newline_indent(indent, depth + 1, out);
                json_write(*item, indent, depth + 1, out);
            }
            json_newline_indent(indent, depth, out);
            out.push(b']');
        }
        JKind::Object(fields) => {
            if fields.is_empty() {
                out.extend_from_slice(b"{}");
                return;
            }
            out.push(b'{');
            for (i, (k, v)) in fields.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                json_newline_indent(indent, depth + 1, out);
                json_str_utf8(str_slice(*k), out);
                out.push(b':');
                if indent > 0 {
                    out.push(b' ');
                }
                json_write(*v, indent, depth + 1, out);
            }
            json_newline_indent(indent, depth, out);
            out.push(b'}');
        }
    }
}
fn json_newline_indent(indent: usize, depth: usize, out: &mut Vec<u8>) {
    if indent > 0 {
        out.push(b'\n');
        out.resize(out.len() + indent * depth, b' ');
    }
}
// Write a UTF-8 byte string as a JSON string literal (escaping ASCII controls
// and quotes; multi-byte UTF-8 sequences pass through verbatim). What needs
// no escape, which is nearly all of it, is copied a run at a time.
fn json_str_utf8(s: &[u8], out: &mut Vec<u8>) {
    out.push(b'"');
    let mut run = 0;
    for (at, &c) in s.iter().enumerate() {
        if c >= 0x20 && c != b'"' && c != b'\\' {
            continue;
        }
        out.extend_from_slice(&s[run..at]);
        run = at + 1;
        match c {
            b'"' => out.extend_from_slice(b"\\\""),
            b'\\' => out.extend_from_slice(b"\\\\"),
            0x08 => out.extend_from_slice(b"\\b"),
            0x0c => out.extend_from_slice(b"\\f"),
            b'\n' => out.extend_from_slice(b"\\n"),
            b'\r' => out.extend_from_slice(b"\\r"),
            b'\t' => out.extend_from_slice(b"\\t"),
            c => {
                const HEX: &[u8; 16] = b"0123456789abcdef";
                out.extend_from_slice(b"\\u00");
                out.push(HEX[(c >> 4) as usize]);
                out.push(HEX[(c & 15) as usize]);
            }
        }
    }
    out.extend_from_slice(&s[run..]);
    out.push(b'"');
}

// --- JSON parser (for decodeString) ---

/// How many short strings a parse remembers, to hand out again.
const JSON_SEEN: usize = 64;
/// The longest string it remembers.
const JSON_SEEN_BYTES: usize = 24;

/// Reads JSON text into value words. The items of the arrays and the fields
/// of the objects being read are kept on two stacks, each array and object
/// then made in one allocation of the size it turned out to have. A short
/// string that was read before is the same string again: the keys of the
/// objects of an array are a handful of strings, not one for each object,
/// and a decoder that found its field in one object finds it in the next
/// without reading a key.
struct JsonParser<'a> {
    b: &'a [u8],
    i: usize,
    items: Vec<u64>,
    fields: Vec<(u64, u64)>,
    seen: [(u64, u64); JSON_SEEN],
    scratch: Vec<u8>,
}
impl<'a> JsonParser<'a> {
    fn ws(&mut self) {
        while self.i < self.b.len() && matches!(self.b[self.i], b' ' | b'\t' | b'\n' | b'\r') {
            self.i += 1;
        }
    }
    unsafe fn value(&mut self) -> Result<u64, String> {
        self.ws();
        if self.i >= self.b.len() {
            return Err("Unexpected end of JSON input".to_string());
        }
        match self.b[self.i] {
            b'{' => self.object(),
            b'[' => self.array(),
            b'"' => Ok(self.string()?.0),
            b't' => self.lit(b"true", rt_bool(true)),
            b'f' => self.lit(b"false", rt_bool(false)),
            b'n' => self.lit(b"null", jnull()),
            b'-' | b'0'..=b'9' => self.number(),
            c => Err(format!("Unexpected token {} in JSON", c as char)),
        }
    }
    fn lit(&mut self, word: &[u8], v: u64) -> Result<u64, String> {
        if self.b[self.i..].starts_with(word) {
            self.i += word.len();
            Ok(v)
        } else {
            Err("Unexpected token in JSON".to_string())
        }
    }
    /// A number, as JSON spells one: no leading zeros, digits on both sides
    /// of a point, digits in an exponent.
    unsafe fn number(&mut self) -> Result<u64, String> {
        let b = self.b;
        let start = self.i;
        let mut i = start;
        let digit = |i: usize| i < b.len() && b[i].is_ascii_digit();
        let negative = b[i] == b'-';
        if negative {
            i += 1;
        }
        let whole = i;
        let mut n: i64 = 0;
        while digit(i) {
            // Past fifteen digits the value is no longer needed: it is read
            // again below, as a double.
            if i - whole < 15 {
                n = n * 10 + (b[i] - b'0') as i64;
            }
            i += 1;
        }
        let bad = |at: usize| -> Result<u64, String> {
            Err(format!("Invalid number: {}", String::from_utf8_lossy(&b[start..(at + 1).min(b.len())])))
        };
        if i == whole || (b[whole] == b'0' && i - whole > 1) {
            return bad(i);
        }
        let mut plain = i - whole <= 15;
        if i < b.len() && b[i] == b'.' {
            plain = false;
            i += 1;
            if !digit(i) {
                return bad(i);
            }
            while digit(i) {
                i += 1;
            }
        }
        if i < b.len() && matches!(b[i], b'e' | b'E') {
            plain = false;
            i += 1;
            if i < b.len() && matches!(b[i], b'+' | b'-') {
                i += 1;
            }
            if !digit(i) {
                return bad(i);
            }
            while digit(i) {
                i += 1;
            }
        }
        self.i = i;
        // An integer of a size a double holds exactly, which is most numbers
        // in most JSON: its digits were its value. (Not `-0`: that is a
        // double and no Int.)
        if plain && !(negative && n == 0) {
            return Ok(rt_int(if negative { -n } else { n }));
        }
        let text = std::str::from_utf8(&b[start..i]).unwrap_or("");
        match text.parse::<f64>() {
            Ok(n) => Ok(jnumber(n)),
            Err(_) => Err(format!("Invalid number: {}", text)),
        }
    }
    /// The string of the given bytes: the one read before, if it is short and
    /// one was.
    unsafe fn text(&mut self, bytes: &[u8]) -> (u64, u64) {
        let hash = short_hash(bytes);
        if bytes.len() > JSON_SEEN_BYTES {
            return (jbytes(bytes), hash);
        }
        let slot = (hash >> 32) as usize % JSON_SEEN;
        let (seen_hash, seen) = self.seen[slot];
        if seen != 0 && seen_hash == hash && str_slice(seen) == bytes {
            return (seen, hash);
        }
        let made = jbytes(bytes);
        self.seen[slot] = (hash, made);
        (made, hash)
    }
    /// A string, and the hash of its bytes (see `short_hash`).
    unsafe fn string(&mut self) -> Result<(u64, u64), String> {
        self.i += 1; // opening quote
        let b = self.b;
        let start = self.i;
        // Nearly every string has no escape in it, and is a piece of the
        // text as it stands.
        let mut i = start;
        while i < b.len() && b[i] != b'"' && b[i] != b'\\' && b[i] >= 0x20 {
            i += 1;
        }
        if i < b.len() && b[i] == b'"' {
            self.i = i + 1;
            return Ok(self.text(&b[start..i]));
        }
        let mut out = std::mem::take(&mut self.scratch);
        out.clear();
        let done = self.escaped(&mut out);
        let made = match done {
            Ok(()) => Ok(self.text(&out)),
            Err(message) => Err(message),
        };
        self.scratch = out;
        made
    }
    /// A string with escapes in it, read into `out`.
    fn escaped(&mut self, out: &mut Vec<u8>) -> Result<(), String> {
        while self.i < self.b.len() {
            let c = self.b[self.i];
            match c {
                b'"' => {
                    self.i += 1;
                    return Ok(());
                }
                b'\\' => {
                    self.i += 1;
                    if self.i >= self.b.len() {
                        return Err("Unterminated string".to_string());
                    }
                    match self.b[self.i] {
                        b'"' => out.push(b'"'),
                        b'\\' => out.push(b'\\'),
                        b'/' => out.push(b'/'),
                        b'b' => out.push(0x08),
                        b'f' => out.push(0x0c),
                        b'n' => out.push(b'\n'),
                        b'r' => out.push(b'\r'),
                        b't' => out.push(b'\t'),
                        b'u' => {
                            let cp = self.hex4()?;
                            let scalar = if (0xD800..=0xDBFF).contains(&cp) {
                                // High surrogate: expect a following \uXXXX low surrogate.
                                if self.b[self.i + 1..].starts_with(b"\\u") {
                                    self.i += 2; // consume "\\u" for the low half (i is at 'u' of high)
                                    let lo = self.hex4()?;
                                    0x10000u32.wrapping_add((cp - 0xD800) << 10).wrapping_add(lo.wrapping_sub(0xDC00))
                                } else {
                                    cp
                                }
                            } else {
                                cp
                            };
                            let ch = char::from_u32(scalar).unwrap_or('\u{fffd}');
                            let mut buf = [0u8; 4];
                            out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                        }
                        other => return Err(format!("Invalid escape: \\{}", other as char)),
                    }
                    self.i += 1;
                }
                // A control character has to be written as an escape, as
                // `JSON.parse` has it.
                c if c < 0x20 => {
                    return Err("Bad control character in string literal".to_string());
                }
                _ => {
                    // The run of ordinary bytes up to the next quote,
                    // backslash or control character, in one piece.
                    let start = self.i;
                    while self.i < self.b.len()
                        && !matches!(self.b[self.i], b'"' | b'\\')
                        && self.b[self.i] >= 0x20
                    {
                        self.i += 1;
                    }
                    out.extend_from_slice(&self.b[start..self.i]);
                }
            }
        }
        Err("Unterminated string".to_string())
    }
    fn hex4(&mut self) -> Result<u32, String> {
        // self.i points at 'u'; read the next 4 hex digits.
        if self.i + 4 >= self.b.len() {
            return Err("Invalid \\u escape".to_string());
        }
        let hex = std::str::from_utf8(&self.b[self.i + 1..self.i + 5]).unwrap_or("");
        let v = u32::from_str_radix(hex, 16).map_err(|_| "Invalid \\u escape".to_string())?;
        self.i += 4;
        Ok(v)
    }
    unsafe fn array(&mut self) -> Result<u64, String> {
        self.i += 1; // [
        let base = self.items.len();
        self.ws();
        if self.i < self.b.len() && self.b[self.i] == b']' {
            self.i += 1;
            return Ok(jarray(&[]));
        }
        loop {
            let item = self.value()?;
            self.items.push(item);
            self.ws();
            if self.i >= self.b.len() {
                return Err("Unterminated array".to_string());
            }
            match self.b[self.i] {
                b',' => {
                    self.i += 1;
                }
                b']' => {
                    self.i += 1;
                    let made = jarray(&self.items[base..]);
                    self.items.truncate(base);
                    return Ok(made);
                }
                c => return Err(format!("Unexpected token {} in array", c as char)),
            }
        }
    }
    unsafe fn object(&mut self) -> Result<u64, String> {
        self.i += 1; // {
        let base = self.fields.len();
        // Which keys this object may have already: a bit for each, and past
        // a few dozen an index (see `Fields`, which this is, on a stack).
        let mut mask = 0u64;
        let mut index: Option<std::collections::HashMap<&'static [u8], usize>> = None;
        self.ws();
        if self.i < self.b.len() && self.b[self.i] == b'}' {
            self.i += 1;
            return Ok(jobject(&[]));
        }
        loop {
            self.ws();
            if self.i >= self.b.len() || self.b[self.i] != b'"' {
                return Err("Expected string key in object".to_string());
            }
            let (key, hash) = self.string()?;
            self.ws();
            if self.i >= self.b.len() || self.b[self.i] != b':' {
                return Err("Expected ':' in object".to_string());
            }
            self.i += 1;
            let val = self.value()?;
            // Last key wins, matching JSON.parse.
            let bytes = str_slice(key);
            let bit = 1u64 << (hash & 63);
            let before = match &index {
                Some(index) => index.get(bytes).copied(),
                None if mask & bit == 0 => None,
                None => self.fields[base..]
                    .iter()
                    .position(|field| field.0 == key || str_slice(field.0) == bytes)
                    .map(|at| base + at),
            };
            match before {
                Some(at) => self.fields[at].1 = val,
                None => {
                    mask |= bit;
                    if let Some(index) = &mut index {
                        index.insert(bytes, self.fields.len());
                    }
                    self.fields.push((key, val));
                    if index.is_none() && self.fields.len() - base == FIELDS_INDEXED_FROM {
                        index = Some(
                            self.fields[base..]
                                .iter()
                                .enumerate()
                                .map(|(at, field)| (str_slice(field.0), base + at))
                                .collect(),
                        );
                    }
                }
            }
            self.ws();
            if self.i >= self.b.len() {
                return Err("Unterminated object".to_string());
            }
            match self.b[self.i] {
                b',' => {
                    self.i += 1;
                }
                b'}' => {
                    self.i += 1;
                    let made = jobject(&self.fields[base..]);
                    self.fields.truncate(base);
                    return Ok(made);
                }
                c => return Err(format!("Unexpected token {} in object", c as char)),
            }
        }
    }
}
unsafe fn json_parse(bytes: &[u8]) -> Result<u64, String> {
    let mut p = JsonParser {
        b: bytes,
        i: 0,
        items: Vec::new(),
        fields: Vec::new(),
        seen: [(0, 0); JSON_SEEN],
        scratch: Vec::new(),
    };
    let v = p.value()?;
    p.ws();
    if p.i != bytes.len() {
        return Err("Unexpected trailing characters".to_string());
    }
    Ok(v)
}

// KERNEL VALUE TABLE — the globals the generated code imports.
//
// Each has a function beside it that makes its value, `rtg$Maybe$map` for
// the global `$Maybe$map`, and nothing but generated code calls those: an
// object calls the one of each global it reads, as the program starts and
// before any of its code runs (`Codegen::emit_constants`). So a program has
// the kernel functions it names and the linker can leave the rest out; the
// thousand of them used to be made into closures at every start, by one
// function that named them all. The runtime itself is to read none of these
// globals for that reason: one it wants it makes for itself (`IDENTITY`).

macro_rules! kernel_made {
    ($id:ident, $sym:literal, $value:expr) => {
        const _: () = {
            #[export_name = concat!("rtg", $sym)]
            unsafe extern "C" fn made() {
                // Asked for by every object that reads it.
                if $id.get() == 0 {
                    $id.set($value);
                }
            }
        };
    };
}

macro_rules! kernel_fns {
    ($( $id:ident $sym:literal $f:path , $ar:tt ; )*) => {
        $( #[export_name = $sym] static $id: Global = Global::NULL; )*
        $( kernel_made!($id, $sym, rt_closure(($f as usize) as *const (), $ar, 0, std::ptr::null())); )*
        $( kernel_direct!($sym, $f, $ar); )*
    };
}

/// The way in to a kernel function for generated code that gives it all its
/// arguments: `rtk$Maybe$map` beside the global `$Maybe$map` that holds the
/// function as a value. A call through the value looks at a closure, at how
/// much of it is applied, and jumps twice on what it finds. The compiler
/// reads the same table (its build script does) for which calls these are.
macro_rules! kernel_direct {
    ($sym:literal, $f:path, 1) => {
        const _: () = {
            #[export_name = concat!("rtk", $sym)]
            unsafe extern "C" fn direct(a: u64) -> u64 {
                $f(a)
            }
        };
    };
    ($sym:literal, $f:path, 2) => {
        const _: () = {
            #[export_name = concat!("rtk", $sym)]
            unsafe extern "C" fn direct(a: u64, b: u64) -> u64 {
                $f(a, b)
            }
        };
    };
    ($sym:literal, $f:path, 3) => {
        const _: () = {
            #[export_name = concat!("rtk", $sym)]
            unsafe extern "C" fn direct(a: u64, b: u64, c: u64) -> u64 {
                $f(a, b, c)
            }
        };
    };
    ($sym:literal, $f:path, 4) => {
        const _: () = {
            #[export_name = concat!("rtk", $sym)]
            unsafe extern "C" fn direct(a: u64, b: u64, c: u64, d: u64) -> u64 {
                $f(a, b, c, d)
            }
        };
    };
    ($sym:literal, $f:path, 5) => {
        const _: () = {
            #[export_name = concat!("rtk", $sym)]
            unsafe extern "C" fn direct(a: u64, b: u64, c: u64, d: u64, e: u64) -> u64 {
                $f(a, b, c, d, e)
            }
        };
    };
    ($sym:literal, $f:path, $more:tt) => {};
}

/// The globals that are values the runtime has a use for itself, or that
/// are made together: `runtime_init` makes them, and the function generated
/// code calls for one finds nothing left to do.
macro_rules! kernel_vals {
    ($( $id:ident $sym:literal ; )*) => {
        $( #[export_name = $sym] static $id: Global = Global::NULL; )*
        $( const _: () = {
            #[export_name = concat!("rtg", $sym)]
            unsafe extern "C" fn made() {}
        }; )*
    };
}

// --- elm/regex kernels (engine via the alm-regex glue) ---

unsafe fn regex_ptr(re: u64) -> *const core::ffi::c_void {
    match deref(re) {
        Value::Regex(p) => *p,
        _ => std::ptr::null(),
    }
}

/// Slice `s` to the codepoint range `[cstart, cend)` as a new string value.
unsafe fn str_char_slice(s: &str, cstart: i64, cend: i64) -> u64 {
    let bs = char_byte(s, cstart.max(0) as usize);
    let be = char_byte(s, cend.max(0) as usize);
    mkstr_copy(&s.as_bytes()[bs..be])
}

unsafe extern "C" fn regex_from_string_with(options: u64, string: u64) -> u64 {
    let ci = rt_is_true(rt_access(options, b"caseInsensitive ".as_ptr()));
    let ml = rt_is_true(rt_access(options, b"multiline ".as_ptr()));
    let s = str_slice(string);
    let p = alm_rx_compile(s.as_ptr(), s.len(), ci, ml);
    if p.is_null() {
        nothing()
    } else {
        just(alloc(Value::Regex(p)))
    }
}

unsafe extern "C" fn regex_contains(re: u64, string: u64) -> u64 {
    let p = regex_ptr(re);
    if p.is_null() {
        return rt_bool(false);
    }
    let s = str_slice(string);
    rt_bool(alm_rx_contains(p, s.as_ptr(), s.len()) != 0)
}

/// Build an elm `Match` record from the flat find buffer at `buf[i..]`,
/// returning `(record, next_i)`. `num` is the 1-based match ordinal.
unsafe fn build_match(s: &str, buf: &[i64], mut i: usize, num: i64) -> (u64, usize) {
    let mstart = buf[i];
    let mend = buf[i + 1];
    let ngroups = buf[i + 2] as usize;
    i += 3;
    let match_str = str_char_slice(s, mstart, mend);
    let mut gvals: Vec<u64> = Vec::with_capacity(ngroups);
    for _ in 0..ngroups {
        let gs = buf[i];
        let ge = buf[i + 1];
        i += 2;
        // The elm/regex JS kernel maps a submatch through TRUTHINESS
        // (`submatch ? Just : Nothing`), so an EMPTY capture ("") comes out
        // as Nothing, exactly like a non-participating group. Quirk-as-spec.
        gvals.push(if gs < 0 || gs == ge {
            nothing()
        } else {
            just(str_char_slice(s, gs, ge))
        });
    }
    let mut subs = nil();
    for mv in gvals.into_iter().rev() {
        subs = cons(mv, subs);
    }
    // Record fields in sorted-by-name order: index, match, number, submatches.
    let rec = rt_record_new(4);
    rt_record_set(rec, 0, b"index ".as_ptr(), mk_int(mstart));
    rt_record_set(rec, 1, b"match ".as_ptr(), match_str);
    rt_record_set(rec, 2, b"number ".as_ptr(), mk_int(num));
    rt_record_set(rec, 3, b"submatches ".as_ptr(), subs);
    (rec, i)
}

unsafe extern "C" fn regex_find_at_most(limit: u64, re: u64, string: u64) -> u64 {
    let p = regex_ptr(re);
    if p.is_null() {
        return nil();
    }
    let s = str_slice(string);
    let ss = std::str::from_utf8_unchecked(s);
    let mut out_len = 0usize;
    let buf_ptr = alm_rx_find(p, s.as_ptr(), s.len(), int_val(limit), &mut out_len);
    let buf = std::slice::from_raw_parts(buf_ptr, out_len);
    let nmatches = buf[0];
    let mut recs: Vec<u64> = Vec::with_capacity(nmatches as usize);
    let mut i = 1usize;
    for k in 0..nmatches {
        let (rec, ni) = build_match(ss, buf, i, k + 1);
        recs.push(rec);
        i = ni;
    }
    alm_rx_free(buf_ptr, out_len);
    let mut lst = nil();
    for rec in recs.into_iter().rev() {
        lst = cons(rec, lst);
    }
    lst
}

unsafe extern "C" fn regex_split_at_most(limit: u64, re: u64, string: u64) -> u64 {
    let p = regex_ptr(re);
    if p.is_null() {
        return cons(string, nil());
    }
    let s = str_slice(string);
    let ss = std::str::from_utf8_unchecked(s);
    let mut out_len = 0usize;
    let buf_ptr = alm_rx_split(p, s.as_ptr(), s.len(), int_val(limit), &mut out_len);
    let buf = std::slice::from_raw_parts(buf_ptr, out_len);
    let npieces = buf[0];
    let mut pieces: Vec<u64> = Vec::with_capacity(npieces as usize);
    let mut i = 1usize;
    for _ in 0..npieces {
        pieces.push(str_char_slice(ss, buf[i], buf[i + 1]));
        i += 2;
    }
    alm_rx_free(buf_ptr, out_len);
    let mut lst = nil();
    for pc in pieces.into_iter().rev() {
        lst = cons(pc, lst);
    }
    lst
}

unsafe extern "C" fn regex_replace_at_most(limit: u64, re: u64, replacer: u64, string: u64) -> u64 {
    let p = regex_ptr(re);
    let s = str_slice(string);
    if p.is_null() {
        return string;
    }
    let ss = std::str::from_utf8_unchecked(s);
    let mut out_len = 0usize;
    let buf_ptr = alm_rx_find(p, s.as_ptr(), s.len(), int_val(limit), &mut out_len);
    let buf = std::slice::from_raw_parts(buf_ptr, out_len);
    let nmatches = buf[0];
    let mut result: Vec<u8> = Vec::new();
    let mut last_char = 0i64;
    let mut i = 1usize;
    for k in 0..nmatches {
        let mstart = buf[i];
        let mend = buf[i + 1];
        let (rec, ni) = build_match(ss, buf, i, k + 1);
        i = ni;
        let bs = char_byte(ss, last_char.max(0) as usize);
        let be = char_byte(ss, mstart.max(0) as usize);
        result.extend_from_slice(&s[bs..be]);
        let repl = ap1(replacer, rec);
        result.extend_from_slice(str_slice(repl));
        last_char = mend;
    }
    let bs = char_byte(ss, last_char.max(0) as usize);
    result.extend_from_slice(&s[bs..]);
    alm_rx_free(buf_ptr, out_len);
    mkstr(result)
}

// --- elm/html + elm/virtual-dom (the Rust twin of runtime.js's _VDom_*) ---
//
// Virtual-dom nodes and attributes are ordinary tagged `Value::Ctor`s, so the
// generic structural `value_eq` compares them exactly as elm's `==` compares
// the plain objects `runtime.js` builds (Html without event handlers is
// comparable in elm, and elm-explorations/test relies on it). Each node kind
// and attribute kind gets a distinct constructor index — `value_eq` keys on
// index, so the indices must not collide across kinds. There is no renderer:
// native programs build and compare virtual dom, they do not mount it.

const NS_SVG: &[u8] = b"http://www.w3.org/2000/svg";

const VI_TEXT: u32 = 0;
const VI_NODE: u32 = 1;
const VI_KEYED: u32 = 2;
const VI_MAP: u32 = 4;
const AI_ATTR: u32 = 10;
const AI_PROP: u32 = 11;
const AI_STYLE: u32 = 12;
const AI_EVENT: u32 = 13;

unsafe fn str_is(w: u64, lit: &[u8]) -> bool {
    is_str_value(w) && sbytes(w) == lit
}

/// `a ++ " " ++ b` for two class strings (no leading space when `a` is empty),
/// mirroring elm/virtual-dom's className merge.
unsafe fn join_class(a: u64, b: u64) -> u64 {
    // Property values are `Json.Encode.Value`s: plain Str from the class
    // kernels, Json(JStr) from `VirtualDom.property "className" (Encode.string
    // s)` (elm-css, bootstrap) — accept both (see `prop_str`).
    let mut s = prop_str(a).to_vec();
    if !s.is_empty() {
        s.push(b' ');
    }
    s.extend_from_slice(prop_str(b));
    mkstr(s)
}

/// Merge repeated `className` properties / `class` attributes on one node into
/// a single space-joined value, like elm/virtual-dom's `_VirtualDom_organizeFacts`
/// (runtime.js `_VDom_organize`) — so `div [ class "a", class "b" ]` compares
/// equal to `div [ class "a b" ]`.
unsafe fn vdom_organize(attrs: u64) -> u64 {
    let items = to_vec(attrs);
    let mut props = 0usize;
    let mut raws = 0usize;
    for &a in &items {
        if let Value::Ctor { index, arg0, rest, .. } = deref(a) {
            if *index == AI_PROP && str_is(*arg0, b"className") {
                props += 1;
            } else if *index == AI_ATTR && str_is(*arg0, b"class") && rest[1] == nothing() {
                raws += 1;
            }
        }
    }
    if props < 2 && raws < 2 {
        return attrs;
    }
    let mut out: Vec<u64> = Vec::with_capacity(items.len());
    let mut prop_at: isize = -1;
    let mut raw_at: isize = -1;
    for &a in &items {
        match deref(a) {
            Value::Ctor { index, arg0, rest, .. }
                if *index == AI_PROP && str_is(*arg0, b"className") =>
            {
                if prop_at < 0 {
                    prop_at = out.len() as isize;
                    out.push(a);
                } else {
                    let merged = join_class(ctor_get(out[prop_at as usize], 1), rest[0]);
                    out[prop_at as usize] =
                        ctor(b"AProp\0".as_ptr(), AI_PROP, vec![*arg0, merged]);
                }
            }
            Value::Ctor { index, arg0, rest, .. }
                if *index == AI_ATTR && str_is(*arg0, b"class") && rest[1] == nothing() =>
            {
                if raw_at < 0 {
                    raw_at = out.len() as isize;
                    out.push(a);
                } else {
                    let merged = join_class(ctor_get(out[raw_at as usize], 1), rest[0]);
                    out[raw_at as usize] =
                        ctor(b"AAttr\0".as_ptr(), AI_ATTR, vec![*arg0, merged, nothing()]);
                }
            }
            _ => out.push(a),
        }
    }
    list_from_slice(&out)
}

unsafe fn vnode(tag: u64, attrs: u64, kids: u64, ns: u64) -> u64 {
    ctor(b"VNode\0".as_ptr(), VI_NODE, vec![tag, vdom_organize(attrs), kids, ns])
}

// text : String -> Html msg
unsafe extern "C" fn vdom_text1(text: u64) -> u64 {
    ctor(b"VText\0".as_ptr(), VI_TEXT, vec![text])
}
// node : String -> List (Attribute msg) -> List (Html msg) -> Html msg
unsafe extern "C" fn vdom_node3(tag: u64, attrs: u64, kids: u64) -> u64 {
    vnode(tag, attrs, kids, nothing())
}
// Svg.node — same, in the SVG namespace.
unsafe extern "C" fn vdom_node_ns3(tag: u64, attrs: u64, kids: u64) -> u64 {
    vnode(tag, attrs, kids, just(mkstr_copy(NS_SVG)))
}
// VirtualDom.nodeNS : String -> String -> ... (namespace supplied by caller)
unsafe extern "C" fn vdom_node_ns4(ns: u64, tag: u64, attrs: u64, kids: u64) -> u64 {
    vnode(tag, attrs, kids, just(ns))
}
// map : (a -> msg) -> Html a -> Html msg
unsafe extern "C" fn vdom_map2(f: u64, node: u64) -> u64 {
    ctor(b"VMap\0".as_ptr(), VI_MAP, vec![f, node])
}
// Keyed.node : String -> List (Attribute msg) -> List ( String, Html msg ) -> Html msg
unsafe extern "C" fn vdom_keyed3(tag: u64, attrs: u64, kids: u64) -> u64 {
    ctor(b"VKeyed\0".as_ptr(), VI_KEYED, vec![tag, vdom_organize(attrs), kids, nothing()])
}
unsafe extern "C" fn vdom_keyed_ns4(ns: u64, tag: u64, attrs: u64, kids: u64) -> u64 {
    ctor(b"VKeyed\0".as_ptr(), VI_KEYED, vec![tag, vdom_organize(attrs), kids, just(ns)])
}

// Attribute builders. `attr_property2`/`attr_attribute2` also back the
// per-attribute helpers (`class`, `href`, …) with the DOM key pre-applied.
unsafe extern "C" fn attr_style2(key: u64, val: u64) -> u64 {
    ctor(b"AStyle\0".as_ptr(), AI_STYLE, vec![key, val])
}
unsafe extern "C" fn attr_attribute2(key: u64, val: u64) -> u64 {
    ctor(b"AAttr\0".as_ptr(), AI_ATTR, vec![key, val, nothing()])
}
unsafe extern "C" fn attr_property2(key: u64, val: u64) -> u64 {
    ctor(b"AProp\0".as_ptr(), AI_PROP, vec![key, val])
}
// Int-valued attributes render to a string attribute (String.fromInt n).
unsafe extern "C" fn attr_int_str2(key: u64, n: u64) -> u64 {
    ctor(b"AAttr\0".as_ptr(), AI_ATTR, vec![key, string_from_int(n), nothing()])
}
// `autocomplete : Bool -> Attribute` is a string property "on"/"off" in elm.
unsafe extern "C" fn attr_autocomplete1(b: u64) -> u64 {
    let v = if rt_is_true(b) { b"on".to_vec() } else { b"off".to_vec() };
    ctor(b"AProp\0".as_ptr(), AI_PROP, vec![mkstr_copy(b"autocomplete"), mkstr(v)])
}
// classList : List ( String, Bool ) -> Attribute — the `True` names, space-joined.
unsafe extern "C" fn attr_class_list1(pairs: u64) -> u64 {
    let mut names: Vec<u8> = Vec::new();
    for &pair in &to_vec(pairs) {
        if rt_is_true(tuple_second(pair)) {
            if !names.is_empty() {
                names.push(b' ');
            }
            names.extend_from_slice(str_slice(tuple_first(pair)));
        }
    }
    ctor(b"AProp\0".as_ptr(), AI_PROP, vec![mkstr_copy(b"className"), mkstr(names)])
}
// Attributes.map : (a -> msg) -> Attribute a -> Attribute msg. Only events
// carry the msg; everything else is msg-agnostic and passes through.
unsafe extern "C" fn attr_map2(f: u64, attr: u64) -> u64 {
    match deref(attr) {
        Value::Ctor { index, arg0, rest, .. } if *index == AI_EVENT => {
            let dec = mk_decoder(Decoder::Map(f, rest[0]));
            ctor(b"AEvent\0".as_ptr(), AI_EVENT, vec![*arg0, dec, rest[1]])
        }
        _ => attr,
    }
}

// Events. `opts` is a tag: 0 normal, 1 stopPropagation, 2 preventDefault,
// 3 custom (mirrors runtime.js's option object; native never dispatches, so
// only the built value's shape matters).
unsafe fn event(name: &[u8], decoder: u64, opts: i64) -> u64 {
    ctor(b"AEvent\0".as_ptr(), AI_EVENT, vec![mkstr_copy(name), decoder, mk_int(opts)])
}
unsafe fn on_msg(name: &[u8], msg: u64) -> u64 {
    event(name, mk_decoder(Decoder::Succeed(msg)), 0)
}
// `e.target.value` / `e.target.checked` decoders (as elm's targetValue/Checked).
unsafe fn target_field(field: &[u8], leaf: Decoder) -> u64 {
    let inner = mk_decoder(field_decoder(jbytes(field), mk_decoder(leaf)));
    mk_decoder(field_decoder(jbytes(b"target"), inner))
}
unsafe extern "C" fn events_on2(name: u64, decoder: u64) -> u64 {
    ctor(b"AEvent\0".as_ptr(), AI_EVENT, vec![name, decoder, mk_int(0)])
}
unsafe extern "C" fn events_stop_on2(name: u64, decoder: u64) -> u64 {
    ctor(b"AEvent\0".as_ptr(), AI_EVENT, vec![name, decoder, mk_int(1)])
}
unsafe extern "C" fn events_prevent_on2(name: u64, decoder: u64) -> u64 {
    ctor(b"AEvent\0".as_ptr(), AI_EVENT, vec![name, decoder, mk_int(2)])
}
unsafe extern "C" fn events_custom2(name: u64, decoder: u64) -> u64 {
    ctor(b"AEvent\0".as_ptr(), AI_EVENT, vec![name, decoder, mk_int(3)])
}
unsafe extern "C" fn events_on_click1(msg: u64) -> u64 { on_msg(b"click", msg) }
unsafe extern "C" fn events_on_dblclick1(msg: u64) -> u64 { on_msg(b"dblclick", msg) }
unsafe extern "C" fn events_on_mousedown1(msg: u64) -> u64 { on_msg(b"mousedown", msg) }
unsafe extern "C" fn events_on_mouseup1(msg: u64) -> u64 { on_msg(b"mouseup", msg) }
unsafe extern "C" fn events_on_mouseenter1(msg: u64) -> u64 { on_msg(b"mouseenter", msg) }
unsafe extern "C" fn events_on_mouseleave1(msg: u64) -> u64 { on_msg(b"mouseleave", msg) }
unsafe extern "C" fn events_on_mouseover1(msg: u64) -> u64 { on_msg(b"mouseover", msg) }
unsafe extern "C" fn events_on_mouseout1(msg: u64) -> u64 { on_msg(b"mouseout", msg) }
unsafe extern "C" fn events_on_blur1(msg: u64) -> u64 { on_msg(b"blur", msg) }
unsafe extern "C" fn events_on_focus1(msg: u64) -> u64 { on_msg(b"focus", msg) }
unsafe extern "C" fn events_on_submit1(msg: u64) -> u64 {
    // elm/html: `onSubmit msg = preventDefaultOn "submit" (Decode.map
    // alwaysPreventDefault (Decode.succeed msg))` where `alwaysPreventDefault m
    // = ( m, True )`. The handler is MayPreventDefault (opts 2), whose decoder
    // must yield the `( msg, Bool )` tuple — Test.Html destructures it as one.
    event(b"submit", mk_decoder(Decoder::Succeed(pair(msg, rt_bool(true)))), 2)
}
unsafe extern "C" fn events_on_input1(to_msg: u64) -> u64 {
    event(b"input", mk_decoder(Decoder::Map(to_msg, target_field(b"value", Decoder::Str))), 0)
}
unsafe extern "C" fn events_on_check1(to_msg: u64) -> u64 {
    event(b"change", mk_decoder(Decoder::Map(to_msg, target_field(b"checked", Decoder::Bool))), 0)
}

// `VirtualDom.on name handler` — handler is the `Handler` union (Normal /
// MayStopPropagation / MayPreventDefault / Custom, each wrapping a decoder).
// Match by constructor NAME rather than index so this is independent of the
// tag-assignment scheme. The opts tag mirrors `event`'s encoding.
unsafe extern "C" fn vdom_on2(name: u64, handler: u64) -> u64 {
    let (tag, dec) = match deref(handler) {
        Value::Ctor { name: cn, arg0, .. } => {
            let opts = match cname(*cn) {
                "MayStopPropagation" => 1,
                "MayPreventDefault" => 2,
                "Custom" => 3,
                _ => 0, // Normal
            };
            (opts, *arg0)
        }
        _ => (0, handler),
    };
    ctor(b"AEvent\0".as_ptr(), AI_EVENT, vec![name, dec, mk_int(tag)])
}

// `Html.Lazy.lazy*` / `VirtualDom.lazy*` — force eagerly. Laziness is purely a
// render-cache optimization; the value is the forced node, and Test.Html (the
// only consumer of native vdom) forces lazies before reflecting anyway.
macro_rules! vdom_lazy {
    ($fname:ident, $($arg:ident),+) => {
        unsafe extern "C" fn $fname(f: u64, $($arg: u64),+) -> u64 {
            let mut r = f;
            $( r = ap1(r, $arg); )+
            r
        }
    };
}
vdom_lazy!(vdom_lazy2, a);
vdom_lazy!(vdom_lazy3, a, b);
vdom_lazy!(vdom_lazy4, a, b, c);
vdom_lazy!(vdom_lazy5, a, b, c, d);
vdom_lazy!(vdom_lazy6, a, b, c, d, e);
vdom_lazy!(vdom_lazy7, a, b, c, d, e, g);
vdom_lazy!(vdom_lazy8, a, b, c, d, e, g, h);
vdom_lazy!(vdom_lazy9, a, b, c, d, e, g, h, i);

// --- elm/http: structural twins of runtime.js's `$Http$*`. Native programs
// never perform requests (tests only construct and inspect these values), so
// the kernels build the same shapes the JS runtime does: headers and bodies are
// records, an Expect is a record carrying `toMsg` (the handler closure is never
// invoked natively — a unit placeholder), and `request` wraps its config in a
// `CmdHttp` constructor.
unsafe extern "C" fn http_header2(name: u64, value: u64) -> u64 {
    let rec = rt_record_new(2);
    rt_record_set(rec, 0, b"name\0".as_ptr(), name);
    rt_record_set(rec, 1, b"value\0".as_ptr(), value);
    rec
}
unsafe fn http_body(content_type: u64, content: u64) -> u64 {
    let rec = rt_record_new(2);
    rt_record_set(rec, 0, b"contentType\0".as_ptr(), content_type);
    rt_record_set(rec, 1, b"content\0".as_ptr(), content);
    rec
}
unsafe extern "C" fn http_empty_body0() -> u64 {
    // JS uses nulls; the JSON null is the equality-comparable native twin.
    let null = alloc(Value::Json(JsonValue::Null));
    http_body(null, null)
}
unsafe extern "C" fn http_string_body2(content_type: u64, content: u64) -> u64 {
    http_body(content_type, content)
}
unsafe extern "C" fn http_json_body1(value: u64) -> u64 {
    http_body(
        mkstr_copy(b"application/json"),
        encode_encode(mk_int(0), value),
    )
}
// Expect kinds — how a response becomes the `Result Error a` handed to `toMsg`.
const EXPECT_STRING: i64 = 0;
const EXPECT_JSON: i64 = 1; // `arg` is the decoder
const EXPECT_WHATEVER: i64 = 2;
const EXPECT_STRING_RESPONSE: i64 = 3; // `arg` is `Response -> Result x a`
const EXPECT_BYTES_RESPONSE: i64 = 4; // `arg` is `Response -> Result x a`

/// An Expect retains its `toMsg`, kind, and kind-specific `arg` (decoder or
/// resolver) so the browser HTTP loop can build the right `Result` from a
/// response. `handle` stays a unit placeholder (the JS twin's field).
unsafe fn http_expect(to_msg: u64, kind: i64, arg: u64) -> u64 {
    let rec = rt_record_new(4);
    rt_record_set(rec, 0, b"toMsg\0".as_ptr(), to_msg);
    rt_record_set(rec, 1, b"handle\0".as_ptr(), unit());
    rt_record_set(rec, 2, b"kind\0".as_ptr(), mk_int(kind));
    rt_record_set(rec, 3, b"arg\0".as_ptr(), arg);
    rec
}
unsafe extern "C" fn http_expect_string1(to_msg: u64) -> u64 {
    http_expect(to_msg, EXPECT_STRING, unit())
}
unsafe extern "C" fn http_expect_whatever1(to_msg: u64) -> u64 {
    http_expect(to_msg, EXPECT_WHATEVER, unit())
}
unsafe extern "C" fn http_expect_json2(to_msg: u64, decoder: u64) -> u64 {
    http_expect(to_msg, EXPECT_JSON, decoder)
}
unsafe extern "C" fn http_expect_string_response2(to_msg: u64, to_result: u64) -> u64 {
    http_expect(to_msg, EXPECT_STRING_RESPONSE, to_result)
}
unsafe extern "C" fn http_expect_bytes_response2(to_msg: u64, to_result: u64) -> u64 {
    http_expect(to_msg, EXPECT_BYTES_RESPONSE, to_result)
}
// get/post/request/riskyRequest are real Elm in the bundled Http module now
// (they build `command (Request ...)` leaves dispatched by the manager), so the
// old native `CmdHttp`-wrapping stubs are gone.
unsafe extern "C" fn http_string_resolver1(to_result: u64) -> u64 {
    let rec = rt_record_new(1);
    rt_record_set(rec, 0, b"toResult\0".as_ptr(), to_result);
    rec
}
// Remaining body/part builders + expectBytes. Like the others, these only build
// structural values (native never performs the request), so the shapes just need
// to be valid — bodies reuse `http_body`, parts are simple records.
unsafe extern "C" fn http_bytes_body2(mime: u64, bytes: u64) -> u64 {
    http_body(mime, bytes)
}
unsafe extern "C" fn http_file_body1(file: u64) -> u64 {
    http_body(mkstr_copy(b"application/octet-stream"), file)
}
unsafe extern "C" fn http_multipart_body1(parts: u64) -> u64 {
    http_body(mkstr_copy(b"multipart"), parts)
}
unsafe extern "C" fn http_string_part2(name: u64, value: u64) -> u64 {
    http_header2(name, value)
}
unsafe extern "C" fn http_file_part2(name: u64, file: u64) -> u64 {
    http_header2(name, file)
}
unsafe extern "C" fn http_bytes_part3(name: u64, _mime: u64, bytes: u64) -> u64 {
    http_header2(name, bytes)
}
unsafe extern "C" fn http_expect_bytes2(to_msg: u64, decoder: u64) -> u64 {
    http_expect(to_msg, EXPECT_JSON, decoder)
}
// mapExpect f expect (source cmdMap): native never delivers an HTTP response, so
// the tagger inside the Expect is never invoked — return the Expect unchanged.
unsafe extern "C" fn http_map_expect2(_f: u64, expect: u64) -> u64 {
    expect
}
// `Http.task` / `Elm.Kernel.Http.toTask` — native has no HTTP client, so both
// are tasks that never complete (deliver nothing). The effect DISPATCH through
// the manager is real; only the I/O is unsupported, as it was before Http became
// a real effect module.
unsafe fn http_never() -> u64 {
    ctor(b"HttpNever\0".as_ptr(), TT_HTTP_NEVER, Vec::new())
}
unsafe extern "C" fn http_task1(_config: u64) -> u64 {
    http_never()
}
unsafe extern "C" fn http_to_task3(_router: u64, _send: u64, _req: u64) -> u64 {
    http_never()
}

// --- Browser.Dom: headless stand-ins (no DOM natively). The JS runtime's
// equivalents also run without a document and yield failing/zeroed tasks;
// these are opaque Task values that tests construct but never perform.
unsafe extern "C" fn dom_get_element1(id: u64) -> u64 {
    ctor1(b"TaskDom\0".as_ptr(), 0, id)
}
unsafe extern "C" fn dom_set_viewport_of3(id: u64, _x: u64, _y: u64) -> u64 {
    ctor1(b"TaskDom\0".as_ptr(), 0, id)
}

// --- elm-explorations/webgl (Elm.Kernel.WebGL): headless stand-ins mirroring
// runtime.js — real rendering needs a GPU/DOM `gl` context. The nodes carry
// their inputs as plain data so structural equality behaves predictably;
// `enable*` settings/options all yield unit.
unsafe extern "C" fn webgl_entity5(settings: u64, vert: u64, frag: u64, mesh: u64, uniforms: u64) -> u64 {
    ctor(b"Entity\0".as_ptr(), 0, vec![settings, vert, frag, mesh, uniforms])
}
unsafe extern "C" fn webgl_to_html3(options: u64, attributes: u64, entities: u64) -> u64 {
    ctor(b"WebGLScene\0".as_ptr(), 0, vec![options, attributes, entities])
}
unsafe extern "C" fn webgl_enable2(_ctx: u64, _setting: u64) -> u64 {
    unit()
}
// Texture.load can never succeed headlessly (mirrors the JS stand-in, which
// fails the task); size reads the (never-constructible) texture's dimensions.
unsafe extern "C" fn texture_load6(_mag: u64, _min: u64, _hw: u64, _vw: u64, _fy: u64, _url: u64) -> u64 {
    task_fail(unit())
}
unsafe extern "C" fn texture_size1(texture: u64) -> u64 {
    pair(
        rt_access(texture, b"width\0".as_ptr()),
        rt_access(texture, b"height\0".as_ptr()),
    )
}

// --- elm-explorations/linear-algebra (Elm.Kernel.MJS): pure vector/matrix
// math, ported verbatim from the JS kernel (same formulas, same argument
// order, same edge cases — e.g. `1/0 = inf` in normalize/direction and the
// exact `det == 0` check in `inverse`). Vectors and matrices are
// `Value::Floats` of length 2/3/4/16, the native twin of the JS
// Float64Array; matrices are column-major like the JS kernel.

/// Deref a linear-algebra value's float storage (borrowed; values are never
/// freed, so 'a is sound — same model as `str_slice`).
unsafe fn floats<'a>(w: u64) -> &'a [f64] {
    match deref(w) {
        Value::Floats(v) => v,
        _ => crash!("expected a linear-algebra vector or matrix"),
    }
}

unsafe fn mk_floats(v: Vec<f64>) -> u64 {
    alloc(Value::Floats(v))
}

/// Elementwise combine two equal-length vectors.
fn vzip(a: &[f64], b: &[f64], f: impl Fn(f64, f64) -> f64) -> Vec<f64> {
    a.iter().zip(b).map(|(&x, &y)| f(x, y)).collect()
}
fn vsub(a: &[f64], b: &[f64]) -> Vec<f64> {
    vzip(a, b, |x, y| x - y)
}
fn vdot(a: &[f64], b: &[f64]) -> f64 {
    a.iter()
        .zip(b)
        .map(|(&x, &y)| x * y)
        .reduce(|acc, p| acc + p)
        .unwrap()
}

/// One `getX/Y/Z/W` accessor: read component `$idx` of a vector as a float.
macro_rules! accessor {
    ($name:ident, $idx:literal) => {
        unsafe extern "C" fn $name(a: u64) -> u64 {
            rt_float(floats(a)[$idx])
        }
    };
}

// Vector2

unsafe extern "C" fn mjs_v2_2(x: u64, y: u64) -> u64 {
    mk_floats(vec![num(x), num(y)])
}
accessor!(mjs_v2_get_x1, 0);
accessor!(mjs_v2_get_y1, 1);
unsafe extern "C" fn mjs_v2_set_x2(x: u64, a: u64) -> u64 {
    let a = floats(a);
    mk_floats(vec![num(x), a[1]])
}
unsafe extern "C" fn mjs_v2_set_y2(y: u64, a: u64) -> u64 {
    let a = floats(a);
    mk_floats(vec![a[0], num(y)])
}
unsafe extern "C" fn mjs_v2_to_record1(a: u64) -> u64 {
    let a = floats(a);
    let rec = rt_record_new(2);
    rt_record_set(rec, 0, b"x\0".as_ptr(), rt_float(a[0]));
    rt_record_set(rec, 1, b"y\0".as_ptr(), rt_float(a[1]));
    rec
}
unsafe extern "C" fn mjs_v2_from_record1(r: u64) -> u64 {
    mk_floats(vec![
        num(rt_access(r, b"x\0".as_ptr())),
        num(rt_access(r, b"y\0".as_ptr())),
    ])
}
unsafe extern "C" fn mjs_v2_add2(a: u64, b: u64) -> u64 {
    mk_floats(vzip(floats(a), floats(b), |x, y| x + y))
}
unsafe extern "C" fn mjs_v2_sub2(a: u64, b: u64) -> u64 {
    mk_floats(vsub(floats(a), floats(b)))
}
unsafe extern "C" fn mjs_v2_negate1(a: u64) -> u64 {
    mk_floats(floats(a).iter().map(|x| -x).collect())
}
fn v2_length(a: &[f64]) -> f64 {
    (a[0] * a[0] + a[1] * a[1]).sqrt()
}
unsafe extern "C" fn mjs_v2_direction2(a: u64, b: u64) -> u64 {
    let (a, b) = (floats(a), floats(b));
    let r = [a[0] - b[0], a[1] - b[1]];
    let im = 1.0 / v2_length(&r);
    mk_floats(vec![r[0] * im, r[1] * im])
}
unsafe extern "C" fn mjs_v2_length1(a: u64) -> u64 {
    rt_float(v2_length(floats(a)))
}
unsafe extern "C" fn mjs_v2_length_squared1(a: u64) -> u64 {
    let a = floats(a);
    rt_float(a[0] * a[0] + a[1] * a[1])
}
unsafe extern "C" fn mjs_v2_distance2(a: u64, b: u64) -> u64 {
    let (a, b) = (floats(a), floats(b));
    let dx = a[0] - b[0];
    let dy = a[1] - b[1];
    rt_float((dx * dx + dy * dy).sqrt())
}
unsafe extern "C" fn mjs_v2_distance_squared2(a: u64, b: u64) -> u64 {
    let (a, b) = (floats(a), floats(b));
    let dx = a[0] - b[0];
    let dy = a[1] - b[1];
    rt_float(dx * dx + dy * dy)
}
unsafe extern "C" fn mjs_v2_normalize1(a: u64) -> u64 {
    let a = floats(a);
    let im = 1.0 / v2_length(a);
    mk_floats(vec![a[0] * im, a[1] * im])
}
unsafe extern "C" fn mjs_v2_scale2(k: u64, a: u64) -> u64 {
    let k = num(k);
    mk_floats(floats(a).iter().map(|x| x * k).collect())
}
unsafe extern "C" fn mjs_v2_dot2(a: u64, b: u64) -> u64 {
    rt_float(vdot(floats(a), floats(b)))
}

// Vector3

unsafe extern "C" fn mjs_v3_3(x: u64, y: u64, z: u64) -> u64 {
    mk_floats(vec![num(x), num(y), num(z)])
}
accessor!(mjs_v3_get_x1, 0);
accessor!(mjs_v3_get_y1, 1);
accessor!(mjs_v3_get_z1, 2);
unsafe extern "C" fn mjs_v3_set_x2(x: u64, a: u64) -> u64 {
    let a = floats(a);
    mk_floats(vec![num(x), a[1], a[2]])
}
unsafe extern "C" fn mjs_v3_set_y2(y: u64, a: u64) -> u64 {
    let a = floats(a);
    mk_floats(vec![a[0], num(y), a[2]])
}
unsafe extern "C" fn mjs_v3_set_z2(z: u64, a: u64) -> u64 {
    let a = floats(a);
    mk_floats(vec![a[0], a[1], num(z)])
}
unsafe extern "C" fn mjs_v3_to_record1(a: u64) -> u64 {
    let a = floats(a);
    let rec = rt_record_new(3);
    rt_record_set(rec, 0, b"x\0".as_ptr(), rt_float(a[0]));
    rt_record_set(rec, 1, b"y\0".as_ptr(), rt_float(a[1]));
    rt_record_set(rec, 2, b"z\0".as_ptr(), rt_float(a[2]));
    rec
}
unsafe extern "C" fn mjs_v3_from_record1(r: u64) -> u64 {
    mk_floats(vec![
        num(rt_access(r, b"x\0".as_ptr())),
        num(rt_access(r, b"y\0".as_ptr())),
        num(rt_access(r, b"z\0".as_ptr())),
    ])
}
unsafe extern "C" fn mjs_v3_add2(a: u64, b: u64) -> u64 {
    mk_floats(vzip(floats(a), floats(b), |x, y| x + y))
}
fn v3_sub(a: &[f64], b: &[f64]) -> [f64; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}
unsafe extern "C" fn mjs_v3_sub2(a: u64, b: u64) -> u64 {
    mk_floats(v3_sub(floats(a), floats(b)).to_vec())
}
unsafe extern "C" fn mjs_v3_negate1(a: u64) -> u64 {
    mk_floats(floats(a).iter().map(|x| -x).collect())
}
fn v3_length(a: &[f64]) -> f64 {
    (a[0] * a[0] + a[1] * a[1] + a[2] * a[2]).sqrt()
}
fn v3_normalize(a: &[f64]) -> [f64; 3] {
    let im = 1.0 / v3_length(a);
    [a[0] * im, a[1] * im, a[2] * im]
}
fn v3_direction(a: &[f64], b: &[f64]) -> [f64; 3] {
    v3_normalize(&v3_sub(a, b))
}
unsafe extern "C" fn mjs_v3_direction2(a: u64, b: u64) -> u64 {
    mk_floats(v3_direction(floats(a), floats(b)).to_vec())
}
unsafe extern "C" fn mjs_v3_length1(a: u64) -> u64 {
    rt_float(v3_length(floats(a)))
}
unsafe extern "C" fn mjs_v3_length_squared1(a: u64) -> u64 {
    let a = floats(a);
    rt_float(a[0] * a[0] + a[1] * a[1] + a[2] * a[2])
}
unsafe extern "C" fn mjs_v3_distance2(a: u64, b: u64) -> u64 {
    let (a, b) = (floats(a), floats(b));
    let dx = a[0] - b[0];
    let dy = a[1] - b[1];
    let dz = a[2] - b[2];
    rt_float((dx * dx + dy * dy + dz * dz).sqrt())
}
unsafe extern "C" fn mjs_v3_distance_squared2(a: u64, b: u64) -> u64 {
    let (a, b) = (floats(a), floats(b));
    let dx = a[0] - b[0];
    let dy = a[1] - b[1];
    let dz = a[2] - b[2];
    rt_float(dx * dx + dy * dy + dz * dz)
}
unsafe extern "C" fn mjs_v3_normalize1(a: u64) -> u64 {
    mk_floats(v3_normalize(floats(a)).to_vec())
}
unsafe extern "C" fn mjs_v3_scale2(k: u64, a: u64) -> u64 {
    let k = num(k);
    mk_floats(floats(a).iter().map(|x| x * k).collect())
}
fn v3_dot(a: &[f64], b: &[f64]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
unsafe extern "C" fn mjs_v3_dot2(a: u64, b: u64) -> u64 {
    rt_float(v3_dot(floats(a), floats(b)))
}
fn v3_cross(a: &[f64], b: &[f64]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}
unsafe extern "C" fn mjs_v3_cross2(a: u64, b: u64) -> u64 {
    mk_floats(v3_cross(floats(a), floats(b)).to_vec())
}
unsafe extern "C" fn mjs_v3_mul4x4_2(m: u64, v: u64) -> u64 {
    let (m, v) = (floats(m), floats(v));
    let w = v3_dot(v, &[m[3], m[7], m[11]]) + m[15];
    mk_floats(vec![
        (v3_dot(v, &[m[0], m[4], m[8]]) + m[12]) / w,
        (v3_dot(v, &[m[1], m[5], m[9]]) + m[13]) / w,
        (v3_dot(v, &[m[2], m[6], m[10]]) + m[14]) / w,
    ])
}

// Vector4

unsafe extern "C" fn mjs_v4_4(x: u64, y: u64, z: u64, w: u64) -> u64 {
    mk_floats(vec![num(x), num(y), num(z), num(w)])
}
accessor!(mjs_v4_get_x1, 0);
accessor!(mjs_v4_get_y1, 1);
accessor!(mjs_v4_get_z1, 2);
accessor!(mjs_v4_get_w1, 3);
unsafe extern "C" fn mjs_v4_set_x2(x: u64, a: u64) -> u64 {
    let a = floats(a);
    mk_floats(vec![num(x), a[1], a[2], a[3]])
}
unsafe extern "C" fn mjs_v4_set_y2(y: u64, a: u64) -> u64 {
    let a = floats(a);
    mk_floats(vec![a[0], num(y), a[2], a[3]])
}
unsafe extern "C" fn mjs_v4_set_z2(z: u64, a: u64) -> u64 {
    let a = floats(a);
    mk_floats(vec![a[0], a[1], num(z), a[3]])
}
unsafe extern "C" fn mjs_v4_set_w2(w: u64, a: u64) -> u64 {
    let a = floats(a);
    mk_floats(vec![a[0], a[1], a[2], num(w)])
}
unsafe extern "C" fn mjs_v4_to_record1(a: u64) -> u64 {
    // Fields in alphabetical order: w, x, y, z.
    let a = floats(a);
    let rec = rt_record_new(4);
    rt_record_set(rec, 0, b"w\0".as_ptr(), rt_float(a[3]));
    rt_record_set(rec, 1, b"x\0".as_ptr(), rt_float(a[0]));
    rt_record_set(rec, 2, b"y\0".as_ptr(), rt_float(a[1]));
    rt_record_set(rec, 3, b"z\0".as_ptr(), rt_float(a[2]));
    rec
}
unsafe extern "C" fn mjs_v4_from_record1(r: u64) -> u64 {
    mk_floats(vec![
        num(rt_access(r, b"x\0".as_ptr())),
        num(rt_access(r, b"y\0".as_ptr())),
        num(rt_access(r, b"z\0".as_ptr())),
        num(rt_access(r, b"w\0".as_ptr())),
    ])
}
unsafe extern "C" fn mjs_v4_add2(a: u64, b: u64) -> u64 {
    mk_floats(vzip(floats(a), floats(b), |x, y| x + y))
}
unsafe extern "C" fn mjs_v4_sub2(a: u64, b: u64) -> u64 {
    mk_floats(vsub(floats(a), floats(b)))
}
unsafe extern "C" fn mjs_v4_negate1(a: u64) -> u64 {
    mk_floats(floats(a).iter().map(|x| -x).collect())
}
fn v4_length(a: &[f64]) -> f64 {
    (a[0] * a[0] + a[1] * a[1] + a[2] * a[2] + a[3] * a[3]).sqrt()
}
unsafe extern "C" fn mjs_v4_direction2(a: u64, b: u64) -> u64 {
    let (a, b) = (floats(a), floats(b));
    let r = [a[0] - b[0], a[1] - b[1], a[2] - b[2], a[3] - b[3]];
    let im = 1.0 / v4_length(&r);
    mk_floats(vec![r[0] * im, r[1] * im, r[2] * im, r[3] * im])
}
unsafe extern "C" fn mjs_v4_length1(a: u64) -> u64 {
    rt_float(v4_length(floats(a)))
}
unsafe extern "C" fn mjs_v4_length_squared1(a: u64) -> u64 {
    let a = floats(a);
    rt_float(a[0] * a[0] + a[1] * a[1] + a[2] * a[2] + a[3] * a[3])
}
unsafe extern "C" fn mjs_v4_distance2(a: u64, b: u64) -> u64 {
    let (a, b) = (floats(a), floats(b));
    let dx = a[0] - b[0];
    let dy = a[1] - b[1];
    let dz = a[2] - b[2];
    let dw = a[3] - b[3];
    rt_float((dx * dx + dy * dy + dz * dz + dw * dw).sqrt())
}
unsafe extern "C" fn mjs_v4_distance_squared2(a: u64, b: u64) -> u64 {
    let (a, b) = (floats(a), floats(b));
    let dx = a[0] - b[0];
    let dy = a[1] - b[1];
    let dz = a[2] - b[2];
    let dw = a[3] - b[3];
    rt_float(dx * dx + dy * dy + dz * dz + dw * dw)
}
unsafe extern "C" fn mjs_v4_normalize1(a: u64) -> u64 {
    let a = floats(a);
    let im = 1.0 / v4_length(a);
    mk_floats(vec![a[0] * im, a[1] * im, a[2] * im, a[3] * im])
}
unsafe extern "C" fn mjs_v4_scale2(k: u64, a: u64) -> u64 {
    let k = num(k);
    mk_floats(floats(a).iter().map(|x| x * k).collect())
}
unsafe extern "C" fn mjs_v4_dot2(a: u64, b: u64) -> u64 {
    rt_float(vdot(floats(a), floats(b)))
}

// Matrix4 (column-major, like the JS kernel: m[1] is row 2 / column 1).

unsafe extern "C" fn mjs_m4x4_from_record1(r: u64) -> u64 {
    mk_floats(vec![
        num(rt_access(r, b"m11\0".as_ptr())),
        num(rt_access(r, b"m21\0".as_ptr())),
        num(rt_access(r, b"m31\0".as_ptr())),
        num(rt_access(r, b"m41\0".as_ptr())),
        num(rt_access(r, b"m12\0".as_ptr())),
        num(rt_access(r, b"m22\0".as_ptr())),
        num(rt_access(r, b"m32\0".as_ptr())),
        num(rt_access(r, b"m42\0".as_ptr())),
        num(rt_access(r, b"m13\0".as_ptr())),
        num(rt_access(r, b"m23\0".as_ptr())),
        num(rt_access(r, b"m33\0".as_ptr())),
        num(rt_access(r, b"m43\0".as_ptr())),
        num(rt_access(r, b"m14\0".as_ptr())),
        num(rt_access(r, b"m24\0".as_ptr())),
        num(rt_access(r, b"m34\0".as_ptr())),
        num(rt_access(r, b"m44\0".as_ptr())),
    ])
}
unsafe extern "C" fn mjs_m4x4_to_record1(m: u64) -> u64 {
    // Fields in alphabetical order (m11, m12, ..., m44); field mIJ (row I,
    // column J) reads the column-major slot m[(J-1)*4 + (I-1)].
    let m = floats(m);
    let rec = rt_record_new(16);
    rt_record_set(rec, 0, b"m11\0".as_ptr(), rt_float(m[0]));
    rt_record_set(rec, 1, b"m12\0".as_ptr(), rt_float(m[4]));
    rt_record_set(rec, 2, b"m13\0".as_ptr(), rt_float(m[8]));
    rt_record_set(rec, 3, b"m14\0".as_ptr(), rt_float(m[12]));
    rt_record_set(rec, 4, b"m21\0".as_ptr(), rt_float(m[1]));
    rt_record_set(rec, 5, b"m22\0".as_ptr(), rt_float(m[5]));
    rt_record_set(rec, 6, b"m23\0".as_ptr(), rt_float(m[9]));
    rt_record_set(rec, 7, b"m24\0".as_ptr(), rt_float(m[13]));
    rt_record_set(rec, 8, b"m31\0".as_ptr(), rt_float(m[2]));
    rt_record_set(rec, 9, b"m32\0".as_ptr(), rt_float(m[6]));
    rt_record_set(rec, 10, b"m33\0".as_ptr(), rt_float(m[10]));
    rt_record_set(rec, 11, b"m34\0".as_ptr(), rt_float(m[14]));
    rt_record_set(rec, 12, b"m41\0".as_ptr(), rt_float(m[3]));
    rt_record_set(rec, 13, b"m42\0".as_ptr(), rt_float(m[7]));
    rt_record_set(rec, 14, b"m43\0".as_ptr(), rt_float(m[11]));
    rt_record_set(rec, 15, b"m44\0".as_ptr(), rt_float(m[15]));
    rec
}
unsafe extern "C" fn mjs_m4x4_inverse1(mw: u64) -> u64 {
    let m = floats(mw);
    let mut r = [0.0f64; 16];

    r[0] = m[5] * m[10] * m[15] - m[5] * m[11] * m[14] - m[9] * m[6] * m[15]
        + m[9] * m[7] * m[14] + m[13] * m[6] * m[11] - m[13] * m[7] * m[10];
    r[4] = -m[4] * m[10] * m[15] + m[4] * m[11] * m[14] + m[8] * m[6] * m[15]
        - m[8] * m[7] * m[14] - m[12] * m[6] * m[11] + m[12] * m[7] * m[10];
    r[8] = m[4] * m[9] * m[15] - m[4] * m[11] * m[13] - m[8] * m[5] * m[15]
        + m[8] * m[7] * m[13] + m[12] * m[5] * m[11] - m[12] * m[7] * m[9];
    r[12] = -m[4] * m[9] * m[14] + m[4] * m[10] * m[13] + m[8] * m[5] * m[14]
        - m[8] * m[6] * m[13] - m[12] * m[5] * m[10] + m[12] * m[6] * m[9];
    r[1] = -m[1] * m[10] * m[15] + m[1] * m[11] * m[14] + m[9] * m[2] * m[15]
        - m[9] * m[3] * m[14] - m[13] * m[2] * m[11] + m[13] * m[3] * m[10];
    r[5] = m[0] * m[10] * m[15] - m[0] * m[11] * m[14] - m[8] * m[2] * m[15]
        + m[8] * m[3] * m[14] + m[12] * m[2] * m[11] - m[12] * m[3] * m[10];
    r[9] = -m[0] * m[9] * m[15] + m[0] * m[11] * m[13] + m[8] * m[1] * m[15]
        - m[8] * m[3] * m[13] - m[12] * m[1] * m[11] + m[12] * m[3] * m[9];
    r[13] = m[0] * m[9] * m[14] - m[0] * m[10] * m[13] - m[8] * m[1] * m[14]
        + m[8] * m[2] * m[13] + m[12] * m[1] * m[10] - m[12] * m[2] * m[9];
    r[2] = m[1] * m[6] * m[15] - m[1] * m[7] * m[14] - m[5] * m[2] * m[15]
        + m[5] * m[3] * m[14] + m[13] * m[2] * m[7] - m[13] * m[3] * m[6];
    r[6] = -m[0] * m[6] * m[15] + m[0] * m[7] * m[14] + m[4] * m[2] * m[15]
        - m[4] * m[3] * m[14] - m[12] * m[2] * m[7] + m[12] * m[3] * m[6];
    r[10] = m[0] * m[5] * m[15] - m[0] * m[7] * m[13] - m[4] * m[1] * m[15]
        + m[4] * m[3] * m[13] + m[12] * m[1] * m[7] - m[12] * m[3] * m[5];
    r[14] = -m[0] * m[5] * m[14] + m[0] * m[6] * m[13] + m[4] * m[1] * m[14]
        - m[4] * m[2] * m[13] - m[12] * m[1] * m[6] + m[12] * m[2] * m[5];
    r[3] = -m[1] * m[6] * m[11] + m[1] * m[7] * m[10] + m[5] * m[2] * m[11]
        - m[5] * m[3] * m[10] - m[9] * m[2] * m[7] + m[9] * m[3] * m[6];
    r[7] = m[0] * m[6] * m[11] - m[0] * m[7] * m[10] - m[4] * m[2] * m[11]
        + m[4] * m[3] * m[10] + m[8] * m[2] * m[7] - m[8] * m[3] * m[6];
    r[11] = -m[0] * m[5] * m[11] + m[0] * m[7] * m[9] + m[4] * m[1] * m[11]
        - m[4] * m[3] * m[9] - m[8] * m[1] * m[7] + m[8] * m[3] * m[5];
    r[15] = m[0] * m[5] * m[10] - m[0] * m[6] * m[9] - m[4] * m[1] * m[10]
        + m[4] * m[2] * m[9] + m[8] * m[1] * m[6] - m[8] * m[2] * m[5];

    let mut det = m[0] * r[0] + m[1] * r[4] + m[2] * r[8] + m[3] * r[12];

    if det == 0.0 {
        return nothing();
    }

    det = 1.0 / det;

    for x in r.iter_mut() {
        *x *= det;
    }

    just(mk_floats(r.to_vec()))
}
fn m4_transpose(m: &[f64]) -> [f64; 16] {
    [
        m[0], m[4], m[8], m[12],
        m[1], m[5], m[9], m[13],
        m[2], m[6], m[10], m[14],
        m[3], m[7], m[11], m[15],
    ]
}
unsafe extern "C" fn mjs_m4x4_inverse_orthonormal1(mw: u64) -> u64 {
    let m = floats(mw);
    let mut r = m4_transpose(m);
    let t = [m[12], m[13], m[14]];
    r[3] = 0.0;
    r[7] = 0.0;
    r[11] = 0.0;
    r[12] = -v3_dot(&[r[0], r[4], r[8]], &t);
    r[13] = -v3_dot(&[r[1], r[5], r[9]], &t);
    r[14] = -v3_dot(&[r[2], r[6], r[10]], &t);
    mk_floats(r.to_vec())
}
fn m4_make_frustum(left: f64, right: f64, bottom: f64, top: f64, znear: f64, zfar: f64) -> Vec<f64> {
    vec![
        2.0 * znear / (right - left),
        0.0,
        0.0,
        0.0,
        0.0,
        2.0 * znear / (top - bottom),
        0.0,
        0.0,
        (right + left) / (right - left),
        (top + bottom) / (top - bottom),
        -(zfar + znear) / (zfar - znear),
        -1.0,
        0.0,
        0.0,
        -2.0 * zfar * znear / (zfar - znear),
        0.0,
    ]
}
unsafe extern "C" fn mjs_m4x4_make_frustum6(
    left: u64,
    right: u64,
    bottom: u64,
    top: u64,
    znear: u64,
    zfar: u64,
) -> u64 {
    mk_floats(m4_make_frustum(
        num(left),
        num(right),
        num(bottom),
        num(top),
        num(znear),
        num(zfar),
    ))
}
unsafe extern "C" fn mjs_m4x4_make_perspective4(fovy: u64, aspect: u64, znear: u64, zfar: u64) -> u64 {
    let (fovy, aspect, znear, zfar) = (num(fovy), num(aspect), num(znear), num(zfar));
    let ymax = znear * js_tan(fovy * std::f64::consts::PI / 360.0);
    let ymin = -ymax;
    let xmin = ymin * aspect;
    let xmax = ymax * aspect;
    mk_floats(m4_make_frustum(xmin, xmax, ymin, ymax, znear, zfar))
}
fn m4_make_ortho(left: f64, right: f64, bottom: f64, top: f64, znear: f64, zfar: f64) -> Vec<f64> {
    vec![
        2.0 / (right - left),
        0.0,
        0.0,
        0.0,
        0.0,
        2.0 / (top - bottom),
        0.0,
        0.0,
        0.0,
        0.0,
        -2.0 / (zfar - znear),
        0.0,
        -(right + left) / (right - left),
        -(top + bottom) / (top - bottom),
        -(zfar + znear) / (zfar - znear),
        1.0,
    ]
}
unsafe extern "C" fn mjs_m4x4_make_ortho6(
    left: u64,
    right: u64,
    bottom: u64,
    top: u64,
    znear: u64,
    zfar: u64,
) -> u64 {
    mk_floats(m4_make_ortho(
        num(left),
        num(right),
        num(bottom),
        num(top),
        num(znear),
        num(zfar),
    ))
}
unsafe extern "C" fn mjs_m4x4_make_ortho2d4(left: u64, right: u64, bottom: u64, top: u64) -> u64 {
    mk_floats(m4_make_ortho(num(left), num(right), num(bottom), num(top), -1.0, 1.0))
}
fn m4_mul(a: &[f64], b: &[f64]) -> Vec<f64> {
    let a11 = a[0];
    let a21 = a[1];
    let a31 = a[2];
    let a41 = a[3];
    let a12 = a[4];
    let a22 = a[5];
    let a32 = a[6];
    let a42 = a[7];
    let a13 = a[8];
    let a23 = a[9];
    let a33 = a[10];
    let a43 = a[11];
    let a14 = a[12];
    let a24 = a[13];
    let a34 = a[14];
    let a44 = a[15];
    let b11 = b[0];
    let b21 = b[1];
    let b31 = b[2];
    let b41 = b[3];
    let b12 = b[4];
    let b22 = b[5];
    let b32 = b[6];
    let b42 = b[7];
    let b13 = b[8];
    let b23 = b[9];
    let b33 = b[10];
    let b43 = b[11];
    let b14 = b[12];
    let b24 = b[13];
    let b34 = b[14];
    let b44 = b[15];
    vec![
        a11 * b11 + a12 * b21 + a13 * b31 + a14 * b41,
        a21 * b11 + a22 * b21 + a23 * b31 + a24 * b41,
        a31 * b11 + a32 * b21 + a33 * b31 + a34 * b41,
        a41 * b11 + a42 * b21 + a43 * b31 + a44 * b41,
        a11 * b12 + a12 * b22 + a13 * b32 + a14 * b42,
        a21 * b12 + a22 * b22 + a23 * b32 + a24 * b42,
        a31 * b12 + a32 * b22 + a33 * b32 + a34 * b42,
        a41 * b12 + a42 * b22 + a43 * b32 + a44 * b42,
        a11 * b13 + a12 * b23 + a13 * b33 + a14 * b43,
        a21 * b13 + a22 * b23 + a23 * b33 + a24 * b43,
        a31 * b13 + a32 * b23 + a33 * b33 + a34 * b43,
        a41 * b13 + a42 * b23 + a43 * b33 + a44 * b43,
        a11 * b14 + a12 * b24 + a13 * b34 + a14 * b44,
        a21 * b14 + a22 * b24 + a23 * b34 + a24 * b44,
        a31 * b14 + a32 * b24 + a33 * b34 + a34 * b44,
        a41 * b14 + a42 * b24 + a43 * b34 + a44 * b44,
    ]
}
unsafe extern "C" fn mjs_m4x4_mul2(a: u64, b: u64) -> u64 {
    mk_floats(m4_mul(floats(a), floats(b)))
}
unsafe extern "C" fn mjs_m4x4_mul_affine2(a: u64, b: u64) -> u64 {
    let (a, b) = (floats(a), floats(b));
    let a11 = a[0];
    let a21 = a[1];
    let a31 = a[2];
    let a12 = a[4];
    let a22 = a[5];
    let a32 = a[6];
    let a13 = a[8];
    let a23 = a[9];
    let a33 = a[10];
    let a14 = a[12];
    let a24 = a[13];
    let a34 = a[14];
    let b11 = b[0];
    let b21 = b[1];
    let b31 = b[2];
    let b12 = b[4];
    let b22 = b[5];
    let b32 = b[6];
    let b13 = b[8];
    let b23 = b[9];
    let b33 = b[10];
    let b14 = b[12];
    let b24 = b[13];
    let b34 = b[14];
    mk_floats(vec![
        a11 * b11 + a12 * b21 + a13 * b31,
        a21 * b11 + a22 * b21 + a23 * b31,
        a31 * b11 + a32 * b21 + a33 * b31,
        0.0,
        a11 * b12 + a12 * b22 + a13 * b32,
        a21 * b12 + a22 * b22 + a23 * b32,
        a31 * b12 + a32 * b22 + a33 * b32,
        0.0,
        a11 * b13 + a12 * b23 + a13 * b33,
        a21 * b13 + a22 * b23 + a23 * b33,
        a31 * b13 + a32 * b23 + a33 * b33,
        0.0,
        a11 * b14 + a12 * b24 + a13 * b34 + a14,
        a21 * b14 + a22 * b24 + a23 * b34 + a24,
        a31 * b14 + a32 * b24 + a33 * b34 + a34,
        1.0,
    ])
}
unsafe extern "C" fn mjs_m4x4_make_rotate2(angle: u64, axis: u64) -> u64 {
    let angle = num(angle);
    let axis = v3_normalize(floats(axis));
    let x = axis[0];
    let y = axis[1];
    let z = axis[2];
    let c = angle.cos();
    let c1 = 1.0 - c;
    let s = angle.sin();
    mk_floats(vec![
        x * x * c1 + c,
        y * x * c1 + z * s,
        z * x * c1 - y * s,
        0.0,
        x * y * c1 - z * s,
        y * y * c1 + c,
        y * z * c1 + x * s,
        0.0,
        x * z * c1 + y * s,
        y * z * c1 - x * s,
        z * z * c1 + c,
        0.0,
        0.0,
        0.0,
        0.0,
        1.0,
    ])
}
unsafe extern "C" fn mjs_m4x4_rotate3(angle: u64, axis: u64, m: u64) -> u64 {
    let angle = num(angle);
    let axis = floats(axis);
    let m = floats(m);
    let im = 1.0 / v3_length(axis);
    let x = axis[0] * im;
    let y = axis[1] * im;
    let z = axis[2] * im;
    let c = angle.cos();
    let c1 = 1.0 - c;
    let s = angle.sin();
    let xs = x * s;
    let ys = y * s;
    let zs = z * s;
    let xyc1 = x * y * c1;
    let xzc1 = x * z * c1;
    let yzc1 = y * z * c1;
    let t11 = x * x * c1 + c;
    let t21 = xyc1 + zs;
    let t31 = xzc1 - ys;
    let t12 = xyc1 - zs;
    let t22 = y * y * c1 + c;
    let t32 = yzc1 + xs;
    let t13 = xzc1 + ys;
    let t23 = yzc1 - xs;
    let t33 = z * z * c1 + c;
    let (m11, m21, m31, m41) = (m[0], m[1], m[2], m[3]);
    let (m12, m22, m32, m42) = (m[4], m[5], m[6], m[7]);
    let (m13, m23, m33, m43) = (m[8], m[9], m[10], m[11]);
    let (m14, m24, m34, m44) = (m[12], m[13], m[14], m[15]);
    mk_floats(vec![
        m11 * t11 + m12 * t21 + m13 * t31,
        m21 * t11 + m22 * t21 + m23 * t31,
        m31 * t11 + m32 * t21 + m33 * t31,
        m41 * t11 + m42 * t21 + m43 * t31,
        m11 * t12 + m12 * t22 + m13 * t32,
        m21 * t12 + m22 * t22 + m23 * t32,
        m31 * t12 + m32 * t22 + m33 * t32,
        m41 * t12 + m42 * t22 + m43 * t32,
        m11 * t13 + m12 * t23 + m13 * t33,
        m21 * t13 + m22 * t23 + m23 * t33,
        m31 * t13 + m32 * t23 + m33 * t33,
        m41 * t13 + m42 * t23 + m43 * t33,
        m14,
        m24,
        m34,
        m44,
    ])
}
fn m4_make_scale3(x: f64, y: f64, z: f64) -> Vec<f64> {
    vec![
        x, 0.0, 0.0, 0.0,
        0.0, y, 0.0, 0.0,
        0.0, 0.0, z, 0.0,
        0.0, 0.0, 0.0, 1.0,
    ]
}
unsafe extern "C" fn mjs_m4x4_make_scale3_3(x: u64, y: u64, z: u64) -> u64 {
    mk_floats(m4_make_scale3(num(x), num(y), num(z)))
}
unsafe extern "C" fn mjs_m4x4_make_scale1(v: u64) -> u64 {
    let v = floats(v);
    mk_floats(m4_make_scale3(v[0], v[1], v[2]))
}
unsafe fn m4_scale3(x: f64, y: f64, z: f64, m: &[f64]) -> u64 {
    mk_floats(vec![
        m[0] * x,
        m[1] * x,
        m[2] * x,
        m[3] * x,
        m[4] * y,
        m[5] * y,
        m[6] * y,
        m[7] * y,
        m[8] * z,
        m[9] * z,
        m[10] * z,
        m[11] * z,
        m[12],
        m[13],
        m[14],
        m[15],
    ])
}
unsafe extern "C" fn mjs_m4x4_scale3_4(x: u64, y: u64, z: u64, m: u64) -> u64 {
    m4_scale3(num(x), num(y), num(z), floats(m))
}
unsafe extern "C" fn mjs_m4x4_scale2(v: u64, m: u64) -> u64 {
    let v = floats(v);
    m4_scale3(v[0], v[1], v[2], floats(m))
}
fn m4_make_translate3(x: f64, y: f64, z: f64) -> Vec<f64> {
    vec![
        1.0, 0.0, 0.0, 0.0,
        0.0, 1.0, 0.0, 0.0,
        0.0, 0.0, 1.0, 0.0,
        x, y, z, 1.0,
    ]
}
unsafe extern "C" fn mjs_m4x4_make_translate3_3(x: u64, y: u64, z: u64) -> u64 {
    mk_floats(m4_make_translate3(num(x), num(y), num(z)))
}
unsafe extern "C" fn mjs_m4x4_make_translate1(v: u64) -> u64 {
    let v = floats(v);
    mk_floats(m4_make_translate3(v[0], v[1], v[2]))
}
unsafe fn m4_translate3(x: f64, y: f64, z: f64, m: &[f64]) -> u64 {
    let (m11, m21, m31, m41) = (m[0], m[1], m[2], m[3]);
    let (m12, m22, m32, m42) = (m[4], m[5], m[6], m[7]);
    let (m13, m23, m33, m43) = (m[8], m[9], m[10], m[11]);
    mk_floats(vec![
        m11,
        m21,
        m31,
        m41,
        m12,
        m22,
        m32,
        m42,
        m13,
        m23,
        m33,
        m43,
        m11 * x + m12 * y + m13 * z + m[12],
        m21 * x + m22 * y + m23 * z + m[13],
        m31 * x + m32 * y + m33 * z + m[14],
        m41 * x + m42 * y + m43 * z + m[15],
    ])
}
unsafe extern "C" fn mjs_m4x4_translate3_4(x: u64, y: u64, z: u64, m: u64) -> u64 {
    m4_translate3(num(x), num(y), num(z), floats(m))
}
unsafe extern "C" fn mjs_m4x4_translate2(v: u64, m: u64) -> u64 {
    let v = floats(v);
    m4_translate3(v[0], v[1], v[2], floats(m))
}
unsafe extern "C" fn mjs_m4x4_make_look_at3(eye: u64, center: u64, up: u64) -> u64 {
    let (eye, center, up) = (floats(eye), floats(center), floats(up));
    let z = v3_direction(eye, center);
    let x = v3_normalize(&v3_cross(up, &z));
    let y = v3_normalize(&v3_cross(&z, &x));
    let tm1 = [
        x[0], y[0], z[0], 0.0,
        x[1], y[1], z[1], 0.0,
        x[2], y[2], z[2], 0.0,
        0.0, 0.0, 0.0, 1.0,
    ];
    let tm2 = [
        1.0, 0.0, 0.0, 0.0,
        0.0, 1.0, 0.0, 0.0,
        0.0, 0.0, 1.0, 0.0,
        -eye[0], -eye[1], -eye[2], 1.0,
    ];
    mk_floats(m4_mul(&tm1, &tm2))
}
unsafe extern "C" fn mjs_m4x4_transpose1(m: u64) -> u64 {
    mk_floats(m4_transpose(floats(m)).to_vec())
}
unsafe extern "C" fn mjs_m4x4_make_basis3(vx: u64, vy: u64, vz: u64) -> u64 {
    let (vx, vy, vz) = (floats(vx), floats(vy), floats(vz));
    mk_floats(vec![
        vx[0], vx[1], vx[2], 0.0,
        vy[0], vy[1], vy[2], 0.0,
        vz[0], vz[1], vz[2], 0.0,
        0.0, 0.0, 0.0, 1.0,
    ])
}

// --- HtmlAsJson: reflect the native vdom into the elm/virtual-dom JSON shape
// that elm-explorations/test's Test.Html decoders read (the Rust twin of
// runtime.js's `_HtmlAsJson_*`). Node kinds map to `$`: 0 text, 1 node, 2 keyed,
// 4 tagger; facts bucket into a0 (events), a1 (styles), a3 (attributes), a4
// (namespaced attributes), plain properties at top level, merged classes under
// `className`. Live leaves (event decoders, `map` taggers) ride along as
// `JsonValue::Elm`, recovered by eventHandler/taggerFunction.

unsafe fn jfield(key: &[u8], v: u64) -> (u64, u64) {
    (jbytes(key), v)
}

/// A string is the JSON string it is.
unsafe fn jstr_of(w: u64) -> u64 {
    w
}

/// An object of these fields, and an array of these items.
unsafe fn jobj(fields: Vec<(u64, u64)>) -> u64 {
    alloc(Value::Json(JsonValue::JObject(fields)))
}
unsafe fn jarr(items: Vec<u64>) -> u64 {
    alloc(Value::Json(JsonValue::JArray(items)))
}

// A DOM property / attribute value as JSON, keeping non-string values (bools,
// numbers, wrapped Json.Value) faithful and carrying anything else opaquely.
unsafe fn val_to_json(w: u64) -> u64 {
    w
}

fn add_class(classes: &mut Option<Vec<u8>>, v: &[u8]) {
    match classes {
        None => *classes = Some(v.to_vec()),
        Some(c) => {
            c.push(b' ');
            c.extend_from_slice(v);
        }
    }
}

/// The descendant count `.b` of an already-translated node (0 when absent, e.g.
/// text nodes), so parents can sum `1 + countOf(child)` like the JS translator.
unsafe fn json_count_of(v: u64) -> f64 {
    if let JKind::Object(fs) = jkind(v) {
        for (k, val) in fs {
            if str_slice(*k) == b"b" {
                if let JKind::Int(_) | JKind::Float(_) = jkind(*val) {
                    return num(*val);
                }
            }
        }
    }
    0.0
}

// _HtmlAsJson_handler: an AEvent → the `VirtualDom.Handler` union value the
// event carries. In JS a union and a `{$:tag,a:x}` object share a shape, so the
// JS translator emits a plain object; natively a union is a real `Value::Ctor`,
// so we build one (embedded opaquely) — `eventHandler` hands it back and
// Test.Html pattern-matches it. Ctor indices match VirtualDom.Handler's order:
// Normal 0, MayStopPropagation 1, MayPreventDefault 2, Custom 3.
unsafe fn html_handler(attr: u64) -> u64 {
    let decoder = ctor_get(attr, 1);
    let (name, index): (&[u8], u32) = match int_val(ctor_get(attr, 2)) {
        3 => (b"Custom\0", 3),
        1 => (b"MayStopPropagation\0", 1),
        2 => (b"MayPreventDefault\0", 2),
        _ => (b"Normal\0", 0),
    };
    ctor1(name.as_ptr(), index, decoder)
}

// _HtmlAsJson_facts.
/// A DOM property's string content: the class/property kernels store a plain
/// `Str`, while `VirtualDom.property` stores the `Json.Encode.Value` itself
/// (a `Json(JStr)` for encoded strings). Both spell the same JS string.
unsafe fn prop_str<'a>(w: u64) -> &'a [u8] {
    str_slice(w)
}

unsafe fn html_facts(attrs: u64) -> u64 {
    let mut styles: Vec<(u64, u64)> = Vec::new();
    let mut string_attrs: Vec<(u64, u64)> = Vec::new();
    let mut ns_attrs: Vec<(u64, u64)> = Vec::new();
    let mut events: Vec<(u64, u64)> = Vec::new();
    let mut props: Vec<(u64, u64)> = Vec::new();
    let mut classes: Option<Vec<u8>> = None;
    for &a in &to_vec(attrs) {
        if let Value::Ctor { index, arg0, rest, .. } = deref(a) {
            let key = *arg0;
            match *index {
                AI_STYLE => styles.push((key, jstr_of(rest[0]))),
                AI_ATTR => {
                    if rest[1] != nothing() {
                        ns_attrs.push((
                            key,
                            jobj(vec![
                                jfield(b"o", jstr_of(rest[0])),
                                jfield(b"f", jstr_of(ctor_get(rest[1], 0))),
                            ]),
                        ));
                    } else if str_is(key, b"class") {
                        add_class(&mut classes, str_slice(rest[0]));
                    } else {
                        string_attrs.push((key, jstr_of(rest[0])));
                    }
                }
                AI_PROP => {
                    if str_is(key, b"className") {
                        // A property VALUE is a `Json.Encode.Value`: the class
                        // kernels build a plain Str, but code going through
                        // `VirtualDom.property "className" (Encode.string s)`
                        // (elm-css, origami) carries Json — read either. On the
                        // JS side both are raw strings, so JS never noticed.
                        add_class(&mut classes, prop_str(rest[0]));
                    } else {
                        props.push((key, val_to_json(rest[0])));
                    }
                }
                AI_EVENT => events.push((
                    key,
                    jobj(vec![jfield(b"a", html_handler(a))]),
                )),
                _ => {}
            }
        }
    }
    let mut facts: Vec<(u64, u64)> = Vec::new();
    if !events.is_empty() {
        facts.push(jfield(b"a0", jobj(events)));
    }
    if !styles.is_empty() {
        facts.push(jfield(b"a1", jobj(styles)));
    }
    if !string_attrs.is_empty() {
        facts.push(jfield(b"a3", jobj(string_attrs)));
    }
    if !ns_attrs.is_empty() {
        facts.push(jfield(b"a4", jobj(ns_attrs)));
    }
    facts.extend(props);
    if let Some(c) = classes {
        facts.push(jfield(b"className", mkstr(c)));
    }
    jobj(facts)
}

unsafe fn html_element_obj(
    tag_num: f64,
    tag: u64,
    attrs: u64,
    kids: Vec<u64>,
    count: f64,
    ns: u64,
) -> u64 {
    let mut fields = vec![
        jfield(b"$", jnumber(tag_num)),
        jfield(b"c", jstr_of(tag)),
        jfield(b"d", html_facts(attrs)),
        jfield(b"e", jarr(kids)),
        jfield(b"b", jnumber(count)),
    ];
    // `f` (namespace) only for namespaced nodes; a normal node omits it, which
    // the decoder reads the same as JS's `f: undefined` (a missing field).
    if ns != nothing() {
        fields.push(jfield(b"f", jstr_of(ctor_get(ns, 0))));
    }
    jobj(fields)
}

// _HtmlAsJson_translate.
unsafe fn html_translate(node: u64) -> u64 {
    let index = match deref(node) {
        Value::Ctor { index, .. } => *index,
        _ => return jnull(),
    };
    match index {
        VI_TEXT => jobj(vec![
            jfield(b"$", rt_int(0)),
            jfield(b"a", jstr_of(ctor_get(node, 0))),
        ]),
        VI_MAP => jobj(vec![
            jfield(b"$", rt_int(4)),
            jfield(
                b"j",
                jobj(vec![jfield(b"a", ctor_get(node, 0))]),
            ),
            jfield(b"k", html_translate(ctor_get(node, 1))),
        ]),
        VI_KEYED => {
            let mut e: Vec<u64> = Vec::new();
            let mut count = 0.0;
            for &pair in &to_vec(ctor_get(node, 2)) {
                let kt = html_translate(tuple_second(pair));
                count += 1.0 + json_count_of(kt);
                e.push(jobj(vec![
                    jfield(b"a", jstr_of(tuple_first(pair))),
                    jfield(b"b", kt),
                ]));
            }
            html_element_obj(2.0, ctor_get(node, 0), ctor_get(node, 1), e, count, ctor_get(node, 3))
        }
        VI_NODE => {
            let mut e: Vec<u64> = Vec::new();
            let mut count = 0.0;
            for &kid in &to_vec(ctor_get(node, 2)) {
                let kt = html_translate(kid);
                count += 1.0 + json_count_of(kt);
                e.push(kt);
            }
            html_element_obj(1.0, ctor_get(node, 0), ctor_get(node, 1), e, count, ctor_get(node, 3))
        }
        _ => jnull(),
    }
}

// _HtmlAsJson_attribute.
unsafe fn html_attribute(attr: u64) -> u64 {
    let (index, key, rest) = match deref(attr) {
        Value::Ctor { index, arg0, rest, .. } => (*index, *arg0, rest),
        _ => return jnull(),
    };
    match index {
        AI_STYLE => jobj(vec![
            jfield(b"$", jbytes(b"a1")),
            jfield(b"n", jstr_of(key)),
            jfield(b"o", jstr_of(rest[0])),
        ]),
        AI_PROP => jobj(vec![
            jfield(b"$", jbytes(b"a2")),
            jfield(b"n", jstr_of(key)),
            jfield(b"o", jobj(vec![jfield(b"a", val_to_json(rest[0]))])),
        ]),
        AI_EVENT => jobj(vec![
            jfield(b"$", jbytes(b"a0")),
            jfield(b"n", jstr_of(key)),
            jfield(
                b"o",
                jobj(vec![
                    jfield(b"a", rest[0]),
                    jfield(b"opts", rest[1]),
                ]),
            ),
        ]),
        AI_ATTR if rest[1] != nothing() => jobj(vec![
            jfield(b"$", jbytes(b"a4")),
            jfield(b"n", jstr_of(key)),
            jfield(
                b"o",
                jobj(vec![
                    jfield(b"o", jstr_of(rest[0])),
                    jfield(b"f", jstr_of(ctor_get(rest[1], 0))),
                ]),
            ),
        ]),
        AI_ATTR => jobj(vec![
            jfield(b"$", jbytes(b"a3")),
            jfield(b"n", jstr_of(key)),
            jfield(b"o", jstr_of(rest[0])),
        ]),
        _ => jnull(),
    }
}

/// Read an object field and hand back the embedded Elm value it carries
/// (eventHandler/taggerFunction recover the live decoder / tagger from the
/// reflected JSON). A non-Elm field is re-wrapped as a `Json.Value`.
unsafe fn json_get_elm_field(w: u64, key: &[u8]) -> u64 {
    if let JKind::Object(fs) = jkind(w) {
        for (k, v) in fs {
            if str_slice(*k) == key {
                return *v;
            }
        }
    }
    jnull()
}

unsafe extern "C" fn html_to_json(html: u64) -> u64 {
    html_translate(html)
}
unsafe extern "C" fn html_attribute_to_json(attr: u64) -> u64 {
    html_attribute(attr)
}
unsafe extern "C" fn html_event_handler(h: u64) -> u64 {
    json_get_elm_field(h, b"a")
}
unsafe extern "C" fn html_tagger_function(t: u64) -> u64 {
    json_get_elm_field(t, b"a")
}

// --- elm/url (the Rust twin of runtime.js's $Url$* / _Url_*) ---

fn hex_digit(n: u8) -> u8 {
    if n < 10 { b'0' + n } else { b'A' + (n - 10) }
}
fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}
unsafe fn is_nothing(w: u64) -> bool {
    !is_int(w) && matches!(deref(w), Value::Ctor { index: 1, argc: 0, .. })
}

// percentEncode = encodeURIComponent: keep the unreserved set (letters, digits,
// and -_.!~*'()), percent-encode every other byte of the UTF-8 form.
unsafe extern "C" fn url_percent_encode(s: u64) -> u64 {
    let mut out: Vec<u8> = Vec::new();
    for &b in str_slice(s) {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')') {
            out.push(b);
        } else {
            out.push(b'%');
            out.push(hex_digit(b >> 4));
            out.push(hex_digit(b & 0xf));
        }
    }
    mkstr(out)
}

// percentDecode = decodeURIComponent: decode %XX to bytes then require valid
// UTF-8; `Nothing` on any malformed escape or invalid UTF-8 (the try/catch).
unsafe extern "C" fn url_percent_decode(s: u64) -> u64 {
    let bytes = str_slice(s);
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return nothing();
            }
            match (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                (Some(h), Some(l)) => {
                    out.push((h << 4) | l);
                    i += 3;
                }
                _ => return nothing(),
            }
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    match std::str::from_utf8(&out) {
        Ok(_) => just(mkstr(out)),
        Err(_) => nothing(),
    }
}

// Build the `Url` record (fields sorted by name: fragment, host, path, port_,
// protocol, query). `proto` is the Protocol tag (0 Http, 1 Https).
unsafe fn mk_url(proto: u32, host: &[u8], port_: u64, path: &[u8], query: u64, frag: u64) -> u64 {
    let protocol = if proto == 0 {
        ctor0(b"Http\0".as_ptr(), 0)
    } else {
        ctor0(b"Https\0".as_ptr(), 1)
    };
    let rec = rt_record_new(6);
    rt_record_set(rec, 0, b"fragment\0".as_ptr(), frag);
    rt_record_set(rec, 1, b"host\0".as_ptr(), mkstr_copy(host));
    rt_record_set(rec, 2, b"path\0".as_ptr(), mkstr_copy(path));
    rt_record_set(rec, 3, b"port_\0".as_ptr(), port_);
    rt_record_set(rec, 4, b"protocol\0".as_ptr(), protocol);
    rt_record_set(rec, 5, b"query\0".as_ptr(), query);
    rec
}

fn find(s: &[u8], c: u8) -> Option<usize> {
    s.iter().position(|&b| b == c)
}

// The parse pipeline mirrors runtime.js's _Url_chomp*. All split points are
// ASCII delimiters, so byte slicing preserves the UTF-8 substrings.
unsafe fn url_chomp_port(proto: u32, query: u64, frag: u64, authority: &[u8], path: &[u8]) -> u64 {
    match find(authority, b':') {
        None => just(mk_url(proto, authority, nothing(), path, query, frag)),
        Some(i) => {
            let port = string_to_int(mkstr_copy(&authority[i + 1..]));
            if is_nothing(port) {
                nothing()
            } else {
                just(mk_url(proto, &authority[..i], port, path, query, frag))
            }
        }
    }
}
unsafe fn url_chomp_authority(proto: u32, query: u64, frag: u64, authority: &[u8], path: &[u8]) -> u64 {
    if authority.is_empty() {
        return nothing();
    }
    let auth = match find(authority, b'@') {
        Some(i) => &authority[i + 1..],
        None => authority,
    };
    url_chomp_port(proto, query, frag, auth, path)
}
unsafe fn url_chomp_before_query(proto: u32, query: u64, frag: u64, s: &[u8]) -> u64 {
    if s.is_empty() {
        return nothing();
    }
    match find(s, b'/') {
        // A pathless URL defaults to "/" (matching elm).
        None => url_chomp_authority(proto, query, frag, s, b"/"),
        Some(i) => url_chomp_authority(proto, query, frag, &s[..i], &s[i..]),
    }
}
unsafe fn url_chomp_before_fragment(proto: u32, frag: u64, s: &[u8]) -> u64 {
    if s.is_empty() {
        return nothing();
    }
    match find(s, b'?') {
        None => url_chomp_before_query(proto, nothing(), frag, s),
        Some(i) => url_chomp_before_query(proto, just(mkstr_copy(&s[i + 1..])), frag, &s[..i]),
    }
}
unsafe fn url_chomp_after_protocol(proto: u32, s: &[u8]) -> u64 {
    if s.is_empty() {
        return nothing();
    }
    match find(s, b'#') {
        None => url_chomp_before_fragment(proto, nothing(), s),
        Some(i) => url_chomp_before_fragment(proto, just(mkstr_copy(&s[i + 1..])), &s[..i]),
    }
}
unsafe extern "C" fn url_from_string(s: u64) -> u64 {
    let b = str_slice(s);
    if b.starts_with(b"http://") {
        url_chomp_after_protocol(0, &b[7..])
    } else if b.starts_with(b"https://") {
        url_chomp_after_protocol(1, &b[8..])
    } else {
        nothing()
    }
}
unsafe extern "C" fn url_to_string(url: u64) -> u64 {
    let is_https = rt_ctor_tag(rt_access(url, b"protocol\0".as_ptr())) == 1;
    let mut out: Vec<u8> = Vec::new();
    out.extend_from_slice(if is_https { b"https://" } else { b"http://" });
    out.extend_from_slice(str_slice(rt_access(url, b"host\0".as_ptr())));
    let port = rt_access(url, b"port_\0".as_ptr());
    if !is_nothing(port) {
        out.push(b':');
        out.extend_from_slice(str_slice(string_from_int(ctor_get(port, 0))));
    }
    out.extend_from_slice(str_slice(rt_access(url, b"path\0".as_ptr())));
    let query = rt_access(url, b"query\0".as_ptr());
    if !is_nothing(query) {
        out.push(b'?');
        out.extend_from_slice(str_slice(ctor_get(query, 0)));
    }
    let frag = rt_access(url, b"fragment\0".as_ptr());
    if !is_nothing(frag) {
        out.push(b'#');
        out.extend_from_slice(str_slice(ctor_get(frag, 0)));
    }
    mkstr(out)
}

// Per-tag / per-attribute globals whose DOM key is baked into a closure
// capture — the native twin of runtime.js's `var $Html$div = _VDom_node('div')`
// etc. Each entry: an ident, its exported mangled symbol, and the closure
// value to initialize it with. Mirrors the tables walked in `generate::mod`
// (HTML_TAGS / HTML_*_ATTRS); keep them in sync.
macro_rules! baked_globals {
    ($( $id:ident $sym:literal = $init:expr ; )*) => {
        $( #[export_name = $sym] static $id: Global = Global::NULL; )*
        $( kernel_made!($id, $sym, $init); )*
    };
}

baked_globals! {
    G_HTTP_EMPTYBODY "$Elm$Kernel$Http$emptyBody" = http_empty_body0();
    // elm-explorations/linear-algebra: the identity matrix is a kernel VALUE.
    G_MJS_M4X4IDENTITY "$Elm$Kernel$MJS$m4x4identity" = mk_floats(vec![
        1.0, 0.0, 0.0, 0.0,
        0.0, 1.0, 0.0, 0.0,
        0.0, 0.0, 1.0, 0.0,
        0.0, 0.0, 0.0, 1.0,
    ]);
    G_HTMLKEYED_UL "$Html$Keyed$ul" = closure(vdom_keyed3 as *const (), 3, &[mkstr_copy(b"ul")]);
    G_HTMLKEYED_OL "$Html$Keyed$ol" = closure(vdom_keyed3 as *const (), 3, &[mkstr_copy(b"ol")]);
    // elm/svg element + attribute helpers (SVG namespace); mirrors
    // generate::mod's SVG_TAGS / SVG_ATTRS.
    G_SVGTAG_SVG "$Svg$svg" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"svg")]);
    G_SVGTAG_FOREIGNOBJECT "$Svg$foreignObject" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"foreignObject")]);
    G_SVGTAG_ANIMATE "$Svg$animate" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"animate")]);
    G_SVGTAG_ANIMATECOLOR "$Svg$animateColor" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"animateColor")]);
    G_SVGTAG_ANIMATEMOTION "$Svg$animateMotion" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"animateMotion")]);
    G_SVGTAG_ANIMATETRANSFORM "$Svg$animateTransform" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"animateTransform")]);
    G_SVGTAG_MPATH "$Svg$mpath" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"mpath")]);
    G_SVGTAG_SET "$Svg$set" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"set")]);
    G_SVGTAG_A "$Svg$a" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"a")]);
    G_SVGTAG_DEFS "$Svg$defs" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"defs")]);
    G_SVGTAG_G "$Svg$g" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"g")]);
    G_SVGTAG_MARKER "$Svg$marker" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"marker")]);
    G_SVGTAG_MASK "$Svg$mask" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"mask")]);
    G_SVGTAG_PATTERN "$Svg$pattern" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"pattern")]);
    G_SVGTAG_SWITCH "$Svg$switch" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"switch")]);
    G_SVGTAG_SYMBOL "$Svg$symbol" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"symbol")]);
    G_SVGTAG_DESC "$Svg$desc" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"desc")]);
    G_SVGTAG_METADATA "$Svg$metadata" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"metadata")]);
    G_SVGTAG_TITLE "$Svg$title" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"title")]);
    G_SVGTAG_FEBLEND "$Svg$feBlend" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"feBlend")]);
    G_SVGTAG_FECOLORMATRIX "$Svg$feColorMatrix" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"feColorMatrix")]);
    G_SVGTAG_FECOMPONENTTRANSFER "$Svg$feComponentTransfer" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"feComponentTransfer")]);
    G_SVGTAG_FECOMPOSITE "$Svg$feComposite" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"feComposite")]);
    G_SVGTAG_FECONVOLVEMATRIX "$Svg$feConvolveMatrix" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"feConvolveMatrix")]);
    G_SVGTAG_FEDIFFUSELIGHTING "$Svg$feDiffuseLighting" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"feDiffuseLighting")]);
    G_SVGTAG_FEDISPLACEMENTMAP "$Svg$feDisplacementMap" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"feDisplacementMap")]);
    G_SVGTAG_FEFLOOD "$Svg$feFlood" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"feFlood")]);
    G_SVGTAG_FEFUNCA "$Svg$feFuncA" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"feFuncA")]);
    G_SVGTAG_FEFUNCB "$Svg$feFuncB" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"feFuncB")]);
    G_SVGTAG_FEFUNCG "$Svg$feFuncG" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"feFuncG")]);
    G_SVGTAG_FEFUNCR "$Svg$feFuncR" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"feFuncR")]);
    G_SVGTAG_FEGAUSSIANBLUR "$Svg$feGaussianBlur" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"feGaussianBlur")]);
    G_SVGTAG_FEIMAGE "$Svg$feImage" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"feImage")]);
    G_SVGTAG_FEMERGE "$Svg$feMerge" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"feMerge")]);
    G_SVGTAG_FEMERGENODE "$Svg$feMergeNode" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"feMergeNode")]);
    G_SVGTAG_FEMORPHOLOGY "$Svg$feMorphology" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"feMorphology")]);
    G_SVGTAG_FEOFFSET "$Svg$feOffset" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"feOffset")]);
    G_SVGTAG_FESPECULARLIGHTING "$Svg$feSpecularLighting" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"feSpecularLighting")]);
    G_SVGTAG_FETILE "$Svg$feTile" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"feTile")]);
    G_SVGTAG_FETURBULENCE "$Svg$feTurbulence" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"feTurbulence")]);
    G_SVGTAG_FONT "$Svg$font" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"font")]);
    G_SVGTAG_LINEARGRADIENT "$Svg$linearGradient" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"linearGradient")]);
    G_SVGTAG_RADIALGRADIENT "$Svg$radialGradient" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"radialGradient")]);
    G_SVGTAG_STOP "$Svg$stop" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"stop")]);
    G_SVGTAG_CIRCLE "$Svg$circle" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"circle")]);
    G_SVGTAG_ELLIPSE "$Svg$ellipse" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"ellipse")]);
    G_SVGTAG_IMAGE "$Svg$image" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"image")]);
    G_SVGTAG_LINE "$Svg$line" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"line")]);
    G_SVGTAG_PATH "$Svg$path" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"path")]);
    G_SVGTAG_POLYGON "$Svg$polygon" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"polygon")]);
    G_SVGTAG_POLYLINE "$Svg$polyline" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"polyline")]);
    G_SVGTAG_RECT "$Svg$rect" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"rect")]);
    G_SVGTAG_USE "$Svg$use" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"use")]);
    G_SVGTAG_FEDISTANTLIGHT "$Svg$feDistantLight" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"feDistantLight")]);
    G_SVGTAG_FEPOINTLIGHT "$Svg$fePointLight" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"fePointLight")]);
    G_SVGTAG_FESPOTLIGHT "$Svg$feSpotLight" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"feSpotLight")]);
    G_SVGTAG_ALTGLYPH "$Svg$altGlyph" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"altGlyph")]);
    G_SVGTAG_ALTGLYPHDEF "$Svg$altGlyphDef" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"altGlyphDef")]);
    G_SVGTAG_ALTGLYPHITEM "$Svg$altGlyphItem" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"altGlyphItem")]);
    G_SVGTAG_GLYPH "$Svg$glyph" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"glyph")]);
    G_SVGTAG_GLYPHREF "$Svg$glyphRef" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"glyphRef")]);
    G_SVGTAG_TEXTPATH "$Svg$textPath" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"textPath")]);
    G_SVGTAG_TEXT_ "$Svg$text_" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"text")]);
    G_SVGTAG_TREF "$Svg$tref" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"tref")]);
    G_SVGTAG_TSPAN "$Svg$tspan" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"tspan")]);
    G_SVGTAG_CLIPPATH "$Svg$clipPath" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"clipPath")]);
    G_SVGTAG_COLORPROFILE "$Svg$colorProfile" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"colorProfile")]);
    G_SVGTAG_CURSOR "$Svg$cursor" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"cursor")]);
    G_SVGTAG_FILTER "$Svg$filter" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"filter")]);
    G_SVGTAG_STYLE "$Svg$style" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"style")]);
    G_SVGTAG_VIEW "$Svg$view" = closure(vdom_node_ns3 as *const (), 3, &[mkstr_copy(b"view")]);
    G_SVGATTR_ACCELERATE "$Svg$Attributes$accelerate" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"accelerate")]);
    G_SVGATTR_ACCENTHEIGHT "$Svg$Attributes$accentHeight" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"accent-height")]);
    G_SVGATTR_ACCUMULATE "$Svg$Attributes$accumulate" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"accumulate")]);
    G_SVGATTR_ADDITIVE "$Svg$Attributes$additive" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"additive")]);
    G_SVGATTR_ALIGNMENTBASELINE "$Svg$Attributes$alignmentBaseline" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"alignment-baseline")]);
    G_SVGATTR_ALLOWREORDER "$Svg$Attributes$allowReorder" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"allowReorder")]);
    G_SVGATTR_ALPHABETIC "$Svg$Attributes$alphabetic" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"alphabetic")]);
    G_SVGATTR_AMPLITUDE "$Svg$Attributes$amplitude" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"amplitude")]);
    G_SVGATTR_ARABICFORM "$Svg$Attributes$arabicForm" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"arabic-form")]);
    G_SVGATTR_ASCENT "$Svg$Attributes$ascent" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"ascent")]);
    G_SVGATTR_ATTRIBUTENAME "$Svg$Attributes$attributeName" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"attributeName")]);
    G_SVGATTR_ATTRIBUTETYPE "$Svg$Attributes$attributeType" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"attributeType")]);
    G_SVGATTR_AUTOREVERSE "$Svg$Attributes$autoReverse" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"autoReverse")]);
    G_SVGATTR_AZIMUTH "$Svg$Attributes$azimuth" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"azimuth")]);
    G_SVGATTR_BASEFREQUENCY "$Svg$Attributes$baseFrequency" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"baseFrequency")]);
    G_SVGATTR_BASEPROFILE "$Svg$Attributes$baseProfile" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"baseProfile")]);
    G_SVGATTR_BASELINESHIFT "$Svg$Attributes$baselineShift" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"baseline-shift")]);
    G_SVGATTR_BBOX "$Svg$Attributes$bbox" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"bbox")]);
    G_SVGATTR_BEGIN "$Svg$Attributes$begin" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"begin")]);
    G_SVGATTR_BIAS "$Svg$Attributes$bias" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"bias")]);
    G_SVGATTR_BY "$Svg$Attributes$by" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"by")]);
    G_SVGATTR_CALCMODE "$Svg$Attributes$calcMode" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"calcMode")]);
    G_SVGATTR_CAPHEIGHT "$Svg$Attributes$capHeight" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"cap-height")]);
    G_SVGATTR_CLASS "$Svg$Attributes$class" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"class")]);
    G_SVGATTR_CLIP "$Svg$Attributes$clip" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"clip")]);
    G_SVGATTR_CLIPPATH "$Svg$Attributes$clipPath" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"clip-path")]);
    G_SVGATTR_CLIPPATHUNITS "$Svg$Attributes$clipPathUnits" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"clipPathUnits")]);
    G_SVGATTR_CLIPRULE "$Svg$Attributes$clipRule" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"clip-rule")]);
    G_SVGATTR_COLOR "$Svg$Attributes$color" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"color")]);
    G_SVGATTR_COLORINTERPOLATION "$Svg$Attributes$colorInterpolation" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"color-interpolation")]);
    G_SVGATTR_COLORINTERPOLATIONFILTERS "$Svg$Attributes$colorInterpolationFilters" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"color-interpolation-filters")]);
    G_SVGATTR_COLORPROFILE "$Svg$Attributes$colorProfile" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"color-profile")]);
    G_SVGATTR_COLORRENDERING "$Svg$Attributes$colorRendering" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"color-rendering")]);
    G_SVGATTR_CONTENTSCRIPTTYPE "$Svg$Attributes$contentScriptType" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"contentScriptType")]);
    G_SVGATTR_CONTENTSTYLETYPE "$Svg$Attributes$contentStyleType" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"contentStyleType")]);
    G_SVGATTR_CURSOR "$Svg$Attributes$cursor" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"cursor")]);
    G_SVGATTR_CX "$Svg$Attributes$cx" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"cx")]);
    G_SVGATTR_CY "$Svg$Attributes$cy" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"cy")]);
    G_SVGATTR_D "$Svg$Attributes$d" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"d")]);
    G_SVGATTR_DECELERATE "$Svg$Attributes$decelerate" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"decelerate")]);
    G_SVGATTR_DESCENT "$Svg$Attributes$descent" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"descent")]);
    G_SVGATTR_DIFFUSECONSTANT "$Svg$Attributes$diffuseConstant" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"diffuseConstant")]);
    G_SVGATTR_DIRECTION "$Svg$Attributes$direction" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"direction")]);
    G_SVGATTR_DISPLAY "$Svg$Attributes$display" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"display")]);
    G_SVGATTR_DIVISOR "$Svg$Attributes$divisor" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"divisor")]);
    G_SVGATTR_DOMINANTBASELINE "$Svg$Attributes$dominantBaseline" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"dominant-baseline")]);
    G_SVGATTR_DUR "$Svg$Attributes$dur" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"dur")]);
    G_SVGATTR_DX "$Svg$Attributes$dx" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"dx")]);
    G_SVGATTR_DY "$Svg$Attributes$dy" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"dy")]);
    G_SVGATTR_EDGEMODE "$Svg$Attributes$edgeMode" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"edgeMode")]);
    G_SVGATTR_ELEVATION "$Svg$Attributes$elevation" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"elevation")]);
    G_SVGATTR_ENABLEBACKGROUND "$Svg$Attributes$enableBackground" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"enable-background")]);
    G_SVGATTR_END "$Svg$Attributes$end" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"end")]);
    G_SVGATTR_EXPONENT "$Svg$Attributes$exponent" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"exponent")]);
    G_SVGATTR_EXTERNALRESOURCESREQUIRED "$Svg$Attributes$externalResourcesRequired" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"externalResourcesRequired")]);
    G_SVGATTR_FILL "$Svg$Attributes$fill" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"fill")]);
    G_SVGATTR_FILLOPACITY "$Svg$Attributes$fillOpacity" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"fill-opacity")]);
    G_SVGATTR_FILLRULE "$Svg$Attributes$fillRule" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"fill-rule")]);
    G_SVGATTR_FILTER "$Svg$Attributes$filter" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"filter")]);
    G_SVGATTR_FILTERRES "$Svg$Attributes$filterRes" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"filterRes")]);
    G_SVGATTR_FILTERUNITS "$Svg$Attributes$filterUnits" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"filterUnits")]);
    G_SVGATTR_FLOODCOLOR "$Svg$Attributes$floodColor" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"flood-color")]);
    G_SVGATTR_FLOODOPACITY "$Svg$Attributes$floodOpacity" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"flood-opacity")]);
    G_SVGATTR_FONTFAMILY "$Svg$Attributes$fontFamily" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"font-family")]);
    G_SVGATTR_FONTSIZE "$Svg$Attributes$fontSize" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"font-size")]);
    G_SVGATTR_FONTSIZEADJUST "$Svg$Attributes$fontSizeAdjust" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"font-size-adjust")]);
    G_SVGATTR_FONTSTRETCH "$Svg$Attributes$fontStretch" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"font-stretch")]);
    G_SVGATTR_FONTSTYLE "$Svg$Attributes$fontStyle" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"font-style")]);
    G_SVGATTR_FONTVARIANT "$Svg$Attributes$fontVariant" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"font-variant")]);
    G_SVGATTR_FONTWEIGHT "$Svg$Attributes$fontWeight" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"font-weight")]);
    G_SVGATTR_FORMAT "$Svg$Attributes$format" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"format")]);
    G_SVGATTR_FROM "$Svg$Attributes$from" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"from")]);
    G_SVGATTR_FX "$Svg$Attributes$fx" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"fx")]);
    G_SVGATTR_FY "$Svg$Attributes$fy" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"fy")]);
    G_SVGATTR_G1 "$Svg$Attributes$g1" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"g1")]);
    G_SVGATTR_G2 "$Svg$Attributes$g2" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"g2")]);
    G_SVGATTR_GLYPHNAME "$Svg$Attributes$glyphName" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"glyph-name")]);
    G_SVGATTR_GLYPHORIENTATIONHORIZONTAL "$Svg$Attributes$glyphOrientationHorizontal" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"glyph-orientation-horizontal")]);
    G_SVGATTR_GLYPHORIENTATIONVERTICAL "$Svg$Attributes$glyphOrientationVertical" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"glyph-orientation-vertical")]);
    G_SVGATTR_GLYPHREF "$Svg$Attributes$glyphRef" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"glyphRef")]);
    G_SVGATTR_GRADIENTTRANSFORM "$Svg$Attributes$gradientTransform" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"gradientTransform")]);
    G_SVGATTR_GRADIENTUNITS "$Svg$Attributes$gradientUnits" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"gradientUnits")]);
    G_SVGATTR_HANGING "$Svg$Attributes$hanging" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"hanging")]);
    G_SVGATTR_HEIGHT "$Svg$Attributes$height" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"height")]);
    G_SVGATTR_HORIZADVX "$Svg$Attributes$horizAdvX" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"horiz-adv-x")]);
    G_SVGATTR_HORIZORIGINX "$Svg$Attributes$horizOriginX" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"horiz-origin-x")]);
    G_SVGATTR_HORIZORIGINY "$Svg$Attributes$horizOriginY" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"horiz-origin-y")]);
    G_SVGATTR_ID "$Svg$Attributes$id" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"id")]);
    G_SVGATTR_IDEOGRAPHIC "$Svg$Attributes$ideographic" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"ideographic")]);
    G_SVGATTR_IMAGERENDERING "$Svg$Attributes$imageRendering" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"image-rendering")]);
    G_SVGATTR_IN2 "$Svg$Attributes$in2" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"in2")]);
    G_SVGATTR_IN_ "$Svg$Attributes$in_" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"in")]);
    G_SVGATTR_INTERCEPT "$Svg$Attributes$intercept" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"intercept")]);
    G_SVGATTR_K "$Svg$Attributes$k" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"k")]);
    G_SVGATTR_K1 "$Svg$Attributes$k1" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"k1")]);
    G_SVGATTR_K2 "$Svg$Attributes$k2" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"k2")]);
    G_SVGATTR_K3 "$Svg$Attributes$k3" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"k3")]);
    G_SVGATTR_K4 "$Svg$Attributes$k4" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"k4")]);
    G_SVGATTR_KERNELMATRIX "$Svg$Attributes$kernelMatrix" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"kernelMatrix")]);
    G_SVGATTR_KERNELUNITLENGTH "$Svg$Attributes$kernelUnitLength" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"kernelUnitLength")]);
    G_SVGATTR_KERNING "$Svg$Attributes$kerning" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"kerning")]);
    G_SVGATTR_KEYPOINTS "$Svg$Attributes$keyPoints" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"keyPoints")]);
    G_SVGATTR_KEYSPLINES "$Svg$Attributes$keySplines" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"keySplines")]);
    G_SVGATTR_KEYTIMES "$Svg$Attributes$keyTimes" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"keyTimes")]);
    G_SVGATTR_LANG "$Svg$Attributes$lang" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"lang")]);
    G_SVGATTR_LENGTHADJUST "$Svg$Attributes$lengthAdjust" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"lengthAdjust")]);
    G_SVGATTR_LETTERSPACING "$Svg$Attributes$letterSpacing" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"letter-spacing")]);
    G_SVGATTR_LIGHTINGCOLOR "$Svg$Attributes$lightingColor" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"lighting-color")]);
    G_SVGATTR_LIMITINGCONEANGLE "$Svg$Attributes$limitingConeAngle" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"limitingConeAngle")]);
    G_SVGATTR_LOCAL "$Svg$Attributes$local" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"local")]);
    G_SVGATTR_MARKEREND "$Svg$Attributes$markerEnd" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"marker-end")]);
    G_SVGATTR_MARKERHEIGHT "$Svg$Attributes$markerHeight" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"markerHeight")]);
    G_SVGATTR_MARKERMID "$Svg$Attributes$markerMid" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"marker-mid")]);
    G_SVGATTR_MARKERSTART "$Svg$Attributes$markerStart" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"marker-start")]);
    G_SVGATTR_MARKERUNITS "$Svg$Attributes$markerUnits" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"markerUnits")]);
    G_SVGATTR_MARKERWIDTH "$Svg$Attributes$markerWidth" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"markerWidth")]);
    G_SVGATTR_MASK "$Svg$Attributes$mask" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"mask")]);
    G_SVGATTR_MASKCONTENTUNITS "$Svg$Attributes$maskContentUnits" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"maskContentUnits")]);
    G_SVGATTR_MASKUNITS "$Svg$Attributes$maskUnits" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"maskUnits")]);
    G_SVGATTR_MATHEMATICAL "$Svg$Attributes$mathematical" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"mathematical")]);
    G_SVGATTR_MAX "$Svg$Attributes$max" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"max")]);
    G_SVGATTR_MEDIA "$Svg$Attributes$media" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"media")]);
    G_SVGATTR_METHOD "$Svg$Attributes$method" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"method")]);
    G_SVGATTR_MIN "$Svg$Attributes$min" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"min")]);
    G_SVGATTR_MODE "$Svg$Attributes$mode" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"mode")]);
    G_SVGATTR_NAME "$Svg$Attributes$name" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"name")]);
    G_SVGATTR_NUMOCTAVES "$Svg$Attributes$numOctaves" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"numOctaves")]);
    G_SVGATTR_OFFSET "$Svg$Attributes$offset" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"offset")]);
    G_SVGATTR_OPACITY "$Svg$Attributes$opacity" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"opacity")]);
    G_SVGATTR_OPERATOR "$Svg$Attributes$operator" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"operator")]);
    G_SVGATTR_ORDER "$Svg$Attributes$order" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"order")]);
    G_SVGATTR_ORIENT "$Svg$Attributes$orient" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"orient")]);
    G_SVGATTR_ORIENTATION "$Svg$Attributes$orientation" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"orientation")]);
    G_SVGATTR_ORIGIN "$Svg$Attributes$origin" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"origin")]);
    G_SVGATTR_OVERFLOW "$Svg$Attributes$overflow" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"overflow")]);
    G_SVGATTR_OVERLINEPOSITION "$Svg$Attributes$overlinePosition" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"overline-position")]);
    G_SVGATTR_OVERLINETHICKNESS "$Svg$Attributes$overlineThickness" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"overline-thickness")]);
    G_SVGATTR_PANOSE1 "$Svg$Attributes$panose1" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"panose-1")]);
    G_SVGATTR_PATH "$Svg$Attributes$path" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"path")]);
    G_SVGATTR_PATHLENGTH "$Svg$Attributes$pathLength" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"pathLength")]);
    G_SVGATTR_PATTERNCONTENTUNITS "$Svg$Attributes$patternContentUnits" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"patternContentUnits")]);
    G_SVGATTR_PATTERNTRANSFORM "$Svg$Attributes$patternTransform" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"patternTransform")]);
    G_SVGATTR_PATTERNUNITS "$Svg$Attributes$patternUnits" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"patternUnits")]);
    G_SVGATTR_POINTORDER "$Svg$Attributes$pointOrder" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"point-order")]);
    G_SVGATTR_POINTEREVENTS "$Svg$Attributes$pointerEvents" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"pointer-events")]);
    G_SVGATTR_POINTS "$Svg$Attributes$points" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"points")]);
    G_SVGATTR_POINTSATX "$Svg$Attributes$pointsAtX" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"pointsAtX")]);
    G_SVGATTR_POINTSATY "$Svg$Attributes$pointsAtY" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"pointsAtY")]);
    G_SVGATTR_POINTSATZ "$Svg$Attributes$pointsAtZ" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"pointsAtZ")]);
    G_SVGATTR_PRESERVEALPHA "$Svg$Attributes$preserveAlpha" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"preserveAlpha")]);
    G_SVGATTR_PRESERVEASPECTRATIO "$Svg$Attributes$preserveAspectRatio" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"preserveAspectRatio")]);
    G_SVGATTR_PRIMITIVEUNITS "$Svg$Attributes$primitiveUnits" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"primitiveUnits")]);
    G_SVGATTR_R "$Svg$Attributes$r" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"r")]);
    G_SVGATTR_RADIUS "$Svg$Attributes$radius" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"radius")]);
    G_SVGATTR_REFX "$Svg$Attributes$refX" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"refX")]);
    G_SVGATTR_REFY "$Svg$Attributes$refY" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"refY")]);
    G_SVGATTR_RENDERINGINTENT "$Svg$Attributes$renderingIntent" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"rendering-intent")]);
    G_SVGATTR_REPEATCOUNT "$Svg$Attributes$repeatCount" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"repeatCount")]);
    G_SVGATTR_REPEATDUR "$Svg$Attributes$repeatDur" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"repeatDur")]);
    G_SVGATTR_REQUIREDEXTENSIONS "$Svg$Attributes$requiredExtensions" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"requiredExtensions")]);
    G_SVGATTR_REQUIREDFEATURES "$Svg$Attributes$requiredFeatures" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"requiredFeatures")]);
    G_SVGATTR_RESTART "$Svg$Attributes$restart" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"restart")]);
    G_SVGATTR_RESULT "$Svg$Attributes$result" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"result")]);
    G_SVGATTR_ROTATE "$Svg$Attributes$rotate" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"rotate")]);
    G_SVGATTR_RX "$Svg$Attributes$rx" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"rx")]);
    G_SVGATTR_RY "$Svg$Attributes$ry" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"ry")]);
    G_SVGATTR_SCALE "$Svg$Attributes$scale" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"scale")]);
    G_SVGATTR_SEED "$Svg$Attributes$seed" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"seed")]);
    G_SVGATTR_SHAPERENDERING "$Svg$Attributes$shapeRendering" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"shape-rendering")]);
    G_SVGATTR_SLOPE "$Svg$Attributes$slope" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"slope")]);
    G_SVGATTR_SPACING "$Svg$Attributes$spacing" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"spacing")]);
    G_SVGATTR_SPECULARCONSTANT "$Svg$Attributes$specularConstant" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"specularConstant")]);
    G_SVGATTR_SPECULAREXPONENT "$Svg$Attributes$specularExponent" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"specularExponent")]);
    G_SVGATTR_SPEED "$Svg$Attributes$speed" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"speed")]);
    G_SVGATTR_SPREADMETHOD "$Svg$Attributes$spreadMethod" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"spreadMethod")]);
    G_SVGATTR_STARTOFFSET "$Svg$Attributes$startOffset" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"startOffset")]);
    G_SVGATTR_STDDEVIATION "$Svg$Attributes$stdDeviation" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"stdDeviation")]);
    G_SVGATTR_STEMH "$Svg$Attributes$stemh" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"stemh")]);
    G_SVGATTR_STEMV "$Svg$Attributes$stemv" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"stemv")]);
    G_SVGATTR_STITCHTILES "$Svg$Attributes$stitchTiles" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"stitchTiles")]);
    G_SVGATTR_STOPCOLOR "$Svg$Attributes$stopColor" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"stop-color")]);
    G_SVGATTR_STOPOPACITY "$Svg$Attributes$stopOpacity" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"stop-opacity")]);
    G_SVGATTR_STRIKETHROUGHPOSITION "$Svg$Attributes$strikethroughPosition" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"strikethrough-position")]);
    G_SVGATTR_STRIKETHROUGHTHICKNESS "$Svg$Attributes$strikethroughThickness" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"strikethrough-thickness")]);
    G_SVGATTR_STRING "$Svg$Attributes$string" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"string")]);
    G_SVGATTR_STROKE "$Svg$Attributes$stroke" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"stroke")]);
    G_SVGATTR_STROKEDASHARRAY "$Svg$Attributes$strokeDasharray" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"stroke-dasharray")]);
    G_SVGATTR_STROKEDASHOFFSET "$Svg$Attributes$strokeDashoffset" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"stroke-dashoffset")]);
    G_SVGATTR_STROKELINECAP "$Svg$Attributes$strokeLinecap" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"stroke-linecap")]);
    G_SVGATTR_STROKELINEJOIN "$Svg$Attributes$strokeLinejoin" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"stroke-linejoin")]);
    G_SVGATTR_STROKEMITERLIMIT "$Svg$Attributes$strokeMiterlimit" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"stroke-miterlimit")]);
    G_SVGATTR_STROKEOPACITY "$Svg$Attributes$strokeOpacity" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"stroke-opacity")]);
    G_SVGATTR_STROKEWIDTH "$Svg$Attributes$strokeWidth" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"stroke-width")]);
    G_SVGATTR_STYLE "$Svg$Attributes$style" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"style")]);
    G_SVGATTR_SURFACESCALE "$Svg$Attributes$surfaceScale" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"surfaceScale")]);
    G_SVGATTR_SYSTEMLANGUAGE "$Svg$Attributes$systemLanguage" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"systemLanguage")]);
    G_SVGATTR_TABLEVALUES "$Svg$Attributes$tableValues" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"tableValues")]);
    G_SVGATTR_TARGET "$Svg$Attributes$target" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"target")]);
    G_SVGATTR_TARGETX "$Svg$Attributes$targetX" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"targetX")]);
    G_SVGATTR_TARGETY "$Svg$Attributes$targetY" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"targetY")]);
    G_SVGATTR_TEXTANCHOR "$Svg$Attributes$textAnchor" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"text-anchor")]);
    G_SVGATTR_TEXTDECORATION "$Svg$Attributes$textDecoration" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"text-decoration")]);
    G_SVGATTR_TEXTLENGTH "$Svg$Attributes$textLength" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"textLength")]);
    G_SVGATTR_TEXTRENDERING "$Svg$Attributes$textRendering" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"text-rendering")]);
    G_SVGATTR_TITLE "$Svg$Attributes$title" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"title")]);
    G_SVGATTR_TO "$Svg$Attributes$to" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"to")]);
    G_SVGATTR_TRANSFORM "$Svg$Attributes$transform" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"transform")]);
    G_SVGATTR_TYPE_ "$Svg$Attributes$type_" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"type")]);
    G_SVGATTR_U1 "$Svg$Attributes$u1" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"u1")]);
    G_SVGATTR_U2 "$Svg$Attributes$u2" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"u2")]);
    G_SVGATTR_UNDERLINEPOSITION "$Svg$Attributes$underlinePosition" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"underline-position")]);
    G_SVGATTR_UNDERLINETHICKNESS "$Svg$Attributes$underlineThickness" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"underline-thickness")]);
    G_SVGATTR_UNICODE "$Svg$Attributes$unicode" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"unicode")]);
    G_SVGATTR_UNICODEBIDI "$Svg$Attributes$unicodeBidi" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"unicode-bidi")]);
    G_SVGATTR_UNICODERANGE "$Svg$Attributes$unicodeRange" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"unicode-range")]);
    G_SVGATTR_UNITSPEREM "$Svg$Attributes$unitsPerEm" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"units-per-em")]);
    G_SVGATTR_VALPHABETIC "$Svg$Attributes$vAlphabetic" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"v-alphabetic")]);
    G_SVGATTR_VHANGING "$Svg$Attributes$vHanging" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"v-hanging")]);
    G_SVGATTR_VIDEOGRAPHIC "$Svg$Attributes$vIdeographic" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"v-ideographic")]);
    G_SVGATTR_VMATHEMATICAL "$Svg$Attributes$vMathematical" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"v-mathematical")]);
    G_SVGATTR_VALUES "$Svg$Attributes$values" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"values")]);
    G_SVGATTR_VERSION "$Svg$Attributes$version" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"version")]);
    G_SVGATTR_VERTADVY "$Svg$Attributes$vertAdvY" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"vert-adv-y")]);
    G_SVGATTR_VERTORIGINX "$Svg$Attributes$vertOriginX" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"vert-origin-x")]);
    G_SVGATTR_VERTORIGINY "$Svg$Attributes$vertOriginY" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"vert-origin-y")]);
    G_SVGATTR_VIEWBOX "$Svg$Attributes$viewBox" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"viewBox")]);
    G_SVGATTR_VIEWTARGET "$Svg$Attributes$viewTarget" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"viewTarget")]);
    G_SVGATTR_VISIBILITY "$Svg$Attributes$visibility" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"visibility")]);
    G_SVGATTR_WIDTH "$Svg$Attributes$width" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"width")]);
    G_SVGATTR_WIDTHS "$Svg$Attributes$widths" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"widths")]);
    G_SVGATTR_WORDSPACING "$Svg$Attributes$wordSpacing" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"word-spacing")]);
    G_SVGATTR_WRITINGMODE "$Svg$Attributes$writingMode" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"writing-mode")]);
    G_SVGATTR_X "$Svg$Attributes$x" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"x")]);
    G_SVGATTR_X1 "$Svg$Attributes$x1" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"x1")]);
    G_SVGATTR_X2 "$Svg$Attributes$x2" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"x2")]);
    G_SVGATTR_XCHANNELSELECTOR "$Svg$Attributes$xChannelSelector" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"xChannelSelector")]);
    G_SVGATTR_XHEIGHT "$Svg$Attributes$xHeight" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"x-height")]);
    G_SVGATTR_XLINKACTUATE "$Svg$Attributes$xlinkActuate" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"xlink:actuate")]);
    G_SVGATTR_XLINKARCROLE "$Svg$Attributes$xlinkArcrole" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"xlink:arcrole")]);
    G_SVGATTR_XLINKHREF "$Svg$Attributes$xlinkHref" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"xlink:href")]);
    G_SVGATTR_XLINKROLE "$Svg$Attributes$xlinkRole" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"xlink:role")]);
    G_SVGATTR_XLINKSHOW "$Svg$Attributes$xlinkShow" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"xlink:show")]);
    G_SVGATTR_XLINKTITLE "$Svg$Attributes$xlinkTitle" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"xlink:title")]);
    G_SVGATTR_XLINKTYPE "$Svg$Attributes$xlinkType" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"xlink:type")]);
    G_SVGATTR_XMLBASE "$Svg$Attributes$xmlBase" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"xml:base")]);
    G_SVGATTR_XMLLANG "$Svg$Attributes$xmlLang" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"xml:lang")]);
    G_SVGATTR_XMLSPACE "$Svg$Attributes$xmlSpace" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"xml:space")]);
    G_SVGATTR_Y "$Svg$Attributes$y" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"y")]);
    G_SVGATTR_Y1 "$Svg$Attributes$y1" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"y1")]);
    G_SVGATTR_Y2 "$Svg$Attributes$y2" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"y2")]);
    G_SVGATTR_YCHANNELSELECTOR "$Svg$Attributes$yChannelSelector" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"yChannelSelector")]);
    G_SVGATTR_Z "$Svg$Attributes$z" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"z")]);
    G_SVGATTR_ZOOMANDPAN "$Svg$Attributes$zoomAndPan" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"zoomAndPan")]);
    G_HTMLTAG_DIV "$Html$div" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"div")]);
    G_HTMLTAG_SPAN "$Html$span" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"span")]);
    G_HTMLTAG_P "$Html$p" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"p")]);
    G_HTMLTAG_A "$Html$a" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"a")]);
    G_HTMLTAG_IMG "$Html$img" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"img")]);
    G_HTMLTAG_BR "$Html$br" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"br")]);
    G_HTMLTAG_HR "$Html$hr" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"hr")]);
    G_HTMLTAG_PRE "$Html$pre" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"pre")]);
    G_HTMLTAG_CODE "$Html$code" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"code")]);
    G_HTMLTAG_EM "$Html$em" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"em")]);
    G_HTMLTAG_STRONG "$Html$strong" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"strong")]);
    G_HTMLTAG_I "$Html$i" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"i")]);
    G_HTMLTAG_B "$Html$b" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"b")]);
    G_HTMLTAG_U "$Html$u" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"u")]);
    G_HTMLTAG_SUB "$Html$sub" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"sub")]);
    G_HTMLTAG_SUP "$Html$sup" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"sup")]);
    G_HTMLTAG_H1 "$Html$h1" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"h1")]);
    G_HTMLTAG_H2 "$Html$h2" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"h2")]);
    G_HTMLTAG_H3 "$Html$h3" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"h3")]);
    G_HTMLTAG_H4 "$Html$h4" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"h4")]);
    G_HTMLTAG_H5 "$Html$h5" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"h5")]);
    G_HTMLTAG_H6 "$Html$h6" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"h6")]);
    G_HTMLTAG_UL "$Html$ul" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"ul")]);
    G_HTMLTAG_OL "$Html$ol" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"ol")]);
    G_HTMLTAG_LI "$Html$li" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"li")]);
    G_HTMLTAG_DL "$Html$dl" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"dl")]);
    G_HTMLTAG_DT "$Html$dt" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"dt")]);
    G_HTMLTAG_DD "$Html$dd" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"dd")]);
    G_HTMLTAG_TABLE "$Html$table" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"table")]);
    G_HTMLTAG_CAPTION "$Html$caption" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"caption")]);
    G_HTMLTAG_THEAD "$Html$thead" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"thead")]);
    G_HTMLTAG_TBODY "$Html$tbody" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"tbody")]);
    G_HTMLTAG_TFOOT "$Html$tfoot" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"tfoot")]);
    G_HTMLTAG_TR "$Html$tr" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"tr")]);
    G_HTMLTAG_TD "$Html$td" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"td")]);
    G_HTMLTAG_TH "$Html$th" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"th")]);
    G_HTMLTAG_FORM "$Html$form" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"form")]);
    G_HTMLTAG_FIELDSET "$Html$fieldset" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"fieldset")]);
    G_HTMLTAG_LEGEND "$Html$legend" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"legend")]);
    G_HTMLTAG_LABEL "$Html$label" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"label")]);
    G_HTMLTAG_INPUT "$Html$input" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"input")]);
    G_HTMLTAG_TEXTAREA "$Html$textarea" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"textarea")]);
    G_HTMLTAG_BUTTON "$Html$button" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"button")]);
    G_HTMLTAG_SELECT "$Html$select" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"select")]);
    G_HTMLTAG_OPTION "$Html$option" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"option")]);
    G_HTMLTAG_SECTION "$Html$section" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"section")]);
    G_HTMLTAG_HEADER "$Html$header" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"header")]);
    G_HTMLTAG_FOOTER "$Html$footer" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"footer")]);
    G_HTMLTAG_NAV "$Html$nav" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"nav")]);
    G_HTMLTAG_ARTICLE "$Html$article" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"article")]);
    G_HTMLTAG_ASIDE "$Html$aside" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"aside")]);
    G_HTMLTAG_MAIN_ "$Html$main_" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"main")]);
    G_HTMLTAG_FIGURE "$Html$figure" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"figure")]);
    G_HTMLTAG_FIGCAPTION "$Html$figcaption" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"figcaption")]);
    G_HTMLTAG_BLOCKQUOTE "$Html$blockquote" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"blockquote")]);
    G_HTMLTAG_IFRAME "$Html$iframe" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"iframe")]);
    G_HTMLTAG_CANVAS "$Html$canvas" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"canvas")]);
    G_HTMLTAG_AUDIO "$Html$audio" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"audio")]);
    G_HTMLTAG_VIDEO "$Html$video" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"video")]);
    G_HTMLTAG_SOURCE "$Html$source" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"source")]);
    G_HTMLTAG_SMALL "$Html$small" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"small")]);
    G_HTMLTAG_CITE "$Html$cite" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"cite")]);
    G_HTMLTAG_DETAILS "$Html$details" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"details")]);
    G_HTMLTAG_SUMMARY "$Html$summary" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"summary")]);
    G_HTMLTAG_ABBR "$Html$abbr" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"abbr")]);
    G_HTMLTAG_ADDRESS "$Html$address" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"address")]);
    G_HTMLTAG_MARK "$Html$mark" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"mark")]);
    G_HTMLTAG_METER "$Html$meter" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"meter")]);
    G_HTMLTAG_PROGRESS "$Html$progress" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"progress")]);
    G_HTMLTAG_OUTPUT "$Html$output" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"output")]);
    G_HTMLTAG_DATALIST "$Html$datalist" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"datalist")]);
    G_HTMLTAG_OPTGROUP "$Html$optgroup" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"optgroup")]);
    G_HTMLTAG_S "$Html$s" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"s")]);
    G_HTMLTAG_Q "$Html$q" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"q")]);
    G_HTMLTAG_DEL "$Html$del" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"del")]);
    G_HTMLTAG_INS "$Html$ins" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"ins")]);
    G_HTMLTAG_COL "$Html$col" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"col")]);
    G_HTMLTAG_COLGROUP "$Html$colgroup" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"colgroup")]);
    G_HTMLTAG_TRACK "$Html$track" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"track")]);
    G_HTMLTAG_EMBED "$Html$embed" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"embed")]);
    G_HTMLTAG_OBJECT "$Html$object" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"object")]);
    G_HTMLTAG_PARAM "$Html$param" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"param")]);
    G_HTMLTAG_MATH "$Html$math" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"math")]);
    G_HTMLTAG_DFN "$Html$dfn" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"dfn")]);
    G_HTMLTAG_TIME "$Html$time" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"time")]);
    G_HTMLTAG_VAR "$Html$var" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"var")]);
    G_HTMLTAG_SAMP "$Html$samp" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"samp")]);
    G_HTMLTAG_KBD "$Html$kbd" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"kbd")]);
    G_HTMLTAG_RUBY "$Html$ruby" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"ruby")]);
    G_HTMLTAG_RT "$Html$rt" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"rt")]);
    G_HTMLTAG_RP "$Html$rp" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"rp")]);
    G_HTMLTAG_BDI "$Html$bdi" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"bdi")]);
    G_HTMLTAG_BDO "$Html$bdo" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"bdo")]);
    G_HTMLTAG_WBR "$Html$wbr" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"wbr")]);
    G_HTMLTAG_MENU "$Html$menu" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"menu")]);
    G_HTMLTAG_MENUITEM "$Html$menuitem" = closure(vdom_node3 as *const (), 3, &[mkstr_copy(b"menuitem")]);
    G_HTMLATTR_CLASS "$Html$Attributes$class" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"className")]);
    G_HTMLATTR_ID "$Html$Attributes$id" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"id")]);
    G_HTMLATTR_TITLE "$Html$Attributes$title" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"title")]);
    G_HTMLATTR_HREF "$Html$Attributes$href" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"href")]);
    G_HTMLATTR_SRC "$Html$Attributes$src" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"src")]);
    G_HTMLATTR_ALT "$Html$Attributes$alt" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"alt")]);
    G_HTMLATTR_NAME "$Html$Attributes$name" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"name")]);
    G_HTMLATTR_PLACEHOLDER "$Html$Attributes$placeholder" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"placeholder")]);
    G_HTMLATTR_VALUE "$Html$Attributes$value" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"value")]);
    G_HTMLATTR_TYPE_ "$Html$Attributes$type_" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"type")]);
    G_HTMLATTR_DRAGGABLE "$Html$Attributes$draggable" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"draggable")]);
    G_HTMLATTR_FOR "$Html$Attributes$for" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"htmlFor")]);
    G_HTMLATTR_ACTION "$Html$Attributes$action" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"action")]);
    G_HTMLATTR_METHOD "$Html$Attributes$method" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"method")]);
    G_HTMLATTR_TARGET "$Html$Attributes$target" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"target")]);
    G_HTMLATTR_REL "$Html$Attributes$rel" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"rel")]);
    G_HTMLATTR_WRAP "$Html$Attributes$wrap" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"wrap")]);
    G_HTMLATTR_ACCEPT "$Html$Attributes$accept" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"accept")]);
    G_HTMLATTR_LIST "$Html$Attributes$list" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"list")]);
    G_HTMLATTR_MAX "$Html$Attributes$max" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"max")]);
    G_HTMLATTR_MIN "$Html$Attributes$min" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"min")]);
    G_HTMLATTR_STEP "$Html$Attributes$step" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"step")]);
    G_HTMLATTR_PATTERN "$Html$Attributes$pattern" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"pattern")]);
    G_HTMLATTR_LANG "$Html$Attributes$lang" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"lang")]);
    G_HTMLATTR_DIR "$Html$Attributes$dir" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"dir")]);
    G_HTMLATTR_DOWNLOAD "$Html$Attributes$download" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"download")]);
    G_HTMLATTR_HREFLANG "$Html$Attributes$hreflang" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"hreflang")]);
    G_HTMLATTR_MEDIA "$Html$Attributes$media" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"media")]);
    G_HTMLATTR_PING "$Html$Attributes$ping" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"ping")]);
    G_HTMLATTR_USEMAP "$Html$Attributes$usemap" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"useMap")]);
    G_HTMLATTR_SHAPE "$Html$Attributes$shape" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"shape")]);
    G_HTMLATTR_COORDS "$Html$Attributes$coords" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"coords")]);
    G_HTMLATTR_ENCTYPE "$Html$Attributes$enctype" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"enctype")]);
    G_HTMLATTR_DATETIME "$Html$Attributes$datetime" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"datetime")]);
    G_HTMLATTR_CHARSET "$Html$Attributes$charset" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"charset")]);
    G_HTMLATTR_CONTENT "$Html$Attributes$content" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"content")]);
    G_HTMLATTR_HTTPEQUIV "$Html$Attributes$httpEquiv" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"http-equiv")]);
    G_HTMLATTR_POSTER "$Html$Attributes$poster" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"poster")]);
    G_HTMLATTR_KIND "$Html$Attributes$kind" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"kind")]);
    G_HTMLATTR_SRCLANG "$Html$Attributes$srclang" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"srclang")]);
    G_HTMLATTR_SANDBOX "$Html$Attributes$sandbox" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"sandbox")]);
    G_HTMLATTR_SRCDOC "$Html$Attributes$srcdoc" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"srcdoc")]);
    G_HTMLATTR_MANIFEST "$Html$Attributes$manifest" = closure(attr_attribute2 as *const (), 2, &[mkstr_copy(b"manifest")]);
    G_HTMLATTR_HEADERS "$Html$Attributes$headers" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"headers")]);
    G_HTMLATTR_SCOPE "$Html$Attributes$scope" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"scope")]);
    G_HTMLATTR_ACCESSKEY "$Html$Attributes$accesskey" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"accessKey")]);
    G_HTMLATTR_CITE "$Html$Attributes$cite" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"cite")]);
    G_HTMLATTR_ALIGN "$Html$Attributes$align" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"align")]);
    G_HTMLATTR_ACCEPTCHARSET "$Html$Attributes$acceptCharset" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"acceptCharset")]);
    G_HTMLATTR_CHECKED "$Html$Attributes$checked" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"checked")]);
    G_HTMLATTR_SELECTED "$Html$Attributes$selected" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"selected")]);
    G_HTMLATTR_DISABLED "$Html$Attributes$disabled" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"disabled")]);
    G_HTMLATTR_HIDDEN "$Html$Attributes$hidden" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"hidden")]);
    G_HTMLATTR_READONLY "$Html$Attributes$readonly" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"readOnly")]);
    G_HTMLATTR_REQUIRED "$Html$Attributes$required" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"required")]);
    G_HTMLATTR_AUTOFOCUS "$Html$Attributes$autofocus" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"autofocus")]);
    G_HTMLATTR_CONTENTEDITABLE "$Html$Attributes$contenteditable" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"contentEditable")]);
    G_HTMLATTR_AUTOPLAY "$Html$Attributes$autoplay" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"autoplay")]);
    G_HTMLATTR_CONTROLS "$Html$Attributes$controls" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"controls")]);
    G_HTMLATTR_LOOP "$Html$Attributes$loop" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"loop")]);
    G_HTMLATTR_MULTIPLE "$Html$Attributes$multiple" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"multiple")]);
    G_HTMLATTR_NOVALIDATE "$Html$Attributes$novalidate" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"noValidate")]);
    G_HTMLATTR_SPELLCHECK "$Html$Attributes$spellcheck" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"spellcheck")]);
    G_HTMLATTR_AUTOCOMPLETE "$Html$Attributes$autocomplete" = closure(attr_autocomplete1 as *const (), 1, &[]);
    G_HTMLATTR_ISMAP "$Html$Attributes$ismap" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"isMap")]);
    G_HTMLATTR_DEFAULT "$Html$Attributes$default" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"default")]);
    G_HTMLATTR_ROWS "$Html$Attributes$rows" = closure(attr_int_str2 as *const (), 2, &[mkstr_copy(b"rows")]);
    G_HTMLATTR_COLS "$Html$Attributes$cols" = closure(attr_int_str2 as *const (), 2, &[mkstr_copy(b"cols")]);
    G_HTMLATTR_COLSPAN "$Html$Attributes$colspan" = closure(attr_int_str2 as *const (), 2, &[mkstr_copy(b"colspan")]);
    G_HTMLATTR_ROWSPAN "$Html$Attributes$rowspan" = closure(attr_int_str2 as *const (), 2, &[mkstr_copy(b"rowspan")]);
    G_HTMLATTR_TABINDEX "$Html$Attributes$tabindex" = closure(attr_int_str2 as *const (), 2, &[mkstr_copy(b"tabIndex")]);
    G_HTMLATTR_SIZE "$Html$Attributes$size" = closure(attr_int_str2 as *const (), 2, &[mkstr_copy(b"size")]);
    G_HTMLATTR_MAXLENGTH "$Html$Attributes$maxlength" = closure(attr_int_str2 as *const (), 2, &[mkstr_copy(b"maxlength")]);
    G_HTMLATTR_MINLENGTH "$Html$Attributes$minlength" = closure(attr_int_str2 as *const (), 2, &[mkstr_copy(b"minLength")]);
    G_HTMLATTR_HEIGHT "$Html$Attributes$height" = closure(attr_int_str2 as *const (), 2, &[mkstr_copy(b"height")]);
    G_HTMLATTR_WIDTH "$Html$Attributes$width" = closure(attr_int_str2 as *const (), 2, &[mkstr_copy(b"width")]);
    G_HTMLATTR_START "$Html$Attributes$start" = closure(attr_property2 as *const (), 2, &[mkstr_copy(b"start")]);

}

kernel_fns! {
    // elm/html + elm/virtual-dom core (non-baked; all arguments come from the
    // caller). Per-tag/attr helpers live in `baked_globals!` above.
    G_HTML_TEXT "$Html$text" vdom_text1, 1;
    G_VDOM_TEXT "$VirtualDom$text" vdom_text1, 1;
    G_SVG_TEXT "$Svg$text" vdom_text1, 1;
    G_HTML_NODE "$Html$node" vdom_node3, 3;
    G_VDOM_NODE "$VirtualDom$node" vdom_node3, 3;
    G_SVG_NODE "$Svg$node" vdom_node_ns3, 3;
    G_VDOM_NODENS "$VirtualDom$nodeNS" vdom_node_ns4, 4;
    G_HTML_MAP "$Html$map" vdom_map2, 2;
    G_VDOM_MAP "$VirtualDom$map" vdom_map2, 2;
    G_SVG_MAP "$Svg$map" vdom_map2, 2;
    G_HTMLKEYED_NODE "$Html$Keyed$node" vdom_keyed3, 3;
    G_VDOM_KEYEDNODE "$VirtualDom$keyedNode" vdom_keyed3, 3;
    G_VDOM_KEYEDNODENS "$VirtualDom$keyedNodeNS" vdom_keyed_ns4, 4;
    G_HTMLATTR_STYLE "$Html$Attributes$style" attr_style2, 2;
    G_VDOM_STYLE "$VirtualDom$style" attr_style2, 2;
    G_HTMLATTR_ATTRIBUTE "$Html$Attributes$attribute" attr_attribute2, 2;
    G_VDOM_ATTRIBUTE "$VirtualDom$attribute" attr_attribute2, 2;
    G_HTMLATTR_PROPERTY "$Html$Attributes$property" attr_property2, 2;
    G_VDOM_PROPERTY "$VirtualDom$property" attr_property2, 2;
    G_HTMLATTR_CLASSLIST "$Html$Attributes$classList" attr_class_list1, 1;
    G_HTMLATTR_MAP "$Html$Attributes$map" attr_map2, 2;
    G_VDOM_MAPATTRIBUTE "$VirtualDom$mapAttribute" attr_map2, 2;
    G_VDOM_ON "$VirtualDom$on" vdom_on2, 2;
    G_VDOM_LAZY "$VirtualDom$lazy" vdom_lazy2, 2;
    G_VDOM_LAZY2 "$VirtualDom$lazy2" vdom_lazy3, 3;
    G_VDOM_LAZY3 "$VirtualDom$lazy3" vdom_lazy4, 4;
    G_VDOM_LAZY4 "$VirtualDom$lazy4" vdom_lazy5, 5;
    G_VDOM_LAZY5 "$VirtualDom$lazy5" vdom_lazy6, 6;
    G_VDOM_LAZY6 "$VirtualDom$lazy6" vdom_lazy7, 7;
    G_VDOM_LAZY7 "$VirtualDom$lazy7" vdom_lazy8, 8;
    G_VDOM_LAZY8 "$VirtualDom$lazy8" vdom_lazy9, 9;
    G_HTMLLAZY_LAZY "$Html$Lazy$lazy" vdom_lazy2, 2;
    G_HTMLLAZY_LAZY2 "$Html$Lazy$lazy2" vdom_lazy3, 3;
    G_HTMLLAZY_LAZY3 "$Html$Lazy$lazy3" vdom_lazy4, 4;
    G_HTMLLAZY_LAZY4 "$Html$Lazy$lazy4" vdom_lazy5, 5;
    G_HTMLLAZY_LAZY5 "$Html$Lazy$lazy5" vdom_lazy6, 6;
    G_HTMLLAZY_LAZY6 "$Html$Lazy$lazy6" vdom_lazy7, 7;
    G_HTMLLAZY_LAZY7 "$Html$Lazy$lazy7" vdom_lazy8, 8;
    G_HTMLLAZY_LAZY8 "$Html$Lazy$lazy8" vdom_lazy9, 9;
    // Http pure builders back the bundled `Http` effect module's delegating
    // `Elm.Kernel.Http.*` calls (source in builtin_src/Http.elm). get/post/
    // request/riskyRequest are real Elm now (they build `command (Request ...)`
    // leaves); native has no HTTP client, so `toTask`/`task` never complete.
    G_HTTP_HEADER "$Elm$Kernel$Http$header" http_header2, 2;
    G_HTTP_STRINGBODY "$Elm$Kernel$Http$stringBody" http_string_body2, 2;
    G_HTTP_JSONBODY "$Elm$Kernel$Http$jsonBody" http_json_body1, 1;
    G_HTTP_BYTESBODY "$Elm$Kernel$Http$bytesBody" http_bytes_body2, 2;
    G_HTTP_FILEBODY "$Elm$Kernel$Http$fileBody" http_file_body1, 1;
    G_HTTP_MULTIPARTBODY "$Elm$Kernel$Http$multipartBody" http_multipart_body1, 1;
    G_HTTP_STRINGPART "$Elm$Kernel$Http$stringPart" http_string_part2, 2;
    G_HTTP_FILEPART "$Elm$Kernel$Http$filePart" http_file_part2, 2;
    G_HTTP_BYTESPART "$Elm$Kernel$Http$bytesPart" http_bytes_part3, 3;
    G_HTTP_EXPECTSTRING "$Elm$Kernel$Http$expectString" http_expect_string1, 1;
    G_HTTP_EXPECTWHATEVER "$Elm$Kernel$Http$expectWhatever" http_expect_whatever1, 1;
    G_HTTP_EXPECTJSON "$Elm$Kernel$Http$expectJson" http_expect_json2, 2;
    G_HTTP_EXPECTBYTES "$Elm$Kernel$Http$expectBytes" http_expect_bytes2, 2;
    G_HTTP_EXPECTSTRINGRESPONSE "$Elm$Kernel$Http$expectStringResponse" http_expect_string_response2, 2;
    G_HTTP_EXPECTBYTESRESPONSE "$Elm$Kernel$Http$expectBytesResponse" http_expect_bytes_response2, 2;
    G_HTTP_STRINGRESOLVER "$Elm$Kernel$Http$stringResolver" http_string_resolver1, 1;
    G_HTTP_BYTESRESOLVER "$Elm$Kernel$Http$bytesResolver" http_string_resolver1, 1;
    G_HTTP_MAPEXPECT "$Elm$Kernel$Http$mapExpect" http_map_expect2, 2;
    G_HTTP_TASK "$Elm$Kernel$Http$task" http_task1, 1;
    G_HTTP_TOTASK "$Elm$Kernel$Http$toTask" http_to_task3, 3;
    G_DOM_GETELEMENT "$Browser$Dom$getElement" dom_get_element1, 1;
    G_DOM_SETVIEWPORTOF "$Browser$Dom$setViewportOf" dom_set_viewport_of3, 3;
    G_WEBGL_ENTITY "$Elm$Kernel$WebGL$entity" webgl_entity5, 5;
    G_WEBGL_TOHTML "$Elm$Kernel$WebGL$toHtml" webgl_to_html3, 3;
    G_WEBGL_ENABLEALPHA "$Elm$Kernel$WebGL$enableAlpha" webgl_enable2, 2;
    G_WEBGL_ENABLEANTIALIAS "$Elm$Kernel$WebGL$enableAntialias" webgl_enable2, 2;
    G_WEBGL_ENABLEBLEND "$Elm$Kernel$WebGL$enableBlend" webgl_enable2, 2;
    G_WEBGL_ENABLECLEARCOLOR "$Elm$Kernel$WebGL$enableClearColor" webgl_enable2, 2;
    G_WEBGL_ENABLECOLORMASK "$Elm$Kernel$WebGL$enableColorMask" webgl_enable2, 2;
    G_WEBGL_ENABLECULLFACE "$Elm$Kernel$WebGL$enableCullFace" webgl_enable2, 2;
    G_WEBGL_ENABLEDEPTH "$Elm$Kernel$WebGL$enableDepth" webgl_enable2, 2;
    G_WEBGL_ENABLEDEPTHTEST "$Elm$Kernel$WebGL$enableDepthTest" webgl_enable2, 2;
    G_WEBGL_ENABLEPOLYGONOFFSET "$Elm$Kernel$WebGL$enablePolygonOffset" webgl_enable2, 2;
    G_WEBGL_ENABLEPRESERVEDRAWINGBUFFER "$Elm$Kernel$WebGL$enablePreserveDrawingBuffer" webgl_enable2, 2;
    G_WEBGL_ENABLESAMPLEALPHATOCOVERAGE "$Elm$Kernel$WebGL$enableSampleAlphaToCoverage" webgl_enable2, 2;
    G_WEBGL_ENABLESAMPLECOVERAGE "$Elm$Kernel$WebGL$enableSampleCoverage" webgl_enable2, 2;
    G_WEBGL_ENABLESCISSOR "$Elm$Kernel$WebGL$enableScissor" webgl_enable2, 2;
    G_WEBGL_ENABLESTENCIL "$Elm$Kernel$WebGL$enableStencil" webgl_enable2, 2;
    G_WEBGL_ENABLESTENCILTEST "$Elm$Kernel$WebGL$enableStencilTest" webgl_enable2, 2;
    G_TEXTURE_LOAD "$Elm$Kernel$Texture$load" texture_load6, 6;
    G_TEXTURE_SIZE "$Elm$Kernel$Texture$size" texture_size1, 1;
    G_HTMLEV_ON "$Html$Events$on" events_on2, 2;
    G_HTMLEV_STOPON "$Html$Events$stopPropagationOn" events_stop_on2, 2;
    G_HTMLEV_PREVENTON "$Html$Events$preventDefaultOn" events_prevent_on2, 2;
    G_HTMLEV_CUSTOM "$Html$Events$custom" events_custom2, 2;
    G_HTMLEV_ONCLICK "$Html$Events$onClick" events_on_click1, 1;
    G_HTMLEV_ONDBLCLICK "$Html$Events$onDoubleClick" events_on_dblclick1, 1;
    G_HTMLEV_ONMOUSEDOWN "$Html$Events$onMouseDown" events_on_mousedown1, 1;
    G_HTMLEV_ONMOUSEUP "$Html$Events$onMouseUp" events_on_mouseup1, 1;
    G_HTMLEV_ONMOUSEENTER "$Html$Events$onMouseEnter" events_on_mouseenter1, 1;
    G_HTMLEV_ONMOUSELEAVE "$Html$Events$onMouseLeave" events_on_mouseleave1, 1;
    G_HTMLEV_ONMOUSEOVER "$Html$Events$onMouseOver" events_on_mouseover1, 1;
    G_HTMLEV_ONMOUSEOUT "$Html$Events$onMouseOut" events_on_mouseout1, 1;
    G_HTMLEV_ONBLUR "$Html$Events$onBlur" events_on_blur1, 1;
    G_HTMLEV_ONFOCUS "$Html$Events$onFocus" events_on_focus1, 1;
    G_HTMLEV_ONSUBMIT "$Html$Events$onSubmit" events_on_submit1, 1;
    G_HTMLEV_ONINPUT "$Html$Events$onInput" events_on_input1, 1;
    G_HTMLEV_ONCHECK "$Html$Events$onCheck" events_on_check1, 1;

    // Test.Html introspection: reflect the vdom to elm/virtual-dom JSON.
    G_HTMLASJSON_TOJSON "$Elm$Kernel$HtmlAsJson$toJson" html_to_json, 1;
    G_HTMLASJSON_ATTRTOJSON "$Elm$Kernel$HtmlAsJson$attributeToJson" html_attribute_to_json, 1;
    G_HTMLASJSON_EVENTHANDLER "$Elm$Kernel$HtmlAsJson$eventHandler" html_event_handler, 1;
    G_HTMLASJSON_TAGGERFN "$Elm$Kernel$HtmlAsJson$taggerFunction" html_tagger_function, 1;

    G_REGEX_FROMSTRINGWITH "$Elm$Kernel$Regex$fromStringWith" regex_from_string_with, 2;
    G_REGEX_CONTAINS "$Elm$Kernel$Regex$contains" regex_contains, 2;
    G_REGEX_FINDATMOST "$Elm$Kernel$Regex$findAtMost" regex_find_at_most, 3;
    G_REGEX_SPLITATMOST "$Elm$Kernel$Regex$splitAtMost" regex_split_at_most, 3;
    G_REGEX_REPLACEATMOST "$Elm$Kernel$Regex$replaceAtMost" regex_replace_at_most, 4;

    // elm-explorations/linear-algebra (Elm.Kernel.MJS). `m4x4identity` is a
    // value, not a function — it lives in `baked_globals!`.
    G_MJS_V2 "$Elm$Kernel$MJS$v2" mjs_v2_2, 2;
    G_MJS_V2GETX "$Elm$Kernel$MJS$v2getX" mjs_v2_get_x1, 1;
    G_MJS_V2GETY "$Elm$Kernel$MJS$v2getY" mjs_v2_get_y1, 1;
    G_MJS_V2SETX "$Elm$Kernel$MJS$v2setX" mjs_v2_set_x2, 2;
    G_MJS_V2SETY "$Elm$Kernel$MJS$v2setY" mjs_v2_set_y2, 2;
    G_MJS_V2TORECORD "$Elm$Kernel$MJS$v2toRecord" mjs_v2_to_record1, 1;
    G_MJS_V2FROMRECORD "$Elm$Kernel$MJS$v2fromRecord" mjs_v2_from_record1, 1;
    G_MJS_V2ADD "$Elm$Kernel$MJS$v2add" mjs_v2_add2, 2;
    G_MJS_V2SUB "$Elm$Kernel$MJS$v2sub" mjs_v2_sub2, 2;
    G_MJS_V2NEGATE "$Elm$Kernel$MJS$v2negate" mjs_v2_negate1, 1;
    G_MJS_V2DIRECTION "$Elm$Kernel$MJS$v2direction" mjs_v2_direction2, 2;
    G_MJS_V2LENGTH "$Elm$Kernel$MJS$v2length" mjs_v2_length1, 1;
    G_MJS_V2LENGTHSQUARED "$Elm$Kernel$MJS$v2lengthSquared" mjs_v2_length_squared1, 1;
    G_MJS_V2DISTANCE "$Elm$Kernel$MJS$v2distance" mjs_v2_distance2, 2;
    G_MJS_V2DISTANCESQUARED "$Elm$Kernel$MJS$v2distanceSquared" mjs_v2_distance_squared2, 2;
    G_MJS_V2NORMALIZE "$Elm$Kernel$MJS$v2normalize" mjs_v2_normalize1, 1;
    G_MJS_V2SCALE "$Elm$Kernel$MJS$v2scale" mjs_v2_scale2, 2;
    G_MJS_V2DOT "$Elm$Kernel$MJS$v2dot" mjs_v2_dot2, 2;
    G_MJS_V3 "$Elm$Kernel$MJS$v3" mjs_v3_3, 3;
    G_MJS_V3GETX "$Elm$Kernel$MJS$v3getX" mjs_v3_get_x1, 1;
    G_MJS_V3GETY "$Elm$Kernel$MJS$v3getY" mjs_v3_get_y1, 1;
    G_MJS_V3GETZ "$Elm$Kernel$MJS$v3getZ" mjs_v3_get_z1, 1;
    G_MJS_V3SETX "$Elm$Kernel$MJS$v3setX" mjs_v3_set_x2, 2;
    G_MJS_V3SETY "$Elm$Kernel$MJS$v3setY" mjs_v3_set_y2, 2;
    G_MJS_V3SETZ "$Elm$Kernel$MJS$v3setZ" mjs_v3_set_z2, 2;
    G_MJS_V3TORECORD "$Elm$Kernel$MJS$v3toRecord" mjs_v3_to_record1, 1;
    G_MJS_V3FROMRECORD "$Elm$Kernel$MJS$v3fromRecord" mjs_v3_from_record1, 1;
    G_MJS_V3ADD "$Elm$Kernel$MJS$v3add" mjs_v3_add2, 2;
    G_MJS_V3SUB "$Elm$Kernel$MJS$v3sub" mjs_v3_sub2, 2;
    G_MJS_V3NEGATE "$Elm$Kernel$MJS$v3negate" mjs_v3_negate1, 1;
    G_MJS_V3DIRECTION "$Elm$Kernel$MJS$v3direction" mjs_v3_direction2, 2;
    G_MJS_V3LENGTH "$Elm$Kernel$MJS$v3length" mjs_v3_length1, 1;
    G_MJS_V3LENGTHSQUARED "$Elm$Kernel$MJS$v3lengthSquared" mjs_v3_length_squared1, 1;
    G_MJS_V3DISTANCE "$Elm$Kernel$MJS$v3distance" mjs_v3_distance2, 2;
    G_MJS_V3DISTANCESQUARED "$Elm$Kernel$MJS$v3distanceSquared" mjs_v3_distance_squared2, 2;
    G_MJS_V3NORMALIZE "$Elm$Kernel$MJS$v3normalize" mjs_v3_normalize1, 1;
    G_MJS_V3SCALE "$Elm$Kernel$MJS$v3scale" mjs_v3_scale2, 2;
    G_MJS_V3DOT "$Elm$Kernel$MJS$v3dot" mjs_v3_dot2, 2;
    G_MJS_V3CROSS "$Elm$Kernel$MJS$v3cross" mjs_v3_cross2, 2;
    G_MJS_V3MUL4X4 "$Elm$Kernel$MJS$v3mul4x4" mjs_v3_mul4x4_2, 2;
    G_MJS_V4 "$Elm$Kernel$MJS$v4" mjs_v4_4, 4;
    G_MJS_V4GETX "$Elm$Kernel$MJS$v4getX" mjs_v4_get_x1, 1;
    G_MJS_V4GETY "$Elm$Kernel$MJS$v4getY" mjs_v4_get_y1, 1;
    G_MJS_V4GETZ "$Elm$Kernel$MJS$v4getZ" mjs_v4_get_z1, 1;
    G_MJS_V4GETW "$Elm$Kernel$MJS$v4getW" mjs_v4_get_w1, 1;
    G_MJS_V4SETX "$Elm$Kernel$MJS$v4setX" mjs_v4_set_x2, 2;
    G_MJS_V4SETY "$Elm$Kernel$MJS$v4setY" mjs_v4_set_y2, 2;
    G_MJS_V4SETZ "$Elm$Kernel$MJS$v4setZ" mjs_v4_set_z2, 2;
    G_MJS_V4SETW "$Elm$Kernel$MJS$v4setW" mjs_v4_set_w2, 2;
    G_MJS_V4TORECORD "$Elm$Kernel$MJS$v4toRecord" mjs_v4_to_record1, 1;
    G_MJS_V4FROMRECORD "$Elm$Kernel$MJS$v4fromRecord" mjs_v4_from_record1, 1;
    G_MJS_V4ADD "$Elm$Kernel$MJS$v4add" mjs_v4_add2, 2;
    G_MJS_V4SUB "$Elm$Kernel$MJS$v4sub" mjs_v4_sub2, 2;
    G_MJS_V4NEGATE "$Elm$Kernel$MJS$v4negate" mjs_v4_negate1, 1;
    G_MJS_V4DIRECTION "$Elm$Kernel$MJS$v4direction" mjs_v4_direction2, 2;
    G_MJS_V4LENGTH "$Elm$Kernel$MJS$v4length" mjs_v4_length1, 1;
    G_MJS_V4LENGTHSQUARED "$Elm$Kernel$MJS$v4lengthSquared" mjs_v4_length_squared1, 1;
    G_MJS_V4DISTANCE "$Elm$Kernel$MJS$v4distance" mjs_v4_distance2, 2;
    G_MJS_V4DISTANCESQUARED "$Elm$Kernel$MJS$v4distanceSquared" mjs_v4_distance_squared2, 2;
    G_MJS_V4NORMALIZE "$Elm$Kernel$MJS$v4normalize" mjs_v4_normalize1, 1;
    G_MJS_V4SCALE "$Elm$Kernel$MJS$v4scale" mjs_v4_scale2, 2;
    G_MJS_V4DOT "$Elm$Kernel$MJS$v4dot" mjs_v4_dot2, 2;
    G_MJS_M4X4FROMRECORD "$Elm$Kernel$MJS$m4x4fromRecord" mjs_m4x4_from_record1, 1;
    G_MJS_M4X4TORECORD "$Elm$Kernel$MJS$m4x4toRecord" mjs_m4x4_to_record1, 1;
    G_MJS_M4X4INVERSE "$Elm$Kernel$MJS$m4x4inverse" mjs_m4x4_inverse1, 1;
    G_MJS_M4X4INVERSEORTHONORMAL "$Elm$Kernel$MJS$m4x4inverseOrthonormal" mjs_m4x4_inverse_orthonormal1, 1;
    G_MJS_M4X4MAKEFRUSTUM "$Elm$Kernel$MJS$m4x4makeFrustum" mjs_m4x4_make_frustum6, 6;
    G_MJS_M4X4MAKEPERSPECTIVE "$Elm$Kernel$MJS$m4x4makePerspective" mjs_m4x4_make_perspective4, 4;
    G_MJS_M4X4MAKEORTHO "$Elm$Kernel$MJS$m4x4makeOrtho" mjs_m4x4_make_ortho6, 6;
    G_MJS_M4X4MAKEORTHO2D "$Elm$Kernel$MJS$m4x4makeOrtho2D" mjs_m4x4_make_ortho2d4, 4;
    G_MJS_M4X4MUL "$Elm$Kernel$MJS$m4x4mul" mjs_m4x4_mul2, 2;
    G_MJS_M4X4MULAFFINE "$Elm$Kernel$MJS$m4x4mulAffine" mjs_m4x4_mul_affine2, 2;
    G_MJS_M4X4MAKEROTATE "$Elm$Kernel$MJS$m4x4makeRotate" mjs_m4x4_make_rotate2, 2;
    G_MJS_M4X4ROTATE "$Elm$Kernel$MJS$m4x4rotate" mjs_m4x4_rotate3, 3;
    G_MJS_M4X4MAKESCALE3 "$Elm$Kernel$MJS$m4x4makeScale3" mjs_m4x4_make_scale3_3, 3;
    G_MJS_M4X4MAKESCALE "$Elm$Kernel$MJS$m4x4makeScale" mjs_m4x4_make_scale1, 1;
    G_MJS_M4X4SCALE3 "$Elm$Kernel$MJS$m4x4scale3" mjs_m4x4_scale3_4, 4;
    G_MJS_M4X4SCALE "$Elm$Kernel$MJS$m4x4scale" mjs_m4x4_scale2, 2;
    G_MJS_M4X4MAKETRANSLATE3 "$Elm$Kernel$MJS$m4x4makeTranslate3" mjs_m4x4_make_translate3_3, 3;
    G_MJS_M4X4MAKETRANSLATE "$Elm$Kernel$MJS$m4x4makeTranslate" mjs_m4x4_make_translate1, 1;
    G_MJS_M4X4TRANSLATE3 "$Elm$Kernel$MJS$m4x4translate3" mjs_m4x4_translate3_4, 4;
    G_MJS_M4X4TRANSLATE "$Elm$Kernel$MJS$m4x4translate" mjs_m4x4_translate2, 2;
    G_MJS_M4X4MAKELOOKAT "$Elm$Kernel$MJS$m4x4makeLookAt" mjs_m4x4_make_look_at3, 3;
    G_MJS_M4X4TRANSPOSE "$Elm$Kernel$MJS$m4x4transpose" mjs_m4x4_transpose1, 1;
    G_MJS_M4X4MAKEBASIS "$Elm$Kernel$MJS$m4x4makeBasis" mjs_m4x4_make_basis3, 3;
    G_BASICS_IDENTITY "$Basics$identity" basics_identity, 1;
    G_BASICS_ALWAYS "$Basics$always" basics_always, 2;
    G_BASICS_NOT "$Basics$not" basics_not, 1;
    G_BASICS_XOR "$Basics$xor" basics_xor, 2;
    G_BASICS_MODBY "$Basics$modBy" basics_mod_by, 2;
    G_BASICS_REMBY "$Basics$remainderBy" basics_remainder_by, 2;
    G_BASICS_ABS "$Basics$abs" basics_abs, 1;
    G_BASICS_NEGATE "$Basics$negate" rt_neg, 1;
    G_BASICS_MIN "$Basics$min" basics_min, 2;
    G_BASICS_MAX "$Basics$max" basics_max, 2;
    G_BASICS_CLAMP "$Basics$clamp" basics_clamp, 3;
    G_BASICS_COMPARE "$Basics$compare" basics_compare, 2;
    G_BASICS_TOFLOAT "$Basics$toFloat" basics_to_float, 1;
    G_BASICS_ROUND "$Basics$round" basics_round, 1;
    G_BASICS_FLOOR "$Basics$floor" basics_floor, 1;
    G_BASICS_CEILING "$Basics$ceiling" basics_ceiling, 1;
    G_BASICS_TRUNCATE "$Basics$truncate" basics_truncate, 1;
    G_BASICS_SQRT "$Basics$sqrt" basics_sqrt, 1;
    G_BASICS_LOGBASE "$Basics$logBase" basics_log_base, 2;
    G_BASICS_COMPOSEL "$Basics$composeL" basics_compose_l, 3;
    G_BASICS_COMPOSER "$Basics$composeR" basics_compose_r, 3;
    G_BASICS_APL "$Basics$apL" basics_ap_l, 2;
    G_BASICS_APR "$Basics$apR" basics_ap_r, 2;
    G_BASICS_NEVER "$Basics$never" basics_never, 1;
    G_BASICS_APPEND "$Basics$append" rt_append, 2;
    G_BASICS_ADD "$Basics$add" rt_add, 2;
    G_BASICS_SUB "$Basics$sub" rt_sub, 2;
    G_BASICS_MUL "$Basics$mul" rt_mul, 2;
    G_BASICS_FDIV "$Basics$fdiv" rt_fdiv, 2;
    G_BASICS_IDIV "$Basics$idiv" rt_idiv, 2;
    G_BASICS_POW "$Basics$pow" rt_pow, 2;
    G_BASICS_AND "$Basics$and" basics_and, 2;
    G_BASICS_OR "$Basics$or" basics_or, 2;

    G_URL_PERCENTENCODE "$Url$percentEncode" url_percent_encode, 1;
    G_URL_PERCENTDECODE "$Url$percentDecode" url_percent_decode, 1;
    G_URL_FROMSTRING "$Url$fromString" url_from_string, 1;
    G_URL_TOSTRING "$Url$toString" url_to_string, 1;
    G_BASICS_EQ "$Basics$eq" rt_eq, 2;
    G_BASICS_NEQ "$Basics$neq" rt_neq, 2;
    G_BASICS_LT "$Basics$lt" rt_lt, 2;
    G_BASICS_GT "$Basics$gt" rt_gt, 2;
    G_BASICS_LE "$Basics$le" rt_le, 2;
    G_BASICS_GE "$Basics$ge" rt_ge, 2;

    G_LIST_SINGLETON "$List$singleton" list_singleton, 1;
    G_LIST_REPEAT "$List$repeat" list_repeat, 2;
    G_LIST_RANGE "$List$range" list_range, 2;
    G_LIST_MAP "$List$map" list_map, 2;
    G_LIST_INDEXEDMAP "$List$indexedMap" list_indexed_map, 2;
    G_LIST_FOLDL "$List$foldl" list_foldl, 3;
    G_LIST_FOLDR "$List$foldr" list_foldr, 3;
    G_LIST_FILTER "$List$filter" list_filter, 2;
    G_LIST_FILTERMAP "$List$filterMap" list_filter_map, 2;
    G_LIST_LENGTH "$List$length" list_length, 1;
    G_LIST_REVERSE "$List$reverse" list_reverse, 1;
    G_LIST_MEMBER "$List$member" list_member, 2;
    G_LIST_ALL "$List$all" list_all, 2;
    G_LIST_ANY "$List$any" list_any, 2;
    G_LIST_MAXIMUM "$List$maximum" list_maximum, 1;
    G_LIST_MINIMUM "$List$minimum" list_minimum, 1;
    G_LIST_SUM "$List$sum" list_sum, 1;
    G_LIST_PRODUCT "$List$product" list_product, 1;
    G_LIST_APPEND "$List$append" rt_append, 2;
    G_LIST_CONCAT "$List$concat" list_concat, 1;
    G_LIST_CONCATMAP "$List$concatMap" list_concat_map, 2;
    G_LIST_INTERSPERSE "$List$intersperse" list_intersperse, 2;
    G_LIST_MAP2 "$List$map2" list_map2, 3;
    G_LIST_ISEMPTY "$List$isEmpty" list_is_empty, 1;
    G_LIST_HEAD "$List$head" list_head, 1;
    G_LIST_TAIL "$List$tail" list_tail, 1;
    G_LIST_TAKE "$List$take" list_take, 2;
    G_LIST_DROP "$List$drop" list_drop, 2;
    G_LIST_PARTITION "$List$partition" list_partition, 2;
    G_LIST_UNZIP "$List$unzip" list_unzip, 1;
    G_LIST_SORT "$List$sort" list_sort, 1;
    G_LIST_SORTBY "$List$sortBy" list_sort_by, 2;
    G_LIST_SORTWITH "$List$sortWith" list_sort_with, 2;
    G_LIST_CONS "$List$cons" rt_cons, 2;

    G_STRING_FROMINT "$String$fromInt" string_from_int, 1;
    G_STRING_FROMFLOAT "$String$fromFloat" string_from_float, 1;
    G_STRING_LENGTH "$String$length" string_length, 1;
    G_STRING_ISEMPTY "$String$isEmpty" string_is_empty, 1;
    G_STRING_REVERSE "$String$reverse" string_reverse, 1;
    G_STRING_REPEAT "$String$repeat" string_repeat, 2;
    G_STRING_REPLACE "$String$replace" string_replace, 3;
    G_STRING_APPEND "$String$append" rt_append, 2;
    G_STRING_CONCAT "$String$concat" string_concat, 1;
    G_STRING_SPLIT "$String$split" string_split, 2;
    G_STRING_JOIN "$String$join" string_join, 2;
    G_STRING_WORDS "$String$words" string_words, 1;
    G_STRING_LINES "$String$lines" string_lines, 1;
    G_STRING_SLICE "$String$slice" string_slice, 3;
    G_STRING_LEFT "$String$left" string_left, 2;
    G_STRING_RIGHT "$String$right" string_right, 2;
    G_STRING_DROPLEFT "$String$dropLeft" string_drop_left, 2;
    G_STRING_DROPRIGHT "$String$dropRight" string_drop_right, 2;
    G_STRING_CONTAINS "$String$contains" string_contains, 2;
    G_STRING_STARTSWITH "$String$startsWith" string_starts_with, 2;
    G_STRING_ENDSWITH "$String$endsWith" string_ends_with, 2;
    G_STRING_INDEXES "$String$indexes" string_indexes, 2;
    G_STRING_INDICES "$String$indices" string_indexes, 2;
    G_STRING_TOINT "$String$toInt" string_to_int, 1;
    G_STRING_TOFLOAT "$String$toFloat" string_to_float, 1;
    G_STRING_FROMCHAR "$String$fromChar" string_from_char, 1;
    G_STRING_CONS "$String$cons" string_cons, 2;
    G_STRING_UNCONS "$String$uncons" string_uncons, 1;
    G_STRING_TOLIST "$String$toList" string_to_list, 1;
    G_STRING_FROMLIST "$String$fromList" string_from_list, 1;
    G_STRING_TOUPPER "$String$toUpper" string_to_upper, 1;
    G_STRING_TOLOWER "$String$toLower" string_to_lower, 1;
    G_STRING_TRIM "$String$trim" string_trim, 1;
    G_STRING_TRIMLEFT "$String$trimLeft" string_trim_left, 1;
    G_STRING_TRIMRIGHT "$String$trimRight" string_trim_right, 1;
    G_STRING_PAD "$String$pad" string_pad, 3;
    G_STRING_PADLEFT "$String$padLeft" string_pad_left, 3;
    G_STRING_PADRIGHT "$String$padRight" string_pad_right, 3;
    G_STRING_MAP "$String$map" string_map, 2;
    G_STRING_FILTER "$String$filter" string_filter, 2;
    G_STRING_ANY "$String$any" string_any, 2;
    G_STRING_ALL "$String$all" string_all, 2;

    G_CHAR_TOCODE "$Char$toCode" char_to_code, 1;
    G_CHAR_FROMCODE "$Char$fromCode" char_from_code, 1;
    G_CHAR_ISDIGIT "$Char$isDigit" char_is_digit, 1;
    G_CHAR_ISUPPER "$Char$isUpper" char_is_upper, 1;
    G_CHAR_ISLOWER "$Char$isLower" char_is_lower, 1;
    G_CHAR_ISALPHA "$Char$isAlpha" char_is_alpha, 1;
    G_CHAR_TOUPPER "$Char$toUpper" char_to_upper, 1;
    G_CHAR_TOLOWER "$Char$toLower" char_to_lower, 1;
    G_CHAR_ISOCTDIGIT "$Char$isOctDigit" char_is_oct_digit, 1;
    // Locale variants: elm's own are ASCII-locale-independent for the
    // characters tests exercise; map to the plain case kernels.
    G_CHAR_TOLOCALEUPPER "$Char$toLocaleUpper" char_to_upper, 1;
    G_CHAR_TOLOCALELOWER "$Char$toLocaleLower" char_to_lower, 1;

    G_MAYBE_WITHDEFAULT "$Maybe$withDefault" maybe_with_default, 2;
    G_MAYBE_MAP "$Maybe$map" maybe_map, 2;
    G_MAYBE_MAP2 "$Maybe$map2" maybe_map2, 3;
    G_MAYBE_ANDTHEN "$Maybe$andThen" maybe_and_then, 2;

    G_RESULT_WITHDEFAULT "$Result$withDefault" result_with_default, 2;
    G_RESULT_MAP "$Result$map" result_map, 2;
    G_RESULT_MAPERROR "$Result$mapError" result_map_error, 2;
    G_RESULT_ANDTHEN "$Result$andThen" result_and_then, 2;
    G_RESULT_TOMAYBE "$Result$toMaybe" result_to_maybe, 1;
    G_RESULT_FROMMAYBE "$Result$fromMaybe" result_from_maybe, 2;

    G_TUPLE_PAIR "$Tuple$pair" tuple_pair, 2;
    G_TUPLE_FIRST "$Tuple$first" tuple_first, 1;
    G_TUPLE_SECOND "$Tuple$second" tuple_second, 1;
    G_TUPLE_MAPFIRST "$Tuple$mapFirst" tuple_map_first, 2;
    G_TUPLE_MAPSECOND "$Tuple$mapSecond" tuple_map_second, 2;
    G_TUPLE_MAPBOTH "$Tuple$mapBoth" tuple_map_both, 3;

    G_DEBUG_TOSTRING "$Debug$toString" debug_to_string, 1;
    G_DEBUG_LOG "$Debug$log" debug_log, 2;
    G_DEBUG_TODO "$Debug$todo" debug_todo, 1;

    // Compiler-internal `Elm.Kernel.*` values referenced by source-compiled
    // packages (elm/core, elm-explorations/test).
    G_KERNEL_DEBUG_TOSTRING "$Elm$Kernel$Debug$toString" debug_to_string, 1;
    G_KERNEL_DEBUG_LOG "$Elm$Kernel$Debug$log" debug_log, 2;
    G_KERNEL_TEST_RUNTHUNK "$Elm$Kernel$Test$runThunk" test_run_thunk, 1;

    // Random pure ops back the bundled `Random` effect module's delegating
    // `Elm.Kernel.Random.*` calls (source in builtin_src/Random.elm). `generate`
    // and the manager are real Elm now; only these primitives stay native.
    G_RANDOM_INITIALSEED "$Elm$Kernel$Random$initialSeed" random_initial_seed, 1;
    G_RANDOM_INT "$Elm$Kernel$Random$int" random_int, 2;
    G_RANDOM_FLOAT "$Elm$Kernel$Random$float" random_float, 2;
    G_RANDOM_CONSTANT "$Elm$Kernel$Random$constant" random_constant, 1;
    G_RANDOM_WEIGHTED "$Elm$Kernel$Random$weighted" random_weighted, 2;
    G_RANDOM_UNIFORM "$Elm$Kernel$Random$uniform" random_uniform, 2;
    G_RANDOM_MAP "$Elm$Kernel$Random$map" random_map, 2;
    G_RANDOM_MAP2 "$Elm$Kernel$Random$map2" random_map2, 3;
    G_RANDOM_MAP3 "$Elm$Kernel$Random$map3" random_map3, 4;
    G_RANDOM_MAP4 "$Elm$Kernel$Random$map4" random_map4, 5;
    G_RANDOM_MAP5 "$Elm$Kernel$Random$map5" random_map5, 6;
    G_RANDOM_ANDTHEN "$Elm$Kernel$Random$andThen" random_and_then, 2;
    G_RANDOM_LAZY "$Elm$Kernel$Random$lazy" random_lazy, 1;
    G_RANDOM_PAIR "$Elm$Kernel$Random$pair" random_pair, 2;
    G_RANDOM_LIST "$Elm$Kernel$Random$list" random_list, 2;
    G_RANDOM_STEP "$Elm$Kernel$Random$step" random_step, 2;

    G_TASK_SUCCEED "$Task$succeed" task_succeed, 1;
    G_TASK_FAIL "$Task$fail" task_fail, 1;
    G_TASK_ANDTHEN "$Task$andThen" task_and_then, 2;
    G_TASK_ONERROR "$Task$onError" task_on_error, 2;
    G_TASK_MAP "$Task$map" task_map, 2;
    G_TASK_MAP2 "$Task$map2" task_map2, 3;
    G_TASK_MAPERROR "$Task$mapError" task_map_error, 2;
    G_TASK_SEQUENCE "$Task$sequence" task_sequence, 1;
    G_TASK_PERFORM "$Task$perform" task_perform, 2;
    G_TASK_ATTEMPT "$Task$attempt" task_attempt, 2;

    G_PROCESS_SLEEP "$Process$sleep" process_sleep, 1;

    G_KTIME_NOW "$Elm$Kernel$Time$now" kernel_time_now, 1;
    G_KTIME_HERE "$Elm$Kernel$Time$here" kernel_time_here, 1;
    G_KTIME_GETZONENAME "$Elm$Kernel$Time$getZoneName" kernel_time_get_zone_name, 1;
    G_KTIME_SETINTERVAL "$Elm$Kernel$Time$setInterval" kernel_time_set_interval, 2;

    G_PLATFORM_WORKER "$Platform$worker" platform_worker, 1;
    G_PLATFORM_SEND_TO_APP "$Platform$sendToApp" platform_send_to_app, 2;
    G_PLATFORM_SEND_TO_SELF "$Platform$sendToSelf" platform_send_to_self, 2;
    G_PROCESS_SPAWN "$Process$spawn" process_spawn, 1;
    G_PROCESS_KILL "$Process$kill" process_kill, 1;
    G_BROWSER_SANDBOX "$Browser$sandbox" browser_sandbox, 1;
    G_BROWSER_ELEMENT "$Browser$element" browser_element, 1;
    G_BROWSER_DOCUMENT "$Browser$document" browser_document, 1;
    G_BROWSER_APPLICATION "$Browser$application" browser_application, 1;
    G_BEV_KEYDOWN "$Browser$Events$onKeyDown" bevents_on_keydown, 1;
    G_BEV_KEYUP "$Browser$Events$onKeyUp" bevents_on_keyup, 1;
    G_BEV_KEYPRESS "$Browser$Events$onKeyPress" bevents_on_keypress, 1;
    G_BEV_CLICK "$Browser$Events$onClick" bevents_on_click, 1;
    G_BEV_MOUSEMOVE "$Browser$Events$onMouseMove" bevents_on_mousemove, 1;
    G_BEV_MOUSEDOWN "$Browser$Events$onMouseDown" bevents_on_mousedown, 1;
    G_BEV_MOUSEUP "$Browser$Events$onMouseUp" bevents_on_mouseup, 1;
    G_BEV_ANIMDELTA "$Browser$Events$onAnimationFrameDelta" bevents_on_anim_delta, 1;
    G_BEV_ANIM "$Browser$Events$onAnimationFrame" bevents_on_anim, 1;
    G_NAV_PUSH "$Browser$Navigation$pushUrl" nav_push_url, 2;
    G_NAV_REPLACE "$Browser$Navigation$replaceUrl" nav_replace_url, 2;
    G_NAV_BACK "$Browser$Navigation$back" nav_back, 2;
    G_NAV_FORWARD "$Browser$Navigation$forward" nav_forward, 2;
    G_NAV_LOAD "$Browser$Navigation$load" nav_load, 1;
    G_NAV_RELOAD "$Browser$Navigation$reload" nav_reload, 0;
    G_PLATFORM_CMD_BATCH "$Platform$Cmd$batch" cmd_batch, 1;
    G_PLATFORM_CMD_MAP "$Platform$Cmd$map" cmd_map, 2;
    G_PLATFORM_SUB_BATCH "$Platform$Sub$batch" sub_batch, 1;
    G_PLATFORM_SUB_MAP "$Platform$Sub$map" sub_map, 2;

    // elm/bytes kernels (Elm.Kernel.Bytes.*).
    G_BYTES_WIDTH "$Elm$Kernel$Bytes$width" bytes_width, 1;
    G_BYTES_GETHOSTENDIANNESS "$Elm$Kernel$Bytes$getHostEndianness" bytes_get_host_endianness, 2;
    G_BYTES_ENCODE "$Elm$Kernel$Bytes$encode" bytes_encode, 1;
    G_BYTES_GETSTRINGWIDTH "$Elm$Kernel$Bytes$getStringWidth" bytes_get_string_width, 1;
    G_BYTES_DECODE "$Elm$Kernel$Bytes$decode" bytes_decode, 2;
    G_BYTES_DECODEFAILURE "$Elm$Kernel$Bytes$decodeFailure" bytes_decode_failure, 2;
    G_BYTES_READ_I8 "$Elm$Kernel$Bytes$read_i8" bytes_read_i8, 2;
    G_BYTES_READ_U8 "$Elm$Kernel$Bytes$read_u8" bytes_read_u8, 2;
    G_BYTES_READ_I16 "$Elm$Kernel$Bytes$read_i16" bytes_read_i16, 3;
    G_BYTES_READ_U16 "$Elm$Kernel$Bytes$read_u16" bytes_read_u16, 3;
    G_BYTES_READ_I32 "$Elm$Kernel$Bytes$read_i32" bytes_read_i32, 3;
    G_BYTES_READ_U32 "$Elm$Kernel$Bytes$read_u32" bytes_read_u32, 3;
    G_BYTES_READ_F32 "$Elm$Kernel$Bytes$read_f32" bytes_read_f32, 3;
    G_BYTES_READ_F64 "$Elm$Kernel$Bytes$read_f64" bytes_read_f64, 3;
    G_BYTES_READ_BYTES "$Elm$Kernel$Bytes$read_bytes" bytes_read_bytes, 3;
    G_BYTES_READ_STRING "$Elm$Kernel$Bytes$read_string" bytes_read_string, 3;

    G_TERMINAL_WRITELINE "$Terminal$writeLine" terminal_write_line, 1;
    G_BASICS_COS "$Basics$cos" basics_cos, 1;
    G_BASICS_SIN "$Basics$sin" basics_sin, 1;
    G_BASICS_TAN "$Basics$tan" basics_tan, 1;
    G_BASICS_ACOS "$Basics$acos" basics_acos, 1;
    G_BASICS_ASIN "$Basics$asin" basics_asin, 1;
    G_BASICS_ATAN "$Basics$atan" basics_atan, 1;
    G_BASICS_ATAN2 "$Basics$atan2" basics_atan2, 2;
    G_BASICS_DEGREES "$Basics$degrees" basics_degrees, 1;
    G_BASICS_RADIANS "$Basics$radians" basics_radians, 1;
    G_BASICS_TURNS "$Basics$turns" basics_turns, 1;
    G_BASICS_FROMPOLAR "$Basics$fromPolar" basics_from_polar, 1;
    G_BASICS_TOPOLAR "$Basics$toPolar" basics_to_polar, 1;
    G_BASICS_ISNAN "$Basics$isNaN" basics_is_nan, 1;
    G_BASICS_ISINF "$Basics$isInfinite" basics_is_infinite, 1;
    G_BITWISE_AND "$Bitwise$and" bitwise_and, 2;
    G_BITWISE_OR "$Bitwise$or" bitwise_or, 2;
    G_BITWISE_XOR "$Bitwise$xor" bitwise_xor, 2;
    G_BITWISE_COMPLEMENT "$Bitwise$complement" bitwise_complement, 1;
    G_BITWISE_SHL "$Bitwise$shiftLeftBy" bitwise_shift_left_by, 2;
    G_BITWISE_SHR "$Bitwise$shiftRightBy" bitwise_shift_right_by, 2;
    G_BITWISE_SHRZF "$Bitwise$shiftRightZfBy" bitwise_shift_right_zf_by, 2;
    G_CHAR_ISALPHANUM "$Char$isAlphaNum" char_is_alpha_num, 1;
    G_CHAR_ISHEXDIGIT "$Char$isHexDigit" char_is_hex_digit, 1;
    G_LIST_MAP3 "$List$map3" list_map3, 4;
    G_LIST_MAP4 "$List$map4" list_map4, 5;
    G_LIST_MAP5 "$List$map5" list_map5, 6;
    G_MAYBE_MAP3 "$Maybe$map3" maybe_map3, 4;
    G_MAYBE_MAP4 "$Maybe$map4" maybe_map4, 5;
    G_MAYBE_MAP5 "$Maybe$map5" maybe_map5, 6;
    G_RESULT_MAP2 "$Result$map2" result_map2, 3;
    G_RESULT_MAP3 "$Result$map3" result_map3, 4;
    G_RESULT_MAP4 "$Result$map4" result_map4, 5;
    G_RESULT_MAP5 "$Result$map5" result_map5, 6;
    G_STRING_FOLDL "$String$foldl" string_foldl, 3;
    G_STRING_FOLDR "$String$foldr" string_foldr, 3;
    G_SET_PARTITION "$Set$partition" set_partition, 2;
    G_ARRAY_APPEND "$Array$append" array_append, 2;
    G_ARRAY_TOINDEXEDLIST "$Array$toIndexedList" array_to_indexed_list, 1;
    G_DICT_SINGLETON "$Dict$singleton" dict_singleton, 2;
    G_DICT_INSERT "$Dict$insert" dict_insert, 3;
    G_DICT_GET "$Dict$get" dict_get, 2;
    G_DICT_REMOVE "$Dict$remove" dict_remove, 2;
    G_DICT_MEMBER "$Dict$member" dict_member, 2;
    G_DICT_ISEMPTY "$Dict$isEmpty" dict_is_empty, 1;
    G_DICT_SIZE "$Dict$size" dict_size, 1;
    G_DICT_KEYS "$Dict$keys" dict_keys, 1;
    G_DICT_VALUES "$Dict$values" dict_values, 1;
    G_DICT_TOLIST "$Dict$toList" dict_to_list, 1;
    G_DICT_FROMLIST "$Dict$fromList" dict_from_list, 1;
    G_DICT_FOLDL "$Dict$foldl" dict_foldl, 3;
    G_DICT_FOLDR "$Dict$foldr" dict_foldr, 3;
    G_DICT_MAP "$Dict$map" dict_map, 2;
    G_DICT_FILTER "$Dict$filter" dict_filter, 2;
    G_DICT_UPDATE "$Dict$update" dict_update, 3;
    G_DICT_UNION "$Dict$union" dict_union, 2;
    G_DICT_INTERSECT "$Dict$intersect" dict_intersect, 2;
    G_DICT_DIFF "$Dict$diff" dict_diff, 2;
    G_DICT_PARTITION "$Dict$partition" dict_partition, 2;
    G_DICT_MERGE "$Dict$merge" dict_merge, 6;
    G_SET_SINGLETON "$Set$singleton" set_singleton, 1;
    G_SET_INSERT "$Set$insert" set_insert, 2;
    G_SET_REMOVE "$Set$remove" set_remove, 2;
    G_SET_MEMBER "$Set$member" set_member, 2;
    G_SET_ISEMPTY "$Set$isEmpty" set_is_empty, 1;
    G_SET_SIZE "$Set$size" set_size, 1;
    G_SET_TOLIST "$Set$toList" set_to_list, 1;
    G_SET_FROMLIST "$Set$fromList" set_from_list, 1;
    G_SET_UNION "$Set$union" set_union, 2;
    G_SET_INTERSECT "$Set$intersect" set_intersect, 2;
    G_SET_DIFF "$Set$diff" set_diff, 2;
    G_SET_FOLDL "$Set$foldl" set_foldl, 3;
    G_SET_FOLDR "$Set$foldr" set_foldr, 3;
    G_SET_MAP "$Set$map" set_map, 2;
    G_SET_FILTER "$Set$filter" set_filter, 2;
    G_ARRAY_ISEMPTY "$Array$isEmpty" array_is_empty, 1;
    G_ARRAY_LENGTH "$Array$length" array_length, 1;
    G_ARRAY_INITIALIZE "$Array$initialize" array_initialize, 2;
    G_ARRAY_REPEAT "$Array$repeat" array_repeat, 2;
    G_ARRAY_FROMLIST "$Array$fromList" array_from_list, 1;
    G_ARRAY_TOLIST "$Array$toList" array_to_list, 1;
    G_ARRAY_GET "$Array$get" array_get, 2;
    G_ARRAY_SET "$Array$set" array_set, 3;
    G_ARRAY_PUSH "$Array$push" array_push, 2;
    G_ARRAY_FOLDL "$Array$foldl" array_foldl, 3;
    G_ARRAY_FOLDR "$Array$foldr" array_foldr, 3;
    G_ARRAY_MAP "$Array$map" array_map, 2;
    G_ARRAY_INDEXEDMAP "$Array$indexedMap" array_indexed_map, 2;
    G_ARRAY_FILTER "$Array$filter" array_filter, 2;
    G_ARRAY_SLICE "$Array$slice" array_slice, 3;

    G_JSOND_NULL "$Json$Decode$null" json_null, 1;
    G_JSOND_SUCCEED "$Json$Decode$succeed" json_succeed, 1;
    G_JSOND_FAIL "$Json$Decode$fail" json_fail, 1;
    G_JSOND_FIELD "$Json$Decode$field" json_field, 2;
    G_JSOND_AT "$Json$Decode$at" json_at, 2;
    G_JSOND_INDEX "$Json$Decode$index" json_index, 2;
    G_JSOND_LIST "$Json$Decode$list" json_list_dec, 1;
    G_JSOND_ARRAY "$Json$Decode$array" json_array_dec, 1;
    G_JSOND_KEYVALUEPAIRS "$Json$Decode$keyValuePairs" json_key_value_pairs, 1;
    G_JSOND_DICT "$Json$Decode$dict" json_dict_dec, 1;
    G_JSOND_MAYBE "$Json$Decode$maybe" json_maybe, 1;
    G_JSOND_NULLABLE "$Json$Decode$nullable" json_nullable, 1;
    G_JSOND_ONEOF "$Json$Decode$oneOf" json_one_of, 1;
    G_JSOND_ONEORMORE "$Json$Decode$oneOrMore" json_one_or_more, 2;
    G_JSOND_LAZY "$Json$Decode$lazy" json_lazy, 1;
    G_JSOND_MAP "$Json$Decode$map" json_map, 2;
    G_JSOND_MAP2 "$Json$Decode$map2" json_map2, 3;
    G_JSOND_MAP3 "$Json$Decode$map3" json_map3, 4;
    G_JSOND_MAP4 "$Json$Decode$map4" json_map4, 5;
    G_JSOND_MAP5 "$Json$Decode$map5" json_map5, 6;
    G_JSOND_MAP6 "$Json$Decode$map6" json_map6, 7;
    G_JSOND_MAP7 "$Json$Decode$map7" json_map7, 8;
    G_JSOND_MAP8 "$Json$Decode$map8" json_map8, 9;
    G_JSOND_ANDTHEN "$Json$Decode$andThen" json_and_then, 2;
    G_JSOND_DECODEVALUE "$Json$Decode$decodeValue" json_decode_value, 2;
    G_JSOND_DECODESTRING "$Json$Decode$decodeString" json_decode_string, 2;
    G_JSOND_ERRORTOSTRING "$Json$Decode$errorToString" json_error_to_string, 1;

    G_JSONE_STRING "$Json$Encode$string" encode_string, 1;
    G_JSONE_INT "$Json$Encode$int" encode_int, 1;
    G_JSONE_FLOAT "$Json$Encode$float" encode_float, 1;
    G_JSONE_BOOL "$Json$Encode$bool" encode_bool, 1;
    G_JSONE_LIST "$Json$Encode$list" encode_list, 2;
    G_JSONE_ARRAY "$Json$Encode$array" encode_array, 2;
    G_JSONE_SET "$Json$Encode$set" encode_set, 2;
    G_JSONE_OBJECT "$Json$Encode$object" encode_object, 1;
    G_JSONE_DICT "$Json$Encode$dict" encode_dict, 3;
    G_JSONE_ENCODE "$Json$Encode$encode" encode_encode, 2;

    G_PARSER_ISSUBSTRING "$Elm$Kernel$Parser$isSubString" parser_is_sub_string, 5;
    G_PARSER_ISSUBCHAR "$Elm$Kernel$Parser$isSubChar" parser_is_sub_char, 3;
    G_PARSER_ISASCIICODE "$Elm$Kernel$Parser$isAsciiCode" parser_is_ascii_code, 3;
    G_PARSER_CHOMPBASE10 "$Elm$Kernel$Parser$chompBase10" parser_chomp_base10, 2;
    G_PARSER_CONSUMEBASE "$Elm$Kernel$Parser$consumeBase" parser_consume_base, 3;
    G_PARSER_CONSUMEBASE16 "$Elm$Kernel$Parser$consumeBase16" parser_consume_base16, 2;
    G_PARSER_FINDSUBSTRING "$Elm$Kernel$Parser$findSubString" parser_find_sub_string, 5;
}

kernel_vals! {
    G_BASICS_PI "$Basics$pi";
    G_BASICS_E "$Basics$e";
    G_PLATFORM_CMD_NONE "$Platform$Cmd$none";
    G_PLATFORM_SUB_NONE "$Platform$Sub$none";
    G_DICT_EMPTY "$Dict$empty";
    G_SET_EMPTY "$Set$empty";
    G_ARRAY_EMPTY "$Array$empty";
    G_RANDOM_INDEPENDENTSEED "$Elm$Kernel$Random$independentSeed";
    G_JSOND_STRING "$Json$Decode$string";
    G_JSOND_INT "$Json$Decode$int";
    G_JSOND_FLOAT "$Json$Decode$float";
    G_JSOND_BOOL "$Json$Decode$bool";
    G_JSOND_VALUE "$Json$Decode$value";
    G_JSONE_NULL "$Json$Encode$null";
    G_REGEX_NEVER "$Elm$Kernel$Regex$never";
    G_REGEX_INFINITY "$Elm$Kernel$Regex$infinity";
    G_HTMLEV_TARGETVALUE "$Html$Events$targetValue";
    G_HTMLEV_TARGETCHECKED "$Html$Events$targetChecked";
    G_HTMLEV_KEYCODE "$Html$Events$keyCode";
}

/// DIAG (ALM_SEGV_DUMP=1): on SIGSEGV/SIGBUS, dump pc/lr, x0-x28, sp, the
/// faulting address, and nearby memory, then abort. Raw Darwin arm64 ABI
/// (the runtime builds as a single-file rustc crate — no libc crate).
#[cfg(all(not(target_arch = "wasm32"), target_os = "macos"))]
mod segv_dump {
    #[repr(C)]
    pub struct Sigaction {
        pub handler: usize,
        pub mask: u32,
        pub flags: i32,
    }
    extern "C" {
        pub fn sigaction(sig: i32, act: *const Sigaction, old: *mut Sigaction) -> i32;
        pub fn abort() -> !;
        pub fn _dyld_get_image_vmaddr_slide(idx: u32) -> isize;
    }
    pub const SIGSEGV: i32 = 11;
    pub const SIGBUS: i32 = 10;
    pub const SA_SIGINFO: i32 = 0x0040;

    unsafe fn rd(addr: u64) -> u64 {
        core::ptr::read_volatile(addr as *const u64)
    }

    pub unsafe extern "C" fn handler(_sig: i32, info: *const u8, ctx: *const u8) {
        // Darwin: siginfo.si_addr at +24; ucontext.uc_mcontext (ptr) at +48;
        // mcontext64.__ss (thread state) at +16: x[0..29], fp, lr, sp, pc.
        let fault = rd(info.add(24) as u64);
        let mc = rd(ctx.add(48) as u64);
        let ss = mc + 16;
        let x = |i: u64| rd(ss + i * 8);
        let (fp, lr, sp, pc) = (rd(ss + 29 * 8), rd(ss + 30 * 8), rd(ss + 31 * 8), rd(ss + 32 * 8));
        eprintln!("=== ALM SEGV DUMP ===");
        eprintln!("slide={:#x}", _dyld_get_image_vmaddr_slide(0));
        eprintln!("fault={:#x} pc={:#x} lr={:#x} sp={:#x} fp={:#x}", fault, pc, lr, sp, fp);
        for i in 0..29 {
            eprint!("x{}={:#x} ", i, x(i));
            if i % 6 == 5 {
                eprintln!();
            }
        }
        eprintln!();
        for i in 0..29u64 {
            let v = x(i);
            if v > 0x1_0000_0000 && v % 8 == 0 && v.abs_diff(fault) < 256 {
                eprintln!("x{} = {:#x} near fault; 8 words:", i, v);
                for k in 0..8u64 {
                    eprintln!("  +{:#04x}: {:#018x}", k * 8, rd(v + k * 8));
                }
            }
        }
        for i in 0..8u64 {
            let v = x(i);
            if v > 0x1_0000_0000 && v < 0x7_0000_0000 && v % 8 == 0 {
                eprintln!("x{} = {:#x} (heap?); 8 words:", i, v);
                for k in 0..8u64 {
                    eprintln!("  +{:#04x}: {:#018x}", k * 8, rd(v + k * 8));
                }
            }
        }
        eprintln!("fp chain (caller lrs):");
        let mut f = fp;
        for _ in 0..8 {
            if f < 0x1000 || f % 8 != 0 {
                break;
            }
            let next = rd(f);
            let ret = rd(f + 8);
            eprintln!("  fp={:#x} lr={:#x}", f, ret);
            if next <= f {
                break;
            }
            f = next;
        }
        eprintln!("stack sp..sp+256:");
        for k in 0..32u64 {
            eprintln!("  sp+{:#04x}: {:#018x}", k * 8, rd(sp + k * 8));
        }
        abort();
    }
}

#[cfg(all(not(target_arch = "wasm32"), target_os = "macos"))]
unsafe fn install_segv_dump() {
    if std::env::var("ALM_SEGV_DUMP").is_err() {
        return;
    }
    let sa = segv_dump::Sigaction {
        handler: segv_dump::handler as usize,
        mask: 0,
        flags: segv_dump::SA_SIGINFO,
    };
    segv_dump::sigaction(segv_dump::SIGSEGV, &sa, std::ptr::null_mut());
    segv_dump::sigaction(segv_dump::SIGBUS, &sa, std::ptr::null_mut());
}

#[cfg(not(all(not(target_arch = "wasm32"), target_os = "macos")))]
unsafe fn install_segv_dump() {}

unsafe fn runtime_init() {
    install_segv_dump();
    RT_TRUE.set(alloc(Value::Bool(true)));
    RT_FALSE.set(alloc(Value::Bool(false)));
    RT_UNIT.set(alloc(Value::Unit));
    NIL.set(alloc(Value::Nil));
    NOTHING.set(ctor(b"Nothing\0".as_ptr(), 1, Vec::new()));
    LT.set(ctor(b"LT\0".as_ptr(), 0, Vec::new()));
    EQ.set(ctor(b"EQ\0".as_ptr(), 1, Vec::new()));
    GT.set(ctor(b"GT\0".as_ptr(), 2, Vec::new()));
    IDENTITY.set(rt_closure((basics_identity as usize) as *const (), 1, 0, std::ptr::null()));

    G_BASICS_PI.set(rt_float(std::f64::consts::PI));
    G_BASICS_E.set(rt_float(std::f64::consts::E));
    G_PLATFORM_CMD_NONE.set(ctor(b"CmdNone\0".as_ptr(), CT_NONE, Vec::new()));
    G_PLATFORM_SUB_NONE.set(ctor(b"SubNone\0".as_ptr(), ST_NONE, Vec::new()));
    G_DICT_EMPTY.set(alloc(Value::Dict(0)));
    G_SET_EMPTY.set(alloc(Value::Set(0)));
    G_ARRAY_EMPTY.set(mk_array(0, 5, 0, 0));
    record_layout_check();
    ctor_layout_check();
    closure_layout_check();
    list_layout_check();
    G_RANDOM_INDEPENDENTSEED
        .set(mk_generator(closure(random_independent_seed_gen as *const (), 1, &[])));
    G_JSOND_STRING.set(mk_decoder(Decoder::Str));
    G_JSOND_INT.set(mk_decoder(Decoder::Int));
    G_JSOND_FLOAT.set(mk_decoder(Decoder::Float));
    G_JSOND_BOOL.set(mk_decoder(Decoder::Bool));
    G_JSOND_VALUE.set(mk_decoder(Decoder::JsonVal));
    G_JSONE_NULL.set(alloc(Value::Json(JsonValue::Null)));
    // `Regex.never`: a pattern that can never match (`.^` — a char followed by
    // start-of-input). `infinity`: the `Int` limit meaning "all" for
    // find/replace/split (any value larger than a string's match count).
    let never_pat = b".^";
    G_REGEX_NEVER.set(alloc(Value::Regex(alm_rx_compile(
        never_pat.as_ptr(),
        never_pat.len(),
        false,
        false,
    ))));
    G_REGEX_INFINITY.set(mk_int(i32::MAX as i64));

    // elm/html + elm/virtual-dom: the event decoders
    // (`Html.Events.targetValue` reads `e.target.value`, etc.).
    G_HTMLEV_TARGETVALUE.set(target_field(b"value", Decoder::Str));
    G_HTMLEV_TARGETCHECKED.set(target_field(b"checked", Decoder::Bool));
    G_HTMLEV_KEYCODE.set(mk_decoder(field_decoder(jbytes(b"keyCode"), mk_decoder(Decoder::Int))));
}

// THE EVENT LOOP — the Rust twin of runtime.js's _Platform_initialize for
// `Platform.worker` programs. Tasks are data interpreted by `run_task`
// with an explicit continuation-frame stack; the loop exits when nothing
// is pending (the same reason a node process exits). Single-threaded.

struct Frame {
    kind: u8, // 0 = andThen, 1 = onError
    f: u64,
}

struct Pending {
    fire_at: f64,
    task: u64,
    frames: Vec<Frame>,
    sink: Sink,
}

/// Where a completed task's value goes. Most tasks feed the app (through a
/// tagger); effect-manager `init`/`onEffects`/`onSelfMsg` tasks produce the
/// manager's next state; spawned background tasks discard their result.
#[derive(Clone, Copy)]
enum Sink {
    App(u64),
    Manager(usize),
    Discard,
}

/// A repeating timer created by `Elm.Kernel.Time.setInterval` (via
/// `Process.spawn`). Fires `task` (a `Task Never ()`, typically a `sendToSelf`
/// to the Time manager) every `interval` ms until `Process.kill` clears `alive`.
struct IntervalTimer {
    id: u64,
    fire_at: f64,
    interval: f64,
    task: u64,
    alive: bool,
}

static mut TEA_MODEL: u64 = 0u64;
static mut TEA_UPDATE: u64 = 0u64;
static mut TEA_SUBSCRIPTIONS: u64 = 0u64;
static mut PENDING: Vec<Pending> = Vec::new();
static mut TIMERS: Vec<IntervalTimer> = Vec::new();
/// Monotonic id handed out to each `setInterval` timer; a `ProcessId` carries
/// this id so `Process.kill` can find and stop the timer.
static mut NEXT_TIMER_ID: u64 = 1;
/// The canceller id produced by the most recent `setInterval` binding, read by
/// `Process.spawn` (TT_SPAWN) immediately after running the spawned task. A raw
/// counter (0 = "no canceller"), not a heap value, so it needs no GC rooting.
static mut LAST_CANCELLER: u64 = 0;

fn now_ms() -> f64 {
    let d = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    d.as_secs_f64() * 1000.0
}

fn out_line(bytes: &[u8]) {
    let stdout = std::io::stdout();
    let mut handle = stdout.lock();
    let _ = handle.write_all(bytes);
    let _ = handle.write_all(b"\n");
    let _ = handle.flush();
}

unsafe extern "C" fn tagger_compose_step(outer: u64, f: u64, m: u64) -> u64 {
    ap1(outer, ap1(f, m))
}
unsafe fn tagger_compose(outer: u64, f: u64) -> u64 {
    closure(tagger_compose_step as *const (), 3, &[outer, f])
}
/// The identity function for the runtime's own use: `$Basics$identity` is
/// there only in a program that names it.
#[export_name = "alm_IDENTITY"]
static IDENTITY: Global = Global::NULL;
unsafe fn identity() -> u64 {
    IDENTITY.get()
}

// EFFECT MANAGERS (native + thick-wasm) — the same protocol as runtime.js, on
// the reified-task interpreter. `command`/`subscription` build `Leaf` values;
// each registered manager becomes a process with private state and a mailbox;
// `sendToApp`/`sendToSelf`/`spawn` are handled as task tags in run_task.

struct ManagerInfo {
    home: Vec<u8>,
    init: u64,
    on_effects: u64,
    on_self_msg: u64,
    cmd_map: u64,
    sub_map: u64,
}

enum MMsg {
    Fx(u64, u64), // (cmds list, subs list)
    Self_(u64),
}

struct ManagerProc {
    info: usize,
    state: u64,
    mailbox: Vec<MMsg>,
    ready: bool,
    running: bool,
}

static mut EFFECT_MANAGERS: Vec<ManagerInfo> = Vec::new();
static mut MANAGER_PROCS: Vec<ManagerProc> = Vec::new();

/// `command`/`subscription value` — build a leaf bag tagged with the manager home.
#[no_mangle]
pub unsafe extern "C" fn alm_effect_leaf(home: u64, value: u64) -> u64 {
    ctor(b"Leaf\0".as_ptr(), LEAF, vec![home, value])
}

/// Register an effect manager. Called from a synthetic global initializer, so
/// it runs during `alm_init` before the program starts. A `Cmd`-only manager
/// passes unit for `sub_map` and vice versa.
#[no_mangle]
pub unsafe extern "C" fn alm_register_manager(
    home: u64,
    init: u64,
    on_effects: u64,
    on_self_msg: u64,
    cmd_map: u64,
    sub_map: u64,
) -> u64 {
    EFFECT_MANAGERS.push(ManagerInfo {
        home: sbytes(home).to_vec(),
        init,
        on_effects,
        on_self_msg,
        cmd_map,
        sub_map,
    });
    unit()
}

unsafe fn is_unit(v: u64) -> bool {
    v == unit()
}

unsafe extern "C" fn platform_send_to_app(_router: u64, msg: u64) -> u64 {
    ctor(b"SendApp\0".as_ptr(), TT_SEND_APP, vec![msg])
}
unsafe extern "C" fn platform_send_to_self(router: u64, msg: u64) -> u64 {
    ctor(b"SendSelf\0".as_ptr(), TT_SEND_SELF, vec![router, msg])
}
unsafe extern "C" fn process_spawn(task: u64) -> u64 {
    ctor(b"Spawn\0".as_ptr(), TT_SPAWN, vec![task])
}
unsafe extern "C" fn process_kill(id: u64) -> u64 {
    ctor(b"Kill\0".as_ptr(), TT_KILL, vec![id])
}

/// Create the manager processes and run each `init` to its initial state. Run
/// once at program start, after `alm_init` has registered the managers.
unsafe fn instantiate_managers() {
    for i in 0..EFFECT_MANAGERS.len() {
        MANAGER_PROCS.push(ManagerProc {
            info: i,
            state: unit(),
            mailbox: Vec::new(),
            ready: false,
            running: false,
        });
        let init = EFFECT_MANAGERS[i].init;
        run_task(init, Vec::new(), Sink::Manager(i));
    }
}

unsafe fn manager_task_done(idx: usize, v: u64) {
    MANAGER_PROCS[idx].state = v;
    MANAGER_PROCS[idx].ready = true;
    MANAGER_PROCS[idx].running = false;
    step_manager(idx);
}

unsafe fn step_manager(idx: usize) {
    if MANAGER_PROCS[idx].running
        || !MANAGER_PROCS[idx].ready
        || MANAGER_PROCS[idx].mailbox.is_empty()
    {
        return;
    }
    MANAGER_PROCS[idx].running = true;
    let msg = MANAGER_PROCS[idx].mailbox.remove(0);
    let info = &EFFECT_MANAGERS[MANAGER_PROCS[idx].info];
    let (on_effects, on_self_msg, cmd_map, sub_map) =
        (info.on_effects, info.on_self_msg, info.cmd_map, info.sub_map);
    let state = MANAGER_PROCS[idx].state;
    let router = mk_int(idx as i64);
    let task = match msg {
        MMsg::Self_(m) => ap3(on_self_msg, router, m, state),
        MMsg::Fx(cmds, subs) => {
            if !is_unit(cmd_map) && !is_unit(sub_map) {
                ap4(on_effects, router, cmds, subs, state)
            } else if !is_unit(cmd_map) {
                ap3(on_effects, router, cmds, state)
            } else {
                ap3(on_effects, router, subs, state)
            }
        }
    };
    run_task(task, Vec::new(), Sink::Manager(idx));
}

unsafe fn manager_send(idx: usize, msg: MMsg) {
    MANAGER_PROCS[idx].mailbox.push(msg);
    step_manager(idx);
}

/// Walk a Cmd/Sub bag, applying accumulated taggers through each manager's
/// cmdMap/subMap, and bucket the resulting effects per manager (parallel to
/// `EFFECT_MANAGERS`). Concrete alm effects are ignored here.
unsafe fn gather_effects(is_cmd: bool, bag: u64, tagger: u64, dict: &mut [(Vec<u64>, Vec<u64>)]) {
    let idx = ctor_index(bag);
    match (is_cmd, idx) {
        (_, LEAF) => bucket_leaf(is_cmd, bag, tagger, dict),
        (true, CT_BATCH) | (false, ST_BATCH) => {
            for b in to_vec(rt_ctor_arg(bag, 0)) {
                gather_effects(is_cmd, b, tagger, dict);
            }
        }
        (true, CT_MAP) | (false, ST_MAP) => gather_effects(
            is_cmd,
            rt_ctor_arg(bag, 1),
            tagger_compose(tagger, rt_ctor_arg(bag, 0)),
            dict,
        ),
        _ => {}
    }
}

unsafe fn bucket_leaf(is_cmd: bool, bag: u64, tagger: u64, dict: &mut [(Vec<u64>, Vec<u64>)]) {
    let home = sbytes(rt_ctor_arg(bag, 0));
    let value = rt_ctor_arg(bag, 1);
    for i in 0..EFFECT_MANAGERS.len() {
        if EFFECT_MANAGERS[i].home.as_slice() == home {
            let map = if is_cmd {
                EFFECT_MANAGERS[i].cmd_map
            } else {
                EFFECT_MANAGERS[i].sub_map
            };
            let effect = ap2(map, tagger, value);
            if is_cmd {
                dict[i].0.push(effect);
            } else {
                dict[i].1.push(effect);
            }
            return;
        }
    }
}

/// Gather the current Cmd/Sub leaves and deliver a batch to every manager.
unsafe fn enqueue_manager_effects(cmd_bag: u64, sub_bag: u64) {
    let n = EFFECT_MANAGERS.len();
    if n == 0 {
        return;
    }
    let mut dict: Vec<(Vec<u64>, Vec<u64>)> = (0..n).map(|_| (Vec::new(), Vec::new())).collect();
    gather_effects(true, cmd_bag, identity(), &mut dict);
    gather_effects(false, sub_bag, identity(), &mut dict);
    for idx in 0..MANAGER_PROCS.len() {
        let i = MANAGER_PROCS[idx].info;
        let cmds = list_from_slice(&dict[i].0);
        let subs = list_from_slice(&dict[i].1);
        manager_send(idx, MMsg::Fx(cmds, subs));
    }
}

unsafe fn run_task(mut task: u64, mut frames: Vec<Frame>, sink: Sink) {
    loop {
        match ctor_index(task) {
            TT_SUCCEED => {
                let v = rt_ctor_arg(task, 0);
                while frames.last().is_some_and(|f| f.kind != 0) {
                    frames.pop();
                }
                match frames.pop() {
                    None => {
                        match sink {
                            Sink::App(tagger) => tea_dispatch(ap1(tagger, v)),
                            Sink::Manager(idx) => manager_task_done(idx, v),
                            Sink::Discard => {}
                        }
                        return;
                    }
                    Some(frame) => task = ap1(frame.f, v),
                }
            }
            TT_FAIL => {
                let e = rt_ctor_arg(task, 0);
                while frames.last().is_some_and(|f| f.kind != 1) {
                    frames.pop();
                }
                match frames.pop() {
                    None => match sink {
                        Sink::App(_) => {
                            let rendered = debug_to_string(e);
                            let mut line = b"Task failed without an error handler: ".to_vec();
                            line.extend_from_slice(sbytes(rendered));
                            line.push(0);
                            rt_crash(line.as_ptr());
                        }
                        // Manager tasks are `Task Never state`, so a failure is
                        // unreachable; be defensive and just stop the process.
                        Sink::Manager(idx) => {
                            MANAGER_PROCS[idx].running = false;
                            return;
                        }
                        Sink::Discard => return,
                    },
                    Some(frame) => task = ap1(frame.f, e),
                }
            }
            TT_AND_THEN => {
                frames.push(Frame {
                    kind: 0,
                    f: rt_ctor_arg(task, 0),
                });
                task = rt_ctor_arg(task, 1);
            }
            TT_ON_ERROR => {
                frames.push(Frame {
                    kind: 1,
                    f: rt_ctor_arg(task, 0),
                });
                task = rt_ctor_arg(task, 1);
            }
            TT_SLEEP => {
                let ms = num(rt_ctor_arg(task, 0));
                PENDING.push(Pending {
                    fire_at: now_ms() + ms,
                    task: task_succeed(unit()),
                    frames,
                    sink,
                });
                return;
            }
            TT_NOW => {
                // `Elm.Kernel.Time.now millisToPosix`: apply the source's
                // `millisToPosix` (carried in arg0) to the current clock.
                let f = rt_ctor_arg(task, 0);
                task = task_succeed(ap1(f, rt_int(now_ms() as i64)));
            }
            TT_SEND_APP => {
                tea_dispatch(rt_ctor_arg(task, 0));
                task = task_succeed(unit());
            }
            TT_SEND_SELF => {
                let router = rt_ctor_arg(task, 0);
                let m = rt_ctor_arg(task, 1);
                manager_send(int_val(router) as usize, MMsg::Self_(m));
                task = task_succeed(unit());
            }
            TT_SPAWN => {
                // Run the spawned task; a `setInterval` binding registers a
                // timer and stashes its canceller id in LAST_CANCELLER (0 = the
                // task carried no canceller). Capture it on the ProcessId so
                // `Process.kill` can stop the timer later. Mirrors the JS
                // `$Process$spawn` capturing `_Task_fork`'s return.
                LAST_CANCELLER = 0;
                run_task(rt_ctor_arg(task, 0), Vec::new(), Sink::Discard);
                let canceller = LAST_CANCELLER;
                LAST_CANCELLER = 0;
                task = task_succeed(ctor(
                    b"ProcessId\0".as_ptr(),
                    0,
                    vec![rt_int(canceller as i64)],
                ));
            }
            TT_SET_INTERVAL => {
                // Register a repeating timer and record its canceller id. The
                // task never completes (like the JS setInterval fork, which
                // returns the canceller without calling `ok`), so stop here.
                let interval = num(rt_ctor_arg(task, 0));
                let tick = rt_ctor_arg(task, 1);
                let id = NEXT_TIMER_ID;
                NEXT_TIMER_ID += 1;
                TIMERS.push(IntervalTimer {
                    id,
                    fire_at: now_ms() + interval,
                    interval,
                    task: tick,
                    alive: true,
                });
                LAST_CANCELLER = id;
                return;
            }
            TT_KILL => {
                // `Process.kill processId`: stop the timer the process's binding
                // registered (a no-op for processes with no canceller).
                let pid = rt_ctor_arg(task, 0);
                let canceller = int_val(rt_ctor_arg(pid, 0)) as u64;
                if canceller != 0 {
                    for t in TIMERS.iter_mut() {
                        if t.id == canceller {
                            t.alive = false;
                        }
                    }
                }
                task = task_succeed(unit());
            }
            TT_HTTP_NEVER => {
                // Native has no HTTP client: the request never completes and
                // delivers nothing (I/O unsupported). Stop this task/process.
                return;
            }
            _ => crash!("unknown task"),
        }
    }
}

unsafe fn run_cmd(cmd: u64, tagger: u64) {
    match ctor_index(cmd) {
        CT_NONE => {}
        CT_BATCH => {
            for c in to_vec(rt_ctor_arg(cmd, 0)) {
                run_cmd(c, tagger);
            }
        }
        CT_MAP => run_cmd(rt_ctor_arg(cmd, 1), tagger_compose(tagger, rt_ctor_arg(cmd, 0))),
        CT_TASK => run_task(rt_ctor_arg(cmd, 0), Vec::new(), Sink::App(tagger)),
        CT_WRITE => out_line(sbytes(rt_ctor_arg(cmd, 0))),
        // Effect-manager leaves are handled by enqueue_manager_effects, not here.
        LEAF => {}
        _ => crash!("unknown command"),
    }
}

unsafe fn tea_dispatch(msg: u64) {
    let next = ap2(TEA_UPDATE, msg, TEA_MODEL);
    TEA_MODEL = rt_tuple_item(next, 0);
    let cmd = rt_tuple_item(next, 1);
    run_cmd(cmd, identity());
    // `Time.every` and every other subscription is now handled by its effect
    // manager: onEffects diffs the sub set and spawns/kills `setInterval`
    // timers, so there is no per-dispatch sub reconciliation here.
    enqueue_manager_effects(cmd, ap1(TEA_SUBSCRIPTIONS, TEA_MODEL));
}

unsafe fn tea_run(impl_: u64) {
    TEA_UPDATE = rt_access(impl_, b"update\0".as_ptr());
    TEA_SUBSCRIPTIONS = rt_access(impl_, b"subscriptions\0".as_ptr());
    let init = ap1(rt_access(impl_, b"init\0".as_ptr()), unit());
    TEA_MODEL = rt_tuple_item(init, 0);
    let initial_cmd = rt_tuple_item(init, 1);
    run_cmd(initial_cmd, identity());
    // Start the effect managers and deliver their first batch of effects.
    instantiate_managers();
    enqueue_manager_effects(initial_cmd, ap1(TEA_SUBSCRIPTIONS, TEA_MODEL));

    loop {
        let now = now_ms();

        // Fire one due pending task first.
        if let Some(i) = PENDING.iter().position(|p| p.fire_at <= now) {
            let p = PENDING.remove(i);
            run_task(p.task, p.frames, p.sink);
            continue;
        }
        // Drop cancelled interval timers, then fire one that is due, running
        // its task (typically a `sendToSelf` into the Time manager) and
        // rescheduling it. Read the fields BEFORE running the task, since the
        // task may reentrantly spawn/kill timers (mutating TIMERS).
        TIMERS.retain(|t| t.alive);
        if let Some(i) = TIMERS.iter().position(|t| t.fire_at <= now) {
            let task = TIMERS[i].task;
            TIMERS[i].fire_at = now + TIMERS[i].interval;
            run_task(task, Vec::new(), Sink::Discard);
            continue;
        }

        // Nothing due: sleep until the earliest deadline, or exit when
        // nothing is pending at all.
        let mut next = f64::INFINITY;
        for p in PENDING.iter() {
            next = next.min(p.fire_at);
        }
        for t in TIMERS.iter() {
            next = next.min(t.fire_at);
        }
        if next.is_infinite() {
            return;
        }
        let wait = next - now_ms();
        if wait > 0.0 {
            std::thread::sleep(std::time::Duration::from_secs_f64(wait / 1000.0));
        }
    }
}

// ============================================================================
// BROWSER RUNTIME — wasm module + thin JS shim ("thick wasm").
//
// The DOM lives only in JavaScript; no wasm module can touch it directly. So
// the wasm module owns the vdom and the TEA loop and drives the real DOM
// through imported host ops (`dom_*`), each keyed by an integer node handle the
// shim assigns. Strings cross as (ptr, len) into linear memory, read by the
// shim during the synchronous call. This mirrors runtime.js's _VDom_render /
// _VDom_applyAttr / _VDom_patch, but in Rust over the native Html ctor values
// (VText/VNode/VKeyed/VMap; AStyle/AAttr/AProp/AEvent).
//
// The shim invokes `alm_browser_start` (NOT the WASI `_start`); the module is
// loaded as a reactor. Only imports actually referenced below become real wasm
// imports the shim must supply.
// ============================================================================


/// The rendered DOM mirror, kept in parallel with the last Html value so the
/// next `view` can be diffed against it. Children are positional (keyed nodes
/// are reconciled by key but still stored in order here). `events` maps each
/// attached DOM listener's event name to its handler-table id, so a patch can
/// update the handler in place or detach it.

/// One live event listener: the decoder to run against the event JSON, the
/// handler options (0 normal, 1 mayStopPropagation, 2 mayPreventDefault, 3
/// custom), and the `Html.map` tagger chain to apply to the decoded message.

/// The last rendered Html value, diffed against the next `view` result.

/// `onUrlRequest` / `onUrlChange` for a `Browser.application`.

// Live subscription resources, rebuilt on each `br_update_subs` (matching
// runtime.js, which clears and re-creates listeners/timers every dispatch).
/// (sub_id, to_msg, tagger) per active `Time.every` interval.
/// (delta?, to_msg, tagger) per active animation-frame subscription.
/// (sub_id, event name, decoder, tagger) per active `Browser.Events` listener.
/// (port name, converter, to_msg, tagger) per active incoming-port subscriber.
/// Suspended tasks awaiting a host callback (sleep / http), indexed by task id.




/// Attach a DOM event listener for `attr` (an AEvent) on `node`, reusing the
/// handler id from `old_events` for the same event name if present (so the
/// shim's listener stays valid and only its decoder/tagger update).

/// Apply one non-event Attribute (style / attribute / property) to a DOM node.
/// Mirrors runtime.js `_VDom_applyAttr` (events are handled by `br_attach_event`).

/// Remove one non-event Attribute from a DOM node. Mirrors runtime.js
/// `_VDom_unapplyAttr`.

/// A non-event attribute's identity (kind + key bytes), so a patch can tell
/// whether the same fact is present in both the old and new attribute lists —
/// runtime.js's `_VDom_attrKey`.

/// Build a real DOM subtree from an Html value, returning its handle mirror.
/// Mirrors runtime.js `_VDom_render`. `tagger` is the `Html.map` chain in force
/// (applied to any event's decoded message).

/// Normalize past `Html.map` wrappers, composing their taggers, so the diff
/// compares the underlying node. Returns (unwrapped html, tagger).

/// Diff `old_html` against `new_html` (whose DOM is mirrored by `old_r`),
/// mutating the DOM in place and returning the new mirror. `parent` is the
/// handle of the enclosing element; when the root node itself is replaced,
/// `is_root` routes to `dom_replace_root`. Mirrors runtime.js `_VDom_patch`.

/// Two namespace Maybes are equal when both are Nothing, or both Just the same
/// string.

/// Detach every event listener under a node being removed, so the shim drops
/// its DOM listeners.

/// Diff the facts (attributes / properties / styles / events) of one element:
/// apply the new ones, unapply the old ones no longer present. Mirrors the
/// attribute half of runtime.js `_VDom_patch`. Returns the new event list.

/// Diff the children of one element. Keyed nodes reconcile by key; plain nodes
/// diff by index (extra old children removed, extra new children appended).
/// Mirrors runtime.js `_VDom_patch`'s child loop / `_VDom_patchKeyed`.

/// Longest-increasing-subsequence over `source` (each new child's old index,
/// or -1 for a freshly rendered node). Returns a mask marking the reused
/// children already in the right relative order, so they can stay put while
/// everything else is moved. Mirrors `_VDom_keyedStable` in runtime.js.

/// Keyed child reconciliation: reuse the DOM node (and patch its subtree) for a
/// matching key, and move only the nodes that actually changed position — the
/// LIS of old indices stays put, everything else is inserted before the next
/// already-placed sibling. Mirrors runtime.js `_VDom_patchKeyed`.



/// Re-`view` the model and patch the DOM. For `Browser.document`/`application`
/// the view is a `{ title, body }` record; the body list is wrapped in a single
/// root element (matching runtime.js) and the title pushed to the host.

/// Turn a view result into the Html node to render. Html for sandbox/element;
/// for document/application, set the title and wrap the body list in a `<div>`.

/// Handle a dispatched message: run `update`, execute its command, re-`view`,
/// patch the DOM, and reconcile subscriptions. Mirrors runtime.js `dispatch`.


/// Run a command, applying `tagger` to any message it ultimately dispatches.
/// Mirrors runtime.js `runCmd`.

/// Drive a task until it suspends (sleep / http) or completes. On completion
/// the message is dispatched; a suspend registers a `PendingTask` the host
/// resumes via `alm_on_timeout` / `alm_on_http`. Mirrors the native
/// `run_task`, but async instead of blocking.

/// The host fired a `Process.sleep` timeout: resume the suspended task.

/// A subscription accumulator, filled by walking the `Sub` tree.

/// Walk a `Sub` tree into `acc`, composing `Sub.map` taggers. Mirrors
/// runtime.js `collectSubs`.

/// Reconcile live subscriptions after a dispatch: tear down every host
/// resource and rebuild from the current model, matching runtime.js
/// `updateSubs` (which clears and re-creates each time).

/// The host fired an interval tick for a `Time.every` subscription.

/// The host delivered an animation frame: dispatch each animation subscription,
/// then request the next frame if any remain.

/// The host fired a document-level `Browser.Events` listener.

/// The host delivered a value on an incoming port.

/// A suspended HTTP request awaiting the host's response callback.

/// Fire an HTTP request through the host. The response arrives via
/// `alm_on_http`, which builds the `Result` and dispatches.


/// Build the `Http.Metadata` record for a response.

/// Turn an expect + response into the `Result Error a` for `toMsg`. Mirrors
/// elm/http's `expect*` handlers (see runtime.js `_Http_defaultHandle`).

/// The host delivered an HTTP response (status 0 == network error).

/// Run a `CmdNav` (push / replace / go), delegating to the host.

/// The JS shim calls this when a DOM event fires: decode the event JSON with
/// the stored handler, dispatch the message, and return a flags bitmask
/// (bit 0 = preventDefault, bit 1 = stopPropagation) for the shim to act on.

/// Entry point the JS shim calls (instead of WASI `_start`): load the program
/// and render + mount the initial view. Phase 2 supports `Browser.sandbox`;
/// other program kinds arrive in later phases.

/// Allocate a buffer inside wasm linear memory for the shim to write into
/// (event JSON, incoming port payloads) before calling back. Leaked — the
/// wasm allocator is bump-only and the browser process is short of a full GC.

/// The current URL as a parsed `Url` record, for `Browser.application`. Set by
/// the shim before start and on every navigation / popstate.

/// The program's flags as a `Json.Value` (set by the shim before start), or 0
/// for none. Supports `()` flags (init ignores the value) and `Json.Value`
/// flags; type-directed decoding of other flag types is not wired.


/// The shim provides the program's flags (a JSON string) before start.

/// Parse a raw URL string into a `Url` record, or the localhost default when it
/// doesn't parse (mirrors runtime.js `_Browser_currentUrl`).


/// The shim sets the current URL before start and whenever it changes.

/// The host reports a URL change (programmatic nav or popstate) for a
/// `Browser.application`: update the current URL and dispatch `onUrlChange`.

// ENTRY — initialize the runtime and the program's globals, then either
// run a `Platform.worker` program or print the entry module's `main`.

extern "C" {
    fn alm_init();
    fn alm_main() -> u64;
}

// Entry point. The host C runtime calls `main`; WASI's crt instead calls
// `__main_argc_argv` (WebAssembly checks signatures strictly, so we provide
// the exact symbol WASI expects rather than a plain `main`). Both just run
// the shared body.
#[no_mangle]
pub unsafe extern "C" fn main(_argc: i32, _argv: *const *const u8) -> i32 {
    // Run the program on a thread with a large stack. Elm code recurses on the
    // native (C) stack for non-tail and mutual recursion (only self-tail-calls
    // become loops), and the 8MB default main-thread stack overflows on the
    // deep recursion typical of recursive-descent parsers and decoders — depth
    // a JS engine's larger, growable stack absorbs. 512MB matches "effectively
    // deep like JS" while staying bounded (a genuine infinite recursion still
    // faults, just later, rather than running unbounded).
    // Ensure the collector is initialised before we spawn the worker.
    gc_ensure_init();
    // DIAG: ALM_MAIN_THREAD=1 runs Elm on the primordial thread (8MB stack —
    // deep recursion will overflow) to discriminate worker-thread
    // registration/suspension bugs from everything else.
    if std::env::var("ALM_MAIN_THREAD").is_ok() {
        return alm_entry();
    }
    match std::thread::Builder::new()
        .stack_size(512 * 1024 * 1024)
        .spawn(|| unsafe {
            // The immix collector scans the collecting thread's own stack (it
            // captures the base at GC time), so this worker needs no explicit
            // registration — the Elm computation runs and collects here.
            let rc = alm_entry();
            // Exit the PROCESS from here, WITHOUT any teardown: returning
            // (and even process::exit, via Darwin's _tlv_exit) runs this
            // thread's TLS destructors, whose registration list lives on
            // the GC heap referenced only from thread-locals — which Boehm
            // does NOT scan. By teardown time those nodes have been
            // collected and recycled, and run_dtors jumps through garbage.
            use std::io::Write;
            let _ = std::io::stdout().flush();
            let _ = std::io::stderr().flush();
            extern "C" {
                fn _exit(code: i32) -> !;
            }
            _exit(rc);
        })
    {
        Ok(h) => h.join().unwrap_or(70),
        // If the thread can't be spawned, fall back to running inline.
        Err(_) => alm_entry(),
    }
}


/// GC-visible pins for allocations that std keeps reachable only through
/// thread-local storage, which the conservative collector does not scan
/// (`thread::current()`'s Arc<Thread> is the known one). One slot per kind.
#[export_name = "alm_TLS_PINS"]
static mut TLS_PINS: [usize; 2] = [0; 2];

unsafe fn alm_entry() -> i32 {
    // Root this thread's std::thread::Thread handle before any Elm runs:
    // its Arc lives on the GC heap and is otherwise reachable only via TLS.
    let t = std::thread::current();
    *std::ptr::addr_of_mut!(TLS_PINS[0]) = std::mem::transmute::<std::thread::Thread, usize>(t);
    runtime_init();
    alm_init();
    let v = alm_main();
    if v == 0 {
        eprintln!("alm: this program has no main");
        return 1;
    }
    if is_int(v) {
        out_line(int_val(v).to_string().as_bytes());
        return 0;
    }
    match deref(v) {
        Value::Ctor { name, index, .. } if cname(*name) == "Program" => {
            // Headless entry (WASI / native): only `Platform.worker` runs here.
            // Browser programs (sandbox/element/document/application) need a DOM
            // and are driven by the JS shim via `alm_browser_start`, not this
            // path — running them headless has no meaningful behavior.
            if *index == PROG_WORKER {
                tea_run(rt_ctor_arg(v, 0));
            }
            0
        }
        Value::Str(_) | Value::StrCat { .. } | Value::StrSlice { .. } => {
            out_line(sbytes(v));
            0
        }
        Value::Float(f) => {
            out_line(fmt_float(*f).as_bytes());
            0
        }
        _ => {
            eprintln!("alm: main is not a printable value");
            1
        }
    }
}
