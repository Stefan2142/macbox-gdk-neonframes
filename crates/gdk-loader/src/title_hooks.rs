//! mac: log-only observation hooks into the title's own code,
//! `MACBOX_TITLE_HOOKS=<log file>` (off by default; off = not one byte of
//! the image changed and nothing allocated). The hooks come from a spec
//! file, `MACBOX_TITLE_HOOKS_SPEC=<file>` (kept outside the source tree:
//! it names a build's RVAs and bytes); `MACBOX_TITLE_HOOKS_SET=a,b` places
//! only the named hooks (default: every hook of the spec), so a hook that
//! crashes can be bisected from the launcher. A POSIX path (`/...`) is
//! taken as `Z:\...`.
//!
//! Data tied to a specific title build is not part of this repository.
//! The spec format is described below and in docs/title-build-data.md; an
//! example with made-up values is in examples/title-hooks.txt. Everything
//! except these measurements works without the file.
//!
//! # Spec (one hook per line; `#` starts a comment; tokens hold no spaces)
//!
//! ```text
//! hook <name> entry|call <rva> <bytes hex> [every=F/P] [when=<field>] <field>=<expr>[/fmt] ...
//! ```
//!
//! `entry`: `<bytes>` is the displaced prologue (5-32 bytes of whole,
//! position-independent instructions, see [`crate::detour`]); `call`: the
//! 5-byte `E8 rel32`. A hook whose bytes are not there is not placed (one
//! warn line naming it); the others are. `every=F/P`: per thread, the first
//! F calls and then every P-th are logged (all calls are counted).
//! `when=<field>`: the event is kept only when that field could be read and
//! is not 0 (the fields after it are not evaluated for a dropped event, so
//! a cheap filter field placed first saves the others' memory reads).
//! Fields are evaluated in order, at the hook (before the original runs);
//! a name starting with `_` is computed but not logged.
//!
//! An expression: numbers (`0x..` or decimal), registers (`rax rbx rcx rdx
//! rsi rdi rbp r8`..`r15 rflags`, `xmm0`..`xmm5` = their low quadword),
//! `rsp` (as at the callee's first instruction, for call-site hooks too:
//! `[rsp]` is the return address, the 5th argument is at `rsp+0x28`), `img`
//! (the image base), `@name` (an earlier field), memory `q[..] d[..] w[..]
//! b[..]` (8/4/2/1 bytes, zero-extended; `[..]` = `q[..]`), `( )`, `~`, and
//! by C precedence `*`, `+ -`, `<< >>`, `&`, `|` (64-bit wrapping). Formats:
//! `/x` hex (default), `/d` decimal, `/rva` `i+0x..` inside the image else
//! hex, `/hexN` the N bytes (at most 64 per event) at the address the
//! expression gives, as hex. A field that could not be read prints `?`,
//! and so does every field computed from it.
//!
//! # Log (text, one record per line)
//!
//! ```text
//! # macbox title-hooks v2 start_unix=<s.micros> base=<hex> size=<hex> cap=<bytes>
//! # spec <the spec line>                    every hook of the spec
//! # placed <name> site=<hex> thunk=<hex>    or: # refused <name> <reason>
//! E <us> <frame> <tid> <hook> n=<calls> <field>=<value> ...
//! T <tid> start=<i+0x..|0x..|?> ring=<i>    once per ring, when first seen claimed
//! S <us> events=<n> drops=<n> nothread=<n> notid=<n> resets=<n> foreign=<n>
//! # cap reached: ...                        once, if the log reached its cap
//! ```
//!
//! `E`: microseconds since the log opened (the same origin as
//! `start_unix`), the last presented frame (the "metal long frame" line's
//! `frame=`) when the hook ran, the thread id, the hook's name, the
//! number of calls of this hook on this thread so far, then the spec's
//! fields in spec order. `T`: the thread's start address
//! (`ThreadQuerySetWin32StartAddress`, asked by the writer thread; `?` if
//! the thread is gone) and its ring. `S`, every 5 s: events written;
//! `drops`: events lost to a full ring; `nothread`: calls of threads that
//! found all 32 rings taken; `notid`: calls whose thread id read as 0
//! (such a call never takes or writes a ring); `resets`: rings whose head
//! and tail were found inconsistent and reset; `foreign`: events whose
//! thread id is not their ring's owner (both should stay 0). For a hook
//! without `every=`/`when=`, calls = events + drops + nothread + notid.
//! The log stops at `MACBOX_TITLE_HOOKS_MAX_MB` (default 256): one
//! `# cap reached` line, a warning in the game log, nothing after it.
//!
//! # Cost and safety
//!
//! An observer runs on the title's thread before the original. It takes no
//! lock and allocates nothing: it counts the call, and when the event is
//! logged it evaluates the fields, writing one fixed-size record into its
//! thread's own single-producer ring (dropped and counted if full). A ring
//! belongs to the thread that claimed it, found again through a
//! thread-local, so no other thread ever writes it (not even a later
//! thread given the same id). Title memory is read only through the
//! kernel (`ReadProcessMemory` on the current process: in Wine a copy
//! under its own fault guard, no server round trip, no lock; an address
//! below 64 KiB or above the user range is refused without the call), so
//! a bad pointer gives `?`, never a fault; the thread's last-error value
//! is kept. The thread id comes from the TEB through its self pointer
//! (`gs:[0x30]`, then `+0x48`): Wine on macOS keeps only a few TEB fields
//! reachable at `gs` itself. Time is `rdtsc` (also under Rosetta), turned
//! into microseconds by the writer. A low-priority writer thread drains
//! the rings every 25 ms (2 ms after a pass that found a ring at least a
//! quarter full), at most one ring's worth per ring and pass, and writes
//! its text out every 1 MiB.
//!
//! Ring size: `MACBOX_TITLE_HOOKS_RING=<events>` per thread
//! (default 1024; rounded up to a power of two, 64..=65536). An event is
//! 232 bytes: 232 KiB a thread by default, 3.6 MiB at 16384, 14.5 MiB at
//! 65536. All 32 rings are made at install from zeroed memory that is not
//! written then, so a ring's pages become resident only as its thread's
//! events reach them (worst case 32 x the ring). The log's
//! `# rings events=<n> event_bytes=232 bytes_per_thread=<n> threads=32`
//! line says what was made. That writer, not the observer, asks
//! Wine for thread start addresses. When no hook is placed, neither the
//! rings nor the writer are made.

use crate::detour::Ctx;
use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::*};

/// Most fields per hook.
pub const FIELDS: usize = 16;
/// Most `/hexN` bytes per event.
pub const HEX: usize = 64;
/// Most hooks.
pub const HOOKS: usize = 32;
const PROG: usize = 64;
const STACK: usize = 16;

/// One step of a field's program (postfix).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Const(u64),
    /// A quadword of [`Ctx`], by index.
    Word(u8),
    Rsp,
    Img,
    Field(u8),
    /// Read 1, 2, 4 or 8 bytes at the address on the stack.
    Load(u8),
    Not,
    Add,
    Sub,
    Mul,
    And,
    Or,
    Shl,
    Shr,
}

/// How a field prints.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fmt {
    Hex,
    Dec,
    Rva,
    /// `len` bytes at the address, kept at `at` of the event's bytes.
    Bytes { len: u8, at: u8 },
}

#[derive(Clone, Debug)]
pub struct Field {
    pub name: String,
    pub prog: Vec<Op>,
    pub fmt: Fmt,
}

impl Field {
    fn hidden(&self) -> bool {
        self.name.starts_with('_')
    }
}

#[derive(Clone, Debug)]
pub struct HookSpec {
    pub name: String,
    pub site: crate::detour::Site,
    pub rva: u32,
    pub bytes: Vec<u8>,
    /// (first, period).
    pub every: Option<(u64, u64)>,
    /// Index of the `when=` field.
    pub when: Option<u8>,
    pub fields: Vec<Field>,
    /// The line as written.
    pub line: String,
}

fn word_of(name: &str) -> Option<u8> {
    use std::mem::offset_of;
    let off = match name {
        "rax" => offset_of!(Ctx, rax),
        "rcx" => offset_of!(Ctx, rcx),
        "rdx" => offset_of!(Ctx, rdx),
        "rbx" => offset_of!(Ctx, rbx),
        "rbp" => offset_of!(Ctx, rbp),
        "rsi" => offset_of!(Ctx, rsi),
        "rdi" => offset_of!(Ctx, rdi),
        "r8" => offset_of!(Ctx, r8),
        "r9" => offset_of!(Ctx, r9),
        "r10" => offset_of!(Ctx, r10),
        "r11" => offset_of!(Ctx, r11),
        "r12" => offset_of!(Ctx, r12),
        "r13" => offset_of!(Ctx, r13),
        "r14" => offset_of!(Ctx, r14),
        "r15" => offset_of!(Ctx, r15),
        "rflags" => offset_of!(Ctx, rflags),
        x if x.len() == 4 && x.starts_with("xmm") && (b'0'..=b'5').contains(&x.as_bytes()[3]) => {
            offset_of!(Ctx, xmm) + 16 * usize::from(x.as_bytes()[3] - b'0')
        }
        _ => return None,
    };
    Some((off / 8) as u8)
}

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    Num(u64),
    Ident(String),
    At(String),
    LoadOpen(u8),
    Sym(&'static str),
}

fn tokens(s: &str) -> Result<Vec<Tok>, String> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    let word = |i: &mut usize| {
        let st = *i;
        while *i < b.len() && (b[*i].is_ascii_alphanumeric() || b[*i] == b'_') {
            *i += 1;
        }
        s[st..*i].to_ascii_lowercase()
    };
    while i < b.len() {
        let c = b[i];
        if c.is_ascii_digit() {
            let w = word(&mut i).replace('_', "");
            let v = match w.strip_prefix("0x") {
                Some(h) => u64::from_str_radix(h, 16),
                None => w.parse(),
            };
            out.push(Tok::Num(v.map_err(|_| format!("bad number {w}"))?));
        } else if c.is_ascii_alphabetic() || c == b'_' {
            let w = word(&mut i);
            let width = match w.as_str() {
                "q" => Some(8),
                "d" => Some(4),
                "w" => Some(2),
                "b" => Some(1),
                _ => None,
            };
            match width {
                Some(n) if b.get(i) == Some(&b'[') => {
                    i += 1;
                    out.push(Tok::LoadOpen(n));
                }
                _ => out.push(Tok::Ident(w)),
            }
        } else if c == b'@' {
            i += 1;
            out.push(Tok::At(word(&mut i)));
        } else if c == b'[' {
            i += 1;
            out.push(Tok::LoadOpen(8));
        } else {
            let two = s.get(i..i + 2);
            let sym = match (two, c) {
                (Some("<<"), _) => "<<",
                (Some(">>"), _) => ">>",
                (_, b'+') => "+",
                (_, b'-') => "-",
                (_, b'*') => "*",
                (_, b'&') => "&",
                (_, b'|') => "|",
                (_, b'~') => "~",
                (_, b'(') => "(",
                (_, b')') => ")",
                (_, b']') => "]",
                _ => return Err(format!("unexpected {:?}", c as char)),
            };
            i += sym.len();
            out.push(Tok::Sym(sym));
        }
    }
    Ok(out)
}

struct Parser<'a> {
    toks: Vec<Tok>,
    at: usize,
    prog: Vec<Op>,
    fields: &'a [Field],
}

impl Parser<'_> {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.at)
    }
    fn sym(&mut self, s: &str) -> bool {
        if matches!(self.peek(), Some(Tok::Sym(x)) if *x == s) {
            self.at += 1;
            true
        } else {
            false
        }
    }
    /// Levels, loosest first: `|`, `&`, `<< >>`, `+ -`, `*`.
    fn level(&mut self, l: usize) -> Result<(), String> {
        const LEVELS: [&[(&str, Op)]; 5] = [
            &[("|", Op::Or)],
            &[("&", Op::And)],
            &[("<<", Op::Shl), (">>", Op::Shr)],
            &[("+", Op::Add), ("-", Op::Sub)],
            &[("*", Op::Mul)],
        ];
        if l == LEVELS.len() {
            return self.unary();
        }
        self.level(l + 1)?;
        'more: loop {
            for (s, op) in LEVELS[l] {
                if self.sym(s) {
                    self.level(l + 1)?;
                    self.prog.push(*op);
                    continue 'more;
                }
            }
            return Ok(());
        }
    }
    fn unary(&mut self) -> Result<(), String> {
        if self.sym("~") {
            self.unary()?;
            self.prog.push(Op::Not);
            return Ok(());
        }
        let t = self.peek().cloned().ok_or("expression ends early")?;
        self.at += 1;
        match t {
            Tok::Num(v) => self.prog.push(Op::Const(v)),
            Tok::Ident(w) => self.prog.push(match w.as_str() {
                "rsp" => Op::Rsp,
                "img" => Op::Img,
                r => Op::Word(word_of(r).ok_or_else(|| format!("unknown name {r}"))?),
            }),
            Tok::At(f) => {
                let i = self.fields.iter().position(|x| x.name == f).ok_or_else(|| format!("@{f}: no earlier field"))?;
                self.prog.push(Op::Field(i as u8));
            }
            Tok::LoadOpen(n) => {
                self.level(0)?;
                if !self.sym("]") {
                    return Err("missing ]".into());
                }
                self.prog.push(Op::Load(n));
            }
            Tok::Sym("(") => {
                self.level(0)?;
                if !self.sym(")") {
                    return Err("missing )".into());
                }
            }
            Tok::Sym(s) => return Err(format!("unexpected {s}")),
        }
        Ok(())
    }
}

/// Compiles an expression; `fields` are the earlier fields of its hook.
pub fn compile(expr: &str, fields: &[Field]) -> Result<Vec<Op>, String> {
    let mut p = Parser { toks: tokens(expr)?, at: 0, prog: Vec::new(), fields };
    p.level(0)?;
    if p.at != p.toks.len() {
        return Err(format!("trailing input in {expr}"));
    }
    if p.prog.len() > PROG {
        return Err(format!("{expr}: longer than {PROG} steps"));
    }
    let mut depth = 0usize;
    for op in &p.prog {
        match op {
            Op::Const(_) | Op::Word(_) | Op::Rsp | Op::Img | Op::Field(_) => depth += 1,
            Op::Load(_) | Op::Not => {}
            _ => depth -= 1,
        }
        if depth > STACK {
            return Err(format!("{expr}: too deep"));
        }
    }
    Ok(p.prog)
}

fn parse_hex(s: &str) -> Option<Vec<u8>> {
    s.len()
        .is_multiple_of(2)
        .then(|| (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok()).collect())
        .flatten()
}

fn parse_hook(line: &str) -> Result<HookSpec, String> {
    let mut it = line.split_whitespace();
    let _hook = it.next();
    let name = it.next().ok_or("no name")?.to_string();
    if name.is_empty() || !name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_') {
        return Err(format!("bad name {name}"));
    }
    let site = match it.next() {
        Some("entry") => crate::detour::Site::Entry,
        Some("call") => crate::detour::Site::Call,
        other => return Err(format!("{name}: entry or call, not {other:?}")),
    };
    let rva = it.next().ok_or("no rva")?;
    let rva = u32::from_str_radix(rva.trim_start_matches("0x"), 16).map_err(|_| format!("{name}: bad rva {rva}"))?;
    let bytes = it.next().and_then(parse_hex).ok_or_else(|| format!("{name}: bad bytes"))?;
    let mut h = HookSpec { name, site, rva, bytes, every: None, when: None, fields: Vec::new(), line: line.trim().to_string() };
    let mut when = None;
    let mut hex_at = 0usize;
    for tok in it {
        let (key, val) = tok.split_once('=').ok_or_else(|| format!("{}: {tok}: name=expr", h.name))?;
        if key == "every" {
            let (f, p) = val.split_once('/').ok_or("every=F/P")?;
            let (f, p) = (f.parse().map_err(|_| "every=F/P")?, p.parse().map_err(|_| "every=F/P")?);
            if p == 0 {
                return Err("every: P must not be 0".into());
            }
            h.every = Some((f, p));
            continue;
        }
        if key == "when" {
            when = Some(val.to_string());
            continue;
        }
        if key.is_empty() || !key.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_') || h.fields.iter().any(|f| f.name == key) {
            return Err(format!("{}: bad or repeated field name {key}", h.name));
        }
        let (expr, fmt) = match val.rsplit_once('/') {
            Some((e, "x")) => (e, Fmt::Hex),
            Some((e, "d")) => (e, Fmt::Dec),
            Some((e, "rva")) => (e, Fmt::Rva),
            Some((e, f)) if f.starts_with("hex") => {
                let len: usize = f[3..].parse().map_err(|_| format!("{key}: /hexN"))?;
                if len == 0 || hex_at + len > HEX {
                    return Err(format!("{}: more than {HEX} /hex bytes", h.name));
                }
                let fmt = Fmt::Bytes { len: len as u8, at: hex_at as u8 };
                hex_at += len;
                (e, fmt)
            }
            Some((_, f)) => return Err(format!("{key}: unknown format /{f}")),
            None => (val, Fmt::Hex),
        };
        let prog = compile(expr, &h.fields).map_err(|e| format!("{}: {key}: {e}", h.name))?;
        if h.fields.len() == FIELDS {
            return Err(format!("{}: more than {FIELDS} fields", h.name));
        }
        h.fields.push(Field { name: key.to_string(), prog, fmt });
    }
    if let Some(w) = when {
        h.when = Some(h.fields.iter().position(|f| f.name == w).ok_or_else(|| format!("when={w}: no such field"))? as u8);
    }
    Ok(h)
}

/// Parses a spec; `set` keeps only the named hooks (all if `None`).
pub fn parse_spec(text: &str, set: Option<&str>) -> Result<Vec<HookSpec>, String> {
    let mut hooks = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.split('#').next().unwrap_or_default().trim();
        if line.is_empty() {
            continue;
        }
        if !line.starts_with("hook ") {
            return Err(format!("line {}: not a hook line", n + 1));
        }
        let h = parse_hook(line).map_err(|e| format!("line {}: {e}", n + 1))?;
        if hooks.iter().any(|x: &HookSpec| x.name == h.name) {
            return Err(format!("line {}: {} twice", n + 1, h.name));
        }
        hooks.push(h);
    }
    if let Some(set) = set {
        let names: Vec<&str> = set.split(',').map(str::trim).filter(|s| !s.is_empty()).collect();
        if let Some(bad) = names.iter().find(|n| !hooks.iter().any(|h| h.name == **n)) {
            return Err(format!("MACBOX_TITLE_HOOKS_SET: no hook {bad} in the spec"));
        }
        hooks.retain(|h| names.contains(&h.name.as_str()));
    }
    if hooks.len() > HOOKS {
        return Err(format!("more than {HOOKS} hooks"));
    }
    Ok(hooks)
}

/// What a field program reads.
pub trait Machine {
    /// A quadword of [`Ctx`].
    fn word(&self, i: u8) -> u64;
    fn rsp(&self) -> u64;
    /// False if not readable; never faults.
    fn read(&self, addr: u64, out: &mut [u8]) -> bool;
}

/// Lowest and highest address a read is tried at.
const READ_MIN: u64 = 0x1_0000;
const READ_MAX: u64 = 0x7FFF_FFFF_FFFF;

/// Runs a field program; `vals`/`valid`: the earlier fields.
pub fn eval(prog: &[Op], m: &impl Machine, img: u64, vals: &[u64], valid: u32) -> Option<u64> {
    let mut st = [0u64; STACK];
    let mut sp = 0usize;
    for op in prog {
        let v = match *op {
            Op::Const(v) => v,
            Op::Word(i) => m.word(i),
            Op::Rsp => m.rsp(),
            Op::Img => img,
            Op::Field(i) => {
                if valid & (1 << i) == 0 {
                    return None;
                }
                *vals.get(usize::from(i))?
            }
            Op::Load(n) => {
                let a = *st.get(sp.checked_sub(1)?)?;
                if !(READ_MIN..=READ_MAX).contains(&a) {
                    return None;
                }
                let mut b = [0u8; 8];
                if !m.read(a, b.get_mut(..usize::from(n))?) {
                    return None;
                }
                sp -= 1;
                u64::from_le_bytes(b)
            }
            Op::Not => {
                let a = *st.get(sp.checked_sub(1)?)?;
                sp -= 1;
                !a
            }
            bin => {
                let b = *st.get(sp.checked_sub(1)?)?;
                let a = *st.get(sp.checked_sub(2)?)?;
                sp -= 2;
                match bin {
                    Op::Add => a.wrapping_add(b),
                    Op::Sub => a.wrapping_sub(b),
                    Op::Mul => a.wrapping_mul(b),
                    Op::And => a & b,
                    Op::Or => a | b,
                    Op::Shl => a.checked_shl(b.min(64) as u32).unwrap_or(0),
                    _ => a.checked_shr(b.min(64) as u32).unwrap_or(0),
                }
            }
        };
        *st.get_mut(sp)? = v;
        sp += 1;
    }
    (sp == 1).then_some(st[0])
}

/// One logged call: fixed size, written by the observer.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Event {
    pub tsc: u64,
    pub frame: u64,
    pub n: u64,
    pub hook: u32,
    pub tid: u32,
    /// Bit i: field i read.
    pub valid: u32,
    pad: u32,
    pub vals: [u64; FIELDS],
    pub hex: [u8; HEX],
}

impl Event {
    pub const ZERO: Event = Event { tsc: 0, frame: 0, n: 0, hook: 0, tid: 0, valid: 0, pad: 0, vals: [0; FIELDS], hex: [0; HEX] };
}

/// Evaluates `h`'s fields into `ev`; false if `when=` says no.
pub fn fill(h: &HookSpec, m: &impl Machine, img: u64, ev: &mut Event) -> bool {
    ev.valid = 0;
    for (i, f) in h.fields.iter().enumerate() {
        // mac: past the `when=` field, a no stops the evaluation
        // (the event is dropped anyway): a filter field first keeps the
        // memory reads of the others off the calls it drops.
        if let Some(w) = h.when
            && i == usize::from(w) + 1
            && !(ev.valid & (1 << w) != 0 && ev.vals[usize::from(w)] != 0)
        {
            return false;
        }
        let Some(v) = eval(&f.prog, m, img, &ev.vals, ev.valid) else { continue };
        if let Fmt::Bytes { len, at } = f.fmt {
            let Some(out) = ev.hex.get_mut(usize::from(at)..usize::from(at) + usize::from(len)) else { continue };
            if !(READ_MIN..=READ_MAX).contains(&v) || !m.read(v, out) {
                continue;
            }
        }
        if let Some(slot) = ev.vals.get_mut(i) {
            *slot = v;
            ev.valid |= 1 << i;
        }
    }
    match h.when {
        Some(w) => ev.valid & (1 << w) != 0 && ev.vals[usize::from(w)] != 0,
        None => true,
    }
}

/// Appends `E`'s text after the time, frame and thread.
pub fn format_fields(h: &HookSpec, ev: &Event, base: u64, size: u64, out: &mut String) {
    use std::fmt::Write;
    let _ = write!(out, " {} n={}", h.name, ev.n);
    for (i, f) in h.fields.iter().enumerate() {
        if f.hidden() {
            continue;
        }
        let _ = write!(out, " {}=", f.name);
        if ev.valid & (1 << i) == 0 {
            out.push('?');
            continue;
        }
        let v = ev.vals[i];
        let _ = match f.fmt {
            Fmt::Hex => write!(out, "{v:#x}"),
            Fmt::Dec => write!(out, "{v}"),
            Fmt::Rva if v.wrapping_sub(base) < size => write!(out, "i+{:#x}", v - base),
            Fmt::Rva => write!(out, "{v:#x}"),
            Fmt::Bytes { len, at } => {
                for b in &ev.hex[usize::from(at)..usize::from(at) + usize::from(len)] {
                    let _ = write!(out, "{b:02x}");
                }
                Ok(())
            }
        };
    }
}

/// Threads with their own ring; calls of later threads are only counted
/// (`nothread`).
pub const THREADS: usize = 32;
/// Events per ring by default (a power of two). A ring's size is also the
/// most the writer takes from it per pass.
pub const RING: usize = 1024;
/// mac: the bounds of `MACBOX_TITLE_HOOKS_RING` ([`ring_events`]):
/// 64 events, and 65,536 (14.5 MiB of events per thread).
pub const RING_MIN: usize = 64;
pub const RING_MAX: usize = 1 << 16;
/// mac: the writer's pause between passes, and the shorter one
/// after a pass that found a ring at least a quarter full.
const PASS_MS: u64 = 25;
const BUSY_PASS_MS: u64 = 2;

/// mac: events per ring for `MACBOX_TITLE_HOOKS_RING`'s value:
/// rounded up to a power of two, clamped to [`RING_MIN`]..=[`RING_MAX`];
/// [`RING`] when unset, empty or not a number.
pub fn ring_events(v: Option<&str>) -> usize {
    match v.map(str::trim).filter(|v| !v.is_empty()).and_then(|v| v.parse::<u64>().ok()) {
        Some(n) => (n.min(RING_MAX as u64) as usize).next_power_of_two().clamp(RING_MIN, RING_MAX),
        None => RING,
    }
}

/// mac: the memory of one ring's events (one per thread that runs
/// a hook; [`THREADS`] rings are made, their pages touched as they fill).
pub fn ring_bytes(events: usize) -> usize {
    events * size_of::<Event>()
}

/// mac: the writer's pause after a pass whose largest drain was
/// `most` events of rings of `events`.
pub fn pass_pause_ms(most: u64, events: usize) -> u64 {
    if most * 4 >= events as u64 { BUSY_PASS_MS } else { PASS_MS }
}
/// A thread's cached ring ([`Rings::ring_of`]): not looked up yet.
const MINE_UNSET: u32 = 0;
/// Every ring was taken when the thread first looked.
const MINE_NONE: u32 = u32::MAX;

/// One thread's single-producer ring. Only the thread that claimed it
/// writes `head`, `calls` and the slots; only the writer writes `tail`.
/// `owner` (the claimer's thread id, never 0) is set once and never
/// changes.
#[cfg_attr(not(windows), allow(dead_code))]
pub struct Ring {
    /// Its events (a power of two).
    cap: u64,
    owner: AtomicU32,
    head: AtomicU64,
    tail: AtomicU64,
    drops: AtomicU64,
    calls: [AtomicU64; HOOKS],
    ev: Box<[UnsafeCell<Event>]>,
}

// SAFETY: one producer (the claiming thread, see `Rings::ring_of`) and one
// consumer (the writer) per ring; a slot is read only between tail and
// head, which the producer publishes with Release after writing it, and
// written only outside them.
unsafe impl Sync for Ring {}

#[cfg_attr(not(windows), allow(dead_code))]
impl Ring {
    /// A ring of `events` (a power of two; see [`ring_events`]). Its
    /// events are zeroed memory, made without writing them (fresh pages:
    /// resident only once the producer reaches them).
    fn new(events: usize) -> Ring {
        let events = events.next_power_of_two().max(1);
        let layout = std::alloc::Layout::array::<UnsafeCell<Event>>(events).expect("ring size");
        // SAFETY: `layout` is not zero-sized (`Event` is not, and `events` >= 1).
        let at = unsafe { std::alloc::alloc_zeroed(layout) }.cast::<UnsafeCell<Event>>();
        if at.is_null() {
            std::alloc::handle_alloc_error(layout);
        }
        Ring {
            cap: events as u64,
            owner: AtomicU32::new(0),
            head: AtomicU64::new(0),
            tail: AtomicU64::new(0),
            drops: AtomicU64::new(0),
            calls: std::array::from_fn(|_| AtomicU64::new(0)),
            // SAFETY: `at` is a fresh global allocation of `layout`, as a
            // boxed slice of `events` elements expects; `Event` is plain
            // integers (`Event::ZERO` is all zero bits), and `UnsafeCell`
            // adds nothing to its layout.
            ev: unsafe { Box::from_raw(std::ptr::slice_from_raw_parts_mut(at, events)) },
        }
    }

    /// Its size in events.
    pub fn events(&self) -> usize {
        self.cap as usize
    }

    /// The thread id that claimed the ring (0: free).
    pub fn owner(&self) -> u32 {
        self.owner.load(Acquire)
    }

    /// Events lost to a full ring.
    pub fn drops(&self) -> u64 {
        self.drops.load(Relaxed)
    }

    /// Calls of `hook` on the owning thread so far.
    pub fn calls(&self, hook: usize) -> u64 {
        self.calls.get(hook).map_or(0, |c| c.load(Relaxed))
    }

    /// Producer (the owner only): counts a call of `hook`; its number.
    fn count(&self, hook: usize) -> Option<u64> {
        let c = self.calls.get(hook)?;
        let n = c.load(Relaxed) + 1;
        c.store(n, Relaxed);
        Some(n)
    }

    /// Producer (the owner only): one event, filled by `fill` (false: not
    /// kept); dropped and counted when the ring is full, or when head and
    /// tail are inconsistent (the writer then resets the ring).
    fn produce(&self, fill: impl FnOnce(&mut Event) -> bool) {
        let head = self.head.load(Relaxed);
        let tail = self.tail.load(Acquire);
        if tail > head || head - tail >= self.cap {
            self.drops.fetch_add(1, Relaxed);
            return;
        }
        let Some(cell) = self.ev.get((head & (self.cap - 1)) as usize) else { return };
        // SAFETY: the slot at `head` is outside [tail, head): the writer
        // does not read it until the Release store below.
        if fill(unsafe { &mut *cell.get() }) {
            self.head.store(head + 1, Release);
        }
    }

    /// Writer: hands at most a ring's worth of published events to `each`, oldest
    /// first, then frees their slots; `Err(lost)` without reading any when
    /// head and tail are inconsistent (head below tail, or more than a
    /// ring apart): the ring is reset (tail moved to head).
    fn drain(&self, mut each: impl FnMut(&Event)) -> Result<u64, u64> {
        let head = self.head.load(Acquire);
        let tail = self.tail.load(Relaxed);
        if head < tail || head - tail > self.cap {
            self.tail.store(head, Release);
            return Err(head.abs_diff(tail));
        }
        let end = head.min(tail + self.cap);
        let mut at = tail;
        while at < end {
            let Some(cell) = self.ev.get((at & (self.cap - 1)) as usize) else { break };
            // SAFETY: published by the producer (the Acquire load of head).
            let ev = unsafe { *cell.get() };
            at += 1;
            each(&ev);
        }
        self.tail.store(at, Release);
        Ok(at - tail)
    }
}

/// The rings and the counts of calls that found none.
pub struct Rings {
    rings: Box<[Ring]>,
    nothread: AtomicU64,
    notid: AtomicU64,
}

impl Rings {
    /// `n` rings of `events` each.
    pub fn new(n: usize, events: usize) -> Rings {
        Rings { rings: (0..n).map(|_| Ring::new(events)).collect(), nothread: AtomicU64::new(0), notid: AtomicU64::new(0) }
    }

    pub fn iter(&self) -> impl Iterator<Item = &Ring> {
        self.rings.iter()
    }

    /// Calls of threads that found every ring taken.
    pub fn nothread(&self) -> u64 {
        self.nothread.load(Relaxed)
    }

    /// Calls on which the thread id read as 0.
    pub fn notid(&self) -> u64 {
        self.notid.load(Relaxed)
    }

    /// Events lost to full rings.
    pub fn drops(&self) -> u64 {
        self.rings.iter().map(Ring::drops).sum()
    }

    /// The calling thread's ring. `tid`: its id; `mine`: its own cached
    /// ring (a thread-local, so a later thread that is given a dead
    /// thread's id claims a ring of its own). A thread id of 0 never claims
    /// or writes a ring: counted in `notid`. A thread that finds every ring
    /// taken is counted in `nothread`, now and on every later call.
    pub fn ring_of(&self, tid: u32, mine: &std::cell::Cell<u32>) -> Option<&Ring> {
        if tid == 0 {
            self.notid.fetch_add(1, Relaxed);
            return None;
        }
        match mine.get() {
            MINE_UNSET => {}
            MINE_NONE => {
                self.nothread.fetch_add(1, Relaxed);
                return None;
            }
            i => return self.rings.get(i as usize - 1),
        }
        for (i, r) in self.rings.iter().enumerate() {
            if r.owner.load(Relaxed) == 0 && r.owner.compare_exchange(0, tid, AcqRel, Relaxed).is_ok() {
                mine.set(i as u32 + 1);
                return Some(r);
            }
        }
        mine.set(MINE_NONE);
        self.nothread.fetch_add(1, Relaxed);
        None
    }
}

/// The log file with a size cap: a write that would pass it is not made,
/// one line says so (in the log, and a warning in the game log), and
/// nothing more is written.
pub struct Sink<W> {
    w: W,
    written: u64,
    cap: u64,
    open: bool,
}

impl<W: std::io::Write> Sink<W> {
    /// `written`: bytes already in the file.
    pub fn new(w: W, written: u64, cap: u64) -> Self {
        Sink { w, written, cap, open: true }
    }

    pub fn written(&self) -> u64 {
        self.written
    }

    /// Writes `text` whole; false once nothing more will be written (the
    /// cap reached, or a write failed).
    pub fn put(&mut self, text: &str) -> bool {
        if !self.open {
            return false;
        }
        if text.is_empty() {
            return true;
        }
        let len = text.len() as u64;
        if self.written + len > self.cap {
            self.open = false;
            let note = format!(
                "# cap reached: {} bytes written, {len} more would pass the cap of {} bytes (MACBOX_TITLE_HOOKS_MAX_MB); nothing more is written\n",
                self.written, self.cap
            );
            let _ = self.w.write_all(note.as_bytes());
            let _ = self.w.flush();
            tracing::warn!(written = self.written, cap = self.cap, "MACBOX_TITLE_HOOKS: the log reached its cap; nothing more is written");
            return false;
        }
        match self.w.write_all(text.as_bytes()) {
            Ok(()) => {
                self.written += len;
                true
            }
            Err(e) => {
                self.open = false;
                tracing::warn!(error = %e, "MACBOX_TITLE_HOOKS: the log could not be written; nothing more is written");
                false
            }
        }
    }
}

#[cfg(windows)]
pub use run::install_from_env;

#[cfg(windows)]
mod run {
    use super::*;
    use crate::detour::{self, Hook, ProcessMemory};
    use std::cell::Cell;
    use std::fmt::Write as _;
    use std::sync::OnceLock;
    use std::sync::atomic::AtomicBool;

    /// The writer's text is written out once it holds this much.
    const TEXT_FLUSH: usize = 1 << 20;
    /// Default log cap, MiB (`MACBOX_TITLE_HOOKS_MAX_MB`).
    const CAP_MB: u64 = 256;

    pub(crate) struct Rt {
        pub(crate) base: u64,
        pub(crate) size: u64,
        pub(crate) hooks: Vec<HookSpec>,
        pub(crate) rings: Rings,
        frame: fn() -> u64,
        tsc0: u64,
    }

    pub(crate) static RT: OnceLock<Rt> = OnceLock::new();
    static INSTALLED: AtomicBool = AtomicBool::new(false);
    /// Tests: the writer holds still while set (and says so in `PAUSED`);
    /// `STOP`: it drains once more, writes an `S` line and ends (`DONE`).
    pub(crate) static PAUSE: AtomicBool = AtomicBool::new(false);
    pub(crate) static PAUSED: AtomicBool = AtomicBool::new(false);
    pub(crate) static STOP: AtomicBool = AtomicBool::new(false);
    pub(crate) static DONE: AtomicBool = AtomicBool::new(false);

    thread_local! {
        /// This thread's ring (see `Rings::ring_of`). Const and without a
        /// destructor: a plain TLS slot, nothing allocated or registered.
        static MINE: Cell<u32> = const { Cell::new(MINE_UNSET) };
    }

    #[inline]
    fn tsc() -> u64 {
        // SAFETY: rdtsc has no preconditions.
        unsafe { std::arch::x86_64::_rdtsc() }
    }

    /// TEB.ClientId.UniqueThread through the TEB's self pointer. Not
    /// `gs:[0x48]`: Wine on macOS keeps only TEB offsets 0x30 (Self), 0x58
    /// and 0x60 reachable at `gs` (dlls/ntdll/unix/signal_x86_64.c), and
    /// reads `gs:[0x30]` first itself. 0 if there is no TEB.
    #[inline]
    pub(crate) fn thread_id() -> u32 {
        let teb: usize;
        // SAFETY: gs:[0x30] is the TEB's self pointer on Windows and Wine.
        unsafe { std::arch::asm!("mov {}, gs:[0x30]", out(reg) teb, options(nostack, readonly, preserves_flags, pure)) };
        if teb == 0 {
            return 0;
        }
        // SAFETY: the current thread's TEB; ClientId.UniqueThread at 0x48.
        unsafe { ((teb + 0x48) as *const u32).read_volatile() }
    }

    struct At(*const Ctx);

    impl Machine for At {
        fn word(&self, i: u8) -> u64 {
            if usize::from(i) >= size_of::<Ctx>() / 8 {
                return 0;
            }
            // SAFETY: inside the thunk's frame, which lives for this call.
            unsafe { self.0.cast::<u64>().add(usize::from(i)).read() }
        }
        fn rsp(&self) -> u64 {
            // SAFETY: as above.
            unsafe { (*self.0).rsp() }
        }
        fn read(&self, addr: u64, out: &mut [u8]) -> bool {
            use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
            let mut done = 0;
            // SAFETY: the kernel checks the source and copies under its own
            // guard; `out` is ours. -1: the current process.
            unsafe { ReadProcessMemory(-1isize as _, addr as *const _, out.as_mut_ptr().cast(), out.len(), &mut done) != 0 }
        }
    }

    /// Every hook's observer (see the module text).
    extern "win64" fn observe(ctx: *const Ctx, cookie: u64) {
        use windows_sys::Win32::Foundation::{GetLastError, SetLastError};
        let Some(rt) = RT.get() else { return };
        let Some(h) = rt.hooks.get(cookie as usize) else { return };
        let at = tsc();
        let tid = thread_id();
        let Ok(Some(ring)) = MINE.try_with(|m| rt.rings.ring_of(tid, m)) else { return };
        let Some(n) = ring.count(cookie as usize) else { return };
        if let Some((first, period)) = h.every
            && n > first
            && n % period != 0
        {
            return;
        }
        // A failed read sets the thread's last error: the title's is kept.
        // SAFETY: this thread's own last-error value.
        let err = unsafe { GetLastError() };
        ring.produce(|ev| {
            ev.tsc = at;
            ev.frame = (rt.frame)();
            ev.n = n;
            ev.hook = cookie as u32;
            ev.tid = tid;
            fill(h, &At(ctx), rt.base, ev)
        });
        // SAFETY: as above.
        unsafe { SetLastError(err) };
    }

    fn start_of(tid: u32) -> Option<u64> {
        use windows_sys::Wdk::System::Threading::NtQueryInformationThread;
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{OpenThread, THREAD_QUERY_INFORMATION};
        // SAFETY: plain queries on a handle we open and close.
        unsafe {
            let h = OpenThread(THREAD_QUERY_INFORMATION, 0, tid);
            if h.is_null() {
                return None;
            }
            let mut start = 0u64;
            let st = NtQueryInformationThread(h, 9, (&raw mut start).cast(), 8, std::ptr::null_mut());
            CloseHandle(h);
            (st >= 0).then_some(start)
        }
    }

    fn writer(rt: &'static Rt, mut sink: Sink<std::fs::File>, t0: std::time::Instant) {
        // SAFETY: lowers this thread's own priority.
        unsafe {
            use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_LOWEST};
            SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_LOWEST);
        }
        let mut told = [false; THREADS];
        let mut text = String::with_capacity(TEXT_FLUSH + (64 << 10));
        let (mut events, mut resets, mut foreign, mut last_s) = (0u64, 0u64, 0u64, 0u64);
        let mut npt = 1.0f64;
        let mut open = true;
        // mac: the next pause; shorter while a ring fills fast.
        let mut pause_ms = PASS_MS;
        let events_per_ring = rt.rings.iter().next().map_or(RING, Ring::events);
        while open {
            std::thread::sleep(std::time::Duration::from_millis(pause_ms));
            if PAUSE.load(Acquire) {
                PAUSED.store(true, Release);
                continue;
            }
            PAUSED.store(false, Release);
            let stop = STOP.load(Acquire);
            let (dn, dt) = (t0.elapsed().as_nanos() as f64, tsc().wrapping_sub(rt.tsc0));
            if dn > 1e6 && dt > 0 {
                npt = dn / dt as f64;
            }
            let us = |t: u64| (t.wrapping_sub(rt.tsc0) as f64 * npt / 1000.0) as u64;
            text.clear();
            let mut most = 0u64;
            for (i, r) in rt.rings.iter().enumerate() {
                let owner = r.owner();
                if owner == 0 {
                    continue;
                }
                if let Some(t) = told.get_mut(i)
                    && !*t
                {
                    *t = true;
                    let _ = match start_of(owner) {
                        Some(s) if s.wrapping_sub(rt.base) < rt.size => writeln!(text, "T {owner} start=i+{:#x} ring={i}", s - rt.base),
                        Some(s) => writeln!(text, "T {owner} start={s:#x} ring={i}"),
                        None => writeln!(text, "T {owner} start=? ring={i}"),
                    };
                }
                // At most a ring's worth per ring and pass; the text is
                // written out whenever it reaches TEXT_FLUSH.
                let res = r.drain(|ev| {
                    let h = rt.hooks.get(ev.hook as usize);
                    if ev.tid != owner || h.is_none() {
                        foreign += 1;
                    }
                    let Some(h) = h.filter(|_| open) else { return };
                    let _ = write!(text, "E {} {} {}", us(ev.tsc), ev.frame, ev.tid);
                    format_fields(h, ev, rt.base, rt.size, &mut text);
                    text.push('\n');
                    events += 1;
                    if text.len() >= TEXT_FLUSH {
                        open = sink.put(&text);
                        text.clear();
                    }
                });
                match res {
                    Ok(n) => most = most.max(n),
                    Err(lost) => {
                        resets += 1;
                        let _ = writeln!(text, "# ring {i} (thread {owner}) reset: head and tail {lost} apart");
                    }
                }
            }
            pause_ms = pass_pause_ms(most, events_per_ring);
            let now = t0.elapsed().as_micros() as u64;
            if stop || now >= last_s + 5_000_000 {
                last_s = now;
                let _ = writeln!(
                    text,
                    "S {now} events={events} drops={} nothread={} notid={} resets={resets} foreign={foreign}",
                    rt.rings.drops(),
                    rt.rings.nothread(),
                    rt.rings.notid()
                );
            }
            open = open && sink.put(&text);
            if stop {
                break;
            }
        }
        DONE.store(true, Release);
    }

    /// Places the hooks if `MACBOX_TITLE_HOOKS` names a log file; the line
    /// for the run's report. Before any title thread runs. `frame`: the
    /// last presented frame.
    pub fn install_from_env(base: u64, size: u64, frame: fn() -> u64) -> Option<String> {
        let path = std::env::var("MACBOX_TITLE_HOOKS").ok().filter(|v| !v.is_empty() && v != "0")?;
        let winpath = |p: String| if p.starts_with('/') { format!("Z:{}", p.replace('/', "\\")) } else { p };
        let path = winpath(path);
        let Some(spec_path) = std::env::var("MACBOX_TITLE_HOOKS_SPEC").ok().filter(|v| !v.is_empty()).map(winpath) else {
            tracing::warn!("MACBOX_TITLE_HOOKS is set but MACBOX_TITLE_HOOKS_SPEC is not; no hooks");
            return Some("off: MACBOX_TITLE_HOOKS_SPEC not set".into());
        };
        let set = std::env::var("MACBOX_TITLE_HOOKS_SET").ok().filter(|v| !v.is_empty());
        let cap_mb = std::env::var("MACBOX_TITLE_HOOKS_MAX_MB").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(CAP_MB);
        let ring = ring_events(std::env::var("MACBOX_TITLE_HOOKS_RING").ok().as_deref());
        let spec = match std::fs::read_to_string(&spec_path) {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!(error = %e, "MACBOX_TITLE_HOOKS_SPEC: no hooks");
                return Some(format!("off: {spec_path}: {e}"));
            }
        };
        Some(install(base, size, frame, &spec, set.as_deref(), &path, cap_mb.saturating_mul(1 << 20), ring))
    }

    /// Parses `spec` (only the hooks of `set`), places its hooks on
    /// `[base, base + size)`, and when at least one is placed, starts the
    /// rings (`ring` events each, [`ring_events`]) and the writer to `path`
    /// (at most `cap` bytes). When none is, the log gets its header and the
    /// refusals, and nothing else is made.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn install(base: u64, size: u64, frame: fn() -> u64, spec: &str, set: Option<&str>, path: &str, cap: u64, ring: usize) -> String {
        let hooks = match parse_spec(spec, set) {
            Ok(h) => h,
            Err(e) => {
                tracing::warn!(error = %e, "MACBOX_TITLE_HOOKS_SPEC: no hooks");
                return format!("off: {e}");
            }
        };
        if INSTALLED.swap(true, AcqRel) {
            return "off: already installed".into();
        }
        let file = match std::fs::OpenOptions::new().create(true).append(true).open(path) {
            Ok(f) => f,
            Err(e) => {
                tracing::warn!(path, error = %e, "MACBOX_TITLE_HOOKS: cannot open the log; no hooks");
                return format!("off: cannot open {path}");
            }
        };
        let had = file.metadata().map(|m| m.len()).unwrap_or(0);
        let mut sink = Sink::new(file, had, cap);
        let t0 = std::time::Instant::now();
        let tsc0 = tsc();
        let unix = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        let mut head = format!(
            "# macbox title-hooks v2 start_unix={}.{:06} base={base:#x} size={size:#x} cap={cap}\n",
            unix.as_secs(),
            unix.subsec_micros()
        );
        for h in &hooks {
            head += &format!("# spec {}\n", h.line);
        }
        // Placed before the runtime exists: an observer that runs before
        // RT is set returns at once (no title thread runs yet anyway).
        let observer = observe as extern "win64" fn(*const Ctx, u64) as usize as u64;
        let list: Vec<Hook<'_>> = hooks
            .iter()
            .enumerate()
            .map(|(i, h)| Hook { rva: h.rva, site: h.site, original: &h.bytes, observer, cookie: i as u64 })
            .collect();
        let placed = detour::install(&mut ProcessMemory::default(), base, size, &list);
        drop(list);
        let (mut ok, mut names) = (0, Vec::new());
        for (h, p) in hooks.iter().zip(&placed) {
            match p {
                Ok(p) => {
                    ok += 1;
                    names.push(h.name.clone());
                    head += &format!("# placed {} site={:#x} thunk={:#x}\n", h.name, p.site, p.thunk);
                }
                Err(e) => {
                    tracing::warn!(hook = %h.name, rva = format_args!("{:#x}", h.rva), reason = %e, "MACBOX_TITLE_HOOKS: hook not placed");
                    head += &format!("# refused {} {e}\n", h.name);
                }
            }
        }
        let total = hooks.len();
        if ok == 0 {
            head += "# no hook placed: no buffers, no writer\n";
            sink.put(&head);
            return format!("0 of {total} placed -> {path} (no buffers, no writer)");
        }
        let per_thread = ring_bytes(ring);
        head += &format!(
            "# rings events={ring} event_bytes={} bytes_per_thread={per_thread} threads={THREADS} (MACBOX_TITLE_HOOKS_RING)\n",
            size_of::<Event>()
        );
        sink.put(&head);
        let rt = Rt { base, size, hooks, rings: Rings::new(THREADS, ring), frame, tsc0 };
        if RT.set(rt).is_err() {
            return "off: already installed".into();
        }
        let Some(rt) = RT.get() else { return "off".into() };
        if let Err(e) = std::thread::Builder::new().name("macbox title hooks".into()).spawn(move || writer(rt, sink, t0)) {
            tracing::warn!(error = %e, "MACBOX_TITLE_HOOKS: no writer thread; events stay in the buffers");
        }
        format!(
            "{ok} of {total} placed ({}) -> {path}, log cap {} MiB, ring {ring} events ({} KiB per hooked thread, at most {THREADS} threads)",
            names.join(","),
            cap >> 20,
            per_thread >> 10
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake {
        ctx: Ctx,
        mem: Vec<(u64, Vec<u8>)>,
    }

    impl Machine for Fake {
        fn word(&self, i: u8) -> u64 {
            // SAFETY: a plain repr(C) struct of u64s.
            unsafe { std::ptr::from_ref(&self.ctx).cast::<u64>().add(usize::from(i)).read() }
        }
        fn rsp(&self) -> u64 {
            0x7000_0000
        }
        fn read(&self, addr: u64, out: &mut [u8]) -> bool {
            for (at, b) in &self.mem {
                if addr >= *at && addr + out.len() as u64 <= *at + b.len() as u64 {
                    let o = (addr - at) as usize;
                    out.copy_from_slice(&b[o..o + out.len()]);
                    return true;
                }
            }
            false
        }
    }

    /// The fake image base.
    const IMG: u64 = 0x2_2000_0000;

    fn fake() -> Fake {
        let ctx = Ctx { rcx: 0x10_0000, rdx: 0x20_0008, rbx: 0x30_0000, rsi: 0xABCD_0E07, ..Ctx::default() };
        let mut obj = vec![0u8; 0x60];
        obj[0x1A..0x1C].copy_from_slice(&5u16.to_le_bytes());
        let mut rows = vec![0u8; 0x80];
        rows[0x5A..0x62].copy_from_slice(&0x40_0000u64.to_le_bytes());
        let mut item = vec![0u8; 0x60];
        item[0x2A..0x32].copy_from_slice(&0xDEAD_BEEFu64.to_le_bytes());
        item[0x4A..0x52].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        Fake {
            ctx,
            mem: vec![
                (0x10_0000, obj),
                (IMG + 0x2340, 0x50_0000u64.to_le_bytes().to_vec()),
                (0x50_0000, rows),
                (0x40_0000, item),
                (0x7000_0000, vec![0x11, 0, 0, 0, 1, 0, 0, 0]),
                (0x30_0000, 0xC000_0000_0010_0005u64.to_le_bytes().to_vec()),
            ],
        }
    }

    #[test]
    fn precedence_and_ops() {
        let m = fake();
        let ev = |e: &str| eval(&compile(e, &[]).unwrap(), &m, IMG, &[], 0);
        assert_eq!(ev("1+2*3"), Some(7));
        assert_eq!(ev("(1+2)*3"), Some(9));
        assert_eq!(ev("1<<4+1"), Some(32));
        assert_eq!(ev("0xff&0x0f|0x100"), Some(0x10f));
        assert_eq!(ev("~0&0xffff"), Some(0xffff));
        assert_eq!(ev("rsi&0x7ff"), Some(0x607));
        assert_eq!(ev("q[rbx]&0x0FFFFFFFFFFFFFF0"), Some(0x10_0000));
        assert_eq!(ev("q[rbx]>>61"), Some(6));
        assert_eq!(ev("rcx-1"), Some(0xF_FFFF));
        assert_eq!(ev("d[rsp]"), Some(0x11));
        assert_eq!(ev("[rsp]"), Some(0x1_0000_0011));
        assert_eq!(ev("1<<64"), Some(0));
        // Unreadable and below-64-KiB addresses: no value.
        assert_eq!(ev("q[0x10]"), None);
        assert_eq!(ev("q[0x9000_0000]"), None);
        assert_eq!(ev("q[q[0x9000_0000]]+1"), None);
    }

    #[test]
    fn bad_expressions_are_refused() {
        for e in ["", "1+", "q[rcx", "(1", "rzz", "@nope", "1 2", "rcx)", "0xZZ", "%"] {
            assert!(compile(e, &[]).is_err(), "{e}");
        }
        // 17 values pushed before any operator: deeper than the stack.
        let deep = "1+(".repeat(16) + "1" + &")".repeat(16);
        assert!(compile(&deep, &[]).is_err());
    }

    #[test]
    fn spec_fields_chain_and_print() {
        let spec = "# comment\n\
            hook alpha entry 3C4D50 5251415048ffc0 obj=rcx _row=q[img+0x2340]+18*w[rcx+0x1a] item=q[@_row] \
            f2a=q[@item+0x2a] raw=@item+0x4a/hex8 idx=w[rcx+0x1a]/d ret=q[rsp]/rva bad=q[0x9000_0000]\n\
            hook beta call 2E5F e800000000 every=3/5 when=obj obj=q[rbx]&0x0FFFFFFFFFFFFFF0 sel=rsi&0x7ff\n";
        let hooks = parse_spec(spec, None).unwrap();
        assert_eq!(hooks.len(), 2);
        assert_eq!(hooks[0].rva, 0x3C4D50);
        assert_eq!(hooks[0].bytes, [0x52, 0x51, 0x41, 0x50, 0x48, 0xff, 0xc0]);
        assert_eq!(hooks[1].every, Some((3, 5)));
        let m = fake();
        let mut ev = Event::ZERO;
        ev.n = 4;
        assert!(fill(&hooks[0], &m, IMG, &mut ev));
        let mut s = String::new();
        format_fields(&hooks[0], &ev, IMG, 0x10_0000, &mut s);
        assert_eq!(s, " alpha n=4 obj=0x100000 item=0x400000 f2a=0xdeadbeef raw=0102030405060708 idx=5 ret=0x100000011 bad=?");
        assert!(fill(&hooks[1], &m, IMG, &mut ev));
        let mut s = String::new();
        format_fields(&hooks[1], &ev, IMG, 0x10_0000, &mut s);
        assert_eq!(s, " beta n=4 obj=0x100000 sel=0x607");
        // when=: an unreadable field drops the event.
        let h = parse_spec("hook x entry 10 4154415553 j=q[0x9000_0000] when=j", None).unwrap();
        assert!(!fill(&h[0], &m, 0, &mut ev));
    }

    #[test]
    fn example_spec_parses() {
        let hooks = parse_spec(include_str!("../../../examples/title-hooks.txt"), None).unwrap();
        assert_eq!(hooks.iter().map(|h| h.name.as_str()).collect::<Vec<_>>(), ["alpha", "beta"]);
    }

    #[test]
    fn spec_errors_and_subsets() {
        let two = "hook a entry 10 4154415553 x=rcx\nhook b call 20 e800000000 y=rdx\n";
        assert_eq!(parse_spec(two, Some("b")).unwrap().iter().map(|h| h.name.as_str()).collect::<Vec<_>>(), ["b"]);
        assert!(parse_spec(two, Some("c")).is_err());
        for bad in [
            "hook a sideways 10 4154415553",
            "hook a entry zz 4154415553",
            "hook a entry 10 415",
            "hook a entry 10 4154415553 x=rcx x=rdx",
            "hook a entry 10 4154415553 x=rcx/hex65",
            "hook a entry 10 4154415553 x=rcx/hex40 y=rdx/hex40",
            "hook a entry 10 4154415553 every=1/0",
            "hook a entry 10 4154415553 when=z",
            "nothook a",
        ] {
            assert!(parse_spec(bad, None).is_err(), "{bad}");
        }
        assert!(parse_spec(&format!("{two}{two}"), None).is_err());
    }

    #[test]
    fn rings_are_claimed_once_per_thread_and_never_by_id_0() {
        use std::cell::Cell;
        let rs = Rings::new(2, RING);
        let (a, b, c, z) = (Cell::new(MINE_UNSET), Cell::new(MINE_UNSET), Cell::new(MINE_UNSET), Cell::new(MINE_UNSET));
        // Id 0: counted, no ring claimed, nothing cached.
        assert!(rs.ring_of(0, &z).is_none());
        assert_eq!((rs.notid(), z.get()), (1, MINE_UNSET));
        assert!(rs.iter().all(|r| r.owner() == 0));
        let ra = std::ptr::from_ref(rs.ring_of(7, &a).unwrap());
        assert_eq!(std::ptr::from_ref(rs.ring_of(7, &a).unwrap()), ra);
        // A later thread given the same id (a dead thread's): a ring of its own.
        let rb = std::ptr::from_ref(rs.ring_of(7, &b).unwrap());
        assert_ne!(ra, rb);
        assert_eq!(rs.iter().map(Ring::owner).collect::<Vec<_>>(), [7, 7]);
        // Every ring taken: counted now and on every later call.
        assert!(rs.ring_of(9, &c).is_none() && rs.ring_of(9, &c).is_none());
        assert_eq!(rs.nothread(), 2);
        // A thread with a ring whose id reads 0 on a call: not written.
        assert!(rs.ring_of(0, &a).is_none());
        assert_eq!(rs.notid(), 2);
    }

    #[test]
    fn a_full_ring_drops_and_counts_and_drain_takes_at_most_a_ring() {
        let r = Ring::new(RING);
        r.produce(|_| false);
        assert_eq!((r.head.load(Relaxed), r.drops()), (0, 0));
        for i in 0..RING as u64 + 10 {
            r.produce(|ev| {
                ev.n = i;
                true
            });
        }
        assert_eq!(r.drops(), 10);
        let mut seen = Vec::new();
        assert_eq!(r.drain(|e| seen.push(e.n)), Ok(RING as u64));
        assert_eq!(seen, (0..RING as u64).collect::<Vec<_>>());
        assert_eq!(r.drain(|_| panic!("nothing left")), Ok(0));
        assert_eq!(r.count(0), Some(1));
        assert_eq!(r.count(0), Some(2));
        assert_eq!(r.count(HOOKS), None);
    }

    #[test]
    fn ring_size_switch_rounds_clamps_and_defaults() {
        assert_eq!(ring_events(None), RING);
        assert_eq!(ring_events(Some("")), RING);
        assert_eq!(ring_events(Some("lots")), RING);
        assert_eq!(ring_events(Some(" 16384 ")), 16384);
        assert_eq!(ring_events(Some("10000")), 16384);
        assert_eq!(ring_events(Some("1")), RING_MIN);
        assert_eq!(ring_events(Some("0")), RING_MIN);
        assert_eq!(ring_events(Some("99999999999")), RING_MAX);
        // An event is 232 bytes: the default ring is 232 KiB a thread, the largest 14.5 MiB.
        assert_eq!(size_of::<Event>(), 232);
        assert_eq!(ring_bytes(RING), 232 << 10);
        assert_eq!(ring_bytes(RING_MAX), 232 << 16);
        // The writer comes back sooner after a pass that drained a quarter of a ring.
        assert_eq!(pass_pause_ms(0, RING), PASS_MS);
        assert_eq!(pass_pause_ms(255, RING), PASS_MS);
        assert_eq!(pass_pause_ms(256, RING), BUSY_PASS_MS);
    }

    #[test]
    fn a_larger_ring_holds_more_before_dropping() {
        let r = Ring::new(ring_events(Some("5000")));
        assert_eq!(r.events(), 8192);
        for i in 0..8192 + 3 {
            r.produce(|ev| {
                ev.n = i;
                true
            });
        }
        assert_eq!(r.drops(), 3);
        let mut seen = Vec::new();
        assert_eq!(r.drain(|e| seen.push(e.n)), Ok(8192));
        assert_eq!(seen, (0..8192).collect::<Vec<_>>());
        // Zeroed, unwritten slots read as `Event::ZERO`.
        let fresh = Ring::new(RING_MIN);
        // SAFETY: nobody else holds the ring.
        let ev = unsafe { *fresh.ev[RING_MIN - 1].get() };
        assert_eq!((ev.tsc, ev.n, ev.valid, ev.vals, ev.hex), (0, 0, 0, [0; FIELDS], [0; HEX]));
    }

    #[test]
    fn inconsistent_head_and_tail_reset_the_ring_without_spinning() {
        let r = Ring::new(RING);
        // Head below tail: the old `while tail != head` ran ~2^64 times.
        r.head.store(5, Relaxed);
        r.tail.store(1 << 40, Relaxed);
        r.produce(|_| panic!("must not write"));
        assert_eq!(r.drops(), 1);
        let mut n = 0;
        assert_eq!(r.drain(|_| n += 1), Err((1 << 40) - 5));
        assert_eq!((n, r.tail.load(Relaxed)), (0, 5));
        // More than a ring apart.
        r.head.store(5 + RING as u64 + 1, Relaxed);
        assert!(r.drain(|_| n += 1).is_err());
        assert_eq!((n, r.tail.load(Relaxed)), (0, 5 + RING as u64 + 1));
        // Back to normal.
        r.produce(|ev| {
            ev.n = 42;
            true
        });
        let mut got = Vec::new();
        assert_eq!(r.drain(|e| got.push(e.n)), Ok(1));
        assert_eq!(got, [42]);
    }

    #[test]
    fn the_log_stops_at_its_cap_and_says_so_once() {
        let mut s = Sink::new(Vec::new(), 10, 100);
        assert!(s.put(&"a".repeat(50)));
        assert!(s.put(""));
        assert!(s.put(&"b".repeat(40)));
        assert_eq!(s.written(), 100);
        assert!(!s.put("c"));
        assert!(!s.put("d"));
        let text = String::from_utf8(s.w).unwrap();
        let (body, note) = text.split_at(90);
        assert_eq!(body, "a".repeat(50) + &"b".repeat(40));
        assert!(note.starts_with("# cap reached: 100 bytes written, 1 more would pass the cap of 100 bytes"), "{note}");
        assert_eq!(note.lines().count(), 1);
        assert!(note.ends_with("nothing more is written\n"));
    }

    /// The offline dry run (`MACBOX_DRYRUN_EXE`, `MACBOX_DRYRUN_SPEC`,
    /// `MACBOX_DRYRUN_OUT`; ignored without them): the image laid out as
    /// mapped, at a fake base, the spec's hooks placed by the same
    /// installer on buffers, and a JSON description written for an
    /// offline check. Then every hook again with one byte of
    /// its signature changed: all refused, nothing written or allocated.
    #[test]
    #[ignore = "needs MACBOX_DRYRUN_EXE, MACBOX_DRYRUN_SPEC, MACBOX_DRYRUN_OUT"]
    fn dry_run_on_an_image() {
        use crate::detour::{self, Hook, tests::Buffers};
        let (Some(exe), Some(spec), Some(out)) = (
            std::env::var_os("MACBOX_DRYRUN_EXE"),
            std::env::var_os("MACBOX_DRYRUN_SPEC"),
            std::env::var_os("MACBOX_DRYRUN_OUT"),
        ) else {
            return;
        };
        let file = std::fs::read(exe).unwrap();
        let u32_at = |o: usize| u32::from_le_bytes(file[o..o + 4].try_into().unwrap()) as usize;
        let u16_at = |o: usize| u16::from_le_bytes(file[o..o + 2].try_into().unwrap()) as usize;
        let pe = u32_at(0x3C);
        let (nsec, opt) = (u16_at(pe + 6), u16_at(pe + 20));
        let size_of_image = u32_at(pe + 24 + 56);
        let headers = u32_at(pe + 24 + 60);
        let mut image = vec![0u8; size_of_image];
        image[..headers].copy_from_slice(&file[..headers]);
        for s in 0..nsec {
            let h = pe + 24 + opt + 40 * s;
            let (va, raw, ptr) = (u32_at(h + 12), u32_at(h + 16), u32_at(h + 20));
            let n = raw.min(file.len().saturating_sub(ptr)).min(size_of_image - va);
            image[va..va + n].copy_from_slice(&file[ptr..ptr + n]);
        }
        let hooks = parse_spec(&std::fs::read_to_string(spec).unwrap(), None).unwrap();
        // Not the preferred base: nothing may depend on it.
        let base = 0x7FF6_1000_0000u64;
        let original = image.clone();
        let mut m = Buffers::new(base, image);
        let observer = 0x7FFA_BBCC_0000u64;
        let list: Vec<Hook<'_>> = hooks
            .iter()
            .enumerate()
            .map(|(i, h)| Hook { rva: h.rva, site: h.site, original: &h.bytes, observer, cookie: i as u64 })
            .collect();
        let placed = detour::install(&mut m, base, size_of_image as u64, &list);
        // Every changed byte, as ranges.
        let mut diffs = Vec::<(usize, usize)>::new();
        for (i, &byte) in original.iter().enumerate() {
            if byte != m.image[i] {
                match diffs.last_mut() {
                    Some(r) if r.1 == i => r.1 = i + 1,
                    _ => diffs.push((i, i + 1)),
                }
            }
        }
        // Corrupted signatures: one byte of each changed.
        let mut c = Buffers::new(base, original.clone());
        let bad: Vec<Vec<u8>> = hooks.iter().map(|h| {
            let mut b = h.bytes.clone();
            let last = b.len() - 1;
            b[last] ^= 0x01;
            b
        }).collect();
        let bad_list: Vec<Hook<'_>> = hooks
            .iter()
            .zip(&bad)
            .enumerate()
            .map(|(i, (h, b))| Hook { rva: h.rva, site: h.site, original: b, observer, cookie: i as u64 })
            .collect();
        let refused = detour::install(&mut c, base, size_of_image as u64, &bad_list);
        let all_refused = refused.iter().all(|r| matches!(r, Err(detour::Refusal::Bytes { .. })));
        let untouched = c.image == original;
        let mut j = format!(
            "{{\"base\":{base},\"size\":{size_of_image},\"observer\":{observer},\"pool_at\":{},\"pool\":\"{}\",\"diffs\":[{}],\
             \"corrupt\":{{\"hooks\":{},\"all_refused\":{all_refused},\"image_untouched\":{untouched},\"allocations\":{}}},\"hooks\":[",
            m.pool_at,
            detour::hex(&m.pool),
            diffs.iter().map(|(a, b)| format!("[{a},{b}]")).collect::<Vec<_>>().join(","),
            hooks.len(),
            c.allocations,
        );
        for (i, (h, p)) in hooks.iter().zip(&placed).enumerate() {
            let rva = h.rva as usize;
            let ctx = detour::hex(&original[rva..(rva + 48).min(original.len())]);
            let now = detour::hex(&m.image[rva..rva + h.bytes.len()]);
            let site = match h.site {
                detour::Site::Entry => "entry",
                detour::Site::Call => "call",
            };
            let res = match p {
                Ok(p) => format!(
                    "\"placed\":true,\"site\":{},\"thunk\":{},\"trampoline\":{},\"callee\":{}",
                    p.site,
                    p.thunk,
                    p.trampoline.map_or("null".into(), |t| t.to_string()),
                    p.callee.map_or("null".into(), |t| t.to_string())
                ),
                Err(e) => format!("\"placed\":false,\"reason\":\"{e}\""),
            };
            j += &format!(
                "{}{{\"name\":\"{}\",\"kind\":\"{site}\",\"rva\":{rva},\"cookie\":{i},\"original\":\"{}\",\"now\":\"{now}\",\"context\":\"{ctx}\",{res}}}",
                if i == 0 { "" } else { "," },
                h.name,
                detour::hex(&h.bytes)
            );
        }
        j += "]}\n";
        std::fs::write(out, j).unwrap();
        assert!(placed.iter().all(Result::is_ok), "{placed:?}");
        assert!(all_refused && untouched && c.allocations == 0);
    }
}

/// The real observer and writer run for real (under Wine and Rosetta on a
/// Mac): hooks placed by `run::install` from a spec this test writes, on
/// two functions of this test executable (an entry hook and a call-site
/// hook), called through the detour test's register harness from many
/// threads; then the log, the rings and every call's results are checked.
/// `MACBOX_TH_TEST_LOG=<windows path>` keeps the log there (to read
/// it afterwards); otherwise it goes to the temp folder and is
/// removed.
#[cfg(all(test, windows))]
mod wine {
    use super::run::{self, RT};
    use super::*;
    use crate::detour::wine::{After, FLAGS, Regs, Rng, Seen, addr, bytes, image, macbox_dt_harness, macbox_dt_ret_a};
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::sync::atomic::Ordering::Relaxed;
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::{GetLastError, SetLastError};
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_NOACCESS, VirtualAlloc, VirtualFree};
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;

    std::arch::global_asm!(
        r#"
    .globl macbox_th_f
    .p2align 4
macbox_th_f:
    .byte 0x41, 0x57
    .byte 0x41, 0x56
    .byte 0x49, 0x89, 0xCE
    mov r15, [rsp + 0x40]
    mov rax, [r14]
    add rax, rdx
    xor rax, r15
    add rax, r8
    add rax, r9
    mov r10, 0x5A5A5A5A5A5A5A5A
    mov r11, r10
    pop r14
    pop r15
    ret

    .globl macbox_th_g
    .p2align 4
macbox_th_g:
    sub rsp, 0x28
    .globl macbox_th_site
macbox_th_site:
    call macbox_th_leaf
    add rsp, 0x28
    ret

    .globl macbox_th_leaf
    .p2align 4
macbox_th_leaf:
    mov rax, [rcx]
    lea rax, [rax + rax*2]
    lea rax, [rax + r8*2]
    ret
"#
    );

    unsafe extern "win64" {
        fn macbox_th_f();
        fn macbox_th_g();
        fn macbox_th_site();
    }

    /// push r15; push r14; mov r14, rcx.
    const F_PROLOGUE: [u8; 7] = [0x41, 0x57, 0x41, 0x56, 0x49, 0x89, 0xCE];
    const WORKERS: u32 = 8;
    const WORKER_CALLS: u64 = 200_000;
    const CHURNERS: u32 = 6;
    const CHURN_CALLS: u64 = 5_000;
    const OVERFLOW_CALLS: u64 = 3_000;
    const EXTRAS: u32 = 20;
    const EXTRA_CALLS: u64 = 1_000;
    const T_OVERFLOW: u32 = WORKERS + CHURNERS;
    const T_EXTRA: u32 = T_OVERFLOW + 1;
    const NT: usize = (T_EXTRA + EXTRAS) as usize;

    static NOACCESS: AtomicU64 = AtomicU64::new(0);
    static RESERVED: AtomicU64 = AtomicU64::new(0);
    static TIDS: [AtomicU32; NT] = [const { AtomicU32::new(0) }; NT];
    static RAW48: [AtomicU64; NT] = [const { AtomicU64::new(0) }; NT];
    static BAD: AtomicU64 = AtomicU64::new(0);
    static FIRST: Mutex<Option<String>> = Mutex::new(None);

    fn bad(what: String) {
        BAD.fetch_add(1, Relaxed);
        let mut f = FIRST.lock().unwrap();
        if f.is_none() {
            *f = Some(what);
        }
    }

    fn frame() -> u64 {
        7
    }

    /// Workers and churners alternate f and g; the others call f only.
    fn both(t: u32) -> bool {
        t < T_OVERFLOW
    }
    fn calls_of(t: u32) -> u64 {
        match t {
            t if t < WORKERS => WORKER_CALLS,
            t if t < T_OVERFLOW => CHURN_CALLS,
            T_OVERFLOW => OVERFLOW_CALLS,
            _ => EXTRA_CALLS,
        }
    }
    /// 0 = f, 1 = g.
    fn which(t: u32, i: u64) -> usize {
        if both(t) { (i & 1) as usize } else { 0 }
    }
    /// The call's number for its hook on its thread (`n=`).
    fn n_of(t: u32, i: u64) -> u64 {
        if both(t) { i / 2 + 1 } else { i + 1 }
    }
    /// (f calls, g calls) of thread `t`.
    fn split(t: u32) -> (u64, u64) {
        let c = calls_of(t);
        if both(t) { (c.div_ceil(2), c / 2) } else { (c, 0) }
    }
    /// g has `every=4/8`: calls that reach the ring.
    fn g_attempts(c: u64) -> u64 {
        c.min(4) + c / 8
    }

    fn mix(x: u64) -> u64 {
        let mut z = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn id(t: u32, i: u64) -> u64 {
        u64::from(t) << 32 | i
    }
    fn cell_value(t: u32, i: u64) -> u64 {
        mix(id(t, i) ^ 0xCE11)
    }
    fn seen_value(t: u32, i: u64) -> u64 {
        mix(id(t, i) ^ 0x5EE5)
    }
    fn other_value(t: u32) -> u64 {
        0xC0DE_0000_0000 | u64::from(t)
    }

    /// The registers of call `i` of thread `t` (`cell`: its rcx).
    fn regs(t: u32, i: u64, cell: u64) -> Regs {
        let mut rng = Rng(mix(id(t, i)) | 1);
        let mut r = Regs::default();
        for g in r.gpr.iter_mut() {
            *g = rng.next();
        }
        for x in r.xmm.iter_mut() {
            *x = [rng.next(), rng.next()];
        }
        r.flags = (rng.next() & FLAGS) | 2;
        r.stack = [rng.next(), rng.next(), rng.next()];
        r.gpr[1] = cell;
        r.gpr[2] = NOACCESS.load(Relaxed) + (i % 512) * 8;
        r.gpr[8] = id(t, i);
        r.gpr[9] = RESERVED.load(Relaxed) + (i % 8192) * 8;
        r
    }

    fn raw_gs48() -> u64 {
        let v: u64;
        // SAFETY: a plain read of gs:[0x48] (what the old code took for the thread id).
        unsafe { std::arch::asm!("mov {}, gs:[0x48]", out(reg) v, options(nostack, readonly, preserves_flags)) };
        v
    }

    /// Thread `t`'s calls, each checked.
    fn thread_body(t: u32) {
        // SAFETY: plain query.
        let tid = unsafe { GetCurrentThreadId() };
        TIDS[t as usize].store(tid, Relaxed);
        RAW48[t as usize].store(raw_gs48(), Relaxed);
        if run::thread_id() != tid {
            bad(format!("thread {t}: thread_id() {} != GetCurrentThreadId() {tid}", run::thread_id()));
        }
        let other = Box::new(other_value(t));
        let mut cell = Box::new([0u64, std::ptr::from_ref(&*other) as u64]);
        let ret_a = addr(macbox_dt_ret_a);
        for i in 0..calls_of(t) {
            let w = which(t, i);
            let v = cell_value(t, i);
            cell[0] = v;
            let r = regs(t, i, cell.as_ptr() as u64);
            let mut a = After::default();
            let target = if w == 0 { addr(macbox_th_f) } else { addr(macbox_th_g) };
            let le = 0x2000_0000 | (i as u32 & 0xFFFF);
            // SAFETY: the harness keeps the Win64 contract to its caller;
            // the 5th argument is a plain value nothing writes through.
            let got = unsafe {
                SetLastError(le);
                macbox_dt_harness(&r, &mut a, target, seen_value(t, i) as *mut Seen);
                GetLastError()
            };
            let want = if w == 0 {
                (v.wrapping_add(r.gpr[2]) ^ r.stack[0]).wrapping_add(r.gpr[8]).wrapping_add(r.gpr[9])
            } else {
                v.wrapping_mul(3).wrapping_add(r.gpr[8].wrapping_mul(2))
            };
            if a.gpr[0] != want {
                bad(format!("thread {t} call {i}: result {:#x} != {want:#x}", a.gpr[0]));
            }
            for k in [3usize, 5, 6, 7, 12, 13, 14, 15] {
                if a.gpr[k] != r.gpr[k] {
                    bad(format!("thread {t} call {i}: callee-saved gpr {k} changed"));
                }
            }
            if a.xmm[6..] != r.xmm[6..] {
                bad(format!("thread {t} call {i}: xmm6-15 changed"));
            }
            if a.ret != ret_a || a.rsp_after != a.rsp_before {
                bad(format!("thread {t} call {i}: return address or stack pointer"));
            }
            if got != le {
                bad(format!("thread {t} call {i}: last error {got:#x} != {le:#x}"));
            }
        }
    }

    fn spawn(t: u32) -> std::thread::JoinHandle<()> {
        std::thread::Builder::new().name(format!("th{t}")).spawn(move || thread_body(t)).unwrap()
    }

    fn wait(what: &str, flag: &std::sync::atomic::AtomicBool) {
        let t = Instant::now();
        while !flag.load(Acquire) {
            assert!(t.elapsed() < Duration::from_secs(60), "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn real_observer_and_writer_under_wine() {
        let started = Instant::now();
        // SAFETY: fresh allocations of our own.
        let (noacc, reserved) = unsafe {
            (
                VirtualAlloc(std::ptr::null(), 4096, MEM_COMMIT | MEM_RESERVE, PAGE_NOACCESS) as u64,
                VirtualAlloc(std::ptr::null(), 1 << 16, MEM_RESERVE, PAGE_NOACCESS) as u64,
            )
        };
        assert!(noacc != 0 && reserved != 0);
        NOACCESS.store(noacc, Relaxed);
        RESERVED.store(reserved, Relaxed);
        let (base, size) = image();
        let (f, site) = (addr(macbox_th_f), addr(macbox_th_site));
        assert_eq!(bytes(f, 7), F_PROLOGUE);
        let call = bytes(site, 5);
        assert_eq!(call[0], 0xE8);
        let ret_rva = addr(macbox_dt_ret_a) - base;
        let site_ret_rva = site + 5 - base;
        let spec = format!(
            "# written by the test\n\
             hook f entry {:X} {} id=r8/d v=q[rcx]/d _p=q[rcx+8] vv=q[@_p] p5=[rsp+0x28] p6=[rsp+0x30] ret=[rsp]/rva \
             bad=q[rdx] bad2=d[r9] x0=xmm0 hx=rcx/hex8 fl=rflags&0x8d5\n\
             hook g call {:X} {} every=4/8 id=r8/d v=q[rcx]/d ret=[rsp]/rva p=q[rdx]\n",
            f - base,
            crate::detour::hex(&F_PROLOGUE),
            site - base,
            crate::detour::hex(&call)
        );
        let keep = std::env::var("MACBOX_TH_TEST_LOG").ok().filter(|v| !v.is_empty());
        let path = keep.clone().unwrap_or_else(|| std::env::temp_dir().join("macbox-title-hooks-test.txt").to_string_lossy().into_owned());
        let _ = std::fs::remove_file(&path);
        let report = run::install(base, size, frame, &spec, None, &path, 1 << 30, RING);
        println!("title hooks test: install: {report}");
        assert!(report.starts_with("2 of 2 placed"), "{report}");
        assert_ne!(bytes(f, 7), F_PROLOGUE, "entry not patched");
        let rt = RT.get().unwrap();

        // 1. Eight workers, and churners that start and exit meanwhile.
        let workers: Vec<_> = (0..WORKERS).map(spawn).collect();
        let churn = std::thread::spawn(|| {
            for t in WORKERS..T_OVERFLOW {
                std::thread::sleep(Duration::from_millis(50));
                spawn(t).join().unwrap();
            }
        });
        for w in workers {
            w.join().unwrap();
        }
        churn.join().unwrap();
        let phase1 = started.elapsed();

        // 2. A full ring: the writer held still, one new thread.
        run::PAUSED.store(false, Release);
        run::PAUSE.store(true, Release);
        wait("the writer to pause", &run::PAUSED);
        let d0 = rt.rings.drops();
        spawn(T_OVERFLOW).join().unwrap();
        let overflow_drops = rt.rings.drops() - d0;
        run::PAUSE.store(false, Release);

        // 3. More threads than rings, one after another.
        let used = rt.rings.iter().filter(|r| r.owner() != 0).count();
        assert_eq!(used, T_EXTRA as usize, "one ring per thread that called so far");
        for t in T_EXTRA..T_EXTRA + EXTRAS {
            spawn(t).join().unwrap();
        }
        let free = THREADS - used;
        let ringless = EXTRAS as usize - free;

        run::STOP.store(true, Release);
        wait("the writer to finish", &run::DONE);

        // The rings: owners are the threads that called, with their calls.
        let tid = |t: u32| TIDS[t as usize].load(Relaxed);
        let with_ring: Vec<u32> = (0..T_EXTRA + free as u32).collect();
        let mut want: Vec<(u32, u64, u64)> = with_ring.iter().map(|&t| (tid(t), split(t).0, split(t).1)).collect();
        let mut have: Vec<(u32, u64, u64)> = rt.rings.iter().map(|r| (r.owner(), r.calls(0), r.calls(1))).collect();
        want.sort_unstable();
        have.sort_unstable();
        assert_eq!(have, want, "ring owners and their calls");
        let overflow_ring = rt.rings.iter().find(|r| r.owner() == tid(T_OVERFLOW) && r.calls(0) == OVERFLOW_CALLS).unwrap();

        // The log.
        let text = std::fs::read_to_string(&path).unwrap();
        let (mut events, mut placed, mut t_lines, mut last_s) = (0u64, 0, Vec::new(), None);
        let mut per_thread = vec![0u64; NT];
        let mut last_n: HashMap<(u32, usize), u64> = HashMap::new();
        let mut line_s = String::new();
        for line in text.lines() {
            if line.starts_with("# placed ") {
                placed += 1;
            } else if let Some(rest) = line.strip_prefix("T ") {
                let p: Vec<&str> = rest.split(' ').collect();
                t_lines.push((p[0].parse::<u32>().unwrap(), p[2].strip_prefix("ring=").unwrap().parse::<usize>().unwrap()));
            } else if line.starts_with("S ") {
                last_s = Some(line.to_string());
            } else if let Some(rest) = line.strip_prefix("E ") {
                events += 1;
                let mut p = rest.splitn(4, ' ');
                let (_us, fr, etid, tail) = (p.next().unwrap(), p.next().unwrap(), p.next().unwrap(), p.next().unwrap());
                let tail = format!(" {tail}");
                let Some(idf) = tail.split(' ').find_map(|kv| kv.strip_prefix("id=")) else {
                    bad(format!("no id: {line}"));
                    continue;
                };
                let idv: u64 = idf.parse().unwrap();
                let (t, i) = ((idv >> 32) as u32, idv & 0xFFFF_FFFF);
                if t as usize >= NT || i >= calls_of(t) {
                    bad(format!("bad id: {line}"));
                    continue;
                }
                per_thread[t as usize] += 1;
                if etid.parse::<u32>().ok() != Some(tid(t)) {
                    bad(format!("tid {etid} != GetCurrentThreadId() {} of thread {t}: {line}", tid(t)));
                }
                if fr != "7" {
                    bad(format!("frame: {line}"));
                }
                let w = which(t, i);
                let n = n_of(t, i);
                let prev = last_n.insert((t, w), n).unwrap_or(0);
                if n <= prev {
                    bad(format!("n not rising on thread {t}: {prev} then {n}"));
                }
                let v = cell_value(t, i);
                let r = regs(t, i, 0);
                line_s.clear();
                if w == 0 {
                    let hx: String = v.to_le_bytes().iter().map(|b| format!("{b:02x}")).collect();
                    line_s += &format!(
                        " f n={n} id={idv} v={v} vv={:#x} p5={:#x} p6={:#x} ret=i+{ret_rva:#x} bad=? bad2=? x0={:#x} hx={hx} fl={:#x}",
                        other_value(t),
                        seen_value(t, i),
                        r.stack[0],
                        r.xmm[0][0],
                        r.flags & FLAGS
                    );
                } else {
                    if !(n <= 4 || n.is_multiple_of(8)) {
                        bad(format!("g logged against every=4/8: n={n}"));
                    }
                    line_s += &format!(" g n={n} id={idv} v={v} ret=i+{site_ret_rva:#x} p=?");
                }
                if tail != line_s {
                    bad(format!("fields differ:\n  log  {tail}\n  want {line_s}"));
                }
            }
        }
        let s = last_s.expect("no S line");
        let stat = |k: &str| -> u64 {
            s.split(' ').find_map(|kv| kv.strip_prefix(k).and_then(|v| v.strip_prefix('='))).unwrap().parse().unwrap()
        };
        // Every call accounted for, exactly.
        let total_calls: u64 = (0..NT as u32).map(calls_of).sum();
        let skipped_g: u64 = with_ring.iter().map(|&t| split(t).1 - g_attempts(split(t).1)).sum();
        let accounted = events + stat("drops") + stat("nothread") + stat("notid") + skipped_g;
        let raw_same = (0..NT).filter(|&t| RAW48[t].load(Relaxed) as u32 == TIDS[t].load(Relaxed)).count();
        let mut t_tids: Vec<u32> = t_lines.iter().map(|x| x.0).collect();
        let mut t_rings: Vec<usize> = t_lines.iter().map(|x| x.1).collect();
        let mut owners: Vec<u32> = rt.rings.iter().map(Ring::owner).collect();
        t_tids.sort_unstable();
        t_rings.sort_unstable();
        owners.sort_unstable();
        println!(
            "title hooks test: {} threads, {total_calls} calls in {:.1}s (8x{WORKER_CALLS} in {:.1}s); log {} bytes, {events} E lines, \
             {} T lines; S: {s}; skipped by every= {skipped_g}; accounted {accounted}; overflow ring: {} events, {} drops \
             (phase {overflow_drops}); ringless threads {ringless}; raw gs:[0x48] equal to the thread id on {raw_same} of {NT} threads \
             (e.g. {:#x} vs {}); failures {}, first {:?}",
            NT,
            started.elapsed().as_secs_f64(),
            phase1.as_secs_f64(),
            text.len(),
            t_lines.len(),
            per_thread[T_OVERFLOW as usize],
            overflow_ring.drops(),
            RAW48[0].load(Relaxed),
            TIDS[0].load(Relaxed),
            BAD.load(Relaxed),
            FIRST.lock().unwrap()
        );
        assert_eq!(BAD.load(Relaxed), 0, "{:?}", FIRST.lock().unwrap());
        assert_eq!(placed, 2);
        assert_eq!(t_tids, owners, "T lines are the ring owners");
        assert_eq!(t_rings, (0..THREADS).collect::<Vec<_>>(), "one T line per ring");
        assert_eq!(stat("events"), events);
        assert_eq!((stat("drops"), stat("nothread"), stat("notid")), (rt.rings.drops(), rt.rings.nothread(), rt.rings.notid()));
        assert_eq!((stat("notid"), stat("resets"), stat("foreign")), (0, 0, 0));
        assert_eq!(stat("nothread"), ringless as u64 * EXTRA_CALLS);
        assert_eq!(accounted, total_calls, "events + drops + nothread + notid + skipped != calls");
        assert_eq!((per_thread[T_OVERFLOW as usize], overflow_drops), (RING as u64, OVERFLOW_CALLS - RING as u64));
        assert_eq!(overflow_ring.drops(), OVERFLOW_CALLS - RING as u64);
        for t in T_EXTRA..T_EXTRA + free as u32 {
            assert_eq!(per_thread[t as usize], EXTRA_CALLS, "thread {t}: a ring of its own, nothing dropped");
        }
        for t in T_EXTRA + free as u32..T_EXTRA + EXTRAS {
            assert_eq!(per_thread[t as usize], 0, "thread {t}: no ring");
        }
        // SAFETY: ours.
        unsafe {
            VirtualFree(noacc as *mut _, 0, MEM_RELEASE);
            VirtualFree(reserved as *mut _, 0, MEM_RELEASE);
        }
        if keep.is_none() {
            let _ = std::fs::remove_file(&path);
        }
    }
}
