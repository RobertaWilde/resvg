// Copyright 2026 the Resvg Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Explicit color-space conversion, document declarations and out-of-gamut handling.
//!
//! Untagged SVG colors are interpreted as sRGB by the SVG/CSS specifications. When the same
//! document is exported for an sRGB target and previewed on a Display P3 display (or vice
//! versa), the raw byte values are interpreted with different primaries, so the two outputs
//! no longer match. This module makes the whole chain explicit:
//!
//! 1. Resolve the source space from the document declaration. A missing declaration falls
//!    back to [`ColorSpace::Srgb`] and the record keeps `declared = false`.
//! 2. Decode the source transfer curve into linear light.
//! 3. Convert between the sRGB/Rec.709 and Display P3 primary sets with a D65 matrix.
//! 4. Detect colors that fall outside the target gamut before any mapping.
//! 5. Apply the configured [`GamutPolicy`] (hard clip or luminance-preserving compression).
//! 6. Encode the target transfer curve and quantize back to 8-bit straight RGBA.
//!
//! Every converted primitive produces a [`ColorConversionRecord`] with the five required
//! pieces: the input color, source space, target space, conversion result and the
//! out-of-gamut flag. The batch entry points are allocation-friendly and the 100k-primitive
//! conversion stays well below the 50 ms budget in release and debug builds thanks to
//! 256/65536-entry transfer lookup tables and a tight hot loop.

use std::cell::RefCell;
use std::fmt;
use std::str::FromStr;
use std::sync::LazyLock;

use usvg::roxmltree;

/// A straight (non-premultiplied) RGBA8 color.
///
/// The RGB components are stored in the color space named by the surrounding
/// [`ColorConversionRecord`]; alpha is independent of the color space and is never
/// transformed.
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub struct Rgba8 {
    /// Red component, `0..=255`.
    pub r: u8,
    /// Green component, `0..=255`.
    pub g: u8,
    /// Blue component, `0..=255`.
    pub b: u8,
    /// Alpha component, `0..=255`; `255` is fully opaque.
    pub a: u8,
}

impl Rgba8 {
    /// Creates a straight RGBA8 color.
    #[inline]
    pub const fn new(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    /// Creates an opaque RGB8 color.
    #[inline]
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self::new(r, g, b, 255)
    }

    /// Returns `true` when the three color components are equal, i.e. the color is gray.
    ///
    /// Gray colors lie on the neutral axis, which is preserved by every D65 RGB matrix in
    /// this module, so a gray converted between sRGB and Display P3 keeps equal components.
    #[inline]
    pub const fn is_gray(self) -> bool {
        self.r == self.g && self.g == self.b
    }

    /// Premultiplies the color by its alpha using the same rounding rule as `tiny-skia`.
    #[inline]
    pub fn premultiplied(self) -> PremultipliedRgba8 {
        PremultipliedRgba8::new(
            premultiply_u8(self.r, self.a),
            premultiply_u8(self.g, self.a),
            premultiply_u8(self.b, self.a),
            self.a,
        )
    }
}

/// A premultiplied RGBA8 color, as stored in `tiny-skia` pixmaps.
///
/// In premultiplied storage each RGB component is already multiplied by `a / 255`, so the
/// invariant `r <= a`, `g <= a`, `b <= a` holds. Color-space matrices must be applied to
/// straight colors; use [`PremultipliedRgba8::to_straight`] before conversion.
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub struct PremultipliedRgba8 {
    /// Premultiplied red component.
    pub r: u8,
    /// Premultiplied green component.
    pub g: u8,
    /// Premultiplied blue component.
    pub b: u8,
    /// Alpha component, `0..=255`.
    pub a: u8,
}

impl PremultipliedRgba8 {
    /// Creates a premultiplied color without checking the `component <= alpha` invariant.
    #[inline]
    pub const fn new(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    /// Converts back to a straight (non-premultiplied) color.
    ///
    /// The division is rounded to nearest; values are clamped to `0..=255`. A fully
    /// transparent pixel (`a == 0`) becomes straight `(0, 0, 0, 0)`.
    #[inline]
    pub fn to_straight(self) -> Rgba8 {
        if self.a == 0 {
            return Rgba8::new(0, 0, 0, 0);
        }
        let unpremultiply = |c: u8| -> u8 {
            let value = u32::from(c) * 255 + u32::from(self.a) / 2;
            (value / u32::from(self.a)).min(255) as u8
        };
        Rgba8::new(
            unpremultiply(self.r),
            unpremultiply(self.g),
            unpremultiply(self.b),
            self.a,
        )
    }
}

/// Rounds `c * a / 255` with the integer rule used by `tiny-skia::color::premultiply_u8`.
#[inline]
fn premultiply_u8(c: u8, a: u8) -> u8 {
    let product = u32::from(c) * u32::from(a) + 128;
    ((product + (product >> 8)) >> 8) as u8
}

/// Supported color spaces for document declarations and render targets.
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub enum ColorSpace {
    /// sRGB / Rec.709 primaries with the sRGB transfer curve and D65 white.
    ///
    /// This is the default space for untagged SVG colors and the default raster output.
    #[default]
    Srgb,
    /// Display P3: DCI-P3 primaries, D65 white and the sRGB transfer curve.
    ///
    /// This is the wide-gamut target used by Apple/Android P3 displays and exported P3 PNGs.
    DisplayP3,
    /// Linear-light sRGB (Rec.709 primaries, no transfer curve).
    ///
    /// Used for linear-light interpolation and as an intermediate working space.
    LinearSrgb,
}

impl ColorSpace {
    /// Returns the canonical machine-readable name used in reports and CLI values.
    #[inline]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Srgb => "srgb",
            Self::DisplayP3 => "display-p3",
            Self::LinearSrgb => "linear-srgb",
        }
    }

    /// Parses a color-space name from a document declaration or command line.
    ///
    /// Accepted aliases are case-insensitive and accept `_`/`-` separators:
    /// `srgb`, `display-p3`/`displayp3`/`p3`/`dci-p3`, `linear-srgb`/`srgb-linear`.
    pub fn parse_name(value: &str) -> Option<Self> {
        let normalized = value.trim().to_ascii_lowercase().replace('_', "-");
        match normalized.as_str() {
            "srgb" | "iec61966-2-1" | "srgb-iec61966-2-1" => Some(Self::Srgb),
            "display-p3" | "displayp3" | "p3" | "dci-p3" | "display-p3-d65" => {
                Some(Self::DisplayP3)
            }
            "linear-srgb" | "linearsrgb" | "srgb-linear" | "linear-rgb" => Some(Self::LinearSrgb),
            _ => None,
        }
    }

    /// Primary set this space is built from. Transfer curves differ but are handled separately.
    #[inline]
    const fn primary_set(self) -> PrimarySet {
        match self {
            Self::Srgb | Self::LinearSrgb => PrimarySet::Srgb,
            Self::DisplayP3 => PrimarySet::P3,
        }
    }

    /// Transfer function applied to encoded components.
    #[inline]
    const fn transfer(self) -> Transfer {
        match self {
            Self::Srgb | Self::DisplayP3 => Transfer::SrgbCurve,
            Self::LinearSrgb => Transfer::Linear,
        }
    }

    /// Luminance coefficients of the linear primary set, used by gamut compression.
    #[inline]
    fn luma_coefficients(self) -> [f32; 3] {
        match self.primary_set() {
            PrimarySet::Srgb => [0.21264, 0.71517, 0.07219],
            PrimarySet::P3 => [0.2289746, 0.6917385, 0.0792869],
        }
    }
}

impl fmt::Display for ColorSpace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl FromStr for ColorSpace {
    type Err = ColorSpaceParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_name(s).ok_or(ColorSpaceParseError::InvalidColorSpace)
    }
}

/// Whether the source color space was explicitly declared by the SVG document.
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub enum DocumentColorSpace {
    /// The document carries no color-space declaration.
    ///
    /// Per SVG/CSS rules untagged colors are sRGB; the resolver records this fallback so
    /// callers can tell an implicit sRGB source from an explicit one.
    #[default]
    Undeclared,
    /// The document explicitly declares the given source space.
    Declared(ColorSpace),
}

impl DocumentColorSpace {
    /// Resolves the concrete source space and whether the declaration was explicit.
    #[inline]
    pub const fn resolve(self) -> (ColorSpace, bool) {
        match self {
            Self::Undeclared => (ColorSpace::Srgb, false),
            Self::Declared(space) => (space, true),
        }
    }

    /// Returns `true` when the document explicitly declared a color space.
    #[inline]
    pub const fn is_declared(self) -> bool {
        matches!(self, Self::Declared(_))
    }
}

/// How colors outside the target gamut are handled.
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub enum GamutPolicy {
    /// Clamp out-of-range linear components to `0..=1` before encoding.
    ///
    /// This is the standard renderer behavior and never changes in-gamut colors.
    #[default]
    Clip,
    /// Compress out-of-gamut chroma toward the neutral axis while preserving luminance.
    ///
    /// The compression factor is the largest value that brings every component back into
    /// `0..=1`; the resulting color stays inside the target gamut and keeps the original
    /// lightness.
    Compress,
}

impl GamutPolicy {
    /// Returns the canonical name used in reports and CLI values.
    #[inline]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Clip => "clip",
            Self::Compress => "compress",
        }
    }

    /// Parses a policy name (`clip` or `compress`).
    pub fn parse_name(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "clip" | "clamp" | "hard-clip" => Some(Self::Clip),
            "compress" | "map" | "gamut-map" | "chroma-compress" => Some(Self::Compress),
            _ => None,
        }
    }
}

impl fmt::Display for GamutPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl FromStr for GamutPolicy {
    type Err = ColorSpaceParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_name(s).ok_or(ColorSpaceParseError::InvalidGamutPolicy)
    }
}

/// Errors returned by color-space name and SVG declaration parsing.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ColorSpaceParseError {
    /// The SVG source is not well-formed XML.
    InvalidXml,
    /// A declared color-space name is not supported.
    InvalidColorSpace,
    /// A gamut-policy name is not supported.
    InvalidGamutPolicy,
}

impl fmt::Display for ColorSpaceParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidXml => f.write_str("invalid XML in SVG source"),
            Self::InvalidColorSpace => {
                f.write_str("unsupported color space (expected srgb, display-p3 or linear-srgb)")
            }
            Self::InvalidGamutPolicy => {
                f.write_str("unsupported gamut policy (expected clip or compress)")
            }
        }
    }
}

impl std::error::Error for ColorSpaceParseError {}

/// Resolved conversion settings: where the document colors come from, which space the output
/// targets and how out-of-gamut colors are mapped.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ColorSettings {
    /// Source declaration from the document (defaults to undeclared => sRGB).
    pub source: DocumentColorSpace,
    /// Output target color space.
    pub target: ColorSpace,
    /// Out-of-gamut handling policy.
    pub gamut: GamutPolicy,
}

impl Default for ColorSettings {
    fn default() -> Self {
        Self {
            source: DocumentColorSpace::Undeclared,
            target: ColorSpace::Srgb,
            gamut: GamutPolicy::Clip,
        }
    }
}

impl ColorSettings {
    /// Creates settings for an output target with an undeclared (sRGB) source and clip policy.
    #[inline]
    pub fn new(target: ColorSpace) -> Self {
        Self {
            target,
            ..Self::default()
        }
    }

    /// Overrides the document source declaration.
    #[inline]
    pub const fn with_source(mut self, source: DocumentColorSpace) -> Self {
        self.source = source;
        self
    }

    /// Overrides the gamut policy.
    #[inline]
    pub const fn with_gamut_policy(mut self, gamut: GamutPolicy) -> Self {
        self.gamut = gamut;
        self
    }

    /// Converts one color and returns the full five-field record.
    #[inline]
    pub fn convert(&self, color: Rgba8) -> ColorConversionRecord {
        convert_one(*self, color, &SRGB_DECODE_LUT, &SRGB_ENCODE_LUT)
    }

    /// Converts one color and returns only the resulting paint color.
    #[inline]
    pub fn convert_rgba(&self, color: Rgba8) -> Rgba8 {
        self.convert(color).result
    }

    /// Converts a batch of primitive colors, producing one record per input in order.
    ///
    /// This is the 100k-primitive hot path: no per-color allocation beyond the returned
    /// record vector and the shared lookup tables.
    pub fn convert_batch(&self, colors: &[Rgba8]) -> Vec<ColorConversionRecord> {
        let decode_lut = &*SRGB_DECODE_LUT;
        let encode_lut = &*SRGB_ENCODE_LUT;
        let mut records = Vec::with_capacity(colors.len());
        for color in colors {
            records.push(convert_one(*self, *color, decode_lut, encode_lut));
        }
        records
    }
}

/// The mandatory conversion record: 「颜色 - 源空间 - 目标空间 - 转换结果 - 是否越界」.
///
/// Every converted primitive yields exactly one record. The five contract fields are
/// `color`, `source_space`, `target_space`, `result` and `out_of_gamut`; `declared` and
/// `gamut_policy` retain the declaration and mapping context needed to audit the result.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ColorConversionRecord {
    /// 「颜色」: the original straight RGBA8 color before conversion.
    pub color: Rgba8,
    /// 「源空间」: the resolved source color space (document declaration or sRGB fallback).
    pub source_space: ColorSpace,
    /// 「目标空间」: the requested output color space.
    pub target_space: ColorSpace,
    /// 「转换结果」: the converted and gamut-mapped straight RGBA8 color.
    pub result: Rgba8,
    /// 「是否越界」: the converted linear color was outside the target gamut before mapping.
    pub out_of_gamut: bool,
    /// Whether `source_space` came from an explicit document declaration (`false` = fallback).
    pub declared: bool,
    /// Gamut policy applied when [`Self::out_of_gamut`] is `true`.
    pub gamut_policy: GamutPolicy,
}

impl ColorConversionRecord {
    /// Returns a compact JSON object for this record (all fields are scalar/array).
    pub fn to_json(&self) -> String {
        format!(
            "{{\"color\":[{},{},{},{}],\"source_space\":\"{}\",\"target_space\":\"{}\",\
             \"result\":[{},{},{},{}],\"out_of_gamut\":{},\"declared\":{},\"gamut_policy\":\"{}\"}}",
            self.color.r,
            self.color.g,
            self.color.b,
            self.color.a,
            self.source_space.name(),
            self.target_space.name(),
            self.result.r,
            self.result.g,
            self.result.b,
            self.result.a,
            self.out_of_gamut,
            self.declared,
            self.gamut_policy.name(),
        )
    }
}

/// An ordered collection of conversion records with aggregate counters.
#[derive(Clone, Default, Debug)]
pub struct ColorConversionLog {
    /// One record per converted primitive, in conversion order.
    pub records: Vec<ColorConversionRecord>,
}

impl ColorConversionLog {
    /// Creates an empty log.
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends a record.
    #[inline]
    pub fn push(&mut self, record: ColorConversionRecord) {
        self.records.push(record);
    }

    /// Number of recorded conversions.
    #[inline]
    pub fn len(&self) -> usize {
        self.records.len()
    }

    /// Returns `true` when no records were collected.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// Number of records flagged as out of gamut.
    pub fn out_of_gamut_count(&self) -> usize {
        self.records.iter().filter(|r| r.out_of_gamut).count()
    }

    /// Number of records whose source space was an explicit document declaration.
    pub fn declared_count(&self) -> usize {
        self.records.iter().filter(|r| r.declared).count()
    }
}

/// Shared conversion state threaded through a render pass.
///
/// The renderer is single-threaded, so records are collected behind a [`RefCell`]; the
/// render context shares one `Rc<ColorManager>` handle across groups, layers and patterns
/// so every primitive contributes to the same report.
pub struct ColorManager {
    settings: ColorSettings,
    records: RefCell<Vec<ColorConversionRecord>>,
}

impl ColorManager {
    /// Creates a manager for the given settings with an empty record log.
    #[inline]
    pub fn new(settings: ColorSettings) -> Self {
        Self {
            settings,
            records: RefCell::new(Vec::new()),
        }
    }

    /// Returns the active settings.
    #[inline]
    pub fn settings(&self) -> ColorSettings {
        self.settings
    }

    /// Converts one paint color, appends its record and returns the color to hand to
    /// `tiny-skia` (straight RGBA8, matching `Paint::set_color_rgba8` semantics).
    #[inline]
    pub fn convert_paint(&self, color: Rgba8) -> Rgba8 {
        let record = self.settings.convert(color);
        let result = record.result;
        self.records.borrow_mut().push(record);
        result
    }

    /// Clones the collected records.
    pub fn records(&self) -> Vec<ColorConversionRecord> {
        self.records.borrow().clone()
    }

    /// Takes the collected records, leaving the manager empty.
    pub fn take_records(&self) -> Vec<ColorConversionRecord> {
        std::mem::take(&mut self.records.borrow_mut())
    }

    /// Number of out-of-gamut conversions recorded so far.
    pub fn out_of_gamut_count(&self) -> usize {
        self.records
            .borrow()
            .iter()
            .filter(|r| r.out_of_gamut)
            .count()
    }
}

/// Result of a color-managed render pass.
#[derive(Clone, Debug)]
pub struct ColorRenderReport {
    /// One record per converted paint/stop color.
    pub records: Vec<ColorConversionRecord>,
    /// Number of records flagged out of gamut.
    pub out_of_gamut: usize,
}

impl ColorRenderReport {
    /// Builds a report from a manager after rendering.
    pub(crate) fn from_manager(manager: &ColorManager) -> Self {
        let records = manager.take_records();
        let out_of_gamut = records.iter().filter(|r| r.out_of_gamut).count();
        Self {
            records,
            out_of_gamut,
        }
    }
}

/// Parses the document-level color-space declaration from SVG source.
///
/// The declaration is read from the root `<svg>` element's `color-space` attribute (the
/// `data-color-space` alias is also accepted). Supported values are the [`ColorSpace`] names.
/// A document without the attribute is [`DocumentColorSpace::Undeclared`]; malformed XML or
/// an unknown space returns an error instead of silently guessing.
pub fn declaration_from_svg(svg: &str) -> Result<DocumentColorSpace, ColorSpaceParseError> {
    let options = roxmltree::ParsingOptions {
        allow_dtd: true,
        ..Default::default()
    };
    let document = roxmltree::Document::parse_with_options(svg, options)
        .map_err(|_| ColorSpaceParseError::InvalidXml)?;
    let root = document.root_element();
    for attribute in ["color-space", "data-color-space"] {
        if let Some(value) = root.attribute(attribute) {
            let space =
                ColorSpace::parse_name(value).ok_or(ColorSpaceParseError::InvalidColorSpace)?;
            return Ok(DocumentColorSpace::Declared(space));
        }
    }
    Ok(DocumentColorSpace::Undeclared)
}

/// Serializes settings and records as a standalone JSON declaration report.
pub fn report_to_json(settings: ColorSettings, records: &[ColorConversionRecord]) -> String {
    let (source_space, declared) = settings.source.resolve();
    let out_of_gamut = records.iter().filter(|r| r.out_of_gamut).count();
    let mut json = String::with_capacity(records.len() * 96 + 256);
    json.push_str("{\n  \"source_declaration\": \"");
    json.push_str(if declared { "declared" } else { "undeclared" });
    json.push_str("\",\n  \"source_space\": \"");
    json.push_str(source_space.name());
    json.push_str("\",\n  \"target_space\": \"");
    json.push_str(settings.target.name());
    json.push_str("\",\n  \"gamut_policy\": \"");
    json.push_str(settings.gamut.name());
    json.push_str("\",\n  \"total\": ");
    json.push_str(&records.len().to_string());
    json.push_str(",\n  \"out_of_gamut\": ");
    json.push_str(&out_of_gamut.to_string());
    json.push_str(",\n  \"records\": [");
    for (index, record) in records.iter().enumerate() {
        if index > 0 {
            json.push(',');
        }
        json.push_str("\n    ");
        json.push_str(&record.to_json());
    }
    if !records.is_empty() {
        json.push_str("\n  ");
    }
    json.push_str("]\n}\n");
    json
}

// ---------------------------------------------------------------------------
// Color science internals
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum PrimarySet {
    Srgb,
    P3,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Transfer {
    SrgbCurve,
    Linear,
}

/// sRGB/Rec.709 linear -> Display P3 linear (D65, identical blue primary).
///
/// Derived from the standard primaries and white point; the constants match the matrices
/// used by Servo/Firefox and the published linear-sRGB-to-linear-P3 transform.
#[allow(clippy::excessive_precision)]
const SRGB_TO_P3: [[f32; 3]; 3] = [
    [0.82246197, 0.17753803, 0.0],
    [0.03319420, 0.96680580, 0.0],
    [0.01708263, 0.07239744, 0.91051993],
];

/// Display P3 linear -> sRGB/Rec.709 linear (inverse of [`SRGB_TO_P3`]).
#[allow(clippy::excessive_precision)]
const P3_TO_SRGB: [[f32; 3]; 3] = [
    [1.22494018, -0.22494018, 0.0],
    [-0.04205695, 1.04205695, 0.0],
    [-0.01963755, -0.07863604, 1.09827360],
];

/// Tolerance for gamut boundary checks, large enough to absorb f32 matrix rounding.
const GAMUT_EPSILON: f32 = 1e-5;

/// Exact sRGB encoded byte (`0..=255`) -> linear light lookup table.
static SRGB_DECODE_LUT: LazyLock<[f32; 256]> = LazyLock::new(|| {
    let mut table = [0.0_f32; 256];
    let mut index = 0;
    while index < 256 {
        let encoded = index as f32 / 255.0;
        table[index] = srgb_decode(encoded);
        index += 1;
    }
    table
});

/// Linear light (`0..=1`, quantized to 1/65535) -> rounded sRGB encoded byte lookup table.
static SRGB_ENCODE_LUT: LazyLock<[u8; 1 << 16]> = LazyLock::new(|| {
    let mut table = [0_u8; 1 << 16];
    let mut index = 0;
    while index < table.len() {
        let linear = index as f32 / (table.len() - 1) as f32;
        let encoded = srgb_encode(linear);
        table[index] = (encoded * 255.0).round().clamp(0.0, 255.0) as u8;
        index += 1;
    }
    table
});

/// sRGB EOTF: encoded `0..=1` to linear light.
#[inline]
fn srgb_decode(value: f32) -> f32 {
    if value <= 0.04045 {
        value / 12.92
    } else {
        ((value + 0.055) / 1.055).powf(2.4)
    }
}

/// sRGB OETF: linear light `0..=1` to encoded `0..=1`.
#[inline]
fn srgb_encode(value: f32) -> f32 {
    if value <= 0.0031308 {
        12.92 * value
    } else {
        1.055 * value.powf(1.0 / 2.4) - 0.055
    }
}

#[inline]
fn decode_components(color: Rgba8, space: ColorSpace, decode_lut: &[f32; 256]) -> [f32; 3] {
    match space.transfer() {
        Transfer::SrgbCurve => [
            decode_lut[color.r as usize],
            decode_lut[color.g as usize],
            decode_lut[color.b as usize],
        ],
        Transfer::Linear => [
            color.r as f32 / 255.0,
            color.g as f32 / 255.0,
            color.b as f32 / 255.0,
        ],
    }
}

#[inline]
fn encode_components(
    linear: [f32; 3],
    space: ColorSpace,
    encode_lut: &[u8; 1 << 16],
    alpha: u8,
) -> Rgba8 {
    let byte = |value: f32| -> u8 {
        match space.transfer() {
            Transfer::SrgbCurve => {
                let clamped = value.clamp(0.0, 1.0);
                let index = (clamped * (encode_lut.len() - 1) as f32) as usize;
                encode_lut[index.min(encode_lut.len() - 1)]
            }
            Transfer::Linear => (value.clamp(0.0, 1.0) * 255.0).round() as u8,
        }
    };
    Rgba8::new(byte(linear[0]), byte(linear[1]), byte(linear[2]), alpha)
}

/// Applies the primary-set matrix between two linear-light spaces.
#[inline]
fn convert_primaries(linear: [f32; 3], source: ColorSpace, target: ColorSpace) -> [f32; 3] {
    match (source.primary_set(), target.primary_set()) {
        (PrimarySet::Srgb, PrimarySet::P3) => matrix_apply(&SRGB_TO_P3, linear),
        (PrimarySet::P3, PrimarySet::Srgb) => matrix_apply(&P3_TO_SRGB, linear),
        (PrimarySet::Srgb, PrimarySet::Srgb) | (PrimarySet::P3, PrimarySet::P3) => linear,
    }
}

#[inline]
fn matrix_apply(matrix: &[[f32; 3]; 3], c: [f32; 3]) -> [f32; 3] {
    [
        matrix[0][0] * c[0] + matrix[0][1] * c[1] + matrix[0][2] * c[2],
        matrix[1][0] * c[0] + matrix[1][1] * c[1] + matrix[1][2] * c[2],
        matrix[2][0] * c[0] + matrix[2][1] * c[1] + matrix[2][2] * c[2],
    ]
}

/// Detects gamut membership in linear target space with a small rounding tolerance.
#[inline]
fn is_out_of_gamut(linear: [f32; 3]) -> bool {
    linear
        .iter()
        .any(|component| *component < -GAMUT_EPSILON || *component > 1.0 + GAMUT_EPSILON)
}

/// Maps an out-of-gamut linear color back into `0..=1` according to the policy.
#[inline]
fn apply_gamut_policy(
    linear: [f32; 3],
    policy: GamutPolicy,
    out_of_gamut: bool,
    target: ColorSpace,
) -> [f32; 3] {
    if !out_of_gamut {
        return linear;
    }
    match policy {
        GamutPolicy::Clip => [
            linear[0].clamp(0.0, 1.0),
            linear[1].clamp(0.0, 1.0),
            linear[2].clamp(0.0, 1.0),
        ],
        GamutPolicy::Compress => compress_toward_neutral(linear, target.luma_coefficients()),
    }
}

/// Scales chroma around the luminance neutral axis until all channels fit `0..=1`.
fn compress_toward_neutral(c: [f32; 3], coefficients: [f32; 3]) -> [f32; 3] {
    let luminance = coefficients[0] * c[0] + coefficients[1] * c[1] + coefficients[2] * c[2];
    let mut factor = 1.0_f32;
    for component in c {
        let offset = component - luminance;
        if offset < 0.0 {
            // New value `luminance + factor * offset` must stay >= 0.
            if luminance > 1e-6 {
                factor = factor.min(luminance / (-offset));
            } else {
                factor = 0.0;
            }
        } else if offset > 0.0 {
            // New value must stay <= 1.
            if luminance < 1.0 - 1e-6 {
                factor = factor.min((1.0 - luminance) / offset);
            } else {
                factor = 0.0;
            }
        }
    }
    let factor = factor.clamp(0.0, 1.0);
    [
        luminance + factor * (c[0] - luminance),
        luminance + factor * (c[1] - luminance),
        luminance + factor * (c[2] - luminance),
    ]
}

#[inline(always)]
fn convert_one(
    settings: ColorSettings,
    color: Rgba8,
    decode_lut: &[f32; 256],
    encode_lut: &[u8; 1 << 16],
) -> ColorConversionRecord {
    let (source_space, declared) = settings.source.resolve();
    let target_space = settings.target;

    // Same encoded space: no transfer or primary conversion is needed, and an 8-bit color
    // is by definition inside its own gamut. This keeps the default sRGB path byte-identical.
    if source_space == target_space {
        return ColorConversionRecord {
            color,
            source_space,
            target_space,
            result: color,
            out_of_gamut: false,
            declared,
            gamut_policy: settings.gamut,
        };
    }

    let source_linear = decode_components(color, source_space, decode_lut);
    let target_linear = convert_primaries(source_linear, source_space, target_space);
    let out_of_gamut = is_out_of_gamut(target_linear);
    let mapped = apply_gamut_policy(target_linear, settings.gamut, out_of_gamut, target_space);
    let result = encode_components(mapped, target_space, encode_lut, color.a);

    ColorConversionRecord {
        color,
        source_space,
        target_space,
        result,
        out_of_gamut,
        declared,
        gamut_policy: settings.gamut,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn premultiplied_matches_tiny_skia_roundtrip() {
        let straight = Rgba8::new(10, 20, 30, 40);
        let premultiplied = straight.premultiplied();
        assert_eq!(premultiplied, PremultipliedRgba8::new(2, 3, 5, 40));
        assert_eq!(premultiplied.to_straight(), Rgba8::new(13, 19, 32, 40));

        let half_red = Rgba8::new(255, 0, 0, 128);
        assert_eq!(
            half_red.premultiplied(),
            PremultipliedRgba8::new(128, 0, 0, 128)
        );
        assert_eq!(half_red.premultiplied().to_straight(), half_red);

        assert_eq!(
            Rgba8::new(10, 20, 30, 0).premultiplied(),
            PremultipliedRgba8::new(0, 0, 0, 0)
        );
        assert_eq!(
            PremultipliedRgba8::new(0, 0, 0, 0).to_straight(),
            Rgba8::new(0, 0, 0, 0)
        );
    }

    #[test]
    fn gray_is_neutral_across_spaces() {
        let settings = ColorSettings::new(ColorSpace::DisplayP3);
        for gray in [0_u8, 1, 17, 64, 128, 200, 255] {
            let color = Rgba8::rgb(gray, gray, gray);
            let record = settings.convert(color);
            assert!(!record.out_of_gamut, "gray {gray} flagged out of gamut");
            assert!(
                record.result.is_gray(),
                "gray {gray} became {:?}",
                record.result
            );
            assert_eq!(record.result.r, gray, "gray {gray} r");
            assert_eq!(record.result.g, gray, "gray {gray} g");
            assert_eq!(record.result.b, gray, "gray {gray} b");
        }

        let back = ColorSettings::new(ColorSpace::Srgb)
            .with_source(DocumentColorSpace::Declared(ColorSpace::DisplayP3));
        for gray in [1, 17, 128, 255] {
            let record = back.convert(Rgba8::rgb(gray, gray, gray));
            assert_eq!(record.result, Rgba8::rgb(gray, gray, gray));
        }
    }

    #[test]
    fn declaration_parsing() {
        assert_eq!(
            declaration_from_svg(r#"<svg xmlns="http://www.w3.org/2000/svg"/>"#).unwrap(),
            DocumentColorSpace::Undeclared,
        );
        assert_eq!(
            declaration_from_svg(
                r#"<svg color-space="display-p3" xmlns="http://www.w3.org/2000/svg"/>"#
            )
            .unwrap(),
            DocumentColorSpace::Declared(ColorSpace::DisplayP3),
        );
        assert_eq!(
            declaration_from_svg(
                r#"<svg data-color-space="P3" xmlns="http://www.w3.org/2000/svg"/>"#
            )
            .unwrap(),
            DocumentColorSpace::Declared(ColorSpace::DisplayP3),
        );
        assert!(declaration_from_svg(r#"<svg color-space="adobe-rgb"/>"#).is_err());
        assert!(declaration_from_svg("<svg><").is_err());
    }

    #[test]
    fn srgb_red_to_p3_is_in_gamut_and_changes_codes() {
        let record = ColorSettings::new(ColorSpace::DisplayP3).convert(Rgba8::rgb(255, 0, 0));
        assert!(!record.declared);
        assert_eq!(record.source_space, ColorSpace::Srgb);
        assert_eq!(record.target_space, ColorSpace::DisplayP3);
        assert!(!record.out_of_gamut);
        // Reference values from the published matrix + sRGB transfer (±1 quantization).
        assert!((record.result.r as i32 - 234).abs() <= 1);
        assert!((record.result.g as i32 - 51).abs() <= 1);
        assert!((record.result.b as i32 - 35).abs() <= 1);
        assert_eq!(record.result.a, 255);
    }

    #[test]
    fn p3_primary_to_srgb_is_out_of_gamut_and_clips() {
        let settings = ColorSettings::new(ColorSpace::Srgb)
            .with_source(DocumentColorSpace::Declared(ColorSpace::DisplayP3));
        let record = settings.convert(Rgba8::rgb(255, 0, 0));
        assert!(record.declared);
        assert!(record.out_of_gamut);
        assert_eq!(record.result, Rgba8::rgb(255, 0, 0));

        let green = settings.convert(Rgba8::rgb(0, 255, 0));
        assert!(green.out_of_gamut);
        assert_eq!(green.result, Rgba8::rgb(0, 255, 0));
    }

    #[test]
    fn compress_policy_keeps_out_of_gamut_flag_but_softens_result() {
        let settings = ColorSettings::new(ColorSpace::Srgb)
            .with_source(DocumentColorSpace::Declared(ColorSpace::DisplayP3))
            .with_gamut_policy(GamutPolicy::Compress);
        let clipped = ColorSettings::new(ColorSpace::Srgb)
            .with_source(DocumentColorSpace::Declared(ColorSpace::DisplayP3))
            .convert(Rgba8::rgb(255, 0, 0));
        let compressed = settings.convert(Rgba8::rgb(255, 0, 0));
        assert!(compressed.out_of_gamut);
        assert_eq!(compressed.gamut_policy, GamutPolicy::Compress);
        assert_eq!(clipped.result, Rgba8::rgb(255, 0, 0));
        assert_ne!(compressed.result, clipped.result);
        assert!(compressed.result.g > 0 && compressed.result.b > 0);
    }

    #[test]
    fn alpha_is_preserved_through_conversion() {
        let color = Rgba8::new(255, 0, 0, 128);
        let record = ColorSettings::new(ColorSpace::DisplayP3).convert(color);
        assert_eq!(record.color.a, 128);
        assert_eq!(record.result.a, 128);
    }

    #[test]
    fn batch_records_match_single_conversions() {
        let settings = ColorSettings::new(ColorSpace::Srgb)
            .with_source(DocumentColorSpace::Declared(ColorSpace::DisplayP3));
        let colors: Vec<Rgba8> = (0..1000)
            .map(|i| Rgba8::new((i * 7) as u8, (i * 13) as u8, (i * 29) as u8, (i * 3) as u8))
            .collect();
        let batch = settings.convert_batch(&colors);
        assert_eq!(batch.len(), colors.len());
        for (color, record) in colors.iter().zip(batch.iter()) {
            assert_eq!(*record, settings.convert(*color));
        }
    }

    #[test]
    fn linear_srgb_transfer_is_applied() {
        // sRGB encoded 128 decodes to linear light ~0.2159, which quantizes to ~55/255
        // when the target is linear-light 8-bit.
        let to_linear = ColorSettings::new(ColorSpace::LinearSrgb);
        let record = to_linear.convert(Rgba8::rgb(128, 128, 128));
        assert_eq!(record.target_space, ColorSpace::LinearSrgb);
        assert!(!record.out_of_gamut);
        assert_eq!(record.result, Rgba8::rgb(55, 55, 55));

        // Linear 55/255 encoded back through the sRGB curve returns 128.
        let to_srgb = ColorSettings::new(ColorSpace::Srgb)
            .with_source(DocumentColorSpace::Declared(ColorSpace::LinearSrgb));
        let back = to_srgb.convert(Rgba8::rgb(55, 55, 55));
        assert_eq!(back.result, Rgba8::rgb(128, 128, 128));
    }
}
