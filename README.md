# streamline-pbip

Clean-room, **MIT-licensed**, pure-Rust Power BI **PBIP / PBIR / TMDL** validator, linter, dependency graph, SVG wireframe engine, IDE integration, CI gate, and MCP server — built for macOS, Linux (CI & local AI rigs), and Windows.

> Built by [Streamline Analytics](https://www.streamlineanalytics.ai/) against Microsoft's public PBIR and TMDL specifications and official `developer.microsoft.com/json-schemas/fabric/` JSON schemas.

---

## Capabilities (Phases 1–5)

### Phase 1 — Core PBIR + TMDL Engine, Validator & Safe Editor
- **Official Microsoft `$schema` validator:** Auto-fetches & caches Microsoft Fabric PBIR schemas (including nested `$ref`s) strictly from `https://developer.microsoft.com/json-schemas/fabric/`, with `--offline` support.
- **Cross-layer PBIR → TMDL validation:** Checks visual projections, sorts, filters (including aliased `SourceRef.Source`), conditional formats, and `reportExtensions.json` against sibling TMDL tables/columns/measures/hierarchies.
- **Desktop-trap linter:** Catches PBIR traps (`Z_ORDER_OCCLUSION`, `OFF_CANVAS`, `UNQUOTED_LITERAL` (`SQInExpr.accept`/`visitCompare`), `SORT_DISPLAY_NAME`, `CF_MISSING_SELECTOR`, `STALE_BOOKMARK_*`, `BOOKMARK_MISSING_FILE`, `TEXTBOX_FORMAT_DRIFT`, `DUPLICATE_PROSE`, `PBIR_BYPATH_MISSING`, `PBIR_PAGE_NAME_INVALID`, `PBIR_PAGE_FOLDER_MISSING`, `PBIR_ORPHAN_PAGE_FOLDER`, `PBIR_RESOURCE_MISSING`, `PBIR_BASE_THEME_UNREGISTERED`, `PBIR_TABLEEX_INACTIVE_PROJECTION`, `PBIR_COLUMN_WIDTH_SELECTOR`, `PBIR_EXPANSION_STATE_INVALID`, `PBIR_UNKNOWN_VISUAL_TYPE`), TMDL Desktop-frown traps (`TMDL_DUPLICATE_MEASURE`, `TMDL_MEASURE_COLUMN_COLLISION`, `TMDL_M_TABLE_COLLISION`, `TMDL_DUPLICATE_PROPERTY`, `TMDL_FORMATSTRING_XOR_FSD`, `TMDL_FSD_NOT_LAST`, `TMDL_DATATYPE_TABLE_INDENT`, `TMDL_MEASURE_PROP_TABLE_INDENT`, `TMDL_CALC_EQUALS_NESTED`, `TMDL_DOC_COMMENT_INDENT`, `TMDL_DOC_COMMENT_ORPHANED`, `TMDL_TABLE_NO_PARTITION`, `TMDL_CALCTABLE_NO_SOURCECOLUMN`, `TMDL_REF_TABLE_MISSING_FILE`, `TMDL_TABLE_FILE_NOT_REFERENCED`, `TMDL_REL_COLUMN_UNQUOTED`, `TMDL_BRACE_UNBALANCED`, `TMDL_COMPAT_TOO_LOW`, `TMDL_CULTURE_NON_EN_US`, `TMDL_ENTITY_REMOVE_COLUMNS`, `TMDL_SELECT_COLUMNS_MISSING`, `TMDL_SORT_BY_MISSING`), and optional `.pbip-contract.toml` invariants + version parity.
- **Atomic, CRLF/BOM-preserving edits & catalog (45 `pbip_edit` ops):** Full page & visual CRUD (`create-page`, `rename-page`, `clone-page`, `copy-page-from` cross-report with fresh IDs & interaction remapping, `delete-page`, `set-page` visibility/size/landing/order, `set-page-bg`, `set-wallpaper`, `set-drillthrough`, `set-tooltip`, `create-visual` from 35 core templates, `clone-visual`, `move-visual`, `delete-visual`), visual field binding & rebinding (`bind-field` with automatic `tableEx` `active: true` parity, report-only `replace-field` / table swap, `set-sort` without `displayName`), `cardVisual` `set-card-reference` (writes both required `show` + `detailValue` entries on the same selector), `list-interactions` / `set-interaction`, `clear-overrides` (theme conform), `list-filters` / `add-filter` / `remove-filter` / `set-filter-pane`, `list-bookmarks` / `create-bookmark` / `update-bookmark` / `delete-bookmark`, `add-image` / `remove-image`, `audit-fonts` / `replace-font`, `set-theme-colors` / `set-theme-fonts` / `push-visual-to-theme`, thin-report `upsert-extension-measure` / `delete-extension-measure`, bulk `upgrade-schemas`, `rebind` (`byPath` ↔ `byConnection`), role-aware `recolour`, generic JSON Pointer `set-property` (with typed literal guard), canonical 51-visual-type & data-role catalog (`schema --types`, `schema --roles <type>`), move/resize/align visuals, edit titles/styles/textbox text, and atomic release version bumps.

### Phase 2 — Intelligence, SVG Wireframes, Lineage & Blueprints
- **Unified Dependency Graph:** `where-used` (blast radius), `audit-unused` (full fixpoint transitive dead-weight slimmer across measures, calculated columns, calculated tables/Field Parameters, and bridge tables), and TMDL/DAX-lexer-safe atomic `rename-field`.
- **Built-in TMDL BPA & Performance Scorecard:** `bpa` checks visual density, bi-directional relationships, `LocalDateTable_*` bloat, unhidden FKs, `isAvailableInMdx`, missing `formatString`, and `FILTER(ALL(...))` patterns.
- **Instant SVG Page Wireframes (`wireframe`):** Zero-Desktop vector SVG layout rendering (<60 ms) with red highlights on occluded/off-canvas visuals, plus overlaid green/red/amber before/after layout diffs.
- **Semantic Diff & Desktop-Save Harvester:** `diff` (10-line summary vs `HEAD`/`main`) and `harvest` (structural JSON key/scalar delta cutting through Desktop formatting noise).
- **End-to-End Lineage, Data Dictionary, Uniform Spacing, Bookmark Switches & Blueprints:** `lineage` (SQL/M → TMDL → Visuals + Mermaid), `export-docs`, structure-aware `space`, `bookmark-switch`, and portable `blueprint save/apply`.

### Phase 3 — Linux CI Gate, SARIF 2.1.0 & Auto-Updating Schemas
- `streamline-pbip validate <path> --format sarif` emits standard **SARIF 2.1.0** for GitHub Code Scanning & inline PR annotations.
- Reusable Linux workflow: `.github/workflows/pbip-check.yml`.
- Weekly schema watcher: `.github/workflows/schema-watcher.yml` tracks `microsoft/json-schemas`.
- Cross-platform release pipeline: macOS ARM64, Linux x64/ARM64, Windows x64.

### Phase 4 — VS Code / Cursor / Antigravity Extension (`editors/vscode/`)
- Live PBIR + TMDL squigglies on save (~15–40 ms via persistent `streamline-pbip mcp`).
- Hover `where_used` blast radius on `[Measure]` and visual bindings.
- One-click Quick Fixes for `Z_ORDER_OCCLUSION`.
- Strict-CSP **Interactive SVG Page Wireframe Webview** (click to jump to `visual.json`, or drag & snap-to-grid to reposition visuals natively on macOS/Linux).

### Phase 5 — Enterprise Governance & QA
- **`warehouse-drift`:** Compares a TMDL semantic model against a live SQL warehouse schema JSON snapshot (e.g., from Streamline Studio) to catch dropped columns, type mismatches, and new unmapped columns before refresh fails.
- **`direct-lake`:** Import → Direct Lake migration readiness analyzer flagging calculated columns, calculated tables, Auto Date/Time, M transforms, and bi-directional relationships with remediation steps.
- **`fleet-audit`:** Scans an entire workspace of 20+ PBIP reports in <1 second to report BPA scores, Direct Lake readiness, and **cross-report DAX metric-drift conflicts**.
- **`reconcile`:** Evaluates SQL-to-rendered-visual numeric assertions within configurable tolerance.

---

## Install & Update

### Homebrew (macOS & Linux)
```bash
brew install streamline-analytics/tap/streamline-pbip
brew upgrade streamline-pbip
```

### VS Code & Cursor Extension
Install **Streamline PBIP** (`streamline-analytics.streamline-pbip`) from the VS Code Marketplace or Open VSX (Cursor / Antigravity) — the native Rust binary is bundled inside the extension for zero-setup diagnostics, hover where-used, interactive SVG wireframes, and one-click MCP config copy.

### Prebuilt Binary & Self-Update
Download from [GitHub Releases](https://github.com/Streamline-Analytics/streamline-pbip/releases/latest) (macOS ARM64/x64, Linux x64/ARM64, Windows x64 signed), then stay up to date with SHA-256 verified self-updates:

```bash
streamline-pbip update --check   # check latest GitHub release
streamline-pbip update           # download, SHA-256 verify, and replace binary
```

Interactive CLI runs check GitHub Releases at most once every 24h (cached in `~/.cache/streamline-pbip/update-check.json`, skipped automatically for `--json`, `--format sarif`, `--offline`, `CI=true`, or `STREAMLINE_PBIP_NO_UPDATE_CHECK=1`).

## Quick Start

```bash
# Or build from source
cargo build --release

# Validate PBIP + TMDL (text, JSON, or SARIF 2.1.0)
./target/release/streamline-pbip validate path/to/Report.pbip
./target/release/streamline-pbip validate path/to/Report.pbip --format sarif > results.sarif

# Intelligence & layout
./target/release/streamline-pbip inspect path/to/Report.pbip
./target/release/streamline-pbip where-used path/to/Report.pbip "[Net Revenue]"
./target/release/streamline-pbip audit-unused path/to/Report.pbip
./target/release/streamline-pbip bpa path/to/Report.pbip
./target/release/streamline-pbip wireframe path/to/Report.pbip --page "Executive Summary" --output summary.svg
./target/release/streamline-pbip lineage path/to/Report.pbip
./target/release/streamline-pbip export-docs path/to/Report.pbip --output DATA_DICTIONARY.md

# Enterprise governance & QA
./target/release/streamline-pbip fleet-audit path/to/PowerBI_Workspace/
./target/release/streamline-pbip direct-lake path/to/Report.pbip
./target/release/streamline-pbip warehouse-drift path/to/Report.pbip --schema-json warehouse.json
./target/release/streamline-pbip reconcile qa_assertions.json
```

---

## MCP Server (`streamline-pbip mcp`)

Exposes **8 compact, typed MCP tools** (`pbip_validate`, `pbip_inspect`, `pbip_edit`, `pbip_layout`, `pbip_release`, `pbip_analyze`, `pbip_enterprise`, `pbip_schema`) with optional `--workspace-root <DIR>` boundary confinement:

```json
{
  "mcpServers": {
    "streamline-pbip": {
      "command": "streamline-pbip",
      "args": ["mcp", "--workspace-root", "/path/to/workspace"]
    }
  }
}
```

---

## License

MIT — Copyright (c) 2026 Streamline Analytics.
