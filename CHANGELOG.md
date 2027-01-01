# Changelog

## Unreleased

- Images: PDF image XObject pipeline (`images` module,
  `drawing_to_document_with_options`, `embed_image`). JPEG pass-through as
  `/DCTDecode` (including EXIF orientation via the upright placement
  transform and CMYK JPEG `/Decode` handling); PNG, GIF, WebP, Netpbm, TGA,
  QOI, DDS, TIFF and BMP decoded through the `eikopixel` codecs and written
  as `/FlateDecode` DeviceRGB/DeviceGray/DeviceCMYK/Indexed (8- and 16-bit)
  or re-encoded JPEG; alpha as `/SMask`; ICC tagging with `eikopixel-cms`
  (own profiles, sRGB tagging, `srgb_output_intent`); EXIF/TIFF orientation
  for decoded images; per-class compression/downsampling options
  (`ImagePipelineOptions`, `ImageCompression`, `ImageCodec`, `Downsample`)
  using `eikopixel::resample`; and the deterministic content-hash cache
  (`ImageContentKey`, `ImagePipelineCache`). Portions derived from
  DesignCraft (MIT OR Apache-2.0, taken under MIT); see `NOTICE`.
- Prepress: embedded-file attachments API (`prepress::add_attachments`,
  `EmbeddedFileDescriptor`, `AfRelationship`) writing `/EmbeddedFile`
  streams, `/Filespec` (`/F`, `/UF`, `/AFRelationship`, `/EF`, `/Desc`,
  `/Params` dates/size), the `/Names/EmbeddedFiles` name tree and the
  catalogue `/AF` array; preserves existing attachments and replaces a
  duplicate filename. PDF/A-4f (`write_conforming`/`write_pdfa4` with
  `PdfA4Level::FileAttachments`) now requires and emits real caller-added
  attachments instead of the previous placeholder file.


All notable changes to `eikogram-pdf` are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

### Added

- **`images` module**: raster image XObject pipeline with JPEG
  pass-through, `eikopixel` codec decoding (PNG, GIF, WebP, Netpbm, TGA,
  QOI, DDS, TIFF, BMP), Flate/DCT encoding, DeviceRGB/Gray/CMYK/Indexed and
  ICCBased colour spaces, `/SMask` alpha, EXIF orientation, per-class
  compression/downsampling options and a deterministic content-hash cache.
  `drawing_to_document_with_options` configures it for the drawing lowering
  (the default `drawing_to_document` keeps JPEG pass-through and embeds
  decoded formats losslessly). Portions derived from DesignCraft (MIT OR
  Apache-2.0, taken under MIT); see `NOTICE`.
- **`prepress` module**: page boxes and the PDF/X box-nesting rules
  (`boxes`), trim/bleed marks, registration targets and colour bars
  (`marks`), Separation/DeviceN ink colour spaces, the spot/process
  gradient ink planner and axial shadings (`inks`), overprint/alpha/blend
  ExtGStates and transparency group dictionaries (`graphics`),
  optional-content groups (`ocg`), and the PDF/X-4, PDF/X-1a:2003 and
  PDF/A-2b writers with their checks (`pdfx`). `writer::write_pdfa2b` is
  the PDF/A-2b entry point. Portions derived from DesignCraft (MIT OR
  Apache-2.0, taken under MIT); see `NOTICE`.

## [0.1.2] - 2026-12-30

### Added

- **`conform` module**: the PDF conformance lens (formerly the standalone
  `eikogram-pdf-conform` crate), folded into `eikogram-pdf`. It runs the
  `conformance` profiles (PDF/A-4, PDF/UA-2, WTPDF 1.0, structural default)
  and renders diagnostics-v1 reports from the `eikogram::diagnostics` model.
  The producer is `eikogram-pdf` at the crate version.
- **`gradients` feature**: opt-in access to the gradient/alpha paint
  vocabulary of the `eikogram` super-model (gradient fills and paint
  opacity, with their lowering losses). Off by default until the
  coordinated format-crate wave.

### Changed

- The `eikogram` dependency is `0.1.3` with the `diagnostics` feature.
- The `lens-core` dependency is removed; the diagnostics-v1 report model is
  `eikogram::diagnostics`.

### Fixed

- The native PDF writer's classic cross-reference subsection count and last
  `startxref` resolution (Claricle conversion fixes).