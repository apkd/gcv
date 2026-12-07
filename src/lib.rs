//! G-code decoding, extraction and rendering without a display server.
//!
//! ```no_run
//! use gcv::{load_compact, renderer::{render_compact, RenderOptions}, save_png};
//! let toolpath = load_compact("part.gcode")?;
//! let frame = render_compact(&toolpath, &RenderOptions::default())?;
//! save_png(&frame, "part.png")?;
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

pub mod bgcode;
pub mod camera;
pub mod cli;
pub mod colors;
mod geometry;
#[cfg(feature = "gui")]
pub mod gui;
mod input;
pub mod parser;
mod print_info;
pub mod renderer;
pub mod types;

use std::{error::Error, fmt, path::Path};
use types::ToolpathData;

/// Input limit, applied even to growing files and non-seekable inputs.
pub const MAX_INPUT_BYTES: u64 = 512 * 1024 * 1024;

#[derive(Debug)]
pub enum LoadError {
    Io(std::io::Error),
    TooLarge,
    Utf8(std::str::Utf8Error),
    /// UTF-8 failure in a windowed input, with its absolute text offset.
    Utf8At {
        absolute: usize,
        source: std::str::Utf8Error,
    },
    Binary(bgcode::BgcodeError),
    Parse(parser::ParseError),
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "cannot read input: {e}"),
            Self::TooLarge => write!(f, "input exceeds the 512 MiB limit"),
            Self::Utf8(e) => write!(f, "text G-code is not valid UTF-8: {e}"),
            Self::Utf8At { absolute, source } => match source.error_len() {
                Some(n) => write!(
                    f,
                    "text G-code is not valid UTF-8: invalid utf-8 sequence of {n} bytes from index {absolute}"
                ),
                None => write!(
                    f,
                    "text G-code is not valid UTF-8: incomplete utf-8 byte sequence from index {absolute}"
                ),
            },
            Self::Binary(e) => write!(f, "invalid binary G-code: {e}"),
            Self::Parse(e) if e.is_resource_limit() => e.fmt(f),
            Self::Parse(e) => write!(f, "invalid G-code: {e}"),
        }
    }
}

impl Error for LoadError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            Self::Utf8(e) => Some(e),
            Self::Utf8At { source, .. } => Some(source),
            Self::Binary(e) => Some(e),
            Self::Parse(e) => Some(e),
            Self::TooLarge => None,
        }
    }
}

pub use geometry::DetailedPrint as CompactPrint;

impl From<std::io::Error> for LoadError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

/// Detect binary G-code by its magic, independent of filename extension.
pub fn load_toolpath(path: impl AsRef<Path>) -> Result<ToolpathData, LoadError> {
    load_toolpath_with_limits(path, Default::default())
}
pub fn load_toolpath_with_limits(
    path: impl AsRef<Path>,
    limits: parser::ParseLimits,
) -> Result<ToolpathData, LoadError> {
    Ok(load_print(path.as_ref(), None, limits, types::LayerTable::default)?.into_layers())
}
/// Load a toolpath for read-only access. Arcs stay compact until iterated.
///
/// ```no_run
/// let print = gcv::load_compact("part.gcode")?;
/// let distance_mm: f64 = print.segments().map(|segment| segment.length()).sum();
/// # Ok::<(), gcv::LoadError>(())
/// ```
pub fn load_compact(path: impl AsRef<Path>) -> Result<CompactPrint, LoadError> {
    load_compact_with_limits(path, Default::default())
}

/// Load a compact toolpath with a caller-selected logical segment budget.
pub fn load_compact_with_limits(
    path: impl AsRef<Path>,
    limits: parser::ParseLimits,
) -> Result<CompactPrint, LoadError> {
    Ok(load_print(
        path.as_ref(),
        None,
        limits,
        geometry::DetailedLayers::default,
    )?
    .into_layers())
}

pub(crate) fn load_print<G: geometry::Geometry>(
    path: &Path,
    mut info: Option<&mut print_info::Collector>,
    limits: parser::ParseLimits,
    section: impl Fn() -> G + Sync,
) -> Result<geometry::Print<G>, LoadError> {
    let mut source = input::Source::open(path, info.as_deref_mut())?;
    parser::interpret_source(&mut source, info, limits, section)
}

/// Decode an in-memory text or binary G-code file.
pub fn parse_bytes(bytes: &[u8]) -> Result<ToolpathData, LoadError> {
    parse_bytes_with_limits(bytes, Default::default())
}
pub fn parse_bytes_with_limits(
    bytes: &[u8],
    limits: parser::ParseLimits,
) -> Result<ToolpathData, LoadError> {
    let mut source = input::Source::bytes(bytes, None)?;
    Ok(
        parser::interpret_source(&mut source, None, limits, types::LayerTable::default)?
            .into_layers(),
    )
}

/// Write a real PNG regardless of the destination's filename extension.
pub fn save_png(frame: &renderer::Frame, path: impl AsRef<Path>) -> image::ImageResult<()> {
    image::save_buffer_with_format(
        path,
        &frame.rgba,
        frame.width,
        frame.height,
        image::ColorType::Rgba8,
        image::ImageFormat::Png,
    )
}
