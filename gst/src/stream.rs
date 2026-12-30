//! Read a contiguous run once. Preserve compressed video on keyframe
//! boundaries, or use a fresh H.264 encoder for each transcoded fragment.
//! The splitter holds one boundary sample per track.

use std::{
    io::{self, Read, Write},
    ops::Range,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::{Context, Result, ensure};
use gst::{ClockTime, prelude::*};
use gst_app::{AppSink, AppSrc, AppSrcCallbacks};

use crate::{
    pipeline::{Pipeline, Source, movie_time},
    protocol::{MAX_CHUNK, MAX_SEGMENT, Segment},
    segment,
};

struct Chunks<W>(W);

impl<W: Write> Write for Chunks<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.is_empty() {
            return Ok(0);
        }
        let count = data.len().min(MAX_CHUNK);
        self.0.write_all(&(count as u32).to_be_bytes())?;
        self.0.write_all(&data[..count])?;
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

struct Track {
    sink: AppSink,
    pending: Arc<Mutex<Option<gst::Sample>>>,
}

impl Track {
    fn new(input: &Pipeline, name: &str) -> Result<Self> {
        let sink = input
            .element(name)?
            .downcast()
            .map_err(|_| anyhow::anyhow!("missing decoder output"))?;
        Ok(Self {
            sink,
            pending: Arc::default(),
        })
    }

    fn attach(
        &self,
        output: &Pipeline,
        name: &str,
        window: Range<u64>,
        failed: Arc<AtomicBool>,
    ) -> Result<()> {
        let source = output
            .element(name)?
            .downcast::<AppSrc>()
            .map_err(|_| anyhow::anyhow!("missing encoder input"))?;
        let sink = self.sink.clone();
        let pending = self.pending.clone();
        let audio = name == "audio";
        let mut closed = false;
        let callbacks = AppSrcCallbacks::builder()
            .need_data(move |source, _| {
                if closed {
                    return;
                }
                let mut slot = pending.lock().unwrap();
                loop {
                    let sample = slot
                        .take()
                        .or_else(|| sink.try_pull_sample(ClockTime::from_seconds(30)));
                    let Some(sample) = sample else {
                        if !sink.is_eos() {
                            failed.store(true, Ordering::Relaxed);
                        }
                        break;
                    };
                    match timestamp(&sample) {
                        // Matroska may send audio from the previous cluster
                        // as preroll after seeking. AppSrc starts a new
                        // timeline, so clip these packets before muxing.
                        Some(time) if audio && time < window.start => continue,
                        Some(time) if time >= window.end => *slot = Some(sample),
                        Some(_) if source.push_sample(&sample).is_ok() => return,
                        _ => failed.store(true, Ordering::Relaxed),
                    }
                    break;
                }
                closed = true;
                let _ = source.end_of_stream();
            })
            .build();
        source.set_callbacks(callbacks);
        Ok(())
    }
}

fn timestamp(sample: &gst::Sample) -> Option<u64> {
    let pts = sample.buffer()?.pts()?;
    let segment = sample.segment()?.downcast_ref::<ClockTime>()?;
    u64::try_from(movie_time(segment, pts)?.max(0)).ok()
}

fn next_stop(mut input: impl Read) -> Result<Option<u64>> {
    let mut bytes = [0; 8];
    if input.read(&mut bytes[..1])? == 0 {
        return Ok(None);
    }
    input.read_exact(&mut bytes[1..])?;
    Ok(Some(u64::from_be_bytes(bytes)))
}

pub fn write(source: &Source, job: &Segment, mut commands: impl Read) -> Result<()> {
    ensure!(job.video_index < 128, "invalid video track");
    let copy = job.video_mode.is_copy();
    let (video, encoder) = if copy {
        (segment::video(job, source.container)?, String::new())
    } else {
        let codec = segment::transcode(job)?;
        (codec.input, format!("{} ! ", codec.output))
    };
    let mut gates = vec!["video_gate"];
    let mut branches = format!(
        "multiqueue name=mq max-size-bytes=8388608 max-size-time=0 max-size-buffers=5 \
         d.video_{} ! mq.sink_0 mq.src_0 ! identity name=video_gate ! {video} ! \
         appsink name=frames sync=false async=false max-buffers=1 enable-last-sample=false ",
        job.video_index
    );
    // Parsers can shift PTS/DTS by hours to represent negative decode
    // times. Forward each sample's segment so mp4mux compares running
    // times. Otherwise it waits for audio while the video queue fills.
    let appsrc = "appsrc format=time handle-segment-change=true";
    let mux = segment::Muxer::new(job)?;
    let mut spec = format!("{appsrc} name=video ! {encoder}mux.{} ", mux.video_pad());
    if let Some(audio) = &job.audio {
        ensure!(audio.index < 128, "invalid audio track");
        gates.push("audio_gate");
        branches.push_str(&format!(
            "d.audio_{} ! mq.sink_1 mq.src_1 ! identity name=audio_gate ! {} ! \
             appsink name=packets sync=false async=false max-buffers=128 enable-last-sample=false ",
            audio.index,
            segment::audio(audio, job.transport_stream)?
        ));
        spec.push_str(&format!("{appsrc} name=audio ! mux.{} ", mux.audio_pad()));
    }
    spec.push_str(mux.spec());
    let input = source.pipeline(&branches)?;
    if let Some(track) = &job.audio {
        crate::downmix::install(&input, track)?;
    }
    segment::prepare_decoder(&input)?;
    if copy && job.start_ns > 0 {
        segment::random_access(&input, job.start_ns)?;
    }
    let tone = job
        .tone_map
        .map(|transfer| crate::tone::install(&input, transfer, job.gpu_tone_mapping))
        .transpose()?;
    let frames = Track::new(&input, "frames")?;
    let audio = job
        .audio
        .as_ref()
        .map(|_| Track::new(&input, "packets"))
        .transpose()?;
    input.start_window(&gates, job.start_ns, job.stop_ns)?;

    let mut writer = io::BufWriter::with_capacity(MAX_CHUNK, io::stdout().lock());
    let mut start = job.start_ns;
    let mut stop = job.stop_ns;
    loop {
        ensure!(
            stop > start && stop - start <= 30_000_000_000 && stop <= 86_400_000_000_000,
            "invalid segment"
        );
        let output = Pipeline::build(&spec)?;
        segment::prepare_encoder(&output, job.video_mode)?;
        if job.transport_stream {
            segment::absolute_time(&output, &mux.pads(job.audio.is_some()))?;
        }
        let failed = Arc::new(AtomicBool::new(false));
        frames.attach(&output, "video", start..stop, failed.clone())?;
        if let Some(audio) = &audio {
            audio.attach(&output, "audio", start..stop, failed.clone())?;
        }
        output.0.set_state(gst::State::Playing)?;
        let length = output.copy_output(Chunks(&mut writer), MAX_SEGMENT)?;
        drop(output);
        input.check()?;
        ensure!(
            length > 32 && !failed.load(Ordering::Relaxed),
            "empty or failed output"
        );
        ensure!(
            !tone
                .as_ref()
                .is_some_and(|error| error.load(Ordering::Relaxed)),
            "could not process HDR frame"
        );
        writer.write_all(&[0; 4])?;
        writer.flush()?;
        let Some(next) = next_stop(&mut commands).context("incomplete segment command")? else {
            return Ok(());
        };
        start = stop;
        stop = next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_large_buffers_into_bounded_chunks() -> Result<()> {
        let mut encoded = Vec::new();
        Chunks(&mut encoded).write_all(&vec![1; MAX_CHUNK + 12])?;
        assert_eq!(encoded[..4], (MAX_CHUNK as u32).to_be_bytes());
        assert_eq!(encoded[4 + MAX_CHUNK..8 + MAX_CHUNK], 12u32.to_be_bytes());
        assert_eq!(encoded.len(), MAX_CHUNK + 20);
        Ok(())
    }

    #[test]
    fn distinguishes_clean_shutdown_from_a_partial_command() -> Result<()> {
        assert_eq!(next_stop(&[][..])?, None);
        assert!(next_stop(&[0, 1, 2][..]).is_err());
        let next = 12_000_000_000u64;
        assert_eq!(next_stop(next.to_be_bytes().as_slice())?, Some(next));
        Ok(())
    }
}
