//! Automatic video selection for supported native or external YouTube metadata.
use super::{Extracted, Stream, codec_prefix, codecs_copy_to, copy_error};
use streamforge_core::{
    Error, Result,
    model::{Format, JobRequest, Output, Protocol, QualitySelection, QualitySelectionReason},
};

const MIN_MUX_RESERVE: u128 = 256 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Confidence {
    Unknown,
    Estimated,
    Exact,
}

#[derive(Clone, Copy)]
struct Choice<'a> {
    video: &'a Stream,
    audio: Option<&'a Stream>,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Preference {
    known: bool,
    uncertain_single: bool,
    resolution: u32,
    fps: u32,
    h264_aac: bool,
    non_drc: bool,
    video_bitrate: u64,
    audio_bitrate: u64,
    confidence: Confidence,
    single: bool,
}

impl<'a> Choice<'a> {
    fn fit(self, request: &JobRequest, duration: Option<u64>, cap: u64) -> Option<Confidence> {
        let mut bytes = 0u128;
        let mut confidence = Confidence::Exact;
        for stream in std::iter::once(self.video).chain(self.audio) {
            if !stream.format.available {
                // A file-size-limited offer can explain a selection error, not be selected.
                return None;
            }
            let (estimate, accuracy) = estimate(&stream.format, duration);
            bytes = bytes.checked_add(estimate)?;
            confidence = confidence.min(accuracy);
        }
        // Original single-file jobs don't remux. Separate tracks and explicit output
        // do, so leave a conservative reserve (at least 256 KiB and at least 2%).
        // The actual transfer and final artifact limits still apply.
        if self.audio.is_some() || self.video.format.protocol != Protocol::Http || request.output != Output::Original {
            bytes = bytes.checked_add(MIN_MUX_RESERVE.max(bytes.div_ceil(50)))?;
        }
        (bytes <= u128::from(cap)).then_some(confidence)
    }

    fn rank(self, confidence: Confidence) -> Preference {
        let video = &self.video.format;
        let audio = self.audio.map_or(video, |stream| &stream.format);
        let h264_aac = video
            .codecs
            .iter()
            .any(|codec| matches!(codec_prefix(codec), "avc1" | "avc3" | "h264"))
            && audio
                .codecs
                .iter()
                .any(|codec| matches!(codec_prefix(codec), "mp4a" | "aac"));
        let non_drc = !audio.id.split('-').any(|part| part == "drc");
        let resolution = video.video_resolution().unwrap_or_default();
        let fps = video.fps.unwrap_or_default();
        let video_bitrate = video.bitrate.unwrap_or_default();
        let audio_bitrate = self.audio.and_then(|s| s.format.bitrate).unwrap_or_default();
        let single = self.audio.is_none();

        // When nothing has a defensible estimate, make at most one bounded
        // attempt at a conservative candidate, preferring fewer input files and
        // lower resolution/bitrate. No unknown-size offer beats a known fit.
        let unknown = confidence == Confidence::Unknown;
        Preference {
            known: !unknown,
            uncertain_single: unknown && single,
            resolution: if unknown { u32::MAX - resolution } else { resolution },
            fps: if unknown { u32::MAX - fps } else { fps },
            h264_aac,
            non_drc,
            video_bitrate: if unknown { u64::MAX - video_bitrate } else { video_bitrate },
            audio_bitrate: if unknown { u64::MAX - audio_bitrate } else { audio_bitrate },
            confidence,
            single,
        }
    }

    fn ids(self) -> (&'a str, Option<&'a str>) {
        (&self.video.format.id, self.audio.map(|s| s.format.id.as_str()))
    }
}

fn estimate(format: &Format, duration: Option<u64>) -> (u128, Confidence) {
    // Exact HTTP lengths are bindings, not estimates. Never put the calculated
    // budget back into Format.bytes or the pinned representation.
    let advertised = format.bytes.map(u128::from).unwrap_or_default();
    if format.protocol == Protocol::Http && advertised > 0 {
        return (advertised, Confidence::Exact);
    }
    let from_bitrate = format
        .bitrate
        .zip(duration)
        .filter(|(bitrate, seconds)| *bitrate > 0 && *seconds > 0)
        .map_or(0, |(bitrate, seconds)| {
            // Metadata duration is rounded, so add a second before budgeting.
            (u128::from(bitrate) * (u128::from(seconds) + 1)).div_ceil(8)
        });
    let base = advertised.max(from_bitrate);
    if base == 0 {
        (0, Confidence::Unknown)
    } else {
        // Bitrate and manifest lengths are advisory; leave a 25% margin.
        (base + base.div_ceil(4), Confidence::Estimated)
    }
}

pub(super) fn select<'a>(
    extracted: &'a Extracted,
    request: &JobRequest,
    require_url: bool,
    cap: u64,
) -> Result<(Vec<Stream>, Option<QualitySelection>)> {
    if let Some(error) = extracted.global_protection_error() {
        return Err(error);
    }

    let listed = |stream: &Stream| {
        (!require_url || stream.url.is_some())
            && (stream.format.available
                || stream.format.unavailable_reason.as_deref() == Some("file_size_limit"))
    };
    let compatible = |stream: &Stream| {
        request.transcode || codecs_copy_to(&stream.format, request.output, false)
    };
    let candidates = || {
        extracted
            .streams
            .iter()
            .filter(|stream| listed(stream) && compatible(stream))
    };
    let audio_tracks = || {
        candidates().filter(|s| {
            let f = &s.format;
            f.protocol == Protocol::Http && f.has_audio == Some(true) && f.has_video == Some(false)
        })
    };
    // Never silently strip sound when the source reports an audio rendition,
    // even if that rendition is unavailable or cannot fit this request.
    let promised_audio = extracted
        .streams
        .iter()
        .any(|stream| stream.format.has_audio == Some(true));
    let mut best: Option<(Choice<'a>, Confidence)> = None;
    let mut over_limit = false;
    let mut highest = 0;
    let mut highest_has_unknown = false;
    let mut consider = |best: &mut Option<(Choice<'a>, Confidence)>, choice: Choice<'a>| {
        let fit = choice.fit(request, extracted.info.duration_seconds, cap);
        let resolution = choice.video.format.video_resolution().unwrap_or_default();
        if resolution > highest {
            highest = resolution;
            highest_has_unknown = false;
        }
        if resolution == highest && fit == Some(Confidence::Unknown) {
            highest_has_unknown = true;
        }
        let Some(fit) = fit else {
            over_limit = true;
            return;
        };
        if best.is_none_or(|(current, current_fit)| {
            choice
                .rank(fit)
                .cmp(&current.rank(current_fit))
                .then_with(|| current.ids().cmp(&choice.ids()))
                .is_gt()
        }) {
            *best = Some((choice, fit));
        }
    };
    for video in candidates().filter(|s| s.format.has_video == Some(true)) {
        let f = &video.format;
        if f.has_audio == Some(true) {
            consider(&mut best, Choice { video, audio: None });
        } else if f.has_audio == Some(false) && f.protocol == Protocol::Http {
            for audio in audio_tracks().filter(|audio| audio.format.id != f.id) {
                consider(&mut best, Choice { video, audio: Some(audio) });
            }
        }
    }
    if best.is_none() && require_url {
        // Native extraction exposes master manifest entries with undisclosed
        // roles. Let the existing manifest parser resolve them as single
        // selections, without pairing one with another representation.
        for video in candidates().filter(|s| {
            let f = &s.format;
            f.protocol != Protocol::Http && f.has_video.is_none() && f.has_audio.is_none()
        }) {
            consider(&mut best, Choice { video, audio: None });
        }
    }
    if best.is_none() && !promised_audio {
        for video in candidates().filter(|s| s.format.has_video == Some(true)) {
            consider(&mut best, Choice { video, audio: None });
        }
    }
    if let Some((choice, _)) = best {
        let resolution = choice.video.format.video_resolution().unwrap_or_default();
        // Compare only supported complete candidates. A raw, unpairable manifest
        // or a codec excluded by the request must not be blamed on file size.
        let quality = (resolution > 0 && highest > resolution).then_some(QualitySelection {
            selected_resolution: resolution,
            highest_compatible_resolution: highest,
            max_output_bytes: cap,
            reason: if highest_has_unknown {
                QualitySelectionReason::UnknownSize
            } else {
                QualitySelectionReason::SizeLimit
            },
        });
        let streams = std::iter::once(choice.video)
            .chain(choice.audio)
            .cloned()
            .collect();
        return Ok((streams, quality));
    }
    if over_limit {
        return Err(Error::limit(
            "No compatible YouTube video and audio fit the configured size limit",
        ));
    }
    if extracted
        .streams
        .iter()
        .any(|stream| listed(stream) && stream.format.available && !compatible(stream))
    {
        return Err(copy_error());
    }
    Err(extracted.no_playable_youtube_error())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::select_external_youtube;
    use serde_json::json;
    use streamforge_core::{Code, model::MediaInfo};

    const CAP: u64 = 49_000_000;

    fn request() -> JobRequest {
        serde_json::from_value(json!({
            "url": "https://youtu.be/Fixture1234", "output": "mp4"
        }))
        .unwrap()
    }

    fn metadata(formats: Vec<Format>) -> MediaInfo {
        MediaInfo {
            platform: "youtube".into(),
            id: Some("Fixture1234".into()),
            title: "Synthetic fixture".into(),
            author: None,
            description: None,
            duration_seconds: Some(60),
            formats,
            unavailable_reason: None,
            captions: vec![],
            thumbnails: vec![],
        }
    }

    fn video(id: &str, width: u32, height: u32, audio: bool, bytes: Option<u64>) -> Format {
        let mut f = Format::new(id, Protocol::Http);
        f.width = Some(width);
        f.height = Some(height);
        f.fps = Some(30);
        f.has_video = Some(true);
        f.has_audio = Some(audio);
        f.codecs.push("avc1".into());
        if audio {
            f.codecs.push("mp4a".into());
        }
        f.bytes = bytes;
        f
    }

    fn audio(id: &str, bytes: Option<u64>) -> Format {
        let mut f = Format::new(id, Protocol::Http);
        f.has_video = Some(false);
        f.has_audio = Some(true);
        f.codecs = vec!["mp4a".into()];
        f.bytes = bytes;
        f
    }

    fn pick(info: &MediaInfo) -> Vec<String> {
        select_external_youtube(info, &request(), &[], CAP)
            .unwrap()
            .0
            .into_iter()
            .map(|s| s.id)
            .collect()
    }

    #[test]
    fn portrait_http_pair_beats_progressive_and_does_not_mix_manifest_tracks() {
        let mut manifest = video("ext-hls-video", 1440, 2560, false, Some(11_000_000));
        manifest.protocol = Protocol::Hls;
        let info = metadata(vec![
            manifest,
            video("ext-18", 360, 640, true, Some(7_000_000)),
            video("ext-137", 1080, 1920, false, Some(21_473_106)),
            audio("ext-140", Some(964_657)),
        ]);
        assert_eq!(pick(&info), ["ext-137", "ext-140"]);
        let (selected, quality) = select_external_youtube(&info, &request(), &[], CAP).unwrap();
        assert!(quality.is_none());
        assert_eq!(selected[0].video_resolution(), Some(1080));
        assert_eq!((selected[0].width, selected[0].height), (Some(1080), Some(1920)));
    }

    #[test]
    fn manifests_are_only_playable_singly_not_as_split_tracks() {
        let mut manifest = video("ext-hls-video", 1080, 1920, false, Some(7_000_000));
        manifest.protocol = Protocol::Hls;
        let mut manifest_audio = audio("ext-hls-audio", Some(1_000_000));
        manifest_audio.protocol = Protocol::Hls;
        let http = video("ext-http", 480, 854, false, Some(4_000_000));
        let info = metadata(vec![manifest.clone(), http.clone(), manifest_audio, audio("ext-140", Some(900_000))]);
        assert_eq!(pick(&info), ["ext-http", "ext-140"]);

        let mut info = metadata(vec![manifest.clone(), audio("ext-140", Some(900_000))]);
        assert_eq!(select_external_youtube(&info, &request(), &[], CAP).unwrap_err().code, Code::Unsupported);
        let mut explicit = request();
        explicit.format_ids = vec!["ext-hls-video".into(), "ext-140".into()];
        assert_eq!(select_external_youtube(&info, &explicit, &[], CAP).unwrap_err().code, Code::InvalidInput);

        manifest.has_audio = Some(true);
        manifest.codecs.push("mp4a".into());
        info.formats.push(manifest);
        info.formats.remove(0);
        assert_eq!(pick(&info), ["ext-hls-video"]);
    }

    #[test]
    fn aggregate_limit_includes_mux_margin_and_demotes_oversized_quality() {
        let mut info = metadata(vec![
            video("ext-1080", 1920, 1080, false, Some(47_000_000)),
            video("ext-720", 1280, 720, false, Some(34_000_000)),
            video("ext-360", 640, 360, true, Some(7_000_000)),
            audio("ext-audio", Some(2_000_000)),
        ]);
        assert_eq!(pick(&info), ["ext-720", "ext-audio"]);
        let (_, quality) = select_external_youtube(&info, &request(), &[], CAP).unwrap();
        let quality = quality.unwrap();
        assert_eq!(quality.reason, QualitySelectionReason::SizeLimit);
        assert_eq!(quality.selected_resolution, 720);
        assert_eq!(quality.highest_compatible_resolution, 1080);
        assert_eq!(quality.max_output_bytes, CAP);
        info.formats.drain(1..3);
        assert_eq!(select_external_youtube(&info, &request(), &[], CAP).unwrap_err().code, Code::LimitExceeded);

        let info = metadata(vec![video("ext-single", 1920, 1080, true, Some(48_900_000))]);
        assert_eq!(select_external_youtube(&info, &request(), &[], CAP).unwrap_err().code, Code::LimitExceeded);
        let mut original = request();
        original.output = Output::Original;
        assert!(select_external_youtube(&info, &original, &[], CAP).is_ok());
    }

    #[test]
    fn highest_fitting_resolution_can_be_1440_or_2160_without_a_profile_cap() {
        let mut info = metadata(vec![
            video("ext-2160", 3840, 2160, false, Some(69_000_000)),
            video("ext-1440", 1440, 2560, false, Some(27_000_000)),
            video("ext-1080", 1920, 1080, false, Some(15_000_000)),
            audio("ext-audio", Some(2_000_000)),
        ]);
        assert_eq!(pick(&info), ["ext-1440", "ext-audio"]);
        let req = request();
        let (formats, reason) =
            select_external_youtube(&info, &req, &[], 1_073_741_824).unwrap();
        assert_eq!(formats[0].id, "ext-2160");
        assert!(reason.is_none());
        info.formats[0].bytes = Some(42_000_000);
        assert_eq!(pick(&info), ["ext-2160", "ext-audio"]);
    }

    #[test]
    fn bounded_estimates_beat_unknown_and_never_mutate_bindings() {
        let mut measured = video("ext-measured", 1280, 720, true, None);
        measured.bitrate = Some(2_500_000);
        let unknown = video("ext-unknown", 1920, 1080, true, None);
        let mut info = metadata(vec![unknown, measured]);
        let (mut formats, quality) = select_external_youtube(&info, &request(), &[], CAP).unwrap();
        let selected = formats.remove(0);
        let quality = quality.unwrap();
        assert_eq!(quality.reason, QualitySelectionReason::UnknownSize);
        assert_eq!(quality.highest_compatible_resolution, 1080);
        assert_eq!(selected.id, "ext-measured");
        assert_eq!(selected.bytes, None);
        assert_eq!(estimate(&selected, Some(60)).0, 23_828_125);
        info.formats[1].bitrate = Some(u64::MAX);
        assert_eq!(pick(&info), ["ext-unknown"]);
        info.formats[1].bitrate = None;
        assert_eq!(pick(&info), ["ext-measured"]);
    }

    #[test]
    fn known_incompatible_complete_manifest_cannot_win_or_explain_a_downgrade() {
        let mut hls = video("ext-hls-4k", 3840, 2160, true, Some(12_000_000));
        hls.protocol = Protocol::Hls;
        hls.codecs = vec!["vp8".into(), "opus".into()];
        let mut dash = hls.clone();
        dash.id = "ext-dash-4k".into();
        dash.protocol = Protocol::Dash;
        let info = metadata(vec![
            hls,
            dash,
            video("ext-compatible", 1280, 720, true, Some(5_000_000)),
        ]);
        let (formats, reason) = select_external_youtube(&info, &request(), &[], CAP).unwrap();
        assert_eq!(formats[0].id, "ext-compatible");
        assert!(reason.is_none());
    }

    #[test]
    fn respects_mp4_and_pins_and_prefers_non_drc_aac_at_equal_resolution() {
        let mut incompatible = video("ext-vp8", 1920, 1080, true, Some(5_000_000));
        incompatible.codecs = vec!["vp8".into(), "opus".into()];
        let mut drc = audio("ext-140-drc", Some(900_000));
        drc.bitrate = Some(128_000);
        let mut normal = audio("ext-140", Some(900_000));
        normal.bitrate = Some(96_000);
        let mut info = metadata(vec![
            incompatible,
            video("ext-720", 1280, 720, false, Some(8_000_000)),
            drc,
            normal,
        ]);
        let req = request();
        let (pin, quality) = select_external_youtube(&info, &req, &[], CAP).unwrap();
        assert!(quality.is_none(), "incompatible higher resolution is not size-limited");
        assert_eq!(pick(&info), ["ext-720", "ext-140"]);
        info.formats.push(video("ext-18", 1920, 1080, true, Some(9_000_000)));
        assert_eq!(pick(&info), ["ext-18"]);
        let (retry, quality) = select_external_youtube(&info, &req, &pin, CAP).unwrap();
        assert!(quality.is_none(), "never recompute quality on retry");
        assert_eq!(retry[0].id, "ext-720");
        info.formats[1].height = Some(721);
        assert_eq!(select_external_youtube(&info, &req, &pin, CAP).unwrap_err().code, Code::ResourceChanged);
    }
}
