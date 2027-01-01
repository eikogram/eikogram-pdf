//! Embedded-file attachments and PDF/A-4f attachment integration.

use eikogram_pdf::model::{Document, Object, Value};
use eikogram_pdf::prepress::{add_attachments, AfRelationship, EmbeddedFileDescriptor};
use eikogram_pdf::writer::{write_pdfa4, PdfA4Level};

fn document() -> Document {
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

fn reference(value: &Value) -> i64 {
    match value {
        Value::Reference { oid, .. } => *oid,
        other => panic!("expected a reference, got {other:?}"),
    }
}

#[test]
fn add_attachments_writes_streams_filespecs_and_af_entries() {
    let mut doc = document();
    let oids = add_attachments(
        &mut doc,
        &[
            EmbeddedFileDescriptor::new("z.txt", b"z bytes".to_vec(), "text/plain")
                .with_af_relationship(AfRelationship::Supplement)
                .with_description("extra")
                .with_creation_date("D:20270101000000Z"),
            EmbeddedFileDescriptor::new("a.pdf", b"%PDF-1.7".to_vec(), "application/pdf")
                .with_af_relationship(AfRelationship::Metadata)
                .with_modification_date("D:20270102000000Z"),
        ],
    )
    .unwrap();
    assert_eq!(oids.len(), 2);

    let spec = &doc.object(oids[0], 0).unwrap().value;
    assert_eq!(spec.get(b"Type"), Some(&Value::name(b"Filespec")));
    assert_eq!(spec.get(b"F"), Some(&Value::string(b"z.txt")));
    assert_eq!(spec.get(b"UF"), Some(&Value::string(b"z.txt")));
    assert_eq!(spec.get(b"Desc"), Some(&Value::string(b"extra")));
    assert_eq!(
        spec.get(b"AFRelationship"),
        Some(&Value::name(b"Supplement"))
    );
    let stream_oid = reference(spec.get(b"EF").unwrap().get(b"F").unwrap());
    let Value::Stream { dict, bytes } = &doc.object(stream_oid, 0).unwrap().value else {
        panic!("embedded file is not a stream");
    };
    assert_eq!(bytes, b"z bytes");
    assert_eq!(
        dict_value(dict, b"Type"),
        Some(&Value::name(b"EmbeddedFile"))
    );
    assert_eq!(
        dict_value(dict, b"Subtype"),
        Some(&Value::name(b"text/plain"))
    );
    let Value::Dictionary(params) = dict_value(dict, b"Params").unwrap() else {
        panic!("Params is not a dictionary");
    };
    assert_eq!(
        dict_value(params, b"Size"),
        Some(&Value::Integer(b"z bytes".len() as i64))
    );
    assert_eq!(
        dict_value(params, b"CreationDate"),
        Some(&Value::string(b"D:20270101000000Z"))
    );

    let catalog = doc.catalog().unwrap();
    let af = match catalog.get(b"AF").unwrap() {
        Value::Array(items) => items.iter().map(reference).collect::<Vec<_>>(),
        other => panic!("AF is not an array: {other:?}"),
    };
    assert_eq!(af, oids);
    let Value::Dictionary(names) = catalog.get(b"Names").unwrap() else {
        panic!("Names is not a dictionary");
    };
    let Value::Dictionary(embedded) = dict_value(names, b"EmbeddedFiles").unwrap() else {
        panic!("EmbeddedFiles is not a dictionary");
    };
    let Value::Array(pairs) = dict_value(embedded, b"Names").unwrap() else {
        panic!("name tree Names is not an array");
    };
    assert_eq!(pairs.len(), 4);
    // Sorted by filename: a.pdf before z.txt.
    assert_eq!(pairs[0], Value::string(b"a.pdf"));
    assert_eq!(reference(&pairs[1]), oids[1]);
    assert_eq!(pairs[2], Value::string(b"z.txt"));
    assert_eq!(reference(&pairs[3]), oids[0]);
}

#[test]
fn add_attachments_preserves_existing_and_replaces_duplicate_name() {
    let mut doc = document();
    let first = add_attachments(
        &mut doc,
        &[EmbeddedFileDescriptor::new(
            "keep.txt",
            b"keep".to_vec(),
            "text/plain",
        )],
    )
    .unwrap();
    let second = add_attachments(
        &mut doc,
        &[
            EmbeddedFileDescriptor::new("keep.txt", b"replaced".to_vec(), "text/plain"),
            EmbeddedFileDescriptor::new("new.bin", b"new".to_vec(), "application/octet-stream"),
        ],
    )
    .unwrap();
    assert_eq!(second.len(), 2);
    let catalog = doc.catalog().unwrap();
    let Value::Array(af) = catalog.get(b"AF").unwrap() else {
        panic!("AF is not an array");
    };
    let af: Vec<i64> = af.iter().map(reference).collect();
    assert!(!af.contains(&first[0]));
    assert!(af.contains(&second[0]));
    assert!(af.contains(&second[1]));
    let spec = &doc.object(second[0], 0).unwrap().value;
    let stream_oid = reference(spec.get(b"EF").unwrap().get(b"F").unwrap());
    let Value::Stream { bytes, .. } = &doc.object(stream_oid, 0).unwrap().value else {
        panic!("embedded file is not a stream");
    };
    assert_eq!(bytes, b"replaced");
}

#[test]
fn add_attachments_rejects_invalid_descriptors() {
    let mut doc = document();
    assert!(add_attachments(
        &mut doc,
        &[EmbeddedFileDescriptor::new("", b"x".to_vec(), "text/plain")]
    )
    .is_err());
    assert!(add_attachments(
        &mut doc,
        &[EmbeddedFileDescriptor::new("a.txt", b"x".to_vec(), "")]
    )
    .is_err());
    assert!(add_attachments(
        &mut doc,
        &[
            EmbeddedFileDescriptor::new("a.txt", b"1".to_vec(), "text/plain"),
            EmbeddedFileDescriptor::new("a.txt", b"2".to_vec(), "text/plain"),
        ]
    )
    .is_err());
}

#[test]
fn pdfa4f_emits_real_embedded_files_and_round_trips() {
    let mut doc = document();
    let oid = add_attachments(
        &mut doc,
        &[EmbeddedFileDescriptor::new(
            "receipt.json",
            br#"{"ok":true}"#.to_vec(),
            "application/json",
        )
        .with_af_relationship(AfRelationship::Data)
        .with_description("conversion receipt")],
    )
    .unwrap()[0];
    let bytes = write_pdfa4(&doc, PdfA4Level::FileAttachments).unwrap();
    let parsed = eikogram_pdf::parse(&bytes).unwrap();
    let catalog = parsed.catalog().unwrap();
    assert!(catalog.get(b"AF").is_some());
    assert!(catalog
        .get(b"Names")
        .and_then(|names| names.get(b"EmbeddedFiles"))
        .is_some());
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("receipt.json"));
    assert!(text.contains("/AF"));
    assert!(text.contains("/EmbeddedFile"));
    assert!(text.contains("application#2Fjson"));
    assert!(!text.contains("PDF/A-4f attachment"));
    let _ = oid;
}

fn dict_value<'a>(dict: &'a [(Value, Value)], key: &[u8]) -> Option<&'a Value> {
    dict.iter()
        .find(|(k, _)| matches!(k, Value::Name(name) if name == key))
        .map(|(_, value)| value)
}
