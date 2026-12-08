//! mac: the per-texture upload record (with view fields, view-mip events
//! and content hashes):
//! `MACBOX_DIAG_UPLOAD_LOG=<file>`, only with `MACBOX_DIAG_UPLOAD_PROBES=1`
//! (`crate::diag_ds::probes_on`; off by default: one relaxed load per
//! uploaded texture and per view made, the probes' own). A POSIX path
//! (`/...`) is taken as `Z:\...`.
//!
//! One `U` record per texture the upload pass gave upload commands (where
//! the `first=` / `re=` counters count it), one `V` record per view-mip
//! event (a view made for a title texture, or a copy from it: see
//! `crate::metal::texture::note_viewed_mip_from`), and with
//! `MACBOX_DIAG_UPLOAD_HASH=1` (default off) `H` records after a `first`
//! one. All go into one bounded ring (atomics only) from the thread that
//! made them (dropped and counted when full: never a wait); a low-priority
//! thread ("macbox uploads") writes them out as text every 25 ms. Never to
//! the game log.
//!
//! ```text
//! # macbox uploads v2 start_unix=<s.micros>
//! U <frame> <memory> <layout_size> <bytes> <min_mip>..<mips> <slices> <w>x<h> <fmt> first|re <keys> <overlap> mv=<m|-> views=<n> md=<a>..<b>|- lod=<a>..<b>|- set=<via>@-<n>|- setw=<w4>/<w5>/<w7>|- srv=<m>@-<n>|- last=<via>|- slots=<n> mds=<mask> below=<bytes>|- from=<bytes>|- chg=<in>/<out>|- up=<mask> zero=<mask> unmap=<mask> mb=<b0>,<b1>,.. hashes=<n> fol=<latest>:<held>-><held>[c]|- [skip=<frames>]
//! H <memory> <slice>.<mip>=<linear>/<tiled> ...      up to 4 per line, after their U line
//! V <frame> <memory> <kind> md=<m> mips=<n> lod=<f>|- w=<w4>/<w5>/<w7>|- via=<via> mv=<before>-><after> up=-<n>|y|no fol=<before>-><after>|- [UNHELD]
//! # time <ms> frame <f>               about once a second (frame -> time for the 10 s windows)
//! # dropped=<n> at frame <f>          when records were lost to a full ring (cumulative)
//! # cap reached: ...                  once, at MACBOX_DIAG_UPLOAD_LOG_MAX_MB (512)
//! ```
//!
//! `U` (the first 12 fields as v1). `frame`: the last presented frame (the
//! "metal long frame" line's `frame=`; the upload counts in `frame + 1`'s
//! line). `memory`: the title address (hex). `layout_size`: the texture's
//! whole tiled size, bytes. `bytes`: the linear bytes of this upload's
//! commands (what `first=` / `re=` add). `min_mip..mips`: the mips the pass
//! planned (`min_mip` is the one it used). `slices`, width x height of mip
//! 0, the host format number. `keys`: host textures keyed at this exact
//! address (`BY_MEMORY`, this one included). `overlap` (`first` only; `-`
//! for `re`): `<start>@-<frames ago>` of an earlier host texture whose title
//! range overlaps this one's (of the 16 nearest by start that ever had a
//! first upload; kept for the run), the frame of its first upload; `0` if
//! none. Then, v2: `mv`: the texture's `min_viewed_mip` as the pass read it
//! (`-`: no view noted, so the pass used 0). `views`: view-mip events noted
//! on this host texture so far (`V` lines; cached descriptor hits make
//! none). `md`: the lowest and highest most-detailed mip over them. `lod`:
//! the lowest and highest ResourceMinLODClamp of those with a description.
//! `set`: the path ([`via_name`]) of the event that last lowered `mv`, and
//! how many frames before this record; `setw`: that view's description
//! words 4, 5 and 7 as the title wrote them (for a 2D SRV MostDetailedMip,
//! MipLevels, ResourceMinLODClamp as a float; `-` for a view without a
//! description or a copy). `srv`: the most-detailed mip of the latest view
//! with a description (the title's first resident mip as its SRV says) and
//! how many frames ago it was noted. `last`: the latest event's path.
//! `slots`: live descriptor-heap slots naming the texture now (its
//! `live_slots`). `mds`: the set of most-detailed mips over all its events
//! as a bit mask (bit 15 = 15 or more): NOT the live slots' distinct
//! values, which would need a scan of the heaps per upload. `below`: of
//! `bytes`, the bytes of mips finer than `srv` (uploaded though the title's
//! latest view does not take them; `-` without `srv`). `from`: the layout's
//! bytes from its start that mip `srv` and the coarser ones take
//! (`Layout::bytes_from`; the title's own set ends there). `chg` (`re` of
//! watched memory only, else `-`): the changed 64 KiB pages that made this
//! upload, inside `[0, from)` / not (at or past `from`, or all when `from`
//! is unknown). `up` / `zero` / `unmap`: bit masks over mips (any slice):
//! uploaded; found all zero (skipped); all pages unmapped or unwrapped
//! (skipped). `mb`: the bytes uploaded per mip, mip 0 first (up to 16).
//! `hashes`: subresources in the `H` lines that follow (0 unless
//! `MACBOX_DIAG_UPLOAD_HASH=1`; `first` only, at most 64). `fol` (with
//! `MACBOX_TEX_FOLLOW_MIN=1`; `-` for a texture that does not follow its
//! latest view, so always with the switch off): the latest view's
//! MostDetailedMip as the pass found it (`-`: none yet), the level the pass
//! found held and the one it left held (`crate::follow_mip`); `c`: a copy
//! source's pass (every level planned, the held level unchanged). The pass
//! planned from `min_mip`; mips from `min_mip` below the held-before level
//! were rechecked by content. `skip` (with `MACBOX_TEX_SKIP_UNNAMED=1`;
//! absent otherwise, so never with the switch off): on the first upload of
//! a texture the drains left out, the frames since its first skip.
//!
//! `H`: per subresource of a `first` upload, `<slice>.<mip>=` the hash of
//! the detiled (linear) bytes written to the host texture, then of the
//! tiled title bytes they were read from (the pass's own hash; 1 = all
//! zero). The linear hash does not depend on the address or the swizzle,
//! so identical content at different addresses matches.
//!
//! `V`: `kind`: the view's D3D12 dimension ([`kind_name`]; `all` for a view
//! without a description, `copy` for a copy source). `md`, `mips`: its most
//! detailed mip and mip count (clamped to the texture as the view is made).
//! `lod`: its ResourceMinLODClamp as the title wrote it (`-`: none). `w`:
//! its description words 4, 5 and 7 raw (as `setw`).
//! `via`: the code path ([`via_name`]). `mv`: the texture's
//! `min_viewed_mip` before and after (`-` = none yet). `up`: whether the
//! upload pass had uploaded this host texture, frames since its first
//! upload record (`y`: tried before the probes saw a first upload; `no`).
//! `fol`: a following texture's followed level before and after the
//! event (`-` for one that does not follow). `UNHELD`: the follow switch's
//! view check failed (a view finer than the texture holds with no upload
//! due; `mv` then shows the held level): must never appear.
//!
//! Cost (probes and the log on): the timer slots
//! `q.execute.upload.probe.record` (pool threads summed; one `BY_MEMORY`
//! mutex, for a `first` the ranges' mutex and a B-tree lookup and insert,
//! the texture's diag mutex, the ring's few atomics per entry),
//! `probe.view_mip` (per view-mip event: the texture's diag mutex and one
//! ring entry, on the descriptor thread) and, with the hash switch only,
//! `q.execute.upload.probe.hash` (one pass over each first-uploaded
//! subresource's linear bytes, ~the cost of the pass's own tiled hash).
//! Off (no probes): nothing here runs; the callers' guard is one relaxed
//! load.

// Off Windows the upload pass that records has no callers.
#![cfg_attr(not(windows), allow(dead_code))]

use std::sync::Mutex;
use std::sync::atomic::Ordering::{Acquire, Relaxed, Release};
use std::sync::atomic::{AtomicU8, AtomicU64, fence};

/// A ring entry's words (plus its sequence word: 128 bytes an entry).
const WORDS: usize = 15;
/// Entries (8 MiB of ring; not touched while the log is off).
const CAP: usize = 1 << 16;
/// Kinds, in the top 4 bits of word 0 (the frame below them).
const KIND_U: u64 = 0;
const KIND_V: u64 = 1;
const KIND_H: u64 = 2;
/// The second half of a `U` record (joined to its line by the writer).
const KIND_M: u64 = 3;
const FRAME_MASK: u64 = (1 << 60) - 1;
/// Subresource hashes per `H` entry, and per `first` record.
const H_PER_ENTRY: usize = 4;
pub(crate) const MAX_HASHES: usize = 64;
/// "none" for the 8-bit mip fields.
const NONE8: u64 = 0xff;

#[repr(align(64))]
struct Entry([AtomicU64; WORDS + 1]);

static RING: [Entry; CAP] = [const { Entry([const { AtomicU64::new(0) }; WORDS + 1]) }; CAP];
static HEAD: AtomicU64 = AtomicU64::new(0);
/// The writer's next record.
static TAIL: AtomicU64 = AtomicU64::new(0);
static DROPPED: AtomicU64 = AtomicU64::new(0);

/// 0: not asked; 1: off; 2: on.
static STATE: AtomicU8 = AtomicU8::new(0);

/// Whether the log is open (probes on and `MACBOX_DIAG_UPLOAD_LOG` set and
/// opened). The first call opens it; then one relaxed load.
pub(crate) fn on() -> bool {
    match STATE.load(Relaxed) {
        0 => {
            // Once: several upload threads may get here together; one opens
            // the file and starts the writer, the others wait for its answer.
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| {
                let on = init();
                STATE.store(if on { 2 } else { 1 }, Relaxed);
            });
            STATE.load(Relaxed) == 2
        }
        s => s == 2,
    }
}

/// Whether `first` uploads hash their linear bytes per subresource for the
/// `H` lines: `MACBOX_DIAG_UPLOAD_HASH=1` (default off) with the log on.
pub(crate) fn hash_on() -> bool {
    static HASH: AtomicU8 = AtomicU8::new(0);
    match HASH.load(Relaxed) {
        0 => {
            let on = on() && std::env::var_os("MACBOX_DIAG_UPLOAD_HASH").is_some_and(|v| !v.is_empty() && v != "0");
            HASH.store(if on { 2 } else { 1 }, Relaxed);
            on
        }
        s => s == 2,
    }
}

#[cold]
fn init() -> bool {
    let path = std::env::var("MACBOX_DIAG_UPLOAD_LOG")
        .ok()
        .filter(|p| !p.is_empty() && crate::diag_ds::probes_on());
    let mut on = false;
    if let Some(path) = path {
        let path = if path.starts_with('/') {
            format!("Z:{}", path.replace('/', "\\"))
        } else {
            path
        };
        match std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        {
            Ok(file) => {
                let started = std::thread::Builder::new()
                    .name("macbox uploads".into())
                    .spawn(move || writer(file));
                on = started.is_ok();
                tracing::info!(path = %path, "metal upload records");
            }
            Err(e) => tracing::warn!(path = %path, error = %e, "metal upload records: cannot open"),
        }
    }
    on
}

/// Path tags of view-mip events ([`via_name`]): where the call came from
/// (low nibble) and what the view was (high nibble).
pub(crate) mod via {
    /// `MetalHeap::sync_changed`: the title copied our view records into
    /// its heap as bytes (a descriptor copy seen by the heap scan).
    pub(crate) const SYNC: u8 = 1;
    /// `MetalHeap::mirror`: a descriptor write call into a shader-visible
    /// heap (`Create*View` / `CopyDescriptors`).
    pub(crate) const MIRROR: u8 = 2;
    /// `MetalTexture::refresh_now`: the texture as a copy source (it sets
    /// `min_viewed_mip` to 0).
    pub(crate) const COPY: u8 = 3;
    /// Any other caller of the descriptor `entry` (tests).
    pub(crate) const OTHER: u8 = 4;
    /// a cached descriptor entry of a texture that follows its latest
    /// view (`MACBOX_TEX_FOLLOW_MIN`), written into a slot again (no other
    /// cache hit makes an event).
    pub(crate) const CACHE: u8 = 5;
    /// `texture_entry` with a description (descriptor/metal.rs `level`).
    pub(crate) const SRV: u8 = 0x10;
    /// `texture_entry` without one: the whole texture from mip 0.
    pub(crate) const DEFAULT: u8 = 0x20;
    /// `View::Placed` (`host::placed_texture`) with its description.
    pub(crate) const PLACED: u8 = 0x30;
    /// An unordered-access view.
    pub(crate) const UAV: u8 = 0x40;
}

/// `via`'s text: `<source>.<view>` (`sync.srv`, `mirror.default`,
/// `sync.placed`, ...), `copy_src` for a copy source, `-` for 0.
pub(crate) fn via_name(v: u8) -> String {
    if v == 0 {
        return "-".into();
    }
    let src = match v & 0xf {
        via::SYNC => "sync",
        via::MIRROR => "mirror",
        via::COPY => return "copy_src".into(),
        via::OTHER => "other",
        via::CACHE => "cache",
        _ => "?",
    };
    let how = match v & 0xf0 {
        via::SRV => "srv",
        via::DEFAULT => "default",
        via::PLACED => "placed",
        via::UAV => "uav",
        _ => "?",
    };
    format!("{src}.{how}")
}

/// A view's kind: the D3D12 SRV/UAV dimension (0: no description, `all`;
/// 255: a copy source, `copy`).
pub(crate) fn kind_name(dim: u8) -> &'static str {
    match dim {
        0 => "all",
        1 => "buf",
        2 => "1d",
        3 => "1darr",
        4 => "2d",
        5 => "2darr",
        6 => "2dms",
        7 => "2dmsarr",
        8 => "3d",
        9 => "cube",
        10 => "cubearr",
        255 => "copy",
        _ => "?",
    }
}

/// The views noted on a texture, as an upload record carries them.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Views {
    /// `min_viewed_mip` as the pass read it (`u8::MAX`: none).
    pub(crate) mv: u8,
    pub(crate) n: u32,
    /// Lowest and highest most-detailed mip.
    pub(crate) md: Option<(u8, u8)>,
    /// Lowest and highest ResourceMinLODClamp.
    pub(crate) lod: Option<(f32, f32)>,
    /// The `via` that last lowered `mv`, frames before the record, and
    /// that view's description words 4, 5, 7.
    pub(crate) set: Option<(u8, u64, Option<[u32; 3]>)>,
    /// The latest described view's most-detailed mip, frames before the record.
    pub(crate) srv: Option<(u8, u64)>,
    /// The latest event's `via` (0: none).
    pub(crate) last: u8,
    /// Live descriptor-heap slots naming the texture.
    pub(crate) slots: u32,
    /// Most-detailed mips seen, as bits (bit 15: 15 or more).
    pub(crate) mds: u16,
}

/// Per mip of one upload: masks and bytes (`M`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Mips {
    pub(crate) up: u16,
    pub(crate) zero: u16,
    pub(crate) unmap: u16,
    /// Uploaded bytes per mip (all slices).
    pub(crate) bytes: [u64; 16],
}

impl Mips {
    /// Notes subresource mip `mip`: uploaded `bytes`, or skipped as zero / unmapped.
    pub(crate) fn uploaded(&mut self, mip: u32, bytes: u64) {
        let i = mip.min(15) as usize;
        self.up |= 1 << i;
        self.bytes[i] += bytes;
    }
    pub(crate) fn zero(&mut self, mip: u32) {
        self.zero |= 1 << mip.min(15);
    }
    pub(crate) fn unmapped(&mut self, mip: u32) {
        self.unmap |= 1 << mip.min(15);
    }
}

/// One subresource's hashes (`H`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct SubHash {
    pub(crate) slice: u32,
    pub(crate) mip: u32,
    pub(crate) linear: u64,
    pub(crate) tiled: u64,
}

/// a following texture's pass (`fol=`; see the module text).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Fol {
    pub(crate) latest: u8,
    pub(crate) before: u8,
    pub(crate) after: u8,
    pub(crate) copy: bool,
}

/// One uploaded texture (see the module text).
pub(crate) struct Upload<'a> {
    pub(crate) memory: u64,
    pub(crate) layout_size: u64,
    pub(crate) bytes: u64,
    pub(crate) min_mip: u32,
    pub(crate) mips: u32,
    pub(crate) slices: u32,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) format: u32,
    pub(crate) first: bool,
    pub(crate) keys: u32,
    pub(crate) views: Views,
    /// Bytes of mips finer than `views.srv` (`None` without it).
    pub(crate) below: Option<u64>,
    /// `Layout::bytes_from(views.srv)`.
    pub(crate) from: Option<u64>,
    /// Changed pages inside / outside `[0, from)` (`re` of watched memory).
    pub(crate) chg: Option<(u32, u32)>,
    pub(crate) mips_seen: Mips,
    pub(crate) hashes: &'a [SubHash],
    /// `None` for a texture that does not follow its latest view.
    pub(crate) fol: Option<Fol>,
    /// a first upload of a texture the drains left out
    /// (`MACBOX_TEX_SKIP_UNNAMED`): frames since its first skip.
    pub(crate) skip: Option<u64>,
}

/// One view-mip event (`V`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ViewEvent {
    pub(crate) memory: u64,
    pub(crate) dim: u8,
    pub(crate) md: u8,
    pub(crate) mips: u8,
    pub(crate) lod: Option<f32>,
    /// Description words 4, 5, 7 (none: no description, a copy).
    pub(crate) words: Option<[u32; 3]>,
    pub(crate) via: u8,
    pub(crate) before: u8,
    pub(crate) after: u8,
    /// 0: not uploaded; 1: uploaded, frame unknown; n + 2: n frames ago.
    pub(crate) up: u64,
    /// a following texture's latest view level before and after.
    pub(crate) fol: Option<(u8, u8)>,
    /// the follow switch's view check failed for this view (a level
    /// finer than its texture holds, no upload due; `before`/`after` then
    /// hold the held level): the line ends with ` UNHELD`.
    pub(crate) unheld: bool,
}

/// Earlier first-uploaded title ranges: start -> (end, frame).
static RANGES: Mutex<std::collections::BTreeMap<u64, (u64, u64)>> =
    Mutex::new(std::collections::BTreeMap::new());

fn opt8(v: Option<u8>) -> u64 {
    v.map_or(NONE8, u64::from)
}

fn lod_word(l: Option<(f32, f32)>) -> u64 {
    l.map_or(u64::MAX, |(a, b)| u64::from(a.to_bits()) | u64::from(b.to_bits()) << 32)
}

/// Frames-ago fields: `u64::MAX` = none.
fn ago_word(v: Option<u64>) -> u64 {
    v.map_or(u64::MAX, |a| a.min(u64::MAX - 1))
}

/// A `U` record's first entry (the v1 fields and the view summary).
fn encode_u(frame: u64, u: &Upload, overlap: u64, hashes: usize) -> [u64; WORDS] {
    let v = &u.views;
    let (md_lo, md_hi) = v.md.map_or((NONE8, NONE8), |(a, b)| (u64::from(a), u64::from(b)));
    let mut w = [0u64; WORDS];
    w[0] = KIND_U << 60 | (frame & FRAME_MASK);
    w[1] = u.memory;
    w[2] = u.layout_size;
    w[3] = u.bytes;
    w[4] = u64::from(u.min_mip) | u64::from(u.mips) << 16 | u64::from(u.slices) << 32;
    w[5] = u64::from(u.width) | u64::from(u.height) << 32;
    w[6] = u64::from(u.format) | u64::from(u.first) << 32 | u64::from(u.keys.min(0x7fff_ffff)) << 33;
    w[7] = overlap;
    w[8] = u64::from(v.mv) | u64::from(v.n.min(0xffff)) << 8 | md_lo << 24 | md_hi << 32 | opt8(v.srv.map(|s| s.0)) << 40 | u64::from(v.last) << 48;
    w[9] = v.set.map_or(u64::MAX, |(via, ago, _)| u64::from(via) | ago.min((1 << 56) - 1) << 8);
    w[10] = lod_word(v.lod);
    w[11] = u.below.unwrap_or(u64::MAX);
    // `fol` above the count (bit 63: none).
    w[12] = hashes as u64
        | u.fol.map_or(1 << 63, |f| u64::from(f.latest) << 32 | u64::from(f.before) << 40 | u64::from(f.after) << 48 | u64::from(f.copy) << 56);
    w[13] = u64::from(v.slots) | u64::from(v.mds) << 32;
    w[14] = ago_word(v.srv.map(|s| s.1));
    w
}

/// A `U` record's second entry (per mip, the boundary, the setter's words).
fn encode_m(u: &Upload) -> [u64; WORDS] {
    let m = &u.mips_seen;
    let mut w = [0u64; WORDS];
    // `skip` + 1 below the kind (0: none).
    w[0] = KIND_M << 60 | u.skip.map_or(0, |a| a.min(FRAME_MASK - 1) + 1);
    w[1] = u.memory;
    w[2] = u64::from(m.up) | u64::from(m.zero) << 16 | u64::from(m.unmap) << 32;
    for (i, pair) in m.bytes.chunks(2).enumerate() {
        let sat = |b: u64| b.min(u64::from(u32::MAX));
        w[3 + i] = sat(pair[0]) | sat(pair[1]) << 32;
    }
    w[11] = u.from.unwrap_or(u64::MAX);
    w[12] = u.chg.map_or(u64::MAX, |(a, b)| u64::from(a) | u64::from(b) << 32);
    match u.views.set.and_then(|s| s.2) {
        Some([w4, w5, w7]) => {
            w[13] = u64::from(w4) | u64::from(w5) << 32;
            w[14] = u64::from(w7);
        }
        None => {
            w[13] = u64::MAX;
            w[14] = u64::MAX;
        }
    }
    w
}

fn encode_h(memory: u64, subs: &[SubHash]) -> [u64; WORDS] {
    let mut w = [0u64; WORDS];
    w[0] = KIND_H << 60 | subs.len().min(H_PER_ENTRY) as u64;
    w[1] = memory;
    for (i, s) in subs.iter().take(H_PER_ENTRY).enumerate() {
        w[2 + 3 * i] = u64::from(s.slice) << 16 | u64::from(s.mip & 0xffff);
        w[3 + 3 * i] = s.linear;
        w[4 + 3 * i] = s.tiled;
    }
    w
}

fn encode_v(frame: u64, e: &ViewEvent) -> [u64; WORDS] {
    let mut w = [0u64; WORDS];
    w[0] = KIND_V << 60 | (frame & FRAME_MASK);
    w[1] = e.memory;
    w[7] = e.fol.map_or(u64::MAX, |(a, b)| u64::from(a) | u64::from(b) << 8);
    w[8] = u64::from(e.unheld);
    w[2] = u64::from(e.dim) | u64::from(e.md) << 8 | u64::from(e.mips) << 16 | u64::from(e.via) << 24 | u64::from(e.before) << 32 | u64::from(e.after) << 40;
    w[3] = e.lod.map_or(u64::MAX, |l| u64::from(l.to_bits()));
    w[4] = e.up;
    match e.words {
        Some([w4, w5, w7]) => {
            w[5] = u64::from(w4) | u64::from(w5) << 32;
            w[6] = u64::from(w7);
        }
        None => {
            w[5] = u64::MAX;
            w[6] = u64::MAX;
        }
    }
    w
}

fn mip_text(v: u64) -> String {
    if v & 0xff == NONE8 { "-".into() } else { (v & 0xff).to_string() }
}

fn lod_text(w: u64) -> String {
    if w == u64::MAX {
        "-".into()
    } else {
        format!("{}..{}", f32::from_bits(w as u32), f32::from_bits((w >> 32) as u32))
    }
}

/// View description words 4, 5, 7 (`-` for none): two integers and the
/// clamp as a float.
fn words_text(w45: u64, w7: u64) -> String {
    if w45 == u64::MAX {
        "-".into()
    } else {
        format!("{}/{}/{}", w45 as u32, (w45 >> 32) as u32, f32::from_bits(w7 as u32))
    }
}

/// A `U` record's first entry as text, in the parts its `M` entry's
/// fields go between ([`Lines`]): up to `set=`, then `srv=` .. `below=`,
/// then the `H` count.
struct UText {
    head: String,
    mid: String,
    hashes: u64,
    /// `fol=`'s value (the line's last field).
    fol: String,
}

/// a `U` record's `fol=` from its count word.
fn fol_text(w12: u64) -> String {
    if w12 >> 63 != 0 {
        return "-".into();
    }
    format!(
        "{}:{}->{}{}",
        mip_text(w12 >> 32),
        mip_text(w12 >> 40),
        mip_text(w12 >> 48),
        if (w12 >> 56) & 1 != 0 { "c" } else { "" }
    )
}

fn u_text(w: &[u64; WORDS]) -> UText {
    let overlap = match w[7] {
        u64::MAX => "-".to_string(),
        0 => "0".to_string(),
        v => format!("{:#x}@-{}", v & 0xffff_ffff_ffff, (v >> 48) - 1),
    };
    let md = if (w[8] >> 24) & 0xff == NONE8 {
        "-".to_string()
    } else {
        format!("{}..{}", (w[8] >> 24) & 0xff, (w[8] >> 32) & 0xff)
    };
    let set = if w[9] == u64::MAX { "-".to_string() } else { format!("{}@-{}", via_name(w[9] as u8), w[9] >> 8) };
    let srv = if (w[8] >> 40) & 0xff == NONE8 { "-".to_string() } else { format!("{}@-{}", (w[8] >> 40) & 0xff, w[14]) };
    let below = if w[11] == u64::MAX { "-".to_string() } else { w[11].to_string() };
    let head = format!(
        "U {} {:#x} {} {} {}..{} {} {}x{} {} {} {} {} mv={} views={} md={} lod={} set={}",
        w[0] & FRAME_MASK,
        w[1],
        w[2],
        w[3],
        w[4] & 0xffff,
        (w[4] >> 16) & 0xffff,
        w[4] >> 32,
        w[5] & 0xffff_ffff,
        w[5] >> 32,
        w[6] & 0xffff_ffff,
        if (w[6] >> 32) & 1 != 0 { "first" } else { "re" },
        w[6] >> 33,
        overlap,
        mip_text(w[8]),
        (w[8] >> 8) & 0xffff,
        md,
        lod_text(w[10]),
        set,
    );
    let mid = format!(
        " srv={srv} last={} slots={} mds={:#x} below={below}",
        via_name((w[8] >> 48) as u8),
        w[13] & 0xffff_ffff,
        (w[13] >> 32) & 0xffff,
    );
    UText { head, mid, hashes: w[12] & 0xffff_ffff, fol: fol_text(w[12]) }
}

/// A `U` record's `M` entry as the fields it adds: `setw=` (after `set=`),
/// `from=` .. `mb=` (after `below=`) and ` skip=` (after `fol=`,
/// empty without).
fn m_text(m: &[u64; WORDS]) -> (String, String, String) {
    let up = m[2] & 0xffff;
    // Mip 0 up to the highest one uploaded.
    let n = if up == 0 { 1 } else { 64 - up.leading_zeros() as usize };
    let bytes: Vec<String> = (0..n).map(|i| ((m[3 + i / 2] >> (32 * (i % 2))) & 0xffff_ffff).to_string()).collect();
    let from = if m[11] == u64::MAX { "-".to_string() } else { m[11].to_string() };
    let chg = if m[12] == u64::MAX { "-".to_string() } else { format!("{}/{}", m[12] & 0xffff_ffff, m[12] >> 32) };
    (
        format!("setw={}", words_text(m[13], m[14])),
        format!(
            " from={from} chg={chg} up={:#x} zero={:#x} unmap={:#x} mb={}",
            up,
            (m[2] >> 16) & 0xffff,
            (m[2] >> 32) & 0xffff,
            bytes.join(",")
        ),
        match m[0] & FRAME_MASK {
            0 => String::new(),
            a => format!(" skip={}", a - 1),
        },
    )
}

/// An `H` entry's line (no newline).
fn h_line(w: &[u64; WORDS]) -> String {
    let n = ((w[0] & FRAME_MASK) as usize).min(H_PER_ENTRY);
    let mut s = format!("H {:#x}", w[1]);
    for i in 0..n {
        let m = w[2 + 3 * i];
        s += &format!(" {}.{}={:016x}/{:016x}", m >> 16, m & 0xffff, w[3 + 3 * i], w[4 + 3 * i]);
    }
    s
}

/// A `V` entry's line (no newline).
fn v_line(w: &[u64; WORDS]) -> String {
    let lod = if w[3] == u64::MAX { "-".to_string() } else { f32::from_bits(w[3] as u32).to_string() };
    let up = match w[4] {
        0 => "no".to_string(),
        1 => "y".to_string(),
        n => format!("-{}", n - 2),
    };
    let fol = if w[7] == u64::MAX { "-".to_string() } else { format!("{}->{}", mip_text(w[7]), mip_text(w[7] >> 8)) };
    format!(
        "V {} {:#x} {} md={} mips={} lod={} w={} via={} mv={}->{} up={} fol={fol}{}",
        w[0] & FRAME_MASK,
        w[1],
        kind_name(w[2] as u8),
        (w[2] >> 8) & 0xff,
        (w[2] >> 16) & 0xff,
        lod,
        words_text(w[5], w[6]),
        via_name((w[2] >> 24) as u8),
        mip_text(w[2] >> 32),
        mip_text(w[2] >> 40),
        up,
        if w[8] & 1 != 0 { " UNHELD" } else { "" }
    )
}

/// Turns ring entries, in ring order, into lines: a `U` entry is held
/// until its `M` entry (published right after it) completes its line.
#[derive(Default)]
struct Lines {
    pending: Option<UText>,
}

impl Lines {
    /// The lines `w` completes (no newlines).
    fn push(&mut self, w: &[u64; WORDS]) -> Vec<String> {
        let mut out = Vec::new();
        if w[0] >> 60 == KIND_M {
            match self.pending.take() {
                Some(u) => {
                    let (setw, rest, skip) = m_text(w);
                    out.push(format!("{} {setw}{}{rest} hashes={} fol={}{skip}", u.head, u.mid, u.hashes, u.fol));
                }
                None => out.push(format!("# M without U at {:#x}", w[1])),
            }
            return out;
        }
        if let Some(u) = self.pending.take() {
            out.push(format!("{}{} hashes={} fol={}", u.head, u.mid, u.hashes, u.fol));
        }
        match w[0] >> 60 {
            KIND_U => self.pending = Some(u_text(w)),
            KIND_V => out.push(v_line(w)),
            KIND_H => out.push(h_line(w)),
            k => out.push(format!("# unknown record kind {k}")),
        }
        out
    }
}

/// `n` consecutive entries, if the ring has room for all (else none: the
/// caller counts the drop).
fn reserve(n: u64) -> Option<u64> {
    let mut idx = HEAD.load(Relaxed);
    loop {
        if idx.wrapping_sub(TAIL.load(Acquire)) + n > CAP as u64 {
            return None;
        }
        match HEAD.compare_exchange_weak(idx, idx + n, Relaxed, Relaxed) {
            Ok(_) => return Some(idx),
            Err(h) => idx = h,
        }
    }
}

fn publish(idx: u64, w: [u64; WORDS]) {
    let e = &RING[(idx % CAP as u64) as usize].0;
    for (a, v) in e[1..].iter().zip(w) {
        a.store(v, Relaxed);
    }
    fence(Release);
    e[0].store(2 * idx + 2, Release);
}

/// Records `u` (probes on and the log open; else nothing), with its `H`
/// entries right after it.
pub(crate) fn record(u: &Upload) {
    if !on() {
        return;
    }
    let at = crate::diag_time::now();
    let frame = crate::diag_ds::present_frame();
    let overlap = if u.first {
        let end = u.memory + u.layout_size.max(1);
        let mut r = RANGES.lock().unwrap_or_else(|e| e.into_inner());
        let found = r
            .range(..end)
            .rev()
            .take(16)
            .find(|&(&s, &(e, _))| s != u.memory && e > u.memory)
            .map(|(&s, &(_, f))| (s, f));
        r.insert(u.memory, (end, frame));
        found.map_or(0, |(s, f)| {
            (s & 0xffff_ffff_ffff) | (frame.saturating_sub(f).min(0xfffe) + 1) << 48
        })
    } else {
        u64::MAX
    };
    let hashes = &u.hashes[..u.hashes.len().min(MAX_HASHES)];
    let extra = hashes.len().div_ceil(H_PER_ENTRY) as u64;
    // Reserve the record (`U` and `M`) and its `H` entries only while the
    // ring has room for all of them (else drop, counted).
    let Some(idx) = reserve(2 + extra) else {
        DROPPED.fetch_add(1, Relaxed);
        crate::diag_time::since(crate::diag_time::Slot::QExecuteUploadProbeRecord, at);
        return;
    };
    publish(idx, encode_u(frame, u, overlap, hashes.len()));
    publish(idx + 1, encode_m(u));
    for (i, chunk) in hashes.chunks(H_PER_ENTRY).enumerate() {
        publish(idx + 2 + i as u64, encode_h(u.memory, chunk));
    }
    crate::diag_time::since(crate::diag_time::Slot::QExecuteUploadProbeRecord, at);
}

/// Records a view-mip event (the log open; else nothing). The caller
/// times it (`probe.view_mip`).
pub(crate) fn view_event(e: &ViewEvent) {
    if !on() {
        return;
    }
    let frame = crate::diag_ds::present_frame();
    match reserve(1) {
        Some(idx) => publish(idx, encode_v(frame, e)),
        None => drop(DROPPED.fetch_add(1, Relaxed)),
    }
}

fn writer(file: std::fs::File) {
    use std::io::Write;
    let cap_mb = std::env::var("MACBOX_DIAG_UPLOAD_LOG_MAX_MB")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(512);
    let mut out = std::io::BufWriter::with_capacity(1 << 20, file);
    let t0 = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let started = std::time::Instant::now();
    let _ = writeln!(
        out,
        "# macbox uploads v2 start_unix={}.{:06} hash={}",
        t0.as_secs(),
        t0.subsec_micros(),
        u8::from(hash_on())
    );
    let _ = writeln!(
        out,
        "# U frame memory layout_size bytes min_mip..mips slices WxH fmt first|re keys overlap(start@-frames_ago|0|-) mv= views= md= lod= set=via@-frames setw=w4/w5/w7 srv=md@-frames last= slots= mds= below= from= chg=in/out up= zero= unmap= mb=per_mip hashes= fol=latest:held_before->held_after[c]|-"
    );
    let _ = writeln!(out, "# H memory slice.mip=linear_hash/tiled_hash ...");
    let _ = writeln!(out, "# V frame memory kind md= mips= lod= w=w4/w5/w7 via= mv=before->after up=-frames|y|no fol=latest_before->latest_after|-");
    let (mut written, mut dropped_seen, mut capped, mut last_time) = (0u64, 0u64, false, None::<u64>);
    let mut lines = Lines::default();
    loop {
        std::thread::sleep(std::time::Duration::from_millis(25));
        let head = HEAD.load(Acquire);
        let mut tail = TAIL.load(Relaxed);
        while tail < head {
            let e = &RING[(tail % CAP as u64) as usize].0;
            let seq = e[0].load(Acquire);
            if seq != 2 * tail + 2 {
                break;
            }
            let w: [u64; WORDS] = std::array::from_fn(|i| e[i + 1].load(Relaxed));
            tail += 1;
            TAIL.store(tail, Release);
            if capped {
                continue;
            }
            for mut text in lines.push(&w) {
                text.push('\n');
                written += text.len() as u64;
                let _ = out.write_all(text.as_bytes());
            }
            if written >= cap_mb << 20 {
                capped = true;
                let _ = writeln!(out, "# cap reached: {cap_mb} MiB");
                tracing::warn!(cap_mb, "metal upload records: cap reached, no more records");
            }
        }
        TAIL.store(tail, Release);
        let dropped = DROPPED.load(Relaxed);
        if dropped != dropped_seen && !capped {
            dropped_seen = dropped;
            let _ = writeln!(
                out,
                "# dropped={dropped} at frame {}",
                crate::diag_ds::present_frame()
            );
        }
        let ms = started.elapsed().as_millis() as u64;
        if !capped && last_time.is_none_or(|t| ms >= t + 1000) {
            last_time = Some(ms);
            let _ = writeln!(out, "# time {ms} frame {}", crate::diag_ds::present_frame());
        }
        let _ = out.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn upload(hashes: &[SubHash]) -> Upload<'_> {
        let mut mips_seen = Mips::default();
        mips_seen.uploaded(0, 524_288);
        mips_seen.uploaded(1, 131_072);
        mips_seen.uploaded(3, 8192);
        mips_seen.zero(2);
        mips_seen.unmapped(4);
        Upload {
            memory: 0x2_0000_4000,
            layout_size: 700_416,
            bytes: 663_552,
            min_mip: 0,
            mips: 11,
            slices: 1,
            width: 1024,
            height: 1024,
            format: 71,
            first: true,
            keys: 1,
            views: Views {
                mv: 0,
                n: 3,
                md: Some((0, 3)),
                lod: Some((0.0, 3.0)),
                set: Some((via::SYNC | via::PLACED, 12, Some([0, 15, 0]))),
                srv: Some((3, 2)),
                last: via::SYNC | via::PLACED,
                slots: 2,
                mds: 0b1001,
            },
            below: Some(655_360),
            from: Some(12_288),
            chg: None,
            mips_seen,
            hashes,
            fol: None,
            skip: None,
        }
    }

    /// The text of one record's entries, as the writer joins them.
    fn text(entries: &[[u64; WORDS]]) -> Vec<String> {
        let mut l = Lines::default();
        let mut out: Vec<String> = entries.iter().flat_map(|w| l.push(w)).collect();
        // A following record flushes nothing that is complete already.
        out.extend(l.push(&encode_v(0, &view())).into_iter().filter(|s| !s.starts_with("V 0 ")));
        out
    }

    fn view() -> ViewEvent {
        ViewEvent {
            memory: 0x2_0000_4000,
            dim: 4,
            md: 3,
            mips: 8,
            lod: Some(0.0),
            words: Some([3, 8, 0]),
            via: via::SYNC | via::SRV,
            before: u8::MAX,
            after: 3,
            up: 0,
            fol: None,
            unheld: false,
        }
    }

    #[test]
    fn diag_uploads_u_line_keeps_the_v1_fields_first() {
        let u = upload(&[]);
        let lines = text(&[encode_u(6334, &u, (0x2_0000_0000 & 0xffff_ffff_ffff) | (5 + 1) << 48, 0), encode_m(&u)]);
        assert_eq!(
            lines,
            ["U 6334 0x200004000 700416 663552 0..11 1 1024x1024 71 first 1 0x200000000@-5 \
              mv=0 views=3 md=0..3 lod=0..3 set=sync.placed@-12 setw=0/15/0 srv=3@-2 last=sync.placed slots=2 mds=0x9 \
              below=655360 from=12288 chg=- up=0xb zero=0x4 unmap=0x10 mb=524288,131072,0,8192 hashes=0 fol=-"]
        );
        // The v1 reader's fields stay at their places.
        let p: Vec<&str> = lines[0].split(' ').collect();
        assert_eq!((p[1], p[5], p[9], p[10], p[11]), ("6334", "0..11", "first", "1", "0x200000000@-5"));
    }

    #[test]
    fn diag_uploads_u_line_without_views() {
        let mut u = upload(&[]);
        u.first = false;
        u.views = Views { mv: u8::MAX, ..Views::default() };
        u.below = None;
        u.from = None;
        u.chg = Some((1, 7));
        u.mips_seen = Mips::default();
        assert_eq!(
            text(&[encode_u(7, &u, u64::MAX, 0), encode_m(&u)]),
            ["U 7 0x200004000 700416 663552 0..11 1 1024x1024 71 re 1 - mv=- views=0 md=- lod=- set=- setw=- srv=- \
              last=- slots=0 mds=0x0 below=- from=- chg=1/7 up=0x0 zero=0x0 unmap=0x0 mb=0 hashes=0 fol=-"]
        );
    }

    #[test]
    fn diag_uploads_u_and_v_lines_show_the_followed_level() {
        let mut u = upload(&[]);
        u.fol = Some(Fol { latest: 3, before: 0, after: 3, copy: false });
        let line = &text(&[encode_u(5, &u, 0, 0), encode_m(&u)])[0];
        assert!(line.ends_with(" hashes=0 fol=3:0->3"), "{line}");
        u.fol = Some(Fol { latest: u8::MAX, before: u8::MAX, after: 0, copy: true });
        let line = &text(&[encode_u(5, &u, 0, 0), encode_m(&u)])[0];
        assert!(line.ends_with(" hashes=0 fol=-:-->0c"), "{line}");
        // `MACBOX_TEX_SKIP_UNNAMED`: a first upload of a skipped texture
        // carries its age; any other line ends as before.
        u.skip = Some(2);
        let line = &text(&[encode_u(5, &u, 0, 0), encode_m(&u)])[0];
        assert!(line.ends_with(" hashes=0 fol=-:-->0c skip=2"), "{line}");
        u.skip = Some(0);
        let line = &text(&[encode_u(5, &u, 0, 0), encode_m(&u)])[0];
        assert!(line.ends_with(" fol=-:-->0c skip=0"), "{line}");
        let e = ViewEvent { fol: Some((0, 3)), via: via::CACHE | via::SRV, ..view() };
        assert_eq!(text(&[encode_v(8, &e)]), ["V 8 0x200004000 2d md=3 mips=8 lod=0 w=3/8/0 via=cache.srv mv=-->3 up=no fol=0->3"]);
        let e = ViewEvent { unheld: true, ..e };
        assert!(text(&[encode_v(8, &e)])[0].ends_with(" fol=0->3 UNHELD"));
    }

    #[test]
    fn diag_uploads_h_lines_follow_their_u_line() {
        let subs: Vec<SubHash> = (0..5).map(|m| SubHash { slice: m / 4, mip: m, linear: 0xabc + u64::from(m), tiled: 1 }).collect();
        let u = upload(&subs);
        let lines = text(&[encode_u(1, &u, 0, subs.len()), encode_m(&u), encode_h(0x1000, &subs[..4]), encode_h(0x1000, &subs[4..])]);
        assert_eq!(lines.len(), 3);
        assert!(lines[0].starts_with("U 1 ") && lines[0].ends_with(" hashes=5 fol=-"));
        assert_eq!(
            lines[1],
            "H 0x1000 0.0=0000000000000abc/0000000000000001 0.1=0000000000000abd/0000000000000001 \
             0.2=0000000000000abe/0000000000000001 0.3=0000000000000abf/0000000000000001"
        );
        assert_eq!(lines[2], "H 0x1000 1.4=0000000000000ac0/0000000000000001");
    }

    #[test]
    fn diag_uploads_v_lines() {
        let e = view();
        assert_eq!(text(&[encode_v(6330, &e)]), ["V 6330 0x200004000 2d md=3 mips=8 lod=0 w=3/8/0 via=sync.srv mv=-->3 up=no fol=-"]);
        let e = ViewEvent { dim: 0, md: 0, mips: 11, lod: None, words: None, via: via::MIRROR | via::DEFAULT, before: 3, after: 0, up: 2 + 40, ..e };
        assert_eq!(text(&[encode_v(6331, &e)]), ["V 6331 0x200004000 all md=0 mips=11 lod=- w=- via=mirror.default mv=3->0 up=-40 fol=-"]);
        let e = ViewEvent { dim: 255, via: via::COPY, before: 0, after: 0, up: 1, ..e };
        assert_eq!(text(&[encode_v(6332, &e)]), ["V 6332 0x200004000 copy md=0 mips=11 lod=- w=- via=copy_src mv=0->0 up=y fol=-"]);
    }

    #[test]
    fn diag_uploads_a_u_line_without_its_m_entry_is_still_written() {
        let u = upload(&[]);
        let mut l = Lines::default();
        assert!(l.push(&encode_u(9, &u, 0, 0)).is_empty());
        let out = l.push(&encode_v(9, &view()));
        assert_eq!(out.len(), 2);
        assert!(out[0].starts_with("U 9 ") && out[0].ends_with(" below=655360 hashes=0 fol=-"));
        assert!(out[1].starts_with("V 9 "));
    }

    #[test]
    fn diag_uploads_via_names() {
        assert_eq!(via_name(0), "-");
        assert_eq!(via_name(via::OTHER | via::UAV), "other.uav");
        assert_eq!(via_name(via::MIRROR | via::PLACED), "mirror.placed");
        assert_eq!(via_name(via::COPY), "copy_src");
        assert_eq!(via_name(via::CACHE | via::DEFAULT), "cache.default");
        assert_eq!(kind_name(10), "cubearr");
    }
}
