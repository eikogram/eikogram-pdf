//! PDF/X-1a:2003 preparation: colour conversion into the output intent's
//! CMYK, spot/overprint preservation, and flattening of the tractable
//! transparency cases, with typed named blockers for anything that stays.
//!
//! DesignCraft's PDF/X-1a export flattens a PDF/X-4 print file through
//! `craft-prepress` (a display-list flattener with rasterisation). This
//! crate has no rasteriser, so [`prepare_pdfx1a`] performs the parts that
//! are exact on the COS document model and refuses the rest with named
//! blockers:
//!
//! Flattened:
//!
//! * ExtGState entries that are not transparency: `/ca` or `/CA` of 1, `/BM
//!   /Normal`, `/SMask /None` are removed.
//! * Opaque, non-knockout transparency groups (`/Group /S /Transparency`
//!   with `/K` false and no transparency inside) are removed; an opaque
//!   group with Normal blending is the same as its content.
//! * An image's `/SMask` whose alpha samples are all opaque is removed.
//! * `/Interpolate true` on image XObjects is removed (PDF/X-1a forbids
//!   interpolation).
//!
//! Converted (through [`super::color`]):
//!
//! * Content colour operators (`rg`/`RG`, `k`/`K` when converting CMYK,
//!   `cs`/`CS`, `sc`/`scn`, `SC`/`SCN`) in DeviceRGB, ICCBased, CalRGB,
//!   CalGray, Lab and Indexed colour spaces become DeviceCMYK, DeviceGray
//!   or a converted Separation/DeviceN alternate.
//! * Resource colour spaces, image XObjects (RGB, ICCBased, Lab and
//!   Indexed palettes; 8- and 16-bit; Flate/LZW/ASCII85/ASCIIHex/
//!   RunLength or DCT JPEG streams), inline images, soft-mask forms and
//!   shadings.
//! * Spot inks (`/Separation`, `/DeviceN` over DeviceCMYK/DeviceGray)
//!   keep their names and alternates; overprint (`/op`, `/OP`, `/OPM`)
//!   is preserved.
//!
//! Blocked (typed [`Pdfx1aBlocker`] codes):
//!
//! * `transparency-group` — a transparency group that cannot be removed
//!   (knockout, or with transparency inside)
//! * `transparency-soft-mask` — an ExtGState `/SMask` or a non-opaque
//!   image `/SMask`
//! * `transparency-constant-alpha` — `/ca` or `/CA` below 1
//! * `transparency-blend-mode` — a blend mode other than Normal
//! * `colour-device-rgb` — DeviceRGB paint, image, shading or inline
//!   image that could not be converted
//! * `colour-icc-based`, `colour-calibrated` — an ICCBased, CalRGB,
//!   CalGray or Lab colour space that could not be converted
//! * `colour-alternate-space` — a Separation/DeviceN alternate that is
//!   not DeviceCMYK/DeviceGray and could not be converted
//! * `colour-nchannel` — an NChannel DeviceN attribute
//! * `colour-shading` — a shading whose colour function could not be
//!   converted (a shading left in RGB is also reported as
//!   `colour-device-rgb` with "RGB gradients")
//! * `image-unconvertible` — an image's samples or palette could not be
//!   decoded, converted or re-encoded
//! * `destination-profile` — the output intent profile cannot be parsed
//!   for colour conversion while the document needs conversion
//! * `font-unembedded` — a font used for visible text is not embedded
//! * `content-unreadable` — a content stream could not be decoded or
//!   parsed
//! * `shared-form-context` — a resource-less Form XObject or tiling
//!   pattern used from scopes with different colour spaces
//!
//! A fully-convertible, flat document has no blockers and passes the
//! existing [`super::pdfx::write_pdfx1a`] and
//! [`super::pdfx::check_pdfx1a`] checks.

use eikogram::LossReport;

use crate::error::{Error, Result};
use crate::filters;
use crate::model::{Document, Value};

use super::color::{
    self, convert_document_colors, dict_entry, integer_of, resolve, resolve_owned, CmykConverter,
    ColorConversion, ColorConversionOptions, ColorConversionReport,
};
use super::pdfx::{self, icc_header, OutputIntent, OutputIntentKind};
use super::put;

/// A reason PDF/X-1a:2003 preparation could not make the document ready.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pdfx1aBlocker {
    /// Stable machine-readable code (`transparency-soft-mask`,
    /// `colour-device-rgb`, ...).
    pub code: String,
    /// Human-readable detail, naming the page or object when known.
    pub detail: String,
}

impl Pdfx1aBlocker {
    fn new(code: &str, detail: impl Into<String>) -> Self {
        Self {
            code: code.to_string(),
            detail: detail.into(),
        }
    }
}

impl std::fmt::Display for Pdfx1aBlocker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.detail)
    }
}

/// Options for [`prepare_pdfx1a`].
#[derive(Clone, Debug)]
pub struct Pdfx1aOptions {
    /// The PDF/X output intent the file will carry. Its CMYK profile is
    /// the destination of the colour conversion unless the colour
    /// settings name another destination.
    pub output_intent: OutputIntent,
    /// Colour conversion settings. `ColorConversion::None` and
    /// `PreserveNumbers` both convert RGB and calibrated colour to the
    /// destination while keeping CMYK numbers; `Destination` also converts
    /// working-space CMYK into the destination profile.
    pub color: ColorConversionOptions,
    /// Flatten the tractable transparency cases. Default `true`.
    pub flatten: bool,
}

impl Pdfx1aOptions {
    /// Options for `output_intent` with the default colour conversion
    /// (RGB → the intent's CMYK, CMYK numbers preserved) and flattening on.
    pub fn new(output_intent: OutputIntent) -> Self {
        Self {
            output_intent,
            color: ColorConversionOptions::default(),
            flatten: true,
        }
    }

    /// Replace the colour conversion settings.
    pub fn with_color(mut self, color: ColorConversionOptions) -> Self {
        self.color = color;
        self
    }

    /// Turn flattening on or off.
    pub fn with_flatten(mut self, flatten: bool) -> Self {
        self.flatten = flatten;
        self
    }
}

/// What [`prepare_pdfx1a`] did and what remains.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Pdfx1aReport {
    /// Losses recorded by the colour conversion.
    pub losses: LossReport,
    /// Typed reasons the document is not yet a PDF/X-1a:2003 file. Empty
    /// when the document is ready for `write_pdfx1a`.
    pub blockers: Vec<Pdfx1aBlocker>,
    /// Human-readable notes about what was flattened or converted.
    pub warnings: Vec<String>,
    /// Content-stream colour operators rewritten.
    pub converted_operators: usize,
    /// Image XObjects (and inline images) converted.
    pub converted_images: usize,
    /// Resource colour spaces rewritten.
    pub converted_colour_spaces: usize,
    /// Shadings converted.
    pub converted_shadings: usize,
    /// Transparency constructs removed (no-op ExtGState entries, opaque
    /// groups, opaque soft masks, interpolation).
    pub flattened: usize,
}

impl Pdfx1aReport {
    /// Whether the document is ready for `write_pdfx1a` (no blockers).
    pub fn is_ready(&self) -> bool {
        self.blockers.is_empty()
    }

    fn add_blocker(&mut self, blocker: Pdfx1aBlocker) {
        if !self
            .blockers
            .iter()
            .any(|existing| existing.code == blocker.code && existing.detail == blocker.detail)
        {
            self.blockers.push(blocker);
        }
    }
}

fn invalid(message: impl Into<String>) -> Error {
    Error::Validation {
        field_name: Some("PDF/X-1a".into()),
        predicate_name: None,
        message: message.into(),
    }
}

fn is_encrypted(document: &Document) -> bool {
    document
        .trailer
        .as_ref()
        .and_then(|trailer| trailer.get(b"Encrypt"))
        .is_some()
}

fn validate_intent(intent: &OutputIntent) -> Result<()> {
    if intent.kind != OutputIntentKind::PdfX {
        return Err(invalid("PDF/X-1a needs a PDF/X (GTS_PDFX) output intent"));
    }
    let header = icc_header(&intent.profile)
        .ok_or_else(|| invalid("the output intent profile is not an ICC profile"))?;
    if &header.color_space != b"CMYK" {
        return Err(invalid(
            "the output intent profile is not CMYK; PDF/X-1a print output needs a CMYK profile",
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Flattening pass.
// ---------------------------------------------------------------------------

/// Every object in the document, ordered by object number so the output is
/// deterministic.
fn ordered_oids(document: &Document) -> Vec<i64> {
    let mut oids: Vec<i64> = document.objects.keys().copied().collect();
    oids.sort_unstable();
    oids
}

/// Clean the no-op ExtGState entries (`/ca` / `/CA` of 1, `/BM /Normal`,
/// `/SMask /None`) from every resource dictionary in the document, and
/// report the ExtGState dictionaries that still carry transparency.
fn clean_extgstates(document: &mut Document) -> (usize, Vec<Pdfx1aBlocker>) {
    let mut flattened = 0usize;
    let mut blockers: Vec<Pdfx1aBlocker> = Vec::new();
    for oid in ordered_oids(document) {
        // R1: this object is itself a resources dictionary.
        if let Some(entries) = color::object_entries(document, oid) {
            if entries
                .iter()
                .any(|(k, _)| matches!(k, Value::Name(n) if n == b"ExtGState"))
            {
                let mut resources = Value::Dictionary(entries);
                let dirty = clean_resources_extgstate(
                    document,
                    &mut resources,
                    &mut flattened,
                    &mut blockers,
                );
                if dirty {
                    if let Some(object) = document.objects.get_mut(&oid) {
                        object.value = resources;
                    }
                }
            }
        }
        // R2: this object has an inline `/Resources` dictionary.
        let resource_entry_value = color::object_entries(document, oid)
            .and_then(|entries| dict_entry(&entries, b"Resources").cloned());
        if let Some(value) = resource_entry_value {
            if let Some(Value::Dictionary(entries)) = resolve_owned(document, &value) {
                let mut resources = Value::Dictionary(entries);
                let dirty = clean_resources_extgstate(
                    document,
                    &mut resources,
                    &mut flattened,
                    &mut blockers,
                );
                if dirty {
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
            }
        }
    }
    (flattened, blockers)
}

/// Clean ExtGState entries inside one resources dictionary (which may
/// itself live in the document or be inline). Returns whether it changed.
fn clean_resources_extgstate(
    document: &mut Document,
    resources: &mut Value,
    flattened: &mut usize,
    blockers: &mut Vec<Pdfx1aBlocker>,
) -> bool {
    let Value::Dictionary(entries) = resources else {
        return false;
    };
    let Some(index) = entries
        .iter()
        .position(|(k, _)| matches!(k, Value::Name(n) if n == b"ExtGState"))
    else {
        return false;
    };
    let mut category = match resolve_owned(document, &entries[index].1) {
        Some(Value::Dictionary(category)) => category,
        _ => return false,
    };
    let mut inline_changed = false;
    let names: Vec<Vec<u8>> = category
        .iter()
        .filter_map(|(k, _)| match k {
            Value::Name(name) => Some(name.clone()),
            _ => None,
        })
        .collect();
    for name in names {
        let Some(raw) = category
            .iter()
            .find(|(k, _)| matches!(k, Value::Name(n) if n == &name))
            .map(|(_, v)| v.clone())
        else {
            continue;
        };
        match raw {
            Value::Reference { oid, .. } => {
                let Some(Value::Dictionary(mut gs)) =
                    document.object(oid, 0).map(|o| o.value.clone())
                else {
                    continue;
                };
                let (changed, cleaned) = clean_extgstate_dict(&gs, blockers);
                gs = cleaned;
                if changed {
                    if let Some(object) = document.objects.get_mut(&oid) {
                        object.value = Value::Dictionary(gs);
                    }
                    *flattened += 1;
                }
            }
            Value::Dictionary(gs) => {
                let (changed, cleaned) = clean_extgstate_dict(&gs, blockers);
                if changed {
                    put(&mut category, &name, Value::Dictionary(cleaned));
                    inline_changed = true;
                    *flattened += 1;
                }
            }
            _ => {}
        }
    }
    if inline_changed {
        put(entries, b"ExtGState", Value::Dictionary(category));
    }
    inline_changed
}

fn clean_extgstate_dict(
    gs: &[(Value, Value)],
    blockers: &mut Vec<Pdfx1aBlocker>,
) -> (bool, Vec<(Value, Value)>) {
    let mut changed = false;
    let mut cleaned = Vec::with_capacity(gs.len());
    for (key, value) in gs {
        let Value::Name(name) = key else {
            cleaned.push((key.clone(), value.clone()));
            continue;
        };
        match name.as_slice() {
            b"ca" | b"CA" => {
                let alpha = match value {
                    Value::Real(n) => *n,
                    Value::Integer(n) => *n as f64,
                    _ => 1.0,
                };
                if alpha < 1.0 {
                    blockers.push(Pdfx1aBlocker::new(
                        "transparency-constant-alpha",
                        format!(
                            "transparency is not allowed in PDF/X-1a: constant opacity (/{name} {alpha})",
                            name = String::from_utf8_lossy(name),
                        ),
                    ));
                    cleaned.push((key.clone(), value.clone()));
                } else {
                    changed = true;
                }
            }
            b"BM" => {
                let normal = match value {
                    Value::Name(n) => n == b"Normal",
                    Value::Array(items) => items
                        .iter()
                        .all(|item| matches!(item, Value::Name(n) if n == b"Normal")),
                    _ => true,
                };
                if normal {
                    changed = true;
                } else {
                    let mode = match value {
                        Value::Name(n) => format!("/{}", String::from_utf8_lossy(n)),
                        Value::Array(items) => items
                            .first()
                            .map(|item| match item {
                                Value::Name(n) => format!("/{}", String::from_utf8_lossy(n)),
                                _ => "?".to_string(),
                            })
                            .unwrap_or_else(|| "?".to_string()),
                        _ => "?".to_string(),
                    };
                    blockers.push(Pdfx1aBlocker::new(
                        "transparency-blend-mode",
                        format!("a blend mode is not allowed in PDF/X-1a: {mode}"),
                    ));
                    cleaned.push((key.clone(), value.clone()));
                }
            }
            b"SMask" => {
                if matches!(value, Value::Name(n) if n == b"None") {
                    changed = true;
                } else {
                    blockers.push(Pdfx1aBlocker::new(
                        "transparency-soft-mask",
                        "a soft mask is not allowed in PDF/X-1a: an ExtGState /SMask",
                    ));
                    cleaned.push((key.clone(), value.clone()));
                }
            }
            _ => cleaned.push((key.clone(), value.clone())),
        }
    }
    (changed, cleaned)
}

/// Strip no-op `/SMask /None` entries and opaque image `/SMask`s, and
/// remove `/Interpolate true` from image XObjects.
fn flatten_images(document: &mut Document) -> (usize, Vec<String>, LossReport) {
    let mut flattened = 0usize;
    let mut warnings = Vec::new();
    let mut losses = LossReport::faithful();
    for oid in ordered_oids(document) {
        let Some((mut dict, bytes)) = color::stream_of(document, oid) else {
            continue;
        };
        if !matches!(dict_entry(&dict, b"Subtype"), Some(Value::Name(n)) if n == b"Image") {
            continue;
        }
        let mut changed = false;
        // /Interpolate true is forbidden in PDF/X output.
        if dict_entry(&dict, b"Interpolate") == Some(&Value::Boolean(true)) {
            dict.retain(|(k, _)| !matches!(k, Value::Name(n) if n == b"Interpolate"));
            changed = true;
            losses.push(
                "image-interpolate-removed",
                format!("image object {oid}: /Interpolate true was removed (PDF/X-1a forbids interpolation)"),
            );
        }
        if let Some(smask) = dict_entry(&dict, b"SMask").cloned() {
            match &smask {
                Value::Name(name) if name == b"None" => {
                    dict.retain(|(k, _)| !matches!(k, Value::Name(n) if n == b"SMask"));
                    changed = true;
                }
                Value::Reference { oid: smask_oid, .. } => {
                    let smask_oid = *smask_oid;
                    if let Some((sdict, sbytes)) = color::stream_of(document, smask_oid) {
                        if let Ok(data) = filters::decode_stream(&sdict, &sbytes) {
                            if smask_opaque(&sdict, &data) == Some(true) {
                                dict.retain(|(k, _)| !matches!(k, Value::Name(n) if n == b"SMask"));
                                changed = true;
                                flattened += 1;
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if changed {
            color::set_stream(document, oid, dict, bytes);
            let _ = &mut warnings;
        }
    }
    (flattened, warnings, losses)
}

/// Whether every sample of a soft mask is opaque (`Some(true)`), not
/// (`Some(false)`), or the mask couldn't be read (`None`, meaning the
/// soft-mask blocker stands).
fn smask_opaque(sdict: &[(Value, Value)], data: &[u8]) -> Option<bool> {
    let bits = dict_entry(sdict, b"BitsPerComponent")
        .and_then(integer_of)
        .unwrap_or(8);
    let decode = match dict_entry(sdict, b"Decode") {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|value| match value {
                Value::Integer(n) => Some(*n as f64),
                Value::Real(n) => Some(*n),
                _ => None,
            })
            .collect::<Vec<f64>>(),
        _ => Vec::new(),
    };
    let (d0, d1) = if decode.len() >= 2 {
        (decode[0], decode[1])
    } else {
        (0.0, 1.0)
    };
    let samples: Vec<f64> = match bits {
        8 => data.iter().map(|v| f64::from(*v) / 255.0).collect(),
        16 => data
            .chunks_exact(2)
            .map(|b| f64::from(u16::from_be_bytes([b[0], b[1]])) / 65535.0)
            .collect(),
        1 => {
            let mut values = Vec::with_capacity(data.len() * 8);
            for byte in data {
                for bit in (0..8).rev() {
                    values.push(f64::from((byte >> bit) & 1));
                }
            }
            values
        }
        _ => return None,
    };
    if samples.is_empty() {
        return None;
    }
    let mut all_opaque = true;
    for sample in samples {
        let alpha = (d0 + sample * (d1 - d0)).clamp(0.0, 1.0);
        if alpha < 0.999 {
            all_opaque = false;
            break;
        }
    }
    Some(all_opaque)
}

/// Whether the content of a scope (page content or a Form XObject) uses
/// any transparency after the no-op entries were cleaned: an ExtGState
/// with alpha, blend mode or soft mask, an image with an `/SMask`, or a
/// nested transparency group. Unresolvable `gs`/`Do` names are treated as
/// transparency (the safe side for a group decision).
fn scope_uses_transparency(
    document: &Document,
    content: &[u8],
    resources: Option<&Value>,
    depth: usize,
    seen: &mut std::collections::HashSet<i64>,
) -> bool {
    if depth > 16 {
        return true;
    }
    let Ok(items) = crate::content::parse_content(content) else {
        return true;
    };
    for item in items {
        let operation = match item {
            crate::content::ContentItem::InlineImage(_) => continue,
            crate::content::ContentItem::Operator(operation) => operation,
        };
        let last_name = || match operation.operands.last() {
            Some(Value::Name(name)) => Some(name.clone()),
            _ => None,
        };
        match operation.operator.as_slice() {
            b"gs" => {
                let Some(name) = last_name() else {
                    continue;
                };
                let Some(gs) = color::resource_in(document, resources, b"ExtGState", &name) else {
                    return true;
                };
                if gs_has_transparency(document, gs) {
                    return true;
                }
            }
            b"Do" => {
                let Some(name) = last_name() else {
                    continue;
                };
                let Some(raw) = color::resource_entry(document, resources, b"XObject", &name)
                else {
                    return true;
                };
                if let Value::Reference { oid, .. } = raw {
                    if !seen.insert(*oid) {
                        continue;
                    }
                }
                let Some(value) = resolve(document, raw) else {
                    return true;
                };
                match value.get(b"Subtype") {
                    Some(Value::Name(subtype)) if subtype == b"Image" => {
                        if let Some(smask) = value.get(b"SMask") {
                            if !matches!(smask, Value::Name(n) if n == b"None") {
                                return true;
                            }
                        }
                    }
                    Some(Value::Name(subtype)) if subtype == b"Form" => {
                        let Value::Stream { dict, bytes } = value else {
                            continue;
                        };
                        if let Some(group) = dict_entry(dict, b"Group") {
                            if let Some(group) = resolve(document, group) {
                                if matches!(group.get(b"S"), Some(Value::Name(n)) if n == b"Transparency")
                                {
                                    return true;
                                }
                            }
                        }
                        let own = dict_entry(dict, b"Resources");
                        let child_resources = match own {
                            Some(resources) => resolve(document, resources),
                            None => resources,
                        };
                        if let Ok(data) = filters::decode_stream(dict, bytes) {
                            if scope_uses_transparency(
                                document,
                                &data,
                                child_resources,
                                depth + 1,
                                seen,
                            ) {
                                return true;
                            }
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
    false
}

fn gs_has_transparency(document: &Document, gs: &Value) -> bool {
    let Some(_) = resolve(document, gs) else {
        return true;
    };
    let gs = resolve(document, gs).unwrap();
    for key in [&b"ca"[..], b"CA"] {
        if let Some(value) = gs.get(key) {
            let alpha = match value {
                Value::Real(n) => *n,
                Value::Integer(n) => *n as f64,
                _ => 1.0,
            };
            if alpha < 1.0 {
                return true;
            }
        }
    }
    if let Some(value) = gs.get(b"BM") {
        let normal = match value {
            Value::Name(n) => n == b"Normal",
            Value::Array(items) => items
                .iter()
                .all(|item| matches!(item, Value::Name(n) if n == b"Normal")),
            _ => true,
        };
        if !normal {
            return true;
        }
    }
    if let Some(value) = gs.get(b"SMask") {
        if !matches!(value, Value::Name(n) if n == b"None") {
            return true;
        }
    }
    false
}

/// Remove opaque, non-knockout transparency groups; report the ones that
/// stay.
fn flatten_opaque_groups(document: &mut Document) -> (usize, Vec<Pdfx1aBlocker>) {
    let mut flattened = 0usize;
    let mut blockers = Vec::new();
    let pages: Vec<(i64, usize)> = color::page_scopes(document)
        .into_iter()
        .enumerate()
        .map(|(index, page)| (page.page_oid, index))
        .collect();
    let page_oids: std::collections::HashSet<i64> = pages.iter().map(|(oid, _)| *oid).collect();
    for oid in ordered_oids(document) {
        let is_page = page_oids.contains(&oid);
        let is_form = !is_page
            && matches!(
                color::object_entries(document, oid)
                    .and_then(|entries| dict_entry(&entries, b"Subtype").cloned()),
                Some(Value::Name(name)) if name == b"Form"
            );
        if !is_form && !is_page {
            continue;
        }
        // The Group dictionary of a page (its object dictionary) or a form
        // (its stream dictionary).
        let (group_value, resources_owned, content) = if is_page {
            let Some(entries) = color::object_entries(document, oid) else {
                continue;
            };
            let Some(group) = dict_entry(&entries, b"Group").cloned() else {
                continue;
            };
            let index = pages
                .iter()
                .find(|(page_oid, _)| *page_oid == oid)
                .map(|(_, index)| *index)
                .unwrap_or(0);
            let page = document.page(index);
            let resources = page.as_ref().and_then(|page| page.resources().cloned());
            let content = page.and_then(|page| page.content_bytes().ok());
            (group, resources, content)
        } else {
            let Some((dict, bytes)) = color::stream_of(document, oid) else {
                continue;
            };
            let Some(group) = dict_entry(&dict, b"Group").cloned() else {
                continue;
            };
            let resources =
                dict_entry(&dict, b"Resources").and_then(|value| resolve_owned(document, value));
            let content = filters::decode_stream(&dict, &bytes).ok();
            (group, resources, content)
        };
        let Some(Value::Dictionary(group_entries)) = resolve_owned(document, &group_value) else {
            continue;
        };
        if !matches!(dict_entry(&group_entries, b"S"), Some(Value::Name(n)) if n == b"Transparency")
        {
            continue;
        }
        if dict_entry(&group_entries, b"K") == Some(&Value::Boolean(true)) {
            blockers.push(Pdfx1aBlocker::new(
                "transparency-group",
                "a transparency group is not allowed in PDF/X-1a: a knockout group (/K true)",
            ));
            continue;
        }
        let Some(content) = content else {
            blockers.push(Pdfx1aBlocker::new(
                "transparency-group",
                "a transparency group is not allowed in PDF/X-1a: its content couldn't be read",
            ));
            continue;
        };
        let mut seen = std::collections::HashSet::new();
        if scope_uses_transparency(document, &content, resources_owned.as_ref(), 0, &mut seen) {
            blockers.push(Pdfx1aBlocker::new(
                "transparency-group",
                "a transparency group is not allowed in PDF/X-1a: it contains transparency",
            ));
            continue;
        }
        // Opaque, normal group: drop the `/Group` dictionary.
        if is_page {
            if let Some(object) = document.objects.get_mut(&oid) {
                if let Value::Dictionary(entries) = &mut object.value {
                    entries.retain(|(k, _)| !matches!(k, Value::Name(n) if n == b"Group"));
                }
            }
        } else if let Some((dict, bytes)) = color::stream_of(document, oid) {
            let dict: Vec<(Value, Value)> = dict
                .into_iter()
                .filter(|(k, _)| !matches!(k, Value::Name(n) if n == b"Group"))
                .collect();
            color::set_stream(document, oid, dict, bytes);
        }
        flattened += 1;
    }
    (flattened, blockers)
}

// ---------------------------------------------------------------------------
// Blocker scan.
// ---------------------------------------------------------------------------

fn add_blocker(list: &mut Vec<Pdfx1aBlocker>, code: &str, detail: String) {
    if !list
        .iter()
        .any(|existing| existing.code == code && existing.detail == detail)
    {
        list.push(Pdfx1aBlocker::new(code, detail));
    }
}

fn scan_transparency(document: &Document) -> Vec<Pdfx1aBlocker> {
    fn scan_value(value: &Value, blockers: &mut Vec<Pdfx1aBlocker>, depth: usize) {
        if depth > 32 {
            return;
        }
        match value {
            Value::Dictionary(entries) => scan_entries(entries, blockers, depth),
            Value::Array(items) => {
                for item in items {
                    scan_value(item, blockers, depth + 1);
                }
            }
            Value::Stream { dict, .. } => scan_entries(dict, blockers, depth),
            _ => {}
        }
    }
    fn scan_entries(entries: &[(Value, Value)], blockers: &mut Vec<Pdfx1aBlocker>, depth: usize) {
        for (key, value) in entries {
            if let Value::Name(name) = key {
                match name.as_slice() {
                    b"S" => {
                        if matches!(value, Value::Name(what) if what == b"Transparency") {
                            add_blocker(
                                blockers,
                                "transparency-group",
                                "a transparency group is not allowed in PDF/X-1a".into(),
                            );
                        }
                    }
                    b"BM" => {
                        let (bad, mode) = match value {
                            Value::Name(what) if what != b"Normal" => {
                                (true, format!("/{}", String::from_utf8_lossy(what)))
                            }
                            Value::Array(items) => {
                                let first = items.iter().find_map(|item| match item {
                                    Value::Name(what) if what != b"Normal" => {
                                        Some(format!("/{}", String::from_utf8_lossy(what)))
                                    }
                                    _ => None,
                                });
                                match first {
                                    Some(mode) => (true, mode),
                                    None => (false, String::new()),
                                }
                            }
                            _ => (false, String::new()),
                        };
                        if bad {
                            add_blocker(
                                blockers,
                                "transparency-blend-mode",
                                format!("a blend mode is not allowed in PDF/X-1a: {mode}"),
                            );
                        }
                    }
                    b"ca" | b"CA" => {
                        let alpha = match value {
                            Value::Real(n) => *n,
                            Value::Integer(n) => *n as f64,
                            _ => 1.0,
                        };
                        if alpha < 1.0 {
                            add_blocker(
                                blockers,
                                "transparency-constant-alpha",
                                format!(
                                    "transparency is not allowed in PDF/X-1a: constant opacity (/{name} {alpha})",
                                    name = String::from_utf8_lossy(name),
                                ),
                            );
                        }
                    }
                    b"SMask" => {
                        if !matches!(value, Value::Name(what) if what == b"None") {
                            add_blocker(
                                blockers,
                                "transparency-soft-mask",
                                "a soft mask is not allowed in PDF/X-1a".into(),
                            );
                        }
                    }
                    _ => {}
                }
            }
            scan_value(value, blockers, depth + 1);
        }
    }
    let mut blockers = Vec::new();
    for oid in ordered_oids(document) {
        if let Some(object) = document.object(oid, 0) {
            scan_value(&object.value, &mut blockers, 0);
        }
    }
    blockers
}

fn array_family(document: &Document, value: &Value) -> Option<String> {
    let value = resolve(document, value)?;
    let Value::Array(items) = value else {
        return None;
    };
    let first = items.first().and_then(|item| resolve(document, item))?;
    match first {
        Value::Name(name) => Some(String::from_utf8_lossy(name).into_owned()),
        _ => None,
    }
}

fn alternate_allowed(document: &Document, value: &Value, depth: usize) -> Option<String> {
    if depth > 8 {
        return None;
    }
    let resolved = resolve(document, value)?;
    match resolved {
        Value::Name(name) => match name.as_slice() {
            b"DeviceCMYK" | b"CMYK" | b"DeviceGray" | b"G" | b"Separation" | b"DeviceN" => None,
            other => Some(String::from_utf8_lossy(other).into_owned()),
        },
        Value::Array(items) => {
            let family = array_family(document, resolved)?;
            match family.as_str() {
                "Separation" | "DeviceN" => items
                    .get(2)
                    .and_then(|alt| alternate_allowed(document, alt, depth + 1)),
                other => Some(other.to_string()),
            }
        }
        _ => None,
    }
}

fn scan_colour_spaces(document: &Document) -> Vec<Pdfx1aBlocker> {
    fn scan_value(
        document: &Document,
        value: &Value,
        blockers: &mut Vec<Pdfx1aBlocker>,
        depth: usize,
    ) {
        if depth > 32 {
            return;
        }
        match value {
            Value::Dictionary(entries) => {
                for (_, entry) in entries {
                    scan_value(document, entry, blockers, depth + 1);
                }
            }
            Value::Array(items) => {
                if let Some(family) = array_family(document, value) {
                    match family.as_str() {
                        "ICCBased" => add_blocker(
                            blockers,
                            "colour-icc-based",
                            "an ICC-based (ICCBased) colour space is not allowed in PDF/X-1a"
                                .into(),
                        ),
                        "CalRGB" | "CalGray" | "Lab" => add_blocker(
                            blockers,
                            "colour-calibrated",
                            format!("a {family} colour space is not allowed in PDF/X-1a"),
                        ),
                        "Separation" | "DeviceN" => {
                            if let Some(alt) = items.get(2) {
                                if let Some(what) = alternate_allowed(document, alt, 0) {
                                    add_blocker(
                                        blockers,
                                        "colour-alternate-space",
                                        format!(
                                            "a Separation or DeviceN alternate space ({what}) is not allowed in PDF/X-1a"
                                        ),
                                    );
                                }
                            }
                            if family == "DeviceN" {
                                let attributes =
                                    items.get(4).and_then(|item| resolve(document, item));
                                let nchannel = attributes
                                    .and_then(|attributes| attributes.get(b"Subtype"))
                                    .is_some_and(|subtype| {
                                        matches!(subtype, Value::Name(name) if name == b"NChannel")
                                    });
                                if nchannel {
                                    add_blocker(
                                        blockers,
                                        "colour-nchannel",
                                        "an NChannel DeviceN colour space is not allowed in PDF/X-1a".into(),
                                    );
                                }
                            }
                        }
                        "Indexed" | "I" => {
                            if let Some(base) = items.get(1) {
                                scan_value(document, base, blockers, depth + 1);
                            }
                        }
                        _ => {}
                    }
                }
                for item in items {
                    scan_value(document, item, blockers, depth + 1);
                }
            }
            Value::Stream { dict, .. } => {
                for (_, entry) in dict {
                    scan_value(document, entry, blockers, depth + 1);
                }
            }
            _ => {}
        }
    }
    let mut blockers = Vec::new();
    for oid in ordered_oids(document) {
        if let Some(object) = document.object(oid, 0) {
            scan_value(document, &object.value, &mut blockers, 0);
        }
    }
    blockers
}

/// All blockers remaining in `document` after conversion and flattening.
fn scan_blockers(document: &Document) -> Vec<Pdfx1aBlocker> {
    let mut blockers = scan_transparency(document);
    for blocker in scan_colour_spaces(document) {
        add_blocker(&mut blockers, &blocker.code, blocker.detail);
    }
    for issue in pdfx::rgb_usage_issues(
        document,
        "PDF/X-1a allows only DeviceCMYK, DeviceGray, Separation and DeviceN; DeviceRGB is not allowed",
    ) {
        add_blocker(&mut blockers, "colour-device-rgb", issue);
    }
    for issue in pdfx::unembedded_font_issues(
        document,
        "PDF/X-1a needs every font used for visible text embedded",
    ) {
        add_blocker(&mut blockers, "font-unembedded", issue);
    }
    blockers
}

// ---------------------------------------------------------------------------
// Preparation.
// ---------------------------------------------------------------------------

/// Prepare `document` for PDF/X-1a:2003 in place.
///
/// The document's colours are converted into the output intent's CMYK
/// (see [`Pdfx1aOptions::color`]), spot inks and overprint are preserved,
/// and the tractable transparency cases are flattened (see the module
/// documentation). The document's `GTS_PDFX` OutputIntent is set to
/// `options.output_intent`.
///
/// Returns a [`Pdfx1aReport`] whose `blockers` is empty when the document
/// is ready for `write_pdfx1a`; otherwise each remaining blocker is a
/// typed [`Pdfx1aBlocker`]. An unreadable document structure, an
/// encrypted document or a non-CMYK / non-PDF/X output intent is an error.
pub fn prepare_pdfx1a(document: &mut Document, options: &Pdfx1aOptions) -> Result<Pdfx1aReport> {
    validate_intent(&options.output_intent)?;
    if is_encrypted(document) {
        return Err(invalid("PDF/X-1a cannot be encrypted"));
    }

    let mut report = Pdfx1aReport::default();
    let mut flatten_blockers: Vec<Pdfx1aBlocker> = Vec::new();

    if options.flatten {
        let (cleaned, blockers) = clean_extgstates(document);
        report.flattened += cleaned;
        flatten_blockers.extend(blockers);
        let (images, _warnings, losses) = flatten_images(document);
        report.flattened += images;
        report.losses.merge(losses);
        let (groups, blockers) = flatten_opaque_groups(document);
        report.flattened += groups;
        flatten_blockers.extend(blockers);
    }

    // Colour conversion: the destination is the output intent's profile
    // unless the settings name another destination explicitly.
    let mut conversion = options.color.clone();
    let explicit_destination = conversion.destination_profile.is_some()
        || !matches!(conversion.destination.trim(), "" | color::DOCUMENT_CMYK);
    if !explicit_destination {
        conversion.destination_profile = Some(options.output_intent.profile.clone());
    }
    if conversion.conversion == ColorConversion::None {
        conversion.conversion = ColorConversion::PreserveNumbers;
    }
    let converter = match CmykConverter::with_source(&conversion) {
        Ok(Some(converter)) => Some(converter),
        Ok(None) => None,
        Err(error) => {
            report.warnings.push(format!(
                "PDF/X-1a: the destination profile can't be used for colour conversion: {error}"
            ));
            None
        }
    };
    if let Some(ref converter) = converter {
        let conversion_report: ColorConversionReport =
            convert_document_colors(document, converter)?;
        report.losses.merge(conversion_report.losses);
        report.converted_operators = conversion_report.operators;
        report.converted_images = conversion_report.images;
        report.converted_colour_spaces = conversion_report.colour_spaces;
        report.converted_shadings = conversion_report.shadings;
    }

    for blocker in flatten_blockers {
        report.add_blocker(blocker);
    }
    let blockers = scan_blockers(document);
    let has_colour_blocker = blockers.iter().any(|blocker| {
        matches!(
            blocker.code.as_str(),
            "colour-device-rgb"
                | "colour-icc-based"
                | "colour-calibrated"
                | "colour-alternate-space"
                | "colour-nchannel"
                | "colour-shading"
        )
    });
    if converter.is_none() && has_colour_blocker {
        report.add_blocker(Pdfx1aBlocker::new(
            "destination-profile",
            "the output intent's profile couldn't be used for colour conversion",
        ));
    }
    for blocker in blockers {
        report.add_blocker(blocker);
    }
    // Failures recorded by the conversion (unreadable content, images or
    // shading functions) are blockers too, never silent.
    let mut loss_blockers = Vec::new();
    for entry in report.losses.entries() {
        match entry.code.as_str() {
            "content-unreadable" | "content-parse" => loss_blockers.push(Pdfx1aBlocker::new(
                "content-unreadable",
                entry.detail.clone(),
            )),
            "shading-function" => {
                loss_blockers.push(Pdfx1aBlocker::new("colour-shading", entry.detail.clone()))
            }
            "image-decode" | "image-convert" | "image-bits" | "image-palette" | "image-encode" => {
                loss_blockers.push(Pdfx1aBlocker::new(
                    "image-unconvertible",
                    entry.detail.clone(),
                ))
            }
            _ => {}
        }
    }
    for blocker in loss_blockers {
        report.add_blocker(blocker);
    }
    if report.flattened > 0 {
        report.warnings.push(format!(
            "PDF/X-1a: transparency flattened: {} construct(s) removed",
            report.flattened
        ));
    }

    // The document carries the output intent being prepared for.
    pdfx::set_output_intent(document, &options.output_intent)?;
    Ok(report)
}

/// Format `report`'s blockers as the error message of [`write_pdfx1a`].
pub(crate) fn blockers_message(report: &Pdfx1aReport) -> String {
    report
        .blockers
        .iter()
        .map(|blocker| format!("{} ({})", blocker.detail, blocker.code))
        .collect::<Vec<_>>()
        .join("; ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Object;
    use crate::prepress::color::{
        convert_document_colors, CmykConverter, ColorConversion, ColorConversionOptions,
    };
    use crate::prepress::pdfx::{check_pdfx1a, write_pdfx1a};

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

    /// A real, parseable CMYK ICC profile with its version byte set to 2
    /// (PDF/X-1a, PDF 1.4 allows only ICC v2 profile headers).
    fn v2_cmyk_profile() -> Vec<u8> {
        let mut bytes = eikopixel_cms::builtin::COATED_CMYK_ICC.to_vec();
        bytes[8] = 2;
        bytes
    }

    fn v2_intent() -> OutputIntent {
        OutputIntent::pdfx(v2_cmyk_profile(), "Custom").unwrap()
    }

    /// A synthetic 132-byte ICC v2 header (not a parseable profile), as the
    /// existing tests use.
    fn synthetic_profile() -> Vec<u8> {
        let mut profile = vec![0u8; 132];
        profile[8] = 2;
        profile[12..16].copy_from_slice(b"prtr");
        profile[16..20].copy_from_slice(b"CMYK");
        profile[36..40].copy_from_slice(b"acsp");
        profile
    }

    fn doc_with(
        content: Option<&str>,
        resources: Option<Value>,
        extra_page: Vec<(&str, Value)>,
    ) -> Document {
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
        for (key, value) in extra_page {
            page.push((key.to_string(), value));
        }
        let entries: Vec<(Value, Value)> = page
            .into_iter()
            .map(|(key, value)| (name(&key), value))
            .collect();
        document.insert(Object::indirect(Value::Dictionary(entries), 3, 0));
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

    fn page_content(document: &Document) -> String {
        String::from_utf8(document.page(0).unwrap().content_bytes().unwrap()).unwrap()
    }

    fn add_stream(document: &mut Document, oid: i64, dict: Vec<(&str, Value)>, bytes: Vec<u8>) {
        document.insert(Object::indirect(
            Value::Stream {
                dict: dict.into_iter().map(|(k, v)| (name(k), v)).collect(),
                bytes,
            },
            oid,
            0,
        ));
    }

    #[test]
    fn prepare_converts_rgb_into_the_output_intent_cmyk_and_writes_pdfx1a() {
        let content = "1 0 0 rg 0 0 10 10 re f\n";
        let mut document = doc_with(Some(content), None, vec![]);
        let intent = v2_intent();
        let options = Pdfx1aOptions::new(intent.clone());
        let report = prepare_pdfx1a(&mut document, &options).unwrap();
        assert!(report.blockers.is_empty(), "{:?}", report.blockers);
        assert!(report.converted_operators >= 1, "{report:?}");
        assert!(!page_content(&document).contains(" rg"));
        let conv = CmykConverter::with_source(&ColorConversionOptions {
            conversion: ColorConversion::PreserveNumbers,
            destination_profile: Some(intent.profile.clone()),
            ..ColorConversionOptions::default()
        })
        .unwrap()
        .unwrap();
        let red = conv.convert_rgb([1.0, 0.0, 0.0]).unwrap();
        let items = crate::parse_content(page_content(&document).as_bytes()).unwrap();
        let k = items
            .iter()
            .find_map(|item| match item {
                crate::content::ContentItem::Operator(op) if op.operator == b"k" => {
                    let values: Vec<f64> = op
                        .operands
                        .iter()
                        .map(|v| match v {
                            Value::Real(n) => *n,
                            Value::Integer(n) => *n as f64,
                            _ => panic!("number"),
                        })
                        .collect();
                    Some(values)
                }
                _ => None,
            })
            .expect("a k fill");
        for (got, want) in k.iter().zip(red) {
            assert!((got - f64::from(want)).abs() < 0.002, "{k:?} vs {red:?}");
        }
        // The document now carries the output intent.
        let catalog = document.catalog().unwrap();
        assert!(catalog.get(b"OutputIntents").is_some());

        // write_pdfx1a accepts the prepared document and the checks pass.
        let bytes = write_pdfx1a(&document, &intent, "2026-01-01T00:00:00Z").unwrap();
        assert!(bytes.starts_with(b"%PDF-1.4"));
        assert_eq!(check_pdfx1a(&bytes), Vec::<String>::new());
        let parsed = crate::parse(&bytes).unwrap();
        let page = parsed.page(0).unwrap();
        let rewritten = String::from_utf8(page.content_bytes().unwrap()).unwrap();
        assert!(!rewritten.contains(" rg"), "{rewritten}");
        assert!(rewritten.contains(" k"), "{rewritten}");

        // Determinism: preparing a clone gives byte-identical output.
        let mut a = doc_with(Some(content), None, vec![]);
        let mut b = doc_with(Some(content), None, vec![]);
        let ra = prepare_pdfx1a(&mut a, &options).unwrap();
        let rb = prepare_pdfx1a(&mut b, &options).unwrap();
        assert_eq!(ra, rb);
        assert_eq!(
            crate::writer::write(&a).unwrap(),
            crate::writer::write(&b).unwrap()
        );
    }

    #[test]
    fn write_pdfx1a_accepts_a_convertible_rgb_document() {
        let document = doc_with(Some("1 0 0 rg 0 0 10 10 re f\n"), None, vec![]);
        let bytes = write_pdfx1a(&document, &v2_intent(), "2026-01-01T00:00:00Z").unwrap();
        assert!(bytes.starts_with(b"%PDF-1.4"));
        assert_eq!(check_pdfx1a(&bytes), Vec::<String>::new());
        let parsed = crate::parse(&bytes).unwrap();
        let content = String::from_utf8(parsed.page(0).unwrap().content_bytes().unwrap()).unwrap();
        assert!(content.contains(" k"), "{content}");
        assert!(!content.contains(" rg"), "{content}");
    }

    #[test]
    fn prepare_removes_noop_extgstate_and_opaque_groups() {
        // Page /Group transparency with only opaque CMYK content: the
        // group is removed. ExtGState ca 1 / BM Normal / SMask None are
        // no-ops and stripped; overprint survives.
        let resources = val_dict(vec![(
            "ExtGState",
            val_dict(vec![("GSnoop", ref_to(5)), ("GSop", ref_to(6))]),
        )]);
        let mut document = doc_with(
            Some("/GSnoop gs 0 0 0 1 k 0 0 10 10 re f /GSop gs 0 1 0 0 k 0 0 5 5 re f"),
            Some(resources),
            vec![(
                "Group",
                val_dict(vec![
                    ("S", name("Transparency")),
                    ("CS", name("DeviceCMYK")),
                    ("I", Value::Boolean(false)),
                    ("K", Value::Boolean(false)),
                ]),
            )],
        );
        document.insert(Object::indirect(
            val_dict(vec![
                ("Type", name("ExtGState")),
                ("ca", Value::Real(1.0)),
                ("CA", Value::Integer(1)),
                ("BM", name("Normal")),
                ("SMask", name("None")),
            ]),
            5,
            0,
        ));
        document.insert(Object::indirect(
            val_dict(vec![
                ("Type", name("ExtGState")),
                ("op", Value::Boolean(true)),
                ("OP", Value::Boolean(false)),
                ("OPM", Value::Integer(1)),
            ]),
            6,
            0,
        ));
        let intent = v2_intent();
        let options = Pdfx1aOptions::new(intent.clone());
        let report = prepare_pdfx1a(&mut document, &options).unwrap();
        assert!(report.blockers.is_empty(), "{:?}", report.blockers);
        assert!(report.flattened >= 2, "{report:?}");
        // The Group dictionary is gone from the page.
        let entries = color::object_entries(&document, 3).unwrap();
        assert!(dict_entry(&entries, b"Group").is_none());
        // The no-op ExtGState is cleaned; overprint is preserved.
        let noop = &document.object(5, 0).unwrap().value;
        for key in [&b"ca"[..], b"CA", b"BM", b"SMask"] {
            assert!(noop.get(key).is_none(), "{key:?} should be removed");
        }
        let op = &document.object(6, 0).unwrap().value;
        assert_eq!(op.get(b"op"), Some(&Value::Boolean(true)));
        assert_eq!(op.get(b"OPM"), Some(&Value::Integer(1)));
        let bytes = write_pdfx1a(&document, &intent, "2026-01-01T00:00:00Z").unwrap();
        assert_eq!(check_pdfx1a(&bytes), Vec::<String>::new());
    }

    #[test]
    fn prepare_blocks_real_transparency_with_typed_codes() {
        let intent = v2_intent();
        let options = Pdfx1aOptions::new(intent.clone());

        // Constant alpha below 1.
        let mut document = doc_with(
            Some("/GS1 gs 0 0 0 1 k 0 0 10 10 re f"),
            Some(val_dict(vec![(
                "ExtGState",
                val_dict(vec![("GS1", ref_to(5))]),
            )])),
            vec![],
        );
        document.insert(Object::indirect(
            val_dict(vec![("Type", name("ExtGState")), ("ca", Value::Real(0.5))]),
            5,
            0,
        ));
        let report = prepare_pdfx1a(&mut document, &options).unwrap();
        assert!(
            report
                .blockers
                .iter()
                .any(|b| b.code == "transparency-constant-alpha"
                    && b.detail.contains("transparency is not allowed in PDF/X-1a")),
            "{:?}",
            report.blockers
        );
        let error = write_pdfx1a(&document, &intent, "2026-01-01T00:00:00Z").unwrap_err();
        assert!(error
            .to_string()
            .contains("transparency is not allowed in PDF/X-1a"));
        // The error from write_pdfx1a names the typed code too.
        assert!(error.to_string().contains("transparency-constant-alpha"));

        // Blend mode.
        let mut document = doc_with(
            Some("/GS1 gs 0 0 0 1 k 0 0 10 10 re f"),
            Some(val_dict(vec![(
                "ExtGState",
                val_dict(vec![("GS1", ref_to(5))]),
            )])),
            vec![],
        );
        document.insert(Object::indirect(
            val_dict(vec![("Type", name("ExtGState")), ("BM", name("Multiply"))]),
            5,
            0,
        ));
        let report = prepare_pdfx1a(&mut document, &options).unwrap();
        assert!(
            report
                .blockers
                .iter()
                .any(|b| b.code == "transparency-blend-mode" && b.detail.contains("/Multiply")),
            "{:?}",
            report.blockers
        );

        // Soft mask in an ExtGState.
        let mut document = doc_with(
            Some("/GS1 gs 0 0 0 1 k 0 0 10 10 re f"),
            Some(val_dict(vec![(
                "ExtGState",
                val_dict(vec![("GS1", ref_to(5))]),
            )])),
            vec![],
        );
        document.insert(Object::indirect(
            val_dict(vec![
                ("Type", name("ExtGState")),
                (
                    "SMask",
                    val_dict(vec![("S", name("Luminosity")), ("G", ref_to(6))]),
                ),
            ]),
            5,
            0,
        ));
        add_stream(
            &mut document,
            6,
            vec![
                ("Type", name("XObject")),
                ("Subtype", name("Form")),
                (
                    "BBox",
                    Value::Array(vec![
                        Value::Integer(0),
                        Value::Integer(0),
                        Value::Integer(10),
                        Value::Integer(10),
                    ]),
                ),
            ],
            b"0 0 0 1 k 0 0 10 10 re f".to_vec(),
        );
        let report = prepare_pdfx1a(&mut document, &options).unwrap();
        assert!(
            report
                .blockers
                .iter()
                .any(|b| b.code == "transparency-soft-mask" && b.detail.contains("soft mask")),
            "{:?}",
            report.blockers
        );

        // A transparency group containing transparency stays a blocker.
        let mut document = doc_with(
            Some("/GS1 gs 0 0 0 1 k 0 0 10 10 re f"),
            Some(val_dict(vec![(
                "ExtGState",
                val_dict(vec![("GS1", ref_to(5))]),
            )])),
            vec![(
                "Group",
                val_dict(vec![
                    ("S", name("Transparency")),
                    ("CS", name("DeviceCMYK")),
                ]),
            )],
        );
        document.insert(Object::indirect(
            val_dict(vec![("Type", name("ExtGState")), ("ca", Value::Real(0.5))]),
            5,
            0,
        ));
        let report = prepare_pdfx1a(&mut document, &options).unwrap();
        assert!(
            report
                .blockers
                .iter()
                .any(|b| b.code == "transparency-group"),
            "{:?}",
            report.blockers
        );

        // A knockout group is a blocker even when its content is opaque.
        let mut document = doc_with(
            Some("0 0 0 1 k 0 0 10 10 re f"),
            None,
            vec![(
                "Group",
                val_dict(vec![
                    ("S", name("Transparency")),
                    ("CS", name("DeviceCMYK")),
                    ("K", Value::Boolean(true)),
                ]),
            )],
        );
        let report = prepare_pdfx1a(&mut document, &options).unwrap();
        assert!(
            report
                .blockers
                .iter()
                .any(|b| b.code == "transparency-group"),
            "{:?}",
            report.blockers
        );
    }

    #[test]
    fn prepare_removes_opaque_image_smask_and_interpolation() {
        let mut document = doc_with(
            Some("q 2 0 0 1 0 0 cm /Im0 Do Q"),
            Some(val_dict(vec![(
                "XObject",
                val_dict(vec![("Im0", ref_to(5))]),
            )])),
            vec![],
        );
        // RGB image with Interpolate true and an all-opaque 8-bit SMask.
        add_stream(
            &mut document,
            5,
            vec![
                ("Type", name("XObject")),
                ("Subtype", name("Image")),
                ("Width", Value::Integer(2)),
                ("Height", Value::Integer(1)),
                ("ColorSpace", name("DeviceRGB")),
                ("BitsPerComponent", Value::Integer(8)),
                ("Interpolate", Value::Boolean(true)),
                ("SMask", ref_to(6)),
            ],
            vec![255, 0, 0, 0, 255, 0],
        );
        add_stream(
            &mut document,
            6,
            vec![
                ("Type", name("XObject")),
                ("Subtype", name("Image")),
                ("Width", Value::Integer(2)),
                ("Height", Value::Integer(1)),
                ("ColorSpace", name("DeviceGray")),
                ("BitsPerComponent", Value::Integer(8)),
            ],
            vec![255, 255],
        );
        let intent = v2_intent();
        let options = Pdfx1aOptions::new(intent.clone());
        let report = prepare_pdfx1a(&mut document, &options).unwrap();
        assert!(report.blockers.is_empty(), "{:?}", report.blockers);
        assert!(report.flattened >= 1, "{report:?}");
        assert!(report
            .losses
            .entries()
            .iter()
            .any(|entry| entry.code == "image-interpolate-removed"));
        let Value::Stream { dict, .. } = &document.object(5, 0).unwrap().value else {
            panic!("image")
        };
        assert!(dict_entry(dict, b"SMask").is_none(), "opaque SMask removed");
        assert!(dict_entry(dict, b"Interpolate").is_none());
        assert_eq!(dict_entry(dict, b"ColorSpace"), Some(&name("DeviceCMYK")));
        let bytes = write_pdfx1a(&document, &intent, "2026-01-01T00:00:00Z").unwrap();
        assert_eq!(check_pdfx1a(&bytes), Vec::<String>::new());
        assert!(!String::from_utf8_lossy(&bytes).contains("/Interpolate true"));
    }

    #[test]
    fn prepare_blocks_non_opaque_image_smask() {
        let mut document = doc_with(
            Some("q 2 0 0 1 0 0 cm /Im0 Do Q"),
            Some(val_dict(vec![(
                "XObject",
                val_dict(vec![("Im0", ref_to(5))]),
            )])),
            vec![],
        );
        add_stream(
            &mut document,
            5,
            vec![
                ("Type", name("XObject")),
                ("Subtype", name("Image")),
                ("Width", Value::Integer(2)),
                ("Height", Value::Integer(1)),
                ("ColorSpace", name("DeviceCMYK")),
                ("BitsPerComponent", Value::Integer(8)),
                ("SMask", ref_to(6)),
            ],
            vec![0, 0, 0, 255, 0, 0, 0, 255],
        );
        add_stream(
            &mut document,
            6,
            vec![
                ("Type", name("XObject")),
                ("Subtype", name("Image")),
                ("Width", Value::Integer(2)),
                ("Height", Value::Integer(1)),
                ("ColorSpace", name("DeviceGray")),
                ("BitsPerComponent", Value::Integer(8)),
            ],
            vec![255, 128],
        );
        let options = Pdfx1aOptions::new(v2_intent());
        let report = prepare_pdfx1a(&mut document, &options).unwrap();
        assert!(
            report
                .blockers
                .iter()
                .any(|b| b.code == "transparency-soft-mask"),
            "{:?}",
            report.blockers
        );
    }

    #[test]
    fn prepare_blocks_rgb_when_the_destination_profile_is_unusable() {
        let mut document = doc_with(Some("1 0 0 rg 0 0 10 10 re f\n"), None, vec![]);
        let intent = OutputIntent::pdfx(synthetic_profile(), "Custom").unwrap();
        let options = Pdfx1aOptions::new(intent.clone());
        let report = prepare_pdfx1a(&mut document, &options).unwrap();
        assert!(
            report
                .blockers
                .iter()
                .any(|b| b.code == "colour-device-rgb" && b.detail.contains("RGB fills or strokes")),
            "{:?}",
            report.blockers
        );
        assert!(
            report
                .blockers
                .iter()
                .any(|b| b.code == "destination-profile"),
            "{:?}",
            report.blockers
        );
        let error = write_pdfx1a(&document, &intent, "2026-01-01T00:00:00Z").unwrap_err();
        assert!(
            error.to_string().contains("RGB fills or strokes"),
            "{error}"
        );
    }

    #[test]
    fn prepare_keeps_spots_and_overprint_and_accepts_cmyk_documents() {
        let resources = val_dict(vec![
            (
                "ColorSpace",
                val_dict(vec![(
                    "Gold",
                    Value::Array(vec![
                        name("Separation"),
                        name("Gold"),
                        name("DeviceCMYK"),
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
                                    Value::Integer(0),
                                ]),
                            ),
                            (
                                "C1",
                                Value::Array(vec![
                                    Value::Real(0.0),
                                    Value::Real(0.3),
                                    Value::Real(1.0),
                                    Value::Real(0.0),
                                ]),
                            ),
                            ("N", Value::Integer(1)),
                        ]),
                    ]),
                )]),
            ),
            ("ExtGState", val_dict(vec![("GSop", ref_to(5))])),
        ]);
        let mut document = doc_with(
            Some("/GSop gs /Gold cs 1 scn 0 0 5 5 re f 0 0 0 1 k 0 0 10 10 re f"),
            Some(resources),
            vec![],
        );
        document.insert(Object::indirect(
            val_dict(vec![
                ("Type", name("ExtGState")),
                ("op", Value::Boolean(true)),
                ("OP", Value::Boolean(false)),
                ("OPM", Value::Integer(1)),
            ]),
            5,
            0,
        ));
        let intent = v2_intent();
        let options = Pdfx1aOptions::new(intent.clone());
        let report = prepare_pdfx1a(&mut document, &options).unwrap();
        assert!(report.blockers.is_empty(), "{:?}", report.blockers);
        let bytes = write_pdfx1a(&document, &intent, "2026-01-01T00:00:00Z").unwrap();
        assert_eq!(check_pdfx1a(&bytes), Vec::<String>::new());
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("/Gold"), "the spot ink stays");
        assert!(
            text.contains("/OPM 1") || text.contains("/OPM 1"),
            "overprint kept"
        );
        // CMYK numbers stay where PreserveNumbers leaves them.
        assert!(
            page_content(&document).contains("0 0 0 1 k"),
            "{}",
            page_content(&document)
        );
    }

    #[test]
    fn prepare_blocks_unconverted_alternate_alternate_and_nchannel_and_fonts() {
        let intent = v2_intent();
        let options = Pdfx1aOptions::new(intent.clone());
        // Separation with a Type 4 tint function whose alternate is RGB:
        // the function can't be resampled, so the space stays and blocks.
        let resources = val_dict(vec![(
            "ColorSpace",
            val_dict(vec![(
                "Bad",
                Value::Array(vec![
                    name("Separation"),
                    name("Spot"),
                    name("DeviceRGB"),
                    val_dict(vec![("FunctionType", Value::Integer(4))]),
                ]),
            )]),
        )]);
        let mut document = doc_with(Some("/Bad cs 1 scn"), Some(resources), vec![]);
        let report = prepare_pdfx1a(&mut document, &options).unwrap();
        assert!(
            report
                .blockers
                .iter()
                .any(|b| b.code == "colour-alternate-space" && b.detail.contains("alternate space")),
            "{:?}",
            report.blockers
        );

        // NChannel DeviceN attribute.
        let resources = val_dict(vec![(
            "ColorSpace",
            val_dict(vec![(
                "N",
                Value::Array(vec![
                    name("DeviceN"),
                    Value::Array(vec![name("Cyan"), name("Spot")]),
                    name("DeviceCMYK"),
                    val_dict(vec![("FunctionType", Value::Integer(2))]),
                    val_dict(vec![("Subtype", name("NChannel"))]),
                ]),
            )]),
        )]);
        let mut document = doc_with(Some("/N cs 1 1 scn"), Some(resources), vec![]);
        let report = prepare_pdfx1a(&mut document, &options).unwrap();
        assert!(
            report.blockers.iter().any(|b| b.code == "colour-nchannel"),
            "{:?}",
            report.blockers
        );

        // An unembedded font used for visible text.
        let resources = val_dict(vec![(
            "Font",
            val_dict(vec![(
                "F1",
                val_dict(vec![
                    ("Type", name("Font")),
                    ("Subtype", name("Type1")),
                    ("BaseFont", name("Helvetica")),
                ]),
            )]),
        )]);
        let mut document = doc_with(Some("BT /F1 12 Tf (Hi) Tj ET"), Some(resources), vec![]);
        let report = prepare_pdfx1a(&mut document, &options).unwrap();
        assert!(
            report
                .blockers
                .iter()
                .any(|b| b.code == "font-unembedded" && b.detail.contains("Helvetica")),
            "{:?}",
            report.blockers
        );
    }

    #[test]
    fn prepare_blocks_unconvertible_rgb_shading() {
        let mut document = doc_with(
            Some("/Sh0 sh"),
            Some(val_dict(vec![(
                "Shading",
                val_dict(vec![("Sh0", ref_to(5))]),
            )])),
            vec![],
        );
        add_stream(
            &mut document,
            5,
            vec![
                ("ShadingType", Value::Integer(2)),
                ("ColorSpace", name("DeviceRGB")),
                (
                    "Coords",
                    Value::Array(vec![
                        Value::Integer(0),
                        Value::Integer(0),
                        Value::Integer(100),
                        Value::Integer(0),
                    ]),
                ),
                // A PostScript calculator function: not resampled here.
                (
                    "Function",
                    val_dict(vec![("FunctionType", Value::Integer(4))]),
                ),
            ],
            vec![],
        );
        let options = Pdfx1aOptions::new(v2_intent());
        let report = prepare_pdfx1a(&mut document, &options).unwrap();
        assert!(
            report
                .blockers
                .iter()
                .any(|b| b.code == "colour-device-rgb" && b.detail.contains("RGB gradients")),
            "{:?}",
            report.blockers
        );
    }

    #[test]
    fn prepare_rejects_non_pdfx_intents_and_encrypted_documents() {
        let rgb_intent = OutputIntent::pdfx(
            {
                let mut header = vec![0u8; 132];
                header[8] = 2;
                header[12..16].copy_from_slice(b"mntr");
                header[16..20].copy_from_slice(b"RGB ");
                header[36..40].copy_from_slice(b"acsp");
                header
            },
            "sRGB",
        );
        assert!(rgb_intent.is_err(), "PDF/X needs a CMYK profile");

        // A PDF/A output intent is not a PDF/X intent.
        let pdfa = OutputIntent::pdfa(crate::writer::SRGB_ICC.to_vec(), "sRGB").unwrap();
        let mut document = doc_with(Some("0 0 0 1 k"), None, vec![]);
        let options = Pdfx1aOptions::new(pdfa);
        assert!(prepare_pdfx1a(&mut document, &options).is_err());

        // A PDF/X intent over a non-CMYK profile is refused.
        let mut rgb_intent = OutputIntent::pdfx(synthetic_profile(), "Custom").unwrap();
        rgb_intent.profile[16..20].copy_from_slice(b"RGB ");
        let options = Pdfx1aOptions::new(rgb_intent);
        assert!(prepare_pdfx1a(&mut document, &options).is_err());

        // An encrypted document is refused.
        let mut document = doc_with(Some("0 0 0 1 k"), None, vec![]);
        if let Some(Value::Dictionary(trailer)) = &mut document.trailer {
            trailer.push((name("Encrypt"), Value::Integer(9)));
        }
        let options = Pdfx1aOptions::new(v2_intent());
        assert!(prepare_pdfx1a(&mut document, &options).is_err());
    }

    #[test]
    fn convert_document_colors_is_independent_of_prepare_counters() {
        // Direct converter run over a CMYK-only document changes nothing.
        let mut document = doc_with(Some("0 0 0 1 k 0 0 10 10 re f"), None, vec![]);
        let before = crate::writer::write(&document).unwrap();
        let conv = CmykConverter::with_source(&ColorConversionOptions {
            conversion: ColorConversion::PreserveNumbers,
            destination: "coated-fogra39".into(),
            ..ColorConversionOptions::default()
        })
        .unwrap()
        .unwrap();
        let report = convert_document_colors(&mut document, &conv).unwrap();
        assert_eq!(report.operators, 0);
        assert_eq!(crate::writer::write(&document).unwrap(), before);
    }

    #[test]
    fn prepare_without_flatten_blocks_an_opaque_group() {
        let mut document = doc_with(
            Some("0 0 0 1 k 0 0 10 10 re f"),
            None,
            vec![(
                "Group",
                val_dict(vec![
                    ("S", name("Transparency")),
                    ("CS", name("DeviceCMYK")),
                ]),
            )],
        );
        let options = Pdfx1aOptions::new(v2_intent()).with_flatten(false);
        let report = prepare_pdfx1a(&mut document, &options).unwrap();
        assert_eq!(report.flattened, 0);
        assert!(
            report
                .blockers
                .iter()
                .any(|b| b.code == "transparency-group"),
            "{:?}",
            report.blockers
        );
    }

    #[test]
    fn prepare_reports_flattening_warnings() {
        let mut document = doc_with(
            Some("/GS1 gs 0 0 0 1 k 0 0 10 10 re f"),
            Some(val_dict(vec![(
                "ExtGState",
                val_dict(vec![("GS1", ref_to(5))]),
            )])),
            vec![],
        );
        document.insert(Object::indirect(
            val_dict(vec![("Type", name("ExtGState")), ("ca", Value::Integer(1))]),
            5,
            0,
        ));
        let report = prepare_pdfx1a(&mut document, &Pdfx1aOptions::new(v2_intent())).unwrap();
        assert!(report.blockers.is_empty(), "{:?}", report.blockers);
        assert!(report.flattened >= 1);
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("transparency flattened")),
            "{:?}",
            report.warnings
        );
    }
}
