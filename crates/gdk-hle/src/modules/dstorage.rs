//! The console's DirectStorage (`XCRDAPI.dll`): a factory that opens files
//! and creates request queues and status arrays the title polls. Its
//! interfaces have grown since 2020 (new interface ids, new slots); the
//! slots here are the ones a console title calls, read from its call
//! sites. Slots nobody has needed yet log their offset.
//!
//! Submitted requests of every queue run on one pool of workers, as the
//! console's hardware runs them: in parallel, started in queue order,
//! queues served by weighted round robin over their priorities (about 10x
//! per level, counted in bytes), with at most the staging buffer's worth of
//! compressed source in flight. Each request reads its source (a file or
//! memory), inflates zlib data and/or unpacks BCPack data, and writes the
//! destination (an address, or physical pages). Completion is what stays
//! in order: a status entry is written once every request enqueued before
//! it on its queue has finished, with the first failure (in queue order)
//! since the previous status entry, or success.
//!
//! mac: with `MACBOX_DSTORAGE_MEMCACHE=1` (off by default) a BCPack request
//! from a file whose decoded result is in memory ([`super::dscache`]) is
//! written from there, through the same destination path as a decode.
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::{c_char, c_void};
use std::os::windows::fs::FileExt;
use std::os::windows::io::FromRawHandle;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};

use gdk_formats::bcpack::{self, Tables};

use super::xasync::{E_INVALIDARG, E_NOINTERFACE, E_NOTIMPL, E_OUTOFMEMORY, E_PENDING};
use super::xgameruntime::{Guid, HRESULT, Methods, Object, S_OK, add_ref, missing, put, text};
use crate::{HleModule, hle_export};

/// The factory interface a console title asks for.
const FACTORY: Guid = Guid::new(
    0x6295_9d11,
    0xd45f,
    0x4884,
    [0xa0, 0xa3, 0xf7, 0x86, 0x2e, 0xa2, 0x43, 0xae],
);
/// `HRESULT_FROM_WIN32(ERROR_HANDLE_EOF)`: the source ends early.
const END_OF_FILE: HRESULT = 0x8007_0026_u32 as i32;
/// `HRESULT_FROM_WIN32(ERROR_INVALID_DATA)`: a bad compressed stream.
const INVALID_DATA: HRESULT = 0x8007_000D_u32 as i32;

type Out = *mut *mut c_void;

static FACTORY_OBJECT: Object = Object::new("dstorage factory", &FACTORY_VTABLE);

pub extern "system" fn DStorageGetFactory(iid: *const Guid, out: Out) -> HRESULT {
    // SAFETY: the title passes a GUID (null tolerated).
    match unsafe { iid.as_ref() } {
        Some(&iid) if iid == FACTORY => {
            put(out, std::ptr::from_ref(&FACTORY_OBJECT).cast_mut().cast())
        }
        iid => {
            tracing::warn!(iid = ?iid.map(Guid::to_string), "DStorageGetFactory: unknown interface");
            E_NOINTERFACE
        }
    }
}

/// One of our objects with state: the runtime's object header (method
/// table first), a reference count, then `T`.
#[repr(C)]
struct Instance<T> {
    base: Object,
    refs: AtomicU32,
    state: T,
}

impl<T> Instance<T> {
    fn create(base: Object, state: T) -> *mut c_void {
        Box::into_raw(Box::new(Instance {
            base,
            refs: AtomicU32::new(1),
            state,
        }))
        .cast()
    }
}

extern "system" fn add_ref_instance<T>(this: *const Instance<T>) -> u32 {
    // SAFETY: an instance we created and the title still holds.
    unsafe { &*this }.refs.fetch_add(1, Ordering::Relaxed) + 1
}

extern "system" fn release<T>(this: *mut Instance<T>) -> u32 {
    // SAFETY: as above.
    let left = unsafe { &*this }.refs.fetch_sub(1, Ordering::AcqRel) - 1;
    if left == 0 {
        // SAFETY: the last reference; created by `Instance::create`.
        drop(unsafe { Box::from_raw(this) });
    }
    left
}

fn iid_text(iid: *const Guid) -> String {
    // SAFETY: the title passes a GUID (null tolerated).
    unsafe { iid.as_ref() }.map_or_else(|| "null".into(), Guid::to_string)
}

/// `HRESULT_FROM_WIN32` of a host error.
fn from_win32(error: &std::io::Error) -> HRESULT {
    error
        .raw_os_error()
        .map_or(E_INVALIDARG, |e| (0x8007_0000 | (e as u32 & 0xffff)) as i32)
}

// The factory.

type Factory = *const Object;

/// Opens `path` for reading; the file object owns the handle.
extern "system" fn open_file(_: Factory, path: *const u16, iid: *const Guid, out: Out) -> HRESULT {
    const GENERIC_READ: u32 = 0x8000_0000;
    const FILE_SHARE_READ: u32 = 1;
    const OPEN_EXISTING: u32 = 3;
    if path.is_null() {
        return E_INVALIDARG;
    }
    // Goes through `files`, so paths on our virtual drives work too.
    let handle = super::files::CreateFileW(
        path,
        GENERIC_READ,
        FILE_SHARE_READ,
        std::ptr::null(),
        OPEN_EXISTING,
        0,
        std::ptr::null_mut(),
    );
    // SAFETY: the title passes a NUL-terminated path.
    let name = unsafe {
        let len = (0..).take_while(|&i| *path.add(i) != 0).count();
        String::from_utf16_lossy(std::slice::from_raw_parts(path, len))
    };
    if handle as isize == -1 {
        let error = std::io::Error::last_os_error();
        tracing::warn!(path = name, %error, "dstorage: opening a file failed");
        return from_win32(&error);
    }
    tracing::info!(path = name, iid = iid_text(iid), "dstorage: file opened");
    // SAFETY: a handle we just opened and nobody else owns.
    let file = unsafe { std::fs::File::from_raw_handle(handle) };
    // mac: the request log (`MACBOX_DIAG_DS_REQUESTS`) names the file once,
    // with its size and modification time as read here.
    let diag = if gdk_gpu::diag_ds::on() {
        let meta = file.metadata().ok();
        let mtime = meta.as_ref().and_then(|m| m.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok());
        gdk_gpu::diag_ds::file(&name, meta.as_ref().map(|m| m.len()), mtime.map(|d| d.as_secs()))
    } else {
        0
    };
    // mac: the in-memory cache of decoded results (`MACBOX_DSTORAGE_MEMCACHE`,
    // [`super::dscache`]): the file's size and time, read once, here.
    let cache = if super::dscache::on() { cache_file_id(&name, &file) } else { None };
    let file = Instance::create(Object::new("dstorage file", &FILE_VTABLE), File { file, path: name, diag, cache });
    put(out, file)
}

/// mac: the cache's identity of a file the title opened (its normalised
/// path, size and last write time), `None` if the host cannot say: its
/// requests are then never cached.
fn cache_file_id(name: &str, file: &std::fs::File) -> Option<super::dscache::FileId> {
    use std::os::windows::fs::MetadataExt;
    match file.metadata() {
        Ok(meta) => Some(super::dscache::FileId::new(name, meta.file_size(), meta.last_write_time())),
        Err(error) => {
            tracing::warn!(path = name, %error, "dstorage memcache: no size or time for a file; its requests are not cached");
            None
        }
    }
}

/// `(capacity, name, iid, out)`.
extern "system" fn create_status_array(
    _: Factory,
    capacity: u32,
    name: *const c_char,
    iid: *const Guid,
    out: Out,
) -> HRESULT {
    tracing::info!(
        capacity,
        name = text(name).unwrap_or_default(),
        iid = iid_text(iid),
        "dstorage: status array"
    );
    let entries = (0..capacity).map(|_| AtomicI32::new(S_OK)).collect();
    let array = Instance::create(
        Object::new("dstorage status array", &STATUS_VTABLE),
        StatusArray { entries },
    );
    put(out, array)
}

/// The queue's description: as in 2020 (source type, capacity, priority,
/// name), plus the queue's options, which a console title sets to 1.
/// The console SDK's header: bit 0 is "auto-submit disabled", so the queue
/// waits for the title's Submit instead of submitting itself half full
/// (honoured with [`options_on`]).
#[repr(C)]
struct QueueDesc {
    source_type: u64,
    capacity: u16,
    priority: i8,
    name: *const c_char,
    options: u64,
}

/// [`QueueDesc::options`]: the queue submits only at the title's Submit.
const AUTO_SUBMIT_DISABLED: u64 = 1;

/// mac: `MACBOX_DSTORAGE_OPTIONS=1` (off by default): a queue created
/// with auto-submit disabled is not submitted half full, only at the
/// title's Submit (and when it is full while the title waits to enqueue,
/// which it could not get out of otherwise). Without it every queue
/// submits itself half full, holding back its reads into physical pages,
/// whose page lists the title may not have written yet.
fn options_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("MACBOX_DSTORAGE_OPTIONS").is_some_and(|v| v == "1");
        if on {
            tracing::info!(
                "MACBOX_DSTORAGE_OPTIONS=1: DirectStorage queues created with auto-submit disabled wait for the title's Submit"
            );
        }
        on
    })
}

extern "system" fn create_queue(
    _: Factory,
    desc: *const QueueDesc,
    iid: *const Guid,
    out: Out,
) -> HRESULT {
    // SAFETY: the title passes its description (null tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    let name = text(desc.name).unwrap_or_default();
    tracing::info!(
        source = desc.source_type,
        capacity = desc.capacity,
        priority = desc.priority,
        name,
        options = desc.options,
        iid = iid_text(iid),
        "dstorage: queue"
    );
    let Some(scheduler) = scheduler() else {
        return E_OUTOFMEMORY;
    };
    let mut lanes = scheduler.lock();
    let id = lanes.next_id;
    lanes.next_id += 1;
    let mut lane = Lane::new(desc.priority, desc.capacity);
    lane.auto_submit = auto_submits(options_on(), desc.options);
    lanes.lanes.insert(id, lane);
    drop(lanes);
    put(
        out,
        Instance::create(Object::new("dstorage queue", &QUEUE_VTABLE), Queue { id }),
    )
}

/// a console title asks for 32 MiB and stops if this fails.
extern "system" fn set_staging_buffer_size(_: Factory, size: u32) -> HRESULT {
    tracing::info!(size, "dstorage: staging buffer size");
    if let Some(scheduler) = scheduler() {
        scheduler.lock().staging = u64::from(size);
    }
    S_OK
}

static FACTORY_VTABLE: Methods<16> = Methods([
    missing::<0> as *const (),
    add_ref as *const (),
    add_ref as *const (),
    missing::<3> as *const (),            // 0x18 (2020: queue creation)
    open_file as *const (),               // 0x20
    create_status_array as *const (),     // 0x28
    missing::<6> as *const (),            // 0x30 (2020: CPU affinity)
    missing::<7> as *const (),            // 0x38 (2020: debug flags)
    set_staging_buffer_size as *const (), // 0x40
    missing::<9> as *const (),
    create_queue as *const (), // 0x50
    missing::<11> as *const (),
    missing::<12> as *const (),
    missing::<13> as *const (),
    missing::<14> as *const (),
    missing::<15> as *const (),
]);

// Files.

struct File {
    file: std::fs::File,
    /// As the title named it (diagnostics).
    path: String,
    /// mac: the path's hash for the request log (0 with the log off).
    diag: u64,
    /// mac: the file as the in-memory cache of decoded results knows it
    /// (`None` with the cache off, or without a size and time).
    cache: Option<super::dscache::FileId>,
}

static FILE_VTABLE: Methods<8> = Methods([
    missing::<0> as *const (),
    add_ref_instance::<File> as *const (),
    release::<File> as *const (),
    missing::<3> as *const (),
    missing::<4> as *const (),
    missing::<5> as *const (),
    missing::<6> as *const (),
    missing::<7> as *const (),
]);

// Status arrays.

struct StatusArray {
    entries: Box<[AtomicI32]>,
}

type Array = *mut Instance<StatusArray>;

/// The result of the requests before entry `index`: pending, the first
/// failure, or success.
extern "system" fn status_result(this: Array, index: u32) -> HRESULT {
    // SAFETY: an array we created and the title still holds.
    let entries = &unsafe { &*this }.state.entries;
    entries
        .get(index as usize)
        .map_or(E_INVALIDARG, |e| e.load(Ordering::Acquire))
}

/// a console title polls this (entry 0, a `Sleep(1)` loop) and never
/// reads the result itself.
extern "system" fn is_complete(this: Array, index: u32) -> bool {
    status_result(this, index) != E_PENDING
}

static STATUS_VTABLE: Methods<5> = Methods([
    missing::<0> as *const (),
    add_ref_instance::<StatusArray> as *const (),
    release::<StatusArray> as *const (),
    is_complete as *const (),   // 0x18
    status_result as *const (), // 0x20
]);

// Queues.

/// A queue object: its lane in the scheduler.
struct Queue {
    id: u64,
}

impl Drop for Queue {
    fn drop(&mut self) {
        close_lane(self.id);
    }
}

type QueueRef = *const Instance<Queue>;

/// Every queue's requests, run by a pool of workers.
struct Scheduler {
    lanes: Mutex<Lanes>,
    /// Requests to start, or staging space freed.
    work: Condvar,
    /// A request finished (for full queues and `close`).
    finished: Condvar,
}

/// Priority weights per class (low, normal, high and real-time), as the
/// console's: about 10x per level, counted against request sizes.
const COST: [u64; 3] = [100, 10, 1];
/// The console's default staging buffer.
const STAGING: u64 = 32 << 20;

struct Lanes {
    lanes: HashMap<u64, Lane>,
    next_id: u64,
    /// Submission order over all queues.
    next_seq: u64,
    /// Bytes of staging held by running requests, and the limit.
    staged: u64,
    staging: u64,
    /// Workers waiting for work, and threads waiting for a read to finish
    /// (a full queue, a closing one): who a wake has to reach.
    idle: usize,
    finish_waiters: usize,
    /// Weighted round robin: each class's virtual time (bytes × cost), and
    /// the time of the last start; within a class, the lane clock of the
    /// last start.
    clock: [u64; 3],
    now: u64,
    lane_now: [u64; 3],
    /// Since the last debug summary: requests, bytes written, time spent
    /// running them.
    done: (u64, u64, std::time::Duration),
    refused: u64,
    /// BCPack bytes written and time spent on them.
    bcpack: (u64, std::time::Duration, u64),
    /// Requests into physical pages.
    pages: u64,
    since: Option<std::time::Instant>,
    /// mac: commands keep the sequence numbers of their enqueue order while
    /// held ([`order_on`], `MACBOX_DSTORAGE_ORDER=1`; macOS Metal port
    /// f28024f6).
    ordered: bool,
    /// mac: Submits that released held commands after reads queued behind
    /// them were numbered, and the reads and status entries they released
    /// (with [`Lanes::ordered`] these keep their place, else they go
    /// behind the later reads).
    overtaken: [u64; 3],
}

/// mac: whether DirectStorage commands keep the sequence numbers of their
/// enqueue order while a queue that submitted itself holds them (from
/// macOS Metal port f28024f6, their issue): only with
/// `MACBOX_DSTORAGE_ORDER=1`. Without it a held read into physical pages,
/// and a status entry behind it, are numbered only at the title's Submit:
/// after plain reads queued later, so held reads start after those, and a
/// status entry waits for later reads and can report their failure.
fn order_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("MACBOX_DSTORAGE_ORDER").is_some_and(|v| v != "0");
        if on {
            tracing::info!(
                "MACBOX_DSTORAGE_ORDER=1: held DirectStorage reads and status entries keep their enqueue order"
            );
        }
        on
    })
}

/// Whether a queue created with `options` submits itself half full;
/// `honoured`: [`options_on`].
fn auto_submits(honoured: bool, options: u64) -> bool {
    !(honoured && options & AUTO_SUBMIT_DISABLED != 0)
}

/// A queue's requests in the scheduler.
struct Lane {
    class: usize,
    capacity: usize,
    /// Bytes started, for round robin among the lanes of a class.
    clock: u64,
    /// Enqueued, not yet submitted.
    unsubmitted: Vec<Command>,
    /// Left out when the queue submitted itself, until the title's Submit:
    /// reads into physical pages and the status entries behind them, with
    /// the sequence numbers of their enqueue order when
    /// [`Lanes::ordered`] (else `None`: numbered at the Submit).
    held: Vec<(Option<u64>, Command)>,
    /// mac: a read was numbered while this lane held a read (queued later
    /// than it), since the last Submit that released the held ones.
    overtaken: bool,
    /// Submitted, by sequence number: reads not started, status entries
    /// not written, reads running, and failures not yet reported.
    reads: BTreeMap<u64, Request>,
    statuses: BTreeMap<u64, Status>,
    running: BTreeSet<u64>,
    failures: BTreeMap<u64, HRESULT>,
    closed: bool,
    /// Whether the queue submits itself half full (unless the title
    /// disabled that, [`options_on`]).
    auto_submit: bool,
    /// mac: finished requests waiting for the status entry after them
    /// (slow ones, or all while tracing): their report waits for it.
    done: BTreeMap<u64, Done>,
}

// SAFETY: requests point into title memory and our own objects, which stay
// valid until the title has seen them complete; status arrays count their
// references atomically.
unsafe impl Send for Lane {}

/// A read a worker runs.
struct Job {
    lane: u64,
    seq: u64,
    request: Request,
    staging: u64,
}

// SAFETY: as for `Lane`.
unsafe impl Send for Job {}

/// The scheduler, with its workers started on first use; `None` if not
/// even one worker could start.
fn scheduler() -> Option<&'static Scheduler> {
    static SCHEDULER: OnceLock<Option<Scheduler>> = OnceLock::new();
    static STARTED: std::sync::Once = std::sync::Once::new();
    let scheduler = SCHEDULER
        .get_or_init(|| {
            Some(Scheduler {
                lanes: Mutex::new(Lanes {
                    lanes: HashMap::new(),
                    next_id: 0,
                    next_seq: 0,
                    staged: 0,
                    staging: STAGING,
                    idle: 0,
                    finish_waiters: 0,
                    clock: [0; 3],
                    now: 0,
                    lane_now: [0; 3],
                    done: Default::default(),
                    refused: 0,
                    bcpack: Default::default(),
                    pages: 0,
                    since: None,
                    ordered: order_on(),
                    overtaken: [0; 3],
                }),
                work: Condvar::new(),
                finished: Condvar::new(),
            })
        })
        .as_ref()?;
    STARTED.call_once(|| {
        // `MACBOX_DSTORAGE_WORKERS`: more reads in flight for storage
        // with a long wait per read (a network share), else one per core.
        let workers = std::env::var("MACBOX_DSTORAGE_WORKERS")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|&n| (1..=256).contains(&n))
            .unwrap_or_else(|| std::thread::available_parallelism().map_or(4, |n| n.get()));
        let started = (0..workers)
            .filter(|&i| {
                std::thread::Builder::new()
                    .name(format!("dstorage {i}"))
                    .spawn(move || work(scheduler, i as u32))
                    .is_ok()
            })
            .count();
        tracing::info!(workers = started, "dstorage: workers");
    });
    Some(scheduler)
}

impl Scheduler {
    fn lock(&self) -> MutexGuard<'_, Lanes> {
        gdk_gpu::diag_time::lock(&self.lanes, gdk_gpu::diag_time::Slot::LockDsLanes)
    }

    /// Wakes up to `reads` idle workers, one per read that can start.
    fn wake(&self, lanes: &Lanes, reads: usize) {
        for _ in 0..reads.min(lanes.idle) {
            self.work.notify_one();
        }
    }

    /// Waits for a read to finish (or a queue to close).
    fn wait_finished<'a>(&self, mut lanes: MutexGuard<'a, Lanes>) -> MutexGuard<'a, Lanes> {
        lanes.finish_waiters += 1;
        let mut lanes = self
            .finished
            .wait(lanes)
            .unwrap_or_else(|e| e.into_inner());
        lanes.finish_waiters -= 1;
        lanes
    }
}

/// A worker: runs the next read of the most deserving queue. `worker` is
/// its number (diagnostics).
fn work(scheduler: &'static Scheduler, worker: u32) {
    let mut lanes = scheduler.lock();
    loop {
        let Some(job) = lanes.start() else {
            lanes.idle += 1;
            lanes = scheduler
                .work
                .wait(lanes)
                .unwrap_or_else(|e| e.into_inner());
            lanes.idle -= 1;
            continue;
        };
        // More reads wait: wake one idle worker more, which does the same in
        // turn rather than waking every worker on every submit and finish.
        if lanes.idle > 0 && lanes.lanes.values().any(|l| !l.reads.is_empty()) {
            scheduler.work.notify_one();
        }
        drop(lanes);
        let started = std::time::Instant::now();
        // mac: the request's split (timers on): `ds.worker*` on this thread.
        let timed = gdk_gpu::diag_time::on();
        // mac: `MACBOX_DIAG_DS_REQUESTS`: a BCPack request's line.
        let is_bcpack = job.request.options & BCPACK != 0;
        let logged = is_bcpack && gdk_gpu::diag_ds::on();
        // mac: `MACBOX_DIAG_DS_ALL=1`: every other request's line too (off:
        // one relaxed load per request that is not BCPack).
        let logged = logged || (!is_bcpack && gdk_gpu::diag_ds::all_on());
        if timed {
            gdk_gpu::diag_time::ds_request_begin();
        }
        if timed || logged {
            BCPACK_TIMING.with(|t| t.set(None));
        }
        let presented = if logged {
            DS_WRITTEN.with(|w| w.set((None, None)));
            DS_HASH_NS.with(|h| h.set(None));
            CACHE_OUTCOME.with(|c| c.set(None));
            gdk_gpu::diag_ds::present_frame()
        } else {
            0
        };
        if logged {
            // mac: the line's `list` field, and its `cache` field of a
            // request that is not BCPack with the cache on: never looked up
            // (`execute` sets its own for a zlib-only one it looks up, with
            // `MACBOX_DSTORAGE_MEMCACHE_ZLIB=1`).
            LIST_CHANGED.with(|l| l.set(None));
            if !is_bcpack && super::dscache::on() {
                CACHE_OUTCOME.with(|c| c.set(Some(b'N')));
            }
        }
        let result = execute(&job.request);
        if logged {
            log_request(&job.request, worker, started, presented, timed, result);
        }
        if timed && is_bcpack {
            gdk_gpu::diag_ds::count_bcpack(u64::from(job.request.destination_size));
        }
        // mac: the 5-second line's zlib-only and plain requests (two relaxed
        // adds; a plain one copies its source's bytes).
        if timed && !is_bcpack {
            let zlib = job.request.options & ZLIB != 0;
            let bytes = if zlib { job.request.destination_size } else { job.request.source_size };
            gdk_gpu::diag_ds::count_other(zlib, u64::from(bytes));
        }
        let done = timed.then(|| Done::new(&job));
        lanes = scheduler.lock();
        if let Some(done) = done
            && (done.slow() || gdk_gpu::diag_trace::on())
            && let Some(lane) = lanes.lanes.get_mut(&job.lane)
        {
            // Many waiting (no status entry comes): reported without one.
            if lane.done.len() >= 256
                && let Some((_, oldest)) = lane.done.pop_first()
            {
                oldest.report(None);
            }
            lane.done.insert(job.seq, done);
        }
        lanes.finish(&job, result);
        lanes.count(&job, started);
        // Any staging freed by this read is picked up immediately by this
        // worker on the next loop iteration (which then wakes another idle
        // worker if more reads wait).
        if lanes.finish_waiters > 0 {
            scheduler.finished.notify_all();
        }
    }
}

impl Lanes {
    /// Counts a finished request; every 5 s a debug line sums them up.
    fn count(&mut self, job: &Job, started: std::time::Instant) {
        if super::read_stats::on() {
            super::read_stats::add(source_name(&job.request), u64::from(job.request.source_size));
        }
        let (requests, bytes, busy) = &mut self.done;
        *requests += 1;
        *bytes += u64::from(job.request.destination_size);
        *busy += started.elapsed();
        if job.request.options & BCPACK != 0 {
            self.bcpack.0 += u64::from(job.request.destination_size);
            self.bcpack.1 += started.elapsed();
            self.bcpack.2 += 1;
        }
        if job.request.options & PAGE_DESTINATION != 0 {
            self.pages += 1;
        }
        let since = *self.since.get_or_insert(started);
        let elapsed = since.elapsed();
        if elapsed.as_secs() >= 5 {
            let waiting: usize = self.lanes.values().map(|l| l.reads.len()).sum();
            let reading = READING.swap(0, Ordering::Relaxed) as f64 / 1e9;
            tracing::debug!(
                requests = *requests,
                mb_per_s = format_args!("{:.1}", *bytes as f64 / elapsed.as_secs_f64() / 1e6),
                busy_workers = format_args!("{:.2}", busy.as_secs_f64() / elapsed.as_secs_f64()),
                reading_workers = format_args!("{:.2}", reading / elapsed.as_secs_f64()),
                staging_waits = std::mem::take(&mut self.refused),
                bcpack_mb = self.bcpack.0 / 1_000_000,
                bcpack_requests = self.bcpack.2,
                bcpack_bytes = self.bcpack.0,
                bcpack_workers = format_args!("{:.2}", self.bcpack.1.as_secs_f64() / elapsed.as_secs_f64()),
                page_destinations = std::mem::take(&mut self.pages),
                waiting,
                "dstorage: last {:.1} s",
                elapsed.as_secs_f64()
            );
            self.done = Default::default();
            self.bcpack = Default::default();
            self.since = None;
        }
    }

    /// Starts the next read of the class with the least virtual time, from
    /// its lane that has started the fewest bytes, if the staging buffer
    /// has room for it (or nothing else holds any). When it has not, the
    /// most deserving read that needs no staging (raw, or from memory) goes
    /// ahead of it rather than the worker sleeping: those never take room
    /// the waiting read needs, so it still starts as soon as it fits.
    fn start(&mut self) -> Option<Job> {
        let busy = || self.lanes.iter().filter(|(_, l)| !l.reads.is_empty());
        let (_, class) = busy().map(|(_, l)| (self.clock[l.class], l.class)).min()?;
        let (_, _, id) = busy()
            .filter(|(_, l)| l.class == class)
            .filter_map(|(&id, l)| Some((l.clock, *l.reads.keys().next()?, id)))
            .min()?;
        let (&seq, &request) = self.lanes.get(&id)?.reads.first_key_value()?;
        let staging = staging_bytes(&request);
        if self.staged > 0 && self.staged + staging > self.staging {
            self.refused += 1;
            let (id, seq) = self.unstaged()?;
            return self.begin(id, seq, 0);
        }
        self.begin(id, seq, staging)
    }

    /// The most deserving read that needs no staging: by class time, lane
    /// clock and sequence number, among the first [`UNSTAGED_SCAN`] reads
    /// of each lane.
    fn unstaged(&self) -> Option<(u64, u64)> {
        self.lanes
            .iter()
            .filter_map(|(&id, l)| {
                let (&seq, _) = l
                    .reads
                    .iter()
                    .take(UNSTAGED_SCAN)
                    .find(|(_, r)| staging_bytes(r) == 0)?;
                Some(((self.clock[l.class], l.clock, seq), id, seq))
            })
            .min()
            .map(|(_, id, seq)| (id, seq))
    }

    /// Starts read `seq` of lane `id`, holding `staging` bytes of staging.
    fn begin(&mut self, id: u64, seq: u64, staging: u64) -> Option<Job> {
        let lane = self.lanes.get_mut(&id)?;
        let request = lane.reads.remove(&seq)?;
        let class = lane.class;
        lane.running.insert(seq);
        self.staged += staging;
        let size = u64::from(request.destination_size.max(request.source_size)).max(1);
        self.now = self.clock[class];
        self.clock[class] += size * COST[class];
        self.lane_now[class] = lane.clock;
        lane.clock += size;
        Some(Job {
            lane: id,
            seq,
            request,
            staging,
        })
    }

    fn finish(&mut self, job: &Job, result: Result<(), HRESULT>) {
        self.staged -= job.staging;
        if let Some(lane) = self.lanes.get_mut(&job.lane) {
            lane.running.remove(&job.seq);
            if let Err(hr) = result {
                lane.failures.insert(job.seq, hr);
            }
            lane.flush();
        }
    }

    /// Moves a queue's enqueued commands to the workers (the title's
    /// Submit). Returns the reads moved.
    fn submit(&mut self, id: u64) -> usize {
        self.submit_as(id, true)
    }

    /// As [`Lanes::submit`]; `explicit` false when a half-full queue submits
    /// itself, which leaves reads into physical pages for the title's
    /// Submit: their page lists point into the title's page table, which
    /// a console title fills for the batch in its own submit path, right
    /// before Submit (`sub_1400e88f0`), so until then they name no page or a
    /// page that now holds something else. A status entry behind a held
    /// read waits with it. Returns the reads moved.
    fn submit_as(&mut self, id: u64, explicit: bool) -> usize {
        let Some(class) = self.lanes.get(&id).map(|l| l.class) else {
            return 0;
        };
        // A class that had nothing waiting starts from now, not from the
        // credit it left behind.
        if !self
            .lanes
            .values()
            .any(|l| l.class == class && !l.reads.is_empty())
        {
            self.clock[class] = self.clock[class].max(self.now);
        }
        let Some(lane) = self.lanes.get_mut(&id) else {
            return 0;
        };
        if lane.reads.is_empty() {
            lane.clock = lane.clock.max(self.lane_now[class]);
        }
        let before = lane.reads.len();
        // mac: with `ordered` (macOS Metal port f28024f6), commands are
        // numbered in enqueue order as they leave `unsubmitted`, held ones
        // too; without it, held ones get theirs at the Submit, after reads
        // queued later.
        let ordered = self.ordered;
        let mut commands: Vec<(Option<u64>, Command)> = Vec::new();
        if explicit {
            if std::mem::take(&mut lane.overtaken) && !lane.held.is_empty() {
                let reads = lane.held.iter().filter(|(_, c)| matches!(c, Command::Read(_))).count();
                let [submits, overtaken, statuses] = &mut self.overtaken;
                *submits += 1;
                *overtaken += reads as u64;
                *statuses += (lane.held.len() - reads) as u64;
            }
            commands = std::mem::take(&mut lane.held);
        }
        for command in std::mem::take(&mut lane.unsubmitted) {
            let seq = ordered.then(|| {
                self.next_seq += 1;
                self.next_seq - 1
            });
            commands.push((seq, command));
        }
        for (seq, command) in commands {
            let hold = !explicit
                && match &command {
                    Command::Read(r) => r.options & PAGE_DESTINATION != 0,
                    Command::Status(_) if ordered => lane
                        .held
                        .iter()
                        .any(|(s, c)| *s < seq && matches!(c, Command::Read(_))),
                    Command::Status(_) => !lane.held.is_empty(),
                };
            if hold {
                lane.held.push((seq, command));
                continue;
            }
            let seq = seq.unwrap_or_else(|| {
                self.next_seq += 1;
                self.next_seq - 1
            });
            match command {
                Command::Read(request) => {
                    if lane.held.iter().any(|(_, c)| matches!(c, Command::Read(_))) {
                        lane.overtaken = true;
                    }
                    lane.reads.insert(seq, request);
                }
                Command::Status(status) => {
                    lane.statuses.insert(seq, status);
                }
            }
        }
        lane.flush();
        lane.reads.len() - before
    }
}

impl Lane {
    fn new(priority: i8, capacity: u16) -> Lane {
        Lane {
            class: priority.clamp(-1, 1).wrapping_add(1) as usize,
            capacity: usize::from(capacity),
            clock: 0,
            unsubmitted: Vec::new(),
            held: Vec::new(),
            overtaken: false,
            reads: BTreeMap::new(),
            statuses: BTreeMap::new(),
            running: BTreeSet::new(),
            failures: BTreeMap::new(),
            closed: false,
            auto_submit: true,
            done: BTreeMap::new(),
        }
    }

    /// Requests and status entries held, submitted or not.
    fn entries(&self) -> usize {
        self.unsubmitted.len()
            + self.held.len()
            + self.reads.len()
            + self.statuses.len()
            + self.running.len()
    }

    /// Writes the status entries whose earlier reads have all finished.
    fn flush(&mut self) {
        while let Some((&seq, _)) = self.statuses.first_key_value() {
            // mac: held reads numbered before the entry (only with
            // `Lanes::ordered`; else held reads have no number yet, and the
            // entries behind them are held too).
            let held_read = self
                .held
                .iter()
                .find_map(|(s, c)| s.filter(|_| matches!(c, Command::Read(_))));
            let waiting = self.reads.keys().next().copied();
            if held_read
                .into_iter()
                .chain(waiting)
                .chain(self.running.first().copied())
                .any(|s| s < seq)
            {
                return;
            }
            let Some((_, status)) = self.statuses.pop_first() else {
                return;
            };
            let later = self.failures.split_off(&seq);
            let first = std::mem::replace(&mut self.failures, later)
                .into_values()
                .next();
            gdk_gpu::diag_time::since(gdk_gpu::diag_time::Slot::TitleWaitDs, status.since);
            // mac: the requests before this entry: their ordering wait ends.
            if !self.done.is_empty() {
                let later = self.done.split_off(&seq);
                let now = gdk_gpu::diag_time::now();
                for done in std::mem::replace(&mut self.done, later).into_values() {
                    done.report(Some(now.saturating_sub(done.end)));
                }
            }
            status
                .entry()
                .store(first.unwrap_or(S_OK), Ordering::Release);
        }
    }
}

/// Reads of a lane looked through for one that needs no staging.
const UNSTAGED_SCAN: usize = 256;

/// Staging bytes a request holds while it runs: what it buffers between
/// the file and the destination. Raw reads go straight to their
/// destination, memory sources need none (as on the console).
fn staging_bytes(request: &Request) -> u64 {
    let buffered = request.options & (ZLIB | BCPACK | PAGE_DESTINATION) != 0;
    if buffered && request.options & MEMORY_SOURCE == 0 {
        u64::from(request.source_size)
    } else {
        0
    }
}

/// Ends a queue: what was not started is dropped, and this waits for the
/// reads already running (they write title memory).
fn close_lane(id: u64) {
    let _t = gdk_gpu::diag_time::scope(gdk_gpu::diag_time::Slot::DsClose);
    let Some(scheduler) = scheduler() else {
        return;
    };
    let mut lanes = scheduler.lock();
    let Some(lane) = lanes.lanes.get_mut(&id) else {
        return;
    };
    lane.closed = true;
    lane.unsubmitted.clear();
    lane.held.clear();
    lane.reads.clear();
    lane.statuses.clear(); // releases their arrays
    while lanes.lanes.get(&id).is_some_and(|l| !l.running.is_empty()) {
        lanes = scheduler.wait_finished(lanes);
    }
    lanes.lanes.remove(&id);
    scheduler.finished.notify_all();
}

/// A read request as the title builds it, 0x48 bytes.
#[repr(C)]
#[derive(Clone, Copy)]
struct Request {
    options: u64,
    /// An address, or with `PAGE_DESTINATION` an array of 64 KiB page
    /// numbers.
    destination: *mut c_void,
    /// With `PAGE_DESTINATION`, the low 16 bits are where in the first page
    /// the destination starts.
    page_offset: u64,
    destination_size: u32,
    /// Our file object, or with `MEMORY_SOURCE` an address.
    source: *const c_void,
    offset: u64,
    source_size: u32,
    /// Compressed size between two decompression stages; unused here.
    intermediate_size: u32,
    /// Matched by cancellation; a console title leaves it 0.
    tag: u64,
    name: *const c_char,
}

// Request options.
/// Inflate zlib (RFC 1950) data.
const ZLIB: u64 = 1;
/// Bits 1-4: decode BCPack data of this BC format number (0: none).
const BCPACK: u64 = 0xf << 1;
const PAGE_DESTINATION: u64 = 1 << 21;
const MEMORY_SOURCE: u64 = 1 << 22;
// Bits 5-20 select a further transform, bit 23 a source in physical pages;
// a console title's packages need neither, so requests with them fail.

const PAGE: usize = 64 * 1024;

enum Command {
    Read(Request),
    Status(Status),
}

/// A status entry to write, holding a reference on its array.
struct Status {
    array: Array,
    index: u32,
    /// mac: the diag timers' clock at EnqueueStatus (`gdk_gpu::diag_time::now`).
    since: u64,
}

impl Drop for Status {
    fn drop(&mut self) {
        release(self.array);
    }
}

impl Status {
    fn entry(&self) -> &AtomicI32 {
        // SAFETY: we hold a reference; the index was checked when enqueued.
        &unsafe { &*self.array }.state.entries[self.index as usize]
    }
}

extern "system" fn enqueue_request(this: QueueRef, request: *const Request) {
    // SAFETY: the title passes its request (null tolerated).
    let Some(&request) = (unsafe { request.as_ref() }) else {
        return;
    };
    queue(this, Command::Read(request));
}

extern "system" fn enqueue_status(this: QueueRef, array: Array, index: u32) {
    // SAFETY: the title passes an array we created (null tolerated).
    let Some(entries) = (unsafe { array.as_ref() }).map(|a| &a.state.entries) else {
        return;
    };
    let Some(entry) = entries.get(index as usize) else {
        tracing::warn!(index, "dstorage: status entry out of range");
        return;
    };
    entry.store(E_PENDING, Ordering::Release);
    add_ref_instance(array);
    queue(this, Command::Status(Status { array, index, since: gdk_gpu::diag_time::now() }));
}

/// Adds a command to the queue; blocks while the queue is full, and
/// submits on its own once half of it is enqueued, as the console does.
fn queue(this: QueueRef, command: Command) {
    let _t = gdk_gpu::diag_time::scope(gdk_gpu::diag_time::Slot::DsEnqueue);
    // SAFETY: a queue we created and the title still holds.
    let id = unsafe { &*this }.state.id;
    let Some(scheduler) = scheduler() else {
        return;
    };
    let mut lanes = scheduler.lock();
    loop {
        let Some(lane) = lanes.lanes.get(&id).filter(|l| !l.closed) else {
            return; // closed: dropped (a status releases its array)
        };
        // One slot stays free, as the console's count of empty slots says.
        if lane.entries() + 1 < lane.capacity.max(2) {
            break;
        }
        // Full with reads held for a Submit the title cannot make while it
        // waits here: they go now, page lists as they are.
        if !lane.held.is_empty() {
            static WARNED: AtomicBool = AtomicBool::new(false);
            if !WARNED.swap(true, Ordering::Relaxed) {
                tracing::warn!("dstorage: a full queue's reads into physical pages start before the title's Submit");
            }
            let reads = lanes.submit(id);
            scheduler.wake(&lanes, reads);
        } else if !lane.auto_submit && !lane.unsubmitted.is_empty() {
            // mac: full of requests that wait for a Submit the title cannot
            // make while it waits here (`MACBOX_DSTORAGE_OPTIONS`).
            static WARNED: AtomicBool = AtomicBool::new(false);
            if !WARNED.swap(true, Ordering::Relaxed) {
                tracing::warn!("dstorage: a full queue with auto-submit disabled submitted before the title's Submit");
            }
            let reads = lanes.submit(id);
            scheduler.wake(&lanes, reads);
        }
        let t = gdk_gpu::diag_time::now();
        lanes = scheduler.wait_finished(lanes);
        gdk_gpu::diag_time::since(gdk_gpu::diag_time::Slot::DsEnqueueFullWait, t);
    }
    let Some(lane) = lanes.lanes.get_mut(&id) else {
        return;
    };
    lane.unsubmitted.push(command);
    if lane.auto_submit && lane.unsubmitted.len() >= (lane.capacity / 2).max(1) {
        let capacity = lane.capacity;
        let reads = lanes.submit_as(id, false);
        scheduler.wake(&lanes, reads);
        let held = lanes.lanes.get(&id).map_or(0, |l| l.held.len());
        let n = AUTO_SUBMITS.fetch_add(1, Ordering::Relaxed) + 1;
        if n.is_power_of_two() {
            tracing::info!(
                n,
                capacity,
                held,
                "dstorage: a queue half full submitted itself; reads into physical pages wait for the title's Submit"
            );
        }
    }
}

extern "system" fn submit(this: QueueRef) {
    let _t = gdk_gpu::diag_time::scope(gdk_gpu::diag_time::Slot::DsSubmit);
    // SAFETY: as above.
    let id = unsafe { &*this }.state.id;
    let Some(scheduler) = scheduler() else {
        return;
    };
    let mut lanes = scheduler.lock();
    let pending = lanes.lanes.get(&id).map_or(0, |l| l.unsubmitted.len() + l.held.len());
    tracing::debug!(commands = pending, "dstorage: submit");
    let before = lanes.overtaken[0];
    let reads = lanes.submit(id);
    scheduler.wake(&lanes, reads);
    let [submits, reads, statuses] = lanes.overtaken;
    if submits != before && submits.is_power_of_two() {
        let order = if lanes.ordered { "1" } else { "off" };
        let place = if lanes.ordered { "they keep their enqueue order" } else { "they go behind the later reads" };
        tracing::info!(
            "dstorage: {submits} Submits released held commands after later reads: reads reordered {reads}, \
             statuses matched {statuses} (MACBOX_DSTORAGE_ORDER={order}: {place})"
        );
    }
}

/// Ends the queue whatever its reference count: what was not started never
/// completes, and this returns once the reads already running have
/// finished. a console title calls this, not `Release`.
extern "system" fn close(this: QueueRef) {
    // SAFETY: as above.
    close_lane(unsafe { &*this }.state.id);
}

thread_local! {
    /// mac: the last BCPack decode's timing on this worker (timers on, or
    /// the request log).
    static BCPACK_TIMING: std::cell::Cell<Option<bcpack::Timing>> = const { std::cell::Cell::new(None) };
    /// mac: the last BCPack decode's time on this worker (ns; the request log).
    static BCPACK_NS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// mac: this worker's request (the request log): whether it decoded
    /// into the destination itself, and its content hash
    /// (`MACBOX_DIAG_DS_HASH`).
    static DS_WRITTEN: std::cell::Cell<(Option<bool>, Option<u64>)> = const { std::cell::Cell::new((None, None)) };
    /// mac: what this worker's request spent on its content hash (ns; the
    /// request log's `hash_us`), `None` when it hashed nothing.
    static DS_HASH_NS: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
    /// mac: what the in-memory cache did with this worker's request (the
    /// request log's `cache` field: `H`, `M`, `S`, `R`, `F`, `C`, `N`; `None`: off),
    /// a BCPack one's, or a zlib-only one's with `MACBOX_DSTORAGE_MEMCACHE_ZLIB=1`.
    static CACHE_OUTCOME: std::cell::Cell<Option<u8>> = const { std::cell::Cell::new(None) };
    /// mac: a cached result being written ([`deliver_cached`]): a page
    /// write that fails then says so, and the request is decoded instead.
    static DELIVERING_CACHED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// mac: how often [`into_destination`] read a late page list again
    /// before writing it (set only then; [`deliver_cached`] clears it).
    static LATE_REREADS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

thread_local! {
    /// mac: the page list this worker's request last read to write through
    /// ([`used_list`]; kept only with the check on, [`list_check_on`]).
    static LIST_USED: std::cell::RefCell<Vec<usize>> = const { std::cell::RefCell::new(Vec::new()) };
    /// mac: [`check_list`]'s verdict on this worker's request (the request
    /// log's `list` field): the entries that differ; `None`: not compared.
    static LIST_CHANGED: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
}

/// mac: whether a page-list request's list is read again after its write
/// ([`check_list`]): with the in-memory cache on (`MACBOX_DSTORAGE_MEMCACHE=1`:
/// a hit reads the list much earlier than a decode does), or with the
/// request log on (`MACBOX_DIAG_DS_REQUESTS`: the decode side's rate without
/// the cache). Both off by default; two relaxed loads.
#[inline]
fn list_check_on() -> bool {
    super::dscache::on() || gdk_gpu::diag_ds::on()
}

/// mac: `list`, as [`into_destination`] just read it to write through: kept
/// (a copy into this thread's buffer) for [`check_list`], with the check on.
fn used_list(list: Vec<usize>) -> Vec<usize> {
    if list_check_on() {
        let _t = gdk_gpu::diag_time::scope(gdk_gpu::diag_time::Slot::DsWorkerListCheck);
        LIST_USED.with(|u| {
            let mut used = u.borrow_mut();
            used.clear();
            used.extend_from_slice(&list);
        });
    }
    list
}

/// mac: how two readings of a page list differ: the entries that differ and
/// the first one's index; `None`: the same.
fn list_difference(used: &[usize], now: &[usize]) -> Option<(u32, usize)> {
    let first = used.iter().zip(now).position(|(a, b)| a != b)?;
    Some((used[first..].iter().zip(&now[first..]).filter(|(a, b)| a != b).count() as u32, first))
}

/// mac: detection only, nothing is rewritten. A page-list request's
/// destination has been written (`hit`: from the in-memory cache, else by a
/// decode, an inflate or a plain copy): reads the title's page list again
/// (as [`page_list`] does) and compares it with the list written through
/// ([`used_list`]). The title writes a request's list after enqueueing it,
/// and nothing else looks at the list after the write; a hit reads it much
/// earlier than a decode does. A list that changed is counted
/// (`list_changed_hit` / `list_changed_decode` in the 5-second line's
/// `cache=[...]`; with the cache off, `list_changed_decode` in `ds=`), goes
/// to the request log's `list` field, and is one warn line (at most one a
/// second). With [`list_check_on`] only.
fn check_list(request: &Request, len: usize, hit: bool) {
    if request.options & PAGE_DESTINATION == 0 || !list_check_on() {
        return;
    }
    let _t = gdk_gpu::diag_time::scope(gdk_gpu::diag_time::Slot::DsWorkerListCheck);
    let now = page_list(request, len);
    // Not this request's list (it never read one to write through): no verdict.
    let Some(changed) = LIST_USED.with(|u| {
        let used = u.borrow();
        (used.len() == now.len()).then(|| list_difference(&used, &now).map(|(differ, first)| (differ, first, used[first])))
    }) else {
        return;
    };
    LIST_CHANGED.with(|l| l.set(Some(changed.map_or(0, |c| c.0))));
    let Some((differ, first, old)) = changed else {
        return;
    };
    use gdk_gpu::diag_ds::{CACHE, CACHE_LIST_CHANGED_DECODE, CACHE_LIST_CHANGED_HIT};
    let total = CACHE.add(if hit { CACHE_LIST_CHANGED_HIT } else { CACHE_LIST_CHANGED_DECODE }, 1);
    // At most one line a second (ms since the first, plus one second).
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    static LAST: AtomicU64 = AtomicU64::new(0);
    let ms = START.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64 + 1000;
    let last = LAST.load(Ordering::Relaxed);
    if ms.saturating_sub(last) < 1000 || LAST.compare_exchange(last, ms, Ordering::Relaxed, Ordering::Relaxed).is_err() {
        return;
    }
    tracing::warn!(
        written = if hit { "cache hit" } else { "decode" },
        total,
        file = source_name(request),
        file_offset = request.offset,
        source_size = request.source_size,
        intermediate_size = request.intermediate_size,
        destination_size = request.destination_size,
        options = format_args!("{:#x}", request.options),
        page_offset = request.page_offset & 0xffff,
        pages = now.len(),
        differ,
        first,
        old_page = format_args!("{old:#x}"),
        new_page = format_args!("{:#x}", now[first]),
        "dstorage: a page list changed after its request was written through it (detection only; nothing rewritten)"
    );
}

/// mac: the request log's content hash (`MACBOX_DIAG_DS_HASH=1`) of bytes
/// the decode's own hashing does not see: `out`, what a cache hit delivered
/// or what a request that is not BCPack produced. Timed as the decode's
/// (`ds.worker.hash`, the log's `hash_us`). The caller asked the switches.
fn hash_logged(out: &[u8]) {
    let _t = gdk_gpu::diag_time::scope(gdk_gpu::diag_time::Slot::DsWorkerHash);
    let at = std::time::Instant::now();
    let hash = gdk_gpu::diag_ds::content_hash(out);
    DS_HASH_NS.with(|h| h.set(Some(at.elapsed().as_nanos() as u64)));
    DS_WRITTEN.with(|w| w.set((w.get().0, Some(hash))));
}

/// mac: `MACBOX_DIAG_DS_ALL=1` with `MACBOX_DIAG_DS_HASH=1`: the content
/// hash of what a zlib-only or a plain request produced (`out`); else one
/// or two relaxed loads.
fn log_content(out: &[u8]) {
    if gdk_gpu::diag_ds::all_on() && gdk_gpu::diag_ds::hash_on() {
        hash_logged(out);
    }
}

/// mac: a finished request's line in the request log (a BCPack one's; with
/// `MACBOX_DIAG_DS_ALL=1` any request's)
/// (`MACBOX_DIAG_DS_REQUESTS`, `gdk_gpu::diag_ds`): it began at `started`
/// on the worker, with frame `presented` the last one shown; `timed`: the
/// `ds.worker*` split was taken (timers on).
fn log_request(
    request: &Request,
    worker: u32,
    started: std::time::Instant,
    presented: u64,
    timed: bool,
    result: Result<(), HRESULT>,
) {
    let total = started.elapsed();
    let memory = request.options & MEMORY_SOURCE != 0;
    // The decode's own numbers, if it got that far.
    let timing = BCPACK_TIMING.with(|t| t.get());
    let bcpack_ns = if timing.is_some() { BCPACK_NS.with(|t| t.get()) } else { 0 };
    let (inplace, content) = DS_WRITTEN.with(|w| w.get());
    // The slow-request line's split: read, inflate, pages, the PHYSICAL
    // wait, the copy and the report (`Done::report`'s parts 1, 2, 4, 5, 8, 9).
    let stages_ns = timed.then(|| {
        let (parts, ns) = (gdk_gpu::diag_time::ds_request_parts(), gdk_gpu::diag_time::ns_per_tick());
        [1, 2, 4, 5, 8, 9].map(|i| (parts[i] as f64 * ns) as u64)
    });
    let path_hash = if memory {
        0
    } else {
        // SAFETY: a file object we created; the title keeps it open.
        unsafe { request.source.cast::<Instance<File>>().as_ref() }.map_or(0, |f| f.state.diag)
    };
    gdk_gpu::diag_ds::request(&gdk_gpu::diag_ds::Request {
        path_hash,
        memory,
        offset: request.offset,
        source: request.source_size,
        intermediate: request.intermediate_size,
        destination: request.destination_size,
        options: request.options,
        bc: ((request.options & BCPACK) >> 1) as u8,
        total_ns: total.as_nanos() as u64,
        bcpack_ns,
        rebuild_ns: timing.map_or(0, |t| t.rebuild_ns),
        lane_wait_ns: timing.map_or(0, |t| t.wait_ns),
        worker,
        hr: result.err().unwrap_or(S_OK),
        present_start: presented,
        pages: request.options & PAGE_DESTINATION != 0,
        inplace,
        lanes_ns: timing.filter(|t| !t.pipelined).map(|t| bcpack_ns.saturating_sub(t.rebuild_ns)),
        stages_ns,
        content,
        hash_ns: DS_HASH_NS.with(|h| h.get()),
        cache: CACHE_OUTCOME.with(|c| c.get()),
        list: LIST_CHANGED.with(|l| l.get()),
    }, started);
}

/// mac: a finished request's details for the slow-request line and the
/// event trace (timers on).
struct Done {
    seq: u64,
    source: u32,
    intermediate: u32,
    output: u32,
    bc: u8,
    zlib: bool,
    timing: Option<bcpack::Timing>,
    /// `ds.worker*` ticks (diag_time slot order, `ds.worker` first).
    parts: [u64; gdk_gpu::diag_time::DS_PARTS],
    /// When it ended (ticks).
    end: u64,
}

impl Done {
    fn new(job: &Job) -> Done {
        let r = &job.request;
        let done = Done {
            seq: job.seq,
            source: r.source_size,
            intermediate: r.intermediate_size,
            output: r.destination_size,
            bc: ((r.options & BCPACK) >> 1) as u8,
            zlib: r.options & ZLIB != 0,
            timing: BCPACK_TIMING.with(|t| t.take()),
            parts: gdk_gpu::diag_time::ds_request_parts(),
            end: gdk_gpu::diag_time::now(),
        };
        // The trace: only a request whose `ds.worker` window was written.
        if gdk_gpu::diag_trace::on() && gdk_gpu::diag_trace::last_window_kept() {
            let t = done.timing.unwrap_or_default();
            let sub = u16::from(done.bc) | if done.zlib { 8 } else { 0 } | if t.pipelined { 16 } else { 0 } | u16::from(t.lanes) << 8;
            gdk_gpu::diag_trace::ev(
                gdk_gpu::diag_trace::Ev::DsRequest,
                sub,
                done.seq,
                u64::from(done.source) | u64::from(done.output) << 32,
            );
        }
        done
    }

    fn ms(ticks: u64) -> f64 {
        ticks as f64 * gdk_gpu::diag_time::ns_per_tick() / 1e6
    }

    /// BCPack took 20 ms or more, or the whole request 50 ms or more.
    fn slow(&self) -> bool {
        Done::ms(self.parts[3]) >= 20.0 || Done::ms(self.parts[0]) >= 50.0
    }

    /// The trace's ordering-wait record, and for a slow request one line
    /// (at most one every 100 ms): `wait` is the ticks from its end to the
    /// status entry after it (`None`: none came while it was kept).
    fn report(&self, wait: Option<u64>) {
        if let Some(w) = wait
            && gdk_gpu::diag_trace::on()
            && gdk_gpu::diag_trace::wait_long(w)
        {
            gdk_gpu::diag_trace::ev(gdk_gpu::diag_trace::Ev::DsStatusWait, 0, self.seq, w);
        }
        if !self.slow() {
            return;
        }
        static LAST: AtomicU64 = AtomicU64::new(0);
        let now = gdk_gpu::diag_time::now();
        let last = LAST.load(Ordering::Relaxed);
        if now.saturating_sub(last) < gdk_gpu::diag_time::ms_ticks().saturating_mul(100)
            || LAST.compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed).is_err()
        {
            return;
        }
        let p = |i: usize| format!("{:.1}", Done::ms(self.parts[i]));
        let t = self.timing.unwrap_or_default();
        let bcpack_ms = Done::ms(self.parts[3]);
        let rebuild_ms = t.rebuild_ns as f64 / 1e6;
        tracing::info!(
            seq = self.seq,
            source_bytes = self.source,
            intermediate_bytes = self.intermediate,
            output_bytes = self.output,
            bc = self.bc,
            zlib = self.zlib,
            lanes = t.lanes,
            chunks = t.chunks,
            two_thread = t.pipelined,
            total_ms = %p(0),
            read_ms = %p(1),
            inflate_ms = %p(2),
            bcpack_ms = format_args!("{bcpack_ms:.1}"),
            rebuild_ms = format_args!("{rebuild_ms:.1}"),
            lane_wait_ms = format_args!("{:.1}", t.wait_ns as f64 / 1e6),
            lanes_ms = %if t.pipelined { "-".to_string() } else { format!("{:.1}", (bcpack_ms - rebuild_ms).max(0.0)) },
            pages_ms = %p(4),
            physical_wait_ms = %p(5),
            gpu_wait_ms = %p(6),
            view_ms = %p(7),
            copy_ms = %p(8),
            report_ms = %p(9),
            status_wait_ms = %wait.map_or("?".to_string(), |w| format!("{:.1}", Done::ms(w))),
            "dstorage slow request"
        );
    }
}

/// Reads, inflates and/or unpacks, and writes one request.
fn execute(request: &Request) -> Result<(), HRESULT> {
    let _t = gdk_gpu::diag_time::scope(gdk_gpu::diag_time::Slot::DsWorker);
    let options = request.options;
    let fail = |hr: HRESULT, why: &str| {
        tracing::warn!(
            options = format_args!("{options:#x}"),
            offset = request.offset,
            source_size = request.source_size,
            destination_size = request.destination_size,
            intermediate_size = request.intermediate_size,
            tag = request.tag,
            name = text(request.name).unwrap_or_default(),
            hr = format_args!("{:#010x}", hr as u32),
            "dstorage: request failed: {why}"
        );
        hr
    };
    if options & !(ZLIB | BCPACK | PAGE_DESTINATION | MEMORY_SOURCE) != 0 {
        return Err(fail(E_NOTIMPL, "unsupported options"));
    }
    if request.source.is_null() || request.destination.is_null() {
        return Err(fail(E_INVALIDARG, "no source or destination"));
    }
    let bc = ((options & BCPACK) >> 1) as u8;
    let size = request.destination_size as usize;
    if options & (ZLIB | BCPACK) == 0 {
        if request.source_size > request.destination_size {
            return Err(fail(E_INVALIDARG, "source larger than destination"));
        }
        let size = request.source_size as usize;
        return into_destination(request, size, |out| read_into(request, out).map(|()| size).inspect(|_| log_content(out)))
            .inspect(|()| check_list(request, size, false))
            .map_err(|hr| fail(hr, "copying"));
    }
    let tables = if bc != 0 {
        Some(bcpack_tables()?)
    } else {
        None
    };
    // mac: the in-memory cache of decoded results (`MACBOX_DSTORAGE_MEMCACHE=1`,
    // [`super::dscache`]; off: one relaxed load per request that decodes). A
    // hit is copied into the destination through the same path as a decode,
    // without reading the source; a miss keeps a copy of what it decoded,
    // if admitted (its key asked for often enough, `MACBOX_DSTORAGE_MEMCACHE_ADMIT`)
    // and within the growth brake (`MACBOX_DSTORAGE_MEMCACHE_RAMP_MB_S`).
    // BCPack requests (with or without zlib before), and with
    // `MACBOX_DSTORAGE_MEMCACHE_ZLIB=1` zlib-only ones (no tables: 0).
    let cached_as = if super::dscache::on() {
        match tables {
            Some((_, tables_id)) => Some(tables_id),
            None => super::dscache::zlib_on().then_some(0),
        }
    } else {
        None
    };
    let after = match cached_as {
        Some(tables_id) => match look_up(request, tables_id) {
            Cached::NotCacheable => {
                CACHE_OUTCOME.with(|c| c.set(Some(b'N')));
                AfterDecode::Nothing(None)
            }
            Cached::Miss(cache, key) => {
                cache.counters().add(key.counter(gdk_gpu::diag_ds::CACHE_MISSES), 1);
                CACHE_OUTCOME.with(|c| c.set(Some(b'M')));
                AfterDecode::Keep(cache, key)
            }
            // A miss not kept (counted as first sight or ramp-skipped by the cache).
            Cached::Unkept(cache, key, outcome) => {
                cache.counters().add(key.counter(gdk_gpu::diag_ds::CACHE_MISSES), 1);
                CACHE_OUTCOME.with(|c| c.set(Some(outcome)));
                AfterDecode::Nothing(Some(cache))
            }
            Cached::Hit(cache, key, bytes) if cache.checking() => {
                CACHE_OUTCOME.with(|c| c.set(Some(b'C')));
                AfterDecode::Check(cache, key, bytes)
            }
            Cached::Hit(cache, key, bytes) => {
                if deliver_cached(request, size, &bytes, cache, key.zlib()) {
                    CACHE_OUTCOME.with(|c| c.set(Some(b'H')));
                    return Ok(());
                }
                CACHE_OUTCOME.with(|c| c.set(Some(b'F')));
                AfterDecode::Nothing(Some(cache))
            }
        },
        _ => AfterDecode::Nothing(None),
    };
    let tables = tables.map(|(tables, _)| tables);
    let mut source_buf = None;
    let source: &[u8] = if options & MEMORY_SOURCE != 0 {
        // SAFETY: the title's source holds `source_size` bytes until completion.
        unsafe { std::slice::from_raw_parts(request.source.cast(), request.source_size as usize) }
    } else {
        let buf = source_buf.insert(Scratch::new(request.source_size as usize));
        read_into(request, buf).map_err(|hr| fail(hr, "reading the source"))?;
        buf
    };
    // The console's order: zlib first, then BCPack.
    let mut packed = None;
    let source: &[u8] = if bc != 0 && options & ZLIB != 0 {
        let packed = packed.insert(Scratch::new(request.intermediate_size as usize));
        let n = inflate(source, packed).map_err(|hr| fail(hr, "zlib"))?;
        &packed[..n]
    } else {
        source
    };
    // mac: the cache's copy of a miss's result, and a checked hit's verdict.
    let (mut kept, mut same) = (None::<std::sync::Arc<[u8]>>, true);
    let written = into_destination(request, size, |out| match tables {
        Some(tables) => {
            let t = gdk_gpu::diag_time::scope(gdk_gpu::diag_time::Slot::DsWorkerBcpack);
            // mac: timed (lanes, chunks, the two-thread path) with the timers
            // on, or for the request log.
            let logged = gdk_gpu::diag_ds::on();
            if logged || gdk_gpu::diag_time::on() {
                let at = logged.then(std::time::Instant::now);
                let timing = bcpack::decode_timed(bc, source, out, tables).map_err(|e| fail(INVALID_DATA, &e.to_string()))?;
                BCPACK_TIMING.with(|t| t.set(Some(timing)));
                if let Some(at) = at {
                    BCPACK_NS.with(|t| t.set(at.elapsed().as_nanos() as u64));
                }
            } else {
                bcpack::decode(bc, source, out, tables).map_err(|e| fail(INVALID_DATA, &e.to_string()))?;
            }
            drop(t);
            // mac: `MACBOX_DIAG_DS_HASH`: the decoded bytes' hash, off the
            // BCPack timer, before the request completes (nothing else
            // reads or writes them until then): the buffer's on the copy
            // path, the destination's own for a decode in place.
            if logged && gdk_gpu::diag_ds::hash_on() {
                // Timed apart (`ds.worker.hash`, the log's `hash_us`):
                // the hashing alone.
                let _t = gdk_gpu::diag_time::scope(gdk_gpu::diag_time::Slot::DsWorkerHash);
                let at = std::time::Instant::now();
                let hash = gdk_gpu::diag_ds::content_hash(out);
                DS_HASH_NS.with(|h| h.set(Some(at.elapsed().as_nanos() as u64)));
                DS_WRITTEN.with(|w| w.set((w.get().0, Some(hash))));
            }
            // mac: the cache's copy (a miss) or comparison (a checked hit), at
            // the same point and for the same reason as the hash: the
            // decoder's own bytes, which nothing else writes until the
            // request completes (the destination's for a decode in place).
            match &after {
                AfterDecode::Keep(..) => {
                    let _t = gdk_gpu::diag_time::scope(gdk_gpu::diag_time::Slot::DsWorkerCacheKeep);
                    kept = Some(std::sync::Arc::from(&*out));
                }
                AfterDecode::Check(cache, key, bytes) => {
                    let _t = gdk_gpu::diag_time::scope(gdk_gpu::diag_time::Slot::DsWorkerCacheCheck);
                    same = cache.compare(key, bytes, out);
                }
                AfterDecode::Nothing(_) => {}
            }
            Ok(out.len())
        }
        None => {
            let n = inflate(source, out).map_err(|hr| fail(hr, "zlib"))?;
            log_content(&out[..n]);
            // mac: a zlib-only request's copy for the cache (a miss) or
            // comparison (a checked hit), as BCPack's above: the bytes just
            // inflated into the destination itself (an address, or pages in
            // place through a window) or into the buffer that then goes to
            // scattered pages, which nothing else writes until the request
            // completes. A stream that ends short of the destination is
            // never kept (a hit writes the whole destination); in check
            // mode it differs from the cached result.
            match &after {
                AfterDecode::Keep(..) if n == out.len() => {
                    let _t = gdk_gpu::diag_time::scope(gdk_gpu::diag_time::Slot::DsWorkerCacheKeep);
                    kept = Some(std::sync::Arc::from(&*out));
                }
                AfterDecode::Check(cache, key, bytes) => {
                    let _t = gdk_gpu::diag_time::scope(gdk_gpu::diag_time::Slot::DsWorkerCacheCheck);
                    same = cache.compare(key, bytes, &out[..n]);
                }
                AfterDecode::Keep(..) | AfterDecode::Nothing(_) => {}
            }
            Ok(n)
        }
    });
    // mac: the page list read again, now the destination is written
    // (detection only; nothing with an address destination or the check off).
    if written.is_ok() {
        check_list(request, size, false);
    }
    // mac: only a result that reached its destination is kept; a hit that
    // decoded differently is dropped.
    let cache = match after {
        AfterDecode::Keep(cache, key) => {
            if written.is_ok()
                && let Some(kept) = kept
            {
                let _t = gdk_gpu::diag_time::scope(gdk_gpu::diag_time::Slot::DsWorkerCacheKeep);
                cache.insert(key, kept);
            }
            Some(cache)
        }
        AfterDecode::Check(cache, key, _) => {
            if !same {
                cache.remove(&key);
            }
            Some(cache)
        }
        AfterDecode::Nothing(cache) => cache,
    };
    if let Some(cache) = cache {
        cache.report_due();
    }
    written?;
    tracing::trace!(
        options = format_args!("{options:#x}"),
        offset = request.offset,
        size,
        "dstorage: request done"
    );
    Ok(())
}

/// mac: what the in-memory cache has for a BCPack request (or with
/// `MACBOX_DSTORAGE_MEMCACHE_ZLIB=1` a zlib-only one).
enum Cached {
    /// A memory source, a file without a size and time, or a destination
    /// smaller than `MACBOX_DSTORAGE_MEMCACHE_MIN`.
    NotCacheable,
    /// A miss whose result is to be kept.
    Miss(&'static super::dscache::Cache, super::dscache::Key),
    /// A miss whose result is not kept: its key's first sight
    /// (`MACBOX_DSTORAGE_MEMCACHE_ADMIT`; `S` in the request log) or the
    /// growth brake (`MACBOX_DSTORAGE_MEMCACHE_RAMP_MB_S`; `R`).
    Unkept(&'static super::dscache::Cache, super::dscache::Key, u8),
    Hit(&'static super::dscache::Cache, super::dscache::Key, std::sync::Arc<[u8]>),
}

/// mac: what a decode does for the cache once it has decoded.
enum AfterDecode {
    /// Nothing (the cache off or not involved, or a hit decoded instead,
    /// which still reports the totals now and then).
    Nothing(Option<&'static super::dscache::Cache>),
    /// A miss: keep a copy.
    Keep(&'static super::dscache::Cache, super::dscache::Key),
    /// A hit in check mode: compare with the cached bytes.
    Check(&'static super::dscache::Cache, super::dscache::Key, std::sync::Arc<[u8]>),
}

/// mac: looks a BCPack request (or a zlib-only one, the caller has asked
/// `MACBOX_DSTORAGE_MEMCACHE_ZLIB`) up in the in-memory cache (on). Only
/// file sources are cached; `tables_id` names the tables in use (0 for a
/// zlib-only request). The key's option bits tell the kinds apart: a
/// zlib-only key's BC number is 0, a BCPack key's never is.
fn look_up(request: &Request, tables_id: u64) -> Cached {
    let Some(cache) = super::dscache::cache() else {
        return Cached::NotCacheable;
    };
    if request.options & MEMORY_SOURCE != 0 || !cache.wants(request.destination_size as usize) {
        return Cached::NotCacheable;
    }
    // SAFETY: a file object we created; the title keeps it open.
    let Some(file) = &unsafe { &*request.source.cast::<Instance<File>>() }.state.cache else {
        return Cached::NotCacheable;
    };
    let key = super::dscache::Key::new(
        file,
        request.offset,
        request.source_size,
        if request.options & ZLIB != 0 { request.intermediate_size } else { 0 },
        request.destination_size,
        request.options & (ZLIB | BCPACK),
        tables_id,
    );
    let found = {
        let _t = gdk_gpu::diag_time::scope(gdk_gpu::diag_time::Slot::DsWorkerCacheLookup);
        cache.look(&key, request.destination_size as usize)
    };
    use super::dscache::Look;
    match found {
        Look::Hit(bytes) if bytes.len() == request.destination_size as usize => Cached::Hit(cache, key, bytes),
        // Never kept so (the destination size is in the key): not served;
        // kept anew (it was admitted once).
        Look::Hit(_) => {
            cache.remove(&key);
            Cached::Miss(cache, key)
        }
        Look::Keep => Cached::Miss(cache, key),
        Look::FirstSight => Cached::Unkept(cache, key, b'S'),
        Look::Ramp => Cached::Unkept(cache, key, b'R'),
    }
}

/// mac: writes a cached result (`bytes`, `len` of them) into the request's
/// destination through [`into_destination`], as a decode would: the same
/// write guard, page window or buffer and page write, and write report.
/// False when it did not (counted as a fallback; the caller decodes): a
/// page list that still names page 0 (the title has not filled it yet; a
/// decode would give it its own time first, then 8 ms more, so the decode
/// is what runs), or pages that could not be written. `zlib`: a zlib-only
/// request's result (its kind's counters; its content hash with the request
/// log of every kind, as its inflate's).
fn deliver_cached(request: &Request, len: usize, bytes: &[u8], cache: &super::dscache::Cache, zlib: bool) -> bool {
    use gdk_gpu::diag_ds::{CACHE_FALLBACKS, CACHE_HIT_BYTES, CACHE_HITS, CACHE_LATE_WAITS, cache_kind};
    let counters = cache.counters();
    if request.options & PAGE_DESTINATION != 0 && page_list(request, len).contains(&0) {
        counters.add(cache_kind(CACHE_FALLBACKS, zlib), 1);
        return false;
    }
    LATE_REREADS.with(|r| r.set(0));
    DELIVERING_CACHED.with(|d| d.set(true));
    let written = into_destination(request, len, |out| {
        let _t = gdk_gpu::diag_time::scope(gdk_gpu::diag_time::Slot::DsWorkerCacheHit);
        out.copy_from_slice(bytes);
        // mac: `MACBOX_DIAG_DS_HASH`: the hit's content hash in the request
        // log, of the bytes delivered, read back after the copy from where
        // a decode's are hashed: the destination itself (an address, or
        // pages written in place through a window), or the buffer that then
        // goes to scattered pages. Off the hit's timer.
        drop(_t);
        if zlib {
            log_content(out);
        } else if gdk_gpu::diag_ds::on() && gdk_gpu::diag_ds::hash_on() {
            hash_logged(out);
        }
        Ok(out.len())
    });
    DELIVERING_CACHED.with(|d| d.set(false));
    if written.is_err() {
        counters.add(cache_kind(CACHE_FALLBACKS, zlib), 1);
        return false;
    }
    // mac: the page list read again after the write (detection only).
    check_list(request, len, true);
    if LATE_REREADS.with(|r| r.get()) > 0 {
        counters.add(CACHE_LATE_WAITS, 1);
    }
    counters.add(cache_kind(CACHE_HITS, zlib), 1);
    counters.add(cache_kind(CACHE_HIT_BYTES, zlib), len as u64);
    true
}

/// Inflates a zlib stream into `out`, returning the bytes written. A stream
/// that ends short of `out` passes: the title's chunks fill it exactly, and
/// nothing says that is required.
fn inflate(source: &[u8], out: &mut [u8]) -> Result<usize, HRESULT> {
    let _t = gdk_gpu::diag_time::scope(gdk_gpu::diag_time::Slot::DsWorkerInflate);
    miniz_oxide::inflate::decompress_slice_iter_to_slice(out, std::iter::once(source), true, false)
        .map_err(|status| {
            tracing::debug!(?status, "dstorage: zlib stream");
            INVALID_DATA
        })
}

/// The BCPack format's constant tables, parsed once for the process, with
/// an identity of their bytes for the in-memory cache (0 with it off). If
/// they do not parse every BCPack request fails: one warning, then debug.
fn bcpack_tables() -> Result<(&'static Tables, u64), HRESULT> {
    static TABLES: OnceLock<Result<(Tables, u64), String>> = OnceLock::new();
    static WARNED: AtomicBool = AtomicBool::new(false);
    match TABLES.get_or_init(load_bcpack_tables) {
        Ok((tables, id)) => Ok((tables, *id)),
        Err(why) if !WARNED.swap(true, Ordering::Relaxed) => {
            tracing::warn!("dstorage: BCPack requests fail: {why} (more at debug)");
            Err(E_NOTIMPL)
        }
        Err(_) => {
            tracing::debug!("dstorage: BCPack request failed: no tables");
            Err(E_NOTIMPL)
        }
    }
}

/// mac: the in-memory cache's identity of the tables parsed from `bytes`
/// (blake3's first 8 bytes; 0 with the cache off, which never asks).
fn tables_id(bytes: &[u8]) -> u64 {
    if super::dscache::on() { gdk_gpu::diag_ds::content_hash(bytes) } else { 0 }
}

/// Load BCPack constant tables from `MACBOX_BCPACK_TABLES` if set, otherwise
/// use the built-in format constant tables bundled in `gdk-formats`.
#[cfg(not(test))]
fn load_bcpack_tables() -> Result<(Tables, u64), String> {
    if let Some(path) = std::env::var_os("MACBOX_BCPACK_TABLES").filter(|v| !v.is_empty()) {
        let bytes = std::fs::read(&path)
            .map_err(|e| format!("reading {}: {e}", std::path::Path::new(&path).display()))?;
        let tables = Tables::parse(&bytes).map_err(|e| format!("parsing BCPack tables: {e}"))?;
        return Ok((tables, tables_id(&bytes)));
    }
    let tables = Tables::builtin().map_err(|e| format!("parsing built-in BCPack tables: {e}"))?;
    Ok((tables, tables_id(bcpack::BUILTIN_TABLES)))
}

/// Tests decode streams made against tables of their own, from this folder.
#[cfg(test)]
static BCPACK_DIR: OnceLock<std::path::PathBuf> = OnceLock::new();

#[cfg(test)]
fn use_bcpack_tables(dir: std::path::PathBuf) {
    let _ = BCPACK_DIR.set(dir);
}

#[cfg(test)]
fn load_bcpack_tables() -> Result<(Tables, u64), String> {
    let dir = BCPACK_DIR
        .get()
        .ok_or("no folder set for the test tables")?;
    let bytes = std::fs::read(dir.join("tables.bin")).map_err(|e| e.to_string())?;
    Ok((Tables::parse(&bytes).map_err(|e| e.to_string())?, tables_id(&bytes)))
}

/// A buffer for one request (a source read from a file, zlib's output on
/// its way to BCPack, a destination's bytes on their way to scattered
/// pages), drawn from a pool left by earlier requests so multi-megabyte
/// requests avoid fresh zeroed allocations. The pool keeps up to
/// [`SCRATCH_KEPT`] bytes.
struct Scratch {
    buffer: Vec<u8>,
    len: usize,
}

/// Bytes the pool of [`Scratch`] buffers keeps between requests.
const SCRATCH_KEPT: usize = 128 << 20;

static SCRATCH: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::new());

impl Scratch {
    /// `len` bytes, of whatever an earlier request left in them: the
    /// smallest kept buffer that is large enough, or a new one.
    fn new(len: usize) -> Scratch {
        let mut pool = SCRATCH.lock().unwrap_or_else(|e| e.into_inner());
        let fit = (0..pool.len())
            .filter(|&i| pool[i].len() >= len)
            .min_by_key(|&i| pool[i].len());
        let buffer = match fit {
            Some(i) => {
                let b = pool.swap_remove(i);
                gdk_gpu::diag_acct::add(gdk_gpu::diag_acct::G::DsPool, -(b.len() as i64));
                b
            }
            None => {
                drop(pool);
                vec![0; len]
            }
        };
        Scratch { buffer, len }
    }
}

impl std::ops::Deref for Scratch {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.buffer[..self.len]
    }
}

impl std::ops::DerefMut for Scratch {
    fn deref_mut(&mut self) -> &mut [u8] {
        &mut self.buffer[..self.len]
    }
}

impl Drop for Scratch {
    /// Returns the buffer to the pool, dropping the smallest kept buffers
    /// while the pool holds more than [`SCRATCH_KEPT`] bytes.
    fn drop(&mut self) {
        let buffer = std::mem::take(&mut self.buffer);
        if buffer.len() > SCRATCH_KEPT {
            return;
        }
        let mut pool = SCRATCH.lock().unwrap_or_else(|e| e.into_inner());
        // mac (`gdk_gpu::diag_acct`): the pool's kept bytes.
        gdk_gpu::diag_acct::add(gdk_gpu::diag_acct::G::DsPool, buffer.len() as i64);
        pool.push(buffer);
        let mut kept: usize = pool.iter().map(Vec::len).sum();
        while kept > SCRATCH_KEPT {
            let Some(smallest) = (0..pool.len()).min_by_key(|&i| pool[i].len()) else {
                break;
            };
            let gone = pool.swap_remove(smallest).len();
            gdk_gpu::diag_acct::add(gdk_gpu::diag_acct::G::DsPool, -(gone as i64));
            kept -= gone;
        }
    }
}

/// Nanoseconds workers spent reading files, for the debug summary.
static READING: AtomicU64 = AtomicU64::new(0);

/// Fills `out` (the source size) from the request's file or memory.
fn read_into(request: &Request, out: &mut [u8]) -> Result<(), HRESULT> {
    let _t = gdk_gpu::diag_time::scope(gdk_gpu::diag_time::Slot::DsWorkerRead);
    if request.options & MEMORY_SOURCE != 0 {
        // SAFETY: the title's source holds `out.len` bytes until completion.
        out.copy_from_slice(unsafe {
            std::slice::from_raw_parts(request.source.cast(), out.len())
        });
        return Ok(());
    }
    // SAFETY: a file object we created; the title keeps it open.
    let file = &unsafe { &*request.source.cast::<Instance<File>>() }
        .state
        .file;
    let started = std::time::Instant::now();
    let mut done = 0;
    let result = loop {
        if done == out.len() {
            break Ok(());
        }
        match file.seek_read(&mut out[done..], request.offset + done as u64) {
            Ok(0) => break Err(END_OF_FILE),
            Ok(n) => done += n,
            Err(error) => break Err(from_win32(&error)),
        }
    };
    READING.fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
    result
}

/// Runs `fill` on the destination's first `len` bytes; `fill` returns how
/// many it produced. GPU-visible destinations are host memory like the
/// rest (GPU address = CPU address), so an address is written in place;
/// physical pages are too when they are consecutive pages of one
/// allocation, and otherwise go through a buffer.
fn into_destination(
    request: &Request,
    len: usize,
    fill: impl FnOnce(&mut [u8]) -> Result<usize, HRESULT>,
) -> Result<(), HRESULT> {
    if request.options & PAGE_DESTINATION == 0 {
        // Raw reads land through the kernel, which does not fault into the
        // GPU side's guard on title buffers; open them first.
        let _writing = gdk_gpu::kernel_will_write(request.destination as usize, len);
        // SAFETY: the title's destination holds `destination_size` bytes, at
        // least `len`, and nothing else writes it until completion.
        let out = unsafe { std::slice::from_raw_parts_mut(request.destination.cast::<u8>(), len) };
        // mac: the request log's `inplace` (here and twice below).
        DS_WRITTEN.with(|w| w.set((Some(true), None)));
        let filled = fill(out).map(drop);
        // mac: when the bytes landed, for the long-frame line's `lead_ms`
        // (page destinations: the write report's time);
        // `MACBOX_DIAG_UPLOAD_PROBES` only.
        if gdk_gpu::diag_ds::probes_on() {
            gdk_gpu::diag_ds::wrote(request.destination as usize, len);
        }
        return filled;
    }
    let offset = (request.page_offset & 0xffff) as usize;
    // The title's page list, copied: the title may still be filling it
    // (below), so each attempt is judged by the list it wrote through, not
    // by a later read of it.
    let list = || used_list(page_list(request, len));
    // Consecutive pages of one allocation (the usual case): written in
    // place through one view.
    let window = {
        let _t = gdk_gpu::diag_time::scope_with(gdk_gpu::diag_time::Slot::DsWorkerPages, len as u64);
        super::xmem::page_window(&list(), offset, len)
    };
    if let Some(mut window) = window {
        DS_WRITTEN.with(|w| w.set((Some(true), None)));
        return fill(window.bytes()).map(drop);
    }
    DS_WRITTEN.with(|w| w.set((Some(false), None)));
    let mut data = Scratch::new(len);
    let n = fill(&mut data)?;
    let mut pages = list();
    let written = {
        let _t = gdk_gpu::diag_time::scope_with(gdk_gpu::diag_time::Slot::DsWorkerPages, n as u64);
        super::xmem::write_physical(&pages, offset, &data[..n])
    };
    if written {
        return Ok(());
    }
    // Page number 0 is no page (numbers start at 0x10_0000): a list naming
    // it is one the title has not filled yet. The title writes a request's
    // page list after enqueueing it, and a queue half full is submitted on
    // its own, so a read can start first. Read the list again for a few
    // milliseconds before failing: the title never looks at a request's
    // result, so a failed one is a model or texture left unwritten.
    let mut rereads = 0;
    while pages.contains(&0) && rereads < LATE_LIST_TRIES {
        rereads += 1;
        std::thread::sleep(std::time::Duration::from_millis(1));
        pages = list();
        if !pages.contains(&0) && super::xmem::write_physical(&pages, offset, &data[..n]) {
            LATE_REREADS.with(|r| r.set(rereads));
            let late = LATE_LISTS.fetch_add(1, Ordering::Relaxed) + 1;
            if late.is_power_of_two() {
                tracing::info!(
                    late,
                    rereads,
                    "dstorage: a page list filled after its request started: written late"
                );
            }
            return Ok(());
        }
    }
    // `still_empty`: the list still named page 0 after the last read;
    // else the pages it names could not be written.
    if DELIVERING_CACHED.with(|d| d.get()) {
        // mac: a cached result (`deliver_cached`): decoded instead.
        tracing::warn!(
            offset,
            len,
            pages = pages.len(),
            still_empty = pages.contains(&0),
            rereads,
            file = source_name(request),
            file_offset = request.offset,
            "dstorage memcache: a cached result's physical pages could not be written; decoding it instead"
        );
        return Err(E_INVALIDARG);
    }
    tracing::warn!(
        offset,
        len,
        pages = pages.len(),
        still_empty = pages.contains(&0),
        rereads,
        unknown = super::xmem::unknown_pages(&pages),
        list = format_args!("{:x?}", &pages[..pages.len().min(8)]),
        options = format_args!("{:#x}", request.options),
        file = source_name(request),
        file_offset = request.offset,
        "dstorage: a destination's physical pages could not be written; its request fails"
    );
    Err(E_INVALIDARG)
}

/// The title's page list for the first `len` bytes of a page destination
/// (a page number per 64 KiB from its offset into the first page), copied.
fn page_list(request: &Request, len: usize) -> Vec<usize> {
    let offset = (request.page_offset & 0xffff) as usize;
    let count = (offset + len).div_ceil(PAGE);
    // SAFETY: the title passes a page number per 64 KiB of destination,
    // which holds at least `len` bytes from `offset`.
    unsafe { std::slice::from_raw_parts(request.destination.cast::<usize>(), count) }.to_vec()
}

/// The file a request reads, as the title named it, or "memory".
fn source_name(request: &Request) -> &str {
    if request.options & MEMORY_SOURCE != 0 {
        return "memory";
    }
    // SAFETY: a file object we created; the title keeps it open.
    &unsafe { &*request.source.cast::<Instance<File>>() }.state.path
}

/// Queues that submitted themselves, half full (diagnostics).
static AUTO_SUBMITS: AtomicU32 = AtomicU32::new(0);

/// Milliseconds a page list naming page 0 is read again for.
const LATE_LIST_TRIES: u32 = 8;
/// Page lists filled after their request started (written late).
static LATE_LISTS: AtomicU32 = AtomicU32::new(0);

/// Slots by the 2020 order, which the argument shapes at a console
/// title\'s call sites match (0x18, 0x20, 0x30 and 0x40 are called).
static QUEUE_VTABLE: Methods<12> = Methods([
    missing::<0> as *const (),
    add_ref_instance::<Queue> as *const (),
    release::<Queue> as *const (),
    enqueue_request as *const (), // 0x18
    enqueue_status as *const (),  // 0x20
    missing::<5> as *const (),    // 0x28 (2020: fence signal)
    submit as *const (),          // 0x30
    missing::<7> as *const (),    // 0x38 (2020: cancel by tag)
    close as *const (),           // 0x40
    missing::<9> as *const (),    // 0x48 (2020: error event)
    missing::<10> as *const (),   // 0x50 (2020: error record)
    missing::<11> as *const (),   // 0x58 (2020: queue info)
]);

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "dstorage",
        dlls: &["xcrdapi.dll"],
        exports: vec![hle_export!(DStorageGetFactory)],
    }
}

#[cfg(test)]
mod tests {
    use std::os::windows::ffi::OsStrExt;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::modules::xgameruntime::method;

    fn call<F: Copy>(object: *mut c_void, slot: usize) -> F {
        // SAFETY: every object here starts with the runtime header.
        method(unsafe { &*object.cast::<Object>() }, slot)
    }

    fn factory() -> *mut c_void {
        let mut factory = std::ptr::null_mut();
        assert_eq!(DStorageGetFactory(&FACTORY, &mut factory), S_OK);
        factory
    }

    fn open(path: &std::path::Path) -> *mut c_void {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let open: extern "system" fn(*mut c_void, *const u16, *const Guid, Out) -> HRESULT =
            call(factory(), 0x20);
        let mut file = std::ptr::null_mut();
        assert_eq!(
            open(factory(), wide.as_ptr(), std::ptr::null(), &mut file),
            S_OK
        );
        file
    }

    fn status_array(capacity: u32) -> *mut c_void {
        let create: extern "system" fn(
            *mut c_void,
            u32,
            *const c_char,
            *const Guid,
            Out,
        ) -> HRESULT = call(factory(), 0x28);
        let mut array = std::ptr::null_mut();
        let name = c"test".as_ptr();
        assert_eq!(
            create(factory(), capacity, name, std::ptr::null(), &mut array),
            S_OK
        );
        array
    }

    fn new_queue(source_type: u64) -> *mut c_void {
        let create: extern "system" fn(*mut c_void, *const QueueDesc, *const Guid, Out) -> HRESULT =
            call(factory(), 0x50);
        let desc = QueueDesc {
            source_type,
            capacity: 0x80,
            priority: 0,
            name: c"test".as_ptr(),
            options: 1,
        };
        let mut queue = std::ptr::null_mut();
        assert_eq!(create(factory(), &desc, std::ptr::null(), &mut queue), S_OK);
        queue
    }

    fn request(
        options: u64,
        destination: *mut c_void,
        destination_size: usize,
        source: *const c_void,
        offset: u64,
        source_size: usize,
    ) -> Request {
        Request {
            options,
            destination,
            page_offset: 0,
            destination_size: destination_size as u32,
            source,
            offset,
            source_size: source_size as u32,
            intermediate_size: 0,
            tag: 0,
            name: std::ptr::null(),
        }
    }

    fn enqueue(queue: *mut c_void, request: &Request) {
        let f: extern "system" fn(*mut c_void, *const Request) = call(queue, 0x18);
        f(queue, request);
    }

    fn enqueue_status(queue: *mut c_void, array: *mut c_void, index: u32) {
        let f: extern "system" fn(*mut c_void, *mut c_void, u32) = call(queue, 0x20);
        f(queue, array, index);
    }

    fn void(object: *mut c_void, slot: usize) {
        let f: extern "system" fn(*mut c_void) = call(object, slot);
        f(object);
    }

    fn result(array: *mut c_void, index: u32) -> HRESULT {
        let f: extern "system" fn(*mut c_void, u32) -> HRESULT = call(array, 0x20);
        f(array, index)
    }

    /// Polls as the title does, then returns the entry's result.
    fn wait(array: *mut c_void, index: u32) -> HRESULT {
        let done: extern "system" fn(*mut c_void, u32) -> bool = call(array, 0x18);
        let start = Instant::now();
        while !done(array, index) {
            assert!(start.elapsed() < Duration::from_secs(10), "never completed");
            std::thread::sleep(Duration::from_millis(1));
        }
        result(array, index)
    }

    fn file_with(bytes: &[u8]) -> (tempfile::TempDir, *mut c_void) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.bin");
        std::fs::write(&path, bytes).unwrap();
        let file = open(&path);
        (dir, file)
    }

    fn pattern(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i * 7 + i / 251) as u8).collect()
    }

    #[test]
    fn request_layout_is_the_titles() {
        assert_eq!(size_of::<Request>(), 0x48);
        assert_eq!(std::mem::offset_of!(Request, destination_size), 0x18);
        assert_eq!(std::mem::offset_of!(Request, source), 0x20);
        assert_eq!(std::mem::offset_of!(Request, source_size), 0x30);
        assert_eq!(std::mem::offset_of!(Request, name), 0x40);
        assert_eq!(std::mem::offset_of!(QueueDesc, options), 0x18);
    }

    #[test]
    fn raw_and_zlib_reads_from_a_file() {
        let plain = pattern(300_000);
        let packed = miniz_oxide::deflate::compress_to_vec_zlib(&plain, 6);
        let mut contents = plain.clone();
        contents.extend_from_slice(&packed);
        let (_dir, file) = file_with(&contents);
        let (queue, array) = (new_queue(0), status_array(1));

        let mut raw = vec![0u8; 1000];
        let mut inflated = vec![0u8; plain.len()];
        let at = |b: &mut Vec<u8>| b.as_mut_ptr().cast();
        enqueue(queue, &request(0, at(&mut raw), 1000, file, 5000, 1000));
        let offset = plain.len() as u64;
        let zlib = request(
            ZLIB,
            at(&mut inflated),
            plain.len(),
            file,
            offset,
            packed.len(),
        );
        enqueue(queue, &zlib);
        enqueue_status(queue, array, 0);
        assert_eq!(result(array, 0), E_PENDING, "pending until done");
        void(queue, 0x30);
        assert_eq!(wait(array, 0), S_OK);
        assert_eq!(raw, plain[5000..6000]);
        assert_eq!(inflated, plain);
        void(queue, 0x40);
    }

    #[test]
    fn memory_sources_inflate_too() {
        let plain = pattern(70_000);
        let packed = miniz_oxide::deflate::compress_to_vec_zlib(&plain, 6);
        let (queue, array) = (new_queue(1), status_array(1));
        let mut out = vec![0u8; plain.len()];
        let options = ZLIB | MEMORY_SOURCE;
        let r = request(
            options,
            out.as_mut_ptr().cast(),
            out.len(),
            packed.as_ptr().cast(),
            0,
            packed.len(),
        );
        enqueue(queue, &r);
        enqueue_status(queue, array, 0);
        void(queue, 0x30);
        assert_eq!(wait(array, 0), S_OK);
        assert_eq!(out, plain);
    }

    #[test]
    fn statuses_complete_in_order_with_the_first_failure() {
        let contents = pattern(4096);
        let (_dir, file) = file_with(&contents);
        let (queue, array) = (new_queue(0), status_array(3));
        // Requests in flight together run in any order, so none of them
        // shares a destination (failed ones leave theirs undefined).
        let mut buffers = [[0u8; 16]; 5];
        let [failed, failed_too, out, other, bcpack] =
            buffers.each_mut().map(|b| b.as_mut_ptr().cast());

        // Segment 0: a read past the end, then a bad stream; the first wins.
        enqueue(queue, &request(0, failed, 16, file, 4090, 16));
        enqueue(queue, &request(ZLIB, failed_too, 16, file, 0, 16));
        enqueue_status(queue, array, 0);
        // Segment 1: two reads.
        enqueue(queue, &request(0, other, 16, file, 0, 16));
        enqueue(queue, &request(0, out, 16, file, 100, 16));
        enqueue_status(queue, array, 1);
        void(queue, 0x30);
        // Segment 2: a BCPack request (BC7) whose stream is empty fails.
        with_test_tables();
        enqueue(queue, &request(7 << 1, bcpack, 16, file, 0, 0));
        enqueue_status(queue, array, 2);
        void(queue, 0x30);

        assert_eq!(wait(array, 2), INVALID_DATA);
        assert_eq!(result(array, 0), END_OF_FILE);
        assert_eq!(result(array, 1), S_OK);
        assert_eq!(buffers[2], contents[100..116]);
        assert_eq!(buffers[3], contents[..16]);
    }

    #[test]
    fn only_an_honoured_option_stops_a_queue_submitting_itself() {
        assert!(auto_submits(false, AUTO_SUBMIT_DISABLED));
        assert!(auto_submits(true, 0));
        assert!(auto_submits(true, 2));
        assert!(!auto_submits(true, AUTO_SUBMIT_DISABLED));
    }

    #[test]
    fn half_a_queue_submits_itself() {
        let (_dir, file) = file_with(&pattern(64));
        let create: extern "system" fn(*mut c_void, *const QueueDesc, *const Guid, Out) -> HRESULT =
            call(factory(), 0x50);
        let desc = QueueDesc {
            source_type: 0,
            capacity: 4,
            priority: 1,
            name: c"small".as_ptr(),
            options: 1,
        };
        let mut queue = std::ptr::null_mut();
        assert_eq!(create(factory(), &desc, std::ptr::null(), &mut queue), S_OK);
        let array = status_array(1);
        let mut out = [0u8; 16];
        enqueue(queue, &request(0, out.as_mut_ptr().cast(), 16, file, 8, 16));
        enqueue_status(queue, array, 0); // the second of four: no submit needed
        assert_eq!(wait(array, 0), S_OK);
        assert_eq!(out, pattern(64)[8..24]);
    }

    /// Lanes without workers: what `start` picks, and when statuses land.
    fn lanes(staging: u64) -> Lanes {
        Lanes {
            lanes: HashMap::new(),
            next_id: 0,
            next_seq: 0,
            staged: 0,
            staging,
            idle: 0,
            finish_waiters: 0,
            clock: [0; 3],
            now: 0,
            lane_now: [0; 3],
            done: Default::default(),
            refused: 0,
            bcpack: Default::default(),
            pages: 0,
            since: None,
            ordered: false,
            overtaken: [0; 3],
        }
    }

    fn read(lanes: &mut Lanes, id: u64, options: u64, size: u32) {
        let mut r = request(options, std::ptr::null_mut(), 0, std::ptr::null(), 0, 0);
        (r.destination_size, r.source_size) = (size, size);
        let lane = lanes.lanes.get_mut(&id).unwrap();
        lane.unsubmitted.push(Command::Read(r));
    }

    #[test]
    fn priorities_share_by_bytes_about_tenfold() {
        let mut l = lanes(STAGING);
        l.lanes.insert(0, Lane::new(0, 4096));
        l.lanes.insert(1, Lane::new(1, 4096));
        l.lanes.insert(2, Lane::new(2, 4096)); // real-time: as high
        for _ in 0..400 {
            for id in 0..3 {
                read(&mut l, id, 0, 4096);
            }
        }
        for id in 0..3 {
            l.submit(id);
        }
        let mut started = [0u32; 3];
        for _ in 0..330 {
            let job = l.start().unwrap();
            started[job.lane as usize] += 1;
            l.finish(&job, Ok(()));
        }
        // Normal gets about a tenth of what high and real-time get together.
        assert_eq!(started[1] + started[2], 300, "{started:?}");
        assert_eq!(started[0], 30, "{started:?}");
        assert!(started[1].abs_diff(started[2]) <= 1, "{started:?}");
    }

    #[test]
    fn staging_bounds_compressed_bytes_in_flight() {
        let mut l = lanes(100);
        l.lanes.insert(0, Lane::new(0, 64));
        read(&mut l, 0, ZLIB, 60);
        read(&mut l, 0, ZLIB, 60);
        read(&mut l, 0, 0, 1000); // raw: straight to its destination
        l.submit(0);
        let first = l.start().unwrap();
        // Second compressed read waits for staging (60 + 60 > 100), so the
        // staging-free raw read goes ahead of it rather than stalling.
        let raw = l.start().unwrap();
        assert_eq!((first.staging, raw.staging), (60, 0));
        assert!(l.start().is_none(), "60 + 60 > 100");
        l.finish(&first, Ok(()));
        let second = l.start().unwrap();
        assert_eq!(second.staging, 60);
        // Alone, a request larger than the buffer still runs.
        read(&mut l, 0, ZLIB, 500);
        l.submit(0);
        assert!(l.start().is_none());
        l.finish(&second, Ok(()));
        assert!(l.start().is_some());
    }

    #[test]
    fn reads_without_staging_go_ahead_of_one_waiting_for_it() {
        let mut l = lanes(100);
        l.lanes.insert(0, Lane::new(0, 64));
        l.lanes.insert(1, Lane::new(0, 64));
        let array = status_array(1).cast::<Instance<StatusArray>>();
        add_ref_instance(array);
        // SAFETY: an array we created.
        unsafe { (*array).state.entries[0].store(E_PENDING, Ordering::Release) };
        read(&mut l, 0, ZLIB, 60);
        read(&mut l, 0, ZLIB, 60); // blocks on staging
        read(&mut l, 0, MEMORY_SOURCE | ZLIB, 60); // memory source: 0 staging
        l.lanes
            .get_mut(&0)
            .unwrap()
            .unsubmitted
            .push(Command::Status(Status { array, index: 0, since: 0 }));
        read(&mut l, 1, 0, 16); // raw read on another lane: 0 staging
        l.submit(0);
        l.submit(1);
        let first = l.start().unwrap();
        assert_eq!((first.lane, first.staging), (0, 60));
        // Lane 1 has lower lane clock (0 < 60), so its raw read goes next,
        // then lane 0's memory-source read, while lane 0's second compressed
        // read still waits for staging.
        let lane1_raw = l.start().unwrap();
        let lane0_mem = l.start().unwrap();
        assert_eq!((lane1_raw.lane, lane1_raw.staging), (1, 0));
        assert_eq!((lane0_mem.lane, lane0_mem.staging), (0, 0));
        assert!(l.start().is_none());
        // Finishing the bypassed read must not release the status entry ahead
        // of the waiting compressed read.
        l.finish(&lane0_mem, Ok(()));
        assert_eq!(result(array.cast(), 0), E_PENDING);
        l.finish(&first, Ok(()));
        let second = l.start().unwrap();
        assert_eq!((second.lane, second.staging), (0, 60));
        l.finish(&second, Ok(()));
        assert_eq!(result(array.cast(), 0), S_OK);
    }

    #[test]
    fn request_buffers_are_reused() {
        // Use a size well above any test read so parallel tests do not share it.
        const LEN: usize = 3 << 20;
        let ptr = {
            let mut s = Scratch::new(LEN);
            s[0] = 0x5a;
            s.as_ptr() as usize
        };
        let reused = Scratch::new(LEN - 1024);
        assert_eq!(reused.len(), LEN - 1024);
        assert_eq!(reused.as_ptr() as usize, ptr);
    }

    #[test]
    fn a_status_waits_for_every_earlier_read() {
        let mut l = lanes(STAGING);
        l.lanes.insert(0, Lane::new(0, 64));
        let array = status_array(2).cast::<Instance<StatusArray>>();
        let status = |index| {
            add_ref_instance(array);
            Command::Status(Status { array, index, since: 0 })
        };
        read(&mut l, 0, 0, 16);
        read(&mut l, 0, 0, 16);
        l.lanes.get_mut(&0).unwrap().unsubmitted.push(status(0));
        read(&mut l, 0, 0, 16);
        l.lanes.get_mut(&0).unwrap().unsubmitted.push(status(1));
        // SAFETY: an array we created.
        for entry in unsafe { &(*array).state.entries }.iter() {
            entry.store(E_PENDING, Ordering::Release);
        }
        l.submit(0);
        let jobs: Vec<Job> = (0..3).map(|_| l.start().unwrap()).collect();
        // The last read and the first finish; the second then fails.
        l.finish(&jobs[2], Ok(()));
        l.finish(&jobs[0], Ok(()));
        let results = || (result(array.cast(), 0), result(array.cast(), 1));
        assert_eq!(results(), (E_PENDING, E_PENDING));
        l.finish(&jobs[1], Err(INVALID_DATA));
        assert_eq!(results(), (INVALID_DATA, S_OK));
    }

    #[test]
    fn zlib_then_bcpack() {
        with_test_tables();
        let packed = miniz_oxide::deflate::compress_to_vec_zlib(&BC4_STREAM, 6);
        let (_dir, file) = file_with(&packed);
        let (queue, array) = (new_queue(0), status_array(1));
        let mut out = [0u8; 16];
        let options = ZLIB | 4 << 1;
        let mut r = request(options, out.as_mut_ptr().cast(), 16, file, 0, packed.len());
        r.intermediate_size = BC4_STREAM.len() as u32;
        enqueue(queue, &r);
        enqueue_status(queue, array, 0);
        void(queue, 0x30);
        assert_eq!(wait(array, 0), S_OK);
        assert_eq!(out, bc4_blocks());
    }

    /// BCPack tables we made (uniform models; BC4 index pairs: low 3 bits,
    /// next 3 bits), in a folder kept for the test process.
    fn with_test_tables() {
        static DIR: OnceLock<()> = OnceLock::new();
        DIR.get_or_init(|| {
            let mut t = Vec::new();
            for m in 0..128 {
                let g = m / 16;
                for b in 0..9 {
                    let f: u16 = if b < g + 2 { 1 << (15 - g) } else { 0 };
                    t.extend_from_slice(&f.to_le_bytes());
                }
            }
            t.extend([0; 256 + 64 + 256]);
            t.extend((0..64u8).map(|v| (v & 7) | (v >> 3) << 4));
            t.resize(bcpack::TABLES_SIZE, 0);
            let dir = tempfile::tempdir().unwrap().keep();
            std::fs::write(dir.join("tables.bin"), t).unwrap();
            use_bcpack_tables(dir);
        });
    }

    /// Two BC4 blocks from the format's test encoder: endpoints 10, -3 with
    /// indices p -> p & 7, then the same block plus 1 everywhere.
    const BC4_STREAM: [u8; 88] = [
        0, 0, 0, 0, 0, 0, 0, 0, 5, 5, 5, 5, 4, 4, 4, 4, 1, 1, 1, 1, 0x10, 0x10, 0x10, 0x10, 2, 1,
        0, 0, 0, 0, 0, 0, 0, 0, 0x14, 5, 0x20, 0x68, 0xb0, 0xf8, 3, 3, 2, 2, 0x24, 0x24, 0x24,
        0x24, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4, 4, 4, 4, 0x10, 0x10, 0x10, 0x10, 0, 0, 0, 0,
        0x20, 0x68, 0xb0, 0xf8, 0x24, 0x24, 0x24, 0x24, 0, 0, 0, 0, 0, 0, 0, 0,
    ];

    /// What `BC4_STREAM` unpacks to.
    fn bc4_blocks() -> [u8; 16] {
        let code = [0u64, 2, 3, 4, 5, 6, 7, 1];
        let block = |e0: u64, e1: u64, add: usize| {
            let bits = (0..16).fold(0, |a, p| a | code[(p + add) & 7] << (16 + 3 * p));
            (e0 | e1 << 8 | bits).to_le_bytes()
        };
        let mut out = [0; 16];
        out[..8].copy_from_slice(&block(138, 125, 0));
        out[8..].copy_from_slice(&block(139, 126, 1));
        out
    }

    #[test]
    fn bcpack_requests_unpack_into_the_destination() {
        with_test_tables();
        let mut contents = pattern(100);
        contents.extend_from_slice(&BC4_STREAM);
        let (_dir, file) = file_with(&contents);
        let (queue, array) = (new_queue(0), status_array(1));
        let mut out = [0u8; 16];
        enqueue(
            queue,
            &request(4 << 1, out.as_mut_ptr().cast(), 16, file, 100, 88),
        );
        enqueue_status(queue, array, 0);
        void(queue, 0x30);
        assert_eq!(wait(array, 0), S_OK);
        assert_eq!(out, bc4_blocks());
    }

    /// mac: the in-memory cache of decoded results (on in tests with
    /// zlib-only caching, BCPack in 64 MiB of its own with its default
    /// admission 1): a key's first miss keeps the decode, a hit writes it through the same paths as a
    /// decode (an address; pages through a window, with their write report;
    /// pages through a buffer), an unfilled page list makes a hit decode
    /// instead, and check mode delivers the decode, counting a difference.
    /// Requests run on this thread (`execute`), so the outcome is this
    /// thread's; counters are shared with the other tests, so only grow.
    #[test]
    fn memcache_hits_go_through_the_destination_path() {
        use gdk_gpu::diag_ds::{CACHE_CHECKED, CACHE_FALLBACKS, CACHE_HITS, CACHE_MISMATCHES};
        use crate::modules::xmem;
        let _switches = cache_switches();
        with_test_tables();
        let cache = super::super::dscache::cache().expect("the cache is on in tests");
        let counters = cache.counters();
        let outcome = || CACHE_OUTCOME.with(|c| c.get());
        let mut contents = pattern(100);
        contents.extend_from_slice(&BC4_STREAM);
        let packed = miniz_oxide::deflate::compress_to_vec_zlib(&BC4_STREAM, 6);
        contents.extend_from_slice(&packed);
        let (_dir, file) = file_with(&contents);

        // An address: a miss (kept at its first request), then hits with
        // the same bytes.
        let mut out = [0u8; 16];
        let r = request(4 << 1, out.as_mut_ptr().cast(), 16, file, 100, 88);
        assert_eq!(execute(&r), Ok(()));
        assert_eq!(outcome(), Some(b'M'));
        assert_eq!(out, bc4_blocks());
        out = [0; 16];
        assert_eq!(execute(&r), Ok(()));
        assert_eq!(outcome(), Some(b'H'));
        assert_eq!(out, bc4_blocks());
        let hits = counters.get(CACHE_HITS);
        out = [0; 16];
        assert_eq!(execute(&r), Ok(()));
        assert_eq!(outcome(), Some(b'H'));
        assert_eq!(out, bc4_blocks());
        assert!(counters.get(CACHE_HITS) > hits);
        // zlib before BCPack: its own key (the intermediate size in it).
        let mut z = request(ZLIB | 4 << 1, out.as_mut_ptr().cast(), 16, file, 188, packed.len());
        z.intermediate_size = BC4_STREAM.len() as u32;
        for expected in *b"MHH" {
            out = [0; 16];
            assert_eq!(execute(&z), Ok(()));
            assert_eq!((outcome(), out), (Some(expected), bc4_blocks()));
        }
        // A memory source is never looked up.
        let m = request(4 << 1 | MEMORY_SOURCE, out.as_mut_ptr().cast(), 16, BC4_STREAM.as_ptr().cast(), 0, 88);
        assert_eq!(execute(&m), Ok(()));
        assert_eq!((outcome(), out), (Some(b'N'), bc4_blocks()));

        // Pages in one run: written in place through a window, and reported
        // where the title shows them.
        let allocate = || {
            let (mut page, mut given) = ([0usize; 1], 1);
            assert_eq!(xmem::XMemAllocatePhysicalPages(0, &mut given, page.as_mut_ptr()), 1);
            page[0]
        };
        let reserve = |n: usize| {
            let at = xmem::XMemVirtualAlloc(std::ptr::null_mut(), n * PAGE, 0x2000 | 0x2040_0000, 0, 0x04);
            assert!(!at.is_null());
            at
        };
        let mut one = [allocate()];
        let shown = reserve(1);
        assert_eq!(xmem::XMemMapPhysicalPages(shown, 1, one.as_ptr()), shown);
        let p = request(4 << 1 | PAGE_DESTINATION, one.as_mut_ptr().cast(), 16, file, 100, 88);
        let _ = xmem::take_reported();
        assert_eq!(execute(&p), Ok(()));
        assert_eq!(outcome(), Some(b'H'));
        // SAFETY: mapped read-write.
        assert_eq!(unsafe { std::slice::from_raw_parts(shown.cast::<u8>(), 16) }, bc4_blocks());
        assert_eq!(xmem::take_reported(), [shown as usize]);
        // Pages of two allocations: through a buffer, reported for both.
        let mut two = [allocate(), allocate()];
        let shown = reserve(2);
        assert_eq!(xmem::XMemMapPhysicalPages(shown, 2, two.as_ptr()), shown);
        let mut p = request(4 << 1 | PAGE_DESTINATION, two.as_mut_ptr().cast(), 16, file, 100, 88);
        p.page_offset = (PAGE - 8) as u64;
        assert_eq!(execute(&p), Ok(()));
        assert_eq!(outcome(), Some(b'H'));
        // SAFETY: both pages are mapped read-write.
        assert_eq!(unsafe { std::slice::from_raw_parts(shown.cast::<u8>().add(PAGE - 8), 16) }, bc4_blocks());
        let mut reported = xmem::take_reported();
        reported.sort_unstable();
        assert_eq!(reported, [shown as usize, shown as usize + PAGE]);

        // A page list the title has not filled yet: the hit decodes instead,
        // which waits for the list as a decode does. Never filled: it fails
        // as a decode does.
        let fallbacks = counters.get(CACHE_FALLBACKS);
        let mut never = [0usize; 1];
        let p = request(4 << 1 | PAGE_DESTINATION, never.as_mut_ptr().cast(), 16, file, 100, 88);
        assert_eq!(execute(&p), Err(E_INVALIDARG));
        assert_eq!(outcome(), Some(b'F'));
        assert!(counters.get(CACHE_FALLBACKS) > fallbacks);
        // Filled a little later: written either way (a hit if the list was
        // filled before the request looked, else a decode).
        let first = reserve(1);
        assert_eq!(xmem::XMemMapPhysicalPages(first, 1, one.as_ptr()), first);
        // SAFETY: mapped read-write.
        unsafe { std::ptr::write_bytes(first.cast::<u8>(), 0, 16) };
        let late = Box::leak(Box::new([0usize; 1]));
        let at = std::ptr::from_mut(late) as usize;
        let page = one[0];
        let p = request(4 << 1 | PAGE_DESTINATION, late.as_mut_ptr().cast(), 16, file, 100, 88);
        let filler = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(2));
            // SAFETY: the leaked list, alive for the whole test.
            unsafe { std::ptr::write_volatile(at as *mut usize, page) };
        });
        assert_eq!(execute(&p), Ok(()));
        filler.join().unwrap();
        assert!(matches!(outcome(), Some(b'F' | b'H')), "{:?}", outcome());
        // SAFETY: mapped read-write.
        assert_eq!(unsafe { std::slice::from_raw_parts(first.cast::<u8>(), 16) }, bc4_blocks());

        // Check mode: the decode is delivered and compared; a cached result
        // that differs is counted, not delivered, and dropped.
        let (checked, mismatches) = (counters.get(CACHE_CHECKED), counters.get(CACHE_MISMATCHES));
        // SAFETY: a file object we created and still hold.
        let id = unsafe { &*file.cast::<Instance<File>>() }.state.cache.clone().expect("a size and time");
        let (_, tables_id) = bcpack_tables().unwrap();
        let key = super::super::dscache::Key::new(&id, 100, 88, 0, 16, 4 << 1, tables_id);
        cache.remove(&key);
        assert!(cache.insert(key.clone(), vec![0xee; 16].into()));
        cache.set_checking(true);
        out = [0; 16];
        let checked_result = execute(&r);
        cache.set_checking(false);
        assert_eq!(checked_result, Ok(()));
        assert_eq!((outcome(), out), (Some(b'C'), bc4_blocks()));
        assert!(counters.get(CACHE_CHECKED) > checked);
        assert!(counters.get(CACHE_MISMATCHES) > mismatches);
        assert!(cache.get(&key).is_none(), "dropped");
        // Decoded again and kept again; then served.
        assert_eq!(execute(&r), Ok(()));
        assert_eq!(outcome(), Some(b'M'));
        out = [0; 16];
        assert_eq!(execute(&r), Ok(()));
        assert_eq!((outcome(), out), (Some(b'H'), bc4_blocks()));

        // mac: a miss into a page list keeps what it decoded, on both page
        // paths: in place through a window (the bytes copied from the pages
        // themselves) and through a buffer. Another file: its own keys.
        let (_dir2, file2) = file_with(&contents);
        // SAFETY: a file object we created and still hold.
        let id2 = unsafe { &*file2.cast::<Instance<File>>() }.state.cache.clone().expect("a size and time");
        let key2 = super::super::dscache::Key::new(&id2, 100, 88, 0, 16, 4 << 1, tables_id);
        // SAFETY: pages mapped read-write for the whole test.
        let window_bytes = || unsafe { std::slice::from_raw_parts_mut(first.cast::<u8>(), 16) };
        // SAFETY: as above, both pages.
        let buffer_bytes = || unsafe { std::slice::from_raw_parts_mut(shown.cast::<u8>().add(PAGE - 8), 16) };
        let in_window = request(4 << 1 | PAGE_DESTINATION, one.as_mut_ptr().cast(), 16, file2, 100, 88);
        let mut in_buffer = request(4 << 1 | PAGE_DESTINATION, two.as_mut_ptr().cast(), 16, file2, 100, 88);
        in_buffer.page_offset = (PAGE - 8) as u64;
        window_bytes().fill(0);
        assert_eq!(execute(&in_window), Ok(()));
        assert_eq!((outcome(), &*window_bytes()), (Some(b'M'), &bc4_blocks()[..]));
        assert_eq!(cache.get(&key2).as_deref(), Some(&bc4_blocks()[..]), "kept as decoded (in place)");
        cache.remove(&key2);
        buffer_bytes().fill(0);
        assert_eq!(execute(&in_buffer), Ok(()));
        assert_eq!((outcome(), &*buffer_bytes()), (Some(b'M'), &bc4_blocks()[..]));
        assert_eq!(cache.get(&key2).as_deref(), Some(&bc4_blocks()[..]), "kept as decoded (through a buffer)");

        // mac: check mode on a page list: the decode goes to the pages, a
        // cached result that differs is counted and dropped (in place), and
        // one that matches stays (through a buffer).
        let (checked, mismatches) = (counters.get(CACHE_CHECKED), counters.get(CACHE_MISMATCHES));
        cache.remove(&key2);
        assert!(cache.insert(key2.clone(), vec![0xee; 16].into()));
        window_bytes().fill(0);
        buffer_bytes().fill(0);
        cache.set_checking(true);
        let wrong = (execute(&in_window), outcome(), cache.get(&key2).is_none());
        let kept_again = (execute(&in_buffer), outcome());
        let mismatches_then = counters.get(CACHE_MISMATCHES);
        let right = (execute(&in_window), outcome(), cache.get(&key2).is_some());
        cache.set_checking(false);
        assert_eq!(wrong, (Ok(()), Some(b'C'), true), "a wrong entry: checked, dropped");
        assert!(mismatches_then > mismatches);
        assert_eq!(kept_again, (Ok(()), Some(b'M')));
        assert_eq!(right, (Ok(()), Some(b'C'), true), "a right entry: checked, kept");
        assert!(counters.get(CACHE_CHECKED) >= checked + 2);
        assert_eq!((&*window_bytes(), &*buffer_bytes()), (&bc4_blocks()[..], &bc4_blocks()[..]));

        // mac: the page list read again after the write (detection only). A
        // list left alone gives the verdict "same"; one the title changed
        // after the write is counted, apart for hits and decodes.
        use gdk_gpu::diag_ds::{CACHE, CACHE_LIST_CHANGED_DECODE, CACHE_LIST_CHANGED_HIT};
        assert_eq!(list_difference(&[5, 6, 7], &[5, 6, 7]), None);
        assert_eq!(list_difference(&[5, 6, 7, 8], &[5, 9, 7, 1]), Some((2, 1)));
        LIST_CHANGED.with(|l| l.set(None));
        assert_eq!(execute(&in_window), Ok(()));
        assert_eq!((outcome(), LIST_CHANGED.with(|l| l.get())), (Some(b'H'), Some(0)));
        let (on_hits, on_decodes) = (CACHE.get(CACHE_LIST_CHANGED_HIT), CACHE.get(CACHE_LIST_CHANGED_DECODE));
        let list = in_window.destination.cast::<usize>();
        // SAFETY: the request's one-entry page list (`one`), alive here.
        let page = unsafe { list.replace(two[0]) };
        check_list(&in_window, 16, true);
        assert_eq!(LIST_CHANGED.with(|l| l.get()), Some(1));
        check_list(&in_window, 16, false);
        // SAFETY: as above.
        unsafe { list.write(page) };
        assert!(CACHE.get(CACHE_LIST_CHANGED_HIT) > on_hits);
        assert!(CACHE.get(CACHE_LIST_CHANGED_DECODE) > on_decodes);
        // An address destination has no list: no verdict.
        LIST_CHANGED.with(|l| l.set(None));
        assert_eq!(execute(&r), Ok(()));
        assert_eq!(LIST_CHANGED.with(|l| l.get()), None);
    }

    /// mac: the tests that turn the cache's process-wide switches (check
    /// mode, zlib-only caching) run one at a time.
    fn cache_switches() -> MutexGuard<'static, ()> {
        static SWITCHES: Mutex<()> = Mutex::new(());
        SWITCHES.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// mac: zlib-only requests in the in-memory cache
    /// (`MACBOX_DSTORAGE_MEMCACHE_ZLIB=1`, on in tests, with its default
    /// admission 2): a key's first request is inflated and not kept (first
    /// sight), its second keeps the inflate, its third is a hit; a hit
    /// writes it through the same paths as an inflate (an
    /// address; pages in place through a window; pages through a buffer),
    /// from a miss on either path; the page list is read again after a hit;
    /// check mode delivers the inflate and drops a cached result that
    /// differs; memory sources and streams that end short are not kept; with
    /// the switch off nothing zlib-only is looked up or kept. Requests run
    /// on this thread (`execute`), so the outcome is this thread's.
    #[test]
    fn memcache_zlib_only_requests() {
        use gdk_gpu::diag_ds::{
            CACHE_SEEN_KEYS, CACHE_ZLIB_CHECKED, CACHE_ZLIB_FIRST_SIGHT, CACHE_ZLIB_HIT_BYTES, CACHE_ZLIB_HITS,
            CACHE_ZLIB_MISMATCHES, CACHE_ZLIB_MISSES,
        };
        use super::super::dscache::Key;
        use crate::modules::xmem;
        let _switches = cache_switches();
        let cache = super::super::dscache::cache().expect("the cache is on in tests");
        assert!(cache.zlib(), "zlib-only caching is on in tests");
        let counters = cache.counters();
        let outcome = || CACHE_OUTCOME.with(|c| c.get());
        let plain = pattern(2 * PAGE + 100);
        let packed = miniz_oxide::deflate::compress_to_vec_zlib(&plain, 6);
        let mut contents = pattern(1000);
        contents.extend_from_slice(&packed);
        let (_dir, file) = file_with(&contents);
        // SAFETY: a file object we created and still hold.
        let id = unsafe { &*file.cast::<Instance<File>>() }.state.cache.clone().expect("a size and time");
        let key = Key::new(&id, 1000, packed.len() as u32, 0, plain.len() as u32, ZLIB, 0);
        assert!(key.zlib());

        // An address: the first request is inflated and not kept (first
        // sight), the second is a miss whose inflate is kept, the third a
        // hit with the same bytes.
        let mut out = vec![0u8; plain.len()];
        let r = request(ZLIB, out.as_mut_ptr().cast(), plain.len(), file, 1000, packed.len());
        let (hits, misses, hit_bytes) =
            (counters.get(CACHE_ZLIB_HITS), counters.get(CACHE_ZLIB_MISSES), counters.get(CACHE_ZLIB_HIT_BYTES));
        let first_sight = counters.get(CACHE_ZLIB_FIRST_SIGHT);
        assert_eq!(execute(&r), Ok(()));
        assert_eq!(outcome(), Some(b'S'));
        assert!(out == plain);
        assert!(cache.get(&key).is_none(), "first sight: not kept");
        assert!(counters.get(CACHE_ZLIB_FIRST_SIGHT) > first_sight);
        assert!(counters.get(CACHE_ZLIB_MISSES) > misses);
        assert!(counters.get(CACHE_SEEN_KEYS) > 0);
        out.fill(0);
        assert_eq!(execute(&r), Ok(()));
        assert_eq!(outcome(), Some(b'M'));
        assert!(out == plain);
        assert_eq!(cache.get(&key).as_deref(), Some(&plain[..]), "kept at the second request (an address)");
        out.fill(0);
        assert_eq!(execute(&r), Ok(()));
        assert_eq!(outcome(), Some(b'H'));
        assert!(out == plain);
        assert!(counters.get(CACHE_ZLIB_HITS) > hits);
        assert!(counters.get(CACHE_ZLIB_HIT_BYTES) >= hit_bytes + plain.len() as u64);
        // The same file range under BCPack options is another key.
        assert!(cache.get(&Key::new(&id, 1000, packed.len() as u32, 0, plain.len() as u32, ZLIB | 4 << 1, 0)).is_none());

        // Pages: one allocation's in order (in place through a window), and
        // pages of two (through a buffer), both from 50 bytes into the first.
        let allocate = |n: usize| {
            let (mut pages, mut given) = (vec![0usize; n], n);
            assert_eq!(xmem::XMemAllocatePhysicalPages(0, &mut given, pages.as_mut_ptr()), 1);
            pages
        };
        let view = |pages: &[usize]| {
            let at = xmem::XMemVirtualAlloc(std::ptr::null_mut(), 3 * PAGE, 0x2000 | 0x2040_0000, 0, 0x04);
            assert!(!at.is_null());
            assert_eq!(xmem::XMemMapPhysicalPages(at, 3, pages.as_ptr()), at);
            // SAFETY: three pages mapped read-write for the rest of the test.
            unsafe { std::slice::from_raw_parts_mut(at.cast::<u8>(), 3 * PAGE) }
        };
        let (b, c) = (allocate(2), allocate(1));
        let mut in_place = allocate(3);
        let mut scattered = vec![b[0], b[1], c[0]];
        let (window, buffer) = (view(&in_place), view(&scattered));
        let mut w = request(ZLIB | PAGE_DESTINATION, in_place.as_mut_ptr().cast(), plain.len(), file, 1000, packed.len());
        let mut s = request(ZLIB | PAGE_DESTINATION, scattered.as_mut_ptr().cast(), plain.len(), file, 1000, packed.len());
        w.page_offset = 50;
        s.page_offset = 50;
        let written = |v: &[u8]| v[..50].iter().all(|&x| x == 0) && v[50..50 + plain.len()] == plain[..];
        // Hits on both paths (the entry from the address's miss); the page
        // list read again after each, unchanged; reported for the title.
        for (r, v) in [(&w, &mut *window), (&s, &mut *buffer)] {
            v.fill(0);
            LIST_CHANGED.with(|l| l.set(None));
            let _ = xmem::take_reported();
            assert_eq!(execute(r), Ok(()));
            assert_eq!((outcome(), LIST_CHANGED.with(|l| l.get())), (Some(b'H'), Some(0)));
            assert!(written(v));
            assert!(!xmem::take_reported().is_empty());
        }
        // Misses on both paths keep what they inflated (the pages themselves
        // through a window; the buffer), and a hit serves it.
        for window_first in [true, false] {
            let (miss, hit) = if window_first { (&w, &s) } else { (&s, &w) };
            cache.remove(&key);
            window.fill(0);
            buffer.fill(0);
            assert_eq!(execute(miss), Ok(()));
            assert_eq!(outcome(), Some(b'M'));
            assert_eq!(cache.get(&key).as_deref(), Some(&plain[..]), "kept as inflated (pages)");
            assert_eq!(execute(hit), Ok(()));
            assert_eq!(outcome(), Some(b'H'));
            assert!(written(window) && written(buffer));
        }

        // Check mode: the inflate is delivered and compared; a cached result
        // that differs is counted and dropped (an address), one that
        // matches stays (pages through a buffer).
        let (checked, mismatches) = (counters.get(CACHE_ZLIB_CHECKED), counters.get(CACHE_ZLIB_MISMATCHES));
        cache.remove(&key);
        assert!(cache.insert(key.clone(), vec![0xee; plain.len()].into()));
        cache.set_checking(true);
        out.fill(0);
        let wrong = (execute(&r), outcome(), cache.get(&key).is_none(), out == plain);
        let kept_again = (execute(&r), outcome());
        buffer.fill(0);
        let right = (execute(&s), outcome(), cache.get(&key).is_some(), written(buffer));
        cache.set_checking(false);
        assert_eq!(wrong, (Ok(()), Some(b'C'), true, true), "a wrong entry: checked, dropped, the inflate delivered");
        assert_eq!(kept_again, (Ok(()), Some(b'M')));
        assert_eq!(right, (Ok(()), Some(b'C'), true, true), "a right entry: checked, kept");
        assert!(counters.get(CACHE_ZLIB_CHECKED) >= checked + 2);
        assert!(counters.get(CACHE_ZLIB_MISMATCHES) > mismatches);

        // A memory source is never looked up.
        let mut m_out = vec![0u8; plain.len()];
        let m = request(ZLIB | MEMORY_SOURCE, m_out.as_mut_ptr().cast(), plain.len(), packed.as_ptr().cast(), 0, packed.len());
        assert_eq!(execute(&m), Ok(()));
        assert_eq!(outcome(), Some(b'N'));
        assert!(m_out == plain);
        // A stream that ends short of its destination passes, unkept.
        let mut long = vec![0u8; plain.len() + 100];
        let l = request(ZLIB, long.as_mut_ptr().cast(), long.len(), file, 1000, packed.len());
        let long_key = Key::new(&id, 1000, packed.len() as u32, 0, long.len() as u32, ZLIB, 0);
        for expected in *b"SM" {
            assert_eq!(execute(&l), Ok(()));
            assert_eq!(outcome(), Some(expected));
            assert!(long[..plain.len()] == plain[..]);
            assert!(cache.get(&long_key).is_none(), "short: not kept");
        }

        // The switch off: a zlib-only request is neither looked up nor kept.
        let (_dir2, file2) = file_with(&contents);
        // SAFETY: a file object we created and still hold.
        let id2 = unsafe { &*file2.cast::<Instance<File>>() }.state.cache.clone().expect("a size and time");
        let key2 = Key::new(&id2, 1000, packed.len() as u32, 0, plain.len() as u32, ZLIB, 0);
        let r2 = request(ZLIB, out.as_mut_ptr().cast(), plain.len(), file2, 1000, packed.len());
        cache.set_zlib(false);
        let mut off = Vec::new();
        for _ in 0..2 {
            out.fill(0);
            CACHE_OUTCOME.with(|c| c.set(None));
            off.push((execute(&r2), outcome(), cache.get(&key2).is_none(), out == plain));
        }
        cache.set_zlib(true);
        assert_eq!(off, [(Ok(()), None, true, true); 2]);
        // On again: the same request is its first sight, a miss, then a hit.
        for expected in *b"SMH" {
            out.fill(0);
            assert_eq!(execute(&r2), Ok(()));
            assert_eq!((outcome(), out == plain), (Some(expected), true));
        }
    }

    #[test]
    fn a_closed_queue_completes_nothing() {
        let (_dir, file) = file_with(&pattern(64));
        let (queue, array) = (new_queue(0), status_array(1));
        let mut out = [0u8; 16];
        enqueue(queue, &request(0, out.as_mut_ptr().cast(), 16, file, 0, 16));
        enqueue_status(queue, array, 0);
        void(queue, 0x40);
        void(queue, 0x30);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(result(array, 0), E_PENDING);
        assert_eq!(out, [0; 16]);
    }

    #[test]
    fn physical_page_destinations() {
        use crate::modules::xmem;
        let mut pages = [0usize; 2];
        let mut n = 2;
        assert_eq!(
            xmem::XMemAllocatePhysicalPages(0, &mut n, pages.as_mut_ptr()),
            1
        );
        // Where the title would see them: a reservation of 64 KiB pages.
        let mapped = xmem::XMemVirtualAlloc(
            std::ptr::null_mut(),
            2 * PAGE,
            0x2000 | 0x2040_0000, // reserve, 64 KiB pages
            0,
            0x04,
        );
        assert!(!mapped.is_null());
        assert_eq!(
            xmem::XMemMapPhysicalPages(mapped, 2, pages.as_ptr()),
            mapped
        );

        let plain = pattern(100);
        let (queue, array) = (new_queue(1), status_array(1));
        let mut r = request(
            PAGE_DESTINATION | MEMORY_SOURCE,
            pages.as_mut_ptr().cast(),
            plain.len(),
            plain.as_ptr().cast(),
            0,
            plain.len(),
        );
        r.page_offset = (PAGE - 40) as u64; // across the page boundary
        enqueue(queue, &r);
        enqueue_status(queue, array, 0);
        void(queue, 0x30);
        assert_eq!(wait(array, 0), S_OK);
        // SAFETY: both pages are mapped read-write.
        let seen = unsafe { std::slice::from_raw_parts(mapped.cast::<u8>().add(PAGE - 40), 100) };
        assert_eq!(seen, plain);
    }
    #[test]
    fn a_page_list_filled_after_its_request_starts() {
        use crate::modules::xmem;
        let (mut given, mut page) = (1usize, [0usize; 1]);
        assert_eq!(
            xmem::XMemAllocatePhysicalPages(0, &mut given, page.as_mut_ptr()),
            1
        );
        let mapped = xmem::XMemVirtualAlloc(
            std::ptr::null_mut(),
            PAGE,
            0x2000 | 0x2040_0000, // reserve, 64 KiB pages
            0,
            0x04,
        );
        assert!(!mapped.is_null());
        assert_eq!(xmem::XMemMapPhysicalPages(mapped, 1, page.as_ptr()), mapped);

        // The title's list, still empty when the request is submitted.
        let list = Box::leak(Box::new([0usize; 1]));
        let at = std::ptr::from_mut(list) as usize;
        let plain = pattern(4096);
        let (queue, array) = (new_queue(1), status_array(1));
        let r = request(
            PAGE_DESTINATION | MEMORY_SOURCE,
            list.as_mut_ptr().cast(),
            plain.len(),
            plain.as_ptr().cast(),
            0,
            plain.len(),
        );
        let number = page[0];
        let filler = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(2));
            // SAFETY: the leaked list, alive for the whole test.
            unsafe { std::ptr::write_volatile(at as *mut usize, number) };
        });
        enqueue(queue, &r);
        enqueue_status(queue, array, 0);
        void(queue, 0x30);
        assert_eq!(wait(array, 0), S_OK);
        filler.join().unwrap();
        // SAFETY: the page is mapped read-write.
        let seen = unsafe { std::slice::from_raw_parts(mapped.cast::<u8>(), plain.len()) };
        assert_eq!(seen, plain);
    }

    #[test]
    fn a_page_list_never_filled_fails_its_request() {
        let list = [0usize; 1];
        let plain = pattern(4096);
        let (queue, array) = (new_queue(1), status_array(1));
        let r = request(
            PAGE_DESTINATION | MEMORY_SOURCE,
            list.as_ptr().cast_mut().cast(),
            plain.len(),
            plain.as_ptr().cast(),
            0,
            plain.len(),
        );
        enqueue(queue, &r);
        enqueue_status(queue, array, 0);
        void(queue, 0x30);
        assert_eq!(wait(array, 0), E_INVALIDARG);
    }
    #[test]
    fn a_queue_that_submits_itself_holds_reads_into_pages() {
        let mut l = lanes(STAGING);
        l.lanes.insert(0, Lane::new(0, 64));
        let array = status_array(1).cast::<Instance<StatusArray>>();
        read(&mut l, 0, PAGE_DESTINATION, 16);
        read(&mut l, 0, 0, 16);
        add_ref_instance(array);
        l.lanes.get_mut(&0).unwrap().unsubmitted.push(Command::Status(Status { array, index: 0, since: 0 }));
        l.submit_as(0, false);
        // Only the plain read starts; the status waits behind the held one.
        let plain = l.start().unwrap();
        assert_eq!(plain.request.options, 0);
        assert!(l.start().is_none());
        l.finish(&plain, Ok(()));
        assert_eq!(l.lanes[&0].held.len(), 2);
        l.submit(0);
        let paged = l.start().unwrap();
        assert_eq!(paged.request.options, PAGE_DESTINATION);
        assert!(l.lanes[&0].held.is_empty());
        assert!(!l.lanes[&0].statuses.is_empty());
        l.finish(&paged, Ok(()));
        assert!(l.lanes[&0].statuses.is_empty());
    }

    /// The sequence of macOS Metal port f28024f6's test (their issue
    ///): two auto-submits hold a page read and two status entries
    /// while plain reads queued later run, one of them failing.
    /// Reads by (sequence number, size) in start order, the two status
    /// results, and [`Lanes::overtaken`].
    type Outcome = (Vec<(u64, u32)>, (HRESULT, HRESULT), [u64; 3]);

    fn held_auto_submits(ordered: bool) -> Outcome {
        let mut l = lanes(STAGING);
        l.ordered = ordered;
        l.lanes.insert(0, Lane::new(0, 64));
        let array = status_array(2).cast::<Instance<StatusArray>>();
        let status = |index| {
            add_ref_instance(array);
            // SAFETY: an array we created.
            unsafe { (*array).state.entries[index as usize].store(E_PENDING, Ordering::Release) };
            Command::Status(Status { array, index, since: 0 })
        };
        let results = || (result(array.cast(), 0), result(array.cast(), 1));
        let mut started = Vec::new();
        // Batch 1 submits itself: a page read and status 0 are held, plain
        // read A runs.
        read(&mut l, 0, PAGE_DESTINATION, 16);
        read(&mut l, 0, 0, 16);
        l.lanes.get_mut(&0).unwrap().unsubmitted.push(status(0));
        l.submit_as(0, false);
        let a = l.start().unwrap();
        started.push((a.seq, a.request.destination_size));
        l.finish(&a, Ok(()));
        assert_eq!(result(array.cast(), 0), E_PENDING);
        // Batch 2 submits itself before the title's Submit: plain read B
        // runs and fails, status 1 is held, plain read C waits.
        read(&mut l, 0, 0, 32);
        l.lanes.get_mut(&0).unwrap().unsubmitted.push(status(1));
        read(&mut l, 0, 0, 64);
        l.submit_as(0, false);
        let b = l.start().unwrap();
        started.push((b.seq, b.request.destination_size));
        l.finish(&b, Err(INVALID_DATA));
        assert_eq!(results(), (E_PENDING, E_PENDING));
        // The title's Submit; then every read runs.
        l.submit(0);
        while let Some(job) = l.start() {
            started.push((job.seq, job.request.destination_size));
            l.finish(&job, Ok(()));
        }
        (started, results(), l.overtaken)
    }

    /// mac: with `MACBOX_DSTORAGE_ORDER=1` (macOS Metal port
    /// f28024f6), the held page read starts ahead of plain read C, queued
    /// after it, and each status entry reports its own segment: status 0
    /// `S_OK`, status 1 plain read B's failure.
    #[test]
    fn held_auto_submits_keep_sequence_order_status_boundaries_and_errors() {
        let (started, results, overtaken) = held_auto_submits(true);
        // Sequence numbers in enqueue order: page 0, A 1, status 0 2, B 3,
        // status 1 4, C 5.
        assert_eq!(started, [(1, 16), (3, 32), (0, 16), (5, 64)]);
        assert_eq!(results, (S_OK, INVALID_DATA), "status 0 must not take segment 1's failure");
        // One Submit released one read and two status entries held behind
        // later reads.
        assert_eq!(overtaken, [1, 1, 2]);
    }

    /// mac: without the switch (as before), the held page read and status
    /// entries are numbered at the Submit: the page read starts after
    /// plain read C, and status 0 reports read B's failure while status 1,
    /// whose segment it is, reports `S_OK`. The counters see the same.
    #[test]
    fn held_auto_submits_go_behind_later_reads_without_the_switch() {
        let (started, results, overtaken) = held_auto_submits(false);
        assert_eq!(started, [(0, 16), (1, 32), (2, 64), (3, 16)]);
        assert_eq!(results, (INVALID_DATA, S_OK));
        assert_eq!(overtaken, [1, 1, 2]);
    }

    #[test]
    fn a_page_list_the_title_changes_before_its_submit() {
        use crate::modules::xmem;
        let (mut given, mut pages) = (2usize, [0usize; 2]);
        assert_eq!(
            xmem::XMemAllocatePhysicalPages(0, &mut given, pages.as_mut_ptr()),
            1
        );
        let mapped = xmem::XMemVirtualAlloc(
            std::ptr::null_mut(),
            2 * PAGE,
            0x2000 | 0x2040_0000, // reserve, 64 KiB pages
            0,
            0x04,
        );
        assert!(!mapped.is_null());
        assert_eq!(xmem::XMemMapPhysicalPages(mapped, 2, pages.as_ptr()), mapped);
        // The title's page table: still the page's previous owner when the
        // request is enqueued, the right page by its Submit.
        let mut list = [pages[0]];
        let plain = pattern(4096);
        let create: extern "system" fn(*mut c_void, *const QueueDesc, *const Guid, Out) -> HRESULT =
            call(factory(), 0x50);
        let desc = QueueDesc {
            source_type: 0,
            capacity: 4,
            priority: 1,
            name: c"pages".as_ptr(),
            options: 1,
        };
        let mut queue = std::ptr::null_mut();
        assert_eq!(create(factory(), &desc, std::ptr::null(), &mut queue), S_OK);
        let array = status_array(1);
        let r = request(
            PAGE_DESTINATION | MEMORY_SOURCE,
            list.as_mut_ptr().cast(),
            plain.len(),
            plain.as_ptr().cast(),
            0,
            plain.len(),
        );
        enqueue(queue, &r);
        let mut out = [0u8; 16];
        enqueue(queue, &request(MEMORY_SOURCE, out.as_mut_ptr().cast(), 16, plain.as_ptr().cast(), 0, 16));
        // Half of four: the queue submitted itself. Time for a read started
        // then to land in the old page.
        std::thread::sleep(std::time::Duration::from_millis(50));
        // SAFETY: the list outlives the request, which reads it when it runs.
        unsafe { std::ptr::write_volatile(list.as_mut_ptr(), pages[1]) };
        enqueue_status(queue, array, 0);
        void(queue, 0x30);
        assert_eq!(wait(array, 0), S_OK);
        assert_eq!(out, plain[..16]);
        // SAFETY: both pages are mapped read-write.
        let (first, second) = unsafe {
            (
                std::slice::from_raw_parts(mapped.cast::<u8>(), plain.len()),
                std::slice::from_raw_parts(mapped.cast::<u8>().add(PAGE), plain.len()),
            )
        };
        assert_eq!(second, plain);
        assert!(first.iter().all(|&b| b == 0), "the old page was written");
    }

    #[test]
    fn zlib_into_pages_in_place_and_across_allocations() {
        use crate::modules::xmem;
        let allocate = |n: usize| {
            let (mut pages, mut given) = (vec![0usize; n], n);
            assert_eq!(
                xmem::XMemAllocatePhysicalPages(0, &mut given, pages.as_mut_ptr()),
                1
            );
            pages
        };
        let (a, b) = (allocate(3), allocate(1));
        let plain = pattern(2 * PAGE + 100);
        let packed = miniz_oxide::deflate::compress_to_vec_zlib(&plain, 6);
        // One allocation's pages in order (one window), then pages of two
        // (through a buffer), both from 50 bytes into the first.
        let mut destinations = [a.clone(), vec![a[0], a[1], b[0]]];
        let (queue, array) = (new_queue(1), status_array(1));
        for pages in &mut destinations {
            let mut r = request(
                ZLIB | PAGE_DESTINATION | MEMORY_SOURCE,
                pages.as_mut_ptr().cast(),
                plain.len(),
                packed.as_ptr().cast(),
                0,
                packed.len(),
            );
            r.page_offset = 50;
            enqueue(queue, &r);
        }
        enqueue_status(queue, array, 0);
        void(queue, 0x30);
        assert_eq!(wait(array, 0), S_OK);
        for pages in &destinations {
            let mapped = xmem::XMemVirtualAlloc(
                std::ptr::null_mut(),
                3 * PAGE,
                0x2000 | 0x2040_0000, // reserve, 64 KiB pages
                0,
                0x04,
            );
            assert!(!mapped.is_null());
            assert_eq!(
                xmem::XMemMapPhysicalPages(mapped, 3, pages.as_ptr()),
                mapped
            );
            // SAFETY: all three pages are mapped read-write.
            let seen = unsafe { std::slice::from_raw_parts(mapped.cast::<u8>(), 3 * PAGE) };
            assert!(seen[..50].iter().all(|&b| b == 0));
            assert_eq!(seen[50..50 + plain.len()], plain);
            assert_eq!(
                xmem::XMemMapPhysicalPages(mapped, 3, std::ptr::null()),
                mapped
            );
        }
        assert_eq!(xmem::XMemFreePhysicalPages(3, a.as_ptr()), 1);
        assert_eq!(xmem::XMemFreePhysicalPages(1, b.as_ptr()), 1);
    }
}
