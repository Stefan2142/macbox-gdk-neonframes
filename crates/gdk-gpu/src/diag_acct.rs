//! mac: the memory account, `MACBOX_DIAG_ACCT=1`
//! (default off). Every 5 s, with the "metal frame summary", one line
//! "memory account" that splits the process's physical footprint into its
//! kernel ledgers and names what we know lies in each, so the part nothing
//! explains is printed as a number (`acct=`). Off: no line, no bridge call,
//! no handle map; the counters below stay (relaxed adds where the objects
//! are made, always on). MiB unless said otherwise; `(+n)` is the change
//! since the run's first account line.
//!
//! Where the ledgers come from (tools/macos/metal-bridge.sh, block "acct";
//! tools/macos/tests/acct.sh shows which ledger each kind of memory lands
//! in, measured on macOS 27.2 under Rosetta):
//!
//! `led=[foot int intc alt altc gfx gfxc gfxnf iokit pnv pnvc pt wired ext reus pv tkm phys id]`:
//! xnu's per-task ledgers (ledger(2), by name): phys_footprint, internal
//! (+_compressed: anonymous pages: malloc, Wine's heaps and virtual memory,
//! the title's memory, a shared MTLBuffer's CPU pages), alternate_accounting
//! (+_compressed: internal pages charged elsewhere: shared MTLBuffer/heap and
//! IOSurface pages), graphics_footprint (+_compressed: Metal: shared buffers
//! and heaps, and all private GPU memory, which is also wired),
//! graphics_nofootprint (Metal memory not charged: freed, kept by the
//! driver), iokit_mapped, purgeable_nonvolatile (+_compress: IOSurfaces,
//! part of a private texture), page_table, wired_mem, external (file pages,
//! not in the footprint), reusable, purgeable_volatile, tkm_private (kernel
//! memory for the task), phys_mem (all resident); `id` = the ledger sum
//! minus phys_footprint (0: the identity below holds; acct.sh asserts it):
//!   foot = int + intc + iokit - alt - altc + pnv + pnvc + pt
//!          + network/media/graphics/neural footprint (+ compressed)
//! `ru=[wired res foot max pageins rd wr]`: proc_pid_rusage(V6):
//! ri_wired_size, ri_resident_size, ri_phys_footprint,
//! ri_lifetime_max_phys_footprint, ri_pageins (count), disk bytes read and
//! written (MiB, since start).
//! `vm=[res comp dev virt regions]`: task_info(TASK_VM_INFO): resident,
//! compressed, device, virtual size, map entries.
//! `mz=[n use alloc top=name:use/alloc ...]`: the macOS malloc zones
//! (malloc_zone_statistics): in use and allocated (held from the system)
//! over all zones, then the 4 largest by allocated.
//! `win=[priv pf ws]`: Wine's PROCESS_MEMORY_COUNTERS_EX (PrivateUsage,
//! PagefileUsage, WorkingSetSize) as Wine reports them; measured under this
//! Wine on macOS: priv reads 0, pf equals the virtual size (`vm virt`), ws
//! the resident size: no Windows-side heap figure exists here. The Windows
//! heaps (HeapAlloc: Rust's allocator, the title's host blocks) are
//! anonymous memory outside the malloc zones (measured: a 128 MiB Vec adds
//! 128 to `int` and 0 to `mz`), so they sit in `anon`'s rest.
//! `mtl=[dev res=main/churn(allocations) bh sb st th rh w cbs mfx]`: Metal:
//! currentAllocatedSize, the residency sets' allocatedSize and counts, the
//! bridge's live bytes in buffer heaps, standalone buffers, standalone
//! textures, texture heaps, render-target heaps, wraps (n/MiB), command
//! buffers in flight, MetalFX scalers/interpolators made.
//! `obj=[rp cp ds smp tex htex view buf hbuf wrap oth]`: objects the bridge
//! handed out and not yet released, by kind (made-released).
//! `shd=[n src dxil linked lib=n/MiB conv=n/MiB ir arch=adds/pending]`:
//! the shader path: containers kept by the layer (`pipeline::SHADERS`) and
//! their source and translated (DXIL) bytes held, linked mesh+pixel pairs,
//! MTLLibrary objects made and their metallib bytes, converter runs and
//! their DXIL bytes in, the bridge's in-memory IR cache entries, archive
//! registrations queued since start / still pending.
//! `buf=[<purpose>=made n/MiB live n/MiB ... sb_rule]`: `Call::NewBuffer`
//! by purpose ([`Purpose`]), made since start and live now; `sb_rule`: live
//! bytes the bridge's size rule puts outside its heaps (> 32 MiB or not a
//! multiple of 64 KiB).
//! `title=[heap phys sec=metal n/MiB file n/MiB held commit=n/MiB direct=n/MiB reserve=n/MiB free=n]`:
//! the title's XMem heap blocks, its live physical pages, the live
//! sections behind them (Metal buffers or pagefile sections), `held` =
//! section bytes minus live pages (freed pages whose section is still
//! held), and XMemVirtualAlloc calls since start: commits, direct Metal
//! reservations, reservations (n/MiB asked; not live), VirtualFree calls.
//! `cache=[dec zdec ds grave wraps tex remade placed views shadow]`: the
//! decode cache's resident bytes (and its zlib part), the DirectStorage
//! scratch pool, the release queue's bytes, wrapped title memory (n/MiB),
//! textures in the layer's map, replaced render targets kept (`REMADE`),
//! placed-texture keys, descriptor view entries, shadow typed buffers.
//! `acct=[foot explained rest gfx=G/expl/rest anon=A/expl/rest pnv pt iokit oldrest]`:
//! `gfx` expl = bh + sb + st + th + rh (what Metal allocated for us);
//! `anon` = int + intc - alt - altc, expl = malloc in use + title heap +
//! decode cache + scratch pool + shader bytes held (wraps of title memory
//! and other title memory are in `anon` but have no resident count: not
//! explained); explained = both; rest = foot - explained; `oldrest` =
//! foot - (dev - w) - decode cache, the residual of ANALIZA-20.
//! `cost=[bridge=us(led/vm/ru/mz/mtl) win=us rust=us]`: this line's reads.
//! `walk=[...]` (only with `MACBOX_DIAG_ACCT_WALK_S=<10..3600>`): the last
//! walk of the whole map by VM tag on a thread of its own: its age (s), ms,
//! regions, longest single call (ms; the map is locked for its length),
//! then the 8 tags with most dirty+swapped bytes `tag:name=dirty+swapped/resident`.

// Off Windows only the text and the account are used (their tests run on
// every host); the counters serve the Windows build.
#![cfg_attr(not(windows), allow(dead_code))]

use std::sync::atomic::{AtomicI64, AtomicU8, Ordering::Relaxed};

/// Levels and totals kept by the layer and gdk-hle (always: one relaxed
/// add where they change; printed only with the switch).
#[derive(Clone, Copy, Debug)]
pub enum G {
    /// The title's XMem heap blocks (gdk-hle `own::HEAP_BYTES`), bytes.
    TitleHeap,
    /// The title's live physical pages (gdk-hle `own::PHYSICAL_BYTES`), bytes.
    TitlePhys,
    /// Live physical-page sections backed by Metal buffers: bytes, count.
    SecMetal,
    SecMetalN,
    /// Live pagefile-backed sections: bytes, count.
    SecFile,
    SecFileN,
    /// The DirectStorage scratch pool's kept bytes.
    DsPool,
    /// Shader containers the layer keeps, their source bytes held and their
    /// translations' DXIL bytes; linked mesh+pixel pairs.
    ShaderN,
    ShaderSrc,
    ShaderDxil,
    Linked,
    /// XMemVirtualAlloc since start (asked, not live): commits, direct
    /// Metal reservations, reservations (bytes, calls); VirtualFree calls.
    VCommit,
    VCommitN,
    VDirect,
    VDirectN,
    VReserve,
    VReserveN,
    VFreeN,
}
const GAUGES: usize = G::VFreeN as usize + 1;
static GAUGE: [AtomicI64; GAUGES] = [const { AtomicI64::new(0) }; GAUGES];

/// Adds `d` to `g` (one relaxed add; always).
#[inline]
pub fn add(g: G, d: i64) {
    GAUGE[g as usize].fetch_add(d, Relaxed);
}

/// `g` now.
pub fn get(g: G) -> i64 {
    GAUGE[g as usize].load(Relaxed)
}

/// Why a `Call::NewBuffer` buffer was made (the callers of
/// `Metal::new_buffer_for`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Purpose {
    /// XMem physical-page sections (`MetalPhysicalHeap`, alias.rs).
    Physical,
    /// Texture upload staging chunks (metal/texture.rs, pooled).
    Staging,
    /// Texture copy-back readback (texback.rs).
    Texback,
    /// 12 -> 16 byte shadow typed buffers (descriptor/metal.rs).
    Shadow,
    /// Rect-list vertex expansion, copy bounces, unwrapped uploads and
    /// readbacks (list/metal.rs).
    Rect,
    Bounce,
    Upload,
    Readback,
    /// Anything else (the tests' buffers).
    #[cfg(test)]
    Other,
}
pub(crate) const PURPOSES: usize = 9;
const PURPOSE_NAMES: [&str; PURPOSES] = [
    "phys", "stg", "tb", "shd", "rect", "bounce", "up", "rb", "other",
];
/// Per purpose: made since start (n, bytes), live now (n, bytes; only with
/// the switch, through the handle map), live bytes outside the bridge's heaps.
static MADE: [[AtomicI64; 2]; PURPOSES] = [const { [const { AtomicI64::new(0) }; 2] }; PURPOSES];
static LIVE: [[AtomicI64; 2]; PURPOSES] = [const { [const { AtomicI64::new(0) }; 2] }; PURPOSES];
static LIVE_SB: AtomicI64 = AtomicI64::new(0);
type HandleMap = std::collections::HashMap<u64, (u8, u64)>;
/// Live buffers by handle (purpose, bytes), only with the switch.
static HANDLES: std::sync::Mutex<Option<HandleMap>> = std::sync::Mutex::new(None);

/// Whether the bridge puts a buffer of `len` bytes outside its 256 MiB heaps
/// (metal-bridge.sh `make_buffer`: heaps take up to 32 MiB in 64 KiB steps).
fn standalone(len: u64) -> bool {
    len > 32 << 20 || !len.is_multiple_of(64 << 10)
}

/// A `Call::NewBuffer` buffer made: counted always; kept in the handle map
/// with the switch.
pub(crate) fn buffer_made(purpose: Purpose, len: u64, handle: u64) {
    let p = purpose as usize;
    MADE[p][0].fetch_add(1, Relaxed);
    MADE[p][1].fetch_add(len as i64, Relaxed);
    if on() {
        LIVE[p][0].fetch_add(1, Relaxed);
        LIVE[p][1].fetch_add(len as i64, Relaxed);
        if standalone(len) {
            LIVE_SB.fetch_add(len as i64, Relaxed);
        }
        HANDLES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert_with(HandleMap::new)
            .insert(handle, (p as u8, len));
    }
}

/// A handle released (`Metal::release`): one relaxed load without the
/// switch; with it, the handle map's lookup.
#[inline]
pub(crate) fn released(handle: u64) {
    if !on() {
        return;
    }
    let gone = HANDLES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_mut()
        .and_then(|m| m.remove(&handle));
    if let Some((p, len)) = gone {
        LIVE[p as usize][0].fetch_sub(1, Relaxed);
        LIVE[p as usize][1].fetch_sub(len as i64, Relaxed);
        if standalone(len) {
            LIVE_SB.fetch_sub(len as i64, Relaxed);
        }
    }
}

/// 0: not read yet, 1: off, 2: on.
static ON: AtomicU8 = AtomicU8::new(0);

/// Whether `MACBOX_DIAG_ACCT=1` (read once).
#[inline]
pub(crate) fn on() -> bool {
    match ON.load(Relaxed) {
        0 => {
            let on = switch_on(std::env::var("MACBOX_DIAG_ACCT").ok().as_deref());
            ON.store(if on { 2 } else { 1 }, Relaxed);
            on
        }
        v => v == 2,
    }
}

fn switch_on(v: Option<&str>) -> bool {
    v == Some("1")
}

/// `MACBOX_DIAG_ACCT_WALK_S`: seconds between walks (10..3600), else none.
fn walk_period(v: Option<&str>) -> Option<u64> {
    v.and_then(|v| v.parse::<u64>().ok())
        .filter(|s| (10..=3600).contains(s))
}

// The bridge's word indices (metal-bridge.sh AL_*, AV_*, AR_*, AM_*, AK_*).
mod ix {
    pub(super) const L_FOOT: usize = 0;
    pub(super) const L_INT: usize = 1;
    pub(super) const L_INTC: usize = 2;
    pub(super) const L_EXT: usize = 3;
    pub(super) const L_REUS: usize = 4;
    pub(super) const L_IOKIT: usize = 5;
    pub(super) const L_ALT: usize = 6;
    pub(super) const L_ALTC: usize = 7;
    pub(super) const L_PT: usize = 8;
    pub(super) const L_WIRED: usize = 9;
    pub(super) const L_PHYS: usize = 10;
    pub(super) const L_PNV: usize = 11;
    pub(super) const L_PNVC: usize = 12;
    pub(super) const L_PV: usize = 13;
    pub(super) const L_NETNV: usize = 15;
    pub(super) const L_NETNVC: usize = 16;
    pub(super) const L_MEDF: usize = 17;
    pub(super) const L_MEDFC: usize = 18;
    pub(super) const L_GFXF: usize = 19;
    pub(super) const L_GFXFC: usize = 20;
    pub(super) const L_GFXNF: usize = 21;
    pub(super) const L_NEUF: usize = 23;
    pub(super) const L_NEUFC: usize = 24;
    pub(super) const L_TKM: usize = 28;
    pub(super) const V_RES: usize = 1;
    pub(super) const V_DEVICE: usize = 3;
    pub(super) const V_COMP: usize = 9;
    pub(super) const V_VIRT: usize = 22;
    pub(super) const V_REGIONS: usize = 23;
    pub(super) const M_DEV: usize = 0;
    pub(super) const M_RES_MAIN: usize = 1;
    pub(super) const M_RES_MAIN_N: usize = 2;
    pub(super) const M_RES_CHURN: usize = 3;
    pub(super) const M_RES_CHURN_N: usize = 4;
    pub(super) const M_IR_CACHE: usize = 5;
    pub(super) const M_LIB_N: usize = 6;
    pub(super) const M_LIB_BYTES: usize = 7;
    pub(super) const M_CONV_N: usize = 8;
    pub(super) const M_CONV_BYTES: usize = 9;
    pub(super) const M_ARCH_PENDING: usize = 10;
    pub(super) const M_ARCH_ADDS: usize = 11;
    pub(super) const M_MFX: usize = 15;
    pub(super) const M_CB_FLIGHT: usize = 16;
    pub(super) const M_WRAP_N: usize = 17;
    pub(super) const M_WRAP_B: usize = 18;
    pub(super) const M_TH_B: usize = 20;
    pub(super) const M_RH_B: usize = 22;
    pub(super) const M_BH_N: usize = 23;
    pub(super) const M_BH_B: usize = 24;
    pub(super) const M_STEX_N: usize = 25;
    pub(super) const M_STEX_B: usize = 26;
    pub(super) const M_SBUF_N: usize = 27;
    pub(super) const M_SBUF_B: usize = 28;
}
const KIND_NAMES: [&str; 11] = [
    "rp", "cp", "ds", "smp", "tex", "htex", "view", "buf", "hbuf", "wrap", "oth",
];

/// What the bridge read (plain words, so the text is tested on any host).
#[derive(Clone, Debug, Default)]
pub(crate) struct Native {
    pub(crate) ok: u64,
    pub(crate) ns: [u64; 5],
    pub(crate) led: Vec<i64>,
    pub(crate) vm: Vec<u64>,
    pub(crate) ru: Vec<u64>,
    pub(crate) mz_n: u64,
    /// Name, in use, allocated.
    pub(crate) mz: Vec<(String, u64, u64)>,
    pub(crate) mtl: Vec<u64>,
    pub(crate) made: Vec<u64>,
    pub(crate) gone: Vec<u64>,
}

/// What the layer counts (read at the line).
#[derive(Clone, Debug, Default)]
pub(crate) struct Layer {
    pub(crate) gauges: Vec<i64>,
    /// Per purpose: made n, made bytes, live n, live bytes.
    pub(crate) purposes: Vec<[i64; 4]>,
    pub(crate) live_sb: i64,
    /// Decode cache resident (all, zlib), scratch pool, release queue,
    /// wrapped bytes, wraps, textures, remade, placed keys, views, shadow.
    pub(crate) dec: u64,
    pub(crate) zdec: u64,
    pub(crate) grave: u64,
    pub(crate) wrapped: u64,
    pub(crate) wraps: u64,
    pub(crate) textures: u64,
    pub(crate) remade: u64,
    pub(crate) placed: u64,
    pub(crate) views: u64,
    pub(crate) shadow: u64,
    /// Wine's PrivateUsage, PagefileUsage, WorkingSetSize (None: refused).
    pub(crate) win: Option<[u64; 3]>,
    /// ns of the Windows read and of the layer's reads.
    pub(crate) win_ns: u64,
    pub(crate) rust_ns: u64,
}

fn mib(b: i64) -> i64 {
    b.div_euclid(1 << 20)
}

fn mibu(b: u64) -> u64 {
    b >> 20
}

/// A ledger word (absent: -1 from the bridge, counted as 0).
fn l(n: &Native, i: usize) -> i64 {
    n.led.get(i).copied().unwrap_or(0).max(0)
}

fn w(v: &[u64], i: usize) -> u64 {
    v.get(i).copied().unwrap_or(0)
}

/// The ledgers' sum that equals phys_footprint (see the module text).
pub(crate) fn ledger_sum(n: &Native) -> i64 {
    use ix::*;
    [
        L_INT, L_INTC, L_IOKIT, L_PNV, L_PNVC, L_PT, L_NETNV, L_NETNVC, L_MEDF, L_MEDFC, L_GFXF,
        L_GFXFC, L_NEUF, L_NEUFC,
    ]
    .iter()
    .map(|&i| l(n, i))
    .sum::<i64>()
        - l(n, L_ALT)
        - l(n, L_ALTC)
}

/// The account's parts (bytes): foot, explained, gfx, gfx explained, anon,
/// anon explained, pnv, pt, iokit, the ANALIZA-20 residual.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Account {
    pub(crate) foot: i64,
    pub(crate) explained: i64,
    pub(crate) gfx: i64,
    pub(crate) gfx_expl: i64,
    pub(crate) anon: i64,
    pub(crate) anon_expl: i64,
    pub(crate) pnv: i64,
    pub(crate) pt: i64,
    pub(crate) iokit: i64,
    pub(crate) oldrest: i64,
}

impl Account {
    pub(crate) fn rest(&self) -> i64 {
        self.foot - self.explained
    }
}

pub(crate) fn account(n: &Native, y: &Layer) -> Account {
    use ix::*;
    let m = |i| w(&n.mtl, i) as i64;
    let g = |g: G| y.gauges.get(g as usize).copied().unwrap_or(0);
    let gfx = l(n, L_GFXF) + l(n, L_GFXFC);
    let gfx_expl = m(M_BH_B) + m(M_SBUF_B) + m(M_STEX_B) + m(M_TH_B) + m(M_RH_B);
    let anon = l(n, L_INT) + l(n, L_INTC) - l(n, L_ALT) - l(n, L_ALTC);
    // In use, not allocated: a zone's allocated bytes include regions never
    // touched (measured under Wine: 86 MiB allocated, 34 in use).
    let mz_use: u64 = n.mz.iter().map(|z| z.1).sum();
    let anon_expl = mz_use as i64
        + g(G::TitleHeap)
        + y.dec as i64
        + g(G::DsPool)
        + g(G::ShaderSrc)
        + g(G::ShaderDxil);
    let foot = l(n, L_FOOT);
    Account {
        foot,
        explained: gfx_expl + anon_expl,
        gfx,
        gfx_expl,
        anon,
        anon_expl,
        pnv: l(n, L_PNV) + l(n, L_PNVC),
        pt: l(n, L_PT),
        iokit: l(n, L_IOKIT),
        oldrest: foot - (m(M_DEV) - m(M_WRAP_B)) - y.dec as i64,
    }
}

/// `v(+change)` in MiB against the first line's `v0`.
fn grown(v: i64, v0: Option<i64>) -> String {
    match v0 {
        Some(v0) => format!("{}({:+})", mib(v), mib(v) - mib(v0)),
        None => format!("{}", mib(v)),
    }
}

/// The line's fields (see the module text); `first`: the run's first
/// account, for the `(+n)` growth in `acct=`.
pub(crate) fn text(n: &Native, y: &Layer, first: Option<&Account>, walk: Option<&str>) -> String {
    use ix::*;
    use std::fmt::Write;
    let mut s = String::new();
    let li = |i| mib(l(n, i));
    let a = account(n, y);
    let _ = write!(
        s,
        "led=[foot={} int={} intc={} alt={} altc={} gfx={} gfxc={} gfxnf={} iokit={} pnv={} pnvc={} pt={} wired={} ext={} \
         reus={} pv={} tkm={} phys={} id={}]",
        li(L_FOOT),
        li(L_INT),
        li(L_INTC),
        li(L_ALT),
        li(L_ALTC),
        li(L_GFXF),
        li(L_GFXFC),
        li(L_GFXNF),
        li(L_IOKIT),
        li(L_PNV),
        li(L_PNVC),
        li(L_PT),
        li(L_WIRED),
        li(L_EXT),
        li(L_REUS),
        li(L_PV),
        li(L_TKM),
        li(L_PHYS),
        mib(ledger_sum(n) - l(n, L_FOOT)),
    );
    if n.ok & 1 == 0 {
        s.push_str("(no ledger)");
    }
    let r = |i| w(&n.ru, i);
    let _ = write!(
        s,
        " ru=[wired={} res={} foot={} max={} pageins={} rd={} wr={}]",
        mibu(r(0)),
        mibu(r(1)),
        mibu(r(2)),
        mibu(r(3)),
        r(4),
        mibu(r(5)),
        mibu(r(6))
    );
    let v = |i| mibu(w(&n.vm, i));
    let _ = write!(
        s,
        " vm=[res={} comp={} dev={} virt={} regions={}]",
        v(V_RES),
        v(V_COMP),
        v(V_DEVICE),
        v(V_VIRT),
        w(&n.vm, V_REGIONS)
    );
    let (use_, alloc) =
        n.mz.iter()
            .fold((0u64, 0u64), |(u, a), z| (u + z.1, a + z.2));
    let mut zones: Vec<&(String, u64, u64)> = n.mz.iter().collect();
    zones.sort_by_key(|z| std::cmp::Reverse(z.2));
    let top: Vec<String> = zones
        .iter()
        .take(4)
        .map(|z| format!("{}:{}/{}", z.0.replace(' ', "_"), mibu(z.1), mibu(z.2)))
        .collect();
    let _ = write!(
        s,
        " mz=[n={} use={} alloc={} top={}]",
        n.mz_n,
        mibu(use_),
        mibu(alloc),
        top.join(",")
    );
    match y.win {
        Some([p, f, ws]) => {
            let _ = write!(s, " win=[priv={} pf={} ws={}]", mibu(p), mibu(f), mibu(ws));
        }
        None => s.push_str(" win=[-]"),
    }
    let m = |i| w(&n.mtl, i);
    let _ = write!(
        s,
        " mtl=[dev={} res={}/{}({}/{}) bh={}/{} sb={}/{} st={}/{} th={} rh={} w={}/{} cbs={} mfx={}]",
        mibu(m(M_DEV)),
        mibu(m(M_RES_MAIN)),
        mibu(m(M_RES_CHURN)),
        m(M_RES_MAIN_N),
        m(M_RES_CHURN_N),
        m(M_BH_N),
        mibu(m(M_BH_B)),
        m(M_SBUF_N),
        mibu(m(M_SBUF_B)),
        m(M_STEX_N),
        mibu(m(M_STEX_B)),
        mibu(m(M_TH_B)),
        mibu(m(M_RH_B)),
        m(M_WRAP_N),
        mibu(m(M_WRAP_B)),
        m(M_CB_FLIGHT),
        m(M_MFX),
    );
    s.push_str(" obj=[");
    for (k, name) in KIND_NAMES.iter().enumerate() {
        let live = w(&n.made, k) as i64 - w(&n.gone, k) as i64;
        let _ = write!(s, "{}{name}={live}", if k == 0 { "" } else { " " });
    }
    s.push(']');
    let g = |g: G| y.gauges.get(g as usize).copied().unwrap_or(0);
    let _ = write!(
        s,
        " shd=[n={} src={} dxil={} linked={} lib={}/{} conv={}/{} ir={} arch={}/{}]",
        g(G::ShaderN),
        mib(g(G::ShaderSrc)),
        mib(g(G::ShaderDxil)),
        g(G::Linked),
        m(M_LIB_N),
        mibu(m(M_LIB_BYTES)),
        m(M_CONV_N),
        mibu(m(M_CONV_BYTES)),
        m(M_IR_CACHE),
        m(M_ARCH_ADDS),
        m(M_ARCH_PENDING),
    );
    s.push_str(" buf=[");
    let mut first_p = true;
    for (p, name) in PURPOSE_NAMES.iter().enumerate() {
        let [mn, mb, ln, lb] = y.purposes.get(p).copied().unwrap_or_default();
        if mn == 0 {
            continue;
        }
        let _ = write!(
            s,
            "{}{name}={mn}/{} live={ln}/{}",
            if first_p { "" } else { " " },
            mib(mb),
            mib(lb)
        );
        first_p = false;
    }
    let _ = write!(
        s,
        "{}sb_rule={}]",
        if first_p { "" } else { " " },
        mib(y.live_sb)
    );
    let held = g(G::SecMetal) + g(G::SecFile) - g(G::TitlePhys);
    let _ = write!(
        s,
        " title=[heap={} phys={} sec=metal {}/{} file {}/{} held={} commit={}/{} direct={}/{} reserve={}/{} free={}]",
        mib(g(G::TitleHeap)),
        mib(g(G::TitlePhys)),
        g(G::SecMetalN),
        mib(g(G::SecMetal)),
        g(G::SecFileN),
        mib(g(G::SecFile)),
        mib(held),
        g(G::VCommitN),
        mib(g(G::VCommit)),
        g(G::VDirectN),
        mib(g(G::VDirect)),
        g(G::VReserveN),
        mib(g(G::VReserve)),
        g(G::VFreeN),
    );
    let _ = write!(
        s,
        " cache=[dec={} zdec={} ds={} grave={} wraps={}/{} tex={} remade={} placed={} views={} shadow={}]",
        mibu(y.dec),
        mibu(y.zdec),
        mib(g(G::DsPool)),
        mibu(y.grave),
        y.wraps,
        mibu(y.wrapped),
        y.textures,
        y.remade,
        y.placed,
        y.views,
        y.shadow,
    );
    let _ = write!(
        s,
        " acct=[foot={} explained={} rest={} gfx={}/{}/{} anon={}/{}/{} pnv={} pt={} iokit={} oldrest={}]",
        grown(a.foot, first.map(|f| f.foot)),
        grown(a.explained, first.map(|f| f.explained)),
        grown(a.rest(), first.map(|f| f.rest())),
        grown(a.gfx, first.map(|f| f.gfx)),
        mib(a.gfx_expl),
        grown(a.gfx - a.gfx_expl, first.map(|f| f.gfx - f.gfx_expl)),
        grown(a.anon, first.map(|f| f.anon)),
        mib(a.anon_expl),
        grown(a.anon - a.anon_expl, first.map(|f| f.anon - f.anon_expl)),
        grown(a.pnv, first.map(|f| f.pnv)),
        grown(a.pt, first.map(|f| f.pt)),
        mib(a.iokit),
        grown(a.oldrest, first.map(|f| f.oldrest)),
    );
    let us = |ns: u64| ns as f64 / 1e3;
    let _ = write!(
        s,
        " cost=[bridge={:.0}us({:.0}/{:.0}/{:.0}/{:.0}/{:.0}) win={:.0}us rust={:.0}us]",
        us(n.ns.iter().sum()),
        us(n.ns[0]),
        us(n.ns[1]),
        us(n.ns[2]),
        us(n.ns[3]),
        us(n.ns[4]),
        us(y.win_ns),
        us(y.rust_ns),
    );
    if let Some(walk) = walk {
        let _ = write!(s, " walk={walk}");
    }
    s
}

/// A VM tag's name where the SDK's mach/vm_statistics.h has one we expect.
fn tag_name(tag: usize) -> &'static str {
    match tag {
        0 => "untagged",
        1 => "malloc",
        2 => "malloc_small",
        3 => "malloc_large",
        4 => "malloc_huge",
        7 => "malloc_tiny",
        8 => "malloc_large_reusable",
        9 => "malloc_large_reused",
        11 => "malloc_nano",
        12 => "malloc_medium",
        21 => "iokit",
        30 => "stack",
        31 => "guard",
        33 => "dylib",
        35 => "unshared_pmap",
        60 => "dyld",
        61 => "dyld_malloc",
        73 => "os_alloc_once",
        74 => "libdispatch",
        88 => "iosurface",
        100 => "ioaccelerator",
        230 => "rosetta",
        231 => "rosetta_thread_context",
        232 => "rosetta_indirect_branch_map",
        233 => "rosetta_return_stack",
        234 => "rosetta_executable_heap",
        235 => "rosetta_user_ldt",
        236 => "rosetta_arena",
        239 => "rosetta_10",
        _ => "",
    }
}

/// `walk=[age= ms= regions= maxcall= tag:name=dirty+swapped/resident ...]`
/// from a walk's per-tag words (virtual, resident, dirty, swapped, regions).
pub(crate) fn walk_text(
    age_s: u64,
    ns: u64,
    regions: u64,
    max_call_ns: u64,
    tags: &[[u64; 5]],
) -> String {
    use std::fmt::Write;
    let mut order: Vec<usize> = (0..tags.len()).filter(|&t| tags[t][4] != 0).collect();
    order.sort_by_key(|&t| std::cmp::Reverse(tags[t][2] + tags[t][3]));
    let mut s = format!(
        "[age={age_s} ms={:.0} regions={regions} maxcall={:.1}",
        ns as f64 / 1e6,
        max_call_ns as f64 / 1e6
    );
    for &t in order.iter().take(8) {
        let name = tag_name(t);
        let _ = write!(
            s,
            " {t}{}{}={}/{}",
            if name.is_empty() { "" } else { ":" },
            name,
            mibu(tags[t][2] + tags[t][3]),
            mibu(tags[t][1])
        );
    }
    s.push(']');
    s
}

#[cfg(windows)]
pub(crate) use run::{Window, line, start};

#[cfg(windows)]
mod run {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    use super::{Account, GAUGES, LIVE, LIVE_SB, Layer, MADE, Native, PURPOSES, walk_period};
    use crate::metal::bridge::{self, AcctReadArgs, AcctWalkArgs, Call};

    /// The last walk: when, its ns, regions, longest call, per-tag words.
    type Walk = (Instant, u64, u64, u64, Vec<[u64; 5]>);
    static WALK: Mutex<Option<Walk>> = Mutex::new(None);

    /// With the switch, after the bridge's ABI check: says so, and starts
    /// the walk thread with `MACBOX_DIAG_ACCT_WALK_S`.
    pub(crate) fn start() {
        if !super::on() {
            return;
        }
        let period = walk_period(std::env::var("MACBOX_DIAG_ACCT_WALK_S").ok().as_deref());
        tracing::info!(
            walk_s = period.unwrap_or(0),
            "memory account on (MACBOX_DIAG_ACCT=1): a \"memory account\" line with every 5 s summary \
             (legend: crates/gdk-gpu/src/diag_acct.rs); walk of the map by VM tag {}",
            if period.is_some() {
                "on its own thread (MACBOX_DIAG_ACCT_WALK_S)"
            } else {
                "off (MACBOX_DIAG_ACCT_WALK_S unset)"
            }
        );
        let Some(period) = period else { return };
        let Some(b) = bridge::shared() else { return };
        let _ = std::thread::Builder::new()
            .name("macbox acct walk".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(Duration::from_secs(period));
                    let mut a = Box::<AcctWalkArgs>::default();
                    // SAFETY: the entry's struct; the ABI was checked at init.
                    unsafe { b.call(Call::AcctWalk, &mut *a) };
                    if a.ok != 0 {
                        *WALK.lock().unwrap_or_else(|e| e.into_inner()) = Some((
                            Instant::now(),
                            a.ns,
                            a.regions,
                            a.max_call_ns,
                            a.tag.to_vec(),
                        ));
                    }
                }
            });
    }

    /// The bridge's read (`None` before the bridge's ABI check).
    pub(crate) fn native() -> Option<Native> {
        if !bridge::ABI_OK.load(std::sync::atomic::Ordering::Acquire) {
            return None;
        }
        let b = bridge::shared()?;
        let mut a = Box::<AcctReadArgs>::default();
        // SAFETY: the entry's struct; the ABI was checked at init.
        unsafe { b.call(Call::AcctRead, &mut *a) };
        let n = (a.mz_n as usize).min(a.mz.len());
        Some(Native {
            ok: a.ok,
            ns: a.ns,
            led: a.led.to_vec(),
            vm: a.vm.to_vec(),
            ru: a.ru.to_vec(),
            mz_n: a.mz_n,
            mz: (0..n)
                .map(|i| (bridge::text(&a.mz_name[i]), a.mz[i][0], a.mz[i][1]))
                .collect(),
            mtl: a.mtl.to_vec(),
            made: a.made.to_vec(),
            gone: a.gone.to_vec(),
        })
    }

    /// Wine's PROCESS_MEMORY_COUNTERS_EX: PrivateUsage, PagefileUsage,
    /// WorkingSetSize.
    fn win() -> Option<[u64; 3]> {
        use windows_sys::Win32::System::ProcessStatus::{
            K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
        };
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        // SAFETY: plain struct of integers.
        let mut c: PROCESS_MEMORY_COUNTERS_EX = unsafe { std::mem::zeroed() };
        c.cb = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        // SAFETY: our process and a struct of the size given.
        let ok = unsafe {
            K32GetProcessMemoryInfo(
                GetCurrentProcess(),
                (&raw mut c).cast::<PROCESS_MEMORY_COUNTERS>(),
                c.cb,
            )
        };
        (ok != 0).then_some([
            c.PrivateUsage as u64,
            c.PagefileUsage as u64,
            c.WorkingSetSize as u64,
        ])
    }

    /// The layer's counters now.
    pub(crate) fn layer() -> Layer {
        let t = Instant::now();
        let ld = |a: &std::sync::atomic::AtomicI64| a.load(std::sync::atomic::Ordering::Relaxed);
        let ds = &crate::diag_ds::CACHE;
        let (wrapped, wraps, ..) = crate::metal::memory::counts();
        let (textures, remade) = crate::metal::texture::acct_counts();
        let mut y = Layer {
            gauges: (0..GAUGES)
                .map(|i| super::GAUGE[i].load(std::sync::atomic::Ordering::Relaxed))
                .collect(),
            purposes: (0..PURPOSES)
                .map(|p| {
                    [
                        ld(&MADE[p][0]),
                        ld(&MADE[p][1]),
                        ld(&LIVE[p][0]),
                        ld(&LIVE[p][1]),
                    ]
                })
                .collect(),
            live_sb: ld(&LIVE_SB),
            dec: ds.get(crate::diag_ds::CACHE_RESIDENT_BYTES),
            zdec: ds.get(crate::diag_ds::CACHE_ZLIB_RESIDENT_BYTES),
            grave: crate::metal::memory::queued_bytes(),
            wrapped,
            wraps: wraps as u64,
            textures: textures as u64,
            remade: remade as u64,
            placed: crate::resource::placed_count() as u64,
            views: crate::descriptor::views_len() as u64,
            shadow: crate::descriptor::metal::shadow_typed_count() as u64,
            ..Default::default()
        };
        y.rust_ns = t.elapsed().as_nanos() as u64;
        let t = Instant::now();
        y.win = win();
        y.win_ns = t.elapsed().as_nanos() as u64;
        y
    }

    /// The 5-second line's state: the run's first account.
    #[derive(Default)]
    pub(crate) struct Window {
        first: Option<Account>,
    }

    /// The "memory account" fields now (`None` when off or before the bridge).
    pub(crate) fn line(win: &mut Window) -> Option<String> {
        if !super::on() {
            return None;
        }
        let n = native()?;
        let y = layer();
        let walk = WALK.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(
            |(at, ns, regions, max, tags)| {
                super::walk_text(at.elapsed().as_secs(), *ns, *regions, *max, tags)
            },
        );
        let text = super::text(&n, &y, win.first.as_ref(), walk.as_deref());
        if win.first.is_none() {
            win.first = Some(super::account(&n, &y));
        }
        Some(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn native() -> Native {
        let mut led = vec![0i64; 30];
        // foot = int + intc + iokit - alt - altc + pnv + pnvc + pt + gfx + gfxc
        led[ix::L_INT] = 10_000 << 20;
        led[ix::L_INTC] = 1_000 << 20;
        led[ix::L_IOKIT] = 1 << 20;
        led[ix::L_ALT] = 4_000 << 20;
        led[ix::L_ALTC] = 0;
        led[ix::L_PNV] = 200 << 20;
        led[ix::L_PT] = 300 << 20;
        led[ix::L_GFXF] = 20_000 << 20;
        led[ix::L_GFXFC] = 500 << 20;
        led[ix::L_WIRED] = 15_000 << 20;
        led[ix::L_FOOT] = ledger_sum(&Native {
            led: led.clone(),
            ..Default::default()
        });
        led[14] = -1;
        let mut mtl = vec![0u64; 29];
        mtl[ix::M_DEV] = 26_000 << 20;
        mtl[ix::M_WRAP_N] = 900;
        mtl[ix::M_WRAP_B] = 6_000 << 20;
        mtl[ix::M_BH_N] = 6;
        mtl[ix::M_BH_B] = 1_536 << 20;
        mtl[ix::M_SBUF_N] = 3;
        mtl[ix::M_SBUF_B] = 4_680 << 20;
        mtl[ix::M_STEX_N] = 40_000;
        mtl[ix::M_STEX_B] = 13_000 << 20;
        let mut made = vec![0u64; 11];
        let gone = vec![1u64; 11];
        made[0] = 5000;
        made[1] = 2001;
        Native {
            ok: 31,
            ns: [400, 600, 700, 3000, 9000],
            led,
            vm: vec![0; 25],
            ru: vec![
                15_000 << 20,
                16_000 << 20,
                33_000 << 20,
                34_000 << 20,
                7,
                1 << 30,
                2 << 20,
            ],
            mz_n: 3,
            mz: vec![
                ("DefaultMallocZone".into(), 900 << 20, 1_200 << 20),
                ("MallocHelperZone".into(), 10 << 20, 20 << 20),
                ("QuartzCore".into(), 1 << 20, 2 << 20),
            ],
            mtl,
            made,
            gone,
        }
    }

    fn layer() -> Layer {
        let mut gauges = vec![0i64; GAUGES];
        gauges[G::TitleHeap as usize] = 100 << 20;
        gauges[G::TitlePhys as usize] = 4_000 << 20;
        gauges[G::SecMetal as usize] = 4_600 << 20;
        gauges[G::SecMetalN as usize] = 3;
        gauges[G::ShaderN as usize] = 12_000;
        gauges[G::ShaderSrc as usize] = 300 << 20;
        gauges[G::ShaderDxil as usize] = 200 << 20;
        let mut purposes = vec![[0i64; 4]; PURPOSES];
        purposes[Purpose::Physical as usize] = [3, 4_600 << 20, 3, 4_600 << 20];
        Layer {
            gauges,
            purposes,
            live_sb: 4_600 << 20,
            dec: 3_000 << 20,
            win: None,
            ..Default::default()
        }
    }

    #[test]
    fn the_switch_is_on_only_for_1_and_the_walk_needs_a_period_in_bounds() {
        assert!(switch_on(Some("1")));
        for v in [None, Some("0"), Some(""), Some("yes"), Some("2")] {
            assert!(!switch_on(v), "{v:?}");
        }
        assert_eq!(walk_period(Some("60")), Some(60));
        for v in [None, Some("0"), Some("9"), Some("3601"), Some("x")] {
            assert_eq!(walk_period(v), None, "{v:?}");
        }
    }

    #[test]
    fn the_account_splits_the_footprint_by_ledger() {
        let n = native();
        let a = account(&n, &layer());
        assert_eq!(ledger_sum(&n), n.led[ix::L_FOOT]);
        assert_eq!(
            mib(a.foot),
            10_000 + 1_000 + 1 - 4_000 + 200 + 300 + 20_000 + 500
        );
        assert_eq!(mib(a.gfx), 20_500);
        assert_eq!(mib(a.gfx_expl), 1_536 + 4_680 + 13_000);
        assert_eq!(mib(a.anon), 7_000);
        // malloc in use + title heap + decode cache + shader bytes
        assert_eq!(mib(a.anon_expl), 911 + 100 + 3_000 + 300 + 200);
        assert_eq!(a.rest(), a.foot - a.gfx_expl - a.anon_expl);
        assert_eq!(mib(a.oldrest), mib(a.foot) - (26_000 - 6_000) - 3_000);
    }

    #[test]
    fn the_line_names_every_part() {
        let n = native();
        let y = layer();
        let t = text(&n, &y, None, None);
        assert!(t.starts_with("led=[foot=28001 int=10000 intc=1000 alt=4000 altc=0 gfx=20000 gfxc=500 gfxnf=0 iokit=1 pnv=200"), "{t}");
        assert!(t.contains(" id=0]"), "{t}");
        assert!(
            t.contains(" ru=[wired=15000 res=16000 foot=33000 max=34000 pageins=7 rd=1024 wr=2]"),
            "{t}"
        );
        assert!(t.contains(" mz=[n=3 use=911 alloc=1222 top=DefaultMallocZone:900/1200,MallocHelperZone:10/20,QuartzCore:1/2]"), "{t}");
        assert!(t.contains(" win=[-]"), "{t}");
        assert!(t.contains(" bh=6/1536 sb=3/4680 st=40000/13000 "), "{t}");
        assert!(t.contains(" obj=[rp=4999 cp=2000 ds=-1 "), "{t}");
        assert!(
            t.contains(" buf=[phys=3/4600 live=3/4600 sb_rule=4600]"),
            "{t}"
        );
        assert!(
            t.contains(" title=[heap=100 phys=4000 sec=metal 3/4600 file 0/0 held=600 "),
            "{t}"
        );
        assert!(t.contains(" cache=[dec=3000 "), "{t}");
        assert!(t.contains(" acct=[foot=28001 explained=23727 rest=4274 gfx=20500/19216/1284 anon=7000/4511/2489 pnv=200 pt=300 iokit=1 oldrest=5001]"), "{t}");
        assert!(
            t.contains(" cost=[bridge=14us(0/1/1/3/9) win=0us rust=0us]"),
            "{t}"
        );
        assert!(!t.contains("walk="), "{t}");
        // Against a first account: the growth in brackets.
        let first = account(&n, &y);
        let mut y2 = y.clone();
        y2.gauges[G::ShaderSrc as usize] += 1_000 << 20;
        let t2 = text(&n, &y2, Some(&first), Some("[age=1]"));
        assert!(
            t2.contains(" acct=[foot=28001(+0) explained=24727(+1000) rest=3274(-1000) "),
            "{t2}"
        );
        assert!(t2.ends_with(" walk=[age=1]"), "{t2}");
    }

    #[test]
    fn the_walk_names_the_largest_tags() {
        let mut tags = vec![[0u64; 5]; 256];
        tags[0] = [10 << 30, 3 << 30, 2 << 30, 1 << 30, 500];
        tags[100] = [8 << 30, 8 << 30, 8 << 30, 0, 40];
        tags[230] = [1 << 30, 100 << 20, 100 << 20, 0, 3];
        tags[77] = [1 << 20, 0, 0, 0, 1];
        let t = walk_text(12, 85_000_000, 544, 6_100_000, &tags);
        assert_eq!(
            t,
            "[age=12 ms=85 regions=544 maxcall=6.1 100:ioaccelerator=8192/8192 0:untagged=3072/3072 230:rosetta=100/100 77=0/0]"
        );
    }

    /// Off: no line and no bridge call (under Wine).
    #[cfg(windows)]
    #[test]
    fn acct_off_prints_nothing() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let was = ON.swap(1, Relaxed);
        let mut w = Window::default();
        assert_eq!(line(&mut w), None);
        released(12345);
        ON.store(was, Relaxed);
    }

    #[cfg(windows)]
    static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Median and max of `n` timed runs of `f`, in us.
    #[cfg(windows)]
    fn time_it(n: usize, mut f: impl FnMut()) -> (f64, f64) {
        let mut v: Vec<u128> = (0..n)
            .map(|_| {
                let t = std::time::Instant::now();
                f();
                t.elapsed().as_nanos()
            })
            .collect();
        v.sort_unstable();
        (v[n / 2] as f64 / 1e3, v[n - 1] as f64 / 1e3)
    }

    /// Through the real bridge under Wine/Rosetta (says SKIPPED without
    /// it): every reader works and its values are plausible, the ledger
    /// identity holds, the line prints; then where 128 MiB of each kind of
    /// our memory lands (a VirtualAlloc written, a Rust Vec written, a
    /// Metal buffer by purpose written) and what each read costs.
    #[cfg(windows)]
    #[test]
    fn acct_through_the_bridge_under_wine() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let Some(m) = crate::metal::metal() else {
            println!("acct_through_the_bridge_under_wine: SKIPPED (no Metal bridge)");
            return;
        };
        let was = ON.swap(2, Relaxed);
        let n = run::native().expect("bridge");
        assert_eq!(n.ok, 31, "{n:?}");
        assert!(
            l(&n, ix::L_FOOT) > 64 << 20 && l(&n, ix::L_INT) > 0 && l(&n, ix::L_PT) > 0,
            "{n:?}"
        );
        assert!(
            (ledger_sum(&n) - l(&n, ix::L_FOOT)).abs() < 1 << 20,
            "identity: {n:?}"
        );
        assert!(n.mz_n > 0 && n.mz.iter().any(|z| z.1 > 0), "{n:?}");
        assert!(w(&n.mtl, ix::M_DEV) > 0, "{n:?}");
        let y = run::layer();
        // Wine on macOS: PrivateUsage reads 0 (measured); the working set is resident.
        assert!(y.win.is_some_and(|[_, _, ws]| ws > 0), "{y:?}");
        let mut win = Window::default();
        let first = run::line(&mut win).expect("on");
        println!("memory account (first): {first}");
        assert!(
            first.starts_with("led=[foot=")
                && first.contains(" id=0]")
                && first.contains(" acct=[foot="),
            "{first}"
        );

        // Where each kind lands: (what, ledger deltas in MiB).
        const LEN: usize = 128 << 20;
        let snap = || run::native().expect("bridge");
        let show = |what: &str, a: &Native, b: &Native| {
            let d = |i| mib(l(b, i) - l(a, i));
            let zones = |n: &Native| n.mz.iter().map(|z| z.2).sum::<u64>() as i64;
            println!(
                "{what:<38} foot={:+} int={:+} alt={:+} gfx={:+} pnv={:+} wired={:+} iokit={:+} zones(alloc)={:+}",
                d(ix::L_FOOT),
                d(ix::L_INT),
                d(ix::L_ALT),
                d(ix::L_GFXF),
                d(ix::L_PNV),
                d(ix::L_WIRED),
                d(ix::L_IOKIT),
                mib(zones(b) - zones(a)),
            );
            [
                d(ix::L_FOOT),
                d(ix::L_INT),
                d(ix::L_ALT),
                d(ix::L_GFXF),
                mib(zones(b) - zones(a)),
            ]
        };
        let touch = |p: *mut u8, len: usize| {
            for i in (0..len).step_by(4096) {
                // SAFETY: inside the caller's live, writable block.
                unsafe { p.add(i).write_volatile(1) };
            }
        };
        {
            use windows_sys::Win32::System::Memory::{
                MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree,
            };
            let a = snap();
            // SAFETY: a fresh private region of ours.
            let p = unsafe {
                VirtualAlloc(
                    std::ptr::null(),
                    LEN,
                    MEM_RESERVE | MEM_COMMIT,
                    PAGE_READWRITE,
                )
            }
            .cast::<u8>();
            assert!(!p.is_null());
            touch(p, LEN);
            let d = show("VirtualAlloc 128 MiB, written", &a, &snap());
            assert!(d[0] >= 120 && d[1] >= 120 && d[4] < 8, "{d:?}");
            // SAFETY: ours.
            unsafe { VirtualFree(p.cast(), 0, MEM_RELEASE) };
        }
        {
            let a = snap();
            let mut v = vec![0u8; LEN];
            touch(v.as_mut_ptr(), LEN);
            let d = show("Rust Vec (Wine heap) 128 MiB, written", &a, &snap());
            assert!(d[0] >= 120 && d[1] >= 120 && d[4] < 8, "{d:?}");
            drop(v);
        }
        {
            let a = snap();
            let y0 = run::layer();
            let b = m.new_buffer_for(LEN, Purpose::Physical).expect("buffer");
            touch(b.cpu as *mut u8, LEN);
            let d = show("Metal buffer 128 MiB (phys), written", &a, &snap());
            let y1 = run::layer();
            let p = Purpose::Physical as usize;
            assert_eq!(y1.purposes[p][2] - y0.purposes[p][2], 1);
            assert_eq!(y1.purposes[p][3] - y0.purposes[p][3], LEN as i64);
            assert!(d[0] >= 120 && d[3] >= 120, "{d:?}");
            m.release(b.handle);
            assert_eq!(run::layer().purposes[p][3], y0.purposes[p][3]);
        }

        // Cost of each read (200 each; the line's own parts).
        let (nm, nx) = time_it(200, || drop(run::native()));
        let (lm, lx) = time_it(200, || drop(run::layer()));
        let (tm, tx) = time_it(50, || drop(run::line(&mut win)));
        let last = run::line(&mut win).expect("on");
        println!(
            "cost (us, median/max): bridge read {nm:.1}/{nx:.1}, layer read (incl. win) {lm:.1}/{lx:.1}, whole line {tm:.1}/{tx:.1}"
        );
        println!("memory account (last): {last}");
        // One walk of the whole map (the thread's read, timed here).
        let b = crate::metal::bridge::shared().expect("bridge");
        let mut a = Box::<crate::metal::bridge::AcctWalkArgs>::default();
        let t = std::time::Instant::now();
        // SAFETY: the entry's struct.
        unsafe { b.call(crate::metal::bridge::Call::AcctWalk, &mut *a) };
        let ms = t.elapsed().as_secs_f64() * 1e3;
        assert!(a.ok != 0 && a.regions > 0);
        println!(
            "walk: {ms:.1} ms {}",
            walk_text(0, a.ns, a.regions, a.max_call_ns, &a.tag)
        );
        ON.store(was, Relaxed);
    }

    #[test]
    fn standalone_follows_the_bridge_s_size_rule() {
        assert!(!standalone(32 << 20));
        assert!(!standalone(64 << 10));
        assert!(standalone((32 << 20) + (64 << 10)));
        assert!(standalone(4096));
    }
}
