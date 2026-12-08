//! mac: the DirectStorage request log, `MACBOX_DIAG_DS_REQUESTS=<file>`
//! (off by default; needs no other switch): one text line per BCPack
//! request, appended by the DirectStorage workers, for an offline
//! simulation of a decoded-data cache. With
//! `MACBOX_DIAG_DS_ALL=1` too (off by default): a line per request of any
//! kind, the zlib-only and the plain (uncompressed) ones as well, which are
//! most of them (a dip had 5,002 zlib-only of 5,471 requests).
//!
//! Lines (space-separated; a file may hold several runs, each after its
//! own `#` lines):
//!
//! - `# macbox ds-requests v2 start_unix=<s>` and a `#` line naming the
//!   fields, when the log opens (v1, read by the tool too, had a shorter
//!   `R` line: the end in ms, one frame number, four times in ms);
//! - `P <hash> <size> <mtime> <path>`: a source file, once per run, when
//!   the title opens it: the hash of its path (64-bit FNV-1a of the path as
//!   the title names it, ASCII lower case, 16 hex digits), its size in
//!   bytes and modification time (Unix seconds) as read once at the open
//!   (`-` if unknown), then the path (it may hold spaces);
//! - `R <start_us> <end_us> <frame> <pf0> <pf1> <worker> <F|M> <hash>
//!   <offset> <source> <intermediate> <destination> <options> <bc> <A|P>
//!   <inplace> <total_us> <bcpack_us> <rebuild_us> <lane_wait_us> <lanes_us>
//!   <read_us> <inflate_us> <pages_us> <physical_wait_us> <copy_us>
//!   <report_us> <content> <hr> <hash_us> <cache> <list>`: a finished request: its start and
//!   end in microseconds since the log opened, the title's frame number
//!   (frame waits ended) at its end, the last presented frame (the
//!   `frame=` of "metal long frame": its timers count the request in frame
//!   `pf1 + 1`) at its start and its end, the worker's number, a file or a
//!   memory source (hash 0), the request's offset and its source,
//!   intermediate and destination sizes, its option bits (hex), the BC
//!   format number, an address or a page-list destination, whether the
//!   decode wrote the destination in place (`1`; `0`: into a buffer copied
//!   to the pages; `-`: it never got there), the whole request's time, the
//!   BCPack decode's, of it the block rebuild and the wait between its two
//!   threads, the lanes (decode less rebuild; `-` on the two-thread path),
//!   then the `ds.worker.*` timers' split (`-` each with the timers off:
//!   the log starts none of its own): the read, zlib, the physical pages
//!   (found or written), of that the wait for PHYSICAL and the copy into
//!   the pages, and telling the title's views; the content hash
//!   (`MACBOX_DIAG_DS_HASH=1`, else `-`: 16 hex digits, blake3's first 8
//!   bytes of the decoded bytes; of a cache hit, of the bytes it
//!   delivered), the result (hex HRESULT, 0 for
//!   success), and last, three fields later v2 logs add (the reader takes
//!   lines with or without them): the time the content hash took (`-` with
//!   the hash off or a request that never got to it; the `ds.worker.hash`
//!   timer's time), what the in-memory cache of decoded results
//!   (`MACBOX_DSTORAGE_MEMCACHE=1`) did with it: `H` served from it, `M` a
//!   miss (decoded; its result kept if it fits), `S` a miss not kept, its
//!   key not requested often enough before (`MACBOX_DSTORAGE_MEMCACHE_ADMIT`;
//!   first sight), `R` a miss not kept by the growth brake
//!   (`MACBOX_DSTORAGE_MEMCACHE_RAMP_MB_S`; logs before these two letters
//!   have `M` for every miss), `F` a hit decoded instead
//!   (its page list not filled yet, or its pages not writable), `C` a hit
//!   decoded and compared (`MACBOX_DSTORAGE_MEMCACHE_CHECK=1`; the decoded
//!   bytes delivered), `N` not cacheable (a memory source, a file whose
//!   size and time were not known, a destination smaller than
//!   `MACBOX_DSTORAGE_MEMCACHE_MIN`, a plain request, or a zlib-only one
//!   without `MACBOX_DSTORAGE_MEMCACHE_ZLIB=1`; with it, a zlib-only
//!   request's field means what a BCPack one's does, its inflate in place
//!   of the decode), `-` the cache off; and the page list read again after the write (gdk-hle's
//!   `check_list`): `-` not compared (an address destination, or a request
//!   that failed), `0` the same list as the one written through, else the
//!   number of entries that differ.
//!
//! A request that is not BCPack (`MACBOX_DIAG_DS_ALL=1`) has the same line
//! with `-` as its BC format number, 0 for the three BCPack times and `-`
//! for the lanes. No field names the kind: the option bits do (`options &
//! 0x1e` not 0: BCPack, zlib before it if bit 0 is set too; else bit 0 set:
//! zlib only; else plain, a copy of `source` bytes). Its content hash is of
//! the bytes it produced (zlib's output; a plain one's source bytes).
//!
//! Off: one relaxed load per request and per opened file, and one
//! relaxed store per present. On: a mutex and a buffered write per request
//! (no system call but when the buffer fills, 64 KiB or 1 MiB with
//! `MACBOX_DIAG_DS_ALL`, or a second has passed
//! since the last flush; the 5-second frame line flushes what a quiet
//! spell left). The content hash reads every decoded byte once more (on
//! the worker, outside `ds.worker.bcpack` and `bcpack_us`, inside the
//! request's total): for a run that checks the key, not one that times.
//! Size: a line is 130 to 150 bytes; BCPack alone is some 6% of the
//! requests, and with `MACBOX_DIAG_DS_ALL` a 10-minute run writes up to
//! some 900,000 lines, 120 to 135 MB.

use std::collections::HashSet;
use std::io::{BufWriter, Write};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

/// 0: not asked yet; 1: off; 2: on.
static STATE: AtomicU8 = AtomicU8::new(0);
static LOG: Mutex<Option<Log<std::fs::File>>> = Mutex::new(None);

/// Whether the log is written (one relaxed load once asked).
#[inline]
pub fn on() -> bool {
    match STATE.load(Relaxed) {
        0 => init(),
        s => s == 2,
    }
}

#[cold]
fn init() -> bool {
    let mut log = LOG.lock().unwrap_or_else(|e| e.into_inner());
    if STATE.load(Relaxed) != 0 {
        return STATE.load(Relaxed) == 2;
    }
    let path = std::env::var_os("MACBOX_DIAG_DS_REQUESTS").filter(|v| !v.is_empty() && v != "0");
    if let Some(path) = path {
        let path = crate::diag_trace::windows_path(&path.to_string_lossy());
        match std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            Ok(file) => {
                let unix = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
                let all = std::env::var_os("MACBOX_DIAG_DS_ALL").is_some_and(|v| !v.is_empty() && v != "0");
                // Every request: bursts of thousands of lines between two flushes.
                *log = Some(Log::new(file, unix, if all { 1 << 20 } else { 64 << 10 }));
                ALL.store(all, Relaxed);
                tracing::info!(path, all, "MACBOX_DIAG_DS_REQUESTS: request log on (BCPack requests; all = MACBOX_DIAG_DS_ALL: every request)");
            }
            Err(e) => tracing::warn!(path, error = %e, "MACBOX_DIAG_DS_REQUESTS: cannot open the file; no log"),
        }
    }
    STATE.store(if log.is_some() { 2 } else { 1 }, Relaxed);
    log.is_some()
}

/// Set with the log, by [`init`]: `MACBOX_DIAG_DS_ALL`.
static ALL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether the log takes every request, not BCPack ones alone
/// (`MACBOX_DIAG_DS_ALL=1` with the log [`on`]; off by default). One or two
/// relaxed loads once asked.
#[inline]
pub fn all_on() -> bool {
    on() && ALL.load(Relaxed)
}

/// The hash of a source file's path: 64-bit FNV-1a of its bytes, ASCII
/// lower case (the same in every run; never 0, which is a memory source).
pub fn path_hash(path: &str) -> u64 {
    let h = path.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ u64::from(b.to_ascii_lowercase())).wrapping_mul(0x0000_0100_0000_01b3)
    });
    h.max(1)
}

/// The last presented title frame (`Metal::present`'s `frame`, the
/// "metal long frame" line's): one relaxed store per present.
static PRESENTED: AtomicU64 = AtomicU64::new(0);

/// Notes title frame `frame` presented.
#[inline]
pub fn presented(frame: u64) {
    PRESENTED.store(frame, Relaxed);
}

/// The last presented title frame.
#[inline]
pub fn present_frame() -> u64 {
    PRESENTED.load(Relaxed)
}

/// Whether requests carry a content hash (`MACBOX_DIAG_DS_HASH=1`; read
/// once). Ask with the log [`on`].
pub fn hash_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("MACBOX_DIAG_DS_HASH").is_some_and(|v| !v.is_empty() && v != "0"))
}

/// A request's content hash: the first 8 bytes of blake3 of its decoded
/// bytes (little-endian).
pub fn content_hash(bytes: &[u8]) -> u64 {
    let hash = blake3::hash(bytes);
    u64::from_le_bytes(hash.as_bytes()[..8].try_into().unwrap_or_default())
}

/// A finished request (the module text has the fields).
#[derive(Clone, Copy, Debug, Default)]
pub struct Request {
    /// The source file's [`path_hash`]; 0 for a memory source.
    pub path_hash: u64,
    pub memory: bool,
    pub offset: u64,
    pub source: u32,
    pub intermediate: u32,
    pub destination: u32,
    pub options: u64,
    /// The BC format number; 0: not a BCPack request (`-` in the line).
    pub bc: u8,
    pub total_ns: u64,
    pub bcpack_ns: u64,
    pub rebuild_ns: u64,
    pub lane_wait_ns: u64,
    pub worker: u32,
    pub hr: i32,
    /// The last presented frame when it started.
    pub present_start: u64,
    /// A page-list destination, not an address.
    pub pages: bool,
    /// Decoded into the destination itself; `None`: it never got there.
    pub inplace: Option<bool>,
    /// The decode's lanes; `None` on the two-thread path.
    pub lanes_ns: Option<u64>,
    /// The `ds.worker.*` split (read, inflate, pages, PHYSICAL wait, copy,
    /// report); `None` with the timers off.
    pub stages_ns: Option<[u64; 6]>,
    pub content: Option<u64>,
    /// What hashing the content took; `None` when it was not hashed.
    pub hash_ns: Option<u64>,
    /// What the in-memory cache did (`H`, `M`, `S`, `R`, `F`, `C`, `N`; the
    /// module text); `None`: the cache is off.
    pub cache: Option<u8>,
    /// The page list read again after the write: how many entries differ
    /// from the list written through; `None`: not compared.
    pub list: Option<u32>,
}

struct Log<W: Write> {
    out: BufWriter<W>,
    start: Instant,
    flushed: Instant,
    /// The files whose `P` line this run has.
    seen: HashSet<u64>,
}

impl<W: Write> Log<W> {
    /// `buffer`: the writer's, in bytes.
    fn new(out: W, unix: u64, buffer: usize) -> Log<W> {
        let mut out = BufWriter::with_capacity(buffer, out);
        let _ = writeln!(out, "# macbox ds-requests v2 start_unix={unix}");
        let _ = writeln!(
            out,
            "# P hash size mtime path | R start_us end_us frame pf0 pf1 worker F|M hash offset source intermediate \
             destination options bc A|P inplace total_us bcpack_us rebuild_us lane_wait_us lanes_us read_us inflate_us \
             pages_us physical_wait_us copy_us report_us content hr hash_us cache list"
        );
        let now = Instant::now();
        Log { out, start: now, flushed: now, seen: HashSet::new() }
    }

    fn file(&mut self, hash: u64, path: &str, size: Option<u64>, mtime: Option<u64>) {
        if self.seen.insert(hash) {
            let n = |v: Option<u64>| v.map_or("-".to_string(), |v| v.to_string());
            let _ = writeln!(self.out, "P {hash:016x} {} {} {path}", n(size), n(mtime));
        }
    }

    /// `at`: its start and end (µs since the log opened); `frames`: the
    /// title's frame number and the last presented frame, at its end.
    fn request(&mut self, at: [u64; 2], frames: [u64; 2], r: &Request) {
        let f = |ns: u64| ns / 1000;
        let o = |ns: Option<u64>| ns.map_or("-".to_string(), |ns| f(ns).to_string());
        let stages = r.stages_ns.map_or([None; 6], |s| s.map(Some)).map(o).join(" ");
        let _ = writeln!(
            self.out,
            "R {} {} {} {} {} {} {} {:016x} {} {} {} {} {:#x} {} {} {} {} {} {} {} {} {stages} {} {:x} {} {} {}",
            at[0],
            at[1],
            frames[0],
            r.present_start,
            frames[1],
            r.worker,
            if r.memory { 'M' } else { 'F' },
            r.path_hash,
            r.offset,
            r.source,
            r.intermediate,
            r.destination,
            r.options,
            if r.bc == 0 { "-".to_string() } else { r.bc.to_string() },
            if r.pages { 'P' } else { 'A' },
            r.inplace.map_or('-', |i| if i { '1' } else { '0' }),
            f(r.total_ns),
            f(r.bcpack_ns),
            f(r.rebuild_ns),
            f(r.lane_wait_ns),
            o(r.lanes_ns),
            r.content.map_or("-".to_string(), |h| format!("{h:016x}")),
            r.hr as u32,
            o(r.hash_ns),
            r.cache.map_or('-', char::from),
            r.list.map_or("-".to_string(), |n| n.to_string())
        );
    }

    /// Flushes if a second has passed since the last flush.
    fn flush_due(&mut self, now: Instant) {
        if now.duration_since(self.flushed) >= Duration::from_secs(1) {
            let _ = self.out.flush();
            self.flushed = now;
        }
    }
}

/// A source file the title opened, with its size and modification time
/// (Unix seconds) as read at the open: its [`path_hash`], its `P` line
/// written if the run has none yet. Call with the log [`on`].
pub fn file(path: &str, size: Option<u64>, mtime: Option<u64>) -> u64 {
    let hash = path_hash(path);
    if let Some(log) = LOG.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        log.file(hash, path, size, mtime);
    }
    hash
}

/// Writes the line of a request that began at `started` and has just
/// finished. Call with the log [`on`] (a request that is not BCPack: with
/// [`all_on`]).
pub fn request(r: &Request, started: Instant) {
    let frames = [crate::frame::current(), present_frame()];
    if let Some(log) = LOG.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        let now = Instant::now();
        let us = |t: Instant| t.saturating_duration_since(log.start).as_micros() as u64;
        log.request([us(started), us(now)], frames, r);
        log.flush_due(now);
    }
}

/// Flushes what a spell without requests left unwritten (the 5-second
/// frame line calls this; nothing with the log off).
pub fn flush_due() {
    if on()
        && let Ok(mut log) = LOG.try_lock()
        && let Some(log) = log.as_mut()
    {
        log.flush_due(Instant::now());
    }
}

/// Whether the upload pass's two probes run (`MACBOX_DIAG_UPLOAD_PROBES=1`
/// with `MACBOX_METAL_STATS`, whose long-frame line shows them; off by
/// default; read once, then one relaxed load): the long-frame line's
/// `tracked=` / `part=` (`crate::watch::watched_before`, the guard lock per
/// pass with new textures) and its `lead_ms=` (the table below: a mutex per
/// DirectStorage write report, per map, unmap or alias of title memory and
/// per pass with new textures). Off, none of it is asked or kept and the
/// fields read `-`: with them on a run had five times the long frames.
#[inline]
pub fn probes_on() -> bool {
    static PROBES: AtomicU8 = AtomicU8::new(0);
    match PROBES.load(Relaxed) {
        0 => {
            let set = |name| std::env::var_os(name).is_some_and(|v| !v.is_empty() && v != "0");
            let on = set("MACBOX_DIAG_UPLOAD_PROBES") && set("MACBOX_METAL_STATS");
            PROBES.store(if on { 2 } else { 1 }, Relaxed);
            on
        }
        s => s == 2,
    }
}

/// The 64 KiB pages of title memory DirectStorage reported written, with
/// the time of the last report (ms on [`lead_now`]'s clock). Ask with
/// [`probes_on`]; nothing is kept otherwise.
#[derive(Default)]
struct Written(std::collections::BTreeMap<usize, u64>);

const LEAD_PAGE: usize = 64 << 10;

impl Written {
    fn pages(at: usize, len: usize) -> std::ops::Range<usize> {
        at / LEAD_PAGE..at.saturating_add(len).div_ceil(LEAD_PAGE)
    }

    fn wrote(&mut self, at: usize, len: usize, now: u64) {
        for page in Written::pages(at, len) {
            self.0.insert(page, now);
        }
    }

    /// The pages show other memory now: what was written there is gone.
    fn remapped(&mut self, at: usize, len: usize) {
        let pages = Written::pages(at, len);
        if self.0.range(pages.clone()).next().is_some() {
            self.0.retain(|page, _| !pages.contains(page));
        }
    }

    /// The page at `at` shows what the pages at `others` show: its last
    /// write is theirs.
    fn aliased(&mut self, at: usize, others: &[usize]) {
        if let Some(last) = others.iter().filter_map(|o| self.0.get(&(o / LEAD_PAGE))).max().copied() {
            let mine = self.0.entry(at / LEAD_PAGE).or_insert(last);
            *mine = (*mine).max(last);
        }
    }

    /// Ms from the last report covering a page of `[at, at + len)` to `now`.
    fn ago(&self, at: usize, len: usize, now: u64) -> Option<u64> {
        self.0.range(Written::pages(at, len)).map(|(_, &t)| t).max().map(|t| now.saturating_sub(t))
    }
}

static WRITTEN: Mutex<Written> = Mutex::new(Written(std::collections::BTreeMap::new()));

fn written() -> std::sync::MutexGuard<'static, Written> {
    WRITTEN.lock().unwrap_or_else(|e| e.into_inner())
}

/// Ms since the first call.
fn lead_now() -> u64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

/// DirectStorage finished writing title memory `[at, at + len)` (a request
/// with an address destination). Call with [`probes_on`].
pub fn wrote(at: usize, len: usize) {
    let _t = crate::diag_time::scope(crate::diag_time::Slot::DsWorkerProbeWrote);
    written().wrote(at, len, lead_now());
}

/// DirectStorage finished writing the pages title views show at
/// `addresses` (the write watch's report). Call with [`probes_on`].
pub fn wrote_pages(addresses: &[usize]) {
    let _t = crate::diag_time::scope(crate::diag_time::Slot::DsWorkerProbeWrote);
    let now = lead_now();
    let mut w = written();
    for &at in addresses {
        w.wrote(at, 1, now);
    }
}

/// Title memory `[at, at + len)` was mapped or unmapped. Call with [`probes_on`].
pub fn pages_remapped(at: usize, len: usize) {
    let _t = crate::diag_time::scope(crate::diag_time::Slot::WatchProbeLeadMap);
    written().remapped(at, len);
}

/// Each page at `.0` now shows what the pages at `.1` show. Call with
/// [`probes_on`].
pub fn pages_aliased<'a>(items: impl Iterator<Item = (usize, &'a [usize])>) {
    let _t = crate::diag_time::scope(crate::diag_time::Slot::WatchProbeLeadMap);
    let mut w = written();
    if w.0.is_empty() {
        return;
    }
    for (at, others) in items {
        w.aliased(at, others);
    }
}

/// Ms since DirectStorage last reported a write covering a page of title
/// memory `[at, at + len)` (to an address there, or to physical pages a
/// title view showed there then, or that were mapped there since beside
/// such a view); `None`: no such report (not DirectStorage's bytes, or
/// written while no title view showed the pages). Call with [`probes_on`].
pub fn written_ms_ago(at: usize, len: usize) -> Option<u64> {
    written().ago(at, len, lead_now())
}

/// mac, `MACBOX_DIAG_UPLOAD_PROBES` (`crate::metal::texture`, the long-frame
/// line's `again=`): the host textures forgotten lately, by key `K` (the
/// texture cache's own key), each with the frame it was forgotten in and
/// the content hashes it had uploaded per subresource (empty: not known).
/// At most `cap` keys; the one forgotten longest ago goes first.
pub struct Forgotten<K> {
    map: std::collections::HashMap<K, Gone>,
    /// Keys kept per address.
    addresses: std::collections::HashMap<usize, u32>,
    /// Every note in order, with its serial: one whose key was noted again
    /// or made again since is stale and skipped.
    order: std::collections::VecDeque<(K, usize, u64)>,
    cap: usize,
    serial: u64,
}

struct Gone {
    serial: u64,
    frame: u64,
    hashes: Box<[u64]>,
}

/// What [`Forgotten::made`] says of a newly made texture.
#[derive(Debug, PartialEq, Eq)]
pub enum Again {
    /// Its very key was forgotten `age` frames ago, with these hashes.
    Key { age: u64, hashes: Box<[u64]> },
    /// Another key was forgotten at its address.
    Addr,
    Fresh,
}

/// `again=`'s age buckets of [`Again::Key`]: forgotten at most 2, 30, 600
/// frames ago, or longer (0..=3).
pub fn again_bucket(age: u64) -> usize {
    match age {
        0..=2 => 0,
        3..=30 => 1,
        31..=600 => 2,
        _ => 3,
    }
}

impl<K: std::hash::Hash + Eq + Copy> Forgotten<K> {
    pub fn new(cap: usize) -> Forgotten<K> {
        Forgotten { map: Default::default(), addresses: Default::default(), order: Default::default(), cap: cap.max(1), serial: 0 }
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    fn left(&mut self, address: usize) {
        if let Some(n) = self.addresses.get_mut(&address) {
            *n -= 1;
            if *n == 0 {
                self.addresses.remove(&address);
            }
        }
    }

    /// The texture of `key` at `address` was forgotten in frame `frame`.
    pub fn forgot(&mut self, key: K, address: usize, frame: u64, hashes: Box<[u64]>) {
        self.serial += 1;
        let serial = self.serial;
        if self.map.insert(key, Gone { serial, frame, hashes }).is_none() {
            *self.addresses.entry(address).or_insert(0) += 1;
        }
        self.order.push_back((key, address, serial));
        // Over the cap: the oldest goes (stale notes are only dropped).
        while self.map.len() > self.cap {
            let Some((key, address, serial)) = self.order.pop_front() else { break };
            if self.map.get(&key).is_some_and(|g| g.serial == serial) {
                self.map.remove(&key);
                self.left(address);
            }
        }
        // Keys forgotten and made over and over leave stale notes behind:
        // swept when they outnumber the cap (at most once per `cap` notes).
        if self.order.len() > 2 * self.cap {
            let map = &self.map;
            self.order.retain(|(key, _, serial)| map.get(key).is_some_and(|g| g.serial == *serial));
        }
    }

    /// A texture of `key` is made at `address` in frame `frame`: what was
    /// forgotten there (its own note is taken out: it lives again).
    pub fn made(&mut self, key: &K, address: usize, frame: u64) -> Again {
        match self.map.remove(key) {
            Some(gone) => {
                self.left(address);
                Again::Key { age: frame.saturating_sub(gone.frame), hashes: gone.hashes }
            }
            None if self.addresses.contains_key(&address) => Again::Addr,
            None => Again::Fresh,
        }
    }
}

/// mac, `MACBOX_DIAG_UPLOAD_PROBES` (the long-frame line's `seen=`): the
/// contents uploaded lately, each as one 64-bit [`seen_key`]. At most `cap`
/// keys; the one added longest ago goes first (seeing it again does not
/// renew it).
pub struct SeenSet {
    set: HashSet<u64>,
    order: std::collections::VecDeque<u64>,
    cap: usize,
}

impl SeenSet {
    pub fn new(cap: usize) -> SeenSet {
        SeenSet { set: HashSet::new(), order: Default::default(), cap: cap.max(1) }
    }

    /// Whether `key` was in the set already; it is now.
    pub fn seen(&mut self, key: u64) -> bool {
        if !self.set.insert(key) {
            return true;
        }
        self.order.push_back(key);
        if self.order.len() > self.cap
            && let Some(old) = self.order.pop_front()
        {
            self.set.remove(&old);
        }
        false
    }
}

/// An uploaded content's key in a [`SeenSet`]: its content hash folded with
/// its byte length, its width, height and depth, its element's bytes, its
/// swizzle and its format (64 bits of all eight; the hash itself is 64).
pub fn seen_key(hash: u64, bytes: u64, size: [u32; 3], element: u32, swizzle: u32, format: u32) -> u64 {
    let pair = |a: u32, b: u32| u64::from(a) << 32 | u64::from(b);
    [bytes, pair(size[0], size[1]), pair(size[2], element), pair(swizzle, format)]
        .into_iter()
        .fold(hash, |h, v| (h ^ v).wrapping_mul(0x9e37_79b9_7f4a_7c15).rotate_left(29))
}

/// BCPack requests finished and the bytes they decoded, since the last
/// [`window_text`] (counted by the workers with the timers on).
static BCPACK: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Counts a finished BCPack request of `bytes` decoded bytes.
#[inline]
pub fn count_bcpack(bytes: u64) {
    BCPACK[0].fetch_add(1, Relaxed);
    BCPACK[1].fetch_add(bytes, Relaxed);
}

/// The same for the requests that are not BCPack: zlib-only ones and the
/// bytes they inflated, plain ones and the bytes they copied.
static OTHER: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// Counts a finished request that is not BCPack: `zlib` and the `bytes` it
/// inflated, else plain and the bytes it copied (two relaxed adds).
#[inline]
pub fn count_other(zlib: bool, bytes: u64) {
    let at = if zlib { 0 } else { 2 };
    OTHER[at].fetch_add(1, Relaxed);
    OTHER[at + 1].fetch_add(bytes, Relaxed);
}

/// The 5-second "metal diag timers" line's `ds=` field: the window's
/// BCPack requests and decoded bytes, the zlib-only and the plain ones
/// likewise, and with the in-memory cache of decoded results on, its
/// `cache=[...]` ([`cache_text`]); with the cache off and the request log
/// on, `list_changed_decode=` alone (the window's; the baseline of the
/// page-list check).
pub fn window_text() -> String {
    let [requests, bytes] = BCPACK.each_ref().map(|c| c.swap(0, Relaxed));
    let other = OTHER.each_ref().map(|c| c.swap(0, Relaxed));
    let mut text = window_counts(requests, bytes, other);
    if CACHE.is_on() {
        let now = CACHE.values();
        let mut last = CACHE_LAST.lock().unwrap_or_else(|e| e.into_inner());
        text.push(' ');
        text.push_str(&cache_text(&now, &last, CACHE.zlib_on()));
        *last = now;
    } else if on() {
        static LAST: AtomicU64 = AtomicU64::new(0);
        let now = CACHE.get(CACHE_LIST_CHANGED_DECODE);
        text.push_str(&format!(" list_changed_decode={}", now.wrapping_sub(LAST.swap(now, Relaxed))));
    }
    text
}

fn window_counts(requests: u64, bytes: u64, [zlib, zlib_bytes, plain, plain_bytes]: [u64; 4]) -> String {
    format!(
        "bcpack_requests={requests} bcpack_bytes={bytes} zlib_requests={zlib} zlib_bytes={zlib_bytes} \
         plain_requests={plain} plain_bytes={plain_bytes}"
    )
}

/// mac: the counters of the in-memory cache of decoded results
/// (`MACBOX_DSTORAGE_MEMCACHE=1`, gdk-hle's `modules::dscache`), totals
/// since it started, indexed by the `CACHE_*` constants. Relaxed atomics,
/// bumped by the DirectStorage workers; read by the 5-second line. The
/// first twelve are as before zlib-only requests could be cached: their
/// per-request ones (hits, misses, hit and kept bytes, fallbacks, checked,
/// mismatches; since admission and the growth brake also first sight and
/// ramp-skipped, at the end) count BCPack requests; zlib-only requests
/// (`MACBOX_DSTORAGE_MEMCACHE_ZLIB=1`) have their own (`CACHE_ZLIB_*`,
/// [`cache_kind`]). Evicted and resident bytes (both kinds; the zlib-only
/// results' share apart, last), the seen filter's size, late waits and the
/// page-list checks are shared.
pub struct CacheCounters {
    counts: [AtomicU64; CACHE_COUNTS],
    on: std::sync::atomic::AtomicBool,
    zlib: std::sync::atomic::AtomicBool,
}

/// Requests served from the cache (copied into their destination).
pub const CACHE_HITS: usize = 0;
/// Cacheable requests not in it (decoded, their result kept if it fits).
pub const CACHE_MISSES: usize = 1;
/// Bytes copied into destinations by hits.
pub const CACHE_HIT_BYTES: usize = 2;
/// Bytes of results added to the cache.
pub const CACHE_KEPT_BYTES: usize = 3;
/// Bytes of results evicted (least recently used first) to stay under the cap.
pub const CACHE_EVICTED_BYTES: usize = 4;
/// Bytes the cache holds now (a level, not a total; per-entry overhead included).
pub const CACHE_RESIDENT_BYTES: usize = 5;
/// Hits whose page list had to be read again before their pages could be written.
pub const CACHE_LATE_WAITS: usize = 6;
/// Hits that were decoded instead (their page list was not filled yet, or
/// their pages could not be written).
pub const CACHE_FALLBACKS: usize = 7;
/// Hits decoded again and compared (`MACBOX_DSTORAGE_MEMCACHE_CHECK=1`).
pub const CACHE_CHECKED: usize = 8;
/// Of those, the ones whose decode differed from the cached bytes (must be 0).
pub const CACHE_MISMATCHES: usize = 9;
/// Page-list requests whose list, read again after the write, was not the
/// one written through (detection only; gdk-hle's `check_list`): hits, and
/// requests decoded (these are counted with the cache off too, when the
/// request log is on).
pub const CACHE_LIST_CHANGED_HIT: usize = 10;
pub const CACHE_LIST_CHANGED_DECODE: usize = 11;
/// The zlib-only requests' own counters (`MACBOX_DSTORAGE_MEMCACHE_ZLIB=1`),
/// as their BCPack namesakes ([`cache_kind`]).
pub const CACHE_ZLIB_HITS: usize = 12;
pub const CACHE_ZLIB_MISSES: usize = 13;
pub const CACHE_ZLIB_HIT_BYTES: usize = 14;
pub const CACHE_ZLIB_KEPT_BYTES: usize = 15;
pub const CACHE_ZLIB_FALLBACKS: usize = 16;
pub const CACHE_ZLIB_CHECKED: usize = 17;
pub const CACHE_ZLIB_MISMATCHES: usize = 18;
/// Misses not kept because their key had not been requested often enough
/// before (`MACBOX_DSTORAGE_MEMCACHE_ADMIT`; with 2, its first sight): the
/// key is noted instead (part of [`CACHE_MISSES`]).
pub const CACHE_FIRST_SIGHT: usize = 19;
/// Misses admitted but not kept: keeping them would have taken the bytes
/// kept in the current second past the growth brake
/// (`MACBOX_DSTORAGE_MEMCACHE_RAMP_MB_S`; part of [`CACHE_MISSES`]).
pub const CACHE_RAMP_SKIPPED: usize = 20;
/// Keys the seen filter holds now, both generations (a level; shared).
pub const CACHE_SEEN_KEYS: usize = 21;
pub const CACHE_ZLIB_FIRST_SIGHT: usize = 22;
pub const CACHE_ZLIB_RAMP_SKIPPED: usize = 23;
/// The zlib-only results' share of [`CACHE_EVICTED_BYTES`] and of
/// [`CACHE_RESIDENT_BYTES`] (a level); BCPack's is the rest.
pub const CACHE_ZLIB_EVICTED_BYTES: usize = 24;
pub const CACHE_ZLIB_RESIDENT_BYTES: usize = 25;
pub const CACHE_COUNTS: usize = 26;
/// The counters' names in [`cache_text`], in index order.
const CACHE_NAMES: [&str; CACHE_COUNTS] = [
    "hits",
    "misses",
    "hit_bytes",
    "kept_bytes",
    "evicted_bytes",
    "resident_bytes",
    "late_waits",
    "fallbacks",
    "checked",
    "mismatches",
    "list_changed_hit",
    "list_changed_decode",
    "zlib_hits",
    "zlib_misses",
    "zlib_hit_bytes",
    "zlib_kept_bytes",
    "zlib_fallbacks",
    "zlib_checked",
    "zlib_mismatches",
    "first_sight",
    "ramp_skipped",
    "seen_keys",
    "zlib_first_sight",
    "zlib_ramp_skipped",
    "zlib_evicted_bytes",
    "zlib_resident_bytes",
];
/// The counters the line shows, in its order, without zlib-only caching:
/// the first twelve (the line as it was before zlib-only requests could be
/// cached), then admission's and the brake's.
const CACHE_SHOWN_BCPACK: [usize; 15] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 19, 20, 21];
/// The same with zlib-only caching: then the zlib-only requests' own, and
/// last their share of the evicted and resident bytes.
const CACHE_SHOWN_ZLIB: [usize; CACHE_COUNTS] =
    [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 19, 20, 21, 12, 13, 14, 15, 16, 17, 18, 22, 23, 24, 25];
/// The counters that are levels (shown as they are), not totals (shown as
/// the window's difference).
const CACHE_LEVELS: [usize; 3] = [CACHE_RESIDENT_BYTES, CACHE_SEEN_KEYS, CACHE_ZLIB_RESIDENT_BYTES];

/// The counter `i` (a `CACHE_*` index of a BCPack request's counter) of a
/// request of the kind given: `zlib` (a zlib-only request) its `CACHE_ZLIB_*`
/// namesake; counters without one (shared) are `i` itself.
pub const fn cache_kind(i: usize, zlib: bool) -> usize {
    if !zlib {
        return i;
    }
    match i {
        CACHE_HITS => CACHE_ZLIB_HITS,
        CACHE_MISSES => CACHE_ZLIB_MISSES,
        CACHE_HIT_BYTES => CACHE_ZLIB_HIT_BYTES,
        CACHE_KEPT_BYTES => CACHE_ZLIB_KEPT_BYTES,
        CACHE_FALLBACKS => CACHE_ZLIB_FALLBACKS,
        CACHE_CHECKED => CACHE_ZLIB_CHECKED,
        CACHE_MISMATCHES => CACHE_ZLIB_MISMATCHES,
        CACHE_FIRST_SIGHT => CACHE_ZLIB_FIRST_SIGHT,
        CACHE_RAMP_SKIPPED => CACHE_ZLIB_RAMP_SKIPPED,
        other => other,
    }
}

impl CacheCounters {
    #[allow(clippy::new_without_default)]
    pub const fn new() -> CacheCounters {
        CacheCounters {
            counts: [const { AtomicU64::new(0) }; CACHE_COUNTS],
            on: std::sync::atomic::AtomicBool::new(false),
            zlib: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Adds `n` to counter `i`, returning its new total.
    #[inline]
    pub fn add(&self, i: usize, n: u64) -> u64 {
        self.counts[i].fetch_add(n, Relaxed).wrapping_add(n)
    }

    /// Takes `n` from counter `i` (a level, such as the resident bytes),
    /// saturating at 0: a level never wraps, even if a subtraction is seen
    /// before the addition it undoes (the cache orders them under its
    /// shard locks, so it should not happen).
    #[inline]
    pub fn sub(&self, i: usize, n: u64) {
        let _ = self.counts[i].fetch_update(Relaxed, Relaxed, |v| Some(v.saturating_sub(n)));
    }

    #[inline]
    pub fn set(&self, i: usize, n: u64) {
        self.counts[i].store(n, Relaxed);
    }

    #[inline]
    pub fn get(&self, i: usize) -> u64 {
        self.counts[i].load(Relaxed)
    }

    pub fn values(&self) -> [u64; CACHE_COUNTS] {
        std::array::from_fn(|i| self.get(i))
    }

    /// The cache is on: the 5-second line shows these.
    pub fn turn_on(&self) {
        self.on.store(true, Relaxed);
    }

    pub fn is_on(&self) -> bool {
        self.on.load(Relaxed)
    }

    /// zlib-only requests are cached too: the line shows their counters.
    pub fn turn_on_zlib(&self) {
        self.zlib.store(true, Relaxed);
    }

    pub fn zlib_on(&self) -> bool {
        self.zlib.load(Relaxed)
    }
}

/// The process's cache counters.
pub static CACHE: CacheCounters = CacheCounters::new();
/// [`CACHE`] as the last 5-second line read it.
static CACHE_LAST: Mutex<[u64; CACHE_COUNTS]> = Mutex::new([0; CACHE_COUNTS]);

/// `cache=[hits=.. misses=.. ...]`: what each counter added between
/// `before` and `now`, except `resident_bytes` and `seen_keys` (their
/// levels now); then the mismatches since the cache started
/// (`mismatches_total`, both kinds). `zlib`: zlib-only requests are cached
/// too, and their counters (`zlib_hits=` ... and last
/// `zlib_evicted_bytes= zlib_resident_bytes=`, a level) follow the shared ones;
/// without it the line is as it was before they could be, with
/// `first_sight= ramp_skipped= seen_keys=` after it.
pub fn cache_text(now: &[u64; CACHE_COUNTS], before: &[u64; CACHE_COUNTS], zlib: bool) -> String {
    let shown: &[usize] = if zlib { &CACHE_SHOWN_ZLIB } else { &CACHE_SHOWN_BCPACK };
    let fields: Vec<String> = shown
        .iter()
        .map(|&i| {
            let v = if CACHE_LEVELS.contains(&i) { now[i] } else { now[i].wrapping_sub(before[i]) };
            format!("{}={v}", CACHE_NAMES[i])
        })
        .collect();
    format!(
        "cache=[{} mismatches_total={}]",
        fields.join(" "),
        now[CACHE_MISMATCHES] + now[CACHE_ZLIB_MISMATCHES]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_hash_is_fnv1a_of_the_lower_case_path() {
        // FNV-1a 64 of "a" is af63dc4c8601ec8c.
        assert_eq!(path_hash("a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(path_hash("G:\\Media\\Tex.PAK"), path_hash("g:\\media\\tex.pak"));
        assert_ne!(path_hash("g:\\media\\tex.pak"), path_hash("g:\\media\\tex2.pak"));
        assert_ne!(path_hash(""), 0);
    }

    #[test]
    fn lines_have_the_documented_fields_and_a_file_is_named_once() {
        let mut log = Log::new(Vec::new(), 1_765_000_000, 64 << 10);
        let hash = path_hash("g:\\media\\tex.pak");
        log.file(hash, "g:\\media\\tex.pak", Some(4096), Some(1_700_000_000));
        log.file(hash, "g:\\media\\tex.pak", Some(4096), Some(1_700_000_000));
        log.file(7, "a b.pak", None, None);
        let r = Request {
            path_hash: hash,
            memory: false,
            offset: 65536,
            source: 1000,
            intermediate: 0,
            destination: 4096,
            options: 0x20_000e,
            bc: 7,
            total_ns: 12_345_678,
            bcpack_ns: 10_000_000,
            rebuild_ns: 4_500_000,
            lane_wait_ns: 250_000,
            worker: 3,
            hr: 0,
            present_start: 40,
            pages: true,
            inplace: Some(false),
            lanes_ns: Some(5_500_000),
            stages_ns: Some([1_000_000, 0, 700_000, 20_000, 600_000, 45_999]),
            content: Some(0x0123_4567_89ab_cdef),
            hash_ns: Some(321_999),
            cache: Some(b'H'),
            list: Some(0),
        };
        log.request([1_487_654, 1_500_000], [42, 41], &r);
        let bare = Request {
            pages: false,
            inplace: None,
            lanes_ns: None,
            stages_ns: None,
            content: None,
            hash_ns: None,
            cache: None,
            list: None,
            ..r
        };
        log.request([1_500_100, 1_501_000], [42, 41], &Request { path_hash: 0, memory: true, hr: 0x8007_000D_u32 as i32, ..bare });
        // `MACBOX_DIAG_DS_ALL`: a zlib-only request into pages whose list changed, and a plain one.
        let other = Request { bc: 0, bcpack_ns: 0, rebuild_ns: 0, lane_wait_ns: 0, lanes_ns: None, cache: Some(b'N'), ..r };
        log.request([1_600_000, 1_601_000], [43, 42], &Request { options: 0x20_0001, intermediate: 0, list: Some(2), ..other });
        log.request([1_700_000, 1_700_500], [43, 42], &Request { options: 0, source: 4096, pages: false, list: None, ..other });
        let text = String::from_utf8(log.out.into_inner().unwrap()).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "# macbox ds-requests v2 start_unix=1765000000");
        assert!(lines[1].starts_with("# P hash size mtime path | R start_us end_us frame pf0 pf1 worker"));
        // The `#` line names every field of an `R` line.
        assert_eq!(lines[1].split(" | ").nth(1).map(|r| r.split(' ').count()), Some(lines[4].split(' ').count()));
        assert_eq!(lines[2], format!("P {hash:016x} 4096 1700000000 g:\\media\\tex.pak"));
        assert_eq!(lines[3], "P 0000000000000007 - - a b.pak");
        assert_eq!(
            lines[4],
            format!(
                "R 1487654 1500000 42 40 41 3 F {hash:016x} 65536 1000 0 4096 0x20000e 7 P 0 12345 10000 4500 250 5500 \
                 1000 0 700 20 600 45 0123456789abcdef 0 321 H 0"
            )
        );
        assert_eq!(
            lines[5],
            "R 1500100 1501000 42 40 41 3 M 0000000000000000 65536 1000 0 4096 0x20000e 7 A - 12345 10000 4500 250 - \
             - - - - - - - 8007000d - - -"
        );
        assert_eq!(
            lines[6],
            format!(
                "R 1600000 1601000 43 40 42 3 F {hash:016x} 65536 1000 0 4096 0x200001 - P 0 12345 0 0 0 - \
                 1000 0 700 20 600 45 0123456789abcdef 0 321 N 2"
            )
        );
        assert_eq!(
            lines[7],
            format!(
                "R 1700000 1700500 43 40 42 3 F {hash:016x} 65536 4096 0 4096 0x0 - A 0 12345 0 0 0 - \
                 1000 0 700 20 600 45 0123456789abcdef 0 321 N -"
            )
        );
        assert_eq!(lines.len(), 8);
        assert_eq!(
            window_counts(3, 300, [50, 5000, 7, 70]),
            "bcpack_requests=3 bcpack_bytes=300 zlib_requests=50 zlib_bytes=5000 plain_requests=7 plain_bytes=70"
        );
    }

    #[test]
    fn diag_written_pages_keep_their_last_report() {
        let page = LEAD_PAGE;
        let mut w = Written::default();
        assert_eq!(w.ago(0, 4 * page, 100), None);
        w.wrote(page + 5, 2 * page, 100); // pages 1, 2, 3
        w.wrote(3 * page, 1, 140);
        assert_eq!(w.ago(0, page, 200), None);
        assert_eq!(w.ago(page, page, 200), Some(100));
        // The last report over any page of the range.
        assert_eq!(w.ago(0, 4 * page, 200), Some(60));
        // A page mapped where a written one shows has its time; an unwritten one gives none.
        w.aliased(9 * page, &[0, 2 * page]);
        w.aliased(10 * page, &[0]);
        assert_eq!(w.ago(9 * page, 1, 200), Some(100));
        assert_eq!(w.ago(10 * page, 1, 200), None);
        // Mapped anew: forgotten.
        w.remapped(2 * page, 2 * page);
        assert_eq!(w.ago(0, 4 * page, 200), Some(100));
        assert_eq!(w.ago(2 * page, 2 * page, 200), None);
    }

    #[test]
    fn diag_forgotten_textures_are_classed_by_key_address_and_age() {
        let mut f: Forgotten<(usize, u8)> = Forgotten::new(3);
        assert_eq!(f.made(&(0x1000, 1), 0x1000, 5), Again::Fresh);
        f.forgot((0x1000, 1), 0x1000, 10, vec![4, 1].into());
        f.forgot((0x2000, 1), 0x2000, 10, Box::default());
        // Another description at a forgotten address; nothing known elsewhere.
        assert_eq!(f.made(&(0x1000, 2), 0x1000, 11), Again::Addr);
        assert_eq!(f.made(&(0x3000, 1), 0x3000, 11), Again::Fresh);
        // The very key: its age and hashes, once (it lives again).
        assert_eq!(f.made(&(0x1000, 1), 0x1000, 12), Again::Key { age: 2, hashes: vec![4, 1].into() });
        assert_eq!(f.made(&(0x1000, 1), 0x1000, 12), Again::Fresh);
        assert_eq!(f.made(&(0x1000, 2), 0x1000, 12), Again::Fresh);
        // Forgotten twice: the later note counts, and the address is counted once.
        f.forgot((0x2000, 1), 0x2000, 40, vec![9].into());
        assert_eq!(f.len(), 1);
        assert_eq!(f.made(&(0x2000, 1), 0x2000, 45), Again::Key { age: 5, hashes: vec![9].into() });
        assert_eq!(f.made(&(0x2000, 2), 0x2000, 45), Again::Fresh);
        assert!(f.is_empty());
        // Over the cap the oldest goes, its address with it.
        for (i, at) in [0x10000usize, 0x20000, 0x30000, 0x40000].into_iter().enumerate() {
            f.forgot((at, 1), at, 50 + i as u64, Box::default());
        }
        assert_eq!(f.len(), 3);
        assert_eq!(f.made(&(0x10000, 1), 0x10000, 60), Again::Fresh);
        assert_eq!(f.made(&(0x10000, 2), 0x10000, 60), Again::Fresh);
        assert_eq!(f.made(&(0x20000, 2), 0x20000, 60), Again::Addr);
        assert_eq!(f.made(&(0x40000, 1), 0x40000, 60), Again::Key { age: 7, hashes: Box::default() });
        // One key forgotten and made over and over keeps the notes bounded.
        for frame in 0..100 {
            f.forgot((0x50000, 1), 0x50000, frame, Box::default());
            assert!(matches!(f.made(&(0x50000, 1), 0x50000, frame), Again::Key { age: 0, .. }));
        }
        assert!(f.order.len() <= 6);
        assert_eq!(f.made(&(0x20000, 1), 0x20000, 60), Again::Key { age: 9, hashes: Box::default() });
        assert_eq!([0, 2, 3, 30, 31, 600, 601, u64::MAX].map(again_bucket), [0, 0, 1, 1, 2, 2, 3, 3]);
    }

    #[test]
    fn diag_seen_contents_are_kept_up_to_the_cap() {
        let mut s = SeenSet::new(2);
        let key = |hash, bytes| seen_key(hash, bytes, [64, 64, 1], 8, 9, 71);
        assert!(!s.seen(key(100, 4096)));
        assert!(s.seen(key(100, 4096)));
        // Any other field makes another content.
        assert!(!s.seen(key(100, 8192)));
        assert_ne!(key(100, 4096), seen_key(100, 4096, [64, 64, 1], 8, 9, 72));
        assert_ne!(key(100, 4096), seen_key(100, 4096, [64, 32, 1], 8, 9, 71));
        assert_ne!(key(100, 4096), seen_key(100, 4096, [64, 64, 1], 8, 5, 71));
        // A third pushes the first out (the oldest, though seen again since).
        assert!(!s.seen(key(101, 4096)));
        assert!(!s.seen(key(100, 4096)));
        assert!(s.seen(key(101, 4096)));
        assert_eq!((s.set.len(), s.order.len()), (2, 2));
    }

    #[test]
    fn diag_cache_text_gives_window_deltas_and_the_resident_level() {
        let mut before = [0; CACHE_COUNTS];
        let mut now = [0; CACHE_COUNTS];
        before[..12].copy_from_slice(&[10, 20, 1000, 2000, 300, 5000, 1, 2, 3, 0, 4, 9]);
        now[..12].copy_from_slice(&[15, 21, 1500, 2100, 400, 4800, 1, 3, 7, 2, 5, 9]);
        before[19..24].copy_from_slice(&[3, 1, 50, 30, 9]);
        now[19..24].copy_from_slice(&[7, 1, 40, 90, 12]);
        before[24..].copy_from_slice(&[100, 4000]);
        now[24..].copy_from_slice(&[160, 3000]);
        // Without zlib-only caching: the line as before it existed, then
        // admission's and the brake's (the seen filter's size a level).
        assert_eq!(
            cache_text(&now, &before, false),
            "cache=[hits=5 misses=1 hit_bytes=500 kept_bytes=100 evicted_bytes=100 resident_bytes=4800 late_waits=0 \
             fallbacks=1 checked=4 mismatches=2 list_changed_hit=1 list_changed_decode=0 first_sight=4 ramp_skipped=0 \
             seen_keys=40 mismatches_total=2]"
        );
        // With it: the zlib-only requests' own counters after the shared ones,
        // and mismatches_total of both kinds.
        before[12..19].copy_from_slice(&[100, 7, 4096, 8192, 0, 0, 0]);
        now[12..19].copy_from_slice(&[160, 9, 8192, 16384, 1, 5, 1]);
        assert_eq!(
            cache_text(&now, &before, true),
            "cache=[hits=5 misses=1 hit_bytes=500 kept_bytes=100 evicted_bytes=100 resident_bytes=4800 late_waits=0 \
             fallbacks=1 checked=4 mismatches=2 list_changed_hit=1 list_changed_decode=0 first_sight=4 ramp_skipped=0 \
             seen_keys=40 zlib_hits=60 zlib_misses=2 zlib_hit_bytes=4096 zlib_kept_bytes=8192 zlib_fallbacks=1 \
             zlib_checked=5 zlib_mismatches=1 zlib_first_sight=60 zlib_ramp_skipped=3 zlib_evicted_bytes=60 \
             zlib_resident_bytes=3000 mismatches_total=3]"
        );
        for (i, z) in [
            (CACHE_HITS, CACHE_ZLIB_HITS),
            (CACHE_MISSES, CACHE_ZLIB_MISSES),
            (CACHE_HIT_BYTES, CACHE_ZLIB_HIT_BYTES),
            (CACHE_KEPT_BYTES, CACHE_ZLIB_KEPT_BYTES),
            (CACHE_FALLBACKS, CACHE_ZLIB_FALLBACKS),
            (CACHE_CHECKED, CACHE_ZLIB_CHECKED),
            (CACHE_MISMATCHES, CACHE_ZLIB_MISMATCHES),
            (CACHE_FIRST_SIGHT, CACHE_ZLIB_FIRST_SIGHT),
            (CACHE_RAMP_SKIPPED, CACHE_ZLIB_RAMP_SKIPPED),
        ] {
            assert_eq!((cache_kind(i, false), cache_kind(i, true)), (i, z));
            assert_eq!(CACHE_NAMES[z], format!("zlib_{}", CACHE_NAMES[i]));
        }
        // Every counter is shown once with zlib-only caching.
        let mut all = CACHE_SHOWN_ZLIB;
        all.sort_unstable();
        assert_eq!(all, std::array::from_fn(|i| i));
        for shared in [CACHE_EVICTED_BYTES, CACHE_RESIDENT_BYTES, CACHE_LATE_WAITS, CACHE_LIST_CHANGED_HIT, CACHE_SEEN_KEYS] {
            assert_eq!(cache_kind(shared, true), shared);
        }
        let c = CacheCounters::new();
        assert!(!c.is_on() && !c.zlib_on());
        c.add(CACHE_HITS, 2);
        c.add(CACHE_HITS, 3);
        c.set(CACHE_RESIDENT_BYTES, 77);
        c.sub(CACHE_RESIDENT_BYTES, 7);
        // A level saturates at 0 rather than wrapping.
        c.set(CACHE_SEEN_KEYS, 5);
        c.sub(CACHE_SEEN_KEYS, 9);
        assert_eq!(c.get(CACHE_SEEN_KEYS), 0);
        c.add(CACHE_SEEN_KEYS, 2);
        assert_eq!(c.get(CACHE_SEEN_KEYS), 2);
        c.turn_on();
        c.turn_on_zlib();
        assert!(c.is_on() && c.zlib_on());
        assert_eq!(c.values()[CACHE_HITS], 5);
        assert_eq!(c.get(CACHE_RESIDENT_BYTES), 70);
    }

    #[test]
    fn content_hash_is_the_start_of_blake3() {
        // blake3 of nothing starts af1349b9f5f9a1a6.
        assert_eq!(content_hash(b""), u64::from_le_bytes([0xaf, 0x13, 0x49, 0xb9, 0xf5, 0xf9, 0xa1, 0xa6]));
        assert_ne!(content_hash(b"a"), content_hash(b"b"));
    }
}
