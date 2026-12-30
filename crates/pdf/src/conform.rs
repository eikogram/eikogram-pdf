//! # The PDF conformance lens
//!
//! The conformance lens for PDF (claricle/claricle#172): it runs the
//! [`crate::conformance`] profiles over a PDF document and renders the
//! findings as a diagnostics-v1 [`Report`] from [`eikogram::diagnostics`],
//! the same model the Ruby `eikogram-pdf-conform` gem returns.
//!
//! The lens is a read-only view over the document: it accepts PDF bytes or
//! a parsed [`Document`] and never modifies the document.
//!
//! ```no_run
//! # fn run() -> Result<(), eikogram_pdf::conform::Error> {
//! # let pdf_bytes: &[u8] = &[];
//! let report = eikogram_pdf::conform::validate(pdf_bytes, Some("pdfa4"))?;
//! assert_eq!(report.profile.id, "pdf-a-4");
//! for diagnostic in report.diagnostics() {
//!     println!(
//!         "{} {}: {}",
//!         diagnostic.severity, diagnostic.requirement_id, diagnostic.message
//!     );
//! }
//! # Ok(())
//! # }
//! ```
//!
//! ## Profiles
//!
//! | profile | report id | standard |
//! |---|---|---|
//! | `pdfa4` | `pdf-a-4` | PDF/A-4 (ISO 19005-4:2020) |
//! | `pdfua2` | `pdf-ua-2` | PDF/UA-2 (ISO 14289-2:2024) |
//! | `wtpdf` | `wtpdf-1-0` | WTPDF 1.0 (Well-Tagged PDF) |
//! | `structural` (default) | `structural` | well-formedness only |
//!
//! A profile is accepted by its argument name (`pdfa4`) or its report id
//! (`pdf-a-4`). `validate(bytes, None)` runs the structural default lens:
//! the bytes must parse, and no conformance profile is claimed. Each
//! diagnostic carries the rule code as `kind` and its requirement id
//! `pdf.<code>` (for example `PDFA4-004` / `pdf.PDFA4-004`), the profile
//! family's standard as its citation, and the rule id in `context`.

use std::fmt;

use crate::{conformance, Document};
use eikogram::diagnostics::{Citation, Diagnostic, Producer, Profile, Report, Severity};

/// The producer name reported by this lens.
pub const PRODUCER_NAME: &str = "eikogram-pdf";

/// The default lens: parse well-formedness only, no conformance profile.
pub const DEFAULT_PROFILE: &str = "structural";

const ISO_19005: &str = "https://www.iso.org/obp/ui/#iso:std:iso:19005";
const ISO_14289: &str = "https://www.iso.org/obp/ui/#iso:std:iso:14289";
const ISO_32000: &str = "https://www.iso.org/obp/ui/#iso:std:iso:32000";

/// One conformance profile the lens defines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProfileSpec {
    /// The profile argument name (`pdfa4`, `pdfua2`, `wtpdf`).
    pub name: &'static str,
    /// The diagnostics-v1 profile id written in the report (`pdf-a-4`,
    /// `pdf-ua-2`, `wtpdf-1-0`), in the profile_id convention of the Ruby
    /// PDF lens.
    pub id: &'static str,
    /// Human description of the profile.
    pub description: &'static str,
    citation_uri: &'static str,
    citation_label: &'static str,
    conformance: conformance::Profile,
}

impl ProfileSpec {
    /// The profile's specification citation(s).
    #[must_use]
    pub fn citations(&self) -> Vec<Citation> {
        vec![Citation::new(self.citation_uri).with_label(self.citation_label)]
    }

    /// The format crate conformance profile this lens profile runs.
    #[must_use]
    pub fn conformance(self) -> conformance::Profile {
        self.conformance
    }
}

/// Every conformance profile the lens defines.
pub const PROFILES: [ProfileSpec; 3] = [
    ProfileSpec {
        name: "pdfa4",
        id: "pdf-a-4",
        description: "PDF/A-4 (ISO 19005-4:2020)",
        citation_uri: ISO_19005,
        citation_label: "ISO 19005: PDF/A",
        conformance: conformance::Profile::PdfA4,
    },
    ProfileSpec {
        name: "pdfua2",
        id: "pdf-ua-2",
        description: "PDF/UA-2 (ISO 14289-2:2024)",
        citation_uri: ISO_14289,
        citation_label: "ISO 14289: PDF/UA",
        conformance: conformance::Profile::PdfUA2,
    },
    ProfileSpec {
        name: "wtpdf",
        id: "wtpdf-1-0",
        description: "WTPDF 1.0 (Well-Tagged PDF)",
        citation_uri: ISO_32000,
        citation_label: "ISO 32000-2: PDF 2.0",
        conformance: conformance::Profile::Wtpdf,
    },
];

/// The conformance profile `name`: an argument name (`pdfa4`) or a
/// report id (`pdf-a-4`).
#[must_use]
pub fn profile(name: &str) -> Option<&'static ProfileSpec> {
    PROFILES
        .iter()
        .find(|spec| spec.name == name || spec.id == name)
}

/// The profile argument names the lens accepts, in table order.
#[must_use]
pub fn known_profiles() -> Vec<&'static str> {
    PROFILES.iter().map(|spec| spec.name).collect()
}

/// Why the lens could not produce a report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The bytes could not be parsed as a PDF document.
    Decode(String),
    /// The named profile is not defined by this lens.
    UnknownProfile { name: String },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Decode(detail) => write!(f, "cannot parse PDF input: {detail}"),
            Error::UnknownProfile { name } => {
                write!(
                    f,
                    "unknown profile `{name}` for pdf: known profiles: {}",
                    known_profiles().join(", ")
                )
            }
        }
    }
}

impl std::error::Error for Error {}

/// Validate PDF `bytes` against `profile`.
///
/// `profile` is an argument name (`pdfa4`, `pdfua2`, `wtpdf`) or a report
/// id (`pdf-a-4`, ...). `None` runs the default structural lens: the bytes
/// must parse, and no conformance profile is claimed.
///
/// # Errors
///
/// Returns [`Error::Decode`] when `bytes` are not a parseable PDF document
/// and [`Error::UnknownProfile`] for a profile the lens does not define.
pub fn validate(bytes: &[u8], profile: Option<&str>) -> Result<Report, Error> {
    let selected = select(profile)?;
    let document = crate::parse(bytes).map_err(|error| Error::Decode(error.to_string()))?;
    Ok(report(&document, selected))
}

/// Validate a parsed `document` against `profile`, as [`validate`] does.
///
/// # Errors
///
/// Returns [`Error::UnknownProfile`] for a profile the lens does not
/// define.
pub fn validate_document(document: &Document, profile: Option<&str>) -> Result<Report, Error> {
    let selected = select(profile)?;
    Ok(report(document, selected))
}

/// The selected profile: `None` or `structural` is the structural default;
/// any other name must resolve to a conformance profile.
fn select(selected: Option<&str>) -> Result<Option<&'static ProfileSpec>, Error> {
    match selected {
        None | Some(DEFAULT_PROFILE) => Ok(None),
        Some(name) => profile(name)
            .map(Some)
            .ok_or_else(|| Error::UnknownProfile {
                name: name.to_string(),
            }),
    }
}

fn report(document: &Document, selected: Option<&ProfileSpec>) -> Report {
    let Some(spec) = selected else {
        return Report::new(
            Producer::new(PRODUCER_NAME, env!("CARGO_PKG_VERSION")),
            Profile::new(DEFAULT_PROFILE, Vec::new()),
            Vec::new(),
        );
    };
    let citations = spec.citations();
    let diagnostics = conformance::validate(document, spec.conformance)
        .into_iter()
        .map(|finding| {
            Diagnostic::new(
                severity(finding.severity),
                finding.code,
                format!("pdf.{}", finding.code),
                finding.message,
            )
            .with_citations(&citations)
            .with_context("rule_id", finding.code)
        })
        .collect();
    Report::new(
        Producer::new(PRODUCER_NAME, env!("CARGO_PKG_VERSION")),
        Profile::new(spec.id, citations),
        diagnostics,
    )
}

fn severity(severity: conformance::Severity) -> Severity {
    match severity {
        conformance::Severity::Error => Severity::Error,
        conformance::Severity::Warning => Severity::Warning,
    }
}
