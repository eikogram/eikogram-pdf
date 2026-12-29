# eikogram-pdf-conform — the PDF conformance lens (Rust)

The standalone conformance lens for PDF (claricle/claricle#172): it runs the
[`eikogram-pdf`](../pdf) conformance profiles over a PDF document and
renders the findings as a claricle/lens_core diagnostics-v1 `Report`, the
same model the Ruby `eikogram-pdf-conform` gem returns.

```rust
let report = eikogram_pdf_conform::validate(&pdf_bytes, Some("pdfa4"))?;
assert_eq!(report.profile.id, "pdf-a-4");
for diagnostic in report.diagnostics() {
    println!("{} {}: {}", diagnostic.severity, diagnostic.requirement_id, diagnostic.message);
}
```

## Profiles

| profile argument | report id | standard |
|---|---|---|
| `pdfa4` | `pdf-a-4` | PDF/A-4 (ISO 19005-4:2020) |
| `pdfua2` | `pdf-ua-2` | PDF/UA-2 (ISO 14289-2:2024) |
| `wtpdf` | `wtpdf-1-0` | WTPDF 1.0 (Well-Tagged PDF) |
| `structural` (default) | `structural` | well-formedness only |

A profile is accepted by its argument name (`pdfa4`) or its report id
(`pdf-a-4`). `validate(bytes, None)` runs the structural default lens: the
bytes must parse, and no conformance profile is claimed.

Each diagnostic carries the rule code as `kind` and its requirement id
`pdf.<code>` (for example `PDFA4-004` / `pdf.PDFA4-004`), the profile
family's standard as its citation, and the rule id in `context`.

The lens is a read-only view over the document: `validate` accepts PDF
bytes, `validate_document` a parsed `eikogram_pdf::Document`; neither
modifies the document. `eikogram-pdf`'s `conformance` module and its API
remain unchanged.

The crate builds against the published `eikogram-pdf` 0.1.1 release (the
conformance module is identical to the unreleased 0.1.2 in this workspace):
0.1.2 enables the eikogram `gradients` feature, which the published
eikogram-svg / eikogram-emf / eikogram-cgm / eikogram-postscript crates
consumed by the `claricle` hub cannot compile with yet.

## Development

```sh
cargo test -p eikogram-pdf-conform
cargo clippy -p eikogram-pdf-conform --all-targets -- -D warnings
```
