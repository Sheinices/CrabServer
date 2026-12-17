use std::{
    io::Write,
    sync::mpsc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use gst::{ClockTime, State, prelude::*};

use crate::protocol::Container;

pub struct Source {
    pub url: String,
    pub container: Container,
}

impl Source {
    pub fn pipeline(&self, branches: &str) -> Result<Pipeline> {
        let demux = match self.container {
            Container::Matroska => "matroskademux",
            Container::Mp4 => "qtdemux",
            Container::Avi => "avidemux",
        };
        let spec = format!(
            "souphttpsrc name=source automatic-redirect=false timeout=25 retries=1 \
             keep-alive=true ! {demux} name=d {branches}"
        );
        let pipeline = Pipeline::build(&spec)?;
        pipeline
            .element("source")?
            .set_property("location", self.url.as_str());
        Ok(pipeline)
    }
}

pub struct Pipeline(pub gst::Pipeline);

impl Drop for Pipeline {
    fn drop(&mut self) {
        let _ = self.0.set_state(State::Null);
    }
}

struct Blocked(Vec<(gst::Pad, gst::PadProbeId)>);

impl Drop for Blocked {
    fn drop(&mut self) {
        for (pad, probe) in self.0.drain(..) {
            pad.remove_probe(probe);
        }
    }
}

impl Pipeline {
    pub fn build(spec: &str) -> Result<Self> {
        let graph = gst::parse::launch(spec)?
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow::anyhow!("expected a GStreamer pipeline"))?;
        Ok(Self(graph))
    }

    pub fn element(&self, name: &str) -> Result<gst::Element> {
        self.0
            .by_name(name)
            .with_context(|| format!("missing element {name}"))
    }

    pub fn output(&self) -> Result<gst_app::AppSink> {
        self.element("out")?
            .downcast()
            .map_err(|_| anyhow::anyhow!("missing application sink"))
    }

    pub fn check(&self) -> Result<()> {
        let bus = self.0.bus().context("missing message bus")?;
        if let Some(message) = bus.pop_filtered(&[gst::MessageType::Error])
            && let gst::MessageView::Error(err) = message.view()
        {
            bail!("pipeline error: {}", err.error());
        }
        Ok(())
    }

    pub fn pause(&self) -> Result<()> {
        self.0.set_state(State::Paused)?;
        let (result, state, _) = self.0.state(ClockTime::from_seconds(30));
        self.check()?;
        result?;
        ensure!(state == State::Paused, "media discovery timed out");
        Ok(())
    }

    /// End one branch independently. Otherwise a demuxer can wait for
    /// unselected or sparse tracks while the muxer is waiting for EOS.
    pub fn end_at(&self, element: &str, stop_ns: u64, drain: Option<&str>) -> Result<()> {
        let pad = self
            .element(element)?
            .static_pad("src")
            .context("missing output pad")?;
        let queue = match drain {
            Some(name) => Some(
                self.element(name)?
                    .static_pad("sink")
                    .context("missing queue sink")?,
            ),
            None => None,
        };
        pad.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
            let Some(pts) = info.buffer().and_then(|b| b.pts()) else {
                return gst::PadProbeReturn::Ok;
            };
            // Edit lists in MP4 can move timestamps forward by the decoder
            // delay. Compare them in the pad's timeline.
            let offset = pad
                .sticky_event::<gst::event::Segment>(0)
                .and_then(|event| {
                    let segment = event.segment().downcast_ref::<ClockTime>()?;
                    Some(
                        i128::from(segment.start()?.nseconds())
                            - i128::from(segment.time()?.nseconds()),
                    )
                })
                .unwrap_or(0);
            if i128::from(pts.nseconds()) < i128::from(stop_ns) + offset {
                return gst::PadProbeReturn::Ok;
            }
            info.take_buffer();
            if let Some(queue) = &queue {
                // Drain queued subtitles without scanning the rest of the
                // film for the next cue in a mostly empty track.
                queue.send_event(gst::event::Eos::new());
            }
            pad.push_event(gst::event::Eos::new());
            info.flow_res = Err(gst::FlowError::Eos);
            gst::PadProbeReturn::Handled
        });
        Ok(())
    }

    /// Keep the muxer and encoders empty until the requested segment has been
    /// selected. Otherwise preroll can commit headers for the beginning of the
    /// film before a seek, or leave delayed frames in a hardware encoder.
    pub fn start_window(&self, gates: &[&str], start_ns: u64, stop_ns: u64) -> Result<()> {
        ensure!(
            start_ns < stop_ns && stop_ns <= 86_400_000_000_000,
            "invalid window"
        );
        // A seek back to zero makes matroskademux fetch the index from the
        // end of the torrent before the player sees its first picture.
        if start_ns == 0 {
            self.0.set_state(State::Playing)?;
            return Ok(());
        }
        let (tx, rx) = mpsc::sync_channel(1);
        let mut blocked = Blocked(Vec::new());
        for gate in gates {
            let pad = self
                .element(gate)?
                .static_pad("src")
                .context("missing gate pad")?;
            let tx = tx.clone();
            let id = pad
                .add_probe(
                    gst::PadProbeType::BLOCK | gst::PadProbeType::BUFFER,
                    move |_, _| {
                        let _ = tx.try_send(());
                        gst::PadProbeReturn::Ok
                    },
                )
                .context("could not block preroll")?;
            blocked.0.push((pad, id));
        }

        self.0.set_state(State::Paused)?;
        let deadline = Instant::now() + Duration::from_secs(30);
        while rx.recv_timeout(Duration::from_millis(100)).is_err() {
            self.check()?;
            ensure!(
                Instant::now() < deadline,
                "timed out waiting for the demuxer"
            );
        }
        // Keep the seek open-ended. A demuxer that clips in presentation
        // order may discard the next keyframe but send its leading B frames.
        // The gates above cut in decode order, and work with older HTTP
        // demuxers that cannot seek to an explicit end time.
        self.element("d")?.seek(
            1.0,
            gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE,
            gst::SeekType::Set,
            ClockTime::from_nseconds(start_ns),
            gst::SeekType::None,
            ClockTime::NONE,
        )?;
        drop(blocked);
        self.0.set_state(State::Playing)?;
        Ok(())
    }

    pub fn copy_output(&self, mut writer: impl Write, limit: u64) -> Result<u64> {
        let out = self.output()?;
        let mut length = 0;
        while !out.is_eos() {
            let Some(sample) = out.try_pull_sample(ClockTime::from_mseconds(250)) else {
                self.check()?;
                continue;
            };
            let buffer = sample.buffer().context("missing encoded data")?;
            let data = buffer.map_readable()?;
            length += data.len() as u64;
            ensure!(length <= limit, "worker output exceeds limit");
            writer.write_all(&data)?;
        }
        self.check()?;
        writer.flush()?;
        Ok(length)
    }
}
