//! mac: `MACBOX_DRAIN_BEFORE=<hash prefix>[,<hash prefix>...][:cut|:wait]`
//! (unset or empty: nothing changes) and `MACBOX_DRAIN_BEFORE_LOG=1` (log
//! only).
//!
//! What it does: when a list records an indirect dispatch of a compute
//! program whose shader hash starts with one of the prefixes, it records a
//! drain command just before that dispatch
//! ([`crate::metal::Stream::drain`]). The Metal bridge then ends its
//! encoders, commits the command buffer it is filling, and encodes the
//! dispatch and what follows in a new command buffer. `:cut` (the default)
//! goes on without waiting for the GPU; `:wait` also waits until the GPU has
//! finished the committed command buffer. It is meant for an indirect
//! dispatch whose group count is written by GPU work earlier in the same
//! command buffer (README 8.8).
//!
//! The idea and the shape of the bridge command follow WinMac's
//! `WINMAC_DRAIN_BEFORE` (<https://github.com/sahib453/WinMac>); the code was
//! written for this tree.
//!
//! Hashes are the 16-digit ones of `shader translated` lines (the first 16
//! hex digits of the BLAKE3 hash of the title's shader container). A prefix
//! is 4 to 16 hex digits. Which program to name depends on the title, so no
//! value ships with this repository (`docs/title-build-data.md`).
//!
//! Off, each indirect compute dispatch costs two cached loads (the rule and
//! the log switch). On, the frame line has `drain=[on hashes=...
//! n=<drains/frame> cut|wait ms=<CPU ms/frame in them> empty=<drains/frame
//! with nothing to commit>]`, plus `recorded=<drains/frame>` when fewer were
//! submitted than recorded. The library books a drain's residency commit
//! under its own path (`d` in `res=[...]`).
//!
//! `MACBOX_DRAIN_BEFORE_LOG=1`: once per frame line, the compute programs
//! that had indirect dispatches, with dispatches per frame and how many of
//! those had a count buffer: every program at [`FEW`] or fewer per frame
//! (the candidates for a cull dispatched once or twice a frame; at most
//! [`FEW_LISTED`]), then the [`TOP`] most dispatched others. Nothing else
//! changes, but each indirect compute dispatch then takes a lock and builds
//! a string: for finding the value, not for play.

// Lists reach it from the host build only.
#![cfg_attr(not(windows), allow(dead_code))]

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

const NAME: &str = "MACBOX_DRAIN_BEFORE";
const LOG_NAME: &str = "MACBOX_DRAIN_BEFORE_LOG";

/// Identification line: programs at this many dispatches per frame or
/// fewer are all listed (up to [`FEW_LISTED`]); of the others, the [`TOP`]
/// most dispatched.
const FEW: f64 = 4.0;
const FEW_LISTED: usize = 32;
const TOP: usize = 8;

/// The switch's value, parsed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Rule {
    /// Lower-case hex prefixes of shader hashes.
    prefixes: Vec<String>,
    /// `:wait`: the encoding waits for the committed command buffer.
    wait: bool,
}

impl Rule {
    /// Whether any of `hashes` starts with one of the prefixes.
    fn matches<'a>(&self, hashes: impl IntoIterator<Item = &'a str>) -> bool {
        hashes.into_iter().any(|h| self.prefixes.iter().any(|p| h.starts_with(p.as_str())))
    }
}

/// `value` as the switch reads it: the rule (`None`: off) and the entries it
/// left out (not 4 to 16 hex digits, or an unknown mode). An unknown mode
/// turns the switch off rather than guess between cut and wait.
fn parse(value: &str) -> (Option<Rule>, Vec<String>) {
    let value = value.trim();
    if value.is_empty() {
        return (None, Vec::new());
    }
    let (list, wait) = match value.rsplit_once(':') {
        None => (value, false),
        Some((list, mode)) => match mode.trim().to_ascii_lowercase().as_str() {
            "cut" | "" => (list, false),
            "wait" => (list, true),
            _ => return (None, vec![format!(":{mode}")]),
        },
    };
    let mut bad = Vec::new();
    let mut prefixes: Vec<String> = Vec::new();
    for entry in list.split(',').map(str::trim).filter(|e| !e.is_empty()) {
        if (4..=16).contains(&entry.len()) && entry.bytes().all(|b| b.is_ascii_hexdigit()) {
            let p = entry.to_ascii_lowercase();
            if !prefixes.contains(&p) {
                prefixes.push(p);
            }
        } else {
            bad.push(entry.to_owned());
        }
    }
    ((!prefixes.is_empty()).then_some(Rule { prefixes, wait }), bad)
}

/// The rule, read once.
fn rule() -> Option<&'static Rule> {
    static RULE: OnceLock<Option<Rule>> = OnceLock::new();
    RULE.get_or_init(|| {
        let value = std::env::var(NAME).unwrap_or_default();
        let (rule, bad) = parse(&value);
        if !bad.is_empty() {
            tracing::warn!(left_out = ?bad, "{NAME} expects <4-16 hex digits>[,...][:cut|:wait]; these were left out");
        }
        if let Some(r) = &rule {
            tracing::info!(
                programs = %r.prefixes.join(","),
                mode = if r.wait { "wait" } else { "cut" },
                "{NAME}: the command buffer is committed before each indirect dispatch of these compute programs"
            );
        }
        rule
    })
    .as_ref()
}

/// Whether the identification log is on, read once.
pub(crate) fn logging() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = crate::switch::on(LOG_NAME);
        if on {
            tracing::info!("{LOG_NAME}=1: the compute programs with indirect dispatches are logged at each frame line");
        }
        on
    })
}

/// Drains recorded and what the library said of them, since the last line.
static ASKED: AtomicU64 = AtomicU64::new(0);
static DONE: AtomicU64 = AtomicU64::new(0);
static EMPTY: AtomicU64 = AtomicU64::new(0);
static NS: AtomicU64 = AtomicU64::new(0);

/// For an indirect dispatch of a pipeline with shader hashes `hashes`
/// (asked only when the switch is on): `Some(wait)` when a drain goes in
/// front of it.
pub(crate) fn before<'a, I: IntoIterator<Item = &'a str>>(hashes: impl FnOnce() -> I) -> Option<bool> {
    let rule = rule()?;
    if !rule.matches(hashes()) {
        return None;
    }
    ASKED.fetch_add(1, Ordering::Relaxed);
    Some(rule.wait)
}

/// The library's counts from one submission (`SubmitArgs::drains`...).
pub(crate) fn note_bridge(drains: u64, empty: u64, ns: u64) {
    DONE.fetch_add(drains, Ordering::Relaxed);
    EMPTY.fetch_add(empty, Ordering::Relaxed);
    NS.fetch_add(ns, Ordering::Relaxed);
}

/// The library's counts so far (drains, of them empty, ns), not reset
/// (the GPU tests, `metal::tests::gpu_drain`).
#[cfg(all(test, macbox_dxc_metal))]
pub(crate) fn bridge_totals() -> [u64; 3] {
    [DONE.load(Ordering::Relaxed), EMPTY.load(Ordering::Relaxed), NS.load(Ordering::Relaxed)]
}

/// The frame line's `drain=[...]` over `frames` frames, and the counts
/// begin again; `None` when the switch is off.
pub(crate) fn window_text(frames: f64) -> Option<String> {
    let rule = rule()?;
    let frames = frames.max(1.0);
    let asked = ASKED.swap(0, Ordering::Relaxed);
    let done = DONE.swap(0, Ordering::Relaxed);
    let empty = EMPTY.swap(0, Ordering::Relaxed);
    let ns = NS.swap(0, Ordering::Relaxed);
    Some(text(rule, frames, asked, done, empty, ns))
}

fn text(rule: &Rule, frames: f64, asked: u64, done: u64, empty: u64, ns: u64) -> String {
    let mut s = format!(
        "[on hashes={} n={:.1} {} ms={:.2} empty={:.1}",
        rule.prefixes.join(","),
        done as f64 / frames,
        if rule.wait { "wait" } else { "cut" },
        ns as f64 / 1e6 / frames,
        empty as f64 / frames,
    );
    // Recorded and not (yet) submitted: lists recorded and dropped, or
    // submitted in the next window.
    if asked != done {
        s.push_str(&format!(" recorded={:.1}", asked as f64 / frames));
    }
    s.push(']');
    s
}

/// Indirect compute dispatches by program since the last line
/// (`MACBOX_DRAIN_BEFORE_LOG=1`): shader hashes -> [dispatches, of them with
/// a count buffer].
static SEEN: Mutex<Option<HashMap<String, [u64; 2]>>> = Mutex::new(None);

/// An indirect compute dispatch recorded (only with the log on); `hashes`
/// names its pipeline.
pub(crate) fn note_indirect<'a>(hashes: impl IntoIterator<Item = &'a str>, counted: bool) {
    let key = hashes.into_iter().collect::<Vec<_>>().join("+");
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    let n = seen.get_or_insert_with(HashMap::new).entry(key).or_default();
    n[0] += 1;
    n[1] += u64::from(counted);
}

/// The identification line over `frames` frames (nothing with the log off).
pub(crate) fn log(frames: f64) {
    if !logging() {
        return;
    }
    let seen = SEEN.lock().unwrap_or_else(|e| e.into_inner()).take().unwrap_or_default();
    tracing::info!("{}", log_line(&seen, frames));
}

fn log_line(seen: &HashMap<String, [u64; 2]>, frames: f64) -> String {
    let frames = frames.max(1.0);
    let total: u64 = seen.values().map(|[n, _]| n).sum();
    let mut by: Vec<(&String, &[u64; 2])> = seen.iter().collect();
    by.sort_unstable_by(|a, b| b.1[0].cmp(&a.1[0]).then_with(|| a.0.cmp(b.0)));
    let entry = |(h, [n, c]): &(&String, &[u64; 2])| format!("{h} {:.1} (counted {:.1})", *n as f64 / frames, *c as f64 / frames);
    let (few, most): (Vec<_>, Vec<_>) = by.iter().partition(|(_, [n, _])| *n as f64 / frames <= FEW);
    let mut few_text = few.iter().take(FEW_LISTED).map(entry).collect::<Vec<_>>().join(", ");
    if few.len() > FEW_LISTED {
        few_text.push_str(&format!(", +{} more", few.len() - FEW_LISTED));
    }
    let mut most_text = most.iter().take(TOP).map(entry).collect::<Vec<_>>().join(", ");
    if most.len() > TOP {
        most_text.push_str(&format!(", +{} more", most.len() - TOP));
    }
    format!(
        "{LOG_NAME}: {:.1} indirect compute dispatches/frame from {} programs; at most {FEW} per frame: [{few_text}]; most dispatched: [{most_text}]",
        total as f64 / frames,
        seen.len()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(prefixes: &[&str], wait: bool) -> Option<Rule> {
        Some(Rule { prefixes: prefixes.iter().map(|p| (*p).to_owned()).collect(), wait })
    }

    #[test]
    fn unset_or_empty_is_off() {
        assert_eq!(parse(""), (None, vec![]));
        assert_eq!(parse("  "), (None, vec![]));
        assert_eq!(parse(":cut"), (None, vec![]));
        assert_eq!(parse(","), (None, vec![]));
    }

    #[test]
    fn cut_is_the_default_and_wait_is_asked_for() {
        assert_eq!(parse("0123abcd"), (rule(&["0123abcd"], false), vec![]));
        assert_eq!(parse("0123abcd:cut"), (rule(&["0123abcd"], false), vec![]));
        assert_eq!(parse("0123abcd:wait"), (rule(&["0123abcd"], true), vec![]));
        assert_eq!(parse(" 0123ABCD : WAIT "), (rule(&["0123abcd"], true), vec![]));
        assert_eq!(parse("0123abcd:"), (rule(&["0123abcd"], false), vec![]));
    }

    // Full 16-digit hashes here are the policy's patterned test values
    // (xtask/src/policy.rs: no fingerprint-shaped strings in sources).
    #[test]
    fn several_prefixes_and_full_hashes() {
        assert_eq!(
            parse("0123abcd, 0123456789ABCDEF,89abcdef,0123abcd:cut"),
            (rule(&["0123abcd", "0123456789abcdef", "89abcdef"], false), vec![])
        );
    }

    #[test]
    fn bad_entries_are_left_out_and_a_bad_mode_turns_it_off() {
        assert_eq!(parse("012,0123abcd"), (rule(&["0123abcd"], false), vec!["012".to_owned()]));
        assert_eq!(parse("xyz12345,0123456789abcdef01"), (None, vec!["xyz12345".to_owned(), "0123456789abcdef01".to_owned()]));
        assert_eq!(parse("0123abcd:sometimes"), (None, vec![":sometimes".to_owned()]));
    }

    #[test]
    fn prefixes_match_the_start_of_any_shader_hash() {
        let r = parse("01234567,fedc").0.unwrap();
        assert!(r.matches(["0123456789abcdef"]));
        assert!(r.matches(["0011223344556677", "fedcba9876543210"]));
        assert!(!r.matches(["8899aabbccddeeff"]));
        assert!(!r.matches(["00123456"]));
        assert!(!r.matches(std::iter::empty::<&str>()));
        // A full hash matches itself only.
        let r = parse("0123456789abcdef").0.unwrap();
        assert!(r.matches(["0123456789abcdef"]));
        let next = "0123456789abcdef".replace('f', "e");
        assert!(!r.matches([next.as_str()]));
    }

    #[test]
    fn the_frame_line_field() {
        let r = parse("0123abcd").0.unwrap();
        assert_eq!(text(&r, 2.0, 6, 6, 2, 3_000_000), "[on hashes=0123abcd n=3.0 cut ms=1.50 empty=1.0]");
        let r = parse("0123abcd,89abcdef:wait").0.unwrap();
        assert_eq!(
            text(&r, 4.0, 8, 4, 0, 0),
            "[on hashes=0123abcd,89abcdef n=1.0 wait ms=0.00 empty=0.0 recorded=2.0]"
        );
    }

    #[test]
    fn the_identification_line_lists_the_rarely_dispatched_apart() {
        let mut seen = HashMap::new();
        seen.insert("8899aabbccddeeff".to_owned(), [10, 0]);
        seen.insert("0123456789abcdef".to_owned(), [40, 40]);
        seen.insert("fedcba9876543210".to_owned(), [900, 0]);
        let line = log_line(&seen, 10.0);
        assert!(line.contains("95.0 indirect compute dispatches/frame from 3 programs"), "{line}");
        assert!(
            line.ends_with(
                "at most 4 per frame: [0123456789abcdef 4.0 (counted 4.0), 8899aabbccddeeff 1.0 (counted 0.0)]; \
                 most dispatched: [fedcba9876543210 90.0 (counted 0.0)]"
            ),
            "{line}"
        );
        // Past the caps, the rest is counted.
        let many: HashMap<String, [u64; 2]> = (0..40u64).map(|i| (format!("{i:04x}"), [1 + i % 2, 0])).collect();
        let line = log_line(&many, 1.0);
        assert!(line.contains(", +8 more]; most dispatched: []"), "{line}");
    }
}
