#!/bin/sh
# play.sh - start a title with the play stack described in README.md.
#
# Set the four variables below (or pass them in the environment), then run ./play.sh [extra gdk-run arguments].
# Every switch below is off by default in the code; this file is where the played set is turned on.
# A value you export before starting wins wherever a line uses ${NAME:-default}; lines with a plain NAME=value
# pin the value of the play stack.

# --- set these ------------------------------------------------------------------------------------------------
REPO="${REPO:-$(cd "$(dirname "$0")" && pwd)}"   # this repository
DATA_DIR="${DATA_DIR:-}"                         # outside the repository: Wine prefix, caches, saves, logs
PACKAGE_DIR="${PACKAGE_DIR:-}"                   # the title's package folder
TITLE_EXE="${TITLE_EXE:-}"                       # the executable's file name inside PACKAGE_DIR
WINE="${WINE:-$REPO/target/wine-cx/bin/wine}"    # Wine built by ./setup.sh (see README section 4)
# ---------------------------------------------------------------------------------------------------------------

die() { echo "play.sh: $*" >&2; exit 1; }
[ -n "$DATA_DIR" ] || die "set DATA_DIR (a folder outside the repository)"
[ -n "$PACKAGE_DIR" ] && [ -n "$TITLE_EXE" ] || die "set PACKAGE_DIR and TITLE_EXE"
LOG_DIR="${LOG_DIR:-$DATA_DIR/logs}"
# run.sh turns only absolute POSIX paths into Wine paths, and this script changes directory before the run.
for p in "$DATA_DIR" "$PACKAGE_DIR" "$LOG_DIR"; do
    case "$p" in /*) ;; *) die "use absolute paths (starting with /): $p" ;; esac
done
[ -f "$PACKAGE_DIR/$TITLE_EXE" ] || die "not found: $PACKAGE_DIR/$TITLE_EXE"
[ -x "$WINE" ] || die "no Wine at $WINE (run ./setup.sh, or set WINE)"
case "$DATA_DIR" in "$REPO"|"$REPO"/*) die "DATA_DIR must be outside the repository" ;; esac
if ps -Ao comm | grep -q 'gdk-run\.exe$'; then
    die "a title is already running (gdk-run.exe); quit it first"
fi

# --- preflight: warns only ----------------------------------------------------------------------------------------
warn() { echo "play.sh: warning: $*" >&2; }
wire="$(sysctl -n vm.global_user_wire_limit 2>/dev/null)"
if [ "$wire" != 68719476736 ]; then
    warn "vm.global_user_wire_limit is '$wire', not 68719476736. It resets on every reboot; without it fps fell to 2-15 on the test machine. Set it with: sudo sysctl vm.global_user_wire_limit=68719476736"
fi
free_pct="$(memory_pressure 2>/dev/null | tail -1 | sed -n 's/.*percentage: *\([0-9][0-9]*\)%.*/\1/p')"
if [ -z "$free_pct" ]; then
    warn "could not read free memory (memory_pressure)"
elif [ "$free_pct" -lt 50 ]; then
    warn "free memory is ${free_pct}% (the test runs started at 50% or more); close heavy apps first"
fi
swap_mb="$(sysctl -n vm.swapusage 2>/dev/null | awk '{for (i = 1; i < NF; i++) if ($i == "used") { v = $(i + 2); u = substr(v, length(v)); n = v + 0; if (u == "G") n *= 1024; else if (u == "K") n /= 1024; printf "%d", n; exit }}')"
if [ -n "$swap_mb" ] && [ "$swap_mb" -gt 2048 ]; then
    warn "swap in use is ${swap_mb} MB (the test runs started at 2048 MB or less)"
fi

# --- data, build ---------------------------------------------------------------------------------------------------
export WINE
export WINEPREFIX="${WINEPREFIX:-$DATA_DIR/wineprefix}"
export MACBOX_DATA_DIR="${MACBOX_DATA_DIR:-$DATA_DIR/data}"      # saves: <MACBOX_DATA_DIR>/<title id>/saves
export MACBOX_CACHE_DIR="${MACBOX_CACHE_DIR:-$DATA_DIR/cache}"   # translated shaders, early pipeline list
export MACBOX_METAL_CACHE="${MACBOX_METAL_CACHE:-$DATA_DIR/metal-cache}"   # MTLBinaryArchive shards
mkdir -p "$WINEPREFIX" "$MACBOX_DATA_DIR" "$MACBOX_CACHE_DIR" "$MACBOX_METAL_CACHE" "$LOG_DIR" || exit 1
# tools/macos/run.sh runs `cargo build` at every launch (no work when nothing changed); keep its output here.
export CARGO_TARGET_DIR="$REPO/target"
# Builds at launch (the Metal bridge) used the Command Line Tools on the test machine.
[ -d /Library/Developer/CommandLineTools ] && export DEVELOPER_DIR="${DEVELOPER_DIR:-/Library/Developer/CommandLineTools}"

# --- upstream switches, as played -----------------------------------------------------------------------------------
export MACBOX_NMT_PAGES="${MACBOX_NMT_PAGES:-copies,views,heaps}"
export MACBOX_METAL_SERIAL_COMPUTE="${MACBOX_METAL_SERIAL_COMPUTE:-direct}"
export MACBOX_HALVES_ORDER="${MACBOX_HALVES_ORDER:-1}"
export MACBOX_METALFX_FG="${MACBOX_METALFX_FG:-1}"          # MetalFX frame interpolation
export MACBOX_TEXTURE_BACK="${MACBOX_TEXTURE_BACK:-1}"
export MACBOX_HOT_OPEN="${MACBOX_HOT_OPEN:-4}"
export MACBOX_METAL_STATS="${MACBOX_METAL_STATS:-1}"       # profiler level 1: counters (and the timers below)
# PR #92's switches, off.
export MACBOX_METAL_CLEAN_VERIFY="${MACBOX_METAL_CLEAN_VERIFY:-0}"
export MACBOX_METAL_AMORTIZE_VIEW_PRUNE="${MACBOX_METAL_AMORTIZE_VIEW_PRUNE:-0}"

# --- additions (README section 8; all tunables: docs/neonframes-switches.md) ---------------------------------------
# 8.2 deferred residency updates; the other residency variants stay off.
export MACBOX_METAL_RES_DEFER="${MACBOX_METAL_RES_DEFER:-1}"
export MACBOX_METAL_RES_EAGER="${MACBOX_METAL_RES_EAGER:-0}"
export MACBOX_METAL_RES_PREWARM_HEAP="${MACBOX_METAL_RES_PREWARM_HEAP:-0}"
export MACBOX_METAL_RES_EAGER_MAIN="${MACBOX_METAL_RES_EAGER_MAIN:-0}"
# 8.3 DirectStorage decode cache: BCPack in 1 GiB, zlib-only results in 2 GiB.
export MACBOX_DSTORAGE_MEMCACHE="${MACBOX_DSTORAGE_MEMCACHE:-1}"
export MACBOX_DSTORAGE_MEMCACHE_ZLIB="${MACBOX_DSTORAGE_MEMCACHE_ZLIB:-1}"
export MACBOX_DSTORAGE_MEMCACHE_MB="${MACBOX_DSTORAGE_MEMCACHE_MB:-2048}"
export MACBOX_DSTORAGE_MEMCACHE_BCPACK_MB="${MACBOX_DSTORAGE_MEMCACHE_BCPACK_MB:-1024}"
# 8.4 mip follow and 8.5 unnamed-texture rule (the second needs the first).
export MACBOX_TEX_FOLLOW_MIN=1 MACBOX_TEX_FOLLOW_NARROW_FRAMES=8
export MACBOX_TEX_SKIP_UNNAMED=1
# 8.6 per-frame caps on releases and evictions; the shared held-back limit raised to 16384 MiB (effectively off).
export MACBOX_REAP_MAX_PER_FRAME=2000 MACBOX_EVICT_MAX_PER_PASS=1024 MACBOX_RES_REMOVE_LAZY=1
export MACBOX_HELD_LIMIT_MIB=16384
# Changes to report the title's own memory only: off.
export MACBOX_XMEM_WS_TITLE_ONLY=0
unset MACBOX_XMEM_WS_WALK
# 8.7 interior lighting (upstream PR #53): GPU +7 ms a frame, about 2 fps less where the GPU is the limit, none in fast driving; MACBOX_BVH_ADDRESS=0 ./play.sh turns it off.
export MACBOX_BVH_ADDRESS="${MACBOX_BVH_ADDRESS:-1}"
# Never from your shell: MACBOX_BVH_MISS=1 makes every ray miss (and translates every shader again); the builder stays at run.sh's default (1).
unset MACBOX_BVH_MISS MACBOX_BVH_BUILDER
# 8.8 distant vegetation: commit the command buffer before the cull's indirect dispatch. The value names a compute
# program of YOUR title, so none ships here (README 8.8 says how to find it); it comes from your environment:
# MACBOX_DRAIN_BEFORE=<hash prefix> ./play.sh
if [ -n "${MACBOX_DRAIN_BEFORE:-}" ]; then
    export MACBOX_DRAIN_BEFORE
else
    unset MACBOX_DRAIN_BEFORE
    echo "play.sh: note: MACBOX_DRAIN_BEFORE is not set; distant vegetation may flicker (README 8.8)" >&2
fi
# Its log-only helper takes a lock on every indirect dispatch: never from your shell, only for a run started with
# DRAIN_LOG=1 ./play.sh
if [ "${DRAIN_LOG:-0}" = 1 ]; then export MACBOX_DRAIN_BEFORE_LOG=1; else unset MACBOX_DRAIN_BEFORE_LOG; fi
# Blur while the camera stands still (README section 12, item 8), worked around: upstream's MACBOX_SKIP_PIPELINES
# pointed at the title's depth-of-field composite (no depth of field at all then). The 16-digit pixel shader hash
# belongs to YOUR title, so none ships; it comes from your environment: MACBOX_SKIP_PIPELINES=<hash> ./play.sh
if [ -n "${MACBOX_SKIP_PIPELINES:-}" ]; then
    export MACBOX_SKIP_PIPELINES
else
    unset MACBOX_SKIP_PIPELINES
    echo "play.sh: note: MACBOX_SKIP_PIPELINES is not set; part of the picture may stay out of focus while the camera stands still (README section 12, item 8)" >&2
fi

# --- instrumentation (README section 7), as played ------------------------------------------------------------------
# Stopwatch timers and gap tracker: on (with MACBOX_METAL_STATS=1).
export MACBOX_DIAG_TIMERS="${MACBOX_DIAG_TIMERS:-1}"
export MACBOX_DIAG_GAPS="${MACBOX_DIAG_GAPS:-1}"
export MACBOX_DIAG_GAP_MS="${MACBOX_DIAG_GAP_MS:-20}"
# Slow steps, lock histograms, per-call phases: off.
export MACBOX_DIAG_STEPS="${MACBOX_DIAG_STEPS:-0}"
export MACBOX_DIAG_BUILDING_HIST="${MACBOX_DIAG_BUILDING_HIST:-0}"
export MACBOX_DIAG_PHASES="${MACBOX_DIAG_PHASES:-0}"
# Heartbeat probe and memory account: off.
export MACBOX_DIAG_HEARTBEAT=0
unset MACBOX_DIAG_HEARTBEAT_US MACBOX_DIAG_HEARTBEAT_W_US
export MACBOX_DIAG_ACCT=0
unset MACBOX_DIAG_ACCT_WALK_S
stamp="$(date +%Y%m%d-%H%M%S)"
# DirectStorage request log (BCPack requests, one text file per run): on, as played.
# Remove this line to drop the file; nothing else depends on it.
export MACBOX_DIAG_DS_REQUESTS="${MACBOX_DIAG_DS_REQUESTS:-Z:$(printf '%s' "$LOG_DIR/ds-$stamp.txt" | tr '/' '\\')}"

# --- run -----------------------------------------------------------------------------------------------------------
CONSOLE="${CONSOLE:-series-s}"
log="$LOG_DIR/play-$stamp.log"
echo "log: $log"
{
    echo "# $(date) $(git -C "$REPO" rev-parse --short HEAD 2>/dev/null) play.sh console=$CONSOLE"
    env | grep -E '^(MACBOX_|WINE|CONSOLE=)' | sort | sed 's/^/# env /'
} > "$log"
cd "$REPO" || exit 1
exec tools/macos/run.sh run --execute "$PACKAGE_DIR/$TITLE_EXE" --console "$CONSOLE" "$@" >> "$log" 2>&1
