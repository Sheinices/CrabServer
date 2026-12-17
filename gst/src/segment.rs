use std::{
    io,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};

use anyhow::{Context, Result, ensure};
use gst::{ClockTime, prelude::*};

use crate::{
    installed,
    pipeline::{Pipeline, Source},
    protocol::{Audio, Container, MAX_SEGMENT, Segment, VideoMode},
};

pub struct Transcoder {
    pub input: String,
    pub output: String,
}

fn parallelism() -> usize {
    std::thread::available_parallelism().map_or(2, usize::from)
}

fn decoder(job: &Segment) -> String {
    let apple = job.hardware_decoding && installed("vtdec");
    let cores = parallelism();
    // Frame threading retains an extra raw picture for every decoder thread.
    // Avoid multiplying the cost of 10-bit UHD reference pictures.
    let small = (1..=1920 * 1080).contains(&job.source_pixels);
    let threads = if small && job.video_mode == VideoMode::X264 {
        cores.clamp(1, 3)
    } else {
        cores.clamp(1, 2)
    };
    match job.video_codec.as_str() {
        "hevc" if apple && job.tone_map.is_some() => {
            "h265parse name=vt_input ! vtdec ! video/x-raw,format=P010_10LE".into()
        }
        "hevc" if apple => "h265parse name=vt_input ! vtdec".into(),
        "h264" if apple => "h264parse name=vt_input ! vtdec".into(),
        "h264" if installed("avdec_h264") => {
            format!("h264parse ! avdec_h264 max-threads={threads}")
        }
        "hevc" if installed("avdec_h265") => {
            format!("h265parse ! avdec_h265 max-threads={threads}")
        }
        "vp9" if installed("vp9dec") => "vp9dec threads=2".into(),
        "vp8" if installed("vp8dec") => "vp8dec threads=2".into(),
        "mpeg4" if installed("avdec_mpeg4") => "avdec_mpeg4 max-threads=2".into(),
        "mpeg2video" if installed("avdec_mpeg2video") => "avdec_mpeg2video max-threads=2".into(),
        _ => "decodebin".into(),
    }
}

pub fn transcode(job: &Segment) -> Result<Transcoder> {
    let bitrate = job.video_bitrate;
    let (width, height) = (job.width, job.height);
    ensure!(
        (2..=3840).contains(&width) && (2..=2160).contains(&height),
        "invalid dimensions"
    );
    ensure!((100..=30000).contains(&bitrate), "invalid video bitrate");
    let (format, encoder) = match job.video_mode {
        VideoMode::X264 => {
            let preset = if job.ultrafast {
                "ultrafast"
            } else {
                "veryfast"
            };
            let threads = parallelism().saturating_sub(2).clamp(1, 7);
            let encoder = format!(
                "x264enc tune=zerolatency bframes=0 speed-preset={preset} \
                 bitrate={bitrate} threads={threads} key-int-max=250"
            );
            ("I420", encoder)
        }
        VideoMode::VideoToolbox => {
            let format = if job.hardware_decoding || job.tone_map.is_some() {
                "NV12"
            } else {
                "I420"
            };
            (format, crate::hardware::encoder(job.video_mode, bitrate)?)
        }
        mode => ("NV12", crate::hardware::encoder(mode, bitrate)?),
    };
    let decode = decoder(job);
    let scale_threads = parallelism().saturating_sub(2).clamp(1, 6);
    // Scale on the decoder's output thread. A queue here keeps additional
    // full-resolution pictures alive (about 24 MiB each for UHD Main 10).
    let filter = if job.tone_map.is_some() {
        // The first converter handles the input YUV matrix. Leave the
        // transfer function and primaries to our RGB filter. The second
        // converter creates a limited-range BT.709 signal for the encoder.
        format!(
            "videoscale n-threads={scale_threads} ! video/x-raw,width={width},height={height} ! \
             videoconvert n-threads=3 gamma-mode=none primaries-mode=none dither=none ! \
             video/x-raw,format=RGB10A2_LE,colorimetry=(string)1:1:5:1 ! \
             queue max-size-buffers=1 ! identity name=tone ! \
             videoconvert n-threads=2 ! video/x-raw,colorimetry=bt709 ! identity"
        )
    } else if installed("videoconvertscale") {
        format!("videoconvertscale n-threads={scale_threads}")
    } else {
        format!("videoscale n-threads={scale_threads} ! videoconvert n-threads=2")
    };
    Ok(Transcoder {
        input: format!(
            "{decode} ! identity name=decoded ! {filter} ! \
             video/x-raw,format={format},width={width},height={height}"
        ),
        output: format!(
            "{encoder} ! h264parse name=encoded ! video/x-h264,stream-format=avc,alignment=au"
        ),
    })
}

pub fn video(job: &Segment, container: Container) -> Result<String> {
    Ok(match job.video_mode {
        VideoMode::CopyH264 => "h264parse name=access config-interval=0 ! h264timestamper ! \
             video/x-h264,stream-format=avc,alignment=au"
            .into(),
        // matroskademux already supplies length-prefixed HEVC access units
        // and hvcC. Parsing them again after a seek can reinsert parameter
        // sets inside an SEI message, corrupting the first picture.
        VideoMode::CopyH265 if matches!(container, Container::Matroska) => {
            "identity name=access ! h265timestamper ! video/x-h265,stream-format=hvc1,alignment=au"
                .into()
        }
        VideoMode::CopyH265 => "h265parse name=access config-interval=0 ! h265timestamper ! \
             video/x-h265,stream-format=hvc1,alignment=au"
            .into(),
        VideoMode::CopyAv1 => {
            "av1parse name=access ! video/x-av1,stream-format=obu-stream,alignment=tu".into()
        }
        VideoMode::CopyVp9 => "vp9parse name=access ! video/x-vp9,alignment=frame".into(),
        _ => {
            let codec = transcode(job)?;
            let split = if job.video_mode == VideoMode::X264 && job.tone_map.is_none() {
                "queue max-size-buffers=1 ! "
            } else {
                ""
            };
            format!("{} ! {split}{}", codec.input, codec.output)
        }
    })
}

pub fn audio(track: &Audio) -> Result<String> {
    let channels = track.channels;
    let rate = track.rate;
    let bitrate = track.bitrate;
    ensure!((1..=8).contains(&channels), "unsupported channel count");
    ensure!(
        crate::protocol::AAC_RATES.contains(&rate),
        "unsupported sample rate"
    );
    ensure!(
        (32_000..=768_000).contains(&bitrate),
        "invalid audio bitrate"
    );
    if track.copy {
        return Ok("aacparse ! audio/mpeg,mpegversion=4,stream-format=raw".into());
    }
    let (format, encoder) = if installed("avenc_aac") {
        ("F32LE", "avenc_aac")
    } else {
        ensure!(channels <= 2, "multichannel output needs avenc_aac");
        ("S16LE", "voaacenc")
    };
    let mask = match channels {
        3 => ",channel-mask=(bitmask)0x7",
        4 => ",channel-mask=(bitmask)0x33",
        5 => ",channel-mask=(bitmask)0x37",
        6 => ",channel-mask=(bitmask)0x3f",
        7 => ",channel-mask=(bitmask)0xd0f",
        8 => ",channel-mask=(bitmask)0xc3f",
        _ => "",
    };
    Ok(format!(
        "decodebin ! audioconvert dithering=none noise-shaping=none ! audioresample ! \
         audio/x-raw,layout=interleaved,format={format},rate={rate},channels={channels}{mask} ! \
         {encoder} bitrate={bitrate} ! aacparse ! audio/mpeg,mpegversion=4,stream-format=raw"
    ))
}

// An open group of pictures can contain leading B frames after the random
// access picture in decode order. Their presentation times precede that
// picture. Keep those packets together and leave a little headroom for the
// parser. The server rebases each track after muxing.
pub fn random_access(pipeline: &Pipeline, start_ns: u64) -> Result<()> {
    let pad = pipeline
        .element("access")?
        .static_pad("sink")
        .context("missing parser pad")?;
    let ready = AtomicBool::new(false);
    let first = AtomicU64::new(start_ns);
    pad.add_probe(
        gst::PadProbeType::BUFFER | gst::PadProbeType::EVENT_DOWNSTREAM,
        move |_, info| {
            if let Some(event) = info.event_mut()
                && let gst::EventView::Segment(segment) = event.view()
                && let Some(timing) = segment.segment().downcast_ref::<ClockTime>()
                && let (Some(start), Some(time)) = (timing.start(), timing.time())
            {
                let target = start_ns
                    .saturating_add(start.nseconds())
                    .saturating_sub(time.nseconds());
                first.store(target, Ordering::Relaxed);
                ready.store(false, Ordering::Relaxed);
                let mut adjusted = timing.clone();
                let lead = start.min(time).min(ClockTime::SECOND);
                adjusted.set_start(start - lead);
                adjusted.set_time(time - lead);
                *event = gst::event::Segment::builder(&adjusted)
                    .seqnum(event.seqnum())
                    .build();
            }
            if let Some(buffer) = info.buffer()
                && !ready.load(Ordering::Relaxed)
            {
                let threshold = first.load(Ordering::Relaxed).saturating_sub(100_000);
                if buffer.flags().contains(gst::BufferFlags::DELTA_UNIT)
                    || buffer.pts().is_none_or(|pts| pts.nseconds() < threshold)
                {
                    return gst::PadProbeReturn::Drop;
                }
                ready.store(true, Ordering::Relaxed);
            }
            gst::PadProbeReturn::Ok
        },
    );
    Ok(())
}

pub fn prepare_decoder(pipeline: &Pipeline) -> Result<()> {
    if let Some(parser) = pipeline.0.by_name("vt_input") {
        // The seek is issued with both input gates still closed. No frame
        // has reached the decoder yet, so it has nothing to flush. vtdec
        // can otherwise remain in the flushing state after this first seek.
        let pad = parser.static_pad("src").context("missing parser output")?;
        pad.add_probe(
            gst::PadProbeType::EVENT_DOWNSTREAM | gst::PadProbeType::EVENT_FLUSH,
            |_, info| {
                if matches!(
                    info.event().map(|event| event.type_()),
                    Some(gst::EventType::FlushStart | gst::EventType::FlushStop)
                ) {
                    return gst::PadProbeReturn::Drop;
                }
                gst::PadProbeReturn::Ok
            },
        );
    }
    Ok(())
}

pub fn prepare_encoder(pipeline: &Pipeline, mode: VideoMode) -> Result<()> {
    if mode == VideoMode::VideoToolbox {
        // With reordering disabled each output frame is decoded at its
        // presentation time. VideoToolbox may still declare a fixed DTS delay.
        let pad = pipeline
            .element("encoded")?
            .static_pad("src")
            .context("missing encoder pad")?;
        pad.add_probe(gst::PadProbeType::BUFFER, |_, info| {
            if let Some(buffer) = info.buffer_mut() {
                let pts = buffer.pts();
                buffer.make_mut().set_dts(pts);
            }
            gst::PadProbeReturn::Ok
        });
    }
    Ok(())
}

pub fn write(source: &Source, job: &Segment) -> Result<()> {
    ensure!(job.video_index < 128, "invalid video track");
    ensure!(
        job.stop_ns.saturating_sub(job.start_ns) <= 30_000_000_000,
        "segment too long"
    );
    let mut gates = vec!["video_gate"];
    let mut branches = format!(
        "multiqueue name=mq max-size-bytes=8388608 max-size-time=0 max-size-buffers=5 \
         d.video_{} ! mq.sink_0 mq.src_0 ! identity name=video_gate ! {} ! mux.video_0 ",
        job.video_index,
        video(job, source.container)?
    );
    if let Some(track) = job.audio.as_ref() {
        ensure!(track.index < 128, "invalid audio track");
        gates.push("audio_gate");
        let buffer = if job.video_mode.is_copy() {
            ""
        } else {
            "queue max-size-bytes=1048576 max-size-time=3000000000 !"
        };
        branches.push_str(&format!(
            "d.audio_{} ! mq.sink_1 mq.src_1 ! identity name=audio_gate ! {} ! \
             identity name=audio_out ! {buffer} mux.audio_0 ",
            track.index,
            audio(track)?
        ));
    }
    branches.push_str(
        "mp4mux name=mux fragment-duration=30000 streamable=true ! \
         appsink name=out sync=false max-buffers=12",
    );
    let pipeline = source.pipeline(&branches)?;
    prepare_decoder(&pipeline)?;
    let tone_failed = job
        .tone_map
        .map(|transfer| crate::tone::install(&pipeline, transfer, job.gpu_tone_mapping))
        .transpose()?;
    if job.video_mode.is_copy() {
        pipeline.end_at("video_gate", job.stop_ns, None)?;
        if job.start_ns > 0 {
            random_access(&pipeline, job.start_ns)?;
        }
    } else {
        // A non-keyframe boundary may need a later reference picture.
        // Stop on decoded frames in presentation order.
        pipeline.end_at("decoded", job.stop_ns, None)?;
    }
    if job.audio.is_some() {
        pipeline.end_at("audio_out", job.stop_ns, None)?;
        pipeline.end_at("audio_gate", job.stop_ns, None)?;
    }
    prepare_encoder(&pipeline, job.video_mode)?;
    pipeline.start_window(&gates, job.start_ns, job.stop_ns)?;
    let writer = io::BufWriter::new(io::stdout().lock());
    let length = pipeline.copy_output(writer, MAX_SEGMENT)?;
    ensure!(
        !tone_failed.is_some_and(|failed| failed.load(Ordering::Relaxed)),
        "could not process HDR frame"
    );
    ensure!(length > 32, "empty segment");
    Ok(())
}
