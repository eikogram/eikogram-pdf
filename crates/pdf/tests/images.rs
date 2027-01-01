//! The PDF image XObject pipeline: synthetic raster images embedded through
//! the Eikogram drawing lowering and the public [`image`] API.

use std::collections::BTreeSet;
use std::io::{Read, Write};

use eikogram::{
    Canvas, Draw, DrawBody, Drawing, FromDrawing, ImageArrangement, ImageDraw, Item, Preamble,
    Raster, RasterFormat,
};
use eikogram_pdf::images::{
    embed_image, image_content_key, prepare_image, prepare_surface, sniff_format, srgb_icc_profile,
    srgb_output_intent, upright_placement, Downsample, ImageColorSpace, ImageCompression,
    ImageError, ImageFilter, ImageFormat, ImagePipelineCache, ImagePipelineOptions,
};
use eikogram_pdf::{parse, to_bytes, Document, Value};
use eikopixel::{ColorType, PaletteEntry, Surface};

// ---------------------------------------------------------------------------
// Fixtures and helpers.
// ---------------------------------------------------------------------------

fn canvas(width: f64, height: f64) -> Canvas {
    Canvas {
        width,
        height,
        preamble: Preamble { tx: 0.0, ty: 0.0 },
        degenerate_y_repair: false,
        alias_namespace: false,
        scale: 1,
    }
}

fn png_raster(payload: Vec<u8>) -> Raster {
    Raster {
        format: RasterFormat::Png,
        payload,
    }
}

fn jpeg_raster(payload: Vec<u8>) -> Raster {
    Raster {
        format: RasterFormat::Jpeg { zero_padded: false },
        payload,
    }
}

fn drawing_with(images: Vec<(Raster, (f64, f64, f64, f64))>) -> Drawing {
    let mut drawing = Drawing::new(canvas(200.0, 200.0));
    for (raster, (x, y, width, height)) in images {
        drawing.items.push(Item::Draw(Draw {
            body: DrawBody::Image(ImageDraw {
                raster,
                arrangement: ImageArrangement::Placed {
                    x,
                    y,
                    width,
                    height,
                },
            }),
            ..Draw::default()
        }));
    }
    drawing
}

fn png_rgb(width: u32, height: u32, rgb: &[u8]) -> Vec<u8> {
    assert_eq!(rgb.len(), (width * height * 3) as usize);
    let rgba: Vec<u8> = rgb
        .as_chunks::<3>()
        .0
        .iter()
        .flat_map(|pixel| [pixel[0], pixel[1], pixel[2], 255])
        .collect();
    eikopixel_png::encode_rgba8(width, height, &rgba).expect("PNG encode")
}

fn png_rgba(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
    eikopixel_png::encode_rgba8(width, height, rgba).expect("PNG encode")
}

fn tiff_orientation_block(orientation: u16) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"II");
    out.extend_from_slice(&42u16.to_le_bytes());
    out.extend_from_slice(&8u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&0x0112u16.to_le_bytes());
    out.extend_from_slice(&3u16.to_le_bytes());
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(&orientation.to_le_bytes());
    out.extend_from_slice(&[0, 0]);
    out.extend_from_slice(&0u32.to_le_bytes());
    out
}

fn inject_jpeg_exif(jpeg: Vec<u8>, orientation: u16) -> Vec<u8> {
    let mut body = b"Exif\0\0".to_vec();
    body.extend_from_slice(&tiff_orientation_block(orientation));
    let length = (body.len() + 2) as u16;
    let mut segment = vec![0xFF, 0xE1];
    segment.extend_from_slice(&length.to_be_bytes());
    segment.extend_from_slice(&body);
    let mut out = jpeg;
    out.splice(2..2, segment);
    out
}

fn inject_jpeg_icc(jpeg: Vec<u8>, icc: &[u8]) -> Vec<u8> {
    let mut body = b"ICC_PROFILE\0".to_vec();
    body.extend_from_slice(&[1, 1]);
    body.extend_from_slice(icc);
    let length = (body.len() + 2) as u16;
    let mut segment = vec![0xFF, 0xE2];
    segment.extend_from_slice(&length.to_be_bytes());
    segment.extend_from_slice(&body);
    let mut out = jpeg;
    out.splice(2..2, segment);
    out
}

fn inject_jpeg_icc_chunks(jpeg: Vec<u8>, profile: &[u8]) -> Vec<u8> {
    let split = profile.len() / 2;
    let chunks: [&[u8]; 2] = [&profile[..split], &profile[split..]];
    let count = chunks.len() as u8;
    let mut out = jpeg;
    let mut offset = 2;
    for (index, chunk) in chunks.iter().enumerate() {
        let mut body = b"ICC_PROFILE\0".to_vec();
        body.extend_from_slice(&[index as u8 + 1, count]);
        body.extend_from_slice(chunk);
        let length = (body.len() + 2) as u16;
        let mut segment = vec![0xFF, 0xE2];
        segment.extend_from_slice(&length.to_be_bytes());
        segment.extend_from_slice(&body);
        let segment_len = segment.len();
        out.splice(offset..offset, segment);
        offset += segment_len;
    }
    out
}

fn inject_jpeg_malformed_icc(jpeg: Vec<u8>) -> Vec<u8> {
    // Declares two chunks and supplies only one.
    let mut body = b"ICC_PROFILE\0".to_vec();
    body.extend_from_slice(&[1, 2]);
    body.extend_from_slice(&[0u8; 32]);
    let length = (body.len() + 2) as u16;
    let mut segment = vec![0xFF, 0xE2];
    segment.extend_from_slice(&length.to_be_bytes());
    segment.extend_from_slice(&body);
    let mut out = jpeg;
    out.splice(2..2, segment);
    out
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn png_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut crc_input = kind.to_vec();
    crc_input.extend_from_slice(data);
    out.extend_from_slice(&crc32(&crc_input).to_be_bytes());
    out
}

fn png_insert_chunks(png: Vec<u8>, chunks: &[Vec<u8>]) -> Vec<u8> {
    // Signature (8) + IHDR chunk (25) = 33 bytes.
    assert!(png.len() > 33);
    let mut out = png[..33].to_vec();
    for chunk in chunks {
        out.extend_from_slice(chunk);
    }
    out.extend_from_slice(&png[33..]);
    out
}

fn png_icc_chunk(name: &str, icc: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(icc).unwrap();
    let compressed = encoder.finish().unwrap();
    let mut data = name.as_bytes().to_vec();
    data.push(0);
    data.push(0);
    data.extend_from_slice(&compressed);
    png_chunk(b"iCCP", &data)
}

fn png_exif_chunk(orientation: u16) -> Vec<u8> {
    png_chunk(b"eXIf", &tiff_orientation_block(orientation))
}

fn inflate(bytes: &[u8]) -> Vec<u8> {
    let mut decoder = flate2::read::ZlibDecoder::new(bytes);
    let mut out = Vec::new();
    decoder.read_to_end(&mut out).expect("zlib stream decodes");
    out
}

fn deflate(bytes: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(bytes).unwrap();
    encoder.finish().unwrap()
}

#[derive(Clone, Debug)]
struct ImageStream {
    oid: i64,
    dict: Vec<(Value, Value)>,
    bytes: Vec<u8>,
}

impl ImageStream {
    fn get(&self, key: &[u8]) -> Option<&Value> {
        self.dict
            .iter()
            .find(|(name, _)| matches!(name, Value::Name(raw) if raw == key))
            .map(|(_, value)| value)
    }

    fn name(&self, key: &[u8]) -> Option<&[u8]> {
        match self.get(key) {
            Some(Value::Name(name)) => Some(name),
            _ => None,
        }
    }

    fn int(&self, key: &[u8]) -> Option<i64> {
        match self.get(key) {
            Some(Value::Integer(value)) => Some(*value),
            _ => None,
        }
    }

    fn decompressed(&self) -> Vec<u8> {
        match self.name(b"Filter") {
            Some(b"FlateDecode") => inflate(&self.bytes),
            _ => self.bytes.clone(),
        }
    }

    fn decode_array(&self) -> Option<Vec<f64>> {
        let Some(Value::Array(items)) = self.get(b"Decode") else {
            return None;
        };
        Some(
            items
                .iter()
                .map(|item| match item {
                    Value::Integer(value) => *value as f64,
                    Value::Real(value) => *value,
                    _ => f64::NAN,
                })
                .collect(),
        )
    }
}

fn dict_get<'a>(dict: &'a [(Value, Value)], key: &[u8]) -> Option<&'a Value> {
    dict.iter()
        .find(|(name, _)| matches!(name, Value::Name(raw) if raw == key))
        .map(|(_, value)| value)
}

fn resolve_stream(doc: &Document, value: &Value) -> Option<ImageStream> {
    match value {
        Value::Reference { oid, gen } => match &doc.object(*oid, *gen)?.value {
            Value::Stream { dict, bytes } => Some(ImageStream {
                oid: *oid,
                dict: dict.clone(),
                bytes: bytes.clone(),
            }),
            _ => None,
        },
        Value::Stream { dict, bytes } => Some(ImageStream {
            oid: 0,
            dict: dict.clone(),
            bytes: bytes.clone(),
        }),
        _ => None,
    }
}

fn all_image_streams(doc: &Document) -> Vec<ImageStream> {
    let mut out: Vec<ImageStream> = doc
        .objects
        .iter()
        .filter_map(|(oid, object)| match &object.value {
            Value::Stream { dict, bytes }
                if dict_get(dict, b"Subtype") == Some(&Value::name(b"Image")) =>
            {
                Some(ImageStream {
                    oid: *oid,
                    dict: dict.clone(),
                    bytes: bytes.clone(),
                })
            }
            _ => None,
        })
        .collect();
    out.sort_by_key(|stream| stream.oid);
    out
}

fn main_images(doc: &Document) -> Vec<ImageStream> {
    let all = all_image_streams(doc);
    let mut smask_oids = BTreeSet::new();
    for stream in &all {
        if let Some(Value::Reference { oid, .. }) = stream.get(b"SMask") {
            smask_oids.insert(*oid);
        }
    }
    all.into_iter()
        .filter(|stream| !smask_oids.contains(&stream.oid))
        .collect()
}

fn smask_of(doc: &Document, image: &ImageStream) -> Option<ImageStream> {
    resolve_stream(doc, image.get(b"SMask")?)
}

fn icc_of(doc: &Document, image: &ImageStream) -> Option<(ImageStream, i64)> {
    let Some(Value::Array(items)) = image.get(b"ColorSpace") else {
        return None;
    };
    if items.first() != Some(&Value::name(b"ICCBased")) {
        return None;
    }
    let stream = resolve_stream(doc, items.get(1)?)?;
    let n = stream.int(b"N")?;
    Some((stream, n))
}

fn indexed_of(image: &ImageStream) -> Option<(Vec<u8>, u8)> {
    let Some(Value::Array(items)) = image.get(b"ColorSpace") else {
        return None;
    };
    if items.first() != Some(&Value::name(b"Indexed")) {
        return None;
    }
    let hival = match items.get(2)? {
        Value::Integer(value) => *value as u8,
        _ => return None,
    };
    let lookup = items.get(3)?.as_bytes()?.to_vec();
    Some((lookup, hival))
}

fn lowered_pdf(
    drawing: &Drawing,
    options: &ImagePipelineOptions,
) -> (Vec<u8>, eikogram_pdf::LoweredDocument) {
    let lowered = eikogram_pdf::drawing_to_document_with_options(drawing, options)
        .expect("lowering succeeds");
    let bytes = to_bytes(&lowered.document);
    (bytes, lowered)
}

fn codes(loss: &eikogram::LossReport) -> Vec<&str> {
    loss.entries()
        .iter()
        .map(|entry| entry.code.as_str())
        .collect()
}

// ---------------------------------------------------------------------------
// Formats, colour spaces, filters.
// ---------------------------------------------------------------------------

#[test]
fn a_png_lowers_to_a_flate_rgb_xobject_and_round_trips() {
    let rgb = vec![
        255, 0, 0, 0, 255, 0, //
        0, 0, 255, 255, 255, 255,
    ];
    let payload = png_rgb(2, 2, &rgb);
    let drawing = drawing_with(vec![(png_raster(payload), (10.0, 20.0, 30.0, 40.0))]);
    let (bytes, lowered) = lowered_pdf(&drawing, &ImagePipelineOptions::default());
    assert!(
        lowered.loss.is_faithful(),
        "lossless PNG embedding must be faithful: {}",
        lowered.loss
    );

    let reparsed = parse(&bytes).expect("lowered PDF parses");
    let images = main_images(&reparsed);
    assert_eq!(images.len(), 1, "{images:?}");
    let image = &images[0];
    assert_eq!(image.name(b"Type"), Some(b"XObject".as_slice()));
    assert_eq!(image.name(b"Subtype"), Some(b"Image".as_slice()));
    assert_eq!(image.int(b"Width"), Some(2));
    assert_eq!(image.int(b"Height"), Some(2));
    assert_eq!(image.name(b"ColorSpace"), Some(b"DeviceRGB".as_slice()));
    assert_eq!(image.int(b"BitsPerComponent"), Some(8));
    assert_eq!(image.name(b"Filter"), Some(b"FlateDecode".as_slice()));
    assert!(image.get(b"SMask").is_none());
    assert!(image.get(b"Decode").is_none());
    assert_eq!(image.decompressed(), rgb);

    // The lowered document is stable through parse -> write.
    assert_eq!(to_bytes(&reparsed), bytes);
    // Content stream places the image at (10, 20) in a 30x40 box on the
    // 200-high page: PDF y = 200 - (20 + 40) = 140.
    let content = String::from_utf8(reparsed.pages()[0].content_bytes().unwrap()).unwrap();
    assert!(content.contains("30 0 0 40 10 140 cm"), "{content}");
    assert!(content.contains("/Im1 Do"), "{content}");
}

#[test]
fn decodable_formats_embed_as_lossless_flate() {
    let rgb = vec![200, 30, 40, 10, 220, 80, 30, 40, 200, 250, 240, 20];
    let surface = Surface::from_rgb8(2, 2, rgb.clone()).unwrap();
    let rgba: Vec<u8> = rgb
        .as_chunks::<3>()
        .0
        .iter()
        .flat_map(|pixel| [pixel[0], pixel[1], pixel[2], 255])
        .collect();
    let rgba_surface = Surface::from_rgba8(2, 2, rgba).unwrap();

    let cases: Vec<(ImageFormat, Vec<u8>)> = vec![
        (ImageFormat::Png, png_rgb(2, 2, &rgb)),
        (
            ImageFormat::Pnm,
            eikopixel_pnm::encode(&surface, &eikopixel_pnm::EncodeOptions::default())
                .unwrap()
                .0,
        ),
        (
            ImageFormat::Tga,
            eikopixel_tga::encode(&surface, &eikopixel_tga::EncodeOptions::default())
                .unwrap()
                .0,
        ),
        (
            ImageFormat::Qoi,
            eikopixel_qoi::encode(&surface, &eikopixel_qoi::EncodeOptions::default())
                .unwrap()
                .0,
        ),
        (
            ImageFormat::Dds,
            eikopixel_dds::encode(&rgba_surface, &eikopixel_dds::EncodeOptions::default())
                .unwrap()
                .0,
        ),
        (
            ImageFormat::WebP,
            eikopixel_webp::encode(&surface, &eikopixel_webp::EncodeOptions::default())
                .unwrap()
                .0,
        ),
        (
            ImageFormat::Tiff,
            eikopixel_tiff::encode(&surface, &eikopixel_tiff::EncodeOptions::default())
                .unwrap()
                .0,
        ),
        (
            ImageFormat::Bmp,
            eikopixel_bmp::encode(&surface, &eikopixel_bmp::EncodeOptions::default())
                .unwrap()
                .0,
        ),
        (
            ImageFormat::Gif,
            eikopixel_gif::encode(&surface, &eikopixel_gif::EncodeOptions::default())
                .unwrap()
                .0,
        ),
    ];

    for (format, payload) in cases {
        assert_eq!(
            sniff_format(&payload),
            Some(format),
            "{} sniff",
            format.name()
        );
        // A drawing carrying the raster in its PNG slot sniffs the payload's
        // real format.
        let drawing = drawing_with(vec![(png_raster(payload), (0.0, 0.0, 20.0, 20.0))]);
        let (bytes, lowered) = lowered_pdf(&drawing, &ImagePipelineOptions::default());
        assert!(
            lowered.loss.is_faithful(),
            "{} embedding should be lossless: {}",
            format.name(),
            lowered.loss
        );
        let reparsed = parse(&bytes).unwrap();
        let images = main_images(&reparsed);
        assert_eq!(images.len(), 1, "{}: {images:?}", format.name());
        let image = &images[0];
        assert_eq!(image.int(b"Width"), Some(2), "{}", format.name());
        assert_eq!(image.int(b"Height"), Some(2), "{}", format.name());
        assert_eq!(
            image.name(b"Filter"),
            Some(b"FlateDecode".as_slice()),
            "{}",
            format.name()
        );
        assert_eq!(image.int(b"BitsPerComponent"), Some(8), "{}", format.name());
        match format {
            ImageFormat::Gif => {
                // GIF frames re-index into an Indexed colour space.
                let (lookup, hival) = indexed_of(image).expect("GIF is Indexed");
                assert_eq!(lookup.len(), (usize::from(hival) + 1) * 3);
                let indices = image.decompressed();
                assert_eq!(indices.len(), 4);
                let decoded: Vec<u8> = indices
                    .iter()
                    .flat_map(|&index| {
                        let at = usize::from(index) * 3;
                        [lookup[at], lookup[at + 1], lookup[at + 2]]
                    })
                    .collect();
                assert_eq!(decoded, rgb, "GIF palette reconstructs the pixels");
            }
            _ => {
                assert_eq!(
                    image.name(b"ColorSpace"),
                    Some(b"DeviceRGB".as_slice()),
                    "{}",
                    format.name()
                );
                assert_eq!(
                    image.decompressed(),
                    rgb,
                    "{} pixels must round-trip exactly",
                    format.name()
                );
            }
        }
    }
}

#[test]
fn gray_and_cmyk_and_16bit_surfaces_use_their_colour_spaces() {
    // Grey PGM -> DeviceGray, 8-bit Flate.
    let gray = Surface::from_gray8(2, 1, vec![17, 200]).unwrap();
    let pgm = eikopixel_pnm::encode(&gray, &eikopixel_pnm::EncodeOptions::default())
        .unwrap()
        .0;
    let prepared = prepare_image(&pgm, None, &ImagePipelineOptions::default(), None).unwrap();
    assert_eq!(prepared.color_space, ImageColorSpace::DeviceGray);
    assert_eq!(prepared.bits_per_component, 8);
    assert_eq!(prepared.filter, ImageFilter::FlateDecode);
    assert_eq!(inflate(&prepared.data), vec![17, 200]);

    // 16-bit RGB PAM -> DeviceRGB, 16-bit Flate, big-endian channels.
    let rgb16: Vec<u16> = vec![
        0xFFFF, 0, 0, 0, 0x8000, 0xFFFF, //
        0x1234, 0x5678, 0x9ABC, 0, 0, 0,
    ];
    let mut pam = b"P7\nWIDTH 2\nHEIGHT 2\nDEPTH 3\nMAXVAL 65535\nTUPLTYPE RGB\nENDHDR\n".to_vec();
    for value in &rgb16 {
        pam.extend_from_slice(&value.to_be_bytes());
    }
    let (surface, _) = eikopixel_pnm::decode(&pam).expect("PAM 16-bit decode");
    assert_eq!(surface.color_type, ColorType::Rgb16);
    let prepared = prepare_image(&pam, None, &ImagePipelineOptions::default(), None).unwrap();
    assert_eq!(prepared.color_space, ImageColorSpace::DeviceRgb);
    assert_eq!(prepared.bits_per_component, 16);
    assert_eq!(prepared.filter, ImageFilter::FlateDecode);
    assert_eq!(inflate(&prepared.data), pam[pam.len() - 24..].to_vec());
    assert!(prepared.smask.is_none());

    // 16-bit RGBA PAM -> DeviceRGB 16-bit + 8-bit SMask.
    let mut pam =
        b"P7\nWIDTH 2\nHEIGHT 1\nDEPTH 4\nMAXVAL 65535\nTUPLTYPE RGB_ALPHA\nENDHDR\n".to_vec();
    for value in [65535u16, 0, 0, 65535, 0, 0, 65535, 32768] {
        pam.extend_from_slice(&value.to_be_bytes());
    }
    let prepared = prepare_image(&pam, None, &ImagePipelineOptions::default(), None).unwrap();
    assert_eq!(prepared.color_space, ImageColorSpace::DeviceRgb);
    assert_eq!(prepared.bits_per_component, 16);
    let smask = prepared.smask.as_ref().expect("alpha SMask");
    assert_eq!(smask.width, 2);
    assert_eq!(smask.height, 1);
    assert_eq!(inflate(&smask.data), vec![255, 128]);
    let raw = inflate(&prepared.data);
    assert_eq!(raw.len(), 2 * 6);
    assert_eq!(&raw[0..6], &[0xFF, 0xFF, 0, 0, 0, 0]);
    assert!(codes(&prepared.loss).contains(&"image-smask-8bit"));

    // CMYK PAM -> DeviceCMYK, 8-bit Flate, exact inks.
    let inks = vec![0u8, 0, 0, 255, 0, 255, 255, 0];
    let mut pam = b"P7\nWIDTH 2\nHEIGHT 1\nDEPTH 4\nMAXVAL 255\nTUPLTYPE CMYK\nENDHDR\n".to_vec();
    pam.extend_from_slice(&inks);
    let prepared = prepare_image(&pam, None, &ImagePipelineOptions::default(), None).unwrap();
    assert_eq!(prepared.color_space, ImageColorSpace::DeviceCmyk);
    assert_eq!(prepared.bits_per_component, 8);
    assert_eq!(prepared.filter, ImageFilter::FlateDecode);
    assert_eq!(inflate(&prepared.data), inks);
    assert!(prepared.smask.is_none());
    assert!(prepared.decode.is_none());
}

#[test]
fn indexed_surface_writes_palette_lookup_and_palette_alpha_smask() {
    let palette = vec![
        PaletteEntry {
            red: 255,
            green: 0,
            blue: 0,
            alpha: 255,
        },
        PaletteEntry {
            red: 0,
            green: 0,
            blue: 255,
            alpha: 128,
        },
    ];
    let surface = Surface::from_indexed8(2, 1, vec![0, 1], palette).unwrap();
    let prepared = prepare_surface(
        &surface,
        ImageFormat::Gif,
        &ImagePipelineOptions::default(),
        None,
    )
    .unwrap();
    assert_eq!(
        prepared.color_space,
        ImageColorSpace::Indexed {
            hival: 1,
            lookup: vec![255, 0, 0, 0, 0, 255],
        }
    );
    assert_eq!(prepared.filter, ImageFilter::FlateDecode);
    assert_eq!(inflate(&prepared.data), vec![0, 1]);
    assert!(prepared.icc_profile.is_none());
    let smask = prepared.smask.as_ref().expect("palette alpha SMask");
    assert_eq!(inflate(&smask.data), vec![255, 128]);

    // The XObject dictionary carries the Indexed array and the SMask.
    let value = prepared.xobject_value(Some(9), None).unwrap();
    let Value::Stream { dict, .. } = value else {
        panic!("not a stream");
    };
    let Some(Value::Array(items)) = dict_get(&dict, b"ColorSpace") else {
        panic!("no ColorSpace array");
    };
    assert_eq!(items[0], Value::name(b"Indexed"));
    assert_eq!(items[1], Value::name(b"DeviceRGB"));
    assert_eq!(items[2], Value::Integer(1));
    assert_eq!(items[3], Value::HexString(vec![255, 0, 0, 0, 0, 255]));
    assert!(matches!(
        dict_get(&dict, b"SMask"),
        Some(Value::Reference { oid: 9, .. })
    ));
}

// ---------------------------------------------------------------------------
// Alpha as SMask.
// ---------------------------------------------------------------------------

#[test]
fn png_alpha_becomes_an_smask_and_opaque_alpha_is_dropped() {
    let rgba = vec![
        255, 0, 0, 255, 0, 255, 0, 128, //
        0, 0, 255, 0, 255, 255, 255, 64,
    ];
    let payload = png_rgba(2, 2, &rgba);
    let drawing = drawing_with(vec![(png_raster(payload), (0.0, 0.0, 20.0, 20.0))]);
    let (bytes, lowered) = lowered_pdf(&drawing, &ImagePipelineOptions::default());
    assert!(lowered.loss.is_faithful(), "{}", lowered.loss);
    let reparsed = parse(&bytes).unwrap();
    let images = main_images(&reparsed);
    assert_eq!(images.len(), 1);
    let image = &images[0];
    assert_eq!(image.name(b"ColorSpace"), Some(b"DeviceRGB".as_slice()));
    assert_eq!(image.int(b"BitsPerComponent"), Some(8));
    assert_eq!(
        image.decompressed(),
        vec![255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255]
    );
    let smask = smask_of(&reparsed, image).expect("SMask stream");
    assert_eq!(smask.name(b"Subtype"), Some(b"Image".as_slice()));
    assert_eq!(smask.name(b"ColorSpace"), Some(b"DeviceGray".as_slice()));
    assert_eq!(smask.int(b"Width"), Some(2));
    assert_eq!(smask.int(b"Height"), Some(2));
    assert_eq!(smask.int(b"BitsPerComponent"), Some(8));
    assert_eq!(smask.name(b"Filter"), Some(b"FlateDecode".as_slice()));
    assert_eq!(smask.decompressed(), vec![255, 128, 0, 64]);

    // Fully opaque RGBA: no SMask, RGB samples only.
    let opaque = vec![1, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255, 10, 11, 12, 255];
    let payload = png_rgba(2, 2, &opaque);
    let prepared = prepare_image(&payload, None, &ImagePipelineOptions::default(), None).unwrap();
    assert!(prepared.smask.is_none());
    assert_eq!(
        inflate(&prepared.data),
        vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]
    );
}

#[test]
fn downsampling_an_indexed_surface_expands_it_through_the_palette() {
    let palette = vec![
        PaletteEntry {
            red: 255,
            green: 0,
            blue: 0,
            alpha: 255,
        },
        PaletteEntry {
            red: 0,
            green: 0,
            blue: 255,
            alpha: 255,
        },
    ];
    let surface = Surface::from_indexed8(4, 1, vec![0, 1, 0, 1], palette).unwrap();
    let options = ImagePipelineOptions {
        color: ImageCompression::zip().with_downsample(Downsample::Average, 36.0, 36.0),
        ..ImagePipelineOptions::default()
    };
    // 4 px over 4 pt = 72 ppi; 36 ppi gives 2 px.
    let prepared = prepare_surface(&surface, ImageFormat::Gif, &options, Some(4.0)).unwrap();
    assert_eq!((prepared.width, prepared.height), (2, 1));
    assert_eq!(prepared.color_space, ImageColorSpace::DeviceRgb);
    assert_eq!(prepared.filter, ImageFilter::FlateDecode);
    assert_eq!(inflate(&prepared.data).len(), 2 * 3);
    let loss = codes(&prepared.loss);
    assert!(loss.contains(&"image-resampled"), "{loss:?}");
    assert!(loss.contains(&"image-indexed-expanded"), "{loss:?}");
}

#[test]
fn gray_alpha_surface_writes_device_gray_and_smask() {
    // Gray+alpha PAM: (10, 255) and (200, 64).
    let mut pam =
        b"P7\nWIDTH 2\nHEIGHT 1\nDEPTH 2\nMAXVAL 255\nTUPLTYPE GRAYSCALE_ALPHA\nENDHDR\n".to_vec();
    pam.extend_from_slice(&[10, 255, 200, 64]);
    let prepared = prepare_image(&pam, None, &ImagePipelineOptions::default(), None).unwrap();
    assert_eq!(prepared.color_space, ImageColorSpace::DeviceGray);
    assert_eq!(inflate(&prepared.data), vec![10, 200]);
    let smask = prepared.smask.as_ref().expect("gray alpha SMask");
    assert_eq!(inflate(&smask.data), vec![255, 64]);
}

// ---------------------------------------------------------------------------
// ICC tagging with eikopixel-cms.
// ---------------------------------------------------------------------------

#[test]
fn untagged_rgb_can_be_tagged_with_the_eikopixel_cms_srgb_profile() {
    let payload = png_rgb(2, 1, &[200, 60, 30, 30, 60, 200]);
    let options = ImagePipelineOptions::default().with_srgb_tagging();
    let drawing = drawing_with(vec![(png_raster(payload.clone()), (0.0, 0.0, 20.0, 10.0))]);
    let (bytes, _) = lowered_pdf(&drawing, &options);
    let reparsed = parse(&bytes).unwrap();
    let image = &main_images(&reparsed)[0];
    let (icc_stream, n) = icc_of(&reparsed, image).expect("ICCBased colour space");
    assert_eq!(n, 3);
    assert_eq!(icc_stream.name(b"Alternate"), Some(b"DeviceRGB".as_slice()));
    assert_eq!(icc_stream.bytes, srgb_icc_profile());
    let profile = eikopixel_cms::Profile::parse(&icc_stream.bytes).expect("valid ICC");
    assert_eq!(profile.color_space, eikopixel_cms::ColorSpace::Rgb);

    // Default options leave the image DeviceRGB with no ICC stream.
    let prepared = prepare_image(&payload, None, &ImagePipelineOptions::default(), None).unwrap();
    assert_eq!(prepared.color_space, ImageColorSpace::DeviceRgb);
    assert!(prepared.icc_profile.is_none());

    // The same profile works as an sRGB OutputIntent over the existing
    // prepress output-intent builder, and can be attached to a lowered
    // document.
    let intent = srgb_output_intent().expect("sRGB OutputIntent");
    assert_eq!(intent.channels, 3);
    assert_eq!(intent.profile, srgb_icc_profile());
    let mut document = eikogram_pdf::drawing_to_document(&Drawing::new(canvas(10.0, 10.0)))
        .unwrap()
        .document;
    eikogram_pdf::prepress::set_output_intent(&mut document, &intent).unwrap();
    let reparsed = parse(&to_bytes(&document)).unwrap();
    let catalog = reparsed.catalog().expect("catalog");
    assert!(catalog.get(b"OutputIntents").is_some());
}

#[test]
fn an_images_own_icc_profile_is_embedded_and_kept_over_srgb_tagging() {
    let profile = eikopixel_cms::Builtin::DisplayP3
        .profile()
        .clone()
        .with_encoded_bytes()
        .to_bytes()
        .to_vec();
    let png = png_insert_chunks(
        png_rgb(2, 1, &[200, 60, 30, 30, 60, 200]),
        &[png_icc_chunk("Display P3", &profile)],
    );
    for options in [
        ImagePipelineOptions::default(),
        ImagePipelineOptions::default().with_srgb_tagging(),
    ] {
        let prepared = prepare_image(&png, None, &options, None).unwrap();
        assert!(prepared.loss.is_faithful(), "{}", prepared.loss);
        assert_eq!(
            prepared.color_space,
            ImageColorSpace::IccBased { components: 3 }
        );
        assert_eq!(prepared.icc_profile.as_ref().unwrap().profile, profile);
    }

    // A JPEG APP2 ICC profile is preserved on the DCT pass-through.
    let jpeg = inject_jpeg_icc(
        eikopixel_jpeg::encode(
            &Surface::from_rgb8(2, 1, vec![200, 60, 30, 30, 60, 200]).unwrap(),
            &eikopixel_jpeg::EncodeOptions::default(),
        )
        .unwrap()
        .0,
        &profile,
    );
    let prepared = prepare_image(
        &jpeg,
        Some(ImageFormat::Jpeg),
        &ImagePipelineOptions::default(),
        None,
    )
    .unwrap();
    assert_eq!(prepared.filter, ImageFilter::DctDecode);
    assert_eq!(
        prepared.color_space,
        ImageColorSpace::IccBased { components: 3 }
    );
    assert_eq!(prepared.icc_profile.as_ref().unwrap().profile, profile);
    assert_eq!(prepared.data, jpeg, "pass-through bytes unchanged");

    // A downsampled/decoded JPEG keeps its own ICC profile too.
    let options = ImagePipelineOptions {
        color: ImageCompression::zip().with_downsample(Downsample::Subsample, 36.0, 36.0),
        ..ImagePipelineOptions::default()
    };
    let prepared = prepare_image(&jpeg, Some(ImageFormat::Jpeg), &options, Some(1.0)).unwrap();
    assert_eq!((prepared.width, prepared.height), (1, 1));
    assert_eq!(
        prepared.color_space,
        ImageColorSpace::IccBased { components: 3 }
    );
    assert_eq!(prepared.icc_profile.as_ref().unwrap().profile, profile);
}

#[test]
fn invalid_or_mismatched_icc_profiles_are_dropped_loudly() {
    // Garbage iCCP payload.
    let png = png_insert_chunks(
        png_rgb(2, 1, &[1, 2, 3, 4, 5, 6]),
        &[png_icc_chunk("broken", &[0u8; 64])],
    );
    let prepared = prepare_image(&png, None, &ImagePipelineOptions::default(), None).unwrap();
    assert_eq!(prepared.color_space, ImageColorSpace::DeviceRgb);
    assert!(prepared.icc_profile.is_none());
    assert!(
        codes(&prepared.loss).contains(&"image-icc-dropped"),
        "{}",
        prepared.loss
    );

    // A CMYK profile dropped on an RGB image (colour-space mismatch).
    let cmyk = eikopixel_cms::builtin::COATED_CMYK_ICC;
    let png = png_insert_chunks(
        png_rgb(2, 1, &[1, 2, 3, 4, 5, 6]),
        &[png_icc_chunk("wrong-space", cmyk)],
    );
    let prepared = prepare_image(&png, None, &ImagePipelineOptions::default(), None).unwrap();
    assert_eq!(prepared.color_space, ImageColorSpace::DeviceRgb);
    assert!(prepared.icc_profile.is_none());
    assert!(
        codes(&prepared.loss).contains(&"image-icc-dropped"),
        "{}",
        prepared.loss
    );

    // Malformed JPEG ICC chunks (declared 2, supplied 1).
    let jpeg = inject_jpeg_malformed_icc(
        eikopixel_jpeg::encode(
            &Surface::from_rgb8(1, 1, vec![10, 20, 30]).unwrap(),
            &eikopixel_jpeg::EncodeOptions::default(),
        )
        .unwrap()
        .0,
    );
    let prepared = prepare_image(
        &jpeg,
        Some(ImageFormat::Jpeg),
        &ImagePipelineOptions::default(),
        None,
    )
    .unwrap();
    assert_eq!(prepared.color_space, ImageColorSpace::DeviceRgb);
    assert!(prepared.icc_profile.is_none());
    assert!(
        codes(&prepared.loss).contains(&"image-icc-dropped"),
        "{}",
        prepared.loss
    );
}

// ---------------------------------------------------------------------------
// JPEG pass-through and CMYK JPEG handling.
// ---------------------------------------------------------------------------

fn jpeg_payload(surface: &Surface, quality: u8) -> Vec<u8> {
    eikopixel_jpeg::encode(
        surface,
        &eikopixel_jpeg::EncodeOptions {
            quality,
            chroma_subsampling: eikopixel_jpeg::ChromaSubsampling::R444,
            ..eikopixel_jpeg::EncodeOptions::default()
        },
    )
    .unwrap()
    .0
}

#[test]
fn jpeg_passes_through_as_dctdecode_unchanged() {
    let surface = Surface::from_rgb8(4, 2, (0..24).map(|v| (v * 9) as u8).collect()).unwrap();
    let payload = jpeg_payload(&surface, 85);
    let drawing = drawing_with(vec![(
        jpeg_raster(payload.clone()),
        (10.0, 20.0, 40.0, 20.0),
    )]);
    let (bytes, lowered) = lowered_pdf(&drawing, &ImagePipelineOptions::default());
    assert!(lowered.loss.is_faithful(), "{}", lowered.loss);
    let reparsed = parse(&bytes).unwrap();
    let images = main_images(&reparsed);
    assert_eq!(images.len(), 1);
    let image = &images[0];
    assert_eq!(image.name(b"Filter"), Some(b"DCTDecode".as_slice()));
    assert_eq!(image.int(b"Width"), Some(4));
    assert_eq!(image.int(b"Height"), Some(2));
    assert_eq!(image.name(b"ColorSpace"), Some(b"DeviceRGB".as_slice()));
    assert_eq!(image.int(b"BitsPerComponent"), Some(8));
    assert_eq!(image.bytes, payload, "JPEG passes through byte for byte");
    assert!(image.get(b"Decode").is_none());
    assert!(image.get(b"SMask").is_none());
}

#[test]
fn cmyk_jpeg_with_adobe_app14_passes_through_with_decode_array() {
    let inks = vec![0u8, 0, 0, 255, 0, 255, 255, 0, 255, 0, 0, 0, 0, 0, 255, 0];
    let surface = Surface::from_cmyk8(4, 1, inks.clone()).unwrap();
    let payload = jpeg_payload(&surface, 100);
    assert!(
        payload.windows(5).any(|window| window == b"Adobe"),
        "the encoder writes the Adobe APP14 marker"
    );
    let drawing = drawing_with(vec![(jpeg_raster(payload.clone()), (0.0, 0.0, 40.0, 10.0))]);
    let (bytes, lowered) = lowered_pdf(&drawing, &ImagePipelineOptions::default());
    assert!(lowered.loss.is_faithful(), "{}", lowered.loss);
    let reparsed = parse(&bytes).unwrap();
    let image = &main_images(&reparsed)[0];
    assert_eq!(image.name(b"Filter"), Some(b"DCTDecode".as_slice()));
    assert_eq!(image.name(b"ColorSpace"), Some(b"DeviceCMYK".as_slice()));
    assert_eq!(image.bytes, payload, "CMYK JPEG passes through unchanged");
    let decode = image.decode_array().expect("Decode array");
    assert_eq!(decode, vec![1.0, 0.0, 1.0, 0.0, 1.0, 0.0, 1.0, 0.0]);

    // Applying the PDF Decode array to the stored JPEG samples gives the
    // original inks (within JPEG loss).
    let (raw, _) = eikopixel_jpeg::decode(&payload).unwrap();
    assert_eq!(raw.color_type, ColorType::Cmyk8);
    let stored = raw.cmyk8_pixels().unwrap();
    let displayed: Vec<u8> = stored.iter().map(|value| 255 - *value).collect();
    for (got, expected) in displayed.iter().zip(&inks) {
        assert!(
            (*got as i32 - *expected as i32).abs() <= 24,
            "displayed {displayed:?} vs inks {inks:?}"
        );
    }
}

#[test]
fn unmarked_cmyk_jpeg_is_written_losslessly_as_straight_inks() {
    // Build a CMYK JPEG whose stored samples are the straight ink values we
    // want, then remove the Adobe APP14 segment so the file is an unmarked
    // CMYK JPEG per the spec (samples are inks).
    let raw_inks = vec![10u8, 20, 30, 40, 200, 100, 50, 25];
    let inverted_input: Vec<u8> = raw_inks.iter().map(|value| 255 - *value).collect();
    let surface = Surface::from_cmyk8(2, 1, inverted_input).unwrap();
    let mut payload = jpeg_payload(&surface, 100);
    // Find and strip the APP14 segment (FF EE 00 0E "Adobe" ...).
    let pos = payload
        .windows(4)
        .position(|window| window == [0xFF, 0xEE, 0x00, 0x0E])
        .expect("APP14 segment");
    payload.drain(pos..pos + 16);
    assert!(
        !payload.windows(5).any(|window| window == b"Adobe"),
        "APP14 stripped"
    );
    let prepared = prepare_image(
        &payload,
        Some(ImageFormat::Jpeg),
        &ImagePipelineOptions::default(),
        None,
    )
    .unwrap();
    assert_eq!(prepared.filter, ImageFilter::FlateDecode);
    assert_eq!(prepared.color_space, ImageColorSpace::DeviceCmyk);
    assert!(prepared.decode.is_none());
    assert_eq!(inflate(&prepared.data), raw_inks);
}

#[test]
fn downsampled_cmyk_jpeg_is_reencoded_with_its_inks_and_decode_array() {
    // A uniform CMYK image survives JPEG + nearest downsampling within
    // tolerance, and the re-encoded CMYK JPEG keeps the Decode array.
    let surface = Surface::from_cmyk8(8, 8, [40u8, 60, 80, 30].repeat(64)).unwrap();
    let payload = jpeg_payload(&surface, 100);
    let options = ImagePipelineOptions {
        color: ImageCompression::default().with_downsample(Downsample::Subsample, 72.0, 72.0),
        ..ImagePipelineOptions::default()
    };
    // 8 px over 2 pt = 288 ppi -> 72 ppi gives 2 px.
    let prepared = prepare_image(&payload, Some(ImageFormat::Jpeg), &options, Some(2.0)).unwrap();
    assert_eq!((prepared.width, prepared.height), (2, 2));
    assert_eq!(prepared.filter, ImageFilter::DctDecode);
    assert_eq!(prepared.color_space, ImageColorSpace::DeviceCmyk);
    assert_eq!(
        prepared.decode.as_deref(),
        Some(&[1.0, 0.0, 1.0, 0.0, 1.0, 0.0, 1.0, 0.0][..])
    );
    let (decoded, _) = eikopixel_jpeg::decode(&prepared.data).unwrap();
    let stored = decoded.cmyk8_pixels().unwrap();
    for channel in 0..4 {
        let displayed = 255 - stored[channel];
        assert!(
            (displayed as i32 - [40i32, 60, 80, 30][channel]).abs() <= 24,
            "channel {channel}: {displayed}"
        );
    }
}

#[test]
fn jpeg_without_sof_frame_is_reported_as_unreadable() {
    let error = prepare_image(
        &[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x02],
        Some(ImageFormat::Jpeg),
        &ImagePipelineOptions::default(),
        None,
    )
    .unwrap_err();
    assert_eq!(error.loss_code(), "image-jpeg-unreadable");
    let error = prepare_image(
        &[],
        Some(ImageFormat::Jpeg),
        &ImagePipelineOptions::default(),
        None,
    )
    .unwrap_err();
    assert_eq!(error.loss_code(), "image-jpeg-unreadable");
}

#[test]
fn a_jpeg_with_two_colour_components_has_no_pdf_colour_space() {
    // Minimal SOF0 with 2 components.
    let mut jpeg = vec![0xFF, 0xD8];
    jpeg.extend_from_slice(&[
        0xFF, 0xC0, 0x00, 0x0E, 0x08, 0x00, 0x02, 0x00, 0x03, 0x02, 0x01, 0x11, 0x00, 0x02, 0x11,
        0x01,
    ]);
    jpeg.extend_from_slice(&[0xFF, 0xD9]);
    let error = prepare_image(
        &jpeg,
        Some(ImageFormat::Jpeg),
        &ImagePipelineOptions::default(),
        None,
    )
    .unwrap_err();
    assert_eq!(error.loss_code(), "image-colorspace");
}

// ---------------------------------------------------------------------------
// EXIF orientation.
// ---------------------------------------------------------------------------

#[test]
fn jpeg_exif_orientation_keeps_bytes_and_places_upright() {
    let surface = Surface::from_rgb8(4, 2, vec![128; 24]).unwrap();
    let payload = inject_jpeg_exif(jpeg_payload(&surface, 90), 6);
    let drawing = drawing_with(vec![(
        jpeg_raster(payload.clone()),
        (10.0, 20.0, 40.0, 20.0),
    )]);
    let (bytes, lowered) = lowered_pdf(&drawing, &ImagePipelineOptions::default());
    assert!(lowered.loss.is_faithful(), "{}", lowered.loss);
    let reparsed = parse(&bytes).unwrap();
    let image = &main_images(&reparsed)[0];
    assert_eq!(image.bytes, payload, "pass-through keeps the EXIF JPEG");
    assert_eq!(image.int(b"Width"), Some(4));
    assert_eq!(image.int(b"Height"), Some(2));
    let content = String::from_utf8(reparsed.pages()[0].content_bytes().unwrap()).unwrap();
    // upright_placement(6, (40, 20)): draw size (20, 40), affine
    // [0, 1, -1, 0, 40, 0] on the 100x100... page height is 200 -> f = 200 - 20 = 180.
    assert!(content.contains("0 -20 40 0 10 180 cm"), "{content}");
    assert!(content.contains("/Im1 Do"), "{content}");

    // Orientation 3 (180°) on the same box: [-40 0 0 -20 50 180].
    let payload3 = inject_jpeg_exif(jpeg_payload(&surface, 90), 3);
    let drawing = drawing_with(vec![(jpeg_raster(payload3), (10.0, 20.0, 40.0, 20.0))]);
    let (bytes, _) = lowered_pdf(&drawing, &ImagePipelineOptions::default());
    let reparsed = parse(&bytes).unwrap();
    let content = String::from_utf8(reparsed.pages()[0].content_bytes().unwrap()).unwrap();
    assert!(content.contains("-40 0 0 -20 50 180 cm"), "{content}");

    // Ignoring EXIF orientation disables the transform but still passes
    // the bytes through.
    let options = ImagePipelineOptions::default().with_exif_orientation(false);
    let prepared = prepare_image(
        &inject_jpeg_exif(jpeg_payload(&surface, 90), 6),
        Some(ImageFormat::Jpeg),
        &options,
        None,
    )
    .unwrap();
    assert_eq!(prepared.orientation, 1);
}

#[test]
fn decoded_images_are_turned_upright_from_webp_and_png_exif() {
    // 4x2 stored pixels: red top row, blue bottom row.
    let rgb: Vec<u8> = (0..8)
        .flat_map(|i| if i < 4 { [255, 0, 0] } else { [0, 0, 255] })
        .collect();
    let surface = Surface::from_rgb8(4, 2, rgb.clone()).unwrap();
    let webp = eikopixel_webp::encode(&surface, &eikopixel_webp::EncodeOptions::default())
        .unwrap()
        .0;

    // Append a WebP EXIF chunk with orientation 6 (rotate 90° CW) and fix
    // the RIFF size field.
    let mut tiff = b"Exif\0\0".to_vec();
    tiff.extend_from_slice(&tiff_orientation_block(6));
    let mut chunk = b"EXIF".to_vec();
    chunk.extend_from_slice(&(tiff.len() as u32).to_le_bytes());
    chunk.extend_from_slice(&tiff);
    if tiff.len() % 2 == 1 {
        chunk.push(0);
    }
    let mut with_exif = webp[..12].to_vec();
    with_exif.extend_from_slice(&webp[12..]);
    with_exif.extend_from_slice(&chunk);
    let riff_size = (with_exif.len() - 8) as u32;
    with_exif[4..8].copy_from_slice(&riff_size.to_le_bytes());

    let prepared = prepare_image(&with_exif, None, &ImagePipelineOptions::default(), None).unwrap();
    assert_eq!(prepared.filter, ImageFilter::FlateDecode);
    assert_eq!(prepared.color_space, ImageColorSpace::DeviceRgb);
    // 90° CW: upright is 2 wide x 4 high; the stored top (red) row becomes
    // the right column, the stored bottom (blue) row the left column.
    assert_eq!((prepared.width, prepared.height), (2, 4));
    let raw = inflate(&prepared.data);
    let mut expected = Vec::new();
    for _ in 0..4 {
        expected.extend_from_slice(&[0, 0, 255, 255, 0, 0]);
    }
    assert_eq!(raw, expected);
    assert_eq!(prepared.orientation, 1);

    // Ignoring EXIF orientation keeps the stored 4x2 red/blue rows.
    let options = ImagePipelineOptions::default().with_exif_orientation(false);
    let prepared = prepare_image(&with_exif, None, &options, None).unwrap();
    assert_eq!((prepared.width, prepared.height), (4, 2));
    assert_eq!(inflate(&prepared.data), rgb);

    // PNG eXIf chunk: orientation 2 (mirror horizontally).
    let png = png_insert_chunks(png_rgb(2, 1, &[255, 0, 0, 0, 0, 255]), &[png_exif_chunk(2)]);
    let prepared = prepare_image(&png, None, &ImagePipelineOptions::default(), None).unwrap();
    assert_eq!((prepared.width, prepared.height), (2, 1));
    assert_eq!(inflate(&prepared.data), vec![0, 0, 255, 255, 0, 0]);
}

// ---------------------------------------------------------------------------
// Compression, downsampling, quality, class codecs.
// ---------------------------------------------------------------------------

fn gradient_png(width: u32, height: u32) -> Vec<u8> {
    let mut rgb = Vec::with_capacity((width * height * 3) as usize);
    for y in 0..height {
        for x in 0..width {
            rgb.extend_from_slice(&[
                ((x * 255) / width.max(1)) as u8,
                ((y * 255) / height.max(1)) as u8,
                (((x + y) * 97) % 255) as u8,
            ]);
        }
    }
    png_rgb(width, height, &rgb)
}

#[test]
fn downsampling_follows_the_ppi_plan_and_is_deterministic() {
    let payload = gradient_png(200, 100);
    let options = ImagePipelineOptions {
        color: ImageCompression::default().with_downsample(Downsample::Average, 72.0, 72.0),
        ..ImagePipelineOptions::default()
    };
    // 200 px over 50 pt = 288 ppi > 72 -> 50x25.
    let first = prepare_image(&payload, None, &options, Some(50.0)).unwrap();
    let second = prepare_image(&payload, None, &options, Some(50.0)).unwrap();
    assert_eq!((first.width, first.height), (50, 25));
    assert_eq!(first.filter, ImageFilter::FlateDecode);
    assert_eq!(first.data, second.data, "downsampling is deterministic");
    assert!(
        codes(&first.loss).contains(&"image-resampled"),
        "{}",
        first.loss
    );
    assert_eq!(inflate(&first.data).len(), 50 * 25 * 3);

    // Under the threshold the image keeps its size.
    let thresholded = ImagePipelineOptions {
        color: ImageCompression::default().with_downsample(Downsample::Average, 300.0, 450.0),
        ..ImagePipelineOptions::default()
    };
    let kept = prepare_image(&payload, None, &thresholded, Some(50.0)).unwrap();
    assert_eq!((kept.width, kept.height), (200, 100));
    assert_eq!(
        kept.data,
        prepare_image(&payload, None, &ImagePipelineOptions::default(), Some(50.0))
            .unwrap()
            .data
    );

    // A different placement width changes the plan and the content key.
    let small = prepare_image(&payload, None, &options, Some(25.0)).unwrap();
    assert_eq!((small.width, small.height), (25, 13));
    assert_ne!(
        image_content_key(&payload, None, &options, Some(25.0)),
        image_content_key(&payload, None, &options, Some(50.0))
    );

    // Placement width is ignored when no class downsamples.
    let plain = ImagePipelineOptions::default();
    assert_eq!(
        image_content_key(&payload, None, &plain, Some(25.0)),
        image_content_key(&payload, None, &plain, Some(50.0))
    );

    // The three methods give the same size and distinct, repeatable pixels.
    let mut outputs = Vec::new();
    for method in [
        Downsample::Average,
        Downsample::Bicubic,
        Downsample::Subsample,
    ] {
        let opts = ImagePipelineOptions {
            color: ImageCompression::default().with_downsample(method, 72.0, 72.0),
            ..ImagePipelineOptions::default()
        };
        let a = prepare_image(&payload, None, &opts, Some(50.0)).unwrap();
        let b = prepare_image(&payload, None, &opts, Some(50.0)).unwrap();
        assert_eq!((a.width, a.height), (50, 25));
        assert_eq!(a.data, b.data, "{method:?} deterministic");
        outputs.push(a.data);
    }
    assert_ne!(outputs[0], outputs[1], "average vs bicubic differ");
    assert_ne!(outputs[0], outputs[2], "average vs subsample differ");
    assert_ne!(outputs[1], outputs[2], "bicubic vs subsample differ");

    // The lowerer applies the plan from the drawing's placement box.
    let drawing = drawing_with(vec![(png_raster(payload), (10.0, 10.0, 50.0, 25.0))]);
    let (bytes, lowered) = lowered_pdf(&drawing, &options);
    assert!(codes(&lowered.loss).contains(&"image-resampled"));
    let reparsed = parse(&bytes).unwrap();
    let image = &main_images(&reparsed)[0];
    assert_eq!(image.int(b"Width"), Some(50));
    assert_eq!(image.int(b"Height"), Some(25));
    // Writing the same drawing twice is byte-identical.
    let (bytes_again, _) = lowered_pdf(&drawing, &options);
    assert_eq!(bytes, bytes_again);
}

#[test]
fn alpha_weighted_downsampling_does_not_darken_transparent_edges() {
    // 8x8 RGBA: left half transparent blue, right half opaque yellow. An
    // alpha-unaware filter would bleed the blue hidden under the transparent
    // pixels into the yellow; premultiplied resampling keeps the visible
    // pixels yellow.
    let mut rgba = Vec::new();
    for _y in 0..8 {
        for x in 0..8 {
            if x < 4 {
                rgba.extend_from_slice(&[0, 0, 255, 0]);
            } else {
                rgba.extend_from_slice(&[255, 255, 0, 255]);
            }
        }
    }
    let surface = Surface::from_rgba8(8, 8, rgba).unwrap();
    for method in [Downsample::Average, Downsample::Bicubic] {
        let options = ImagePipelineOptions {
            color: ImageCompression::default().with_downsample(method, 36.0, 36.0),
            ..ImagePipelineOptions::default()
        };
        let prepared = prepare_surface(&surface, ImageFormat::Png, &options, Some(8.0)).unwrap();
        assert_eq!((prepared.width, prepared.height), (4, 4), "{method:?}");
        assert_eq!(
            prepared.color_space,
            ImageColorSpace::DeviceRgb,
            "{method:?}"
        );
        let raw = inflate(&prepared.data);
        let alpha = inflate(&prepared.smask.as_ref().expect("SMask").data);
        let mut visible = 0;
        for (pixel, &a) in raw.as_chunks::<3>().0.iter().zip(&alpha) {
            if a > 0 {
                visible += 1;
                assert_eq!(
                    *pixel,
                    [255, 255, 0],
                    "{method:?}: pixel {pixel:?} alpha {a}"
                );
            }
        }
        assert!(visible >= 4, "{method:?}: visible pixels {visible}");
    }
}

#[test]
fn per_class_codec_and_quality_choose_dct_or_flate() {
    let payload = gradient_png(64, 64);
    let drawing = drawing_with(vec![(png_raster(payload.clone()), (0.0, 0.0, 64.0, 64.0))]);

    // Colour class JPEG at two qualities: DCTDecode, distinct sizes.
    let mut sizes = Vec::new();
    let mut datas = Vec::new();
    for quality in [20u8, 95] {
        let options = ImagePipelineOptions {
            color: ImageCompression::jpeg(quality),
            ..ImagePipelineOptions::default()
        };
        let (bytes, lowered) = lowered_pdf(&drawing, &options);
        assert!(codes(&lowered.loss).contains(&"image-jpeg-encoded"));
        let reparsed = parse(&bytes).unwrap();
        let image = &main_images(&reparsed)[0];
        assert_eq!(image.name(b"Filter"), Some(b"DCTDecode".as_slice()));
        assert_eq!(image.name(b"ColorSpace"), Some(b"DeviceRGB".as_slice()));
        assert_eq!(
            (image.int(b"Width"), image.int(b"Height")),
            (Some(64), Some(64))
        );
        assert_eq!(&image.bytes[..3], &[0xFF, 0xD8, 0xFF]);
        sizes.push(image.bytes.len());
        datas.push(image.bytes.clone());
    }
    assert_ne!(datas[0], datas[1]);
    assert!(
        sizes[0] < sizes[1],
        "quality 20 ({}) < quality 95 ({})",
        sizes[0],
        sizes[1]
    );

    // Same quality is byte-identical.
    let options = ImagePipelineOptions {
        color: ImageCompression::jpeg(60),
        ..ImagePipelineOptions::default()
    };
    let a = prepare_image(&payload, None, &options, None).unwrap();
    let b = prepare_image(&payload, None, &options, None).unwrap();
    assert_eq!(a.data, b.data);

    // Grey class selects the grey settings, not the colour settings.
    let gray = Surface::from_gray8(8, 8, (0..64).map(|v| (v * 4) as u8).collect()).unwrap();
    let pgm = eikopixel_pnm::encode(&gray, &eikopixel_pnm::EncodeOptions::default())
        .unwrap()
        .0;
    let options = ImagePipelineOptions {
        color: ImageCompression::jpeg(95),
        gray: ImageCompression::zip(),
        ..ImagePipelineOptions::default()
    };
    let prepared = prepare_image(&pgm, None, &options, None).unwrap();
    assert_eq!(prepared.filter, ImageFilter::FlateDecode);
    assert_eq!(prepared.color_space, ImageColorSpace::DeviceGray);
    let options = ImagePipelineOptions {
        gray: ImageCompression::jpeg(80),
        ..ImagePipelineOptions::default()
    };
    let prepared = prepare_image(&pgm, None, &options, None).unwrap();
    assert_eq!(prepared.filter, ImageFilter::DctDecode);
    assert_eq!(prepared.color_space, ImageColorSpace::DeviceGray);

    // Monochrome is always lossless, even when the mono codec is Jpeg.
    let mono = Surface::from_gray8(2, 1, vec![0, 255]).unwrap();
    let options = ImagePipelineOptions {
        mono: ImageCompression::jpeg(95),
        ..ImagePipelineOptions::default()
    };
    let prepared = prepare_surface(&mono, ImageFormat::Png, &options, None).unwrap();
    assert_eq!(prepared.filter, ImageFilter::FlateDecode);
    assert_eq!(prepared.color_space, ImageColorSpace::DeviceGray);
    assert_eq!(inflate(&prepared.data), vec![0, 255]);

    // A transparent image stays lossless even with the Jpeg codec.
    let rgba = vec![255, 0, 0, 255, 0, 0, 255, 128];
    let payload = png_rgba(2, 1, &rgba);
    let options = ImagePipelineOptions {
        color: ImageCompression::jpeg(90),
        ..ImagePipelineOptions::default()
    };
    let prepared = prepare_image(&payload, None, &options, None).unwrap();
    assert_eq!(prepared.filter, ImageFilter::FlateDecode);
    assert!(prepared.smask.is_some());
}

#[test]
fn downsampled_jpeg_source_stays_jpeg_with_auto_and_flate_with_zip() {
    let surface = Surface::from_rgb8(8, 8, (0..192).map(|v| (v % 251) as u8).collect()).unwrap();
    let payload = jpeg_payload(&surface, 95);
    let auto = ImagePipelineOptions {
        color: ImageCompression::default().with_downsample(Downsample::Bicubic, 72.0, 72.0),
        ..ImagePipelineOptions::default()
    };
    let prepared = prepare_image(&payload, Some(ImageFormat::Jpeg), &auto, Some(4.0)).unwrap();
    assert_eq!((prepared.width, prepared.height), (4, 4));
    assert_eq!(prepared.filter, ImageFilter::DctDecode);
    assert_eq!(prepared.color_space, ImageColorSpace::DeviceRgb);
    assert!(codes(&prepared.loss).contains(&"image-resampled"));
    assert!(codes(&prepared.loss).contains(&"image-jpeg-encoded"));

    let zip = ImagePipelineOptions {
        color: ImageCompression::zip().with_downsample(Downsample::Bicubic, 72.0, 72.0),
        ..ImagePipelineOptions::default()
    };
    let prepared = prepare_image(&payload, Some(ImageFormat::Jpeg), &zip, Some(4.0)).unwrap();
    assert_eq!((prepared.width, prepared.height), (4, 4));
    assert_eq!(prepared.filter, ImageFilter::FlateDecode);
    assert_eq!(inflate(&prepared.data).len(), 4 * 4 * 3);
}

// ---------------------------------------------------------------------------
// Cache and determinism.
// ---------------------------------------------------------------------------

#[test]
fn content_cache_reuses_successes_and_never_caches_failures() {
    let payload = png_rgb(2, 1, &[10, 20, 30, 40, 50, 60]);
    let options = ImagePipelineOptions::default();
    let mut cache = ImagePipelineCache::new();
    assert!(cache.is_empty());
    let first = cache.prepare(&payload, None, &options, None).unwrap();
    assert_eq!((cache.hits(), cache.misses(), cache.len()), (0, 1, 1));
    let second = cache.prepare(&payload, None, &options, None).unwrap();
    assert_eq!((cache.hits(), cache.misses(), cache.len()), (1, 1, 1));
    assert!(std::sync::Arc::ptr_eq(&first, &second));
    assert_eq!(first.data, second.data);

    // Different settings miss.
    let tagged = options.clone().with_srgb_tagging();
    let third = cache.prepare(&payload, None, &tagged, None).unwrap();
    assert_ne!(third.color_space, first.color_space);
    assert!(third.icc_profile.is_some() && first.icc_profile.is_none());
    assert_eq!((cache.hits(), cache.misses(), cache.len()), (1, 2, 2));

    // A failed decode is loud every time and never cached.
    let bad = b"not an image at all";
    assert!(cache.prepare(bad, None, &options, None).is_err());
    assert!(cache.prepare(bad, None, &options, None).is_err());
    assert_eq!((cache.hits(), cache.misses(), cache.len()), (1, 4, 2));

    cache.clear();
    assert!(cache.is_empty());
    // After clearing, the same payload misses again.
    cache.prepare(&payload, None, &options, None).unwrap();
    assert_eq!((cache.hits(), cache.misses(), cache.len()), (1, 5, 1));
}

#[test]
fn repeated_images_share_one_xobject_and_lowering_is_deterministic() {
    let a = png_rgb(2, 1, &[255, 0, 0, 0, 0, 255]);
    let b = png_rgb(1, 1, &[0, 255, 0]);
    let drawing = drawing_with(vec![
        (png_raster(a.clone()), (0.0, 0.0, 20.0, 10.0)),
        (png_raster(b), (30.0, 0.0, 10.0, 10.0)),
        (png_raster(a.clone()), (60.0, 0.0, 30.0, 15.0)),
    ]);
    let (bytes, lowered) = lowered_pdf(&drawing, &ImagePipelineOptions::default());
    assert!(lowered.loss.is_faithful(), "{}", lowered.loss);
    let reparsed = parse(&bytes).unwrap();
    let images = main_images(&reparsed);
    assert_eq!(images.len(), 2, "the repeated image shares one XObject");
    let content = String::from_utf8(reparsed.pages()[0].content_bytes().unwrap()).unwrap();
    assert_eq!(content.matches("/Im1 Do").count(), 2, "{content}");
    assert_eq!(content.matches("/Im2 Do").count(), 1, "{content}");

    // Byte-identical lowering and cache-key determinism.
    let (again, _) = lowered_pdf(&drawing, &ImagePipelineOptions::default());
    assert_eq!(bytes, again);
    assert_eq!(
        image_content_key(&a, None, &ImagePipelineOptions::default(), Some(20.0)),
        image_content_key(&a, None, &ImagePipelineOptions::default(), Some(30.0)),
        "without downsampling the placement width does not change the key"
    );

    // With downsampling, different placement widths get separate XObjects.
    let options = ImagePipelineOptions {
        color: ImageCompression::default().with_downsample(Downsample::Average, 10.0, 10.0),
        ..ImagePipelineOptions::default()
    };
    let big = gradient_png(100, 50);
    let drawing = drawing_with(vec![
        (png_raster(big.clone()), (0.0, 0.0, 100.0, 50.0)),
        (png_raster(big), (0.0, 90.0, 10.0, 5.0)),
    ]);
    let (bytes, _) = lowered_pdf(&drawing, &options);
    let reparsed = parse(&bytes).unwrap();
    assert_eq!(main_images(&reparsed).len(), 2);
}

// ---------------------------------------------------------------------------
// Direct embedding API and option validation.
// ---------------------------------------------------------------------------

#[test]
fn embed_image_adds_the_xobject_resource_to_a_page() {
    let empty = Drawing::new(canvas(100.0, 100.0));
    let lowered = eikogram_pdf::drawing_to_document(&empty).unwrap();
    let mut document = lowered.document;
    let payload = png_rgba(2, 1, &[255, 0, 0, 255, 0, 0, 255, 128]);
    let embedded = embed_image(
        &mut document,
        0,
        "Photo",
        &payload,
        &ImagePipelineOptions::default().with_srgb_tagging(),
        Some(20.0),
    )
    .expect("embed_image");
    assert_eq!(embedded.name, "Photo");
    assert_eq!((embedded.width, embedded.height), (2, 1));
    assert_eq!(embedded.orientation, 1);
    assert_eq!(embedded.filter, ImageFilter::FlateDecode);
    assert_eq!(
        embedded.color_space,
        ImageColorSpace::IccBased { components: 3 }
    );
    assert!(embedded.smask_oid.is_some());
    assert!(embedded.icc_oid.is_some());

    let bytes = to_bytes(&document);
    let reparsed = parse(&bytes).unwrap();
    // Page /Resources /XObject /Photo points at the image XObject.
    let page = &reparsed.pages()[0];
    let resources = page.resources().expect("/Resources");
    let xobjects = resources.get(b"XObject").expect("/XObject resources");
    let photo = xobjects.get(b"Photo").expect("/Photo resource");
    let Value::Reference { oid, .. } = photo else {
        panic!("/Photo is not a reference: {photo:?}");
    };
    let image = resolve_stream(&reparsed, photo).expect("image stream");
    assert_eq!(*oid, embedded.oid);
    assert_eq!(image.name(b"Filter"), Some(b"FlateDecode".as_slice()));
    let smask = smask_of(&reparsed, &image).expect("SMask");
    assert_eq!(smask.decompressed(), vec![255, 128]);
    let (_icc, n) = icc_of(&reparsed, &image).expect("ICCBased");
    assert_eq!(n, 3);

    assert!(matches!(
        embed_image(
            &mut document,
            9,
            "Bad",
            &payload,
            &ImagePipelineOptions::default(),
            None
        ),
        Err(ImageError::Document(_))
    ));
}

#[test]
fn a_multi_chunk_jpeg_icc_profile_is_reassembled_in_order() {
    let profile = eikopixel_cms::Builtin::DisplayP3
        .profile()
        .clone()
        .with_encoded_bytes()
        .to_bytes()
        .to_vec();
    let jpeg = inject_jpeg_icc_chunks(
        jpeg_payload(
            &Surface::from_rgb8(2, 1, vec![1, 2, 3, 4, 5, 6]).unwrap(),
            80,
        ),
        &profile,
    );
    let prepared = prepare_image(
        &jpeg,
        Some(ImageFormat::Jpeg),
        &ImagePipelineOptions::default(),
        None,
    )
    .unwrap();
    assert!(prepared.loss.is_faithful(), "{}", prepared.loss);
    assert_eq!(
        prepared.color_space,
        ImageColorSpace::IccBased { components: 3 }
    );
    assert_eq!(prepared.icc_profile.as_ref().unwrap().profile, profile);
    assert_eq!(prepared.data, jpeg);
}

#[test]
fn exif_orientation_is_applied_before_downsampling_a_jpeg() {
    // Stored 4x2: red top row, blue bottom row. Orientation 6 turns it
    // upright to 2x4 with blue left column, red right column.
    let rgb: Vec<u8> = (0..8)
        .flat_map(|i| if i < 4 { [255, 0, 0] } else { [0, 0, 255] })
        .collect();
    let surface = Surface::from_rgb8(4, 2, rgb).unwrap();
    let payload = inject_jpeg_exif(jpeg_payload(&surface, 100), 6);
    let options = ImagePipelineOptions {
        color: ImageCompression::zip().with_downsample(Downsample::Subsample, 36.0, 36.0),
        ..ImagePipelineOptions::default()
    };
    // Upright 2x4 over a 2pt placed width = 72 ppi -> 36 ppi gives 1x2.
    let prepared = prepare_image(&payload, Some(ImageFormat::Jpeg), &options, Some(2.0)).unwrap();
    assert_eq!((prepared.width, prepared.height), (1, 2));
    assert_eq!(prepared.filter, ImageFilter::FlateDecode);
    assert_eq!(prepared.orientation, 1);
    assert!(codes(&prepared.loss).contains(&"image-resampled"));
    let raw = inflate(&prepared.data);
    assert_eq!(raw.len(), 6);
    for pixel in raw.as_chunks::<3>().0.iter() {
        assert!(
            pixel[0] > 200 && pixel[1] < 60 && pixel[2] < 60,
            "expected upright red samples, got {pixel:?}"
        );
    }
}

#[test]
fn the_prepress_namespace_re_exports_the_images_module() {
    let _: eikogram_pdf::prepress::images::ImagePipelineOptions =
        eikogram_pdf::prepress::images::ImagePipelineOptions::default();
}

#[test]
fn invalid_options_are_refused_loudly() {
    let options = ImagePipelineOptions {
        color: ImageCompression {
            quality: 0,
            ..ImageCompression::default()
        },
        ..ImagePipelineOptions::default()
    };
    let error = options.check().unwrap_err();
    assert_eq!(error.loss_code(), "image-invalid-options");

    let drawing = drawing_with(vec![(
        png_raster(png_rgb(1, 1, &[1, 2, 3])),
        (0.0, 0.0, 10.0, 10.0),
    )]);
    let loss = eikogram_pdf::drawing_to_document_with_options(&drawing, &options).unwrap_err();
    assert_eq!(
        loss.entries().first().map(|entry| entry.code.as_str()),
        Some("image-invalid-options")
    );
    let error = prepare_image(
        &png_rgb(1, 1, &[1, 2, 3]),
        None,
        &ImagePipelineOptions {
            color: ImageCompression {
                ppi: f64::NAN,
                ..ImageCompression::default()
            },
            ..ImagePipelineOptions::default()
        },
        None,
    )
    .unwrap_err();
    assert_eq!(error.loss_code(), "image-invalid-options");
}

// ---------------------------------------------------------------------------
// Hostile images and loud failures.
// ---------------------------------------------------------------------------

#[test]
fn hostile_images_fail_loudly_and_do_not_take_down_the_page() {
    let valid = png_rgb(2, 1, &[10, 20, 30, 40, 50, 60]);
    let truncated_png = valid[..valid.len() / 2].to_vec();
    let mut corrupt_crc = valid.clone();
    corrupt_crc[40] ^= 0xFF;

    // A PNG header claiming 100000x100000 with a valid CRC: rejected by the
    // dimension guard before any pixel buffer is allocated.
    let mut huge_ihdr = Vec::new();
    huge_ihdr.extend_from_slice(&100_000u32.to_be_bytes());
    huge_ihdr.extend_from_slice(&100_000u32.to_be_bytes());
    huge_ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    let huge_png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]
        .into_iter()
        .chain(png_chunk(b"IHDR", &huge_ihdr))
        .chain(png_chunk(b"IDAT", &deflate(&[0; 32])))
        .chain(png_chunk(b"IEND", &[]))
        .collect::<Vec<u8>>();

    let jpeg_valid = jpeg_payload(&Surface::from_rgb8(4, 4, vec![90; 48]).unwrap(), 80);

    let cases: Vec<(&str, Vec<u8>, Option<ImageFormat>, &str)> = vec![
        ("empty", Vec::new(), None, "image-format-unsupported"),
        (
            "random",
            b"hello, not an image".to_vec(),
            None,
            "image-format-unsupported",
        ),
        (
            "truncated png",
            truncated_png.clone(),
            Some(ImageFormat::Png),
            "image-decode-failed",
        ),
        (
            "corrupt png crc",
            corrupt_crc.clone(),
            Some(ImageFormat::Png),
            "image-decode-failed",
        ),
        ("huge png", huge_png, None, "image-limits-exceeded"),
        (
            "truncated gif",
            b"GIF89a".to_vec(),
            Some(ImageFormat::Gif),
            "image-decode-failed",
        ),
        (
            "truncated webp",
            b"RIFF\0\0\0\0WEBPVP8 ".to_vec(),
            Some(ImageFormat::WebP),
            "image-decode-failed",
        ),
        (
            "truncated qoi",
            b"qoif\0\0\0\0".to_vec(),
            Some(ImageFormat::Qoi),
            "image-decode-failed",
        ),
        (
            "truncated dds",
            b"DDS \0\0\0\0".to_vec(),
            Some(ImageFormat::Dds),
            "image-decode-failed",
        ),
        (
            "truncated tga",
            vec![0u8; 18],
            Some(ImageFormat::Tga),
            "image-decode-failed",
        ),
        (
            "truncated pnm",
            b"P6\n2 2\n255\n".to_vec(),
            Some(ImageFormat::Pnm),
            "image-decode-failed",
        ),
        (
            "truncated tiff",
            b"II*\0\x08\0\0\0".to_vec(),
            Some(ImageFormat::Tiff),
            "image-decode-failed",
        ),
        (
            "truncated bmp",
            b"BM".iter().copied().chain([0u8; 20]).collect(),
            Some(ImageFormat::Bmp),
            "image-decode-failed",
        ),
        (
            "truncated jpeg",
            jpeg_valid[..20].to_vec(),
            Some(ImageFormat::Jpeg),
            "image-jpeg-unreadable",
        ),
    ];

    for (name, payload, hint, expected_code) in cases {
        let error = match prepare_image(&payload, hint, &ImagePipelineOptions::default(), None) {
            Ok(_) => panic!("{name}: hostile payload unexpectedly decoded"),
            Err(error) => error,
        };
        let code = error.loss_code();
        assert_eq!(code, expected_code, "{name}: {error}");
    }

    // A corrupt payload in a drawing records a loss and keeps the page and
    // the other images intact.
    let drawing = drawing_with(vec![
        (png_raster(valid.clone()), (0.0, 0.0, 20.0, 10.0)),
        (png_raster(truncated_png), (30.0, 0.0, 20.0, 10.0)),
    ]);
    let lowered = eikogram_pdf::drawing_to_document(&drawing).unwrap();
    let loss = codes(&lowered.loss);
    assert!(loss.contains(&"image-decode-failed"), "{loss:?}");
    let bytes = to_bytes(&lowered.document);
    let reparsed = parse(&bytes).expect("page still parses");
    let images = main_images(&reparsed);
    assert_eq!(images.len(), 1, "the valid image survives");
    assert_eq!(images[0].decompressed(), vec![10, 20, 30, 40, 50, 60]);
    assert!(Document::from_drawing(&drawing).is_err());

    // Random bytes in the PNG slot keep the documented loud
    // `image-png-unsupported` loss code and produce no XObject.
    let drawing = drawing_with(vec![(png_raster(vec![1, 2, 3]), (0.0, 0.0, 10.0, 10.0))]);
    let lowered = eikogram_pdf::drawing_to_document(&drawing).unwrap();
    assert!(codes(&lowered.loss).contains(&"image-png-unsupported"));
    let reparsed = parse(&to_bytes(&lowered.document)).unwrap();
    assert!(main_images(&reparsed).is_empty());
}

#[test]
fn an_oversized_icc_chunk_is_ignored_without_unbounded_memory() {
    // 17 MiB of zeros compresses to a few KiB; the reader caps the profile
    // at MAX_ICC_BYTES (16 MiB) and drops it loudly.
    let big = vec![0u8; 17 * 1024 * 1024];
    let png = png_insert_chunks(png_rgb(1, 1, &[1, 2, 3]), &[png_icc_chunk("huge", &big)]);
    let prepared = prepare_image(&png, None, &ImagePipelineOptions::default(), None).unwrap();
    assert_eq!(prepared.color_space, ImageColorSpace::DeviceRgb);
    assert!(prepared.icc_profile.is_none());
    assert!(codes(&prepared.loss).contains(&"image-icc-dropped"));
}

#[test]
fn hostile_exif_points_are_ignored_without_panicking() {
    let surface = Surface::from_rgb8(2, 1, vec![1, 2, 3, 4, 5, 6]).unwrap();
    let jpeg = jpeg_payload(&surface, 80);
    // APP1 Exif whose IFD offset points past the end of the segment.
    let mut tiff = vec![b'I', b'I', 42, 0, 0xFF, 0xFF, 0xFF, 0x7F];
    tiff.extend_from_slice(&[0u8; 16]);
    let mut body = b"Exif\0\0".to_vec();
    body.extend_from_slice(&tiff);
    let mut segment = vec![0xFF, 0xE1];
    segment.extend_from_slice(&((body.len() + 2) as u16).to_be_bytes());
    segment.extend_from_slice(&body);
    let mut hostile = jpeg.clone();
    hostile.splice(2..2, segment);
    let prepared = prepare_image(
        &hostile,
        Some(ImageFormat::Jpeg),
        &ImagePipelineOptions::default(),
        None,
    )
    .unwrap();
    assert_eq!(prepared.orientation, 1);
    assert_eq!(prepared.data, hostile);
}

#[test]
fn upright_placement_identity_and_orientation_matches_formula() {
    let ((w, h), coeffs) = upright_placement(1, 10.0, 20.0);
    assert_eq!((w, h), (10.0, 20.0));
    assert_eq!(coeffs, [1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
    let ((w, h), _) = upright_placement(6, 10.0, 20.0);
    assert_eq!((w, h), (20.0, 10.0));
}
