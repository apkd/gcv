use super::super::{
    Pass, Projection,
    features::{arc_stride, arc_tolerance},
    framing::index::{FramingIndex, Selection},
    tangent_shade,
};
use crate::{
    colors::{ColorRanges, segment_value},
    geometry::DetailedPrint,
    types::{Bounds, ColorMode, Segment},
};
use bytemuck::{Pod, Zeroable};
use rayon::prelude::*;
use std::{
    ops::Range,
    sync::atomic::{AtomicU64, Ordering},
};

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct Vertex {
    pub point: [f32; 3],
    pub paint: [u8; 8],
}

// Each instance reads adjacent records; a pen lift must not connect two islands.
const BREAK: [u8; 8] = [255; 8];
pub(super) struct Mesh {
    pub vertices: Vec<Vertex>,
    #[cfg(test)]
    pub strokes: u32,
}
impl Mesh {
    pub fn new() -> Self {
        Self {
            vertices: Vec::new(),
            #[cfg(test)]
            strokes: 0,
        }
    }
    pub fn push(&mut self, a: [f32; 3], b: [f32; 3], paint: [u8; 8]) {
        if let Some(v) = self.vertices.last_mut().filter(|v| v.point == a) {
            v.paint = paint;
        } else {
            self.vertices.push(Vertex { point: a, paint });
        }
        self.vertices.push(Vertex {
            point: b,
            paint: BREAK,
        });
        #[cfg(test)]
        {
            self.strokes += 1;
        }
    }
}

fn colors(s: &Segment, ranges: &ColorRanges) -> [u8; 6] {
    ColorMode::ALL.map(|mode| {
        if mode == ColorMode::Feature {
            return s.extrusion_type as u8;
        }
        let (lo, hi) = ranges.range(mode);
        let t = if hi > lo {
            (segment_value(s, mode) - lo) / (hi - lo)
        } else {
            0.5
        };
        (t.clamp(0., 1.) * 255.).round() as u8
    })
}

#[derive(Clone, Copy)]
struct Edge {
    a: [f64; 3],
    b: [f64; 3],
    color: [u8; 6],
}
impl Edge {
    fn shade(self) -> u8 {
        (255. * tangent_shade(self.a, self.b)).round() as u8
    }
}

// RDP on a bounded run of literal strokes. The error is measured at every
// original endpoint, not accumulated by repeatedly simplifying a simplified run.
fn reduce(lines: &[Edge], tolerance2: f64, emit: &mut impl FnMut(Edge)) {
    if lines.is_empty() {
        return;
    }
    let mut chord = lines[0];
    if lines.len() == 1 {
        emit(chord);
        return;
    }
    chord.b = lines.last().unwrap().b;
    let d = super::super::subtract(chord.b, chord.a);
    let dot = super::super::dot;
    let inv = 1. / dot(d, d).max(f64::MIN_POSITIVE);
    let mut worst = tolerance2;
    let mut split = if d == [0.; 3] { lines.len() / 2 } else { 0 };
    let mut previous = 0.;
    for (i, edge) in lines[..lines.len() - 1].iter().enumerate() {
        let v = super::super::subtract(edge.b, chord.a);
        let along = dot(v, d) * inv;
        let next = lines[i + 1];
        if along < previous
            || along > 1.
            || dot(
                super::super::subtract(edge.b, edge.a),
                super::super::subtract(next.b, next.a),
            ) < 0.
        {
            split = i + 1;
            break;
        }
        previous = along;
        let r = super::super::subtract(v, d.map(|x| x * along));
        let error = dot(r, r);
        if error > worst {
            worst = error;
            split = i + 1;
        }
    }
    if split == 0 {
        let shade = chord.shade();
        if let Some(i) = lines.iter().position(|e| e.shade().abs_diff(shade) > 16) {
            split = i.clamp(1, lines.len() - 1);
        }
    }
    if split == 0 {
        emit(chord);
    } else {
        reduce(&lines[..split], tolerance2, emit);
        reduce(&lines[split..], tolerance2, emit);
    }
}

pub(super) struct Page {
    pub raw: Range<usize>,
    bounds: [Option<Bounds>; 3],
    // Interior canonical arc chords can differ in normalized flow or height.
    // Only these moves need exact per-chord styling at tessellation time.
    varying: Vec<usize>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct Key {
    scene: u64,
    pub start: usize,
    pub end: usize,
    pub pass: u8,
    level: i16,
    projection: u64,
}
impl Key {
    pub fn finer(self) -> Self {
        Self {
            level: self.level.saturating_sub(1),
            ..self
        }
    }
}
pub(super) struct Request {
    pub key: Key,
    pub origin: [f64; 3],
    tolerance: f64,
    projected: bool,
    clip: [f64; 3],
}
pub(super) struct View<'a> {
    pub p: &'a Projection,
    pub moving: bool,
    pub frame: u64,
    pub size: [u32; 2],
    pub width: f64,
}
impl Page {
    pub fn request(
        &self,
        scene: u64,
        selection: &Range<usize>,
        kind: Pass,
        view: &View<'_>,
    ) -> Option<Request> {
        let View {
            p,
            moving,
            frame,
            size: viewport,
            width,
        } = *view;
        let b = self.bounds[kind as usize]?;
        let start = selection.start.max(self.raw.start);
        let end = selection.end.min(self.raw.end);
        if start >= end {
            return None;
        }
        let corners = super::super::corners(b);
        let screen = corners.map(|v| p.project(v));
        if screen.iter().all(Option::is_none) {
            return None;
        }
        if screen.iter().all(Option::is_some) {
            let margin = width * 0.5 + 2.;
            for (axis, dimension) in viewport.into_iter().enumerate() {
                let values = screen.map(|s| {
                    let s = s.unwrap();
                    if axis == 0 { s.x } else { s.y }
                });
                if values.iter().all(|&x| x < -margin)
                    || values.iter().all(|&x| x > dimension as f64 + margin)
                {
                    return None;
                }
            }
        }
        let origin = b.center();
        let quarter = arc_tolerance(p, b);
        // Local f32 positions + camera transform must not use up the screen
        // error budget. On exceptional remote/near-plane pages project in f64.
        let magnitude = b
            .size()
            .into_iter()
            .chain(super::super::subtract(origin, p.center).map(f64::abs))
            .fold(p.distance, f64::max);
        // Orthographic strokes also clip against the near plane. A tiny
        // depth excursion across it can expose a long visible section.
        let projected =
            screen.iter().any(Option::is_none) || quarter <= 128. * f32::EPSILON as f64 * magnitude;
        let allowed = if kind == Pass::Opaque && !projected {
            quarter * if moving { 7. } else { 0.875 }
        } else {
            0.
        };
        let level = if allowed > 0. {
            allowed.log2().floor() as i16
        } else {
            i16::MIN
        };
        Some(Request {
            key: Key {
                scene,
                start,
                end,
                pass: kind as u8,
                level,
                projection: if projected { frame } else { 0 },
            },
            tolerance: if level == i16::MIN {
                0.
            } else {
                2f64.powi(i32::from(level))
            },
            origin,
            projected,
            clip: [viewport[0] as f64, viewport[1] as f64, width * 0.5 + 2.],
        })
    }
}

pub(super) struct Scene {
    pub id: u64,
    pub pages: Vec<Page>,
    pub support_opacity: f64,
    framing: FramingIndex,
    pub ranges: ColorRanges,
}
impl Scene {
    pub fn new(data: &DetailedPrint, ranges: ColorRanges, support_opacity: f64) -> Self {
        static ID: AtomicU64 = AtomicU64::new(0);
        let chunks: Vec<_> = data.layers.raw_chunks(0..data.total_segments()).collect();
        let pages: Vec<_> = chunks
            .into_par_iter()
            .map(|chunk| {
                let mut page = Page {
                    raw: chunk.raw_range(),
                    bounds: [None; 3],
                    varying: Vec::new(),
                };
                for m in chunk.moves() {
                    let kind = Pass::of(m.feature, m.travel, support_opacity < 1.);
                    let mut span_bounds = Bounds {
                        min: m.start,
                        max: m.start,
                    };
                    let mut first = None;
                    let mut varies = false;
                    for (i, s) in m.segments().enumerate() {
                        if i == 0 {
                            span_bounds = Bounds {
                                min: s.start,
                                max: s.start,
                            };
                        }
                        span_bounds.include(s.end);
                        if kind == Pass::Opaque
                            && m.arc.is_some()
                            && i + 1 < m.range.len()
                            && !varies
                        {
                            let c = colors(&s, &ranges);
                            varies = *first.get_or_insert(c) != c;
                        }
                    }
                    if varies {
                        page.varying.push(m.first);
                    }
                    let b = page.bounds[kind as usize].get_or_insert(span_bounds);
                    b.include(span_bounds.min);
                    b.include(span_bounds.max);
                }
                page
            })
            .collect();
        let support = pages
            .iter()
            .any(|p| p.bounds[Pass::Support as usize].is_some());
        Self {
            id: ID.fetch_add(1, Ordering::Relaxed),
            pages,
            support_opacity: if support { support_opacity } else { 1. },
            framing: FramingIndex::new(&data.layers),
            ranges,
        }
    }

    pub fn selection<'a>(
        &'a self,
        data: &'a DetailedPrint,
        raw: Range<usize>,
        travel: bool,
    ) -> Option<Selection<'a>> {
        self.framing.select(&data.layers, raw, travel)
    }

    pub fn build(&self, data: &DetailedPrint, page: &Page, req: &Request, p: &Projection) -> Mesh {
        let mut mesh = Mesh::new();
        let mut emit = |edge: Edge| {
            let mut paint = [0; 8];
            paint[..6].copy_from_slice(&edge.color);
            paint[6] = if req.key.pass == Pass::Travel as u8 {
                255
            } else {
                edge.shade()
            };
            paint[7] = req.key.pass;
            let [a, b] = if req.projected {
                let Some(line) = p.project_line(edge.a, edge.b) else {
                    return;
                };
                paint[7] |= 128;
                let [w, h, margin] = req.clip;
                let Some(line) = super::super::clip_line(line[0], line[1], w, h, margin) else {
                    return;
                };
                line.map(|s| [s.x as f32, s.y as f32, s.metric as f32])
            } else {
                [edge.a, edge.b].map(|v| super::super::subtract(v, req.origin).map(|x| x as f32))
            };
            mesh.push(a, b, paint);
        };
        let mut run: Vec<Edge> = Vec::with_capacity(128);
        // Half of the budget is available for analytic arc coalescing, and
        // half for merging the resulting polyline across source commands.
        let half = req.tolerance * 0.5;
        let flush = |run: &mut Vec<Edge>, emit: &mut _| {
            reduce(run, half * half, emit);
            run.clear();
        };
        let mut append = |e: Edge, exact: bool| {
            if exact
                || run.len() == 128
                || run
                    .last()
                    .is_some_and(|last| last.b != e.a || last.color != e.color)
            {
                flush(&mut run, &mut emit);
            }
            if exact {
                emit(e);
            } else {
                run.push(e);
            }
        };
        for chunk in data.layers.raw_chunks(req.key.start..req.key.end) {
            for m in chunk.moves() {
                if Pass::of(m.feature, m.travel, self.support_opacity < 1.) as u8 != req.key.pass {
                    continue;
                }
                let corrected = m.arc.is_some_and(|arc| {
                    let [u, v, _] = arc.plane.map(usize::from);
                    m.range.end == arc.steps
                        && (m.end[u] - arc.center[0]).hypot(m.end[v] - arc.center[1]) != arc.radius
                });
                if let Some(arc) = m.arc
                    && req.tolerance > 0.
                    && page.varying.binary_search(&m.first).is_err()
                {
                    let stride = arc_stride(arc.radius, arc.sweep, arc.steps as usize, half)
                        .min((0.3 * f64::from(arc.steps) / arc.sweep.abs()) as usize)
                        .max(1) as u32;
                    if stride > 1 && m.range.len() > 2 {
                        let s = m.segment(m.range.start);
                        let color = colors(&s, &self.ranges);
                        let mut a = s.start;
                        let mut i = m.range.start;
                        // Never merge the supplied terminal endpoint correction.
                        // Also keep the last chord of a clipped page independent:
                        // the page's interior-style certificate excludes it.
                        let limit = m.range.end - 1;
                        while i < limit {
                            i = (i + stride).min(limit);
                            let b = arc.point(m.start, m.end, i);
                            append(Edge { a, b, color }, false);
                            a = b;
                        }
                        let last = m.segment(limit);
                        append(
                            Edge {
                                a: last.start,
                                b: last.end,
                                color: colors(&last, &self.ranges),
                            },
                            corrected,
                        );
                        continue;
                    }
                }
                for (i, s) in m.segments().enumerate() {
                    append(
                        Edge {
                            a: s.start,
                            b: s.end,
                            color: colors(&s, &self.ranges),
                        },
                        req.tolerance == 0. || (corrected && i + 1 == m.range.len()),
                    );
                }
            }
        }
        flush(&mut run, &mut emit);
        mesh
    }
}
