# streamline-pbip

Clean-room, **MIT-licensed**, pure-Rust Power BI **PBIP / PBIR / TMDL** validator, linter, safe editor, and MCP server — built for macOS, Linux (CI & local AI rigs), and Windows.

> Built by [Streamline Analytics](https://www.streamlineanalytics.ai/) against Microsoft's public PBIR and TMDL specifications and official `developer.microsoft.com/json-schemas/fabric/` schemas.

---

## Why `streamline-pbip`?

- **Commercial-safe & MIT:** Zero proprietary or non-commercial licensing restrictions.
- **Native cross-platform binary:** Runs identically on macOS ARM64, Linux x64/ARM64 (GitHub Actions CI & local LLM hosts), and Windows x64/ARM64.
- **Single-pass PBIR + TMDL validation (~20–40 ms):**
  - Official Microsoft `$schema` validation (auto-fetched & cached strictly from `https://developer.microsoft.com/json-schemas/fabric/` with `--offline` mode)
  - Cross-layer PBIR → TMDL field/measure resolution (`FIELD_NOT_FOUND`, `FIELD_TABLE_NOT_FOUND`)
  - TMDL structural lints (`TMDL_DUPLICATE_MEASURE`, `TMDL_ORPHAN_LINE`, `TMDL_UNCLOSED_FENCE`, `TMDL_ENTITY_REMOVE_COLUMNS`)
  - **Power BI Desktop trap detector:** `Z_ORDER_OCCLUSION`, `OFF_CANVAS`, `UNQUOTED_LITERAL` (`SQInExpr.accept` / `visitCompare`), `SORT_DISPLAY_NAME`, `CF_MISSING_SELECTOR`, `STALE_BOOKMARK_*`, `TEXTBOX_FORMAT_DRIFT`, `DUPLICATE_PROSE`, `LINE_ENDING_DRIFT`
  - Optional `.pbip-contract.toml` measure invariants & version parity checks
- **Atomic, CRLF/BOM-preserving edits:** Move/resize/align visuals, edit titles/borders/backgrounds, set textbox body text, set solid page canvas colour, scaffold from 15 core visual templates, role-aware hex recolouring, and atomic release version bumps (with an optional clean default Report Information page blueprint).
- **Compact MCP server (`streamline-pbip mcp`):** 6 typed, low-token tools designed for both cloud and local LLMs.

---

## Quick Start

```bash
# Build from source (requires Rust 1.85+)
cargo build --release

# Validate a PBIP report + sibling TMDL semantic model
./target/release/streamline-pbip validate path/to/MyReport.pbip

# Machine-readable JSON output for CI or scripts
./target/release/streamline-pbip validate path/to/MyReport.Report --json

# Inspect report overview or a single page's visuals
./target/release/streamline-pbip inspect path/to/MyReport.Report
./target/release/streamline-pbip inspect path/to/MyReport.Report --page "Executive Summary"

# Bump release version (updates TMDL Version measure + Report Information Release Notes)
./target/release/streamline-pbip release path/to/MyReport.Report \
  --version 1.2.0 --note "Added YoY variance cards" --init-info-page

# Query Microsoft's official PBIR schema definitions
./target/release/streamline-pbip schema title
```

---

## MCP Server Configuration

Register `streamline-pbip mcp` in any MCP-compatible client (Cursor, VS Code, Windsurf, or local agent harnesses):

```json
{
  "mcpServers": {
    "streamline-pbip": {
      "command": "streamline-pbip",
      "args": ["mcp"]
    }
  }
}
```

### Exposed MCP Tools

| Tool | Purpose |
|---|---|
| `pbip_validate` | Full PBIR `$schema` + TMDL + cross-layer fields + Desktop-trap + contract validation |
| `pbip_inspect` | Compact report overview or per-page visual/coordinate/field breakdown |
| `pbip_edit` | Atomic title, style, textbox text, solid page background, page/visual creation, hex recolour |
| `pbip_layout` | Move, resize, reorder z-index, and align/distribute visuals |
| `pbip_release` | Atomic version bump across TMDL + Release Notes (with optional clean Info Page scaffold) |
| `pbip_schema` | Inspect properties & definitions from cached official Microsoft PBIR JSON schemas |

---

## Optional `.pbip-contract.toml`

Drop a `.pbip-contract.toml` in your PBIP repo to enforce domain invariants in CI:

```toml
version_parity = true
require_info_page = true

[[measures]]
name = "Net Revenue"
must_contain = ["fact_sales"]
must_not_contain = ["legacy_temp_flag"]
reason = "Prevent accidental filter regression"
```

---

## License

MIT — Copyright (c) 2026 Streamline Analytics.
