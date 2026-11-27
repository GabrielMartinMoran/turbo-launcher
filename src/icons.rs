//! Bounded static raster import and normalized PNG publication.
//!
//! Local files accept only static PNG, JPEG, and WebP input up to 2 MiB and
//! 1024×1024. Web imports additionally admit one validated ICO frame from an
//! ICO directory capped at 32 entries and a restricted, self-contained static
//! SVG profile capped at 64 KiB. Decoding uses explicit allocation and
//! dimension limits; accepted pixels are re-encoded as a new PNG so untrusted
//! bytes are never retained.

use std::fmt;
use std::fmt::Write as _;
use std::fs::File;
use std::io::Read;
use std::path::Path;

use image::ImageEncoder;
use resvg::{tiny_skia, usvg};
use svgtypes::{Color, PathParser, PathSegment};

/// Maximum accepted input file size.
pub const MAX_INPUT_BYTES: u64 = 2 * 1024 * 1024;
/// Upper bound for a PNG already normalized by the network worker.
pub const MAX_NORMALIZED_BYTES: u64 = 8 * 1024 * 1024;
/// Maximum accepted width or height.
pub const MAX_DIMENSION: u32 = 1024;
/// Explicit decoder allocation ceiling.
pub const MAX_DECODE_ALLOC: u64 = 64 * 1024 * 1024;
/// Largest encoded live favicon raster accepted from the browser cache.
pub const MAX_LIVE_FAVICON_BYTES: usize = 4 * 1024;
/// Largest live favicon dimension accepted by the resident decoder.
pub const MAX_LIVE_FAVICON_DIMENSION: u32 = 64;

const SVG_NAMESPACE: &str = "http://www.w3.org/2000/svg";
const MAX_SVG_BYTES: usize = 64 * 1024;
const MAX_SVG_ELEMENTS: usize = 128;
const MAX_SVG_DEPTH: usize = 12;
const MAX_SVG_ATTRIBUTES: usize = 16;
const MAX_SVG_PATH_SEGMENTS: usize = 256;
const MAX_SVG_RASTER_SEGMENTS: usize = 4096;
const MAX_SVG_XML_TAGS: usize = 264;
const MAX_SVG_XML_ATTRIBUTE_MARKERS: usize = 2048;
const SVG_PARSE_NODE_LIMIT: u32 = 1024;
const SVG_CANVAS: u32 = 128;
const MAX_SVG_COORD: f64 = 4096.0;
const MAX_SVG_STROKE_WIDTH: f64 = 512.0;
const MAX_SVG_PNG_BYTES: usize = 1024 * 1024;
const SVG_FLATTEN_DEPTH: u8 = 4;
const SVG_FLATTEN_TOLERANCE: f64 = 0.2;
const SVG_CIRCLE_KAPPA: f64 = 0.552_284_749_830_793_6;
const SVG_ALLOWED_PAINT_ATTRIBUTES: &[&str] = &[
    "fill",
    "fill-opacity",
    "fill-rule",
    "opacity",
    "stroke",
    "stroke-linecap",
    "stroke-linejoin",
    "stroke-opacity",
    "stroke-width",
];

const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
const ICO_SIGNATURE: [u8; 4] = [0, 0, 1, 0];
const ICO_HEADER_BYTES: usize = 6;
const ICO_ENTRY_BYTES: usize = 16;
const ICO_MAX_ENTRIES: usize = 32;
const ICO_TYPE_ICON: u16 = 1;
const BMP_CORE_HEADER_BYTES: u32 = 12;
const BMP_INFO_HEADER_BYTES: u32 = 40;
const BMP_V2_HEADER_BYTES: u32 = 52;
const BMP_V3_HEADER_BYTES: u32 = 56;
const BMP_V4_HEADER_BYTES: u32 = 108;
const BMP_V5_HEADER_BYTES: u32 = 124;

/// One validated image re-encoded as PNG.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalizedIcon {
    pub bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

/// One static live favicon decoded from the browser's bounded cache bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveFavicon {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Decodes one already size-bounded browser cache raster off the GTK thread.
///
/// Only static PNG, JPEG, and WebP are admitted. The rendered dimensions are
/// capped at 64×64 and the result is plain RGBA pixels, never a PNG.
pub fn decode_live_favicon(bytes: &[u8]) -> Result<LiveFavicon, IconError> {
    if bytes.len() > MAX_LIVE_FAVICON_BYTES {
        return Err(IconError::TooLarge);
    }
    if bytes.starts_with(&ICO_SIGNATURE) || looks_like_markup(bytes) {
        return Err(IconError::UnsupportedFormat);
    }
    if is_animated_container(bytes) {
        return Err(IconError::Animated);
    }
    let format = image::guess_format(bytes).map_err(|_| IconError::DecodeFailed)?;
    let format = match format {
        image::ImageFormat::Png | image::ImageFormat::Jpeg | image::ImageFormat::WebP => format,
        _ => return Err(IconError::UnsupportedFormat),
    };

    let mut reader = image::ImageReader::with_format(std::io::Cursor::new(bytes), format);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_LIVE_FAVICON_DIMENSION);
    limits.max_image_height = Some(MAX_LIVE_FAVICON_DIMENSION);
    limits.max_alloc = Some(1024 * 1024);
    reader.limits(limits);
    let image = reader.decode().map_err(decode_error)?;
    let (width, height) = (image.width(), image.height());
    if width == 0 || height == 0 {
        return Err(IconError::DecodeFailed);
    }
    if width > MAX_LIVE_FAVICON_DIMENSION || height > MAX_LIVE_FAVICON_DIMENSION {
        return Err(IconError::DimensionsTooLarge);
    }
    Ok(LiveFavicon {
        width,
        height,
        rgba: image.to_rgba8().into_raw(),
    })
}

/// Why an icon import is refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IconError {
    TooLarge,
    UnsupportedFormat,
    Animated,
    DimensionsTooLarge,
    DecodeFailed,
    SvgUnsupported,
    SvgTooComplex,
    Io(String),
}

impl fmt::Display for IconError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge => f.write_str("The image file is too large (2 MiB maximum)"),
            Self::UnsupportedFormat => f.write_str("Choose a PNG, JPEG, or WebP image"),
            Self::Animated => f.write_str("Animated images aren't supported"),
            Self::DimensionsTooLarge => f.write_str("Images must be at most 1024x1024 pixels"),
            Self::DecodeFailed => f.write_str("The image couldn't be decoded"),
            Self::SvgUnsupported => f.write_str("This SVG uses unsupported features"),
            Self::SvgTooComplex => f.write_str(
                "This SVG is too complex (64 KiB, 128 elements, depth 12, or 256 segments maximum)",
            ),
            Self::Io(reason) => write!(f, "The image file couldn't be read: {reason}"),
        }
    }
}

impl std::error::Error for IconError {}

/// Reads one local file with the input cap enforced before allocation.
///
/// Local imports deliberately keep their PNG, JPEG, and WebP format policy.
/// ICO and markup (including SVG) are admitted only for web imports, so they
/// are refused here before reaching the shared normalizer.
pub fn read_bounded(path: &Path) -> Result<Vec<u8>, IconError> {
    let file = File::open(path).map_err(|error| IconError::Io(error.to_string()))?;
    let metadata = file
        .metadata()
        .map_err(|error| IconError::Io(error.to_string()))?;
    if !metadata.is_file() {
        return Err(IconError::Io("not a regular file".to_string()));
    }
    if metadata.len() > MAX_INPUT_BYTES {
        return Err(IconError::TooLarge);
    }

    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(MAX_INPUT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| IconError::Io(error.to_string()))?;
    if bytes.len() as u64 > MAX_INPUT_BYTES {
        return Err(IconError::TooLarge);
    }
    if bytes.starts_with(&ICO_SIGNATURE) {
        return Err(IconError::UnsupportedFormat);
    }
    if looks_like_markup(&bytes) {
        return Err(IconError::UnsupportedFormat);
    }
    Ok(bytes)
}

/// Validates a web image, animation, size, and dimensions, then emits a new PNG.
///
/// Web imports admit one eligible ICO frame and a restricted static SVG profile
/// in addition to the PNG, JPEG, and WebP formats. Local files never reach ICO
/// or SVG admission because `read_bounded` keeps the local format policy
/// unchanged.
pub fn validate_and_normalize(bytes: &[u8]) -> Result<NormalizedIcon, IconError> {
    if looks_like_markup(bytes) {
        return validate_svg_icon(bytes);
    }
    validate_raster(bytes, MAX_INPUT_BYTES, true, true)
}

/// Revalidates a PNG produced by the network worker.
///
/// The normalized output may legitimately exceed the 2 MiB source cap, so a
/// separate output cap applies. The raster dimensions, animation, and decoder
/// allocation checks remain the same.
pub fn validate_normalized_png(bytes: &[u8]) -> Result<NormalizedIcon, IconError> {
    validate_raster(bytes, MAX_NORMALIZED_BYTES, false, false)
}

fn validate_raster(
    bytes: &[u8],
    input_cap: u64,
    allow_jpeg_webp: bool,
    allow_ico: bool,
) -> Result<NormalizedIcon, IconError> {
    if bytes.len() as u64 > input_cap {
        return Err(IconError::TooLarge);
    }
    if is_animated_container(bytes) {
        return Err(IconError::Animated);
    }

    let format = image::guess_format(bytes).map_err(|_| IconError::DecodeFailed)?;
    match format {
        image::ImageFormat::Png => decode_raster(bytes, image::ImageFormat::Png),
        image::ImageFormat::Jpeg | image::ImageFormat::WebP if allow_jpeg_webp => {
            decode_raster(bytes, format)
        }
        image::ImageFormat::Ico if allow_ico => validate_ico(bytes),
        _ => Err(IconError::UnsupportedFormat),
    }
}

fn raster_limits() -> image::Limits {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_DIMENSION);
    limits.max_image_height = Some(MAX_DIMENSION);
    limits.max_alloc = Some(MAX_DECODE_ALLOC);
    limits
}

fn decode_raster(bytes: &[u8], format: image::ImageFormat) -> Result<NormalizedIcon, IconError> {
    let mut reader = image::ImageReader::with_format(std::io::Cursor::new(bytes), format);
    reader.limits(raster_limits());
    let image = reader.decode().map_err(decode_error)?;
    normalize_image(image)
}

fn normalize_image(image: image::DynamicImage) -> Result<NormalizedIcon, IconError> {
    let (width, height) = (image.width(), image.height());
    if width == 0 || height == 0 {
        return Err(IconError::DecodeFailed);
    }
    if width > MAX_DIMENSION || height > MAX_DIMENSION {
        return Err(IconError::DimensionsTooLarge);
    }

    let rgba = image.to_rgba8();
    let mut png = Vec::new();
    image::codecs::png::PngEncoder::new(&mut png)
        .write_image(
            rgba.as_raw(),
            width,
            height,
            image::ExtendedColorType::Rgba8,
        )
        .map_err(|_| IconError::DecodeFailed)?;

    Ok(NormalizedIcon {
        bytes: png,
        width,
        height,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum IcoFrameKind {
    Png,
    Bmp,
}

#[derive(Clone, Copy)]
struct IcoEntry {
    width: u32,
    height: u32,
    bit_depth: u16,
    offset: usize,
    length: usize,
}

#[derive(Clone, Copy)]
struct IcoFrameSelection {
    kind: IcoFrameKind,
    entry_index: usize,
    offset: usize,
    length: usize,
    width: u32,
    height: u32,
    bit_depth: u16,
}

enum IcoFrameIssue {
    Unsupported,
    Malformed,
    Animated,
    OverBudget,
}

struct PngHeader {
    width: u32,
    height: u32,
    bit_depth: u8,
    color_type: u8,
}

struct BmpDibHeader {
    width: i32,
    height: i32,
}

fn validate_ico(bytes: &[u8]) -> Result<NormalizedIcon, IconError> {
    if bytes.len() as u64 > MAX_INPUT_BYTES {
        return Err(IconError::TooLarge);
    }
    let selection = select_ico_frame(bytes)?;
    let image = decode_ico_frame(bytes, selection)?;
    if image.width() != selection.width || image.height() != selection.height {
        return Err(IconError::DecodeFailed);
    }
    normalize_image(image)
}

fn select_ico_frame(bytes: &[u8]) -> Result<IcoFrameSelection, IconError> {
    let count = validate_ico_directory(bytes)?;
    let mut best: Option<IcoFrameSelection> = None;
    let mut saw_animated = false;
    let mut saw_over_budget = false;
    let mut saw_malformed = false;

    for index in 0..count {
        let entry = ico_entry(bytes, index);
        let payload = &bytes[entry.offset..entry.offset + entry.length];
        match inspect_ico_frame(payload, entry.width, entry.height) {
            Ok(kind) => {
                let candidate = IcoFrameSelection {
                    kind,
                    entry_index: index,
                    offset: entry.offset,
                    length: entry.length,
                    width: entry.width,
                    height: entry.height,
                    bit_depth: entry.bit_depth,
                };
                if best.is_none_or(|current| ico_candidate_beats(candidate, current)) {
                    best = Some(candidate);
                }
            }
            Err(IcoFrameIssue::Animated) => saw_animated = true,
            Err(IcoFrameIssue::OverBudget) => saw_over_budget = true,
            Err(IcoFrameIssue::Malformed) => saw_malformed = true,
            Err(IcoFrameIssue::Unsupported) => {}
        }
    }

    if let Some(selection) = best {
        return Ok(selection);
    }
    if saw_animated {
        Err(IconError::Animated)
    } else if saw_over_budget {
        Err(IconError::DimensionsTooLarge)
    } else if saw_malformed {
        Err(IconError::DecodeFailed)
    } else {
        Err(IconError::UnsupportedFormat)
    }
}

/// Selects by area, then width/height, then depth, then file order.
fn ico_candidate_beats(candidate: IcoFrameSelection, best: IcoFrameSelection) -> bool {
    let candidate_area = u64::from(candidate.width) * u64::from(candidate.height);
    let best_area = u64::from(best.width) * u64::from(best.height);
    (
        candidate_area,
        candidate.width,
        candidate.height,
        candidate.bit_depth,
    ) > (best_area, best.width, best.height, best.bit_depth)
}

fn validate_ico_directory(bytes: &[u8]) -> Result<usize, IconError> {
    if bytes.len() < ICO_HEADER_BYTES {
        return Err(IconError::DecodeFailed);
    }
    let reserved = read_u16_le(bytes, 0);
    let kind = read_u16_le(bytes, 2);
    let count = usize::from(read_u16_le(bytes, 4));
    if reserved != 0 || kind != ICO_TYPE_ICON {
        return Err(IconError::UnsupportedFormat);
    }
    if count == 0 || count > ICO_MAX_ENTRIES {
        return Err(IconError::UnsupportedFormat);
    }
    let directory_end = ICO_HEADER_BYTES + count * ICO_ENTRY_BYTES;
    if directory_end > bytes.len() {
        return Err(IconError::DecodeFailed);
    }

    for index in 0..count {
        validate_ico_entry(bytes, index, directory_end)?;
    }
    for index in 0..count {
        let (start, end) = ico_entry_range(bytes, index);
        for other in index + 1..count {
            let (other_start, other_end) = ico_entry_range(bytes, other);
            if start < other_end && other_start < end {
                return Err(IconError::DecodeFailed);
            }
        }
    }
    Ok(count)
}

fn validate_ico_entry(bytes: &[u8], index: usize, directory_end: usize) -> Result<(), IconError> {
    let start = ico_entry_start(index);
    let planes = read_u16_le(bytes, start + 4);
    let bit_depth = read_u16_le(bytes, start + 6);
    if planes > 256 || bit_depth > 256 {
        return Err(IconError::UnsupportedFormat);
    }

    let length = u64::from(read_u32_le(bytes, start + 8));
    let offset = u64::from(read_u32_le(bytes, start + 12));
    let end = offset + length;
    if length == 0 || offset < directory_end as u64 || end > bytes.len() as u64 {
        return Err(IconError::DecodeFailed);
    }
    Ok(())
}

fn ico_entry(bytes: &[u8], index: usize) -> IcoEntry {
    let start = ico_entry_start(index);
    IcoEntry {
        width: match bytes[start] {
            0 => 256,
            value => u32::from(value),
        },
        height: match bytes[start + 1] {
            0 => 256,
            value => u32::from(value),
        },
        bit_depth: read_u16_le(bytes, start + 6),
        offset: read_u32_le(bytes, start + 12) as usize,
        length: read_u32_le(bytes, start + 8) as usize,
    }
}

fn ico_entry_start(index: usize) -> usize {
    ICO_HEADER_BYTES + index * ICO_ENTRY_BYTES
}

fn ico_entry_range(bytes: &[u8], index: usize) -> (u64, u64) {
    let start = ico_entry_start(index);
    let length = u64::from(read_u32_le(bytes, start + 8));
    let offset = u64::from(read_u32_le(bytes, start + 12));
    (offset, offset + length)
}

fn inspect_ico_frame(
    payload: &[u8],
    declared_width: u32,
    declared_height: u32,
) -> Result<IcoFrameKind, IcoFrameIssue> {
    if payload.starts_with(&PNG_SIGNATURE) {
        inspect_png_frame(payload, declared_width, declared_height)
    } else {
        inspect_bmp_frame(payload, declared_width, declared_height)
    }
}

fn inspect_png_frame(
    payload: &[u8],
    declared_width: u32,
    declared_height: u32,
) -> Result<IcoFrameKind, IcoFrameIssue> {
    let header = png_header(payload).ok_or(IcoFrameIssue::Malformed)?;
    if header.bit_depth != 8 || header.color_type != 6 {
        return Err(IcoFrameIssue::Unsupported);
    }
    if header.width == 0 || header.height == 0 {
        return Err(IcoFrameIssue::Malformed);
    }
    if header.width > MAX_DIMENSION || header.height > MAX_DIMENSION {
        return Err(IcoFrameIssue::OverBudget);
    }
    if header.width != declared_width || header.height != declared_height {
        return Err(IcoFrameIssue::Malformed);
    }
    if is_apng(payload) {
        return Err(IcoFrameIssue::Animated);
    }
    Ok(IcoFrameKind::Png)
}

fn png_header(payload: &[u8]) -> Option<PngHeader> {
    if payload.len() < 8 + 8 + 13 + 4 || !payload.starts_with(&PNG_SIGNATURE) {
        return None;
    }
    if u32::from_be_bytes(payload[8..12].try_into().ok()?) != 13 || &payload[12..16] != b"IHDR" {
        return None;
    }
    Some(PngHeader {
        width: u32::from_be_bytes(payload[16..20].try_into().ok()?),
        height: u32::from_be_bytes(payload[20..24].try_into().ok()?),
        bit_depth: payload[24],
        color_type: payload[25],
    })
}

fn inspect_bmp_frame(
    payload: &[u8],
    declared_width: u32,
    declared_height: u32,
) -> Result<IcoFrameKind, IcoFrameIssue> {
    let header = bmp_dib_header(payload)?;
    if header.width <= 0 || header.height <= 0 || header.height % 2 != 0 {
        return Err(IcoFrameIssue::Malformed);
    }
    let width = header.width as u32;
    let height = header.height as u32 / 2;
    if width == 0 || height == 0 {
        return Err(IcoFrameIssue::Malformed);
    }
    if width > MAX_DIMENSION || height > MAX_DIMENSION {
        return Err(IcoFrameIssue::OverBudget);
    }
    if width != declared_width || height != declared_height {
        return Err(IcoFrameIssue::Malformed);
    }
    Ok(IcoFrameKind::Bmp)
}

fn bmp_dib_header(payload: &[u8]) -> Result<BmpDibHeader, IcoFrameIssue> {
    if payload.len() < 4 {
        return Err(IcoFrameIssue::Malformed);
    }
    let header_size = u32::from_le_bytes(payload[0..4].try_into().expect("four header bytes"));
    match header_size {
        BMP_CORE_HEADER_BYTES => {
            if payload.len() < header_size as usize {
                return Err(IcoFrameIssue::Malformed);
            }
            Ok(BmpDibHeader {
                width: i32::from(read_u16_le(payload, 4)),
                height: i32::from(read_u16_le(payload, 6)),
            })
        }
        BMP_INFO_HEADER_BYTES
        | BMP_V2_HEADER_BYTES
        | BMP_V3_HEADER_BYTES
        | BMP_V4_HEADER_BYTES
        | BMP_V5_HEADER_BYTES => {
            if payload.len() < header_size as usize {
                return Err(IcoFrameIssue::Malformed);
            }
            Ok(BmpDibHeader {
                width: i32::from_le_bytes(payload[4..8].try_into().expect("four width bytes")),
                height: i32::from_le_bytes(payload[8..12].try_into().expect("four height bytes")),
            })
        }
        _ => Err(IcoFrameIssue::Unsupported),
    }
}

fn decode_ico_frame(
    bytes: &[u8],
    selection: IcoFrameSelection,
) -> Result<image::DynamicImage, IconError> {
    match selection.kind {
        IcoFrameKind::Png => decode_png_frame(bytes, selection),
        IcoFrameKind::Bmp => decode_bmp_frame(bytes, selection),
    }
}

/// Decodes the selected PNG directly so the locked PNG decoder receives the
/// `max_alloc` limit. The ICO decoder builds its inner PNG decoder with
/// `Limits::no_limits()` in `image` 0.25.10, which would bypass that bound.
fn decode_png_frame(
    bytes: &[u8],
    selection: IcoFrameSelection,
) -> Result<image::DynamicImage, IconError> {
    let payload = &bytes[selection.offset..selection.offset + selection.length];
    let mut reader =
        image::ImageReader::with_format(std::io::Cursor::new(payload), image::ImageFormat::Png);
    reader.limits(raster_limits());
    reader.decode().map_err(decode_error)
}

/// The ICO wrapper is required for a BMP frame so the AND mask is applied.
/// Admission already validated the declared and embedded dimensions; the
/// wrapper reserves the bounded output buffer before any pixel decode.
fn decode_bmp_frame(
    bytes: &[u8],
    selection: IcoFrameSelection,
) -> Result<image::DynamicImage, IconError> {
    let container = single_entry_ico(bytes, selection)?;
    let mut reader =
        image::ImageReader::with_format(std::io::Cursor::new(container), image::ImageFormat::Ico);
    reader.limits(raster_limits());
    reader.decode().map_err(decode_error)
}

fn single_entry_ico(bytes: &[u8], selection: IcoFrameSelection) -> Result<Vec<u8>, IconError> {
    let entry_start = ico_entry_start(selection.entry_index);
    let entry = bytes
        .get(entry_start..entry_start + ICO_ENTRY_BYTES)
        .ok_or(IconError::DecodeFailed)?;
    let payload = bytes
        .get(selection.offset..selection.offset + selection.length)
        .ok_or(IconError::DecodeFailed)?;
    let payload_length = u32::try_from(payload.len()).map_err(|_| IconError::TooLarge)?;

    let mut container = Vec::with_capacity(ICO_HEADER_BYTES + ICO_ENTRY_BYTES + payload.len());
    container.extend_from_slice(&ICO_SIGNATURE);
    container.extend_from_slice(&1u16.to_le_bytes());
    container.extend_from_slice(&entry[..8]);
    container.extend_from_slice(&payload_length.to_le_bytes());
    container.extend_from_slice(&22u32.to_le_bytes());
    container.extend_from_slice(payload);
    Ok(container)
}

fn read_u16_le(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(
        bytes[offset..offset + 2]
            .try_into()
            .expect("checked ICO field"),
    )
}

fn read_u32_le(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(
        bytes[offset..offset + 4]
            .try_into()
            .expect("checked ICO field"),
    )
}

fn decode_error(error: image::ImageError) -> IconError {
    match error {
        image::ImageError::Limits(_) => IconError::DimensionsTooLarge,
        image::ImageError::Unsupported(_) => IconError::UnsupportedFormat,
        _ => IconError::DecodeFailed,
    }
}

fn looks_like_markup(bytes: &[u8]) -> bool {
    let mut position = if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        3
    } else {
        0
    };
    while position < bytes.len() && bytes[position].is_ascii_whitespace() {
        position += 1;
    }
    bytes.get(position) == Some(&b'<')
}

fn validate_svg_icon(bytes: &[u8]) -> Result<NormalizedIcon, IconError> {
    if bytes.len() > MAX_SVG_BYTES {
        return Err(IconError::SvgTooComplex);
    }
    let text = std::str::from_utf8(bytes).map_err(|_| IconError::SvgUnsupported)?;
    let tag_markers = bytes.iter().filter(|byte| **byte == b'<').count();
    let attribute_markers = bytes.iter().filter(|byte| **byte == b'=').count();
    if tag_markers > MAX_SVG_XML_TAGS || attribute_markers > MAX_SVG_XML_ATTRIBUTE_MARKERS {
        return Err(IconError::SvgTooComplex);
    }

    let document = parse_svg_xml(text)?;
    let sanitized = admit_svg(&document)?;
    let sanitized_document = parse_svg_xml(&sanitized)?;
    let options = svg_options();
    let tree = usvg::Tree::from_xmltree(&sanitized_document, &options)
        .map_err(|_| IconError::SvgUnsupported)?;
    render_svg_tree(&tree)
}

fn parse_svg_xml(text: &str) -> Result<roxmltree::Document<'_>, IconError> {
    roxmltree::Document::parse_with_options(
        text,
        roxmltree::ParsingOptions {
            allow_dtd: false,
            nodes_limit: SVG_PARSE_NODE_LIMIT,
        },
    )
    .map_err(|_| IconError::SvgUnsupported)
}

fn svg_options() -> usvg::Options<'static> {
    usvg::Options {
        resources_dir: None,
        style_sheet: None,
        image_href_resolver: usvg::ImageHrefResolver {
            resolve_data: Box::new(|_, _, _| None),
            resolve_string: Box::new(|_, _| None),
        },
        ..usvg::Options::default()
    }
}

/// Converts the admitted profile into a fresh, canonical SVG document.
///
/// Only the sanitized output is handed to `usvg`. Shapes and path curves are
/// converted into a fixed-size line-only path: at most 16 lines per admitted
/// curve and at most 4096 line segments in total. This avoids handing
/// attacker-controlled curve geometry to the renderer's recursive stroker and
/// keeps both rasterization and stroke work proportional to the explicit caps.
fn admit_svg(document: &roxmltree::Document<'_>) -> Result<String, IconError> {
    let mut root = None;
    for child in document.root().children() {
        match child.node_type() {
            roxmltree::NodeType::Element => {
                if root.is_some() {
                    return Err(IconError::SvgUnsupported);
                }
                root = Some(child);
            }
            roxmltree::NodeType::Text => {
                if !child.text().is_some_and(|text| text.trim().is_empty()) {
                    return Err(IconError::SvgUnsupported);
                }
            }
            roxmltree::NodeType::Comment => {}
            _ => return Err(IconError::SvgUnsupported),
        }
    }

    let root = root.ok_or(IconError::SvgUnsupported)?;
    if root.tag_name().name() != "svg" {
        return Err(IconError::SvgUnsupported);
    }
    let root_namespace = root.tag_name().namespace().map(ToOwned::to_owned);
    if root_namespace
        .as_deref()
        .is_some_and(|namespace| namespace != SVG_NAMESPACE)
    {
        return Err(IconError::SvgUnsupported);
    }
    check_svg_namespaces(root)?;
    ensure_svg_attributes(root, &["viewBox", "width", "height"])?;
    let viewport = SvgViewport::from_root(root)?;
    let mut admission = SvgAdmission {
        viewport,
        root_namespace,
        elements: 1,
        path_segments: 0,
        raster_segments: 0,
        paths: String::new(),
    };
    admission.visit_children(root, 0)?;
    Ok(format!(
        r#"<svg xmlns="{SVG_NAMESPACE}" width="{SVG_CANVAS}" height="{SVG_CANVAS}" viewBox="0 0 {SVG_CANVAS} {SVG_CANVAS}">{}</svg>"#,
        admission.paths
    ))
}

fn check_svg_namespaces(node: roxmltree::Node<'_, '_>) -> Result<(), IconError> {
    for namespace in node.namespaces() {
        if namespace.uri() != SVG_NAMESPACE && namespace.uri() != roxmltree::NS_XML_URI {
            return Err(IconError::SvgUnsupported);
        }
    }
    Ok(())
}

fn ensure_svg_attributes(node: roxmltree::Node<'_, '_>, allowed: &[&str]) -> Result<(), IconError> {
    if node.attributes().len() > MAX_SVG_ATTRIBUTES {
        return Err(IconError::SvgTooComplex);
    }
    for attribute in node.attributes() {
        if attribute.namespace().is_some() || !allowed.iter().any(|name| *name == attribute.name())
        {
            return Err(IconError::SvgUnsupported);
        }
    }
    Ok(())
}

fn ensure_shape_attributes(
    node: roxmltree::Node<'_, '_>,
    geometry: &[&str],
) -> Result<(), IconError> {
    if node.attributes().len() > MAX_SVG_ATTRIBUTES {
        return Err(IconError::SvgTooComplex);
    }
    for attribute in node.attributes() {
        if attribute.namespace().is_some()
            || (!geometry.iter().any(|name| *name == attribute.name())
                && !SVG_ALLOWED_PAINT_ATTRIBUTES
                    .iter()
                    .any(|name| *name == attribute.name()))
        {
            return Err(IconError::SvgUnsupported);
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct SvgViewport {
    min_x: f64,
    min_y: f64,
    span_x: f64,
    span_y: f64,
    scale: f64,
    offset_x: f64,
    offset_y: f64,
}

impl SvgViewport {
    fn from_root(root: roxmltree::Node<'_, '_>) -> Result<Self, IconError> {
        let (min_x, min_y, span_x, span_y) = if let Some(view_box) = root.attribute("viewBox") {
            let values = parse_svg_numbers(view_box, 4)?;
            (values[0], values[1], values[2], values[3])
        } else {
            let width = root.attribute("width").ok_or(IconError::SvgUnsupported)?;
            let height = root.attribute("height").ok_or(IconError::SvgUnsupported)?;
            (
                0.0,
                0.0,
                parse_svg_number(width)?,
                parse_svg_number(height)?,
            )
        };

        if span_x <= 0.0 || span_y <= 0.0 {
            return Err(IconError::SvgTooComplex);
        }
        if !(4.0 * span_x).is_finite() || !(4.0 * span_y).is_finite() {
            return Err(IconError::SvgTooComplex);
        }

        let canvas = f64::from(SVG_CANVAS);
        let scale = (canvas / span_x).min(canvas / span_y);
        if !scale.is_finite() || scale <= 0.0 {
            return Err(IconError::SvgTooComplex);
        }
        let offset_x = (canvas - span_x * scale) / 2.0;
        let offset_y = (canvas - span_y * scale) / 2.0;
        if !offset_x.is_finite() || !offset_y.is_finite() {
            return Err(IconError::SvgTooComplex);
        }

        Ok(Self {
            min_x,
            min_y,
            span_x,
            span_y,
            scale,
            offset_x,
            offset_y,
        })
    }

    fn map(self, x: f64, y: f64) -> Result<(f64, f64), IconError> {
        if !x.is_finite()
            || !y.is_finite()
            || x.abs() > 4.0 * self.span_x
            || y.abs() > 4.0 * self.span_y
        {
            return Err(IconError::SvgTooComplex);
        }
        let x = self.offset_x + (x - self.min_x) * self.scale;
        let y = self.offset_y + (y - self.min_y) * self.scale;
        if !x.is_finite() || !y.is_finite() || x.abs() > MAX_SVG_COORD || y.abs() > MAX_SVG_COORD {
            return Err(IconError::SvgTooComplex);
        }
        Ok((x, y))
    }
}

#[derive(Clone, Copy)]
enum SvgLineCap {
    Butt,
    Round,
    Square,
}

#[derive(Clone, Copy)]
enum SvgLineJoin {
    Miter,
    Round,
    Bevel,
}

#[derive(Clone, Copy)]
struct SvgColor {
    red: u8,
    green: u8,
    blue: u8,
    alpha: f64,
}

#[derive(Clone, Copy)]
struct SvgPaint {
    fill: Option<SvgColor>,
    fill_rule_even_odd: bool,
    stroke: Option<SvgColor>,
    stroke_width: f64,
    line_cap: SvgLineCap,
    line_join: SvgLineJoin,
}

impl SvgPaint {
    fn parse(node: roxmltree::Node<'_, '_>, viewport: SvgViewport) -> Result<Self, IconError> {
        let opacity = parse_svg_opacity(node, "opacity")?;
        let fill_opacity = parse_svg_opacity(node, "fill-opacity")?;
        let stroke_opacity = parse_svg_opacity(node, "stroke-opacity")?;
        let fill_rule_even_odd = match node.attribute("fill-rule") {
            None => false,
            Some("nonzero") => false,
            Some("evenodd") => true,
            Some(_) => return Err(IconError::SvgUnsupported),
        };

        let fill_color = match node.attribute("fill") {
            None => Some(Color::black()),
            Some(value) if value.trim() == "none" => None,
            Some(value) => Some(parse_svg_color(value)?),
        };
        let stroke_color = match node.attribute("stroke") {
            None => None,
            Some(value) if value.trim() == "none" => None,
            Some(value) => Some(parse_svg_color(value)?),
        };
        let stroke_width = match node.attribute("stroke-width") {
            None => 1.0,
            Some(value) => parse_svg_number(value)?,
        };
        if stroke_width < 0.0 {
            return Err(IconError::SvgUnsupported);
        }
        let normalized_width = stroke_width * viewport.scale;
        if stroke_color.is_some()
            && stroke_width > 0.0
            && (!normalized_width.is_finite() || normalized_width > MAX_SVG_STROKE_WIDTH)
        {
            return Err(IconError::SvgTooComplex);
        }

        let line_cap = match node.attribute("stroke-linecap").map(str::trim) {
            None | Some("butt") => SvgLineCap::Butt,
            Some("round") => SvgLineCap::Round,
            Some("square") => SvgLineCap::Square,
            Some(_) => return Err(IconError::SvgUnsupported),
        };
        let line_join = match node.attribute("stroke-linejoin").map(str::trim) {
            None | Some("miter") => SvgLineJoin::Miter,
            Some("round") => SvgLineJoin::Round,
            Some("bevel") => SvgLineJoin::Bevel,
            Some(_) => return Err(IconError::SvgUnsupported),
        };

        Ok(Self {
            fill: fill_color.and_then(|color| effective_svg_color(color, opacity * fill_opacity)),
            fill_rule_even_odd,
            stroke: if stroke_width > 0.0 {
                stroke_color.and_then(|color| effective_svg_color(color, opacity * stroke_opacity))
            } else {
                None
            },
            stroke_width: normalized_width,
            line_cap,
            line_join,
        })
    }

    fn is_visible(self) -> bool {
        self.fill.is_some() || self.stroke.is_some()
    }

    fn append(self, output: &mut String) {
        match self.fill {
            Some(color) => {
                let _ = write!(
                    output,
                    " fill=\"#{:02x}{:02x}{:02x}\"",
                    color.red, color.green, color.blue
                );
                if color.alpha < 1.0 {
                    let _ = write!(output, " fill-opacity=\"{:.3}\"", color.alpha);
                }
            }
            None => output.push_str(" fill=\"none\""),
        }
        if self.fill_rule_even_odd {
            output.push_str(" fill-rule=\"evenodd\"");
        }
        if let Some(color) = self.stroke {
            let _ = write!(
                output,
                " stroke=\"#{:02x}{:02x}{:02x}\"",
                color.red, color.green, color.blue
            );
            if color.alpha < 1.0 {
                let _ = write!(output, " stroke-opacity=\"{:.3}\"", color.alpha);
            }
            let _ = write!(output, " stroke-width=\"{:.3}\"", self.stroke_width);
            match self.line_cap {
                SvgLineCap::Butt => {}
                SvgLineCap::Round => output.push_str(" stroke-linecap=\"round\""),
                SvgLineCap::Square => output.push_str(" stroke-linecap=\"square\""),
            }
            match self.line_join {
                SvgLineJoin::Miter => {}
                SvgLineJoin::Round => output.push_str(" stroke-linejoin=\"round\""),
                SvgLineJoin::Bevel => output.push_str(" stroke-linejoin=\"bevel\""),
            }
        }
    }
}

fn effective_svg_color(color: Color, opacity: f64) -> Option<SvgColor> {
    let alpha = (f64::from(color.alpha) / 255.0 * opacity).clamp(0.0, 1.0);
    if alpha <= 0.0 {
        return None;
    }
    Some(SvgColor {
        red: color.red,
        green: color.green,
        blue: color.blue,
        alpha,
    })
}

fn parse_svg_color(value: &str) -> Result<Color, IconError> {
    value
        .trim()
        .parse::<Color>()
        .map_err(|_| IconError::SvgUnsupported)
}

fn parse_svg_opacity(node: roxmltree::Node<'_, '_>, name: &str) -> Result<f64, IconError> {
    match node.attribute(name) {
        None => Ok(1.0),
        Some(value) => {
            let value = parse_svg_number(value)?;
            if !(0.0..=1.0).contains(&value) {
                return Err(IconError::SvgUnsupported);
            }
            Ok(value)
        }
    }
}

fn parse_svg_number(value: &str) -> Result<f64, IconError> {
    Ok(parse_svg_numbers(value, 1)?[0])
}

fn parse_svg_numbers(value: &str, expected: usize) -> Result<Vec<f64>, IconError> {
    let mut values = Vec::with_capacity(expected);
    for token in value.split(|character: char| character == ',' || character.is_ascii_whitespace())
    {
        if token.is_empty() {
            continue;
        }
        if values.len() == expected {
            return Err(IconError::SvgUnsupported);
        }
        let number = token
            .parse::<f64>()
            .map_err(|_| IconError::SvgUnsupported)?;
        if !number.is_finite() {
            return Err(IconError::SvgTooComplex);
        }
        values.push(number);
    }
    if values.len() != expected {
        return Err(IconError::SvgUnsupported);
    }
    Ok(values)
}

fn number_attribute(
    node: roxmltree::Node<'_, '_>,
    name: &str,
    default: f64,
) -> Result<f64, IconError> {
    match node.attribute(name) {
        None => Ok(default),
        Some(value) => parse_svg_number(value),
    }
}

fn shape_path_data(node: roxmltree::Node<'_, '_>) -> Result<String, IconError> {
    let mut path = String::new();
    match node.tag_name().name() {
        "path" => {
            return node
                .attribute("d")
                .map(ToOwned::to_owned)
                .ok_or(IconError::SvgUnsupported)
        }
        "rect" => {
            let x = number_attribute(node, "x", 0.0)?;
            let y = number_attribute(node, "y", 0.0)?;
            let width = number_attribute(node, "width", 0.0)?;
            let height = number_attribute(node, "height", 0.0)?;
            if width < 0.0 || height < 0.0 {
                return Err(IconError::SvgUnsupported);
            }
            if width == 0.0 || height == 0.0 {
                return Ok(path);
            }
            let right = x + width;
            let bottom = y + height;
            let _ = write!(
                path,
                "M {x} {y} L {right} {y} L {right} {bottom} L {x} {bottom} Z"
            );
        }
        "circle" => {
            let cx = number_attribute(node, "cx", 0.0)?;
            let cy = number_attribute(node, "cy", 0.0)?;
            let radius = number_attribute(node, "r", 0.0)?;
            if radius < 0.0 {
                return Err(IconError::SvgUnsupported);
            }
            if radius == 0.0 {
                return Ok(path);
            }
            append_ellipse_path(&mut path, cx, cy, radius, radius);
        }
        "ellipse" => {
            let cx = number_attribute(node, "cx", 0.0)?;
            let cy = number_attribute(node, "cy", 0.0)?;
            let rx = number_attribute(node, "rx", 0.0)?;
            let ry = number_attribute(node, "ry", 0.0)?;
            if rx < 0.0 || ry < 0.0 {
                return Err(IconError::SvgUnsupported);
            }
            if rx == 0.0 || ry == 0.0 {
                return Ok(path);
            }
            append_ellipse_path(&mut path, cx, cy, rx, ry);
        }
        "line" => {
            let x1 = number_attribute(node, "x1", 0.0)?;
            let y1 = number_attribute(node, "y1", 0.0)?;
            let x2 = number_attribute(node, "x2", 0.0)?;
            let y2 = number_attribute(node, "y2", 0.0)?;
            let _ = write!(path, "M {x1} {y1} L {x2} {y2}");
        }
        "polyline" | "polygon" => {
            let value = node.attribute("points").ok_or(IconError::SvgUnsupported)?;
            let points = parse_svg_points(value)?;
            let minimum = if node.tag_name().name() == "polygon" {
                3
            } else {
                2
            };
            if points.len() < minimum {
                return Err(IconError::SvgUnsupported);
            }
            let _ = write!(path, "M {} {}", points[0].0, points[0].1);
            for point in &points[1..] {
                let _ = write!(path, " L {} {}", point.0, point.1);
            }
            if node.tag_name().name() == "polygon" {
                path.push_str(" Z");
            }
        }
        _ => return Err(IconError::SvgUnsupported),
    }
    Ok(path)
}

fn parse_svg_points(value: &str) -> Result<Vec<(f64, f64)>, IconError> {
    let mut numbers = Vec::new();
    for token in value.split(|character: char| character == ',' || character.is_ascii_whitespace())
    {
        if token.is_empty() {
            continue;
        }
        if numbers.len() >= MAX_SVG_PATH_SEGMENTS * 2 + 2 {
            return Err(IconError::SvgTooComplex);
        }
        let number = token
            .parse::<f64>()
            .map_err(|_| IconError::SvgUnsupported)?;
        if !number.is_finite() {
            return Err(IconError::SvgTooComplex);
        }
        numbers.push(number);
    }
    if numbers.is_empty() || numbers.len() % 2 != 0 {
        return Err(IconError::SvgUnsupported);
    }
    Ok(numbers.chunks(2).map(|pair| (pair[0], pair[1])).collect())
}

fn append_ellipse_path(path: &mut String, cx: f64, cy: f64, rx: f64, ry: f64) {
    let kx = rx * SVG_CIRCLE_KAPPA;
    let ky = ry * SVG_CIRCLE_KAPPA;
    let _ =
        write!(
        path,
        "M {} {} C {} {} {} {} {} {} C {} {} {} {} {} {} C {} {} {} {} {} {} C {} {} {} {} {} {} Z",
        cx + rx, cy,
        cx + rx, cy + ky, cx + kx, cy + ry, cx, cy + ry,
        cx - kx, cy + ry, cx - rx, cy + ky, cx - rx, cy,
        cx - rx, cy - ky, cx - kx, cy - ry, cx, cy - ry,
        cx + kx, cy - ry, cx + rx, cy - ky, cx + rx, cy,
    );
}

struct SvgAdmission {
    viewport: SvgViewport,
    root_namespace: Option<String>,
    elements: usize,
    path_segments: usize,
    raster_segments: usize,
    paths: String,
}

impl SvgAdmission {
    fn visit_children(
        &mut self,
        parent: roxmltree::Node<'_, '_>,
        depth: usize,
    ) -> Result<(), IconError> {
        for child in parent.children() {
            match child.node_type() {
                roxmltree::NodeType::Element => self.visit_element(child, depth + 1)?,
                roxmltree::NodeType::Text => {
                    if !child.text().is_some_and(|text| text.trim().is_empty()) {
                        return Err(IconError::SvgUnsupported);
                    }
                }
                roxmltree::NodeType::Comment => {}
                _ => return Err(IconError::SvgUnsupported),
            }
        }
        Ok(())
    }

    fn visit_element(
        &mut self,
        node: roxmltree::Node<'_, '_>,
        depth: usize,
    ) -> Result<(), IconError> {
        if depth > MAX_SVG_DEPTH {
            return Err(IconError::SvgTooComplex);
        }
        self.elements += 1;
        if self.elements > MAX_SVG_ELEMENTS {
            return Err(IconError::SvgTooComplex);
        }
        if node.tag_name().namespace() != self.root_namespace.as_deref() {
            return Err(IconError::SvgUnsupported);
        }
        check_svg_namespaces(node)?;

        match node.tag_name().name() {
            "g" => {
                ensure_svg_attributes(node, &[])?;
                self.visit_children(node, depth)
            }
            "rect" => {
                ensure_shape_attributes(node, &["x", "y", "width", "height"])?;
                self.append_shape(node)
            }
            "circle" => {
                ensure_shape_attributes(node, &["cx", "cy", "r"])?;
                self.append_shape(node)
            }
            "ellipse" => {
                ensure_shape_attributes(node, &["cx", "cy", "rx", "ry"])?;
                self.append_shape(node)
            }
            "line" => {
                ensure_shape_attributes(node, &["x1", "y1", "x2", "y2"])?;
                self.append_shape(node)
            }
            "polyline" | "polygon" => {
                ensure_shape_attributes(node, &["points"])?;
                self.append_shape(node)
            }
            "path" => {
                ensure_shape_attributes(node, &["d"])?;
                self.append_shape(node)
            }
            _ => Err(IconError::SvgUnsupported),
        }
    }

    fn append_shape(&mut self, node: roxmltree::Node<'_, '_>) -> Result<(), IconError> {
        let paint = SvgPaint::parse(node, self.viewport)?;
        let data = shape_path_data(node)?;
        let mut path_data = String::new();
        self.admit_path(&data, &mut path_data)?;
        if path_data.is_empty() || !paint.is_visible() {
            return Ok(());
        }
        self.paths.push_str("<path d=\"");
        self.paths.push_str(&path_data);
        self.paths.push('"');
        paint.append(&mut self.paths);
        self.paths.push_str("/>");
        Ok(())
    }

    fn admit_path(&mut self, data: &str, output: &mut String) -> Result<(), IconError> {
        let parser = PathParser::from(data);
        let mut current = (0.0, 0.0);
        let mut current_normalized = (0.0, 0.0);
        let mut subpath_start = current;
        let mut subpath_start_normalized = current_normalized;
        let mut previous_cubic: Option<(f64, f64)> = None;
        let mut previous_quadratic: Option<(f64, f64)> = None;
        let mut saw_move = false;

        for segment in parser {
            self.path_segments += 1;
            if self.path_segments > MAX_SVG_PATH_SEGMENTS {
                return Err(IconError::SvgTooComplex);
            }
            let segment = segment.map_err(|_| IconError::SvgUnsupported)?;
            match segment {
                PathSegment::MoveTo { abs, x, y } => {
                    let point = absolute_point(current, abs, x, y);
                    let normalized = self.viewport.map(point.0, point.1)?;
                    let _ = write!(output, "M {:.3} {:.3}", normalized.0, normalized.1);
                    current = point;
                    current_normalized = normalized;
                    subpath_start = point;
                    subpath_start_normalized = normalized;
                    previous_cubic = None;
                    previous_quadratic = None;
                    saw_move = true;
                }
                PathSegment::LineTo { abs, x, y } => {
                    let point = absolute_point(current, abs, x, y);
                    let normalized = self.viewport.map(point.0, point.1)?;
                    self.emit_line(output, normalized)?;
                    current = point;
                    current_normalized = normalized;
                    previous_cubic = None;
                    previous_quadratic = None;
                }
                PathSegment::HorizontalLineTo { abs, x } => {
                    let point = (if abs { x } else { current.0 + x }, current.1);
                    let normalized = self.viewport.map(point.0, point.1)?;
                    self.emit_line(output, normalized)?;
                    current = point;
                    current_normalized = normalized;
                    previous_cubic = None;
                    previous_quadratic = None;
                }
                PathSegment::VerticalLineTo { abs, y } => {
                    let point = (current.0, if abs { y } else { current.1 + y });
                    let normalized = self.viewport.map(point.0, point.1)?;
                    self.emit_line(output, normalized)?;
                    current = point;
                    current_normalized = normalized;
                    previous_cubic = None;
                    previous_quadratic = None;
                }
                PathSegment::CurveTo {
                    abs,
                    x1,
                    y1,
                    x2,
                    y2,
                    x,
                    y,
                } => {
                    let control1 = absolute_point(current, abs, x1, y1);
                    let control2 = absolute_point(current, abs, x2, y2);
                    let end = absolute_point(current, abs, x, y);
                    let control1_normalized = self.viewport.map(control1.0, control1.1)?;
                    let control2_normalized = self.viewport.map(control2.0, control2.1)?;
                    let end_normalized = self.viewport.map(end.0, end.1)?;
                    self.flatten_cubic(
                        output,
                        current_normalized,
                        control1_normalized,
                        control2_normalized,
                        end_normalized,
                        SVG_FLATTEN_DEPTH,
                    )?;
                    current = end;
                    current_normalized = end_normalized;
                    previous_cubic = Some(control2);
                    previous_quadratic = None;
                }
                PathSegment::SmoothCurveTo { abs, x2, y2, x, y } => {
                    let control1 = match previous_cubic {
                        Some(previous) => {
                            (2.0 * current.0 - previous.0, 2.0 * current.1 - previous.1)
                        }
                        None => current,
                    };
                    let control2 = absolute_point(current, abs, x2, y2);
                    let end = absolute_point(current, abs, x, y);
                    let control1_normalized = self.viewport.map(control1.0, control1.1)?;
                    let control2_normalized = self.viewport.map(control2.0, control2.1)?;
                    let end_normalized = self.viewport.map(end.0, end.1)?;
                    self.flatten_cubic(
                        output,
                        current_normalized,
                        control1_normalized,
                        control2_normalized,
                        end_normalized,
                        SVG_FLATTEN_DEPTH,
                    )?;
                    current = end;
                    current_normalized = end_normalized;
                    previous_cubic = Some(control2);
                    previous_quadratic = None;
                }
                PathSegment::Quadratic { abs, x1, y1, x, y } => {
                    let control = absolute_point(current, abs, x1, y1);
                    let end = absolute_point(current, abs, x, y);
                    let control_normalized = self.viewport.map(control.0, control.1)?;
                    let end_normalized = self.viewport.map(end.0, end.1)?;
                    self.flatten_quadratic(
                        output,
                        current_normalized,
                        control_normalized,
                        end_normalized,
                        SVG_FLATTEN_DEPTH,
                    )?;
                    current = end;
                    current_normalized = end_normalized;
                    previous_quadratic = Some(control);
                    previous_cubic = None;
                }
                PathSegment::SmoothQuadratic { abs, x, y } => {
                    let control = match previous_quadratic {
                        Some(previous) => {
                            (2.0 * current.0 - previous.0, 2.0 * current.1 - previous.1)
                        }
                        None => current,
                    };
                    let end = absolute_point(current, abs, x, y);
                    let control_normalized = self.viewport.map(control.0, control.1)?;
                    let end_normalized = self.viewport.map(end.0, end.1)?;
                    self.flatten_quadratic(
                        output,
                        current_normalized,
                        control_normalized,
                        end_normalized,
                        SVG_FLATTEN_DEPTH,
                    )?;
                    current = end;
                    current_normalized = end_normalized;
                    previous_quadratic = Some(control);
                    previous_cubic = None;
                }
                PathSegment::EllipticalArc { .. } => return Err(IconError::SvgUnsupported),
                PathSegment::ClosePath { .. } => {
                    output.push_str(" Z");
                    current = subpath_start;
                    current_normalized = subpath_start_normalized;
                    previous_cubic = None;
                    previous_quadratic = None;
                }
            }
        }
        if !saw_move && !data.trim().is_empty() {
            return Err(IconError::SvgUnsupported);
        }
        Ok(())
    }

    fn emit_line(&mut self, output: &mut String, point: (f64, f64)) -> Result<(), IconError> {
        self.raster_segments += 1;
        if self.raster_segments > MAX_SVG_RASTER_SEGMENTS {
            return Err(IconError::SvgTooComplex);
        }
        let _ = write!(output, " L {:.3} {:.3}", point.0, point.1);
        Ok(())
    }

    fn flatten_quadratic(
        &mut self,
        output: &mut String,
        start: (f64, f64),
        control: (f64, f64),
        end: (f64, f64),
        depth: u8,
    ) -> Result<(), IconError> {
        if depth == 0 || quadratic_is_flat(start, control, end) {
            return self.emit_line(output, end);
        }
        let first = midpoint(start, control);
        let second = midpoint(control, end);
        let middle = midpoint(first, second);
        self.flatten_quadratic(output, start, first, middle, depth - 1)?;
        self.flatten_quadratic(output, middle, second, end, depth - 1)
    }

    fn flatten_cubic(
        &mut self,
        output: &mut String,
        start: (f64, f64),
        control1: (f64, f64),
        control2: (f64, f64),
        end: (f64, f64),
        depth: u8,
    ) -> Result<(), IconError> {
        if depth == 0 || cubic_is_flat(start, control1, control2, end) {
            return self.emit_line(output, end);
        }
        let first = midpoint(start, control1);
        let second = midpoint(control1, control2);
        let third = midpoint(control2, end);
        let first_second = midpoint(first, second);
        let second_third = midpoint(second, third);
        let middle = midpoint(first_second, second_third);
        self.flatten_cubic(output, start, first, first_second, middle, depth - 1)?;
        self.flatten_cubic(output, middle, second_third, third, end, depth - 1)
    }
}

fn absolute_point(current: (f64, f64), absolute: bool, x: f64, y: f64) -> (f64, f64) {
    if absolute {
        (x, y)
    } else {
        (current.0 + x, current.1 + y)
    }
}

fn midpoint(first: (f64, f64), second: (f64, f64)) -> (f64, f64) {
    ((first.0 + second.0) / 2.0, (first.1 + second.1) / 2.0)
}

fn quadratic_is_flat(start: (f64, f64), control: (f64, f64), end: (f64, f64)) -> bool {
    point_line_distance(control, start, end) <= SVG_FLATTEN_TOLERANCE
        && polygon_excess(&[start, control, end]) <= SVG_FLATTEN_TOLERANCE
}

fn cubic_is_flat(
    start: (f64, f64),
    control1: (f64, f64),
    control2: (f64, f64),
    end: (f64, f64),
) -> bool {
    point_line_distance(control1, start, end) <= SVG_FLATTEN_TOLERANCE
        && point_line_distance(control2, start, end) <= SVG_FLATTEN_TOLERANCE
        && polygon_excess(&[start, control1, control2, end]) <= SVG_FLATTEN_TOLERANCE
}

fn polygon_excess(points: &[(f64, f64)]) -> f64 {
    let polygon_length: f64 = points
        .windows(2)
        .map(|pair| distance(pair[0], pair[1]))
        .sum();
    let chord_length = distance(points[0], points[points.len() - 1]);
    polygon_length - chord_length
}

fn distance(first: (f64, f64), second: (f64, f64)) -> f64 {
    (second.0 - first.0).hypot(second.1 - first.1)
}

fn point_line_distance(point: (f64, f64), start: (f64, f64), end: (f64, f64)) -> f64 {
    let dx = end.0 - start.0;
    let dy = end.1 - start.1;
    let length = dx.hypot(dy);
    if length == 0.0 {
        return distance(point, start);
    }
    ((point.0 - start.0) * dy - (point.1 - start.1) * dx).abs() / length
}

fn render_svg_tree(tree: &usvg::Tree) -> Result<NormalizedIcon, IconError> {
    let size = tree.size();
    if (size.width() - SVG_CANVAS as f32).abs() > 0.01
        || (size.height() - SVG_CANVAS as f32).abs() > 0.01
    {
        return Err(IconError::SvgUnsupported);
    }
    let mut pixmap =
        tiny_skia::Pixmap::new(SVG_CANVAS, SVG_CANVAS).ok_or(IconError::SvgUnsupported)?;
    {
        let mut target = pixmap.as_mut();
        resvg::render(tree, tiny_skia::Transform::identity(), &mut target);
    }
    let bytes = pixmap.encode_png().map_err(|_| IconError::SvgUnsupported)?;
    if bytes.len() > MAX_SVG_PNG_BYTES {
        return Err(IconError::SvgTooComplex);
    }
    Ok(NormalizedIcon {
        bytes,
        width: SVG_CANVAS,
        height: SVG_CANVAS,
    })
}

/// Detects APNG and animated WebP containers before any pixel decode.
pub fn is_animated_container(bytes: &[u8]) -> bool {
    is_apng(bytes) || is_animated_webp(bytes)
}

fn is_apng(bytes: &[u8]) -> bool {
    if !bytes.starts_with(&PNG_SIGNATURE) {
        return false;
    }

    let mut position = PNG_SIGNATURE.len();
    let mut saw_idat = false;
    while let Some(header_end) = position.checked_add(8) {
        if header_end > bytes.len() {
            return false;
        }
        let length = u32::from_be_bytes(
            bytes[position..position + 4]
                .try_into()
                .expect("four length bytes"),
        ) as usize;
        let kind = &bytes[position + 4..header_end];
        let Some(data_end) = header_end.checked_add(length) else {
            return false;
        };
        if data_end > bytes.len() {
            return false;
        }
        if kind == b"IDAT" {
            saw_idat = true;
        }
        if kind == b"acTL" && !saw_idat {
            return true;
        }
        let Some(next) = data_end.checked_add(4) else {
            return false;
        };
        position = next;
    }
    false
}

fn is_animated_webp(bytes: &[u8]) -> bool {
    if bytes.len() < 12 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
        return false;
    }

    let mut position: usize = 12;
    while let Some(header_end) = position.checked_add(8) {
        if header_end > bytes.len() {
            return false;
        }
        let length = u32::from_le_bytes(
            bytes[position..position + 4]
                .try_into()
                .expect("four length bytes"),
        ) as usize;
        let kind = &bytes[position + 4..header_end];
        let Some(data_end) = header_end.checked_add(length) else {
            return false;
        };
        if data_end > bytes.len() {
            return false;
        }

        if kind == b"ANIM" {
            return true;
        }
        if kind == b"VP8X" && length >= 1 && bytes[header_end] & 0x02 != 0 {
            return true;
        }

        let Some(next) = data_end.checked_add(length & 1) else {
            return false;
        };
        position = next;
    }
    false
}

/// Content-keyed safe asset file name for normalized PNG bytes.
pub fn asset_name(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("icon-{hash:016x}-{:x}.png", bytes.len())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Write;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use image::ImageEncoder;

    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "turbo-launcher-icons-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed),
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("test directory");
            Self(path)
        }

        fn join(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn png_bytes(width: u32, height: u32) -> Vec<u8> {
        png_bytes_with_color(width, height, [10, 20, 30, 255])
    }

    fn png_bytes_with_color(width: u32, height: u32, color: [u8; 4]) -> Vec<u8> {
        let pixels = image::RgbaImage::from_pixel(width, height, image::Rgba(color));
        let mut bytes = Vec::new();
        image::codecs::png::PngEncoder::new(&mut bytes)
            .write_image(
                pixels.as_raw(),
                width,
                height,
                image::ExtendedColorType::Rgba8,
            )
            .expect("encode png");
        bytes
    }

    fn png_header(width: u32, height: u32, bit_depth: u8, color_type: u8) -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.extend_from_slice(&13u32.to_be_bytes());
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.push(bit_depth);
        bytes.push(color_type);
        bytes.extend_from_slice(&[0, 0, 0]);
        bytes.extend_from_slice(&0u32.to_be_bytes());
        bytes
    }

    fn apng_with_ihdr_bytes() -> Vec<u8> {
        let png = png_bytes(2, 2);
        let mut bytes = png[..33].to_vec();
        bytes.extend_from_slice(&8u32.to_be_bytes());
        bytes.extend_from_slice(b"acTL");
        bytes.extend_from_slice(&[0, 0, 0, 1, 0, 0, 0, 0]);
        bytes.extend_from_slice(&[0, 0, 0, 0]);
        bytes.extend_from_slice(&png[33..]);
        bytes
    }

    fn bmp_dib_header(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&40u32.to_le_bytes());
        bytes.extend_from_slice(&(width as i32).to_le_bytes());
        bytes.extend_from_slice(&((height as i32) * 2).to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&32u16.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&(width * height * 4).to_le_bytes());
        bytes.extend_from_slice(&0i32.to_le_bytes());
        bytes.extend_from_slice(&0i32.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes
    }

    fn bmp_file_bytes() -> Vec<u8> {
        let mut bytes = b"BM".to_vec();
        bytes.extend_from_slice(&(14u32 + 40 + 4).to_le_bytes());
        bytes.extend_from_slice(&[0, 0, 0, 0]);
        bytes.extend_from_slice(&(14u32 + 40).to_le_bytes());
        bytes.extend_from_slice(&40u32.to_le_bytes());
        bytes.extend_from_slice(&1i32.to_le_bytes());
        bytes.extend_from_slice(&1i32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&24u16.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&4u32.to_le_bytes());
        bytes.extend_from_slice(&0i32.to_le_bytes());
        bytes.extend_from_slice(&0i32.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&[0, 0, 255, 0]);
        bytes
    }

    fn bmp_frame_bytes(
        width: u32,
        height: u32,
        color: [u8; 4],
        top_left_transparent: bool,
    ) -> Vec<u8> {
        let mut bytes = bmp_dib_header(width, height);
        for _ in 0..(width * height) {
            bytes.extend_from_slice(&[color[2], color[1], color[0], color[3]]);
        }
        let mask_row_bytes = width.div_ceil(32) * 4;
        let mut mask = vec![0u8; (mask_row_bytes * height) as usize];
        if top_left_transparent {
            let last_row = ((height - 1) * mask_row_bytes) as usize;
            mask[last_row] = 0x80;
        }
        bytes.extend_from_slice(&mask);
        bytes
    }

    struct IcoFrame {
        width: u8,
        height: u8,
        bit_depth: u16,
        payload: Vec<u8>,
    }

    impl IcoFrame {
        fn png(width: u32, height: u32, color: [u8; 4], bit_depth: u16) -> Self {
            Self {
                width: ico_dimension_byte(width),
                height: ico_dimension_byte(height),
                bit_depth,
                payload: png_bytes_with_color(width, height, color),
            }
        }

        fn bmp(width: u32, height: u32, color: [u8; 4], top_left_transparent: bool) -> Self {
            Self {
                width: ico_dimension_byte(width),
                height: ico_dimension_byte(height),
                bit_depth: 32,
                payload: bmp_frame_bytes(width, height, color, top_left_transparent),
            }
        }
    }

    fn ico_dimension_byte(value: u32) -> u8 {
        assert!(value > 0 && value <= 256, "ICO dimensions are 1..=256");
        if value == 256 {
            0
        } else {
            value as u8
        }
    }

    fn ico_bytes(frames: &[IcoFrame]) -> Vec<u8> {
        assert!(!frames.is_empty() && frames.len() <= u16::MAX as usize);
        let mut bytes = vec![0, 0, 1, 0];
        bytes.extend_from_slice(&(frames.len() as u16).to_le_bytes());
        let mut offset = 6 + frames.len() * 16;
        for frame in frames {
            bytes.push(frame.width);
            bytes.push(frame.height);
            bytes.push(0);
            bytes.push(0);
            bytes.extend_from_slice(&1u16.to_le_bytes());
            bytes.extend_from_slice(&frame.bit_depth.to_le_bytes());
            bytes.extend_from_slice(&(frame.payload.len() as u32).to_le_bytes());
            bytes.extend_from_slice(&(offset as u32).to_le_bytes());
            offset += frame.payload.len();
        }
        for frame in frames {
            bytes.extend_from_slice(&frame.payload);
        }
        bytes
    }

    fn jpeg_bytes(width: u32, height: u32) -> Vec<u8> {
        let pixels = image::RgbImage::from_pixel(width, height, image::Rgb([200, 120, 40]));
        let mut bytes = Vec::new();
        image::codecs::jpeg::JpegEncoder::new(&mut bytes)
            .write_image(
                pixels.as_raw(),
                width,
                height,
                image::ExtendedColorType::Rgb8,
            )
            .expect("encode jpeg");
        bytes
    }

    fn webp_bytes(width: u32, height: u32) -> Vec<u8> {
        let pixels = image::RgbaImage::from_pixel(width, height, image::Rgba([40, 160, 90, 255]));
        let mut bytes = Vec::new();
        image::codecs::webp::WebPEncoder::new_lossless(&mut bytes)
            .write_image(
                pixels.as_raw(),
                width,
                height,
                image::ExtendedColorType::Rgba8,
            )
            .expect("encode webp");
        bytes
    }

    fn apng_bytes() -> Vec<u8> {
        let static_png = png_bytes(2, 2);
        let mut bytes = static_png[..8].to_vec();
        bytes.extend_from_slice(&8u32.to_be_bytes());
        bytes.extend_from_slice(b"acTL");
        bytes.extend_from_slice(&[0, 0, 0, 1, 0, 0, 0, 0]);
        bytes.extend_from_slice(&[0, 0, 0, 0]);
        bytes.extend_from_slice(&static_png[8..]);
        bytes
    }

    fn animated_webp_bytes() -> Vec<u8> {
        let mut bytes = b"RIFF".to_vec();
        bytes.extend_from_slice(&100u32.to_le_bytes());
        bytes.extend_from_slice(b"WEBP");
        bytes.extend_from_slice(&10u32.to_le_bytes());
        bytes.extend_from_slice(b"VP8X");
        bytes.push(0x02);
        bytes.extend_from_slice(&[0u8; 9]);
        bytes.extend_from_slice(&[0u8; 4]);
        bytes
    }

    #[test]
    fn accepts_static_png_jpeg_and_webp_and_reencodes_png() {
        for (format, bytes) in [
            ("png", png_bytes(4, 3)),
            ("jpeg", jpeg_bytes(4, 3)),
            ("webp", webp_bytes(4, 3)),
        ] {
            let icon = validate_and_normalize(&bytes).unwrap_or_else(|error| {
                panic!("{format} was rejected: {error}");
            });
            assert_eq!((icon.width, icon.height), (4, 3), "format: {format}");
            assert_eq!(&icon.bytes[..8], b"\x89PNG\r\n\x1a\n", "format: {format}");
            let decoded = image::load_from_memory(&icon.bytes).expect("normalized png");
            assert_eq!((decoded.width(), decoded.height()), (4, 3));
        }
    }

    #[test]
    fn rejects_apng_and_animated_webp_before_pixel_decode() {
        assert!(is_animated_container(&apng_bytes()));
        assert!(is_animated_container(&animated_webp_bytes()));
        assert_eq!(
            validate_and_normalize(&apng_bytes()),
            Err(IconError::Animated),
        );
        assert_eq!(
            validate_and_normalize(&animated_webp_bytes()),
            Err(IconError::Animated),
        );
        assert!(!is_animated_container(&png_bytes(2, 2)));
        assert!(!is_animated_container(&webp_bytes(2, 2)));
        assert!(!is_animated_container(b"not an image"));
        assert!(!is_animated_container(b"RIFF"));
    }

    #[test]
    fn enforces_input_and_dimension_caps() {
        let oversized = vec![0u8; (MAX_INPUT_BYTES + 1) as usize];
        assert_eq!(validate_and_normalize(&oversized), Err(IconError::TooLarge),);
        assert_eq!(
            validate_and_normalize(&png_bytes(MAX_DIMENSION + 1, 1)),
            Err(IconError::DimensionsTooLarge),
        );
        assert!(validate_and_normalize(&png_bytes(MAX_DIMENSION, 1)).is_ok());
        assert_eq!(
            validate_and_normalize(b"not an image"),
            Err(IconError::DecodeFailed),
        );
    }

    #[test]
    fn bounds_local_file_reads() {
        let dir = TempDir::new();
        let missing = dir.join("missing.png");
        assert!(matches!(read_bounded(&missing), Err(IconError::Io(_))));

        let directory = dir.join("folder");
        fs::create_dir(&directory).unwrap();
        assert!(matches!(read_bounded(&directory), Err(IconError::Io(_))));

        let oversized = dir.join("big.bin");
        let mut file = File::create(&oversized).unwrap();
        file.write_all(&vec![0u8; (MAX_INPUT_BYTES + 1) as usize])
            .unwrap();
        assert_eq!(read_bounded(&oversized), Err(IconError::TooLarge));

        let valid = dir.join("small.png");
        fs::write(&valid, png_bytes(2, 2)).unwrap();
        assert!(read_bounded(&valid).is_ok());
    }

    #[test]
    fn revalidates_worker_produced_png_without_relaxing_raster_bounds() {
        let png = png_bytes(4, 3);
        let icon = validate_normalized_png(&png).expect("normalized png");
        assert_eq!((icon.width, icon.height), (4, 3));
        assert_eq!(&icon.bytes[..8], b"\x89PNG\r\n\x1a\n");

        assert_eq!(
            validate_normalized_png(&jpeg_bytes(4, 3)),
            Err(IconError::UnsupportedFormat),
        );
        assert_eq!(
            validate_normalized_png(&apng_bytes()),
            Err(IconError::Animated),
        );
        assert_eq!(
            validate_normalized_png(&png_bytes(MAX_DIMENSION + 1, 1)),
            Err(IconError::DimensionsTooLarge),
        );
        assert_eq!(
            validate_normalized_png(&vec![0u8; (MAX_NORMALIZED_BYTES + 1) as usize]),
            Err(IconError::TooLarge),
        );
    }

    #[test]
    fn names_assets_by_content_with_a_safe_png_name() {
        let first = png_bytes(2, 2);
        let second = png_bytes(3, 3);
        let name = asset_name(&first);
        assert!(valid_name(&name), "name: {name}");
        assert_eq!(name, asset_name(&first));
        assert_ne!(name, asset_name(&second));
        assert!(name.ends_with(".png"));
    }

    #[test]
    fn accepts_web_ico_and_selects_largest_frame_before_depth() {
        let small_high_depth = IcoFrame::png(16, 16, [255, 0, 0, 255], 32);
        let large_low_depth = IcoFrame::png(32, 32, [0, 255, 0, 255], 8);
        let icon = validate_and_normalize(&ico_bytes(&[small_high_depth, large_low_depth]))
            .expect("admitted ICO");
        assert_eq!((icon.width, icon.height), (32, 32));
        assert_eq!(&icon.bytes[..8], b"\x89PNG\r\n\x1a\n");
        let decoded = image::load_from_memory(&icon.bytes)
            .expect("normalized PNG")
            .to_rgba8();
        assert_eq!(decoded.get_pixel(0, 0).0, [0, 255, 0, 255]);
    }

    #[test]
    fn selects_ico_ties_by_depth_then_file_order() {
        let low_depth = IcoFrame::png(8, 8, [1, 2, 3, 255], 8);
        let high_depth = IcoFrame::png(8, 8, [4, 5, 6, 255], 32);
        let icon =
            validate_and_normalize(&ico_bytes(&[low_depth, high_depth])).expect("admitted ICO");
        let decoded = image::load_from_memory(&icon.bytes)
            .expect("normalized PNG")
            .to_rgba8();
        assert_eq!(decoded.get_pixel(0, 0).0, [4, 5, 6, 255]);

        let first = IcoFrame::png(8, 8, [7, 8, 9, 255], 32);
        let second = IcoFrame::png(8, 8, [10, 11, 12, 255], 32);
        let icon = validate_and_normalize(&ico_bytes(&[first, second])).expect("admitted ICO");
        let decoded = image::load_from_memory(&icon.bytes)
            .expect("normalized PNG")
            .to_rgba8();
        assert_eq!(decoded.get_pixel(0, 0).0, [7, 8, 9, 255]);
    }

    #[test]
    fn decodes_selected_ico_bmp_frame_and_applies_its_mask() {
        let png = IcoFrame::png(16, 16, [0, 0, 255, 255], 32);
        let bmp = IcoFrame::bmp(32, 32, [255, 0, 0, 255], true);
        let icon = validate_and_normalize(&ico_bytes(&[png, bmp])).expect("admitted ICO");
        assert_eq!((icon.width, icon.height), (32, 32));
        let decoded = image::load_from_memory(&icon.bytes)
            .expect("normalized PNG")
            .to_rgba8();
        assert_eq!(decoded.get_pixel(0, 0).0, [255, 0, 0, 0]);
        assert_eq!(decoded.get_pixel(1, 0).0, [255, 0, 0, 255]);
    }

    #[test]
    fn rejects_invalid_ico_directories_and_ranges() {
        let frame = IcoFrame::png(16, 16, [1, 2, 3, 255], 32);
        let valid = ico_bytes(std::slice::from_ref(&frame));

        let mut empty = valid.clone();
        empty[4..6].copy_from_slice(&0u16.to_le_bytes());
        assert_eq!(
            validate_and_normalize(&empty),
            Err(IconError::UnsupportedFormat)
        );

        let mut too_many = valid.clone();
        too_many[4..6].copy_from_slice(&33u16.to_le_bytes());
        assert_eq!(
            validate_and_normalize(&too_many),
            Err(IconError::UnsupportedFormat)
        );

        let mut cursor = valid.clone();
        cursor[2..4].copy_from_slice(&2u16.to_le_bytes());
        assert_eq!(
            validate_and_normalize(&cursor),
            Err(IconError::DecodeFailed)
        );

        let mut before_directory = valid.clone();
        before_directory[6 + 12..6 + 16].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(
            validate_and_normalize(&before_directory),
            Err(IconError::DecodeFailed)
        );

        let mut out_of_bounds = valid.clone();
        out_of_bounds[6 + 8..6 + 12].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(
            validate_and_normalize(&out_of_bounds),
            Err(IconError::DecodeFailed)
        );

        let second = IcoFrame::png(16, 16, [4, 5, 6, 255], 32);
        let mut overlap = ico_bytes(&[frame, second]);
        let first_offset = u32::from_le_bytes(overlap[6 + 12..6 + 16].try_into().unwrap());
        overlap[6 + 16 + 12..6 + 16 + 16].copy_from_slice(&first_offset.to_le_bytes());
        assert_eq!(
            validate_and_normalize(&overlap),
            Err(IconError::DecodeFailed)
        );
    }

    #[test]
    fn rejects_ico_dimension_mismatches_and_oversized_frames() {
        let mismatched = IcoFrame {
            width: ico_dimension_byte(16),
            height: ico_dimension_byte(16),
            bit_depth: 32,
            payload: png_bytes(32, 32),
        };
        assert_eq!(
            validate_and_normalize(&ico_bytes(&[mismatched])),
            Err(IconError::DecodeFailed)
        );

        let oversized_png = IcoFrame {
            width: 0,
            height: 0,
            bit_depth: 32,
            payload: png_header(2048, 1024, 8, 6),
        };
        assert_eq!(
            validate_and_normalize(&ico_bytes(&[oversized_png])),
            Err(IconError::DimensionsTooLarge)
        );

        let oversized_bmp = IcoFrame {
            width: 0,
            height: 0,
            bit_depth: 32,
            payload: bmp_dib_header(2048, 1024),
        };
        assert_eq!(
            validate_and_normalize(&ico_bytes(&[oversized_bmp])),
            Err(IconError::DimensionsTooLarge)
        );
    }

    #[test]
    fn rejects_ico_animated_unsupported_and_non_rgba_frames() {
        let animated = IcoFrame {
            width: ico_dimension_byte(2),
            height: ico_dimension_byte(2),
            bit_depth: 32,
            payload: apng_with_ihdr_bytes(),
        };
        assert_eq!(
            validate_and_normalize(&ico_bytes(&[animated])),
            Err(IconError::Animated)
        );

        let unsupported = IcoFrame {
            width: ico_dimension_byte(16),
            height: ico_dimension_byte(16),
            bit_depth: 32,
            payload: b"not an image".to_vec(),
        };
        assert_eq!(
            validate_and_normalize(&ico_bytes(&[unsupported])),
            Err(IconError::UnsupportedFormat)
        );

        let non_rgba = IcoFrame {
            width: ico_dimension_byte(16),
            height: ico_dimension_byte(16),
            bit_depth: 32,
            payload: png_header(16, 16, 8, 0),
        };
        assert_eq!(
            validate_and_normalize(&ico_bytes(&[non_rgba])),
            Err(IconError::UnsupportedFormat)
        );
    }

    #[test]
    fn admits_at_most_32_ico_directory_entries() {
        let frames: Vec<_> = (0..32)
            .map(|index| IcoFrame::png(1, 1, [index as u8, 0, 0, 255], 32))
            .collect();
        assert!(validate_and_normalize(&ico_bytes(&frames)).is_ok());

        let frames: Vec<_> = (0..33)
            .map(|index| IcoFrame::png(1, 1, [index as u8, 0, 0, 255], 32))
            .collect();
        assert_eq!(
            validate_and_normalize(&ico_bytes(&frames)),
            Err(IconError::UnsupportedFormat)
        );
    }

    #[test]
    fn web_ico_input_is_capped_before_admission() {
        let mut bytes = ico_bytes(&[IcoFrame::png(1, 1, [0, 0, 0, 255], 32)]);
        bytes.resize((MAX_INPUT_BYTES + 1) as usize, 0);
        assert_eq!(validate_and_normalize(&bytes), Err(IconError::TooLarge));
    }

    #[test]
    fn local_file_reads_still_reject_ico_while_web_normalization_accepts_it() {
        let dir = TempDir::new();
        let path = dir.join("favicon.ico");
        let bytes = ico_bytes(&[IcoFrame::png(16, 16, [10, 20, 30, 255], 32)]);
        fs::write(&path, &bytes).unwrap();
        assert_eq!(read_bounded(&path), Err(IconError::UnsupportedFormat));
        assert_eq!(
            validate_and_normalize(&bytes).map(|icon| (icon.width, icon.height)),
            Ok((16, 16))
        );
    }

    #[test]
    fn direct_bmp_input_is_still_unsupported() {
        assert_eq!(
            validate_and_normalize(&bmp_file_bytes()),
            Err(IconError::UnsupportedFormat)
        );
    }

    fn valid_name(name: &str) -> bool {
        name.starts_with("icon-")
            && name.ends_with(".png")
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
    }

    mod svg_tests {
        use super::*;

        const SVG_CAP_BYTES: usize = 64 * 1024;
        const PATH_SEGMENT_CAP: usize = 256;

        fn svg_document(body: &str) -> String {
            format!(r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10">{body}</svg>"##)
        }

        fn svg_bytes(body: &str) -> Vec<u8> {
            svg_document(body).into_bytes()
        }

        fn accepted(body: &str) -> NormalizedIcon {
            validate_and_normalize(&svg_bytes(body)).unwrap_or_else(|error| {
                panic!("SVG was rejected: {error}; body: {body}");
            })
        }

        fn rejected(body: &str) {
            assert!(
                validate_and_normalize(&svg_bytes(body)).is_err(),
                "SVG was admitted: {body}"
            );
        }

        #[test]
        fn admits_minimal_svg_path_as_a_bounded_png() {
            let icon = accepted(r##"<rect x="0" y="0" width="10" height="10" fill="#ff0000"/>"##);
            assert_eq!((icon.width, icon.height), (128, 128));
            assert_eq!(&icon.bytes[..8], b"\x89PNG\r\n\x1a\n");
            let decoded = image::load_from_memory(&icon.bytes)
                .expect("normalized SVG PNG")
                .to_rgba8();
            assert_eq!(decoded.dimensions(), (128, 128));
            assert_eq!(decoded.get_pixel(64, 64).0, [255, 0, 0, 255]);
        }

        #[test]
        fn admits_basic_shapes_paths_and_solid_paints() {
            accepted(
                r##"
                <rect x="0" y="0" width="5" height="5" fill="#ff0000"/>
                <circle cx="5" cy="5" r="2" fill="#00ff00"/>
                <ellipse cx="5" cy="5" rx="2" ry="1" fill="#0000ff"/>
                <line x1="0" y1="0" x2="10" y2="10" stroke="#ffffff" stroke-width="1"/>
                <polyline points="0,0 2,2 4,0" fill="none" stroke="#ffffff"/>
                <polygon points="0,0 2,2 4,0" fill="#00ffff"/>
                "##,
            );
        }

        #[test]
        fn admits_line_quadratic_cubic_and_smooth_path_commands() {
            accepted(
                r##"<path d="M 1 1 l 2 0 h 1 v 1 c 1 0 1 1 0 1 s -1 1 -2 0 q -1 0 -1 -1 t -1 -1 z" fill="#123456"/>"##,
            );
        }

        #[test]
        fn rejects_arcs_scripts_and_resource_features() {
            rejected(r##"<path d="M0 0 A 1 1 0 0 1 2 2" fill="#000"/>"##);
            rejected(r##"<script>alert(1)</script>"##);
            rejected(r##"<style>path{fill:red}</style>"##);
            rejected(r##"<text x="0" y="5">x</text>"##);
            rejected(r##"<image href="file:///etc/passwd" width="10" height="10"/>"##);
            rejected(r##"<use href="#x"/>"##);
            rejected(r##"<path d="M0 0 L10 10" fill="url(#g)"/>"##);
            rejected(r##"<path d="M0 0 L10 10" transform="translate(1 1)"/>"##);
            rejected(r##"<path d="M0 0 L10 10" style="fill:red"/>"##);
            rejected(
                r##"<line x1="0" y1="0" x2="10" y2="0" stroke="#000" stroke-dasharray="1 1"/>"##,
            );
        }

        #[test]
        fn rejects_over_budget_xml_shapes_geometry_and_stroke() {
            let mut oversized = svg_document("");
            oversized.push_str(&" ".repeat(SVG_CAP_BYTES));
            assert!(validate_and_normalize(oversized.as_bytes()).is_err());

            let elements = "<path d=\"M0 0 L1 1\" fill=\"#000\"/>".repeat(128);
            rejected(&elements);

            let nested = format!(
                "{}{}{}",
                "<g>".repeat(13),
                r##"<path d="M0 0 L1 1" fill="#000"/>"##,
                "</g>".repeat(13)
            );
            rejected(&nested);

            let mut segments = String::from(r##"<path d="M 0 0"##);
            for _ in 0..=PATH_SEGMENT_CAP {
                segments.push_str(" L 0 0");
            }
            segments.push_str(r##"" fill="#000"/>"##);
            rejected(&segments);

            rejected(r##"<path d="M41 0 L41 0" fill="#000"/>"##);
            rejected(r##"<line x1="0" y1="0" x2="10" y2="0" stroke="#000" stroke-width="41"/>"##);
        }

        #[test]
        fn enforces_viewport_units_and_coordinate_bounds() {
            let width_only = br##"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"><rect x="0" y="0" width="10" height="10" fill="#000"/></svg>"##;
            assert!(validate_and_normalize(width_only).is_ok());

            let zero_viewport = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 0 10"><rect x="0" y="0" width="1" height="1"/></svg>"##;
            assert!(validate_and_normalize(zero_viewport).is_err());

            let units = br##"<svg xmlns="http://www.w3.org/2000/svg" width="10px" height="10px"><rect x="0" y="0" width="1" height="1"/></svg>"##;
            assert!(validate_and_normalize(units).is_err());

            accepted(r##"<path d="M-40 0 L40 0" fill="#000"/>"##);
            rejected(r##"<path d="M-40.001 0 L0 0" fill="#000"/>"##);
            rejected(r##"<path d="M40 0 l1 0" fill="#000"/>"##);
            rejected(r##"<path d="M0 0 C41 0 0 0 0 0" fill="#000"/>"##);
        }

        #[test]
        fn local_file_reads_still_reject_svg_while_web_import_accepts_it() {
            let dir = TempDir::new();
            let path = dir.join("icon.svg");
            let bytes = svg_bytes(r##"<rect x="0" y="0" width="10" height="10" fill="#ff0000"/>"##);
            fs::write(&path, &bytes).unwrap();
            assert_eq!(read_bounded(&path), Err(IconError::UnsupportedFormat));
            assert!(validate_and_normalize(&bytes).is_ok());
        }

        #[test]
        fn svg_output_is_deterministic_and_inert_png() {
            let body = r##"<circle cx="5" cy="5" r="5" fill="#336699"/>"##;
            let first = accepted(body);
            let second = accepted(body);
            assert_eq!(first.bytes, second.bytes);
            assert_eq!(&first.bytes[..8], b"\x89PNG\r\n\x1a\n");
            assert!(!first.bytes.starts_with(b"<svg"));
            let decoded = image::load_from_memory(&first.bytes).expect("inert PNG");
            assert_eq!((decoded.width(), decoded.height()), (128, 128));
        }

        #[test]
        fn enforces_the_approved_cap_boundaries() {
            let mut exact =
                svg_document(r##"<rect x="0" y="0" width="10" height="10" fill="#ff0000"/>"##);
            let padding = SVG_CAP_BYTES - exact.len();
            exact.insert_str(exact.len() - 6, &" ".repeat(padding));
            assert_eq!(exact.len(), SVG_CAP_BYTES);
            assert!(validate_and_normalize(exact.as_bytes()).is_ok());
            exact.push(' ');
            assert!(validate_and_normalize(exact.as_bytes()).is_err());

            let accepted_elements = "<path d=\"M0 0 L1 1\" fill=\"#000\"/>".repeat(127);
            assert!(validate_and_normalize(svg_bytes(&accepted_elements).as_slice()).is_ok());

            let accepted_nesting = format!(
                "{}{}{}",
                "<g>".repeat(11),
                r##"<path d="M0 0 L1 1" fill="#000"/>"##,
                "</g>".repeat(11)
            );
            assert!(validate_and_normalize(svg_bytes(&accepted_nesting).as_slice()).is_ok());

            let mut accepted_segments = String::from(r##"<path d="M 0 0"##);
            for _ in 0..PATH_SEGMENT_CAP - 1 {
                accepted_segments.push_str(" L 0 0");
            }
            accepted_segments.push_str(r##"" fill="#000"/>"##);
            assert!(validate_and_normalize(svg_bytes(&accepted_segments).as_slice()).is_ok());

            accepted(r##"<line x1="0" y1="0" x2="10" y2="0" stroke="#000" stroke-width="40"/>"##);
        }

        #[test]
        fn bounds_curve_expansion_and_stroke_work() {
            let mut curves = String::from(r##"<path d="M 0 0"##);
            for _ in 0..PATH_SEGMENT_CAP - 1 {
                curves.push_str(" C 40 40 -40 -40 0 0");
            }
            curves.push_str(r##"" fill="#000"/>"##);
            let icon = accepted(&curves);
            let decoded = image::load_from_memory(&icon.bytes).expect("bounded curve PNG");
            assert_eq!((decoded.width(), decoded.height()), (128, 128));

            let mut over = String::from(r##"<path d="M 0 0"##);
            for _ in 0..PATH_SEGMENT_CAP {
                over.push_str(" C 40 40 -40 -40 0 0");
            }
            over.push_str(r##"" fill="#000"/>"##);
            rejected(&over);
        }

        #[test]
        fn renders_admitted_curves_with_usable_geometry() {
            let icon = accepted(r##"<path d="M1 8 Q5 1 9 8 L9 9 L1 9 Z" fill="#00ff00"/>"##);
            let decoded = image::load_from_memory(&icon.bytes)
                .expect("normalized curve PNG")
                .to_rgba8();
            assert_eq!(decoded.get_pixel(64, 64).0, [0, 255, 0, 255]);
        }

        #[test]
        fn svg_options_close_resource_lookup() {
            let options = svg_options();
            assert!(options.resources_dir.is_none());
            assert!(options.style_sheet.is_none());
            let data = (options.image_href_resolver.resolve_data)(
                "image/svg+xml",
                std::sync::Arc::new(b"<svg/>".to_vec()),
                &options,
            );
            assert!(data.is_none());
            let reference = (options.image_href_resolver.resolve_string)("/etc/passwd", &options);
            assert!(reference.is_none());
        }

        #[test]
        fn sanitized_geometry_is_line_only_and_never_reuses_input_xml() {
            let source =
                svg_document(r##"<path d="M0 0 C 2 4 6 4 8 0 Q 10 2 8 4 Z" fill="#123456"/>"##);
            let document = parse_svg_xml(&source).expect("admitted source XML");
            let sanitized = admit_svg(&document).expect("sanitized SVG");
            assert!(sanitized.starts_with("<svg"));
            assert!(sanitized.contains("<path"));
            assert!(!sanitized.contains(" C "));
            assert!(!sanitized.contains(" Q "));
            assert!(!sanitized.contains(" A "));
            assert!(parse_svg_xml(&sanitized).is_ok());
        }

        #[test]
        fn rejects_namespaced_dtd_text_and_instruction_features() {
            rejected(r##"<linearGradient id="g"/>"##);
            rejected(r##"<filter id="f"/>"##);
            rejected(r##"<animate attributeName="x"/>"##);
            rejected(r##"<foreignObject/>"##);
            rejected(r##"<defs><path d="M0 0 L1 1"/></defs>"##);
            rejected(r##"<title>title</title>"##);
            rejected(r##"<svg viewBox="0 0 1 1"><rect width="1" height="1"/></svg>"##);
            rejected(r##"<path d="M0 0 L1 1" class="x"/>"##);
            rejected(r##"<path d="M0 0 L1 1" id="x"/>"##);
            rejected(r##"<path d="M0 0 L1 1" mask="url(#m)"/>"##);
            rejected(r##"<path d="M0 0 L1 1" clip-path="url(#c)"/>"##);
            rejected(r##"<path d="M0 0 L1 1" onload="alert(1)"/>"##);
            rejected(r##"<path d="M0 0 L1 1" vector-effect="non-scaling-stroke"/>"##);
            rejected(r##"<path d="M0 0 L1 1" stroke-miterlimit="10" stroke="#000"/>"##);
            rejected(r##"<path d="M0 0 L1 1" fill="currentColor"/>"##);
            rejected("non-whitespace text");
            rejected(r##"<?xml-stylesheet href="file:///etc/passwd"?>"##);
            assert!(validate_and_normalize(
                b"<!DOCTYPE svg [<!ENTITY x \"file:///etc/passwd\">]><svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 1 1\">&x;</svg>"
            )
            .is_err());
        }

        #[test]
        fn supports_namespace_optional_and_common_width_forms_without_weakening_limits() {
            let no_namespace = br##"<svg viewBox="0 0 10 10"><rect x="0" y="0" width="10" height="10" fill="#000"/></svg>"##;
            assert!(validate_and_normalize(no_namespace).is_ok());

            let wrong_namespace = br##"<svg xmlns="http://example.com/svg" viewBox="0 0 10 10"><rect x="0" y="0" width="10" height="10"/></svg>"##;
            assert!(validate_and_normalize(wrong_namespace).is_err());

            let xlink = br##"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" viewBox="0 0 10 10"><path d="M0 0 L1 1" xlink:href="#x"/></svg>"##;
            assert!(validate_and_normalize(xlink).is_err());

            let width_percent = br##"<svg xmlns="http://www.w3.org/2000/svg" width="100%" height="100%" viewBox="0 0 10 10"><rect x="0" y="0" width="10" height="10" fill="#000"/></svg>"##;
            assert!(validate_and_normalize(width_percent).is_ok());

            let invalid_opacity = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><rect x="0" y="0" width="10" height="10" opacity="1.1"/></svg>"##;
            assert!(validate_and_normalize(invalid_opacity).is_err());
        }
    }

    #[test]
    fn live_favicons_are_static_bounded_rasters_decoded_to_rgba() {
        let png = png_bytes_with_color(32, 32, [1, 2, 3, 255]);
        let decoded = decode_live_favicon(&png).expect("32x32 png");
        assert_eq!((decoded.width, decoded.height), (32, 32));
        assert_eq!(decoded.rgba.len(), 32 * 32 * 4);
        assert_eq!(&decoded.rgba[..4], &[1, 2, 3, 255]);

        let largest = png_bytes_with_color(64, 64, [9, 8, 7, 255]);
        let decoded = decode_live_favicon(&largest).expect("64x64 png");
        assert_eq!((decoded.width, decoded.height), (64, 64));
        assert_eq!(decoded.rgba.len(), 64 * 64 * 4);

        let rgb = [255u8, 0, 0].repeat(8 * 8);
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 80)
            .encode(&rgb, 8, 8, image::ExtendedColorType::Rgb8)
            .expect("encode jpeg");
        let decoded = decode_live_favicon(&jpeg).expect("jpeg");
        assert_eq!((decoded.width, decoded.height), (8, 8));
        assert_eq!(decoded.rgba.len(), 8 * 8 * 4);

        let rgba = [0u8, 0, 255, 255].repeat(8 * 8);
        let mut webp = Vec::new();
        image::codecs::webp::WebPEncoder::new_lossless(&mut webp)
            .encode(&rgba, 8, 8, image::ExtendedColorType::Rgba8)
            .expect("encode webp");
        let decoded = decode_live_favicon(&webp).expect("webp");
        assert_eq!((decoded.width, decoded.height), (8, 8));
        assert_eq!(decoded.rgba.len(), 8 * 8 * 4);

        for (name, bytes) in [
            ("oversized png", png_bytes(65, 65)),
            ("too many bytes", vec![0u8; MAX_LIVE_FAVICON_BYTES + 1]),
            (
                "markup",
                b"<svg xmlns=\"http://www.w3.org/2000/svg\"><rect/></svg>".to_vec(),
            ),
            (
                "ico",
                vec![0, 0, 1, 0, 1, 0, 16, 16, 0, 0, 1, 0, 32, 0, 0, 0],
            ),
            ("animated png", apng_with_ihdr_bytes()),
            ("garbage", vec![1, 2, 3, 4, 5]),
        ] {
            assert!(
                decode_live_favicon(&bytes).is_err(),
                "{name} must be refused",
            );
        }
    }
}
