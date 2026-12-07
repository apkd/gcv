//! Source moves, not tessellated chords. Connected moves share endpoints;
//! only breaks, curves and changes of settings need individual indices.
use super::{
    ArcLayers, Geometry, Vertices,
    motion::{ArcGroup, ArcMotion},
};
use crate::types::{ExtrusionType, Segment, ToolpathData};
use std::ops::Range;

pub type DetailedPrint = ToolpathData<DetailedLayers>;
const POINTS: usize = 4096;
const CHUNK_CHORDS: usize = 32768;

struct Setting {
    at: u16,
    feature: ExtrusionType,
    travel: bool,
    values: [u64; 3],
}

struct Curve {
    source: u16,
    first: u32,
    shape: ArcMotion,
    grouping: Grouping,
}

#[derive(Clone, Copy, PartialEq)]
enum Grouping {
    Flat,
    Each,
    Mixed,
}

#[derive(Default)]
struct Page {
    first: usize,
    count: u32,
    sources: u16,
    points: Vertices,
    settings: Vec<Setting>,
    curves: Vec<Curve>,
    // Literal flow for straight moves, numerator of canonical flow for arcs.
    flow: Vec<f64>,
    // Can occur only when importing caller-edited public segments.
    layer_overrides: Vec<(u16, usize)>,
}

fn bytes<T>(v: &Vec<T>) -> usize {
    v.capacity() * size_of::<T>()
}

impl Page {
    fn allocated_bytes(&self) -> usize {
        bytes(&self.points.xy)
            + bytes(&self.points.z)
            + bytes(&self.points.blocks)
            + bytes(&self.points.breaks)
            + bytes(&self.settings)
            + bytes(&self.curves)
            + bytes(&self.flow)
            + bytes(&self.layer_overrides)
    }

    fn seal(&mut self) {
        self.settings.shrink_to_fit();
        self.curves.shrink_to_fit();
        self.points.breaks.shrink_to_fit();
        self.points.xy.shrink_to_fit();
        self.points.z.shrink_to_fit();
        self.points.blocks.shrink_to_fit();
        self.flow.shrink_to_fit();
    }

    fn push(&mut self, s: &Segment, flow: f64, shape: Option<(ArcMotion, Grouping)>) {
        let source = self.sources;
        self.points.push(source as usize, s.start, s.end);
        if !self.flow.is_empty() || flow.to_bits() != 0 {
            if self.flow.is_empty() {
                self.flow.resize(source as usize, 0.)
            }
            self.flow.push(flow);
        }
        self.sources += 1;
        let values = [s.feedrate, s.fan_speed, s.temperature].map(f64::to_bits);
        if self.settings.last().is_none_or(|v| {
            v.feature != s.extrusion_type || v.travel != s.is_travel || v.values != values
        }) {
            self.settings.push(Setting {
                at: source,
                feature: s.extrusion_type,
                travel: s.is_travel,
                values,
            });
        }
        if let Some((shape, grouping)) = shape {
            self.curves.push(Curve {
                source,
                first: self.count,
                shape,
                grouping,
            });
            self.count += shape.steps;
        } else {
            self.count += 1;
        }
    }

    /// Return the source move, its canonical first index, and its curve-table cursor.
    fn locate(&self, raw: u32) -> (usize, u32, usize) {
        let next = self.curves.partition_point(|c| c.first <= raw);
        if next == 0 {
            return (raw as usize, raw, 0);
        }
        let c = &self.curves[next - 1];
        let end = c.first + c.shape.steps;
        if raw < end {
            (c.source as usize, c.first, next - 1)
        } else {
            (c.source as usize + 1 + (raw - end) as usize, raw, next)
        }
    }

    fn points(&self, src: usize) -> [[f64; 3]; 2] {
        self.points.endpoints(self.points.vertex(src))
    }

    fn endpoints(&self, raw: u32) -> [[f64; 3]; 2] {
        let (s, first, ci) = self.locate(raw);
        let p = self.points(s);
        if let Some(c) = self.curves.get(ci).filter(|c| c.source as usize == s) {
            let i = raw - first;
            let (a, b) = c.shape.chords(p[0], p[1], i..i + 1).next().unwrap();
            [a, b]
        } else {
            p
        }
    }
}

#[derive(Clone, Copy)]
enum Height {
    Value(f64),
    // Each group ends at its one final chord's Z (regular helical spans).
    Endpoint,
}

#[derive(Clone, Copy)]
struct LayerRun {
    layers: usize,
    chords: usize,
    height: Height,
}

#[derive(Default)]
struct LayerIndex {
    runs: Vec<LayerRun>,
}

impl LayerIndex {
    fn len(&self) -> usize {
        self.runs.last().map_or(0, |r| r.layers)
    }
    fn add(&mut self, z: f64, end: usize) {
        let layers = self.len() + 1;
        if let Some(last) = self.runs.last_mut()
            && last.chords == end
            && matches!(last.height, Height::Value(old) if old.to_bits()==z.to_bits())
        {
            last.layers = layers;
        } else {
            self.runs.push(LayerRun {
                layers,
                chords: end,
                height: Height::Value(z),
            });
        }
    }
    fn ramp(&mut self, n: usize, end: usize) {
        if n != 0 {
            let layers = self.len() + n;
            self.runs.push(LayerRun {
                layers,
                chords: end,
                height: Height::Endpoint,
            });
        }
    }
    fn end(&self, i: usize) -> (Height, usize) {
        let r = self.runs[self.runs.partition_point(|r| r.layers <= i)];
        let end = match r.height {
            Height::Value(_) => r.chords,
            Height::Endpoint => r.chords - (r.layers - 1 - i),
        };
        (r.height, end)
    }
    fn start(&self, i: usize) -> usize {
        let n = i.min(self.len());
        if n == 0 { 0 } else { self.end(n - 1).1 }
    }
    fn layer(&self, raw: usize, ri: usize) -> usize {
        let prev = if ri == 0 { 0 } else { self.runs[ri - 1].layers };
        self.runs.get(ri).map_or(prev, |r| match r.height {
            Height::Value(_) => prev,
            Height::Endpoint => prev.max(r.layers.saturating_sub(r.chords - raw)),
        })
    }
}

/// A selected part of a source move. Indices in `range` are relative to its
/// commanded start, even when a selection or a GPU page cuts through an arc.
#[derive(Clone)]
pub(crate) struct MoveSpan<'a> {
    pub first: usize,
    pub start: [f64; 3],
    pub end: [f64; 3],
    pub arc: Option<ArcMotion>,
    pub range: Range<u32>,
    pub feature: ExtrusionType,
    pub travel: bool,
    setting: &'a Setting,
    flow: f64,
    layer: usize,
    rising: bool,
    mixed: Option<&'a LayerIndex>,
}

impl<'a> MoveSpan<'a> {
    pub fn endpoints(&self) -> impl ExactSizeIterator<Item = ([f64; 3], [f64; 3])> + use<> {
        let points = self
            .arc
            .map(|a| a.chords(self.start, self.end, self.range.clone()))
            .into_iter()
            .flatten()
            .chain(self.arc.is_none().then_some((self.start, self.end)));
        Exact(points, self.range.len())
    }
    fn make(&self, i: u32, a: [f64; 3], b: [f64; 3]) -> Segment {
        let [feedrate, fan_speed, temperature] = self.setting.values.map(f64::from_bits);
        let mut s = Segment {
            start: a,
            end: b,
            feedrate,
            fan_speed,
            temperature,
            extrusion_type: self.feature,
            is_travel: self.travel,
            layer_index: if let Some(layers) = self.mixed {
                let raw = self.first + i as usize;
                layers.layer(raw, layers.runs.partition_point(|r| r.chords <= raw))
            } else {
                self.layer + if self.rising { i as usize } else { 0 }
            },
            volumetric_flow: self.flow,
        };
        if self.arc.is_some() && self.flow != 0. {
            s.volumetric_flow = self.flow / (s.length() * 60.);
        }
        s
    }
    pub fn segment(&self, i: u32) -> Segment {
        let (a, b) = self.arc.map_or((self.start, self.end), |arc| {
            arc.chords(self.start, self.end, i..i + 1).next().unwrap()
        });
        self.make(i, a, b)
    }
    pub fn segments(&self) -> impl ExactSizeIterator<Item = Segment> + 'a + use<'a> {
        Exact(self.clone().into_segments(), self.range.len())
    }
}

struct Exact<I>(I, usize);
impl<I: Iterator> Iterator for Exact<I> {
    type Item = I::Item;
    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().inspect(|_| self.1 -= 1)
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.1, Some(self.1))
    }
}
impl<I: Iterator> ExactSizeIterator for Exact<I> {}

#[derive(Clone, Copy)]
pub(crate) struct Chunk<'a> {
    page: &'a Page,
    layers: &'a LayerIndex,
    lo: usize,
    hi: usize,
}
impl<'a> Chunk<'a> {
    pub fn raw_range(self) -> Range<usize> {
        self.lo..self.hi
    }
    pub fn slice(self, r: Range<usize>) -> Self {
        let lo = r.start.clamp(self.lo, self.hi);
        Self {
            lo,
            hi: r.end.clamp(lo, self.hi),
            ..self
        }
    }
    pub fn moves(self) -> impl Iterator<Item = MoveSpan<'a>> + 'a {
        let b = self.page;
        let (mut src, first, mut ci) = b.locate((self.lo - b.first) as u32);
        let mut raw = b.first + first as usize;
        let mut si = b.settings.partition_point(|v| v.at as usize <= src) - 1;
        let mut ri = self.layers.runs.partition_point(|r| r.chords <= raw);
        std::iter::from_fn(move || {
            if self.lo == self.hi || raw >= self.hi {
                return None;
            }
            while b.settings.get(si + 1).is_some_and(|s| s.at as usize <= src) {
                si += 1;
            }
            while self.layers.runs.get(ri).is_some_and(|r| r.chords <= raw) {
                ri += 1;
            }
            let [start, end] = b.points(src);
            let setting = &b.settings[si];
            let curve = b.curves.get(ci).filter(|c| c.source as usize == src);
            let arc = curve.map(|c| c.shape);
            let n = arc.map_or(1, |a| a.steps);
            let override_layer = if b.layer_overrides.is_empty() {
                None
            } else {
                b.layer_overrides
                    .binary_search_by_key(&(src as u16), |p| p.0)
                    .ok()
                    .map(|j| b.layer_overrides[j].1)
            };
            let span = MoveSpan {
                first: raw,
                start,
                end,
                arc,
                range: self.lo.saturating_sub(raw) as u32..(self.hi - raw).min(n as usize) as u32,
                feature: setting.feature,
                travel: setting.travel,
                setting,
                flow: b.flow.get(src).copied().unwrap_or(0.),
                layer: override_layer.unwrap_or_else(|| self.layers.layer(raw, ri)),
                rising: curve.is_some_and(|c| c.grouping == Grouping::Each),
                mixed: curve
                    .filter(|c| c.grouping == Grouping::Mixed)
                    .map(|_| self.layers),
            };
            ci += usize::from(curve.is_some());
            src += 1;
            raw += n as usize;
            Some(span)
        })
    }
    pub fn segments(self) -> impl ExactSizeIterator<Item = Segment> + 'a {
        Exact(
            self.moves().flat_map(|m| m.into_segments()),
            self.hi - self.lo,
        )
    }
}

impl<'a> MoveSpan<'a> {
    fn into_segments(self) -> impl Iterator<Item = Segment> + 'a {
        let points = self.endpoints();
        let from = self.range.start;
        points
            .enumerate()
            .map(move |(n, (a, b))| self.make(from + n as u32, a, b))
    }
}

#[derive(Default)]
pub struct DetailedLayers {
    pages: Vec<Page>,
    groups: LayerIndex,
    len: usize,
}

impl DetailedLayers {
    /// Number of Z groups, including empty groups.
    pub fn len(&self) -> usize {
        self.groups.len()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Number of nonempty canonical chords, before any rendering simplification.
    pub fn segment_count(&self) -> usize {
        self.len
    }
    /// Owned capacities, including all page, sparse-setting and group indices.
    pub fn allocated_bytes(&self) -> usize {
        bytes(&self.pages)
            + bytes(&self.groups.runs)
            + self.pages.iter().map(Page::allocated_bytes).sum::<usize>()
    }
    pub fn layer_range(&self, r: Range<usize>) -> Range<usize> {
        if self.groups.len() == 0 {
            return 0..0;
        }
        self.groups.start(r.start)..self.groups.start(r.end)
    }
    pub fn height(&self, i: usize) -> Option<f64> {
        if i >= self.groups.len() {
            return None;
        }
        let (height, end) = self.groups.end(i);
        Some(match height {
            Height::Value(z) => z,
            Height::Endpoint => self.endpoints(std::iter::once(end - 1)).next().unwrap()[1][2],
        })
    }
    pub fn layer_ranges(&self) -> impl ExactSizeIterator<Item = (f64, Range<usize>)> + '_ {
        (0..self.groups.len()).map(|i| (self.height(i).unwrap(), self.layer_range(i..i + 1)))
    }
    pub(crate) fn page(&self, i: usize) -> Chunk<'_> {
        let p = &self.pages[i];
        Chunk {
            page: p,
            layers: &self.groups,
            lo: p.first,
            hi: p.first + p.count as usize,
        }
    }
    pub(crate) fn raw_chunks(&self, raw: Range<usize>) -> impl Iterator<Item = Chunk<'_>> {
        let end = self.pages.partition_point(|b| b.first < raw.end);
        let start = self.pages[..end].partition_point(|b| b.first + b.count as usize <= raw.start);
        (start..end).flat_map(move |i| {
            let p = self.page(i).slice(raw.clone());
            (p.lo..p.hi)
                .step_by(CHUNK_CHORDS)
                .map(move |lo| p.slice(lo..lo.saturating_add(CHUNK_CHORDS)))
        })
    }
    #[cfg(test)]
    pub(crate) fn chunks(&self, layers: Range<usize>) -> impl Iterator<Item = Chunk<'_>> {
        self.raw_chunks(self.layer_range(layers))
    }
    pub(crate) fn endpoints(
        &self,
        indices: impl Iterator<Item = usize>,
    ) -> impl Iterator<Item = [[f64; 3]; 2]> {
        let mut page: Option<&Page> = None;
        indices.map(move |i| {
            let p = match page {
                Some(p) if (p.first..p.first + p.count as usize).contains(&i) => p,
                _ => &self.pages[self.pages.partition_point(|b| b.first <= i) - 1],
            };
            page = Some(p);
            p.endpoints((i - p.first) as u32)
        })
    }
    pub fn segments(&self) -> impl Iterator<Item = Segment> + '_ {
        self.raw_chunks(0..self.len).flat_map(Chunk::segments)
    }
    fn push(&mut self, s: &Segment, flow: f64, arc: Option<(ArcMotion, Grouping)>) {
        let steps = arc.map_or(1, |(a, _)| a.steps);
        if self.pages.last().is_none_or(|p| {
            p.points.full_for(s.start, POINTS) || p.count.checked_add(steps).is_none()
        }) {
            if let Some(p) = self.pages.last_mut() {
                p.seal()
            }
            self.pages.push(Page {
                first: self.len,
                ..Page::default()
            });
        }
        let p = self.pages.last_mut().unwrap();
        if s.layer_index != self.groups.len() {
            p.layer_overrides.push((p.sources, s.layer_index));
        }
        p.push(s, flow, arc);
        self.len += steps as usize;
    }
    pub(super) fn skip_empty_groups(&mut self, n: usize) {
        if n == 0 {
            return;
        }
        self.groups.add(0., self.len);
        self.groups.runs.last_mut().unwrap().layers += n - 1;
    }
}

impl DetailedPrint {
    pub fn total_layers(&self) -> usize {
        self.layers.len()
    }
    pub fn total_segments(&self) -> usize {
        self.layers.segment_count()
    }
    pub fn segments(&self) -> impl Iterator<Item = Segment> + '_ {
        self.layers.segments()
    }
}
impl Geometry for DetailedLayers {
    const NEEDS_FLOW: bool = true;
    const SOURCE_ARCS: bool = true;
    fn segment(&mut self, s: Segment) {
        self.push(&s, s.volumetric_flow, None)
    }
    fn source_arc(&mut self, arc: ArcMotion, s: Segment, flow: f64, layers: ArcLayers) -> bool {
        let grouping = match layers {
            ArcLayers::Flat => Grouping::Flat,
            ArcLayers::Each => Grouping::Each,
            ArcLayers::Mixed(_) => Grouping::Mixed,
        };
        let base = self.len;
        self.push(&s, flow, Some((arc, grouping)));
        match layers {
            ArcLayers::Flat => {}
            ArcLayers::Each => self.groups.ramp((arc.steps - 1) as usize, self.len - 1),
            ArcLayers::Mixed(z) => {
                for g in arc.group_runs(s.start, s.end, z) {
                    match g {
                        ArcGroup::Endpoints { first, count } => self
                            .groups
                            .ramp(count as usize, base + (first + count - 1) as usize),
                        ArcGroup::Explicit { end, z } => self.groups.add(z, base + end as usize),
                    }
                }
            }
        }
        true
    }
    fn end_layer(&mut self, z: f64) {
        self.groups.add(z, self.len);
    }
    fn append_section(&mut self, mut part: Self) {
        let base = self.groups.len();
        if let Some(p) = self.pages.last_mut() {
            p.seal()
        }
        if let Some(p) = part.pages.last_mut() {
            p.seal()
        }
        self.pages.extend(part.pages.into_iter().map(|mut p| {
            p.first += self.len;
            p
        }));
        self.groups
            .runs
            .extend(part.groups.runs.into_iter().map(|mut r| {
                r.layers += base;
                r.chords += self.len;
                r
            }));
        self.len += part.len;
    }
}

#[cfg(feature = "gui")]
impl From<ToolpathData> for DetailedPrint {
    fn from(data: ToolpathData) -> Self {
        let mut layers = DetailedLayers::default();
        for layer in data.layers.iter() {
            for s in layer.segments {
                layers.segment(s.clone());
            }
            layers.end_layer(layer.z_height);
        }
        Self {
            layers,
            bed_x: data.bed_x,
            bed_y: data.bed_y,
            max_z: data.max_z,
            bounds: data.bounds,
            diagnostics: data.diagnostics,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::{parse_compact, parse_gcode};

    #[test]
    fn discontinuities_and_clipped_helix_match_materialized_chords() {
        let text =
            "M83\nG1 X12 F800\nG92 X200\nG1 X210 E1\nG3 I-10 P4 Z10 E19\nG92 Y-30\nG1 X0 Y5 E1";
        let source = parse_compact(text, None).unwrap();
        let reference = parse_gcode(text).unwrap();
        assert_eq!(source.total_layers(), reference.total_layers());
        assert!(source.segments().eq(reference.segments().cloned()));
        for layer in [2, 17, source.total_layers() / 2, source.total_layers() - 3] {
            let groups = layer..(layer + 3).min(source.total_layers());
            assert_eq!(
                source.layers.height(layer).unwrap().to_bits(),
                reference.layers.get(layer).unwrap().z_height.to_bits()
            );
            let expected = reference.layers.range(groups.clone());
            let chunks = source.layers.chunks(groups.clone());
            assert!(
                chunks
                    .flat_map(Chunk::segments)
                    .eq(expected.iter().cloned())
            );
            let actual = source.layers.endpoints(source.layers.layer_range(groups));
            assert!(actual.eq(expected.iter().map(|s| [s.start, s.end])));
        }
    }

    #[cfg(feature = "gui")]
    #[test]
    fn imported_public_values_are_not_rederived() {
        let mut data = parse_gcode("M83\nG1 X1 E1 F100\nG92 X4\nG1 X8 E2").unwrap();
        let s = &mut data.layers.segments_mut()[1];
        s.volumetric_flow = -0.;
        s.layer_index = 192;
        s.feedrate = -0.;
        s.extrusion_type = ExtrusionType::Infill;
        let expected = s.clone();
        let compact = DetailedPrint::from(data);
        let actual = compact.segments().last().unwrap();
        assert_eq!(actual, expected);
        assert_eq!(
            actual.volumetric_flow.to_bits(),
            expected.volumetric_flow.to_bits()
        );
        assert_eq!(actual.feedrate.to_bits(), expected.feedrate.to_bits());
    }

    #[test]
    fn arc_with_uneven_z_groups_preserves_held_heights_and_selection() {
        // Near the apex of a small vertical circle, one XY-sized step
        // can move less than the Z grouping tolerance without disappearing.
        let text = "G18\nM83\nG2 K0.0000002 P20 E12 F100\nG1 X2";
        let compact = parse_compact(text, None).unwrap();
        let full = parse_gcode(text).unwrap();
        assert!(full.total_layers() < full.total_segments());
        assert!(compact.segments().eq(full.segments().cloned()));
        for ((z, range), layer) in compact.layers.layer_ranges().zip(full.layers.iter()) {
            assert_eq!(z.to_bits(), layer.z_height.to_bits());
            assert!(
                compact
                    .layers
                    .raw_chunks(range)
                    .flat_map(Chunk::segments)
                    .eq(layer.segments.iter().cloned())
            );
        }
        assert_eq!(compact.total_layers(), full.total_layers());
    }
}
