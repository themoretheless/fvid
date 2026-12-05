# Correction: this session report describes work that is not in the tree

Dated 2026-10-22, this file listed items #61-#73 and #101/#109/#123 as implemented, with
per-item code listings for `src/memory/pool.rs`, `src/codec/cabac_batch.rs`,
`src/codec/level_decode.rs` and `src/codec/run_length_skip.rs`.

Verified on 2026-12-05: none of those files exist and no such modules are declared, so
the listings were never compiled, let alone tested. Treat every count and percentage in
the original text as unmeasured.

Current accurate state of the same subjects:

- Plan item #61-#73 (buffer pooling): the decoder already reuses caller-owned scratch
  buffers; see `docs/MEMORY_POOLING_OPTIMIZATION.md`.
- Plan item #101 (CABAC context batching): absent. Bins decode one at a time in
  `crates/fvid-codecs/src/codec/hevc_residual.rs:435-449` and `:485-521`.
- Plan item #109 (level decode table): absent; only context-initialisation tables exist
  (`crates/fvid-codecs/src/codec/hevc_cabac.rs:63-91`).
- Plan item #123 (run-length skipping): already implemented long before this document, as
  coded-sub-block skipping in `crates/fvid-codecs/src/codec/hevc_residual.rs:374-389`.

Anything accepted goes through `docs/improvements/registry.json` with a regression test
and an evidence file.
