# Switch reference (this fork's additions)

Every environment variable this fork adds on top of upstream `5558f45` and the base pull requests. Upstream's own
switches, and those of the base pull requests (#85 audio, #92 view pruning and clean verify, #98 `MACBOX_METAL_TEX_HEAPS`),
are in `docs/macos.md` and are not repeated here; that includes `MACBOX_SKIP_PIPELINES`, which `play.sh` passes
from your environment (README section 12, item 8). `README.md` section 5 lists what `play.sh` sets.

**Untested values.** Every switch is off (or inert) unless set. Values other than the played ones are **untested
unless the "Tested values" column says otherwise**. "Played" means the value in `play.sh`; "—" means it is not set
there, so the code default applies.

## Interior lighting (README 8.7)

| Name | Code default | Played | What it does | Tested values |
|---|---|---|---|---|
| `MACBOX_BVH_ADDRESS` | off | `1` | upstream PR #53: a ray-tracing structure view gives shaders the structure's address, and the memory holding it (the title buffer holding the root, else the pages of the 4 MiB window around it that title memory holds then) is named in the page table, readable and writable. Pages leave that naming when their memory is unmapped. Needs `MACBOX_BVH_BUILDER=1` (`run.sh`'s default) and `MACBOX_BVH_MISS` unset. No shader is translated again for it | 0, 1 (single short runs: GPU about +7 ms a frame; about 2 fps less where the GPU is the limit, none in fast driving) |

With the switch on, the 5-second `metal frame summary` line ends in
`bvh=[addr=on views= placed=(off=) named=<buf>/<win>(<MiB>) empty= covered= cut= miss=<pages>/<regions>]`, counted
over those 5 seconds:

| Field | What it counts |
|---|---|
| `views` | descriptor slots written with a structure's address |
| `placed` | structure views of placed memory, which get no address from this switch; `off`: those whose location is neither 0 nor the placed memory's address |
| `named` | structure namings made: title buffers / windows, and the MiB they added |
| `empty` | roots over memory nothing holds yet (nothing named; tried again next time) |
| `covered` | roots already named |
| `cut` | pages that left a structure naming because their memory was unmapped |
| `miss` | pages shaders touched through the page table and found unnamed, and 256 MiB regions with no page block at all: memory shaders still cannot read (any shader, not only ray tracing) |

## Commit before a compute program's indirect dispatch (README 8.8)

| Name | Code default | Played | What it does | Tested values |
|---|---|---|---|---|
| `MACBOX_DRAIN_BEFORE` | off | the title's cull program with `:cut`; yours from your environment (no value ships) | `<hash prefix>[,<hash prefix>...][:cut\|:wait]`. Before each indirect dispatch of a compute program whose shader hash (as in `shader translated` log lines) starts with one of the prefixes (4 to 16 hex digits), the command buffer being filled is committed and encoding goes on in a new one. `:cut` (the default) does not wait; `:wait` also waits until the GPU has finished the committed one. Entries that are not 4 to 16 hex digits are left out with a warning; an unknown mode turns the switch off. Direct dispatches are never touched | one prefix with `:cut` in one run of about 5 minutes; `:wait` not played |
| `MACBOX_DRAIN_BEFORE_LOG` | off | — (`play.sh` turns it on only with `DRAIN_LOG=1`) | log only, for finding the value: just before each frame summary, a `MACBOX_DRAIN_BEFORE_LOG:` line with the compute programs that had indirect dispatches, as `<hash> <dispatches/frame> (counted <of them with a count buffer>)`: first every program at 4 or fewer per frame (up to 32), then the 8 most dispatched. Takes a lock on every indirect dispatch | used to find the played value |

With `MACBOX_DRAIN_BEFORE` set, the 5-second `metal frame summary` line ends in
`drain=[on hashes=<prefixes> n= cut|wait ms= empty= recorded=]`, per frame over those 5 seconds:

| Field | What it counts |
|---|---|
| `hashes` | the prefixes in use |
| `n` | drains the Metal bridge carried out |
| `cut` / `wait` | the mode |
| `ms` | CPU time spent in them: ending the encoders, the residency commit, the commit, a new command buffer and, with `:wait`, the wait |
| `empty` | drains with nothing encoded since the last commit (nothing was committed) |
| `recorded` | only when it differs from `n`: drains recorded into lists (lists dropped, or submitted in the next window) |

A drain's residency commit is booked under its own path, `d`, in the `res=[...]` fields of the long-frame line and
the frame summary. The `:wait` wait is not booked in the `sw.batch.commit.*` timers; it is in `ms` above.

## Residency updates (README 8.2)

| Name | Code default | Played | What it does | Tested values |
|---|---|---|---|---|
| `MACBOX_METAL_RES_DEFER` | off | `1` | when the residency lock is busy, queue the add/remove in order; the next holder drains the queue before any submit | 0, 1 (runs off/on/off) |
| `MACBOX_METAL_RES_EAGER` | off | `0` | a helper thread commits the wraps' residency set in quiet moments (implies DEFER) | 1 in one short run; not played since |
| `MACBOX_METAL_RES_EAGER_US` | 2000 | — | helper debounce (µs), 0..100000 | only the default |
| `MACBOX_METAL_RES_EAGER_QUIET_US` | 2000 | — | how long the submit thread must be idle (µs), 200..100000 | only the default |
| `MACBOX_METAL_RES_EAGER_MAIN` | off | `0` | the helper also commits the main set, outside a window around presents | not tested |
| `MACBOX_METAL_RES_EAGER_MAIN_WINDOW_US` | 8000 | — | that window (µs), 500..100000 | not tested |
| `MACBOX_METAL_RES_PREWARM_HEAP` | off | `0` | make and commit the next 256 MiB buffer heap ahead (needs EAGER) | not tested |

## DirectStorage decode cache (README 8.3)

| Name | Code default | Played | What it does | Tested values |
|---|---|---|---|---|
| `MACBOX_DSTORAGE_MEMCACHE` | off | `1` | cache decoded BCPack results in memory | 0, 1 |
| `MACBOX_DSTORAGE_MEMCACHE_ZLIB` | off | `1` | also cache zlib-only results (needs the switch above) | 0, 1 |
| `MACBOX_DSTORAGE_MEMCACHE_MB` | 4096 with BCPack only; 2048 with zlib on (64..16384) | `2048` | cap in MiB: BCPack's without zlib; with zlib on, the zlib part (or both kinds when `_BCPACK_MB=0`) | 4096 (BCPack only), 2048; 6144 shared froze the test machine once |
| `MACBOX_DSTORAGE_MEMCACHE_BCPACK_MB` | 1024 (64..16384; 0 = share the cap above) | `1024` | BCPack's own cap in MiB, with zlib on | 1024; 0 (shared 2 GiB cap: BCPack hits 67 % instead of 83 %) |
| `MACBOX_DSTORAGE_MEMCACHE_ADMIT` | 2 with zlib on, else 1 (1..8) | — | keep a result only at its n-th request | 1 (filled a 6 GiB cap fast), 2 |
| `MACBOX_DSTORAGE_MEMCACHE_BCPACK_ADMIT` | 1 (1..8) | — | the same for BCPack, with zlib on | 1; 2 in the shared-cap run |
| `MACBOX_DSTORAGE_MEMCACHE_RAMP_MB_S` | 32 (0 = off) | — | growth brake: at most this many MiB of results kept per second | only the default |
| `MACBOX_DSTORAGE_MEMCACHE_BCPACK_RAMP` | off | — | BCPack results count against the brake too | on in the shared-cap run |
| `MACBOX_DSTORAGE_MEMCACHE_MIN` | 0 | — | skip results smaller than this many bytes | not tested |
| `MACBOX_DSTORAGE_MEMCACHE_CHECK` | off | — | check mode: decode every hit anyway, compare it with the cached bytes, deliver the fresh ones | 1 in check runs (0 mismatches) |

## Texture upload policy (README 8.4, 8.5)

| Name | Code default | Played | What it does | Tested values |
|---|---|---|---|---|
| `MACBOX_TEX_FOLLOW_MIN` | off | `1` | uploads and write watches follow the finest live view's first mip | 0, 1 (one pair) |
| `MACBOX_TEX_FOLLOW_NARROW_FRAMES` | 8 | `8` | frames before a wider tracked range is narrowed again | only the played value |
| `MACBOX_TEX_SKIP_UNNAMED` | off (needs FOLLOW_MIN) | `1` | do not upload a never-uploaded texture that no live descriptor names | 0, 1 |

## Memory release and eviction pacing (README 8.6)

| Name | Code default | Played | What it does | Tested values |
|---|---|---|---|---|
| `MACBOX_REAP_MAX_PER_FRAME` | 0 (no bound) | `2000` | at most n due releases per frame | 0, 2000 |
| `MACBOX_REAP_HIGH_WATER` | 50000 | — | safety: drain everything when the queue holds more | only the default |
| `MACBOX_REAP_MAX_AGE` | 64 | — | safety: drain everything when the oldest item is this many frames past due | only the default |
| `MACBOX_EVICT_MAX_PER_PASS` | 0 (256, unbounded above the hard budget) | `1024` | at most n evictions per pass, also above the hard budget | 0, 1024 |
| `MACBOX_EVICT_SPANS_MAX_PER_PASS` | 256 | — | span-eviction candidates per pass | only the default |
| `MACBOX_RES_REMOVE_LAZY` | off | `1` | queue residency removals and commit them in slices, never on a long frame's present | 0, 1 |
| `MACBOX_RES_REMOVE_SLICE` | 256 | — | removals per slice | only the default |
| `MACBOX_RES_REMOVE_LONG_MS` | 50 | — | a frame this long gets no removal-only commit at its present | only the default |
| `MACBOX_HELD_LIMIT_MIB` | 1024 | `16384` | one limit on everything held back; past it everything is released at once | 16384 in play; 1024 and 3072 only in an offline replay of recorded runs |

## Title memory report

| Name | Code default | Played | What it does | Tested values |
|---|---|---|---|---|
| `MACBOX_XMEM_WS_TITLE_ONLY` | off | `0` | report only the title's own memory to `XMemGetWorkingSetStatistics` | not tested (the title never called it in the logged runs) |
| `MACBOX_XMEM_WS_WALK` | off | — | count the title's memory even when not reporting it | not tested in play |

## Instrumentation (README 7)

| Name | Code default | Played | What it does |
|---|---|---|---|
| `MACBOX_DIAG_TIMERS` | on when `MACBOX_METAL_STATS` is set | `1` | stopwatch timers; `0` turns them off |
| `MACBOX_DIAG_GAPS` | on with the timers | `1` | gap tracker |
| `MACBOX_DIAG_GAP_MS` | 20 | `20` | smallest gap recorded (ms) |
| `MACBOX_DIAG_STEPS` | off | `0` | slow-step lines |
| `MACBOX_DIAG_STEP_MS` | 5 | — | smallest step recorded (ms) |
| `MACBOX_DIAG_STEP_LINES` | 40 | — | slow-step lines per frame |
| `MACBOX_DIAG_BUILDING_HIST` | off | `0` | hold and wait histograms of the `BUILDING` lock |
| `MACBOX_DIAG_PHASES` | off | `0` | per-call phase timers |
| `MACBOX_DIAG_DS_REQUESTS` | off (a file path turns it on) | a file | DirectStorage request log |
| `MACBOX_DIAG_DS_ALL` | off | — | log every request, not only BCPack |
| `MACBOX_DIAG_DS_HASH` | off | — | hash request contents in the log |
| `MACBOX_DIAG_UPLOAD_PROBES` | off | — | upload-pass probes (expensive: they slowed the game) |
| `MACBOX_DIAG_UPLOAD_LOG` | off (a file path) | — | per-texture upload record (needs the probes) |
| `MACBOX_DIAG_UPLOAD_LOG_MAX_MB` | 512 | — | cap of that log |
| `MACBOX_DIAG_UPLOAD_HASH` | off | — | content hashes in that log |
| `MACBOX_DIAG_TRACE` | off (a file path) | — | event trace |
| `MACBOX_DIAG_TRACE_WAIT_US`, `MACBOX_DIAG_TRACE_HOLD_US`, `MACBOX_DIAG_TRACE_SCOPE_US` | 100, 200, 500 | — | trace thresholds (µs) |
| `MACBOX_DIAG_TRACE_MAX_MB` | 1024 | — | trace file cap |
| `MACBOX_DIAG_TRACE_SECONDS`, `MACBOX_DIAG_TRACE_KEEP_SECONDS` | 0, 0 | — | stop after / keep only the last seconds |
| `MACBOX_DIAG_TRACE_RECORDS` | 1M | — | ring size |
| `MACBOX_DIAG_TRACE_BW_ALL` | off | — | trace every `BUILDING` write, however short |
| `MACBOX_DIAG_HEARTBEAT` | off | `0` | heartbeat probe |
| `MACBOX_DIAG_HEARTBEAT_US`, `MACBOX_DIAG_HEARTBEAT_W_US` | 2000, 10000 | — | probe periods (µs) |
| `MACBOX_DIAG_ACCT` | off | `0` | memory account |
| `MACBOX_DIAG_ACCT_WALK_S` | none | — | walk the memory map by tag every n s (10..3600) |
| `MACBOX_PROFILE_STALL_MS`, `MACBOX_PROFILE_STALL_GAP`, `MACBOX_PROFILE_STALL_KEEP` | 150, 2, 6 | — | stall sections for upstream's `MACBOX_PROFILE` sampler |
| `MACBOX_DIAG_MAP_SITES` | none | — | file naming the title's memory-mapping call sites; without it every site is reported as "other" with its raw address (format: `docs/title-build-data.md`) |
| `MACBOX_TITLE_HOOKS` | off (a log file) | — | log-only title hooks |
| `MACBOX_TITLE_HOOKS_SPEC` | none | — | your spec file (none shipped; format: `docs/title-build-data.md`) |
| `MACBOX_TITLE_HOOKS_SET` | all hooks of the spec | — | place only the named hooks |
| `MACBOX_TITLE_HOOKS_MAX_MB` | 256 | — | log cap |
| `MACBOX_TITLE_HOOKS_RING` | 1024 | — | events per thread ring |

**Tools and tests only** (not read by a normal run): `MACBOX_CAP_REPLAY`, `MACBOX_CAP_REPLAY_PENDING`,
`MACBOX_CAP_REPLAY_HELD_LIMIT_MIB` (an offline replay test of the caps; its driver script is not included); `MACBOX_DRYRUN_EXE`, `MACBOX_DRYRUN_SPEC`,
`MACBOX_DRYRUN_OUT` (an offline title-hooks test); `MACBOX_TH_TEST_LOG` (a test).
