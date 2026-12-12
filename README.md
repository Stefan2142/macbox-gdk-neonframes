# macbox-gdk-neonframes

By [Stefan2142](https://github.com/Stefan2142) · [@sizzle_png on X](https://x.com/sizzle_png)

A personal fork of [macbox-gdk](https://github.com/0xjohnnydev/macbox-gdk), which runs Xbox Series (GDK)
executables on Apple Silicon Macs: an x86_64 Windows executable under Wine and Rosetta 2, with a native Metal
backend.

> ## A third of the stutter. Same frame rate.
> **The smoothest macbox-gdk build we have ever measured. Put against upstream and against the other fork we
> tested, it hitches about 3× less than either.**
>
> | Measured against | Time lost to hitches | Frames of 150 ms or more | Long frames per minute | Worst frame |
> |---|---|---|---|---|
> | [upstream macbox-gdk](https://github.com/0xjohnnydev/macbox-gdk) at `5558f45` (six runs) | **3.7× less** | **3.3× fewer** | **3.3× fewer** | **55 % shorter** in a typical run |
> | [srt54558's fork](https://github.com/srt54558/macbox-gdk) at `332cf60` (one pair of runs) | **3.7× less** | **3.8× fewer** | **3.2× fewer** | **47 % shorter** (164 ms against 311 ms) |
>
> Same machine, same save, same stretch of the game, same output resolution. The frame rate is the same as both,
> because the GPU sets it; memory use is not lower (2–3 GiB more than either, for the decode cache). Numbers,
> method and caveats are in [section 2](#2-comparison-with-upstream-and-with-another-fork).

- **Base.** Upstream commit `5558f45`, plus:
  - three open upstream pull requests;
  - one fix described in an upstream issue;
  - one threshold change taken from another fork of upstream.

  See [section 6](#6-the-base-that-is-played).
- **Additions.** Deferred residency updates, an in-memory cache of decoded DirectStorage data, two texture-upload
  rules, per-frame caps on memory release, the interior-lighting fix of upstream PR #53 behind a switch, a fix for
  flickering distant vegetation that you point at your title's cull program, and a set of diagnostics.
  - Every addition of this fork sits behind its own switch and is **off by default in the code**.
  - `play.sh` turns on the set that was played. The vegetation fix needs a value for your title, which you find
    and pass yourself (8.8).
  - Two small changes have no switch and are always on: the threshold change in the base, and page-table entries
    written in one 8-byte store (8.7).
- **A workaround in the played set.** Part of the picture stayed out of focus while the camera stood still.
  `play.sh` passes upstream's `MACBOX_SKIP_PIPELINES` from your environment; pointed at the title's
  depth-of-field composite, it removes the blur and with it all depth of field. Like 8.8, the value belongs to your
  title and is not shipped ([section 12](#12-known-problems-and-what-is-still-to-be-done), item 8).
- **How the fixes were found.** Most of them exist because the instrumentation built for this work
  ([section 7](#7-the-instrumentation-how-the-problems-were-found)) showed where the time and the memory went.
- **Licence.** GPL-3.0-or-later, the same as upstream (see `LICENSE` and `docs/provenance.md`).
- **Other documents.**
  - Upstream's own README: [`docs/README.upstream.md`](docs/README.upstream.md).
  - Upstream's macOS guide: [`docs/macos.md`](docs/macos.md).
  - The complete list of this fork's switches: [`docs/neonframes-switches.md`](docs/neonframes-switches.md).
- **Compared with upstream and with another fork:** the same frame rate, about **3× fewer long frames per
  minute** than either, and a shorter worst frame in every run
  ([section 2](#2-comparison-with-upstream-and-with-another-fork)). Those runs were made without the interior-lighting
  fix (8.7), which `play.sh` now turns on: it adds about 7 ms of GPU time a frame, which costs about 2 fps where the
  GPU is the limit and none in fast driving. They were also made without the vegetation fix (8.8), which cost
  0.09 ms of CPU a frame in its one run, and without the depth-of-field workaround (section 12, item 8).
- **Scope.** A personal experiment. It was tested on **one machine** ([section 3](#3-test-machine-and-software)),
  with one title, by one player. Nothing here has been checked on another Mac.

You need your own copy of a title. This repository contains no game files and no saves.

---

## 1. What this is, and where the numbers come from

The play stack is made of three parts:
- upstream `5558f45` with the base changes in section 6;
- the additions in [section 8](#8-the-additions);
- the run settings in [section 5](#5-run-settings), which `play.sh` sets.

**Where the numbers come from.**
- Section 8: each addition was measured on the build as it stood on the day it was tested, so earlier builds
  without the later additions. Each subsection names what differed.
- Sections 11 and 12: runs of the play stack, or of the build just before it, which lacked the unnamed-texture
  rule or the caps in some runs. Some runs had the heartbeat probe, the memory account or the GPU profiler on.

**How they are read.**
- Fps is the `fps=` field of the 5-second `metal frame summary` log line.
- Frame times come from `metal long frame` lines. A long frame is 100 ms or more.
- Where a number comes from one run or one pair of runs, the text says so.
- Runs on one machine vary: between repeated aims in the same session the spread was about 80 ms.

## 2. Comparison with upstream and with another fork

Eight short runs on 2026-12-09 on the same machine, with the same save and the same stretch of the game: three of
upstream's unmodified build, one of [srt54558's fork](https://github.com/srt54558/macbox-gdk), and four of this
fork. The numbers are small samples from one machine and one player; read them as that.

| Measure | upstream `5558f45`, unmodified | srt54558's fork, `main` at `332cf60` | this fork's play stack |
|---|---|---|---|
| **time spent in long frames** | 1.2 % | 1.8 % | **0.3–0.5 %** |
| **frames of 150 ms or more, per minute** | 1.4 | 1.8 | **0.4–0.5** |
| **long frames (≥100 ms) per minute** | 4.6 | 7.6 | **1.4–2.4** |
| **worst frame of a typical run** | 368 ms | 311 ms | **164–166 ms** |
| fps, median of 5 s windows | 25.7–26.4 | 25.1 | 25.5–28.3 |
| GPU time per frame, median | 34.6–35.3 ms | 33.7 ms | 33.9–34.5 ms |
| machine wired memory, peak | 27.1–28.4 GiB | 26.8 GiB | 26.3–27.8 GiB |
| process memory footprint, peak | 26.5–27.8 GiB | 26.3 GiB | 25.5–29.7 GiB |
| runs, time in the world | 3 runs, 10.5 min | 1 run, 3.8 min | 4 runs, 17.9 min |

This fork was played in two sessions: three runs in the night session with upstream, one run in the afternoon
right after the other fork's. Where its column shows two figures, they are those two sessions, and each build is
compared with the session it shared:

| This fork against | Time in long frames | Frames of 150 ms or more | Long frames per minute | Worst frame |
|---|---|---|---|---|
| upstream | 0.3 % against 1.2 %: **3.7× less** | **3.3× fewer** | 1.4 against 4.6: **3.3× fewer** | 166 against 368 ms: **55 % shorter** |
| srt54558's fork | 0.5 % against 1.8 %: **3.7× less** | **3.8× fewer** | 2.4 against 7.6: **3.2× fewer** | 164 against 311 ms: **47 % shorter** |

**What it says.**
- **Hitches are fewer and shorter. This is where the fork wins** (the rows in bold): about a third of the long
  frames of either build, and about a quarter of the time spent in them.
- Every one of this fork's runs had fewer long frames per minute (0.7–2.4) than every run of the other two
  (2.8–7.6), and a shorter worst frame (118–256 ms against 311–402 ms).
- The frame rate is the same as both. In the open world the GPU sets it
  ([section 12](#12-known-problems-and-what-is-still-to-be-done)), and nothing in this fork makes the GPU's work
  smaller.
- Memory use is not lower. This fork's footprint was up to about 2 GiB above upstream's and 2.7 GiB above the
  other fork's, which is its decode cache filling up.

**How it was measured.**
- **Same stretch, same start:** the player drove the same stretch each time, with some aiming and shooting, from
  the same save restored before every run. It is the same by the player's account, not frame for frame. Runs
  spent 3.4–5.4 minutes in the world; two were cut short by the player (one of upstream's, one of this fork's)
  and are included.
- **Same output:** a 1920×1080 drawable, the Series S console profile and frame interpolation in every run.
- **Order:** at night: fork, fork, upstream, fork, upstream, upstream. In the afternoon: the other fork, then this
  fork.
- **Upstream** ran with the same upstream switches as this fork, so that only this fork's base changes and
  additions differ: `MACBOX_METALFX_FG=1`, `MACBOX_METAL_STATS=1`, `MACBOX_NMT_PAGES=copies,views,heaps`,
  `MACBOX_METAL_SERIAL_COMPUTE=direct`, `MACBOX_HALVES_ORDER=1`, `MACBOX_TEXTURE_BACK=1`, `MACBOX_HOT_OPEN=4`,
  `--console series-s`. Both used the same warm shader and Metal pipeline caches: in all six night runs the
  archive loaded 78 shards and its misses went from 192 to 631–634
  ([section 9](#9-first-run-and-the-shader--metal-pipeline-cache)).
- **The other fork** ran as it ships: branch `main` at `332cf60` (2026-12-08), built with its own scripts and its
  own Wine, started with its own launcher and automatic preset, with its own Wine prefix and caches and a copy of
  the same save. Three things were set to match this fork's runs: the Series S profile (its preset would choose
  Series X on this machine), frame interpolation on, and a 1920×1080 drawable without Retina scaling. The measured
  run was its third of the day on this stretch; the first was a warm-up with empty caches, the second was
  discarded because the machine was short of memory then. Its newer `beta` branch was not tested.
- **Machine:** quiet in both sessions. At night: web browser closed, nothing compiling, 84–86 % of memory free and
  1.2 GB of swap in use before each start, on the MacBook's built-in screen. In the afternoon: 28 GB free before
  the start and swap flat at 2.0 GB, with an external monitor connected.
- **What is counted:** 5-second windows of the `metal frame summary` line in which the GPU was busy 20 ms or more
  per frame (in the world, not in menus or loading), and every `metal long frame` line from the end of the first
  such window to the end of the last. The one long frame on entering the world (330–380 ms on upstream and on this
  fork, 628 ms on the other fork) falls before that and is in no row. Both lines are upstream's. Memory comes from
  the same outside 1 Hz poller for every build. "Typical run" is the middle one of a build's runs by worst frame.
- **Without the interior-lighting fix:** all eight runs were made without it. With it on, as `play.sh` now sets it,
  GPU time is about 7 ms higher; fps is about 2 lower where the GPU is the limit, and did not change in fast driving
  (8.7). They were also made without the vegetation fix (8.8): about 0.09 ms of CPU a frame in its one run; and
  without the depth-of-field workaround (section 12, item 8). The hitch rows were not measured with any of them.
- **Which code:** this fork's runs used the working tree this repository was made from. It differs from the
  published tree only in comments, one renamed log field, a few lint fixes and the call-site table that is now
  read from a file ([section 13](#13-what-is-not-in-this-repository)). The published tree itself was built and
  tested, but not played.

## 3. Test machine and software

Read from the system on 2026-12-09.

| Item | Value |
|---|---|
| Mac | MacBook Pro, model identifier Mac17,9 |
| Chip | Apple M5 Pro: 18 CPU cores (6 Super + 12 Performance), 20-core GPU, Metal 4 |
| Memory | 48 GB unified |
| macOS | 27.2.1 (build 26B131) |
| Xcode | 27.2 (build 27B52) is installed. The launcher points `DEVELOPER_DIR` at the Command Line Tools 27.2.0 (Apple clang 21.0.0), so builds at launch use those |
| Rust | 1.98.1, pinned in `rust-toolchain.toml`. `setup.sh` adds the `x86_64-pc-windows-gnullvm` target |
| Homebrew build tools | llvm 23.1.6, lld 23.1.6, mingw-w64 14.0.0_3 |
| Wine | Wine 11.0 from the CrossOver 26.3.0 sources, built by upstream's `setup.sh`. Its loader is signed ad hoc |
| D3DMetal / Game Porting Toolkit | D3DMetal 4.0b3 (from the framework's `Info.plist` and `version.plist`). The installed files do not name the Game Porting Toolkit release it belongs to. The same binary, byte for byte, is the D3DMetal 4.0b3 copy bundled with CrossOver Preview 27.0 (which also bundles a 3.0 copy) |
| Display | external 3440×1440 monitor at 85 Hz (not Retina) |
| Picture | see [section 5](#5-run-settings): rendered at 1280×720, MetalFX temporal to a 1920×1080 drawable, frame interpolation on |
| Console profile | Xbox Series S |

## 4. Build from scratch

The steps below are the ones used here. They follow upstream's `docs/macos.md` and `setup.sh`. Where this setup
differs, the text says so.

**Prerequisites** (`setup.sh` checks for them):

- an Apple Silicon Mac on macOS 15 or newer;
- Rosetta 2: `softwareupdate --install-rosetta`;
- the Xcode Command Line Tools: `xcode-select --install`;
- Homebrew (https://brew.sh);
- about 15 GB free for the first Wine build;
- Apple's Game Porting Toolkit `.dmg` in your Downloads folder, or named with `GPTK_DMG=`.

**1. Wine, D3DMetal and the first build: `./setup.sh`.** From the repository root:

```sh
./setup.sh
```

This script is upstream's. Upstream says the first run takes about an hour. It does the following:

- installs `llvm lld mingw-w64 bison flex pkgconf` with Homebrew (bring your own `rustup`);
- installs the pinned Rust toolchain and the `x86_64-pc-windows-gnullvm` target;
- builds the x86_64 libraries Wine needs (`tools/macos/build-deps.sh`);
- downloads the CrossOver 26.3.0 sources and builds them with the patches in `tools/macos/patches/`
  (`tools/macos/build-crossover-wine.sh`);
- copies D3DMetal from the toolkit;
- signs Wine's loader ad hoc (MetalFX temporal upscaling needs that);
- builds `gdk-run.exe`.

`setup.sh` takes the newest `Game_Porting_Toolkit*.dmg` in your Downloads folder, or the one named with
`GPTK_DMG=`. It does not ask for a particular version. It needs the image to contain an `Evaluation*.dmg` with
`redist/lib/external/D3DMetal.framework`, and copies that `redist/lib/` into Wine.

*Where this setup differs:*
- **D3DMetal.** The version in use is 4.0b3, in the place where `setup.sh` puts the toolkit's files. Which toolkit
  release it came from was not recorded (see section 3).
- **Wine.** The Wine played here was built by the same script slightly earlier, before upstream added one Wine
  patch: the default audio output following macOS's default device. A fresh `./setup.sh` includes that patch. The
  difference is limited to audio device switching and was not played here.

**2. The Metal bridge.** `tools/macos/run.sh` builds `target/metal` itself when it is missing or older than
`tools/macos/metal-bridge.sh`. Upstream's command to build it by hand:

```sh
sh tools/macos/metal-bridge.sh target/metal tools/macos/gnullvm-cc.sh
```

Here it was built with `DEVELOPER_DIR=/Library/Developer/CommandLineTools`. `play.sh` sets that when the folder
exists.

**3. The Rust build.** `tools/macos/run.sh` runs this on every launch:

```sh
cargo build --quiet --release -p gdk-run --target x86_64-pc-windows-gnullvm
```

When nothing has changed it does no work. After you change a file, the first launch rebuilds before it starts.
`play.sh` sets `CARGO_TARGET_DIR=<repository>/target`.

**4. Run.** Open `play.sh` and set the variables at the top:

| Variable | What to set |
|---|---|
| `DATA_DIR` | an absolute path outside the repository, for the Wine prefix, caches, saves and logs |
| `PACKAGE_DIR` | the absolute path of your title's package folder |
| `TITLE_EXE` | the executable's file name inside that folder |
| `WINE` | your Wine, if it is not in `target/wine-cx` |

Then start it:

```sh
./play.sh
```

`play.sh` exports the settings of section 5, checks memory (warnings only), writes a log header, and calls
upstream's runner:

```sh
tools/macos/run.sh run --execute "$PACKAGE_DIR/$TITLE_EXE" --console series-s
```

`run.sh` fills in upstream's Apple Silicon defaults for every `MACBOX_*` switch that is not set, converts POSIX
paths to `Z:\...`, and ends with the Wine command. Its form, *reconstructed from `run.sh`, not copied from a log*:

```sh
WINEDEBUG=-all WINEMSYNC=1 ROSETTA_ADVERTISE_AVX=1 \
WINEDLLOVERRIDES="mscoree,mshtml=;winedbg.exe=d;d3d12,d3d12core,dxgi=b" \
"$WINE" target/x86_64-pc-windows-gnullvm/release/gdk-run.exe run --execute 'Z:\path\to\package\title.exe' --console series-s
```

The log is written to `$DATA_DIR/logs/play-<time>.log`. Its first lines (`# env NAME=value`) record what was set.

## 5. Run settings

Everything `play.sh` exports.
- "Upstream default" means the value at `5558f45` when the variable is unset, including what `tools/macos/run.sh`
  fills in.
- `run.sh` sets about 35 further switches that `play.sh` leaves at their defaults; they are not listed.
- The complete list of this fork's tunables, including those `play.sh` does not set, is in
  [`docs/neonframes-switches.md`](docs/neonframes-switches.md).
- **Values other than the played ones are untested** unless that file says otherwise.

**Picture and console**

| Switch | Played | Upstream default | What it does |
|---|---|---|---|
| `MACBOX_FIDELITYFX_METALFX` | not set | `temporal` | MetalFX temporal upscaling. The title rendered at 1280×720, upscaled to 1920×1080 |
| `MACBOX_METALFX_FG` | `1` | off | MetalFX frame interpolation |
| `MACBOX_METAL_RETINA` | not set | window's screen scale | The drawable follows the window's pixels. Here it was 1920×1080 on a non-Retina screen. On Retina the drawable would be larger (not tried) |
| `--console` | `series-s` | `series-s` | Xbox Series S profile |

**Upstream switches, as played**

| Switch | Played | Upstream default | What it does |
|---|---|---|---|
| `MACBOX_METAL_SERIAL_COMPUTE` | `direct` | `pipeline` | Compute dispatch mode. `direct` puts an automatic barrier only on direct-compute pipeline switches |
| `MACBOX_NMT_PAGES` | `copies,views,heaps` | `1` (= `count,copies,views`) on macOS 27 | Which memory is tracked by staged copies instead of guarded pages. Upstream marks `heaps` as a picture risk |
| `MACBOX_HALVES_ORDER` | `1` | off | Group barriers in wave64 compute programs that load a UAV after another lane's store |
| `MACBOX_TEXTURE_BACK` | `1` | off | Copies four kinds of shader-written textures back into title memory |
| `MACBOX_HOT_OPEN` | `4` | `4` on Metal | Pages the title rewrites every time are copied instead of guarded |
| `MACBOX_METAL_STATS` | `1` | off | Profiler level 1: counters and the `metal frame summary` / `metal long frame` lines. Also enables this fork's timers |
| `MACBOX_SKIP_PIPELINES` | the title's depth-of-field composite; **yours from your environment** (none ships) | not set | Pipelines with these shaders (16-digit hashes) get no host pipeline and their draws are dropped. Played to remove a blur that stayed while the camera stood still ([section 12](#12-known-problems-and-what-is-still-to-be-done), item 8). `MACBOX_SKIP_PIPELINES=<hash> ./play.sh` |
| `MACBOX_BVH_MISS`, `MACBOX_BVH_BUILDER` | cleared (never taken from your shell) | off; `1` from `run.sh` | The ray-tracing switches stay at upstream's defaults: `MACBOX_BVH_MISS=1` would make every ray miss, `MACBOX_BVH_BUILDER=0` would leave the structure unbuilt |

**PR #92's switches, held off**

| Switch | Played | Upstream default | What it does |
|---|---|---|---|
| `MACBOX_METAL_CLEAN_VERIFY` | `0` | not in upstream (off) | PR #92's clean-page verification |
| `MACBOX_METAL_AMORTIZE_VIEW_PRUNE` | `0` | not in upstream (off) | PR #92's amortized view-cache pruning |

**This fork's additions** (all off in the code; see section 8)

| Switch | Played | What it does |
|---|---|---|
| `MACBOX_BVH_ADDRESS` | `1` | 8.7 interior lighting (upstream PR #53): GPU +7 ms a frame; about 2 fps less where the GPU is the limit, none in fast driving. `MACBOX_BVH_ADDRESS=0 ./play.sh` turns it off |
| `MACBOX_DRAIN_BEFORE` | the title's cull program, `:cut`; **yours from your environment** (none ships) | 8.8 distant vegetation stops flickering: the command buffer is committed before that program's indirect dispatch. `MACBOX_DRAIN_BEFORE=<hash prefix> ./play.sh` |
| `MACBOX_DRAIN_BEFORE_LOG` | off; never taken from your shell | 8.8 log-only helper for finding that value. `DRAIN_LOG=1 ./play.sh` turns it on for one run |
| `MACBOX_METAL_RES_DEFER` | `1` | 8.2 deferred residency updates |
| `MACBOX_METAL_RES_EAGER`, `_PREWARM_HEAP`, `_EAGER_MAIN` | `0` | other residency variants, off |
| `MACBOX_DSTORAGE_MEMCACHE`, `_ZLIB` | `1`, `1` | 8.3 decode cache, BCPack and zlib-only data |
| `MACBOX_DSTORAGE_MEMCACHE_MB` | `2048` | 8.3 the zlib part's cap in MiB, **adjustable** (64–16384; code default 2048 with zlib on, 4096 when only BCPack is cached) |
| `MACBOX_DSTORAGE_MEMCACHE_BCPACK_MB` | `1024` | 8.3 the BCPack part's cap in MiB, **adjustable** (64–16384; code default 1024; `0` shares the cap above) |
| `MACBOX_TEX_FOLLOW_MIN`, `MACBOX_TEX_FOLLOW_NARROW_FRAMES` | `1`, `8` | 8.4 mip follow |
| `MACBOX_TEX_SKIP_UNNAMED` | `1` | 8.5 unnamed-texture rule |
| `MACBOX_REAP_MAX_PER_FRAME`, `MACBOX_EVICT_MAX_PER_PASS` | `2000`, `1024` | 8.6 per-frame caps |
| `MACBOX_RES_REMOVE_LAZY`, `MACBOX_HELD_LIMIT_MIB` | `1`, `16384` | 8.6 sliced residency removals; shared limit effectively off |
| `MACBOX_XMEM_WS_TITLE_ONLY` | `0` | report only the title's own memory to the title: off |

**Diagnostics** (section 7)

| Switch | Played | What it does |
|---|---|---|
| `MACBOX_DIAG_TIMERS`, `MACBOX_DIAG_GAPS`, `MACBOX_DIAG_GAP_MS` | `1`, `1`, `20` | stopwatch timers and gap tracker |
| `MACBOX_DIAG_STEPS`, `_BUILDING_HIST`, `_PHASES` | `0` | slow steps and histograms: off |
| `MACBOX_DIAG_HEARTBEAT`, `MACBOX_DIAG_ACCT` | `0`, `0` | heartbeat probe and memory account: off |
| `MACBOX_DIAG_DS_REQUESTS` | a file in the log folder | DirectStorage request log |

**Paths and build**

| Variable | Value |
|---|---|
| `WINEPREFIX`, `MACBOX_DATA_DIR`, `MACBOX_CACHE_DIR`, `MACBOX_METAL_CACHE` | under `DATA_DIR` |
| `WINE` | the Wine to use |
| `CARGO_TARGET_DIR` | `<repository>/target` |
| `DEVELOPER_DIR` | the Command Line Tools, when present |

## 6. The base that is played

| Part | What it is | Author | Switch |
|---|---|---|---|
| upstream `5558f45` | macbox-gdk at that commit | 0xjohnnydev and upstream contributors | — |
| PR #85 | "Audio: offload APU Opus/DSP decoding and promote macOS audio threads via Mach scheduling" | code by gdemontalivet, opened by cnocnalog | always on |
| PR #92 | "Metal: add opt-in amortized view-cache pruning and clean texture page verification" | code by gdemontalivet, opened by cnocnalog | held off (section 5) |
| PR #98 | "macOS Metal: wraps and standalone textures in their own residency set; private textures outside heaps" | Nick Spreen (yspreen) | always on |
| issue #66 | the indirect mesh-dispatch clamp no longer drops records of the form (n,0,0) | reported by maaalrey; the issue credits the fix to zeex64 | always on |
| descriptor-heap sync | the parallel-scan threshold lowered from 32,768 to 8,192 slots | taken from another fork of upstream | always on, no switch |

All three PRs and the issue were still open upstream on 2026-12-09.

Upstream PR #53 by Jay Jay Bos (JayyBG), still open too, is carried as well, but behind this fork's switch; see
8.7.

## 7. The instrumentation: how the problems were found

Most of the fixes in this repository exist because this instrumentation showed where the time and the memory went.
It was built for this work and does not change behaviour. Each part is off by default, or costs one relaxed atomic
load per timed scope while off. The core of the stopwatch will be offered upstream as small pull requests; whether
they are merged is up to upstream.

**Already upstream at `5558f45` (not claimed here):**
- the `MACBOX_METAL_STATS=1|2|3` profiler levels;
- the `metal long frame` line with its base fields (`frame_ms`, `present_ms`, `submit_idle_ms`, `upload_ms`,
  `sync_ms`, `guard_waits_ms`, …);
- the 5-second `metal frame summary` and `stats/frame` lines;
- the GPU pass timestamps of level 2 (`gpu_ms/frame`).

Everything in the table below was added on top of those.

| Part | Switch (default) | What it measures | Cost |
|---|---|---|---|
| Stopwatch timers | on with `MACBOX_METAL_STATS=1`; `MACBOX_DIAG_TIMERS=0` turns them off | Named slots, each with summed time, calls and longest call, per frame and per 5 s window. They cover command-list execution; the texture upload pass (scan, track, take, detile, verify, copy, late); the DirectStorage workers (read, inflate, page work, lock waits, report, cache lookup/keep); lock waits and holds; memory mapping; descriptor work; bridge calls. Slots of 1 ms or more go on the frame's `metal long frame` line as `t.<slot>=ms(n=,max=)`. A 5-second `metal diag timers` line gives per-frame averages | Off: one relaxed atomic load per scope, no clock read. On: two `rdtsc` reads and a few relaxed atomics per scope (from the code). Not measured in play |
| Extra long-frame fields | on with the timers | `up=[...]` texture uploads (first vs. repeat, bytes, false-dirty, commands). `evict=[...]` evictions and re-makes. `fol=[...]` / `skip=[...]` the two texture rules. `res=[...]` each residency commit (path, set, adds/removes in MiB, ms). `reap=[...]` the release queue (depth, age, what was released by kind). `tslow=[...]` slow address translations by outcome and caller. `vm=[...]` faults, page-ins, compressions. `host=[...]` machine free/wired/compressed memory. `bridge=` the longest bridge calls | not measured |
| Gap tracker | on with the timers; `MACBOX_DIAG_GAPS=0`; threshold `MACBOX_DIAG_GAP_MS` (20) | Time a title thread spends *between* calls into this layer: whether it ran or was blocked, and the call stack. Shows where the title's threads wait | not measured |
| Slow steps | `MACBOX_DIAG_STEPS=1` (off) | Every timed lock hold or long step over `MACBOX_DIAG_STEP_MS` (5) as its own line, with phases | not measured |
| DirectStorage request log | `MACBOX_DIAG_DS_REQUESTS=<file>` (off) | One line per BCPack request (all requests with `MACBOX_DIAG_DS_ALL=1`): size, stages, cache result. It was used to simulate the decode cache offline before building it. The offline readers are not included in this repository yet | not measured |
| Event trace | `MACBOX_DIAG_TRACE=<file>` (off) | Timestamped lock waits, holds and frame events, written for offline timelines and what-if replays. The offline reader is not included yet | The first version wrote about 1 GB a minute. The current one keeps only events over thresholds. Use for short runs |
| Heartbeat probe | `MACBOX_DIAG_HEARTBEAT=1` (off) | Two threads time small operations on memory the probe owns. Their pattern in a slow frame tells apart four causes (see below). Native test: `tools/macos/tests/heartbeat.sh` | Off: no thread, one atomic load per present. On: 1.7–2.0 % of one core in play |
| Memory account | `MACBOX_DIAG_ACCT=1` (off) | A 5-second `memory account` line. It splits the process footprint into the kernel's ledgers, names what is known in each (the title's console memory, host textures, buffer heaps, decode cache, shaders, malloc zones) and prints the unexplained rest as a number. Native test: `tools/macos/tests/acct.sh` | median 0.07 ms per 5 s line, max 5.8 ms (its own `cost=` field) |
| Map call sites | `MACBOX_DIAG_MAP_SITES=<file>` (absent) | Counts the title's memory-mapping calls per call site on the long-frame line (`maps=[...]`). The site names come from a file you supply; without it every site is reported as "other" with its raw address | not measured |
| Title hooks | `MACBOX_TITLE_HOOKS=<log file>` (off) | Log-only observation hooks at addresses from a spec file that **you** supply (`MACBOX_TITLE_HOOKS_SPEC`). Off: not one byte of the image is changed. No spec is shipped (section 13) | not measured |

The per-frame cap values (section 8.6) were chosen by replaying recorded runs offline through the same release
and removal code. That replay tool is not part of this repository.

**The heartbeat's four signatures.** The probe's operations are a region query, a protection change, the first
touch of a page, a short spin, wake lateness, and a protection change through Wine. In a slow frame:

| Cause | What slows down |
|---|---|
| memory shortage | first touch |
| CPU oversubscription | wake lateness |
| a write lock on the process's memory map | only the protection changes |
| this layer's own mass eviction | none of them |

**Example lines** (from play logs of the test machine; long lines shortened with `…`):

```
metal long frame frame=2787 frame_ms=124 … upload_ms=41.4 sync_ms=32.6 … timers=t.q.execute=80.1(n=42,max=54.9)
  t.q.execute.upload=43.0(n=42,max=38.0) t.q.execute.upload.detile=17.5(n=16,max=15.8) … t.title.wait_ds=18.5(n=4,max=14.9)
  t.ds.worker.inflate=11.5(n=239,max=1.3) … reap=[depth=88 age=5 lag=1 …] host=[free=0.75G wired=23.67G comp=2.74G]
```

```
… hb=[n=62 R=69/69 P=127/127 M=106/106 T=51/51 S=117/117 L=893/893 nw=13 W=43/43 Wl=1059/1059 …]
```

Heartbeat legs are in µs, max/p99 since the last present. Normal values are about 3–25 µs.

```
memory account: led=[foot=25575 int=10762 intc=5238 … gfx=16379 …] … cache=[dec=2754 zdec=2030 …]
```

**What it found that led to a fix** (each case is from the run logs):

- **Residency adds → deferred residency updates.** The timers showed waits of 55–75 ms on a residency add inside
  long frames. While those adds held their lock, other threads that were creating buffers waited too. Deferring
  the adds took the largest such wait to under 5 ms.
- **Repeated decoding → the decode cache.**
  - The DirectStorage timers and the request log showed single BCPack decodes of up to 208 ms on one core.
  - In the logged runs, 86 % of BCPack requests and 77 % of zlib requests repeated an earlier key.
- **Mass evictions → the per-frame caps.** The `reap=` and eviction fields showed single frames releasing
  2,484–8,216 textures, with 20–58 ms of cleanup in that frame. Neither the release queue nor the eviction pass
  had a per-frame bound. With the caps, cleanup inside long frames stayed at or below 10.5 ms in a 16-minute run.
  In a 94-minute run it did not: 55 of 366 long frames spent more than 10.5 ms on cleanup, up to 48.1 ms. The
  caps bound how many objects one frame releases, not how long that takes.

## 8. The additions

All switches are off by default in the code. `play.sh` turns them on with the values in section 5. To turn one off,
set it to `0` in `play.sh`. Each subsection says which build it was measured on.

### 8.1 Two ways to read them

**By what they do technically:**

| Area | Additions |
|---|---|
| Ray-traced lighting | 8.7 interior lighting (upstream PR #53) |
| Command-buffer order | 8.8 a commit before the vegetation cull's indirect dispatch |
| Residency updates | 8.2 deferred residency updates |
| Streaming / decoding of data | 8.3 DirectStorage decode cache |
| Texture upload policy | 8.4 mip follow, 8.5 unnamed-texture rule |
| Memory release / eviction pacing | 8.6 per-frame caps |
| Measurement only | section 7 |

**By what they change for the player.** Only confirmed effects are listed, each from one run or one pair. "—"
means no effect in that column was looked for.

| Addition (switches) | Fast driving | Aiming / zooming | General smoothness | Memory |
|---|---|---|---|---|
| 8.7 Interior lighting (`MACBOX_BVH_ADDRESS`): **interiors are lit as they should be**, by the player's account (one run) | one pair on the same stretch, same car and speed: 22.5 → 22.7 fps, GPU 35.8 → 42.4 ms; the CPU side sets the pace there, so no fps lost | — | GPU +7 ms a frame everywhere; about 2 fps less where the GPU is the limit (measured standing and moving slowly) | — |
| 8.8 Commit before the cull (`MACBOX_DRAIN_BEFORE`, your value): **distant trees stop flickering**, by the player's account (one run) | — | — | one run, with the interior-lighting fix off: 27.8 fps and GPU 32.9 ms a frame (medians); with that fix on, GPU time is about 7 ms higher (8.7). About one cut a frame, 0.09 ms of CPU a frame, no GPU errors | — |
| 8.2 Deferred residency updates (`MACBOX_METAL_RES_DEFER`) | — | — | largest residency-add wait in a long frame 55–75 → 4.6 ms. Effect on the number and size of hitches not shown | — |
| 8.3 Decode cache (`MACBOX_DSTORAGE_MEMCACHE*`) | not measured in isolation | not measured in isolation | decode time inside long frames down: BCPack 127 → 46 ms, zlib 233 → 142 ms per long frame (not a strict pair). Long frames per minute not reduced | costs about 3 GiB (its two caps) |
| 8.4 Mip follow (`MACBOX_TEX_FOLLOW_MIN`) | — | — | one pair over the same route (driving and aims), background-tool bursts excluded: long frames 43 → 17, time in them 7.0 → 2.4 s, worst 742 → 363 ms. Confounders in 8.4 | — |
| 8.5 Unnamed-texture rule (`MACBOX_TEX_SKIP_UNNAMED`) | not measured in isolation | first-upload bytes at the first aim 1,675 → 158 MiB (−91 %). A shorter aim hitch was **not** shown | — | — |
| 8.6 Per-frame caps (`MACBOX_REAP_MAX_PER_FRAME`, `MACBOX_EVICT_MAX_PER_PASS`, `MACBOX_RES_REMOVE_LAZY`, `MACBOX_HELD_LIMIT_MIB`) | not shown (only different sessions compared) | — | cleanup inside long frames ≤10.5 ms in a 16-minute run; in a 94-minute run 55 of 366 long frames were above that, up to 48.1 ms (20–58 ms before) | holds back up to 3.2 GiB of releases at a time |
| Instrumentation (section 7) | — | — | — | — |

### 8.2 Deferred residency updates

- **Problem.** Adding a new Metal object to a residency set took a lock that the residency commit also held. Other
  threads that were creating buffers, wraps or textures waited behind it.
- **Switch.** `MACBOX_METAL_RES_DEFER=1`. Off in the code, on in `play.sh`. Turn it off with `=0`.
- **What it does.** When the lock is busy, the change is queued in order. The next holder drains the queue before
  any command buffer is submitted.
- **Build.** An earlier build of the base: no decode cache, no texture rules, no caps.
- **Measured effect.** Three back-to-back runs (off / on / off) of the same activity, a drive and then combat:
  - The largest residency-add wait inside a long frame was 74.9 and 55.2 ms with the switch off, and 4.6 ms with
    it on.
  - The longest write wait on a central lock of the layer (`BUILDING`) was 16 and 72 ms off, and 3 ms on.
  - With one run per side, an effect on the number or size of hitches was not shown.
- **Method.** Stopwatch timers in the long-frame lines, compared across the three runs.

### 8.3 DirectStorage in-memory decode cache

- **Problem.** The title asks for the same compressed data again and again. Each request was decoded again; BCPack
  data on one core took up to 208 ms per chunk.
- **Switches.**
  - `MACBOX_DSTORAGE_MEMCACHE=1` caches BCPack results.
  - `MACBOX_DSTORAGE_MEMCACHE_ZLIB=1` caches zlib-only results too.
  - The caps are `MACBOX_DSTORAGE_MEMCACHE_MB=2048` for zlib and `MACBOX_DSTORAGE_MEMCACHE_BCPACK_MB=1024` for
    BCPack.
  - zlib results are kept from the second request for the same key, with growth limited to 32 MiB/s. BCPack
    results are kept on first sight.
  - Off in the code, on in `play.sh`. Turn it off with `MACBOX_DSTORAGE_MEMCACHE=0`.
- **Builds.** Two runs of the same route on different builds of the same day, not a strict pair. Deferred residency
  updates (8.2) were off in the run without the cache and on in the run with it.
- **Measured effect.**
  - Per long frame, BCPack worker time fell from 127 to 46 ms, zlib inflate from 233 to 142 ms, and the title's
    wait on its storage requests from 276 to 210 ms.
  - BCPack hits were 83 %.
  - Long frames per minute were not lower: 8.6 without the cache, 10.2 with it.
- **Correctness.** In check mode, every cached result is compared with a fresh decode. There were 0 mismatches in
  54,637 BCPack comparisons and 0 in 188,219 zlib comparisons.
- **Memory and size.** The cache fills up to its caps: 2.99 GiB was measured. Its size is **adjustable**:
  - `MACBOX_DSTORAGE_MEMCACHE_MB` sets the zlib part (played at 2048 MiB);
  - `MACBOX_DSTORAGE_MEMCACHE_BCPACK_MB` sets the BCPack part (played at 1024 MiB);
  - with the cache on and the caps unset, the code uses 2048 + 1024 MiB (4096 MiB when only BCPack is cached).
- **History.** An earlier version had one shared 6 GiB cap and kept every result on first sight. It froze the
  test machine once, in a run that started with about 7 GB of swap already in use. That is why the caps,
  second-request admission and `play.sh`'s memory warnings are as they are.
- **Smaller values.**
  - One run put both kinds in a single shared 2 GiB cap, with second-request admission for both. BCPack hits there
    were 67 %, against 83 % with BCPack's own 1 GiB budget.
  - Smaller zlib caps than 2048 MiB were not tested.
- **Method.** DirectStorage stopwatch timers in long frames, the cache's hit counters, and check mode.

**If you have less memory, or want to use less.**
- The decode cache is the one switch that lowers memory use directly: smaller caps, or `MACBOX_DSTORAGE_MEMCACHE=0`
  to turn it off, saving up to about 3 GiB. With it off, every request is decoded again, as without the cache.
- Nothing else in this fork is known to lower memory use by a measured amount.
- Nothing here was tested on a machine with less than 48 GB.

### 8.4 Texture mip follow

- **Problem.** For textures the title streams in levels, the layer uploaded and write-watched the whole mip chain.
  The title holds only the levels its views use; the rest of the range belongs to other data, and writes to that
  data caused re-uploads.
- **Switch.** `MACBOX_TEX_FOLLOW_MIN=1`, with `MACBOX_TEX_FOLLOW_NARROW_FRAMES=8`. Off in the code, on in
  `play.sh`. Turn it off with `MACBOX_TEX_FOLLOW_MIN=0`.
- **What it does.** Uploads and write watches follow the finest `MostDetailedMip` of the texture's live views.
- **Build.** A build without the unnamed-texture rule and without the caps.
- **Measured effect.** One paired run over the same route, a drive with aims. The switch was the only change in
  the environment. Frames inside the periodic background-tool bursts (section 11) were excluded from both runs.
  Over 5,712 frames without the switch and 5,515 with it:

| | without the switch | with it |
|---|---|---|
| long frames | 43 | 17 |
| time in long frames | 7.0 s | 2.4 s |
| worst frame | 742 ms | 363 ms |

  Confounders:
  - the run with the switch includes a pause of about 20 s;
  - it ran second on the same route, so its caches were warmer.

  This is one pair only.
- **Method.** `metal long frame` lines over the same frame range of both runs.

### 8.5 Unnamed-texture rule

- **Problem.** When the title creates a streamed texture, it first describes it with a temporary "level 0, all
  levels" view. It then frees that view and names the real levels, typically a frame later. The layer uploaded the
  full chain at the temporary view.
- **Switch.** `MACBOX_TEX_SKIP_UNNAMED=1`. It works only together with `MACBOX_TEX_FOLLOW_MIN=1`. Off in the code,
  on in `play.sh`. Turn it off with `=0`.
- **What it does.** A texture that was never uploaded, and that no live descriptor names, is not uploaded. The next
  descriptor that names it queues it again, with the right levels.
- **Build.** A build without the caps.
- **Measured effect.** Two runs, compared at the first aim:
  - first-upload bytes fell from 1,675 to 158 MiB (−91 %);
  - the long frames of the first aim totalled 859 ms without the rule and 871 ms with it; the worst frame was 504
    vs. 338 ms;
  - the two runs were not comparable before the aim (one was still streaming the area), so **a shorter aim hitch
    was not shown**;
  - the rule's own cost was 17 ms at the first aim.
- **Method.** Long-frame lines and upload counters in a window around each aim.

### 8.6 Per-frame caps on releases and evictions

- **Problem.** Freed Metal objects are released four frames later, and the eviction pass runs every 30th frame.
  Neither had a per-frame bound. Single frames released 2,484–8,216 textures, with 20–58 ms of cleanup.
- **Switches** (all off in the code; the `play.sh` values):

| Switch | Value | What it does |
|---|---|---|
| `MACBOX_REAP_MAX_PER_FRAME` | 2000 | at most this many releases per frame |
| `MACBOX_EVICT_MAX_PER_PASS` | 1024 | at most this many evictions per pass |
| `MACBOX_RES_REMOVE_LAZY` | 1 | residency removals are committed in slices of 256, never on the present of a long frame |
| `MACBOX_HELD_LIMIT_MIB` | 16384 | the shared limit on what is held back. Code default 1024; 16384 effectively turns it off and keeps its counters |

  To turn the caps off, set the first three to `0`.
- **Builds.** The play stack. In the 16-minute run the heartbeat probe was on. In the longer run the GPU profiler
  was on.
- **Measured effect.**
  - Cleanup time inside long frames was at most 10.5 ms in the 16-minute run.
  - In the 94-minute run, 55 of 366 long frames spent more than 10.5 ms on cleanup, up to 48.1 ms. That is about
    the same rate per minute as an earlier session without the caps. The time went to span eviction's lock hold,
    to the capped releases themselves (2,000 objects took 30–36 ms) and to the texture scan.
  - So the caps bound the number of objects handled per frame, not the time, and a shorter cleanup in play is
    not shown.
  - Up to 3.2 GiB of releases was held back at a time.
  - In 3 minutes of fast driving in the 16-minute run there were 1.7 long frames per minute, none of 130 ms or
    more, and the worst was 124 ms. Earlier sessions without the caps, on other stretches, had about 6–12 per
    minute and worst frames of 149–277 ms. Those are different sessions and stretches, so this comparison is not
    an effect of the caps.
- **Method.** `reap=` and the timer fields of long frames, and the 5 s summaries. The values were chosen by
  replaying earlier recorded runs offline through the same code.

### 8.7 Interior lighting (upstream PR #53)

- **Problem.** Interiors were too dark: little light came in from outside, and characters were not lit properly.
  The title's ray-traced lighting reads the scene structure's address from a descriptor, and this layer gave it
  address 0. Every ray missed, so light that only traced rays carry (bounce light indoors) stayed black.
- **The fix.** Upstream PR #53 by Jay Jay Bos (JayyBG): a structure view gives shaders its real address, and the
  memory holding it is named in the page table. It is carried as its own commit with its original author.
- **This fork's part.**
  - The switch `MACBOX_BVH_ADDRESS=1`. Off in the code, on in `play.sh`; `MACBOX_BVH_ADDRESS=0 ./play.sh` turns it
    off. No shader is translated again either way.
  - When title memory under the structure is unmapped, it leaves the page table with it, so memory committed there
    later is not exposed to shaders by mistake.
  - Counters on the 5-second `metal frame summary` line: `bvh=[...]` (`docs/neonframes-switches.md`).
  - A page-table entry is written with one 8-byte store, and the translated shaders read it with one 8-byte load.
    This has no switch.
- **Measured effect.** Single short runs on the play stack, the same evening:

| | without the switch | with it |
|---|---|---|
| standing and moving slowly near the start (1.2 and 2.6 minutes in the world): fps | 25.7 | 23.5 |
| the same: GPU time per frame, median | 34.6 ms | 42.1 ms |
| fast driving, one pair on the same stretch with the same car at the same speed: fps | 22.5 | 22.7 |
| the same: GPU time per frame, median | 35.8 ms | 42.4 ms |
| the same: frame time minus GPU time, median of the 5 s windows | 8.2 ms | 0.5 ms |
| GPU errors | 0 | 0 |

  - GPU time per frame rises by about 7 ms everywhere.
  - The frame rate drops by about 2 fps only where the GPU is the limit (measured standing and moving slowly). In fast
    driving it did not change: the CPU side limits there, and the fix uses GPU time that was idle.
  - The player: interiors now look right.
  - These are single short runs; the numbers are a first reading, not settled ones.

### 8.8 Distant vegetation: a commit before the cull's indirect dispatch

- **Problem.** Distant trees and bushes flickered, popping in and out even while the camera stood still
  (section 12, item 7). The title decides what vegetation to draw in a compute pass (a cull) that is dispatched
  indirectly: its group count is written by GPU passes earlier in the same frame. When those passes were in the
  same Metal command buffer as the cull's indirect dispatch, the dispatch read a stale group count, and in random
  frames its draws got no geometry. That cause is inferred from what the fix did; it was not reproduced in a test.
- **Switch.** `MACBOX_DRAIN_BEFORE=<hash prefix>[,<hash prefix>...][:cut|:wait]`. Off in the code. Before each
  indirect dispatch of a compute program whose shader hash starts with one of the prefixes, the Metal bridge
  commits the command buffer it is filling (by the same path as its commit before the upscaler) and encodes the
  dispatch in a new one. `:cut`, the default and the played form, goes on at once; `:wait` also waits for the GPU
  and was not played.
- **Your value.** The program to name belongs to the title, so no value ships here. `play.sh` takes it from your
  environment: `MACBOX_DRAIN_BEFORE=<hash prefix> ./play.sh`. To find it:
  1. Start once with `DRAIN_LOG=1 ./play.sh` and stand for a minute where distant vegetation flickers. Just before
     each 5-second frame summary, a `MACBOX_DRAIN_BEFORE_LOG:` line lists the compute programs that had indirect
     dispatches, with dispatches per frame and how many of them had a count buffer (`counted`): first every
     program at 4 or fewer per frame, then the most dispatched ones.
  2. Look for a program dispatched about once or twice per frame, whose group count an earlier pass of the same
     frame writes. In our one run with the earlier helper the cull was dispatched once or twice per frame; the
     grouped list has not been tried against a title yet. The log does not see which pass wrote a count, so it
     narrows the choice; it does not pick the program for you.
  3. Try the candidates. The switch takes several prefixes separated by commas, so name half of them, see whether
     the flicker stops, and halve again. Eight hex digits of a hash are enough.
  4. With the right one, the frame summary's `drain=[...]` shows about one or two commits a frame (`n=`) and the
     flicker is gone. `n=0` means the named programs had no indirect dispatches.

  The helper takes a lock on every indirect dispatch: use it to find the value, not to play.
- **Build.** The working tree this repository was made from, with the title's cull program named with `:cut`,
  and **with the interior-lighting fix off** (`MACBOX_BVH_ADDRESS=0`), which `play.sh` now turns on. The run used
  the switch's first version; the published code differs in bookkeeping and in the log helper, not in what is
  committed when.
- **Measured effect.** One run of about 5 minutes, from the same save as every run:
  - the distant trees that flickered while the camera stood still stayed steady; the player: "nothing flickers any
    more";
  - the command buffer was cut about once a frame (median 1.0 of the 5 s windows, at most 2.2), costing 0.09 ms of
    CPU a frame (at most 0.64 ms); no GPU errors;
  - 27.8 fps and GPU 32.9 ms a frame (medians), measured with the interior-lighting fix off; with it on the GPU time
    is about 7 ms higher, see 8.7. There was no run without the switch that night to compare with.
- **Caveats.**
  - One run. The flicker had been there in every earlier run from the same save.
  - The value is per title, and you have to find it (above).
  - Ruled out on the way, each in one or two short runs: flipping the upscaler's jitter sign (three variants),
    honouring the samplers' LOD bias, frame interpolation off, the spatial upscaler instead of the temporal one,
    `MACBOX_METAL_SERIAL_COMPUTE=pipeline` and `=1`, and `MACBOX_METAL_DIRECT_INDIRECT_COMPUTE=0`.
- **Counters.** `drain=[...]` on the 5-second `metal frame summary` line, and residency commits under path `d`
  (`docs/neonframes-switches.md`).

## 9. First run and the shader / Metal pipeline cache

**What happens on the first launch.** This is upstream's mechanism; this repository does not change it. Three
caches are filled, all outside the repository:

| Cache | Where | What it holds |
|---|---|---|
| Translated shaders | `MACBOX_CACHE_DIR/shaders` | shaders translated by the layer, with their DXIL |
| Metal binary archives | `MACBOX_METAL_CACHE` | compiled Metal pipelines (`MTLBinaryArchive`), in shards of up to 32 MiB (`pipelines-*.metallib`), with separate streams for render, compute, mesh and geometry pipelines |
| Early pipeline list | `MACBOX_CACHE_DIR/pipelines/early-pipelines.txt` | the pipelines the title used. On the next start they are handed to the compile workers early, during loading |

After many sessions on the test machine, the Metal cache held 2.0 GB and the shader cache 1.8 GB.

**The sign that it is done.** The 5-second `stats/frame` line shows:
- `arch=<hits>/<misses>`: the archive's hits and misses;
- `shards(l=<loaded> w=<written>)`: shards loaded and written.

While pipelines are still being compiled, misses and `w=` keep rising. When they stop rising while you play, the
places you have visited are cached.

**Advice.** On the first launch, play through the area you want to test. Then quit and start again, so that the
next start loads the shards and the early pipeline list from disk (`shards(l=...)` above 0). Compare performance
only on warm caches.

How long the first build takes on this machine, and how much smoother the second run is, were not recorded.

## 10. Saves

Saves live in `<MACBOX_DATA_DIR>/<title id>/saves`, next to the title's `storage` and `temp` folders. The title id
is the 8-digit hexadecimal `TitleId` from the package's manifest. No save is shipped with this repository. To
continue from a save of your own, put its files into that folder before you start. Only the tester's own saves
were used here; saves made elsewhere were not tried.

## 11. Conditions outside the code that mattered

- **Wired-memory limit, after every reboot:**

  ```sh
  sudo sysctl vm.global_user_wire_limit=68719476736
  ```

  The value is 64 GiB, and it resets on reboot. Without it, fps on the test machine sank to 2–15. `play.sh` warns
  when it is not set.
- **Free memory and swap before start.** Close the web browser and every other heavy app before you start, and
  aim for what the test runs had: at least half of the memory free as `memory_pressure` reports it (84–86 % before
  the runs of section 2) and at most 2 GB of swap in use. Check with:

  ```sh
  memory_pressure | tail -1     # "System-wide memory free percentage"
  sysctl vm.swapusage           # "used = ..."
  ```

  `play.sh` warns when free memory is below 50 % or swap in use is above 2 GB. Swap in use usually goes down only
  after the apps holding it are closed, or after a reboot. Why it matters: the title holds 30 GB or more while it
  runs, and the one freeze of the test machine happened in a run that started with about 7 GB of swap already in
  use (8.3). This is a test condition; its effect alone was not measured: in one run, more free memory at start
  did not reduce the hitches.
- **Background tools that read a lot from disk.**
  - On the test machine, a background tool that periodically read several GB from disk caused bursts of long
    frames about every 5 minutes. One burst was four frames of 170–560 ms.
  - While the title runs, it holds most of the memory, so the files that tool read fell out of the file cache and
    were read again each time.
  - Check for such tools before judging performance. These bursts are not counted as a problem of this project,
    and they were excluded where they fell inside a compared range (8.4).
- **Memory use while playing** (48 GB machine).
  - Process footprint peaks: 29.5–33.1 GiB in four runs of 8–51 minutes (one of them with the heartbeat probe
    on).
  - 35.6 GiB in a 47-minute run with the probe on.
  - At least 38.9 GiB in a run of more than 80 minutes with the GPU profiler on (still running when read).
  - How much of the higher peaks comes from session length and how much from the diagnostics was not separated.
  - Machine-wide wired memory peaked at 27.6–30.1 GiB.

## 12. Known problems and what is still to be done

Ordered by how much they affect play.

**1. The first aim/zoom after arriving somewhere hitches.** Being worked on.
- In two runs, the first aim's long frames totalled 859 and 871 ms, with a worst frame of 338–504 ms.
- Later aims at the same spot, about 3 s apart, totalled 278–462 ms each. After a 45–113 s pause, they totalled
  318–641 ms. Later aims are clearly shorter, but each still produces one to four long frames.
- Cutting first-upload bytes by 91 % (8.5) has not been shown to shorten the first burst; the two runs were not
  comparable. Where its time goes is not yet known.

**2. Open-world frame rate.** Cause partly known; the cost of the compute passes is being investigated.
- The title caps itself at 30 fps. Outside dense areas it runs at about 27–28 fps (medians of 5 s windows in four runs: 28.3
  standing, 27.3 moving).
- The GPU is busy for most of each frame: 28.8–37.3 ms (p10–p90, median 31.9 ms) over 634 in-world windows of one
  long profiler run (`MACBOX_METAL_STATS=2`).

| GPU work per frame | p10–p90 (median), ms |
|---|---|
| the title's compute passes | 14.4–17.6 (15.7), plus mixed compute 2.1–3.2 (2.8) |
| colour rendering | 8.2–14.5 (9.8) |
| depth | 1.3–2.4 (1.9) |
| MetalFX | 1.2–1.3 (1.2) |
| blits | about 0.4–0.6 |

- Per frame: 874–1,636 direct compute dispatches (median 1,152) and about 1,090 indirect ones on top, about
  2,450 in all, in 83–99 compute encoders (94), with 554–664 barriers
  (615) plus 83–152 automatic ones.
- About half of the GPU time is the title's compute passes. Why so many small compute passes cost this much is not
  yet known.

**3. Dense areas are CPU-bound on the layer's side.** Being worked on.
- In dense areas, fps is 20–23 and the GPU sits idle 8–16 ms per frame waiting for work.
- In the dense-area windows of four runs (median):
  - a frame took 45.7 ms (about 22 fps);
  - executing the title's command lists took 26.8 ms of that;
  - syncing descriptor heaps took 15.7 ms of the 26.8.

**4. Late textures and storage waits when driving fast.** Being looked at.
- The player sees textures arrive late.
- In a dense stretch the title waited 15–25 ms per frame on its DirectStorage requests. This layer serves those
  requests (file read, zlib inflate, BCPack decode, page work), so the wait is in that path.
- The decode cache's zlib hit rate there fell to 41 %, with about 44,600 new keys a minute: new roads bring new
  data.

**5. Reduce the layer's memory use.** To do; being worked on.
- The goal is to hold less than the layer does today beyond the title's own memory. The known parts below are the
  ones being worked on: mip levels the title does not hold, the helper buffers and per-texture keys that are never
  released, and the size of the decode cache.
- The memory account attributes at most about 7.5 GiB to the title through its console memory calls, flat for
  the whole session (the Series S level). The title's direct host allocations were not measured.
- The process footprint was 27.6 GiB late in that run and peaked at 33.1 GiB. An estimated 10–14 GiB of it is
  copies, caches and per-content state kept by the layer. The largest known parts:
  - host copies of textures and render targets: 8.3–12.8 GiB, of which mip levels the title does not hold are an
    estimated 2.5–5.2 GiB while driving;
  - the decode cache: about 3 GiB;
  - growth while driving of about 3.6 GiB per 15 minutes. It is flat while standing and had not levelled off
    after 15 minutes. Part of it is helper buffers and per-texture keys that are never released.

**6. Other hitch classes seen in the logs.** Being looked at.

| Cause | Size |
|---|---|
| no free memory left when new GPU memory must be made resident | single frames of 257–268 ms |
| one memory-mapping call stalling | calls of 201–304 ms, frames of 251–392 ms |
| CPU oversubscription in crowded scenes | frames of 104–116 ms |

**7. Distant vegetation flickered.** Fixed, with a switch you must point at your title's cull program (8.8).
- Tree canopies flickered when far away, bushes at medium distance, standing or moving. The player had seen
  it since long before this fork's additions.
- The cause, as far as the fix shows: the title's vegetation cull is an indirect compute dispatch whose group
  count GPU passes earlier in the frame write. When those passes were in the same command buffer as the dispatch,
  it read a stale count, and in random frames its draws got no geometry.
- The fix: `MACBOX_DRAIN_BEFORE` commits the command buffer just before that dispatch. In one run of about 5
  minutes nothing flickered any more, at about one cut and 0.09 ms of CPU a frame, with no GPU errors. That run
  had 27.8 fps and GPU 32.9 ms a frame, measured with the interior-lighting fix off; with it on the GPU time is
  about 7 ms higher, see 8.7.
- Caveats: one run, with no run without the switch that night (the flicker had been in every earlier run from the
  same save). The value names a compute program of your title and is not shipped; you find it with the log helper
  (8.8). Jitter sign, LOD bias, frame interpolation, the spatial upscaler and two compute-ordering switches were
  tried first and did not help.

**8. Part of the picture looks out of focus while the camera stands still.** Worked around, not fixed.
- By the player's account: a focus-like blur over part of the picture, indoors and outdoors, while the camera
  stands still; it goes away when the camera is moved. Held in the centre of the screen for 5 seconds, the blurred
  area did not sharpen by itself (one run).
- **The workaround, as played:** upstream's `MACBOX_SKIP_PIPELINES`, pointed at the pixel shader of the **final
  composite** of the title's depth-of-field effect. Its draws are dropped. With it, the picture was sharp (one
  run, by the player's account). GPU time was 42.2 ms a frame with it against 45.6 ms without; both runs had heavy
  background load, so there is no frame-rate claim.
- **What it costs:** no depth of field at all, also where the title uses it on purpose.
- **Your value.** Skip only the effect's final composite; skipping its earlier passes was not tried and may leave
  the composite reading stale targets. The 16-digit hash belongs to your title, so none ships; `play.sh` takes it
  from your environment: `MACBOX_SKIP_PIPELINES=<hash> ./play.sh`. Finding it needs your own tools: on the Metal
  path this tree logs each shader's hash once, when it is translated (`shader translated stage=... hash=...`),
  but nothing that says which pass a pixel shader draws.
- **Suspected cause, not verified:** the focus distance moves towards its target by a time step each frame; if
  that step reaches the GPU as 0 on this layer, the focus never moves. The real fix, a correct time step, is open.
- Tried before, did not help: `MACBOX_NO_DEPTH_WRITE` for the letterbox-bar shader.

**9. Interior lighting.** Fixed (8.7); some open points.
- Interiors are no longer too dark. The cause: the ray-traced lighting got address 0 for the scene structure, so
  every ray missed.
- The fix is upstream PR #53 by Jay Jay Bos (JayyBG). This fork adds its switch (`MACBOX_BVH_ADDRESS`, on in
  `play.sh`), takes the structure's memory out of the page table when it is unmapped, and counts what happens.
- It adds about 7 ms of GPU time a frame everywhere. The frame rate drops by about 2 fps only where the GPU is the
  limit (measured standing and moving slowly); in fast driving it did not change. These are single short runs.
- Still open:
  - some memory that shaders read is still not readable to them: the `miss=` counter shows about 130–490 pages
    per 5 seconds in the world. In one trial run none of those pages lay in memory known to hold the structure, so
    what they are is not yet known;
  - a structure root already named is remembered, and memory committed in its window after that is not named until
    the root is forgotten (a cut, a buffer release, or 16 other roots named); this may be part of the `miss=` pages;
  - a green tint on a character and a window at night was reported upstream on the pull request; its fixes are not
    in this build, and it was not looked for here.

**10. Getting stuck in swimming pools.** A gameplay bug: when the player's character enters a swimming pool (a pool
specifically, not open water), the character tends to get stuck and loses health.
- Reported by the player; not investigated; cause unknown; no measurements.
- The player saw it before this fork's additions existed, on builds without them, so it is not caused by them.

## 13. What is not in this repository

- No game files, no saves, no keys.
- Data tied to a specific title build is not part of this repository. The file format is described in
  [`docs/title-build-data.md`](docs/title-build-data.md). Examples with made-up values are in
  `examples/diag-map-sites.txt` (for `MACBOX_DIAG_MAP_SITES`) and `examples/title-hooks.txt` (for
  `MACBOX_TITLE_HOOKS_SPEC`). Everything except these measurements works without the file.
- No value for `MACBOX_DRAIN_BEFORE` (8.8): it names one of a title's compute programs. You find yours with the log
  helper and pass it from your environment; without it, everything works except the vegetation fix.
- No value for `MACBOX_SKIP_PIPELINES` (section 12, item 8): it names a title's shader. Without it, everything works
  and the blur of item 8 stays.

## 14. Credits and licence

- **Upstream:** [macbox-gdk](https://github.com/0xjohnnydev/macbox-gdk) by 0xjohnnydev and its contributors.
- **Base:**
  - PR #85 and PR #92: code by gdemontalivet, opened upstream by cnocnalog;
  - PR #98: Nick Spreen (yspreen);
  - PR #53 (interior lighting, behind this fork's switch): Jay Jay Bos (JayyBG);
  - issue #66: reported by maaalrey; the issue credits the fix to zeex64.
- **The vegetation fix (8.8):** the idea and the shape of the command follow WinMac's `WINMAC_DRAIN_BEFORE`; the
  code was written for this tree.
- **Licence:** GPL-3.0-or-later. See `LICENSE` and [`docs/provenance.md`](docs/provenance.md), which has a dated
  entry for this fork's modifications of upstream `5558f45`.
