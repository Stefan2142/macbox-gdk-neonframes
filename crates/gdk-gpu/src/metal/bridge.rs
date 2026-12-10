//! mac: the calls into `macbox_metal.so`, the unix side of the Metal
//! backend (built with the stub DLL by tools/macos/metal-bridge.sh).
//!
//! Wine loads the stub `macbox_metal.dll` as a builtin DLL and binds the
//! library to it, when the library's folder is on `WINEDLLPATH`. The stub
//! has to be found first: by its full path in `MACBOX_METAL_DLL`, else
//! beside gdk-run.exe (Wine does not search `WINEDLLPATH` for a builtin it
//! is asked for by name). `NtQueryVirtualMemory` with class 1000 gives the
//! library's handle, and ntdll's `__wine_unix_call(handle, code, args)`
//! runs entry `code` of its `__wine_unix_call_funcs` with `args`.
//!
//! The argument structs below hold only 64-bit words and byte arrays, so
//! Win64 and SysV lay them out alike. They must match the library's; [`ABI`]
//! is checked at [`Call::Init`].

use std::ffi::c_void;

use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};

/// The library's version of the entries, structs and stream commands;
/// raised with any change (tools/macos/metal-bridge.sh has the same).
pub(crate) const ABI: u64 = 30;

/// The library's entries, by their index in `__wine_unix_call_funcs`.
#[derive(Clone, Copy, Debug)]
#[repr(u32)]
pub(crate) enum Call {
    Init = 0,
    Nop = 1,
    Layer = 2,
    Present = 3,
    Wrap = 4,
    Release = 5,
    Pipeline = 6,
    Submit = 7,
    Wait = 8,
    Texture = 9,
    Sampler = 10,
    #[cfg(test)]
    Region = 11,
    Graphics = 12,
    Depth = 13,
    View = 14,
    BufferView = 15,
    NewBuffer = 16,
    #[cfg(all(test, macbox_dxc_metal))]
    ArchiveStats = 17,
    ThreadQos = 18,
    ThreadCpu = 19,
    TaskEvents = 20,
    /// the heartbeat probe (`crate::diag_heartbeat`).
    HeartbeatStart = 21,
    HeartbeatTake = 22,
    HeartbeatCost = 23,
    /// the memory account (`crate::diag_acct`).
    AcctRead = 24,
    AcctWalk = 25,
}

/// `crate::diag_acct`: the bridge's `AL_*` ledger entries (by name
/// from xnu's per-task ledger template), `AV_*` task_vm_info words, `AR_*`
/// rusage words, malloc zones handed out, zone name bytes, `AM_*` Metal
/// counters and `AK_*` object kinds; same order as in metal-bridge.sh.
pub(crate) const ACCT_LED: usize = 30;
pub(crate) const ACCT_VM: usize = 25;
pub(crate) const ACCT_RU: usize = 7;
pub(crate) const ACCT_MZ: usize = 16;
pub(crate) const ACCT_MZ_NAME: usize = 24;
pub(crate) const ACCT_MTL: usize = 29;
pub(crate) const ACCT_KINDS: usize = 11;
pub(crate) const ACCT_TAGS: usize = 256;

/// The process's memory as the bridge reads it (`acct_read`): `ok` bits 0-4
/// for ledger, task_vm_info, rusage, malloc zones, Metal; each part's ns;
/// then the parts (indices: `crate::diag_acct`).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct AcctReadArgs {
    pub(crate) ok: u64,
    pub(crate) ns: [u64; 5],
    pub(crate) led: [i64; ACCT_LED],
    pub(crate) vm: [u64; ACCT_VM],
    pub(crate) ru: [u64; ACCT_RU],
    pub(crate) mz_n: u64,
    pub(crate) mz: [[u64; 3]; ACCT_MZ],
    pub(crate) mz_name: [[u8; ACCT_MZ_NAME]; ACCT_MZ],
    pub(crate) mtl: [u64; ACCT_MTL],
    pub(crate) made: [u64; ACCT_KINDS],
    pub(crate) gone: [u64; ACCT_KINDS],
}
const _: () = assert!(size_of::<AcctReadArgs>() == 1728);

impl Default for AcctReadArgs {
    fn default() -> Self {
        AcctReadArgs {
            ok: 0,
            ns: [0; 5],
            led: [0; ACCT_LED],
            vm: [0; ACCT_VM],
            ru: [0; ACCT_RU],
            mz_n: 0,
            mz: [[0; 3]; ACCT_MZ],
            mz_name: [[0; ACCT_MZ_NAME]; ACCT_MZ],
            mtl: [0; ACCT_MTL],
            made: [0; ACCT_KINDS],
            gone: [0; ACCT_KINDS],
        }
    }
}

/// The whole map by VM tag (`acct_walk`): per tag virtual, resident, dirty,
/// swapped bytes and regions; the walk's ns, regions, longest single call.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct AcctWalkArgs {
    pub(crate) ok: u64,
    pub(crate) ns: u64,
    pub(crate) regions: u64,
    pub(crate) max_call_ns: u64,
    pub(crate) tag: [[u64; 5]; ACCT_TAGS],
}
const _: () = assert!(size_of::<AcctWalkArgs>() == 10272);

impl Default for AcctWalkArgs {
    fn default() -> Self {
        AcctWalkArgs { ok: 0, ns: 0, regions: 0, max_call_ns: 0, tag: [[0; 5]; ACCT_TAGS] }
    }
}

/// `crate::diag_heartbeat`: the bridge's legs, in its `HB_*` order
/// (R, P, M, T, S, L).
pub(crate) const HB_LEGS: usize = 6;

/// Starts the bridge's heartbeat thread (`heartbeat_start`): the period in;
/// out what it chose (ring samples, S's ns and every how many wakes it
/// spins, the QoS class asked and got, the page and pool sizes, whether the
/// process runs under Rosetta).
#[repr(C)]
pub(crate) struct HeartbeatStartArgs {
    pub(crate) period_us: u64,
    pub(crate) ok: u64,
    pub(crate) cap: u64,
    pub(crate) spin_ns: u64,
    pub(crate) spin_every: u64,
    pub(crate) qos_asked: u64,
    pub(crate) qos_got: u64,
    pub(crate) page: u64,
    pub(crate) pool_pages: u64,
    pub(crate) translated: u64,
    pub(crate) err: [u8; 128],
}

/// The bridge legs' samples since the last take (`heartbeat_take`; `n_s`
/// of them with S): per leg max and p99 (ns), the worst single sample (leg,
/// ns, its rise above its leg's minimum, wall-clock ns, ns before the call),
/// drops, overruns and errors since the last take,
/// `MTLDevice.currentAllocatedSize` and its read's ns.
#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
pub(crate) struct HeartbeatTakeArgs {
    pub(crate) ok: u64,
    pub(crate) n: u64,
    pub(crate) n_s: u64,
    pub(crate) max: [u64; HB_LEGS],
    pub(crate) p99: [u64; HB_LEGS],
    pub(crate) worst_leg: u64,
    pub(crate) worst_ns: u64,
    pub(crate) worst_rise: u64,
    pub(crate) worst_wall_ns: u64,
    pub(crate) worst_ago_ns: u64,
    pub(crate) dropped: u64,
    pub(crate) overruns: u64,
    pub(crate) errors: u64,
    pub(crate) gcur: u64,
    pub(crate) gcur_ns: u64,
}

/// The bridge probe's cost so far (`heartbeat_cost`): its thread's CPU, how
/// long it has run, samples taken and drained, drops, overruns, errors, pool
/// remaps and the longest, the longest `currentAllocatedSize` read.
#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
pub(crate) struct HeartbeatCostArgs {
    pub(crate) ok: u64,
    pub(crate) cpu_ns: u64,
    pub(crate) run_ns: u64,
    pub(crate) samples: u64,
    pub(crate) drained: u64,
    pub(crate) dropped: u64,
    pub(crate) overruns: u64,
    pub(crate) errors: u64,
    pub(crate) recycles: u64,
    pub(crate) recycle_max_ns: u64,
    pub(crate) gcur_max_ns: u64,
}

/// The calling thread's processor time (`thread_cpu`): user + system, ns.
#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
pub(crate) struct ThreadCpuArgs {
    pub(crate) ns: u64,
    pub(crate) ok: u64,
}

/// Set once [`Call::Init`] accepted our [`ABI`]: only then may entries the
/// library may lack (an older library has fewer, and Wine does not check
/// the index) be called from anywhere.
pub(crate) static ABI_OK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// mac: the calling thread's processor time so far (ns, user + system),
/// through the library; `None` before the Metal backend started (or
/// without it). Never loads anything: no loader call, no lock.
#[inline]
pub(crate) fn thread_cpu_ns() -> Option<u64> {
    if !ABI_OK.load(std::sync::atomic::Ordering::Acquire) {
        return None;
    }
    let bridge = SHARED.get()?;
    let mut a = ThreadCpuArgs::default();
    // SAFETY: the entry's struct; the library's ABI was checked at init.
    let status = unsafe { bridge.call(Call::ThreadCpu, &mut a) };
    (status == 0 && a.ok != 0).then_some(a.ns)
}

/// mac: the process's and the machine's VM counters (`task_events`): the
/// process's faults, pageins, cow_faults, csw (`task_info(TASK_EVENTS_INFO)`,
/// 32-bit counters), the machine's pageins, decompressions, compressions,
/// swapins (`host_statistics64(HOST_VM_INFO64)`); `ok` bit 0 / 1: each read.
/// `host`, from the same machine read: free, wired and
/// compressor-occupied pages, and the host page size.
#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
pub(crate) struct TaskEventsArgs {
    pub(crate) v: [u64; 8],
    pub(crate) ok: u64,
    pub(crate) host: [u64; 4],
}

/// mac: [`TaskEventsArgs`]'s counters now (`crate::diag_step`'s `vm=`), if
/// both reads worked; `None` before the Metal backend started.
pub(crate) fn task_events() -> Option<[u64; 8]> {
    task_events_host().map(|(v, _)| v)
}

/// mac: [`task_events`] with the machine's pages (`host`).
pub(crate) fn task_events_host() -> Option<([u64; 8], [u64; 4])> {
    if !ABI_OK.load(std::sync::atomic::Ordering::Acquire) {
        return None;
    }
    let bridge = SHARED.get()?;
    let mut a = TaskEventsArgs::default();
    // SAFETY: the entry's struct; the library's ABI was checked at init.
    let status = unsafe { bridge.call(Call::TaskEvents, &mut a) };
    (status == 0 && a.ok == 3).then_some((a.v, a.host))
}

/// Request to set the calling Darwin thread's QoS class and optional Mach
/// real-time time-constraint policy (`set_thread_qos`).
#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
pub(crate) struct ThreadQosArgs {
    pub(crate) qos_class: u64,
    pub(crate) relative: u64,
    pub(crate) rt_period_ns: u64,
    pub(crate) rt_comp_ns: u64,
    pub(crate) rt_constraint_ns: u64,
    pub(crate) ok: u64,
    pub(crate) qos_rc: u64,
    pub(crate) rt_kr: u64,
}

/// A shared, untracked Metal buffer (`make_buffer`).
#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
pub(crate) struct NewBufferArgs {
    pub(crate) len: u64,
    /// Bit 0 (`1`): skip zero-filling reused heap memory (caller overwrites).
    pub(crate) flags: u64,
    pub(crate) ok: u64,
    pub(crate) handle: u64,
    pub(crate) gpu: u64,
    pub(crate) cpu: u64,
}

/// A typed buffer view: a texture buffer over a buffer (`make_buffer_view`).
#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
pub(crate) struct BufferViewArgs {
    pub(crate) buffer: u64,
    pub(crate) offset: u64,
    pub(crate) width: u64,
    pub(crate) format: u64,
    pub(crate) bytes_per_texel: u64,
    pub(crate) ok: u64,
    pub(crate) handle: u64,
    pub(crate) resource_id: u64,
}

/// A texture view: format, `MTLTextureType`, levels and slices, and a
/// swizzle (`MTLTextureSwizzle` per channel in bytes 0-3; 0: identity).
#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
pub(crate) struct ViewArgs {
    pub(crate) texture: u64,
    pub(crate) format: u64,
    pub(crate) kind: u64,
    pub(crate) level: u64,
    pub(crate) levels: u64,
    pub(crate) slice: u64,
    pub(crate) slices: u64,
    pub(crate) swizzle: u64,
    pub(crate) ok: u64,
    pub(crate) handle: u64,
    pub(crate) resource_id: u64,
}

#[repr(C)]
pub(crate) struct InitArgs {
    pub(crate) abi: u64,
    pub(crate) ok: u64,
    /// PE words the library writes: the last serial finished, and the count
    /// of command buffers that ended in an error.
    pub(crate) completion: u64,
    pub(crate) errors: u64,
    /// A PE word the library adds each command buffer's GPU time to (ns).
    pub(crate) gpu_ns: u64,
    pub(crate) max_buffer: u64,
    pub(crate) working_set: u64,
    pub(crate) unified: u64,
    pub(crate) max_samplers: u64,
    /// The pipeline cache folder (`MACBOX_METAL_CACHE`, else
    /// `MACBOX_CACHE_DIR`; a POSIX or Wine `Z:` path), NUL-ended; empty: none.
    pub(crate) cache: [u8; 1024],
    pub(crate) name: [u8; 64],
    pub(crate) err: [u8; 128],
}

#[repr(C)]
pub(crate) struct LayerArgs {
    pub(crate) hwnd: u64,
    pub(crate) ok: u64,
    pub(crate) width: u64,
    pub(crate) height: u64,
    pub(crate) err: [u8; 128],
}

#[repr(C)]
#[derive(Default)]
pub(crate) struct PresentArgs {
    pub(crate) frame: u64,
    pub(crate) refit: u64,
    /// A texture handle to show, or 0 for the placeholder clear.
    pub(crate) texture: u64,
    /// A texture blended over it by its alpha, or 0.
    pub(crate) overlay: u64,
    pub(crate) ok: u64,
    pub(crate) width: u64,
    pub(crate) height: u64,
    pub(crate) cpu_ns: u64,
    pub(crate) waited_ns: u64,
    /// The library's clock (ns) when it filled the call timers (0: off).
    pub(crate) now_ns: u64,
    /// mac: per call kind ([`CALL_NAMES`]) since the last present: count,
    /// total ns, longest ns (`MACBOX_METAL_STATS`).
    pub(crate) calls: [[u64; 3]; CALL_KINDS],
    /// Calls of 1 ms or more since the last present: how many are in
    /// `slow`, and how many more were not handed out.
    pub(crate) slow_n: u64,
    pub(crate) slow_lost: u64,
    /// Kind, end (library ns), length (ns), Darwin thread id.
    pub(crate) slow: [[u64; 4]; SLOW_OUT],
    /// mac: this call's parts in ns ([`PRESENT_PHASES`]' slots).
    pub(crate) ph: [u64; 7],
    /// mac: 1 once the residency words below were filled.
    pub(crate) res_ok: u64,
    /// Residency commits since the last present, and the first
    /// [`crate::diag_mem::REC_OUT`] of them: path | set << 8, adds, removes,
    /// add bytes, remove bytes, ns.
    pub(crate) res_n: u64,
    pub(crate) res: [[u64; 6]; crate::diag_mem::REC_OUT],
    /// Per path since start: commits, adds, removes, their bytes, ns,
    /// removal-only commits, removals carried by commits with additions,
    /// ns of the removal-only commits.
    pub(crate) res_tot: [[u64; crate::diag_mem::TOT]; crate::diag_mem::PATHS],
    /// Removals applied but not committed: count, bytes; then 4 words for
    /// `MACBOX_RES_REMOVE_LAZY` (zero without it).
    pub(crate) lazy: [u64; 6],
    /// In: the bytes the protections hold back outside the
    /// bridge (`MACBOX_HELD_LIMIT_MIB` is shared with its pending removals).
    pub(crate) held: u64,
}

/// mac: the slots of [`PresentArgs::ph`], in order.
pub(crate) const PRESENT_PHASES: [crate::diag_time::Slot; 7] = {
    use crate::diag_time::Slot::*;
    [
        PresentBridgeLock,
        PresentBridgeDrawable,
        PresentBridgeCbNew,
        PresentBridgeResLock,
        PresentBridgeResCommit,
        PresentBridgeMfx,
        PresentBridgeCbCommit,
    ]
};

/// mac: the slots of [`SubmitArgs::ph`], in order.
pub(crate) const SUBMIT_PHASES: [crate::diag_time::Slot; 12] = {
    use crate::diag_time::Slot::*;
    [
        SwBatchCommitLock,
        SwBatchCommitCbNew,
        SwBatchCommitResLock,
        SwBatchCommitResCommit,
        SwBatchCommitDraw,
        SwBatchCommitDispatch,
        SwBatchCommitIndirect,
        SwBatchCommitCopy,
        SwBatchCommitPass,
        SwBatchCommitState,
        SwBatchCommitUpscale,
        SwBatchCommitCbCommit,
    ]
};

/// mac: a bridge call's parts (ns) into their timer slots (with
/// the timers on; one call each with a part above 0).
pub(crate) fn add_phases(slots: &[crate::diag_time::Slot], ns: &[u64]) {
    if !crate::diag_time::on() {
        return;
    }
    let npt = crate::diag_time::ns_per_tick();
    for (&slot, &v) in slots.iter().zip(ns) {
        if v != 0 {
            crate::diag_time::add_ticks(slot, ((v as f64 / npt) as u64).max(1));
        }
    }
}

/// mac: the library's timed call kinds, in its `BT_*` order.
pub(crate) const CALL_NAMES: [&str; CALL_KINDS] = [
    "res_commit_main",
    "res_commit_wraps",
    "res_add",
    "res_remove",
    "wrap",
    "wrap_retry",
    "new_buffer",
    "new_texture",
    "new_heap",
    "cb_commit",
    "event_wait",
    "compiler_wait",
    "next_drawable",
    "mfx_encode",
    "archive_add",
    "archive_save",
    "res_commit_eager_main",
    "res_commit_eager_wraps",
    // the submit and present calls' parts (metal-bridge.sh `BT_SUBMIT`..).
    "submit",
    "submit_lock",
    "present",
    "present_lock",
    "cb_new",
    "res_lock",
    "k_draw",
    "k_dispatch",
    "k_indirect",
    "k_copy",
    "k_pass",
    "k_state",
    "k_upscale",
];
pub(crate) const CALL_KINDS: usize = 31;
/// Slow calls handed out per present at most (`BT_SLOW_OUT`).
pub(crate) const SLOW_OUT: usize = 16;

/// mac: `b.<name>=<ms>(n=<calls>,max=<ms>)` for each call kind with at
/// least `min_ms` in `calls` (space-separated; empty if none).
pub(crate) fn calls_text(calls: &[[u64; 3]; CALL_KINDS], min_ms: f64) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    for (name, [n, ns, max]) in CALL_NAMES.iter().zip(calls) {
        let ms = *ns as f64 / 1e6;
        if *n == 0 || ms < min_ms {
            continue;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        let _ = write!(out, "b.{name}={ms:.1}(n={n},max={:.1})", *max as f64 / 1e6);
    }
    out
}

#[repr(C)]
#[derive(Default)]
pub(crate) struct WrapArgs {
    pub(crate) va: u64,
    pub(crate) len: u64,
    pub(crate) ok: u64,
    pub(crate) handle: u64,
    pub(crate) gpu: u64,
}

#[repr(C)]
pub(crate) struct ReleaseArgs {
    pub(crate) handle: u64,
}

#[repr(C)]
pub(crate) struct PipelineArgs {
    /// 0: compute.
    pub(crate) kind: u64,
    pub(crate) dxil: u64,
    pub(crate) len: u64,
    pub(crate) ok: u64,
    pub(crate) handle: u64,
    pub(crate) threads: [u64; 3],
    pub(crate) convert_us: u64,
    pub(crate) build_us: u64,
    pub(crate) err: [u8; 256],
}

/// A render pipeline: `kind` 1, vertex and fragment programs; 2, mesh and
/// fragment. Formats are `MTLPixelFormat` values; each `blend` word packs
/// one target (see [`blend_word`]); `topology` is a vertex pipeline's
/// `MTLPrimitiveTopologyClass`. `threads` returns a mesh program's group size.
/// One vertex input of an input layout (`graphics_args.input`): the
/// converter's name for it (semantic in lower case, then its index),
/// `MTLVertexFormat`, byte offset, the title's slot, per instance, step rate.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct VertexInput {
    pub(crate) name: [u8; 40],
    pub(crate) format: u64,
    pub(crate) offset: u64,
    pub(crate) slot: u64,
    pub(crate) instanced: u64,
    pub(crate) step_rate: u64,
}

impl Default for VertexInput {
    fn default() -> Self {
        VertexInput { name: [0; 40], format: 0, offset: 0, slot: 0, instanced: 0, step_rate: 0 }
    }
}

#[repr(C)]
pub(crate) struct GraphicsArgs {
    pub(crate) kind: u64,
    pub(crate) first: u64,
    pub(crate) first_len: u64,
    pub(crate) geometry: u64,
    pub(crate) geometry_len: u64,
    pub(crate) fragment: u64,
    pub(crate) fragment_len: u64,
    pub(crate) colors: [u64; 8],
    pub(crate) depth: u64,
    pub(crate) stencil: u64,
    pub(crate) samples: u64,
    pub(crate) alpha_to_coverage: u64,
    pub(crate) topology: u64,
    pub(crate) blend: [u64; 8],
    pub(crate) inputs: u64,
    pub(crate) input: [VertexInput; 16],
    pub(crate) ok: u64,
    pub(crate) handle: u64,
    pub(crate) threads: [u64; 3],
    pub(crate) convert_us: u64,
    pub(crate) build_us: u64,
    pub(crate) err: [u8; 256],
}

/// One render target's blend state as the library reads it: enabled,
/// source, destination and operation for colour, then for alpha
/// (`MTLBlendFactor`, `MTLBlendOperation`), and the `MTLColorWriteMask`.
pub(crate) fn blend_word(enabled: bool, color: [u64; 3], alpha: [u64; 3], mask: u64) -> u64 {
    u64::from(enabled)
        | color[0] << 1
        | color[1] << 6
        | color[2] << 11
        | alpha[0] << 14
        | alpha[1] << 19
        | alpha[2] << 24
        | (mask & 15) << 27
}

/// A depth-stencil state: `MTLCompareFunction` values; per face (front,
/// back) the `MTLStencilOperation`s for stencil fail, depth fail and pass,
/// and the stencil compare.
#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
pub(crate) struct DepthArgs {
    pub(crate) compare: u64,
    pub(crate) write: u64,
    pub(crate) stencil: u64,
    pub(crate) front: [u64; 4],
    pub(crate) back: [u64; 4],
    pub(crate) read_mask: u64,
    pub(crate) write_mask: u64,
    pub(crate) ok: u64,
    pub(crate) handle: u64,
}

#[repr(C)]
#[derive(Default)]
pub(crate) struct SubmitArgs {
    pub(crate) stream: u64,
    pub(crate) words: u64,
    pub(crate) ok: u64,
    pub(crate) serial: u64,
    pub(crate) bad: u64,
    /// mac: this call's parts in ns ([`SUBMIT_PHASES`]' slots).
    pub(crate) ph: [u64; 12],
    /// mac (`MACBOX_DRAIN_BEFORE`): drain commands met, those with nothing
    /// encoded before them (no command buffer committed), and the ns spent
    /// in them (commit, new command buffer and, with `:wait`, the wait).
    pub(crate) drains: u64,
    pub(crate) drain_empty: u64,
    pub(crate) drain_ns: u64,
}

#[repr(C)]
#[derive(Default)]
pub(crate) struct WaitArgs {
    pub(crate) serial: u64,
    pub(crate) timeout_ms: u64,
    pub(crate) done: u64,
}

/// `MTLTextureType`, `MTLPixelFormat`, `MTLTextureUsage` and `MTLStorageMode`
/// values as the library passes them on.
#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
pub(crate) struct TextureArgs {
    pub(crate) kind: u64,
    pub(crate) format: u64,
    pub(crate) width: u64,
    pub(crate) height: u64,
    pub(crate) depth: u64,
    pub(crate) layers: u64,
    pub(crate) levels: u64,
    pub(crate) samples: u64,
    pub(crate) usage: u64,
    pub(crate) storage: u64,
    pub(crate) ok: u64,
    pub(crate) handle: u64,
    pub(crate) resource_id: u64,
}

/// `MTLSamplerMinMagFilter`, `MTLSamplerMipFilter`, `MTLSamplerAddressMode`,
/// `MTLCompareFunction` and `MTLSamplerBorderColor` values; LOD clamps as
/// float bits.
#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
pub(crate) struct SamplerArgs {
    pub(crate) min: u64,
    pub(crate) mag: u64,
    pub(crate) mip: u64,
    pub(crate) u: u64,
    pub(crate) v: u64,
    pub(crate) w: u64,
    pub(crate) compare: u64,
    pub(crate) anisotropy: u64,
    pub(crate) lod_min: u64,
    pub(crate) lod_max: u64,
    pub(crate) border: u64,
    pub(crate) normalized: u64,
    pub(crate) ok: u64,
    pub(crate) handle: u64,
    pub(crate) resource_id: u64,
}

/// The pipeline archive's counters (`archive_stats`); `flush` first waits
/// for queued registrations and writes the shard if it changed.
#[cfg(all(test, macbox_dxc_metal))]
#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
pub(crate) struct ArchiveStatsArgs {
    pub(crate) flush: u64,
    /// Whether new pipelines are recorded into a shard at all.
    pub(crate) enabled: u64,
    pub(crate) hits: u64,
    pub(crate) misses: u64,
    /// Shards read at start, and shards written since.
    pub(crate) shards_loaded: u64,
    pub(crate) shards_written: u64,
    pub(crate) add_failures: u64,
    pub(crate) save_failures: u64,
    pub(crate) rename_failures: u64,
}

#[cfg(test)]
#[repr(C)]
#[derive(Default)]
pub(crate) struct RegionArgs {
    pub(crate) texture: u64,
    /// 1 uploads from `memory`, 0 reads into it.
    pub(crate) write: u64,
    pub(crate) level: u64,
    pub(crate) slice: u64,
    pub(crate) x: u64,
    pub(crate) y: u64,
    pub(crate) z: u64,
    pub(crate) width: u64,
    pub(crate) height: u64,
    pub(crate) depth: u64,
    pub(crate) memory: u64,
    pub(crate) row_bytes: u64,
    pub(crate) image_bytes: u64,
    pub(crate) ok: u64,
}

/// A NUL-ended byte array as text.
pub(crate) fn text(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

type UnixCall = unsafe extern "system" fn(u64, u32, *mut c_void) -> i32;
type QueryMemory = unsafe extern "system" fn(*mut c_void, *const c_void, i32, *mut c_void, usize, *mut usize) -> i32;

/// The loaded library.
#[derive(Clone, Copy)]
pub(crate) struct Bridge {
    handle: u64,
    unix_call: UnixCall,
}

static SHARED: std::sync::OnceLock<Bridge> = std::sync::OnceLock::new();

/// The library once loaded (`crate::diag_heartbeat`'s start); `None` before.
pub(crate) fn shared() -> Option<Bridge> {
    SHARED.get().copied()
}

/// Promotes the calling macOS thread to `QOS_CLASS_USER_INTERACTIVE` (0x21)
/// and optionally Mach `THREAD_TIME_CONSTRAINT_POLICY` (when `realtime` is
/// true) through the Metal Unix bridge so Apple Silicon keeps it on P-cores.
/// Returns `(ok, status, qos_rc, rt_kr)`.
pub(crate) fn promote_current_thread_qos(realtime: bool) -> (bool, i32, i64, i64) {
    const QOS_CLASS_USER_INTERACTIVE: u64 = 0x21;
    let bridge = if let Some(&b) = SHARED.get() {
        b
    } else if let Ok(b) = Bridge::load() {
        let _ = SHARED.set(b);
        b
    } else {
        return (false, -1, -1, -1);
    };
    let mut args = ThreadQosArgs {
        qos_class: QOS_CLASS_USER_INTERACTIVE,
        relative: 0,
        rt_period_ns: if realtime { 5_333_333 } else { 0 },
        rt_comp_ns: if realtime { 4_800_000 } else { 0 },
        rt_constraint_ns: if realtime { 5_200_000 } else { 0 },
        ok: 0,
        qos_rc: 0,
        rt_kr: 0,
    };
    // SAFETY: `ThreadQosArgs` matches `struct thread_qos_args` in `metal-bridge.sh`.
    let status = unsafe { bridge.call(Call::ThreadQos, &mut args) };
    (status == 0 && args.ok != 0, status, args.qos_rc as i64, args.rt_kr as i64)
}

/// `NtQueryVirtualMemory`'s class for a module's unix library (Wine's
/// `MemoryWineUnixFuncs`).
const WINE_UNIX_FUNCS: i32 = 1000;

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

impl Bridge {
    /// Loads the stub and finds its unix library.
    pub(crate) fn load() -> Result<Bridge, String> {
        let path = std::env::var("MACBOX_METAL_DLL").unwrap_or_else(|_| "macbox_metal.dll".into());
        // SAFETY: plain loader calls with NUL-ended names; the function
        // pointers have the types of Wine's exports.
        unsafe {
            let module = LoadLibraryW(wide(&path).as_ptr());
            if module.is_null() {
                return Err(format!(
                    "{path} did not load (set MACBOX_METAL_DLL to the stub's path, and put its folder's parent on WINEDLLPATH)"
                ));
            }
            let ntdll = GetModuleHandleW(wide("ntdll.dll").as_ptr());
            let query = GetProcAddress(ntdll, c"NtQueryVirtualMemory".as_ptr().cast());
            let call = GetProcAddress(ntdll, c"__wine_unix_call".as_ptr().cast());
            let (Some(query), Some(call)) = (query, call) else {
                return Err("ntdll has no __wine_unix_call (not under Wine?)".into());
            };
            let query: QueryMemory = std::mem::transmute(query);
            let mut handle = 0u64;
            // The current process: the pseudo-handle -1.
            let status = query(
                -1isize as *mut c_void,
                module.cast_const(),
                WINE_UNIX_FUNCS,
                (&raw mut handle).cast(),
                size_of::<u64>(),
                std::ptr::null_mut(),
            );
            if status != 0 || handle == 0 {
                return Err(format!(
                    "{path} loaded without its unix library (status {status:#x}): is it the stamped stub, and is \
                     macbox_metal.so in x86_64-unix beside its folder on WINEDLLPATH?"
                ));
            }
            let bridge = Bridge { handle, unix_call: std::mem::transmute(call) };
            let _ = SHARED.set(bridge);
            Ok(bridge)
        }
    }

    /// Runs entry `call` with `args`; its status (0 when the call ran; the
    /// struct says how it went).
    ///
    /// # Safety
    /// `T` is the struct entry `call` reads and writes, and every address
    /// in it is valid for what the entry does with it.
    pub(crate) unsafe fn call<T>(&self, call: Call, args: &mut T) -> i32 {
        // SAFETY: the caller passes the entry's struct.
        unsafe { (self.unix_call)(self.handle, call as u32, (args as *mut T).cast()) }
    }

    /// Runs [`Call::Nop`]: the cost of a call.
    pub(crate) fn nop(&self) {
        // SAFETY: the entry reads nothing.
        unsafe { (self.unix_call)(self.handle, Call::Nop as u32, std::ptr::null_mut()) };
    }
}
