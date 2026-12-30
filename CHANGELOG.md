# Changelog

All notable changes to `eikogram-pdf` are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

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
