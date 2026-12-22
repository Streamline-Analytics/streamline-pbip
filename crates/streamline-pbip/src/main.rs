#![recursion_limit = "512"]

mod mcp;
mod update;

use anyhow::Result;
use clap::{Parser, Subcommand};
use pbip_core::diff_harvest;
use pbip_core::edit;
use pbip_core::enterprise;
use pbip_core::fs_safe::{FileMeta, MAX_TEXT_FILE_BYTES, read_user_file_safe, write_user_output_atomic};
use pbip_core::graph;
use pbip_core::inspect;
use pbip_core::lineage_docs;
use pbip_core::lint::{Severity, ValidateOptions, validate_report_with_registry};
use pbip_core::pbir::{PbirReport, VisualPosition};
use pbip_core::sarif;
use pbip_core::schema::SchemaRegistry;
use pbip_core::templates::DEFAULT_VISUAL_SCHEMA;
use pbip_core::tmdl::TmdlModel;
use pbip_core::wireframe;
use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

fn write_stdout_line(s: &str) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{s}");
}

#[derive(Parser)]
#[command(
    name = "streamline-pbip",
    version,
    about = "Pure-Rust Power BI PBIP/PBIR/TMDL validator, linter, editor, and MCP server"
)]
struct Cli {
    /// Emit machine-readable JSON output
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Validate a PBIP/PBIR report and sibling TMDL semantic model
    Validate {
        /// Path to .pbip file, *.Report folder, or parent directory
        path: PathBuf,
        /// Skip official Microsoft $schema JSON Schema validation
        #[arg(long)]
        no_schema: bool,
        /// Skip cross-layer PBIR -> TMDL field validation
        #[arg(long)]
        no_fields: bool,
        /// Skip layout / z-order / off-canvas checks
        #[arg(long)]
        no_layout: bool,
        /// Offline mode (use cached schemas only; never make network requests)
        #[arg(long)]
        offline: bool,
        /// Output format: text | json | sarif
        #[arg(long, default_value = "text")]
        format: String,
    },
    /// Inspect report overview or detailed page visuals
    Inspect {
        path: PathBuf,
        /// Optional page ID or display name
        #[arg(long)]
        page: Option<String>,
    },
    /// Move, resize, reorder z-index, or align visuals
    Layout {
        #[command(subcommand)]
        action: LayoutCmd,
    },
    /// Safe atomic PBIR mutations (title, style, textbox, page bg, create visual, recolour)
    Edit {
        #[command(subcommand)]
        action: EditCmd,
    },
    /// Atomic release version bumper (TMDL Version measure + Report Information Release Notes)
    Release {
        path: PathBuf,
        #[arg(long)]
        version: String,
        #[arg(long)]
        note: String,
        /// Scaffold the clean default Report Information page if none exists
        #[arg(long)]
        init_info_page: bool,
    },
    /// Describe valid properties from Microsoft's official PBIR JSON schema, or list visual types & data roles
    Schema {
        /// Optional property or definition substring filter (e.g. 'title', 'border')
        query: Option<String>,
        /// Custom Microsoft $schema URL (defaults to visualContainer 2.11.0)
        #[arg(long, default_value = DEFAULT_VISUAL_SCHEMA)]
        url: String,
        #[arg(long)]
        offline: bool,
        /// List all canonical Power BI core visual types and their PBIR data roles
        #[arg(long)]
        types: bool,
        /// Show canonical PBIR data roles for a specific visualType (e.g. lineClusteredColumnComboChart)
        #[arg(long)]
        roles: Option<String>,
    },
    /// Query blast radius (where a table/column/measure is used across PBIR + TMDL)
    WhereUsed {
        path: PathBuf,
        query: String,
    },
    /// Transitive model slimmer: find unused tables, measures, and columns
    AuditUnused {
        path: PathBuf,
    },
    /// Atomic cross-layer rename of a column or measure across TMDL + PBIR
    RenameField {
        path: PathBuf,
        #[arg(long)]
        table: String,
        #[arg(long)]
        old_name: String,
        #[arg(long)]
        new_name: String,
        /// Treat target as a column instead of a measure
        #[arg(long)]
        column: bool,
        /// Apply edits (default is dry-run preview)
        #[arg(long)]
        apply: bool,
    },
    /// Built-in TMDL Best Practice Analyzer + static performance scorecard
    Bpa {
        path: PathBuf,
    },
    /// Render an instant SVG page wireframe (highlights overlaps & occlusions in red)
    Wireframe {
        path: PathBuf,
        #[arg(long)]
        page: String,
        #[arg(long)]
        output: Option<PathBuf>,
        #[arg(long)]
        light: bool,
    },
    /// Semantic PBIP/PBIR/TMDL diff against a git ref (default HEAD)
    Diff {
        path: PathBuf,
        #[arg(long, default_value = "HEAD")]
        base_ref: String,
    },
    /// Structural JSON delta of Power BI Desktop saves against git HEAD
    Harvest {
        path: PathBuf,
        #[arg(long, default_value = "HEAD")]
        base_ref: String,
    },
    /// End-to-end lineage (SQL/M -> TMDL -> DAX -> Visuals) + Mermaid diagram
    Lineage {
        path: PathBuf,
    },
    /// Export a Markdown Data Dictionary + Mermaid ERD from a PBIP folder
    ExportDocs {
        path: PathBuf,
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Structure-aware uniform spacing reflow on a report page
    Space {
        path: PathBuf,
        #[arg(long)]
        page: String,
        #[arg(long, default_value_t = 12.0)]
        gap: f64,
        /// Proportionally scale visual widths and heights to fill the available page canvas
        #[arg(long)]
        fit: bool,
        #[arg(long)]
        apply: bool,
    },
    /// Wire a 2-state bookmark view-switch swapping two visuals on a page
    BookmarkSwitch {
        path: PathBuf,
        #[arg(long)]
        page: String,
        #[arg(long)]
        visual_a: String,
        #[arg(long)]
        visual_b: String,
        #[arg(long, default_value = "View A")]
        label_a: String,
        #[arg(long, default_value = "View B")]
        label_b: String,
    },
    /// Save or apply portable page/component JSON blueprints
    Blueprint {
        #[command(subcommand)]
        action: BlueprintCmd,
    },
    /// Analyze Import -> Direct Lake migration readiness for a semantic model
    DirectLake {
        path: PathBuf,
    },
    /// Multi-report workspace fleet governance & cross-report metric drift audit
    FleetAudit {
        workspace_dir: PathBuf,
    },
    /// Check TMDL semantic model against a live warehouse schema JSON snapshot
    WarehouseDrift {
        path: PathBuf,
        /// Path to JSON array of {table, schema?, columns: [{name, data_type}]}
        #[arg(long)]
        schema_json: PathBuf,
    },
    /// Evaluate SQL-to-visual reconciliation assertions from a JSON spec file
    Reconcile {
        spec_json: PathBuf,
    },
    /// Keep PBIR action/toggle buttons above overlapping visible visuals in z-order
    FixZorder {
        path: PathBuf,
        #[arg(long)]
        check_only: bool,
    },
    /// Run the compact stdio JSON-RPC 2.0 MCP server
    Mcp {
        /// Optional workspace directory boundary (repeatable; rejects paths outside all listed roots)
        #[arg(long = "workspace-root")]
        workspace_roots: Vec<PathBuf>,
    },
    /// Check for or install the latest streamline-pbip release (SHA-256 verified)
    Update {
        /// Check for updates without modifying the installed binary
        #[arg(long)]
        check: bool,
        /// Force reinstall even if already on the latest version or Homebrew-managed
        #[arg(long)]
        force: bool,
    },
}

#[derive(Subcommand)]
enum BlueprintCmd {
    Save {
        path: PathBuf,
        #[arg(long)]
        page: String,
        #[arg(long)]
        name: String,
        #[arg(long)]
        output: PathBuf,
        #[arg(long = "visual")]
        visuals: Vec<String>,
    },
    Apply {
        path: PathBuf,
        #[arg(long)]
        page: String,
        #[arg(long)]
        blueprint: PathBuf,
    },
}

#[derive(Subcommand)]
enum LayoutCmd {
    Move {
        path: PathBuf,
        visual: String,
        #[arg(long)]
        page: Option<String>,
        #[arg(long)]
        x: Option<f64>,
        #[arg(long)]
        y: Option<f64>,
        #[arg(long)]
        width: Option<f64>,
        #[arg(long)]
        height: Option<f64>,
        #[arg(long)]
        z: Option<f64>,
    },
    Align {
        path: PathBuf,
        #[arg(long)]
        page: String,
        /// left|right|top|bottom|distribute_h|distribute_v
        #[arg(long)]
        mode: String,
        #[arg(required = true)]
        visuals: Vec<String>,
    },
}

#[derive(Subcommand)]
enum EditCmd {
    SetTitle {
        path: PathBuf,
        visual: String,
        title: String,
        #[arg(long)]
        page: Option<String>,
        #[arg(long)]
        hide: bool,
    },
    SetStyle {
        path: PathBuf,
        visual: String,
        #[arg(long)]
        page: Option<String>,
        #[arg(long)]
        bg: Option<String>,
        #[arg(long)]
        border: Option<String>,
        #[arg(long)]
        radius: Option<f64>,
    },
    SetTextbox {
        path: PathBuf,
        visual: String,
        body: String,
        #[arg(long)]
        page: Option<String>,
        #[arg(long)]
        bold_colon_prefix: bool,
    },
    SetPageBg {
        path: PathBuf,
        page: String,
        hex: String,
        #[arg(long, default_value_t = 0.0)]
        transparency: f64,
    },
    CreatePage {
        path: PathBuf,
        name: String,
        #[arg(long, default_value_t = 1280.0)]
        width: f64,
        #[arg(long, default_value_t = 720.0)]
        height: f64,
        #[arg(long)]
        bg: Option<String>,
    },
    RenamePage {
        path: PathBuf,
        page: String,
        new_name: String,
    },
    CreateVisual {
        path: PathBuf,
        page: String,
        visual_type: String,
        #[arg(long, default_value_t = 24.0)]
        x: f64,
        #[arg(long, default_value_t = 96.0)]
        y: f64,
        #[arg(long, default_value_t = 1000.0)]
        z: f64,
        #[arg(long, default_value_t = 400.0)]
        width: f64,
        #[arg(long, default_value_t = 240.0)]
        height: f64,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        entity: Option<String>,
        #[arg(long)]
        property: Option<String>,
        #[arg(long)]
        column: bool,
        #[arg(long)]
        body: Option<String>,
    },
    Recolour {
        path: PathBuf,
        /// Pairs formatted as #OLDHEX=#NEWHEX
        #[arg(long = "map", required = true)]
        pairs: Vec<String>,
        #[arg(long)]
        role: Option<String>,
    },
    /// Deep-clone a page and all its visuals with fresh PBIR IDs
    ClonePage {
        path: PathBuf,
        page: String,
        new_name: String,
    },
    /// Safely delete a page and update pages.json
    DeletePage {
        path: PathBuf,
        page: String,
    },
    /// Clone a visual (all styling & bindings) onto the same or another page
    CloneVisual {
        path: PathBuf,
        visual: String,
        #[arg(long)]
        page: Option<String>,
        #[arg(long)]
        target_page: Option<String>,
        #[arg(long)]
        x: Option<f64>,
        #[arg(long)]
        y: Option<f64>,
    },
    /// Safely delete a visual folder
    DeleteVisual {
        path: PathBuf,
        visual: String,
        #[arg(long)]
        page: Option<String>,
    },
    /// Update page visibility, dimensions, landingPageName, or pageOrder position
    SetPage {
        path: PathBuf,
        page: String,
        /// Visible | HiddenInViewMode
        #[arg(long)]
        visibility: Option<String>,
        #[arg(long)]
        width: Option<f64>,
        #[arg(long)]
        height: Option<f64>,
        /// Set this page as pages.json landingPageName
        #[arg(long)]
        landing: bool,
        /// Move page to 0-based index in pages.json pageOrder
        #[arg(long)]
        order_index: Option<usize>,
    },
    /// Add, replace, or remove a field binding in visual.query.queryState.<role>
    BindField {
        path: PathBuf,
        visual: String,
        #[arg(long)]
        page: Option<String>,
        /// Data role (e.g. Values, Category, Y, Y2, Rows, Columns, Data)
        #[arg(long)]
        role: String,
        #[arg(long)]
        entity: Option<String>,
        #[arg(long)]
        property: Option<String>,
        /// Bind as Column instead of Measure
        #[arg(long)]
        column: bool,
        #[arg(long)]
        display_name: Option<String>,
        /// Replace existing projection at 0-based index
        #[arg(long)]
        replace_index: Option<usize>,
        /// Remove existing projection at 0-based index
        #[arg(long)]
        remove_index: Option<usize>,
    },
    /// Set report.json filter pane expanded state (true | false)
    SetFilterPane {
        path: PathBuf,
        /// Pass --expanded to open the filter pane (default: collapsed)
        #[arg(long)]
        expanded: bool,
    },
    /// Move a visual from its current page to another page
    MoveVisual {
        path: PathBuf,
        visual: String,
        #[arg(long)]
        page: Option<String>,
        #[arg(long)]
        target_page: String,
        #[arg(long)]
        x: Option<f64>,
        #[arg(long)]
        y: Option<f64>,
    },
    /// Add a PBIR categorical filter (report | page | visual scope) with valid typed literals
    AddFilter {
        path: PathBuf,
        /// Scope: report | page | visual
        #[arg(long, default_value = "page")]
        scope: String,
        #[arg(long)]
        page: Option<String>,
        #[arg(long)]
        visual: Option<String>,
        #[arg(long)]
        entity: String,
        #[arg(long)]
        property: String,
        /// Filter on a measure instead of a column
        #[arg(long)]
        measure: bool,
        /// Filter values (repeatable)
        #[arg(long = "value")]
        values: Vec<String>,
        /// Treat values as numeric literals (suffix L/D)
        #[arg(long)]
        numeric: bool,
        /// Exclude matching values instead of including them
        #[arg(long)]
        exclude: bool,
        #[arg(long)]
        hidden: bool,
        #[arg(long)]
        locked: bool,
    },
    /// Remove a filter from filterConfig.filters by name, Entity.Property, or 0-based index
    RemoveFilter {
        path: PathBuf,
        /// Scope: report | page | visual
        #[arg(long, default_value = "page")]
        scope: String,
        #[arg(long)]
        page: Option<String>,
        #[arg(long)]
        visual: Option<String>,
        /// Filter id/name, Entity.Property, or 0-based index
        selector: String,
    },
    /// Audit all font families used across visuals, pages, and theme files
    AuditFonts {
        path: PathBuf,
    },
    /// Replace a font family across custom theme files, pages, and visuals
    ReplaceFont {
        path: PathBuf,
        old_font: String,
        new_font: String,
    },
    /// Update palette colors in the report's custom theme JSON
    SetThemeColors {
        path: PathBuf,
        #[arg(long = "data-color")]
        data_colors: Vec<String>,
        #[arg(long)]
        background: Option<String>,
        #[arg(long)]
        foreground: Option<String>,
        #[arg(long)]
        table_accent: Option<String>,
        #[arg(long)]
        good: Option<String>,
        #[arg(long)]
        neutral: Option<String>,
        #[arg(long)]
        bad: Option<String>,
    },
    /// Generic atomic JSON Pointer property setter (report | page | visual scope)
    SetProperty {
        path: PathBuf,
        /// Scope: report | page | visual
        #[arg(long, default_value = "visual")]
        scope: String,
        #[arg(long)]
        page: Option<String>,
        #[arg(long)]
        visual: Option<String>,
        /// RFC 6901 JSON Pointer (e.g. /visual/drillFilterOtherVisuals)
        pointer: String,
        /// JSON value (e.g. true, 14, "\"hello\"", or an object/array)
        value_json: String,
    },
    /// List visual interactions on a page
    ListInteractions {
        path: PathBuf,
        page: String,
    },
    /// Set cross-filter interaction between two visuals on a page (NoFilter | DataFilter | HighlightFilter)
    SetInteraction {
        path: PathBuf,
        #[arg(long)]
        page: String,
        #[arg(long)]
        source: String,
        #[arg(long)]
        target: String,
        /// NoFilter (none) | DataFilter (filter) | HighlightFilter (highlight)
        #[arg(long = "type")]
        interaction_type: String,
    },
    /// Configure a renderer-valid referenceLabelDetail pair on a new cardVisual
    SetCardReference {
        path: PathBuf,
        visual: String,
        #[arg(long)]
        page: Option<String>,
        /// Selector metadata (e.g. _Measures.Revenue)
        #[arg(long)]
        metadata: String,
        /// Selector id (e.g. ref-1)
        #[arg(long)]
        selector_id: String,
        #[arg(long)]
        entity: String,
        #[arg(long)]
        property: String,
        /// Bind detailValue as Column instead of Measure
        #[arg(long)]
        column: bool,
        #[arg(long)]
        font_size: Option<f64>,
        #[arg(long)]
        bold: Option<bool>,
        #[arg(long)]
        color_entity: Option<String>,
        #[arg(long)]
        color_property: Option<String>,
    },
    /// Set visual.query.sortDefinition cleanly (without displayName)
    SetSort {
        path: PathBuf,
        visual: String,
        #[arg(long)]
        page: Option<String>,
        #[arg(long)]
        entity: String,
        #[arg(long)]
        property: String,
        /// Sort by Column instead of Measure
        #[arg(long)]
        column: bool,
        /// Sort ascending instead of descending
        #[arg(long)]
        ascending: bool,
    },
    /// Strip hard-coded font and/or static colour overrides so the report theme wins
    ClearOverrides {
        path: PathBuf,
        #[arg(long)]
        page: Option<String>,
        #[arg(long)]
        visual: Option<String>,
        #[arg(long)]
        fonts: bool,
        #[arg(long)]
        colors: bool,
    },
    /// Report-only field or table rebind across report, page, or visual (does not modify TMDL)
    ReplaceField {
        path: PathBuf,
        /// Scope: report | page | visual
        #[arg(long, default_value = "visual")]
        scope: String,
        #[arg(long)]
        page: Option<String>,
        #[arg(long)]
        visual: Option<String>,
        #[arg(long)]
        old_entity: String,
        #[arg(long)]
        old_property: Option<String>,
        #[arg(long)]
        new_entity: String,
        #[arg(long)]
        new_property: Option<String>,
    },
    /// List filters across report, page, or visual
    ListFilters {
        path: PathBuf,
        /// Scope: all | report | page | visual
        #[arg(long)]
        scope: Option<String>,
        #[arg(long)]
        page: Option<String>,
        #[arg(long)]
        visual: Option<String>,
    },
    /// List all bookmarks in the report
    ListBookmarks {
        path: PathBuf,
    },
    /// Delete a bookmark by id or display name
    DeleteBookmark {
        path: PathBuf,
        bookmark: String,
    },
    /// Configure or clear drillthrough pageBinding on a page
    SetDrillthrough {
        path: PathBuf,
        page: String,
        #[arg(long)]
        entity: Option<String>,
        #[arg(long)]
        property: Option<String>,
        #[arg(long)]
        measure: bool,
        #[arg(long)]
        clear: bool,
    },
    /// Configure or revert a Tooltip page
    SetTooltip {
        path: PathBuf,
        page: String,
        /// Revert from tooltip page to normal page
        #[arg(long)]
        disable: bool,
        #[arg(long)]
        width: Option<f64>,
        #[arg(long)]
        height: Option<f64>,
    },
    /// Copy a styled page (and all visuals with fresh IDs) from another PBIP report
    CopyPageFrom {
        /// Target PBIP report path
        path: PathBuf,
        /// Source PBIP report path
        #[arg(long)]
        source_path: PathBuf,
        /// Source page id or display name
        #[arg(long)]
        source_page: String,
        #[arg(long)]
        new_name: Option<String>,
    },
    /// Rebind definition.pbir datasetReference between byPath and byConnection
    Rebind {
        path: PathBuf,
        #[arg(long)]
        by_path: Option<String>,
        #[arg(long)]
        connection_string: Option<String>,
        #[arg(long)]
        semantic_model_id: Option<String>,
    },
    /// Copy an image into StaticResources/RegisteredResources and register it in report.json
    AddImage {
        path: PathBuf,
        image_file: PathBuf,
        #[arg(long)]
        name: Option<String>,
    },
    /// Remove a registered image from StaticResources/RegisteredResources and report.json
    RemoveImage {
        path: PathBuf,
        name: String,
    },
    /// Set page wallpaper (objects.outspace) solid colour and/or registered image
    SetWallpaper {
        path: PathBuf,
        page: String,
        #[arg(long)]
        bg: Option<String>,
        #[arg(long)]
        transparency: Option<f64>,
        #[arg(long)]
        image: Option<String>,
    },
    /// Create a standalone bookmark with capture flags and optional hidden visuals
    CreateBookmark {
        path: PathBuf,
        #[arg(long)]
        page: String,
        name: String,
        #[arg(long)]
        no_data: bool,
        #[arg(long)]
        no_display: bool,
        #[arg(long)]
        no_current_page: bool,
        #[arg(long = "hide")]
        hidden_visuals: Vec<String>,
    },
    /// Rename or toggle capture flags on an existing bookmark
    UpdateBookmark {
        path: PathBuf,
        bookmark: String,
        #[arg(long)]
        new_name: Option<String>,
        #[arg(long)]
        data: Option<bool>,
        #[arg(long)]
        display: Option<bool>,
        #[arg(long)]
        current_page: Option<bool>,
    },
    /// Set theme textClasses font face, size, and/or colour
    SetThemeFonts {
        path: PathBuf,
        /// callout | title | header | label | largeTitle | lightLabel
        #[arg(long)]
        text_class: String,
        #[arg(long)]
        font_face: Option<String>,
        #[arg(long)]
        font_size: Option<f64>,
        #[arg(long)]
        color: Option<String>,
    },
    /// Promote a visual's styling into the report's custom theme visualStyles.<visualType>."*"
    PushVisualToTheme {
        path: PathBuf,
        visual: String,
        #[arg(long)]
        page: Option<String>,
        #[arg(long)]
        dry_run: bool,
    },
    /// Create or update a thin-report extension measure in definition/reportExtensions.json
    UpsertExtensionMeasure {
        path: PathBuf,
        #[arg(long)]
        entity: String,
        #[arg(long)]
        name: String,
        #[arg(long)]
        expression: String,
        #[arg(long)]
        format_string: Option<String>,
    },
    /// Delete a thin-report extension measure from definition/reportExtensions.json
    DeleteExtensionMeasure {
        path: PathBuf,
        #[arg(long)]
        entity: String,
        #[arg(long)]
        name: String,
    },
    /// Bulk-upgrade PBIR $schema URLs across the report to latest published versions
    UpgradeSchemas {
        path: PathBuf,
        /// Optional overrides formatted as kind=X.Y.Z (repeatable)
        #[arg(long = "override")]
        overrides: Vec<String>,
        #[arg(long)]
        dry_run: bool,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("Error: {e:#}");
            ExitCode::from(2)
        }
    }
}

async fn run() -> Result<ExitCode> {
    let cli = Cli::parse();
    let is_mcp_or_update = matches!(cli.cmd, Cmd::Mcp { .. } | Cmd::Update { .. });
    let is_offline = match &cli.cmd {
        Cmd::Validate { offline, .. } | Cmd::Schema { offline, .. } => *offline,
        _ => false,
    };
    let is_machine_output = cli.json
        || matches!(
            &cli.cmd,
            Cmd::Validate { format, .. }
                if format.eq_ignore_ascii_case("json") || format.eq_ignore_ascii_case("sarif")
        );

    let code = run_cmd(cli).await?;
    if !is_mcp_or_update {
        update::maybe_print_cli_update_notice(is_machine_output, is_offline).await;
    }
    Ok(code)
}

async fn run_cmd(cli: Cli) -> Result<ExitCode> {
    match cli.cmd {
        Cmd::Mcp { workspace_roots } => {
            mcp::run_mcp_stdio(workspace_roots).await?;
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Update { check, force } => {
            let res = update::perform_self_update(check, force).await?;
            if cli.json {
                write_stdout_line(&serde_json::to_string_pretty(&res)?);
            } else {
                write_stdout_line(&res.message);
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Validate {
            path,
            no_schema,
            no_fields,
            no_layout,
            offline,
            format,
        } => {
            let report = PbirReport::load(&path)?;
            let (model, model_err) = match report.semantic_model_dir.as_deref() {
                Some(d) => match TmdlModel::load(d) {
                    Ok(m) => (Some(m), None),
                    Err(e) => (None, Some(e.to_string())),
                },
                None => (None, None),
            };
            let opts = ValidateOptions {
                check_schema: !no_schema,
                check_fields: !no_fields,
                check_layout: !no_layout,
                check_tmdl: true,
                check_contracts: true,
                offline,
            };
            let mut reg = if opts.check_schema {
                Some(SchemaRegistry::new(opts.offline)?)
            } else {
                None
            };
            let res = validate_report_with_registry(
                &report,
                model.as_ref(),
                model_err.as_deref(),
                &opts,
                reg.as_mut(),
            )
            .await?;
            if format.eq_ignore_ascii_case("sarif") {
                write_stdout_line(&serde_json::to_string_pretty(&sarif::to_sarif(&res))?);
            } else if cli.json || format.eq_ignore_ascii_case("json") {
                write_stdout_line(&serde_json::to_string_pretty(&res)?);
            } else {
                let status = if res.valid { "VALID" } else { "INVALID" };
                write_stdout_line(&format!(
                    "{status} — {} pages, {} visuals, {} bookmarks, {} TMDL tables ({} measures) | {} errors, {} warnings, {} info",
                    res.stats.pages,
                    res.stats.visuals,
                    res.stats.bookmarks,
                    res.stats.tmdl_tables,
                    res.stats.tmdl_measures,
                    res.error_count,
                    res.warning_count,
                    res.info_count,
                ));
                for d in &res.diagnostics {
                    let tag = match d.severity {
                        Severity::Error => "ERROR",
                        Severity::Warning => "WARN ",
                        Severity::Info => "INFO ",
                    };
                    let loc = match (&d.line, &d.json_pointer) {
                        (Some(l), _) => format!("{}:{l}", d.file),
                        (_, Some(p)) => format!("{} ({p})", d.file),
                        _ => d.file.clone(),
                    };
                    write_stdout_line(&format!("  [{tag}] {} @ {}: {}", d.code, loc, d.message));
                }
            }
            Ok(if res.valid { ExitCode::SUCCESS } else { ExitCode::from(1) })
        }
        Cmd::Inspect { path, page } => {
            let report = PbirReport::load(&path)?;
            if let Some(pq) = page {
                let detail = inspect::build_page_detail(&report, &pq)
                    .ok_or_else(|| anyhow::anyhow!("Page not found: {pq:?}"))?;
                println!("{}", serde_json::to_string_pretty(&detail)?);
            } else {
                let model = match report.semantic_model_dir.as_deref() {
                    Some(d) => Some(TmdlModel::load(d)?),
                    None => None,
                };
                let ov = inspect::build_overview(&report, model.as_ref());
                println!("{}", serde_json::to_string_pretty(&ov)?);
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Layout { action } => {
            let out = match action {
                LayoutCmd::Move { path, visual, page, x, y, width, height, z } => {
                    let report = PbirReport::load(&path)?;
                    edit::move_resize_visual(&report, page.as_deref(), &visual, x, y, width, height, z)?
                }
                LayoutCmd::Align { path, page, mode, visuals } => {
                    let report = PbirReport::load(&path)?;
                    edit::align_visuals(&report, &page, &visuals, &mode)?
                }
            };
            println!("{}", serde_json::to_string_pretty(&out)?);
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Edit { action } => {
            let out = match action {
                EditCmd::SetTitle { path, visual, title, page, hide } => {
                    let report = PbirReport::load(&path)?;
                    edit::set_visual_title(&report, page.as_deref(), &visual, &title, !hide)?
                }
                EditCmd::SetStyle { path, visual, page, bg, border, radius } => {
                    let report = PbirReport::load(&path)?;
                    edit::set_visual_style(&report, page.as_deref(), &visual, bg.as_deref(), border.as_deref(), radius)?
                }
                EditCmd::SetTextbox { path, visual, body, page, bold_colon_prefix } => {
                    let report = PbirReport::load(&path)?;
                    edit::set_textbox_text(&report, page.as_deref(), &visual, &body, bold_colon_prefix)?
                }
                EditCmd::SetPageBg { path, page, hex, transparency } => {
                    let report = PbirReport::load(&path)?;
                    edit::set_page_background(&report, &page, &hex, transparency)?
                }
                EditCmd::CreatePage { path, name, width, height, bg } => {
                    let report = PbirReport::load(&path)?;
                    edit::create_page(&report, &name, width, height, bg.as_deref())?
                }
                EditCmd::RenamePage { path, page, new_name } => {
                    let report = PbirReport::load(&path)?;
                    edit::rename_page(&report, &page, &new_name)?
                }
                EditCmd::CreateVisual {
                    path,
                    page,
                    visual_type,
                    x,
                    y,
                    z,
                    width,
                    height,
                    title,
                    entity,
                    property,
                    column,
                    body,
                } => {
                    let report = PbirReport::load(&path)?;
                    edit::create_visual(
                        &report,
                        &page,
                        &visual_type,
                        VisualPosition { x, y, z, width, height, tab_order: Some(0) },
                        title.as_deref(),
                        entity.as_deref(),
                        property.as_deref(),
                        !column,
                        body.as_deref(),
                    )?
                }
                EditCmd::Recolour { path, pairs, role } => {
                    let report = PbirReport::load(&path)?;
                    let mut map = HashMap::new();
                    for p in pairs {
                        let (k, v) = p
                            .split_once('=')
                            .ok_or_else(|| anyhow::anyhow!("Expected #OLD=#NEW pair, got {p:?}"))?;
                        map.insert(k.to_string(), v.to_string());
                    }
                    edit::recolour_hex(&report, &map, role.as_deref())?
                }
                EditCmd::ClonePage { path, page, new_name } => {
                    let report = PbirReport::load(&path)?;
                    edit::clone_page(&report, &page, &new_name)?
                }
                EditCmd::DeletePage { path, page } => {
                    let report = PbirReport::load(&path)?;
                    edit::delete_page(&report, &page)?
                }
                EditCmd::CloneVisual { path, visual, page, target_page, x, y } => {
                    let report = PbirReport::load(&path)?;
                    edit::clone_visual(&report, page.as_deref(), &visual, target_page.as_deref(), x, y)?
                }
                EditCmd::DeleteVisual { path, visual, page } => {
                    let report = PbirReport::load(&path)?;
                    edit::delete_visual(&report, page.as_deref(), &visual)?
                }
                EditCmd::SetPage { path, page, visibility, width, height, landing, order_index } => {
                    let report = PbirReport::load(&path)?;
                    edit::set_page_meta(&report, &page, visibility.as_deref(), width, height, landing, order_index)?
                }
                EditCmd::BindField {
                    path,
                    visual,
                    page,
                    role,
                    entity,
                    property,
                    column,
                    display_name,
                    replace_index,
                    remove_index,
                } => {
                    let report = PbirReport::load(&path)?;
                    edit::bind_visual_field(
                        &report,
                        page.as_deref(),
                        &visual,
                        &role,
                        entity.as_deref(),
                        property.as_deref(),
                        !column,
                        display_name.as_deref(),
                        replace_index,
                        remove_index,
                    )?
                }
                EditCmd::SetFilterPane { path, expanded } => {
                    let report = PbirReport::load(&path)?;
                    edit::set_filter_pane(&report, expanded)?
                }
                EditCmd::MoveVisual { path, visual, page, target_page, x, y } => {
                    let report = PbirReport::load(&path)?;
                    edit::move_visual_to_page(&report, page.as_deref(), &visual, &target_page, x, y)?
                }
                EditCmd::AddFilter {
                    path,
                    scope,
                    page,
                    visual,
                    entity,
                    property,
                    measure,
                    values,
                    numeric,
                    exclude,
                    hidden,
                    locked,
                } => {
                    let report = PbirReport::load(&path)?;
                    edit::add_filter(
                        &report,
                        &scope,
                        page.as_deref(),
                        visual.as_deref(),
                        &entity,
                        &property,
                        measure,
                        &values,
                        numeric,
                        exclude,
                        hidden,
                        locked,
                    )?
                }
                EditCmd::RemoveFilter { path, scope, page, visual, selector } => {
                    let report = PbirReport::load(&path)?;
                    edit::remove_filter(&report, &scope, page.as_deref(), visual.as_deref(), &selector)?
                }
                EditCmd::AuditFonts { path } => {
                    let report = PbirReport::load(&path)?;
                    let audit = edit::audit_fonts(&report);
                    println!("{}", serde_json::to_string_pretty(&audit)?);
                    return Ok(ExitCode::SUCCESS);
                }
                EditCmd::ReplaceFont { path, old_font, new_font } => {
                    let report = PbirReport::load(&path)?;
                    edit::replace_font(&report, &old_font, &new_font)?
                }
                EditCmd::SetThemeColors {
                    path,
                    data_colors,
                    background,
                    foreground,
                    table_accent,
                    good,
                    neutral,
                    bad,
                } => {
                    let report = PbirReport::load(&path)?;
                    let dc = if data_colors.is_empty() { None } else { Some(data_colors.as_slice()) };
                    edit::set_theme_colors(
                        &report,
                        dc,
                        background.as_deref(),
                        foreground.as_deref(),
                        table_accent.as_deref(),
                        good.as_deref(),
                        neutral.as_deref(),
                        bad.as_deref(),
                    )?
                }
                EditCmd::SetProperty { path, scope, page, visual, pointer, value_json } => {
                    let report = PbirReport::load(&path)?;
                    let val: serde_json::Value = serde_json::from_str(&value_json)
                        .unwrap_or_else(|_| serde_json::Value::String(value_json.clone()));
                    edit::set_property(&report, &scope, page.as_deref(), visual.as_deref(), &pointer, val)?
                }
                EditCmd::ListInteractions { path, page } => {
                    let report = PbirReport::load(&path)?;
                    let list = edit::list_interactions(&report, &page)?;
                    println!("{}", serde_json::to_string_pretty(&list)?);
                    return Ok(ExitCode::SUCCESS);
                }
                EditCmd::SetInteraction { path, page, source, target, interaction_type } => {
                    let report = PbirReport::load(&path)?;
                    edit::set_interaction(&report, &page, &source, &target, &interaction_type)?
                }
                EditCmd::SetCardReference {
                    path,
                    visual,
                    page,
                    metadata,
                    selector_id,
                    entity,
                    property,
                    column,
                    font_size,
                    bold,
                    color_entity,
                    color_property,
                } => {
                    let report = PbirReport::load(&path)?;
                    edit::set_card_reference(
                        &report,
                        page.as_deref(),
                        &visual,
                        &metadata,
                        &selector_id,
                        &entity,
                        &property,
                        !column,
                        font_size,
                        bold,
                        color_entity.as_deref(),
                        color_property.as_deref(),
                    )?
                }
                EditCmd::SetSort { path, visual, page, entity, property, column, ascending } => {
                    let report = PbirReport::load(&path)?;
                    edit::set_sort(&report, page.as_deref(), &visual, &entity, &property, !column, !ascending)?
                }
                EditCmd::ClearOverrides { path, page, visual, fonts, colors } => {
                    let report = PbirReport::load(&path)?;
                    edit::clear_overrides(&report, page.as_deref(), visual.as_deref(), fonts, colors)?
                }
                EditCmd::ReplaceField {
                    path,
                    scope,
                    page,
                    visual,
                    old_entity,
                    old_property,
                    new_entity,
                    new_property,
                } => {
                    let report = PbirReport::load(&path)?;
                    edit::replace_field_refs(
                        &report,
                        &scope,
                        page.as_deref(),
                        visual.as_deref(),
                        &old_entity,
                        old_property.as_deref(),
                        &new_entity,
                        new_property.as_deref(),
                    )?
                }
                EditCmd::ListFilters { path, scope, page, visual } => {
                    let report = PbirReport::load(&path)?;
                    let list = edit::list_filters(&report, scope.as_deref(), page.as_deref(), visual.as_deref())?;
                    println!("{}", serde_json::to_string_pretty(&list)?);
                    return Ok(ExitCode::SUCCESS);
                }
                EditCmd::ListBookmarks { path } => {
                    let report = PbirReport::load(&path)?;
                    let list = edit::list_bookmarks(&report);
                    println!("{}", serde_json::to_string_pretty(&list)?);
                    return Ok(ExitCode::SUCCESS);
                }
                EditCmd::DeleteBookmark { path, bookmark } => {
                    let report = PbirReport::load(&path)?;
                    edit::delete_bookmark(&report, &bookmark)?
                }
                EditCmd::SetDrillthrough { path, page, entity, property, measure, clear } => {
                    let report = PbirReport::load(&path)?;
                    edit::set_drillthrough(&report, &page, entity.as_deref(), property.as_deref(), measure, clear)?
                }
                EditCmd::SetTooltip { path, page, disable, width, height } => {
                    let report = PbirReport::load(&path)?;
                    edit::set_tooltip(&report, &page, !disable, width, height)?
                }
                EditCmd::CopyPageFrom { path, source_path, source_page, new_name } => {
                    let src = PbirReport::load(&source_path)?;
                    let dst = PbirReport::load(&path)?;
                    edit::copy_page_between_reports(&src, &source_page, &dst, new_name.as_deref())?
                }
                EditCmd::Rebind { path, by_path, connection_string, semantic_model_id } => {
                    let report = PbirReport::load(&path)?;
                    edit::rebind_model(
                        &report,
                        by_path.as_deref(),
                        connection_string.as_deref(),
                        semantic_model_id.as_deref(),
                    )?
                }
                EditCmd::AddImage { path, image_file, name } => {
                    let report = PbirReport::load(&path)?;
                    edit::add_image(&report, &image_file, name.as_deref())?
                }
                EditCmd::RemoveImage { path, name } => {
                    let report = PbirReport::load(&path)?;
                    edit::remove_image(&report, &name)?
                }
                EditCmd::SetWallpaper { path, page, bg, transparency, image } => {
                    let report = PbirReport::load(&path)?;
                    edit::set_page_wallpaper(&report, &page, bg.as_deref(), transparency, image.as_deref())?
                }
                EditCmd::CreateBookmark {
                    path,
                    page,
                    name,
                    no_data,
                    no_display,
                    no_current_page,
                    hidden_visuals,
                } => {
                    let report = PbirReport::load(&path)?;
                    edit::create_bookmark(
                        &report,
                        &name,
                        &page,
                        !no_data,
                        !no_display,
                        !no_current_page,
                        &hidden_visuals,
                    )?
                }
                EditCmd::UpdateBookmark { path, bookmark, new_name, data, display, current_page } => {
                    let report = PbirReport::load(&path)?;
                    edit::update_bookmark(&report, &bookmark, new_name.as_deref(), data, display, current_page)?
                }
                EditCmd::SetThemeFonts { path, text_class, font_face, font_size, color } => {
                    let report = PbirReport::load(&path)?;
                    edit::set_theme_fonts(&report, &text_class, font_face.as_deref(), font_size, color.as_deref())?
                }
                EditCmd::PushVisualToTheme { path, visual, page, dry_run } => {
                    let report = PbirReport::load(&path)?;
                    edit::push_visual_to_theme(&report, page.as_deref(), &visual, dry_run)?
                }
                EditCmd::UpsertExtensionMeasure { path, entity, name, expression, format_string } => {
                    let report = PbirReport::load(&path)?;
                    edit::upsert_extension_measure(&report, &entity, &name, &expression, format_string.as_deref())?
                }
                EditCmd::DeleteExtensionMeasure { path, entity, name } => {
                    let report = PbirReport::load(&path)?;
                    edit::delete_extension_measure(&report, &entity, &name)?
                }
                EditCmd::UpgradeSchemas { path, overrides, dry_run } => {
                    let report = PbirReport::load(&path)?;
                    let mut map = HashMap::new();
                    for pair in overrides {
                        let (k, v) = pair
                            .split_once('=')
                            .ok_or_else(|| anyhow::anyhow!("Expected kind=X.Y.Z, got {pair:?}"))?;
                        map.insert(k.to_string(), v.to_string());
                    }
                    let res = edit::upgrade_schemas(&report, &map, dry_run)?;
                    println!("{}", serde_json::to_string_pretty(&res)?);
                    return Ok(ExitCode::SUCCESS);
                }
            };
            println!("{}", serde_json::to_string_pretty(&out)?);
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Release { path, version, note, init_info_page } => {
            let report = PbirReport::load(&path)?;
            let model = match report.semantic_model_dir.as_deref() {
                Some(d) => Some(TmdlModel::load(d)?),
                None => None,
            };
            let out = edit::bump_release(&report, model.as_ref(), &version, &note, init_info_page)?;
            println!("{}", serde_json::to_string_pretty(&out)?);
            Ok(ExitCode::SUCCESS)
        }
        Cmd::WhereUsed { path, query } => {
            let report = PbirReport::load(&path)?;
            let model = match report.semantic_model_dir.as_deref() {
                Some(d) => Some(TmdlModel::load(d)?),
                None => None,
            };
            write_stdout_line(&serde_json::to_string_pretty(&graph::where_used(&report, model.as_ref(), &query))?);
            Ok(ExitCode::SUCCESS)
        }
        Cmd::AuditUnused { path } => {
            let report = PbirReport::load(&path)?;
            let model_dir = report
                .semantic_model_dir
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("Sibling SemanticModel directory required"))?;
            let model = TmdlModel::load(model_dir)?;
            write_stdout_line(&serde_json::to_string_pretty(&graph::audit_unused(&report, &model))?);
            Ok(ExitCode::SUCCESS)
        }
        Cmd::RenameField { path, table, old_name, new_name, column, apply } => {
            let report = PbirReport::load(&path)?;
            let model_dir = report
                .semantic_model_dir
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("Sibling SemanticModel directory required"))?;
            let model = TmdlModel::load(model_dir)?;
            let out = graph::rename_field(&report, &model, &table, &old_name, &new_name, !column, !apply)?;
            println!("{}", serde_json::to_string_pretty(&out)?);
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Bpa { path } => {
            let report = PbirReport::load(&path)?;
            let model = match report.semantic_model_dir.as_deref() {
                Some(d) => Some(TmdlModel::load(d)?),
                None => None,
            };
            write_stdout_line(&serde_json::to_string_pretty(&graph::bpa_and_perf_audit(&report, model.as_ref()))?);
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Wireframe { path, page, output, light } => {
            let report = PbirReport::load(&path)?;
            let model = report.semantic_model_dir.as_deref().and_then(|d| TmdlModel::load(d).ok());
            let pg = report
                .find_page(&page)
                .ok_or_else(|| anyhow::anyhow!("Page not found: {page:?}"))?;
            let opts = ValidateOptions { check_schema: false, offline: true, ..ValidateOptions::default() };
            let val = validate_report_with_registry(&report, model.as_ref(), None, &opts, None).await?;
            let svg = wireframe::render_page_svg(pg, &val.diagnostics, !light);
            if let Some(out_path) = output {
                write_user_output_atomic(&out_path, &svg, FileMeta { has_bom: false, line_ending: pbip_core::fs_safe::LineEnding::Lf })?;
                write_stdout_line(&format!("Wrote wireframe SVG ({} bytes) to {}", svg.len(), out_path.display()));
            } else {
                write_stdout_line(&svg);
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Diff { path, base_ref } => {
            let report = PbirReport::load(&path)?;
            println!("{}", serde_json::to_string_pretty(&diff_harvest::semantic_diff(&report, &base_ref)?)?);
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Harvest { path, base_ref } => {
            let report = PbirReport::load(&path)?;
            println!("{}", serde_json::to_string_pretty(&diff_harvest::harvest_desktop_save(&report, &base_ref)?)?);
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Lineage { path } => {
            let report = PbirReport::load(&path)?;
            let model = match report.semantic_model_dir.as_deref() {
                Some(d) => Some(TmdlModel::load(d)?),
                None => None,
            };
            println!("{}", serde_json::to_string_pretty(&lineage_docs::build_lineage(&report, model.as_ref()))?);
            Ok(ExitCode::SUCCESS)
        }
        Cmd::ExportDocs { path, output } => {
            let report = PbirReport::load(&path)?;
            let model = match report.semantic_model_dir.as_deref() {
                Some(d) => Some(TmdlModel::load(d)?),
                None => None,
            };
            let md = lineage_docs::export_docs_markdown(&report, model.as_ref());
            if let Some(out_path) = output {
                write_user_output_atomic(&out_path, &md, FileMeta { has_bom: false, line_ending: pbip_core::fs_safe::LineEnding::Lf })?;
                write_stdout_line(&format!("Wrote data dictionary ({} bytes) to {}", md.len(), out_path.display()));
            } else {
                write_stdout_line(&md);
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Space { path, page, gap, fit, apply } => {
            let report = PbirReport::load(&path)?;
            let out = lineage_docs::space_page_visuals(&report, &page, gap, !apply, fit)?;
            println!("{}", serde_json::to_string_pretty(&out)?);
            Ok(ExitCode::SUCCESS)
        }
        Cmd::BookmarkSwitch { path, page, visual_a, visual_b, label_a, label_b } => {
            let report = PbirReport::load(&path)?;
            let out = lineage_docs::create_bookmark_switch(&report, &page, &visual_a, &visual_b, &label_a, &label_b)?;
            println!("{}", serde_json::to_string_pretty(&out)?);
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Blueprint { action } => {
            match action {
                BlueprintCmd::Save { path, page, name, output, visuals } => {
                    let report = PbirReport::load(&path)?;
                    let vopt = if visuals.is_empty() { None } else { Some(visuals.as_slice()) };
                    let saved = lineage_docs::save_blueprint(&report, &page, vopt, &name, &output)?;
                    println!("{}", serde_json::json!({ "saved": saved }));
                }
                BlueprintCmd::Apply { path, page, blueprint } => {
                    let report = PbirReport::load(&path)?;
                    let created = lineage_docs::apply_blueprint(&report, &page, &blueprint)?;
                    println!("{}", serde_json::json!({ "created": created }));
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::DirectLake { path } => {
            let report = PbirReport::load(&path)?;
            let md = report
                .semantic_model_dir
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("Sibling SemanticModel directory required"))?;
            let model = TmdlModel::load(md)?;
            let res = enterprise::analyze_direct_lake_readiness(&model);
            write_stdout_line(&serde_json::to_string_pretty(&res)?);
            Ok(if res.ready { ExitCode::SUCCESS } else { ExitCode::from(1) })
        }
        Cmd::FleetAudit { workspace_dir } => {
            let res = enterprise::audit_fleet(&workspace_dir)?;
            write_stdout_line(&serde_json::to_string_pretty(&res)?);
            Ok(ExitCode::SUCCESS)
        }
        Cmd::WarehouseDrift { path, schema_json } => {
            let report = PbirReport::load(&path)?;
            let md = report
                .semantic_model_dir
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("Sibling SemanticModel directory required"))?;
            let model = TmdlModel::load(md)?;
            let (txt, _) = read_user_file_safe(&schema_json, MAX_TEXT_FILE_BYTES)?;
            let wh: Vec<enterprise::WarehouseTableSchema> = serde_json::from_str(&txt)?;
            let res = enterprise::check_warehouse_drift(&model, &wh);
            write_stdout_line(&serde_json::to_string_pretty(&res)?);
            Ok(if res.error_count == 0 { ExitCode::SUCCESS } else { ExitCode::from(1) })
        }
        Cmd::Reconcile { spec_json } => {
            let res = enterprise::evaluate_reconciliation(&spec_json)?;
            write_stdout_line(&serde_json::to_string_pretty(&res)?);
            Ok(if res.passed { ExitCode::SUCCESS } else { ExitCode::from(1) })
        }
        Cmd::FixZorder { path, check_only } => {
            let report = PbirReport::load(&path)?;
            let res = edit::fix_toggle_zorder(&report, check_only)?;
            write_stdout_line(&serde_json::to_string_pretty(&res)?);
            Ok(if check_only && !res.fixes.is_empty() {
                ExitCode::from(1)
            } else {
                ExitCode::SUCCESS
            })
        }
        Cmd::Schema { query, url, offline, types, roles } => {
            if let Some(vt) = roles {
                let spec = pbip_core::templates::describe_visual_roles(&vt)
                    .ok_or_else(|| anyhow::anyhow!("Unknown core visualType: {vt:?}"))?;
                println!("{}", serde_json::to_string_pretty(&spec)?);
                return Ok(ExitCode::SUCCESS);
            }
            if types {
                let cat = pbip_core::templates::visual_type_catalog();
                println!("{}", serde_json::to_string_pretty(&cat)?);
                return Ok(ExitCode::SUCCESS);
            }
            let mut reg = SchemaRegistry::new(offline)?;
            let desc = reg.describe(&url, query.as_deref()).await?;
            println!("{}", serde_json::to_string_pretty(&desc)?);
            Ok(ExitCode::SUCCESS)
        }
    }
}
