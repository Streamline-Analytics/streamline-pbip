import * as crypto from "crypto";
import * as fs from "fs";
import * as path from "path";
import * as vscode from "vscode";
import { PbipMcpClient } from "./pbipClient";

const MAX_SAVED_MOVES = 200;

function escapeHtml(s: string): string {
  return s
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;")
    .replace(/'/g, "&#39;");
}

function isConfinedJsonPath(root: string, relPath: string): string | null {
  try {
    if (!relPath || path.isAbsolute(relPath) || relPath.includes("\0")) return null;
    const rootReal = fs.realpathSync(root);
    const candidate = path.resolve(rootReal, relPath);
    const targetReal = fs.realpathSync(candidate);
    const rel = path.relative(rootReal, targetReal);
    if (!rel || rel.startsWith("..") || path.isAbsolute(rel)) return null;
    if (!targetReal.toLowerCase().endsWith(".json")) return null;
    return targetReal;
  } catch {
    return null;
  }
}

/**
 * Strictly CSP-hardened Webview rendering an interactive SVG PBIR page wireframe.
 * - `localResourceRoots: []`
 * - Nonce-locked `style-src` and `script-src` (no `'unsafe-inline'`)
 * - Parses SVG strictly as `image/svg+xml` via DOMParser with allowlisted tags/attributes (no raw innerHTML)
 * - Canonical realpath confinement on `openFile` and strict validation on `saveMoves`
 */
export function openWireframePanel(
  client: PbipMcpClient,
  reportRoot: string,
  pbipPath: string,
  pageName: string,
  initialSvg: string
): vscode.WebviewPanel {
  const panel = vscode.window.createWebviewPanel(
    "streamlinePbipWireframe",
    `PBIP Wireframe: ${pageName}`,
    vscode.ViewColumn.Beside,
    { enableScripts: true, retainContextWhenHidden: true, localResourceRoots: [] }
  );

  const nonce = crypto.randomBytes(16).toString("hex");
  const csp = `default-src 'none'; style-src 'nonce-${nonce}'; script-src 'nonce-${nonce}';`;

  panel.webview.html = `<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="UTF-8" />
  <meta http-equiv="Content-Security-Policy" content="${csp}" />
  <style nonce="${nonce}">
    body { margin: 0; background: #0B1120; color: #E2E8F0; font-family: ui-sans-serif, system-ui, sans-serif; }
    .toolbar { display: flex; gap: 10px; align-items: center; padding: 8px 12px; background: #111827; border-bottom: 1px solid #1E293B; font-size: 12px; }
    .toolbar button { background: #0EA5E9; color: #0B1120; border: 0; border-radius: 6px; padding: 5px 10px; font-weight: 600; cursor: pointer; }
    .toolbar button.secondary { background: #1E293B; color: #E2E8F0; }
    .stage { padding: 16px; overflow: auto; }
    svg { max-width: 100%; height: auto; display: block; margin: 0 auto; cursor: grab; user-select: none; }
    g[data-visual-id]:hover rect { stroke-width: 3; }
    #status { color: #94A3B8; margin-left: auto; }
  </style>
</head>
<body>
  <div class="toolbar">
    <strong>${escapeHtml(pageName)}</strong>
    <label><input type="checkbox" id="snap" checked /> Snap 8px</label>
    <button id="saveBtn">Save Moved Visuals</button>
    <button class="secondary" id="refreshBtn">Refresh</button>
    <span id="status">Click a visual to open JSON, or drag to reposition</span>
  </div>
  <div class="stage" id="stage"></div>
  <script nonce="${nonce}">
    const vscode = acquireVsCodeApi();
    const stage = document.getElementById('stage');
    const statusEl = document.getElementById('status');
    const snapEl = document.getElementById('snap');
    const pendingMoves = new Map();
    const ALLOWED_TAGS = new Set(['svg', 'defs', 'pattern', 'line', 'rect', 'g', 'text']);

    function mountSafeSvg(rawSvg) {
      if (typeof rawSvg !== 'string') return;
      const doc = new DOMParser().parseFromString(rawSvg, 'image/svg+xml');
      const root = doc.documentElement;
      if (!root || root.tagName.toLowerCase() !== 'svg' || doc.querySelector('parsererror')) {
        statusEl.textContent = 'Invalid SVG payload rejected';
        return;
      }
      const walker = doc.createTreeWalker(root, NodeFilter.SHOW_ELEMENT);
      const toRemove = [];
      let cur = walker.currentNode;
      while (cur) {
        const el = cur;
        if (!ALLOWED_TAGS.has(el.tagName.toLowerCase())) {
          toRemove.push(el);
        } else {
          for (const attr of Array.from(el.attributes)) {
            const n = attr.name.toLowerCase();
            if (n.startsWith('on') || n === 'href' || n === 'xlink:href' || n === 'style') {
              el.removeAttribute(attr.name);
            }
          }
        }
        cur = walker.nextNode();
      }
      for (const bad of toRemove) bad.remove();
      stage.replaceChildren(document.importNode(root, true));
    }

    let dragState = null;

    function getSvgPoint(svg, evt) {
      const ctm = svg.getScreenCTM();
      if (!ctm) return null;
      const pt = svg.createSVGPoint();
      pt.x = evt.clientX;
      pt.y = evt.clientY;
      return pt.matrixTransform(ctm.inverse());
    }

    stage.addEventListener('mousedown', (evt) => {
      const g = evt.target && evt.target.closest ? evt.target.closest('g[data-visual-id]') : null;
      const svg = stage.querySelector('svg');
      if (!g || !svg) return;
      const rect = g.querySelector('rect');
      if (!rect) return;
      const p = getSvgPoint(svg, evt);
      if (!p) return;
      dragState = {
        g,
        svg,
        vid: g.getAttribute('data-visual-id'),
        file: g.getAttribute('data-file'),
        startX: p.x,
        startY: p.y,
        origX: parseFloat(rect.getAttribute('x') || '0'),
        origY: parseFloat(rect.getAttribute('y') || '0'),
        moved: false,
      };
    });

    window.addEventListener('mousemove', (evt) => {
      if (!dragState) return;
      const p = getSvgPoint(dragState.svg, evt);
      if (!p) return;
      const dx = p.x - dragState.startX;
      const dy = p.y - dragState.startY;
      if (Math.abs(dx) > 3 || Math.abs(dy) > 3) dragState.moved = true;
      if (!dragState.moved) return;
      let nx = dragState.origX + dx;
      let ny = dragState.origY + dy;
      if (snapEl.checked) {
        nx = Math.round(nx / 8) * 8;
        ny = Math.round(ny / 8) * 8;
      }
      dragState.g.setAttribute('transform', 'translate(' + (nx - dragState.origX) + ',' + (ny - dragState.origY) + ')');
      pendingMoves.set(dragState.vid, { visual: dragState.vid, x: nx, y: ny });
      statusEl.textContent = 'Moved ' + dragState.vid + ' -> (' + nx.toFixed(0) + ', ' + ny.toFixed(0) + ') [' + pendingMoves.size + ' unsaved]';
    });

    window.addEventListener('mouseup', () => {
      if (!dragState) return;
      if (!dragState.moved && dragState.file) {
        vscode.postMessage({ type: 'openFile', relPath: dragState.file });
      }
      dragState = null;
    });

    document.getElementById('saveBtn').addEventListener('click', () => {
      if (pendingMoves.size === 0) return;
      vscode.postMessage({ type: 'saveMoves', moves: Array.from(pendingMoves.values()) });
    });

    document.getElementById('refreshBtn').addEventListener('click', () => {
      vscode.postMessage({ type: 'refresh' });
    });

    window.addEventListener('message', (evt) => {
      const msg = evt.data;
      if (!msg || typeof msg !== 'object') return;
      if (msg.type === 'setSvg' && typeof msg.svg === 'string') {
        mountSafeSvg(msg.svg);
        if (msg.clearPending) pendingMoves.clear();
        statusEl.textContent = typeof msg.status === 'string' ? msg.status : 'Refreshed';
      }
    });

    vscode.postMessage({ type: 'ready' });
  </script>
</body>
</html>`;

  let disposed = false;
  const msgSub = panel.webview.onDidReceiveMessage(async (msg) => {
    if (disposed || !msg || typeof msg !== "object") return;
    try {
      if (msg.type === "ready") {
        if (!disposed) {
          void panel.webview.postMessage({ type: "setSvg", svg: initialSvg, status: "Click a visual to open JSON, or drag to reposition" });
        }
      } else if (msg.type === "openFile" && typeof msg.relPath === "string") {
        const safeFile = isConfinedJsonPath(reportRoot, msg.relPath);
        if (!safeFile) {
          vscode.window.showWarningMessage("Refused to open file outside PBIP report root.");
          return;
        }
        const doc = await vscode.workspace.openTextDocument(vscode.Uri.file(safeFile));
        await vscode.window.showTextDocument(doc, vscode.ViewColumn.One);
      } else if (msg.type === "saveMoves" && Array.isArray(msg.moves)) {
        const moves = msg.moves.slice(0, MAX_SAVED_MOVES);
        let savedCount = 0;
        for (const m of moves) {
          if (
            !m ||
            typeof m.visual !== "string" ||
            m.visual.length === 0 ||
            typeof m.x !== "number" ||
            !Number.isFinite(m.x) ||
            typeof m.y !== "number" ||
            !Number.isFinite(m.y)
          ) {
            continue;
          }
          await client.callTool("pbip_layout", {
            path: pbipPath,
            operation: "move_resize",
            page: pageName,
            visual: m.visual,
            x: m.x,
            y: m.y,
          });
          savedCount++;
        }
        const refreshed = await client.callTool<{ svg: string }>("pbip_analyze", {
          path: pbipPath,
          operation: "wireframe",
          page: pageName,
          dark_mode: true,
        });
        if (!disposed) {
          void panel.webview.postMessage({
            type: "setSvg",
            svg: refreshed.svg,
            clearPending: true,
            status: `Saved ${savedCount} visual move(s) atomically`,
          });
        }
      } else if (msg.type === "refresh") {
        const refreshed = await client.callTool<{ svg: string }>("pbip_analyze", {
          path: pbipPath,
          operation: "wireframe",
          page: pageName,
          dark_mode: true,
        });
        if (!disposed) {
          void panel.webview.postMessage({ type: "setSvg", svg: refreshed.svg, status: "Refreshed" });
        }
      }
    } catch (err) {
      vscode.window.showErrorMessage(`Streamline PBIP Wireframe: ${String(err)}`);
    }
  });

  panel.onDidDispose(() => {
    disposed = true;
    msgSub.dispose();
  });

  return panel;
}
