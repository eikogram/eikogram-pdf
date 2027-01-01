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

#[test]
fn radial_and_axial_shadings_are_page_shading_patterns() {
    use eikogram_pdf::prepress::{
        radial_shading, set_page_shading_pattern, shading_pattern, InkGradientStop,
    };

    let stops = [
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
    ];
    let mut doc = document();
    let radial = radial_shading(
        &mut doc,
        &InkSpace::DeviceCmyk,
        [100.0, 100.0, 0.0, 100.0, 100.0, 40.0],
        &stops,
        [true, true],
    )
    .unwrap();
    let radial_oid = set_page_shading_pattern(
        &mut doc,
        0,
        b"PR",
        radial,
        Some([40.0, 0.0, 0.0, -40.0, 100.0, 100.0]),
    )
    .unwrap();
    let axial = axial_shading(
        &mut doc,
        &InkSpace::DeviceCmyk,
        [0.0, 0.0, 200.0, 0.0],
        &stops,
        [true, true],
    )
    .unwrap();
    let axial_oid = set_page_shading_pattern(&mut doc, 0, b"PA", axial, None).unwrap();
    assert_ne!(radial_oid, axial_oid);

    // A bare shading-pattern dictionary can also be built directly.
    let pattern = shading_pattern(
        radial_shading(
            &mut doc,
            &InkSpace::DeviceCmyk,
            [0.0, 0.0, 0.0, 0.0, 0.0, 1.0],
            &stops,
            [true, true],
        )
        .unwrap(),
        None,
    );
    assert_eq!(pattern.get(b"PatternType"), Some(&Value::Integer(2)));

    let bytes = eikogram_pdf::writer::write(&doc).unwrap();
    let parsed = eikogram_pdf::parse(&bytes).unwrap();
    let page = parsed.page(0).unwrap();
    let radial = page.resource(b"Pattern", b"PR").unwrap();
    assert_eq!(radial.get(b"PatternType"), Some(&Value::Integer(2)));
    assert_eq!(
        array_numbers(radial.get(b"Matrix").unwrap()),
        vec![40.0, 0.0, 0.0, -40.0, 100.0, 100.0]
    );
    let shading = radial.get(b"Shading").unwrap();
    assert_eq!(shading.get(b"ShadingType"), Some(&Value::Integer(3)));
    assert_eq!(
        array_numbers(shading.get(b"Coords").unwrap()),
        vec![100.0, 100.0, 0.0, 100.0, 100.0, 40.0]
    );
    assert_eq!(
        shading
            .get(b"Function")
            .and_then(|function| function.get(b"FunctionType")),
        Some(&Value::Integer(3))
    );
    let axial = page.resource(b"Pattern", b"PA").unwrap();
    assert!(axial.get(b"Matrix").is_none());
    assert_eq!(
        axial.get(b"Shading").unwrap().get(b"ShadingType"),
        Some(&Value::Integer(2))
    );
}

#[test]
fn page_information_text_is_drawn_on_a_print_ready_page() {
    use eikogram_pdf::prepress::{
        draw_marks_with_info, page_info_date, InfoInk, PageInfo, PAGE_INFO_FONT_NAME,
    };

    let mut doc = document();
    let trim = Rect::new(10.0, 10.0, 590.0, 390.0);
    let bleed = Bleed::uniform(9.0);
    let marks = Marks::ALL;
    let boxes = page_boxes(trim, bleed, &marks, Bleed::NONE);
    set_page_boxes(&mut doc, 0, &boxes).unwrap();
    let info = PageInfo::new("Report")
        .with_page_label("3")
        .with_timestamp(1_700_000_000)
        .with_ink_name("PANTONE 300 C")
        .with_ink(InfoInk::Registration);
    let geometry = draw_marks_with_info(&mut doc, 0, trim, bleed, &marks, &info).unwrap();
    let layout = info.layout(&geometry);
    assert_eq!(layout.text, "Report    Page 3    2023-11-14 22:13 UTC");
    assert_eq!(layout.size, 7.0);
    assert_eq!(page_info_date(1_700_000_000), "2023-11-14 22:13 UTC");
    let ink_name = layout.ink_name.as_ref().expect("ink name placed");
    assert_eq!(ink_name.text, "PANTONE 300 C");

    let bytes = eikogram_pdf::writer::write(&doc).unwrap();
    let parsed = eikogram_pdf::parse(&bytes).unwrap();
    let page = parsed.page(0).unwrap();
    let font = page.resource(b"Font", PAGE_INFO_FONT_NAME).unwrap();
    assert_eq!(font.get(b"BaseFont"), Some(&Value::name(b"Helvetica")));
    assert_eq!(
        font.get(b"Encoding"),
        Some(&Value::name(b"WinAnsiEncoding"))
    );
    assert!(page.resource(b"ColorSpace", b"EikogramReg").is_some());
    let content = String::from_utf8(page.content_bytes().unwrap()).unwrap();
    assert!(content.contains("/EikogramInfo 7 Tf"), "{content}");
    assert!(
        content.contains("re W n"),
        "clipped to the slug band: {content}"
    );
    assert!(content.contains("/EikogramReg cs"), "{content}");
    assert!(content.contains("Tj"), "{content}");
    assert!(content.contains("(PANTONE 300 C) Tj"), "{content}");
    assert!(content.contains("2023-11-14 22:13 UTC"), "{content}");
    // The page-info text sits below the trim and bleed.
    assert!(layout.origin.y < trim.y0 - bleed.bottom);
}
