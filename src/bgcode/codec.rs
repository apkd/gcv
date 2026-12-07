use super::{BgcodeError, LoadError, fail};
use flate2::{Decompress, FlushDecompress, Status};
use std::io::BufRead;

const CHUNK: usize = 32 << 10;

/// Expand into fixed-size pieces, including for blocks larger than the normal
/// decoding window. The caller still checks the framing CRC on decoder errors.
pub(super) fn expand(
    r: &mut (impl BufRead + ?Sized),
    method: u16,
    expected: usize,
    payload: usize,
    offset: usize,
    mut emit: impl FnMut(&[u8]),
) -> Result<(), LoadError> {
    if method == 0 {
        loop {
            let b = r.fill_buf()?;
            if b.is_empty() {
                break;
            }
            let n = b.len().min(CHUNK);
            emit(&b[..n]);
            r.consume(n);
        }
    } else if method == 1 {
        if expected == 0 && payload == 0 {
            return Ok(());
        }
        let mut d = Decompress::new(true);
        let mut out = [0; CHUNK];
        loop {
            let b = r.fill_buf()?;
            let (i, o) = (d.total_in(), d.total_out());
            let n = (expected - o as usize).saturating_add(1).min(out.len());
            let flush = if b.is_empty() {
                FlushDecompress::Finish
            } else {
                FlushDecompress::None
            };
            let status = d
                .decompress(b, &mut out[..n], flush)
                .map_err(|e| fail(offset, format!("invalid DEFLATE stream: {e}")))?;
            let used = (d.total_in() - i) as usize;
            let got = (d.total_out() - o) as usize;
            r.consume(used);
            if d.total_out() <= expected as u64 {
                emit(&out[..got]);
            }
            if status == Status::StreamEnd
                && d.total_out() == expected as u64
                && d.total_in() == payload as u64
            {
                break;
            }
            if status == Status::StreamEnd
                || d.total_out() > expected as u64
                || (used == 0 && got == 0)
            {
                return Err(fail(
                    offset,
                    "DEFLATE stream is truncated, has trailing data, or does not match its declared size",
                ));
            }
        }
    } else {
        let width = if method == 2 { 11 } else { 12 };
        let mut history = [0; 4096];
        let mut out = Vec::with_capacity(CHUNK + 16);
        let (mut word, mut bits) = (0u32, 0);
        let mut produced = 0;
        loop {
            let bytes = r.fill_buf()?;
            if bytes.is_empty() {
                break;
            }
            for &byte in bytes {
                if produced == expected {
                    return Err(fail(
                        offset,
                        "Heatshrink stream has non-padding trailing data",
                    ));
                }
                word = (word << 8) | u32::from(byte);
                bits += 8;
                while bits != 0 && produced < expected {
                    let literal = (word >> (bits - 1)) & 1 != 0;
                    let n = if literal { 9 } else { width + 5 };
                    if n > bits {
                        break;
                    }
                    bits -= n;
                    let token = word >> bits;
                    if literal {
                        let c = token as u8;
                        history[produced & 4095] = c;
                        out.push(c);
                        produced += 1;
                    } else {
                        let distance = ((token as usize >> 4) & ((1 << width) - 1)) + 1;
                        let length = (token as usize & 15) + 1;
                        if length > expected - produced {
                            return Err(fail(offset, "Heatshrink output exceeds declared size"));
                        }
                        for _ in 0..length {
                            let c = history[produced.wrapping_sub(distance) & 4095];
                            history[produced & 4095] = c;
                            out.push(c);
                            produced += 1;
                        }
                    }
                    if out.len() >= CHUNK {
                        emit(&out);
                        out.clear();
                    }
                }
            }
            let n = bytes.len();
            r.consume(n);
        }
        if produced < expected {
            return Err(fail(offset, "truncated Heatshrink stream"));
        }
        if bits >= 8 || word & ((1 << bits) - 1) != 0 {
            return Err(fail(
                offset,
                "Heatshrink stream has non-padding trailing data",
            ));
        }
        emit(&out);
    }
    Ok(())
}

#[derive(Default)]
pub(super) struct MeatPack {
    enabled: bool,
    extrusion: bool,
    ff: u8,
    raw: u8,
    held: Option<u8>,
    output: Vec<u8>,
    written: usize,
}

impl MeatPack {
    fn token(&mut self, byte: u8) {
        if self.raw > 0 {
            self.output.push(byte);
            self.raw -= 1;
            if self.raw == 0
                && let Some(v) = self.held.take()
            {
                self.output.push(v);
            }
        } else if !self.enabled {
            self.output.push(byte);
        } else {
            let letters = if self.extrusion {
                b"0123456789.E\nGX\0"
            } else {
                b"0123456789. \nGX\0"
            };
            let lo = letters[(byte & 15) as usize];
            let hi = letters[(byte >> 4) as usize];
            match [lo, hi] {
                [0, 0] => self.raw = 2,
                [0, v] => {
                    self.raw = 1;
                    self.held = Some(v);
                }
                [b'\n', _] => self.output.push(b'\n'),
                [v, 0] => {
                    self.output.push(v);
                    self.raw = 1;
                }
                _ => self.output.extend([lo, hi]),
            }
        }
    }
    pub(super) fn push(
        &mut self,
        mut bytes: &[u8],
        limit: usize,
        offset: usize,
        mut emit: impl FnMut(&[u8]),
    ) -> Result<(), BgcodeError> {
        self.output.clear();
        while let Some((&byte, rest)) = bytes.split_first() {
            if self.ff == 2 {
                self.ff = 0;
                if self.raw != 0 {
                    return Err(BgcodeError::new(
                        offset,
                        "MeatPack command interrupts escaped character",
                    ));
                }
                match byte {
                    251 => self.enabled = true,
                    250 => self.enabled = false,
                    249 => {
                        self.enabled = false;
                        self.extrusion = false;
                    }
                    248 => {}
                    247 => self.extrusion = true,
                    246 => self.extrusion = false,
                    _ => return Err(BgcodeError::new(offset, "unsupported MeatPack command")),
                }
                bytes = rest;
            } else if self.ff == 1 && byte != 255 {
                self.ff = 0;
                self.token(255);
            } else if byte == 255 {
                self.ff += 1;
                bytes = rest;
            } else if !self.enabled && self.raw == 0 {
                let n = memchr::memchr(255, bytes).unwrap_or(bytes.len());
                self.output.extend_from_slice(&bytes[..n]);
                bytes = &bytes[n..];
            } else {
                self.token(byte);
                bytes = rest;
            }
            if self.output.len() > limit - self.written {
                return Err(BgcodeError::new(
                    offset,
                    "MeatPack output exceeds size limit",
                ));
            }
        }
        self.written += self.output.len();
        emit(&self.output);
        Ok(())
    }
    pub(super) fn finish(
        &mut self,
        limit: usize,
        offset: usize,
        mut emit: impl FnMut(&[u8]),
    ) -> Result<(), BgcodeError> {
        if self.ff == 2 {
            return Err(BgcodeError::new(offset, "truncated MeatPack command"));
        }
        if self.ff == 1 {
            self.output.clear();
            self.token(255);
            if self.output.len() > limit - self.written {
                return Err(BgcodeError::new(
                    offset,
                    "MeatPack output exceeds size limit",
                ));
            }
            emit(&self.output);
        }
        if self.raw != 0 || self.held.is_some() {
            return Err(BgcodeError::new(
                offset,
                "truncated MeatPack escaped character",
            ));
        }
        Ok(())
    }
}
