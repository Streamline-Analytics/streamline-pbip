use crate::lint::Diagnostic;
use crate::pbir::{PageInfo, VisualInfo};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;

/// Strictly XML 1.0 escape any untrusted string before embedding into SVG (XSS-safe).
pub fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            '\u{FFFE}' | '\u{FFFF}' => {}
            c if c.is_control() && c != '\n' && c != '\t' => {}
            c => out.push(c),
        }
    }
    out
}

fn finite_clamp(v: f64, min: f64, max: f64, default: f64) -> f64 {
    if v.is_finite() {
        v.clamp(min, max)
    } else {
        default
    }
}

/// Resolve canvas-absolute `(x, y)` coordinates by summing ancestor `visualGroup` offsets (cycle-safe).
fn resolve_canvas_xy(vis: &VisualInfo, by_id: &HashMap<&str, &VisualInfo>) -> (f64, f64) {
    let mut x = finite_clamp(vis.position.x, -10_000.0, 100_000.0, 0.0);
    let mut y = finite_clamp(vis.position.y, -10_000.0, 100_000.0, 0.0);
    let mut cur_parent = vis.parent_group_name.as_deref();
    let mut seen = HashSet::new();
    seen.insert(vis.id.as_str());
    while let Some(pid) = cur_parent {
        if !seen.insert(pid) {
            break;
        }
        let Some(pvis) = by_id.get(pid) else {
            break;
        };
        x += finite_clamp(pvis.position.x, -10_000.0, 100_000.0, 0.0);
        y += finite_clamp(pvis.position.y, -10_000.0, 100_000.0, 0.0);
        cur_parent = pvis.parent_group_name.as_deref();
    }
    (
        finite_clamp(x, -10_000.0, 100_000.0, 0.0),
        finite_clamp(y, -10_000.0, 100_000.0, 0.0),
    )
}

fn color_for_visual_type(vtype: &str) -> (&'static str, &'static str) {
    match vtype {
        "cardVisual" | "kpi" | "card" => ("#0EA5E9", "#082F49"),
        "pivotTable" | "tableEx" => ("#8B5CF6", "#2E1065"),
        "slicer" | "advancedSlicerVisual" => ("#10B981", "#064E3B"),
        "clusteredBarChart" | "clusteredColumnChart" | "lineChart" | "lineClusteredColumnComboChart"
        | "barChart" | "areaChart" => ("#3B82F6", "#172554"),
        "textbox" => ("#94A3B8", "#1E293B"),
        "shape" | "basicShape" => ("#475569", "#0F172A"),
        "actionButton" | "pageNavigator" | "bookmarkNavigator" => ("#F59E0B", "#451A03"),
        _ => ("#64748B", "#1E293B"),
    }
}

/// Render a crisp, strictly XML-escaped SVG wireframe of a PBIR report page (<5 ms, zero Desktop).
/// Resolves grouped visual coordinates and expands viewBox automatically if off-canvas visuals exist.
pub fn render_page_svg(page: &PageInfo, diagnostics: &[Diagnostic], dark_mode: bool) -> String {
    let page_w = finite_clamp(page.width, 320.0, 16_000.0, 1280.0);
    let page_h = finite_clamp(page.height, 180.0, 16_000.0, 720.0);
    let bg = if dark_mode { "#0B1120" } else { "#F8FAFC" };
    let text_fg = if dark_mode { "#F1F5F9" } else { "#0F172A" };
    let muted_fg = if dark_mode { "#94A3B8" } else { "#475569" };

    let flagged_files: HashSet<&str> = diagnostics
        .iter()
        .filter(|d| matches!(d.code.as_str(), "Z_ORDER_OCCLUSION" | "OFF_CANVAS" | "FIELD_NOT_FOUND"))
        .map(|d| d.file.as_str())
        .collect();

    let by_id: HashMap<&str, &VisualInfo> = page.visuals.iter().map(|v| (v.id.as_str(), v)).collect();
    let mut visuals: Vec<&VisualInfo> = page
        .visuals
        .iter()
        .filter(|v| !v.is_group && !v.is_hidden)
        .collect();
    visuals.sort_by(|a, b| {
        finite_clamp(a.position.z, -1e6, 1e6, 0.0)
            .total_cmp(&finite_clamp(b.position.z, -1e6, 1e6, 0.0))
            .then_with(|| a.id.cmp(&b.id))
    });

    // Compute viewBox bounds so off-canvas visuals remain visible alongside the page border
    let mut min_x = 0.0f64;
    let mut min_y = 0.0f64;
    let mut max_x = page_w;
    let mut max_y = page_h;
    let resolved: Vec<(&VisualInfo, f64, f64, f64, f64)> = visuals
        .into_iter()
        .map(|v| {
            let (vx, vy) = resolve_canvas_xy(v, &by_id);
            let vw = finite_clamp(v.position.width, 4.0, 16_000.0, 40.0);
            let vh = finite_clamp(v.position.height, 4.0, 16_000.0, 40.0);
            min_x = min_x.min(vx);
            min_y = min_y.min(vy);
            max_x = max_x.max(vx + vw);
            max_y = max_y.max(vy + vh);
            (v, vx, vy, vw, vh)
        })
        .collect();
    let vb_w = (max_x - min_x).max(page_w);
    let vb_h = (max_y - min_y).max(page_h);

    let mut svg = String::with_capacity(8192);
    let _ = writeln!(
        svg,
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="{min_x:.0} {min_y:.0} {vb_w:.0} {vb_h:.0}" width="{vb_w:.0}" height="{vb_h:.0}" role="img" aria-label="Wireframe: {}">"##,
        xml_escape(&page.display_name)
    );
    let _ = writeln!(
        svg,
        r##"  <defs><pattern id="errHatch" width="8" height="8" patternTransform="rotate(45)" patternUnits="userSpaceOnUse"><line x1="0" y1="0" x2="0" y2="8" stroke="#EF4444" stroke-width="2" stroke-opacity="0.35"/></pattern></defs>"##
    );
    let _ = writeln!(
        svg,
        r##"  <rect x="0" y="0" width="{page_w:.0}" height="{page_h:.0}" fill="{bg}" stroke="#334155" stroke-width="2"/>"##
    );

    for (v, vx, vy, vw, vh) in resolved {
        let is_flagged = flagged_files.contains(v.file.rel_path.as_str());
        let (stroke, fill_dark) = if is_flagged {
            ("#EF4444", "#450A0A")
        } else {
            color_for_visual_type(&v.visual_type)
        };
        let fill = if dark_mode { fill_dark } else { "#FFFFFF" };
        let fill_op = if matches!(v.visual_type.as_str(), "shape" | "basicShape") {
            "0.25"
        } else {
            "0.85"
        };

        let _ = writeln!(
            svg,
            r##"  <g data-visual-id="{}" data-visual-type="{}" data-file="{}">"##,
            xml_escape(&v.id),
            xml_escape(&v.visual_type),
            xml_escape(&v.file.rel_path)
        );
        let _ = writeln!(
            svg,
            r##"    <rect x="{vx:.1}" y="{vy:.1}" width="{vw:.1}" height="{vh:.1}" rx="4" fill="{fill}" fill-opacity="{fill_op}" stroke="{stroke}" stroke-width="{}"/>"##,
            if is_flagged { "2.5" } else { "1.5" }
        );
        if is_flagged {
            let _ = writeln!(
                svg,
                r##"    <rect x="{vx:.1}" y="{vy:.1}" width="{vw:.1}" height="{vh:.1}" rx="4" fill="url(#errHatch)"/>"##
            );
        }
        if vw >= 50.0 && vh >= 24.0 {
            let label = v
                .title
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(&v.visual_type);
            let short_label: String = label.chars().take(((vw / 7.5) as usize).clamp(8, 48)).collect();
            let _ = writeln!(
                svg,
                r##"    <text x="{:.1}" y="{:.1}" fill="{text_fg}" font-family="ui-sans-serif, system-ui, sans-serif" font-size="11" font-weight="600">{}</text>"##,
                vx + 8.0,
                vy + 16.0,
                xml_escape(&short_label)
            );
            if vh >= 42.0 {
                let z = finite_clamp(v.position.z, -1e6, 1e6, 0.0);
                let meta = format!("{} · z={z:.0}", v.visual_type);
                let _ = writeln!(
                    svg,
                    r##"    <text x="{:.1}" y="{:.1}" fill="{muted_fg}" font-family="ui-monospace, monospace" font-size="9.5">{}</text>"##,
                    vx + 8.0,
                    vy + 30.0,
                    xml_escape(&meta)
                );
            }
            if vh >= 58.0 && !v.field_refs.is_empty() {
                let mut fnames: Vec<String> = v
                    .field_refs
                    .iter()
                    .map(|r| format!("{}[{}]", r.entity, r.property))
                    .collect();
                fnames.sort();
                fnames.dedup();
                let preview: String = fnames.into_iter().take(2).collect::<Vec<_>>().join(", ");
                let short_f: String = preview.chars().take(((vw / 6.5) as usize).clamp(10, 56)).collect();
                let _ = writeln!(
                    svg,
                    r##"    <text x="{:.1}" y="{:.1}" fill="{stroke}" font-family="ui-monospace, monospace" font-size="9">{}</text>"##,
                    vx + 8.0,
                    vy + 44.0,
                    xml_escape(&short_f)
                );
            }
        }
        let _ = writeln!(svg, "  </g>");
    }

    let _ = writeln!(svg, "</svg>");
    svg
}

/// Deterministic overlaid before/after SVG layout diff for PR reviews.
pub fn render_diff_svg(before: &PageInfo, after: &PageInfo) -> String {
    let w = finite_clamp(after.width.max(before.width), 320.0, 16_000.0, 1280.0);
    let h = finite_clamp(after.height.max(before.height), 180.0, 16_000.0, 720.0);

    let before_all: HashMap<&str, &VisualInfo> = before.visuals.iter().map(|v| (v.id.as_str(), v)).collect();
    let after_all: HashMap<&str, &VisualInfo> = after.visuals.iter().map(|v| (v.id.as_str(), v)).collect();

    let before_map: BTreeMap<&str, &VisualInfo> = before
        .visuals
        .iter()
        .filter(|v| !v.is_group && !v.is_hidden)
        .map(|v| (v.id.as_str(), v))
        .collect();
    let after_map: BTreeMap<&str, &VisualInfo> = after
        .visuals
        .iter()
        .filter(|v| !v.is_group && !v.is_hidden)
        .map(|v| (v.id.as_str(), v))
        .collect();

    let mut svg = String::with_capacity(8192);
    let _ = writeln!(
        svg,
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {w:.0} {h:.0}" width="{w:.0}" height="{h:.0}" role="img" aria-label="Layout Diff: {}">"##,
        xml_escape(&after.display_name)
    );
    let _ = writeln!(
        svg,
        r##"  <rect x="0" y="0" width="{w:.0}" height="{h:.0}" fill="#0B1120" stroke="#334155" stroke-width="2"/>"##
    );

    for (id, bv) in &before_map {
        if !after_map.contains_key(id) {
            let (bx, by) = resolve_canvas_xy(bv, &before_all);
            let bw = finite_clamp(bv.position.width, 4.0, 16_000.0, 40.0);
            let bh = finite_clamp(bv.position.height, 4.0, 16_000.0, 40.0);
            let label: String = bv
                .title
                .as_deref()
                .unwrap_or(&bv.visual_type)
                .chars()
                .take(40)
                .collect();
            let _ = writeln!(
                svg,
                r##"  <rect x="{bx:.1}" y="{by:.1}" width="{bw:.1}" height="{bh:.1}" rx="4" fill="#EF4444" fill-opacity="0.18" stroke="#EF4444" stroke-width="2" stroke-dasharray="6,4"/>"##
            );
            let _ = writeln!(
                svg,
                r##"  <text x="{:.1}" y="{:.1}" fill="#FCA5A5" font-family="ui-sans-serif, sans-serif" font-size="10">- {}</text>"##,
                bx + 6.0,
                by + 15.0,
                xml_escape(&label)
            );
        }
    }

    for (id, av) in &after_map {
        let (ax, ay) = resolve_canvas_xy(av, &after_all);
        let aw = finite_clamp(av.position.width, 4.0, 16_000.0, 40.0);
        let ah = finite_clamp(av.position.height, 4.0, 16_000.0, 40.0);
        let label: String = av
            .title
            .as_deref()
            .unwrap_or(&av.visual_type)
            .chars()
            .take(40)
            .collect();
        match before_map.get(id) {
            None => {
                let _ = writeln!(
                    svg,
                    r##"  <rect x="{ax:.1}" y="{ay:.1}" width="{aw:.1}" height="{ah:.1}" rx="4" fill="#10B981" fill-opacity="0.22" stroke="#10B981" stroke-width="2"/>"##
                );
                let _ = writeln!(
                    svg,
                    r##"  <text x="{:.1}" y="{:.1}" fill="#6EE7B7" font-family="ui-sans-serif, sans-serif" font-size="10">+ {}</text>"##,
                    ax + 6.0,
                    ay + 15.0,
                    xml_escape(&label)
                );
            }
            Some(bv) => {
                let (bx, by) = resolve_canvas_xy(bv, &before_all);
                let bw = finite_clamp(bv.position.width, 4.0, 16_000.0, 40.0);
                let bh = finite_clamp(bv.position.height, 4.0, 16_000.0, 40.0);
                let moved = (ax - bx).abs() > 0.5
                    || (ay - by).abs() > 0.5
                    || (aw - bw).abs() > 0.5
                    || (ah - bh).abs() > 0.5;
                if moved {
                    let _ = writeln!(
                        svg,
                        r##"  <rect x="{bx:.1}" y="{by:.1}" width="{bw:.1}" height="{bh:.1}" rx="4" fill="none" stroke="#F59E0B" stroke-opacity="0.5" stroke-width="1.5" stroke-dasharray="4,3"/>"##
                    );
                    let _ = writeln!(
                        svg,
                        r##"  <rect x="{ax:.1}" y="{ay:.1}" width="{aw:.1}" height="{ah:.1}" rx="4" fill="#F59E0B" fill-opacity="0.20" stroke="#F59E0B" stroke-width="2"/>"##
                    );
                    let _ = writeln!(
                        svg,
                        r##"  <line x1="{:.1}" y1="{:.1}" x2="{:.1}" y2="{:.1}" stroke="#FBBF24" stroke-width="1.5"/>"##,
                        bx + bw / 2.0,
                        by + bh / 2.0,
                        ax + aw / 2.0,
                        ay + ah / 2.0
                    );
                } else {
                    let _ = writeln!(
                        svg,
                        r##"  <rect x="{ax:.1}" y="{ay:.1}" width="{aw:.1}" height="{ah:.1}" rx="4" fill="#1E293B" fill-opacity="0.35" stroke="#475569" stroke-width="1"/>"##
                    );
                }
            }
        }
    }

    let _ = writeln!(svg, "</svg>");
    svg
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xml_escape_prevents_svg_xss() {
        let payload = r#"<script>alert("xss")</script>'&"#;
        let escaped = xml_escape(payload);
        assert!(!escaped.contains('<'));
        assert!(!escaped.contains('>'));
        assert!(escaped.contains("&lt;script&gt;"));
        assert!(escaped.contains("&quot;xss&quot;"));
        assert!(escaped.contains("&#39;&amp;"));
    }
}
