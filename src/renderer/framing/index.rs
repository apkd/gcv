//! Index coarse ranges of canonical chords, without allocating an ID per chord.
//! Each page records how many deposited chords belong to each framing role.
//! Selection-relative 64-stroke boxes are reconstructed only on the frontier.
use super::{BLOCK, Bounds, Projection, Role, ScreenBounds};
use crate::geometry::DetailedLayers;
use rayon::prelude::*;
use std::{
    collections::{HashMap, VecDeque},
    ops::Range,
    sync::Mutex,
};

const PAGE: usize = BLOCK * BLOCK;
const ALL: usize = 2;

fn add(bounds: &mut Option<Bounds>, start: [f64; 3], end: [f64; 3]) {
    let b = bounds.get_or_insert(Bounds {
        min: start,
        max: start,
    });
    b.include(start);
    b.include(end);
}

fn applies(kind: usize, feature: crate::types::ExtrusionType, travel: bool) -> bool {
    kind == ALL || !travel && Role::of(feature) as usize == kind
}

#[derive(Default, Clone, Copy)]
struct Bucket {
    before: usize,
    count: usize,
    bounds: Option<Bounds>,
}

// On an orbit, the coarse boxes that touch the silhouette change gradually.
// Cache only their exact, selection-relative 64-stroke boxes. Each entry
// covers at most one page (64 boxes, 3 KiB); never index every chord.
type BlockKey = (usize, usize, usize); // role, first and past-last role rank
#[derive(Default)]
struct Frontier {
    blocks: HashMap<BlockKey, Box<[Bounds]>>,
    order: VecDeque<BlockKey>,
}

impl Frontier {
    fn get(&mut self, key: BlockKey, build: impl FnOnce() -> Box<[Bounds]>) -> &[Bounds] {
        const SLOTS: usize = 512;
        if self.blocks.len() == SLOTS && !self.blocks.contains_key(&key) {
            self.blocks.remove(&self.order.pop_front().unwrap());
        }
        self.blocks.entry(key).or_insert_with(|| {
            self.order.push_back(key);
            build()
        })
    }
}

pub(crate) struct FramingIndex {
    first_page: usize,
    pages: Vec<[Bucket; 3]>,
    counts: [usize; 3],
    // A one-shot PNG fits the camera once and needs no cache.
    frontier: Option<Mutex<Frontier>>,
}

impl FramingIndex {
    #[cfg(any(feature = "gui", test))]
    pub fn new(segments: &DetailedLayers) -> Self {
        Self {
            frontier: Some(Mutex::default()),
            ..Self::for_range(segments, 0..segments.segment_count())
        }
    }

    pub fn for_range(segments: &DetailedLayers, raw: Range<usize>) -> Self {
        let n = segments.segment_count();
        let first_page = raw.start / PAGE;
        let mut pages: Vec<_> = (first_page..raw.end.div_ceil(PAGE))
            .into_par_iter()
            .map(|i| {
                let mut buckets = [Bucket::default(); 3];
                for chunk in segments.raw_chunks(i * PAGE..((i + 1) * PAGE).min(n)) {
                    for span in chunk.moves() {
                        let role = (!span.travel).then(|| Role::of(span.feature) as usize);
                        let mut bounds = None;
                        for (a, b) in span.endpoints() {
                            add(&mut bounds, a, b);
                        }
                        if let Some(b) = bounds {
                            for k in std::iter::once(ALL).chain(role) {
                                buckets[k].count += span.range.len();
                                add(&mut buckets[k].bounds, b.min, b.max);
                            }
                        }
                    }
                }
                buckets
            })
            .collect();
        let mut counts = [0; 3];
        for page in &mut pages {
            for (p, t) in page.iter_mut().zip(&mut counts) {
                p.before = *t;
                *t += p.count;
            }
        }
        Self {
            first_page,
            pages,
            counts,
            frontier: None,
        }
    }

    pub fn enclosing_bounds(&self, raw: Range<usize>) -> Bounds {
        let mut b = None;
        for page in &self.pages
            [raw.start / PAGE - self.first_page..raw.end.div_ceil(PAGE) - self.first_page]
        {
            if let Some(v) = page[ALL].bounds {
                add(&mut b, v.min, v.max)
            }
        }
        b.unwrap()
    }

    fn rank(&self, data: &DetailedLayers, raw: usize, k: usize) -> usize {
        if k == ALL {
            return raw;
        }
        let page = raw / PAGE;
        let Some(p) = self.pages.get(page - self.first_page) else {
            return self.counts[k];
        };
        p[k].before
            + data
                .raw_chunks(page * PAGE..raw)
                .flat_map(|chunk| chunk.moves())
                .filter(|s| applies(k, s.feature, s.travel))
                .map(|s| s.range.len())
                .sum::<usize>()
    }

    fn page_for_rank(&self, rank: usize, k: usize) -> usize {
        if k == ALL {
            rank / PAGE
        } else {
            self.first_page
                + self
                    .pages
                    .partition_point(|p| p[k].before + p[k].count <= rank)
        }
    }

    fn raw(&self, data: &DetailedLayers, rank: usize, k: usize) -> usize {
        if k == ALL {
            return rank;
        }
        let i = self.page_for_rank(rank, k) - self.first_page;
        let mut skip = rank - self.pages[i][k].before;
        let mut raw = (self.first_page + i) * PAGE;
        for span in data
            .raw_chunks(raw..(raw + PAGE).min(data.segment_count()))
            .flat_map(|chunk| chunk.moves())
        {
            let len = span.range.len();
            if applies(k, span.feature, span.travel) {
                if skip < len {
                    return raw + skip;
                }
                skip -= len;
            }
            raw += len;
        }
        unreachable!("rank lies inside this framing page")
    }

    pub fn select<'a>(
        &'a self,
        segments: &'a DetailedLayers,
        raw: Range<usize>,
        travel: bool,
    ) -> Option<Selection<'a>> {
        if raw.is_empty() {
            return None;
        }
        let kinds = if travel {
            &[ALL][..]
        } else {
            &[Role::Object as usize, Role::Auxiliary as usize][..]
        };
        kinds.iter().find_map(|&kind| {
            let range = self.rank(segments, raw.start, kind)..self.rank(segments, raw.end, kind);
            (!range.is_empty()).then(|| Selection {
                index: self,
                segments,
                raw: raw.clone(),
                range,
                kind,
            })
        })
    }
}

pub(crate) struct Selection<'a> {
    index: &'a FramingIndex,
    segments: &'a DetailedLayers,
    raw: Range<usize>,
    range: Range<usize>,
    kind: usize,
}

impl Selection<'_> {
    fn raw_for(&self, ranks: Range<usize>) -> Range<usize> {
        self.index.raw(self.segments, ranks.start, self.kind)
            ..self.index.raw(self.segments, ranks.end - 1, self.kind) + 1
    }

    fn visit(&self, raw: Range<usize>, mut line: impl FnMut([f64; 3], [f64; 3])) {
        for span in self.segments.raw_chunks(raw).flat_map(|c| c.moves()) {
            if applies(self.kind, span.feature, span.travel) {
                for (a, b) in span.endpoints() {
                    line(a, b);
                }
            }
        }
    }

    pub fn bounds(&self) -> Bounds {
        let mut result = None;
        for i in self.raw.start / PAGE..self.raw.end.div_ceil(PAGE) {
            let p = self.index.pages[i - self.index.first_page][self.kind];
            let before = if self.kind == ALL { i * PAGE } else { p.before };
            if before >= self.range.start && before + p.count <= self.range.end {
                if let Some(b) = p.bounds {
                    add(&mut result, b.min, b.max)
                }
            } else {
                self.visit(
                    self.raw.start.max(i * PAGE)..self.raw.end.min((i + 1) * PAGE),
                    |a, b| add(&mut result, a, b),
                );
            }
        }
        result.unwrap()
    }

    fn blocks(&self, ranks: Range<usize>, mut emit: impl FnMut(Bounds)) {
        let mut n = 0;
        let mut block = None;
        self.visit(self.raw_for(ranks), |a, b| {
            add(&mut block, a, b);
            n += 1;
            if n == BLOCK {
                emit(block.take().unwrap());
                n = 0;
            }
        });
        if let Some(b) = block {
            emit(b);
        }
    }

    pub(in crate::renderer) fn project(&self, p: &Projection, screen: &mut ScreenBounds) {
        let mut frontier = self
            .index
            .frontier
            .as_ref()
            .map(|cache| cache.lock().unwrap());
        let mut project_blocks = |ranks: Range<usize>, screen: &mut ScreenBounds| {
            let Some(cache) = frontier.as_deref_mut() else {
                return self.blocks(ranks, |b| screen.include(p, b));
            };
            for &b in cache.get((self.kind, ranks.start, ranks.end), || {
                let mut blocks = Vec::with_capacity(ranks.len().div_ceil(BLOCK));
                self.blocks(ranks, |b| blocks.push(b));
                blocks.into_boxed_slice()
            }) {
                screen.include(p, b);
            }
        };
        let groups = self.range.len().div_ceil(BLOCK);
        for i in (0..groups).step_by(groups.div_ceil(32)) {
            let first = self.range.start + i * BLOCK;
            project_blocks(first..(first + BLOCK).min(self.range.end), screen);
        }
        for i in self.raw.start / PAGE..self.raw.end.div_ceil(PAGE) {
            let bucket = self.index.pages[i - self.index.first_page][self.kind];
            let before = if self.kind == ALL {
                i * PAGE
            } else {
                bucket.before
            };
            let first = self.range.start
                + before
                    .saturating_sub(self.range.start)
                    .next_multiple_of(BLOCK);
            let end = (self.range.start
                + (before + bucket.count)
                    .saturating_sub(self.range.start)
                    .next_multiple_of(BLOCK))
            .min(self.range.end);
            if first >= end {
                continue;
            }
            let mut outer = bucket.bounds;
            // Last selection-relative group can straddle raw pages (including
            // empty pages for this role). Include those endpoints in the bound.
            if end > before + bucket.count {
                let last = self.index.page_for_rank(end - 1, self.kind);
                for page in
                    &self.index.pages[i + 1 - self.index.first_page..=last - self.index.first_page]
                {
                    if let Some(b) = page[self.kind].bounds {
                        add(&mut outer, b.min, b.max)
                    }
                }
            }
            if !screen.contains(p, outer.unwrap()) {
                project_blocks(first..end, screen);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::renderer::RenderOptions;
    use crate::{geometry::Geometry, types::Segment};
    use crate::{parser::parse_gcode, renderer::framing::Subject, types::ExtrusionType};

    #[test]
    fn arbitrary_layer_cuts_match_the_export_camera() {
        let template = parse_gcode("G1 X1 E1").unwrap().layers.segments()[0].clone();
        let segments: Vec<_> = (0..18000)
            .map(|i| {
                let t = i as f64 * 0.017;
                let x = if i < 517 { 9000. } else { 18. * t.cos() };
                Segment {
                    start: [x, 12. * t.sin(), t / 20.],
                    end: [x + 0.3, 13. * t.sin(), t / 20.],
                    is_travel: i % 9 == 0,
                    extrusion_type: if i < 600 || i % 7 == 0 {
                        ExtrusionType::Custom
                    } else {
                        ExtrusionType::Infill
                    },
                    ..template.clone()
                }
            })
            .collect();
        let mut layers = DetailedLayers::default();
        for s in &segments {
            layers.segment(s.clone());
        }
        let index = FramingIndex::new(&layers);
        for raw in [0..0, 0..1, 200..516, 517..600, 713..17113, 3671..18000] {
            for travel in [true, false] {
                let cpu = Subject::from_lines(
                    &segments[raw.clone()].chunks(601).collect::<Vec<_>>(),
                    |&chunk| {
                        chunk.iter().map(|s| {
                            crate::geometry::PreviewLine::from_segment(s, Default::default())
                        })
                    },
                    travel,
                );
                let selected = index.select(&layers, raw.clone(), travel);
                assert_eq!(selected.as_ref().map(Selection::bounds), cpu.bounds());
                let Some(selected) = selected else { continue };
                for perspective in [true, false] {
                    let mut o = RenderOptions {
                        show_bed: false,
                        ..Default::default()
                    };
                    o.camera.perspective = perspective;
                    for bed in [false, true] {
                        o.show_bed = bed;
                        let a = Projection::framed(cpu.bounds(), [200.; 2], &o, None, |p, s| {
                            cpu.project(p, s)
                        })
                        .unwrap();
                        let b = Projection::framed(
                            Some(selected.bounds()),
                            [200.; 2],
                            &o,
                            None,
                            |p, s| selected.project(p, s),
                        )
                        .unwrap();
                        assert_eq!((a.scale, a.screen_center), (b.scale, b.screen_center));
                    }
                }
            }
        }
    }
}
