use fvid_media::{
    CopyOptions, SubtitleCodec, SubtitleConvertOptions, burn_subtitles,
    convert_subtitles_with_controls, plan_burn_subtitles, plan_convert_subtitles_with_controls,
    plan_trim, trim,
};
use std::fs;
use std::path::PathBuf;

#[test]
fn wave_remux_subtitle_convert_and_burn_reuse_handles() {
    let temp = std::env::temp_dir().join(format!(
        "fvid-wave-sub-burn-handle-reuse-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&temp);
    fs::create_dir_all(&temp).unwrap();

    // 1. WAVE trim & plan_trim with LIST INFO chunk (unbounded and bounded memory)
    let wav_in = temp.join("in.wav");
    let mut wav_bytes = Vec::new();
    wav_bytes.extend_from_slice(b"RIFF");
    wav_bytes.extend_from_slice(&0u32.to_le_bytes()); // placeholder
    wav_bytes.extend_from_slice(b"WAVE");
    wav_bytes.extend_from_slice(b"fmt ");
    wav_bytes.extend_from_slice(&16u32.to_le_bytes());
    wav_bytes.extend_from_slice(&1u16.to_le_bytes()); // PCM
    wav_bytes.extend_from_slice(&1u16.to_le_bytes()); // 1 channel
    wav_bytes.extend_from_slice(&1000u32.to_le_bytes()); // 1000 Hz
    wav_bytes.extend_from_slice(&2000u32.to_le_bytes()); // byte rate
    wav_bytes.extend_from_slice(&2u16.to_le_bytes()); // block align
    wav_bytes.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    wav_bytes.extend_from_slice(b"LIST");
    let info_payload = b"INFOINAM\x06\x00\x00\x00hello\x00";
    wav_bytes.extend_from_slice(&(info_payload.len() as u32).to_le_bytes());
    wav_bytes.extend_from_slice(info_payload);
    wav_bytes.extend_from_slice(b"data");
    let pcm = vec![0u8; 200]; // 100 frames = 100_000 us
    wav_bytes.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
    wav_bytes.extend_from_slice(&pcm);
    let riff_len = (wav_bytes.len() - 8) as u32;
    wav_bytes[4..8].copy_from_slice(&riff_len.to_le_bytes());
    fs::write(&wav_in, &wav_bytes).unwrap();

    let wav_plan = plan_trim(&wav_in, 0, 50_000, &CopyOptions::default()).unwrap();
    assert_eq!(wav_plan.command, "trim");

    let wav_out = temp.join("trimmed.wav");
    let wav_stats = trim(&wav_in, &wav_out, 0, 50_000, &CopyOptions::default()).unwrap();
    assert_eq!(wav_stats.payload_bytes, 100);
    let wav_bytes = fs::read(&wav_out).unwrap();
    assert!(wav_bytes.windows(info_payload.len()).any(|bytes| bytes == info_payload));

    let bounded = CopyOptions {
        max_controlled_bytes: Some(1 << 20),
        ..CopyOptions::default()
    };
    let bounded_out = temp.join("trimmed-bounded.wav");
    let bounded_stats = trim(&wav_in, &bounded_out, 0, 50_000, &bounded).unwrap();
    assert_eq!(bounded_stats.payload_bytes, wav_stats.payload_bytes);
    assert_eq!(fs::read(bounded_out).unwrap(), wav_bytes);

    // 2. Subtitle conversion plan & convert across SRT, ASS, and MKV inputs
    let srt_in = temp.join("test.srt");
    fs::write(
        &srt_in,
        "1\n00:00:00,000 --> 00:00:00,500\nHello world\n",
    )
    .unwrap();
    let sub_opts = SubtitleConvertOptions {
        streams: Vec::new(),
        codec: SubtitleCodec::Ass,
    };
    let srt_mkv = temp.join("from-srt.mkv");
    let srt_plan =
        plan_convert_subtitles_with_controls(&srt_in, &sub_opts, &CopyOptions::default()).unwrap();
    assert_eq!(srt_plan.command, "convert-subtitles");
    let srt_stats = convert_subtitles_with_controls(
        &srt_in,
        &srt_mkv,
        &sub_opts,
        &CopyOptions::default(),
    )
    .unwrap();
    assert_eq!(srt_stats.cues, 1);

    // Convert from MKV subtitle source
    let mkv_mkv = temp.join("from-mkv.mkv");
    let mkv_plan =
        plan_convert_subtitles_with_controls(&srt_mkv, &sub_opts, &CopyOptions::default()).unwrap();
    assert_eq!(mkv_plan.command, "convert-subtitles");
    let mkv_stats = convert_subtitles_with_controls(
        &srt_mkv,
        &mkv_mkv,
        &sub_opts,
        &CopyOptions::default(),
    )
    .unwrap();
    assert_eq!(mkv_stats.cues, 1);

    // 3. Subtitle burn-in from Y4M and Matroska sources
    let burn_y4m = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/playback-errors/subtitle-burn.y4m");
    let burn_srt = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/playback-errors/subtitle-burn.srt");
    let burn_out = temp.join("burned.mkv");
    let burn_plan = plan_burn_subtitles(&burn_y4m, &burn_srt, &CopyOptions::default()).unwrap();
    assert_eq!(burn_plan.command, "burn-subtitles");
    let burn_stats =
        burn_subtitles(&burn_y4m, &burn_out, &burn_srt, &CopyOptions::default()).unwrap();
    assert_eq!(burn_stats.video_frames, 3);
    let ffv1 = fvid_media::decode_video(&burn_out).unwrap();
    assert_eq!(ffv1.video_frames, burn_stats.video_frames);

    let mp4 = burn_y4m.with_file_name("avc-bypass-lossless.mp4");
    let mp4_plan = plan_burn_subtitles(&mp4, &burn_srt, &CopyOptions::default()).unwrap();
    assert_eq!(mp4_plan.command, "burn-subtitles");
    let mp4_out = temp.join("burned-mp4.mkv");
    let stats = burn_subtitles(&mp4, &mp4_out, &burn_srt, &CopyOptions::default()).unwrap();
    let original = fvid_media::decode_video(&mp4).unwrap();
    let rendered = fvid_media::decode_video(&mp4_out).unwrap();
    assert!(original.video_frames > 0);
    assert_eq!(stats.video_frames, original.video_frames);
    assert_eq!(rendered.video_frames, original.video_frames);

    let multitrack =
        burn_y4m.with_file_name("multitrack-lossless-budget-parity/multitrack-avc-aac.mp4");
    let options = CopyOptions::default();
    let refusal = "owned subtitle burn requires Y4M or supported single-track Matroska/MP4 video";
    let plan_error = plan_burn_subtitles(&multitrack, &burn_srt, &options).unwrap_err();
    assert_eq!(plan_error.to_string(), refusal);
    let rejected_output = temp.join("rejected-multitrack.mkv");
    let export_error =
        burn_subtitles(&multitrack, &rejected_output, &burn_srt, &options).unwrap_err();
    assert_eq!(export_error.to_string(), refusal);
    assert!(!rejected_output.exists());

    let _ = fs::remove_dir_all(&temp);
}
