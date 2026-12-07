//! Use extrusion resets, layer comments or motion commands to parse sections in
//! parallel. Only accept a section if its initial state matches the preceding
//! section's verified final state. Otherwise replay it from the correct state.
use super::*;
use crate::print_info::Collector;
use rayon::prelude::*;

const CHUNK: usize = 256 * 1024;
const OVERLAP: usize = 8192;
// Share the temporary byte allowance across active workers. Never derive it
// from the caller's whole-file logical limit.
const WAVE_BYTES: usize = 32 * 1024 * 1024;
const DETAIL_WAVE: usize = 8;

/// Checkpoint warm-up needs modal coordinates and group state, not geometry.
struct ModalProbe;
impl Geometry for ModalProbe {
    const NEEDS_FLOW: bool = false;
    fn segment(&mut self, _: Segment) {}
    fn end_layer(&mut self, _: f64) {}
    fn append_section(&mut self, _: Self) {}
    fn store_arc(
        &mut self,
        _: FeatureArc,
        _: [f64; 3],
        _: [f64; 3],
        _: ExtrusionType,
        _: bool,
    ) -> bool {
        true
    }
}

#[derive(Clone)]
struct Cursor {
    state: State,
    z: f64,
    has_lines: bool,
}

impl Cursor {
    fn at<G>(state: &State, builder: &Builder<G>) -> Self {
        Self {
            state: state.clone(),
            z: builder.z,
            has_lines: builder.group_has_lines,
        }
    }

    fn matches<G: Geometry>(&self, other: &Self) -> bool {
        // Feed, fan, temperature and filament area affect detailed segment
        // attributes only. All other modal state must agree, including signed
        // coordinate zeros, which can affect arc angles.
        let expected = State {
            feed: other.state.feed,
            temp: other.state.temp,
            fan: other.state.fan,
            filament_area: other.state.filament_area,
            ..self.state.clone()
        };
        let attributes = |s: &State| [s.feed, s.temp, s.fan, s.filament_area].map(f64::to_bits);
        (!G::NEEDS_FLOW || attributes(&self.state) == attributes(&other.state))
            && expected == other.state
            && self.state.e.to_bits() == other.state.e.to_bits()
            && expected.pos.map(f64::to_bits) == other.state.pos.map(f64::to_bits)
            && self.z.to_bits() == other.z.to_bits()
            && self.has_lines == other.has_lines
    }

    fn read<G: Geometry>(
        &mut self,
        text: &str,
        bytes: usize,
        limits: ParseLimits,
        geometry: G,
    ) -> Option<(Builder<G>, usize)> {
        let mut builder = Builder::with_geometry(geometry);
        builder.z = self.z;
        builder.group_has_lines = self.has_lines;
        builder.scratch = bytes;
        builder.limits = limits;
        let lines = read_lines(text, None, &mut self.state, &mut builder).ok()?;
        self.z = builder.z;
        self.has_lines = builder.group_has_lines;
        Some((builder, lines))
    }
}

pub(super) fn read<G: Geometry>(
    text: &str,
    info: Option<&mut Collector>,
    state: &mut State,
    out: &mut Builder<G>,
    section: &(impl Fn() -> G + Sync),
    line_base: usize,
    byte_base: usize,
) -> Result<usize, ParseError> {
    if G::ORDERED || text.len() < CHUNK || rayon::current_num_threads() == 1 {
        return read_lines_at(text, info, state, out, line_base, byte_base);
    }
    let mut parse = || {
        parallel_at(text, state, out, section, line_base).map_or_else(
            || read_lines_at(text, None, state, out, line_base, byte_base),
            Ok,
        )
    };
    if let Some(info) = info {
        rayon::join(parse, || info.scan_at(text, byte_base)).0
    } else {
        parse()
    }
}

fn checkpoints(bytes: &[u8], marker: &[u8], max_stride: usize) -> Vec<(usize, usize)> {
    let stride = (bytes.len() / (2 * rayon::current_num_threads())).clamp(32 * 1024, max_stride);
    let marker = memchr::memmem::Finder::new(marker);
    let mut joins = Vec::new();
    let mut next = 0;
    while next + stride < bytes.len() {
        let Some(pos) = marker.find(&bytes[next..]) else {
            break;
        };
        // A Z word can follow X and Y on the same line. Warm up from the
        // complete command so it establishes the new layer height.
        let at = next + pos;
        let start = if bytes[at] == b'\n' {
            at + 1
        } else {
            memchr::memrchr(b'\n', &bytes[..at]).map_or(0, |n| n + 1)
        };
        let after = (start + OVERLAP).min(bytes.len());
        let Some(newline) = memchr::memchr(b'\n', &bytes[after..]) else {
            break;
        };
        let cut = after + newline + 1;
        joins.push((start, cut));
        next = cut + stride;
    }
    joins
}

#[cfg(test)]
fn parallel<G: Geometry>(
    text: &str,
    state: &State,
    out: &mut Builder<G>,
    section: &(impl Fn() -> G + Sync),
) -> Option<usize> {
    parallel_at(text, &mut state.clone(), out, section, 0)
}

fn parallel_at<G: Geometry>(
    text: &str,
    state: &mut State,
    out: &mut Builder<G>,
    section: &(impl Fn() -> G + Sync),
    line_base: usize,
) -> Option<usize> {
    let bytes = text.as_bytes();
    // Give large, detailed prints more workers without growing the budget
    // for unverified geometry. Small inputs keep the existing section size.
    let width = rayon::current_num_threads()
        .min(bytes.len() / CHUNK)
        .clamp(DETAIL_WAVE, 32);
    let max_stride = if G::NEEDS_FLOW {
        CHUNK * DETAIL_WAVE / width
    } else {
        CHUNK.min(WAVE_BYTES / width / 10)
    };
    let (resets, joins) = [
        (true, b"\nG92 E".as_slice()),
        (true, b"\nG92E"),
        (false, b"\n;LAYER"),
        (false, b" Z"),
        (false, b"\nG1"),
    ]
    .into_iter()
    .map(|(resets, marker)| (resets, checkpoints(bytes, marker, max_stride)))
    .find(|(_, joins)| joins.len() >= 3)?;
    let remaining = ParseLimits {
        max_segments: out.limits.max_segments - out.work,
    };
    let mut seed = Cursor::at(state, out);
    // The verified prefix is final geometry, not a speculative allocation.
    let (mut joined, mut offset) =
        seed.read(&text[..joins[0].1], usize::MAX, remaining, section())?;
    if !resets && !seed.state.absolute_e {
        return None;
    }
    // Bound all unverified geometry across workers, and seed the next wave
    // from the last verified modal state.
    let wave = width;
    let section_end = |i: usize| joins.get(i + 1).map_or(text.len(), |j| j.1);
    for base in (0..joins.len()).step_by(wave) {
        let cuts = &joins[base..(base + wave).min(joins.len())];
        let scratch = WAVE_BYTES / cuts.len();
        let available = ParseLimits {
            max_segments: remaining.max_segments - joined.work,
        };
        let parts: Vec<_> = cuts
            .par_iter()
            .enumerate()
            .map(|(i, &(start, cut))| {
                let mut cursor = seed.clone();
                if i != 0 {
                    if let Some(feature) = text[..start]
                        .rsplit_terminator('\n')
                        .take(2048)
                        .filter(|s| s.starts_with(';'))
                        .find_map(parse_type_comment)
                    {
                        cursor.state.feature = feature;
                    }
                    cursor.read(
                        &text[start..cut],
                        scratch,
                        ParseLimits {
                            max_segments: remaining.max_segments.min(OVERLAP * 16),
                        },
                        ModalProbe,
                    )?;
                }
                let entry = cursor.clone();
                let end = section_end(base + i);
                let part = cursor.read(&text[cut..end], scratch, available, section())?;
                Some((entry, cursor, part))
            })
            .collect();
        for (i, candidate) in parts.into_iter().enumerate() {
            let available = ParseLimits {
                max_segments: remaining.max_segments - joined.work,
            };
            let (part, lines) = if let Some((entry, end, part)) = candidate
                && seed.matches::<G>(&entry)
            {
                seed = end;
                part
            } else {
                // A failed admission or mismatched guess does not invalidate
                // previous sections. Replay directly into verified output:
                // this section no longer needs a speculative storage slot.
                offset += read_lines_at(
                    &text[cuts[i].1..section_end(base + i)],
                    None,
                    &mut seed.state,
                    &mut joined,
                    offset,
                    0,
                )
                .ok()?;
                seed.z = joined.z;
                seed.has_lines = joined.group_has_lines;
                continue;
            };
            if part.work > available.max_segments {
                return None;
            }
            joined.index += part.index;
            if joined.index >= MAX_LAYERS {
                return None;
            }
            joined.count += part.count;
            joined.work += part.work;
            joined.z = seed.z;
            joined.group_has_lines = seed.has_lines;
            if let Some(b) = part.bounds {
                let bounds = joined.bounds.get_or_insert(b);
                bounds.include(b.min);
                bounds.include(b.max);
            }
            for (key, d) in part.diagnostics {
                joined.warn(offset + d.line, &key, d.message);
            }
            offset += lines;
            joined.geometry.append_section(part.geometry);
        }
    }
    if out.index + joined.index >= MAX_LAYERS {
        return None;
    }
    out.geometry.append_section(joined.geometry);
    out.work += joined.work;
    out.count += joined.count;
    out.index += joined.index;
    out.z = seed.z;
    out.group_has_lines = seed.has_lines;
    if let Some(b) = joined.bounds {
        let bounds = out.bounds.get_or_insert(b);
        bounds.include(b.min);
        bounds.include(b.max);
    }
    for (key, d) in joined.diagnostics {
        out.warn(line_base + d.line, &key, d.message);
    }
    *state = seed.state;
    Some(offset)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::PreviewPaths;
    use std::fmt::Write;

    fn sample(relative: bool) -> String {
        let mut text = String::from(if relative { "M83\n" } else { "M82\n" });
        let moves = "G1 X1 Y2 E1\nG2 I1 E2\nG1 X2 Y3 E3\n".repeat(800);
        for layer in 0..48 {
            if relative {
                text.push_str("G92 E0\n");
            } else {
                writeln!(text, ";LAYER:{layer}").unwrap();
            }
            writeln!(text, "G1 Z{layer}\n;TYPE:Perimeter").unwrap();
            if layer == 17 {
                // A modal change persists across sections. The speculative
                // start no longer agrees; replay must preserve relative XYZ.
                text.push_str("G91\nG38\n");
            }
            if layer == 36 {
                text.push_str("G90\nM206 X1\n");
            }
            text.push_str(&moves);
        }
        text
    }

    #[test]
    fn joined_sections_match_serial_geometry_and_diagnostics() {
        let absolute = sample(false);
        let unmarked = absolute.replace(";LAYER:", "; group ");
        for text in [
            sample(true),
            sample(true).replace("G92 E", "G92E"),
            absolute,
            unmarked.replace("G1 Z", "G1Z"),
            unmarked,
        ] {
            let mut reference = Builder::<FeaturePaths>::new();
            read_lines(&text, None, &mut State::default(), &mut reference).unwrap();
            let mut result = Builder::<FeaturePaths>::new();
            assert!(
                parallel(
                    &text,
                    &State::default(),
                    &mut result,
                    &FeaturePaths::default
                )
                .is_some()
            );
            let strokes = |g: FeaturePaths| {
                g.batches.into_iter().flat_map(|batch| {
                    (0..batch.strokes.len()).map(move |i| {
                        let s = &batch.strokes[i];
                        let [start, end] = batch.endpoints(batch.vertex(s));
                        (
                            start,
                            end,
                            s.feature,
                            s.arc.map(|i| batch.arcs[i.get() as usize - 1]),
                        )
                    })
                })
            };
            assert_eq!(reference.geometry.counts, result.geometry.counts);
            assert!(strokes(reference.geometry).eq(strokes(result.geometry)));
            assert_eq!(reference.bounds, result.bounds);
            assert_eq!(reference.index, result.index);
            assert_eq!(reference.count, result.count);
            assert_eq!(reference.diagnostics, result.diagnostics);
        }
    }

    #[test]
    fn detailed_sections_preserve_chord_attributes_and_layer_boundaries() {
        let mut text = String::from("M83\nM104 S215\nG1 F1800\n");
        for i in 0..64 {
            writeln!(text, "G92 E0\nG1 Z{}\n;TYPE:Perimeter", i / 3).unwrap();
            match i {
                5 => text.push_str("M106 S127\nM104 S-0\nG38\n"),
                17 => text.push_str("M200 D2.85\nG1 F1200\n"),
                40 => text.push_str("M107\nM200 D0\n"),
                _ => {}
            }
            text.push_str(&"G1 X3 Y2 E1\nG1 X4 Y3 E1\n".repeat(512));
            text.push_str("G3 X3 Y4 I-1 Z0.5 E1\n");
        }
        let mut serial = Builder::<LayerTable>::new();
        let lines = read_lines(&text, None, &mut State::default(), &mut serial).unwrap();
        let mut joined = Builder::<LayerTable>::new();
        assert_eq!(
            parallel(&text, &State::default(), &mut joined, &LayerTable::default),
            Some(lines)
        );
        for builder in [&mut serial, &mut joined] {
            builder.geometry.finish(builder.z);
        }
        assert_eq!(serial.geometry, joined.geometry);
        assert!(
            serial
                .geometry
                .segments()
                .iter()
                .zip(joined.geometry.segments())
                .all(|(a, b)| a.temperature.to_bits() == b.temperature.to_bits())
        );
        assert_eq!(serial.bounds, joined.bounds);
        assert_eq!(serial.diagnostics, joined.diagnostics);
        let compact = parse_compact(&text, None).unwrap();
        assert_eq!(compact.total_segments(), serial.count);
        assert!(
            compact
                .segments()
                .zip(serial.geometry.segments())
                .all(|(a, b)| a == *b && a.temperature.to_bits() == b.temperature.to_bits())
        );
        assert!(
            compact
                .layers
                .layer_ranges()
                .map(|(z, r)| (z, r.len()))
                .eq(serial
                    .geometry
                    .iter()
                    .map(|l| (l.z_height, l.segments.len())))
        );
        // Some cuts fall in the middle of a layer. Selecting it must return
        // every chord, including travel moves and their original color values.
        #[cfg(feature = "gui")]
        for layer in serial.geometry.iter() {
            let segments = compact
                .layers
                .chunks(layer.layer_index..layer.layer_index + 1)
                .flat_map(|c| c.segments());
            assert!(segments.eq(layer.segments.iter().cloned()));
        }
        for mode in [
            crate::types::ColorMode::Speed,
            crate::types::ColorMode::Flow,
        ] {
            let section = || PreviewPaths::new(mode);
            let mut export = Builder::with_geometry(section());
            assert_eq!(
                parallel(&text, &State::default(), &mut export, &section),
                Some(lines)
            );
            export.geometry.end_layer(export.z);
            for layer in serial.geometry.iter() {
                let range = layer.layer_index..layer.layer_index + 1;
                let actual = export
                    .geometry
                    .chunks(range)
                    .flat_map(|chunk| chunk.lines());
                assert!(
                    actual.eq(layer
                        .segments
                        .iter()
                        .map(|s| crate::geometry::PreviewLine::from_segment(s, mode)))
                );
            }
        }
    }

    #[test]
    fn conditional_blocks_can_span_parser_sections() {
        let mut text = String::from("M82\nG1 X1\n");
        let padding = format!(";LAYER:0\n;{}\n", " ".repeat(48 * 1024));
        text.push_str(&padding.repeat(8));
        text.push_str("if move.axes[0].homed\n");
        for _ in 0..24 {
            text.push_str(&padding);
            text.push_str("    G91\n    G1 X{var.target}\n");
        }
        text.push_str("G1 X2\n");
        let mut joined = Builder::<LayerTable>::new();
        assert!(parallel(&text, &State::default(), &mut joined, &LayerTable::default).is_some());
        let expected = parse_gcode("G1 X1\nG1 X2").unwrap();
        assert!(joined.geometry.segments().iter().eq(expected.segments()));
        assert_eq!(joined.diagnostics.len(), 1);
    }

    #[test]
    fn windows_preserve_modal_state_counts_and_absolute_line_numbers() {
        let text = sample(true);
        let meta = Metadata::default();
        let mut p = Interpreter::new(FeaturePaths::default(), ParseLimits::default(), &meta);
        let mut start = 0;
        // Cut inside a layer, not at a parser or modal checkpoint.
        while let Some(nl) = text
            .as_bytes()
            .get(start + 350_000..)
            .and_then(|b| memchr::memchr(b'\n', b))
        {
            let end = start + 350_001 + nl;
            p.read(&text[start..end], None, &FeaturePaths::default)
                .unwrap();
            start = end;
        }
        p.read(&text[start..], None, &FeaturePaths::default)
            .unwrap();
        let error = p
            .read("G1 Xnot-a-number", None, &FeaturePaths::default)
            .unwrap_err();
        assert_eq!(error.line, text.lines().count() + 1);
        let windows = p.finish(meta);
        let single = parse_features(&text, None).unwrap();
        assert_eq!(windows.segments, single.segments);
        assert_eq!(windows.layers, single.layers);
        assert_eq!(windows.bounds, single.bounds);
        assert_eq!(windows.diagnostics, single.diagnostics);
        assert_eq!(windows.geometry.counts, single.geometry.counts);
    }

    #[test]
    fn retained_moves_match_canonical_coordinates_flow_and_z_groups() {
        // Cross recurrence anchors, corrected endpoints, all planes, G92
        // discontinuities and a transition from empty to one-chord layers.
        for plane in [
            "G17\nG2 I2 Z2 E3 P3",
            "G18\nG3 K2 Y2 E4 P3",
            "G19\nG2 J3 X2 E2 P3",
        ] {
            let text = format!(
                "M83\nG1 X10 Y10 F456\n{plane}\nG92 X25 Y25 Z25\nG17\nG3 X25.001 Y25.001 I3 E2\nG1 X0 Y0 E1"
            );
            let full = parse_gcode(&text).unwrap();
            let compact = parse_compact(&text, None).unwrap();
            assert_eq!(compact.bounds, full.bounds);
            assert!(
                compact
                    .layers
                    .layer_ranges()
                    .map(|(z, r)| (z.to_bits(), r.len()))
                    .eq(full
                        .layers
                        .iter()
                        .map(|l| (l.z_height.to_bits(), l.segments.len())))
            );
            assert!(compact.segments().zip(full.segments()).all(|(a, b)| a == *b
                && a.volumetric_flow.to_bits() == b.volumetric_flow.to_bits()
                && a.start.map(f64::to_bits) == b.start.map(f64::to_bits)
                && a.end.map(f64::to_bits) == b.end.map(f64::to_bits)));
        }
    }

    #[test]
    fn a_helix_with_irregular_z_rounding_keeps_its_source_arc() {
        // At this height some consecutive steps round below the grouping
        // tolerance, while others cross it. This is neither a flat arc nor
        // one group per chord.
        let text = "M83\nG0 Z4200000\nG3 I100 Z4200000.000003 E1 F600";
        let canonical = parse_gcode(text).unwrap();
        let compact = parse_compact(text, None).unwrap();
        assert!(
            canonical.total_layers() > 2 && canonical.total_layers() < canonical.total_segments()
        );
        assert!(
            compact
                .layers
                .raw_chunks(0..compact.total_segments())
                .flat_map(|c| c.moves())
                .any(|m| m.arc.is_some())
        );
        assert!(compact.segments().eq(canonical.segments().cloned()));
        assert!(
            compact
                .layers
                .layer_ranges()
                .map(|(z, r)| (z.to_bits(), r.len()))
                .eq(canonical
                    .layers
                    .iter()
                    .map(|l| (l.z_height.to_bits(), l.segments.len())))
        );
    }

    #[test]
    fn late_errors_keep_serial_line_numbers_and_limits() {
        // The final arc has many planned chords but none long enough to draw.
        // Serial parsing still checks their budget before starting that arc.
        let mut text = String::from("M83\nG2 I100 P1450 E10\n");
        let padding = format!("G92 E0\n;{}\n", " ".repeat(CHUNK / 2));
        text.push_str(&padding.repeat(12));
        text.push_str("G2 I.000000002 P10000 E10\n");
        let limits = ParseLimits {
            max_segments: 5_000_000,
        };
        let mut serial = Builder::<FeaturePaths>::new();
        serial.limits = limits;
        let expected = read_lines(&text, None, &mut State::default(), &mut serial).unwrap_err();
        assert_eq!(
            interpret_with_limits(&text, None, limits, FeaturePaths::default)
                .err()
                .unwrap(),
            expected
        );
    }
}
