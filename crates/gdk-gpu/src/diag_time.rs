//! mac: stopwatch timers for the diagnostic build (`MACBOX_METAL_STATS=1`).
//!
//! A fixed set of named slots, each with the summed time, the number of
//! timed calls and the longest single one (since the last frame and since
//! the last 5-second line). A slot is timed by reading a clock on entry and
//! exit (`let _t = diag_time::scope(Slot::X);`), or given a duration
//! measured elsewhere ([`since`], [`add_ticks`]). Nothing here suspends a
//! thread, takes a lock or allocates on the timed paths.
//!
//! Cost: with `MACBOX_METAL_STATS` unset (or `MACBOX_DIAG_TIMERS=0`) a scope
//! is one relaxed atomic load and no clock read. With it set, two `rdtsc`
//! reads (on x86-64, also under Rosetta: not Wine's clock, which is a call
//! into its Unix side) and two to four relaxed atomic operations on the
//! slot's own cache line. Ticks are turned into time only when a line is
//! written, by the ratio of ticks to `Instant` since the timers started.
//!
//! Slots overlap: a call may sit inside another timed call (on the same
//! thread, or a lock wait inside anything). A name `a.b` is a strict
//! sub-part of slot `a` (it is measured inside it on the same thread);
//! `lock.*` slots are contended waits only (a free lock is taken with a
//! `try_lock` and not timed) and can lie inside any other slot. Sums are of
//! all threads, so a slot can exceed the frame's time.
//!
//! The "metal long frame" line (`crate::metal`) appends, per slot whose
//! time in that frame is at least 1 ms, `t.<name>=<ms>(n=<calls>,max=<ms>)`;
//! the 5-second "metal diag timers" line gives per-frame averages and the
//! window's longest call for every slot that ran.

use std::sync::atomic::{AtomicU8, AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, MutexGuard, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard, TryLockError};
use std::time::Instant;

macro_rules! slots {
    ($($slot:ident = $name:literal, $doc:literal;)*) => {
        /// A timed place (see the module text for overlaps).
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        #[repr(usize)]
        pub enum Slot {
            $(#[doc = $doc] $slot,)*
        }
        /// The slots' names, in [`Slot`] order.
        pub const NAMES: &[&str] = &[$($name,)*];
        /// Every slot, in order.
        const ALL: &[Slot] = &[$(Slot::$slot,)*];
    };
}

slots! {
    // Queue calls of the title (its threads).
    QExecute = "q.execute", "ExecuteCommandLists(X), whole, on the title's thread";
    QExecuteUpload = "q.execute.upload", "the viewed-texture uploads in ExecuteCommandLists, with the wait for their lock";
    // mac: the upload pass's parts (`crate::metal::texture`: the frame's full refresh and the mid-frame one of
    // newly bound textures). `detile.*` are summed over the pool's threads, so they can exceed `detile`.
    QExecuteUploadScan = "q.execute.upload.scan", "the full refresh walking VIEWED: a clean-bit poll per viewed texture, picking the ones to visit";
    QExecuteUploadDetach = "q.execute.upload.detach", "dropping the write trackers of textures no longer viewed (every 8th frame)";
    QExecuteUploadTrack = "q.execute.upload.track", "deciding per visited texture: filter, attach trackers to new ones, checksum the untracked";
    QExecuteUploadTrackAttach = "q.execute.upload.track.attach", "the batched attach of write trackers to textures seen for the first time (track_many)";
    // mac: `MACBOX_DIAG_UPLOAD_PROBES=1` only (`crate::diag_ds::probes_on`): the two probes of new textures, inside
    // `track` in the batched pass (once per pass), in `take` for a pass of one texture.
    QExecuteUploadProbeTracked = "q.execute.upload.probe.tracked", "MACBOX_DIAG_UPLOAD_PROBES: asking whether new textures' pages were watched already (the guard lock as reader; n = passes with new textures)";
    QExecuteUploadProbeLead = "q.execute.upload.probe.lead", "MACBOX_DIAG_UPLOAD_PROBES: looking up DirectStorage's last write over new textures' pages, and keeping the leads (two mutexes; n = passes with new textures)";
    // mac: the churn probes (the same switch). `again` is NOT inside `q.execute.upload`: it runs where a texture's last
    // resource is released (`forget_at`) and where a host texture is made (inside `tex.make`'s caller, `tex.lookup`).
    // `seen` is inside `detile.copy`, on the pool's threads (summed).
    QExecuteUploadProbeAgain = "q.execute.upload.probe.again", "MACBOX_DIAG_UPLOAD_PROBES: the table of forgotten textures: noting a forgotten one with its uploaded hashes (n = forget_at calls that dropped textures) and classing a newly made one (n = textures made); its mutex, wait included";
    QExecuteUploadProbeSeen = "q.execute.upload.probe.seen", "MACBOX_DIAG_UPLOAD_PROBES: content seen before: hashing a subresource or row band the pass had no hash for (n = hashes) and asking the set of uploaded content once per texture with uploads (its mutex, wait included); pool threads summed";
    QExecuteUploadTrackSum = "q.execute.upload.track.sum", "the sampled checksum of a texture of untracked memory (n = textures)";
    QExecuteUploadTake = "q.execute.upload.take", "taking the write watch's state: tracker locks, clean checks, take_many (its steps: watch.take_many.*)";
    QExecuteUploadDetile = "q.execute.upload.detile", "the detile phase, wall time on the title's thread (pool dispatch and the recording included)";
    QExecuteUploadDetileVerify = "q.execute.upload.detile.verify", "a re-upload hashing its written pages against the last upload (the false-dirty check; n = textures, pool threads summed)";
    QExecuteUploadDetileCopy = "q.execute.upload.detile.copy", "a texture with something to upload: reading, hashing whole subresources, detiling into staging (n = textures, pool threads summed)";
    QExecuteUploadRecord = "q.execute.upload.record", "recording the upload commands into the stream (the bridge call itself is sw.uploads, on the submit worker)";
    QExecuteUploadLate = "q.execute.upload.late", "the descriptor heaps' late entries (take_late)";
    WatchTakeCollect = "watch.take_many.collect", "take_many: collecting each tracker's changed pages";
    WatchTakeSort = "watch.take_many.sort", "take_many: sorting and joining the pages";
    WatchTakeRead = "watch.take_many.read", "take_many: the pass under the guard lock as reader (pages still guarded: taken without a protection call)";
    WatchTakeAsk = "watch.take_many.ask", "take_many: asking the system about pages of unknown protection";
    WatchTakeProtect = "watch.take_many.protect", "take_many: guarding pages again (protection calls, per stripe)";
    WatchTakeSplit = "watch.take_many.split", "take_many: splitting the taken pages into each request's runs";
    WatchProbeLeadMap = "watch.probe.lead_map", "MACBOX_DIAG_UPLOAD_PROBES: the write-time table following a map, unmap or alias of title memory (its mutex, wait included; on the mapping thread)";
    QExecutePump = "q.execute.pump", "the pump in ExecuteCommandLists: resolving segments and queueing batches";
    QPresent = "q.present", "PresentX, whole, on the title's thread, until the present job is queued";
    QPresentCapWait = "q.present.cap_wait", "PresentX waiting while two presents are queued";
    QPresentRefit = "q.present.refit", "PresentX presenting itself (layer attach or refit): flush, reap, present";
    QSignal = "q.signal", "a queue's Signal";
    QWait = "q.wait", "a queue's fence Wait";
    QRunReady = "q.run_ready", "run_ready: pay finished work and pump (PresentX, a fence's CPU Signal)";
    QFlush = "q.flush_submits", "a thread waiting until the submit worker has committed everything queued";
    QPageMappings = "q.page_mappings", "CopyPageMappings(Batch)X";
    QPay = "q.pay", "paying what a finished serial owes (texbacks, writes, fence values), any thread";
    // Fences and frame pacing.
    FencePoll = "fence.poll", "ID3D12Fence::GetCompletedValue (its pump of held work)";
    FenceSetEvent = "fence.set_event", "ID3D12Fence::SetEventOnCompletion";
    TitleWaitGpu = "title.wait_gpu", "time an event from SetEventOnCompletion stayed unset (counted when set): an upper bound of the title's GPU waits";
    TitleFrameWait = "title.frame_wait", "the frame-event wait (device 0x280), a sleep to the next tick";
    // Command-list recording (title threads).
    ListDraw = "list.draw", "DrawInstanced, DrawIndexedInstanced, DispatchMesh";
    ListDispatch = "list.dispatch", "Dispatch(X)";
    ListIndirect = "list.indirect", "ExecuteIndirect";
    ListCopy = "list.copy", "CopyBufferRegion, CopyMemoryX, CopyTextureRegion(X), CopyResource(X), ResolveSubresource";
    ListClear = "list.clear", "ClearRenderTargetView, ClearDepthStencilView, ClearUnorderedAccessView*";
    ListBarrier = "list.barrier", "ResourceBarrier";
    ListBind = "list.bind", "SetDescriptorHeaps and root tables and root views";
    ListTargets = "list.targets", "OMSetRenderTargets";
    ListClose = "list.close", "a command list's Close";
    ListReset = "list.reset", "a command list's Reset(X)";
    ListUpscale = "list.upscale", "recorded spatial or temporal upscales";
    // Device calls: creation and release.
    DevCreateResource = "dev.create_resource", "CreateCommitted/Placed/AtAddress resources";
    DevCreateHeap = "dev.create_heap", "CreateHeap";
    DevCreateDescHeap = "dev.create_desc_heap", "CreateDescriptorHeap";
    DevCreateView = "dev.create_view", "Create CBV/SRV/UAV/RTV/DSV/sampler (also placed ones)";
    DevCopyDescriptors = "dev.copy_descriptors", "CopyDescriptors(Simple)";
    DevCreatePso = "dev.create_pso", "Create graphics/compute/stream pipeline states";
    DevCreateList = "dev.create_list", "CreateCommandList(X) and CreateCommandAllocator";
    DevReleaseResource = "dev.release_resource", "a resource's or heap's Release (its drop when the last)";
    DevReleaseOther = "dev.release_other", "a pipeline's or descriptor heap's Release";
    PsoWait = "pso.wait", "a draw or dispatch waiting for an unfinished pipeline (its frame budget)";
    // Metal objects through the bridge (any thread).
    BridgeTexture = "bridge.texture", "new MTLTexture";
    BridgeView = "bridge.view", "new texture view or typed buffer view";
    BridgeWrap = "bridge.wrap", "wrapping memory as an MTLBuffer";
    BridgeNewBuffer = "bridge.new_buffer", "new shared MTLBuffer";
    BridgeRelease = "bridge.release", "releasing a bridge handle";
    BridgePipeline = "bridge.pipeline", "making a compute or render pipeline (convert and build)";
    TexLookup = "tex.lookup", "finding the Metal texture of a title texture (texture(), texture_as(); makes it on first use)";
    TexMake = "tex.make", "making the Metal texture of a title texture (first use or more usage)";
    // Title memory under Metal.
    MemWrap = "mem.wrap", "wrapping committed title memory (metal::memory::wrap)";
    MemWrapSlice = "mem.wrap_slice", "wrapping a slice of a physical heap";
    MemUnwrap = "mem.unwrap", "unwrapping title memory before it is freed (metal_memory_unmapping)";
    MemUnwrapDeferred = "mem.unwrap_deferred", "unwrapping physical views with a deferred GPU wait";
    MemTranslateSlow = "mem.translate_slow", "a translate missing the thread's wrap cache (WRAPS read, spans)";
    MemEvictSpans = "mem.evict_spans", "evicting cold spans (under BUILDING.write)";
    MemEvictSpansSelect = "mem.evict_spans.select", "mem.evict_spans choosing candidates (SPANS.read, a snapshot)";
    MemEvictSpansSelectWait = "mem.evict_spans.select.lock_wait", "mem.evict_spans.select taking SPANS.read (wait included; ~0 when free)";
    MemEvictSpansSelectSnap = "mem.evict_spans.select.snap", "mem.evict_spans.select copying every span's key and age under SPANS.read";
    MemEvictSpansSelectPick = "mem.evict_spans.select.pick", "mem.evict_spans.select sorting the copy and picking (still under SPANS.read)";
    MemEvictSpansLocked = "mem.evict_spans.locked", "mem.evict_spans under BUILDING.write and SPANS.write (their waits included): removing spans, wrap_gone";
    MemEvictSpansLockedBuildingWait = "mem.evict_spans.locked.building_wait", "mem.evict_spans.locked taking BUILDING.write (wait included; ~0 when free)";
    MemEvictSpansLockedSpansWait = "mem.evict_spans.locked.spans_wait", "mem.evict_spans.locked taking SPANS.write under BUILDING.write (wait included)";
    MemEvictSpansLockedHold = "mem.evict_spans.locked.hold", "mem.evict_spans.locked holding both locks: the candidates' loop and the new longest span";
    MemEvictSpansLockedLiveUses = "mem.evict_spans.locked.live_uses", "has_live_uses of a candidate, under both locks (n = candidates old enough)";
    MemEvictSpansLockedLiveUsesClone = "mem.evict_spans.locked.live_uses.clone", "has_live_uses copying the wrap's use list and the table of live heaps (two mutexes; n = candidates with uses)";
    MemEvictSpansLockedWrapGone = "mem.evict_spans.locked.wrap_gone", "wrap_gone of a removed span, under both locks (n = spans evicted)";
    MemEvictSpansLockedMax = "mem.evict_spans.locked.span_max", "finding the longest span left (a walk of SPANS, under both locks)";
    MemEvictSpansBury = "mem.evict_spans.bury", "mem.evict_spans burying views and wraps of removed spans";
    MemEvictSpansUnmap = "mem.evict_spans.unmap", "mem.evict_spans unmapping or deferring their page-table ids";
    Reap = "reap", "memory::reap once a frame (present path): evictions every 30th frame, the grave";
    ReapEvictTextures = "reap.evict_textures", "reap evicting unused textures (every 30th frame)";
    ReapEvictTexturesScan = "reap.evict_textures.scan", "summing live and unused bytes over every texture (each TEXTURES shard as reader)";
    ReapEvictTexturesCands = "reap.evict_textures.cands", "listing the unused textures old enough (a second walk, each shard as reader)";
    ReapEvictTexturesSort = "reap.evict_textures.sort", "sorting the candidates by last use, picking, sorting the picks by shard";
    ReapEvictTexturesRemove = "reap.evict_textures.remove", "removing the picks, shard by shard as writer (n = shards; waits included)";
    ReapEvictTexturesRemoveWait = "reap.evict_textures.remove.lock_wait", "reap.evict_textures.remove taking a TEXTURES shard as writer (wait included; ~0 when free)";
    ReapEvictTexturesIndex = "reap.evict_textures.index", "removing the picks from BY_MEMORY (its mutex, wait included)";
    ReapEvictTexturesDrop = "reap.evict_textures.drop", "dropping the evicted textures, no lock of ours held: their write trackers (the guard lock), burying handles and views";
    ReapRelease = "reap.release", "reap releasing the grave's handles and memory";
    PresentBridge = "present.bridge", "Metal::present: the bridge's present call (drawable, encode, commit), any thread";
    PresentReport = "present.report", "Metal::present after the bridge call: frame lines, timers, gap scan";
    SwPresentRelease = "sw.present.release", "a present job dropping its textures and waking PresentX";
    MemDetachView = "mem.detach_view", "metal_detach_view (xmem remaps)";
    GpuWaitSerial = "gpu.wait_serial", "a CPU wait for a Metal serial (unmaps, remaps, frees)";
    WatchRemapped = "watch.remapped", "title_memory_remapped (the write watch, as writer of the guard lock)";
    // XMem calls of the title.
    XmemValloc = "xmem.valloc", "XMemVirtualAlloc";
    XmemVfree = "xmem.vfree", "the title's VirtualFree (hooked)";
    XmemAllocDefault = "xmem.alloc_default", "XMemAllocDefault";
    XmemFreeDefault = "xmem.free_default", "XMemFreeDefault";
    XmemPhysAlloc = "xmem.phys_alloc", "XMemAllocatePhysicalPages";
    XmemPhysFree = "xmem.phys_free", "XMemFreePhysicalPages";
    XmemMap = "xmem.map", "XMemMapPhysicalPages (and each page of the Scatter form)";
    XmemMapAlias = "xmem.map_alias", "the GPU page-mapping copies' remaps (map_alias)";
    // DirectStorage.
    TitleWaitDs = "title.wait_ds", "time a DirectStorage status entry stayed pending from EnqueueStatus (counted when written): an upper bound of the title's streaming waits";
    DsEnqueue = "ds.enqueue", "EnqueueRequest/EnqueueStatus on the title's thread";
    DsEnqueueFullWait = "ds.enqueue.full_wait", "EnqueueRequest/Status blocked on a full queue";
    DsSubmit = "ds.submit", "a DirectStorage queue's Submit";
    DsClose = "ds.close", "closing a DirectStorage queue (waits for running reads)";
    DsWorker = "ds.worker", "a worker's whole request (read, inflate/unpack, write), off the title's threads";
    DsWorkerRead = "ds.worker.read", "a worker reading the source file";
    DsWorkerInflate = "ds.worker.inflate", "a worker inflating zlib data";
    DsWorkerBcpack = "ds.worker.bcpack", "a worker unpacking BCPack data";
    DsWorkerPages = "ds.worker.pages", "a worker finding or writing a request's physical pages (xmem table, GPU waits)";
    DsWorkerPagesLockWait = "ds.worker.pages.lock_wait", "ds.worker.pages taking PHYSICAL (wait included; ~0 when free)";
    DsWorkerPagesGpuWait = "ds.worker.pages.gpu_wait", "ds.worker.pages waiting for a Metal serial (pages unmapped from in-flight work)";
    DsWorkerPagesView = "ds.worker.pages.view", "ds.worker.pages mapping the section's view of the pages";
    DsWorkerPagesCopy = "ds.worker.pages.copy", "ds.worker.pages copying decoded bytes into the pages (requests not written in place)";
    DsWorkerReport = "ds.worker.report", "a worker telling title views where written pages show (PHYSICAL lookup, watch); after the decode for in-place requests";
    // After `ds.worker.report`: not one of the request split's parts ([`DS_PARTS`]).
    DsWorkerHash = "ds.worker.hash", "a worker hashing a request's bytes for the request log (MACBOX_DIAG_DS_HASH=1 only): a BCPack request's decoded bytes (outside ds.worker.bcpack), the bytes a cache hit delivered (outside ds.worker.cache.hit), and with MACBOX_DIAG_DS_ALL a zlib-only or plain request's";
    DsWorkerProbeWrote = "ds.worker.probe.wrote", "MACBOX_DIAG_UPLOAD_PROBES: a worker noting when it wrote title pages, for lead_ms (the write-time table's mutex, wait included; inside ds.worker.report for page destinations)";
    // mac: MACBOX_DSTORAGE_MEMCACHE=1 (gdk-hle's `dscache`): the in-memory cache of decoded BCPack results. Inside
    // `ds.worker`, outside its split ([`DS_PARTS`]) and outside `ds.worker.bcpack`.
    DsWorkerCacheLookup = "ds.worker.cache.lookup", "MACBOX_DSTORAGE_MEMCACHE: a worker looking a BCPack request up in the cache of decoded results (its mutex, wait included)";
    DsWorkerCacheHit = "ds.worker.cache.hit", "MACBOX_DSTORAGE_MEMCACHE: a worker copying a cached result into the destination (a hit; the page work around it is ds.worker.pages)";
    DsWorkerCacheKeep = "ds.worker.cache.keep", "MACBOX_DSTORAGE_MEMCACHE: a worker copying a miss's decoded result for the cache, then adding it (its mutex, evictions): two calls per kept result";
    DsWorkerCacheCheck = "ds.worker.cache.check", "MACBOX_DSTORAGE_MEMCACHE_CHECK: a worker comparing a hit's fresh decode with the cached bytes";
    DsWorkerListCheck = "ds.worker.list_check", "MACBOX_DSTORAGE_MEMCACHE or MACBOX_DIAG_DS_REQUESTS: a page-list request noting the list it writes through (a copy per read of the list; inside ds.worker.pages for the first) and reading the title's list again after the write, to compare (detection only)";
    // Files.
    FileRead = "file.read", "the title's ReadFile";
    FileFread = "file.fread", "the title's fread";
    FileOpen = "file.open", "the title's CreateFile(W/A/2)";
    // Lock waits (contended only).
    LockQueueState = "lock.queue_state", "the Metal queues' held-work lock";
    LockUpload = "lock.upload", "the viewed-texture upload lock";
    LockSubmitQ = "lock.submit_q", "the submit worker's job queue lock";
    LockCompletion = "lock.completion", "the owed-serials lock";
    LockBuildingR = "lock.building_r", "BUILDING.read (batch building)";
    LockBuildingW = "lock.building_w", "BUILDING.write (wrap, unwrap, span eviction)";
    LockPresenting = "lock.presenting", "Metal::present's own lock (a refit present on a title thread against the submit worker's)";
    LockWrapsR = "lock.wraps_r", "WRAPS.read on a translate slow path";
    LockViewsR = "lock.views_r", "the descriptor views lock, as reader";
    LockViewsW = "lock.views_w", "the descriptor views lock, as writer";
    LockTexShardW = "lock.tex_shard_w", "a texture shard as writer (texture made)";
    LockXmemPhysical = "lock.xmem_physical", "XMem's physical-page table";
    LockDsLanes = "lock.ds_lanes", "DirectStorage's lanes (title enqueue/submit and its workers)";
    // Lock holds (every acquisition; with the timers on).
    HoldXmemPhysical = "hold.xmem_physical", "XMem's physical-page table (PHYSICAL) held, per acquisition, any holder";
    HoldXmemPhysicalMap = "hold.xmem_physical.map", "PHYSICAL held by XMemMapPhysicalPages(Scatter)";
    HoldXmemPhysicalMapUnmap = "hold.xmem_physical.map.unmap", "XMemMapPhysicalPages under PHYSICAL: unmapping what was there (Metal unwrap, Wine unmap, watch updates)";
    HoldXmemPhysicalMapWine = "hold.xmem_physical.map.wine_map", "XMemMapPhysicalPages under PHYSICAL: the Wine calls mapping the section (VirtualFree, MapViewOfFile3, commit; unmap on failure)";
    HoldXmemPhysicalMapAliasView = "hold.xmem_physical.map.alias_view", "XMemMapPhysicalPages under PHYSICAL: the Metal heap's alias_view of the range";
    HoldXmemPhysicalMapGpuWait = "hold.xmem_physical.map.gpu_wait", "XMemMapPhysicalPages under PHYSICAL: a wait for a Metal serial (pages unmapped from in-flight work)";
    HoldXmemPhysicalMapRemapped = "hold.xmem_physical.map.remapped", "XMemMapPhysicalPages under PHYSICAL: title_memory_remapped (guard lock as writer)";
    HoldXmemPhysicalMapAliased = "hold.xmem_physical.map.aliased", "XMemMapPhysicalPages under PHYSICAL: title_memory_aliased_many";
    HoldXmemPhysicalMapAlias = "hold.xmem_physical.map_alias", "PHYSICAL held by map_alias (the GPU's page-mapping copies)";
    HoldXmemPhysicalMapAliasUnmap = "hold.xmem_physical.map_alias.unmap", "map_alias under PHYSICAL: unmapping what was there";
    HoldXmemPhysicalMapAliasWine = "hold.xmem_physical.map_alias.wine_map", "map_alias under PHYSICAL: the Wine calls mapping the section";
    HoldXmemPhysicalMapAliasAliasView = "hold.xmem_physical.map_alias.alias_view", "map_alias under PHYSICAL: the Metal heap's alias_view";
    HoldXmemPhysicalMapAliasGpuWait = "hold.xmem_physical.map_alias.gpu_wait", "map_alias under PHYSICAL: a wait for a Metal serial";
    HoldXmemPhysicalMapAliasRemapped = "hold.xmem_physical.map_alias.remapped", "map_alias under PHYSICAL: title_memory_remapped";
    HoldXmemPhysicalMapAliasAliased = "hold.xmem_physical.map_alias.aliased", "map_alias under PHYSICAL: title_memory_aliased_many";
    HoldXmemPhysicalDs = "hold.xmem_physical.ds", "PHYSICAL held by DirectStorage's page lookups (runs, shown_at, unknown_pages)";
    HoldXmemPhysicalOther = "hold.xmem_physical.other", "PHYSICAL held by anything else (allocate, free, VirtualFree's unmap, lookups)";
    HoldGuardW = "hold.guard_w", "the write watch's guard lock held as writer, per acquisition";
    HoldGuardWRemapped = "hold.guard_w.remapped", "the guard lock held as writer by title_memory_remapped";
    HoldGuardWFault = "hold.guard_w.fault", "the guard lock held as writer by the write fault handler";
    HoldGuardWOther = "hold.guard_w.other", "the guard lock held as writer by any other site (the stats line's guard sites name them by line)";
    HoldGuardRLong = "hold.guard_r_long", "the guard lock held as reader for 1 ms or more (only those; MACBOX_NMT_COPIES=locks)";
    HoldViewsW = "hold.views_w", "the descriptor views lock held as writer, per acquisition";
    HoldViewsWRecord = "hold.views_w.record", "the views lock held as writer by record_entry (a new entry)";
    HoldViewsWRecordWrite = "hold.views_w.record.handle_write", "record_entry under the views lock: the unaligned write of the record into the descriptor slot (can fault into the write watch)";
    HoldViewsWRecordGrow = "hold.views_w.record.grow", "record_entry under the views lock: a push that grew views.list's capacity";
    HoldViewsWForget = "hold.views_w.forget", "the views lock held as writer by forget (a resource released)";
    HoldBuildingR = "hold.building_r", "BUILDING held as reader, per acquisition";
    HoldBuildingRPump = "hold.building_r.pump", "BUILDING held as reader by the queue's pump (segment resolve)";
    HoldBuildingRDescSync = "hold.building_r.desc_sync", "BUILDING held as reader by a descriptor heap's sync_changed";
    HoldBuildingRDescMirror = "hold.building_r.desc_mirror", "BUILDING held as reader by a descriptor heap's mirror (one slot)";
    HoldBuildingW = "hold.building_w", "BUILDING held as writer, per acquisition";
    HoldBuildingWEvict = "hold.building_w.evict_spans", "BUILDING held as writer by evict_cold_spans";
    HoldBuildingWWrap = "hold.building_w.wrap", "BUILDING held as writer by wrap / wrap_slice";
    HoldBuildingWUnwrap = "hold.building_w.unwrap", "BUILDING held as writer by unwrap";
    HoldBuildingWUnwrapDeferred = "hold.building_w.unwrap_deferred", "BUILDING held as writer by unwrap_deferred(_batch)";
    // The submit worker ("macbox metal submit").
    SwTake = "sw.take", "taking the next job once woken: merging batches, the 1 ms wait for a batch behind uploads";
    SwBatch = "sw.batch", "a batch job, whole";
    SwBatchCommit = "sw.batch.commit", "encoding and committing a batch through the bridge";
    SwBatchEmpty = "sw.batch.empty", "an empty batch: paying at once and pumping";
    SwUploads = "sw.uploads", "an uploads job (encode and commit)";
    SwSignal = "sw.signal", "a signal job";
    SwPresent = "sw.present", "a present job, whole (reap, the bridge's present, the frame lines)";
    SwSync = "sw.sync", "a flush job";
    // The completion thread ("macbox metal completion").
    CmpWork = "cmp.work", "the completion thread paying and pumping after a serial (not its waits)";
    CmpPoll = "cmp.poll", "the completion thread's held-work poll";
    // mac: appended so every older slot keeps its index and its place in the lines.
    // The phases of the long steps (`crate::diag_step` names them per slow step). Contended-wait slots
    // (`lock.*`, `*_wait`) read no clock when the lock is free.
    LockGuardW = "lock.guard_w", "the write watch's guard lock as writer, any taker (the fault handler too)";
    LockGuardR = "lock.guard_r", "the guard lock as reader (MACBOX_NMT_COPIES=locks)";
    LockBuildingWHandoff = "lock.building_w.handoff", "MACBOX_DIAG_BUILDING_HIST: of a contended BUILDING.write wait, from the lock's last release (any holder) to this writer's acquisition";
    WatchGuardsDrain = "watch.guards.drain", "taking the guard lock as writer: marking blocks faults opened under the lock (OPENED_UNDER_LOCK), any taker (MACBOX_DIAG_PHASES only)";
    WatchStripePageWait = "watch.stripe.page_wait", "a stripe's page lock (PAGE_LOCKS), any caller";
    WatchStripeGuard = "watch.stripe.guard", "under a stripe's page lock: the guard lock as writer again, picking the pages to open (wait included) (MACBOX_DIAG_PHASES only)";
    WatchProtect = "watch.protect", "one VirtualProtect of the write watch (n = calls), any caller (MACBOX_DIAG_PHASES only)";
    WatchDropMany = "watch.drop_many", "Tracked::drop_many, whole: dropping write trackers in one guard-lock hold, then opening freed pages";
    WatchDropManyGuards = "watch.drop_many.guards", "drop_many taking the guard lock as writer (wait and drain included) (MACBOX_DIAG_PHASES only)";
    WatchDropManyHolders = "watch.drop_many.holders", "drop_many under the guard lock: the holders walk and collect_unwatched (MACBOX_DIAG_PHASES only)";
    WatchDropManyStripes = "watch.drop_many.stripes", "drop_many opening freed pages per stripe (page lock, guard lock again, VirtualProtect) (MACBOX_DIAG_PHASES only)";
    WatchDropManyFree = "watch.drop_many.free", "drop_many dropping the trackers (dirty bits back to FREE_BITS) (MACBOX_DIAG_PHASES only)";
    WatchRemappedTexback = "watch.remapped.texback", "title_memory_remapped: texback::remapped (the copy-back tickets' mutex, wait included) (MACBOX_DIAG_PHASES only)";
    WatchRemappedRead = "watch.remapped.read", "title_memory_remapped: the check under the guard lock as reader (wait included; n = checks) (MACBOX_DIAG_PHASES only)";
    WatchRemappedFast = "watch.remapped.fast", "title_memory_remapped returning after the reader check (n = such returns; time = their checks) (MACBOX_DIAG_PHASES only)";
    WatchRemappedWrite = "watch.remapped.write", "title_memory_remapped taking the guard lock as writer (wait and drain included) (MACBOX_DIAG_PHASES only)";
    WatchRemappedMarks = "watch.remapped.marks", "title_memory_remapped under the guard lock as writer: marks, closes, alias links, the stripe mask (MACBOX_DIAG_PHASES only)";
    WatchRemappedOpen = "watch.remapped.open", "title_memory_remapped: open_ranges_with_mask (page locks, guard lock again, VirtualProtect) (MACBOX_DIAG_PHASES only)";
    WatchRemappedOrphans = "watch.remapped.orphans", "title_memory_remapped: opening orphaned alias pages per stripe (MACBOX_DIAG_PHASES only)";
    MemUnwrapDeferredBuildingWait = "mem.unwrap_deferred.building_wait", "unwrap_deferred(_batch) waiting for BUILDING.write (contended only)";
    MemUnwrapDeferredWrapsWait = "mem.unwrap_deferred.wraps_wait", "unwrap_deferred(_batch) waiting for WRAPS.write under BUILDING.write (contended only)";
    MemUnwrapDeferredRemove = "mem.unwrap_deferred.remove", "unwrap_deferred(_batch) under BUILDING.write and WRAPS.write: removing spans and wraps (SPANS.write, page table, wrap_gone) (MACBOX_DIAG_PHASES only)";
    MemUnwrapDeferredEmpty = "mem.unwrap_deferred.empty", "unwrap_deferred(_batch) takes of BUILDING.write that removed nothing (n; time = their removal step under both locks, with MACBOX_DIAG_PHASES; else 0)";
    MemUnwrapDeferredFinish = "mem.unwrap_deferred.finish", "unwrap_deferred(_batch) after BUILDING: the token, DEFERRED_IDS, burying (MACBOX_DIAG_PHASES only)";
    MemRemoveSpansWait = "mem.remove.spans_wait", "removing wraps: waiting for SPANS.write (contended only; any remover)";
    MemRemoveWrapGone = "mem.remove.wrap_gone", "removing wraps: descriptor::metal::wrap_gone per removed span or wrap (any remover) (MACBOX_DIAG_PHASES only)";
    MemWrapSliceWrapsWait = "mem.wrap_slice.wraps_wait", "wrap_slice's fast path waiting for WRAPS.write (contended only)";
    MemWrapSliceArrived = "mem.wrap_slice.arrived", "wrap_slice's fast path: descriptor::metal::wraps_arrived after the insert (MACBOX_DIAG_PHASES only)";
    MemWrapSliceSlow = "mem.wrap_slice.slow", "wrap_slice's slow path (an overlap): BUILDING.write, removal, the GPU wait (MACBOX_DIAG_PHASES only)";
    XmemUnmap = "xmem.unmap", "unmapping title views under PHYSICAL (map, map_alias, VirtualFree's), whole (MACBOX_DIAG_PHASES only)";
    XmemUnmapUnwrap = "xmem.unmap.unwrap", "xmem.unmap: the Metal unwrap of the views (unwrap_deferred_batch; metal_memory_unmapping) (MACBOX_DIAG_PHASES only)";
    XmemUnmapUntil = "xmem.unmap.until", "xmem.unmap: unmapped_until and shown bookkeeping per view (MACBOX_DIAG_PHASES only)";
    XmemUnmapDetach = "xmem.unmap.detach", "xmem.unmap: detaching direct views (mmap back to anonymous pages) (MACBOX_DIAG_PHASES only)";
    XmemUnmapRewrap = "xmem.unmap.rewrap", "xmem.unmap: wrapping the remnants again (physical_mapped_metal) (MACBOX_DIAG_PHASES only)";
    XmemUnmapRemapped = "xmem.unmap.remapped", "xmem.unmap: title_memory_remapped of the unmapped views (MACBOX_DIAG_PHASES only)";
    XmemUnmapWine = "xmem.unmap.wine", "xmem.unmap: Wine UnmapViewOfFile2 and mapping non-direct remnants again (MACBOX_DIAG_PHASES only)";
    XmemScatter = "xmem.scatter", "XMemMapPhysicalPagesScatter, whole (its entries are xmem.map calls; trace size = entries)";
    HoldXmemPhysicalMapWrap = "hold.xmem_physical.map.wrap", "XMemMapPhysicalPages under PHYSICAL: registering the view's Metal wrap (physical_mapped_metal) (MACBOX_DIAG_PHASES only)";
    HoldXmemPhysicalMapAliasWrap = "hold.xmem_physical.map_alias.wrap", "map_alias under PHYSICAL: registering the view's Metal wrap (MACBOX_DIAG_PHASES only)";
    DescStripeWait = "desc.stripe_wait", "a descriptor heap's slot stripe mutex under BUILDING.read (sync_changed, mirror; contended only)";
    SwBatchCommitLock = "sw.batch.commit.lock", "the bridge's submit waiting for its submit lock (held by another submit or a present; also the uploads' submits)";
    SwBatchCommitCbNew = "sw.batch.commit.cb_new", "the bridge's submit making command buffers (blocks at the queue's in-flight limit)";
    SwBatchCommitResLock = "sw.batch.commit.res_lock", "the bridge's submit waiting for the residency lock";
    SwBatchCommitResCommit = "sw.batch.commit.res_commit", "the bridge's submit committing residency changes (under the residency lock)";
    SwBatchCommitDraw = "sw.batch.commit.k_draw", "the bridge's submit encoding draws (each command to the next; encoder changes it caused included) (MACBOX_DIAG_PHASES only)";
    SwBatchCommitDispatch = "sw.batch.commit.k_dispatch", "the bridge's submit encoding dispatches and UAV clears (MACBOX_DIAG_PHASES only)";
    SwBatchCommitIndirect = "sw.batch.commit.k_indirect", "the bridge's submit encoding indirect commands (MACBOX_DIAG_PHASES only)";
    SwBatchCommitCopy = "sw.batch.commit.k_copy", "the bridge's submit encoding copies, fills, uploads, downloads, resolves, depth syncs (MACBOX_DIAG_PHASES only)";
    SwBatchCommitPass = "sw.batch.commit.k_pass", "the bridge's submit beginning and ending render passes (MACBOX_DIAG_PHASES only)";
    SwBatchCommitState = "sw.batch.commit.k_state", "the bridge's submit encoding state (pipelines, raster, viewports, arguments, barriers) (MACBOX_DIAG_PHASES only)";
    SwBatchCommitUpscale = "sw.batch.commit.k_upscale", "the bridge's submit encoding MetalFX upscales and frame interpolation (MACBOX_DIAG_PHASES only)";
    SwBatchCommitCbCommit = "sw.batch.commit.cb_commit", "the bridge's submit committing command buffers";
    PresentBridgeLock = "present.bridge.lock", "the bridge's present waiting for the submit lock (a submit encoding meanwhile)";
    PresentBridgeDrawable = "present.bridge.drawable", "the bridge's present in nextDrawable";
    PresentBridgeCbNew = "present.bridge.cb_new", "the bridge's present making command buffers (the queue's in-flight limit)";
    PresentBridgeResLock = "present.bridge.res_lock", "the bridge's present waiting for the residency lock";
    PresentBridgeResCommit = "present.bridge.res_commit", "the bridge's present committing residency changes";
    PresentBridgeMfx = "present.bridge.mfx", "the bridge's present encoding MetalFX frame generation";
    PresentBridgeCbCommit = "present.bridge.cb_commit", "the bridge's present committing command buffers";
    QExecuteUploadProbeRecord = "q.execute.upload.probe.record", "MACBOX_DIAG_UPLOAD_PROBES + MACBOX_DIAG_UPLOAD_LOG: making and queueing one uploaded texture's record (BY_MEMORY mutex, the ranges' mutex for a first upload; n = records; pool threads summed)";
    // mac: appended last, so every earlier slot keeps its index.
    QExecuteUploadProbeHash = "q.execute.upload.probe.hash", "MACBOX_DIAG_UPLOAD_HASH (with MACBOX_DIAG_UPLOAD_PROBES + MACBOX_DIAG_UPLOAD_LOG): hashing a first upload's detiled bytes, one subresource per call, for the H lines (n = subresources; pool threads summed)";
    ProbeViewMip = "probe.view_mip", "MACBOX_DIAG_UPLOAD_PROBES + MACBOX_DIAG_UPLOAD_LOG: noting a view's mips on its texture (the texture's diag mutex) and queueing its V line; on the thread making the view, under BUILDING.read and the slot stripe";
}

/// mac: the number of slots (for `crate::diag_step`'s per-thread phases).
pub(crate) const SLOTS: usize = NAMES.len();

/// mac: whether a slot's time inside a long step is named as one of its
/// phases (`crate::diag_step`): lock waits and holds, the bridge's object
/// calls, title memory under Metal, the write watch, XMem, GPU waits,
/// texture making, descriptor stripes. Not the per-draw ones.
pub(crate) static PHASE: [bool; COUNT] = {
    const fn starts(s: &str, p: &str) -> bool {
        let (s, p) = (s.as_bytes(), p.as_bytes());
        if s.len() < p.len() {
            return false;
        }
        let mut i = 0;
        while i < p.len() {
            if s[i] != p[i] {
                return false;
            }
            i += 1;
        }
        true
    }
    const PREFIXES: [&str; 13] = [
        "lock.",
        "hold.",
        "bridge.",
        "mem.",
        "watch.",
        "xmem.",
        "gpu.",
        "tex.",
        "desc.",
        "q.execute.upload.detach",
        "sw.batch.commit.",
        "present.bridge.",
        "list.copy",
    ];
    let mut t = [false; COUNT];
    let mut i = 0;
    while i < COUNT {
        let mut k = 0;
        while k < PREFIXES.len() {
            if starts(NAMES[i], PREFIXES[k]) {
                t[i] = true;
            }
            k += 1;
        }
        i += 1;
    }
    t
};

const COUNT: usize = NAMES.len();

/// Per slot: whether its scopes go to the event trace ([`trace_mode`]).
static TRACED: [bool; COUNT] = {
    let mut t = [false; COUNT];
    let mut i = 0;
    while i < COUNT {
        t[i] = trace_mode(ALL[i]) != 0;
        i += 1;
    }
    t
};

/// A slot's counters, on a cache line of its own (title threads time the
/// same slots at once).
#[repr(align(64))]
struct Cell {
    total: AtomicU64,
    count: AtomicU64,
    max_frame: AtomicU64,
    max_window: AtomicU64,
}

static CELLS: [Cell; COUNT] = [const {
    Cell { total: AtomicU64::new(0), count: AtomicU64::new(0), max_frame: AtomicU64::new(0), max_window: AtomicU64::new(0) }
}; COUNT];

/// 0: not asked yet; else [`ASKED`] and what runs: the timers, the gap
/// tracker (`crate::diag_gap`), the event trace (`crate::diag_trace`).
static STATE: AtomicU8 = AtomicU8::new(0);
const ASKED: u8 = 1;
const TIMERS: u8 = 2;
const GAPS: u8 = 4;
const TRACE: u8 = 8;
/// mac: `MACBOX_DIAG_STEPS=1` (with the timers): the slow-step lines and
/// their phases (`crate::diag_step`).
const STEPS: u8 = 16;
/// mac: `MACBOX_DIAG_BUILDING_HIST=1` (with the timers): BUILDING's hold and
/// wait histograms, hand-off and readers-overtaking counts
/// (`crate::diag_step`'s `bhist=`).
const HIST: u8 = 32;
/// mac: `MACBOX_DIAG_TRACE_BW_ALL=1` (with the event trace): every BUILDING
/// writer wait and hold is written, whatever its length.
const BW_ALL: u8 = 64;
/// mac: `MACBOX_DIAG_PHASES=1` (with the timers): the per-call phase
/// sub-scopes of the mapping, unwrap, remove and write-watch steps
/// ([`phase`]); off by default (one relaxed load each).
const PHASES: u8 = 128;

/// mac: [`scope`] if `MACBOX_DIAG_PHASES` is on, else an idle scope (one
/// relaxed load, no clock read).
#[inline]
pub fn phase(slot: Slot) -> Scope {
    if STATE.load(Relaxed) & PHASES == 0 {
        return Scope { slot, start: 0, tracked: false, trace: 0, arg: 0, _thread: std::marker::PhantomData };
    }
    scope(slot)
}

/// mac: whether the phase sub-scopes run ([`phase`]).
#[inline]
pub fn phases_on() -> bool {
    state() & PHASES != 0
}

/// mac: whether the slow-step probes run (one relaxed load once asked).
#[inline]
pub fn steps_on() -> bool {
    state() & STEPS != 0
}

/// mac: whether BUILDING's histograms run (one relaxed load once asked).
#[inline]
pub fn hist_on() -> bool {
    state() & HIST != 0
}

/// mac: [`steps_on`] without asking (for `add_ticks`, which never asks).
#[inline]
pub(crate) fn steps_running() -> bool {
    STATE.load(Relaxed) & STEPS != 0
}

/// mac: whether every BUILDING writer wait and hold goes to the trace.
#[inline]
fn bw_all() -> bool {
    STATE.load(Relaxed) & (BW_ALL | TRACE) == BW_ALL | TRACE
}

/// [`STATE`], asked once.
#[inline]
fn state() -> u8 {
    match STATE.load(Relaxed) {
        0 => {
            init();
            STATE.load(Relaxed)
        }
        s => s,
    }
}

/// Whether the timers run (one relaxed load once asked).
#[inline]
pub fn on() -> bool {
    state() & TIMERS != 0
}

/// Whether the gap tracker runs (`MACBOX_DIAG_GAPS`, on with the timers
/// unless `0`; one relaxed load once asked).
#[inline]
pub fn gaps_on() -> bool {
    state() & GAPS != 0
}

/// Whether the event trace runs (`MACBOX_DIAG_TRACE=<file>`, with the
/// timers; one relaxed load once asked).
#[inline]
pub fn trace_on() -> bool {
    state() & TRACE != 0
}

/// The event trace stopped for good (its size cap or time limit): its
/// switch off.
pub(crate) fn trace_stopped() {
    STATE.fetch_and(!TRACE, Relaxed);
}

/// The clock, whatever the switches (for the trace's start, which runs
/// before they are set).
pub(crate) fn raw_now() -> u64 {
    ticks()
}

/// One millisecond in ticks (set when the timers start, refined by every
/// 5-second line; `u64::MAX` before).
static MS_TICKS: AtomicU64 = AtomicU64::new(u64::MAX);

/// One millisecond in ticks (see [`MS_TICKS`]).
#[inline]
pub fn ms_ticks() -> u64 {
    MS_TICKS.load(Relaxed)
}

/// Refines [`ms_ticks`] (and the gap tracker's thresholds) from
/// [`ns_per_tick`]'s longer base; for the 5-second line.
pub fn retune() {
    let npt = ns_per_tick();
    if npt.is_finite() && npt > 0.0 {
        MS_TICKS.store(((1e6 / npt) as u64).max(1), Relaxed);
        crate::diag_gap::retune(npt);
        crate::diag_trace::retune(npt);
        crate::diag_step::configure(npt);
    }
}

/// [`on`] without asking (for exception handlers: never the first call).
#[inline]
pub(crate) fn timers_running() -> bool {
    STATE.load(Relaxed) & TIMERS != 0
}

/// [`gaps_on`] without asking (for exception handlers: never the first
/// call, which reads the environment).
#[inline]
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn gaps_running() -> bool {
    STATE.load(Relaxed) & GAPS != 0
}

#[cold]
fn init() -> bool {
    let set = |v: &str| std::env::var_os(v).is_some_and(|v| v != "0");
    let on = set("MACBOX_METAL_STATS") && std::env::var_os("MACBOX_DIAG_TIMERS").is_none_or(|v| v != "0");
    let gaps = on && std::env::var_os("MACBOX_DIAG_GAPS").is_none_or(|v| v != "0");
    let mut npt = 1.0;
    if on {
        base();
        npt = calibrate();
        MS_TICKS.store(((1e6 / npt) as u64).max(1), Relaxed);
        if gaps {
            let ms = std::env::var("MACBOX_DIAG_GAP_MS").ok().and_then(|v| v.trim().parse::<f64>().ok());
            crate::diag_gap::configure(ms.unwrap_or(20.0), npt);
        }
    }
    let trace = on && crate::diag_trace::start(npt);
    // mac: the slow-step probes and BUILDING's histograms (off by default).
    let steps = on && set("MACBOX_DIAG_STEPS");
    let hist = on && set("MACBOX_DIAG_BUILDING_HIST");
    if steps || hist {
        crate::diag_step::configure(npt);
    }
    let state = ASKED
        | if on { TIMERS } else { 0 }
        | if gaps { GAPS } else { 0 }
        | if trace { TRACE } else { 0 }
        | if steps { STEPS } else { 0 }
        | if hist { HIST } else { 0 }
        | if trace && set("MACBOX_DIAG_TRACE_BW_ALL") { BW_ALL } else { 0 }
        | if on && set("MACBOX_DIAG_PHASES") { PHASES } else { 0 };
    if STATE.compare_exchange(0, state, Relaxed, Relaxed).is_ok() && on {
        // The cost of a read of each clock, for the overhead estimate.
        let reads = 1000u32;
        let at = Instant::now();
        let mut sink = 0u64;
        for _ in 0..reads {
            sink = sink.wrapping_add(ticks());
        }
        let tick_ns = at.elapsed().as_nanos() as f64 / f64::from(reads);
        let at = Instant::now();
        for _ in 0..100 {
            std::hint::black_box(Instant::now());
        }
        let instant_ns = at.elapsed().as_nanos() as f64 / 100.0;
        std::hint::black_box(sink);
        READ_COSTS[0].store(tick_ns.to_bits(), Relaxed);
        READ_COSTS[1].store(instant_ns.to_bits(), Relaxed);
    }
    on
}

/// What one read of the timers' clock and one of `Instant` cost at start (ns,
/// as `f64` bits).
static READ_COSTS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// The clock, its cost per read, an `Instant` read's, and the tick length,
/// for the 5-second line.
pub fn clock_text() -> String {
    let [tick, instant] = READ_COSTS.each_ref().map(|c| f64::from_bits(c.load(Relaxed)));
    format!(
        "clock={} read_ns={tick:.1} instant_read_ns={instant:.1} ns_per_tick={:.4}",
        if cfg!(target_arch = "x86_64") { "rdtsc" } else { "instant" },
        ns_per_tick()
    )
}

/// Tests: turn the timers on or off (the gap tracker off).
#[cfg(test)]
pub(crate) fn force(on: bool) {
    base();
    STATE.store(if on { ASKED | TIMERS } else { ASKED }, Relaxed);
}

/// Tests: the timers and the event trace's switch on (no file: records go
/// to `diag_trace::collect` or nowhere), with the thresholds given (µs).
#[cfg(test)]
pub(crate) fn force_trace(hold_us: u64, wait_us: u64, scope_us: u64) {
    base();
    crate::diag_trace::set_thresholds(hold_us, wait_us, scope_us);
    STATE.store(ASKED | TIMERS | TRACE, Relaxed);
}

/// Tests: the timers, the slow-step probes (threshold `step_ms`) and
/// BUILDING's histograms on.
#[cfg(test)]
pub(crate) fn force_steps(step_ms: f64) {
    base();
    crate::diag_step::set_threshold_ms(step_ms);
    crate::diag_step::configure(calibrate());
    STATE.store(ASKED | TIMERS | STEPS | HIST | PHASES, Relaxed);
}

/// Tests: the timers on, the phase sub-scopes on or off.
#[cfg(test)]
pub(crate) fn force_phases(on: bool) {
    base();
    STATE.store(ASKED | TIMERS | if on { PHASES } else { 0 }, Relaxed);
}

/// Tests: the timers and the gap tracker on, with gaps from `gap_ms`.
#[cfg(test)]
pub(crate) fn force_gaps(gap_ms: f64) {
    base();
    crate::diag_gap::configure(gap_ms, calibrate());
    STATE.store(ASKED | TIMERS | GAPS, Relaxed);
}

/// Nanoseconds per tick over a 2 ms spin (once, at start, for thresholds
/// in ticks before [`ns_per_tick`] has a long base).
#[cold]
fn calibrate() -> f64 {
    if !cfg!(target_arch = "x86_64") {
        return 1.0;
    }
    let (at, t0) = (Instant::now(), raw_ticks());
    while at.elapsed() < std::time::Duration::from_millis(2) {
        std::hint::spin_loop();
    }
    let (dn, dt) = (at.elapsed().as_nanos() as f64, raw_ticks().saturating_sub(t0));
    if dt == 0 { 1.0 } else { dn / dt as f64 }
}

/// When the timers started, by both clocks.
fn base() -> &'static (Instant, u64) {
    static BASE: OnceLock<(Instant, u64)> = OnceLock::new();
    BASE.get_or_init(|| (Instant::now(), raw_ticks()))
}

#[inline]
fn raw_ticks() -> u64 {
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: rdtsc exists on every x86-64 CPU (and under Rosetta).
        unsafe { std::arch::x86_64::_rdtsc() }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        static START: OnceLock<Instant> = OnceLock::new();
        START.get_or_init(Instant::now).elapsed().as_nanos() as u64 + 1
    }
}

#[inline]
fn ticks() -> u64 {
    raw_ticks()
}

/// Nanoseconds per tick, from both clocks since the timers started.
pub fn ns_per_tick() -> f64 {
    if !cfg!(target_arch = "x86_64") {
        return 1.0;
    }
    static LAST: AtomicU64 = AtomicU64::new(0);
    let (at, t0) = *base();
    let dt = ticks().saturating_sub(t0);
    let dn = at.elapsed().as_nanos() as f64;
    if dt == 0 || dn < 1e6 {
        let last = f64::from_bits(LAST.load(Relaxed));
        return if last > 0.0 { last } else { 1.0 };
    }
    let r = dn / dt as f64;
    LAST.store(r.to_bits(), Relaxed);
    r
}

/// A clock read for [`since`]; 0 while the timers are off.
#[inline]
pub fn now() -> u64 {
    if on() { ticks() } else { 0 }
}

/// Adds the time from `start` ([`now`]) to `slot`; nothing for a 0 start.
#[inline]
pub fn since(slot: Slot, start: u64) {
    if start != 0 {
        add_ticks(slot, ticks().saturating_sub(start));
    }
}

/// mac: DirectStorage's per-request split: the `ds.worker*` slots' ticks
/// on this thread since [`ds_request_begin`] (one compare per timed call
/// elsewhere).
const DS_FIRST: usize = Slot::DsWorker as usize;
/// The `ds.worker*` slots, in order (`ds.worker` itself first).
pub const DS_PARTS: usize = Slot::DsWorkerReport as usize - DS_FIRST + 1;

thread_local! {
    static DS_ACC: [std::cell::Cell<u64>; DS_PARTS] = const { [const { std::cell::Cell::new(0) }; DS_PARTS] };
}

/// mac: starts a DirectStorage request's split on this thread.
pub fn ds_request_begin() {
    let _ = DS_ACC.try_with(|a| a.iter().for_each(|c| c.set(0)));
}

/// mac: the `ds.worker*` slots' ticks on this thread since
/// [`ds_request_begin`] (in slot order, `ds.worker` first: it is counted
/// when its scope ends).
pub fn ds_request_parts() -> [u64; DS_PARTS] {
    DS_ACC.try_with(|a| std::array::from_fn(|i| a[i].get())).unwrap_or([0; DS_PARTS])
}

/// Adds one timed call of `ticks` to `slot`.
#[inline]
pub fn add_ticks(slot: Slot, ticks: u64) {
    if (slot as usize).wrapping_sub(DS_FIRST) < DS_PARTS {
        let _ = DS_ACC.try_with(|a| {
            let c = &a[slot as usize - DS_FIRST];
            c.set(c.get() + ticks);
        });
    }
    // mac: a phase of this thread's open slow-step probe (`crate::diag_step`;
    // off: one relaxed load).
    if steps_running() && PHASE[slot as usize] {
        crate::diag_step::phase_add(slot as usize, ticks);
    }
    let c = &CELLS[slot as usize];
    c.total.fetch_add(ticks, Relaxed);
    c.count.fetch_add(1, Relaxed);
    if ticks > c.max_frame.load(Relaxed) {
        c.max_frame.fetch_max(ticks, Relaxed);
    }
    if ticks > c.max_window.load(Relaxed) {
        c.max_window.fetch_max(ticks, Relaxed);
    }
}

/// Times its own life into a slot (see [`scope`]). Not `Send`: the gap
/// tracker counts a thread's open scopes.
#[must_use = "a scope times until it is dropped"]
pub struct Scope {
    slot: Slot,
    start: u64,
    /// Counted by the gap tracker (`crate::diag_gap`) on this thread.
    tracked: bool,
    /// How it goes to the event trace (`crate::diag_trace`): 0 not, else
    /// [`TRACE_ALWAYS`], [`TRACE_LONG`], or [`TRACE_WINDOW`] with its
    /// window open.
    trace: u8,
    /// Its size for the trace record.
    arg: u64,
    _thread: std::marker::PhantomData<*const ()>,
}

impl Drop for Scope {
    #[inline]
    fn drop(&mut self) {
        self.end_now();
    }
}

impl Scope {
    /// mac: ends the scope now; its start and end ticks (`None` with the
    /// timers off). For callers that also want the time (one clock read).
    #[inline]
    pub fn finish(mut self) -> Option<(u64, u64)> {
        self.end_now()
    }

    #[inline]
    fn end_now(&mut self) -> Option<(u64, u64)> {
        if self.start != 0 {
            let end = ticks();
            add_ticks(self.slot, end.saturating_sub(self.start));
            if self.tracked {
                crate::diag_gap::exit(self.slot, end);
            }
            if self.trace != 0 {
                use crate::diag_trace::{Ev, Keep, Rec, record, scope_long, window_close};
                let len = end.saturating_sub(self.start);
                let r = Rec::new(self.start, Ev::Span, self.slot as u16, len, self.arg);
                match self.trace {
                    TRACE_ALWAYS => record(r, Keep::Plain),
                    TRACE_WINDOW => {
                        window_close(true, scope_long(len), r);
                    }
                    _ => record(r, if scope_long(len) { Keep::Seed } else { Keep::Defer }),
                }
            }
            if matches!(
                self.slot,
                Slot::BridgeTexture
                    | Slot::BridgeView
                    | Slot::BridgeWrap
                    | Slot::BridgeNewBuffer
                    | Slot::BridgeRelease
                    | Slot::BridgePipeline
                    | Slot::SwBatchCommit
                    | Slot::PresentBridge
            ) && end.saturating_sub(self.start) >= ms_ticks().saturating_mul(20)
            {
                slow_call(self.slot, end.saturating_sub(self.start));
            }
            let start = std::mem::replace(&mut self.start, 0);
            return Some((start, end));
        }
        None
    }
}

/// mac: a [`Scope`] that is also a slow-step probe (`crate::diag_step`):
/// with `MACBOX_DIAG_STEPS=1`, a call of `MACBOX_DIAG_STEP_MS` or more gets
/// a "metal slow step" line with its processor time, exceptions and
/// phases. Without the switch: the scope alone.
#[must_use = "a probed scope times until it is dropped"]
pub struct Probed {
    scope: Option<Scope>,
    probe: Option<crate::diag_step::Probe>,
}

impl Drop for Probed {
    #[inline]
    fn drop(&mut self) {
        self.end_now();
    }
}

impl Probed {
    /// mac: ends it now; its start and end ticks (`None` with the timers off).
    #[inline]
    pub fn finish(mut self) -> Option<(u64, u64)> {
        self.end_now()
    }

    #[inline]
    fn end_now(&mut self) -> Option<(u64, u64)> {
        let scope = self.scope.take()?;
        let slot = scope.slot;
        let (start, end) = scope.finish()?;
        crate::diag_step::end(self.probe.take(), crate::diag_step::Kind::Step, slot, end);
        Some((start, end))
    }
}

/// mac: [`scope_with`] as a slow-step probe (see [`Probed`]). The probe
/// ends after the scope's own time is added; its own slot is left out of
/// its phases by `crate::diag_step`.
#[inline]
pub fn probed_with(slot: Slot, arg: u64) -> Probed {
    let scope = scope_with(slot, arg);
    let probe = if scope.start != 0 { crate::diag_step::begin(scope.start) } else { None };
    Probed { scope: Some(scope), probe }
}

/// mac: [`probed_with`] without a size.
#[inline]
pub fn probed(slot: Slot) -> Probed {
    probed_with(slot, 0)
}

/// Times from now until the returned guard is dropped. With the gap
/// tracker on, also an entry into our layer (`crate::diag_gap`).
#[inline]
pub fn scope(slot: Slot) -> Scope {
    scope_with(slot, 0)
}

/// [`scope`], with `arg` (a size: bytes or pages) for the event trace's
/// record.
#[inline]
pub fn scope_with(slot: Slot, arg: u64) -> Scope {
    let s = state();
    if s & TIMERS == 0 {
        return Scope { slot, start: 0, tracked: false, trace: 0, arg: 0, _thread: std::marker::PhantomData };
    }
    let start = ticks();
    let tracked = s & GAPS != 0 && crate::diag_gap::enter(slot, start);
    let trace = match if s & TRACE != 0 { trace_mode(slot) } else { 0 } {
        TRACE_WINDOW if !crate::diag_trace::window_open() => TRACE_LONG,
        m => m,
    };
    Scope { slot, start, tracked, trace, arg, _thread: std::marker::PhantomData }
}

/// [`trace_mode`]: always written (one record: start and length).
const TRACE_ALWAYS: u8 = 1;
/// Written if it lasted `MACBOX_DIAG_TRACE_SCOPE_US` or more; else kept
/// with the window it is in (`crate::diag_trace::window_open`), if any.
const TRACE_LONG: u8 = 2;
/// As [`TRACE_LONG`], and a window: what is deferred inside it is written
/// with it.
const TRACE_WINDOW: u8 = 3;

/// How a slot's scopes go to the event trace (0: not at all). Always: the
/// scopes that structure the frame (the queue's entry points and their
/// parts, the submit worker's jobs, present, the title's frame wait, reap,
/// span eviction). A window: a DirectStorage request (`ds.worker`; its
/// stages are kept with it). By length: XMem's map calls and the steps
/// under PHYSICAL (inside the PHYSICAL hold's window: kept with it),
/// DirectStorage's stages, the write watch's remap, GPU waits, wraps and
/// unwraps, texture making and the bridge's object calls. Not the per-draw
/// ones; lock waits and holds have records of their own.
const fn trace_mode(slot: Slot) -> u8 {
    use Slot::*;
    match slot {
        QExecute | QExecuteUpload | QExecutePump | QPresent | QPresentCapWait | QFlush | QPageMappings | TitleFrameWait
        | SwTake | SwBatch | SwBatchCommit | SwBatchEmpty | SwUploads | SwSignal | SwPresent | SwSync
        | SwPresentRelease | PresentBridge | PresentReport | Reap | ReapEvictTextures | ReapRelease | MemEvictSpans
        | MemEvictSpansSelect | MemEvictSpansLocked | MemEvictSpansBury | MemEvictSpansUnmap | XmemScatter => TRACE_ALWAYS,
        DsWorker => TRACE_WINDOW,
        _ if traced_by_length(slot) => TRACE_LONG,
        _ => 0,
    }
}

const fn traced_by_length(slot: Slot) -> bool {
    use Slot::*;
    matches!(
        slot,
        XmemMap
            | XmemMapAlias
            | XmemPhysAlloc
            | XmemPhysFree
            | XmemVfree
            | HoldXmemPhysicalMapUnmap
            | HoldXmemPhysicalMapWine
            | HoldXmemPhysicalMapAliasView
            | HoldXmemPhysicalMapGpuWait
            | HoldXmemPhysicalMapRemapped
            | HoldXmemPhysicalMapAliased
            | HoldXmemPhysicalMapAliasUnmap
            | HoldXmemPhysicalMapAliasWine
            | HoldXmemPhysicalMapAliasAliasView
            | HoldXmemPhysicalMapAliasGpuWait
            | HoldXmemPhysicalMapAliasRemapped
            | HoldXmemPhysicalMapAliasAliased
            | DsWorkerPages
            | DsWorkerPagesLockWait
            | DsWorkerPagesGpuWait
            | DsWorkerPagesView
            | DsWorkerPagesCopy
            | DsWorkerReport
            | DsWorkerCacheHit
            | DsWorkerCacheKeep
            | WatchRemapped
            | GpuWaitSerial
            | MemUnwrap
            | MemUnwrapDeferred
            | BridgeTexture
            | BridgeView
            | BridgeWrap
            | BridgeNewBuffer
            | BridgePipeline
            | TexMake
            | MemWrap
            | MemWrapSlice
            | HoldViewsWRecordWrite
            | HoldViewsWRecordGrow
            | XmemUnmap
            | HoldXmemPhysicalMapWrap
            | HoldXmemPhysicalMapAliasWrap
            | WatchDropMany
    )
}

/// `m`'s lock; a wait for it (it was held) is timed into `slot`.
#[inline]
pub fn lock<T>(m: &Mutex<T>, slot: Slot) -> MutexGuard<'_, T> {
    lock_as(m, slot, 0)
}

/// [`lock`]; `role` (the waiter's, see `crate::diag_trace::Ev::Wait`) for
/// the event trace.
#[inline]
pub fn lock_as<T>(m: &Mutex<T>, slot: Slot, role: u8) -> MutexGuard<'_, T> {
    match m.try_lock() {
        Ok(g) => g,
        Err(TryLockError::Poisoned(e)) => e.into_inner(),
        Err(TryLockError::WouldBlock) => {
            let _t = scope(slot);
            let w = wait_begin(lock_of(slot), role, Some(slot));
            let g = m.lock().unwrap_or_else(|e| e.into_inner());
            wait_end(w);
            g
        }
    }
}

/// `l` as reader; a wait is timed into `slot`.
#[inline]
pub fn read<T>(l: &RwLock<T>, slot: Slot) -> RwLockReadGuard<'_, T> {
    match l.try_read() {
        Ok(g) => g,
        Err(TryLockError::Poisoned(e)) => e.into_inner(),
        Err(TryLockError::WouldBlock) => {
            let _t = scope(slot);
            let w = wait_begin(lock_of(slot), 0, Some(slot));
            let g = l.read().unwrap_or_else(|e| e.into_inner());
            wait_end(w);
            g
        }
    }
}

/// `l` as writer; a wait is timed into `slot`.
#[inline]
pub fn write<T>(l: &RwLock<T>, slot: Slot) -> RwLockWriteGuard<'_, T> {
    match l.try_write() {
        Ok(g) => g,
        Err(TryLockError::Poisoned(e)) => e.into_inner(),
        Err(TryLockError::WouldBlock) => {
            let _t = scope(slot);
            let w = wait_begin(lock_of(slot), 1, Some(slot));
            let g = l.write().unwrap_or_else(|e| e.into_inner());
            wait_end(w);
            g
        }
    }
}

/// mac: BUILDING as writer, its contended wait timed into `lock.building_w`
/// and, if given, the site's own wait slot `site_wait`; with
/// `MACBOX_DIAG_BUILDING_HIST` the wait's histogram, hand-off and the
/// readers that got in meanwhile (`crate::diag_step`). A free lock: no
/// clock read, as [`write`].
#[inline]
fn write_building<T>(l: &RwLock<T>, site_wait: Option<Slot>) -> RwLockWriteGuard<'_, T> {
    match l.try_write() {
        Ok(g) => g,
        Err(TryLockError::Poisoned(e)) => e.into_inner(),
        Err(TryLockError::WouldBlock) => {
            // The scope's two clock reads are the wait's start and end: no
            // more are taken for the site slot and the histogram.
            let t = scope(Slot::LockBuildingW);
            let entered = if hist_on() { crate::diag_step::building_readers_entered() } else { 0 };
            let w = wait_begin_forced(lock_of(Slot::LockBuildingW), 1, Some(Slot::LockBuildingW), bw_all());
            let g = l.write().unwrap_or_else(|e| e.into_inner());
            wait_end(w);
            if let Some((started, got)) = t.finish() {
                if let Some(site) = site_wait {
                    add_ticks(site, got.saturating_sub(started));
                }
                if hist_on() {
                    crate::diag_step::building_writer_waited(started, got, entered);
                }
            }
            g
        }
    }
}

/// The event trace's lock (`crate::diag_trace::lock`) of a `lock.*` slot.
const fn lock_of(slot: Slot) -> u8 {
    use crate::diag_trace::lock;
    match slot {
        Slot::LockBuildingR | Slot::LockBuildingW => lock::BUILDING,
        Slot::LockViewsR | Slot::LockViewsW => lock::VIEWS,
        Slot::LockXmemPhysical => lock::PHYSICAL,
        _ => lock::OTHER,
    }
}

/// A contended lock wait being traced (see [`wait_begin`]).
pub struct WaitTrace {
    start: u64,
    lock: u8,
    role: u8,
    slot: u16,
    /// mac: written however short (`MACBOX_DIAG_TRACE_BW_ALL`).
    force: bool,
    _waiting: crate::diag_trace::Waiting,
}

/// A contended wait for `lock` (a `crate::diag_trace::lock`) by a waiter of
/// `role` begins (its `lock.*` slot, if any): noted among the lock's
/// waiters; `None` while the trace is off. Give it to [`wait_end`] once
/// the lock is taken.
#[inline]
pub fn wait_begin(lock: u8, role: u8, slot: Option<Slot>) -> Option<WaitTrace> {
    wait_begin_forced(lock, role, slot, false)
}

/// mac: [`wait_begin`]; `force`: the record is written however short.
#[inline]
fn wait_begin_forced(lock: u8, role: u8, slot: Option<Slot>, force: bool) -> Option<WaitTrace> {
    if !trace_on() {
        return None;
    }
    let start = ticks();
    let slot = slot.map_or(u16::MAX, |s| s as u16);
    Some(WaitTrace { start, lock, role, slot, force, _waiting: crate::diag_trace::waiting(lock, start) })
}

/// The wait [`wait_begin`] began ended: its record if it lasted
/// `MACBOX_DIAG_TRACE_WAIT_US` or more.
#[inline]
pub fn wait_end(w: Option<WaitTrace>) {
    let Some(w) = w else { return };
    let len = ticks().saturating_sub(w.start);
    drop(w._waiting);
    if w.force || crate::diag_trace::wait_long(len) {
        use crate::diag_trace::{Ev, Keep, Rec, record};
        let sub = u16::from(w.lock) | u16::from(w.role) << 8;
        record(Rec::new(w.start, Ev::Wait, sub, len, u64::from(w.slot)), Keep::Seed);
    }
}

/// A lock hold's trace record (trace on; the caller checked): written if
/// it lasted `MACBOX_DIAG_TRACE_HOLD_US` or more, or if `waited` (another
/// thread had waited long at its release; writers only); else nothing.
/// `lock` / `role` as in `crate::diag_trace::Ev::Hold`.
#[inline]
pub fn hold_record(start: u64, len: u64, site: Slot, lock: u8, role: u8, waited: bool, exceptions: u32) {
    use crate::diag_trace::{Ev, HOLD_WAITED, Keep, Rec, hold_long, record};
    if waited || hold_long(len) {
        let b = u64::from(lock) | u64::from(role) << 8 | if waited { HOLD_WAITED << 16 } else { 0 } | u64::from(exceptions) << 32;
        record(Rec::new(start, Ev::Hold, site as u16, len, b), Keep::Seed);
    }
}

/// mac: bits of the locks this thread holds, for the slow bridge call lines
/// ([`HELD`]; kept only with the timers on).
pub mod locks {
    pub const BUILDING_R: u8 = 1;
    pub const BUILDING_W: u8 = 2;
    pub const PHYSICAL: u8 = 4;
    pub const VIEWS_W: u8 = 8;
    pub const GUARD_W: u8 = 16;
}

thread_local! {
    /// mac: the [`locks`] this thread holds (timers on).
    static HELD: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
}

/// Marks lock `bit` held by this thread (timers on); the bits before, for
/// [`unmark_held`].
#[inline]
pub fn mark_held(bit: u8) -> u8 {
    HELD.try_with(|h| h.replace(h.get() | bit)).unwrap_or(0)
}

/// Restores this thread's held-lock bits to `before` ([`mark_held`]).
#[inline]
pub fn unmark_held(before: u8) {
    let _ = HELD.try_with(|h| h.set(before));
}

fn held_text(bits: u8) -> String {
    let names = [(locks::BUILDING_R, "building_r"), (locks::BUILDING_W, "building_w"), (locks::PHYSICAL, "physical"), (locks::VIEWS_W, "views_w"), (locks::GUARD_W, "guard_w")];
    let v: Vec<&str> = names.iter().filter(|(b, _)| bits & b != 0).map(|(_, n)| *n).collect();
    if v.is_empty() { "none".into() } else { v.join(",") }
}

/// A bridge call (or a submit worker commit) of 20 ms or more: one line
/// with the locks this thread held through it.
#[cold]
fn slow_call(slot: Slot, ticks: u64) {
    let held = HELD.try_with(|h| h.get()).unwrap_or(0);
    tracing::info!(
        call = NAMES[slot as usize],
        ms = format_args!("{:.1}", ticks as f64 * ns_per_tick() / 1e6),
        held = %held_text(held),
        "metal slow bridge call"
    );
}

/// A lock guard whose hold is timed (with the timers on) into `hold` and
/// `site`, and marked in this thread's held-lock bits; a hold of 20 ms or
/// more also gets a long-hold line (`crate::diag_gap::long_hold`). See
/// [`read_held`], [`write_held`].
pub struct Held<G> {
    guard: Option<G>,
    start: u64,
    hold: Slot,
    site: Slot,
    /// Its [`locks`] bit.
    bit: u8,
    before: u8,
    probe: Option<crate::diag_gap::HoldProbe>,
    /// mac: the slow-step probe (`MACBOX_DIAG_STEPS`).
    step: Option<crate::diag_step::Probe>,
}

impl<G> std::ops::Deref for Held<G> {
    type Target = G;
    fn deref(&self) -> &G {
        self.guard.as_ref().expect("held until dropped")
    }
}

impl<G> std::ops::DerefMut for Held<G> {
    fn deref_mut(&mut self) -> &mut G {
        self.guard.as_mut().expect("held until dropped")
    }
}

impl<G> Drop for Held<G> {
    fn drop(&mut self) {
        if self.start == 0 {
            return;
        }
        let end = ticks();
        // BUILDING's writers: a waiter that waited long, seen while held.
        let writer = self.bit == locks::BUILDING_W;
        let building = hist_on() && self.bit & (locks::BUILDING_R | locks::BUILDING_W) != 0;
        // mac: the release time is stored before letting go, so a
        // writer that gets the lock next reads this release (its hand-off).
        if building {
            crate::diag_step::building_release_at(end);
        }
        let traced = state() & TRACE != 0;
        let waited = traced && writer && crate::diag_trace::long_waiter(crate::diag_trace::lock::BUILDING, end);
        drop(self.guard.take());
        let t = end.saturating_sub(self.start);
        // mac: the slow-step probe ends before the hold's own slots are added
        // (they are not its phases); BUILDING's histogram.
        crate::diag_step::end(self.step.take(), crate::diag_step::Kind::Hold, self.site, end);
        if building {
            crate::diag_step::building_released(self.site, writer, t);
        }
        add_ticks(self.hold, t);
        add_ticks(self.site, t);
        unmark_held(self.before);
        if traced {
            if writer && bw_all() {
                hold_record_forced(self.start, t, self.site, crate::diag_trace::lock::BUILDING, 1, waited, 0);
            } else {
                hold_record(self.start, t, self.site, crate::diag_trace::lock::BUILDING, u8::from(writer), waited, 0);
            }
        }
        if let Some(probe) = &self.probe
            && t >= ms_ticks().saturating_mul(20)
        {
            crate::diag_gap::long_hold(NAMES[self.hold as usize], NAMES[self.site as usize], t, 20.0, probe, String::new);
        }
    }
}

/// mac: what a timed hold notes before it takes its lock (the
/// held bits, the long-hold probe, the slow-step probe), so none of it is
/// done while holding the lock or counted in the hold.
struct HoldSetup {
    on: bool,
    before: u8,
    probe: Option<crate::diag_gap::HoldProbe>,
    step: Option<crate::diag_step::Probe>,
}

#[inline]
fn hold_setup(bit: u8) -> HoldSetup {
    if !on() {
        return HoldSetup { on: false, before: 0, probe: None, step: None };
    }
    HoldSetup { on: true, before: mark_held(bit), probe: Some(crate::diag_gap::hold_probe()), step: crate::diag_step::begin_pending() }
}

/// The hold of `guard` (just taken) starts now: one clock read, after the
/// slow-step probe's thread-local setup (switch on only).
#[inline]
fn held<G>(guard: G, s: HoldSetup, hold: Slot, site: Slot, bit: u8) -> Held<G> {
    let mut start = 0;
    let step = s.step.and_then(|p| {
        p.started(|| {
            start = ticks();
            start
        })
    });
    if s.on && start == 0 {
        start = ticks();
    }
    Held { guard: Some(guard), start, hold, site, bit, before: s.before, probe: s.probe, step }
}

/// [`read`], with the hold timed into `hold` and `site` and marked as `bit`.
#[inline]
pub fn read_held<T>(l: &RwLock<T>, wait: Slot, hold: Slot, site: Slot, bit: u8) -> Held<RwLockReadGuard<'_, T>> {
    let s = hold_setup(bit);
    let g = read(l, wait);
    // mac: BUILDING's readers, counted for the writers waiting (histograms on).
    if bit == locks::BUILDING_R && hist_on() {
        crate::diag_step::building_reader_entered();
    }
    held(g, s, hold, site, bit)
}

/// [`write`], with the hold timed into `hold` and `site` and marked as `bit`.
#[inline]
pub fn write_held<T>(l: &RwLock<T>, wait: Slot, hold: Slot, site: Slot, bit: u8) -> Held<RwLockWriteGuard<'_, T>> {
    let s = hold_setup(bit);
    if bit == locks::BUILDING_W && wait == Slot::LockBuildingW {
        return held(write_building(l, None), s, hold, site, bit);
    }
    held(write(l, wait), s, hold, site, bit)
}

/// mac: [`write_held`] for BUILDING with the site's own wait slot
/// `site_wait` (contended waits only: no clock read when the lock is free).
#[inline]
pub fn write_held_building<T>(l: &RwLock<T>, hold: Slot, site: Slot, site_wait: Slot) -> Held<RwLockWriteGuard<'_, T>> {
    let s = hold_setup(locks::BUILDING_W);
    held(write_building(l, Some(site_wait)), s, hold, site, locks::BUILDING_W)
}

/// mac: [`hold_record`] written whatever its length (`MACBOX_DIAG_TRACE_BW_ALL`).
#[inline]
fn hold_record_forced(start: u64, len: u64, site: Slot, lock: u8, role: u8, waited: bool, exceptions: u32) {
    use crate::diag_trace::{Ev, HOLD_WAITED, Keep, Rec, record};
    let b = u64::from(lock) | u64::from(role) << 8 | if waited { HOLD_WAITED << 16 } else { 0 } | u64::from(exceptions) << 32;
    record(Rec::new(start, Ev::Hold, site as u16, len, b), Keep::Seed);
}

/// The counters as last read, for deltas between two reads.
#[derive(Clone)]
pub struct Snap {
    total: [u64; COUNT],
    count: [u64; COUNT],
}

impl Default for Snap {
    fn default() -> Self {
        Snap { total: [0; COUNT], count: [0; COUNT] }
    }
}

/// What every slot added between two reads, and its longest call.
pub struct Delta {
    ticks: [u64; COUNT],
    count: [u64; COUNT],
    max: [u64; COUNT],
    ns_per_tick: f64,
}

impl Delta {
    fn take(snap: &mut Snap, window: bool) -> Delta {
        let mut d = Delta { ticks: [0; COUNT], count: [0; COUNT], max: [0; COUNT], ns_per_tick: ns_per_tick() };
        for (i, c) in CELLS.iter().enumerate() {
            let total = c.total.load(Relaxed);
            let count = c.count.load(Relaxed);
            d.ticks[i] = total.wrapping_sub(snap.total[i]);
            d.count[i] = count.wrapping_sub(snap.count[i]);
            d.max[i] = if window { c.max_window.swap(0, Relaxed) } else { c.max_frame.swap(0, Relaxed) };
            snap.total[i] = total;
            snap.count[i] = count;
        }
        d
    }

    fn ms(&self, ticks: u64) -> f64 {
        ticks as f64 * self.ns_per_tick / 1e6
    }

    /// `t.<name>=<ms>(n=<calls>,max=<ms>)` for every slot with at least
    /// `min_ms` (space-separated; empty if none).
    pub fn text(&self, min_ms: f64) -> String {
        use std::fmt::Write;
        let mut out = String::new();
        for (i, name) in NAMES.iter().enumerate() {
            let ms = self.ms(self.ticks[i]);
            if self.count[i] == 0 || ms < min_ms {
                continue;
            }
            if !out.is_empty() {
                out.push(' ');
            }
            let _ = write!(out, "t.{name}={ms:.1}(n={},max={:.1})", self.count[i], self.ms(self.max[i]));
        }
        out
    }

    /// The event trace's per-frame totals (`crate::diag_trace::Ev::Agg`,
    /// at the present's `tick`): calls and ticks of every lock hold, lock
    /// wait and traced scope slot that ran in the frame.
    pub fn trace_aggregates(&self, tick: u64) {
        for (i, name) in NAMES.iter().enumerate() {
            if self.count[i] != 0 && (TRACED[i] || name.starts_with("hold.") || name.starts_with("lock.")) {
                crate::diag_trace::at(tick, crate::diag_trace::Ev::Agg, i as u16, self.count[i], self.ticks[i]);
            }
        }
    }

    /// Per frame of `frames`: `<name>=<ms>(n=<calls>,max=<window max ms>)`
    /// for every slot that ran.
    pub fn per_frame(&self, frames: f64) -> String {
        use std::fmt::Write;
        let f = frames.max(1.0);
        let mut out = String::new();
        for (i, name) in NAMES.iter().enumerate() {
            if self.count[i] == 0 {
                continue;
            }
            if !out.is_empty() {
                out.push(' ');
            }
            let _ = write!(
                out,
                "{name}={:.2}(n={:.1},max={:.1})",
                self.ms(self.ticks[i]) / f,
                self.count[i] as f64 / f,
                self.ms(self.max[i])
            );
        }
        out
    }
}

/// What each slot added since `snap` (moved on), with the longest call since
/// the last frame read; call once per presented frame.
pub fn take_frame(snap: &mut Snap) -> Delta {
    Delta::take(snap, false)
}

/// The same for the 5-second line (its own `snap` and longest calls).
pub fn take_window(snap: &mut Snap) -> Delta {
    Delta::take(snap, true)
}

/// mac: the texture upload pass's counters the long-frame line shows
/// (`crate::metal::texture::upload_sums`, in [`upload_text`]'s order): the
/// pass's own, then the churn ones ([`churn_text`]).
pub const UPLOAD_COUNTS: usize = UPLOAD_PASS + UPLOAD_CHURN;
/// The upload pass's own counters ([`upload_text`]'s fields up to `detach=`).
pub const UPLOAD_PASS: usize = 23;
/// The churn counters ([`churn_text`]): 3 of `forgot=`, 16 of `again=`, 5 of `seen=`.
pub const UPLOAD_CHURN: usize = 24;

/// mac: the long-frame line's `up=` field: what the upload counters added
/// between two presents. Of both refreshes (the frame's full one and the
/// mid-frame ones of newly bound textures): textures visited; `new`, host
/// copies never uploaded before (`tracked` / `part`: every page / some
/// pages of their memory already had a write tracker, another copy's or
/// one over a view of the same pages, before the pass attached theirs);
/// `lead_ms` ([`lead_text`]); `first` / `re`, textures that got upload
/// commands for the first time / again, and the bytes detiled for them
/// (the subresources or row bands uploaded, not the textures' sizes). Of
/// `re`, by what the subresource was before (a texture counts under each
/// it has): `re_mip` never looked at (a finer mip newly viewed), `re_fill`
/// all zero or unmapped (its first bytes came after its first look),
/// `re_dirty` uploaded before and its pages written since, `re_sum` memory
/// with no tracker whose checksum changed. `lead`: `None` with the probes
/// off (`MACBOX_DIAG_UPLOAD_PROBES` unset: `tracked=- part=- lead_ms=-`,
/// nothing asked; the other counts are plain counter adds). After `full:` the full refresh
/// alone, as the 5-second `up=` counts them: textures with work after the
/// take, the ones that then had nothing to upload (false-dirty), untracked
/// ones checksummed in turn, upload commands and their bytes, trackers
/// attached and detached. Last, the churn fields ([`churn_text`]).
pub fn upload_text(now: &[u64; UPLOAD_COUNTS], before: &[u64; UPLOAD_COUNTS], lead: Option<&str>) -> String {
    let d: [u64; UPLOAD_COUNTS] = std::array::from_fn(|i| now[i].wrapping_sub(before[i]));
    let churn = churn_text(&std::array::from_fn(|i| d[UPLOAD_PASS + i]), lead.is_some());
    let (tracked, part, lead) = match lead {
        Some(lead) => (d[2].to_string(), d[3].to_string(), lead),
        None => ("-".to_string(), "-".to_string(), "lead_ms=-"),
    };
    format!(
        "[visit={} new={}(tracked={tracked} part={part}) {lead} first={}({}KiB) re={}({}KiB) re_mip={}({}KiB) re_fill={}({}KiB) \
         re_dirty={}({}KiB) re_sum={}({}KiB) full:work={} false={} untrk={} cmds={}({}KiB) track={} detach={} {churn}]",
        d[0], d[1], d[4], d[5] >> 10, d[6], d[7] >> 10, d[8], d[9] >> 10, d[10], d[11] >> 10, d[12],
        d[13] >> 10, d[14], d[15] >> 10, d[16], d[17], d[18], d[19], d[20] >> 10, d[21], d[22]
    )
}

/// mac: the texture churn fields that end `up=` (the long-frame line's, of
/// the frame; the 5-second "metal cpu breakdown" line's, totals of its
/// window, not per frame), from what the churn counters added (`d`, in
/// this order):
///
/// - `forgot=n(KiB) forget_calls=c` (always, with `MACBOX_METAL_STATS`):
///   host textures dropped because the last title resource at their
///   address was released (`crate::metal::texture::forget_at`) and their
///   estimated bytes, and the calls (most find no texture to drop). A
///   resource made there again gets a new host texture, whose first upload
///   is a `first`.
/// - `again=[key=n(KiB) le2=n(KiB) le30=n(KiB) le600=n(KiB) addr=n(KiB)
///   fresh=n(KiB) same=n(KiB) diff=n(KiB)]` (`MACBOX_DIAG_UPLOAD_PROBES=1`,
///   else `again=-`): host textures made (uploadable ones: no targets, no
///   remakes for more usage) by what the table of forgotten textures (the
///   last 200,000) says of their key: `key`, exactly this key (address,
///   shape, element, format class) was forgotten before; of those, the
///   ones forgotten at most 2 / 3 to 30 / 31 to 600 frames ago (separate
///   buckets; the rest of `key` is older); `addr`, another description was
///   forgotten at this address; `fresh`, neither. `n` counts them when
///   made; the KiB are the bytes they get as a `first` upload, in the frame
///   it comes (so `key + addr + fresh` KiB is `first`'s, but for remakes;
///   a texture whose first look found only zeros gets its bytes later as a
///   `re_fill`, counted in no class). `same` / `diff`: subresources (and
///   their bytes) of `key` textures whose `first` upload has the content
///   hash the forgotten texture last uploaded there / another one (not
///   counted: the forgotten one never uploaded that subresource whole, or
///   its state was in use when it was forgotten).
/// - `seen=[first=s/tKiB re=s/tKiB zero=zKiB]` (the same switch, else
///   `seen=-`): of the bytes uploaded for the first time / again (`t`,
///   all-zero content left out), the ones whose content, as (hash, bytes,
///   width, height, depth, element bytes, swizzle, format), some upload of
///   the run had before (`s`; the set keeps the last 900,000 contents);
///   `zero`: bytes of subresources found all zero or unmapped (a new
///   texture's are not uploaded, a re-upload's are).
pub fn churn_text(d: &[u64; UPLOAD_CHURN], probes: bool) -> String {
    let forgot = format!("forgot={}({}KiB) forget_calls={}", d[1], d[2] >> 10, d[0]);
    if !probes {
        return format!("{forgot} again=- seen=-");
    }
    // The classes' (textures, bytes) pairs: le2, le30, le600, older, addr, fresh, same, diff.
    let pair = |class: usize| (d[3 + 2 * class], d[4 + 2 * class]);
    let field = |name: &str, (n, bytes): (u64, u64)| format!("{name}={n}({}KiB)", bytes >> 10);
    let key = (0..4).map(pair).fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1));
    let again = [
        field("key", key),
        field("le2", pair(0)),
        field("le30", pair(1)),
        field("le600", pair(2)),
        field("addr", pair(4)),
        field("fresh", pair(5)),
        field("same", pair(6)),
        field("diff", pair(7)),
    ]
    .join(" ");
    format!(
        "{forgot} again=[{again}] seen=[first={}/{}KiB re={}/{}KiB zero={}KiB]",
        d[19] >> 10,
        d[20] >> 10,
        d[21] >> 10,
        d[22] >> 10,
        d[23] >> 10
    )
}

/// mac: `up=`'s `lead_ms=min/median/max(n= unk=)`: over the frame's new
/// textures, the ms from DirectStorage's last write report covering their
/// pages (`crate::diag_ds::written_ms_ago`) to their first look, of the
/// `n` that have one; `unk`: the ones with none. `lead_ms=-` with no number.
pub fn lead_text(leads: &mut [u64], unknown: u64) -> String {
    if leads.is_empty() {
        return if unknown == 0 { "lead_ms=-".to_string() } else { format!("lead_ms=-(n=0 unk={unknown})") };
    }
    leads.sort_unstable();
    let (n, last) = (leads.len(), leads.len() - 1);
    format!("lead_ms={}/{}/{}(n={n} unk={unknown})", leads[0], leads[last / 2], leads[last])
}

/// mac: the eviction counters (`crate::metal::memory::evict_sums`):
/// candidates/evicted of the texture eviction (0, 1) and of the span
/// eviction (2, 3); the texture pass's bytes dropped (4), full
/// drains (5), live and unused bytes before it (6, 7: the last pass's),
/// dropped textures that still had a write tracker (8), that the GPU had
/// written by aliasing (`gpu_written`, 9) or as a target or copy destination
/// (`written`, 10); textures made again at a key evicted within
/// `REMADE_WITHIN` frames (11) and of those, the ones whose evicted texture
/// the GPU had written (12); the span eviction's BUILDING write hold, ticks
/// (13) and holds (14); `MACBOX_EVICT_MAX_PER_PASS`'s cut passes (15) and
/// whole passes past its safety margin (16); the texture pass's TEXTURES
/// walks, ticks (17) and walks (18); the candidates a capped pass left for
/// the next frame's (19, gauge).
pub const EVICT_COUNTS: usize = 20;
/// mac: the frames an evicted texture's key is remembered, for `remade=`.
pub const REMADE_WITHIN: u64 = 300;

/// mac: the long-frame line's `evict=` field: candidates/evicted of the
/// texture eviction and of the span eviction between two presents; empty
/// when neither ran. after a texture pass with candidates, also
/// `bytes=<MiB>M full=<drains above the hard budget> lb=<GiB>G ub=<GiB>G
/// trk=<n> gw=<gpu_written>/<written>` (`full`: passes with no bound on
/// their size); `scan=<ms>/<walks>` when it walked TEXTURES (a pass taking
/// up a capped pass's candidates does not); `rest=<n>` candidates a capped
/// pass left; `remade=<n>(gw=<n>)` when textures
/// were made again at keys evicted in the last `REMADE_WITHIN` frames; after
/// a span pass `bw=<ms>/<holds>`, its BUILDING write hold.
pub fn evict_text(now: &[u64; EVICT_COUNTS], before: &[u64; EVICT_COUNTS]) -> String {
    evict_text_at(now, before, ns_per_tick())
}

fn evict_text_at(now: &[u64; EVICT_COUNTS], before: &[u64; EVICT_COUNTS], ns_per_tick: f64) -> String {
    let d: [u64; EVICT_COUNTS] = std::array::from_fn(|i| now[i].wrapping_sub(before[i]));
    if d[..4] == [0; 4] && d[11] == 0 {
        return String::new();
    }
    let mut out = format!("[tex={}/{} spans={}/{}", d[0], d[1], d[2], d[3]);
    if d[0] != 0 {
        let gib = |b: u64| b as f64 / (1u64 << 30) as f64;
        out.push_str(&format!(
            " bytes={}M full={} lb={:.2}G ub={:.2}G trk={} gw={}/{}",
            d[4] >> 20,
            d[5],
            gib(now[6]),
            gib(now[7]),
            d[8],
            d[9],
            d[10]
        ));
    }
    if d[11] != 0 {
        out.push_str(&format!(" remade={}(gw={})", d[11], d[12]));
    }
    if d[14] != 0 {
        out.push_str(&format!(" bw={:.1}/{}", d[13] as f64 * ns_per_tick / 1e6, d[14]));
    }
    if d[18] != 0 {
        out.push_str(&format!(" scan={:.1}/{}", d[17] as f64 * ns_per_tick / 1e6, d[18]));
    }
    if d[15] != 0 || d[16] != 0 {
        out.push_str(&format!(" capped={} fb={} rest={}", d[15], d[16], now[19]));
    }
    out.push(']');
    out
}

/// Tests: the timers' tests read every slot's longest call and flip the
/// switch (the gap tracker's too); one at a time.
#[cfg(test)]
pub(crate) static TEST_SERIAL: Mutex<()> = Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    use super::TEST_SERIAL as SERIAL;

    #[test]
    fn names_are_unique_and_in_order() {
        let mut seen = std::collections::HashSet::new();
        assert!(NAMES.iter().all(|n| seen.insert(*n)));
        assert_eq!(NAMES[Slot::CmpPoll as usize], "cmp.poll");
        assert_eq!(NAMES[Slot::QExecute as usize], "q.execute");
    }

    #[test]
    fn diag_upload_and_evict_fields_give_the_frame_deltas() {
        let before = [10; UPLOAD_COUNTS];
        let mut now = before;
        let adds = [
            3900, 3100, 12, 3, 3050, 800 << 10, 40, 5 << 10, 7, 2 << 10, 20, 2 << 10, 15, 1 << 10, 1, 100, 3200, 110, 64, 9000,
            805 << 10, 3000, 7,
            // forgot: calls, textures, bytes.
            3300, 3000, 900 << 10,
            // again: le2, le30, le600, older, addr, fresh, same, diff (textures or subresources, bytes).
            2000, 500 << 10, 300, 90 << 10, 40, 9 << 10, 5, 1 << 10, 60, 30 << 10, 700, 170 << 10, 9000, 550 << 10, 80, 12 << 10,
            // seen: first seen / total, re seen / total, zero.
            600 << 10, 800 << 10, 1 << 10, 5 << 10, 77 << 10,
        ];
        assert_eq!(adds.len(), UPLOAD_COUNTS);
        for (i, add) in adds.into_iter().enumerate() {
            now[i] += add;
        }
        assert_eq!(
            upload_text(&now, &before, Some(&lead_text(&mut [900, 3, 40, 12], 5))),
            "[visit=3900 new=3100(tracked=12 part=3) lead_ms=3/12/900(n=4 unk=5) first=3050(800KiB) re=40(5KiB) \
             re_mip=7(2KiB) re_fill=20(2KiB) re_dirty=15(1KiB) re_sum=1(0KiB) full:work=3200 false=110 untrk=64 \
             cmds=9000(805KiB) track=3000 detach=7 forgot=3000(900KiB) forget_calls=3300 \
             again=[key=2345(600KiB) le2=2000(500KiB) le30=300(90KiB) le600=40(9KiB) addr=60(30KiB) fresh=700(170KiB) \
             same=9000(550KiB) diff=80(12KiB)] seen=[first=600/800KiB re=1/5KiB zero=77KiB]]"
        );
        // The probes off: their fields stay, in place, without a number; `forgot` is counted all the same.
        assert_eq!(
            upload_text(&now, &before, None),
            "[visit=3900 new=3100(tracked=- part=-) lead_ms=- first=3050(800KiB) re=40(5KiB) \
             re_mip=7(2KiB) re_fill=20(2KiB) re_dirty=15(1KiB) re_sum=1(0KiB) full:work=3200 false=110 untrk=64 \
             cmds=9000(805KiB) track=3000 detach=7 forgot=3000(900KiB) forget_calls=3300 again=- seen=-]"
        );
        assert_eq!(churn_text(&[0; UPLOAD_CHURN], false), "forgot=0(0KiB) forget_calls=0 again=- seen=-");
        assert_eq!(lead_text(&mut [], 0), "lead_ms=-");
        assert_eq!(lead_text(&mut [], 7), "lead_ms=-(n=0 unk=7)");
        assert_eq!(lead_text(&mut [8], 0), "lead_ms=8/8/8(n=1 unk=0)");
        let before = [5, 4, 3, 2, 1 << 20, 1, 0, 0, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(evict_text_at(&before, &before, 1.0), "");
        let spans_only = [5, 4, 43, 2, 1 << 20, 1, 0, 0, 3, 0, 0, 0, 0, 58_000_000, 1, 0, 0, 0, 0, 0];
        assert_eq!(evict_text_at(&spans_only, &before, 1.0), "[tex=0/0 spans=40/0 bw=58.0/1]");
        let now = [905, 260, 43, 2, 81 << 20, 2, 7 << 30, 3 << 29, 10, 4, 9, 0, 0, 0, 0, 1, 0, 2_500_000, 1, 3763];
        assert_eq!(
            evict_text_at(&now, &before, 1.0),
            "[tex=900/256 spans=40/0 bytes=80M full=1 lb=7.00G ub=1.50G trk=7 gw=4/9 scan=2.5/1 capped=1 fb=0 rest=3763]"
        );
        let remade = [5, 4, 3, 2, 1 << 20, 1, 0, 0, 3, 0, 0, 6, 2, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(evict_text_at(&remade, &before, 1.0), "[tex=0/0 spans=0/0 remade=6(gw=2)]");
    }

    #[test]
    fn scopes_add_and_deltas_move_on() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        force(true);
        let mut frame = Snap::default();
        let mut window = Snap::default();
        let _ = take_frame(&mut frame);
        let _ = take_window(&mut window);
        {
            let _t = scope(Slot::SwSync);
            std::thread::sleep(std::time::Duration::from_millis(3));
        }
        add_ticks(Slot::SwSync, 0);
        let d = take_frame(&mut frame);
        let i = Slot::SwSync as usize;
        assert_eq!(d.count[i], 2);
        assert!(d.ms(d.ticks[i]) >= 2.5, "{}", d.ms(d.ticks[i]));
        assert!(d.ms(d.max[i]) >= 2.5);
        assert!(d.text(1.0).contains("t.sw.sync="), "{}", d.text(1.0));
        // The frame read moved on; the window still holds the call.
        let d = take_frame(&mut frame);
        assert_eq!(d.count[i], 0);
        assert_eq!(d.max[i], 0);
        let w = take_window(&mut window);
        assert_eq!(w.count[i], 2);
        assert!(w.per_frame(1.0).contains("sw.sync="));
    }

    fn spin(us: u64) {
        let at = Instant::now();
        while at.elapsed() < std::time::Duration::from_micros(us) {
            std::hint::spin_loop();
        }
    }

    #[test]
    fn traced_scopes_follow_their_mode_and_the_threshold() {
        use crate::diag_trace::{Ev, collect};
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        force_trace(200, 100, 500);
        let got = collect(|| {
            // Always: written however short.
            drop(scope(Slot::SwSignal));
            // By length: short, dropped; long, written (with its size).
            drop(scope(Slot::WatchRemapped));
            {
                let _t = scope_with(Slot::MemWrap, 77);
                spin(700);
            }
            // Not traced at all.
            drop(scope(Slot::QWait));
            // A window (ds.worker): short with short stages, all dropped.
            {
                let _w = scope(Slot::DsWorker);
                drop(scope(Slot::DsWorkerPagesCopy));
            }
            // A short window with one long stage: the window and its
            // other (short) stages are written too.
            {
                let _w = scope(Slot::DsWorker);
                drop(scope(Slot::DsWorkerPagesView));
                let _p = scope(Slot::DsWorkerPagesCopy);
                spin(700);
            }
            assert!(crate::diag_trace::last_window_kept());
        });
        force(false);
        let spans: Vec<(&str, u64)> =
            got.iter().filter(|r| r.event() == Ev::Span as u16).map(|r| (NAMES[usize::from(r.sub())], r.b())).collect();
        assert_eq!(
            spans,
            [("sw.signal", 0), ("mem.wrap", 77), ("ds.worker.pages.copy", 0), ("ds.worker.pages.view", 0), ("ds.worker", 0)]
        );
        assert!(got.iter().all(|r| r.event() == Ev::Span as u16));
        assert!(got[1].a() as f64 * ns_per_tick() >= 600e3, "start and length in one record");
    }

    #[test]
    fn holds_and_waits_are_written_by_length_or_when_waited_for() {
        use crate::diag_trace::{Ev, HOLD_WAITED, collect, lock};
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        force_trace(200, 100, 500);
        let l = std::sync::Arc::new(RwLock::new(0));
        fn w(l: &RwLock<i32>) -> Held<RwLockWriteGuard<'_, i32>> {
            write_held(l, Slot::LockBuildingW, Slot::HoldBuildingW, Slot::HoldBuildingWWrap, locks::BUILDING_W)
        }
        let got = collect(|| {
            // Short: nothing. Long: a record.
            drop(w(&l));
            {
                let _h = read_held(&l, Slot::LockBuildingR, Slot::HoldBuildingR, Slot::HoldBuildingRPump, locks::BUILDING_R);
                spin(300);
            }
        });
        let holds: Vec<_> = got.iter().filter(|r| r.event() == Ev::Hold as u16).collect();
        assert_eq!(holds.len(), 1, "{got:?}");
        assert_eq!(holds[0].sub(), Slot::HoldBuildingRPump as u16);
        assert_eq!(holds[0].b() & 0xffff, u64::from(lock::BUILDING), "a reader");
        // A short writer hold that another thread waited 100 µs or more for
        // is written (flagged); the waiter's wait too, on its thread.
        let held = w(&l);
        let l2 = l.clone();
        let waiter = std::thread::spawn(move || collect(|| drop(write(&l2, Slot::LockBuildingW))));
        let at = Instant::now();
        while !crate::diag_trace::long_waiter(lock::BUILDING, ticks()) && at.elapsed().as_secs() < 5 {
            spin(100);
        }
        spin(1000);
        let got = collect(|| drop(held));
        let waits = waiter.join().unwrap();
        force(false);
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].b() >> 16 & 0xffff, HOLD_WAITED, "{got:?}");
        assert_eq!(got[0].b() & 0xffff, u64::from(lock::BUILDING) | 1 << 8, "a writer");
        assert_eq!(waits.len(), 1, "{waits:?}");
        assert_eq!(waits[0].event(), Ev::Wait as u16);
        assert_eq!(waits[0].sub(), u16::from(lock::BUILDING) | 1 << 8);
        assert_eq!(waits[0].b(), Slot::LockBuildingW as u64);
        assert!(waits[0].a() as f64 * ns_per_tick() >= 1000e3);
    }

    #[test]
    fn frame_totals_go_to_the_trace_for_locks_and_traced_slots() {
        use crate::diag_trace::{Ev, collect};
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        force(true);
        let mut snap = Snap::default();
        let _ = take_frame(&mut snap);
        add_ticks(Slot::HoldBuildingRDescMirror, 5);
        add_ticks(Slot::HoldBuildingRDescMirror, 7);
        add_ticks(Slot::SwSignal, 3);
        add_ticks(Slot::QWait, 3);
        let d = take_frame(&mut snap);
        force(false);
        let got = collect(|| d.trace_aggregates(42));
        let agg: Vec<(&str, u64, u64)> = got
            .iter()
            .filter(|r| r.event() == Ev::Agg as u16)
            .map(|r| (NAMES[usize::from(r.sub())], r.a(), r.b()))
            .collect();
        assert!(agg.contains(&("hold.building_r.desc_mirror", 2, 12)), "{agg:?}");
        assert!(agg.contains(&("sw.signal", 1, 3)), "{agg:?}");
        assert!(!agg.iter().any(|a| a.0 == "q.wait"), "not traced: no total");
    }

    /// mac: what one scope costs here (printed; run with
    /// --nocapture): a full scope, a phase scope with MACBOX_DIAG_PHASES on
    /// and off, a probed scope with the slow steps off.
    #[test]
    fn diag_scope_costs_are_printed() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        const N: u32 = 200_000;
        let per = |f: &dyn Fn()| {
            let at = Instant::now();
            for _ in 0..N {
                f();
            }
            at.elapsed().as_nanos() as f64 / f64::from(N)
        };
        force_phases(false);
        let off = per(&|| drop(std::hint::black_box(phase(Slot::XmemUnmapUntil))));
        let probed_off = per(&|| drop(std::hint::black_box(probed(Slot::XmemUnmapUntil))));
        force_phases(true);
        let on = per(&|| drop(std::hint::black_box(phase(Slot::XmemUnmapUntil))));
        let full = per(&|| drop(std::hint::black_box(scope(Slot::XmemUnmapUntil))));
        force(false);
        eprintln!(
            "diag scope cost (ns per call): scope {full:.1}, phase on {on:.1}, phase off {off:.1}, probed (steps off) {probed_off:.1}"
        );
        assert!(off < on, "an idle phase scope costs less than a timed one");
    }

    #[test]
    fn contended_locks_are_timed() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        force(true);
        let m = std::sync::Arc::new(Mutex::new(0));
        let mut snap = Snap::default();
        let _ = take_frame(&mut snap);
        let held = m.lock().unwrap();
        let m2 = m.clone();
        let t = std::thread::spawn(move || {
            *lock(&m2, Slot::LockCompletion) += 1;
        });
        std::thread::sleep(std::time::Duration::from_millis(5));
        drop(held);
        t.join().unwrap();
        let d = take_frame(&mut snap);
        let i = Slot::LockCompletion as usize;
        assert_eq!(d.count[i], 1);
        assert!(d.ms(d.ticks[i]) >= 3.0);
        // Free: not timed.
        drop(lock(&m, Slot::LockCompletion));
        assert_eq!(take_frame(&mut snap).count[i], 0);
    }
}
