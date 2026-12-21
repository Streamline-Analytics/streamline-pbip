# Streamline PBIP

**Pure-Rust Power BI PBIP / PBIR / TMDL IDE, Interactive Wireframe Editor, Linter & AI MCP Server for VS Code and Cursor.**

Zero Python, zero Node runtime dependencies — the native `streamline-pbip` Rust binary is bundled right inside the extension for instant millisecond validation and editing on macOS, Linux, and Windows.

## Features

- **Real-Time PBIR & TMDL Diagnostics on Save**: Catches 30+ Power BI Desktop crash ("frown") bugs before you ever open Desktop — official Microsoft Fabric `$schema` validation, cross-layer PBIR → TMDL field resolution, TMDL indentation/syntax/formatString rules, `tableEx` active-projection checks, z-order occlusion, and off-canvas clipping.
- **Hover Where-Used & Blast Radius**: Hover over any `[Measure]` or `"Property"` in `.tmdl` or `visual.json` to see every visual, filter, and DAX expression that references it.
- **One-Click Quick Fixes**: Lift occluded action/toggle buttons cleanly in `visual.json` directly from the Problems panel.
- **Interactive SVG Page Wireframe Editor**: Preview and drag/reposition Power BI report pages inside VS Code or Cursor with live overlap & occlusion highlighting.
- **TMDL Best Practice Analyzer (BPA) & Unused Audit**: Run the built-in performance scorecard, transitive unused tables/measures/columns audit, and Direct Lake readiness analyzer.
- **End-to-End Lineage**: Generate Mermaid lineage diagrams tracing SQL/M sources → TMDL tables & measures → report visuals.
- **Built-in AI MCP Server (`streamline-pbip mcp`)**: Use **Streamline PBIP: Copy MCP Server Config for Cursor / Claude Code** from the Command Palette to expose all 6 compact MCP tools (45 atomic report/page/visual/filter/theme/bookmark/schema edit ops) to Cursor, Claude Code, or Antigravity.

## Commands

Open the Command Palette (`Cmd+Shift+P` / `Ctrl+Shift+P`) and search **Streamline PBIP**:

| Command | Description |
| --- | --- |
| `Streamline PBIP: Validate Report + TMDL` | Validate active PBIP report + sibling `.SemanticModel` into the Problems panel |
| `Streamline PBIP: Open Interactive Page Wireframe` | Open interactive dark-mode SVG wireframe editor for any report page |
| `Streamline PBIP: Show End-to-End Lineage` | Render SQL/M → TMDL → DAX → Visuals Mermaid lineage graph |
| `Streamline PBIP: Run TMDL BPA & Performance Scorecard` | Run static TMDL Best Practice Analyzer rules |
| `Streamline PBIP: Audit Unused Tables, Measures & Columns` | Find unused model objects transitively across visuals, filters, and DAX |
| `Streamline PBIP: Analyze Direct Lake Readiness` | Check Import → Direct Lake migration blockers |
| `Streamline PBIP: Copy MCP Server Config for Cursor / Claude Code` | Copy ready-to-paste `mcpServers` JSON pointing to the bundled binary |
| `Streamline PBIP: Check for Updates` | Check GitHub Releases for newer CLI/extension versions |

## CLI & Homebrew

Prefer using the CLI directly alongside the extension?

```bash
# macOS / Linux (Homebrew)
brew install streamline-analytics/tap/streamline-pbip

# Self-update standalone installs (SHA-256 verified)
streamline-pbip update
```

## Security

- Requires a **trusted workspace** before executing the local binary.
- `streamlinePbip.binaryPath` is `application`-scoped and cannot be overridden by untrusted repository `.vscode/settings.json`.
- Official Microsoft `$schema` fetches are strictly host-allowlisted (`developer.microsoft.com`) with an offline cache toggle (`streamlinePbip.offlineSchemas`).

## Links

- GitHub Repository: https://github.com/Streamline-Analytics/streamline-pbip
- Issues & Feature Requests: https://github.com/Streamline-Analytics/streamline-pbip/issues
- Built by [Streamline Analytics](https://www.streamlineanalytics.ai/)
