# TinyASR (vendored)

The engine for Telegram's TinyASR speech models, from https://github.com/dkaraush/tinyasr at commit
`c2e03f2` (2026-12-29), licensed under Apache-2.0 (`LICENSE`).

Why a copy:

- The crates.io release (0.1.0) is GPL-3.0-or-later and older. The project moved to Apache-2.0 in
  commit `ded454f` (2026-12-29); don't take code or models from before it.
- A git dependency would download every model with the source (over 1 GB).

What differs from upstream:

- `src/pass.rs` is ours, with its `mod` and `pub use` lines in `src/lib.rs`: one decoding pass over a
  clip. Upstream's own API finds the sentences itself and ends each piece with "." or "...", and
  OpsTrellis already does its own cutting (`src/stt/live.rs`).
- For it, `BpeEncoder` in `src/context.rs` is visible to the crate and `src/model.rs` has `Model::allowed`.
- `Cargo.toml` allows dead code: a field only the C API reads.
- The C headers, the web demo, the benchmarks and the models are left out.

To update: copy upstream's `src/`, `LICENSE` and `Cargo.toml` over these, reapply the points above,
and run `compare_models` (docs/TESTING.md). Drop the copy once crates.io has an Apache-2.0 release
with a single-pass API, or once sherpa-onnx can load these models.
