//! mac: what the memory side did in a frame and in a
//! 5-second window, for the "slow moments": the residency commits
//! one by one, the release queue's drain by kind, the translate slow path by
//! outcome and caller, and the machine's memory state. Always compiled; the
//! counters behind them are relaxed atomics (`crate::metal::memory`) or
//! plain words under the bridge's residency lock, and the text is made here
//! (on the report thread for the long-frame line).
//!
//! Long-frame line fields (appended after `verify=`):
//! - `drawable=<w>x<h>`: the drawable this present drew to.
//! - `res=[<path>.<set>+<adds>(<MiB>M)-<removes>(<MiB>M)=<ms> ... lost=<n> pend=-<n>(<MiB>M)]`:
//!   every residency commit since the last present, in order. Path: `b`
//!   batch (submit), `m` the submit's flush before a MetalFX split, `p` the
//!   present, `f` the present's frame-generation commits, `h` the eager
//!   helper, `d` the submit's flush at a `MACBOX_DRAIN_BEFORE` drain. Set: `m` main, `c` churn (wraps and standalone textures).
//!   `+0` is a removal-only commit. `lost`: commits past the 16 handed out.
//!   `pend`: removals applied to a set but not committed yet (bytes:
//!   `allocatedSize` when removed).
//! - `reap=[depth= age= lag= <kind>=<n>/<ms> ... mem= pinned=]`: the release
//!   queue before the frame's drain (`depth` items, the oldest `age` frames
//!   old, `lag` = frame minus the newest frame the GPU has finished), then
//!   what the drain released by kind (`tex` host textures, `view` texture
//!   and texture-buffer views, `wrap` wraps and spans of title memory, `buf`
//!   our buffers: page tables, descriptor heaps, texback, the physical-page
//!   heaps of title memory (`alias`), `other`
//!   pipelines and the rest) with their release time (ms only with the
//!   timers on), `mem` our memory freed, `pinned` objects still named by a
//!   list and put back.
//! - `tslow=[<outcome>=<n> ... by=<list>/<desc>/<resolve>/<other> nocache=<n>]`:
//!   `mem.translate_slow` entries by what they found (`one` a single wrap,
//!   `span` an existing span, `vspan` a new span inside one section, `wrap`
//!   a new Metal wrap over sections, `race` a span another thread made
//!   first, `cross` no span over the range, `none` no wrap at the address),
//!   by caller class, and how many came with no translation cache open on
//!   the thread.
//! - `host=[free= wired= comp=]`: the machine's free, wired and
//!   compressor-occupied memory (GiB) at this present.
//!
//! 5-second "metal frame summary" fields: `host=[...]` and `vm=[...]` (the
//! window's process and machine VM counters), `res=[<path>=<commits>c+<adds>(<MiB>M)-<removes>(<MiB>M)=<ms>,max<ms>,ro<removal-only>=<their ms>,mix-<removals in commits with additions> ... pend= pendmax= lazy=<present slices>/<removals carried by additions>/<byte-limit commits>/<long frames skipped>]`
//! (a paired run compares, per path, ro ms and mix- removals: whether the
//! batch path's commits grew by what the present's lost),
//! `reap=[...]` (the window's sums, the largest depth and age), `tslow=[...]`.

use std::fmt::Write;

/// Residency commit paths, in the bridge's `RP_*` order.
pub(crate) const PATHS: usize = 6;
const PATH_NAMES: [&str; PATHS] = ["b", "m", "p", "f", "h", "d"];
/// Commit records handed out per present (`RES_REC_OUT`).
pub(crate) const REC_OUT: usize = 16;
/// Words per path in the bridge's totals: commits, adds, removes, add
/// bytes, remove bytes, ns, removal-only commits, removals carried by
/// commits with additions, ns of the removal-only commits.
pub(crate) const TOT: usize = 9;

fn mib(bytes: u64) -> u64 {
    bytes >> 20
}

/// One commit record (`res_rec`): `p.c+0(0M)-2773(870M)=445.8`.
pub(crate) fn commit_text(out: &mut String, r: &[u64; 6]) {
    let path = PATH_NAMES.get((r[0] & 0xff) as usize).copied().unwrap_or("?");
    let set = if r[0] >> 8 & 1 == 1 { "c" } else { "m" };
    let _ = write!(out, "{path}.{set}+{}({}M)-{}({}M)={:.1}", r[1], mib(r[3]), r[2], mib(r[4]), r[5] as f64 / 1e6);
}

/// The frame's commits: `[...]`, or empty with none and nothing pending.
pub(crate) fn res_frame_text(n: u64, recs: &[[u64; 6]; REC_OUT], pend: (u64, u64)) -> String {
    if n == 0 && pend.0 == 0 {
        return String::new();
    }
    let mut out = String::from("[");
    for r in recs.iter().take((n as usize).min(REC_OUT)) {
        if out.len() > 1 {
            out.push(' ');
        }
        commit_text(&mut out, r);
    }
    if n as usize > REC_OUT {
        let _ = write!(out, " lost={}", n as usize - REC_OUT);
    }
    if pend.0 != 0 {
        if out.len() > 1 {
            out.push(' ');
        }
        let _ = write!(out, "pend=-{}({}M)", pend.0, mib(pend.1));
    }
    out.push(']');
    out
}

/// The 5-second window of the residency commits: the totals at its start,
/// and the longest commit and the most pending-removal bytes seen in it.
#[derive(Default)]
pub(crate) struct ResWindow {
    start: Option<[[u64; TOT]; PATHS]>,
    last: Option<[[u64; TOT]; PATHS]>,
    max_ns: [u64; PATHS],
    pend: (u64, u64),
    pend_max: u64,
    /// `MACBOX_RES_REMOVE_LAZY`'s counters (the bridge's `res_lazy.stat`) at
    /// the window's start and now.
    lazy_start: Option<[u64; 4]>,
    lazy: [u64; 4],
}

impl ResWindow {
    /// One present's hand-out (the bridge's totals since start, its records).
    pub(crate) fn note(&mut self, tot: &[[u64; TOT]; PATHS], n: u64, recs: &[[u64; 6]; REC_OUT], pend: (u64, u64), lazy: &[u64; 4]) {
        if self.start.is_none() {
            self.start = Some(*tot);
        }
        if self.lazy_start.is_none() {
            self.lazy_start = Some(*lazy);
        }
        self.lazy = *lazy;
        self.last = Some(*tot);
        for r in recs.iter().take((n as usize).min(REC_OUT)) {
            if let Some(m) = self.max_ns.get_mut((r[0] & 0xff) as usize) {
                *m = (*m).max(r[5]);
            }
        }
        self.pend = pend;
        self.pend_max = self.pend_max.max(pend.1);
    }

    /// `[b=…c+…(…M)-…(…M)=…ms,max…,ro… … pend=-n(M) pendmax=M]`; starts the next window.
    pub(crate) fn take_text(&mut self) -> String {
        let (Some(start), Some(last)) = (self.start, self.last) else {
            return String::new();
        };
        let mut out = String::from("[");
        for (p, name) in PATH_NAMES.iter().enumerate() {
            let d: [u64; TOT] = std::array::from_fn(|i| last[p][i].wrapping_sub(start[p][i]));
            if d[0] == 0 {
                continue;
            }
            if out.len() > 1 {
                out.push(' ');
            }
            let _ = write!(
                out,
                "{name}={}c+{}({}M)-{}({}M)={:.1}ms,max{:.1},ro{}={:.1}ms,mix-{}",
                d[0],
                d[1],
                mib(d[3]),
                d[2],
                mib(d[4]),
                d[5] as f64 / 1e6,
                self.max_ns[p] as f64 / 1e6,
                d[6],
                d[8] as f64 / 1e6,
                d[7]
            );
        }
        if out.len() > 1 {
            out.push(' ');
        }
        let _ = write!(out, "pend=-{}({}M) pendmax={}M", self.pend.0, mib(self.pend.1), mib(self.pend_max));
        // `MACBOX_RES_REMOVE_LAZY` (the window's): slices committed by
        // presents, removals carried by commits with additions, commits of
        // everything at the byte limit, long frames that skipped a slice.
        let l0 = self.lazy_start.unwrap_or(self.lazy);
        if self.lazy != [0; 4] {
            let _ = write!(
                out,
                " lazy={}/{}/{}/{}",
                self.lazy[0].wrapping_sub(l0[0]),
                self.lazy[1].wrapping_sub(l0[1]),
                self.lazy[2].wrapping_sub(l0[2]),
                self.lazy[3].wrapping_sub(l0[3])
            );
        }
        out.push(']');
        let lazy = self.lazy;
        *self = ResWindow { start: Some(last), last: Some(last), lazy_start: Some(lazy), lazy, ..Default::default() };
        out
    }
}

/// Release-queue object kinds (`crate::metal::memory::bury_as`).
pub(crate) const KINDS: usize = 5;
const KIND_NAMES: [&str; KINDS] = ["tex", "view", "wrap", "buf", "other"];

/// `reap`'s counters: sums (released per kind, their ticks, drains, objects
/// put back as pinned, memories freed) and the last drain's gauges.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(crate) struct Reap {
    pub(crate) n: [u64; KINDS],
    pub(crate) ticks: [u64; KINDS],
    pub(crate) drains: u64,
    pub(crate) pinned: u64,
    pub(crate) memories: u64,
    /// The queue's length before the last drain, its oldest item's age and
    /// the GPU's lag (frames); in a window's snapshot, the window's largest.
    pub(crate) depth: u64,
    pub(crate) age: u64,
    pub(crate) lag: u64,
    /// `MACBOX_REAP_MAX_PER_FRAME`: drains that left due items queued, and
    /// drains of everything due past the high-water mark, the age limit and
    /// the shared byte limit.
    pub(crate) capped: u64,
    pub(crate) fallbacks: [u64; 3],
    /// Gauges: the queue's bytes by kind, the bytes a capped drain carried,
    /// everything the protections hold back, the shared limit (`MACBOX_HELD_LIMIT_MIB`).
    pub(crate) qbytes: [u64; KINDS],
    pub(crate) carry: u64,
    pub(crate) held: u64,
    pub(crate) limit: u64,
}

/// `[depth= age= lag= tex=n/ms … mem= pinned=]` from two snapshots (gauges
/// from `now`); empty when nothing drained and the queue was empty.
pub(crate) fn reap_text(now: &Reap, before: &Reap, ns_per_tick: f64) -> String {
    let d = |a: u64, b: u64| a.wrapping_sub(b);
    if now.drains == before.drains && now.depth == 0 {
        return String::new();
    }
    let mut out = format!("[depth={} age={} lag={}", now.depth, now.age, now.lag);
    for (k, name) in KIND_NAMES.iter().enumerate() {
        let n = d(now.n[k], before.n[k]);
        if n != 0 {
            let ms = d(now.ticks[k], before.ticks[k]) as f64 * ns_per_tick / 1e6;
            let _ = write!(out, " {name}={n}/{ms:.1}");
        }
    }
    let (mem, pinned) = (d(now.memories, before.memories), d(now.pinned, before.pinned));
    if mem != 0 {
        let _ = write!(out, " mem={mem}");
    }
    if pinned != 0 {
        let _ = write!(out, " pinned={pinned}");
    }
    let qb: u64 = now.qbytes.iter().sum();
    if qb != 0 {
        let _ = write!(out, " qb={}M(", mib(qb));
        for (k, b) in now.qbytes.iter().enumerate() {
            let _ = write!(out, "{}{}", if k > 0 { "/" } else { "" }, mib(*b));
        }
        out.push(')');
    }
    let capped = d(now.capped, before.capped);
    let fb: [u64; 3] = std::array::from_fn(|i| d(now.fallbacks[i], before.fallbacks[i]));
    if capped != 0 || fb != [0; 3] || now.carry != 0 {
        let _ = write!(out, " capped={capped} fb={}/{}/{} carry={}M", fb[0], fb[1], fb[2], mib(now.carry));
    }
    if now.held != 0 {
        let _ = write!(out, " held={}M/{}M", mib(now.held), mib(now.limit));
    }
    out.push(']');
    out
}

/// Translate slow-path outcomes (`crate::metal::memory::translate_checked_by`)
/// and the slot after them that counts entries with no cache open.
pub(crate) const TS_OUTCOMES: usize = 7;
pub(crate) const TS_NOCACHE: usize = TS_OUTCOMES;
pub(crate) const TS_WORDS: usize = TS_OUTCOMES + 1;
const TS_NAMES: [&str; TS_OUTCOMES] = ["one", "span", "vspan", "wrap", "race", "cross", "none"];
/// Caller classes: list recording, descriptor writes, the submit's resolve, the rest.
pub(crate) const TS_CALLERS: usize = 4;

/// `[one=… span=… … by=list/desc/resolve/other nocache=…]`; empty with none.
pub(crate) fn tslow_text(now: &[[u64; TS_WORDS]; TS_CALLERS], before: &[[u64; TS_WORDS]; TS_CALLERS]) -> String {
    let d = |c: usize, i: usize| now[c][i].wrapping_sub(before[c][i]);
    let by: [u64; TS_CALLERS] = std::array::from_fn(|c| (0..TS_OUTCOMES).map(|i| d(c, i)).sum());
    if by.iter().sum::<u64>() == 0 {
        return String::new();
    }
    let mut out = String::from("[");
    for (i, name) in TS_NAMES.iter().enumerate() {
        let n: u64 = (0..TS_CALLERS).map(|c| d(c, i)).sum();
        if n != 0 {
            let _ = write!(out, "{name}={n} ");
        }
    }
    let nocache: u64 = (0..TS_CALLERS).map(|c| d(c, TS_NOCACHE)).sum();
    let _ = write!(out, "by={}/{}/{}/{} nocache={nocache}]", by[0], by[1], by[2], by[3]);
    out
}

/// The machine's memory (`task_events`' `host`: free, wired, compressor
/// pages, page size): `[free=1.23G wired=24.50G comp=9.80G]`.
pub(crate) fn host_text(host: &[u64; 4]) -> String {
    let gib = |pages: u64| pages as f64 * host[3] as f64 / (1u64 << 30) as f64;
    if host[3] == 0 {
        return String::new();
    }
    format!("[free={:.2}G wired={:.2}G comp={:.2}G]", gib(host[0]), gib(host[1]), gib(host[2]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(path: u64, set: u64, adds: u64, rems: u64, ab: u64, rb: u64, ns: u64) -> [u64; 6] {
        [path | set << 8, adds, rems, ab, rb, ns]
    }

    /// The bridge's `RP_DRAIN` (5): a `MACBOX_DRAIN_BEFORE` drain's commit.
    #[test]
    fn a_drain_commit_has_its_own_path() {
        let mut out = String::new();
        commit_text(&mut out, &rec(5, 0, 3, 0, 1 << 20, 0, 200_000));
        assert_eq!(out, "d.m+3(1M)-0(0M)=0.2");
    }

    #[test]
    fn a_frame_lists_its_commits_in_order_and_what_is_pending() {
        let mut recs = [[0u64; 6]; REC_OUT];
        recs[0] = rec(0, 1, 12, 0, 4 << 20, 0, 400_000);
        recs[1] = rec(2, 1, 0, 2773, 0, 870 << 20, 445_800_000);
        assert_eq!(
            res_frame_text(2, &recs, (5, 3 << 20)),
            "[b.c+12(4M)-0(0M)=0.4 p.c+0(0M)-2773(870M)=445.8 pend=-5(3M)]"
        );
        assert_eq!(res_frame_text(0, &recs, (0, 0)), "");
        assert_eq!(res_frame_text(0, &recs, (2, 1 << 20)), "[pend=-2(1M)]");
    }

    #[test]
    fn a_frame_with_more_commits_than_handed_out_says_how_many_were_lost() {
        let recs = [rec(4, 0, 1, 0, 0, 0, 1_000_000); REC_OUT];
        let text = res_frame_text(REC_OUT as u64 + 3, &recs, (0, 0));
        assert_eq!(text.matches("h.m+1").count(), REC_OUT);
        assert!(text.ends_with(" lost=3]"), "{text}");
    }

    #[test]
    fn the_window_sums_by_path_and_keeps_its_longest_commit() {
        let mut w = ResWindow::default();
        let mut tot = [[0u64; TOT]; PATHS];
        let none = [[0u64; 6]; REC_OUT];
        w.note(&tot, 0, &none, (0, 0), &[0; 4]);
        tot[0] = [3, 30, 2, 3 << 20, 1 << 20, 6_000_000, 0, 2, 0];
        tot[2] = [1, 0, 2773, 0, 870 << 20, 445_800_000, 1, 0, 445_800_000];
        let mut recs = [[0u64; 6]; REC_OUT];
        recs[0] = rec(0, 1, 10, 0, 1 << 20, 0, 5_000_000);
        recs[1] = rec(2, 1, 0, 2773, 0, 870 << 20, 445_800_000);
        w.note(&tot, 2, &recs, (7, 2 << 20), &[0; 4]);
        assert_eq!(
            w.take_text(),
            "[b=3c+30(3M)-2(1M)=6.0ms,max5.0,ro0=0.0ms,mix-2 p=1c+0(0M)-2773(870M)=445.8ms,max445.8,ro1=445.8ms,mix-0 pend=-7(2M) pendmax=2M]"
        );
        // The next window starts at the last totals.
        w.note(&tot, 0, &none, (0, 0), &[5, 1, 0, 3]);
        w.note(&tot, 0, &none, (0, 0), &[9, 2, 1, 4]);
        assert_eq!(w.take_text(), "[pend=-0(0M) pendmax=0M lazy=9/2/1/4]");
    }

    #[test]
    fn reap_text_gives_the_drain_by_kind() {
        let before = Reap::default();
        let mut now = Reap { drains: 1, depth: 9000, age: 7, lag: 3, memories: 2, pinned: 1, ..Default::default() };
        now.n = [100, 50, 20, 0, 1];
        now.ticks = [2_000_000, 100_000, 3_000_000, 0, 0];
        assert_eq!(
            reap_text(&now, &before, 1.0),
            "[depth=9000 age=7 lag=3 tex=100/2.0 view=50/0.1 wrap=20/3.0 other=1/0.0 mem=2 pinned=1]"
        );
        assert_eq!(reap_text(&Reap::default(), &Reap::default(), 1.0), "");
        let capped = Reap {
            drains: 1,
            depth: 9,
            capped: 1,
            fallbacks: [2, 0, 1],
            qbytes: [300 << 20, 0, 64 << 20, 1 << 20, 0],
            carry: 120 << 20,
            held: 900 << 20,
            limit: 1 << 30,
            ..Default::default()
        };
        assert_eq!(
            reap_text(&capped, &before, 1.0),
            "[depth=9 age=0 lag=0 qb=365M(300/0/64/1/0) capped=1 fb=2/0/1 carry=120M held=900M/1024M]"
        );
    }

    #[test]
    fn tslow_text_splits_outcomes_and_callers() {
        let before = [[0u64; TS_WORDS]; TS_CALLERS];
        let mut now = before;
        now[0][0] = 40; // list: one wrap
        now[0][5] = 2; // list: crossing
        now[1][6] = 3; // desc: no wrap
        now[2][3] = 1; // resolve: new wrap
        now[0][TS_NOCACHE] = 5;
        assert_eq!(tslow_text(&now, &before), "[one=40 wrap=1 cross=2 none=3 by=42/3/1/0 nocache=5]");
        assert_eq!(tslow_text(&before, &before), "");
    }

    #[test]
    fn host_text_turns_pages_into_gib() {
        assert_eq!(host_text(&[65536, 1 << 20, 0, 16384]), "[free=1.00G wired=16.00G comp=0.00G]");
        assert_eq!(host_text(&[1, 2, 3, 0]), "");
    }
}
