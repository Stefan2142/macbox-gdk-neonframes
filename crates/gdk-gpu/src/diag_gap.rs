//! mac: the gap tracker of the diagnostic build (`MACBOX_METAL_STATS=1`,
//! `MACBOX_DIAG_GAPS`, on with the timers unless `0`).
//!
//! The stopwatch timers (`crate::diag_time`) see only time inside our timed
//! scopes. This watches the time BETWEEN them, per thread: from a thread's
//! last outermost exit from a timed scope to its next outermost entry. A
//! gap of at least `MACBOX_DIAG_GAP_MS` (20) is recorded, at the entry that
//! ends it, with:
//!
//! - the thread's processor time used during it (user + system), so a gap
//!   reads as running (title code, Wine, Rosetta) or blocked (a wait, a
//!   sleep, descheduled). Wine's `GetThreadTimes` returns the PROCESS's
//!   times on macOS (`get_thread_times` is not implemented there; it falls
//!   back to `times()`) and costs a wineserver round trip, and
//!   `QueryThreadCycleTime` is a stub, so the time comes from the Metal
//!   bridge's `thread_cpu` entry (`clock_gettime_nsec_np(
//!   CLOCK_THREAD_CPUTIME_ID)`, one syscall). Before the Metal backend has
//!   started it is unknown (`cpu=?`).
//! - the timed slot exited before it and the one entered after it.
//! - this thread's own call stack at the entry (no other thread is looked
//!   at, nothing is suspended): `RtlCaptureContext` and the bounds-checked
//!   unwind of `crate::profile::walk` over the live stack (between the
//!   stack pointer and the thread block's stack base), frames of
//!   gdk-run.exe skipped, so the first frame is the title's call into our
//!   layer. If that finds fewer than two frames, a frame-pointer chain
//!   (every read inside the stack's committed part) is tried instead.
//!
//! The processor time is read at an outermost exit only if 1 ms or more
//! passed since this thread's last read (at most ~1000 reads a second per
//! thread), so the "before" reading can be up to ~1 ms older than the gap's
//! start: `stale` in a record; the processor time in that stretch (inside
//! our layer) is counted into the gap's.
//!
//! Records go to a bounded lock-free ring (a sequence word per entry; a
//! writer that finds its entry being written drops its record, counted).
//! `crate::metal`'s present reads it once per frame ([`Reader`]).
//!
//! Limits: a thread that never enters a timed scope is invisible; time in
//! our layer outside timed scopes (untimed entry points, the code before
//! the first scope of an entry point) counts as gap; our own threads
//! (named Rust threads other than `title-main`) are not recorded. The
//! write watch's exception handler time inside a gap is given (`exc`).
//!
//! Cost with the tracker on, per outermost entry: a thread-local access,
//! two relaxed loads (on `ExecuteCommandLists` / `PresentX` one store);
//! per outermost exit: a thread-local access and, at most once a
//! millisecond per thread, one bridge call. A recorded gap costs a
//! processor-time read and a stack walk (tens of microseconds). Off: one
//! relaxed load in `diag_time::scope`, as before.

// Off Windows only the logic runs (in tests): the hooks have no callers.
#![cfg_attr(not(windows), allow(dead_code))]

use std::cell::Cell;
use std::sync::atomic::Ordering::{Acquire, Relaxed, Release};
use std::sync::atomic::{AtomicU32, AtomicU64, fence};

use crate::diag_time::{NAMES, Slot};

/// Stack frames kept per record.
pub(crate) const FRAMES: usize = 12;
/// Records in the ring.
const CAP: usize = 2048;
/// Words per record: sequence, 7 fields, the frames.
const WORDS: usize = 8 + FRAMES;

/// The smallest recorded gap and one millisecond, in ticks (`u64::MAX`
/// until configured).
static GAP_TICKS: AtomicU64 = AtomicU64::new(u64::MAX);
static MS_TICKS: AtomicU64 = AtomicU64::new(u64::MAX);
/// The smallest recorded gap in ms (`f64` bits).
static GAP_MS: AtomicU64 = AtomicU64::new(0);
/// The threads that last called `ExecuteCommandLists` and `PresentX`.
static LAST_SUBMITTER: AtomicU32 = AtomicU32::new(0);
static LAST_PRESENTER: AtomicU32 = AtomicU32::new(0);

#[repr(align(64))]
struct Entry([AtomicU64; WORDS]);

static RING: [Entry; CAP] = [const { Entry([const { AtomicU64::new(0) }; WORDS]) }; CAP];
/// Records ever started (the next one's index).
static HEAD: AtomicU64 = AtomicU64::new(0);
/// Records dropped because their entry was being written.
static DROPPED: AtomicU64 = AtomicU64::new(0);

/// Sets the smallest recorded gap (`gap_ms`, at least 0.1) with the clock's
/// `ns_per_tick`.
pub(crate) fn configure(gap_ms: f64, ns_per_tick: f64) {
    let gap_ms = if gap_ms.is_finite() { gap_ms.max(0.1) } else { 20.0 };
    GAP_MS.store(gap_ms.to_bits(), Relaxed);
    retune(ns_per_tick);
}

/// Recomputes the thresholds in ticks from a better `ns_per_tick`.
pub(crate) fn retune(ns_per_tick: f64) {
    if !(ns_per_tick.is_finite() && ns_per_tick > 0.0) {
        return;
    }
    let gap_ms = f64::from_bits(GAP_MS.load(Relaxed));
    GAP_TICKS.store(((gap_ms * 1e6 / ns_per_tick) as u64).max(1), Relaxed);
    MS_TICKS.store(((1e6 / ns_per_tick) as u64).max(1), Relaxed);
}

/// The smallest recorded gap (ms).
pub(crate) fn gap_ms() -> f64 {
    f64::from_bits(GAP_MS.load(Relaxed))
}

/// One thread's state. No `Drop`: the thread-local needs no destructor
/// and is usable at any time in the thread's life.
struct Local {
    /// Open tracked scopes.
    depth: Cell<u32>,
    /// Inside our exception handler (nested count).
    handler: Cell<u32>,
    /// Ticks at the last outermost exit (0: none yet) and its slot.
    last_exit: Cell<u64>,
    last_slot: Cell<u16>,
    /// Processor time (ns) at the last read and the ticks then (0: never).
    cpu_ns: Cell<u64>,
    cpu_at: Cell<u64>,
    /// The thread's id (0: not read yet).
    tid: Cell<u32>,
    /// 0: not known, 1: a title (or system) thread, 2: one of ours.
    own: Cell<u8>,
    /// Ticks and calls in the exception handler, and both at the last
    /// outermost exit.
    exc_ticks: Cell<u64>,
    exc_n: Cell<u32>,
    exc_mark: Cell<u64>,
    exc_n_mark: Cell<u32>,
    /// Exceptions taken by this thread in our handler (timers on, gap
    /// tracker or not): the long-hold lines' count.
    exc_all: Cell<u32>,
}

thread_local! {
    static LOCAL: Local = const {
        Local {
            depth: Cell::new(0),
            handler: Cell::new(0),
            last_exit: Cell::new(0),
            last_slot: Cell::new(0),
            cpu_ns: Cell::new(0),
            cpu_at: Cell::new(0),
            tid: Cell::new(0),
            own: Cell::new(0),
            exc_ticks: Cell::new(0),
            exc_n: Cell::new(0),
            exc_mark: Cell::new(0),
            exc_n_mark: Cell::new(0),
            exc_all: Cell::new(0),
        }
    };
}

/// An entry into timed scope `slot` at `now` (ticks); whether it is
/// counted (the matching [`exit`] must then come on this thread). Called by
/// `diag_time::scope` with the tracker on.
#[inline]
pub(crate) fn enter(slot: Slot, now: u64) -> bool {
    LOCAL
        .try_with(|l| {
            if l.handler.get() != 0 {
                return false;
            }
            let d = l.depth.get();
            l.depth.set(d.saturating_add(1));
            if d == 0 {
                match slot {
                    Slot::QExecute => LAST_SUBMITTER.store(tid(l), Relaxed),
                    Slot::QPresent => LAST_PRESENTER.store(tid(l), Relaxed),
                    _ => {}
                }
                let last = l.last_exit.get();
                if last != 0 && now.saturating_sub(last) >= GAP_TICKS.load(Relaxed) {
                    gap(l, slot, last, now);
                }
            }
            true
        })
        .unwrap_or(false)
}

/// The exit from a counted scope of `slot` at `end` (ticks).
#[inline]
pub(crate) fn exit(slot: Slot, end: u64) {
    let _ = LOCAL.try_with(|l| {
        let d = l.depth.get();
        if d == 0 {
            return;
        }
        l.depth.set(d - 1);
        if d == 1 {
            l.last_exit.set(end);
            l.last_slot.set(slot as u16);
            l.exc_mark.set(l.exc_ticks.get());
            l.exc_n_mark.set(l.exc_n.get());
            if end.saturating_sub(l.cpu_at.get()) >= MS_TICKS.load(Relaxed)
                && let Some(ns) = cpu_now()
            {
                l.cpu_ns.set(ns);
                l.cpu_at.set(end);
            }
        }
    });
}

/// Marks the current thread as inside our exception handler until dropped
/// (scopes entered meanwhile are not counted; its time is summed for the
/// gap it falls in). `None` while the tracker is off: one relaxed load.
#[inline]
pub(crate) fn handler() -> Option<Handler> {
    if !crate::diag_time::timers_running() {
        return None;
    }
    let _ = LOCAL.try_with(|l| l.exc_all.set(l.exc_all.get().wrapping_add(1)));
    if !crate::diag_time::gaps_running() {
        return None;
    }
    let start = crate::diag_time::now();
    LOCAL.try_with(|l| l.handler.set(l.handler.get().saturating_add(1))).ok()?;
    Some(Handler { start })
}

/// See [`handler`].
pub(crate) struct Handler {
    start: u64,
}

impl Drop for Handler {
    fn drop(&mut self) {
        let end = crate::diag_time::now();
        let _ = LOCAL.try_with(|l| {
            l.handler.set(l.handler.get().saturating_sub(1));
            l.exc_ticks.set(l.exc_ticks.get().wrapping_add(end.saturating_sub(self.start)));
            l.exc_n.set(l.exc_n.get().wrapping_add(1));
        });
    }
}

fn tid(l: &Local) -> u32 {
    let t = l.tid.get();
    if t != 0 {
        return t;
    }
    let t = current_tid();
    l.tid.set(t);
    t
}

#[cfg(windows)]
fn current_tid() -> u32 {
    // SAFETY: a plain query (it reads the thread's own block).
    unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() }
}

#[cfg(not(windows))]
fn current_tid() -> u32 {
    static NEXT: AtomicU32 = AtomicU32::new(1);
    NEXT.fetch_add(1, Relaxed)
}

/// The thread's processor time (ns), if it can be read.
#[inline]
fn cpu_now() -> Option<u64> {
    #[cfg(windows)]
    {
        crate::metal::bridge::thread_cpu_ns()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Whether the thread is one of ours: a named Rust thread other than
/// `title-main` (which runs the title). Read once per thread.
fn own(l: &Local) -> bool {
    match l.own.get() {
        1 => false,
        2 => true,
        _ => {
            let current = std::thread::current();
            let own = current.name().is_some_and(|n| n != "title-main");
            l.own.set(if own { 2 } else { 1 });
            own
        }
    }
}

/// mac: what a timed lock hold notes at its acquisition, for the long-hold
/// line ([`long_hold`]): this thread's processor time (a reading at most
/// ~1 ms old, else a fresh one: at most ~1000 reads a second per thread)
/// and the exceptions it took so far.
pub struct HoldProbe {
    cpu: Option<u64>,
    /// How old the processor-time reading was at the acquisition (ticks).
    stale: u64,
    exc: u32,
}

impl HoldProbe {
    /// Exceptions this thread took since the probe.
    pub fn exceptions_since(&self) -> u32 {
        exceptions_taken().wrapping_sub(self.exc)
    }
}

/// The probe of a hold starting now (timers on; see [`HoldProbe`]).
pub fn hold_probe() -> HoldProbe {
    let now = crate::diag_time::now();
    LOCAL
        .try_with(|l| {
            let exc = l.exc_all.get();
            let at = l.cpu_at.get();
            if at != 0 && now.saturating_sub(at) < crate::diag_time::ms_ticks() {
                return HoldProbe { cpu: Some(l.cpu_ns.get()), stale: now.saturating_sub(at), exc };
            }
            let cpu = cpu_now();
            if let Some(c) = cpu {
                l.cpu_ns.set(c);
                l.cpu_at.set(now);
            }
            HoldProbe { cpu, stale: 0, exc }
        })
        .unwrap_or(HoldProbe { cpu: None, stale: 0, exc: 0 })
}

/// Exceptions this thread took in our handler so far (timers on).
pub fn exceptions_taken() -> u32 {
    LOCAL.try_with(|l| l.exc_all.get()).unwrap_or(0)
}

/// mac: for `crate::diag_step`'s probes: this thread's processor time (ns)
/// as [`hold_probe`] reads it (a reading at most ~1 ms old, else a fresh
/// one), how old it was (ticks), the exceptions taken so far, and the
/// ticks spent in our exception handler so far (`None` with the gap
/// tracker off: the handler is timed only then).
pub(crate) fn probe_reading(now: u64) -> (Option<u64>, u64, u32, Option<u64>) {
    let gaps = crate::diag_time::gaps_running();
    LOCAL
        .try_with(|l| {
            let exc = l.exc_all.get();
            let exc_ticks = gaps.then(|| l.exc_ticks.get());
            let at = l.cpu_at.get();
            if at != 0 && now.saturating_sub(at) < crate::diag_time::ms_ticks() {
                return (Some(l.cpu_ns.get()), now.saturating_sub(at), exc, exc_ticks);
            }
            let cpu = cpu_now();
            if let Some(c) = cpu {
                l.cpu_ns.set(c);
                l.cpu_at.set(now);
            }
            (cpu, 0, exc, exc_ticks)
        })
        .unwrap_or((None, 0, 0, None))
}

/// mac: this thread's processor time (ns) now (one bridge call), its
/// exceptions and handler ticks so far, for the end of a slow step.
pub(crate) fn probe_now() -> (Option<u64>, u32, Option<u64>) {
    let gaps = crate::diag_time::gaps_running();
    let cpu = cpu_now();
    LOCAL
        .try_with(|l| (cpu, l.exc_all.get(), gaps.then(|| l.exc_ticks.get())))
        .unwrap_or((cpu, 0, None))
}

/// mac: this thread's id (read once per thread).
pub(crate) fn this_tid() -> u32 {
    LOCAL.try_with(tid).unwrap_or(0)
}

/// mac: a thread's name for the report lines (asks Wine: not on a hot path).
pub(crate) fn name_of(id: u32) -> String {
    thread_name(id)
}

/// One `tracing::warn` line for a lock hold of `min_ms` or more (at most
/// one per lock every 250 ms), called just after the lock was let go:
/// `lock`, `site`, the holder (id, name), the hold, the processor time the
/// holder used meanwhile, the exceptions it took, `extra()`, and its stack
/// now (this thread's own, as the gap tracker takes it).
pub fn long_hold(lock: &'static str, site: &str, held_ticks: u64, min_ms: f64, probe: &HoldProbe, extra: impl FnOnce() -> String) {
    let npt = crate::diag_time::ns_per_tick();
    let held_ms = held_ticks as f64 * npt / 1e6;
    if held_ms < min_ms {
        return;
    }
    static LAST: std::sync::Mutex<Vec<(&'static str, u64)>> = std::sync::Mutex::new(Vec::new());
    let now = crate::diag_time::now();
    {
        let Ok(mut last) = LAST.try_lock() else { return };
        let gap = (250.0e6 / npt) as u64;
        match last.iter_mut().find(|(l, _)| *l == lock) {
            Some((_, at)) if now.saturating_sub(*at) < gap => return,
            Some((_, at)) => *at = now,
            None => last.push((lock, now)),
        }
    }
    let cpu = match (probe.cpu, cpu_now()) {
        (Some(a), Some(b)) => format!("{:.1}", b.saturating_sub(a) as f64 / 1e6),
        _ => "?".into(),
    };
    let exc = exceptions_taken().wrapping_sub(probe.exc);
    let id = LOCAL.try_with(tid).unwrap_or(0);
    let mut stack = [0u64; FRAMES];
    let (n, fp) = capture(&mut stack);
    let places = place_all(&stack[..n]);
    tracing::warn!(
        lock,
        site,
        thread = id,
        name = %thread_name(id),
        hold_ms = format_args!("{held_ms:.1}"),
        cpu_ms = %cpu,
        cpu_stale_ms = format_args!("{:.1}", probe.stale as f64 * npt / 1e6),
        exceptions = exc,
        extra = %extra(),
        stack = %format!("{}{}", if fp { "(fp)" } else { "" }, places),
        "metal long lock hold"
    );
}

/// `mod+0xrva<-...` for `frames`, with the loaded images listed at most
/// every 10 s (raw addresses while another thread lists them).
fn place_all(frames: &[u64]) -> String {
    #[cfg(windows)]
    {
        static MODULES: std::sync::Mutex<Option<(crate::profile::report::Modules, std::time::Instant)>> =
            std::sync::Mutex::new(None);
        if let Ok(mut m) = MODULES.try_lock() {
            if m.as_ref().is_none_or(|(_, at)| at.elapsed() >= std::time::Duration::from_secs(10)) {
                *m = Some((list_modules(), std::time::Instant::now()));
            }
            if let Some((mods, _)) = m.as_ref() {
                return frames.iter().map(|&a| mods.place(a)).collect::<Vec<_>>().join("<-");
            }
        }
    }
    frames.iter().map(|a| format!("{a:#x}")).collect::<Vec<_>>().join("<-")
}

/// Records the gap from `last` to `now` ended by an entry into `next`.
#[cold]
#[inline(never)]
fn gap(l: &Local, next: Slot, last: u64, now: u64) {
    if own(l) {
        return;
    }
    let cpu_then = (l.cpu_at.get() != 0).then(|| (l.cpu_ns.get(), l.cpu_at.get()));
    let cpu = cpu_now();
    let (cpu_ns, stale) = match (cpu, cpu_then) {
        (Some(c), Some((then, at))) => (Some(c.saturating_sub(then)), last.saturating_sub(at)),
        _ => (None, 0),
    };
    if let Some(c) = cpu {
        l.cpu_ns.set(c);
        l.cpu_at.set(now);
    }
    let id = tid(l);
    let sub = id == LAST_SUBMITTER.load(Relaxed) || id == LAST_PRESENTER.load(Relaxed);
    let mut g = Gap {
        tid: id,
        prev: l.last_slot.get(),
        next: next as u16,
        sub,
        fp: false,
        frames: 0,
        end: now,
        gap: now - last,
        cpu_ns,
        stale,
        exc: l.exc_ticks.get().wrapping_sub(l.exc_mark.get()),
        exc_n: l.exc_n.get().wrapping_sub(l.exc_n_mark.get()),
        stack: [0; FRAMES],
    };
    let (n, fp) = capture(&mut g.stack);
    g.frames = n as u8;
    g.fp = fp;
    push(&g);
}

/// A recorded gap. Times in ticks except `cpu_ns`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Gap {
    pub(crate) tid: u32,
    /// Slots (index in `diag_time::NAMES`) exited before and entered after.
    pub(crate) prev: u16,
    pub(crate) next: u16,
    /// The thread had last called `ExecuteCommandLists` or `PresentX`.
    pub(crate) sub: bool,
    /// The stack is from the frame-pointer chain.
    pub(crate) fp: bool,
    pub(crate) frames: u8,
    /// The gap's end and length.
    pub(crate) end: u64,
    pub(crate) gap: u64,
    /// Processor time used in it (`None`: unknown).
    pub(crate) cpu_ns: Option<u64>,
    /// How much older than the gap's start the "before" reading was.
    pub(crate) stale: u64,
    /// Time and calls in our exception handler during it.
    pub(crate) exc: u64,
    pub(crate) exc_n: u32,
    /// Return addresses minus one, the title's first.
    pub(crate) stack: [u64; FRAMES],
}

const SUB: u64 = 1;
const CPU: u64 = 2;
const FP: u64 = 4;

/// Puts `g` into the ring (dropped, and counted, if its entry is being
/// written by another).
pub(crate) fn push(g: &Gap) {
    let idx = HEAD.fetch_add(1, Relaxed);
    let e = &RING[(idx % CAP as u64) as usize].0;
    let cur = e[0].load(Relaxed);
    if cur & 1 == 1 || e[0].compare_exchange(cur, 2 * idx + 1, Acquire, Relaxed).is_err() {
        DROPPED.fetch_add(1, Relaxed);
        return;
    }
    fence(Release);
    let flags = (if g.sub { SUB } else { 0 }) | (if g.cpu_ns.is_some() { CPU } else { 0 }) | (if g.fp { FP } else { 0 });
    e[1].store(u64::from(g.tid) | u64::from(g.prev) << 32 | u64::from(g.next) << 48, Relaxed);
    e[2].store(flags | u64::from(g.frames) << 8 | u64::from(g.exc_n) << 32, Relaxed);
    e[3].store(g.end, Relaxed);
    e[4].store(g.gap, Relaxed);
    e[5].store(g.cpu_ns.unwrap_or(0), Relaxed);
    e[6].store(g.stale, Relaxed);
    e[7].store(g.exc, Relaxed);
    for (w, f) in e[8..].iter().zip(g.stack) {
        w.store(f, Relaxed);
    }
    e[0].store(2 * idx + 2, Release);
}

/// What reading record `idx` found.
#[derive(Debug, PartialEq, Eq)]
enum Read {
    Done(Gap),
    /// Not written yet (or its writer dropped it).
    Pending,
    /// Overwritten by a later record.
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
    let flags = w[2];
    Read::Done(Gap {
        tid: w[1] as u32,
        prev: (w[1] >> 32) as u16,
        next: (w[1] >> 48) as u16,
        sub: flags & SUB != 0,
        fp: flags & FP != 0,
        frames: ((flags >> 8) as u8).min(FRAMES as u8),
        end: w[3],
        gap: w[4],
        cpu_ns: (flags & CPU != 0).then_some(w[5]),
        stale: w[6],
        exc: w[7],
        exc_n: (flags >> 32) as u32,
        stack: std::array::from_fn(|i| w[8 + i]),
    })
}

/// How a gap was spent, by its processor time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Class {
    /// Processor time ≥ 70% of the gap.
    Running,
    /// ≤ 30%.
    Blocked,
    Mixed,
    /// No processor time read.
    Unknown,
}

pub(crate) fn class(gap_ns: f64, cpu_ns: Option<f64>) -> Class {
    match cpu_ns {
        None => Class::Unknown,
        Some(c) if c >= 0.7 * gap_ns => Class::Running,
        Some(c) if c <= 0.3 * gap_ns => Class::Blocked,
        Some(_) => Class::Mixed,
    }
}

/// Gaps summed by class (ms), and split by their processor time.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Sums {
    pub(crate) n: u64,
    pub(crate) ms: f64,
    pub(crate) running: f64,
    pub(crate) blocked: f64,
    pub(crate) mixed: f64,
    pub(crate) unknown: f64,
    /// Of the gaps with a processor time: the time on a processor (at
    /// most the gap) and the rest (blocked, waiting or descheduled).
    pub(crate) on_cpu: f64,
    pub(crate) off_cpu: f64,
}

impl Sums {
    fn add(&mut self, g: &Gap, ns_per_tick: f64) {
        let ns = g.gap as f64 * ns_per_tick;
        let ms = ns / 1e6;
        self.n += 1;
        self.ms += ms;
        match class(ns, g.cpu_ns.map(|c| c as f64)) {
            Class::Running => self.running += ms,
            Class::Blocked => self.blocked += ms,
            Class::Mixed => self.mixed += ms,
            Class::Unknown => self.unknown += ms,
        }
        if let Some(c) = g.cpu_ns {
            let on = (c as f64 / 1e6).min(ms);
            self.on_cpu += on;
            self.off_cpu += ms - on;
        }
    }

    /// The split by processor time: `(ms=,cpu=,blocked=,cpu_unknown=)`.
    fn cpu_text(&self) -> String {
        format!("(ms={:.1},cpu={:.1},blocked={:.1},cpu_unknown={:.1})", self.ms, self.on_cpu, self.off_cpu, self.unknown)
    }

    fn text(&self) -> String {
        format!(
            "(n={},ms={:.1},running={:.1},blocked={:.1},mixed={:.1},cpu_unknown={:.1})",
            self.n, self.ms, self.running, self.blocked, self.mixed, self.unknown
        )
    }
}

/// The gaps that ended in a frame (`from` its start, in ticks), the
/// longest part inside the frame first (at most 64).
#[derive(Clone, Debug, Default)]
pub(crate) struct Top {
    pub(crate) gaps: Vec<Gap>,
    pub(crate) from: u64,
}

impl Top {
    const KEEP: usize = 64;

    /// The part of `g` inside the frame (ticks): from its start, or the
    /// frame's if it began before, to its end.
    pub(crate) fn in_frame(&self, g: &Gap) -> u64 {
        g.end.saturating_sub(g.end.saturating_sub(g.gap).max(self.from))
    }

    fn offer(&mut self, g: Gap) {
        let len = self.in_frame(&g);
        let at = self.gaps.partition_point(|k| self.in_frame(k) >= len);
        if at < Self::KEEP {
            self.gaps.insert(at, g);
            self.gaps.truncate(Self::KEEP);
        }
    }
}

/// The ring's reader: `crate::metal`'s present, once per frame.
#[derive(Default)]
pub(crate) struct Reader {
    /// The next record to read, and a record found unwritten last time.
    next: u64,
    stuck: Option<u64>,
    /// Since the last window line: all threads, the submitting ones.
    all: Sums,
    sub: Sums,
    lost: u64,
    dropped_seen: u64,
    /// Thread names (cleared with each window line).
    names: std::collections::HashMap<u32, String>,
    #[cfg(windows)]
    modules: Option<(crate::profile::report::Modules, std::time::Instant)>,
}

impl Reader {
    /// Reads every record written since the last call into the window's
    /// sums; the gaps that ended in `from..=to` (ticks; `from` the frame's
    /// start), the longest part inside the frame first.
    pub(crate) fn scan(&mut self, from: u64, to: u64, ns_per_tick: f64) -> Top {
        let mut top = Top { gaps: Vec::new(), from };
        let head = HEAD.load(Acquire);
        if head.saturating_sub(self.next) > CAP as u64 {
            self.lost += head - self.next - CAP as u64;
            self.next = head - CAP as u64;
        }
        while self.next < head {
            let idx = self.next;
            match read(idx) {
                Read::Done(g) => {
                    self.all.add(&g, ns_per_tick);
                    if g.sub {
                        self.sub.add(&g, ns_per_tick);
                    }
                    if g.end >= from && g.end <= to {
                        top.offer(g);
                    }
                }
                Read::Gone => self.lost += 1,
                Read::Pending => {
                    // Being written: look again next frame, once; a record
                    // still missing then was dropped.
                    if self.stuck != Some(idx) {
                        self.stuck = Some(idx);
                        break;
                    }
                }
            }
            self.next += 1;
        }
        top
    }

    /// The window's sums, and resets them: `all(...) sub(...) sub_cpu(...)`
    /// (`sub`: the threads that last called `ExecuteCommandLists` /
    /// `PresentX`; `sub_cpu`: their gaps split by processor time).
    pub(crate) fn window_text(&mut self) -> String {
        let dropped = DROPPED.load(Relaxed);
        let text = format!(
            "min_ms={} all{} sub{} sub_cpu{} lost={} dropped={}",
            gap_ms(),
            self.all.text(),
            self.sub.text(),
            self.sub.cpu_text(),
            self.lost,
            dropped - self.dropped_seen
        );
        (self.all, self.sub, self.lost, self.dropped_seen) = (Sums::default(), Sums::default(), 0, dropped);
        self.names.clear();
        text
    }

    /// `[sum(...); entry; ...; left_out(...)]` for a frame's gaps (see
    /// [`format_top`]; empty: `[]`).
    pub(crate) fn text(&mut self, top: &Top, ns_per_tick: f64) -> String {
        #[cfg(windows)]
        self.refresh_modules(top);
        let mut names = std::mem::take(&mut self.names);
        let text = format_top(
            top,
            ns_per_tick,
            |id| names.entry(id).or_insert_with(|| thread_name(id)).clone(),
            |at| self.place(at),
        );
        self.names = names;
        text
    }

    #[cfg(windows)]
    fn place(&self, at: u64) -> String {
        match &self.modules {
            Some((m, _)) => m.place(at),
            None => format!("{at:#x}"),
        }
    }

    #[cfg(not(windows))]
    fn place(&self, at: u64) -> String {
        format!("{at:#x}")
    }

    /// The loaded images, listed again if an address is in none of them
    /// (at most every 2 s).
    #[cfg(windows)]
    fn refresh_modules(&mut self, top: &Top) {
        let missing = |m: &crate::profile::report::Modules| {
            top.gaps.iter().any(|g| g.stack[..usize::from(g.frames)].iter().any(|&a| m.find(a).is_none()))
        };
        let stale = match &self.modules {
            None => true,
            Some((m, at)) => at.elapsed() >= std::time::Duration::from_secs(2) && missing(m),
        };
        if stale && !top.gaps.is_empty() {
            self.modules = Some((list_modules(), std::time::Instant::now()));
        }
    }
}

/// [`Reader::text`] with names and images kept here, for a thread other than
/// the presenting one (the names are read again every 5 s).
pub(crate) fn text_shared(top: &Top, ns_per_tick: f64) -> String {
    static SHARED: std::sync::Mutex<Option<(Reader, std::time::Instant)>> = std::sync::Mutex::new(None);
    let mut shared = SHARED.lock().unwrap_or_else(|e| e.into_inner());
    let (reader, since) = shared.get_or_insert_with(|| (Reader::default(), std::time::Instant::now()));
    if since.elapsed() >= std::time::Duration::from_secs(5) {
        reader.names.clear();
        *since = std::time::Instant::now();
    }
    reader.text(top, ns_per_tick)
}

/// Gaps of other threads shorter than this inside the frame are not listed.
const OTHER_MIN_MS: f64 = 20.0;
/// Entries listed: of the submitting / presenting threads, of the others.
const SUB_ENTRIES: usize = 3;
const OTHER_ENTRIES: usize = 3;
/// A gap of another thread this long with under 1% of it on a processor
/// reads as a worker pool's idle wait.
const IDLE_MS: f64 = 2000.0;

/// The text of `top` (see [`Reader::text`]): the holes that explain this
/// frame. First, per submitting / presenting thread (`*`), the sum of its
/// gaps inside the frame and how much of that it spent on a processor
/// (each gap's processor time taken in proportion to its part inside the
/// frame) or not; then its longest gaps, and up to 3 other threads'
/// longest, each `gap=<inside the frame ms>` (`/<whole gap ms>` if it began
/// before the frame; `cpu` is the whole gap's). Other threads are left
/// out with under 20 ms inside the frame, as likely idle waits (a gap of 2 s
/// or more with under 1% on a processor), and with a stack of only the
/// thread start (kernel32 / ntdll) unless nothing else is left; the last
/// item counts what was left out.
fn format_top(top: &Top, ns_per_tick: f64, mut name: impl FnMut(u32) -> String, mut place: impl FnMut(u64) -> String) -> String {
    use std::fmt::Write;
    let ms = |ticks: u64| ticks as f64 * ns_per_tick / 1e6;
    let slot = |i: u16| NAMES.get(usize::from(i)).copied().unwrap_or("?");
    let mut items: Vec<String> = Vec::new();
    // The submitting / presenting threads: their sums.
    let mut subs: Vec<u32> = Vec::new();
    for g in top.gaps.iter().filter(|g| g.sub) {
        if !subs.contains(&g.tid) {
            subs.push(g.tid);
        }
    }
    for &tid in &subs {
        let (mut n, mut inside, mut on, mut unknown) = (0, 0.0, 0.0, 0.0);
        for g in top.gaps.iter().filter(|g| g.tid == tid) {
            let part = ms(top.in_frame(g));
            n += 1;
            inside += part;
            match g.cpu_ns {
                Some(c) if g.gap > 0 => on += (c as f64 / 1e6 * top.in_frame(g) as f64 / g.gap as f64).min(part),
                Some(_) => {}
                None => unknown += part,
            }
        }
        let mut t = format!("sum(thr={tid}*: n={n} in_frame={inside:.1} cpu={on:.1} blocked={:.1}", inside - on - unknown);
        if unknown > 0.0 {
            let _ = write!(t, " cpu_unknown={unknown:.1}");
        }
        t.push(')');
        items.push(t);
    }
    // Their longest gaps, then the others' (one per thread).
    let mut stack_text: Vec<Option<Vec<String>>> = vec![None; top.gaps.len()];
    let mut places = |i: usize, g: &Gap| -> Vec<String> {
        stack_text[i].get_or_insert_with(|| g.stack[..usize::from(g.frames)].iter().map(|&a| place(a)).collect()).clone()
    };
    let start_only = |frames: &[String]| {
        !frames.is_empty()
            && frames.iter().all(|f| {
                let f = f.to_ascii_lowercase();
                f.starts_with("kernel32.dll+") || f.starts_with("ntdll.dll+")
            })
    };
    let mut chosen: Vec<usize> = top.gaps.iter().enumerate().filter(|(_, g)| g.sub).map(|(i, _)| i).take(SUB_ENTRIES).collect();
    let (mut idle, mut short, mut more, mut starts) = (Vec::new(), 0, 0, Vec::new());
    let mut others: Vec<usize> = Vec::new();
    let mut seen: Vec<u32> = subs.clone();
    for (i, g) in top.gaps.iter().enumerate() {
        if g.sub || seen.contains(&g.tid) {
            continue;
        }
        seen.push(g.tid);
        let whole = ms(g.gap);
        if whole >= IDLE_MS && g.cpu_ns.is_some_and(|c| (c as f64 / 1e6) < 0.01 * whole) {
            idle.push(g.tid);
        } else if ms(top.in_frame(g)) < OTHER_MIN_MS {
            short += 1;
        } else if start_only(&places(i, g)) {
            starts.push(i);
        } else if others.len() < OTHER_ENTRIES {
            others.push(i);
        } else {
            more += 1;
        }
    }
    // Thread starts only if nothing else is left.
    let starts_n = if others.is_empty() {
        others.extend(starts.iter().take(OTHER_ENTRIES));
        starts.len().saturating_sub(OTHER_ENTRIES)
    } else {
        starts.len()
    };
    chosen.extend(others);
    for i in chosen {
        let g = &top.gaps[i];
        let mut out = format!("thr={}{}", g.tid, if g.sub { "*" } else { "" });
        let n = name(g.tid);
        if !n.is_empty() {
            let _ = write!(out, " name=\"{n}\"");
        }
        let inside = top.in_frame(g);
        let _ = write!(out, " gap={:.1}", ms(inside));
        if inside < g.gap {
            let _ = write!(out, "/{:.1}", ms(g.gap));
        }
        match g.cpu_ns {
            Some(c) => {
                let _ = write!(out, " cpu={:.1}", c as f64 / 1e6);
            }
            None => out.push_str(" cpu=?"),
        }
        let _ = write!(
            out,
            " stale={:.1} exc={:.1}(n={}) prev={} next={} stack{}=",
            ms(g.stale),
            ms(g.exc),
            g.exc_n,
            slot(g.prev),
            slot(g.next),
            if g.fp { "(fp)" } else { "" }
        );
        let frames = places(i, g);
        if frames.is_empty() {
            out.push('-');
        }
        out.push_str(&frames.join("<-"));
        items.push(out);
    }
    if !idle.is_empty() || short + more + starts_n > 0 {
        let mut t = String::from("left_out(");
        if !idle.is_empty() {
            let ids: Vec<String> = idle.iter().take(6).map(u32::to_string).collect();
            let _ = write!(t, "idle={}{} ", ids.join(","), if idle.len() > 6 { ",..." } else { "" });
        }
        let _ = write!(t, "under_{OTHER_MIN_MS}ms={short} thread_start={starts_n} more={more})");
        items.push(t);
    }
    format!("[{}]", items.join("; "))
}

/// Copies into `out` the frames of `raw` after the leading ones inside
/// `lo..hi` (our executable); how many.
fn keep(raw: &[u64], lo: u64, hi: u64, out: &mut [u64; FRAMES]) -> usize {
    let mut n = 0;
    for &f in raw.iter().skip_while(|&&f| f >= lo && f < hi) {
        if n == FRAMES {
            break;
        }
        out[n] = f;
        n += 1;
    }
    n
}

/// Return addresses (minus one) by the frame-pointer chain from `rbp`,
/// reading only inside `rsp..high` (the stack's live, committed part).
fn fp_chain(mut rbp: usize, rsp: usize, high: usize, out: &mut [u64]) -> usize {
    let mut n = 0;
    while n < out.len() && rbp >= rsp && rbp.is_multiple_of(8) && rbp.checked_add(16).is_some_and(|e| e <= high) {
        // SAFETY: `rbp..rbp + 16` lies in the thread's live stack.
        let (next, ret) = unsafe { ((rbp as *const usize).read(), ((rbp + 8) as *const usize).read()) };
        if ret == 0 {
            break;
        }
        out[n] = ret as u64 - 1;
        n += 1;
        if next <= rbp {
            break;
        }
        rbp = next;
    }
    n
}

/// This thread's call stack, the title's frames first (see the module
/// text): how many, and whether from the frame-pointer chain.
#[cfg(windows)]
#[inline(never)]
fn capture(out: &mut [u64; FRAMES]) -> (usize, bool) {
    use windows_sys::Win32::System::Diagnostics::Debug::{CONTEXT, RtlCaptureContext};
    use windows_sys::Win32::System::Threading::GetCurrentThreadStackLimits;

    use crate::profile::walk::{Copied, walk};

    #[repr(C, align(16))]
    struct Aligned(CONTEXT);
    const RAW: usize = 64;

    let (mut low, mut high) = (0usize, 0usize);
    // SAFETY: two words of ours; reads this thread's block.
    unsafe { GetCurrentThreadStackLimits(&mut low, &mut high) };
    // SAFETY: a zeroed CONTEXT is valid; the call fills it (16-byte aligned).
    let mut context: Aligned = unsafe { std::mem::zeroed() };
    // SAFETY: writes this thread's registers into our CONTEXT.
    unsafe { RtlCaptureContext(&mut context.0) };
    let rsp = context.0.Rsp as usize;
    let rbp = context.0.Rbp as usize;
    // On a stack the thread block does not describe (a stack of the
    // title's own): no walk.
    if rsp < low || rsp >= high || high - rsp < 64 {
        return (0, false);
    }
    let (lo, hi) = exe_range();
    let mut raw = [0u64; RAW];
    let copied = Copied { base: rsp, room: high - rsp, offset: 0, got: high - rsp };
    // SAFETY: the "copy" is the live stack itself, from our stack pointer
    // to the stack's base: every step is checked to read inside it.
    let n = unsafe { walk(&mut context.0, &copied, low, high, &mut raw) };
    let kept = keep(&raw[..n], lo, hi, out);
    if kept >= 2 {
        return (kept, false);
    }
    let mut chain = [0u64; RAW];
    let m = fp_chain(rbp, rsp, high, &mut chain);
    let mut by_chain = [0u64; FRAMES];
    let kept_chain = keep(&chain[..m], lo, hi, &mut by_chain);
    if kept_chain > kept {
        *out = by_chain;
        return (kept_chain, true);
    }
    (kept, false)
}

#[cfg(not(windows))]
fn capture(_out: &mut [u64; FRAMES]) -> (usize, bool) {
    (0, false)
}

/// gdk-run.exe's address range (ours: every frame of our layer).
#[cfg(windows)]
fn exe_range() -> (u64, u64) {
    static RANGE: std::sync::OnceLock<(u64, u64)> = std::sync::OnceLock::new();
    *RANGE.get_or_init(|| {
        // SAFETY: the executable's mapped headers: `e_lfanew` at 0x3c, then
        // `SizeOfImage` at 56 into the optional header (after the 4-byte
        // signature and the 20-byte file header).
        unsafe {
            let base = windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(std::ptr::null()) as usize;
            if base == 0 {
                return (0, 0);
            }
            let pe = ((base + 0x3c) as *const u32).read_unaligned() as usize;
            let size = ((base + pe + 24 + 56) as *const u32).read_unaligned();
            (base as u64, base as u64 + u64::from(size))
        }
    })
}

/// A thread's name (`GetThreadDescription`), empty if none.
#[cfg(windows)]
fn thread_name(id: u32) -> String {
    use windows_sys::Win32::Foundation::{CloseHandle, LocalFree};
    use windows_sys::Win32::System::Threading::{GetThreadDescription, OpenThread, THREAD_QUERY_LIMITED_INFORMATION};
    // SAFETY: a handle we close; the system allocates the string and we
    // free it with LocalFree.
    unsafe {
        let h = OpenThread(THREAD_QUERY_LIMITED_INFORMATION, 0, id);
        if h.is_null() {
            return String::new();
        }
        let mut name = std::ptr::null_mut();
        let mut text = String::new();
        if GetThreadDescription(h, &mut name) >= 0 && !name.is_null() {
            let len = (0..256).take_while(|&i| *name.add(i) != 0).count();
            text = String::from_utf16_lossy(std::slice::from_raw_parts(name, len)).replace('"', "'");
        }
        if !name.is_null() {
            LocalFree(name.cast());
        }
        CloseHandle(h);
        text
    }
}

#[cfg(not(windows))]
fn thread_name(_id: u32) -> String {
    String::new()
}

/// The loaded images, from a snapshot (the title's are named
/// `macbox-image-<hash>.dll`). Toolhelp reads the loader's list through
/// the process's memory, without the loader lock.
#[cfg(windows)]
fn list_modules() -> crate::profile::report::Modules {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, MODULEENTRY32W, Module32FirstW, Module32NextW, TH32CS_SNAPMODULE,
    };

    use crate::profile::report::{Kind, Module, Modules};
    let mut list = Vec::new();
    // SAFETY: a snapshot of this process's modules read with a record of
    // the size it says, and closed.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPMODULE, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return Modules::default();
        }
        let mut entry: MODULEENTRY32W = std::mem::zeroed();
        entry.dwSize = size_of::<MODULEENTRY32W>() as u32;
        let mut more = Module32FirstW(snapshot, &mut entry) != 0;
        while more {
            let len = entry.szModule.iter().position(|&c| c == 0).unwrap_or(entry.szModule.len());
            list.push(Module {
                name: String::from_utf16_lossy(&entry.szModule[..len]),
                base: entry.modBaseAddr as u64,
                size: u64::from(entry.modBaseSize),
                kind: Kind::System,
                note: String::new(),
            });
            more = Module32NextW(snapshot, &mut entry) != 0;
        }
        CloseHandle(snapshot);
    }
    Modules::new(list)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diag_time::TEST_SERIAL;

    fn gap(tid: u32, gap: u64, end: u64, cpu: Option<u64>) -> Gap {
        Gap {
            tid,
            prev: Slot::QExecute as u16,
            next: Slot::QPresent as u16,
            sub: tid == 1,
            fp: false,
            frames: 2,
            end,
            gap,
            cpu_ns: cpu,
            stale: 3,
            exc: 0,
            exc_n: 0,
            stack: std::array::from_fn(|i| 0x1000 + i as u64),
        }
    }

    /// A reader that starts at the ring's current head.
    fn reader() -> Reader {
        Reader { next: HEAD.load(Relaxed), ..Reader::default() }
    }

    #[test]
    fn classes_split_at_30_and_70_percent() {
        assert_eq!(class(100.0, Some(70.0)), Class::Running);
        assert_eq!(class(100.0, Some(120.0)), Class::Running);
        assert_eq!(class(100.0, Some(30.0)), Class::Blocked);
        assert_eq!(class(100.0, Some(0.0)), Class::Blocked);
        assert_eq!(class(100.0, Some(50.0)), Class::Mixed);
        assert_eq!(class(100.0, None), Class::Unknown);
    }

    /// Frames inside 0x9000.. are the thread start (kernel32), others the
    /// title's.
    fn place(a: u64) -> String {
        if a >= 0x9000 { format!("kernel32.dll+{a:#x}") } else { format!("m+{a:#x}") }
    }

    #[test]
    fn records_round_trip_and_a_frame_lists_the_holes_that_explain_it() {
        let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let mut r = reader();
        const MS: u64 = 1_000_000;
        // The frame: 100 to 200 ms (1 ns per tick: ticks are ns).
        for (tid, len, end, cpu) in [
            // The submitting thread (tid 1): two gaps, 50 and 30 ms inside.
            (1, 50 * MS, 150 * MS, Some(45 * MS)),
            (1, 30 * MS, 190 * MS, Some(0)),
            (2, 30 * MS, 180 * MS, Some(MS)),
            // Began 40 ms before the frame: 50 of its 90 ms inside.
            (3, 90 * MS, 150 * MS, None),
            // 15 ms inside: left out.
            (4, 40 * MS, 115 * MS, Some(20 * MS)),
            // Idle for 43 s, 7.5 ms on a processor: a worker pool's wait.
            (5, 43_771 * MS, 190 * MS, Some(7_500_000)),
            // Only the thread start on its stack: left out (others exist).
            (6, 60 * MS, 199 * MS, Some(0)),
            // Ended after the frame: not in it.
            (7, 99 * MS, 250 * MS, Some(0)),
            (8, 25 * MS, 170 * MS, Some(0)),
            (9, 24 * MS, 170 * MS, Some(0)),
            (10, 23 * MS, 170 * MS, Some(0)),
        ] {
            let mut g = gap(tid, len, end, cpu);
            if tid == 6 {
                g.stack = std::array::from_fn(|i| 0x9000 + i as u64);
            }
            push(&g);
        }
        let top = r.scan(100 * MS, 200 * MS, 1.0);
        assert_eq!(top.gaps.len(), 10, "the one ending after the frame left out");
        // Ranked by the part inside the frame: the idle one first (90 ms).
        assert_eq!((top.gaps[0].tid, top.in_frame(&top.gaps[0])), (5, 90 * MS));
        let text = format_top(&top, 1.0, |id| if id == 1 { "Render".into() } else { String::new() }, place);
        let items: Vec<&str> = text.trim_matches(['[', ']']).split("; ").collect();
        assert_eq!(items[0], "sum(thr=1*: n=2 in_frame=80.0 cpu=45.0 blocked=35.0)", "{text}");
        assert_eq!(
            items[1],
            "thr=1* name=\"Render\" gap=50.0 cpu=45.0 stale=0.0 exc=0.0(n=0) prev=q.execute next=q.present stack=m+0x1000<-m+0x1001"
        );
        assert!(items[2].starts_with("thr=1* name=\"Render\" gap=30.0 cpu=0.0 "), "{text}");
        assert!(items[3].starts_with("thr=3 gap=50.0/90.0 cpu=? "), "{text}");
        assert!(items[4].starts_with("thr=2 gap=30.0 cpu=1.0 "), "{text}");
        assert!(items[5].starts_with("thr=8 gap=25.0 "), "{text}");
        assert_eq!(items[6], "left_out(idle=5 under_20ms=1 thread_start=1 more=2)", "{text}");
        assert_eq!(items.len(), 7, "{text}");
        // All eleven went into the window's sums; the split for tid 1.
        let w = r.window_text();
        assert!(w.contains("all(n=11,"), "{w}");
        assert!(w.contains("sub(n=2,ms=80.0,running=50.0,blocked=30.0,mixed=0.0,"), "{w}");
        assert!(w.contains("sub_cpu(ms=80.0,cpu=45.0,blocked=35.0,cpu_unknown=0.0)"), "{w}");
        assert!(r.window_text().contains("all(n=0,"));
        // Nothing new: nothing read again.
        assert!(r.scan(0, u64::MAX, 1.0).gaps.is_empty());
    }

    #[test]
    fn a_clipped_gap_of_the_submitter_counts_only_its_part_in_the_sum() {
        const MS: u64 = 1_000_000;
        // 100 ms gap, 60 of it before the frame, 50 ms on a processor in all:
        // 40% of it inside, so 20 ms of the processor time.
        let top = Top { gaps: vec![gap(1, 100 * MS, 140 * MS, Some(50 * MS))], from: 100 * MS };
        let text = format_top(&top, 1.0, |_| String::new(), place);
        assert!(text.starts_with("[sum(thr=1*: n=1 in_frame=40.0 cpu=20.0 blocked=20.0); thr=1* gap=40.0/100.0 cpu=50.0 "), "{text}");
    }

    #[test]
    fn thread_starts_are_listed_when_nothing_else_is_left() {
        const MS: u64 = 1_000_000;
        let mut g = gap(6, 60 * MS, 160 * MS, Some(0));
        g.stack = std::array::from_fn(|i| 0x9000 + i as u64);
        let top = Top { gaps: vec![g], from: 100 * MS };
        let text = format_top(&top, 1.0, |_| String::new(), place);
        assert!(text.starts_with("[thr=6 gap=60.0 cpu=0.0 "), "{text}");
        assert!(text.contains("stack=kernel32.dll+0x9000<-kernel32.dll+0x9001]"), "{text}");
    }

    #[test]
    fn overwritten_records_count_as_lost() {
        let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let mut r = reader();
        for i in 0..(CAP as u64 + 10) {
            push(&gap(7, 1 + i, i, Some(0)));
        }
        let top = r.scan(0, u64::MAX, 1.0);
        assert_eq!(top.gaps[0].gap, CAP as u64 + 10, "the newest survive");
        let w = r.window_text();
        assert!(w.contains(&format!("all(n={CAP},")), "{w}");
        assert!(w.contains("lost=10"), "{w}");
    }

    #[test]
    fn an_unwritten_record_is_waited_for_once() {
        let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let mut r = reader();
        // A writer took an index and has not written (or dropped) it.
        HEAD.fetch_add(1, Relaxed);
        push(&gap(8, 5, 5, None));
        assert!(r.scan(0, u64::MAX, 1.0).gaps.is_empty(), "stops at the unwritten one");
        let top = r.scan(0, u64::MAX, 1.0);
        assert_eq!(top.gaps.len(), 1, "then skips it");
        assert_eq!(top.gaps[0].tid, 8);
    }

    #[test]
    fn leading_frames_of_ours_are_skipped() {
        let mut out = [0; FRAMES];
        assert_eq!(keep(&[0x10, 0x18, 0x50, 0x60], 0x10, 0x20, &mut out), 2);
        assert_eq!(&out[..2], &[0x50, 0x60]);
        let raw: Vec<u64> = (0..40).collect();
        assert_eq!(keep(&raw, 100, 200, &mut out), FRAMES);
    }

    #[test]
    fn the_frame_pointer_chain_stays_in_the_stack() {
        // A fake stack: frames at words 0, 4 and 8 (rbp, return address).
        let mut stack = [0usize; 16];
        let base = stack.as_ptr() as usize;
        stack[0] = base + 32;
        stack[1] = 0x1111;
        stack[4] = base + 64;
        stack[5] = 0x2222;
        stack[8] = base + 4096; // Outside: the chain stops after this frame.
        stack[9] = 0x3333;
        let high = base + size_of_val(&stack);
        let mut out = [0u64; 8];
        let n = fp_chain(base, base, high, &mut out);
        assert_eq!(&out[..n], &[0x1110, 0x2221, 0x3332]);
        // A frame pointer below the stack pointer or misaligned: nothing.
        assert_eq!(fp_chain(base, base + 8, high, &mut out), 0);
        assert_eq!(fp_chain(base + 4, base, high, &mut out), 0);
    }

    #[test]
    fn scopes_record_the_gap_between_them() {
        let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        crate::diag_time::force_gaps(5.0);
        let mut r = reader();
        // A fresh thread (the test runner's threads are named: ours, so not
        // recorded; this one is unnamed like a title thread).
        std::thread::spawn(|| {
            {
                let _a = crate::diag_time::scope(Slot::QExecute);
                // Nested: no gap at its entry.
                let _b = crate::diag_time::scope(Slot::QExecutePump);
            }
            std::thread::sleep(std::time::Duration::from_millis(12));
            {
                // Inside the exception handler: not counted.
                let _h = handler();
                let _c = crate::diag_time::scope(Slot::QSignal);
            }
            let _d = crate::diag_time::scope(Slot::QPresent);
            drop(_d);
            // Short: not recorded.
            let _e = crate::diag_time::scope(Slot::QWait);
        })
        .join()
        .unwrap();
        // A named thread (ours): its gaps are not recorded.
        std::thread::Builder::new()
            .name("macbox test".into())
            .spawn(|| {
                drop(crate::diag_time::scope(Slot::SwTake));
                std::thread::sleep(std::time::Duration::from_millis(8));
                drop(crate::diag_time::scope(Slot::SwTake));
            })
            .unwrap()
            .join()
            .unwrap();
        crate::diag_time::force(false);
        let top = r.scan(0, u64::MAX, crate::diag_time::ns_per_tick());
        // Other tests' unnamed threads may add gaps of their own meanwhile.
        let ours: Vec<&Gap> = top.gaps.iter().filter(|g| g.prev == Slot::QExecute as u16).collect();
        assert_eq!(ours.len(), 1, "{top:?}");
        let g = ours[0];
        assert_eq!(g.prev, Slot::QExecute as u16);
        assert_eq!(g.next, Slot::QPresent as u16);
        assert!(g.sub, "it called ExecuteCommandLists last");
        assert_eq!(g.exc_n, 1);
        assert!(g.gap as f64 * crate::diag_time::ns_per_tick() >= 11e6);
    }
}
