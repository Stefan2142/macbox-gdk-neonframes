# Data tied to a title build

A diagnostic reads its per-build data from a file outside the source tree.
Data tied to a specific title build is not part of this repository. This page
describes the file format; `examples/` holds an example with made-up values.
Everything except these measurements works without the file.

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
