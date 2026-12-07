//! Replay the logical G-code without retaining large inputs in memory.
use crate::{
    LoadError, MAX_INPUT_BYTES, bgcode,
    parser::{MAX_LINE_BYTES, ParseError},
    print_info::Collector,
};
use std::{
    fs::File,
    io::{self, BufReader, Cursor, Read, Seek, Write},
    path::Path,
    str::Utf8Error,
};
use tempfile::{SpooledTempFile, spooled_tempfile};

const WINDOW: usize = 4 << 20;
pub(crate) const SPILL: usize = 2 << 20;

pub(crate) struct Source<'a> {
    data: Data<'a>,
}

enum Data<'a> {
    Borrowed(&'a [u8]),
    Owned(Vec<u8>),
    File(File, Option<blake3::Hash>),
    Pipe(Option<io::Chain<Cursor<Vec<u8>>, File>>),
    Spool(SpooledTempFile),
    Binary(SpooledTempFile, SpooledTempFile),
    BinaryFile(File),
}

struct Archive<'a, R>(R, &'a mut SpooledTempFile);
impl<R: Read> Read for Archive<'_, R> {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        let n = self.0.read(b)?;
        self.1.write_all(&b[..n])?;
        Ok(n)
    }
}

fn prefix(file: &mut File) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::with_capacity(4);
    file.take(4).read_to_end(&mut bytes)?;
    Ok(bytes)
}

impl Source<'static> {
    pub(crate) fn open(
        path: impl AsRef<Path>,
        info: Option<&mut Collector>,
    ) -> Result<Self, LoadError> {
        let mut file = File::open(path)?;
        let stat = file.metadata()?;
        if stat.len() > MAX_INPUT_BYTES {
            return Err(LoadError::TooLarge);
        }
        let magic = prefix(&mut file)?;
        if magic == b"GCDE" {
            if info.is_none() && stat.is_file() && file.rewind().is_ok() {
                return Ok(Self {
                    data: Data::BinaryFile(file),
                });
            }
            return Source::binary(Cursor::new(magic).chain(file), info);
        }
        let data = if stat.is_file() && file.rewind().is_ok() {
            if stat.len() <= SPILL as u64 {
                // Include one extra byte: a zero-length procfs entry or a growing file
                // need not actually fit the small-file fast path.
                let mut v = Vec::with_capacity(stat.len() as usize);
                (&mut file).take(SPILL as u64 + 1).read_to_end(&mut v)?;
                if v.len() <= SPILL {
                    Data::Owned(v)
                } else {
                    file.rewind()?;
                    Data::File(file, None)
                }
            } else {
                Data::File(file, None)
            }
        } else {
            Data::Pipe(Some(Cursor::new(magic).chain(file)))
        };
        Ok(Source { data })
    }
}

impl<'a> Source<'a> {
    pub(crate) fn bytes(bytes: &'a [u8], info: Option<&mut Collector>) -> Result<Self, LoadError> {
        if bytes.len() as u64 > MAX_INPUT_BYTES {
            return Err(LoadError::TooLarge);
        }
        if bytes.starts_with(b"GCDE") {
            Self::binary(bytes, info)
        } else {
            Ok(Self {
                data: Data::Borrowed(bytes),
            })
        }
    }

    fn binary(reader: impl Read, info: Option<&mut Collector>) -> Result<Self, LoadError> {
        let mut metadata = spooled_tempfile(SPILL);
        let mut body = spooled_tempfile(SPILL);
        decode_input(reader, &mut metadata, &mut body, info)?;
        Ok(Self {
            data: Data::Binary(metadata, body),
        })
    }

    pub(crate) fn visit(
        &mut self,
        f: impl FnMut(&str) -> Result<(), ParseError> + Send,
    ) -> Result<(), LoadError> {
        self.windows(true, f)
    }

    pub(crate) fn visit_final(
        &mut self,
        f: impl FnMut(&str) -> Result<(), ParseError> + Send,
    ) -> Result<(), LoadError> {
        self.windows(false, f)
    }

    fn windows(
        &mut self,
        replay: bool,
        mut f: impl FnMut(&str) -> Result<(), ParseError> + Send,
    ) -> Result<(), LoadError> {
        match &mut self.data {
            Data::Borrowed(bytes) => visit_bytes(bytes, WINDOW, f),
            Data::Owned(bytes) => visit_bytes(bytes, WINDOW, f),
            Data::Pipe(reader) => {
                let reader = reader
                    .take()
                    .ok_or_else(|| io::Error::other("non-seekable input already consumed"))?;
                if !replay {
                    return visit_reader(reader, WINDOW, &mut f, None);
                }
                let mut spool = spooled_tempfile(SPILL);
                let result = visit_reader(Archive(reader, &mut spool), WINDOW, &mut f, None);
                self.data = Data::Spool(spool);
                result
            }
            Data::Spool(spool) => {
                spool.rewind()?;
                visit_reader(spool, WINDOW, &mut f, None)
            }
            Data::BinaryFile(file) => {
                if !replay {
                    file.rewind()?;
                    let ordered =
                        bgcode::prefix_ordered(&mut BufReader::new(&mut *file)).unwrap_or(false);
                    if ordered {
                        file.rewind()?;
                        return text_windows(&mut f, None, |accept| {
                            decode_ordered(&mut *file, accept)
                        });
                    }
                }
                file.rewind()?;
                *self = Self::binary(file, None)?;
                self.windows(replay, f)
            }
            Data::Binary(metadata, body) => {
                metadata.rewind()?;
                body.rewind()?;
                visit_reader(metadata.chain(body), WINDOW, &mut f, None)
            }
            Data::File(file, fingerprint) => {
                file.rewind()?;
                if !replay && fingerprint.is_none() {
                    return visit_slabs(
                        file,
                        WINDOW,
                        rayon::current_num_threads() > 1,
                        &mut f,
                        None,
                    );
                }
                let mut hash = blake3::Hasher::new();
                let result = visit_reader(file, WINDOW, &mut f, Some(&mut hash));
                let current = hash.finalize();
                if fingerprint
                    .replace(current)
                    .is_some_and(|previous| previous != current)
                    && matches!(result, Ok(()) | Err(LoadError::Parse(_)))
                {
                    return Err(io::Error::other("input changed between parsing passes").into());
                }
                result
            }
        }
    }
}

fn decode_input(
    reader: impl Read,
    meta: &mut impl Write,
    body: &mut impl Write,
    info: Option<&mut Collector>,
) -> Result<bgcode::Decoded, LoadError> {
    let mut r = BufReader::with_capacity(64 << 10, reader.take(MAX_INPUT_BYTES + 1));
    let decoded = bgcode::read(&mut r, Default::default(), meta, body, info);
    // Even a broken header in a pipe cannot hide an oversized input.
    io::copy(&mut r, &mut io::sink())?;
    if r.get_ref().limit() == 0 {
        return Err(LoadError::TooLarge);
    }
    decoded
}

fn decode_ordered(
    reader: impl Read,
    accept: &mut (dyn FnMut(&[u8]) + Send),
) -> Result<(), LoadError> {
    struct Windows<'a>(&'a mut (dyn FnMut(&[u8]) + Send));
    impl Write for Windows<'_> {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            (self.0)(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    // Both output streams go to the same parser. The decoder flushes prefix
    // comments before the first body byte; flush the shared slab only at EOF.
    struct Ordered<'a, W>(&'a std::cell::RefCell<W>);
    impl<W: Write> Write for Ordered<'_, W> {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.borrow_mut().write(bytes)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let stream = std::cell::RefCell::new(io::BufWriter::with_capacity(WINDOW, Windows(accept)));
    let result = decode_input(reader, &mut Ordered(&stream), &mut Ordered(&stream), None)?;
    if !result.ordered {
        return Err(
            io::Error::other("binary metadata order changed between parsing passes").into(),
        );
    }
    stream.into_inner().flush()?;
    Ok(())
}

fn nul() -> LoadError {
    LoadError::Parse(ParseError {
        line: 0,
        message: "NUL byte in text G-code (binary input must be decoded first)".into(),
    })
}

fn visit_bytes(
    bytes: &[u8],
    window: usize,
    f: impl FnMut(&str) -> Result<(), ParseError> + Send,
) -> Result<(), LoadError> {
    let bytes = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes);
    let text = std::str::from_utf8(bytes).map_err(LoadError::Utf8)?;
    if memchr::memchr(0, bytes).is_some() {
        return Err(nul());
    }
    let mut f = f;
    let mut text = text.trim_start_matches('\u{feff}');
    while !text.is_empty() {
        let cut = if text.len() <= window {
            text.len()
        } else {
            memchr::memchr(b'\n', &text.as_bytes()[window..]).map_or(text.len(), |i| window + i + 1)
        };
        f(&text[..cut]).map_err(LoadError::Parse)?;
        text = &text[cut..];
    }
    Ok(())
}

/// Validate without joining input chunks just because one code point is split.
#[derive(Default)]
pub(crate) struct Utf8 {
    tail: [u8; 4],
    n: usize,
    pos: usize,
}
impl Utf8 {
    pub(crate) fn push(
        &mut self,
        mut b: &[u8],
        mut emit: impl FnMut(&str),
    ) -> Result<(), (usize, Utf8Error)> {
        if self.n != 0 {
            let width = if self.tail[0] < 0xe0 {
                2
            } else if self.tail[0] < 0xf0 {
                3
            } else {
                4
            };
            let extra = (width - self.n).min(b.len());
            self.tail[self.n..self.n + extra].copy_from_slice(&b[..extra]);
            self.n += extra;
            b = &b[extra..];
            match std::str::from_utf8(&self.tail[..self.n]) {
                Ok(s) => {
                    emit(s);
                    self.pos += self.n;
                    self.n = 0;
                }
                Err(e) if e.error_len().is_none() => return Ok(()),
                Err(e) => return Err((self.pos, e)),
            }
        }
        match std::str::from_utf8(b) {
            Ok(s) => {
                emit(s);
                self.pos += b.len();
            }
            Err(e) if e.error_len().is_none() => {
                let n = e.valid_up_to();
                emit(std::str::from_utf8(&b[..n]).unwrap());
                self.pos += n;
                let tail = &b[n..];
                self.tail[..tail.len()].copy_from_slice(tail);
                self.n = tail.len();
            }
            Err(e) => return Err((self.pos, e)),
        }
        Ok(())
    }
    pub(crate) fn finish(&self) -> Result<(), (usize, Utf8Error)> {
        std::str::from_utf8(&self.tail[..self.n])
            .map(|_| ())
            .map_err(|e| (self.pos, e))
    }
}

fn visit_reader(
    reader: impl Read + Send,
    window: usize,
    f: &mut (impl FnMut(&str) -> Result<(), ParseError> + Send),
    hash: Option<&mut blake3::Hasher>,
) -> Result<(), LoadError> {
    visit_slabs(reader, window, false, f, hash)
}

fn visit_slabs(
    reader: impl Read + Send,
    window: usize,
    ahead: bool,
    f: &mut (impl FnMut(&str) -> Result<(), ParseError> + Send),
    hash: Option<&mut blake3::Hasher>,
) -> Result<(), LoadError> {
    text_windows(f, hash, |accept| {
        let mut r = reader.take(MAX_INPUT_BYTES + 1);
        let mut storage = vec![0; window];
        let mut n = fill(&mut r, &mut storage)?;
        if ahead && n == window {
            // Read ahead by just one slab while workers interpret the previous one.
            let mut next = vec![0; window];
            while n != 0 {
                let (got, ()) = rayon::join(|| fill(&mut r, &mut next), || accept(&storage[..n]));
                std::mem::swap(&mut storage, &mut next);
                n = got?;
            }
        } else {
            while n != 0 {
                accept(&storage[..n]);
                n = fill(&mut r, &mut storage)?;
            }
        }
        Ok(())
    })
}

fn text_windows(
    f: &mut (impl FnMut(&str) -> Result<(), ParseError> + Send),
    mut hash: Option<&mut blake3::Hasher>,
    read: impl FnOnce(&mut (dyn FnMut(&[u8]) + Send)) -> Result<(), LoadError>,
) -> Result<(), LoadError> {
    let mut utf = Utf8::default();
    let mut bad = None;
    let mut has_nul = false;
    let mut error = None;
    let mut buffer = String::new();
    let mut start = true;
    let mut discard = false;
    let mut prefix = [0; 3];
    let mut total = 0usize;
    let mut accept = |bytes: &[u8]| {
        let n = bytes.len();
        if total < prefix.len() {
            let end = (total + n).min(prefix.len());
            prefix[total..end].copy_from_slice(&bytes[..end - total]);
        }
        if let Some(h) = &mut hash {
            h.update(bytes);
        }
        has_nul |= memchr::memchr(0, bytes).is_some();
        if bad.is_none() {
            bad = utf
                .push(bytes, |mut s| {
                    if error.is_some() || has_nul || s.is_empty() {
                        return;
                    }
                    if start {
                        s = s.trim_start_matches('\u{feff}');
                        start = s.is_empty();
                    }
                    if discard {
                        let Some((_, rest)) = s.split_once('\n') else {
                            return;
                        };
                        discard = false;
                        s = rest;
                    }
                    // Copy only the record that straddles consecutive windows.
                    // Pass the large complete-line interior straight to the parser.
                    if !buffer.is_empty() {
                        let newline = memchr::memchr(b'\n', s.as_bytes());
                        let end = newline.map_or(s.len(), |i| i + 1);
                        let needed = (MAX_LINE_BYTES + 2).saturating_sub(buffer.len()).min(end);
                        buffer.push_str(&s[..s.ceil_char_boundary(needed)]);
                        if newline.is_none() && buffer.len() <= MAX_LINE_BYTES + 1 {
                            return;
                        }
                        error = f(&buffer).err();
                        buffer.clear();
                        if error.is_some() {
                            return;
                        }
                        if newline.is_none() {
                            discard = true;
                            return;
                        }
                        s = &s[end..];
                    }
                    if let Some(i) = memchr::memrchr(b'\n', s.as_bytes()) {
                        error = f(&s[..=i]).err();
                        if error.is_some() {
                            return;
                        }
                        s = &s[i + 1..];
                    }
                    if s.len() > MAX_LINE_BYTES + 1 {
                        error = f(s).err();
                        discard = true;
                    } else {
                        buffer.push_str(s);
                    }
                })
                .err();
        }
        total += n;
    };
    read(&mut accept)?;
    if total as u64 > MAX_INPUT_BYTES {
        return Err(LoadError::TooLarge);
    }
    if let Some((base, e)) = bad.or_else(|| utf.finish().err()) {
        let absolute =
            (base + e.valid_up_to()).saturating_sub(usize::from(prefix == [0xef, 0xbb, 0xbf]) * 3);
        return Err(LoadError::Utf8At {
            absolute,
            source: e,
        });
    }
    if has_nul {
        return Err(nul());
    }
    if let Some(e) = error {
        return Err(LoadError::Parse(e));
    }
    if !buffer.is_empty() {
        f(&buffer).map_err(LoadError::Parse)?;
    }
    Ok(())
}

fn fill(reader: &mut impl Read, storage: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < storage.len() {
        match reader.read(&mut storage[n..]) {
            Ok(0) => break,
            Ok(c) => n += c,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{load_toolpath, parse_bytes};

    struct Short<'a>(&'a [u8], usize);
    impl Read for Short<'_> {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            let n = out.len().min(self.1);
            self.0.read(&mut out[..n])
        }
    }

    #[test]
    fn short_reads_preserve_bom_unicode_and_global_error_order() {
        let text = "\u{feff}\u{feff}; café 🟢\r\nG1 X1";
        for width in 1..=7 {
            let mut got = String::new();
            visit_reader(
                Short(text.as_bytes(), width),
                width,
                &mut |s| {
                    got.push_str(s);
                    Ok(())
                },
                None,
            )
            .unwrap();
            assert_eq!(got, text.trim_start_matches('\u{feff}'));
        }
        for suffix in [[0xff].as_slice(), &[0xe2, 0x82], &[0xe2, 0x82, b'A']] {
            let bytes = [b"\xef\xbb\xbfG1 X.\n\0".as_slice(), suffix].concat();
            let expected = parse_bytes(&bytes).unwrap_err().to_string();
            for width in [1, 2, 3, bytes.len()] {
                let err = visit_reader(
                    Short(&bytes, width),
                    width,
                    &mut |_| {
                        Err(ParseError {
                            line: 1,
                            message: "early parse error".into(),
                        })
                    },
                    None,
                )
                .unwrap_err();
                assert_eq!(err.to_string(), expected);
            }
        }
    }

    #[test]
    fn oversized_record_does_not_hide_an_earlier_error_or_late_nul() {
        let mut bytes = b"G1 X.\n".to_vec();
        bytes.extend(std::iter::repeat_n(b' ', WINDOW * 2));
        bytes.extend(b"\r\n");
        let expected = parse_bytes(&bytes).unwrap_err().to_string();
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), &bytes).unwrap();
        assert_eq!(
            load_toolpath(file.path()).unwrap_err().to_string(),
            expected
        );
        bytes.push(0);
        std::fs::write(file.path(), &bytes).unwrap();
        assert_eq!(
            load_toolpath(file.path()).unwrap_err().to_string(),
            parse_bytes(&bytes).unwrap_err().to_string()
        );
    }

    #[test]
    fn crlf_at_the_line_size_limit_matches_borrowed_text() {
        let mut line = vec![b';'; 1 << 20];
        line.extend_from_slice(b"\r\n");
        let file = tempfile::NamedTempFile::new().unwrap();
        for extra in [false, true] {
            let mut bytes = line.repeat(4);
            if extra {
                bytes.insert(1, b' ');
            }
            bytes.extend_from_slice(b"G1 X1");
            std::fs::write(file.path(), &bytes).unwrap();
            assert_eq!(
                load_toolpath(file.path()).map_err(|e| e.to_string()),
                parse_bytes(&bytes).map_err(|e| e.to_string())
            );
        }
    }

    #[test]
    fn regular_replays_detect_same_size_edits_and_use_the_observed_end() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(&vec![b' '; SPILL + 8]).unwrap();
        let mut source = Source::open(file.path(), None).unwrap();
        file.as_file_mut().set_len(16).unwrap();
        let mut observed = String::new();
        source
            .visit(|s| {
                observed.push_str(s);
                Ok(())
            })
            .unwrap();
        assert_eq!(observed.len(), 16);
        file.rewind().unwrap();
        file.write_all(b"G1 X2").unwrap();
        assert!(matches!(
            source.visit_final(|_| Ok(())),
            Err(LoadError::Io(_))
        ));
    }

    #[test]
    fn input_size_limit_precedes_invalid_binary_headers_on_streams() {
        let broken = Cursor::new(b"GCDE\xff\xff\xff\xff").chain(io::repeat(0));
        assert!(matches!(
            Source::binary(broken, None),
            Err(LoadError::TooLarge)
        ));
    }

    fn binary_fixture(blocks: &[(u16, &[u8])]) -> Vec<u8> {
        let mut bytes = b"GCDE\x01\0\0\0\x01\0".to_vec();
        for &(kind, payload) in blocks {
            let start = bytes.len();
            bytes.extend(kind.to_le_bytes());
            bytes.extend(0u16.to_le_bytes());
            bytes.extend((payload.len() as u32).to_le_bytes());
            bytes.extend(0u16.to_le_bytes());
            bytes.extend(payload);
            bytes.extend(crc32fast::hash(&bytes[start..]).to_le_bytes());
        }
        bytes
    }

    #[test]
    fn seekable_binary_uses_canonical_order_even_when_a_command_spans_blocks() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let prefix: (u16, &[u8]) = (3, b"TYPE:Infill\n");
        let g = (1, b"G".as_slice());
        let suffix = (1, b"1 X10 E1\n".as_slice());
        let ordered = binary_fixture(&[prefix, g, suffix]);
        let interleaved = binary_fixture(&[g, prefix, suffix]);
        for bytes in [&ordered, &interleaved] {
            std::fs::write(file.path(), bytes).unwrap();
            let mut source = Source::open(file.path(), None).unwrap();
            let mut parsed = String::new();
            source
                .visit_final(|s| {
                    parsed.push_str(s);
                    Ok(())
                })
                .unwrap();
            assert_eq!(parsed, bgcode::decode_bgcode(bytes).unwrap());
        }
        // A regular file can be rewritten between the speculative header walk
        // and the actual decode without changing its size or descriptor.
        std::fs::write(file.path(), ordered).unwrap();
        let mut r = File::open(file.path()).unwrap();
        assert!(bgcode::prefix_ordered(&mut BufReader::new(&mut r)).unwrap());
        std::fs::write(file.path(), interleaved).unwrap();
        r.rewind().unwrap();
        assert!(matches!(
            decode_ordered(r, &mut |_| {}),
            Err(LoadError::Io(_))
        ));
    }

    #[test]
    fn layout_probe_never_hides_an_earlier_bad_checksum() {
        let mut bytes = binary_fixture(&[(1, &[255])]);
        *bytes.last_mut().unwrap() ^= 1;
        bytes.push(255); // Truncated subsequent block header.
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), bytes).unwrap();
        let mut source = Source::open(file.path(), None).unwrap();
        let err = source.visit_final(|_| Ok(())).unwrap_err();
        assert!(matches!(err,LoadError::Binary(e) if e.offset==10 && e.message.contains("CRC32")));
    }

    #[cfg(unix)]
    #[test]
    fn named_pipes_support_text_and_compressed_binary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("input");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        for data in [
            b"G1 X1 E1\n; filament_diameter = 3".as_slice(),
            include_bytes!("../tests/fixtures/bgcode/heatshrink12-meatpack-v1.bgcode"),
        ] {
            std::thread::scope(|s| {
                let _writer = s.spawn(|| {
                    let mut pipe = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
                    for piece in data.chunks(3) {
                        pipe.write_all(piece).unwrap();
                    }
                });
                assert_eq!(load_toolpath(&path).unwrap(), parse_bytes(data).unwrap());
            });
        }
    }
}
