//! Last valid slicer settings, accumulated over line-aligned input windows.
use super::{EPS, MAX_LINE_BYTES};

#[derive(Default)]
pub(super) struct Metadata {
    preset: Option<(f64, f64, f64)>,
    bed: Option<(f64, f64, bool)>,
    height: Option<f64>,
    diameter: Option<f64>,
}

impl Metadata {
    pub(super) fn scan(&mut self, mut text: &str) {
        // Most lines are moves. Only visit assignments and M862.3 commands.
        while let Some(hit) = memchr::memchr3(b'=', b'M', b'm', text.as_bytes()) {
            let start = memchr::memrchr(b'\n', &text.as_bytes()[..hit]).map_or(0, |i| i + 1);
            let end =
                memchr::memchr(b'\n', &text.as_bytes()[hit..]).map_or(text.len(), |i| hit + i);
            let line = &text[start..end];
            text = &text[(end + 1).min(text.len())..];
            if line.len() <= MAX_LINE_BYTES {
                self.line(line.trim());
            }
        }
    }

    fn line(&mut self, line: &str) {
        if line
            .get(..6)
            .is_some_and(|s| s.eq_ignore_ascii_case("M862.3"))
            && let Some(p) = line.find(['P', 'p'])
            && let Some(name) = line[p + 1..]
                .trim()
                .trim_matches('"')
                .split(['"', ';', ' '])
                .next()
            && let Some(preset) = printer_preset(name)
        {
            self.preset = Some(preset);
        }
        let Some((key, value)) = line.trim_start_matches(';').trim().split_once('=') else {
            return;
        };
        let key = key.trim();
        let value = value.trim();
        let matches = |names: &[&str]| names.iter().any(|name| key.eq_ignore_ascii_case(name));
        if matches(&["bed_shape", "print_bed_shape", "printable_area"]) {
            if let Some(bed) = bed_shape(value) {
                self.bed = Some(bed);
            }
        } else if matches(&["max_print_height", "machine_height", "printable_height"]) {
            if let Some(h) = positive(value, 1e6) {
                self.height = Some(h);
            }
        } else if key.eq_ignore_ascii_case("filament_diameter") {
            if let Some(d) = positive(value.split([',', ';']).next().unwrap().trim(), 100.) {
                self.diameter = Some(d);
            }
        } else if key.eq_ignore_ascii_case("printer_model")
            && let Some(preset) = printer_preset(value)
        {
            self.preset = Some(preset);
        }
    }

    pub(super) fn settings(&self) -> (f64, f64, f64, f64, bool) {
        let (px, py, pz) = self.preset.unwrap_or((250., 210., 220.));
        let (x, y, approximate) = self.bed.unwrap_or((px, py, false));
        (
            x,
            y,
            self.height.unwrap_or(pz),
            self.diameter.unwrap_or(1.75),
            approximate,
        )
    }
}

fn positive(s: &str, max: f64) -> Option<f64> {
    s.parse::<f64>().ok().filter(|&v| v > 0. && v <= max)
}

fn bed_shape(value: &str) -> Option<(f64, f64, bool)> {
    let points = value.split(',').filter_map(|p| {
        let (x, y) = p.trim().split_once('x')?;
        Some([x.trim().parse::<f64>().ok()?, y.trim().parse::<f64>().ok()?])
    });
    let mut lo = [f64::INFINITY; 2];
    let mut hi = [f64::NEG_INFINITY; 2];
    let mut count = 0;
    for point in points.clone() {
        for (i, v) in point.into_iter().enumerate() {
            if !v.is_finite() || v.abs() > 1e6 {
                return None;
            }
            lo[i] = lo[i].min(v);
            hi[i] = hi[i].max(v);
        }
        count += 1;
    }
    if count < 3 || lo[0] == hi[0] || lo[1] == hi[1] {
        return None;
    }
    // Verify all four corners without allocating a vertex array for a polygon.
    let mut corners = 0u8;
    if lo[0].abs() <= EPS && lo[1].abs() <= EPS {
        for [x, y] in points {
            if (x != lo[0] && x != hi[0]) || (y != lo[1] && y != hi[1]) {
                corners = 0;
                break;
            }
            corners |= 1 << (u8::from(x == hi[0]) * 2 + u8::from(y == hi[1]));
        }
    }
    Some((hi[0] - lo[0], hi[1] - lo[1], corners != 0b1111))
}

fn printer_preset(name: &str) -> Option<(f64, f64, f64)> {
    [
        (
            &["COREONE", "COREONEHF", "COREONE+", "CORE ONE"][..],
            (250., 220., 250.),
        ),
        (&["COREONEL", "CORE ONE L"][..], (300., 300., 330.)),
        (&["MK4", "MK4S", "MK3.9", "MK3.9S"][..], (250., 210., 220.)),
        (&["MK3", "MK3S", "MK3S+"][..], (250., 210., 210.)),
        (&["MINI", "MINI+"][..], (180., 180., 180.)),
        (&["XL", "XL2", "XL5"][..], (360., 360., 360.)),
    ]
    .into_iter()
    .find_map(|(names, dims)| {
        names
            .iter()
            .any(|n| n.eq_ignore_ascii_case(name))
            .then_some(dims)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_survive_windows_and_invalid_overrides() {
        let windows = [
            "M862.3 P\"MK3S+\"\n; bed_shape = 0x0,100x0,100x80,0x80,0x0\n",
            "G1 X5\n; filament_diameter = 2.85,1.75\n; max_print_height = 230\n",
            "; filament_diameter = NaN\n; bed_shape = nanx0,1x2,3x4\n",
        ];
        let mut settings = Metadata::default();
        for window in windows {
            settings.scan(window);
        }
        assert_eq!(settings.settings(), (100., 80., 230., 2.85, false));
        settings.scan("; bed_shape = 0x0,100x0,100x80,0x80,30x40\n");
        assert!(settings.settings().4);
    }
}
