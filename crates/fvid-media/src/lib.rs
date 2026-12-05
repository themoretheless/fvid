#![deny(unsafe_code)]
#![deny(unsafe_op_in_unsafe_fn)]
//! FVid media layer. Owned operation contracts are available without libav.
//! Public operations always use owned implementations; FFmpeg is benchmark-only.
mod input_policy;
#[cfg(feature = "native-cuda")]
mod hw_types;
#[cfg(feature = "native-cuda")]
pub use hw_types::{HwFilterOptions, HwFilterStats};
#[cfg(feature = "native-cuda")]
pub mod owned_hw_filter;
#[cfg(feature = "native-cuda")]
pub use owned_hw_filter::hw_filter;
#[cfg(feature = "native-cuda")]
pub mod owned_hw_decode;
#[cfg(feature = "native-cuda")]
pub use owned_hw_decode::decode_video_cuda;
pub mod owned_avc_annexb;
pub mod owned_hevc_annexb;
#[cfg(feature = "native-cuda")]
#[allow(unsafe_code)]
pub mod owned_nvdec_avc;
#[cfg(feature = "native-cuda")]
#[allow(unsafe_code)]
pub mod owned_nvdec_hevc;
#[cfg(feature = "native-cuda")]
#[allow(unsafe_code)]
pub mod owned_nvdec_hevc_decoder;
#[cfg(feature = "native-cuda")]
pub mod owned_nvdec_hevc_mp4;
#[cfg(feature = "native-cuda")]
pub mod owned_nvdec_source;
#[cfg(feature = "native-cuda")]
#[allow(unsafe_code)]
pub mod owned_nvdec_avc_decoder;
#[cfg(feature = "native-cuda")]
pub mod owned_nvdec_mp4;
#[cfg(feature = "native-cuda")]
#[allow(unsafe_code)]
pub mod owned_nvdec_movie;
#[cfg(feature = "native-cuda")]
#[allow(unsafe_code)]
pub mod owned_nvenc_movie;
pub mod owned_capabilities;
pub mod owned_expression;
pub use owned_capabilities::capabilities;
#[cfg(feature = "http-input")]
pub mod owned_http;
pub use input_policy::with_standalone_inputs;
pub use fvid_media_info::*;
pub use fvid_control::{CancelFlag, CopyOptions, ProgressEvent, ProgressHook};

mod owned_publish;
pub mod owned_wav;
pub mod owned_y4m;
pub mod owned_hls;
pub mod owned_colorize;
pub mod owned_colorhold;
pub mod owned_colorcontrast;
pub mod owned_vibrance;
pub mod owned_colorlevels;
mod owned_color_preserve;
pub mod owned_colorchannelmixer;
pub mod owned_exposure;
pub mod owned_colorbalance;
pub mod owned_curves;
pub mod owned_vignette;
pub mod owned_smartblur;
pub mod owned_sab;
pub mod owned_bitplanenoise;
pub mod owned_deband;
pub mod owned_perspective;
pub mod owned_gradfun;
pub mod owned_lenscorrection;
pub mod owned_draw;
pub mod owned_removegrain;
pub mod owned_yaepblur;
pub mod owned_rgba;
mod owned_color_names;
pub mod owned_colorcorrect;
pub mod owned_cas;
pub mod owned_grayworld;
pub mod owned_timeline;
pub mod owned_yuv_rgb;
pub mod owned_monochrome;
pub mod owned_lutyuv;
pub mod owned_y4m_probe;
pub mod owned_y4m_decode;
pub use owned_video_decode::{decode_video, decode_video_transformed};
pub mod owned_aac;
pub mod owned_avc;

pub mod owned_shuffleplanes;

pub mod owned_k_weight;
pub mod owned_loudness;
pub mod owned_normalize;
pub mod owned_loudnorm;
mod owned_dynamic_loudnorm;
pub use owned_loudnorm::{apply_loudnorm, apply_loudnorm_dual, plan_loudnorm};

pub mod owned_pcm_gain;

pub mod owned_resample;

pub mod owned_pcm_layout;

pub mod owned_wav_file;

pub mod owned_resample_f64;

pub mod owned_pcm_gain_f64;

pub mod owned_pcm_integer;

pub mod owned_pcm_format;

pub mod owned_time;

pub mod owned_wave_inspect;
pub mod owned_probe;
pub use owned_probe::{probe, probe_as};

pub mod owned_pcm_channels;
pub mod owned_stereo_router;

pub mod owned_audio_mix;
pub use owned_audio_mix::{
    merge_audio, merge_audio_with_controls, mix_audio, mix_audio_with_controls, plan_merge_audio,
    plan_merge_audio_with_controls, plan_mix_audio, plan_mix_audio_with_controls,
};

pub mod owned_audio_export;
mod owned_audio_source;
pub mod owned_audio_control;
pub mod owned_audio_plan;
pub use owned_audio_plan::plan_decode_audio;
mod owned_adts_export;
mod owned_aac_export_routing;
pub use owned_audio_export::{
    decode_audio, decode_audio_interval, decode_audio_transformed,
    decode_audio_transformed_to_wave_bytes,
};

pub mod owned_wave_metadata;

#[allow(unsafe_code)]
pub mod owned_budget;
pub use owned_budget::{parse_max_memory_mib, parse_max_rss_mib};

pub mod owned_wave_remux;
pub use owned_wave_remux::{trim, trim_pcm};
pub use owned_concat::concat;
pub use owned_remux::remux;

pub mod owned_wave_plan;
pub use owned_wave_plan::{plan_trim, plan_trim_pcm};
pub use owned_concat::plan_concat;
pub use owned_remux_plan::plan_remux;

pub mod owned_true_peak;

pub mod owned_wave_loudness;
pub mod owned_adts_loudness;
pub mod owned_adts_loudnorm;
pub use owned_wave_loudness::{measure_loudness, plan_loudness};

pub mod owned_negate;
pub mod owned_hue;
pub mod owned_eq;
pub mod owned_unsharp;

pub mod owned_frame;
pub mod owned_frame_layout;
pub mod owned_pixel_format;
pub mod owned_avgblur;
pub mod owned_gblur;
pub mod owned_bilateral;
pub mod owned_rotate;
mod owned_rgb_transform;
pub mod owned_boxblur;

pub mod owned_pixelize;
pub mod owned_chromashift;

pub mod owned_gradient;

pub mod owned_morphology;

pub mod owned_overlay;
pub mod owned_xfade;
pub use owned_xfade::{plan_xfade, xfade_video};
mod owned_y4m_overlay;

pub mod owned_ffv1_encoder;

pub mod owned_matroska;

pub mod owned_lossless;
pub use owned_lossless::{
    crop_lossless, overlay_video, plan_overlay, plan_transcode_lossless, transcode, transcode_lossless,
};

pub mod owned_file_tags;

pub mod owned_ffv1_decoder;
pub mod owned_display_geometry;

pub mod owned_ebml;

pub mod owned_webm;
pub mod owned_matroska_grid_clock;
pub mod owned_matroska_sample_clock;
pub mod owned_matroska_time;
pub mod owned_matroska_zlib;

pub mod owned_webm_probe;

pub mod owned_codec_config;
pub mod owned_codec_metadata;

pub mod owned_hevc_nal;

pub mod owned_ogg;
pub mod owned_ogg_opus;
mod owned_ogg_opus_export;
pub mod owned_opus_packet;
pub mod owned_opus;
pub mod owned_matroska_opus;
mod owned_matroska_opus_export;

pub mod owned_matroska_copy;

pub mod owned_matroska_remux;
pub mod owned_remux;

pub mod owned_remux_plan;

pub mod owned_adts_remux;

pub mod owned_concat;

pub mod owned_subtitle;
pub fn convert_subtitles(
    source: &std::path::Path,
    destination: &std::path::Path,
    options: &fvid_media_info::SubtitleConvertOptions,
) -> std::result::Result<fvid_media_info::NativeSubtitleStats, String> {
    convert_subtitles_with_controls(source, destination, options, &Default::default())
}

pub fn convert_subtitles_with_controls(
    source: &std::path::Path,
    destination: &std::path::Path,
    options: &fvid_media_info::SubtitleConvertOptions,
    controls: &CopyOptions,
) -> std::result::Result<fvid_media_info::NativeSubtitleStats, String> {
    match options.codec {
        fvid_media_info::SubtitleCodec::Ass => {
            owned_subtitle::try_convert_with_controls(source, destination, options, controls)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| "subtitle source is not supported by owned conversion".into())
        }
    }
}

pub fn plan_convert_subtitles(
    source: &std::path::Path,
    options: &fvid_media_info::SubtitleConvertOptions,
) -> std::result::Result<fvid_media_info::MediaPlan, String> {
    plan_convert_subtitles_with_controls(source, options, &Default::default())
}

pub fn plan_convert_subtitles_with_controls(
    source: &std::path::Path,
    options: &fvid_media_info::SubtitleConvertOptions,
    controls: &CopyOptions,
) -> std::result::Result<fvid_media_info::MediaPlan, String> {
    match options.codec {
        fvid_media_info::SubtitleCodec::Ass => {
            owned_subtitle::try_plan_with_controls(source, None, options, controls)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| "subtitle source is not supported by owned conversion".into())
        }
    }
}

pub mod owned_alac;

pub mod owned_matroska_alac;
pub mod owned_matroska_flac;
mod owned_flac_decoder;
pub mod owned_flac;
pub mod owned_flac_layout;
pub mod owned_raw_flac;
pub mod owned_flac_probe;
mod owned_matroska_flac_export;
pub mod owned_matroska_mp3;
pub mod owned_matroska_mpeg;
pub mod owned_mpeg_audio;
pub mod owned_raw_mp3;
pub mod owned_raw_mpeg;
pub mod owned_mpeg_probe;
mod owned_matroska_mp3_export;

mod owned_matroska_alac_export;

pub mod owned_matroska_audio;
pub mod owned_matroska_aac;
mod owned_matroska_aac_export;

pub mod owned_pcm_decoder;
pub mod owned_matroska_pcm;

mod owned_matroska_pcm_export;

pub mod owned_mp4;
pub mod owned_mp4_od;
pub mod owned_mp4_ep1;

pub mod owned_mp4_matroska;
pub mod owned_mp4_remux;

pub mod owned_mp4_audio_schedule;
pub mod owned_mp4_edit_clock;
pub mod owned_mp4_clock_runs;
pub mod owned_mp4_audio;
pub mod owned_mp4_audio_normalization;

mod owned_mp4_audio_export;

pub mod owned_container_loudness;

pub mod owned_container_loudnorm;

pub mod owned_mp4_probe;

#[allow(unsafe_code)]
mod owned_backend_error;

pub mod owned_framestep;

mod owned_shuffleframes;

mod owned_reverse;

mod owned_video_decode;

mod owned_ffv1_export;

pub mod owned_ima4;
pub mod owned_mace;

pub mod owned_ima_wav;

pub mod owned_ms_adpcm;

pub mod owned_subtitle_cues;
pub mod owned_spherical;
pub mod owned_play_controls;
pub use owned_play_controls as play_math;

pub mod owned_text_raster;

pub mod owned_subtitle_burn;
pub use owned_subtitle_burn::{burn_subtitles, plan_burn_subtitles};

pub mod owned_fade;

pub mod owned_lagfun;

pub mod owned_tmix;
pub mod owned_hqdn3d;
mod owned_pixel_context;

mod owned_compressed_video;
mod owned_mp4_video_decode;
mod owned_mp4_video_bridge;
mod owned_mp4_multitrack_export;
mod owned_webm_multitrack_export;
mod owned_video_temporary;
pub mod owned_video_timeline;
mod owned_webm_codec;

/// Shared owned AVC/HEVC/VP9/AV1 packet decoders; container workflow admission is separate.
pub use fvid_codecs::codec as owned_codecs;

pub mod owned_ogg_vorbis;

mod owned_ogg_vorbis_export;

pub mod owned_ogg_audio_catalog;

mod owned_ogg_audio_export;

mod owned_audio_clock;
pub mod owned_ogg_audio_program;
mod owned_ogg_joint_export;

mod owned_g711_wave_export;

pub mod owned_mp4_audio_packet_frames;

/// Owned MPEG-4 Systems Sync Layer syntax.
pub mod owned_sl;
