//! A fixed ceiling on resident and queued geometry, including frames whose
//! commands have been submitted but not yet completed.
use super::scene::{Key, Mesh, Vertex};
use eframe::wgpu;
use std::{
    collections::{BTreeMap, HashMap},
    num::NonZeroU64,
    ops::Range,
};

const SLAB: u64 = 2 << 20;
const HEADER: u64 = 32;
#[derive(Clone, Copy)]
pub(super) struct Limits {
    pub slab: u64,
    pub resident_slots: usize,
    pub upload_slots: usize,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            slab: SLAB,
            resident_slots: 124, // 248 MiB resident + 8 MiB staging
            upload_slots: 4,
        }
    }
}

struct Slab {
    buffer: wgpu::Buffer,
    origin: wgpu::BindGroup,
    free: Vec<Range<u64>>,
}
#[derive(Clone, Copy)]
pub(super) struct Draw {
    slab: usize,
    offset: u64,
    size: u64,
    instances: u32,
    #[cfg(test)]
    pub strokes: u32,
    pub pass: u8,
}
impl Draw {
    pub fn render<'a>(self, batch: &mut wgpu::RenderPass<'a>, pool: &'a Pool) {
        let slab = &pool.slabs[self.slab];
        let start = self.offset + HEADER;
        let end = start + (self.instances as u64 + 1) * size_of::<Vertex>() as u64;
        batch.set_bind_group(1, &slab.origin, &[self.offset as u32]);
        batch.set_vertex_buffer(0, slab.buffer.slice(start..end));
        batch.set_vertex_buffer(
            1,
            slab.buffer.slice(start + size_of::<Vertex>() as u64..end),
        );
        batch.draw(0..4, 0..self.instances);
    }
}
struct Entry {
    draw: Draw,
    age: u64,
}
struct Stage {
    buffer: wgpu::Buffer,
    end: u64,
    copies: Vec<(u64, usize, u64, u64)>,
    fence: Option<wgpu::SubmissionIndex>,
}
#[derive(Default)]
pub(super) struct Pool {
    pub limits: Limits,
    slabs: Vec<Slab>,
    stages: Vec<Stage>,
    pages: HashMap<Key, Entry>,
    lru: BTreeMap<u64, Key>,
    age: u64,
    submitted_age: u64,
    pub uploaded: u64,
}
impl Pool {
    pub fn contains(&self, key: Key) -> bool {
        self.pages.contains_key(&key) || self.pages.contains_key(&key.finer())
    }
    pub fn get(&mut self, key: Key) -> Option<Draw> {
        // A slightly finer mesh already satisfies this tolerance. Avoid a
        // fresh upload when an orbit oscillates near a detail threshold.
        let key = if self.pages.contains_key(&key) {
            key
        } else {
            key.finer()
        };
        let e = self.pages.get_mut(&key)?;
        self.lru.remove(&e.age);
        self.age += 1;
        e.age = self.age;
        self.lru.insert(self.age, key);
        Some(e.draw)
    }

    fn alloc(
        &mut self,
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        size: u64,
    ) -> Option<(usize, u64)> {
        loop {
            for (i, s) in self.slabs.iter_mut().enumerate() {
                if let Some(j) = s.free.iter().position(|r| r.end - r.start >= size) {
                    let offset = s.free[j].start;
                    s.free[j].start += size;
                    if s.free[j].is_empty() {
                        s.free.remove(j);
                    }
                    return Some((i, offset));
                }
            }
            if self.slabs.len() < self.limits.resident_slots {
                assert!(size <= self.limits.slab);
                let buffer = device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("toolpath page arena"),
                    size: self.limits.slab,
                    usage: wgpu::BufferUsages::VERTEX
                        | wgpu::BufferUsages::UNIFORM
                        | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                });
                let origin = device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: None,
                    layout,
                    entries: &[wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                            buffer: &buffer,
                            offset: 0,
                            size: NonZeroU64::new(HEADER),
                        }),
                    }],
                });
                self.slabs.push(Slab {
                    buffer,
                    origin,
                    free: std::iter::once(0..self.limits.slab).collect(),
                });
                continue;
            }
            let (&age, &key) = self.lru.first_key_value()?;
            if age > self.submitted_age {
                return None;
            }
            self.lru.remove(&age);
            let d = self.pages.remove(&key).unwrap().draw;
            let free = &mut self.slabs[d.slab].free;
            let mut r = d.offset..d.offset + d.size;
            let i = free.partition_point(|v| v.end < r.start);
            while i < free.len() && free[i].start <= r.end {
                let v = free.remove(i);
                r.start = r.start.min(v.start);
                r.end = r.end.max(v.end);
            }
            free.insert(i, r);
        }
    }

    fn stage(&mut self, device: &wgpu::Device, bytes: u64) -> Option<usize> {
        if let Some(i) = self
            .stages
            .iter()
            .position(|s| s.fence.is_none() && s.end + bytes <= self.limits.slab)
        {
            return Some(i);
        }
        if self.stages.len() < self.limits.upload_slots {
            let buffer = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("toolpath upload arena"),
                size: self.limits.slab,
                usage: wgpu::BufferUsages::MAP_WRITE | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: true,
            });
            self.stages.push(Stage {
                buffer,
                end: 0,
                copies: Vec::new(),
                fence: None,
            });
            return Some(self.stages.len() - 1);
        }
        let i = self.stages.iter().position(|s| s.fence.is_some())?;
        let s = &mut self.stages[i];
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        s.buffer
            .slice(..)
            .map_async(wgpu::MapMode::Write, move |r| {
                let _ = tx.send(r);
            });
        device.poll(wgpu::Maintain::WaitForSubmissionIndex(
            s.fence.take().unwrap(),
        ));
        rx.recv().unwrap().expect("toolpath staging buffer map");
        s.end = 0;
        Some(i)
    }

    pub fn copy(&mut self, encoder: &mut wgpu::CommandEncoder) {
        for s in &mut self.stages {
            if !s.copies.is_empty() {
                s.buffer.unmap();
                for &(src, slab, dst, n) in &s.copies {
                    encoder.copy_buffer_to_buffer(&s.buffer, src, &self.slabs[slab].buffer, dst, n);
                }
            }
        }
    }
    pub fn submitted(&mut self, index: wgpu::SubmissionIndex) {
        self.submitted_age = self.age;
        for s in &mut self.stages {
            if !s.copies.is_empty() {
                s.copies.clear();
                s.fence = Some(index.clone());
            }
        }
    }
    #[cfg(test)]
    pub fn allocated_bytes(&self) -> u64 {
        (self.stages.len() + self.slabs.len()) as u64 * self.limits.slab
    }

    pub fn insert(
        &mut self,
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        key: Key,
        origin: [f64; 3],
        mesh: &Mesh,
    ) -> Option<Draw> {
        let data = bytemuck::cast_slice::<Vertex, u8>(&mesh.vertices);
        let bytes = HEADER + data.len() as u64;
        let align = u64::from(device.limits().min_uniform_buffer_offset_alignment).max(4);
        let size = bytes.next_multiple_of(align);
        let stage = self.stage(device, bytes)?;
        let (slab, offset) = self.alloc(device, layout, size)?;
        let hi = origin.map(|v| v as f32);
        let lo = std::array::from_fn::<_, 3, _>(|i| (origin[i] - f64::from(hi[i])) as f32);
        let header = [hi[0], hi[1], hi[2], 0., lo[0], lo[1], lo[2], 0.];
        let s = &mut self.stages[stage];
        let src = s.end;
        let mut mapped = s.buffer.slice(src..src + bytes).get_mapped_range_mut();
        let (h, v) = mapped.split_at_mut(HEADER as usize);
        h.copy_from_slice(bytemuck::cast_slice(&header));
        v.copy_from_slice(data);
        drop(mapped);
        s.end = (src + bytes).next_multiple_of(wgpu::MAP_ALIGNMENT);
        s.copies.push((src, slab, offset, bytes));
        self.uploaded += bytes;
        let draw = Draw {
            slab,
            offset,
            size,
            instances: mesh.vertices.len() as u32 - 1,
            #[cfg(test)]
            strokes: mesh.strokes,
            pass: key.pass,
        };
        self.age += 1;
        self.pages.insert(
            key,
            Entry {
                draw,
                age: self.age,
            },
        );
        self.lru.insert(self.age, key);
        Some(draw)
    }
}
