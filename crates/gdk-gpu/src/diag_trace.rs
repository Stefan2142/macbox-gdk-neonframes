//! mac: the event trace of the diagnostic build, `MACBOX_DIAG_TRACE=<file>`
//! (with the stopwatch timers, `MACBOX_METAL_STATS=1`): timestamped events
//! of the lock and frame machinery, for offline timelines and what-if
//! models.
//!
//! Small by default (version 2; version 1 wrote ~1 GB a minute, 82% of it
//! per-acquisition holds of BUILDING as reader). What is written:
//!
//! - a lock WAIT (a contended one: the lock was not free) as one record,
//!   if it lasted `MACBOX_DIAG_TRACE_WAIT_US` (100) or more;
//! - a lock HOLD as one record if it lasted `MACBOX_DIAG_TRACE_HOLD_US`
//!   (200) or more, or, for a writer of PHYSICAL, the guard lock, BUILDING
//!   or the views lock, if at its release another thread had been waiting
//!   for that lock for the wait threshold or more (so the holds a written
//!   wait sat behind are there);
//! - a traced scope ([`crate::diag_time`]'s `trace_mode`) as one record
//!   (start, length): the frame-structure scopes always (present, the
//!   submit worker's jobs, q.execute and its parts, q.present,
//!   q.page_mappings, the title's frame wait, reap, span eviction), the
//!   others only if they lasted `MACBOX_DIAG_TRACE_SCOPE_US` (500) or more;
//! - DEFERRED records: XMem's steps under PHYSICAL (unmap, Wine map,
//!   alias view, GPU wait, remapped, aliased) and DirectStorage's request
//!   stages are short one by one. They are kept on the thread inside a
//!   "window" (a PHYSICAL hold, a `ds.worker` request) and written only if
//!   that window is written (its own rule above, or anything written from
//!   inside it); else dropped with it;
//! - once per present, per slot that ran in the frame (lock holds and
//!   waits, traced scopes), its calls and ticks (`Agg`): totals stay
//!   reconstructable (calls - written = below the thresholds);
//! - the present, upload_viewed, the bridge's calls of 1 ms or more, a
//!   DirectStorage request whose window was written, an ordering wait of
//!   the wait threshold or more, the clock every second.
//!
//! Limits: `MACBOX_DIAG_TRACE_MAX_MB` (1024) stops the trace when the
//! file(s) reach it (a `Stop` record last, one warn line, `stopped=` in
//! the 5-second "metal diag timers" line): it never fills the disk.
//! `MACBOX_DIAG_TRACE_SECONDS` (0: no limit) stops it after that many
//! seconds. `MACBOX_DIAG_TRACE_KEEP_SECONDS=N` writes `<file>.0` and
//! `<file>.1` in turn, starting the older one again every N seconds (each
//! a whole trace file), so a long run leaves its last N to 2N seconds.
//!
//! Writers put fixed-size records into a bounded lock-free ring (a sequence
//! word per entry; `MACBOX_DIAG_TRACE_RECORDS`, default 1M, a power of
//! two); a low-priority thread ("macbox trace") writes them to the file
//! every 50 ms. A record overwritten before the writer got to it, or whose
//! entry was busy, is lost and counted (a `Lost` record in the file and
//! `trace=` in the 5-second line), as is a deferred record that did not
//! fit its thread's window buffer (64 records). Off: one relaxed load (the
//! timers' switch) where an event would be.
//!
//! The file (little-endian): a 32-byte header, `MBXTRACE`, version (u32,
//! 2), record size (u32, 32), nanoseconds per tick at start (f64), 0 (u64);
//! a `Config` record; then records of 32 bytes: tick (u64, the timers'
//! rdtsc clock), thread id (u32, Windows; 0 for the bridge's calls), event
//! (u16, [`Ev`]), sub (u16), a (u64), b (u64). Records are in the order
//! they were written to the ring (a deferred one at its window's end), not
//! tick order. What `sub`, `a` and `b` mean is given per [`Ev`].
//!
//! The file is the process's last 50 ms short if it ends abruptly.

use std::cell::Cell;
use std::sync::atomic::Ordering::{Acquire, Relaxed, Release};
use std::sync::atomic::{AtomicPtr, AtomicU8, AtomicU64, fence};

/// The file format's version.
const VERSION: u32 = 2;

/// An event kind (the record's `event`). Version 1's 10-12 (PHYSICAL
/// wait/acquired/released), 20-23 (guard lock), 30/31 (scope begin/end),
/// 80 (hold) and 81 (views wait) are no longer written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u16)]
pub enum Ev {
    /// A present (`crate::metal` `Metal::present`): a = the title's frame.
    Present = 1,
    /// A traced `diag_time` scope: tick = its start, sub = its slot (index
    /// in `diag_time::NAMES`), a = ticks, b = a size where the caller gives
    /// one (bytes, or items for `.aliased`).
    Span = 32,
    /// `upload_viewed` (the viewed-texture uploads of ExecuteCommandLists):
    /// begin (a = ticks waited for its lock) / end (a = staging buffers
    /// queued, b = 1 for a full refresh).
    UploadBegin = 50,
    UploadEnd = 51,
    /// A Metal bridge call of 1 ms or more (tick = its end, converted from
    /// the bridge's clock at the next present): sub = kind (bridge.rs
    /// `CALL_NAMES`), a = length (ns), b = Darwin thread id.
    BridgeSlow = 70,
    /// A DirectStorage request done (on its worker, at its end) whose
    /// window was written: sub = BC format (0 none) | 8 zlib | 16
    /// two-thread BCPack | lanes << 8; a = its sequence number; b = source
    /// bytes | output bytes << 32. Its stages are the `ds.worker*` spans
    /// just before on the thread.
    DsRequest = 82,
    /// The status entry after a request was written, if it waited the wait
    /// threshold or more: a = the request's sequence number, b = ticks from
    /// the request's end (ordering wait; includes a status the title
    /// enqueued late).
    DsStatusWait = 83,
    /// A contended lock wait: tick = its start, sub = [`lock`] | role << 8
    /// (PHYSICAL: the waiter, 0 map, 1 map_alias, 2 DirectStorage, 3 other;
    /// BUILDING and views: 0 reader, 1 writer; guard: 0 writer, 3 reader),
    /// a = ticks, b = its `lock.*` slot (`u16::MAX`: none).
    Wait = 84,
    /// A lock hold: tick = its start, sub = the site's slot
    /// (`hold.building_r.pump`, `hold.xmem_physical.map`, ...), a = ticks,
    /// b = [`lock`] | role << 8 (PHYSICAL: the holder as for `Wait`;
    /// BUILDING and views: 0 reader, 1 writer; guard: 0 remapped, 1 fault,
    /// 2 other, 3 reader) | flags << 16 (1: another thread had waited the
    /// wait threshold or more at its release) | exceptions taken while
    /// holding (views lock) << 32.
    Hold = 85,
    /// The clock: a = nanoseconds per tick (f64 bits), now.
    Calib = 90,
    /// Records lost so far: a = overwritten or unwritten, b = deferred ones
    /// that did not fit a window buffer.
    Lost = 91,
    /// Per present (tick = the present's), per slot that ran in the frame
    /// (hold.*, lock.*, traced scopes): sub = slot, a = calls, b = ticks.
    Agg = 92,
    /// The thresholds (after the header): a = hold µs | wait µs << 32, b =
    /// scope µs | keep seconds << 32.
    Config = 93,
    /// The trace stopped (last record): a = 1 size cap, 2 time limit; b =
    /// bytes on disk then.
    Stop = 94,
}

/// The locks of `Wait` / `Hold` records.
pub mod lock {
    pub const OTHER: u8 = 0;
    pub const PHYSICAL: u8 = 1;
    pub const GUARD: u8 = 2;
    pub const BUILDING: u8 = 3;
    pub const VIEWS: u8 = 4;
    pub(crate) const COUNT: usize = 5;
}

/// `Hold` flag: another thread had waited the wait threshold or more.
pub const HOLD_WAITED: u64 = 1;

/// Words per ring entry: sequence, tick, thread|event|sub, a, b.
const WORDS: usize = 5;

#[repr(align(8))]
struct Entry([AtomicU64; WORDS]);

/// The ring (null until started, and again once stopped) and its size - 1.
static RING: AtomicPtr<Entry> = AtomicPtr::new(std::ptr::null_mut());
static MASK: AtomicU64 = AtomicU64::new(0);
/// Records ever started.
static HEAD: AtomicU64 = AtomicU64::new(0);
/// Records written to the file, lost, and deferred ones that did not fit.
static WRITTEN: AtomicU64 = AtomicU64::new(0);
static LOST: AtomicU64 = AtomicU64::new(0);
static OVERFLOW: AtomicU64 = AtomicU64::new(0);
/// Bytes on disk, and why the trace stopped (0: it did not).
static BYTES: AtomicU64 = AtomicU64::new(0);
static STOPPED: AtomicU8 = AtomicU8::new(0);
const STOP_CAP: u8 = 1;
const STOP_TIME: u8 = 2;
const STOP_IO: u8 = 3;

/// The thresholds in µs (as set) and in ticks (`u64::MAX` until set).
static HOLD_US: AtomicU64 = AtomicU64::new(200);
static WAIT_US: AtomicU64 = AtomicU64::new(100);
static SCOPE_US: AtomicU64 = AtomicU64::new(500);
static HOLD_T: AtomicU64 = AtomicU64::new(u64::MAX);
static WAIT_T: AtomicU64 = AtomicU64::new(u64::MAX);
static SCOPE_T: AtomicU64 = AtomicU64::new(u64::MAX);

thread_local! {
    static TID: Cell<u32> = const { Cell::new(0) };
}

fn tid() -> u32 {
    TID.try_with(|t| {
        let v = t.get();
        if v != 0 {
            return v;
        }
        let v = current_tid();
        t.set(v);
        v
    })
    .unwrap_or(0)
}

#[cfg(windows)]
fn current_tid() -> u32 {
    // SAFETY: a plain query (it reads the thread's own block).
    unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() }
}

#[cfg(not(windows))]
fn current_tid() -> u32 {
    1
}

/// Whether the trace runs (one relaxed load).
#[inline]
pub fn on() -> bool {
    crate::diag_time::trace_on()
}

/// Sets the thresholds' ticks from `ns_per_tick` (at start, and again from
/// the timers' longer clock base every 5 s).
pub(crate) fn retune(ns_per_tick: f64) {
    if !(ns_per_tick.is_finite() && ns_per_tick > 0.0) {
        return;
    }
    let t = |us: &AtomicU64| ((us.load(Relaxed) as f64 * 1e3 / ns_per_tick) as u64).max(1);
    HOLD_T.store(t(&HOLD_US), Relaxed);
    WAIT_T.store(t(&WAIT_US), Relaxed);
    SCOPE_T.store(t(&SCOPE_US), Relaxed);
}

/// Whether a hold of `ticks` is written on its own.
#[inline]
pub fn hold_long(ticks: u64) -> bool {
    ticks >= HOLD_T.load(Relaxed)
}

/// Whether a wait of `ticks` is written.
#[inline]
pub fn wait_long(ticks: u64) -> bool {
    ticks >= WAIT_T.load(Relaxed)
}

/// Whether a scope of `ticks` is written on its own.
#[inline]
pub fn scope_long(ticks: u64) -> bool {
    ticks >= SCOPE_T.load(Relaxed)
}

/// A record (this thread's, or the bridge's).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rec {
    tick: u64,
    word: u64,
    a: u64,
    b: u64,
}

impl Rec {
    const ZERO: Rec = Rec { tick: 0, word: 0, a: 0, b: 0 };

    /// Event `e` at `tick` on this thread.
    #[inline]
    pub fn new(tick: u64, e: Ev, sub: u16, a: u64, b: u64) -> Rec {
        Rec::of(tick, tid(), e, sub, a, b)
    }

    fn of(tick: u64, thread: u32, e: Ev, sub: u16, a: u64, b: u64) -> Rec {
        Rec { tick, word: u64::from(thread) | u64::from(e as u16) << 32 | u64::from(sub) << 48, a, b }
    }
}

/// Event `e` now on this thread, written as is (nothing while the trace is
/// off).
#[inline]
pub fn ev(e: Ev, sub: u16, a: u64, b: u64) {
    if on() {
        at(crate::diag_time::now(), e, sub, a, b);
    }
}

/// Event `e` at tick `tick` on this thread, written as is (the caller
/// checked [`on`]).
#[inline]
pub fn at(tick: u64, e: Ev, sub: u16, a: u64, b: u64) {
    emit(Rec::new(tick, e, sub, a, b));
}

/// Event `e` at `tick` for thread `thread`, written as is.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn put(tick: u64, thread: u32, e: Ev, sub: u16, a: u64, b: u64) {
    emit(Rec::of(tick, thread, e, sub, a, b));
}

/// What [`record`] does with a record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Keep {
    /// Written, and the window it is in (if any) is written too.
    Seed,
    /// Written; the window it is in is not affected.
    Plain,
    /// Kept with the window it is in (if any; else dropped).
    Defer,
}

/// `r` as `keep` says.
#[inline]
pub fn record(r: Rec, keep: Keep) {
    match keep {
        Keep::Plain => emit(r),
        Keep::Seed => {
            emit(r);
            let _ = WIN.try_with(|w| w.force_innermost());
        }
        Keep::Defer => {
            let _ = WIN.try_with(|w| w.defer(r));
        }
    }
}

/// Deferred records per thread, and windows open at once.
const BUF: usize = 64;
const DEPTH: usize = 8;

/// A thread's open windows and their deferred records.
struct Win {
    buf: [Cell<Rec>; BUF],
    len: Cell<usize>,
    depth: Cell<usize>,
    /// Per open window: where its records start in `buf`.
    marks: [Cell<usize>; DEPTH],
    /// Per open window (bit = depth): something inside it was written.
    forced: Cell<u32>,
    /// Whether the last window closed on this thread was written.
    last_kept: Cell<bool>,
}

thread_local! {
    static WIN: Win = const {
        Win {
            buf: [const { Cell::new(Rec::ZERO) }; BUF],
            len: Cell::new(0),
            depth: Cell::new(0),
            marks: [const { Cell::new(0) }; DEPTH],
            forced: Cell::new(0),
            last_kept: Cell::new(false),
        }
    };
}

impl Win {
    fn force_innermost(&self) {
        let d = self.depth.get();
        if d > 0 {
            self.forced.set(self.forced.get() | 1 << (d - 1));
        }
    }

    fn defer(&self, r: Rec) {
        if self.depth.get() == 0 {
            return;
        }
        let n = self.len.get();
        if n == BUF {
            OVERFLOW.fetch_add(1, Relaxed);
            return;
        }
        self.buf[n].set(r);
        self.len.set(n + 1);
    }

    fn open(&self) -> bool {
        let d = self.depth.get();
        if d == DEPTH {
            return false;
        }
        self.marks[d].set(self.len.get());
        self.forced.set(self.forced.get() & !(1 << d));
        self.depth.set(d + 1);
        true
    }

    fn close(&self, keep: bool, own: Rec) -> bool {
        let Some(d) = self.depth.get().checked_sub(1) else {
            return false;
        };
        let kept = keep || self.forced.get() & 1 << d != 0;
        self.forced.set(self.forced.get() & !(1 << d));
        self.depth.set(d);
        if !kept {
            self.len.set(self.marks[d].get());
            self.defer(own);
        } else if d == 0 {
            for c in &self.buf[..self.len.get()] {
                emit(c.get());
            }
            self.len.set(0);
            emit(own);
        } else {
            self.defer(own);
            self.forced.set(self.forced.get() | 1 << (d - 1));
        }
        self.last_kept.set(kept);
        kept
    }
}

/// Opens a window on this thread (records deferred inside it are kept
/// with it); whether it opened (trace on, fewer than 8 open). An opened
/// window must be closed by [`window_close`] on this thread.
#[inline]
pub fn window_open() -> bool {
    on() && WIN.try_with(Win::open).unwrap_or(false)
}

/// Closes the window [`window_open`] opened (`opened`; else `own` is
/// recorded as a `Seed` if `keep`, else deferred): it is written, with what
/// was deferred in it and its own record `own`, if `keep` or anything
/// inside it was written (and then so is the window around it); else its
/// records are dropped and `own` is deferred to the window around it.
/// Whether it was written.
#[inline]
pub fn window_close(opened: bool, keep: bool, own: Rec) -> bool {
    if !opened {
        record(own, if keep { Keep::Seed } else { Keep::Defer });
        return keep;
    }
    WIN.try_with(|w| w.close(keep, own)).unwrap_or(false)
}

/// Whether the last window closed on this thread was written.
pub fn last_window_kept() -> bool {
    WIN.try_with(|w| w.last_kept.get()).unwrap_or(false)
}

/// Threads waiting for each [`lock`] (their wait's start; 0 free), for
/// holders to see a waiter that waited long.
#[repr(align(64))]
struct Waiters([AtomicU64; 8]);

static WAITERS: [Waiters; lock::COUNT] = [const { Waiters([const { AtomicU64::new(0) }; 8]) }; lock::COUNT];

/// A thread's place among a lock's waiters (see [`waiting`]).
pub struct Waiting {
    at: Option<&'static AtomicU64>,
}

impl Drop for Waiting {
    fn drop(&mut self) {
        if let Some(a) = self.at {
            a.store(0, Relaxed);
        }
    }
}

/// Notes this thread waiting for `lock` since `start` until the result is
/// dropped (none for [`lock::OTHER`], or with 8 waiting already).
pub fn waiting(lock: u8, start: u64) -> Waiting {
    let at = (lock != lock::OTHER && start != 0)
        .then(|| WAITERS.get(usize::from(lock)))
        .flatten()
        .and_then(|w| w.0.iter().find(|s| s.compare_exchange(0, start, Relaxed, Relaxed).is_ok()));
    Waiting { at }
}

/// Whether a thread has been waiting for `lock` for the wait threshold or
/// more at `now`.
pub fn long_waiter(lock: u8, now: u64) -> bool {
    let t = WAIT_T.load(Relaxed);
    WAITERS.get(usize::from(lock)).is_some_and(|w| {
        w.0.iter().any(|s| {
            let s = s.load(Relaxed);
            s != 0 && now.saturating_sub(s) >= t
        })
    })
}

#[cfg(test)]
thread_local! {
    /// Tests: records of this thread go here instead of the ring.
    static SINK: std::cell::RefCell<Option<Vec<Rec>>> = const { std::cell::RefCell::new(None) };
}

/// Puts `r` into the ring (nothing while it is off).
fn emit(r: Rec) {
    #[cfg(test)]
    if SINK.with(|s| s.borrow_mut().as_mut().map(|v| v.push(r)).is_some()) {
        return;
    }
    let ring = RING.load(Acquire);
    if ring.is_null() {
        return;
    }
    let mask = MASK.load(Relaxed);
    let idx = HEAD.fetch_add(1, Relaxed);
    // SAFETY: the ring holds `mask + 1` entries and is never freed.
    let entry = unsafe { &(*ring.add((idx & mask) as usize)).0 };
    let cur = entry[0].load(Relaxed);
    if cur & 1 == 1 || entry[0].compare_exchange(cur, 2 * idx + 1, Acquire, Relaxed).is_err() {
        // Its entry is being written by a writer a lap behind: lost (the
        // flusher counts the gap it leaves).
        return;
    }
    fence(Release);
    entry[1].store(r.tick, Relaxed);
    entry[2].store(r.word, Relaxed);
    entry[3].store(r.a, Relaxed);
    entry[4].store(r.b, Relaxed);
    entry[0].store(2 * idx + 2, Release);
}

enum Read {
    Done(Rec),
    Pending,
    Gone,
}

fn read(ring: *const Entry, mask: u64, idx: u64) -> Read {
    // SAFETY: as in `emit`.
    let e = unsafe { &(*ring.add((idx & mask) as usize)).0 };
    let s1 = e[0].load(Acquire);
    if s1 > 2 * idx + 2 {
        return Read::Gone;
    }
    if s1 != 2 * idx + 2 {
        return Read::Pending;
    }
    let r = Rec { tick: e[1].load(Relaxed), word: e[2].load(Relaxed), a: e[3].load(Relaxed), b: e[4].load(Relaxed) };
    fence(Acquire);
    if e[0].load(Relaxed) != s1 {
        return Read::Gone;
    }
    Read::Done(r)
}

/// The file record of `r` (32 bytes).
fn encode(r: &Rec, out: &mut Vec<u8>) {
    out.extend_from_slice(&r.tick.to_le_bytes());
    out.extend_from_slice(&(r.word as u32).to_le_bytes());
    out.extend_from_slice(&((r.word >> 32) as u16).to_le_bytes());
    out.extend_from_slice(&((r.word >> 48) as u16).to_le_bytes());
    out.extend_from_slice(&r.a.to_le_bytes());
    out.extend_from_slice(&r.b.to_le_bytes());
}

/// The flusher's position in the ring.
struct Flusher {
    next: u64,
    stuck: Option<u64>,
    lost: u64,
}

impl Flusher {
    /// Encodes every record written since the last call into `out`.
    fn drain(&mut self, ring: *const Entry, mask: u64, out: &mut Vec<u8>) {
        let head = HEAD.load(Acquire);
        let cap = mask + 1;
        if head.saturating_sub(self.next) > cap {
            self.lost += head - self.next - cap;
            self.next = head - cap;
        }
        while self.next < head {
            let idx = self.next;
            match read(ring, mask, idx) {
                Read::Done(r) => {
                    encode(&r, out);
                    WRITTEN.fetch_add(1, Relaxed);
                }
                Read::Gone => self.lost += 1,
                Read::Pending => {
                    if self.stuck != Some(idx) {
                        self.stuck = Some(idx);
                        return;
                    }
                    self.lost += 1;
                }
            }
            self.next += 1;
        }
    }
}

/// The settings read from the environment.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Config {
    hold_us: u64,
    wait_us: u64,
    scope_us: u64,
    max_bytes: u64,
    seconds: f64,
    keep_seconds: f64,
}

impl Config {
    fn from(var: impl Fn(&str) -> Option<String>) -> Config {
        let num = |name: &str, default: f64| {
            var(name).and_then(|v| v.trim().parse::<f64>().ok()).filter(|v| v.is_finite() && *v >= 0.0).unwrap_or(default)
        };
        Config {
            hold_us: num("MACBOX_DIAG_TRACE_HOLD_US", 200.0) as u64,
            wait_us: num("MACBOX_DIAG_TRACE_WAIT_US", 100.0) as u64,
            scope_us: num("MACBOX_DIAG_TRACE_SCOPE_US", 500.0) as u64,
            // At least one header and a record; 0 means the default.
            max_bytes: match num("MACBOX_DIAG_TRACE_MAX_MB", 1024.0) {
                v if v <= 0.0 => 1024 << 20,
                v => ((v * 1048576.0) as u64).max(4096),
            },
            seconds: num("MACBOX_DIAG_TRACE_SECONDS", 0.0),
            keep_seconds: num("MACBOX_DIAG_TRACE_KEEP_SECONDS", 0.0),
        }
    }

    /// The file's header and its `Config` record.
    fn header(&self, ns_per_tick: f64, tick: u64) -> Vec<u8> {
        let mut head = Vec::with_capacity(64);
        head.extend_from_slice(b"MBXTRACE");
        head.extend_from_slice(&VERSION.to_le_bytes());
        head.extend_from_slice(&32u32.to_le_bytes());
        head.extend_from_slice(&ns_per_tick.to_bits().to_le_bytes());
        head.extend_from_slice(&0u64.to_le_bytes());
        let r = Rec::of(
            tick,
            0,
            Ev::Config,
            0,
            self.hold_us.min(u64::from(u32::MAX)) | self.wait_us.min(u64::from(u32::MAX)) << 32,
            self.scope_us.min(u64::from(u32::MAX)) | (self.keep_seconds as u64).min(u64::from(u32::MAX)) << 32,
        );
        encode(&r, &mut head);
        head
    }
}

/// The file(s) the flusher writes: one, or two in turn
/// (`MACBOX_DIAG_TRACE_KEEP_SECONDS`), within the size cap and time limit.
struct Sink<W: std::io::Write> {
    /// Opens (creating or truncating) the file: `None` the only one, else
    /// `<file>.0` / `<file>.1`.
    open: Box<dyn FnMut(Option<u8>) -> std::io::Result<W> + Send>,
    out: W,
    header: Vec<u8>,
    max_bytes: u64,
    seconds: f64,
    keep_seconds: f64,
    /// The file being written (rotating), since when (s), its bytes and
    /// the other file's.
    cur: u8,
    since: f64,
    cur_bytes: u64,
    other_bytes: u64,
}

impl<W: std::io::Write> Sink<W> {
    fn new(mut open: Box<dyn FnMut(Option<u8>) -> std::io::Result<W> + Send>, header: Vec<u8>, c: &Config) -> std::io::Result<Self> {
        let rotate = c.keep_seconds > 0.0;
        let mut out = open(rotate.then_some(0))?;
        out.write_all(&header)?;
        if rotate {
            // A `.1` from an earlier run would read as part of this one.
            drop(open(Some(1))?);
        }
        Ok(Sink {
            open,
            out,
            cur_bytes: header.len() as u64,
            header,
            max_bytes: c.max_bytes,
            seconds: c.seconds,
            keep_seconds: c.keep_seconds,
            cur: 0,
            since: 0.0,
            other_bytes: 0,
        })
    }

    fn on_disk(&self) -> u64 {
        self.cur_bytes + self.other_bytes
    }

    /// Writes `chunk` (whole records) at `t` seconds since the start (tick
    /// `tick`); the reason the trace stops, if it does (after a `Stop`
    /// record).
    fn write(&mut self, chunk: &[u8], t: f64, tick: u64) -> Result<(), u8> {
        let io = |_| STOP_IO;
        if self.seconds > 0.0 && t >= self.seconds {
            return Err(self.stop(STOP_TIME, tick));
        }
        if self.keep_seconds > 0.0 && t - self.since >= self.keep_seconds {
            self.cur ^= 1;
            self.out.flush().map_err(io)?;
            self.out = (self.open)(Some(self.cur)).map_err(io)?;
            self.out.write_all(&self.header).map_err(io)?;
            self.other_bytes = self.cur_bytes;
            self.cur_bytes = self.header.len() as u64;
            self.since = t;
        }
        // Room for the stop record is always kept.
        let room = self.max_bytes.saturating_sub(self.on_disk() + 32);
        if chunk.len() as u64 > room {
            let n = (room / 32 * 32) as usize;
            self.out.write_all(&chunk[..n]).map_err(io)?;
            self.cur_bytes += n as u64;
            return Err(self.stop(STOP_CAP, tick));
        }
        self.out.write_all(chunk).and_then(|()| self.out.flush()).map_err(io)?;
        self.cur_bytes += chunk.len() as u64;
        Ok(())
    }

    fn stop(&mut self, why: u8, tick: u64) -> u8 {
        let mut r = Vec::with_capacity(32);
        let on_disk = self.on_disk() + 32;
        encode(&Rec::of(tick, 0, Ev::Stop, 0, u64::from(why), on_disk), &mut r);
        if self.out.write_all(&r).and_then(|()| self.out.flush()).is_ok() {
            self.cur_bytes += 32;
        }
        why
    }
}

/// Starts the trace if `MACBOX_DIAG_TRACE` names a file (once, from the
/// timers' start, with their first clock estimate `ns_per_tick`): the ring,
/// the file and the flusher. Whether it runs.
pub(crate) fn start(ns_per_tick: f64) -> bool {
    let Some(path) = std::env::var_os("MACBOX_DIAG_TRACE").filter(|v| !v.is_empty() && v != "0") else {
        return false;
    };
    let path = windows_path(&path.to_string_lossy());
    let records = std::env::var("MACBOX_DIAG_TRACE_RECORDS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(1 << 20)
        .clamp(1 << 12, 1 << 26)
        .next_power_of_two();
    let config = Config::from(|v| std::env::var(v).ok());
    HOLD_US.store(config.hold_us, Relaxed);
    WAIT_US.store(config.wait_us, Relaxed);
    SCOPE_US.store(config.scope_us, Relaxed);
    let npt = ns_per_tick;
    retune(npt);
    let header = config.header(npt, crate::diag_time::raw_now());
    let base = path.clone();
    let open = Box::new(move |which: Option<u8>| {
        let p = match which {
            None => base.clone(),
            Some(i) => format!("{base}.{i}"),
        };
        std::fs::File::create(p)
    });
    let sink = match Sink::new(open, header, &config) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(path, error = %e, "MACBOX_DIAG_TRACE: cannot create the file; no trace");
            return false;
        }
    };
    let Ok(layout) = std::alloc::Layout::array::<Entry>(records as usize) else {
        return false;
    };
    // SAFETY: a non-zero layout; zeroed atomics are valid entries (sequence
    // 0: never written). Never freed.
    let ring = unsafe { std::alloc::alloc_zeroed(layout) }.cast::<Entry>();
    if ring.is_null() {
        return false;
    }
    MASK.store(records - 1, Relaxed);
    RING.store(ring, Release);
    let addr = ring as usize;
    let spawned = std::thread::Builder::new().name("macbox trace".into()).spawn(move || flush(sink, addr));
    if spawned.is_err() {
        RING.store(std::ptr::null_mut(), Release);
        return false;
    }
    tracing::info!(
        path,
        records,
        hold_us = config.hold_us,
        wait_us = config.wait_us,
        scope_us = config.scope_us,
        max_mb = config.max_bytes >> 20,
        seconds = config.seconds,
        keep_seconds = config.keep_seconds,
        "MACBOX_DIAG_TRACE: event trace on"
    );
    true
}

/// A POSIX path as Wine's `Z:` drive sees it; others unchanged.
pub(crate) fn windows_path(path: &str) -> String {
    if path.starts_with('/') { format!("Z:{}", path.replace('/', "\\")) } else { path.to_string() }
}

/// The flusher thread: every 50 ms, what the ring holds to the file; a
/// clock record every second; a lost count when it grew. Stops the trace
/// at the size cap or the time limit.
fn flush(mut sink: Sink<std::fs::File>, ring: usize) {
    #[cfg(windows)]
    // SAFETY: lowers this thread's own priority.
    unsafe {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_LOWEST};
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_LOWEST);
    }
    let ring = ring as *const Entry;
    let mask = MASK.load(Relaxed);
    let started = std::time::Instant::now();
    let mut f = Flusher { next: 0, stuck: None, lost: 0 };
    let mut bytes = Vec::with_capacity(1 << 20);
    let mut last_calib = started - std::time::Duration::from_secs(2);
    let (mut lost_said, mut overflow_said) = (0, 0);
    loop {
        std::thread::sleep(std::time::Duration::from_millis(50));
        bytes.clear();
        f.drain(ring, mask, &mut bytes);
        let tick = crate::diag_time::raw_now();
        if last_calib.elapsed() >= std::time::Duration::from_secs(1) {
            last_calib = std::time::Instant::now();
            retune(crate::diag_time::ns_per_tick());
            encode(&Rec::of(tick, 0, Ev::Calib, 0, crate::diag_time::ns_per_tick().to_bits(), 0), &mut bytes);
        }
        let overflow = OVERFLOW.load(Relaxed);
        if f.lost != lost_said || overflow != overflow_said {
            (lost_said, overflow_said) = (f.lost, overflow);
            LOST.store(f.lost, Relaxed);
            encode(&Rec::of(tick, 0, Ev::Lost, 0, f.lost, overflow), &mut bytes);
        }
        let result = sink.write(&bytes, started.elapsed().as_secs_f64(), tick);
        BYTES.store(sink.on_disk(), Relaxed);
        if let Err(why) = result {
            stop(why, sink.on_disk());
            return;
        }
    }
}

/// Stops the trace for good (`why`): writers find no ring, the timers'
/// switch for it goes off, one warn line.
fn stop(why: u8, on_disk: u64) {
    RING.store(std::ptr::null_mut(), Release);
    STOPPED.store(why, Relaxed);
    crate::diag_time::trace_stopped();
    let reason = stop_text(why);
    tracing::warn!(reason, mb = format_args!("{:.1}", on_disk as f64 / 1048576.0), "MACBOX_DIAG_TRACE: trace stopped");
}

fn stop_text(why: u8) -> &'static str {
    match why {
        STOP_CAP => "size cap (MACBOX_DIAG_TRACE_MAX_MB)",
        STOP_TIME => "time limit (MACBOX_DIAG_TRACE_SECONDS)",
        _ => "write failed",
    }
}

/// The trace's state, for the 5-second line (empty if it never ran):
/// `written/lost`, deferred records that did not fit, MB on disk, and why
/// it stopped.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn stats_text() -> String {
    let why = STOPPED.load(Relaxed);
    if RING.load(Relaxed).is_null() && why == 0 {
        return String::new();
    }
    let mut s = format!(
        "{}/{} overflow={} mb={:.1}",
        WRITTEN.load(Relaxed),
        LOST.load(Relaxed),
        OVERFLOW.load(Relaxed),
        BYTES.load(Relaxed) as f64 / 1048576.0
    );
    if why != 0 {
        s.push_str(&format!(" STOPPED({})", stop_text(why)));
    }
    s
}

/// Tests: the thresholds (µs).
#[cfg(test)]
pub(crate) fn set_thresholds(hold_us: u64, wait_us: u64, scope_us: u64) {
    HOLD_US.store(hold_us, Relaxed);
    WAIT_US.store(wait_us, Relaxed);
    SCOPE_US.store(scope_us, Relaxed);
    retune(crate::diag_time::ns_per_tick());
}

/// Tests: runs `f` with this thread's records collected instead of
/// written; them.
#[cfg(test)]
pub(crate) fn collect(f: impl FnOnce()) -> Vec<Rec> {
    SINK.with(|s| *s.borrow_mut() = Some(Vec::new()));
    f();
    SINK.with(|s| s.borrow_mut().take().unwrap_or_default())
}

#[cfg(test)]
impl Rec {
    pub(crate) fn event(&self) -> u16 {
        (self.word >> 32) as u16
    }

    pub(crate) fn sub(&self) -> u16 {
        (self.word >> 48) as u16
    }

    pub(crate) fn a(&self) -> u64 {
        self.a
    }

    pub(crate) fn b(&self) -> u64 {
        self.b
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ring(n: usize) -> (*const Entry, u64) {
        let layout = std::alloc::Layout::array::<Entry>(n).unwrap();
        // SAFETY: as in `start` (leaked in tests).
        (unsafe { std::alloc::alloc_zeroed(layout) }.cast::<Entry>(), n as u64 - 1)
    }

    #[test]
    fn records_encode_as_32_bytes_in_the_documented_layout() {
        let mut out = Vec::new();
        let r = Rec::of(7, 5, Ev::Hold, 2, 9, 11);
        encode(&r, &mut out);
        assert_eq!(out.len(), 32);
        assert_eq!(u64::from_le_bytes(out[0..8].try_into().unwrap()), 7);
        assert_eq!(u32::from_le_bytes(out[8..12].try_into().unwrap()), 5);
        assert_eq!(u16::from_le_bytes(out[12..14].try_into().unwrap()), 85);
        assert_eq!(u16::from_le_bytes(out[14..16].try_into().unwrap()), 2);
        assert_eq!(u64::from_le_bytes(out[16..24].try_into().unwrap()), 9);
        assert_eq!(u64::from_le_bytes(out[24..32].try_into().unwrap()), 11);
    }

    #[test]
    fn the_header_is_32_bytes_and_a_config_record() {
        let c = Config::from(|v| (v == "MACBOX_DIAG_TRACE_KEEP_SECONDS").then(|| "30".into()));
        let h = c.header(1.5, 99);
        assert_eq!(h.len(), 64);
        assert_eq!(&h[..8], b"MBXTRACE");
        assert_eq!(u32::from_le_bytes(h[8..12].try_into().unwrap()), 2);
        assert_eq!(f64::from_le_bytes(h[16..24].try_into().unwrap()), 1.5);
        assert_eq!(u16::from_le_bytes(h[44..46].try_into().unwrap()), Ev::Config as u16);
        assert_eq!(u64::from_le_bytes(h[48..56].try_into().unwrap()), 200 | 100 << 32);
        assert_eq!(u64::from_le_bytes(h[56..64].try_into().unwrap()), 500 | 30 << 32);
    }

    #[test]
    fn settings_have_defaults_and_read_the_environment() {
        let c = Config::from(|_| None);
        assert_eq!(c, Config { hold_us: 200, wait_us: 100, scope_us: 500, max_bytes: 1 << 30, seconds: 0.0, keep_seconds: 0.0 });
        let c = Config::from(|v| match v {
            "MACBOX_DIAG_TRACE_HOLD_US" => Some("50".into()),
            "MACBOX_DIAG_TRACE_WAIT_US" => Some(" 20 ".into()),
            "MACBOX_DIAG_TRACE_SCOPE_US" => Some("x".into()),
            "MACBOX_DIAG_TRACE_MAX_MB" => Some("2".into()),
            "MACBOX_DIAG_TRACE_SECONDS" => Some("120".into()),
            _ => None,
        });
        assert_eq!((c.hold_us, c.wait_us, c.scope_us, c.max_bytes, c.seconds), (50, 20, 500, 2 << 20, 120.0));
    }

    #[test]
    fn thresholds_decide_what_is_written() {
        let _serial = crate::diag_time::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        HOLD_US.store(200, Relaxed);
        WAIT_US.store(100, Relaxed);
        SCOPE_US.store(500, Relaxed);
        retune(1.0);
        assert!(!hold_long(199_999) && hold_long(200_000));
        assert!(!wait_long(99_999) && wait_long(100_000));
        assert!(!scope_long(499_999) && scope_long(500_000));
    }

    #[test]
    fn a_window_keeps_its_deferred_records_only_if_written() {
        let span = |slot: u16, len: u64| Rec::of(1, 9, Ev::Span, slot, len, 0);
        let got = collect(|| {
            // Outside a window: a deferred record is dropped.
            record(span(1, 1), Keep::Defer);
            // A window with nothing long in it: dropped whole.
            assert!(WIN.with(Win::open));
            record(span(2, 1), Keep::Defer);
            assert!(!WIN.with(|w| w.close(false, span(3, 1))));
            assert!(!last_window_kept());
            // A window written by its own rule: its deferred records too.
            assert!(WIN.with(Win::open));
            record(span(4, 1), Keep::Defer);
            assert!(WIN.with(|w| w.close(true, span(5, 1))));
            assert!(last_window_kept());
            // Nested: a long record inside the inner one writes both.
            assert!(WIN.with(Win::open));
            record(span(6, 1), Keep::Defer);
            assert!(WIN.with(Win::open));
            record(span(7, 1), Keep::Defer);
            record(span(8, 1), Keep::Seed);
            assert!(WIN.with(|w| w.close(false, span(9, 1))));
            assert!(WIN.with(|w| w.close(false, span(10, 1))));
            // Nested: an inner one dropped, the outer written: the inner's
            // own record stays, its deferred ones go.
            assert!(WIN.with(Win::open));
            assert!(WIN.with(Win::open));
            record(span(11, 1), Keep::Defer);
            assert!(!WIN.with(|w| w.close(false, span(12, 1))));
            assert!(WIN.with(|w| w.close(true, span(13, 1))));
            // Plain records are written and do not keep a window.
            assert!(WIN.with(Win::open));
            record(span(14, 1), Keep::Plain);
            assert!(!WIN.with(|w| w.close(false, span(15, 1))));
        });
        let subs: Vec<u16> = got.iter().map(Rec::sub).collect();
        assert_eq!(subs, [4, 5, 8, 6, 7, 9, 10, 12, 13, 14]);
    }

    #[test]
    fn a_full_window_buffer_drops_and_counts() {
        let before = OVERFLOW.load(Relaxed);
        let got = collect(|| {
            assert!(WIN.with(Win::open));
            for i in 0..BUF as u16 + 3 {
                record(Rec::of(1, 9, Ev::Span, i, 1, 0), Keep::Defer);
            }
            assert!(WIN.with(|w| w.close(true, Rec::of(1, 9, Ev::Span, 999, 1, 0))));
        });
        // The 64 that fitted and the window's own record (written directly).
        assert_eq!(got.len(), BUF + 1);
        assert_eq!(got[BUF].sub(), 999);
        assert!(OVERFLOW.load(Relaxed) - before >= 3);
    }

    #[test]
    fn waiters_that_waited_long_are_seen_by_the_holder() {
        let _serial = crate::diag_time::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        WAIT_US.store(100, Relaxed);
        retune(1.0);
        let lock = lock::VIEWS;
        assert!(!long_waiter(lock, 1_000_000));
        {
            let _w = waiting(lock, 1_000_000);
            assert!(!long_waiter(lock, 1_050_000), "50 µs: not yet");
            assert!(long_waiter(lock, 1_100_000), "100 µs");
        }
        assert!(!long_waiter(lock, 9_000_000), "gone");
        // OTHER is not followed.
        let _w = waiting(lock::OTHER, 1);
        assert!(!long_waiter(lock::OTHER, u64::MAX));
    }

    /// An in-memory file pair.
    #[derive(Clone, Default)]
    struct Mem(std::sync::Arc<std::sync::Mutex<Vec<Vec<u8>>>>, usize);

    impl std::io::Write for Mem {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap()[self.1].extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    type Files = std::sync::Arc<std::sync::Mutex<Vec<Vec<u8>>>>;

    fn sink(c: &Config) -> (Sink<Mem>, Files) {
        let files = std::sync::Arc::new(std::sync::Mutex::new(vec![Vec::new(), Vec::new(), Vec::new()]));
        let f = files.clone();
        let open = Box::new(move |which: Option<u8>| {
            let i = which.map_or(2, usize::from);
            f.lock().unwrap()[i].clear();
            Ok(Mem(f.clone(), i))
        });
        (Sink::new(open, c.header(1.0, 0), c).unwrap(), files)
    }

    fn last_event(file: &[u8]) -> (u16, u64) {
        let r = &file[file.len() - 32..];
        (u16::from_le_bytes(r[12..14].try_into().unwrap()), u64::from_le_bytes(r[16..24].try_into().unwrap()))
    }

    #[test]
    fn the_size_cap_stops_the_trace_with_a_stop_record() {
        let c = Config { max_bytes: 64 + 10 * 32, ..Config::from(|_| None) };
        let (mut s, files) = sink(&c);
        assert_eq!(s.write(&[0u8; 4 * 32], 0.1, 1), Ok(()));
        // 4 more fit (one place is kept for the stop record), not 6.
        assert_eq!(s.write(&[0u8; 6 * 32], 0.2, 2), Err(STOP_CAP));
        let f = &files.lock().unwrap()[2];
        assert_eq!(f.len(), 64 + 10 * 32, "never more than the cap");
        assert_eq!(last_event(f), (Ev::Stop as u16, u64::from(STOP_CAP)));
        assert_eq!(s.on_disk(), c.max_bytes);
    }

    #[test]
    fn the_time_limit_stops_the_trace() {
        let c = Config { seconds: 2.0, ..Config::from(|_| None) };
        let (mut s, files) = sink(&c);
        assert_eq!(s.write(&[0u8; 32], 1.9, 1), Ok(()));
        assert_eq!(s.write(&[0u8; 32], 2.0, 2), Err(STOP_TIME));
        let f = &files.lock().unwrap()[2];
        assert_eq!(f.len(), 64 + 32 + 32);
        assert_eq!(last_event(f), (Ev::Stop as u16, u64::from(STOP_TIME)));
    }

    #[test]
    fn keep_seconds_writes_two_files_in_turn() {
        let c = Config { keep_seconds: 10.0, ..Config::from(|_| None) };
        let (mut s, files) = sink(&c);
        s.write(&[1u8; 32], 1.0, 1).unwrap();
        s.write(&[2u8; 32], 10.5, 2).unwrap();
        s.write(&[3u8; 32], 20.6, 3).unwrap();
        s.write(&[4u8; 32], 21.0, 4).unwrap();
        let f = files.lock().unwrap();
        // .0 started again at 20.6 s: its header, then 3 and 4; .1 has 2.
        assert_eq!(f[0].len(), 64 + 64);
        assert_eq!(&f[0][..8], b"MBXTRACE");
        assert_eq!(f[0][64], 3);
        assert_eq!(f[1].len(), 64 + 32);
        assert_eq!(f[1][64], 2);
        assert_eq!(s.on_disk(), 64 + 64 + 64 + 32);
    }

    #[test]
    fn the_flusher_reads_in_order_and_counts_what_was_overwritten() {
        // A ring of our own (the global one stays off in tests).
        let (ring, mask) = ring(8);
        let write = |idx: u64, tick: u64| {
            // SAFETY: a ring of 8.
            let e = unsafe { &(*ring.add((idx & mask) as usize)).0 };
            e[1].store(tick, Relaxed);
            e[2].store(0, Relaxed);
            e[3].store(0, Relaxed);
            e[4].store(0, Relaxed);
            e[0].store(2 * idx + 2, Release);
        };
        let base = HEAD.load(Relaxed);
        let mut f = Flusher { next: base, stuck: None, lost: 0 };
        for i in 0..12 {
            write(base + i, i);
        }
        HEAD.fetch_add(12, Relaxed);
        let mut out = Vec::new();
        f.drain(ring, mask, &mut out);
        assert_eq!(f.lost, 4, "12 written into 8: the first 4 overwritten");
        assert_eq!(out.len(), 8 * 32);
        assert_eq!(u64::from_le_bytes(out[0..8].try_into().unwrap()), 4);
        // An index taken but not written: waited for once, then lost.
        HEAD.fetch_add(1, Relaxed);
        out.clear();
        f.drain(ring, mask, &mut out);
        assert!(out.is_empty());
        f.drain(ring, mask, &mut out);
        assert_eq!(f.lost, 5);
    }

    #[test]
    fn posix_paths_go_to_the_z_drive() {
        assert_eq!(windows_path("/tmp/x/t.bin"), "Z:\\tmp\\x\\t.bin");
        assert_eq!(windows_path("C:\\t.bin"), "C:\\t.bin");
    }
}
