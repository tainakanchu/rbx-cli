# rbx-cli — notes for agents

A GPL-2.0-or-later CLI over rbxport's `rbl-*` crates (git dependencies pinned
to one `rev`). Keep it generic: no consumer-specific names, no source-app
logic (no Traktor/Serato/… parsing); callers convert their data into the
request.

## Layout

- `src/lib.rs` — entry (`main()`), dispatch; `src/cli.rs` — clap definitions.
- `src/protocol.rs` — envelope types, error codes, exit codes, `PROTOCOL_VERSION`.
- `src/output.rs` — NDJSON / human output; `src/logging.rs` — tracing → stderr or `log` lines.
- `src/cancel.rs` — signals and stdin `cancel` lines.
- `src/request.rs` — `usb export` request types + validation.
- `src/export.rs` — `usb export` (parallel prepare → rbl-export → verify).
- `src/analyze.rs` (rbl-audio/rbl-analysis/rbl-anlz pipeline), `src/cache.rs`
  (analysis cache), `src/anlz.rs` (grid swap, cue lists), `src/grid.rs`
  (caller grids), `src/artwork.rs`, `src/device.rs` (reading a device).
- `src/usb.rs` (`inspect`, `verify`), `src/devices.rs`, `src/version.rs`.
- `src/schema.rs` → `schema/*.json`; `docs/protocol.md` is the contract.
- `tests/cli.rs` — end-to-end tests (WAVs generated in the test).

## Commands

```sh
cargo fmt
cargo clippy --all-targets -- -D warnings
cargo test                                  # slow first build (SQLCipher, symphonia)
RBX_CLI_UPDATE_SCHEMA=1 cargo test schema   # regenerate schema/ after changing types
```

## Rules

- Protocol versioning: additive changes (new optional request fields, new
  result fields/events/phases/error codes/capabilities) keep
  `PROTOCOL_VERSION`; anything breaking bumps it and is documented in
  `docs/protocol.md`. Update the schema files and the docs with every
  protocol change; add a capability string in `src/version.rs` for new
  features.
- `--json` stdout carries envelopes only, exactly one terminal
  `result`/`error`, last. Never `println!` elsewhere.
- Bump the rbxport `rev` for every `rbl-*` crate at once, always to the
  commit of an upstream release tag, together with `RBXPORT_REV` and
  `RBXPORT_VERSION` in `src/version.rs` (tests check them against
  Cargo.toml and Cargo.lock); the toolchain follows rbxport's. Also check
  `git log OLD..NEW -- crates/rbl-analysis crates/rbl-anlz/src
  crates/rbl-audio/src` upstream (and rbl-export's ANLZ rendering and
  waveform normalisation) and bump `ANALYSIS_REVISION` in `src/cache.rs`
  only if analysis output changed: it keys the analysis cache and
  device-analysis reuse, so bumping it re-analyses every track once.
  Device-analysis reuse also requires the stick's rbl-export
  `TRANSFORM_VERSION` to match (checked in code).
- Versioning: rbx-cli X.Y.Z is built on rbxport vX.Y; Z counts rbx-cli's
  own releases on that base and resets to 0 when moving to a new rbxport
  minor. Compatibility for callers is signalled by `PROTOCOL_VERSION` and
  capabilities, not by the version number. The exact upstream commit is
  reported as `rbxportRev`.
- Do not vendor or copy rbxport source; if an API is missing, say so.
- Every source file starts with `// SPDX-License-Identifier: GPL-2.0-or-later`.
