//! A ranged export retains only visible source moves and the scalar selected
//! for this image. Legend/range observations still cover the entire print.
#[cfg(test)]
use super::detailed::Chunk;
use super::{ArcLayers, DetailedLayers, Geometry, motion::ArcMotion};
use crate::{
    colors::{PreviewColors, segment_value},
    types::{ColorMode, ExtrusionType, Segment},
};
use std::ops::Range;

#[derive(Clone, Copy)]
#[cfg_attr(test, derive(Debug, PartialEq))]
pub(crate) struct PreviewLine {
    pub start: [f64; 3],
    pub end: [f64; 3],
    pub feature: ExtrusionType,
    pub travel: bool,
    pub value: f64,
}
impl PreviewLine {
    pub fn from_segment(s: &Segment, mode: ColorMode) -> Self {
        Self {
            start: s.start,
            end: s.end,
            feature: s.extrusion_type,
            travel: s.is_travel,
            value: segment_value(s, mode),
        }
    }
}

#[derive(Clone, Copy)]
#[cfg(test)]
pub(crate) struct PreviewChunk<'a>(Chunk<'a>, ColorMode);
#[cfg(test)]
impl<'a> PreviewChunk<'a> {
    pub fn lines(self) -> impl ExactSizeIterator<Item = PreviewLine> + 'a {
        self.0
            .segments()
            .map(move |s| PreviewLine::from_segment(&s, self.1))
    }
}
pub(crate) struct PreviewPaths {
    mode: ColorMode,
    select: Range<usize>,
    travel: bool,
    current: usize,
    colors: PreviewColors,
    data: DetailedLayers,
}
impl PreviewPaths {
    #[cfg(test)]
    pub fn new(mode: ColorMode) -> Self {
        Self::selected(mode, 0..usize::MAX, true)
    }
    pub fn selected(mode: ColorMode, select: Range<usize>, travel: bool) -> Self {
        Self {
            mode,
            select,
            travel,
            current: 0,
            colors: PreviewColors::new(mode),
            data: DetailedLayers::default(),
        }
    }
    pub fn colors(&self) -> &PreviewColors {
        &self.colors
    }
    pub fn detailed(&self) -> &DetailedLayers {
        &self.data
    }
    #[cfg(test)]
    pub fn chunks(&self, layers: Range<usize>) -> impl Iterator<Item = PreviewChunk<'_>> {
        self.data.chunks(layers).map(|c| PreviewChunk(c, self.mode))
    }
    fn select_fields(&self, s: &mut Segment) {
        if self.mode != ColorMode::Flow {
            s.volumetric_flow = 0.;
        }
        if self.mode != ColorMode::Speed {
            s.feedrate = 0.;
        }
        if self.mode != ColorMode::Fan {
            s.fan_speed = 0.;
        }
        if self.mode != ColorMode::Temperature {
            s.temperature = 0.;
        }
    }
}
impl Geometry for PreviewPaths {
    const NEEDS_FLOW: bool = true;
    const ORDERED: bool = true;
    const SOURCE_ARCS: bool = true;
    fn segment(&mut self, mut s: Segment) {
        self.colors
            .observe(s.extrusion_type, s.is_travel, segment_value(&s, self.mode));
        if self.select.contains(&self.current) && (self.travel || !s.is_travel) {
            self.select_fields(&mut s);
            self.data.segment(s);
        }
    }
    fn end_layer(&mut self, z: f64) {
        if self.select.contains(&self.current) {
            self.data.end_layer(z);
        } else {
            self.data.skip_empty_groups(1);
        }
        self.current += 1;
    }
    fn source_arc(
        &mut self,
        a: ArcMotion,
        mut s: Segment,
        numerator: f64,
        layers: ArcLayers,
    ) -> bool {
        let groups = match layers {
            ArcLayers::Flat => 0,
            ArcLayers::Each => a.steps as usize - 1,
            ArcLayers::Mixed(z) => a.group_runs(s.start, s.end, z).map(|g| g.len()).sum(),
        };
        // Even a selection strictly inside a million-chord helix needs only
        // this one source record. The layer index clips its chord interval at
        // draw time, with no materialized prefix or suffix.
        let visible = (self.travel || !s.is_travel)
            && self.select.start <= self.current + groups
            && self.select.end > self.current;
        if !s.is_travel
            && ((self.mode == ColorMode::Flow && numerator != 0.)
                || (self.mode == ColorMode::Height && (a.plane[2] != 2 || s.start[2] != s.end[2])))
        {
            let mut chord = s.clone();
            for (p, q) in a.chords(s.start, s.end, 0..a.steps) {
                chord.start = p;
                chord.end = q;
                if self.mode == ColorMode::Flow {
                    chord.volumetric_flow = numerator / (chord.length() * 60.);
                }
                self.colors.observe(
                    chord.extrusion_type,
                    false,
                    segment_value(&chord, self.mode),
                );
            }
        } else {
            self.colors.observe_n(
                s.extrusion_type,
                s.is_travel,
                segment_value(&s, self.mode),
                a.steps as usize,
            );
        }
        if visible {
            self.select_fields(&mut s);
            self.data.source_arc(
                a,
                s,
                if self.mode == ColorMode::Flow {
                    numerator
                } else {
                    0.
                },
                layers,
            );
        } else {
            self.data.skip_empty_groups(groups);
        }
        self.current += groups;
        true
    }
    fn append_section(&mut self, part: Self) {
        self.current += part.current;
        self.colors.merge(&part.colors);
        self.data.append_section(part.data);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_partial_helix_is_selected_without_storing_its_chords() {
        let text = "M83\nG3 I1 P100 Z5 E4 F600";
        let full = crate::parser::parse_gcode(text).unwrap();
        let layers = full.total_layers() / 4..full.total_layers() * 3 / 4;
        let expected = full.layers.range(layers.clone());
        let mut source = crate::input::Source::bytes(text.as_bytes(), None).unwrap();
        let print = crate::parser::interpret_source(&mut source, None, Default::default(), || {
            PreviewPaths::selected(ColorMode::Flow, layers.clone(), true)
        })
        .unwrap();
        let selected = print.geometry.detailed();
        assert!(selected.allocated_bytes() < expected.len() * size_of::<[f64; 2]>());
        let fields = |s: &Segment| (s.start, s.end, s.layer_index, s.volumetric_flow.to_bits());
        assert!(
            selected
                .chunks(layers)
                .flat_map(|c| c.segments())
                .map(|s| fields(&s))
                .eq(expected.iter().map(fields))
        );
    }
}
