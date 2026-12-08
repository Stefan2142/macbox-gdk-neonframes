//! mac: the DirectStorage request log, `MACBOX_DIAG_DS_REQUESTS=<file>`
//! (off by default; needs no other switch): one text line per BCPack
//! request, appended by the DirectStorage workers, for an offline
//! simulation of a decoded-data cache.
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
//!   <report_us> <content> <hr> <hash_us>`: a finished BCPack request: its start and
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
//!   bytes of the decoded bytes), the result (hex HRESULT, 0 for
//!   success), and last, a field later v2 logs add (the reader takes lines
//!   with or without it): the time the content hash took (`-` with the
//!   hash off or a request that never got to it; the `ds.worker.hash`
//!   timer's time).
//!
//! Off: one relaxed load per BCPack request and per opened file, and one
//! relaxed store per present. On: a mutex and a buffered write per request
//! (no system call but when the 64 KiB buffer fills or a second has passed
//! since the last flush; the 5-second frame line flushes what a quiet
//! spell left). The content hash reads every decoded byte once more (on
//! the worker, outside `ds.worker.bcpack` and `bcpack_us`, inside the
//! request's total): for a run that checks the key, not one that times.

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
                *log = Some(Log::new(file, unix));
                tracing::info!(path, "MACBOX_DIAG_DS_REQUESTS: BCPack request log on");
            }
            Err(e) => tracing::warn!(path, error = %e, "MACBOX_DIAG_DS_REQUESTS: cannot open the file; no log"),
        }
    }
    STATE.store(if log.is_some() { 2 } else { 1 }, Relaxed);
    log.is_some()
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

/// A finished BCPack request (the module text has the fields).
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
}

struct Log<W: Write> {
    out: BufWriter<W>,
    start: Instant,
    flushed: Instant,
    /// The files whose `P` line this run has.
    seen: HashSet<u64>,
}

impl<W: Write> Log<W> {
    fn new(out: W, unix: u64) -> Log<W> {
        let mut out = BufWriter::with_capacity(64 << 10, out);
        let _ = writeln!(out, "# macbox ds-requests v2 start_unix={unix}");
        let _ = writeln!(
            out,
            "# P hash size mtime path | R start_us end_us frame pf0 pf1 worker F|M hash offset source intermediate \
             destination options bc A|P inplace total_us bcpack_us rebuild_us lane_wait_us lanes_us read_us inflate_us \
             pages_us physical_wait_us copy_us report_us content hr hash_us"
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
            "R {} {} {} {} {} {} {} {:016x} {} {} {} {} {:#x} {} {} {} {} {} {} {} {} {stages} {} {:x} {}",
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
            r.bc,
            if r.pages { 'P' } else { 'A' },
            r.inplace.map_or('-', |i| if i { '1' } else { '0' }),
            f(r.total_ns),
            f(r.bcpack_ns),
            f(r.rebuild_ns),
            f(r.lane_wait_ns),
            o(r.lanes_ns),
            r.content.map_or("-".to_string(), |h| format!("{h:016x}")),
            r.hr as u32,
            o(r.hash_ns)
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

/// Writes the line of a BCPack request that began at `started` and has
/// just finished. Call with the log [`on`].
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

/// BCPack requests finished and the bytes they decoded, since the last
/// [`window_text`] (counted by the workers with the timers on).
static BCPACK: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Counts a finished BCPack request of `bytes` decoded bytes.
#[inline]
pub fn count_bcpack(bytes: u64) {
    BCPACK[0].fetch_add(1, Relaxed);
    BCPACK[1].fetch_add(bytes, Relaxed);
}

/// The 5-second "metal diag timers" line's `ds=` field: the window's
/// BCPack requests and decoded bytes.
pub fn window_text() -> String {
    let [requests, bytes] = BCPACK.each_ref().map(|c| c.swap(0, Relaxed));
    format!("bcpack_requests={requests} bcpack_bytes={bytes}")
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
        let mut log = Log::new(Vec::new(), 1_765_000_000);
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
        };
        log.request([1_487_654, 1_500_000], [42, 41], &r);
        let bare = Request { pages: false, inplace: None, lanes_ns: None, stages_ns: None, content: None, hash_ns: None, ..r };
        log.request([1_500_100, 1_501_000], [42, 41], &Request { path_hash: 0, memory: true, hr: 0x8007_000D_u32 as i32, ..bare });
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
                 1000 0 700 20 600 45 0123456789abcdef 0 321"
            )
        );
        assert_eq!(
            lines[5],
            "R 1500100 1501000 42 40 41 3 M 0000000000000000 65536 1000 0 4096 0x20000e 7 A - 12345 10000 4500 250 - \
             - - - - - - - 8007000d -"
        );
        assert_eq!(lines.len(), 6);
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
    fn content_hash_is_the_start_of_blake3() {
        // blake3 of nothing starts af1349b9f5f9a1a6.
        assert_eq!(content_hash(b""), u64::from_le_bytes([0xaf, 0x13, 0x49, 0xb9, 0xf5, 0xf9, 0xa1, 0xa6]));
        assert_ne!(content_hash(b"a"), content_hash(b"b"));
    }
}
