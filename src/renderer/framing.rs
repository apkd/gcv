//! Fit the selected print in screen space, keeping the legend clear.
use super::{Legend, Projection, RenderOptions, corners};
use crate::{
    geometry::{FeatureArc, FeaturePaths, PreviewLine, Stroke, StrokeBatch},
    types::{Bounds, ExtrusionType},
};

pub(super) mod index;

const BLOCK: usize = 64;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub(super) enum Role {
    #[default]
    Auxiliary,
    Object,
}

impl Role {
    pub fn of(feature: ExtrusionType) -> Self {
        match feature {
            ExtrusionType::Custom
            | ExtrusionType::SkirtBrim
            | ExtrusionType::Wipe
            | ExtrusionType::Travel => Self::Auxiliary,
            _ => Self::Object,
        }
    }
}

#[derive(Default)]
pub(super) struct Subject {
    pub role: Role,
    count: usize,
    // Project small local boxes: the empty corners of one large 3D box can
    // otherwise dominate an isometric view of a flat or diagonal part.
    blocks: Vec<Bounds>,
}

impl Subject {
    fn from_chunks<C: Sync>(
        chunks: &[C],
        include: impl Fn(&mut Self, &C) + Sync,
        counts: impl Fn(&C) -> [usize; 2] + Sync,
    ) -> Self {
        use rayon::prelude::*;
        if chunks.len() < 4 {
            let mut subject = Self::default();
            for chunk in chunks {
                include(&mut subject, chunk);
            }
            return subject;
        }
        // Count selected strokes so the same 64-stroke boxes are fitted at
        // every thread count and at every parser chunk boundary.
        let counts: Vec<_> = chunks.par_iter().map(&counts).collect();
        let role = if counts.iter().any(|c| c[Role::Object as usize] != 0) {
            Role::Object
        } else {
            Role::Auxiliary
        };
        let mut count = 0;
        let offsets: Vec<_> = counts
            .into_iter()
            .map(|n| {
                let start = count;
                count += n[role as usize];
                start
            })
            .collect();
        let parts: Vec<_> = chunks
            .par_iter()
            .zip(&offsets)
            .map(|(chunk, &offset)| {
                let mut part = Self {
                    role,
                    count: offset,
                    blocks: Vec::new(),
                };
                include(&mut part, chunk);
                part.blocks
            })
            .collect();
        let mut blocks: Vec<Bounds> = Vec::with_capacity(count.div_ceil(BLOCK));
        for (part, offset) in parts.into_iter().zip(offsets) {
            let mut part = part.into_iter();
            if !offset.is_multiple_of(BLOCK)
                && let Some(head) = part.next()
            {
                let tail = blocks.last_mut().unwrap();
                tail.include(head.min);
                tail.include(head.max);
            }
            blocks.extend(part);
        }
        Self {
            role,
            count,
            blocks,
        }
    }

    pub fn from_lines<C: Sync, I: ExactSizeIterator<Item = PreviewLine>>(
        chunks: &[C],
        lines: impl Fn(&C) -> I + Sync,
        travel: bool,
    ) -> Self {
        let role = |s: &PreviewLine| {
            if travel {
                Some(Role::Object)
            } else if s.travel {
                None
            } else {
                Some(Role::of(s.feature))
            }
        };
        Self::from_chunks(
            chunks,
            |subject, chunk| {
                for s in lines(chunk) {
                    if let Some(r) = role(&s) {
                        subject.include(r, s.start, s.end);
                    }
                }
            },
            |chunk| {
                if travel {
                    return [0, lines(chunk).len()];
                }
                let mut counts = [0; 2];
                for s in lines(chunk) {
                    if let Some(r) = role(&s) {
                        counts[r as usize] += 1;
                    }
                }
                counts
            },
        )
    }

    pub fn include(&mut self, role: Role, start: [f64; 3], end: [f64; 3]) {
        if role < self.role {
            return;
        }
        if role > self.role {
            self.blocks.clear();
            self.count = 0;
            self.role = role;
        }
        if self.count.is_multiple_of(BLOCK) || self.blocks.is_empty() {
            self.blocks.push(Bounds {
                min: start,
                max: start,
            });
        }
        self.count += 1;
        let block = self.blocks.last_mut().unwrap();
        block.include(start);
        block.include(end);
    }

    pub fn bounds(&self) -> Option<Bounds> {
        self.blocks.iter().copied().reduce(|mut a, b| {
            a.include(b.min);
            a.include(b.max);
            a
        })
    }

    pub fn project(&self, p: &Projection, screen: &mut ScreenBounds) {
        for &b in &self.blocks {
            screen.include(p, b);
        }
    }
}

type Point3 = [f64; 3];
fn extend(b: &mut Option<Bounds>, p: Point3, q: Point3) {
    let b = b.get_or_insert(Bounds { min: p, max: p });
    b.include(p);
    b.include(q);
}

/// One summary per source chunk; no box or index allocated per expanded chord.
pub(super) struct FeatureFit<'a> {
    parts: Vec<FitPart<'a>>,
    pub role: Role,
    pub bounds: Option<Bounds>,
}
struct FitPart<'a> {
    batch: &'a StrokeBatch,
    strokes: &'a [Stroke],
    before: usize,
    count: usize,
    bounds: Option<Bounds>,
    sample: Point3,
}

impl<'a> FeatureFit<'a> {
    pub fn new(paths: &'a FeaturePaths) -> Self {
        use rayon::prelude::*;
        let role = if ExtrusionType::ALL
            .into_iter()
            .any(|f| paths.counts[f as usize] != 0 && Role::of(f) == Role::Object)
        {
            Role::Object
        } else {
            Role::Auxiliary
        };
        let chunks: Vec<_> = paths.chunks().collect();
        let mut parts: Vec<_> = chunks
            .into_par_iter()
            .map(|(batch, strokes)| {
                let mut bounds = None;
                let mut sample = [0.; 3];
                let mut count = 0;
                for s in strokes.iter().filter(|s| Role::of(s.feature) == role) {
                    let [a, b] = batch.endpoints(batch.vertex(s));
                    sample = b;
                    extend(&mut bounds, a, b);
                    if let Some(i) = s.arc {
                        let arc = batch.arcs[i.get() as usize - 1];
                        count += arc.motion.steps as usize;
                        if !contains_arc(bounds.unwrap(), arc, a, b) {
                            for (_, p) in arc.motion.chords(a, b, 0..arc.motion.steps - 1) {
                                bounds.as_mut().unwrap().include(p);
                            }
                        }
                    } else {
                        count += 1;
                    }
                }
                FitPart {
                    batch,
                    strokes,
                    before: 0,
                    count,
                    bounds,
                    sample,
                }
            })
            .filter(|x| x.count != 0)
            .collect();
        let mut n = 0;
        let mut bounds = None;
        for part in &mut parts {
            part.before = n;
            n += part.count;
            let b = part.bounds.unwrap();
            extend(&mut bounds, b.min, b.max);
        }
        Self {
            parts,
            role,
            bounds,
        }
    }

    pub fn project(&self, p: &Projection, screen: &mut ScreenBounds) {
        use rayon::prelude::*;
        // Actual endpoints are inside canonical boxes. Seed the projected hull
        // so interior chunks can skip all complete 64-chord groups.
        for part in &self.parts {
            screen.include(
                p,
                Bounds {
                    min: part.sample,
                    max: part.sample,
                },
            );
        }
        let parts: Vec<_> = self
            .parts
            .par_iter()
            .map(|part| {
                let n = part.count;
                let head = (part.before.next_multiple_of(BLOCK) - part.before).min(n);
                let tail = n.saturating_sub((part.before + n) % BLOCK).max(head);
                let skip = screen.contains(p, part.bounds.unwrap());
                let intervals = if skip {
                    [0..head, tail..n]
                } else {
                    [0..n, n..n]
                };
                let mut interior = ScreenBounds::default();
                let mut partials = [None, None];
                let mut block = None;
                let mut pos = 0;
                let mut edge = |i: usize, a, b| {
                    extend(&mut block, a, b);
                    if (part.before + i + 1).is_multiple_of(BLOCK) || i + 1 == n {
                        let b = block.take().unwrap();
                        if i < head {
                            partials[0] = Some(((part.before + i) / BLOCK, b));
                        } else if i >= tail {
                            partials[1] = Some(((part.before + i) / BLOCK, b));
                        } else {
                            interior.include(p, b);
                        }
                    }
                };
                if intervals.iter().any(|r| !r.is_empty()) {
                    for s in part
                        .strokes
                        .iter()
                        .filter(|s| Role::of(s.feature) == self.role)
                    {
                        let arc = s.arc.map(|i| part.batch.arcs[i.get() as usize - 1].motion);
                        let len = arc.map_or(1, |a| a.steps as usize);
                        for r in &intervals {
                            let lo = r.start.saturating_sub(pos);
                            let hi = r.end.saturating_sub(pos).min(len);
                            if lo >= hi {
                                continue;
                            }
                            let [a, b] = part.batch.endpoints(part.batch.vertex(s));
                            if let Some(sh) = arc {
                                for (j, (u, v)) in sh.chords(a, b, lo as u32..hi as u32).enumerate()
                                {
                                    edge(pos + lo + j, u, v);
                                }
                            } else {
                                edge(pos, a, b);
                            }
                        }
                        pos += len;
                    }
                }
                (interior, partials)
            })
            .collect();
        let mut carry: Option<(usize, Bounds)> = None;
        for (interior, partials) in parts {
            for k in 0..2 {
                screen.min[k] = screen.min[k].min(interior.min[k]);
                screen.max[k] = screen.max[k].max(interior.max[k]);
            }
            for (id, b) in partials.into_iter().flatten() {
                if let Some((j, extent)) = &mut carry
                    && *j == id
                {
                    extent.include(b.min);
                    extent.include(b.max);
                } else {
                    if let Some((_, prev)) = carry.replace((id, b)) {
                        screen.include(p, prev);
                    }
                }
            }
        }
        if let Some((_, b)) = carry {
            screen.include(p, b);
        }
    }
}

fn contains_arc(mut bounds: Bounds, arc: FeatureArc, start: Point3, end: Point3) -> bool {
    let sh = arc.motion;
    let axes = sh.plane.map(usize::from);
    // Account for roundoff of both direct trig and the 32-chord rotation.
    let guard = (sh.center[0].abs().max(sh.center[1].abs()) + sh.radius) * 128. * f64::EPSILON;
    for i in [axes[0], axes[1]] {
        bounds.min[i] += guard;
        bounds.max[i] -= guard;
    }
    let before = bounds;
    bounds.include(start);
    bounds.include(end);
    arc.include_curve(&mut bounds, start, end);
    bounds == before
}

impl Projection {
    pub(super) fn framed(
        subject: Option<Bounds>,
        bed: [f64; 2],
        options: &RenderOptions,
        legend: Option<&Legend>,
        project: impl FnOnce(&Self, &mut ScreenBounds),
    ) -> Result<Self, super::RenderError> {
        let origin = Bounds {
            min: [0.; 3],
            max: [0.; 3],
        };
        let mut p = Self::new(subject.unwrap_or(origin), bed, options)?;
        let mut screen = ScreenBounds::default();
        if options.show_bed {
            screen.include(
                &p,
                Bounds {
                    max: [bed[0], bed[1], 0.],
                    ..origin
                },
            );
        }
        // Most prints fit inside the projected plate without extending its frame.
        if subject.is_some_and(|b| !options.show_bed || !screen.contains(&p, b)) {
            project(&p, &mut screen);
        }
        screen.fit(&mut p, options, legend);
        Ok(p)
    }
}

#[derive(Clone, Copy)]
pub(super) struct ScreenBounds {
    min: [f64; 2],
    max: [f64; 2],
}
impl Default for ScreenBounds {
    fn default() -> Self {
        Self {
            min: [f64::INFINITY; 2],
            max: [f64::NEG_INFINITY; 2],
        }
    }
}
impl ScreenBounds {
    fn contains(&self, p: &Projection, b: Bounds) -> bool {
        corners(b).into_iter().all(|pt| {
            let [x, y, z] = p.camera_point(pt);
            // A coarse box can extend beyond the selection and cross the camera.
            if p.perspective && z <= 0. {
                return false;
            }
            let factor = if p.perspective { 1. / z } else { 1. };
            [x * factor, -y * factor]
                .into_iter()
                .enumerate()
                .all(|(i, v)| self.min[i] <= v && v <= self.max[i])
        })
    }
    fn include(&mut self, p: &Projection, b: Bounds) {
        for pt in corners(b) {
            let [x, y, z] = p.camera_point(pt);
            let factor = if p.perspective { 1.0 / z } else { 1.0 };
            for (i, v) in [x * factor, -y * factor].into_iter().enumerate() {
                self.min[i] = self.min[i].min(v);
                self.max[i] = self.max[i].max(v);
            }
        }
    }
    fn fit(self, p: &mut Projection, options: &RenderOptions, legend: Option<&Legend>) {
        let Self { min, max } = self;
        if min[0] > max[0] {
            return;
        }
        let size = [max[0] - min[0], max[1] - min[1]];
        // A line viewed end-on is a dot. Keep its original scale.
        let original_scale = p.scale / options.camera.zoom;
        let end_on = size[0].max(size[1]) * original_scale < 1e-6;
        let w = f64::from(options.width);
        let h = f64::from(options.height);
        let pad = (0.04 * w.min(h)).max(options.line_width * 0.5 + 1.0);
        // Limit padding on tiny thumbnails so a usable viewport remains.
        let px = pad.min(w * 0.25);
        let py = pad.min(h * 0.25);
        let fit = |left: f64, top: f64| {
            let avail = [w - px - left, h - py - top];
            if avail[0] <= 0.0 || avail[1] <= 0.0 {
                return None;
            }
            let scale = if end_on {
                original_scale
            } else {
                (avail[0] / size[0]).min(avail[1] / size[1])
            };
            if !scale.is_finite() {
                return None;
            }
            let half = size.map(|s| s * scale * 0.5);
            // Keep the orbit pivot centered on the plate view when space permits.
            let preferred = |i: usize, dim: f64| {
                dim * 0.5
                    + if options.show_bed {
                        (min[i] + max[i]) * 0.5 * scale
                    } else {
                        0.
                    }
            };
            let center = [
                preferred(0, w).max(left + half[0]).min(w - px - half[0]),
                preferred(1, h).max(top + half[1]).min(h - py - half[1]),
            ];
            Some((scale, center))
        };
        let frame = legend
            .and_then(|l| {
                // Use the side that fits the larger image. Keep it as close as
                // possible to the canvas center when it already clears the legend.
                [
                    fit(f64::from(l.pad + l.width) + px, py),
                    fit(px, f64::from(l.pad + l.height) + py),
                ]
                .into_iter()
                .flatten()
                .max_by(|a, b| {
                    let offset = |[x, y]: [f64; 2]| (x - w * 0.5).powi(2) + (y - h * 0.5).powi(2);
                    a.0.total_cmp(&b.0)
                        .then_with(|| offset(b.1).total_cmp(&offset(a.1)))
                })
            })
            .or_else(|| fit(px, py));
        if let Some((scale, center)) = frame {
            p.scale = scale * options.camera.zoom;
            // Zoom the plate about its orbit pivot; zoom a bedless print about
            // the center of its projected silhouette.
            let offset_scale = if options.show_bed { scale } else { p.scale };
            for i in 0..2 {
                p.screen_center[i] = center[i] - (min[i] + max[i]) * 0.5 * offset_scale
                    + options.camera.pan[i] * [w, h][i];
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::colors;

    #[test]
    fn analytic_moves_fit_like_canonical_chords_across_source_boundaries() {
        use std::fmt::Write;
        let mut text =
            String::from("M83\n;TYPE:Custom\nG1 X900 Y800 E1\nG0 X20 Y0 Z1\n;TYPE:Perimeter\n");
        for i in 0..8500 {
            if i % 83 == 0 {
                text.push_str("G3 I10 J0 P2 E1\n");
            } else if i % 43 == 0 {
                text.push_str("G18\nG3 I4 E1\nG19\nG2 J3 E1\nG17\n");
            } else {
                writeln!(text, "G1 X{} Y{} E1", 20 + i % 31, i % 27).unwrap();
            }
        }
        let print = crate::parser::parse_features(&text, None).unwrap();
        let canonical = crate::parser::parse_gcode(&text).unwrap();
        let chunks: Vec<_> = canonical.layers.segments().chunks(300).collect();
        let subject = Subject::from_lines(
            &chunks,
            |s| {
                s.iter()
                    .map(|s| PreviewLine::from_segment(s, Default::default()))
            },
            false,
        );
        let fit = FeatureFit::new(&print.geometry);
        assert_eq!(fit.bounds, subject.bounds());
        for perspective in [true, false] {
            for bed in [true, false] {
                let mut o = RenderOptions {
                    show_bed: bed,
                    ..Default::default()
                };
                o.camera.perspective = perspective;
                let a = Projection::framed(subject.bounds(), [200.; 2], &o, None, |p, b| {
                    subject.project(p, b)
                })
                .unwrap();
                let b =
                    Projection::framed(fit.bounds, [200.; 2], &o, None, |p, b| fit.project(p, b))
                        .unwrap();
                assert_eq!((a.scale, a.screen_center), (b.scale, b.screen_center));
            }
        }
    }

    #[test]
    fn batch_boundaries_do_not_change_the_fit() {
        let mut paths = FeaturePaths::default();
        let mut serial = Subject::default();
        for batch in 0..8 {
            let mut strokes = StrokeBatch::default();
            for i in 0..1901 {
                let feature = if batch % 3 == 0 || i % 7 == 0 {
                    ExtrusionType::SkirtBrim
                } else {
                    ExtrusionType::Perimeter
                };
                let x = f64::from(batch * 1901 + i);
                let start = [x, x.sin() * 25., f64::from(batch)];
                let end = [x + 1., (x + 1.).sin() * 25., start[2]];
                paths.counts[feature as usize] += 1;
                serial.include(Role::of(feature), start, end);
                strokes.push(start, end, feature, None);
            }
            paths.batches.push(strokes);
        }
        let grouped = FeatureFit::new(&paths);
        assert_eq!(grouped.bounds, serial.bounds());
        let p = Projection::new(
            grouped.bounds.unwrap(),
            [250.; 2],
            &RenderOptions::default(),
        )
        .unwrap();
        let mut a = ScreenBounds::default();
        let mut b = ScreenBounds::default();
        grouped.project(&p, &mut a);
        serial.project(&p, &mut b);
        assert_eq!((a.min, a.max), (b.min, b.max));
    }

    #[test]
    fn both_parts_stay_inside_the_frame_and_clear_of_the_legend() {
        for (width, height) in [(320, 600), (640, 360)] {
            let options = RenderOptions {
                width,
                height,
                show_bed: false,
                ..Default::default()
            };
            let legend = Legend::new(&options, None, || colors::feature_legend(&[1; 14])).unwrap();
            let mut subject = Subject::default();
            // Untagged models and a file containing only auxiliary extrusion
            // must both frame all deposited material, including separate parts.
            for role in [Role::Auxiliary, Role::Object] {
                let points = [
                    [10., 20., 0.],
                    [15., 30., 12.],
                    [60., 44., 0.],
                    [80., 49., 30.],
                ];
                for &[start, end] in points.as_chunks::<2>().0 {
                    subject.include(role, start, end);
                }
                let p = Projection::framed(
                    subject.bounds(),
                    [100.; 2],
                    &options,
                    Some(&legend),
                    |p, s| subject.project(p, s),
                )
                .unwrap();
                let projected = points.map(|pt| p.project(pt).unwrap());
                assert!(projected.iter().all(|pt| pt.x > 0.
                    && pt.x < f64::from(width)
                    && pt.y > 0.
                    && pt.y < f64::from(height)));
                assert!(
                    projected
                        .iter()
                        .all(|pt| pt.x > f64::from(legend.pad + legend.width))
                        || projected
                            .iter()
                            .all(|pt| pt.y > f64::from(legend.pad + legend.height))
                );
            }
        }
    }
}
