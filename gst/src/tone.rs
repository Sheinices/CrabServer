//! HDR10 / HLG to BT.709 for SDR displays. Compute the nonlinear transform
//! once per worker. The streaming thread only interpolates a 33³ RGB table.

#[cfg(feature = "gpu-tone")]
mod gpu;

pub fn gpu_device() -> Option<String> {
    #[cfg(feature = "gpu-tone")]
    {
        gpu::available()
    }
    #[cfg(not(feature = "gpu-tone"))]
    None
}

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use anyhow::{Context, Result};
use gst::prelude::*;

use crate::{pipeline::Pipeline, protocol::Transfer};

fn luminance([r, g, b]: [f64; 3]) -> f64 {
    0.2627 * r + 0.6780 * g + 0.0593 * b
}

// BT.2100 reference display light relative to 1,000 cd/m².
fn display_light(transfer: Transfer, rgb: [f64; 3]) -> [f64; 3] {
    match transfer {
        Transfer::Pq => rgb.map(|value| {
            let code = value.powf(32.0 / 2523.0);
            let numerator = (code - 3424.0 / 4096.0).max(0.0);
            let denominator = (2413.0 - 2392.0 * code) / 128.0;
            (10.0 * (numerator / denominator).powf(16384.0 / 2610.0)).min(1.0)
        }),
        Transfer::Hlg => {
            let scene = rgb.map(|value| {
                if value <= 0.5 {
                    value * value / 3.0
                } else {
                    (((value - 0.559_910_73) / 0.178_832_77).exp() + 0.284_668_92) / 12.0
                }
            });
            let gain = luminance(scene).powf(0.2);
            scene.map(|value| value * gain)
        }
    }
}

// BT.2446-1 method A, tables 2 and 3. Map to 100 cd/m² and adjust chroma
// around the mapped luma before converting the BT.2020 primaries to BT.709.
fn map_color(transfer: Transfer, input: [f64; 3]) -> [f64; 3] {
    let rgb = display_light(transfer, input).map(|value| value.powf(1.0 / 2.4));
    let y = luminance(rgb);
    if y <= f64::EPSILON {
        return [0.0; 3];
    }
    let rho = |peak: f64| 1.0 + 32.0 * (peak / 10_000.0).powf(1.0 / 2.4);
    let perceptual = (1.0 + (rho(1000.0) - 1.0) * y).ln() / rho(1000.0).ln();
    let knee = if perceptual <= 0.7399 {
        1.077 * perceptual
    } else if perceptual < 0.9909 {
        (-1.151 * perceptual + 2.7811) * perceptual - 0.6302
    } else {
        0.5 * (perceptual + 1.0)
    };
    let sdr = (rho(100.0).powf(knee) - 1.0) / (rho(100.0) - 1.0);
    let gain = sdr / (1.1 * y);
    let cr = gain * (rgb[0] - y) / 1.4746;
    let adjusted = sdr - (0.1 * cr).max(0.0);
    let [r, g, b] = rgb.map(|value| (adjusted + gain * (value - y)).clamp(0.0, 1.0).powf(2.4));

    // Inverse of the BT.2087 primary conversion, in linear light.
    [
        1.660_491 * r - 0.587_641 * g - 0.072_850 * b,
        -0.124_550 * r + 1.132_900 * g - 0.008_350 * b,
        -0.018_151 * r - 0.100_579 * g + 1.118_730 * b,
    ]
    .map(|value| value.clamp(0.0, 1.0).powf(1.0 / 2.4))
}

const STEP: usize = 32;
const SIDE: usize = 1024 / STEP + 1;

struct Table(Vec<u64>);

impl Table {
    fn new(transfer: Transfer) -> Self {
        let mut table = Vec::with_capacity(SIDE.pow(3));
        for b in 0..SIDE {
            for g in 0..SIDE {
                for r in 0..SIDE {
                    let input = [r, g, b].map(|i| (i * STEP).min(1023) as f64 / 1023.0);
                    let [r, g, b] = map_color(transfer, input).map(|x| (1023.0 * x).round() as u64);
                    // A weighted sum of 32 ten-bit samples fits in 16 bits.
                    // Keep the channels in independent lanes of one word.
                    table.push(r | g << 16 | b << 32);
                }
            }
        }
        Self(table)
    }

    fn interpolate(&self, pixel: u32) -> u32 {
        // RGB10A2_LE packs red in the low ten bits. Within a cell, the
        // ordering of fractional coordinates selects one of six tetrahedra.
        let r = pixel as usize & 1023;
        let g = (pixel >> 10) as usize & 1023;
        let b = (pixel >> 20) as usize & 1023;
        let base = r / STEP + SIDE * (g / STEP + SIDE * (b / STEP));
        let mut high = (r % STEP, 1);
        let mut middle = (g % STEP, SIDE);
        let mut low = (b % STEP, SIDE * SIDE);
        if high.0 < middle.0 {
            std::mem::swap(&mut high, &mut middle);
        }
        if middle.0 < low.0 {
            std::mem::swap(&mut middle, &mut low);
        }
        if high.0 < middle.0 {
            std::mem::swap(&mut high, &mut middle);
        }
        let sum = self.0[base] * (STEP - high.0) as u64
            + self.0[base + high.1] * (high.0 - middle.0) as u64
            + self.0[base + high.1 + middle.1] * (middle.0 - low.0) as u64
            + self.0[base + 1 + SIDE + SIDE * SIDE] * low.0 as u64;
        let rounded = (sum + 0x0010_0010_0010) / STEP as u64;
        let r = rounded & 1023;
        let g = (rounded >> 16) & 1023;
        let b = (rounded >> 32) & 1023;
        (pixel & 0xc000_0000) | (r | g << 10 | b << 20) as u32
    }

    fn apply(&self, data: &mut [u8]) {
        for pixel in data.as_chunks_mut::<4>().0 {
            *pixel = self.interpolate(u32::from_le_bytes(*pixel)).to_le_bytes();
        }
    }
}

pub fn install(pipeline: &Pipeline, transfer: Transfer, use_gpu: bool) -> Result<Arc<AtomicBool>> {
    #[cfg(feature = "gpu-tone")]
    let device = std::sync::Mutex::new(use_gpu.then_some(None));
    #[cfg(not(feature = "gpu-tone"))]
    let _ = use_gpu;
    let pad = pipeline
        .element("tone")?
        .static_pad("src")
        .context("missing RGB pad")?;
    let table = Table::new(transfer);
    let failed = Arc::new(AtomicBool::new(false));
    let report = failed.clone();
    pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
        if let Some(buffer) = info.buffer_mut()
            && let Ok(mut map) = buffer.make_mut().map_writable()
            && map.len() % 4 == 0
        {
            #[cfg(feature = "gpu-tone")]
            if let Ok(mut state) = device.lock()
                && let Some(mapper) = state.as_mut()
            {
                if gpu::try_apply(mapper, &table, map.as_mut_slice()) {
                    return gst::PadProbeReturn::Ok;
                }
                // Retry the untouched input on the CPU and stay there.
                *state = None;
            }
            table.apply(map.as_mut_slice());
            return gst::PadProbeReturn::Ok;
        }
        report.store(true, Ordering::Relaxed);
        gst::PadProbeReturn::Drop
    })
    .context("could not attach tone mapping filter")?;
    Ok(failed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_transfer_functions_map_diffuse_white_to_the_same_light_level() {
        for (transfer, code) in [(Transfer::Pq, 0.58069), (Transfer::Hlg, 0.75)] {
            let light = display_light(transfer, [code; 3]);
            assert!((light[0] - 0.203).abs() < 0.002);
        }
    }

    #[test]
    fn grayscale_ramp_is_monotone_and_neutral_in_packed_buffers() {
        for transfer in [Transfer::Pq, Transfer::Hlg] {
            let table = Table::new(transfer);
            let mut last = 0;
            for x in 0..=1023 {
                let rgb = x | x << 10 | x << 20;
                let output = table.interpolate(0xc000_0000 | rgb);
                let r = output & 1023;
                assert_eq!(output >> 30, 3);
                assert_eq!(r, (output >> 10) & 1023);
                assert_eq!(r, (output >> 20) & 1023);
                assert!(r >= last);
                last = r;
            }
            assert_eq!(table.interpolate(0), 0);
            assert!(last >= 1021);
        }
    }
}
