//! Printer's marks drawn around the page: crop and bleed marks,
//! registration targets, centre marks (default and Japanese styles) and
//! colour bars, in the registration colour (`/Separation /All`).
//!
//! Ported from DesignCraft's `crates/pdf/src/marks.rs` and
//! `crates/pdf/src/export/pipeline.rs` (mark reach and start): the layout
//! constants and mark reach rules are DesignCraft's; the base mark
//! geometry is rebuilt here from the same rules without the craft-prepress
//! dependency, and the colour bar patches are laid out by this module.

use crate::error::Result;
use crate::model::Document;

use super::boxes::{Bleed, Rect};
use super::inks::InkSpace;
use super::{append_page_content, number, set_page_resource};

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
    MarkGeometry {
        lines,
        circles,
        bars,
        weight,
        reach: gap + MARK_LEN,
        shortened,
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
