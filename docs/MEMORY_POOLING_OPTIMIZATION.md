# Buffer reuse in the decoder hot paths

Verified against the tree on 2026-12-05. This file previously described a generic pooling
layer (`src/memory/pool.rs`, `TransformScratchBuffer`, `Pool<T>`, `FrameArena`,
`MotionVectorPool`, `CuStatePool`) and quoted allocation counts plus a 15-25% throughput
gain. That code does not exist and those numbers were never measured.

## What exists today

Scratch buffers are caller-owned and reused across blocks; there is no pool abstraction.

- `crates/fvid-codecs/src/codec/hevc_transform.rs:26` (`reconstruct`) and `:52`
  (`reconstruct_with_precision`) receive `scratch: &mut Vec<i32>` and `out: &mut Vec<i32>`
  and only `resize` them (`:89`, `:96`, `:159`). The contract is stated at `:25`.
- `crates/fvid-codecs/src/codec/hevc_picture.rs:1406-1410` keeps `coeff_arena`, `scratch`,
  `pred_scratch`, `transform_scratch`, `residual_scratch` alive for the decoder's lifetime
  and clears rather than reallocates them.
- `crates/fvid-codecs/src/codec/av1_picture.rs:159-169` mirrors this with `tx_scratch`,
  `residual_scratch`, `lossless_scratch`, `dequant_scratch`, `transforms_scratch`.
- Coefficient decode writes into an arena: `crates/fvid-codecs/src/codec/hevc_residual.rs:346`.
- Allocation is checked growth, not caching: `crates/fvid-control/src/error.rs:108-114`.

## What does not exist

- No generic `Pool<T>`/`Pooled` trait, arena allocator or scratch ring in any crate.
- No `thread_local!` buffer cache in decoders; the only users are
  `crates/fvid-camera-ffi/src/lib.rs:12`, `crates/fvid-media/src/input_policy.rs:3`,
  `crates/fvid-media/src/owned_wav_file.rs:7`.
- Real pools are purpose-specific: `hevc_view_component.rs:137` (pictures),
  `crates/fvid-cuda/src/device_pool.rs:55` (devices), `crates/fvid-cpu/src/parallel.rs:48`
  (worker threads).

## Open work

`resize` retains capacity once the high-water block size is reached, so the HEVC and AV1
transform paths already avoid per-block allocation. A pool in front of them adds
indirection without a measured benefit; land a benchmark against the current
`&mut Vec<i32>` contract first, and only then reopen this document.
