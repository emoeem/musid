//! Audio work outside the playback engine: decoding jobs, analysis, effects, and Rufin's own
//! transcoder (`transcode`), which encodes on this device to Opus, Vorbis, AAC, FLAC or MP3.
//! Downloads, the stream cache, the cast relay and Rufin Connect transcode through it; a server
//! that transcodes for itself is asked to in `sources`, and stream outputs encode in
//! `playback-gstreamer`.

use gst::prelude::*;
use gstreamer as gst;
use std::sync::OnceLock;

mod analysis;
pub use analysis::{
    ANALYSIS_PASS, AnalyzedLoudness, AudioAnalysis, AudioFingerprint, Cues, FINGERPRINT_VERSION,
    GatingBlocks, Measure, WAVEFORM_POINTS, analyze_audio, integrated_loudness,
};
mod decode;
pub use decode::{ContentFailure, DecodeError, content_failure};
mod dop;
pub use dop::{DSD_SILENCE, DopPacker};
pub mod effects;
mod iec61937;
pub use iec61937::{
    IEC61937_CODEC, IEC61937_CORE, Iec61937Framer, iec61937_caps, iec61937_input, pause_bursts,
};
mod media_input;
mod payload_hash;
mod speed;
pub use media_input::{ResolvedStream, SourceSetup, StreamWindow, TimeSeek};
pub use payload_hash::payload_hash;
pub use speed::PlainSpeed;
#[cfg(target_os = "macos")]
mod tls;
mod transcode;
mod video_frames;
mod video_track;
mod visualizer;

pub use transcode::{TranscodeOptions, TranscodedAudioReader, VisualizerFrame, transcode_audio};
pub use video_frames::{video_cover, video_frames};
pub use video_track::holds_video_track;

pub use visualizer::{
    VISUALIZER_BAND_COUNT, VisualizerFft, copy_audio_samples, copy_visualizer_samples,
    visualizer_frequency, visualizer_position,
};

/// The GStreamer in use, as it names itself: `GStreamer 1.28.6`.
pub fn gstreamer_version() -> String {
    gst::version_string().to_string()
}

/// Initialize GStreamer once before playback or waveform work starts.
pub fn ensure_gstreamer_initialized() -> Result<(), String> {
    static INITIALIZED: OnceLock<Result<(), String>> = OnceLock::new();
    INITIALIZED
        .get_or_init(|| {
            gst::init().map_err(|error| error.to_string())?;
            #[cfg(target_os = "macos")]
            if let Err(error) = tls::configure_native_trust() {
                tracing::warn!(%error, "Could not load native certificates for media HTTPS");
            }
            Ok(())
        })
        .clone()
}

pub fn configure_stream_sources(element: &gst::Element, stream: &ResolvedStream) {
    let setup = stream.source_setup();
    configure_sources(element, move || setup.clone());
}

pub fn configure_sources(
    element: &gst::Element,
    setup: impl Fn() -> SourceSetup + Send + Sync + 'static,
) {
    element.connect("source-setup", false, move |values| {
        let source = values[1].get::<gst::Element>().expect("decoder source");
        let setup = setup();
        if source.find_property("ssl-strict").is_some() {
            source.set_property("ssl-strict", !setup.trust_invalid_certificate);
        }
        if let Some(proxy) = &setup.proxy
            && source.find_property("proxy").is_some()
        {
            source.set_property("proxy", proxy);
        }
        if source
            .factory()
            .is_some_and(|factory| factory.name() == "souphttpsrc")
        {
            let mut headers = gst::Structure::new_empty("extra-headers");
            let mut user_agent = None;
            for (name, value) in &setup.headers {
                if name.eq_ignore_ascii_case("User-Agent") {
                    user_agent = Some(value.as_str());
                } else {
                    headers.set(name.as_str(), value.as_str());
                }
            }
            // Soup appends extra headers to its built-in User-Agent, rather than replacing it.
            if let Some(user_agent) = user_agent {
                source.set_property("user-agent", user_agent);
            } else if let Some(property) = source.find_property("user-agent") {
                source.set_property_from_value("user-agent", property.default_value());
            }
            // A source set up again must not keep headers from a previous stream.
            source.set_property("extra-headers", headers);
            // Soup doubles fast reads. Parsers can copy the whole read to join
            // a split frame, so keep transfer blocks small independently of buffering.
            source
                .static_pad("src")
                .expect("HTTP source output")
                .add_probe(gst::PadProbeType::BUFFER, |pad, _| {
                    let source = pad.parent_element().expect("HTTP source");
                    if source.property::<u32>("blocksize") > 64 * 1024 {
                        source.set_property("blocksize", 64_u32 * 1024);
                    }
                    gst::PadProbeReturn::Ok
                });
        }
        None
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn http_source_uses_the_prepared_certificate_policy_proxy_and_headers() {
        ensure_gstreamer_initialized().expect("initialize GStreamer");
        let playbin = gst::ElementFactory::make("playbin")
            .build()
            .expect("GStreamer playbin");
        let source = gst::ElementFactory::make("souphttpsrc")
            .build()
            .expect("GStreamer HTTP source");
        let default_user_agent = source.property::<String>("user-agent");
        let setup = Arc::new(parking_lot::Mutex::new(SourceSetup::default()));
        let current = Arc::clone(&setup);
        configure_sources(&playbin, move || current.lock().clone());

        playbin.emit_by_name::<()>("source-setup", &[&source]);
        assert!(source.property::<bool>("ssl-strict"));

        *setup.lock() = SourceSetup {
            trust_invalid_certificate: true,
            proxy: Some("http://127.0.0.1:9".into()),
            headers: vec![
                ("X-Probe".into(), "next".into()),
                ("user-agent".into(), "musid-next/1.0".into()),
            ],
        };
        playbin.emit_by_name::<()>("source-setup", &[&source]);
        assert!(!source.property::<bool>("ssl-strict"));
        assert_eq!(
            source.property::<Option<String>>("proxy").as_deref(),
            Some("http://127.0.0.1:9/")
        );
        let headers = source
            .property::<Option<gst::Structure>>("extra-headers")
            .expect("extra-headers populated");
        assert_eq!(headers.get::<&str>("X-Probe").ok(), Some("next"));
        assert_eq!(source.property::<String>("user-agent"), "musid-next/1.0");

        setup.lock().headers.clear();
        playbin.emit_by_name::<()>("source-setup", &[&source]);
        let headers = source
            .property::<Option<gst::Structure>>("extra-headers")
            .expect("extra-headers reset");
        assert!(headers.get::<&str>("X-Probe").is_err());
        assert_eq!(source.property::<String>("user-agent"), default_user_agent);
    }

    #[test]
    fn http_source_receives_stream_extra_headers() {
        ensure_gstreamer_initialized().expect("initialize GStreamer");
        let playbin = gst::ElementFactory::make("playbin")
            .build()
            .expect("GStreamer playbin");
        let source = gst::ElementFactory::make("souphttpsrc")
            .build()
            .expect("GStreamer HTTP source");
        let stream =
            ResolvedStream::new("https://stream.example.test/song.flac").with_headers(vec![
                ("Referer".to_owned(), "https://music.163.com/".to_owned()),
                ("User-Agent".to_owned(), "musid-probe/1.0".to_owned()),
            ]);
        configure_stream_sources(&playbin, &stream);
        playbin.emit_by_name::<()>("source-setup", &[&source]);
        let headers = source
            .property::<Option<gst::Structure>>("extra-headers")
            .expect("extra-headers populated");
        assert_eq!(
            headers.get::<&str>("Referer").ok(),
            Some("https://music.163.com/")
        );
        assert!(headers.get::<&str>("User-Agent").is_err());
        assert_eq!(source.property::<String>("user-agent"), "musid-probe/1.0");
    }
}

#[cfg(feature = "bindings")]
uniffi::setup_scaffolding!();
