use super::*;
use crate::{
    camera::{Camera, CameraPreset},
    gui::tests::gpu,
    parser::parse_gcode,
    renderer::render_compact as render,
};

fn pixels(v: &Viewport) -> Vec<u8> {
    let target = v.target.as_ref().unwrap();
    let [w, h] = target.size;
    let stride = (w * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
    let buffer = v.state.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("viewport test readback"),
        size: u64::from(stride) * u64::from(h),
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let mut enc = v.state.device.create_command_encoder(&Default::default());
    let sampled = target.sampled_copy.as_ref().unwrap_or(&target.image);
    enc.copy_texture_to_buffer(
        sampled.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(stride),
                rows_per_image: None,
            },
        },
        sampled.size(),
    );
    v.state.queue.submit([enc.finish()]);
    let (tx, rx) = std::sync::mpsc::channel();
    buffer
        .slice(..)
        .map_async(wgpu::MapMode::Read, move |result| tx.send(result).unwrap());
    v.state.device.poll(wgpu::Maintain::Wait);
    rx.recv().unwrap().unwrap();
    buffer
        .slice(..)
        .get_mapped_range()
        .chunks_exact(stride as usize)
        .flat_map(|row| row[..w as usize * 4].iter().copied())
        .collect()
}

impl Viewport {
    pub(crate) fn texture_size(&self) -> [u32; 2] {
        let image = &self.target.as_ref().unwrap().image;
        [image.width(), image.height()]
    }
}

#[test]
fn viewport_agrees_with_png_across_display_controls() {
    let Some(state) = gpu() else { return };
    let reference = parse_gcode(include_str!(
        "../../../tests/fixtures/bgcode/reference.gcode"
    ))
    .unwrap();
    let model = Model::new(&state.device, reference.clone(), 1.);
    let mut view = Viewport::new(state);
    let mut o = RenderOptions {
        width: 311,
        height: 225,
        show_legend: false,
        show_bed: false,
        line_width: 3.,
        ..Default::default()
    };
    for (i, mode) in ColorMode::ALL.into_iter().enumerate() {
        o.color_mode = mode;
        o.camera = Camera::from_preset(if i % 2 == 0 {
            CameraPreset::Top
        } else {
            CameraPreset::Isometric
        });
        o.camera.perspective = i % 2 == 0;
        o.show_travel = i % 3 != 0;
        assert_eq!(
            model.legends.get(mode, o.show_travel),
            colors::legend_entries(&reference, mode, o.show_travel)
        );
        o.show_bed = i == 3;
        if i == 5 {
            o.layer_min = model.data.total_layers() - 1;
        }
        view.image(&model, &o, true, false).unwrap();
        let device = pixels(&view);
        let cpu = render(&model.data, &o).unwrap();
        assert_eq!(
            cpu.rgba,
            crate::renderer::render(&reference, &o).unwrap().rgba
        );
        let mut error = 0u64;
        let mut signal = 0u64;
        for (a, b) in device
            .as_chunks::<4>()
            .0
            .iter()
            .zip(cpu.rgba.as_chunks::<4>().0)
        {
            for c in 0..3 {
                error += u64::from(a[c].abs_diff(b[c]));
                signal += u64::from(b[c].abs_diff(BACKGROUND[c]));
            }
        }
        assert!(
            signal > 0 && error * 10 < signal,
            "{mode:?}: image error {error} / foreground signal {signal}"
        );
    }
}

#[test]
fn short_crossing_strokes_use_centerline_depth() {
    let Some(state) = gpu() else { return };
    let x = |px: f64| 50. + (px - 50.) / 0.92;
    let y = |py: f64| 50. - (py - 50.) / 0.92;
    let mut data=parse_gcode(&format!("G90\nM83\n;TYPE:Perimeter\nG0 X{} Y{} Z2\nG1 X{} Z0 E1\n;TYPE:Infill\nG0 X{} Y{} Z1.6\nG1 Y{} E1",x(50.),y(50.5),x(54.),x(50.5),y(45.),y(55.))).unwrap();
    data.bed_x = 100.;
    data.bed_y = 100.;
    let model = Model::new(&state.device, data, 1.);
    let mut v = Viewport::new(state);
    let mut o = RenderOptions {
        width: 100,
        height: 100,
        line_width: 3.,
        show_legend: false,
        camera: Camera::from_preset(CameraPreset::Top),
        ..Default::default()
    };
    o.camera.perspective = false;
    v.image(&model, &o, true, false).unwrap();
    let index = (50 * 100 + 50) * 4;
    let cpu = render(&model.data, &o).unwrap();
    let gpu = pixels(&v);
    for c in index..index + 3 {
        assert!(
            gpu[c].abs_diff(cpu.rgba[c]) < 3,
            "crossing pixel: GPU {:?}, CPU {:?}",
            &gpu[index..index + 3],
            &cpu.rgba[index..index + 3]
        );
    }
}

#[test]
fn translucent_supports_match_png_in_scalar_and_feature_views() {
    let Some(state) = gpu() else { return };
    let data = parse_gcode("M83\n;TYPE:Support\nG0 X0 Z3\nG1 X20 E1 F3000\nG0 X0\nG1 X20 E1\n;TYPE:Perimeter\nG0 X0 Z2\nG1 X20 E1 F1200").unwrap();
    let mut v = Viewport::new(state.clone());
    for opacity in [0., 0.5, 1.] {
        let model = Model::new(&state.device, data.clone(), opacity);
        for mode in [ColorMode::Feature, ColorMode::Speed] {
            let o = RenderOptions {
                width: 101,
                height: 81,
                show_bed: false,
                show_legend: false,
                line_width: 4.,
                support_opacity: opacity,
                color_mode: mode,
                camera: Camera {
                    perspective: false,
                    ..Camera::from_preset(CameraPreset::Top)
                },
                ..Default::default()
            };
            v.image(&model, &o, true, false).unwrap();
            let i = (40 * 101 + 50) * 4;
            let gpu = pixels(&v);
            let cpu = render(&model.data, &o).unwrap();
            assert_ne!(cpu.rgba[i..i + 3], BACKGROUND);
            assert!((i..i + 3).all(|i| gpu[i].abs_diff(cpu.rgba[i]) <= 3));
        }
    }
}

#[test]
fn thin_diagonal_print_fills_the_same_view_as_the_export() {
    use std::fmt::Write;
    let Some(state) = gpu() else {
        return;
    };
    for count in [256, 8192] {
        let mut text = String::from("G90\nM83\nG0 X0 Y100\n;TYPE:Perimeter\n");
        for i in 1..=count {
            let x = 100. * i as f64 / count as f64;
            writeln!(text, "G1 X{x} Y{} E0.01", 100. - x).unwrap();
        }
        let model = Model::new(&state.device, parse_gcode(&text).unwrap(), 1.);
        let mut v = Viewport::new(state.clone());
        let mut o = RenderOptions {
            width: 500,
            height: 500,
            show_bed: false,
            show_legend: false,
            ..Default::default()
        };
        o.camera.perspective = false;
        v.image(&model, &o, true, false).unwrap();
        let height = |pixels: &[u8]| {
            pixels
                .as_chunks::<{ 500 * 4 }>()
                .0
                .iter()
                .filter(|row| {
                    row.as_chunks::<4>()
                        .0
                        .iter()
                        .any(|p| p[0].abs_diff(BACKGROUND[0]) > 30)
                })
                .count()
        };
        let export = height(&render(&model.data, &o).unwrap().rgba);
        let viewport = height(&pixels(&v));
        assert!(
            viewport > 0 && viewport.abs_diff(export) <= 2,
            "{count}: {viewport} vs {export}"
        );
    }
}

#[test]
fn hidden_travel_between_separate_islands_does_not_shrink_the_view() {
    let Some(state) = gpu() else { return };
    let mut text = String::from("G90\nM83\n;TYPE:Perimeter\n");
    for (x, y) in [(0, 100), (100, 0)] {
        use std::fmt::Write;
        writeln!(text, "G0 X{x} Y{y}").unwrap();
        text.push_str(&format!("G1 X{} E0.1\nG1 X{x} E0.1\n", x + 1).repeat(1024));
    }
    let model = Model::new(&state.device, parse_gcode(&text).unwrap(), 1.);
    let mut view = Viewport::new(state);
    let mut options = RenderOptions {
        width: 500,
        height: 500,
        show_legend: false,
        show_bed: false,
        ..Default::default()
    };
    options.camera.perspective = false;
    view.image(&model, &options, true, false).unwrap();
    let span = |rgba: &[u8]| {
        let mut rows = rgba
            .chunks_exact(options.width as usize * 4)
            .enumerate()
            .filter(|(_, row)| {
                row.as_chunks::<4>()
                    .0
                    .iter()
                    .any(|p| p[0].abs_diff(BACKGROUND[0]) > 30)
            })
            .map(|(y, _)| y);
        let first = rows.next().unwrap();
        rows.next_back().unwrap() - first
    };
    let cpu = span(&render(&model.data, &options).unwrap().rgba);
    let gpu = span(&pixels(&view));
    assert!(
        cpu.abs_diff(gpu) <= 2,
        "island span: viewport {gpu}, export {cpu}"
    );
}

#[test]
fn moving_view_keeps_layer_endpoints_and_restores_full_detail() {
    use std::fmt::Write;
    let Some(state) = gpu() else { return };
    let mut gcode = String::from("G90\nM83\n;TYPE:Perimeter\n");
    for i in 1..=8500 {
        let x = i as f64 * 0.01;
        writeln!(
            gcode,
            "G1 X{x:.3} Y{:.4} Z{x:.4} E0.01 F1200",
            (x * 0.2).sin() * 3.
        )
        .unwrap();
    }
    let model = Model::new(&state.device, parse_gcode(&gcode).unwrap(), 1.);
    let mut v = Viewport::new(state);
    let mut o = RenderOptions {
        width: 640,
        height: 360,
        show_legend: false,
        show_bed: false,
        line_width: 4.,
        layer_min: 102,
        layer_max: Some(7901),
        ..Default::default()
    };
    o.camera = Camera::from_preset(CameraPreset::Top);
    v.image(&model, &o, true, false).unwrap();
    let original = pixels(&v);
    let still = v.drawn_strokes;
    v.image(&model, &o, true, true).unwrap();
    assert!(
        v.drawn_strokes <= still && still < 7800,
        "LOD did not reduce the selected path"
    );
    let moving = pixels(&v);
    let mask = |p: &[u8; 4]| p[0].abs_diff(BACKGROUND[0]) > 40;
    let pairs = original
        .as_chunks::<4>()
        .0
        .iter()
        .zip(moving.as_chunks::<4>().0);
    let changed = pairs.clone().filter(|(a, b)| mask(a) != mask(b)).count();
    let foreground = pairs.filter(|(a, b)| mask(a) || mask(b)).count();
    assert!(
        foreground > 0 && changed * 4 < foreground,
        "moving silhouette: {changed}/{foreground}"
    );
    v.image(&model, &o, true, false).unwrap();
    assert_eq!(pixels(&v), original);
}

#[test]
fn streamed_batches_preserve_depth_and_translucent_source_order() {
    use std::fmt::Write;
    let Some(state) = gpu() else { return };
    let mut source = String::from("G90\nM83\n");
    // Alternate pen lifts, opaque and translucent strokes on many source pages.
    // Geometry cannot fit the small test pool, even in a single frame.
    for band in 0..10 {
        writeln!(
            source,
            ";TYPE:{}\nG0 Z{}",
            if band % 2 == 0 {
                "Perimeter"
            } else {
                "Support"
            },
            band % 3 + 1
        )
        .unwrap();
        for i in 0..2500 {
            writeln!(
                source,
                "G0 X{} Y{}\nG1 X{} Y{} E1",
                i % 97,
                band * 3,
                i % 97 + 1,
                band * 3 + 12
            )
            .unwrap();
        }
    }
    let a = crate::parser::parse_compact(&source, None).unwrap();
    let model = Model::new(&state.device, a, 0.5);
    let mut full = Viewport::new(state.clone());
    let mut small = Viewport::new(state);
    small.pool.limits = detail::Limits {
        slab: 256 << 10,
        resident_slots: 1,
        upload_slots: 1,
    };
    let o = RenderOptions {
        width: 128,
        height: 96,
        show_bed: false,
        show_travel: true,
        support_opacity: 0.5,
        ..Default::default()
    };
    full.image(&model, &o, true, false).unwrap();
    small.image(&model, &o, true, false).unwrap();
    assert!(full.pool.uploaded > small.pool.allocated_bytes());
    assert_eq!(pixels(&small), pixels(&full));
    assert_eq!(small.drawn_strokes, full.drawn_strokes);
}

#[test]
fn warm_pan_and_color_change_reuse_uploaded_geometry() {
    let Some(state) = gpu() else { return };
    let source = "G90\nM83\n;TYPE:Perimeter\nG0 X10\nG3 X10 I-10 P3 E2\nG1 X20 E30";
    let data = crate::parser::parse_compact(source, None).unwrap();
    let model = Model::new(&state.device, data, 1.);
    let mut view = Viewport::new(state);
    let mut o = RenderOptions {
        width: 201,
        height: 137,
        show_bed: false,
        ..Default::default()
    };
    view.image(&model, &o, true, false).unwrap();
    let bytes = view.pool.uploaded;
    assert!(bytes > 0);
    o.camera.pan = [0.02, -0.01];
    o.color_mode = ColorMode::Flow;
    view.image(&model, &o, true, false).unwrap();
    assert_eq!(view.pool.uploaded, bytes);
}

#[test]
fn distant_hidden_travel_does_not_quantize_a_millimeter_print_to_a_dot() {
    let Some(state) = gpu() else { return };
    let mut v = Viewport::new(state.clone());
    let o = RenderOptions {
        width: 181,
        height: 123,
        show_bed: false,
        show_travel: false,
        ..Default::default()
    };
    let mut render = |prefix: &str| {
        let gcode = format!("G90\nM83\n{prefix}G92 X0 Y0\n;TYPE:Perimeter\nG1 X1 E1\nG1 Y1 E1\n");
        let model = Model::new(
            &state.device,
            crate::parser::parse_compact(&gcode, None).unwrap(),
            1.,
        );
        v.image(&model, &o, true, false).unwrap();
        pixels(&v)
    };
    let local = render("");
    assert!(
        local
            .as_chunks::<4>()
            .0
            .iter()
            .any(|p| p[0].abs_diff(BACKGROUND[0]) > 50)
    );
    assert_eq!(
        local,
        render("G92 X500000000000 Y500000000000\nG0 X500000000001\n")
    );
}

#[test]
fn shallow_orthographic_near_crossing_remains_visible() {
    // Both endpoints are behind the near plane. A tiny change in depth at
    // the midpoint exposes the middle forty pixels of this line.
    let data = crate::parser::parse_compact(
        "G90\nM83\nG92 X-0.4 Z0.90001\nG1 X0 Z0.89999 E1\nG1 X0.4 Z0.90001 E1",
        None,
    )
    .unwrap();
    let (ranges, _) = colors::Legends::collect(&data);
    let scene = Scene::new(&data, ranges, 1.);
    let p = Projection {
        center: [0.; 3],
        distance: 1.,
        near: 0.1,
        basis: [[1., 0., 0.], [0., 1., 0.], [0., 0., 1.]],
        scale: 100.,
        screen_center: [50., 50.],
        perspective: false,
    };
    let view = scene::View {
        p: &p,
        moving: true,
        frame: 1,
        size: [100; 2],
        width: 1.,
    };
    let page = &scene.pages[0];
    let req = page
        .request(scene.id, &(0..data.total_segments()), Pass::Opaque, &view)
        .unwrap();
    let mesh = scene.build(&data, page, &req, &p);
    let xs: Vec<_> = mesh.vertices.iter().map(|v| v.point[0]).collect();
    assert!(
        xs.iter().copied().fold(f32::NEG_INFINITY, f32::max)
            - xs.iter().copied().fold(f32::INFINITY, f32::min)
            > 39.
    );
}

#[test]
fn selected_source_arc_mesh_stays_inside_physical_pixel_error() {
    let data = crate::parser::parse_compact(
        "G90\nM83\nG0 X110 Y100 Z10\n;TYPE:Perimeter\nG3 X100 Y110.02 I-10 P3 E3\nG1 X115 E40",
        None,
    )
    .unwrap();
    let (ranges, _) = colors::Legends::collect(&data);
    let scene = Scene::new(&data, ranges, 1.);
    let project = |p: &Projection, v: [f64; 3]| {
        let s = p.project(v).unwrap();
        [s.x, s.y]
    };
    let distance = |x: [f64; 2], [a, b]: [[f64; 2]; 2]| {
        let d = [b[0] - a[0], b[1] - a[1]];
        let t = (((x[0] - a[0]) * d[0] + (x[1] - a[1]) * d[1])
            / (d[0] * d[0] + d[1] * d[1]).max(f64::MIN_POSITIVE))
        .clamp(0., 1.);
        (x[0] - a[0] - t * d[0]).hypot(x[1] - a[1] - t * d[1])
    };
    for moving in [false, true] {
        for perspective in [false, true] {
            let o = RenderOptions {
                width: 1280,
                height: 800,
                show_bed: false,
                camera: Camera {
                    perspective,
                    ..Camera::default()
                },
                ..Default::default()
            };
            let p = Projection::new(data.bounds, [data.bed_x, data.bed_y], &o).unwrap();
            let view = scene::View {
                p: &p,
                moving,
                frame: 1,
                size: [o.width, o.height],
                width: o.line_width,
            };
            // Both cuts start inside a multi-turn source. One ends inside the
            // circle, the other at the radius-corrected commanded endpoint.
            for raw in [17..data.total_segments() / 2, 31..data.total_segments() - 1] {
                let canonical: Vec<_> = data
                    .layers
                    .raw_chunks(raw.clone())
                    .flat_map(|c| c.segments())
                    .map(|s| [project(&p, s.start), project(&p, s.end)])
                    .collect();
                let edges: Vec<_> = scene
                    .pages
                    .iter()
                    .flat_map(|page| {
                        let Some(req) = page.request(scene.id, &raw, Pass::Opaque, &view) else {
                            return Vec::new();
                        };
                        let mesh = scene.build(&data, page, &req, &p);
                        mesh.vertices
                            .windows(2)
                            .filter(|pair| pair[0].paint[7] != 255)
                            .map(|pair| {
                                [pair[0], pair[1]].map(|v| {
                                    project(
                                        &p,
                                        std::array::from_fn(|i| {
                                            req.origin[i] + f64::from(v.point[i])
                                        }),
                                    )
                                })
                            })
                            .collect()
                    })
                    .collect();
                assert!(edges.len() < canonical.len());
                for (a, b) in [
                    (canonical[0][0], edges[0][0]),
                    (canonical.last().unwrap()[1], edges.last().unwrap()[1]),
                ] {
                    assert!((a[0] - b[0]).hypot(a[1] - b[1]) < 0.001);
                }
                for (lines, reference) in [(&canonical, &edges), (&edges, &canonical)] {
                    let worst = lines
                        .iter()
                        .flat_map(|&[a, b]| [a, [(a[0] + b[0]) * 0.5, (a[1] + b[1]) * 0.5], b])
                        .map(|x| {
                            reference
                                .iter()
                                .map(|&line| distance(x, line))
                                .fold(f64::INFINITY, f64::min)
                        })
                        .fold(0., f64::max);
                    assert!(
                        worst <= if moving { 2. } else { 0.25 },
                        "{worst} px, moving={moving}, perspective={perspective}"
                    );
                }
            }
        }
    }
}

// Run with `GCV_BENCH_FILE=<file> cargo test --release orbit_timing -- --ignored --nocapture`.
#[test]
#[ignore = "requires a local printer file and a graphics adapter"]
fn orbit_timing() {
    use std::time::Instant;
    let state = gpu().expect("no graphics adapter");
    let path = std::env::var("GCV_BENCH_FILE").expect("set GCV_BENCH_FILE");
    let parse_started = Instant::now();
    let data = crate::load_compact_with_limits(&path, Default::default()).unwrap();
    let parse = parse_started.elapsed();
    let now = Instant::now();
    let support_opacity =
        std::env::var("GCV_BENCH_SUPPORT_OPACITY").map_or(1., |s| s.parse().unwrap());
    let model = Model::new(&state.device, data, support_opacity);
    let upload = now.elapsed();
    let adapter = state.adapter.get_info();
    let mut v = Viewport::new(state);
    let mut o = RenderOptions {
        width: 1280,
        height: 900,
        support_opacity,
        show_bed: false,
        show_legend: false,
        ..Default::default()
    };
    let mut submit = Vec::new();
    let mut complete = Vec::new();
    let moving = std::env::var_os("GCV_BENCH_FULL").is_none();
    let mut first = std::time::Duration::ZERO;
    let mut warm_upload = 0;
    for i in 0..10 {
        o.camera.orbit(5., 0.);
        let start = Instant::now();
        v.image(&model, &o, true, moving).unwrap();
        let sent = start.elapsed();
        v.state.device.poll(wgpu::Maintain::Wait);
        if i == 0 {
            first = start.elapsed();
            if std::env::var_os("GCV_BENCH_FIRST").is_some() {
                println!(
                    "{} ({:?}), {path}, {} canonical strokes ({} drawn), parse {parse:.2?}, prepare {upload:.2?}, first GPU-complete {first:.2?}; CPU archive {} bytes; GPU geometry high-water {} bytes (resident slabs plus staging buffers)",
                    adapter.name,
                    adapter.backend,
                    model.data.total_segments(),
                    v.drawn_strokes,
                    model.data.layers.allocated_bytes(),
                    v.pool.allocated_bytes()
                );
                return;
            }
        }
        if i == 2 {
            warm_upload = v.pool.uploaded;
        }
        if i >= 3 {
            submit.push(sent);
            complete.push(start.elapsed());
        }
    }
    submit.sort();
    complete.sort();
    println!(
        "{} ({:?}), {path}, {} segments ({} drawn): parse {parse:.2?}, prepare {upload:.2?}, median submit {:.2?}, median complete {:.2?}",
        adapter.name,
        adapter.backend,
        model.data.total_segments(),
        v.drawn_strokes,
        submit[3],
        complete[3]
    );
    println!(
        "first GPU-complete {first:.2?}; CPU archive {} bytes; GPU geometry high-water {} bytes (resident slabs plus staging buffers); warm orbit uploaded {} bytes",
        model.data.layers.allocated_bytes(),
        v.pool.allocated_bytes(),
        v.pool.uploaded - warm_upload
    );
    if model.data.total_layers() >= 10 {
        let mut frame = Vec::new();
        for i in 1..=7 {
            o.layer_min = i;
            let start = Instant::now();
            v.image(&model, &o, true, moving).unwrap();
            v.state.device.poll(wgpu::Maintain::Wait);
            frame.push(start.elapsed());
        }
        frame.sort();
        println!(
            "median layer selection and render ({} detail): {:.2?}",
            if moving { "moving" } else { "full" },
            frame[3]
        );
    }
}
