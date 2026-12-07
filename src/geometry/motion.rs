//! A circular source move, independent of its shared endpoints and machine settings.
use std::ops::Range;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ArcMotion {
    pub center: [f64; 2],
    pub radius: f64,
    pub angle: f64,
    pub sweep: f64,
    pub steps: u32,
    pub plane: [u8; 3],
    pub rotate: bool,
}

type Point = [f64; 3];
pub(crate) const EPS: f64 = 1e-9;

/// Interior layer ends of an irregular source arc. An endpoint run represents
/// consecutive one-chord boundaries whose heights are the exact chord endpoints.
pub(crate) enum ArcGroup {
    Endpoints { first: u32, count: u32 },
    Explicit { end: u32, z: f64 },
}

impl ArcGroup {
    pub(crate) fn len(&self) -> usize {
        match *self {
            Self::Endpoints { count, .. } => count as usize,
            Self::Explicit { .. } => 1,
        }
    }
}

impl ArcMotion {
    pub(crate) fn group_runs(
        self,
        start: Point,
        end: Point,
        mut z: f64,
    ) -> impl Iterator<Item = ArcGroup> {
        let mut ends = self
            .chords(start, end, 1..self.steps)
            .enumerate()
            .filter_map(move |(offset, (a, b))| {
                if (b[2] - a[2]).abs() <= EPS || (b[2] - z).abs() <= EPS {
                    return None;
                }
                let old = std::mem::replace(&mut z, b[2]);
                Some((1 + offset as u32, old, old.to_bits() == a[2].to_bits()))
            })
            .peekable();
        std::iter::from_fn(move || {
            let (first, z, endpoint) = ends.next()?;
            if !endpoint {
                return Some(ArcGroup::Explicit { end: first, z });
            }
            let mut count = 1;
            while ends
                .next_if(|&(i, _, exact)| exact && i == first + count)
                .is_some()
            {
                count += 1;
            }
            Some(ArcGroup::Endpoints { first, count })
        })
    }

    pub(crate) fn point(self, start: Point, end: Point, index: u32) -> Point {
        if index == 0 {
            return start;
        }
        if index == self.steps {
            return end;
        }
        self.chords(start, end, index..index).previous
    }

    /// Begin on a canonical chord boundary. The XY recurrence restarts from
    /// the exact polar angle every 32 chords, even when seeking mid-arc.
    pub(crate) fn chords(self, start: Point, end: Point, range: Range<u32>) -> Chords {
        debug_assert!(range.start <= range.end && range.end <= self.steps);
        let [u, v, _] = self.plane.map(usize::from);
        let mut cursor = Chords {
            arc: self,
            start,
            end,
            index: 0,
            stop: range.end,
            previous: start,
            radial: [start[u] - self.center[0], start[v] - self.center[1]],
            rotation: self
                .rotate
                .then(|| (self.sweep / self.steps as f64).sin_cos()),
        };
        cursor.seek(range.start);
        cursor
    }
}

pub(crate) struct Chords {
    arc: ArcMotion,
    start: Point,
    end: Point,
    index: u32,
    stop: u32,
    previous: Point,
    radial: [f64; 2],
    rotation: Option<(f64, f64)>,
}

impl Chords {
    fn direct(&self, t: f64) -> [f64; 2] {
        let (s, c) = (self.arc.angle + self.arc.sweep * t).sin_cos();
        [self.arc.radius * c, self.arc.radius * s]
    }

    fn turn(&mut self, (s, c): (f64, f64)) {
        let [x, y] = self.radial;
        self.radial = [x * c - y * s, x * s + y * c];
    }

    fn world(&self, t: f64) -> Point {
        let [x, y] = [
            self.arc.center[0] + self.radial[0],
            self.arc.center[1] + self.radial[1],
        ];
        let [u, v, w] = self.arc.plane.map(usize::from);
        let mut p = self.start;
        p[u] = x;
        p[v] = y;
        p[w] = self.start[w] + (self.end[w] - self.start[w]) * t;
        p
    }

    /// Sample monotonically increasing canonical boundaries without building
    /// intermediate 3D points. At most 31 rotations are needed, even for
    /// large rendering strides.
    pub(crate) fn seek(&mut self, i: u32) -> Point {
        debug_assert!(i >= self.index && i <= self.stop);
        if i == self.index {
            return self.previous;
        }
        if i == self.arc.steps {
            self.index = i;
            self.previous = self.end;
            return self.end;
        }
        let t = f64::from(i) / f64::from(self.arc.steps);
        if let Some(turn) = self.rotation {
            let anchor = i & !31;
            if anchor > self.index {
                self.radial = self.direct(f64::from(anchor) / f64::from(self.arc.steps));
                self.index = anchor;
            }
            for _ in self.index..i {
                self.turn(turn);
            }
        } else {
            self.radial = self.direct(t);
        }
        self.index = i;
        self.previous = self.world(t);
        self.previous
    }

    fn at(&mut self, i: u32, anchor: bool) -> Point {
        if i == self.arc.steps {
            return self.end;
        }
        let t = f64::from(i) / f64::from(self.arc.steps);
        match self.rotation {
            Some(turn) if !anchor => self.turn(turn),
            _ => self.radial = self.direct(t),
        }
        self.world(t)
    }
}

impl Iterator for Chords {
    type Item = (Point, Point);
    fn next(&mut self) -> Option<Self::Item> {
        if self.index == self.stop {
            return None;
        }
        self.index += 1;
        let p = self.at(self.index, self.index.is_multiple_of(32));
        Some((std::mem::replace(&mut self.previous, p), p))
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        let n = (self.stop - self.index) as usize;
        (n, Some(n))
    }
}
impl ExactSizeIterator for Chords {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strided_and_partial_reads_equal_the_canonical_path() {
        let start = [2.35, -0.5, -0.];
        let end = [2.350001, -0.49, 5.];
        for rotate in [false, true] {
            let a = ArcMotion {
                center: [0.35, -0.5],
                radius: 2.,
                angle: 0.,
                sweep: std::f64::consts::TAU * 3.,
                steps: 273,
                plane: [0, 1, 2],
                rotate,
            };
            let points: Vec<_> = std::iter::once(start)
                .chain(a.chords(start, end, 0..a.steps).map(|p| p.1))
                .collect();
            for stride in [1, 2, 7, 31, 32, 33, 90] {
                let mut sampler = a.chords(start, end, 3..a.steps);
                for i in (3..=a.steps).step_by(stride) {
                    let expected = points[i as usize].map(f64::to_bits);
                    assert_eq!(sampler.seek(i).map(f64::to_bits), expected);
                    assert_eq!(a.point(start, end, i).map(f64::to_bits), expected);
                }
            }
        }
    }
}
