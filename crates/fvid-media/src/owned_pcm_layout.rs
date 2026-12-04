//! Bit-preserving planar-to-packed layouts; delegates SIMD interleaving to `fvid-cpu`.

/// Pack equal-length planar samples without changing their representation.
/// All geometry is validated before output is touched.
pub fn pack(planes: &[&[u8]], output: &mut [u8], sample_bytes: usize) -> Result<(), String> {
    fvid_cpu::pcm_layout::pack(planes, output, sample_bytes)
}

#[cfg(test)]
mod checked_tests {
    use super::pack;
    #[test]
    fn geometry_errors_preserve_output_and_24_bit_packing_is_exact() {
        let mut output = [0xa5; 12];
        for (planes, bytes) in [
            (vec![], 3),
            (vec![&[1u8, 2][..]], 3),
            (vec![&[0u8; 6][..], &[0u8; 3][..]], 3),
            (vec![&[0u8; 6][..]], 3),
        ] {
            assert!(pack(&planes, &mut output, bytes).is_err());
            assert_eq!(output, [0xa5; 12]);
        }
        pack(
            &[&[1, 2, 3, 4, 5, 6], &[7, 8, 9, 10, 11, 12]],
            &mut output,
            3,
        )
        .unwrap();
        assert_eq!(output, [1, 2, 3, 7, 8, 9, 4, 5, 6, 10, 11, 12]);
    }
}
