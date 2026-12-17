//! Optional compute path. Keep the CPU input untouched until readback has
//! succeeded, so device loss can fall back on the same frame without a gap.

use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::mpsc,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use wgpu::{Buffer, BufferUsages, Device, util::DeviceExt};

use super::{Table, Transfer};

const FRAME_LIMIT: usize = 3840 * 2160 * 4;

pub(super) struct Mapper {
    name: String,
    device: Device,
    queue: wgpu::Queue,
    pipeline: wgpu::ComputePipeline,
    group: wgpu::BindGroup,
    frame: Buffer,
    readback: Buffer,
}

impl Mapper {
    fn new(table: &Table, bytes: usize) -> Result<Self> {
        ensure!(
            bytes > 0 && bytes <= FRAME_LIMIT && bytes.is_multiple_of(4),
            "unsupported RGB buffer"
        );
        let instance = wgpu::Instance::default();
        let adapter =
            pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default()))?;
        let info = adapter.get_info();
        ensure!(
            matches!(
                info.device_type,
                wgpu::DeviceType::IntegratedGpu | wgpu::DeviceType::DiscreteGpu
            ),
            "no hardware GPU"
        );
        let name = format!("{} ({:?})", info.name, info.backend);
        let (device, queue) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
                label: Some("CrabServer HDR"),
                ..Default::default()
            }))?;
        let shader = device.create_shader_module(wgpu::include_wgsl!("lookup.wgsl"));
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("BT.2446"),
            layout: None,
            module: &shader,
            entry_point: Some("map_pixel"),
            compilation_options: Default::default(),
            cache: None,
        });
        let mut packed = Vec::with_capacity(table.0.len() * 4);
        for &value in &table.0 {
            let r = value & 1023;
            let g = (value >> 16) & 1023;
            let b = (value >> 32) & 1023;
            let pixel = (r | g << 10 | b << 20) as u32;
            packed.extend_from_slice(&pixel.to_le_bytes());
        }
        let lut = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("HDR lookup table"),
            contents: &packed,
            usage: BufferUsages::STORAGE,
        });
        let buffer = |label, usage| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: bytes as u64,
                usage,
                mapped_at_creation: false,
            })
        };
        let frame = buffer(
            "RGB10A2",
            BufferUsages::STORAGE | BufferUsages::COPY_SRC | BufferUsages::COPY_DST,
        );
        let readback = buffer(
            "SDR readback",
            BufferUsages::MAP_READ | BufferUsages::COPY_DST,
        );
        let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &pipeline.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: lut.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: frame.as_entire_binding(),
                },
            ],
        });
        Ok(Self {
            name,
            device,
            queue,
            pipeline,
            group,
            frame,
            readback,
        })
    }

    fn apply(&self, pixels: &mut [u8]) -> Result<()> {
        let size = pixels.len() as u64;
        ensure!(size == self.frame.size(), "RGB stride changed");
        self.queue.write_buffer(&self.frame, 0, pixels);
        let mut encoder = self.device.create_command_encoder(&Default::default());
        {
            let mut pass = encoder.begin_compute_pass(&Default::default());
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &self.group, &[]);
            pass.dispatch_workgroups((size / 4).div_ceil(256) as u32, 1, 1);
        }
        encoder.copy_buffer_to_buffer(&self.frame, 0, &self.readback, 0, size);
        let index = self.queue.submit([encoder.finish()]);
        let slice = self.readback.slice(..);
        let (sender, receiver) = mpsc::sync_channel(1);
        slice.map_async(wgpu::MapMode::Read, move |result| {
            let _ = sender.send(result);
        });
        self.device.poll(wgpu::PollType::Wait {
            submission_index: Some(index),
            timeout: Some(Duration::from_secs(2)),
        })?;
        receiver.try_recv().context("missing GPU readback")??;
        pixels.copy_from_slice(&slice.get_mapped_range());
        self.readback.unmap();
        Ok(())
    }
}

pub(super) fn try_apply(mapper: &mut Option<Mapper>, table: &Table, data: &mut [u8]) -> bool {
    // GPU validation errors can panic. Never unwind through a GStreamer pad.
    let result = catch_unwind(AssertUnwindSafe(|| {
        if mapper.is_none() {
            *mapper = Some(Mapper::new(table, data.len())?);
        }
        mapper.as_ref().unwrap().apply(data)
    }));
    matches!(result, Ok(Ok(())))
}

fn validate(transfer: Transfer, count: u32) -> Result<String> {
    let table = Table::new(transfer);
    let mut pixels: Vec<_> = (0..count)
        .flat_map(|x| x.wrapping_mul(0x9e37_79b9).to_le_bytes())
        .collect();
    let mut expected = pixels.clone();
    table.apply(&mut expected);
    let mapper = Mapper::new(&table, pixels.len())?;
    mapper.apply(&mut pixels)?;
    ensure!(pixels == expected, "HDR test pixels do not match");
    Ok(mapper.name)
}

pub(crate) fn available() -> Option<String> {
    catch_unwind(|| validate(Transfer::Pq, 1025)).ok()?.ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hardware_matches_software_for_pq_and_hlg() -> Result<()> {
        if available().is_none() && std::env::var_os("CRAB_TEST_GPU").is_none() {
            eprintln!("optional hardware GPU unavailable");
            return Ok(());
        }
        for transfer in [Transfer::Pq, Transfer::Hlg] {
            eprintln!(
                "verified {} with {transfer:?}",
                validate(transfer, 262_147)?
            );
        }
        Ok(())
    }
}
