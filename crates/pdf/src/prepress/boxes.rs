//! Page boxes for print: the MediaBox/CropBox/BleedBox/TrimBox/ArtBox
//! layout from a trim rectangle, per-side bleed, slug and printer's marks,
//! plus the PDF/X box-nesting rules (ISO 15930-7).
//!
//! Ported from DesignCraft's `crates/pdf` box handling (`pipeline.rs`,
//! `pdfx.rs::box_nesting`), adapted to this crate's COS document model.

use crate::error::{Error, Result};
use crate::model::{Document, Value};

use super::marks::{print_margins, Marks};

/// A rectangle in PDF default user space: `[x0 y0 x1 y1]` with
/// `x0 <= x1` and `y0 <= y1`, y up.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x0: f64,
    pub y0: f64,
    pub x1: f64,
    pub y1: f64,
}

impl Rect {
    /// A rectangle from two opposite corners in any order.
    pub fn new(x0: f64, y0: f64, x1: f64, y1: f64) -> Self {
        Self {
            x0: x0.min(x1),
            y0: y0.min(y1),
            x1: x0.max(x1),
            y1: y0.max(y1),
        }
    }

    /// A rectangle from the PDF `[x0 y0 x1 y1]` array form.
    pub fn from_array(rect: [f64; 4]) -> Self {
        Self::new(rect[0], rect[1], rect[2], rect[3])
    }

    /// The `[x0 y0 x1 y1]` array form.
    pub fn to_array(self) -> [f64; 4] {
        [self.x0, self.y0, self.x1, self.y1]
    }

    pub fn width(self) -> f64 {
        self.x1 - self.x0
    }

    pub fn height(self) -> f64 {
        self.y1 - self.y0
    }

    /// The centre point.
    pub fn center(self) -> (f64, f64) {
        ((self.x0 + self.x1) / 2.0, (self.y0 + self.y1) / 2.0)
    }

    /// Grow the rectangle by `(top, bottom, left, right)` in points, in the
    /// PDF sense: top grows `y1`, bottom `y0`, left `x0`, right `x1`.
    pub fn outset(self, top: f64, bottom: f64, left: f64, right: f64) -> Self {
        Self {
            x0: self.x0 - left,
            y0: self.y0 - bottom,
            x1: self.x1 + right,
            y1: self.y1 + top,
        }
    }

    /// Grow the rectangle by `amount` on every side.
    pub fn inflate(self, amount: f64) -> Self {
        self.outset(amount, amount, amount, amount)
    }

    /// The smallest rectangle containing both.
    pub fn union(self, other: Rect) -> Self {
        Self {
            x0: self.x0.min(other.x0),
            y0: self.y0.min(other.y0),
            x1: self.x1.max(other.x1),
            y1: self.y1.max(other.y1),
        }
    }

    /// The overlapping part, if any.
    pub fn intersect(self, other: Rect) -> Option<Self> {
        let x0 = self.x0.max(other.x0);
        let y0 = self.y0.max(other.y0);
        let x1 = self.x1.min(other.x1);
        let y1 = self.y1.min(other.y1);
        (x0 <= x1 && y0 <= y1).then_some(Self { x0, y0, x1, y1 })
    }

    /// Whether `self` lies inside `outer`, within `tolerance` points.
    pub fn within(self, outer: Rect, tolerance: f64) -> bool {
        self.x0 >= outer.x0 - tolerance
            && self.y0 >= outer.y0 - tolerance
            && self.x1 <= outer.x1 + tolerance
            && self.y1 <= outer.y1 + tolerance
    }
}

/// Bleed (or slug) amounts per side of the trim, in points. Negative or
/// non-finite amounts count as zero.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Bleed {
    pub top: f64,
    pub bottom: f64,
    pub left: f64,
    pub right: f64,
}

impl Bleed {
    pub const NONE: Bleed = Bleed {
        top: 0.0,
        bottom: 0.0,
        left: 0.0,
        right: 0.0,
    };

    /// The same amount on every side.
    pub const fn uniform(amount: f64) -> Self {
        Self {
            top: amount,
            bottom: amount,
            left: amount,
            right: amount,
        }
    }

    /// The amounts with negative or non-finite values clamped to zero.
    pub fn non_negative(self) -> Self {
        let clean = |v: f64| if v.is_finite() { v.max(0.0) } else { 0.0 };
        Self {
            top: clean(self.top),
            bottom: clean(self.bottom),
            left: clean(self.left),
            right: clean(self.right),
        }
    }

    /// The widest side amount.
    pub fn max(self) -> f64 {
        self.non_negative()
            .top
            .max(self.bottom)
            .max(self.left)
            .max(self.right)
    }

    /// Whether every side is zero.
    pub fn is_zero(self) -> bool {
        self.max() == 0.0
    }
}

/// The five page boxes of a print page.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Boxes {
    /// `/MediaBox` — trim plus bleed, slug and the room for printer's marks.
    pub media: Rect,
    /// `/CropBox` — the visible page, when set.
    pub crop: Option<Rect>,
    /// `/BleedBox` — trim plus bleed.
    pub bleed: Rect,
    /// `/TrimBox` — the finished page.
    pub trim: Rect,
    /// `/ArtBox` — the artwork extent, when set.
    pub art: Option<Rect>,
}

/// Compute the page boxes for a page whose trim rectangle is `trim`, with
/// `bleed` around it, `slug` (included in the media) and `marks`.
///
/// The media grows by the widest of the bleed, the slug and the marks'
/// reach on each side: marks never start inside the bleed, and their
/// reach is the mark start (`offset`, but at least the widest bleed) plus
/// one mark length (18 pt).
pub fn page_boxes(trim: Rect, bleed: Bleed, marks: &Marks, slug: Bleed) -> Boxes {
    let bleed = bleed.non_negative();
    let slug = slug.non_negative();
    let margins = print_margins(marks, bleed, slug);
    let media = trim.outset(margins.top, margins.bottom, margins.left, margins.right);
    let bleed_box = trim.outset(bleed.top, bleed.bottom, bleed.left, bleed.right);
    Boxes {
        media,
        crop: None,
        bleed: bleed_box,
        trim,
        art: None,
    }
}

fn rect_value(rect: Rect) -> Value {
    Value::Array(rect.to_array().into_iter().map(Value::Real).collect())
}

/// Write `boxes` onto the page at `page_index`: the page's own
/// `/MediaBox`, `/BleedBox` and `/TrimBox`, plus `/CropBox` and `/ArtBox`
/// when set. Existing entries are replaced.
pub fn set_page_boxes(document: &mut Document, page_index: usize, boxes: &Boxes) -> Result<()> {
    let entries = super::page_dict_mut(document, page_index)?;
    super::put(entries, b"MediaBox", rect_value(boxes.media));
    super::put(entries, b"BleedBox", rect_value(boxes.bleed));
    super::put(entries, b"TrimBox", rect_value(boxes.trim));
    match boxes.crop {
        Some(crop) => super::put(entries, b"CropBox", rect_value(crop)),
        None => entries.retain(|(key, _)| !matches!(key, Value::Name(name) if name == b"CropBox")),
    }
    match boxes.art {
        Some(art) => super::put(entries, b"ArtBox", rect_value(art)),
        None => entries.retain(|(key, _)| !matches!(key, Value::Name(name) if name == b"ArtBox")),
    }
    Ok(())
}

/// Resolve an indirect reference once and return a `[f64; 4]` rectangle
/// from an array of exactly four numbers; `None` for anything else (a
/// literal `null`, a number, a five-element array, ...).
pub(crate) fn rect_array(document: &Document, value: &Value) -> Option<[f64; 4]> {
    let value = match value {
        Value::Reference { oid, gen } => match document.object(*oid, *gen) {
            Some(object) => &object.value,
            None => return None,
        },
        other => other,
    };
    let Value::Array(items) = value else {
        return None;
    };
    if items.len() != 4 {
        return None;
    }
    let mut out = [0.0; 4];
    for (slot, item) in out.iter_mut().zip(items) {
        let item = match item {
            Value::Reference { oid, gen } => match document.object(*oid, *gen) {
                Some(object) => &object.value,
                None => return None,
            },
            other => other,
        };
        *slot = match item {
            Value::Integer(number) => *number as f64,
            Value::Real(number) => *number,
            _ => return None,
        };
    }
    Some(out)
}

/// Whether `key` in `dict` is a rectangle: an array of exactly four
/// numbers (a reference to one will do).
pub(crate) fn dict_rect(document: &Document, dict: &Value, key: &[u8]) -> Option<Rect> {
    let value = dict.get(key)?;
    rect_array(document, value).map(Rect::from_array)
}

/// Whether the page dictionary carries a `/TrimBox` or `/ArtBox`
/// rectangle (neither is inheritable).
pub fn page_has_trim_box(document: &Document, page: &crate::page::Page<'_>) -> bool {
    dict_rect(document, page.dict(), b"TrimBox").is_some()
        || dict_rect(document, page.dict(), b"ArtBox").is_some()
}

/// The PDF/X box-nesting rules over every page: the CropBox and BleedBox
/// lie within the MediaBox, the TrimBox and ArtBox within the BleedBox
/// (else the MediaBox) and the MediaBox, and the CropBox — the visible
/// page — does not cut into the TrimBox or ArtBox. Each problem is named
/// once, however many pages have it.
///
/// Boxes are compared in the page's user units (`/UserUnit` points each,
/// at least 1) within a hundredth of a point, as writers round box
/// coordinates differently.
pub fn box_nesting_issues(document: &Document) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let mut add = |what: String| {
        if !found.contains(&what) {
            found.push(what);
        }
    };
    for page in document.pages() {
        let user_unit = page
            .dict()
            .get(b"UserUnit")
            .and_then(|value| match value {
                Value::Reference { oid, gen } => document.object(*oid, *gen).map(|o| &o.value),
                other => Some(other),
            })
            .and_then(|value| match value {
                Value::Real(number) if *number >= 1.0 && number.is_finite() => Some(*number),
                Value::Integer(number) if *number >= 1 => Some(*number as f64),
                _ => None,
            })
            .unwrap_or(1.0);
        let e = 0.01 / user_unit;
        let Some(media) = page.media_box().map(Rect::from_array) else {
            continue;
        };
        let crop = page.crop_box().map(Rect::from_array).unwrap_or(media);
        let bleed = dict_rect(document, page.dict(), b"BleedBox");
        if let Some(b) = bleed {
            if !b.within(media, e) {
                add("the bleed box extends past the media box".into());
            }
        }
        if !crop.within(media, e) {
            add("the crop box extends past the media box".into());
        }
        for (name, key) in [("trim", &b"TrimBox"[..]), ("art", &b"ArtBox"[..])] {
            let Some(rect) = dict_rect(document, page.dict(), key) else {
                continue;
            };
            if !rect.within(media, e) {
                add(format!("the {name} box extends past the media box"));
            }
            if let Some(b) = bleed {
                if !rect.within(b, e) {
                    add(format!("the {name} box extends past the bleed box"));
                }
            }
            // The part of the box on the media is what the CropBox may cut into; past the media
            // is said above. Without a CropBox of its own the page's is its MediaBox, which cuts nothing.
            let on_media = Rect {
                x0: rect.x0.max(media.x0),
                y0: rect.y0.max(media.y0),
                x1: rect.x1.min(media.x1),
                y1: rect.y1.min(media.y1),
            };
            // A box wholly off the media, beyond the same hundredth of a point, has no part on it to cut.
            let off_media = rect.x0 > media.x1 + e
                || rect.x1 < media.x0 - e
                || rect.y0 > media.y1 + e
                || rect.y1 < media.y0 - e;
            if !off_media && !on_media.within(crop, e) {
                add(format!("the crop box cuts into the {name} box"));
            }
        }
    }
    found
}

/// Build a document from [`Boxes`] for a page: convenience for callers
/// that start from a trim rectangle and want the writer input.
pub fn boxes_for_trim(trim: Rect, bleed: Bleed, marks: &Marks, slug: Bleed) -> Result<Boxes> {
    let boxes = page_boxes(trim, bleed, marks, slug);
    if boxes.media.width().max(boxes.media.height()) > 14_400.0 {
        return Err(Error::Validation {
            field_name: Some("MediaBox".into()),
            predicate_name: None,
            message: "the page with its bleed, slug and marks is larger than 200 in".into(),
        });
    }
    Ok(boxes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Object;

    fn rect(x0: f64, y0: f64, x1: f64, y1: f64) -> Value {
        Value::Array(vec![
            Value::Real(x0),
            Value::Real(y0),
            Value::Real(x1),
            Value::Real(y1),
        ])
    }

    fn document_with_page(entries: Vec<(&str, Value)>) -> Document {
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
        let mut page = vec![
            (Value::name(b"Type"), Value::name(b"Page")),
            (Value::name(b"Parent"), Value::Reference { oid: 2, gen: 0 }),
            (Value::name(b"MediaBox"), rect(0.0, 0.0, 100.0, 100.0)),
        ];
        for (key, value) in entries {
            page.push((Value::name(key.as_bytes()), value));
        }
        document.insert(Object::indirect(Value::Dictionary(page), 3, 0));
        document.trailer = Some(Value::Dictionary(vec![(
            Value::name(b"Root"),
            Value::Reference { oid: 1, gen: 0 },
        )]));
        document
    }

    #[test]
    fn boxes_follow_bleed_marks_and_slug() {
        let trim = Rect::new(10.0, 10.0, 110.0, 160.0);
        let bleed = Bleed::uniform(9.0);
        let marks = Marks {
            crop: true,
            ..Marks::NONE
        };
        // mark start = max(offset 6, bleed 9) = 9; reach = 9 + 18 = 27.
        let boxes = page_boxes(trim, bleed, &marks, Bleed::NONE);
        assert_eq!(boxes.trim, trim);
        assert_eq!(boxes.bleed, Rect::new(1.0, 1.0, 119.0, 169.0));
        assert_eq!(boxes.media, Rect::new(-17.0, -17.0, 137.0, 187.0));
        let slug = Bleed {
            top: 0.0,
            bottom: 40.0,
            left: 0.0,
            right: 0.0,
        };
        let boxes = page_boxes(trim, bleed, &marks, slug);
        assert_eq!(
            boxes.media.y0, -30.0,
            "the slug wider than the marks grows the media"
        );
    }

    #[test]
    fn a_page_without_marks_has_no_mark_margin() {
        let trim = Rect::new(0.0, 0.0, 200.0, 300.0);
        let boxes = page_boxes(trim, Bleed::uniform(3.0), &Marks::NONE, Bleed::NONE);
        assert_eq!(boxes.media, boxes.bleed);
        assert_eq!(boxes.bleed, Rect::new(-3.0, -3.0, 203.0, 303.0));
    }

    #[test]
    fn set_page_boxes_writes_and_replaces_entries() {
        let mut document = document_with_page(vec![
            ("TrimBox", rect(1.0, 1.0, 2.0, 2.0)),
            ("ArtBox", rect(0.0, 0.0, 5.0, 5.0)),
        ]);
        let trim = Rect::new(9.0, 9.0, 91.0, 91.0);
        let boxes = Boxes {
            media: Rect::new(0.0, 0.0, 100.0, 100.0),
            crop: Some(Rect::new(0.0, 0.0, 100.0, 100.0)),
            bleed: Rect::new(5.0, 5.0, 95.0, 95.0),
            trim,
            art: None,
        };
        set_page_boxes(&mut document, 0, &boxes).unwrap();
        let page = &document.objects[&3].value;
        assert_eq!(dict_rect(&document, page, b"TrimBox"), Some(trim));
        assert_eq!(dict_rect(&document, page, b"BleedBox"), Some(boxes.bleed));
        assert_eq!(dict_rect(&document, page, b"CropBox"), boxes.crop);
        assert!(page.get(b"ArtBox").is_none(), "a cleared ArtBox is removed");
    }

    #[test]
    fn nesting_accepts_contained_boxes_and_rejects_violations() {
        let ok = document_with_page(vec![
            ("BleedBox", rect(0.0, 0.0, 100.0, 100.0)),
            ("TrimBox", rect(9.0, 9.0, 91.0, 91.0)),
        ]);
        assert!(box_nesting_issues(&ok).is_empty());

        let cut = document_with_page(vec![
            ("CropBox", rect(30.0, 30.0, 60.0, 60.0)),
            ("TrimBox", rect(9.0, 9.0, 91.0, 91.0)),
        ]);
        assert_eq!(
            box_nesting_issues(&cut),
            ["the crop box cuts into the trim box"]
        );

        let past = document_with_page(vec![("CropBox", rect(-10.0, -10.0, 110.0, 110.0))]);
        assert_eq!(
            box_nesting_issues(&past),
            ["the crop box extends past the media box"]
        );

        // A box past the media on one side can still be cut by the CropBox on another.
        let both = document_with_page(vec![
            ("CropBox", rect(10.0, 0.0, 100.0, 100.0)),
            ("TrimBox", rect(5.0, 0.0, 105.0, 100.0)),
        ]);
        assert_eq!(
            box_nesting_issues(&both),
            [
                "the trim box extends past the media box",
                "the crop box cuts into the trim box"
            ]
        );

        // A box wholly off the media is past it, and has nothing on it for the CropBox to cut.
        let off = document_with_page(vec![
            ("CropBox", rect(0.0, 0.0, 90.0, 100.0)),
            ("TrimBox", rect(110.0, 10.0, 120.0, 90.0)),
        ]);
        assert_eq!(
            box_nesting_issues(&off),
            ["the trim box extends past the media box"]
        );

        let bleed = document_with_page(vec![
            ("BleedBox", rect(10.0, 10.0, 90.0, 90.0)),
            ("TrimBox", rect(9.0, 9.0, 91.0, 91.0)),
        ]);
        assert_eq!(
            box_nesting_issues(&bleed),
            ["the trim box extends past the bleed box"]
        );
    }

    #[test]
    fn user_unit_scales_the_nesting_tolerance() {
        let within = document_with_page(vec![
            ("UserUnit", Value::Real(10.0)),
            ("TrimBox", rect(0.0, 0.0, 100.0005, 100.0)),
        ]);
        assert!(box_nesting_issues(&within).is_empty());
        let past = document_with_page(vec![
            ("UserUnit", Value::Real(10.0)),
            ("TrimBox", rect(0.0, 0.0, 100.005, 100.0)),
        ]);
        assert_eq!(
            box_nesting_issues(&past),
            ["the trim box extends past the media box"]
        );
    }

    #[test]
    fn malformed_boxes_are_not_boxes() {
        let document = document_with_page(vec![
            ("TrimBox", Value::Null),
            ("ArtBox", Value::Integer(5)),
            ("BleedBox", rect(0.0, 0.0, 100.0, 100.0)),
        ]);
        let page = document.page(0).unwrap();
        assert!(!page_has_trim_box(&document, &page));
        assert!(box_nesting_issues(&document).is_empty());
        let five = document_with_page(vec![(
            "TrimBox",
            Value::Array(vec![
                Value::Real(0.0),
                Value::Real(0.0),
                Value::Real(100.0),
                Value::Real(100.0),
                Value::Real(1.0),
            ]),
        )]);
        let page = five.page(0).unwrap();
        assert!(!page_has_trim_box(&five, &page));
    }

    #[test]
    fn a_reference_to_a_rectangle_counts() {
        let mut document = document_with_page(vec![]);
        document.insert(Object::indirect(rect(5.0, 5.0, 95.0, 95.0), 7, 0));
        let entries = match &mut document.objects.get_mut(&3).unwrap().value {
            Value::Dictionary(entries) => entries,
            _ => unreachable!(),
        };
        entries.push((Value::name(b"TrimBox"), Value::Reference { oid: 7, gen: 0 }));
        assert!(box_nesting_issues(&document).is_empty());
        let page = document.page(0).unwrap();
        assert!(page_has_trim_box(&document, &page));
    }
}
