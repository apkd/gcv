use crate::{
    LoadError,
    geometry::{Geometry, Print},
    parser::ParseLimits,
    types::{Diagnostic, ExtrusionType, Segment},
};
use serde::{Serialize, Serializer, ser::SerializeSeq};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    io::{self, BufWriter, Write},
    path::Path,
};

/// The two distances must be summed in file order, not summed per worker
/// and then combined: regrouping additions changes their floating-point bits.
#[derive(Default)]
pub(super) struct Accumulator {
    features: [usize; ExtrusionType::ALL.len()],
    travel_segments: usize,
    extrusion_mm: f64,
    travel_mm: f64,
    in_layer: usize,
    layers: Layers,
}

impl Geometry for Accumulator {
    const NEEDS_FLOW: bool = true;
    const ORDERED: bool = true;

    fn segment(&mut self, s: Segment) {
        self.features[s.extrusion_type as usize] += 1;
        self.in_layer += 1;
        if s.is_travel {
            self.travel_segments += 1;
            self.travel_mm += s.length();
        } else {
            self.extrusion_mm += s.length();
        }
    }

    fn end_layer(&mut self, z: f64) {
        self.layers.push(z, std::mem::take(&mut self.in_layer));
    }

    fn append_section(&mut self, _: Self) {
        unreachable!("ordered statistics cannot merge speculative sections")
    }
}

/// Helices can have hundreds of thousands of one-chord layers. Inside a
/// constant-pitch helix, successive f64 bit patterns usually advance by the
/// same stride, give or take a rounding bit. One byte records both the small
/// count and the prediction result; escapes store the original bits/count.
/// This is only an in-memory stream between the parser and the JSON writer.
#[derive(Default)]
struct Layers {
    bytes: Vec<u8>,
    prediction: Height,
    len: usize,
}

#[derive(Default)]
struct Height {
    last: u64,
    stride: u64,
}

impl Height {
    fn next(&self) -> u64 {
        self.last.wrapping_add(self.stride)
    }

    fn observe(&mut self, bits: u64) {
        self.stride = bits.wrapping_sub(self.last);
        self.last = bits;
    }
}

impl Layers {
    const LONG_COUNT: u8 = 63;

    fn push(&mut self, z: f64, count: usize) {
        let bits = z.to_bits();
        let height = match bits.wrapping_sub(self.prediction.next()) {
            0 => 0,
            1 => 1,
            u64::MAX => 2,
            _ => 3,
        };
        let short = count.min(Self::LONG_COUNT as usize) as u8;
        self.bytes.push((height << 6) | short);
        if height == 3 {
            self.bytes.extend_from_slice(&bits.to_ne_bytes());
        }
        if short == Self::LONG_COUNT {
            self.bytes.extend_from_slice(&count.to_ne_bytes());
        }
        self.prediction.observe(bits);
        self.len += 1;
    }
}

impl Serialize for Layers {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Layer {
            index: usize,
            segments: usize,
            z_height: f64,
        }
        fn take<const N: usize>(bytes: &mut &[u8]) -> [u8; N] {
            let (field, rest) = bytes.split_first_chunk().unwrap();
            *bytes = rest;
            *field
        }
        let mut bytes = self.bytes.as_slice();
        let mut prediction = Height::default();
        let mut seq = serializer.serialize_seq(Some(self.len))?;
        for index in 0..self.len {
            let [tag] = take(&mut bytes);
            let bits = match tag >> 6 {
                0 => prediction.next(),
                1 => prediction.next().wrapping_add(1),
                2 => prediction.next().wrapping_sub(1),
                _ => u64::from_ne_bytes(take(&mut bytes)),
            };
            prediction.observe(bits);
            let segments = match tag & Self::LONG_COUNT {
                Self::LONG_COUNT => usize::from_ne_bytes(take(&mut bytes)),
                n => usize::from(n),
            };
            seq.serialize_element(&Layer {
                index,
                segments,
                z_height: f64::from_bits(bits),
            })?;
        }
        seq.end()
    }
}

#[derive(Serialize)]
struct Stats<'a> {
    bed: Value,
    bounds: Value,
    diagnostics: &'a [Diagnostic],
    extrusion_distance_mm: f64,
    extrusion_segments: usize,
    features: BTreeMap<&'static str, usize>,
    file: &'a str,
    layers: &'a Layers,
    schema_version: u8,
    total_layers: usize,
    total_segments: usize,
    travel_distance_mm: f64,
    travel_segments: usize,
}

pub(super) fn load(path: &Path, limits: ParseLimits) -> Result<Print<Accumulator>, LoadError> {
    crate::load_print(path, None, limits, Accumulator::default)
}

pub(super) fn write(print: &Print<Accumulator>, file: &Path, output: impl Write) -> io::Result<()> {
    let a = &print.geometry;
    let stats = Stats {
        bed: json!({"max_z": print.max_z, "x": print.bed[0], "y": print.bed[1]}),
        bounds: json!({"max": print.bounds.max, "min": print.bounds.min}),
        diagnostics: &print.diagnostics,
        extrusion_distance_mm: a.extrusion_mm,
        extrusion_segments: print.segments - a.travel_segments,
        features: ExtrusionType::ALL
            .into_iter()
            .zip(a.features)
            .filter(|&(_, n)| n != 0)
            .map(|(f, n)| (f.label(), n))
            .collect(),
        file: &file.to_string_lossy(),
        layers: &a.layers,
        schema_version: 1,
        total_layers: print.layers,
        total_segments: print.segments,
        travel_distance_mm: a.travel_mm,
        travel_segments: a.travel_segments,
    };
    let mut out = BufWriter::new(output);
    serde_json::to_writer_pretty(&mut out, &stats)?;
    out.write_all(b"\n")?;
    out.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::parse_gcode;

    #[test]
    fn streamed_report_matches_the_public_canonical_geometry_byte_for_byte() {
        let text = concat!(
            "; empty header group\nG21\nG90\nM83\nG1 Z0.2 F4500\n",
            ";TYPE:External perimeter\nG1 X1 Y2 E.2\n",
            "G3 Z3 I-3 P2 E3\nG2 X1 Y2 I-100 E.3\n",
            // Same feature label as travel, but has positive extrusion.
            ";TYPE:Travel\nG1 X9 Y2 E1\nG92 X-2\nG1 X7 Y4\n",
            "G18\nG3 X7 Z3 I1 P2 E.7\nG54\n",
            "; filament_diameter = 2.85\n",
        );
        let data = parse_gcode(text).unwrap();
        let mut counts = BTreeMap::new();
        let mut distances = [0.; 2];
        let mut travels = 0;
        for s in data.segments() {
            *counts.entry(s.extrusion_type.label()).or_insert(0usize) += 1;
            distances[usize::from(s.is_travel)] += s.length();
            travels += usize::from(s.is_travel);
        }
        let layers: Vec<_> = data
            .layers
            .iter()
            .map(|l| {
                json!({
                    "index": l.layer_index, "segments": l.segments.len(), "z_height": l.z_height
                })
            })
            .collect();
        let expected = json!({
            "bed": {"x": data.bed_x, "y": data.bed_y, "max_z": data.max_z},
            "bounds": {"min": data.bounds.min, "max": data.bounds.max},
            "diagnostics": data.diagnostics,
            "extrusion_distance_mm": distances[0],
            "extrusion_segments": data.total_segments() - travels,
            "features": counts,
            "file": "test.gcode",
            "layers": layers,
            "schema_version": 1,
            "total_layers": data.total_layers(),
            "total_segments": data.total_segments(),
            "travel_distance_mm": distances[1],
            "travel_segments": travels,
        });
        let mut source = crate::input::Source::bytes(text.as_bytes(), None).unwrap();
        let print = crate::parser::interpret_source(
            &mut source,
            None,
            ParseLimits::default(),
            Accumulator::default,
        )
        .unwrap();
        let mut actual = Vec::new();
        write(&print, Path::new("test.gcode"), &mut actual).unwrap();
        let mut expected = serde_json::to_vec_pretty(&expected).unwrap();
        expected.push(b'\n');
        assert_eq!(
            String::from_utf8(actual).unwrap(),
            String::from_utf8(expected).unwrap()
        );
    }
}
