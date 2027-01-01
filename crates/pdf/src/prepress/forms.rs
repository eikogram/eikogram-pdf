//! Interactive PDF forms (AcroForm) and safe field actions.
//!
//! Ported from DesignCraft's `crates/pdf/src/forms.rs` and
//! `crates/pdf/src/forms/actions.rs` (MIT OR Apache-2.0, taken under the
//! MIT license) onto this crate's document model: text fields, check
//! boxes, combo and list boxes, and push buttons are added as widget
//! annotations with `/AP /N` appearance streams, the page `/Annots`, and
//! the catalog `/AcroForm` (`/Fields`, `/DR` with a `/Helv` font,
//! `/DA`, `/NeedAppearances`).
//!
//! Field appearance streams are generated at build time with the standard
//! Helvetica font (`/Helv`, WinAnsiEncoding), so `/NeedAppearances` is
//! written `false` and a viewer needs no font or layout to display the
//! fields. The appearance streams' `/Resources` carry the Helvetica font;
//! the AcroForm `/DR /Font /Helv` entry carries the same font.
//!
//! Actions: only `/S /URI` (with an `http`, `https` or `mailto` URI, checked
//! by [`is_safe_uri`]) and `/S /GoTo` (an explicit destination in this
//! document) are written. No JavaScript action is supported or written:
//! JavaScript is a script payload with no safe static check, so a caller
//! that needs it must add it outside this API. An unsafe or unsupported
//! URI, or a GoTo destination out of range, is rejected with a validation
//! error before the document is changed.
//!
//! No conformance or accessibility policy is applied here (that boundary
//! is elsewhere): the module writes the PDF form dictionaries and
//! appearance streams only.

use crate::error::{Error, Result};
use crate::model::{Document, Object, Value};
use crate::navigation::{text_string, Destination};

use super::text;
use super::{catalog_entries_mut, catalog_oid, next_oid, page_oid, put};

/// Field flag: the field is read-only (ISO 32000-1 Table 226, bit 1).
pub const FF_READ_ONLY: i64 = 1 << 0;
/// Field flag: the field is required (bit 2).
pub const FF_REQUIRED: i64 = 1 << 1;
/// Field flag: multi-line text field (bit 13).
pub const FF_MULTILINE: i64 = 1 << 12;
/// Field flag: push button (bit 17, button fields).
pub const FF_PUSH_BUTTON: i64 = 1 << 16;
/// Field flag: combo box (bit 18, choice fields).
pub const FF_COMBO: i64 = 1 << 17;
/// Field flag: editable combo box (bit 19, choice fields).
pub const FF_EDIT: i64 = 1 << 18;
/// Field flag: multi-select choice field (bit 22, choice fields).
pub const FF_MULTI_SELECT: i64 = 1 << 21;
/// Annotation flag: the widget prints (ISO 32000-1 Table 165, bit 3).
pub const ANNOT_PRINT: i64 = 1 << 2;
/// Annotation flag: the widget is hidden (bit 2).
pub const ANNOT_HIDDEN: i64 = 1 << 1;

/// The resource name of the Helvetica font in appearance streams and the
/// AcroForm default resources.
pub const HELVETICA_RESOURCE: &[u8] = b"Helv";

fn validation(field: &str, message: impl Into<String>) -> Error {
    Error::Validation {
        field_name: Some(field.into()),
        predicate_name: None,
        message: message.into(),
    }
}

/// Whether `uri` is a safe action URI: a non-empty `http`, `https` or
/// `mailto` URI with no whitespace or control characters. Other schemes
/// (`javascript:`, `data:`, `file:`, `ftp:`, custom schemes) and bare
/// host names are refused.
pub fn is_safe_uri(uri: &str) -> bool {
    if uri.is_empty() || uri.chars().any(|ch| ch.is_control() || ch.is_whitespace()) {
        return false;
    }
    let Some((scheme, rest)) = uri.split_once(':') else {
        return false;
    };
    !rest.is_empty()
        && matches!(
            scheme.to_ascii_lowercase().as_str(),
            "http" | "https" | "mailto"
        )
}

/// A field action written to the widget's `/A` dictionary.
///
/// Only URI and GoTo actions are written; no JavaScript action exists in
/// this API (see the module documentation).
#[derive(Clone, Debug, PartialEq)]
pub enum FormAction {
    /// `/S /URI`: open a safe `http`, `https` or `mailto` URI.
    Uri(String),
    /// `/S /GoTo`: go to an explicit destination in this document.
    GoTo(Destination),
}

impl FormAction {
    /// The action dictionary as a COS value, validating the URI or the
    /// destination page against `document`.
    pub fn to_value(&self, document: &Document) -> Result<Value> {
        match self {
            FormAction::Uri(uri) => {
                if !is_safe_uri(uri) {
                    return Err(validation(
                        "URI",
                        format!("unsupported or unsafe action URI {uri:?}"),
                    ));
                }
                Ok(Value::Dictionary(vec![
                    (Value::name(b"Type"), Value::name(b"Action")),
                    (Value::name(b"S"), Value::name(b"URI")),
                    (Value::name(b"URI"), Value::string(uri.as_bytes())),
                ]))
            }
            FormAction::GoTo(destination) => {
                let array = destination.to_value(document).ok_or_else(|| {
                    validation(
                        "GoTo",
                        format!(
                            "GoTo destination page {} is out of range or not an indirect object",
                            destination.page
                        ),
                    )
                })?;
                Ok(Value::Dictionary(vec![
                    (Value::name(b"Type"), Value::name(b"Action")),
                    (Value::name(b"S"), Value::name(b"GoTo")),
                    (Value::name(b"D"), array),
                ]))
            }
        }
    }
}

/// Widget appearance and field-flag options shared by every field kind.
#[derive(Clone, Debug, PartialEq)]
pub struct FieldStyle {
    /// Font size in points for the appearance stream and `/DA`; `0.0`
    /// lets the appearance choose one from the box height and writes 0
    /// (auto) in `/DA`.
    pub font_size: f64,
    /// `/DA` default appearance string; `None` writes
    /// `/Helv <font_size> Tf 0 g`.
    pub default_appearance: Option<String>,
    /// Border colour (DeviceRGB, 0..=1); `None` draws no border.
    pub border_color: Option<[f64; 3]>,
    /// Background colour (DeviceRGB, 0..=1); `None` leaves it transparent.
    pub background: Option<[f64; 3]>,
    /// Border width in points; `0.0` draws no border.
    pub border_width: f64,
    /// Text colour (DeviceRGB, 0..=1) in the appearance stream.
    pub text_color: [f64; 3],
    /// Required field flag (`FF_REQUIRED`).
    pub required: bool,
    /// Read-only field flag (`FF_READ_ONLY`).
    pub read_only: bool,
    /// Hidden widget annotation flag (`ANNOT_HIDDEN`).
    pub hidden: bool,
}

impl Default for FieldStyle {
    fn default() -> Self {
        FieldStyle {
            font_size: 0.0,
            default_appearance: None,
            border_color: Some([0.45, 0.45, 0.45]),
            background: Some([1.0, 1.0, 1.0]),
            border_width: 1.0,
            text_color: [0.0, 0.0, 0.0],
            required: false,
            read_only: false,
            hidden: false,
        }
    }
}

/// Text field options (`/FT /Tx`).
#[derive(Clone, Debug, PartialEq)]
pub struct TextOptions {
    /// The current and default value (`/V` and `/DV`).
    pub value: String,
    /// Multiline flag (`FF_MULTILINE`); the appearance breaks at newlines.
    pub multiline: bool,
}

/// Check box options (`/FT /Btn`).
#[derive(Clone, Debug, PartialEq)]
pub struct CheckBoxOptions {
    /// Checked: `/V` and `/AS` are the on-state name; unchecked: `/Off`.
    pub checked: bool,
    /// The on-state name (default `Yes`), the key of the on appearance in
    /// `/AP /N` beside `/Off`.
    pub on_state: String,
}

/// Choice field options (`/FT /Ch`): combo box or list box.
#[derive(Clone, Debug, PartialEq)]
pub struct ChoiceOptions {
    /// The options (`/Opt`).
    pub options: Vec<String>,
    /// The selected value (`/V`); `None` leaves `/V` off.
    pub value: Option<String>,
    /// True for a combo box (`FF_COMBO`), false for a list box.
    pub combo: bool,
    /// Editable combo box (`FF_EDIT`); only for a combo box.
    pub editable: bool,
    /// Multi-select flag (`FF_MULTI_SELECT`).
    pub multi_select: bool,
}

/// Push-button options (`/FT /Btn` with `FF_PUSH_BUTTON`).
#[derive(Clone, Debug, PartialEq)]
pub struct PushButtonOptions {
    /// The caption shown on the button (`/MK /CA` and the appearance).
    pub label: String,
}

/// The kind of a form field and its options.
#[derive(Clone, Debug, PartialEq)]
pub enum FormFieldKind {
    Text(TextOptions),
    CheckBox(CheckBoxOptions),
    Choice(ChoiceOptions),
    PushButton(PushButtonOptions),
}

/// One form field with its widget annotation rectangle.
#[derive(Clone, Debug, PartialEq)]
pub struct FormField {
    /// The field's fully qualified name (`/T`).
    pub name: String,
    /// `/Rect` `[llx lly urx ury]` in page user space.
    pub rect: [f64; 4],
    /// The field kind and options.
    pub kind: FormFieldKind,
    /// Common appearance and flag options.
    pub style: FieldStyle,
    /// Activation action written to the widget's `/A`.
    pub action: Option<FormAction>,
}

impl FormField {
    fn base(name: impl Into<String>, rect: [f64; 4], kind: FormFieldKind) -> Self {
        FormField {
            name: name.into(),
            rect,
            kind,
            style: FieldStyle::default(),
            action: None,
        }
    }

    /// A text field (`/FT /Tx`) at `rect` with value `value`.
    pub fn text(name: impl Into<String>, rect: [f64; 4], value: impl Into<String>) -> Self {
        Self::base(
            name,
            rect,
            FormFieldKind::Text(TextOptions {
                value: value.into(),
                multiline: false,
            }),
        )
    }

    /// A multiline text field (`/FT /Tx` with `FF_MULTILINE`).
    pub fn multiline_text(
        name: impl Into<String>,
        rect: [f64; 4],
        value: impl Into<String>,
    ) -> Self {
        Self::base(
            name,
            rect,
            FormFieldKind::Text(TextOptions {
                value: value.into(),
                multiline: true,
            }),
        )
    }

    /// A check box (`/FT /Btn`) with the default on-state name `Yes`.
    pub fn checkbox(name: impl Into<String>, rect: [f64; 4], checked: bool) -> Self {
        Self::checkbox_with_state(name, rect, checked, "Yes")
    }

    /// A check box (`/FT /Btn`) with the on-state name `on_state`.
    pub fn checkbox_with_state(
        name: impl Into<String>,
        rect: [f64; 4],
        checked: bool,
        on_state: impl Into<String>,
    ) -> Self {
        Self::base(
            name,
            rect,
            FormFieldKind::CheckBox(CheckBoxOptions {
                checked,
                on_state: on_state.into(),
            }),
        )
    }

    /// A combo box (`/FT /Ch` with `FF_COMBO`) with `options` and
    /// `value` selected.
    pub fn combo(
        name: impl Into<String>,
        rect: [f64; 4],
        options: Vec<String>,
        value: impl Into<String>,
    ) -> Self {
        Self::base(
            name,
            rect,
            FormFieldKind::Choice(ChoiceOptions {
                options,
                value: Some(value.into()),
                combo: true,
                editable: false,
                multi_select: false,
            }),
        )
    }

    /// A list box (`/FT /Ch`, no combo flag) with `options` and an
    /// optional selected `value`.
    pub fn list_box(
        name: impl Into<String>,
        rect: [f64; 4],
        options: Vec<String>,
        value: Option<String>,
    ) -> Self {
        Self::base(
            name,
            rect,
            FormFieldKind::Choice(ChoiceOptions {
                options,
                value,
                combo: false,
                editable: false,
                multi_select: false,
            }),
        )
    }

    /// A push button (`/FT /Btn` with `FF_PUSH_BUTTON`) captioned `label`.
    pub fn push_button(name: impl Into<String>, rect: [f64; 4], label: impl Into<String>) -> Self {
        Self::base(
            name,
            rect,
            FormFieldKind::PushButton(PushButtonOptions {
                label: label.into(),
            }),
        )
    }

    /// Replace the field's style.
    pub fn with_style(mut self, style: FieldStyle) -> Self {
        self.style = style;
        self
    }

    /// Set the activation action (`/A`).
    pub fn with_action(mut self, action: FormAction) -> Self {
        self.action = Some(action);
        self
    }

    /// Set the font size (points; 0 = auto).
    pub fn with_font_size(mut self, size: f64) -> Self {
        self.style.font_size = size;
        self
    }

    /// Set the `/DA` default appearance string.
    pub fn with_default_appearance(mut self, da: impl Into<String>) -> Self {
        self.style.default_appearance = Some(da.into());
        self
    }

    /// Set the border width (points; 0 = no border).
    pub fn with_border_width(mut self, width: f64) -> Self {
        self.style.border_width = width;
        self
    }

    /// Mark the field required.
    pub fn with_required(mut self) -> Self {
        self.style.required = true;
        self
    }

    /// Mark the field read-only.
    pub fn with_read_only(mut self) -> Self {
        self.style.read_only = true;
        self
    }

    /// Start the widget hidden.
    pub fn with_hidden(mut self) -> Self {
        self.style.hidden = true;
        self
    }
}

/// Normalise a widget rectangle to `[llx lly urx ury]` order and reject
/// non-finite or empty rectangles.
fn normalise_rect(rect: [f64; 4], name: &str) -> Result<[f64; 4]> {
    if rect.iter().any(|value| !value.is_finite()) {
        return Err(validation(
            "Rect",
            format!("the rectangle of field {name:?} is not finite"),
        ));
    }
    let [x0, y0, x1, y1] = rect;
    let normalised = [x0.min(x1), y0.min(y1), x0.max(x1), y0.max(y1)];
    if normalised[2] - normalised[0] <= 0.0 || normalised[3] - normalised[1] <= 0.0 {
        return Err(validation(
            "Rect",
            format!("the rectangle of field {name:?} has no area"),
        ));
    }
    Ok(normalised)
}

fn clamp_rgb(c: [f64; 3]) -> [f64; 3] {
    c.map(|value| {
        if value.is_finite() {
            value.clamp(0.0, 1.0)
        } else {
            0.0
        }
    })
}

fn rgb(c: [f64; 3]) -> String {
    let [r, g, b] = clamp_rgb(c);
    format!(
        "{} {} {}",
        super::number(r),
        super::number(g),
        super::number(b)
    )
}

fn real_array(values: &[f64]) -> Value {
    Value::Array(values.iter().map(|value| Value::Real(*value)).collect())
}

fn color_array(c: [f64; 3]) -> Value {
    real_array(&clamp_rgb(c))
}

fn field_font_size(style: &FieldStyle, height: f64) -> f64 {
    if style.font_size.is_finite() && style.font_size > 0.0 {
        style.font_size
    } else {
        (height * 0.6).clamp(4.0, 12.0)
    }
}

fn text_op(font: &str, size: f64, x: f64, y: f64, color: [f64; 3], content: &str) -> String {
    format!(
        "BT\n/{} {} Tf\n{} rg\n1 0 0 1 {} {} Tm\n{} Tj\nET\n",
        font,
        super::number(size),
        rgb(color),
        super::number(x),
        super::number(y),
        text::literal_string(content)
    )
}

/// Background fill and border stroke of a widget.
fn box_paint(style: &FieldStyle, width: f64, height: f64) -> String {
    let mut out = String::new();
    if let Some(background) = style.background {
        out.push_str(&format!(
            "{} rg\n0 0 {} {} re f\n",
            rgb(background),
            super::number(width),
            super::number(height)
        ));
    }
    if style.border_width > 0.0 && style.border_width.is_finite() {
        if let Some(border) = style.border_color {
            let bw = style.border_width;
            let inset = bw / 2.0;
            out.push_str(&format!(
                "{} RG\n{} w\n{} {} {} {} re S\n",
                rgb(border),
                super::number(bw),
                super::number(inset),
                super::number(inset),
                super::number((width - bw).max(0.0)),
                super::number((height - bw).max(0.0))
            ));
        }
    }
    out
}

fn text_appearance(
    style: &FieldStyle,
    width: f64,
    height: f64,
    value: &str,
    multiline: bool,
) -> String {
    let mut out = box_paint(style, width, height);
    if value.is_empty() {
        return out;
    }
    let size = field_font_size(style, height);
    let padding = 2.0;
    out.push_str(&format!(
        "q\n0 0 {} {} re W n\n",
        super::number(width),
        super::number(height)
    ));
    if multiline {
        let leading = size * 1.2;
        let mut baseline = height - padding - size * 0.8;
        for line in value.split('\n') {
            if baseline < 0.0 {
                break;
            }
            out.push_str(&text_op(
                "/Helv",
                size,
                padding,
                baseline,
                style.text_color,
                line,
            ));
            baseline -= leading;
        }
    } else {
        let baseline = (height - size * 0.7) / 2.0;
        out.push_str(&text_op(
            "/Helv",
            size,
            padding,
            baseline,
            style.text_color,
            value,
        ));
    }
    out.push_str("Q\n");
    out
}

fn checkbox_appearance(style: &FieldStyle, width: f64, height: f64, checked: bool) -> String {
    let mut out = box_paint(style, width, height);
    if checked {
        let line = (width.min(height) * 0.12).max(0.8);
        out.push_str(&format!(
            "{} RG\n{} w\n1 J\n1 j\n{} {} m\n{} {} l\n{} {} l\nS\n",
            rgb(style.text_color),
            super::number(line),
            super::number(width * 0.22),
            super::number(height * 0.52),
            super::number(width * 0.42),
            super::number(height * 0.28),
            super::number(width * 0.78),
            super::number(height * 0.76),
        ));
    }
    out
}

fn choice_appearance(
    style: &FieldStyle,
    width: f64,
    height: f64,
    options: &[String],
    value: Option<&str>,
    combo: bool,
) -> String {
    let mut out = box_paint(style, width, height);
    let size = field_font_size(style, height);
    let padding = 2.0;
    out.push_str(&format!(
        "q\n0 0 {} {} re W n\n",
        super::number(width),
        super::number(height)
    ));
    if combo {
        if let Some(value) = value {
            let baseline = (height - size * 0.7) / 2.0;
            out.push_str(&text_op(
                "/Helv",
                size,
                padding,
                baseline,
                style.text_color,
                value,
            ));
        }
    } else {
        let leading = size * 1.2;
        let mut baseline = height - padding - size * 0.8;
        for option in options {
            if baseline < 0.0 {
                break;
            }
            if value == Some(option.as_str()) {
                out.push_str(&format!(
                    "0.75 0.85 1 rg\n0 {} {} {} re f\n",
                    super::number((baseline - size * 0.25).max(0.0)),
                    super::number(width),
                    super::number(leading)
                ));
            }
            out.push_str(&text_op(
                "/Helv",
                size,
                padding,
                baseline,
                style.text_color,
                option,
            ));
            baseline -= leading;
        }
    }
    out.push_str("Q\n");
    out
}

fn push_button_appearance(style: &FieldStyle, width: f64, height: f64, label: &str) -> String {
    let mut out = box_paint(style, width, height);
    let size = field_font_size(style, height);
    let label_width = text::text_width(label, size);
    let x = ((width - label_width) / 2.0).max(2.0);
    let baseline = (height - size * 0.7) / 2.0;
    out.push_str(&text_op(
        "/Helv",
        size,
        x,
        baseline,
        style.text_color,
        label,
    ));
    out
}

fn form_xobject(content: &str, width: f64, height: f64, font_ref: &Value) -> Value {
    Value::Stream {
        dict: vec![
            (Value::name(b"Type"), Value::name(b"XObject")),
            (Value::name(b"Subtype"), Value::name(b"Form")),
            (
                Value::name(b"BBox"),
                Value::Array(vec![
                    Value::Integer(0),
                    Value::Integer(0),
                    Value::Real(width),
                    Value::Real(height),
                ]),
            ),
            (
                Value::name(b"Resources"),
                Value::Dictionary(vec![(
                    Value::name(b"Font"),
                    Value::Dictionary(vec![(Value::name(HELVETICA_RESOURCE), font_ref.clone())]),
                )]),
            ),
        ],
        bytes: content.as_bytes().to_vec(),
    }
}

fn insert_value(document: &mut Document, value: Value) -> i64 {
    let oid = next_oid(document);
    document.insert(Object::indirect(value, oid, 0));
    oid
}

fn reference(oid: i64) -> Value {
    Value::Reference { oid, gen: 0 }
}

fn default_appearance(style: &FieldStyle) -> String {
    if let Some(da) = &style.default_appearance {
        return da.clone();
    }
    let size = if style.font_size.is_finite() && style.font_size > 0.0 {
        style.font_size
    } else {
        0.0
    };
    format!("/Helv {} Tf 0 g", super::number(size))
}

fn mk_dictionary(style: &FieldStyle, caption: Option<&str>) -> Option<Value> {
    let mut entries = Vec::new();
    if let Some(caption) = caption {
        entries.push((Value::name(b"CA"), text_string(caption)));
    }
    if style.border_width > 0.0 && style.border_width.is_finite() {
        if let Some(border) = style.border_color {
            entries.push((Value::name(b"BC"), color_array(border)));
        }
    }
    if let Some(background) = style.background {
        entries.push((Value::name(b"BG"), color_array(background)));
    }
    if entries.is_empty() {
        None
    } else {
        Some(Value::Dictionary(entries))
    }
}

fn append_annotation(document: &mut Document, page_oid: i64, annotation: Value) -> Result<()> {
    let existing = match document.objects.get(&page_oid).map(|object| &object.value) {
        Some(Value::Dictionary(entries)) => entries
            .iter()
            .find(|(key, _)| matches!(key, Value::Name(name) if name == b"Annots"))
            .map(|(_, value)| value.clone()),
        _ => {
            return Err(validation(
                "Page",
                format!("page object {page_oid} is not a dictionary"),
            ))
        }
    };
    match existing {
        None => {
            let object = document
                .objects
                .get_mut(&page_oid)
                .ok_or_else(|| validation("Page", format!("page object {page_oid} disappeared")))?;
            let Value::Dictionary(entries) = &mut object.value else {
                return Err(validation("Page", "page object is not a dictionary"));
            };
            entries.push((Value::name(b"Annots"), Value::Array(vec![annotation])));
            Ok(())
        }
        Some(Value::Array(mut annotations)) => {
            annotations.push(annotation);
            let object = document
                .objects
                .get_mut(&page_oid)
                .ok_or_else(|| validation("Page", format!("page object {page_oid} disappeared")))?;
            let Value::Dictionary(entries) = &mut object.value else {
                return Err(validation("Page", "page object is not a dictionary"));
            };
            put(entries, b"Annots", Value::Array(annotations));
            Ok(())
        }
        Some(Value::Reference { oid, gen }) => {
            let mut object = document
                .objects
                .remove(&oid)
                .ok_or_else(|| validation("Annots", format!("/Annots object {oid} is missing")))?;
            let result = match &mut object.value {
                Value::Array(annotations) => {
                    annotations.push(annotation);
                    Ok(())
                }
                _ => Err(validation(
                    "Annots",
                    format!("/Annots object {oid} is not an array"),
                )),
            };
            let _ = gen;
            document.insert(object);
            result
        }
        Some(_) => Err(validation(
            "Annots",
            "the page's /Annots is neither an array nor a reference",
        )),
    }
}

fn ensure_font_in_entries(
    document: &mut Document,
    entries: &mut Vec<(Value, Value)>,
    font_ref: &Value,
) -> Result<()> {
    let fonts = entries
        .iter()
        .find(|(key, _)| matches!(key, Value::Name(name) if name == b"Font"))
        .map(|(_, value)| value.clone());
    match fonts {
        None => {
            put(
                entries,
                b"Font",
                Value::Dictionary(vec![(Value::name(HELVETICA_RESOURCE), font_ref.clone())]),
            );
            Ok(())
        }
        Some(Value::Dictionary(mut font_entries)) => {
            if !font_entries
                .iter()
                .any(|(key, _)| matches!(key, Value::Name(name) if name == HELVETICA_RESOURCE))
            {
                put(&mut font_entries, HELVETICA_RESOURCE, font_ref.clone());
            }
            put(entries, b"Font", Value::Dictionary(font_entries));
            Ok(())
        }
        Some(Value::Reference { oid, .. }) => {
            let mut object = document.objects.remove(&oid).ok_or_else(|| {
                validation(
                    "DR",
                    format!("the AcroForm /DR /Font object {oid} is missing"),
                )
            })?;
            let result = match &mut object.value {
                Value::Dictionary(font_entries) => {
                    if !font_entries.iter().any(
                        |(key, _)| matches!(key, Value::Name(name) if name == HELVETICA_RESOURCE),
                    ) {
                        put(font_entries, HELVETICA_RESOURCE, font_ref.clone());
                    }
                    Ok(())
                }
                _ => Err(validation(
                    "DR",
                    format!("the AcroForm /DR /Font object {oid} is not a dictionary"),
                )),
            };
            document.insert(object);
            result
        }
        Some(_) => Err(validation(
            "DR",
            "the AcroForm /DR /Font is neither a dictionary nor a reference",
        )),
    }
}

fn ensure_dr(document: &mut Document, existing: Option<Value>, font_ref: &Value) -> Result<Value> {
    match existing {
        None => Ok(Value::Dictionary(vec![(
            Value::name(b"Font"),
            Value::Dictionary(vec![(Value::name(HELVETICA_RESOURCE), font_ref.clone())]),
        )])),
        Some(Value::Dictionary(mut entries)) => {
            ensure_font_in_entries(document, &mut entries, font_ref)?;
            Ok(Value::Dictionary(entries))
        }
        Some(Value::Reference { oid, gen }) => {
            let mut object = document.objects.remove(&oid).ok_or_else(|| {
                validation("DR", format!("the AcroForm /DR object {oid} is missing"))
            })?;
            let result = match &mut object.value {
                Value::Dictionary(entries) => ensure_font_in_entries(document, entries, font_ref),
                _ => Err(validation(
                    "DR",
                    format!("the AcroForm /DR object {oid} is not a dictionary"),
                )),
            };
            document.insert(object);
            result?;
            Ok(Value::Reference { oid, gen })
        }
        Some(_) => Err(validation(
            "DR",
            "the AcroForm /DR is neither a dictionary nor a reference",
        )),
    }
}

fn append_fields(
    document: &mut Document,
    existing: Option<Value>,
    field_refs: &[Value],
) -> Result<Value> {
    match existing {
        None => Ok(Value::Array(field_refs.to_vec())),
        Some(Value::Array(mut fields)) => {
            fields.extend(field_refs.iter().cloned());
            Ok(Value::Array(fields))
        }
        Some(Value::Reference { oid, gen }) => {
            let mut object = document.objects.remove(&oid).ok_or_else(|| {
                validation(
                    "Fields",
                    format!("the AcroForm /Fields object {oid} is missing"),
                )
            })?;
            let result = match &mut object.value {
                Value::Array(fields) => {
                    fields.extend(field_refs.iter().cloned());
                    Ok(())
                }
                _ => Err(validation(
                    "Fields",
                    format!("the AcroForm /Fields object {oid} is not an array"),
                )),
            };
            document.insert(object);
            result?;
            Ok(Value::Reference { oid, gen })
        }
        Some(_) => Err(validation(
            "Fields",
            "the AcroForm /Fields is neither an array nor a reference",
        )),
    }
}

fn update_acroform_entries(
    document: &mut Document,
    entries: &mut Vec<(Value, Value)>,
    field_refs: &[Value],
    font_ref: &Value,
) -> Result<()> {
    let fields = entries
        .iter()
        .find(|(key, _)| matches!(key, Value::Name(name) if name == b"Fields"))
        .map(|(_, value)| value.clone());
    let fields = append_fields(document, fields, field_refs)?;
    put(entries, b"Fields", fields);

    let dr = entries
        .iter()
        .find(|(key, _)| matches!(key, Value::Name(name) if name == b"DR"))
        .map(|(_, value)| value.clone());
    let dr = ensure_dr(document, dr, font_ref)?;
    put(entries, b"DR", dr);

    if !entries
        .iter()
        .any(|(key, _)| matches!(key, Value::Name(name) if name == b"DA"))
    {
        put(entries, b"DA", Value::string(b"/Helv 0 Tf 0 g".to_vec()));
    }
    if !entries
        .iter()
        .any(|(key, _)| matches!(key, Value::Name(name) if name == b"NeedAppearances"))
    {
        // Appearance streams are written for every field, so viewers do
        // not need to regenerate them.
        put(entries, b"NeedAppearances", Value::Boolean(false));
    }
    Ok(())
}

fn update_acroform(document: &mut Document, field_refs: &[Value], font_ref: &Value) -> Result<()> {
    let catalog_oid = catalog_oid(document)?;
    let current = match document
        .objects
        .get(&catalog_oid)
        .map(|object| &object.value)
    {
        Some(Value::Dictionary(entries)) => entries
            .iter()
            .find(|(key, _)| matches!(key, Value::Name(name) if name == b"AcroForm"))
            .map(|(_, value)| value.clone()),
        _ => {
            return Err(validation(
                "Catalog",
                format!("catalog object {catalog_oid} is not a dictionary"),
            ))
        }
    };
    match current {
        None => {
            let mut entries = Vec::new();
            update_acroform_entries(document, &mut entries, field_refs, font_ref)?;
            let oid = insert_value(document, Value::Dictionary(entries));
            let catalog = catalog_entries_mut(document)?;
            put(catalog, b"AcroForm", reference(oid));
        }
        Some(Value::Dictionary(mut entries)) => {
            update_acroform_entries(document, &mut entries, field_refs, font_ref)?;
            let catalog = catalog_entries_mut(document)?;
            put(catalog, b"AcroForm", Value::Dictionary(entries));
        }
        Some(Value::Reference { oid, gen }) => {
            let mut object = document.objects.remove(&oid).ok_or_else(|| {
                validation("AcroForm", format!("the AcroForm object {oid} is missing"))
            })?;
            let result = match &mut object.value {
                Value::Dictionary(entries) => {
                    update_acroform_entries(document, entries, field_refs, font_ref)
                }
                _ => Err(validation(
                    "AcroForm",
                    format!("the AcroForm object {oid} is not a dictionary"),
                )),
            };
            document.insert(object);
            result?;
            let _ = gen;
        }
        Some(_) => {
            return Err(validation(
                "AcroForm",
                "the catalog /AcroForm is neither a dictionary nor a reference",
            ))
        }
    }
    Ok(())
}

/// Add `fields` to the page at `page_index` (zero-based) as widget
/// annotations: each field gets an `/AP /N` appearance stream, the page
/// `/Annots` lists the widgets and the catalog `/AcroForm` lists the
/// fields with `/DR` (the Helvetica font), `/DA` and `/NeedAppearances
/// false`. Returns the field object numbers in input order.
///
/// All fields are validated (names, rectangles, checkbox state names,
/// actions) before the document is changed; an error leaves `document`
/// untouched.
pub fn add_form_fields(
    document: &mut Document,
    page_index: usize,
    fields: &[FormField],
) -> Result<Vec<i64>> {
    let page_oid = page_oid(document, page_index)?;
    if fields.is_empty() {
        return Ok(Vec::new());
    }
    // Validate fields and resolve actions before mutating the document.
    let mut names = std::collections::HashSet::new();
    let mut rects = Vec::with_capacity(fields.len());
    let mut actions: Vec<Option<Value>> = Vec::with_capacity(fields.len());
    for field in fields {
        if field.name.trim().is_empty() {
            return Err(validation("T", "a form field needs a non-empty name"));
        }
        if !names.insert(field.name.clone()) {
            return Err(validation(
                "T",
                format!(
                    "the form field name {:?} is used more than once",
                    field.name
                ),
            ));
        }
        rects.push(normalise_rect(field.rect, &field.name)?);
        if !field.style.border_width.is_finite() || field.style.border_width < 0.0 {
            return Err(validation(
                "BS",
                format!(
                    "field {:?} has a negative or non-finite border width",
                    field.name
                ),
            ));
        }
        if !field.style.font_size.is_finite() || field.style.font_size < 0.0 {
            return Err(validation(
                "DA",
                format!(
                    "field {:?} has a negative or non-finite font size",
                    field.name
                ),
            ));
        }
        if !field.style.text_color.iter().all(|value| value.is_finite()) {
            return Err(validation(
                "DA",
                format!("field {:?} has a non-finite text colour", field.name),
            ));
        }
        if let FormFieldKind::CheckBox(options) = &field.kind {
            if options.on_state.is_empty() || options.on_state == "Off" {
                return Err(validation(
                    "AP",
                    format!(
                        "check box {:?} needs an on-state name other than \"Off\"",
                        field.name
                    ),
                ));
            }
        }
        actions.push(
            field
                .action
                .as_ref()
                .map(|action| action.to_value(document))
                .transpose()?,
        );
    }

    let font_oid = insert_value(
        document,
        Value::Dictionary(vec![
            (Value::name(b"Type"), Value::name(b"Font")),
            (Value::name(b"Subtype"), Value::name(b"Type1")),
            (Value::name(b"BaseFont"), Value::name(b"Helvetica")),
            (Value::name(b"Encoding"), Value::name(b"WinAnsiEncoding")),
        ]),
    );
    let font_ref = reference(font_oid);
    let page_ref = Value::Reference {
        oid: page_oid,
        gen: document.object(page_oid, 0).map_or(0, |object| object.gen),
    };

    let mut field_oids = Vec::with_capacity(fields.len());
    let mut field_refs = Vec::with_capacity(fields.len());
    for (field, rect) in fields.iter().zip(&rects) {
        let [x0, y0, x1, y1] = *rect;
        let (width, height) = (x1 - x0, y1 - y0);
        let mut flags = 0i64;
        if field.style.read_only {
            flags |= FF_READ_ONLY;
        }
        if field.style.required {
            flags |= FF_REQUIRED;
        }
        let annotation_flags = ANNOT_PRINT | if field.style.hidden { ANNOT_HIDDEN } else { 0 };

        let mut entries: Vec<(Value, Value)> = vec![
            (Value::name(b"Type"), Value::name(b"Annot")),
            (Value::name(b"Subtype"), Value::name(b"Widget")),
            (Value::name(b"Rect"), real_array(rect)),
            (Value::name(b"P"), page_ref.clone()),
            (Value::name(b"F"), Value::Integer(annotation_flags)),
            (Value::name(b"T"), text_string(&field.name)),
        ];
        let mut appearance_entries: Vec<(Value, Value)> = Vec::new();
        let mut caption: Option<&str> = None;
        match &field.kind {
            FormFieldKind::Text(options) => {
                if options.multiline {
                    flags |= FF_MULTILINE;
                }
                entries.push((Value::name(b"FT"), Value::name(b"Tx")));
                entries.push((Value::name(b"Ff"), Value::Integer(flags)));
                entries.push((Value::name(b"V"), text_string(&options.value)));
                entries.push((Value::name(b"DV"), text_string(&options.value)));
                let content = text_appearance(
                    &field.style,
                    width,
                    height,
                    &options.value,
                    options.multiline,
                );
                let stream_oid =
                    insert_value(document, form_xobject(&content, width, height, &font_ref));
                appearance_entries.push((Value::name(b"N"), reference(stream_oid)));
            }
            FormFieldKind::CheckBox(options) => {
                entries.push((Value::name(b"FT"), Value::name(b"Btn")));
                entries.push((Value::name(b"Ff"), Value::Integer(flags)));
                let state = if options.checked {
                    Value::name(options.on_state.as_bytes())
                } else {
                    Value::name(b"Off")
                };
                entries.push((Value::name(b"V"), state.clone()));
                entries.push((Value::name(b"AS"), state));
                let on_content = checkbox_appearance(&field.style, width, height, true);
                let off_content = checkbox_appearance(&field.style, width, height, false);
                let on_oid = insert_value(
                    document,
                    form_xobject(&on_content, width, height, &font_ref),
                );
                let off_oid = insert_value(
                    document,
                    form_xobject(&off_content, width, height, &font_ref),
                );
                appearance_entries.push((
                    Value::name(b"N"),
                    Value::Dictionary(vec![
                        (Value::name(options.on_state.as_bytes()), reference(on_oid)),
                        (Value::name(b"Off"), reference(off_oid)),
                    ]),
                ));
            }
            FormFieldKind::Choice(options) => {
                if options.combo {
                    flags |= FF_COMBO;
                    if options.editable {
                        flags |= FF_EDIT;
                    }
                }
                if options.multi_select {
                    flags |= FF_MULTI_SELECT;
                }
                entries.push((Value::name(b"FT"), Value::name(b"Ch")));
                entries.push((Value::name(b"Ff"), Value::Integer(flags)));
                entries.push((
                    Value::name(b"Opt"),
                    Value::Array(
                        options
                            .options
                            .iter()
                            .map(|option| text_string(option))
                            .collect(),
                    ),
                ));
                if let Some(value) = &options.value {
                    entries.push((Value::name(b"V"), text_string(value)));
                }
                let content = choice_appearance(
                    &field.style,
                    width,
                    height,
                    &options.options,
                    options.value.as_deref(),
                    options.combo,
                );
                let stream_oid =
                    insert_value(document, form_xobject(&content, width, height, &font_ref));
                appearance_entries.push((Value::name(b"N"), reference(stream_oid)));
            }
            FormFieldKind::PushButton(options) => {
                flags |= FF_PUSH_BUTTON;
                entries.push((Value::name(b"FT"), Value::name(b"Btn")));
                entries.push((Value::name(b"Ff"), Value::Integer(flags)));
                caption = Some(options.label.as_str());
                let content = push_button_appearance(&field.style, width, height, &options.label);
                let stream_oid =
                    insert_value(document, form_xobject(&content, width, height, &font_ref));
                appearance_entries.push((Value::name(b"N"), reference(stream_oid)));
            }
        }
        entries.push((
            Value::name(b"DA"),
            Value::string(default_appearance(&field.style).into_bytes()),
        ));
        entries.push((
            Value::name(b"BS"),
            Value::Dictionary(vec![(
                Value::name(b"W"),
                Value::Real(if field.style.border_width.is_finite() {
                    field.style.border_width
                } else {
                    0.0
                }),
            )]),
        ));
        if let Some(mk) = mk_dictionary(&field.style, caption) {
            entries.push((Value::name(b"MK"), mk));
        }
        entries.push((Value::name(b"AP"), Value::Dictionary(appearance_entries)));
        if let Some(action) = &actions[field_oids.len()] {
            entries.push((Value::name(b"A"), action.clone()));
        }
        let oid = insert_value(document, Value::Dictionary(entries));
        append_annotation(document, page_oid, reference(oid))?;
        field_refs.push(reference(oid));
        field_oids.push(oid);
    }

    update_acroform(document, &field_refs, &font_ref)?;
    Ok(field_oids)
}

/// Add one field to the page at `page_index`; see [`add_form_fields`].
pub fn add_form_field(
    document: &mut Document,
    page_index: usize,
    field: &FormField,
) -> Result<i64> {
    let oids = add_form_fields(document, page_index, std::slice::from_ref(field))?;
    Ok(oids[0])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::navigation::Fit;

    fn page_document() -> Document {
        let mut document = Document::default();
        document.insert(Object::indirect(
            Value::Dictionary(vec![
                (Value::name(b"Type"), Value::name(b"Catalog")),
                (Value::name(b"Pages"), Value::Reference { oid: 2, gen: 0 }),
            ]),
            1,
            0,
        ));
        document.insert(Object::indirect(
            Value::Dictionary(vec![
                (Value::name(b"Type"), Value::name(b"Pages")),
                (
                    Value::name(b"Kids"),
                    Value::Array(vec![Value::Reference { oid: 3, gen: 0 }]),
                ),
                (Value::name(b"Count"), Value::Integer(1)),
            ]),
            2,
            0,
        ));
        document.insert(Object::indirect(
            Value::Dictionary(vec![
                (Value::name(b"Type"), Value::name(b"Page")),
                (Value::name(b"Parent"), Value::Reference { oid: 2, gen: 0 }),
                (
                    Value::name(b"MediaBox"),
                    Value::Array(vec![
                        Value::Integer(0),
                        Value::Integer(0),
                        Value::Integer(600),
                        Value::Integer(800),
                    ]),
                ),
            ]),
            3,
            0,
        ));
        document.trailer = Some(Value::Dictionary(vec![(
            Value::name(b"Root"),
            Value::Reference { oid: 1, gen: 0 },
        )]));
        document
    }

    fn roundtrip(document: &Document) -> Document {
        let bytes = crate::writer::write(document).unwrap();
        crate::parse(&bytes).unwrap()
    }

    fn resolve<'a>(document: &'a Document, value: &'a Value) -> &'a Value {
        match value {
            Value::Reference { oid, gen } => &document.object(*oid, *gen).unwrap().value,
            other => other,
        }
    }

    #[test]
    fn safe_uris_are_web_and_mail_schemes_only() {
        for ok in [
            "https://example.com",
            "HTTP://example.com",
            "mailto:a@b.example",
        ] {
            assert!(is_safe_uri(ok), "{ok}");
        }
        for bad in [
            "javascript:alert(1)",
            "JavaScript:alert(1)",
            "data:text/html,x",
            "file:///etc/passwd",
            "ftp://example.com",
            "vbscript:x",
            "example.com",
            "",
            "https://example.com/a b",
        ] {
            assert!(!is_safe_uri(bad), "{bad}");
        }
    }

    #[test]
    fn a_text_field_is_written_with_an_appearance_stream() {
        let mut document = page_document();
        let field = FormField::text("name", [20.0, 700.0, 220.0, 720.0], "Alice")
            .with_font_size(12.0)
            .with_required();
        let oid = add_form_field(&mut document, 0, &field).unwrap();
        assert!(oid > 0);
        let parsed = roundtrip(&document);
        let page = parsed.page(0).unwrap();
        let annots = match page.dict().get(b"Annots") {
            Some(Value::Array(items)) => items.clone(),
            other => panic!("page Annots: {other:?}"),
        };
        assert_eq!(annots.len(), 1);
        let widget = parsed
            .object(
                match annots[0] {
                    Value::Reference { oid, .. } => oid,
                    _ => panic!("widget reference"),
                },
                0,
            )
            .unwrap()
            .value
            .clone();
        assert_eq!(widget.get(b"Type"), Some(&Value::name(b"Annot")));
        assert_eq!(widget.get(b"Subtype"), Some(&Value::name(b"Widget")));
        assert_eq!(widget.get(b"FT"), Some(&Value::name(b"Tx")));
        assert_eq!(
            widget.get(b"T").unwrap().as_bytes(),
            Some(b"name".as_slice())
        );
        assert_eq!(
            widget.get(b"V").unwrap().as_bytes(),
            Some(b"Alice".as_slice())
        );
        assert_eq!(
            widget.get(b"DV").unwrap().as_bytes(),
            Some(b"Alice".as_slice())
        );
        assert_eq!(widget.get(b"Ff"), Some(&Value::Integer(FF_REQUIRED)));
        assert_eq!(widget.get(b"F"), Some(&Value::Integer(ANNOT_PRINT)));
        assert_eq!(
            widget.get(b"DA").unwrap().as_bytes(),
            Some(b"/Helv 12 Tf 0 g".as_slice())
        );
        let rect = match widget.get(b"Rect") {
            Some(Value::Array(items)) => items.clone(),
            _ => panic!("Rect"),
        };
        assert_eq!(rect.len(), 4);
        // The widget points back at the page.
        assert!(matches!(
            widget.get(b"P"),
            Some(Value::Reference { oid: 3, .. })
        ));
        // The appearance stream is a Form XObject with the Helvetica font
        // and the value drawn as a Tj.
        let ap = widget.get(b"AP").unwrap().get(b"N").unwrap();
        let Value::Reference { oid, .. } = ap else {
            panic!("AP /N stream reference")
        };
        let stream = &parsed.object(*oid, 0).unwrap().value;
        assert_eq!(stream.get(b"Type"), Some(&Value::name(b"XObject")));
        assert_eq!(stream.get(b"Subtype"), Some(&Value::name(b"Form")));
        assert!(matches!(stream.get(b"BBox"), Some(Value::Array(_))));
        let content = match stream {
            Value::Stream { bytes, .. } => String::from_utf8(bytes.clone()).unwrap(),
            _ => panic!("stream"),
        };
        assert!(content.contains("/Helv 12 Tf"), "{content}");
        assert!(content.contains("(Alice) Tj"), "{content}");

        // The catalog AcroForm has the field, default resources and DA.
        let catalog = parsed.catalog().unwrap();
        let acro = resolve(&parsed, catalog.get(b"AcroForm").unwrap());
        let fields = match acro.get(b"Fields") {
            Some(Value::Array(items)) => items.clone(),
            _ => panic!("Fields"),
        };
        assert_eq!(fields.len(), 1);
        assert!(acro
            .get(b"DR")
            .unwrap()
            .get(b"Font")
            .unwrap()
            .get(b"Helv")
            .is_some());
        assert_eq!(
            acro.get(b"DA").unwrap().as_bytes(),
            Some(b"/Helv 0 Tf 0 g".as_slice())
        );
        assert_eq!(acro.get(b"NeedAppearances"), Some(&Value::Boolean(false)));
        // The DR font is Helvetica (WinAnsi).
        let dr_font = match acro
            .get(b"DR")
            .unwrap()
            .get(b"Font")
            .unwrap()
            .get(b"Helv")
            .unwrap()
        {
            Value::Reference { oid, .. } => &parsed.object(*oid, 0).unwrap().value,
            other => other,
        };
        assert_eq!(dr_font.get(b"BaseFont"), Some(&Value::name(b"Helvetica")));
        assert_eq!(
            dr_font.get(b"Encoding"),
            Some(&Value::name(b"WinAnsiEncoding"))
        );
    }

    #[test]
    fn multiline_and_read_only_text_fields_carry_their_flags() {
        let mut document = page_document();
        let field = FormField::multiline_text("notes", [20.0, 600.0, 220.0, 660.0], "one\ntwo")
            .with_read_only()
            .with_hidden()
            .with_font_size(10.0);
        add_form_field(&mut document, 0, &field).unwrap();
        let parsed = roundtrip(&document);
        let page = parsed.page(0).unwrap();
        let Value::Array(annots) = page.dict().get(b"Annots").unwrap() else {
            panic!()
        };
        let Value::Reference { oid, .. } = annots[0] else {
            panic!()
        };
        let widget = &parsed.object(oid, 0).unwrap().value;
        assert_eq!(
            widget.get(b"Ff"),
            Some(&Value::Integer(FF_MULTILINE | FF_READ_ONLY))
        );
        assert_eq!(
            widget.get(b"F"),
            Some(&Value::Integer(ANNOT_PRINT | ANNOT_HIDDEN))
        );
        let Value::Reference { oid: ap_oid, .. } = widget.get(b"AP").unwrap().get(b"N").unwrap()
        else {
            panic!()
        };
        let Value::Stream { bytes, .. } = &parsed.object(*ap_oid, 0).unwrap().value else {
            panic!()
        };
        let content = String::from_utf8(bytes.clone()).unwrap();
        assert!(content.contains("(one) Tj"), "{content}");
        assert!(content.contains("(two) Tj"), "{content}");
    }

    #[test]
    fn checkboxes_write_on_off_appearances_and_state_names() {
        let mut document = page_document();
        let on = FormField::checkbox("agree", [20.0, 540.0, 40.0, 560.0], true);
        let off = FormField::checkbox_with_state("news", [60.0, 540.0, 80.0, 560.0], false, "On");
        add_form_fields(&mut document, 0, &[on, off]).unwrap();
        let parsed = roundtrip(&document);
        let page = parsed.page(0).unwrap();
        let Value::Array(annots) = page.dict().get(b"Annots").unwrap() else {
            panic!()
        };
        assert_eq!(annots.len(), 2);
        let widget_of = |item: &Value| -> Value {
            let Value::Reference { oid, .. } = item else {
                panic!()
            };
            parsed.object(*oid, 0).unwrap().value.clone()
        };
        let first = widget_of(&annots[0]);
        assert_eq!(first.get(b"FT"), Some(&Value::name(b"Btn")));
        assert_eq!(first.get(b"V"), Some(&Value::name(b"Yes")));
        assert_eq!(first.get(b"AS"), Some(&Value::name(b"Yes")));
        let Some(Value::Dictionary(ap_n)) = first.get(b"AP").unwrap().get(b"N") else {
            panic!("checkbox AP /N is a state dictionary")
        };
        assert!(ap_n.iter().any(|(k, _)| *k == Value::name(b"Yes")));
        assert!(ap_n.iter().any(|(k, _)| *k == Value::name(b"Off")));
        let Value::Reference { oid: on_oid, .. } = ap_n
            .iter()
            .find(|(k, _)| *k == Value::name(b"Yes"))
            .unwrap()
            .1
        else {
            panic!()
        };
        let Value::Stream { bytes, .. } = &parsed.object(on_oid, 0).unwrap().value else {
            panic!()
        };
        let on_content = String::from_utf8(bytes.clone()).unwrap();
        assert!(on_content.contains("l\nS"), "check stroke: {on_content}");
        let Value::Reference { oid: off_oid, .. } = ap_n
            .iter()
            .find(|(k, _)| *k == Value::name(b"Off"))
            .unwrap()
            .1
        else {
            panic!()
        };
        let Value::Stream { bytes, .. } = &parsed.object(off_oid, 0).unwrap().value else {
            panic!()
        };
        let off_content = String::from_utf8(bytes.clone()).unwrap();
        assert!(!off_content.contains("l\nS"), "no check: {off_content}");
        let second = widget_of(&annots[1]);
        assert_eq!(second.get(b"V"), Some(&Value::name(b"Off")));
        assert_eq!(second.get(b"AS"), Some(&Value::name(b"Off")));
        let Some(Value::Dictionary(ap_n)) = second.get(b"AP").unwrap().get(b"N") else {
            panic!()
        };
        assert!(ap_n.iter().any(|(k, _)| *k == Value::name(b"On")));
    }

    #[test]
    fn choice_fields_write_options_flags_and_appearances() {
        let mut document = page_document();
        let combo = FormField::combo(
            "country",
            [20.0, 500.0, 200.0, 520.0],
            vec!["Australia".into(), "Japan".into()],
            "Japan",
        )
        .with_font_size(10.0);
        let list = FormField::list_box(
            "colors",
            [220.0, 460.0, 400.0, 520.0],
            vec!["Cyan".into(), "Magenta".into()],
            Some("Magenta".into()),
        );
        add_form_fields(&mut document, 0, &[combo, list]).unwrap();
        let parsed = roundtrip(&document);
        let page = parsed.page(0).unwrap();
        let Value::Array(annots) = page.dict().get(b"Annots").unwrap() else {
            panic!()
        };
        let widget = |item: &Value| -> Value {
            let Value::Reference { oid, .. } = item else {
                panic!()
            };
            parsed.object(*oid, 0).unwrap().value.clone()
        };
        let combo_widget = widget(&annots[0]);
        assert_eq!(combo_widget.get(b"FT"), Some(&Value::name(b"Ch")));
        assert_eq!(combo_widget.get(b"Ff"), Some(&Value::Integer(FF_COMBO)));
        assert_eq!(
            combo_widget.get(b"V").unwrap().as_bytes(),
            Some(b"Japan".as_slice())
        );
        let Some(Value::Array(options)) = combo_widget.get(b"Opt") else {
            panic!()
        };
        assert_eq!(options[0].as_bytes(), Some(b"Australia".as_slice()));
        assert_eq!(options[1].as_bytes(), Some(b"Japan".as_slice()));

        let list_widget = widget(&annots[1]);
        assert_eq!(list_widget.get(b"FT"), Some(&Value::name(b"Ch")));
        assert_eq!(list_widget.get(b"Ff"), Some(&Value::Integer(0)));
        assert_eq!(
            list_widget.get(b"V").unwrap().as_bytes(),
            Some(b"Magenta".as_slice())
        );
        let Value::Reference { oid, .. } = list_widget.get(b"AP").unwrap().get(b"N").unwrap()
        else {
            panic!()
        };
        let Value::Stream { bytes, .. } = &parsed.object(*oid, 0).unwrap().value else {
            panic!()
        };
        let content = String::from_utf8(bytes.clone()).unwrap();
        assert!(content.contains("(Cyan) Tj"), "{content}");
        assert!(content.contains("(Magenta) Tj"), "{content}");
        // The selected row is highlighted behind its label.
        assert!(content.contains("0.75 0.85 1 rg"), "{content}");
    }

    #[test]
    fn push_buttons_carry_uri_and_goto_actions() {
        let mut document = page_document();
        let uri = FormField::push_button("web", [20.0, 400.0, 120.0, 430.0], "Open site")
            .with_action(FormAction::Uri("https://example.com/docs".into()))
            .with_font_size(10.0);
        let goto = FormField::push_button("next", [140.0, 400.0, 240.0, 430.0], "Next")
            .with_action(FormAction::GoTo(Destination::new(0, Fit::Fit)));
        add_form_fields(&mut document, 0, &[uri, goto]).unwrap();
        let parsed = roundtrip(&document);
        let page = parsed.page(0).unwrap();
        let Value::Array(annots) = page.dict().get(b"Annots").unwrap() else {
            panic!()
        };
        let widget = |item: &Value| -> Value {
            let Value::Reference { oid, .. } = item else {
                panic!()
            };
            parsed.object(*oid, 0).unwrap().value.clone()
        };
        let first = widget(&annots[0]);
        assert_eq!(first.get(b"FT"), Some(&Value::name(b"Btn")));
        assert_eq!(first.get(b"Ff"), Some(&Value::Integer(FF_PUSH_BUTTON)));
        assert_eq!(
            first.get(b"MK").unwrap().get(b"CA").unwrap().as_bytes(),
            Some(b"Open site".as_slice())
        );
        let action = first.get(b"A").unwrap();
        assert_eq!(action.get(b"S"), Some(&Value::name(b"URI")));
        assert_eq!(
            action.get(b"URI").unwrap().as_bytes(),
            Some(b"https://example.com/docs".as_slice())
        );
        let Value::Reference { oid, .. } = first.get(b"AP").unwrap().get(b"N").unwrap() else {
            panic!()
        };
        let Value::Stream { bytes, .. } = &parsed.object(*oid, 0).unwrap().value else {
            panic!()
        };
        let content = String::from_utf8(bytes.clone()).unwrap();
        assert!(content.contains("(Open site) Tj"), "{content}");

        let second = widget(&annots[1]);
        let action = second.get(b"A").unwrap();
        assert_eq!(action.get(b"S"), Some(&Value::name(b"GoTo")));
        let Some(Value::Array(dest)) = action.get(b"D") else {
            panic!("GoTo destination array")
        };
        assert!(matches!(dest[0], Value::Reference { oid: 3, .. }));
        assert_eq!(dest[1], Value::name(b"Fit"));
    }

    #[test]
    fn unsafe_actions_and_bad_fields_leave_the_document_unchanged() {
        let mut document = page_document();
        let before = document.objects.len();
        let bad_uri = FormField::push_button("web", [20.0, 400.0, 120.0, 430.0], "Bad")
            .with_action(FormAction::Uri("javascript:alert(1)".into()));
        assert!(matches!(
            add_form_field(&mut document, 0, &bad_uri),
            Err(Error::Validation { .. })
        ));
        let bad_dest = FormField::push_button("next", [20.0, 400.0, 120.0, 430.0], "Bad")
            .with_action(FormAction::GoTo(Destination::page(5)));
        assert!(matches!(
            add_form_field(&mut document, 0, &bad_dest),
            Err(Error::Validation { .. })
        ));
        let duplicate = [
            FormField::text("same", [20.0, 400.0, 120.0, 420.0], "a"),
            FormField::text("same", [20.0, 380.0, 120.0, 400.0], "b"),
        ];
        assert!(matches!(
            add_form_fields(&mut document, 0, &duplicate),
            Err(Error::Validation { .. })
        ));
        let empty_rect = FormField::text("box", [20.0, 400.0, 20.0, 400.0], "x");
        assert!(matches!(
            add_form_field(&mut document, 0, &empty_rect),
            Err(Error::Validation { .. })
        ));
        let empty_name = FormField::text("  ", [20.0, 400.0, 120.0, 420.0], "x");
        assert!(matches!(
            add_form_field(&mut document, 0, &empty_name),
            Err(Error::Validation { .. })
        ));
        let empty_state =
            FormField::checkbox_with_state("box", [20.0, 400.0, 40.0, 420.0], true, "Off");
        assert!(matches!(
            add_form_field(&mut document, 0, &empty_state),
            Err(Error::Validation { .. })
        ));
        assert_eq!(document.objects.len(), before);
        assert!(document.catalog().unwrap().get(b"AcroForm").is_none());
        assert!(document.page(0).unwrap().dict().get(b"Annots").is_none());
    }

    #[test]
    fn adding_fields_twice_appends_to_the_same_acroform_and_page_annots() {
        let mut document = page_document();
        let first = FormField::text("first", [20.0, 700.0, 200.0, 720.0], "a");
        let second = FormField::checkbox("second", [20.0, 660.0, 40.0, 680.0], false);
        add_form_fields(&mut document, 0, &[first]).unwrap();
        add_form_fields(&mut document, 0, &[second]).unwrap();
        let parsed = roundtrip(&document);
        let page = parsed.page(0).unwrap();
        let Value::Array(annots) = page.dict().get(b"Annots").unwrap() else {
            panic!()
        };
        assert_eq!(annots.len(), 2);
        let acro = resolve(&parsed, parsed.catalog().unwrap().get(b"AcroForm").unwrap());
        let Value::Array(fields) = acro.get(b"Fields").unwrap() else {
            panic!()
        };
        assert_eq!(fields.len(), 2);
        assert_eq!(
            acro.get(b"DA").unwrap().as_bytes(),
            Some(b"/Helv 0 Tf 0 g".as_slice())
        );
        assert_eq!(acro.get(b"NeedAppearances"), Some(&Value::Boolean(false)));
        assert!(acro
            .get(b"DR")
            .unwrap()
            .get(b"Font")
            .unwrap()
            .get(b"Helv")
            .is_some());
    }

    #[test]
    fn inverted_rectangles_are_normalised_to_llx_lly_urx_ury() {
        let mut document = page_document();
        let field = FormField::text("box", [200.0, 720.0, 20.0, 700.0], "x");
        add_form_field(&mut document, 0, &field).unwrap();
        let parsed = roundtrip(&document);
        let page = parsed.page(0).unwrap();
        let Value::Array(annots) = page.dict().get(b"Annots").unwrap() else {
            panic!()
        };
        let Value::Reference { oid, .. } = annots[0] else {
            panic!()
        };
        let widget = &parsed.object(oid, 0).unwrap().value;
        let Some(Value::Array(rect)) = widget.get(b"Rect") else {
            panic!()
        };
        let rect: Vec<f64> = rect
            .iter()
            .map(|value| match value {
                Value::Integer(n) => *n as f64,
                Value::Real(n) => *n,
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(rect, vec![20.0, 700.0, 200.0, 720.0]);
    }

    #[test]
    fn goto_actions_carry_the_destination_fit() {
        let document = page_document();
        let action = FormAction::GoTo(Destination::fit_h(0, Some(700.0)));
        let value = action.to_value(&document).unwrap();
        assert_eq!(value.get(b"S"), Some(&Value::name(b"GoTo")));
        let Some(Value::Array(dest)) = value.get(b"D") else {
            panic!()
        };
        assert_eq!(dest[1], Value::name(b"FitH"));
        assert_eq!(dest[2], Value::Real(700.0));
        // An out-of-range page is refused by the action builder itself.
        let invalid = FormAction::GoTo(Destination::page(2));
        assert!(matches!(
            invalid.to_value(&document),
            Err(Error::Validation { .. })
        ));
    }
}
