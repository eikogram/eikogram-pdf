//! PDF/X-4, PDF/X-1a:2003 and PDF/A-2b print output: output intents,
//! XMP identification, the writers and the conformance checks.
//!
//! Ported from DesignCraft's `crates/pdf/src/pdfx.rs`, `pdfx1a.rs` and
//! `pdfx/fonts.rs` onto this crate's own COS document model and content
//! parser. DesignCraft's PDF/X-4 check walks krilla's PDF 1.6 output; the
//! same rules are applied here to any document this crate parsed: version
//! ceiling, `GTS_PDFX` output intent with a destination profile, the
//! `GTS_PDFXVersion` document-info and XMP entries, `xmp:MetadataDate`
//! and `xmpMM:VersionID`, no interpolation, no encryption, a trim box on
//! every page, no Type 3 fonts, the box-nesting rules, device RGB under a
//! CMYK output intent, and unembedded fonts.
//!
//! PDF/X-1a:2003 is written only from content that is already free of
//! transparency and RGB colour: DesignCraft flattens transparent content
//! through its craft-prepress dependency; this crate has no flattener, so
//! [`write_pdfx1a`] refuses such documents with the blockers named.
//!
//! PDF/A-2b writes PDF 1.7 with the PDF/A identification packet and an
//! sRGB OutputIntent; it is the ISO 19005-2 counterpart of the existing
//! PDF/A-4 writer.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::content::{parse_content, ContentItem, InlineImage};
use crate::error::{Error, Result};
use crate::filters;
use crate::model::{Document, Object, Value};
use crate::page::Page;

use super::boxes::{box_nesting_issues, page_has_trim_box};
use super::{catalog_entries_mut, next_oid, put};

/// The `GTS_PDFXVersion` of PDF/X-4.
pub const PDFX4_VERSION: &str = "PDF/X-4";
/// The `GTS_PDFXVersion` of PDF/X-1a:2003 (ISO 15930-3).
pub const PDFX1A_VERSION: &str = "PDF/X-1:2003";
/// The `GTS_PDFXConformance` of PDF/X-1a:2003.
pub const PDFX1A_CONFORMANCE: &str = "PDF/X-1a:2003";

/// Format Unix seconds as an XMP date-time (`YYYY-MM-DDTHH:MM:SSZ`).
pub fn utc_timestamp(unix_seconds: i64) -> String {
    let days = unix_seconds.div_euclid(86_400);
    let secs = unix_seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        secs / 3600,
        (secs % 3600) / 60,
        secs % 60
    )
}

/// The civil date of a count of days since 1970-01-01 (Howard Hinnant's
/// `civil_from_days`).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// What an output intent declares conformance to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputIntentKind {
    /// `/GTS_PDFX` — a PDF/X output intent.
    PdfX,
    /// `/GTS_PDFA1` — a PDF/A output intent.
    PdfA,
}

impl OutputIntentKind {
    fn name(self) -> &'static [u8] {
        match self {
            OutputIntentKind::PdfX => b"GTS_PDFX",
            OutputIntentKind::PdfA => b"GTS_PDFA1",
        }
    }
}

/// A PDF output intent: the destination profile and its printing
/// condition.
#[derive(Clone, Debug, PartialEq)]
pub struct OutputIntent {
    pub kind: OutputIntentKind,
    /// The raw ICC profile bytes.
    pub profile: Vec<u8>,
    /// `/N` — 4 for a CMYK profile, 3 for RGB.
    pub channels: i64,
    /// `/OutputConditionIdentifier`.
    pub condition_identifier: String,
    /// `/Info`.
    pub info: Option<String>,
    /// `/RegistryName` (for PDF/X, `http://www.color.org` unless the
    /// condition is `Custom`).
    pub registry_name: Option<String>,
}

impl OutputIntent {
    /// A PDF/X output intent from a CMYK ICC profile and its printing
    /// condition identifier (`FOGRA39`, `Custom`, ...).
    pub fn pdfx(profile: Vec<u8>, condition_identifier: impl Into<String>) -> Result<Self> {
        let channels = validate_icc_profile(&profile, true, false)?;
        let condition_identifier = condition_identifier.into();
        let registry_name =
            (condition_identifier != "Custom").then(|| "http://www.color.org".to_string());
        Ok(Self {
            kind: OutputIntentKind::PdfX,
            profile,
            channels,
            info: Some(condition_identifier.clone()),
            condition_identifier,
            registry_name,
        })
    }

    /// A PDF/A output intent from an ICC profile.
    pub fn pdfa(profile: Vec<u8>, condition_identifier: impl Into<String>) -> Result<Self> {
        let channels = validate_icc_profile(&profile, false, false)?;
        let condition_identifier = condition_identifier.into();
        Ok(Self {
            kind: OutputIntentKind::PdfA,
            profile,
            channels,
            info: Some(condition_identifier.clone()),
            condition_identifier,
            registry_name: None,
        })
    }
}

/// The parsed header of an ICC profile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IccHeader {
    /// The profile version's major byte (2 or 4).
    pub version_major: u8,
    /// The data colour space signature bytes 16..20 (`CMYK`, `RGB `, ...).
    pub color_space: [u8; 4],
    /// The profile class signature bytes 12..16 (`prtr`, `mntr`, ...).
    pub profile_class: [u8; 4],
}

/// Parse the ICC profile header, checking its length and the `acsp`
/// signature.
pub fn icc_header(profile: &[u8]) -> Option<IccHeader> {
    if profile.len() < 132 || &profile[36..40] != b"acsp" {
        return None;
    }
    Some(IccHeader {
        version_major: profile[8],
        color_space: [profile[16], profile[17], profile[18], profile[19]],
        profile_class: [profile[12], profile[13], profile[14], profile[15]],
    })
}

/// Validate an ICC profile for use as an output intent: `acsp` signature,
/// v2 or v4 (v2 only when `v2_only`), CMYK when `cmyk_only`. Returns the
/// channel count.
fn validate_icc_profile(profile: &[u8], cmyk_only: bool, v2_only: bool) -> Result<i64> {
    let header = icc_header(profile).ok_or_else(|| Error::Validation {
        field_name: Some("DestOutputProfile".into()),
        predicate_name: None,
        message: "the output intent profile is not an ICC profile (missing the acsp signature)"
            .into(),
    })?;
    let (channels, label) = match &header.color_space {
        b"CMYK" => (4, "CMYK"),
        b"RGB " => (3, "RGB"),
        other => {
            return Err(Error::Validation {
                field_name: Some("DestOutputProfile".into()),
                predicate_name: None,
                message: format!(
                    "the output intent profile's colour space {:?} is not CMYK or RGB",
                    String::from_utf8_lossy(other)
                ),
            })
        }
    };
    if cmyk_only && channels != 4 {
        return Err(Error::Validation {
            field_name: Some("DestOutputProfile".into()),
            predicate_name: None,
            message: format!(
                "the output intent profile is {label}, not CMYK; PDF/X print output needs a CMYK profile"
            ),
        });
    }
    if v2_only && header.version_major != 2 {
        return Err(Error::Validation {
            field_name: Some("DestOutputProfile".into()),
            predicate_name: None,
            message: format!(
                "the output intent's profile is ICC v{}, and PDF/X-1a (PDF 1.4) allows only ICC v2 profiles: choose a CMYK working space with an ICC v2 profile, or Coated FOGRA39",
                header.version_major
            ),
        });
    }
    if header.version_major != 2 && header.version_major != 4 {
        return Err(Error::Validation {
            field_name: Some("DestOutputProfile".into()),
            predicate_name: None,
            message: format!(
                "the output intent's profile is ICC v{}, which is not an ICC v2 or v4 profile",
                header.version_major
            ),
        });
    }
    Ok(channels)
}

/// Add `intent`'s ICC profile stream and OutputIntent dictionary to
/// `document`; returns the OutputIntent object number. Does not touch the
/// catalogue: call [`set_output_intent`] to make it the document's output
/// intent.
pub fn output_intent_value(document: &mut Document, intent: &OutputIntent) -> Result<i64> {
    let channels = validate_icc_profile(&intent.profile, false, false)?;
    if channels != intent.channels {
        return Err(Error::Validation {
            field_name: Some("DestOutputProfile".into()),
            predicate_name: None,
            message: format!(
                "the output intent declares {} channels but its ICC profile has {channels}",
                intent.channels
            ),
        });
    }
    let profile_oid = next_oid(document);
    let mut profile_dict = vec![(Value::name(b"N"), Value::Integer(intent.channels))];
    if intent.channels == 4 {
        profile_dict.push((Value::name(b"Alternate"), Value::name(b"DeviceCMYK")));
    }
    document.insert(Object::indirect(
        Value::Stream {
            dict: profile_dict,
            bytes: intent.profile.clone(),
        },
        profile_oid,
        0,
    ));
    let mut entries = vec![
        (Value::name(b"Type"), Value::name(b"OutputIntent")),
        (Value::name(b"S"), Value::name(intent.kind.name())),
        (
            Value::name(b"OutputConditionIdentifier"),
            Value::string(intent.condition_identifier.as_bytes()),
        ),
    ];
    let info = intent
        .info
        .as_deref()
        .unwrap_or(&intent.condition_identifier);
    entries.push((Value::name(b"Info"), Value::string(info.as_bytes())));
    if let Some(registry) = &intent.registry_name {
        entries.push((
            Value::name(b"RegistryName"),
            Value::string(registry.as_bytes()),
        ));
    }
    entries.push((
        Value::name(b"DestOutputProfile"),
        Value::Reference {
            oid: profile_oid,
            gen: 0,
        },
    ));
    let intent_oid = next_oid(document);
    document.insert(Object::indirect(Value::Dictionary(entries), intent_oid, 0));
    Ok(intent_oid)
}

/// Make `intent` the document's output intent: the catalogue
/// `/OutputIntents` array is replaced with one entry naming it.
pub fn set_output_intent(document: &mut Document, intent: &OutputIntent) -> Result<i64> {
    let oid = output_intent_value(document, intent)?;
    let catalog = catalog_entries_mut(document)?;
    put(
        catalog,
        b"OutputIntents",
        Value::Array(vec![Value::Reference { oid, gen: 0 }]),
    );
    Ok(oid)
}

fn is_encrypted(document: &Document) -> bool {
    document
        .trailer
        .as_ref()
        .and_then(|trailer| trailer.get(b"Encrypt"))
        .is_some()
}

fn resolve<'a>(document: &'a Document, value: &'a Value) -> Option<&'a Value> {
    match value {
        Value::Reference { oid, gen } => document.object(*oid, *gen).map(|object| &object.value),
        other => Some(other),
    }
}

/// One entry of a stream's dictionary entries.
fn dict_entry<'a>(dict: &'a [(Value, Value)], key: &[u8]) -> Option<&'a Value> {
    dict.iter()
        .find(|(k, _)| matches!(k, Value::Name(name) if name == key))
        .map(|(_, value)| value)
}

fn info_text(document: &Document, key: &[u8]) -> Option<String> {
    let info = document.trailer.as_ref()?.get(b"Info")?;
    let info = resolve(document, info)?;
    let value = info.get(key)?;
    let value = resolve(document, value)?;
    let bytes = value.as_bytes()?;
    Some(String::from_utf8_lossy(bytes).trim().to_string())
}

/// Set one entry in the document information dictionary, creating the
/// `/Info` object (and the trailer `/Info` reference) when absent.
fn set_info_entry(document: &mut Document, key: &[u8], value: Value) -> Result<()> {
    let existing = document
        .trailer
        .as_ref()
        .and_then(|trailer| trailer.get(b"Info"))
        .cloned();
    let info_oid = match existing {
        Some(Value::Reference { oid, gen }) if document.object(oid, gen).is_some() => oid,
        Some(Value::Dictionary(entries)) => {
            let oid = next_oid(document);
            document.insert(Object::indirect(Value::Dictionary(entries), oid, 0));
            match document.trailer.as_mut() {
                Some(Value::Dictionary(trailer)) => {
                    put(trailer, b"Info", Value::Reference { oid, gen: 0 })
                }
                _ => {
                    return Err(Error::Serialize {
                        message: "the document trailer is not a dictionary".into(),
                    })
                }
            }
            oid
        }
        _ => {
            let oid = next_oid(document);
            document.insert(Object::indirect(Value::Dictionary(vec![]), oid, 0));
            match document.trailer.as_mut() {
                Some(Value::Dictionary(trailer)) => {
                    put(trailer, b"Info", Value::Reference { oid, gen: 0 })
                }
                _ => {
                    return Err(Error::Serialize {
                        message: "the document trailer is not a dictionary".into(),
                    })
                }
            }
            oid
        }
    };
    match document
        .objects
        .get_mut(&info_oid)
        .map(|object| &mut object.value)
    {
        Some(Value::Dictionary(entries)) => {
            put(entries, key, value);
            Ok(())
        }
        _ => Err(Error::Serialize {
            message: "the document information object is not a dictionary".into(),
        }),
    }
}

fn set_xmp_metadata(document: &mut Document, xml: &str) -> Result<i64> {
    let oid = next_oid(document);
    document.insert(Object::indirect(
        Value::Stream {
            dict: vec![
                (Value::name(b"Type"), Value::name(b"Metadata")),
                (Value::name(b"Subtype"), Value::name(b"XML")),
            ],
            bytes: xml.as_bytes().to_vec(),
        },
        oid,
        0,
    ));
    let catalog = catalog_entries_mut(document)?;
    put(catalog, b"Metadata", Value::Reference { oid, gen: 0 });
    Ok(oid)
}

fn xml_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

/// The XMP packet around the descriptions `body`, with the namespaces
/// PDF/X and PDF/A read.
fn xmp_packet(title: &str, body: &str) -> String {
    format!(
        "<?xpacket begin=\"\u{feff}\" id=\"W5M0MpCehiHzreSzNTczkc9d\"?>\n\
<x:xmpmeta xmlns:x=\"adobe:ns:meta/\">\n\
 <rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\">\n\
  <rdf:Description rdf:about=\"\"\n\
    xmlns:pdfaid=\"http://www.aiim.org/pdfa/ns/id/\"\n\
    xmlns:pdfxid=\"http://www.npes.org/pdfx/ns/id/\"\n\
    xmlns:xmp=\"http://ns.adobe.com/xap/1.0/\"\n\
    xmlns:xmpMM=\"http://ns.adobe.com/xap/1.0/mm/\"\n\
    xmlns:dc=\"http://purl.org/dc/elements/1.1/\">\n\
   <dc:title><rdf:Alt><rdf:li xml:lang=\"x-default\">{title}</rdf:li></rdf:Alt></dc:title>\n\
{body}\n\
  </rdf:Description>\n\
 </rdf:RDF>\n\
</x:xmpmeta>\n\
<?xpacket end=\"w\"?>",
        title = xml_escape(title),
        body = body
    )
}

fn xmp_pdfx4(title: &str, metadata_date: &str) -> String {
    let body = format!(
        "   <pdfxid:GTS_PDFXVersion>{PDFX4_VERSION}</pdfxid:GTS_PDFXVersion>\n\
   <xmp:MetadataDate>{date}</xmp:MetadataDate>\n\
   <xmpMM:VersionID>1</xmpMM:VersionID>",
        date = xml_escape(metadata_date)
    );
    xmp_packet(title, &body)
}

fn xmp_pdfx1a(title: &str, metadata_date: &str) -> String {
    let body = format!(
        "   <pdfxid:GTS_PDFXVersion>{PDFX1A_VERSION}</pdfxid:GTS_PDFXVersion>\n\
   <pdfxid:GTS_PDFXConformance>{PDFX1A_CONFORMANCE}</pdfxid:GTS_PDFXConformance>\n\
   <xmp:MetadataDate>{date}</xmp:MetadataDate>\n\
   <xmpMM:VersionID>1</xmpMM:VersionID>",
        date = xml_escape(metadata_date)
    );
    xmp_packet(title, &body)
}

fn xmp_pdfa2b(title: &str) -> String {
    let body = "   <pdfaid:part>2</pdfaid:part>\n   <pdfaid:conformance>B</pdfaid:conformance>";
    xmp_packet(title, body)
}

fn document_title(document: &Document) -> String {
    info_text(document, b"Title").unwrap_or_else(|| "Document".to_string())
}

fn require_trim_boxes(document: &Document) -> Result<()> {
    let missing: Vec<usize> = document
        .pages()
        .iter()
        .enumerate()
        .filter(|(_, page)| !page_has_trim_box(document, page))
        .map(|(index, _)| index + 1)
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    let list: Vec<String> = missing.iter().map(ToString::to_string).collect();
    Err(Error::Validation {
        field_name: Some("TrimBox".into()),
        predicate_name: None,
        message: format!(
            "every page needs a trim box (the TrimBox or ArtBox is missing on page {})",
            list.join(", ")
        ),
    })
}

/// Write `document` as a PDF/X-4 file: PDF 1.6, the `GTS_PDFX` output
/// intent over `intent`'s CMYK ICC profile, the PDF/X-4 identification in
/// the document information (`GTS_PDFXVersion`, `/Trapped /False`) and the
/// XMP packet (`pdfxid:GTS_PDFXVersion`, `xmp:MetadataDate`,
/// `xmpMM:VersionID`).
///
/// `metadata_date` is the XMP date-time (use [`utc_timestamp`] for a
/// deterministic value from Unix seconds). Every page must already carry
/// a `/TrimBox` or `/ArtBox` (see [`super::boxes::set_page_boxes`] and
/// [`super::marks::draw_marks`]). Run [`check_pdfx4`] on the result to
/// confirm the remaining requirements (embedded fonts, no device RGB under
/// a CMYK output intent).
pub fn write_pdfx4(
    document: &Document,
    intent: &OutputIntent,
    metadata_date: &str,
) -> Result<Vec<u8>> {
    if intent.kind != OutputIntentKind::PdfX {
        return Err(Error::Validation {
            field_name: Some("OutputIntent".into()),
            predicate_name: None,
            message: "PDF/X-4 needs a PDF/X (GTS_PDFX) output intent".into(),
        });
    }
    if is_encrypted(document) {
        return Err(Error::Validation {
            field_name: Some("Encrypt".into()),
            predicate_name: None,
            message: "PDF/X-4 cannot be encrypted".into(),
        });
    }
    let _ = validate_icc_profile(&intent.profile, true, false)?;
    require_trim_boxes(document)?;
    let mut output = document.clone();
    output.version = Some("1.6".to_string());
    let intent_oid = output_intent_value(&mut output, intent)?;
    {
        let catalog = catalog_entries_mut(&mut output)?;
        put(
            catalog,
            b"OutputIntents",
            Value::Array(vec![Value::Reference {
                oid: intent_oid,
                gen: 0,
            }]),
        );
    }
    let title = document_title(&output);
    set_xmp_metadata(&mut output, &xmp_pdfx4(&title, metadata_date))?;
    set_info_entry(
        &mut output,
        b"GTS_PDFXVersion",
        Value::string(PDFX4_VERSION.as_bytes()),
    )?;
    set_info_entry(&mut output, b"Trapped", Value::name(b"False"))?;
    crate::writer::write(&output)
}

fn dedup(items: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    for item in items {
        if !out.contains(&item) {
            out.push(item);
        }
    }
    out
}

fn transparency_issues(document: &Document) -> Vec<String> {
    let mut issues = Vec::new();
    let mut add = |what: &str| {
        if !issues.iter().any(|existing| existing == what) {
            issues.push(what.to_string());
        }
    };
    fn scan(value: &Value, depth: usize, add: &mut impl FnMut(&str)) {
        if depth > 16 {
            return;
        }
        match value {
            Value::Dictionary(entries) => scan_entries(entries, depth, add),
            Value::Array(items) => {
                for item in items {
                    scan(item, depth + 1, add);
                }
            }
            Value::Stream { dict, .. } => scan_entries(dict, depth, add),
            _ => {}
        }
        fn scan_entries(entries: &[(Value, Value)], depth: usize, add: &mut impl FnMut(&str)) {
            for (key, value) in entries {
                let Value::Name(name) = key else { continue };
                match name.as_slice() {
                    b"S" => {
                        if matches!(value, Value::Name(what) if what == b"Transparency") {
                            add("a transparency group is not allowed in PDF/X-1a");
                        }
                    }
                    b"BM" => {
                        let blending = match value {
                            Value::Name(what) => what != b"Normal",
                            Value::Array(items) => items.iter().any(
                                |item| !matches!(item, Value::Name(what) if what == b"Normal"),
                            ),
                            _ => false,
                        };
                        if blending {
                            add("a blend mode is not allowed in PDF/X-1a");
                        }
                    }
                    b"ca" | b"CA" => {
                        let alpha = match value {
                            Value::Real(number) => *number,
                            Value::Integer(number) => *number as f64,
                            _ => 1.0,
                        };
                        if alpha < 1.0 {
                            add("transparency is not allowed in PDF/X-1a");
                        }
                    }
                    b"SMask" => {
                        if !matches!(value, Value::Name(what) if what == b"None") {
                            add("a soft mask is not allowed in PDF/X-1a");
                        }
                    }
                    _ => {}
                }
                scan(value, depth + 1, add);
            }
        }
    }
    for object in document.objects.values() {
        scan(&object.value, 0, &mut add);
    }
    issues
}

/// The first name of a colour-space array, resolved.
fn colour_space_family(document: &Document, value: &Value) -> Option<String> {
    let resolved = resolve(document, value)?;
    let Value::Array(items) = resolved else {
        return None;
    };
    let Some(Value::Name(first)) = items.first().and_then(|item| resolve(document, item)) else {
        return None;
    };
    Some(String::from_utf8_lossy(first).into_owned())
}

/// Whether a Separation/DeviceN alternate space is allowed in PDF/X-1a
/// (DeviceCMYK, DeviceGray, or a Separation/DeviceN over one). Returns the
/// disallowed alternate's name when it is not.
fn x1a_disallowed_alternate(document: &Document, value: &Value, depth: usize) -> Option<String> {
    if depth > 8 {
        return Some("nested".into());
    }
    let resolved = resolve(document, value)?;
    match resolved {
        Value::Name(name) => match name.as_slice() {
            b"DeviceCMYK" | b"CMYK" | b"DeviceGray" | b"G" => None,
            other => Some(String::from_utf8_lossy(other).into_owned()),
        },
        Value::Array(items) => {
            let family = colour_space_family(document, resolved)?;
            match family.as_str() {
                "Separation" | "DeviceN" => items
                    .get(2)
                    .and_then(|alt| x1a_disallowed_alternate(document, alt, depth + 1)),
                other => Some(other.to_string()),
            }
        }
        _ => None,
    }
}

/// The PDF/X-1a colour-space findings: ICC-based and calibrated colour
/// spaces, a Separation/DeviceN alternate outside DeviceCMYK/DeviceGray,
/// an NChannel DeviceN attribute, and an Indexed base over a disallowed
/// space.
fn x1a_colour_space_issues(document: &Document) -> Vec<String> {
    fn scan(document: &Document, value: &Value, depth: usize, issues: &mut Vec<String>) {
        if depth > 16 {
            return;
        }
        match value {
            Value::Dictionary(entries) => {
                for (_, entry) in entries {
                    scan(document, entry, depth + 1, issues);
                }
            }
            Value::Array(items) => {
                if let Some(family) = colour_space_family(document, value) {
                    match family.as_str() {
                        "ICCBased" => push(
                            issues,
                            "an ICC-based (ICCBased) colour space is not allowed in PDF/X-1a",
                        ),
                        "CalRGB" | "CalGray" | "Lab" => push(
                            issues,
                            format!("a {family} colour space is not allowed in PDF/X-1a"),
                        ),
                        "Separation" | "DeviceN" => {
                            if let Some(alt) = items.get(2) {
                                if let Some(what) = x1a_disallowed_alternate(document, alt, 0) {
                                    push(
                                        issues,
                                        format!(
                                            "a Separation or DeviceN alternate space ({what}) is not allowed in PDF/X-1a"
                                        ),
                                    );
                                }
                            }
                            if family == "DeviceN" {
                                let nchannel = items
                                    .get(4)
                                    .and_then(|item| resolve(document, item))
                                    .and_then(|attributes| attributes.get(b"Subtype"))
                                    .is_some_and(|subtype| {
                                        matches!(subtype, Value::Name(name) if name == b"NChannel")
                                    });
                                if nchannel {
                                    push(
                                        issues,
                                        "an NChannel DeviceN colour space is not allowed in PDF/X-1a",
                                    );
                                }
                            }
                        }
                        _ => {}
                    }
                }
                for item in items {
                    scan(document, item, depth + 1, issues);
                }
            }
            Value::Stream { dict, .. } => {
                for (_, entry) in dict {
                    scan(document, entry, depth + 1, issues);
                }
            }
            _ => {}
        }
    }
    fn push(issues: &mut Vec<String>, issue: impl Into<String>) {
        let issue = issue.into();
        if !issues.contains(&issue) {
            issues.push(issue);
        }
    }
    let mut issues = Vec::new();
    let mut oids: Vec<i64> = document.objects.keys().copied().collect();
    oids.sort_unstable();
    for oid in oids {
        if let Some(object) = document.object(oid, 0) {
            scan(document, &object.value, 0, &mut issues);
        }
    }
    dedup(issues)
}

/// Write `document` as a PDF/X-1a:2003 file: PDF 1.4, the `GTS_PDFX`
/// output intent over `intent`'s ICC v2 CMYK profile, the PDF/X-1a
/// identification in the document information (`GTS_PDFXVersion`
/// `PDF/X-1:2003`, `GTS_PDFXConformance` `PDF/X-1a:2003`, `/Trapped
/// /False`) and the XMP packet.
///
/// The document is prepared through [`super::pdfx1a::prepare_pdfx1a`]
/// first: RGB and calibrated colour is converted into the intent's CMYK,
/// spot inks and overprint are preserved, and the tractable transparency
/// cases (no-op ExtGState entries, opaque transparency groups, opaque
/// image soft masks) are flattened. A document with remaining transparency
/// or unconvertible colour is refused with the typed blockers named. Run
/// [`check_pdfx1a`] on the result for the remaining checks.
pub fn write_pdfx1a(
    document: &Document,
    intent: &OutputIntent,
    metadata_date: &str,
) -> Result<Vec<u8>> {
    if intent.kind != OutputIntentKind::PdfX {
        return Err(Error::Validation {
            field_name: Some("OutputIntent".into()),
            predicate_name: None,
            message: "PDF/X-1a needs a PDF/X (GTS_PDFX) output intent".into(),
        });
    }
    if is_encrypted(document) {
        return Err(Error::Validation {
            field_name: Some("Encrypt".into()),
            predicate_name: None,
            message: "PDF/X-1a cannot be encrypted".into(),
        });
    }
    let _ = validate_icc_profile(&intent.profile, true, true)?;
    require_trim_boxes(document)?;
    let mut output = document.clone();
    let options = super::pdfx1a::Pdfx1aOptions::new(intent.clone());
    let report = super::pdfx1a::prepare_pdfx1a(&mut output, &options)?;
    if !report.blockers.is_empty() {
        return Err(Error::Validation {
            field_name: Some("PDF/X-1a".into()),
            predicate_name: None,
            message: format!(
                "PDF/X-1a:2003 needs flattened CMYK content: {}",
                super::pdfx1a::blockers_message(&report)
            ),
        });
    }
    output.version = Some("1.4".to_string());
    // `prepare_pdfx1a` set the catalogue's output intent to `intent`.
    let title = document_title(&output);
    set_xmp_metadata(&mut output, &xmp_pdfx1a(&title, metadata_date))?;
    set_info_entry(
        &mut output,
        b"GTS_PDFXVersion",
        Value::string(PDFX1A_VERSION.as_bytes()),
    )?;
    set_info_entry(
        &mut output,
        b"GTS_PDFXConformance",
        Value::string(PDFX1A_CONFORMANCE.as_bytes()),
    )?;
    set_info_entry(&mut output, b"Trapped", Value::name(b"False"))?;
    crate::writer::write(&output)
}

/// Write `document` as a PDF/A-2b file (ISO 19005-2): PDF 1.7, the
/// `pdfaid:part` 2 / `pdfaid:conformance` B XMP declaration and an sRGB
/// `GTS_PDFA1` OutputIntent, like the existing PDF/A-4 writer's. Run
/// [`check_pdfa2b`] to confirm the remaining requirements.
pub fn write_pdfa2b(document: &Document) -> Result<Vec<u8>> {
    if is_encrypted(document) {
        return Err(Error::Validation {
            field_name: Some("Encrypt".into()),
            predicate_name: None,
            message: "PDF/A-2b cannot be encrypted".into(),
        });
    }
    let mut output = document.clone();
    output.version = Some("1.7".to_string());
    let intent = OutputIntent {
        kind: OutputIntentKind::PdfA,
        profile: crate::writer::SRGB_ICC.to_vec(),
        channels: 3,
        condition_identifier: "sRGB".to_string(),
        info: Some("sRGB".to_string()),
        registry_name: None,
    };
    let intent_oid = output_intent_value(&mut output, &intent)?;
    {
        let catalog = catalog_entries_mut(&mut output)?;
        put(
            catalog,
            b"OutputIntents",
            Value::Array(vec![Value::Reference {
                oid: intent_oid,
                gen: 0,
            }]),
        );
    }
    let title = document_title(&output);
    set_xmp_metadata(&mut output, &xmp_pdfa2b(&title))?;
    crate::writer::write(&output)
}

// ---------------------------------------------------------------------------
// Checks over a written PDF.
// ---------------------------------------------------------------------------

fn output_intent_dicts(document: &Document) -> Vec<Value> {
    let Some(catalog) = document.catalog() else {
        return Vec::new();
    };
    let Some(intents) = catalog.get(b"OutputIntents") else {
        return Vec::new();
    };
    let Some(Value::Array(items)) = resolve(document, intents) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| resolve(document, item))
        .cloned()
        .collect()
}

fn pdfx_intents(document: &Document) -> Vec<Value> {
    output_intent_dicts(document)
        .into_iter()
        .filter(|intent| matches!(intent.get(b"S"), Some(Value::Name(name)) if name == b"GTS_PDFX"))
        .collect()
}

fn intent_profile_channels(document: &Document, intent: &Value) -> Option<i64> {
    let profile = resolve(document, intent.get(b"DestOutputProfile")?)?;
    let Value::Stream { dict, .. } = profile else {
        return None;
    };
    let n = dict
        .iter()
        .find(|(key, _)| matches!(key, Value::Name(name) if name == b"N"))
        .map(|(_, value)| value)?;
    match n {
        Value::Integer(n) => Some(*n),
        Value::Real(n) => Some(*n as i64),
        _ => None,
    }
}

fn has_cmyk_pdfx_intent(document: &Document) -> bool {
    pdfx_intents(document)
        .iter()
        .any(|intent| intent_profile_channels(document, intent) == Some(4))
}

fn xmp_string(document: &Document) -> Option<String> {
    let catalog = document.catalog()?;
    let metadata = resolve(document, catalog.get(b"Metadata")?)?;
    let Value::Stream { dict, bytes } = metadata else {
        return None;
    };
    let data = filters::decode_stream(dict, bytes).ok()?;
    Some(String::from_utf8_lossy(&data).into_owned())
}

/// The value of the XMP property `name` (`prefix:local`), written as an
/// element or as an attribute.
fn xmp_property(xml: &str, name: &str) -> Option<String> {
    let open = format!("<{name}");
    let close = format!("</{name}>");
    let mut rest = xml;
    while let Some(position) = rest.find(&open) {
        let after = &rest[position + open.len()..];
        let boundary = after
            .chars()
            .next()
            .is_some_and(|ch| ch == '>' || ch == '/' || ch.is_whitespace());
        if boundary {
            if let Some(gt) = after.find('>') {
                let empty = after[..gt].trim_end().ends_with('/');
                if !empty {
                    let content = &after[gt + 1..];
                    if let Some(end) = content.find(&close) {
                        return Some(content[..end].trim().to_string());
                    }
                }
            }
        }
        rest = &rest[position + open.len()..];
    }
    let attr = format!("{name}=");
    let position = xml.find(&attr)?;
    let rest = xml[position + attr.len()..].trim_start();
    let quote = rest.chars().next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let end = rest[1..].find(quote)?;
    Some(rest[1..1 + end].trim().to_string())
}

fn pages_without_trim(document: &Document) -> usize {
    document
        .pages()
        .iter()
        .filter(|page| !page_has_trim_box(document, page))
        .count()
}

fn contains_type3(document: &Document) -> bool {
    fn scan(value: &Value, depth: usize) -> bool {
        if depth > 16 {
            return false;
        }
        match value {
            Value::Dictionary(entries) => {
                if matches!(
                    entries
                        .iter()
                        .find(|(key, _)| matches!(key, Value::Name(name) if name == b"Subtype"))
                        .map(|(_, value)| value),
                    Some(Value::Name(name)) if name == b"Type3"
                ) {
                    return true;
                }
                entries.iter().any(|(_, value)| scan(value, depth + 1))
            }
            Value::Array(items) => items.iter().any(|item| scan(item, depth + 1)),
            Value::Stream { dict, .. } => dict.iter().any(|(_, value)| scan(value, depth + 1)),
            _ => false,
        }
    }
    document
        .objects
        .values()
        .any(|object| scan(&object.value, 0))
}

// --- colour scanning -----------------------------------------------------

fn is_device_rgb_name(name: &[u8]) -> bool {
    name == b"DeviceRGB" || name == b"RGB"
}

/// Whether a colour space value is device RGB: `/DeviceRGB` (`/RGB` in
/// inline images), or an `/Indexed` space over it.
fn is_device_rgb_value(document: &Document, value: &Value) -> bool {
    let Some(value) = resolve(document, value) else {
        return false;
    };
    match value {
        Value::Name(name) => is_device_rgb_name(name),
        Value::Array(items) => {
            let base = match items.first().and_then(|item| resolve(document, item)) {
                Some(Value::Name(name)) if name == b"Indexed" || name == b"I" => items.get(1),
                _ => None,
            };
            base.is_some_and(|base| {
                matches!(resolve(document, base), Some(Value::Name(name)) if is_device_rgb_name(name))
            })
        }
        _ => false,
    }
}

fn resource_entry<'a>(
    document: &'a Document,
    resources: Option<&'a Value>,
    category: &[u8],
    name: &[u8],
) -> Option<&'a Value> {
    let resources = resolve(document, resources?)?;
    let category_value = resources.get(category)?;
    let category = resolve(document, category_value)?;
    category.get(name)
}

fn resource_resolved<'a>(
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

fn default_rgb_managed(document: &Document, resources: Option<&Value>) -> bool {
    resource_resolved(document, resources, b"ColorSpace", b"DefaultRGB").is_some()
}

/// What one page uses in device RGB, in the order found.
#[derive(Default)]
struct RgbScan {
    found: Vec<String>,
    known: HashSet<String>,
    seen: HashSet<i64>,
}

impl RgbScan {
    fn add(&mut self, what: String) {
        if self.known.insert(what.clone()) {
            self.found.push(what);
        }
    }

    fn scan_page(&mut self, document: &Document, page: &Page<'_>) {
        let resources = page.resources();
        if let Some(group) = page.dict().get(b"Group") {
            self.check_group(document, group, resources);
        }
        if let Ok(bytes) = page.content_bytes() {
            self.scan_content(document, &bytes, resources, 0);
        }
    }

    fn scan_content(
        &mut self,
        document: &Document,
        bytes: &[u8],
        resources: Option<&Value>,
        depth: usize,
    ) {
        if depth > 16 {
            return;
        }
        let managed = default_rgb_managed(document, resources);
        let Ok(items) = parse_content(bytes) else {
            return;
        };
        for item in items {
            match item {
                ContentItem::InlineImage(image) => {
                    if !managed {
                        self.inline_image(document, &image, resources);
                    }
                }
                ContentItem::Operator(operation) => {
                    let last_name = || match operation.operands.last() {
                        Some(Value::Name(name)) => Some(name.as_slice()),
                        _ => None,
                    };
                    match operation.operator.as_slice() {
                        b"rg" | b"RG" if !managed => {
                            self.add("RGB fills or strokes".into());
                        }
                        b"cs" | b"CS" if !managed => {
                            if let Some(name) = last_name() {
                                let rgb = is_device_rgb_name(name)
                                    || resource_resolved(document, resources, b"ColorSpace", name)
                                        .is_some_and(|space| is_device_rgb_value(document, space));
                                if rgb {
                                    self.add("RGB fills or strokes".into());
                                }
                            }
                        }
                        b"sh" => {
                            if let Some(name) = last_name() {
                                if let Some(shading) =
                                    resource_resolved(document, resources, b"Shading", name)
                                {
                                    self.check_shading(document, shading, managed);
                                }
                            }
                        }
                        b"scn" | b"SCN" => {
                            if let Some(name) = last_name() {
                                if let Some(pattern) =
                                    resource_entry(document, resources, b"Pattern", name)
                                {
                                    self.check_pattern(
                                        document, pattern, resources, managed, depth,
                                    );
                                }
                            }
                        }
                        b"gs" => {
                            if let Some(name) = last_name() {
                                if let Some(gs) =
                                    resource_resolved(document, resources, b"ExtGState", name)
                                {
                                    if let Some(mask) = gs.get(b"SMask") {
                                        if let Some(form) =
                                            resolve(document, mask).and_then(|mask| mask.get(b"G"))
                                        {
                                            self.scan_form(document, form, resources, depth + 1);
                                        }
                                    }
                                }
                            }
                        }
                        b"Do" => {
                            if let Some(name) = last_name() {
                                if let Some(raw) =
                                    resource_entry(document, resources, b"XObject", name)
                                {
                                    self.xobject(document, raw, resources, managed, depth);
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    fn inline_image(
        &mut self,
        document: &Document,
        image: &InlineImage,
        resources: Option<&Value>,
    ) {
        let Some((_, color_space)) = image.header.iter().find(|(key, _)| key == b"ColorSpace")
        else {
            return;
        };
        // A name may name a resource colour space; a direct DeviceRGB/RGB
        // name is device RGB itself.
        let resolved = match color_space {
            Value::Name(name)
                if !matches!(
                    name.as_slice(),
                    b"DeviceRGB" | b"RGB" | b"G" | b"DeviceGray" | b"CMYK" | b"DeviceCMYK"
                ) =>
            {
                resource_resolved(document, resources, b"ColorSpace", name)
            }
            other => Some(other),
        };
        if resolved.is_some_and(|space| is_device_rgb_value(document, space)) {
            self.add("an RGB inline image".into());
        }
    }

    fn xobject(
        &mut self,
        document: &Document,
        raw: &Value,
        resources: Option<&Value>,
        managed: bool,
        depth: usize,
    ) {
        let oid = match raw {
            Value::Reference { oid, .. } => Some(*oid),
            _ => None,
        };
        let Some(value) = resolve(document, raw) else {
            return;
        };
        match value.get(b"Subtype") {
            Some(Value::Name(subtype)) if subtype == b"Image" => {
                if managed {
                    return;
                }
                if let Some(oid) = oid {
                    if !self.seen.insert(oid) {
                        return;
                    }
                }
                if value.get(b"ImageMask") == Some(&Value::Boolean(true)) {
                    return;
                }
                let rgb = value
                    .get(b"ColorSpace")
                    .is_some_and(|space| is_device_rgb_value(document, space));
                if rgb {
                    let width = value
                        .get(b"Width")
                        .and_then(|value| match value {
                            Value::Integer(n) => Some(*n),
                            Value::Real(n) => Some(*n as i64),
                            _ => None,
                        })
                        .unwrap_or(0);
                    let height = value
                        .get(b"Height")
                        .and_then(|value| match value {
                            Value::Integer(n) => Some(*n),
                            Value::Real(n) => Some(*n as i64),
                            _ => None,
                        })
                        .unwrap_or(0);
                    let id = oid.unwrap_or(0);
                    self.add(format!("an RGB image (object {id}, {width} × {height} px)"));
                }
            }
            Some(Value::Name(subtype)) if subtype == b"Form" => {
                self.scan_form(document, raw, resources, depth + 1);
            }
            _ => {}
        }
    }

    fn scan_form(
        &mut self,
        document: &Document,
        form: &Value,
        parent_resources: Option<&Value>,
        depth: usize,
    ) {
        if depth > 16 {
            return;
        }
        if let Value::Reference { oid, .. } = form {
            if !self.seen.insert(*oid) {
                return;
            }
        }
        let Some(Value::Stream { dict, bytes }) = resolve(document, form) else {
            return;
        };
        let own_resources = dict_entry(dict, b"Resources");
        let resources = match own_resources {
            Some(resources) => resolve(document, resources),
            None => parent_resources,
        };
        if let Some(group) = dict_entry(dict, b"Group") {
            self.check_group(document, group, resources);
        }
        if let Ok(data) = filters::decode_stream(dict, bytes) {
            self.scan_content(document, &data, resources, depth + 1);
        }
    }

    fn check_group(&mut self, document: &Document, group: &Value, resources: Option<&Value>) {
        if default_rgb_managed(document, resources) {
            return;
        }
        if let Some(space) = resolve(document, group).and_then(|group| group.get(b"CS")) {
            if is_device_rgb_value(document, space) {
                self.add("a transparency group blending in RGB".into());
            }
        }
    }

    fn check_shading(&mut self, document: &Document, shading: &Value, managed: bool) {
        if managed {
            return;
        }
        let Some(value) = resolve(document, shading) else {
            return;
        };
        let entries: &[(Value, Value)] = match value {
            Value::Dictionary(entries) => entries,
            Value::Stream { dict, .. } => dict,
            _ => return,
        };
        let rgb = entries
            .iter()
            .find(|(key, _)| matches!(key, Value::Name(name) if name == b"ColorSpace"))
            .map(|(_, space)| space)
            .is_some_and(|space| is_device_rgb_value(document, space));
        if rgb {
            self.add("RGB gradients".into());
        }
    }

    fn check_pattern(
        &mut self,
        document: &Document,
        pattern: &Value,
        resources: Option<&Value>,
        managed: bool,
        depth: usize,
    ) {
        let Some(value) = resolve(document, pattern) else {
            return;
        };
        match value {
            Value::Dictionary(entries) => {
                if let Some((_, shading)) = entries
                    .iter()
                    .find(|(key, _)| matches!(key, Value::Name(name) if name == b"Shading"))
                {
                    self.check_shading(document, shading, managed);
                }
            }
            Value::Stream { .. } => self.scan_form(document, pattern, resources, depth + 1),
            _ => {}
        }
    }
}

/// Device-RGB use over every page, grouped by kind, formatted with `suffix`.
pub(crate) fn rgb_usage_issues(document: &Document, suffix: &str) -> Vec<String> {
    let mut found: Vec<(String, Vec<usize>)> = Vec::new();
    let mut at: HashMap<String, usize> = HashMap::new();
    for (index, page) in document.pages().iter().enumerate() {
        let mut scan = RgbScan::default();
        scan.scan_page(document, page);
        for what in scan.found {
            match at.get(&what).and_then(|position| found.get_mut(*position)) {
                Some((_, pages)) => pages.push(index + 1),
                None => {
                    at.insert(what.clone(), found.len());
                    found.push((what, vec![index + 1]));
                }
            }
        }
    }
    found
        .into_iter()
        .map(|(what, pages)| {
            let list: Vec<String> = pages.iter().take(10).map(ToString::to_string).collect();
            let more = if pages.len() > 10 { ", …" } else { "" };
            let plural = if pages.len() == 1 { "" } else { "s" };
            format!("{what} on page{plural} {}{more}: {suffix}", list.join(", "))
        })
        .collect()
}

/// Device RGB under a CMYK output intent (ISO 15930-7): RGB is allowed
/// only when colour-managed (ICCBased RGB, or DeviceRGB under a
/// `/DefaultRGB` colour space).
fn device_rgb_issues(document: &Document) -> Vec<String> {
    if !has_cmyk_pdfx_intent(document) {
        return Vec::new();
    }
    rgb_usage_issues(
        document,
        "under a CMYK output intent RGB needs an ICC profile",
    )
}

// --- font scanning -------------------------------------------------------

fn font_embedded(document: &Document, font: &Value) -> bool {
    let Some(font) = resolve(document, font) else {
        return true;
    };
    match font.get(b"Subtype") {
        Some(Value::Name(subtype)) if subtype == b"Type3" => true,
        Some(Value::Name(subtype)) if subtype == b"Type0" => {
            let descriptor = font
                .get(b"DescendantFonts")
                .and_then(|value| resolve(document, value))
                .and_then(|value| match value {
                    Value::Array(items) => items.first(),
                    _ => None,
                })
                .and_then(|value| resolve(document, value))
                .and_then(|descendant| descendant.get(b"FontDescriptor"))
                .and_then(|value| resolve(document, value));
            descriptor.is_some_and(has_font_file)
        }
        _ => font
            .get(b"FontDescriptor")
            .and_then(|value| resolve(document, value))
            .is_some_and(has_font_file),
    }
}

fn has_font_file(descriptor: &Value) -> bool {
    [&b"FontFile"[..], b"FontFile2", b"FontFile3"]
        .iter()
        .any(|key| descriptor.get(key).is_some())
}

/// Scan a content stream (and the forms it draws) for text shown with a
/// font that is not embedded; adds the unembedded fonts' names.
fn scan_unembedded_fonts(
    document: &Document,
    bytes: &[u8],
    resources: Option<&Value>,
    depth: usize,
    seen: &mut HashSet<i64>,
    found: &mut BTreeSet<String>,
) {
    if depth > 16 {
        return;
    }
    let Ok(items) = parse_content(bytes) else {
        return;
    };
    let mut font: Option<Value> = None;
    let mut mode: i64 = 0;
    let mut saved: Vec<(Option<Value>, i64)> = Vec::new();
    for item in items {
        let ContentItem::Operator(operation) = item else {
            continue;
        };
        match operation.operator.as_slice() {
            b"q" => saved.push((font.clone(), mode)),
            b"Q" => {
                if let Some((saved_font, saved_mode)) = saved.pop() {
                    font = saved_font;
                    mode = saved_mode;
                }
            }
            b"Tf" => {
                font = match operation.operands.first() {
                    Some(Value::Name(name)) => {
                        resource_resolved(document, resources, b"Font", name).cloned()
                    }
                    _ => None,
                };
            }
            b"Tr" => {
                if let Some(Value::Integer(value)) = operation.operands.first() {
                    mode = *value;
                }
            }
            b"Tj" | b"TJ" | b"'" | b"\"" if mode != 3 => {
                if let Some(font) = font.as_ref() {
                    if !font_embedded(document, font) {
                        let name = match font.get(b"BaseFont") {
                            Some(Value::Name(name)) => String::from_utf8_lossy(name).into_owned(),
                            _ => "(unnamed)".to_string(),
                        };
                        found.insert(name);
                    }
                }
            }
            b"Do" => {
                let Some(Value::Name(name)) = operation.operands.last() else {
                    continue;
                };
                let Some(raw) = resource_entry(document, resources, b"XObject", name) else {
                    continue;
                };
                let Some(Value::Stream { dict, bytes }) = resolve(document, raw) else {
                    continue;
                };
                let is_form = matches!(dict.iter().find(|(key, _)| matches!(key, Value::Name(name) if name == b"Subtype")), Some((_, Value::Name(subtype))) if subtype == b"Form");
                if !is_form {
                    continue;
                }
                if let Value::Reference { oid, .. } = raw {
                    if !seen.insert(*oid) {
                        continue;
                    }
                }
                let own_resources = dict
                    .iter()
                    .find(|(key, _)| matches!(key, Value::Name(name) if name == b"Resources"))
                    .map(|(_, value)| value);
                let form_resources = match own_resources {
                    Some(resources) => resolve(document, resources),
                    None => resources,
                };
                if let Ok(data) = filters::decode_stream(dict, bytes) {
                    scan_unembedded_fonts(document, &data, form_resources, depth + 1, seen, found);
                }
            }
            _ => {}
        }
    }
}

pub(crate) fn unembedded_font_issues(document: &Document, suffix: &str) -> Vec<String> {
    let mut found: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (index, page) in document.pages().iter().enumerate() {
        let Ok(bytes) = page.content_bytes() else {
            continue;
        };
        let mut seen = HashSet::new();
        let mut names = BTreeSet::new();
        scan_unembedded_fonts(document, &bytes, page.resources(), 0, &mut seen, &mut names);
        for name in names {
            let pages = found.entry(name).or_default();
            if pages.last() != Some(&(index + 1)) {
                pages.push(index + 1);
            }
        }
    }
    found
        .into_iter()
        .map(|(name, pages)| {
            let list: Vec<String> = pages.iter().take(10).map(ToString::to_string).collect();
            let more = if pages.len() > 10 { ", …" } else { "" };
            let plural = if pages.len() == 1 { "" } else { "s" };
            format!(
                "the font {name} isn't embedded (page{plural} {}{more}): {suffix}",
                list.join(", ")
            )
        })
        .collect()
}

// --- PDF/X-4 check -------------------------------------------------------

/// PDF/X-4 checks on a written file: what's missing or not allowed,
/// device RGB under the CMYK output intent included (empty = passes these
/// checks). Mirrors DesignCraft's `check_pdfx4`.
pub fn check_pdfx4(pdf: &[u8]) -> Vec<String> {
    let mut issues = Vec::new();
    if !pdf.starts_with(b"%PDF-1.") || pdf.get(7).is_none_or(|v| *v > b'6') {
        issues.push("the PDF version must be 1.6 or lower".into());
    }
    let document = match crate::parse(pdf) {
        Ok(document) => document,
        Err(_) => {
            issues.push("the file couldn't be parsed".into());
            return issues;
        }
    };
    let intents = pdfx_intents(&document);
    if intents.is_empty() {
        issues.push("no PDF/X output intent".into());
    }
    if !intents
        .iter()
        .any(|intent| intent.get(b"DestOutputProfile").is_some())
    {
        issues.push("the output intent has no destination profile".into());
    }
    if info_text(&document, b"GTS_PDFXVersion").as_deref() != Some(PDFX4_VERSION) {
        issues.push("the document information doesn't name PDF/X-4".into());
    }
    let xmp = xmp_string(&document);
    if xmp
        .as_deref()
        .and_then(|xml| xmp_property(xml, "pdfxid:GTS_PDFXVersion"))
        .as_deref()
        != Some(PDFX4_VERSION)
    {
        issues.push("the XMP metadata doesn't name PDF/X-4".into());
    }
    if xmp
        .as_deref()
        .and_then(|xml| xmp_property(xml, "xmp:MetadataDate"))
        .is_none()
    {
        issues.push("the XMP metadata has no xmp:MetadataDate".into());
    }
    if xmp
        .as_deref()
        .and_then(|xml| xmp_property(xml, "xmpMM:VersionID"))
        .is_none()
    {
        issues.push("the XMP metadata has no xmpMM:VersionID".into());
    }
    if String::from_utf8_lossy(pdf).contains("/Interpolate true") {
        issues.push("an image asks for interpolation".into());
    }
    if is_encrypted(&document) {
        issues.push("the file is encrypted".into());
    }
    if pages_without_trim(&document) > 0 {
        issues.push("every page needs a trim box".into());
    }
    if contains_type3(&document) {
        issues.push("Type 3 fonts aren't allowed".into());
    }
    issues.extend(box_nesting_issues(&document));
    issues.extend(device_rgb_issues(&document));
    issues.extend(unembedded_font_issues(
        &document,
        "PDF/X-4 needs every font used for visible text embedded",
    ));
    issues
}

/// The document information's `GTS_PDFXVersion` (`PDF/X-4`,
/// `PDF/X-1:2003`, ...): `Ok(None)` for a readable PDF with no
/// declaration; an error for an unreadable PDF or one without pages.
pub fn pdfx_version(pdf: &[u8]) -> std::result::Result<Option<String>, &'static str> {
    let document = crate::parse(pdf).map_err(|_| "invalid or unreadable PDF")?;
    if document.pages().is_empty() {
        return Err("invalid PDF: no readable pages");
    }
    Ok(info_text(&document, b"GTS_PDFXVersion"))
}

// --- PDF/X-1a check ------------------------------------------------------

/// PDF/X-1a:2003 checks on a written file (empty = passes these checks):
/// PDF 1.4, the `GTS_PDFX` output intent over an ICC v2 CMYK profile, the
/// PDF/X-1a identification in the document information and XMP, no
/// interpolation, no encryption, a trim box on every page, the box-nesting
/// rules, no transparency or blend modes, and only DeviceCMYK,
/// DeviceGray, Separation and DeviceN colour.
pub fn check_pdfx1a(pdf: &[u8]) -> Vec<String> {
    let mut issues = Vec::new();
    if !pdf.starts_with(b"%PDF-1.4") {
        issues.push("the PDF version must be 1.4".into());
    }
    let document = match crate::parse(pdf) {
        Ok(document) => document,
        Err(_) => {
            issues.push("the file couldn't be parsed".into());
            return issues;
        }
    };
    let intents = pdfx_intents(&document);
    if intents.is_empty() {
        issues.push("no PDF/X output intent".into());
    }
    if !intents
        .iter()
        .any(|intent| intent.get(b"DestOutputProfile").is_some())
    {
        issues.push("the output intent has no destination profile".into());
    }
    for intent in &intents {
        if let Some(Value::Stream { bytes, .. }) = intent
            .get(b"DestOutputProfile")
            .and_then(|profile| resolve(&document, profile))
        {
            if let Some(header) = icc_header(bytes) {
                if header.version_major != 2 {
                    issues.push(format!(
                        "the output intent's profile is ICC v{}, and PDF/X-1a (PDF 1.4) allows only ICC v2 profiles",
                        header.version_major
                    ));
                }
            }
        }
    }
    if info_text(&document, b"GTS_PDFXVersion").as_deref() != Some(PDFX1A_VERSION) {
        issues.push("the document information doesn't name PDF/X-1:2003".into());
    }
    if info_text(&document, b"GTS_PDFXConformance").as_deref() != Some(PDFX1A_CONFORMANCE) {
        issues.push("the document information doesn't name PDF/X-1a:2003".into());
    }
    let trapped = document
        .trailer
        .as_ref()
        .and_then(|trailer| trailer.get(b"Info"))
        .and_then(|info| resolve(&document, info))
        .and_then(|info| info.get(b"Trapped"));
    if !matches!(trapped, Some(Value::Name(name)) if name == b"True" || name == b"False") {
        issues.push("the document information needs /Trapped True or False".into());
    }
    let xmp = xmp_string(&document);
    if xmp
        .as_deref()
        .and_then(|xml| xmp_property(xml, "pdfxid:GTS_PDFXVersion"))
        .as_deref()
        != Some(PDFX1A_VERSION)
    {
        issues.push("the XMP metadata doesn't name PDF/X-1:2003".into());
    }
    if xmp
        .as_deref()
        .and_then(|xml| xmp_property(xml, "pdfxid:GTS_PDFXConformance"))
        .as_deref()
        != Some(PDFX1A_CONFORMANCE)
    {
        issues.push("the XMP metadata doesn't name PDF/X-1a:2003".into());
    }
    if String::from_utf8_lossy(pdf).contains("/Interpolate true") {
        issues.push("an image asks for interpolation".into());
    }
    if is_encrypted(&document) {
        issues.push("the file is encrypted".into());
    }
    if pages_without_trim(&document) > 0 {
        issues.push("every page needs a trim box".into());
    }
    issues.extend(box_nesting_issues(&document));
    issues.extend(transparency_issues(&document));
    issues.extend(x1a_colour_space_issues(&document));
    issues.extend(rgb_usage_issues(
        &document,
        "PDF/X-1a allows only DeviceCMYK, DeviceGray, Separation and DeviceN; DeviceRGB is not allowed",
    ));
    issues.extend(unembedded_font_issues(
        &document,
        "PDF/X-1a needs every font used for visible text embedded",
    ));
    dedup(issues)
}

// --- PDF/A-2b check ------------------------------------------------------

fn contains_filter_name(document: &Document, name: &[u8]) -> bool {
    fn scan(value: &Value, name: &[u8], depth: usize) -> bool {
        if depth > 16 {
            return false;
        }
        match value {
            Value::Stream { dict, .. } => {
                let filters = dict
                    .iter()
                    .find(|(key, _)| matches!(key, Value::Name(key) if key == b"Filter"));
                let matches_filter = match filters.map(|(_, value)| value) {
                    Some(Value::Name(filter)) => filter == name,
                    Some(Value::Array(items)) => items
                        .iter()
                        .any(|item| matches!(item, Value::Name(filter) if filter == name)),
                    _ => false,
                };
                matches_filter || dict.iter().any(|(_, value)| scan(value, name, depth + 1))
            }
            Value::Dictionary(entries) => entries
                .iter()
                .any(|(_, value)| scan(value, name, depth + 1)),
            Value::Array(items) => items.iter().any(|item| scan(item, name, depth + 1)),
            _ => false,
        }
    }
    document
        .objects
        .values()
        .any(|object| scan(&object.value, name, 0))
}

fn contains_javascript(document: &Document) -> bool {
    fn scan(value: &Value, depth: usize) -> bool {
        if depth > 16 {
            return false;
        }
        match value {
            Value::Dictionary(entries) => {
                let is_action = entries.iter().any(|(key, value)| {
                    matches!(key, Value::Name(name) if name == b"S")
                        && matches!(value, Value::Name(name) if name == b"JavaScript")
                });
                is_action || entries.iter().any(|(_, value)| scan(value, depth + 1))
            }
            Value::Array(items) => items.iter().any(|item| scan(item, depth + 1)),
            Value::Stream { dict, .. } => dict.iter().any(|(_, value)| scan(value, depth + 1)),
            _ => false,
        }
    }
    document
        .objects
        .values()
        .any(|object| scan(&object.value, 0))
}

fn has_embedded_files(document: &Document) -> bool {
    document
        .catalog()
        .and_then(|catalog| catalog.get(b"Names"))
        .and_then(|names| resolve(document, names))
        .is_some_and(|names| names.get(b"EmbeddedFiles").is_some())
}

/// PDF/A-2b checks on a written file (empty = passes these checks): PDF
/// 1.7, the `pdfaid:part` 2 and `pdfaid:conformance` B XMP declaration, an
/// OutputIntent with a destination profile, no encryption, no LZWDecode,
/// no JavaScript, no embedded files, and embedded fonts.
pub fn check_pdfa2b(pdf: &[u8]) -> Vec<String> {
    let mut issues = Vec::new();
    if !pdf.starts_with(b"%PDF-1.7") {
        issues.push("the PDF version must be 1.7".into());
    }
    let document = match crate::parse(pdf) {
        Ok(document) => document,
        Err(_) => {
            issues.push("the file couldn't be parsed".into());
            return issues;
        }
    };
    let xmp = xmp_string(&document);
    match xmp.as_deref() {
        Some(xml) => {
            if xmp_property(xml, "pdfaid:part").as_deref() != Some("2") {
                issues.push("the XMP metadata doesn't declare PDF/A-2".into());
            }
            if xmp_property(xml, "pdfaid:conformance").as_deref() != Some("B") {
                issues.push("the XMP metadata doesn't declare PDF/A-2b".into());
            }
        }
        None => issues.push("the XMP metadata doesn't declare PDF/A-2b".into()),
    }
    let intents = output_intent_dicts(&document);
    if intents.is_empty() {
        issues.push("no PDF/A output intent".into());
    } else if !intents
        .iter()
        .any(|intent| intent.get(b"DestOutputProfile").is_some())
    {
        issues.push("the output intent has no destination profile".into());
    }
    if is_encrypted(&document) {
        issues.push("the file is encrypted".into());
    }
    if contains_filter_name(&document, b"LZWDecode") {
        issues.push("LZWDecode is not allowed in PDF/A-2b".into());
    }
    if contains_javascript(&document) {
        issues.push("JavaScript is not allowed in PDF/A-2b".into());
    }
    if has_embedded_files(&document) {
        issues.push("embedded files are not allowed in PDF/A-2b".into());
    }
    issues.extend(unembedded_font_issues(
        &document,
        "PDF/A-2b needs every font used for visible text embedded",
    ));
    issues
}

#[cfg(test)]
mod tests;
