//! End-to-end placed-PDF tests: synthetic multi-page source PDFs built with
//! the eikogram-pdf model/writer, placed into target documents through
//! [`place_pdf_page`], written, parsed back and inspected.

use eikogram_pdf::filters;
use eikogram_pdf::model::{Document, Object, Value};
use eikogram_pdf::prepress::{
    add_optional_content_group, axial_shading, check_pdfx4, page_boxes, place_pdf_page,
    placement_matrix, set_ext_gstate, set_ocg_property, set_page_boxes, write_pdfx4, Bleed,
    BlendMode, GraphicsState, InkGradientStop, InkSpace, Marks, OptionalContentGroup, OutputIntent,
    PlacedOcgPolicy, PlacedPdfOptions, PlacedPlacement, Rect, SourcePageBox,
};
use eikogram_pdf::writer::write_encrypted;
use eikogram_pdf::EncryptionOptions;

// --- fixture helpers -------------------------------------------------------

fn rect_array(rect: [f64; 4]) -> Value {
    Value::Array(rect.into_iter().map(Value::Real).collect())
}

fn array_numbers(value: &Value) -> Vec<f64> {
    let Value::Array(items) = value else {
        panic!("not an array: {value:?}");
    };
    items
        .iter()
        .map(|value| match value {
            Value::Integer(n) => *n as f64,
            Value::Real(n) => *n,
            other => panic!("not a number: {other:?}"),
        })
        .collect()
}

fn number(value: &Value) -> f64 {
    match value {
        Value::Integer(n) => *n as f64,
        Value::Real(n) => *n,
        other => panic!("not a number: {other:?}"),
    }
}

fn refs(value: Option<&Value>) -> Vec<i64> {
    match value {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| match item {
                Value::Reference { oid, .. } => Some(*oid),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn add_object(doc: &mut Document, value: Value) -> i64 {
    let oid = doc.objects.keys().copied().max().unwrap_or(0) + 1;
    doc.insert(Object::indirect(value, oid, 0));
    oid
}

fn set_page_entry(doc: &mut Document, page_oid: i64, key: &[u8], value: Value) {
    let Some(Object {
        value: Value::Dictionary(entries),
        ..
    }) = doc.objects.get_mut(&page_oid)
    else {
        panic!("page {page_oid} is not a dictionary");
    };
    entries.retain(|(k, _)| !matches!(k, Value::Name(n) if n == key));
    entries.push((Value::name(key), value));
}

fn page_resources_mut(doc: &mut Document, page_oid: i64) -> &mut Vec<(Value, Value)> {
    let Some(Object {
        value: Value::Dictionary(entries),
        ..
    }) = doc.objects.get_mut(&page_oid)
    else {
        panic!("page {page_oid} is not a dictionary");
    };
    if !entries
        .iter()
        .any(|(k, _)| matches!(k, Value::Name(n) if n == b"Resources"))
    {
        entries.push((Value::name(b"Resources"), Value::Dictionary(Vec::new())));
    }
    let index = entries
        .iter()
        .position(|(k, _)| matches!(k, Value::Name(n) if n == b"Resources"))
        .unwrap();
    match &mut entries[index].1 {
        Value::Dictionary(resources) => resources,
        _ => panic!("resources is not a dictionary"),
    }
}

fn set_page_resource(
    doc: &mut Document,
    page_oid: i64,
    category: &[u8],
    name: &[u8],
    value: Value,
) {
    let resources = page_resources_mut(doc, page_oid);
    let index = resources
        .iter()
        .position(|(k, _)| matches!(k, Value::Name(n) if n == category));
    let entries = match index {
        Some(index) => match &mut resources[index].1 {
            Value::Dictionary(entries) => entries,
            _ => panic!("resource category is not a dictionary"),
        },
        None => {
            resources.push((Value::name(category), Value::Dictionary(Vec::new())));
            let last = resources.len() - 1;
            match &mut resources[last].1 {
                Value::Dictionary(entries) => entries,
                _ => panic!("resource category is not a dictionary"),
            }
        }
    };
    entries.retain(|(k, _)| !matches!(k, Value::Name(n) if n == name));
    entries.push((Value::name(name), value));
}

fn set_page_content(doc: &mut Document, page_oid: i64, content: &[u8]) {
    let stream_oid = add_object(
        doc,
        Value::Stream {
            dict: Vec::new(),
            bytes: content.to_vec(),
        },
    );
    set_page_entry(
        doc,
        page_oid,
        b"Contents",
        Value::Reference {
            oid: stream_oid,
            gen: 0,
        },
    );
}

/// Build a document with `page_media.len()` empty pages. Returns the
/// document and each page's object number.
fn new_document(page_media: &[[f64; 4]]) -> (Document, Vec<i64>) {
    let mut doc = Document::default();
    doc.insert(Object::indirect(
        Value::Dictionary(vec![
            (Value::name(b"Type"), Value::name(b"Catalog")),
            (Value::name(b"Pages"), Value::Reference { oid: 2, gen: 0 }),
        ]),
        1,
        0,
    ));
    doc.insert(Object::indirect(Value::Dictionary(Vec::new()), 2, 0));
    let mut page_oids = Vec::new();
    let mut kids = Vec::new();
    for media in page_media {
        let oid = add_object(
            &mut doc,
            Value::Dictionary(vec![
                (Value::name(b"Type"), Value::name(b"Page")),
                (Value::name(b"Parent"), Value::Reference { oid: 2, gen: 0 }),
                (Value::name(b"MediaBox"), rect_array(*media)),
            ]),
        );
        page_oids.push(oid);
        kids.push(Value::Reference { oid, gen: 0 });
    }
    doc.objects.get_mut(&2).unwrap().value = Value::Dictionary(vec![
        (Value::name(b"Type"), Value::name(b"Pages")),
        (Value::name(b"Kids"), Value::Array(kids)),
        (
            Value::name(b"Count"),
            Value::Integer(page_media.len() as i64),
        ),
    ]);
    doc.trailer = Some(Value::Dictionary(vec![(
        Value::name(b"Root"),
        Value::Reference { oid: 1, gen: 0 },
    )]));
    (doc, page_oids)
}

fn target_document() -> Document {
    let (doc, _) = new_document(&[[0.0, 0.0, 300.0, 300.0]]);
    doc
}

fn cmyk_profile() -> Vec<u8> {
    let mut profile = vec![0u8; 132];
    profile[8] = 2;
    profile[12..16].copy_from_slice(b"prtr");
    profile[16..20].copy_from_slice(b"CMYK");
    profile[36..40].copy_from_slice(b"acsp");
    profile
}

fn stops() -> [InkGradientStop; 2] {
    [
        InkGradientStop {
            offset: 0.0,
            tints: vec![1.0, 0.0, 0.0, 0.0],
            opacity: 1.0,
        },
        InkGradientStop {
            offset: 1.0,
            tints: vec![0.0, 0.0, 1.0, 0.0],
            opacity: 1.0,
        },
    ]
}

fn catalog_ocg_names(doc: &Document) -> Vec<Vec<u8>> {
    let Some(properties) = doc
        .catalog()
        .and_then(|catalog| catalog.get(b"OCProperties"))
    else {
        return Vec::new();
    };
    let Some(Value::Array(groups)) = properties.get(b"OCGs") else {
        return Vec::new();
    };
    groups
        .iter()
        .filter_map(|group| match group {
            Value::Reference { oid, gen } => doc.object(*oid, *gen),
            _ => None,
        })
        .filter_map(|object| match &object.value {
            Value::Dictionary(entries) => entries.iter().find_map(|(k, v)| {
                if matches!(k, Value::Name(n) if n == b"Name") {
                    match v {
                        Value::LiteralString(bytes) | Value::HexString(bytes) => {
                            Some(bytes.clone())
                        }
                        _ => None,
                    }
                } else {
                    None
                }
            }),
            _ => None,
        })
        .collect()
}

fn catalog_lists(doc: &Document) -> (Vec<i64>, Vec<i64>, Vec<i64>) {
    let properties = doc
        .catalog()
        .and_then(|catalog| catalog.get(b"OCProperties"))
        .expect("OCProperties");
    let config = properties.get(b"D").expect("default config");
    (
        refs(config.get(b"ON")),
        refs(config.get(b"OFF")),
        refs(config.get(b"Order")),
    )
}

fn form_stream<'a>(doc: &'a Document, page_index: usize, name: &[u8]) -> &'a Value {
    doc.page(page_index)
        .expect("page")
        .xobject(name)
        .expect("XObject resource")
}

fn form_resources_of<'a>(doc: &'a Document, form: &'a Value) -> &'a Value {
    resolve(doc, form.get(b"Resources").unwrap())
}

fn form_content(form: &Value) -> Vec<u8> {
    let Value::Stream { dict, bytes } = form else {
        panic!("form is not a stream: {form:?}");
    };
    filters::decode_stream(dict, bytes).expect("form content decodes")
}

fn decoded_stream(value: &Value) -> Vec<u8> {
    let Value::Stream { dict, bytes } = value else {
        panic!("not a stream: {value:?}");
    };
    filters::decode_stream(dict, bytes).expect("stream decodes")
}

fn resolve<'a>(doc: &'a Document, value: &'a Value) -> &'a Value {
    let mut current = value;
    for _ in 0..8 {
        match current {
            Value::Reference { oid, gen } => match doc.object(*oid, *gen) {
                Some(object) => current = &object.value,
                None => return current,
            },
            _ => return current,
        }
    }
    current
}

fn resource<'a>(
    doc: &'a Document,
    resources: &'a Value,
    category: &[u8],
    name: &[u8],
) -> &'a Value {
    let resources = resolve(doc, resources);
    let category = resolve(doc, resources.get(category).expect("resource category"));
    resolve(doc, category.get(name).expect("named resource"))
}

// --- tests -----------------------------------------------------------------

#[test]
fn places_a_multipage_vector_page_as_a_form_xobject_with_resources() {
    // Source: two pages. Page 0 is unrelated; page 1 carries a vector page
    // with a font (with embedded font file), an image, an ExtGState, a
    // shading pattern, a tiling pattern, and two OCG layers.
    let (mut source, source_pages) =
        new_document(&[[0.0, 0.0, 50.0, 50.0], [0.0, 0.0, 200.0, 100.0]]);
    set_page_content(&mut source, source_pages[0], b"0 0 m 10 10 l S");
    set_page_entry(
        &mut source,
        source_pages[1],
        b"CropBox",
        rect_array([10.0, 20.0, 190.0, 80.0]),
    );
    let page_content = b"q /Im1 Do Q\n/GS1 gs\n/Pattern cs /P1 scn 0 0 20 20 re f\n\
/Pattern cs /T1 scn 0 0 5 5 re f\n/CS1 cs 0.5 scn 0 0 5 5 re f\n\
BT /F1 12 Tf (Placed) Tj ET\n\
/OC /OC1 BDC 1 0 0 rg 0 0 10 10 re f EMC\n/OC /OC2 BDC 0 1 0 rg 10 0 10 10 re f EMC\n";
    set_page_content(&mut source, source_pages[1], page_content);

    // Font F1 with a descriptor and embedded font file stream.
    let font_file_oid = add_object(
        &mut source,
        Value::Stream {
            dict: vec![(
                Value::name(b"Length1"),
                Value::Integer(b"FONTBYTES".len() as i64),
            )],
            bytes: b"FONTBYTES".to_vec(),
        },
    );
    let descriptor_oid = add_object(
        &mut source,
        Value::Dictionary(vec![
            (Value::name(b"Type"), Value::name(b"FontDescriptor")),
            (Value::name(b"FontName"), Value::name(b"Helvetica")),
            (Value::name(b"Flags"), Value::Integer(32)),
            (
                Value::name(b"FontBBox"),
                Value::Array(vec![
                    Value::Integer(-166),
                    Value::Integer(-225),
                    Value::Integer(1000),
                    Value::Integer(931),
                ]),
            ),
            (Value::name(b"ItalicAngle"), Value::Integer(0)),
            (Value::name(b"Ascent"), Value::Integer(718)),
            (Value::name(b"Descent"), Value::Integer(-207)),
            (Value::name(b"CapHeight"), Value::Integer(718)),
            (Value::name(b"StemV"), Value::Integer(88)),
            (
                Value::name(b"FontFile2"),
                Value::Reference {
                    oid: font_file_oid,
                    gen: 0,
                },
            ),
        ]),
    );
    let font_oid = add_object(
        &mut source,
        Value::Dictionary(vec![
            (Value::name(b"Type"), Value::name(b"Font")),
            (Value::name(b"Subtype"), Value::name(b"Type1")),
            (Value::name(b"BaseFont"), Value::name(b"Helvetica")),
            (
                Value::name(b"FontDescriptor"),
                Value::Reference {
                    oid: descriptor_oid,
                    gen: 0,
                },
            ),
        ]),
    );
    set_page_resource(
        &mut source,
        source_pages[1],
        b"Font",
        b"F1",
        Value::Reference {
            oid: font_oid,
            gen: 0,
        },
    );

    // Image Im1: a 2x2 DeviceRGB image stream.
    let image_bytes: Vec<u8> = (0..12).collect();
    let image_oid = add_object(
        &mut source,
        Value::Stream {
            dict: vec![
                (Value::name(b"Type"), Value::name(b"XObject")),
                (Value::name(b"Subtype"), Value::name(b"Image")),
                (Value::name(b"Width"), Value::Integer(2)),
                (Value::name(b"Height"), Value::Integer(2)),
                (Value::name(b"ColorSpace"), Value::name(b"DeviceRGB")),
                (Value::name(b"BitsPerComponent"), Value::Integer(8)),
            ],
            bytes: image_bytes.clone(),
        },
    );
    set_page_resource(
        &mut source,
        source_pages[1],
        b"XObject",
        b"Im1",
        Value::Reference {
            oid: image_oid,
            gen: 0,
        },
    );

    // ExtGState GS1 through the public prepress helper.
    let gs_oid = set_ext_gstate(
        &mut source,
        1,
        b"GS1",
        &GraphicsState::overprint(true, false).with_blend_mode(BlendMode::Multiply),
    )
    .unwrap();

    // Shading pattern P1 through the public helper.
    let shading = axial_shading(
        &mut source,
        &InkSpace::DeviceCmyk,
        [0.0, 0.0, 20.0, 0.0],
        &stops(),
        [true, true],
    )
    .unwrap();
    let _pattern_oid =
        eikogram_pdf::prepress::set_page_shading_pattern(&mut source, 1, b"P1", shading, None)
            .unwrap();

    // Tiling pattern T1 with its own resources.
    let tiling_oid = add_object(
        &mut source,
        Value::Stream {
            dict: vec![
                (Value::name(b"Type"), Value::name(b"Pattern")),
                (Value::name(b"PatternType"), Value::Integer(1)),
                (Value::name(b"PaintType"), Value::Integer(1)),
                (Value::name(b"TilingType"), Value::Integer(1)),
                (
                    Value::name(b"BBox"),
                    Value::Array(vec![
                        Value::Integer(0),
                        Value::Integer(0),
                        Value::Integer(10),
                        Value::Integer(10),
                    ]),
                ),
                (Value::name(b"XStep"), Value::Integer(10)),
                (Value::name(b"YStep"), Value::Integer(10)),
                (
                    Value::name(b"Resources"),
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
                ),
            ],
            bytes: b"/GS1 gs 0 0 10 10 re f".to_vec(),
        },
    );
    set_page_resource(
        &mut source,
        source_pages[1],
        b"Pattern",
        b"T1",
        Value::Reference {
            oid: tiling_oid,
            gen: 0,
        },
    );

    // Separation colour space CS1 over an indirect tint transform function.
    let tint_function = add_object(
        &mut source,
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
                    Value::Integer(1),
                    Value::Integer(0),
                    Value::Integer(0),
                    Value::Integer(0),
                ]),
            ),
            (Value::name(b"N"), Value::Integer(1)),
        ]),
    );
    let separation_oid = add_object(
        &mut source,
        Value::Array(vec![
            Value::name(b"Separation"),
            Value::name(b"Spot"),
            Value::name(b"DeviceCMYK"),
            Value::Reference {
                oid: tint_function,
                gen: 0,
            },
        ]),
    );
    set_page_resource(
        &mut source,
        source_pages[1],
        b"ColorSpace",
        b"CS1",
        Value::Reference {
            oid: separation_oid,
            gen: 0,
        },
    );

    // Optional-content layers in the source: Layer A visible, Layer B hidden.
    let layer_a =
        add_optional_content_group(&mut source, &OptionalContentGroup::new("Layer A")).unwrap();
    let layer_b =
        add_optional_content_group(&mut source, &OptionalContentGroup::new("Layer B").hidden())
            .unwrap();
    set_ocg_property(&mut source, 1, b"OC1", layer_a).unwrap();
    set_ocg_property(&mut source, 1, b"OC2", layer_b).unwrap();

    let source_bytes = eikogram_pdf::writer::write(&source).unwrap();

    // Target with an existing OCG that must survive.
    let mut target = target_document();
    let existing =
        add_optional_content_group(&mut target, &OptionalContentGroup::new("Existing layer"))
            .unwrap();
    let target_page_oid = target.page(0).unwrap().oid().unwrap();

    let placement = PlacedPlacement::Fit(Rect::new(20.0, 30.0, 200.0, 230.0));
    let report = place_pdf_page(
        &mut target,
        0,
        &source_bytes,
        1,
        placement,
        &PlacedPdfOptions::default(),
    )
    .unwrap();

    assert_eq!(report.source_box, Rect::new(10.0, 20.0, 190.0, 80.0));
    assert_eq!(report.resource_name, b"Fm1".to_vec());
    assert_eq!(report.source_size, (180.0, 60.0));
    assert_eq!(report.display_size, (180.0, 60.0));
    assert_eq!(report.rotation, 0);
    assert_eq!(report.user_unit, 1.0);
    assert_eq!(report.source_version.as_deref(), Some("2.0"));
    assert_eq!(report.target_version, "2.0");
    assert!(report.relabelled_version.is_none());
    // Fit into 180x200 with a 180x60 source: scale 1, centred vertically.
    assert_eq!(report.matrix, [1.0, 0.0, 0.0, 1.0, 10.0, 80.0]);
    assert!((report.placed_box.x0 - 20.0).abs() < 1e-9);
    assert!((report.placed_box.y0 - 100.0).abs() < 1e-9);
    assert!((report.placed_box.x1 - 200.0).abs() < 1e-9);
    assert!((report.placed_box.y1 - 160.0).abs() < 1e-9);
    assert!(report.losses.is_faithful(), "{:?}", report.losses);

    // OCGs: existing kept, two imported, hidden state preserved, layer names kept.
    assert_eq!(report.ocgs.len(), 2);
    assert_eq!(
        catalog_ocg_names(&target),
        vec![
            b"Existing layer".to_vec(),
            b"Layer A".to_vec(),
            b"Layer B".to_vec(),
        ]
    );
    let imported_a = report
        .ocgs
        .iter()
        .find(|ocg| ocg.name == "Layer A")
        .unwrap();
    let imported_b = report
        .ocgs
        .iter()
        .find(|ocg| ocg.name == "Layer B")
        .unwrap();
    assert!(imported_a.visible);
    assert!(!imported_b.visible);
    assert_ne!(imported_a.source_oid, imported_a.target_oid);
    let (on, off, order) = catalog_lists(&target);
    assert!(on.contains(&existing));
    assert!(on.contains(&imported_a.target_oid));
    assert!(off.contains(&imported_b.target_oid));
    assert!(!on.contains(&imported_b.target_oid));
    assert!(order.contains(&existing));
    assert!(order.contains(&imported_a.target_oid));
    assert!(order.contains(&imported_b.target_oid));

    // Target page resources and appended Do content.
    assert!(target.page(0).unwrap().xobject(b"Fm1").is_some());
    let page = target.page(0).unwrap();
    assert_eq!(page.oid(), Some(target_page_oid));

    // Round-trip through the writer and parser.
    let target_bytes = eikogram_pdf::writer::write(&target).unwrap();
    let parsed = eikogram_pdf::parse(&target_bytes).unwrap();
    let form = form_stream(&parsed, 0, b"Fm1");
    let Value::Stream { dict, .. } = form else {
        panic!("form must be a stream");
    };
    assert_eq!(
        dict.iter()
            .find(|(k, _)| matches!(k, Value::Name(n) if n == b"Type"))
            .map(|(_, v)| v),
        Some(&Value::name(b"XObject"))
    );
    assert_eq!(form.get(b"Subtype"), Some(&Value::name(b"Form")));
    assert_eq!(
        array_numbers(form.get(b"BBox").unwrap()),
        vec![10.0, 20.0, 190.0, 80.0]
    );
    assert_eq!(
        array_numbers(form.get(b"Matrix").unwrap()),
        vec![1.0, 0.0, 0.0, 1.0, 10.0, 80.0]
    );

    // Cloned resources: font (+ descriptor + font file), image, ExtGState,
    // shading pattern, tiling pattern, and Properties.
    let form_resources = resolve(&parsed, form.get(b"Resources").unwrap());
    let font = resource(&parsed, form_resources, b"Font", b"F1");
    assert_eq!(font.get(b"BaseFont"), Some(&Value::name(b"Helvetica")));
    let descriptor = resolve(&parsed, font.get(b"FontDescriptor").unwrap());
    let font_file = resolve(&parsed, descriptor.get(b"FontFile2").unwrap());
    assert_eq!(decoded_stream(font_file), b"FONTBYTES");
    let image = resource(&parsed, form_resources, b"XObject", b"Im1");
    assert_eq!(image.get(b"Subtype"), Some(&Value::name(b"Image")));
    assert_eq!(decoded_stream(image), image_bytes);
    let gs = resource(&parsed, form_resources, b"ExtGState", b"GS1");
    assert_eq!(gs.get(b"BM"), Some(&Value::name(b"Multiply")));
    assert_eq!(gs.get(b"op"), Some(&Value::Boolean(true)));
    let shading_pattern = resource(&parsed, form_resources, b"Pattern", b"P1");
    assert_eq!(
        shading_pattern.get(b"PatternType"),
        Some(&Value::Integer(2))
    );
    let tiling = resource(&parsed, form_resources, b"Pattern", b"T1");
    assert_eq!(tiling.get(b"PatternType"), Some(&Value::Integer(1)));
    assert_eq!(decoded_stream(tiling), b"/GS1 gs 0 0 10 10 re f");
    let tiling_resources = resolve(&parsed, tiling.get(b"Resources").unwrap());
    let tiling_gs = resource(&parsed, tiling_resources, b"ExtGState", b"GS1");
    assert_eq!(tiling_gs.get(b"BM"), Some(&Value::name(b"Multiply")));
    let separation = resource(&parsed, form_resources, b"ColorSpace", b"CS1");
    let Value::Array(separation_items) = separation else {
        panic!("Separation colour space is not an array");
    };
    assert_eq!(separation_items[0], Value::name(b"Separation"));
    assert_eq!(separation_items[1], Value::name(b"Spot"));
    assert_eq!(separation_items[2], Value::name(b"DeviceCMYK"));
    let cloned_tint = resolve(&parsed, &separation_items[3]);
    assert_eq!(cloned_tint.get(b"FunctionType"), Some(&Value::Integer(2)));
    let cloned_tint_oid = match &separation_items[3] {
        Value::Reference { oid, .. } => *oid,
        other => panic!("tint function is not a reference: {other:?}"),
    };
    assert!(cloned_tint_oid > 3);

    // The font file and image are cloned into the target's own object
    // range (the target had objects 1-3 before placement).
    let cloned_font_file_oid = match descriptor.get(b"FontFile2") {
        Some(Value::Reference { oid, .. }) => *oid,
        other => panic!("font file is not a reference: {other:?}"),
    };
    assert!(cloned_font_file_oid > 3);
    let _ = (font_file_oid, image_oid);
    let cloned_image_oid = match resolve(&parsed, form_resources)
        .get(b"XObject")
        .and_then(|value| resolve(&parsed, value).get(b"Im1"))
    {
        Some(Value::Reference { oid, .. }) => *oid,
        other => panic!("image is not a reference: {other:?}"),
    };
    assert!(cloned_image_oid > 3);
    assert_ne!(cloned_image_oid, cloned_font_file_oid);

    // OCG Properties in the form point at the new target OCGs.
    let properties = resolve(&parsed, form_resources.get(b"Properties").unwrap());
    let oc1 = resolve(&parsed, properties.get(b"OC1").unwrap());
    assert_eq!(oc1.get(b"Type"), Some(&Value::name(b"OCG")));
    assert_eq!(oc1.get(b"Name"), Some(&Value::string(b"Layer A")));
    let oc2 = resolve(&parsed, properties.get(b"OC2").unwrap());
    assert_eq!(oc2.get(b"Name"), Some(&Value::string(b"Layer B")));

    // Form content is the source page 1 content, not page 0.
    let content = form_content(form);
    assert_eq!(content, page_content.to_vec());

    // Appended draw content on the target page.
    let page_content_bytes = parsed.page(0).unwrap().content_bytes().unwrap();
    let text = String::from_utf8_lossy(&page_content_bytes);
    assert!(text.contains("/Fm1 Do"), "{text}");

    // Source object numbers are never reused/dangling in the target.
    assert!(target_bytes.windows(b"FONTBYTES".len()).count() > 0);
}

#[test]
fn rotation_user_unit_and_placement_modes_shape_the_matrix() {
    let (mut source, source_pages) = new_document(&[[0.0, 0.0, 100.0, 50.0]]);
    set_page_content(&mut source, source_pages[0], b"0 0 m 10 10 l S");
    set_page_entry(&mut source, source_pages[0], b"Rotate", Value::Integer(90));
    set_page_entry(&mut source, source_pages[0], b"UserUnit", Value::Real(2.0));
    let source_bytes = eikogram_pdf::writer::write(&source).unwrap();

    // Natural placement: 100x50 units with UserUnit 2 is 200x100 points;
    // Rotate 90 swaps to 100x200; scale 1 with F = 2.
    let mut target = target_document();
    let report = place_pdf_page(
        &mut target,
        0,
        &source_bytes,
        0,
        PlacedPlacement::natural(10.0, 20.0),
        &PlacedPdfOptions::default(),
    )
    .unwrap();
    assert_eq!(report.rotation, 90);
    assert_eq!(report.user_unit, 2.0);
    assert_eq!(report.source_size, (100.0, 50.0));
    assert_eq!(report.display_size, (100.0, 200.0));
    assert_eq!(report.matrix, [0.0, -2.0, 2.0, 0.0, 10.0, 220.0]);
    assert!((report.placed_box.x0 - 10.0).abs() < 1e-9);
    assert!((report.placed_box.y0 - 20.0).abs() < 1e-9);
    assert!((report.placed_box.x1 - 110.0).abs() < 1e-9);
    assert!((report.placed_box.y1 - 220.0).abs() < 1e-9);
    assert!(report.cloned_objects >= 1);

    // The written Form carries the same Matrix and BBox.
    let bytes = eikogram_pdf::writer::write(&target).unwrap();
    let parsed = eikogram_pdf::parse(&bytes).unwrap();
    let form = form_stream(&parsed, 0, b"Fm1");
    assert_eq!(
        array_numbers(form.get(b"Matrix").unwrap()),
        vec![0.0, -2.0, 2.0, 0.0, 10.0, 220.0]
    );
    assert_eq!(
        array_numbers(form.get(b"BBox").unwrap()),
        vec![0.0, 0.0, 100.0, 50.0]
    );

    // Ignoring the source /Rotate places the page unrotated.
    let mut target = target_document();
    let options = PlacedPdfOptions::default();
    let options = PlacedPdfOptions {
        apply_page_rotation: false,
        ..options
    };
    let report = place_pdf_page(
        &mut target,
        0,
        &source_bytes,
        0,
        PlacedPlacement::Fit(Rect::new(0.0, 0.0, 100.0, 50.0)),
        &options,
    )
    .unwrap();
    assert_eq!(report.rotation, 0);
    assert_eq!(report.matrix, [1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);

    // Extra rotation stacks on top of the source /Rotate.
    let mut target = target_document();
    let options = PlacedPdfOptions::default().with_rotation(90);
    let report = place_pdf_page(
        &mut target,
        0,
        &source_bytes,
        0,
        PlacedPlacement::Stretch(Rect::new(0.0, 0.0, 50.0, 100.0)),
        &options,
    )
    .unwrap();
    assert_eq!(report.rotation, 180);
    // 180 rotation, stretch to 50x100: source box 100x50 scaled 0.5 x 2.0.
    assert_eq!(report.matrix, [-0.5, 0.0, 0.0, -2.0, 50.0, 100.0]);

    // Non-zero box origin is mapped into the placement rectangle.
    let (mut source, source_pages) = new_document(&[[10.0, 20.0, 110.0, 70.0]]);
    set_page_content(&mut source, source_pages[0], b"0 0 m 1 1 l S");
    let source_bytes = eikogram_pdf::writer::write(&source).unwrap();
    let mut target = target_document();
    let report = place_pdf_page(
        &mut target,
        0,
        &source_bytes,
        0,
        PlacedPlacement::Fit(Rect::new(0.0, 0.0, 100.0, 50.0)),
        &PlacedPdfOptions::default(),
    )
    .unwrap();
    assert_eq!(report.matrix, [1.0, 0.0, 0.0, 1.0, -10.0, -20.0]);
    assert_eq!(report.bbox, [10.0, 20.0, 110.0, 70.0]);

    // Source box selection: TrimBox when asked, CropBox fallback to MediaBox.
    let (mut source, source_pages) = new_document(&[[0.0, 0.0, 100.0, 100.0]]);
    set_page_content(&mut source, source_pages[0], b"0 0 m 1 1 l S");
    set_page_entry(
        &mut source,
        source_pages[0],
        b"TrimBox",
        rect_array([10.0, 10.0, 90.0, 90.0]),
    );
    let source_bytes = eikogram_pdf::writer::write(&source).unwrap();
    let mut target = target_document();
    let options = PlacedPdfOptions::default().with_source_box(SourcePageBox::Trim);
    let report = place_pdf_page(
        &mut target,
        0,
        &source_bytes,
        0,
        PlacedPlacement::Fit(Rect::new(0.0, 0.0, 80.0, 80.0)),
        &options,
    )
    .unwrap();
    assert_eq!(report.source_box, Rect::new(10.0, 10.0, 90.0, 90.0));
    assert_eq!(report.matrix, [1.0, 0.0, 0.0, 1.0, -10.0, -10.0]);
}

#[test]
fn ocg_import_visible_flatten_and_name_collisions() {
    let (mut source, source_pages) = new_document(&[[0.0, 0.0, 100.0, 100.0]]);
    set_page_content(
        &mut source,
        source_pages[0],
        b"/OC /OC1 BDC 0 0 10 10 re f EMC\n/OC /OC2 BDC 10 0 10 10 re f EMC\n",
    );
    let layer_a =
        add_optional_content_group(&mut source, &OptionalContentGroup::new("Layer A")).unwrap();
    let layer_b =
        add_optional_content_group(&mut source, &OptionalContentGroup::new("Layer B").hidden())
            .unwrap();
    set_ocg_property(&mut source, 0, b"OC1", layer_a).unwrap();
    set_ocg_property(&mut source, 0, b"OC2", layer_b).unwrap();
    let source_bytes = eikogram_pdf::writer::write(&source).unwrap();

    // Visible policy: both imported groups start ON.
    let mut target = target_document();
    add_optional_content_group(&mut target, &OptionalContentGroup::new("Existing")).unwrap();
    let options = PlacedPdfOptions::default().with_ocg(PlacedOcgPolicy::Visible);
    let report = place_pdf_page(
        &mut target,
        0,
        &source_bytes,
        0,
        PlacedPlacement::Fit(Rect::new(0.0, 0.0, 100.0, 100.0)),
        &options,
    )
    .unwrap();
    assert_eq!(report.ocgs.len(), 2);
    assert!(report.ocgs.iter().all(|ocg| ocg.visible));
    let (on, off, _) = catalog_lists(&target);
    for ocg in &report.ocgs {
        assert!(on.contains(&ocg.target_oid));
        assert!(!off.contains(&ocg.target_oid));
    }

    // Flatten policy: no new OCGs, OCG marked content rewritten to BMC,
    // OCG properties dropped, and the target's existing layer untouched.
    let mut target = target_document();
    let existing =
        add_optional_content_group(&mut target, &OptionalContentGroup::new("Existing")).unwrap();
    let (on_before, off_before, order_before) = catalog_lists(&target);
    let options = PlacedPdfOptions::default().with_ocg(PlacedOcgPolicy::Flatten);
    let report = place_pdf_page(
        &mut target,
        0,
        &source_bytes,
        0,
        PlacedPlacement::Fit(Rect::new(0.0, 0.0, 100.0, 100.0)),
        &options,
    )
    .unwrap();
    assert!(report.ocgs.is_empty());
    assert_eq!(catalog_ocg_names(&target), vec![b"Existing".to_vec()]);
    assert_eq!(
        catalog_lists(&target),
        (on_before, off_before, order_before)
    );
    assert!(catalog_lists(&target).0.contains(&existing));
    let bytes = eikogram_pdf::writer::write(&target).unwrap();
    let parsed = eikogram_pdf::parse(&bytes).unwrap();
    let form = form_stream(&parsed, 0, b"Fm1");
    let content = String::from_utf8(form_content(form)).unwrap();
    assert!(content.contains("/OC BMC"), "{content}");
    assert!(!content.contains("/OC1"));
    assert!(!content.contains("/OC2"));
    let form_resources = resolve(&parsed, form.get(b"Resources").unwrap());
    assert!(
        form_resources.get(b"Properties").is_none(),
        "OCG properties should be dropped when flattening: {form_resources:?}"
    );

    // Duplicate layer names against the target get a deterministic suffix.
    let (mut source, source_pages) = new_document(&[[0.0, 0.0, 50.0, 50.0]]);
    set_page_content(
        &mut source,
        source_pages[0],
        b"/OC /OC1 BDC 0 0 5 5 re f EMC",
    );
    let same =
        add_optional_content_group(&mut source, &OptionalContentGroup::new("Existing")).unwrap();
    set_ocg_property(&mut source, 0, b"OC1", same).unwrap();
    let source_bytes = eikogram_pdf::writer::write(&source).unwrap();
    let mut target = target_document();
    add_optional_content_group(&mut target, &OptionalContentGroup::new("Existing")).unwrap();
    let report = place_pdf_page(
        &mut target,
        0,
        &source_bytes,
        0,
        PlacedPlacement::Fit(Rect::new(0.0, 0.0, 50.0, 50.0)),
        &PlacedPdfOptions::default(),
    )
    .unwrap();
    assert_eq!(report.ocgs.len(), 1);
    assert!(report.ocgs[0].renamed);
    assert_eq!(report.ocgs[0].source_name, "Existing");
    assert_eq!(report.ocgs[0].name, "Existing (2)");
    assert_eq!(
        catalog_ocg_names(&target),
        vec![b"Existing".to_vec(), b"Existing (2)".to_vec()]
    );
    assert!(report
        .warnings
        .iter()
        .any(|warning| warning.contains("renamed")));

    // Crate-helper marked-content syntax (`/OC1 BDC` from `wrap_ocg_content`)
    // is also flattened, using the known OCG property resource names.
    let (mut source, source_pages) = new_document(&[[0.0, 0.0, 50.0, 50.0]]);
    let wrapped = eikogram_pdf::prepress::wrap_ocg_content("OC1", b"0 0 5 5 re f");
    set_page_content(&mut source, source_pages[0], &wrapped);
    let layer =
        add_optional_content_group(&mut source, &OptionalContentGroup::new("Layer")).unwrap();
    set_ocg_property(&mut source, 0, b"OC1", layer).unwrap();
    let helper_source = eikogram_pdf::writer::write(&source).unwrap();
    // Import keeps the helper syntax and imports the layer.
    let mut target = target_document();
    let report = place_pdf_page(
        &mut target,
        0,
        &helper_source,
        0,
        PlacedPlacement::Fit(Rect::new(0.0, 0.0, 50.0, 50.0)),
        &PlacedPdfOptions::default(),
    )
    .unwrap();
    assert_eq!(report.ocgs.len(), 1);
    let bytes = eikogram_pdf::writer::write(&target).unwrap();
    let parsed = eikogram_pdf::parse(&bytes).unwrap();
    let form = form_stream(&parsed, 0, b"Fm1");
    assert!(String::from_utf8(form_content(form))
        .unwrap()
        .contains("/OC1 BDC"));
    // Flatten rewrites it to BMC.
    let mut target = target_document();
    place_pdf_page(
        &mut target,
        0,
        &helper_source,
        0,
        PlacedPlacement::Fit(Rect::new(0.0, 0.0, 50.0, 50.0)),
        &PlacedPdfOptions::default().with_ocg(PlacedOcgPolicy::Flatten),
    )
    .unwrap();
    let bytes = eikogram_pdf::writer::write(&target).unwrap();
    let parsed = eikogram_pdf::parse(&bytes).unwrap();
    let form = form_stream(&parsed, 0, b"Fm1");
    let content = String::from_utf8(form_content(form)).unwrap();
    assert!(content.contains("/OC1 BMC"), "{content}");
    assert!(!content.contains("BDC"), "{content}");

    // An optional-content membership dictionary (/OCMD) is cloned and its
    // OCG array points at the imported target OCG.
    let (mut source, source_pages) = new_document(&[[0.0, 0.0, 50.0, 50.0]]);
    set_page_content(
        &mut source,
        source_pages[0],
        b"/OC /OC3 BDC 0 0 5 5 re f EMC",
    );
    let member =
        add_optional_content_group(&mut source, &OptionalContentGroup::new("Member")).unwrap();
    let ocmd = add_object(
        &mut source,
        Value::Dictionary(vec![
            (Value::name(b"Type"), Value::name(b"OCMD")),
            (
                Value::name(b"OCGs"),
                Value::Array(vec![Value::Reference {
                    oid: member,
                    gen: 0,
                }]),
            ),
            (Value::name(b"P"), Value::name(b"AllOn")),
        ]),
    );
    set_page_resource(
        &mut source,
        source_pages[0],
        b"Properties",
        b"OC3",
        Value::Reference { oid: ocmd, gen: 0 },
    );
    let ocmd_bytes = eikogram_pdf::writer::write(&source).unwrap();
    let mut target = target_document();
    let report = place_pdf_page(
        &mut target,
        0,
        &ocmd_bytes,
        0,
        PlacedPlacement::Fit(Rect::new(0.0, 0.0, 50.0, 50.0)),
        &PlacedPdfOptions::default(),
    )
    .unwrap();
    assert_eq!(report.ocgs.len(), 1);
    assert_eq!(report.ocgs[0].name, "Member");
    let bytes = eikogram_pdf::writer::write(&target).unwrap();
    let parsed = eikogram_pdf::parse(&bytes).unwrap();
    let form = form_stream(&parsed, 0, b"Fm1");
    let form_resources = form_resources_of(&parsed, form);
    let properties = resolve(&parsed, form_resources.get(b"Properties").unwrap());
    let cloned_ocmd = resolve(&parsed, properties.get(b"OC3").unwrap());
    assert_eq!(cloned_ocmd.get(b"Type"), Some(&Value::name(b"OCMD")));
    assert_eq!(cloned_ocmd.get(b"P"), Some(&Value::name(b"AllOn")));
    assert_eq!(
        refs(cloned_ocmd.get(b"OCGs")),
        vec![report.ocgs[0].target_oid]
    );

    // Source /OCProperties /Configs and /D /AS are not merged; each is a
    // loud loss entry.
    let (mut source, source_pages) = new_document(&[[0.0, 0.0, 20.0, 20.0]]);
    set_page_content(
        &mut source,
        source_pages[0],
        b"/OC /OC1 BDC 0 0 5 5 re f EMC",
    );
    let layer =
        add_optional_content_group(&mut source, &OptionalContentGroup::new("Layer")).unwrap();
    set_ocg_property(&mut source, 0, b"OC1", layer).unwrap();
    if let Some(Object {
        value: Value::Dictionary(entries),
        ..
    }) = source.objects.get_mut(&1)
    {
        for (key, value) in entries.iter_mut() {
            if matches!(key, Value::Name(name) if name == b"OCProperties") {
                if let Value::Dictionary(properties) = value {
                    properties.push((
                        Value::name(b"Configs"),
                        Value::Array(vec![Value::Dictionary(vec![(
                            Value::name(b"Name"),
                            Value::string(b"Alt"),
                        )])]),
                    ));
                    for (key, value) in properties.iter_mut() {
                        if matches!(key, Value::Name(name) if name == b"D") {
                            if let Value::Dictionary(config) = value {
                                config.push((
                                    Value::name(b"AS"),
                                    Value::Array(vec![Value::Dictionary(vec![(
                                        Value::name(b"Event"),
                                        Value::name(b"View"),
                                    )])]),
                                ));
                            }
                        }
                    }
                }
            }
        }
    }
    let loss_bytes = eikogram_pdf::writer::write(&source).unwrap();
    let mut target = target_document();
    let report = place_pdf_page(
        &mut target,
        0,
        &loss_bytes,
        0,
        PlacedPlacement::Fit(Rect::new(0.0, 0.0, 20.0, 20.0)),
        &PlacedPdfOptions::default(),
    )
    .unwrap();
    let codes: Vec<&str> = report
        .losses
        .entries()
        .iter()
        .map(|entry| entry.code.as_str())
        .collect();
    assert!(codes.contains(&"ocg-configs"), "{codes:?}");
    assert!(codes.contains(&"ocg-auto-state"), "{codes:?}");
}

#[test]
fn nested_forms_are_cloned_once_rewritten_and_limited() {
    // Page -> /A Do, /B Do; both A and B reference a shared inner form which
    // contains OCG-marked content.
    let (mut source, source_pages) = new_document(&[[0.0, 0.0, 100.0, 100.0]]);
    set_page_content(&mut source, source_pages[0], b"/A Do /B Do");
    let layer =
        add_optional_content_group(&mut source, &OptionalContentGroup::new("Inner layer")).unwrap();
    set_ocg_property(&mut source, 0, b"OC1", layer).unwrap();
    let shared_oid = add_object(
        &mut source,
        Value::Stream {
            dict: vec![
                (Value::name(b"Type"), Value::name(b"XObject")),
                (Value::name(b"Subtype"), Value::name(b"Form")),
                (Value::name(b"BBox"), rect_array([0.0, 0.0, 50.0, 50.0])),
            ],
            bytes: b"/OC /OC1 BDC 0 0 10 10 re f EMC".to_vec(),
        },
    );
    let form_a = add_object(
        &mut source,
        Value::Stream {
            dict: vec![
                (Value::name(b"Type"), Value::name(b"XObject")),
                (Value::name(b"Subtype"), Value::name(b"Form")),
                (Value::name(b"BBox"), rect_array([0.0, 0.0, 50.0, 50.0])),
                (
                    Value::name(b"Resources"),
                    Value::Dictionary(vec![(
                        Value::name(b"XObject"),
                        Value::Dictionary(vec![(
                            Value::name(b"Shared"),
                            Value::Reference {
                                oid: shared_oid,
                                gen: 0,
                            },
                        )]),
                    )]),
                ),
            ],
            bytes: b"/Shared Do".to_vec(),
        },
    );
    let form_b = add_object(
        &mut source,
        Value::Stream {
            dict: vec![
                (Value::name(b"Type"), Value::name(b"XObject")),
                (Value::name(b"Subtype"), Value::name(b"Form")),
                (Value::name(b"BBox"), rect_array([0.0, 0.0, 50.0, 50.0])),
                (
                    Value::name(b"Resources"),
                    Value::Dictionary(vec![(
                        Value::name(b"XObject"),
                        Value::Dictionary(vec![(
                            Value::name(b"Shared"),
                            Value::Reference {
                                oid: shared_oid,
                                gen: 0,
                            },
                        )]),
                    )]),
                ),
            ],
            bytes: b"/Shared Do".to_vec(),
        },
    );
    set_page_resource(
        &mut source,
        source_pages[0],
        b"XObject",
        b"A",
        Value::Reference {
            oid: form_a,
            gen: 0,
        },
    );
    set_page_resource(
        &mut source,
        source_pages[0],
        b"XObject",
        b"B",
        Value::Reference {
            oid: form_b,
            gen: 0,
        },
    );
    let source_bytes = eikogram_pdf::writer::write(&source).unwrap();

    // Import: the shared inner form is cloned once.
    let mut target = target_document();
    let report = place_pdf_page(
        &mut target,
        0,
        &source_bytes,
        0,
        PlacedPlacement::Fit(Rect::new(0.0, 0.0, 100.0, 100.0)),
        &PlacedPdfOptions::default(),
    )
    .unwrap();
    assert!(report.ocgs.len() == 1);
    let form_count = target
        .objects
        .values()
        .filter(|object| matches!(&object.value, Value::Stream { dict, .. } if matches!(dict.iter().find(|(k, _)| matches!(k, Value::Name(n) if n == b"Subtype")).map(|(_, v)| v), Some(Value::Name(n)) if n == b"Form")))
        .count();
    assert_eq!(form_count, 4, "page form + A + B + one shared inner form");

    // Flatten rewrites the nested shared form too.
    let mut target = target_document();
    let options = PlacedPdfOptions::default().with_ocg(PlacedOcgPolicy::Flatten);
    place_pdf_page(
        &mut target,
        0,
        &source_bytes,
        0,
        PlacedPlacement::Fit(Rect::new(0.0, 0.0, 100.0, 100.0)),
        &options,
    )
    .unwrap();
    let bytes = eikogram_pdf::writer::write(&target).unwrap();
    let parsed = eikogram_pdf::parse(&bytes).unwrap();
    let page_form = form_stream(&parsed, 0, b"Fm1");
    let page_resources = form_resources_of(&parsed, page_form);
    let form_a_clone = resource(&parsed, page_resources, b"XObject", b"A");
    let a_resources = form_resources_of(&parsed, form_a_clone);
    let inner = resource(&parsed, a_resources, b"XObject", b"Shared");
    let inner_content = String::from_utf8(decoded_stream(inner)).unwrap();
    assert!(inner_content.contains("/OC BMC"), "{inner_content}");
    assert!(!inner_content.contains("/OC1"));
    assert!(page_resources.get(b"Properties").is_none());

    // Depth limit: a chain of nested forms exceeds a small max_depth.
    let (mut source, source_pages) = new_document(&[[0.0, 0.0, 50.0, 50.0]]);
    set_page_content(&mut source, source_pages[0], b"/F0 Do");
    let mut next_oid: Option<i64> = None;
    let mut first_oid = 0;
    for _ in 0..8 {
        let mut dict = vec![
            (Value::name(b"Type"), Value::name(b"XObject")),
            (Value::name(b"Subtype"), Value::name(b"Form")),
            (Value::name(b"BBox"), rect_array([0.0, 0.0, 50.0, 50.0])),
        ];
        if let Some(child) = next_oid {
            dict.push((
                Value::name(b"Resources"),
                Value::Dictionary(vec![(
                    Value::name(b"XObject"),
                    Value::Dictionary(vec![(
                        Value::name(b"Next"),
                        Value::Reference { oid: child, gen: 0 },
                    )]),
                )]),
            ));
        }
        let oid = add_object(
            &mut source,
            Value::Stream {
                dict,
                bytes: b"/Next Do".to_vec(),
            },
        );
        next_oid = Some(oid);
        first_oid = oid;
    }
    set_page_resource(
        &mut source,
        source_pages[0],
        b"XObject",
        b"F0",
        Value::Reference {
            oid: first_oid,
            gen: 0,
        },
    );
    let chain_bytes = eikogram_pdf::writer::write(&source).unwrap();
    let mut target = target_document();
    let options = PlacedPdfOptions {
        max_depth: 3,
        ..PlacedPdfOptions::default()
    };
    let error = place_pdf_page(
        &mut target,
        0,
        &chain_bytes,
        0,
        PlacedPlacement::Fit(Rect::new(0.0, 0.0, 50.0, 50.0)),
        &options,
    )
    .unwrap_err();
    assert!(error.to_string().contains("depth"), "{error}");

    // Within the default limit it succeeds.
    let mut target = target_document();
    let report = place_pdf_page(
        &mut target,
        0,
        &chain_bytes,
        0,
        PlacedPlacement::Fit(Rect::new(0.0, 0.0, 50.0, 50.0)),
        &PlacedPdfOptions::default(),
    )
    .unwrap();
    assert!(report.cloned_objects > 8);
    assert!(report.losses.is_faithful());

    // A self-referential form is a loud recursion-cycle error.
    let (mut source, source_pages) = new_document(&[[0.0, 0.0, 50.0, 50.0]]);
    set_page_content(&mut source, source_pages[0], b"/Loop Do");
    let loop_oid = add_object(&mut source, Value::Null);
    source.objects.get_mut(&loop_oid).unwrap().value = Value::Stream {
        dict: vec![
            (Value::name(b"Type"), Value::name(b"XObject")),
            (Value::name(b"Subtype"), Value::name(b"Form")),
            (Value::name(b"BBox"), rect_array([0.0, 0.0, 50.0, 50.0])),
            (
                Value::name(b"Resources"),
                Value::Dictionary(vec![(
                    Value::name(b"XObject"),
                    Value::Dictionary(vec![(
                        Value::name(b"Self"),
                        Value::Reference {
                            oid: loop_oid,
                            gen: 0,
                        },
                    )]),
                )]),
            ),
        ],
        bytes: b"/Self Do".to_vec(),
    };
    set_page_resource(
        &mut source,
        source_pages[0],
        b"XObject",
        b"Loop",
        Value::Reference {
            oid: loop_oid,
            gen: 0,
        },
    );
    let loop_bytes = eikogram_pdf::writer::write(&source).unwrap();
    let mut target = target_document();
    let error = place_pdf_page(
        &mut target,
        0,
        &loop_bytes,
        0,
        PlacedPlacement::Fit(Rect::new(0.0, 0.0, 50.0, 50.0)),
        &PlacedPdfOptions::default(),
    )
    .unwrap_err();
    assert!(error.to_string().contains("recursive"), "{error}");
}

#[test]
fn pdfx4_version_relabel_and_errors() {
    let (mut source, source_pages) = new_document(&[[0.0, 0.0, 100.0, 100.0]]);
    set_page_content(&mut source, source_pages[0], b"0 0 0 1 k 0 0 10 10 re f");
    source.version = Some("1.7".to_string());
    let source_bytes = eikogram_pdf::writer::write(&source).unwrap();
    assert!(source_bytes.starts_with(b"%PDF-1.7"));

    // Place into a PDF/X-4 target: 1.7 → 1.6 relabel.
    let mut target = target_document();
    let trim_page = target.page(0).unwrap().oid().unwrap();
    set_page_entry(
        &mut target,
        trim_page,
        b"TrimBox",
        rect_array([10.0, 10.0, 290.0, 290.0]),
    );
    let report = place_pdf_page(
        &mut target,
        0,
        &source_bytes,
        0,
        PlacedPlacement::Fit(Rect::new(0.0, 0.0, 100.0, 100.0)),
        &PlacedPdfOptions::pdfx4(),
    )
    .unwrap();
    assert_eq!(report.source_version.as_deref(), Some("1.7"));
    assert_eq!(report.target_version, "1.6");
    assert_eq!(
        report.relabelled_version,
        Some(("1.7".to_string(), "1.6".to_string()))
    );
    assert!(report
        .warnings
        .iter()
        .any(|warning| warning.contains("1.6")));

    let intent = OutputIntent::pdfx(cmyk_profile(), "FOGRA39").unwrap();
    let pdfx_bytes = write_pdfx4(&target, &intent, "2023-11-14T22:13:20Z").unwrap();
    assert!(pdfx_bytes.starts_with(b"%PDF-1.6"));
    let issues = check_pdfx4(&pdfx_bytes);
    assert!(issues.is_empty(), "{issues:?}");
    let parsed = eikogram_pdf::parse(&pdfx_bytes).unwrap();
    let form = form_stream(&parsed, 0, b"Fm1");
    assert_eq!(form.get(b"Subtype"), Some(&Value::name(b"Form")));
    assert_eq!(
        parsed
            .page(0)
            .unwrap()
            .content_bytes()
            .unwrap()
            .windows(b"/Fm1 Do".len())
            .filter(|window| *window == b"/Fm1 Do")
            .count(),
        1
    );

    // A 1.6 source needs no relabel in PDF/X-4.
    source.version = Some("1.6".to_string());
    let source_16 = eikogram_pdf::writer::write(&source).unwrap();
    let mut target = target_document();
    let report = place_pdf_page(
        &mut target,
        0,
        &source_16,
        0,
        PlacedPlacement::Fit(Rect::new(0.0, 0.0, 100.0, 100.0)),
        &PlacedPdfOptions::pdfx4(),
    )
    .unwrap();
    assert!(report.relabelled_version.is_none());
    assert!(report.warnings.is_empty());

    // A 2.0 source into PDF/X-4 is refused loudly.
    source.version = Some("2.0".to_string());
    let source_20 = eikogram_pdf::writer::write(&source).unwrap();
    let mut target = target_document();
    let error = place_pdf_page(
        &mut target,
        0,
        &source_20,
        0,
        PlacedPlacement::Fit(Rect::new(0.0, 0.0, 100.0, 100.0)),
        &PlacedPdfOptions::pdfx4(),
    )
    .unwrap_err();
    let message = error.to_string();
    assert!(
        message.contains("2.0") && message.contains("1.6"),
        "{message}"
    );

    // A catalog /Version newer than the header is honoured.
    let (mut source, source_pages) = new_document(&[[0.0, 0.0, 100.0, 100.0]]);
    set_page_content(&mut source, source_pages[0], b"0 0 0 1 k 0 0 10 10 re f");
    source.version = Some("1.6".to_string());
    if let Some(Object {
        value: Value::Dictionary(entries),
        ..
    }) = source.objects.get_mut(&1)
    {
        entries.push((Value::name(b"Version"), Value::name(b"1.7")));
    }
    let catalog_version_source = eikogram_pdf::writer::write(&source).unwrap();
    let mut target = target_document();
    let report = place_pdf_page(
        &mut target,
        0,
        &catalog_version_source,
        0,
        PlacedPlacement::Fit(Rect::new(0.0, 0.0, 100.0, 100.0)),
        &PlacedPdfOptions::pdfx4(),
    )
    .unwrap();
    assert_eq!(report.source_version.as_deref(), Some("1.7"));
    assert!(report.relabelled_version.is_some());

    // The target document's own 1.6 version triggers the same check with
    // default options.
    let mut target = target_document();
    target.version = Some("1.6".to_string());
    let report = place_pdf_page(
        &mut target,
        0,
        &source_bytes,
        0,
        PlacedPlacement::Fit(Rect::new(0.0, 0.0, 100.0, 100.0)),
        &PlacedPdfOptions::default(),
    )
    .unwrap();
    assert_eq!(
        report.relabelled_version,
        Some(("1.7".to_string(), "1.6".to_string()))
    );
}

#[test]
fn errors_are_loud_and_leave_the_target_unchanged() {
    let (mut source, source_pages) = new_document(&[[0.0, 0.0, 100.0, 100.0]]);
    set_page_content(&mut source, source_pages[0], b"0 0 m 1 1 l S");
    let source_bytes = eikogram_pdf::writer::write(&source).unwrap();

    // Encrypted source (empty user password) parses but is refused.
    let encrypted = write_encrypted(&source, &EncryptionOptions::default()).unwrap();
    let mut target = target_document();
    let before = target.clone();
    let error = place_pdf_page(
        &mut target,
        0,
        &encrypted,
        0,
        PlacedPlacement::Fit(Rect::new(0.0, 0.0, 100.0, 100.0)),
        &PlacedPdfOptions::default(),
    )
    .unwrap_err();
    assert!(error.to_string().contains("encrypted"), "{error}");
    assert_eq!(target, before);

    // Encrypted source with a user password fails at parse, still loud.
    let protected = write_encrypted(
        &source,
        &EncryptionOptions {
            user_password: b"secret".to_vec(),
            ..EncryptionOptions::default()
        },
    )
    .unwrap();
    let mut target = target_document();
    let error = place_pdf_page(
        &mut target,
        0,
        &protected,
        0,
        PlacedPlacement::Fit(Rect::new(0.0, 0.0, 100.0, 100.0)),
        &PlacedPdfOptions::default(),
    )
    .unwrap_err();
    assert!(error.to_string().contains("encrypted"), "{error}");

    // Missing source page and missing target page.
    let mut target = target_document();
    let before = target.clone();
    let error = place_pdf_page(
        &mut target,
        0,
        &source_bytes,
        3,
        PlacedPlacement::Fit(Rect::new(0.0, 0.0, 100.0, 100.0)),
        &PlacedPdfOptions::default(),
    )
    .unwrap_err();
    assert!(error.to_string().contains("page 3"), "{error}");
    assert_eq!(target, before);
    let error = place_pdf_page(
        &mut target,
        4,
        &source_bytes,
        0,
        PlacedPlacement::Fit(Rect::new(0.0, 0.0, 100.0, 100.0)),
        &PlacedPdfOptions::default(),
    )
    .unwrap_err();
    assert!(error.to_string().contains("page 4"), "{error}");
    assert_eq!(target, before);

    // An unfilterable content stream (CCITTFaxDecode on page content).
    let (mut source, source_pages) = new_document(&[[0.0, 0.0, 100.0, 100.0]]);
    let stream_oid = add_object(
        &mut source,
        Value::Stream {
            dict: vec![(Value::name(b"Filter"), Value::name(b"CCITTFaxDecode"))],
            bytes: b"not-a-real-fax-stream".to_vec(),
        },
    );
    set_page_entry(
        &mut source,
        source_pages[0],
        b"Contents",
        Value::Reference {
            oid: stream_oid,
            gen: 0,
        },
    );
    let bad_filter_bytes = eikogram_pdf::writer::write(&source).unwrap();
    let mut target = target_document();
    let before = target.clone();
    let error = place_pdf_page(
        &mut target,
        0,
        &bad_filter_bytes,
        0,
        PlacedPlacement::Fit(Rect::new(0.0, 0.0, 100.0, 100.0)),
        &PlacedPdfOptions::default(),
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("CCITTFaxDecode")
            && error.to_string().contains("content stream"),
        "{error}"
    );
    assert_eq!(target, before);

    // An illegal filter on a form XObject stream.
    let (mut source, source_pages) = new_document(&[[0.0, 0.0, 100.0, 100.0]]);
    set_page_content(&mut source, source_pages[0], b"/Bad Do");
    let bad_form = add_object(
        &mut source,
        Value::Stream {
            dict: vec![
                (Value::name(b"Type"), Value::name(b"XObject")),
                (Value::name(b"Subtype"), Value::name(b"Form")),
                (Value::name(b"BBox"), rect_array([0.0, 0.0, 10.0, 10.0])),
                (Value::name(b"Filter"), Value::name(b"CCITTFaxDecode")),
            ],
            bytes: b"not-a-real-fax-stream".to_vec(),
        },
    );
    set_page_resource(
        &mut source,
        source_pages[0],
        b"XObject",
        b"Bad",
        Value::Reference {
            oid: bad_form,
            gen: 0,
        },
    );
    let bad_form_bytes = eikogram_pdf::writer::write(&source).unwrap();
    let mut target = target_document();
    let error = place_pdf_page(
        &mut target,
        0,
        &bad_form_bytes,
        0,
        PlacedPlacement::Fit(Rect::new(0.0, 0.0, 100.0, 100.0)),
        &PlacedPdfOptions::default(),
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("CCITTFaxDecode")
            && error.to_string().contains("content stream"),
        "{error}"
    );

    // Object limit.
    let (mut source, source_pages) = new_document(&[[0.0, 0.0, 100.0, 100.0]]);
    set_page_content(&mut source, source_pages[0], b"/Im1 Do");
    let image = add_object(
        &mut source,
        Value::Stream {
            dict: vec![
                (Value::name(b"Type"), Value::name(b"XObject")),
                (Value::name(b"Subtype"), Value::name(b"Image")),
                (Value::name(b"Width"), Value::Integer(1)),
                (Value::name(b"Height"), Value::Integer(1)),
                (Value::name(b"ColorSpace"), Value::name(b"DeviceGray")),
                (Value::name(b"BitsPerComponent"), Value::Integer(8)),
            ],
            bytes: vec![0],
        },
    );
    set_page_resource(
        &mut source,
        source_pages[0],
        b"XObject",
        b"Im1",
        Value::Reference { oid: image, gen: 0 },
    );
    let image_source = eikogram_pdf::writer::write(&source).unwrap();
    let mut target = target_document();
    let options = PlacedPdfOptions {
        max_objects: 1,
        ..PlacedPdfOptions::default()
    };
    let error = place_pdf_page(
        &mut target,
        0,
        &image_source,
        0,
        PlacedPlacement::Fit(Rect::new(0.0, 0.0, 100.0, 100.0)),
        &options,
    )
    .unwrap_err();
    assert!(error.to_string().contains("cloned objects"), "{error}");

    // Invalid rotation and invalid target version are loud validation errors.
    let mut target = target_document();
    let error = place_pdf_page(
        &mut target,
        0,
        &source_bytes,
        0,
        PlacedPlacement::Fit(Rect::new(0.0, 0.0, 100.0, 100.0)),
        &PlacedPdfOptions::default().with_rotation(45),
    )
    .unwrap_err();
    assert!(error.to_string().contains("multiple of 90"), "{error}");
    let error = place_pdf_page(
        &mut target,
        0,
        &source_bytes,
        0,
        PlacedPlacement::Fit(Rect::new(0.0, 0.0, 100.0, 100.0)),
        &PlacedPdfOptions::default().with_target_version("banana"),
    )
    .unwrap_err();
    assert!(error.to_string().contains("banana"), "{error}");

    // A requested resource name already in use is refused.
    let mut target = target_document();
    place_pdf_page(
        &mut target,
        0,
        &source_bytes,
        0,
        PlacedPlacement::Fit(Rect::new(0.0, 0.0, 100.0, 100.0)),
        &PlacedPdfOptions::default(),
    )
    .unwrap();
    let error = place_pdf_page(
        &mut target,
        0,
        &source_bytes,
        0,
        PlacedPlacement::Fit(Rect::new(0.0, 0.0, 100.0, 100.0)),
        &PlacedPdfOptions {
            resource_name: Some(b"Fm1".to_vec()),
            ..PlacedPdfOptions::default()
        },
    )
    .unwrap_err();
    assert!(error.to_string().contains("Fm1"), "{error}");

    // The default free-name search picks Fm2 for the second placement.
    let report = place_pdf_page(
        &mut target,
        0,
        &source_bytes,
        0,
        PlacedPlacement::Fit(Rect::new(0.0, 0.0, 100.0, 100.0)),
        &PlacedPdfOptions::default(),
    )
    .unwrap();
    assert_eq!(report.resource_name, b"Fm2".to_vec());
}

#[test]
fn links_and_named_destinations_are_opt_in_and_transformed() {
    let (mut source, source_pages) = new_document(&[[0.0, 0.0, 100.0, 100.0]]);
    set_page_content(&mut source, source_pages[0], b"0 0 m 10 10 l S");
    let source_page = source_pages[0];

    let uri_action = add_object(
        &mut source,
        Value::Dictionary(vec![
            (Value::name(b"S"), Value::name(b"URI")),
            (Value::name(b"URI"), Value::string(b"https://example.com/x")),
        ]),
    );
    let goto_action = add_object(
        &mut source,
        Value::Dictionary(vec![
            (Value::name(b"S"), Value::name(b"GoTo")),
            (
                Value::name(b"D"),
                Value::Array(vec![
                    Value::Reference {
                        oid: source_page,
                        gen: 0,
                    },
                    Value::name(b"XYZ"),
                    Value::Integer(20),
                    Value::Integer(30),
                    Value::Null,
                ]),
            ),
        ]),
    );
    let js_action = add_object(
        &mut source,
        Value::Dictionary(vec![
            (Value::name(b"S"), Value::name(b"JavaScript")),
            (Value::name(b"JS"), Value::string(b"app.alert(1)")),
        ]),
    );
    let unsafe_action = add_object(
        &mut source,
        Value::Dictionary(vec![
            (Value::name(b"S"), Value::name(b"URI")),
            (Value::name(b"URI"), Value::string(b"javascript:alert(1)")),
        ]),
    );
    let mut annot_oids = Vec::new();
    for (rect, action) in [
        ([0.0, 0.0, 10.0, 10.0], uri_action),
        ([10.0, 10.0, 20.0, 20.0], goto_action),
        ([20.0, 20.0, 30.0, 30.0], js_action),
        ([30.0, 30.0, 40.0, 40.0], unsafe_action),
    ] {
        let oid = add_object(
            &mut source,
            Value::Dictionary(vec![
                (Value::name(b"Type"), Value::name(b"Annot")),
                (Value::name(b"Subtype"), Value::name(b"Link")),
                (Value::name(b"Rect"), rect_array(rect)),
                (
                    Value::name(b"A"),
                    Value::Reference {
                        oid: action,
                        gen: 0,
                    },
                ),
            ]),
        );
        annot_oids.push(Value::Reference { oid, gen: 0 });
    }
    set_page_entry(
        &mut source,
        source_page,
        b"Annots",
        Value::Array(annot_oids),
    );

    // Source named destination "Target" on this page.
    if let Some(Object {
        value: Value::Dictionary(entries),
        ..
    }) = source.objects.get_mut(&1)
    {
        entries.push((
            Value::name(b"Names"),
            Value::Dictionary(vec![(
                Value::name(b"Dests"),
                Value::Dictionary(vec![(
                    Value::name(b"Names"),
                    Value::Array(vec![
                        Value::string(b"Target"),
                        Value::Array(vec![
                            Value::Reference {
                                oid: source_page,
                                gen: 0,
                            },
                            Value::name(b"XYZ"),
                            Value::Integer(5),
                            Value::Integer(10),
                            Value::Null,
                        ]),
                    ]),
                )]),
            )]),
        ));
    }
    let source_bytes = eikogram_pdf::writer::write(&source).unwrap();

    // Default options: no links or named destinations imported.
    let mut target = target_document();
    let report = place_pdf_page(
        &mut target,
        0,
        &source_bytes,
        0,
        PlacedPlacement::Fit(Rect::new(0.0, 0.0, 200.0, 200.0)),
        &PlacedPdfOptions::default(),
    )
    .unwrap();
    assert_eq!(report.links, 0);
    assert_eq!(report.named_destinations, 0);
    let bytes = eikogram_pdf::writer::write(&target).unwrap();
    let parsed = eikogram_pdf::parse(&bytes).unwrap();
    assert!(parsed.page(0).unwrap().dict().get(b"Annots").is_none());
    assert!(parsed
        .catalog()
        .and_then(|catalog| catalog.get(b"Names"))
        .is_none());

    // Opt-in: URI and same-page GoTo imported (scale 2), JavaScript and the
    // unsafe URI dropped with loud losses, named destination carried.
    let mut target = target_document();
    let options = PlacedPdfOptions::default()
        .with_links(true)
        .with_named_destinations(true);
    let report = place_pdf_page(
        &mut target,
        0,
        &source_bytes,
        0,
        PlacedPlacement::Fit(Rect::new(0.0, 0.0, 200.0, 200.0)),
        &options,
    )
    .unwrap();
    assert_eq!(report.matrix, [2.0, 0.0, 0.0, 2.0, 0.0, 0.0]);
    assert_eq!(report.links, 2);
    assert_eq!(report.named_destinations, 1);
    let codes: Vec<&str> = report
        .losses
        .entries()
        .iter()
        .map(|entry| entry.code.as_str())
        .collect();
    assert!(codes.contains(&"link-action-dropped"), "{codes:?}");
    assert!(codes.contains(&"unsafe-uri-dropped"), "{codes:?}");
    let bytes = eikogram_pdf::writer::write(&target).unwrap();
    let parsed = eikogram_pdf::parse(&bytes).unwrap();
    let target_page = parsed.page(0).unwrap();
    let target_page_oid = target_page.oid().unwrap();
    let annots = match target_page.dict().get(b"Annots") {
        Some(Value::Array(items)) => items.clone(),
        other => panic!("no annots: {other:?}"),
    };
    assert_eq!(annots.len(), 2);
    let mut uri_seen = false;
    let mut goto_seen = false;
    for annot in &annots {
        let Value::Reference { oid, gen } = annot else {
            panic!("annot is not a reference");
        };
        let Object { value: annot, .. } = parsed.object(*oid, *gen).unwrap();
        assert_eq!(annot.get(b"Subtype"), Some(&Value::name(b"Link")));
        let rect = array_numbers(annot.get(b"Rect").unwrap());
        match annot.get(b"A") {
            Some(action) if action.get(b"S") == Some(&Value::name(b"URI")) => {
                uri_seen = true;
                assert_eq!(rect, vec![0.0, 0.0, 20.0, 20.0]);
                assert_eq!(
                    action.get(b"URI").unwrap().as_bytes(),
                    Some(b"https://example.com/x".as_slice())
                );
            }
            Some(action) if action.get(b"S") == Some(&Value::name(b"GoTo")) => {
                goto_seen = true;
                assert_eq!(rect, vec![20.0, 20.0, 40.0, 40.0]);
                let dest = action.get(b"D").unwrap();
                let Value::Array(items) = dest else {
                    panic!("dest is not an array");
                };
                assert_eq!(
                    items[0],
                    Value::Reference {
                        oid: target_page_oid,
                        gen: 0
                    }
                );
                assert_eq!(items[1], Value::name(b"XYZ"));
                assert_eq!(number(&items[2]), 40.0);
                assert_eq!(number(&items[3]), 60.0);
                assert_eq!(items[4], Value::Null);
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }
    assert!(uri_seen && goto_seen);

    let catalog = parsed.catalog().unwrap();
    let names = catalog.get(b"Names").unwrap();
    let dests = names.get(b"Dests").unwrap();
    let Value::Array(items) = dests.get(b"Names").unwrap() else {
        panic!("names tree is not an array");
    };
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].as_bytes(), Some(b"Target".as_slice()));
    let Value::Array(dest) = &items[1] else {
        panic!("destination is not an array");
    };
    assert_eq!(
        dest[0],
        Value::Reference {
            oid: target_page_oid,
            gen: 0
        }
    );
    assert_eq!(dest[1], Value::name(b"XYZ"));
    assert_eq!(number(&dest[2]), 10.0);
    assert_eq!(number(&dest[3]), 20.0);
    assert_eq!(dest[4], Value::Null);

    // A link to a different source page is dropped with a loss.
    let (mut source, source_pages) =
        new_document(&[[0.0, 0.0, 50.0, 50.0], [0.0, 0.0, 50.0, 50.0]]);
    set_page_content(&mut source, source_pages[1], b"0 0 m 1 1 l S");
    let other_action = add_object(
        &mut source,
        Value::Dictionary(vec![
            (Value::name(b"S"), Value::name(b"GoTo")),
            (
                Value::name(b"D"),
                Value::Array(vec![
                    Value::Reference {
                        oid: source_pages[0],
                        gen: 0,
                    },
                    Value::name(b"Fit"),
                ]),
            ),
        ]),
    );
    let annot = add_object(
        &mut source,
        Value::Dictionary(vec![
            (Value::name(b"Subtype"), Value::name(b"Link")),
            (Value::name(b"Rect"), rect_array([0.0, 0.0, 10.0, 10.0])),
            (
                Value::name(b"A"),
                Value::Reference {
                    oid: other_action,
                    gen: 0,
                },
            ),
        ]),
    );
    set_page_entry(
        &mut source,
        source_pages[1],
        b"Annots",
        Value::Array(vec![Value::Reference { oid: annot, gen: 0 }]),
    );
    let two_page_bytes = eikogram_pdf::writer::write(&source).unwrap();
    let mut target = target_document();
    let report = place_pdf_page(
        &mut target,
        0,
        &two_page_bytes,
        1,
        PlacedPlacement::Fit(Rect::new(0.0, 0.0, 50.0, 50.0)),
        &PlacedPdfOptions::default().with_links(true),
    )
    .unwrap();
    assert_eq!(report.links, 0);
    let codes: Vec<&str> = report
        .losses
        .entries()
        .iter()
        .map(|entry| entry.code.as_str())
        .collect();
    assert!(codes.contains(&"destination-other-page"), "{codes:?}");
}

#[test]
fn placement_is_deterministic_and_keeps_existing_target_state() {
    let (mut source, source_pages) = new_document(&[[0.0, 0.0, 100.0, 60.0]]);
    set_page_content(&mut source, source_pages[0], b"0 0 0 1 k 0 0 10 10 re f");
    let layer =
        add_optional_content_group(&mut source, &OptionalContentGroup::new("Layer")).unwrap();
    set_ocg_property(&mut source, 0, b"OC1", layer).unwrap();
    let source_bytes = eikogram_pdf::writer::write(&source).unwrap();

    // Two identical targets produce identical bytes.
    let mut first = target_document();
    let mut second = target_document();
    let options = PlacedPdfOptions::default();
    let placement = PlacedPlacement::Fit(Rect::new(10.0, 10.0, 110.0, 110.0));
    let report_a = place_pdf_page(&mut first, 0, &source_bytes, 0, placement, &options).unwrap();
    let report_b = place_pdf_page(&mut second, 0, &source_bytes, 0, placement, &options).unwrap();
    assert_eq!(report_a, report_b);
    let bytes_a = eikogram_pdf::writer::write(&first).unwrap();
    let bytes_b = eikogram_pdf::writer::write(&second).unwrap();
    assert_eq!(bytes_a, bytes_b);

    // Target content and existing resources are preserved; the form is a
    // page resource addition, not a merge of source resource names.
    let (mut target, target_pages) = new_document(&[[0.0, 0.0, 200.0, 200.0]]);
    set_page_content(&mut target, target_pages[0], b"0 0 m 5 5 l S");
    let existing_xobject = add_object(
        &mut target,
        Value::Dictionary(vec![
            (Value::name(b"Type"), Value::name(b"XObject")),
            (Value::name(b"Subtype"), Value::name(b"Image")),
            (Value::name(b"Width"), Value::Integer(1)),
            (Value::name(b"Height"), Value::Integer(1)),
            (Value::name(b"ColorSpace"), Value::name(b"DeviceGray")),
            (Value::name(b"BitsPerComponent"), Value::Integer(8)),
        ]),
    );
    set_page_resource(
        &mut target,
        target_pages[0],
        b"XObject",
        b"Im1",
        Value::Reference {
            oid: existing_xobject,
            gen: 0,
        },
    );
    place_pdf_page(&mut target, 0, &source_bytes, 0, placement, &options).unwrap();
    let bytes = eikogram_pdf::writer::write(&target).unwrap();
    let parsed = eikogram_pdf::parse(&bytes).unwrap();
    let page = parsed.page(0).unwrap();
    let content = page.content_bytes().unwrap();
    let text = String::from_utf8_lossy(&content);
    assert!(text.contains("0 0 m 5 5 l S"));
    assert!(text.contains("/Fm1 Do"));
    assert!(page.xobject(b"Im1").is_some());
    assert!(page.xobject(b"Fm1").is_some());
    assert_eq!(
        page.resource(b"XObject", b"Im1").unwrap().get(b"Subtype"),
        Some(&Value::name(b"Image"))
    );

    // Placing into the same target twice appends two resources with distinct
    // names and keeps the target's original OCG configuration intact.
    let mut target = target_document();
    let existing_ocg =
        add_optional_content_group(&mut target, &OptionalContentGroup::new("Existing")).unwrap();
    let options = PlacedPdfOptions {
        ocg: PlacedOcgPolicy::Visible,
        ..PlacedPdfOptions::default()
    };
    let r1 = place_pdf_page(&mut target, 0, &source_bytes, 0, placement, &options).unwrap();
    let r2 = place_pdf_page(&mut target, 0, &source_bytes, 0, placement, &options).unwrap();
    assert_eq!(r1.resource_name, b"Fm1".to_vec());
    assert_eq!(r2.resource_name, b"Fm2".to_vec());
    assert_ne!(r1.form_oid, r2.form_oid);
    assert_eq!(r1.ocgs[0].source_oid, r2.ocgs[0].source_oid);
    assert_ne!(r1.ocgs[0].target_oid, r2.ocgs[0].target_oid);
    // Duplicate layer names from two separate placements are suffixed.
    assert_eq!(r1.ocgs[0].name, "Layer");
    assert_eq!(r2.ocgs[0].name, "Layer (2)");
    let (on, _, order) = catalog_lists(&target);
    assert!(on.contains(&existing_ocg));
    assert!(on.contains(&r1.ocgs[0].target_oid));
    assert!(on.contains(&r2.ocgs[0].target_oid));
    assert!(order.contains(&existing_ocg));
}

#[test]
fn group_transparency_and_page_box_handling() {
    // Carry the source page's /Group transparency dictionary.
    let (mut source, source_pages) = new_document(&[[0.0, 0.0, 80.0, 60.0]]);
    set_page_content(&mut source, source_pages[0], b"0 0 m 1 1 l S");
    set_page_entry(
        &mut source,
        source_pages[0],
        b"Group",
        Value::Dictionary(vec![
            (Value::name(b"S"), Value::name(b"Transparency")),
            (Value::name(b"CS"), Value::name(b"DeviceCMYK")),
            (Value::name(b"I"), Value::Boolean(true)),
        ]),
    );
    let source_bytes = eikogram_pdf::writer::write(&source).unwrap();
    let mut target = target_document();
    let report = place_pdf_page(
        &mut target,
        0,
        &source_bytes,
        0,
        PlacedPlacement::Fit(Rect::new(0.0, 0.0, 80.0, 60.0)),
        &PlacedPdfOptions::default(),
    )
    .unwrap();
    assert!(report.losses.is_faithful());
    let bytes = eikogram_pdf::writer::write(&target).unwrap();
    let parsed = eikogram_pdf::parse(&bytes).unwrap();
    let form = form_stream(&parsed, 0, b"Fm1");
    let group = form.get(b"Group").expect("source page /Group carried");
    assert_eq!(group.get(b"S"), Some(&Value::name(b"Transparency")));
    assert_eq!(group.get(b"CS"), Some(&Value::name(b"DeviceCMYK")));
    assert_eq!(group.get(b"I"), Some(&Value::Boolean(true)));

    // A source page without a /Group does not get a synthetic one.
    let (mut source, source_pages) = new_document(&[[0.0, 0.0, 80.0, 60.0]]);
    set_page_content(&mut source, source_pages[0], b"0 0 m 1 1 l S");
    let source_bytes = eikogram_pdf::writer::write(&source).unwrap();
    let mut target = target_document();
    place_pdf_page(
        &mut target,
        0,
        &source_bytes,
        0,
        PlacedPlacement::Fit(Rect::new(0.0, 0.0, 80.0, 60.0)),
        &PlacedPdfOptions::default(),
    )
    .unwrap();
    let bytes = eikogram_pdf::writer::write(&target).unwrap();
    let parsed = eikogram_pdf::parse(&bytes).unwrap();
    let form = form_stream(&parsed, 0, b"Fm1");
    assert!(form.get(b"Group").is_none());

    // page_boxes / set_page_boxes output nests with the placed page intact.
    let mut target = target_document();
    let boxes = page_boxes(
        Rect::new(20.0, 20.0, 120.0, 120.0),
        Bleed::uniform(3.0),
        &Marks::NONE,
        Bleed::NONE,
    );
    set_page_boxes(&mut target, 0, &boxes).unwrap();
    place_pdf_page(
        &mut target,
        0,
        &source_bytes,
        0,
        PlacedPlacement::Fit(Rect::new(20.0, 20.0, 120.0, 120.0)),
        &PlacedPdfOptions::default(),
    )
    .unwrap();
    assert!(eikogram_pdf::prepress::box_nesting_issues(&target).is_empty());
}

#[test]
fn placement_matrix_public_helper_matches_the_report() {
    let source_box = Rect::new(10.0, 20.0, 190.0, 80.0);
    let placement = PlacedPlacement::fit(Rect::new(20.0, 30.0, 200.0, 230.0));
    let matrix = placement_matrix(source_box, 1.0, 0, placement).unwrap();
    assert_eq!(matrix, [1.0, 0.0, 0.0, 1.0, 10.0, 80.0]);
    assert!(placement_matrix(source_box, 1.0, 45, placement).is_err());
    assert!(placement_matrix(source_box, 0.0, 0, placement).is_err());
    assert!(placement_matrix(
        source_box,
        1.0,
        0,
        PlacedPlacement::Fit(Rect::new(0.0, 0.0, 0.0, 10.0))
    )
    .is_err());
}

#[test]
fn inherited_page_resources_crop_box_and_rotation_are_used() {
    let (mut source, source_pages) = new_document(&[[0.0, 0.0, 100.0, 100.0]]);
    set_page_content(&mut source, source_pages[0], b"BT /F1 12 Tf (Hi) Tj ET");
    let font = add_object(
        &mut source,
        Value::Dictionary(vec![
            (Value::name(b"Type"), Value::name(b"Font")),
            (Value::name(b"Subtype"), Value::name(b"Type1")),
            (Value::name(b"BaseFont"), Value::name(b"Helvetica")),
        ]),
    );
    // Put CropBox, Rotate and Resources on the /Pages node (inherited).
    let pages = source.objects.get_mut(&2).unwrap().value.clone();
    let Value::Dictionary(mut entries) = pages else {
        unreachable!()
    };
    entries.push((
        Value::name(b"CropBox"),
        rect_array([10.0, 10.0, 90.0, 90.0]),
    ));
    entries.push((Value::name(b"Rotate"), Value::Integer(90)));
    entries.push((
        Value::name(b"Resources"),
        Value::Dictionary(vec![(
            Value::name(b"Font"),
            Value::Dictionary(vec![(
                Value::name(b"F1"),
                Value::Reference { oid: font, gen: 0 },
            )]),
        )]),
    ));
    source.objects.get_mut(&2).unwrap().value = Value::Dictionary(entries);
    let source_bytes = eikogram_pdf::writer::write(&source).unwrap();

    let mut target = target_document();
    let report = place_pdf_page(
        &mut target,
        0,
        &source_bytes,
        0,
        PlacedPlacement::Fit(Rect::new(0.0, 0.0, 80.0, 80.0)),
        &PlacedPdfOptions::default(),
    )
    .unwrap();
    assert_eq!(report.source_box, Rect::new(10.0, 10.0, 90.0, 90.0));
    assert_eq!(report.rotation, 90);
    let bytes = eikogram_pdf::writer::write(&target).unwrap();
    let parsed = eikogram_pdf::parse(&bytes).unwrap();
    let form = form_stream(&parsed, 0, b"Fm1");
    let form_resources = form_resources_of(&parsed, form);
    let cloned_font = resource(&parsed, form_resources, b"Font", b"F1");
    assert_eq!(
        cloned_font.get(b"BaseFont"),
        Some(&Value::name(b"Helvetica"))
    );
    assert!(String::from_utf8_lossy(&form_content(form)).contains("(Hi) Tj"));
}

#[test]
fn a_page_with_no_content_places_an_empty_form() {
    let (source, _) = new_document(&[[0.0, 0.0, 20.0, 20.0]]);
    let source_bytes = eikogram_pdf::writer::write(&source).unwrap();
    let mut target = target_document();
    let report = place_pdf_page(
        &mut target,
        0,
        &source_bytes,
        0,
        PlacedPlacement::Fit(Rect::new(0.0, 0.0, 20.0, 20.0)),
        &PlacedPdfOptions::default(),
    )
    .unwrap();
    assert!(report.losses.is_faithful());
    assert_eq!(report.ocgs.len(), 0);
    let bytes = eikogram_pdf::writer::write(&target).unwrap();
    let parsed = eikogram_pdf::parse(&bytes).unwrap();
    let form = form_stream(&parsed, 0, b"Fm1");
    assert!(form_content(form).is_empty());
    let form_resources = form_resources_of(&parsed, form);
    assert!(matches!(
        form_resources,
        Value::Dictionary(entries) if entries.is_empty()
    ));
}
