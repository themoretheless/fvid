# Correction: the modules listed here were never created

This document used to report `src/memory/mod.rs`, `src/memory/pool.rs`,
`src/memory/string_interner.rs`, `src/codec/cabac_batch.rs`, `src/codec/level_decode.rs`,
`src/codec/run_length_skip.rs`, `src/codec/simd_dct.rs`, `src/color/simd_rgb_convert.rs`
and `src/container/string_interner.rs` as created and unit-tested, with test counts and
allocation-reduction figures.

Checked on 2026-12-05: none of those paths exist, none are declared in `src/lib.rs`,
`src/codec/mod.rs` or `crates/fvid-cpu/src/lib.rs`, and no quoted figure was measured.
The commit that added this file recorded an intention as if it were an implementation.

The equivalent functionality that does exist:

- Transform scratch reuse: see `docs/MEMORY_POOLING_OPTIMIZATION.md`.
- Hand-written SIMD lives only in `crates/fvid-cpu`, because the workspace forbids
  `unsafe` elsewhere (`Cargo.toml:42-43`, `crates/fvid-codecs/src/lib.rs:4`) and the
  toolchain is pinned to stable 1.98.1 (`rust-toolchain.toml:2`), so `portable_simd` is
  unavailable. HEVC IDCT dispatches at `crates/fvid-cpu/src/lib.rs:2304` with NEON at
  `:2099,:2122,:2153` and AVX2 at `:2210,:2236,:2263`; motion compensation, deblocking,
  AV1 CDEF and the VP9 loop filter are covered at `:560,:725,:1191,:1595,:2543-:3642`.
- Reverse-group / zero-block skipping in residual decode:
  `crates/fvid-codecs/src/codec/hevc_residual.rs:374-389`, DC-only fast path at
  `hevc_transform.rs:123-130`.

Still genuinely absent, i.e. open work rather than completed work:

- SIMD for the AV1 and VP9 inverse transforms (`av1_transform.rs`, `vp9_transform.rs`
  contain no `fvid_cpu::` call).
- SIMD for CPU YUV-to-RGB / RGB-to-YUV (`src/playback/video/native.rs:1212`,
  `src/playback/video/packed.rs:461-560` are scalar fixed point; only GPU and CUDA paths
  are vectorized).
- CABAC level-bin batching or a Golomb-Rice decode table: bins are decoded one at a time
  (`hevc_residual.rs:435-449`, `:485-521`).
- String interning: no `Arc<str>` interner; container codec tags match as plain `&str`.

Improvements that were actually accepted are recorded in
`docs/improvements/registry.json`, not here.
