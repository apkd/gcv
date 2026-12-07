//! Whole-print feature exports: project compact arcs and paint independent row bands.
use super::{
    Frame, Legend, Pass, Projection, Raster, RenderError, RenderOptions, Role, ScreenPoint, colors,
    corners, tangent_color,
};
use crate::geometry::{FeaturePaths, Print, Stroke, StrokeBatch};
use crate::types::{Bounds, ExtrusionType};

pub(crate) fn render_features(
    print: &Print<FeaturePaths>,
    options: &RenderOptions,
    info: Option<&crate::print_info::PrintInfo>,
) -> Result<Frame, RenderError> {
    options.validate()?;
    let geom = &print.geometry;
    let subject = super::framing::FeatureFit::new(geom);
    let legend = Legend::new(options, info, || colors::feature_legend(&geom.counts));
    let p = Projection::framed(
        subject.bounds,
        print.bed,
        options,
        legend.as_ref(),
        |p, b| subject.project(p, b),
    )?;
    let mut raster = super::canvas_raster(print.bed, options, &p)?;
    let mut tolerance = [arc_tolerance(&p, print.bounds); 2];
    if let Some(bounds) = subject.bounds {
        tolerance[subject.role as usize] = arc_tolerance(&p, bounds);
    }
    let serial = geom.batches.iter().map(|b| b.strokes.len()).sum::<usize>() < 16_384;
    draw_strokes(&mut raster, &p, geom, tolerance, options, serial)?;
    if let Some(legend) = legend {
        legend.draw(&mut raster);
    }
    Ok(raster.frame)
}

fn draw_strokes(
    raster: &mut Raster,
    p: &Projection,
    geom: &FeaturePaths,
    tolerance: [f64; 2],
    options: &RenderOptions,
    serial: bool,
) -> Result<(), RenderError> {
    let chunks: Vec<_> = geom.chunks().collect();
    let split =
        options.support_opacity < 1. && geom.counts[ExtrusionType::SupportMaterial as usize] != 0;
    for pass in Pass::visible(if split { options.support_opacity } else { 1. }, false) {
        let opacity = pass.opacity(options);
        let width = options.line_width;
        let tolerance = if pass == Pass::Support {
            [0.; 2]
        } else {
            tolerance
        };
        let selected = |s: &Stroke| Pass::of(s.feature, false, split) == pass;
        if serial {
            for &(b, s) in &chunks {
                project_strokes(
                    p,
                    b,
                    s,
                    tolerance,
                    selected,
                    &mut Cursor::default(),
                    usize::MAX,
                    |[a, end], ink| {
                        raster.band().line(
                            a,
                            end,
                            || ink.resolve(b),
                            width,
                            opacity,
                            pass == Pass::Opaque,
                        );
                    },
                );
            }
        } else {
            // Most chunks fit in one task. Only a genuinely large expansion
            // leaves a continuation; no preliminary scan or second tessellation.
            const LINES: usize = 8192;
            let w = f64::from(raster.frame.width);
            let h = f64::from(raster.frame.height);
            super::bands::draw_paged(
                raster,
                width,
                &chunks,
                LINES,
                |&(geom, s), cursor, lines| {
                    lines.reserve(s.len().min(LINES));
                    Ok(project_strokes(
                        p,
                        geom,
                        s,
                        tolerance,
                        selected,
                        cursor,
                        LINES,
                        |[a, b], ink| {
                            if let Some(pts) = super::clip_line(a, b, w, h, width * 0.5 + 1.) {
                                lines.push((pts, ink))
                            }
                        },
                    ))
                },
                |band, y, (pts, ink), &(geom, _)| {
                    band.paint(
                        pts,
                        y,
                        || ink.resolve(geom),
                        width,
                        opacity,
                        pass == Pass::Opaque,
                    );
                },
            )?;
        }
    }
    Ok(())
}

#[derive(Default)]
struct Cursor {
    stroke: usize,
    edge: usize,
}

#[derive(Clone, Copy)]
struct ArcLines {
    stride: usize,
    last_regular: usize,
    len: usize,
}
impl ArcLines {
    fn new(arc: crate::geometry::FeatureArc, tolerance: f64) -> Self {
        let a = arc.motion;
        let steps = a.steps as usize;
        let roundoff = (a.center[0].abs().max(a.center[1].abs()) + a.radius) * 128. * f64::EPSILON;
        let tolerance = (tolerance - roundoff).max(0.);
        let corrected = arc.end_error > tolerance * 0.5;
        let allowed = if corrected {
            tolerance
        } else {
            tolerance - arc.end_error
        };
        let stride = arc_stride(a.radius, a.sweep, steps, allowed);
        let last_regular = steps - usize::from(corrected);
        Self {
            stride,
            last_regular,
            len: last_regular.div_ceil(stride) + usize::from(corrected),
        }
    }
    fn step(self, edge: usize, steps: u32) -> u32 {
        if edge == self.len {
            steps
        } else {
            (edge * self.stride).min(self.last_regular) as u32
        }
    }
}

pub(super) fn arc_tolerance(p: &Projection, bounds: Bounds) -> f64 {
    // Bound the change in screen position per world unit over the whole box,
    // including the change in perspective scale as depth varies.
    let mut near = f64::INFINITY;
    let mut radial2 = 0f64;
    for [x, y, z] in corners(bounds).map(|pt| p.camera_point(pt)) {
        near = near.min(z);
        radial2 = radial2.max(x * x + y * y);
    }
    if near <= p.near {
        0.
    } else if p.perspective {
        0.25 * near / (p.scale * (1. + radial2.sqrt() / near))
    } else {
        0.25 / p.scale
    }
}

/// Largest canonical interval whose circular sagitta fits the world-space
/// allowance. The caller handles the radius-corrected last chord separately.
pub(super) fn arc_stride(radius: f64, sweep: f64, steps: usize, tolerance: f64) -> usize {
    let angle = (8. * tolerance / radius).sqrt().min(std::f64::consts::PI);
    ((angle / sweep.abs() * steps as f64) as usize).clamp(1, steps)
}

// A straight line can use its source stroke for shading once a pixel passes
// the depth test. Arc chord endpoints only exist here, so shade them now.
#[derive(Clone, Copy)]
enum Ink {
    Straight(u16, crate::types::ExtrusionType),
    Shaded([u8; 3]),
}
impl Ink {
    fn resolve(self, batch: &StrokeBatch) -> [u8; 3] {
        match self {
            Self::Straight(i, f) => {
                let [a, b] = batch.endpoints(i);
                tangent_color(colors::feature_color(f), a, b)
            }
            Self::Shaded(rgb) => rgb,
        }
    }
}
#[allow(clippy::too_many_arguments)]
fn project_strokes(
    p: &Projection,
    geom: &StrokeBatch,
    strokes: &[Stroke],
    tolerance: [f64; 2],
    selected: impl Fn(&Stroke) -> bool,
    cursor: &mut Cursor,
    mut left: usize,
    mut draw: impl FnMut([ScreenPoint; 2], Ink),
) -> bool {
    let mut last = None;
    while let Some(stroke) = strokes.get(cursor.stroke) {
        if !selected(stroke) {
            cursor.stroke += 1;
            continue;
        }
        if left == 0 {
            return false;
        }
        let vertex = geom.vertex(stroke);
        let [start, end] = geom.endpoints(vertex);
        let color = colors::feature_color(stroke.feature);
        let curve = stroke.arc.map(|i| {
            let arc = geom.arcs[i.get() as usize - 1];
            (
                arc.motion,
                ArcLines::new(arc, tolerance[Role::of(stroke.feature) as usize]),
            )
        });
        let edges = curve.map_or(1, |(_, l)| l.len);
        let first = cursor.edge;
        let count = left.min(edges - first);
        let next = first + count;
        let mut prev = if first == 0 {
            start
        } else {
            let (a, l) = curve.unwrap();
            a.point(start, end, l.step(first, a.steps))
        };
        let mut screen = match last {
            Some((index, s)) if index == vertex => s,
            _ => p.project(prev),
        };
        let mut line_to = |end| {
            let next = p.project(end);
            let ink = if stroke.arc.is_some() {
                Ink::Shaded(tangent_color(color, prev, end))
            } else {
                Ink::Straight(vertex, stroke.feature)
            };
            if let (Some(a), Some(b)) = (screen, next) {
                draw([a, b], ink)
            } else if let Some(points) = p.project_line(prev, end) {
                draw(points, ink);
            }
            prev = end;
            screen = next;
        };
        if let Some((a, l)) = curve {
            if l.stride == 1 {
                for (_, pt) in a.chords(start, end, first as u32..next as u32) {
                    line_to(pt);
                }
            } else {
                let mut sampler = a.chords(start, end, l.step(first, a.steps)..a.steps);
                for i in first + 1..=next {
                    line_to(sampler.seek(l.step(i, a.steps)));
                }
            }
        } else {
            line_to(end);
        }
        if next < edges {
            cursor.edge = next;
            return false;
        }
        left -= count;
        last = Some((vertex + 1, screen));
        cursor.stroke += 1;
        cursor.edge = 0;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::super::{Subject, canvas};
    use super::*;
    use crate::parser::{parse_features, parse_gcode};

    #[test]
    #[ignore = "requires GCV_BENCH_FILE; times feature framing and rendering separately from parsing"]
    fn feature_timing() {
        use std::{hint::black_box, time::Instant};
        let text = std::fs::read_to_string(std::env::var("GCV_BENCH_FILE").unwrap()).unwrap();
        let print = parse_features(&text, None).unwrap();
        let o = RenderOptions::default();
        for _ in 0..5 {
            let t = Instant::now();
            let f = super::super::framing::FeatureFit::new(&print.geometry);
            let a = t.elapsed();
            let legend = Legend::new(&o, None, || colors::feature_legend(&print.geometry.counts));
            let p = Projection::framed(f.bounds, print.bed, &o, legend.as_ref(), |p, b| {
                f.project(p, b)
            })
            .unwrap();
            let b = t.elapsed();
            let mut r = super::super::canvas_raster(print.bed, &o, &p).unwrap();
            let mut tol = [arc_tolerance(&p, print.bounds); 2];
            tol[f.role as usize] = arc_tolerance(&p, f.bounds.unwrap());
            let c = t.elapsed();
            draw_strokes(&mut r, &p, &print.geometry, tol, &o, false).unwrap();
            black_box(r);
            eprintln!(
                "feature: source bounds {a:.2?}, projected fit {:.2?}, canvas {:.2?}, strokes {:.2?}",
                b - a,
                c - b,
                t.elapsed() - c
            );
        }
    }

    fn draw(text: &str, options: &RenderOptions, compact: bool) -> Frame {
        if compact {
            render_features(&parse_features(text, None).unwrap(), options, None).unwrap()
        } else {
            super::super::render(&parse_gcode(text).unwrap(), options).unwrap()
        }
    }

    fn foreground_bounds(frame: &Frame) -> ([u32; 2], [u32; 2]) {
        let mut min = [frame.width, frame.height];
        let mut max = [0, 0];
        for (i, px) in frame.rgba.as_chunks::<4>().0.iter().enumerate() {
            if px[..3] != colors::BACKGROUND {
                let point = [i as u32 % frame.width, i as u32 / frame.width];
                for k in 0..2 {
                    min[k] = min[k].min(point[k]);
                    max[k] = max[k].max(point[k]);
                }
            }
        }
        (min, max)
    }

    #[test]
    fn supports_blend_per_line_in_front_of_the_print() {
        use crate::camera::{Camera, CameraPreset};
        for compact in [false, true] {
            let pixel = |z, repeats, support_opacity| {
                // Emit supports first: the opaque model must still be drawn underneath.
                let support = format!("G0 X0 Z{z}\nG1 X10 E1\n").repeat(repeats);
                let text = format!(
                    "M83\n;TYPE:Support interface\n{support};TYPE:Perimeter\nG0 X0 Z2\nG1 X10 E1"
                );
                let options = RenderOptions {
                    width: 101,
                    height: 81,
                    show_bed: false,
                    show_legend: false,
                    line_width: 4.,
                    support_opacity,
                    camera: Camera {
                        perspective: false,
                        ..Camera::from_preset(CameraPreset::Top)
                    },
                    ..Default::default()
                };
                let frame = draw(&text, &options, compact);
                let i = (40 * 101 + 50) * 4;
                <[u8; 3]>::try_from(&frame.rgba[i..i + 3]).unwrap()
            };
            let model = pixel(3, 1, 0.);
            let support = pixel(3, 1, 1.);
            assert_ne!(model, support);
            assert_eq!(pixel(1, 2, 0.5), model);
            let mut expected = model;
            for repeats in 1..=2 {
                expected = std::array::from_fn(|i| expected[i].midpoint(support[i]));
                let actual = pixel(3, repeats, 0.5);
                assert!((0..3).all(|i| actual[i].abs_diff(expected[i]) <= 2));
            }
        }
    }

    #[test]
    fn bed_view_fits_the_plate_and_print_without_hidden_parking_moves() {
        let options = RenderOptions {
            width: 480,
            height: 390,
            show_legend: false,
            ..Default::default()
        };
        for compact in [false, true] {
            for height in [30, 420] {
                let print =
                    format!("M83\n;TYPE:Perimeter\nG0 X125 Y100 Z1\nG1 X130 E1\nG1 Z{height} E1\n");
                let frame = draw(&print, &options, compact);
                assert!(
                    frame == draw(&(print + "G0 Y290 Z800\n"), &options, compact),
                    "parking changed the fit"
                );
                let (min, max) = foreground_bounds(&frame);
                assert!(
                    min[0] > 0
                        && min[1] > 0
                        && max[0] < frame.width - 1
                        && max[1] < frame.height - 1
                );
                assert!(
                    max[0] - min[0] > frame.width * 9 / 10
                        || max[1] - min[1] > frame.height * 9 / 10
                );
            }
        }
    }

    #[test]
    fn bedless_fit_preserves_the_full_circle_despite_purge_and_park_moves() {
        use crate::camera::{Camera, CameraPreset};
        let object = "G0 X100 Y100 Z1\n;TYPE:External perimeter\nG2 I10 E4\n";
        let purge = ";TYPE:Custom\nG0 X500 Y700\nG1 X850 E1\n";
        let options = RenderOptions {
            width: 480,
            height: 360,
            show_bed: false,
            show_legend: false,
            camera: Camera::from_preset(CameraPreset::Top),
            ..Default::default()
        };
        for compact in [false, true] {
            let clean = draw(&format!("M83\n{object}"), &options, compact);
            let with_setup = draw(
                &format!("M83\n{purge}{object}G0 X900 Y300 Z900\n"),
                &options,
                compact,
            );
            assert_eq!(clean, with_setup);
            let (min, max) = foreground_bounds(&clean);
            // A complete centered circle fills most of the shorter dimension.
            for (k, dim) in [clean.width, clean.height].into_iter().enumerate() {
                assert!(max[k] - min[k] > clean.height * 3 / 4);
                assert!(min[k] > 0 && max[k] < dim - 1);
                assert!((max[k] + min[k]).abs_diff(dim - 1) <= 2);
            }
        }
    }

    #[test]
    fn simplified_arcs_keep_original_counts_and_legend() {
        let text = "M83\nG0 X10 Z.2\n;TYPE:Perimeter\nG2 X0 Y10 I-10 P2 E1\n;TYPE:Infill\nG3 X10.001 Y0 I0 J-10 E2\nG2 Z2 I1 P2\nG1 X6 E1";
        let detailed = parse_gcode(text).unwrap();
        let compact = parse_features(text, None).unwrap();
        assert_eq!(compact.layers, detailed.total_layers());
        assert_eq!(compact.segments, detailed.total_segments());
        assert_eq!(compact.diagnostics, detailed.diagnostics);
        assert_eq!(
            colors::feature_legend(&compact.geometry.counts),
            colors::legend_entries(&detailed, crate::types::ColorMode::Feature, false)
        );
    }

    #[test]
    fn splitting_a_multi_turn_arc_preserves_every_projected_edge() {
        use std::hash::{DefaultHasher, Hasher};
        let paths =
            parse_features("G0 X10\nG3 X10.001 Y0 I-10 J0 P240 E12\nG1 X11 E13", None).unwrap();
        let o = RenderOptions {
            width: 160,
            height: 120,
            ..Default::default()
        };
        let (_, p) = canvas(paths.bed, &o, &Subject::default(), None).unwrap();
        for tolerance in [[0.; 2], [0.001; 2]] {
            let digest = |limit: usize| {
                let mut h = DefaultHasher::new();
                for (b, strokes) in paths.geometry.chunks() {
                    let mut cursor = Cursor::default();
                    loop {
                        let mut edges = 0;
                        let done = project_strokes(
                            &p,
                            b,
                            strokes,
                            tolerance,
                            |_| true,
                            &mut cursor,
                            limit,
                            |pair, ink| {
                                edges += 1;
                                for point in pair {
                                    for v in [point.x, point.y, point.metric] {
                                        h.write_u64(v.to_bits());
                                    }
                                }
                                h.write(&ink.resolve(b));
                            },
                        );
                        assert!(edges <= limit);
                        if done {
                            break;
                        }
                    }
                }
                h.finish()
            };
            assert_eq!(digest(usize::MAX), digest(super::super::bands::MAX_LINES));
        }
    }

    #[test]
    fn row_bands_preserve_crossing_strokes_and_draw_order() {
        use std::fmt::Write;

        // Two sets of zigzags cross at the same depth across multiple batches.
        let mut paths = String::from("M83\n");
        for (offset, feature) in ["Perimeter", "Infill"].into_iter().enumerate() {
            writeln!(paths, ";TYPE:{feature}").unwrap();
            for y in 0..64 {
                writeln!(paths, "G0 X0 Y{}", y + offset).unwrap();
                for x in 1..=64 {
                    writeln!(paths, "G1 X{x} Y{} E1", y + (x + offset) % 2).unwrap();
                }
            }
        }
        let print = parse_features(&paths, None).unwrap();
        let options = RenderOptions {
            width: 320,
            height: 240,
            show_legend: false,
            ..Default::default()
        };
        let draw = |threads| {
            let (mut raster, p) = canvas(print.bed, &options, &Subject::default(), None).unwrap();
            if threads == 0 {
                project_strokes(
                    &p,
                    &print.geometry.batches[0],
                    &print.geometry.batches[0].strokes,
                    [0.; 2],
                    |_| true,
                    &mut Cursor::default(),
                    usize::MAX,
                    |[a, b], c| {
                        raster.line(
                            a,
                            b,
                            c.resolve(&print.geometry.batches[0]),
                            options.line_width,
                            1.,
                            true,
                        )
                    },
                );
            } else {
                rayon::ThreadPoolBuilder::new()
                    .num_threads(threads)
                    .build()
                    .unwrap()
                    .install(|| {
                        draw_strokes(&mut raster, &p, &print.geometry, [0.; 2], &options, false)
                            .unwrap()
                    });
            }
            raster.frame.rgba
        };
        let parallel = draw(4);
        assert_eq!(parallel, draw(1));
        // Band-edge clipping can round the last bit of a coverage value.
        let error: u64 = parallel
            .iter()
            .zip(draw(0))
            .map(|(a, b)| u64::from(a.abs_diff(b)))
            .sum();
        assert!(
            error < parallel.len() as u64 / 100,
            "band seams: total channel error {error}"
        );
    }
}
