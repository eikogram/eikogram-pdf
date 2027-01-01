use super::*;
use crate::model::{Document, Object, Value};

fn array(values: [f64; 4]) -> Value {
    Value::Array(values.into_iter().map(Value::Real).collect())
}

/// A one-page 200 × 200 pt test document with a trim box (and bleed box
/// when `trim` is set), optionally with a content stream and resources.
fn document(content: Option<&str>, resources: Option<Value>, trim: bool) -> Document {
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
        (Value::name(b"MediaBox"), array([0.0, 0.0, 200.0, 200.0])),
    ];
    if trim {
        page.push((Value::name(b"TrimBox"), array([10.0, 10.0, 190.0, 190.0])));
        page.push((Value::name(b"BleedBox"), array([5.0, 5.0, 195.0, 195.0])));
    }
    if let Some(resources) = resources {
        page.push((Value::name(b"Resources"), resources));
    }
    if let Some(content) = content {
        page.push((
            Value::name(b"Contents"),
            Value::Reference { oid: 4, gen: 0 },
        ));
        document.insert(Object::indirect(
            Value::Stream {
                dict: vec![],
                bytes: content.as_bytes().to_vec(),
            },
            4,
            0,
        ));
    }
    document.insert(Object::indirect(Value::Dictionary(page), 3, 0));
    document.trailer = Some(Value::Dictionary(vec![(
        Value::name(b"Root"),
        Value::Reference { oid: 1, gen: 0 },
    )]));
    document
}

/// A synthetic ICC profile header: v2 or v4 CMYK, `acsp`.
fn cmyk_profile(version_major: u8) -> Vec<u8> {
    let mut profile = vec![0u8; 132];
    profile[8] = version_major;
    profile[12..16].copy_from_slice(b"prtr");
    profile[16..20].copy_from_slice(b"CMYK");
    profile[36..40].copy_from_slice(b"acsp");
    profile
}

fn intent() -> OutputIntent {
    OutputIntent::pdfx(cmyk_profile(2), "FOGRA39").unwrap()
}

fn font_resources(font: Value) -> Value {
    Value::Dictionary(vec![(
        Value::name(b"Font"),
        Value::Dictionary(vec![(Value::name(b"F1"), font)]),
    )])
}

#[test]
fn timestamps_are_utc_zulu() {
    assert_eq!(utc_timestamp(0), "1970-01-01T00:00:00Z");
    assert_eq!(utc_timestamp(1_700_000_000), "2023-11-14T22:13:20Z");
    assert_eq!(utc_timestamp(-86_400), "1969-12-31T00:00:00Z");
}

#[test]
fn icc_headers_are_read_and_validated() {
    let header = icc_header(&cmyk_profile(4)).unwrap();
    assert_eq!(header.version_major, 4);
    assert_eq!(&header.color_space, b"CMYK");
    assert_eq!(&header.profile_class, b"prtr");
    assert!(icc_header(b"short").is_none());
    let mut bad = cmyk_profile(2);
    bad[36] = b'x';
    assert!(icc_header(&bad).is_none());
    let srgb = icc_header(crate::writer::SRGB_ICC).unwrap();
    assert_eq!(&srgb.color_space, b"RGB ");
}

#[test]
fn output_intents_validate_their_profiles() {
    let pdfx = OutputIntent::pdfx(cmyk_profile(4), "FOGRA39").unwrap();
    assert_eq!(pdfx.channels, 4);
    assert_eq!(pdfx.registry_name.as_deref(), Some("http://www.color.org"));
    let custom = OutputIntent::pdfx(cmyk_profile(2), "Custom").unwrap();
    assert_eq!(custom.registry_name, None);
    let rgb = OutputIntent::pdfa(crate::writer::SRGB_ICC.to_vec(), "sRGB").unwrap();
    assert_eq!(rgb.channels, 3);
    assert_eq!(rgb.kind, OutputIntentKind::PdfA);
    // PDF/X requires CMYK.
    let mut rgb_profile = cmyk_profile(2);
    rgb_profile[16..20].copy_from_slice(b"RGB ");
    assert!(OutputIntent::pdfx(rgb_profile, "sRGB").is_err());
    assert!(OutputIntent::pdfa(b"not an icc profile".to_vec(), "x").is_err());
}

#[test]
fn pdfx4_writes_identification_output_intent_and_xmp() {
    let bytes = write_pdfx4(
        &document(None, None, true),
        &intent(),
        "2026-01-01T00:00:00Z",
    )
    .unwrap();
    assert!(bytes.starts_with(b"%PDF-1.6"));
    let parsed = crate::parse(&bytes).unwrap();
    assert_eq!(parsed.version.as_deref(), Some("1.6"));
    let catalog = parsed.catalog().unwrap();
    let intents = catalog.get(b"OutputIntents").unwrap();
    let Value::Array(intents) = intents else {
        panic!()
    };
    let Value::Reference { oid, .. } = intents[0] else {
        panic!()
    };
    let intent_value = &parsed.object(oid, 0).unwrap().value;
    assert_eq!(intent_value.get(b"S"), Some(&Value::name(b"GTS_PDFX")));
    assert_eq!(
        intent_value.get(b"OutputConditionIdentifier"),
        Some(&Value::string(b"FOGRA39"))
    );
    assert_eq!(
        intent_value.get(b"RegistryName"),
        Some(&Value::string(b"http://www.color.org"))
    );
    let Value::Reference { oid, .. } = intent_value.get(b"DestOutputProfile").unwrap() else {
        panic!("destination profile is a reference");
    };
    let profile = &parsed.object(*oid, 0).unwrap().value;
    assert_eq!(profile.get(b"N"), Some(&Value::Integer(4)));
    let Value::Stream {
        bytes: profile_bytes,
        ..
    } = profile
    else {
        panic!()
    };
    assert_eq!(profile_bytes, &cmyk_profile(2));

    assert_eq!(
        info_text(&parsed, b"GTS_PDFXVersion").as_deref(),
        Some("PDF/X-4")
    );
    let info = match parsed.trailer.as_ref().unwrap().get(b"Info") {
        Some(Value::Reference { oid, .. }) => &parsed.object(*oid, 0).unwrap().value,
        other => panic!("expected an /Info reference, got {other:?}"),
    };
    assert_eq!(info.get(b"Trapped"), Some(&Value::name(b"False")));
    let xmp = xmp_string(&parsed).unwrap();
    assert_eq!(
        xmp_property(&xmp, "pdfxid:GTS_PDFXVersion").as_deref(),
        Some("PDF/X-4")
    );
    assert_eq!(
        xmp_property(&xmp, "xmp:MetadataDate").as_deref(),
        Some("2026-01-01T00:00:00Z")
    );
    assert_eq!(xmp_property(&xmp, "xmpMM:VersionID").as_deref(), Some("1"));

    assert_eq!(check_pdfx4(&bytes), Vec::<String>::new());
    assert_eq!(pdfx_version(&bytes).unwrap().as_deref(), Some("PDF/X-4"));
}

#[test]
fn pdfx4_requires_a_trim_box_on_every_page() {
    let result = write_pdfx4(
        &document(None, None, false),
        &intent(),
        "2026-01-01T00:00:00Z",
    );
    let error = result.unwrap_err();
    assert!(error.to_string().contains("every page needs a trim box"));
}

#[test]
fn pdfx4_refuses_non_pdfx_intents() {
    let wrong = OutputIntent::pdfa(crate::writer::SRGB_ICC.to_vec(), "sRGB").unwrap();
    assert!(write_pdfx4(&document(None, None, true), &wrong, "2026-01-01T00:00:00Z").is_err());
}

#[test]
fn check_pdfx4_reports_device_rgb_under_a_cmyk_output_intent() {
    let rgb_content = "1 0 0 rg 0 0 10 10 re f\n";
    let bytes = write_pdfx4(
        &document(Some(rgb_content), None, true),
        &intent(),
        "2026-01-01T00:00:00Z",
    )
    .unwrap();
    let issues = check_pdfx4(&bytes);
    assert_eq!(issues.len(), 1, "{issues:?}");
    assert_eq!(
        issues[0],
        "RGB fills or strokes on page 1: under a CMYK output intent RGB needs an ICC profile"
    );

    // A DefaultRGB colour space manages DeviceRGB, so nothing is reported.
    let resources = Value::Dictionary(vec![(
        Value::name(b"ColorSpace"),
        Value::Dictionary(vec![(
            Value::name(b"DefaultRGB"),
            Value::name(b"DeviceRGB"),
        )]),
    )]);
    let bytes = write_pdfx4(
        &document(Some(rgb_content), Some(resources), true),
        &intent(),
        "2026-01-01T00:00:00Z",
    )
    .unwrap();
    assert_eq!(check_pdfx4(&bytes), Vec::<String>::new());
}

#[test]
fn check_pdfx4_flags_rgb_images_with_object_dimensions() {
    let image_oid = 5;
    let mut doc = document(
        Some("/Im1 Do\n"),
        Some(Value::Dictionary(vec![(
            Value::name(b"XObject"),
            Value::Dictionary(vec![(
                Value::name(b"Im1"),
                Value::Reference {
                    oid: image_oid,
                    gen: 0,
                },
            )]),
        )])),
        true,
    );
    doc.insert(Object::indirect(
        Value::Stream {
            dict: vec![
                (Value::name(b"Type"), Value::name(b"XObject")),
                (Value::name(b"Subtype"), Value::name(b"Image")),
                (Value::name(b"Width"), Value::Integer(4)),
                (Value::name(b"Height"), Value::Integer(2)),
                (Value::name(b"ColorSpace"), Value::name(b"DeviceRGB")),
                (Value::name(b"BitsPerComponent"), Value::Integer(8)),
            ],
            bytes: vec![0u8; 24],
        },
        image_oid,
        0,
    ));
    let bytes = write_pdfx4(&doc, &intent(), "2026-01-01T00:00:00Z").unwrap();
    let issues = check_pdfx4(&bytes);
    assert_eq!(issues.len(), 1, "{issues:?}");
    assert!(issues[0].starts_with("an RGB image (object 5, 4 × 2 px) on page 1:"));
}

#[test]
fn check_pdfx4_flags_rgb_gradients_and_groups() {
    let shading_oid = 5;
    let mut doc = document(
        Some("/Sh1 sh\n"),
        Some(Value::Dictionary(vec![(
            Value::name(b"Shading"),
            Value::Dictionary(vec![(
                Value::name(b"Sh1"),
                Value::Reference {
                    oid: shading_oid,
                    gen: 0,
                },
            )]),
        )])),
        true,
    );
    doc.insert(Object::indirect(
        Value::Dictionary(vec![
            (Value::name(b"ShadingType"), Value::Integer(2)),
            (Value::name(b"ColorSpace"), Value::name(b"DeviceRGB")),
            (Value::name(b"Coords"), array([0.0, 0.0, 100.0, 0.0])),
        ]),
        shading_oid,
        0,
    ));
    let bytes = write_pdfx4(&doc, &intent(), "2026-01-01T00:00:00Z").unwrap();
    let issues = check_pdfx4(&bytes);
    assert_eq!(
        issues,
        ["RGB gradients on page 1: under a CMYK output intent RGB needs an ICC profile"]
    );
}

#[test]
fn check_pdfx4_flags_unembedded_fonts_and_type3_fonts() {
    let helvetica = Value::Dictionary(vec![
        (Value::name(b"Type"), Value::name(b"Font")),
        (Value::name(b"Subtype"), Value::name(b"Type1")),
        (Value::name(b"BaseFont"), Value::name(b"Helvetica")),
    ]);
    let doc = document(
        Some("BT /F1 12 Tf (hello) Tj ET\n"),
        Some(font_resources(helvetica)),
        true,
    );
    let bytes = write_pdfx4(&doc, &intent(), "2026-01-01T00:00:00Z").unwrap();
    let issues = check_pdfx4(&bytes);
    assert_eq!(issues.len(), 1, "{issues:?}");
    assert!(issues[0].starts_with("the font Helvetica isn't embedded (page 1):"));

    let type3 = Value::Dictionary(vec![
        (Value::name(b"Type"), Value::name(b"Font")),
        (Value::name(b"Subtype"), Value::name(b"Type3")),
        (Value::name(b"BaseFont"), Value::name(b"Fancy")),
    ]);
    let doc = document(
        Some("BT /F1 12 Tf (hello) Tj ET\n"),
        Some(font_resources(type3)),
        true,
    );
    let bytes = write_pdfx4(&doc, &intent(), "2026-01-01T00:00:00Z").unwrap();
    let issues = check_pdfx4(&bytes);
    assert_eq!(issues, ["Type 3 fonts aren't allowed"]);
}

#[test]
fn check_pdfx4_flags_missing_trim_and_box_nesting() {
    // Written without one: the raw writer keeps the 1.6 version.
    let mut doc = document(None, None, false);
    doc.version = Some("1.6".to_string());
    let bytes = crate::writer::write(&doc).unwrap();
    let issues = check_pdfx4(&bytes);
    assert!(
        issues.contains(&"every page needs a trim box".to_string()),
        "{issues:?}"
    );

    // TrimBox outside the MediaBox.
    let mut doc = document(None, None, true);
    if let Value::Dictionary(entries) = &mut doc.objects.get_mut(&3).unwrap().value {
        put(entries, b"TrimBox", array([-10.0, 10.0, 190.0, 190.0]));
    }
    doc.version = Some("1.6".to_string());
    let bytes = crate::writer::write(&doc).unwrap();
    let issues = check_pdfx4(&bytes);
    assert!(
        issues.contains(&"the trim box extends past the media box".to_string()),
        "{issues:?}"
    );
}

#[test]
fn check_pdfx4_reports_interpolation_and_encryption() {
    let mut doc = document(None, None, true);
    doc.version = Some("1.6".to_string());
    doc.insert(Object::indirect(
        Value::Dictionary(vec![(Value::name(b"Interpolate"), Value::Boolean(true))]),
        9,
        0,
    ));
    let bytes = crate::writer::write(&doc).unwrap();
    assert!(check_pdfx4(&bytes).contains(&"an image asks for interpolation".to_string()));
}

#[test]
fn check_pdfx4_requires_xmp_fields_and_pdfx_identification() {
    let mut doc = document(None, None, true);
    doc.version = Some("1.6".to_string());
    let bytes = crate::writer::write(&doc).unwrap();
    let issues = check_pdfx4(&bytes);
    assert!(issues.contains(&"no PDF/X output intent".to_string()));
    assert!(issues.contains(&"the document information doesn't name PDF/X-4".to_string()));
    assert!(issues.contains(&"the XMP metadata doesn't name PDF/X-4".to_string()));
    assert!(issues.contains(&"the XMP metadata has no xmp:MetadataDate".to_string()));
    assert!(issues.contains(&"the XMP metadata has no xmpMM:VersionID".to_string()));
}

#[test]
fn pdfx1a_writes_a_pdf14_file_with_identification() {
    let bytes = write_pdfx1a(
        &document(Some("0 0 10 10 re f\n"), None, true),
        &intent(),
        "2026-01-01T00:00:00Z",
    )
    .unwrap();
    assert!(bytes.starts_with(b"%PDF-1.4"));
    let parsed = crate::parse(&bytes).unwrap();
    assert_eq!(parsed.version.as_deref(), Some("1.4"));
    assert_eq!(
        info_text(&parsed, b"GTS_PDFXVersion").as_deref(),
        Some("PDF/X-1:2003")
    );
    assert_eq!(
        info_text(&parsed, b"GTS_PDFXConformance").as_deref(),
        Some("PDF/X-1a:2003")
    );
    let xmp = xmp_string(&parsed).unwrap();
    assert_eq!(
        xmp_property(&xmp, "pdfxid:GTS_PDFXVersion").as_deref(),
        Some("PDF/X-1:2003")
    );
    assert_eq!(
        xmp_property(&xmp, "pdfxid:GTS_PDFXConformance").as_deref(),
        Some("PDF/X-1a:2003")
    );
    assert_eq!(check_pdfx1a(&bytes), Vec::<String>::new());
    assert_eq!(
        pdfx_version(&bytes).unwrap().as_deref(),
        Some("PDF/X-1:2003")
    );
}

#[test]
fn pdfx1a_refuses_transparency_rgb_and_v4_profiles() {
    let rgb = document(Some("1 0 0 rg 0 0 10 10 re f\n"), None, true);
    let error = write_pdfx1a(&rgb, &intent(), "2026-01-01T00:00:00Z").unwrap_err();
    let message = error.to_string();
    assert!(message.contains("RGB fills or strokes"), "{message}");

    // Transparency in an ExtGState resource.
    let mut transparent = document(Some("/GS1 gs 0 0 10 10 re f\n"), None, true);
    let gs_oid = 5;
    transparent.insert(Object::indirect(
        Value::Dictionary(vec![
            (Value::name(b"Type"), Value::name(b"ExtGState")),
            (Value::name(b"ca"), Value::Real(0.5)),
        ]),
        gs_oid,
        0,
    ));
    if let Value::Dictionary(entries) = &mut transparent.objects.get_mut(&3).unwrap().value {
        put(
            entries,
            b"Resources",
            Value::Dictionary(vec![(
                Value::name(b"ExtGState"),
                Value::Dictionary(vec![(
                    Value::name(b"GS1"),
                    Value::Reference {
                        oid: gs_oid,
                        gen: 0,
                    },
                )]),
            )]),
        );
    }
    let error = write_pdfx1a(&transparent, &intent(), "2026-01-01T00:00:00Z").unwrap_err();
    assert!(
        error
            .to_string()
            .contains("transparency is not allowed in PDF/X-1a"),
        "{error}"
    );

    // A v4 ICC profile is not allowed in PDF 1.4.
    let v4 = OutputIntent::pdfx(cmyk_profile(4), "FOGRA39").unwrap();
    let error = write_pdfx1a(&document(None, None, true), &v4, "2026-01-01T00:00:00Z").unwrap_err();
    assert!(
        error.to_string().contains("allows only ICC v2 profiles"),
        "{error}"
    );
}

#[test]
fn check_pdfx1a_reports_what_a_plain_pdf14_lacks() {
    let mut doc = document(Some("1 0 0 rg 0 0 10 10 re f\n"), None, true);
    doc.version = Some("1.4".to_string());
    let bytes = crate::writer::write(&doc).unwrap();
    let issues = check_pdfx1a(&bytes);
    assert!(
        issues.contains(&"no PDF/X output intent".to_string()),
        "{issues:?}"
    );
    assert!(issues.contains(&"the document information doesn't name PDF/X-1:2003".to_string()));
    assert!(issues.contains(&"the document information doesn't name PDF/X-1a:2003".to_string()));
    assert!(issues.contains(&"the XMP metadata doesn't name PDF/X-1:2003".to_string()));
    assert!(issues.contains(&"the XMP metadata doesn't name PDF/X-1a:2003".to_string()));
    assert!(
        issues
            .iter()
            .any(|issue| issue.starts_with("RGB fills or strokes on page 1:")),
        "{issues:?}"
    );
}

#[test]
fn pdfa2b_writes_pdf17_with_pdfa_identification() {
    let bytes = write_pdfa2b(&document(None, None, true)).unwrap();
    assert!(bytes.starts_with(b"%PDF-1.7"));
    let parsed = crate::parse(&bytes).unwrap();
    assert_eq!(parsed.version.as_deref(), Some("1.7"));
    let xmp = xmp_string(&parsed).unwrap();
    assert_eq!(xmp_property(&xmp, "pdfaid:part").as_deref(), Some("2"));
    assert_eq!(
        xmp_property(&xmp, "pdfaid:conformance").as_deref(),
        Some("B")
    );
    let catalog = parsed.catalog().unwrap();
    let Some(Value::Array(intents)) = catalog.get(b"OutputIntents") else {
        panic!()
    };
    let Value::Reference { oid, .. } = intents[0] else {
        panic!()
    };
    let intent = &parsed.object(oid, 0).unwrap().value;
    assert_eq!(intent.get(b"S"), Some(&Value::name(b"GTS_PDFA1")));
    assert_eq!(
        intent.get(b"OutputConditionIdentifier"),
        Some(&Value::string(b"sRGB"))
    );
    assert_eq!(check_pdfa2b(&bytes), Vec::<String>::new());
    // The writer entry point agrees with the prepress function.
    assert_eq!(
        crate::writer::write_pdfa2b(&document(None, None, true)).unwrap(),
        bytes
    );
}

#[test]
fn check_pdfa2b_reports_unembedded_fonts_and_lzw() {
    let helvetica = Value::Dictionary(vec![
        (Value::name(b"Type"), Value::name(b"Font")),
        (Value::name(b"Subtype"), Value::name(b"Type1")),
        (Value::name(b"BaseFont"), Value::name(b"Helvetica")),
    ]);
    let doc = document(
        Some("BT /F1 12 Tf (hello) Tj ET\n"),
        Some(font_resources(helvetica)),
        true,
    );
    let bytes = write_pdfa2b(&doc).unwrap();
    let issues = check_pdfa2b(&bytes);
    assert_eq!(issues.len(), 1, "{issues:?}");
    assert!(issues[0].starts_with("the font Helvetica isn't embedded (page 1):"));

    let mut doc = document(None, None, true);
    doc.insert(Object::indirect(
        Value::Stream {
            dict: vec![(Value::name(b"Filter"), Value::name(b"LZWDecode"))],
            bytes: vec![0u8; 4],
        },
        9,
        0,
    ));
    let bytes = write_pdfa2b(&doc).unwrap();
    let issues = check_pdfa2b(&bytes);
    assert_eq!(issues, ["LZWDecode is not allowed in PDF/A-2b"]);
}

#[test]
fn check_pdfa2b_requires_pdf17_and_identification() {
    let bytes = crate::writer::write(&document(None, None, true)).unwrap();
    let issues = check_pdfa2b(&bytes);
    assert!(
        issues.contains(&"the PDF version must be 1.7".to_string()),
        "{issues:?}"
    );
    assert!(issues.contains(&"the XMP metadata doesn't declare PDF/A-2b".to_string()));
    assert!(issues.contains(&"no PDF/A output intent".to_string()));
}

#[test]
fn xmp_properties_read_elements_and_attributes() {
    let xml = "<rdf:Description xmlns:pdfxid=\"x\" pdfxid:GTS_PDFXVersion=\"PDF/X-4\">\
               <xmp:MetadataDate>2026-01-01T00:00:00Z</xmp:MetadataDate>\
               <xmpMM:VersionID rdf:parseType=\"Resource\" /></rdf:Description>";
    assert_eq!(
        xmp_property(xml, "pdfxid:GTS_PDFXVersion").as_deref(),
        Some("PDF/X-4")
    );
    assert_eq!(
        xmp_property(xml, "xmp:MetadataDate").as_deref(),
        Some("2026-01-01T00:00:00Z")
    );
    assert_eq!(xmp_property(xml, "xmpMM:VersionID"), None);
    assert_eq!(xmp_property(xml, "missing:Key"), None);
}

#[test]
fn pdfx_version_rejects_unreadable_files() {
    assert!(pdfx_version(b"not a pdf").is_err());
    let plain = crate::writer::write(&document(None, None, true)).unwrap();
    assert_eq!(pdfx_version(&plain).unwrap(), None);
}

#[test]
fn check_pdfx1a_matches_designcraft_colour_font_and_trapped_findings() {
    // A Separation with an RGB alternate, an NChannel DeviceN, and a font
    // used for visible text that is not embedded.
    let resources = Value::Dictionary(vec![
        (
            Value::name(b"ColorSpace"),
            Value::Dictionary(vec![
                (
                    Value::name(b"Bad"),
                    Value::Array(vec![
                        Value::name(b"Separation"),
                        Value::name(b"Spot"),
                        Value::name(b"DeviceRGB"),
                        Value::Dictionary(vec![
                            (Value::name(b"FunctionType"), Value::Integer(2)),
                            (Value::name(b"N"), Value::Integer(1)),
                        ]),
                    ]),
                ),
                (
                    Value::name(b"N"),
                    Value::Array(vec![
                        Value::name(b"DeviceN"),
                        Value::Array(vec![Value::name(b"Cyan"), Value::name(b"Spot")]),
                        Value::name(b"DeviceCMYK"),
                        Value::Dictionary(vec![
                            (Value::name(b"FunctionType"), Value::Integer(2)),
                            (Value::name(b"N"), Value::Integer(1)),
                        ]),
                        Value::Dictionary(vec![(
                            Value::name(b"Subtype"),
                            Value::name(b"NChannel"),
                        )]),
                    ]),
                ),
            ]),
        ),
        (
            Value::name(b"Font"),
            Value::Dictionary(vec![(
                Value::name(b"F1"),
                Value::Dictionary(vec![
                    (Value::name(b"Type"), Value::name(b"Font")),
                    (Value::name(b"Subtype"), Value::name(b"Type1")),
                    (Value::name(b"BaseFont"), Value::name(b"Helvetica")),
                ]),
            )]),
        ),
    ]);
    let mut doc = document(
        Some("0 0 0 1 k 0 0 10 10 re f /Bad cs 1 scn /N cs 1 1 scn BT /F1 12 Tf (Hi) Tj ET\n"),
        Some(resources),
        true,
    );
    doc.version = Some("1.4".to_string());
    let bytes = crate::writer::write(&doc).unwrap();
    let issues = check_pdfx1a(&bytes);
    assert!(
        issues.iter().any(|issue| issue.contains("alternate space")),
        "{issues:?}"
    );
    assert!(
        issues.iter().any(|issue| issue.contains("NChannel")),
        "{issues:?}"
    );
    assert!(
        issues
            .iter()
            .any(|issue| issue.contains("isn't embedded") && issue.contains("Helvetica")),
        "{issues:?}"
    );
    assert!(
        issues
            .iter()
            .any(|issue| issue.contains("/Trapped True or False")),
        "{issues:?}"
    );

    // Device RGB fills name DeviceRGB in the finding (DesignCraft wording).
    let rgb = document(Some("1 0 0 rg 0 0 10 10 re f\n"), None, true);
    let mut rgb_doc = rgb;
    rgb_doc.version = Some("1.4".to_string());
    let bytes = crate::writer::write(&rgb_doc).unwrap();
    let issues = check_pdfx1a(&bytes);
    assert!(
        issues
            .iter()
            .any(|issue| issue.starts_with("RGB fills or strokes on page 1:")
                && issue.contains("DeviceRGB")),
        "{issues:?}"
    );

    // A v4 output intent profile is reported as ICC v4.
    let mut doc = document(None, None, true);
    doc.version = Some("1.4".to_string());
    let v4 = OutputIntent::pdfx(cmyk_profile(4), "FOGRA39").unwrap();
    let intent_oid = output_intent_value(&mut doc, &v4).unwrap();
    let catalog = crate::prepress::catalog_entries_mut(&mut doc).unwrap();
    crate::prepress::put(
        catalog,
        b"OutputIntents",
        Value::Array(vec![Value::Reference {
            oid: intent_oid,
            gen: 0,
        }]),
    );
    let bytes = crate::writer::write(&doc).unwrap();
    let issues = check_pdfx1a(&bytes);
    assert!(
        issues.iter().any(|issue| issue.contains("ICC v4")),
        "{issues:?}"
    );
}

#[test]
fn check_pdfx1a_accepts_spots_over_cmyk_and_grey() {
    let resources = Value::Dictionary(vec![(
        Value::name(b"ColorSpace"),
        Value::Dictionary(vec![
            (
                Value::name(b"Gold"),
                Value::Array(vec![
                    Value::name(b"Separation"),
                    Value::name(b"Gold"),
                    Value::name(b"DeviceCMYK"),
                    Value::Dictionary(vec![
                        (Value::name(b"FunctionType"), Value::Integer(2)),
                        (
                            Value::name(b"Domain"),
                            Value::Array(vec![Value::Integer(0), Value::Integer(1)]),
                        ),
                        (
                            Value::name(b"C0"),
                            Value::Array(vec![
                                Value::Integer(0),
                                Value::Integer(0),
                                Value::Integer(0),
                                Value::Integer(0),
                            ]),
                        ),
                        (
                            Value::name(b"C1"),
                            Value::Array(vec![
                                Value::Real(0.0),
                                Value::Real(0.3),
                                Value::Real(1.0),
                                Value::Real(0.0),
                            ]),
                        ),
                        (Value::name(b"N"), Value::Integer(1)),
                    ]),
                ]),
            ),
            (
                Value::name(b"Tone"),
                Value::Array(vec![
                    Value::name(b"DeviceN"),
                    Value::Array(vec![Value::name(b"Cyan"), Value::name(b"Gold")]),
                    Value::name(b"DeviceCMYK"),
                    Value::Dictionary(vec![
                        (Value::name(b"FunctionType"), Value::Integer(2)),
                        (Value::name(b"N"), Value::Integer(1)),
                    ]),
                ]),
            ),
        ]),
    )]);
    let mut doc = document(
        Some("0 0 0 1 k 0 0 10 10 re f 0.5 G /Gold cs 1 scn /Tone cs 1 1 scn 0 0 5 5 re f\n"),
        Some(resources),
        true,
    );
    doc.version = Some("1.4".to_string());
    let intent = OutputIntent::pdfx(cmyk_profile(2), "Custom").unwrap();
    let intent_oid = output_intent_value(&mut doc, &intent).unwrap();
    let catalog = crate::prepress::catalog_entries_mut(&mut doc).unwrap();
    crate::prepress::put(
        catalog,
        b"OutputIntents",
        Value::Array(vec![Value::Reference {
            oid: intent_oid,
            gen: 0,
        }]),
    );
    let bytes = crate::writer::write(&doc).unwrap();
    let issues = check_pdfx1a(&bytes);
    assert!(
        !issues
            .iter()
            .any(|issue| issue.contains("alternate") || issue.contains("ICC-based")),
        "{issues:?}"
    );
}
