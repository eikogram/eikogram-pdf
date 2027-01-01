//! Graphics states for print: overprint (`/op`, `/OP`, `/OPM`), alpha
//! (`/CA`, `/ca`), blend modes (`/BM`) and transparency-group dictionaries.
//!
//! The attribute names and the overprint semantics follow DesignCraft's
//! PDF export (`crates/pdf/src/export/common.rs`, `push_overprint`):
//! overprint fill/stroke with `/OPM 1`, so a CMYK paint's zero components
//! leave the inks beneath it alone; PDF/X-1a and PDF/A output leave
//! overprint out.

use crate::error::Result;
use crate::model::{Object, Value};

use super::{next_oid, set_page_resource};

/// A PDF blend mode (s11.3.5, Table 136).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlendMode {
    Normal,
    Multiply,
    Screen,
    Overlay,
    Darken,
    Lighten,
    ColorDodge,
    ColorBurn,
    HardLight,
    SoftLight,
    Difference,
    Exclusion,
    Hue,
    Saturation,
    Color,
    Luminosity,
}

impl BlendMode {
    /// The `/BM` name.
    pub fn name(self) -> &'static str {
        match self {
            BlendMode::Normal => "Normal",
            BlendMode::Multiply => "Multiply",
            BlendMode::Screen => "Screen",
            BlendMode::Overlay => "Overlay",
            BlendMode::Darken => "Darken",
            BlendMode::Lighten => "Lighten",
            BlendMode::ColorDodge => "ColorDodge",
            BlendMode::ColorBurn => "ColorBurn",
            BlendMode::HardLight => "HardLight",
            BlendMode::SoftLight => "SoftLight",
            BlendMode::Difference => "Difference",
            BlendMode::Exclusion => "Exclusion",
            BlendMode::Hue => "Hue",
            BlendMode::Saturation => "Saturation",
            BlendMode::Color => "Color",
            BlendMode::Luminosity => "Luminosity",
        }
    }
}

/// The entries of one `/ExtGState` dictionary (s8.4.5, Table 58).
///
/// Every field is optional: only the entries set are written, so a state
/// created with [`GraphicsState::overprint`] leaves alpha and blending
/// alone.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GraphicsState {
    /// `/op` — overprint for non-stroking (fill) operations.
    pub fill_overprint: Option<bool>,
    /// `/OP` — overprint for stroking operations.
    pub stroke_overprint: Option<bool>,
    /// `/OPM` — overprint mode: 0 or 1. The print setting is 1.
    pub overprint_mode: Option<i64>,
    /// `/ca` — fill alpha, 0..=1.
    pub fill_alpha: Option<f64>,
    /// `/CA` — stroke alpha, 0..=1.
    pub stroke_alpha: Option<f64>,
    /// `/BM` — blend mode.
    pub blend_mode: Option<BlendMode>,
}

fn alpha(value: f64) -> f64 {
    if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        1.0
    }
}

impl GraphicsState {
    /// Overprint fill and/or stroke with `/OPM 1`, the print setting.
    pub fn overprint(fill: bool, stroke: bool) -> Self {
        Self {
            fill_overprint: Some(fill),
            stroke_overprint: Some(stroke),
            overprint_mode: Some(1),
            ..Self::default()
        }
    }

    /// Set `/op` and `/OP`.
    pub fn with_overprint(mut self, fill: bool, stroke: bool) -> Self {
        self.fill_overprint = Some(fill);
        self.stroke_overprint = Some(stroke);
        self
    }

    /// Set `/OPM` (0 or 1; other values clamp to 1).
    pub fn with_overprint_mode(mut self, mode: i64) -> Self {
        self.overprint_mode = Some(if mode == 0 { 0 } else { 1 });
        self
    }

    /// Set fill alpha (clamped to 0..=1).
    pub fn with_fill_alpha(mut self, value: f64) -> Self {
        self.fill_alpha = Some(alpha(value));
        self
    }

    /// Set stroke alpha (clamped to 0..=1).
    pub fn with_stroke_alpha(mut self, value: f64) -> Self {
        self.stroke_alpha = Some(alpha(value));
        self
    }

    /// Set both fill and stroke alpha.
    pub fn with_alpha(mut self, value: f64) -> Self {
        let value = alpha(value);
        self.fill_alpha = Some(value);
        self.stroke_alpha = Some(value);
        self
    }

    /// Set the blend mode.
    pub fn with_blend_mode(mut self, mode: BlendMode) -> Self {
        self.blend_mode = Some(mode);
        self
    }

    /// Whether the state sets nothing at all.
    pub fn is_empty(&self) -> bool {
        self.fill_overprint.is_none()
            && self.stroke_overprint.is_none()
            && self.overprint_mode.is_none()
            && self.fill_alpha.is_none()
            && self.stroke_alpha.is_none()
            && self.blend_mode.is_none()
    }

    /// The `/ExtGState` dictionary value (`/Type /ExtGState` and the set
    /// entries).
    pub fn to_value(&self) -> Value {
        let mut entries: Vec<(Value, Value)> =
            vec![(Value::name(b"Type"), Value::name(b"ExtGState"))];
        if let Some(fill) = self.fill_overprint {
            entries.push((Value::name(b"op"), Value::Boolean(fill)));
        }
        if let Some(stroke) = self.stroke_overprint {
            entries.push((Value::name(b"OP"), Value::Boolean(stroke)));
        }
        if let Some(mode) = self.overprint_mode {
            entries.push((Value::name(b"OPM"), Value::Integer(mode)));
        }
        if let Some(value) = self.fill_alpha {
            entries.push((Value::name(b"ca"), Value::Real(alpha(value))));
        }
        if let Some(value) = self.stroke_alpha {
            entries.push((Value::name(b"CA"), Value::Real(alpha(value))));
        }
        if let Some(mode) = self.blend_mode {
            entries.push((Value::name(b"BM"), Value::name(mode.name().as_bytes())));
        }
        Value::Dictionary(entries)
    }
}

/// Add `state` to the page at `page_index` as an `/ExtGState` resource
/// called `name`, writing the state as a new indirect object. Select it in
/// a content stream with `/{name} gs`.
pub fn set_ext_gstate(
    document: &mut crate::model::Document,
    page_index: usize,
    name: &[u8],
    state: &GraphicsState,
) -> Result<i64> {
    let oid = next_oid(document);
    document.insert(Object::indirect(state.to_value(), oid, 0));
    set_page_resource(
        document,
        page_index,
        b"ExtGState",
        name,
        Value::Reference { oid, gen: 0 },
    )?;
    Ok(oid)
}

/// The content-stream operator selecting the graphics state `name`.
pub fn gs_operator(name: &str) -> String {
    format!("/{name} gs\n")
}

/// The blending colour space of a transparency group (s11.6.6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GroupColorSpace {
    DeviceCmyk,
    DeviceRgb,
    DeviceGray,
    /// An ICC profile stream object and its component count (`/N`).
    IccBased {
        profile_oid: i64,
        components: i64,
    },
}

impl GroupColorSpace {
    fn to_value(self) -> Value {
        match self {
            GroupColorSpace::DeviceCmyk => Value::name(b"DeviceCMYK"),
            GroupColorSpace::DeviceRgb => Value::name(b"DeviceRGB"),
            GroupColorSpace::DeviceGray => Value::name(b"DeviceGray"),
            GroupColorSpace::IccBased {
                profile_oid,
                components,
            } => Value::Array(vec![
                Value::name(b"ICCBased"),
                Value::Reference {
                    oid: profile_oid,
                    gen: 0,
                },
                Value::Dictionary(vec![(Value::name(b"N"), Value::Integer(components))]),
            ]),
        }
    }
}

/// A transparency group dictionary (`/Group` of a form XObject or page,
/// s11.6.6): the blending colour space, whether the group is isolated
/// (composited on a transparent backdrop) and whether it is a knockout
/// group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TransparencyGroup {
    pub color_space: GroupColorSpace,
    pub isolated: bool,
    pub knockout: bool,
}

impl TransparencyGroup {
    /// A non-isolated, non-knockout group blending in `color_space`.
    pub fn new(color_space: GroupColorSpace) -> Self {
        Self {
            color_space,
            isolated: false,
            knockout: false,
        }
    }

    pub fn isolated(mut self, isolated: bool) -> Self {
        self.isolated = isolated;
        self
    }

    pub fn knockout(mut self, knockout: bool) -> Self {
        self.knockout = knockout;
        self
    }
}

/// The `/Group` dictionary of a transparency group.
pub fn transparency_group_dict(group: &TransparencyGroup) -> Value {
    Value::Dictionary(vec![
        (Value::name(b"Type"), Value::name(b"Group")),
        (Value::name(b"S"), Value::name(b"Transparency")),
        (Value::name(b"CS"), group.color_space.to_value()),
        (Value::name(b"I"), Value::Boolean(group.isolated)),
        (Value::name(b"K"), Value::Boolean(group.knockout)),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Document;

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
                        Value::Integer(100),
                        Value::Integer(100),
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

    #[test]
    fn overprint_state_sets_fill_stroke_and_opm() {
        let state = GraphicsState::overprint(true, false);
        assert_eq!(
            state.to_value(),
            Value::Dictionary(vec![
                (Value::name(b"Type"), Value::name(b"ExtGState")),
                (Value::name(b"op"), Value::Boolean(true)),
                (Value::name(b"OP"), Value::Boolean(false)),
                (Value::name(b"OPM"), Value::Integer(1)),
            ])
        );
    }

    #[test]
    fn alpha_is_clamped_and_blend_modes_are_named() {
        let state = GraphicsState::default()
            .with_fill_alpha(2.5)
            .with_stroke_alpha(-1.0)
            .with_blend_mode(BlendMode::Multiply);
        let value = state.to_value();
        assert_eq!(value.get(b"ca"), Some(&Value::Real(1.0)));
        assert_eq!(value.get(b"CA"), Some(&Value::Real(0.0)));
        assert_eq!(value.get(b"BM"), Some(&Value::name(b"Multiply")));
        assert_eq!(BlendMode::ColorDodge.name(), "ColorDodge");
    }

    #[test]
    fn an_empty_state_writes_only_the_type() {
        let state = GraphicsState::default();
        assert!(state.is_empty());
        assert_eq!(
            state.to_value(),
            Value::Dictionary(vec![(Value::name(b"Type"), Value::name(b"ExtGState"))])
        );
    }

    #[test]
    fn set_ext_gstate_registers_the_resource() {
        let mut document = page_document();
        let state = GraphicsState::overprint(true, true);
        let oid = set_ext_gstate(&mut document, 0, b"GS1", &state).unwrap();
        assert_eq!(document.object(oid, 0).unwrap().value, state.to_value());
        let page = document.page(0).unwrap();
        let entry = page.ext_gstate(b"GS1").unwrap();
        assert_eq!(entry, &state.to_value());
        assert_eq!(gs_operator("GS1"), "/GS1 gs\n");
    }

    #[test]
    fn transparency_group_has_spaces_isolation_and_knockout() {
        let group = TransparencyGroup::new(GroupColorSpace::DeviceCmyk).isolated(true);
        let value = transparency_group_dict(&group);
        assert_eq!(value.get(b"Type"), Some(&Value::name(b"Group")));
        assert_eq!(value.get(b"S"), Some(&Value::name(b"Transparency")));
        assert_eq!(value.get(b"CS"), Some(&Value::name(b"DeviceCMYK")));
        assert_eq!(value.get(b"I"), Some(&Value::Boolean(true)));
        assert_eq!(value.get(b"K"), Some(&Value::Boolean(false)));
        let icc = transparency_group_dict(&TransparencyGroup::new(GroupColorSpace::IccBased {
            profile_oid: 7,
            components: 4,
        }));
        let Some(Value::Array(cs)) = icc.get(b"CS") else {
            panic!("ICC-based group space is an array");
        };
        assert_eq!(cs[0], Value::name(b"ICCBased"));
        assert_eq!(cs[1], Value::Reference { oid: 7, gen: 0 });
    }
}
