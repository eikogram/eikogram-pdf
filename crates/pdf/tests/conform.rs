//! The PDF conformance lens: diagnostics-v1 reports over the
//! eikogram-pdf conformance profiles.

use eikogram::diagnostics::Report;
use eikogram_pdf::conform::{validate, validate_document, Error, PROFILES};
use eikogram_pdf::model::{Document, Object, Value};
use eikogram_pdf::writer::{self, Conformance, PdfA4Level};

fn minimal_document() -> Document {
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
                    Value::Integer(612),
                    Value::Integer(792),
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

fn plain_pdf() -> Vec<u8> {
    eikogram_pdf::to_bytes(&minimal_document())
}

fn conforming_pdfa4() -> Vec<u8> {
    writer::write_conforming(
        &minimal_document(),
        Conformance {
            pdfa4: Some(PdfA4Level::Basic),
            ..Conformance::default()
        },
    )
    .expect("write_conforming succeeds")
}

#[test]
fn conformant_pdfa4_produces_a_valid_diagnostics_v1_report() {
    let report = validate(&conforming_pdfa4(), Some("pdfa4")).expect("lens runs");
    assert!(report.is_valid());
    assert!(report.diagnostics().is_empty());
    assert_eq!(report.producer.name, "eikogram-pdf");
    assert_eq!(report.producer.version, env!("CARGO_PKG_VERSION"));
    assert_eq!(report.profile.id, "pdf-a-4");
    assert_eq!(
        report.profile.citations[0].uri,
        "https://www.iso.org/obp/ui/#iso:std:iso:19005"
    );
    assert_eq!(
        report.profile.citations[0].label.as_deref(),
        Some("ISO 19005: PDF/A")
    );
    assert_eq!(report.summary.errors, 0);
}

#[test]
fn plain_pdf_reports_the_missing_pdfa4_declarations() {
    let report = validate(&plain_pdf(), Some("pdfa4")).expect("lens runs");
    assert!(!report.is_valid());
    let kinds: Vec<&str> = report
        .diagnostics()
        .iter()
        .map(|diagnostic| diagnostic.code.as_str())
        .collect();
    assert!(kinds.contains(&"PDFA4-004"), "{kinds:?}");
    assert!(kinds.contains(&"PDFA4-007"), "{kinds:?}");
    assert_eq!(report.summary.errors, report.diagnostics().len());

    let metadata = report
        .diagnostics()
        .iter()
        .find(|diagnostic| diagnostic.code == "PDFA4-004")
        .expect("missing metadata diagnostic");
    assert_eq!(metadata.requirement_id, "pdf.PDFA4-004");
    assert_eq!(metadata.severity, eikogram::diagnostics::Severity::Error);
    assert_eq!(metadata.message, "a /Metadata XMP stream is required");
    assert_eq!(
        metadata.context.get("rule_id"),
        Some(&serde_json::json!("PDFA4-004"))
    );
    assert_eq!(
        metadata.citations[0].uri,
        "https://www.iso.org/obp/ui/#iso:std:iso:19005"
    );
    assert!(metadata.location.is_none());
}

#[test]
fn report_json_has_the_diagnostics_v1_shape_and_round_trips() {
    let report = validate(&plain_pdf(), Some("pdfa4")).expect("lens runs");
    let json = report.to_json();
    assert!(json.ends_with("}\n"), "{json}");
    let value: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
    assert_eq!(value["schema_version"], 1);
    assert_eq!(value["producer"]["name"], "eikogram-pdf");
    assert_eq!(value["profile"]["id"], "pdf-a-4");
    assert_eq!(value["valid"], false);
    assert_eq!(
        value["summary"]["errors"],
        value["diagnostics"].as_array().unwrap().len()
    );
    let first = &value["diagnostics"][0];
    assert_eq!(first["severity"], "error");
    assert!(first["kind"].is_string(), "{first}");
    assert!(first["requirement_id"]
        .as_str()
        .unwrap()
        .starts_with("pdf."));
    assert!(first["message"].is_string());
    assert_eq!(first["citations"].as_array().unwrap().len(), 1);
    assert_eq!(first["context"]["rule_id"], first["kind"]);

    let parsed = Report::from_json(&json).expect("report parses as diagnostics v1");
    assert_eq!(parsed, report);
}

#[test]
fn a_conforming_pdfa4_fails_the_other_profiles() {
    let bytes = conforming_pdfa4();
    let ua2 = validate(&bytes, Some("pdfua2")).expect("lens runs");
    assert!(!ua2.is_valid());
    assert_eq!(ua2.profile.id, "pdf-ua-2");
    assert!(ua2
        .diagnostics()
        .iter()
        .any(|diagnostic| diagnostic.code == "PDFUA2-002"));

    let wtpdf = validate(&bytes, Some("wtpdf")).expect("lens runs");
    assert!(!wtpdf.is_valid());
    assert_eq!(wtpdf.profile.id, "wtpdf-1-0");
    assert!(wtpdf
        .diagnostics()
        .iter()
        .any(|diagnostic| diagnostic.code == "WTPDF-004"));
}

#[test]
fn profiles_accept_their_argument_name_and_report_id() {
    let bytes = plain_pdf();
    for spec in PROFILES {
        let by_name = validate(&bytes, Some(spec.name)).expect("name resolves");
        let by_id = validate(&bytes, Some(spec.id)).expect("id resolves");
        assert_eq!(by_name, by_id);
        assert_eq!(by_name.profile.id, spec.id);
        assert_eq!(by_name.profile.citations, spec.citations());
    }
}

#[test]
fn no_profile_runs_the_structural_default_lens() {
    let report = validate(&plain_pdf(), None).expect("structural lens runs");
    assert!(report.is_valid());
    assert_eq!(report.profile.id, "structural");
    assert!(report.profile.citations.is_empty());
    assert_eq!(report.producer.name, "eikogram-pdf");
    assert_eq!(
        report,
        validate(&plain_pdf(), Some("structural")).expect("explicit structural runs")
    );
}

#[test]
fn an_unknown_profile_is_an_error_naming_the_known_profiles() {
    let error = validate(&plain_pdf(), Some("pdfx")).expect_err("pdfx is not defined");
    assert_eq!(
        error,
        Error::UnknownProfile {
            name: "pdfx".to_string()
        }
    );
    let message = error.to_string();
    assert!(
        message.contains("unknown profile `pdfx` for pdf"),
        "{message}"
    );
    assert!(message.contains("pdfa4, pdfua2, wtpdf"), "{message}");
}

#[test]
fn malformed_pdf_bytes_are_a_decode_error() {
    let error = validate(b"%PDF-2.0\nnot an object at all", Some("pdfa4"))
        .expect_err("malformed PDF cannot be validated");
    assert!(matches!(error, Error::Decode(_)), "{error}");
    let error = validate(b"not a pdf", None).expect_err("structural parse fails");
    assert!(matches!(error, Error::Decode(_)), "{error}");
}

#[test]
fn validate_document_agrees_with_validate() {
    let document = eikogram_pdf::parse(&plain_pdf()).expect("plain PDF parses");
    let from_bytes = validate(&plain_pdf(), Some("pdfa4")).expect("lens runs");
    let from_document = validate_document(&document, Some("pdfa4")).expect("lens runs");
    assert_eq!(from_bytes, from_document);
}
