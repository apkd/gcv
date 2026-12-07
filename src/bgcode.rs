//! Prusa binary G-code decoding, implemented in Rust.
//!
//! Framing follows libbgcode's version 1 specification. Version 2 is accepted
//! for compatibility with gcode-lib's identical framing. No external converter
//! is invoked. All block sizes and checksums, including those of unused
//! thumbnails, are checked before a decoded result is returned.
//!
//! References: <https://github.com/prusa3d/libbgcode/blob/main/doc/specifications.md>
//! and the MeatPack format described by that repository's `meatpack.cpp`.

use crate::{
    LoadError,
    input::{SPILL, Utf8},
    print_info::Collector,
};
use std::{
    borrow::Cow,
    error::Error,
    fmt,
    io::{self, BufRead, BufReader, Read, Seek, Write},
};
use tempfile::spooled_tempfile;

mod codec;

/// Resource limits apply to decompressed blocks, total decompression work,
/// and decoded text. They can be lowered by embedding applications.
#[derive(Clone, Copy, Debug)]
pub struct DecodeLimits {
    pub max_block_bytes: usize,
    pub max_total_bytes: usize,
    pub max_blocks: usize,
}

impl Default for DecodeLimits {
    fn default() -> Self {
        Self {
            max_block_bytes: 256 * 1024 * 1024,
            max_total_bytes: 512 * 1024 * 1024,
            max_blocks: 1_000_000,
        }
    }
}

/// A malformed or unsupported binary file, with its byte offset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BgcodeError {
    pub offset: usize,
    pub message: String,
}

impl BgcodeError {
    fn new(offset: usize, message: impl Into<String>) -> Self {
        Self {
            offset,
            message: message.into(),
        }
    }
}

impl fmt::Display for BgcodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "binary G-code at byte {}: {}", self.offset, self.message)
    }
}

impl Error for BgcodeError {}

fn fail(offset: usize, message: impl Into<String>) -> LoadError {
    LoadError::Binary(BgcodeError::new(offset, message))
}

/// Decode G-code blocks and preserve metadata as semicolon comments.
/// G-code blocks are concatenated without inserting newlines.
pub fn decode_bgcode(bytes: &[u8]) -> Result<String, BgcodeError> {
    decode_bgcode_with_limits(bytes, DecodeLimits::default())
}
pub fn decode_bgcode_with_limits(
    mut bytes: &[u8],
    limits: DecodeLimits,
) -> Result<String, BgcodeError> {
    let mut extract = || -> Result<String, LoadError> {
        let mut meta = spooled_tempfile(SPILL);
        let mut body = Vec::new();
        let size = read(&mut bytes, limits, &mut meta, &mut body, None)?.size;
        let n = body.len();
        let prefix = size - n;
        if prefix != 0 {
            body.reserve_exact(prefix);
            body.resize(size, 0);
            body.copy_within(..n, prefix);
            meta.rewind()?;
            meta.read_exact(&mut body[..prefix])?;
        }
        Ok(String::from_utf8(body).expect("decoder validates every text block"))
    };
    extract().map_err(|e| match e {
        LoadError::Binary(e) => e,
        other => BgcodeError::new(0, other.to_string()),
    })
}

struct Frame<'a, R> {
    raw: &'a mut R,
    pos: usize,
    checksum: bool,
    blocks: usize,
    total: usize,
    limits: DecodeLimits,
}
impl<R: Read> Frame<'_, R> {
    fn field<const N: usize>(&mut self, crc: &mut crc32fast::Hasher) -> Result<[u8; N], LoadError> {
        let mut b = [0; N];
        self.raw.read_exact(&mut b).map_err(|e| {
            if e.kind() == io::ErrorKind::UnexpectedEof {
                fail(self.pos, "truncated block or file header")
            } else {
                e.into()
            }
        })?;
        self.pos += N;
        crc.update(&b);
        Ok(b)
    }
    fn u16(&mut self, c: &mut crc32fast::Hasher) -> Result<u16, LoadError> {
        Ok(u16::from_le_bytes(self.field(c)?))
    }
    fn u32(&mut self, c: &mut crc32fast::Hasher) -> Result<u32, LoadError> {
        Ok(u32::from_le_bytes(self.field(c)?))
    }
}

struct Payload<R> {
    raw: R,
    crc: Option<crc32fast::Hasher>,
}
impl<R: Read> Read for Payload<R> {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        let n = self.raw.read(b)?;
        if let Some(c) = &mut self.crc {
            c.update(&b[..n]);
        }
        Ok(n)
    }
}

struct Output<'a, W> {
    raw: &'a mut W,
    left: usize,
    offset: usize,
}
impl<W: Write> Output<'_, W> {
    fn append(&mut self, b: &[u8]) -> Result<(), LoadError> {
        self.left = self
            .left
            .checked_sub(b.len())
            .ok_or_else(|| fail(self.offset, "decoded text exceeds size limit"))?;
        self.raw.write_all(b)?;
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct Block {
    kind: u16,
    method: u16,
    enc: u16,
    size: usize,
    raw_len: usize,
    offset: usize,
}

impl Block {
    fn decode(
        self,
        src: &mut dyn BufRead,
        limit: usize,
        dst: &mut impl Write,
    ) -> Result<usize, LoadError> {
        let Self {
            kind,
            method,
            enc,
            size,
            raw_len,
            offset,
        } = self;
        if kind == 5 {
            codec::expand(src, method, raw_len, size, offset, |_| {})?;
            return Ok(0);
        }
        let mut utf = Utf8::default();
        let mut invalid = false;
        let mut output_error = None;
        let mut meat_error = None;
        let mut out = Output {
            raw: dst,
            left: limit,
            offset,
        };
        let mut mp = codec::MeatPack::default();
        let mut text = |b: &[u8]| {
            if !invalid {
                invalid = utf.push(b, |_| {}).is_err();
            }
            if output_error.is_none() {
                output_error = out.append(b).err();
            }
        };
        let meat = kind == 1 && matches!(enc, 1 | 2);
        codec::expand(src, method, raw_len, size, offset, |b| {
            if meat {
                if meat_error.is_none() {
                    meat_error = mp.push(b, limit, offset, &mut text).err();
                }
            } else {
                text(b);
            }
        })?;
        if kind == 1 && enc > 2 {
            return Err(fail(offset, "unsupported G-code encoding"));
        }
        if meat {
            if let Some(e) = meat_error {
                return Err(LoadError::Binary(e));
            }
            mp.finish(limit, offset, &mut text)
                .map_err(LoadError::Binary)?;
        }
        if invalid || utf.finish().is_err() {
            return Err(fail(
                offset,
                if kind == 1 {
                    "G-code block is not valid UTF-8"
                } else {
                    "metadata block is not valid UTF-8"
                },
            ));
        }
        if let Some(e) = output_error {
            return Err(e);
        }
        Ok(limit - out.left)
    }

    fn max_text(self) -> usize {
        self.raw_len
            .saturating_mul(if self.enc == 0 { 1 } else { 2 })
    }
}

impl<R: BufRead> Frame<'_, R> {
    fn payload<T>(
        &mut self,
        b: Block,
        crc: Option<crc32fast::Hasher>,
        process: impl FnOnce(&mut dyn BufRead) -> Result<T, LoadError>,
    ) -> Result<T, LoadError> {
        let mut payload = Payload {
            raw: (&mut *self.raw).take(b.size as u64),
            crc,
        };
        let mut content =
            BufReader::with_capacity((32usize << 10).min(b.size.max(1)), &mut payload);
        let result = process(&mut content);
        // Framing and checksum precede content errors even when a codec stopped early.
        io::copy(&mut content, &mut io::sink())?;
        if payload.raw.limit() != 0 {
            return Err(fail(self.pos, "truncated block or file header"));
        }
        self.pos += b.size;
        if let Some(c) = payload.crc {
            let actual = c.finalize();
            let stored = self.u32(&mut crc32fast::Hasher::new())?;
            if actual != stored {
                return Err(fail(
                    b.offset,
                    format!("CRC32 mismatch (stored {stored:08x}, calculated {actual:08x})"),
                ));
            }
        }
        result
    }
}

#[derive(Default)]
struct Wave {
    jobs: Vec<(Block, Vec<u8>)>,
    scratch: usize,
    text: usize,
}

impl Wave {
    const BUDGET: usize = 4 << 20;
    fn flush(
        &mut self,
        out: &mut impl Write,
        used: &mut usize,
        limit: usize,
    ) -> Result<(), LoadError> {
        if self.jobs.is_empty() {
            return Ok(());
        }
        let parallel = self.jobs.len() > 1
            && self.text >= 128 << 10
            && self.text <= limit - *used
            && rayon::current_num_threads() > 1;
        self.text = 0;
        self.scratch = 0;
        if parallel {
            use rayon::prelude::*;
            let texts: Vec<_> = self
                .jobs
                .par_drain(..)
                .map(|(b, bytes)| {
                    let mut dst = Vec::with_capacity(b.max_text());
                    b.decode(&mut bytes.as_slice(), b.max_text(), &mut dst)?;
                    Ok::<_, LoadError>(dst)
                })
                .collect();
            for text in texts {
                let bytes = text?;
                out.write_all(&bytes)?;
                *used += bytes.len();
            }
        } else {
            // A tight global budget can fail before a later malformed MeatPack token.
            for (b, bytes) in self.jobs.drain(..) {
                *used += b.decode(&mut bytes.as_slice(), limit - *used, out)?;
            }
        }
        Ok(())
    }
}

pub(crate) struct Decoded {
    pub(crate) size: usize,
    pub(crate) ordered: bool,
}

impl<'a, R: BufRead> Frame<'a, R> {
    fn new(raw: &'a mut R, limits: DecodeLimits) -> Result<Self, LoadError> {
        let mut r = Self {
            raw,
            pos: 0,
            checksum: false,
            blocks: 0,
            total: 0,
            limits,
        };
        let mut header = crc32fast::Hasher::new();
        if r.field::<4>(&mut header)? != *b"GCDE" {
            return Err(fail(0, "expected GCDE magic number"));
        }
        let v = r.u32(&mut header)?;
        if !matches!(v, 1 | 2) {
            return Err(fail(
                4,
                format!("unsupported version {v}; supported versions are 1 and 2"),
            ));
        }
        let checksum = r.u16(&mut header)?;
        if checksum > 1 {
            return Err(fail(8, "unsupported checksum algorithm"));
        }
        r.checksum = checksum == 1;
        Ok(r)
    }
    fn block(&mut self) -> Result<(Block, Option<crc32fast::Hasher>), LoadError> {
        let offset = self.pos;
        self.blocks += 1;
        if self.blocks > self.limits.max_blocks {
            return Err(fail(offset, "too many binary blocks"));
        }
        let mut crc = crc32fast::Hasher::new();
        let kind = self.u16(&mut crc)?;
        if kind > 5 {
            return Err(fail(offset, "unsupported block type"));
        }
        let method = self.u16(&mut crc)?;
        if method > 3 {
            return Err(fail(offset + 2, "unsupported compression method"));
        }
        let raw_len = self.u32(&mut crc)? as usize;
        let size = if method == 0 {
            raw_len
        } else {
            self.u32(&mut crc)? as usize
        };
        if raw_len > self.limits.max_block_bytes || size > self.limits.max_block_bytes {
            return Err(fail(offset, "block exceeds configured size limit"));
        }
        self.total = self
            .total
            .checked_add(raw_len)
            .filter(|n| *n <= self.limits.max_total_bytes)
            .ok_or_else(|| fail(offset, "total decompression exceeds size limit"))?;
        let enc = self.u16(&mut crc)?;
        if kind == 5 {
            let w = self.u16(&mut crc)?;
            let h = self.u16(&mut crc)?;
            if enc > 2 || w == 0 || h == 0 {
                return Err(fail(offset, "invalid thumbnail format or dimensions"));
            }
        }
        let block = Block {
            kind,
            method,
            enc,
            raw_len,
            size,
            offset,
        };
        Ok((block, self.checksum.then_some(crc)))
    }
}

/// Speculative layout check only. The actual decoder still reads and validates
/// every block in physical order, including ones whose payloads we seek past.
pub(crate) fn prefix_ordered(raw: &mut (impl BufRead + Seek)) -> Result<bool, LoadError> {
    let mut r = Frame::new(raw, Default::default())?;
    let mut body = false;
    while !r.raw.fill_buf()?.is_empty() {
        let (b, crc) = r.block()?;
        if b.kind == 1 {
            body = true;
        } else if b.kind != 5 && body {
            return Ok(false);
        }
        let n = b.size + usize::from(crc.is_some()) * 4;
        if r.pos.saturating_add(n) as u64 > crate::MAX_INPUT_BYTES {
            return Ok(false);
        }
        r.raw.seek_relative(n as i64)?;
        r.pos += n;
    }
    Ok(body)
}

/// A single physical decode. Metadata and body have independent sinks so an
/// interleaved metadata block never interrupts a G-code command.
pub(crate) fn read(
    raw: &mut impl BufRead,
    limits: DecodeLimits,
    meta: &mut impl Write,
    body: &mut impl Write,
    mut info: Option<&mut Collector>,
) -> Result<Decoded, LoadError> {
    let mut meta = io::BufWriter::new(meta);
    let mut body = io::BufWriter::new(body);
    let mut r = Frame::new(raw, limits)?;
    let (mut text_len, mut metadata_len) = (0usize, 0usize);
    let mut ordered = true;
    let mut has_body = false;
    let mut wave = Wave::default();
    let framed = (|| -> Result<(), LoadError> {
        while !r.raw.fill_buf()?.is_empty() {
            let (block, crc) = r.block()?;
            let Block {
                kind,
                method,
                enc,
                size,
                raw_len,
                offset,
            } = block;
            if kind == 1 && !has_body {
                meta.flush()?;
            }
            if kind != 1 && kind != 5 && has_body {
                ordered = false;
            }
            let charge = block
                .max_text()
                .saturating_add(size)
                .saturating_add(128 << 10);
            if kind == 1 && enc <= 2 && (method != 0 || enc != 0) && charge <= Wave::BUDGET / 2 {
                if wave.scratch + charge > Wave::BUDGET {
                    wave.flush(&mut body, &mut text_len, limits.max_total_bytes)?;
                }
                let bytes = r.payload(block, crc, |src| {
                    let mut b = vec![0; size];
                    src.read_exact(&mut b)?;
                    Ok(b)
                })?;
                wave.scratch += charge;
                wave.text += block.max_text();
                wave.jobs.push((block, bytes));
                has_body = true;
                continue;
            }
            wave.flush(&mut body, &mut text_len, limits.max_total_bytes)?;
            let limit = limits.max_total_bytes - text_len;
            if kind == 1 || kind == 5 {
                has_body |= kind == 1;
                text_len += r.payload(block, crc, |src| block.decode(src, limit, &mut body))?;
            } else {
                let mut unpacked = spooled_tempfile(SPILL);
                r.payload(block, crc, |src| block.decode(src, raw_len, &mut unpacked))?;
                let mut out = Output {
                    raw: &mut meta,
                    left: limit,
                    offset,
                };
                unpacked.rewind()?;
                let input = BufReader::new(unpacked);
                match enc {
                    0 => ini(input, &mut out, kind, &mut info)?,
                    1 => {
                        let value: serde_json::Value = serde_json::from_reader(input)
                            .map_err(|e| fail(offset, format!("invalid JSON metadata: {e}")))?;
                        json(&value, &mut out, kind, &mut info)?;
                    }
                    _ => return Err(fail(offset, "unsupported metadata encoding")),
                }
                text_len += limit - out.left;
                metadata_len += limit - out.left;
            }
        }
        Ok(())
    })();
    // A malformed following header must not take precedence over a previously queued block.
    wave.flush(&mut body, &mut text_len, limits.max_total_bytes)?;
    framed?;
    if !has_body {
        return Err(fail(r.pos, "no G-code blocks found"));
    }
    if let Some(info) = info {
        info.body_offset = metadata_len;
    }
    meta.flush()?;
    body.flush()?;
    Ok(Decoded {
        size: text_len,
        ordered,
    })
}

/// Emit a comment line without assembling an arbitrarily large INI field.
/// Hold a trailing CR only until the following byte distinguishes CRLF.
fn ini(
    mut input: impl BufRead,
    out: &mut Output<'_, impl Write>,
    kind: u16,
    info: &mut Option<&mut Collector>,
) -> Result<(), LoadError> {
    let mut prefix = false;
    let mut cr = false;
    let mut field = Vec::new();
    let mut oversized = false;
    loop {
        let bytes = input.fill_buf()?;
        let eof = bytes.is_empty();
        let newline = memchr::memchr(b'\n', bytes);
        let n = newline.unwrap_or(bytes.len());
        let mut piece = &bytes[..n];
        if info.is_some() && !oversized {
            if field.len().saturating_add(piece.len()) <= 1 << 20 {
                field.extend_from_slice(piece);
            } else {
                oversized = true;
            }
        }
        let previous_cr = cr && (!piece.is_empty() || eof);
        cr = piece.ends_with(b"\r");
        if cr {
            piece = &piece[..piece.len() - 1];
        }
        if previous_cr || !piece.is_empty() {
            if !prefix {
                out.append(b"; ")?;
                prefix = true;
            }
            if previous_cr {
                out.append(b"\r")?;
            }
            out.append(piece)?;
        }
        if eof || newline.is_some() {
            if prefix {
                out.append(b"\n")?;
            }
            if let Some(info) = info
                && !oversized
                && let Some((k, v)) = std::str::from_utf8(&field).unwrap().split_once('=')
            {
                info.binary_field(kind, k.trim(), v.trim());
            }
            field.clear();
            oversized = false;
            cr = false;
            prefix = false;
        }
        if eof {
            break;
        }
        input.consume(n + usize::from(newline.is_some()));
    }
    Ok(())
}

fn json(
    v: &serde_json::Value,
    out: &mut Output<'_, impl Write>,
    kind: u16,
    info: &mut Option<&mut Collector>,
) -> Result<(), LoadError> {
    if let Some(object) = v.as_object() {
        for (k, v) in object {
            if v.is_object() {
                json(v, out, kind, info)?;
                continue;
            }
            let text: Cow<'_, str> = match v {
                serde_json::Value::String(s) => s.as_str().into(),
                serde_json::Value::Array(a) => {
                    let mut s = String::new();
                    for (i, item) in a.iter().enumerate() {
                        if i != 0 {
                            s.push(',');
                        }
                        if let Some(v) = item.as_str() {
                            s.push_str(v);
                        } else {
                            s.push_str(&item.to_string());
                        }
                    }
                    s.into()
                }
                v => v.to_string().into(),
            };
            if let Some(info) = info {
                info.binary_json_field(kind, k, v, &text);
            }
            // Keys as well as values can contain newlines. Treat the three
            // fragments as one field, without allocating a joined copy.
            let parts = [k.as_str(), " = ", &text];
            comments(parts.into_iter(), out)?;
        }
    } else {
        comments(std::iter::once(v.to_string().as_str()), out)?;
    }
    Ok(())
}

fn comments<'a>(
    parts: impl Iterator<Item = &'a str>,
    out: &mut Output<'_, impl Write>,
) -> Result<(), LoadError> {
    let mut start = true;
    let mut cr = false;
    for part in parts {
        for piece in part.split_inclusive('\n') {
            if start {
                out.append(b"; ")?;
                start = false;
            }
            let ended = piece.ends_with('\n');
            let line = piece.strip_suffix('\n').unwrap_or(piece);
            if cr && (!ended || !line.is_empty()) {
                out.append(b"\r")?;
            }
            cr = line.ends_with('\r');
            out.append(line.strip_suffix('\r').unwrap_or(line).as_bytes())?;
            if ended {
                out.append(b"\n")?;
                start = true;
                cr = false;
            }
        }
    }
    if !start {
        if cr {
            out.append(b"\r")?;
        }
        out.append(b"\n")?;
    }
    Ok(())
}
