//! Colour conversion into a destination CMYK profile, and the
//! `DefaultCMYK`/`DefaultRGB` resource scopes.
//!
//! Ported from DesignCraft's `crates/pdf/src/color_out.rs` and
//! `default_cmyk.rs` (MIT OR Apache-2.0; see `NOTICE`) onto this crate's COS
//! document model, with `eikopixel-cms` supplying the profiles and colour
//! transforms:
//!
//! * [`ColorConversionOptions`] — the Output colour settings: no
//!   conversion, Convert to Destination, or Convert to Destination
//!   (preserve numbers), a destination CMYK profile, the working CMYK
//!   profile, the solid-colour and image rendering intents and black point
//!   compensation (BPC).
//! * [`CmykConverter`] — the transforms: display sRGB → destination
//!   (solid and image intent), working CMYK → destination when converting
//!   into another CMYK profile, a placed image's own CMYK profile →
//!   destination, and the colour helpers the document conversion lane uses.
//! * [`apply_default_cmyk`] / [`apply_default_rgb`] — the
//!   `/DefaultCMYK` / `/DefaultRGB` resource entry in every resource
//!   scope (Pages, page dictionaries, Form XObjects, soft-mask forms,
//!   tiling patterns and Type 3 fonts) that does not already define one.
//! * [`convert_document_colors`] — rewrite the content-stream colour
//!   operators (`rg`/`RG`, `g`/`G`, `k`/`K`, `cs`/`CS`, `sc`/`scn` and
//!   `SC`/`SCN` in DeviceRGB, DeviceCMYK, ICCBased, CalRGB, CalGray, Lab,
//!   Indexed and the device defaults), the resource colour spaces, image
//!   XObjects (RGB, Gray, ICC, Indexed and inline images), shadings and
//!   soft-mask forms into the destination CMYK.
//! * [`convert_document_to_destination`] — the above plus the
//!   `GTS_PDFX` OutputIntent over the destination profile.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use eikogram::LossReport;
use eikopixel_cms::{
    builtin::Builtin, ColorSpace as IccColorSpace, Curve, Intent, Profile, Transform,
    TransformOptions,
};

use crate::content::{parse_content, ContentItem, InlineImage};
use crate::error::{Error, Result};
use crate::filters;
use crate::model::{encode_name, Document, Object, Value};

use super::pdfx::OutputIntent;
use super::{next_oid, put};

/// The destination name meaning "the working CMYK profile" (DesignCraft's
/// `DOCUMENT_CMYK`).
pub const DOCUMENT_CMYK: &str = "Document CMYK";

/// Maximum nesting depth when walking resource scopes, forms, patterns,
/// soft masks and Type 3 fonts (DesignCraft's `MAX_DEPTH`).
pub(crate) const MAX_DEPTH: usize = 32;

/// Output colour conversion (DesignCraft's `ColorConversion`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ColorConversion {
    /// No conversion: colours keep their spaces and numbers.
    #[default]
    None,
    /// Convert to destination: RGB and calibrated colour becomes the
    /// destination CMYK, and working-space CMYK is converted into a
    /// different destination CMYK profile (compared by its ICC bytes).
    Destination,
    /// Convert to destination, preserving numbers: RGB and calibrated
    /// colour becomes the destination CMYK; CMYK colours keep their
    /// numbers.
    PreserveNumbers,
}

/// Colour conversion settings (the Output colour settings).
#[derive(Clone, Debug, PartialEq)]
pub struct ColorConversionOptions {
    /// The conversion mode.
    pub conversion: ColorConversion,
    /// Destination CMYK profile name or id: empty or [`DOCUMENT_CMYK`]
    /// means the working CMYK profile; otherwise a built-in profile's id,
    /// description, or a name a built-in stands in for (for example
    /// `fogra39`, `coated-cmyk`, `ISO Coated v2 (ECI)`).
    pub destination: String,
    /// Explicit destination ICC profile bytes. Takes precedence over
    /// [`Self::destination`] when set.
    pub destination_profile: Option<Vec<u8>>,
    /// Working CMYK profile name or id (default `coated-fogra39`).
    pub working_cmyk: String,
    /// Explicit working CMYK ICC profile bytes. Takes precedence over
    /// [`Self::working_cmyk`] when set.
    pub working_cmyk_profile: Option<Vec<u8>>,
    /// Rendering intent for solid colours.
    pub intent: Intent,
    /// Rendering intent for raster images; `None` uses [`Self::intent`].
    pub image_intent: Option<Intent>,
    /// Black point compensation.
    pub bpc: bool,
}

impl Default for ColorConversionOptions {
    fn default() -> Self {
        Self {
            conversion: ColorConversion::None,
            destination: String::new(),
            destination_profile: None,
            working_cmyk: Builtin::CoatedFogra39.id().to_string(),
            working_cmyk_profile: None,
            intent: Intent::RelativeColorimetric,
            image_intent: None,
            bpc: true,
        }
    }
}

impl ColorConversionOptions {
    /// The image rendering intent: [`Self::image_intent`], else
    /// [`Self::intent`].
    pub fn image_intent(&self) -> Intent {
        self.image_intent.unwrap_or(self.intent)
    }
}

/// A device colour the converter converts (the subset of DesignCraft's
/// `Color` the conversion lane reads).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DeviceColor {
    /// Device RGB, components 0..=1.
    Rgb([f32; 3]),
    /// Device CMYK, components 0..=1.
    Cmyk([f32; 4]),
    /// Device gray, 0 (black) ..= 1 (white).
    Gray(f32),
}

impl DeviceColor {
    pub fn rgb(r: f32, g: f32, b: f32) -> Self {
        Self::Rgb([r, g, b])
    }

    pub fn cmyk(c: f32, m: f32, y: f32, k: f32) -> Self {
        Self::Cmyk([c, m, y, k])
    }
}

/// Resolve a built-in CMYK profile by id, description, or a profile name a
/// built-in stands in for.
pub fn builtin_cmyk_profile(name: &str) -> Option<Builtin> {
    let trimmed = name.trim();
    let builtin = Builtin::from_id(trimmed)
        .or_else(|| Builtin::from_profile_name(trimmed))
        .or_else(|| Builtin::stand_in_for(trimmed))?;
    (builtin.profile().color_space == IccColorSpace::Cmyk).then_some(builtin)
}

fn invalid(field: &str, message: impl Into<String>) -> Error {
    Error::Validation {
        field_name: Some(field.to_string()),
        predicate_name: None,
        message: message.into(),
    }
}

/// Parse and validate an explicit CMYK ICC profile.
fn parse_cmyk_profile(bytes: &[u8], what: &str) -> Result<Arc<Profile>> {
    let profile = Profile::parse(bytes)
        .map_err(|error| invalid("ColorConversion", format!("{what} can't be used: {error}")))?;
    if profile.color_space != IccColorSpace::Cmyk || profile.channels() != 4 {
        return Err(invalid(
            "ColorConversion",
            format!("{what} is not a CMYK ICC profile"),
        ));
    }
    Ok(Arc::new(profile))
}

/// The working CMYK profile of `options`.
pub fn working_cmyk_profile(options: &ColorConversionOptions) -> Result<Arc<Profile>> {
    if let Some(bytes) = &options.working_cmyk_profile {
        return parse_cmyk_profile(bytes, "the working CMYK profile");
    }
    let name = options.working_cmyk.trim();
    if name.is_empty() || name == DOCUMENT_CMYK {
        return Ok(Arc::new(Builtin::CoatedFogra39.profile().clone()));
    }
    match builtin_cmyk_profile(name) {
        Some(builtin) => Ok(Arc::new(builtin.profile().clone())),
        None => Err(invalid(
            "ColorConversion",
            format!("the working CMYK profile `{name}` can't be used: unknown colour profile"),
        )),
    }
}

/// The destination CMYK profile of `options` and the printing condition it
/// names: `FOGRA39` for the built-in Coated FOGRA39, else `Custom`.
pub fn destination_cmyk_profile(
    options: &ColorConversionOptions,
) -> Result<(Arc<Profile>, String)> {
    if let Some(bytes) = &options.destination_profile {
        let profile = parse_cmyk_profile(bytes, "the destination CMYK profile")?;
        return Ok((profile, "Custom".to_string()));
    }
    let name = options.destination.trim();
    if name.is_empty() || name == DOCUMENT_CMYK {
        let working = working_cmyk_profile(options)?;
        // The working profile may itself be the built-in Coated FOGRA39.
        let condition = if working.same_bytes(Builtin::CoatedFogra39.profile()) {
            "FOGRA39".to_string()
        } else {
            "Custom".to_string()
        };
        return Ok((working, condition));
    }
    match builtin_cmyk_profile(name) {
        Some(builtin) => {
            let condition = if builtin == Builtin::CoatedFogra39 {
                "FOGRA39".to_string()
            } else {
                "Custom".to_string()
            };
            Ok((Arc::new(builtin.profile().clone()), condition))
        }
        None => Err(invalid(
            "ColorConversion",
            format!("the destination `{name}` can't be used: unknown colour profile"),
        )),
    }
}

/// Converts an export's colours into the destination CMYK space: display
/// sRGB → destination for solid colours, working CMYK → destination when
/// converting to a different CMYK profile, and the image intent variants
/// for rasters (DesignCraft's `CmykConverter`).
#[derive(Clone)]
pub struct CmykConverter {
    /// Display sRGB → destination CMYK, for solid colours.
    rgb: Arc<Transform>,
    /// sRGB → destination CMYK with the image intent, for rasters.
    image_rgb: Arc<Transform>,
    /// Working CMYK → destination CMYK, for solid colours; `None` when
    /// CMYK keeps its numbers (Preserve Numbers, or the destination is the
    /// working profile, compared by its ICC bytes).
    cmyk: Option<Arc<Transform>>,
    /// Working CMYK → destination with the image intent.
    image_cmyk: Option<Arc<Transform>>,
    /// Whether CMYK colours convert (Convert to Destination).
    to_destination: bool,
    /// The working CMYK profile.
    working_profile: Arc<Profile>,
    /// The destination CMYK profile.
    dest_profile: Arc<Profile>,
    /// The destination profile's ICC bytes.
    dest_icc: Vec<u8>,
    /// Solid-colour transform options.
    opts: TransformOptions,
    /// Image transform options.
    image_opts: TransformOptions,
}

impl std::fmt::Debug for CmykConverter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CmykConverter")
            .field("to_destination", &self.to_destination)
            .field("working", &self.working_profile.description)
            .field("destination", &self.dest_profile.description)
            .finish()
    }
}

fn build_transform(
    src: &Profile,
    dst: &Profile,
    opts: TransformOptions,
    name: &str,
) -> Result<Arc<Transform>> {
    eikopixel_cms::cached(src, dst, opts).map_err(|error| {
        invalid(
            "ColorConversion",
            format!("no conversion into `{name}`: {error}"),
        )
    })
}

impl CmykConverter {
    /// The converter for `options`, `None` when no conversion is asked
    /// for. Solid colours convert with the colour settings' rendering
    /// intent, rasters with their image intent; both with the settings'
    /// black point compensation. An unknown destination is an error, not a
    /// silent fallback: the PDF would carry other inks than asked for.
    pub fn with_source(options: &ColorConversionOptions) -> Result<Option<CmykConverter>> {
        if options.conversion == ColorConversion::None {
            return Ok(None);
        }
        let working_profile = working_cmyk_profile(options)?;
        let dest_profile = if let Some(bytes) = &options.destination_profile {
            parse_cmyk_profile(bytes, "the destination CMYK profile")?
        } else {
            let name = match options.destination.trim() {
                "" | DOCUMENT_CMYK => options.working_cmyk.trim().to_string(),
                other => other.to_string(),
            };
            match builtin_cmyk_profile(&name) {
                Some(builtin) => Arc::new(builtin.profile().clone()),
                None => {
                    let trimmed = options.destination.trim();
                    if trimmed.is_empty() || trimmed == DOCUMENT_CMYK {
                        // The working profile name was checked above.
                        working_profile.clone()
                    } else {
                        return Err(invalid(
                            "ColorConversion",
                            format!(
                                "the destination `{trimmed}` can't be used: unknown colour profile"
                            ),
                        ));
                    }
                }
            }
        };
        let opts = TransformOptions {
            intent: options.intent,
            bpc: options.bpc,
            precise_float: false,
        };
        let image_opts = TransformOptions {
            intent: options.image_intent(),
            ..opts
        };
        let name = options.destination.trim();
        let name = if name.is_empty() {
            dest_profile.description.clone()
        } else {
            name.to_string()
        };
        let rgb = build_transform(eikopixel_cms::builtin::srgb(), &dest_profile, opts, &name)?;
        let image_rgb = build_transform(
            eikopixel_cms::builtin::srgb(),
            &dest_profile,
            image_opts,
            &name,
        )?;
        // By the profile itself, not its name: a name the built-in profile
        // stands in for is that profile, and converting it into itself
        // would still move K-only values.
        let (cmyk, image_cmyk) = match options.conversion {
            ColorConversion::Destination => {
                if working_profile.same_bytes(&dest_profile) {
                    (None, None)
                } else {
                    (
                        Some(build_transform(
                            &working_profile,
                            &dest_profile,
                            opts,
                            &name,
                        )?),
                        Some(build_transform(
                            &working_profile,
                            &dest_profile,
                            image_opts,
                            &name,
                        )?),
                    )
                }
            }
            _ => (None, None),
        };
        let to_destination = options.conversion == ColorConversion::Destination;
        let dest_icc = dest_profile.to_bytes().as_ref().clone();
        Ok(Some(CmykConverter {
            rgb,
            image_rgb,
            cmyk,
            image_cmyk,
            to_destination,
            working_profile,
            dest_profile,
            dest_icc,
            opts,
            image_opts,
        }))
    }

    /// The destination CMYK profile.
    pub fn destination_profile(&self) -> &Profile {
        &self.dest_profile
    }

    /// The destination profile's ICC bytes.
    pub fn destination_icc(&self) -> &[u8] {
        &self.dest_icc
    }

    /// The working CMYK profile.
    pub fn working_profile(&self) -> &Profile {
        &self.working_profile
    }

    /// Whether CMYK colours convert (Convert to Destination).
    pub fn converts_cmyk(&self) -> bool {
        self.to_destination
    }

    /// A vector colour as the destination prints it: RGB through the
    /// profiles; CMYK converted or kept; grey keeps its value.
    pub fn color(&self, color: DeviceColor) -> DeviceColor {
        match color {
            DeviceColor::Rgb(rgb) => match self.convert_rgb(rgb) {
                Some(cmyk) => DeviceColor::Cmyk(cmyk),
                None => color,
            },
            DeviceColor::Cmyk(cmyk) => match self.convert_cmyk(cmyk) {
                Some(converted) => DeviceColor::Cmyk(converted),
                None => color,
            },
            DeviceColor::Gray(_) => color,
        }
    }

    /// One sRGB colour into destination CMYK (solid intent); `None` when
    /// the transform refuses the slice.
    pub fn convert_rgb(&self, rgb: [f32; 3]) -> Option<[f32; 4]> {
        convert_one(&self.rgb, &rgb)
    }

    /// One sRGB colour into destination CMYK with an explicit intent
    /// (`None`: the image intent).
    pub fn convert_rgb_with_intent(
        &self,
        rgb: [f32; 3],
        intent: Option<Intent>,
    ) -> Option<[f32; 4]> {
        let intent = intent.unwrap_or(self.image_opts.intent);
        let transform = self.rgb_transform_for(None, Some(intent))?;
        convert_one(&transform, &rgb)
    }

    /// One working-space CMYK colour into destination CMYK; `None` when
    /// CMYK keeps its numbers (Preserve Numbers or the same profile).
    pub fn convert_cmyk(&self, cmyk: [f32; 4]) -> Option<[f32; 4]> {
        convert_one(self.cmyk.as_ref()?, &cmyk.map(|v| v.clamp(0.0, 1.0)))
    }

    /// Convert an 8-bit RGB raster buffer (3 bytes per pixel) into
    /// destination CMYK (4 bytes per pixel), with the image intent.
    pub fn convert_rgb_u8(&self, rgb: &[u8], intent: Option<Intent>) -> Option<Vec<u8>> {
        if !rgb.len().is_multiple_of(3) {
            return None;
        }
        let intent = intent.unwrap_or(self.image_opts.intent);
        let transform = self.rgb_transform_for(None, Some(intent))?;
        let pixels = rgb.len() / 3;
        let mut out = vec![0u8; pixels * 4];
        transform.convert_u8(rgb, 3, &mut out, 4, false).ok()?;
        Some(out)
    }

    /// Convert an 8-bit CMYK raster buffer (4 bytes per pixel) described
    /// by `icc` (`None`: the working CMYK) into the destination, with the
    /// image intent. `None` when the inks keep their numbers or the
    /// transform refuses the buffer.
    pub fn convert_cmyk_u8(
        &self,
        cmyk: &[u8],
        icc: Option<&[u8]>,
        intent: Option<Intent>,
    ) -> Option<Vec<u8>> {
        if !cmyk.len().is_multiple_of(4) {
            return None;
        }
        let transform = self.cmyk_transform_as(icc, intent)?;
        let mut out = vec![0u8; cmyk.len()];
        transform.convert_u8(cmyk, 4, &mut out, 4, false).ok()?;
        Some(out)
    }

    /// The sRGB → destination transform for an explicit intent (`None`:
    /// the image intent).
    pub fn rgb_transform_as(&self, intent: Option<Intent>) -> Option<Arc<Transform>> {
        let intent = intent.unwrap_or(self.image_opts.intent);
        if intent == self.image_opts.intent {
            return Some(self.image_rgb.clone());
        }
        let opts = TransformOptions {
            intent,
            ..self.image_opts
        };
        eikopixel_cms::cached(eikopixel_cms::builtin::srgb(), &self.dest_profile, opts).ok()
    }

    /// The RGB source-profile transform into the destination with an
    /// explicit intent (`None`: the solid-colour intent).
    pub(crate) fn rgb_transform_for(
        &self,
        source: Option<&Arc<Profile>>,
        intent: Option<Intent>,
    ) -> Option<Arc<Transform>> {
        match (source, intent) {
            (None, None) => Some(self.rgb.clone()),
            (None, Some(intent)) if intent == self.image_opts.intent => {
                Some(self.image_rgb.clone())
            }
            (None, Some(intent)) => {
                let opts = TransformOptions {
                    intent,
                    ..self.image_opts
                };
                eikopixel_cms::cached(eikopixel_cms::builtin::srgb(), &self.dest_profile, opts).ok()
            }
            (Some(source), intent) => {
                let opts = match intent {
                    Some(intent) => TransformOptions {
                        intent,
                        ..self.image_opts
                    },
                    None => self.opts,
                };
                eikopixel_cms::cached(source, &self.dest_profile, opts).ok()
            }
        }
    }

    /// The CMYK source-profile transform into the destination with an
    /// explicit intent (`None`: the solid-colour intent). `None` when CMYK
    /// keeps its numbers.
    pub(crate) fn cmyk_transform_for(
        &self,
        source: Option<&Arc<Profile>>,
        intent: Option<Intent>,
    ) -> Option<Arc<Transform>> {
        if !self.to_destination {
            return None;
        }
        match (source, intent) {
            (None, None) => self.cmyk.clone(),
            (None, Some(intent)) if intent == self.image_opts.intent => self.image_cmyk.clone(),
            (source, intent) => {
                let source = source.unwrap_or(&self.working_profile);
                if source.same_bytes(&self.dest_profile) {
                    return None;
                }
                let opts = match intent {
                    Some(intent) => TransformOptions {
                        intent,
                        ..self.image_opts
                    },
                    None => self.opts,
                };
                eikopixel_cms::cached(source, &self.dest_profile, opts).ok()
            }
        }
    }

    /// A generic profile transform into the destination with an explicit
    /// intent (`None`: the image intent), used for Lab and other source
    /// spaces.
    pub(crate) fn profile_transform(
        &self,
        source: &Arc<Profile>,
        intent: Option<Intent>,
    ) -> Option<Arc<Transform>> {
        if source.same_bytes(&self.dest_profile) {
            return None;
        }
        let opts = match intent {
            Some(intent) => TransformOptions {
                intent,
                ..self.image_opts
            },
            None => self.opts,
        };
        eikopixel_cms::cached(source, &self.dest_profile, opts).ok()
    }

    /// The transform that takes CMYK inks described by `icc` (a raster's
    /// or colour space's own CMYK profile; `None` for working CMYK) into
    /// the destination, with the image intent. `None` when the inks keep
    /// their numbers: Preserve Numbers, or a profile that is the
    /// destination's. A profile that can't be read as CMYK or converted
    /// from counts as working CMYK. Transforms come from eikopixel-cms's
    /// shared cache, so rasters with the same profile don't rebuild its
    /// table.
    pub fn cmyk_transform(&self, icc: Option<&[u8]>) -> Option<Arc<Transform>> {
        if !self.to_destination {
            return None;
        }
        let own = own_cmyk_profile(icc);
        match own {
            Some(profile) => self.cmyk_transform_for(Some(&profile), None),
            None => self.image_cmyk.clone(),
        }
    }

    /// [`Self::cmyk_transform`] with a placed image's own rendering intent
    /// (`None`: the image intent).
    pub fn cmyk_transform_as(
        &self,
        icc: Option<&[u8]>,
        intent: Option<Intent>,
    ) -> Option<Arc<Transform>> {
        if !self.to_destination {
            return None;
        }
        let own = own_cmyk_profile(icc);
        match own {
            Some(profile) => self.cmyk_transform_for(Some(&profile), intent),
            None => match intent {
                None => self.image_cmyk.clone(),
                Some(intent) => self.cmyk_transform_for(None, Some(intent)),
            },
        }
    }

    /// One CMYK colour described by `icc` (or the working CMYK when
    /// `None`) into destination CMYK, with an explicit intent (`None`: the
    /// solid intent). `None` when the inks keep their numbers.
    pub fn convert_cmyk_from_profile(
        &self,
        icc: Option<&[u8]>,
        cmyk: [f32; 4],
        intent: Option<Intent>,
    ) -> Option<[f32; 4]> {
        let transform = self.cmyk_transform_as(icc, intent)?;
        convert_one(&transform, &cmyk.map(|value| value.clamp(0.0, 1.0)))
    }

    /// Solid-colour transform options.
    pub fn solid_options(&self) -> TransformOptions {
        self.opts
    }

    /// Image transform options.
    pub fn image_options(&self) -> TransformOptions {
        self.image_opts
    }
}

fn own_cmyk_profile(icc: Option<&[u8]>) -> Option<Arc<Profile>> {
    icc.and_then(|bytes| Profile::parse(bytes).ok())
        .filter(|profile| profile.channels() == 4 && profile.color_space == IccColorSpace::Cmyk)
        .map(Arc::new)
}

/// One colour through `transform` into CMYK; `None` when it can't
/// convert.
fn convert_one(transform: &Transform, src: &[f32]) -> Option<[f32; 4]> {
    let mut out = [0.0f32; 4];
    transform
        .convert_f32(src, src.len(), &mut out, 4, false)
        .ok()?;
    Some(out.map(|value| {
        if value.is_finite() {
            value.clamp(0.0, 1.0)
        } else {
            0.0
        }
    }))
}

// ---------------------------------------------------------------------------
// Resource scopes: Pages, pages, Form XObjects, soft-mask forms, tiling
// patterns and Type 3 fonts.
// ---------------------------------------------------------------------------

/// Where one resource dictionary lives in the document.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ScopeId {
    /// The `/Resources` value is the indirect dictionary `oid`.
    Resources(i64),
    /// The `/Resources` entry is inline in the dictionary or stream object
    /// `oid`.
    Owner(i64),
    /// An inline resources dictionary inside a cloned structure (an inline
    /// Type 3 font); only used as an inheritance key.
    Inline(u64),
}

/// The dictionary/stream entries of an indirect object.
pub(crate) fn object_entries(document: &Document, oid: i64) -> Option<Vec<(Value, Value)>> {
    match &document.object(oid, 0)?.value {
        Value::Dictionary(entries) => Some(entries.clone()),
        Value::Stream { dict, .. } => Some(dict.clone()),
        _ => None,
    }
}

/// Resolve a reference through the document; pass direct values through.
pub(crate) fn resolve<'a>(document: &'a Document, value: &'a Value) -> Option<&'a Value> {
    match value {
        Value::Reference { oid, gen } => document.object(*oid, *gen).map(|object| &object.value),
        other => Some(other),
    }
}

pub(crate) fn dict_entry<'a>(dict: &'a [(Value, Value)], key: &[u8]) -> Option<&'a Value> {
    dict.iter()
        .find(|(k, _)| matches!(k, Value::Name(name) if name == key))
        .map(|(_, value)| value)
}

pub(crate) fn integer_of(value: &Value) -> Option<i64> {
    match value {
        Value::Integer(n) => Some(*n),
        Value::Real(n) if n.fract() == 0.0 => Some(*n as i64),
        _ => None,
    }
}

fn is_reference_to_resources(document: &Document, value: &Value) -> Option<i64> {
    match value {
        Value::Reference { oid, .. } => match document.object(*oid, 0).map(|o| &o.value) {
            Some(Value::Dictionary(_)) => Some(*oid),
            _ => None,
        },
        _ => None,
    }
}

/// The resource scope owned by `owner_oid` (page, Pages node, Form
/// XObject, pattern stream, Type 3 font), when it has `/Resources`.
pub(crate) fn scope_of_owner(document: &Document, owner_oid: i64) -> Option<ScopeId> {
    let entries = object_entries(document, owner_oid)?;
    let resources = dict_entry(&entries, b"Resources")?;
    if let Some(oid) = is_reference_to_resources(document, resources) {
        return Some(ScopeId::Resources(oid));
    }
    match resolve(document, resources)? {
        Value::Dictionary(_) => Some(ScopeId::Owner(owner_oid)),
        _ => None,
    }
}

/// The resources dictionary of `scope`, as a cloned value.
pub(crate) fn read_scope(document: &Document, scope: ScopeId) -> Option<Value> {
    match scope {
        ScopeId::Resources(oid) => match document.object(oid, 0).map(|o| &o.value) {
            Some(value @ Value::Dictionary(_)) => Some(value.clone()),
            _ => None,
        },
        ScopeId::Owner(oid) => {
            let entries = object_entries(document, oid)?;
            let resources = dict_entry(&entries, b"Resources")?;
            match resolve(document, resources)? {
                value @ Value::Dictionary(_) => Some(value.clone()),
                _ => None,
            }
        }
        ScopeId::Inline(_) => None,
    }
}

/// Store `resources` back into the document for `scope`.
pub(crate) fn write_scope(document: &mut Document, scope: ScopeId, resources: Value) {
    match scope {
        ScopeId::Resources(oid) => {
            if let Some(object) = document.objects.get_mut(&oid) {
                if matches!(object.value, Value::Dictionary(_)) {
                    object.value = resources;
                }
            }
        }
        ScopeId::Owner(oid) => {
            if let Some(object) = document.objects.get_mut(&oid) {
                let entries = match &mut object.value {
                    Value::Dictionary(entries) => Some(entries),
                    Value::Stream { dict, .. } => Some(dict),
                    _ => None,
                };
                if let Some(entries) = entries {
                    put(entries, b"Resources", resources);
                }
            }
        }
        ScopeId::Inline(_) => {}
    }
}

/// One page of the page tree with its effective (possibly inherited)
/// resource scope.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PageScope {
    pub page_oid: i64,
    pub scope: Option<ScopeId>,
}

/// Walk the page tree from the catalogue, collecting every leaf page with
/// its effective resource scope, and calling `node` for every node with
/// `(oid, scope, is_page)`.
fn walk_page_tree(
    document: &Document,
    mut node: impl FnMut(i64, Option<ScopeId>, bool),
) -> Vec<PageScope> {
    #[allow(clippy::too_many_arguments)]
    fn visit(
        document: &Document,
        value: &Value,
        inherited: Option<ScopeId>,
        leaves: &mut Vec<PageScope>,
        node: &mut impl FnMut(i64, Option<ScopeId>, bool),
        seen: &mut HashSet<i64>,
        depth: usize,
    ) {
        if depth > 64 {
            return;
        }
        let Value::Reference { oid, .. } = value else {
            return;
        };
        let oid = *oid;
        if !seen.insert(oid) {
            return;
        }
        let Some(entries) = object_entries(document, oid) else {
            seen.remove(&oid);
            return;
        };
        let scope = scope_of_owner(document, oid).or(inherited);
        let kind = dict_entry(&entries, b"Type").and_then(|value| match value {
            Value::Name(name) => Some(name.as_slice()),
            _ => None,
        });
        let is_pages = kind == Some(b"Pages".as_slice())
            || (kind.is_none()
                && dict_entry(&entries, b"Kids").is_some()
                && kind != Some(b"Page".as_slice()));
        if is_pages {
            node(oid, scope, false);
            if let Some(Value::Array(items)) =
                dict_entry(&entries, b"Kids").and_then(|k| resolve(document, k))
            {
                for kid in items {
                    visit(document, kid, scope, leaves, node, seen, depth + 1);
                }
            }
        } else {
            node(oid, scope, true);
            leaves.push(PageScope {
                page_oid: oid,
                scope,
            });
        }
        seen.remove(&oid);
    }

    let mut leaves = Vec::new();
    let Some(catalog) = document.catalog() else {
        return leaves;
    };
    let Some(pages) = catalog.get(b"Pages") else {
        return leaves;
    };
    let mut seen = HashSet::new();
    visit(document, pages, None, &mut leaves, &mut node, &mut seen, 0);
    leaves
}

/// Every page of the page tree with its effective resource scope.
pub(crate) fn page_scopes(document: &Document) -> Vec<PageScope> {
    walk_page_tree(document, |_, _, _| {})
}

fn depth_limit() -> Error {
    Error::Serialize {
        message: "the document exceeds the colour-scope nesting depth limit".into(),
    }
}

struct DefaultScopeWalker {
    key: Vec<u8>,
    /// A pre-existing value (the reused output-intent profile).
    fixed: Option<Value>,
    /// Profile bytes and channel count for the shared ICC stream this
    /// walker embeds lazily, on the first scope that lacks the default.
    icc: Option<(Vec<u8>, i64)>,
    /// The embedded profile stream's object number, once inserted.
    oid: Option<i64>,
    seen_resources: HashSet<i64>,
    seen_colour_spaces: HashSet<i64>,
    seen_owners: HashSet<i64>,
}

impl DefaultScopeWalker {
    fn default_value(&mut self, document: &mut Document) -> Result<Value> {
        if let Some(fixed) = &self.fixed {
            return Ok(fixed.clone());
        }
        if let Some(oid) = self.oid {
            return Ok(Value::Array(vec![
                Value::name(b"ICCBased"),
                Value::Reference { oid, gen: 0 },
            ]));
        }
        let Some((icc, channels)) = self.icc.clone() else {
            return Err(Error::Serialize {
                message: "a DefaultCMYK/DefaultRGB profile stream needs ICC profile bytes".into(),
            });
        };
        if icc.is_empty() {
            return Err(Error::Serialize {
                message: "a DefaultCMYK/DefaultRGB profile stream needs ICC profile bytes".into(),
            });
        }
        let oid = next_oid(document);
        let stream = encode_icc_stream(&icc, channels)?;
        document.insert(Object::indirect(stream, oid, 0));
        self.oid = Some(oid);
        Ok(Value::Array(vec![
            Value::name(b"ICCBased"),
            Value::Reference { oid, gen: 0 },
        ]))
    }
    /// Ensure `key` in the scope's `/ColorSpace` dictionary, then visit the
    /// children that have scopes of their own.
    fn visit_resources_value(
        &mut self,
        document: &mut Document,
        resources: &mut Value,
        depth: usize,
    ) -> Result<()> {
        if depth >= MAX_DEPTH {
            return Err(depth_limit());
        }
        let Value::Dictionary(entries) = resources else {
            return Ok(());
        };
        let cs_index = entries
            .iter()
            .position(|(k, _)| matches!(k, Value::Name(name) if name == b"ColorSpace"));
        match cs_index {
            None => {
                let value = self.default_value(document)?;
                let cs = vec![(Value::name(self.key.clone()), value)];
                put(entries, b"ColorSpace", Value::Dictionary(cs));
            }
            Some(index) => match &mut entries[index].1 {
                Value::Dictionary(cs) => {
                    let has = cs
                        .iter()
                        .any(|(k, _)| matches!(k, Value::Name(name) if name == &self.key));
                    if !has {
                        let value = self.default_value(document)?;
                        cs.push((Value::name(self.key.clone()), value));
                    }
                }
                Value::Reference { oid, .. } => {
                    let oid = *oid;
                    if self.seen_colour_spaces.insert(oid) {
                        let needs = match document.object(oid, 0).map(|o| &o.value) {
                            Some(Value::Dictionary(cs)) => !cs
                                .iter()
                                .any(|(k, _)| matches!(k, Value::Name(name) if name == &self.key)),
                            _ => false,
                        };
                        if needs {
                            let value = self.default_value(document)?;
                            if let Some(object) = document.objects.get_mut(&oid) {
                                if let Value::Dictionary(cs) = &mut object.value {
                                    cs.push((Value::name(self.key.clone()), value));
                                }
                            }
                        }
                    }
                }
                _ => {}
            },
        }
        self.visit_children(document, resources, depth)?;
        Ok(())
    }

    fn visit_children(
        &mut self,
        document: &mut Document,
        resources: &mut Value,
        depth: usize,
    ) -> Result<()> {
        let next = depth + 1;
        if next >= MAX_DEPTH {
            return Err(depth_limit());
        }
        let mut form_oids = Vec::new();
        let mut smask_oids = Vec::new();
        let mut pattern_oids = Vec::new();
        {
            let Value::Dictionary(entries) = &*resources else {
                return Ok(());
            };
            let resources_value = Value::Dictionary(entries.clone());
            if let Some(Value::Dictionary(entries)) = resources_value
                .get(b"XObject")
                .and_then(|v| resolve(document, v))
            {
                for (_, raw) in entries {
                    let Value::Reference { oid, .. } = raw else {
                        continue;
                    };
                    let oid = *oid;
                    let Some(entries) = object_entries(document, oid) else {
                        continue;
                    };
                    let is_form = matches!(
                        dict_entry(&entries, b"Subtype"),
                        Some(Value::Name(n)) if n == b"Form"
                    );
                    if is_form {
                        form_oids.push(oid);
                    }
                }
            }
            if let Some(Value::Dictionary(entries)) = resources_value
                .get(b"ExtGState")
                .and_then(|v| resolve(document, v))
            {
                for (_, raw) in entries {
                    let Some(gs) = resolve(document, raw) else {
                        continue;
                    };
                    let Some(smask) = gs.get(b"SMask").and_then(|v| resolve(document, v)) else {
                        continue;
                    };
                    if let Some(Value::Reference { oid, .. }) = smask.get(b"G") {
                        smask_oids.push(*oid);
                    }
                }
            }
            if let Some(Value::Dictionary(entries)) = resources_value
                .get(b"Pattern")
                .and_then(|v| resolve(document, v))
            {
                for (_, raw) in entries {
                    let Value::Reference { oid, .. } = raw else {
                        continue;
                    };
                    let is_stream = matches!(
                        document.object(*oid, 0).map(|o| &o.value),
                        Some(Value::Stream { .. })
                    );
                    if is_stream {
                        pattern_oids.push(*oid);
                    }
                }
            }
        }
        for oid in form_oids {
            self.visit_owner(document, oid, next)?;
        }
        for oid in smask_oids {
            self.visit_owner(document, oid, next)?;
        }
        for oid in pattern_oids {
            self.visit_owner(document, oid, next)?;
        }
        // Type 3 fonts: referenced fonts through their owner object; direct
        // inline fonts inside a cloned resources dictionary in place.
        let fonts_value = {
            let Value::Dictionary(entries) = &mut *resources else {
                return Ok(());
            };
            let Some(index) = entries
                .iter()
                .position(|(k, _)| matches!(k, Value::Name(n) if n == b"Font"))
            else {
                return Ok(());
            };
            match &mut entries[index].1 {
                Value::Dictionary(fonts) => {
                    let mut referenced = Vec::new();
                    for (_, raw) in fonts.iter_mut() {
                        match raw {
                            Value::Reference { oid, .. } => referenced.push(*oid),
                            Value::Dictionary(font) => {
                                let is_type3 = matches!(
                                    dict_entry(font, b"Subtype"),
                                    Some(Value::Name(n)) if n == b"Type3"
                                );
                                if is_type3 {
                                    self.visit_inline_type3(document, font, next)?;
                                }
                            }
                            _ => {}
                        }
                    }
                    Some(referenced)
                }
                Value::Reference { oid, .. } => Some(vec![*oid]),
                _ => None,
            }
        };
        if let Some(referenced) = fonts_value {
            for oid in referenced {
                let Some(entries) = object_entries(document, oid) else {
                    continue;
                };
                let is_type3 = matches!(
                    dict_entry(&entries, b"Subtype"),
                    Some(Value::Name(n)) if n == b"Type3"
                );
                if is_type3 {
                    self.visit_owner(document, oid, next)?;
                }
            }
        }
        Ok(())
    }

    /// Ensure an inline Type 3 font's resources in a cloned font value.
    fn visit_inline_type3(
        &mut self,
        document: &mut Document,
        font: &mut [(Value, Value)],
        depth: usize,
    ) -> Result<()> {
        let entries = font;
        let Some(index) = entries
            .iter()
            .position(|(k, _)| matches!(k, Value::Name(n) if n == b"Resources"))
        else {
            return Ok(());
        };
        match &mut entries[index].1 {
            Value::Reference { oid, .. } => {
                let oid = *oid;
                self.visit_resources_object(document, oid, depth)
            }
            value @ Value::Dictionary(_) => self.visit_resources_value(document, value, depth),
            _ => Ok(()),
        }
    }

    fn visit_owner(&mut self, document: &mut Document, owner_oid: i64, depth: usize) -> Result<()> {
        if depth >= MAX_DEPTH {
            return Err(depth_limit());
        }
        if !self.seen_owners.insert(owner_oid) {
            return Ok(());
        }
        let Some(entries) = object_entries(document, owner_oid) else {
            return Ok(());
        };
        let Some(resources) = dict_entry(&entries, b"Resources").cloned() else {
            // No own resources: inherits the parent scope, which already
            // carries the default.
            return Ok(());
        };
        match &resources {
            Value::Reference { oid, .. } => {
                let oid = *oid;
                self.visit_resources_object(document, oid, depth)
            }
            Value::Dictionary(_) => {
                let mut resources = resources.clone();
                self.visit_resources_value(document, &mut resources, depth)?;
                if let Some(object) = document.objects.get_mut(&owner_oid) {
                    let entries = match &mut object.value {
                        Value::Dictionary(entries) => Some(entries),
                        Value::Stream { dict, .. } => Some(dict),
                        _ => None,
                    };
                    if let Some(entries) = entries {
                        put(entries, b"Resources", resources);
                    }
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn visit_resources_object(
        &mut self,
        document: &mut Document,
        oid: i64,
        depth: usize,
    ) -> Result<()> {
        if depth >= MAX_DEPTH {
            return Err(depth_limit());
        }
        if !self.seen_resources.insert(oid) {
            return Ok(());
        }
        let Some(mut resources) = document
            .object(oid, 0)
            .map(|o| &o.value)
            .filter(|v| matches!(v, Value::Dictionary(_)))
            .cloned()
        else {
            return Ok(());
        };
        self.visit_resources_value(document, &mut resources, depth)?;
        if let Some(object) = document.objects.get_mut(&oid) {
            if matches!(object.value, Value::Dictionary(_)) {
                object.value = resources;
            }
        }
        Ok(())
    }
}

/// The first `DestOutputProfile` stream object with `channels` channels
/// from the catalogue's `OutputIntents`.
fn output_intent_profile_oid(document: &Document, channels: i64) -> Option<i64> {
    let catalog = document.catalog()?;
    let intents = catalog.get(b"OutputIntents")?;
    let Value::Array(items) = resolve(document, intents)? else {
        return None;
    };
    for item in items {
        let Some(intent) = resolve(document, item) else {
            continue;
        };
        let Some(Value::Reference { oid, .. }) = intent.get(b"DestOutputProfile") else {
            continue;
        };
        let Some(Value::Stream { dict, .. }) = document.object(*oid, 0).map(|o| &o.value) else {
            continue;
        };
        let n = dict_entry(dict, b"N").and_then(integer_of);
        if n == Some(channels) {
            return Some(*oid);
        }
    }
    None
}

fn deflate(bytes: &[u8]) -> Result<Vec<u8>> {
    use std::io::Write;
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(bytes).map_err(|error| Error::Serialize {
        message: format!("cannot compress stream: {error}"),
    })?;
    encoder.finish().map_err(|error| Error::Serialize {
        message: format!("cannot compress stream: {error}"),
    })
}

fn encode_icc_stream(icc: &[u8], channels: i64) -> Result<Value> {
    let alternate = match channels {
        1 => "DeviceGray",
        3 => "DeviceRGB",
        4 => "DeviceCMYK",
        _ => "DeviceRGB",
    };
    Ok(Value::Stream {
        dict: vec![
            (Value::name(b"N"), Value::Integer(channels)),
            (
                Value::name(b"Alternate"),
                Value::name(alternate.as_bytes().to_vec()),
            ),
            (Value::name(b"Filter"), Value::name(b"FlateDecode")),
        ],
        bytes: deflate(icc)?,
    })
}

/// Ensure every resource scope in `document` maps `/DefaultCMYK` to an
/// `/ICCBased` 4-channel ICC profile stream, unless that scope already
/// defines `/DefaultCMYK` (DesignCraft's `default_cmyk::apply`).
///
/// When `reuse_output_intent` is true and the document has a four-channel
/// `/DestOutputProfile`, `/DefaultCMYK` references that stream directly
/// without embedding a duplicate profile. Returns the profile stream's
/// object number, or `None` when the document has no pages.
pub fn apply_default_cmyk(
    document: &mut Document,
    icc: &[u8],
    reuse_output_intent: bool,
) -> Result<Option<i64>> {
    apply_default_space(document, b"DefaultCMYK", icc, 4, reuse_output_intent)
}

/// Ensure every resource scope in `document` maps `/DefaultRGB` to an
/// `/ICCBased` 3-channel ICC profile stream, unless that scope already
/// defines `/DefaultRGB`.
pub fn apply_default_rgb(
    document: &mut Document,
    icc: &[u8],
    reuse_output_intent: bool,
) -> Result<Option<i64>> {
    apply_default_space(document, b"DefaultRGB", icc, 3, reuse_output_intent)
}

fn apply_default_space(
    document: &mut Document,
    key: &[u8],
    icc: &[u8],
    channels: i64,
    reuse_output_intent: bool,
) -> Result<Option<i64>> {
    let leaves = page_scopes(document);
    if leaves.is_empty() {
        return Ok(None);
    }
    let existing = if reuse_output_intent {
        output_intent_profile_oid(document, channels)
    } else {
        None
    };
    let fixed = existing.map(|oid| {
        Value::Array(vec![
            Value::name(b"ICCBased"),
            Value::Reference { oid, gen: 0 },
        ])
    });
    let mut walker = DefaultScopeWalker {
        key: key.to_vec(),
        fixed,
        icc: Some((icc.to_vec(), channels)),
        oid: None,
        seen_resources: HashSet::new(),
        seen_colour_spaces: HashSet::new(),
        seen_owners: HashSet::new(),
    };
    let mut nodes = Vec::new();
    walk_page_tree(document, |oid, scope, is_page| {
        nodes.push((oid, scope, is_page));
    });
    for (oid, scope, is_page) in nodes {
        if let Some(scope) = scope {
            match scope {
                ScopeId::Resources(res_oid) => {
                    if !walker.seen_resources.contains(&res_oid) {
                        walker.visit_resources_object(document, res_oid, 0)?;
                    }
                }
                ScopeId::Owner(owner_oid) => {
                    if !walker.seen_owners.contains(&owner_oid) {
                        walker.visit_owner(document, owner_oid, 0)?;
                    }
                }
                ScopeId::Inline(_) => {}
            }
        } else if is_page {
            let Some(entries) = object_entries(document, oid) else {
                continue;
            };
            if dict_entry(&entries, b"Resources").is_some() {
                continue;
            }
            let value = walker.default_value(document)?;
            let resources = Value::Dictionary(vec![(
                Value::name(b"ColorSpace"),
                Value::Dictionary(vec![(Value::name(walker.key.clone()), value)]),
            )]);
            if let Some(object) = document.objects.get_mut(&oid) {
                if let Value::Dictionary(entries) = &mut object.value {
                    put(entries, b"Resources", resources);
                }
            }
            walker.seen_owners.insert(oid);
        }
    }
    if let Some(oid) = walker.oid.or(existing) {
        return Ok(Some(oid));
    }
    // Every scope already defined the default: report the stream the first
    // page's entry references, when it is an ICCBased array.
    Ok(first_default_profile_oid(document, key, channels))
}

fn first_default_profile_oid(document: &Document, key: &[u8], channels: i64) -> Option<i64> {
    for page in document.pages() {
        let Some(resources) = page.resources() else {
            continue;
        };
        let Some(spaces) = resources
            .get(b"ColorSpace")
            .and_then(|v| resolve(document, v))
        else {
            continue;
        };
        let Some(Value::Array(items)) = spaces.get(key) else {
            continue;
        };
        let Value::Reference { oid, .. } = items.get(1)? else {
            continue;
        };
        let Some(Value::Stream { dict, .. }) = document.object(*oid, 0).map(|o| &o.value) else {
            continue;
        };
        if dict_entry(dict, b"N").and_then(integer_of) == Some(channels) {
            return Some(*oid);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Device-CMYK / Device-RGB usage scan.
// ---------------------------------------------------------------------------

/// Whether a colour space value is device CMYK: `/DeviceCMYK` (`/CMYK` in
/// inline images) or an `/Indexed`, `/Separation`, `/DeviceN` or
/// `/Pattern` space over it (DesignCraft's `is_device_cmyk`).
pub(crate) fn is_device_cmyk_space(
    document: &Document,
    value: &Value,
    resources: Option<&Value>,
    depth: usize,
) -> bool {
    if depth >= MAX_DEPTH {
        return false;
    }
    let Some(value) = resolve(document, value) else {
        return false;
    };
    match value {
        Value::Name(name) => match name.as_slice() {
            b"DeviceCMYK" | b"CMYK" => true,
            b"DeviceRGB" | b"RGB" | b"DeviceGray" | b"G" | b"CalGray" | b"CalRGB" | b"Lab"
            | b"Pattern" | b"DefaultCMYK" | b"DefaultRGB" => false,
            other => match resource_space(document, resources, other) {
                Some(named) => {
                    if matches!(named, Value::Name(m) if m == other) {
                        false
                    } else {
                        is_device_cmyk_space(document, &named.clone(), resources, depth + 1)
                    }
                }
                None => false,
            },
        },
        Value::Array(items) => {
            let Some(Value::Name(family)) = items.first().and_then(|v| resolve(document, v)) else {
                return false;
            };
            match family.as_slice() {
                b"DeviceCMYK" | b"CMYK" => true,
                b"Indexed" | b"I" | b"Pattern" => items
                    .get(1)
                    .is_some_and(|base| is_device_cmyk_space(document, base, resources, depth + 1)),
                b"Separation" | b"DeviceN" => items
                    .get(2)
                    .is_some_and(|alt| is_device_cmyk_space(document, alt, resources, depth + 1)),
                _ => false,
            }
        }
        _ => false,
    }
}

fn resource_space<'a>(
    document: &'a Document,
    resources: Option<&'a Value>,
    name: &[u8],
) -> Option<&'a Value> {
    let resources = resolve(document, resources?)?;
    let spaces = resources
        .get(b"ColorSpace")
        .and_then(|v| resolve(document, v))?;
    spaces.get(name).and_then(|v| resolve(document, v))
}

/// Whether `document` draws in DeviceCMYK anywhere: content operators
/// (`k`/`K`, `/DeviceCMYK cs`), images, shadings, patterns, transparency
/// groups, soft-mask forms and Type 3 fonts (DesignCraft's
/// `uses_device_cmyk`).
pub fn uses_device_cmyk(document: &Document) -> bool {
    let mut scan = UsageScan::default();
    for page in document.pages() {
        if scan.page(document, &page) {
            return true;
        }
    }
    false
}

/// Whether `document` draws in DeviceRGB anywhere (content operators
/// `rg`/`RG` or `/DeviceRGB cs`, images, shadings, groups, inline images).
pub fn uses_device_rgb(document: &Document) -> bool {
    let mut scan = UsageScan {
        rgb: true,
        ..UsageScan::default()
    };
    for page in document.pages() {
        if scan.page(document, &page) {
            return true;
        }
    }
    false
}

#[derive(Default)]
struct UsageScan {
    rgb: bool,
    seen: HashSet<i64>,
}

impl UsageScan {
    fn page(&mut self, document: &Document, page: &crate::page::Page<'_>) -> bool {
        let resources = page.resources();
        if let Some(group) = page.dict().get(b"Group") {
            if self.group(document, group, resources) {
                return true;
            }
        }
        match page.content_bytes() {
            Ok(bytes) => self.content(document, &bytes, resources, 0),
            Err(_) => false,
        }
    }

    fn group(&self, document: &Document, group: &Value, resources: Option<&Value>) -> bool {
        let Some(group) = resolve(document, group) else {
            return false;
        };
        let Some(cs) = group.get(b"CS") else {
            return false;
        };
        if self.rgb {
            is_device_rgb_space(document, cs, resources, 0)
        } else {
            is_device_cmyk_space(document, cs, resources, 0)
        }
    }

    fn content(
        &mut self,
        document: &Document,
        bytes: &[u8],
        resources: Option<&Value>,
        depth: usize,
    ) -> bool {
        if depth >= MAX_DEPTH {
            return false;
        }
        let Ok(items) = parse_content(bytes) else {
            return false;
        };
        for item in items {
            let operation = match item {
                ContentItem::InlineImage(image) => {
                    if self.inline_image(document, &image, resources) {
                        return true;
                    }
                    continue;
                }
                ContentItem::Operator(operation) => operation,
            };
            let last_name = || match operation.operands.last() {
                Some(Value::Name(name)) => Some(name.clone()),
                _ => None,
            };
            match operation.operator.as_slice() {
                b"k" | b"K" if !self.rgb => return true,
                b"rg" | b"RG" if self.rgb => return true,
                b"cs" | b"CS" => {
                    if let Some(name) = last_name() {
                        let space = device_name_space(document, &name, resources);
                        let hit = match space {
                            Some(space) => {
                                if self.rgb {
                                    is_device_rgb_space(document, &space, resources, 0)
                                } else {
                                    is_device_cmyk_space(document, &space, resources, 0)
                                }
                            }
                            None => false,
                        };
                        if hit {
                            return true;
                        }
                    }
                }
                b"sh" => {
                    if let Some(name) = last_name() {
                        if let Some(shading) = resource_in(document, resources, b"Shading", &name) {
                            if self.shading(document, shading, resources) {
                                return true;
                            }
                        }
                    }
                }
                b"scn" | b"SCN" => {
                    if let Some(name) = last_name() {
                        if let Some(pattern) =
                            resource_entry(document, resources, b"Pattern", &name)
                        {
                            if self.pattern(document, pattern, resources, depth) {
                                return true;
                            }
                        }
                    }
                }
                b"gs" => {
                    if let Some(name) = last_name() {
                        if let Some(gs) = resource_in(document, resources, b"ExtGState", &name) {
                            if let Some(mask) = gs.get(b"SMask").and_then(|v| resolve(document, v))
                            {
                                if let Some(form) = mask.get(b"G") {
                                    if self.form(document, form, resources, depth) {
                                        return true;
                                    }
                                }
                            }
                        }
                    }
                }
                b"Do" => {
                    if let Some(name) = last_name() {
                        if let Some(raw) = resource_entry(document, resources, b"XObject", &name) {
                            if let Some(value) = resolve(document, raw) {
                                match value.get(b"Subtype") {
                                    Some(Value::Name(subtype)) if subtype == b"Image" => {
                                        if self.image(document, raw, value, resources) {
                                            return true;
                                        }
                                    }
                                    Some(Value::Name(subtype)) if subtype == b"Form" => {
                                        if self.form(document, raw, resources, depth) {
                                            return true;
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                }
                b"Tf" => {
                    if let Some(Value::Name(name)) = operation.operands.first() {
                        if let Some(font) = resource_entry(document, resources, b"Font", name) {
                            if self.type3(document, font, resources, depth) {
                                return true;
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        false
    }

    fn image(
        &mut self,
        document: &Document,
        raw: &Value,
        value: &Value,
        resources: Option<&Value>,
    ) -> bool {
        if value.get(b"ImageMask") == Some(&Value::Boolean(true)) {
            return false;
        }
        if let Value::Reference { oid, .. } = raw {
            if !self.seen.insert(*oid) {
                return false;
            }
        }
        let Some(cs) = value.get(b"ColorSpace") else {
            return false;
        };
        if self.rgb {
            is_device_rgb_space(document, cs, resources, 0)
        } else {
            is_device_cmyk_space(document, cs, resources, 0)
        }
    }

    fn inline_image(
        &mut self,
        document: &Document,
        image: &InlineImage,
        resources: Option<&Value>,
    ) -> bool {
        let is_mask = image.header.iter().any(|(key, value)| {
            (key == b"ImageMask" || key == b"IM") && *value == Value::Boolean(true)
        });
        if is_mask {
            return false;
        }
        let cs = image
            .header
            .iter()
            .find(|(key, _)| key == b"ColorSpace" || key == b"CS")
            .map(|(_, value)| value.clone());
        let Some(cs) = cs else {
            return false;
        };
        if self.rgb {
            is_device_rgb_space(document, &cs, resources, 0)
        } else {
            is_device_cmyk_space(document, &cs, resources, 0)
        }
    }

    fn shading(&self, document: &Document, shading: &Value, resources: Option<&Value>) -> bool {
        let Some(shading) = resolve(document, shading) else {
            return false;
        };
        let Some(cs) = shading.get(b"ColorSpace") else {
            return false;
        };
        if self.rgb {
            is_device_rgb_space(document, cs, resources, 0)
        } else {
            is_device_cmyk_space(document, cs, resources, 0)
        }
    }

    fn pattern(
        &mut self,
        document: &Document,
        pattern: &Value,
        resources: Option<&Value>,
        depth: usize,
    ) -> bool {
        if depth >= MAX_DEPTH {
            return false;
        }
        let Some(value) = resolve(document, pattern) else {
            return false;
        };
        match value {
            Value::Dictionary(entries) => {
                if let Some(shading) = dict_entry(entries, b"Shading") {
                    self.shading(document, shading, resources)
                } else {
                    false
                }
            }
            Value::Stream { .. } => self.form(document, pattern, resources, depth),
            _ => false,
        }
    }

    fn form(
        &mut self,
        document: &Document,
        raw: &Value,
        parent_resources: Option<&Value>,
        depth: usize,
    ) -> bool {
        if depth >= MAX_DEPTH {
            return false;
        }
        if let Value::Reference { oid, .. } = raw {
            if !self.seen.insert(*oid) {
                return false;
            }
        }
        let Some(Value::Stream { dict, bytes }) = resolve(document, raw) else {
            return false;
        };
        let own_resources = dict_entry(dict, b"Resources");
        let resources = match own_resources {
            Some(resources) => resolve(document, resources),
            None => parent_resources,
        };
        if let Some(group) = dict_entry(dict, b"Group") {
            if self.group(document, group, resources) {
                return true;
            }
        }
        match filters::decode_stream(dict, bytes) {
            Ok(data) => self.content(document, &data, resources, depth + 1),
            Err(_) => false,
        }
    }

    fn type3(
        &mut self,
        document: &Document,
        raw: &Value,
        parent_resources: Option<&Value>,
        depth: usize,
    ) -> bool {
        if depth >= MAX_DEPTH {
            return false;
        }
        if let Value::Reference { oid, .. } = raw {
            if !self.seen.insert(*oid) {
                return false;
            }
        }
        let Some(value) = resolve(document, raw) else {
            return false;
        };
        if !matches!(value.get(b"Subtype"), Some(Value::Name(subtype)) if subtype == b"Type3") {
            return false;
        }
        let own_resources = value.get(b"Resources");
        let resources = match own_resources {
            Some(resources) => resolve(document, resources),
            None => parent_resources,
        };
        let Some(Value::Dictionary(procs)) =
            value.get(b"CharProcs").and_then(|p| resolve(document, p))
        else {
            return false;
        };
        for (_, glyph) in procs {
            if let Some(Value::Stream { dict, bytes }) = resolve(document, glyph) {
                if let Ok(data) = filters::decode_stream(dict, bytes) {
                    if self.content(document, &data, resources, depth + 1) {
                        return true;
                    }
                }
            }
        }
        false
    }
}

fn device_name_space(document: &Document, name: &[u8], resources: Option<&Value>) -> Option<Value> {
    match name {
        b"DeviceRGB" => Some(Value::name(b"DeviceRGB")),
        b"RGB" => Some(Value::name(b"RGB")),
        b"DeviceCMYK" => Some(Value::name(b"DeviceCMYK")),
        b"CMYK" => Some(Value::name(b"CMYK")),
        b"DeviceGray" | b"G" => Some(Value::name(b"DeviceGray")),
        b"Pattern" => Some(Value::name(b"Pattern")),
        other => resource_space(document, resources, other).cloned(),
    }
}

pub(crate) fn resource_entry<'a>(
    document: &'a Document,
    resources: Option<&'a Value>,
    category: &[u8],
    name: &[u8],
) -> Option<&'a Value> {
    let resources = resolve(document, resources?)?;
    let category = resources.get(category).and_then(|v| resolve(document, v))?;
    category.get(name)
}

pub(crate) fn resource_in<'a>(
    document: &'a Document,
    resources: Option<&'a Value>,
    category: &[u8],
    name: &[u8],
) -> Option<&'a Value> {
    resolve(
        document,
        resource_entry(document, resources, category, name)?,
    )
}

/// Whether a colour space value is device RGB: `/DeviceRGB` (`/RGB` in
/// inline images), or an `/Indexed` space over it.
pub(crate) fn is_device_rgb_space(
    document: &Document,
    value: &Value,
    resources: Option<&Value>,
    depth: usize,
) -> bool {
    if depth >= MAX_DEPTH {
        return false;
    }
    let Some(value) = resolve(document, value) else {
        return false;
    };
    match value {
        Value::Name(name) => match name.as_slice() {
            b"DeviceRGB" | b"RGB" => true,
            b"DeviceCMYK" | b"CMYK" | b"DeviceGray" | b"G" | b"CalGray" | b"CalRGB" | b"Lab"
            | b"Pattern" | b"DefaultCMYK" | b"DefaultRGB" => false,
            other => match resource_space(document, resources, other) {
                Some(named) => {
                    !matches!(named, Value::Name(m) if m == other)
                        && is_device_rgb_space(document, &named.clone(), resources, depth + 1)
                }
                None => false,
            },
        },
        Value::Array(items) => {
            let Some(Value::Name(family)) = items.first().and_then(|v| resolve(document, v)) else {
                return false;
            };
            match family.as_slice() {
                b"DeviceRGB" | b"RGB" => true,
                b"Indexed" | b"I" => items
                    .get(1)
                    .is_some_and(|base| is_device_rgb_space(document, base, resources, depth + 1)),
                _ => false,
            }
        }
        _ => false,
    }
}

/// An `OutputIntent` over the destination of `options`: a `GTS_PDFX` CMYK
/// intent for the destination profile, naming `FOGRA39` for the built-in
/// Coated FOGRA39 and `Custom` otherwise.
pub fn destination_output_intent(options: &ColorConversionOptions) -> Result<OutputIntent> {
    let (profile, condition) = destination_cmyk_profile(options)?;
    let icc = profile.to_bytes().as_ref().clone();
    let info = profile.description.clone();
    let mut intent = OutputIntent::pdfx(icc, condition)?;
    intent.info = Some(info);
    Ok(intent)
}

/// Convert `document`'s colours into the destination CMYK and make that
/// destination the document's PDF/X output intent. Returns the conversion
/// report; [`ColorConversionReport::output_intent`] holds the intent that
/// was set.
pub fn convert_document_to_destination(
    document: &mut Document,
    options: &ColorConversionOptions,
) -> Result<ColorConversionReport> {
    let intent = destination_output_intent(options)?;
    let converter = CmykConverter::with_source(options)?;
    let mut report = match converter.as_ref() {
        Some(converter) => convert_document_colors(document, converter)?,
        None => ColorConversionReport::default(),
    };
    super::pdfx::set_output_intent(document, &intent)?;
    report.output_intent = Some(intent);
    Ok(report)
}

/// What one document colour conversion changed and what it could not.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ColorConversionReport {
    /// Content-stream colour operators rewritten.
    pub operators: usize,
    /// Image XObjects (and inline images) converted.
    pub images: usize,
    /// Resource colour spaces rewritten.
    pub colour_spaces: usize,
    /// Shadings converted.
    pub shadings: usize,
    /// What could not be converted or had to be approximated.
    pub losses: LossReport,
    /// The output intent set by [`convert_document_to_destination`].
    pub output_intent: Option<OutputIntent>,
}

impl ColorConversionReport {
    /// Whether nothing was lost.
    pub fn is_faithful(&self) -> bool {
        self.losses.is_faithful()
    }
}

// ---------------------------------------------------------------------------
// Document colour conversion engine.
// ---------------------------------------------------------------------------

/// A parsed colour space: where its numbers live and how to convert them
/// into the destination CMYK.
#[derive(Clone)]
enum PaintSpace {
    Gray,
    /// RGB: `None` is display sRGB (or a DefaultRGB entry's own profile).
    Rgb(Option<Arc<Profile>>),
    /// CMYK: `None` is the working CMYK; `Some` an ICC profile.
    Cmyk(Option<Arc<Profile>>),
    Lab(LabPaint),
    /// Palette indices; the palette was converted alongside the space.
    Indexed,
    /// A Separation or DeviceN whose tints stay, with an allowed or
    /// converted alternate space.
    Separation,
    DeviceN,
    Pattern,
    Unknown,
}

#[derive(Clone)]
struct LabPaint {
    range: [f64; 4],
    profile: Arc<Profile>,
}

impl LabPaint {
    fn new(range: [f64; 4], profile: Arc<Profile>) -> Self {
        Self { range, profile }
    }
}

/// The original colour spaces of one resource scope (before rewriting).
#[derive(Clone, Default)]
pub(crate) struct ScopeContext {
    spaces: HashMap<Vec<u8>, PaintSpace>,
    default_rgb: Option<PaintSpace>,
    default_cmyk: Option<PaintSpace>,
}

impl ScopeContext {
    fn named(&self, name: &[u8]) -> PaintSpace {
        match name {
            b"DeviceRGB" | b"RGB" => self.default_rgb.clone().unwrap_or(PaintSpace::Rgb(None)),
            b"DeviceCMYK" | b"CMYK" => self.default_cmyk.clone().unwrap_or(PaintSpace::Cmyk(None)),
            b"DeviceGray" | b"G" => PaintSpace::Gray,
            b"Pattern" => PaintSpace::Pattern,
            other => self
                .spaces
                .get(other)
                .cloned()
                .unwrap_or(PaintSpace::Unknown),
        }
    }
}

struct Engine {
    report: ColorConversionReport,
    scope_contexts: HashMap<ScopeId, ScopeContext>,
    active_scopes: HashSet<ScopeId>,
    form_effective: HashMap<i64, Option<ScopeId>>,
    pattern_effective: HashMap<i64, Option<ScopeId>>,
    rewritten_streams: HashSet<i64>,
    seen_images: HashSet<i64>,
    seen_shadings: HashSet<i64>,
    seen_fonts: HashSet<i64>,
    /// Originals of indirect `/ColorSpace` dictionaries, so a colour space
    /// shared across scopes is parsed from its original value each time.
    colour_space_snapshots: HashMap<i64, Vec<(Value, Value)>>,
    next_inline: u64,
}

impl Engine {
    fn new() -> Self {
        Self {
            report: ColorConversionReport::default(),
            scope_contexts: HashMap::new(),
            active_scopes: HashSet::new(),
            form_effective: HashMap::new(),
            pattern_effective: HashMap::new(),
            rewritten_streams: HashSet::new(),
            seen_images: HashSet::new(),
            seen_shadings: HashSet::new(),
            seen_fonts: HashSet::new(),
            colour_space_snapshots: HashMap::new(),
            next_inline: 0,
        }
    }

    fn inline_scope(&mut self) -> ScopeId {
        self.next_inline += 1;
        ScopeId::Inline(self.next_inline)
    }

    fn loss(&mut self, code: &str, detail: impl Into<String>) {
        self.report.losses.push(code, detail);
    }
}

fn numeric_operands(operands: &[Value]) -> Option<Vec<f64>> {
    operands
        .iter()
        .map(|value| match value {
            Value::Integer(n) => Some(*n as f64),
            Value::Real(n) if n.is_finite() => Some(*n),
            _ => None,
        })
        .collect()
}

fn cmyk_operands(values: [f32; 4]) -> Vec<Value> {
    values
        .iter()
        .map(|value| {
            let rounded = (f64::from(*value) * 10_000.0).round() / 10_000.0;
            Value::Real(if rounded == 0.0 { 0.0 } else { rounded })
        })
        .collect()
}

fn write_operand(value: &Value, out: &mut Vec<u8>) {
    match crate::serializer::serialize(value) {
        Ok(bytes) => out.extend_from_slice(&bytes),
        Err(_) => out.extend_from_slice(b"null"),
    }
}

fn serialize_content(items: &[ContentItem]) -> Vec<u8> {
    let mut out = Vec::new();
    for item in items {
        match item {
            ContentItem::Operator(operation) => {
                for operand in &operation.operands {
                    write_operand(operand, &mut out);
                    out.push(b' ');
                }
                out.extend_from_slice(&operation.operator);
                out.push(b'\n');
            }
            ContentItem::InlineImage(image) => {
                out.extend_from_slice(b"BI\n");
                for (key, value) in &image.header {
                    out.extend_from_slice(&encode_name(key));
                    out.push(b' ');
                    write_operand(value, &mut out);
                    out.push(b'\n');
                }
                out.extend_from_slice(b"ID ");
                out.extend_from_slice(&image.data);
                out.extend_from_slice(b"\nEI\n");
            }
        }
    }
    out
}

fn hex_encode(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len() * 2 + 1);
    for byte in bytes {
        out.extend_from_slice(format!("{byte:02X}").as_bytes());
    }
    out.push(b'>');
    out
}

pub(crate) fn resolve_owned(document: &Document, value: &Value) -> Option<Value> {
    match value {
        Value::Reference { oid, gen } => document.object(*oid, *gen).map(|o| o.value.clone()),
        other => Some(other.clone()),
    }
}

pub(crate) type StreamParts = (Vec<(Value, Value)>, Vec<u8>);

pub(crate) fn stream_of(document: &Document, oid: i64) -> Option<StreamParts> {
    match &document.object(oid, 0)?.value {
        Value::Stream { dict, bytes } => Some((dict.clone(), bytes.clone())),
        _ => None,
    }
}

pub(crate) fn set_stream(
    document: &mut Document,
    oid: i64,
    dict: Vec<(Value, Value)>,
    bytes: Vec<u8>,
) {
    if let Some(object) = document.objects.get_mut(&oid) {
        object.value = Value::Stream { dict, bytes };
    }
}

/// Decode the stream bytes of a content stream, removing `/Filter` and
/// `/DecodeParms` from `dict` when the returned bytes are decoded plain
/// content.
fn decode_content(dict: &[(Value, Value)], bytes: &[u8]) -> Result<Vec<u8>> {
    filters::decode_stream(dict, bytes)
}

fn clear_filter_entries(dict: &mut Vec<(Value, Value)>) {
    dict.retain(|(key, _)| {
        !matches!(key, Value::Name(name) if name == b"Filter" || name == b"DecodeParms" || name == b"Length")
    });
}

/// Parse a colour space value, returning the original paint space and the
/// value that replaces it in a resource dictionary (or none when it stays).
fn parse_space(
    document: &mut Document,
    value: &Value,
    resources: Option<&Value>,
    defaults: &ScopeContext,
    converter: &CmykConverter,
    report: &mut ColorConversionReport,
    depth: usize,
) -> (PaintSpace, Option<Value>) {
    if depth > 8 {
        return (PaintSpace::Unknown, None);
    }
    let Some(resolved) = resolve_owned(document, value) else {
        return (PaintSpace::Unknown, None);
    };
    match resolved {
        Value::Name(name) => match name.as_slice() {
            b"DeviceRGB" | b"RGB" => (
                defaults
                    .default_rgb
                    .clone()
                    .unwrap_or(PaintSpace::Rgb(None)),
                Some(Value::name(b"DeviceCMYK")),
            ),
            b"DeviceCMYK" | b"CMYK" => (
                defaults
                    .default_cmyk
                    .clone()
                    .unwrap_or(PaintSpace::Cmyk(None)),
                None,
            ),
            b"DeviceGray" | b"G" => (PaintSpace::Gray, None),
            b"Pattern" => (PaintSpace::Pattern, None),
            b"DefaultRGB" => (
                defaults
                    .default_rgb
                    .clone()
                    .unwrap_or(PaintSpace::Rgb(None)),
                None,
            ),
            b"DefaultCMYK" => (
                defaults
                    .default_cmyk
                    .clone()
                    .unwrap_or(PaintSpace::Cmyk(None)),
                None,
            ),
            other => {
                // A name naming a resource colour space.
                if let Some(entry) = lookup_space_entry(document, resources, other) {
                    let (space, _) = parse_space(
                        document,
                        &entry,
                        resources,
                        defaults,
                        converter,
                        report,
                        depth + 1,
                    );
                    (space, None)
                } else {
                    (PaintSpace::Unknown, None)
                }
            }
        },
        Value::Array(items) => {
            let resolved_items: Vec<Value> = items
                .iter()
                .map(|item| resolve_owned(document, item).unwrap_or(Value::Null))
                .collect();
            let Some(Value::Name(family)) = resolved_items.first() else {
                return (PaintSpace::Unknown, None);
            };
            match family.as_slice() {
                b"ICCBased" => parse_iccbased(document, &resolved_items, converter, report),
                b"CalRGB" => parse_cal_rgb(&resolved_items, report),
                b"CalGray" => parse_cal_gray(&resolved_items, report),
                b"Lab" => parse_lab(&resolved_items, report),
                b"Indexed" | b"I" => parse_indexed(
                    document,
                    &resolved_items,
                    resources,
                    defaults,
                    converter,
                    report,
                    depth,
                ),
                b"Separation" => parse_separation(
                    document,
                    &resolved_items,
                    resources,
                    defaults,
                    converter,
                    report,
                    depth,
                ),
                b"DeviceN" => parse_device_n(
                    document,
                    &resolved_items,
                    resources,
                    defaults,
                    converter,
                    report,
                    depth,
                ),
                b"Pattern" => (PaintSpace::Pattern, None),
                b"DeviceRGB" | b"RGB" => (
                    defaults
                        .default_rgb
                        .clone()
                        .unwrap_or(PaintSpace::Rgb(None)),
                    Some(Value::name(b"DeviceCMYK")),
                ),
                b"DeviceCMYK" | b"CMYK" => (
                    defaults
                        .default_cmyk
                        .clone()
                        .unwrap_or(PaintSpace::Cmyk(None)),
                    None,
                ),
                b"DeviceGray" | b"G" => (PaintSpace::Gray, None),
                _ => (PaintSpace::Unknown, None),
            }
        }
        _ => (PaintSpace::Unknown, None),
    }
}

fn lookup_space_entry(
    document: &Document,
    resources: Option<&Value>,
    name: &[u8],
) -> Option<Value> {
    let resources = resources?;
    let spaces = resources
        .get(b"ColorSpace")
        .and_then(|v| resolve(document, v))?;
    spaces.get(name).and_then(|v| resolve(document, v)).cloned()
}

fn parse_iccbased(
    document: &mut Document,
    items: &[Value],
    converter: &CmykConverter,
    report: &mut ColorConversionReport,
) -> (PaintSpace, Option<Value>) {
    let Some(profile_value) = items.get(1) else {
        return (PaintSpace::Unknown, None);
    };
    let Some(Value::Stream { dict, bytes }) = resolve_owned(document, profile_value) else {
        return (PaintSpace::Unknown, None);
    };
    let n = dict_entry(&dict, b"N").and_then(integer_of);
    let profile_bytes = filters::decode_stream(&dict, &bytes).unwrap_or(bytes);
    let parsed = Profile::parse(&profile_bytes).ok();
    let channels = n
        .map(|n| n as usize)
        .or_else(|| parsed.as_ref().map(Profile::channels));
    match (channels, parsed) {
        (Some(1), _) => {
            report.losses.push(
                "colour-profile-dropped",
                "an ICCBased gray colour space became DeviceGray; the gray numbers were kept",
            );
            (PaintSpace::Gray, Some(Value::name(b"DeviceGray")))
        }
        (Some(3), Some(profile)) => (
            PaintSpace::Rgb(Some(Arc::new(profile))),
            Some(Value::name(b"DeviceCMYK")),
        ),
        (Some(3), None) => {
            report.losses.push(
                "colour-profile-unreadable",
                "an ICCBased RGB profile couldn't be read; display sRGB stood in for it",
            );
            (PaintSpace::Rgb(None), Some(Value::name(b"DeviceCMYK")))
        }
        (Some(4), Some(profile)) => {
            if !converter.converts_cmyk() {
                report.losses.push(
                    "colour-profile-dropped",
                    format!(
                        "the ICCBased CMYK profile `{}` was dropped and its numbers kept",
                        profile.description
                    ),
                );
            }
            (
                PaintSpace::Cmyk(Some(Arc::new(profile))),
                Some(Value::name(b"DeviceCMYK")),
            )
        }
        (Some(4), None) => {
            report.losses.push(
                "colour-profile-unreadable",
                "an ICCBased CMYK profile couldn't be read; the working CMYK profile stood in for it",
            );
            (PaintSpace::Cmyk(None), Some(Value::name(b"DeviceCMYK")))
        }
        _ => {
            report.losses.push(
                "colour-profile-unreadable",
                "an ICCBased colour space has an unsupported channel count and was left as it was",
            );
            (PaintSpace::Unknown, None)
        }
    }
}

fn number_array(value: Option<&Value>) -> Option<Vec<f64>> {
    let Value::Array(items) = value? else {
        return None;
    };
    items
        .iter()
        .map(|item| match item {
            Value::Integer(n) => Some(*n as f64),
            Value::Real(n) => Some(*n),
            _ => None,
        })
        .collect()
}

fn parse_cal_rgb(
    items: &[Value],
    report: &mut ColorConversionReport,
) -> (PaintSpace, Option<Value>) {
    let dict = items.get(1);
    let entries = match dict {
        Some(Value::Dictionary(entries)) => entries.clone(),
        _ => Vec::new(),
    };
    let white = number_array(dict_entry(&entries, b"WhitePoint"))
        .filter(|w| w.len() == 3)
        .unwrap_or_else(|| vec![0.9505, 1.0, 1.089]);
    let gamma = number_array(dict_entry(&entries, b"Gamma"))
        .filter(|g| g.len() == 3)
        .unwrap_or_else(|| vec![1.0, 1.0, 1.0]);
    let matrix = number_array(dict_entry(&entries, b"Matrix"))
        .filter(|m| m.len() == 9)
        .unwrap_or_else(|| vec![1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]);
    let trc = |g: f64| {
        if g.is_finite() && g > 0.0 {
            Curve::Gamma(g)
        } else {
            Curve::Gamma(1.0)
        }
    };
    let source = [
        [matrix[0], matrix[3], matrix[6]],
        [matrix[1], matrix[4], matrix[7]],
        [matrix[2], matrix[5], matrix[8]],
    ];
    match Profile::from_source_matrix(
        [white[0], white[1], white[2]],
        source,
        [trc(gamma[0]), trc(gamma[1]), trc(gamma[2])],
    ) {
        Ok(profile) => (
            PaintSpace::Rgb(Some(Arc::new(profile))),
            Some(Value::name(b"DeviceCMYK")),
        ),
        Err(_) => {
            report.losses.push(
                "colour-profile-unreadable",
                "a CalRGB colour space couldn't be modelled; display sRGB stood in for it",
            );
            (PaintSpace::Rgb(None), Some(Value::name(b"DeviceCMYK")))
        }
    }
}

fn parse_cal_gray(
    items: &[Value],
    report: &mut ColorConversionReport,
) -> (PaintSpace, Option<Value>) {
    let _ = items;
    report.losses.push(
        "colour-profile-dropped",
        "a CalGray colour space became DeviceGray; its gray numbers were kept",
    );
    (PaintSpace::Gray, Some(Value::name(b"DeviceGray")))
}

fn parse_lab(items: &[Value], report: &mut ColorConversionReport) -> (PaintSpace, Option<Value>) {
    let dict = match items.get(1) {
        Some(Value::Dictionary(entries)) => entries.clone(),
        _ => Vec::new(),
    };
    let white = number_array(dict_entry(&dict, b"WhitePoint"))
        .filter(|w| w.len() == 3)
        .unwrap_or_else(|| vec![0.9505, 1.0, 1.089]);
    let range = number_array(dict_entry(&dict, b"Range"))
        .filter(|r| r.len() == 4)
        .unwrap_or_else(|| vec![-100.0, 100.0, -100.0, 100.0]);
    let d50 = [0.9642, 1.0, 0.8249];
    if (white[0] - d50[0]).abs() > 1e-3
        || (white[1] - d50[1]).abs() > 1e-3
        || (white[2] - d50[2]).abs() > 1e-3
    {
        report.losses.push(
            "lab-whitepoint",
            "a Lab colour space with a non-D50 white point was converted as D50 Lab",
        );
    }
    let profile = Arc::new(eikopixel_cms::builtin::Builtin::LabD50.profile().clone());
    (
        PaintSpace::Lab(LabPaint::new(
            [range[0], range[1], range[2], range[3]],
            profile,
        )),
        Some(Value::name(b"DeviceCMYK")),
    )
}

fn base_components(space: &PaintSpace) -> Option<usize> {
    match space {
        PaintSpace::Gray => Some(1),
        PaintSpace::Rgb(_) | PaintSpace::Lab(_) => Some(3),
        PaintSpace::Cmyk(_) => Some(4),
        _ => None,
    }
}

fn convert_space_components(
    space: &PaintSpace,
    components: &[f64],
    converter: &CmykConverter,
    intent: Option<Intent>,
) -> Option<[f32; 4]> {
    match space {
        PaintSpace::Rgb(profile) => {
            if components.len() != 3 {
                return None;
            }
            let rgb = [
                components[0] as f32,
                components[1] as f32,
                components[2] as f32,
            ];
            let transform = converter.rgb_transform_for(profile.as_ref(), intent)?;
            convert_one(&transform, &rgb)
        }
        PaintSpace::Cmyk(profile) => {
            if components.len() != 4 {
                return None;
            }
            let inks = [
                components[0] as f32,
                components[1] as f32,
                components[2] as f32,
                components[3] as f32,
            ];
            let transform = converter.cmyk_transform_for(profile.as_ref(), intent)?;
            convert_one(&transform, &inks.map(|v| v.clamp(0.0, 1.0)))
        }
        PaintSpace::Lab(lab) => {
            if components.len() != 3 {
                return None;
            }
            let normalized = lab_normalized(lab, components);
            let transform = converter.profile_transform(&lab.profile, intent)?;
            convert_one(&transform, &normalized)
        }
        _ => None,
    }
}

fn lab_normalized(lab: &LabPaint, components: &[f64]) -> [f32; 3] {
    // PDF Lab components: L* 0..100, a* and b* in the space's Range.
    let l = (components[0] / 100.0).clamp(0.0, 1.0);
    let _ = lab;
    // ICC v4 Lab encoding: L/100, (a+128)/255, (b+128)/255.
    [
        l as f32,
        ((components[1] + 128.0) / 255.0).clamp(0.0, 1.0) as f32,
        ((components[2] + 128.0) / 255.0).clamp(0.0, 1.0) as f32,
    ]
}

fn indexed_lookup_bytes(value: &Value) -> Option<Vec<u8>> {
    match value {
        Value::LiteralString(bytes) | Value::HexString(bytes) => Some(bytes.clone()),
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn parse_indexed(
    document: &mut Document,
    items: &[Value],
    resources: Option<&Value>,
    defaults: &ScopeContext,
    converter: &CmykConverter,
    report: &mut ColorConversionReport,
    depth: usize,
) -> (PaintSpace, Option<Value>) {
    let (Some(base_value), Some(hival), Some(lookup)) = (
        items.get(1),
        items.get(2).and_then(integer_of),
        items.get(3).and_then(indexed_lookup_bytes),
    ) else {
        return (PaintSpace::Unknown, None);
    };
    let (base, base_rewrite) = parse_space(
        document,
        base_value,
        resources,
        defaults,
        converter,
        report,
        depth + 1,
    );
    let Some(components) = base_components(&base) else {
        // A palette over an allowed ink space (Separation, DeviceN,
        // Pattern) keeps its entries.
        return (PaintSpace::Indexed, None);
    };
    let entries = (hival.max(0) as usize + 1).min(lookup.len() / components.max(1));
    match &base {
        PaintSpace::Gray => {
            // Gray palette entries keep their numbers.
            match base_rewrite {
                Some(rewrite) => (
                    PaintSpace::Indexed,
                    Some(indexed_value(rewrite, hival, lookup)),
                ),
                None => (PaintSpace::Indexed, None),
            }
        }
        PaintSpace::Cmyk(profile) => {
            if let Some(transform) = converter.cmyk_transform_for(profile.as_ref(), None) {
                if lookup.len() < entries * 4 {
                    return (PaintSpace::Indexed, None);
                }
                let mut out = vec![0u8; entries * 4];
                if transform
                    .convert_u8(&lookup[..entries * 4], 4, &mut out, 4, false)
                    .is_err()
                {
                    return (PaintSpace::Indexed, None);
                }
                (
                    PaintSpace::Indexed,
                    Some(indexed_value(Value::name(b"DeviceCMYK"), hival, out)),
                )
            } else {
                // Preserve numbers (or the same profile): re-base the palette
                // on DeviceCMYK so no ICCBased base remains.
                if profile.is_some() {
                    report.losses.push(
                        "colour-profile-dropped",
                        "an Indexed colour space's ICCBased CMYK palette was rewritten to DeviceCMYK with its numbers kept",
                    );
                }
                if profile.is_some() || base_rewrite.is_some() {
                    (
                        PaintSpace::Indexed,
                        Some(indexed_value(Value::name(b"DeviceCMYK"), hival, lookup)),
                    )
                } else {
                    (PaintSpace::Indexed, None)
                }
            }
        }
        PaintSpace::Rgb(_) | PaintSpace::Lab(_) => {
            let mut out = Vec::with_capacity(entries * 4);
            for index in 0..entries {
                let raw = &lookup[index * components..(index + 1) * components];
                let components_f: Vec<f64> = match &base {
                    PaintSpace::Lab(lab) => lab_components_from_samples(lab, raw),
                    _ => raw.iter().map(|v| f64::from(*v) / 255.0).collect(),
                };
                match convert_space_components(&base, &components_f, converter, None) {
                    Some(cmyk) => {
                        out.extend_from_slice(
                            &cmyk.map(|v| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8),
                        );
                    }
                    None => return (PaintSpace::Indexed, None),
                }
            }
            (
                PaintSpace::Indexed,
                Some(indexed_value(Value::name(b"DeviceCMYK"), hival, out)),
            )
        }
        _ => (PaintSpace::Indexed, None),
    }
}

fn indexed_value(base: Value, hival: i64, lookup: Vec<u8>) -> Value {
    Value::Array(vec![
        Value::name(b"Indexed"),
        base,
        Value::Integer(hival),
        Value::HexString(lookup),
    ])
}

fn lab_components_from_samples(lab: &LabPaint, samples: &[u8]) -> Vec<f64> {
    // Lab image samples are normalized; PDF's default Decode for Lab is
    // L 0..100, a and b in the Range.
    let norm = |value: u8| f64::from(value) / 255.0;
    vec![
        norm(samples[0]) * 100.0,
        lab.range[0] + norm(samples[1]) * (lab.range[1] - lab.range[0]),
        lab.range[2] + norm(samples[2]) * (lab.range[3] - lab.range[2]),
    ]
}

fn parse_separation(
    document: &mut Document,
    items: &[Value],
    resources: Option<&Value>,
    defaults: &ScopeContext,
    converter: &CmykConverter,
    report: &mut ColorConversionReport,
    depth: usize,
) -> (PaintSpace, Option<Value>) {
    let (Some(Value::Name(name)), Some(alternate), Some(function)) =
        (items.get(1), items.get(2), items.get(3))
    else {
        return (PaintSpace::Unknown, None);
    };
    let (alt_space, alt_rewrite) = parse_space(
        document,
        alternate,
        resources,
        defaults,
        converter,
        report,
        depth + 1,
    );
    match &alt_space {
        PaintSpace::Cmyk(_) => match alt_rewrite {
            Some(rewrite) => (
                PaintSpace::Separation,
                Some(Value::Array(vec![
                    Value::name(b"Separation"),
                    Value::Name(name.clone()),
                    rewrite,
                    function.clone(),
                ])),
            ),
            None => (PaintSpace::Separation, None),
        },
        PaintSpace::Gray => match alt_rewrite {
            Some(rewrite) => (
                PaintSpace::Separation,
                Some(Value::Array(vec![
                    Value::name(b"Separation"),
                    Value::Name(name.clone()),
                    rewrite,
                    function.clone(),
                ])),
            ),
            None => (PaintSpace::Separation, None),
        },
        PaintSpace::Rgb(_) | PaintSpace::Lab(_) => {
            match convert_tint_function(document, Some(function), &alt_space, converter) {
                Some(new_function) => (
                    PaintSpace::Separation,
                    Some(Value::Array(vec![
                        Value::name(b"Separation"),
                        Value::Name(name.clone()),
                        Value::name(b"DeviceCMYK"),
                        new_function,
                    ])),
                ),
                None => {
                    report.losses.push(
                        "separation-alternate",
                        "a Separation colour space's RGB alternate tint transform couldn't be converted; the space was left unchanged",
                    );
                    (PaintSpace::Separation, None)
                }
            }
        }
        _ => (PaintSpace::Separation, None),
    }
}

fn parse_device_n(
    document: &mut Document,
    items: &[Value],
    resources: Option<&Value>,
    defaults: &ScopeContext,
    converter: &CmykConverter,
    report: &mut ColorConversionReport,
    depth: usize,
) -> (PaintSpace, Option<Value>) {
    let Some(names) = items.get(1) else {
        return (PaintSpace::DeviceN, None);
    };
    let name_count = match names {
        Value::Array(names) => names.len(),
        _ => 0,
    };
    let Some(alternate) = items.get(2) else {
        return (PaintSpace::DeviceN, None);
    };
    let function = items.get(3).cloned().unwrap_or(Value::Null);
    let (alt_space, alt_rewrite) = parse_space(
        document,
        alternate,
        resources,
        defaults,
        converter,
        report,
        depth + 1,
    );
    match &alt_space {
        PaintSpace::Cmyk(_) | PaintSpace::Gray => match alt_rewrite {
            Some(rewrite) => (
                PaintSpace::DeviceN,
                Some(Value::Array(vec![
                    Value::name(b"DeviceN"),
                    names.clone(),
                    rewrite,
                    function,
                ])),
            ),
            None => (PaintSpace::DeviceN, None),
        },
        PaintSpace::Rgb(_) | PaintSpace::Lab(_) => {
            if name_count != 1 {
                report.losses.push(
                    "separation-alternate",
                    "a DeviceN colour space with an RGB alternate and more than one colorant was left unchanged",
                );
                return (PaintSpace::DeviceN, None);
            }
            match convert_tint_function(document, items.get(3), &alt_space, converter) {
                Some(new_function) => (
                    PaintSpace::DeviceN,
                    Some(Value::Array(vec![
                        Value::name(b"DeviceN"),
                        names.clone(),
                        Value::name(b"DeviceCMYK"),
                        new_function,
                    ])),
                ),
                None => {
                    report.losses.push(
                        "separation-alternate",
                        "a DeviceN colour space's RGB alternate tint transform couldn't be converted; the space was left unchanged",
                    );
                    (PaintSpace::DeviceN, None)
                }
            }
        }
        _ => (PaintSpace::DeviceN, None),
    }
}

/// Sample a one-input tint function into a Type 0 sampled function whose
/// outputs are destination CMYK.
fn convert_tint_function(
    document: &mut Document,
    function: Option<&Value>,
    alt_space: &PaintSpace,
    converter: &CmykConverter,
) -> Option<Value> {
    let parsed = parse_function(document, function?, 0)?;
    if parsed.inputs() != 1 {
        return None;
    }
    let domain = parsed.domain();
    let samples = 257usize;
    let mut bytes = Vec::with_capacity(samples * 8);
    for index in 0..samples {
        let t = domain[0] + (index as f64 / (samples - 1) as f64) * (domain[1] - domain[0]);
        let components = parsed.eval(t);
        let converted = convert_space_components(alt_space, &components, converter, None)?;
        for value in converted {
            let scaled = (value.clamp(0.0, 1.0) * 65535.0 + 0.5) as u16;
            bytes.extend_from_slice(&scaled.to_be_bytes());
        }
    }
    Some(sampled_cmyk_function_stream(document, domain, bytes))
}

#[derive(Clone)]
enum PdfFunction {
    Type2 {
        domain: [f64; 2],
        c0: Vec<f64>,
        c1: Vec<f64>,
        n: f64,
    },
    Type3 {
        domain: [f64; 2],
        bounds: Vec<f64>,
        encode: Vec<f64>,
        functions: Vec<PdfFunction>,
    },
}

impl PdfFunction {
    fn inputs(&self) -> usize {
        match self {
            PdfFunction::Type2 { .. } | PdfFunction::Type3 { .. } => 1,
        }
    }

    fn domain(&self) -> [f64; 2] {
        match self {
            PdfFunction::Type2 { domain, .. } | PdfFunction::Type3 { domain, .. } => *domain,
        }
    }

    fn eval(&self, t: f64) -> Vec<f64> {
        match self {
            PdfFunction::Type2 { domain, c0, c1, n } => {
                let span = domain[1] - domain[0];
                let x = if span.abs() > 1e-12 {
                    ((t - domain[0]) / span).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let p = if *n == 1.0 { x } else { x.powf(*n) };
                c0.iter()
                    .zip(c1.iter())
                    .map(|(a, b)| a + p * (b - a))
                    .collect()
            }
            PdfFunction::Type3 {
                domain,
                bounds,
                encode,
                functions,
            } => {
                let span = domain[1] - domain[0];
                let x = if span.abs() > 1e-12 {
                    ((t - domain[0]) / span).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let mut index = 0;
                for (i, bound) in bounds.iter().enumerate() {
                    let normalized = (bound - domain[0]) / span;
                    if x >= normalized {
                        index = i + 1;
                    }
                }
                let Some(function) = functions.get(index) else {
                    return Vec::new();
                };
                let sub = function.domain();
                let e = encode.get(index).copied().unwrap_or(0.0);
                let e2 = encode.get(index + 1).copied().unwrap_or(1.0);
                let t2 = sub[0] + (e + x * (e2 - e)).clamp(0.0, 1.0) * (sub[1] - sub[0]);
                function.eval(t2)
            }
        }
    }
}

fn parse_function(document: &Document, value: &Value, depth: usize) -> Option<PdfFunction> {
    if depth > 4 {
        return None;
    }
    let value = resolve(document, value)?;
    let dict = match value {
        Value::Dictionary(entries) => entries.clone(),
        Value::Stream { dict, .. } => dict.clone(),
        _ => return None,
    };
    let kind = dict_entry(&dict, b"FunctionType").and_then(integer_of)?;
    let domain = number_array(dict_entry(&dict, b"Domain"))?;
    if domain.len() != 2 {
        return None;
    }
    let domain = [domain[0], domain[1]];
    match kind {
        2 => {
            let c0 = number_array(dict_entry(&dict, b"C0")).unwrap_or_else(|| vec![0.0]);
            let c1 = number_array(dict_entry(&dict, b"C1")).unwrap_or_else(|| vec![1.0]);
            let n = number_array(dict_entry(&dict, b"N"))
                .and_then(|n| n.first().copied())
                .unwrap_or(1.0);
            Some(PdfFunction::Type2 { domain, c0, c1, n })
        }
        3 => {
            let bounds = number_array(dict_entry(&dict, b"Bounds"))?;
            let encode = number_array(dict_entry(&dict, b"Encode"))?;
            let functions = match dict_entry(&dict, b"Functions")? {
                Value::Array(items) => items
                    .iter()
                    .map(|item| parse_function(document, item, depth + 1))
                    .collect::<Option<Vec<_>>>()?,
                _ => return None,
            };
            Some(PdfFunction::Type3 {
                domain,
                bounds,
                encode,
                functions,
            })
        }
        _ => None,
    }
}

/// Build the Type 0 sampled-function stream object for 257 CMYK samples
/// over `domain` and return its reference.
fn sampled_cmyk_function_stream(
    document: &mut Document,
    domain: [f64; 2],
    bytes: Vec<u8>,
) -> Value {
    let samples = 257i64;
    let oid = next_oid(document);
    let stream = Value::Stream {
        dict: vec![
            (Value::name(b"FunctionType"), Value::Integer(0)),
            (
                Value::name(b"Domain"),
                Value::Array(vec![Value::Real(domain[0]), Value::Real(domain[1])]),
            ),
            (
                Value::name(b"Range"),
                Value::Array(vec![
                    Value::Real(0.0),
                    Value::Real(1.0),
                    Value::Real(0.0),
                    Value::Real(1.0),
                    Value::Real(0.0),
                    Value::Real(1.0),
                    Value::Real(0.0),
                    Value::Real(1.0),
                ]),
            ),
            (
                Value::name(b"Size"),
                Value::Array(vec![Value::Integer(samples)]),
            ),
            (Value::name(b"BitsPerSample"), Value::Integer(16)),
            (Value::name(b"Order"), Value::Integer(1)),
            (
                Value::name(b"Encode"),
                Value::Array(vec![Value::Integer(0), Value::Integer(samples - 1)]),
            ),
            (
                Value::name(b"Decode"),
                Value::Array(vec![
                    Value::Real(0.0),
                    Value::Real(1.0),
                    Value::Real(0.0),
                    Value::Real(1.0),
                    Value::Real(0.0),
                    Value::Real(1.0),
                    Value::Real(0.0),
                    Value::Real(1.0),
                ]),
            ),
        ],
        bytes,
    };
    document.insert(Object::indirect(stream, oid, 0));
    Value::Reference { oid, gen: 0 }
}

#[allow(clippy::too_many_arguments)]
fn sampled_space_function(
    document: &mut Document,
    function: &PdfFunction,
    space: &PaintSpace,
    converter: &CmykConverter,
    intent: Option<Intent>,
) -> Option<Value> {
    let domain = function.domain();
    let samples = 257usize;
    let mut bytes = Vec::with_capacity(samples * 8);
    for index in 0..samples {
        let t = domain[0] + (index as f64 / (samples - 1) as f64) * (domain[1] - domain[0]);
        let components = function.eval(t);
        let converted = convert_space_components(space, &components, converter, intent)?;
        for value in converted {
            let scaled = (value.clamp(0.0, 1.0) * 65535.0 + 0.5) as u16;
            bytes.extend_from_slice(&scaled.to_be_bytes());
        }
    }
    Some(sampled_cmyk_function_stream(document, domain, bytes))
}

/// Build the scope's original-space context and apply the resource colour
/// space rewrites to `resources_out`.
fn build_context(
    document: &mut Document,
    original: &Value,
    converter: &CmykConverter,
    report: &mut ColorConversionReport,
    resources_out: &mut Value,
    colour_space_snapshots: &mut HashMap<i64, Vec<(Value, Value)>>,
) -> Result<ScopeContext> {
    let mut context = ScopeContext::default();
    let cs_value = original.get(b"ColorSpace").cloned();
    let (mut cs_dict, indirect_oid) = match &cs_value {
        None => (Vec::new(), None),
        Some(value) => match resolve_owned(document, value) {
            Some(Value::Dictionary(entries)) => {
                let oid = match value {
                    Value::Reference { oid, .. } => Some(*oid),
                    _ => None,
                };
                (entries, oid)
            }
            _ => (Vec::new(), None),
        },
    };
    if let Some(oid) = indirect_oid {
        if let Some(snapshot) = colour_space_snapshots.get(&oid) {
            cs_dict = snapshot.clone();
        } else {
            colour_space_snapshots.insert(oid, cs_dict.clone());
        }
    }
    let original_entries = cs_dict.clone();
    // First the device defaults, so named entries can see them.
    for (key, slot) in [
        (&b"DefaultRGB"[..], 0u8),
        (&b"DefaultCMYK"[..], 1u8),
        (&b"DefaultGray"[..], 2u8),
    ] {
        if let Some((_, value)) = original_entries
            .iter()
            .find(|(k, _)| matches!(k, Value::Name(name) if name == key))
        {
            let (space, _) = parse_space(
                document,
                value,
                original_cs_resources(original),
                &context,
                converter,
                report,
                0,
            );
            match slot {
                0 => context.default_rgb = Some(space),
                1 => context.default_cmyk = Some(space),
                _ => {}
            }
        }
    }
    let mut changed = false;
    let mut rewritten: Vec<(Vec<u8>, Value)> = Vec::new();
    for (key, value) in &original_entries {
        let Value::Name(name) = key else { continue };
        match name.as_slice() {
            b"DefaultRGB" | b"DefaultCMYK" => {
                // The device defaults were source mappings; after conversion
                // every device colour carries destination numbers, so the
                // entries go.
                changed = true;
            }
            b"DefaultGray" => {
                if cs_value.is_some() {
                    report.losses.push(
                        "default-gray-dropped",
                        "a DefaultGray colour space resource was dropped; DeviceGray numbers were kept",
                    );
                }
                changed = true;
            }
            _ => {
                let (space, rewrite) = parse_space(
                    document,
                    value,
                    original_cs_resources(original),
                    &context,
                    converter,
                    report,
                    0,
                );
                context.spaces.insert(name.clone(), space);
                if let Some(new_value) = rewrite {
                    rewritten.push((name.clone(), new_value));
                    changed = true;
                    report.colour_spaces += 1;
                }
            }
        }
    }
    for (name, value) in rewritten {
        put(&mut cs_dict, &name, value);
    }
    if changed {
        cs_dict.retain(|(key, _)| match key {
            Value::Name(name) => !matches!(
                name.as_slice(),
                b"DefaultRGB" | b"DefaultCMYK" | b"DefaultGray"
            ),
            _ => true,
        });
        if let Some(oid) = indirect_oid {
            if let Some(object) = document.objects.get_mut(&oid) {
                object.value = Value::Dictionary(cs_dict);
            }
        } else if let Value::Dictionary(entries) = resources_out {
            put(entries, b"ColorSpace", Value::Dictionary(cs_dict));
        }
    }
    Ok(context)
}

fn original_cs_resources(original: &Value) -> Option<&Value> {
    Some(original)
}

// ---------------------------------------------------------------------------
// Sample-level colour conversion for images.
// ---------------------------------------------------------------------------

fn decode_array(decode: Option<&Value>, components: usize) -> Option<Vec<f64>> {
    let Value::Array(items) = decode? else {
        return None;
    };
    let values: Vec<f64> = items
        .iter()
        .filter_map(|value| match value {
            Value::Integer(n) => Some(*n as f64),
            Value::Real(n) => Some(*n),
            _ => None,
        })
        .collect();
    (values.len() >= components * 2).then(|| values[..components * 2].to_vec())
}

fn apply_decode_8(samples: &mut [u8], components: usize, decode: Option<&[f64]>) -> bool {
    let Some(decode) = decode else {
        return false;
    };
    let mut identity = true;
    for channel in 0..components {
        if (decode[channel * 2] - 0.0).abs() > 1e-9 || (decode[channel * 2 + 1] - 1.0).abs() > 1e-9
        {
            identity = false;
            break;
        }
    }
    if identity {
        return false;
    }
    for pixel in samples.chunks_exact_mut(components) {
        for (channel, value) in pixel.iter_mut().enumerate() {
            let norm = f64::from(*value) / 255.0;
            let d0 = decode[channel * 2];
            let d1 = decode[channel * 2 + 1];
            let mapped = (d0 + norm * (d1 - d0)).clamp(0.0, 1.0);
            *value = (mapped * 255.0 + 0.5) as u8;
        }
    }
    true
}

fn apply_decode_16(samples: &mut [u16], components: usize, decode: Option<&[f64]>) -> bool {
    let Some(decode) = decode else {
        return false;
    };
    let mut identity = true;
    for channel in 0..components {
        if (decode[channel * 2] - 0.0).abs() > 1e-9 || (decode[channel * 2 + 1] - 1.0).abs() > 1e-9
        {
            identity = false;
            break;
        }
    }
    if identity {
        return false;
    }
    for pixel in samples.chunks_exact_mut(components) {
        for (channel, value) in pixel.iter_mut().enumerate() {
            let norm = f64::from(*value) / 65535.0;
            let d0 = decode[channel * 2];
            let d1 = decode[channel * 2 + 1];
            let mapped = (d0 + norm * (d1 - d0)).clamp(0.0, 1.0);
            *value = (mapped * 65535.0 + 0.5) as u16;
        }
    }
    true
}

/// Convert raw samples in `space` to destination CMYK samples of the same
/// bit depth. Returns the new sample bytes and whether the space itself
/// became DeviceCMYK with the numbers kept.
#[allow(clippy::too_many_arguments)]
fn convert_samples(
    space: &PaintSpace,
    converter: &CmykConverter,
    raw: &[u8],
    components: usize,
    bits: u8,
    decode: Option<&[f64]>,
    intent: Option<Intent>,
) -> std::result::Result<Vec<u8>, String> {
    match space {
        PaintSpace::Rgb(profile) => {
            let transform = converter
                .rgb_transform_for(profile.as_ref(), intent)
                .ok_or_else(|| "no RGB transform into the destination".to_string())?;
            match bits {
                8 => {
                    if !raw.len().is_multiple_of(components) {
                        return Err("the RGB sample buffer is not whole pixels".into());
                    }
                    let mut input = raw.to_vec();
                    apply_decode_8(&mut input, components, decode);
                    let pixels = input.len() / components;
                    let mut out = vec![0u8; pixels * 4];
                    transform
                        .convert_u8(&input, components, &mut out, 4, false)
                        .map_err(|error| error.to_string())?;
                    Ok(out)
                }
                16 => {
                    let mut input: Vec<u16> = raw
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|b| u16::from_be_bytes([b[0], b[1]]))
                        .collect();
                    if !input.len().is_multiple_of(components) {
                        return Err("the RGB sample buffer is not whole pixels".into());
                    }
                    apply_decode_16(&mut input, components, decode);
                    let pixels = input.len() / components;
                    let mut out = vec![0u16; pixels * 4];
                    transform
                        .convert_u16(&input, components, &mut out, 4, false)
                        .map_err(|error| error.to_string())?;
                    Ok(out.iter().flat_map(|value| value.to_be_bytes()).collect())
                }
                other => Err(format!("unsupported RGB bit depth {other}")),
            }
        }
        PaintSpace::Cmyk(profile) => {
            let transform = converter.cmyk_transform_for(profile.as_ref(), intent);
            match bits {
                8 => {
                    let mut input = raw.to_vec();
                    apply_decode_8(&mut input, components, decode);
                    match transform {
                        Some(transform) => {
                            let pixels = input.len() / components;
                            let mut out = vec![0u8; pixels * 4];
                            transform
                                .convert_u8(&input, components, &mut out, 4, false)
                                .map_err(|error| error.to_string())?;
                            Ok(out)
                        }
                        None => Ok(input),
                    }
                }
                16 => {
                    let mut input: Vec<u16> = raw
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|b| u16::from_be_bytes([b[0], b[1]]))
                        .collect();
                    apply_decode_16(&mut input, components, decode);
                    match transform {
                        Some(transform) => {
                            let pixels = input.len() / components;
                            let mut out = vec![0u16; pixels * 4];
                            transform
                                .convert_u16(&input, components, &mut out, 4, false)
                                .map_err(|error| error.to_string())?;
                            Ok(out.iter().flat_map(|value| value.to_be_bytes()).collect())
                        }
                        None => Ok(input.iter().flat_map(|value| value.to_be_bytes()).collect()),
                    }
                }
                other => Err(format!("unsupported CMYK bit depth {other}")),
            }
        }
        PaintSpace::Lab(lab) => {
            let transform = converter
                .profile_transform(&lab.profile, intent)
                .ok_or_else(|| "no Lab transform into the destination".to_string())?;
            let pixels = match bits {
                8 => raw.len() / 3,
                16 => raw.len() / 6,
                other => return Err(format!("unsupported Lab bit depth {other}")),
            };
            let mut input = Vec::with_capacity(pixels * 3);
            for index in 0..pixels {
                let sample = |channel: usize| -> f64 {
                    match bits {
                        8 => f64::from(raw[index * 3 + channel]) / 255.0,
                        _ => {
                            let at = (index * 3 + channel) * 2;
                            f64::from(u16::from_be_bytes([raw[at], raw[at + 1]])) / 65535.0
                        }
                    }
                };
                let values: Vec<f64> = (0..3)
                    .map(|channel| {
                        let norm = sample(channel);
                        match decode {
                            Some(decode) => {
                                decode[channel * 2]
                                    + norm * (decode[channel * 2 + 1] - decode[channel * 2])
                            }
                            None => match channel {
                                0 => norm * 100.0,
                                1 => lab.range[0] + norm * (lab.range[1] - lab.range[0]),
                                _ => lab.range[2] + norm * (lab.range[3] - lab.range[2]),
                            },
                        }
                    })
                    .collect();
                let normalized = lab_normalized(lab, &values);
                input.extend_from_slice(&normalized);
            }
            let mut out = vec![0.0f32; pixels * 4];
            transform
                .convert_f32(&input, 3, &mut out, 4, false)
                .map_err(|error| error.to_string())?;
            match bits {
                8 => Ok(out
                    .iter()
                    .map(|v| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8)
                    .collect()),
                _ => {
                    let mut bytes = Vec::with_capacity(pixels * 8);
                    for value in out {
                        let scaled = (value.clamp(0.0, 1.0) * 65535.0 + 0.5) as u16;
                        bytes.extend_from_slice(&scaled.to_be_bytes());
                    }
                    Ok(bytes)
                }
            }
        }
        _ => Err("the colour space is not convertible to CMYK".into()),
    }
}

fn image_components(space: &PaintSpace) -> Option<usize> {
    base_components(space)
}

fn filter_name(dict: &[(Value, Value)]) -> Option<Vec<u8>> {
    match dict_entry(dict, b"Filter")? {
        Value::Name(name) => Some(name.clone()),
        Value::Array(items) => match items.first()? {
            Value::Name(name) => Some(name.clone()),
            _ => None,
        },
        _ => None,
    }
}

fn convert_image_xobject(
    document: &mut Document,
    converter: &CmykConverter,
    engine: &mut Engine,
    oid: i64,
    context: &ScopeContext,
) -> Result<()> {
    if !engine.seen_images.insert(oid) {
        return Ok(());
    }
    let Some((dict, bytes)) = stream_of(document, oid) else {
        return Ok(());
    };
    if !matches!(dict_entry(&dict, b"Subtype"), Some(Value::Name(n)) if n == b"Image") {
        return Ok(());
    }
    if dict_entry(&dict, b"ImageMask") == Some(&Value::Boolean(true)) {
        return Ok(());
    }
    // The image's colour space, resolved through the scope's original
    // colour space map when it is a resource name.
    let (space, space_rewrite) = match dict_entry(&dict, b"ColorSpace") {
        None => return Ok(()),
        Some(value) => match resolve_owned(document, value) {
            Some(Value::Name(name)) => {
                let space = match context.spaces.get(&name) {
                    Some(space) => space.clone(),
                    None => context.named(&name),
                };
                let rewrite = match &space {
                    PaintSpace::Rgb(_) | PaintSpace::Lab(_) => Some(Value::name(b"DeviceCMYK")),
                    PaintSpace::Cmyk(_) => Some(Value::name(b"DeviceCMYK")),
                    PaintSpace::Gray => None,
                    _ => None,
                };
                (space, rewrite)
            }
            Some(other) => {
                let defaults = ScopeContext {
                    default_rgb: context.default_rgb.clone(),
                    default_cmyk: context.default_cmyk.clone(),
                    spaces: context.spaces.clone(),
                };
                let (space, rewrite) = parse_space(
                    document,
                    &other,
                    None,
                    &defaults,
                    converter,
                    &mut engine.report,
                    0,
                );
                (space, rewrite)
            }
            None => return Ok(()),
        },
    };
    let width = dict_entry(&dict, b"Width")
        .and_then(integer_of)
        .unwrap_or(0);
    let height = dict_entry(&dict, b"Height")
        .and_then(integer_of)
        .unwrap_or(0);
    let bits = dict_entry(&dict, b"BitsPerComponent")
        .and_then(integer_of)
        .unwrap_or(8);
    let decode = decode_array(
        dict_entry(&dict, b"Decode"),
        image_components(&space).unwrap_or(1),
    );
    let width_u = width.max(0) as usize;
    let height_u = height.max(0) as usize;

    // Indexed palettes keep the sample indices and rewrite the lookup.
    let is_indexed = matches!(space, PaintSpace::Indexed)
        && matches!(
            dict_entry(&dict, b"ColorSpace").and_then(|v| resolve(document, v)),
            Some(Value::Array(items)) if matches!(items.first().and_then(|v| resolve(document, v)), Some(Value::Name(n)) if n == b"Indexed" || n == b"I")
        );
    if is_indexed {
        let Some(Value::Array(items)) =
            dict_entry(&dict, b"ColorSpace").and_then(|v| resolve(document, v))
        else {
            return Ok(());
        };
        let items: Vec<Value> = items.to_vec();
        let Some(hival) = items.get(2).and_then(integer_of) else {
            return Ok(());
        };
        let Some(lookup) = items.get(3).and_then(indexed_lookup_bytes) else {
            return Ok(());
        };
        let Some(base_value) = items.get(1) else {
            return Ok(());
        };
        let (base, base_rewrite) = parse_space(
            document,
            base_value,
            None,
            context,
            converter,
            &mut engine.report,
            0,
        );
        let Some(components) = base_components(&base) else {
            // Palette over an allowed ink space: keep.
            return Ok(());
        };
        let entries = (hival.max(0) as usize + 1).min(lookup.len() / components.max(1));
        let new_lookup = if matches!(base, PaintSpace::Rgb(_) | PaintSpace::Lab(_)) {
            let mut out = Vec::with_capacity(entries * 4);
            for index in 0..entries {
                let components_f: Vec<f64> = if let PaintSpace::Lab(lab) = &base {
                    lab_components_from_samples(
                        lab,
                        &lookup[index * components..(index + 1) * components],
                    )
                } else {
                    lookup[index * components..(index + 1) * components]
                        .iter()
                        .map(|v| f64::from(*v) / 255.0)
                        .collect()
                };
                match convert_space_components(&base, &components_f, converter, None) {
                    Some(cmyk) => out
                        .extend_from_slice(&cmyk.map(|v| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8)),
                    None => {
                        engine.loss(
                            "image-palette",
                            format!(
                                "an Indexed image (object {oid}) palette couldn't be converted"
                            ),
                        );
                        return Ok(());
                    }
                }
            }
            out
        } else if let PaintSpace::Cmyk(profile) = &base {
            match converter.cmyk_transform_for(profile.as_ref(), None) {
                Some(transform) => {
                    let mut out = vec![0u8; entries * 4];
                    let _ = transform.convert_u8(&lookup[..entries * 4], 4, &mut out, 4, false);
                    out
                }
                None => {
                    if profile.is_some() {
                        engine.loss(
                            "colour-profile-dropped",
                            "an Indexed ICCBased CMYK palette was rewritten to DeviceCMYK with its numbers kept",
                        );
                    }
                    lookup.clone()
                }
            }
        } else {
            lookup.clone()
        };
        let base_value = if matches!(base, PaintSpace::Rgb(_) | PaintSpace::Lab(_)) {
            Value::name(b"DeviceCMYK")
        } else if let Some(rewrite) = base_rewrite {
            rewrite
        } else if matches!(base, PaintSpace::Cmyk(_)) {
            Value::name(b"DeviceCMYK")
        } else {
            Value::name(b"DeviceGray")
        };
        let new_space = Value::Array(vec![
            Value::name(b"Indexed"),
            base_value,
            Value::Integer(hival),
            Value::HexString(new_lookup),
        ]);
        let mut new_dict = dict;
        put(&mut new_dict, b"ColorSpace", new_space);
        set_stream(document, oid, new_dict, bytes);
        engine.report.images += 1;
        return Ok(());
    }

    // A gray image keeps its numbers; drop an ICCBased/CalGray wrapper.
    if matches!(space, PaintSpace::Gray) {
        if let Some(rewrite) = space_rewrite {
            let mut new_dict = dict;
            put(&mut new_dict, b"ColorSpace", rewrite);
            set_stream(document, oid, new_dict, bytes);
            engine.report.images += 1;
        }
        return Ok(());
    }

    // Separation/DeviceN/Pattern: only the space rewrite applies.
    if matches!(
        space,
        PaintSpace::Separation | PaintSpace::DeviceN | PaintSpace::Pattern
    ) {
        if let Some(rewrite) = space_rewrite {
            let mut new_dict = dict;
            put(&mut new_dict, b"ColorSpace", rewrite);
            set_stream(document, oid, new_dict, bytes);
            engine.report.images += 1;
        }
        return Ok(());
    }

    let Some(components) = image_components(&space) else {
        return Ok(());
    };
    if !matches!(bits, 8 | 16) {
        engine.loss(
            "image-bits",
            format!("image object {oid} has {bits} bits per component; only 8 and 16 convert"),
        );
        return Ok(());
    }
    // Decode the samples (JPEG or the stream's filter chain).
    let filter = filter_name(&dict);
    let raw = if filter.as_deref() == Some(b"DCTDecode") || filter.as_deref() == Some(b"DCT") {
        match eikopixel_jpeg::decode(&bytes) {
            Ok((surface, _loss)) => {
                let expected_components = surface_components(&surface);
                if expected_components != components {
                    engine.loss(
                        "image-decode",
                        format!(
                            "image object {oid}: the JPEG's {expected_components} components don't match its {components}-component colour space"
                        ),
                    );
                    return Ok(());
                }
                match surface_raw_samples(&surface, bits) {
                    Some(samples) => samples,
                    None => {
                        engine.loss(
                            "image-decode",
                            format!(
                                "image object {oid}: the JPEG surface layout can't be converted"
                            ),
                        );
                        return Ok(());
                    }
                }
            }
            Err(error) => {
                engine.loss(
                    "image-decode",
                    format!("image object {oid}: the JPEG couldn't be decoded: {error}"),
                );
                return Ok(());
            }
        }
    } else {
        match filters::decode_stream(&dict, &bytes) {
            Ok(data) => data,
            Err(error) => {
                engine.loss(
                    "image-decode",
                    format!("image object {oid}: samples couldn't be decoded: {error}"),
                );
                return Ok(());
            }
        }
    };
    let expected_len = width_u
        .saturating_mul(height_u)
        .saturating_mul(components)
        .saturating_mul(bits as usize / 8);
    if raw.len() < expected_len {
        engine.loss(
            "image-decode",
            format!(
                "image object {oid}: {} sample bytes is short of the {expected_len} the dimensions need",
                raw.len()
            ),
        );
        return Ok(());
    }
    let raw = &raw[..expected_len];
    match convert_samples(
        &space,
        converter,
        raw,
        components,
        bits as u8,
        decode.as_deref(),
        Some(converter.image_options().intent),
    ) {
        Ok(converted) => {
            let compressed = match deflate(&converted) {
                Ok(data) => data,
                Err(error) => {
                    engine.loss("image-encode", format!("image object {oid}: {error}"));
                    return Ok(());
                }
            };
            let smask = dict_entry(&dict, b"SMask").cloned();
            let mask = dict_entry(&dict, b"Mask").cloned();
            let mut new_dict: Vec<(Value, Value)> = dict
                .into_iter()
                .filter(|(key, _)| {
                    !matches!(
                        key,
                        Value::Name(name)
                            if matches!(
                                name.as_slice(),
                                b"ColorSpace"
                                    | b"Filter"
                                    | b"DecodeParms"
                                    | b"Decode"
                                    | b"Length"
                                    | b"SMask"
                                    | b"Mask"
                            )
                    )
                })
                .collect();
            new_dict.push((Value::name(b"ColorSpace"), Value::name(b"DeviceCMYK")));
            new_dict.push((Value::name(b"BitsPerComponent"), Value::Integer(bits)));
            new_dict.push((Value::name(b"Filter"), Value::name(b"FlateDecode")));
            // Keep the alpha mask if the caller kept it (SMask handling is
            // the flattening pass's job).
            if let Some(smask) = smask {
                new_dict.push((Value::name(b"SMask"), smask));
            }
            if let Some(mask) = mask {
                new_dict.push((Value::name(b"Mask"), mask));
            }
            set_stream(document, oid, new_dict, compressed);
            engine.report.images += 1;
        }
        Err(error) => {
            // A CMYK image whose numbers are kept only needs its ICCBased
            // space rewritten to DeviceCMYK.
            if let PaintSpace::Cmyk(profile) = &space {
                if converter
                    .cmyk_transform_for(profile.as_ref(), None)
                    .is_none()
                {
                    if profile.is_some() {
                        engine.loss(
                            "colour-profile-dropped",
                            format!(
                                "image object {oid}: its ICCBased CMYK profile was dropped and its numbers kept"
                            ),
                        );
                    }
                    let mut new_dict = dict;
                    put(&mut new_dict, b"ColorSpace", Value::name(b"DeviceCMYK"));
                    set_stream(document, oid, new_dict, bytes);
                    engine.report.images += 1;
                    return Ok(());
                }
            }
            engine.loss(
                "image-convert",
                format!("image object {oid} couldn't be converted: {error}"),
            );
        }
    }
    Ok(())
}

fn surface_components(surface: &eikopixel::Surface) -> usize {
    use eikopixel::ColorType;
    match surface.color_type {
        ColorType::Gray8 | ColorType::Gray16 | ColorType::GrayAlpha8 | ColorType::GrayAlpha16 => 1,
        ColorType::Cmyk8 => 4,
        _ => 3,
    }
}

fn surface_raw_samples(surface: &eikopixel::Surface, bits: i64) -> Option<Vec<u8>> {
    use eikopixel::ColorType;
    match (surface.color_type, bits) {
        (ColorType::Rgb8, 8) => surface.rgb8_pixels().ok().map(|p| p.to_vec()),
        (ColorType::Gray8, 8) => surface.gray8_pixels().ok().map(|p| p.to_vec()),
        (ColorType::Cmyk8, 8) => surface.cmyk8_pixels().ok().map(|p| p.to_vec()),
        (ColorType::Rgb16, 16) => surface.rgb16_pixels().ok().map(|p| p.to_vec()),
        (ColorType::Gray16, 16) => surface.gray16_pixels().ok().map(|p| p.to_vec()),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Shadings.
// ---------------------------------------------------------------------------

fn convert_shading_value(
    document: &mut Document,
    converter: &CmykConverter,
    engine: &mut Engine,
    value: &mut Value,
    context: &ScopeContext,
) -> Result<()> {
    let oid = match value {
        Value::Reference { oid, .. } => Some(*oid),
        _ => None,
    };
    if let Some(oid) = oid {
        if !engine.seen_shadings.insert(oid) {
            return Ok(());
        }
        let Some(mut inner) = document.object(oid, 0).map(|o| o.value.clone()) else {
            return Ok(());
        };
        convert_shading_dict(document, converter, engine, &mut inner, context)?;
        if let Some(object) = document.objects.get_mut(&oid) {
            object.value = inner;
        }
    } else {
        convert_shading_dict(document, converter, engine, value, context)?;
    }
    Ok(())
}

fn convert_shading_dict(
    document: &mut Document,
    converter: &CmykConverter,
    engine: &mut Engine,
    shading: &mut Value,
    context: &ScopeContext,
) -> Result<()> {
    let entries = match shading {
        Value::Dictionary(entries) => entries,
        Value::Stream { dict, .. } => dict,
        _ => return Ok(()),
    };
    let Some(color_space) = dict_entry(entries, b"ColorSpace").cloned() else {
        return Ok(());
    };
    let defaults = ScopeContext {
        default_rgb: context.default_rgb.clone(),
        default_cmyk: context.default_cmyk.clone(),
        spaces: context.spaces.clone(),
    };
    let (space, rewrite) = parse_space(
        document,
        &color_space,
        None,
        &defaults,
        converter,
        &mut engine.report,
        0,
    );
    let needs_function_conversion = match &space {
        PaintSpace::Rgb(_) | PaintSpace::Lab(_) => true,
        PaintSpace::Cmyk(profile) => converter
            .cmyk_transform_for(profile.as_ref(), None)
            .is_some(),
        _ => false,
    };
    if needs_function_conversion {
        let function = dict_entry(entries, b"Function").cloned();
        let parsed = function
            .as_ref()
            .and_then(|f| parse_function(document, f, 0));
        if let Some(parsed) = parsed {
            if let Some(new_function) =
                sampled_space_function(document, &parsed, &space, converter, None)
            {
                put(entries, b"ColorSpace", Value::name(b"DeviceCMYK"));
                put(entries, b"Function", new_function);
                engine.report.shadings += 1;
                return Ok(());
            }
        }
        engine.loss(
            "shading-function",
            "a gradient's colour function couldn't be converted; the shading was left unchanged",
        );
        return Ok(());
    }
    if let Some(rewrite) = rewrite {
        put(entries, b"ColorSpace", rewrite);
        engine.report.shadings += 1;
    } else if matches!(space, PaintSpace::Cmyk(Some(_))) {
        put(entries, b"ColorSpace", Value::name(b"DeviceCMYK"));
        engine.report.shadings += 1;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Content-stream rewriting.
// ---------------------------------------------------------------------------

struct RewriteStats {
    operators: usize,
    inline_images: usize,
    changed: bool,
}

fn rewrite_operations(
    items: &[ContentItem],
    context: &ScopeContext,
    converter: &CmykConverter,
) -> (Vec<ContentItem>, RewriteStats) {
    let mut stats = RewriteStats {
        operators: 0,
        inline_images: 0,
        changed: false,
    };
    // The initial colour space is DeviceGray for both fill and stroke.
    let mut fill = PaintSpace::Gray;
    let mut stroke = PaintSpace::Gray;
    let mut stack: Vec<(PaintSpace, PaintSpace)> = Vec::new();
    let mut output: Vec<ContentItem> = Vec::with_capacity(items.len());

    for item in items {
        let mut item = item.clone();
        if let ContentItem::InlineImage(image) = &item {
            if let Some(new_image) =
                rewrite_inline_image(image, context, converter, &mut stats.inline_images)
            {
                item = ContentItem::InlineImage(new_image);
                stats.changed = true;
            }
            output.push(item);
            continue;
        }
        let ContentItem::Operator(operation) = &mut item else {
            output.push(item);
            continue;
        };
        let op = operation.operator.clone();
        let operands = operation.operands.clone();
        match op.as_slice() {
            b"q" => stack.push((fill.clone(), stroke.clone())),
            b"Q" => {
                if let Some((f, s)) = stack.pop() {
                    fill = f;
                    stroke = s;
                }
            }
            b"rg" => {
                let source = context.default_rgb.clone().unwrap_or(PaintSpace::Rgb(None));
                if let Some(values) = numeric_operands(&operands) {
                    if values.len() == 3 {
                        if let Some(cmyk) =
                            convert_space_components(&source, &values, converter, None)
                        {
                            operation.operator = b"k".to_vec();
                            operation.operands = cmyk_operands(cmyk);
                            stats.operators += 1;
                            stats.changed = true;
                        }
                    }
                }
                // The authored colour space stays the source for any
                // following `sc`/`scn` operands.
                fill = source;
            }
            b"RG" => {
                let source = context.default_rgb.clone().unwrap_or(PaintSpace::Rgb(None));
                if let Some(values) = numeric_operands(&operands) {
                    if values.len() == 3 {
                        if let Some(cmyk) =
                            convert_space_components(&source, &values, converter, None)
                        {
                            operation.operator = b"K".to_vec();
                            operation.operands = cmyk_operands(cmyk);
                            stats.operators += 1;
                            stats.changed = true;
                        }
                    }
                }
                stroke = source;
            }
            b"g" => fill = PaintSpace::Gray,
            b"G" => stroke = PaintSpace::Gray,
            b"k" => {
                let source = context
                    .default_cmyk
                    .clone()
                    .unwrap_or(PaintSpace::Cmyk(None));
                if let Some(values) = numeric_operands(&operands) {
                    if values.len() == 4 {
                        if let Some(cmyk) =
                            convert_space_components(&source, &values, converter, None)
                        {
                            operation.operands = cmyk_operands(cmyk);
                            stats.operators += 1;
                            stats.changed = true;
                        }
                    }
                }
                fill = source;
            }
            b"K" => {
                let source = context
                    .default_cmyk
                    .clone()
                    .unwrap_or(PaintSpace::Cmyk(None));
                if let Some(values) = numeric_operands(&operands) {
                    if values.len() == 4 {
                        if let Some(cmyk) =
                            convert_space_components(&source, &values, converter, None)
                        {
                            operation.operands = cmyk_operands(cmyk);
                            stats.operators += 1;
                            stats.changed = true;
                        }
                    }
                }
                stroke = source;
            }
            b"cs" | b"CS" => {
                let Some(Value::Name(name)) = operands.first() else {
                    output.push(item);
                    continue;
                };
                let space = context.named(name);
                let rewritten_name = match name.as_slice() {
                    b"DeviceRGB" => Some(b"DeviceCMYK".to_vec()),
                    b"RGB" => Some(b"CMYK".to_vec()),
                    _ => None,
                };
                if let Some(new_name) = rewritten_name {
                    operation.operands = vec![Value::Name(new_name.clone())];
                    // State stores the original (source) space; the emitted
                    // selector is the destination device space.
                    let _ = new_name;
                    stats.operators += 1;
                    stats.changed = true;
                }
                let _ = name;
                if op.as_slice() == b"cs" {
                    fill = space;
                } else {
                    stroke = space;
                }
            }
            b"sc" | b"scn" | b"SC" | b"SCN" => {
                if matches!(operands.last(), Some(Value::Name(_))) {
                    // A pattern colour: the pattern's content was converted.
                } else if let Some(values) = numeric_operands(&operands) {
                    let space = if matches!(op.as_slice(), b"sc" | b"scn") {
                        &fill
                    } else {
                        &stroke
                    };
                    if let Some(cmyk) = convert_space_components(space, &values, converter, None) {
                        operation.operands = cmyk_operands(cmyk);
                        stats.operators += 1;
                        stats.changed = true;
                    }
                }
            }
            _ => {}
        }
        output.push(item);
    }
    if stats.changed || stats.operators > 0 || stats.inline_images > 0 {
        stats.changed = true;
    }
    (output, stats)
}

fn rewrite_inline_image(
    image: &InlineImage,
    context: &ScopeContext,
    converter: &CmykConverter,
    count: &mut usize,
) -> Option<InlineImage> {
    let header_value = |key: &[u8]| {
        image
            .header
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, value)| value.clone())
    };
    let is_mask = header_value(b"ImageMask") == Some(Value::Boolean(true));
    if is_mask {
        return None;
    }
    let cs_value = header_value(b"ColorSpace")?;
    let space = match &cs_value {
        Value::Name(name) => context.named(name),
        Value::Array(items) => {
            // Only direct device names / simple arrays are resolved here.
            let first = items.first().and_then(|v| match v {
                Value::Name(n) => Some(n.as_slice()),
                _ => None,
            });
            match first {
                Some(b"DeviceRGB" | b"RGB") => {
                    context.default_rgb.clone().unwrap_or(PaintSpace::Rgb(None))
                }
                Some(b"DeviceCMYK" | b"CMYK") => context
                    .default_cmyk
                    .clone()
                    .unwrap_or(PaintSpace::Cmyk(None)),
                Some(b"DeviceGray" | b"G") => PaintSpace::Gray,
                _ => return None,
            }
        }
        _ => return None,
    };
    let needs = match &space {
        PaintSpace::Rgb(_) | PaintSpace::Lab(_) => true,
        PaintSpace::Cmyk(profile) => converter
            .cmyk_transform_for(profile.as_ref(), None)
            .is_some(),
        _ => false,
    };
    if !needs {
        return None;
    }
    let components = image_components(&space)?;
    let bits = header_value(b"BitsPerComponent")
        .and_then(|v| integer_of(&v))
        .unwrap_or(8);
    if !matches!(bits, 8 | 16) {
        return None;
    }
    let decode = decode_array(header_value(b"Decode").as_ref(), components);
    let filter = header_value(b"Filter");
    let raw = match &filter {
        None => image.data.clone(),
        Some(Value::Name(name)) if name == b"DCTDecode" || name == b"DCT" => {
            let (surface, _) = eikopixel_jpeg::decode(&image.data).ok()?;
            if surface_components(&surface) != components {
                return None;
            }
            surface_raw_samples(&surface, bits)?
        }
        Some(filter_value) => {
            let mut dict = vec![(Value::name(b"Filter"), filter_value.clone())];
            if let Some(parms) = header_value(b"DecodeParms") {
                dict.push((Value::name(b"DecodeParms"), parms));
            }
            match filters::decode_stream(&dict, &image.data) {
                Ok(data) => data,
                Err(_) => return None,
            }
        }
    };
    let converted = convert_samples(
        &space,
        converter,
        &raw,
        components,
        bits as u8,
        decode.as_deref(),
        Some(converter.image_options().intent),
    )
    .ok()?;
    let width = header_value(b"Width")?;
    let height = header_value(b"Height")?;
    let header = vec![
        (b"Width".to_vec(), width),
        (b"Height".to_vec(), height),
        (b"ColorSpace".to_vec(), Value::name(b"DeviceCMYK")),
        (b"BitsPerComponent".to_vec(), Value::Integer(bits)),
        (b"Filter".to_vec(), Value::name(b"ASCIIHexDecode")),
    ];
    *count += 1;
    Some(InlineImage {
        header,
        data: hex_encode(&converted),
    })
}

fn rewrite_stream_content_oid(
    document: &mut Document,
    converter: &CmykConverter,
    engine: &mut Engine,
    oid: i64,
    context: &ScopeContext,
) -> Result<bool> {
    if !engine.rewritten_streams.insert(oid) {
        return Ok(false);
    }
    let Some((dict, bytes)) = stream_of(document, oid) else {
        return Ok(false);
    };
    let decoded = match decode_content(&dict, &bytes) {
        Ok(data) => data,
        Err(error) => {
            engine.loss(
                "content-unreadable",
                format!("object {oid}: the content stream couldn't be decoded: {error}"),
            );
            return Ok(false);
        }
    };
    let items = match parse_content(&decoded) {
        Ok(items) => items,
        Err(error) => {
            engine.loss(
                "content-parse",
                format!("object {oid}: the content stream couldn't be parsed: {error}"),
            );
            return Ok(false);
        }
    };
    let (output, stats) = rewrite_operations(&items, context, converter);
    if !stats.changed {
        return Ok(false);
    }
    let serialized = serialize_content(&output);
    engine.report.operators += stats.operators;
    engine.report.images += stats.inline_images;
    let mut new_dict = dict;
    clear_filter_entries(&mut new_dict);
    set_stream(document, oid, new_dict, serialized);
    Ok(true)
}

fn rewrite_content_value(
    converter: &CmykConverter,
    engine: &mut Engine,
    value: &mut Value,
    context: &ScopeContext,
) -> Result<bool> {
    let Value::Stream { dict, bytes } = value else {
        return Ok(false);
    };
    let decoded = match decode_content(dict, bytes) {
        Ok(data) => data,
        Err(error) => {
            engine.loss(
                "content-unreadable",
                format!("a content stream couldn't be decoded: {error}"),
            );
            return Ok(false);
        }
    };
    let items = match parse_content(&decoded) {
        Ok(items) => items,
        Err(error) => {
            engine.loss(
                "content-parse",
                format!("a content stream couldn't be parsed: {error}"),
            );
            return Ok(false);
        }
    };
    let (output, stats) = rewrite_operations(&items, context, converter);
    if !stats.changed {
        return Ok(false);
    }
    let serialized = serialize_content(&output);
    engine.report.operators += stats.operators;
    engine.report.images += stats.inline_images;
    clear_filter_entries(dict);
    *bytes = serialized;
    Ok(true)
}

// ---------------------------------------------------------------------------
// Scope processing: resources, forms, patterns, soft masks, Type 3 fonts.
// ---------------------------------------------------------------------------

fn category_entries(
    document: &Document,
    resources: &Value,
    category: &[u8],
) -> Vec<(Vec<u8>, Value)> {
    let Some(category_value) = resources.get(category) else {
        return Vec::new();
    };
    let Some(resolved) = resolve(document, category_value) else {
        return Vec::new();
    };
    match resolved {
        Value::Dictionary(entries) => entries
            .iter()
            .filter_map(|(key, value)| match key {
                Value::Name(name) => Some((name.clone(), value.clone())),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn update_category_entry(
    document: &mut Document,
    resources: &mut Value,
    category: &[u8],
    name: &[u8],
    value: Value,
) {
    let Value::Dictionary(entries) = resources else {
        return;
    };
    if let Some(index) = entries
        .iter()
        .position(|(k, _)| matches!(k, Value::Name(n) if n == category))
    {
        match &mut entries[index].1 {
            Value::Dictionary(category_entries) => {
                put(category_entries, name, value);
            }
            Value::Reference { oid, .. } => {
                let oid = *oid;
                if let Some(object) = document.objects.get_mut(&oid) {
                    if let Value::Dictionary(category_entries) = &mut object.value {
                        put(category_entries, name, value);
                    }
                }
            }
            _ => {}
        }
    }
}

fn process_scope(
    document: &mut Document,
    converter: &CmykConverter,
    engine: &mut Engine,
    scope: ScopeId,
    depth: usize,
) -> Result<ScopeContext> {
    if let Some(context) = engine.scope_contexts.get(&scope) {
        return Ok(context.clone());
    }
    if depth >= MAX_DEPTH {
        return Err(depth_limit());
    }
    if !engine.active_scopes.insert(scope) {
        return Ok(ScopeContext::default());
    }
    let mut resources = read_scope(document, scope).unwrap_or_else(|| Value::Dictionary(vec![]));
    let result = process_resources_value(
        document,
        converter,
        engine,
        Some(scope),
        &mut resources,
        depth,
    );
    engine.active_scopes.remove(&scope);
    let context = result?;
    write_scope(document, scope, resources);
    engine.scope_contexts.insert(scope, context.clone());
    Ok(context)
}

fn process_resources_value(
    document: &mut Document,
    converter: &CmykConverter,
    engine: &mut Engine,
    owner_scope: Option<ScopeId>,
    resources: &mut Value,
    depth: usize,
) -> Result<ScopeContext> {
    if depth >= MAX_DEPTH {
        return Err(depth_limit());
    }
    if !matches!(resources, Value::Dictionary(_)) {
        return Ok(ScopeContext::default());
    }
    let original = resources.clone();
    let context = build_context(
        document,
        &original,
        converter,
        &mut engine.report,
        resources,
        &mut engine.colour_space_snapshots,
    )?;

    // XObject forms and images.
    let xobjects = category_entries(document, resources, b"XObject");
    for (name, raw) in xobjects {
        let Some(value) = resolve_owned(document, &raw) else {
            continue;
        };
        let subtype = dict_entry(
            match &value {
                Value::Dictionary(entries) => entries,
                Value::Stream { dict, .. } => dict,
                _ => continue,
            },
            b"Subtype",
        );
        match subtype {
            Some(Value::Name(subtype)) if subtype == b"Image" => {
                if let Value::Reference { oid, .. } = raw {
                    convert_image_xobject(document, converter, engine, oid, &context)?;
                }
            }
            Some(Value::Name(subtype)) if subtype == b"Form" => {
                process_form_reference(
                    document,
                    converter,
                    engine,
                    &raw,
                    &context,
                    owner_scope,
                    resources,
                    Some(&name),
                    depth + 1,
                )?;
            }
            _ => {}
        }
    }

    // Soft-mask forms of ExtGState dictionaries.
    let extgstates = category_entries(document, resources, b"ExtGState");
    for (_, raw) in extgstates {
        let Some(gs) = resolve_owned(document, &raw) else {
            continue;
        };
        let Some(smask) = gs.get(b"SMask").and_then(|v| resolve_owned(document, v)) else {
            continue;
        };
        if let Some(form_raw) = smask.get(b"G") {
            process_form_reference(
                document,
                converter,
                engine,
                form_raw,
                &context,
                owner_scope,
                resources,
                None,
                depth + 1,
            )?;
        }
    }

    // Patterns.
    let patterns = category_entries(document, resources, b"Pattern");
    for (name, raw) in patterns {
        let Some(value) = resolve_owned(document, &raw) else {
            continue;
        };
        let updated = match value {
            Value::Stream { .. } => {
                if let Value::Reference { oid, .. } = raw {
                    process_pattern_oid(
                        document,
                        converter,
                        engine,
                        oid,
                        &context,
                        owner_scope,
                        depth + 1,
                    )?;
                }
                None
            }
            Value::Dictionary(mut entries) => {
                let changed = if let Some(shading) = dict_entry(&entries, b"Shading").cloned() {
                    let before = engine.report.shadings;
                    let mut shading = shading;
                    convert_shading_value(document, converter, engine, &mut shading, &context)?;
                    if engine.report.shadings != before {
                        put(&mut entries, b"Shading", shading);
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };
                changed.then_some(Value::Dictionary(entries))
            }
            _ => None,
        };
        if let Some(new_value) = updated {
            if matches!(raw, Value::Reference { .. }) {
                if let Value::Reference { oid, .. } = raw {
                    if let Some(object) = document.objects.get_mut(&oid) {
                        object.value = new_value;
                    }
                }
            } else {
                update_category_entry(document, resources, b"Pattern", &name, new_value);
            }
        }
    }

    // Shadings.
    let shadings = category_entries(document, resources, b"Shading");
    for (name, raw) in shadings {
        let mut raw = raw;
        convert_shading_value(document, converter, engine, &mut raw, &context)?;
        // convert_shading_value mutates objects in place; direct dicts are
        // handled by the dictionary branch.
        if !matches!(raw, Value::Reference { .. }) {
            update_category_entry(document, resources, b"Shading", &name, raw);
        }
    }

    // Type 3 fonts.
    let fonts = category_entries(document, resources, b"Font");
    for (name, raw) in fonts {
        let Some(value) = resolve_owned(document, &raw) else {
            continue;
        };
        let is_type3 = matches!(
            value.get(b"Subtype"),
            Some(Value::Name(subtype)) if subtype == b"Type3"
        );
        if !is_type3 {
            continue;
        }
        match raw {
            Value::Reference { oid, .. } => {
                if engine.seen_fonts.insert(oid) {
                    let Some(mut font) = document.object(oid, 0).map(|o| o.value.clone()) else {
                        continue;
                    };
                    process_font_dict(document, converter, engine, &mut font, &context, depth + 1)?;
                    if let Some(object) = document.objects.get_mut(&oid) {
                        object.value = font;
                    }
                }
            }
            _ => {
                let mut font = value;
                process_font_dict(document, converter, engine, &mut font, &context, depth + 1)?;
                update_category_entry(document, resources, b"Font", &name, font);
            }
        }
    }
    Ok(context)
}

#[allow(clippy::too_many_arguments)]
fn process_form_reference(
    document: &mut Document,
    converter: &CmykConverter,
    engine: &mut Engine,
    raw: &Value,
    parent_ctx: &ScopeContext,
    parent_scope: Option<ScopeId>,
    parent_resources: &mut Value,
    entry_name: Option<&[u8]>,
    depth: usize,
) -> Result<()> {
    let Value::Reference { oid, .. } = raw else {
        return Ok(());
    };
    let oid = *oid;
    let own_scope = scope_of_owner(document, oid);
    match own_scope {
        Some(scope) => {
            if engine.form_effective.insert(oid, Some(scope)).is_some() {
                return Ok(());
            }
            let ctx = process_scope(document, converter, engine, scope, depth)?;
            rewrite_stream_content_oid(document, converter, engine, oid, &ctx)?;
            rewrite_form_group(document, oid, converter, engine)?;
        }
        None => {
            let effective = parent_scope;
            match engine.form_effective.get(&oid) {
                None => {
                    engine.form_effective.insert(oid, effective);
                    rewrite_stream_content_oid(document, converter, engine, oid, parent_ctx)?;
                    rewrite_form_group(document, oid, converter, engine)?;
                }
                Some(existing) if *existing == effective => {}
                Some(_) => {
                    // A resource-less form used from a second scope: clone
                    // it for this scope when its entry lives in this
                    // scope's own XObject dictionary.
                    let cloned = entry_name.is_some_and(|name| {
                        clone_form_entry(document, parent_resources, name, oid)
                    });
                    if cloned {
                        // The freshly cloned object is the last one added.
                        let clone_oid = next_oid(document) - 1;
                        engine.form_effective.insert(clone_oid, effective);
                        rewrite_stream_content_oid(
                            document, converter, engine, clone_oid, parent_ctx,
                        )?;
                        rewrite_form_group(document, clone_oid, converter, engine)?;
                    } else {
                        engine.loss(
                            "shared-form-context",
                            format!(
                                "form XObject {oid} shares inherited resources across scopes with different colour spaces; it was left unchanged"
                            ),
                        );
                    }
                }
            }
        }
    }
    Ok(())
}

fn clone_form_entry(
    document: &mut Document,
    resources: &mut Value,
    name: &[u8],
    original_oid: i64,
) -> bool {
    // Only clone into this scope's own inline `/XObject` dictionary; an
    // indirect one is shared and must not be changed per caller.
    let inline_xobjects = matches!(
        resources,
        Value::Dictionary(entries)
            if matches!(
                dict_entry(entries, b"XObject"),
                Some(Value::Dictionary(_))
            )
    );
    if !inline_xobjects {
        return false;
    }
    let Some((dict, bytes)) = stream_of(document, original_oid) else {
        return false;
    };
    let oid = next_oid(document);
    document.insert(Object::indirect(Value::Stream { dict, bytes }, oid, 0));
    update_category_entry(
        document,
        resources,
        b"XObject",
        name,
        Value::Reference { oid, gen: 0 },
    );
    true
}

fn rewrite_form_group(
    document: &mut Document,
    oid: i64,
    converter: &CmykConverter,
    engine: &mut Engine,
) -> Result<()> {
    let Some((mut dict, bytes)) = stream_of(document, oid) else {
        return Ok(());
    };
    if let Some(group) = dict_entry(&dict, b"Group").cloned() {
        if let Some(new_group) = convert_group_space(document, &group, converter, engine) {
            put(&mut dict, b"Group", new_group);
            set_stream(document, oid, dict, bytes);
        }
    }
    Ok(())
}

fn convert_group_space(
    document: &mut Document,
    group: &Value,
    converter: &CmykConverter,
    engine: &mut Engine,
) -> Option<Value> {
    let Value::Dictionary(mut entries) = resolve_owned(document, group)? else {
        return None;
    };
    let is_transparency = matches!(
        dict_entry(&entries, b"S"),
        Some(Value::Name(name)) if name == b"Transparency"
    );
    if !is_transparency {
        return None;
    }
    let cs = dict_entry(&entries, b"CS")?.clone();
    let cs_resolved = resolve_owned(document, &cs)?;
    let is_rgb = match &cs_resolved {
        Value::Name(name) => name.as_slice() == b"DeviceRGB" || name.as_slice() == b"RGB",
        Value::Array(items) => matches!(
            items.first().and_then(|v| match v {
                Value::Name(n) => Some(n.as_slice()),
                _ => None,
            }),
            Some(b"ICCBased" | b"I" | b"CalRGB" | b"Lab")
        ),
        _ => false,
    };
    if !is_rgb {
        return None;
    }
    let _ = converter;
    put(&mut entries, b"CS", Value::name(b"DeviceCMYK"));
    engine.loss(
        "blend-space-converted",
        "a transparency group's RGB blending colour space was converted to DeviceCMYK",
    );
    Some(Value::Dictionary(entries))
}

fn process_pattern_oid(
    document: &mut Document,
    converter: &CmykConverter,
    engine: &mut Engine,
    oid: i64,
    parent_ctx: &ScopeContext,
    parent_scope: Option<ScopeId>,
    depth: usize,
) -> Result<()> {
    let own_scope = scope_of_owner(document, oid);
    match own_scope {
        Some(scope) => {
            if engine.pattern_effective.insert(oid, Some(scope)).is_some() {
                return Ok(());
            }
            let ctx = process_scope(document, converter, engine, scope, depth)?;
            rewrite_stream_content_oid(document, converter, engine, oid, &ctx)?;
        }
        None => match engine.pattern_effective.get(&oid) {
            None => {
                engine.pattern_effective.insert(oid, parent_scope);
                rewrite_stream_content_oid(document, converter, engine, oid, parent_ctx)?;
            }
            Some(existing) if *existing == parent_scope => {}
            Some(_) => {
                engine.loss(
                    "shared-form-context",
                    format!(
                        "tiling pattern {oid} shares inherited resources across scopes with different colour spaces; it was left unchanged"
                    ),
                );
            }
        },
    }
    Ok(())
}

fn process_font_dict(
    document: &mut Document,
    converter: &CmykConverter,
    engine: &mut Engine,
    font: &mut Value,
    parent_ctx: &ScopeContext,
    depth: usize,
) -> Result<()> {
    if depth >= MAX_DEPTH {
        return Err(depth_limit());
    }
    let Value::Dictionary(entries) = font else {
        return Ok(());
    };
    let resources_index = entries
        .iter()
        .position(|(k, _)| matches!(k, Value::Name(n) if n == b"Resources"));
    let context = match resources_index {
        None => parent_ctx.clone(),
        Some(index) => match &mut entries[index].1 {
            Value::Reference { oid, .. } => {
                let oid = *oid;
                process_scope(
                    document,
                    converter,
                    engine,
                    ScopeId::Resources(oid),
                    depth + 1,
                )?
            }
            value @ Value::Dictionary(_) => {
                let inline = engine.inline_scope();
                let mut resources = value.clone();
                let ctx = process_resources_value(
                    document,
                    converter,
                    engine,
                    Some(inline),
                    &mut resources,
                    depth + 1,
                )?;
                *value = resources;
                ctx
            }
            _ => parent_ctx.clone(),
        },
    };
    // The character procedures draw in the font's resources.
    let charprocs = dict_entry(entries, b"CharProcs").cloned();
    if let Some(charprocs) = charprocs {
        let Some(Value::Dictionary(procs)) = resolve_owned(document, &charprocs) else {
            return Ok(());
        };
        let mut glyphs: Vec<(Vec<u8>, Value)> = procs
            .iter()
            .filter_map(|(key, value)| match key {
                Value::Name(name) => Some((name.clone(), value.clone())),
                _ => None,
            })
            .collect();
        let mut changed = false;
        for (_, glyph) in glyphs.iter_mut() {
            match glyph {
                Value::Reference { oid, .. } => {
                    if rewrite_stream_content_oid(document, converter, engine, *oid, &context)? {
                        changed = true;
                    }
                }
                Value::Stream { .. } => {
                    if rewrite_content_value(converter, engine, glyph, &context)? {
                        changed = true;
                    }
                }
                _ => {}
            }
        }
        let _ = changed;
    }
    Ok(())
}

fn rewrite_page_content(
    document: &mut Document,
    converter: &CmykConverter,
    engine: &mut Engine,
    page_oid: i64,
    context: &ScopeContext,
) -> Result<()> {
    let page_index = document
        .pages()
        .iter()
        .position(|page| page.oid() == Some(page_oid));
    let Some(index) = page_index else {
        return Ok(());
    };
    let bytes = match document
        .page(index)
        .and_then(|page| page.content_bytes().ok())
    {
        Some(bytes) => bytes,
        None => {
            engine.loss(
                "content-unreadable",
                format!("page {page_oid}: the content stream couldn't be decoded"),
            );
            return Ok(());
        }
    };
    let items = match parse_content(&bytes) {
        Ok(items) => items,
        Err(error) => {
            engine.loss(
                "content-parse",
                format!("page {page_oid}: the content stream couldn't be parsed: {error}"),
            );
            return Ok(());
        }
    };
    let (output, stats) = rewrite_operations(&items, context, converter);
    if !stats.changed {
        return Ok(());
    }
    let serialized = serialize_content(&output);
    engine.report.operators += stats.operators;
    engine.report.images += stats.inline_images;
    // Reuse a single content stream object when there is one; otherwise add
    // a single new stream holding the concatenated, rewritten content.
    let contents = document
        .page(index)
        .and_then(|page| page.dict().get(b"Contents").cloned());
    let single_oid = match &contents {
        Some(Value::Reference { oid, .. }) => match document.object(*oid, 0).map(|o| &o.value) {
            Some(Value::Stream { .. }) => Some(*oid),
            _ => None,
        },
        _ => None,
    };
    let target_oid = match single_oid {
        Some(oid) => {
            set_stream(document, oid, vec![], serialized);
            oid
        }
        None => {
            let oid = next_oid(document);
            document.insert(Object::indirect(
                Value::Stream {
                    dict: vec![],
                    bytes: serialized,
                },
                oid,
                0,
            ));
            oid
        }
    };
    if let Some(page) = document.page(index) {
        let Some(page_oid) = page.oid() else {
            return Ok(());
        };
        if let Some(object) = document.objects.get_mut(&page_oid) {
            if let Value::Dictionary(entries) = &mut object.value {
                put(
                    entries,
                    b"Contents",
                    Value::Reference {
                        oid: target_oid,
                        gen: 0,
                    },
                );
            }
        }
    }
    Ok(())
}

fn convert_page_group(
    document: &mut Document,
    page_oid: i64,
    converter: &CmykConverter,
    engine: &mut Engine,
) {
    let Some(entries) = object_entries(document, page_oid) else {
        return;
    };
    let Some(group) = dict_entry(&entries, b"Group").cloned() else {
        return;
    };
    if let Some(new_group) = convert_group_space(document, &group, converter, engine) {
        if let Some(object) = document.objects.get_mut(&page_oid) {
            if let Value::Dictionary(entries) = &mut object.value {
                put(entries, b"Group", new_group);
            }
        }
    }
}

/// Convert every colour in `document` into `converter`'s destination CMYK:
/// content-stream operators, resource colour spaces, images, shadings and
/// transparency-group blending spaces. Returns what changed and what could
/// not be converted.
pub fn convert_document_colors(
    document: &mut Document,
    converter: &CmykConverter,
) -> Result<ColorConversionReport> {
    let mut engine = Engine::new();
    let pages = page_scopes(document);
    for page in pages {
        let context = match page.scope {
            Some(scope) => process_scope(document, converter, &mut engine, scope, 0)?,
            None => ScopeContext::default(),
        };
        convert_page_group(document, page.page_oid, converter, &mut engine);
        rewrite_page_content(document, converter, &mut engine, page.page_oid, &context)?;
    }
    Ok(std::mem::take(&mut engine.report))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prepress::pdfx::OutputIntent;

    fn options(conversion: ColorConversion, destination: &str) -> ColorConversionOptions {
        ColorConversionOptions {
            conversion,
            destination: destination.to_string(),
            ..ColorConversionOptions::default()
        }
    }

    fn converter_with(conversion: ColorConversion, destination: &str) -> CmykConverter {
        CmykConverter::with_source(&options(conversion, destination))
            .unwrap()
            .unwrap()
    }

    fn cmyk(color: DeviceColor) -> [f32; 4] {
        match color {
            DeviceColor::Cmyk(values) => values,
            other => panic!("not CMYK: {other:?}"),
        }
    }

    fn name(text: &str) -> Value {
        Value::name(text.as_bytes().to_vec())
    }

    fn ref_to(oid: i64) -> Value {
        Value::Reference { oid, gen: 0 }
    }

    fn val_dict(entries: Vec<(&str, Value)>) -> Value {
        Value::Dictionary(
            entries
                .into_iter()
                .map(|(key, value)| (name(key), value))
                .collect(),
        )
    }

    /// A one-page 200 × 200 pt test document with a trim box, optionally a
    /// content stream (object 4) and page resources.
    fn doc_with(content: Option<&str>, resources: Option<Value>) -> Document {
        let mut document = Document::default();
        document.insert(Object::indirect(
            val_dict(vec![("Type", name("Catalog")), ("Pages", ref_to(2))]),
            1,
            0,
        ));
        document.insert(Object::indirect(
            val_dict(vec![
                ("Type", name("Pages")),
                ("Kids", Value::Array(vec![ref_to(3)])),
                ("Count", Value::Integer(1)),
            ]),
            2,
            0,
        ));
        let mut page = vec![
            ("Type".to_string(), name("Page")),
            ("Parent".to_string(), ref_to(2)),
            (
                "MediaBox".to_string(),
                Value::Array(vec![
                    Value::Integer(0),
                    Value::Integer(0),
                    Value::Integer(200),
                    Value::Integer(200),
                ]),
            ),
            (
                "TrimBox".to_string(),
                Value::Array(vec![
                    Value::Integer(10),
                    Value::Integer(10),
                    Value::Integer(190),
                    Value::Integer(190),
                ]),
            ),
        ];
        if let Some(resources) = resources {
            page.push(("Resources".to_string(), resources));
        }
        if content.is_some() {
            page.push(("Contents".to_string(), ref_to(4)));
        }
        document.insert(Object::indirect(
            val_dict(
                page.into_iter()
                    .map(|(k, v)| (k.leak() as &str, v))
                    .collect(),
            ),
            3,
            0,
        ));
        if let Some(content) = content {
            document.insert(Object::indirect(
                Value::Stream {
                    dict: vec![],
                    bytes: content.as_bytes().to_vec(),
                },
                4,
                0,
            ));
        }
        document.trailer = Some(val_dict(vec![("Root", ref_to(1))]));
        document
    }

    fn content_string(document: &Document) -> String {
        let page = document.page(0).unwrap();
        String::from_utf8(page.content_bytes().unwrap()).unwrap()
    }

    fn numbers_after(content: &str, operator: &str) -> Vec<Vec<f64>> {
        let items = parse_content(content.as_bytes()).unwrap();
        let mut out = Vec::new();
        for item in items {
            let ContentItem::Operator(operation) = item else {
                continue;
            };
            if operation.operator != operator.as_bytes() {
                continue;
            }
            let values: Vec<f64> = operation
                .operands
                .iter()
                .filter_map(|operand| match operand {
                    Value::Integer(n) => Some(*n as f64),
                    Value::Real(n) => Some(*n),
                    _ => None,
                })
                .collect();
            out.push(values);
        }
        out
    }

    // -----------------------------------------------------------------
    // CmykConverter (DesignCraft color_out.rs vectors).
    // -----------------------------------------------------------------

    #[test]
    fn rgb_becomes_cmyk_and_cmyk_keeps_its_numbers_in_its_own_space() {
        let conv = converter_with(ColorConversion::Destination, "");
        assert!(
            conv.cmyk_transform(None).is_none(),
            "the destination is the working CMYK"
        );
        // Red prints as magenta and yellow, well above cyan and black.
        let [c, m, y, k] = cmyk(conv.color(DeviceColor::rgb(1.0, 0.0, 0.0)));
        assert!(
            m > c + 0.4 && y > c + 0.4 && m > k + 0.4 && y > k + 0.4,
            "{:?}",
            [c, m, y, k]
        );
        // CMYK and grey keep their numbers in their own space.
        assert_eq!(
            conv.color(DeviceColor::cmyk(0.1, 0.2, 0.3, 0.4)),
            DeviceColor::cmyk(0.1, 0.2, 0.3, 0.4)
        );
        assert_eq!(conv.color(DeviceColor::Gray(0.5)), DeviceColor::Gray(0.5));

        // A raster: white is paper, black a rich black darker in K than in
        // any other ink, and a pixel matches the vector colour.
        let rgb = [
            255u8, 255, 255, // white
            0, 0, 0, // black
            51, 153, 102, // 0.2, 0.6, 0.4
        ];
        let out = conv.convert_rgb_u8(&rgb, None).unwrap();
        assert_eq!(out.len(), 12);
        assert_eq!(&out[..4], &[0, 0, 0, 0]);
        let black = &out[4..8];
        assert!(
            black[3] > 200 && black[..3].iter().all(|v| *v > 0 && *v < black[3]),
            "{black:?}"
        );
        let exact = cmyk(conv.color(DeviceColor::rgb(0.2, 0.6, 0.4)));
        for (got, want) in out[8..12].iter().zip(exact) {
            assert!(
                (f32::from(*got) - want * 255.0).abs() <= 3.0,
                "{:?} vs {exact:?}",
                &out[8..12]
            );
        }
    }

    /// Convert to Destination converts working-space CMYK into another
    /// destination; Preserve Numbers keeps it.
    #[test]
    fn destination_conversion_and_preserve_numbers_differ_for_cmyk() {
        let other = "coated-cmyk";
        let convert = converter_with(ColorConversion::Destination, other);
        let keep = converter_with(ColorConversion::PreserveNumbers, other);
        assert!(convert.cmyk_transform(None).is_some());
        assert!(keep.cmyk_transform(None).is_none());
        let ink = DeviceColor::cmyk(0.6, 0.3, 0.1, 0.05);
        assert_eq!(keep.color(ink), ink);
        let moved = convert.color(ink);
        assert_ne!(moved, ink, "FOGRA39 → generic CMYK moves the numbers");
        // Paper stays paper, and a raster follows the vector colour.
        assert_eq!(
            convert.convert_cmyk_u8(&[0, 0, 0, 0], None, None).unwrap(),
            vec![0, 0, 0, 0]
        );
        let px = convert
            .convert_cmyk_u8(&[153, 77, 26, 13], None, None)
            .unwrap();
        for (got, want) in px.iter().zip(cmyk(moved)) {
            assert!(
                (f32::from(*got) - want * 255.0).abs() <= 3.0,
                "{px:?} vs {moved:?}"
            );
        }
        assert!(keep.cmyk_transform(None).is_none());
    }

    /// A working CMYK named after a profile the built-in one stands in for
    /// is that profile: the built-in as destination keeps CMYK numbers
    /// instead of converting them into themselves.
    #[test]
    fn a_stand_in_name_is_the_same_destination() {
        let options = ColorConversionOptions {
            conversion: ColorConversion::Destination,
            working_cmyk: "ISO Coated v2 (ECI)".into(),
            destination: "coated-fogra39".into(),
            ..ColorConversionOptions::default()
        };
        let conv = CmykConverter::with_source(&options).unwrap().unwrap();
        assert!(conv.cmyk_transform(None).is_none());
        assert_eq!(
            conv.color(DeviceColor::cmyk(0.0, 0.0, 0.0, 1.0)),
            DeviceColor::cmyk(0.0, 0.0, 0.0, 1.0)
        );
    }

    #[test]
    fn no_conversion_no_converter_and_unknown_destinations_are_errors() {
        assert!(
            CmykConverter::with_source(&ColorConversionOptions::default())
                .unwrap()
                .is_none()
        );
        let unknown = options(ColorConversion::Destination, "No Such Profile");
        assert!(CmykConverter::with_source(&unknown).is_err());
        // "Document CMYK" is the working CMYK.
        let document = options(ColorConversion::Destination, DOCUMENT_CMYK);
        assert!(CmykConverter::with_source(&document)
            .unwrap()
            .unwrap()
            .cmyk_transform(None)
            .is_none());
    }

    /// Black point compensation and the rendering intent change the RGB
    /// conversion (DesignCraft x1a_tests #2570, #2579).
    #[test]
    fn bpc_and_intent_change_the_rgb_conversion() {
        let blue = [40.0 / 255.0, 60.0 / 255.0, 180.0 / 255.0];
        let shadow = [30.0 / 255.0, 30.0 / 255.0, 30.0 / 255.0];
        let with_bpc = options(ColorConversion::Destination, "");
        let without_bpc = ColorConversionOptions {
            bpc: false,
            ..with_bpc.clone()
        };
        let with = CmykConverter::with_source(&with_bpc).unwrap().unwrap();
        let without = CmykConverter::with_source(&without_bpc).unwrap().unwrap();
        for rgb in [blue, shadow] {
            let with_inks = with.convert_rgb(rgb).unwrap();
            let without_inks = without.convert_rgb(rgb).unwrap();
            assert_ne!(
                with_inks, without_inks,
                "black point compensation did nothing"
            );
            let ink = |c: &[f32; 4]| c.iter().sum::<f32>();
            assert!(
                ink(&with_inks) < ink(&without_inks),
                "with {with_inks:?}, without {without_inks:?}"
            );
        }
        let relative = CmykConverter::with_source(&ColorConversionOptions {
            intent: Intent::RelativeColorimetric,
            bpc: false,
            ..with_bpc.clone()
        })
        .unwrap()
        .unwrap()
        .convert_rgb(blue)
        .unwrap();
        let perceptual = CmykConverter::with_source(&ColorConversionOptions {
            intent: Intent::Perceptual,
            bpc: false,
            ..with_bpc.clone()
        })
        .unwrap()
        .unwrap()
        .convert_rgb(blue)
        .unwrap();
        let absolute = CmykConverter::with_source(&ColorConversionOptions {
            intent: Intent::AbsoluteColorimetric,
            bpc: false,
            ..with_bpc
        })
        .unwrap()
        .unwrap()
        .convert_rgb(blue)
        .unwrap();
        assert_ne!(perceptual, relative, "perceptual");
        assert_ne!(absolute, relative, "absolute colorimetric");
    }

    /// The image intent is used for rasters and differs from the solid
    /// intent when configured.
    #[test]
    fn the_image_intent_is_used_for_rasters() {
        let opts = ColorConversionOptions {
            conversion: ColorConversion::Destination,
            intent: Intent::RelativeColorimetric,
            image_intent: Some(Intent::Perceptual),
            bpc: false,
            ..ColorConversionOptions::default()
        };
        let conv = CmykConverter::with_source(&opts).unwrap().unwrap();
        let rgb = [40.0 / 255.0, 60.0 / 255.0, 180.0 / 255.0];
        let solid = conv.convert_rgb(rgb).unwrap();
        let image = conv.convert_rgb_with_intent(rgb, None).unwrap();
        let relative = conv
            .convert_rgb_with_intent(rgb, Some(Intent::RelativeColorimetric))
            .unwrap();
        assert_ne!(image, solid);
        assert_ne!(image, relative);
        assert_eq!(relative, solid);
        let raster = conv.convert_rgb_u8(&[40, 60, 180], None).unwrap();
        for (got, want) in raster.iter().zip(image) {
            assert!((f32::from(*got) - want * 255.0).abs() <= 3.0);
        }
    }

    // -----------------------------------------------------------------
    // DefaultCMYK / DefaultRGB scopes.
    // -----------------------------------------------------------------

    fn build_pdf(objects: &[Vec<u8>], trailer_extra: &str) -> Vec<u8> {
        let mut out = b"%PDF-1.4\n".to_vec();
        let mut offsets = vec![0usize];
        for (index, body) in objects.iter().enumerate() {
            offsets.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n", index + 1).as_bytes());
            out.extend_from_slice(body);
            out.extend_from_slice(b"\nendobj\n");
        }
        let xref = out.len();
        let size = objects.len() + 1;
        out.extend_from_slice(format!("xref\n0 {size}\n0000000000 65535 f\r\n").as_bytes());
        for offset in offsets.iter().skip(1) {
            out.extend_from_slice(format!("{offset:010} 00000 n\r\n").as_bytes());
        }
        out.extend_from_slice(
            format!(
                "trailer\n<</Size {size}/Root 1 0 R{trailer_extra}>>\nstartxref\n{xref}\n%%EOF\n"
            )
            .as_bytes(),
        );
        out
    }

    fn default_cmyk_of(document: &Document, page_index: usize) -> Option<(i64, Vec<u8>)> {
        let page = document.page(page_index)?;
        let resources = page.resources()?;
        let spaces = resources
            .get(b"ColorSpace")
            .and_then(|value| resolve(document, value))?;
        let Value::Array(items) = spaces.get(b"DefaultCMYK")? else {
            return None;
        };
        let Value::Name(family) = &items[0] else {
            return None;
        };
        assert_eq!(family.as_slice(), b"ICCBased");
        let Value::Reference { oid, .. } = &items[1] else {
            return None;
        };
        let Some(Value::Stream { dict, bytes }) = document.object(*oid, 0).map(|o| &o.value) else {
            return None;
        };
        let n = dict_entry(dict, b"N").and_then(integer_of)?;
        assert_eq!(n, 4);
        let decoded = crate::filters::decode_stream(dict, bytes).unwrap_or_else(|_| bytes.clone());
        Some((*oid, decoded))
    }

    #[test]
    fn default_cmyk_covers_inherited_inline_existing_and_cyclic_scopes() {
        let custom_icc = b"custom-test-icc-profile-bytes".to_vec();
        // 1 Catalog, 2 Pages (inherited Resources with CS0), 3 Page 1,
        // 4 Page 2 (inline Resources with cyclic form 6), 5 Page 3 (own
        // DefaultCMYK to 7), 6 cyclic Form, 7 existing ICC stream.
        let form = b"<</Type/XObject/Subtype/Form/BBox[0 0 10 10]/Resources<</XObject<</Self 6 0 R>>>>/Length 8>>\nstream\n0 0 0 1 k\nendstream".to_vec();
        let existing_icc = b"<</N 4/Length 4>>\nstream\ntest\nendstream".to_vec();
        let pdf_bytes = build_pdf(
            &[
                b"<</Type/Catalog/Pages 2 0 R>>".to_vec(),
                b"<</Type/Pages/Kids[3 0 R 4 0 R 5 0 R]/Count 3/Resources<</ColorSpace<</CS0/DeviceGray>>>>>>".to_vec(),
                b"<</Type/Page/Parent 2 0 R/MediaBox[0 0 100 100]>>".to_vec(),
                b"<</Type/Page/Parent 2 0 R/MediaBox[0 0 100 100]/Resources<</XObject<</Fm0 6 0 R>>>>>>".to_vec(),
                b"<</Type/Page/Parent 2 0 R/MediaBox[0 0 100 100]/Resources<</ColorSpace<</DefaultCMYK[/ICCBased 7 0 R]>>>>>>".to_vec(),
                form,
                existing_icc,
            ],
            "",
        );
        let mut document = crate::parse(&pdf_bytes).unwrap();
        // Page 2's XObject entry lives on the page dictionary; add it
        // through the parsed page tree for the owner scope.
        let oid = apply_default_cmyk(&mut document, &custom_icc, false)
            .unwrap()
            .expect("a profile stream id");
        let bytes = crate::writer::write(&document).unwrap();
        let parsed = crate::parse(&bytes).unwrap();

        // Inherited `/Pages` dict got DefaultCMYK while keeping CS0.
        let (p1_id, p1_prof) = default_cmyk_of(&parsed, 0).expect("page 1 inherits DefaultCMYK");
        assert_eq!(p1_prof, custom_icc);
        assert_eq!(p1_id, oid);
        let page1_resources = parsed.page(0).unwrap().resources().unwrap();
        let spaces = page1_resources.get(b"ColorSpace").unwrap();
        assert!(spaces.get(b"CS0").is_some());

        // Page 2 inline Resources and Form 6 inline Resources share the
        // same embedded ICC stream id.
        let (p2_id, _) = default_cmyk_of(&parsed, 1).expect("page 2 DefaultCMYK");
        assert_eq!(p2_id, oid);
        let form_obj = parsed.page(1).unwrap().xobject(b"Fm0").unwrap();
        let Value::Stream { dict, .. } = form_obj else {
            panic!("form stream")
        };
        let form_resources = dict_entry(dict, b"Resources").unwrap();
        let form_spaces = form_resources.get(b"ColorSpace").unwrap();
        let Value::Array(items) = form_spaces.get(b"DefaultCMYK").unwrap() else {
            panic!("form DefaultCMYK array")
        };
        let Value::Reference { oid: form_icc, .. } = &items[1] else {
            panic!("form ICC ref")
        };
        assert_eq!(*form_icc, oid);

        // Page 3's pre-existing DefaultCMYK was preserved (kept pointing to 7).
        let (p3_id, p3_prof) = default_cmyk_of(&parsed, 2).expect("page 3 kept DefaultCMYK");
        assert_eq!(p3_id, 7);
        assert_eq!(p3_prof, b"test");

        // Idempotent when applied again after all scopes have DefaultCMYK.
        let mut again = parsed.clone();
        let second_oid = apply_default_cmyk(&mut again, &custom_icc, false).unwrap();
        assert_eq!(second_oid, Some(oid));
        assert_eq!(
            crate::writer::write(&again).unwrap(),
            bytes,
            "a second application changes nothing"
        );
    }

    #[test]
    fn default_cmyk_handles_forms_patterns_smask_and_type3() {
        let icc = b"scope-test-icc".to_vec();
        // 1 Catalog, 2 Pages, 3 Page (Resources -> 4)
        // 4 Resources (ColorSpace -> 5, ExtGState GS with SMask G -> 6,
        //   Pattern P1 -> 7, Font F3 -> 8)
        // 5 Indirect ColorSpace
        // 6 SMask Form (Resources -> 9)
        // 7 TilingPattern (inline Resources)
        // 8 Type3 Font (inline Resources, CharProcs a -> 11)
        // 9 SMask Resources
        // 10 Page content
        // 11 Type3 CharProc
        let pdf_bytes = build_pdf(
            &[
                b"<</Type/Catalog/Pages 2 0 R>>".to_vec(),
                b"<</Type/Pages/Kids[3 0 R]/Count 1>>".to_vec(),
                b"<</Type/Page/Parent 2 0 R/MediaBox[0 0 100 100]/Contents 10 0 R/Resources 4 0 R>>".to_vec(),
                b"<</ColorSpace 5 0 R/ExtGState<</GS<</SMask<</S/Luminosity/G 6 0 R>>>>>>/Pattern<</P1 7 0 R>>/Font<</F3 8 0 R>>>>".to_vec(),
                b"<</Sep/DeviceGray>>".to_vec(),
                b"<</Type/XObject/Subtype/Form/BBox[0 0 10 10]/Resources 9 0 R/Length 0>>\nstream\n\nendstream".to_vec(),
                b"<</Type/Pattern/PatternType 1/PaintType 1/TilingType 1/BBox[0 0 5 5]/XStep 5/YStep 5/Resources<</ColorSpace<<>>>>/Length 0>>\nstream\n\nendstream".to_vec(),
                b"<</Type/Font/Subtype/Type3/FontBBox[0 0 10 10]/FontMatrix[0.1 0 0 0.1 0 0]/CharProcs<</a 11 0 R>>/Encoding<</Differences[97/a]>>/FirstChar 97/LastChar 97/Widths[10]/Resources<</ColorSpace<<>>>>>>".to_vec(),
                b"<</ColorSpace<<>>>>".to_vec(),
                b"<</Length 15>>\nstream\n/F3 10 Tf (a) Tj\nendstream".to_vec(),
                b"<</Length 19>>\nstream\n0 0 0 1 k 0 0 5 5 re f\nendstream".to_vec(),
            ],
            "",
        );
        let mut document = crate::parse(&pdf_bytes).unwrap();
        assert!(
            uses_device_cmyk(&document),
            "Type3 glyph CMYK usage detected"
        );
        let oid = apply_default_cmyk(&mut document, &icc, false)
            .unwrap()
            .unwrap();
        // The glyph content in DeviceCMYK is not itself a scope entry; the
        // new stream object is at the next free object number.
        assert_eq!(oid, 12);
        let bytes = crate::writer::write(&document).unwrap();
        let parsed = crate::parse(&bytes).unwrap();
        let page = parsed.page(0).unwrap();
        let resources = page.resources().unwrap();
        let spaces = resolve(&parsed, resources.get(b"ColorSpace").unwrap()).unwrap();
        assert!(
            spaces.get(b"Sep").is_some(),
            "existing indirect ColorSpace kept"
        );
        let Value::Array(items) = spaces.get(b"DefaultCMYK").unwrap() else {
            panic!("DefaultCMYK")
        };
        let Value::Reference { oid: page_icc, .. } = &items[1] else {
            panic!("ref")
        };
        assert_eq!(*page_icc, oid);
        // SMask form resources (object 9) got it.
        let smask_form = parsed
            .object(6, 0)
            .unwrap()
            .value
            .get(b"Resources")
            .unwrap();
        let smask_res = resolve(&parsed, smask_form).unwrap();
        assert!(smask_res
            .get(b"ColorSpace")
            .and_then(|cs| cs.get(b"DefaultCMYK"))
            .is_some());
        // Pattern stream 7 got it inline.
        let pattern = match &parsed.object(7, 0).unwrap().value {
            Value::Stream { dict, .. } => dict_entry(dict, b"Resources").unwrap(),
            _ => panic!("pattern stream"),
        };
        assert!(pattern
            .get(b"ColorSpace")
            .and_then(|cs| cs.get(b"DefaultCMYK"))
            .is_some());
        // Type3 font 8 got it inline.
        let font = &parsed.object(8, 0).unwrap().value;
        let font_res = font.get(b"Resources").unwrap();
        assert!(font_res
            .get(b"ColorSpace")
            .and_then(|cs| cs.get(b"DefaultCMYK"))
            .is_some());
    }

    #[test]
    fn default_cmyk_reuses_the_output_intent_profile_and_applies_default_rgb() {
        let profile = b"output-intent-icc-bytes".to_vec();
        let mut document = doc_with(Some("0 0 0 1 k"), None);
        let intent = OutputIntent::pdfx(
            {
                let mut header = vec![0u8; 132];
                header[8] = 2;
                header[12..16].copy_from_slice(b"prtr");
                header[16..20].copy_from_slice(b"CMYK");
                header[36..40].copy_from_slice(b"acsp");
                header
            },
            "Custom",
        )
        .unwrap();
        let _ = profile;
        crate::prepress::pdfx::set_output_intent(&mut document, &intent).unwrap();
        // The 4-channel DestOutputProfile the output intent names.
        let catalog = document.catalog().unwrap();
        let Value::Array(intents) = catalog.get(b"OutputIntents").unwrap() else {
            panic!("intents")
        };
        let Value::Reference {
            oid: intent_oid, ..
        } = intents[0]
        else {
            panic!("intent ref")
        };
        let intent_dict = &document.object(intent_oid, 0).unwrap().value;
        let Value::Reference { oid: dest_oid, .. } = intent_dict.get(b"DestOutputProfile").unwrap()
        else {
            panic!("dest profile ref")
        };
        let dest_oid = *dest_oid;
        let oid = apply_default_cmyk(&mut document, &[], true)
            .unwrap()
            .expect("reused profile id");
        assert_eq!(oid, dest_oid, "DefaultCMYK reuses DestOutputProfile");

        let mut rgb_document = doc_with(Some("1 0 0 rg 0 0 10 10 re f"), None);
        let rgb_oid =
            apply_default_rgb(&mut rgb_document, &crate::images::srgb_icc_profile(), false)
                .unwrap()
                .unwrap();
        let bytes = crate::writer::write(&rgb_document).unwrap();
        let parsed = crate::parse(&bytes).unwrap();
        let resources = parsed.page(0).unwrap().resources().unwrap();
        let spaces = resources.get(b"ColorSpace").unwrap();
        let Value::Array(items) = spaces.get(b"DefaultRGB").unwrap() else {
            panic!("DefaultRGB")
        };
        let Value::Reference { oid: got, .. } = &items[1] else {
            panic!("ref")
        };
        assert_eq!(*got, rgb_oid);
    }

    #[test]
    fn default_cmyk_depth_limits_and_empty_documents() {
        let make_nested = |levels: usize| {
            let mut objects = vec![
                b"<</Type/Catalog/Pages 2 0 R>>".to_vec(),
                b"<</Type/Pages/Kids[3 0 R]/Count 1>>".to_vec(),
                b"<</Type/Page/Parent 2 0 R/MediaBox[0 0 100 100]/Contents 4 0 R/Resources<</XObject<</F0 5 0 R>>>>>>".to_vec(),
                b"<</Length 6>>\nstream\n/F0 Do\nendstream".to_vec(),
            ];
            for level in 0..levels {
                let next_obj = objects.len() + 2;
                let body = if level + 1 < levels {
                    format!(
                        "<</Type/XObject/Subtype/Form/BBox[0 0 1 1]/Resources<</XObject<</F {next_obj} 0 R>>>>/Length 5>>\nstream\n/F Do\nendstream"
                    )
                } else {
                    "<</Type/XObject/Subtype/Form/BBox[0 0 1 1]/Resources<<>>/Length 0>>\nstream\n\nendstream".to_string()
                };
                objects.push(body.into_bytes());
            }
            build_pdf(&objects, "")
        };
        let valid = make_nested(MAX_DEPTH - 2);
        let mut document = crate::parse(&valid).unwrap();
        let _ = apply_default_cmyk(&mut document, b"icc", false).unwrap();
        let deep = make_nested(40);
        let mut document = crate::parse(&deep).unwrap();
        assert!(apply_default_cmyk(&mut document, b"icc", false).is_err());
        // A document with no page has nothing to attach.
        let mut empty = Document::default();
        assert_eq!(apply_default_cmyk(&mut empty, b"icc", false).unwrap(), None);
    }

    #[test]
    fn uses_device_cmyk_distinguishes_pure_rgb_from_cmyk() {
        let make = |cs_dict: &str, content: &[u8]| {
            let resources = format!("<</ColorSpace<<{cs_dict}>>>>");
            let bytes = build_pdf(
                &[
                    b"<</Type/Catalog/Pages 2 0 R>>".to_vec(),
                    b"<</Type/Pages/Kids[3 0 R]/Count 1>>".to_vec(),
                    format!(
                        "<</Type/Page/Parent 2 0 R/MediaBox[0 0 100 100]/Contents 4 0 R/Resources{resources}>>"
                    )
                    .into_bytes(),
                    format!(
                        "<</Length {}>>\nstream\n{}\nendstream",
                        content.len(),
                        String::from_utf8_lossy(content)
                    )
                    .into_bytes(),
                ],
                "",
            );
            bytes
        };
        let check = |bytes: Vec<u8>| uses_device_cmyk(&crate::parse(&bytes).unwrap());
        assert!(!check(make("", b"1 0 0 rg 0 0 10 10 re f")));
        assert!(check(make("", b"0 0 0 1 k 0 0 10 10 re f")));
        assert!(check(make(
            "",
            b"/DeviceCMYK cs 1 0 0 0 scn 0 0 10 10 re f"
        )));

        let sep_rgb = "/CS0[/Separation/Gold/DeviceRGB<</FunctionType 2/Domain[0 1]/C0[0 0 0]/C1[0 0 1]/N 1>>]";
        let sep_cmyk = "/CS0[/Separation/Gold/DeviceCMYK<</FunctionType 2/Domain[0 1]/C0[0 0 0 0]/C1[0 0.3 1 0]/N 1>>]";
        let devn_cmyk = "/CS0[/DeviceN[/Gold]/DeviceCMYK<</FunctionType 2/Domain[0 1]/C0[0 0 0 0]/C1[0 0.3 1 0]/N 1>>]";
        let idx_sep_cmyk = "/CS0[/Indexed[/Separation/Gold/DeviceCMYK<</FunctionType 2/Domain[0 1]/C0[0 0 0 0]/C1[0 0.3 1 0]/N 1>>]1 <00FF>]";
        assert!(!check(make(sep_rgb, b"/CS0 cs 1 scn 0 0 10 10 re f")));
        assert!(check(make(sep_cmyk, b"/CS0 cs 1 scn 0 0 10 10 re f")));
        assert!(check(make(devn_cmyk, b"/CS0 cs 1 scn 0 0 10 10 re f")));
        assert!(check(make(idx_sep_cmyk, b"/CS0 cs 1 scn 0 0 10 10 re f")));
        assert!(check(make(
            "/CS0[/Pattern/DeviceCMYK]",
            b"/CS0 cs 0 0 10 10 re f"
        )));
    }

    // -----------------------------------------------------------------
    // Document colour conversion.
    // -----------------------------------------------------------------

    #[test]
    fn rgb_and_cmyk_operators_convert_to_destination() {
        let content = "1 0 0 rg 0 0 10 10 re f 0 0 1 RG 0 0 m 10 10 l S 0.5 g 0 0 5 5 re f\n";
        let mut document = doc_with(Some(content), None);
        let conv = converter_with(ColorConversion::Destination, "");
        let report = convert_document_colors(&mut document, &conv).unwrap();
        assert_eq!(report.operators, 2, "{report:?}");
        assert_eq!(report.images, 0);
        let rewritten = content_string(&document);
        assert!(!rewritten.contains(" rg"), "{rewritten}");
        assert!(!rewritten.contains(" RG"), "{rewritten}");
        let fills = numbers_after(&rewritten, "k");
        assert_eq!(fills.len(), 1);
        let red = conv.convert_rgb([1.0, 0.0, 0.0]).unwrap();
        for (got, want) in fills[0].iter().zip(red) {
            assert!(
                (got - f64::from(want)).abs() < 0.001,
                "{fills:?} vs {red:?}"
            );
        }
        let strokes = numbers_after(&rewritten, "K");
        assert_eq!(strokes.len(), 1);
        let blue = conv.convert_rgb([0.0, 0.0, 1.0]).unwrap();
        for (got, want) in strokes[0].iter().zip(blue) {
            assert!((got - f64::from(want)).abs() < 0.001);
        }
        // Grey is kept.
        assert!(rewritten.contains("0.5 g"), "{rewritten}");

        // Determinism: converting a clone gives byte-identical output.
        let mut a = doc_with(Some(content), None);
        let mut b = doc_with(Some(content), None);
        convert_document_colors(&mut a, &conv).unwrap();
        convert_document_colors(&mut b, &conv).unwrap();
        assert_eq!(
            crate::writer::write(&a).unwrap(),
            crate::writer::write(&b).unwrap()
        );
    }

    #[test]
    fn cmyk_operators_convert_only_in_destination_mode() {
        let content = "0.6 0.3 0.1 0.05 k 0.2 0.4 0.6 0.8 K\n";
        let dest = converter_with(ColorConversion::Destination, "coated-cmyk");
        let mut document = doc_with(Some(content), None);
        convert_document_colors(&mut document, &dest).unwrap();
        let rewritten = content_string(&document);
        let fills = numbers_after(&rewritten, "k");
        let moved = dest
            .convert_cmyk([0.6, 0.3, 0.1, 0.05])
            .expect("working CMYK moves");
        for (got, want) in fills[0].iter().zip(moved) {
            assert!(
                (got - f64::from(want)).abs() < 0.001,
                "{fills:?} vs {moved:?}"
            );
        }
        let strokes = numbers_after(&rewritten, "K");
        let moved_k = dest
            .convert_cmyk([0.2, 0.4, 0.6, 0.8])
            .expect("working CMYK moves");
        for (got, want) in strokes[0].iter().zip(moved_k) {
            assert!((got - f64::from(want)).abs() < 0.001);
        }

        let keep = converter_with(ColorConversion::PreserveNumbers, "coated-cmyk");
        let mut kept_doc = doc_with(Some(content), None);
        convert_document_colors(&mut kept_doc, &keep).unwrap();
        let rewritten = content_string(&kept_doc);
        assert!(rewritten.contains("0.6 0.3 0.1 0.05 k"), "{rewritten}");
        assert!(rewritten.contains("0.2 0.4 0.6 0.8 K"), "{rewritten}");
    }

    fn icc_stream_value(profile: &[u8], channels: i64) -> Value {
        Value::Stream {
            dict: vec![
                (name("N"), Value::Integer(channels)),
                (
                    name("Alternate"),
                    name(if channels == 4 {
                        "DeviceCMYK"
                    } else {
                        "DeviceRGB"
                    }),
                ),
            ],
            bytes: profile.to_vec(),
        }
    }

    fn resource_dict(entries: Vec<(&str, Value)>) -> Value {
        val_dict(vec![("ColorSpace", val_dict(entries))])
    }

    #[test]
    fn icc_calrgb_lab_and_calgray_resource_spaces_convert() {
        let srgb_icc = crate::images::srgb_icc_profile();
        let converter = converter_with(ColorConversion::Destination, "");
        // ICCBased RGB resource.
        let mut document = doc_with(
            Some("/CS0 cs 1 0 0 scn 0 0 10 10 re f"),
            Some(resource_dict(vec![(
                "CS0",
                Value::Array(vec![name("ICCBased"), ref_to(5)]),
            )])),
        );
        document.insert(Object::indirect(icc_stream_value(&srgb_icc, 3), 5, 0));
        let report = convert_document_colors(&mut document, &converter).unwrap();
        assert_eq!(report.colour_spaces, 1, "{report:?}");
        let rewritten = content_string(&document);
        assert!(rewritten.contains(" scn"), "{rewritten}");
        let numbers = numbers_after(&rewritten, "scn");
        assert_eq!(numbers[0].len(), 4, "{rewritten}");
        let page = document.page(0).unwrap();
        let spaces = page.resources().unwrap().get(b"ColorSpace").unwrap();
        assert_eq!(spaces.get(b"CS0"), Some(&name("DeviceCMYK")));

        // CalRGB resource: red through the matrix/gamma model.
        let calrgb = Value::Array(vec![
            name("CalRGB"),
            val_dict(vec![
                (
                    "WhitePoint",
                    Value::Array(vec![
                        Value::Real(0.9505),
                        Value::Real(1.0),
                        Value::Real(1.089),
                    ]),
                ),
                (
                    "Gamma",
                    Value::Array(vec![Value::Real(2.2), Value::Real(2.2), Value::Real(2.2)]),
                ),
                (
                    "Matrix",
                    Value::Array(vec![
                        Value::Real(0.4124),
                        Value::Real(0.2126),
                        Value::Real(0.0193),
                        Value::Real(0.3576),
                        Value::Real(0.7152),
                        Value::Real(0.1192),
                        Value::Real(0.1805),
                        Value::Real(0.0722),
                        Value::Real(0.9505),
                    ]),
                ),
            ]),
        ]);
        let mut document = doc_with(
            Some("/CR cs 1 0 0 scn"),
            Some(resource_dict(vec![("CR", calrgb)])),
        );
        let report = convert_document_colors(&mut document, &converter).unwrap();
        assert_eq!(report.colour_spaces, 1);
        let numbers = numbers_after(&content_string(&document), "scn");
        assert_eq!(numbers[0].len(), 4);
        let page = document.page(0).unwrap();
        assert_eq!(
            page.resources()
                .unwrap()
                .get(b"ColorSpace")
                .unwrap()
                .get(b"CR"),
            Some(&name("DeviceCMYK"))
        );

        // Lab resource.
        let lab = Value::Array(vec![
            name("Lab"),
            val_dict(vec![(
                "WhitePoint",
                Value::Array(vec![
                    Value::Real(0.9505),
                    Value::Real(1.0),
                    Value::Real(1.089),
                ]),
            )]),
        ]);
        let mut document = doc_with(
            Some("/LB cs 50 40 30 scn"),
            Some(resource_dict(vec![("LB", lab)])),
        );
        let report = convert_document_colors(&mut document, &converter).unwrap();
        assert_eq!(report.colour_spaces, 1);
        let numbers = numbers_after(&content_string(&document), "scn");
        assert_eq!(numbers[0].len(), 4);
        assert_eq!(
            document
                .page(0)
                .unwrap()
                .resources()
                .unwrap()
                .get(b"ColorSpace")
                .unwrap()
                .get(b"LB"),
            Some(&name("DeviceCMYK"))
        );

        // CalGray resource becomes DeviceGray.
        let calgray = Value::Array(vec![
            name("CalGray"),
            val_dict(vec![(
                "WhitePoint",
                Value::Array(vec![
                    Value::Real(0.9505),
                    Value::Real(1.0),
                    Value::Real(1.089),
                ]),
            )]),
        ]);
        let mut document = doc_with(
            Some("/CG cs 0.5 scn"),
            Some(resource_dict(vec![("CG", calgray)])),
        );
        let report = convert_document_colors(&mut document, &converter).unwrap();
        assert_eq!(report.colour_spaces, 1);
        assert_eq!(
            document
                .page(0)
                .unwrap()
                .resources()
                .unwrap()
                .get(b"ColorSpace")
                .unwrap()
                .get(b"CG"),
            Some(&name("DeviceGray"))
        );
    }

    #[test]
    fn indexed_palette_and_separation_alternate_convert() {
        let converter = converter_with(ColorConversion::Destination, "");
        // Indexed RGB palette: red and green.
        let indexed = Value::Array(vec![
            name("Indexed"),
            name("DeviceRGB"),
            Value::Integer(1),
            Value::HexString(vec![255, 0, 0, 0, 255, 0]),
        ]);
        let mut document = doc_with(
            Some("/IX cs 1 scn"),
            Some(resource_dict(vec![("IX", indexed)])),
        );
        convert_document_colors(&mut document, &converter).unwrap();
        let page = document.page(0).unwrap();
        let spaces = page.resources().unwrap().get(b"ColorSpace").unwrap();
        let Value::Array(new_indexed) = spaces.get(b"IX").unwrap() else {
            panic!("indexed array")
        };
        assert_eq!(new_indexed[0], name("Indexed"));
        assert_eq!(new_indexed[1], name("DeviceCMYK"));
        assert_eq!(new_indexed[2], Value::Integer(1));
        let lookup = match &new_indexed[3] {
            Value::HexString(bytes) => bytes.clone(),
            other => panic!("lookup: {other:?}"),
        };
        assert_eq!(lookup.len(), 8);
        let red = converter.convert_rgb([1.0, 0.0, 0.0]).unwrap();
        for (got, want) in lookup[..4].iter().zip(red) {
            assert!((f32::from(*got) - want * 255.0).abs() <= 1.0);
        }
        // The content scn index is unchanged (one operand).
        let numbers = numbers_after(&content_string(&document), "scn");
        assert_eq!(numbers[0], vec![1.0]);
        // The palette no longer carries the RGB base.
        assert!(!crate::writer::write(&document)
            .unwrap()
            .windows(9)
            .any(|w| w == b"DeviceRGB"));

        // Separation with a DeviceRGB alternate: the tint function is
        // resampled to destination CMYK.
        let separation = Value::Array(vec![
            name("Separation"),
            name("Gold"),
            name("DeviceRGB"),
            val_dict(vec![
                ("FunctionType", Value::Integer(2)),
                (
                    "Domain",
                    Value::Array(vec![Value::Integer(0), Value::Integer(1)]),
                ),
                (
                    "C0",
                    Value::Array(vec![
                        Value::Integer(0),
                        Value::Integer(0),
                        Value::Integer(0),
                    ]),
                ),
                (
                    "C1",
                    Value::Array(vec![
                        Value::Integer(1),
                        Value::Integer(0),
                        Value::Integer(0),
                    ]),
                ),
                ("N", Value::Integer(1)),
            ]),
        ]);
        let mut document = doc_with(
            Some("/SP cs 1 scn"),
            Some(resource_dict(vec![("SP", separation)])),
        );
        convert_document_colors(&mut document, &converter).unwrap();
        let page = document.page(0).unwrap();
        let spaces = page.resources().unwrap().get(b"ColorSpace").unwrap();
        let Value::Array(new_sep) = spaces.get(b"SP").unwrap() else {
            panic!("separation array")
        };
        assert_eq!(new_sep[0], name("Separation"));
        assert_eq!(new_sep[1], name("Gold"), "the spot name is preserved");
        assert_eq!(new_sep[2], name("DeviceCMYK"));
        let Value::Reference { oid, .. } = new_sep[3] else {
            panic!("function ref")
        };
        let Some(Value::Stream {
            dict: fn_dict,
            bytes,
        }) = document.object(oid, 0).map(|o| &o.value)
        else {
            panic!("function stream")
        };
        assert_eq!(
            dict_entry(fn_dict, b"FunctionType"),
            Some(&Value::Integer(0))
        );
        assert_eq!(bytes.len(), 257 * 8);
        // t = 0 → black → paper (0,0,0,0); t = 1 → red converted.
        let last = &bytes[256 * 8..];
        let red_out = converter.convert_rgb([1.0, 0.0, 0.0]).unwrap();
        for (channel, want) in red_out.iter().enumerate() {
            let at = channel * 2;
            let got = u16::from_be_bytes([last[at], last[at + 1]]) as f32 / 65535.0;
            assert!((got - want).abs() < 0.01, "{got} vs {want}");
        }
        // The content tint is unchanged.
        let numbers = numbers_after(&content_string(&document), "scn");
        assert_eq!(numbers[0], vec![1.0]);
    }

    fn rgb_image_object(
        oid: i64,
        document: &mut Document,
        width: i64,
        height: i64,
        samples: &[u8],
    ) {
        let length = samples.len();
        document.insert(Object::indirect(
            Value::Stream {
                dict: vec![
                    (name("Type"), name("XObject")),
                    (name("Subtype"), name("Image")),
                    (name("Width"), Value::Integer(width)),
                    (name("Height"), Value::Integer(height)),
                    (name("ColorSpace"), name("DeviceRGB")),
                    (name("BitsPerComponent"), Value::Integer(8)),
                    (name("Length"), Value::Integer(length as i64)),
                ],
                bytes: samples.to_vec(),
            },
            oid,
            0,
        ));
    }

    fn decoded_image(document: &Document, oid: i64) -> (Vec<(Value, Value)>, Vec<u8>) {
        let Some(Value::Stream { dict, bytes }) = document.object(oid, 0).map(|o| &o.value) else {
            panic!("image stream {oid}")
        };
        let data = crate::filters::decode_stream(dict, bytes).unwrap_or_else(|_| bytes.clone());
        (dict.clone(), data)
    }

    #[test]
    fn rgb_image_xobject_converts_to_device_cmyk() {
        let samples = [255u8, 255, 255, 255, 0, 0];
        let mut document = doc_with(
            Some("q 2 0 0 1 0 0 cm /Im0 Do Q"),
            Some(val_dict(vec![(
                "XObject",
                val_dict(vec![("Im0", ref_to(5))]),
            )])),
        );
        rgb_image_object(5, &mut document, 2, 1, &samples);
        let converter = converter_with(ColorConversion::Destination, "");
        let report = convert_document_colors(&mut document, &converter).unwrap();
        assert_eq!(report.images, 1, "{report:?}");
        let (dict, data) = decoded_image(&document, 5);
        assert_eq!(dict_entry(&dict, b"ColorSpace"), Some(&name("DeviceCMYK")));
        assert_eq!(
            dict_entry(&dict, b"BitsPerComponent"),
            Some(&Value::Integer(8))
        );
        assert_eq!(data.len(), 8);
        assert_eq!(&data[..4], &[0, 0, 0, 0], "white is paper");
        let red = converter.convert_rgb([1.0, 0.0, 0.0]).unwrap();
        for (got, want) in data[4..8].iter().zip(red) {
            assert!((f32::from(*got) - want * 255.0).abs() <= 1.0);
        }
        assert!(!uses_device_rgb(&document));
    }

    #[test]
    fn indexed_and_icc_cmyk_images_convert_and_gray_is_kept() {
        let converter = converter_with(ColorConversion::Destination, "coated-cmyk");
        // Indexed RGB image: indices unchanged, palette rewritten.
        let mut document = doc_with(
            Some("/Im0 Do"),
            Some(val_dict(vec![(
                "XObject",
                val_dict(vec![("Im0", ref_to(5))]),
            )])),
        );
        document.insert(Object::indirect(
            Value::Stream {
                dict: vec![
                    (name("Type"), name("XObject")),
                    (name("Subtype"), name("Image")),
                    (name("Width"), Value::Integer(2)),
                    (name("Height"), Value::Integer(1)),
                    (
                        name("ColorSpace"),
                        Value::Array(vec![
                            name("Indexed"),
                            name("DeviceRGB"),
                            Value::Integer(1),
                            Value::HexString(vec![255, 0, 0, 0, 255, 0]),
                        ]),
                    ),
                    (name("BitsPerComponent"), Value::Integer(8)),
                ],
                bytes: vec![0, 1],
            },
            5,
            0,
        ));
        convert_document_colors(&mut document, &converter).unwrap();
        let (dict, data) = decoded_image(&document, 5);
        assert_eq!(data, vec![0, 1], "indices unchanged");
        let Value::Array(space) = dict_entry(&dict, b"ColorSpace").unwrap() else {
            panic!("indexed")
        };
        assert_eq!(space[0], name("Indexed"));
        assert_eq!(space[1], name("DeviceCMYK"));
        let Value::HexString(lookup) = &space[3] else {
            panic!("lookup")
        };
        assert_eq!(lookup.len(), 8);

        // ICCBased CMYK with PreserveNumbers: numbers kept, space rewritten.
        let mut cmyk_profile = eikopixel_cms::builtin::COATED_CMYK_ICC.to_vec();
        cmyk_profile[8] = 2;
        let keep = converter_with(ColorConversion::PreserveNumbers, "coated-fogra39");
        let mut document = doc_with(
            Some("/Im0 Do"),
            Some(val_dict(vec![(
                "XObject",
                val_dict(vec![("Im0", ref_to(5))]),
            )])),
        );
        document.insert(Object::indirect(
            Value::Stream {
                dict: vec![
                    (name("Subtype"), name("Image")),
                    (name("Width"), Value::Integer(1)),
                    (name("Height"), Value::Integer(1)),
                    (
                        name("ColorSpace"),
                        Value::Array(vec![name("ICCBased"), ref_to(6)]),
                    ),
                    (name("BitsPerComponent"), Value::Integer(8)),
                ],
                bytes: vec![10, 20, 30, 40],
            },
            5,
            0,
        ));
        document.insert(Object::indirect(icc_stream_value(&cmyk_profile, 4), 6, 0));
        convert_document_colors(&mut document, &keep).unwrap();
        let (dict, data) = decoded_image(&document, 5);
        assert_eq!(dict_entry(&dict, b"ColorSpace"), Some(&name("DeviceCMYK")));
        assert_eq!(data, vec![10, 20, 30, 40], "numbers kept");

        // A DeviceGray image keeps its samples.
        let mut document = doc_with(
            Some("/Im0 Do"),
            Some(val_dict(vec![(
                "XObject",
                val_dict(vec![("Im0", ref_to(5))]),
            )])),
        );
        document.insert(Object::indirect(
            Value::Stream {
                dict: vec![
                    (name("Subtype"), name("Image")),
                    (name("Width"), Value::Integer(2)),
                    (name("Height"), Value::Integer(1)),
                    (name("ColorSpace"), name("DeviceGray")),
                    (name("BitsPerComponent"), Value::Integer(8)),
                ],
                bytes: vec![0, 255],
            },
            5,
            0,
        ));
        convert_document_colors(&mut document, &converter).unwrap();
        let (dict, data) = decoded_image(&document, 5);
        assert_eq!(dict_entry(&dict, b"ColorSpace"), Some(&name("DeviceGray")));
        assert_eq!(data, vec![0, 255]);
    }

    #[test]
    fn default_rgb_and_default_cmyk_are_used_as_conversion_sources() {
        let srgb_icc = crate::images::srgb_icc_profile();
        let converter = converter_with(ColorConversion::Destination, "coated-cmyk");
        // DefaultRGB: DeviceRGB content converts through the DefaultRGB
        // profile, and the DefaultRGB/DefaultCMYK entries are removed.
        let mut document = doc_with(
            Some("1 0 0 rg 0 0 10 10 re f 1 0 0 0 k 0 0 5 5 re f"),
            Some(resource_dict(vec![(
                "DefaultRGB",
                Value::Array(vec![name("ICCBased"), ref_to(5)]),
            )])),
        );
        document.insert(Object::indirect(icc_stream_value(&srgb_icc, 3), 5, 0));
        let report = convert_document_colors(&mut document, &converter).unwrap();
        assert!(report.operators >= 2, "{report:?}");
        let page = document.page(0).unwrap();
        let spaces = page.resources().unwrap().get(b"ColorSpace").unwrap();
        assert!(spaces.get(b"DefaultRGB").is_none(), "DefaultRGB removed");
        let rewritten = content_string(&document);
        assert!(rewritten.contains(" k"), "{rewritten}");
        // The DefaultRGB profile's sRGB conversion matches the built-in sRGB.
        let red = converter.convert_rgb([1.0, 0.0, 0.0]).unwrap();
        let fills = numbers_after(&rewritten, "k");
        for (got, want) in fills[0].iter().zip(red) {
            assert!((got - f64::from(want)).abs() < 0.002);
        }

        // Destination conversion of an ICCBased CMYK DefaultCMYK: source
        // is the DefaultCMYK profile, not the working space.
        let cmyk_profile = {
            let mut bytes = eikopixel_cms::builtin::COATED_CMYK_ICC.to_vec();
            bytes[8] = 2;
            bytes
        };
        let mut document = doc_with(
            Some("0 0 0 1 k 0 0 10 10 re f"),
            Some(resource_dict(vec![(
                "DefaultCMYK",
                Value::Array(vec![name("ICCBased"), ref_to(5)]),
            )])),
        );
        document.insert(Object::indirect(icc_stream_value(&cmyk_profile, 4), 5, 0));
        let destination = converter_with(ColorConversion::Destination, "coated-fogra39");
        convert_document_colors(&mut document, &destination).unwrap();
        let rewritten = content_string(&document);
        let fills = numbers_after(&rewritten, "k");
        let expected: [f32; 4] = destination
            .convert_cmyk_from_profile(Some(&cmyk_profile), [0.0, 0.0, 0.0, 1.0], None)
            .expect("converts");
        for (got, want) in fills[0].iter().zip(expected) {
            assert!(
                (got - f64::from(want)).abs() < 0.002,
                "{fills:?} vs {expected:?}"
            );
        }
        let page = document.page(0).unwrap();
        let spaces = page.resources().unwrap().get(b"ColorSpace").unwrap();
        assert!(spaces.get(b"DefaultCMYK").is_none());
    }

    #[test]
    fn rgb_shading_converts_function_and_space() {
        let converter = converter_with(ColorConversion::Destination, "");
        let mut document = doc_with(
            Some("/Sh0 sh"),
            Some(val_dict(vec![(
                "Shading",
                val_dict(vec![("Sh0", ref_to(5))]),
            )])),
        );
        document.insert(Object::indirect(
            Value::Stream {
                dict: vec![
                    (name("ShadingType"), Value::Integer(2)),
                    (name("ColorSpace"), name("DeviceRGB")),
                    (
                        name("Coords"),
                        Value::Array(vec![
                            Value::Integer(0),
                            Value::Integer(0),
                            Value::Integer(100),
                            Value::Integer(0),
                        ]),
                    ),
                    (
                        name("Function"),
                        val_dict(vec![
                            ("FunctionType", Value::Integer(2)),
                            (
                                "Domain",
                                Value::Array(vec![Value::Integer(0), Value::Integer(1)]),
                            ),
                            (
                                "C0",
                                Value::Array(vec![
                                    Value::Integer(0),
                                    Value::Integer(0),
                                    Value::Integer(0),
                                ]),
                            ),
                            (
                                "C1",
                                Value::Array(vec![
                                    Value::Integer(1),
                                    Value::Integer(0),
                                    Value::Integer(0),
                                ]),
                            ),
                            ("N", Value::Integer(1)),
                        ]),
                    ),
                ],
                bytes: vec![],
            },
            5,
            0,
        ));
        let report = convert_document_colors(&mut document, &converter).unwrap();
        assert_eq!(report.shadings, 1, "{report:?}");
        let Some(Value::Stream { dict, .. }) = document.object(5, 0).map(|o| &o.value) else {
            panic!("shading")
        };
        assert_eq!(dict_entry(dict, b"ColorSpace"), Some(&name("DeviceCMYK")));
        let Value::Reference { oid, .. } = dict_entry(dict, b"Function").unwrap() else {
            panic!("function ref")
        };
        let Some(Value::Stream {
            dict: fn_dict,
            bytes,
        }) = document.object(*oid, 0).map(|o| &o.value)
        else {
            panic!("fn stream")
        };
        assert_eq!(
            dict_entry(fn_dict, b"FunctionType"),
            Some(&Value::Integer(0))
        );
        assert_eq!(bytes.len(), 257 * 8);
        let last = &bytes[256 * 8..];
        let red = converter.convert_rgb([1.0, 0.0, 0.0]).unwrap();
        for (channel, want) in red.iter().enumerate() {
            let at = channel * 2;
            let got = u16::from_be_bytes([last[at], last[at + 1]]) as f32 / 65535.0;
            assert!((got - want).abs() < 0.01);
        }
    }

    #[test]
    fn convert_document_to_destination_sets_the_output_intent() {
        let mut document = doc_with(Some("1 0 0 rg 0 0 10 10 re f"), None);
        let opts = options(ColorConversion::Destination, "coated-fogra39");
        let report = convert_document_to_destination(&mut document, &opts).unwrap();
        let intent = report.output_intent.unwrap();
        assert_eq!(intent.kind, crate::prepress::OutputIntentKind::PdfX);
        assert_eq!(intent.condition_identifier, "FOGRA39");
        assert_eq!(intent.channels, 4);
        assert_eq!(
            intent.profile,
            eikopixel_cms::builtin::COATED_FOGRA39_ICC.to_vec()
        );
        let bytes = crate::writer::write(&document).unwrap();
        let parsed = crate::parse(&bytes).unwrap();
        let catalog = parsed.catalog().unwrap();
        let Value::Array(intents) = catalog.get(b"OutputIntents").unwrap() else {
            panic!("output intents")
        };
        assert_eq!(intents.len(), 1);
        let Value::Reference { oid, .. } = intents[0] else {
            panic!("intent ref")
        };
        let intent_dict = &parsed.object(oid, 0).unwrap().value;
        assert_eq!(intent_dict.get(b"S"), Some(&name("GTS_PDFX")));
        // The destination profile is the intent's DestOutputProfile.
        let Value::Reference {
            oid: profile_oid, ..
        } = intent_dict.get(b"DestOutputProfile").unwrap()
        else {
            panic!("profile ref")
        };
        let Some(Value::Stream {
            bytes: profile_bytes,
            ..
        }) = parsed.object(*profile_oid, 0).map(|o| &o.value)
        else {
            panic!("profile stream")
        };
        assert_eq!(profile_bytes, &eikopixel_cms::builtin::COATED_FOGRA39_ICC);
        // And the RGB content is gone.
        assert!(!content_string(&parsed).contains(" rg"));
    }

    #[test]
    fn inline_rgb_image_converts_to_device_cmyk() {
        // BI /W 2 /H 1 /CS /RGB /BPC 8 ID <red, blue> EI
        let mut raw = b"BI /W 2 /H 1 /CS /RGB /BPC 8 ID ".to_vec();
        raw.extend_from_slice(&[255, 0, 0, 0, 0, 255]);
        raw.extend_from_slice(b"\nEI\n");
        let mut doc = doc_with(None, None);
        doc.insert(Object::indirect(
            Value::Stream {
                dict: vec![],
                bytes: raw,
            },
            4,
            0,
        ));
        if let Value::Dictionary(entries) = &mut doc.objects.get_mut(&3).unwrap().value {
            put(entries, b"Contents", ref_to(4));
        }
        let converter = converter_with(ColorConversion::Destination, "");
        let report = convert_document_colors(&mut doc, &converter).unwrap();
        assert_eq!(report.images, 1, "{report:?}");
        let rewritten = doc.page(0).unwrap().content_bytes().unwrap();
        let items = parse_content(&rewritten).unwrap();
        let ContentItem::InlineImage(image) = &items[0] else {
            panic!("inline image")
        };
        assert_eq!(
            image
                .header
                .iter()
                .find(|(k, _)| k == b"ColorSpace")
                .map(|(_, v)| v),
            Some(&name("DeviceCMYK"))
        );
        let decoded = hex_to_bytes(&image.data);
        assert_eq!(decoded.len(), 8);
        let red = converter.convert_rgb([1.0, 0.0, 0.0]).unwrap();
        let blue = converter.convert_rgb([0.0, 0.0, 1.0]).unwrap();
        for (got, want) in decoded[..4].iter().zip(red) {
            assert!((f32::from(*got) - want * 255.0).abs() <= 1.0);
        }
        for (got, want) in decoded[4..8].iter().zip(blue) {
            assert!((f32::from(*got) - want * 255.0).abs() <= 1.0);
        }
    }

    fn hex_to_bytes(data: &[u8]) -> Vec<u8> {
        let text: String = data
            .iter()
            .take_while(|b| **b != b'>')
            .map(|b| *b as char)
            .collect();
        (0..text.len() / 2)
            .map(|i| u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn dct_rgb_image_converts_to_device_cmyk() {
        let surface = eikopixel::Surface::from_rgb8(2, 1, vec![255, 0, 0, 0, 0, 255]).unwrap();
        let (jpeg, _) = eikopixel_jpeg::encode(
            &surface,
            &eikopixel_jpeg::EncodeOptions {
                quality: 100,
                chroma_subsampling: eikopixel_jpeg::ChromaSubsampling::R444,
                ..eikopixel_jpeg::EncodeOptions::default()
            },
        )
        .unwrap();
        let mut document = doc_with(
            Some("q 2 0 0 1 0 0 cm /Im0 Do Q"),
            Some(val_dict(vec![(
                "XObject",
                val_dict(vec![("Im0", ref_to(5))]),
            )])),
        );
        document.insert(Object::indirect(
            Value::Stream {
                dict: vec![
                    (name("Type"), name("XObject")),
                    (name("Subtype"), name("Image")),
                    (name("Width"), Value::Integer(2)),
                    (name("Height"), Value::Integer(1)),
                    (name("ColorSpace"), name("DeviceRGB")),
                    (name("BitsPerComponent"), Value::Integer(8)),
                    (name("Filter"), name("DCTDecode")),
                ],
                bytes: jpeg,
            },
            5,
            0,
        ));
        let converter = converter_with(ColorConversion::Destination, "");
        let report = convert_document_colors(&mut document, &converter).unwrap();
        assert_eq!(report.images, 1, "{report:?}");
        let (dict, data) = decoded_image(&document, 5);
        assert_eq!(dict_entry(&dict, b"ColorSpace"), Some(&name("DeviceCMYK")));
        assert_eq!(dict_entry(&dict, b"Filter"), Some(&name("FlateDecode")));
        assert_eq!(data.len(), 8);
        let red = converter.convert_rgb([1.0, 0.0, 0.0]).unwrap();
        let blue = converter.convert_rgb([0.0, 0.0, 1.0]).unwrap();
        for (got, want) in data[..4].iter().zip(red) {
            assert!((f32::from(*got) - want * 255.0).abs() <= 16.0);
        }
        for (got, want) in data[4..8].iter().zip(blue) {
            assert!((f32::from(*got) - want * 255.0).abs() <= 16.0);
        }
    }

    #[test]
    fn a_shared_indirect_colour_space_converts_on_both_pages() {
        let srgb_icc = crate::images::srgb_icc_profile();
        let mut document = Document::default();
        document.insert(Object::indirect(
            val_dict(vec![("Type", name("Catalog")), ("Pages", ref_to(2))]),
            1,
            0,
        ));
        document.insert(Object::indirect(
            val_dict(vec![
                ("Type", name("Pages")),
                ("Kids", Value::Array(vec![ref_to(3), ref_to(4)])),
                ("Count", Value::Integer(2)),
            ]),
            2,
            0,
        ));
        for (index, oid) in [3i64, 4i64].into_iter().enumerate() {
            let content_oid = 7 + index as i64;
            document.insert(Object::indirect(
                val_dict(vec![
                    ("Type", name("Page")),
                    ("Parent", ref_to(2)),
                    (
                        "MediaBox",
                        Value::Array(vec![
                            Value::Integer(0),
                            Value::Integer(0),
                            Value::Integer(100),
                            Value::Integer(100),
                        ]),
                    ),
                    ("Resources", ref_to(5)),
                    ("Contents", ref_to(content_oid)),
                ]),
                oid,
                0,
            ));
        }
        document.insert(Object::indirect(
            val_dict(vec![(
                "ColorSpace",
                val_dict(vec![(
                    "CS0",
                    Value::Array(vec![name("ICCBased"), ref_to(6)]),
                )]),
            )]),
            5,
            0,
        ));
        document.insert(Object::indirect(
            Value::Stream {
                dict: vec![(name("N"), Value::Integer(3))],
                bytes: srgb_icc,
            },
            6,
            0,
        ));
        for oid in [7i64, 8i64] {
            document.insert(Object::indirect(
                Value::Stream {
                    dict: vec![],
                    bytes: b"/CS0 cs 1 0 0 scn 0 0 10 10 re f".to_vec(),
                },
                oid,
                0,
            ));
        }
        document.trailer = Some(val_dict(vec![("Root", ref_to(1))]));
        let converter = converter_with(ColorConversion::Destination, "");
        let report = convert_document_colors(&mut document, &converter).unwrap();
        assert_eq!(report.colour_spaces, 1, "{report:?}");
        let red = converter.convert_rgb([1.0, 0.0, 0.0]).unwrap();
        for index in 0..2 {
            let content = content_string(&document);
            let _ = content;
            let page = document.page(index).unwrap();
            let text = String::from_utf8(page.content_bytes().unwrap()).unwrap();
            let numbers = numbers_after(&text, "scn");
            assert_eq!(numbers[0].len(), 4, "page {index}: {text}");
            for (got, want) in numbers[0].iter().zip(red) {
                assert!((got - f64::from(want)).abs() < 0.002);
            }
            let spaces = page.resources().unwrap().get(b"ColorSpace").unwrap();
            assert_eq!(spaces.get(b"CS0"), Some(&name("DeviceCMYK")));
        }
    }

    #[test]
    fn colour_space_state_carries_from_rg_and_k_to_following_scn() {
        let converter = converter_with(ColorConversion::Destination, "coated-cmyk");
        let mut document = doc_with(
            Some("1 0 0 rg 0 1 0 scn 0.2 0.3 0.4 0.5 k 0.6 0.7 0.8 0.9 scn"),
            None,
        );
        convert_document_colors(&mut document, &converter).unwrap();
        let rewritten = content_string(&document);
        let scn = numbers_after(&rewritten, "scn");
        assert_eq!(scn.len(), 2, "{rewritten}");
        let green = converter.convert_rgb([0.0, 1.0, 0.0]).unwrap();
        for (got, want) in scn[0].iter().zip(green) {
            assert!(
                (got - f64::from(want)).abs() < 0.002,
                "{scn:?} vs {green:?}"
            );
        }
        let second = converter.convert_cmyk([0.6, 0.7, 0.8, 0.9]).unwrap();
        for (got, want) in scn[1].iter().zip(second) {
            assert!((got - f64::from(want)).abs() < 0.002);
        }
        let k = numbers_after(&rewritten, "k");
        assert_eq!(k.len(), 2, "{rewritten}");
        let red = converter.convert_rgb([1.0, 0.0, 0.0]).unwrap();
        for (got, want) in k[0].iter().zip(red) {
            assert!((got - f64::from(want)).abs() < 0.002);
        }
        let first_cmyk = converter.convert_cmyk([0.2, 0.3, 0.4, 0.5]).unwrap();
        for (got, want) in k[1].iter().zip(first_cmyk) {
            assert!((got - f64::from(want)).abs() < 0.002);
        }
    }
}
