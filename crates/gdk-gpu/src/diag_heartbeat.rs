//! mac: the "heartbeat" probe, `MACBOX_DIAG_HEARTBEAT=1`
//! (default off). For the "slow moments" of 0.3-1.5 s in which everything
//! touching memory is 10-360x slower per item while threads are off the
//! CPU: small timed operations on memory the probe owns, every few ms, so a
//! slow moment shows which kind of operation slowed down with it.
//!
//! Off (the default): no thread, no mapping, no bridge call, no field and
//! no line; a present pays one atomic load.
//!
//! On: two threads.
//! - The bridge's (tools/macos/metal-bridge.sh, block "heartbeat"), every
//!   `MACBOX_DIAG_HEARTBEAT_US` (2000, 200..1000000): `R` mach_vm_region of
//!   its own page, `P` mach_vm_protect toggle of its own page, `M` mprotect
//!   toggle of another, `T` first touch of a fresh page (one zero-fill
//!   fault), `S` a 20 us spin on every 4th wake (its real length), `L` its
//!   wake lateness. The library is x86_64: all of these run translated by
//!   Rosetta (M included); nothing in this process runs native arm64. QoS
//!   DEFAULT, the class of the title's threads.
//! - This one (`W`, in gdk-run.exe, x86_64 under Rosetta as well), every
//!   `MACBOX_DIAG_HEARTBEAT_W_US` (10000, 1000..1000000), normal priority:
//!   `W` a VirtualProtect toggle of a page of its own VirtualAlloc (through
//!   Wine's process-wide virtual memory lock: that is the point) and `Wl`
//!   its wake lateness. An exe-side `mprotect` would be the layer's raw
//!   syscall path (alias.rs) on the same translated kernel call as the
//!   bridge's M, so there is no separate leg for it.
//!
//! Neither touches the title's memory, the layer's mappings, Metal objects
//! or any lock the layer or Wine takes (W takes Wine's on purpose). Neither
//! allocates or logs after its start: each writes a fixed ring that only
//! the present drains; a full ring drops the NEW sample and counts it
//! (`drop=`), nothing is overwritten. The bridge ring holds at least 16 s,
//! W's 4096 samples (41 s at 10 ms), so only a present-less stretch that
//! long drops anything.
//!
//! How to read a slow moment (VM-ZASTOJ.md section 5):
//!
//! | cause                             | R    | P     | M     | T    | S, L, Wl | W     |
//! |-----------------------------------|------|-------|-------|------|----------|-------|
//! | kernel map lock                   | up   | up    | up    | up   | flat     | up    |
//! | Wine's virtual lock               | flat | flat  | flat  | flat | flat     | up    |
//! | memory pressure (`vm=` comp up)   | flat | ~flat | ~flat | up   | flat     | ~flat |
//! | Rosetta's own cost (as measured)  | flat | flat  | up    | flat | flat     | up    |
//! | scheduling (CPU starvation)       | up   | up    | up    | up   | up       | up    |
//! | GPU driver                        | flat | flat  | flat  | flat | flat     | flat  |
//!
//! (GPU driver: only Metal calls slow down. Every leg here runs translated,
//! so "Rosetta" means M up with P flat, both translated: VM-ZASTOJ measured
//! mprotect 8.9x and mach_vm_protect 1.3x under Rosetta; why is not
//! established.)
//!
//! R's max against `vm=`'s compressions tells the map lock (R up) from
//! memory pressure (R flat). The native test (tools/macos/tests/heartbeat.sh)
//! measured, for an x86_64 mprotect burst on a 10^5-entry map, P up 10x in
//! median and 30-50x at p99 with R and M near flat: under Rosetta P is the
//! leg that sees map-protect contention first.
//!
//! Long-frame line: `hb=[n=<wakes> R=<max>/<p99> P=.. M=.. T=.. S=.. L=..
//! nw=<W samples> W=.. Wl=.. gcur=<MiB> worst=<leg>:<us>(+<rise>)@<UTC time>(-<ms>)
//! drop=<bridge>/<W> ovr=<bridge>/<W> err=<n>]` in us (one decimal under 10
//! us), over the samples since the last present (S over its spinning wakes
//! only). A leg with fewer than 5 samples in the frame prints `<max>/-`;
//! with none it is left out. `worst` is the frame's single worst sample: the
//! one that rose most above its own leg's minimum in the frame (so a floor
//! such as Wl's ~1 ms of Wine's Sleep, or S's 20 us, never wins by itself),
//! printed with its own value, its rise, its wall-clock time (UTC, the
//! log's clock) and how long before this present it was. `gcur` is `MTLDevice.currentAllocatedSize`
//! read at this present. `drop`, `ovr` (wakes whose deadline had passed:
//! no sleep, L 0) and `err` appear only when not 0.
//!
//! 5-second line: `hb=[n= nw= cpu=<ms>(<% of one core>) wcpu= drop= ovr=
//! err=]` over the window; at exit one "heartbeat probe cost" line with the
//! totals (both threads' processor time from the bridge's thread clocks:
//! Wine's GetThreadTimes gives the process's on macOS).

use std::sync::atomic::{AtomicU64, Ordering};

/// The legs, in the bridge's order then W's.
pub(crate) const LEG_NAMES: [&str; 8] = ["R", "P", "M", "T", "S", "L", "W", "Wl"];
const S: usize = 4;
const W: usize = 6;
const WL: usize = 7;
/// Defaults and bounds of the two periods (us).
pub(crate) const PERIOD_US: u64 = 2000;
pub(crate) const W_PERIOD_US: u64 = 10_000;
const PERIOD_RANGE: (u64, u64) = (200, 1_000_000);
const W_PERIOD_RANGE: (u64, u64) = (1000, 1_000_000);
/// A leg with fewer samples in a frame prints no p99.
pub(crate) const MIN_P99: u64 = 5;

/// The switches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Config {
    pub(crate) on: bool,
    pub(crate) period_us: u64,
    pub(crate) w_period_us: u64,
}

impl Config {
    /// From `get` (the environment): on only for `MACBOX_DIAG_HEARTBEAT=1`;
    /// a period outside its range is replaced by its default, with a warning.
    pub(crate) fn from_lookup(get: impl Fn(&str) -> Option<String>) -> (Config, Vec<String>) {
        let mut warnings = Vec::new();
        let mut period = |name: &str, def: u64, (lo, hi): (u64, u64)| match get(name) {
            None => def,
            Some(v) if v.is_empty() => def,
            Some(v) => match v.parse::<u64>() {
                Ok(x) if (lo..=hi).contains(&x) => x,
                _ => {
                    warnings.push(format!("{name}={v} ignored (want {lo}..{hi}), using {def}"));
                    def
                }
            },
        };
        let config = Config {
            on: get("MACBOX_DIAG_HEARTBEAT").is_some_and(|v| v == "1"),
            period_us: period("MACBOX_DIAG_HEARTBEAT_US", PERIOD_US, PERIOD_RANGE),
            w_period_us: period("MACBOX_DIAG_HEARTBEAT_W_US", W_PERIOD_US, W_PERIOD_RANGE),
        };
        (config, warnings)
    }
}

/// p99 by nearest rank: the index of the ceil(0.99 n)-th smallest of n >= 1
/// (for n < 100 that is the largest), as the bridge's `hb_p99_rank`.
pub(crate) fn p99_rank(n: usize) -> usize {
    (99 * n).div_ceil(100) - 1
}

/// The largest and the p99 of `v` (reorders it); `None` when empty.
pub(crate) fn max_p99(v: &mut [u32]) -> Option<(u32, u32)> {
    let max = *v.iter().max()?;
    let rank = p99_rank(v.len());
    let (_, p99, _) = v.select_nth_unstable(rank);
    Some((max, *p99))
}

/// A ring of (time, two u32 values) one thread writes and one drains. A
/// full ring drops the new sample and counts it.
pub(crate) struct Ring<const N: usize> {
    head: AtomicU64,
    tail: AtomicU64,
    dropped: AtomicU64,
    t: [AtomicU64; N],
    v: [AtomicU64; N],
}

impl<const N: usize> Ring<N> {
    pub(crate) const fn new() -> Self {
        assert!(N.is_power_of_two());
        Ring {
            head: AtomicU64::new(0),
            tail: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            t: [const { AtomicU64::new(0) }; N],
            v: [const { AtomicU64::new(0) }; N],
        }
    }

    /// The writer: false (and counted) when full.
    pub(crate) fn push(&self, t: u64, a: u32, b: u32) -> bool {
        let head = self.head.load(Ordering::Relaxed);
        if head - self.tail.load(Ordering::Acquire) >= N as u64 {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        let i = head as usize & (N - 1);
        self.t[i].store(t, Ordering::Relaxed);
        self.v[i].store(u64::from(a) | u64::from(b) << 32, Ordering::Relaxed);
        self.head.store(head + 1, Ordering::Release);
        true
    }

    /// The reader: every sample since the last drain, oldest first.
    pub(crate) fn drain(&self, mut f: impl FnMut(u64, u32, u32)) -> u64 {
        let tail = self.tail.load(Ordering::Relaxed);
        let head = self.head.load(Ordering::Acquire);
        for k in tail..head {
            let i = k as usize & (N - 1);
            let v = self.v[i].load(Ordering::Relaxed);
            f(self.t[i].load(Ordering::Relaxed), v as u32, (v >> 32) as u32);
        }
        self.tail.store(head, Ordering::Release);
        head - tail
    }

    pub(crate) fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Samples written so far.
    pub(crate) fn written(&self) -> u64 {
        self.head.load(Ordering::Acquire)
    }
}

/// One frame's probe: counts (bridge wakes, of them with S, W samples), per
/// leg ([`LEG_NAMES`]) max and p99 in ns, the worst single sample (leg, ns,
/// its rise above its leg's minimum in the frame, wall-clock ns, ns before
/// the present), drops and overruns (bridge, W), errors, `currentAllocatedSize`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Frame {
    pub(crate) n: u64,
    pub(crate) n_s: u64,
    pub(crate) nw: u64,
    pub(crate) max: [u64; 8],
    pub(crate) p99: [u64; 8],
    pub(crate) worst: Option<(usize, u64, u64, u64, u64)>,
    pub(crate) dropped: [u64; 2],
    pub(crate) overruns: [u64; 2],
    pub(crate) errors: u64,
    pub(crate) gcur: u64,
}

/// `ns` in us: one decimal under 10 us.
fn us(ns: u64) -> String {
    if ns < 10_000 { format!("{:.1}", ns as f64 / 1e3) } else { format!("{}", (ns + 500) / 1000) }
}

/// Wall-clock ns since 1970 as `HH:MM:SS.ffffffZ` (UTC, as the log).
pub(crate) fn utc_time(wall_ns: u64) -> String {
    let secs = wall_ns / 1_000_000_000;
    let day = secs % 86_400;
    format!("{:02}:{:02}:{:02}.{:06}Z", day / 3600, day / 60 % 60, day % 60, wall_ns % 1_000_000_000 / 1000)
}

impl Frame {
    /// How many samples leg `leg` has in the frame.
    fn count(&self, leg: usize) -> u64 {
        match leg {
            S => self.n_s,
            W | WL => self.nw,
            _ => self.n,
        }
    }

    /// The long-frame line's `[...]`.
    pub(crate) fn text(&self) -> String {
        use std::fmt::Write;
        let mut out = format!("[n={}", self.n);
        let leg = |out: &mut String, i: usize| {
            let n = self.count(i);
            if n == 0 {
                return;
            }
            let p99 = if n < MIN_P99 { "-".to_string() } else { us(self.p99[i]) };
            let _ = write!(out, " {}={}/{p99}", LEG_NAMES[i], us(self.max[i]));
        };
        for i in 0..W {
            leg(&mut out, i);
        }
        let _ = write!(out, " nw={}", self.nw);
        leg(&mut out, W);
        leg(&mut out, WL);
        let _ = write!(out, " gcur={}M", self.gcur >> 20);
        if let Some((leg, ns, rise, wall, ago)) = self.worst {
            let _ = write!(
                out,
                " worst={}:{}(+{})@{}(-{}ms)",
                LEG_NAMES[leg],
                us(ns),
                us(rise),
                utc_time(wall),
                ago / 1_000_000
            );
        }
        if self.dropped != [0; 2] {
            let _ = write!(out, " drop={}/{}", self.dropped[0], self.dropped[1]);
        }
        if self.overruns != [0; 2] {
            let _ = write!(out, " ovr={}/{}", self.overruns[0], self.overruns[1]);
        }
        if self.errors != 0 {
            let _ = write!(out, " err={}", self.errors);
        }
        out.push(']');
        out
    }
}

/// `<ms>(<percent of one core>)` for `cpu_ns` over `wall_ns`.
fn cpu_text(cpu_ns: u64, wall_ns: u64) -> String {
    format!("{:.1}ms({:.2}%)", cpu_ns as f64 / 1e6, 100.0 * cpu_ns as f64 / wall_ns.max(1) as f64)
}

#[cfg(windows)]
pub(crate) use run::{Consumer, start, take, window_text};

#[cfg(windows)]
mod run {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::time::{Duration, Instant, SystemTime};

    use super::{Config, Frame, Ring, W, WL, cpu_text, max_p99};
    use crate::metal::bridge::{self, Bridge, Call, HB_LEGS, HeartbeatCostArgs, HeartbeatStartArgs, HeartbeatTakeArgs};

    /// W's ring: 4096 samples (41 s at 10 ms).
    pub(super) const W_CAP: usize = 4096;
    static W_RING: Ring<W_CAP> = Ring::new();
    static W_COUNTS: WCounts = WCounts::new();
    static ON: AtomicBool = AtomicBool::new(false);
    static BRIDGE: OnceLock<Bridge> = OnceLock::new();
    /// W's clock origin (its samples' times are ns since it).
    static ORIGIN: OnceLock<Instant> = OnceLock::new();
    /// Threads this module started and bridge calls it made (the off test's witnesses).
    pub(super) static THREADS: AtomicU64 = AtomicU64::new(0);
    pub(super) static CALLS: AtomicU64 = AtomicU64::new(0);

    /// W's counters: deadlines already past (no sleep), failed calls, its
    /// processor time (ns, read by itself every 64 wakes).
    pub(super) struct WCounts {
        pub(super) overruns: AtomicU64,
        pub(super) errors: AtomicU64,
        pub(super) cpu_ns: AtomicU64,
    }

    impl WCounts {
        pub(super) const fn new() -> Self {
            WCounts { overruns: AtomicU64::new(0), errors: AtomicU64::new(0), cpu_ns: AtomicU64::new(0) }
        }
    }

    fn origin() -> Instant {
        *ORIGIN.get_or_init(Instant::now)
    }

    fn sat(d: Duration) -> u32 {
        u32::try_from(d.as_nanos()).unwrap_or(u32::MAX)
    }

    fn call<T>(bridge: &Bridge, c: Call, args: &mut T) {
        CALLS.fetch_add(1, Ordering::Relaxed);
        // SAFETY: each caller passes the entry's struct (bridge.rs), and the
        // library's ABI was checked at init.
        unsafe { bridge.call(c, args) };
    }

    fn qos_name(class: u64) -> &'static str {
        match class {
            0x21 => "USER_INTERACTIVE",
            0x19 => "USER_INITIATED",
            0x15 => "DEFAULT",
            0x11 => "UTILITY",
            0x09 => "BACKGROUND",
            _ => "UNSPECIFIED",
        }
    }

    /// Starts the probe if `MACBOX_DIAG_HEARTBEAT=1` (after the bridge's ABI check).
    pub(crate) fn start() {
        let (config, warnings) = Config::from_lookup(|k| std::env::var(k).ok());
        start_with(&config, &warnings, bridge::shared());
    }

    /// Off: returns false before anything else. On: starts the bridge's
    /// thread, then W's, and says so with every parameter.
    pub(super) fn start_with(config: &Config, warnings: &[String], bridge: Option<Bridge>) -> bool {
        if !config.on {
            return false;
        }
        for w in warnings {
            tracing::warn!("heartbeat: {w}");
        }
        let Some(bridge) = bridge else {
            tracing::warn!("MACBOX_DIAG_HEARTBEAT=1 without the Metal bridge: no probe");
            return false;
        };
        if ON.load(Ordering::Acquire) {
            return true;
        }
        let mut a = HeartbeatStartArgs {
            period_us: config.period_us,
            ok: 0,
            cap: 0,
            spin_ns: 0,
            spin_every: 0,
            qos_asked: 0,
            qos_got: 0,
            page: 0,
            pool_pages: 0,
            translated: 0,
            err: [0; 128],
        };
        call(&bridge, Call::HeartbeatStart, &mut a);
        if a.ok == 0 {
            tracing::warn!("MACBOX_DIAG_HEARTBEAT=1: the bridge's probe did not start: {}", bridge::text(&a.err));
            return false;
        }
        let _ = BRIDGE.set(bridge);
        origin();
        let period = Duration::from_micros(config.w_period_us);
        let spawned = std::thread::Builder::new()
            .name("macbox heartbeat W".into())
            .spawn(move || w_loop(&W_RING, &W_COUNTS, period, None));
        if spawned.is_ok() {
            THREADS.fetch_add(1, Ordering::Relaxed);
        }
        ON.store(true, Ordering::Release);
        // SAFETY: registers a function with the C runtime's exit table.
        unsafe { atexit(at_exit) };
        let line = format!(
            "heartbeat probe on (MACBOX_DIAG_HEARTBEAT=1): bridge thread every {} us (MACBOX_DIAG_HEARTBEAT_US), QoS {} \
             asked / {} got, x86_64 {}: R=mach_vm_region of its own {} KiB page, P=mach_vm_protect toggle of its own page, \
             M=mprotect toggle of another, T=first touch of a fresh page (pool of {} pages, remapped after the last), \
             S={} us spin every {} wakes, L=wake lateness (critical kqueue timer), ring {} samples; W thread every {} us \
             (MACBOX_DIAG_HEARTBEAT_W_US), {}: W=VirtualProtect toggle of a page of its own VirtualAlloc (Wine's virtual \
             lock), Wl=its wake lateness, ring {} samples; a full ring drops the new sample (drop=); \
             gcur=MTLDevice.currentAllocatedSize at each present; hb=[...] on long frames, cost on the 5 s line and at exit",
            config.period_us,
            qos_name(a.qos_asked),
            qos_name(a.qos_got),
            if a.translated != 0 { "translated by Rosetta" } else { "native" },
            a.page / 1024,
            a.pool_pages,
            a.spin_ns / 1000,
            a.spin_every,
            a.cap,
            config.w_period_us,
            if spawned.is_ok() { "normal priority" } else { "NOT STARTED" },
            W_CAP,
        );
        tracing::info!("{line}");
        let _ = START_LINE.set(line);
        true
    }

    /// The start line, once started (the tests print it).
    pub(super) static START_LINE: OnceLock<String> = OnceLock::new();

    unsafe extern "C" {
        fn atexit(f: extern "C" fn()) -> i32;
    }

    /// W: every `period`, one VirtualProtect of its own page (read-only and
    /// back on alternate wakes) and its lateness, into `ring`. Allocates
    /// nothing after its page; `stop` ends it (tests only).
    pub(super) fn w_loop<const N: usize>(ring: &Ring<N>, counts: &WCounts, period: Duration, stop: Option<&AtomicBool>) {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READONLY, PAGE_READWRITE, VirtualAlloc, VirtualFree, VirtualProtect,
        };
        // SAFETY: a fresh private region of our own.
        let page = unsafe { VirtualAlloc(std::ptr::null(), 1 << 16, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) };
        if page.is_null() {
            counts.errors.fetch_add(1, Ordering::Relaxed);
            return;
        }
        // SAFETY: the region is ours and read-write.
        unsafe { page.cast::<u8>().write_volatile(1) };
        let origin = origin();
        let mut next = Instant::now() + period;
        let mut wakes = 0u64;
        while !stop.is_some_and(|s| s.load(Ordering::Relaxed)) {
            let now = Instant::now();
            let late = if now < next {
                std::thread::sleep(next - now);
                Instant::now().saturating_duration_since(next)
            } else {
                counts.overruns.fetch_add(1, Ordering::Relaxed);
                next = now;
                Duration::ZERO
            };
            let mut old = 0;
            let protect = if wakes & 1 == 0 { PAGE_READONLY } else { PAGE_READWRITE };
            let t = Instant::now();
            // SAFETY: our own committed page; nothing else uses it.
            let ok = unsafe { VirtualProtect(page, 4096, protect, &mut old) } != 0;
            let w = t.elapsed();
            if !ok {
                counts.errors.fetch_add(1, Ordering::Relaxed);
            }
            ring.push(t.saturating_duration_since(origin).as_nanos() as u64, sat(w), sat(late));
            if wakes.is_multiple_of(64)
                && let Some(ns) = bridge::thread_cpu_ns()
            {
                counts.cpu_ns.store(ns, Ordering::Relaxed);
            }
            wakes += 1;
            next += period;
        }
        // SAFETY: our region, no longer used.
        unsafe { VirtualFree(page, 0, MEM_RELEASE) };
    }

    /// The present's side: W's samples drained into fixed buffers, and the
    /// window's starting totals for the 5-second line.
    #[derive(Default)]
    pub(crate) struct Consumer {
        t: Vec<u64>,
        w: Vec<u32>,
        wl: Vec<u32>,
        last_w: (u64, u64, u64),
        window: Option<(HeartbeatCostArgs, [u64; 5], Instant)>,
    }

    /// W's samples since the last call into `c`, with the worst single one
    /// as the bridge's (leg, ns, rise above its leg's minimum, wall-clock ns,
    /// ns ago) and drops/overruns/errors since then.
    fn take_w(c: &mut Consumer, f: &mut Frame) -> Option<(usize, u64, u64, u64, u64)> {
        if c.w.capacity() == 0 {
            c.w.reserve_exact(W_CAP);
            c.wl.reserve_exact(W_CAP);
            c.t.reserve_exact(W_CAP);
        }
        c.w.clear();
        c.wl.clear();
        c.t.clear();
        let (now, wall) = (origin().elapsed().as_nanos() as u64, SystemTime::now());
        W_RING.drain(|t, w, wl| {
            c.t.push(t);
            c.w.push(w);
            c.wl.push(wl);
        });
        f.nw = c.w.len() as u64;
        // (leg, ns, rise, time): the largest rise above its leg's minimum.
        let mut worst: Option<(usize, u64, u64, u64)> = None;
        for (leg, v) in [(W, &c.w), (WL, &c.wl)] {
            let min = v.iter().copied().min().unwrap_or(0);
            for (&x, &t) in v.iter().zip(&c.t) {
                if worst.is_none_or(|w| u64::from(x - min) > w.2) {
                    worst = Some((leg, u64::from(x), u64::from(x - min), t));
                }
            }
        }
        for (leg, v) in [(W, &mut c.w), (WL, &mut c.wl)] {
            if let Some((max, p99)) = max_p99(v) {
                (f.max[leg], f.p99[leg]) = (u64::from(max), u64::from(p99));
            }
        }
        let (dropped, overruns, errors) =
            (W_RING.dropped(), W_COUNTS.overruns.load(Ordering::Relaxed), W_COUNTS.errors.load(Ordering::Relaxed));
        f.dropped[1] = dropped - c.last_w.0;
        f.overruns[1] = overruns - c.last_w.1;
        f.errors += errors - c.last_w.2;
        c.last_w = (dropped, overruns, errors);
        worst.map(|(leg, ns, rise, t)| {
            let ago = now.saturating_sub(t);
            let wall_ns = wall.duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64);
            (leg, ns, rise, wall_ns.saturating_sub(ago), ago)
        })
    }

    /// The frame's probe (every present while on; `None` when off).
    pub(crate) fn take(c: &mut Consumer) -> Option<Frame> {
        if !ON.load(Ordering::Acquire) {
            return None;
        }
        let bridge = BRIDGE.get()?;
        let mut a = HeartbeatTakeArgs::default();
        call(bridge, Call::HeartbeatTake, &mut a);
        let mut f = Frame {
            n: a.n,
            n_s: a.n_s,
            dropped: [a.dropped, 0],
            overruns: [a.overruns, 0],
            errors: a.errors,
            gcur: a.gcur,
            ..Default::default()
        };
        f.max[..HB_LEGS].copy_from_slice(&a.max);
        f.p99[..HB_LEGS].copy_from_slice(&a.p99);
        let bridge_worst =
            (a.n > 0).then_some((a.worst_leg as usize, a.worst_ns, a.worst_rise, a.worst_wall_ns, a.worst_ago_ns));
        let w_worst = take_w(c, &mut f);
        f.worst = match (bridge_worst, w_worst) {
            (Some(b), Some(w)) => Some(if w.2 > b.2 { w } else { b }),
            (b, w) => b.or(w),
        };
        Some(f)
    }

    fn cost(bridge: &Bridge) -> HeartbeatCostArgs {
        let mut a = HeartbeatCostArgs::default();
        call(bridge, Call::HeartbeatCost, &mut a);
        a
    }

    /// W's totals: written, dropped, overruns, processor ns, errors.
    fn w_totals() -> [u64; 5] {
        [
            W_RING.written(),
            W_RING.dropped(),
            W_COUNTS.overruns.load(Ordering::Relaxed),
            W_COUNTS.cpu_ns.load(Ordering::Relaxed),
            W_COUNTS.errors.load(Ordering::Relaxed),
        ]
    }

    /// The 5-second line's `[...]` over the window since the last call
    /// (`None` when off; the first call starts the window).
    pub(crate) fn window_text(c: &mut Consumer) -> Option<String> {
        if !ON.load(Ordering::Acquire) {
            return None;
        }
        let now = (cost(BRIDGE.get()?), w_totals(), Instant::now());
        let Some((b0, w0, t0)) = c.window.replace(now) else {
            return Some("[window starts]".into());
        };
        let (b1, w1, t1) = now;
        let wall = (t1 - t0).as_nanos() as u64;
        Some(format!(
            "[n={} nw={} cpu={} wcpu={} drop={}/{} ovr={}/{} err={}]",
            b1.samples - b0.samples,
            w1[0] - w0[0],
            cpu_text(b1.cpu_ns - b0.cpu_ns, b1.run_ns - b0.run_ns),
            cpu_text(w1[3].saturating_sub(w0[3]), wall),
            b1.dropped - b0.dropped,
            w1[1] - w0[1],
            b1.overruns - b0.overruns,
            w1[2] - w0[2],
            b1.errors - b0.errors + w1[4] - w0[4],
        ))
    }

    /// At exit: both threads' totals and cost.
    extern "C" fn at_exit() {
        if let Some(text) = cost_text() {
            tracing::info!("{text}");
        }
    }

    /// Both threads' totals and cost so far.
    pub(super) fn cost_text() -> Option<String> {
        let b = cost(BRIDGE.get()?);
        let w = w_totals();
        let run = b.run_ns.max(1);
        Some(format!(
            "heartbeat probe cost at exit: bridge thread cpu={} over {:.1} s, samples={} drained={} dropped={} \
             overruns={} errors={} pool_remaps={} (longest {:.1} us), longest currentAllocatedSize read {:.1} us; \
             W thread cpu={} (read every 64 wakes), samples={} dropped={} overruns={} errors={}; both {:.2}% of one core",
            cpu_text(b.cpu_ns, run),
            run as f64 / 1e9,
            b.samples,
            b.drained,
            b.dropped,
            b.overruns,
            b.errors,
            b.recycles,
            b.recycle_max_ns as f64 / 1e3,
            b.gcur_max_ns as f64 / 1e3,
            cpu_text(w[3], run),
            w[0],
            w[1],
            w[2],
            w[4],
            100.0 * (b.cpu_ns + w[3]) as f64 / run as f64,
        ))
    }

    #[cfg(test)]
    pub(super) fn on() -> bool {
        ON.load(Ordering::Acquire)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: std::collections::HashMap<String, String> =
            pairs.iter().map(|(k, v)| ((*k).to_string(), (*v).to_string())).collect();
        move |k| map.get(k).cloned()
    }

    #[test]
    fn heartbeat_is_off_unless_the_switch_is_1() {
        assert_eq!(
            Config::from_lookup(env(&[])),
            (Config { on: false, period_us: PERIOD_US, w_period_us: W_PERIOD_US }, vec![])
        );
        for v in ["0", "", "yes", "true", "2"] {
            assert!(!Config::from_lookup(env(&[("MACBOX_DIAG_HEARTBEAT", v)])).0.on, "{v}");
        }
        let (c, w) = Config::from_lookup(env(&[
            ("MACBOX_DIAG_HEARTBEAT", "1"),
            ("MACBOX_DIAG_HEARTBEAT_US", "500"),
            ("MACBOX_DIAG_HEARTBEAT_W_US", "100"),
        ]));
        assert_eq!(c, Config { on: true, period_us: 500, w_period_us: W_PERIOD_US });
        assert_eq!(w, vec!["MACBOX_DIAG_HEARTBEAT_W_US=100 ignored (want 1000..1000000), using 10000".to_string()]);
    }

    #[test]
    fn p99_is_the_nearest_rank_and_the_max_below_100_samples() {
        for (n, r) in [(1, 0), (4, 3), (5, 4), (99, 98), (100, 98), (101, 99), (200, 197), (1000, 989)] {
            assert_eq!(p99_rank(n), r, "{n}");
        }
        let mut v: Vec<u32> = (1..=200).rev().collect();
        assert_eq!(max_p99(&mut v), Some((200, 198)));
        assert_eq!(max_p99(&mut []), None);
    }

    #[test]
    fn a_full_ring_drops_the_new_sample() {
        let r: Ring<4> = Ring::new();
        for t in 1..=6 {
            r.push(t, t as u32, 0);
        }
        assert_eq!(r.dropped(), 2);
        let mut got = vec![];
        assert_eq!(r.drain(|t, a, b| got.push((t, a, b))), 4);
        assert_eq!(got, vec![(1, 1, 0), (2, 2, 0), (3, 3, 0), (4, 4, 0)]);
        assert!(r.push(7, 7, 9));
        got.clear();
        assert_eq!(r.drain(|t, a, b| got.push((t, a, b))), 1);
        assert_eq!((got, r.dropped(), r.written()), (vec![(7, 7, 9)], 2, 5));
    }

    #[test]
    fn the_frame_text_names_every_leg_and_the_worst_sample() {
        let mut f = Frame {
            n: 412,
            n_s: 103,
            nw: 83,
            gcur: 19876 << 20,
            worst: Some((3, 1_800_000, 1_797_000, 1_796_752_676_123_456_789, 312_400_000)),
            ..Default::default()
        };
        f.max = [38_000, 120_000, 900_000, 1_800_000, 25_000, 1_500_000, 400_000, 1_200_000];
        f.p99 = [6_100, 14_000, 30_000, 25_000, 21_000, 90_000, 40_000, 300_000];
        assert_eq!(
            f.text(),
            "[n=412 R=38/6.1 P=120/14 M=900/30 T=1800/25 S=25/21 L=1500/90 nw=83 W=400/40 Wl=1200/300 gcur=19876M \
             worst=T:1800(+1797)@17:57:56.123456Z(-312ms)]"
        );
        // Few samples: no p99; none: the leg is left out; counters only when not 0.
        let f = Frame { n: 3, n_s: 0, nw: 0, dropped: [2, 0], overruns: [0, 1], errors: 4, ..f };
        assert_eq!(
            f.text(),
            "[n=3 R=38/- P=120/- M=900/- T=1800/- L=1500/- nw=0 gcur=19876M worst=T:1800(+1797)@17:57:56.123456Z(-312ms) \
             drop=2/0 ovr=0/1 err=4]"
        );
        assert_eq!(Frame::default().text(), "[n=0 nw=0 gcur=0M]");
    }

    #[test]
    fn cpu_text_is_ms_and_percent_of_one_core() {
        assert_eq!(cpu_text(49_000_000, 5_000_000_000), "49.0ms(0.98%)");
    }

    /// Off: nothing starts, no bridge call, no frame, no window (under Wine).
    #[cfg(windows)]
    #[test]
    fn heartbeat_off_starts_nothing() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (config, warnings) = Config::from_lookup(env(&[("MACBOX_DIAG_HEARTBEAT", "0")]));
        let before = (run::THREADS.load(std::sync::atomic::Ordering::Relaxed), run::CALLS.load(std::sync::atomic::Ordering::Relaxed));
        assert!(!run::start_with(&config, &warnings, crate::metal::bridge::shared()));
        let after = (run::THREADS.load(std::sync::atomic::Ordering::Relaxed), run::CALLS.load(std::sync::atomic::Ordering::Relaxed));
        assert_eq!(before, after);
        if !run::on() {
            let mut c = Consumer::default();
            assert_eq!(take(&mut c), None);
            assert_eq!(window_text(&mut c), None);
            assert_eq!(run::CALLS.load(std::sync::atomic::Ordering::Relaxed), after.1);
        }
    }

    #[cfg(windows)]
    static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[cfg(windows)]
    fn spread(name: &str, v: &mut [u32]) -> String {
        if v.is_empty() {
            return format!("{name}=none");
        }
        v.sort_unstable();
        let at = |i: usize| v[i] as f64 / 1e3;
        format!("{name}={:.1}/{:.1}/{:.1}", at(v.len() / 2), at(p99_rank(v.len())), at(v.len() - 1))
    }

    /// W under Wine for 2 s at 10 ms: its samples arrive, VirtualProtect
    /// works; prints W's and Wl's median/p99/max (us).
    #[cfg(windows)]
    #[test]
    fn heartbeat_w_leg_under_wine() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        static RING: Ring<1024> = Ring::new();
        static COUNTS: run::WCounts = run::WCounts::new();
        static STOP: AtomicBool = AtomicBool::new(false);
        let period = std::time::Duration::from_millis(10);
        let th = std::thread::spawn(move || run::w_loop(&RING, &COUNTS, period, Some(&STOP)));
        std::thread::sleep(std::time::Duration::from_millis(2000));
        STOP.store(true, Ordering::Relaxed);
        th.join().unwrap();
        let (mut w, mut wl) = (vec![], vec![]);
        RING.drain(|_, a, b| {
            w.push(a);
            wl.push(b);
        });
        println!(
            "heartbeat W leg under Wine, 2 s at 10 ms (us, median/p99/max): n={} {} {} overruns={} errors={} dropped={}",
            w.len(),
            spread("W", &mut w),
            spread("Wl", &mut wl),
            COUNTS.overruns.load(Ordering::Relaxed),
            COUNTS.errors.load(Ordering::Relaxed),
            RING.dropped()
        );
        assert!((150..=205).contains(&w.len()), "{} samples", w.len());
        assert_eq!(COUNTS.errors.load(Ordering::Relaxed), 0);
        assert!(w.iter().all(|&v| v > 0));
    }

    /// The whole probe through the real bridge (needs MACBOX_METAL_DLL; says
    /// SKIPPED without it): 10 frames of 100 ms, each frame's line printed.
    #[cfg(windows)]
    #[test]
    fn heartbeat_through_the_bridge() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        if crate::metal::metal().is_none() {
            println!("heartbeat_through_the_bridge: SKIPPED (no Metal bridge)");
            return;
        }
        let on = Config { on: true, period_us: PERIOD_US, w_period_us: W_PERIOD_US };
        assert!(run::start_with(&on, &[], crate::metal::bridge::shared()));
        let mut c = Consumer::default();
        assert_eq!(window_text(&mut c).as_deref(), Some("[window starts]"));
        let _ = take(&mut c);
        for i in 0..10 {
            std::thread::sleep(std::time::Duration::from_millis(100));
            let f = take(&mut c).expect("on");
            println!("frame {i}: hb={}", f.text());
            assert!((40..=60).contains(&f.n), "{} wakes in 100 ms", f.n);
            assert!((5..=15).contains(&f.n_s) && (8..=12).contains(&f.nw), "{f:?}");
            assert!(f.worst.is_some() && f.max[3] > 0 && f.gcur > 0, "{f:?}");
            assert_eq!(f.errors, 0);
        }
        println!("window: hb={}", window_text(&mut c).expect("on"));
        println!("{}", run::START_LINE.get().expect("started"));
        println!("{}", run::cost_text().expect("on"));
    }
}
