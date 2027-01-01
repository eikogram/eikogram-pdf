# Changelog

## Unreleased

- Prepress radial shading and shading patterns (`prepress::inks`):
  `radial_shading` / `radial_shading_value` (`/ShadingType 3`) beside
  `axial_shading`, `shading_function`, the `/PatternType 2` dictionary
  `shading_pattern` and `set_page_shading_pattern` (adds a page `/Pattern`
  resource); the gradient ink planner and Type 3 stitching function are
  shared with the axial form. `drawing_to_document` lowers eikogram
  `FillStyle::Gradient` fills (with the `gradients` feature) to DeviceRGB
  axial and radial shading patterns, including object-bounding-box and
  user-space units, focal circles, gradient transforms and stop fitting;
  non-pad spreads and stop alpha are reported as
  `gradient-spread-unsupported` / `gradient-opacity-unsupported`. Portions
  derived from DesignCraft's radial gradient lowering (MIT OR Apache-2.0,
  taken under MIT); see `NOTICE`.
- Prepress page-information (slug) text (`prepress::marks`): typed
  `PageInfo` options (title, page label, date or Unix timestamp, per-plate
  ink name, registration/black/CMYK ink, font size, ink-name room),
  `PageInfo::layout`, `draw_page_info`, `draw_marks_with_info`, `info_text`,
  `ink_name_room`, `page_info_date` and `text_width` following DesignCraft's
  title-gives-way / 7 pt-to-6 pt / ellipsis fitting rules; the text is drawn
  in standard Helvetica (`/WinAnsiEncoding`, no embedded font) with a page
  font resource and clipped to the band outside the trim and bleed.
  `MarkGeometry` now carries the `InfoLine` placement. Portions derived
  from DesignCraft's `marks.rs` rules (MIT OR Apache-2.0, taken under MIT);
  see `NOTICE`.
- Prepress AcroForm forms and safe actions (`prepress::forms`):
  `add_form_fields` / `add_form_field` add text, multiline text, check box
  and combo/list choice fields and push buttons as widget annotations with
  generated `/AP /N` appearance streams (standard Helvetica resources),
  page `/Annots`, and the catalog `/AcroForm` (`/Fields`, `/DR` with
  `/Helv`, `/DA`, `/NeedAppearances false`), appending to an existing
  AcroForm; typed `FormField` kinds, `FieldStyle`, field-flag constants,
  `FormAction::Uri` (safe `http`/`https`/`mailto` URIs only, checked by
  `is_safe_uri`) and `FormAction::GoTo`; no JavaScript action is written.
  Portions derived from DesignCraft's `forms.rs` and `forms/actions.rs`
  (MIT OR Apache-2.0, taken under MIT); see `NOTICE`.
- Prepress colour conversion (`prepress::color`): `ColorConversionOptions`
  and `CmykConverter` (sRGB → destination, working CMYK → destination,
  solid and image rendering intents, black point compensation, Preserve
  Numbers, destination and working profiles by built-in name or ICC
  bytes) over `eikopixel-cms`; `apply_default_cmyk` / `apply_default_rgb`
  for the `/DefaultCMYK` / `/DefaultRGB` resource scopes on Pages,
  Form XObjects, soft-mask forms, tiling patterns and Type 3 fonts;
  `convert_document_colors` / `convert_document_to_destination` rewriting
  content-stream colour operators (`rg`/`RG`, `k`/`K`, `cs`/`CS`,
  `sc`/`scn`/`SC`/`SCN` in DeviceRGB, DeviceCMYK, ICCBased, CalRGB,
  CalGray, Lab, Indexed and the device defaults), resource colour spaces,
  image XObjects (RGB, ICCBased, Lab, Indexed palettes, inline images) and
  shadings to the destination CMYK with the destination OutputIntent set.
  Portions derived from DesignCraft's `color_out.rs` and `default_cmyk.rs`
  (MIT OR Apache-2.0, taken under MIT); see `NOTICE`.
- Prepress PDF/X-1a:2003 preparation (`prepress::pdfx1a`):
  `prepare_pdfx1a(&mut Document, &Pdfx1aOptions) -> Result<Pdfx1aReport>`
  converting compliant colour to DeviceCMYK/Separation/DeviceN, preserving
  spot inks and overprint, flattening no-op ExtGState entries, opaque
  non-knockout transparency groups and opaque image soft masks, stripping
  `/Interpolate`, and returning typed `Pdfx1aBlocker` codes
  (`transparency-constant-alpha`, `transparency-blend-mode`,
  `transparency-soft-mask`, `transparency-group`, `colour-device-rgb`,
  `colour-icc-based`, `colour-calibrated`, `colour-alternate-space`,
  `colour-nchannel`, `font-unembedded`, ...) for what remains. `write_pdfx1a`
  now prepares the document first, so convertible RGB and opaque-group
  documents are accepted; `check_pdfx1a` gained DesignCraft's alternate
  space, NChannel, `/Trapped` and embedded-font findings. Portions derived
  from DesignCraft's `pdfx1a.rs` and `craft-prepress` rules (MIT OR
  Apache-2.0, taken under MIT); see `NOTICE`.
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