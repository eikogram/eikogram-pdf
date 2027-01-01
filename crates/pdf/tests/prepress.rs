//! End-to-end prepress tests: a print page built with the prepress API,
//! written as PDF/X-4 and PDF/X-1a, parsed back, and checked.

use eikogram_pdf::model::{Document, Object, Value};
use eikogram_pdf::prepress::{
    axial_shading, check_pdfx1a, check_pdfx4, draw_marks, page_boxes, plan_gradient_inks,
    set_ext_gstate, set_ocg_property, set_page_boxes, write_pdfx1a, write_pdfx4, Bleed,
    GradientInkPlan, GradientInkStop, GraphicsState, InkColor, InkSpace, Marks,
    OptionalContentGroup, OutputIntent, Rect,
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

fn cmyk_profile() -> Vec<u8> {
    let mut profile = vec![0u8; 132];
    profile[8] = 2;
    profile[12..16].copy_from_slice(b"prtr");
    profile[16..20].copy_from_slice(b"CMYK");
    profile[36..40].copy_from_slice(b"acsp");
    profile
}

#[test]
fn a_print_ready_pdfx4_page_with_boxes_marks_and_layers() {
    let mut doc = document();
    let trim = Rect::new(10.0, 10.0, 190.0, 190.0);
    let marks = Marks {
        crop: true,
        bleed: true,
        registration: true,
        ..Marks::NONE
    };
    let bleed = Bleed::uniform(9.0);
    let boxes = page_boxes(trim, bleed, &marks, Bleed::NONE);
    set_page_boxes(&mut doc, 0, &boxes).unwrap();
    let geometry = draw_marks(&mut doc, 0, trim, bleed, &marks).unwrap();
    assert_eq!(
        geometry.lines.len(),
        8 + 8 + 4 * 2,
        "crop, bleed and registration lines"
    );
    assert_eq!(geometry.circles.len(), 4);

    let ocg = eikogram_pdf::prepress::add_optional_content_group(
        &mut doc,
        &OptionalContentGroup::new("Artwork"),
    )
    .unwrap();
    set_ocg_property(&mut doc, 0, b"OC1", ocg).unwrap();
    let gs = set_ext_gstate(&mut doc, 0, b"GSop", &GraphicsState::overprint(true, false)).unwrap();
    assert!(gs > 0);

    let intent = OutputIntent::pdfx(cmyk_profile(), "FOGRA39").unwrap();
    let bytes = write_pdfx4(&doc, &intent, "2023-11-14T22:13:20Z").unwrap();
    let parsed = eikogram_pdf::parse(&bytes).unwrap();
    let page = parsed.page(0).unwrap();
    assert_eq!(page.media_box(), Some(boxes.media.to_array()));
    assert_eq!(
        eikogram_pdf::prepress::box_nesting_issues(&parsed),
        Vec::<String>::new()
    );

    let content = String::from_utf8(page.content_bytes().unwrap()).unwrap();
    assert!(
        content.contains("EikogramReg CS"),
        "registration colour space: {content}"
    );
    assert!(content.contains("1 SCN"), "registration tint: {content}");
    assert!(content.contains("l S"), "mark strokes: {content}");
    assert!(
        content.contains(" c\n"),
        "registration target curves: {content}"
    );

    assert!(page.ext_gstate(b"GSop").is_some());
    assert!(page.resource(b"ColorSpace", b"EikogramReg").is_some());
    assert!(page.resource(b"Properties", b"OC1").is_some());
    let catalog = parsed.catalog().unwrap();
    let Some(properties) = catalog.get(b"OCProperties") else {
        panic!("the layer's /OCProperties is in the catalog");
    };
    assert!(properties.get(b"OCGs").is_some());
    assert!(properties.get(b"D").is_some());

    assert_eq!(check_pdfx4(&bytes), Vec::<String>::new());
}

#[test]
fn a_spot_and_process_gradient_shades_as_devicen_and_round_trips() {
    let stops = [
        GradientInkStop::new(
            0.0,
            InkColor::Spot {
                name: "PANTONE 300 C".into(),
                alternate_cmyk: [1.0, 0.44, 0.0, 0.0],
                tint: 1.0,
            },
        ),
        GradientInkStop::new(0.5, InkColor::Cmyk([0.0, 1.0, 0.0, 0.0])),
        GradientInkStop::new(1.0, InkColor::Paper),
    ];
    let plan = plan_gradient_inks(&stops, false, true, false);
    let GradientInkPlan::Inks { space, stops } = plan else {
        panic!("a spot with process inks plans a DeviceN shading");
    };
    assert_eq!(
        space,
        InkSpace::DeviceN {
            colorants: vec![
                eikogram_pdf::prepress::Colorant::Process(
                    eikogram_pdf::prepress::ProcessInk::Magenta
                ),
                eikogram_pdf::prepress::Colorant::Spot {
                    name: "PANTONE 300 C".into(),
                    alternate_cmyk: [1.0, 0.44, 0.0, 0.0],
                },
            ]
        }
    );

    let mut doc = document();
    let shading = axial_shading(
        &mut doc,
        &space,
        [0.0, 0.0, 100.0, 0.0],
        &stops,
        [true, true],
    )
    .unwrap();
    assert_eq!(shading.get(b"ShadingType"), Some(&Value::Integer(2)));

    // Put the shading (and its Type 4 tint-transform stream) in the page's
    // resources and write the document out; the parse must find it again.
    let shading_oid = 20;
    doc.insert(Object::indirect(shading, shading_oid, 0));
    if let Value::Dictionary(entries) = &mut doc.objects.get_mut(&3).unwrap().value {
        entries.push((
            Value::name(b"Resources"),
            Value::Dictionary(vec![(
                Value::name(b"Shading"),
                Value::Dictionary(vec![(
                    Value::name(b"Sh0"),
                    Value::Reference {
                        oid: shading_oid,
                        gen: 0,
                    },
                )]),
            )]),
        ));
    }
    let bytes = eikogram_pdf::writer::write(&doc).unwrap();
    let parsed = eikogram_pdf::parse(&bytes).unwrap();
    let page = parsed.page(0).unwrap();
    let shading = page.resource(b"Shading", b"Sh0").unwrap();
    assert_eq!(shading.get(b"ShadingType"), Some(&Value::Integer(2)));
    let Some(Value::Array(color_space)) = shading.get(b"ColorSpace") else {
        panic!("the shading carries its DeviceN colour space");
    };
    assert_eq!(color_space[0], Value::name(b"DeviceN"));
    let Some(Value::Reference { oid, .. }) = color_space.get(3) else {
        panic!("the tint transform is a stream reference");
    };
    let transform = &parsed.object(*oid, 0).unwrap().value;
    assert_eq!(transform.get(b"FunctionType"), Some(&Value::Integer(4)));
    let Some(Value::Array(domain)) = transform.get(b"Domain") else {
        panic!("the Type 4 function declares its domain");
    };
    let domain: Vec<f64> = domain
        .iter()
        .map(|value| match value {
            Value::Integer(n) => *n as f64,
            Value::Real(n) => *n,
            other => panic!("domain entry {other:?} is not a number"),
        })
        .collect();
    assert_eq!(domain, vec![0.0, 1.0, 0.0, 1.0]);
    let function = shading.get(b"Function").unwrap();
    assert_eq!(function.get(b"FunctionType"), Some(&Value::Integer(3)));
}

#[test]
fn pdfx1a_accepts_boxes_and_marks_without_transparency_or_rgb() {
    let mut doc = document();
    let trim = Rect::new(10.0, 10.0, 190.0, 190.0);
    let marks = Marks {
        crop: true,
        bleed: true,
        registration: true,
        color_bars: true,
        ..Marks::NONE
    };
    let bleed = Bleed::uniform(9.0);
    let boxes = page_boxes(trim, bleed, &marks, Bleed::NONE);
    set_page_boxes(&mut doc, 0, &boxes).unwrap();
    draw_marks(&mut doc, 0, trim, bleed, &marks).unwrap();

    let intent = OutputIntent::pdfx(cmyk_profile(), "FOGRA39").unwrap();
    let bytes = write_pdfx1a(&doc, &intent, "2026-01-01T00:00:00Z").unwrap();
    assert!(bytes.starts_with(b"%PDF-1.4"));
    assert_eq!(check_pdfx1a(&bytes), Vec::<String>::new());
}
