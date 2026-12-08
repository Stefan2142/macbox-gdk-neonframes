//! mac: does the title ask how much memory it uses?
//! `XMemGetWorkingSetStatistics` (gdk-hle's xmem.rs) tells it a use and a
//! limit; ours told the whole process's commit against the console
//! profile's title limit. These counters (relaxed atomics, set by gdk-hle)
//! show whether the title asks at all and what it was told, next to the
//! title's own memory, in the 5-second "metal frame summary" line:
//!
//! `xmem=[ws=<calls> told=<process|title> last=<used MiB>/<limit MiB> proc=<MiB>(<min>-<max>) own=<MiB>(<min>-<max>) walk=<ms> tr=<calls> tools=<calls> vq=<calls>]`
//!
//! - `ws`: `XMemGetWorkingSetStatistics` calls in the window; `last`: what
//!   the last one returned as `title_used`/`title_limit`.
//! - `proc`: the process-wide figure (`PagefileUsage`) at the last call and
//!   its range over the window's calls; `own`: the title's own memory
//!   (gdk-hle `title_used`: committed private pages of its XMem
//!   reservations, its XMem heap blocks and physical pages), likewise;
//!   `walk`: the longest walk of its reservations in the window. The own
//!   figure is counted and walked only with `MACBOX_XMEM_WS_TITLE_ONLY=1`
//!   or `MACBOX_XMEM_WS_WALK=1` (else `own=-` and no walk on the title's
//!   thread).
//! - `told`: which of the two `title_used` carried (`MACBOX_XMEM_WS_TITLE_ONLY`).
//! - `tr`, `tools`, `vq`: `XMemTransferMemory`, `XMemIsToolsMemAvailable`
//!   and `XMemVirtualQuery` calls in the window.
//!
//! With no calls in the window: `xmem=[ws=0 tr=… tools=… vq=…]`.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// Calls in the window: working-set statistics, transfers, tools query, virtual query.
pub const WS: usize = 0;
pub const TRANSFER: usize = 1;
pub const TOOLS: usize = 2;
pub const VQUERY: usize = 3;
static CALLS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
/// The last call: told used, limit, process figure, own figure (u64::MAX: none), told mode (1 title).
static LAST: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
/// The window's range: process min/max, own min/max; the longest walk (ns).
static RANGE: [AtomicU64; 5] = [
    AtomicU64::new(u64::MAX),
    AtomicU64::new(0),
    AtomicU64::new(u64::MAX),
    AtomicU64::new(0),
    AtomicU64::new(0),
];

/// Counts a call of kind `k` ([`WS`], [`TRANSFER`], [`TOOLS`], [`VQUERY`]).
#[inline]
pub fn call(k: usize) {
    CALLS[k].fetch_add(1, Relaxed);
}

/// Notes what a working-set call returned: the used figure told and the
/// limit, the process-wide and the title's own figures (`None`: no
/// complete walk yet), whether the own one was told, the walk's ns (0: none).
pub fn told(used: u64, limit: u64, process: u64, own: Option<u64>, title: bool, walk_ns: u64) {
    LAST[0].store(used, Relaxed);
    LAST[1].store(limit, Relaxed);
    LAST[2].store(process, Relaxed);
    LAST[3].store(own.unwrap_or(u64::MAX), Relaxed);
    LAST[4].store(u64::from(title), Relaxed);
    RANGE[0].fetch_min(process, Relaxed);
    RANGE[1].fetch_max(process, Relaxed);
    if let Some(own) = own {
        RANGE[2].fetch_min(own, Relaxed);
        RANGE[3].fetch_max(own, Relaxed);
    }
    RANGE[4].fetch_max(walk_ns, Relaxed);
}

/// The 5-second field (see the module text); starts the next window.
pub fn window_text() -> String {
    let calls: [u64; 4] = CALLS.each_ref().map(|c| c.swap(0, Relaxed));
    let last: [u64; 5] = LAST.each_ref().map(|c| c.load(Relaxed));
    let range = [
        RANGE[0].swap(u64::MAX, Relaxed),
        RANGE[1].swap(0, Relaxed),
        RANGE[2].swap(u64::MAX, Relaxed),
        RANGE[3].swap(0, Relaxed),
        RANGE[4].swap(0, Relaxed),
    ];
    text(&calls, &last, &range)
}

fn text(calls: &[u64; 4], last: &[u64; 5], range: &[u64; 5]) -> String {
    let tail = format!("tr={} tools={} vq={}", calls[TRANSFER], calls[TOOLS], calls[VQUERY]);
    if calls[WS] == 0 {
        return format!("[ws=0 {tail}]");
    }
    let mib = |b: u64| b >> 20;
    let own = if last[3] == u64::MAX {
        "-".to_string()
    } else if range[2] == u64::MAX {
        format!("{}", mib(last[3]))
    } else {
        format!("{}({}-{})", mib(last[3]), mib(range[2]), mib(range[3]))
    };
    format!(
        "[ws={} told={} last={}/{} proc={}({}-{}) own={own} walk={:.1} {tail}]",
        calls[WS],
        if last[4] == 1 { "title" } else { "process" },
        mib(last[0]),
        mib(last[1]),
        mib(last[2]),
        mib(range[0]),
        mib(range[1]),
        range[4] as f64 / 1e6,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_calls_says_so() {
        assert_eq!(text(&[0, 2, 1, 0], &[0; 5], &[u64::MAX, 0, u64::MAX, 0, 0]), "[ws=0 tr=2 tools=1 vq=0]");
    }

    #[test]
    fn calls_give_both_figures_and_their_range() {
        let g = 1u64 << 30;
        let last = [23 * g, 8 * g, 23 * g, 5 * g, 0];
        let range = [22 * g, 24 * g, 4 * g, 5 * g, 2_500_000];
        assert_eq!(
            text(&[3, 0, 0, 7], &last, &range),
            "[ws=3 told=process last=23552/8192 proc=23552(22528-24576) own=5120(4096-5120) walk=2.5 tr=0 tools=0 vq=7]"
        );
        let last = [5 * g, 8 * g, 23 * g, u64::MAX, 1];
        assert!(text(&[1, 0, 0, 0], &last, &range).contains("told=title last=5120/8192 proc=23552(22528-24576) own=-"));
    }
}
