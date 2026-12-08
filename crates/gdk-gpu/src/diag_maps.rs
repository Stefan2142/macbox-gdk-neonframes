//! mac: who maps and unmaps physical pages, per frame, without stacks
//! (with the stopwatch timers, `MACBOX_METAL_STATS=1`).
//!
//! XMem's `XMemMapPhysicalPages` and `XMemMapPhysicalPagesScatter` read
//! the title's return address (one load: a naked entry copies `[rsp]` into
//! the fourth argument register; gdk-hle's xmem) and count each call
//! against a table of the title's call sites (image-relative), by what it
//! did. Relaxed atomic adds only (a walk of the table; an unknown site also
//! a compare-and-swap into a 16-entry table).
//!
//! The table is read once, when the first call is counted, from the file
//! that `MACBOX_DIAG_MAP_SITES=<file>` names (a POSIX path `/...` is taken
//! as `Z:\...`). Data tied to a specific title build is not part of this
//! repository. The file format is described in docs/title-build-data.md;
//! an example with made-up values is in examples/diag-map-sites.txt.
//! Everything except these measurements works without the file: without
//! it, every call from the image counts under `other`, with its raw
//! address in `top=`.
//!
//! The long-frame line's `maps=[...]` (the frame's) and the 5-second
//! "metal diag timers" line's `maps=[...]` (the window's totals):
//!
//! ```text
//! <site>=<calls>/<pages>/<ms>(k=<fresh>/<replace>/<null>/<same>/<fail>)
//! other=…(top=i+0x<rva>:<calls>,…)   host=…   (the 3 commonest unknown call sites)
//! scat=<calls>/<entries>/<null entries>/<runs>/<most entries in one>
//! alias=<calls>/<pages>/<null>/<same>  uwd=<BUILDING.write takes>/<of them empty>  views=<views unmapped>
//! ```
//!
//! Sites: `<site>`, a call site the file names (at most [`MAX_SITES`]);
//! `other`: another site in the image; `host`: a caller outside it (our
//! own code, tests). A Scatter's entries count under the Scatter's caller.
//! Kinds: `fresh` a map where no view was, `replace` a map over a view,
//! `null` an unmap, `same` the pages already shown there (nothing done),
//! `fail`. `ms`: the calls' wall time (the `xmem.map` scopes').

use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering::Relaxed;

/// Most call sites the file may name (more are left out, with a warning).
pub const MAX_SITES: usize = 16;
/// `other` (in the image, not named) and `host` (outside it).
pub const OTHER: u8 = MAX_SITES as u8;
pub const HOST: u8 = OTHER + 1;
const NSITES: usize = MAX_SITES + 2;

/// A named call site: name, first and last call instruction (RVA).
pub type Site = (String, u32, u32);

/// The named call sites (`MACBOX_DIAG_MAP_SITES`), read once.
static SITES: std::sync::OnceLock<Vec<Site>> = std::sync::OnceLock::new();

/// The named call sites; empty without `MACBOX_DIAG_MAP_SITES`.
pub fn sites() -> &'static [Site] {
    SITES.get_or_init(load_sites)
}

fn load_sites() -> Vec<Site> {
    let Some(path) = std::env::var("MACBOX_DIAG_MAP_SITES").ok().filter(|v| !v.is_empty()) else {
        return Vec::new();
    };
    let path = crate::diag_trace::windows_path(&path);
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            let (sites, left_out) = parse_sites(&text);
            if left_out != 0 {
                tracing::warn!(path = %path, lines = left_out, "MACBOX_DIAG_MAP_SITES: lines left out (format: docs/title-build-data.md)");
            }
            tracing::info!(path = %path, sites = sites.len(), "MACBOX_DIAG_MAP_SITES: call sites read");
            sites
        }
        Err(e) => {
            tracing::warn!(path = %path, error = %e, "MACBOX_DIAG_MAP_SITES: file not read; every call site counts as other");
            Vec::new()
        }
    }
}

/// A site file's sites (at most [`MAX_SITES`]) and the number of lines left
/// out. One site per line, `<name> <first RVA> [<last RVA>]` (hex, `0x`
/// optional; the call instruction's RVA); `#` starts a comment.
pub fn parse_sites(text: &str) -> (Vec<Site>, usize) {
    let mut sites = Vec::new();
    let mut left_out = 0;
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or_default().trim();
        if line.is_empty() {
            continue;
        }
        match site_line(line) {
            Some(site) if sites.len() < MAX_SITES => sites.push(site),
            _ => left_out += 1,
        }
    }
    (sites, left_out)
}

fn site_line(line: &str) -> Option<Site> {
    let hex = |s: &str| {
        let digits = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")).unwrap_or(s);
        u32::from_str_radix(digits, 16).ok()
    };
    let mut words = line.split_whitespace();
    let name = words.next()?;
    let lo = hex(words.next()?)?;
    let hi = match words.next() {
        Some(s) => hex(s)?,
        None => lo,
    };
    let ok = words.next().is_none() && lo <= hi && !matches!(name, "other" | "host");
    ok.then(|| (name.to_owned(), lo, hi))
}
/// What a map call did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum MapKind {
    Fresh = 0,
    Replace = 1,
    Null = 2,
    Same = 3,
    Fail = 4,
}
const KINDS: usize = 5;

/// The title image (base, size) for the call sites (0 size: unknown).
static IMAGE: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Sets the title image (gdk-hle's runtime, from the loader).
pub fn set_image(base: u64, size: u64) {
    IMAGE[0].store(base, Relaxed);
    IMAGE[1].store(size, Relaxed);
}

/// mac: `ret` as an offset into the title image (`None` outside it or
/// before the image is known); always, whatever the timers.
pub fn rva_of(ret: u64) -> Option<u64> {
    let (base, size) = (IMAGE[0].load(Relaxed), IMAGE[1].load(Relaxed));
    let rva = ret.wrapping_sub(base);
    (size != 0 && ret != 0 && rva < size).then_some(rva)
}

/// The site of a call whose return address is `ret` (an E8 call: the call
/// instruction is 5 bytes before it); also notes an unknown one.
#[inline]
pub fn site_of(ret: u64) -> u8 {
    if !crate::diag_time::on() {
        return HOST;
    }
    site_in(sites(), ret)
}

/// [`site_of`] against the sites `sites`.
fn site_in(sites: &[Site], ret: u64) -> u8 {
    let (base, size) = (IMAGE[0].load(Relaxed), IMAGE[1].load(Relaxed));
    let rva = ret.wrapping_sub(base);
    if size == 0 || ret == 0 || rva >= size {
        return HOST;
    }
    let call = rva.wrapping_sub(5) as u32;
    match sites.iter().position(|&(_, lo, hi)| (lo..=hi).contains(&call)) {
        Some(i) => i as u8,
        None => {
            note_unknown(call);
            OTHER
        }
    }
}

/// Counter layout.
const C_SITE: usize = 0; // per site: KINDS calls, pages, ticks
const PER_SITE: usize = KINDS + 2;
const C_SCAT: usize = C_SITE + NSITES * PER_SITE; // calls, entries, null, runs
const C_ALIAS: usize = C_SCAT + 4; // calls, pages, null, same
const C_UWD: usize = C_ALIAS + 4; // takes, empty
const C_VIEWS: usize = C_UWD + 2;
const COUNT: usize = C_VIEWS + 1;

static C: [AtomicU64; COUNT] = [const { AtomicU64::new(0) }; COUNT];
/// The most entries in one Scatter: since the last frame / window read.
static SCAT_MAX: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// A map call (or one Scatter entry) from `site` of `pages` pages that did
/// `kind` in `ticks` (0: not timed).
#[inline]
pub fn map_call(site: u8, kind: MapKind, pages: u64, ticks: u64) {
    let at = C_SITE + usize::from(site).min(NSITES - 1) * PER_SITE;
    C[at + kind as usize].fetch_add(1, Relaxed);
    C[at + KINDS].fetch_add(pages, Relaxed);
    if ticks != 0 {
        C[at + KINDS + 1].fetch_add(ticks, Relaxed);
    }
}

/// A Scatter call of `entries` entries, `null` of them unmaps, in `runs`
/// runs of consecutive addresses.
#[inline]
pub fn scatter_call(entries: u64, null: u64, runs: u64) {
    C[C_SCAT].fetch_add(1, Relaxed);
    C[C_SCAT + 1].fetch_add(entries, Relaxed);
    C[C_SCAT + 2].fetch_add(null, Relaxed);
    C[C_SCAT + 3].fetch_add(runs, Relaxed);
    for m in &SCAT_MAX {
        m.fetch_max(entries, Relaxed);
    }
}

/// A map_alias call (the GPU's page-mapping copies) of `pages` pages:
/// `null` an unmap, `same` nothing to do.
#[inline]
pub fn alias_call(pages: u64, null: bool, same: bool) {
    C[C_ALIAS].fetch_add(1, Relaxed);
    C[C_ALIAS + 1].fetch_add(pages, Relaxed);
    C[C_ALIAS + 2].fetch_add(u64::from(null), Relaxed);
    C[C_ALIAS + 3].fetch_add(u64::from(same), Relaxed);
}

/// An `unwrap_deferred(_batch)` take of BUILDING.write; `empty`: nothing
/// was removed.
#[inline]
pub fn unwrap_take(empty: bool) {
    C[C_UWD].fetch_add(1, Relaxed);
    C[C_UWD + 1].fetch_add(u64::from(empty), Relaxed);
}

/// Views an unmap removed.
#[inline]
pub fn views_unmapped(n: u64) {
    if n != 0 {
        C[C_VIEWS].fetch_add(n, Relaxed);
    }
}

/// Unknown call sites: rva << 32 | calls (0: free); one table per reader.
const TOP: usize = 16;
static UNKNOWN: [[AtomicU64; TOP]; 2] = [const { [const { AtomicU64::new(0) }; TOP] }; 2];
/// Unknown calls that found their table full.
static UNKNOWN_FULL: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

fn note_unknown(rva: u32) {
    for (t, full) in UNKNOWN.iter().zip(&UNKNOWN_FULL) {
        let start = (rva as usize).wrapping_mul(0x9E37_79B1) >> 7;
        let mut done = false;
        for k in 0..TOP {
            let e = &t[(start + k) % TOP];
            let cur = e.load(Relaxed);
            if cur >> 32 == u64::from(rva) && cur != 0 {
                e.fetch_add(1, Relaxed);
                done = true;
                break;
            }
            if cur == 0
                && e.compare_exchange(0, u64::from(rva) << 32 | 1, Relaxed, Relaxed)
                    .is_ok()
            {
                done = true;
                break;
            }
            // Taken meanwhile by this rva: count there.
            if e.load(Relaxed) >> 32 == u64::from(rva) {
                e.fetch_add(1, Relaxed);
                done = true;
                break;
            }
        }
        if !done {
            full.fetch_add(1, Relaxed);
        }
    }
}

/// The counters as last read (one per reader: frame, window).
pub struct Snap {
    v: [u64; COUNT],
    window: bool,
}

impl Snap {
    pub fn new(window: bool) -> Snap {
        Snap {
            v: [0; COUNT],
            window,
        }
    }

    /// `[...]` (see the module text) since the last call; `ns_per_tick` for
    /// the sites' ms. Empty `[]` when nothing was mapped.
    pub fn take_text(&mut self, ns_per_tick: f64) -> String {
        self.take_text_with(ns_per_tick, sites())
    }

    /// [`Snap::take_text`] naming the sites `sites`.
    fn take_text_with(&mut self, ns_per_tick: f64, sites: &[Site]) -> String {
        use std::fmt::Write;
        let w = usize::from(self.window);
        let now: [u64; COUNT] = std::array::from_fn(|i| C[i].load(Relaxed));
        let d: [u64; COUNT] = std::array::from_fn(|i| now[i].wrapping_sub(self.v[i]));
        self.v = now;
        let scat_max = SCAT_MAX[w].swap(0, Relaxed);
        let mut top: Vec<(u32, u64)> = UNKNOWN[w]
            .iter()
            .map(|e| e.swap(0, Relaxed))
            .filter(|&v| v != 0)
            .map(|v| ((v >> 32) as u32, v & 0xffff_ffff))
            .collect();
        let full = UNKNOWN_FULL[w].swap(0, Relaxed);
        top.sort_unstable_by_key(|&(rva, n)| (std::cmp::Reverse(n), rva));
        let mut out = String::from("[");
        let sep = |out: &mut String| {
            if out.len() > 1 {
                out.push(' ');
            }
        };
        for s in 0..NSITES {
            let at = C_SITE + s * PER_SITE;
            let calls: u64 = d[at..at + KINDS].iter().sum();
            if calls == 0 {
                continue;
            }
            sep(&mut out);
            let name = match s {
                s if s < sites.len() => sites[s].0.as_str(),
                s if s == usize::from(OTHER) => "other",
                _ => "host",
            };
            let ms = d[at + KINDS + 1] as f64 * ns_per_tick / 1e6;
            let _ = write!(
                out,
                "{name}={calls}/{}/{ms:.1}(k={}/{}/{}/{}/{})",
                d[at + KINDS],
                d[at],
                d[at + 1],
                d[at + 2],
                d[at + 3],
                d[at + 4]
            );
            if s == usize::from(OTHER) {
                let list: Vec<String> = top
                    .iter()
                    .take(3)
                    .map(|(rva, n)| format!("i+{rva:#x}:{n}"))
                    .collect();
                let _ = write!(
                    out,
                    "(top={}{})",
                    list.join(","),
                    if full != 0 {
                        format!(",full:{full}")
                    } else {
                        String::new()
                    }
                );
            }
        }
        if d[C_SCAT] != 0 {
            sep(&mut out);
            let _ = write!(
                out,
                "scat={}/{}/{}/{}/{scat_max}",
                d[C_SCAT],
                d[C_SCAT + 1],
                d[C_SCAT + 2],
                d[C_SCAT + 3]
            );
        }
        if d[C_ALIAS] != 0 {
            sep(&mut out);
            let _ = write!(
                out,
                "alias={}/{}/{}/{}",
                d[C_ALIAS],
                d[C_ALIAS + 1],
                d[C_ALIAS + 2],
                d[C_ALIAS + 3]
            );
        }
        if d[C_UWD] != 0 {
            sep(&mut out);
            let _ = write!(out, "uwd={}/{}", d[C_UWD], d[C_UWD + 1]);
        }
        if d[C_VIEWS] != 0 {
            sep(&mut out);
            let _ = write!(out, "views={}", d[C_VIEWS]);
        }
        out.push(']');
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The example file's made-up sites.
    const EXAMPLE: &str = include_str!("../../../examples/diag-map-sites.txt");

    #[test]
    fn diag_maps_site_file_lines() {
        let (sites, left_out) = parse_sites(EXAMPLE);
        assert_eq!(left_out, 0);
        assert_eq!(sites[0], ("alpha".to_owned(), 0x101a20, 0x101a20));
        assert_eq!(sites[2], ("gamma".to_owned(), 0x103c60, 0x103cc0));
        let (sites, left_out) =
            parse_sites("# a comment\n\na 10 # here too\nb 0x20 0x2f\nc 30 20\nd zz\nother 40\ne 50 60 70\nf\n");
        assert_eq!(sites, [("a".to_owned(), 0x10, 0x10), ("b".to_owned(), 0x20, 0x2f)]);
        assert_eq!(left_out, 5);
        let many: String = (0..MAX_SITES + 2).map(|i| format!("s{i} {:x}\n", 0x100 * (i + 1))).collect();
        let (sites, left_out) = parse_sites(&many);
        assert_eq!((sites.len(), left_out), (MAX_SITES, 2));
    }

    #[test]
    fn diag_maps_count_calls_by_site_and_kind() {
        let _serial = crate::diag_time::TEST_SERIAL
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::diag_time::force(true);
        let (sites, _) = parse_sites(EXAMPLE);
        let base = 0x7123_4560_0000u64;
        set_image(base, 0x20_0000);
        let mut frame = Snap::new(false);
        let mut window = Snap::new(true);
        let _ = frame.take_text_with(1.0, &sites);
        let _ = window.take_text_with(1.0, &sites);
        // Return addresses: 5 bytes after the call instruction.
        let alpha = site_in(&sites, base + 0x101a20 + 5);
        let gamma = site_in(&sites, base + 0x103c90 + 5);
        let last = site_in(&sites, base + 0x103cc0 + 5);
        let unknown = site_in(&sites, base + 0x123456 + 5);
        let unknown2 = site_in(&sites, base + 0x123456 + 5);
        let host = site_in(&sites, 0x1234);
        assert_eq!(
            (alpha, gamma, last, unknown, unknown2, host),
            (0, 2, 2, OTHER, OTHER, HOST)
        );
        map_call(alpha, MapKind::Fresh, 1, 2_000_000);
        map_call(alpha, MapKind::Replace, 1, 1_000_000);
        map_call(gamma, MapKind::Null, 1, 0);
        map_call(unknown, MapKind::Same, 2, 0);
        map_call(unknown2, MapKind::Same, 2, 0);
        scatter_call(512, 512, 3);
        scatter_call(2, 0, 1);
        alias_call(4, false, true);
        unwrap_take(true);
        unwrap_take(false);
        views_unmapped(3);
        let t = frame.take_text_with(1.0, &sites);
        crate::diag_time::force(false);
        assert_eq!(
            t,
            "[alpha=2/2/3.0(k=1/1/0/0/0) gamma=1/1/0.0(k=0/0/1/0/0) other=2/4/0.0(k=0/0/0/2/0)(top=i+0x123456:2) \
             scat=2/514/512/4/512 alias=1/4/0/1 uwd=2/1 views=3]"
        );
        assert_eq!(frame.take_text_with(1.0, &sites), "[]");
        // The window keeps its own totals and its own table of unknown sites.
        assert!(window.take_text_with(1.0, &sites).contains("(top=i+0x123456:2)"));
    }
}
