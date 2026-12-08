//! mac: per-frame bounds on the memory side's bulk
//! work, each behind its own switch, all off by default (then every rule
//! here gives today's numbers and the callers run today's lines):
//!
//! - `MACBOX_REAP_MAX_PER_FRAME=<n>` (0/unset: no bound): the release queue
//!   (`crate::metal::memory::reap`) releases at most `n` of its due objects
//!   a frame, oldest first; the rest stay queued, in order, for the next
//!   frames. Nothing is released earlier than without the bound (the same
//!   "4 frames after a finished present" test picks what is due). Safety:
//!   that frame drains everything due, as today, and counts which limit
//!   fired, when the queue holds more than `MACBOX_REAP_HIGH_WATER` items
//!   (50000), or its oldest due item has waited `MACBOX_REAP_MAX_AGE`
//!   frames past due (64), or the bytes the protections hold exceed the
//!   shared limit (below).
//! - `MACBOX_EVICT_MAX_PER_PASS=<n>` (0/unset: today's 256, unbounded above
//!   the hard budget): the texture eviction's pass evicts at most `n` even
//!   above the hard budget, unless the bytes over it plus the bytes the
//!   protections hold exceed the shared limit: then all, as today (counted).
//!   A capped pass above the hard budget goes on the next frame.
//! - `MACBOX_EVICT_SPANS_MAX_PER_PASS=<n>` (unset: today's 256): the span
//!   eviction's candidates per pass (each is checked for live uses under
//!   BUILDING as writer), taken from a cursor that moves on each pass.
//! - `MACBOX_HELD_LIMIT_MIB` (1024): ONE limit for everything the
//!   protections hold back, together: the release queue's carried bytes
//!   (due but not released), the residency removals not yet committed
//!   (`MACBOX_RES_REMOVE_LAZY`, the bridge reads the same switch) and the
//!   bytes a capped eviction leaves over the hard budget. While any
//!   protection is on, the eviction budget also counts the release queue's
//!   bytes and the pending removals as still held.

use std::collections::VecDeque;
use std::sync::OnceLock;

/// The switches, read once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Caps {
    pub(crate) reap_max: usize,
    pub(crate) reap_high_water: usize,
    pub(crate) reap_max_age: u64,
    pub(crate) evict_max: usize,
    pub(crate) spans_max: usize,
    /// `MACBOX_HELD_LIMIT_MIB`, in bytes.
    pub(crate) held_limit: u64,
    /// `MACBOX_RES_REMOVE_LAZY=1` (the bridge's switch; here for the budget).
    pub(crate) lazy: bool,
}

/// Today's span pass size.
pub(crate) const SPANS_PER_PASS: usize = 256;
/// Today's texture pass size under the hard budget.
pub(crate) const EVICT_PER_PASS: usize = 256;
/// The shared limit's default (MiB).
pub(crate) const HELD_LIMIT_MIB: u64 = 1024;

impl Caps {
    pub(crate) fn from(var: impl Fn(&str) -> Option<String>) -> Caps {
        let num = |name: &str, def: u64| var(name).and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(def);
        Caps {
            reap_max: num("MACBOX_REAP_MAX_PER_FRAME", 0) as usize,
            reap_high_water: num("MACBOX_REAP_HIGH_WATER", 50_000).max(1) as usize,
            reap_max_age: num("MACBOX_REAP_MAX_AGE", 64),
            evict_max: num("MACBOX_EVICT_MAX_PER_PASS", 0) as usize,
            spans_max: match num("MACBOX_EVICT_SPANS_MAX_PER_PASS", 0) {
                0 => SPANS_PER_PASS,
                n => n as usize,
            },
            held_limit: num("MACBOX_HELD_LIMIT_MIB", HELD_LIMIT_MIB).max(1) << 20,
            lazy: var("MACBOX_RES_REMOVE_LAZY").is_some_and(|v| v.trim() == "1"),
        }
    }

    /// Whether any protection that holds memory back is on.
    pub(crate) fn protecting(&self) -> bool {
        self.reap_max != 0 || self.evict_max != 0 || self.lazy
    }
}

/// The switches (logged once when any is on).
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn caps() -> &'static Caps {
    static CAPS: OnceLock<Caps> = OnceLock::new();
    CAPS.get_or_init(|| {
        let c = Caps::from(|name| std::env::var(name).ok());
        if c.protecting() || c.spans_max != SPANS_PER_PASS {
            tracing::info!(
                reap_max_per_frame = c.reap_max,
                reap_high_water = c.reap_high_water,
                reap_max_age = c.reap_max_age,
                evict_max_per_pass = c.evict_max,
                spans_max_per_pass = c.spans_max,
                held_limit_mib = c.held_limit >> 20,
                lazy_removal = c.lazy,
                "metal: per-frame caps on releases and evictions (MACBOX_REAP_MAX_PER_FRAME, MACBOX_EVICT_MAX_PER_PASS, \
                 MACBOX_EVICT_SPANS_MAX_PER_PASS; MACBOX_HELD_LIMIT_MIB for all they hold back)"
            );
        }
        c
    })
}

/// Which safety limit made a capped queue drain everything due.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Fallback {
    HighWater = 0,
    Age = 1,
    Bytes = 2,
}

/// How many due items the release queue may release this frame, and which
/// safety limit (if any) made it all: `depth` items queued, the oldest due
/// one `carried` frames past due, `held` bytes the protections hold.
pub(crate) fn reap_limit(c: &Caps, depth: usize, carried: u64, held: u64) -> (usize, Option<Fallback>) {
    if c.reap_max == 0 {
        return (usize::MAX, None);
    }
    if depth > c.reap_high_water {
        return (usize::MAX, Some(Fallback::HighWater));
    }
    if carried > c.reap_max_age {
        return (usize::MAX, Some(Fallback::Age));
    }
    if held > c.held_limit {
        return (usize::MAX, Some(Fallback::Bytes));
    }
    (c.reap_max, None)
}

/// Frames the front item of `q` has waited past due (`at + delay <=
/// finished`), 0 when it is not due.
pub(crate) fn carried<T>(q: &VecDeque<(u64, T)>, finished: u64, delay: u64) -> u64 {
    q.front().map_or(0, |&(at, _)| finished.saturating_sub(at + delay))
}

/// Moves the due items of `q` (`at + delay <= finished`), oldest first, into
/// `out`, at most `limit`; whether due items are left behind.
pub(crate) fn take_due<T>(q: &mut VecDeque<(u64, T)>, finished: u64, delay: u64, limit: usize, out: &mut Vec<T>) -> bool {
    let mut taken = 0;
    while q.front().is_some_and(|&(at, _)| at + delay <= finished) {
        if taken >= limit {
            return true;
        }
        if let Some((_, item)) = q.pop_front() {
            out.push(item);
            taken += 1;
        }
    }
    false
}

/// One frame's drain of the release queue `q` under `c` (what `reap` runs):
/// at most `reap_max` due items, oldest first, unless a safety limit fires;
/// and never carrying more due bytes than the shared limit leaves after
/// `other` (the bytes held elsewhere): if the carry would pass it, everything
/// due goes now (a byte fallback), so what is held never exceeds the limit
/// after the drain. Off (`reap_max` 0): every due item, as today. Returns
/// whether due items were left, the fallback, and the bytes carried.
pub(crate) fn drain<T>(
    c: &Caps,
    q: &mut VecDeque<(u64, T)>,
    finished: u64,
    delay: u64,
    other: u64,
    bytes: impl Fn(&T) -> u64,
    out: &mut Vec<T>,
) -> (bool, Option<Fallback>, u64) {
    let (limit, fallback) = reap_limit(c, q.len(), carried(q, finished, delay), other);
    let left = take_due(q, finished, delay, limit, out);
    if !left {
        return (false, fallback, 0);
    }
    let carry = due_bytes(q, finished, delay, &bytes);
    if carry.saturating_add(other) > c.held_limit {
        take_due(q, finished, delay, usize::MAX, out);
        return (false, Some(Fallback::Bytes), 0);
    }
    (true, fallback, carry)
}

/// The bytes of `q`'s due items (after a capped [`take_due`]: what it carries).
pub(crate) fn due_bytes<T>(q: &VecDeque<(u64, T)>, finished: u64, delay: u64, bytes: impl Fn(&T) -> u64) -> u64 {
    q.iter().take_while(|&&(at, _)| at + delay <= finished).map(|(_, t)| bytes(t)).sum()
}

/// The texture pass's size: today's (256 under the hard budget, all above
/// it) with the switch off; with it, at most `evict_max` unless the bytes
/// over `hard` plus the `held` bytes exceed the shared limit. Whether that
/// limit made it all (the fallback).
pub(crate) fn evict_limit(c: &Caps, over_hard: bool, total: u64, hard: u64, held: u64) -> (usize, bool) {
    let today = if over_hard { usize::MAX } else { EVICT_PER_PASS };
    if c.evict_max == 0 {
        return (today, false);
    }
    if over_hard && total.saturating_sub(hard).saturating_add(held) > c.held_limit {
        return (usize::MAX, true);
    }
    (today.min(c.evict_max), false)
}

/// Which evictions `reap` runs at `frame`: the texture pass and the span
/// pass every 30th frame (as today); with `MACBOX_EVICT_MAX_PER_PASS`, the
/// texture pass also on the frame after a capped one (`again`).
pub(crate) fn evictions_due(c: &Caps, frame: u64, again: impl FnOnce() -> bool) -> (bool, bool) {
    if frame.is_multiple_of(30) && frame > 0 {
        return (true, true);
    }
    (c.evict_max != 0 && again(), false)
}

/// The span pass's candidates with `MACBOX_EVICT_SPANS_MAX_PER_PASS`: `n`
/// of `all` from `cursor` on, wrapping, so successive passes (the cursor
/// moving by `n`) visit every candidate.
pub(crate) fn rotate<T: Copy>(all: &[T], cursor: usize, n: usize) -> Vec<T> {
    let from = cursor % all.len().max(1);
    all.iter().cycle().skip(from).take(n.min(all.len())).copied().collect()
}

/// The cap replay: a recorded run's per-frame stream (`MACBOX_CAP_REPLAY`,
/// with `MACBOX_CAP_REPLAY_PENDING`) through the rules above, as `reap` and
/// `evict_unused` call them. Host only, under `cargo test -- --ignored`.
#[cfg(test)]
mod replay {
    use super::*;

    struct Row {
        frame: u64,
        releases: f64,
        evict: u64,
        bytes: u64,
        segment: u64,
    }

    fn rows(path: &str) -> Vec<Row> {
        let text = std::fs::read_to_string(path).expect("stream");
        text.lines()
            .skip(1)
            .map(|l| {
                let c: Vec<&str> = l.split('\t').collect();
                Row {
                    frame: c[0].parse().unwrap(),
                    releases: c[2].parse().unwrap(),
                    evict: c[5].parse().unwrap(),
                    bytes: c[6].parse().unwrap(),
                    segment: c[8].parse().unwrap(),
                }
            })
            .collect()
    }

    /// One run segment under `c`: per frame the releases due today, the
    /// pending residency-removal bytes (the bridge rule's replay, frame by
    /// frame), the texture full drains seen.
    fn run(c: &Caps, rows: &[&Row], pending: &std::collections::HashMap<u64, u64>) -> String {
        const DELAY: u64 = 4;
        let mut grave: VecDeque<(u64, u64)> = VecDeque::new();
        let (mut frac, mut carry, mut evict_left, mut evict_over) = (0.0f64, 0u64, 0u64, 0u64);
        let (mut capped, mut fb, mut evict_passes, mut evict_capped) = (0u64, [0u64; 3], 0u64, 0u64);
        let (mut depths, mut worst_age, mut worst_held, mut worst_release) = (Vec::new(), 0u64, 0u64, 0usize);
        let (mut worst_over, mut evict_fb) = (0u64, 0u64);
        for r in rows {
            let f = r.frame;
            frac += r.releases;
            let n = frac.floor() as u64;
            frac -= n as f64;
            grave.extend((0..n).map(|_| (f, r.bytes)));
            // Eviction: a full drain seen in this frame starts a run of passes.
            if r.evict > 0 {
                evict_left += r.evict;
            }
            let held = carry + pending.get(&f).copied().unwrap_or(0) + evict_over;
            if evict_left > 0 {
                let total_over = evict_left * r.bytes;
                let hard = 8u64 << 30;
                let (k, fallback) = evict_limit(c, true, hard + total_over, hard, held);
                let k = (k as u64).min(evict_left);
                evict_passes += 1;
                if k < evict_left {
                    evict_capped += 1;
                }
                if fallback {
                    evict_fb += 1;
                }
                evict_left -= k;
                evict_over = if c.evict_max != 0 { evict_left * r.bytes } else { 0 };
                worst_over = worst_over.max(evict_over);
            }
            let other = pending.get(&f).copied().unwrap_or(0) + evict_over;
            depths.push(grave.len() as u64);
            worst_age = worst_age.max(carried(&grave, f, DELAY));
            let mut out = Vec::new();
            let (left, fallback, carried_now) = drain(c, &mut grave, f, DELAY, other, |b| *b, &mut out);
            if let Some(x) = fallback {
                fb[x as usize] += 1;
            }
            if left {
                capped += 1;
            }
            carry = carried_now;
            worst_held = worst_held.max(carry + other);
            worst_release = worst_release.max(out.len());
        }
        depths.sort_unstable();
        let p99 = depths.get(depths.len() * 99 / 100).copied().unwrap_or(0);
        let mib = |b: u64| b >> 20;
        format!(
            "frames {} | capped {} | queue depth worst {} p99 {} | worst frames past due {} | worst held {} MiB of {} MiB \
             (worst eviction overshoot {} MiB) | fallbacks high-water {} age {} bytes {} | eviction passes {} (cut {}, byte-limit {}) | \
             largest frame's releases {} = {:.1}-{:.1} ms at 2.4-2.8 us, {:.1} ms at 37 us",
            rows.len(),
            capped,
            depths.last().copied().unwrap_or(0),
            p99,
            worst_age,
            mib(worst_held),
            mib(c.held_limit),
            mib(worst_over),
            fb[0],
            fb[1],
            fb[2],
            evict_passes,
            evict_capped,
            evict_fb,
            worst_release,
            worst_release as f64 * 2.4e-3,
            worst_release as f64 * 2.8e-3,
            worst_release as f64 * 37e-3,
        )
    }

    #[test]
    #[ignore = "needs MACBOX_CAP_REPLAY and MACBOX_CAP_REPLAY_PENDING (a recorded run's stream)"]
    fn cap_replay() {
        let (Ok(stream), Ok(pend)) = (std::env::var("MACBOX_CAP_REPLAY"), std::env::var("MACBOX_CAP_REPLAY_PENDING")) else {
            panic!("set MACBOX_CAP_REPLAY (stream) and MACBOX_CAP_REPLAY_PENDING (pending bytes per frame)");
        };
        let rows = rows(&stream);
        let pending: std::collections::HashMap<u64, u64> = std::fs::read_to_string(pend)
            .expect("pending")
            .lines()
            .filter_map(|l| {
                let mut it = l.split('\t');
                Some((it.next()?.parse().ok()?, it.next()?.parse().ok()?))
            })
            .collect();
        let none = std::collections::HashMap::new();
        // `MACBOX_CAP_REPLAY_HELD_LIMIT_MIB`: the shared byte limit for every
        // case (unset: the code's default).
        let limit = std::env::var("MACBOX_CAP_REPLAY_HELD_LIMIT_MIB").ok();
        let segments: std::collections::BTreeSet<u64> = rows.iter().map(|r| r.segment).collect();
        for seg in segments {
            let part: Vec<&Row> = rows.iter().filter(|r| r.segment == seg).collect();
            println!("segment {seg}:");
            for (name, vars, lazy) in [
                ("today (all off)", vec![], false),
                ("cap 1000 + evict 1024 + lazy", vec![("MACBOX_REAP_MAX_PER_FRAME", "1000"), ("MACBOX_EVICT_MAX_PER_PASS", "1024"), ("MACBOX_RES_REMOVE_LAZY", "1")], true),
                ("cap 2000 + evict 1024 + lazy (trial)", vec![("MACBOX_REAP_MAX_PER_FRAME", "2000"), ("MACBOX_EVICT_MAX_PER_PASS", "1024"), ("MACBOX_RES_REMOVE_LAZY", "1")], true),
                ("cap 4000 + evict 1024 + lazy", vec![("MACBOX_REAP_MAX_PER_FRAME", "4000"), ("MACBOX_EVICT_MAX_PER_PASS", "1024"), ("MACBOX_RES_REMOVE_LAZY", "1")], true),
            ] {
                let c = Caps::from(|n| match vars.iter().find(|(k, _)| *k == n) {
                    Some((_, v)) => Some(v.to_string()),
                    None if n == "MACBOX_HELD_LIMIT_MIB" => limit.clone(),
                    None => None,
                });
                println!("  {name:38} {}", run(&c, &part, if lazy { &pending } else { &none }));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps(vars: &[(&str, &str)]) -> Caps {
        let vars: Vec<(String, String)> = vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        Caps::from(|name| vars.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone()))
    }

    /// A queue of `n` items buried at `frame`, numbered from `first`.
    fn bury(q: &mut VecDeque<(u64, u32)>, frame: u64, first: u32, n: u32) {
        q.extend((first..first + n).map(|i| (frame, i)));
    }

    #[test]
    fn off_is_today() {
        let c = caps(&[]);
        assert_eq!(c.reap_max, 0);
        assert!(!c.protecting());
        assert_eq!(reap_limit(&c, 1_000_000, 1_000, u64::MAX), (usize::MAX, None));
        assert_eq!(evict_limit(&c, false, 0, 0, u64::MAX), (256, false));
        assert_eq!(evict_limit(&c, true, 20 << 30, 8 << 30, u64::MAX), (usize::MAX, false));
        assert_eq!(c.spans_max, 256);
        assert_eq!(evictions_due(&c, 60, || panic!("not asked with the switch off")), (true, true));
        assert_eq!(evictions_due(&c, 61, || panic!("not asked with the switch off")), (false, false));
        // Unbounded: every due item at once, nothing due left, the rest kept.
        let mut q = VecDeque::new();
        bury(&mut q, 10, 0, 7895);
        bury(&mut q, 13, 7895, 5);
        let mut out = Vec::new();
        assert!(!take_due(&mut q, 14, 4, usize::MAX, &mut out));
        assert_eq!(out.len(), 7895);
        assert_eq!(q.len(), 5);
        let c0 = caps(&[("MACBOX_REAP_MAX_PER_FRAME", "0"), ("MACBOX_EVICT_SPANS_MAX_PER_PASS", "0"), ("MACBOX_RES_REMOVE_LAZY", "0")]);
        assert_eq!(c0, c);
    }

    #[test]
    fn a_capped_queue_drains_fully_over_frames_oldest_first_never_early() {
        let c = caps(&[("MACBOX_REAP_MAX_PER_FRAME", "2000")]);
        let mut q = VecDeque::new();
        bury(&mut q, 10, 0, 7895);
        let mut released: Vec<(u64, u32)> = Vec::new();
        let mut frame = 13;
        // Frame 13: nothing due yet (finished 13 < 10 + 4), as today.
        let mut out = Vec::new();
        let limit = reap_limit(&c, q.len(), carried(&q, frame, 4), 0).0;
        assert!(!take_due(&mut q, frame, 4, limit, &mut out));
        assert!(out.is_empty());
        let mut frames = 0;
        while !q.is_empty() {
            frame += 1;
            // Newer items keep arriving behind them.
            if frame < 18 {
                bury(&mut q, frame, 10_000 + frame as u32 * 10, 10);
            }
            let (limit, fallback) = reap_limit(&c, q.len(), carried(&q, frame, 4), 0);
            assert!(fallback.is_none());
            let mut out = Vec::new();
            if take_due(&mut q, frame, 4, limit, &mut out) {
                assert_eq!(due_bytes(&q, frame, 4, |_| 1), q.iter().filter(|&&(at, _)| at + 4 <= frame).count() as u64);
            }
            assert!(out.len() <= 2000);
            released.extend(out.into_iter().map(|i| (frame, i)));
            frames += 1;
            assert!(frames < 100);
        }
        // All released, in burial order, none before its frame + 4.
        let order: Vec<u32> = released.iter().map(|&(_, i)| i).collect();
        let mut sorted = order.clone();
        sorted.sort_unstable();
        assert_eq!(order, sorted);
        assert_eq!(order.len(), 7895 + 4 * 10);
        for &(at, i) in &released {
            let buried = if i < 10_000 { 10 } else { u64::from(i - 10_000) / 10 };
            assert!(at >= buried + 4, "item {i} released at {at}, buried at {buried}");
        }
        // 7895 at 2000 a frame: four frames.
        assert_eq!(released.iter().filter(|&&(_, i)| i < 10_000).map(|&(f, _)| f).max(), Some(17));
    }

    #[test]
    fn past_the_high_water_mark_the_age_limit_or_the_byte_limit_it_drains_as_today() {
        let c = caps(&[
            ("MACBOX_REAP_MAX_PER_FRAME", "100"),
            ("MACBOX_REAP_HIGH_WATER", "1000"),
            ("MACBOX_REAP_MAX_AGE", "8"),
            ("MACBOX_HELD_LIMIT_MIB", "512"),
        ]);
        let mut q = VecDeque::new();
        bury(&mut q, 10, 0, 1001);
        assert_eq!(reap_limit(&c, q.len(), carried(&q, 14, 4), 0), (usize::MAX, Some(Fallback::HighWater)));
        let mut out = Vec::new();
        assert!(!take_due(&mut q, 14, 4, usize::MAX, &mut out));
        assert_eq!(out.len(), 1001);
        // Under the mark but waiting too long past due.
        let mut q = VecDeque::new();
        bury(&mut q, 10, 0, 500);
        assert_eq!(carried(&q, 22, 4), 8);
        assert_eq!(reap_limit(&c, q.len(), carried(&q, 22, 4), 0), (100, None));
        assert_eq!(reap_limit(&c, q.len(), carried(&q, 23, 4), 0), (usize::MAX, Some(Fallback::Age)));
        // Held bytes past the shared limit.
        assert_eq!(reap_limit(&c, q.len(), 0, 512 << 20), (100, None));
        assert_eq!(reap_limit(&c, q.len(), 0, (512 << 20) + 1), (usize::MAX, Some(Fallback::Bytes)));
        // Not due yet: no age.
        assert_eq!(carried(&q, 12, 4), 0);
    }

    #[test]
    fn a_drain_never_carries_more_than_the_shared_limit_leaves() {
        let c = caps(&[("MACBOX_REAP_MAX_PER_FRAME", "100"), ("MACBOX_HELD_LIMIT_MIB", "1")]);
        // 1000 due items of 1 KiB: 100 go, 900 KiB carried (under 1 MiB).
        let mut q: VecDeque<(u64, u64)> = (0..1000).map(|_| (10, 1024)).collect();
        let mut out = Vec::new();
        assert_eq!(drain(&c, &mut q, 14, 4, 0, |b| *b, &mut out), (true, None, 900 * 1024));
        assert_eq!(out.len(), 100);
        // With 200 KiB held elsewhere, carrying 800 KiB would pass 1 MiB: all due go now.
        let mut out = Vec::new();
        assert_eq!(drain(&c, &mut q, 15, 4, 300 * 1024, |b| *b, &mut out), (false, Some(Fallback::Bytes), 0));
        assert_eq!(out.len(), 900);
        assert!(q.is_empty());
        // Off: everything due, no carry.
        let mut q: VecDeque<(u64, u64)> = (0..1000).map(|_| (10, 1 << 30)).collect();
        let mut out = Vec::new();
        assert_eq!(drain(&caps(&[]), &mut q, 14, 4, u64::MAX, |b| *b, &mut out), (false, None, 0));
        assert_eq!(out.len(), 1000);
    }

    #[test]
    fn the_eviction_cap_holds_unless_over_the_shared_limit() {
        let c = caps(&[("MACBOX_EVICT_MAX_PER_PASS", "1024")]);
        assert!(c.protecting());
        let hard = 8u64 << 30;
        assert_eq!(evict_limit(&c, false, 7 << 30, hard, 0), (256, false));
        assert_eq!(evict_limit(&c, true, hard + (512 << 20), hard, 0), (1024, false));
        assert_eq!(evict_limit(&c, true, hard + (512 << 20), hard, 512 << 20), (1024, false));
        assert_eq!(evict_limit(&c, true, hard + (512 << 20), hard, (512 << 20) + 1), (usize::MAX, true));
        assert_eq!(evict_limit(&c, true, hard + (1025 << 20), hard, 0), (usize::MAX, true));
        let small = caps(&[("MACBOX_EVICT_MAX_PER_PASS", "100")]);
        assert_eq!(evict_limit(&small, false, 0, hard, u64::MAX), (100, false));
        // The next-frame pass only with the switch, only when asked for.
        assert_eq!(evictions_due(&c, 61, || true), (true, false));
        assert_eq!(evictions_due(&c, 62, || false), (false, false));
        assert_eq!(evictions_due(&c, 90, || unreachable!()), (true, true));
        assert!(caps(&[("MACBOX_RES_REMOVE_LAZY", "1")]).protecting());
    }

    #[test]
    fn span_rotation_visits_every_candidate() {
        let all: Vec<u32> = (0..10).collect();
        let mut seen = std::collections::BTreeSet::new();
        let mut cursor = 0;
        for _ in 0..4 {
            let pass = rotate(&all, cursor, 3);
            assert_eq!(pass.len(), 3);
            seen.extend(pass);
            cursor += 3;
        }
        assert_eq!(seen.len(), 10);
        assert_eq!(rotate(&all, 9, 3), vec![9, 0, 1]);
        assert_eq!(rotate(&all[..2], 5, 3), vec![1, 0]);
        assert!(rotate::<u32>(&[], 7, 3).is_empty());
        assert_eq!(caps(&[("MACBOX_EVICT_SPANS_MAX_PER_PASS", "64")]).spans_max, 64);
    }
}
