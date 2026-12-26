use pbip_core::edit;
use pbip_core::lint::{ValidateOptions, validate_report};
use pbip_core::pbir::{PbirReport, VisualPosition};
use pbip_core::tmdl::TmdlModel;
use std::collections::HashMap;
use std::fs;
use std::path::Path;

fn scaffold_synthetic_pbip(root: &Path) {
    let report = root.join("Demo.Report");
    let model = root.join("Demo.SemanticModel");
    fs::create_dir_all(report.join("definition/pages/page001/visuals/vis001")).unwrap();
    fs::create_dir_all(report.join("definition/bookmarks")).unwrap();
    fs::create_dir_all(model.join("definition/tables")).unwrap();

    fs::write(
        root.join("Demo.pbip"),
        r#"{
  "$schema": "https://developer.microsoft.com/json-schemas/fabric/pbip/pbipProperties/1.0.0/schema.json",
  "version": "1.0",
  "artifacts": [{ "report": { "path": "Demo.Report" } }]
}"#,
    )
    .unwrap();

    fs::write(
        report.join("definition.pbir"),
        r#"{
  "$schema": "https://developer.microsoft.com/json-schemas/fabric/item/report/definitionProperties/2.0.0/schema.json",
  "version": "4.0",
  "datasetReference": { "byPath": { "path": "../Demo.SemanticModel" } }
}"#,
    )
    .unwrap();

    fs::write(
        report.join("definition/report.json"),
        r#"{
  "$schema": "https://developer.microsoft.com/json-schemas/fabric/item/report/definition/report/3.3.0/schema.json",
  "themeCollection": { "baseTheme": { "name": "CY24SU10", "reportVersionAtImport": "5.59", "type": "SharedResources" } }
}"#,
    )
    .unwrap();

    fs::write(
        report.join("definition/pages/pages.json"),
        r#"{
  "$schema": "https://developer.microsoft.com/json-schemas/fabric/item/report/definition/pagesMetadata/1.1.0/schema.json",
  "pageOrder": ["page001"],
  "activePageName": "page001"
}"#,
    )
    .unwrap();

    fs::write(
        report.join("definition/pages/page001/page.json"),
        r#"{
  "$schema": "https://developer.microsoft.com/json-schemas/fabric/item/report/definition/page/2.1.0/schema.json",
  "name": "page001",
  "displayName": "Executive Summary",
  "displayOption": "FitToPage",
  "width": 1280,
  "height": 720
}"#,
    )
    .unwrap();

    fs::write(
        report.join("definition/pages/page001/visuals/vis001/visual.json"),
        r#"{
  "$schema": "https://developer.microsoft.com/json-schemas/fabric/item/report/definition/visualContainer/2.11.0/schema.json",
  "name": "vis001",
  "position": { "x": 24, "y": 96, "z": 1000, "width": 300, "height": 140, "tabOrder": 0 },
  "visual": {
    "visualType": "cardVisual",
    "query": {
      "queryState": {
        "Data": {
          "projections": [{
            "field": {
              "Measure": {
                "Expression": { "SourceRef": { "Entity": "Sales" } },
                "Property": "Net Revenue"
              }
            },
            "queryRef": "Sales.Net Revenue"
          }]
        }
      }
    },
    "visualContainerObjects": {
      "title": [{
        "properties": {
          "show": { "expr": { "Literal": { "Value": "true" } } },
          "text": { "expr": { "Literal": { "Value": "'Net Revenue'" } } }
        }
      }]
    }
  }
}"#,
    )
    .unwrap();

    fs::write(
        model.join("definition/tables/Sales.tmdl"),
        "table Sales\r\n\tcolumn Amount\r\n\t\tdataType: double\r\n\tmeasure 'Net Revenue' = SUM(Sales[Amount])\r\n\t\tformatString: $#,0\r\n\tmeasure Version = \"v1.0.0\"\r\n\tpartition Sales = m\r\n\t\tmode: import\r\n\t\tsource =\r\n\t\t\t#table({\"Amount\"}, {})\r\n",
    )
    .unwrap();
}

#[tokio::test]
async fn end_to_end_validate_edit_and_release_flow() {
    let dir = tempfile::tempdir().unwrap();
    scaffold_synthetic_pbip(dir.path());

    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    let model = TmdlModel::load(report.semantic_model_dir.as_deref().unwrap()).unwrap();

    let opts = ValidateOptions {
        check_schema: false, // offline unit test
        ..ValidateOptions::default()
    };
    let res = validate_report(&report, Some(&model), &opts).await.unwrap();
    assert!(res.valid, "diagnostics: {:?}", res.diagnostics);
    assert!(!res.stats.has_info_page);

    // 1. Release without --init-info-page explicitly reports no Report Info page
    let rel1 = edit::bump_release(&report, Some(&model), "1.1.0", "Initial metrics", false).unwrap();
    assert!(!rel1.info_page_found);
    assert!(!rel1.info_page_created);
    assert!(rel1.tmdl_version_updated);
    assert!(rel1.message.contains("No Report Information page found"));

    // 2. Release with --init-info-page scaffolds default Report Information page
    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    let model = TmdlModel::load(report.semantic_model_dir.as_deref().unwrap()).unwrap();
    let rel2 = edit::bump_release(&report, Some(&model), "1.2.0", "Added info page", true).unwrap();
    assert!(rel2.info_page_created);
    assert!(rel2.release_notes_updated);

    // 3. Reload and verify has_info_page = true and still valid
    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    let model = TmdlModel::load(report.semantic_model_dir.as_deref().unwrap()).unwrap();
    let res2 = validate_report(&report, Some(&model), &opts).await.unwrap();
    assert!(res2.valid, "diagnostics: {:?}", res2.diagnostics);
    assert!(res2.stats.has_info_page);
    assert_eq!(report.pages.len(), 2);

    // 4. Create a slicer + an overlapping higher-z shape -> must trigger Z_ORDER_OCCLUSION!
    let slicer = edit::create_visual(
        &report,
        "Executive Summary",
        "slicer",
        VisualPosition { x: 400.0, y: 100.0, z: 500.0, width: 200.0, height: 60.0, tab_order: Some(1) },
        Some("Year"),
        Some("Sales"),
        Some("Amount"),
        false,
        None,
    )
    .unwrap();
    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    let _cover = edit::create_visual(
        &report,
        "Executive Summary",
        "shape",
        VisualPosition { x: 390.0, y: 90.0, z: 5000.0, width: 240.0, height: 80.0, tab_order: Some(2) },
        None,
        None,
        None,
        false,
        None,
    )
    .unwrap();
    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    let res3 = validate_report(&report, Some(&model), &opts).await.unwrap();
    assert!(!res3.valid);
    assert!(res3.diagnostics.iter().any(|d| d.code == "Z_ORDER_OCCLUSION"));

    // 5. Fix z-order by lifting slicer above shape -> valid again!
    edit::move_resize_visual(&report, Some("Executive Summary"), slicer.created_id.as_deref().unwrap(), None, None, None, None, Some(6000.0)).unwrap();
    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    let res4 = validate_report(&report, Some(&model), &opts).await.unwrap();
    assert!(res4.valid, "diagnostics: {:?}", res4.diagnostics);

    // 6. Test solid page background + role-aware recolour
    edit::set_page_background(&report, "Executive Summary", "#F8FAFC", 0.0).unwrap();
    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    let mut cmap = HashMap::new();
    cmap.insert("#F8FAFC".into(), "#EFF6FF".into());
    let rec = edit::recolour_hex(&report, &cmap, None).unwrap();
    assert!(!rec.modified_files.is_empty());
}

#[tokio::test]
async fn phase2_intelligence_wireframes_rename_and_blueprints() {
    use pbip_core::{graph, lineage_docs, wireframe};

    let dir = tempfile::tempdir().unwrap();
    scaffold_synthetic_pbip(dir.path());

    // Add a helper measure + an unused measure to verify transitive audit_unused & rename_field
    let sales_tmdl = dir.path().join("Demo.SemanticModel/definition/tables/Sales.tmdl");
    fs::write(
        &sales_tmdl,
        "table Sales\r\n\tcolumn Amount\r\n\t\tdataType: double\r\n\tcolumn UnusedCol\r\n\t\tdataType: string\r\n\tmeasure 'Helper Amount' = SUM(Sales[Amount])\r\n\tmeasure 'Net Revenue' = [Helper Amount] * 1.1\r\n\t\tformatString: $#,0\r\n\tmeasure 'Dead Measure' = 42\r\n\tmeasure Version = \"v1.0.0\"\r\n\tpartition Sales = m\r\n\t\tmode: import\r\n\t\tsource =\r\n\t\t\tlet\r\n\t\t\t\tSource = Sql.Database(\"sql.example.com\", \"AnalyticsDB\")\r\n\t\t\tin\r\n\t\t\t\tSource\r\n",
    )
    .unwrap();

    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    let model = TmdlModel::load(report.semantic_model_dir.as_deref().unwrap()).unwrap();

    // 1. where_used
    let wu = graph::where_used(&report, Some(&model), "Sales[Net Revenue]");
    assert_eq!(wu.visual_hits.len(), 1);
    let wu_helper = graph::where_used(&report, Some(&model), "[Helper Amount]");
    assert_eq!(wu_helper.dax_hits.len(), 1);

    // 2. audit_unused (transitive: Helper Amount MUST be live, Dead Measure & UnusedCol MUST be unused!)
    let unused = graph::audit_unused(&report, &model);
    assert!(unused.unused_measures.iter().any(|u| u.name.as_deref() == Some("Dead Measure")));
    assert!(!unused.unused_measures.iter().any(|u| u.name.as_deref() == Some("Helper Amount")));
    assert!(unused.unused_columns.iter().any(|u| u.name.as_deref() == Some("UnusedCol")));
    assert!(!unused.unused_columns.iter().any(|u| u.name.as_deref() == Some("Amount")));

    // 3. Atomic cross-layer rename_field (Net Revenue -> Gross Revenue across TMDL + PBIR)
    let ren = graph::rename_field(&report, &model, "Sales", "Net Revenue", "Gross Revenue", true, false).unwrap();
    assert!(ren.tmdl_changes >= 1);
    assert!(ren.pbir_changes >= 1);
    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    let model = TmdlModel::load(report.semantic_model_dir.as_deref().unwrap()).unwrap();
    assert!(model.has_measure("Sales", "Gross Revenue"));
    let val = validate_report(
        &report,
        Some(&model),
        &ValidateOptions { check_schema: false, ..ValidateOptions::default() },
    )
    .await
    .unwrap();
    assert!(val.valid, "post-rename validation failed: {:?}", val.diagnostics);

    // 4. SVG wireframe + BPA + Lineage + Export Docs
    let svg = wireframe::render_page_svg(&report.pages[0], &val.diagnostics, true);
    assert!(svg.starts_with("<svg ") && svg.contains("Gross Revenue"));
    let bpa = graph::bpa_and_perf_audit(&report, Some(&model));
    assert!(bpa.score <= 100);
    let lin = lineage_docs::build_lineage(&report, Some(&model));
    assert_eq!(lin.sources.len(), 1);
    assert_eq!(lin.sources[0].connector, "Sql.Database");
    assert!(lin.mermaid.contains("flowchart LR"));
    let docs = lineage_docs::export_docs_markdown(&report, Some(&model));
    assert!(docs.contains("Data Dictionary") && docs.contains("Gross Revenue"));

    // 5. Blueprint save & apply + Bookmark switch + Uniform spacing
    let bp_file = dir.path().join("header.blueprint.json");
    lineage_docs::save_blueprint(&report, "Executive Summary", None, "demo-bp", &bp_file).unwrap();
    let created = lineage_docs::apply_blueprint(&report, "Executive Summary", &bp_file).unwrap();
    assert_eq!(created.len(), 1);

    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    let v0 = report.pages[0].visuals[0].id.clone();
    let v1 = report.pages[0].visuals[1].id.clone();
    let sw = lineage_docs::create_bookmark_switch(&report, "Executive Summary", &v0, &v1, "Table", "Chart").unwrap();
    assert_eq!(sw.modified_files.len(), 3);

    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    let sp = lineage_docs::space_page_visuals(&report, "Executive Summary", 12.0, false, false).unwrap();
    assert_eq!(sp.gap_px, 12.0);
}

#[tokio::test]
async fn desktop_frown_validators_catch_tmdl_and_pbir_traps() {
    let dir = tempfile::tempdir().unwrap();
    scaffold_synthetic_pbip(dir.path());

    // 1. Inject TMDL traps: low compat with valueFilterBehavior, non-en-US culture, unquoted rel col,
    //    M-vs-table collision, measure/column collision, FSD not last, FSD XOR formatString,
    //    duplicate property, 1-tab dataType, orphaned /// doc comment, unbalanced braces.
    fs::write(
        dir.path().join("Demo.SemanticModel/definition/database.tmdl"),
        "database\r\n\tcompatibilityLevel: 1604\r\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("Demo.SemanticModel/definition/model.tmdl"),
        "model Model\r\n\tculture: en-AU\r\n\tvalueFilterBehavior: independent\r\nref table Sales\r\nref table GhostTable\r\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("Demo.SemanticModel/definition/relationships.tmdl"),
        "relationship r1\r\n\tfromColumn: Sales.Order Date\r\n\ttoColumn: Sales.Amount\r\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("Demo.SemanticModel/definition/expressions.tmdl"),
        "expression Sales = 1\r\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("Demo.SemanticModel/definition/tables/Sales.tmdl"),
        concat!(
            "table Sales\r\n",
            "\t/// orphaned doc comment\r\n",
            "\r\n",
            "\tcolumn Amount\r\n",
            "\tdataType: double\r\n",
            "\t\tlineageTag: 111\r\n",
            "\t\tlineageTag: 222\r\n",
            "\tmeasure amount = SUM(Sales[Amount])\r\n",
            "\t\tformatString: $#,0\r\n",
            "\t\tformatStringDefinition =\r\n",
            "\t\t\t\"$#,0\"\r\n",
            "\t\tdisplayFolder: Metrics\r\n",
            "\tmeasure Broken =\r\n",
            "\t\tDATATABLE(\"a\", STRING, {{\"x\")\r\n",
            "\tpartition Sales = m\r\n",
            "\t\tmode: import\r\n",
            "\t\tsource = 1\r\n",
        ),
    )
    .unwrap();

    // 2. Inject PBIR traps: unknown visualType, mixed tableEx active, bad columnWidth total:true,
    //    broken expansionStates, orphan page folder.
    fs::create_dir_all(dir.path().join("Demo.Report/definition/pages/orphanPage")).unwrap();
    fs::write(
        dir.path().join("Demo.Report/definition/pages/page001/visuals/vis001/visual.json"),
        r#"{
  "$schema": "https://developer.microsoft.com/json-schemas/fabric/item/report/definition/visualContainer/2.11.0/schema.json",
  "name": "vis001",
  "position": { "x": 24, "y": 96, "z": 1000, "width": 300, "height": 140, "tabOrder": 0 },
  "visual": {
    "visualType": "tableEx",
    "query": {
      "queryState": {
        "Values": {
          "projections": [
            { "field": { "Column": { "Expression": { "SourceRef": { "Entity": "Sales" } }, "Property": "Amount" } }, "queryRef": "Sales.Amount", "active": true },
            { "field": { "Measure": { "Expression": { "SourceRef": { "Entity": "Sales" } }, "Property": "amount" } }, "queryRef": "Sales.amount" }
          ]
        }
      }
    },
    "objects": {
      "columnWidth": [{ "selector": { "data": [{ "total": true }] } }]
    },
    "expansionStates": [{ "levels": [{}], "root": { "children": [{}] } }]
  }
}"#,
    )
    .unwrap();

    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    let model = TmdlModel::load(report.semantic_model_dir.as_deref().unwrap()).unwrap();
    let res = validate_report(
        &report,
        Some(&model),
        &ValidateOptions { check_schema: false, ..ValidateOptions::default() },
    )
    .await
    .unwrap();
    let codes: Vec<&str> = res.diagnostics.iter().map(|d| d.code.as_str()).collect();
    for expected in [
        "TMDL_COMPAT_TOO_LOW",
        "TMDL_CULTURE_NON_EN_US",
        "TMDL_REF_TABLE_MISSING_FILE",
        "TMDL_REL_COLUMN_UNQUOTED",
        "TMDL_M_TABLE_COLLISION",
        "TMDL_DOC_COMMENT_ORPHANED",
        "TMDL_DATATYPE_TABLE_INDENT",
        "TMDL_DUPLICATE_PROPERTY",
        "TMDL_MEASURE_COLUMN_COLLISION",
        "TMDL_FORMATSTRING_XOR_FSD",
        "TMDL_FSD_NOT_LAST",
        "TMDL_BRACE_UNBALANCED",
        "PBIR_ORPHAN_PAGE_FOLDER",
        "PBIR_TABLEEX_INACTIVE_PROJECTION",
        "PBIR_COLUMN_WIDTH_SELECTOR",
        "PBIR_EXPANSION_STATE_INVALID",
    ] {
        assert!(codes.contains(&expected), "missing {expected}; got {:?}", codes);
    }
}

#[tokio::test]
async fn clone_delete_set_page_bind_field_and_filter_pane_flow() {
    let dir = tempfile::tempdir().unwrap();
    scaffold_synthetic_pbip(dir.path());

    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    // 1. Clone page + verify cloned visual has fresh ID and pages.json updated
    let cloned_page = edit::clone_page(&report, "Executive Summary", "Summary Copy").unwrap();
    let new_pid = cloned_page.created_id.unwrap();
    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    assert_eq!(report.pages.len(), 2);
    assert_eq!(report.page_order.len(), 2);
    let cp = report.find_page("Summary Copy").unwrap();
    assert_eq!(cp.id, new_pid);
    assert_eq!(cp.visuals.len(), 1);
    assert_ne!(cp.visuals[0].id, "vis001");

    // 2. Clone visual onto cloned page with new coordinates, then bind/replace/remove field
    let cloned_vis = edit::clone_visual(&report, Some("Executive Summary"), "vis001", Some("Summary Copy"), Some(360.0), Some(96.0)).unwrap();
    let new_vid = cloned_vis.created_id.unwrap();
    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    edit::bind_visual_field(&report, Some("Summary Copy"), &new_vid, "Data", Some("Sales"), Some("Amount"), false, Some("Total Amount"), Some(0), None).unwrap();
    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    let v = report.find_visual(Some("Summary Copy"), &new_vid).unwrap();
    assert_eq!(v.file.value.pointer("/visual/query/queryState/Data/projections/0/displayName").and_then(|x| x.as_str()), Some("Total Amount"));
    assert_eq!(v.file.value.pointer("/visual/query/queryState/Data/projections/0/field/Column/Property").and_then(|x| x.as_str()), Some("Amount"));

    // 3. Configure page metadata (hidden, landing, reorder) and report filter pane
    edit::set_page_meta(&report, "Summary Copy", Some("HiddenInViewMode"), Some(1920.0), Some(1080.0), true, Some(0)).unwrap();
    edit::set_filter_pane(&report, false).unwrap();
    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    assert_eq!(report.page_order[0], new_pid);
    assert_eq!(report.pages_meta.as_ref().unwrap().value.get("landingPageName").and_then(|x| x.as_str()), Some(new_pid.as_str()));
    assert_eq!(report.report_json.as_ref().unwrap().value.pointer("/objects/outspacePane/0/properties/expanded/expr/Literal/Value").and_then(|x| x.as_str()), Some("false"));

    // 4. Delete cloned visual and then delete cloned page cleanly
    edit::delete_visual(&report, Some("Summary Copy"), &new_vid).unwrap();
    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    assert_eq!(report.find_page("Summary Copy").unwrap().visuals.len(), 1);
    edit::delete_page(&report, "Summary Copy").unwrap();
    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    assert_eq!(report.pages.len(), 1);
    assert_eq!(report.page_order, vec!["page001"]);
}

#[tokio::test]
async fn filters_move_visual_fonts_theme_property_and_catalog_flow() {
    let dir = tempfile::tempdir().unwrap();
    scaffold_synthetic_pbip(dir.path());

    // Add a custom theme in RegisteredResources so theme/font operations can be tested
    let reg_dir = dir.path().join("Demo.Report/StaticResources/RegisteredResources");
    fs::create_dir_all(&reg_dir).unwrap();
    fs::write(
        reg_dir.join("CustomTheme.json"),
        r##"{ "name": "Custom", "dataColors": ["#112233"], "textClasses": { "label": { "fontFace": "Segoe UI" } } }"##,
    )
    .unwrap();
    fs::write(
        dir.path().join("Demo.Report/definition/report.json"),
        r#"{
  "$schema": "https://developer.microsoft.com/json-schemas/fabric/item/report/definition/report/3.3.0/schema.json",
  "resourcePackages": [{
    "name": "RegisteredResources",
    "type": "RegisteredResources",
    "items": [{ "name": "CustomTheme.json", "path": "CustomTheme.json", "type": "CustomTheme" }]
  }]
}"#,
    )
    .unwrap();

    // 1. Visual-type catalog & roles
    let cat = pbip_core::templates::visual_type_catalog();
    assert!(cat.len() >= 50);
    let combo = pbip_core::templates::describe_visual_roles("lineClusteredColumnComboChart").unwrap();
    assert!(combo.roles.contains(&"Y2") && combo.default_value_role == Some("Y"));

    // 2. Add + validate + remove typed PBIR filter (must pass validator with 0 UNQUOTED_LITERAL)
    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    let f = edit::add_filter(
        &report,
        "page",
        Some("Executive Summary"),
        None,
        "Sales",
        "Amount",
        false,
        &["100".into(), "200".into()],
        true,
        false,
        true,
        false,
    )
    .unwrap();
    let fid = f.created_id.unwrap();
    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    let model = TmdlModel::load(report.semantic_model_dir.as_deref().unwrap()).unwrap();
    let val = validate_report(
        &report,
        Some(&model),
        &ValidateOptions { check_schema: false, ..ValidateOptions::default() },
    )
    .await
    .unwrap();
    assert!(val.valid, "filter produced invalid report: {:?}", val.diagnostics);
    edit::remove_filter(&report, "page", Some("Executive Summary"), None, &fid).unwrap();

    // 3. Move visual across pages
    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    edit::create_page(&report, "Target Page", 1280.0, 720.0, None).unwrap();
    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    edit::move_visual_to_page(&report, Some("Executive Summary"), "vis001", "Target Page", Some(50.0), Some(80.0)).unwrap();
    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    assert_eq!(report.find_page("Executive Summary").unwrap().visuals.len(), 0);
    assert_eq!(report.find_page("Target Page").unwrap().visuals.len(), 1);

    // 4. Audit + replace fonts & update theme colors
    let fa = edit::audit_fonts(&report);
    assert!(fa.fonts.iter().any(|x| x.font == "Segoe UI"));
    edit::replace_font(&report, "Segoe UI", "Inter").unwrap();
    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    edit::set_theme_colors(&report, Some(&["#1C1917".into(), "#9A6B2F".into()]), Some("#F3EEE6"), None, None, Some("#2E7D32"), None, Some("#A63D40")).unwrap();
    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    let fa2 = edit::audit_fonts(&report);
    assert!(fa2.fonts.iter().any(|x| x.font == "Inter"));
    assert_eq!(report.themes[0].value.get("good").and_then(|v| v.as_str()), Some("#2E7D32"));

    // 5. Generic set_property + typed Literal.Value guard
    assert!(
        edit::set_property(
            &report,
            "visual",
            Some("Target Page"),
            Some("vis001"),
            "/visual/visualContainerObjects/title/0/properties/text/expr/Literal/Value",
            serde_json::json!("UnquotedCrash"),
        )
        .is_err()
    );
    edit::set_property(
        &report,
        "visual",
        Some("Target Page"),
        Some("vis001"),
        "/visual/visualContainerObjects/title/0/properties/text/expr/Literal/Value",
        serde_json::json!("'Safe Title'"),
    )
    .unwrap();
    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    assert_eq!(report.find_visual(Some("Target Page"), "vis001").unwrap().title.as_deref(), Some("Safe Title"));
}

#[tokio::test]
async fn interactions_card_ref_sort_overrides_rebind_and_cross_report_copy() {
    let dir = tempfile::tempdir().unwrap();
    let src_dir = dir.path().join("src_pack");
    let dst_dir = dir.path().join("dst_pack");
    fs::create_dir_all(&src_dir).unwrap();
    fs::create_dir_all(&dst_dir).unwrap();
    scaffold_synthetic_pbip(&src_dir);
    scaffold_synthetic_pbip(&dst_dir);

    // 1. Add a second visual so we can test visualInteractions & card reference labels & sort
    let report = PbirReport::load(&src_dir.join("Demo.pbip")).unwrap();
    let vis2 = edit::create_visual(
        &report,
        "Executive Summary",
        "slicer",
        VisualPosition { x: 400.0, y: 96.0, z: 2000.0, width: 200.0, height: 80.0, tab_order: Some(1) },
        Some("Filter"),
        Some("Sales"),
        Some("Amount"),
        false,
        None,
    )
    .unwrap();
    let v2 = vis2.created_id.unwrap();

    let report = PbirReport::load(&src_dir.join("Demo.pbip")).unwrap();
    edit::set_interaction(&report, "Executive Summary", &v2, "vis001", "none").unwrap();
    let report = PbirReport::load(&src_dir.join("Demo.pbip")).unwrap();
    let ints = edit::list_interactions(&report, "Executive Summary").unwrap();
    assert_eq!(ints.len(), 1);
    assert_eq!(ints[0].interaction_type, "NoFilter");

    // 2. cardVisual referenceLabelDetail writes BOTH entries (show + detailValue) on same selector
    edit::set_card_reference(
        &report,
        Some("Executive Summary"),
        "vis001",
        "Sales.Net Revenue",
        "ref-1",
        "Sales",
        "Net Revenue",
        true,
        Some(11.0),
        Some(true),
        None,
        None,
    )
    .unwrap();
    let report = PbirReport::load(&src_dir.join("Demo.pbip")).unwrap();
    let card = report.find_visual(Some("Executive Summary"), "vis001").unwrap();
    let rld = card.file.value.pointer("/visual/objects/referenceLabelDetail").and_then(|v| v.as_array()).unwrap();
    assert_eq!(rld.len(), 2);
    assert!(rld[0].pointer("/properties/show").is_some());
    assert!(rld[1].pointer("/properties/detailValue/expr/Measure").is_some());

    // 3. set_sort without displayName + clear_overrides
    edit::set_sort(&report, Some("Executive Summary"), "vis001", "Sales", "Net Revenue", true, true).unwrap();
    edit::set_visual_style(&report, Some("Executive Summary"), "vis001", Some("#FFFFFF"), Some("#373A36"), Some(10.0)).unwrap();
    let report = PbirReport::load(&src_dir.join("Demo.pbip")).unwrap();
    let cleared = edit::clear_overrides(&report, Some("Executive Summary"), Some("vis001"), false, true).unwrap();
    assert!(!cleared.modified_files.is_empty());

    // 4. list_filters + list_bookmarks + delete_bookmark
    let report = PbirReport::load(&src_dir.join("Demo.pbip")).unwrap();
    edit::add_filter(&report, "page", Some("Executive Summary"), None, "Sales", "Amount", false, &["50".into()], true, false, false, false).unwrap();
    let report = PbirReport::load(&src_dir.join("Demo.pbip")).unwrap();
    let flist = edit::list_filters(&report, Some("all"), None, None).unwrap();
    assert_eq!(flist.len(), 1);

    pbip_core::lineage_docs::create_bookmark_switch(&report, "Executive Summary", "vis001", &v2, "Card", "Slicer").unwrap();
    let report = PbirReport::load(&src_dir.join("Demo.pbip")).unwrap();
    let bms = edit::list_bookmarks(&report);
    assert_eq!(bms.len(), 2);
    edit::delete_bookmark(&report, &bms[0].id).unwrap();
    let report = PbirReport::load(&src_dir.join("Demo.pbip")).unwrap();
    assert_eq!(edit::list_bookmarks(&report).len(), 1);

    // 5. Report-only replace_field_refs (swap measure without touching TMDL)
    edit::replace_field_refs(&report, "visual", Some("Executive Summary"), Some("vis001"), "Sales", Some("Net Revenue"), "Sales", Some("Version")).unwrap();
    let report = PbirReport::load(&src_dir.join("Demo.pbip")).unwrap();
    assert_eq!(
        report.find_visual(Some("Executive Summary"), "vis001").unwrap().file.value
            .pointer("/visual/query/queryState/Data/projections/0/queryRef")
            .and_then(|v| v.as_str()),
        Some("Sales.Version")
    );

    // 6. Drillthrough & Tooltip page config
    edit::create_page(&report, "Detail Drill", 1280.0, 720.0, None).unwrap();
    edit::create_page(&report, "Card Tooltip", 1280.0, 720.0, None).unwrap();
    let report = PbirReport::load(&src_dir.join("Demo.pbip")).unwrap();
    edit::set_drillthrough(&report, "Detail Drill", Some("Sales"), Some("Amount"), false, false).unwrap();
    edit::set_tooltip(&report, "Card Tooltip", true, Some(320.0), Some(200.0)).unwrap();
    let report = PbirReport::load(&src_dir.join("Demo.pbip")).unwrap();
    assert_eq!(report.find_page("Detail Drill").unwrap().file.value.pointer("/pageBinding/type").and_then(|v| v.as_str()), Some("Drillthrough"));
    assert_eq!(report.find_page("Card Tooltip").unwrap().file.value.get("type").and_then(|v| v.as_str()), Some("Tooltip"));
    assert_eq!(report.find_page("Card Tooltip").unwrap().width, 320.0);

    // 7. Cross-report copy_page_between_reports (remaps visual IDs + interactions!) + rebind_model
    let dst_report = PbirReport::load(&dst_dir.join("Demo.pbip")).unwrap();
    let copied = edit::copy_page_between_reports(&report, "Executive Summary", &dst_report, Some("Copied Exec")).unwrap();
    let copied_pid = copied.created_id.unwrap();
    let dst_report = PbirReport::load(&dst_dir.join("Demo.pbip")).unwrap();
    let cp = dst_report.find_page("Copied Exec").unwrap();
    assert_eq!(cp.id, copied_pid);
    assert_eq!(cp.visuals.len(), 2);
    let cp_ints = edit::list_interactions(&dst_report, "Copied Exec").unwrap();
    assert_eq!(cp_ints.len(), 1);
    assert_ne!(cp_ints[0].target, "vis001"); // remapped to fresh cloned ID!

    edit::rebind_model(&dst_report, None, Some("Data Source=powerbi://api.powerbi.com/v1.0/myorg/WS;Initial Catalog=Model"), Some("guid-123")).unwrap();
    let dst_report = PbirReport::load(&dst_dir.join("Demo.pbip")).unwrap();
    assert!(dst_report.definition_pbir.as_ref().unwrap().value.pointer("/datasetReference/byConnection/connectionString").is_some());
    edit::rebind_model(&dst_report, Some("../Demo.SemanticModel"), None, None).unwrap();
    let dst_report = PbirReport::load(&dst_dir.join("Demo.pbip")).unwrap();
    assert_eq!(dst_report.definition_pbir.as_ref().unwrap().value.pointer("/datasetReference/byPath/path").and_then(|v| v.as_str()), Some("../Demo.SemanticModel"));
}

#[tokio::test]
async fn images_bookmarks_theme_push_extensions_and_schema_upgrade_flow() {
    let dir = tempfile::tempdir().unwrap();
    scaffold_synthetic_pbip(dir.path());

    // Add a custom theme in RegisteredResources
    let reg_dir = dir.path().join("Demo.Report/StaticResources/RegisteredResources");
    fs::create_dir_all(&reg_dir).unwrap();
    fs::write(reg_dir.join("CustomTheme.json"), r##"{ "name": "Custom", "dataColors": ["#1C1917"] }"##).unwrap();
    fs::write(
        dir.path().join("Demo.Report/definition/report.json"),
        r#"{
  "$schema": "https://developer.microsoft.com/json-schemas/fabric/item/report/definition/report/3.1.0/schema.json",
  "resourcePackages": [{
    "name": "RegisteredResources",
    "type": "RegisteredResources",
    "items": [{ "name": "CustomTheme.json", "path": "CustomTheme.json", "type": "CustomTheme" }]
  }]
}"#,
    )
    .unwrap();

    // 1. Add image + set page wallpaper + remove image
    let logo_src = dir.path().join("logo.svg");
    fs::write(&logo_src, "<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>").unwrap();
    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    edit::add_image(&report, &logo_src, Some("brand_logo.svg")).unwrap();
    assert!(reg_dir.join("brand_logo.svg").exists());
    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    edit::set_page_wallpaper(&report, "Executive Summary", Some("#F3EEE6"), Some(0.0), Some("brand_logo.svg")).unwrap();
    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    assert_eq!(
        report.find_page("Executive Summary").unwrap().file.value
            .pointer("/objects/outspace/0/properties/image/image/url/expr/ResourcePackageItem/ItemName")
            .and_then(|v| v.as_str()),
        Some("brand_logo.svg")
    );
    edit::remove_image(&report, "brand_logo.svg").unwrap();
    assert!(!reg_dir.join("brand_logo.svg").exists());

    // 2. Standalone create_bookmark + update_bookmark
    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    let bm = edit::create_bookmark(&report, "Default View", "Executive Summary", false, true, true, &["vis001".into()]).unwrap();
    let bmid = bm.created_id.unwrap();
    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    assert_eq!(edit::list_bookmarks(&report).len(), 1);
    edit::update_bookmark(&report, &bmid, Some("Reset View"), Some(true), None, Some(false)).unwrap();
    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    assert_eq!(report.bookmarks[0].display_name, "Reset View");
    assert_eq!(report.bookmarks[0].file.value.pointer("/options/suppressActiveSection").and_then(|v| v.as_bool()), Some(true));
    assert!(report.bookmarks[0].file.value.pointer("/options/suppressData").is_none());

    // 3. Theme textClasses font + push_visual_to_theme
    edit::set_visual_style(&report, Some("Executive Summary"), "vis001", Some("#FFFFFF"), Some("#373A36"), Some(10.0)).unwrap();
    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    edit::set_theme_fonts(&report, "title", Some("Segoe UI Semibold"), Some(14.0), Some("#F5E6C8")).unwrap();
    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    let dry = edit::push_visual_to_theme(&report, Some("Executive Summary"), "vis001", true).unwrap();
    assert!(dry.modified_files.is_empty());
    edit::push_visual_to_theme(&report, Some("Executive Summary"), "vis001", false).unwrap();
    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    let theme_val = &report.themes[0].value;
    assert_eq!(theme_val.pointer("/textClasses/title/fontFace").and_then(|v| v.as_str()), Some("Segoe UI Semibold"));
    assert_eq!(theme_val.pointer("/visualStyles/cardVisual/*/border/0/radius").and_then(|v| v.as_f64()), Some(10.0));

    // 4. Thin-report extension measure upsert + delete
    edit::upsert_extension_measure(&report, "Sales", "Local Margin", "DIVIDE([Net Revenue], 100)", Some("0.0%")).unwrap();
    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    assert!(report.report_extension_measures.contains("local margin"));
    edit::delete_extension_measure(&report, "Sales", "Local Margin").unwrap();
    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    assert!(!report.report_extension_measures.contains("local margin"));

    // 5. Bulk schema upgrade (3.1.0 -> 3.3.0, visualContainer 2.11.0 -> 2.13.0)
    let upg_dry = edit::upgrade_schemas(&report, &HashMap::new(), true).unwrap();
    assert!(upg_dry.upgraded.len() >= 2);
    let upg = edit::upgrade_schemas(&report, &HashMap::new(), false).unwrap();
    assert!(upg.upgraded.len() >= 2);
    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    assert_eq!(
        report.report_json.as_ref().unwrap().schema_url.as_deref(),
        Some("https://developer.microsoft.com/json-schemas/fabric/item/report/definition/report/3.3.0/schema.json")
    );
    assert_eq!(
        report.find_visual(Some("Executive Summary"), "vis001").unwrap().file.schema_url.as_deref(),
        Some("https://developer.microsoft.com/json-schemas/fabric/item/report/definition/visualContainer/2.13.0/schema.json")
    );
}

#[test]
fn minimal_diff_preserve_order_release_prefix_and_space_fit() {
    let dir = tempfile::tempdir().unwrap();
    scaffold_synthetic_pbip(dir.path());

    // 1. Overwrite vis001 with explicit non-alphabetical Desktop key order and older $schema (2.5.0)
    let vis_path = dir
        .path()
        .join("Demo.Report/definition/pages/page001/visuals/vis001/visual.json");
    let raw_vis = "{\r\n  \"$schema\": \"https://developer.microsoft.com/json-schemas/fabric/item/report/definition/visualContainer/2.5.0/schema.json\",\r\n  \"name\": \"vis001\",\r\n  \"position\": {\r\n    \"x\": 24,\r\n    \"y\": 96,\r\n    \"z\": 1000,\r\n    \"height\": 140,\r\n    \"width\": 260\r\n  },\r\n  \"visual\": {\r\n    \"visualType\": \"cardVisual\"\r\n  }\r\n}\r\n";
    fs::write(&vis_path, raw_vis).unwrap();

    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    edit::move_resize_visual(&report, Some("Executive Summary"), "vis001", Some(26.0), None, None, None, None).unwrap();
    let after = fs::read_to_string(&vis_path).unwrap();
    // Exact key order preserved, older $schema untouched, no drillFilterOtherVisuals injected, integer 26 (not 26.0)
    assert!(after.contains("/2.5.0/schema.json"), "must not bump $schema: {after}");
    assert!(!after.contains("drillFilterOtherVisuals"), "must not inject drillFilterOtherVisuals: {after}");
    assert!(after.contains("\"x\": 26,"), "whole coord should stay integer: {after}");
    let i_schema = after.find("\"$schema\"").unwrap();
    let i_name = after.find("\"name\"").unwrap();
    let i_pos = after.find("\"position\"").unwrap();
    let i_vis = after.find("\"visual\"").unwrap();
    assert!(i_schema < i_name && i_name < i_pos && i_pos < i_vis, "top-level key order must be preserved");
    let i_z = after.find("\"z\"").unwrap();
    let i_h = after.find("\"height\"").unwrap();
    let i_w = after.find("\"width\"").unwrap();
    assert!(i_z < i_h && i_h < i_w, "position key order must be preserved");

    // 2. bump_release preserves absence of `v` prefix when TMDL Version has no `v`
    let tmdl_path = dir.path().join("Demo.SemanticModel/definition/tables/Sales.tmdl");
    let tmdl_orig = fs::read_to_string(&tmdl_path).unwrap();
    let tmdl_no_v = tmdl_orig.replace("\"v1.0.0\"", "\"1.13\"");
    fs::write(&tmdl_path, tmdl_no_v).unwrap();

    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    let model = TmdlModel::load(report.semantic_model_dir.as_deref().unwrap()).unwrap();
    let rel = edit::bump_release(&report, Some(&model), "1.14", "No v-prefix bump", false).unwrap();
    assert_eq!(rel.version, "1.14");
    let tmdl_after = fs::read_to_string(&tmdl_path).unwrap();
    assert!(tmdl_after.contains("\"1.14\"") && !tmdl_after.contains("\"v1.14\""), "should not inject v prefix: {tmdl_after}");

    // And preserves `v` prefix when TMDL Version already has `v`
    fs::write(&tmdl_path, tmdl_orig.replace("\"v1.0.0\"", "\"v3.44\"")).unwrap();
    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    let model = TmdlModel::load(report.semantic_model_dir.as_deref().unwrap()).unwrap();
    let rel_v = edit::bump_release(&report, Some(&model), "3.45", "Preserve v-prefix", false).unwrap();
    assert_eq!(rel_v.version, "v3.45");
    let tmdl_after_v = fs::read_to_string(&tmdl_path).unwrap();
    assert!(tmdl_after_v.contains("\"v3.45\""), "should preserve existing v prefix: {tmdl_after_v}");

    // 3. space --fit scales visual widths & heights proportionally to fill 1280x720 canvas cleanly
    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    // Add header strip (0,0,1280,64), a second card beside vis001 on row 1, and a table on row 2
    edit::create_visual(
        &report,
        "Executive Summary",
        "textbox",
        VisualPosition { x: 0.0, y: 0.0, z: 5000.0, width: 1280.0, height: 64.0, tab_order: Some(0) },
        None,
        None,
        None,
        false,
        None,
    )
    .unwrap();
    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    let row1_b = edit::create_visual(
        &report,
        "Executive Summary",
        "cardVisual",
        VisualPosition { x: 320.0, y: 96.0, z: 1001.0, width: 260.0, height: 140.0, tab_order: Some(2) },
        Some("Sales"),
        Some("Sales"),
        Some("Net Revenue"),
        true,
        None,
    )
    .unwrap();
    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    let row2 = edit::create_visual(
        &report,
        "Executive Summary",
        "tableEx",
        VisualPosition { x: 24.0, y: 260.0, z: 1002.0, width: 600.0, height: 280.0, tab_order: Some(3) },
        Some("Detail"),
        Some("Sales"),
        Some("Amount"),
        false,
        None,
    )
    .unwrap();

    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    let fit_out = pbip_core::lineage_docs::space_page_visuals(&report, "Executive Summary", 10.0, false, true).unwrap();
    assert!(fit_out.fit);
    assert_eq!(fit_out.overflow_skipped, 0);
    assert!(fit_out.visuals_adjusted >= 3);

    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    let v1 = report.find_visual(Some("Executive Summary"), "vis001").unwrap();
    let v2 = report.find_visual(Some("Executive Summary"), row1_b.created_id.as_deref().unwrap()).unwrap();
    let v3 = report.find_visual(Some("Executive Summary"), row2.created_id.as_deref().unwrap()).unwrap();
    // Row 1 spans x=10 to x+w=1270 with 10px gap
    assert!((v1.position.x - 10.0).abs() < 0.1);
    assert!(((v2.position.x - (v1.position.x + v1.position.width)) - 10.0).abs() < 0.1);
    assert!(((v2.position.x + v2.position.width) - 1270.0).abs() < 0.1);
    // Row 2 spans x=10 to 1270 and bottom edge lands at 710 (720 - 10)
    assert!((v3.position.x - 10.0).abs() < 0.1);
    assert!(((v3.position.x + v3.position.width) - 1270.0).abs() < 0.1);
    assert!(((v3.position.y + v3.position.height) - 710.0).abs() < 0.1);
}

#[test]
fn audit_unused_protects_bidi_bridges_snowflakes_and_rls_while_catching_dead_tables() {
    use pbip_core::graph;

    let dir = tempfile::tempdir().unwrap();
    scaffold_synthetic_pbip(dir.path());
    let model_dir = dir.path().join("Demo.SemanticModel/definition");
    let tables_dir = model_dir.join("tables");
    let roles_dir = model_dir.join("roles");
    fs::create_dir_all(&roles_dir).unwrap();

    // Add slicers binding dim_manager[manager_name] and dim_region[region_name] so both dims are live;
    // Sales (already live via vis001) links to dim_employee (live via measure).
    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    edit::create_visual(
        &report,
        "Executive Summary",
        "slicer",
        VisualPosition { x: 400.0, y: 96.0, z: 1001.0, width: 200.0, height: 80.0, tab_order: Some(1) },
        Some("Manager"),
        Some("dim_manager"),
        Some("manager_name"),
        false,
        None,
    )
    .unwrap();
    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    edit::create_visual(
        &report,
        "Executive Summary",
        "slicer",
        VisualPosition { x: 620.0, y: 96.0, z: 1002.0, width: 200.0, height: 80.0, tab_order: Some(2) },
        Some("Region"),
        Some("dim_region"),
        Some("region_name"),
        false,
        None,
    )
    .unwrap();

    fs::write(
        tables_dir.join("Sales.tmdl"),
        concat!(
            "table Sales\n",
            "\tcolumn Amount\n\t\tdataType: double\n",
            "\tcolumn employee_no\n\t\tdataType: string\n",
            "\tmeasure 'Net Revenue' = SUM(Sales[Amount]) + COUNTROWS(dim_employee)\n",
            "\tpartition Sales = m\n\t\tmode: import\n\t\tsource = #table({}, {})\n",
        ),
    )
    .unwrap();
    fs::write(
        tables_dir.join("dim_employee.tmdl"),
        concat!(
            "table dim_employee\n",
            "\tcolumn employee_no\n\t\tdataType: string\n",
            "\tcolumn manager_employee_no\n\t\tdataType: string\n",
            "\tcolumn branch_id\n\t\tdataType: string\n",
            "\tcolumn ManagerPath = PATH(dim_employee[employee_no], dim_employee[manager_employee_no])\n\t\tdataType: string\n",
            "\tpartition dim_employee = m\n\t\tmode: import\n\t\tsource = #table({}, {})\n",
        ),
    )
    .unwrap();
    fs::write(
        tables_dir.join("dim_manager.tmdl"),
        "table dim_manager\n\tcolumn manager_employee_no\n\t\tdataType: string\n\tcolumn manager_name\n\t\tdataType: string\n\tpartition dim_manager = m\n\t\tmode: import\n\t\tsource = #table({}, {})\n",
    )
    .unwrap();
    // Classic many-side bidirectional bridge table between live dim_manager and live dim_employee
    fs::write(
        tables_dir.join("bridge_employee_subtree.tmdl"),
        "table bridge_employee_subtree\n\tcolumn ancestor_employee_no\n\t\tdataType: string\n\tcolumn descendant_employee_no\n\t\tdataType: string\n\tpartition bridge_employee_subtree = m\n\t\tmode: import\n\t\tsource = #table({}, {})\n",
    )
    .unwrap();
    // Unbound snowflake intermediate table between live dim_region and live dim_employee
    fs::write(
        tables_dir.join("dim_branch.tmdl"),
        "table dim_branch\n\tcolumn branch_id\n\t\tdataType: string\n\tcolumn region_id\n\t\tdataType: string\n\tpartition dim_branch = m\n\t\tmode: import\n\t\tsource = #table({}, {})\n",
    )
    .unwrap();
    fs::write(
        tables_dir.join("dim_region.tmdl"),
        "table dim_region\n\tcolumn region_id\n\t\tdataType: string\n\tcolumn region_name\n\t\tdataType: string\n\tpartition dim_region = m\n\t\tmode: import\n\t\tsource = #table({}, {})\n",
    )
    .unwrap();
    // Disconnected RLS lookup table referenced ONLY by role DAX (never by visuals or measures)
    fs::write(
        tables_dir.join("security_user_identity.tmdl"),
        "table security_user_identity\n\tcolumn upn\n\t\tdataType: string\n\tcolumn employee_no\n\t\tdataType: string\n\tcolumn wami_key\n\t\tdataType: string\n\tpartition security_user_identity = m\n\t\tmode: import\n\t\tsource = #table({}, {})\n",
    )
    .unwrap();
    // Relationship-based dynamic RLS table filtering live dim_region
    fs::write(
        tables_dir.join("rls_region_access.tmdl"),
        "table rls_region_access\n\tcolumn region_id\n\t\tdataType: string\n\tcolumn upn\n\t\tdataType: string\n\tpartition rls_region_access = m\n\t\tmode: import\n\t\tsource = #table({}, {})\n",
    )
    .unwrap();
    // Genuinely dead fact table linked single-direction to two live dims (must stay flagged!)
    fs::write(
        tables_dir.join("dead_fact.tmdl"),
        "table dead_fact\n\tcolumn employee_no\n\t\tdataType: string\n\tcolumn manager_employee_no\n\t\tdataType: string\n\tcolumn cost\n\t\tdataType: double\n\tpartition dead_fact = m\n\t\tmode: import\n\t\tsource = #table({}, {})\n",
    )
    .unwrap();
    // Genuinely dead dangling bidirectional table hanging off a single live table (must stay flagged!)
    fs::write(
        tables_dir.join("dangling_bidi.tmdl"),
        "table dangling_bidi\n\tcolumn employee_no\n\t\tdataType: string\n\tpartition dangling_bidi = m\n\t\tmode: import\n\t\tsource = #table({}, {})\n",
    )
    .unwrap();

    fs::write(
        model_dir.join("relationships.tmdl"),
        concat!(
            "relationship rel_sales_emp\n\tfromColumn: Sales.employee_no\n\ttoColumn: dim_employee.employee_no\n\n",
            "relationship rel_bridge_mgr\n\tfromColumn: bridge_employee_subtree.ancestor_employee_no\n\ttoColumn: dim_manager.manager_employee_no\n\n",
            "relationship rel_bridge_emp\n\tcrossFilteringBehavior: bothDirections\n\tfromColumn: bridge_employee_subtree.descendant_employee_no\n\ttoColumn: dim_employee.employee_no\n\n",
            "relationship rel_emp_branch\n\tfromColumn: dim_employee.branch_id\n\ttoColumn: dim_branch.branch_id\n\n",
            "relationship rel_branch_region\n\tfromColumn: dim_branch.region_id\n\ttoColumn: dim_region.region_id\n\n",
            "relationship rel_rls_region\n\tcrossFilteringBehavior: bothDirections\n\tfromColumn: rls_region_access.region_id\n\ttoColumn: dim_region.region_id\n\n",
            "relationship rel_dead_emp\n\tfromColumn: dead_fact.employee_no\n\ttoColumn: dim_employee.employee_no\n\n",
            "relationship rel_dead_mgr\n\tfromColumn: dead_fact.manager_employee_no\n\ttoColumn: dim_manager.manager_employee_no\n\n",
            "relationship rel_dangling_bidi\n\tcrossFilteringBehavior: bothDirections\n\tfromColumn: dangling_bidi.employee_no\n\ttoColumn: dim_employee.employee_no\n",
        ),
    )
    .unwrap();

    fs::write(
        roles_dir.join("Manager (dynamic).tmdl"),
        concat!(
            "role 'Manager (dynamic)'\n",
            "\tmodelPermission: read\n\n",
            "\ttablePermission dim_employee =\n",
            "\t\t\tVAR _me =\n",
            "\t\t\t    LOOKUPVALUE(\n",
            "\t\t\t        security_user_identity[employee_no],\n",
            "\t\t\t        security_user_identity[upn], LOWER(USERPRINCIPALNAME())\n",
            "\t\t\t    )\n",
            "\t\t\tRETURN NOT ISBLANK(_me) && PATHCONTAINS(dim_employee[ManagerPath], _me)\n\n",
            "\ttablePermission rls_region_access = [upn] = LOWER(USERPRINCIPALNAME())\n",
        ),
    )
    .unwrap();
    // Constant TRUE() full-access gate must NOT rescue dead_fact or dangling_bidi
    fs::write(
        roles_dir.join("HR Full Access.tmdl"),
        concat!(
            "role 'HR Full Access'\n",
            "\tmodelPermission: read\n\n",
            "\ttablePermission dead_fact = TRUE()\n",
            "\ttablePermission dangling_bidi = TRUE()\n",
            "\ttablePermission bridge_employee_subtree = TRUE()\n",
        ),
    )
    .unwrap();

    let report = PbirReport::load(&dir.path().join("Demo.pbip")).unwrap();
    let model = TmdlModel::load(report.semantic_model_dir.as_deref().unwrap()).unwrap();
    assert_eq!(model.roles.len(), 2);

    let audit = graph::audit_unused(&report, &model);
    let unused_tables: Vec<&str> = audit.unused_tables.iter().map(|u| u.table.as_str()).collect();
    assert!(!unused_tables.contains(&"bridge_employee_subtree"), "bridge must stay live: {:?}", unused_tables);
    assert!(!unused_tables.contains(&"dim_branch"), "snowflake dim must stay live: {:?}", unused_tables);
    assert!(!unused_tables.contains(&"security_user_identity"), "RLS lookup table must stay live: {:?}", unused_tables);
    assert!(!unused_tables.contains(&"rls_region_access"), "relationship RLS table must stay live: {:?}", unused_tables);
    assert!(unused_tables.contains(&"dead_fact"), "dead fact must still be flagged: {:?}", unused_tables);
    assert!(unused_tables.contains(&"dangling_bidi"), "dangling single-neighbor bidi must still be flagged: {:?}", unused_tables);

    let unused_cols: Vec<(&str, &str)> = audit
        .unused_columns
        .iter()
        .map(|u| (u.table.as_str(), u.name.as_deref().unwrap_or("")))
        .collect();
    assert!(!unused_cols.contains(&("security_user_identity", "upn")), "RLS-referenced col must be live");
    assert!(!unused_cols.contains(&("security_user_identity", "employee_no")), "RLS-referenced col must be live");
    assert!(!unused_cols.contains(&("dim_employee", "ManagerPath")), "RLS-referenced calc col must be live");
    assert!(!unused_cols.contains(&("dim_employee", "manager_employee_no")), "calc col dependency must be live");
    assert!(!unused_cols.contains(&("rls_region_access", "upn")), "unqualified RLS col must be live");
    assert!(unused_cols.contains(&("security_user_identity", "wami_key")), "truly unused col on RLS table must stay flagged");

    // where_used also surfaces RLS role hits
    let wu = graph::where_used(&report, Some(&model), "security_user_identity[upn]");
    assert!(wu.dax_hits.iter().any(|h| h.layer == "rls_role"), "expected rls_role hit: {:?}", wu);
    let wu_unq = graph::where_used(&report, Some(&model), "rls_region_access[upn]");
    assert!(wu_unq.dax_hits.iter().any(|h| h.layer == "rls_role"), "expected unqualified rls_role hit: {:?}", wu_unq);
}
