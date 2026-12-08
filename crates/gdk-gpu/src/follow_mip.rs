//! mac: `MACBOX_TEX_FOLLOW_MIN=1` (default off). With it, the
//! upload pass and the write watch of an eligible title-memory texture
//! follow the MostDetailedMip of the title's views of it instead of the
//! lowest one ever seen (`min_viewed_mip`, which only goes down). A
//! streaming title allocates only the levels it loaded at a texture's
//! address and describes them with its view (it rewrites the same
//! descriptor when levels arrive); the finer levels of the layout lie on
//! other allocations' memory.
//!
//! **The rule.** The followed level is the FINEST MostDetailedMip among the
//! texture's LIVE described views: one count per level of the descriptor
//! slots that hold a view of it now (a default view counts as level 0). A
//! view finer than what the pass holds lowers it at once, when the view is
//! made, and the slot waits for those levels' upload (as `needs_mip_upload`
//! does without the switch); a draw through any live slot therefore only
//! ever samples uploaded, watched levels, whatever the other slots hold.
//! The followed level rises only when the slots holding the finer views are
//! rewritten or cleared, and the watch narrows only after it stayed up for
//! [`narrow_frames`] frames (`MACBOX_TEX_FOLLOW_NARROW_FRAMES`, default 8):
//! widening is immediate. Views are always made as the title asks (no
//! clamped views: `Load`, `GetDimensions` and `SampleLevel` see the levels
//! the title described). A stale copy of a finer descriptor in another live
//! slot keeps the texture at that level: counted per path (`pin=`).
//!
//! The rules are plain functions here (tested on the host); the Metal
//! texture code applies them (`crate::metal::texture`, its `follow` flag,
//! fixed when the texture is made: off for every texture with the switch
//! off, so the hot paths read a plain field, never this switch).
//!
//! A following texture keeps: `latest`, the followed level (`NONE` before a
//! view); `held`, the first level its hashes are verified and its memory
//! watched from, set by the upload pass; the level its tracker covers. A
//! per-subresource hash always says what the host texture holds (0 or 1:
//! zeros, else that content, 2: uploaded, content unknown), so levels a rise
//! drops keep theirs; a later pass that covers them again re-reads and
//! compares them by content ("rechecks" them) before trusting them.
//!
//! Counters (always compiled; plain adds, only ever made with the switch on)
//! go to the long-frame line and the 5-second "metal cpu breakdown" line as
//! `fol=[...]` ([`text`]), `fol=off` with the switch off.

// Off Windows only the rules and their tests are used.
#![cfg_attr(not(windows), allow(dead_code))]

use std::sync::atomic::Ordering::Relaxed;
use std::sync::atomic::{AtomicU8, AtomicU64};

/// "No level": no described view yet / nothing uploaded yet.
pub(crate) const NONE: u8 = u8::MAX;

/// Levels counted per texture (a view's level past the last counts there).
pub(crate) const LEVELS: usize = 16;

/// 0: not asked; 1: off; 2: on.
static STATE: AtomicU8 = AtomicU8::new(0);

#[cfg(test)]
thread_local! {
    /// Tests: the switch and the narrowing delay for this thread only.
    static FORCE: std::cell::Cell<Option<(bool, u64)>> = const { std::cell::Cell::new(None) };
}

/// Tests: `MACBOX_TEX_FOLLOW_MIN` as `on` and a narrowing delay of `frames`
/// for the textures and heaps this thread makes (`None`: as the process).
#[cfg(test)]
pub(crate) fn force(v: Option<(bool, u64)>) {
    FORCE.with(|f| f.set(v));
}

/// Tests that count, make following textures or use the upload queues:
/// one at a time.
#[cfg(test)]
pub(crate) static TEST_SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Whether `MACBOX_TEX_FOLLOW_MIN=1`. Asked when a texture or a heap is
/// made (one relaxed load after the first call) and by the report lines.
pub(crate) fn on() -> bool {
    #[cfg(test)]
    if let Some((on, _)) = FORCE.with(|f| f.get()) {
        return on;
    }
    match STATE.load(Relaxed) {
        0 => init(),
        s => s == 2,
    }
}

#[cold]
fn init() -> bool {
    let on = std::env::var_os("MACBOX_TEX_FOLLOW_MIN").is_some_and(|v| v == "1");
    if STATE.swap(if on { 2 } else { 1 }, Relaxed) == 0 && on {
        tracing::info!(
            narrow_frames = narrow_frames(),
            "MACBOX_TEX_FOLLOW_MIN=1: texture uploads and write watches follow the finest live view's MostDetailedMip"
        );
    }
    on
}

/// Frames the followed level must stay above the held one before the watch
/// narrows (`MACBOX_TEX_FOLLOW_NARROW_FRAMES`, default 8; 0: at the next pass).
pub(crate) fn narrow_frames() -> u64 {
    #[cfg(test)]
    if let Some((_, n)) = FORCE.with(|f| f.get()) {
        return n;
    }
    static N: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("MACBOX_TEX_FOLLOW_NARROW_FRAMES").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(8)
    })
}

/// Why a texture stays on today's behaviour (the `left=` counts, when made
/// with the switch on; [`Left::GpuWritten`] when one turns GPU-written while
/// following a level above 0).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Left {
    /// A render, depth or unordered-access target (never uploaded).
    Target,
    /// One mip.
    OneMip,
    /// Not 2D or 2D array as made (3D, multisampled).
    Kind,
    /// No per-subresource spans: an XOR layout (its spans are the whole
    /// range) or no console layout.
    NoSpans,
    /// Made shader-writable (a UAV can write it in place).
    Writable,
    GpuWritten,
}

/// Whether a texture follows its views: not a target, more than one mip,
/// made 2D or 2D array, its per-subresource spans known, and not
/// shader-writable (a UAV of it writes it on the GPU, and the title-memory
/// copy-back of such textures writes every level back).
pub(crate) fn eligible(target: bool, mips: u32, two_d: bool, spans: bool, writable: bool) -> Result<(), Left> {
    if target {
        Err(Left::Target)
    } else if mips <= 1 {
        Err(Left::OneMip)
    } else if !two_d {
        Err(Left::Kind)
    } else if !spans {
        Err(Left::NoSpans)
    } else if writable {
        Err(Left::Writable)
    } else {
        Ok(())
    }
}

/// What noted a view level.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Path {
    /// A view with a description: its MostDetailedMip.
    Srv,
    /// A view without one: all of it, from 0.
    Default,
    /// A copy source (`refresh_now`): uploads every level for that copy,
    /// the followed level unchanged.
    Copy,
}

/// The finest level some live slot views (`counts` per level), if any.
pub(crate) fn finest(counts: &[u32]) -> Option<u8> {
    counts.iter().position(|&n| n > 0).map(|l| l as u8)
}

/// The level the pass and the tracker of a texture work from: its followed
/// level `latest` (0 with none: nothing waits for a view), unless that lies
/// above `base` (what it holds or watches now) and has not stayed there
/// `n` frames since `since` (then `base`: no narrowing yet). A finer one
/// widens at once.
pub(crate) fn target(latest: u8, base: u8, since: u64, frame: u64, n: u64) -> u8 {
    let l = if latest == NONE { 0 } else { latest };
    if base == NONE || l <= base || frame >= since.saturating_add(n) { l } else { base }
}

/// One upload pass of a following texture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Plan {
    /// The first mip it plans (0 for a copy source's pass).
    pub(crate) from: u32,
    /// The level its watch and hashes cover after it.
    pub(crate) held: u8,
    /// Mips `[from, recheck)` were not watched since their last look: they
    /// are re-read and compared by content.
    pub(crate) recheck: u32,
}

/// The pass's plan: from `level` ([`target`]), never below what its
/// tracker covers (`watched`, a tracked texture's tracker level: a lowering
/// that came after the tracker was made waits for the next pass, which
/// widens it, its slot waiting meanwhile); every level for a copy source.
pub(crate) fn plan(level: u8, watched: Option<u8>, held_before: u8, tried: bool, copy: bool, mips: u32) -> Plan {
    let top = mips.max(1) - 1;
    let lv = |l: u8| if l == NONE { 0 } else { u32::from(l).min(top) };
    let used = match watched {
        Some(w) => lv(level).max(lv(w)),
        None => lv(level),
    };
    let from = if copy { 0 } else { used };
    let recheck = if tried && held_before != NONE { u32::from(held_before).min(mips) } else { 0 };
    Plan { from, held: used as u8, recheck: recheck.max(from) }
}

/// The bytes `[lo, hi)` of a `len`-byte layout the watch covers for
/// `level`: the bounding range of the spans of mips `level..` over every
/// slice (`spans` per `slice * mips + mip`); all of it for level 0 or none.
pub(crate) fn watch_range(spans: &[(usize, usize)], mips: u32, level: u8, len: usize) -> (usize, usize) {
    if level == 0 || level == NONE || spans.is_empty() || mips == 0 {
        return (0, len);
    }
    let level = u32::from(level).min(mips - 1);
    let (mut lo, mut hi) = (usize::MAX, 0);
    for (sub, &(a, b)) in spans.iter().enumerate() {
        if sub as u32 % mips >= level && a < b {
            lo = lo.min(a);
            hi = hi.max(b);
        }
    }
    if lo >= hi { (0, len) } else { (lo, hi.min(len)) }
}

/// A cached descriptor entry's view of a following texture: the level it
/// asked for, its path and view dimension.
pub(crate) fn pack_cached(asked: u32, path: Path, dim: u8) -> u32 {
    let p = match path {
        Path::Srv => 0,
        Path::Default => 1,
        Path::Copy => 2,
    };
    asked.min(255) | p << 16 | u32::from(dim) << 24
}

pub(crate) fn unpack_cached(v: u32) -> (u32, Path, u8) {
    let path = match (v >> 16) & 0xff {
        1 => Path::Default,
        2 => Path::Copy,
        _ => Path::Srv,
    };
    (v & 0xff, path, (v >> 24) as u8)
}

/// The counters, in [`text`]'s order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub(crate) enum C {
    /// Textures following a level above 0 (a gauge: never a delta).
    Following,
    /// Views noted on following textures, by path.
    NoteSrv,
    NoteDefault,
    NoteCopy,
    /// Lowerings (a finer view than followed) and the bytes uploaded for the
    /// levels they brought back (rechecked ones whose content changed or
    /// that were never uploaded).
    Lower,
    LowerBytes,
    /// Rises (the finest live view went coarser) and the mips (per slice)
    /// the passes then dropped from the watch.
    Rise,
    RiseMips,
    /// First uploads that planned from a level above 0, the levels they
    /// skipped and the detiled bytes of those the old code would have
    /// uploaded (not all-unmapped or unwrapped; all-zero ones are left out
    /// only with `MACBOX_DIAG_UPLOAD_PROBES`, which reads them).
    FirstTrim,
    FirstTrimLevels,
    FirstTrimBytes,
    /// First uploads with no described view yet (from 0, no wait).
    FirstNoView,
    /// Passes that ended with a live view finer than the held level and no
    /// upload due (from the slot counts, not the plan): must stay 0.
    Below,
    /// Views made (or a cached one written again) finer than the held level
    /// with no upload of them due: must stay 0.
    Unheld,
    /// Textures whose tracker leaves part of the layout out, and those
    /// bytes (gauges: as they are now).
    Narrowed,
    NarrowedBytes,
    /// Trackers replaced because the followed level moved.
    Retrack,
    /// Copy and resolve destinations brought up to date (every level)
    /// before the GPU writes them.
    CopyTo,
    /// A view written into a slot while another live slot of the same
    /// texture views a finer level (the finer one is followed), by path of
    /// the write: heap scan, descriptor write, cached entry, other.
    PinSync,
    PinMirror,
    PinCache,
    PinOther,
    /// A texture's `tracked` lock taken on the view-write path (a view
    /// noted, a slot's level counted), and the summed wait for it (ns).
    ViewLocks,
    ViewLockWaitNs,
    LeftTarget,
    LeftOneMip,
    LeftKind,
    LeftNoSpans,
    LeftWritable,
    LeftGpuWritten,
}

pub(crate) const COUNTS: usize = C::LeftGpuWritten as usize + 1;

static COUNT: [AtomicU64; COUNTS] = [const { AtomicU64::new(0) }; COUNTS];

#[inline]
pub(crate) fn add(c: C, n: u64) {
    COUNT[c as usize].fetch_add(n, Relaxed);
}

#[inline]
pub(crate) fn sub(c: C, n: u64) {
    COUNT[c as usize].fetch_sub(n, Relaxed);
}

#[cfg(test)]
pub(crate) fn get(c: C) -> u64 {
    COUNT[c as usize].load(Relaxed)
}

pub(crate) fn left(why: Left) {
    add(
        match why {
            Left::Target => C::LeftTarget,
            Left::OneMip => C::LeftOneMip,
            Left::Kind => C::LeftKind,
            Left::NoSpans => C::LeftNoSpans,
            Left::Writable => C::LeftWritable,
            Left::GpuWritten => C::LeftGpuWritten,
        },
        1,
    );
}

pub(crate) fn note(path: Path) {
    add(
        match path {
            Path::Srv => C::NoteSrv,
            Path::Default => C::NoteDefault,
            Path::Copy => C::NoteCopy,
        },
        1,
    );
}

/// A pin by a write through `via` (`crate::diag_uploads::via`'s source nibble).
pub(crate) fn pin(via: u8) {
    use crate::diag_uploads::via as v;
    add(
        match via & 0xf {
            v::SYNC => C::PinSync,
            v::MIRROR => C::PinMirror,
            v::CACHE => C::PinCache,
            _ => C::PinOther,
        },
        1,
    );
}

pub(crate) fn sums() -> [u64; COUNTS] {
    std::array::from_fn(|i| COUNT[i].load(Relaxed))
}

/// Work for the next frame's scan of viewed textures: a tracker was
/// replaced (its cached bits are read afresh), or a narrowing waits
/// ([`take_flags`]).
static FLAGS: AtomicU8 = AtomicU8::new(0);
pub(crate) const RETRACKED: u8 = 1;
pub(crate) const NARROW: u8 = 2;

pub(crate) fn flag(f: u8) {
    FLAGS.fetch_or(f, Relaxed);
}

/// The flags set since the last call (one relaxed load when none was:
/// always so with the switch off).
pub(crate) fn take_flags() -> u8 {
    if FLAGS.load(Relaxed) == 0 { 0 } else { FLAGS.swap(0, Relaxed) }
}

/// `fol=[...]`: what the counters added from `before` to `now` (the
/// gauges as they are now), or `fol=off` with the switch off.
pub(crate) fn text(now: &[u64; COUNTS], before: &[u64; COUNTS], on: bool) -> String {
    if !on {
        return "off".into();
    }
    let d = |c: C| now[c as usize].wrapping_sub(before[c as usize]);
    let kib = |c: C| d(c) >> 10;
    let gauge = |c: C| now[c as usize] as i64;
    format!(
        "[on={} srv={} def0={} copy0={} lower={}({}KiB) rise={}({}mips) first_trim={}({}lv {}KiB) noview={} below={} \
         unheld={} watch={}(-{}KiB) retrack={} copy_to={} pin=[sync={} mirror={} cache={} other={}] \
         vlock={}({:.2}ms) left=[target={} mip1={} kind={} xor={} writable={} gpu={}]]",
        gauge(C::Following),
        d(C::NoteSrv),
        d(C::NoteDefault),
        d(C::NoteCopy),
        d(C::Lower),
        kib(C::LowerBytes),
        d(C::Rise),
        d(C::RiseMips),
        d(C::FirstTrim),
        d(C::FirstTrimLevels),
        kib(C::FirstTrimBytes),
        d(C::FirstNoView),
        d(C::Below),
        d(C::Unheld),
        gauge(C::Narrowed),
        gauge(C::NarrowedBytes) >> 10,
        d(C::Retrack),
        d(C::CopyTo),
        d(C::PinSync),
        d(C::PinMirror),
        d(C::PinCache),
        d(C::PinOther),
        d(C::ViewLocks),
        d(C::ViewLockWaitNs) as f64 / 1e6,
        d(C::LeftTarget),
        d(C::LeftOneMip),
        d(C::LeftKind),
        d(C::LeftNoSpans),
        d(C::LeftWritable),
        d(C::LeftGpuWritten),
    )
}

/// The 5-second line's `fol=`: what the counters added since its last call.
pub(crate) fn take_window_text() -> String {
    static WINDOW: [AtomicU64; COUNTS] = [const { AtomicU64::new(0) }; COUNTS];
    let now = sums();
    let before: [u64; COUNTS] = std::array::from_fn(|i| WINDOW[i].swap(now[i], Relaxed));
    text(&now, &before, on())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 2D layout of 4 mips, smallest first (tail at 0, mip 0 last).
    fn spans_2d() -> Vec<(usize, usize)> {
        // mip 0, 1, 2, 3
        vec![(0x5000, 0x15000), (0x1000, 0x5000), (0x400, 0x1000), (0, 0x400)]
    }

    #[test]
    fn follow_mip_the_finest_live_view_is_followed() {
        assert_eq!(finest(&[0; LEVELS]), None);
        let mut c = [0u32; LEVELS];
        c[3] = 2;
        assert_eq!(finest(&c), Some(3));
        // A stale copy of the creation view in another live slot pins 0.
        c[0] = 1;
        assert_eq!(finest(&c), Some(0));
        // The title rewrites that descriptor: the pin goes.
        c[0] = 0;
        c[3] += 1;
        assert_eq!(finest(&c), Some(3));
    }

    #[test]
    fn follow_mip_view_0_then_3_trims_mips_0_to_2_from_upload_and_watch() {
        let spans = spans_2d();
        let first = plan(target(0, NONE, 0, 1, 8), Some(0), NONE, false, false, 4);
        assert_eq!(first, Plan { from: 0, held: 0, recheck: 0 });
        assert_eq!(watch_range(&spans, 4, 0, 0x15000), (0, 0x15000));
        // The slot rewritten to 3 at frame 10: no narrowing before frame 18.
        assert_eq!(target(3, first.held, 10, 17, 8), 0);
        let lv = target(3, first.held, 10, 18, 8);
        assert_eq!(lv, 3);
        assert_eq!(plan(lv, Some(3), first.held, true, false, 4), Plan { from: 3, held: 3, recheck: 3 });
        assert_eq!(watch_range(&spans, 4, 3, 0x15000), (0, 0x400), "mips 0-2 are not watched");
        // A first pass after the rewrite takes 3 at once (nothing held yet).
        assert_eq!(target(3, NONE, 10, 10, 8), 3);
    }

    #[test]
    fn follow_mip_finer_views_widen_at_once() {
        assert_eq!(target(1, 3, 100, 100, 8), 1, "a finer level never waits");
        assert_eq!(plan(1, Some(3), 3, true, false, 4).from, 3, "the old tracker holds the pass at 3 (its slot waits)");
        assert_eq!(plan(1, Some(1), 3, true, false, 4), Plan { from: 1, held: 1, recheck: 3 });
        assert_eq!(watch_range(&spans_2d(), 4, 1, 0x15000), (0, 0x5000));
    }

    #[test]
    fn follow_mip_alternating_views_do_not_narrow() {
        // 0, 3, 0, 3 ... each frame: the rise never stays 8 frames.
        let mut since = 0;
        for frame in 0..40u64 {
            if frame % 2 == 1 {
                since = frame;
                assert_eq!(target(3, 0, since, frame, 8), 0);
            } else {
                assert_eq!(target(0, 0, since, frame, 8), 0);
            }
        }
        assert_eq!(target(3, 0, 41, 49, 8), 3, "once it stays up 8 frames it narrows");
        assert_eq!(target(3, 0, 41, 41, 0), 3, "0: at once");
    }

    #[test]
    fn follow_mip_copy_pass_plans_every_level_and_keeps_the_held_one() {
        let p = plan(3, Some(3), 3, true, true, 4);
        assert_eq!(p, Plan { from: 0, held: 3, recheck: 3 }, "mips 0-2 rechecked by content, watch unchanged");
        assert_eq!(plan(3, Some(3), NONE, false, true, 4), Plan { from: 0, held: 3, recheck: 0 });
    }

    #[test]
    fn follow_mip_rise_then_lower_rechecks_the_dropped_levels() {
        let rise = plan(2, Some(2), 0, true, false, 5);
        assert_eq!(rise, Plan { from: 2, held: 2, recheck: 2 }, "nothing rechecked on a rise");
        let lower = plan(0, Some(0), rise.held, true, false, 5);
        assert_eq!(lower, Plan { from: 0, held: 0, recheck: 2 }, "mips 0-1 were not watched: rechecked");
    }

    #[test]
    fn follow_mip_watch_range_follows_the_level_per_slice() {
        let one = spans_2d();
        let mut two = one.clone();
        two.extend(one.iter().map(|&(a, b)| (a + 0x15000, b + 0x15000)));
        let len = 0x2a000;
        assert_eq!(watch_range(&two, 4, 0, len), (0, len));
        assert_eq!(watch_range(&two, 4, NONE, len), (0, len));
        assert_eq!(watch_range(&two, 4, 2, len), (0, 0x16000));
        assert_eq!(watch_range(&one, 4, 9, 0x15000), (0, 0x400));
    }

    #[test]
    fn follow_mip_kinds_as_decided() {
        assert_eq!(eligible(false, 10, true, true, false), Ok(()));
        assert_eq!(eligible(false, 10, false, true, false), Err(Left::Kind));
        assert_eq!(eligible(false, 1, true, true, false), Err(Left::OneMip));
    }

    #[test]
    fn follow_mip_xor_layouts_stay_on_todays_behaviour() {
        assert_eq!(eligible(false, 10, true, false, false), Err(Left::NoSpans));
        assert_eq!(watch_range(&[], 10, 3, 4096), (0, 4096));
    }

    #[test]
    fn follow_mip_targets_and_writable_are_excluded() {
        assert_eq!(eligible(true, 10, true, true, false), Err(Left::Target));
        assert_eq!(eligible(false, 10, true, true, true), Err(Left::Writable));
    }

    #[test]
    fn follow_mip_no_view_means_no_wait() {
        assert_eq!(target(NONE, NONE, 0, 0, 8), 0);
        assert_eq!(plan(target(NONE, NONE, 0, 0, 8), Some(0), NONE, false, false, 4), Plan { from: 0, held: 0, recheck: 0 });
    }

    #[test]
    fn follow_mip_cached_entries_and_text() {
        for path in [Path::Srv, Path::Default, Path::Copy] {
            assert_eq!(unpack_cached(pack_cached(3, path, 9)), (3, path, 9));
        }
        let before = [0; COUNTS];
        let mut now = [0; COUNTS];
        now[C::Following as usize] = 7;
        now[C::Lower as usize] = 2;
        now[C::LowerBytes as usize] = 3 << 10;
        now[C::Narrowed as usize] = 4;
        now[C::NarrowedBytes as usize] = 640 << 10;
        now[C::PinSync as usize] = 5;
        assert_eq!(text(&now, &before, false), "off");
        // The gauges show as they are, the rest as deltas.
        assert_eq!(
            text(&now, &now, true),
            "[on=7 srv=0 def0=0 copy0=0 lower=0(0KiB) rise=0(0mips) first_trim=0(0lv 0KiB) noview=0 below=0 \
             unheld=0 watch=4(-640KiB) retrack=0 copy_to=0 pin=[sync=0 mirror=0 cache=0 other=0] \
             vlock=0(0.00ms) left=[target=0 mip1=0 kind=0 xor=0 writable=0 gpu=0]]"
        );
        assert!(text(&now, &before, true).contains(" lower=2(3KiB) "));
        assert!(text(&now, &before, true).contains(" pin=[sync=5 "));
    }
}
