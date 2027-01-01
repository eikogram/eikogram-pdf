//! Printer's marks drawn around the page: crop and bleed marks,
//! registration targets, centre marks (default and Japanese styles) and
//! colour bars, in the registration colour (`/Separation /All`), plus the
//! typed page-information (slug) line drawn in the bottom band.
//!
//! Ported from DesignCraft's `crates/pdf/src/marks.rs` and
//! `crates/pdf/src/export/pipeline.rs` (mark reach and start): the layout
//! constants and mark reach rules are DesignCraft's; the base mark
//! geometry is rebuilt here from the same rules without the craft-prepress
//! dependency, and the colour bar patches are laid out by this module.
//!
//! The page-information line follows DesignCraft's `info_text`, `fitted`
//! and `ink_name` rules: the title gives way first, the page and date are
//! kept, an ellipsis marks a shortened title, the line drops from the band
//! size (7 pt) to 6 pt before shortening, and a per-plate ink name takes
//! at most 40% of the line at its right end. The text is set in the
//! standard Helvetica font (`/Helvetica` with `/WinAnsiEncoding`), so no
//! font program is embedded; its widths are the standard Helvetica AFM
//! metrics (see `prepress::text`). The line is clipped to the slug band
//! outside the trim and bleed.

use crate::error::{Error, Result};
use crate::model::{Document, Object, Value};

use super::boxes::{Bleed, Rect};
use super::inks::InkSpace;
use super::text;
use super::{append_page_content, next_oid, number, set_page_resource};

/// How long a crop mark is, and how deep the band around the page that
/// holds the marks is (points).
pub const MARK_LEN: f64 = 18.0;

/// How far the second stroke of a Japanese crop mark sits outside the
/// trim line (3 mm).
const DOUBLE_CROP_SHIFT: f64 = 3.0 * 72.0 / 25.4;

/// How far a registration mark's cross reaches from its middle.
const TARGET_ARM: f64 = MARK_LEN / 3.0 * 1.4;

/// The radius of a registration target's circle.
const TARGET_RADIUS: f64 = 3.0;

/// The side of one colour-bar patch (5 mm).
const PATCH: f64 = 5.0 * 72.0 / 25.4;

/// The grey tints of the colour bars: 10 % to 90 % black.
const GRAY_STEPS: usize = 9;

/// One point in PDF user space.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

impl Point {
    pub const fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }

    pub fn distance(self, other: Point) -> f64 {
        (self.x - other.x).hypot(self.y - other.y)
    }
}

/// One stroke of the marks.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MarkLine {
    pub from: Point,
    pub to: Point,
}

/// One registration target circle.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Circle {
    pub center: Point,
    pub radius: f64,
}

/// One colour-bar patch and the process ink it shows.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ColorBar {
    pub rect: Rect,
    /// CMYK, 0..=1.
    pub cmyk: [f32; 4],
}

/// The font size the page-information line tries first (points): the
/// band's own size, `MARK_LEN * 0.4` capped at 7 pt.
pub const INFO_SIZE: f64 = 7.0;
/// The smaller font size the page-information line drops to before it
/// shortens the title (points).
pub const SMALL_INFO: f64 = 6.0;
/// The size of an ink's name on its plate: the page information's.
pub const INK_NAME_SIZE: f64 = 7.0;
/// Between the parts of the page information.
const INFO_GAP: &str = "    ";
/// The most of the page-information line that the name of a plate's ink takes.
const INK_NAME_SHARE: f64 = 0.4;

/// The font resource name the page-information text uses.
pub const PAGE_INFO_FONT_NAME: &[u8] = b"EikogramInfo";

/// Where the page-information line fits: the bottom band, past the crop
/// marks. In page user space (y up), like the rest of the marks; subtract
/// the page origin to draw on a shifted page.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct InfoLine {
    /// The left end of the baseline.
    pub origin: Point,
    /// A font size that fits the band.
    pub size: f64,
    /// The widest the line may be before it reaches the bottom registration
    /// target (or the page middle when none is drawn).
    pub max_width: f64,
}

/// Ink the page-information line is drawn in.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum InfoInk {
    /// `/Separation /All`: prints on every plate.
    #[default]
    Registration,
    /// Contrast black in DeviceGray (`0 g`).
    Black,
    /// A process CMYK fill (`c m y k k`).
    Cmyk([f32; 4]),
}

/// Typed page-information (slug) text options: the line
/// `title    Page <label>    <date>` drawn in the bottom band outside the
/// trim and bleed, in registration or contrast ink, optionally followed by
/// a per-plate ink name in reserved room.
#[derive(Clone, Debug, PartialEq)]
pub struct PageInfo {
    /// The document title or job description: the first part to give way
    /// when the line does not fit.
    pub title: String,
    /// The page label; the line reads `Page <label>`. Empty omits the part.
    pub page_label: String,
    /// Date text, e.g. `2026-01-01 00:00 UTC` (see [`page_info_date`]);
    /// `None` omits the part.
    pub date: Option<String>,
    /// A per-plate ink name printed at the right end of the line in the
    /// reserved room.
    pub ink_name: Option<String>,
    /// Ink the text is drawn in (registration by default).
    pub ink: InfoInk,
    /// Preferred font size; `None` uses the band's own size (7 pt).
    pub font_size: Option<f64>,
    /// Width reserved for the ink name in points. Zero reserves the name's
    /// own width plus the gap. Either way the room is clamped to 40% of the
    /// line.
    pub ink_name_room: f64,
}

impl PageInfo {
    /// Page-information text with `title` and no page label, date or ink
    /// name, drawn in registration ink.
    pub fn new(title: impl Into<String>) -> Self {
        PageInfo {
            title: title.into(),
            page_label: String::new(),
            date: None,
            ink_name: None,
            ink: InfoInk::Registration,
            font_size: None,
            ink_name_room: 0.0,
        }
    }

    /// Set the page label (the line reads `Page <label>`).
    pub fn with_page_label(mut self, label: impl Into<String>) -> Self {
        self.page_label = label.into();
        self
    }

    /// Set the date text.
    pub fn with_date(mut self, date: impl Into<String>) -> Self {
        self.date = Some(date.into());
        self
    }

    /// Set the date text from Unix seconds as `YYYY-MM-DD HH:MM UTC`.
    pub fn with_timestamp(mut self, unix_seconds: i64) -> Self {
        self.date = Some(page_info_date(unix_seconds));
        self
    }

    /// Set the per-plate ink name printed at the end of the line.
    pub fn with_ink_name(mut self, name: impl Into<String>) -> Self {
        self.ink_name = Some(name.into());
        self
    }

    /// Set the ink the text is drawn in.
    pub fn with_ink(mut self, ink: InfoInk) -> Self {
        self.ink = ink;
        self
    }

    /// Set the preferred font size (points).
    pub fn with_font_size(mut self, size: f64) -> Self {
        self.font_size = Some(size);
        self
    }

    /// Set the width reserved for the ink name (points).
    pub fn with_ink_name_room(mut self, room: f64) -> Self {
        self.ink_name_room = room;
        self
    }

    /// Lay the line out for a page's mark geometry: the fitted main line,
    /// its size and baseline, and the ink name's placement when requested.
    pub fn layout(&self, geometry: &MarkGeometry) -> PageInfoLayout {
        let InfoLine {
            origin,
            size,
            max_width,
        } = geometry.info;
        let room = self.ink_name_width(max_width);
        let preferred = self
            .font_size
            .filter(|value| value.is_finite() && *value > 0.0)
            .unwrap_or(size);
        let (line, line_size) = info_text(
            &self.title,
            &self.page_label,
            self.date.as_deref(),
            preferred,
            (max_width - room).max(0.0),
        );
        let ink_name = self.ink_name.as_deref().and_then(|name| {
            let gap = text::text_width(INFO_GAP, INK_NAME_SIZE);
            let name_room = (room - gap).max(0.0);
            let name_size = if text::text_width(name, INK_NAME_SIZE) <= name_room {
                INK_NAME_SIZE
            } else {
                SMALL_INFO
            };
            let text = text::fitted(name, name_size, name_room);
            if text.is_empty() {
                return None;
            }
            Some(InkNameLayout {
                text,
                size: name_size,
                origin: Point::new(origin.x + max_width - name_room, origin.y),
            })
        });
        PageInfoLayout {
            text: line,
            size: line_size,
            origin,
            max_width,
            ink_name,
        }
    }

    /// How much of the line is reserved for a plate's ink name, clamped to
    /// 40% of the line.
    fn ink_name_width(&self, line: f64) -> f64 {
        let requested = if self.ink_name_room > 0.0 {
            self.ink_name_room
        } else {
            self.ink_name
                .as_deref()
                .map(|name| ink_name_room([name]))
                .unwrap_or(0.0)
        };
        requested.clamp(0.0, line.max(0.0) * INK_NAME_SHARE)
    }
}

/// The placed per-plate ink name at the end of the page-information line.
#[derive(Clone, Debug, PartialEq)]
pub struct InkNameLayout {
    /// The fitted ink name actually drawn.
    pub text: String,
    /// Its font size.
    pub size: f64,
    /// Its baseline origin.
    pub origin: Point,
}

/// The laid-out page-information line, in page user space.
#[derive(Clone, Debug, PartialEq)]
pub struct PageInfoLayout {
    /// The fitted main line drawn (`title    Page <label>    <date>`);
    /// empty when nothing fits.
    pub text: String,
    /// The main line's font size.
    pub size: f64,
    /// The main line's baseline origin.
    pub origin: Point,
    /// The widest the line may be (before any ink-name room).
    pub max_width: f64,
    /// The per-plate ink name placed at the end of the line.
    pub ink_name: Option<InkNameLayout>,
}

/// How crop marks are drawn. The other marks are the same in every style.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MarkStyle {
    /// One stroke on each trim line at each corner.
    #[default]
    Default,
    /// Double corner marks: each crop stroke again 3 mm further out, and a
    /// stroke across the middle of each side.
    Japanese,
}

/// Printer's marks.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Marks {
    pub crop: bool,
    pub bleed: bool,
    /// A circle with a cross in the middle of each side.
    pub registration: bool,
    /// Patches of the process inks and grey tints above the page.
    pub color_bars: bool,
    pub style: MarkStyle,
    /// Line weight in points (0.25 default); drawn at [`Marks::MIN_WEIGHT`]
    /// to [`Marks::MAX_WEIGHT`].
    pub weight: f64,
    /// Distance of the marks from the trim edge in points (6 default).
    /// Marks never start inside the bleed.
    pub offset: f64,
}

impl Marks {
    pub const NONE: Marks = Marks {
        crop: false,
        bleed: false,
        registration: false,
        color_bars: false,
        style: MarkStyle::Default,
        weight: 0.25,
        offset: 6.0,
    };
    /// Crop marks, bleed marks, registration marks and colour bars.
    pub const ALL: Marks = Marks {
        crop: true,
        bleed: true,
        registration: true,
        color_bars: true,
        ..Marks::NONE
    };
    pub const MIN_WEIGHT: f64 = 0.05;
    pub const MAX_WEIGHT: f64 = 6.0;

    /// Whether any mark is on.
    pub fn any(&self) -> bool {
        self.crop || self.bleed || self.registration || self.color_bars
    }

    /// The line weight the marks are drawn at, clamped to the allowed range.
    pub fn line_weight(&self) -> f64 {
        self.weight.clamp(Self::MIN_WEIGHT, Self::MAX_WEIGHT)
    }

    /// Distance from the trim edge where the marks start: the offset, but
    /// never inside the bleed (`bleed_max` is the widest bleed side).
    pub fn mark_start(&self, bleed_max: f64) -> f64 {
        self.offset.max(0.0).max(bleed_max)
    }
}

impl Default for Marks {
    fn default() -> Self {
        Self::NONE
    }
}

/// The geometry of one page's marks, in the page's user space.
#[derive(Clone, Debug, PartialEq)]
pub struct MarkGeometry {
    pub lines: Vec<MarkLine>,
    pub circles: Vec<Circle>,
    pub bars: Vec<ColorBar>,
    pub weight: f64,
    /// How far the marks reach from the trim edge (mark start plus one
    /// mark length), zero when no mark is on.
    pub reach: f64,
    /// Whether the colour bars were shortened to fit the page width.
    pub shortened: bool,
    /// Where the page-information line fits in the bottom band. With no
    /// marks on, `max_width` is zero and no line is laid out.
    pub info: InfoLine,
}

/// Distances from a trim edge to the sheet edge that the bleed, the slug
/// and the marks need (top, bottom, left, right; points). Marks need the
/// same on every side: past the widest bleed.
pub fn print_margins(marks: &Marks, bleed: Bleed, slug: Bleed) -> Bleed {
    let bleed = bleed.non_negative();
    let slug = slug.non_negative();
    let reach = if marks.any() {
        marks.mark_start(bleed.max()) + MARK_LEN
    } else {
        0.0
    };
    Bleed {
        top: reach.max(bleed.top).max(slug.top),
        bottom: reach.max(bleed.bottom).max(slug.bottom),
        left: reach.max(bleed.left).max(slug.left),
        right: reach.max(bleed.right).max(slug.right),
    }
}

/// Whether a side `side` is long enough for a registration mark or
/// centre stroke in its middle.
fn side_fits(side: f64, weight: f64) -> bool {
    side >= 2.0 * TARGET_ARM + weight
}

/// Two strokes at each corner of `at`, on the lines of its sides, running
/// outward for `len` from `gap` past `trim`.
fn corner_strokes(trim: Rect, at: Rect, gap: f64, len: f64) -> Vec<MarkLine> {
    let mut out = Vec::with_capacity(8);
    let mut line = |ax: f64, ay: f64, bx: f64, by: f64| {
        out.push(MarkLine {
            from: Point::new(ax, ay),
            to: Point::new(bx, by),
        });
    };
    for (edge, sign) in [(trim.x0, -1.0), (trim.x1, 1.0)] {
        for y in [at.y0, at.y1] {
            line(edge + sign * gap, y, edge + sign * (gap + len), y);
        }
    }
    for (edge, sign) in [(trim.y0, -1.0), (trim.y1, 1.0)] {
        for x in [at.x0, at.x1] {
            line(x, edge + sign * gap, x, edge + sign * (gap + len));
        }
    }
    out
}

/// A stroke across the middle of each side of `trim`, in the band of the
/// marks: top, bottom, left, right.
fn centre_strokes(trim: Rect, gap: f64) -> [MarkLine; 4] {
    let (cx, cy) = trim.center();
    [
        MarkLine {
            from: Point::new(cx, trim.y1 + gap),
            to: Point::new(cx, trim.y1 + gap + MARK_LEN),
        },
        MarkLine {
            from: Point::new(cx, trim.y0 - gap),
            to: Point::new(cx, trim.y0 - gap - MARK_LEN),
        },
        MarkLine {
            from: Point::new(trim.x0 - gap, cy),
            to: Point::new(trim.x0 - gap - MARK_LEN, cy),
        },
        MarkLine {
            from: Point::new(trim.x1 + gap, cy),
            to: Point::new(trim.x1 + gap + MARK_LEN, cy),
        },
    ]
}

/// The process-ink colour-bar patches: cyan, magenta, yellow, black and
/// the three two-ink overprints.
fn process_patches() -> [[f32; 4]; 7] {
    [
        [1.0, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
        [0.0, 0.0, 0.0, 1.0],
        [1.0, 1.0, 0.0, 0.0],
        [1.0, 0.0, 1.0, 0.0],
        [0.0, 1.0, 1.0, 0.0],
    ]
}

/// Lay the colour bars out in the mark band above the page: the process
/// patches from the left trim edge, the grey tints right-aligned to the
/// right trim edge, keeping `clear` of the page's middle when a
/// registration target or centre stroke sits there.
fn color_bars(trim: Rect, gap: f64, clear: f64) -> (Vec<ColorBar>, bool) {
    let mut bars = Vec::new();
    let (cx, _) = trim.center();
    let y0 = trim.y1 + gap;
    let y1 = y0 + PATCH;
    let mut x = trim.x0;
    for cmyk in process_patches() {
        if x + PATCH > cx - clear {
            break;
        }
        bars.push(ColorBar {
            rect: Rect::new(x, y0, x + PATCH, y1),
            cmyk,
        });
        x += PATCH;
    }
    let process_count = bars.len();
    let room = ((trim.x1 - (cx + clear)) / PATCH).floor().max(0.0) as usize;
    let steps = room.min(GRAY_STEPS);
    let start = trim.x1 - PATCH * steps as f64;
    for step in 0..steps {
        let patch_x = start + PATCH * step as f64;
        bars.push(ColorBar {
            rect: Rect::new(patch_x, y0, patch_x + PATCH, y1),
            cmyk: [0.0, 0.0, 0.0, (step + 1) as f32 / 10.0],
        });
    }
    let shortened = process_count < 7 || steps < GRAY_STEPS;
    (bars, shortened)
}

/// The marks that `marks` draws around a page whose trim is `trim` and
/// whose bleed amounts are `bleed`, in the page's user space.
pub fn mark_geometry(trim: Rect, bleed: Bleed, marks: &Marks) -> MarkGeometry {
    let weight = marks.line_weight();
    let bleed = bleed.non_negative();
    if !marks.any() {
        return MarkGeometry {
            lines: Vec::new(),
            circles: Vec::new(),
            bars: Vec::new(),
            weight,
            reach: 0.0,
            shortened: false,
            info: InfoLine {
                origin: Point::new(trim.x0 + MARK_LEN, trim.y0 - MARK_LEN / 2.0),
                size: INFO_SIZE,
                max_width: 0.0,
            },
        };
    }
    let gap = marks.mark_start(bleed.max());
    let d = gap + MARK_LEN / 2.0;
    let (cx, cy) = trim.center();
    // Top, bottom, left, right.
    let fits = [
        side_fits(trim.width(), weight),
        side_fits(trim.width(), weight),
        side_fits(trim.height(), weight),
        side_fits(trim.height(), weight),
    ];
    let middles = [
        Point::new(cx, trim.y1 + d),
        Point::new(cx, trim.y0 - d),
        Point::new(trim.x0 - d, cy),
        Point::new(trim.x1 + d, cy),
    ];
    let mut lines: Vec<MarkLine> = Vec::new();
    if marks.crop {
        lines.extend(corner_strokes(trim, trim, gap, MARK_LEN));
    }
    if marks.bleed && !bleed.is_zero() {
        let bleed_rect = trim.outset(bleed.top, bleed.bottom, bleed.left, bleed.right);
        lines.extend(corner_strokes(trim, bleed_rect, gap, MARK_LEN / 2.0));
    }
    let double = marks.crop && marks.style == MarkStyle::Japanese;
    if double {
        let shifted = trim.inflate(DOUBLE_CROP_SHIFT);
        lines.extend(corner_strokes(trim, shifted, gap, MARK_LEN));
        for (stroke, fits) in centre_strokes(trim, gap).into_iter().zip(fits) {
            if fits {
                lines.push(stroke);
            }
        }
    }
    let mut circles = Vec::new();
    if marks.registration {
        for (middle, fits) in middles.iter().zip(fits) {
            if !fits {
                continue;
            }
            let c = *middle;
            circles.push(Circle {
                center: c,
                radius: TARGET_RADIUS,
            });
            lines.push(MarkLine {
                from: Point::new(c.x - TARGET_ARM, c.y),
                to: Point::new(c.x + TARGET_ARM, c.y),
            });
            lines.push(MarkLine {
                from: Point::new(c.x, c.y - TARGET_ARM),
                to: Point::new(c.x, c.y + TARGET_ARM),
            });
        }
    }
    let clear = if marks.registration {
        TARGET_ARM
    } else if double {
        weight / 2.0
    } else {
        0.0
    };
    let (bars, shortened) = if marks.color_bars {
        color_bars(trim, gap, clear)
    } else {
        (Vec::new(), false)
    };
    // The page-information line sits centred in the bottom band, starting
    // past the left crop mark. It stops short of the bottom registration
    // target (or centre stroke), or runs to the right crop mark when no
    // middle mark is drawn or the bottom side is too short for one.
    let info_size = (MARK_LEN * 0.4).min(INFO_SIZE);
    let centred = marks.registration || double;
    let info_clear = if marks.registration { TARGET_ARM } else { 0.0 };
    let mut max_width = (trim.width() / 2.0 - MARK_LEN - info_clear).max(0.0);
    if !centred || !fits[1] {
        max_width = (trim.width() - 2.0 * MARK_LEN).max(0.0);
    } else if !marks.registration {
        max_width = (max_width - weight / 2.0).max(0.0);
    }
    let info = InfoLine {
        origin: Point::new(
            trim.x0 + MARK_LEN,
            trim.y0 - gap - MARK_LEN / 2.0 - info_size * 0.35,
        ),
        size: info_size,
        max_width,
    };
    MarkGeometry {
        lines,
        circles,
        bars,
        weight,
        reach: gap + MARK_LEN,
        shortened,
        info,
    }
}

/// The name of the resource colour space the marks are drawn in.
const REGISTRATION_NAME: &[u8] = b"EikogramReg";

/// Draw `marks` around the page at `page_index` (whose trim rectangle is
/// `trim` and bleed amounts are `bleed`) by appending one content stream
/// to the page. The marks are painted in the registration colour
/// (`/Separation /All /DeviceCMYK`), so they show on every plate; the
/// colour bars are painted in their own DeviceCMYK inks.
///
/// Returns the computed geometry (also useful for previews or tests).
pub fn draw_marks(
    document: &mut Document,
    page_index: usize,
    trim: Rect,
    bleed: Bleed,
    marks: &Marks,
) -> Result<MarkGeometry> {
    let geometry = mark_geometry(trim, bleed, marks);
    if !marks.any()
        || (geometry.lines.is_empty() && geometry.circles.is_empty() && geometry.bars.is_empty())
    {
        return Ok(geometry);
    }
    let registration = InkSpace::registration().color_space_value(document)?;
    set_page_resource(
        document,
        page_index,
        b"ColorSpace",
        REGISTRATION_NAME,
        registration,
    )?;
    let mut content = String::new();
    content.push_str("q\n");
    let name = std::str::from_utf8(REGISTRATION_NAME).unwrap_or("EikogramReg");
    content.push_str(&format!("/{name} CS\n1 SCN\n"));
    if !geometry.lines.is_empty() || !geometry.circles.is_empty() {
        content.push_str(&format!("{} w\n0 J\n0 j\n10 M\n", number(geometry.weight)));
    }
    for line in &geometry.lines {
        content.push_str(&format!(
            "{} {} m {} {} l S\n",
            number(line.from.x),
            number(line.from.y),
            number(line.to.x),
            number(line.to.y)
        ));
    }
    for circle in &geometry.circles {
        // Four cubic Béziers; kappa for a circle.
        const KAPPA: f64 = 0.552_284_749_830_793_6;
        let (x, y, r) = (circle.center.x, circle.center.y, circle.radius);
        let k = r * KAPPA;
        content.push_str(&format!(
            "{} {} m\n\
             {} {} {} {} {} {} c\n\
             {} {} {} {} {} {} c\n\
             {} {} {} {} {} {} c\n\
             {} {} {} {} {} {} c\nh S\n",
            number(x + r),
            number(y),
            number(x + r),
            number(y + k),
            number(x + k),
            number(y + r),
            number(x),
            number(y + r),
            number(x - k),
            number(y + r),
            number(x - r),
            number(y + k),
            number(x - r),
            number(y),
            number(x - r),
            number(y - k),
            number(x - k),
            number(y - r),
            number(x),
            number(y - r),
            number(x + k),
            number(y - r),
            number(x + r),
            number(y - k),
            number(x + r),
            number(y),
        ));
    }
    for bar in &geometry.bars {
        let [c, m, y, k] = bar.cmyk;
        content.push_str(&format!(
            "{} {} {} {} k\n{} {} {} {} re f\n",
            number(f64::from(c)),
            number(f64::from(m)),
            number(f64::from(y)),
            number(f64::from(k)),
            number(bar.rect.x0),
            number(bar.rect.y0),
            number(bar.rect.width()),
            number(bar.rect.height())
        ));
    }
    content.push_str("Q\n");
    append_page_content(document, page_index, content.as_bytes())?;
    Ok(geometry)
}

/// The width of `text` at `size` points in Helvetica (WinAnsi widths).
pub fn text_width(text: &str, size: f64) -> f64 {
    text::text_width(text, size)
}

/// The room at the end of the page-information line for the longest of
/// the ink names `names`: `INK_NAME_SIZE` widths plus the gap between the
/// parts. A job of plates reserves this room on every page and prints each
/// plate's own name there.
pub fn ink_name_room<'a>(names: impl IntoIterator<Item = &'a str>) -> f64 {
    let widest = names
        .into_iter()
        .map(|name| text::text_width(name, INK_NAME_SIZE))
        .fold(0.0, f64::max);
    if widest > 0.0 {
        widest + text::text_width(INFO_GAP, INK_NAME_SIZE)
    } else {
        0.0
    }
}

/// The page-information line at most `max_width` wide, and its size:
/// `size`, or [`SMALL_INFO`] when that is what it takes. The page and the
/// date are what tell sheets apart, so the title gives way first.
///
/// The parts are the trimmed title, `Page <page_label>` (when the label is
/// non-empty) and the date, joined by four spaces.
pub fn info_text(
    title: &str,
    page_label: &str,
    date: Option<&str>,
    size: f64,
    max_width: f64,
) -> (String, f64) {
    let join = |parts: &[&str]| {
        parts
            .iter()
            .filter(|part| !part.is_empty())
            .copied()
            .collect::<Vec<_>>()
            .join(INFO_GAP)
    };
    let page = if page_label.is_empty() {
        String::new()
    } else {
        format!("Page {page_label}")
    };
    let end = join(&[&page, date.unwrap_or_default()]);
    let title = title.trim();
    let whole = join(&[title, &end]);
    let mut candidates = vec![size];
    if size > SMALL_INFO {
        candidates.push(SMALL_INFO);
    }
    if let Some(size) = candidates
        .into_iter()
        .find(|size| size.is_finite() && *size > 0.0 && text_width(&whole, *size) <= max_width)
    {
        return (whole, size);
    }
    let title = text::fitted(
        title,
        SMALL_INFO,
        max_width - text_width(&format!("{INFO_GAP}{end}"), SMALL_INFO),
    );
    (
        text::fitted(&join(&[&title, &end]), SMALL_INFO, max_width),
        SMALL_INFO,
    )
}

/// The page-information date for `unix_seconds`, as
/// `YYYY-MM-DD HH:MM UTC`.
pub fn page_info_date(unix_seconds: i64) -> String {
    let days = unix_seconds.div_euclid(86_400);
    let seconds_of_day = unix_seconds.rem_euclid(86_400);
    let hour = seconds_of_day / 3_600;
    let minute = (seconds_of_day % 3_600) / 60;
    // Civil date from days since 1970-01-01 (Howard Hinnant's
    // days-from-civil inverse, public-domain arithmetic).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02} UTC")
}

/// Draw the page-information line described by `info` in the bottom mark
/// band of the page at `page_index` (whose trim rectangle is `trim` and
/// bleed amounts are `bleed`). The line is laid out from the mark geometry
/// of `marks`; with no marks on, nothing is drawn.
///
/// The text is drawn in `/Helvetica` (WinAnsiEncoding; a font resource is
/// added to the page when it is not already there), clipped to the band
/// outside the trim and bleed, in registration ink (`/Separation /All`) by
/// default or in contrast ink as `info.ink` asks. Returns the laid-out
/// line.
pub fn draw_page_info(
    document: &mut Document,
    page_index: usize,
    trim: Rect,
    bleed: Bleed,
    marks: &Marks,
    info: &PageInfo,
) -> Result<PageInfoLayout> {
    let geometry = mark_geometry(trim, bleed, marks);
    let layout = info.layout(&geometry);
    if layout.text.is_empty() && layout.ink_name.is_none() {
        return Ok(layout);
    }
    if document.page(page_index).is_none() {
        return Err(Error::Serialize {
            message: format!("page {page_index} does not exist"),
        });
    }
    let font_name = std::str::from_utf8(PAGE_INFO_FONT_NAME).unwrap_or("EikogramInfo");
    let has_font = document
        .page(page_index)
        .map(|page| page.resource(b"Font", PAGE_INFO_FONT_NAME).is_some())
        .unwrap_or(false);
    if !has_font {
        let oid = next_oid(document);
        document.insert(Object::indirect(
            Value::Dictionary(vec![
                (Value::name(b"Type"), Value::name(b"Font")),
                (Value::name(b"Subtype"), Value::name(b"Type1")),
                (Value::name(b"BaseFont"), Value::name(b"Helvetica")),
                (Value::name(b"Encoding"), Value::name(b"WinAnsiEncoding")),
            ]),
            oid,
            0,
        ));
        set_page_resource(
            document,
            page_index,
            b"Font",
            PAGE_INFO_FONT_NAME,
            Value::Reference { oid, gen: 0 },
        )?;
    }
    let ink = match info.ink {
        InfoInk::Registration => {
            let has_registration = document
                .page(page_index)
                .map(|page| page.resource(b"ColorSpace", REGISTRATION_NAME).is_some())
                .unwrap_or(false);
            if !has_registration {
                let registration = InkSpace::registration().color_space_value(document)?;
                set_page_resource(
                    document,
                    page_index,
                    b"ColorSpace",
                    REGISTRATION_NAME,
                    registration,
                )?;
            }
            format!(
                "/{} cs\n1 scn\n",
                std::str::from_utf8(REGISTRATION_NAME).unwrap_or("EikogramReg")
            )
        }
        InfoInk::Black => "0 g\n".to_string(),
        InfoInk::Cmyk([c, m, y, k]) => format!(
            "{} {} {} {} k\n",
            number(f64::from(c).clamp(0.0, 1.0)),
            number(f64::from(m).clamp(0.0, 1.0)),
            number(f64::from(y).clamp(0.0, 1.0)),
            number(f64::from(k).clamp(0.0, 1.0)),
        ),
    };
    let bleed = bleed.non_negative();
    let gap = marks.mark_start(bleed.max());
    let band_x0 = trim.x0;
    let band_y0 = trim.y0 - gap - MARK_LEN;
    let band_x1 = trim.x1;
    let band_y1 = trim.y0 - gap;
    let mut content = String::new();
    content.push_str("q\n");
    content.push_str(&format!(
        "{} {} {} {} re W n\n",
        number(band_x0),
        number(band_y0),
        number((band_x1 - band_x0).max(0.0)),
        number((band_y1 - band_y0).max(0.0))
    ));
    content.push_str(&ink);
    content.push_str(&text_block(
        font_name,
        layout.size,
        layout.origin,
        &layout.text,
    ));
    if let Some(name) = &layout.ink_name {
        content.push_str(&text_block(font_name, name.size, name.origin, &name.text));
    }
    content.push_str("Q\n");
    append_page_content(document, page_index, content.as_bytes())?;
    Ok(layout)
}

fn text_block(font: &str, size: f64, origin: Point, text: &str) -> String {
    format!(
        "BT\n/{} {} Tf\n1 0 0 1 {} {} Tm\n{} Tj\nET\n",
        font,
        number(size),
        number(origin.x),
        number(origin.y),
        text::literal_string(text)
    )
}

/// Draw `marks` around the page at `page_index` and the page-information
/// line `info` in the bottom band. Returns the mark geometry (whose
/// `info` is the line's placement).
pub fn draw_marks_with_info(
    document: &mut Document,
    page_index: usize,
    trim: Rect,
    bleed: Bleed,
    marks: &Marks,
    info: &PageInfo,
) -> Result<MarkGeometry> {
    let geometry = draw_marks(document, page_index, trim, bleed, marks)?;
    draw_page_info(document, page_index, trim, bleed, marks, info)?;
    Ok(geometry)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trim() -> Rect {
        Rect::new(100.0, 100.0, 300.0, 500.0)
    }

    #[test]
    fn marks_without_flags_produce_nothing() {
        let geometry = mark_geometry(trim(), Bleed::uniform(9.0), &Marks::NONE);
        assert!(geometry.lines.is_empty());
        assert!(geometry.circles.is_empty());
        assert!(geometry.bars.is_empty());
        assert_eq!(geometry.reach, 0.0);
    }

    #[test]
    fn crop_marks_sit_at_each_corner_outside_the_bleed() {
        let marks = Marks {
            crop: true,
            ..Marks::NONE
        };
        let geometry = mark_geometry(trim(), Bleed::uniform(9.0), &marks);
        // mark start = max(offset 6, bleed 9) = 9; mark runs 9..27 past the trim edge.
        assert_eq!(geometry.lines.len(), 8);
        assert_eq!(geometry.reach, 27.0);
        for line in &geometry.lines {
            // No mark starts inside the bleed: every endpoint is at least 9 pt from the trim.
            let (p, q) = (line.from, line.to);
            let outside = |pt: Point| {
                pt.x <= 100.0 - 9.0
                    || pt.x >= 300.0 + 9.0
                    || pt.y <= 100.0 - 9.0
                    || pt.y >= 500.0 + 9.0
            };
            assert!(
                outside(p) || outside(q),
                "mark {line:?} starts inside the bleed"
            );
        }
        // Top-left corner: horizontal mark on y=500 from x=91 back to x=73.
        assert!(geometry.lines.iter().any(|line| {
            line.from == Point::new(91.0, 500.0) && line.to == Point::new(73.0, 500.0)
        }));
    }

    #[test]
    fn bleed_marks_use_the_bleed_corners_and_half_length() {
        let marks = Marks {
            bleed: true,
            ..Marks::NONE
        };
        let geometry = mark_geometry(trim(), Bleed::uniform(9.0), &marks);
        assert_eq!(geometry.lines.len(), 8);
        // Horizontal stroke on y = bleed box top (509) from x=91 to x=82.
        assert!(geometry.lines.iter().any(|line| {
            line.from == Point::new(91.0, 509.0) && line.to == Point::new(82.0, 509.0)
        }));
    }

    #[test]
    fn japanese_style_adds_double_corner_and_centre_strokes() {
        let base = Marks {
            crop: true,
            ..Marks::NONE
        };
        let jp = Marks {
            style: MarkStyle::Japanese,
            ..base
        };
        let plain = mark_geometry(trim(), Bleed::NONE, &base);
        let japanese = mark_geometry(trim(), Bleed::NONE, &jp);
        assert_eq!(plain.lines.len(), 8);
        // 8 base + 8 shifted + 4 centre strokes.
        assert_eq!(japanese.lines.len(), 20);
        let shift = DOUBLE_CROP_SHIFT;
        // The shifted corner stroke lies on the shifted corner's side line.
        assert!(
            japanese.lines.iter().any(|line| {
                line.from == Point::new(100.0 - 6.0, 500.0 + shift)
                    && line.to == Point::new(100.0 - 24.0, 500.0 + shift)
            }),
            "{:?}",
            japanese.lines
        );
        // Centre stroke of the top side.
        assert!(japanese.lines.iter().any(|line| {
            line.from == Point::new(200.0, 506.0) && line.to == Point::new(200.0, 524.0)
        }));
    }

    #[test]
    fn registration_marks_are_targets_in_the_middle_of_each_side() {
        let marks = Marks {
            registration: true,
            ..Marks::NONE
        };
        let geometry = mark_geometry(trim(), Bleed::NONE, &marks);
        assert_eq!(geometry.circles.len(), 4);
        // d = gap 6 + 18/2 = 15: top target at (200, 515).
        assert!(geometry.circles.iter().any(|circle| {
            circle.center == Point::new(200.0, 515.0) && circle.radius == TARGET_RADIUS
        }));
        // Cross arms reach TARGET_ARM in both directions.
        assert!(geometry.lines.iter().any(|line| {
            line.from == Point::new(200.0 - TARGET_ARM, 515.0)
                && line.to == Point::new(200.0 + TARGET_ARM, 515.0)
        }));
        assert!(geometry.lines.iter().any(|line| {
            line.from == Point::new(200.0, 515.0 - TARGET_ARM)
                && line.to == Point::new(200.0, 515.0 + TARGET_ARM)
        }));
    }

    #[test]
    fn registration_marks_are_left_out_on_sides_too_short() {
        let narrow = Rect::new(100.0, 100.0, 110.0, 110.0);
        let marks = Marks {
            registration: true,
            ..Marks::NONE
        };
        let geometry = mark_geometry(narrow, Bleed::NONE, &marks);
        assert!(geometry.circles.is_empty());
        assert!(geometry.lines.is_empty());
    }

    #[test]
    fn color_bars_are_process_patches_and_grey_tints() {
        let marks = Marks {
            color_bars: true,
            ..Marks::NONE
        };
        let wide = Rect::new(100.0, 100.0, 500.0, 500.0);
        let geometry = mark_geometry(wide, Bleed::NONE, &marks);
        assert_eq!(geometry.bars.len(), 16);
        let (process, grey) = geometry.bars.split_at(7);
        assert_eq!(process.len(), 7);
        assert_eq!(process[3].cmyk, [0.0, 0.0, 0.0, 1.0], "black patch");
        assert_eq!(grey.len(), 9);
        assert_eq!(grey[0].cmyk[3], 0.1);
        assert_eq!(grey[8].cmyk[3], 0.9);
        for bar in grey {
            assert_eq!(&bar.cmyk[..3], &[0.0, 0.0, 0.0]);
        }
        assert!(!geometry.shortened);
        // The bar sits in the mark band above the trim.
        for bar in &geometry.bars {
            assert!(bar.rect.y0 >= wide.y1 + 6.0);
            assert!(bar.rect.y1 <= wide.y1 + 6.0 + MARK_LEN);
        }
    }

    #[test]
    fn narrow_pages_shorten_the_color_bars() {
        let narrow = Rect::new(0.0, 0.0, 120.0, 200.0);
        let marks = Marks {
            color_bars: true,
            ..Marks::NONE
        };
        let geometry = mark_geometry(narrow, Bleed::NONE, &marks);
        assert!(geometry.shortened);
        assert!(geometry.bars.len() < 16);
        for bar in &geometry.bars {
            assert!(bar.rect.x0 >= 0.0 && bar.rect.x1 <= 120.0);
        }
    }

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
                        Value::Integer(400),
                        Value::Integer(600),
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
    fn page_information_keeps_the_page_and_the_date() {
        let title = "Annual Report";
        let date = "2026-01-01 00:00 UTC";
        let page = "3";
        let whole = format!("{title}    Page {page}    {date}");
        // Wide enough at the band's 7 pt.
        let (text, size) = info_text(title, page, Some(date), INFO_SIZE, 400.0);
        assert_eq!(text, whole);
        assert_eq!(size, INFO_SIZE);
        // Too wide at 7 pt but fits at 6 pt: the size drops, the whole line stays.
        let width_at_six = text_width(&whole, SMALL_INFO);
        let (text, size) = info_text(title, page, Some(date), INFO_SIZE, width_at_six + 0.5);
        assert_eq!(text, whole);
        assert_eq!(size, SMALL_INFO);
        // Narrower: the title gives way first, the page and the date stay whole.
        let end = format!("Page {page}    {date}");
        let max = text_width(&end, SMALL_INFO) + 20.0;
        assert!(max < width_at_six, "the whole line must not fit at {max}");
        let (text, size) = info_text(title, page, Some(date), INFO_SIZE, max);
        assert_eq!(size, SMALL_INFO);
        assert!(text.contains("Page 3"), "{text}");
        assert!(text.ends_with(date), "{text}");
        assert!(text.contains('\u{2026}'), "{text}");
        assert!(text_width(&text, SMALL_INFO) <= max);
        // A narrower line cuts the end too when even it does not fit.
        let (text, _) = info_text(title, page, Some(date), INFO_SIZE, max * 0.6);
        assert!(text.ends_with('\u{2026}'), "{text}");
        assert!(text_width(&text, SMALL_INFO) <= max * 0.6);
        // Not even one letter and the ellipsis fit: the line is empty.
        let (text, _) = info_text(title, page, Some(date), INFO_SIZE, 1.0);
        assert_eq!(text, "");
        // No date: title and page only, no trailing gap.
        let (text, _) = info_text("Title", "1", None, INFO_SIZE, 400.0);
        assert_eq!(text, "Title    Page 1");
    }

    #[test]
    fn page_info_date_formats_utc() {
        assert_eq!(page_info_date(0), "1970-01-01 00:00 UTC");
        assert_eq!(page_info_date(1_700_000_000), "2023-11-14 22:13 UTC");
        assert_eq!(page_info_date(-1), "1969-12-31 23:59 UTC");
        assert_eq!(page_info_date(1_767_225_600), "2026-01-01 00:00 UTC");
    }

    #[test]
    fn the_info_line_sits_in_the_bottom_band_past_the_crop_marks() {
        let marks = Marks {
            registration: true,
            color_bars: false,
            ..Marks::NONE
        };
        let geometry = mark_geometry(trim(), Bleed::NONE, &marks);
        let info = geometry.info;
        // Left end is one mark length in from the left trim edge.
        assert_eq!(info.origin.x, 100.0 + MARK_LEN);
        // Baseline is centred in the bottom band (gap 6 + 18 long) with a
        // 0.35 em descender allowance: 100 - 6 - 9 - 2.45.
        assert!((info.origin.y - (100.0 - 6.0 - 9.0 - INFO_SIZE * 0.35)).abs() < 1e-9);
        assert_eq!(info.size, INFO_SIZE);
        // The line stops short of the bottom registration target:
        // width/2 - MARK_LEN - TARGET_ARM.
        let expected = (300.0 - 100.0) / 2.0 - MARK_LEN - TARGET_ARM;
        assert!(
            (info.max_width - expected).abs() < 1e-9,
            "{}",
            info.max_width
        );
        // Within the mark reach, outside the trim/bleed.
        let margins = print_margins(&marks, Bleed::NONE, Bleed::NONE);
        assert!(info.origin.y >= trim().y0 - margins.bottom);
        // No bottom centre mark (crop only, not Japanese): the line can run
        // to the right crop mark.
        let crop = Marks {
            crop: true,
            ..Marks::NONE
        };
        let geometry = mark_geometry(trim(), Bleed::NONE, &crop);
        assert_eq!(geometry.info.max_width, 200.0 - 2.0 * MARK_LEN);
        // A page too narrow for a bottom registration mark also runs wide
        // (to the right crop mark), which is zero when no line can fit.
        let narrow = Rect::new(0.0, 0.0, 10.0, 200.0);
        let geometry = mark_geometry(narrow, Bleed::NONE, &marks);
        assert_eq!(geometry.info.max_width, 0.0);
        // Japanese crop marks without registration: the line stops half a
        // line weight short of the bottom centre stroke.
        let japanese = Marks {
            crop: true,
            style: MarkStyle::Japanese,
            ..Marks::NONE
        };
        let geometry = mark_geometry(trim(), Bleed::NONE, &japanese);
        let expected = 200.0 / 2.0 - MARK_LEN - 0.25 / 2.0;
        assert!((geometry.info.max_width - expected).abs() < 1e-9);
        // With no marks there is no line to lay out.
        let geometry = mark_geometry(trim(), Bleed::uniform(9.0), &Marks::NONE);
        assert_eq!(geometry.info.max_width, 0.0);
    }

    #[test]
    fn page_info_is_drawn_with_helvetica_resources_and_clipped_to_the_band() {
        let mut document = page_document();
        let trim = Rect::new(100.0, 100.0, 700.0, 500.0);
        let marks = Marks::ALL;
        let info = PageInfo::new("Annual Report")
            .with_page_label("3")
            .with_date("2026-01-01 00:00 UTC");
        let geometry =
            draw_marks_with_info(&mut document, 0, trim, Bleed::NONE, &marks, &info).unwrap();
        let layout = info.layout(&geometry);
        assert_eq!(
            layout.text,
            "Annual Report    Page 3    2026-01-01 00:00 UTC"
        );
        assert_eq!(layout.size, INFO_SIZE);

        let bytes = crate::writer::write(&document).unwrap();
        let parsed = crate::parse(&bytes).unwrap();
        let page = parsed.page(0).unwrap();
        let font = page.resource(b"Font", PAGE_INFO_FONT_NAME).unwrap();
        assert_eq!(font.get(b"Type"), Some(&Value::name(b"Font")));
        assert_eq!(font.get(b"Subtype"), Some(&Value::name(b"Type1")));
        assert_eq!(font.get(b"BaseFont"), Some(&Value::name(b"Helvetica")));
        assert_eq!(
            font.get(b"Encoding"),
            Some(&Value::name(b"WinAnsiEncoding"))
        );
        assert!(page.resource(b"ColorSpace", REGISTRATION_NAME).is_some());

        let content = String::from_utf8(page.content_bytes().unwrap()).unwrap();
        assert!(content.contains("/EikogramInfo 7 Tf"), "{content}");
        // Clipped to the bottom band: gap 6 and a mark length of 18,
        // spanning the trim width.
        let clip = format!(
            "{} {} {} {} re W n",
            number(trim.x0),
            number(trim.y0 - 6.0 - MARK_LEN),
            number(trim.width()),
            number(MARK_LEN)
        );
        assert!(content.contains(&clip), "band clip {clip}: {content}");
        assert!(content.contains("/EikogramReg cs"), "{content}");
        assert!(content.contains("1 scn"), "{content}");
        assert!(
            content.contains("(Annual Report    Page 3    2026-01-01 00:00 UTC) Tj"),
            "{content}"
        );
        // The text matrix is the layout's baseline origin.
        let expected = format!(
            "1 0 0 1 {} {} Tm",
            number(layout.origin.x),
            number(layout.origin.y)
        );
        assert!(content.contains(&expected), "{content}");

        // Parse the appended content stream operators: the Tj operand is
        // the WinAnsi literal and the Tm sits at the info origin.
        let content_bytes = page.content_bytes().unwrap();
        let operations = crate::parse_content(&content_bytes).unwrap();
        let mut saw_text = false;
        let mut saw_tm = false;
        for item in &operations {
            let crate::ContentItem::Operator(operation) = item else {
                continue;
            };
            if operation.operator == b"Tf" {
                assert_eq!(operation.operands[0], Value::name(PAGE_INFO_FONT_NAME));
                let size = match operation.operands[1] {
                    Value::Integer(n) => n as f64,
                    Value::Real(n) => n,
                    ref other => panic!("non-number {other:?}"),
                };
                assert_eq!(size, 7.0);
            }
            if operation.operator == b"Tm" {
                let values: Vec<f64> = operation
                    .operands
                    .iter()
                    .map(|value| match value {
                        Value::Integer(n) => *n as f64,
                        Value::Real(n) => *n,
                        other => panic!("non-number {other:?}"),
                    })
                    .collect();
                assert_eq!(values[4], layout.origin.x);
                assert!((values[5] - layout.origin.y).abs() < 1e-3);
                saw_tm = true;
            }
            if operation.operator == b"Tj" {
                let expected = b"Annual Report    Page 3    2026-01-01 00:00 UTC";
                assert_eq!(operation.operands[0].as_bytes(), Some(expected.as_slice()));
                saw_text = true;
            }
        }
        assert!(saw_text && saw_tm);
        // The band is outside the trim and the bleed (trim bottom 100).
        assert!(layout.origin.y < trim.y0);
        let margins = print_margins(&marks, Bleed::NONE, Bleed::NONE);
        // The glyphs stay inside the mark band outside the trim: descender
        // below the baseline clears the band's outer edge, ascender stays
        // below the trim edge.
        assert!(layout.origin.y - layout.size * 0.25 > trim.y0 - margins.bottom);
        assert!(layout.origin.y + layout.size * 0.75 < trim.y0);
    }

    #[test]
    fn page_info_in_black_contrast_ink_skips_the_registration_resource() {
        let mut document = page_document();
        let trim = Rect::new(100.0, 100.0, 300.0, 500.0);
        let marks = Marks {
            crop: true,
            ..Marks::NONE
        };
        let info = PageInfo::new("Job 42")
            .with_page_label("1")
            .with_ink(InfoInk::Black);
        draw_page_info(&mut document, 0, trim, Bleed::NONE, &marks, &info).unwrap();
        let bytes = crate::writer::write(&document).unwrap();
        let parsed = crate::parse(&bytes).unwrap();
        let page = parsed.page(0).unwrap();
        assert!(page.resource(b"ColorSpace", REGISTRATION_NAME).is_none());
        let content = String::from_utf8(page.content_bytes().unwrap()).unwrap();
        assert!(content.contains("0 g"), "{content}");
        assert!(content.contains("(Job 42    Page 1) Tj"), "{content}");
        assert!(!content.contains("EikogramReg"), "{content}");
    }

    #[test]
    fn cmyk_info_ink_uses_process_colours() {
        let mut document = page_document();
        let trim = Rect::new(100.0, 100.0, 300.0, 500.0);
        let marks = Marks {
            crop: true,
            ..Marks::NONE
        };
        let info = PageInfo::new("Job").with_ink(InfoInk::Cmyk([0.0, 1.0, 1.0, 0.0]));
        draw_page_info(&mut document, 0, trim, Bleed::NONE, &marks, &info).unwrap();
        let content =
            String::from_utf8(document.page(0).unwrap().content_bytes().unwrap()).unwrap();
        assert!(content.contains("0 1 1 0 k"), "{content}");
    }

    #[test]
    fn an_ink_name_is_placed_in_the_reserved_room_at_the_right_end() {
        let name = "PANTONE 300 C";
        let room = ink_name_room([name]);
        assert!(room > text_width(name, INK_NAME_SIZE));
        assert_eq!(
            room,
            text_width(name, INK_NAME_SIZE) + text_width("    ", INK_NAME_SIZE)
        );
        assert_eq!(ink_name_room(std::iter::empty::<&str>()), 0.0);

        let wide = Rect::new(100.0, 100.0, 700.0, 500.0);
        let geometry = mark_geometry(wide, Bleed::NONE, &Marks::ALL);
        let info = PageInfo::new("Job")
            .with_page_label("2")
            .with_ink_name(name);
        let layout = info.layout(&geometry);
        let placed = layout.ink_name.as_ref().expect("the ink name is placed");
        assert_eq!(placed.text, name);
        assert_eq!(placed.size, INK_NAME_SIZE);
        // The main line stops before the reserved room:
        let reserved = room.min(layout.max_width * INK_NAME_SHARE);
        let gap = text_width("    ", INK_NAME_SIZE);
        let name_room = reserved - gap;
        assert!((placed.origin.x - (layout.origin.x + layout.max_width - name_room)).abs() < 1e-9);
        assert_eq!(placed.origin.y, layout.origin.y);
        assert!(!layout.text.contains(name));
        assert!(text_width(&placed.text, placed.size) <= name_room + 1e-9);
        // The room is clamped to 40% of the line when asked for more.
        let clamped = PageInfo::new("Job")
            .with_ink_name("A very very very long ink name indeed")
            .with_ink_name_room(1000.0)
            .layout(&geometry);
        assert!(clamped.ink_name.is_some());
        let clamped_name = clamped.ink_name.unwrap();
        assert!(clamped_name.origin.x >= layout.origin.x + layout.max_width * 0.6 - 1e-9);
    }

    #[test]
    fn draw_page_info_without_marks_draws_nothing() {
        let mut document = page_document();
        let before = document.objects.len();
        let info = PageInfo::new("Job").with_page_label("1");
        let layout = draw_page_info(
            &mut document,
            0,
            Rect::new(100.0, 100.0, 300.0, 500.0),
            Bleed::uniform(9.0),
            &Marks::NONE,
            &info,
        )
        .unwrap();
        assert_eq!(layout.text, "");
        assert!(layout.ink_name.is_none());
        assert_eq!(document.objects.len(), before);
        assert!(document.page(0).unwrap().content_streams().is_empty());
    }

    #[test]
    fn print_margins_cover_bleed_slug_and_marks() {
        let marks = Marks {
            crop: true,
            ..Marks::NONE
        };
        let margins = print_margins(&marks, Bleed::uniform(9.0), Bleed::NONE);
        assert_eq!(margins.top, 27.0);
        assert_eq!(margins.left, 27.0);
        let margins = print_margins(
            &marks,
            Bleed::NONE,
            Bleed {
                top: 0.0,
                bottom: 30.0,
                left: 0.0,
                right: 0.0,
            },
        );
        assert_eq!(margins.top, 24.0);
        assert_eq!(margins.bottom, 30.0);
        let margins = print_margins(&Marks::NONE, Bleed::uniform(3.0), Bleed::NONE);
        assert_eq!((margins.top, margins.left), (3.0, 3.0));
    }
}
