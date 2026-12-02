# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.4.0] - 2026-12-02

### Added

- Per-folder recursion in the GUI input list: every folder has its own
  «Подпапки» toggle, and the Advanced «Обходить вложенные папки» checkbox now
  sets the default for newly added folders. The CLI `--recursive` behavior is
  unchanged.

### Changed

- The GUI header no longer repeats «локально»: the tagline reads
  «РАСПОЗНАВАНИЕ ДОКУМЕНТОВ · БЕЗ ОБЛАКА» and the version label is just
  `v<version>`; the LOCAL badge stays.

### Fixed

- Adding a folder (folder picker or drag and drop) no longer force-enables
  «Обходить вложенные папки»; the saved checkbox value is left untouched. The
  GUI still walks subfolders when the user enables the option.
- Release publishing now creates the GitHub release as a draft, uploads every
  asset, and only then publishes it; the release-notes gate requires the
  version heading as the first line and checks the archive names and CHANGELOG
  link.
- The release job verifies that dist contains exactly the three archives for
  the tag version (Windows, Linux, macOS) before checksums and publishing, so a
  missing or foreign archive fails the run instead of being published.

## [0.3.0] - 2026-12-02

### Added

- Automatic page orientation before OCR. `--rotate auto` (the default) detects
  sideways scans and rotates them 90° counterclockwise; `--rotate
  none|left|right|180` overrides detection. Auto detects only sideways pages:
  upside-down pages need the manual `180` value. PDF pages and
  PNG/JPEG/TIFF/WebP/BMP images use the same path, the GUI has a persisted
  orientation control, and the applied rotation is logged per page.
- Quality detail pass for tables and invoice requisites. The first pass is
  checked for INN/KPP checksums, Russian money/quantity/date formats and table
  arithmetic; a `<stem>_quality.json` report (`ocr-quality/v1`) records fields,
  candidates, checks and warnings, and `_meta.json` gets a short status. With
  `--detail-pass always` renders table and header regions at two extra scales,
  fused by exact voting/medoid plus a bounded arithmetic solver, and replaced
  only at high/medium confidence; low confidence keeps the original and adds a
  warning. `auto` (the default) runs that pass only when the first-pass checks
  find a problem, a critical requisite is missing, or a table is unparseable or
  incomplete; otherwise it skips with a reason. Every part is switchable:
  `--detail-pass`, `--detail-scales`, `--detail-max-requests`,
  `--detail-apply`, `--quality-checks`, `--quality-report` and
  `--detail-on-cpu`. The GUI has a persisted «КАЧЕСТВО» section. Detail requests
  are skipped on CPU unless explicitly allowed.
- Completeness P0: a post-processing layer over the first-pass page JPEG, layout
  blocks and model response (`finish_reason`). It reports page ink coverage and
  uncovered regions, writes red/green `<stem>_quality_cover_p<N>.png` overlays,
  flags empty large text blocks, truncated/blank/repetitive model answers,
  incomplete tables and missing requisites. No extra OCR requests. Enabled by
  default; `--completeness off`, `--coverage-image off` and the GUI «Проверять
  полноту» / «Карта покрытия» controls can disable it. `--fail-on-quality
  off|warn|fail` optionally maps the quality status to exit code 3.
- Coverage-driven second pass. Pages with failed or low ink coverage, missing
  table rows, a missing totals row in a self-contained financial table, or
  recoverable invoice/UPD header fields are rendered again at 2× the base DPI
  (cap 600) and recognized once; only a measurably better page (coverage,
  financial rows/totals, recovered fields, text completeness) replaces the
  first pass. `--coverage-pass auto|always|off` selects the trigger (`auto` is
  the default), with one retry per page and three pages per document. The GUI
  has a persisted «Повторять проблемные страницы» checkbox, and `quality.json`
  records `coverage_pass` metrics.
- Targeted table crop. A table that still warns after the full-page retry is
  rendered at 3× the base DPI (cap 600) and cropped into overlapping horizontal
  bands plus a bottom crop extended below the table bbox for totals. Recovered
  rows are merged only at matching width, and a totals row is added only when
  the printed value matches the column sum. The original table is kept when
  nothing improves; `quality.json` records `targeted_tables`.
- 400 workspace tests (402 on Unix).

### Fixed

- Field extraction keeps seller and buyer apart by party labels and block
  proximity: INN/KPP pairs are no longer assigned by global order, an unprinted
  party stays null, and INNs (10 or 12 digits) must have a valid length and
  checksum. Document number and date are taken from the title for invoices,
  UPDs, consignment notes and acts (with an order-number fallback for acts),
  while certificate, OGRN and passport context is excluded.
- PDF pages are rasterized with their pixel size rounded up (a 595×842 pt page
  at 192 DPI now renders as 1587×2246 instead of 1586×2245; the old rounded-down
  maximum height forced the rendered width down by one pixel), matching standard
  PDF rasterizers and avoiding a one-pixel scale shift before OCR.

## [0.2.0] - 2026-12-01

### Added

- GUI: paste an image from the system clipboard with `Ctrl+V` or the
  **PASTE** button. The image is saved as a temporary PNG and added to the
  document list.
- 246 workspace tests (248 on Unix).

### Notes

- The release workflow now uses the static `.github/release-body.md` as the
  release notes and appends a SHA256 section automatically. Each archive is
  published with a `.sha256` sidecar and a combined `SHA256SUMS` file, and
  GitHub build provenance attestations are published for every archive (see
  `docs/verification.md`). Authenticode and Developer ID signing remain
  opt-in; archives built without the signing secrets are still unsigned.

## [0.1.0] - 2026-11-22

First public release.

### Added

- CLI (`ocr-tool`) and desktop GUI (`ocr-tool-gui`) for local OCR of PDF and
  PNG/JPEG/TIFF/WebP/BMP images, with Russian document support.
- PDF rendering through PDFium and OCR through Chandra OCR 2 served by a local
  `llama-server` (llama.cpp); recognition works offline after setup.
- Markdown, standalone UTF-8 HTML and layout JSON output, plus optional
  per-block assets (PNG crops, typed HTML/CSV/TEX/TXT files).
- Quality (4096 image tokens) and Fast (2048) profiles, and recognition of two
  PDF pages in parallel.
- Pinned runtime and model downloads with resumable `.part` files and SHA-256
  verification; `doctor`, `runtime` and `models` CLI commands for setup and
  verification.
- GUI setup panel, advanced paths, saved preferences and model preload (on by
  default) to keep the model in memory between jobs.
- Russian pixel-art interface with a frameless custom header (drag,
  double-click maximize/restore, edge resize, `—` / `□` / `×` controls) and a
  1000×720 minimum window size.
- Pixel-art application icons (cream `#F2EFE7` / ink `#111111`) for Windows
  executables, the GUI window and documentation.
- 216 workspace tests.

### Notes

- The `v0.1.0` release archives are not code-signed; Linux/macOS builds are
  covered by CI. Model weights are not bundled and remain under OpenRAIL-M.
- A code-signing pipeline (Windows Authenticode, macOS Developer ID and
  notarization) is available in `.github/workflows/release.yml` and
  `docs/signing.md`. It is enabled by repository secrets; the `v0.1.0` assets
  were built without it and are unsigned.

[Unreleased]: https://github.com/onive/ocr-tool/compare/v0.4.0...HEAD
[0.4.0]: https://github.com/onive/ocr-tool/releases/tag/v0.4.0
[0.3.0]: https://github.com/onive/ocr-tool/releases/tag/v0.3.0
[0.2.0]: https://github.com/onive/ocr-tool/releases/tag/v0.2.0
[0.1.0]: https://github.com/onive/ocr-tool/releases/tag/v0.1.0
