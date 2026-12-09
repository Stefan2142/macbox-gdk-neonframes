//! mac: the ray-tracing structure's address for the title's own walkers,
//! on Metal.
//!
//! **`MACBOX_BVH_ADDRESS=1`** (default off). A shader view of an
//! acceleration structure (dimension 11, made with no resource) then gives
//! shaders that read its descriptor's address as a number the structure's
//! address (`descriptor::host::structure_location`, upstream pull request
//! #53 by Jay Jay Bos), and on Metal the memory holding it is named in the
//! page table as #53 names it, readable and writable
//! (`crate::metal::pages::name_structure`: the title buffer holding the
//! root, else the pages of the 4 MiB window around it that a wrap holds
//! now). A page leaves that naming when its memory goes. Memory committed
//! in the window later is named only by a naming of a root that is not
//! remembered then (another root in the window, or the same root once it
//! is forgotten: a cut, a buffer release, or 16 other roots named); a root
//! still remembered adds nothing. Off, such a view gives 0, as before:
//! every node read of the title's walkers misses.
//!
//! The switch changes no translation: no shader is translated again and
//! no pipeline is built again for it (the shader cache keys on
//! `gdk_shader::SOURCE_HASH`, `shader_cache.rs`'s own bytes and the
//! translation options; the Metal pipeline cache on the converter's flags).
//!
//! Counters (relaxed adds; made only with the switch on) go to the 5-second
//! "metal frame summary" line as `bvh=[...]` ([`window_text`]), absent with
//! the switch off:
//!
//! `bvh=[addr=on views=<n> placed=<n>(off=<n>) named=<buf>/<win>(<MiB>) empty=<n> covered=<n> cut=<pages> miss=<pages>/<regions>]`
//!
//! - `views`: descriptor slots written with a structure view's address.
//! - `placed`: structure views of placed memory (their address words carry
//!   the placed memory's address, not their `Location`); `off`: those whose
//!   `Location` is neither 0 nor that address.
//! - `named`: structure namings made, by kind (a title buffer, a window)
//!   and the MiB they added; `empty`: roots whose window no wrap held any
//!   page of (nothing named, tried again); `covered`: already named.
//! - `cut`: pages that left a structure naming because their memory went.
//! - `miss`: drained bitmap bits on pages the tables name nothing at (a
//!   read that found nothing, or a write dropped there), and 256 MiB
//!   regions with no block that were read: what the walkers (and any other
//!   shader) still find unnamed.

// Its users are the Windows build's (descriptors, the Metal page table).
#![cfg_attr(not(windows), allow(dead_code))]

use std::sync::atomic::{AtomicU8, AtomicU64, Ordering::Relaxed};

/// 0 unread, 1 off, 2 on.
static ADDRESS: AtomicU8 = AtomicU8::new(0);

#[cfg(test)]
thread_local! {
    /// Tests: the switch on this thread, whatever the environment says.
    static FORCE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Tests: [`address`] on this thread (`None`: the environment's again).
#[cfg(test)]
pub(crate) fn force(switch: Option<bool>) {
    FORCE.with(|f| f.set(switch));
}

#[cfg(test)]
fn forced() -> Option<bool> {
    FORCE.with(std::cell::Cell::get)
}

/// Outside tests the environment alone decides.
#[cfg(not(test))]
#[inline(always)]
fn forced() -> Option<bool> {
    None
}

/// `MACBOX_BVH_ADDRESS=1`: a structure view gives shaders its address, and
/// on Metal the memory holding it is named.
#[inline]
pub(crate) fn address() -> bool {
    if let Some(on) = forced() {
        return on;
    }
    match ADDRESS.load(Relaxed) {
        0 => init(),
        s => s == 2,
    }
}

#[cold]
fn init() -> bool {
    let on = std::env::var_os("MACBOX_BVH_ADDRESS").is_some_and(|v| v == "1");
    if ADDRESS.swap(if on { 2 } else { 1 }, Relaxed) == 0 && on {
        tracing::info!(
            "MACBOX_BVH_ADDRESS=1: a ray-tracing structure view gives shaders its address, and the memory holding it is named"
        );
    }
    on
}

/// Whether the drain counts missed pages.
#[inline]
pub(crate) fn counting() -> bool {
    address()
}

/// The window's counters, in [`window_text`]'s order.
const VIEWS: usize = 0;
const PLACED: usize = 1;
const PLACED_OFF: usize = 2;
const NAMED_BUFFERS: usize = 3;
const NAMED_WINDOWS: usize = 4;
const NAMED_BYTES: usize = 5;
const EMPTY: usize = 6;
const COVERED: usize = 7;
const CUT: usize = 8;
const MISSED_PAGES: usize = 9;
const MISSED_REGIONS: usize = 10;
static COUNTS: [AtomicU64; 11] = [const { AtomicU64::new(0) }; 11];

/// A descriptor slot took a structure view's address.
#[inline]
pub(crate) fn note_view() {
    COUNTS[VIEWS].fetch_add(1, Relaxed);
}

/// A structure view of placed memory, which this switch does not handle;
/// `off`: its `Location` (desc words 4-5) is neither 0 nor the placed
/// memory's address (words 10-11), which is what such a view's address
/// words carry (`descriptor::metal`, the placed fast path).
#[inline]
pub(crate) fn note_placed(off: bool) {
    COUNTS[PLACED].fetch_add(1, Relaxed);
    if off {
        COUNTS[PLACED_OFF].fetch_add(1, Relaxed);
    }
}

/// Pages a structure naming no longer covers because their memory went.
pub(crate) fn note_cut(pages: u64) {
    COUNTS[CUT].fetch_add(pages, Relaxed);
}

/// What naming a structure did (`crate::metal::pages::name_structure`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Naming {
    /// Below 64 KiB or past the table: nothing.
    Outside,
    /// Named already.
    Covered,
    /// The title buffer holding it, of this many bytes.
    Buffer(u64),
    /// This many bytes of a window, named now.
    Window(u64),
    /// A window no wrap held any page of: nothing named, tried again.
    Empty,
}

/// A structure view's memory was named.
pub(crate) fn note_named(how: Naming) {
    match how {
        Naming::Outside => {}
        Naming::Empty => {
            COUNTS[EMPTY].fetch_add(1, Relaxed);
        }
        Naming::Covered => {
            COUNTS[COVERED].fetch_add(1, Relaxed);
        }
        Naming::Buffer(len) => {
            COUNTS[NAMED_BUFFERS].fetch_add(1, Relaxed);
            COUNTS[NAMED_BYTES].fetch_add(len, Relaxed);
        }
        Naming::Window(len) => {
            COUNTS[NAMED_WINDOWS].fetch_add(1, Relaxed);
            COUNTS[NAMED_BYTES].fetch_add(len, Relaxed);
        }
    }
}

/// A drain found `pages` missed pages and `regions` missed regions.
pub(crate) fn note_missed(pages: u64, regions: u64) {
    COUNTS[MISSED_PAGES].fetch_add(pages, Relaxed);
    COUNTS[MISSED_REGIONS].fetch_add(regions, Relaxed);
}

/// The `bvh=[...]` field of the 5-second line, the counters taken; `None`
/// with the switch off (the line is then as before).
pub(crate) fn window_text() -> Option<String> {
    if !address() {
        return None;
    }
    let c: Vec<u64> = COUNTS.iter().map(|c| c.swap(0, Relaxed)).collect();
    Some(text(&c))
}

fn text(c: &[u64]) -> String {
    format!(
        "[addr=on views={} placed={}(off={}) named={}/{}({}MiB) empty={} covered={} cut={} miss={}/{}]",
        c[VIEWS],
        c[PLACED],
        c[PLACED_OFF],
        c[NAMED_BUFFERS],
        c[NAMED_WINDOWS],
        c[NAMED_BYTES] >> 20,
        c[EMPTY],
        c[COVERED],
        c[CUT],
        c[MISSED_PAGES],
        c[MISSED_REGIONS],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_field_reads_its_counters_in_order() {
        let c = [3, 4, 1, 1, 2, 12 << 20, 2, 5, 64, 40, 2];
        assert_eq!(text(&c), "[addr=on views=3 placed=4(off=1) named=1/2(12MiB) empty=2 covered=5 cut=64 miss=40/2]");
    }

    #[test]
    fn forced_switches_hold_on_their_thread_only() {
        force(Some(true));
        assert!(address() && counting());
        let other = std::thread::spawn(forced).join().unwrap();
        assert_eq!(other, None);
        force(Some(false));
        assert!(!counting());
        assert_eq!(window_text(), None, "no field with the switch off");
        force(None);
    }
}
