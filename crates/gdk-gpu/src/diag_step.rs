//! mac: slow steps and BUILDING's histograms. Both
//! need the stopwatch timers (`MACBOX_METAL_STATS=1`, `crate::diag_time`)
//! and are off by default.
//!
//! # Slow steps (`MACBOX_DIAG_STEPS=1`)
//!
//! A probe sits on every timed lock hold (BUILDING as reader and writer,
//! PHYSICAL, the guard lock as writer outside the fault handler, the views
//! lock as writer) and on the long steps (`diag_time::probed`: the map
//! call's unmap, remapped and wrap steps, `title_memory_remapped`,
//! `Tracked::drop_many`, `unwrap_deferred(_batch)`, `wrap_slice`, the upload
//! pass's detach). One that lasts `MACBOX_DIAG_STEP_MS` (5) or more becomes
//! a record in a bounded lock-free ring; the present reads it every frame
//! and writes at most `MACBOX_DIAG_STEP_LINES` (40) lines a frame, on the
//! report thread:
//!
//! ```text
//! metal slow step kind=hold|step site=<slot> thread=<id> name=<name> wall_ms= cpu_ms= cpu_stale_ms= exc= exc_ms= level= phases=[<slot>=<ms>/<n> ...]
//! ```
//!
//! - `wall_ms`: the hold or step; `cpu_ms`: this thread's processor time
//!   in it (the bridge's `thread_cpu`; the reading at the start may be up to
//!   `cpu_stale_ms` older than the start, and that much of the thread's
//!   time before it is counted in); `wall - cpu` is time off the processor.
//! - `exc` / `exc_ms`: entries into our exception handler on this thread
//!   during it, and their time (`exc_ms=?` without the gap tracker, which
//!   times the handler). Their time is inside `cpu_ms` only for the part
//!   the thread ran.
//! - `phases`: the timed slots (`diag_time::PHASE`: lock waits and holds,
//!   bridge calls, title memory, write watch, XMem, GPU waits) that ran on
//!   this thread inside it, ms and calls, the 8 longest; nested ones are
//!   listed too (a wait inside a step inside the hold). `phases~=` marks a
//!   list made without the snapshot of a deeply nested probe (an upper
//!   bound per phase). Not the step's own slot.
//! - Context switches: neither Wine nor macOS gives a thread's own counts
//!   without a server round trip (Wine's thread information comes from
//!   wineserver; macOS keeps per-thread switch counts out of
//!   `thread_info`), so none is given. `vm=` (below) has the process's.
//!
//! The long-frame line gets `slow=<records in the frame>`; the 5-second
//! "metal diag timers" line `slow=[n= shown= more= lost=]`.
//!
//! `vm=[...]` (the long-frame line: the frame's; the 5-second line: the
//! window's totals): the process's page faults, page-ins, copy-on-write
//! faults and context switches (`task_info(TASK_EVENTS_INFO)`), and the
//! machine's page-ins, decompressions, compressions and swap-ins
//! (`host_statistics64(HOST_VM_INFO64)`), one bridge call per present.
//!
//! Cost with the switch off: one relaxed load per probe and per `add_ticks`
//! (the switch). On: per probe start a thread-local access and, at most
//! once a millisecond per thread, one bridge call (the processor time, as
//! the long-hold lines already do); nested probes copy their thread's
//! open phases (usually a few entries). Per phase-slot `add_ticks` one
//! thread-local access. A slow step: one bridge call (processor time) and
//! a ring record; the line is made on the report thread.
//!
//! # BUILDING's histograms (`MACBOX_DIAG_BUILDING_HIST=1`)
//!
//! Per frame (the long-frame line) and per window (the 5-second line),
//! `bhist=[pump=a/b/c/d/e sync=… mirror=… other=… w_hold=… w_wait=…
//! overtook=sum/n/max]`: counts of reader holds per site, of writer holds
//! and of contended writer waits, in buckets <10 µs, <100 µs, <1 ms, <5 ms,
//! ≥5 ms; `overtook`: readers that took BUILDING while a writer waited
//! (summed over the waits, the number of waits, the most in one). The
//! hand-off is the slot `lock.building_w.handoff`: of a contended writer
//! wait, from the lock's last release by anyone to this writer's
//! acquisition (so a wait whose last reader left long before the writer
//! got in has a long hand-off). Cost: per BUILDING acquisition one shared
//! atomic add (readers), per release one clock read and one shared store,
//! per bucket one atomic add.

// Off Windows the present's side has no callers (tests only).
#![cfg_attr(not(windows), allow(dead_code))]

use std::cell::Cell;
use std::sync::atomic::Ordering::{Acquire, Relaxed, Release};
use std::sync::atomic::{AtomicU64, fence};

use crate::diag_time::{NAMES, SLOTS, Slot};

/// A probe's kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    /// A timed step (`diag_time::probed`).
    Step = 0,
    /// A timed lock hold.
    Hold = 1,
}

/// The threshold (ticks; `u64::MAX` until configured) and in ms (`f64`
/// bits; 0: not read from the environment yet).
static STEP_TICKS: AtomicU64 = AtomicU64::new(u64::MAX);
static STEP_MS: AtomicU64 = AtomicU64::new(0);
/// The histograms' bucket bounds in ticks: 10 µs, 100 µs, 1 ms, 5 ms.
static BOUNDS: [AtomicU64; 4] = [const { AtomicU64::new(u64::MAX) }; 4];

/// Sets the thresholds in ticks from `ns_per_tick` (and reads
/// `MACBOX_DIAG_STEP_MS` the first time).
pub(crate) fn configure(ns_per_tick: f64) {
    if !(ns_per_tick.is_finite() && ns_per_tick > 0.0) {
        return;
    }
    if STEP_MS.load(Relaxed) == 0 {
        let ms = std::env::var("MACBOX_DIAG_STEP_MS")
            .ok()
            .and_then(|v| v.trim().parse::<f64>().ok());
        let ms = ms.filter(|m| m.is_finite() && *m > 0.0).unwrap_or(5.0);
        STEP_MS.store(ms.to_bits(), Relaxed);
    }
    let ms = f64::from_bits(STEP_MS.load(Relaxed));
    STEP_TICKS.store(((ms * 1e6 / ns_per_tick) as u64).max(1), Relaxed);
    for (b, us) in BOUNDS.iter().zip([10.0, 100.0, 1000.0, 5000.0]) {
        b.store(((us * 1e3 / ns_per_tick) as u64).max(1), Relaxed);
    }
}

/// Tests: the threshold in ms.
#[cfg(test)]
pub(crate) fn set_threshold_ms(ms: f64) {
    STEP_MS.store(ms.to_bits(), Relaxed);
}

/// How many probes of one thread nest with their own phase snapshot.
const LEVELS: usize = 4;
/// Open phases a nested probe's snapshot keeps.
const SNAP: usize = 32;
const MASKW: usize = SLOTS.div_ceil(64);
/// Phases kept per record.
const PHASES: usize = 8;
const _: () = assert!(SLOTS < 512, "a phase's slot is 9 bits in a record");

/// One thread's open probes and their phases.
struct Local {
    /// Open probes.
    depth: Cell<u8>,
    /// Phase slots with time since the outermost probe began.
    mask: [Cell<u64>; MASKW],
    ticks: [Cell<u64>; SLOTS],
    n: [Cell<u32>; SLOTS],
    /// Per nested level (1..=LEVELS): the phases open at its start.
    snap_len: [Cell<u8>; LEVELS],
    snap_slot: [[Cell<u16>; SNAP]; LEVELS],
    snap_ticks: [[Cell<u64>; SNAP]; LEVELS],
    snap_n: [[Cell<u32>; SNAP]; LEVELS],
}

/// A snapshot that did not fit.
const OVERFLOW: u8 = u8::MAX;

thread_local! {
    static LOCAL: Local = const {
        Local {
            depth: Cell::new(0),
            mask: [const { Cell::new(0) }; MASKW],
            ticks: [const { Cell::new(0) }; SLOTS],
            n: [const { Cell::new(0) }; SLOTS],
            snap_len: [const { Cell::new(0) }; LEVELS],
            snap_slot: [const { [const { Cell::new(0) }; SNAP] }; LEVELS],
            snap_ticks: [const { [const { Cell::new(0) }; SNAP] }; LEVELS],
            snap_n: [const { [const { Cell::new(0) }; SNAP] }; LEVELS],
        }
    };
}

/// A phase slot's time on this thread (called by `diag_time::add_ticks`
/// with the switch on): kept while a probe is open.
#[inline]
pub(crate) fn phase_add(slot: usize, ticks: u64) {
    let _ = LOCAL.try_with(|l| {
        if l.depth.get() == 0 {
            return;
        }
        let t = &l.ticks[slot];
        t.set(t.get().wrapping_add(ticks));
        let n = &l.n[slot];
        n.set(n.get().wrapping_add(1));
        let m = &l.mask[slot >> 6];
        m.set(m.get() | 1 << (slot & 63));
    });
}

/// An open probe (see the module text).
pub struct Probe {
    start: u64,
    cpu: Option<u64>,
    stale: u64,
    exc: u32,
    exc_ticks: Option<u64>,
    /// Probes open on this thread before it.
    level: u8,
}

/// A probe starting at `start` (ticks); `None` with the switch off.
#[inline]
pub fn begin(start: u64) -> Option<Probe> {
    if start == 0 || !crate::diag_time::steps_running() {
        return None;
    }
    begin_slow(start)
}

#[inline(never)]
fn begin_slow(start: u64) -> Option<Probe> {
    let level = arm_level()?;
    let (cpu, stale, exc, exc_ticks) = crate::diag_gap::probe_reading(start);
    Some(Probe {
        start,
        cpu,
        stale,
        exc,
        exc_ticks,
        level,
    })
}

/// mac: a probe for a lock hold, made BEFORE the lock is taken:
/// the processor-time reading (maybe a bridge call) and nothing else. Then
/// [`Probe::started`] once the lock is held: its phase level (a thread-local
/// step) and its start, so neither the reading nor the setup is held under
/// the lock or counted in the hold. `None` with the switch off.
#[inline]
pub fn begin_pending() -> Option<Probe> {
    if !crate::diag_time::steps_running() {
        return None;
    }
    let (cpu, stale, exc, exc_ticks) = crate::diag_gap::probe_reading(crate::diag_time::raw_now());
    Some(Probe {
        start: 0,
        cpu,
        stale,
        exc,
        exc_ticks,
        level: u8::MAX,
    })
}

impl Probe {
    /// A [`begin_pending`] probe, the lock now held: its phase level is
    /// taken (this thread's open probes), then `start()` gives its start
    /// (one clock read, after the setup).
    #[inline]
    pub fn started(mut self, start: impl FnOnce() -> u64) -> Option<Probe> {
        self.level = arm_level()?;
        self.start = start();
        Some(self)
    }
}

/// This thread's next probe level, its open phases snapshot for a nested one.
#[inline(never)]
fn arm_level() -> Option<u8> {
    LOCAL
        .try_with(|l| {
            let d = l.depth.get();
            let lv = usize::from(d);
            if (1..=LEVELS).contains(&lv) {
                let i = lv - 1;
                let mut k = 0usize;
                'words: for (w, m) in l.mask.iter().enumerate() {
                    let mut bits = m.get();
                    while bits != 0 {
                        let s = w * 64 + bits.trailing_zeros() as usize;
                        bits &= bits - 1;
                        if k == SNAP {
                            k = usize::from(OVERFLOW);
                            break 'words;
                        }
                        l.snap_slot[i][k].set(s as u16);
                        l.snap_ticks[i][k].set(l.ticks[s].get());
                        l.snap_n[i][k].set(l.n[s].get());
                        k += 1;
                    }
                }
                l.snap_len[i].set(k as u8);
            }
            l.depth.set(d.saturating_add(1));
            d
        })
        .ok()
}

/// Ends `probe` (if any) of `kind` at `site` (its slot) at `end` (ticks):
/// a record if it lasted the threshold or more.
#[inline]
pub fn end(probe: Option<Probe>, kind: Kind, site: Slot, end: u64) {
    if let Some(p) = probe {
        end_slow(p, kind, site, end);
    }
}

#[inline(never)]
fn end_slow(p: Probe, kind: Kind, site: Slot, end: u64) {
    let wall = end.saturating_sub(p.start);
    let long = wall >= STEP_TICKS.load(Relaxed);
    let mut phases = [0u64; PHASES];
    let mut nph = 0usize;
    let mut approx = false;
    let _ = LOCAL.try_with(|l| {
        // Probes end in the reverse order they began (each is a guard on one
        // thread's stack), so this thread's depth is this probe's level + 1.
        // If an outer one ended first anyway (a guard moved or dropped early),
        // its end reset the phases: this one gets none (`phases~=`) and the
        // depth only ever goes down here.
        let cur = l.depth.get();
        let out_of_order = cur <= p.level;
        if out_of_order {
            approx = true;
        }
        if long && !out_of_order {
            let lv = usize::from(p.level);
            let snap = (1..=LEVELS).contains(&lv).then(|| lv - 1);
            approx = lv > LEVELS || snap.is_some_and(|i| l.snap_len[i].get() == OVERFLOW);
            // The phases by time, longest first (insertion into PHASES).
            let mut best: [(u64, u32, u16); PHASES] = [(0, 0, 0); PHASES];
            for (w, m) in l.mask.iter().enumerate() {
                let mut bits = m.get();
                while bits != 0 {
                    let s = w * 64 + bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    if s == site as usize {
                        continue;
                    }
                    let (mut t, mut n) = (l.ticks[s].get(), l.n[s].get());
                    if let Some(i) = snap {
                        let len = usize::from(l.snap_len[i].get()).min(SNAP);
                        if let Some(k) =
                            (0..len).find(|&k| usize::from(l.snap_slot[i][k].get()) == s)
                        {
                            t = t.wrapping_sub(l.snap_ticks[i][k].get());
                            n = n.wrapping_sub(l.snap_n[i][k].get());
                        }
                    }
                    if n == 0 {
                        continue;
                    }
                    if let Some(pos) = best.iter().position(|b| t > b.0 || b.1 == 0) {
                        best.copy_within(pos..PHASES - 1, pos + 1);
                        best[pos] = (t, n, s as u16);
                    }
                }
            }
            for b in best.iter().take_while(|b| b.1 != 0) {
                phases[nph] =
                    u64::from(b.2) << 55 | u64::from(b.1.min(2047)) << 44 | b.0.min((1 << 44) - 1);
                nph += 1;
            }
        }
        l.depth.set(cur.min(p.level));
        if p.level == 0 {
            for (w, m) in l.mask.iter().enumerate() {
                let mut bits = m.replace(0);
                while bits != 0 {
                    let s = w * 64 + bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    l.ticks[s].set(0);
                    l.n[s].set(0);
                }
            }
        }
    });
    if !long {
        return;
    }
    let (cpu, exc, exc_ticks) = crate::diag_gap::probe_now();
    let cpu = match (p.cpu, cpu) {
        (Some(a), Some(b)) => b.saturating_sub(a),
        _ => u64::MAX,
    };
    let exc_ticks = match (p.exc_ticks, exc_ticks) {
        (Some(a), Some(b)) => b.wrapping_sub(a),
        _ => u64::MAX,
    };
    let r = Rec {
        kind,
        site: site as u16,
        level: p.level,
        approx,
        tid: crate::diag_gap::this_tid(),
        wall,
        cpu_ns: cpu,
        stale: p.stale,
        exc: exc.wrapping_sub(p.exc),
        exc_ticks,
        end,
        nph: nph as u8,
        phases,
    };
    push(&r);
}

/// A slow step's record. Times in ticks except `cpu_ns` (`u64::MAX`:
/// unknown; `exc_ticks` too).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Rec {
    pub(crate) kind: Kind,
    pub(crate) site: u16,
    pub(crate) level: u8,
    pub(crate) approx: bool,
    pub(crate) tid: u32,
    pub(crate) wall: u64,
    pub(crate) cpu_ns: u64,
    pub(crate) stale: u64,
    pub(crate) exc: u32,
    pub(crate) exc_ticks: u64,
    pub(crate) end: u64,
    pub(crate) nph: u8,
    /// slot << 55 | calls (11 bits) << 44 | ticks (44 bits).
    pub(crate) phases: [u64; PHASES],
}

const CAP: usize = 1024;
const WORDS: usize = 8 + PHASES;

#[repr(align(64))]
struct Entry([AtomicU64; WORDS]);

static RING: [Entry; CAP] = [const { Entry([const { AtomicU64::new(0) }; WORDS]) }; CAP];
static HEAD: AtomicU64 = AtomicU64::new(0);
/// Records dropped because their entry was being written.
static DROPPED: AtomicU64 = AtomicU64::new(0);

fn push(r: &Rec) {
    let idx = HEAD.fetch_add(1, Relaxed);
    let e = &RING[(idx % CAP as u64) as usize].0;
    let cur = e[0].load(Relaxed);
    if cur & 1 == 1
        || e[0]
            .compare_exchange(cur, 2 * idx + 1, Acquire, Relaxed)
            .is_err()
    {
        DROPPED.fetch_add(1, Relaxed);
        return;
    }
    fence(Release);
    let w1 = r.kind as u64
        | u64::from(r.site) << 8
        | u64::from(r.level.min(15)) << 24
        | u64::from(r.approx) << 28
        | u64::from(r.tid) << 32;
    e[1].store(w1, Relaxed);
    e[2].store(r.wall, Relaxed);
    e[3].store(r.cpu_ns, Relaxed);
    e[4].store(r.stale, Relaxed);
    e[5].store(u64::from(r.exc) | u64::from(r.nph) << 32, Relaxed);
    e[6].store(r.exc_ticks, Relaxed);
    e[7].store(r.end, Relaxed);
    for (w, p) in e[8..].iter().zip(r.phases) {
        w.store(p, Relaxed);
    }
    e[0].store(2 * idx + 2, Release);
}

enum Read {
    Done(Rec),
    Pending,
    Gone,
}

fn read(idx: u64) -> Read {
    let e = &RING[(idx % CAP as u64) as usize].0;
    let s1 = e[0].load(Acquire);
    if s1 > 2 * idx + 2 {
        return Read::Gone;
    }
    if s1 != 2 * idx + 2 {
        return Read::Pending;
    }
    let w: [u64; WORDS] = std::array::from_fn(|i| e[i].load(Relaxed));
    fence(Acquire);
    if e[0].load(Relaxed) != s1 {
        return Read::Gone;
    }
    Read::Done(Rec {
        kind: if w[1] & 0xff == 1 {
            Kind::Hold
        } else {
            Kind::Step
        },
        site: (w[1] >> 8) as u16,
        level: ((w[1] >> 24) & 15) as u8,
        approx: (w[1] >> 28) & 1 != 0,
        tid: (w[1] >> 32) as u32,
        wall: w[2],
        cpu_ns: w[3],
        stale: w[4],
        exc: w[5] as u32,
        exc_ticks: w[6],
        end: w[7],
        nph: ((w[5] >> 32) as u8).min(PHASES as u8),
        phases: std::array::from_fn(|i| w[8 + i]),
    })
}

/// The present's reader of the ring (one per presenter).
#[derive(Default)]
pub(crate) struct Reader {
    next: u64,
    stuck: Option<u64>,
    /// Since the last window line: records read, lines shown, lines left
    /// out by the per-frame cap, records lost (overwritten or dropped).
    n: u64,
    shown: u64,
    more: u64,
    lost: u64,
    dropped_seen: u64,
}

impl Reader {
    /// The records written since the last call (no allocation when none).
    pub(crate) fn take(&mut self) -> Vec<Rec> {
        let mut out = Vec::new();
        let head = HEAD.load(Acquire);
        if head.saturating_sub(self.next) > CAP as u64 {
            self.lost += head - self.next - CAP as u64;
            self.next = head - CAP as u64;
        }
        while self.next < head {
            let idx = self.next;
            match read(idx) {
                Read::Done(r) => out.push(r),
                Read::Gone => self.lost += 1,
                Read::Pending => {
                    if self.stuck != Some(idx) {
                        self.stuck = Some(idx);
                        break;
                    }
                    self.lost += 1;
                }
            }
            self.next += 1;
        }
        let dropped = DROPPED.load(Relaxed);
        self.lost += dropped - self.dropped_seen;
        self.dropped_seen = dropped;
        self.n += out.len() as u64;
        out
    }

    /// Notes what one frame's lines showed and left out.
    pub(crate) fn shown(&mut self, shown: usize, more: usize) {
        self.shown += shown as u64;
        self.more += more as u64;
    }

    /// The 5-second line's `slow=[...]` (and starts a new window).
    pub(crate) fn window_text(&mut self) -> String {
        let t = format!(
            "[n={} shown={} more={} lost={}]",
            self.n, self.shown, self.more, self.lost
        );
        (self.n, self.shown, self.more, self.lost) = (0, 0, 0, 0);
        t
    }
}

/// Lines a frame may write (`MACBOX_DIAG_STEP_LINES`, default 40).
pub(crate) fn lines_per_frame() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("MACBOX_DIAG_STEP_LINES")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(40)
    })
}

/// The lock a hold site belongs to (for the line's `lock=`).
fn lock_of(site: &str) -> &'static str {
    match site {
        s if s.starts_with("hold.building_r") => "building_r",
        s if s.starts_with("hold.building_w") => "building_w",
        s if s.starts_with("hold.xmem_physical") => "xmem_physical",
        s if s.starts_with("hold.guard_w") => "guard_w",
        s if s.starts_with("hold.views_w") => "views_w",
        _ => "-",
    }
}

/// One record's fields after `metal slow step` (the thread named by `name`).
pub(crate) fn text(r: &Rec, ns_per_tick: f64, name: &str) -> String {
    use std::fmt::Write;
    let ms = |t: u64| t as f64 * ns_per_tick / 1e6;
    let site = NAMES.get(usize::from(r.site)).copied().unwrap_or("?");
    let kind = match r.kind {
        Kind::Hold => "hold",
        Kind::Step => "step",
    };
    let cpu = if r.cpu_ns == u64::MAX {
        "?".to_string()
    } else {
        format!("{:.1}", r.cpu_ns as f64 / 1e6)
    };
    let exc_ms = if r.exc_ticks == u64::MAX {
        "?".to_string()
    } else {
        format!("{:.1}", ms(r.exc_ticks))
    };
    let mut out = format!(
        "kind={kind} lock={} site={site} thread={} name={name} wall_ms={:.1} cpu_ms={cpu} cpu_stale_ms={:.1} exc={} exc_ms={exc_ms} level={} phases{}=[",
        lock_of(site),
        r.tid,
        ms(r.wall),
        ms(r.stale),
        r.exc,
        r.level,
        if r.approx { "~" } else { "" }
    );
    for (i, p) in r.phases[..usize::from(r.nph)].iter().enumerate() {
        let (slot, n, t) = ((p >> 55) as usize, (p >> 44) & 2047, p & ((1 << 44) - 1));
        if i > 0 {
            out.push(' ');
        }
        let _ = write!(
            out,
            "{}={:.1}/{n}",
            NAMES.get(slot).copied().unwrap_or("?"),
            ms(t)
        );
    }
    out.push(']');
    out
}

// ---------------------------------------------------------------------------
// BUILDING's histograms.

/// BUILDING's reader acquisitions so far (histograms on).
static READ_ENTERS: AtomicU64 = AtomicU64::new(0);
/// The ticks of BUILDING's last release by anyone (histograms on).
static LAST_RELEASE: AtomicU64 = AtomicU64::new(0);

/// Counters: reader holds per site (pump, desc_sync, desc_mirror, other) ×
/// 5 buckets, writer holds × 5, writer waits × 5, then overtaking readers
/// (sum, waits).
const H_READ: usize = 0;
const H_WHOLD: usize = 20;
const H_WWAIT: usize = 25;
const H_OVER_SUM: usize = 30;
const H_OVER_N: usize = 31;
const H_COUNT: usize = 32;
static HIST: [AtomicU64; H_COUNT] = [const { AtomicU64::new(0) }; H_COUNT];
/// The most readers overtaking one wait: since the last frame / window read.
static OVER_MAX: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

fn bucket(t: u64) -> usize {
    BOUNDS.iter().position(|b| t < b.load(Relaxed)).unwrap_or(4)
}

/// A BUILDING reader got in (histograms on).
#[inline]
pub(crate) fn building_reader_entered() {
    READ_ENTERS.fetch_add(1, Relaxed);
}

/// BUILDING's reader acquisitions so far.
#[inline]
pub(crate) fn building_readers_entered() -> u64 {
    READ_ENTERS.load(Relaxed)
}

/// BUILDING is let go at `at` (ticks): stored just before the guard drops.
#[inline]
pub(crate) fn building_release_at(at: u64) {
    LAST_RELEASE.store(at, Relaxed);
}

/// A BUILDING hold of `held` ticks at `site` ended (just let go).
pub(crate) fn building_released(site: Slot, writer: bool, held: u64) {
    let b = bucket(held);
    let i = if writer {
        H_WHOLD + b
    } else {
        let s = match site {
            Slot::HoldBuildingRPump => 0,
            Slot::HoldBuildingRDescSync => 1,
            Slot::HoldBuildingRDescMirror => 2,
            _ => 3,
        };
        H_READ + 5 * s + b
    };
    HIST[i].fetch_add(1, Relaxed);
}

/// A contended BUILDING writer wait from `started` to `got` (ticks), with
/// [`building_readers_entered`] at its start `entered`.
pub(crate) fn building_writer_waited(started: u64, got: u64, entered: u64) {
    HIST[H_WWAIT + bucket(got.saturating_sub(started))].fetch_add(1, Relaxed);
    let last = LAST_RELEASE.load(Relaxed).max(started);
    crate::diag_time::add_ticks(Slot::LockBuildingWHandoff, got.saturating_sub(last));
    let over = READ_ENTERS.load(Relaxed).wrapping_sub(entered);
    HIST[H_OVER_SUM].fetch_add(over, Relaxed);
    HIST[H_OVER_N].fetch_add(1, Relaxed);
    for m in &OVER_MAX {
        m.fetch_max(over, Relaxed);
    }
}

/// The histograms as last read (one per reader: frame, window).
#[derive(Clone)]
pub(crate) struct HistSnap {
    v: [u64; H_COUNT],
    window: bool,
}

impl HistSnap {
    pub(crate) fn new(window: bool) -> HistSnap {
        HistSnap {
            v: [0; H_COUNT],
            window,
        }
    }

    /// `[pump=a/b/c/d/e sync=… mirror=… other=… w_hold=… w_wait=…
    /// overtook=sum/n/max]` since the last call.
    pub(crate) fn take_text(&mut self) -> String {
        let now: [u64; H_COUNT] = std::array::from_fn(|i| HIST[i].load(Relaxed));
        let d: [u64; H_COUNT] = std::array::from_fn(|i| now[i].wrapping_sub(self.v[i]));
        self.v = now;
        let max = OVER_MAX[usize::from(self.window)].swap(0, Relaxed);
        let b = |at: usize| {
            format!(
                "{}/{}/{}/{}/{}",
                d[at],
                d[at + 1],
                d[at + 2],
                d[at + 3],
                d[at + 4]
            )
        };
        format!(
            "[pump={} sync={} mirror={} other={} w_hold={} w_wait={} overtook={}/{}/{max}]",
            b(H_READ),
            b(H_READ + 5),
            b(H_READ + 10),
            b(H_READ + 15),
            b(H_WHOLD),
            b(H_WWAIT),
            d[H_OVER_SUM],
            d[H_OVER_N]
        )
    }
}

// ---------------------------------------------------------------------------
// The process's and machine's VM counters (`vm=`), one bridge call per present.

/// faults, pageins, cow_faults, csw (the process; 32-bit counters), then
/// the machine's pageins, decompressions, compressions, swapins.
pub(crate) const VM: usize = 8;
const VM_NAMES: [&str; VM] = [
    "faults",
    "pageins",
    "cow",
    "csw",
    "sys_pageins",
    "decomp",
    "comp",
    "swapins",
];

/// The counters now (`None` before the Metal backend started, or off Windows).
pub(crate) fn vm_now() -> Option<[u64; VM]> {
    #[cfg(windows)]
    {
        crate::metal::bridge::task_events()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// `[faults=… pageins=… …]` from two readings (the process's counters are
/// 32 bits and wrap).
pub(crate) fn vm_text(now: &[u64; VM], before: &[u64; VM]) -> String {
    let mut out = String::from("[");
    for i in 0..VM {
        let d = if i < 4 {
            (now[i] as u32).wrapping_sub(before[i] as u32) as u64
        } else {
            now[i].wrapping_sub(before[i])
        };
        if i > 0 {
            out.push(' ');
        }
        out.push_str(VM_NAMES[i]);
        out.push('=');
        out.push_str(&d.to_string());
    }
    out.push(']');
    out
}

// ---------------------------------------------------------------------------
// The present's side: per frame and per 5-second window.

/// The present's readers of the slow steps, the histograms, the map counts
/// (`crate::diag_maps`) and the VM counters.
pub(crate) struct Report {
    slow: Reader,
    maps_frame: crate::diag_maps::Snap,
    maps_window: crate::diag_maps::Snap,
    hist_frame: HistSnap,
    hist_window: HistSnap,
    vm_frame: Option<[u64; VM]>,
    vm_window: Option<[u64; VM]>,
    verify_frame: VerifySnap,
    verify_window: VerifySnap,
}

impl Default for Report {
    fn default() -> Self {
        Report {
            slow: Reader::default(),
            maps_frame: crate::diag_maps::Snap::new(false),
            maps_window: crate::diag_maps::Snap::new(true),
            hist_frame: HistSnap::new(false),
            hist_window: HistSnap::new(true),
            vm_frame: None,
            vm_window: None,
            verify_frame: VerifySnap::default(),
            verify_window: VerifySnap::default(),
        }
    }
}

/// One frame's part of the report (read at its present).
pub(crate) struct FrameReport {
    /// `maps=[...]`.
    pub(crate) maps: String,
    /// `bhist=[...]` (histograms on).
    pub(crate) bhist: String,
    /// `vm=[...]` (slow steps on and the bridge up).
    pub(crate) vm: String,
    /// The frame's slow steps (taken for their lines) and how many.
    pub(crate) slow: Vec<Rec>,
    pub(crate) slow_n: usize,
    /// `copymax=<ms>(<kind>,<bytes>)`: the frame's longest list copy.
    pub(crate) copymax: String,
    /// `verify=[n= same= hashed= same_hashed=]`: the upload pass's re-hash checks.
    pub(crate) verify: String,
}

impl Report {
    /// The frame's counters since the last present (call at every present,
    /// with the timers on).
    pub(crate) fn frame(&mut self, ns_per_tick: f64) -> FrameReport {
        let maps = self.maps_frame.take_text(ns_per_tick);
        let bhist = if crate::diag_time::hist_on() {
            self.hist_frame.take_text()
        } else {
            String::new()
        };
        let (vm, slow) = if crate::diag_time::steps_on() {
            let now = vm_now();
            let vm = match (now, self.vm_frame) {
                (Some(n), Some(b)) => vm_text(&n, &b),
                _ => String::new(),
            };
            if now.is_some() {
                self.vm_frame = now;
                if self.vm_window.is_none() {
                    self.vm_window = now;
                }
            }
            (vm, self.slow.take())
        } else {
            (String::new(), Vec::new())
        };
        let copymax = copy_take(ns_per_tick);
        let verify = self.verify_frame.take_text();
        FrameReport {
            copymax,
            verify,
            maps,
            bhist,
            vm,
            slow_n: slow.len(),
            slow,
        }
    }

    /// Notes what the frame's slow-step lines showed and left out.
    pub(crate) fn shown(&mut self, shown: usize, more: usize) {
        self.slow.shown(shown, more);
    }

    /// The 5-second line's fields: `maps=[...]` (the window's totals) and,
    /// with their switches, `bhist=[...]`, `slow=[...]`, `vm=[...]`.
    pub(crate) fn window_text(&mut self, ns_per_tick: f64) -> String {
        let mut out = format!(
            "maps={} verify={}",
            self.maps_window.take_text(ns_per_tick),
            self.verify_window.take_text()
        );
        if crate::diag_time::hist_on() {
            out.push_str(" bhist=");
            out.push_str(&self.hist_window.take_text());
        }
        if crate::diag_time::steps_on() {
            out.push_str(" slow=");
            out.push_str(&self.slow.window_text());
            if let (Some(n), Some(b)) = (self.vm_frame, self.vm_window) {
                out.push_str(" vm=");
                out.push_str(&vm_text(&n, &b));
                self.vm_window = Some(n);
            }
        }
        out
    }
}

/// Writes a frame's slow-step lines (at most [`lines_per_frame`]); what it
/// showed and left out. On the report thread (names threads through Wine).
pub(crate) fn write_lines(frame: u64, recs: &[Rec], ns_per_tick: f64) -> (usize, usize) {
    let max = lines_per_frame();
    let mut names: Vec<(u32, String)> = Vec::new();
    // The longest first, so a capped frame keeps its worst.
    let mut order: Vec<&Rec> = recs.iter().collect();
    order.sort_by_key(|r| std::cmp::Reverse(r.wall));
    for r in order.iter().take(max) {
        let name = match names.iter().find(|(t, _)| *t == r.tid) {
            Some((_, n)) => n.clone(),
            None => {
                let n = crate::diag_gap::name_of(r.tid).replace(' ', "_");
                names.push((r.tid, n.clone()));
                n
            }
        };
        tracing::info!(frame, step = %text(r, ns_per_tick, &name), "metal slow step");
    }
    let shown = recs.len().min(max);
    (shown, recs.len() - shown)
}

// ---------------------------------------------------------------------------
// The frame's longest list copy and the upload pass's verify checks (with
// the timers; relaxed atomics, a try-lock only for a new longest copy).

/// The longest copy since the last frame read: ticks (0: none).
static COPY_MAX: AtomicU64 = AtomicU64::new(0);
/// Its kind and bytes, written by the thread that set [`COPY_MAX`] (a
/// `try_lock`: a racing copy may leave the pair one copy behind).
static COPY_WHAT: std::sync::Mutex<(u8, u64, u64)> = std::sync::Mutex::new((0, 0, 0));
const COPY_KINDS: [&str; 4] = ["buffer", "texture", "resource", "resolve"];

/// A list copy of `ticks` (kind: 0 CopyBufferRegion / CopyMemoryX /
/// buffer CopyResource, 1 CopyTextureRegion, 2 CopyResource of textures,
/// 3 ResolveSubresource; `bytes` for buffer copies, else 0).
#[inline]
pub(crate) fn copy_done(ticks: u64, kind: u8, bytes: u64) {
    if ticks <= COPY_MAX.load(Relaxed) {
        return;
    }
    if COPY_MAX.fetch_max(ticks, Relaxed) < ticks
        && let Ok(mut w) = COPY_WHAT.try_lock()
    {
        *w = (kind, bytes, ticks);
    }
}

/// `<ms>(<kind>,<bytes>)` of the longest copy since the last call; empty if none.
fn copy_take(ns_per_tick: f64) -> String {
    let t = COPY_MAX.swap(0, Relaxed);
    if t == 0 {
        return String::new();
    }
    let (kind, bytes, at) = COPY_WHAT.lock().map(|w| *w).unwrap_or((0, 0, 0));
    let name = if at == t { COPY_KINDS.get(usize::from(kind)).copied().unwrap_or("?") } else { "?" };
    format!("{:.1}({name},{bytes})", t as f64 * ns_per_tick / 1e6)
}

/// The upload pass's verify checks: textures, of them found unchanged,
/// bytes hashed, of them in unchanged textures.
static VERIFY: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// One texture's verify check (`q.execute.upload.detile.verify`): `hashed`
/// bytes re-hashed, `same` nothing changed.
#[inline]
pub(crate) fn verify_done(hashed: u64, same: bool) {
    if !crate::diag_time::on() {
        return;
    }
    VERIFY[0].fetch_add(1, Relaxed);
    VERIFY[2].fetch_add(hashed, Relaxed);
    if same {
        VERIFY[1].fetch_add(1, Relaxed);
        VERIFY[3].fetch_add(hashed, Relaxed);
    }
}

#[derive(Default)]
struct VerifySnap([u64; 4]);

impl VerifySnap {
    /// `[n= same= hashed=KiB same_hashed=KiB]` since the last call.
    fn take_text(&mut self) -> String {
        let now: [u64; 4] = std::array::from_fn(|i| VERIFY[i].load(Relaxed));
        let d: [u64; 4] = std::array::from_fn(|i| now[i].wrapping_sub(self.0[i]));
        self.0 = now;
        format!("[n={} same={} hashed={}KiB same_hashed={}KiB]", d[0], d[1], d[2] >> 10, d[3] >> 10)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diag_time::{self as dt, TEST_SERIAL};

    fn spin(us: u64) {
        let at = std::time::Instant::now();
        while at.elapsed() < std::time::Duration::from_micros(us) {
            std::hint::spin_loop();
        }
    }

    fn drain(r: &mut Reader) -> Vec<Rec> {
        let mut all = Vec::new();
        for _ in 0..3 {
            all.extend(r.take());
        }
        all
    }

    #[test]
    fn diag_slow_steps_name_their_phases_and_nested_ones_their_own() {
        let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        dt::force_steps(2.0);
        let mut reader = Reader::default();
        let _ = drain(&mut reader);
        {
            // Outer step 4 ms: a 1 ms wait-like phase, then a nested step of
            // 2.5 ms with a 2 ms phase of its own.
            let _outer = dt::probed(Slot::WatchDropMany);
            {
                let _p = dt::scope(Slot::LockGuardW);
                spin(1000);
            }
            {
                let _inner = dt::probed(Slot::WatchDropManyStripes);
                let _q = dt::scope(Slot::WatchProtect);
                spin(2500);
            }
            // Short: no record.
            drop(dt::probed(Slot::WatchRemapped));
        }
        let got = drain(&mut reader);
        let sites: Vec<&str> = got.iter().map(|r| NAMES[usize::from(r.site)]).collect();
        assert_eq!(
            sites,
            ["watch.drop_many.stripes", "watch.drop_many"],
            "{got:?}"
        );
        let phase_names = |r: &Rec| -> Vec<&str> {
            r.phases[..usize::from(r.nph)]
                .iter()
                .map(|p| NAMES[(p >> 55) as usize])
                .collect()
        };
        // The nested step: only its own phase (the outer's wait came before it).
        assert_eq!(phase_names(&got[0]), ["watch.protect"]);
        assert_eq!(got[0].level, 1);
        // The outer: the nested step, its phase and the wait, longest first,
        // then the short step; not itself.
        assert_eq!(
            phase_names(&got[1]),
            [
                "watch.drop_many.stripes",
                "watch.protect",
                "lock.guard_w",
                "watch.remapped"
            ]
        );
        assert_eq!(got[1].level, 0);
        let npt = dt::ns_per_tick();
        assert!(got[1].wall as f64 * npt / 1e6 >= 3.4);
        let line = text(&got[1], npt, "t");
        assert!(
            line.starts_with("kind=step lock=- site=watch.drop_many thread="),
            "{line}"
        );
        assert!(line.contains(" phases=[watch.drop_many.stripes="), "{line}");
        assert!(line.contains(" level=0 "), "{line}");
        // A second outer probe starts with no phases left over.
        {
            let _outer = dt::probed(Slot::WatchDropMany);
            spin(2500);
        }
        let got = drain(&mut reader);
        dt::force(false);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].nph, 0, "{got:?}");
    }

    #[test]
    fn diag_building_hist_buckets_holds_and_counts_overtaking_readers() {
        let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        dt::force_steps(1000.0);
        let mut frame = HistSnap::new(false);
        let _ = frame.take_text();
        let l = std::sync::RwLock::new(0);
        {
            let _r = dt::read_held(
                &l,
                Slot::LockBuildingR,
                Slot::HoldBuildingR,
                Slot::HoldBuildingRPump,
                dt::locks::BUILDING_R,
            );
        }
        {
            let _r = dt::read_held(
                &l,
                Slot::LockBuildingR,
                Slot::HoldBuildingR,
                Slot::HoldBuildingRDescSync,
                dt::locks::BUILDING_R,
            );
            spin(1500);
        }
        {
            let _w = dt::write_held(
                &l,
                Slot::LockBuildingW,
                Slot::HoldBuildingW,
                Slot::HoldBuildingWUnwrapDeferred,
                dt::locks::BUILDING_W,
            );
        }
        building_writer_waited(
            100,
            100 + BOUNDS[1].load(Relaxed),
            building_readers_entered().wrapping_sub(3),
        );
        let t = frame.take_text();
        dt::force(false);
        // Buckets <10us/<100us/<1ms/<5ms/>=5ms. The holds are timed from
        // after their setup to their release: an empty one lands in the first
        // bucket unless the thread was preempted (then the second); the
        // spinning one between 1 and 5 ms unless preempted for long.
        let field = |name: &str| -> Vec<u64> {
            let at = t.find(&format!("{name}=")).unwrap_or_else(|| panic!("{t}")) + name.len() + 1;
            t[at..].split([' ', ']']).next().unwrap().split('/').map(|x| x.parse().unwrap()).collect()
        };
        let (pump, sync, w_hold) = (field("pump"), field("sync"), field("w_hold"));
        assert_eq!(pump.iter().sum::<u64>(), 1, "{t}");
        assert_eq!(pump[0] + pump[1], 1, "an empty read hold over 100 us: {t}");
        assert_eq!(sync.iter().sum::<u64>(), 1, "{t}");
        assert_eq!(sync[3] + sync[4], 1, "a 1.5 ms read hold under 1 ms: {t}");
        assert_eq!(w_hold[0] + w_hold[1], 1, "an empty write hold over 100 us: {t}");
        assert_eq!(field("mirror"), [0, 0, 0, 0, 0]);
        assert_eq!(field("w_wait"), [0, 0, 1, 0, 0], "{t}");
        assert!(t.ends_with("overtook=3/1/3]"), "{t}");
    }

    #[test]
    fn diag_vm_text_wraps_the_process_counters() {
        let before = [u64::from(u32::MAX), 5, 0, 10, 100, 0, 0, 0];
        let now = [3, 7, 1, 10, 160, 9, 4, 0];
        assert_eq!(
            vm_text(&now, &before),
            "[faults=4 pageins=2 cow=1 csw=0 sys_pageins=60 decomp=9 comp=4 swapins=0]"
        );
    }
}
