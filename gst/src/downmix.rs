//! Restore the level lost in audioconvert's normalized downmix, before AAC.

use std::sync::Mutex;

use anyhow::{Context, Result};
use gst::prelude::*;

use crate::{pipeline::Pipeline, protocol::Audio};

pub fn enabled(track: &Audio) -> bool {
    track.downmix_compensation && !track.copy && matches!(track.channels, 1 | 2)
}

// audioconvert divides its mixing matrix by the largest column sum. The
// coefficients depend on speaker positions, not just the channel count.
// Each entry gives the input mask and the sums for stereo and mono output.
const SUMS: [(u64, f32, f32); 12] = [
    (0xb, 2.0, 3.0),       // 2.1
    (0x7, 1.707, 2.707),   // 3.0
    (0xf, 2.707, 3.707),   // 3.1
    (0x33, 1.5, 3.0),      // 4.0
    (0x107, 2.207, 3.207), // 4.0 with rear centre
    (0x37, 2.207, 3.707),  // 5.0
    (0xc07, 2.414, 4.121), // 5.0 with side surrounds
    (0x3f, 3.207, 4.707),  // 5.1
    (0xc0f, 3.414, 5.121), // 5.1 with side surrounds
    (0x13f, 3.457, 4.707), // 6.1 with rear surrounds
    (0xd0f, 3.914, 5.621), // 6.1 with side surrounds
    (0xc3f, 3.914, 6.121), // 7.1
];

fn makeup(mask: u64, output: u32) -> f32 {
    match SUMS.iter().find(|(layout, ..)| *layout == mask) {
        Some((_, _, mono)) if output == 1 => *mono,
        Some((_, stereo, _)) if output == 2 => *stereo,
        _ => 1.0,
    }
}

// AAC reconstruction can almost double a peak near the start of a stream.
// Leave 6 dB of headroom on compensated mixes before encoding.
const CEILING: f32 = 0.5;

fn sample(bytes: &[u8; 4]) -> f32 {
    let value = f32::from_le_bytes(*bytes);
    // Allow ordinary overshoots, but never let corrupt decoder output
    // (NaN, infinity or values more than 24 dB above full scale) set gain.
    if value.abs() <= 16.0 { value } else { 0.0 }
}

struct Limiter {
    gain: f32,
    hold: u32,
    hold_frames: u32,
    attack: f32,
    release: f32,
}

impl Limiter {
    fn new(rate: u32) -> Self {
        Self {
            gain: f32::INFINITY,
            hold: 0,
            hold_frames: rate / 25,
            // 20 dB of attenuation in 5 ms, 20 dB of recovery in 1 s.
            attack: 10_f32.powf(1.0 / (0.005 * rate as f32)),
            release: 10_f32.powf(1.0 / rate as f32),
        }
    }

    fn apply(&mut self, data: &mut [u8], channels: usize, makeup: f32) {
        let (mut samples, _) = data.as_chunks_mut::<4>();
        let mut limits = [0.0; 1024];

        // Look ahead inside the buffer only. A reverse pass starts reducing
        // gain before a peak, without queuing audio or changing timestamps.
        while samples.len() >= channels {
            let remaining = samples.len() / channels;
            let frames = remaining.min(limits.len());
            let window = &samples[..frames * channels];
            let mut limit = makeup;
            for (frame, allowed) in window
                .chunks_exact(channels)
                .zip(&mut limits[..frames])
                .rev()
            {
                let peak = frame.iter().map(|s| sample(s).abs()).fold(0.0, f32::max);
                limit = (limit * self.attack).min(makeup).min(CEILING / peak);
                *allowed = limit;
            }

            // Overlap windows so a peak at the start of the next one can
            // still affect the preceding 5 ms, even at 96 kHz.
            let advance = if frames == remaining {
                frames
            } else {
                frames / 2
            };
            let (block, tail) = samples.split_at_mut(advance * channels);
            samples = tail;

            // Keep stereo channels linked. Hold a peak for 40 ms, then
            // recover at 20 dB/s across buffer boundaries.
            for (frame, &allowed) in block.chunks_exact_mut(channels).zip(&limits) {
                if allowed < self.gain {
                    self.gain = allowed;
                    self.hold = self.hold_frames;
                } else if self.hold > 0 {
                    self.hold -= 1;
                } else {
                    self.gain = (self.gain * self.release).min(allowed);
                }
                for bytes in frame {
                    *bytes = (sample(bytes) * self.gain).to_le_bytes();
                }
            }
        }
    }
}

pub fn install(pipeline: &Pipeline, track: &Audio) -> Result<()> {
    if !enabled(track) {
        return Ok(());
    }
    let input = pipeline
        .element("mix")?
        .static_pad("sink")
        .context("missing mixer input")?;
    let output = pipeline
        .element("mixed")?
        .static_pad("src")
        .context("missing resampler output")?;
    let channels = track.channels;
    let limiter = Mutex::new(Limiter::new(track.rate));
    output
        .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            let mask = input
                .current_caps()
                .and_then(|caps| caps.structure(0)?.get::<gst::Bitmask>("channel-mask").ok())
                .map_or(0, |mask| mask.0);
            let gain = makeup(mask, channels);
            if gain > 1.0
                && let Some(buffer) = info.buffer_mut()
                && let Ok(mut limiter) = limiter.lock()
                && let Ok(mut map) = buffer.make_mut().map_writable()
            {
                limiter.apply(map.as_mut_slice(), channels as usize, gain);
            }
            gst::PadProbeReturn::Ok
        })
        .context("could not attach downmix compensation")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_known_surround_layouts_get_gain() {
        assert_eq!(makeup(0xb, 1), 3.0);
        assert_eq!(makeup(0xd0f, 2), 3.914);
        assert_eq!(makeup(0xd0f, 1), 5.621);
        for mask in [0, 0x3, 0x1c0f] {
            assert_eq!(makeup(mask, 2), 1.0);
        }
        assert_eq!(makeup(0xc3f, 6), 1.0);
    }

    #[test]
    fn restores_left_channel_level_through_the_mixer() -> Result<()> {
        gst::init()?;
        for (mask, ..) in SUMS {
            for channels in [1, 2] {
                let input = mask.count_ones();
                let pipeline = Pipeline::build(&format!(
                    "appsrc name=in format=time ! audio/x-raw,layout=interleaved,format=F32LE,\
                     rate=48000,channels={input},channel-mask=(bitmask)0x{mask:x} ! \
                     audioconvert name=mix ! audioresample name=mixed ! \
                     audio/x-raw,format=F32LE,channels={channels} ! appsink name=out sync=false"
                ))?;
                let src = pipeline
                    .element("in")?
                    .downcast::<gst_app::AppSrc>()
                    .unwrap();
                let track = Audio {
                    index: 0,
                    copy: false,
                    channels,
                    downmix_compensation: true,
                    rate: 48000,
                    bitrate: 192_000,
                };
                install(&pipeline, &track)?;
                pipeline.0.set_state(gst::State::Playing)?;
                let mut frame = vec![0; input as usize * 4];
                frame[..4].copy_from_slice(&0.125_f32.to_le_bytes());
                src.push_buffer(gst::Buffer::from_mut_slice(frame.repeat(32)))?;
                src.end_of_stream()?;
                let mixed = pipeline
                    .output()?
                    .try_pull_sample(gst::ClockTime::from_seconds(2))
                    .context("missing downmix")?;
                let map = mixed.buffer().unwrap().map_readable()?;
                let left = f32::from_le_bytes(map[..4].try_into().unwrap());
                assert!(
                    (left - 0.125).abs() < 0.0001,
                    "{mask:#x} → {channels}: {left}"
                );
            }
        }
        Ok(())
    }

    fn process(limiter: &mut Limiter, channels: usize, input: &[f32]) -> Vec<f32> {
        let mut bytes: Vec<_> = input.iter().flat_map(|s| s.to_le_bytes()).collect();
        limiter.apply(&mut bytes, channels, 4.0);
        bytes
            .as_chunks::<4>()
            .0
            .iter()
            .copied()
            .map(f32::from_le_bytes)
            .collect()
    }

    #[test]
    fn peaks_keep_stereo_balance_and_release_across_buffers() {
        let mut limiter = Limiter::new(48000);
        let mut input = [0.125, -0.0625].repeat(2048);
        input[2048] = 2.0;
        input[2049] = -1.0;
        let output = process(&mut limiter, 2, &input);
        assert_eq!(output[0], 0.5);
        assert!(output[2046] < 0.05);
        assert_eq!(output[2048], CEILING);
        for frame in output.chunks_exact(2) {
            assert!(frame[0].abs() <= CEILING);
            assert_eq!(frame[0], -2.0 * frame[1]);
        }
        // The peak reduced gain by about 24 dB. At 20 dB/s a full
        // recovery takes a little over one second after the hold.
        let next = process(&mut limiter, 2, &[0.125, -0.0625].repeat(72000));
        assert_eq!(next[0], output[4094]);
        assert!(next[48000] > next[0]);
        assert!(next[48000] < 0.5);
        assert_eq!(next[next.len() - 2], 0.5);
    }

    #[test]
    fn corrupt_frames_cannot_silence_the_rest_of_the_track() {
        let mut limiter = Limiter::new(44100);
        let bad = [f32::NAN, f32::INFINITY, -1e28, 0.0, 0.125];
        assert_eq!(process(&mut limiter, 1, &bad), [0.0, 0.0, 0.0, 0.0, 0.5]);
    }
}
