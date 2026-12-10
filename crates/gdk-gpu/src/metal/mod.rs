//! mac: the native Metal backend, `MACBOX_GPU=metal`.
//!
//! MacBox calls Metal directly through a Wine unix library ([`bridge`]),
//! bypassing D3D12/D3DMetal (`crate::host::host` is `None`). Translated
//! DXIL shaders carry serialized RTS0 root signatures converted by Apple's
//! Metal shader converter (`libmetalirconverter`), title memory is wrapped
//! zero-copy via `MTLResidencySet` / shared `MTLHeap`s, and command lists
//! stream directly into Metal command buffers and `CAMetalLayer`.

pub(crate) mod bridge;
pub(crate) mod format;
pub(crate) mod memory;
pub(crate) mod pages;
pub(crate) mod queue;
pub(crate) mod stream;
pub(crate) mod texture;
#[cfg(test)]
mod tests;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

#[cfg(all(test, macbox_dxc_metal))]
use bridge::ArchiveStatsArgs;
#[cfg(test)]
use bridge::RegionArgs;
use bridge::{
    Bridge, Call, InitArgs, LayerArgs, NewBufferArgs, PipelineArgs, PresentArgs, ReleaseArgs, SubmitArgs, WaitArgs,
    WrapArgs,
};
pub(crate) use bridge::{DepthArgs, SamplerArgs, TextureArgs, VertexInput, ViewArgs, blend_word};
pub(crate) use stream::{Handle, Stream};

/// Whether `MACBOX_GPU=metal` asks for this backend (read once).
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("MACBOX_GPU").is_ok_and(|v| v.eq_ignore_ascii_case("metal"));
        if on {
            tracing::info!("MACBOX_GPU=metal: native Metal backend enabled (D3D12 host disabled)");
        }
        on
    })
}

/// The Metal device behind the bridge.
pub(crate) struct Metal {
    bridge: Bridge,
    presenting: Mutex<Presenting>,
}

/// The Metal backend, made on first use; `None` when the bridge or the
/// device is missing (said once, with why).
pub(crate) fn metal() -> Option<&'static Metal> {
    static METAL: OnceLock<Option<Metal>> = OnceLock::new();
    METAL
        .get_or_init(|| match make() {
            Ok(metal) => Some(metal),
            Err(e) => {
                tracing::error!("MACBOX_GPU=metal: no Metal backend: {e}");
                None
            }
        })
        .as_ref()
}

/// Words the library writes: the last serial the GPU finished, and how many
/// command buffers ended in an error.
static COMPLETED: AtomicU64 = AtomicU64::new(0);
static ERRORS: AtomicU64 = AtomicU64::new(0);
/// The GPU's time running command buffers, summed (ns; the library adds).
static GPU_NS: AtomicU64 = AtomicU64::new(0);
/// `MTLDevice.recommendedMaxWorkingSetSize` reported at init (bytes, 0 if unknown).
static WORKING_SET: AtomicU64 = AtomicU64::new(0);

pub(crate) fn working_set() -> u64 {
    WORKING_SET.load(Ordering::Relaxed)
}

fn make() -> Result<Metal, String> {
    let bridge = Bridge::load()?;
    // The pipeline cache folder, from this process's environment (Wine's
    // unix side does not see variables a parent set for a child process).
    let mut cache = [0u8; 1024];
    let folder = if std::env::var_os("MACBOX_METAL_NO_CACHE").is_some() {
        None
    } else {
        ["MACBOX_METAL_CACHE", "MACBOX_CACHE_DIR"].iter().find_map(|v| std::env::var(v).ok().filter(|p| !p.is_empty()))
    };
    if let Some(folder) = folder.filter(|f| f.len() < cache.len()) {
        cache[..folder.len()].copy_from_slice(folder.as_bytes());
    }
    let mut init = InitArgs {
        abi: bridge::ABI,
        ok: 0,
        completion: COMPLETED.as_ptr() as u64,
        errors: ERRORS.as_ptr() as u64,
        gpu_ns: GPU_NS.as_ptr() as u64,
        max_buffer: 0,
        working_set: 0,
        unified: 0,
        max_samplers: 0,
        cache,
        name: [0; 64],
        err: [0; 128],
    };
    // SAFETY: the entry's struct.
    unsafe { bridge.call(Call::Init, &mut init) };
    if init.ok == 0 {
        return Err(bridge::text(&init.err));
    }
    WORKING_SET.store(init.working_set, Ordering::Relaxed);
    bridge::ABI_OK.store(true, Ordering::Release);
    crate::nmt_tex::init();
    // The cost of one call into the library, for the rule of one call per
    // submission, present or batch and never one per draw.
    let calls = 10_000u32;
    let start = Instant::now();
    for _ in 0..calls {
        bridge.nop();
    }
    let call_ns = start.elapsed().as_nanos() as u64 / u64::from(calls);
    tracing::info!(
        device = bridge::text(&init.name),
        max_buffer_gib = init.max_buffer as f64 / f64::from(1u32 << 30),
        working_set_gib = init.working_set as f64 / f64::from(1u32 << 30),
        unified = init.unified != 0,
        argument_buffer_samplers = init.max_samplers,
        call_ns,
        "Metal device ready through the bridge"
    );
    crate::pipeline::note_skips();
    crate::pipeline::no_depth_write::note();
    crate::texback::announce();
    // the heartbeat probe, only with MACBOX_DIAG_HEARTBEAT=1.
    crate::diag_heartbeat::start();
    // the memory account, only with MACBOX_DIAG_ACCT=1.
    crate::diag_acct::start();
    Ok(Metal { bridge, presenting: Mutex::new(Presenting::default()) })
}

/// A compute pipeline: its handle and thread-group size.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ComputePipeline {
    pub(crate) handle: Handle,
    pub(crate) threads: [u64; 3],
}

/// A render pipeline: its handle and, for a mesh pipeline, its programs'
/// thread-group size.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RenderPipeline {
    pub(crate) handle: Handle,
    pub(crate) threads: [u64; 3],
}

/// The programs before a render pipeline's fragment program.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Program<'a> {
    Vertex(&'a [u8]),
    Mesh(&'a [u8]),
    /// A vertex program feeding a geometry program (triangles in), through
    /// the shader converter's emulation; the pipeline's `threads` are its
    /// [`stream::GeometrySizes`].
    Geometry { vertex: &'a [u8], geometry: &'a [u8] },
}

/// What a render pipeline is made of besides its programs.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct RenderTargets {
    /// `MTLPixelFormat` per target (0: none), depth and stencil formats.
    pub(crate) colors: [u64; 8],
    pub(crate) depth: u64,
    pub(crate) stencil: u64,
    pub(crate) samples: u64,
    pub(crate) alpha_to_coverage: bool,
    /// [`blend_word`] per target.
    pub(crate) blend: [u64; 8],
    /// A vertex pipeline's `MTLPrimitiveTopologyClass`.
    pub(crate) topology: u64,
}

/// Memory wrapped as a Metal buffer: its handle and GPU address.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Wrapped {
    pub(crate) handle: Handle,
    pub(crate) gpu: u64,
}

/// A shared, untracked Metal buffer allocated for backing physical pages.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SharedBuffer {
    pub(crate) handle: Handle,
    pub(crate) gpu: u64,
    pub(crate) cpu: usize,
}

/// A texture or sampler: its handle and the resource id heap entries hold.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Object {
    pub(crate) handle: Handle,
    pub(crate) resource_id: u64,
}

impl Metal {
    /// Wraps `len` bytes of our memory at `va` (both page-aligned) as a Metal
    /// buffer, with no copy; resident until released.
    pub(crate) fn wrap(&self, va: *const u8, len: usize) -> Option<Wrapped> {
        let _t = crate::diag_time::scope(crate::diag_time::Slot::BridgeWrap);
        let mut a = WrapArgs { va: va as u64, len: len as u64, ..Default::default() };
        // SAFETY: the entry's struct; the memory is the caller's to share.
        unsafe { self.bridge.call(Call::Wrap, &mut a) };
        (a.ok != 0).then_some(Wrapped { handle: a.handle, gpu: a.gpu })
    }

    /// Allocates a shared, untracked Metal buffer of `len` zeroed bytes,
    /// resident until released (directly or via its owning heap). Tests;
    /// the layer names a purpose ([`Metal::new_buffer_for`]).
    #[cfg(test)]
    pub(crate) fn new_buffer(&self, len: usize) -> Option<SharedBuffer> {
        self.new_buffer_with_flags(len, 0, crate::diag_acct::Purpose::Other)
    }

    /// Allocates a shared, untracked Metal buffer of `len` bytes without
    /// zero-filling reused heap memory (for callers that overwrite all bytes).
    #[cfg(test)]
    pub(crate) fn new_buffer_unzeroed(&self, len: usize) -> Option<SharedBuffer> {
        self.new_buffer_with_flags(len, 1, crate::diag_acct::Purpose::Other)
    }

    /// [`Metal::new_buffer`] counted under `purpose` (`crate::diag_acct`).
    pub(crate) fn new_buffer_for(&self, len: usize, purpose: crate::diag_acct::Purpose) -> Option<SharedBuffer> {
        self.new_buffer_with_flags(len, 0, purpose)
    }

    /// [`Metal::new_buffer_unzeroed`] counted under `purpose` (`crate::diag_acct`).
    pub(crate) fn new_buffer_unzeroed_for(&self, len: usize, purpose: crate::diag_acct::Purpose) -> Option<SharedBuffer> {
        self.new_buffer_with_flags(len, 1, purpose)
    }

    fn new_buffer_with_flags(&self, len: usize, flags: u64, purpose: crate::diag_acct::Purpose) -> Option<SharedBuffer> {
        let _t = crate::diag_time::scope(crate::diag_time::Slot::BridgeNewBuffer);
        let mut a = NewBufferArgs { len: len as u64, flags, ..Default::default() };
        // SAFETY: the entry's struct.
        unsafe { self.bridge.call(Call::NewBuffer, &mut a) };
        if a.ok != 0 && a.cpu != 0 {
            // mac: by purpose (relaxed adds; the handle map only with MACBOX_DIAG_ACCT=1).
            crate::diag_acct::buffer_made(purpose, len as u64, a.handle);
        }
        (a.ok != 0 && a.cpu != 0).then_some(SharedBuffer {
            handle: a.handle,
            gpu: a.gpu,
            cpu: a.cpu as usize,
        })
    }

    /// Releases a handle the library handed out.
    pub(crate) fn release(&self, handle: Handle) {
        let _t = crate::diag_time::scope(crate::diag_time::Slot::BridgeRelease);
        // mac: one relaxed load without MACBOX_DIAG_ACCT=1.
        crate::diag_acct::released(handle);
        let mut a = ReleaseArgs { handle };
        // SAFETY: the entry's struct; the handle is no longer used.
        unsafe { self.bridge.call(Call::Release, &mut a) };
    }

    /// A compute pipeline from a DXIL container that carries its root
    /// signature.
    pub(crate) fn compute_pipeline(&self, dxil: &[u8]) -> Result<ComputePipeline, String> {
        let _t = crate::diag_time::scope(crate::diag_time::Slot::BridgePipeline);
        let mut a = PipelineArgs {
            kind: 0,
            dxil: dxil.as_ptr() as u64,
            len: dxil.len() as u64,
            ok: 0,
            handle: 0,
            threads: [0; 3],
            convert_us: 0,
            build_us: 0,
            err: [0; 256],
        };
        // SAFETY: the entry's struct; `dxil` outlives the call.
        unsafe { self.bridge.call(Call::Pipeline, &mut a) };
        if a.ok == 0 {
            return Err(bridge::text(&a.err));
        }
        tracing::debug!(convert_us = a.convert_us, build_us = a.build_us, "metal: compute pipeline");
        Ok(ComputePipeline { handle: a.handle, threads: a.threads })
    }

    /// A render pipeline from a vertex (or, with `mesh`, a mesh) program and
    /// an optional fragment program, each a DXIL container that carries its
    /// own root signature.
    pub(crate) fn render_pipeline(
        &self,
        first: Program<'_>,
        fragment: Option<&[u8]>,
        targets: &RenderTargets,
        inputs: &[VertexInput],
    ) -> Result<RenderPipeline, String> {
        let _t = crate::diag_time::scope(crate::diag_time::Slot::BridgePipeline);
        let mut input = [VertexInput::default(); 16];
        for (to, from) in input.iter_mut().zip(inputs) {
            *to = *from;
        }
        let (kind, first, geometry) = match first {
            Program::Vertex(v) => (1, v, None),
            Program::Mesh(m) => (2, m, None),
            Program::Geometry { vertex, geometry } => (3, vertex, Some(geometry)),
        };
        let mesh = kind == 2;
        let mut a = bridge::GraphicsArgs {
            kind,
            first: first.as_ptr() as u64,
            first_len: first.len() as u64,
            geometry: geometry.map_or(0, |g| g.as_ptr() as u64),
            geometry_len: geometry.map_or(0, |g| g.len() as u64),
            fragment: fragment.map_or(0, |f| f.as_ptr() as u64),
            fragment_len: fragment.map_or(0, |f| f.len() as u64),
            colors: targets.colors,
            depth: targets.depth,
            stencil: targets.stencil,
            samples: targets.samples,
            alpha_to_coverage: u64::from(targets.alpha_to_coverage),
            topology: targets.topology,
            blend: targets.blend,
            inputs: inputs.len().min(16) as u64,
            input,
            ok: 0,
            handle: 0,
            threads: [0; 3],
            convert_us: 0,
            build_us: 0,
            err: [0; 256],
        };
        // SAFETY: the entry's struct; the containers outlive the call.
        unsafe { self.bridge.call(Call::Graphics, &mut a) };
        if a.ok == 0 {
            return Err(bridge::text(&a.err));
        }
        tracing::debug!(convert_us = a.convert_us, build_us = a.build_us, mesh, "metal: render pipeline");
        Ok(RenderPipeline { handle: a.handle, threads: a.threads })
    }

    /// A depth-stencil state.
    pub(crate) fn depth_state(&self, mut desc: DepthArgs) -> Option<Handle> {
        // SAFETY: the entry's struct.
        unsafe { self.bridge.call(Call::Depth, &mut desc) };
        (desc.ok != 0).then_some(desc.handle)
    }

    /// Encodes `stream` into one command buffer and commits it; the serial
    /// [`Metal::completed`] reaches when the GPU has finished it, or the
    /// word where decoding stopped.
    pub(crate) fn submit(&self, stream: &mut Stream) -> Result<u64, u64> {
        let words = stream.sealed();
        let mut a = SubmitArgs { stream: words.as_ptr() as u64, words: words.len() as u64, ..Default::default() };
        // SAFETY: the entry's struct; the stream and its argument bytes
        // outlive the call (the library copies arguments as it encodes).
        unsafe { self.bridge.call(Call::Submit, &mut a) };
        // mac: the call's parts (`sw.batch.commit.*`; inside the caller's probe, if any).
        bridge::add_phases(&bridge::SUBMIT_PHASES, &a.ph);
        if a.drains != 0 {
            crate::drain_before::note_bridge(a.drains, a.drain_empty, a.drain_ns);
        }
        if a.ok == 0 { Err(a.bad) } else { Ok(a.serial) }
    }

    /// [`Metal::submit`] of a stream sealed already ([`Stream::sealed`]),
    /// which nothing recorded into since.
    pub(crate) fn submit_words(&self, words: &[u64]) -> Result<u64, u64> {
        let mut a = SubmitArgs { stream: words.as_ptr() as u64, words: words.len() as u64, ..Default::default() };
        // SAFETY: the entry's struct; the words and the argument bytes they
        // point at outlive the call.
        unsafe { self.bridge.call(Call::Submit, &mut a) };
        // mac: the call's parts (`sw.batch.commit.*`; inside the caller's probe, if any).
        bridge::add_phases(&bridge::SUBMIT_PHASES, &a.ph);
        if a.drains != 0 {
            crate::drain_before::note_bridge(a.drains, a.drain_empty, a.drain_ns);
        }
        if a.ok == 0 { Err(a.bad) } else { Ok(a.serial) }
    }

    /// The last serial the GPU finished (one atomic load).
    pub(crate) fn completed(&self) -> u64 {
        COMPLETED.load(Ordering::Acquire)
    }

    /// Command buffers that ended in an error so far.
    pub(crate) fn errors(&self) -> u64 {
        ERRORS.load(Ordering::Relaxed)
    }

    /// Waits until the GPU has finished `serial` or `timeout` passed; the
    /// last serial finished.
    pub(crate) fn wait(&self, serial: u64, timeout: Duration) -> u64 {
        let mut a = WaitArgs { serial, timeout_ms: timeout.as_millis() as u64, done: 0 };
        // SAFETY: the entry's struct.
        unsafe { self.bridge.call(Call::Wait, &mut a) };
        a.done
    }

    /// A texture, resident until released.
    pub(crate) fn texture(&self, mut desc: TextureArgs) -> Option<Object> {
        let _t = crate::diag_time::scope(crate::diag_time::Slot::BridgeTexture);
        // SAFETY: the entry's struct.
        unsafe { self.bridge.call(Call::Texture, &mut desc) };
        (desc.ok != 0).then_some(Object { handle: desc.handle, resource_id: desc.resource_id })
    }

    /// A view of a texture (another format, type, levels, slices or
    /// channel order).
    /// A typed buffer view: `width` texels of Metal pixel format `format`
    /// (`bytes` each) over buffer `buffer` from byte `offset` (16-byte
    /// aligned).
    pub(crate) fn buffer_view(&self, buffer: Handle, offset: u64, width: u64, format: u64, bytes: u64) -> Option<Object> {
        let _t = crate::diag_time::scope(crate::diag_time::Slot::BridgeView);
        let mut a = bridge::BufferViewArgs { buffer, offset, width, format, bytes_per_texel: bytes, ..Default::default() };
        // SAFETY: the entry's struct.
        unsafe { self.bridge.call(Call::BufferView, &mut a) };
        (a.ok != 0).then_some(Object { handle: a.handle, resource_id: a.resource_id })
    }

    pub(crate) fn texture_view(&self, mut desc: ViewArgs) -> Option<Object> {
        let _t = crate::diag_time::scope(crate::diag_time::Slot::BridgeView);
        // SAFETY: the entry's struct.
        unsafe { self.bridge.call(Call::View, &mut desc) };
        (desc.ok != 0).then_some(Object { handle: desc.handle, resource_id: desc.resource_id })
    }

    /// A sampler that heaps can hold.
    pub(crate) fn sampler(&self, mut desc: SamplerArgs) -> Option<Object> {
        // SAFETY: the entry's struct.
        unsafe { self.bridge.call(Call::Sampler, &mut desc) };
        (desc.ok != 0).then_some(Object { handle: desc.handle, resource_id: desc.resource_id })
    }

    /// The pipeline archive's counters; with `flush`, after queued
    /// registrations are in and the shard is written.
    #[cfg(all(test, macbox_dxc_metal))]
    pub(crate) fn archive_stats(&self, flush: bool) -> ArchiveStatsArgs {
        let mut a = ArchiveStatsArgs { flush: u64::from(flush), ..Default::default() };
        // SAFETY: the entry's struct.
        unsafe { self.bridge.call(Call::ArchiveStats, &mut a) };
        a
    }

    /// Copies a 2D region of level 0, slice 0 of a shared texture from
    /// (`upload`) or into `memory`, rows `row_bytes` apart, on the CPU.
    #[cfg(test)]
    pub(crate) fn texture_region(&self, texture: Handle, upload: bool, size: (u32, u32), memory: *mut u8, row_bytes: usize) {
        let mut a = RegionArgs {
            texture,
            write: u64::from(upload),
            width: u64::from(size.0),
            height: u64::from(size.1),
            depth: 1,
            memory: memory as u64,
            row_bytes: row_bytes as u64,
            image_bytes: (row_bytes * size.1 as usize) as u64,
            ..Default::default()
        };
        // SAFETY: the entry's struct; `memory` holds the region's rows.
        unsafe { self.bridge.call(Call::Region, &mut a) };
    }
}

/// The window's layer and what presenting cost.
#[derive(Default)]
struct Presenting {
    /// The window, once it has a layer.
    window: Option<usize>,
    /// When the next try for a layer may come, after a failed one.
    retry: Option<Instant>,
    failures: u32,
    /// Since the last report: frames, CPU in our call, and the first frame's time.
    frames: u64,
    fast_verify_frames: u64,
    cpu_ns: u64,
    since: Option<Instant>,
    size: (u64, u64),
    /// The last present, the counters then, and the time the report after
    /// it took, for the long-frame line.
    last: Option<Instant>,
    sums: [u64; 9],
    report_ns: u64,
    /// mac: the upload pass's and the evictions' counters at the last
    /// present, for the long-frame line's `up=` and `evict=` (`up`: `None`
    /// before the first, read as zeros).
    up: Option<[u64; crate::diag_time::UPLOAD_COUNTS]>,
    evict: [u64; crate::diag_time::EVICT_COUNTS],
    /// mac: the `MACBOX_TEX_FOLLOW_MIN` counters at the last present
    /// (`fol=`, `crate::follow_mip`).
    fol: Option<[u64; crate::follow_mip::COUNTS]>,
    /// mac: the diag timers as read at the last present and at the last
    /// 5-second line (`crate::diag_time`).
    timers_frame: crate::diag_time::Snap,
    timers_window: crate::diag_time::Snap,
    /// mac: the gap tracker's reader and the timers' clock at the last
    /// present (`crate::diag_gap`).
    gaps: crate::diag_gap::Reader,
    last_ticks: u64,
    /// mac: slow steps, BUILDING's histograms, map counts, VM
    /// counters (`crate::diag_step`, `crate::diag_maps`).
    steps_report: crate::diag_step::Report,
    /// mac: the memory side's counters at the last present and at
    /// the last 5-second line (`crate::diag_mem`).
    mem: MemDiag,
    /// mac: the heartbeat probe's reader (`crate::diag_heartbeat`).
    hb: crate::diag_heartbeat::Consumer,
    /// mac: the memory account's first line (`crate::diag_acct`).
    acct: crate::diag_acct::Window,
}

/// mac: what [`crate::diag_mem`]'s fields are taken against.
#[derive(Default)]
struct MemDiag {
    /// The VM counters and the machine's pages at the last present (read
    /// every present with `MACBOX_METAL_STATS`) and at the last 5-second line.
    vm_frame: Option<[u64; crate::diag_step::VM]>,
    vm_window: Option<[u64; crate::diag_step::VM]>,
    res: crate::diag_mem::ResWindow,
    reap_frame: crate::diag_mem::Reap,
    reap_window: crate::diag_mem::Reap,
    ts_frame: [[u64; crate::diag_mem::TS_WORDS]; crate::diag_mem::TS_CALLERS],
    ts_window: [[u64; crate::diag_mem::TS_WORDS]; crate::diag_mem::TS_CALLERS],
    /// Whether the drawable's size changed during the run (warned once).
    drawable_warned: bool,
}

/// A frame longer than this is written on its own line (`MACBOX_METAL_STATS`).
const LONG_FRAME: Duration = Duration::from_millis(100);

fn frame_sums() -> [u64; 9] {
    let [a, b, c, d, e, f] = queue::phase_sums();
    let [g, h, i] = crate::watch::sums();
    [a, b, c, d, e, f, g, h, i]
}

/// How often the frame line is written.
const REPORT: Duration = Duration::from_secs(5);
/// Frames between checks that the drawable still has the window's size.
pub(crate) const REFIT: u64 = 30;
/// Tries for a layer before presenting stops for the run.
const TRIES: u32 = 20;

/// Every title frame's time (present to present), for the frame line.
static FRAME_NS: AtomicU64 = AtomicU64::new(0);
static HAS_LAYER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static LAYER_HWND: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static LAST_WINDOW_RECT: Mutex<Option<[i32; 4]>> = Mutex::new(None);


/// mac: runs `job` on the diagnostics' report thread (here if there is none),
/// in the order sent.
fn report_later(job: Box<dyn FnOnce() + Send>) {
    type Job = Box<dyn FnOnce() + Send>;
    static TX: std::sync::OnceLock<Option<std::sync::mpsc::Sender<Job>>> = std::sync::OnceLock::new();
    let tx = TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<Job>();
        std::thread::Builder::new()
            .name("macbox diag report".into())
            .spawn(move || {
                for job in rx {
                    job();
                }
            })
            .ok()
            .map(|_| tx)
    });
    match tx {
        Some(tx) => {
            if let Err(e) = tx.send(job) {
                (e.0)();
            }
        }
        None => job(),
    }
}

impl Metal {
    /// Whether the window's Metal layer has already been attached.
    pub(crate) fn has_layer(&self) -> bool {
        HAS_LAYER.load(Ordering::Acquire)
    }

    /// True when the attached window moved or resized since the last refit
    /// (cheap Win32 query; avoids periodic synchronous AppKit `on_main_thread`
    /// stalls every `REFIT` frames when the window is stationary).
    pub(crate) fn window_changed(&self) -> bool {
        let hwnd = LAYER_HWND.load(Ordering::Acquire);
        if hwnd == 0 {
            return true;
        }
        let mut rect = windows::Win32::Foundation::RECT::default();
        // SAFETY: `hwnd` is the live window handle recorded in `find_layer`.
        let ok = unsafe {
            windows::Win32::UI::WindowsAndMessaging::GetWindowRect(
                windows::Win32::Foundation::HWND(hwnd as *mut std::ffi::c_void),
                &mut rect,
            )
        }
        .is_ok();
        if !ok {
            return false;
        }
        let cur = [rect.left, rect.top, rect.right, rect.bottom];
        let mut last = LAST_WINDOW_RECT.lock().unwrap_or_else(|e| e.into_inner());
        if *last == Some(cur) {
            false
        } else {
            *last = Some(cur);
            true
        }
    }

    /// Shows title frame `frame`, whose shown plane is `size` (width,
    /// height) when known, in MacBox's window.
    pub(crate) fn present(&self, frame: u64, size: Option<(u32, u32)>, texture: Handle, overlay: Handle, refit: bool) {
        let mut p = crate::diag_time::lock(&self.presenting, crate::diag_time::Slot::LockPresenting);
        if p.window.is_none() && !self.find_layer(&mut p, size) {
            return;
        }
        HAS_LAYER.store(true, Ordering::Release);
        let mut args = PresentArgs {
            frame,
            refit: u64::from(refit),
            texture,
            overlay,
            held: memory::held_outside_bridge(),
            ..Default::default()
        };
        {
            let _t = crate::diag_time::probed(crate::diag_time::Slot::PresentBridge);
            // SAFETY: the entry's struct.
            unsafe { self.bridge.call(Call::Present, &mut args) };
            // mac: the call's parts, inside its probe.
            bridge::add_phases(&bridge::PRESENT_PHASES, &args.ph);
        }
        let _report = crate::diag_time::scope(crate::diag_time::Slot::PresentReport);
        let now = Instant::now();
        // mac: the heartbeat probe's samples since the last present
        // (`None`, one atomic load, without MACBOX_DIAG_HEARTBEAT=1).
        let hb = crate::diag_heartbeat::take(&mut p.hb);
        // mac: the request log's present frame (one relaxed store).
        crate::diag_ds::presented(frame);
        let sums = frame_sums();
        let last = p.last.replace(now);
        // mac: the diag timers' deltas since the last present (every present,
        // so a long frame's are its own).
        let timers = crate::diag_time::on().then(|| crate::diag_time::take_frame(&mut p.timers_frame));
        // mac: the frame's map counts, histograms, VM counters and
        // slow steps; the slow steps' lines go to the report thread now.
        let mut steps_report = crate::diag_time::on().then(|| p.steps_report.frame(crate::diag_time::ns_per_tick()));
        if let Some(m) = steps_report.as_mut()
            && !m.slow.is_empty()
        {
            let slow = std::mem::take(&mut m.slow);
            let shown = slow.len().min(crate::diag_step::lines_per_frame());
            p.steps_report.shown(shown, slow.len() - shown);
            let (n, npt) = (slow.len(), crate::diag_time::ns_per_tick());
            m.slow_n = n;
            report_later(Box::new(move || {
                crate::diag_step::write_lines(frame, &slow, npt);
            }));
        }
        // mac: the upload and eviction counters' deltas, likewise.
        let counts = queue::stats_timing_on().then(|| {
            let (up, evict) = (texture::upload_sums(), memory::evict_sums());
            // The frame's new textures' leads (taken at every present).
            (up, p.up.replace(up).unwrap_or([0; crate::diag_time::UPLOAD_COUNTS]), evict, std::mem::replace(&mut p.evict, evict), texture::take_leads())
        });
        // mac: `fol=`'s counters, likewise (`fol=off` without the switch).
        let fol = queue::stats_timing_on().then(|| {
            let now = crate::follow_mip::sums();
            (now, p.fol.replace(now).unwrap_or([0; crate::follow_mip::COUNTS]))
        });
        // mac: the gap tracker's records since the last present, and the
        // gaps that ended in this frame (every present, so the
        // 5-second sums see them all).
        let ticks = crate::diag_time::now();
        // mac: the event trace (`MACBOX_DIAG_TRACE`): the present, and the
        // bridge's calls of 1 ms or more since the last one, their end put on
        // the timers' clock through the bridge's clock now.
        if crate::diag_trace::on() && ticks != 0 {
            use crate::diag_trace::{Ev, at, put};
            at(ticks, Ev::Present, 0, frame, 0);
            // The frame's totals per slot (what fell below the thresholds
            // is calls minus records).
            if let Some(t) = &timers {
                t.trace_aggregates(ticks);
            }
            let npt = crate::diag_time::ns_per_tick();
            for &[kind, end_ns, len_ns, darwin] in &args.slow[..(args.slow_n as usize).min(bridge::SLOW_OUT)] {
                let back = (args.now_ns.saturating_sub(end_ns) as f64 / npt) as u64;
                put(ticks.saturating_sub(back), 0, Ev::BridgeSlow, kind as u16, len_ns, darwin);
            }
        }
        // mac: the memory side's per-frame counters (every present,
        // so a long frame's are its own): the VM counters and the machine's
        // pages (one bridge call), the residency commits the present handed
        // out, `reap` and the translate slow path (relaxed loads).
        let drawable = if args.ok != 0 { (args.width, args.height) } else { p.size };
        if args.ok != 0 && p.size != (0, 0) && p.size != drawable && !p.mem.drawable_warned {
            p.mem.drawable_warned = true;
            tracing::warn!(
                frame,
                from = format_args!("{}x{}", p.size.0, p.size.1),
                to = format_args!("{}x{}", drawable.0, drawable.1),
                "metal: the drawable's size changed during the run (said once; every long-frame line has drawable=)"
            );
        }
        let pend = (args.lazy[0], args.lazy[1]);
        if args.res_ok != 0 {
            memory::note_pending_removals(args.lazy[1]);
            p.mem.res.note(&args.res_tot, args.res_n, &args.res, pend, &[args.lazy[2], args.lazy[3], args.lazy[4], args.lazy[5]]);
        }
        let mem_frame = queue::stats_timing_on().then(|| {
            let (vm, host) = match bridge::task_events_host() {
                Some((v, h)) => {
                    let text = p.mem.vm_frame.map(|b| crate::diag_step::vm_text(&v, &b)).unwrap_or_default();
                    p.mem.vm_frame = Some(v);
                    (text, crate::diag_mem::host_text(&h))
                }
                None => Default::default(),
            };
            let res = if args.res_ok != 0 { crate::diag_mem::res_frame_text(args.res_n, &args.res, pend) } else { String::new() };
            let reap = memory::reap_counts(false);
            let reap0 = std::mem::replace(&mut p.mem.reap_frame, reap);
            let ts = memory::tslow_counts();
            let ts0 = std::mem::replace(&mut p.mem.ts_frame, ts);
            (vm, host, res, (reap, reap0), (ts, ts0))
        });
        let from = p.last_ticks;
        let gaps = (crate::diag_time::gaps_on() && from != 0)
            .then(|| p.gaps.scan(from, ticks, crate::diag_time::ns_per_tick()));
        p.last_ticks = ticks;
        // mac: `MACBOX_PROFILE` stall capture: a long frame's window goes to
        // the sampler (one atomic load without it; the fields only for a
        // frame it takes).
        if let Some(last) = last {
            crate::profile::stall(last, now, frame, || {
                let d = |i: usize| sums[i].saturating_sub(p.sums[i]) as f64;
                format!(
                    "present_ms={:.1} report_ms={:.1} submit_idle_ms={:.1} upload_ms={:.1} sync_ms={:.1} reap_ms={:.1} \
                     resolve_ms={:.1} complete_ms={:.1} guard_waits_ms={:.1} protection_ms={:.1} exceptions={} {}",
                    args.cpu_ns as f64 / 1e6,
                    p.report_ns as f64 / 1e6,
                    d(0) / 1e6,
                    d(1) / 1e6,
                    d(2) / 1e6,
                    d(3) / 1e6,
                    d(4) / 1e6,
                    d(5) / 1e6,
                    d(6) / 1e3,
                    d(7) / 1e3,
                    d(8),
                    timers.as_ref().map(|t| t.text(1.0)).unwrap_or_default()
                )
            });
        }
        if let Some(last) = last
            && now - last > LONG_FRAME
            && queue::stats_timing_on()
        {
            // mac: the line is made and written on the report thread: naming
            // the gaps' threads and images asks the Wine server, and after a
            // very long frame that (or the write) took 350-450 ms here, which
            // read as a second long frame.
            let ns_per_tick = crate::diag_time::ns_per_tick();
            let d: [f64; 9] = std::array::from_fn(|i| sums[i].saturating_sub(p.sums[i]) as f64);
            let frame_ms = (now - last).as_secs_f64() * 1e3;
            let (present_ns, report_ns) = (args.cpu_ns, p.report_ns);
            let timers = timers.as_ref().map(|t| t.text(1.0)).unwrap_or_default();
            let bridge = bridge::calls_text(&args.calls, 1.0);
            let (maps, bhist, slow, vm, copymax, verify) = steps_report
                .take()
                .map_or_else(Default::default, |m| (m.maps, m.bhist, m.slow_n.to_string(), m.vm, m.copymax, m.verify));
            // mac: `vm=` every long frame now (the slow steps' own when on).
            let (vm_mem, host, res, reap, ts) = mem_frame.unwrap_or_default();
            let vm = if vm.is_empty() { vm_mem } else { vm };
            report_later(Box::new(move || {
                let hb = hb.map(|f| f.text());
                let reap = crate::diag_mem::reap_text(&reap.0, &reap.1, ns_per_tick);
                let tslow = crate::diag_mem::tslow_text(&ts.0, &ts.1);
                let gaps = match &gaps {
                    Some(top) => crate::diag_gap::text_shared(top, ns_per_tick),
                    None => String::new(),
                };
                let (up, evict) = counts.map_or_else(Default::default, |(up, up0, evict, evict0, lead)| {
                    (crate::diag_time::upload_text(&up, &up0, lead.as_deref()), crate::diag_time::evict_text(&evict, &evict0))
                });
                let fol = fol.map_or_else(String::new, |(now, before)| crate::follow_mip::text(&now, &before, crate::follow_mip::on()));
                tracing::info!(
                    frame,
                    frame_ms = format_args!("{frame_ms:.0}"),
                    present_ms = format_args!("{:.1}", present_ns as f64 / 1e6),
                    report_ms = format_args!("{:.1}", report_ns as f64 / 1e6),
                    submit_idle_ms = format_args!("{:.1}", d[0] / 1e6),
                    upload_ms = format_args!("{:.1}", d[1] / 1e6),
                    sync_ms = format_args!("{:.1}", d[2] / 1e6),
                    reap_ms = format_args!("{:.1}", d[3] / 1e6),
                    resolve_ms = format_args!("{:.1}", d[4] / 1e6),
                    complete_ms = format_args!("{:.1}", d[5] / 1e6),
                    guard_waits_ms = format_args!("{:.1}", d[6] / 1e3),
                    protection_ms = format_args!("{:.1}", d[7] / 1e3),
                    exceptions = d[8],
                    timers = %timers,
                    up = %up,
                    evict = %evict,
                    fol = %fol,
                    bridge = %bridge,
                    gaps = %gaps,
                    maps = %maps,
                    bhist = %bhist,
                    slow = %slow,
                    vm = %vm,
                    copymax = %copymax,
                    verify = %verify,
                    drawable = format_args!("{}x{}", drawable.0, drawable.1),
                    res = %res,
                    reap = %reap,
                    tslow = %tslow,
                    host = %host,
                    hb = hb.as_ref().map(tracing::field::display),
                    "metal long frame"
                );
            }));
        }
        (p.sums, p.report_ns) = (sums, 0);
        let since = *p.since.get_or_insert(now);
        p.frames += 1;
        p.fast_verify_frames += u64::from(texture::advance_verify_mode(now));
        p.cpu_ns += args.cpu_ns;
        if args.ok != 0 {
            p.size = (args.width, args.height);
        }
        let elapsed = now - since;
        if elapsed >= REPORT {
            let frames = p.frames.max(1) as f64;
            let seconds = elapsed.as_secs_f64();
            FRAME_NS.store((seconds * 1e9 / frames) as u64, Ordering::Relaxed);
            let gpu_ms = GPU_NS.swap(0, Ordering::Relaxed) as f64 / 1e6 / frames;
            let upload_ms = queue::take_upload_ns() as f64 / 1e6 / frames;
            let (placed_sweeps, placed_sweep_ns) = crate::descriptor::metal::take_placed_sweeps();
            let (zero_page_hits, clean_plan_skips) = texture::take_verify_hits();
            let (bytes, wraps, ..) = memory::counts();
            crate::descriptor::reports::log(frames);
            crate::texback::log(frames);
            crate::nmt_pages::log(frames);
            crate::hot_pages::log(frames);
            // mac: the DirectStorage request log's tail (nothing when off).
            crate::diag_ds::flush_due();
            // mac: the window's memory side: the machine now and its
            // VM counters over the window (one bridge call), the residency
            // commits by path, `reap`'s sums and peaks, the translate slow path.
            let (host, vm) = match bridge::task_events_host() {
                Some((v, h)) => {
                    let vm = p.mem.vm_window.map(|b| crate::diag_step::vm_text(&v, &b)).unwrap_or_default();
                    p.mem.vm_window = Some(v);
                    (crate::diag_mem::host_text(&h), vm)
                }
                None => Default::default(),
            };
            let res = p.mem.res.take_text();
            let reap = memory::reap_counts(true);
            let reap_text = crate::diag_mem::reap_text(&reap, &p.mem.reap_window, crate::diag_time::ns_per_tick());
            p.mem.reap_window = reap;
            let ts = memory::tslow_counts();
            let tslow = crate::diag_mem::tslow_text(&ts, &p.mem.ts_window);
            p.mem.ts_window = ts;
            let hb = crate::diag_heartbeat::window_text(&mut p.hb);
            // mac: `bvh=[...]` only with `MACBOX_BVH_ADDRESS=1` (`crate::bvh_address`).
            let bvh = crate::bvh_address::window_text();
            // mac: `drain=[...]` only with `MACBOX_DRAIN_BEFORE` set (`crate::drain_before`).
            let drain = crate::drain_before::window_text(frames);
            crate::drain_before::log(frames);
            tracing::info!(
                frame,
                fps = format_args!("{:.2}", frames / seconds),
                frame_ms = format_args!("{:.1}", seconds * 1e3 / frames),
                gpu_ms = format_args!("{gpu_ms:.1}"),
                upload_ms = format_args!("{upload_ms:.1}"),
                present_ms = format_args!("{:.2}", p.cpu_ns as f64 / 1e6 / frames),
                drawable = format_args!("{}x{}", p.size.0, p.size.1),
                wrapped_mib = bytes >> 20,
                wraps,
                stale_binds = texture::take_stale_binds(),
                late_entries = crate::descriptor::metal::take_late_writes(),
                placed_sweeps,
                placed_sweep_ms = format_args!("{:.3}", placed_sweep_ns as f64 / 1e6 / frames),
                verify_frames = p.frames,
                fast_verify_frames = p.fast_verify_frames,
                zero_page_hits,
                clean_plan_skips,
                outside_wraps = crate::unwrapped_views::take(),
                pipelines = ?crate::pipeline::metal::made(),
                refused = ?crate::pipeline::metal::refused(),
                dropped = ?crate::list::metal::dropped(),
                skipped = crate::pipeline::take_pending_skips(),
                gpu_errors = self.errors(),
                completed = self.completed(),
                host = %host,
                vm = %vm,
                res = %res,
                reap = %reap_text,
                tslow = %tslow,
                xmem = %crate::diag_xmem::window_text(),
                hb = hb.as_ref().map(tracing::field::display),
                bvh = bvh.as_ref().map(tracing::field::display),
                drain = drain.as_ref().map(tracing::field::display),
                "metal frame summary"
            );
            // mac: the memory account (nothing without MACBOX_DIAG_ACCT=1).
            if let Some(acct) = crate::diag_acct::line(&mut p.acct) {
                tracing::info!(frame, "memory account: {acct}");
            }
            if std::env::var_os("MACBOX_METAL_STATS").is_some_and(|v| v != "0") {
                tracing::info!(
                    frame,
                    cpu = %queue::take_phase_stats(frames),
                    tex = %texture::debug_stats(),
                    mem = %memory::debug_stats(),
                    "metal memory breakdown"
                );
                tracing::info!(
                    frame,
                    sync = %crate::descriptor::take_metal_sync_stats(frames),
                    up = %texture::take_upload_stats(frames),
                    fol = %crate::follow_mip::take_window_text(),
                    watch = %crate::watch::frame_line(frames),
                    "metal cpu breakdown"
                );
                if crate::diag_time::on() {
                    // Per frame: ms(n=calls,max=the window's longest call in ms).
                    let timers = crate::diag_time::take_window(&mut p.timers_window).per_frame(frames);
                    let clock = crate::diag_time::clock_text();
                    // mac: the gap tracker's sums over the window (and its
                    // thresholds from the longer clock base).
                    crate::diag_time::retune();
                    let gaps = if crate::diag_time::gaps_on() {
                        p.gaps.window_text()
                    } else {
                        String::new()
                    };
                    // mac: the view table's size (the host path's `log_views`
                    // walks it; this does not).
                    tracing::info!(frame, views = %crate::descriptor::views_summary(frames), "metal view table");
                    let trace = crate::diag_trace::stats_text();
                    // mac: the window's BCPack requests and decoded bytes.
                    let ds = crate::diag_ds::window_text();
                    // mac: `maps=[...]` (window totals), and with their switches `bhist=`, `slow=`, `vm=`.
                    let steps_report = p.steps_report.window_text(crate::diag_time::ns_per_tick());
                    tracing::info!(frame, frames = p.frames, clock = %clock, timers = %timers, gaps = %gaps, trace = %trace, ds = %ds, steps = %steps_report, "metal diag timers");
                }
            }
            (p.frames, p.cpu_ns, p.since) = (0, 0, Some(now));
            p.fast_verify_frames = 0;
            (p.sums, p.report_ns) = (frame_sums(), now.elapsed().as_nanos() as u64);
        }
    }

    /// Puts a Metal layer on the title's window, or on a window of ours
    /// (the plane's size, else 1280x720). False while there is none yet.
    fn find_layer(&self, p: &mut Presenting, size: Option<(u32, u32)>) -> bool {
        let now = Instant::now();
        if p.failures >= TRIES || p.retry.is_some_and(|at| now < at) {
            return false;
        }
        let (width, height) = size.unwrap_or((1280, 720));
        let hwnd = match crate::host::title_window() {
            Some(hwnd) => hwnd,
            None => match crate::host::window(width, height) {
                Ok(hwnd) => hwnd,
                Err(e) => {
                    p.failures = TRIES;
                    tracing::error!(error = %e, "metal: no window to present to");
                    return false;
                }
            },
        };
        let mut args = LayerArgs { hwnd: hwnd.0 as usize as u64, ok: 0, width: 0, height: 0, err: [0; 128] };
        // SAFETY: the entry's struct.
        unsafe { self.bridge.call(Call::Layer, &mut args) };
        if args.ok == 0 {
            p.failures += 1;
            p.retry = Some(now + Duration::from_millis(250));
            tracing::warn!(tries = p.failures, "metal: no layer on the window yet: {}", bridge::text(&args.err));
            return false;
        }
        tracing::info!(width = args.width, height = args.height, "metal: presenting through the window's Metal layer");
        p.window = Some(hwnd.0 as usize);
        LAYER_HWND.store(hwnd.0 as usize, Ordering::Release);
        let mut rect = windows::Win32::Foundation::RECT::default();
        // SAFETY: `hwnd` is the window we just attached to.
        if unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowRect(hwnd, &mut rect) }.is_ok() {
            *LAST_WINDOW_RECT.lock().unwrap_or_else(|e| e.into_inner()) =
                Some([rect.left, rect.top, rect.right, rect.bottom]);
        }
        true
    }
}
