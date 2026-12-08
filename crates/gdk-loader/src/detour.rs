//! Log-only detours: an observer runs before a function of the title (an
//! *entry* hook) or before the callee of one `call rel32` instruction (a
//! *call-site* hook), then the original runs unchanged. Used by
//! [`crate::title_hooks`]; off unless that module is switched on.
//!
//! Nothing here knows a title. A hook names an RVA, the exact bytes that
//! must be there (all-or-nothing: other bytes, and the hook is refused
//! before anything is allocated or written) and its kind:
//!
//! - `Entry`: the bytes are the *displaced* prologue, 5 to 32 bytes of
//!   whole instructions that hold no RIP-relative operand and no relative
//!   branch, and that no branch lands inside (the caller has checked this
//!   with a disassembler; this module cannot decode x86). The entry
//!   becomes `E9 rel32` to the hook's thunk plus `CC` padding up to the
//!   displaced length. The *trampoline* holds the displaced bytes, copied
//!   unchanged, then `jmp [rip+0]` to `entry + len`.
//! - `Call`: the bytes are the 5-byte `E8 rel32` itself. Its rel32 is
//!   pointed at the thunk, which ends in `jmp [rip+0]` to the original
//!   callee. The call's return address (`site + 5`) is untouched, so the
//!   callee returns where it always did.
//!
//! # The thunk (164 bytes, at a 256-byte slot of a pool near the image)
//!
//! On entry `rsp = R` with `[R]` the return address, as at the callee's
//! first instruction, so `R ≡ 8 (mod 16)` (Win64).
//!
//! ```text
//! pushfq                               ; [R-0x08] rflags
//! push rax, rcx, rdx, rbx, rbp, rsi, rdi, r8 .. r15
//!                                      ; [R-0x10] rax ... [R-0x80] r15
//! sub rsp, 0x88                        ; S = R-0x108, S ≡ 0 (mod 16)
//! movups [rsp+0x20+16*i], xmm{i}       ; i = 0..5 (S+0x20 ≡ 0, but movups
//!                                      ;   does not depend on it)
//! cld                                  ; Win64: DF clear at a call
//! lea rcx, [rsp+0x20]                  ; arg 1: &Ctx (= S+0x20)
//! mov rdx, imm64                       ; arg 2: the hook's cookie
//! mov rax, imm64                       ; the observer
//! call rax                             ; rsp = S ≡ 0 (mod 16); [S, S+0x20)
//!                                      ;   is the observer's shadow space
//! movups xmm{i}, [rsp+0x20+16*i]       ; i = 0..5
//! add rsp, 0x88
//! pop r15 .. r8, rdi, rsi, rbp, rbx, rdx, rcx, rax
//! popfq                                ; every flag back, DF included
//! jmp [rip+0] ; dq then                ; trampoline / original callee
//! ```
//!
//! The observer (`extern "win64" fn(*const Ctx, u64)`) may change every
//! volatile register (rax, rcx, rdx, r8-r11, xmm0-5, the upper halves of
//! every ymm, flags) and its shadow space: everything the original may
//! read at its entry (rcx, rdx, r8, r9, the stack arguments at `[R+0x28]`
//! on, xmm0-3, and, beyond what Win64 promises, rax, r10, r11, xmm4-5 and
//! the flags) is restored from the frame. Callee-saved registers (rbx, rbp,
//! rsi, rdi, r12-r15, xmm6-15) the observer keeps by the ABI; they are
//! pushed for the observer to read and popped unchanged. Nothing the
//! original owns is written: the frame lies below `R`, where only the
//! (future) callee may write. The upper halves of ymm0-5 are not saved:
//! no hooked function takes 256-bit arguments (Win64 passes `__m256` by
//! reference), and the observer is built without AVX.
//!
//! # Memory and order ([`CodeMemory`])
//!
//! All hooks are checked first (their bytes, shape and reach); then one
//! pool is allocated within ±2 GiB of every byte of the image, the thunks
//! and trampolines are written into it while it is writable, and it is
//! made executable and read-only (`PAGE_EXECUTE_READ`, then
//! `FlushInstructionCache`) *before* any entry is changed. Each entry is
//! then written by the compare-then-write patcher (`patch_code`: the bytes
//! compared again, `PAGE_EXECUTE_READWRITE` for the write, the old
//! protection back, `FlushInstructionCache`). The caller installs before
//! any title thread exists, so no thread can be inside a displaced range.
//!
//! The thunk, the trampoline and the displaced bytes have no unwind data:
//! an exception raised *inside the observer* that has to unwind through the
//! thunk would not find its frames, which is why observers never fault
//! (they read title memory through the kernel).

/// What the observer sees: the registers at the hook, as the original
/// would have them at its first instruction. `rsp` there is the address
/// of [`Ctx::ret`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Ctx {
    /// xmm0-xmm5, low quadword first.
    pub xmm: [[u64; 2]; 6],
    /// Alignment of the frame (unused).
    pub pad: u64,
    pub r15: u64,
    pub r14: u64,
    pub r13: u64,
    pub r12: u64,
    pub r11: u64,
    pub r10: u64,
    pub r9: u64,
    pub r8: u64,
    pub rdi: u64,
    pub rsi: u64,
    pub rbp: u64,
    pub rbx: u64,
    pub rdx: u64,
    pub rcx: u64,
    pub rax: u64,
    pub rflags: u64,
    /// `[rsp]` at the hook: the return address.
    pub ret: u64,
}

const _: () = {
    assert!(std::mem::offset_of!(Ctx, pad) == 0x60);
    assert!(std::mem::offset_of!(Ctx, r15) == 0x68);
    assert!(std::mem::offset_of!(Ctx, rax) == 0xD8);
    assert!(std::mem::offset_of!(Ctx, rflags) == 0xE0);
    assert!(std::mem::offset_of!(Ctx, ret) == 0xE8);
};

impl Ctx {
    /// `rsp` at the hook (the callee's first instruction).
    pub fn rsp(&self) -> u64 {
        std::ptr::from_ref(&self.ret) as u64
    }
}

/// Where a hook sits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Site {
    /// A function's first instruction; the bytes are its displaced prologue.
    Entry,
    /// A `call rel32` (`E8`), retargeted.
    Call,
}

/// One hook to place.
#[derive(Clone, Debug)]
pub struct Hook<'a> {
    pub rva: u32,
    pub site: Site,
    /// The bytes that must be at `rva`: the displaced prologue, or the call.
    pub original: &'a [u8],
    /// `extern "win64" fn(*const Ctx, u64)`.
    pub observer: u64,
    /// The observer's second argument.
    pub cookie: u64,
}

/// Why a hook was not placed (nothing of it was written).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// Other bytes at the site (another build), or the site not readable.
    Bytes { found: Vec<u8> },
    /// The hook itself is malformed.
    Shape(&'static str),
    /// The pool or the original callee is out of rel32 reach.
    Reach,
    /// No pool near the image, or it could not be made executable.
    Memory,
    /// The site's bytes changed between the check and the write.
    Write,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refusal::Bytes { found } => write!(f, "other bytes at the site: {}", hex(found)),
            Refusal::Shape(s) => write!(f, "malformed hook: {s}"),
            Refusal::Reach => f.write_str("out of rel32 reach"),
            Refusal::Memory => f.write_str("no executable pool near the image"),
            Refusal::Write => f.write_str("the site could not be written"),
        }
    }
}

/// Bytes as lower-case hex.
pub fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

/// A placed hook's addresses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Placed {
    pub site: u64,
    pub thunk: u64,
    /// Entry hooks: the displaced bytes and the jump back.
    pub trampoline: Option<u64>,
    /// Call-site hooks: the call's original target.
    pub callee: Option<u64>,
    /// What now stands at the site.
    pub patch: Vec<u8>,
}

/// The memory the installer works on: the mapped image and a pool near it.
/// The process's own memory on Windows ([`ProcessMemory`]); a buffer in
/// tests and the offline dry run.
pub trait CodeMemory {
    /// Copies `out.len()` bytes at `addr`; false if not readable.
    fn read(&self, addr: u64, out: &mut [u8]) -> bool;
    /// Fresh writable storage of `bytes` whose every byte is within rel32
    /// reach of every byte of `[base, base + size)`.
    fn alloc_near(&mut self, base: u64, size: u64, bytes: usize) -> Option<u64>;
    /// Writes into storage from [`alloc_near`](Self::alloc_near).
    fn write_pool(&mut self, addr: u64, bytes: &[u8]) -> bool;
    /// Makes that storage executable and read-only.
    fn seal_pool(&mut self, addr: u64, len: usize) -> bool;
    /// Writes `replacement` over the image at `addr` if `original` is there.
    fn patch(&mut self, addr: u64, original: &[u8], replacement: &[u8]) -> bool;
}

/// A thunk's slot in the pool.
pub const SLOT: usize = 256;
/// The trampoline's offset in its slot.
pub const TRAMPOLINE_AT: usize = 0xB0;
/// Longest displaced prologue.
pub const MAX_DISPLACED: usize = 32;
/// The thunk's frame below the 16 pushes.
const FRAME: u32 = 0x88;

/// The `rel32` of a 5-byte jump or call at `at` to `to`.
pub fn rel32(at: u64, to: u64) -> Option<i32> {
    i32::try_from((to as i64).wrapping_sub(at.wrapping_add(5) as i64)).ok()
}

/// `jmp [rip+0]; dq to` (14 bytes): reaches anywhere.
pub fn abs_jmp(to: u64) -> [u8; 14] {
    let mut b = [0u8; 14];
    b[..6].copy_from_slice(&[0xFF, 0x25, 0, 0, 0, 0]);
    b[6..].copy_from_slice(&to.to_le_bytes());
    b
}

/// The thunk (see the module text) that calls `observer(ctx, cookie)` and
/// then jumps to `then`.
pub fn thunk(observer: u64, cookie: u64, then: u64) -> Vec<u8> {
    let mut c = Vec::with_capacity(TRAMPOLINE_AT);
    c.push(0x9C); // pushfq
    c.extend([0x50, 0x51, 0x52, 0x53, 0x55, 0x56, 0x57]); // push rax rcx rdx rbx rbp rsi rdi
    for r in 0..8u8 {
        c.extend([0x41, 0x50 + r]); // push r8 .. r15
    }
    c.extend([0x48, 0x81, 0xEC]); // sub rsp, imm32
    c.extend(FRAME.to_le_bytes());
    for i in 0..6u8 {
        c.extend([0x0F, 0x11, 0x44 + 8 * i, 0x24, 0x20 + 16 * i]); // movups [rsp+0x20+16i], xmm{i}
    }
    c.push(0xFC); // cld
    c.extend([0x48, 0x8D, 0x4C, 0x24, 0x20]); // lea rcx, [rsp+0x20]
    c.extend([0x48, 0xBA]); // mov rdx, imm64
    c.extend(cookie.to_le_bytes());
    c.extend([0x48, 0xB8]); // mov rax, imm64
    c.extend(observer.to_le_bytes());
    c.extend([0xFF, 0xD0]); // call rax
    for i in 0..6u8 {
        c.extend([0x0F, 0x10, 0x44 + 8 * i, 0x24, 0x20 + 16 * i]); // movups xmm{i}, [rsp+0x20+16i]
    }
    c.extend([0x48, 0x81, 0xC4]); // add rsp, imm32
    c.extend(FRAME.to_le_bytes());
    for r in (0..8u8).rev() {
        c.extend([0x41, 0x58 + r]); // pop r15 .. r8
    }
    c.extend([0x5F, 0x5E, 0x5D, 0x5B, 0x5A, 0x59, 0x58]); // pop rdi rsi rbp rbx rdx rcx rax
    c.push(0x9D); // popfq
    c.extend(abs_jmp(then));
    debug_assert!(c.len() <= TRAMPOLINE_AT);
    c
}

/// The trampoline: the displaced bytes, then a jump to `resume`.
pub fn trampoline(displaced: &[u8], resume: u64) -> Vec<u8> {
    let mut c = displaced.to_vec();
    c.extend(abs_jmp(resume));
    c
}

/// A hook checked against the image, not yet written.
struct Checked {
    site: u64,
    callee: Option<u64>,
}

fn check(mem: &impl CodeMemory, base: u64, size: u64, h: &Hook<'_>) -> Result<Checked, Refusal> {
    let len = h.original.len();
    match h.site {
        Site::Entry if !(5..=MAX_DISPLACED).contains(&len) => {
            return Err(Refusal::Shape("an entry hook displaces 5 to 32 bytes"));
        }
        Site::Call if len != 5 || h.original[0] != 0xE8 => {
            return Err(Refusal::Shape("a call-site hook is one 5-byte E8 rel32"));
        }
        _ => {}
    }
    if u64::from(h.rva) + len as u64 > size {
        return Err(Refusal::Shape("outside the image"));
    }
    let site = base + u64::from(h.rva);
    let mut found = vec![0u8; len];
    if !mem.read(site, &mut found) || found != h.original {
        return Err(Refusal::Bytes { found });
    }
    let callee = (h.site == Site::Call).then(|| {
        let rel = i32::from_le_bytes(h.original[1..5].try_into().unwrap_or_default());
        site.wrapping_add(5).wrapping_add(i64::from(rel) as u64)
    });
    Ok(Checked { site, callee })
}

/// Places `hooks` on the image `[base, base + size)`: per hook, where it
/// went or why not. A refused hook leaves its site untouched; when every
/// hook is refused at the check, nothing is allocated.
pub fn install(
    mem: &mut impl CodeMemory,
    base: u64,
    size: u64,
    hooks: &[Hook<'_>],
) -> Vec<Result<Placed, Refusal>> {
    let mut out: Vec<Result<Placed, Refusal>> = Vec::with_capacity(hooks.len());
    let checked: Vec<_> = hooks.iter().map(|h| check(mem, base, size, h)).collect();
    let n = checked.iter().filter(|c| c.is_ok()).count();
    let pool = if n == 0 {
        None
    } else {
        mem.alloc_near(base, size, (n * SLOT).next_multiple_of(4096))
    };
    // Build and write every thunk while the pool is writable.
    let mut slot = 0usize;
    let mut built: Vec<Option<(Placed, Vec<u8>)>> = Vec::with_capacity(hooks.len());
    for (h, c) in hooks.iter().zip(checked) {
        let c = match (c, pool) {
            (Err(e), _) => {
                out.push(Err(e));
                built.push(None);
                continue;
            }
            (Ok(_), None) => {
                out.push(Err(Refusal::Memory));
                built.push(None);
                continue;
            }
            (Ok(c), Some(_)) => c,
        };
        let at = pool.unwrap_or_default() + (slot * SLOT) as u64;
        slot += 1;
        let tramp = at + TRAMPOLINE_AT as u64;
        let (then, trampoline_at) = match h.site {
            Site::Entry => (tramp, Some(tramp)),
            Site::Call => (c.callee.unwrap_or_default(), None),
        };
        let Some(rel) = rel32(c.site, at) else {
            out.push(Err(Refusal::Reach));
            built.push(None);
            continue;
        };
        let mut patch = vec![if h.site == Site::Entry { 0xE9 } else { 0xE8 }];
        patch.extend(rel.to_le_bytes());
        patch.resize(h.original.len(), 0xCC);
        let mut code = thunk(h.observer, h.cookie, then);
        if h.site == Site::Entry {
            code.resize(TRAMPOLINE_AT, 0xCC);
            code.extend(trampoline(h.original, c.site + h.original.len() as u64));
        }
        if !mem.write_pool(at, &code) {
            out.push(Err(Refusal::Memory));
            built.push(None);
            continue;
        }
        let placed = Placed { site: c.site, thunk: at, trampoline: trampoline_at, callee: c.callee, patch };
        out.push(Ok(placed.clone()));
        built.push(Some((placed, h.original.to_vec())));
    }
    // Executable before any entry leads into it.
    if let Some(pool) = pool
        && !mem.seal_pool(pool, (n * SLOT).next_multiple_of(4096))
    {
        for o in out.iter_mut() {
            if o.is_ok() {
                *o = Err(Refusal::Memory);
            }
        }
        return out;
    }
    for (o, b) in out.iter_mut().zip(built) {
        if let Some((placed, original)) = b
            && !mem.patch(placed.site, &original, &placed.patch)
        {
            *o = Err(Refusal::Write);
        }
    }
    out
}

/// The process's own memory: the mapped image and a pool from
/// `near_image`.
#[cfg(windows)]
#[derive(Default)]
pub struct ProcessMemory {
    /// Pools allocated (for tests).
    pub allocations: usize,
}

#[cfg(windows)]
impl CodeMemory for ProcessMemory {
    fn read(&self, addr: u64, out: &mut [u8]) -> bool {
        use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
        let mut done = 0;
        // SAFETY: the kernel checks the source; `out` is ours. -1 is the
        // current-process pseudo handle.
        unsafe { ReadProcessMemory(-1isize as _, addr as *const _, out.as_mut_ptr().cast(), out.len(), &mut done) != 0 }
    }

    fn alloc_near(&mut self, base: u64, size: u64, bytes: usize) -> Option<u64> {
        let p = crate::tls::near_image(base as usize, size as usize, bytes).ok()?;
        self.allocations += 1;
        Some(p as u64)
    }

    fn write_pool(&mut self, addr: u64, bytes: &[u8]) -> bool {
        // SAFETY: inside our own read-write pool (alloc_near).
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), addr as *mut u8, bytes.len()) };
        true
    }

    fn seal_pool(&mut self, addr: u64, len: usize) -> bool {
        use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
        use windows_sys::Win32::System::Memory::{PAGE_EXECUTE_READ, VirtualProtect};
        let mut old = 0;
        // SAFETY: our pool; no thread runs in it yet.
        unsafe {
            VirtualProtect(addr as *const _, len, PAGE_EXECUTE_READ, &mut old) != 0
                && FlushInstructionCache(-1isize as _, addr as *const _, len) != 0
        }
    }

    fn patch(&mut self, addr: u64, original: &[u8], replacement: &[u8]) -> bool {
        crate::patch::patch_code(addr, 0, original, replacement)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// An image and a pool in buffers.
    pub(crate) struct Buffers {
        pub base: u64,
        pub image: Vec<u8>,
        /// Where the pool is put: this many bytes below the image.
        pub pool_below: u64,
        pub pool_at: u64,
        pub pool: Vec<u8>,
        pub sealed: bool,
        pub allocations: usize,
    }

    impl Buffers {
        pub(crate) fn new(base: u64, image: Vec<u8>) -> Self {
            Buffers { base, image, pool_below: 0x10000, pool_at: 0, pool: Vec::new(), sealed: false, allocations: 0 }
        }
    }

    impl CodeMemory for Buffers {
        fn read(&self, addr: u64, out: &mut [u8]) -> bool {
            let Some(at) = addr.checked_sub(self.base).map(|a| a as usize) else { return false };
            match self.image.get(at..at + out.len()) {
                Some(b) => {
                    out.copy_from_slice(b);
                    true
                }
                None => false,
            }
        }
        fn alloc_near(&mut self, base: u64, _size: u64, bytes: usize) -> Option<u64> {
            self.allocations += 1;
            self.pool_at = base.checked_sub(self.pool_below)?;
            self.pool = vec![0; bytes];
            Some(self.pool_at)
        }
        fn write_pool(&mut self, addr: u64, bytes: &[u8]) -> bool {
            assert!(!self.sealed, "pool written after it was sealed");
            let at = (addr - self.pool_at) as usize;
            self.pool[at..at + bytes.len()].copy_from_slice(bytes);
            true
        }
        fn seal_pool(&mut self, addr: u64, len: usize) -> bool {
            assert_eq!((addr, len), (self.pool_at, self.pool.len()));
            self.sealed = true;
            true
        }
        fn patch(&mut self, addr: u64, original: &[u8], replacement: &[u8]) -> bool {
            assert!(self.sealed, "an entry changed before the pool was executable");
            let at = (addr - self.base) as usize;
            if self.image[at..at + original.len()] != *original || original.len() != replacement.len() {
                return false;
            }
            self.image[at..at + replacement.len()].copy_from_slice(replacement);
            true
        }
    }

    const PROLOGUE: [u8; 6] = [0x41, 0x54, 0x55, 0x53, 0x56, 0x57];

    fn image() -> Vec<u8> {
        let mut img = vec![0xCCu8; 0x4000];
        img[0x1000..0x1006].copy_from_slice(&PROLOGUE);
        // call rel32 at 0x2000 to 0x3000: rel = 0x3000 - 0x2005.
        img[0x2000] = 0xE8;
        img[0x2001..0x2005].copy_from_slice(&(0x3000i32 - 0x2005).to_le_bytes());
        img
    }

    #[test]
    fn rel32_math_and_reach() {
        assert_eq!(rel32(0x1000, 0x1005), Some(0));
        assert_eq!(rel32(0x1000, 0x1000), Some(-5));
        assert_eq!(rel32(0x1_0000_0000, 0x1_0000_0005 + i32::MAX as u64), Some(i32::MAX));
        assert_eq!(rel32(0x1_0000_0000, 0x1_0000_0006 + i32::MAX as u64), None);
        assert_eq!(rel32(0x1_0000_0000 + 0x8000_0000 - 5, 0x1_0000_0000), Some(i32::MIN));
        assert_eq!(rel32(0x1_0000_0000 + 0x8000_0000 - 4, 0x1_0000_0000), None);
    }

    #[test]
    fn thunk_bytes_are_exact() {
        let t = thunk(0x1122_3344_5566_7788, 7, 0xAABB_CCDD_EEFF_0011);
        assert_eq!(t.len(), 164);
        assert_eq!(&t[..24], &[0x9C, 0x50, 0x51, 0x52, 0x53, 0x55, 0x56, 0x57, 0x41, 0x50, 0x41, 0x51, 0x41, 0x52, 0x41, 0x53, 0x41, 0x54, 0x41, 0x55, 0x41, 0x56, 0x41, 0x57]);
        assert_eq!(&t[24..31], &[0x48, 0x81, 0xEC, 0x88, 0, 0, 0]);
        // movups, not movaps: no dependence on the stack's alignment at the hook.
        assert_eq!(&t[31..36], &[0x0F, 0x11, 0x44, 0x24, 0x20]);
        assert_eq!(&t[56..61], &[0x0F, 0x11, 0x6C, 0x24, 0x70]);
        assert_eq!(&t[61..67], &[0xFC, 0x48, 0x8D, 0x4C, 0x24, 0x20]);
        assert_eq!(&t[67..77], &[0x48, 0xBA, 7, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(&t[77..79], &[0x48, 0xB8]);
        assert_eq!(&t[79..87], &0x1122_3344_5566_7788u64.to_le_bytes());
        assert_eq!(&t[87..89], &[0xFF, 0xD0]);
        assert_eq!(&t[89..94], &[0x0F, 0x10, 0x44, 0x24, 0x20]);
        assert_eq!(&t[114..119], &[0x0F, 0x10, 0x6C, 0x24, 0x70]);
        assert_eq!(&t[119..126], &[0x48, 0x81, 0xC4, 0x88, 0, 0, 0]);
        assert_eq!(&t[126..150], &[0x41, 0x5F, 0x41, 0x5E, 0x41, 0x5D, 0x41, 0x5C, 0x41, 0x5B, 0x41, 0x5A, 0x41, 0x59, 0x41, 0x58, 0x5F, 0x5E, 0x5D, 0x5B, 0x5A, 0x59, 0x58, 0x9D]);
        assert_eq!(&t[150..], &abs_jmp(0xAABB_CCDD_EEFF_0011));
        // 16 pushes + 0x88: rsp at the call is 0x108 below R (≡ 8), so ≡ 0.
        assert_eq!((16 * 8 + 0x88) % 16, 8);
    }

    #[test]
    fn entry_hook_writes_jump_thunk_and_trampoline() {
        let base = 0x7FF6_0000_0000;
        let mut m = Buffers::new(base, image());
        let before = m.image.clone();
        let hooks = [Hook { rva: 0x1000, site: Site::Entry, original: &PROLOGUE, observer: 0xABCD, cookie: 3 }];
        let r = install(&mut m, base, 0x4000, &hooks);
        let p = r[0].clone().unwrap();
        let pool = base - 0x10000;
        assert_eq!(p.thunk, pool);
        assert_eq!(p.trampoline, Some(pool + TRAMPOLINE_AT as u64));
        let rel = (pool as i64 - (base + 0x1005) as i64) as i32;
        let mut want = vec![0xE9];
        want.extend(rel.to_le_bytes());
        want.push(0xCC);
        assert_eq!(&m.image[0x1000..0x1006], &want[..]);
        // Nothing else of the image changed.
        let diff: Vec<_> = (0..before.len()).filter(|&i| before[i] != m.image[i]).collect();
        assert!(diff.iter().all(|&i| (0x1000..0x1006).contains(&i)));
        // Thunk ends in a jump to the trampoline; trampoline = prologue + jump back.
        assert_eq!(&m.pool[150..164], &abs_jmp(pool + TRAMPOLINE_AT as u64));
        let t = TRAMPOLINE_AT;
        assert_eq!(&m.pool[t..t + 6], &PROLOGUE);
        assert_eq!(&m.pool[t + 6..t + 20], &abs_jmp(base + 0x1006));
        assert!(m.pool[164..t].iter().all(|&b| b == 0xCC));
    }

    #[test]
    fn call_hook_retargets_and_jumps_to_the_callee() {
        let base = 0x1_4000_0000;
        let mut m = Buffers::new(base, image());
        let orig = m.image[0x2000..0x2005].to_vec();
        let hooks = [Hook { rva: 0x2000, site: Site::Call, original: &orig, observer: 1, cookie: 0 }];
        let p = install(&mut m, base, 0x4000, &hooks)[0].clone().unwrap();
        assert_eq!(p.callee, Some(base + 0x3000));
        assert_eq!(p.trampoline, None);
        let rel = i32::from_le_bytes(m.image[0x2001..0x2005].try_into().unwrap());
        assert_eq!(m.image[0x2000], 0xE8);
        assert_eq!((base + 0x2005).wrapping_add(i64::from(rel) as u64), p.thunk);
        assert_eq!(&m.pool[150..164], &abs_jmp(base + 0x3000));
    }

    #[test]
    fn a_wrong_signature_changes_nothing_and_allocates_nothing() {
        let base = 0x1_4000_0000;
        let mut m = Buffers::new(base, image());
        let before = m.image.clone();
        let wrong = [0x41, 0x54, 0x55, 0x53, 0x56, 0x56];
        let hooks = [Hook { rva: 0x1000, site: Site::Entry, original: &wrong, observer: 1, cookie: 0 }];
        let r = install(&mut m, base, 0x4000, &hooks);
        assert_eq!(r[0], Err(Refusal::Bytes { found: PROLOGUE.to_vec() }));
        assert_eq!(m.image, before);
        assert_eq!(m.allocations, 0);
    }

    #[test]
    fn one_refused_hook_leaves_the_others() {
        let base = 0x1_4000_0000;
        let mut m = Buffers::new(base, image());
        let call = m.image[0x2000..0x2005].to_vec();
        let wrong = [0x90; 6];
        let hooks = [
            Hook { rva: 0x1000, site: Site::Entry, original: &wrong, observer: 1, cookie: 0 },
            Hook { rva: 0x2000, site: Site::Call, original: &call, observer: 1, cookie: 1 },
        ];
        let r = install(&mut m, base, 0x4000, &hooks);
        assert!(r[0].is_err() && r[1].is_ok());
        assert_eq!(&m.image[0x1000..0x1006], &PROLOGUE);
        // The one placed hook took the first slot.
        assert_eq!(r[1].as_ref().unwrap().thunk, base - 0x10000);
    }

    #[test]
    fn shapes_and_reach_are_refused() {
        let base = 0x1_4000_0000;
        let mut m = Buffers::new(base, image());
        let short = [0x41, 0x54, 0x55, 0x53];
        let not_call = [0xE9, 0, 0, 0, 0];
        let r = install(&mut m, base, 0x4000, &[
            Hook { rva: 0x1000, site: Site::Entry, original: &short, observer: 1, cookie: 0 },
            Hook { rva: 0x2000, site: Site::Call, original: &not_call, observer: 1, cookie: 0 },
            Hook { rva: 0x3FFE, site: Site::Entry, original: &PROLOGUE, observer: 1, cookie: 0 },
        ]);
        assert!(r.iter().all(|r| matches!(r, Err(Refusal::Shape(_)))));
        assert_eq!(m.allocations, 0);
        // A pool 3 GiB away is out of reach: refused, the site unchanged.
        m.pool_below = 3 << 30;
        let r = install(&mut m, base, 0x4000, &[Hook { rva: 0x1000, site: Site::Entry, original: &PROLOGUE, observer: 1, cookie: 0 }]);
        assert_eq!(r[0], Err(Refusal::Reach));
        assert_eq!(&m.image[0x1000..0x1006], &PROLOGUE);
    }

    #[test]
    fn ctx_layout_matches_the_pushes() {
        // Thunk pushes rflags first (just below R), r15 last; Ctx starts
        // 0x20 above the final rsp S = R - 0x108, so ret is at R.
        assert_eq!(std::mem::size_of::<Ctx>(), 0xF0);
        assert_eq!(0x20 + std::mem::offset_of!(Ctx, ret), 0x108);
        assert_eq!(0x20 + std::mem::offset_of!(Ctx, rflags), 0x108 - 8);
        assert_eq!(0x20 + std::mem::offset_of!(Ctx, r15), 0x108 - 0x80);
    }
}

/// The mechanism run for real (under Wine and Rosetta on a Mac): probe
/// functions with known prologues, hooked by [`install`] in this test
/// executable, an observer that clobbers every volatile register, its
/// shadow space and 512 bytes below its stack pointer, and a harness that
/// loads every register with random values, calls, and records what the
/// probe saw and what came back.
#[cfg(all(test, windows))]
pub(crate) mod wine {
    use super::*;
    use std::cell::Cell;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

    /// Harness input. gpr: rax rcx rdx rbx (rsp) rbp rsi rdi r8..r15.
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub(crate) struct Regs {
        pub(crate) gpr: [u64; 16],
        pub(crate) xmm: [[u64; 2]; 16],
        pub(crate) flags: u64,
        /// Arguments 6, 7, 8 (on the stack).
        pub(crate) stack: [u64; 3],
    }

    /// What came back. `ret`: the harness's return label.
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub(crate) struct After {
        pub(crate) gpr: [u64; 16],
        pub(crate) xmm: [[u64; 2]; 16],
        pub(crate) ret: u64,
        pub(crate) rsp_before: u64,
        pub(crate) rsp_after: u64,
    }

    /// What the probe saw after its prologue. gpr[4] = R (rsp at entry).
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub(crate) struct Seen {
        gpr: [u64; 16],
        flags: u64,
        xmm: [[u64; 2]; 6],
        ret: u64,
        args: [u64; 4],
    }

    const _: () = {
        assert!(std::mem::offset_of!(Regs, flags) == 0x180);
        assert!(std::mem::offset_of!(Regs, stack) == 0x188);
        assert!(std::mem::offset_of!(After, ret) == 0x180);
        assert!(std::mem::offset_of!(After, rsp_after) == 0x190);
        assert!(std::mem::offset_of!(Seen, flags) == 0x80);
        assert!(std::mem::offset_of!(Seen, xmm) == 0x88);
        assert!(std::mem::offset_of!(Seen, ret) == 0xE8);
        assert!(std::mem::offset_of!(Seen, args) == 0xF0);
    };

    std::arch::global_asm!(
        r#"
.macro DT_HEAD name
    .globl \name
    .p2align 4
\name:
    push rbx
    push rbp
    push rsi
    push rdi
    push r12
    push r13
    push r14
    push r15
    sub rsp, 0xF8
    movaps [rsp + 0x40], xmm6
    movaps [rsp + 0x50], xmm7
    movaps [rsp + 0x60], xmm8
    movaps [rsp + 0x70], xmm9
    movaps [rsp + 0x80], xmm10
    movaps [rsp + 0x90], xmm11
    movaps [rsp + 0xA0], xmm12
    movaps [rsp + 0xB0], xmm13
    movaps [rsp + 0xC0], xmm14
    movaps [rsp + 0xD0], xmm15
    mov [rsp + 0xE0], rdx
    mov [rsp + 0xE8], r8
    mov [rsp + 0xF0], r9
    mov [rsp + 0x20], r9
    mov rax, [rcx + 0x188]
    mov [rsp + 0x28], rax
    mov rax, [rcx + 0x190]
    mov [rsp + 0x30], rax
    mov rax, [rcx + 0x198]
    mov [rsp + 0x38], rax
    mov rax, [rsp + 0xE0]
    mov [rax + 0x188], rsp
    movups xmm0, [rcx + 0x80]
    movups xmm1, [rcx + 0x90]
    movups xmm2, [rcx + 0xA0]
    movups xmm3, [rcx + 0xB0]
    movups xmm4, [rcx + 0xC0]
    movups xmm5, [rcx + 0xD0]
    movups xmm6, [rcx + 0xE0]
    movups xmm7, [rcx + 0xF0]
    movups xmm8, [rcx + 0x100]
    movups xmm9, [rcx + 0x110]
    movups xmm10, [rcx + 0x120]
    movups xmm11, [rcx + 0x130]
    movups xmm12, [rcx + 0x140]
    movups xmm13, [rcx + 0x150]
    movups xmm14, [rcx + 0x160]
    movups xmm15, [rcx + 0x170]
    push qword ptr [rcx + 0x180]
    popfq
    mov rax, [rcx + 0x00]
    mov rdx, [rcx + 0x10]
    mov rbx, [rcx + 0x18]
    mov rbp, [rcx + 0x28]
    mov rsi, [rcx + 0x30]
    mov rdi, [rcx + 0x38]
    mov r8, [rcx + 0x40]
    mov r9, [rcx + 0x48]
    mov r10, [rcx + 0x50]
    mov r11, [rcx + 0x58]
    mov r12, [rcx + 0x60]
    mov r13, [rcx + 0x68]
    mov r14, [rcx + 0x70]
    mov r15, [rcx + 0x78]
    mov rcx, [rcx + 0x08]
.endm

.macro DT_TAIL ret
    push rax
    mov rax, [rsp + 8 + 0xE0]
    mov [rax + 0x18], rbx
    mov [rax + 0x28], rbp
    mov [rax + 0x30], rsi
    mov [rax + 0x38], rdi
    mov [rax + 0x60], r12
    mov [rax + 0x68], r13
    mov [rax + 0x70], r14
    mov [rax + 0x78], r15
    pop qword ptr [rax]
    movups [rax + 0x80], xmm0
    movups [rax + 0x90], xmm1
    movups [rax + 0xA0], xmm2
    movups [rax + 0xB0], xmm3
    movups [rax + 0xC0], xmm4
    movups [rax + 0xD0], xmm5
    movups [rax + 0xE0], xmm6
    movups [rax + 0xF0], xmm7
    movups [rax + 0x100], xmm8
    movups [rax + 0x110], xmm9
    movups [rax + 0x120], xmm10
    movups [rax + 0x130], xmm11
    movups [rax + 0x140], xmm12
    movups [rax + 0x150], xmm13
    movups [rax + 0x160], xmm14
    movups [rax + 0x170], xmm15
    lea rcx, [rip + \ret]
    mov [rax + 0x180], rcx
    mov [rax + 0x190], rsp
    movaps xmm6, [rsp + 0x40]
    movaps xmm7, [rsp + 0x50]
    movaps xmm8, [rsp + 0x60]
    movaps xmm9, [rsp + 0x70]
    movaps xmm10, [rsp + 0x80]
    movaps xmm11, [rsp + 0x90]
    movaps xmm12, [rsp + 0xA0]
    movaps xmm13, [rsp + 0xB0]
    movaps xmm14, [rsp + 0xC0]
    movaps xmm15, [rsp + 0xD0]
    add rsp, 0xF8
    pop r15
    pop r14
    pop r13
    pop r12
    pop rdi
    pop rsi
    pop rbp
    pop rbx
    ret
.endm

.macro DT_RECORD d
    pushfq
    push rax
    mov rax, [rsp + \d + 16 + 0x28]
    mov [rax + 0x08], rcx
    mov [rax + 0x10], rdx
    mov [rax + 0x18], rbx
    mov [rax + 0x28], rbp
    mov [rax + 0x30], rsi
    mov [rax + 0x38], rdi
    mov [rax + 0x40], r8
    mov [rax + 0x48], r9
    mov [rax + 0x50], r10
    mov [rax + 0x58], r11
    mov [rax + 0x60], r12
    mov [rax + 0x68], r13
    mov [rax + 0x70], r14
    mov [rax + 0x78], r15
    pop qword ptr [rax]
    pop qword ptr [rax + 0x80]
    movups [rax + 0x88], xmm0
    movups [rax + 0x98], xmm1
    movups [rax + 0xA8], xmm2
    movups [rax + 0xB8], xmm3
    movups [rax + 0xC8], xmm4
    movups [rax + 0xD8], xmm5
    mov rcx, [rsp + \d]
    mov [rax + 0xE8], rcx
    lea rcx, [rsp + \d]
    mov [rax + 0x20], rcx
    mov rcx, [rsp + \d + 0x28]
    mov [rax + 0xF0], rcx
    mov rcx, [rsp + \d + 0x30]
    mov [rax + 0xF8], rcx
    mov rcx, [rsp + \d + 0x38]
    mov [rax + 0x100], rcx
    mov rcx, [rsp + \d + 0x40]
    mov [rax + 0x108], rcx
    setc dl
    movzx edx, dl
    mov rcx, rax
    mov rax, [rcx + 0x08]
    add rax, [rcx + 0x10]
    add rax, [rcx + 0x40]
    add rax, [rcx + 0x48]
    add rax, [rcx + 0xF8]
    add rax, rdx
    addsd xmm0, xmm2
.endm

DT_HEAD macbox_dt_harness
    call qword ptr [rsp + 0xE8]
    .globl macbox_dt_ret_a
macbox_dt_ret_a:
DT_TAIL macbox_dt_ret_a

DT_HEAD macbox_dt_harness_site
    .globl macbox_dt_site_call
macbox_dt_site_call:
    call macbox_dt_probe_h
    .globl macbox_dt_ret_b
macbox_dt_ret_b:
DT_TAIL macbox_dt_ret_b

    .globl macbox_dt_probe_f
    .p2align 4
macbox_dt_probe_f:
    push r12
    push r13
    push rbx
DT_RECORD 24
    pop rbx
    pop r13
    pop r12
    ret

    .globl macbox_dt_probe_g
    .p2align 4
macbox_dt_probe_g:
    push rdi
    sub rsp, 0x30
DT_RECORD 0x38
    add rsp, 0x30
    pop rdi
    ret

    .globl macbox_dt_probe_h
    .p2align 4
macbox_dt_probe_h:
    push rbx
DT_RECORD 8
    pop rbx
    ret

    .globl macbox_dt_probe_w
    .p2align 4
macbox_dt_probe_w:
    push r15
    push r14
    push r13
DT_RECORD 24
    pop r13
    pop r14
    pop r15
    ret

    .globl macbox_dt_observer
    .p2align 4
macbox_dt_observer:
    push rbx
    sub rsp, 0x20
    call macbox_dt_check
    add rsp, 0x20
    pop rbx
    mov rax, 0xBADC0FFEE0DDF00D
    mov [rsp + 0x08], rax
    mov [rsp + 0x10], rax
    mov [rsp + 0x18], rax
    mov [rsp + 0x20], rax
    lea rdx, [rsp - 0x200]
    mov ecx, 64
2:
    mov [rdx], rax
    add rdx, 8
    dec ecx
    jnz 2b
    mov rcx, rax
    mov rdx, rax
    mov r8, rax
    mov r9, rax
    mov r10, rax
    movq xmm0, rax
    punpcklqdq xmm0, xmm0
    movdqa xmm1, xmm0
    movdqa xmm2, xmm0
    movdqa xmm3, xmm0
    movdqa xmm4, xmm0
    movdqa xmm5, xmm0
    mov r11, 0x7FFFFFFFFFFFFFFF
    add r11, 1
    stc
    std
    ret
"#
    );

    unsafe extern "win64" {
        /// Loads every register from `input`, the 5th argument = `seen`,
        /// arguments 6-8 from `input.stack`, calls `target`, stores what came
        /// back in `after`.
        pub(crate) fn macbox_dt_harness(input: *const Regs, after: *mut After, target: u64, seen: *mut Seen);
        fn macbox_dt_harness_site(input: *const Regs, after: *mut After, target: u64, seen: *mut Seen);
        fn macbox_dt_probe_f();
        fn macbox_dt_probe_g();
        fn macbox_dt_probe_h();
        fn macbox_dt_probe_w();
        fn macbox_dt_site_call();
        pub(crate) fn macbox_dt_ret_a();
        fn macbox_dt_ret_b();
        fn macbox_dt_observer();
    }

    /// CF PF AF ZF SF OF.
    pub(crate) const FLAGS: u64 = 0x8D5;

    thread_local! {
        static INPUT: Cell<*const Regs> = const { Cell::new(std::ptr::null()) };
        static SEEN: Cell<u64> = const { Cell::new(0) };
        static RET: Cell<u64> = const { Cell::new(0) };
    }
    static CALLS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
    static BAD: AtomicU64 = AtomicU64::new(0);
    static FIRST: Mutex<Option<String>> = Mutex::new(None);

    fn bad(what: String) {
        BAD.fetch_add(1, Relaxed);
        let mut f = FIRST.lock().unwrap();
        if f.is_none() {
            *f = Some(what);
        }
    }

    /// Called by the clobbering observer: the context must be the input.
    #[unsafe(no_mangle)]
    extern "win64" fn macbox_dt_check(ctx: *const Ctx, cookie: u64) {
        CALLS[cookie as usize & 3].fetch_add(1, Relaxed);
        // SAFETY: the thunk's frame and the thread's current input.
        let (c, i) = unsafe { (&*ctx, &*INPUT.get()) };
        if !(ctx as usize).is_multiple_of(16) {
            bad(format!("ctx {ctx:p} not 16-aligned"));
        }
        let got = [c.rax, c.rcx, c.rdx, c.rbx, 0, c.rbp, c.rsi, c.rdi, c.r8, c.r9, c.r10, c.r11, c.r12, c.r13, c.r14, c.r15];
        for k in (0..16).filter(|&k| k != 4) {
            if got[k] != i.gpr[k] {
                bad(format!("hook {cookie}: ctx gpr {k} {:#x} != {:#x}", got[k], i.gpr[k]));
            }
        }
        if c.rflags & FLAGS != i.flags & FLAGS {
            bad(format!("hook {cookie}: ctx flags {:#x} != {:#x}", c.rflags, i.flags));
        }
        if c.xmm != i.xmm[..6] {
            bad(format!("hook {cookie}: ctx xmm differ"));
        }
        if c.ret != RET.get() {
            bad(format!("hook {cookie}: ctx ret {:#x} != {:#x}", c.ret, RET.get()));
        }
        // SAFETY: the caller's stack arguments, above the return address.
        let args = unsafe { std::slice::from_raw_parts((c.rsp() + 0x28) as *const u64, 4) };
        if args != [SEEN.get(), i.stack[0], i.stack[1], i.stack[2]] {
            bad(format!("hook {cookie}: stack arguments differ"));
        }
    }

    pub(crate) struct Rng(pub(crate) u64);
    impl Rng {
        pub(crate) fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn real(&mut self) -> u64 {
            ((self.next() % 2_000_000) as f64 / 7.0 - 100_000.0).to_bits()
        }
    }

    /// One call through the harness; checks everything that came back.
    fn one(rng: &mut Rng, which: usize) {
        let mut i = Regs::default();
        for g in i.gpr.iter_mut() {
            *g = rng.next();
        }
        for x in i.xmm.iter_mut() {
            *x = [rng.next(), rng.next()];
        }
        i.xmm[0][0] = rng.real();
        i.xmm[2][0] = rng.real();
        i.flags = (rng.next() & FLAGS) | 2;
        i.stack = [rng.next(), rng.next(), rng.next()];
        let (mut a, mut s) = (After::default(), Seen::default());
        INPUT.set(&raw const i);
        SEEN.set((&raw mut s) as u64);
        let (target, ret) = match which {
            0 => (addr(macbox_dt_probe_f), addr(macbox_dt_ret_a)),
            1 => (addr(macbox_dt_probe_g), addr(macbox_dt_ret_a)),
            2 => (addr(macbox_dt_probe_h), addr(macbox_dt_ret_b)),
            _ => (addr(macbox_dt_probe_w), addr(macbox_dt_ret_a)),
        };
        RET.set(ret);
        // SAFETY: the harness keeps the Win64 contract to its own caller.
        unsafe {
            if which == 2 {
                macbox_dt_harness_site(&i, &mut a, 0, &mut s);
            } else {
                macbox_dt_harness(&i, &mut a, target, &mut s);
            }
        }
        let name = ["f", "g", "h(call site)", "w(unhooked)"][which];
        for k in (0..16).filter(|&k| k != 4) {
            if s.gpr[k] != i.gpr[k] {
                bad(format!("{name}: original saw gpr {k} {:#x}, input {:#x}", s.gpr[k], i.gpr[k]));
            }
        }
        // g's own prologue (`sub rsp, 0x40`) sets the flags before it records
        // them (CF = 0): its observer's context is checked against the input.
        let cf = if which == 1 { 0 } else { i.flags & 1 };
        if which != 1 && s.flags & FLAGS != i.flags & FLAGS {
            bad(format!("{name}: original saw flags {:#x}, input {:#x}", s.flags, i.flags));
        }
        if s.flags & 0x400 != 0 {
            bad(format!("{name}: DF set at the original"));
        }
        if s.xmm != i.xmm[..6] {
            bad(format!("{name}: original saw other xmm0-5"));
        }
        if s.ret != ret || a.ret != ret {
            bad(format!("{name}: return address {:#x}, harness {:#x}", s.ret, a.ret));
        }
        if s.gpr[4] != a.rsp_before - 8 || a.rsp_after != a.rsp_before {
            bad(format!("{name}: stack pointer moved"));
        }
        let seen_at = (&raw const s) as u64;
        if s.args != [seen_at, i.stack[0], i.stack[1], i.stack[2]] {
            bad(format!("{name}: original saw other stack arguments"));
        }
        let sum = [1usize, 2, 8, 9].iter().fold(i.stack[0], |t, &k| t.wrapping_add(i.gpr[k])).wrapping_add(cf);
        if a.gpr[0] != sum {
            bad(format!("{name}: result {:#x} != {sum:#x}", a.gpr[0]));
        }
        let x0 = (f64::from_bits(i.xmm[0][0]) + f64::from_bits(i.xmm[2][0])).to_bits();
        if a.xmm[0][0] != x0 {
            bad(format!("{name}: float result differs"));
        }
        for k in [3usize, 5, 6, 7, 12, 13, 14, 15] {
            if a.gpr[k] != i.gpr[k] {
                bad(format!("{name}: callee-saved gpr {k} changed"));
            }
        }
        if a.xmm[6..] != i.xmm[6..] {
            bad(format!("{name}: xmm6-15 changed"));
        }
    }

    pub(crate) fn addr(f: unsafe extern "win64" fn()) -> u64 {
        f as usize as u64
    }

    pub(crate) fn image() -> (u64, u64) {
        use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
        // SAFETY: our own module's headers.
        unsafe {
            let base = GetModuleHandleW(std::ptr::null()) as u64;
            let pe = (base + 0x3C) as *const u32;
            let size = ((base + u64::from(pe.read()) + 24 + 56) as *const u32).read();
            (base, u64::from(size))
        }
    }

    pub(crate) fn bytes(at: u64, n: usize) -> Vec<u8> {
        // SAFETY: our own code.
        unsafe { std::slice::from_raw_parts(at as *const u8, n).to_vec() }
    }

    #[test]
    fn detours_preserve_state_across_threads() {
        let (base, size) = image();
        let rva = |f: u64| (f - base) as u32;
        let (f, g, w, site) = (
            addr(macbox_dt_probe_f),
            addr(macbox_dt_probe_g),
            addr(macbox_dt_probe_w),
            addr(macbox_dt_site_call),
        );
        let call = bytes(site, 5);
        assert_eq!(call[0], 0xE8);
        let w_before = bytes(w, 16);
        let observer = addr(macbox_dt_observer);
        let wrong = [0x41, 0x54, 0x55, 0x53, 0x56, 0x56];
        let mut mem = ProcessMemory::default();
        let r = install(&mut mem, base, size, &[
            Hook { rva: rva(f), site: Site::Entry, original: &[0x41, 0x54, 0x41, 0x55, 0x53], observer, cookie: 0 },
            Hook { rva: rva(g), site: Site::Entry, original: &[0x57, 0x48, 0x83, 0xEC, 0x30], observer, cookie: 1 },
            Hook { rva: rva(site), site: Site::Call, original: &call, observer, cookie: 2 },
            Hook { rva: rva(w), site: Site::Entry, original: &wrong, observer, cookie: 3 },
        ]);
        assert!(r[..3].iter().all(Result::is_ok), "{r:?}");
        assert!(matches!(r[3], Err(Refusal::Bytes { .. })), "{:?}", r[3]);
        assert_eq!(mem.allocations, 1);
        assert_eq!(bytes(w, 16), w_before, "a refused hook changed its site");
        // A refused hook alone allocates nothing.
        let r = install(&mut mem, base, size, &[Hook { rva: rva(w), site: Site::Entry, original: &wrong, observer, cookie: 3 }]);
        assert!(r[0].is_err() && mem.allocations == 1 && bytes(w, 16) == w_before);
        const PER_THREAD: usize = 250_000;
        let threads: Vec<_> = (0..4u64)
            .map(|t| {
                std::thread::spawn(move || {
                    let mut rng = Rng(0x9E37_79B9_7F4A_7C15 ^ (t + 1).wrapping_mul(0x2545_F491_4F6C_DD1D));
                    for _ in 0..PER_THREAD {
                        for which in 0..4 {
                            one(&mut rng, which);
                        }
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        let calls: Vec<u64> = CALLS.iter().map(|c| c.load(Relaxed)).collect();
        println!(
            "detour wine test: observer calls f={} g={} h={} w={}, failures={}, first={:?}",
            calls[0],
            calls[1],
            calls[2],
            calls[3],
            BAD.load(Relaxed),
            FIRST.lock().unwrap()
        );
        assert_eq!(BAD.load(Relaxed), 0, "{:?}", FIRST.lock().unwrap());
        assert_eq!(calls, [4 * PER_THREAD as u64, 4 * PER_THREAD as u64, 4 * PER_THREAD as u64, 0]);
    }
}
