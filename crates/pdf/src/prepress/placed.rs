//! Placed-PDF page embedding: import one page of a source PDF into a target
//! document as a Form XObject, keeping its vector content, resources and
//! optional-content layers.
//!
//! Behavioural spec ported from DesignCraft's PDF export (`crates/pdf` of
//! storytold/designcraft, MIT OR Apache-2.0, taken under the MIT license) onto
//! this crate's own COS document model; see `NOTICE` for the attribution.
//! DesignCraft embeds a placed page as a Form XObject (through krilla) and
//! accepts a source PDF newer than the output only for the 1.7 → 1.6 relabel.
//! No code from krilla or DesignCraft's other dependencies is carried here;
//! the rules are restated on this crate's own document model:
//!
//! * A placed PDF's page is imported as a `/Subtype /Form` XObject with its
//!   page content streams decoded into one form content stream. The Form
//!   `/BBox` is the chosen source page box and `/Matrix` maps that box into
//!   the target page (source `/Rotate`, the placement rotation and
//!   `/UserUnit` included).
//! * Everything the page resources reference is cloned into the target
//!   document with fresh object numbers: fonts (descriptors and embedded
//!   font files), images, colour spaces, ExtGStates, patterns, shadings,
//!   nested Form XObjects and soft-mask forms. Shared source objects are
//!   cloned once; a reference cycle is refused loudly. The cloned graph lives
//!   in the Form XObject's own `/Resources`, so source resource names never
//!   collide with the target page's resources; the target page XObject
//!   resource name is the first free `Fm1`, `Fm2`, ... (or the caller's
//!   requested name).
//! * Optional-content groups referenced by the page resources are imported
//!   as new target OCGs and merged into the target `/OCProperties` default
//!   configuration (`/OCGs`, `/Order`, `/ON`, `/OFF`); existing target OCGs
//!   and their configuration are preserved. Imported layer names colliding
//!   with an existing target layer name are suffixed ` (2)`, ` (3)`, ...
//! * The source PDF version is checked against the target version. As in
//!   DesignCraft, a PDF 1.7 source placed in a PDF 1.6 target (PDF/X-4) is
//!   accepted and relabelled as 1.6; any other source newer than the target
//!   is a validation error.
//! * Encrypted sources, unreadable content streams, dangling references,
//!   object cycles and resource graphs deeper than the configured limits are
//!   loud [`Error::Validation`] errors; the target document is left unchanged
//!   when an error is returned.
//!
//! [`place_pdf_page`] is the entry point; the source page is selected by its
//! `source_page` index argument. [`PlacedPdfOptions`] selects the source page
//! box, an extra rotation, the OCG policy, the target version, recursion and
//! object limits, and optional link/named-destination import.
//! [`PlacedPage`] reports the Form XObject object number and resource name,
//! the placement matrix and bounding box, the imported OCGs, the versions
//! seen, and any [`eikogram::LossReport`] entries for optional material that
//! could not be carried.
//!
//! What is not carried: interactive features of the source page other than
//! link annotations and simple named destinations (which are opt-in), source
//! page boxes other than the chosen one (the form `/BBox` clips to it),
//! annotations other than links, and the source page's own `/Group` blending
//! state is carried only as written (no isolated group is synthesised when
//! the source page has none).

use std::collections::{HashMap, HashSet};
use std::io::Write as _;

use eikogram::LossReport;
use flate2::write::ZlibEncoder;
use flate2::Compression;

use crate::content::{parse_content, ContentItem, Operation};
use crate::error::{Error, Result};
use crate::filters;
use crate::model::{encode_name, Document, Object, Value};
use crate::page::Page;

use super::boxes::{dict_rect, rect_array, Rect};
use super::is_safe_uri;
use super::{
    append_page_content, catalog_entries_mut, catalog_oid, next_oid, page_oid, put,
    set_page_resource,
};

/// Which source page box is placed (the Form `/BBox` and the area mapped
/// into the placement).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SourcePageBox {
    /// `/MediaBox` — the whole sheet.
    Media,
    /// `/CropBox` — the visible page (the default). Falls back to the
    /// MediaBox when the page has no CropBox.
    #[default]
    Crop,
    /// `/BleedBox`; falls back to the CropBox.
    Bleed,
    /// `/TrimBox`; falls back to the CropBox.
    Trim,
    /// `/ArtBox`; falls back to the CropBox.
    Art,
}

impl SourcePageBox {
    /// The PDF key naming the box (`MediaBox`, `CropBox`, ...).
    pub fn pdf_name(self) -> &'static str {
        match self {
            Self::Media => "MediaBox",
            Self::Crop => "CropBox",
            Self::Bleed => "BleedBox",
            Self::Trim => "TrimBox",
            Self::Art => "ArtBox",
        }
    }

    /// Resolve the box on `page`, applying the PDF defaults (CropBox,
    /// BleedBox, TrimBox and ArtBox fall back to the CropBox, which falls
    /// back to the MediaBox).
    pub fn resolve(self, page: &Page<'_>) -> Option<Rect> {
        let document = page.document();
        let media = page.media_box().map(Rect::from_array);
        let crop = page
            .crop_box()
            .map(Rect::from_array)
            .or_else(|| dict_rect(document, page.dict(), b"CropBox"))
            .or(media);
        match self {
            Self::Media => media,
            Self::Crop => crop,
            Self::Bleed => dict_rect(document, page.dict(), b"BleedBox").or(crop),
            Self::Trim => dict_rect(document, page.dict(), b"TrimBox").or(crop),
            Self::Art => dict_rect(document, page.dict(), b"ArtBox").or(crop),
        }
    }
}

/// How an imported page's optional-content groups are treated.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PlacedOcgPolicy {
    /// Import the source groups as new target OCGs, preserving each
    /// group's initial visibility from the source `/OCProperties /D`
    /// configuration (the default).
    #[default]
    Import,
    /// Import the source groups but start every imported group visible
    /// (`/ON`), overriding the source's initial hidden state.
    Visible,
    /// Flatten: do not import optional-content groups. `/OC`-tagged
    /// marked-content sequences in the placed page content and in nested
    /// Form XObjects and tiling patterns are rewritten to `BMC` so all
    /// content shows, and the OCG property resources are dropped. Existing
    /// target OCGs are untouched.
    Flatten,
}

/// Where and how large the placed page is drawn on the target page.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PlacedPlacement {
    /// Fit the rotated source box into `rect` (in target page points),
    /// preserving aspect ratio and centring it.
    Fit(Rect),
    /// Stretch the rotated source box to exactly fill `rect` (in target
    /// page points), ignoring aspect ratio.
    Stretch(Rect),
    /// Natural size times `scale`, with the lower-left corner of the
    /// rotated box at (`x`, `y`) in target page points. The source page's
    /// `/UserUnit` is honoured: a 100-unit-wide box with `/UserUnit 2`
    /// occupies 200 × `scale` points.
    Natural { x: f64, y: f64, scale: f64 },
}

impl PlacedPlacement {
    /// Fit into `rect`, preserving aspect ratio.
    pub fn fit(rect: Rect) -> Self {
        Self::Fit(rect)
    }

    /// Stretch to fill `rect`.
    pub fn stretch(rect: Rect) -> Self {
        Self::Stretch(rect)
    }

    /// Natural size (scale 1) at (`x`, `y`).
    pub fn natural(x: f64, y: f64) -> Self {
        Self::Natural { x, y, scale: 1.0 }
    }

    /// Natural size times `scale` at (`x`, `y`).
    pub fn natural_scaled(x: f64, y: f64, scale: f64) -> Self {
        Self::Natural { x, y, scale }
    }
}

/// Options for [`place_pdf_page`].
#[derive(Clone, Debug, PartialEq)]
pub struct PlacedPdfOptions {
    /// The source page box that is placed (default [`SourcePageBox::Crop`]).
    pub source_box: SourcePageBox,
    /// Extra clockwise rotation in degrees (a multiple of 90), applied on
    /// top of the source page's `/Rotate` (default 0).
    pub rotate: i64,
    /// Whether to apply the source page's `/Rotate` (default true). Turn
    /// off to place the page unrotated as stored.
    pub apply_page_rotation: bool,
    /// OCG import policy (default [`PlacedOcgPolicy::Import`]).
    pub ocg: PlacedOcgPolicy,
    /// The PDF version the target document must stay within (for example
    /// `Some("1.6")` for PDF/X-4). When `None`, the target document's own
    /// version is used, defaulting to `2.0` (the writer default).
    pub target_version: Option<String>,
    /// Maximum resource-graph recursion depth (default 64).
    pub max_depth: usize,
    /// Maximum number of objects cloned into the target for one placement
    /// (default 100 000).
    pub max_objects: usize,
    /// Import link annotations from the source page (default false).
    pub links: bool,
    /// Import source named destinations that point at the placed page
    /// (default false).
    pub named_destinations: bool,
    /// The target page XObject resource name to use for the Form XObject.
    /// When `None`, the first free `Fm1`, `Fm2`, ... is chosen.
    pub resource_name: Option<Vec<u8>>,
}

impl Default for PlacedPdfOptions {
    fn default() -> Self {
        Self {
            source_box: SourcePageBox::Crop,
            rotate: 0,
            apply_page_rotation: true,
            ocg: PlacedOcgPolicy::Import,
            target_version: None,
            max_depth: 64,
            max_objects: 100_000,
            links: false,
            named_destinations: false,
            resource_name: None,
        }
    }
}

impl PlacedPdfOptions {
    /// Options for placing into a PDF/X-4 document (PDF 1.6): a 1.7 source
    /// is relabelled 1.6, anything newer is refused.
    pub fn pdfx4() -> Self {
        Self {
            target_version: Some("1.6".to_string()),
            ..Self::default()
        }
    }

    /// Use `box` as the source page box.
    pub fn with_source_box(mut self, box_: SourcePageBox) -> Self {
        self.source_box = box_;
        self
    }

    /// Apply an extra clockwise rotation in degrees (multiple of 90).
    pub fn with_rotation(mut self, degrees: i64) -> Self {
        self.rotate = degrees;
        self
    }

    /// Use `policy` for source optional-content groups.
    pub fn with_ocg(mut self, policy: PlacedOcgPolicy) -> Self {
        self.ocg = policy;
        self
    }

    /// Check the source against `version` (e.g. `"1.6"`).
    pub fn with_target_version(mut self, version: impl Into<String>) -> Self {
        self.target_version = Some(version.into());
        self
    }

    /// Import link annotations from the source page.
    pub fn with_links(mut self, links: bool) -> Self {
        self.links = links;
        self
    }

    /// Import source named destinations that point at the placed page.
    pub fn with_named_destinations(mut self, named_destinations: bool) -> Self {
        self.named_destinations = named_destinations;
        self
    }
}

/// One optional-content group imported from the source into the target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlacedOcg {
    /// The source OCG object number.
    pub source_oid: i64,
    /// The new target OCG object number.
    pub target_oid: i64,
    /// The source `/Name` (empty when the source group had none).
    pub source_name: String,
    /// The target `/Name` (possibly suffixed to avoid a duplicate).
    pub name: String,
    /// Whether the group starts visible in the target default
    /// configuration.
    pub visible: bool,
    /// Whether the name was suffixed to avoid colliding with an existing
    /// target layer name.
    pub renamed: bool,
}

/// The result of placing one source page into a target document.
#[derive(Clone, Debug, PartialEq)]
pub struct PlacedPage {
    /// The target document object number of the Form XObject.
    pub form_oid: i64,
    /// The XObject resource name on the target page (`Fm1`, ...).
    pub resource_name: Vec<u8>,
    /// The Form `/Matrix`: `[a b c d e f]`, source user space → target
    /// page points.
    pub matrix: [f64; 6],
    /// The Form `/BBox`: the chosen source page box in source user space.
    pub bbox: [f64; 4],
    /// The chosen source page box.
    pub source_box: Rect,
    /// The source page `/UserUnit` (1.0 when absent).
    pub user_unit: f64,
    /// The effective clockwise rotation in degrees (source `/Rotate` plus
    /// the placement rotation, normalized to 0/90/180/270).
    pub rotation: i64,
    /// The chosen box's size in source user units (unrotated).
    pub source_size: (f64, f64),
    /// The rotated natural size in points (`/UserUnit` applied).
    pub display_size: (f64, f64),
    /// The axis-aligned bounding box of the placed form in target page
    /// coordinates.
    pub placed_box: Rect,
    /// The effective source PDF version, when known.
    pub source_version: Option<String>,
    /// The target PDF version the source was checked against.
    pub target_version: String,
    /// `Some((from, to))` when the source version was relabelled (the
    /// 1.7 → 1.6 case).
    pub relabelled_version: Option<(String, String)>,
    /// The number of target objects allocated for this placement (cloned
    /// source objects, imported OCGs, the Form XObject, link annotations).
    pub cloned_objects: usize,
    /// The optional-content groups imported into the target.
    pub ocgs: Vec<PlacedOcg>,
    /// The number of link annotations imported.
    pub links: usize,
    /// The number of named destinations imported.
    pub named_destinations: usize,
    /// Optional material that could not be carried. Unsupported source
    /// features that would corrupt the page are errors instead.
    pub losses: LossReport,
    /// Human-readable notes (version relabel, renamed layers, ...).
    pub warnings: Vec<String>,
}

/// Compute the Form `/Matrix` that maps `source_box` (source user space) to
/// the target page for `placement`, applying `rotation` clockwise degrees
/// and `user_unit` (`/UserUnit`) points per source unit.
///
/// The returned array is `[a b c d e f]` in PDF order: `x' = a·x + c·y + e`,
/// `y' = b·x + d·y + f`.
pub fn placement_matrix(
    source_box: Rect,
    user_unit: f64,
    rotation: i64,
    placement: PlacedPlacement,
) -> Result<[f64; 6]> {
    let source_rect = Rect::new(source_box.x0, source_box.y0, source_box.x1, source_box.y1);
    let width = source_rect.width();
    let height = source_rect.height();
    if !(width.is_finite() && height.is_finite() && width > 0.0 && height > 0.0) {
        return Err(placed_error(format!(
            "the source page box [{} {} {} {}] has no area",
            source_rect.x0, source_rect.y0, source_rect.x1, source_rect.y1
        )));
    }
    if !(user_unit.is_finite() && user_unit > 0.0) {
        return Err(placed_error(format!(
            "the source page /UserUnit must be positive and finite, got {user_unit}"
        )));
    }
    let rotation = normalize_rotation(rotation)?;
    let (display_w, display_h) = if rotation == 90 || rotation == 270 {
        (height, width)
    } else {
        (width, height)
    };
    // Source box (origin at its lower-left) → display space, clockwise.
    let (ra, rb, rc, rd, re, rf) = match rotation {
        0 => (1.0, 0.0, 0.0, 1.0, -source_rect.x0, -source_rect.y0),
        90 => (0.0, -1.0, 1.0, 0.0, -source_rect.y0, source_rect.x1),
        180 => (-1.0, 0.0, 0.0, -1.0, source_rect.x1, source_rect.y1),
        _ => (0.0, 1.0, -1.0, 0.0, source_rect.y1, -source_rect.x0),
    };
    let natural_w = display_w * user_unit;
    let natural_h = display_h * user_unit;
    let (fx, fy, ox, oy) = match placement {
        PlacedPlacement::Fit(rect) => {
            let rect = checked_rect(rect, "placement rectangle")?;
            let scale = (rect.width() / natural_w).min(rect.height() / natural_h);
            if !(scale.is_finite() && scale > 0.0) {
                return Err(placed_error("the fit placement cannot scale the page"));
            }
            let factor = scale * user_unit;
            let ox = rect.x0 + (rect.width() - natural_w * scale) / 2.0;
            let oy = rect.y0 + (rect.height() - natural_h * scale) / 2.0;
            (factor, factor, ox, oy)
        }
        PlacedPlacement::Stretch(rect) => {
            let rect = checked_rect(rect, "placement rectangle")?;
            let sx = rect.width() / natural_w;
            let sy = rect.height() / natural_h;
            (sx * user_unit, sy * user_unit, rect.x0, rect.y0)
        }
        PlacedPlacement::Natural { x, y, scale } => {
            if !(x.is_finite() && y.is_finite() && scale.is_finite() && scale > 0.0) {
                return Err(placed_error(
                    "natural placement needs finite coordinates and a positive scale",
                ));
            }
            let factor = scale * user_unit;
            (factor, factor, x, y)
        }
    };
    let clean = |value: f64| if value == 0.0 { 0.0 } else { value };
    let matrix = [
        clean(fx * ra),
        clean(fy * rb),
        clean(fx * rc),
        clean(fy * rd),
        clean(ox + fx * re),
        clean(oy + fy * rf),
    ];
    if matrix.iter().any(|value| !value.is_finite()) {
        return Err(placed_error(
            "the placement matrix has non-finite components",
        ));
    }
    Ok(matrix)
}

/// Place page `source_page` of `source_pdf` onto `target_page` of `target`
/// as a Form XObject drawn at `placement`.
///
/// The source PDF is parsed with the crate's reader; its page content
/// streams and the complete resource graph of the source page are cloned
/// into `target` under new object numbers, and the target page gets a new
/// XObject resource and an appended `q /<name> Do Q` content stream. The
/// Form `/Matrix` carries the placement (source `/Rotate`, placement
/// rotation, `/UserUnit`, box selection and fit), so the source content
/// stream is not rewritten except for [`PlacedOcgPolicy::Flatten`].
///
/// On any error `target` is left exactly as it was.
///
/// # Errors
///
/// Returns [`Error::Validation`] for an encrypted source, a missing source
/// or target page, a source version newer than the target (other than
/// 1.7 → 1.6), a content stream that cannot be decoded, a dangling
/// resource reference, a recursive object cycle, the configured
/// depth/object limits, an invalid rotation or placement, or a malformed
/// source OCG configuration.
pub fn place_pdf_page(
    target: &mut Document,
    target_page: usize,
    source_pdf: &[u8],
    source_page: usize,
    placement: PlacedPlacement,
    options: &PlacedPdfOptions,
) -> Result<PlacedPage> {
    if target.page(target_page).is_none() {
        return Err(placed_error(format!(
            "the target document has no page {target_page}"
        )));
    }
    if options.max_depth == 0 {
        return Err(placed_error("max_depth must be at least 1"));
    }
    if options.max_objects == 0 {
        return Err(placed_error("max_objects must be at least 1"));
    }
    if let Some(name) = &options.resource_name {
        if name.is_empty() {
            return Err(placed_error(
                "a requested XObject resource name must not be empty",
            ));
        }
    }

    let source = crate::parse(source_pdf).map_err(|error| match error {
        Error::Encryption { message } => placed_error(format!(
            "the source PDF is encrypted and cannot be placed: {message}"
        )),
        other => placed_error(format!("the source PDF cannot be parsed: {other}")),
    })?;
    if source
        .trailer
        .as_ref()
        .and_then(|trailer| trailer.get(b"Encrypt"))
        .is_some_and(|value| !matches!(value, Value::Null))
    {
        return Err(placed_error(
            "an encrypted source PDF cannot be placed as a Form XObject; decrypt it first",
        ));
    }

    let pages = source.pages();
    let page = pages.get(source_page).ok_or_else(|| {
        placed_error(format!(
            "the source PDF has {} page(s); page {source_page} does not exist",
            pages.len()
        ))
    })?;
    let source_page_oid = page.oid();

    // PDF version check and the DesignCraft 1.7 → 1.6 relabel rule.
    let source_version = effective_source_version(&source)?;
    let target_version_text = options
        .target_version
        .clone()
        .or_else(|| target.version.clone())
        .unwrap_or_else(|| "2.0".to_string());
    let target_parts = parse_version(&target_version_text).ok_or_else(|| {
        placed_error(format!(
            "the target PDF version `{target_version_text}` is not a valid major.minor version"
        ))
    })?;
    let mut relabelled_version = None;
    let mut warnings = Vec::new();
    if let Some((text, parts)) = &source_version {
        if *parts > target_parts {
            if *parts == (1, 7) && target_parts == (1, 6) {
                relabelled_version = Some((text.clone(), "1.6".to_string()));
                warnings.push(format!(
                    "source PDF {text} placed in a PDF 1.6 target: relabelled as 1.6"
                ));
            } else {
                return Err(placed_error(format!(
                    "a placed PDF is {text}, newer than the {target_version_text} target document: save it as {target_version_text} or older and place it again"
                )));
            }
        }
    }

    // Source page box, rotation, UserUnit and the placement matrix.
    let source_box = options.source_box.resolve(page).ok_or_else(|| {
        placed_error(format!(
            "the source page has no {} box",
            options.source_box.pdf_name()
        ))
    })?;
    let user_unit = page_user_unit(page)?;
    let source_rotate = page.rotate();
    let source_rotation = if options.apply_page_rotation {
        normalize_rotation(source_rotate).map_err(|_| {
            placed_error(format!(
                "the source page /Rotate {source_rotate} is not a multiple of 90 degrees"
            ))
        })?
    } else {
        0
    };
    let extra_rotation = normalize_rotation(options.rotate).map_err(|_| {
        placed_error(format!(
            "the placement rotation {} is not a multiple of 90 degrees",
            options.rotate
        ))
    })?;
    let rotation = (source_rotation + extra_rotation) % 360;
    let matrix = placement_matrix(source_box, user_unit, rotation, placement)?;
    let display_size = {
        let (w, h) = if rotation == 90 || rotation == 270 {
            (source_box.height(), source_box.width())
        } else {
            (source_box.width(), source_box.height())
        };
        (w * user_unit, h * user_unit)
    };
    let placed_box = box_after_matrix(&matrix, source_box);

    // Decode the page content now (loud error on an unfilterable stream).
    let decoded_page_content = source_page_content(page)?;

    // Source OCG visibility configuration.
    let ocg_config = match options.ocg {
        PlacedOcgPolicy::Flatten => SourceOcgConfig::default(),
        _ => source_ocg_config(&source)?,
    };

    let mut working = target.clone();

    // Clone the source page graph into `working`, then wire the Form
    // XObject, resources, OCGs and optional links.
    let first_oid = next_oid(&working);
    let used_ocg_names = target_ocg_names(&working);
    let mut state = ImportState {
        source: &source,
        target: &mut working,
        options,
        next_oid: first_oid,
        memo: HashMap::new(),
        in_progress: HashSet::new(),
        cloned_objects: 0,
        flatten_streams: Vec::new(),
        flattened_property_names: HashSet::new(),
        ocgs: Vec::new(),
        ocg_config,
        used_ocg_names,
        warnings: std::mem::take(&mut warnings),
        losses: LossReport::faithful(),
    };
    if options.ocg != PlacedOcgPolicy::Flatten {
        if state.ocg_config.has_auto_state {
            state.losses.push(
                "ocg-auto-state",
                "the source optional-content /AS usage state was not merged",
            );
        }
        if state.ocg_config.has_configs {
            state.losses.push(
                "ocg-configs",
                "the source optional-content /Configs were not merged",
            );
        }
    }

    // Clone the effective page resources (inherited values included).
    let resources_value = match page.resources() {
        Some(resources) => state.clone_value(resources, 0)?,
        None => Value::Dictionary(Vec::new()),
    };
    let group_value = match page.dict().get(b"Group") {
        Some(group) => Some(state.clone_value(group, 0)?),
        None => None,
    };

    // OCG flattening: rewrite the page content and every cloned nested form
    // / tiling-pattern stream; drop the Properties nulls left behind.
    let form_content = if options.ocg == PlacedOcgPolicy::Flatten {
        let names = state.flattened_property_names.clone();
        rewrite_ocg_operators(&decoded_page_content, &names)?.0
    } else {
        decoded_page_content
    };
    if options.ocg == PlacedOcgPolicy::Flatten {
        rewrite_flattened_streams(&mut state)?;
    }
    let compressed = flate(&form_content)?;

    // Build the Form XObject.
    let form_oid = state.allocate()?;
    let mut form_dict = vec![
        (Value::name(b"Type"), Value::name(b"XObject")),
        (Value::name(b"Subtype"), Value::name(b"Form")),
        (Value::name(b"FormType"), Value::Integer(1)),
        (Value::name(b"BBox"), rect_value(source_box)),
        (Value::name(b"Matrix"), matrix_value(&matrix)),
        (Value::name(b"Resources"), resources_value),
    ];
    if let Some(group) = group_value {
        form_dict.push((Value::name(b"Group"), group));
    }
    form_dict.push((Value::name(b"Filter"), Value::name(b"FlateDecode")));
    state.target.insert(Object::indirect(
        Value::Stream {
            dict: form_dict,
            bytes: compressed,
        },
        form_oid,
        0,
    ));

    // Pick a free XObject resource name on the target page and draw the form.
    let resource_name =
        pick_resource_name(state.target, target_page, options.resource_name.as_deref())?;
    set_page_resource(
        state.target,
        target_page,
        b"XObject",
        &resource_name,
        Value::Reference {
            oid: form_oid,
            gen: 0,
        },
    )?;
    let mut draw = Vec::new();
    draw.extend_from_slice(b"\nq\n");
    draw.extend_from_slice(&encode_name(&resource_name));
    draw.extend_from_slice(b" Do\nQ\n");
    append_page_content(state.target, target_page, &draw)?;

    // Merge the imported OCGs into the target /OCProperties.
    let imported_ocgs = state.ocgs.clone();
    merge_oc_properties(state.target, &imported_ocgs)?;

    // Optional link annotations and named destinations.
    let target_page_oid = page_oid(state.target, target_page)?;
    let mut links = 0usize;
    let mut named_destinations = 0usize;
    if options.links || options.named_destinations {
        let destinations = collect_source_destinations(&source);
        if destinations.has_kids {
            state.losses.push(
                "source-name-tree-kids",
                "source named destinations stored in name-tree /Kids were not read",
            );
        }
        let context = DestContext {
            destinations: &destinations,
            source_page,
            source_page_oid,
            target_page_oid,
            matrix: &matrix,
        };
        if options.links {
            links = import_links(&mut state, &context, page, target_page)?;
        }
        if options.named_destinations {
            named_destinations = import_named_destinations(&mut state, &context)?;
        }
    }

    let cloned_objects = state.cloned_objects;
    let ocgs = imported_ocgs;
    let losses = std::mem::replace(&mut state.losses, LossReport::faithful());
    let warnings = std::mem::take(&mut state.warnings);
    drop(state);
    *target = working;
    Ok(PlacedPage {
        form_oid,
        resource_name,
        matrix,
        bbox: source_box.to_array(),
        source_box,
        user_unit,
        rotation,
        source_size: (source_box.width(), source_box.height()),
        display_size,
        placed_box,
        source_version: source_version.map(|(text, _)| text),
        target_version: target_version_text,
        relabelled_version,
        cloned_objects,
        ocgs,
        links,
        named_destinations,
        losses,
        warnings,
    })
}

// --- helpers -------------------------------------------------------------

fn placed_error(message: impl Into<String>) -> Error {
    Error::Validation {
        field_name: Some("PlacedPdf".into()),
        predicate_name: None,
        message: message.into(),
    }
}

fn resolve_value<'a>(document: &'a Document, value: &'a Value) -> Option<&'a Value> {
    match value {
        Value::Reference { oid, gen } => document.object(*oid, *gen).map(|object| &object.value),
        other => Some(other),
    }
}

fn entry<'a>(entries: &'a [(Value, Value)], key: &[u8]) -> Option<&'a Value> {
    entries
        .iter()
        .find(|(name, _)| matches!(name, Value::Name(name) if name == key))
        .map(|(_, value)| value)
}

fn number_value(document: &Document, value: &Value) -> Option<f64> {
    match resolve_value(document, value)? {
        Value::Integer(number) => Some(*number as f64),
        Value::Real(number) => Some(*number),
        _ => None,
    }
}

fn checked_rect(rect: Rect, what: &str) -> Result<Rect> {
    let rect = Rect::new(rect.x0, rect.y0, rect.x1, rect.y1);
    if !(rect.x0.is_finite()
        && rect.y0.is_finite()
        && rect.x1.is_finite()
        && rect.y1.is_finite()
        && rect.width() > 0.0
        && rect.height() > 0.0)
    {
        return Err(placed_error(format!("the {what} has no area")));
    }
    Ok(rect)
}

fn normalize_rotation(degrees: i64) -> Result<i64> {
    let normalized = degrees.rem_euclid(360);
    if normalized % 90 != 0 {
        return Err(placed_error(format!(
            "rotation {degrees} degrees is not a multiple of 90"
        )));
    }
    Ok(normalized)
}

fn parse_version(text: &str) -> Option<(u32, u32)> {
    let text = text.trim();
    let (major, minor) = text.split_once('.')?;
    if minor.contains('.') {
        return None;
    }
    Some((major.parse().ok()?, minor.parse().ok()?))
}

fn effective_source_version(document: &Document) -> Result<Option<(String, (u32, u32))>> {
    let mut best: Option<(String, (u32, u32))> = None;
    if let Some(header) = &document.version {
        let parts = parse_version(header).ok_or_else(|| {
            placed_error(format!(
                "the source PDF header version `{header}` is not a valid major.minor version"
            ))
        })?;
        best = Some((header.clone(), parts));
    }
    if let Some(catalog) = document.catalog() {
        if let Some(value) = catalog.get(b"Version") {
            let text = match resolve_value(document, value) {
                Some(Value::Name(name)) => String::from_utf8(name.clone()).ok(),
                Some(Value::LiteralString(bytes)) | Some(Value::HexString(bytes)) => {
                    String::from_utf8(bytes.clone()).ok()
                }
                _ => None,
            };
            if let Some(text) = text {
                let parts = parse_version(&text).ok_or_else(|| {
                    placed_error(format!(
                        "the source PDF catalog /Version `{text}` is not a valid major.minor version"
                    ))
                })?;
                if best.as_ref().is_none_or(|(_, current)| parts > *current) {
                    best = Some((text, parts));
                }
            }
        }
    }
    Ok(best)
}

fn page_user_unit(page: &Page<'_>) -> Result<f64> {
    match page.dict().get(b"UserUnit") {
        None | Some(Value::Null) => Ok(1.0),
        Some(value) => {
            let number = number_value(page.document(), value)
                .ok_or_else(|| placed_error("the source page /UserUnit is not a number"))?;
            if !number.is_finite() || number <= 0.0 {
                return Err(placed_error(format!(
                    "the source page /UserUnit must be positive and finite, got {number}"
                )));
            }
            Ok(number)
        }
    }
}

/// Refuse image-only stream filters on a content stream: they cannot be
/// decoded as PDF operators and would otherwise be copied blindly (the
/// filter layer passes DCT/JPX/JBIG2 through for image XObjects).
fn check_content_filters(dict: &[(Value, Value)], what: &str) -> Result<()> {
    let names: Vec<Vec<u8>> = match entry(dict, b"Filter") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Name(name)) => vec![name.clone()],
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| match item {
                Value::Name(name) => Some(name.clone()),
                _ => None,
            })
            .collect(),
        Some(_) => Vec::new(),
    };
    for name in names {
        if matches!(
            name.as_slice(),
            b"DCTDecode" | b"DCT" | b"JPXDecode" | b"JBIG2Decode" | b"CCITTFaxDecode" | b"CCF"
        ) {
            return Err(placed_error(format!(
                "the source {what} uses the image filter {}, which is not a valid content stream filter",
                String::from_utf8_lossy(&name)
            )));
        }
    }
    Ok(())
}

/// The decoded content of a page's content streams, concatenated.
fn source_page_content(page: &Page<'_>) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    for stream in page.content_streams() {
        if let Value::Stream { dict, bytes } = stream {
            check_content_filters(dict, "page content stream")?;
            let decoded = filters::decode_stream(dict, bytes).map_err(|error| {
                placed_error(format!(
                    "the source page content stream cannot be decoded: {error}"
                ))
            })?;
            out.extend_from_slice(&decoded);
            if !decoded
                .last()
                .is_some_and(|byte| byte.is_ascii_whitespace())
            {
                out.push(b'\n');
            }
        }
    }
    Ok(out)
}

fn rect_value(rect: Rect) -> Value {
    Value::Array(rect.to_array().into_iter().map(Value::Real).collect())
}

fn matrix_value(matrix: &[f64; 6]) -> Value {
    Value::Array(matrix.iter().copied().map(Value::Real).collect())
}

fn transform_point(matrix: &[f64; 6], x: f64, y: f64) -> (f64, f64) {
    (
        matrix[0] * x + matrix[2] * y + matrix[4],
        matrix[1] * x + matrix[3] * y + matrix[5],
    )
}

fn box_after_matrix(matrix: &[f64; 6], rect: Rect) -> Rect {
    let corners = [
        transform_point(matrix, rect.x0, rect.y0),
        transform_point(matrix, rect.x1, rect.y0),
        transform_point(matrix, rect.x0, rect.y1),
        transform_point(matrix, rect.x1, rect.y1),
    ];
    let min_x = corners
        .iter()
        .map(|point| point.0)
        .fold(f64::INFINITY, f64::min);
    let min_y = corners
        .iter()
        .map(|point| point.1)
        .fold(f64::INFINITY, f64::min);
    let max_x = corners
        .iter()
        .map(|point| point.0)
        .fold(f64::NEG_INFINITY, f64::max);
    let max_y = corners
        .iter()
        .map(|point| point.1)
        .fold(f64::NEG_INFINITY, f64::max);
    Rect::new(min_x, min_y, max_x, max_y)
}

fn flate(bytes: &[u8]) -> Result<Vec<u8>> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(bytes).map_err(|error| Error::Filter {
        filter_name: Some("FlateDecode".into()),
        message: format!("cannot compress the placed page content: {error}"),
    })?;
    encoder.finish().map_err(|error| Error::Filter {
        filter_name: Some("FlateDecode".into()),
        message: format!("cannot compress the placed page content: {error}"),
    })
}

fn pick_resource_name(
    target: &Document,
    target_page: usize,
    requested: Option<&[u8]>,
) -> Result<Vec<u8>> {
    let page = target
        .page(target_page)
        .ok_or_else(|| placed_error(format!("the target document has no page {target_page}")))?;
    if let Some(name) = requested {
        if page.resource(b"XObject", name).is_some() {
            return Err(placed_error(format!(
                "the target page already has an XObject resource named `{}`",
                String::from_utf8_lossy(name)
            )));
        }
        return Ok(name.to_vec());
    }
    let mut index = 1usize;
    loop {
        let candidate = format!("Fm{index}").into_bytes();
        if page.resource(b"XObject", &candidate).is_none() {
            return Ok(candidate);
        }
        index += 1;
        if index > 1_000_000 {
            return Err(placed_error(
                "no free XObject resource name on the target page",
            ));
        }
    }
}

// --- source OCG configuration --------------------------------------------

#[derive(Clone, Debug, Default)]
struct SourceOcgConfig {
    base_on: bool,
    on: HashSet<i64>,
    off: HashSet<i64>,
    listed: HashSet<i64>,
    has_auto_state: bool,
    has_configs: bool,
}

impl SourceOcgConfig {
    fn visible(&self, oid: i64) -> bool {
        if self.off.contains(&oid) {
            false
        } else if self.on.contains(&oid) {
            true
        } else if self.listed.contains(&oid) {
            self.base_on
        } else {
            // A resource-only OCG without a catalog configuration is
            // visible by default (DesignCraft register rule).
            true
        }
    }
}

fn source_ocg_config(document: &Document) -> Result<SourceOcgConfig> {
    let mut config = SourceOcgConfig {
        base_on: true,
        ..SourceOcgConfig::default()
    };
    let Some(catalog) = document.catalog() else {
        return Ok(config);
    };
    let Some(properties_value) = catalog.get(b"OCProperties") else {
        return Ok(config);
    };
    let Some(Value::Dictionary(properties)) = resolve_value(document, properties_value) else {
        return Ok(config);
    };
    if let Some(ocgs) = entry(properties, b"OCGs") {
        if let Some(Value::Array(items)) = resolve_value(document, ocgs) {
            for item in items {
                if let Value::Reference { oid, .. } = item {
                    config.listed.insert(*oid);
                }
            }
        }
    }
    if let Some(d) = entry(properties, b"D") {
        if let Some(Value::Dictionary(config_entries)) = resolve_value(document, d) {
            if let Some(base_state) = entry(config_entries, b"BaseState") {
                if matches!(
                    resolve_value(document, base_state),
                    Some(Value::Name(name)) if name == b"OFF"
                ) {
                    config.base_on = false;
                }
            }
            if let Some(on) = entry(config_entries, b"ON") {
                if let Some(Value::Array(items)) = resolve_value(document, on) {
                    for item in items {
                        if let Value::Reference { oid, .. } = item {
                            config.on.insert(*oid);
                        }
                    }
                }
            }
            if let Some(off) = entry(config_entries, b"OFF") {
                if let Some(Value::Array(items)) = resolve_value(document, off) {
                    for item in items {
                        if let Value::Reference { oid, .. } = item {
                            config.off.insert(*oid);
                        }
                    }
                }
            }
            config.has_auto_state =
                entry(config_entries, b"AS").is_some_and(|value| !matches!(value, Value::Null));
        }
    }
    if let Some(configs) = entry(properties, b"Configs") {
        if let Some(Value::Array(items)) = resolve_value(document, configs) {
            config.has_configs = !items.is_empty();
        }
    }
    let mut both: Vec<i64> = config
        .on
        .iter()
        .filter(|oid| config.off.contains(oid))
        .copied()
        .collect();
    both.sort_unstable();
    if let Some(oid) = both.first() {
        return Err(placed_error(format!(
            "the source optional-content configuration lists group {oid} in both /ON and /OFF"
        )));
    }
    Ok(config)
}

fn target_ocg_names(document: &Document) -> HashSet<Vec<u8>> {
    let mut names = HashSet::new();
    let Some(catalog) = document.catalog() else {
        return names;
    };
    let Some(properties) = catalog
        .get(b"OCProperties")
        .and_then(|value| resolve_value(document, value))
    else {
        return names;
    };
    let Some(Value::Array(groups)) = properties
        .get(b"OCGs")
        .and_then(|value| resolve_value(document, value))
    else {
        return names;
    };
    for group in groups {
        if let Some(group) = resolve_value(document, group) {
            if let Some(name) = group
                .get(b"Name")
                .and_then(|value| resolve_value(document, value))
                .and_then(|value| value.as_bytes())
            {
                names.insert(name.to_vec());
            }
        }
    }
    names
}

// --- content rewriting and stream flattening ------------------------------

fn is_oc_bdc(operation: &Operation, property_names: &HashSet<Vec<u8>>) -> bool {
    if operation.operator != b"BDC" {
        return false;
    }
    match operation.operands.as_slice() {
        // Standard optional-content marked content: `/OC /MC0 BDC` or
        // `/OC <</OC ...>> BDC`.
        [Value::Name(tag), ..] if tag == b"OC" => true,
        // This crate's own OCG helper writes `/<resource-name> BDC`; treat a
        // single-name BDC as optional content when the name is a known OCG
        // property resource.
        [Value::Name(tag)] => property_names.contains(tag),
        _ => false,
    }
}

/// Rewrite optional-content marked-content operators (`/OC ... BDC`, and
/// the crate-helper `/<resource-name> BDC` form) to `BMC` (dropping the
/// property operand) so the content shows unconditionally. Returns the
/// rewritten bytes and the number of operators changed.
fn rewrite_ocg_operators(
    content: &[u8],
    property_names: &HashSet<Vec<u8>>,
) -> Result<(Vec<u8>, usize)> {
    let items = parse_content(content).map_err(|error| {
        placed_error(format!(
            "the placed content stream cannot be parsed to flatten optional content: {error}"
        ))
    })?;
    let mut changed = 0usize;
    let mut out_items = Vec::with_capacity(items.len());
    for item in items {
        match item {
            ContentItem::Operator(operation) if is_oc_bdc(&operation, property_names) => {
                let tag = operation
                    .operands
                    .into_iter()
                    .next()
                    .unwrap_or_else(|| Value::Name(b"OC".to_vec()));
                out_items.push(ContentItem::Operator(Operation {
                    operator: b"BMC".to_vec(),
                    operands: vec![tag],
                    position: operation.position,
                }));
                changed += 1;
            }
            other => out_items.push(other),
        }
    }
    if changed == 0 {
        return Ok((content.to_vec(), 0));
    }
    Ok((serialize_content_items(&out_items), changed))
}

fn serialize_content_items(items: &[ContentItem]) -> Vec<u8> {
    let mut out = Vec::new();
    for item in items {
        match item {
            ContentItem::Operator(operation) => {
                for operand in &operation.operands {
                    match crate::serializer::serialize(operand) {
                        Ok(bytes) => out.extend_from_slice(&bytes),
                        Err(_) => out.extend_from_slice(b"null"),
                    }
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
                    match crate::serializer::serialize(value) {
                        Ok(bytes) => out.extend_from_slice(&bytes),
                        Err(_) => out.extend_from_slice(b"null"),
                    }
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

/// Rewrite the content of every cloned Form XObject / tiling pattern stream
/// for [`PlacedOcgPolicy::Flatten`].
fn rewrite_flattened_streams(state: &mut ImportState<'_>) -> Result<()> {
    let oids = std::mem::take(&mut state.flatten_streams);
    for oid in oids {
        let stream = state
            .target
            .objects
            .get(&oid)
            .map(|object| object.value.clone());
        let Some(Value::Stream { dict, bytes }) = stream else {
            continue;
        };
        check_content_filters(&dict, "form or pattern content stream")?;
        let decoded = filters::decode_stream(&dict, &bytes).map_err(|error| {
            placed_error(format!(
                "the source form stream (object {oid}) cannot be decoded: {error}"
            ))
        })?;
        let (rewritten, changed) =
            rewrite_ocg_operators(&decoded, &state.flattened_property_names)?;
        if changed == 0 {
            continue;
        }
        let compressed = flate(&rewritten)?;
        let mut dict = dict;
        dict.retain(|(key, _)| {
            !matches!(
                key,
                Value::Name(name)
                    if name == b"Filter" || name == b"DecodeParms" || name == b"Length"
            )
        });
        dict.push((Value::name(b"Filter"), Value::name(b"FlateDecode")));
        if let Some(object) = state.target.objects.get_mut(&oid) {
            object.value = Value::Stream {
                dict,
                bytes: compressed,
            };
        }
    }
    Ok(())
}

// --- resource cloning -----------------------------------------------------

struct ImportState<'a> {
    source: &'a Document,
    target: &'a mut Document,
    options: &'a PlacedPdfOptions,
    next_oid: i64,
    /// source object number → cloned target object number; `None` marks an
    /// OCG/OCMD dropped under [`PlacedOcgPolicy::Flatten`].
    memo: HashMap<i64, Option<i64>>,
    in_progress: HashSet<i64>,
    cloned_objects: usize,
    flatten_streams: Vec<i64>,
    flattened_property_names: HashSet<Vec<u8>>,
    ocgs: Vec<PlacedOcg>,
    ocg_config: SourceOcgConfig,
    used_ocg_names: HashSet<Vec<u8>>,
    warnings: Vec<String>,
    losses: LossReport,
}

fn dict_name(document: &Document, value: &Value, key: &[u8]) -> Option<Vec<u8>> {
    match value.get(key) {
        Some(entry) => match resolve_value(document, entry) {
            Some(Value::Name(name)) => Some(name.clone()),
            _ => None,
        },
        None => None,
    }
}

fn is_form_stream_dict(dict: &[(Value, Value)]) -> bool {
    matches!(
        entry(dict, b"Subtype"),
        Some(Value::Name(name)) if name == b"Form"
    )
}

fn is_tiling_pattern_dict(dict: &[(Value, Value)]) -> bool {
    matches!(entry(dict, b"PatternType"), Some(Value::Integer(1)))
}

impl ImportState<'_> {
    fn allocate(&mut self) -> Result<i64> {
        if self.cloned_objects >= self.options.max_objects {
            return Err(placed_error(format!(
                "placing the page needs more than the {} cloned objects allowed by max_objects",
                self.options.max_objects
            )));
        }
        let oid = self.next_oid;
        self.next_oid += 1;
        self.cloned_objects += 1;
        Ok(oid)
    }

    fn clone_value(&mut self, value: &Value, depth: usize) -> Result<Value> {
        if depth > self.options.max_depth {
            return Err(placed_error(format!(
                "the source PDF resource graph exceeds the recursion depth limit of {}",
                self.options.max_depth
            )));
        }
        match value {
            Value::Reference { oid, gen } => self.clone_reference(*oid, *gen, depth),
            Value::Array(items) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    out.push(self.clone_value(item, depth + 1)?);
                }
                Ok(Value::Array(out))
            }
            Value::Dictionary(entries) => {
                Ok(Value::Dictionary(self.clone_entries(entries, depth + 1)?))
            }
            Value::Stream { dict, bytes } => {
                let entries: Vec<(Value, Value)> = dict
                    .iter()
                    .filter(|(key, _)| !matches!(key, Value::Name(name) if name == b"Length"))
                    .cloned()
                    .collect();
                let dict = self.clone_entries(&entries, depth + 1)?;
                if is_form_stream_dict(&dict) || is_tiling_pattern_dict(&dict) {
                    check_content_filters(&dict, "form or pattern content stream")?;
                    filters::decode_stream(&dict, bytes).map_err(|error| {
                        placed_error(format!(
                            "the source content stream cannot be decoded: {error}"
                        ))
                    })?;
                }
                Ok(Value::Stream {
                    dict,
                    bytes: bytes.clone(),
                })
            }
            other => Ok(other.clone()),
        }
    }

    fn clone_entries(
        &mut self,
        entries: &[(Value, Value)],
        depth: usize,
    ) -> Result<Vec<(Value, Value)>> {
        let mut out = Vec::with_capacity(entries.len());
        for (key, value) in entries {
            let cloned_key = self.clone_value(key, depth)?;
            let mut cloned_value = self.clone_value(value, depth)?;
            if self.options.ocg == PlacedOcgPolicy::Flatten
                && matches!(&cloned_key, Value::Name(name) if name == b"Properties")
            {
                self.record_flattened_properties(value);
                self.prune_property_nulls(&mut cloned_value);
                if self.property_dict_is_empty(&cloned_value) {
                    continue;
                }
            }
            out.push((cloned_key, cloned_value));
        }
        Ok(out)
    }

    /// Remember the resource names of OCG/OCMD entries in a `/Properties`
    /// dictionary before flattening drops them, so single-name marked
    /// content written by this crate's OCG helper (`/OC1 BDC`) can be
    /// flattened alongside the standard `/OC /OC1 BDC` form.
    fn record_flattened_properties(&mut self, properties: &Value) {
        let source = self.source;
        let Some(properties) = resolve_value(source, properties) else {
            return;
        };
        let Value::Dictionary(entries) = properties else {
            return;
        };
        for (key, value) in entries {
            let Value::Name(name) = key else {
                continue;
            };
            let kind = resolve_value(source, value)
                .and_then(|resolved| dict_name(source, resolved, b"Type"));
            if matches!(kind.as_deref(), Some(b"OCG") | Some(b"OCMD")) {
                self.flattened_property_names.insert(name.clone());
            }
        }
    }

    fn property_dict_is_empty(&self, value: &Value) -> bool {
        match value {
            Value::Dictionary(entries) => entries.is_empty(),
            Value::Reference { oid, .. } => matches!(
                self.target.objects.get(oid).map(|object| &object.value),
                Some(Value::Dictionary(entries)) if entries.is_empty()
            ),
            _ => false,
        }
    }

    fn prune_property_nulls(&mut self, value: &mut Value) {
        match value {
            Value::Dictionary(entries) => {
                entries.retain(|(_, item)| !matches!(item, Value::Null));
            }
            Value::Reference { oid, .. } => {
                if let Some(object) = self.target.objects.get_mut(oid) {
                    if let Value::Dictionary(entries) = &mut object.value {
                        entries.retain(|(_, item)| !matches!(item, Value::Null));
                    }
                }
            }
            _ => {}
        }
    }

    fn clone_reference(&mut self, oid: i64, gen: i64, depth: usize) -> Result<Value> {
        if let Some(mapped) = self.memo.get(&oid) {
            if self.in_progress.contains(&oid) {
                return Err(placed_error(format!(
                    "the source PDF contains a recursive object reference cycle at object {oid}"
                )));
            }
            return Ok(match mapped {
                Some(new_oid) => Value::Reference {
                    oid: *new_oid,
                    gen: 0,
                },
                None => Value::Null,
            });
        }
        if depth > self.options.max_depth {
            return Err(placed_error(format!(
                "the source PDF resource graph exceeds the recursion depth limit of {} at object {oid}",
                self.options.max_depth
            )));
        }
        let source = self.source;
        let Some(object) = source.object(oid, gen) else {
            return Err(placed_error(format!(
                "source object {oid} {gen} R is referenced by the placed page but missing from the source PDF"
            )));
        };
        let kind = dict_name(source, &object.value, b"Type");
        let kind = kind.as_deref();
        if self.options.ocg == PlacedOcgPolicy::Flatten
            && matches!(kind, Some(b"OCG") | Some(b"OCMD"))
        {
            self.memo.insert(oid, None);
            return Ok(Value::Null);
        }
        if kind == Some(b"OCG".as_slice()) {
            return self.clone_ocg(oid, &object.value, depth);
        }
        let new_oid = self.allocate()?;
        self.memo.insert(oid, Some(new_oid));
        self.in_progress.insert(oid);
        let cloned = self.clone_value(&object.value, depth + 1);
        self.in_progress.remove(&oid);
        let cloned = cloned?;
        if let Value::Stream { dict, .. } = &cloned {
            if is_form_stream_dict(dict) || is_tiling_pattern_dict(dict) {
                // A Form XObject or tiling pattern stream is content and must
                // decode: an illegal filter is a loud error, not a corrupt
                // placed page.
                if let Value::Stream { dict, bytes } = &cloned {
                    check_content_filters(dict, "form or pattern content stream")?;
                    filters::decode_stream(dict, bytes).map_err(|error| {
                        placed_error(format!(
                            "the source form stream (object {oid}) cannot be decoded: {error}"
                        ))
                    })?;
                }
                if self.options.ocg == PlacedOcgPolicy::Flatten {
                    self.flatten_streams.push(new_oid);
                }
            }
        }
        self.target.insert(Object::indirect(cloned, new_oid, 0));
        Ok(Value::Reference {
            oid: new_oid,
            gen: 0,
        })
    }

    fn clone_ocg(&mut self, source_oid: i64, source_value: &Value, depth: usize) -> Result<Value> {
        let source = self.source;
        let new_oid = self.allocate()?;
        self.memo.insert(source_oid, Some(new_oid));
        let source_name = source_value
            .get(b"Name")
            .and_then(|value| resolve_value(source, value))
            .and_then(|value| value.as_bytes())
            .map(|bytes| bytes.to_vec());
        let source_name_text = source_name
            .as_ref()
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
            .unwrap_or_default();
        let base_name = match &source_name {
            Some(bytes) if !bytes.is_empty() => bytes.clone(),
            _ => {
                let generated = format!("Placed PDF layer {source_oid}").into_bytes();
                self.warnings.push(format!(
                    "source optional-content group {source_oid} has no name; named it `{}`",
                    String::from_utf8_lossy(&generated)
                ));
                generated
            }
        };
        let (final_name, renamed) = self.unique_ocg_name(&base_name);
        let final_name_text = String::from_utf8_lossy(&final_name).into_owned();
        if renamed {
            self.warnings.push(format!(
                "source optional-content group `{source_name_text}` renamed to `{final_name_text}` to avoid a duplicate target layer name"
            ));
        }
        let mut entries = vec![
            (Value::name(b"Type"), Value::name(b"OCG")),
            (Value::name(b"Name"), Value::string(final_name.clone())),
        ];
        if let Some(intent) = source_value.get(b"Intent") {
            entries.push((Value::name(b"Intent"), self.clone_value(intent, depth + 1)?));
        }
        if let Some(usage) = source_value.get(b"Usage") {
            entries.push((Value::name(b"Usage"), self.clone_value(usage, depth + 1)?));
        }
        let visible = if self.options.ocg == PlacedOcgPolicy::Visible {
            true
        } else {
            self.ocg_config.visible(source_oid)
        };
        self.target
            .insert(Object::indirect(Value::Dictionary(entries), new_oid, 0));
        self.ocgs.push(PlacedOcg {
            source_oid,
            target_oid: new_oid,
            source_name: source_name_text,
            name: final_name_text,
            visible,
            renamed,
        });
        Ok(Value::Reference {
            oid: new_oid,
            gen: 0,
        })
    }

    fn unique_ocg_name(&mut self, base: &[u8]) -> (Vec<u8>, bool) {
        if !self.used_ocg_names.contains(base) {
            self.used_ocg_names.insert(base.to_vec());
            return (base.to_vec(), false);
        }
        let mut index = 2usize;
        loop {
            let mut candidate = base.to_vec();
            candidate.extend_from_slice(format!(" ({index})").as_bytes());
            if !self.used_ocg_names.contains(&candidate) {
                self.used_ocg_names.insert(candidate.clone());
                return (candidate, true);
            }
            index += 1;
        }
    }
}

// --- target OCG configuration merge ---------------------------------------

fn read_array(document: &Document, entries: &[(Value, Value)], key: &[u8]) -> Vec<Value> {
    match entry(entries, key) {
        Some(Value::Array(items)) => items.clone(),
        Some(Value::Reference { oid, gen }) => match document.object(*oid, *gen) {
            Some(Object {
                value: Value::Array(items),
                ..
            }) => items.clone(),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

fn merge_oc_properties(target: &mut Document, ocgs: &[PlacedOcg]) -> Result<()> {
    if ocgs.is_empty() {
        return Ok(());
    }
    let catalog_oid = catalog_oid(target)?;
    let properties_value = target
        .object(catalog_oid, 0)
        .and_then(|object| object.value.get(b"OCProperties"))
        .cloned();
    let mut properties: Vec<(Value, Value)> = match properties_value
        .as_ref()
        .and_then(|value| resolve_value(target, value))
    {
        Some(Value::Dictionary(entries)) => entries.clone(),
        _ => Vec::new(),
    };
    let mut groups = read_array(target, &properties, b"OCGs");
    let had_config = entry(&properties, b"D").is_some();
    let mut config: Vec<(Value, Value)> = entry(&properties, b"D")
        .and_then(|value| resolve_value(target, value))
        .and_then(|value| match value {
            Value::Dictionary(entries) => Some(entries.clone()),
            _ => None,
        })
        .unwrap_or_default();
    if !had_config {
        config.insert(
            0,
            (Value::name(b"Name"), Value::string(b"Placed PDF layers")),
        );
        config.insert(0, (Value::name(b"BaseState"), Value::name(b"ON")));
    }
    let mut on_items = read_array(target, &config, b"ON");
    let mut off_items = read_array(target, &config, b"OFF");
    let mut order_items = read_array(target, &config, b"Order");
    for ocg in ocgs {
        let reference = Value::Reference {
            oid: ocg.target_oid,
            gen: 0,
        };
        groups.push(reference.clone());
        order_items.push(reference.clone());
        if ocg.visible {
            on_items.push(reference.clone());
            off_items.retain(|item| item != &reference);
        } else {
            off_items.push(reference.clone());
            on_items.retain(|item| item != &reference);
        }
    }
    put(&mut config, b"ON", Value::Array(on_items));
    put(&mut config, b"OFF", Value::Array(off_items));
    put(&mut config, b"Order", Value::Array(order_items));
    put(&mut properties, b"OCGs", Value::Array(groups));
    put(&mut properties, b"D", Value::Dictionary(config));
    let catalog = catalog_entries_mut(target)?;
    put(catalog, b"OCProperties", Value::Dictionary(properties));
    Ok(())
}

// --- optional links / named destinations -----------------------------------

/// The source document's named destinations: catalog `/Dests` entries plus a
/// flat `/Names /Dests` name tree. Name-tree `/Kids` are not walked (a loss
/// is reported when named-destination import is requested).
struct SourceDestinations {
    entries: HashMap<Vec<u8>, Value>,
    has_kids: bool,
}

fn collect_source_destinations(document: &Document) -> SourceDestinations {
    let mut destinations = SourceDestinations {
        entries: HashMap::new(),
        has_kids: false,
    };
    let Some(catalog) = document.catalog() else {
        return destinations;
    };
    if let Some(dests) = catalog.get(b"Dests") {
        if let Some(Value::Dictionary(entries)) = resolve_value(document, dests) {
            for (key, value) in entries {
                if let Value::Name(name) = key {
                    destinations.entries.insert(name.clone(), value.clone());
                }
            }
        }
    }
    if let Some(names) = catalog
        .get(b"Names")
        .and_then(|value| resolve_value(document, value))
    {
        if let Some(dests_tree) = names
            .get(b"Dests")
            .and_then(|value| resolve_value(document, value))
        {
            if let Some(Value::Array(items)) = dests_tree
                .get(b"Names")
                .and_then(|value| resolve_value(document, value))
            {
                let mut iter = items.iter();
                while let Some(name) = iter.next() {
                    let Some(dest) = iter.next() else {
                        break;
                    };
                    let key = match resolve_value(document, name) {
                        Some(Value::LiteralString(bytes)) | Some(Value::HexString(bytes)) => {
                            bytes.clone()
                        }
                        _ => continue,
                    };
                    destinations.entries.insert(key, dest.clone());
                }
            }
            destinations.has_kids = dests_tree
                .get(b"Kids")
                .and_then(|value| resolve_value(document, value))
                .is_some_and(|value| matches!(value, Value::Array(items) if !items.is_empty()));
        }
    }
    destinations
}

fn resolve_destination_array(
    source: &Document,
    destinations: &SourceDestinations,
    value: &Value,
    depth: usize,
) -> std::result::Result<Vec<Value>, String> {
    if depth > 8 {
        return Err("the destination chain is too deep".into());
    }
    match resolve_value(source, value) {
        Some(Value::Array(items)) => Ok(items.clone()),
        Some(Value::Dictionary(entries)) => match entry(entries, b"D") {
            Some(inner) => resolve_destination_array(source, destinations, inner, depth + 1),
            None => Err("the destination dictionary has no /D entry".into()),
        },
        Some(Value::Name(name)) => match destinations.entries.get(name) {
            Some(target) => resolve_destination_array(source, destinations, target, depth + 1),
            None => Err(format!(
                "named destination `{}` was not found in the source PDF",
                String::from_utf8_lossy(name)
            )),
        },
        Some(Value::LiteralString(bytes)) | Some(Value::HexString(bytes)) => {
            match destinations.entries.get(bytes) {
                Some(target) => resolve_destination_array(source, destinations, target, depth + 1),
                None => Err(format!(
                    "named destination `{}` was not found in the source PDF",
                    String::from_utf8_lossy(bytes)
                )),
            }
        }
        Some(_) => Err("the destination is not an array or a name".into()),
        None => Err("the destination references a missing source object".into()),
    }
}

fn destination_placed_page(
    source: &Document,
    destinations: &SourceDestinations,
    value: &Value,
    source_page: usize,
    source_page_oid: Option<i64>,
) -> Option<Vec<Value>> {
    let items = resolve_destination_array(source, destinations, value, 0).ok()?;
    let first = items.first()?;
    let matches = match first {
        Value::Reference { oid, .. } => source_page_oid == Some(*oid),
        Value::Integer(index) => *index >= 0 && *index as usize == source_page,
        Value::Real(index) if index.fract() == 0.0 => {
            *index >= 0.0 && *index as usize == source_page
        }
        _ => false,
    };
    matches.then_some(items)
}

fn optional_number(document: &Document, value: Option<&Value>) -> Option<Option<f64>> {
    match value {
        None => Some(None),
        Some(value) => match resolve_value(document, value) {
            Some(Value::Null) => Some(None),
            Some(Value::Integer(number)) => Some(Some(*number as f64)),
            Some(Value::Real(number)) => Some(Some(*number)),
            _ => None,
        },
    }
}

struct DestContext<'a> {
    destinations: &'a SourceDestinations,
    source_page: usize,
    source_page_oid: Option<i64>,
    target_page_oid: i64,
    matrix: &'a [f64; 6],
}

fn destination_scalar(
    state: &mut ImportState<'_>,
    context: &DestContext<'_>,
    items: &[Value],
    item_index: usize,
    use_y: bool,
    what: &str,
) -> Option<Value> {
    let source = state.source;
    let matrix = context.matrix;
    let coordinate = match optional_number(source, items.get(item_index)) {
        Some(Some(number)) => number,
        _ => {
            state.losses.push(
                "destination-dropped",
                format!("{what}: destination coordinate is missing or not a number"),
            );
            return None;
        }
    };
    let axis_aligned = matrix[1] == 0.0 && matrix[2] == 0.0;
    if !axis_aligned {
        state.losses.push(
            "destination-dropped",
            format!("{what}: destination type cannot be expressed under the placed page rotation"),
        );
        return None;
    }
    let transformed = if use_y {
        matrix[3] * coordinate + matrix[5]
    } else {
        matrix[0] * coordinate + matrix[4]
    };
    Some(Value::Real(transformed))
}

/// Transform one destination that points at the placed source page into a
/// destination on the target page. Returns `None` (with a loss recorded)
/// when the destination points elsewhere or cannot be represented.
fn transform_destination(
    state: &mut ImportState<'_>,
    context: &DestContext<'_>,
    value: &Value,
    what: &str,
) -> Option<Value> {
    let source = state.source;
    let destinations = context.destinations;
    let source_page = context.source_page;
    let source_page_oid = context.source_page_oid;
    let matrix = context.matrix;
    let items = match resolve_destination_array(source, destinations, value, 0) {
        Ok(items) => items,
        Err(reason) => {
            state
                .losses
                .push("destination-dropped", format!("{what}: {reason}"));
            return None;
        }
    };
    let Some(first) = items.first() else {
        state.losses.push(
            "destination-dropped",
            format!("{what}: the destination is empty"),
        );
        return None;
    };
    let placed = match first {
        Value::Reference { oid, .. } => source_page_oid == Some(*oid),
        Value::Integer(index) => *index >= 0 && *index as usize == source_page,
        Value::Real(index) if index.fract() == 0.0 => {
            *index >= 0.0 && *index as usize == source_page
        }
        _ => false,
    };
    if !placed {
        state.losses.push(
            "destination-other-page",
            match first {
                Value::Reference { oid, .. } => format!(
                    "{what}: destination points to source page object {oid}, not the placed page, and was dropped"
                ),
                _ => format!(
                    "{what}: destination points to another source page and was dropped"
                ),
            },
        );
        return None;
    }
    let target_ref = Value::Reference {
        oid: context.target_page_oid,
        gen: 0,
    };
    let kind = match items.get(1) {
        Some(Value::Name(name)) => name.clone(),
        None => b"Fit".to_vec(),
        Some(_) => {
            state.losses.push(
                "destination-dropped",
                format!("{what}: the destination type is not a name"),
            );
            return None;
        }
    };
    match kind.as_slice() {
        b"XYZ" => {
            let left = optional_number(source, items.get(2));
            let top = optional_number(source, items.get(3));
            let axis_aligned = matrix[1] == 0.0 && matrix[2] == 0.0;
            let (new_left, new_top) = match (left, top) {
                (Some(Some(left)), Some(Some(top))) => {
                    let (x, y) = transform_point(matrix, left, top);
                    (Value::Real(x), Value::Real(y))
                }
                (Some(Some(left)), Some(None)) if axis_aligned => {
                    (Value::Real(matrix[0] * left + matrix[4]), Value::Null)
                }
                (Some(None), Some(Some(top))) if axis_aligned => {
                    (Value::Null, Value::Real(matrix[3] * top + matrix[5]))
                }
                (Some(None), Some(None)) => (Value::Null, Value::Null),
                _ => {
                    state.losses.push(
                        "destination-dropped",
                        format!("{what}: XYZ destination coordinates are not representable"),
                    );
                    return None;
                }
            };
            let zoom = items.get(4).cloned().unwrap_or(Value::Null);
            Some(Value::Array(vec![
                target_ref,
                Value::name(b"XYZ"),
                new_left,
                new_top,
                zoom,
            ]))
        }
        b"Fit" => Some(Value::Array(vec![target_ref, Value::name(b"Fit")])),
        b"FitR" => {
            let mut coords = [0.0f64; 4];
            for (slot, item) in coords.iter_mut().zip(items.iter().skip(2).take(4)) {
                match optional_number(source, Some(item)) {
                    Some(Some(number)) => *slot = number,
                    _ => {
                        state.losses.push(
                            "destination-dropped",
                            format!("{what}: FitR destination coordinates are invalid"),
                        );
                        return None;
                    }
                }
            }
            let rect = box_after_matrix(matrix, Rect::from_array(coords));
            let mut out = vec![target_ref, Value::name(b"FitR")];
            out.extend(rect.to_array().into_iter().map(Value::Real));
            Some(Value::Array(out))
        }
        b"FitH" | b"FitBH" => {
            let top = destination_scalar(state, context, &items, 2, true, what)?;
            Some(Value::Array(vec![
                target_ref,
                Value::name(kind.clone()),
                top,
            ]))
        }
        b"FitV" | b"FitBV" => {
            let left = destination_scalar(state, context, &items, 2, false, what)?;
            Some(Value::Array(vec![
                target_ref,
                Value::name(kind.clone()),
                left,
            ]))
        }
        other => {
            state.losses.push(
                "destination-dropped",
                format!(
                    "{what}: destination type `{}` is not supported",
                    String::from_utf8_lossy(other)
                ),
            );
            None
        }
    }
}

fn transform_rect_value(document: &Document, value: &Value, matrix: &[f64; 6]) -> Option<Value> {
    let rect = rect_array(document, value)?;
    let rect = box_after_matrix(matrix, Rect::from_array(rect));
    Some(rect_value(rect))
}

fn transform_quad_points(document: &Document, value: &Value, matrix: &[f64; 6]) -> Option<Value> {
    let Value::Array(items) = resolve_value(document, value)? else {
        return None;
    };
    if items.is_empty() || items.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(items.len());
    for pair in items.chunks(2) {
        let x = number_value(document, &pair[0])?;
        let y = number_value(document, &pair[1])?;
        let (x, y) = transform_point(matrix, x, y);
        out.push(Value::Real(x));
        out.push(Value::Real(y));
    }
    Some(Value::Array(out))
}

fn convert_link_action(
    state: &mut ImportState<'_>,
    context: &DestContext<'_>,
    action_value: &Value,
) -> Option<Value> {
    let source = state.source;
    let Some(action) = resolve_value(source, action_value) else {
        state.losses.push(
            "link-action-dropped",
            "a link action references a missing source object",
        );
        return None;
    };
    let Value::Dictionary(entries) = action else {
        state
            .losses
            .push("link-action-dropped", "a link action is not a dictionary");
        return None;
    };
    let kind = dict_name(source, action, b"S");
    match kind.as_deref() {
        Some(b"URI") => {
            let uri = entry(entries, b"URI")
                .and_then(|value| resolve_value(source, value))
                .and_then(|value| value.as_bytes())
                .map(|bytes| bytes.to_vec());
            let Some(bytes) = uri else {
                state.losses.push(
                    "link-action-dropped",
                    "a URI link action has no readable /URI",
                );
                return None;
            };
            let text = String::from_utf8_lossy(&bytes).into_owned();
            if !is_safe_uri(&text) {
                state.losses.push(
                    "unsafe-uri-dropped",
                    "a link URI action with an unsupported or unsafe scheme was dropped",
                );
                return None;
            }
            if entry(entries, b"Next").is_some() {
                state.losses.push(
                    "action-chain-dropped",
                    "a link action /Next chain was dropped",
                );
            }
            Some(Value::Dictionary(vec![
                (Value::name(b"S"), Value::name(b"URI")),
                (Value::name(b"URI"), Value::string(bytes)),
            ]))
        }
        Some(b"GoTo") => {
            if entry(entries, b"Next").is_some() {
                state.losses.push(
                    "action-chain-dropped",
                    "a link action /Next chain was dropped",
                );
            }
            let Some(destination) = entry(entries, b"D") else {
                state.losses.push(
                    "link-action-dropped",
                    "a GoTo link action has no /D destination",
                );
                return None;
            };
            let transformed = transform_destination(state, context, destination, "link action")?;
            Some(Value::Dictionary(vec![
                (Value::name(b"S"), Value::name(b"GoTo")),
                (Value::name(b"D"), transformed),
            ]))
        }
        other => {
            state.losses.push(
                "link-action-dropped",
                format!(
                    "a link action of type `{}` was dropped",
                    other
                        .map(|name| String::from_utf8_lossy(name).into_owned())
                        .unwrap_or_else(|| "(missing)".into())
                ),
            );
            None
        }
    }
}

fn import_links(
    state: &mut ImportState<'_>,
    context: &DestContext<'_>,
    page: &Page<'_>,
    target_page: usize,
) -> Result<usize> {
    let source = state.source;
    let matrix = context.matrix;
    let Some(annots_value) = page.dict().get(b"Annots") else {
        return Ok(0);
    };
    let Some(Value::Array(annots)) = resolve_value(source, annots_value) else {
        return Ok(0);
    };
    let mut imported = Vec::new();
    for annot in annots {
        let Some(annot_value) = resolve_value(source, annot) else {
            state.losses.push(
                "link-annotation-dropped",
                "an annotation reference is missing from the source PDF",
            );
            continue;
        };
        let Value::Dictionary(annot_entries) = annot_value else {
            continue;
        };
        if dict_name(source, annot_value, b"Subtype").as_deref() != Some(b"Link".as_slice()) {
            continue;
        }
        let Some(rect) = annot_entries
            .iter()
            .find(|(k, _)| matches!(k, Value::Name(n) if n == b"Rect"))
            .map(|(_, v)| v)
        else {
            state
                .losses
                .push("link-annotation-dropped", "a link annotation has no /Rect");
            continue;
        };
        let Some(new_rect) = transform_rect_value(source, rect, matrix) else {
            state.losses.push(
                "link-annotation-dropped",
                "a link annotation /Rect is missing or not a rectangle",
            );
            continue;
        };
        let mut new_entries = vec![
            (Value::name(b"Type"), Value::name(b"Annot")),
            (Value::name(b"Subtype"), Value::name(b"Link")),
            (Value::name(b"Rect"), new_rect),
        ];
        for key in [
            b"Border".as_slice(),
            b"C",
            b"H",
            b"BS",
            b"F",
            b"Contents",
            b"T",
            b"NM",
            b"M",
            b"AP",
        ] {
            if let Some(value) = annot_entries
                .iter()
                .find(|(k, _)| matches!(k, Value::Name(n) if n == key))
                .map(|(_, v)| v)
            {
                let cloned = state.clone_value(value, 0)?;
                new_entries.push((Value::name(key), cloned));
            }
        }
        if let Some(quad) = annot_entries
            .iter()
            .find(|(k, _)| matches!(k, Value::Name(n) if n == b"QuadPoints"))
            .map(|(_, v)| v)
        {
            if let Some(cloned) = transform_quad_points(source, quad, matrix) {
                new_entries.push((Value::name(b"QuadPoints"), cloned));
            } else {
                state.losses.push(
                    "link-quad-points-dropped",
                    "a link annotation /QuadPoints array could not be transformed",
                );
            }
        }
        let mut has_target = false;
        if let Some(action) = annot_entries
            .iter()
            .find(|(k, _)| matches!(k, Value::Name(n) if n == b"A"))
            .map(|(_, v)| v)
        {
            if let Some(new_action) = convert_link_action(state, context, action) {
                new_entries.push((Value::name(b"A"), new_action));
                has_target = true;
            }
        } else if let Some(dest) = annot_entries
            .iter()
            .find(|(k, _)| matches!(k, Value::Name(n) if n == b"Dest"))
            .map(|(_, v)| v)
        {
            if let Some(new_dest) = transform_destination(state, context, dest, "link /Dest") {
                new_entries.push((Value::name(b"Dest"), new_dest));
                has_target = true;
            }
        }
        if !has_target {
            continue;
        }
        let oid = state.allocate()?;
        state
            .target
            .insert(Object::indirect(Value::Dictionary(new_entries), oid, 0));
        imported.push(oid);
    }
    if imported.is_empty() {
        return Ok(0);
    }
    let existing: Vec<Value> = state
        .target
        .page(target_page)
        .and_then(|page| page.dict().get(b"Annots").cloned())
        .map(|value| match value {
            Value::Array(items) => items,
            Value::Reference { oid, gen } => match state.target.object(oid, gen) {
                Some(Object {
                    value: Value::Array(items),
                    ..
                }) => items.clone(),
                _ => Vec::new(),
            },
            _ => Vec::new(),
        })
        .unwrap_or_default();
    let mut annots = existing;
    for oid in &imported {
        annots.push(Value::Reference { oid: *oid, gen: 0 });
    }
    let page_entries = super::page_dict_mut(state.target, target_page)?;
    put(page_entries, b"Annots", Value::Array(annots));
    Ok(imported.len())
}

fn import_named_destinations(
    state: &mut ImportState<'_>,
    context: &DestContext<'_>,
) -> Result<usize> {
    let source = state.source;
    let destinations = context.destinations;
    let mut names: Vec<Vec<u8>> = destinations.entries.keys().cloned().collect();
    names.sort();
    let mut imported: Vec<(Vec<u8>, Value)> = Vec::new();
    for name in names {
        let Some(value) = destinations.entries.get(&name) else {
            continue;
        };
        if destination_placed_page(
            source,
            destinations,
            value,
            context.source_page,
            context.source_page_oid,
        )
        .is_none()
        {
            continue;
        }
        if let Some(dest) = transform_destination(state, context, value, "named destination") {
            imported.push((name, dest));
        }
    }
    if imported.is_empty() {
        return Ok(0);
    }

    // Read the target's existing /Names /Dests name tree (flat /Names array).
    let Some(catalog) = state.target.catalog().cloned() else {
        return Err(placed_error("the target document has no catalog"));
    };
    let mut names_dict: Vec<(Value, Value)> = catalog
        .get(b"Names")
        .and_then(|value| resolve_value(state.target, value))
        .and_then(|value| match value {
            Value::Dictionary(entries) => Some(entries.clone()),
            _ => None,
        })
        .unwrap_or_default();
    let mut dests_dict: Vec<(Value, Value)> = entry(&names_dict, b"Dests")
        .and_then(|value| resolve_value(state.target, value))
        .and_then(|value| match value {
            Value::Dictionary(entries) => Some(entries.clone()),
            _ => None,
        })
        .unwrap_or_default();
    if dests_dict
        .iter()
        .find(|(k, _)| matches!(k, Value::Name(n) if n == b"Kids"))
        .and_then(|(_, value)| resolve_value(state.target, value))
        .is_some_and(|value| matches!(value, Value::Array(items) if !items.is_empty()))
    {
        state.losses.push(
            "named-destination-tree-kids",
            "the target /Names /Dests tree has /Kids; named destinations were not merged",
        );
        return Ok(0);
    }
    let existing_items: Vec<Value> = entry(&dests_dict, b"Names")
        .and_then(|value| resolve_value(state.target, value))
        .and_then(|value| match value {
            Value::Array(items) => Some(items.clone()),
            _ => None,
        })
        .unwrap_or_default();
    struct Pair {
        key: Vec<u8>,
        value: Value,
        dest: Value,
        order: usize,
    }
    let mut pairs: Vec<Pair> = Vec::new();
    let mut iter = existing_items.iter();
    let mut order = 0usize;
    while let Some(key_value) = iter.next() {
        let Some(dest_value) = iter.next() else {
            break;
        };
        let key = match resolve_value(state.target, key_value) {
            Some(Value::LiteralString(bytes)) | Some(Value::HexString(bytes)) => bytes.clone(),
            // Keep an unreadable entry in place rather than dropping it.
            _ => Vec::new(),
        };
        pairs.push(Pair {
            key,
            value: key_value.clone(),
            dest: dest_value.clone(),
            order,
        });
        order += 1;
    }
    let mut imported_count = 0usize;
    for (name, dest) in imported {
        if pairs.iter().any(|pair| pair.key == name) {
            state.losses.push(
                "named-destination-exists",
                format!(
                    "named destination `{}` already exists in the target document and was not overwritten",
                    String::from_utf8_lossy(&name)
                ),
            );
            continue;
        }
        pairs.push(Pair {
            key: name.clone(),
            value: Value::string(name),
            dest,
            order,
        });
        order += 1;
        imported_count += 1;
    }
    pairs.sort_by(|a, b| a.key.cmp(&b.key).then(a.order.cmp(&b.order)));
    let mut items = Vec::with_capacity(pairs.len() * 2);
    for pair in pairs {
        items.push(pair.value);
        items.push(pair.dest);
    }
    put(&mut dests_dict, b"Names", Value::Array(items));
    put(&mut names_dict, b"Dests", Value::Dictionary(dests_dict));
    let catalog_entries = catalog_entries_mut(state.target)?;
    put(catalog_entries, b"Names", Value::Dictionary(names_dict));
    Ok(imported_count)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-9, "{a} != {b}");
    }

    #[test]
    fn matrix_maps_box_corners_for_each_rotation() {
        let source = Rect::new(10.0, 20.0, 110.0, 70.0);
        let m = placement_matrix(
            source,
            1.0,
            0,
            PlacedPlacement::fit(Rect::new(0.0, 0.0, 100.0, 50.0)),
        )
        .unwrap();
        let (x, y) = transform_point(&m, 10.0, 20.0);
        approx(x, 0.0);
        approx(y, 0.0);
        let (x, y) = transform_point(&m, 110.0, 70.0);
        approx(x, 100.0);
        approx(y, 50.0);

        let m = placement_matrix(
            source,
            1.0,
            90,
            PlacedPlacement::stretch(Rect::new(0.0, 0.0, 50.0, 100.0)),
        )
        .unwrap();
        // source bottom-left goes to display top-left
        let (x, y) = transform_point(&m, 10.0, 20.0);
        approx(x, 0.0);
        approx(y, 100.0);
        let (x, y) = transform_point(&m, 110.0, 20.0);
        approx(x, 0.0);
        approx(y, 0.0);
        let (x, y) = transform_point(&m, 10.0, 70.0);
        approx(x, 50.0);
        approx(y, 100.0);
    }

    #[test]
    fn natural_placement_honours_user_unit_and_rotation() {
        let source = Rect::new(0.0, 0.0, 100.0, 50.0);
        let m = placement_matrix(source, 2.0, 90, PlacedPlacement::natural(10.0, 20.0)).unwrap();
        assert_eq!(m, [0.0, -2.0, 2.0, 0.0, 10.0, 220.0]);
        let placed = box_after_matrix(&m, source);
        approx(placed.x0, 10.0);
        approx(placed.y0, 20.0);
        approx(placed.x1, 110.0);
        approx(placed.y1, 220.0);
    }

    #[test]
    fn versions_compare_and_normalize_rotations() {
        assert_eq!(parse_version("1.7"), Some((1, 7)));
        assert_eq!(parse_version("2.0"), Some((2, 0)));
        assert_eq!(parse_version("1.7.1"), None);
        assert_eq!(normalize_rotation(-90).unwrap(), 270);
        assert_eq!(normalize_rotation(450).unwrap(), 90);
        assert!(normalize_rotation(45).is_err());
    }

    #[test]
    fn ocg_flatten_rewrite_changes_only_oc_marked_content() {
        let content = b"/OC /OC1 BDC 0 0 10 10 re f EMC /Span <</MCID 0>> BDC q Q EMC";
        let (rewritten, changed) = rewrite_ocg_operators(content, &HashSet::new()).unwrap();
        assert_eq!(changed, 1);
        let text = String::from_utf8(rewritten).unwrap();
        assert!(text.contains("/OC BMC"));
        assert!(!text.contains("/OC1"));
        assert!(text.contains("/Span"));
        assert!(text.contains("BDC"));
        assert!(text.contains("MCID"));
        let (same, count) = rewrite_ocg_operators(b"0 0 m 10 10 l S", &HashSet::new()).unwrap();
        assert_eq!(count, 0);
        assert_eq!(same, b"0 0 m 10 10 l S".to_vec());
    }
}
