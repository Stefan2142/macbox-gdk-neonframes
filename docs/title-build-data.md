# Data tied to a title build

Two diagnostics read their per-build data from files outside the source tree,
and two switches take per-title values from the environment. Data tied to a
specific title build is not part of this repository. This page describes the
two file formats and the values; `examples/` holds one example of each file,
with made-up values. Everything except these measurements and those two
fixes works without them.

## Call-site table: `MACBOX_DIAG_MAP_SITES=<file>`

With the stopwatch timers on (`MACBOX_METAL_STATS=1`), XMem's
`XMemMapPhysicalPages` and `XMemMapPhysicalPagesScatter` calls are counted by
the call site in the title image that made them (`maps=[...]` in the long-frame
line and in the 5-second "metal diag timers" line,
`crates/gdk-gpu/src/diag_maps.rs`). The file names those sites:

```text
# comment
<name> <first call RVA> [<last call RVA>]
```

- One site per line; `#` starts a comment; blank lines are skipped.
- RVAs are hex (`0x` optional) and name the call instruction, relative to the
  image base. With a last RVA, every call instruction in `[first, last]`
  counts under the name.
- At most 16 sites. `other` and `host` are reserved. A line that does not
  parse is left out, and one warning gives the number of such lines.
- A POSIX path (`/...`) is taken as `Z:\...`.

Without the file every call from the image counts under `other`, and `top=`
shows the commonest raw call-site RVAs (`i+0x<rva>:<calls>`).

Example: [`examples/diag-map-sites.txt`](../examples/diag-map-sites.txt).

## Title hooks: `MACBOX_TITLE_HOOKS_SPEC=<file>`

`MACBOX_TITLE_HOOKS=<log file>` places log-only observation hooks into the
title's code (off by default; off, the image is not changed). The spec file
lists the hooks, one per line:

```text
hook <name> entry|call <rva> <bytes hex> [every=F/P] [when=<field>] <field>=<expr>[/fmt] ...
```

- `entry`: `<bytes>` are the displaced prologue (5 to 32 bytes of whole,
  position-independent instructions); `call`: the 5-byte `E8 rel32` at a call
  site. A hook whose bytes are not found at its RVA is not placed (one warning
  names it); the others are.
- `MACBOX_TITLE_HOOKS_SET=a,b` places only the named hooks.
- Expressions, formats, the log format and the cost and safety rules are
  described in the module documentation of
  `crates/gdk-loader/src/title_hooks.rs`.

Example: [`examples/title-hooks.txt`](../examples/title-hooks.txt).

## Commit before a compute program: `MACBOX_DRAIN_BEFORE=<value>`

A value, not a file: the start of the shader hash of one or more of the
title's compute programs (README 8.8). It names a program of one title
build, so no value ships; `play.sh` takes it from your environment:

```sh
MACBOX_DRAIN_BEFORE=0123abcd ./play.sh     # a made-up value
```

- Format: `<4 to 16 hex digits>[,...][:cut|:wait]`; `:cut` is the default.
- The hashes are those of the `shader translated` log lines. How to find the
  program: README 8.8, with the log-only helper (`DRAIN_LOG=1 ./play.sh`).
- A title update that changes the program changes its hash, and the value
  has to be found again.

## Skipping a shader: `MACBOX_SKIP_PIPELINES=<hash>,...`

Upstream's switch (`docs/macos.md`): pipelines with these shaders (full
16-digit hashes) get no host pipeline, and their draws are dropped.
`play.sh` takes it from your environment, for the depth-of-field workaround
of README section 12, item 8; no hash ships:

```sh
MACBOX_SKIP_PIPELINES=0123456789abcdef ./play.sh     # a made-up value
```
