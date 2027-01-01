//! End-to-end AcroForm tests through the public prepress API: fields are
//! added to a synthetic document, written, parsed back, and their widget
//! dictionaries, appearance streams and actions are inspected.

use eikogram_pdf::model::{Document, Object, Value};
use eikogram_pdf::navigation::{Destination, Fit};
use eikogram_pdf::prepress::{
    add_form_field, add_form_fields, is_safe_uri, FormAction, FormField, ANNOT_PRINT, FF_COMBO,
    FF_PUSH_BUTTON, FF_REQUIRED, HELVETICA_RESOURCE,
};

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

fn resolve<'a>(document: &'a Document, value: &'a Value) -> &'a Value {
    match value {
        Value::Reference { oid, gen } => &document.object(*oid, *gen).unwrap().value,
        other => other,
    }
}

fn stream_content(document: &Document, widget: &Value) -> String {
    let ap = widget.get(b"AP").unwrap().get(b"N").unwrap();
    let stream = resolve(document, ap);
    match stream {
        Value::Stream { bytes, .. } => String::from_utf8(bytes.clone()).unwrap(),
        _ => panic!("AP /N is a stream"),
    }
}

#[test]
fn form_fields_round_trip_through_writer_and_parser() {
    let mut doc = document();
    let fields = vec![
        FormField::text("full_name", [36.0, 700.0, 276.0, 724.0], "Alice Example")
            .with_font_size(12.0)
            .with_required(),
        FormField::checkbox("subscribe", [36.0, 660.0, 56.0, 680.0], true),
        FormField::combo(
            "country",
            [36.0, 620.0, 216.0, 644.0],
            vec!["Australia".into(), "Japan".into()],
            "Australia",
        ),
        FormField::push_button("open_site", [36.0, 560.0, 156.0, 592.0], "Open site")
            .with_action(FormAction::Uri("https://example.com/".into())),
        FormField::push_button("first_page", [176.0, 560.0, 296.0, 592.0], "First page")
            .with_action(FormAction::GoTo(Destination::new(0, Fit::Fit))),
    ];
    let oids = add_form_fields(&mut doc, 0, &fields).unwrap();
    assert_eq!(oids.len(), 5);

    let bytes = eikogram_pdf::writer::write(&doc).unwrap();
    // No JavaScript action is ever written.
    assert!(
        !String::from_utf8_lossy(&bytes).contains("JavaScript"),
        "no JavaScript action is written"
    );
    let parsed = eikogram_pdf::parse(&bytes).unwrap();
    let page = parsed.page(0).unwrap();
    let Some(Value::Array(annots)) = page.dict().get(b"Annots") else {
        panic!("the page lists its widgets in /Annots");
    };
    assert_eq!(annots.len(), 5);
    let widget = |index: usize| -> Value {
        let Value::Reference { oid, .. } = annots[index] else {
            panic!("widget reference");
        };
        parsed.object(oid, 0).unwrap().value.clone()
    };

    // Text field.
    let text = widget(0);
    assert_eq!(text.get(b"Subtype"), Some(&Value::name(b"Widget")));
    assert_eq!(text.get(b"FT"), Some(&Value::name(b"Tx")));
    assert_eq!(
        text.get(b"T").unwrap().as_bytes(),
        Some(b"full_name".as_slice())
    );
    assert_eq!(
        text.get(b"V").unwrap().as_bytes(),
        Some(b"Alice Example".as_slice())
    );
    assert_eq!(text.get(b"Ff"), Some(&Value::Integer(FF_REQUIRED)));
    assert_eq!(text.get(b"F"), Some(&Value::Integer(ANNOT_PRINT)));
    assert_eq!(
        text.get(b"DA").unwrap().as_bytes(),
        Some(b"/Helv 12 Tf 0 g".as_slice())
    );
    let Some(Value::Dictionary(mk)) = text.get(b"MK") else {
        panic!("/MK background and border")
    };
    assert!(mk.iter().any(|(k, _)| *k == Value::name(b"BG")));
    assert!(mk.iter().any(|(k, _)| *k == Value::name(b"BC")));
    let content = stream_content(&parsed, &text);
    assert!(content.contains("(Alice Example) Tj"), "{content}");
    // The appearance stream is a Form XObject whose resources carry the
    // Helvetica font as /Helv.
    let ap = resolve(&parsed, text.get(b"AP").unwrap().get(b"N").unwrap());
    assert_eq!(ap.get(b"Subtype"), Some(&Value::name(b"Form")));
    let helv = resolve(
        &parsed,
        ap.get(b"Resources")
            .unwrap()
            .get(b"Font")
            .unwrap()
            .get(HELVETICA_RESOURCE)
            .unwrap(),
    );
    assert_eq!(helv.get(b"BaseFont"), Some(&Value::name(b"Helvetica")));
    assert_eq!(
        helv.get(b"Encoding"),
        Some(&Value::name(b"WinAnsiEncoding"))
    );

    // Check box.
    let check = widget(1);
    assert_eq!(check.get(b"FT"), Some(&Value::name(b"Btn")));
    assert_eq!(check.get(b"V"), Some(&Value::name(b"Yes")));
    assert_eq!(check.get(b"AS"), Some(&Value::name(b"Yes")));
    let Some(Value::Dictionary(states)) = check.get(b"AP").unwrap().get(b"N") else {
        panic!("checkbox /AP /N states")
    };
    assert_eq!(states.len(), 2);
    assert!(states.iter().any(|(k, _)| *k == Value::name(b"Yes")));
    assert!(states.iter().any(|(k, _)| *k == Value::name(b"Off")));

    // Combo box.
    let choice = widget(2);
    assert_eq!(choice.get(b"FT"), Some(&Value::name(b"Ch")));
    assert_eq!(choice.get(b"Ff"), Some(&Value::Integer(FF_COMBO)));
    assert_eq!(
        choice.get(b"V").unwrap().as_bytes(),
        Some(b"Australia".as_slice())
    );
    let Some(Value::Array(opts)) = choice.get(b"Opt") else {
        panic!("/Opt")
    };
    assert_eq!(opts.len(), 2);
    assert_eq!(opts[0].as_bytes(), Some(b"Australia".as_slice()));
    let content = stream_content(&parsed, &choice);
    assert!(content.contains("(Australia) Tj"), "{content}");

    // Push buttons and their actions.
    let uri_button = widget(3);
    assert_eq!(uri_button.get(b"Ff"), Some(&Value::Integer(FF_PUSH_BUTTON)));
    assert_eq!(
        uri_button
            .get(b"MK")
            .unwrap()
            .get(b"CA")
            .unwrap()
            .as_bytes(),
        Some(b"Open site".as_slice())
    );
    let action = uri_button.get(b"A").unwrap();
    assert_eq!(action.get(b"S"), Some(&Value::name(b"URI")));
    assert_eq!(
        action.get(b"URI").unwrap().as_bytes(),
        Some(b"https://example.com/".as_slice())
    );
    assert!(stream_content(&parsed, &uri_button).contains("(Open site) Tj"));

    let goto_button = widget(4);
    let action = goto_button.get(b"A").unwrap();
    assert_eq!(action.get(b"S"), Some(&Value::name(b"GoTo")));
    let Some(Value::Array(dest)) = action.get(b"D") else {
        panic!("GoTo destination")
    };
    assert!(matches!(dest[0], Value::Reference { oid: 3, .. }));
    assert_eq!(dest[1], Value::name(b"Fit"));

    // The catalog AcroForm lists all five fields, with DR/DA and
    // NeedAppearances false.
    let acro = resolve(&parsed, parsed.catalog().unwrap().get(b"AcroForm").unwrap());
    let Some(Value::Array(form_fields)) = acro.get(b"Fields") else {
        panic!("/AcroForm /Fields")
    };
    assert_eq!(form_fields.len(), 5);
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

    // Every appearance stream's content parses as PDF content operators,
    // and the text one's Tj operand is the WinAnsi encoding of the value.
    let text_ap = resolve(&parsed, text.get(b"AP").unwrap().get(b"N").unwrap());
    let Value::Stream {
        bytes: text_bytes, ..
    } = text_ap
    else {
        panic!("text appearance stream")
    };
    let operations = eikogram_pdf::parse_content(text_bytes).unwrap();
    let sj = operations.iter().any(|item| match item {
        eikogram_pdf::ContentItem::Operator(op) if op.operator == b"Tj" => {
            op.operands[0].as_bytes() == Some(b"Alice Example".as_slice())
        }
        _ => false,
    });
    assert!(sj, "the appearance draws the field value with Tj");
}

#[test]
fn unsafe_uris_are_rejected_by_the_public_api() {
    assert!(is_safe_uri("https://example.com"));
    assert!(is_safe_uri("mailto:forms@example.com"));
    for bad in [
        "javascript:alert(1)",
        "JavaScript:alert(1)",
        "data:text/html,x",
        "file:///etc/passwd",
        "ftp://example.com",
        "example.com",
        "",
    ] {
        assert!(!is_safe_uri(bad), "{bad}");
    }
    let mut doc = document();
    let before = doc.objects.len();
    let field = FormField::push_button("bad", [36.0, 560.0, 156.0, 592.0], "Bad")
        .with_action(FormAction::Uri("javascript:alert(1)".into()));
    let error = add_form_field(&mut doc, 0, &field).unwrap_err();
    assert!(matches!(error, eikogram_pdf::Error::Validation { .. }));
    assert_eq!(
        doc.objects.len(),
        before,
        "a rejected field changes nothing"
    );
    assert!(doc.catalog().unwrap().get(b"AcroForm").is_none());
    assert!(doc.page(0).unwrap().dict().get(b"Annots").is_none());
}
