//! Ink colour spaces and gradient ink planning.
//!
//! * `/Separation` and `/DeviceN` colour spaces with exact linear tint
//!   transforms: a Separation uses a Type 2 exponential function from
//!   zero to the alternate CMYK colour; a DeviceN uses a Type 4
//!   PostScript calculator function (or a linear sample) that mixes the
//!   colorants' alternate CMYK values by their tints.
//! * Axial (`/ShadingType 2`) and radial (`/ShadingType 3`) shading
//!   dictionaries over a Type 3 stitching function of the colour stops,
//!   plus the `/PatternType 2` shading-pattern dictionary that selects a
//!   shading as a fill (`/Pattern cs /name scn`).
//! * The gradient ink planner ported from DesignCraft
//!   (`crates/pdf/src/gradient_inks.rs`): a gradient whose stops are all
//!   one spot colour (or that spot and `[Paper]`) shades as a
//!   `/Separation`; a gradient of a spot with process inks or a second
//!   spot shades as a `/DeviceN` (process colorants first, in CMYK
//!   order, then the spots); in print a process gradient to `[Paper]`
//!   shades in device colours; an overprinting gradient of fewer than
//!   four process inks is a `/DeviceN` of just those inks (nonzero
//!   overprint mode does not apply to shadings, ISO 32000-2 §8.6.7, so a
//!   DeviceCMYK shading's zero components would knock out the plates
//!   beneath).
//!
//! What the planner does not carry: colour-managed midpoints between RGB
//! and ink stops (DesignCraft converts them through its CMS; here a
//! midpoint is the average of its two tints).

use crate::error::{Error, Result};
use crate::model::{Document, Object, Value};

use super::next_oid;
use super::number;
use super::set_page_resource;

/// The four process inks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ProcessInk {
    Cyan,
    Magenta,
    Yellow,
    Black,
}

impl ProcessInk {
    pub const ALL: [ProcessInk; 4] = [
        ProcessInk::Cyan,
        ProcessInk::Magenta,
        ProcessInk::Yellow,
        ProcessInk::Black,
    ];

    /// The component index in a CMYK quadruple.
    pub fn index(self) -> usize {
        match self {
            ProcessInk::Cyan => 0,
            ProcessInk::Magenta => 1,
            ProcessInk::Yellow => 2,
            ProcessInk::Black => 3,
        }
    }

    /// The colorant name written in a DeviceN names array.
    pub fn name(self) -> &'static str {
        match self {
            ProcessInk::Cyan => "Cyan",
            ProcessInk::Magenta => "Magenta",
            ProcessInk::Yellow => "Yellow",
            ProcessInk::Black => "Black",
        }
    }
}

/// A colorant of a Separation or DeviceN colour space.
#[derive(Clone, Debug, PartialEq)]
pub enum Colorant {
    /// One of the process inks.
    Process(ProcessInk),
    /// A spot ink: its name and the alternate CMYK colour printed when
    /// the spot is not separated.
    Spot {
        name: String,
        alternate_cmyk: [f32; 4],
    },
}

impl Colorant {
    /// The colorant's name in a DeviceN names array.
    pub fn name(&self) -> &str {
        match self {
            Colorant::Process(ink) => ink.name(),
            Colorant::Spot { name, .. } => name,
        }
    }

    /// The CMYK contribution at tint 1.
    pub fn cmyk(&self) -> [f32; 4] {
        match self {
            Colorant::Process(ink) => {
                let mut out = [0.0; 4];
                out[ink.index()] = 1.0;
                out
            }
            Colorant::Spot { alternate_cmyk, .. } => *alternate_cmyk,
        }
    }
}

fn clean_tint(v: f32) -> f32 {
    if v.is_finite() {
        v.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

fn clean_cmyk(cmyk: [f32; 4]) -> [f32; 4] {
    cmyk.map(clean_tint)
}

/// An ink colour space this crate writes.
#[derive(Clone, Debug, PartialEq)]
pub enum InkSpace {
    /// `/Separation name /DeviceCMYK tintTransform`.
    Separation {
        name: String,
        alternate_cmyk: [f32; 4],
    },
    /// `/DeviceN [names] /DeviceCMYK tintTransform`.
    DeviceN {
        colorants: Vec<Colorant>,
    },
    DeviceCmyk,
    DeviceRgb,
    DeviceGray,
}

impl InkSpace {
    /// The registration colour: `/Separation /All`, printed on every plate.
    pub fn registration() -> InkSpace {
        InkSpace::Separation {
            name: "All".to_string(),
            alternate_cmyk: [1.0, 1.0, 1.0, 1.0],
        }
    }

    /// A spot ink with its alternate CMYK values.
    pub fn separation(name: impl Into<String>, alternate_cmyk: [f32; 4]) -> InkSpace {
        InkSpace::Separation {
            name: name.into(),
            alternate_cmyk: clean_cmyk(alternate_cmyk),
        }
    }

    /// A DeviceN space of the given colorants (process first, then spots,
    /// as the PDF conventions expect).
    pub fn device_n(colorants: Vec<Colorant>) -> InkSpace {
        InkSpace::DeviceN { colorants }
    }

    /// How many tint components a colour in this space has.
    pub fn components(&self) -> usize {
        match self {
            InkSpace::Separation { .. } => 1,
            InkSpace::DeviceN { colorants } => colorants.len(),
            InkSpace::DeviceCmyk => 4,
            InkSpace::DeviceRgb => 3,
            InkSpace::DeviceGray => 1,
        }
    }

    /// Whether this space can reach the process plates (the device spaces
    /// and any DeviceN with a process colorant).
    pub fn uses_process_inks(&self) -> bool {
        match self {
            InkSpace::DeviceCmyk | InkSpace::DeviceRgb | InkSpace::DeviceGray => true,
            InkSpace::Separation { name, .. } => name == "All",
            InkSpace::DeviceN { colorants } => colorants
                .iter()
                .any(|colorant| matches!(colorant, Colorant::Process(_))),
        }
    }

    /// The colour-space value for the COS model. A DeviceN space's tint
    /// transform is a Type 4 function stream, allocated in `document` and
    /// returned as a reference.
    pub fn color_space_value(&self, document: &mut Document) -> Result<Value> {
        match self {
            InkSpace::Separation {
                name,
                alternate_cmyk,
            } => Ok(Value::Array(vec![
                Value::name(b"Separation"),
                Value::name(name.as_bytes().to_vec()),
                Value::name(b"DeviceCMYK"),
                exponential_function(&[0.0; 4], &clean_cmyk(*alternate_cmyk)),
            ])),
            InkSpace::DeviceN { colorants } => {
                if colorants.is_empty() {
                    return Err(Error::Validation {
                        field_name: Some("DeviceN".into()),
                        predicate_name: None,
                        message: "a DeviceN colour space needs at least one colorant".into(),
                    });
                }
                if colorants.len() > 8 {
                    return Err(Error::Validation {
                        field_name: Some("DeviceN".into()),
                        predicate_name: None,
                        message: format!(
                            "a DeviceN colour space of {} colorants is larger than the supported eight",
                            colorants.len()
                        ),
                    });
                }
                let names = Value::Array(
                    colorants
                        .iter()
                        .map(|colorant| Value::name(colorant.name().as_bytes().to_vec()))
                        .collect(),
                );
                let program = linear_device_n_program(colorants);
                let oid = next_oid(document);
                document.insert(Object::indirect(
                    Value::Stream {
                        dict: vec![
                            (Value::name(b"FunctionType"), Value::Integer(4)),
                            (Value::name(b"Domain"), repeat_domain(colorants.len())),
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
                        ],
                        bytes: program.into_bytes(),
                    },
                    oid,
                    0,
                ));
                Ok(Value::Array(vec![
                    Value::name(b"DeviceN"),
                    names,
                    Value::name(b"DeviceCMYK"),
                    Value::Reference { oid, gen: 0 },
                ]))
            }
            InkSpace::DeviceCmyk => Ok(Value::name(b"DeviceCMYK")),
            InkSpace::DeviceRgb => Ok(Value::name(b"DeviceRGB")),
            InkSpace::DeviceGray => Ok(Value::name(b"DeviceGray")),
        }
    }
}

/// The Domain array of a function over `inputs` variables in `[0, 1]`.
fn repeat_domain(inputs: usize) -> Value {
    let mut items = Vec::with_capacity(inputs * 2);
    for _ in 0..inputs {
        items.push(Value::Real(0.0));
        items.push(Value::Real(1.0));
    }
    Value::Array(items)
}

/// A tint as a clean `f64`: six decimals, so `0.1f32` writes as `0.1`
/// rather than `0.10000000149011612`.
fn real(v: f32) -> f64 {
    (f64::from(v) * 1_000_000.0).round() / 1_000_000.0
}

/// A Type 2 exponential function from `from` to `to` over `[0, 1]`.
fn exponential_function(from: &[f32; 4], to: &[f32; 4]) -> Value {
    let outputs = from.len().max(to.len());
    let mut c0 = Vec::with_capacity(outputs);
    let mut c1 = Vec::with_capacity(outputs);
    for index in 0..outputs {
        c0.push(Value::Real(real(from.get(index).copied().unwrap_or(0.0))));
        c1.push(Value::Real(real(to.get(index).copied().unwrap_or(0.0))));
    }
    Value::Dictionary(vec![
        (Value::name(b"FunctionType"), Value::Integer(2)),
        (
            Value::name(b"Domain"),
            Value::Array(vec![Value::Real(0.0), Value::Real(1.0)]),
        ),
        (Value::name(b"C0"), Value::Array(c0)),
        (Value::name(b"C1"), Value::Array(c1)),
        (Value::name(b"N"), Value::Real(1.0)),
    ])
}

/// A Type 2 exponential function over arbitrary-length colour vectors.
fn exponential_colours(from: &[f32], to: &[f32]) -> Value {
    let outputs = from.len().max(to.len());
    let mut c0 = Vec::with_capacity(outputs);
    let mut c1 = Vec::with_capacity(outputs);
    for index in 0..outputs {
        c0.push(Value::Real(real(from.get(index).copied().unwrap_or(0.0))));
        c1.push(Value::Real(real(to.get(index).copied().unwrap_or(0.0))));
    }
    Value::Dictionary(vec![
        (Value::name(b"FunctionType"), Value::Integer(2)),
        (
            Value::name(b"Domain"),
            Value::Array(vec![Value::Real(0.0), Value::Real(1.0)]),
        ),
        (Value::name(b"C0"), Value::Array(c0)),
        (Value::name(b"C1"), Value::Array(c1)),
        (Value::name(b"N"), Value::Real(1.0)),
    ])
}

/// The Type 4 PostScript calculator program for a linear DeviceN tint
/// transform: the output channel `k` is `sum_j tint_j * colorant_j[k]`.
///
/// Inputs are pushed first at the bottom, last at the top (the PostScript
/// procedure convention); the four CMYK results end on the stack with
/// the first (cyan) at the bottom. Only `0`, `index`, `mul`, `add`,
/// `roll` and `pop` are used.
pub fn linear_device_n_program(colorants: &[Colorant]) -> String {
    let n = colorants.len();
    let mut program: Vec<String> = Vec::new();
    for channel in 0..4 {
        program.push("0".to_string());
        for (j, colorant) in colorants.iter().enumerate() {
            let coefficient = f64::from(clean_tint(colorant.cmyk()[channel]));
            if coefficient == 0.0 {
                continue;
            }
            // `channel` outputs and the accumulator are above the inputs:
            // input j sits at index (channel + n - j) from the top.
            program.push(format!("{} index", channel + n - j));
            if coefficient != 1.0 {
                program.push(format!("{} mul", number(coefficient)));
            }
            program.push("add".to_string());
        }
    }
    // Stack: t0..t_{n-1} o0 o1 o2 o3 -> roll the outputs under the inputs,
    // then drop the inputs.
    program.push(format!("{} 4 roll", n + 4));
    for _ in 0..n {
        program.push("pop".to_string());
    }
    program.join(" ")
}

/// The colour of one gradient stop, in the model the ink planner reads.
#[derive(Clone, Debug, PartialEq)]
pub enum InkColor {
    /// Process CMYK, components 0..=1.
    Cmyk([f32; 4]),
    /// Gray as black K.
    Gray(f32),
    /// RGB: not an ink colour; stops in RGB shade in device colours.
    Rgb([f32; 3]),
    /// A spot swatch with its alternate CMYK values and tint (0..=1).
    Spot {
        name: String,
        alternate_cmyk: [f32; 4],
        tint: f32,
    },
    /// `[Paper]` — zero process ink.
    Paper,
    /// `[Registration]` or no paint: cannot go into an ink shading.
    Registration,
}

/// One authored gradient stop for the ink planner.
#[derive(Clone, Debug, PartialEq)]
pub struct GradientInkStop {
    pub offset: f32,
    pub opacity: f32,
    /// The midpoint between this stop and the next (0.5 = halfway).
    pub midpoint: f32,
    pub ink: InkColor,
}

impl GradientInkStop {
    /// An opaque stop at `offset` with the default midpoint (0.5).
    pub fn new(offset: f32, ink: InkColor) -> Self {
        Self {
            offset,
            opacity: 1.0,
            midpoint: 0.5,
            ink,
        }
    }

    pub fn with_opacity(mut self, opacity: f32) -> Self {
        self.opacity = clean_tint(opacity);
        self
    }

    pub fn with_midpoint(mut self, midpoint: f32) -> Self {
        self.midpoint = midpoint;
        self
    }
}

/// One stop of the planned ink gradient, with the tint per colorant.
#[derive(Clone, Debug, PartialEq)]
pub struct InkGradientStop {
    pub offset: f32,
    /// One tint per colorant of the plan's space (or CMYK components for
    /// a device space).
    pub tints: Vec<f32>,
    pub opacity: f32,
}

/// The outcome of planning a gradient's inks.
#[derive(Clone, Debug, PartialEq)]
pub enum GradientInkPlan {
    /// Shade in this ink space with these stops.
    Inks {
        space: InkSpace,
        stops: Vec<InkGradientStop>,
    },
    /// Shade in the stops' own device colours (no spot and no overprint
    /// rule applies).
    Device,
    /// Ink shading was impossible (a stop had no inks, or DeviceN is not
    /// allowed in this output); shade in device colours and report why.
    Fallback { warning: String },
}

#[derive(Clone, Debug)]
enum StopInk {
    Process([f32; 4]),
    Spot {
        name: String,
        alternate_cmyk: [f32; 4],
        tint: f32,
    },
}

fn off_centre(midpoint: f32) -> bool {
    (midpoint.clamp(0.01, 0.99) - 0.5).abs() > 1e-3
}

fn process_inks(cmyk: [f32; 4]) -> [f32; 4] {
    clean_cmyk(cmyk)
}

/// Plan the ink space and stop tints for a gradient, following
/// DesignCraft's `ink_gradient_stops` rules.
///
/// * `overprint` — the paint overprints.
/// * `for_print` — print output (a process gradient to `[Paper]` then
///   shades in device CMYK).
/// * `rgb_only` — output is RGB only (PDF/A or an sRGB destination):
///   spots become process colour and DeviceN is refused.
pub fn plan_gradient_inks(
    stops: &[GradientInkStop],
    overprint: bool,
    for_print: bool,
    rgb_only: bool,
) -> GradientInkPlan {
    if stops.is_empty() {
        return GradientInkPlan::Device;
    }
    let overprint = overprint && !rgb_only;
    let mut inks: Vec<Option<StopInk>> = Vec::with_capacity(stops.len());
    for stop in stops {
        let ink = match &stop.ink {
            InkColor::Cmyk(cmyk) => Some(StopInk::Process(process_inks(*cmyk))),
            InkColor::Gray(k) => Some(StopInk::Process([0.0, 0.0, 0.0, clean_tint(*k)])),
            InkColor::Rgb(_) => None,
            InkColor::Paper => Some(StopInk::Process([0.0; 4])),
            InkColor::Registration => None,
            InkColor::Spot {
                name,
                alternate_cmyk,
                tint,
            } => {
                let tint = clean_tint(*tint);
                if rgb_only {
                    let mut cmyk = clean_cmyk(*alternate_cmyk);
                    let t = tint as f64;
                    for component in &mut cmyk {
                        *component = (*component as f64 * t) as f32;
                    }
                    Some(StopInk::Process(clean_cmyk(cmyk)))
                } else {
                    Some(StopInk::Spot {
                        name: name.clone(),
                        alternate_cmyk: clean_cmyk(*alternate_cmyk),
                        tint,
                    })
                }
            }
        };
        inks.push(ink);
    }
    // Plain-colour stops with no overprint keep their device colours.
    if !overprint
        && stops
            .iter()
            .all(|stop| !matches!(stop.ink, InkColor::Spot { .. }))
    {
        return GradientInkPlan::Device;
    }
    let has_spot = inks
        .iter()
        .any(|ink| matches!(ink, Some(StopInk::Spot { .. })));
    let on_paper = stops.iter().any(|stop| matches!(stop.ink, InkColor::Paper));
    if !(has_spot || overprint || (on_paper && for_print && !rgb_only)) {
        return GradientInkPlan::Device;
    }
    let Some(inks) = inks.into_iter().collect::<Option<Vec<StopInk>>>() else {
        if has_spot {
            return GradientInkPlan::Fallback {
                warning: "spot inks printed as process color (a stop has no inks)".to_string(),
            };
        }
        return GradientInkPlan::Device;
    };
    // Spots in the order the stops name them; process inks a stop sets.
    let mut spots: Vec<(String, [f32; 4])> = Vec::new();
    let mut process_used = [false; 4];
    let mut uses = |cmyk: &[f32; 4]| {
        for (used, component) in process_used.iter_mut().zip(cmyk) {
            *used |= *component > 1e-6;
        }
    };
    for ink in &inks {
        match ink {
            StopInk::Process(cmyk) => uses(cmyk),
            StopInk::Spot {
                name,
                alternate_cmyk,
                ..
            } => {
                if !spots.iter().any(|(existing, _)| existing == name) {
                    spots.push((name.clone(), *alternate_cmyk));
                }
            }
        }
    }
    let process: Vec<usize> = (0..4).filter(|index| process_used[*index]).collect();
    let space = match (spots.as_slice(), process.is_empty()) {
        // All four inks are painted either way.
        ([], false) if overprint && process.len() < 4 => {
            let colorants = process
                .iter()
                .map(|index| Colorant::Process(ProcessInk::ALL[*index]))
                .collect();
            InkSpace::DeviceN { colorants }
        }
        ([], _) => return GradientInkPlan::Device,
        ([(name, alternate_cmyk)], true) => InkSpace::Separation {
            name: name.clone(),
            alternate_cmyk: *alternate_cmyk,
        },
        _ => {
            if rgb_only {
                return GradientInkPlan::Fallback {
                    warning: "spot inks printed as process color (DeviceN isn't allowed in PDF/A)"
                        .to_string(),
                };
            }
            let mut colorants: Vec<Colorant> = process
                .iter()
                .map(|index| Colorant::Process(ProcessInk::ALL[*index]))
                .collect();
            for (name, alternate_cmyk) in &spots {
                colorants.push(Colorant::Spot {
                    name: name.clone(),
                    alternate_cmyk: *alternate_cmyk,
                });
            }
            InkSpace::DeviceN { colorants }
        }
    };
    let process_tints = |cmyk: &[f32; 4]| -> Vec<f32> {
        let mut tints = vec![0.0f32; process.len() + spots.len()];
        for (slot, index) in tints.iter_mut().zip(&process) {
            *slot = cmyk.get(*index).copied().unwrap_or(0.0);
        }
        tints
    };
    let tints: Vec<Vec<f32>> = inks
        .iter()
        .map(|ink| match ink {
            StopInk::Process(cmyk) => process_tints(cmyk),
            StopInk::Spot { name, tint, .. } => {
                let mut tints = process_tints(&[0.0; 4]);
                if let Some(slot) = spots
                    .iter()
                    .position(|(existing, _)| existing == name)
                    .and_then(|position| tints.get_mut(process.len() + position))
                {
                    *slot = *tint;
                }
                tints
            }
        })
        .collect();
    // A midpoint off centre becomes a stop of its own.
    let mut expanded: Vec<(f32, Vec<f32>, f32)> = Vec::with_capacity(tints.len() * 2);
    for (index, (stop, tint)) in stops.iter().zip(&tints).enumerate() {
        expanded.push((stop.offset, tint.clone(), stop.opacity));
        let midpoint = stop.midpoint.clamp(0.01, 0.99);
        if let (Some(next), Some(next_tint)) = (stops.get(index + 1), tints.get(index + 1)) {
            if off_centre(stop.midpoint) {
                let mid: Vec<f32> = tint
                    .iter()
                    .zip(next_tint)
                    .map(|(a, b)| (a + b) / 2.0)
                    .collect();
                expanded.push((
                    stop.offset + (next.offset - stop.offset) * midpoint,
                    mid,
                    (stop.opacity + next.opacity) / 2.0,
                ));
            }
        }
    }
    let mut planned = Vec::with_capacity(expanded.len());
    let mut last = 0.0f32;
    for (offset, tints, opacity) in expanded {
        let offset = if offset.is_finite() {
            offset.clamp(last, 1.0)
        } else {
            last
        };
        last = offset;
        planned.push(InkGradientStop {
            offset,
            tints,
            opacity: clean_tint(opacity),
        });
    }
    GradientInkPlan::Inks {
        space,
        stops: planned,
    }
}

/// A Type 3 stitching function through `stops`' colour vectors.
fn stitching_function(stops: &[InkGradientStop]) -> Option<Value> {
    if stops.is_empty() {
        return None;
    }
    if stops.len() == 1 {
        return Some(exponential_colours(&stops[0].tints, &stops[0].tints));
    }
    let mut functions = Vec::with_capacity(stops.len() - 1);
    let mut bounds = Vec::with_capacity(stops.len().saturating_sub(2));
    let mut encode = Vec::with_capacity((stops.len() - 1) * 2);
    for pair in stops.windows(2) {
        functions.push(exponential_colours(&pair[0].tints, &pair[1].tints));
        encode.push(Value::Real(0.0));
        encode.push(Value::Real(1.0));
    }
    for stop in &stops[1..stops.len() - 1] {
        bounds.push(Value::Real(real(stop.offset)));
    }
    Some(Value::Dictionary(vec![
        (Value::name(b"FunctionType"), Value::Integer(3)),
        (
            Value::name(b"Domain"),
            Value::Array(vec![Value::Real(0.0), Value::Real(1.0)]),
        ),
        (Value::name(b"Functions"), Value::Array(functions)),
        (Value::name(b"Bounds"), Value::Array(bounds)),
        (Value::name(b"Encode"), Value::Array(encode)),
    ]))
}

/// The Type 3 stitching function through `stops`' colour vectors, or a
/// single Type 2 exponential function when there is one stop. `None` when
/// `stops` is empty.
///
/// This is the function builder shared by [`axial_shading`],
/// [`radial_shading`] and [`shading_pattern`]. Bounds are the interior
/// stops' offsets; Encode maps each segment to `[0, 1]`. Stop opacity is
/// not encoded (PDF shading stops carry no alpha).
pub fn shading_function(stops: &[InkGradientStop]) -> Option<Value> {
    stitching_function(stops)
}

fn shading_result(
    shading_type: i64,
    color_space: Value,
    coords: &[f64],
    stops: &[InkGradientStop],
    extend: [bool; 2],
    field: &str,
) -> Result<Value> {
    if coords.iter().any(|value| !value.is_finite()) {
        return Err(Error::Validation {
            field_name: Some(field.into()),
            predicate_name: None,
            message: "a shading coordinate is not finite".into(),
        });
    }
    let function = stitching_function(stops).ok_or_else(|| Error::Validation {
        field_name: Some(field.into()),
        predicate_name: None,
        message: "a shading needs at least one stop".into(),
    })?;
    Ok(Value::Dictionary(vec![
        (Value::name(b"ShadingType"), Value::Integer(shading_type)),
        (Value::name(b"ColorSpace"), color_space),
        (
            Value::name(b"Coords"),
            Value::Array(coords.iter().map(|value| Value::Real(*value)).collect()),
        ),
        (Value::name(b"Function"), function),
        (
            Value::name(b"Extend"),
            Value::Array(vec![Value::Boolean(extend[0]), Value::Boolean(extend[1])]),
        ),
    ]))
}

/// Build an axial shading dictionary value (`/ShadingType 2`) in an
/// already-resolved `color_space` (a Device name, or a Separation/DeviceN
/// array whose indirect objects were allocated in `document`).
///
/// Prefer [`axial_shading`] unless the colour space has already been
/// written into a resource; this form is for callers such as the drawing
/// lowerer that build the shading without a document at hand.
pub fn axial_shading_value(
    color_space: Value,
    coords: [f64; 4],
    stops: &[InkGradientStop],
    extend: [bool; 2],
) -> Result<Value> {
    shading_result(2, color_space, &coords, stops, extend, "Shading")
}

/// Build an axial shading dictionary (`/ShadingType 2`) over `stops`, in
/// `space`: from `coords[0..2]` to `coords[2..4]`. Returns the shading
/// dictionary value; the caller places it in a Shading resource (or a
/// shading pattern) and selects it with `sh`.
///
/// Stop opacity is not encoded in the shading function (PDF shading stops
/// carry no alpha); apply it with an ExtGState.
pub fn axial_shading(
    document: &mut Document,
    space: &InkSpace,
    coords: [f64; 4],
    stops: &[InkGradientStop],
    extend: [bool; 2],
) -> Result<Value> {
    let color_space = space.color_space_value(document)?;
    axial_shading_value(color_space, coords, stops, extend)
}

/// Build a radial shading dictionary value (`/ShadingType 3`) in an
/// already-resolved `color_space`. `coords` is
/// `[x0 y0 r0 x1 y1 r1]`: the inner (start) circle and the outer (end)
/// circle of the cone. The domain parameter runs from 0 on the inner
/// circle to 1 on the outer one; `extend` pads beyond each circle's
/// colour when true.
///
/// The shading is a direct dictionary (no objects are allocated); a
/// DeviceN colour space's tint-transform stream must already exist.
pub fn radial_shading_value(
    color_space: Value,
    coords: [f64; 6],
    stops: &[InkGradientStop],
    extend: [bool; 2],
) -> Result<Value> {
    if coords[2] < 0.0 || coords[5] < 0.0 {
        return Err(Error::Validation {
            field_name: Some("Shading".into()),
            predicate_name: None,
            message: "a radial shading circle has a negative radius".into(),
        });
    }
    shading_result(3, color_space, &coords, stops, extend, "Shading")
}

/// Build a radial shading dictionary (`/ShadingType 3`) over `stops`, in
/// `space`: from the inner circle `coords[0..3]` (`x0 y0 r0`) to the
/// outer circle `coords[3..6]` (`x1 y1 r1`).
///
/// The outer circle is the one the gradient stops' end colour sits on;
/// a focal point offset from the centre is the inner circle's centre
/// with radius 0. Stop opacity is not encoded; apply it with an ExtGState.
pub fn radial_shading(
    document: &mut Document,
    space: &InkSpace,
    coords: [f64; 6],
    stops: &[InkGradientStop],
    extend: [bool; 2],
) -> Result<Value> {
    let color_space = space.color_space_value(document)?;
    radial_shading_value(color_space, coords, stops, extend)
}

/// A shading pattern dictionary (`/PatternType 2`, ISO 32000-2 §8.7.4.3)
/// over `shading`: `/Type /Pattern /PatternType 2 /Shading <shading>` and
/// the optional pattern `Matrix` `[a b c d e f]`, which maps pattern
/// space to the current user space when the pattern is selected with
/// `/Pattern cs /name scn`.
pub fn shading_pattern(shading: Value, matrix: Option<[f64; 6]>) -> Value {
    let mut entries = vec![
        (Value::name(b"Type"), Value::name(b"Pattern")),
        (Value::name(b"PatternType"), Value::Integer(2)),
        (Value::name(b"Shading"), shading),
    ];
    if let Some(matrix) = matrix {
        entries.push((
            Value::name(b"Matrix"),
            Value::Array(matrix.into_iter().map(Value::Real).collect()),
        ));
    }
    Value::Dictionary(entries)
}

/// Add `shading` as a `/PatternType 2` shading pattern named `name` in the
/// page's `/Pattern` resources, and return the pattern object number.
/// Select it for filling with `/Pattern cs /<name> scn` before the
/// painting operator.
pub fn set_page_shading_pattern(
    document: &mut Document,
    page_index: usize,
    name: &[u8],
    shading: Value,
    matrix: Option<[f64; 6]>,
) -> Result<i64> {
    if name.is_empty() {
        return Err(Error::Validation {
            field_name: Some("Pattern".into()),
            predicate_name: None,
            message: "a shading pattern resource needs a name".into(),
        });
    }
    let oid = next_oid(document);
    let pattern = shading_pattern(shading, matrix);
    document.insert(Object::indirect(pattern, oid, 0));
    set_page_resource(
        document,
        page_index,
        b"Pattern",
        name,
        Value::Reference { oid, gen: 0 },
    )?;
    Ok(oid)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A small PostScript-calculator interpreter for the operators the
    /// linear DeviceN program emits, so the generated program is checked
    /// by executing it rather than by reading its text.
    fn evaluate(program: &str, inputs: &[f64]) -> Vec<f64> {
        let mut stack: Vec<f64> = inputs.to_vec();
        for token in program.split_whitespace() {
            match token {
                "add" => {
                    let b = stack.pop().unwrap();
                    let a = stack.pop().unwrap();
                    stack.push(a + b);
                }
                "mul" => {
                    let b = stack.pop().unwrap();
                    let a = stack.pop().unwrap();
                    stack.push(a * b);
                }
                "pop" => {
                    stack.pop().unwrap();
                }
                "index" => {
                    let n = stack.pop().unwrap() as usize;
                    let value = stack[stack.len() - 1 - n];
                    stack.push(value);
                }
                "roll" => {
                    let j = stack.pop().unwrap() as i64;
                    let n = stack.pop().unwrap() as usize;
                    let len = stack.len();
                    let top: Vec<f64> = stack.drain(len - n..).collect();
                    let j = j.rem_euclid(n as i64) as usize;
                    // Positive roll moves the top j elements to the bottom.
                    let mut rotated = Vec::with_capacity(n);
                    rotated.extend_from_slice(&top[n - j..]);
                    rotated.extend_from_slice(&top[..n - j]);
                    stack.extend(rotated);
                }
                _ => stack.push(token.parse::<f64>().expect("a number")),
            }
        }
        stack
    }

    #[test]
    fn separation_colour_space_has_an_exponential_tint_transform() {
        let mut document = Document::default();
        let space = InkSpace::separation("Spot Blue", [1.0, 0.5, 0.0, 0.1]);
        let value = space.color_space_value(&mut document).unwrap();
        let Value::Array(items) = value else {
            panic!("a Separation is an array");
        };
        assert_eq!(items[0], Value::name(b"Separation"));
        assert_eq!(items[1], Value::name(b"Spot Blue"));
        assert_eq!(items[2], Value::name(b"DeviceCMYK"));
        let Value::Dictionary(function) = &items[3] else {
            panic!("tint transform is a dictionary");
        };
        let function = Value::Dictionary(function.clone());
        assert_eq!(function.get(b"FunctionType"), Some(&Value::Integer(2)));
        assert_eq!(
            function.get(b"C1"),
            Some(&Value::Array(vec![
                Value::Real(1.0),
                Value::Real(0.5),
                Value::Real(0.0),
                Value::Real(0.1)
            ]))
        );
        assert_eq!(document.objects.len(), 0, "direct dictionaries only");
    }

    #[test]
    fn registration_is_a_separation_of_all() {
        let space = InkSpace::registration();
        assert_eq!(space.components(), 1);
        assert!(space.uses_process_inks());
        let mut document = Document::default();
        let value = space.color_space_value(&mut document).unwrap();
        let Value::Array(items) = value else { panic!() };
        assert_eq!(items[1], Value::name(b"All"));
    }

    #[test]
    fn device_n_mixes_process_and_spot_colorants_exactly() {
        let colorants = vec![
            Colorant::Process(ProcessInk::Cyan),
            Colorant::Process(ProcessInk::Black),
            Colorant::Spot {
                name: "Pantone 300".into(),
                alternate_cmyk: [1.0, 0.44, 0.0, 0.0],
            },
        ];
        let space = InkSpace::device_n(colorants.clone());
        assert_eq!(space.components(), 3);
        let program = linear_device_n_program(&colorants);
        // Build a sample of tints and evaluate the calculator program.
        let tint = [0.25, 0.5, 0.75];
        let got = evaluate(&program, &tint.map(f64::from));
        let want = [
            tint[0] * 1.0 + tint[1] * 0.0 + tint[2] * 1.0,
            tint[0] * 0.0 + tint[1] * 0.0 + tint[2] * 0.44,
            0.0,
            0.0 + tint[1] * 1.0 + tint[2] * 0.0,
        ];
        assert_eq!(got.len(), 4);
        for (got, want) in got.iter().zip(want) {
            assert!((got - want).abs() < 1e-6, "{got} != {want}");
        }
    }

    #[test]
    fn device_n_colour_space_allocates_a_type_4_function_stream() {
        let mut document = Document::default();
        let space = InkSpace::device_n(vec![
            Colorant::Process(ProcessInk::Magenta),
            Colorant::Spot {
                name: "Gold".into(),
                alternate_cmyk: [0.0, 0.2, 0.8, 0.1],
            },
        ]);
        let value = space.color_space_value(&mut document).unwrap();
        let Value::Array(items) = value else { panic!() };
        assert_eq!(items[0], Value::name(b"DeviceN"));
        assert_eq!(
            items[1],
            Value::Array(vec![Value::name(b"Magenta"), Value::name(b"Gold")])
        );
        assert_eq!(items[2], Value::name(b"DeviceCMYK"));
        let Value::Reference { oid, .. } = items[3] else {
            panic!("the tint transform is a reference to a stream");
        };
        let object = document.object(oid, 0).unwrap();
        let Value::Stream { dict, bytes } = &object.value else {
            panic!("the tint transform is a stream");
        };
        let dict = Value::Dictionary(dict.clone());
        assert_eq!(dict.get(b"FunctionType"), Some(&Value::Integer(4)));
        assert_eq!(
            dict.get(b"Range"),
            Some(&Value::Array(vec![
                Value::Real(0.0),
                Value::Real(1.0),
                Value::Real(0.0),
                Value::Real(1.0),
                Value::Real(0.0),
                Value::Real(1.0),
                Value::Real(0.0),
                Value::Real(1.0),
            ]))
        );
        let text = String::from_utf8_lossy(bytes);
        assert!(text.contains("index"));
        assert!(text.contains("roll"));
        assert!(text.contains("pop"));
        // The domain has one 0..1 pair per input colorant.
        let domain = dict.get(b"Domain").unwrap();
        let Value::Array(domain) = domain else {
            panic!()
        };
        assert_eq!(domain.len(), 4);
    }

    #[test]
    fn device_n_refuses_no_colorants() {
        let mut document = Document::default();
        let space = InkSpace::device_n(vec![]);
        assert!(space.color_space_value(&mut document).is_err());
    }

    fn stop(offset: f32, ink: InkColor) -> GradientInkStop {
        GradientInkStop::new(offset, ink)
    }

    #[test]
    fn one_spot_shades_as_a_separation() {
        let stops = [
            stop(
                0.0,
                InkColor::Spot {
                    name: "Spot Red".into(),
                    alternate_cmyk: [0.0, 1.0, 1.0, 0.0],
                    tint: 1.0,
                },
            ),
            stop(1.0, InkColor::Paper),
        ];
        let plan = plan_gradient_inks(&stops, false, true, false);
        let GradientInkPlan::Inks { space, stops } = plan else {
            panic!("expected a Separation plan");
        };
        assert_eq!(
            space,
            InkSpace::Separation {
                name: "Spot Red".into(),
                alternate_cmyk: [0.0, 1.0, 1.0, 0.0]
            }
        );
        assert_eq!(stops.len(), 2);
        assert_eq!(stops[0].tints, vec![1.0]);
        assert_eq!(stops[1].tints, vec![0.0]);
    }

    #[test]
    fn spot_with_process_inks_shades_as_devicen_process_first() {
        let stops = [
            stop(
                0.0,
                InkColor::Spot {
                    name: "Spot Red".into(),
                    alternate_cmyk: [0.0, 1.0, 1.0, 0.0],
                    tint: 0.5,
                },
            ),
            stop(1.0, InkColor::Cmyk([1.0, 0.0, 0.0, 0.0])),
        ];
        let plan = plan_gradient_inks(&stops, false, true, false);
        let GradientInkPlan::Inks { space, stops } = plan else {
            panic!("expected a DeviceN plan");
        };
        let InkSpace::DeviceN { colorants } = space else {
            panic!("expected DeviceN, got {space:?}");
        };
        assert_eq!(
            colorants,
            vec![
                Colorant::Process(ProcessInk::Cyan),
                Colorant::Spot {
                    name: "Spot Red".into(),
                    alternate_cmyk: [0.0, 1.0, 1.0, 0.0],
                }
            ]
        );
        assert_eq!(stops[0].tints, vec![0.0, 0.5]);
        assert_eq!(stops[1].tints, vec![1.0, 0.0]);
    }

    #[test]
    fn overprinting_fewer_than_four_process_inks_shades_as_devicen_of_those_inks() {
        let stops = [
            stop(0.0, InkColor::Cmyk([0.0, 1.0, 0.0, 0.0])),
            stop(1.0, InkColor::Cmyk([0.0, 0.0, 1.0, 0.0])),
        ];
        let plan = plan_gradient_inks(&stops, true, true, false);
        let GradientInkPlan::Inks { space, stops } = plan else {
            panic!("expected a DeviceN plan");
        };
        assert_eq!(
            space,
            InkSpace::DeviceN {
                colorants: vec![
                    Colorant::Process(ProcessInk::Magenta),
                    Colorant::Process(ProcessInk::Yellow)
                ]
            }
        );
        assert_eq!(stops[0].tints, vec![1.0, 0.0]);
        assert_eq!(stops[1].tints, vec![0.0, 1.0]);
    }

    #[test]
    fn plain_process_gradients_stay_device() {
        let stops = [
            stop(0.0, InkColor::Cmyk([1.0, 0.0, 0.0, 0.0])),
            stop(1.0, InkColor::Cmyk([0.0, 0.0, 0.0, 1.0])),
        ];
        assert_eq!(
            plan_gradient_inks(&stops, false, true, false),
            GradientInkPlan::Device
        );
    }

    #[test]
    fn process_gradient_to_paper_in_print_shades_device_not_inks() {
        let stops = [
            stop(0.0, InkColor::Cmyk([1.0, 0.0, 0.0, 0.0])),
            stop(1.0, InkColor::Paper),
        ];
        // In print the device stops are written as CMYK; the planner has
        // no ink space to add.
        assert_eq!(
            plan_gradient_inks(&stops, false, true, false),
            GradientInkPlan::Device
        );
    }

    #[test]
    fn rgb_only_output_turns_spots_into_process_and_refuses_devicen() {
        let stops = [
            stop(
                0.0,
                InkColor::Spot {
                    name: "Spot Red".into(),
                    alternate_cmyk: [0.0, 1.0, 1.0, 0.0],
                    tint: 1.0,
                },
            ),
            stop(1.0, InkColor::Cmyk([1.0, 0.0, 0.0, 0.0])),
        ];
        let plan = plan_gradient_inks(&stops, false, true, true);
        assert_eq!(
            plan,
            GradientInkPlan::Device,
            "with RGB-only output a spot becomes process colour, so no ink space is chosen"
        );
        let stops = [
            stop(
                0.0,
                InkColor::Spot {
                    name: "Spot Red".into(),
                    alternate_cmyk: [0.0, 1.0, 1.0, 0.0],
                    tint: 1.0,
                },
            ),
            stop(1.0, InkColor::Paper),
        ];
        let plan = plan_gradient_inks(&stops, false, true, true);
        assert_eq!(
            plan,
            GradientInkPlan::Device,
            "one spot with RGB-only output prints as process, with no ink space"
        );
    }

    #[test]
    fn a_registration_stop_makes_ink_shading_fall_back_with_a_warning() {
        let stops = [
            stop(
                0.0,
                InkColor::Spot {
                    name: "Spot".into(),
                    alternate_cmyk: [0.0, 1.0, 1.0, 0.0],
                    tint: 1.0,
                },
            ),
            stop(1.0, InkColor::Registration),
        ];
        let plan = plan_gradient_inks(&stops, false, true, false);
        assert!(matches!(plan, GradientInkPlan::Fallback { .. }));
    }

    #[test]
    fn an_off_centre_midpoint_becomes_a_stop() {
        let mut first = stop(
            0.0,
            InkColor::Spot {
                name: "Spot".into(),
                alternate_cmyk: [0.0, 1.0, 0.0, 0.0],
                tint: 1.0,
            },
        );
        first.midpoint = 0.25;
        let stops = [first, stop(1.0, InkColor::Paper)];
        let plan = plan_gradient_inks(&stops, false, true, false);
        let GradientInkPlan::Inks { stops, .. } = plan else {
            panic!()
        };
        assert_eq!(stops.len(), 3);
        assert_eq!(stops[1].offset, 0.25);
        assert_eq!(stops[1].tints, vec![0.5]);
    }

    #[test]
    fn a_halfway_midpoint_adds_no_stop() {
        let stops = [
            stop(
                0.0,
                InkColor::Spot {
                    name: "Spot".into(),
                    alternate_cmyk: [0.0, 1.0, 0.0, 0.0],
                    tint: 1.0,
                },
            ),
            stop(1.0, InkColor::Paper),
        ];
        let GradientInkPlan::Inks { stops, .. } = plan_gradient_inks(&stops, false, true, false)
        else {
            panic!()
        };
        assert_eq!(stops.len(), 2);
    }

    #[test]
    fn axial_shading_stitches_its_stops() {
        let mut document = Document::default();
        let space = InkSpace::device_n(vec![
            Colorant::Process(ProcessInk::Cyan),
            Colorant::Process(ProcessInk::Magenta),
        ]);
        let stops = vec![
            InkGradientStop {
                offset: 0.0,
                tints: vec![1.0, 0.0],
                opacity: 1.0,
            },
            InkGradientStop {
                offset: 0.5,
                tints: vec![0.0, 1.0],
                opacity: 1.0,
            },
            InkGradientStop {
                offset: 1.0,
                tints: vec![0.0, 0.0],
                opacity: 1.0,
            },
        ];
        let shading = axial_shading(
            &mut document,
            &space,
            [0.0, 0.0, 100.0, 0.0],
            &stops,
            [true, true],
        )
        .unwrap();
        assert_eq!(shading.get(b"ShadingType"), Some(&Value::Integer(2)));
        assert_eq!(
            shading.get(b"Coords"),
            Some(&Value::Array(vec![
                Value::Real(0.0),
                Value::Real(0.0),
                Value::Real(100.0),
                Value::Real(0.0)
            ]))
        );
        let function = shading.get(b"Function").unwrap();
        assert_eq!(function.get(b"FunctionType"), Some(&Value::Integer(3)));
        let Some(Value::Array(functions)) = function.get(b"Functions") else {
            panic!("stitching functions");
        };
        assert_eq!(functions.len(), 2);
        assert_eq!(
            function.get(b"Bounds"),
            Some(&Value::Array(vec![Value::Real(0.5)]))
        );
        let Some(Value::Array(encode)) = function.get(b"Encode") else {
            panic!()
        };
        assert_eq!(encode.len(), 4);
    }

    #[test]
    fn axial_shading_needs_a_stop() {
        let mut document = Document::default();
        let result = axial_shading(
            &mut document,
            &InkSpace::DeviceCmyk,
            [0.0, 0.0, 1.0, 0.0],
            &[],
            [true, true],
        );
        assert!(result.is_err());
    }

    /// Evaluate a PDF Type 2 exponential function (N = 1) or a Type 3
    /// stitching function over it at parameter `t` in `[0, 1]`.
    fn evaluate_function(function: &Value, t: f64) -> Vec<f64> {
        match function.get(b"FunctionType") {
            Some(Value::Integer(2)) => {
                let numbers = |key: &[u8]| -> Vec<f64> {
                    let Some(Value::Array(items)) = function.get(key) else {
                        panic!("a Type 2 function has {key:?}");
                    };
                    items
                        .iter()
                        .map(|value| match value {
                            Value::Integer(n) => *n as f64,
                            Value::Real(n) => *n,
                            other => panic!("non-number {other:?}"),
                        })
                        .collect()
                };
                let c0 = numbers(b"C0");
                let c1 = numbers(b"C1");
                let n = match function.get(b"N") {
                    Some(Value::Integer(n)) => *n as f64,
                    Some(Value::Real(n)) => *n,
                    other => panic!("a Type 2 function has N: {other:?}"),
                };
                c0.iter()
                    .zip(&c1)
                    .map(|(a, b)| a + t.powf(n) * (b - a))
                    .collect()
            }
            Some(Value::Integer(3)) => {
                let real = |value: &Value| match value {
                    Value::Integer(n) => *n as f64,
                    Value::Real(n) => *n,
                    other => panic!("non-number {other:?}"),
                };
                let Some(Value::Array(bounds)) = function.get(b"Bounds") else {
                    panic!("a stitching function has Bounds");
                };
                let Some(Value::Array(encode)) = function.get(b"Encode") else {
                    panic!("a stitching function has Encode");
                };
                let Some(Value::Array(functions)) = function.get(b"Functions") else {
                    panic!("a stitching function has Functions");
                };
                let mut lower = 0.0;
                for (index, function) in functions.iter().enumerate() {
                    let upper = bounds.get(index).map_or(1.0, real);
                    if t <= upper || index + 1 == functions.len() {
                        let e0 = real(&encode[index * 2]);
                        let e1 = real(&encode[index * 2 + 1]);
                        let local = if upper > lower {
                            e0 + (t - lower) / (upper - lower) * (e1 - e0)
                        } else {
                            e0
                        };
                        return evaluate_function(function, local);
                    }
                    lower = upper;
                }
                panic!("a stitching function has a segment")
            }
            other => panic!("unexpected function type {other:?}"),
        }
    }

    fn cmyk_stops() -> Vec<InkGradientStop> {
        vec![
            InkGradientStop {
                offset: 0.0,
                tints: vec![1.0, 0.0, 0.0, 0.0],
                opacity: 1.0,
            },
            InkGradientStop {
                offset: 0.25,
                tints: vec![0.0, 1.0, 0.0, 0.0],
                opacity: 1.0,
            },
            InkGradientStop {
                offset: 1.0,
                tints: vec![0.0, 0.0, 1.0, 0.0],
                opacity: 1.0,
            },
        ]
    }

    #[test]
    fn radial_shading_stitches_its_stops() {
        let mut document = Document::default();
        let stops = cmyk_stops();
        let shading = radial_shading(
            &mut document,
            &InkSpace::DeviceCmyk,
            [40.0, 50.0, 5.0, 50.0, 60.0, 100.0],
            &stops,
            [false, true],
        )
        .unwrap();
        assert_eq!(shading.get(b"ShadingType"), Some(&Value::Integer(3)));
        assert_eq!(
            shading.get(b"ColorSpace"),
            Some(&Value::name(b"DeviceCMYK"))
        );
        assert_eq!(
            shading.get(b"Coords"),
            Some(&Value::Array(vec![
                Value::Real(40.0),
                Value::Real(50.0),
                Value::Real(5.0),
                Value::Real(50.0),
                Value::Real(60.0),
                Value::Real(100.0),
            ]))
        );
        assert_eq!(
            shading.get(b"Extend"),
            Some(&Value::Array(vec![
                Value::Boolean(false),
                Value::Boolean(true)
            ]))
        );
        let function = shading.get(b"Function").unwrap();
        assert_eq!(function.get(b"FunctionType"), Some(&Value::Integer(3)));
        assert_eq!(
            function.get(b"Bounds"),
            Some(&Value::Array(vec![Value::Real(0.25)]))
        );
        assert_eq!(
            function.get(b"Encode"),
            Some(&Value::Array(vec![
                Value::Real(0.0),
                Value::Real(1.0),
                Value::Real(0.0),
                Value::Real(1.0),
            ]))
        );
        // The function is evaluated, not just read: t = 0 is cyan, t = 0.25
        // is magenta, t = 1 is yellow, and between stops it interpolates.
        let at = |t: f64| evaluate_function(function, t);
        assert_eq!(at(0.0), vec![1.0, 0.0, 0.0, 0.0]);
        assert_eq!(at(0.25), vec![0.0, 1.0, 0.0, 0.0]);
        assert_eq!(at(1.0), vec![0.0, 0.0, 1.0, 0.0]);
        let mid = at(0.125);
        for (got, want) in mid.iter().zip([0.5, 0.5, 0.0, 0.0]) {
            assert!((got - want).abs() < 1e-9, "{got} != {want}");
        }
        let mid = at(0.625);
        for (got, want) in mid.iter().zip([0.0, 0.5, 0.5, 0.0]) {
            assert!((got - want).abs() < 1e-9, "{got} != {want}");
        }
    }

    #[test]
    fn radial_shading_takes_its_ink_space_and_single_stop() {
        let mut document = Document::default();
        let space = InkSpace::separation("Spot Red", [0.0, 1.0, 1.0, 0.0]);
        let stop = InkGradientStop {
            offset: 0.0,
            tints: vec![0.4],
            opacity: 1.0,
        };
        let shading = radial_shading(
            &mut document,
            &space,
            [0.0, 0.0, 0.0, 10.0, 10.0, 20.0],
            &[stop],
            [true, true],
        )
        .unwrap();
        assert_eq!(shading.get(b"ShadingType"), Some(&Value::Integer(3)));
        let Some(Value::Array(color_space)) = shading.get(b"ColorSpace") else {
            panic!("a Separation colour space");
        };
        assert_eq!(color_space[0], Value::name(b"Separation"));
        assert_eq!(color_space[1], Value::name(b"Spot Red"));
        let function = shading.get(b"Function").unwrap();
        assert_eq!(function.get(b"FunctionType"), Some(&Value::Integer(2)));
        assert_eq!(
            function.get(b"C0"),
            Some(&Value::Array(vec![Value::Real(0.4)]))
        );
        assert_eq!(
            function.get(b"C1"),
            Some(&Value::Array(vec![Value::Real(0.4)]))
        );
    }

    #[test]
    fn radial_shading_validates_its_coordinates() {
        let mut document = Document::default();
        let stops = cmyk_stops();
        let negative = radial_shading(
            &mut document,
            &InkSpace::DeviceCmyk,
            [0.0, 0.0, -1.0, 10.0, 10.0, 20.0],
            &stops,
            [true, true],
        );
        assert!(matches!(negative, Err(Error::Validation { .. })));
        let non_finite = radial_shading(
            &mut document,
            &InkSpace::DeviceCmyk,
            [0.0, 0.0, 0.0, f64::NAN, 10.0, 20.0],
            &stops,
            [true, true],
        );
        assert!(matches!(non_finite, Err(Error::Validation { .. })));
        let no_stops = radial_shading(
            &mut document,
            &InkSpace::DeviceCmyk,
            [0.0, 0.0, 0.0, 10.0, 10.0, 20.0],
            &[],
            [true, true],
        );
        assert!(matches!(no_stops, Err(Error::Validation { .. })));
    }

    #[test]
    fn shading_function_exposes_the_stitched_function() {
        let stops = cmyk_stops();
        let function = shading_function(&stops).unwrap();
        assert_eq!(function.get(b"FunctionType"), Some(&Value::Integer(3)));
        assert!(shading_function(&[]).is_none());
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
                        Value::Integer(200),
                        Value::Integer(200),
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
    fn a_shading_pattern_is_a_page_resource_and_round_trips() {
        let mut document = page_document();
        let stops = cmyk_stops();
        let shading = radial_shading(
            &mut document,
            &InkSpace::DeviceCmyk,
            [0.0, 0.0, 0.0, 50.0, 50.0, 30.0],
            &stops,
            [true, true],
        )
        .unwrap();
        let oid = set_page_shading_pattern(
            &mut document,
            0,
            b"P0",
            shading,
            Some([30.0, 0.0, 0.0, -30.0, 50.0, 50.0]),
        )
        .unwrap();
        assert!(oid > 0);
        let pattern = &document.object(oid, 0).unwrap().value;
        assert_eq!(pattern.get(b"PatternType"), Some(&Value::Integer(2)));
        assert_eq!(pattern.get(b"Type"), Some(&Value::name(b"Pattern")));
        assert_eq!(
            pattern.get(b"Matrix"),
            Some(&Value::Array(vec![
                Value::Real(30.0),
                Value::Real(0.0),
                Value::Real(0.0),
                Value::Real(-30.0),
                Value::Real(50.0),
                Value::Real(50.0),
            ]))
        );
        assert_eq!(
            pattern
                .get(b"Shading")
                .and_then(|shading| shading.get(b"ShadingType")),
            Some(&Value::Integer(3))
        );
        let empty = set_page_shading_pattern(&mut document, 0, b"", Value::Null, None);
        assert!(matches!(empty, Err(Error::Validation { .. })));

        let bytes = crate::writer::write(&document).unwrap();
        let parsed = crate::parse(&bytes).unwrap();
        let page = parsed.page(0).unwrap();
        let resource = page.resource(b"Pattern", b"P0").unwrap();
        assert_eq!(resource.get(b"PatternType"), Some(&Value::Integer(2)));
        let shading = resource.get(b"Shading").unwrap();
        assert_eq!(shading.get(b"ShadingType"), Some(&Value::Integer(3)));
        let Some(Value::Array(coords)) = shading.get(b"Coords") else {
            panic!("the shading keeps its Coords");
        };
        let coords: Vec<f64> = coords
            .iter()
            .map(|value| match value {
                Value::Integer(n) => *n as f64,
                Value::Real(n) => *n,
                other => panic!("non-number {other:?}"),
            })
            .collect();
        assert_eq!(coords, vec![0.0, 0.0, 0.0, 50.0, 50.0, 30.0]);
        let function = shading.get(b"Function").unwrap();
        assert_eq!(function.get(b"FunctionType"), Some(&Value::Integer(3)));
        let at = |t: f64| evaluate_function(function, t);
        assert_eq!(at(0.25), vec![0.0, 1.0, 0.0, 0.0]);
    }
}
