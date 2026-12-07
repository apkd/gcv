//! Geometry sinks for the modal interpreter. Owned prints retain source moves;
//! renderers request just the chord ranges needed for their output.
use crate::types::{Bounds, Diagnostic, ExtrusionType, LayerTable, Segment};
mod preview;
pub(crate) use preview::{PreviewLine, PreviewPaths};
mod detailed;
pub(crate) use detailed::MoveSpan;
pub use detailed::{DetailedLayers, DetailedPrint};
pub(crate) mod motion;
use motion::ArcMotion;

#[derive(Clone, Copy)]
pub(crate) enum ArcLayers {
    Flat,
    Each,
    /// Actual group height at the first drawable chord. It can differ
    /// bitwise from the chord endpoint when the parser applies its Z epsilon.
    Mixed(f64),
}

// Both consumers use the same modal interpreter and logical segment limits.
// The PNG exporter can retain planar arcs until the projection is known.
pub(crate) trait Geometry: Send {
    /// Conservative per-record allowances for unverified worker output,
    /// including endpoint/settings vectors and their growth slack.
    fn speculative_bytes(_travel: bool, arc: bool) -> usize {
        if arc { 384 } else { 256 }
    }
    const NEEDS_FLOW: bool;
    const ORDERED: bool = false;
    const SOURCE_ARCS: bool = false;
    fn reserve_segment(&mut self) -> bool {
        true
    }
    fn segment(&mut self, segment: Segment);
    fn end_layer(&mut self, z: f64);
    fn append_section(&mut self, part: Self);
    /// Retain the source curve when all its logical chords are representable.
    /// A regular helix closes one Z group after each interior chord.
    fn source_arc(
        &mut self,
        _arc: ArcMotion,
        _first: Segment,
        _flow_numerator: f64,
        _layers: ArcLayers,
    ) -> bool {
        false
    }
    fn store_arc(
        &mut self,
        _arc: FeatureArc,
        _start: [f64; 3],
        _end: [f64; 3],
        _feature: ExtrusionType,
        _travel: bool,
    ) -> bool {
        false
    }
}

impl Geometry for LayerTable {
    const NEEDS_FLOW: bool = true;
    // A caller asking for contiguous Segment slices already pays for the
    // whole array. Do not speculatively allocate more full-sized sections.
    const ORDERED: bool = true;
    fn reserve_segment(&mut self) -> bool {
        self.try_reserve_segment()
    }
    fn segment(&mut self, segment: Segment) {
        self.push(segment);
    }
    fn end_layer(&mut self, z: f64) {
        self.finish(z);
    }
    fn append_section(&mut self, part: Self) {
        self.append(part);
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) struct FeatureArc {
    pub motion: ArcMotion,
    pub end_error: f64,
}
impl FeatureArc {
    // Input angles come from atan2 or the four cardinal directions. Most
    // differences already lie within one turn and need no division.
    pub fn phase(delta: f64) -> f64 {
        use std::f64::consts::TAU;
        if delta.abs() < TAU {
            if delta < 0. { delta + TAU } else { delta }
        } else {
            delta.rem_euclid(TAU)
        }
    }

    /// Extend endpoint bounds over the swept circle in its active plane.
    /// Along the third axis a helix stays between the two supplied endpoints.
    pub fn include_curve(self, bounds: &mut Bounds, start: [f64; 3], end: [f64; 3]) {
        use std::f64::consts::TAU;
        let a = self.motion;
        let axes = a.plane.map(usize::from);
        if (0..2).all(|i| {
            a.center[i] - a.radius >= bounds.min[axes[i]]
                && a.center[i] + a.radius <= bounds.max[axes[i]]
        }) {
            return;
        }
        // A corrected endpoint lies within `end_error` of its position on
        // the circle. When that neighborhood is already inside the bounds,
        // the endpoints and cardinal extrema cover the preceding chord.
        // Avoid replaying an arc anchor for every nearly-straight slicer arc.
        if self.end_error > 0.0
            && a.sweep.abs() < TAU
            && (0..2).any(|i| {
                let axis = axes[i];
                let slack = self.end_error + (a.center[i].abs() + a.radius) * 128. * f64::EPSILON;
                end[axis] - slack < bounds.min[axis] || end[axis] + slack > bounds.max[axis]
            })
        {
            bounds.include(a.point(start, end, a.steps - 1));
        }
        for (i, positive, angle) in [
            (0, true, 0.),
            (1, true, TAU * 0.25),
            (0, false, TAU * 0.5),
            (1, false, TAU * 0.75),
        ] {
            let axis = axes[i];
            let value = a.center[i] + if positive { a.radius } else { -a.radius };
            if (positive && value > bounds.max[axis] || !positive && value < bounds.min[axis])
                && Self::phase((angle - a.angle) * a.sweep.signum()) <= a.sweep.abs()
            {
                if positive {
                    bounds.max[axis] = value
                } else {
                    bounds.min[axis] = value
                }
            }
        }
    }
}

pub(crate) struct Stroke {
    pub feature: ExtrusionType,
    pub arc: Option<std::num::NonZeroU16>,
}
pub(crate) struct FeaturePaths {
    pub batches: Vec<StrokeBatch>,
    pub counts: [usize; 14],
}
#[derive(Default)]
pub(crate) struct StrokeBatch {
    pub strokes: Vec<Stroke>,
    pub arcs: Vec<FeatureArc>,
    vertices: Vertices,
}
// XY changes on most moves. Keep a single exact height for each planar
// block; expand just that block if a Z hop or a helical move changes it.
#[derive(Default)]
struct Vertices {
    xy: Vec<[f64; 2]>,
    blocks: Vec<HeightBlock>,
    z: Vec<f64>,
    last: [f64; 3],
    // Each word holds the number of preceding breaks plus the next 32
    // source-move break bits. A fully connected chain needs no index.
    breaks: Vec<u64>,
    gaps: u32,
}
struct HeightBlock {
    first: u32,
    // Zero for a flat block; otherwise use the vertex's slot in the block.
    mask: u32,
}
impl Vertices {
    const BLOCK: usize = 64;
    fn connected(&self, start: [f64; 3]) -> bool {
        !self.xy.is_empty() && self.last.map(f64::to_bits) == start.map(f64::to_bits)
    }
    /// Two slots for a break, one for a shared start. Only the penultimate
    /// slot needs a coordinate comparison to decide whether to start a page.
    fn full_for(&self, start: [f64; 3], limit: usize) -> bool {
        self.xy.len() >= limit || (self.xy.len() + 1 == limit && !self.connected(start))
    }
    fn vertex(&self, source: usize) -> u32 {
        let gaps = self.breaks.get(source / 32).map_or(self.gaps, |&word| {
            ((word >> 32) as u32) + ((word as u32) & (u32::MAX >> (31 - source % 32))).count_ones()
        });
        source as u32 + gaps
    }
    fn endpoints(&self, vertex: u32) -> [[f64; 3]; 2] {
        let i = vertex as usize;
        let &[a, b] = self.xy[i..].first_chunk().unwrap();
        let block = &self.blocks[i / Self::BLOCK];
        let slot = vertex % Self::BLOCK as u32;
        let first = (block.first + (slot & block.mask)) as usize;
        // Mixed blocks store every Z. A flat block advances only when the
        // second endpoint starts the next block.
        let next = first + usize::from((slot | block.mask) == Self::BLOCK as u32 - 1);
        [[a[0], a[1], self.z[first]], [b[0], b[1], self.z[next]]]
    }
    fn point(&mut self, [x, y, z]: [f64; 3]) {
        let slot = self.xy.len() % Self::BLOCK;
        if slot == 0 {
            self.blocks.push(HeightBlock {
                first: self.z.len() as u32,
                mask: 0,
            });
            self.z.push(z);
        } else {
            let b = self.blocks.last_mut().unwrap();
            if b.mask != 0 {
                self.z.push(z);
            } else if self.z[b.first as usize].to_bits() != z.to_bits() {
                self.z
                    .resize(b.first as usize + slot, self.z[b.first as usize]);
                b.mask = Self::BLOCK as u32 - 1;
                self.z.push(z);
            }
        }
        self.xy.push([x, y]);
    }
    fn push(&mut self, source: usize, start: [f64; 3], end: [f64; 3]) {
        if !self.connected(start) {
            if source != 0 {
                let block = source / 32;
                if block >= self.breaks.len() {
                    self.breaks.resize(block + 1, u64::from(self.gaps) << 32);
                }
                self.breaks[block] |= 1 << (source % 32);
                self.gaps += 1;
            }
            self.point(start);
        }
        self.point(end);
        self.last = end;
    }
}
impl StrokeBatch {
    pub fn vertex(&self, stroke: &Stroke) -> u16 {
        let source = self
            .strokes
            .element_offset(stroke)
            .expect("stroke belongs to its batch");
        self.vertices.vertex(source) as u16
    }
    pub fn endpoints(&self, vertex: u16) -> [[f64; 3]; 2] {
        self.vertices.endpoints(vertex.into())
    }
    pub fn push(
        &mut self,
        start: [f64; 3],
        end: [f64; 3],
        feature: ExtrusionType,
        arc: Option<std::num::NonZeroU16>,
    ) {
        self.vertices.push(self.strokes.len(), start, end);
        self.strokes.push(Stroke { feature, arc });
    }
}
impl Default for FeaturePaths {
    fn default() -> Self {
        Self {
            batches: vec![StrokeBatch::default()],
            counts: [0; 14],
        }
    }
}
impl FeaturePaths {
    fn batch(&mut self, start: [f64; 3]) -> &mut StrokeBatch {
        // A connected run of n strokes needs n+1 endpoints. Split by
        // endpoint capacity so one extra point never doubles the XY array.
        if self
            .batches
            .last()
            .unwrap()
            .vertices
            .full_for(start, 1 << 15)
        {
            self.batches.push(StrokeBatch::default());
        }
        self.batches.last_mut().unwrap()
    }
    pub fn chunks(&self) -> impl Iterator<Item = (&StrokeBatch, &[Stroke])> {
        self.batches
            .iter()
            .flat_map(|b| b.strokes.chunks(4096).map(move |s| (b, s)))
    }
}
impl Geometry for FeaturePaths {
    fn speculative_bytes(travel: bool, arc: bool) -> usize {
        if travel {
            0
        } else if arc {
            256
        } else {
            128
        }
    }
    const NEEDS_FLOW: bool = false;
    const SOURCE_ARCS: bool = true;
    fn end_layer(&mut self, _: f64) {}
    fn append_section(&mut self, part: Self) {
        self.batches.extend(part.batches);
        for (total, n) in self.counts.iter_mut().zip(part.counts) {
            *total += n;
        }
    }
    fn segment(&mut self, s: Segment) {
        if !s.is_travel {
            self.counts[s.extrusion_type as usize] += 1;
            self.batch(s.start)
                .push(s.start, s.end, s.extrusion_type, None);
        }
    }
    fn store_arc(
        &mut self,
        arc: FeatureArc,
        start: [f64; 3],
        end: [f64; 3],
        feature: ExtrusionType,
        travel: bool,
    ) -> bool {
        if !travel {
            self.counts[feature as usize] += arc.motion.steps as usize;
            let batch = self.batch(start);
            batch.arcs.push(arc);
            batch.push(
                start,
                end,
                feature,
                std::num::NonZeroU16::new(batch.arcs.len() as u16),
            );
        }
        true
    }
    fn source_arc(&mut self, a: ArcMotion, s: Segment, _: f64, _: ArcLayers) -> bool {
        if !s.is_travel {
            let [u, v, _] = a.plane.map(usize::from);
            let end_radius = (s.end[u] - a.center[0]).hypot(s.end[v] - a.center[1]);
            self.store_arc(
                FeatureArc {
                    motion: a,
                    end_error: (a.radius - end_radius).abs(),
                },
                s.start,
                s.end,
                s.extrusion_type,
                false,
            );
        }
        true
    }
}

pub(crate) struct Print<G> {
    pub geometry: G,
    pub bounds: Bounds,
    pub bed: [f64; 2],
    pub max_z: f64,
    pub diagnostics: Vec<Diagnostic>,
    pub layers: usize,
    pub segments: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feature_geometry_size_is_independent_of_helix_subdivisions() {
        let parse = |turns| {
            crate::parser::parse_features(
                &format!("M83\nG0 X100 Y100\n;TYPE:Perimeter\nG2 I10 P{turns} Z0.000001 E100"),
                None,
            )
            .unwrap()
        };
        let bytes = |g: &FeaturePaths| {
            g.batches
                .iter()
                .map(|b| {
                    b.vertices.xy.capacity() * size_of::<[f64; 2]>()
                        + b.vertices.z.capacity() * size_of::<f64>()
                        + b.vertices.blocks.capacity() * size_of::<HeightBlock>()
                        + b.vertices.breaks.capacity() * size_of::<u64>()
                        + b.strokes.capacity() * size_of::<Stroke>()
                        + b.arcs.capacity() * size_of::<FeatureArc>()
                })
                .sum::<usize>()
        };
        let short = parse(1);
        let long = parse(256);
        assert!(long.segments > 100 * short.segments);
        assert!(bytes(&long.geometry) <= 2 * bytes(&short.geometry));
        assert_eq!(
            long.geometry.counts.iter().sum::<usize>() + 1,
            long.segments
        );
    }

    #[test]
    fn large_disconnected_and_helical_paths_preserve_their_endpoints() {
        let mut paths = FeaturePaths::default();
        let points = |i: usize| {
            let x = i as f64 * 2.;
            let z = match i % 341 {
                0..=99 => -0.,
                100..=220 => 0.,
                n => n as f64 / 13.,
            };
            let end_z = if i % 341 > 220 && i.is_multiple_of(7) {
                -z
            } else {
                z
            };
            [[x, 1., z], [x + 1., -3., end_z]]
        };
        for i in 0..80_000 {
            let [start, end] = points(i);
            paths.segment(Segment {
                start,
                end,
                extrusion_type: ExtrusionType::Perimeter,
                layer_index: 0,
                is_travel: false,
                feedrate: 0.,
                fan_speed: 0.,
                temperature: 0.,
                volumetric_flow: 0.,
            });
        }
        let bits = |p: [[f64; 3]; 2]| p.map(|v| v.map(f64::to_bits));
        let actual = paths
            .chunks()
            .flat_map(|(b, strokes)| strokes.iter().map(|s| bits(b.endpoints(b.vertex(s)))));
        assert!(actual.eq((0..80_000).map(|i| bits(points(i)))));
    }
}
