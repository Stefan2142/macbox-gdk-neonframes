# Data tied to a title build

Two diagnostics read their per-build data from files outside the source tree.
Data tied to a specific title build is not part of this repository. This page
describes the two file formats; `examples/` holds one example of each, with
made-up values. Everything except these measurements works without the files.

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
