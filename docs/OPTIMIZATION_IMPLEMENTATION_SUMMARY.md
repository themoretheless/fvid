# Correction: implementation claims here are not in the tree

Verified on 2026-12-05. This summary claimed `src/memory/{mod,pool,string_interner}.rs`,
`src/codec/{cabac_batch,level_decode,run_length_skip}.rs` and edited
`src/codec/hevc_{transform,picture,block}.rs` as a completed optimization batch, with
percentages such as "~99.7% allocation reduction".

None of those paths exist; `src/codec/hevc_transform.rs`, `hevc_picture.rs` and
`hevc_block.rs` never existed in this crate at all (video codecs live in
`crates/fvid-codecs/src/codec/`). The percentages were design estimates presented as
measurements.

Read instead:

- `docs/MEMORY_POOLING_OPTIMIZATION.md` for what buffer reuse actually is.
- `docs/CREATED_MODULES_SUMMARY.md` for what SIMD does and does not exist.
- `docs/improvements/registry.json` for the accepted improvements with their evidence.

Performance work in this repo requires a measurement before a claim: the workspace forbids
`unsafe` outside `crates/fvid-cpu` (`Cargo.toml:42-43`), the toolchain is stable 1.98.1
(`rust-toolchain.toml:2`), and `lto = "thin"` with `codegen-units = 1` is already set for
release (`Cargo.toml:39-41`).
