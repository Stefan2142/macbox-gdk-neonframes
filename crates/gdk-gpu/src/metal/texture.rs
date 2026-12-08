//! mac: title textures as Metal textures (`MACBOX_GPU=metal`).
//!
//! One Metal texture per texture memory (`crate::resource::memory_key`), as
//! the D3D12 path has one host texture per memory: title textures at the
//! same memory with the same shape share it, each viewing it in its own
//! format. Render targets, depth targets and textures shaders write live
//! on the GPU only. What the title writes into a texture's memory itself
//! (streamed pages, glyph atlases) is detiled from its console layout into
//! staging memory of ours, wrapped for the GPU, and copied in by a blit:
//! at first use, and again when the memory changed ([`MetalTexture::refresh`],
//! looked at once a frame): as the write watch says (`crate::watch`, as the
//! D3D12 path's staging asks it), which costs nothing while nobody writes,
//! else, for memory it does not track, as a sampled checksum says.
//!
//! shortcut: textures are kept for the run; a change the sampled checksum
//! misses (untracked memory) is not uploaded.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use rayon::prelude::*;

use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree};

use super::format::{self, mtl};
use super::{Handle, Object, Stream, TextureArgs, ViewArgs};
use crate::object::This;
use crate::resource::{MemoryKey, ResourceDesc};

/// `D3D12_RESOURCE_FLAGS` the texture's uses come from.
const RENDER_TARGET: u32 = 1;
const DEPTH_FLAG: u32 = 2;
const UNORDERED: u32 = 4;

/// D3D12 resource dimensions.
const TEXTURE_1D: u32 = 2;
const TEXTURE_2D: u32 = 3;
const TEXTURE_3D: u32 = 4;

/// `MTLTextureType` values.
#[allow(dead_code)]
pub(crate) mod kind {
    pub(crate) const ONE: u64 = 0;
    pub(crate) const ONE_ARRAY: u64 = 1;
    pub(crate) const TWO: u64 = 2;
    pub(crate) const TWO_ARRAY: u64 = 3;
    pub(crate) const TWO_MULTISAMPLE: u64 = 4;
    pub(crate) const CUBE: u64 = 5;
    pub(crate) const CUBE_ARRAY: u64 = 6;
    pub(crate) const THREE: u64 = 7;
    pub(crate) const TWO_MULTISAMPLE_ARRAY: u64 = 8;
}

/// A view's place in its texture: format, `MTLTextureType`, first level,
/// levels, first slice, slices, and packed `ViewArgs.swizzle` (0: identity).
pub(crate) type ViewKey = (u64, u64, u32, u32, u32, u32, u64);

/// Which side of a depth/stencil texture and its compute twin is newer.
pub(crate) const BOTH: u8 = 0;
pub(crate) const DEPTH: u8 = 1;
pub(crate) const TWIN: u8 = 2;

/// Compute-writable colour planes for a depth/stencil texture that shaders
/// write via UAV (matching `crate::twin` on D3D12): plane 0 holds 16-bit or
/// 32-bit raw depth bits (`R16_UINT` / `R32_UINT`), and plane 1 (when stencil
/// is present) holds 8-bit stencil (`R8_UINT`).
pub(crate) struct DepthTwin {
    pub(crate) planes: Vec<Arc<MetalTexture>>,
    pub(crate) is_u16: bool,
    pub(crate) newer: AtomicU8,
}

/// A title texture memory on Metal.
pub(crate) struct MetalTexture {
    pub(crate) handle: Handle,
    pub(crate) resource_id: u64,
    pub(crate) format: u64,
    pub(crate) console_format: u32,
    pub(crate) kind: u64,
    pub(crate) width: u32,
    pub(crate) height: u32,
    /// Depth of a 3D texture, else array slices.
    pub(crate) depth_or_layers: u32,
    pub(crate) mips: u32,
    pub(crate) samples: u32,
    /// The GPU writes it (render target, depth, unordered access): never
    /// uploaded from title memory.
    pub(crate) target: bool,
    /// Set if an aliased resource later uses this texture as a GPU target/UAV.
    gpu_written: AtomicBool,
    /// Its `MTLTextureUsage`: render targets and shader writes need theirs.
    pub(crate) usage: u64,
    pub(crate) memory: usize,
    layout: Option<gdk_formats::texture::Layout>,
    /// Per-subresource byte spans `(start, end)` in tiled memory (`slice * mips + mip`).
    spans: Vec<(usize, usize)>,
    /// Per-subresource content hash last uploaded (0: never, 1: all zeros) and
    /// 64 KiB page numbers known unmapped from `take_split`.
    state: Mutex<RefreshState>,
    /// Frame of the last change check, and the checksum of the memory last
    /// uploaded (0: not yet).
    checked: AtomicU64,
    sum: AtomicU64,
    uploading: AtomicBool,
    /// In [`VIEWED`], and how many live descriptor-heap slots currently name it.
    listed: AtomicBool,
    live_slots: AtomicUsize,
    /// Last frame this texture was looked up or bound (`evict_unused` LRU).
    last_used: AtomicU64,
    /// Estimated GPU memory footprint in bytes (for cache budgeting).
    est_bytes: u64,
    /// The write watch on its memory, attached lazily while viewed (detached
    /// when `live_slots == 0` or `gpu_written` so dead textures leave `GUARDS`).
    tracked: Mutex<Option<crate::watch::Tracked>>,
    /// `0` = unattached, `1` = attached to write watch, `2` = untracked memory.
    tracked_state: AtomicU8,
    /// Dense dirty bit in `crate::watch` (`u32::MAX` if none).
    tracked_bit: AtomicU32,
    /// An upload was tried (made, or failed: not tried again until the
    /// memory changes).
    tried: AtomicBool,
    /// Lowest mip level viewed by any SRV (or 0 once copied/default-viewed;
    /// `u8::MAX` before any view). Mips finer than this are skipped until viewed.
    min_viewed_mip: AtomicU8,
    /// Set when a new SRV lowers `min_viewed_mip` after initial upload so the
    /// newly exposed finer mips upload without waiting for a memory write.
    needs_mip_upload: AtomicBool,
    /// mac: `MACBOX_TEX_FOLLOW_MIN` was on when it was made and it is
    /// eligible ([`follow_of`]): its uploads and write watch follow
    /// `latest` instead of `min_viewed_mip` (which then only feeds the
    /// records). False for every texture with the switch off: the three
    /// levels below are then never used.
    follow: bool,
    /// The followed level: the finest MostDetailedMip of its live described
    /// views (lowered at once when a finer view is made; `follow_mip::NONE`:
    /// none yet). Stored under `tracked`.
    latest: AtomicU8,
    /// Live descriptor slots viewing it, per MostDetailedMip (a following
    /// texture's only; `crate::descriptor::metal` counts its slots).
    slot_levels: Option<Box<[AtomicU32; crate::follow_mip::LEVELS]>>,
    /// The frame `latest` last rose above the held level (the narrowing
    /// waits `follow_mip::narrow_frames` from it).
    rise_since: AtomicU64,
    /// Bytes of its layout its tracker leaves out (the `watch=` gauge).
    unwatched: AtomicU64,
    /// The first level its hashes are verified and its memory watched
    /// from, as the upload pass left it (`NONE`: no pass yet). Stored
    /// under `tracked`.
    held: AtomicU8,
    /// The level its write-watch tracker was made for (its range:
    /// `follow_mip::watch_range`). Stored under `tracked`.
    watch_mip: AtomicU8,
    /// mac: `MACBOX_TEX_SKIP_UNNAMED`: [`SKIP_NEVER`], or the frame
    /// a drain first left it out ([`MetalTexture::skip_now`]) with
    /// [`SKIP_NAMED`] set once a slot named it after and [`SKIP_OWED`]
    /// while it is owed its first upload. Only ever set on a following
    /// texture with the switch on.
    skip: AtomicU64,
    /// mac: the `up` bytes counted at its first skip (`dropped=`).
    skip_bytes: AtomicU64,
    views: RwLock<HashMap<ViewKey, Object>>,
    /// Compute-writable twin for depth/stencil textures written through UAVs.
    twin: OnceLock<Option<DepthTwin>>,
    /// The frame the GPU last wrote it in, as a target or a copy's
    /// destination (`u64::MAX`: never).
    pub(crate) written: AtomicU64,
    /// Set once removed from `TEXTURES` (evicted, forgotten, or replaced by a
    /// remade texture) so cached descriptor entries never hand out stale handles.
    evicted: AtomicBool,
    /// mac: the views noted on it, for the upload records; made at
    /// the first view-mip event or record with `MACBOX_DIAG_UPLOAD_PROBES`
    /// and the log on (else never made: 16 bytes per texture).
    diag: OnceLock<Box<Mutex<ViewDiag>>>,
}

/// mac: what the view-mip events noted on one texture
/// (`crate::diag_uploads`; probes and the log on only).
#[derive(Default)]
struct ViewDiag {
    n: u32,
    md: Option<(u8, u8)>,
    lod: Option<(f32, f32)>,
    /// The event that last lowered `min_viewed_mip`: via, frame, words 4, 5, 7.
    set: Option<(u8, u64, Option<[u32; 3]>)>,
    /// The latest described view's most-detailed mip and its frame.
    srv: Option<(u8, u64)>,
    last: u8,
    mds: u16,
    /// The frame of its first upload record.
    first_frame: Option<u64>,
}

/// mac: one view-mip event's view, for [`note_viewed_mip_from`].
pub(crate) struct ViewNote {
    /// The D3D12 view dimension (0: no description; 255: a copy source).
    pub(crate) dim: u8,
    pub(crate) md: u32,
    pub(crate) mips: u32,
    /// ResourceMinLODClamp as the title wrote it.
    pub(crate) lod: Option<f32>,
    /// Description words 4, 5, 7 as the title wrote them.
    pub(crate) words: Option<[u32; 3]>,
    /// `crate::diag_uploads::via` source | kind.
    pub(crate) via: u8,
}

#[derive(Default)]
struct RefreshState {
    hashes: Vec<u64>,
    /// Per-64 KiB page content hash within `[memory, memory + len)` (0: unknown,
    /// 1: all zeros / unmapped, >= 4: non-zero `hash_bytes`).
    page_hashes: Vec<u64>,
    unmapped: BTreeSet<usize>,
    /// mac, `MACBOX_DIAG_UPLOAD_PROBES` only ([`probe_made`]; else 0 and
    /// empty): its `again=` class plus one, and for a key forgotten before,
    /// the hashes the forgotten texture had uploaded (until its first upload).
    again: u8,
    again_hashes: Box<[u64]>,
}

// SAFETY: the texture's memory address is only read; the handles are
// retained Metal objects.
unsafe impl Send for MetalTexture {}
// SAFETY: as above.
unsafe impl Sync for MetalTexture {}

impl Drop for MetalTexture {
    fn drop(&mut self) {
        // mac: the `fol=` gauge of textures following a level above 0.
        if self.follow && follow_trims(*self.held.get_mut()) {
            crate::follow_mip::sub(crate::follow_mip::C::Following, 1);
        }
        if self.follow {
            self.follow_unwatched(0);
            // mac: `MACBOX_TEX_SKIP_UNNAMED`'s `dropped=`: this host
            // object was left out and never uploaded.
            if *self.skip.get_mut() != SKIP_NEVER && !*self.tried.get_mut() {
                crate::follow_mip::add(crate::follow_mip::C::Dropped, 1);
                crate::follow_mip::add(crate::follow_mip::C::DroppedBytes, *self.skip_bytes.get_mut());
            }
        }
        if let Ok(mut views) = self.views.write() {
            for (_, v) in views.drain() {
                if v.handle != 0 {
                    super::memory::bury_as(v.handle, super::memory::Kind::View, 0);
                }
            }
        }
        if self.handle != 0 {
            super::memory::bury_as(self.handle, super::memory::Kind::Texture, self.est_bytes);
        }
    }
}

/// Textures by memory key and, for compressed ones, the format class: the
/// title reads one memory in block formats Metal makes no views between.
/// Sharded by 64 KiB base address so parallel heap-sync workers avoid
/// bouncing a single `RwLock` cache line.
const TEXTURE_SHARDS: usize = 64;
type TextureShardMap = HashMap<(MemoryKey, u64), Arc<MetalTexture>>;
static TEXTURES: [RwLock<Option<TextureShardMap>>; TEXTURE_SHARDS] = [const { RwLock::new(None) }; TEXTURE_SHARDS];
/// mac: keys `evict_unused` dropped, with the frame and whether the
/// GPU had written the texture (timers on), for `evict=`'s `remade=`.
type RecentEvicted = HashMap<(MemoryKey, u64), (u64, bool)>;
static RECENT_EVICTED: Mutex<Option<RecentEvicted>> = Mutex::new(None);

/// mac: set when a `MACBOX_EVICT_MAX_PER_PASS` pass stopped at
/// its cap above the hard budget: the next frame's `reap` runs another.
static EVICT_AGAIN: AtomicBool = AtomicBool::new(false);

/// mac: what a capped pass left for the next frame's pass.
struct EvictRest {
    frame: u64,
    live: u64,
    unused: u64,
    cands: Vec<(u64, (MemoryKey, u64), usize, u64)>,
}
static EVICT_REST: Mutex<Option<EvictRest>> = Mutex::new(None);

/// mac: whether a capped pass asked for another (and clears it).
pub(crate) fn evict_again() -> bool {
    EVICT_AGAIN.load(Ordering::Relaxed) && EVICT_AGAIN.swap(false, Ordering::Relaxed)
}

/// Secondary index from base memory address to `TEXTURES` keys for O(1) eviction.
static BY_MEMORY: Mutex<Option<HashMap<usize, Vec<(MemoryKey, u64)>>>> = Mutex::new(None);

#[inline]
fn texture_shard(memory: usize) -> &'static RwLock<Option<TextureShardMap>> {
    &TEXTURES[(memory >> 16) & (TEXTURE_SHARDS - 1)]
}

/// Evicts non-target `MetalTexture`s at `memory` from `TEXTURES` when no live
/// title `Resource` or placed texture remains at that address. Any live
/// descriptor heap slot or in-flight command buffer keeps its `Arc<MetalTexture>`
/// alive until overwritten or finished, and `Drop` defers Metal handle release
/// via `memory::bury`.
pub(crate) fn forget_at(memory: u64) {
    // mac: the long-frame line's `forgot=` (plain counter adds).
    let stats = super::queue::stats_timing_on();
    if stats {
        UP_FORGOT[0].fetch_add(1, Ordering::Relaxed);
    }
    let keys = {
        let mut by = BY_MEMORY.lock().unwrap_or_else(|e| e.into_inner());
        by.as_mut().and_then(|m| m.remove(&(memory as usize)))
    };
    let Some(keys) = keys else {
        return;
    };
    let mut kept = Vec::new();
    let mut evicted = Vec::new();
    {
        let mut map = texture_shard(memory as usize).write().unwrap_or_else(|e| e.into_inner());
        if let Some(m) = map.as_mut() {
            for k in keys {
                if m.get(&k).is_some_and(|t| t.target) {
                    kept.push(k);
                } else if let Some(t) = m.remove(&k) {
                    t.evicted.store(true, Ordering::Release);
                    evicted.push((k, t));
                }
            }
        }
    }
    if !kept.is_empty() {
        let mut by = BY_MEMORY.lock().unwrap_or_else(|e| e.into_inner());
        by.get_or_insert_with(HashMap::new).entry(memory as usize).or_default().extend(kept);
    }
    if stats && !evicted.is_empty() {
        UP_FORGOT[1].fetch_add(evicted.len() as u64, Ordering::Relaxed);
        UP_FORGOT[2].fetch_add(evicted.iter().map(|(_, t)| t.est_bytes).sum(), Ordering::Relaxed);
        if crate::diag_ds::probes_on() {
            probe_forgotten(memory as usize, &evicted);
        }
    }
    drop(evicted);
}

/// Evicts cold, unreferenced non-target `MetalTexture`s (`live_slots == 0`) from
/// `TEXTURES`, releasing their backing slots in `tex_heaps` back to Metal.
pub(crate) fn evict_unused(frame: u64) {
    // Size the texture cache budget from both the emulated console's memory
    // footprint and the host GPU's recommended working set: large enough to
    // keep initial-load and active-area textures warm (0 load-time evictions),
    // yet bounded so long movement sessions never push wired Metal residency
    // into kernel memory pressure on top of wrapped title memory buffers.
    let ws = super::working_set();
    let console_ram: u64 = match crate::console::current() {
        crate::console::Console::SeriesX => 14 << 30,
        crate::console::Console::SeriesS => 8 << 30,
    };
    let (unused_high, unused_low, total_high, hard_high) = if ws > 0 {
        let uh = (console_ram / 4).min(ws / 8).clamp(1 << 30, 3 << 30);
        let ul = uh / 2;
        let th = (console_ram * 3 / 4).min(ws / 4).clamp(4 << 30, 10 << 30);
        let hh = th.saturating_add(2 << 30).min(ws * 3 / 8).max(th);
        (uh, ul, th, hh)
    } else {
        let uh = (console_ram / 4).clamp(1 << 30, 3 << 30);
        let th = (console_ram * 3 / 4).clamp(4 << 30, 10 << 30);
        (uh, uh / 2, th, th.saturating_add(2 << 30))
    };
    // mac: the eviction's steps as timer slots (`reap.evict_textures.*`).
    use crate::diag_time::{self as dt, Slot};
    // mac: the next-frame pass after a capped one takes up the
    // candidates and budget that pass left instead of scanning TEXTURES twice
    // again (each pick is checked again under its shard's lock below).
    let rest = if crate::mem_caps::caps().evict_max != 0 {
        EVICT_REST.lock().unwrap_or_else(|e| e.into_inner()).take().filter(|r| r.frame + 1 >= frame)
    } else {
        None
    };
    let scan_t0 = dt::now();
    let (live_b, unused_b, mut cands) = if let Some(rest) = rest {
        (rest.live, rest.unused, rest.cands)
    } else {
        let (mut lb, mut ub) = (0u64, 0u64);
        let scan = dt::scope(Slot::ReapEvictTexturesScan);
        for shard in &TEXTURES {
            let map = shard.read().unwrap_or_else(|e| e.into_inner());
            let Some(m) = map.as_ref() else { continue };
            for t in m.values() {
                if t.target {
                    continue;
                }
                if t.live_slots.load(Ordering::Acquire) > 0 {
                    lb += t.est_bytes;
                } else {
                    ub += t.est_bytes;
                }
            }
        }
        drop(scan);
        let unused_floor = if lb + ub > hard_high { 0 } else { (unused_low / 2).min(256 << 20) };
        if ub <= unused_floor || (ub <= unused_high && lb + ub <= total_high) {
            return;
        }
        let min_age: u64 = if lb + ub > total_high { 60 } else { 300 };
        let _t = dt::scope(Slot::ReapEvictTexturesCands);
        let mut cands: Vec<(u64, (MemoryKey, u64), usize, u64)> = Vec::new();
        for shard in &TEXTURES {
            let map = shard.read().unwrap_or_else(|e| e.into_inner());
            let Some(m) = map.as_ref() else { continue };
            for (&k, t) in m {
                if t.target || t.live_slots.load(Ordering::Acquire) > 0 {
                    continue;
                }
                let lu = t.last_used.load(Ordering::Relaxed);
                if frame.saturating_sub(lu) >= min_age {
                    cands.push((lu, k, t.memory, t.est_bytes));
                }
            }
        }
        // mac: the two walks' cost, for `evict=`'s `scan=` (timers on).
        super::memory::note_evict_scan(dt::now().saturating_sub(scan_t0));
        (lb, ub, cands)
    };
    // mac: while a protection holds memory back, the release
    // queue's bytes and the residency removals not committed yet count as
    // still held (live): they are memory the title's textures no longer use.
    let caps = crate::mem_caps::caps();
    let scanned_live = live_b;
    let live_b = if caps.protecting() { live_b + super::memory::queued_bytes() } else { live_b };
    let over_hard = live_b + unused_b > hard_high;
    let unused_floor = if over_hard { 0 } else { (unused_low / 2).min(256 << 20) };
    let min_age: u64 = if live_b + unused_b > total_high { 60 } else { 300 };
    // Spread normal LRU trimming across calls so releasing thousands of cold
    // Metal textures never stalls a gameplay frame; allow full drain above hard_high.
    // mac: `MACBOX_EVICT_MAX_PER_PASS` (off: exactly the line
    // above's 256 / unbounded; on: at most its value unless far over the hard
    // budget, `crate::mem_caps::evict_limit`).
    let (max_evict, evict_fallback) = if caps.evict_max == 0 {
        (if over_hard { usize::MAX } else { 256 }, false)
    } else {
        crate::mem_caps::evict_limit(caps, over_hard, live_b + unused_b, hard_high, super::memory::held_bytes())
    };
    if !cands.is_empty() {
        let n_cands = cands.len() as u64;
        let sort = dt::scope(Slot::ReapEvictTexturesSort);
        cands.sort_unstable_by_key(|&(lu, _, _, _)| lu);
        let mut rem_unused = unused_b;
        let mut evicted = Vec::new();
        let mut by_remove: Vec<(usize, (MemoryKey, u64))> = Vec::new();
        let mut to_evict: Vec<(usize, (MemoryKey, u64), usize)> = Vec::new();
        // mac: GPU-written evictions and their keys (timers on).
        let diag = dt::on();
        let mut written = (0u64, 0u64);
        let mut recent: Vec<((MemoryKey, u64), bool)> = Vec::new();
        let mut picked = 0;
        for &(_, k, mem, sz) in &cands {
            if to_evict.len() >= max_evict
                || rem_unused <= unused_floor
                || (rem_unused <= unused_low && live_b + rem_unused <= total_high)
            {
                break;
            }
            rem_unused = rem_unused.saturating_sub(sz);
            to_evict.push(((mem >> 16) & (TEXTURE_SHARDS - 1), k, mem));
            picked += 1;
        }
        // mac: stopped at the cap with candidates left above the
        // hard budget: another pass next frame (never with the switch off),
        // from where this one stopped.
        let capped = caps.evict_max != 0 && to_evict.len() >= max_evict && (to_evict.len() as u64) < n_cands;
        if capped && over_hard {
            let left = cands.split_off(picked);
            super::memory::note_evict_rest(left.len() as u64);
            // What it leaves over the hard budget counts against the shared limit.
            super::memory::note_evict_over((live_b + rem_unused).saturating_sub(hard_high));
            *EVICT_REST.lock().unwrap_or_else(|e| e.into_inner()) = Some(EvictRest { frame, live: scanned_live, unused: rem_unused, cands: left });
            EVICT_AGAIN.store(true, Ordering::Relaxed);
        } else if caps.evict_max != 0 {
            super::memory::note_evict_rest(0);
            super::memory::note_evict_over(0);
        }
        if caps.evict_max != 0 {
            super::memory::note_evict_cap(capped, evict_fallback);
        }
        to_evict.sort_unstable_by_key(|&(s, _, _)| s);
        drop(sort);
        let mut i = 0;
        while i < to_evict.len() {
            let s = to_evict[i].0;
            let mut j = i + 1;
            while j < to_evict.len() && to_evict[j].0 == s {
                j += 1;
            }
            let _t = dt::scope(Slot::ReapEvictTexturesRemove);
            let asked = dt::now();
            let mut map = TEXTURES[s].write().unwrap_or_else(|e| e.into_inner());
            dt::since(Slot::ReapEvictTexturesRemoveWait, asked);
            if let Some(m) = map.as_mut() {
                for &(_, k, mem) in &to_evict[i..j] {
                    let ok = m.get(&k).is_some_and(|t| {
                        !t.target
                            && t.live_slots.load(Ordering::Acquire) == 0
                            && frame.saturating_sub(t.last_used.load(Ordering::Relaxed)) >= min_age
                    });
                    if ok && let Some(t) = m.remove(&k) {
                        t.evicted.store(true, Ordering::Release);
                        by_remove.push((mem, k));
                        if diag {
                            let gw = t.gpu_written.load(Ordering::Relaxed);
                            let wr = t.written.load(Ordering::Relaxed) != u64::MAX;
                            written.0 += u64::from(gw);
                            written.1 += u64::from(wr);
                            recent.push((k, gw || wr));
                        }
                        evicted.push(t);
                    }
                }
            }
            i = j;
        }
        if !by_remove.is_empty() {
            let _t = dt::scope(Slot::ReapEvictTexturesIndex);
            let mut by = BY_MEMORY.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(bm) = by.as_mut() {
                for (mem, k) in by_remove {
                    if let Some(v) = bm.get_mut(&mem) {
                        v.retain(|x| *x != k);
                        if v.is_empty() {
                            bm.remove(&mem);
                        }
                    }
                }
            }
        }
        super::memory::note_evicted(0, n_cands, evicted.len() as u64);
        // mac: what the pass drops (one relaxed load per texture).
        if diag {
            super::memory::note_evict_written(written.0, written.1);
            if !recent.is_empty() {
                let mut map = RECENT_EVICTED.lock().unwrap_or_else(|e| e.into_inner());
                let map = map.get_or_insert_with(HashMap::new);
                if map.len() > 1 << 16 {
                    map.retain(|_, &mut (at, _)| frame.saturating_sub(at) <= crate::diag_time::REMADE_WITHIN);
                }
                map.extend(recent.into_iter().map(|(k, gw)| (k, (frame, gw))));
            }
            let bytes = evicted.iter().map(|t| t.est_bytes).sum();
            let trk = evicted.iter().filter(|t| t.tracked_state.load(Ordering::Relaxed) == 1).count() as u64;
            // `full`: a pass with no bound on its size (above the hard budget, cap off or past its limit).
            super::memory::note_evict_pass(bytes, max_evict == usize::MAX, live_b, unused_b, trk);
        }
        let _t = dt::scope(Slot::ReapEvictTexturesDrop);
        drop(evicted);
    }
}

/// Diagnostic breakdown of `TEXTURES` (called only when `MACBOX_METAL_STATS` is set).
pub(crate) fn debug_stats() -> String {
    let (mut t_cnt, mut t_b) = (0u64, 0u64);
    let (mut l_cnt, mut l_b) = (0u64, 0u64);
    let (mut u_cnt, mut u_b) = (0u64, 0u64);
    let (mut z_cnt, mut z_b) = (0u64, 0u64);
    let (mut mm_cnt, mut mm_full, mut mm_need) = (0u64, 0u64, 0u64);
    let (mut un_cnt, mut un_b) = (0u64, 0u64);
    let (mut uploaded_b, mut h0_b, mut unmap_b, mut zero_sub_b, mut unwrapped_z_b, mut trim_save_b) = (0u64, 0u64, 0u64, 0u64, 0u64, 0u64);
    let mut live_ranges: Vec<(usize, usize)> = Vec::new();
    for shard in &TEXTURES {
        let map = shard.read().unwrap_or_else(|e| e.into_inner());
        let Some(m) = map.as_ref() else { continue };
        for t in m.values() {
            if t.target {
                t_cnt += 1;
                t_b += t.est_bytes;
                continue;
            }
            let is_live = t.live_slots.load(Ordering::Relaxed) > 0;
            if is_live {
                l_cnt += 1;
                l_b += t.est_bytes;
                live_ranges.push((t.memory, t.memory.saturating_add(t.est_bytes as usize)));
            } else {
                u_cnt += 1;
                u_b += t.est_bytes;
            }
            let tried = t.tried.load(Ordering::Relaxed);
            if !tried {
                un_cnt += 1;
                un_b += t.est_bytes;
            } else if let Ok(st) = t.state.try_lock() {
                if st.hashes.iter().all(|&h| h <= 1) {
                    z_cnt += 1;
                    z_b += t.est_bytes;
                }
                if is_live {
                    let mut first_active = u32::MAX;
                    let mips = t.mips.max(1);
                    for (sub, &(a, b)) in t.spans.iter().enumerate() {
                        let sz = b.saturating_sub(a) as u64;
                        let h = st.hashes.get(sub).copied().unwrap_or(0);
                        if h > 1 {
                            uploaded_b += sz;
                            first_active = first_active.min(sub as u32 % mips);
                        } else if h == 0 {
                            h0_b += sz;
                        } else if all_pages_unmapped(&st.unmapped, t.memory + a, t.memory + b) {
                            unmap_b += sz;
                        } else {
                            zero_sub_b += sz;
                            if super::memory::range_unwrapped(t.memory + a, t.memory + b) {
                                unwrapped_z_b += sz;
                            }
                        }
                    }
                    if first_active > 0 && first_active < mips {
                        let shift = (first_active * 2).min(30);
                        let need = (t.est_bytes >> shift).max(4096);
                        trim_save_b += t.est_bytes.saturating_sub(need);
                    }
                }
            }
            let mv = t.min_viewed_mip.load(Ordering::Relaxed);
            if mv > 0 && mv < u8::MAX && u32::from(mv) < t.mips {
                mm_cnt += 1;
                mm_full += t.est_bytes;
                let shift = (u32::from(mv) * 2).min(30);
                mm_need += (t.est_bytes >> shift).max(4096);
            }
        }
    }
    live_ranges.sort_unstable_by_key(|&(s, _)| s);
    let (mut uniq_b, mut cur_s, mut cur_e) = (0u64, 0usize, 0usize);
    for (s, e) in live_ranges {
        if s > cur_e {
            uniq_b += (cur_e - cur_s) as u64;
            cur_s = s;
            cur_e = e;
        } else {
            cur_e = cur_e.max(e);
        }
    }
    uniq_b += (cur_e - cur_s) as u64;
    let remade = REMADE.lock().unwrap_or_else(|e| e.into_inner()).len();
    format!(
        "tex_target={t_cnt}({}M) tex_live={l_cnt}({}M uniq={}M up={}M h0={}M unmap={}M zsub={}M(unwrapped={}M) trim_save={}M) tex_unused={u_cnt}({}M) tex_untried={un_cnt}({}M) tex_zero={z_cnt}({}M) tex_minmip={mm_cnt}({}M->{}M) remade={remade}",
        t_b >> 20, l_b >> 20, uniq_b >> 20, uploaded_b >> 20, h0_b >> 20, unmap_b >> 20, zero_sub_b >> 20, unwrapped_z_b >> 20, trim_save_b >> 20, u_b >> 20, un_b >> 20, z_b >> 20, mm_full >> 20, mm_need >> 20
    )
}
/// Compact entry in [`VIEWED`] carrying a cached copy of `tracked_bit` so
/// `refresh_viewed` checks `crate::watch::clean_bit` on clean textures without
/// chasing 30,000+ heap `Arc<MetalTexture>` pointers every frame.
struct ViewedEntry {
    tex: Arc<MetalTexture>,
    bit: AtomicU32,
}

/// Textures a heap views: brought up to date before the frame's first
/// submission ([`refresh_viewed`]).
static VIEWED: RwLock<Vec<ViewedEntry>> = RwLock::new(Vec::new());
/// Newly bound CPU-fed textures that have not been uploaded yet, so a mid-frame
/// `sync_heaps` uploads them before the submission that first references them.
static HAS_UNTRIED: AtomicBool = AtomicBool::new(false);
static UNTRIED: Mutex<Vec<Arc<MetalTexture>>> = Mutex::new(Vec::new());

/// Whether newly bound CPU-fed textures are waiting for their first upload.
pub(crate) fn has_untried() -> bool {
    HAS_UNTRIED.load(Ordering::Acquire)
}

/// mac: `MetalTexture::skip`: never left out by a drain.
const SKIP_NEVER: u64 = u64::MAX;
/// mac: `MetalTexture::skip`: a slot named it after its first skip.
const SKIP_NAMED: u64 = 1 << 63;
/// mac: `MetalTexture::skip`: it turned GPU-written before its first
/// upload: the next drain uploads it all the same ([`MetalTexture::owed`]).
const SKIP_OWED: u64 = 1 << 62;
/// mac: `MetalTexture::skip`: named, then left out again (`cleared=`).
const SKIP_CLEARED: u64 = 1 << 61;
/// mac: `MetalTexture::skip`: its first pass ran (`named=` counted).
const SKIP_DONE: u64 = 1 << 60;
/// mac: `MetalTexture::skip`: the frame bits.
const SKIP_FRAME: u64 = SKIP_DONE - 1;

/// mac: `MACBOX_TEX_SKIP_UNNAMED` at an upload drain: leaves out of
/// `todo` every texture `crate::follow_mip::skip` takes
/// ([`MetalTexture::skip_now`]); they stay untried, out of the queue, until
/// a slot names one ([`add_slot`] queues it again and that slot waits).
/// Nothing when the switch does not apply (one relaxed load).
fn skip_unnamed(todo: &mut Vec<Arc<MetalTexture>>) {
    #[cfg(test)]
    if let Some(hook) = DRAIN_HOOK.with(|h| h.borrow_mut()[0].take()) {
        hook();
    }
    if crate::follow_mip::skip_on() {
        todo.retain(|t| !t.skip_now());
    }
    #[cfg(test)]
    if let Some(hook) = DRAIN_HOOK.with(|h| h.borrow_mut()[1].take()) {
        hook();
    }
}

#[cfg(test)]
thread_local! {
    /// Tests: run once in this thread's next [`found_skipped`] that queues,
    /// after the queueing, before the texture is marked GPU-written.
    static FOUND_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn test_found_hook(hook: Box<dyn FnOnce()>) {
    FOUND_HOOK.with(|h| *h.borrow_mut() = Some(hook));
}

#[cfg(test)]
type DrainHooks = [Option<Box<dyn FnOnce()>>; 2];

#[cfg(test)]
thread_local! {
    /// Tests: run once at the next [`skip_unnamed`] of this thread, before
    /// (`[0]`) or after (`[1]`) its decisions (an injected interleaving).
    static DRAIN_HOOK: std::cell::RefCell<DrainHooks> = const { std::cell::RefCell::new([None, None]) };
}

/// Tests: `hook` runs at this thread's next upload pass, before (`after`
/// false) or after the skip decisions.
#[cfg(test)]
pub(crate) fn test_drain_hook(after: bool, hook: Box<dyn FnOnce()>) {
    DRAIN_HOOK.with(|h| h.borrow_mut()[usize::from(after)] = Some(hook));
}

/// mac: `t` turns GPU-written (`why`) where nothing can upload it
/// first, while a drain had left it out and it was never uploaded
/// (`MACBOX_TEX_SKIP_UNNAMED`; must not happen: `found=`, the first 8
/// logged). It is made safe all the same: it is owed its upload
/// ([`SKIP_OWED`]), queued for the next drain, which runs before the
/// submission of any list recorded after this (`crate::metal::queue::
/// execute` uploads before it queues the lists), and the drains take it
/// though GPU-written; a copy into it uploads it first (`fresh_to`). So
/// the GPU writes over what the title wrote, as when the drain uploaded
/// it. Nothing for a texture that does not follow (a plain field read).
fn found_skipped(t: &Arc<MetalTexture>, why: crate::follow_mip::Found) {
    if !t.skipped_unuploaded() {
        return;
    }
    if t.skip.fetch_or(SKIP_OWED, Ordering::AcqRel) & SKIP_OWED == 0 {
        crate::follow_mip::found(why);
        // Owed is set above, before it is queued: a drain that takes it
        // from the queue sees it owed and never leaves it out again
        // (`skip_now`), whether or not it is GPU-written yet.
        UNTRIED.lock().unwrap_or_else(|e| e.into_inner()).push(t.clone());
        HAS_UNTRIED.store(true, Ordering::Release);
        #[cfg(test)]
        if let Some(hook) = FOUND_HOOK.with(|h| h.borrow_mut().take()) {
            hook();
        }
        static SEEN: AtomicU64 = AtomicU64::new(0);
        if SEEN.fetch_add(1, Ordering::Relaxed) < 8 {
            tracing::warn!(
                memory = format_args!("{:#x}", t.memory),
                ?why,
                mips = t.mips,
                "metal: a texture never uploaded (MACBOX_TEX_SKIP_UNNAMED) turns GPU-written: uploaded at the next drain"
            );
        }
    }
}

/// mac: [`note_viewed_mip`], and with `MACBOX_DIAG_UPLOAD_PROBES`
/// and the upload log on, its view-mip event (`V` line) and the texture's
/// view summary for its `U` lines; `note` describes the view (called only
/// then). Off: one relaxed load more than [`note_viewed_mip`]. Nothing
/// here changes what is noted.
pub(crate) fn note_viewed_mip_from(t: &Arc<MetalTexture>, level: u32, path: crate::follow_mip::Path, note: impl FnOnce() -> ViewNote) {
    if !crate::diag_ds::probes_on() || t.target || t.gpu_written.load(Ordering::Relaxed) || !crate::diag_uploads::on() {
        note_viewed_mip(t, level, path);
        return;
    }
    let _t = crate::diag_time::scope(crate::diag_time::Slot::ProbeViewMip);
    let before = t.min_viewed_mip.load(Ordering::Acquire);
    let latest = t.latest.load(Ordering::Acquire);
    note_viewed_mip(t, level, path);
    let after = t.min_viewed_mip.load(Ordering::Acquire);
    let fol = t.follow.then(|| (latest, t.latest.load(Ordering::Acquire)));
    t.probe_view(&note(), before, after, fol);
}

/// Records that an SRV (or copy/default view, `level = 0`) views mip `level`
/// and coarser on `t`. If a previously uploaded texture gains a finer viewed
/// mip, queues it for immediate upload before the next submission.
/// mac: a texture that follows its latest view (`MACBOX_TEX_FOLLOW_MIN`)
/// takes `level` as that view's instead ([`follow_note`]); `path` is what
/// noted it. With the switch off the check is a plain field read.
pub(crate) fn note_viewed_mip(t: &Arc<MetalTexture>, level: u32, path: crate::follow_mip::Path) {
    if t.target || t.gpu_written.load(Ordering::Relaxed) {
        return;
    }
    if t.follow {
        follow_note(t, level, path);
        return;
    }
    let lvl = level.min(255) as u8;
    if t.min_viewed_mip.load(Ordering::Relaxed) <= lvl {
        return;
    }
    let prev = t.min_viewed_mip.fetch_min(lvl, Ordering::AcqRel);
    if prev != u8::MAX && lvl < prev && t.tried.load(Ordering::Acquire) {
        t.needs_mip_upload.store(true, Ordering::Release);
        t.checked.store(u64::MAX, Ordering::Relaxed);
        UNTRIED.lock().unwrap_or_else(|e| e.into_inner()).push(t.clone());
        HAS_UNTRIED.store(true, Ordering::Release);
    }
}

/// mac: whether a held level leaves finer levels out (not 0, not none).
fn follow_trims(held: u8) -> bool {
    held != 0 && held != crate::follow_mip::NONE
}

/// mac: whether `MACBOX_TEX_FOLLOW_MIN` applies to a texture made as
/// this (`crate::follow_mip::eligible`; only asked with the switch on).
fn follow_of(target: bool, mips: u32, kind: u64, spans: &[(usize, usize)], usage: u64) -> Result<(), crate::follow_mip::Left> {
    crate::follow_mip::eligible(target, mips, matches!(kind, kind::TWO | kind::TWO_ARRAY), !spans.is_empty(), usage & 2 != 0)
}

/// mac: a view of `level` was made for following texture `t` (or a
/// cached one written into a slot again; `crate::follow_mip`'s rule). A
/// finer level than followed lowers it at once; one finer than held is
/// uploaded before the next submission and a slot viewing `t` waits for it
/// ([`queue_upload`]), whether or not its first upload ran or is running
/// (decided under `tracked`, where the pass stores `held` as it plans).
/// Rises come only from the slot counts ([`follow_slot`]).
/// `min_viewed_mip` keeps the lowest level for the records only.
fn follow_note(t: &Arc<MetalTexture>, level: u32, path: crate::follow_mip::Path) {
    crate::follow_mip::note(path);
    let lvl = level.min(t.mips.saturating_sub(1)).min(254) as u8;
    t.min_viewed_mip.fetch_min(lvl, Ordering::AcqRel);
    let due = {
        let _g = follow_lock(t);
        t.follow_lower(lvl)
    };
    if due {
        UNTRIED.lock().unwrap_or_else(|e| e.into_inner()).push(t.clone());
        HAS_UNTRIED.store(true, Ordering::Release);
    }
}

/// mac: `t`'s `tracked` lock taken on the view-write path (a view
/// noted, a slot's level counted), counted with its wait (`vlock=`).
fn follow_lock(t: &MetalTexture) -> std::sync::MutexGuard<'_, Option<crate::watch::Tracked>> {
    use crate::follow_mip::{self as fm, C};
    let asked = std::time::Instant::now();
    let g = t.tracked.lock().unwrap_or_else(|e| e.into_inner());
    fm::add(C::ViewLocks, 1);
    fm::add(C::ViewLockWaitNs, asked.elapsed().as_nanos() as u64);
    g
}

#[cfg(test)]
thread_local! {
    /// Tests: run once inside [`follow_slot`] after its counts moved and
    /// were read, before it decides (an injected interleaving).
    static SLOT_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

/// mac: a descriptor slot's view of `t` changes the level it counts,
/// from `old` to `new` (`follow_mip::NONE`: it did not / no longer views
/// `t`), written through `via` (`crate::diag_uploads::via`). The followed
/// level is the finest of the live slots': a rise (the finest live view
/// went coarser) narrows the watch only after `follow_mip::narrow_frames`
/// (queued for then, [`narrow_due`]; slots do not wait and it is no stale
/// bind); a finer one lowers it as a new view does. A view written coarser
/// than another live slot's is a pin, counted by `via`. Nothing for a
/// texture that does not follow (a plain field read).
pub(crate) fn follow_slot(t: &Arc<MetalTexture>, old: u8, new: u8, via: u8) {
    use crate::follow_mip::{self as fm, C, LEVELS, NONE};
    let Some(levels) = t.slot_levels.as_ref() else { return };
    if old == new {
        return;
    }
    let at = |l: u8| usize::from(l).min(LEVELS - 1);
    // The counts move, are read and decided on under `tracked`, so slot
    // writes of the same texture on other threads cannot interleave between
    // the read and the decision (and the pass plans under it too).
    let g = follow_lock(t);
    if new != NONE {
        levels[at(new)].fetch_add(1, Ordering::AcqRel);
    }
    if old != NONE {
        let _ = levels[at(old)].fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1));
    }
    let counts: [u32; LEVELS] = std::array::from_fn(|i| levels[i].load(Ordering::Acquire));
    #[cfg(test)]
    if let Some(hook) = SLOT_HOOK.with(|h| h.borrow_mut().take()) {
        hook();
    }
    let Some(finest) = fm::finest(&counts) else { return };
    if new != NONE && usize::from(finest) < at(new) {
        fm::pin(via);
    }
    let f = finest.min(t.mips.saturating_sub(1).min(254) as u8);
    let (due, rise) = {
        let _g = g;
        let cur = t.latest.load(Ordering::Acquire);
        if cur != NONE && f > cur {
            t.latest.store(f, Ordering::Release);
            let held = t.held.load(Ordering::Acquire);
            let rise = held != NONE && f > held;
            if rise {
                t.rise_since.store(crate::frame::current(), Ordering::Relaxed);
            }
            (false, rise)
        } else {
            (t.follow_lower(f), false)
        }
    };
    if due {
        UNTRIED.lock().unwrap_or_else(|e| e.into_inner()).push(t.clone());
        HAS_UNTRIED.store(true, Ordering::Release);
    }
    if rise {
        fm::add(C::Rise, 1);
        let when = crate::frame::current().saturating_add(fm::narrow_frames());
        NARROW_LATER.lock().unwrap_or_else(|e| e.into_inner()).push((when, Arc::downgrade(t)));
        fm::flag(fm::NARROW);
    }
}

/// mac: runs [`MetalTexture::follow_check`] when a following
/// texture's pass ends, on every exit.
struct FollowCheck<'a>(&'a MetalTexture, u32);

impl Drop for FollowCheck<'_> {
    fn drop(&mut self) {
        self.0.follow_check(self.1);
    }
}

/// mac: following textures whose followed level rose, with the frame
/// their watch may narrow from ([`narrow_due`]).
static NARROW_LATER: Mutex<Vec<(u64, std::sync::Weak<MetalTexture>)>> = Mutex::new(Vec::new());

/// mac: the textures whose narrowing is due by `frame` go to `out`
/// for this frame's pass (looked at afresh: not stale binds); the rest wait.
fn narrow_due(frame: u64, out: &mut Vec<Arc<MetalTexture>>) {
    let mut q = NARROW_LATER.lock().unwrap_or_else(|e| e.into_inner());
    q.retain(|(when, w)| {
        if *when > frame {
            return true;
        }
        if let Some(t) = w.upgrade()
            && !t.gpu_written.load(Ordering::Relaxed)
        {
            t.checked.store(u64::MAX, Ordering::Relaxed);
            out.push(t);
        }
        false
    });
    if !q.is_empty() {
        crate::follow_mip::flag(crate::follow_mip::NARROW);
    }
}

/// mac: whether `t` follows its views (a cached descriptor entry of
/// it then carries its level).
pub(crate) fn follows(t: &MetalTexture) -> bool {
    t.follow
}

/// mac: a cached descriptor entry's view of following texture `t`
/// (`packed`: `crate::follow_mip::pack_cached`) is written into a slot
/// again: its level is noted as a new view's is (views are made as asked,
/// so the entry always holds), then checked ([`check_view`]).
pub(crate) fn cached_view_noted(t: &Arc<MetalTexture>, packed: u32) {
    use crate::diag_uploads::via;
    let (asked, path, dim) = crate::follow_mip::unpack_cached(packed);
    note_viewed_mip_from(t, asked, path, || ViewNote {
        dim,
        md: asked,
        mips: t.mips,
        lod: None,
        words: None,
        via: via::CACHE | if path == crate::follow_mip::Path::Default { via::DEFAULT } else { via::SRV },
    });
    check_view(t, asked, dim);
}

/// mac: the independent check of a view of `level` just made (or
/// written again) for following texture `t`: finer than its held level
/// with no upload of it due or running would show levels never uploaded or
/// no longer watched (`unheld=`, must stay 0; the first 8 logged, and with
/// the upload log the first 64 as `V` records marked `UNHELD`).
pub(crate) fn check_view(t: &Arc<MetalTexture>, level: u32, dim: u8) {
    if !t.follow || t.gpu_written.load(Ordering::Relaxed) {
        return;
    }
    let held = t.held.load(Ordering::Acquire);
    if held == crate::follow_mip::NONE
        || level >= u32::from(held)
        || t.needs_mip_upload.load(Ordering::Acquire)
        || t.uploading.load(Ordering::Acquire)
    {
        return;
    }
    crate::follow_mip::add(crate::follow_mip::C::Unheld, 1);
    static SEEN: AtomicU64 = AtomicU64::new(0);
    let n = SEEN.fetch_add(1, Ordering::Relaxed);
    if n < 8 {
        tracing::warn!(
            memory = format_args!("{:#x}", t.memory),
            level,
            held,
            mips = t.mips,
            "metal: a view finer than its texture holds with no upload due (MACBOX_TEX_FOLLOW_MIN)"
        );
    }
    if n < 64 && crate::diag_ds::probes_on() && crate::diag_uploads::on() {
        let latest = t.latest.load(Ordering::Acquire);
        crate::diag_uploads::view_event(&crate::diag_uploads::ViewEvent {
            memory: t.memory as u64,
            dim,
            md: level.min(255) as u8,
            mips: t.mips.min(255) as u8,
            lod: None,
            words: None,
            via: 0,
            before: held,
            after: held,
            up: 1,
            fol: Some((latest, latest)),
            unheld: true,
        });
    }
}

/// mac: whether `t` follows its latest view with finer levels left
/// out (a GPU write into it must find every level uploaded first,
/// `MetalTexture::refresh_now`); false for every other texture.
pub(crate) fn trimmed(t: &MetalTexture) -> bool {
    t.follow && !t.gpu_written.load(Ordering::Relaxed) && follow_trims(t.held.load(Ordering::Acquire))
}

/// mac: a following texture turns GPU-written (counted when it held
/// a level above 0, which its levels finer than that never got).
fn follow_gpu_written(t: &MetalTexture) {
    if t.follow && !t.gpu_written.load(Ordering::Relaxed) {
        let _g = t.tracked.lock().unwrap_or_else(|e| e.into_inner());
        let held = t.held.load(Ordering::Acquire);
        if follow_trims(held) {
            crate::follow_mip::left(crate::follow_mip::Left::GpuWritten);
            t.set_held(held, 0);
        }
    }
}

/// Records that a live descriptor-heap slot now views `t` (and lists `t` in
/// [`VIEWED`] once if it is CPU-fed). A copy never uploaded, or whose memory
/// was written or went unwatched since its upload (while no slot viewed it,
/// the frame's first pass passed it over), is uploaded before the next
/// submission. Whether the slot waits for an upload ([`queue_upload`]).
pub(crate) fn add_slot(t: &Arc<MetalTexture>) -> bool {
    if t.target {
        return false;
    }
    let f = crate::frame::current();
    if t.last_used.load(Ordering::Relaxed) != f {
        t.last_used.store(f, Ordering::Relaxed);
    }
    t.live_slots.fetch_add(1, Ordering::Relaxed);
    // mac: `MACBOX_TEX_SKIP_UNNAMED`'s `named=` (a plain field read
    // for a texture that does not follow). The upload is queued below as
    // for any texture never uploaded.
    if t.follow {
        t.note_named();
    }
    if !t.listed.load(Ordering::Relaxed) && !t.listed.swap(true, Ordering::Relaxed) {
        VIEWED
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .push(ViewedEntry { tex: t.clone(), bit: AtomicU32::new(u32::MAX) });
    }
    queue_upload(t)
}

/// Queues the upload of a CPU-fed copy never uploaded, or whose memory was
/// written or went unwatched since, for before the next submission. Whether
/// a slot viewing it now waits for an upload: that one, or that of mips a
/// view newly takes ([`note_viewed_mip`]).
pub(crate) fn queue_upload(t: &Arc<MetalTexture>) -> bool {
    if t.target || t.gpu_written.load(Ordering::Relaxed) {
        return false;
    }
    let tried = t.tried.load(Ordering::Relaxed);
    let stale = tried
        && match t.tracked_state.load(Ordering::Acquire) {
            0 => true,
            1 => {
                let bit = t.tracked_bit.load(Ordering::Relaxed);
                bit == u32::MAX || !crate::watch::clean_bit(Some(bit))
            }
            _ => false,
        };
    if stale {
        t.checked.store(u64::MAX, Ordering::Relaxed);
    }
    if stale || !tried {
        UNTRIED.lock().unwrap_or_else(|e| e.into_inner()).push(t.clone());
        HAS_UNTRIED.store(true, Ordering::Release);
    }
    stale || !tried || t.needs_mip_upload.load(Ordering::Acquire)
}

/// Records that a live descriptor-heap slot stopped viewing `t`.
pub(crate) fn remove_slot(t: &MetalTexture) {
    if !t.target {
        let f = crate::frame::current();
        if t.last_used.load(Ordering::Relaxed) != f {
            t.last_used.store(f, Ordering::Relaxed);
        }
        t.live_slots.fetch_sub(1, Ordering::Relaxed);
    }
}

struct UploadCmd {
    buf: Handle,
    offset: u64,
    row: u64,
    image: u64,
    tex: Handle,
    mip: u32,
    slice: u32,
    origin: [u32; 3],
    size: [u32; 3],
}

/// Dirty pages/checksum taken for one texture in Phase 1 before parallel detiling.
struct DirtyWork {
    tex: Arc<MetalTexture>,
    tracked: bool,
    tried: bool,
    copy: Vec<(usize, usize)>,
    zero: Vec<(usize, usize)>,
    sum: u64,
}

/// Viewed textures of untracked memory whose checksum is taken in one
/// frame, in turn.
const CHECKS_PER_FRAME: usize = 64;
static NEXT_CHECK: AtomicU64 = AtomicU64::new(0);

static UP_SCAN_NS: AtomicU64 = AtomicU64::new(0);
static UP_DETACH_NS: AtomicU64 = AtomicU64::new(0);
static UP_DETACH_N: AtomicU64 = AtomicU64::new(0);
static UP_TRACK_NS: AtomicU64 = AtomicU64::new(0);
static UP_TRACK_N: AtomicU64 = AtomicU64::new(0);
static UP_TAKE_NS: AtomicU64 = AtomicU64::new(0);
static UP_DETILE_NS: AtomicU64 = AtomicU64::new(0);
static UP_WORK_N: AtomicU64 = AtomicU64::new(0);
static UP_FALSE_DIRTY_N: AtomicU64 = AtomicU64::new(0);
static UP_UNTRACKED_N: AtomicU64 = AtomicU64::new(0);
static UP_CMDS_N: AtomicU64 = AtomicU64::new(0);
static UP_BYTES_N: AtomicU64 = AtomicU64::new(0);
// mac: for the long-frame line (`MACBOX_METAL_STATS`), both refreshes (the
// frame's full one and the mid-frame one of newly bound textures): textures
// handed to `take_dirty_batch`; of them never uploaded before, and of those
// the ones whose pages were all / partly watched already (another copy's
// tracker, or one over a view of the same pages); textures that got upload
// commands for the first time / again, and the bytes detiled for them; the
// re-uploads by cause ([`RE_MIP`]...), textures and bytes.
static UP_VISIT_N: AtomicU64 = AtomicU64::new(0);
static UP_NEW_N: AtomicU64 = AtomicU64::new(0);
static UP_NEW_TRACKED_N: AtomicU64 = AtomicU64::new(0);
static UP_NEW_PART_N: AtomicU64 = AtomicU64::new(0);
static UP_FIRST_N: AtomicU64 = AtomicU64::new(0);
static UP_FIRST_BYTES: AtomicU64 = AtomicU64::new(0);
static UP_RE_N: AtomicU64 = AtomicU64::new(0);
static UP_RE_BYTES: AtomicU64 = AtomicU64::new(0);
/// Textures and bytes per re-upload cause.
static UP_RE_CAUSE: [[AtomicU64; 2]; 4] = [const { [const { AtomicU64::new(0) }; 2] }; 4];
/// mac: why a subresource of a texture uploaded before is uploaded (again):
/// it was never looked at (a finer mip a view newly takes; 0 in `hashes`);
/// it was all zero or unmapped at its last look (1: these are its first
/// bytes); it was uploaded and its pages were written since; untracked
/// memory whose checksum changed.
const RE_MIP: usize = 0;
const RE_FILL: usize = 1;
const RE_DIRTY: usize = 2;
const RE_SUM: usize = 3;

fn re_cause(is_tracked: bool, hash_before: u64) -> usize {
    match (is_tracked, hash_before) {
        (false, _) => RE_SUM,
        (true, 0) => RE_MIP,
        (true, 1) => RE_FILL,
        (true, _) => RE_DIRTY,
    }
}

/// mac: the frame's new textures' leads (ms from DirectStorage's last write
/// report over their pages to this first look), and how many had none.
static LEADS: Mutex<(Vec<u64>, u64)> = Mutex::new((Vec::new(), 0));

/// mac: the long-frame line's `lead_ms=` for the new textures since the
/// last call (every present with `MACBOX_METAL_STATS`); `None`, and no
/// lock, with the probes off (`MACBOX_DIAG_UPLOAD_PROBES`).
pub(crate) fn take_leads() -> Option<String> {
    if !crate::diag_ds::probes_on() {
        return None;
    }
    let (mut leads, unknown) = std::mem::take(&mut *LEADS.lock().unwrap_or_else(|e| e.into_inner()));
    Some(crate::diag_time::lead_text(&mut leads, unknown))
}

/// mac: the upload counters the long-frame line takes per-frame deltas of
/// ([`crate::diag_time::upload_text`] has the order). They only grow: the
/// 5-second line takes its own deltas ([`take_upload_stats`]).
pub(crate) fn upload_sums() -> [u64; crate::diag_time::UPLOAD_COUNTS] {
    let c = &UP_RE_CAUSE;
    let pass: [u64; crate::diag_time::UPLOAD_PASS] = [
        &UP_VISIT_N,
        &UP_NEW_N,
        &UP_NEW_TRACKED_N,
        &UP_NEW_PART_N,
        &UP_FIRST_N,
        &UP_FIRST_BYTES,
        &UP_RE_N,
        &UP_RE_BYTES,
        &c[RE_MIP][0],
        &c[RE_MIP][1],
        &c[RE_FILL][0],
        &c[RE_FILL][1],
        &c[RE_DIRTY][0],
        &c[RE_DIRTY][1],
        &c[RE_SUM][0],
        &c[RE_SUM][1],
        &UP_WORK_N,
        &UP_FALSE_DIRTY_N,
        &UP_UNTRACKED_N,
        &UP_CMDS_N,
        &UP_BYTES_N,
        &UP_TRACK_N,
        &UP_DETACH_N,
    ]
    .map(|c| c.load(Ordering::Relaxed));
    let churn = churn_sums();
    std::array::from_fn(|i| if i < pass.len() { pass[i] } else { churn[i - pass.len()] })
}

/// mac: the churn counters that end the long-frame line's `up=`
/// ([`crate::diag_time::churn_text`] has the fields and the order).
/// [`forget_at`]'s calls, the textures they dropped and those textures'
/// estimated bytes (plain adds with `MACBOX_METAL_STATS`).
static UP_FORGOT: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
/// `MACBOX_DIAG_UPLOAD_PROBES` only: per `again=` class (the key's four age
/// buckets, [`AGAIN_ADDR`], [`AGAIN_FRESH`]) the textures made and their
/// first upload's bytes; for [`AGAIN_SAME`] and [`AGAIN_DIFF`], subresources
/// and their bytes.
static UP_AGAIN: [[AtomicU64; 2]; 8] = [const { [const { AtomicU64::new(0) }; 2] }; 8];
const AGAIN_ADDR: usize = 4;
const AGAIN_FRESH: usize = 5;
const AGAIN_SAME: usize = 6;
const AGAIN_DIFF: usize = 7;
/// `MACBOX_DIAG_UPLOAD_PROBES` only: bytes of first uploads whose content
/// was seen before and all of them, the same of re-uploads, and bytes of
/// subresources found all zero or unmapped.
static UP_SEEN: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
const SEEN_ZERO: usize = 4;

/// mac, `MACBOX_DIAG_UPLOAD_PROBES` only: the textures [`forget_at`] dropped
/// lately (nothing is kept with the probes off).
static FORGOTTEN: Mutex<Option<crate::diag_ds::Forgotten<(MemoryKey, u64)>>> = Mutex::new(None);
const FORGOTTEN_CAP: usize = 200_000;
/// mac, the same switch: the contents uploaded lately ([`probe_seen`]).
static SEEN: Mutex<Option<crate::diag_ds::SeenSet>> = Mutex::new(None);
const SEEN_CAP: usize = 900_000;

fn churn_sums() -> [u64; crate::diag_time::UPLOAD_CHURN] {
    let mut out = [0; crate::diag_time::UPLOAD_CHURN];
    let all = UP_FORGOT.iter().chain(UP_AGAIN.iter().flatten()).chain(&UP_SEEN);
    for (o, c) in out.iter_mut().zip(all) {
        *o = c.load(Ordering::Relaxed);
    }
    out
}

/// mac, `MACBOX_DIAG_UPLOAD_PROBES` only: [`forget_at`] dropped the textures
/// `gone` at `memory`: they go to [`FORGOTTEN`] with the hashes they had
/// uploaded (none for one whose state is in use: its lock is not waited
/// for). On the releasing thread, under its own timer slot.
#[cold]
fn probe_forgotten(memory: usize, gone: &[((MemoryKey, u64), Arc<MetalTexture>)]) {
    let _t = crate::diag_time::scope(crate::diag_time::Slot::QExecuteUploadProbeAgain);
    let frame = crate::frame::current();
    type Note = ((MemoryKey, u64), Box<[u64]>);
    let notes: Vec<Note> = gone
        .iter()
        .map(|(k, t)| (*k, t.state.try_lock().map(|st| st.hashes.as_slice().into()).unwrap_or_default()))
        .collect();
    let mut forgotten = FORGOTTEN.lock().unwrap_or_else(|e| e.into_inner());
    let forgotten = forgotten.get_or_insert_with(|| crate::diag_ds::Forgotten::new(FORGOTTEN_CAP));
    for (key, hashes) in notes {
        forgotten.forgot(key, memory, frame, hashes);
    }
}

/// mac, `MACBOX_DIAG_UPLOAD_PROBES` only: the uploadable texture `t` was
/// just made for `key` (not yet shared): its `again=` class from
/// [`FORGOTTEN`], kept in its state for its first upload
/// ([`MetalTexture::detile_dirty_inner`]). Under its own timer slot.
#[cold]
fn probe_made(key: &(MemoryKey, u64), t: &mut MetalTexture) {
    use crate::diag_ds::Again;
    let _t = crate::diag_time::scope(crate::diag_time::Slot::QExecuteUploadProbeAgain);
    let frame = crate::frame::current();
    let again = match FORGOTTEN.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        Some(forgotten) => forgotten.made(key, t.memory, frame),
        None => Again::Fresh,
    };
    let st = t.state.get_mut().unwrap_or_else(|e| e.into_inner());
    let class = match again {
        Again::Key { age, hashes } => {
            st.again_hashes = hashes;
            crate::diag_ds::again_bucket(age)
        }
        Again::Addr => AGAIN_ADDR,
        Again::Fresh => AGAIN_FRESH,
    };
    st.again = class as u8 + 1;
    UP_AGAIN[class][0].fetch_add(1, Ordering::Relaxed);
}

/// mac, `MACBOX_DIAG_UPLOAD_PROBES` only: a texture's upload (its first:
/// `!tried`) has the contents `keys` ([`crate::diag_ds::seen_key`], bytes):
/// asks and fills [`SEEN`] (its mutex once per texture with uploads) and
/// counts the bytes seen before. On a pool thread, under its own timer slot.
#[cold]
fn probe_seen(tried: bool, keys: &[(u64, u64)]) {
    let _t = crate::diag_time::scope(crate::diag_time::Slot::QExecuteUploadProbeSeen);
    let (mut seen, mut total) = (0u64, 0u64);
    {
        let mut set = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        let set = set.get_or_insert_with(|| crate::diag_ds::SeenSet::new(SEEN_CAP));
        for &(key, bytes) in keys {
            total += bytes;
            if set.seen(key) {
                seen += bytes;
            }
        }
    }
    let at = if tried { 2 } else { 0 };
    UP_SEEN[at].fetch_add(seen, Ordering::Relaxed);
    UP_SEEN[at + 1].fetch_add(total, Ordering::Relaxed);
}

/// mac: a pass looks at `new` textures never uploaded (one counter add,
/// with `MACBOX_METAL_STATS`).
fn note_new(new: u64) {
    if new != 0 && super::queue::stats_timing_on() {
        UP_NEW_N.fetch_add(new, Ordering::Relaxed);
    }
}

/// mac, `MACBOX_DIAG_UPLOAD_PROBES` only (the caller asked
/// `crate::diag_ds::probes_on`, once per pass): the memory `(start, len)`
/// of the textures never uploaded that a pass looks at, BEFORE it attaches
/// their trackers: counts the ones whose pages something watched already
/// (the guard lock as reader) and keeps their leads (the write-time
/// table's mutex and [`LEADS`]), each under its own timer slot.
#[cold]
fn probe_new(fresh: &[(usize, usize)]) {
    use crate::diag_time::{self as dt, Slot};
    if fresh.is_empty() {
        return;
    }
    {
        let _t = dt::scope(Slot::QExecuteUploadProbeTracked);
        for cover in crate::watch::watched_before(fresh) {
            match cover {
                2 => UP_NEW_TRACKED_N.fetch_add(1, Ordering::Relaxed),
                1 => UP_NEW_PART_N.fetch_add(1, Ordering::Relaxed),
                _ => 0,
            };
        }
    }
    let _t = dt::scope(Slot::QExecuteUploadProbeLead);
    let ago: Vec<Option<u64>> = fresh.iter().map(|&(at, len)| crate::diag_ds::written_ms_ago(at, len)).collect();
    let mut leads = LEADS.lock().unwrap_or_else(|e| e.into_inner());
    leads.1 += ago.iter().filter(|a| a.is_none()).count() as u64;
    leads.0.extend(ago.into_iter().flatten());
}

/// mac: a texture got the upload commands `cmds`, for the first time or
/// again; `causes`: of a texture uploaded before, the bytes per cause.
fn note_uploaded(tried: bool, cmds: &[UploadCmd], causes: &[u64; 4]) {
    if super::queue::stats_timing_on() {
        let bytes: u64 = cmds.iter().map(|c| c.image * u64::from(c.size[2].max(1))).sum();
        let (n, b) = if tried { (&UP_RE_N, &UP_RE_BYTES) } else { (&UP_FIRST_N, &UP_FIRST_BYTES) };
        n.fetch_add(1, Ordering::Relaxed);
        b.fetch_add(bytes, Ordering::Relaxed);
        if tried {
            for (cause, &bytes) in UP_RE_CAUSE.iter().zip(causes) {
                if bytes != 0 {
                    cause[0].fetch_add(1, Ordering::Relaxed);
                    cause[1].fetch_add(bytes, Ordering::Relaxed);
                }
            }
        }
    }
}

pub(crate) fn take_upload_stats(frames: f64) -> String {
    let f = frames.max(1.0);
    // mac: the counters only grow (the long-frame line reads them too): the
    // window's part is what they added since the last call.
    static WINDOW: [AtomicU64; 12] = [const { AtomicU64::new(0) }; 12];
    let win = |c: &AtomicU64, i: usize| {
        let v = c.load(Ordering::Relaxed);
        v.wrapping_sub(WINDOW[i].swap(v, Ordering::Relaxed))
    };
    let scan = win(&UP_SCAN_NS, 0) as f64 / 1e6 / f;
    let detach = win(&UP_DETACH_NS, 1) as f64 / 1e6 / f;
    let detach_n = win(&UP_DETACH_N, 2) as f64 / f;
    let track = win(&UP_TRACK_NS, 3) as f64 / 1e6 / f;
    let track_n = win(&UP_TRACK_N, 4) as f64 / f;
    let take = win(&UP_TAKE_NS, 5) as f64 / 1e6 / f;
    let detile = win(&UP_DETILE_NS, 6) as f64 / 1e6 / f;
    let work_n = win(&UP_WORK_N, 7) as f64 / f;
    let false_n = win(&UP_FALSE_DIRTY_N, 8) as f64 / f;
    let untrk_n = win(&UP_UNTRACKED_N, 9) as f64 / f;
    let cmds = win(&UP_CMDS_N, 10) as f64 / f;
    let kib = win(&UP_BYTES_N, 11) as f64 / 1024.0 / f;
    // mac: the churn fields, totals of the window (not per frame).
    static CHURN: [AtomicU64; crate::diag_time::UPLOAD_CHURN] = [const { AtomicU64::new(0) }; crate::diag_time::UPLOAD_CHURN];
    let now = churn_sums();
    let churn = crate::diag_time::churn_text(
        &std::array::from_fn(|i| now[i].wrapping_sub(CHURN[i].swap(now[i], Ordering::Relaxed))),
        crate::diag_ds::probes_on(),
    );
    format!(
        "scan={scan:.2}ms detach={detach:.2}ms({detach_n:.1}) track={track:.2}ms({track_n:.1}) take={take:.2}ms detile={detile:.2}ms work={work_n:.1}(false={false_n:.1} untrk={untrk_n:.1}) cmds={cmds:.1}({kib:.0}KiB) {churn}"
    )
}

/// Records into `stream` the uploads viewed textures need in frame `frame`:
/// every currently-bound texture never tried, every one the write watch saw
/// written, and of the rest (untracked memory) the next [`CHECKS_PER_FRAME`]
/// in turn whose checksum changed; the staging memory to keep until the GPU
/// has run it.
/// Phase 1 (single-threaded): attach trackers and take dirty pages in one
/// batched `Tracked::take_many` hold so hundreds of dirty
/// textures sharing pages do not contend on `GUARDS` one by one.
fn take_dirty_batch(frame: u64, todo: Vec<Arc<MetalTexture>>, timed: bool, record_stats: bool) -> Vec<DirtyWork> {
    // mac: the pass's steps as timer slots (`q.execute.upload.*`).
    use crate::diag_time::{self as dt, Slot};
    if super::queue::stats_timing_on() {
        UP_VISIT_N.fetch_add(todo.len() as u64, Ordering::Relaxed);
    }
    let mut work: Vec<DirtyWork> = Vec::with_capacity(todo.len());
    if todo.len() >= 2 {
        struct PendingTracked {
            tex: Arc<MetalTexture>,
            memory: usize,
            len: usize,
            tried: bool,
            mip_needed: bool,
        }
        let mut pending: Vec<PendingTracked> = Vec::with_capacity(todo.len());
        let t_trk = (timed && record_stats).then(std::time::Instant::now);
        let track = dt::scope(Slot::QExecuteUploadTrack);
        // Filter eligible textures and batch-attach write-watch trackers for all
        // newly-seen ones (`tracked_state == 0`) in one `GUARDS.write()` hold.
        // mac: the last field: the level the texture's tracker is
        // made for and its bytes `[lo, hi)` (`(0, 0, len)` for one that does
        // not follow its latest view); `retired`: trackers made for another
        // level, dropped after the new ones are made.
        type Eligible = (Arc<MetalTexture>, usize, usize, bool, bool, (u8, usize, usize));
        let mut eligible: Vec<Eligible> = Vec::with_capacity(todo.len());
        let mut retired: Vec<crate::watch::Tracked> = Vec::new();
        let mut need_track_idx: Vec<usize> = Vec::new();
        // mac: the never-uploaded ones: their number for the long-frame
        // counts and, with `MACBOX_DIAG_UPLOAD_PROBES` (asked once per pass;
        // nothing is gathered otherwise), their memory for the probes.
        let probes = crate::diag_ds::probes_on();
        let mut new = 0u64;
        let mut fresh: Vec<(usize, usize)> = Vec::new();
        for t in todo {
            // mac: `MetalTexture::owed` (a plain field read without it).
            if t.target || (t.gpu_written.load(Ordering::Relaxed) && !t.owed()) {
                continue;
            }
            let prev_frame = t.checked.swap(frame, Ordering::Relaxed);
            if prev_frame == frame {
                continue;
            }
            let Some(layout) = t.layout.as_ref() else { continue };
            let (memory, len) = (t.memory, layout.size as usize);
            if len == 0 {
                continue;
            }
            let slices = if layout.desc.dimension == gdk_formats::texture::Dimension::Tex3d { 1 } else { t.depth_or_layers };
            let mips = t.mips.min(layout.mips.len() as u32);
            if slices.saturating_mul(mips) == 0 {
                continue;
            }
            // mac: a texture owed its first upload is taken as never
            // uploaded (`MetalTexture::owed`; a plain field read without it).
            let tried = t.tried.load(Ordering::Relaxed) && !t.owed();
            let mip_needed = t.needs_mip_upload.swap(false, Ordering::AcqRel);
            if !tried {
                new += 1;
                if probes {
                    fresh.push((memory, len));
                }
            }
            // mac: `MACBOX_TEX_FOLLOW_MIN` (a plain field read without it).
            let watch = if t.follow {
                retired.extend(t.follow_retrack());
                let level = t.follow_level();
                let (lo, hi) = t.follow_range(level, len);
                (level, lo, hi)
            } else {
                (0, 0, len)
            };
            if t.tracked_state.load(Ordering::Acquire) == 0 {
                need_track_idx.push(eligible.len());
            }
            eligible.push((t, memory, len, tried, mip_needed, watch));
        }
        note_new(new);
        // Before any of them gets its tracker.
        if probes {
            probe_new(&fresh);
        }
        if need_track_idx.len() >= 2 {
            let _t = dt::scope(Slot::QExecuteUploadTrackAttach);
            let reqs: Vec<(usize, usize, bool)> = need_track_idx
                .iter()
                .map(|&idx| {
                    let (_, lo, hi) = eligible[idx].5;
                    (eligible[idx].1 + lo, hi - lo, true)
                })
                .collect();
            let made_list = crate::watch::track_many(&reqs);
            let mut surplus: Vec<crate::watch::Tracked> = Vec::new();
            let mut attached = 0u64;
            for (idx, made) in need_track_idx.into_iter().zip(made_list) {
                let (ref t, memory, len, _, _, (level, lo, hi)) = eligible[idx];
                let (memory, end) = (memory + lo, memory + hi);
                let made = match made {
                    Some(tr) if tr.untracked(memory, end).is_empty() => Some(tr),
                    Some(tr) => {
                        surplus.push(tr);
                        None
                    }
                    None => None,
                };
                let mut g = t.tracked.lock().unwrap_or_else(|e| e.into_inner());
                if t.tracked_state.load(Ordering::Relaxed) != 0 {
                    drop(g);
                    if let Some(tr) = made {
                        surplus.push(tr);
                    }
                    continue;
                }
                match made {
                    Some(tr) => {
                        t.tracked_bit.store(tr.bit().unwrap_or(u32::MAX), Ordering::Relaxed);
                        *g = Some(tr);
                        t.tracked_state.store(1, Ordering::Release);
                        if t.follow {
                            t.follow_installed(level, len, hi - lo);
                        }
                        attached += 1;
                    }
                    None => {
                        t.tracked_bit.store(u32::MAX, Ordering::Relaxed);
                        t.tracked_state.store(2, Ordering::Release);
                    }
                }
            }
            if !surplus.is_empty() {
                crate::watch::Tracked::drop_many(surplus);
            }
            if timed && record_stats && attached > 0 {
                UP_TRACK_N.fetch_add(attached, Ordering::Relaxed);
            }
        }
        for (t, memory, len, tried, mip_needed, (_, lo, hi)) in eligible {
            let was_unattached = t.tracked_state.load(Ordering::Relaxed) == 0;
            if t.ensure_tracked() {
                if timed && record_stats && was_unattached {
                    UP_TRACK_N.fetch_add(1, Ordering::Relaxed);
                }
                if t.uploading.swap(true, Ordering::Acquire) {
                    if mip_needed {
                        t.needs_mip_upload.store(true, Ordering::Release);
                    }
                    continue;
                }
                pending.push(PendingTracked { tex: t, memory, len, tried, mip_needed });
            } else {
                let at = dt::now();
                // mac: a following texture's checksum covers only its watched levels.
                let sum = sampled_sum(memory + lo, hi - lo);
                dt::since(Slot::QExecuteUploadTrackSum, at);
                if tried && !mip_needed && t.sum.load(Ordering::Relaxed) == sum {
                    continue;
                }
                if t.uploading.swap(true, Ordering::Acquire) {
                    if mip_needed {
                        t.needs_mip_upload.store(true, Ordering::Release);
                    }
                    continue;
                }
                work.push(DirtyWork { tex: t, tracked: false, tried, copy: Vec::new(), zero: Vec::new(), sum });
            }
        }
        if !retired.is_empty() {
            crate::watch::Tracked::drop_many(retired);
        }
        drop(track);
        if let Some(t0) = t_trk {
            UP_TRACK_NS.fetch_add(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
        let t_take = (timed && record_stats).then(std::time::Instant::now);
        let _take = dt::scope(Slot::QExecuteUploadTake);
        if !pending.is_empty() {
            let mut active: Vec<(usize, std::sync::MutexGuard<'_, Option<crate::watch::Tracked>>)> =
                Vec::with_capacity(pending.len());
            for (idx, item) in pending.iter().enumerate() {
                let g = item.tex.tracked.lock().unwrap_or_else(|e| e.into_inner());
                let keep = match g.as_ref() {
                    Some(tr) => !(item.tried && !item.mip_needed && tr.clean()),
                    None => false,
                };
                if keep {
                    active.push((idx, g));
                } else {
                    drop(g);
                    item.tex.uploading.store(false, Ordering::Release);
                }
            }
            let taken = if !active.is_empty() {
                let reqs: Vec<(&crate::watch::Tracked, usize, usize)> = active
                    .iter()
                    .map(|(idx, g)| {
                        let item = &pending[*idx];
                        (g.as_ref().unwrap(), item.memory, item.memory + item.len)
                    })
                    .collect();
                crate::watch::Tracked::take_many(&reqs)
            } else {
                Vec::new()
            };
            let active_indices: Vec<usize> = active.into_iter().map(|(idx, _)| idx).collect();
            let mut slots: Vec<Option<PendingTracked>> = pending.into_iter().map(Some).collect();
            for (idx, (copy, zero)) in active_indices.into_iter().zip(taken) {
                let item = slots[idx].take().unwrap();
                if item.tried && !item.mip_needed && copy.is_empty() && zero.is_empty() {
                    item.tex.uploading.store(false, Ordering::Release);
                    continue;
                }
                work.push(DirtyWork { tex: item.tex, tracked: true, tried: item.tried, copy, zero, sum: 0 });
            }
        }
        if let Some(t0) = t_take {
            UP_TAKE_NS.fetch_add(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
    } else {
        let t_take = (timed && record_stats).then(std::time::Instant::now);
        let _take = dt::scope(Slot::QExecuteUploadTake);
        for t in todo {
            if let Some(dw) = t.take_dirty(frame) {
                work.push(dw);
            }
        }
        if let Some(t0) = t_take {
            UP_TAKE_NS.fetch_add(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
    }
    work
}

/// Copies bound again mid-frame while their memory may have changed since
/// their upload, since the last [`take_stale_binds`].
static STALE_BINDS: AtomicU64 = AtomicU64::new(0);

pub(crate) fn take_stale_binds() -> u64 {
    STALE_BINDS.swap(0, Ordering::Relaxed)
}

/// Uploads what changed of the CPU-fed textures mid-frame `sync_heaps` bound
/// and queued ([`add_slot`]).
pub(crate) fn refresh_untried(frame: u64, stream: &mut Stream) -> Vec<Staging> {
    if !HAS_UNTRIED.swap(false, Ordering::AcqRel) {
        return Vec::new();
    }
    let todo: Vec<Arc<MetalTexture>> = {
        let mut q = UNTRIED.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *q)
    };
    // mac: a texture owed its first upload is taken though GPU-written
    // (`MetalTexture::owed`; a plain field read for one that does not follow).
    let mut filtered: Vec<Arc<MetalTexture>> =
        todo.into_iter().filter(|t| !t.gpu_written.load(Ordering::Relaxed) || t.owed()).collect();
    // mac: `MACBOX_TEX_SKIP_UNNAMED` (one relaxed load without it).
    skip_unnamed(&mut filtered);
    let stale = filtered
        .iter()
        .filter(|t| t.tried.load(Ordering::Relaxed) && !t.needs_mip_upload.load(Ordering::Acquire))
        .count();
    STALE_BINDS.fetch_add(stale as u64, Ordering::Relaxed);
    if filtered.is_empty() {
        return Vec::new();
    }
    let work = take_dirty_batch(frame, filtered, false, false);
    if work.is_empty() {
        return Vec::new();
    }
    // mac: timed as the full refresh's phases are.
    use crate::diag_time::{self as dt, Slot};
    let _detile = dt::scope(Slot::QExecuteUploadDetile);
    if work.len() >= 2 {
        let workers = work.len().min(rayon::current_num_threads().clamp(2, 8));
        let mut buckets: Vec<Vec<&DirtyWork>> = (0..workers).map(|_| Vec::new()).collect();
        for (i, dw) in work.iter().enumerate() {
            buckets[i % workers].push(dw);
        }
        let results: Vec<(Vec<UploadCmd>, Option<Staging>)> = buckets
            .into_par_iter()
            .map(|slice| {
                let mut cmds = Vec::new();
                let mut batch = StagingBatch::default();
                crate::watch::with_metal_physical_guard(|phys_map| {
                    for dw in slice {
                        dw.tex.detile_dirty_with_map(dw, &mut cmds, &mut batch, Some(phys_map));
                    }
                });
                (cmds, batch.finish())
            })
            .collect();
        let mut stagings = Vec::new();
        let _record = dt::scope(Slot::QExecuteUploadRecord);
        for (cmds, staging) in results {
            for c in cmds {
                stream.upload(c.buf, c.offset, c.row, c.image, c.tex, c.mip, c.slice, c.origin, c.size);
            }
            if let Some(s) = staging {
                stagings.push(s);
            }
        }
        stagings
    } else {
        let mut cmds = Vec::new();
        let mut batch = StagingBatch::default();
        for dw in &work {
            dw.tex.detile_dirty(dw, &mut cmds, &mut batch);
        }
        let _record = dt::scope(Slot::QExecuteUploadRecord);
        for c in cmds {
            stream.upload(c.buf, c.offset, c.row, c.image, c.tex, c.mip, c.slice, c.origin, c.size);
        }
        batch.finish().into_iter().collect()
    }
}

pub(crate) fn refresh_viewed(frame: u64, stream: &mut Stream) -> Vec<Staging> {
    // mac: the pass's steps as timer slots (`q.execute.upload.*`), beside
    // the 5-second sums.
    use crate::diag_time::{self as dt, Slot};
    let timed = super::queue::stats_timing_on();
    // Drain newly-bound / mip-upgraded textures directly into `out` so fast
    // read-only `VIEWED` scans never miss an `UNTRIED` / `needs_mip_upload` update.
    let mut initial_untried: Vec<Arc<MetalTexture>> = if HAS_UNTRIED.swap(false, Ordering::AcqRel) {
        let mut q = UNTRIED.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *q)
    } else {
        Vec::new()
    };
    // mac: `MACBOX_TEX_FOLLOW_MIN`'s work for this frame (one relaxed
    // load without the switch): narrowings now due join the pass, and after
    // a tracker was replaced the scan reads tracker bits afresh, as the
    // sweep does.
    let follow_flags = crate::follow_mip::take_flags();
    if follow_flags & crate::follow_mip::NARROW != 0 {
        narrow_due(frame, &mut initial_untried);
    }
    let t_scan = timed.then(std::time::Instant::now);
    let scan = dt::scope(Slot::QExecuteUploadScan);
    // mac: after a following texture's tracker was replaced
    // (`MACBOX_TEX_FOLLOW_MIN`), the next scan reads its tracker bit afresh,
    // as the sweep does (one relaxed load without the switch).
    let sweep_dead = frame.is_multiple_of(8) || follow_flags & crate::follow_mip::RETRACKED != 0;
    let (mut todo, to_detach): (Vec<Arc<MetalTexture>>, Vec<Arc<MetalTexture>>) = if sweep_dead {
        let mut viewed = VIEWED.write().unwrap_or_else(|e| e.into_inner());
        if viewed.is_empty() && initial_untried.is_empty() {
            return Vec::new();
        }
        let mut out = std::mem::take(&mut initial_untried);
        let mut detach = Vec::new();
        let mut untracked_indices = Vec::new();
        // Keep trackers attached briefly after `live_slots` hits 0 so textures
        // cycling in and out of the descriptor heap across adjacent frames do
        // not thrash `VirtualProtect` syscalls and `VIEWED.write` locks.
        const DETACH_AGE: u64 = 30;
        let mut i = 0usize;
        while i < viewed.len() {
            let gpu_w = viewed[i].tex.gpu_written.load(Ordering::Relaxed);
            let live = viewed[i].tex.live_slots.load(Ordering::Relaxed);
            let dead = gpu_w
                || (live == 0 && frame.saturating_sub(viewed[i].tex.last_used.load(Ordering::Relaxed)) >= DETACH_AGE);
            if dead {
                let entry = viewed.swap_remove(i);
                let t = entry.tex;
                t.listed.store(false, Ordering::Release);
                // Re-check in case `add_slot` raced before `listed` cleared.
                if t.live_slots.load(Ordering::Acquire) > 0 && !t.gpu_written.load(Ordering::Relaxed) {
                    if !t.listed.swap(true, Ordering::AcqRel) {
                        viewed.push(ViewedEntry { tex: t, bit: AtomicU32::new(u32::MAX) });
                    }
                } else if t.tracked_state.load(Ordering::Relaxed) == 1 {
                    detach.push(t);
                }
                continue;
            }
            // mac: a following texture's cached bit may name a
            // tracker since replaced: taken afresh (none until it is
            // uploaded, so the next scans ask the texture).
            if viewed[i].tex.follow {
                let t = &viewed[i].tex;
                let bit = t.tracked_bit.load(Ordering::Relaxed);
                let tried = t.tried.load(Ordering::Relaxed) && !t.needs_mip_upload.load(Ordering::Acquire);
                viewed[i].bit.store(if tried { bit } else { u32::MAX }, Ordering::Relaxed);
            }
            if live == 0 {
                i += 1;
                continue;
            }
            let e = &viewed[i];
            let t = &e.tex;
            let tried = t.tried.load(Ordering::Relaxed) && !t.needs_mip_upload.load(Ordering::Acquire);
            match t.tracked_state.load(Ordering::Relaxed) {
                0 => out.push(t.clone()),
                1 => {
                    let bit = t.tracked_bit.load(Ordering::Relaxed);
                    if tried && bit != u32::MAX && e.bit.load(Ordering::Relaxed) != bit {
                        e.bit.store(bit, Ordering::Relaxed);
                    }
                    let clean = bit != u32::MAX && crate::watch::clean_bit(Some(bit));
                    if !tried || !clean {
                        out.push(t.clone());
                    }
                }
                _ => {
                    if !tried {
                        out.push(t.clone());
                    } else {
                        untracked_indices.push(i);
                    }
                }
            }
            i += 1;
        }
        if !untracked_indices.is_empty() {
            let start = NEXT_CHECK.fetch_add(CHECKS_PER_FRAME as u64, Ordering::Relaxed) as usize;
            let n = CHECKS_PER_FRAME.min(untracked_indices.len());
            if timed {
                UP_UNTRACKED_N.fetch_add(n as u64, Ordering::Relaxed);
            }
            for k in 0..n {
                out.push(viewed[untracked_indices[(start + k) % untracked_indices.len()]].tex.clone());
            }
        }
        (out, detach)
    } else {
        let viewed = VIEWED.read().unwrap_or_else(|e| e.into_inner());
        if viewed.is_empty() && initial_untried.is_empty() {
            return Vec::new();
        }
        let mut out = std::mem::take(&mut initial_untried);
        let mut untracked_indices = Vec::new();
        for (i, e) in viewed.iter().enumerate() {
            let b = e.bit.load(Ordering::Relaxed);
            if b != u32::MAX {
                if crate::watch::clean_bit(Some(b)) {
                    continue;
                }
                let t = &e.tex;
                if t.live_slots.load(Ordering::Relaxed) > 0 && !t.gpu_written.load(Ordering::Relaxed) {
                    out.push(t.clone());
                }
                continue;
            }
            let t = &e.tex;
            if t.live_slots.load(Ordering::Relaxed) == 0 || t.gpu_written.load(Ordering::Relaxed) {
                continue;
            }
            let tried = t.tried.load(Ordering::Relaxed) && !t.needs_mip_upload.load(Ordering::Acquire);
            match t.tracked_state.load(Ordering::Relaxed) {
                0 => out.push(t.clone()),
                1 => {
                    let bit = t.tracked_bit.load(Ordering::Relaxed);
                    if tried && bit != u32::MAX {
                        e.bit.store(bit, Ordering::Relaxed);
                    }
                    let clean = bit != u32::MAX && crate::watch::clean_bit(Some(bit));
                    if !tried || !clean {
                        out.push(t.clone());
                    }
                }
                _ => {
                    if !tried {
                        out.push(t.clone());
                    } else {
                        untracked_indices.push(i);
                    }
                }
            }
        }
        if !untracked_indices.is_empty() {
            let start = NEXT_CHECK.fetch_add(CHECKS_PER_FRAME as u64, Ordering::Relaxed) as usize;
            let n = CHECKS_PER_FRAME.min(untracked_indices.len());
            if timed {
                UP_UNTRACKED_N.fetch_add(n as u64, Ordering::Relaxed);
            }
            for k in 0..n {
                out.push(viewed[untracked_indices[(start + k) % untracked_indices.len()]].tex.clone());
            }
        }
        (out, Vec::new())
    };
    // mac: `MACBOX_TEX_SKIP_UNNAMED` (one relaxed load without it),
    // over everything this pass takes: the queue (`initial_untried`, with
    // the narrowings due) and what the VIEWED sweep or scan added (which
    // already pass over entries no live slot names, so from those only a
    // slot cleared since the scan read it is left out).
    skip_unnamed(&mut todo);
    drop(scan);
    if let Some(t0) = t_scan {
        UP_SCAN_NS.fetch_add(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
    }
    // Drop write-watch trackers for textures no longer viewed or now GPU-written
    // in one batched `GUARDS` hold outside all descriptor/VIEWED locks.
    if !to_detach.is_empty() {
        if timed {
            UP_DETACH_N.fetch_add(to_detach.len() as u64, Ordering::Relaxed);
        }
        let t_det = timed.then(std::time::Instant::now);
        let _t = dt::probed(Slot::QExecuteUploadDetach);
        let trackers: Vec<crate::watch::Tracked> = to_detach.iter().filter_map(|t| t.take_tracked()).collect();
        crate::watch::Tracked::drop_many(trackers);
        if let Some(t0) = t_det {
            UP_DETACH_NS.fetch_add(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
    }
    for t in &todo {
        t.checked.store(u64::MAX, Ordering::Relaxed);
    }
    let work = take_dirty_batch(frame, todo, timed, true);
    if timed && !work.is_empty() {
        UP_WORK_N.fetch_add(work.len() as u64, Ordering::Relaxed);
    }
    // Phase 2 (parallel): read memory, hash/detile dirty subresources/rows with
    // zero `watch` locks held.
    let t_detile = timed.then(std::time::Instant::now);
    let _detile = dt::scope(Slot::QExecuteUploadDetile);
    let out = if work.is_empty() {
        Vec::new()
    } else if work.len() >= 2 {
        let workers = work.len().min(rayon::current_num_threads().clamp(2, 8));
        // LPT greedy bin-packing by estimated dirty bytes so large new streams
        // and multi-page updates balance evenly across workers (instead of
        // letting large false-dirty textures skew bucket loads).
        let mut order: Vec<(usize, u64)> = work
            .iter()
            .enumerate()
            .map(|(i, dw)| {
                let w = if dw.tried && dw.tracked {
                    dw.copy
                        .iter()
                        .map(|&(a, b)| b.saturating_sub(a) as u64)
                        .sum::<u64>()
                        .max(4096)
                } else {
                    dw.tex.est_bytes.max(4096)
                };
                (i, w)
            })
            .collect();
        order.sort_unstable_by(|a, b| b.1.cmp(&a.1));
        let mut buckets: Vec<Vec<&DirtyWork>> = (0..workers).map(|_| Vec::new()).collect();
        let mut loads = vec![0u64; workers];
        for (idx, weight) in order {
            let best = loads
                .iter()
                .enumerate()
                .min_by_key(|&(_, &l)| l)
                .map_or(0, |(b, _)| b);
            buckets[best].push(&work[idx]);
            loads[best] = loads[best].saturating_add(weight);
        }
        let results: Vec<(Vec<UploadCmd>, Option<Staging>, u64)> = buckets
            .into_par_iter()
            .map(|slice| {
                let mut cmds = Vec::new();
                let mut batch = StagingBatch::default();
                let mut false_dirty = 0u64;
                crate::watch::with_metal_physical_guard(|phys_map| {
                    for dw in slice {
                        let before = cmds.len();
                        dw.tex.detile_dirty_with_map(dw, &mut cmds, &mut batch, Some(phys_map));
                        if cmds.len() == before {
                            false_dirty += 1;
                        }
                    }
                });
                (cmds, batch.finish(), false_dirty)
            })
            .collect();
        let mut stagings = Vec::new();
        let _record = dt::scope(Slot::QExecuteUploadRecord);
        for (cmds, staging, false_dirty) in results {
            if timed {
                UP_FALSE_DIRTY_N.fetch_add(false_dirty, Ordering::Relaxed);
                UP_CMDS_N.fetch_add(cmds.len() as u64, Ordering::Relaxed);
                let b: u64 = cmds.iter().map(|c| c.image * u64::from(c.size[2].max(1))).sum();
                UP_BYTES_N.fetch_add(b, Ordering::Relaxed);
            }
            for c in cmds {
                stream.upload(c.buf, c.offset, c.row, c.image, c.tex, c.mip, c.slice, c.origin, c.size);
            }
            if let Some(s) = staging {
                stagings.push(s);
            }
        }
        stagings
    } else {
        let mut cmds = Vec::new();
        let mut batch = StagingBatch::default();
        let mut false_dirty = 0u64;
        for dw in &work {
            let before = cmds.len();
            dw.tex.detile_dirty(dw, &mut cmds, &mut batch);
            if cmds.len() == before {
                false_dirty += 1;
            }
        }
        if timed {
            UP_FALSE_DIRTY_N.fetch_add(false_dirty, Ordering::Relaxed);
            UP_CMDS_N.fetch_add(cmds.len() as u64, Ordering::Relaxed);
            let b: u64 = cmds.iter().map(|c| c.image * u64::from(c.size[2].max(1))).sum();
            UP_BYTES_N.fetch_add(b, Ordering::Relaxed);
        }
        let _record = dt::scope(Slot::QExecuteUploadRecord);
        for c in cmds {
            stream.upload(c.buf, c.offset, c.row, c.image, c.tex, c.mip, c.slice, c.origin, c.size);
        }
        batch.finish().into_iter().collect()
    };
    if let Some(t0) = t_detile {
        UP_DETILE_NS.fetch_add(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
    }
    out
}

#[cfg(test)]
static TEST_UPLOADS: AtomicU64 = AtomicU64::new(0);
#[cfg(test)]
static TEST_DETILE_FAILS: AtomicU64 = AtomicU64::new(0);

/// The Metal pixel format a texture of `desc` is made in: its host format's,
/// with a depth target's typeless family as Metal's depth format.
fn pixel(desc: &ResourceDesc) -> u64 {
    let host = crate::resource::pc_format(desc.format);
    if desc.flags & DEPTH_FLAG != 0 {
        return match host {
            39 | 40 | 41 => mtl::DEPTH32_FLOAT,
            53 | 55 | 56 => mtl::DEPTH16_UNORM,
            19..=22 | 44..=47 => mtl::DEPTH32_FLOAT_STENCIL8,
            f => format::pixel(f),
        };
    }
    format::pixel(host)
}

/// The Metal texture for title texture `resource`, made on first use.
pub(crate) fn texture(resource: This) -> Option<Arc<MetalTexture>> {
    let _t = crate::diag_time::scope(crate::diag_time::Slot::TexLookup);
    let (memory, desc) = crate::resource::texture_memory(resource)?;
    texture_of(memory as usize, &desc)
}

/// The Metal texture of title texture `resource` read in DXGI format
/// `dxgi`: its own where Metal views it so, else one of its memory in that
/// format (block formats of another class), made on first use.
pub(crate) fn texture_as(resource: This, dxgi: u32) -> Option<Arc<MetalTexture>> {
    let _t = crate::diag_time::scope(crate::diag_time::Slot::TexLookup);
    let (memory, mut desc) = crate::resource::texture_memory(resource)?;
    let own = texture_of(memory as usize, &desc)?;
    let wanted = format::pixel(crate::resource::pc_format(dxgi));
    if dxgi == 0 || wanted == mtl::INVALID || format::view_compatible(own.format, wanted) {
        return Some(own);
    }
    desc.format = dxgi;
    texture_of(memory as usize, &desc)
}

fn texture_of(memory: usize, desc: &ResourceDesc) -> Option<Arc<MetalTexture>> {
    let class = match pixel(desc) {
        f if format::compressed(f) => format::view_class(f),
        _ => 0,
    };
    let key = (crate::resource::memory_key(memory as u64, desc)?, class);
    let needed = usage_for(desc);
    let shard = texture_shard(memory);
    // Read-only fast path: parallel heap-sync threads avoid serializing on TEXTURES.
    {
        let map = shard.read().unwrap_or_else(|e| e.into_inner());
        if let Some(t) = map.as_ref().and_then(|m| m.get(&key))
            && needed & !t.usage == 0
        {
            if desc.flags & (RENDER_TARGET | DEPTH_FLAG | UNORDERED) != 0 {
                found_skipped(t, crate::follow_mip::Found::Alias);
                t.gpu_written.store(true, Ordering::Relaxed);
            }
            let f = crate::frame::current();
            if t.last_used.load(Ordering::Relaxed) != f {
                t.last_used.store(f, Ordering::Relaxed);
            }
            return Some(t.clone());
        }
    }
    let mut map = crate::diag_time::write(shard, crate::diag_time::Slot::LockTexShardW);
    let map = map.get_or_insert_with(HashMap::new);
    let mut more = 0;
    if let Some(t) = map.get(&key) {
        // Resources at the same memory share its texture, but Metal fixes
        // a texture's usage when it is made: a resource rendering into it
        // or writing it in shaders where an earlier one did not needs one
        // made with that usage too (rendering into one without faulted the
        // GPU). Its contents are the title's to set first, as for any
        // resource placed over others' memory.
        if needed & !t.usage == 0 {
            if desc.flags & (RENDER_TARGET | DEPTH_FLAG | UNORDERED) != 0 {
                found_skipped(t, crate::follow_mip::Found::Alias);
                t.gpu_written.store(true, Ordering::Relaxed);
            }
            let f = crate::frame::current();
            if t.last_used.load(Ordering::Relaxed) != f {
                t.last_used.store(f, Ordering::Relaxed);
            }
            return Some(t.clone());
        }
        more = t.usage;
    }
    let mut made = make(memory, desc, more)?;
    // mac: `again=`'s class of a new uploadable texture (not one remade for
    // more usage), with `MACBOX_DIAG_UPLOAD_PROBES` (one relaxed load without).
    if more == 0 && !made.target && crate::diag_ds::probes_on() {
        probe_made(&key, &mut made);
    }
    let t = Arc::new(made);
    let inserted_new = map.insert(key, t.clone());
    if let Some(old) = inserted_new {
        old.evicted.store(true, Ordering::Release);
        static LOG_REMAKE: AtomicU64 = AtomicU64::new(0);
        if LOG_REMAKE.fetch_add(1, Ordering::Relaxed) < 5 {
            tracing::warn!(
                memory = format_args!("{memory:#x}"),
                old_format = old.format,
                new_format = t.format,
                w = t.width,
                h = t.height,
                d = t.depth_or_layers,
                old_samples = old.samples,
                new_samples = t.samples,
                old_usage = old.usage,
                new_usage = t.usage,
                flags = desc.flags,
                "metal: texture remade"
            );
        }
        // Target heap slots do not hold `Arc<MetalTexture>`, so keep remade
        // targets alive; non-target textures are already pinned per slot in
        // `MetalHeap::slot_locks` and can be dropped safely.
        if old.target {
            REMADE.lock().unwrap_or_else(|e| e.into_inner()).push(old);
        }
    } else if !t.target {
        // mac: a key `evict_unused` dropped lately, made again (`remade=`).
        if crate::diag_time::on() {
            let mut recent = RECENT_EVICTED.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((at, gw)) = recent.as_mut().and_then(|m| m.remove(&key))
                && crate::frame::current().saturating_sub(at) <= crate::diag_time::REMADE_WITHIN
            {
                super::memory::note_remade(gw);
            }
        }
        let mut by = BY_MEMORY.lock().unwrap_or_else(|e| e.into_inner());
        by.get_or_insert_with(HashMap::new).entry(memory).or_default().push(key);
    }
    Some(t)
}

/// Textures replaced by one with more usage (heap slots may still name them).
static REMADE: Mutex<Vec<Arc<MetalTexture>>> = Mutex::new(Vec::new());

/// mac (`crate::diag_acct`): textures in the map (each shard's read
/// lock in turn) and replaced textures kept in [`REMADE`].
pub(crate) fn acct_counts() -> (usize, usize) {
    let textures = TEXTURES
        .iter()
        .map(|s| s.read().unwrap_or_else(|e| e.into_inner()).as_ref().map_or(0, |m| m.len()))
        .sum();
    (textures, REMADE.lock().unwrap_or_else(|e| e.into_inner()).len())
}

/// `MTLTextureUsage` for a resource: shader read and pixel-format views,
/// render target for render targets and depth, shader write for unordered
/// access.
fn usage_for(desc: &ResourceDesc) -> u64 {
    let raw = pixel(desc);
    let writable = format::shader_writable(raw) || (raw == mtl::RGB9E5_FLOAT && desc.sample_count.max(1) == 1);
    1 | 0x10
        | if desc.flags & (RENDER_TARGET | DEPTH_FLAG) != 0 { 4 } else { 0 }
        | if desc.flags & UNORDERED != 0 && writable { 2 } else { 0 }
}

/// A texture for `desc` at `memory`, with `more` usage than it needs.
fn make(memory: usize, desc: &ResourceDesc, more: u64) -> Option<MetalTexture> {
    let _t = crate::diag_time::scope(crate::diag_time::Slot::TexMake);
    let m = super::metal()?;
    let raw_format = pixel(desc);
    if raw_format == mtl::INVALID {
        return None;
    }
    let samples = desc.sample_count.max(1);
    // Apple GPUs do not allow `MTLTextureUsageShaderWrite` on RGB9E5Float,
    // so titles alias RGB9E5 textures as R32_UINT UAVs. Allocate single-sample
    // RGB9E5 textures as R32_UINT upfront so UAVs work without remaking the
    // backing texture; SRVs view them as RGB9E5Float.
    let format = if raw_format == mtl::RGB9E5_FLOAT && samples == 1 { mtl::R32_UINT } else { raw_format };
    let layers = if desc.dimension == TEXTURE_3D { 1 } else { u32::from(desc.depth_or_array_size).max(1) };
    // Apple's Metal Shader Converter lowers DXIL Texture1D / Texture1DArray to
    // texture2d / texture2d_array (matching D3DMetal), and Apple GPUs silently
    // return zeros when reading MTLTextureType1D / 1DArray through a 2D view.
    // Back 1D textures with 2D / 2DArray of height 1 (which also supports mips
    // > 1 and shader writes).
    let kind = match desc.dimension {
        TEXTURE_1D if layers > 1 => kind::TWO_ARRAY,
        TEXTURE_1D => kind::TWO,
        TEXTURE_2D if samples > 1 && layers > 1 => kind::TWO_MULTISAMPLE_ARRAY,
        TEXTURE_2D if samples > 1 => kind::TWO_MULTISAMPLE,
        TEXTURE_2D if layers > 1 => kind::TWO_ARRAY,
        TEXTURE_2D => kind::TWO,
        TEXTURE_3D => kind::THREE,
        _ => return None,
    };
    // Shader read, pixel-format views; render target; shader write.
    // Give single-sample render/UAV/RGB9E5 textures `MTLTextureUsageShaderWrite`
    // upfront so aliased UAVs never force a remake, while leaving depth/stencil
    // and read-only sampled textures without ShaderWrite so Apple Silicon keeps
    // lossless compression (and never requests invalid depth ShaderWrite).
    // With `MACBOX_METAL_RT_COMPRESS=1`, omit speculative ShaderWrite on pure
    // render targets (keeping it for UNORDERED and RGB9E5) so Apple7-9 GPUs
    // retain lossless TBDR render-target compression.
    let rt_compress = {
        static ON: OnceLock<bool> = OnceLock::new();
        *ON.get_or_init(|| std::env::var("MACBOX_METAL_RT_COMPRESS").ok().as_deref() == Some("1"))
    };
    let target = desc.flags & (RENDER_TARGET | DEPTH_FLAG | UNORDERED) != 0 || more & 4 != 0;
    let upfront_write = if samples == 1
        && ((!rt_compress && target) || desc.flags & UNORDERED != 0 || raw_format == mtl::RGB9E5_FLOAT)
        && format::shader_writable(format)
    {
        2
    } else {
        0
    };
    let mut usage = usage_for(desc) | more | upfront_write;
    if !format::shader_writable(format) {
        usage &= !2;
    }
    let layout = if target { None } else { crate::resource::texture_layout(desc).map(|t| t.planes[0].layout.clone()) };
    let mips = crate::resource::mip_count(desc);
    let depth = if desc.dimension == TEXTURE_3D { u32::from(desc.depth_or_array_size) } else { 1 };
    let slices = if desc.dimension == TEXTURE_3D { 1 } else { layers };
    let spans = layout.as_ref().map(|l| subresource_spans(l, slices, mips)).unwrap_or_default();
    let est_bytes = spans
        .iter()
        .map(|&(_, e)| e as u64)
        .max()
        .unwrap_or_else(|| {
            desc.width
                .saturating_mul(u64::from(desc.height.max(1)))
                .saturating_mul(u64::from(depth))
                .saturating_mul(u64::from(layers))
                .saturating_mul(u64::from(samples))
                .saturating_mul(4)
        })
        .max(4096);
    let made = m.texture(TextureArgs {
        kind,
        format,
        width: desc.width,
        height: u64::from(desc.height.max(1)),
        depth: u64::from(depth),
        layers: u64::from(layers),
        levels: u64::from(mips),
        samples: u64::from(samples),
        usage,
        // Private: the GPU's memory only; uploads come by blit.
        storage: 2,
        ..Default::default()
    })?;
    // mac: `MACBOX_TEX_FOLLOW_MIN` (one relaxed load); with it, why
    // a texture does not follow its latest view is counted.
    let follow = crate::follow_mip::on()
        && follow_of(target, mips, kind, &spans, usage).map_err(crate::follow_mip::left).is_ok();
    Some(MetalTexture {
        handle: made.handle,
        resource_id: made.resource_id,
        format,
        console_format: desc.format,
        kind,
        width: desc.width as u32,
        height: desc.height.max(1),
        depth_or_layers: if desc.dimension == TEXTURE_3D { depth } else { layers },
        mips,
        samples,
        target,
        gpu_written: AtomicBool::new(target),
        usage,
        memory,
        layout,
        spans,
        state: Mutex::new(RefreshState::default()),
        tracked: Mutex::new(None),
        tracked_state: AtomicU8::new(0),
        tracked_bit: AtomicU32::new(u32::MAX),
        tried: AtomicBool::new(false),
        min_viewed_mip: AtomicU8::new(u8::MAX),
        needs_mip_upload: AtomicBool::new(false),
        follow,
        latest: AtomicU8::new(crate::follow_mip::NONE),
        slot_levels: follow.then(|| Box::new([const { AtomicU32::new(0) }; crate::follow_mip::LEVELS])),
        rise_since: AtomicU64::new(0),
        unwatched: AtomicU64::new(0),
        held: AtomicU8::new(crate::follow_mip::NONE),
        watch_mip: AtomicU8::new(0),
        skip: AtomicU64::new(SKIP_NEVER),
        skip_bytes: AtomicU64::new(0),
        diag: OnceLock::new(),
        checked: AtomicU64::new(u64::MAX),
        sum: AtomicU64::new(0),
        uploading: AtomicBool::new(false),
        listed: AtomicBool::new(false),
        live_slots: AtomicUsize::new(0),
        last_used: AtomicU64::new(crate::frame::current()),
        est_bytes,
        views: RwLock::new(HashMap::new()),
        twin: OnceLock::new(),
        written: AtomicU64::new(u64::MAX),
        evicted: AtomicBool::new(false),
    })
}

impl MetalTexture {
    #[inline]
    pub(crate) fn is_evicted(&self) -> bool {
        self.evicted.load(Ordering::Acquire)
    }

    #[inline]
    pub(crate) fn touch(&self, frame: u64) {
        if self.last_used.load(Ordering::Relaxed) != frame {
            self.last_used.store(frame, Ordering::Relaxed);
        }
    }
}

/// Marks `t` as GPU-written when an unordered-access view is created for it.
pub(crate) fn note_unordered(t: &Arc<MetalTexture>) {
    found_skipped(t, crate::follow_mip::Found::Uav);
    follow_gpu_written(t);
    t.gpu_written.store(true, Ordering::Relaxed);
}

/// Marks `t` as GPU-written when a render pass targets it.
pub(crate) fn note_target(t: &Arc<MetalTexture>) {
    found_skipped(t, crate::follow_mip::Found::Target);
    follow_gpu_written(t);
    t.gpu_written.store(true, Ordering::Relaxed);
}

/// Standard pooled staging chunk size (8 MiB) and maximum chunks retained
/// in the free pool (128 MiB across parallel detile workers). Chunks are
/// suballocated from Metal's shared `buf_heaps` (`make_buffer`), avoiding
/// per-upload `VirtualAlloc` / `newBufferWithBytesNoCopy` / residency-set churn.
const CHUNK_BYTES: usize = 8 << 20;
const MAX_POOLED_CHUNKS: usize = 32;
/// [`stage`]'s chunks: late entries take a few KiB a submission, and an
/// 8 MiB chunk each emptied the pool into new shared heaps.
const SMALL_CHUNK_BYTES: usize = 64 << 10;
const MAX_POOLED_SMALL: usize = 256;

struct RawChunk {
    at: *mut u8,
    len: usize,
    handle: Handle,
    /// True if `at` came from `VirtualAlloc` (must be freed on drop); false
    /// when backed by `m.make_buffer` (owned by the Metal buffer).
    virtual_alloc: bool,
}

// SAFETY: plain memory of ours and a retained Metal buffer.
unsafe impl Send for RawChunk {}
// SAFETY: as above.
unsafe impl Sync for RawChunk {}

static FREE_CHUNKS: Mutex<Vec<RawChunk>> = Mutex::new(Vec::new());
static FREE_SMALL: Mutex<Vec<RawChunk>> = Mutex::new(Vec::new());

/// The free pool chunks of `len` bytes return to, and its size limit.
fn pool(len: usize) -> Option<(&'static Mutex<Vec<RawChunk>>, usize)> {
    match len {
        CHUNK_BYTES => Some((&FREE_CHUNKS, MAX_POOLED_CHUNKS)),
        SMALL_CHUNK_BYTES => Some((&FREE_SMALL, MAX_POOLED_SMALL)),
        _ => None,
    }
}

struct StagingChunk {
    raw: Option<RawChunk>,
}

impl StagingChunk {
    fn acquire(min_bytes: usize) -> Option<Self> {
        Self::sized(if min_bytes <= CHUNK_BYTES { CHUNK_BYTES } else { min_bytes.next_multiple_of(1 << 16) })
    }

    fn sized(size: usize) -> Option<Self> {
        if let Some((free, _)) = pool(size)
            && let Some(raw) = free.lock().unwrap_or_else(|e| e.into_inner()).pop()
        {
            return Some(Self { raw: Some(raw) });
        }
        let m = super::metal()?;
        if let Some(b) = m.new_buffer_unzeroed_for(size, crate::diag_acct::Purpose::Staging) {
            return Some(Self {
                raw: Some(RawChunk { at: b.cpu as *mut u8, len: size, handle: b.handle, virtual_alloc: false }),
            });
        }
        // SAFETY: fallback allocation of ours.
        let at = unsafe { VirtualAlloc(std::ptr::null(), size, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) }.cast::<u8>();
        if at.is_null() {
            return None;
        }
        let Some(w) = m.wrap(at, size) else {
            // SAFETY: ours, unused.
            unsafe { VirtualFree(at.cast(), 0, MEM_RELEASE) };
            return None;
        };
        Some(Self { raw: Some(RawChunk { at, len: size, handle: w.handle, virtual_alloc: true }) })
    }

    fn raw(&self) -> &RawChunk {
        self.raw.as_ref().expect("live staging chunk")
    }
}

impl Drop for StagingChunk {
    fn drop(&mut self) {
        let Some(raw) = self.raw.take() else { return };
        if let Some((free, max)) = pool(raw.len) {
            let mut pool = free.lock().unwrap_or_else(|e| e.into_inner());
            if pool.len() < max {
                pool.push(raw);
                return;
            }
        }
        if let Some(m) = super::metal() {
            m.release(raw.handle);
        }
        if raw.virtual_alloc {
            // SAFETY: ours, no longer read by the GPU.
            unsafe { VirtualFree(raw.at.cast(), 0, MEM_RELEASE) };
        }
    }
}

#[derive(Default)]
struct StagingBatch {
    done: Vec<StagingChunk>,
    current: Option<(StagingChunk, usize)>,
}

impl StagingBatch {
    fn alloc(&mut self, bytes: usize) -> Option<(Handle, u64, *mut u8, usize)> {
        let aligned = bytes.next_multiple_of(256).max(256);
        let need_new = match &self.current {
            Some((chunk, used)) => used.checked_add(aligned).is_none_or(|end| end > chunk.raw().len),
            None => true,
        };
        if need_new {
            if let Some((old, _)) = self.current.take() {
                self.done.push(old);
            }
            let chunk = StagingChunk::acquire(aligned)?;
            self.current = Some((chunk, 0));
        }
        let (chunk, used) = self.current.as_mut()?;
        let offset = *used;
        *used += aligned;
        let raw = chunk.raw();
        // SAFETY: `offset + bytes <= offset + aligned <= raw.len`.
        let ptr = unsafe { raw.at.add(offset) };
        Some((raw.handle, offset as u64, ptr, offset))
    }

    fn rewind(&mut self, prev_used: usize) {
        if let Some((_, used)) = self.current.as_mut() {
            *used = prev_used;
        }
    }

    fn finish(mut self) -> Option<Staging> {
        if let Some((chunk, used)) = self.current.take() {
            if used > 0 {
                self.done.push(chunk);
            }
        }
        (!self.done.is_empty()).then_some(Staging { _chunks: self.done, _late: None })
    }
}

/// Staging memory of ours holding detiled texels, wrapped for the GPU;
/// returned to the pool (or freed) when dropped, which must come after the
/// GPU copied from it.
pub(crate) struct Staging {
    _chunks: Vec<StagingChunk>,
    _late: Option<crate::descriptor::metal::Published>,
}

// SAFETY: plain memory of ours and retained Metal buffers.
unsafe impl Send for Staging {}
// SAFETY: as above.
unsafe impl Sync for Staging {}

/// `bytes` of staging memory for the GPU to read from.
pub(crate) fn stage(bytes: usize) -> Option<(Handle, *mut u8, Staging)> {
    let chunk = StagingChunk::sized(bytes.max(1).next_multiple_of(SMALL_CHUNK_BYTES))?;
    let raw = chunk.raw();
    Some((raw.handle, raw.at, Staging { _chunks: vec![chunk], _late: None }))
}

impl Staging {
    /// Keeps `late` until the GPU ran what reads this memory.
    pub(crate) fn keep(&mut self, late: crate::descriptor::metal::Published) {
        self._late = Some(late);
    }
}

thread_local! {
    /// Reusable tiled-read scratch buffer to avoid allocating/zeroing per texture.
    static TILED: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    /// L1-hot single-page scratch for re-upload dirty page hashing so false-dirty
    /// textures never allocate or grow `TILED`.
    static PAGE_SCRATCH: RefCell<Vec<u8>> = RefCell::new(vec![0u8; crate::watch::PAGE]);
}

/// Per subresource of `layout` (`mips` per array slice; 3D textures have 1
/// slice), the byte span `[from, to)` in tiled memory rounded out to tile
/// alignment.
fn subresource_spans(layout: &gdk_formats::texture::Layout, slices: u32, mips: u32) -> Vec<(usize, usize)> {
    use gdk_formats::texture::Dimension;
    let d = &layout.desc;
    let block = layout.alignment.max(256);
    let count = slices.saturating_mul(mips);
    (0..count)
        .map(|i| {
            let (slice, mip) = (i / mips, i % mips);
            let m = layout.mips.get(mip as usize)?;
            let (z0, z1) = if d.dimension == Dimension::Tex3d { (0, m.depth.max(1) - 1) } else { (slice, slice) };
            let first = layout.offset(mip, 0, 0, z0).ok()?;
            let last = layout.offset(mip, m.width.max(1) - 1, m.height.max(1) - 1, z1).ok()? + u64::from(d.element_bytes);
            let (from, to) = (first / block * block, last.div_ceil(block) * block);
            Some((from as usize, (to.min(layout.size)) as usize))
        })
        .collect::<Option<Vec<_>>>()
        .unwrap_or_default()
}

/// Fast content hash of a subresource's tiled bytes: `1` if every byte is 0,
/// else `(hash | 2)` (never 0 or 1).
fn hash_bytes(bytes: &[u8]) -> u64 {
    const PRIME: u64 = 0x0100_0000_01b3;
    let mut h0 = 0xcbf2_9ce4_8422_2325u64;
    let mut h1 = 0xaf63_dc4c_8601_ec8cu64;
    let mut h2 = 0x9e37_79b9_7f4a_7c15u64;
    let mut h3 = 0x517c_c1b7_2722_0a95u64;
    let mut nz = 0u64;
    let mut blocks = bytes.chunks_exact(32);
    for b in &mut blocks {
        let w0 = u64::from_le_bytes(b[0..8].try_into().unwrap());
        let w1 = u64::from_le_bytes(b[8..16].try_into().unwrap());
        let w2 = u64::from_le_bytes(b[16..24].try_into().unwrap());
        let w3 = u64::from_le_bytes(b[24..32].try_into().unwrap());
        nz |= w0 | w1 | w2 | w3;
        h0 = (h0 ^ w0).wrapping_mul(PRIME);
        h1 = (h1 ^ w1).wrapping_mul(PRIME);
        h2 = (h2 ^ w2).wrapping_mul(PRIME);
        h3 = (h3 ^ w3).wrapping_mul(PRIME);
    }
    let mut h = ((h0 ^ h1.rotate_left(17)).wrapping_mul(PRIME) ^ h2.rotate_left(31)).wrapping_mul(PRIME) ^ h3.rotate_left(47);
    let mut tail = blocks.remainder().chunks_exact(8);
    for c in &mut tail {
        let w = u64::from_le_bytes(c.try_into().unwrap());
        nz |= w;
        h = (h ^ w).wrapping_mul(PRIME);
    }
    for &b in tail.remainder() {
        nz |= u64::from(b);
        h = (h ^ u64::from(b)).wrapping_mul(PRIME);
    }
    if nz == 0 { 1 } else { h | 4 }
}

static VERIFY_FAST: AtomicBool = AtomicBool::new(false);
static ZERO_PAGE_HITS: AtomicU64 = AtomicU64::new(0);
static CLEAN_PLAN_SKIPS: AtomicU64 = AtomicU64::new(0);

/// Select the mode for the next frame and return the mode just completed.
/// Alternating 30-second A/B/B/A blocks compare one continuous camera view.
pub(crate) fn advance_verify_mode(now: std::time::Instant) -> bool {
    static MODE: OnceLock<(u8, std::time::Instant)> = OnceLock::new();
    let &(mode, start) = MODE.get_or_init(|| {
        let mode = match std::env::var("MACBOX_METAL_CLEAN_VERIFY").as_deref() {
            Ok("1") => 1,
            Ok("alternate") => 2,
            _ => 0,
        };
        (mode, now)
    });
    if mode == 0 {
        return false;
    }
    let next = mode == 1 || matches!(now.duration_since(start).as_secs() / 30 % 4, 1 | 2);
    VERIFY_FAST.swap(next, Ordering::Relaxed)
}

pub(crate) fn take_verify_hits() -> (u64, u64) {
    (ZERO_PAGE_HITS.swap(0, Ordering::Relaxed), CLEAN_PLAN_SKIPS.swap(0, Ordering::Relaxed))
}

#[inline]
fn verify_page_hash(bytes: &[u8], previous: u64, fast: bool, hits: &mut u64) -> u64 {
    static ZERO: [u8; crate::watch::PAGE] = [0; crate::watch::PAGE];
    if fast && previous == 1 && ZERO.get(..bytes.len()) == Some(bytes) {
        *hits += 1;
        return 1;
    }
    hash_bytes(bytes)
}

fn all_pages_unmapped(unmapped: &BTreeSet<usize>, a0: usize, b0: usize) -> bool {
    if a0 >= b0 {
        return true;
    }
    if unmapped.is_empty() {
        return false;
    }
    let page = crate::watch::PAGE;
    (a0 / page..b0.div_ceil(page)).all(|p| unmapped.contains(&p))
}

/// Copies `len` bytes from title memory `src` into `dst`. When `direct_res` is
/// true, the caller holds `watch::with_metal_physical_read` confirming
/// `[src, src + len)` lies wholly inside a live committed Metal physical
/// reservation (readable without `ReadProcessMemory` syscalls).
#[inline]
fn copy_title_bytes(dst: *mut u8, src: *const u8, len: usize, direct_res: bool) {
    if len == 0 {
        return;
    }
    if direct_res {
        // SAFETY: caller holds `METAL_PHYSICAL_RESERVATIONS.read()` over a
        // committed direct-mapped Metal physical reservation covering `[src, src + len)`.
        unsafe { std::ptr::copy_nonoverlapping(src, dst, len) };
    } else {
        crate::host::copy_mapped(dst, src, len, false);
    }
}

fn read_span(dst: &mut [u8], start: usize, a: usize, b: usize, unmapped: &BTreeSet<usize>, direct_res: bool) {
    if a >= b {
        return;
    }
    let page = crate::watch::PAGE;
    let (a0, b0) = (start + a, start + b);
    if unmapped.is_empty() || unmapped.range(a0 / page..b0.div_ceil(page)).next().is_none() {
        copy_title_bytes(dst[a..b].as_mut_ptr(), a0 as *const u8, b - a, direct_res);
        return;
    }
    let mut cursor = a0;
    while cursor < b0 {
        if unmapped.contains(&(cursor / page)) {
            let end = ((cursor / page) + 1).saturating_mul(page).min(b0);
            dst[cursor - start..end - start].fill(0);
            cursor = end;
        } else {
            let mut end = ((cursor / page) + 1).saturating_mul(page).min(b0);
            while end < b0 && !unmapped.contains(&(end / page)) {
                end = ((end / page) + 1).saturating_mul(page).min(b0);
            }
            copy_title_bytes(dst[cursor - start..end - start].as_mut_ptr(), cursor as *const u8, end - cursor, direct_res);
            cursor = end;
        }
    }
}

/// A checksum of `len` bytes at `at`: a word every 256 bytes of a kernel
/// copy of them (the title may unmap the memory meanwhile; the copy fails
/// instead of faulting; reading word by word through the kernel cost tens
/// of ms per texture); 1 for memory not all there. Only for memory the
/// write watch does not track.
fn sampled_sum(at: usize, len: usize) -> u64 {
    TILED.with(|buf| {
        let mut bytes = buf.borrow_mut();
        if bytes.len() < len {
            bytes.resize(len, 0);
        }
        let slice = &mut bytes[..len];
        if !crate::host::read_into(at as *const u8, slice) {
            return 1;
        }
        let mut sum = 0x9e37_79b9_7f4a_7c15u64;
        for offset in (0..len.saturating_sub(8)).step_by(256) {
            let word = u64::from_le_bytes(slice[offset..offset + 8].try_into().unwrap());
            sum = (sum ^ word).wrapping_mul(0x100_0000_01b3).rotate_left(5);
        }
        sum | 1
    })
}

impl MetalTexture {
    /// A view of it in `format` (a Metal pixel format) as `kind`, over
    /// levels `[level, level + levels)` and slices `[slice, slice + slices)`,
    /// with optional channel `swizzle` (0: identity); the texture itself when
    /// that is all of it in its own format with identity swizzle.
    pub(crate) fn view(&self, key: ViewKey) -> Option<Object> {
        let (format, kind, level, levels, slice, slices, swizzle) = key;
        // Metal stops the process on a view it does not make.
        if !format::view_compatible(self.format, format) {
            return None;
        }
        let full_slices = if self.kind == kind::THREE { 1 } else { self.depth_or_layers };
        if format == self.format
            && kind == self.kind
            && level == 0
            && levels == self.mips
            && slice == 0
            && slices == full_slices
            && swizzle == 0
        {
            return Some(Object { handle: self.handle, resource_id: self.resource_id });
        }
        if let Some(v) = self.views.read().unwrap_or_else(|e| e.into_inner()).get(&key) {
            return Some(*v);
        }
        let mut views = self.views.write().unwrap_or_else(|e| e.into_inner());
        if let Some(v) = views.get(&key) {
            return Some(*v);
        }
        let v = super::metal()?.texture_view(ViewArgs {
            texture: self.handle,
            format,
            kind,
            level: u64::from(level),
            levels: u64::from(levels),
            slice: u64::from(slice),
            slices: u64::from(slices),
            swizzle,
            ..Default::default()
        })?;
        views.insert(key, v);
        Some(v)
    }

    /// Lazily creates a compute-writable twin (colour textures for the depth
    /// and optional stencil planes) so compute UAV writes of 16-bit/32-bit
    /// depth and 8-bit stencil can be converted cleanly into this depth texture.
    pub(crate) fn depth_twin(&self) -> Option<&DepthTwin> {
        self.twin
            .get_or_init(|| {
                if self.samples != 1 || !format::has_depth(self.format) || self.kind == kind::THREE {
                    return None;
                }
                let (formats, is_u16): (&[u64], bool) = match self.console_format {
                    53 | 55 => (&[mtl::R16_UINT], true),
                    39..=41 => (&[mtl::R32_UINT], false),
                    118..=120 => (&[mtl::R16_UINT, mtl::R8_UINT], true),
                    19..=22 | 44..=47 => (&[mtl::R32_UINT, mtl::R8_UINT], false),
                    _ if self.format == mtl::DEPTH16_UNORM => (&[mtl::R16_UINT], true),
                    _ if self.format == mtl::DEPTH32_FLOAT => (&[mtl::R32_UINT], false),
                    _ if self.format == mtl::DEPTH32_FLOAT_STENCIL8 => (&[mtl::R32_UINT, mtl::R8_UINT], false),
                    _ => return None,
                };
                let m = super::metal()?;
                let mut planes = Vec::with_capacity(formats.len());
                for &fmt in formats {
                    let made = m.texture(TextureArgs {
                        kind: self.kind,
                        format: fmt,
                        width: u64::from(self.width),
                        height: u64::from(self.height),
                        depth: 1,
                        layers: u64::from(self.depth_or_layers.max(1)),
                        levels: u64::from(self.mips.max(1)),
                        samples: 1,
                        usage: 1 | 2 | 0x10,
                        storage: 2,
                        ..Default::default()
                    })?;
                    planes.push(Arc::new(MetalTexture {
                        handle: made.handle,
                        resource_id: made.resource_id,
                        format: fmt,
                        console_format: 0,
                        kind: self.kind,
                        width: self.width,
                        height: self.height,
                        depth_or_layers: self.depth_or_layers,
                        mips: self.mips,
                        samples: 1,
                        target: true,
                        gpu_written: AtomicBool::new(true),
                        usage: 1 | 2 | 0x10,
                        memory: 0,
                        layout: None,
                        spans: Vec::new(),
                        state: Mutex::new(RefreshState::default()),
                        tracked: Mutex::new(None),
                        tracked_state: AtomicU8::new(2),
                        tracked_bit: AtomicU32::new(u32::MAX),
                        tried: AtomicBool::new(true),
                        min_viewed_mip: AtomicU8::new(0),
                        needs_mip_upload: AtomicBool::new(false),
                        follow: false,
                        latest: AtomicU8::new(crate::follow_mip::NONE),
                        slot_levels: None,
                        rise_since: AtomicU64::new(0),
                        unwatched: AtomicU64::new(0),
                        held: AtomicU8::new(crate::follow_mip::NONE),
                        watch_mip: AtomicU8::new(0),
                        skip: AtomicU64::new(SKIP_NEVER),
                        skip_bytes: AtomicU64::new(0),
                        diag: OnceLock::new(),
                        checked: AtomicU64::new(u64::MAX),
                        sum: AtomicU64::new(0),
                        uploading: AtomicBool::new(false),
                        listed: AtomicBool::new(false),
                        live_slots: AtomicUsize::new(0),
                        last_used: AtomicU64::new(0),
                        est_bytes: 0,
                        views: RwLock::new(HashMap::new()),
                        twin: OnceLock::new(),
                        written: AtomicU64::new(u64::MAX),
                        evicted: AtomicBool::new(false),
                    }));
                }
                tracing::info!(
                    console = self.console_format,
                    format = self.format,
                    w = self.width,
                    h = self.height,
                    layers = self.depth_or_layers,
                    mips = self.mips,
                    is_u16,
                    planes = planes.len(),
                    "metal: created writable depth twin"
                );
                Some(DepthTwin { planes, is_u16, newer: AtomicU8::new(DEPTH) })
            })
            .as_ref()
    }

    pub(crate) fn twin_newer(&self) -> Option<&AtomicU8> {
        self.twin.get().and_then(Option::as_ref).map(|t| &t.newer)
    }

    /// Records compute conversions between this depth/stencil texture and its
    /// writable twin (`to_depth`: twin -> depth/stencil, else depth/stencil -> twin).
    pub(crate) fn record_twin_sync(&self, to_depth: bool, stream: &mut Stream) -> bool {
        let Some(twin) = self.twin.get().and_then(Option::as_ref) else {
            return false;
        };
        let layers = self.depth_or_layers.max(1);
        let mips = self.mips.max(1);
        let depth_mode = match (twin.is_u16, to_depth) {
            (true, true) => 0,
            (true, false) => 1,
            (false, true) => 2,
            (false, false) => 3,
        };
        let twin_fmt = if twin.is_u16 { mtl::R16_UINT } else { mtl::R32_UINT };
        let mut any = false;
        for slice in 0..layers {
            for level in 0..mips {
                let w = (self.width >> level).max(1);
                let h = (self.height >> level).max(1);
                if let (Some(tv), Some(dv)) = (
                    twin.planes[0].view((twin_fmt, kind::TWO, level, 1, slice, 1, 0)),
                    self.view((self.format, kind::TWO, level, 1, slice, 1, 0)),
                ) {
                    let (src, dst) = if to_depth { (tv.handle, dv.handle) } else { (dv.handle, tv.handle) };
                    stream.sync_depth(depth_mode, src, dst, w, h);
                    any = true;
                }
                if let Some(st_plane) = twin.planes.get(1)
                    && format::has_stencil(self.format)
                    && let (Some(tv), Some(sv)) = (
                        st_plane.view((mtl::R8_UINT, kind::TWO, level, 1, slice, 1, 0)),
                        self.view((mtl::X32_STENCIL8, kind::TWO, level, 1, slice, 1, 0)),
                    )
                {
                    let (src, dst) = if to_depth { (tv.handle, sv.handle) } else { (sv.handle, tv.handle) };
                    stream.sync_depth(if to_depth { 4 } else { 5 }, src, dst, w, h);
                    any = true;
                }
            }
        }
        any
    }

    /// Attaches a write-watch tracker for this texture if eligible (`tracked_state == 0`).
    fn ensure_tracked(&self) -> bool {
        match self.tracked_state.load(Ordering::Acquire) {
            1 => return true,
            2 => return false,
            _ => {}
        }
        let Some(layout) = self.layout.as_ref() else {
            self.tracked_state.store(2, Ordering::Release);
            return false;
        };
        // mac: a following texture's tracker covers its latest
        // view's levels (`MACBOX_TEX_FOLLOW_MIN`; all of it otherwise).
        let len = layout.size as usize;
        let level = if self.follow { self.follow_level() } else { 0 };
        let (lo, hi) = if self.follow { self.follow_range(level, len) } else { (0, len) };
        let (start, end) = (self.memory + lo, self.memory + hi);
        let made = crate::watch::track(start, hi - lo, true)
            .filter(|t| t.untracked(start, end).is_empty());
        let mut g = self.tracked.lock().unwrap_or_else(|e| e.into_inner());
        if self.tracked_state.load(Ordering::Relaxed) != 0 {
            let st = self.tracked_state.load(Ordering::Relaxed);
            drop(g);
            drop(made);
            return st == 1;
        }
        match made {
            Some(t) => {
                self.tracked_bit.store(t.bit().unwrap_or(u32::MAX), Ordering::Relaxed);
                *g = Some(t);
                self.tracked_state.store(1, Ordering::Release);
                if self.follow {
                    self.follow_installed(level, len, hi - lo);
                }
                true
            }
            None => {
                self.tracked_bit.store(u32::MAX, Ordering::Relaxed);
                self.tracked_state.store(2, Ordering::Release);
                false
            }
        }
    }

    /// Detaches and returns this texture's write-watch tracker (called outside
    /// `VIEWED` / descriptor locks so callers can batch drops via `Tracked::drop_many`).
    fn take_tracked(&self) -> Option<crate::watch::Tracked> {
        let mut g = self.tracked.lock().unwrap_or_else(|e| e.into_inner());
        self.tracked_bit.store(u32::MAX, Ordering::Relaxed);
        if self.tracked_state.load(Ordering::Relaxed) == 1 {
            self.tracked_state.store(0, Ordering::Release);
        }
        // mac: the `watch=` gauge (a plain field read without the switch).
        if self.follow {
            self.follow_unwatched(0);
        }
        g.take()
    }

    /// mac: `MACBOX_TEX_SKIP_UNNAMED` at a drain: whether the rule
    /// (`crate::follow_mip::skip`) leaves this texture out now; its first
    /// skip is counted (`skip=`, with the bytes its upload would have taken).
    fn skip_now(&self) -> bool {
        // An owed texture (`found_skipped`) is never left out again.
        let follows = self.follow && !self.target && !self.gpu_written.load(Ordering::Relaxed) && !self.owed();
        if !crate::follow_mip::skip(
            follows,
            self.tried.load(Ordering::Acquire),
            self.held.load(Ordering::Acquire),
            self.uploading.load(Ordering::Acquire),
            self.live_slots.load(Ordering::Acquire),
        ) {
            return false;
        }
        use crate::follow_mip::{self as fm, C};
        let frame = crate::frame::current() & SKIP_FRAME;
        match self.skip.compare_exchange(SKIP_NEVER, frame, Ordering::AcqRel, Ordering::Relaxed) {
            Ok(_) => {
                let (up, full) = self.first_bytes();
                self.skip_bytes.store(up, Ordering::Relaxed);
                fm::add(C::Skip, 1);
                fm::add(C::SkipBytes, up);
                fm::add(C::SkipFull, full);
            }
            // Named since its first skip and left out again: the slot went
            // before any upload (`cleared=`, once).
            Err(s) if s & SKIP_NAMED != 0 && s & SKIP_CLEARED == 0 => {
                if self.skip.fetch_or(SKIP_CLEARED, Ordering::AcqRel) & SKIP_CLEARED == 0 {
                    fm::add(C::Cleared, 1);
                }
            }
            Err(_) => {}
        }
        true
    }

    /// mac: a drain left it out (`MACBOX_TEX_SKIP_UNNAMED`) and it was
    /// never uploaded since: a consumer must upload it before using it.
    /// False for every texture that does not follow (a plain field read).
    pub(crate) fn skipped_unuploaded(&self) -> bool {
        self.follow && self.skip.load(Ordering::Acquire) != SKIP_NEVER && !self.tried.load(Ordering::Acquire)
    }

    /// mac: it turned GPU-written before its first upload while a
    /// drain had left it out ([`found_skipped`]): the drains, a copy source
    /// and a copy destination take it though GPU-written and as never
    /// uploaded (whatever `tried` says: a copy into it sets that), once,
    /// until a pass is done with it ([`MetalTexture::mark_tried`]). False
    /// for every texture that does not follow (a plain field read).
    pub(crate) fn owed(&self) -> bool {
        if !self.follow {
            return false;
        }
        let s = self.skip.load(Ordering::Acquire);
        s != SKIP_NEVER && s & SKIP_OWED != 0
    }

    /// The upload pass is done with it (it uploaded, or found nothing to).
    /// mac: a following texture owed its first upload is paid
    /// ([`MetalTexture::owed`]; a plain field read for any other).
    /// `named=`: a skipped texture's first pass after a slot named it
    /// (`first`: the pass took it as never uploaded), with the frames
    /// from its first skip, once.
    fn mark_tried(&self, first: bool) {
        self.tried.store(true, Ordering::Relaxed);
        if self.follow {
            let s = self.skip.load(Ordering::Acquire);
            if s != SKIP_NEVER {
                if first && s & SKIP_NAMED != 0 && s & SKIP_DONE == 0 && self.skip.fetch_or(SKIP_DONE, Ordering::AcqRel) & SKIP_DONE == 0 {
                    crate::follow_mip::named(crate::frame::current().saturating_sub(s & SKIP_FRAME));
                }
                if s & SKIP_OWED != 0 {
                    self.skip.fetch_and(!SKIP_OWED, Ordering::AcqRel);
                }
            }
        }
    }

    /// mac: a slot names this following texture: if a drain left it
    /// out before, it is marked named (`named=` counts it at its first
    /// pass, [`MetalTexture::mark_tried`]).
    fn note_named(&self) {
        let s = self.skip.load(Ordering::Relaxed);
        if s == SKIP_NEVER || s & SKIP_NAMED != 0 {
            return;
        }
        self.skip.fetch_or(SKIP_NAMED, Ordering::AcqRel);
    }

    /// mac: frames since a drain first left it out, for the first
    /// upload record of a skipped texture (`None`: never skipped; a plain
    /// field read for a texture that does not follow).
    fn skip_age(&self) -> Option<u64> {
        if !self.follow {
            return None;
        }
        let s = self.skip.load(Ordering::Relaxed);
        (s != SKIP_NEVER).then(|| crate::frame::current().saturating_sub(s & SKIP_FRAME))
    }

    /// mac: the linear bytes a first upload of this texture would
    /// take now, `(up, full)`: every slice's mips from its followed level
    /// (0 with none), as the pass plans a texture no pass planned before;
    /// `up` leaves out the subresources whose memory no wrap holds, as the
    /// pass does (`span_unwrapped`), so it is what the upload records'
    /// `bytes` would count (all-zero and unmapped pages are not known
    /// before a first look, so `up` can still be above it); `full` all of them.
    fn first_bytes(&self) -> (u64, u64) {
        let Some(layout) = self.layout.as_ref() else { return (0, 0) };
        let mips = self.mips.min(layout.mips.len() as u32);
        let len = layout.size as usize;
        if mips == 0 || len == 0 {
            return (0, 0);
        }
        let slices = if layout.desc.dimension == gdk_formats::texture::Dimension::Tex3d { 1 } else { self.depth_or_layers };
        let latest = self.latest.load(Ordering::Relaxed);
        let from = if latest == crate::follow_mip::NONE { 0 } else { u32::from(latest).min(mips - 1) };
        let direct = crate::watch::with_metal_physical_read(self.memory, len, |d| d);
        let wrapped = if direct { super::memory::wrapped_spans_in(self.memory, self.memory + len) } else { Vec::new() };
        let (mut up, mut full) = (0u64, 0u64);
        for slice in 0..slices {
            for m in from..mips {
                let info = &layout.mips[m as usize];
                let bytes = u64::from(info.width)
                    * u64::from(layout.desc.element_bytes)
                    * u64::from(info.height)
                    * u64::from(layout.subresource_depth(m));
                full += bytes;
                let (a, b) = self.spans.get((slice * mips + m) as usize).copied().unwrap_or((0, len));
                let (lo, hi) = (self.memory + a, self.memory + b);
                if !direct || wrapped.iter().any(|&(s, e)| s < hi && lo < e) {
                    up += bytes;
                }
            }
        }
        (up, full)
    }

    /// mac: its tracker now leaves `bytes` of its layout out (0:
    /// none, or no tracker): the `watch=` gauges move by the difference.
    fn follow_unwatched(&self, bytes: u64) {
        use crate::follow_mip::{self as fm, C};
        let before = self.unwatched.swap(bytes, Ordering::AcqRel);
        match (before > 0, bytes > 0) {
            (false, true) => fm::add(C::Narrowed, 1),
            (true, false) => fm::sub(C::Narrowed, 1),
            _ => {}
        }
        if bytes >= before {
            fm::add(C::NarrowedBytes, bytes - before);
        } else {
            fm::sub(C::NarrowedBytes, before - bytes);
        }
    }

    /// mac: the followed level goes down to `lvl` if that is finer
    /// (the caller holds `tracked`); whether an upload of levels finer than
    /// held is now due (`needs_mip_upload` set; the caller queues it).
    fn follow_lower(&self, lvl: u8) -> bool {
        use crate::follow_mip::{self as fm, C, NONE};
        let cur = self.latest.load(Ordering::Acquire);
        if cur == NONE || lvl < cur {
            self.latest.store(lvl, Ordering::Release);
            if cur != NONE {
                fm::add(C::Lower, 1);
            }
        }
        let held = self.held.load(Ordering::Acquire);
        let due = held != NONE && lvl < held;
        if due {
            self.needs_mip_upload.store(true, Ordering::Release);
            self.checked.store(u64::MAX, Ordering::Relaxed);
        }
        due
    }

    /// mac: the independent check at the end of every pass of a
    /// following texture (`below=`): a live slot that views a finer level
    /// than held (the slot counts, not the plan) while the followed level
    /// does not say so is a broken rule, counted and mended; a followed
    /// level finer than held (a lowering that came during the pass) gets its
    /// upload due, looked at in the next frame's pass (whose scan then asks
    /// every texture, not its cached bit).
    fn follow_check(&self, mips: u32) {
        use crate::follow_mip::{self as fm, C, NONE};
        let due = {
            let _g = self.tracked.lock().unwrap_or_else(|e| e.into_inner());
            let held = self.held.load(Ordering::Acquire);
            let latest = self.latest.load(Ordering::Acquire);
            if let Some(f) = self.live_finest()
                && held != NONE
                && f < held
                && (latest == NONE || latest > f)
            {
                fm::add(C::Below, 1);
                self.follow_lower(f.min(mips.saturating_sub(1).min(254) as u8));
            }
            let latest = self.latest.load(Ordering::Acquire);
            let due = held != NONE && latest != NONE && latest < held;
            if due {
                self.needs_mip_upload.store(true, Ordering::Release);
                self.checked.store(u64::MAX, Ordering::Relaxed);
            }
            due
        };
        if due {
            fm::flag(fm::RETRACKED);
        }
    }

    /// mac: the finest level a live slot of this following texture
    /// views (`None`: no slot counted).
    fn live_finest(&self) -> Option<u8> {
        let levels = self.slot_levels.as_ref()?;
        let counts: [u32; crate::follow_mip::LEVELS] = std::array::from_fn(|i| levels[i].load(Ordering::Acquire));
        crate::follow_mip::finest(&counts)
    }

    /// mac: the level a following texture's tracker is made for and
    /// its pass plans from (`follow_mip::target`): its followed level (0
    /// with none: nothing waits for a view), a coarser one only once it
    /// stayed up `follow_mip::narrow_frames` (until then what it watches or
    /// holds now).
    fn follow_level(&self) -> u8 {
        use crate::follow_mip as fm;
        let base = if self.tracked_state.load(Ordering::Acquire) == 1 {
            self.watch_mip.load(Ordering::Relaxed)
        } else {
            self.held.load(Ordering::Acquire)
        };
        let l = fm::target(
            self.latest.load(Ordering::Acquire),
            base,
            self.rise_since.load(Ordering::Relaxed),
            crate::frame::current(),
            fm::narrow_frames(),
        );
        l.min(self.mips.saturating_sub(1).min(254) as u8)
    }

    /// mac: the bytes `[lo, hi)` of its `len`-byte layout a
    /// following texture watches for `level`.
    fn follow_range(&self, level: u8, len: usize) -> (usize, usize) {
        crate::follow_mip::watch_range(&self.spans, self.mips, level, len)
    }

    /// mac: a following texture whose tracker was made for another
    /// level than its latest view's loses it (returned, for the caller to
    /// drop once the new one is made: its pages stay guarded meanwhile), so
    /// the caller makes one for that level ([`MetalTexture::ensure_tracked`]
    /// or the batch in [`take_dirty_batch`]). The next frame's scan of
    /// viewed textures reads their bits afresh.
    fn follow_retrack(&self) -> Option<crate::watch::Tracked> {
        if self.tracked_state.load(Ordering::Acquire) != 1 || self.watch_mip.load(Ordering::Relaxed) == self.follow_level() {
            return None;
        }
        let old = self.take_tracked();
        if old.is_some() {
            crate::follow_mip::add(crate::follow_mip::C::Retrack, 1);
            crate::follow_mip::flag(crate::follow_mip::RETRACKED);
        }
        old
    }

    /// mac: a tracker of `watched` bytes of the `len`-byte layout,
    /// made for `level`, was attached (the caller holds `tracked`). A held
    /// level below it rises to it: the levels between are no longer watched.
    fn follow_installed(&self, level: u8, len: usize, watched: usize) {
        self.watch_mip.store(level, Ordering::Relaxed);
        self.follow_unwatched(len.saturating_sub(watched) as u64);
        let held = self.held.load(Ordering::Acquire);
        if held != crate::follow_mip::NONE && level > held {
            self.set_held(held, level);
        }
    }

    /// mac: the held level goes from `before` to `after` (the caller
    /// holds `tracked`), with the `fol=` gauge and a rise's dropped levels.
    fn set_held(&self, before: u8, after: u8) {
        use crate::follow_mip::{self as fm, C};
        if before == after {
            return;
        }
        self.held.store(after, Ordering::Release);
        match (follow_trims(before), follow_trims(after)) {
            (false, true) => fm::add(C::Following, 1),
            (true, false) => fm::sub(C::Following, 1),
            _ => {}
        }
        if before != fm::NONE && after != fm::NONE && after > before {
            fm::add(C::RiseMips, u64::from(after - before));
        }
    }

    /// mac: a following texture's pass plan (`crate::follow_mip::plan`;
    /// `all`: a copy source's pass), and the latest level and the held one
    /// it found. The new held level is stored at once, under `tracked`, as
    /// the tracker's level is read (a tracker made later for a higher level
    /// raises it, [`MetalTexture::follow_installed`]).
    fn follow_plan(&self, tried: bool, all: bool, mips: u32) -> (crate::follow_mip::Plan, u8, u8) {
        let _g = self.tracked.lock().unwrap_or_else(|e| e.into_inner());
        let latest = self.latest.load(Ordering::Acquire);
        let watched = (self.tracked_state.load(Ordering::Acquire) == 1).then(|| self.watch_mip.load(Ordering::Relaxed));
        let before = self.held.load(Ordering::Acquire);
        let plan = crate::follow_mip::plan(self.follow_level(), watched, before, tried, all, mips);
        self.set_held(before, plan.held);
        (plan, latest, before)
    }

    /// The GPU wrote the texture (a copy into it): mark it GPU-written so
    /// stale CPU memory is never uploaded over it (matching D3D12's `host_written`).
    pub(crate) fn gpu_wrote(self: &Arc<Self>) {
        // mac: every GPU write into a texture that can follow comes
        // after `fresh_to` (copies, resolves), which uploads a skipped one
        // first; `found=copy` would show one that did not.
        found_skipped(self, crate::follow_mip::Found::Copy);
        follow_gpu_written(self);
        self.written.store(crate::frame::current(), Ordering::Relaxed);
        self.gpu_written.store(true, Ordering::Relaxed);
        self.tried.store(true, Ordering::Relaxed);
    }

    /// Records into `stream` the upload of what the title wrote into the
    /// memory, if it was never uploaded or changed since (looked at once in
    /// frame `frame`); the staging memory to keep until the GPU has run the
    /// stream.
    #[cfg(test)]
    pub(crate) fn refresh(&self, frame: u64, stream: &mut Stream) -> Option<Staging> {
        let (tracked, tried, copy, zero, sum) = self.take_dirty_inner(frame, false)?;
        let mut cmds = Vec::new();
        let mut batch = StagingBatch::default();
        self.detile_dirty_inner(tracked, tried, &copy, &zero, sum, &mut cmds, &mut batch, None, false);
        for c in cmds {
            stream.upload(c.buf, c.offset, c.row, c.image, c.tex, c.mip, c.slice, c.origin, c.size);
        }
        batch.finish()
    }

    /// Like [`refresh`], without the once-per-frame `checked` short-circuit,
    /// for copy sources (`CopyTextureRegion`) whose memory may have been
    /// written again later in the same frame.
    /// mac: a texture that follows its latest view
    /// (`MACBOX_TEX_FOLLOW_MIN`) gets every level uploaded for the copy (the
    /// pass re-reads the levels it does not watch and compares them by
    /// content) while its followed level, watch and held level stay.
    pub(crate) fn refresh_now(&self, frame: u64, stream: &mut Stream) -> Option<Staging> {
        let prev = self.min_viewed_mip.swap(0, Ordering::AcqRel);
        let follow = self.follow && !self.target && !self.gpu_written.load(Ordering::Relaxed);
        if follow {
            crate::follow_mip::note(crate::follow_mip::Path::Copy);
            if self.held.load(Ordering::Acquire) != 0 {
                self.needs_mip_upload.store(true, Ordering::Release);
            }
        } else if prev != 0 {
            self.needs_mip_upload.store(true, Ordering::Release);
        }
        // mac: the copy source's view-mip event (probes and the
        // upload log only; else one relaxed load).
        if crate::diag_ds::probes_on() && !self.target && !self.gpu_written.load(Ordering::Relaxed) && crate::diag_uploads::on() {
            let _t = crate::diag_time::scope(crate::diag_time::Slot::ProbeViewMip);
            let note = ViewNote { dim: 255, md: 0, mips: self.mips, lod: None, words: None, via: crate::diag_uploads::via::COPY };
            let fol = self.follow.then(|| {
                let l = self.latest.load(Ordering::Acquire);
                (l, l)
            });
            self.probe_view(&note, prev, 0, fol);
        }
        let (tracked, tried, copy, zero, sum) = self.take_dirty_inner(frame, true)?;
        let mut cmds = Vec::new();
        let mut batch = StagingBatch::default();
        self.detile_dirty_inner(tracked, tried, &copy, &zero, sum, &mut cmds, &mut batch, None, true);
        for c in cmds {
            stream.upload(c.buf, c.offset, c.row, c.image, c.tex, c.mip, c.slice, c.origin, c.size);
        }
        batch.finish()
    }

    /// mac: the texture's view summary (made on first use).
    fn view_diag(&self) -> std::sync::MutexGuard<'_, ViewDiag> {
        self.diag.get_or_init(|| Box::new(Mutex::new(ViewDiag::default()))).lock().unwrap_or_else(|e| e.into_inner())
    }

    /// mac: notes view-mip event `n` (`min_viewed_mip` went from
    /// `before` to `after`; `fol`: a following texture's latest level before
    /// and after) on the summary and queues its `V` line.
    fn probe_view(&self, n: &ViewNote, before: u8, after: u8, fol: Option<(u8, u8)>) {
        use crate::diag_uploads::via;
        let frame = crate::diag_ds::present_frame();
        let md = n.md.min(255) as u8;
        let up = {
            let mut d = self.view_diag();
            d.n = d.n.saturating_add(1);
            d.md = Some(d.md.map_or((md, md), |(a, b)| (a.min(md), b.max(md))));
            d.mds |= 1 << md.min(15);
            if let Some(l) = n.lod {
                d.lod = Some(d.lod.map_or((l, l), |(a, b)| (a.min(l), b.max(l))));
            }
            if after != before {
                d.set = Some((n.via, frame, n.words));
            }
            if n.words.is_some() && n.via & 0xf0 != via::UAV {
                d.srv = Some((md, frame));
            }
            d.last = n.via;
            match d.first_frame {
                Some(f) => frame.saturating_sub(f) + 2,
                None if self.tried.load(Ordering::Relaxed) => 1,
                None => 0,
            }
        };
        crate::diag_uploads::view_event(&crate::diag_uploads::ViewEvent {
            memory: self.memory as u64,
            dim: n.dim,
            md,
            mips: n.mips.min(255) as u8,
            lod: n.lod,
            words: n.words,
            via: n.via,
            before,
            after,
            up,
            fol,
            unheld: false,
        });
    }

    /// mac: the view summary an upload record carries (`mv`: the
    /// `min_viewed_mip` the pass read); a first upload's frame is kept.
    fn view_summary(&self, mv: u8, first: bool) -> crate::diag_uploads::Views {
        let frame = crate::diag_ds::present_frame();
        let mut d = self.view_diag();
        if first && d.first_frame.is_none() {
            d.first_frame = Some(frame);
        }
        crate::diag_uploads::Views {
            mv,
            n: d.n,
            md: d.md,
            lod: d.lod,
            set: d.set.map(|(v, f, w)| (v, frame.saturating_sub(f), w)),
            srv: d.srv.map(|(m, f)| (m, frame.saturating_sub(f))),
            last: d.last,
            slots: self.live_slots.load(Ordering::Relaxed).min(u32::MAX as usize) as u32,
            mds: d.mds,
        }
    }

    fn take_dirty(self: &Arc<Self>, frame: u64) -> Option<DirtyWork> {
        let (tracked, tried, copy, zero, sum) = self.take_dirty_inner(frame, false)?;
        Some(DirtyWork { tex: self.clone(), tracked, tried, copy, zero, sum })
    }

    fn take_dirty_inner(&self, frame: u64, force_check: bool) -> Option<(bool, bool, Vec<(usize, usize)>, Vec<(usize, usize)>, u64)> {
        // mac: `MetalTexture::owed` (a plain field read without it).
        if self.target || (self.gpu_written.load(Ordering::Relaxed) && !self.owed()) {
            return None;
        }
        let prev_frame = self.checked.swap(frame, Ordering::Relaxed);
        if !force_check && prev_frame == frame {
            return None;
        }
        let layout = self.layout.as_ref()?;
        let (memory, len) = (self.memory, layout.size as usize);
        if len == 0 {
            return None;
        }
        // mac: `MetalTexture::owed` (a plain field read without it).
        let tried = self.tried.load(Ordering::Relaxed) && !self.owed();
        let mip_needed = self.needs_mip_upload.swap(false, Ordering::AcqRel);
        let slices = if layout.desc.dimension == gdk_formats::texture::Dimension::Tex3d { 1 } else { self.depth_or_layers };
        let mips = self.mips.min(layout.mips.len() as u32);
        if slices.saturating_mul(mips) == 0 {
            return None;
        }
        if !tried {
            note_new(1);
            // mac: before its tracker (a pass of one texture).
            if crate::diag_ds::probes_on() {
                probe_new(&[(memory, len)]);
            }
        }
        // mac: a following texture's tracker made for another level
        // is replaced (`MACBOX_TEX_FOLLOW_MIN`; a plain field read without);
        // the old one goes once the new one is made.
        let retired = if self.follow { self.follow_retrack() } else { None };
        let is_tracked = self.ensure_tracked();
        drop(retired);
        let (copy, zero, sum) = if is_tracked {
            let g = self.tracked.lock().unwrap_or_else(|e| e.into_inner());
            let Some(t) = g.as_ref() else { return None };
            if tried && !mip_needed && t.clean() {
                return None;
            }
            let (copy, zero) = t.take_split(memory, memory + len);
            if tried && !mip_needed && copy.is_empty() && zero.is_empty() {
                return None;
            }
            (copy, zero, 0)
        } else {
            // mac: a following texture's checksum covers only its watched levels.
            let (lo, hi) = if self.follow { self.follow_range(self.follow_level(), len) } else { (0, len) };
            let sum = sampled_sum(memory + lo, hi - lo);
            if tried && !mip_needed && self.sum.load(Ordering::Relaxed) == sum {
                return None;
            }
            (Vec::new(), Vec::new(), sum)
        };
        if self.uploading.swap(true, Ordering::Acquire) {
            if mip_needed {
                self.needs_mip_upload.store(true, Ordering::Release);
            }
            if is_tracked {
                let g = self.tracked.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(t) = g.as_ref() {
                    t.retry(&copy);
                    t.retry(&zero);
                }
            }
            return None;
        }
        Some((is_tracked, tried, copy, zero, sum))
    }

    fn detile_dirty(&self, dw: &DirtyWork, cmds: &mut Vec<UploadCmd>, batch: &mut StagingBatch) {
        self.detile_dirty_inner(dw.tracked, dw.tried, &dw.copy, &dw.zero, dw.sum, cmds, batch, None, false);
    }

    fn detile_dirty_with_map(
        &self,
        dw: &DirtyWork,
        cmds: &mut Vec<UploadCmd>,
        batch: &mut StagingBatch,
        phys_map: Option<&std::collections::BTreeMap<usize, usize>>,
    ) {
        self.detile_dirty_inner(dw.tracked, dw.tried, &dw.copy, &dw.zero, dw.sum, cmds, batch, phys_map, false);
    }

    /// mac: `all`: a copy source's pass (`refresh_now`), which for a
    /// texture following its latest view plans every level; nothing for
    /// the others.
    #[allow(clippy::too_many_arguments)]
    fn detile_dirty_inner(
        &self,
        is_tracked: bool,
        tried: bool,
        copy: &[(usize, usize)],
        zero: &[(usize, usize)],
        sum: u64,
        cmds: &mut Vec<UploadCmd>,
        batch: &mut StagingBatch,
        phys_map: Option<&std::collections::BTreeMap<usize, usize>>,
        all: bool,
    ) {
        let Some(layout) = self.layout.as_ref() else {
            self.uploading.store(false, Ordering::Release);
            return;
        };
        let (memory, len) = (self.memory, layout.size as usize);
        let slices = if layout.desc.dimension == gdk_formats::texture::Dimension::Tex3d { 1 } else { self.depth_or_layers };
        let mips = self.mips.min(layout.mips.len() as u32);
        let sub_count = slices.saturating_mul(mips) as usize;
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.hashes.len() != sub_count {
            st.hashes.resize(sub_count, 0);
        }
        let span = |sub: usize| self.spans.get(sub).copied().unwrap_or((0, len));
        let page = crate::watch::PAGE;
        let first_page = memory / page;
        let num_pages = (memory + len).div_ceil(page).saturating_sub(first_page);
        if is_tracked && st.page_hashes.len() != num_pages {
            st.page_hashes.resize(num_pages, 0);
        }
        let page_range = |pi: usize| -> (usize, usize) {
            let p = first_page + pi;
            ((p * page).max(memory) - memory, ((p + 1) * page).min(memory + len) - memory)
        };
        // mac: `mv` is also the upload record's `mv=`.
        let mv = self.min_viewed_mip.load(Ordering::Acquire);
        // mac: a texture following its latest view
        // (`MACBOX_TEX_FOLLOW_MIN`; a plain field read without) plans from
        // that view's level, and rechecks by content the levels below the
        // one it held that it was not watching (`follow_mip::plan`): with
        // its latest level and the held one before; `None` for the others.
        let fp = if self.follow { Some(self.follow_plan(tried, all, mips)) } else { None };
        // mac: the independent check as the pass ends, whichever way
        // it leaves (before `st` is let go).
        let _follow_check = fp.map(|_| FollowCheck(self, mips));
        let min_mip = match fp {
            Some((p, ..)) => p.from,
            None => {
                if mv == u8::MAX || u32::from(mv) >= mips { 0 } else { u32::from(mv) }
            }
        };
        let recheck = fp.map_or(0, |(p, ..)| p.recheck);
        if let Some((p, latest, _)) = fp
            && !tried
        {
            use crate::follow_mip::{self as fm, C};
            if latest == fm::NONE {
                fm::add(C::FirstNoView, 1);
            }
            if p.from > 0 {
                fm::add(C::FirstTrim, 1);
                fm::add(C::FirstTrimLevels, u64::from(p.from));
            }
        }
        // mac: `MACBOX_DIAG_UPLOAD_PROBES` (one relaxed load per texture; all
        // of `seen=` and `again=`'s bytes below is behind it).
        let probes = crate::diag_ds::probes_on();
        // mac: `MACBOX_DIAG_UPLOAD_HASH` for a first upload's `H`
        // lines (behind the probes: no load at all with them off).
        let hashing = probes && !tried && crate::diag_uploads::hash_on();
        // The bytes a subresource of `mip` uploads (its detiled size).
        let sub_bytes_of = |mip: u32| {
            let info = &layout.mips[mip as usize];
            u64::from(info.width) * u64::from(layout.desc.element_bytes) * u64::from(info.height) * u64::from(layout.subresource_depth(mip))
        };
        // `seen=`'s `zero`: every viewed subresource was found all zero or unmapped.
        let all_zero = || {
            let bytes: u64 = (min_mip..mips).map(sub_bytes_of).sum();
            UP_SEEN[SEEN_ZERO].fetch_add(bytes * u64::from(slices), Ordering::Relaxed);
        };
        let mut pre_dirty_pis: Vec<usize> = Vec::new();
        let mut need_unhashed = false;
        if is_tracked {
            for &(f, e) in copy {
                for p in f / page..e.div_ceil(page) {
                    st.unmapped.remove(&p);
                }
            }
            for &(f, e) in zero {
                for p in f / page..e.div_ceil(page) {
                    st.unmapped.insert(p);
                }
            }
            if !tried && copy.is_empty() {
                if probes {
                    all_zero();
                }
                st.hashes.fill(1);
                st.page_hashes.fill(1);
                self.mark_tried(!tried);
                self.uploading.store(false, Ordering::Release);
                return;
            }
            if tried {
                // Clamp dirty-page hashing to the byte range of viewed mips (`min_mip..mips`)
                // before acquiring `with_metal_physical_read` / `WRAPS.read()` so writes
                // touching only unviewed fine mips return immediately with zero locks.
                let (mut viewed_lo, mut viewed_hi) = (usize::MAX, 0usize);
                for sub in 0..sub_count {
                    if (sub as u32 % mips) >= min_mip {
                        // mac: a level to recheck has to be looked at (`recheck` is 0 unless following).
                        if st.hashes[sub] == 0 || (sub as u32 % mips) < recheck {
                            need_unhashed = true;
                        }
                        let (a, b) = span(sub);
                        if a < b {
                            viewed_lo = viewed_lo.min(a);
                            viewed_hi = viewed_hi.max(b);
                        }
                    }
                }
                if viewed_lo < viewed_hi {
                    let clamp_lo = memory + viewed_lo;
                    let clamp_hi = memory + viewed_hi;
                    for &(f, e) in copy.iter().chain(zero) {
                        let a = f.max(clamp_lo);
                        let b = e.min(clamp_hi);
                        if a >= b {
                            continue;
                        }
                        let lo = a / page;
                        let hi = b.div_ceil(page);
                        for p in lo..hi {
                            if p >= first_page && p - first_page < num_pages {
                                pre_dirty_pis.push(p - first_page);
                            }
                        }
                    }
                    pre_dirty_pis.sort_unstable();
                    pre_dirty_pis.dedup();
                }
                if pre_dirty_pis.is_empty() && !need_unhashed {
                    self.uploading.store(false, Ordering::Release);
                    return;
                }
            }
        }
        let mut tiled_vec = TILED.with(|buf| buf.take());
        let ensure_tiled = |v: &mut Vec<u8>| {
            if v.len() < len {
                v.resize(len, 0);
            }
        };
        let fast_verify = VERIFY_FAST.load(Ordering::Relaxed);
        let mut zero_hits = 0u64;
        // mac: the commands this texture adds, for the long-frame counts.
        let cmds_before = cmds.len();
        let mut run_with_phys = |in_direct_res: bool| {
        // Snapshot live wrapped spans under one `WRAPS.read()` hold instead of
        // taking `WRAPS.read()` per dirty page and per subresource.
        let wrapped_spans: Vec<(usize, usize)> = if in_direct_res {
            super::memory::wrapped_spans_in(memory, memory + len)
        } else {
            Vec::new()
        };
        let span_unwrapped = |lo: usize, hi: usize| -> bool {
            if !in_direct_res || lo >= hi {
                return false;
            }
            let idx = wrapped_spans.partition_point(|&(_, end)| end <= lo);
            !wrapped_spans.get(idx).is_some_and(|&(s, _)| s < hi)
        };
        // mac: a following texture's first upload: the bytes of the
        // levels it skips that the old code would have uploaded (`first_trim`
        // KiB): not all unmapped or unwrapped, and, looked at only with the
        // probes (it reads them), not all zero.
        if let Some((p, ..)) = fp
            && !tried
            && p.from > 0
        {
            let mut bytes = 0u64;
            for sub in 0..sub_count {
                let mip = sub as u32 % mips;
                if mip >= p.from {
                    continue;
                }
                let (a, b) = span(sub);
                if all_pages_unmapped(&st.unmapped, memory + a, memory + b) || span_unwrapped(memory + a, memory + b) {
                    continue;
                }
                if probes && in_direct_res && st.unmapped.is_empty() && a < b {
                    // SAFETY: inside a live committed direct reservation, as the reads below.
                    let bytes_there = unsafe { std::slice::from_raw_parts((memory + a) as *const u8, b - a) };
                    if hash_bytes(bytes_there) == 1 {
                        continue;
                    }
                }
                bytes += sub_bytes_of(mip);
            }
            crate::follow_mip::add(crate::follow_mip::C::FirstTrimBytes, bytes);
        }
        type Band = Option<(std::ops::Range<u32>, std::ops::Range<usize>)>;
        let mut changed_pages: Vec<(usize, usize, usize, u64)> = Vec::new();
        let mut plan: Vec<(usize, Band)> = Vec::new();
        let mut first_upload_subs: Vec<usize> = Vec::new();
        // mac: the bytes uploaded per re-upload cause ([`re_cause`]).
        let mut cause_bytes = [0u64; 4];
        // mac, with the probes only: the uploads' content keys and bytes for
        // `seen=` (asked once, after the loop); of a first upload of a key
        // forgotten before, the subresources and bytes whose hash is the
        // forgotten texture's / another (`again=`'s `same` / `diff`).
        let mut seen_keys: Vec<(u64, u64)> = Vec::new();
        let mut again_cmp = [[0u64; 2]; 2];
        // mac, with the probes only: the upload record's per-mip
        // masks (zero / unmapped skips) and, with the hash switch, the `H`
        // hashes.
        let mut mips_seen = probes.then(crate::diag_uploads::Mips::default);
        let mut sub_hashes: Vec<crate::diag_uploads::SubHash> = Vec::new();
        let seen_key = |hash: u64, bytes: u64, size: [u32; 3]| {
            let d = &layout.desc;
            crate::diag_ds::seen_key(hash, bytes, size, d.element_bytes, d.swizzle.0, self.console_format)
        };
        if is_tracked {
            // On re-uploads, hash each touched 64 KiB page slice directly (for
            // direct reservations) or via L1-hot `PAGE_SCRATCH` first so
            // false-dirty and unchanged re-faults skip `TILED`, detiling and blits.
            let real_changed: Vec<(usize, usize)> = if tried && !pre_dirty_pis.is_empty() {
                let _t = crate::diag_time::scope(crate::diag_time::Slot::QExecuteUploadDetileVerify);
                if in_direct_res {
                    for &pi in &pre_dirty_pis {
                        let p = first_page + pi;
                        let (off_lo, off_hi) = page_range(pi);
                        if off_lo >= off_hi {
                            continue;
                        }
                        let new_hash = if st.unmapped.contains(&p) || span_unwrapped(memory + off_lo, memory + off_hi) {
                            1
                        } else {
                            // SAFETY: `with_metal_physical_read` holds a shared lock over
                            // a live committed direct Metal physical reservation.
                            let slice = unsafe {
                                std::slice::from_raw_parts((memory + off_lo) as *const u8, off_hi - off_lo)
                            };
                            verify_page_hash(slice, st.page_hashes[pi], fast_verify, &mut zero_hits)
                        };
                        if st.page_hashes[pi] == new_hash {
                            continue;
                        }
                        changed_pages.push((pi, off_lo, off_hi, new_hash));
                    }
                } else {
                    PAGE_SCRATCH.with(|pbuf| {
                        let mut scratch = pbuf.borrow_mut();
                        if scratch.len() < page {
                            scratch.resize(page, 0);
                        }
                        for &pi in &pre_dirty_pis {
                            let p = first_page + pi;
                            let (off_lo, off_hi) = page_range(pi);
                            if off_lo >= off_hi {
                                continue;
                            }
                            let new_hash = if st.unmapped.contains(&p) {
                                1
                            } else {
                                let n = off_hi - off_lo;
                                copy_title_bytes(
                                    scratch.as_mut_ptr(),
                                    (memory + off_lo) as *const u8,
                                    n,
                                    false,
                                );
                                verify_page_hash(&scratch[..n], st.page_hashes[pi], fast_verify, &mut zero_hits)
                            };
                            if st.page_hashes[pi] == new_hash {
                                continue;
                            }
                            changed_pages.push((pi, off_lo, off_hi, new_hash));
                        }
                    });
                }
                // mac: the long-frame line's `verify=` (plain counter adds).
                crate::diag_step::verify_done((pre_dirty_pis.len() * page) as u64, changed_pages.is_empty());
                if fast_verify && changed_pages.is_empty() && !need_unhashed {
                    // Every viewed subresource already has its initial hash. A full
                    // page check found no change, so the upload plan would be empty.
                    CLEAN_PLAN_SKIPS.fetch_add(1, Ordering::Relaxed);
                    self.sum.store(sum, Ordering::Relaxed);
                    self.uploading.store(false, Ordering::Release);
                    return;
                }
                let mut merged: Vec<(usize, usize)> = Vec::with_capacity(changed_pages.len());
                for &(_, a, b, _) in &changed_pages {
                    match merged.last_mut() {
                        Some((_, end)) if *end >= a => *end = (*end).max(b),
                        _ => merged.push((a, b)),
                    }
                }
                merged
            } else {
                Vec::new()
            };
            let overlaps = |runs: &[(usize, usize)], a: usize, b: usize| {
                runs.iter().any(|&(f, e)| f < b && a < e)
            };
            for sub in 0..sub_count {
                let (slice, mip) = (sub as u32 / mips, sub as u32 % mips);
                if mip < min_mip {
                    continue;
                }
                let (a, b) = span(sub);
                let unmapped_all = all_pages_unmapped(&st.unmapped, memory + a, memory + b)
                    || span_unwrapped(memory + a, memory + b);
                if !tried || st.hashes[sub] == 0 {
                    if unmapped_all {
                        if probes {
                            UP_SEEN[SEEN_ZERO].fetch_add(sub_bytes_of(mip), Ordering::Relaxed);
                            if let Some(m) = mips_seen.as_mut() {
                                m.unmapped(mip);
                            }
                        }
                        st.hashes[sub] = 1;
                        let p0 = (memory + a) / page;
                        let p1 = (memory + b).div_ceil(page);
                        for p in p0..p1 {
                            if p >= first_page && p - first_page < num_pages {
                                let (olo, ohi) = page_range(p - first_page);
                                if olo >= a && ohi <= b {
                                    st.page_hashes[p - first_page] = 1;
                                }
                            }
                        }
                        continue;
                    }
                    first_upload_subs.push(sub);
                    plan.push((sub, None));
                    continue;
                }
                // mac: a following texture's level that was not
                // watched since its last look (`recheck` is 0 otherwise):
                // read whole and uploaded if its content differs from what
                // the host texture holds (the hash compare below); one that
                // held zeros and is unmapped still is.
                if mip < recheck {
                    if st.hashes[sub] == 1 && unmapped_all {
                        if let Some(m) = mips_seen.as_mut() {
                            m.unmapped(mip);
                        }
                        continue;
                    }
                    first_upload_subs.push(sub);
                    plan.push((sub, None));
                    continue;
                }
                if real_changed.is_empty() || !overlaps(&real_changed, a, b) {
                    continue;
                }
                if st.hashes[sub] == 1 && unmapped_all {
                    if let Some(m) = mips_seen.as_mut() {
                        m.unmapped(mip);
                    }
                    continue;
                }
                let depth = layout.subresource_depth(mip);
                let info = &layout.mips[mip as usize];
                if depth == 1
                    && let Some(bands) = layout.touched_row_bands(mip, slice, &real_changed, 16)
                {
                    if bands.is_empty() {
                        continue;
                    }
                    let band_rows_total: usize = bands.iter().map(|(r, _)| r.len()).sum();
                    if band_rows_total < info.height as usize {
                        for (rows, tiled_range) in bands {
                            plan.push((sub, Some((rows, tiled_range))));
                        }
                        continue;
                    }
                }
                plan.push((sub, None));
            }
        } else {
            if sum == 1 && !crate::texture::committed(memory as *const u8, len) {
                if probes {
                    all_zero();
                }
                self.sum.store(1, Ordering::Relaxed);
                self.mark_tried(!tried);
                self.uploading.store(false, Ordering::Release);
                return;
            }
            for sub in 0..sub_count {
                // mac: a following texture's from its plan's level (every other: all).
                if !self.follow || sub as u32 % mips >= min_mip {
                    plan.push((sub, None));
                }
            }
        }
        if plan.is_empty() {
            if is_tracked && tried {
                for &(pi, _, _, h) in &changed_pages {
                    st.page_hashes[pi] = h;
                }
            }
            self.mark_tried(!tried);
            self.sum.store(sum, Ordering::Relaxed);
            self.uploading.store(false, Ordering::Release);
            return;
        }
        let _t = crate::diag_time::scope(crate::diag_time::Slot::QExecuteUploadDetileCopy);
        // Coalesce needed tiled spans; when inside a direct Metal physical
        // reservation with no unmapped pages in those spans, read/detile
        // directly from title memory with zero `TILED` scratch copy.
        let mut raw_spans: Vec<(usize, usize)> = Vec::with_capacity(plan.len());
        for &(sub, ref band) in &plan {
            let (a, b) = match band {
                Some((_, tr)) => (tr.start.min(len), tr.end.min(len)),
                None => span(sub),
            };
            if a < b {
                raw_spans.push((a, b));
            }
        }
        raw_spans.sort_unstable();
        let mut merged_spans: Vec<(usize, usize)> = Vec::with_capacity(raw_spans.len());
        for (a, b) in raw_spans {
            match merged_spans.last_mut() {
                Some((_, end)) if a <= *end => *end = (*end).max(b),
                _ => merged_spans.push((a, b)),
            }
        }
        let use_direct = in_direct_res
            && (st.unmapped.is_empty()
                || merged_spans.iter().all(|&(a, b)| {
                    st.unmapped
                        .range((memory + a) / page..(memory + b).div_ceil(page))
                        .next()
                        .is_none()
                }));
        let tiled: &[u8] = if use_direct {
            // SAFETY: `with_metal_physical_read` holds a shared lock over a live
            // committed direct-mapped Metal physical reservation covering `[memory, memory + len)`.
            unsafe { std::slice::from_raw_parts(memory as *const u8, len) }
        } else {
            ensure_tiled(&mut tiled_vec);
            let dst = &mut tiled_vec[..len];
            for (a, b) in merged_spans {
                read_span(dst, memory, a, b, &st.unmapped, in_direct_res);
            }
            &tiled_vec[..len]
        };
        {
            let element = layout.desc.element_bytes;
            let block_h = if format::compressed(self.format) { 4u32 } else { 1u32 };
            let level = |n: u32, mip: u32| (n >> mip).max(1);
            let mut uploaded_any = false;
            let mut failed_subs: Vec<usize> = Vec::new();
            let mut aborted = false;
            for (sub, band) in plan {
                let (slice, mip) = (sub as u32 / mips, sub as u32 % mips);
                let info = &layout.mips[mip as usize];
                let row = u64::from(info.width) * u64::from(element);
                let rows_total = u64::from(info.height);
                let depth = layout.subresource_depth(mip);
                let image = row * rows_total;
                let sub_bytes = (image * u64::from(depth)) as usize;
                let mip_w = level(self.width, mip);
                let mip_h = level(self.height, mip);
                if let Some((rows, _)) = band {
                    let y_px = rows.start.saturating_mul(block_h);
                    let h_px = rows.end.saturating_mul(block_h).min(mip_h).saturating_sub(y_px);
                    let band_rows = rows.len();
                    let band_bytes = band_rows * row as usize;
                    if h_px > 0 && band_bytes > 0 {
                        let Some((handle, offset, ptr, saved)) = batch.alloc(band_bytes) else {
                            #[cfg(test)]
                            TEST_DETILE_FAILS.fetch_add(1, Ordering::Relaxed);
                            failed_subs.push(sub);
                            continue;
                        };
                        // SAFETY: `batch.alloc(band_bytes)` returned a unique slice of at least `band_bytes`.
                        let band_lin = unsafe { std::slice::from_raw_parts_mut(ptr, band_bytes) };
                        if let Err(e) = layout.detile_rows_band(tiled, mip, slice, band_lin, row as usize, rows.clone()) {
                            batch.rewind(saved);
                            tracing::debug!(?e, mip, slice, "metal: texture rows not detiled");
                            #[cfg(test)]
                            TEST_DETILE_FAILS.fetch_add(1, Ordering::Relaxed);
                            failed_subs.push(sub);
                            continue;
                        }
                        // mac, with the probes only: a row band has no hash
                        // of its own: its detiled bytes are hashed here, on
                        // the pool thread, inside the probe's timer slot.
                        if probes {
                            let _t = crate::diag_time::scope(crate::diag_time::Slot::QExecuteUploadProbeSeen);
                            match hash_bytes(band_lin) {
                                1 => drop(UP_SEEN[SEEN_ZERO].fetch_add(band_bytes as u64, Ordering::Relaxed)),
                                h => seen_keys.push((seen_key(h, band_bytes as u64, [mip_w, h_px, 1]), band_bytes as u64)),
                            }
                        }
                        cmds.push(UploadCmd {
                            buf: handle,
                            offset,
                            row,
                            image: band_bytes as u64,
                            tex: self.handle,
                            mip,
                            slice,
                            origin: [0, y_px, 0],
                            size: [mip_w, h_px, 1],
                        });
                        // Sentinel 2: uploaded via partial rows, so `st.hashes[sub] == 0`
                        // ("never uploaded") does not re-upload clean subresources, while
                        // a later full-subresource touch still re-uploads rather than hash-skipping.
                        cause_bytes[re_cause(is_tracked, st.hashes[sub])] += band_bytes as u64;
                        st.hashes[sub] = 2;
                        uploaded_any = true;
                        continue;
                    }
                }
                let (a, b) = span(sub);
                // When page hashing already confirmed a wholly-contained page inside
                // `[a, b)` changed on a tracked re-upload, skip re-hashing the whole subresource.
                let confirmed_by_page = tried
                    && is_tracked
                    && st.hashes[sub] != 0
                    && changed_pages.iter().any(|&(_, olo, ohi, _)| olo >= a && ohi <= b);
                let hash = if confirmed_by_page {
                    2
                } else {
                    let h = hash_bytes(&tiled[a..b]);
                    if tried && st.hashes[sub] != 2 && st.hashes[sub] == h {
                        continue;
                    }
                    if !tried && h == 1 {
                        // Fresh Metal private textures already contain zeros.
                        if probes {
                            UP_SEEN[SEEN_ZERO].fetch_add(sub_bytes as u64, Ordering::Relaxed);
                            if let Some(m) = mips_seen.as_mut() {
                                m.zero(mip);
                            }
                        }
                        st.hashes[sub] = 1;
                        continue;
                    }
                    h
                };
                let Some((handle, offset, ptr, saved)) = batch.alloc(sub_bytes) else {
                    #[cfg(test)]
                    TEST_DETILE_FAILS.fetch_add(1, Ordering::Relaxed);
                    failed_subs.push(sub);
                    // mac: the planned ones after it are not done either.
                    aborted = true;
                    break;
                };
                // SAFETY: `batch.alloc(sub_bytes)` returned a unique slice of at least `sub_bytes`.
                let linear = unsafe { std::slice::from_raw_parts_mut(ptr, sub_bytes) };
                let detile_res = if depth == 1 && sub_bytes >= (512 << 10) && info.height >= 128 && row > 0 {
                    // Align parallel bands to 16 rows so every band hits microtile detiling.
                    let band_rows = (info.height.div_ceil(4) + 15) & !15;
                    let chunk_bytes = band_rows as usize * row as usize;
                    linear
                        .par_chunks_mut(chunk_bytes)
                        .enumerate()
                        .try_for_each(|(bi, dst)| {
                            let r0 = bi as u32 * band_rows;
                            let r1 = (r0 + band_rows).min(info.height);
                            layout.detile_rows_band(tiled, mip, slice, dst, row as usize, r0..r1)
                        })
                } else {
                    layout.detile(tiled, mip, slice, linear, row as usize, image as usize)
                };
                if let Err(e) = detile_res {
                    batch.rewind(saved);
                    tracing::debug!(?e, mip, slice, "metal: texture not detiled");
                    #[cfg(test)]
                    TEST_DETILE_FAILS.fetch_add(1, Ordering::Relaxed);
                    failed_subs.push(sub);
                    continue;
                }
                // mac, `MACBOX_DIAG_UPLOAD_HASH` only (a first
                // upload: `hash` is the tiled bytes' own, never 2 here): the
                // detiled bytes' hash for the `H` line, in its own slot.
                if hashing && sub_hashes.len() < crate::diag_uploads::MAX_HASHES {
                    let _t = crate::diag_time::scope(crate::diag_time::Slot::QExecuteUploadProbeHash);
                    sub_hashes.push(crate::diag_uploads::SubHash { slice, mip, linear: hash_bytes(linear), tiled: hash });
                }
                // mac, with the probes only: the subresource's content for
                // `seen=`, by the hash the pass has (a re-upload confirmed by
                // its pages has none: hashed here, inside the probe's timer
                // slot), and `again=`'s `same` / `diff` against the hash the
                // forgotten texture of this key had uploaded here (0 and 2
                // there: no whole upload to compare with).
                if probes {
                    let content = if hash == 2 {
                        let _t = crate::diag_time::scope(crate::diag_time::Slot::QExecuteUploadProbeSeen);
                        hash_bytes(&tiled[a..b])
                    } else {
                        hash
                    };
                    if content == 1 {
                        UP_SEEN[SEEN_ZERO].fetch_add(sub_bytes as u64, Ordering::Relaxed);
                    } else {
                        seen_keys.push((seen_key(content, sub_bytes as u64, [mip_w, mip_h, depth]), sub_bytes as u64));
                    }
                    if !tried
                        && let Some(&old) = st.again_hashes.get(sub)
                        && (old == 1 || old >= 4)
                    {
                        let cmp = &mut again_cmp[usize::from(old != content)];
                        cmp[0] += 1;
                        cmp[1] += sub_bytes as u64;
                    }
                }
                cmds.push(UploadCmd {
                    buf: handle,
                    offset,
                    row,
                    image,
                    tex: self.handle,
                    mip,
                    slice,
                    origin: [0; 3],
                    size: [mip_w, mip_h, depth],
                });
                cause_bytes[re_cause(is_tracked, st.hashes[sub])] += image * u64::from(depth.max(1));
                st.hashes[sub] = hash;
                uploaded_any = true;
            }
            if is_tracked {
                // Record page hashes for newly uploaded full subresources (only pages
                // wholly contained inside that subresource's span).
                for sub in first_upload_subs {
                    if failed_subs.contains(&sub) {
                        continue;
                    }
                    let (a, b) = span(sub);
                    let p0 = (memory + a) / page;
                    let p1 = (memory + b).div_ceil(page);
                    for p in p0..p1 {
                        if p >= first_page && p - first_page < num_pages {
                            let pi = p - first_page;
                            let (olo, ohi) = page_range(pi);
                            if olo >= a && ohi <= b {
                                st.page_hashes[pi] = if st.unmapped.contains(&p) {
                                    1
                                } else {
                                    hash_bytes(&tiled[olo..ohi])
                                };
                            }
                        }
                    }
                }
                // Commit changed page hashes unless an overlapping subresource failed.
                for &(pi, olo, ohi, h) in &changed_pages {
                    let failed = failed_subs.iter().any(|&sub| {
                        let (a, b) = span(sub);
                        olo < b && a < ohi
                    });
                    st.page_hashes[pi] = if failed { 0 } else { h };
                }
            }
            // mac: a following texture: the bytes its rechecked levels
            // uploaded (a lowering's; a copy's are the copy's). A rechecked
            // level that failed, or any planned after a failed staging
            // allocation, puts the held level back and keeps the upload due
            // (the independent check runs as the pass ends, on every exit:
            // `_follow_check`).
            if let Some((p, _, before)) = fp {
                use crate::follow_mip::{self as fm, C};
                let bytes = |c: &UploadCmd| c.image * u64::from(c.size[2].max(1));
                if !all {
                    let lower: u64 = cmds[cmds_before..].iter().filter(|c| c.mip < recheck).map(bytes).sum();
                    if lower != 0 {
                        fm::add(C::LowerBytes, lower);
                    }
                }
                let failed = aborted || failed_subs.iter().any(|&sub| (p.from..recheck).contains(&(sub as u32 % mips)));
                if failed {
                    let _g = self.tracked.lock().unwrap_or_else(|e| e.into_inner());
                    if self.held.load(Ordering::Acquire) == p.held {
                        self.set_held(p.held, before);
                    }
                    self.needs_mip_upload.store(true, Ordering::Release);
                    self.checked.store(u64::MAX, Ordering::Relaxed);
                    drop(_g);
                    // The next frame's scan of viewed textures takes it.
                    fm::flag(fm::RETRACKED);
                }
            }
            #[cfg(test)]
            if uploaded_any {
                TEST_UPLOADS.fetch_add(1, Ordering::Relaxed);
            }
            if uploaded_any {
                note_uploaded(tried, &cmds[cmds_before..], &cause_bytes);
                // mac: one record per uploaded texture
                // (`MACBOX_DIAG_UPLOAD_LOG`, with the probes only).
                if probes && crate::diag_uploads::on() {
                    let keys = BY_MEMORY.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|m| m.get(&memory)).map_or(0, |v| v.len());
                    // mac: the views' summary, the bytes per mip, of
                    // them the ones finer than the latest described view's
                    // mip, its layout boundary, and for a re-upload of
                    // watched memory the changed pages on each side of it.
                    let views = self.view_summary(mv, !tried);
                    let mut mips_seen = mips_seen.unwrap_or_default();
                    for c in &cmds[cmds_before..] {
                        mips_seen.uploaded(c.mip, c.image * u64::from(c.size[2].max(1)));
                    }
                    let srv = views.srv.map(|(m, _)| u32::from(m));
                    let from = srv.map(|m| layout.bytes_from(m));
                    let chg = (tried && is_tracked).then(|| {
                        let inside = changed_pages.iter().filter(|&&(_, _, hi, _)| from.is_some_and(|f| hi as u64 <= f)).count();
                        (inside as u32, (changed_pages.len() - inside) as u32)
                    });
                    crate::diag_uploads::record(&crate::diag_uploads::Upload {
                        memory: memory as u64,
                        layout_size: layout.size,
                        bytes: cmds[cmds_before..].iter().map(|c| c.image * u64::from(c.size[2].max(1))).sum(),
                        min_mip,
                        mips,
                        slices,
                        width: self.width,
                        height: self.height,
                        format: self.console_format,
                        first: !tried,
                        keys: keys as u32,
                        views,
                        below: srv.map(|m| cmds[cmds_before..].iter().filter(|c| c.mip < m).map(|c| c.image * u64::from(c.size[2].max(1))).sum()),
                        from,
                        chg,
                        mips_seen,
                        hashes: &sub_hashes,
                        fol: fp.map(|(_, latest, before)| crate::diag_uploads::Fol {
                            latest,
                            before,
                            after: self.held.load(Ordering::Acquire),
                            copy: all,
                        }),
                        // mac: `MACBOX_TEX_SKIP_UNNAMED`'s `skip=` (a
                        // first upload of a texture the drains left out).
                        skip: if tried { None } else { self.skip_age() },
                    });
                }
            }
            // mac, with the probes only: `seen=` (the set's mutex once per
            // texture with uploads) and, at a first upload, `again=`'s bytes
            // of the texture's class and its `same` / `diff`.
            if probes {
                if !seen_keys.is_empty() {
                    probe_seen(tried, &seen_keys);
                }
                if !tried && uploaded_any && st.again != 0 {
                    let bytes: u64 = cmds[cmds_before..].iter().map(|c| c.image * u64::from(c.size[2].max(1))).sum();
                    UP_AGAIN[usize::from(st.again) - 1][1].fetch_add(bytes, Ordering::Relaxed);
                    for (cmp, to) in again_cmp.iter().zip([AGAIN_SAME, AGAIN_DIFF]) {
                        UP_AGAIN[to][0].fetch_add(cmp[0], Ordering::Relaxed);
                        UP_AGAIN[to][1].fetch_add(cmp[1], Ordering::Relaxed);
                    }
                    st.again_hashes = Box::default();
                }
            }
        }
        self.mark_tried(!tried);
        self.sum.store(sum, Ordering::Relaxed);
        self.uploading.store(false, Ordering::Release);
        };
        if let Some(map) = phys_map {
            run_with_phys(crate::watch::in_metal_physical_map(map, memory, len));
        } else {
            crate::watch::with_metal_physical_read(memory, len, run_with_phys);
        }
        if zero_hits > 0 {
            ZERO_PAGE_HITS.fetch_add(zero_hits, Ordering::Relaxed);
        }
        TILED.with(|buf| {
            let mut slot = buf.borrow_mut();
            if tiled_vec.capacity() > slot.capacity() {
                *slot = tiled_vec;
            }
        });
    }
}

/// mac, tests elsewhere in the crate: one upload pass of `t` in
/// `frame`, as the frame's would run it: the mips (any slice) whose hashes
/// it changed (the test memory holds no zeros: uploads).
#[cfg(test)]
pub(crate) fn test_pass(t: &MetalTexture, frame: u64) -> Vec<u32> {
    let before = test_hashes(t);
    if let Some((tracked, tried, copy, zero, sum)) = t.take_dirty_inner(frame, false) {
        let mut cmds = Vec::new();
        let mut batch = StagingBatch::default();
        t.detile_dirty_inner(tracked, tried, &copy, &zero, sum, &mut cmds, &mut batch, None, false);
        drop(batch.finish());
    }
    test_changed(t, &before)
}

/// mac, tests: the subresource hashes of `t`.
#[cfg(test)]
pub(crate) fn test_hashes(t: &MetalTexture) -> Vec<u64> {
    t.state.lock().unwrap_or_else(|e| e.into_inner()).hashes.clone()
}

/// mac, tests: the mips whose hashes differ from `before`.
#[cfg(test)]
pub(crate) fn test_changed(t: &MetalTexture, before: &[u64]) -> Vec<u32> {
    let mut mips: Vec<u32> = test_hashes(t)
        .iter()
        .enumerate()
        .filter(|&(i, &h)| before.get(i).copied().unwrap_or(0) != h)
        .map(|(i, _)| i as u32 % t.mips)
        .collect();
    mips.sort_unstable();
    mips.dedup();
    mips
}

/// mac, tests: the finest level a live slot of `t` views.
#[cfg(test)]
pub(crate) fn test_live_finest(t: &MetalTexture) -> Option<u8> {
    t.live_finest()
}

/// mac, tests: (followed, held, tracker) levels of `t`.
#[cfg(test)]
pub(crate) fn test_levels(t: &MetalTexture) -> (u8, u8, u8) {
    (t.latest.load(Ordering::Relaxed), t.held.load(Ordering::Relaxed), t.watch_mip.load(Ordering::Relaxed))
}

/// mac, tests: takes `t` off the upload queues and its tracker off its memory.
#[cfg(test)]
pub(crate) fn test_done(t: &Arc<MetalTexture>) {
    UNTRIED.lock().unwrap_or_else(|e| e.into_inner()).retain(|u| !Arc::ptr_eq(u, t));
    VIEWED.write().unwrap_or_else(|e| e.into_inner()).retain(|e| !Arc::ptr_eq(&e.tex, t));
    NARROW_LATER.lock().unwrap_or_else(|e| e.into_inner()).retain(|(_, w)| w.upgrade().is_none_or(|u| !Arc::ptr_eq(&u, t)));
    drop(t.take_tracked());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_page_verification_preserves_the_full_hash() {
        let page = crate::watch::PAGE;
        for n in (0..=96).chain([4095, 4096, 4097, page - 1, page, page + 1]) {
            let mut data = vec![0u8; n];
            let mut hits = 0;
            assert_eq!(verify_page_hash(&data, 1, true, &mut hits), hash_bytes(&data));
            assert_eq!(hits, u64::from(n <= page));
            for i in [0, n / 2, n.saturating_sub(1)] {
                if i < n {
                    data[i] = 128;
                    let expected = hash_bytes(&data);
                    assert_ne!(expected, 1);
                    assert_eq!(verify_page_hash(&data, 1, true, &mut hits), expected);
                    assert_eq!(verify_page_hash(&data, expected, true, &mut hits), expected);
                    data[i] = 0;
                }
            }
            assert_eq!(hits, u64::from(n <= page));
        }
    }

    #[test]
    fn the_sampled_checksum_sees_a_changed_sample_and_is_never_zero() {
        let mut bytes = vec![0u8; 8192];
        let a = sampled_sum(bytes.as_ptr() as usize, bytes.len());
        bytes[256] = 1;
        let b = sampled_sum(bytes.as_ptr() as usize, bytes.len());
        assert_ne!(a, b);
        assert_ne!(a, 0);
        assert_ne!(b, 0);
    }

    #[test]
    fn bc_compressed_textures_detile_and_upload_all_mips_including_sub_block_tails() {
        let name = "bc_compressed_textures_detile_and_upload_all_mips_including_sub_block_tails";
        let Some(m) = super::super::metal() else {
            println!("SKIPPED {name}: no Metal bridge (MACBOX_METAL_DLL, WINEDLLPATH)");
            return;
        };
        // BC7_UNORM (98), BC1_UNORM (71), BC3_UNORM (77) including non-power-of-two and 1x1/2x2 mips.
        for &(dxgi, width, height, mips) in &[(98u32, 32u64, 32u32, 6u16), (71, 20, 12, 5), (77, 16, 16, 5)] {
            let res = crate::resource::test_texture(width, height, dxgi, 0);
            let (_, mut desc) = crate::resource::texture_memory(res).expect("test texture desc");
            desc.mip_levels = mips;
            let layout = crate::resource::texture_layout(&desc).expect("BC layout").planes[0].layout.clone();
            let len = (layout.size as usize).next_multiple_of(1 << 16);
            // SAFETY: a fresh allocation of ours.
            let mem = unsafe { VirtualAlloc(std::ptr::null(), len, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) }.cast::<u8>();
            assert!(!mem.is_null());
            // Fill with non-zero pattern so every mip uploads.
            // SAFETY: inside `mem`.
            unsafe {
                let s = std::slice::from_raw_parts_mut(mem, layout.size as usize);
                for (i, b) in s.iter_mut().enumerate() {
                    *b = ((i.wrapping_mul(37) ^ (i >> 5)) | 1) as u8;
                }
            }
            let tex = make(mem as usize, &desc, 0).expect("Metal BC texture");
            let mut stream = Stream::default();
            let before_fail = TEST_DETILE_FAILS.load(Ordering::Relaxed);
            let before_ok = TEST_UPLOADS.load(Ordering::Relaxed);
            let staging = tex.refresh(1, &mut stream);
            assert!(staging.is_some(), "dxgi={dxgi} {width}x{height} mips={mips} should produce staging");
            assert_eq!(TEST_DETILE_FAILS.load(Ordering::Relaxed), before_fail, "dxgi={dxgi} had detile failures");
            assert!(TEST_UPLOADS.load(Ordering::Relaxed) > before_ok, "dxgi={dxgi} should record upload");
            let errors_before = m.errors();
            let serial = m.submit(&mut stream).expect("submit BC upload");
            assert!(m.wait(serial, std::time::Duration::from_secs(5)) >= serial, "BC upload timed out");
            assert_eq!(m.errors(), errors_before, "Metal rejected BC upload for dxgi={dxgi}");
            drop(staging);
            drop(tex);
            // SAFETY: ours, no longer used.
            unsafe { VirtualFree(mem.cast(), 0, MEM_RELEASE) };
        }
    }

    /// mac: the tests that use the upload queues (`UNTRIED`,
    /// `VIEWED`), one at a time.
    use crate::follow_mip::TEST_SERIAL as QUEUES;

    #[test]
    fn a_copy_bound_again_after_its_memory_changed_is_uploaded_before_the_next_submission() {
        let name = "a_copy_bound_again_after_its_memory_changed_is_uploaded_before_the_next_submission";
        let Some(m) = super::super::metal() else {
            println!("SKIPPED {name}: no Metal bridge (MACBOX_METAL_DLL, WINEDLLPATH)");
            return;
        };
        let _queues = QUEUES.lock().unwrap_or_else(|e| e.into_inner());
        const MEM_WRITE_WATCH: u32 = 0x20_0000;
        const RGBA8_UNORM: u32 = 28;
        const LEN: usize = 64 * 64 * 4;
        let (_, desc) = crate::resource::texture_memory(crate::resource::test_texture(64, 64, RGBA8_UNORM, 1)).expect("desc");
        // SAFETY: a fresh write-watched allocation of ours, as the runtime's pools are.
        let mem = unsafe { VirtualAlloc(std::ptr::null(), 1 << 16, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, PAGE_READWRITE) }
            .cast::<u8>();
        assert!(!mem.is_null());
        // SAFETY: inside `mem`; written below only while nothing guards it.
        let texels = unsafe { std::slice::from_raw_parts_mut(mem, LEN) };
        texels.fill(0x11);
        let tex = Arc::new(make(mem as usize, &desc, 0).expect("Metal texture"));
        assert!(add_slot(&tex), "a slot viewing a copy never uploaded waits for its upload");
        let read_back = |stream: &mut Stream| -> Vec<u8> {
            // SAFETY: a fresh allocation of ours.
            let out = unsafe { VirtualAlloc(std::ptr::null(), 1 << 16, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) }.cast::<u8>();
            assert!(!out.is_null());
            let w = m.wrap(out, 1 << 16).expect("wrap");
            stream.download(tex.handle, 0, 0, [0; 3], [64, 64, 1], w.handle, 0, 256, 256 * 64);
            let serial = m.submit(stream).expect("submit");
            assert!(m.wait(serial, std::time::Duration::from_secs(5)) >= serial);
            // SAFETY: the GPU is done with it.
            let bytes = unsafe { std::slice::from_raw_parts(out, LEN) }.to_vec();
            m.release(w.handle);
            // SAFETY: ours, no longer used.
            unsafe { VirtualFree(out.cast(), 0, MEM_RELEASE) };
            bytes
        };
        let frame = 1 << 40;
        let mut stream = Stream::default();
        let staging = refresh_viewed(frame, &mut stream);
        assert_eq!(read_back(&mut stream), vec![0x11; LEN], "the frame's first pass uploads");
        drop(staging);
        assert_eq!(tex.tracked_state.load(Ordering::Relaxed), 1, "write-watched memory is tracked");
        remove_slot(&tex);
        assert!(!add_slot(&tex), "nor one viewing an unchanged copy");
        for (value, unwatched) in [(0x22, false), (0x33, true)] {
            remove_slot(&tex);
            if unwatched {
                drop(tex.take_tracked());
            }
            {
                let _writing = crate::watch::writing(mem as usize, LEN);
                texels.fill(value);
            }
            assert!(add_slot(&tex), "one viewing a copy whose memory changed does (unwatched: {unwatched})");
            let mut stream = Stream::default();
            let staging = refresh_untried(frame, &mut stream);
            assert_eq!(read_back(&mut stream), vec![value; LEN], "bound again in the same frame (unwatched: {unwatched})");
            drop(staging);
        }
        assert_eq!(m.errors(), 0);
        remove_slot(&tex);
        VIEWED.write().unwrap_or_else(|e| e.into_inner()).retain(|e| !Arc::ptr_eq(&e.tex, &tex));
        drop(tex.take_tracked());
        drop(tex);
        // SAFETY: ours, no longer used.
        unsafe { VirtualFree(mem.cast(), 0, MEM_RELEASE) };
    }

    // mac: `MACBOX_TEX_FOLLOW_MIN` on real textures (the rules
    // themselves: `crate::follow_mip`'s tests; heaps and the cache:
    // `crate::descriptor::metal`'s; copy destinations: `crate::list::metal`'s).
    // A pass's effect is read off the subresource hashes it changed: the
    // test memory holds no zeros, so a changed hash is an upload.

    use crate::follow_mip::{self as fm, C, NONE, Path};

    /// Title memory of ours for a test texture, write-watched as the
    /// runtime's pools are.
    struct TestMem(*mut u8, usize);

    impl Drop for TestMem {
        fn drop(&mut self) {
            // SAFETY: ours, no longer used.
            unsafe { VirtualFree(self.0.cast(), 0, MEM_RELEASE) };
        }
    }

    impl TestMem {
        /// Writes `value` over bytes `[from, to)` as the title would (the
        /// trackers holding those pages see it).
        fn write(&self, from: usize, to: usize, value: u8) {
            assert!(from < to && to <= self.1);
            let _writing = crate::watch::writing(self.0 as usize + from, to - from);
            // SAFETY: inside the allocation.
            unsafe { std::slice::from_raw_parts_mut(self.0.add(from), to - from) }.fill(value);
        }
    }

    /// A `width`-square RGBA8 texture of `mips` levels and `layers` slices
    /// (`three`: 3D, that deep; `flags`: the resource's) over memory of ours
    /// holding no zero byte, made as with `MACBOX_TEX_FOLLOW_MIN=follow`
    /// (and a narrowing delay of 0 frames) on this thread.
    fn follow_texture(width: u32, mips: u16, layers: u16, three: bool, flags: u32, follow: bool) -> (Arc<MetalTexture>, TestMem) {
        const RGBA8_UNORM: u32 = 28;
        const MEM_WRITE_WATCH: u32 = 0x20_0000;
        let res = crate::resource::test_texture(u64::from(width), width, RGBA8_UNORM, 0);
        let (_, mut desc) = crate::resource::texture_memory(res).expect("desc");
        desc.mip_levels = mips;
        desc.depth_or_array_size = layers;
        desc.flags = flags;
        if three {
            desc.dimension = TEXTURE_3D;
        }
        let size = crate::resource::texture_layout(&desc).map_or(1 << 16, |l| l.planes[0].layout.size as usize);
        let len = size.next_multiple_of(1 << 16);
        // SAFETY: a fresh allocation of ours.
        let at = unsafe { VirtualAlloc(std::ptr::null(), len, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, PAGE_READWRITE) }.cast::<u8>();
        assert!(!at.is_null());
        // SAFETY: inside it; nothing watches it yet.
        for (i, b) in unsafe { std::slice::from_raw_parts_mut(at, len) }.iter_mut().enumerate() {
            *b = ((i.wrapping_mul(37) ^ (i >> 5)) | 1) as u8;
        }
        fm::force(Some((follow, 0)));
        let t = make(at as usize, &desc, 0).expect("Metal texture");
        (Arc::new(t), TestMem(at, len))
    }

    /// A following texture as `follow_texture` makes it, which must follow.
    fn followed(width: u32, mips: u16, layers: u16) -> (Arc<MetalTexture>, TestMem) {
        let (t, mem) = follow_texture(width, mips, layers, false, 0, true);
        assert!(t.follow, "eligible: {:?}", follow_of(t.target, t.mips, t.kind, &t.spans, t.usage));
        (t, mem)
    }

    /// A descriptor slot of `t` (its counted level in `slot`) gets a view of
    /// `level` (NONE: cleared), as `texture_entry` and the heap do.
    fn view(t: &Arc<MetalTexture>, slot: &mut u8, level: u8, path: Path) {
        if level != NONE {
            note_viewed_mip(t, u32::from(level), path);
        }
        follow_slot(t, *slot, level, crate::diag_uploads::via::OTHER);
        *slot = level;
    }

    fn follow_pass(t: &MetalTexture, frame: u64) -> Vec<u32> {
        test_pass(t, frame)
    }

    fn hashes(t: &MetalTexture) -> Vec<u64> {
        test_hashes(t)
    }

    /// A copy source's pass (`refresh_now`): the mips it uploaded.
    fn follow_copy(t: &MetalTexture, frame: u64) -> Vec<u32> {
        let before = hashes(t);
        drop(t.refresh_now(frame, &mut Stream::default()));
        test_changed(t, &before)
    }

    fn tracker_clean(t: &MetalTexture) -> bool {
        assert_eq!(t.tracked_state.load(Ordering::Relaxed), 1, "write-watched memory is tracked");
        t.tracked.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|tr| tr.clean())
    }

    fn levels(t: &MetalTexture) -> (u8, u8, u8) {
        test_levels(t)
    }

    /// Mip 0's last 64 KiB page (its offset), which must lie past every
    /// coarser mip's bytes (the layout puts the finest level last).
    fn last_page_of_mip0(t: &MetalTexture) -> usize {
        let page = crate::watch::PAGE;
        let (a, b) = t.spans[0];
        let last = (b / page - 1) * page;
        let coarser_end = (1..t.mips as usize).map(|m| t.spans[m].1).max().unwrap_or(0);
        assert!(last >= a && last >= coarser_end, "mip 0's last page holds only mip 0: {:?}", t.spans);
        last
    }

    fn follow_done(t: &Arc<MetalTexture>) {
        test_done(t);
        fm::force(None);
    }

    macro_rules! needs_bridge {
        ($name:expr) => {
            if super::super::metal().is_none() {
                println!("SKIPPED {}: no Metal bridge (MACBOX_METAL_DLL, WINEDLLPATH)", $name);
                return;
            }
        };
    }

    #[test]
    fn follow_min_no_view_uploads_every_level_at_once() {
        needs_bridge!("follow_min_no_view_uploads_every_level_at_once");
        let _queues = QUEUES.lock().unwrap_or_else(|e| e.into_inner());
        let (t, _mem) = followed(512, 4, 1);
        let noview = fm::get(C::FirstNoView);
        assert_eq!(follow_pass(&t, 1), [0, 1, 2, 3], "no view yet: nothing waits, every level goes up");
        assert_eq!(levels(&t), (NONE, 0, 0));
        assert_eq!(fm::get(C::FirstNoView), noview + 1);
        follow_done(&t);
    }

    #[test]
    fn follow_min_view_0_then_3_neither_uploads_nor_watches_mips_0_to_2() {
        needs_bridge!("follow_min_view_0_then_3_neither_uploads_nor_watches_mips_0_to_2");
        let _queues = QUEUES.lock().unwrap_or_else(|e| e.into_inner());
        let (t, mem) = followed(512, 4, 1);
        let mut slot = NONE;
        view(&t, &mut slot, 0, Path::Srv);
        assert_eq!(follow_pass(&t, 1), [0, 1, 2, 3], "the creation view takes every level");
        view(&t, &mut slot, 3, Path::Srv);
        assert!(follow_pass(&t, 2).iter().all(|&m| m >= 3), "the rewrite uploads nothing finer");
        assert_eq!(levels(&t), (3, 3, 3), "held and watched from mip 3");
        let last = last_page_of_mip0(&t);
        let (lo, hi) = t.follow_range(3, t.layout.as_ref().unwrap().size as usize);
        assert!(lo <= t.spans[3].0 && hi >= t.spans[3].1 && hi <= last, "the watch covers mip 3, not mip 0's end");
        mem.write(last, last + crate::watch::PAGE, 0x5a);
        assert!(tracker_clean(&t), "a write to mip 0 does not mark the texture");
        assert_eq!(follow_pass(&t, 3), [] as [u32; 0]);
        let (a3, b3) = t.spans[3];
        mem.write(a3, b3, 0x6b);
        assert!(!tracker_clean(&t), "a write to mip 3 does");
        assert_eq!(follow_pass(&t, 4), [3], "and uploads mip 3 alone");
        follow_done(&t);

        // The same slot rewritten before any pass: the first pass takes mip 3 on.
        let (t, _mem) = followed(512, 4, 1);
        let mut slot = NONE;
        view(&t, &mut slot, 0, Path::Srv);
        view(&t, &mut slot, 3, Path::Srv);
        assert_eq!(follow_pass(&t, 1), [3]);
        assert_eq!(hashes(&t)[..3], [0, 0, 0], "mips 0-2 never uploaded");
        follow_done(&t);
    }

    #[test]
    fn follow_min_several_slots_follow_the_finest_live_view() {
        needs_bridge!("follow_min_several_slots_follow_the_finest_live_view");
        let _queues = QUEUES.lock().unwrap_or_else(|e| e.into_inner());
        // Two live views written before the first upload (slot A at 0, slot
        // B at 3): the first upload plans from 0, not from the last one.
        let (t, _mem) = followed(512, 4, 1);
        let (mut a, mut b) = (NONE, NONE);
        view(&t, &mut a, 0, Path::Srv);
        view(&t, &mut b, 3, Path::Srv);
        assert_eq!(follow_pass(&t, 1), [0, 1, 2, 3], "slot A's mips 0-2 are uploaded");
        assert!(follow_pass(&t, 2).is_empty());
        assert_eq!(levels(&t), (0, 0, 0), "and stay held while A is live: a draw through A samples them");
        // A rewritten to 3: nothing finer is live any more, it narrows.
        view(&t, &mut a, 3, Path::Srv);
        assert!(follow_pass(&t, 3).iter().all(|&m| m >= 3));
        assert_eq!(levels(&t), (3, 3, 3));
        follow_done(&t);

        // After a first upload at 3, slot B gets a view of 1: the slot waits
        // and mips 1-2 go up before the draw; mip 0 not.
        let (t, _mem) = followed(512, 4, 1);
        let (mut a, mut b) = (NONE, NONE);
        view(&t, &mut a, 3, Path::Srv);
        assert_eq!(follow_pass(&t, 1), [3]);
        let pins = fm::get(C::PinOther);
        view(&t, &mut b, 1, Path::Srv);
        assert!(queue_upload(&t), "a slot viewing it waits for the upload");
        assert_eq!(follow_pass(&t, 2), [1, 2]);
        assert_eq!(levels(&t), (1, 1, 1));
        assert!(!queue_upload(&t), "nothing more to wait for");
        // A third slot written at 3 while B (1) is live: a pin, counted.
        let mut c = NONE;
        view(&t, &mut c, 3, Path::Srv);
        assert_eq!(fm::get(C::PinOther), pins + 1);
        assert_eq!(levels(&t).0, 1);
        // B cleared: the finest live view is 3 again.
        view(&t, &mut b, NONE, Path::Srv);
        assert!(follow_pass(&t, 3).iter().all(|&m| m >= 3));
        assert_eq!(levels(&t), (3, 3, 3));
        follow_done(&t);
    }

    #[test]
    fn follow_min_slot_counts_are_read_and_decided_under_one_lock() {
        needs_bridge!("follow_min_slot_counts_are_read_and_decided_under_one_lock");
        let _queues = QUEUES.lock().unwrap_or_else(|e| e.into_inner());
        let (t, _mem) = followed(512, 4, 1);
        let (mut x, mut z) = (NONE, NONE);
        view(&t, &mut z, 3, Path::Srv);
        view(&t, &mut x, 1, Path::Srv);
        assert_eq!(levels(&t).0, 1);
        // Slot X is cleared here while, between this thread's count read and
        // its decision, another thread writes slot Y at level 1: the end
        // state must follow Y (1), not the counts this thread read ({3}).
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let other = t.clone();
        let (b_tx, b_rx) = std::sync::mpsc::channel::<std::thread::JoinHandle<()>>();
        SLOT_HOOK.with(|h| {
            *h.borrow_mut() = Some(Box::new(move || {
                let b = std::thread::spawn(move || {
                    note_viewed_mip(&other, 1, Path::Srv);
                    follow_slot(&other, NONE, 1, crate::diag_uploads::via::OTHER);
                    let _ = done_tx.send(());
                });
                // With the decision under the lock the other write waits for
                // it (timeout); read before the lock, it would land here.
                let _ = done_rx.recv_timeout(std::time::Duration::from_millis(300));
                let _ = b_tx.send(b);
            }));
        });
        follow_slot(&t, x, NONE, crate::diag_uploads::via::OTHER);
        b_rx.recv().expect("the hook ran").join().expect("the other slot write");
        assert_eq!(levels(&t).0, 1, "slot Y's view of 1 is live: the followed level is 1");
        follow_done(&t);
    }

    #[test]
    fn follow_min_a_lowering_during_the_first_upload_is_not_lost() {
        needs_bridge!("follow_min_a_lowering_during_the_first_upload_is_not_lost");
        let _queues = QUEUES.lock().unwrap_or_else(|e| e.into_inner());
        let (t, _mem) = followed(512, 4, 1);
        let mut a = NONE;
        view(&t, &mut a, 3, Path::Srv);
        // The first pass planned (held 3, not yet tried) when a view of 1 comes.
        let (plan, ..) = t.follow_plan(false, false, 4);
        assert_eq!(plan.held, 3);
        let mut b = NONE;
        view(&t, &mut b, 1, Path::Srv);
        assert!(t.needs_mip_upload.load(Ordering::Acquire), "the lowering makes an upload due though the texture was never tried");
        assert!(queue_upload(&t), "and the slot waits");
        // (The first pass itself.)
        assert_eq!(follow_pass(&t, 1), [1, 2, 3]);
        assert_eq!(levels(&t), (1, 1, 1));
        follow_done(&t);
    }

    #[test]
    fn follow_min_default_view_after_srv_3_takes_every_level() {
        needs_bridge!("follow_min_default_view_after_srv_3_takes_every_level");
        let _queues = QUEUES.lock().unwrap_or_else(|e| e.into_inner());
        let (t, _mem) = followed(512, 4, 1);
        let (mut a, mut b) = (NONE, NONE);
        view(&t, &mut a, 3, Path::Srv);
        assert_eq!(follow_pass(&t, 1), [3]);
        view(&t, &mut b, 0, Path::Default);
        assert!(queue_upload(&t));
        assert_eq!(follow_pass(&t, 2), [0, 1, 2]);
        assert_eq!(levels(&t), (0, 0, 0));
        follow_done(&t);
    }

    #[test]
    fn follow_min_copy_source_uploads_every_level_and_keeps_the_held_one() {
        needs_bridge!("follow_min_copy_source_uploads_every_level_and_keeps_the_held_one");
        let _queues = QUEUES.lock().unwrap_or_else(|e| e.into_inner());
        let (t, mem) = followed(512, 4, 1);
        let mut a = NONE;
        view(&t, &mut a, 3, Path::Srv);
        assert_eq!(follow_pass(&t, 1), [3]);
        assert_eq!(follow_copy(&t, 2), [0, 1, 2], "the copy reads every level");
        assert_eq!(levels(&t), (3, 3, 3), "the followed level and the watch stay");
        let last = last_page_of_mip0(&t);
        mem.write(last, last + crate::watch::PAGE, 0x33);
        assert!(tracker_clean(&t), "mip 0 is not watched after the copy either");
        assert!(follow_pass(&t, 3).is_empty());
        assert_eq!(follow_copy(&t, 4), [0], "the next copy rechecks mips 0-2: only mip 0 changed");
        assert_eq!(levels(&t), (3, 3, 3));
        follow_done(&t);
    }

    #[test]
    fn follow_min_rise_then_lower_uploads_what_changed_meanwhile() {
        needs_bridge!("follow_min_rise_then_lower_uploads_what_changed_meanwhile");
        let _queues = QUEUES.lock().unwrap_or_else(|e| e.into_inner());
        let (t, mem) = followed(512, 4, 1);
        let mut a = NONE;
        view(&t, &mut a, 0, Path::Srv);
        assert_eq!(follow_pass(&t, 1), [0, 1, 2, 3]);
        view(&t, &mut a, 2, Path::Srv);
        assert!(follow_pass(&t, 2).iter().all(|&m| m >= 2));
        assert_eq!(levels(&t), (2, 2, 2));
        let last = last_page_of_mip0(&t);
        mem.write(last, last + crate::watch::PAGE, 0x77);
        assert!(tracker_clean(&t), "dropped levels are not watched");
        view(&t, &mut a, 0, Path::Srv);
        assert!(queue_upload(&t));
        assert_eq!(follow_pass(&t, 3), [0], "mip 0 changed while not watched: uploaded; mip 1 did not: kept");
        assert_eq!(levels(&t), (0, 0, 0));
        mem.write(last, last + crate::watch::PAGE, 0x78);
        assert!(!tracker_clean(&t), "and watched again");
        follow_done(&t);
    }

    #[test]
    fn follow_min_alternating_views_do_not_rebuild_the_tracker_until_the_rise_stays() {
        needs_bridge!("follow_min_alternating_views_do_not_rebuild_the_tracker_until_the_rise_stays");
        let _queues = QUEUES.lock().unwrap_or_else(|e| e.into_inner());
        let (t, _mem) = followed(512, 4, 1);
        fm::force(Some((true, 8)));
        let mut a = NONE;
        view(&t, &mut a, 0, Path::Srv);
        assert_eq!(follow_pass(&t, 1), [0, 1, 2, 3]);
        let retracks = fm::get(C::Retrack);
        for frame in 2..10 {
            view(&t, &mut a, if frame % 2 == 0 { 3 } else { 0 }, Path::Srv);
            assert!(follow_pass(&t, frame).is_empty());
        }
        assert_eq!(fm::get(C::Retrack), retracks, "no tracker rebuilt while the views alternate");
        assert_eq!(levels(&t).2, 0, "still watched from 0");
        view(&t, &mut a, 3, Path::Srv);
        for _ in 0..8 {
            crate::frame::advance_for_test();
        }
        assert!(follow_pass(&t, 20).iter().all(|&m| m >= 3));
        assert_eq!(fm::get(C::Retrack), retracks + 1, "narrowed once the rise stayed 8 frames");
        assert_eq!(levels(&t), (3, 3, 3));
        follow_done(&t);
    }

    #[test]
    fn follow_min_batch_pass_does_not_reupload_for_a_neighbours_write() {
        needs_bridge!("follow_min_batch_pass_does_not_reupload_for_a_neighbours_write");
        let _queues = QUEUES.lock().unwrap_or_else(|e| e.into_inner());
        let (a, amem) = followed(512, 4, 1);
        let (b, _bmem) = follow_texture(256, 4, 1, false, 0, false);
        assert!(!b.follow);
        let mut slot = NONE;
        view(&a, &mut slot, 3, Path::Srv);
        // Several textures: `take_dirty_batch`'s batched trackers and takes.
        let batch = |frame: u64| -> (Vec<u32>, Vec<u32>) {
            let (ha, hb) = (hashes(&a), hashes(&b));
            let work = take_dirty_batch(frame, vec![a.clone(), b.clone()], false, false);
            let mut cmds = Vec::new();
            let mut staging = StagingBatch::default();
            for dw in &work {
                dw.tex.detile_dirty(dw, &mut cmds, &mut staging);
            }
            drop(staging.finish());
            (test_changed(&a, &ha), test_changed(&b, &hb))
        };
        assert_eq!(batch(1), (vec![3], vec![0, 1, 2, 3]));
        assert_eq!(levels(&a), (3, 3, 3));
        let last = last_page_of_mip0(&a);
        amem.write(last, last + crate::watch::PAGE, 0x11);
        assert_eq!(batch(2), (vec![], vec![]), "a write to the neighbour's bytes re-uploads nothing");
        let (a3, b3) = a.spans[3];
        amem.write(a3, b3, 0x22);
        assert_eq!(batch(3), (vec![3], vec![]), "a write inside does");
        follow_done(&a);
        test_done(&b);
    }

    #[test]
    fn follow_min_scan_after_a_retrack_sees_writes_to_the_new_tracker() {
        needs_bridge!("follow_min_scan_after_a_retrack_sees_writes_to_the_new_tracker");
        let _queues = QUEUES.lock().unwrap_or_else(|e| e.into_inner());
        let (t, mem) = followed(512, 4, 1);
        let mut a = NONE;
        view(&t, &mut a, 0, Path::Srv);
        assert!(add_slot(&t), "a new texture's slot waits for its upload");
        // Frames not a multiple of 8 (whose scans sweep anyway).
        let base = (1u64 << 40) + 1;
        drop(refresh_viewed(base, &mut Stream::default()));
        assert_eq!(levels(&t), (0, 0, 0));
        // The scan cached the tracker's bit; the slot rewritten to 3 rises,
        // and the narrowing (due at once here) replaces the tracker.
        drop(refresh_viewed(base + 1, &mut Stream::default()));
        view(&t, &mut a, 3, Path::Srv);
        drop(refresh_viewed(base + 2, &mut Stream::default()));
        assert_eq!(levels(&t), (3, 3, 3), "narrowed by the frame's pass");
        let before = hashes(&t);
        let (a3, b3) = t.spans[3];
        mem.write(a3, b3, 0x5c);
        drop(refresh_viewed(base + 3, &mut Stream::default()));
        assert_eq!(test_changed(&t, &before), [3], "the write to the new tracker is seen at the next scan");
        remove_slot(&t);
        follow_done(&t);
    }

    #[test]
    fn follow_min_kinds_targets_xor_and_gpu_written_stay_as_today() {
        needs_bridge!("follow_min_kinds_targets_xor_and_gpu_written_stay_as_today");
        let _queues = QUEUES.lock().unwrap_or_else(|e| e.into_inner());
        use crate::follow_mip::Left;
        let three = follow_texture(64, 4, 4, true, 0, true).0;
        assert!(!three.follow);
        assert_eq!(follow_of(three.target, three.mips, three.kind, &three.spans, three.usage), Err(Left::Kind), "3D");
        let target = follow_texture(64, 4, 1, false, RENDER_TARGET, true).0;
        assert!(!target.follow);
        assert_eq!(follow_of(target.target, target.mips, target.kind, &target.spans, target.usage), Err(Left::Target));
        let one = follow_texture(64, 1, 1, false, 0, true).0;
        assert!(!one.follow);
        assert_eq!(follow_of(one.target, one.mips, one.kind, &one.spans, one.usage), Err(Left::OneMip));
        assert_eq!(follow_of(false, 4, kind::TWO, &[], 0), Err(Left::NoSpans), "an XOR layout has no spans");
        // A following texture the GPU writes stops following.
        let (t, _mem) = followed(512, 4, 1);
        let mut a = NONE;
        view(&t, &mut a, 3, Path::Srv);
        assert_eq!(follow_pass(&t, 1), [3]);
        assert!(trimmed(&t));
        t.gpu_wrote();
        assert!(!trimmed(&t));
        note_viewed_mip(&t, 0, Path::Srv);
        assert_eq!(t.latest.load(Ordering::Relaxed), 3, "no note once GPU-written");
        assert!(follow_pass(&t, 2).is_empty(), "nor uploads");
        follow_done(&t);
    }

    #[test]
    fn follow_min_switch_off_keeps_the_old_rules_on_a_recorded_sequence() {
        needs_bridge!("follow_min_switch_off_keeps_the_old_rules_on_a_recorded_sequence");
        let _queues = QUEUES.lock().unwrap_or_else(|e| e.into_inner());
        // The same sequence of views (one slot), writes, passes and a copy;
        // what each step uploads and `min_viewed_mip` after it.
        let run = |follow: bool| {
            let (t, mem) = follow_texture(512, 4, 1, false, 0, follow);
            assert_eq!(t.follow, follow);
            let mv = |t: &MetalTexture| t.min_viewed_mip.load(Ordering::Relaxed);
            let mut a = NONE;
            let mut out: Vec<(Vec<u32>, u8)> = Vec::new();
            view(&t, &mut a, 3, Path::Srv);
            out.push((follow_pass(&t, 1), mv(&t)));
            view(&t, &mut a, 1, Path::Srv);
            out.push((follow_pass(&t, 2), mv(&t)));
            let last = last_page_of_mip0(&t);
            mem.write(last, last + crate::watch::PAGE, 0x44);
            out.push((follow_pass(&t, 3), mv(&t)));
            view(&t, &mut a, 3, Path::Srv);
            out.push((follow_pass(&t, 4), mv(&t)));
            out.push((follow_copy(&t, 5), mv(&t)));
            view(&t, &mut a, 0, Path::Default);
            out.push((follow_pass(&t, 6), mv(&t)));
            let lv = levels(&t);
            follow_done(&t);
            (out, lv)
        };
        let (old, lv) = run(false);
        let e = |m: &[u32], v: u8| (m.to_vec(), v);
        assert_eq!(old, [e(&[3], 3), e(&[1, 2], 1), e(&[], 1), e(&[], 1), e(&[0], 0), e(&[], 0)]);
        assert_eq!(lv, (NONE, NONE, 0), "nothing of the switch's is touched");
        // With the switch the same sequence follows the views instead.
        let (new, lv) = run(true);
        let steps: Vec<Vec<u32>> = new.into_iter().map(|(m, _)| m).collect();
        assert_eq!(steps[..3], [vec![3], vec![1, 2], vec![]]);
        assert!(steps[3].iter().all(|&m| m >= 3), "the rise back to 3 uploads nothing finer");
        assert_eq!(steps[4], [0], "the copy rechecks mips 0-2: mip 0 was never uploaded, 1-2 did not change");
        assert!(steps[5].is_empty(), "the default view's lowering finds nothing changed");
        assert_eq!(lv.0, 0);
    }

    // mac: `MACBOX_TEX_SKIP_UNNAMED` through the real drains
    // (`refresh_untried`, `refresh_viewed` with and without its sweep).

    /// Frames for the drains: `SWEEP` is a multiple of 8 (the VIEWED sweep
    /// runs), `SCAN` is not.
    const SCAN: u64 = (1 << 41) + 1;
    const SWEEP: u64 = 1 << 41;

    /// A streamed texture's creation: a view of `level` written into a slot
    /// (which waits for the upload) and that slot freed before any drain.
    fn creation(t: &Arc<MetalTexture>, level: u8) {
        let mut slot = NONE;
        view(t, &mut slot, level, Path::Srv);
        assert!(add_slot(t), "the creation slot waits for an upload");
        view(t, &mut slot, NONE, Path::Srv);
        remove_slot(t);
    }

    /// `refresh_untried` in `frame`: the mips whose hashes changed in each of `ts`.
    fn mid_frame_of(ts: &[&Arc<MetalTexture>], frame: u64) -> Vec<u32> {
        let before: Vec<Vec<u64>> = ts.iter().map(|t| hashes(t)).collect();
        drop(refresh_untried(frame, &mut Stream::default()));
        ts.iter().zip(before).flat_map(|(t, b)| test_changed(t, &b)).collect()
    }

    fn full(t: &Arc<MetalTexture>, frame: u64) -> Vec<u32> {
        let before = hashes(t);
        drop(refresh_viewed(frame, &mut Stream::default()));
        test_changed(t, &before)
    }

    fn queued(t: &Arc<MetalTexture>) -> bool {
        UNTRIED.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|u| Arc::ptr_eq(u, t))
    }

    #[test]
    fn skip_unnamed_creation_view_stays_untried_through_both_drains_and_the_sweep() {
        needs_bridge!("skip_unnamed_creation_view_stays_untried_through_both_drains_and_the_sweep");
        let _queues = QUEUES.lock().unwrap_or_else(|e| e.into_inner());
        let (t, _mem) = followed(512, 4, 1);
        fm::force_skip(Some(true));
        let (skips, bytes, full_bytes) = (fm::get(C::Skip), fm::get(C::SkipBytes), fm::get(C::SkipFull));
        creation(&t, 0);
        assert!(queued(&t));
        let before = hashes(&t);
        drop(refresh_untried(SCAN, &mut Stream::default()));
        assert_eq!(test_changed(&t, &before), [] as [u32; 0], "the mid-frame drain leaves it out");
        assert!(!t.tried.load(Ordering::Relaxed) && !queued(&t), "untried, out of the queue");
        assert_eq!(fm::get(C::Skip), skips + 1);
        let (up, all) = t.first_bytes();
        assert_eq!((fm::get(C::SkipBytes) - bytes, fm::get(C::SkipFull) - full_bytes), (up, all), "the bytes its upload would have taken");
        // 512x512 RGBA8, mips 0-3 (the creation view's level 0), every slice wrapped or none watched.
        assert_eq!(all, (512 * 512 + 256 * 256 + 128 * 128 + 64 * 64) * 4);
        assert!(up <= all);
        // The frame's full drain, with the texture queued again (as a
        // narrowing or a second listing would) and in VIEWED: the scan ...
        UNTRIED.lock().unwrap_or_else(|e| e.into_inner()).push(t.clone());
        HAS_UNTRIED.store(true, Ordering::Release);
        assert_eq!(full(&t, SCAN), [] as [u32; 0], "the full drain's queue leaves it out");
        // ... and the sweep.
        UNTRIED.lock().unwrap_or_else(|e| e.into_inner()).push(t.clone());
        HAS_UNTRIED.store(true, Ordering::Release);
        assert_eq!(full(&t, SWEEP), [] as [u32; 0], "so does the VIEWED sweep");
        assert!(hashes(&t).iter().all(|&h| h == 0), "nothing of it was ever uploaded");
        assert!(!t.tried.load(Ordering::Relaxed));
        assert_eq!(fm::get(C::Skip), skips + 1, "counted once");
        assert!(t.skipped_unuploaded());
        fm::force_skip(None);
        follow_done(&t);
    }

    #[test]
    fn skip_unnamed_a_later_view_uploads_from_the_level_it_gives_before_the_draw() {
        needs_bridge!("skip_unnamed_a_later_view_uploads_from_the_level_it_gives_before_the_draw");
        let _queues = QUEUES.lock().unwrap_or_else(|e| e.into_inner());
        for (drain, label) in [(0, "mid-frame"), (1, "full, scan"), (2, "full, sweep")] {
            let (t, _mem) = followed(512, 4, 1);
            fm::force_skip(Some(true));
            creation(&t, 0);
            assert_eq!(mid_frame_of(&[&t], SCAN), [] as [u32; 0]);
            let named = fm::get(C::Named);
            let age0 = fm::get(C::Named0);
            // The real view, a frame later in the title: MostDetailedMip 3 in another slot.
            let mut b = NONE;
            view(&t, &mut b, 3, Path::Srv);
            assert!(add_slot(&t), "{label}: the slot naming it waits for its upload");
            assert_eq!(fm::get(C::Named), named, "{label}: counted at its upload, not at the naming");
            let changed = match drain {
                0 => mid_frame_of(&[&t], SCAN + 2),
                1 => full(&t, SCAN + 2),
                _ => full(&t, SWEEP + 8),
            };
            assert_eq!(fm::get(C::Named), named + 1, "{label}");
            assert_eq!(fm::get(C::Named0), age0 + 1, "{label}: the same frame here");
            assert_eq!(changed, [3], "{label}: uploaded from the followed level, mips 0-2 never");
            assert_eq!(levels(&t), (3, 3, 3), "{label}");
            assert!(t.tried.load(Ordering::Relaxed) && !t.skipped_unuploaded());
            assert!(!queue_upload(&t), "{label}: nothing more to wait for");
            remove_slot(&t);
            fm::force_skip(None);
            follow_done(&t);
        }
    }

    #[test]
    fn skip_unnamed_off_or_without_follow_min_uploads_as_today() {
        needs_bridge!("skip_unnamed_off_or_without_follow_min_uploads_as_today");
        let _queues = QUEUES.lock().unwrap_or_else(|e| e.into_inner());
        // Creation view, slot freed, mid-frame drain; the real view at 3,
        // mid-frame drain; a full drain with its sweep.
        let run = |follow: bool, skip: Option<bool>| {
            let (t, _mem) = follow_texture(512, 4, 1, false, 0, follow);
            fm::force_skip(skip);
            let skips = fm::get(C::Skip);
            creation(&t, 0);
            let mut steps = vec![mid_frame_of(&[&t], SCAN)];
            let mut b = NONE;
            view(&t, &mut b, 3, Path::Srv);
            add_slot(&t);
            steps.push(mid_frame_of(&[&t], SCAN + 2));
            steps.push(full(&t, SWEEP + 8));
            assert_eq!(fm::get(C::Skip), skips, "never skipped");
            remove_slot(&t);
            fm::force_skip(None);
            follow_done(&t);
            steps
        };
        let today: Vec<Vec<u32>> = vec![vec![0, 1, 2, 3], vec![], vec![]];
        assert_eq!(run(true, Some(false)), today, "switch off: the creation view's texture uploads at once");
        assert_eq!(run(true, None), today, "unset");
        assert_eq!(run(false, Some(true)), today, "asked without MACBOX_TEX_FOLLOW_MIN: ignored");
        assert_eq!(run(false, None), today);
    }

    #[test]
    fn skip_unnamed_turning_gpu_written_before_the_upload_is_uploaded_by_the_next_drain() {
        needs_bridge!("skip_unnamed_turning_gpu_written_before_the_upload_is_uploaded_by_the_next_drain");
        let _queues = QUEUES.lock().unwrap_or_else(|e| e.into_inner());
        type Turn = fn(&Arc<MetalTexture>);
        let turns: [(Turn, C, &str); 3] = [
            (|t| note_unordered(t), C::FoundUav, "an unordered-access view"),
            (|t| note_target(t), C::FoundTarget, "a render target"),
            (|t| t.gpu_wrote(), C::FoundCopy, "a GPU write with no upload before"),
        ];
        for (turn, c, label) in turns {
            let (t, _mem) = followed(512, 4, 1);
            fm::force_skip(Some(true));
            creation(&t, 0);
            assert_eq!(mid_frame_of(&[&t], SCAN), [] as [u32; 0]);
            let found = fm::get(c);
            turn(&t);
            assert_eq!(fm::get(c), found + 1, "{label}: found");
            assert!(t.owed() && queued(&t), "{label}: owed its upload, queued");
            assert_eq!(mid_frame_of(&[&t], SCAN + 2), [0, 1, 2, 3], "{label}: the next drain uploads it though GPU-written");
            assert!(!t.owed(), "{label}: once");
            assert!(mid_frame_of(&[&t], SCAN + 4).is_empty());
            fm::force_skip(None);
            follow_done(&t);
        }
    }

    #[test]
    fn skip_unnamed_an_owed_upload_is_not_left_out_by_a_drain_running_meanwhile() {
        needs_bridge!("skip_unnamed_an_owed_upload_is_not_left_out_by_a_drain_running_meanwhile");
        let _queues = QUEUES.lock().unwrap_or_else(|e| e.into_inner());
        let (t, _mem) = followed(512, 4, 1);
        fm::force_skip(Some(true));
        creation(&t, 0);
        assert_eq!(mid_frame_of(&[&t], SCAN), [] as [u32; 0]);
        // A drain runs after the texture was queued as owed and before it
        // is marked GPU-written (no slot names it: live 0).
        let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let (t2, s2) = (t.clone(), seen.clone());
        test_found_hook(Box::new(move || *s2.borrow_mut() = mid_frame_of(&[&t2], SCAN + 2)));
        note_unordered(&t);
        assert_eq!(*seen.borrow(), [0, 1, 2, 3], "the drain meanwhile uploads it, not leaves it out");
        assert!(!t.owed() && t.tried.load(Ordering::Relaxed));
        assert!(mid_frame_of(&[&t], SCAN + 4).is_empty());
        fm::force_skip(None);
        follow_done(&t);
    }

    #[test]
    fn skip_unnamed_a_slot_cleared_before_the_upload_counts_cleared_not_named() {
        needs_bridge!("skip_unnamed_a_slot_cleared_before_the_upload_counts_cleared_not_named");
        let _queues = QUEUES.lock().unwrap_or_else(|e| e.into_inner());
        let (t, _mem) = followed(512, 4, 1);
        fm::force_skip(Some(true));
        let (named, cleared, skips) = (fm::get(C::Named), fm::get(C::Cleared), fm::get(C::Skip));
        creation(&t, 0);
        assert!(mid_frame_of(&[&t], SCAN).is_empty());
        // Named, and the slot cleared again before any drain.
        creation(&t, 3);
        assert!(mid_frame_of(&[&t], SCAN + 2).is_empty(), "left out again");
        assert_eq!(fm::get(C::Cleared), cleared + 1);
        creation(&t, 3);
        assert!(mid_frame_of(&[&t], SCAN + 4).is_empty());
        assert_eq!(fm::get(C::Cleared), cleared + 1, "counted once");
        assert_eq!((fm::get(C::Named), fm::get(C::Skip)), (named, skips + 1), "no upload: not named; one skip");
        fm::force_skip(None);
        follow_done(&t);
    }

    #[test]
    fn skip_unnamed_dropped_never_uploaded_counts_dropped() {
        needs_bridge!("skip_unnamed_dropped_never_uploaded_counts_dropped");
        let _queues = QUEUES.lock().unwrap_or_else(|e| e.into_inner());
        let (t, mem) = followed(512, 4, 1);
        fm::force_skip(Some(true));
        creation(&t, 0);
        assert!(mid_frame_of(&[&t], SCAN).is_empty());
        let (dropped, bytes, want) = (fm::get(C::Dropped), fm::get(C::DroppedBytes), t.first_bytes().0);
        follow_done(&t);
        fm::force_skip(None);
        drop(t);
        drop(mem);
        assert_eq!(fm::get(C::Dropped), dropped + 1);
        assert_eq!(fm::get(C::DroppedBytes), bytes + want);
    }
}
