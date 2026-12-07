//! Project chunks independently. Paint disjoint rows in source order, including equal depths.
use super::{Band, Raster, RenderError, ScreenPoint};

pub(super) type Line<C> = ([ScreenPoint; 2], C);

/// Bound the output of one projection task, not just its number of source moves.
pub(super) const MAX_LINES: usize = 4096;

pub(super) fn draw<S: Sync, C: Copy + Send + Sync>(
    raster: &mut Raster,
    width: f64,
    chunks: &[S],
    project: impl Fn(&S, &mut Vec<Line<C>>) -> Result<(), RenderError> + Sync,
    paint: impl Fn(&mut Band<'_>, u32, Line<C>, &S) + Sync,
) -> Result<(), RenderError> {
    draw_paged(
        raster,
        width,
        chunks,
        MAX_LINES,
        |chunk, _: &mut (), lines| {
            project(chunk, lines)?;
            Ok(true)
        },
        paint,
    )
}

/// A producer may pause inside a source move. Paint its complete prefix and
/// resume it before painting any subsequent producer, including at equal depth.
pub(super) fn draw_paged<S: Sync, C: Copy + Send + Sync, R: Default + Send + Sync>(
    raster: &mut Raster,
    width: f64,
    chunks: &[S],
    limit: usize,
    project: impl Fn(&S, &mut R, &mut Vec<Line<C>>) -> Result<bool, RenderError> + Sync,
    paint: impl Fn(&mut Band<'_>, u32, Line<C>, &S) + Sync,
) -> Result<(), RenderError> {
    use rayon::prelude::*;
    const PACKET: usize = 32;
    let w = raster.frame.width as usize;
    let h = raster.frame.height as usize;
    let rows = h.div_ceil(128).max(4);
    let bins = h.div_ceil(rows);
    let shift = rows.trailing_zeros();
    let bin = |row: usize| {
        if rows.is_power_of_two() {
            row >> shift
        } else {
            row / rows
        }
    };
    let radius = width * 0.5;
    // Both projected lines and the packet masks live until these row bands have
    // been painted. Share a byte budget across workers, independent of resolution.
    let task_bytes =
        limit * size_of::<Line<C>>() + limit.div_ceil(PACKET) * bins * size_of::<u32>();
    let wave = (20 * 1024 * 1024 / task_bytes).clamp(1, 32);
    // Reserve the maxima exactly once: capacity doubling between waves can
    // otherwise overshoot the ledger even though every line count is bounded.
    let mut scratch: Vec<_> = (0..chunks.len().min(wave))
        .map(|_| {
            let mut lines = Vec::new();
            let mut mask = Vec::new();
            lines
                .try_reserve_exact(limit)
                .and_then(|_| mask.try_reserve_exact(limit.div_ceil(PACKET) * bins))
                .map_err(|e| RenderError(format!("projection buffer allocation failed: {e}")))?;
            Ok((lines, mask, R::default(), false))
        })
        .collect::<Result<_, RenderError>>()?;
    type Scratch<C, R> = (Vec<Line<C>>, Vec<u32>, R, bool);
    let fill =
        |(lines, index, cursor, done): &mut Scratch<C, R>, chunk: &S| -> Result<(), RenderError> {
            lines.clear();
            *done = project(chunk, cursor, lines)?;
            debug_assert!(lines.len() <= limit);
            let packets = lines.len().div_ceil(PACKET);
            index.clear();
            index.resize(packets * bins, 0u32);
            for (i, ([a, b], _)) in lines.iter().enumerate() {
                let lo = a.y.min(b.y);
                let hi = a.y.max(b.y);
                // Count rows by their pixel centers, as in Band::line.
                // Keep a rounding margin for clipping in band coordinates.
                let slack = 16. * f64::EPSILON * (lo.abs() + hi.abs() + h as f64);
                let first = bin((lo - radius - slack) as usize).min(bins);
                let end = bin(((hi + radius + 1. + slack) as usize).min(h) + rows - 1);
                if first < end {
                    let packet = i / PACKET;
                    let bit = 1 << (i % PACKET);
                    for bin in first..end {
                        index[bin * packets + packet] |= bit;
                    }
                }
            }
            Ok(())
        };
    let mut draw = |batches: &[Scratch<C, R>], part: &[S]| {
        raster
            .frame
            .rgba
            .par_chunks_mut(rows * w * 4)
            .zip(raster.depth.par_chunks_mut(rows * w))
            .enumerate()
            .for_each(|(i, (rgba, depth))| {
                let y = (i * rows) as u32;
                let height = (depth.len() / w) as u32;
                let mut band = Band {
                    width: w as u32,
                    height,
                    rgba,
                    depth,
                };
                for ((lines, index, _, _), chunk) in batches.iter().zip(part) {
                    let n = lines.len().div_ceil(PACKET);
                    for (packet, mut mask) in index[i * n..(i + 1) * n].iter().copied().enumerate()
                    {
                        while mask != 0 {
                            let line = lines[packet * PACKET + mask.trailing_zeros() as usize];
                            mask &= mask - 1;
                            paint(&mut band, y, line, chunk);
                        }
                    }
                }
            });
    };
    for part in chunks.chunks(wave) {
        let batches = &mut scratch[..part.len()];
        batches
            .par_iter_mut()
            .zip(part)
            .try_for_each(|(batch, s)| {
                batch.2 = R::default();
                fill(batch, s)
            })?;
        let mut first = 0;
        for i in 0..batches.len() {
            if !batches[i].3 {
                draw(&batches[first..=i], &part[first..=i]);
                while !batches[i].3 {
                    fill(&mut batches[i], &part[i])?;
                    draw(&batches[i..=i], &part[i..=i]);
                }
                first = i + 1;
            }
        }
        if first < batches.len() {
            draw(&batches[first..], &part[first..]);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::renderer::clip_line;

    #[test]
    fn full_frame_clipping_preserves_depth_and_translucent_line_order() {
        let mut reference = Raster::new(117, 93, [0; 4]).unwrap();
        let mut parallel = Raster::new(117, 93, [0; 4]).unwrap();
        for (width, opacity, write_depth) in [(1.5, 1., true), (0.6, 0.35, false)] {
            let mut lines = Vec::new();
            for i in 0..150 {
                let y = (i * 37 % 123) as f64;
                let z = (i % 7) as f64;
                let a = ScreenPoint {
                    x: -8.1,
                    y,
                    metric: z,
                };
                let b = ScreenPoint {
                    x: 121.9,
                    y: 103. - y,
                    metric: 7. - z,
                };
                let color = [i as u8, 255 - i as u8, 50];
                reference.line(a, b, color, width, opacity, write_depth);
                if let Some(pts) = clip_line(a, b, 117., 93., width * 0.5 + 1.) {
                    lines.push((pts, color));
                }
            }
            let chunks: Vec<_> = lines.chunks(17).collect();
            draw(
                &mut parallel,
                width,
                &chunks,
                |s, lines| {
                    lines.extend_from_slice(s);
                    Ok(())
                },
                |band, y, (pts, color), _| {
                    band.paint(pts, y, || color, width, opacity, write_depth);
                },
            )
            .unwrap();
        }
        assert_eq!(reference.frame.rgba, parallel.frame.rgba);
        assert_eq!(reference.depth, parallel.depth);
    }
}
