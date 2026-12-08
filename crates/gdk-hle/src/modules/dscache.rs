//! mac: an in-memory cache of decoded DirectStorage results
//! (`modules::dstorage`), `MACBOX_DSTORAGE_MEMCACHE=1` (off by default):
//! BCPack results, and with `MACBOX_DSTORAGE_MEMCACHE_ZLIB=1` too (off by
//! default; needs the first) zlib-only ones.
//!
//! A title asks for the same data from the same file many times in a run
//! (measured: 86% of 54,327 BCPack requests in 7 minutes repeat one of
//! 7,533 keys; 77% of 849,181 zlib-only requests in 6 minutes repeat one of
//! 198,152; no key ever produced different bytes). The first request of a
//! key decodes (or inflates) as always and a copy of its result is kept; a
//! later one copies those bytes into its destination instead of reading and
//! decoding its source, through the same destination path as a decode (so
//! page windows, write guards, write reports and completion are the same).
//!
//! - Only requests that read a file and unpack BCPack (with or without
//!   zlib before it), or with `MACBOX_DSTORAGE_MEMCACHE_ZLIB=1` only
//!   inflate zlib, are looked up; memory sources, plain (uncompressed)
//!   requests, failed requests and zlib streams that end short of their
//!   destination are never kept or served.
//! - The key ([`Key`]) is everything that decides the bytes: the file
//!   (normalised path, size and modification time read once when the title
//!   opened it), the offset, the source size, the intermediate size (with
//!   zlib; the title leaves it 0 for zlib-only requests), the destination
//!   size, the decode option bits (zlib and the BC format number: a
//!   zlib-only key has the BC bits 0, a BCPack key never does, so the kinds
//!   never share a key), and an identity of the BCPack tables in use
//!   (`MACBOX_BCPACK_TABLES` can swap them; 0 for zlib-only keys).
//! - `MACBOX_DSTORAGE_MEMCACHE_MB` (default 4096, or 2048 with zlib-only
//!   caching on; clamped to 64..=16384): the cap, by bytes of results (as
//!   allocated) plus each entry's bookkeeping ([`ENTRY_OVERHEAD`], from the
//!   layout of the map's and the order's nodes). Without zlib-only caching
//!   BCPack's; with it the zlib-only results' (BCPack has its own budget,
//!   below), or both kinds' with `MACBOX_DSTORAGE_MEMCACHE_BCPACK_MB=0`.
//! - `MACBOX_DSTORAGE_MEMCACHE_ADMIT=<n>` (default 2 with zlib-only caching
//!   on, else 1; clamped to 1..=8): a miss's result is kept only at the
//!   n-th request of its key; an earlier miss only notes the key in its
//!   shard's seen filter ([`Seen`]). 1 keeps every result on first sight
//!   (the behaviour before admission). With zlib-only caching on it is
//!   the zlib-only requests' (BCPack's: `..._BCPACK_ADMIT`). Why: a run's
//!   zlib-only requests bring up to 1.8 GiB of new results per 10 s while
//!   the world loads, most never asked for again; kept on first sight they
//!   filled a 6 GiB cap in 90 s (replayed offline over a recorded
//!   session: 5.7 GiB at 90 s; with admission 2 and cap 2048, 1.7 GiB). BCPack
//!   does not need it (under 1 GiB after 9 minutes) and loses by it (hits
//!   87% -> 78%, worker time saved 80% -> 67%).
//! - `MACBOX_DSTORAGE_MEMCACHE_RAMP_MB_S=<MiB>` (default 32; 0: off; at
//!   most 65536): a growth brake apart from the cap: an admitted miss is
//!   not kept if that would take the bytes of results kept in the current
//!   second (whole seconds of the cache's clock, one counter for the
//!   cache) past this; a result larger than it is never kept. It bounds
//!   growth while the world loads (at most twice the ramp in any second
//!   across a second's boundary) even when admission lets a burst through.
//!   With zlib-only caching on only zlib-only results count against it
//!   (BCPack's: `..._BCPACK_RAMP=1`).
//! - With zlib-only caching on, BCPack's own settings (without it they do
//!   nothing: BCPack is the cache, as above):
//!   `MACBOX_DSTORAGE_MEMCACHE_BCPACK_MB` (default 1024; clamped to
//!   64..=16384; 0: no budget of its own, both kinds share the one cap, as
//!   before these): BCPack's results are kept in a budget of their own,
//!   its own shards and cap, so zlib-only results never evict them and
//!   they never evict zlib-only ones. `MACBOX_DSTORAGE_MEMCACHE_BCPACK_ADMIT`
//!   (default 1; 1..=8): their admission. `MACBOX_DSTORAGE_MEMCACHE_BCPACK_RAMP=1`
//!   (default off): their kept bytes count against the growth brake too.
//!   Why: with one cap, admission 2 and the brake for both, BCPack hit 61%
//!   in one recorded session (87% alone), a 608 ms frame decoding 107
//!   BCPack results the cache had seen but did not hold; replayed offline
//!   over another session's request log: BCPack hits 66.9% -> 87.3%,
//!   zlib-only 52.9% -> 54.4%, resident at most 2048 + 1024 MiB, the
//!   largest rise over 10 s 325 -> 406 MiB. `..._BCPACK_MB=0
//!   ..._BCPACK_ADMIT=2 ..._BCPACK_RAMP=1` is the policy before them.
//!   Worst case resident: both caps (3 GiB charged at the defaults), the
//!   seen filters (34 MiB; 4.3 MiB more for BCPack's own with its
//!   admission above 1), and per worker in flight one result copied for
//!   keeping and one evicted result a hit still copies from.
//! - `MACBOX_DSTORAGE_MEMCACHE_MIN=<bytes>` (default 0): results smaller
//!   than that are not looked up or kept (both kinds).
//! - `MACBOX_DSTORAGE_MEMCACHE_CHECK=1`: a hit is decoded (inflated) anyway
//!   and those bytes are delivered; they are compared with the cached ones
//!   and a difference is counted and logged (warn, with the key), and the
//!   entry dropped.
//!
//! Sharded (each budget apart): [`shards_for`] its cap (32 from 4 GiB, fewer below so a shard
//! holds at least 128 MiB), by a hash of the key, each with its own mutex,
//! map, recency order and an equal share of the cap. Eviction is least
//! recently used within a shard (not across the cache: a shard evicts its
//! own oldest while another may hold older results, and a result larger
//! than a shard's share is never kept). A lock is held only to look up, add
//! or drop entries; results are shared `Arc<[u8]>`, copied out without it;
//! evicted results and an outgrown table are freed after it is let go, and
//! a table is grown outside it (only the entries are moved under it).
//!
//! The seen filter: per shard two generations of a map from a key's 64-bit
//! fingerprint ([`Key::fingerprint`]) to how often it was asked, the newer
//! one taking new keys; when it holds its shard's share of [`FILTER_KEYS`]
//! the older one is cleared and they swap. So the last 0.9 to 1.8 million
//! keys are remembered (a run asks for some 206,000 in 9 minutes), in a
//! fixed 34 MiB (two generations of 2^20 buckets of 17 bytes over all
//! shards; allocated when the cache starts with admission on, not charged
//! against the cap). BCPack's own budget, with its admission above 1, has
//! its own of [`BCPACK_FILTER_KEYS`] (4.3 MiB). Two keys with one fingerprint in a shard (some 10^-9
//! for a run's keys) make the second's first sight count as its second:
//! that result is kept on first sight, as without admission (harmless); a
//! key forgotten by a rotation waits for its n-th sight again (one more miss).
//!
//! Off: no file metadata at open, no allocation, one relaxed load per
//! request. On: counters in `gdk_gpu::diag_ds::CACHE` (the 5-second
//! "metal diag timers" line's `cache=[...]`, per kind, with `first_sight=`,
//! `ramp_skipped=` and the filter's `seen_keys=`; with zlib-only caching
//! `zlib_evicted_bytes=` and `zlib_resident_bytes=` last, their share of
//! `evicted_bytes=` and `resident_bytes=`, both kinds') and an info line
//! every minute.
#![cfg_attr(not(windows), allow(dead_code))]

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::hash::{BuildHasherDefault, Hash, Hasher};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use gdk_gpu::diag_ds::{self, CacheCounters};

/// `MACBOX_DSTORAGE_MEMCACHE_MB` when unset or not a number.
pub(crate) const DEFAULT_MB: u64 = 4096;
/// The same with zlib-only requests cached too (`MACBOX_DSTORAGE_MEMCACHE_ZLIB=1`).
pub(crate) const DEFAULT_MB_ZLIB: u64 = 2048;
/// `MACBOX_DSTORAGE_MEMCACHE_ADMIT` when unset: kept on first sight.
pub(crate) const DEFAULT_ADMIT: u8 = 1;
/// The same with zlib-only requests cached too: kept at the second request.
pub(crate) const DEFAULT_ADMIT_ZLIB: u8 = 2;
/// What `MACBOX_DSTORAGE_MEMCACHE_ADMIT` is clamped to.
pub(crate) const ADMIT_RANGE: std::ops::RangeInclusive<u8> = 1..=8;
/// `MACBOX_DSTORAGE_MEMCACHE_RAMP_MB_S` when unset or not a number.
pub(crate) const DEFAULT_RAMP_MB_S: u64 = 32;
/// The most `MACBOX_DSTORAGE_MEMCACHE_RAMP_MB_S` is taken as.
pub(crate) const RAMP_MAX_MB_S: u64 = 65536;
/// Keys a generation of the seen filter holds over all shards (each shard
/// its share): 2^20 buckets' worth at hashbrown's 7/8 load, so a shard's
/// table, made that large at the start, never grows.
pub(crate) const FILTER_KEYS: usize = 917_504;
/// `MACBOX_DSTORAGE_MEMCACHE_BCPACK_MB` when unset or not a number (with
/// zlib-only caching on): BCPack's own budget.
pub(crate) const DEFAULT_BCPACK_MB: u64 = 1024;
/// `MACBOX_DSTORAGE_MEMCACHE_BCPACK_ADMIT` when unset (with zlib-only
/// caching on): kept on first sight.
pub(crate) const DEFAULT_BCPACK_ADMIT: u8 = 1;
/// Keys a generation of BCPack's own budget's seen filter holds (its
/// admission above 1): an eighth of [`FILTER_KEYS`] (a run asks for some
/// 8,000 BCPack keys in 9 minutes); 2^14 buckets per shard at 1024 MiB.
pub(crate) const BCPACK_FILTER_KEYS: usize = FILTER_KEYS / 8;
/// What `MACBOX_DSTORAGE_MEMCACHE_MB` is clamped to.
pub(crate) const MB_RANGE: std::ops::RangeInclusive<u64> = 64..=16384;
/// The most shards.
pub(crate) const SHARDS: usize = 32;
/// The least a shard may hold, so a large result fits (fewer shards below
/// [`SHARDS`] times this).
const SHARD_MIN: usize = 128 << 20;
/// The decode option bits of BCPack (the BC format number); 0 in a
/// zlib-only key.
const BCPACK_BITS: u64 = 0xf << 1;

/// 0: not asked yet; 1: off; 2: on.
static STATE: AtomicU8 = AtomicU8::new(0);
static CACHE: OnceLock<Option<Cache>> = OnceLock::new();

/// Whether the cache is on (one relaxed load once asked).
#[inline]
pub(crate) fn on() -> bool {
    match STATE.load(Relaxed) {
        0 => init(),
        s => s == 2,
    }
}

/// The process's cache, if on.
#[inline]
pub(crate) fn cache() -> Option<&'static Cache> {
    if on() { CACHE.get()?.as_ref() } else { None }
}

#[cold]
fn init() -> bool {
    let on = CACHE
        .get_or_init(|| {
            let set = |name| std::env::var_os(name).is_some_and(|v| v == "1");
            // Tests run with it on (zlib-only requests too), so the request
            // tests go through it.
            let zlib = set("MACBOX_DSTORAGE_MEMCACHE_ZLIB") || cfg!(test);
            if !set("MACBOX_DSTORAGE_MEMCACHE") && !cfg!(test) {
                if zlib {
                    tracing::warn!("MACBOX_DSTORAGE_MEMCACHE_ZLIB=1 needs MACBOX_DSTORAGE_MEMCACHE=1; nothing is cached");
                }
                return None;
            }
            let asked = std::env::var("MACBOX_DSTORAGE_MEMCACHE_MB").ok();
            let mb = if cfg!(test) { MB_RANGE.start().to_owned() } else { cap_mb(asked.as_deref(), zlib) };
            let asked_min = std::env::var("MACBOX_DSTORAGE_MEMCACHE_MIN").ok();
            let min = if cfg!(test) { 0 } else { min_bytes(asked_min.as_deref()) };
            let check = set("MACBOX_DSTORAGE_MEMCACHE_CHECK");
            // Tests take the defaults (with zlib: admission 2).
            let asked_admit = std::env::var("MACBOX_DSTORAGE_MEMCACHE_ADMIT").ok().filter(|_| !cfg!(test));
            let admit = admit_n(asked_admit.as_deref(), zlib);
            let asked_ramp = std::env::var("MACBOX_DSTORAGE_MEMCACHE_RAMP_MB_S").ok().filter(|_| !cfg!(test));
            let ramp = ramp_mb_s(asked_ramp.as_deref());
            // BCPack's own settings (with zlib-only caching; tests: their
            // defaults, the budget as small as the cap).
            let env = |name| std::env::var(name).ok().filter(|_| !cfg!(test));
            let asked_bcpack_mb = env("MACBOX_DSTORAGE_MEMCACHE_BCPACK_MB");
            let asked_bcpack_admit = env("MACBOX_DSTORAGE_MEMCACHE_BCPACK_ADMIT");
            let asked_bcpack_ramp = env("MACBOX_DSTORAGE_MEMCACHE_BCPACK_RAMP");
            if !zlib && (asked_bcpack_mb.is_some() || asked_bcpack_admit.is_some() || asked_bcpack_ramp.is_some()) {
                tracing::warn!("MACBOX_DSTORAGE_MEMCACHE_BCPACK_* do nothing without MACBOX_DSTORAGE_MEMCACHE_ZLIB=1");
            }
            let bcpack = bcpack_settings(
                zlib,
                if cfg!(test) { Some("64") } else { asked_bcpack_mb.as_deref() },
                asked_bcpack_admit.as_deref(),
                asked_bcpack_ramp.as_deref() == Some("1"),
                admit,
            );
            let cap = (mb << 20) as usize;
            tracing::info!(
                cap_mb = mb,
                asked_mb = asked.as_deref().unwrap_or("-"),
                shards = shards_for(cap),
                min_bytes = min,
                entry_overhead = ENTRY_OVERHEAD,
                admit,
                ramp_mb_s = ramp,
                filter_keys = if admit > 1 { FILTER_KEYS } else { 0 },
                zlib,
                check,
                bcpack_mb = bcpack.mb,
                bcpack_shards = if bcpack.mb > 0 { shards_for((bcpack.mb << 20) as usize) } else { 0 },
                bcpack_admit = bcpack.admit,
                bcpack_ramp = bcpack.ramp,
                "MACBOX_DSTORAGE_MEMCACHE=1: decoded BCPack results{} are kept in memory and served from there{}{}",
                if zlib { " and inflated zlib-only results (MACBOX_DSTORAGE_MEMCACHE_ZLIB=1)" } else { "" },
                match (zlib, bcpack.mb) {
                    (false, _) => "",
                    (true, 0) => " (one cap for both kinds: MACBOX_DSTORAGE_MEMCACHE_BCPACK_MB=0)",
                    (true, _) => " (BCPack in a budget of its own: bcpack_mb)",
                },
                if check { " (MACBOX_DSTORAGE_MEMCACHE_CHECK=1: hits decoded anyway, compared, the decode delivered)" } else { "" }
            );
            diag_ds::CACHE.turn_on();
            if zlib {
                diag_ds::CACHE.turn_on_zlib();
            }
            Some(Cache::configured(cap, check, &diag_ds::CACHE, zlib, min, admit, ramp << 20, bcpack))
        })
        .is_some();
    STATE.store(if on { 2 } else { 1 }, Relaxed);
    on
}

/// Whether zlib-only requests are cached (`MACBOX_DSTORAGE_MEMCACHE_ZLIB=1`
/// with the cache on).
#[inline]
pub(crate) fn zlib_on() -> bool {
    cache().is_some_and(Cache::zlib)
}

/// The cap in MiB from `MACBOX_DSTORAGE_MEMCACHE_MB`: [`DEFAULT_MB`] (with
/// zlib-only requests cached too, [`DEFAULT_MB_ZLIB`]) when unset or not a
/// whole number, else clamped to [`MB_RANGE`].
pub(crate) fn cap_mb(asked: Option<&str>, zlib: bool) -> u64 {
    let default = if zlib { DEFAULT_MB_ZLIB } else { DEFAULT_MB };
    match asked.map(|v| v.trim().parse::<u64>()) {
        None => default,
        Some(Ok(mb)) => mb.clamp(*MB_RANGE.start(), *MB_RANGE.end()),
        Some(Err(_)) => {
            tracing::warn!(asked, default, "MACBOX_DSTORAGE_MEMCACHE_MB is not a whole number of MiB");
            default
        }
    }
}

/// The smallest result kept, from `MACBOX_DSTORAGE_MEMCACHE_MIN` (bytes; 0
/// when unset or not a whole number).
pub(crate) fn min_bytes(asked: Option<&str>) -> usize {
    match asked.map(|v| v.trim().parse::<usize>()) {
        None => 0,
        Some(Ok(n)) => n,
        Some(Err(_)) => {
            tracing::warn!(asked, "MACBOX_DSTORAGE_MEMCACHE_MIN is not a whole number of bytes; every size is kept");
            0
        }
    }
}

/// How many requests of a key its result is kept at, from
/// `MACBOX_DSTORAGE_MEMCACHE_ADMIT`: [`DEFAULT_ADMIT`] (with zlib-only
/// requests cached too, [`DEFAULT_ADMIT_ZLIB`]) when unset or not a whole
/// number, else clamped to [`ADMIT_RANGE`].
pub(crate) fn admit_n(asked: Option<&str>, zlib: bool) -> u8 {
    let default = if zlib { DEFAULT_ADMIT_ZLIB } else { DEFAULT_ADMIT };
    match asked.map(|v| v.trim().parse::<u64>()) {
        None => default,
        Some(Ok(n)) => n.clamp(u64::from(*ADMIT_RANGE.start()), u64::from(*ADMIT_RANGE.end())) as u8,
        Some(Err(_)) => {
            tracing::warn!(asked, default, "MACBOX_DSTORAGE_MEMCACHE_ADMIT is not a whole number");
            default
        }
    }
}

/// The growth brake in MiB per second from
/// `MACBOX_DSTORAGE_MEMCACHE_RAMP_MB_S`: [`DEFAULT_RAMP_MB_S`] when unset
/// or not a whole number, else at most [`RAMP_MAX_MB_S`]; 0 is off.
pub(crate) fn ramp_mb_s(asked: Option<&str>) -> u64 {
    match asked.map(|v| v.trim().parse::<u64>()) {
        None => DEFAULT_RAMP_MB_S,
        Some(Ok(n)) => n.min(RAMP_MAX_MB_S),
        Some(Err(_)) => {
            tracing::warn!(asked, default = DEFAULT_RAMP_MB_S, "MACBOX_DSTORAGE_MEMCACHE_RAMP_MB_S is not a whole number of MiB");
            DEFAULT_RAMP_MB_S
        }
    }
}

/// BCPack's own settings ([`bcpack_settings`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BcpackSettings {
    /// Its own budget in MiB; 0: none, it shares the one cap.
    pub(crate) mb: u64,
    /// Its admission.
    pub(crate) admit: u8,
    /// Whether its kept bytes count against the growth brake.
    pub(crate) ramp: bool,
}

/// BCPack's settings. With zlib-only caching (`zlib`): from
/// `MACBOX_DSTORAGE_MEMCACHE_BCPACK_MB` (`asked_mb`: [`DEFAULT_BCPACK_MB`]
/// when unset or not a whole number, 0 kept, else clamped to [`MB_RANGE`]),
/// `..._BCPACK_ADMIT` (`asked_admit`: [`DEFAULT_BCPACK_ADMIT`] when unset
/// or not a whole number, else clamped to [`ADMIT_RANGE`]) and
/// `..._BCPACK_RAMP=1` (`ramp`). Without it as before they existed: no
/// budget of its own, the cache's admission (`admit`), under the brake.
pub(crate) fn bcpack_settings(zlib: bool, asked_mb: Option<&str>, asked_admit: Option<&str>, ramp: bool, admit: u8) -> BcpackSettings {
    if !zlib {
        return BcpackSettings { mb: 0, admit, ramp: true };
    }
    let mb = match asked_mb.map(|v| v.trim().parse::<u64>()) {
        None => DEFAULT_BCPACK_MB,
        Some(Ok(0)) => 0,
        Some(Ok(mb)) => mb.clamp(*MB_RANGE.start(), *MB_RANGE.end()),
        Some(Err(_)) => {
            tracing::warn!(asked = asked_mb, default = DEFAULT_BCPACK_MB, "MACBOX_DSTORAGE_MEMCACHE_BCPACK_MB is not a whole number of MiB");
            DEFAULT_BCPACK_MB
        }
    };
    let admit = match asked_admit.map(|v| v.trim().parse::<u64>()) {
        None => DEFAULT_BCPACK_ADMIT,
        Some(Ok(n)) => n.clamp(u64::from(*ADMIT_RANGE.start()), u64::from(*ADMIT_RANGE.end())) as u8,
        Some(Err(_)) => {
            tracing::warn!(asked = asked_admit, default = DEFAULT_BCPACK_ADMIT, "MACBOX_DSTORAGE_MEMCACHE_BCPACK_ADMIT is not a whole number");
            DEFAULT_BCPACK_ADMIT
        }
    };
    BcpackSettings { mb, admit, ramp }
}

/// How many shards a cache of `cap` bytes has: [`SHARDS`], or a smaller
/// power of two so each holds at least [`SHARD_MIN`] (1 below that).
pub(crate) fn shards_for(cap: usize) -> usize {
    let n = (cap / SHARD_MIN).clamp(1, SHARDS);
    1 << n.ilog2()
}

/// A source file as the cache knows it: the title's path, normalised
/// ([`normalise`]), with its size and modification time as read once when
/// the title opened it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FileId {
    path: Arc<str>,
    /// The normalised path's hash (FNV-1a), hashed in its place.
    path_hash: u64,
    size: u64,
    mtime: u64,
}

impl FileId {
    pub(crate) fn new(path: &str, size: u64, mtime: u64) -> FileId {
        let path = normalise(path);
        FileId { path_hash: diag_ds::path_hash(&path), path: path.into(), size, mtime }
    }
}

impl Hash for FileId {
    /// The path's hash rather than the path (equal paths, equal hashes).
    fn hash<H: Hasher>(&self, h: &mut H) {
        (self.path_hash, self.size, self.mtime).hash(h);
    }
}

/// A path as one spelling of a file: lower case, `/` as `\`, without a
/// leading `\\?\` or `\??\`, runs of `\` as one. `.` and `..` are left as
/// they are (two spellings of one file only cost a second entry).
pub(crate) fn normalise(path: &str) -> String {
    let path = path.replace('/', "\\");
    let path = path.strip_prefix("\\\\?\\").or_else(|| path.strip_prefix("\\??\\")).unwrap_or(&path);
    let mut out = String::with_capacity(path.len());
    for c in path.chars().flat_map(char::to_lowercase) {
        if !(c == '\\' && out.ends_with('\\')) {
            out.push(c);
        }
    }
    out
}

/// Everything that decides a request's decoded bytes (not where they go).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Key {
    file: FileId,
    offset: u64,
    source: u32,
    /// The size between zlib and BCPack; 0 without zlib (unused then).
    intermediate: u32,
    destination: u32,
    /// The decode option bits (zlib, the BC format number).
    options: u64,
    /// An identity of the BCPack tables in use (0 for a zlib-only key).
    tables: u64,
}

impl Key {
    /// The caller passes `intermediate` only with zlib (else 0) and only
    /// the option bits that change the bytes.
    pub(crate) fn new(
        file: &FileId,
        offset: u64,
        source: u32,
        intermediate: u32,
        destination: u32,
        options: u64,
        tables: u64,
    ) -> Key {
        Key { file: file.clone(), offset, source, intermediate, destination, options, tables }
    }

    /// A zlib-only request's key (no BC format number), else BCPack's.
    pub(crate) fn zlib(&self) -> bool {
        self.options & BCPACK_BITS == 0
    }

    /// The kind's counter `i` (`gdk_gpu::diag_ds::CACHE_*`).
    pub(crate) fn counter(&self, i: usize) -> usize {
        diag_ds::cache_kind(i, self.zlib())
    }

    /// Which shard of `n` (a power of two) holds it: a mix of the fields
    /// most keys differ in (splitmix64's finaliser).
    fn shard(&self, n: usize) -> usize {
        let mut h = self.file.path_hash ^ self.offset.rotate_left(17);
        h ^= u64::from(self.source) << 32 | u64::from(self.destination);
        h ^= self.options.rotate_left(48) ^ u64::from(self.intermediate).rotate_left(24);
        h = (h ^ (h >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        h = (h ^ (h >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        h ^= h >> 31;
        (h as usize) & (n - 1)
    }

    /// A 64-bit hash of every field (the seen filter's entry): each folded
    /// in through splitmix64's finaliser.
    pub(crate) fn fingerprint(&self) -> u64 {
        let fields = [
            self.file.path_hash,
            self.file.size,
            self.file.mtime,
            self.offset,
            u64::from(self.source) << 32 | u64::from(self.destination),
            u64::from(self.intermediate),
            self.options,
            self.tables,
        ];
        fields.into_iter().fold(0x9e37_79b9_7f4a_7c15, |h, v| {
            let mut h = (h ^ v).wrapping_add(0x9e37_79b9_7f4a_7c15);
            h = (h ^ (h >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            h = (h ^ (h >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            h ^ (h >> 31)
        })
    }
}

impl fmt::Display for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} (size {}, mtime {}) @{} source {} intermediate {} destination {} options {:#x} tables {:016x}",
            self.file.path,
            self.file.size,
            self.file.mtime,
            self.offset,
            self.source,
            self.intermediate,
            self.destination,
            self.options,
            self.tables
        )
    }
}

struct Entry {
    bytes: Arc<[u8]>,
    used: u64,
}

/// The seen filter's hasher: its keys are fingerprints already
/// ([`Key::fingerprint`]), taken as their own hash.
#[derive(Default)]
struct Fingerprinted(u64);

impl Hasher for Fingerprinted {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = self.0.rotate_left(8) ^ u64::from(b);
        }
    }

    fn write_u64(&mut self, v: u64) {
        self.0 = v;
    }
}

type SeenMap = HashMap<u64, u8, BuildHasherDefault<Fingerprinted>>;

/// A shard's seen filter (`MACBOX_DSTORAGE_MEMCACHE_ADMIT` above 1): how
/// often each key was asked for, by fingerprint, in two generations; new
/// keys go to the newer one, and when it holds `per_gen` the older one is
/// cleared and they swap. Both tables are made that large at the start
/// (never grown, so never rehashed under the lock); empty with admission off.
#[derive(Default)]
struct Seen {
    newer: SeenMap,
    older: SeenMap,
    per_gen: usize,
}

impl Seen {
    fn new(per_gen: usize) -> Seen {
        let map = || SeenMap::with_capacity_and_hasher(per_gen, Default::default());
        Seen { newer: map(), older: map(), per_gen: per_gen.max(1) }
    }

    /// Notes a request of the key with fingerprint `fp`: how often it has
    /// been asked for now (this one too, as far as the filter remembers;
    /// at most 255), and how many entries the filter gained (0 or 1: a key
    /// the older generation knows is copied to the newer one with its
    /// count) and lost (a cleared generation).
    fn note(&mut self, fp: u64) -> (u8, u64, u64) {
        if let Some(n) = self.newer.get_mut(&fp) {
            *n = n.saturating_add(1);
            return (*n, 0, 0);
        }
        let n = self.older.get(&fp).map_or(1, |n| n.saturating_add(1));
        self.newer.insert(fp, n);
        let mut dropped = 0;
        if self.newer.len() >= self.per_gen {
            dropped = self.older.len() as u64;
            self.older.clear();
            std::mem::swap(&mut self.newer, &mut self.older);
        }
        (n, 1, dropped)
    }

    /// Whether its tables were made ([`Seen::new`]).
    fn on(&self) -> bool {
        self.per_gen > 0
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.newer.len() + self.older.len()
    }
}

/// The growth brake (`MACBOX_DSTORAGE_MEMCACHE_RAMP_MB_S`): bytes kept in
/// the current second, for the whole cache, in one atomic: the second
/// (24 bits: 194 days) above the bytes (40 bits).
struct Ramp {
    /// Bytes per second; 0: off.
    limit: u64,
    state: AtomicU64,
}

const RAMP_BYTES: u64 = (1 << 40) - 1;

impl Ramp {
    fn new(limit: u64) -> Ramp {
        Ramp { limit: limit.min(RAMP_MAX_MB_S << 20), state: AtomicU64::new(0) }
    }

    /// Whether `n` more bytes may be kept in second `sec` of the cache's
    /// clock (counted if so): the bytes kept in that second stay within
    /// the limit. A worker whose clock reading is a second behind the last
    /// one counted counts into that later second.
    fn take(&self, n: u64, sec: u64) -> bool {
        if self.limit == 0 {
            return true;
        }
        if n > self.limit {
            return false;
        }
        let sec = sec & 0xff_ffff;
        let mut cur = self.state.load(Relaxed);
        loop {
            let (at, used) = if sec > cur >> 40 { (sec, 0) } else { (cur >> 40, cur & RAMP_BYTES) };
            if used + n > self.limit {
                return false;
            }
            match self.state.compare_exchange_weak(cur, at << 40 | (used + n), Relaxed, Relaxed) {
                Ok(_) => return true,
                Err(now) => cur = now,
            }
        }
    }
}

/// What [`Cache::look`] found for a request.
pub(crate) enum Look {
    /// Its result, now its shard's most recently used.
    Hit(Arc<[u8]>),
    /// A miss whose result is to be kept ([`Cache::insert`]).
    Keep,
    /// A miss on a key not asked for often enough before (admission): its
    /// request is noted, its result not kept.
    FirstSight,
    /// A miss admitted but not kept: the growth brake.
    Ramp,
}

/// What an entry costs besides its result, charged against the cap: its
/// slot in the map (hashbrown: the key and entry, and a control byte, per
/// bucket; a table fills 7/8 of its buckets before it doubles, so just
/// after it doubled 7/16 of them: charged 16/7 slots) and its share of the
/// recency order's B-tree (a leaf holds 11 `(u64, Key)` pairs, its parent
/// link and two lengths, and may hold as few as 5 of them; a fifth more for
/// the inner nodes). The key's path is shared by every key of a file.
pub(crate) const ENTRY_OVERHEAD: usize = MAP_SLOT + ORDER_SLOT;
const MAP_SLOT: usize = (size_of::<(Key, Entry)>() + 1) * 16 / 7;
const ORDER_SLOT: usize = (11 * size_of::<(u64, Key)>() + 16) * 6 / 25;
/// An `Arc<[u8]>`'s two counts, in the result's allocation.
const ARC_HEADER: usize = 2 * size_of::<usize>();

/// A heap block's header (Wine's heap: 8 to 16 bytes before each block).
const HEAP_HEADER: usize = 16;
/// From this size the heap takes a block from the system on its own
/// (Wine's heap: about 508 KiB), in whole pages: charged in the host's
/// 16 KiB pages.
const LARGE_BLOCK: usize = 512 << 10;
const HOST_PAGE: usize = 16 << 10;

/// What a result of `len` bytes is charged against the cap: its allocation
/// (the bytes and the `Arc`'s counts, with a heap block's header, rounded
/// to 16 bytes; a large block in whole 16 KiB pages), and
/// [`ENTRY_OVERHEAD`].
pub(crate) fn charge(len: usize) -> usize {
    let alloc = len.saturating_add(ARC_HEADER + HEAP_HEADER);
    let alloc = if alloc >= LARGE_BLOCK { alloc.next_multiple_of(HOST_PAGE) } else { alloc.next_multiple_of(16) };
    alloc.saturating_add(ENTRY_OVERHEAD)
}

/// One cap's results: its shards, each with an equal share of it.
struct Budget {
    shards: Box<[Mutex<Shard>]>,
    /// Bytes a shard may hold, entries' charges included.
    shard_cap: usize,
    /// Bytes the budget may hold (shards times `shard_cap`).
    cap: usize,
}

impl Budget {
    /// `cap` bytes in `shards` shards (a power of two).
    fn new(cap: usize, shards: usize) -> Budget {
        assert!(shards.is_power_of_two());
        Budget {
            shards: (0..shards).map(|_| Mutex::new(Shard::default())).collect(),
            shard_cap: cap / shards,
            cap: cap / shards * shards,
        }
    }

    fn lock(&self, i: usize) -> MutexGuard<'_, Shard> {
        self.shards[i].lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The shard of `key`.
    fn of(&self, key: &Key) -> usize {
        key.shard(self.shards.len())
    }

    /// Gives each shard a seen filter of `filter_keys` over all shards per
    /// generation, unless it has one.
    fn with_filter(&mut self, filter_keys: usize) {
        let per_gen = filter_keys / self.shards.len();
        for shard in &mut self.shards {
            let shard = shard.get_mut().unwrap_or_else(|e| e.into_inner());
            if !shard.seen.on() {
                shard.seen = Seen::new(per_gen);
            }
        }
    }
}

/// Results by key, least recently used evicted first, in shards; in one
/// budget, or (with zlib-only caching, `MACBOX_DSTORAGE_MEMCACHE_BCPACK_MB`
/// above 0) BCPack's and the zlib-only results' apart.
pub(crate) struct Cache {
    /// BCPack's results, and the zlib-only ones' unless they have their own.
    main: Budget,
    /// The zlib-only results' own budget, if any.
    zlib_own: Option<Budget>,
    /// Bytes the whole cache may hold (both budgets).
    cap: usize,
    /// `MACBOX_DSTORAGE_MEMCACHE_CHECK=1`.
    check: AtomicBool,
    /// `MACBOX_DSTORAGE_MEMCACHE_ZLIB=1`.
    zlib: AtomicBool,
    /// `MACBOX_DSTORAGE_MEMCACHE_MIN`: results smaller are not cached.
    min: usize,
    /// A result is kept at this request of its key, per kind (BCPack's,
    /// zlib-only's): `MACBOX_DSTORAGE_MEMCACHE_BCPACK_ADMIT` and
    /// `MACBOX_DSTORAGE_MEMCACHE_ADMIT` (without zlib-only caching both
    /// the latter).
    admit: [u8; 2],
    /// `MACBOX_DSTORAGE_MEMCACHE_RAMP_MB_S`.
    ramp: Ramp,
    /// Whether BCPack's kept bytes count against it (always without
    /// zlib-only caching; with it `MACBOX_DSTORAGE_MEMCACHE_BCPACK_RAMP=1`).
    ramp_bcpack: bool,
    counters: &'static CacheCounters,
    /// When it started, and the seconds since then of the last info line.
    started: std::time::Instant,
    reported: AtomicU64,
}

#[derive(Default)]
struct Shard {
    map: HashMap<Key, Entry>,
    /// Keys by their last use (a count of this shard's uses, oldest first).
    order: BTreeMap<u64, Key>,
    uses: u64,
    /// Bytes held, charges included.
    resident: usize,
    /// Keys asked for (admission above 1).
    seen: Seen,
}

impl Shard {
    /// The result kept for `key`, now the shard's most recently used.
    fn get(&mut self, key: &Key) -> Option<Arc<[u8]>> {
        let Shard { map, order, uses, .. } = self;
        let entry = map.get_mut(key)?;
        *uses += 1;
        let before = std::mem::replace(&mut entry.used, *uses);
        let bytes = entry.bytes.clone();
        if let Some(k) = order.remove(&before) {
            order.insert(*uses, k);
        }
        Some(bytes)
    }
}

/// Entries evicted under one hold of a shard's lock before they are freed
/// outside it (and the lock taken again for more).
const EVICT_BATCH: usize = 32;
/// The fewest entries a shard's table is grown to.
const TABLE_MIN: usize = 256;

impl Cache {
    /// A cache of `cap` bytes in [`shards_for`] shards.
    pub(crate) fn new(cap: usize, check: bool, counters: &'static CacheCounters) -> Cache {
        Cache::sharded(cap, shards_for(cap), check, counters)
    }

    /// A cache of `cap` bytes in `shards` shards (a power of two).
    pub(crate) fn sharded(cap: usize, shards: usize, check: bool, counters: &'static CacheCounters) -> Cache {
        let main = Budget::new(cap, shards);
        Cache {
            cap: main.cap,
            main,
            zlib_own: None,
            check: AtomicBool::new(check),
            zlib: AtomicBool::new(false),
            min: 0,
            admit: [1, 1],
            ramp: Ramp::new(0),
            ramp_bcpack: true,
            counters,
            started: std::time::Instant::now(),
            reported: AtomicU64::new(0),
        }
    }

    /// The process's cache as `init` sets it up: `cap` bytes (with
    /// zlib-only caching and BCPack in a budget of its own, the zlib-only
    /// results'), the zlib-only switch, `MACBOX_DSTORAGE_MEMCACHE_MIN`,
    /// admission (`admit`; with zlib-only caching the zlib-only requests'),
    /// the brake (bytes per second) and BCPack's settings
    /// ([`bcpack_settings`]). Without zlib-only caching (`bcpack.mb` 0,
    /// `bcpack.admit` = `admit`, `bcpack.ramp`) as before BCPack's settings
    /// existed.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn configured(
        cap: usize,
        check: bool,
        counters: &'static CacheCounters,
        zlib: bool,
        min: usize,
        admit: u8,
        ramp: u64,
        bcpack: BcpackSettings,
    ) -> Cache {
        let (cache, bcpack_filter) = if bcpack.mb > 0 {
            let own = (bcpack.mb << 20) as usize;
            (Cache::new(own, check, counters).with_zlib_budget(cap, shards_for(cap)), BCPACK_FILTER_KEYS)
        } else {
            (Cache::new(cap, check, counters), FILTER_KEYS)
        };
        cache
            .with_zlib(zlib)
            .with_min(min)
            .with_kind_admission(true, admit, FILTER_KEYS)
            .with_kind_admission(false, bcpack.admit, bcpack_filter)
            .with_ramp(ramp)
            .with_bcpack_ramp(bcpack.ramp)
    }

    /// The zlib-only results get a budget of their own of `cap` bytes in
    /// `shards` shards (a power of two); the one made with the cache is
    /// then BCPack's alone. Before admission is set.
    pub(crate) fn with_zlib_budget(mut self, cap: usize, shards: usize) -> Cache {
        debug_assert!(self.admit == [1, 1], "a budget is given before admission");
        let own = Budget::new(cap, shards);
        self.cap = self.main.cap + own.cap;
        self.zlib_own = Some(own);
        self
    }

    /// Whether BCPack's kept bytes count against the growth brake (as
    /// made: yes).
    pub(crate) fn with_bcpack_ramp(mut self, on: bool) -> Cache {
        self.ramp_bcpack = on;
        self
    }

    /// The budget that holds `key`'s kind.
    fn budget(&self, key: &Key) -> &Budget {
        match &self.zlib_own {
            Some(own) if key.zlib() => own,
            _ => &self.main,
        }
    }

    /// Both budgets (the zlib-only one if any).
    #[cfg(test)]
    fn budgets(&self) -> impl Iterator<Item = &Budget> {
        std::iter::once(&self.main).chain(&self.zlib_own)
    }

    pub(crate) fn with_zlib(self, on: bool) -> Cache {
        self.zlib.store(on, Relaxed);
        self
    }

    pub(crate) fn with_min(mut self, min: usize) -> Cache {
        self.min = min;
        self
    }

    /// Keeps a result at the `admit`-th request of its key (1: the first),
    /// both kinds; above 1 each shard gets a seen filter of `filter_keys`
    /// over all shards (of its budget) per generation (tests; `init` sets
    /// each kind's).
    #[cfg(test)]
    pub(crate) fn with_admission(self, admit: u8, filter_keys: usize) -> Cache {
        self.with_kind_admission(true, admit, filter_keys).with_kind_admission(false, admit, filter_keys)
    }

    /// The same for one kind (`zlib`: zlib-only's, else BCPack's): above 1
    /// the shards of its budget get a seen filter of `filter_keys` (unless
    /// they have one: a shared budget's serves both kinds).
    pub(crate) fn with_kind_admission(mut self, zlib: bool, admit: u8, filter_keys: usize) -> Cache {
        let admit = admit.max(1);
        self.admit[usize::from(zlib)] = admit;
        if admit > 1 {
            match &mut self.zlib_own {
                Some(own) if zlib => own.with_filter(filter_keys),
                _ => self.main.with_filter(filter_keys),
            }
        }
        self
    }

    /// The growth brake, in bytes per second (0: off).
    pub(crate) fn with_ramp(mut self, bytes_per_s: u64) -> Cache {
        self.ramp = Ramp::new(bytes_per_s);
        self
    }

    /// Whether hits are decoded anyway and compared.
    pub(crate) fn checking(&self) -> bool {
        self.check.load(Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn set_checking(&self, on: bool) {
        self.check.store(on, Relaxed);
    }

    /// Whether zlib-only requests are cached too.
    pub(crate) fn zlib(&self) -> bool {
        self.zlib.load(Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn set_zlib(&self, on: bool) {
        self.zlib.store(on, Relaxed);
    }

    /// Whether a result of `len` bytes is cached at all
    /// (`MACBOX_DSTORAGE_MEMCACHE_MIN`).
    pub(crate) fn wants(&self, len: usize) -> bool {
        len >= self.min
    }

    pub(crate) fn counters(&self) -> &'static CacheCounters {
        self.counters
    }

    /// The result kept for `key`, now the most recently used of its shard
    /// (no admission; tests).
    #[cfg(test)]
    pub(crate) fn get(&self, key: &Key) -> Option<Arc<[u8]>> {
        let budget = self.budget(key);
        budget.lock(budget.of(key)).get(key)
    }

    /// A request's look-up: its result ([`Look::Hit`]), or for a miss
    /// whether the `len` bytes it will produce are to be kept: not before
    /// the key's `admit`-th request (its kind's; the filter notes this one;
    /// counted as first sight), nor past the growth brake (zlib-only
    /// results, and BCPack's unless exempt; counted as ramp-skipped; the
    /// bytes are counted against the brake here, when admitted, so a
    /// decode that then fails still used them).
    pub(crate) fn look(&self, key: &Key, len: usize) -> Look {
        let zlib = key.zlib();
        let admit = self.admit[usize::from(zlib)];
        {
            let budget = self.budget(key);
            let mut shard = budget.lock(budget.of(key));
            if let Some(bytes) = shard.get(key) {
                return Look::Hit(bytes);
            }
            if admit > 1 {
                let (n, added, dropped) = shard.seen.note(key.fingerprint());
                // Under the lock, so the level is never taken below what
                // was added to it.
                if added > 0 {
                    self.counters.add(diag_ds::CACHE_SEEN_KEYS, added);
                }
                if dropped > 0 {
                    self.counters.sub(diag_ds::CACHE_SEEN_KEYS, dropped);
                }
                if n < admit {
                    drop(shard);
                    self.counters.add(key.counter(diag_ds::CACHE_FIRST_SIGHT), 1);
                    return Look::FirstSight;
                }
            }
        }
        if (zlib || self.ramp_bcpack) && !self.ramp.take(len as u64, self.started.elapsed().as_secs()) {
            self.counters.add(key.counter(diag_ds::CACHE_RAMP_SKIPPED), 1);
            return Look::Ramp;
        }
        Look::Keep
    }

    /// Keeps `bytes` as `key`'s result, evicting its shard's least recently
    /// used results to stay under the shard's cap (its budget's shard;
    /// freed after the lock is let go, or when the last hit copying one
    /// ends). False if it was not kept: too large for a shard, or kept
    /// already (another worker decoded it too).
    pub(crate) fn insert(&self, key: Key, bytes: Arc<[u8]>) -> bool {
        let budget = self.budget(&key);
        let len = bytes.len();
        let cost = charge(len);
        if cost > budget.shard_cap {
            return false;
        }
        let i = budget.of(&key);
        let zlib = key.zlib();
        let kept = key.counter(diag_ds::CACHE_KEPT_BYTES);
        // Allocated before the lock: the order's copy of the key, room for
        // a batch of evicted results, and (when needed) a larger table.
        let order_key = key.clone();
        let mut evicted: Vec<Arc<[u8]>> = Vec::with_capacity(EVICT_BATCH);
        let mut larger: Option<HashMap<Key, Entry>> = None;
        let mut outgrown = None;
        let mut shard = loop {
            let mut shard = budget.lock(i);
            if shard.map.contains_key(&key) {
                return false;
            }
            if shard.map.len() == shard.map.capacity() {
                match larger.take() {
                    Some(mut table) if table.capacity() > shard.map.len() => {
                        // Moved without allocating (the table has room).
                        table.extend(shard.map.drain());
                        outgrown = Some(std::mem::replace(&mut shard.map, table));
                    }
                    _ => {
                        let want = (shard.map.capacity() * 2).max(TABLE_MIN);
                        drop(shard);
                        larger = Some(HashMap::with_capacity(want));
                        continue;
                    }
                }
            }
            let (mut freed, mut freed_zlib) = (0, 0);
            while shard.resident + cost > budget.shard_cap && evicted.len() < EVICT_BATCH {
                let Some((_, oldest)) = shard.order.pop_first() else {
                    break;
                };
                if let Some(entry) = shard.map.remove(&oldest) {
                    shard.resident -= charge(entry.bytes.len());
                    freed += charge(entry.bytes.len());
                    self.counters.add(diag_ds::CACHE_EVICTED_BYTES, entry.bytes.len() as u64);
                    if oldest.zlib() {
                        freed_zlib += charge(entry.bytes.len());
                        self.counters.add(diag_ds::CACHE_ZLIB_EVICTED_BYTES, entry.bytes.len() as u64);
                    }
                    evicted.push(entry.bytes);
                }
            }
            self.counters.sub(diag_ds::CACHE_RESIDENT_BYTES, freed as u64);
            if freed_zlib > 0 {
                self.counters.sub(diag_ds::CACHE_ZLIB_RESIDENT_BYTES, freed_zlib as u64);
            }
            if shard.resident + cost > budget.shard_cap {
                if shard.order.is_empty() {
                    // Nothing left to evict (cannot be: `cost` fits a shard).
                    return false;
                }
                // More to evict than one batch: free these outside the
                // lock, then take it again for more.
                drop(shard);
                evicted.clear();
                continue;
            }
            break shard;
        };
        shard.uses += 1;
        let used = shard.uses;
        shard.order.insert(used, order_key);
        shard.map.insert(key, Entry { bytes, used });
        shard.resident += cost;
        // Under the lock (as the evictions' subtraction above): another
        // worker can evict this entry only after it, so the level never
        // sees the subtraction first.
        self.counters.add(diag_ds::CACHE_RESIDENT_BYTES, cost as u64);
        if zlib {
            self.counters.add(diag_ds::CACHE_ZLIB_RESIDENT_BYTES, cost as u64);
        }
        drop(shard);
        self.counters.add(kept, len as u64);
        drop(evicted);
        drop(outgrown);
        true
    }

    /// Drops `key`'s result (freed after the lock is let go).
    pub(crate) fn remove(&self, key: &Key) {
        let removed = {
            let budget = self.budget(key);
            let mut shard = budget.lock(budget.of(key));
            let entry = shard.map.remove(key);
            if let Some(entry) = &entry {
                shard.order.remove(&entry.used);
                shard.resident -= charge(entry.bytes.len());
                self.counters.sub(diag_ds::CACHE_RESIDENT_BYTES, charge(entry.bytes.len()) as u64);
                if key.zlib() {
                    self.counters.sub(diag_ds::CACHE_ZLIB_RESIDENT_BYTES, charge(entry.bytes.len()) as u64);
                }
            }
            entry
        };
        drop(removed);
    }

    /// Bytes held, charges included (both budgets).
    #[cfg(test)]
    pub(crate) fn resident(&self) -> usize {
        self.budgets().map(|b| (0..b.shards.len()).map(|i| b.lock(i).resident).sum::<usize>()).sum()
    }

    /// Keys the seen filters hold, both generations (both budgets).
    #[cfg(test)]
    fn seen_keys(&self) -> usize {
        self.budgets().map(|b| (0..b.shards.len()).map(|i| b.lock(i).seen.len()).sum::<usize>()).sum()
    }

    /// Entries held, per shard (BCPack's or the one budget's shards, then
    /// the zlib-only budget's).
    #[cfg(test)]
    fn entries(&self) -> Vec<usize> {
        self.budgets().flat_map(|b| (0..b.shards.len()).map(|i| b.lock(i).map.len())).collect()
    }

    /// Check mode: a hit's fresh decode (or inflate) against its cached
    /// bytes. Counts the check; a difference is counted and logged (warn:
    /// the first 16, then at powers of two) with the key and the first
    /// differing byte. True when they are the same.
    pub(crate) fn compare(&self, key: &Key, cached: &[u8], decoded: &[u8]) -> bool {
        self.counters.add(key.counter(diag_ds::CACHE_CHECKED), 1);
        if cached == decoded {
            return true;
        }
        let n = self.counters.add(key.counter(diag_ds::CACHE_MISMATCHES), 1);
        if n <= 16 || n.is_power_of_two() {
            let first = cached.iter().zip(decoded).position(|(a, b)| a != b);
            let (kind, fresh) = if key.zlib() { ("zlib-only", "inflate") } else { ("BCPack", "decode") };
            tracing::warn!(
                n,
                key = %key,
                cached_len = cached.len(),
                decoded_len = decoded.len(),
                first_difference = ?first,
                "dstorage memcache: a cached {kind} result differs from a fresh {fresh} (the {fresh} is delivered, the entry dropped)"
            );
        }
        false
    }

    /// An info line with the totals, at most one a minute (asked after a
    /// decode, not on a hit); a second one for the zlib-only requests with
    /// them cached.
    pub(crate) fn report_due(&self) {
        let now_s = self.started.elapsed().as_secs();
        let last = self.reported.load(Relaxed);
        if now_s < last + 60 || self.reported.compare_exchange(last, now_s, Relaxed, Relaxed).is_err() {
            return;
        }
        use diag_ds::*;
        let c = self.counters.values();
        let mib = |b: u64| format!("{:.1}", b as f64 / 1_048_576.0);
        tracing::info!(
            hits = c[CACHE_HITS],
            misses = c[CACHE_MISSES],
            hit_mib = %mib(c[CACHE_HIT_BYTES]),
            kept_mib = %mib(c[CACHE_KEPT_BYTES]),
            evicted_mib = %mib(c[CACHE_EVICTED_BYTES]),
            resident_mib = %mib(c[CACHE_RESIDENT_BYTES]),
            cap_mib = self.cap >> 20,
            late_waits = c[CACHE_LATE_WAITS],
            fallbacks = c[CACHE_FALLBACKS],
            checked = c[CACHE_CHECKED],
            mismatches = c[CACHE_MISMATCHES],
            list_changed_hit = c[CACHE_LIST_CHANGED_HIT],
            list_changed_decode = c[CACHE_LIST_CHANGED_DECODE],
            first_sight = c[CACHE_FIRST_SIGHT],
            ramp_skipped = c[CACHE_RAMP_SKIPPED],
            seen_keys = c[CACHE_SEEN_KEYS],
            admit = self.admit[0],
            ramp_mb_s = self.ramp.limit >> 20,
            "dstorage memcache: totals{}",
            if self.zlib() { " (BCPack; evicted, resident, cap, seen keys, late waits and page lists: both kinds)" } else { "" }
        );
        if self.zlib() {
            // Each kind's share of the evicted and resident bytes, and its
            // budget (BCPack's 0: one cap for both kinds).
            let (zlib_evicted, zlib_resident) = (c[CACHE_ZLIB_EVICTED_BYTES], c[CACHE_ZLIB_RESIDENT_BYTES]);
            tracing::info!(
                hits = c[CACHE_ZLIB_HITS],
                misses = c[CACHE_ZLIB_MISSES],
                hit_mib = %mib(c[CACHE_ZLIB_HIT_BYTES]),
                kept_mib = %mib(c[CACHE_ZLIB_KEPT_BYTES]),
                fallbacks = c[CACHE_ZLIB_FALLBACKS],
                checked = c[CACHE_ZLIB_CHECKED],
                mismatches = c[CACHE_ZLIB_MISMATCHES],
                first_sight = c[CACHE_ZLIB_FIRST_SIGHT],
                ramp_skipped = c[CACHE_ZLIB_RAMP_SKIPPED],
                evicted_mib = %mib(zlib_evicted),
                resident_mib = %mib(zlib_resident),
                cap_mib = self.zlib_own.as_ref().unwrap_or(&self.main).cap >> 20,
                admit = self.admit[1],
                bcpack_evicted_mib = %mib(c[CACHE_EVICTED_BYTES].saturating_sub(zlib_evicted)),
                bcpack_resident_mib = %mib(c[CACHE_RESIDENT_BYTES].saturating_sub(zlib_resident)),
                bcpack_cap_mib = if self.zlib_own.is_some() { self.main.cap >> 20 } else { 0 },
                bcpack_ramp = self.ramp_bcpack,
                "dstorage memcache: zlib-only totals"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gdk_gpu::diag_ds::{
        CACHE_CHECKED, CACHE_EVICTED_BYTES, CACHE_KEPT_BYTES, CACHE_MISMATCHES, CACHE_RESIDENT_BYTES,
        CACHE_ZLIB_CHECKED, CACHE_ZLIB_KEPT_BYTES, CACHE_ZLIB_MISMATCHES,
    };

    fn counters() -> &'static CacheCounters {
        Box::leak(Box::new(CacheCounters::new()))
    }

    fn key(file: &FileId, offset: u64) -> Key {
        Key::new(file, offset, 100, 0, 4096, 7 << 1, 1)
    }

    /// A zlib-only request's key.
    fn zkey(file: &FileId, offset: u64) -> Key {
        Key::new(file, offset, 100, 0, 4096, 1, 0)
    }

    fn bytes(n: usize, v: u8) -> Arc<[u8]> {
        vec![v; n].into()
    }

    #[test]
    fn dscache_cap_is_read_and_clamped() {
        assert_eq!(cap_mb(None, false), 4096);
        assert_eq!(cap_mb(None, true), 2048, "zlib-only caching's default");
        assert_eq!(cap_mb(Some("8192"), false), 8192);
        assert_eq!(cap_mb(Some("2048"), true), 2048, "asked wins over the zlib default");
        assert_eq!(cap_mb(Some(" 2048 "), false), 2048);
        assert_eq!(cap_mb(Some("1"), false), 64);
        assert_eq!(cap_mb(Some("0"), false), 64);
        assert_eq!(cap_mb(Some("99999999999"), false), 16384);
        assert_eq!(cap_mb(Some("4g"), false), 4096);
        assert_eq!(cap_mb(Some("4g"), true), 2048);
        assert_eq!(cap_mb(Some(""), false), 4096);
        assert_eq!(min_bytes(None), 0);
        assert_eq!(min_bytes(Some("65536")), 65536);
        assert_eq!(min_bytes(Some("64k")), 0);
        // Admission: 2 with zlib-only caching, else 1; clamped to 1..=8.
        assert_eq!((admit_n(None, true), admit_n(None, false)), (2, 1));
        assert_eq!(admit_n(Some("1"), true), 1);
        assert_eq!(admit_n(Some(" 3 "), false), 3);
        assert_eq!(admit_n(Some("0"), true), 1);
        assert_eq!(admit_n(Some("300"), true), 8);
        assert_eq!((admit_n(Some("two"), true), admit_n(Some("two"), false)), (2, 1));
        // The brake: 32 MiB/s, 0 off, at most 65536.
        assert_eq!(ramp_mb_s(None), 32);
        assert_eq!(ramp_mb_s(Some("16")), 16);
        assert_eq!(ramp_mb_s(Some("0")), 0);
        assert_eq!(ramp_mb_s(Some("99999999")), 65536);
        assert_eq!(ramp_mb_s(Some("fast")), 32);
        // Shards: 32 from 4 GiB, fewer (powers of two) so each holds 128 MiB.
        let mib = |n: usize| n << 20;
        for (cap, n) in [(64, 1), (200, 1), (256, 2), (2048, 16), (3000, 16), (4096, 32), (8192, 32), (16384, 32)] {
            assert_eq!(shards_for(mib(cap)), n, "{cap} MiB");
        }
    }

    #[test]
    fn dscache_paths_are_normalised_into_one_key() {
        let spellings = ["G:/Pack/Story000.RPF", "\\\\?\\g:\\pack\\story000.rpf", "g:\\\\pack\\story000.rpf", "\\??\\G:\\PACK\\story000.rpf"];
        for s in spellings {
            assert_eq!(normalise(s), "g:\\pack\\story000.rpf", "{s}");
        }
        let a = FileId::new(spellings[0], 10, 20);
        let b = FileId::new(spellings[1], 10, 20);
        assert_eq!(key(&a, 0), key(&b, 0));
        // Anything else that decides the bytes makes another key.
        assert_ne!(FileId::new("g:\\other.rpf", 10, 20), a);
        assert_ne!(FileId::new(spellings[0], 11, 20), a);
        assert_ne!(FileId::new(spellings[0], 10, 21), a);
        let base = key(&a, 0);
        assert_ne!(key(&a, 1), base);
        assert_ne!(Key::new(&a, 0, 101, 0, 4096, 7 << 1, 1), base);
        assert_ne!(Key::new(&a, 0, 100, 5, 4096, 7 << 1, 1), base);
        assert_ne!(Key::new(&a, 0, 100, 0, 4097, 7 << 1, 1), base);
        assert_ne!(Key::new(&a, 0, 100, 0, 4096, 7 << 1 | 1, 1), base);
        assert_ne!(Key::new(&a, 0, 100, 0, 4096, 7 << 1, 2), base, "other tables");
        assert!(base.to_string().starts_with("g:\\pack\\story000.rpf (size 10, mtime 20) @0 source 100"));
    }

    /// zlib-only, zlib before BCPack and BCPack alone never share a key
    /// (the option bits differ), even for the same file range; and each
    /// kind is counted as itself.
    #[test]
    fn dscache_kinds_never_share_a_key() {
        let f = FileId::new("g:\\a.rpf", 1, 2);
        let zlib_only = Key::new(&f, 0, 100, 0, 4096, 1, 0);
        let zlib_bcpack = Key::new(&f, 0, 100, 0, 4096, 1 | 7 << 1, 0);
        let bcpack = Key::new(&f, 0, 100, 0, 4096, 7 << 1, 0);
        assert!(zlib_only != zlib_bcpack && zlib_only != bcpack && zlib_bcpack != bcpack);
        assert!(zlib_only.zlib() && !zlib_bcpack.zlib() && !bcpack.zlib());
        // Every BC number with or without zlib is BCPack's.
        for bc in 1..16u64 {
            assert!(!Key::new(&f, 0, 100, 0, 4096, bc << 1, 0).zlib());
            assert!(!Key::new(&f, 0, 100, 0, 4096, 1 | bc << 1, 0).zlib());
        }
        let c = counters();
        let cache = Cache::sharded(1 << 20, 4, false, c);
        assert!(cache.insert(zlib_only.clone(), bytes(64, 1)));
        assert!(cache.insert(zlib_bcpack.clone(), bytes(64, 2)));
        assert!(cache.insert(bcpack.clone(), bytes(64, 3)));
        assert_eq!(cache.get(&zlib_only).unwrap()[0], 1);
        assert_eq!(cache.get(&zlib_bcpack).unwrap()[0], 2);
        assert_eq!(cache.get(&bcpack).unwrap()[0], 3);
        assert_eq!((c.get(CACHE_KEPT_BYTES), c.get(CACHE_ZLIB_KEPT_BYTES)), (128, 64));
        assert!(cache.compare(&zlib_only, &[1], &[1]));
        assert!(!cache.compare(&zlib_only, &[1], &[2]));
        assert!(cache.compare(&bcpack, &[1], &[1]));
        assert_eq!((c.get(CACHE_ZLIB_CHECKED), c.get(CACHE_ZLIB_MISMATCHES)), (2, 1));
        assert_eq!((c.get(CACHE_CHECKED), c.get(CACHE_MISMATCHES)), (1, 0));
    }

    #[test]
    fn dscache_evicts_the_least_recently_used_by_bytes() {
        let c = counters();
        let f = FileId::new("g:\\a.rpf", 1, 2);
        // One shard: room for three entries of 1000 bytes, not four.
        let cache = Cache::sharded(3 * charge(1000) + 10, 1, false, c);
        for i in 0..3 {
            assert!(cache.insert(key(&f, i), bytes(1000, i as u8)));
        }
        assert_eq!(cache.resident(), 3 * charge(1000));
        assert_eq!(c.get(CACHE_RESIDENT_BYTES), 3 * charge(1000) as u64);
        // Using 0 makes 1 the oldest.
        assert_eq!(cache.get(&key(&f, 0)).as_deref(), Some(&[0u8; 1000][..]));
        assert!(cache.insert(key(&f, 3), bytes(1000, 3)));
        assert!(cache.get(&key(&f, 1)).is_none());
        assert!(cache.get(&key(&f, 0)).is_some() && cache.get(&key(&f, 2)).is_some() && cache.get(&key(&f, 3)).is_some());
        assert_eq!(c.get(CACHE_EVICTED_BYTES), 1000);
        // A large one evicts as many as it needs, oldest first (0 was used
        // before 2 and 3 above).
        assert!(cache.insert(key(&f, 4), bytes(2000, 4)));
        assert!(cache.get(&key(&f, 0)).is_none() && cache.get(&key(&f, 2)).is_none());
        assert!(cache.get(&key(&f, 3)).is_some() && cache.get(&key(&f, 4)).is_some());
        assert_eq!(cache.resident(), charge(1000) + charge(2000));
        assert_eq!(c.get(CACHE_EVICTED_BYTES), 3000);
        assert_eq!(c.get(CACHE_KEPT_BYTES), 6000);
        // Kept already (another worker's decode): not replaced.
        assert!(!cache.insert(key(&f, 4), bytes(2000, 9)));
        assert_eq!(cache.get(&key(&f, 4)).unwrap()[0], 4);
        // Larger than the whole cap: not kept, nothing evicted.
        assert!(!cache.insert(key(&f, 5), bytes(3 * charge(1000), 5)));
        assert!(cache.get(&key(&f, 3)).is_some());
        // A hit's copy outlives the entry's eviction.
        let held = cache.get(&key(&f, 3)).unwrap();
        cache.remove(&key(&f, 3));
        assert!(cache.get(&key(&f, 3)).is_none());
        assert_eq!(held.len(), 1000);
        assert_eq!(cache.resident(), charge(2000));
        assert_eq!(c.get(CACHE_RESIDENT_BYTES), charge(2000) as u64);
    }

    /// What an entry is charged covers what it takes: its allocation (the
    /// bytes, the `Arc`'s counts, the heap's header and rounding) and its
    /// slots in the map and the order, measured by their layout.
    #[test]
    fn dscache_small_entries_are_charged_their_bookkeeping() {
        eprintln!(
            "key {} entry {} map slot {MAP_SLOT} order slot {ORDER_SLOT} overhead {ENTRY_OVERHEAD}",
            size_of::<Key>(),
            size_of::<Entry>()
        );
        let slot = size_of::<(Key, Entry)>() + 1;
        let order = size_of::<(u64, Key)>();
        assert!(ENTRY_OVERHEAD >= slot * 2 + order * 2, "{ENTRY_OVERHEAD}: slot {slot}, order {order}");
        const { assert!(ENTRY_OVERHEAD <= 1024) };
        assert_eq!(charge(0), 32 + ENTRY_OVERHEAD);
        assert_eq!(charge(16), 48 + ENTRY_OVERHEAD);
        assert_eq!(charge(17), 64 + ENTRY_OVERHEAD);
        assert_eq!(charge(64 << 10), (64 << 10) + 32 + ENTRY_OVERHEAD);
        assert_eq!(charge(1 << 20), (1 << 20) + (16 << 10) + ENTRY_OVERHEAD, "a page more for the counts");
        assert_eq!(charge((1 << 20) - 32), (1 << 20) + ENTRY_OVERHEAD);
        // Many small entries: the cap holds their charges, not their bytes.
        let c = counters();
        let f = FileId::new("g:\\small.rpf", 1, 2);
        let cap = 1000 * charge(16);
        let cache = Cache::sharded(cap, 1, false, c);
        for i in 0..1000 {
            assert!(cache.insert(zkey(&f, i), bytes(16, 7)));
        }
        assert_eq!(cache.resident(), cap);
        assert_eq!(c.get(CACHE_EVICTED_BYTES), 0);
        assert!(cache.insert(zkey(&f, 1000), bytes(16, 7)));
        assert_eq!(c.get(CACHE_EVICTED_BYTES), 16, "one evicted, not more");
        assert!(cache.get(&zkey(&f, 0)).is_none() && cache.get(&zkey(&f, 1)).is_some());
        assert_eq!(c.get(CACHE_ZLIB_KEPT_BYTES), 1001 * 16);
        assert_eq!(c.get(CACHE_RESIDENT_BYTES), cap as u64);
        // A large one evicts many small ones, in more than one batch.
        assert!(cache.insert(key(&f, 0), bytes(200 * charge(16), 1)));
        assert!(cache.resident() <= cap);
        assert_eq!(c.get(CACHE_RESIDENT_BYTES), cache.resident() as u64);
        assert!(c.get(CACHE_EVICTED_BYTES) > (EVICT_BATCH as u64 + 1) * 16);
        // `MACBOX_DSTORAGE_MEMCACHE_MIN`.
        let cache = Cache::sharded(cap, 1, false, c).with_min(4096);
        assert!(!cache.wants(4095) && cache.wants(4096));
    }

    /// One cap over both kinds: least recently used goes first, whichever
    /// kind it is.
    #[test]
    fn dscache_one_cap_for_both_kinds() {
        let c = counters();
        let f = FileId::new("g:\\a.rpf", 1, 2);
        let cache = Cache::sharded(4 * charge(1000), 1, false, c);
        assert!(cache.insert(key(&f, 0), bytes(1000, 0)));
        assert!(cache.insert(zkey(&f, 0), bytes(1000, 1)));
        assert!(cache.insert(key(&f, 1), bytes(1000, 2)));
        assert!(cache.insert(zkey(&f, 1), bytes(1000, 3)));
        assert!(cache.get(&key(&f, 0)).is_some());
        // The zlib-only result at 0 is now the oldest, then BCPack's at 1.
        assert!(cache.insert(zkey(&f, 2), bytes(1500, 4)));
        assert!(cache.get(&zkey(&f, 0)).is_none() && cache.get(&key(&f, 1)).is_none());
        assert!(cache.get(&key(&f, 0)).is_some() && cache.get(&zkey(&f, 1)).is_some());
        assert_eq!(cache.resident(), 2 * charge(1000) + charge(1500));
        assert_eq!(c.get(CACHE_EVICTED_BYTES), 2000);
        assert_eq!((c.get(CACHE_KEPT_BYTES), c.get(CACHE_ZLIB_KEPT_BYTES)), (2000, 3500));
    }

    /// Keys spread over the shards; each shard keeps to its share of the
    /// cap; a result larger than a share is not kept; tables grow past
    /// their first size with every entry still found.
    #[test]
    fn dscache_shards_spread_keys_and_keep_their_share() {
        let c = counters();
        let files: Vec<_> = (0..4).map(|i| FileId::new(&format!("g:\\pack{i}.rpf"), 1 << 30, 7)).collect();
        let cache = Cache::sharded(32 * 64 * charge(4096), 32, false, c);
        // Offsets as a title's: 64 KiB apart.
        for f in &files {
            for i in 0..400u64 {
                assert!(cache.insert(zkey(f, i << 16), bytes(4096, i as u8)));
            }
        }
        let per = cache.entries();
        assert_eq!(per.len(), 32);
        assert!(per.iter().all(|&n| n > 0 && n <= 64), "{per:?}");
        // 1600 keys, 2048 slots: few shards full, so few evicted.
        assert!(per.iter().sum::<usize>() > 1400, "{per:?}");
        assert!(cache.resident() <= 32 * 64 * charge(4096));
        assert_eq!(c.get(CACHE_RESIDENT_BYTES), cache.resident() as u64);
        // Every entry kept is its own.
        let found = files
            .iter()
            .flat_map(|f| (0..400u64).map(move |i| (f, i)))
            .filter_map(|(f, i)| cache.get(&zkey(f, i << 16)).map(|b| (i, b)))
            .inspect(|(i, b)| assert!(b.iter().all(|&v| v == *i as u8)))
            .count();
        assert_eq!(found, per.iter().sum::<usize>());
        // Larger than a shard's share (64 entries' worth): not kept.
        assert!(!cache.insert(key(&files[0], 0), bytes(65 * charge(4096), 1)));
        // A table grown well past its first size (256): all still there.
        let one = Cache::sharded(1 << 30, 1, false, counters());
        for i in 0..3000u64 {
            assert!(one.insert(zkey(&files[0], i), bytes(8, 1)));
        }
        assert_eq!(one.entries(), [3000]);
        assert!((0..3000u64).all(|i| one.get(&zkey(&files[0], i)).is_some()));
    }

    #[test]
    fn dscache_check_counts_and_reports_mismatches() {
        let c = counters();
        let f = FileId::new("g:\\a.rpf", 1, 2);
        let cache = Cache::new(1 << 20, true, c);
        assert!(cache.checking());
        assert!(cache.compare(&key(&f, 0), &[1, 2, 3], &[1, 2, 3]));
        assert!(!cache.compare(&key(&f, 0), &[1, 2, 3], &[1, 9, 3]));
        assert!(!cache.compare(&key(&f, 0), &[1, 2, 3], &[1, 2]));
        assert_eq!(c.get(CACHE_CHECKED), 3);
        assert_eq!(c.get(CACHE_MISMATCHES), 2);
    }

    #[test]
    fn dscache_workers_share_entries_without_holding_the_lock() {
        let c = counters();
        let f = FileId::new("g:\\a.rpf", 1, 2);
        let cache = Arc::new(Cache::sharded(16 * 8 * charge(4096), 16, false, c));
        let threads: Vec<_> = (0..6)
            .map(|t| {
                let (cache, f) = (cache.clone(), f.clone());
                std::thread::spawn(move || {
                    for i in 0..2000u64 {
                        let offset = (i * 7 + t) % 300;
                        // Both kinds, at the same offsets.
                        let k = if i % 2 == 0 { key(&f, offset) } else { zkey(&f, offset) };
                        let v = (offset % 251) as u8 ^ if k.zlib() { 0x80 } else { 0 };
                        match cache.get(&k) {
                            // Every result is its own key's bytes, never another's.
                            Some(b) => assert!(b.iter().all(|&x| x == v)),
                            None => {
                                cache.insert(k.clone(), bytes(4096, v));
                            }
                        }
                        if i % 97 == 0 {
                            cache.remove(&k);
                        }
                    }
                })
            })
            .collect();
        threads.into_iter().for_each(|t| t.join().unwrap());
        assert!(cache.resident() <= 16 * 8 * charge(4096));
        assert_eq!(c.get(CACHE_RESIDENT_BYTES), cache.resident() as u64);
    }

    /// Admission 2: a key's first miss is not kept, only noted; its second
    /// is (if the brake allows), and a third request hits. With 1 every
    /// miss is kept; with 3 the third.
    #[test]
    fn dscache_admission_keeps_at_the_second_request() {
        use gdk_gpu::diag_ds::{CACHE_FIRST_SIGHT, CACHE_SEEN_KEYS, CACHE_ZLIB_FIRST_SIGHT};
        let c = counters();
        let f = FileId::new("g:\\a.rpf", 1, 2);
        let cache = Cache::sharded(1 << 20, 4, false, c).with_admission(2, 1024);
        let k = zkey(&f, 0);
        assert!(matches!(cache.look(&k, 64), Look::FirstSight));
        assert!(cache.get(&k).is_none(), "first sight: not kept");
        assert_eq!((c.get(CACHE_ZLIB_FIRST_SIGHT), c.get(CACHE_SEEN_KEYS)), (1, 1));
        assert!(matches!(cache.look(&k, 64), Look::Keep), "second request: kept");
        assert!(cache.insert(k.clone(), bytes(64, 5)));
        assert!(matches!(cache.look(&k, 64), Look::Hit(b) if b[0] == 5), "third: a hit");
        // BCPack the same, counted as its own kind.
        let b = key(&f, 0);
        assert!(matches!(cache.look(&b, 64), Look::FirstSight));
        assert!(matches!(cache.look(&b, 64), Look::Keep));
        assert_eq!((c.get(CACHE_FIRST_SIGHT), c.get(CACHE_ZLIB_FIRST_SIGHT), c.get(CACHE_SEEN_KEYS)), (1, 1, 2));
        // Evicted or dropped, a key known to the filter is kept at its next miss.
        cache.remove(&k);
        assert!(matches!(cache.look(&k, 64), Look::Keep));
        assert_eq!(cache.seen_keys(), 2);
        // 1: every miss kept, no filter.
        let one = Cache::sharded(1 << 20, 4, false, counters()).with_admission(1, 1024);
        assert!(matches!(one.look(&zkey(&f, 9), 64), Look::Keep));
        assert_eq!(one.seen_keys(), 0);
        // 3: the third request.
        let three = Cache::sharded(1 << 20, 4, false, counters()).with_admission(3, 1024);
        let k = zkey(&f, 7);
        let looks: Vec<_> = (0..3).map(|_| matches!(three.look(&k, 64), Look::Keep)).collect();
        assert_eq!(looks, [false, false, true]);
        // Fingerprints: every field counts.
        assert_ne!(zkey(&f, 0).fingerprint(), zkey(&f, 1).fingerprint());
        assert_ne!(zkey(&f, 0).fingerprint(), key(&f, 0).fingerprint());
        assert_ne!(Key::new(&f, 0, 100, 0, 4096, 1, 0).fingerprint(), Key::new(&f, 0, 100, 0, 4097, 1, 0).fingerprint());
        assert_ne!(Key::new(&f, 0, 100, 0, 4096, 1, 0).fingerprint(), Key::new(&f, 0, 101, 0, 4096, 1, 0).fingerprint());
        assert_ne!(Key::new(&f, 0, 100, 0, 4096, 7 << 1, 1).fingerprint(), Key::new(&f, 0, 100, 0, 4096, 7 << 1, 2).fingerprint());
        assert_ne!(zkey(&f, 0).fingerprint(), zkey(&FileId::new("g:\\a.rpf", 1, 3), 0).fingerprint());
    }

    /// The seen filter keeps two generations of `per_gen` keys: when the
    /// newer one fills, the older is cleared and they swap, so a key noted
    /// one generation back still counts and one two back is forgotten.
    #[test]
    fn dscache_seen_filter_rotates() {
        let mut seen = Seen::new(4);
        for fp in 0..4u64 {
            assert_eq!(seen.note(fp), (1, 1, 0));
        }
        // The fourth filled the newer one: it is now the older, the newer empty.
        assert_eq!((seen.newer.len(), seen.older.len()), (0, 4));
        // Known one generation back: its second sight (copied to the newer).
        assert_eq!(seen.note(0), (2, 1, 0));
        assert_eq!(seen.note(0), (3, 0, 0));
        assert_eq!(seen.note(10), (1, 1, 0));
        assert_eq!(seen.note(11), (1, 1, 0));
        // The newer one full again: the older (0..4) cleared, 4 entries dropped.
        assert_eq!(seen.note(12), (1, 1, 4));
        assert_eq!(seen.len(), 4);
        // 1 was two generations back: forgotten, a first sight again; 0 was copied forward.
        assert_eq!(seen.note(1).0, 1);
        assert_eq!(seen.note(0).0, 4);
        // The tables never grew past their first size.
        let cap = seen.newer.capacity();
        for fp in 100..200u64 {
            seen.note(fp);
        }
        assert_eq!(seen.newer.capacity(), cap);
        assert!(seen.len() <= 8);
        // Through a cache: one shard of 4 keys per generation; the level
        // counter follows the filter's size.
        let c = counters();
        let f = FileId::new("g:\\a.rpf", 1, 2);
        let cache = Cache::sharded(1 << 20, 1, false, c).with_admission(2, 4);
        for i in 0..4 {
            assert!(matches!(cache.look(&zkey(&f, i), 64), Look::FirstSight));
        }
        for i in 10..14 {
            assert!(matches!(cache.look(&zkey(&f, i), 64), Look::FirstSight));
        }
        assert!(matches!(cache.look(&zkey(&f, 0), 64), Look::FirstSight), "forgotten after two rotations");
        assert!(matches!(cache.look(&zkey(&f, 13), 64), Look::Keep), "one generation back: remembered");
        assert_eq!(c.get(gdk_gpu::diag_ds::CACHE_SEEN_KEYS), cache.seen_keys() as u64);
    }

    /// The growth brake: bytes kept per second of the cache's clock stay
    /// within the limit; a new second starts from 0; a result larger than
    /// the limit is never kept; a late clock reading counts into the later
    /// second; 0 is off. Through a cache: an admitted miss past it is
    /// counted as ramp-skipped, not kept.
    #[test]
    fn dscache_ramp_bounds_bytes_kept_per_second() {
        let ramp = Ramp::new(1000);
        assert!(ramp.take(600, 0) && ramp.take(400, 0));
        assert!(!ramp.take(1, 0), "the second is full");
        assert!(ramp.take(1000, 1), "a new second");
        assert!(!ramp.take(1, 0), "a late reading counts into second 1");
        assert!(!ramp.take(1001, 5), "larger than the limit");
        assert!(ramp.take(1, 5));
        let off = Ramp::new(0);
        assert!((0..100).all(|_| off.take(1 << 30, 0)));
        // Shared by workers: never more than the limit in one second.
        let ramp = Arc::new(Ramp::new(1 << 20));
        let taken: u64 = (0..6)
            .map(|_| {
                let ramp = ramp.clone();
                std::thread::spawn(move || (0..1000).filter(|_| ramp.take(4096, 7)).count() as u64 * 4096)
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|t| t.join().unwrap())
            .sum();
        assert_eq!(taken, 1 << 20);
        let c = counters();
        let f = FileId::new("g:\\a.rpf", 1, 2);
        let cache = Cache::sharded(1 << 20, 1, false, c).with_admission(1, 0).with_ramp(1000);
        assert!(matches!(cache.look(&zkey(&f, 0), 2000), Look::Ramp));
        assert!(matches!(cache.look(&key(&f, 0), 2000), Look::Ramp));
        assert_eq!((c.get(gdk_gpu::diag_ds::CACHE_ZLIB_RAMP_SKIPPED), c.get(gdk_gpu::diag_ds::CACHE_RAMP_SKIPPED)), (1, 1));
        // With admission, first sight comes before the brake (not counted against it).
        let cache = Cache::sharded(1 << 20, 1, false, counters()).with_admission(2, 64).with_ramp(1000);
        assert!(matches!(cache.look(&zkey(&f, 0), 2000), Look::FirstSight));
        assert!(matches!(cache.look(&zkey(&f, 0), 2000), Look::Ramp));
    }

    /// BCPack's settings: read only with zlib-only caching (1024 MiB of its
    /// own, admission 1, off the brake by default; 0 MiB shares the cap);
    /// without it BCPack-only is the cache as before them, and the
    /// settings of e7c36c1's policy with zlib on give its cache.
    #[test]
    fn dscache_bcpack_settings_and_the_bcpack_only_mode() {
        let s = |mb, admit, ramp| BcpackSettings { mb, admit, ramp };
        assert_eq!(bcpack_settings(true, None, None, false, 2), s(1024, 1, false));
        assert_eq!(bcpack_settings(true, Some("0"), Some("2"), true, 2), s(0, 2, true));
        assert_eq!(bcpack_settings(true, Some(" 1536 "), Some("9"), false, 2), s(1536, 8, false));
        assert_eq!(bcpack_settings(true, Some("1"), Some("0"), false, 2), s(64, 1, false));
        assert_eq!(bcpack_settings(true, Some("1g"), Some("one"), false, 2), s(1024, 1, false));
        // Without zlib-only caching: nothing of its own, the cache's admission, under the brake.
        assert_eq!(bcpack_settings(false, Some("512"), Some("3"), false, 2), s(0, 2, true));
        assert_eq!(bcpack_settings(false, None, None, false, 1), s(0, 1, true));

        // The cache as `init` made it before BCPack's settings, and as it does now.
        let old = |zlib: bool, cap: usize, admit: u8| {
            Cache::new(cap, false, counters()).with_zlib(zlib).with_min(7).with_admission(admit, FILTER_KEYS).with_ramp(32 << 20)
        };
        let same = |a: &Cache, b: &Cache| {
            assert!(a.zlib_own.is_none() && b.zlib_own.is_none());
            assert_eq!((a.main.shards.len(), a.main.shard_cap, a.cap), (b.main.shards.len(), b.main.shard_cap, b.cap));
            assert_eq!((a.admit, a.min, a.ramp.limit, a.ramp_bcpack), (b.admit, b.min, b.ramp.limit, b.ramp_bcpack));
            assert_eq!(a.main.lock(0).seen.per_gen, b.main.lock(0).seen.per_gen);
            assert_eq!(a.zlib(), b.zlib());
        };
        let cap = 256 << 20;
        for admit in [1, 2] {
            // BCPack-only, whatever BCPack's own switches say.
            let bc = bcpack_settings(false, Some("512"), Some("3"), false, admit);
            let now = Cache::configured(cap, false, counters(), false, 7, admit, 32 << 20, bc);
            same(&now, &old(false, cap, admit));
            assert!(now.ramp_bcpack && now.admit == [admit, admit]);
        }
        // zlib on with BCPACK_MB=0 BCPACK_ADMIT=2 BCPACK_RAMP=1: e7c36c1's default.
        let bc = bcpack_settings(true, Some("0"), Some("2"), true, 2);
        same(&Cache::configured(cap, false, counters(), true, 7, 2, 32 << 20, bc), &old(true, cap, 2));
        // zlib on by default: two budgets (BCPack's of its own shards), the
        // zlib-only one with its filter, BCPack's without.
        let bc = bcpack_settings(true, None, None, false, 2);
        let split = Cache::configured(2048 << 20, false, counters(), true, 0, 2, 32 << 20, bc);
        let own = split.zlib_own.as_ref().unwrap();
        assert_eq!((split.main.shards.len(), split.main.cap), (8, 1024 << 20));
        assert_eq!((own.shards.len(), own.cap, split.cap), (16, 2048 << 20, 3072 << 20));
        assert_eq!((split.admit, split.ramp_bcpack), ([1, 2], false));
        assert_eq!((split.main.lock(0).seen.per_gen, own.lock(0).seen.per_gen), (0, FILTER_KEYS / 16));
        // BCPack admission above 1 in its own budget: its own smaller filter.
        let bc = bcpack_settings(true, None, Some("2"), false, 2);
        let split = Cache::configured(2048 << 20, false, counters(), true, 0, 2, 32 << 20, bc);
        let shard = split.main.lock(0);
        assert_eq!(shard.seen.per_gen, BCPACK_FILTER_KEYS / 8);
        assert_eq!(shard.seen.newer.capacity(), shard.seen.per_gen, "2^14 buckets");
    }

    /// A cache as `init` makes it with zlib-only caching on, small: BCPack
    /// in `bcpack` bytes of its own (one shard), zlib-only results in `zlib`
    /// (one shard), zlib admission 2, the brake `ramp` bytes per second.
    fn split(bcpack: usize, zlib: usize, ramp: u64, c: &'static CacheCounters) -> Cache {
        Cache::sharded(bcpack, 1, false, c)
            .with_zlib_budget(zlib, 1)
            .with_zlib(true)
            .with_kind_admission(true, 2, 1024)
            .with_kind_admission(false, 1, BCPACK_FILTER_KEYS)
            .with_ramp(ramp)
            .with_bcpack_ramp(false)
    }

    /// Separate budgets: a BCPack result is kept at its first request, a
    /// zlib-only one at its second; each a hit at the next.
    #[test]
    fn dscache_bcpack_is_kept_at_first_sight_zlib_at_the_second() {
        use gdk_gpu::diag_ds::{CACHE_FIRST_SIGHT, CACHE_ZLIB_FIRST_SIGHT};
        let c = counters();
        let f = FileId::new("g:\\a.rpf", 1, 2);
        let cache = split(1 << 20, 1 << 20, 0, c);
        let (b, z) = (key(&f, 0), zkey(&f, 0));
        assert!(matches!(cache.look(&b, 64), Look::Keep), "BCPack: kept on first sight");
        assert!(cache.insert(b.clone(), bytes(64, 1)));
        assert!(matches!(cache.look(&b, 64), Look::Hit(x) if x[0] == 1));
        assert!(matches!(cache.look(&z, 64), Look::FirstSight), "zlib-only: noted first");
        assert!(matches!(cache.look(&z, 64), Look::Keep));
        assert!(cache.insert(z.clone(), bytes(64, 2)));
        assert!(matches!(cache.look(&z, 64), Look::Hit(x) if x[0] == 2));
        assert_eq!((c.get(CACHE_FIRST_SIGHT), c.get(CACHE_ZLIB_FIRST_SIGHT)), (0, 1));
        assert_eq!(cache.seen_keys(), 1, "only the zlib-only key in a filter");
    }

    /// Separate budgets: however many zlib-only results come, no BCPack
    /// result is evicted, and the other way round; each budget evicts its
    /// own oldest; the counters give each kind's share.
    #[test]
    fn dscache_budgets_never_evict_each_other() {
        use gdk_gpu::diag_ds::{CACHE_ZLIB_EVICTED_BYTES, CACHE_ZLIB_RESIDENT_BYTES};
        let c = counters();
        let f = FileId::new("g:\\a.rpf", 1, 2);
        let cache = split(4 * charge(1000), 4 * charge(1000), 0, c);
        for i in 0..4 {
            assert!(cache.insert(key(&f, i), bytes(1000, i as u8)));
        }
        for i in 0..100 {
            assert!(cache.insert(zkey(&f, i), bytes(1000, 1)));
        }
        assert!((0..4).all(|i| cache.get(&key(&f, i)).is_some()), "zlib-only inserts evicted BCPack");
        assert!((96..100).all(|i| cache.get(&zkey(&f, i)).is_some()) && cache.get(&zkey(&f, 95)).is_none());
        assert_eq!((c.get(CACHE_EVICTED_BYTES), c.get(CACHE_ZLIB_EVICTED_BYTES)), (96_000, 96_000));
        for i in 4..100 {
            assert!(cache.insert(key(&f, i), bytes(1000, 2)));
        }
        assert!((96..100).all(|i| cache.get(&zkey(&f, i)).is_some()), "BCPack inserts evicted zlib-only");
        assert!((96..100).all(|i| cache.get(&key(&f, i)).is_some()) && cache.get(&key(&f, 0)).is_none());
        assert_eq!((c.get(CACHE_EVICTED_BYTES), c.get(CACHE_ZLIB_EVICTED_BYTES)), (192_000, 96_000));
        assert_eq!(cache.resident(), 8 * charge(1000));
        assert_eq!((c.get(CACHE_RESIDENT_BYTES), c.get(CACHE_ZLIB_RESIDENT_BYTES)), (8 * charge(1000) as u64, 4 * charge(1000) as u64));
        cache.remove(&zkey(&f, 99));
        cache.remove(&key(&f, 99));
        assert_eq!((c.get(CACHE_RESIDENT_BYTES), c.get(CACHE_ZLIB_RESIDENT_BYTES)), (6 * charge(1000) as u64, 3 * charge(1000) as u64));
        // A result larger than its budget's shard: not kept, nothing evicted.
        assert!(!cache.insert(key(&f, 1000), bytes(5 * charge(1000), 3)));
        assert_eq!(cache.resident(), 6 * charge(1000));
        // One shared cap (BCPACK_MB=0): the zlib-only share is still counted.
        let c = counters();
        let one = Cache::sharded(2 * charge(1000), 1, false, c);
        assert!(one.insert(zkey(&f, 0), bytes(1000, 1)) && one.insert(key(&f, 0), bytes(1000, 1)));
        assert!(one.insert(key(&f, 1), bytes(1000, 1)), "evicts the zlib-only one");
        assert_eq!((c.get(CACHE_ZLIB_EVICTED_BYTES), c.get(CACHE_ZLIB_RESIDENT_BYTES)), (1000, 0));
        assert_eq!(c.get(CACHE_RESIDENT_BYTES), 2 * charge(1000) as u64);
    }

    /// Separate budgets under workers inserting both kinds at once: each
    /// budget's shards stay within their share, the levels match.
    #[test]
    fn dscache_each_budget_holds_its_cap_under_concurrent_inserts() {
        use gdk_gpu::diag_ds::CACHE_ZLIB_RESIDENT_BYTES;
        let c = counters();
        let f = FileId::new("g:\\a.rpf", 1, 2);
        let (bcpack_cap, zlib_cap) = (4 * 6 * charge(4096), 8 * 10 * charge(2048));
        let cache = Arc::new(
            Cache::sharded(bcpack_cap, 4, false, c)
                .with_zlib_budget(zlib_cap, 8)
                .with_zlib(true)
                .with_bcpack_ramp(false),
        );
        let threads: Vec<_> = (0..8u64)
            .map(|t| {
                let (cache, f) = (cache.clone(), f.clone());
                std::thread::spawn(move || {
                    for i in 0..3000u64 {
                        let k = if (i + t) % 3 == 0 { key(&f, t << 32 | i) } else { zkey(&f, t << 32 | i) };
                        let n = if k.zlib() { 2048 } else { 4096 };
                        cache.insert(k.clone(), bytes(n, 1));
                        if i % 7 == 0 {
                            cache.remove(&k);
                        }
                    }
                })
            })
            .collect();
        threads.into_iter().for_each(|t| t.join().unwrap());
        let own = cache.zlib_own.as_ref().unwrap();
        for (budget, share) in [(&cache.main, bcpack_cap / 4), (own, zlib_cap / 8)] {
            for i in 0..budget.shards.len() {
                let shard = budget.lock(i);
                assert!(shard.resident <= share, "{} > {share}", shard.resident);
                assert!(shard.map.keys().all(|k| k.zlib() == std::ptr::eq(budget, own)), "a key in the other kind's budget");
            }
        }
        let zlib_resident: usize = (0..own.shards.len()).map(|i| own.lock(i).resident).sum();
        assert!(cache.resident() <= bcpack_cap + zlib_cap);
        assert_eq!(c.get(CACHE_RESIDENT_BYTES), cache.resident() as u64);
        assert_eq!(c.get(CACHE_ZLIB_RESIDENT_BYTES), zlib_resident as u64);
    }

    /// With zlib-only caching BCPack is off the brake by default: its
    /// misses are kept past it and its bytes are not counted against it;
    /// `..._BCPACK_RAMP=1` puts it back.
    #[test]
    fn dscache_the_brake_does_not_count_bcpack() {
        use gdk_gpu::diag_ds::{CACHE_RAMP_SKIPPED, CACHE_ZLIB_RAMP_SKIPPED};
        let c = counters();
        let f = FileId::new("g:\\a.rpf", 1, 2);
        let cache = split(1 << 20, 1 << 20, 1000, c);
        // BCPack: larger than the brake, and many: all kept.
        assert!(matches!(cache.look(&key(&f, 0), 2000), Look::Keep));
        assert!((1..50).all(|i| matches!(cache.look(&key(&f, i), 600), Look::Keep)));
        // zlib-only: the brake's whole second is still there (BCPack took none of it).
        let z = |i| zkey(&f, i);
        for i in 0..3 {
            assert!(matches!(cache.look(&z(i), 600), Look::FirstSight));
        }
        let looks: Vec<_> = (0..3).map(|i| matches!(cache.look(&z(i), 400), Look::Keep)).collect();
        // 400 + 400 within 1000 (unless the clock turned a second), the third not.
        assert!(looks[0] && (looks[1] || looks[2]), "{looks:?}");
        assert_eq!(c.get(CACHE_RAMP_SKIPPED), 0);
        assert!(c.get(CACHE_ZLIB_RAMP_SKIPPED) <= 1);
        // Put back under the brake.
        let c = counters();
        let back = split(1 << 20, 1 << 20, 1000, c).with_bcpack_ramp(true);
        assert!(matches!(back.look(&key(&f, 0), 2000), Look::Ramp));
        assert_eq!(c.get(CACHE_RAMP_SKIPPED), 1);
    }

    /// The resident level is added under the shard's lock, before another
    /// worker can evict the entry, so it never wraps below 0 (and the
    /// counter itself saturates).
    #[test]
    fn dscache_resident_level_never_wraps() {
        let c = counters();
        let f = FileId::new("g:\\a.rpf", 1, 2);
        // One shard holding two entries: every insert evicts another worker's.
        let cache = Arc::new(Cache::sharded(2 * charge(256), 1, false, c));
        let low = Arc::new(AtomicU64::new(0));
        let threads: Vec<_> = (0..6u64)
            .map(|t| {
                let (cache, f, low) = (cache.clone(), f.clone(), low.clone());
                std::thread::spawn(move || {
                    for i in 0..3000u64 {
                        cache.insert(zkey(&f, t << 32 | i), bytes(256, 1));
                        let r = c.get(CACHE_RESIDENT_BYTES);
                        if r > 1 << 40 {
                            low.fetch_add(1, Relaxed);
                        }
                        if i % 5 == 0 {
                            cache.remove(&zkey(&f, t << 32 | i));
                        }
                    }
                })
            })
            .collect();
        threads.into_iter().for_each(|t| t.join().unwrap());
        assert_eq!(low.load(Relaxed), 0, "the level wrapped");
        assert_eq!(c.get(CACHE_RESIDENT_BYTES), cache.resident() as u64);
        let c = counters();
        c.sub(CACHE_RESIDENT_BYTES, 5);
        assert_eq!(c.get(CACHE_RESIDENT_BYTES), 0);
    }
}
