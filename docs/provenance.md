# Source provenance

| Component | Source and notice |
|---|---|
| XMA decoder and tables | Adapted from FFmpeg's `libavcodec/wmaprodec.c` and `wmaprodata.h` under LGPL-2.1-or-later. The Rust files identify the upstream copyright holders and their GPL licensing choice. |
| Texture layout | AMD addrlib, distributed with Mesa. The MIT notice accompanies `crates/gdk-formats/src/texture.rs`. |
| GFX10 opcode names | Generated from Mesa's `aco_opcodes.py` at tag `mesa-22.3.0`. The Valve copyright and permission notice accompany `crates/gdk-shader/src/gfx10/opcodes.rs`. |
| Wine patches | The patches in `tools/macos/patches` declare [LGPL-2.1](licenses/LGPL-2.1.txt)-or-later. The view-tree patch identifies related upstream work. Its exact backport history and the original author of the host-mapping patch still need confirmation. The directory restart and CoreAudio timer patches target the public CrossOver 26.3.0 Wine source and are verified with authored x86-64 Windows probes. |
| Inherited loader, runtime and shader code | Source comments preserve known contributor credits and upstream revisions. The initial import does not identify an authoritative source and license grant for every file. |
| Wave synchronization and shader regressions | Inherited implementation notes attribute some workloads to observations of title shaders. The tests construct instructions and use a CPU model. Independent source authorization remains undocumented for these observations. |
| Console shader-container layouts | `crates/gdk-shader/src/native.rs` records layouts observed in shipped titles. The repository does not document authorization for the original samples or an independent derivation. |
| BCPack constant tables | `crates/gdk-formats/src/bcpack-tables.bin` (77,982 bytes) holds the static rANS probability models, rank tables, BC7 control codes, and dictionaries required to decode console BCPack DirectStorage streams (explicitly exempted in `xtask/src/policy.rs`). |

Changes to the imported source on December 1, 2026 include store entitlement handling, diagnostic output checks, replacement loader test inputs and removal of a benchmark attributed to title shader disassembly. Keep upstream notices with redistributed files. Resolve the outstanding source and license questions before publishing the full workspace.

FFmpeg references: [decoder](https://github.com/FFmpeg/FFmpeg/blob/n7.1/libavcodec/wmaprodec.c) and [tables](https://github.com/FFmpeg/FFmpeg/blob/n7.1/libavcodec/wmaprodata.h). These references identify the notices. The exact FFmpeg import revision is unrecorded.

## macbox-gdk-neonframes (December 9, 2026)

This repository is modified from upstream macbox-gdk (`https://github.com/0xjohnnydev/macbox-gdk`) at commit `5558f45`. Upstream's text above is unchanged.

| Part | Source and author |
|---|---|
| Audio: APU Opus/DSP decoding off the caller's thread, macOS audio thread scheduling | Upstream pull request #85 by gdemontalivet, carried as its own commit with its original author. |
| Metal: wraps and standalone textures in their own residency set; private textures outside heaps | Upstream pull request #98 by Nick Spreen, carried as its own commit with its original author. |
| Metal: opt-in amortized view-cache pruning and clean texture page verification | Upstream pull request #92 by gdemontalivet, carried as its own commit with its original author. |
| Metal: indirect mesh records of `(n, 0, 0)` run as `(n, 1, 1)` | Fix described in upstream issue #66 (reported by maaalrey; the issue credits zeex64 for the explanation and the fix). |
| Metal: descriptor sync scans in parallel from 8,192 slots (was 32,768), always on | The threshold value was taken from another fork of upstream. |
| Descriptors: a ray-tracing structure view's address reaches shaders | Upstream pull request #53 by Jay Jay Bos, carried as its own commit with its original author. Acts only with `MACBOX_BVH_ADDRESS=1` (next row). |
| Metal: `MACBOX_BVH_ADDRESS` (the switch for pull request #53), structure memory leaving the page table when it is unmapped, `bvh=[...]` counters | Written for this repository. Off by default. |
| Metal: a page-table entry is written in one 8-byte store | Written for this repository. Always on. |
| Metal: the command buffer is committed before named compute programs' indirect dispatches (`MACBOX_DRAIN_BEFORE`, its log helper `MACBOX_DRAIN_BEFORE_LOG`, `drain=[...]` counters) | Written for this repository. Off by default. The idea and the shape of the bridge command follow WinMac's `WINMAC_DRAIN_BEFORE` (`https://github.com/sahib453/WinMac`, GPL-3.0); the code was written for this tree. No value naming a title's program is part of this repository. |
| Diagnostics: stopwatch timers, gap tracker, event trace, stall capture, slow steps, map call sites, per-texture upload records, memory-state fields, heartbeat probe, memory account | Written for this repository. Off by default except the cheap memory-state fields. |
| Metal bridge: residency update variants (`MACBOX_METAL_RES_DEFER` and related switches) | Written for this repository. Off by default. |
| DirectStorage: in-memory cache of decoded results (`MACBOX_DSTORAGE_MEMCACHE`) | Written for this repository. Off by default. |
| Loader: log-only title hooks (`MACBOX_TITLE_HOOKS`) | Written for this repository. Off by default. Data tied to a specific title build is not part of this repository (`docs/title-build-data.md`). |
| Metal: texture uploads follow the views' level (`MACBOX_TEX_FOLLOW_MIN`), never-uploaded unnamed textures left out (`MACBOX_TEX_SKIP_UNNAMED`) | Written for this repository. Off by default. |
| Metal: per-frame caps on releases and evictions, lazy residency removals, title-only working set (`MACBOX_REAP_MAX_PER_FRAME`, `MACBOX_EVICT_MAX_PER_PASS`, `MACBOX_RES_REMOVE_LAZY`, `MACBOX_HELD_LIMIT_MIB`, `MACBOX_XMEM_WS_TITLE_ONLY`) | Written for this repository. Off by default. |
