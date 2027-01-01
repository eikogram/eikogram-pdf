//! Prepress and print-production support for the PDF writer: page boxes,
//! trim/bleed and printer's marks, Separation and DeviceN ink colour spaces
//! with spot/process gradient shadings, overprint and blend-mode graphics
//! states, ICC output intents, optional-content groups, and the PDF/X-4,
//! PDF/X-1a:2003 and PDF/A-2b writers with their conformance checks.
//!
//! The PDF-generation algorithms and rules here are ported from the
//! DesignCraft PDF export (`crates/pdf` of storytold/designcraft, MIT OR
//! Apache-2.0, taken under the MIT license) onto this crate's own COS
//! document model; see `NOTICE` for the attribution. DesignCraft's
//! page-layout, composition, flattening and proofing dependencies are not
//! pulled in: this module writes directly through [`crate::writer`].
//!
//! What is covered:
//!
//! * [`boxes`] — the MediaBox/CropBox/BleedBox/TrimBox/ArtBox layout from a
//!   trim rectangle and per-side bleed, the PDF/X box-nesting rules, and
//!   applying boxes to a page.
//! * [`marks`] — crop and bleed marks, registration targets, centre marks
//!   (default and Japanese styles), process/grey colour bars, and the typed
//!   page-information (slug) line (`PageInfo`, `draw_page_info`,
//!   `draw_marks_with_info`) drawn in registration or contrast ink with a
//!   Helvetica font resource, clipped to the band outside the trim and
//!   bleed. Mark geometry is drawn as content-stream operators in the
//!   `/Separation /All` registration ink.
//! * [`inks`] — `/Separation` and `/DeviceN` colour spaces with exact
//!   linear tint transforms, axial (`/ShadingType 2`) and radial
//!   (`/ShadingType 3`) shading dictionaries over Type 3 stitching
//!   functions, `/PatternType 2` shading-pattern dictionaries and page
//!   pattern resources (`shading_pattern`, `set_page_shading_pattern`), and
//!   the spot/process gradient ink planner (Separation for a single spot,
//!   DeviceN with process colorants first for mixed inks and overprinting
//!   process gradients).
//! * [`forms`] — AcroForm forms: text, check box, combo/list choice and
//!   push-button fields with widget annotations, `/AP /N` appearance
//!   streams, the document `/AcroForm` (`/Fields`, `/DR`, `/DA`,
//!   `/NeedAppearances`), and safe `/URI` / `/GoTo` actions (no
//!   JavaScript).
//! * [`graphics`] — ExtGState dictionaries for overprint (`/op`, `/OP`,
//!   `/OPM`), alpha (`/CA`, `/ca`) and blend modes (`/BM`), plus
//!   transparency-group dictionaries.
//! * [`pdfx`] — `write_pdfx4`, `write_pdfx1a`, `write_pdfa2b`, the
//!   checks `check_pdfx4`, `check_pdfx1a`, `check_pdfa2b`, `pdfx_version`,
//!   the ICC output-intent builder and the XMP packets.
//! * [`ocg`] — optional-content groups: `/OCProperties`, page `/Properties`
//!   resources and marked-content wrapping.
//! * [`color`] — colour conversion into a destination CMYK profile
//!   ([`CmykConverter`], [`ColorConversionOptions`]): sRGB and working
//!   CMYK to the destination with the solid/image intents and black point
//!   compensation, Preserve Numbers, the `DefaultCMYK`/`DefaultRGB`
//!   resource scopes over Pages, Form XObjects, soft-mask forms, tiling
//!   patterns and Type 3 fonts, and the document conversion lane
//!   ([`convert_document_colors`], [`convert_document_to_destination`]) for
//!   content-stream colour operators, resource colour spaces, images and
//!   shadings.
//! * [`pdfx1a`] — PDF/X-1a:2003 preparation ([`prepare_pdfx1a`]): convert
//!   compliant colour to DeviceCMYK/Separation/DeviceN, preserve spot inks
//!   and overprint, flatten no-op graphics states, opaque transparency
//!   groups and opaque image soft masks, and return typed
//!   [`Pdfx1aBlocker`] codes for the transparency and colour that remain.
//! * [`placed`] — placed-PDF page embedding ([`place_pdf_page`]): import a
//!   source PDF page as a `/Subtype /Form` XObject, cloning its content
//!   stream and complete resource graph (fonts, images, colour spaces,
//!   ExtGStates, patterns, shadings, nested forms and soft masks), mapping
//!   the source page box, `/Rotate` and `/UserUnit` into the placement
//!   matrix, carrying the page `/Group`, importing and merging
//!   optional-content groups (and flattening them on request), checking or
//!   relabelling the source PDF version (1.7 → 1.6 for PDF/X-4), and
//!   optionally importing link annotations and named destinations.
//!
//! Not covered here: JavaScript actions.

use crate::error::{Error, Result};
use crate::model::{Document, Object, Value};

pub mod attachments;
pub mod boxes;
/// The raster image pipeline ([`crate::images`]) is also reachable from the
/// prepress namespace.
pub use crate::images;
pub mod color;
pub mod forms;
pub mod graphics;
pub mod inks;
pub mod marks;
pub mod ocg;
pub mod pdfx;
pub mod pdfx1a;
pub mod placed;

mod text;

pub use attachments::{add_attachments, AfRelationship, EmbeddedFileDescriptor};
pub use boxes::{
    box_nesting_issues, boxes_for_trim, page_boxes, page_has_trim_box, set_page_boxes, Bleed,
    Boxes, Rect,
};
pub use color::{
    apply_default_cmyk, apply_default_rgb, builtin_cmyk_profile, convert_document_colors,
    convert_document_to_destination, destination_cmyk_profile, destination_output_intent,
    uses_device_cmyk, uses_device_rgb, working_cmyk_profile, CmykConverter, ColorConversion,
    ColorConversionOptions, ColorConversionReport, DeviceColor, DOCUMENT_CMYK,
};
pub use forms::{
    add_form_field, add_form_fields, is_safe_uri, CheckBoxOptions, ChoiceOptions, FieldStyle,
    FormAction, FormField, FormFieldKind, PushButtonOptions, TextOptions, ANNOT_HIDDEN,
    ANNOT_PRINT, FF_COMBO, FF_EDIT, FF_MULTILINE, FF_MULTI_SELECT, FF_PUSH_BUTTON, FF_READ_ONLY,
    FF_REQUIRED, HELVETICA_RESOURCE,
};
pub use graphics::{
    gs_operator, set_ext_gstate, transparency_group_dict, BlendMode, GraphicsState,
    GroupColorSpace, TransparencyGroup,
};
pub use inks::{
    axial_shading, axial_shading_value, linear_device_n_program, plan_gradient_inks,
    radial_shading, radial_shading_value, set_page_shading_pattern, shading_function,
    shading_pattern, Colorant, GradientInkPlan, GradientInkStop, InkColor, InkGradientStop,
    InkSpace, ProcessInk,
};
pub use marks::{
    draw_marks, draw_marks_with_info, draw_page_info, info_text, ink_name_room, mark_geometry,
    page_info_date, print_margins, Circle, ColorBar, InfoInk, InfoLine, InkNameLayout,
    MarkGeometry, MarkLine, MarkStyle, Marks, PageInfo, PageInfoLayout, Point, PAGE_INFO_FONT_NAME,
};
pub use ocg::{
    add_optional_content_group, ocg_marked_content_begin, ocg_marked_content_end, set_ocg_property,
    wrap_ocg_content, OcgInitial, OptionalContentGroup,
};
pub use pdfx::{
    check_pdfa2b, check_pdfx1a, check_pdfx4, icc_header, output_intent_value, pdfx_version,
    set_output_intent, utc_timestamp, write_pdfa2b, write_pdfx1a, write_pdfx4, IccHeader,
    OutputIntent, OutputIntentKind, PDFX1A_CONFORMANCE, PDFX1A_VERSION, PDFX4_VERSION,
};
pub use pdfx1a::{prepare_pdfx1a, Pdfx1aBlocker, Pdfx1aOptions, Pdfx1aReport};
pub use placed::{
    place_pdf_page, placement_matrix, PlacedOcg, PlacedOcgPolicy, PlacedPage, PlacedPdfOptions,
    PlacedPlacement, SourcePageBox,
};

/// Format a coordinate or operand deterministically: integers without a
/// decimal point, other values with up to four decimals and no trailing
/// zeros.
pub(crate) fn number(value: f64) -> String {
    if !value.is_finite() {
        return "0".to_string();
    }
    let rounded = (value * 10_000.0).round() / 10_000.0;
    if rounded == 0.0 {
        return "0".to_string();
    }
    if rounded.fract() == 0.0 {
        return format!("{}", rounded as i64);
    }
    let mut text = format!("{rounded:.4}");
    while text.ends_with('0') {
        text.pop();
    }
    if text.ends_with('.') {
        text.pop();
    }
    text
}

/// The object number of the page at `index`, which must be an indirect
/// object (s7.7.3.2).
pub(crate) fn page_oid(document: &Document, index: usize) -> Result<i64> {
    document
        .page(index)
        .and_then(|page| page.oid())
        .ok_or_else(|| Error::Serialize {
            message: format!("page {index} is out of range or is not an indirect object"),
        })
}

/// The page dictionary entries, mutably.
pub(crate) fn page_dict_mut(
    document: &mut Document,
    index: usize,
) -> Result<&mut Vec<(Value, Value)>> {
    let oid = page_oid(document, index)?;
    match document
        .objects
        .get_mut(&oid)
        .map(|object| &mut object.value)
    {
        Some(Value::Dictionary(entries)) => Ok(entries),
        _ => Err(Error::Serialize {
            message: format!("page {index} is missing or not a dictionary"),
        }),
    }
}

/// Replace `key` in a dictionary, keeping insertion order for existing keys
/// by retaining the old position.
pub(crate) fn put(entries: &mut Vec<(Value, Value)>, key: &[u8], value: Value) {
    entries.retain(|(existing, _)| !matches!(existing, Value::Name(name) if name == key));
    entries.push((Value::name(key.to_vec()), value));
}

/// The catalogue object number from the trailer `/Root`.
pub(crate) fn catalog_oid(document: &Document) -> Result<i64> {
    match document
        .trailer
        .as_ref()
        .and_then(|trailer| trailer.get(b"Root"))
    {
        Some(Value::Reference { oid, .. }) => Ok(*oid),
        _ => Err(Error::Serialize {
            message: "the document has no trailer /Root reference".into(),
        }),
    }
}

/// The catalogue object's dictionary entries, mutably.
pub(crate) fn catalog_entries_mut(document: &mut Document) -> Result<&mut Vec<(Value, Value)>> {
    let oid = catalog_oid(document)?;
    match document
        .objects
        .get_mut(&oid)
        .map(|object| &mut object.value)
    {
        Some(Value::Dictionary(entries)) => Ok(entries),
        _ => Err(Error::Serialize {
            message: "the document catalog is missing or not a dictionary".into(),
        }),
    }
}

/// The next free object number.
pub(crate) fn next_oid(document: &Document) -> i64 {
    document.objects.keys().copied().max().unwrap_or(0) + 1
}

/// Add or replace one named entry in a category of the page's resource
/// dictionary (`/ExtGState`, `/ColorSpace`, `/Properties`, ...).
pub(crate) fn set_page_resource(
    document: &mut Document,
    page_index: usize,
    category: &[u8],
    name: &[u8],
    value: Value,
) -> Result<()> {
    let existing = {
        let page = document.page(page_index).ok_or_else(|| Error::Serialize {
            message: format!("page {page_index} does not exist"),
        })?;
        page.resources().cloned()
    };
    let mut entries = match existing {
        Some(Value::Dictionary(entries)) => entries,
        _ => Vec::new(),
    };
    let mut category_entries = entries
        .iter()
        .find(|(key, _)| matches!(key, Value::Name(k) if k == category))
        .and_then(|(_, value)| match value {
            Value::Dictionary(entries) => Some(entries.clone()),
            Value::Reference { oid, gen } => match document.object(*oid, *gen) {
                Some(Object {
                    value: Value::Dictionary(entries),
                    ..
                }) => Some(entries.clone()),
                _ => None,
            },
            _ => None,
        })
        .unwrap_or_default();
    put(&mut category_entries, name, value);
    put(&mut entries, category, Value::Dictionary(category_entries));
    let page_entries = page_dict_mut(document, page_index)?;
    put(page_entries, b"Resources", Value::Dictionary(entries));
    Ok(())
}

/// Append a content stream to a page, wiring it into `/Contents` (a single
/// stream becomes an array of streams). Returns the new stream's object
/// number.
pub(crate) fn append_page_content(
    document: &mut Document,
    page_index: usize,
    content: &[u8],
) -> Result<i64> {
    let existing = document
        .page(page_index)
        .ok_or_else(|| Error::Serialize {
            message: format!("page {page_index} does not exist"),
        })?
        .dict()
        .get(b"Contents")
        .cloned();
    let oid = next_oid(document);
    document.insert(Object::indirect(
        Value::Stream {
            dict: vec![],
            bytes: content.to_vec(),
        },
        oid,
        0,
    ));
    let reference = Value::Reference { oid, gen: 0 };
    let page_entries = page_dict_mut(document, page_index)?;
    let contents = match existing {
        None | Some(Value::Null) => reference,
        Some(Value::Array(mut streams)) => {
            streams.push(reference);
            Value::Array(streams)
        }
        Some(single) => Value::Array(vec![single, reference]),
    };
    put(page_entries, b"Contents", contents);
    Ok(oid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_are_trimmed_and_deterministic() {
        assert_eq!(number(0.0), "0");
        assert_eq!(number(-0.0), "0");
        assert_eq!(number(3.0), "3");
        assert_eq!(number(0.25), "0.25");
        assert_eq!(number(14.173228), "14.1732");
        assert_eq!(number(f64::NAN), "0");
    }
}
