//! mac: the stall sections (`super`, stall capture): the samples the
//! sampler keeps of the last seconds, and what they say about one window
//! of long frames. Plain std, so its tests run on any host.
//!
//! A kept sample stands, as in the sums, for the time since its thread's
//! previous sample: the part of that time inside the window is what it
//! gives the window. So a thread's shares add up to the part of the window
//! its samples cover; the rest is "not sampled" (the thread was not due:
//! a waiting thread looked at every few rounds, a gap longer than the
//! sums allow, a thread watched only since).

use std::collections::HashMap;
use std::fmt::Write as _;

use super::report::{Kind, Modules, SKIPPED, bucket};

/// Frames a kept sample keeps: the instruction pointer and return addresses.
pub(crate) const KEPT_DEPTH: usize = 8;
/// Samples kept at most (each about 100 bytes).
pub(crate) const KEPT_MOST: usize = 1 << 17;
/// Frames of a stack in the table of stacks.
const STACK: usize = 6;
/// Characters of a timeline.
const SLOTS: usize = 60;
/// Threads shown in full; the rest get a line each.
const DETAILED: usize = 12;

/// What a sampled thread was doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Doing {
    Running,
    Waiting,
    /// In file I/O.
    Io,
    /// Not looked at (it had just taken an exception).
    Unseen,
}

/// A sample kept for stall sections.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Kept {
    /// When it was taken (microseconds since the sampler started).
    pub(crate) at_us: u64,
    /// The time it stands for, before `at_us`.
    pub(crate) us: u32,
    /// Its thread (the sampler's index, as in [`StallThread`]s).
    pub(crate) thread: u32,
    pub(crate) doing: Doing,
    pub(crate) depth: u8,
    /// Its thread's calls of `ExecuteCommandLists` and `PresentX` so far.
    pub(crate) submits: u32,
    pub(crate) presents: u32,
    /// Where the function holding the instruction pointer starts; 0: unknown.
    pub(crate) function: u64,
    pub(crate) frames: [u64; KEPT_DEPTH],
}

impl Kept {
    /// The microseconds of `from`..`to` it stands for.
    pub(crate) fn overlap(&self, from: u64, to: u64) -> u64 {
        let begin = self.at_us.saturating_sub(u64::from(self.us)).max(from);
        self.at_us.min(to).saturating_sub(begin)
    }
}

/// What a stall section says about the window as a whole.
#[derive(Clone, Debug, Default)]
pub(crate) struct StallHeader {
    /// Sections written so far, this one included.
    pub(crate) number: u64,
    /// The window, in microseconds since the sampler started.
    pub(crate) from_us: u64,
    pub(crate) to_us: u64,
    /// When the window ended, by the wall clock.
    pub(crate) wall: String,
    pub(crate) first_frame: u64,
    pub(crate) last_frame: u64,
    pub(crate) frames: u32,
    pub(crate) worst_ms: f64,
    pub(crate) worst_frame: u64,
    /// What the worst frame's present measured.
    pub(crate) fields: String,
    /// Threads that called `ExecuteCommandLists` and `PresentX` last.
    pub(crate) submitter: u32,
    pub(crate) presenter: u32,
    pub(crate) period_ms: f64,
    /// Rounds that began in the window, and the longest time between two
    /// rounds there (with where it began, from the window's start).
    pub(crate) rounds: u64,
    pub(crate) longest_gap_us: u64,
    pub(crate) gap_at_us: u64,
    /// Looks held in the window: the longest (microseconds).
    pub(crate) held_max_us: u64,
    /// The oldest kept sample (microseconds since the sampler started).
    pub(crate) kept_from_us: Option<u64>,
    /// Long frames dropped so far (too many windows waiting), and windows
    /// dropped because the kept samples no longer reached them.
    pub(crate) dropped: u64,
    pub(crate) quiet_ms: f64,
    pub(crate) filter: String,
    pub(crate) watched: usize,
}

/// A watched thread, for a stall section.
pub(crate) struct StallThread<'a> {
    pub(crate) id: u32,
    pub(crate) name: &'a str,
    pub(crate) start: u64,
    /// Its calls of `ExecuteCommandLists` and `PresentX` while the sampler ran.
    pub(crate) submits: u32,
    pub(crate) presents: u32,
}

/// Where a sample's time went: running in the title's code, ours, a system
/// DLL or outside every image, or waiting, in I/O, not looked at.
const PARTS: usize = 7;
const PART_NAMES: [&str; PARTS] = ["title", "ours", "system", "unix", "wait", "I/O", "unseen"];
const PART_LETTERS: [char; PARTS] = ['T', 'G', 'S', 'U', '-', 'i', 'x'];

fn part(modules: &Modules, s: &Kept) -> usize {
    match s.doing {
        Doing::Waiting => 4,
        Doing::Io => 5,
        Doing::Unseen => 6,
        Doing::Running => match modules.find(s.frames[0]).map(|m| m.kind) {
            Some(Kind::Title) => 0,
            Some(Kind::Runtime) => 1,
            Some(Kind::System) => 2,
            None => 3,
        },
    }
}

/// A key that is an exact address (bit 62; no user address has it).
const EXACT: u64 = 1 << 62;

/// The function a sample is in, as the sums key it: its start by unwind
/// data, or its 64-byte bucket with the lowest bit set; [`SKIPPED`] for a
/// look left out. A wait or a file read without unwind data is keyed by its
/// exact address instead: Wine's system call stubs are 32 bytes, so a
/// bucket would hold two and could be named after the other.
fn function_key(s: &Kept) -> u64 {
    if s.doing == Doing::Unseen {
        SKIPPED
    } else if s.function != 0 {
        s.function
    } else if matches!(s.doing, Doing::Waiting | Doing::Io) {
        s.frames[0] | EXACT
    } else {
        bucket(s.frames[0]) | 1
    }
}

fn function_name(key: u64, name: &dyn Fn(u64) -> String) -> String {
    if key == SKIPPED {
        name(SKIPPED)
    } else if key & EXACT != 0 {
        name(key & !EXACT)
    } else if key & 1 != 0 {
        format!("{} (no unwind data)", name(key & !1))
    } else {
        name(key)
    }
}

/// A thread's sums over the window.
#[derive(Default)]
struct Per {
    samples: u64,
    by_doing: [u64; 4],
    parts: [u64; PARTS],
    functions: HashMap<(usize, u64), u64>,
    stacks: HashMap<(usize, [u64; STACK]), u64>,
    slots: Vec<[u64; PARTS]>,
    /// Its call counts at its first and last sample in the window.
    calls_from: Option<(u32, u32)>,
    calls_to: (u32, u32),
}

impl Per {
    fn covered(&self) -> u64 {
        self.parts.iter().sum()
    }

    fn busy(&self) -> u64 {
        self.covered() - self.parts[4]
    }

    fn calls(&self) -> (u32, u32) {
        let (s, p) = self.calls_from.unwrap_or(self.calls_to);
        (
            self.calls_to.0.wrapping_sub(s),
            self.calls_to.1.wrapping_sub(p),
        )
    }
}

fn pct(part: u64, whole: u64) -> f64 {
    if whole == 0 {
        0.0
    } else {
        part as f64 * 100.0 / whole as f64
    }
}

/// One stall section. `kept`: the kept samples, oldest first (those that
/// do not reach into the window are left out here).
pub(crate) fn render(
    h: &StallHeader,
    modules: &Modules,
    threads: &[StallThread],
    kept: &[Kept],
    name: &dyn Fn(u64) -> String,
) -> String {
    let (from, to) = (h.from_us, h.to_us.max(h.from_us + 1));
    let window = to - from;
    let slot_us = window.div_ceil(SLOTS as u64).max(1);
    let mut per: HashMap<u32, Per> = HashMap::new();
    let mut all = Per::default();
    for s in kept {
        let over = s.overlap(from, to);
        if over == 0 {
            continue;
        }
        let p = per.entry(s.thread).or_insert_with(|| Per {
            slots: vec![[0; PARTS]; SLOTS],
            ..Per::default()
        });
        let k = part(modules, s);
        let d = match s.doing {
            Doing::Running => 0,
            Doing::Waiting => 1,
            Doing::Io => 2,
            Doing::Unseen => 3,
        };
        for q in [&mut *p, &mut all] {
            q.samples += 1;
            q.by_doing[d] += 1;
            q.parts[k] += over;
        }
        let f = function_key(s);
        *p.functions.entry((k, f)).or_default() += over;
        let mut stack = [0; STACK];
        stack[0] = f;
        let depth = usize::from(s.depth).min(KEPT_DEPTH);
        for (to_frame, &frame) in stack[1..].iter_mut().zip(&s.frames[1..depth.max(1)]) {
            *to_frame = frame;
        }
        *p.stacks.entry((k, stack)).or_default() += over;
        // The timeline: the sample's time, slot by slot.
        let begin = s.at_us.saturating_sub(u64::from(s.us)).max(from);
        let end = s.at_us.min(to);
        let mut at = begin;
        while at < end {
            let i = ((at - from) / slot_us) as usize;
            let slot_end = (from + (i as u64 + 1) * slot_us).min(end);
            if let Some(slot) = p.slots.get_mut(i) {
                slot[k] += slot_end - at;
            }
            at = slot_end;
        }
        if p.calls_from.is_none() {
            p.calls_from = Some((s.submits, s.presents));
        }
        p.calls_to = (s.submits, s.presents);
    }

    let thread_of = |id: u32| threads.iter().position(|t| t.id == id);
    let label = |id: u32| match thread_of(id) {
        Some(i) => format!("thread {id} \"{}\"", threads[i].name),
        None if id == 0 => "none seen".to_string(),
        None => format!("thread {id} (not watched)"),
    };
    let mut out = String::new();
    let _ = writeln!(
        out,
        "\n==== stall {}: frame {} took {:.0} ms{}",
        h.number,
        h.worst_frame,
        h.worst_ms,
        if h.frames > 1 {
            format!(
                " (worst of {} long frames {}..{} in one window)",
                h.frames, h.first_frame, h.last_frame
            )
        } else {
            String::new()
        }
    );
    let _ = writeln!(
        out,
        "window: {:.1} ms, {:.3} .. {:.3} s after the sampler started, ended {}",
        window as f64 / 1e3,
        from as f64 / 1e6,
        to as f64 / 1e6,
        h.wall
    );
    if !h.fields.is_empty() {
        let _ = writeln!(out, "present of frame {}: {}", h.worst_frame, h.fields);
    }
    let _ = writeln!(
        out,
        "last ExecuteCommandLists caller: {}; last PresentX caller: {} (marked SUBMITS / PRESENTS below)",
        label(h.submitter),
        label(h.presenter)
    );
    let expected = (window as f64 / 1e3 / h.period_ms.max(1e-3)) as u64;
    let _ = writeln!(
        out,
        "sampler: {} rounds began in the window ({} at one every {} ms), longest gap between rounds {:.1} ms at +{:.1} ms, \
         looks held {:.1} ms at most{}",
        h.rounds,
        expected,
        h.period_ms,
        h.longest_gap_us as f64 / 1e3,
        h.gap_at_us as f64 / 1e3,
        h.held_max_us as f64 / 1e3,
        if h.longest_gap_us as f64 > (h.period_ms * 1e3 * 20.0).max(50_000.0) {
            " -- THE SAMPLER ITSELF STOOD STILL: the whole process (or the Mac) stalled, or a look was held up"
        } else {
            ""
        }
    );
    match h.kept_from_us {
        Some(k) if k > from => {
            let _ = writeln!(
                out,
                "kept samples reach back only to {:.3} s: the window's first {:.1} ms are missing",
                k as f64 / 1e6,
                (k - from) as f64 / 1e3
            );
        }
        None => {
            let _ = writeln!(out, "no samples kept");
        }
        _ => {}
    }
    let silent = h.watched.saturating_sub(per.len());
    let _ = writeln!(
        out,
        "samples: {} of {} threads ({} running, {} waiting, {} in I/O, {} not looked at: an exception within {} ms); \
         {} watched threads without a sample here; MACBOX_PROFILE_THREADS={}{}",
        all.samples,
        per.len(),
        all.by_doing[0],
        all.by_doing[1],
        all.by_doing[2],
        all.by_doing[3],
        h.quiet_ms,
        silent,
        if h.filter.is_empty() {
            "all"
        } else {
            &h.filter
        },
        if h.dropped > 0 {
            format!(
                "; {} long frames dropped so far (too many waiting)",
                h.dropped
            )
        } else {
            String::new()
        }
    );
    let _ = writeln!(
        out,
        "shares are of the window's {:.1} ms; title/ours/system/unix = running in the title's images, gdk-run.exe, \
         a system DLL, outside every image; timeline: one char per {:.1} ms, {} {} {} {} running there, {} waiting, \
         {} I/O, {} not looked at, . no sample",
        window as f64 / 1e3,
        slot_us as f64 / 1e3,
        PART_LETTERS[0],
        PART_LETTERS[1],
        PART_LETTERS[2],
        PART_LETTERS[3],
        PART_LETTERS[4],
        PART_LETTERS[5],
        PART_LETTERS[6],
    );

    // Threads: the callers first, then the busiest.
    let mut order: Vec<(u32, &Per)> = per.iter().map(|(&t, p)| (t, p)).collect();
    let marked = |t: u32| {
        threads
            .get(t as usize)
            .is_some_and(|v| v.id != 0 && (v.id == h.submitter || v.id == h.presenter))
    };
    order.sort_unstable_by(|a, b| {
        marked(b.0)
            .cmp(&marked(a.0))
            .then(b.1.busy().cmp(&a.1.busy()))
            .then(b.1.samples.cmp(&a.1.samples))
            .then(a.0.cmp(&b.0))
    });
    let mut brief = Vec::new();
    for (n, (t, p)) in order.iter().enumerate() {
        let Some(v) = threads.get(*t as usize) else {
            continue;
        };
        let kind = modules.find(v.start).map_or("unknown", |m| match m.kind {
            Kind::Title => "title",
            Kind::Runtime => "runtime",
            Kind::System => "system",
        });
        let (submits, presents) = p.calls();
        let mut marks = Vec::new();
        if v.id == h.submitter {
            marks.push("SUBMITS");
        }
        if v.id == h.presenter {
            marks.push("PRESENTS");
        }
        let mut stacks: Vec<(&(usize, [u64; STACK]), &u64)> = p.stacks.iter().collect();
        stacks.sort_unstable_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        let stack_text = |(k, stack): &(usize, [u64; STACK]), most: usize| {
            let mut parts = vec![function_name(stack[0], name)];
            parts.extend(
                stack[1..]
                    .iter()
                    .take(most)
                    .take_while(|&&f| f != 0)
                    .map(|&f| name(f)),
            );
            format!("{:<6} {}", PART_NAMES[*k], parts.join(" <- "))
        };
        let detailed = n < DETAILED || !marks.is_empty() || submits > 0 || presents > 0;
        if !detailed {
            let top = stacks
                .first()
                .map(|(key, us)| format!("{:.0}% {}", pct(**us, window), stack_text(key, 2)))
                .unwrap_or_default();
            brief.push(format!(
                "  thread {} \"{}\" ({kind}): busy {:.1}%, waiting {:.1}%; top: {top}",
                v.id,
                v.name,
                pct(p.busy(), window),
                pct(p.parts[4], window)
            ));
            continue;
        }
        let _ = writeln!(
            out,
            "\nthread {} \"{}\" ({kind}, started at {}){}",
            v.id,
            v.name,
            modules.place(v.start),
            if marks.is_empty() {
                String::new()
            } else {
                format!("  <== {}", marks.join(", "))
            }
        );
        if submits > 0 || presents > 0 || v.submits > 0 || v.presents > 0 {
            let _ = writeln!(
                out,
                "  calls: ExecuteCommandLists about {submits} in the window ({} while sampled), PresentX about {presents} ({})",
                v.submits, v.presents
            );
        }
        let covered = p.covered();
        let _ = writeln!(
            out,
            "  window: running {:.1}% (title {:.1}, ours {:.1}, system {:.1}, unix {:.1}), waiting {:.1}%, I/O {:.1}%, \
             not looked at {:.1}%, not sampled {:.1}%; {} samples ({} running, {} waiting, {} I/O, {} not looked at)",
            pct(p.parts[..4].iter().sum(), window),
            pct(p.parts[0], window),
            pct(p.parts[1], window),
            pct(p.parts[2], window),
            pct(p.parts[3], window),
            pct(p.parts[4], window),
            pct(p.parts[5], window),
            pct(p.parts[6], window),
            pct(window.saturating_sub(covered), window),
            p.samples,
            p.by_doing[0],
            p.by_doing[1],
            p.by_doing[2],
            p.by_doing[3]
        );
        let line: String = p
            .slots
            .iter()
            .map(|slot| {
                let (k, us) = slot
                    .iter()
                    .enumerate()
                    .max_by_key(|&(k, &us)| (us, std::cmp::Reverse(k)))
                    .expect("parts");
                if *us == 0 { '.' } else { PART_LETTERS[k] }
            })
            .collect();
        let _ = writeln!(out, "  timeline |{line}|");
        let mut functions: Vec<(&(usize, u64), &u64)> = p.functions.iter().collect();
        functions.sort_unstable_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        let _ = writeln!(out, "  functions (share of the window):");
        for ((k, f), us) in functions.iter().take(8) {
            let _ = writeln!(
                out,
                "    {:5.1}% {:7.1} ms  {:<6} {}",
                pct(**us, window),
                **us as f64 / 1e3,
                PART_NAMES[*k],
                function_name(*f, name)
            );
        }
        let _ = writeln!(out, "  stacks (share of the window; function <- callers):");
        for (key, us) in stacks.iter().take(6) {
            let _ = writeln!(
                out,
                "    {:5.1}% {:7.1} ms  {}",
                pct(**us, window),
                **us as f64 / 1e3,
                stack_text(key, STACK)
            );
        }
    }
    if !brief.is_empty() {
        let _ = writeln!(
            out,
            "\nthe other threads (busy = running, I/O or not looked at):"
        );
        for line in brief {
            let _ = writeln!(out, "{line}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::report::Module;

    const TITLE: u64 = 0x6fff_ed55_0000;
    const RUNTIME: u64 = 0x1_4000_0000;
    const NTDLL: u64 = 0x6fff_ffc0_0000;

    fn modules() -> Modules {
        let module = |name: &str, base, size, kind| Module {
            name: String::from(name),
            base,
            size,
            kind,
            note: String::new(),
        };
        Modules::new(vec![
            module("ntdll.dll", NTDLL, 0x20_0000, Kind::System),
            module("gdk-run.exe", RUNTIME, 0x300_0000, Kind::Runtime),
            module(
                "macbox-image-0123456789abcdef.dll",
                TITLE,
                0x800_0000,
                Kind::Title,
            ),
        ])
    }

    fn kept(at_us: u64, us: u32, thread: u32, doing: Doing, frames: &[u64], submits: u32) -> Kept {
        let mut f = [0; KEPT_DEPTH];
        f[..frames.len()].copy_from_slice(frames);
        Kept {
            at_us,
            us,
            thread,
            doing,
            depth: frames.len() as u8,
            submits,
            presents: submits / 4,
            function: if doing == Doing::Running {
                frames[0] & !0xff
            } else {
                0
            },
            frames: f,
        }
    }

    #[test]
    fn a_sample_gives_the_window_the_part_of_its_time_inside() {
        let s = kept(1_000, 400, 0, Doing::Running, &[TITLE + 0x10], 0);
        assert_eq!(s.overlap(0, 2_000), 400);
        assert_eq!(s.overlap(800, 2_000), 200);
        assert_eq!(s.overlap(0, 700), 100);
        assert_eq!(s.overlap(1_000, 2_000), 0);
        assert_eq!(s.overlap(0, 600), 0);
    }

    #[test]
    fn a_stall_names_the_submitting_thread_and_where_it_waited() {
        let m = modules();
        let threads = [
            StallThread {
                id: 100,
                name: "render",
                start: TITLE + 0x100,
                submits: 900,
                presents: 225,
            },
            StallThread {
                id: 104,
                name: "worker",
                start: TITLE + 0x200,
                submits: 0,
                presents: 0,
            },
            StallThread {
                id: 108,
                name: "idle",
                start: RUNTIME + 0x300,
                submits: 0,
                presents: 0,
            },
        ];
        let mut list = Vec::new();
        // The window: 100 ms .. 400 ms. The render thread runs title code
        // for 50 ms, then waits in ntdll (called from ours, called from
        // the title) for 200 ms, and is left out for the last 50 ms.
        for i in 0..50u64 {
            list.push(kept(
                100_000 + (i + 1) * 1000,
                1000,
                0,
                Doing::Running,
                &[TITLE + 0x1_0c35, TITLE + 0x2_0000],
                800 + i as u32,
            ));
        }
        for i in 0..10u64 {
            list.push(kept(
                150_000 + (i + 1) * 20_000,
                20_000,
                0,
                Doing::Waiting,
                &[NTDLL + 0x1014, RUNTIME + 0x12_3455, TITLE + 0x3_0000],
                850,
            ));
        }
        for i in 0..50u64 {
            list.push(kept(
                350_000 + (i + 1) * 1000,
                1000,
                0,
                Doing::Unseen,
                &[SKIPPED],
                850,
            ));
        }
        // A worker runs ours all the time; one sample before the window.
        list.push(kept(
            90_000,
            1000,
            1,
            Doing::Running,
            &[RUNTIME + 0x5000],
            0,
        ));
        for i in 0..300u64 {
            list.push(kept(
                100_000 + (i + 1) * 1000,
                1000,
                1,
                Doing::Running,
                &[RUNTIME + 0x5010, TITLE + 0x4_0000],
                0,
            ));
        }
        // An idle thread waits through it.
        list.push(kept(
            400_000,
            300_000,
            2,
            Doing::Waiting,
            &[NTDLL + 0x1014, NTDLL + 0x5_0000],
            0,
        ));
        let h = StallHeader {
            number: 2,
            from_us: 100_000,
            to_us: 400_000,
            wall: "12:00:00.000 UTC".into(),
            first_frame: 41,
            last_frame: 42,
            frames: 2,
            worst_ms: 250.0,
            worst_frame: 42,
            fields: "submit_idle_ms=240.0".into(),
            submitter: 100,
            presenter: 100,
            period_ms: 1.0,
            rounds: 290,
            longest_gap_us: 3_000,
            gap_at_us: 120_000,
            held_max_us: 400,
            kept_from_us: Some(50_000),
            dropped: 0,
            quiet_ms: 20.0,
            filter: "title".into(),
            watched: 3,
        };
        let text = render(&h, &m, &threads, &list, &|at| {
            if at == SKIPPED {
                "(not looked at)".into()
            } else {
                m.place(at)
            }
        });
        assert!(
            text.contains(
                "==== stall 2: frame 42 took 250 ms (worst of 2 long frames 41..42 in one window)"
            ),
            "{text}"
        );
        assert!(
            text.contains("window: 300.0 ms, 0.100 .. 0.400 s"),
            "{text}"
        );
        assert!(
            text.contains("present of frame 42: submit_idle_ms=240.0"),
            "{text}"
        );
        assert!(
            text.contains("last ExecuteCommandLists caller: thread 100 \"render\""),
            "{text}"
        );
        assert!(!text.contains("STOOD STILL"), "{text}");
        // The render thread comes first, marked, though the worker ran more.
        let render_at = text.find("\nthread 100 \"render\"").expect(&text);
        let worker_at = text.find("\nthread 104 \"worker\"").expect(&text);
        assert!(render_at < worker_at, "{text}");
        assert!(text.contains("<== SUBMITS, PRESENTS"), "{text}");
        assert!(
            text.contains("ExecuteCommandLists about 50 in the window (900 while sampled)"),
            "{text}"
        );
        assert!(
            text.contains("window: running 16.7% (title 16.7, ours 0.0, system 0.0, unix 0.0), waiting 66.7%, I/O 0.0%, not looked at 16.7%, not sampled 0.0%; 110 samples (50 running, 10 waiting, 0 I/O, 50 not looked at)"),
            "{text}"
        );
        assert!(
            text.contains(
                "timeline |TTTTTTTTTT----------------------------------------xxxxxxxxxx|"
            ),
            "{text}"
        );
        assert!(
            text.contains(" 66.7%   200.0 ms  wait   ntdll.dll+0x1014 <- gdk-run.exe+0x123455 <- macbox-image-0123456789abcdef.dll+0x30000"),
            "{text}"
        );
        assert!(text.contains("unseen (not looked at)"), "{text}");
        // The worker: all of it ours, the sample before the window left out.
        assert!(
            text.contains("window: running 100.0% (title 0.0, ours 100.0,"),
            "{text}"
        );
        assert!(text.contains("300 samples (300 running"), "{text}");
        assert!(text.contains("\nthread 108 \"idle\""), "{text}");
        assert!(text.contains("waiting 100.0%"), "{text}");
        assert!(text.contains("samples: 411 of 3 threads"), "{text}");
    }

    #[test]
    fn a_sampler_that_stood_still_and_missing_samples_are_said() {
        let m = modules();
        let h = StallHeader {
            from_us: 1_000_000,
            to_us: 1_500_000,
            period_ms: 2.0,
            longest_gap_us: 450_000,
            kept_from_us: Some(1_200_000),
            ..StallHeader::default()
        };
        let text = render(&h, &m, &[], &[], &|at| m.place(at));
        assert!(text.contains("THE SAMPLER ITSELF STOOD STILL"), "{text}");
        assert!(
            text.contains("the window's first 200.0 ms are missing"),
            "{text}"
        );
        assert!(text.contains("(250 at one every 2 ms)"), "{text}");
    }
}
