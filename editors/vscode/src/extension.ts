import * as fs from "fs";
import * as path from "path";
import * as vscode from "vscode";
import { PbipMcpClient } from "./pbipClient";
import { openWireframePanel } from "./wireframePanel";

interface ValidationDiagnostic {
  code: string;
  severity: "error" | "warning" | "info";
  file: string;
  line?: number;
  json_pointer?: string;
  message: string;
}

interface ValidationReport {
  valid: boolean;
  report_dir: string;
  error_count: number;
  warning_count: number;
  diagnostics: ValidationDiagnostic[];
}

interface UpdateInfo {
  current_version: string;
  latest_version: string;
  update_available: boolean;
  release_url: string;
  published_at: string;
  asset_name: string | null;
  brew_managed: boolean;
  upgrade_command: string;
}

function resolvePbipBinary(extensionPath: string, customGlobalPath?: string): string {
  const trimmed = (customGlobalPath ?? "").trim();
  if (trimmed && trimmed !== "streamline-pbip") {
    return trimmed;
  }

  const exeName = process.platform === "win32" ? "streamline-pbip.exe" : "streamline-pbip";
  const bundled = path.join(extensionPath, "bin", exeName);
  if (fs.existsSync(bundled)) {
    return bundled;
  }

  const devRelease = path.join(extensionPath, "..", "..", "target", "release", exeName);
  if (fs.existsSync(devRelease)) {
    return devRelease;
  }
  const devDebug = path.join(extensionPath, "..", "..", "target", "debug", exeName);
  if (fs.existsSync(devDebug)) {
    return devDebug;
  }
  return exeName;
}

function isWithinDir(root: string, candidate: string): boolean {
  const rel = path.relative(path.resolve(root), path.resolve(candidate));
  return rel === "" || (!rel.startsWith("..") && !path.isAbsolute(rel));
}

function findOwningPbipDir(filePath: string, wsRoot: string): string | null {
  let cur = path.dirname(path.resolve(filePath));
  const resolvedWs = path.resolve(wsRoot);
  for (let i = 0; i < 8; i++) {
    if (!isWithinDir(resolvedWs, cur)) break;
    const base = path.basename(cur);
    if (base.endsWith(".Report") || base.endsWith(".SemanticModel")) {
      const parent = path.dirname(cur);
      return isWithinDir(resolvedWs, parent) ? parent : cur;
    }
    try {
      const entries = fs.readdirSync(cur);
      if (entries.some((e) => e.endsWith(".Report"))) {
        return cur;
      }
    } catch {
      break;
    }
    const parent = path.dirname(cur);
    if (parent === cur) break;
    cur = parent;
  }
  return null;
}

export function activate(context: vscode.ExtensionContext): void {
  // Never spawn local binaries in untrusted workspaces
  if (!vscode.workspace.isTrusted) {
    return;
  }
  const wsFolder = vscode.workspace.workspaceFolders?.[0]?.uri.fsPath;
  if (!wsFolder) return;

  const cfg = vscode.workspace.getConfiguration("streamlinePbip");
  const inspected = cfg.inspect<string>("binaryPath");
  const binaryPath = resolvePbipBinary(context.extensionPath, inspected?.globalValue);
  const extVersion = String(context.extension.packageJSON?.version ?? "0.2.1");

  const output = vscode.window.createOutputChannel("Streamline PBIP");
  const client = new PbipMcpClient(binaryPath, wsFolder, (msg) => output.append(msg), extVersion);
  const diagCollection = vscode.languages.createDiagnosticCollection("streamline-pbip");
  context.subscriptions.push(diagCollection, output, { dispose: () => client.dispose() });

  async function runValidationForPath(targetPath: string): Promise<void> {
    const pbipRoot = findOwningPbipDir(targetPath, wsFolder!) ?? wsFolder!;
    const offline = vscode.workspace
      .getConfiguration("streamlinePbip")
      .get<boolean>("offlineSchemas", false);
    try {
      const report = await client.callTool<ValidationReport>("pbip_validate", {
        path: pbipRoot,
        offline,
      });
      const byFile = new Map<string, vscode.Diagnostic[]>();
      for (const d of report.diagnostics) {
        const abs = path.isAbsolute(d.file) ? d.file : path.resolve(pbipRoot, d.file);
        if (!isWithinDir(pbipRoot, abs)) continue;
        const line = Math.max(0, (d.line ?? 1) - 1);
        const range = new vscode.Range(line, 0, line, 200);
        const sev =
          d.severity === "error"
            ? vscode.DiagnosticSeverity.Error
            : d.severity === "warning"
            ? vscode.DiagnosticSeverity.Warning
            : vscode.DiagnosticSeverity.Information;
        const diag = new vscode.Diagnostic(range, `[${d.code}] ${d.message}`, sev);
        diag.code = d.code;
        diag.source = "streamline-pbip";
        const arr = byFile.get(abs) ?? [];
        arr.push(diag);
        byFile.set(abs, arr);
      }
      // Clear only diagnostics belonging to this pbipRoot so sibling reports stay intact
      diagCollection.forEach((uri) => {
        if (isWithinDir(pbipRoot, uri.fsPath)) {
          diagCollection.delete(uri);
        }
      });
      for (const [file, diags] of byFile) {
        diagCollection.set(vscode.Uri.file(file), diags);
      }
    } catch (err) {
      output.appendLine(`Validation error: ${String(err)}`);
    }
  }

  context.subscriptions.push(
    vscode.workspace.onDidSaveTextDocument((doc) => {
      if (!vscode.workspace.getConfiguration("streamlinePbip").get<boolean>("validateOnSave", true)) {
        return;
      }
      const p = doc.uri.fsPath;
      if (p.endsWith(".tmdl") || p.endsWith(".json") || p.endsWith(".pbip") || p.endsWith(".pbir")) {
        if (findOwningPbipDir(p, wsFolder)) {
          void runValidationForPath(p);
        }
      }
    })
  );

  context.subscriptions.push(
    vscode.languages.registerHoverProvider(
      [{ pattern: "**/*.tmdl" }, { pattern: "**/visual.json" }],
      {
        async provideHover(doc, pos) {
          const pbipRoot = findOwningPbipDir(doc.uri.fsPath, wsFolder);
          if (!pbipRoot) return null;
          const line = doc.lineAt(pos.line).text;
          const match = line.match(/\[([^\]]+)\]|"Property"\s*:\s*"([^"]+)"/);
          const sym = match?.[1] ?? match?.[2];
          if (!sym) return null;
          try {
            const res = await client.callTool<{
              total_hits: number;
              visual_hits: Array<{ location: string }>;
              filter_hits: Array<{ location: string }>;
              dax_hits: Array<{ location: string }>;
            }>("pbip_analyze", {
              path: pbipRoot,
              operation: "where_used",
              query: `[${sym}]`,
            });
            const safeSym = sym.replace(/`/g, "'");
            const md = new vscode.MarkdownString();
            md.isTrusted = false;
            md.appendMarkdown(`**Streamline PBIP — \`[${safeSym}]\`**\n\n`);
            md.appendMarkdown(
              `Used **${res.total_hits}** time(s): ${res.visual_hits.length} visuals, ${res.filter_hits.length} filters, ${res.dax_hits.length} DAX expressions.\n\n`
            );
            for (const h of res.visual_hits.slice(0, 5)) {
              md.appendMarkdown(`- Visual: ${h.location.replace(/[\\`*_{}[\]()#+\-.!]/g, "\\$&")}\n`);
            }
            return new vscode.Hover(md);
          } catch {
            return null;
          }
        },
      }
    )
  );

  context.subscriptions.push(
    vscode.languages.registerCodeActionsProvider(
      { pattern: "**/visual.json" },
      {
        provideCodeActions(doc, _range, ctx) {
          const actions: vscode.CodeAction[] = [];
          for (const d of ctx.diagnostics) {
            if (d.code === "Z_ORDER_OCCLUSION") {
              const fix = new vscode.CodeAction(
                "Streamline PBIP: Lift visual z-index above covering layer",
                vscode.CodeActionKind.QuickFix
              );
              fix.diagnostics = [d];
              fix.command = {
                command: "streamlinePbip.fixZOrder",
                title: "Lift z-index",
                arguments: [doc.uri.fsPath],
              };
              actions.push(fix);
            }
          }
          return actions;
        },
      }
    )
  );

  const safeCmd = (id: string, fn: (...args: any[]) => Promise<void>) =>
    vscode.commands.registerCommand(id, async (...args: any[]) => {
      try {
        await fn(...args);
      } catch (err) {
        vscode.window.showErrorMessage(`Streamline PBIP: ${String(err)}`);
      }
    });

  context.subscriptions.push(
    safeCmd("streamlinePbip.fixZOrder", async (visualFile: string) => {
      if (typeof visualFile !== "string") return;
      const pbipRoot = findOwningPbipDir(visualFile, wsFolder);
      if (!pbipRoot) return;
      const vid = path.basename(path.dirname(visualFile));
      const pageDir = path.dirname(path.dirname(path.dirname(visualFile)));
      const pageId = path.basename(pageDir);
      await client.callTool("pbip_layout", {
        path: pbipRoot,
        operation: "move_resize",
        page: pageId,
        visual: vid,
        z: 9000,
      });
      await runValidationForPath(visualFile);
    }),
    safeCmd("streamlinePbip.validate", async () => {
      const active = vscode.window.activeTextEditor?.document.uri.fsPath ?? wsFolder;
      await runValidationForPath(active);
      vscode.window.showInformationMessage("Streamline PBIP validation updated in Problems panel.");
    }),
    safeCmd("streamlinePbip.wireframe", async () => {
      const active = vscode.window.activeTextEditor?.document.uri.fsPath ?? wsFolder;
      const pbipRoot = findOwningPbipDir(active, wsFolder) ?? wsFolder;
      const overview = await client.callTool<{ pages: Array<{ display_name: string }> }>("pbip_inspect", {
        path: pbipRoot,
      });
      const pick = await vscode.window.showQuickPick(
        overview.pages.map((p) => p.display_name),
        { placeHolder: "Select Power BI page to preview & edit layout" }
      );
      if (!pick) return;
      const wf = await client.callTool<{ svg: string }>("pbip_analyze", {
        path: pbipRoot,
        operation: "wireframe",
        page: pick,
        dark_mode: true,
      });
      openWireframePanel(client, pbipRoot, pbipRoot, pick, wf.svg);
    }),
    safeCmd("streamlinePbip.lineage", async () => {
      const active = vscode.window.activeTextEditor?.document.uri.fsPath ?? wsFolder;
      const pbipRoot = findOwningPbipDir(active, wsFolder) ?? wsFolder;
      const lin = await client.callTool<{ mermaid: string }>("pbip_analyze", {
        path: pbipRoot,
        operation: "lineage",
      });
      const safeMermaid = lin.mermaid.replace(/```/g, "");
      const doc = await vscode.workspace.openTextDocument({
        language: "markdown",
        content: `# PBIP End-to-End Lineage\n\n\`\`\`mermaid\n${safeMermaid}\`\`\`\n`,
      });
      await vscode.window.showTextDocument(doc, vscode.ViewColumn.Beside);
    }),
    safeCmd("streamlinePbip.bpa", async () => {
      const active = vscode.window.activeTextEditor?.document.uri.fsPath ?? wsFolder;
      const pbipRoot = findOwningPbipDir(active, wsFolder) ?? wsFolder;
      const bpa = await client.callTool("pbip_analyze", { path: pbipRoot, operation: "bpa" });
      output.clear();
      output.appendLine(JSON.stringify(bpa, null, 2));
      output.show(true);
    }),
    safeCmd("streamlinePbip.auditUnused", async () => {
      const active = vscode.window.activeTextEditor?.document.uri.fsPath ?? wsFolder;
      const pbipRoot = findOwningPbipDir(active, wsFolder) ?? wsFolder;
      const res = await client.callTool("pbip_analyze", { path: pbipRoot, operation: "audit_unused" });
      output.clear();
      output.appendLine(JSON.stringify(res, null, 2));
      output.show(true);
    }),
    safeCmd("streamlinePbip.directLake", async () => {
      const active = vscode.window.activeTextEditor?.document.uri.fsPath ?? wsFolder;
      const pbipRoot = findOwningPbipDir(active, wsFolder) ?? wsFolder;
      const res = await client.callTool("pbip_enterprise", { path: pbipRoot, operation: "direct_lake" });
      output.clear();
      output.appendLine(JSON.stringify(res, null, 2));
      output.show(true);
    }),
    safeCmd("streamlinePbip.copyMcpConfig", async () => {
      const snippet = JSON.stringify(
        {
          mcpServers: {
            "streamline-pbip": {
              command: binaryPath,
              args: ["mcp"],
            },
          },
        },
        null,
        2
      );
      await vscode.env.clipboard.writeText(snippet);
      vscode.window.showInformationMessage(
        "Copied Streamline PBIP MCP server config to clipboard (paste into Cursor / Claude Code MCP settings)."
      );
    }),
    safeCmd("streamlinePbip.checkUpdates", async () => {
      await runUpdateCheck(false);
    })
  );

  const UPDATE_LAST_CHECK_KEY = "streamlinePbip.lastUpdateCheckMs.v1";
  async function runUpdateCheck(silent: boolean): Promise<void> {
    try {
      const info = await client.callTool<UpdateInfo>("pbip_enterprise", {
        operation: "check_update",
        force: !silent,
      });
      await context.globalState.update(UPDATE_LAST_CHECK_KEY, Date.now());
      if (info.update_available) {
        const pick = await vscode.window.showInformationMessage(
          `Streamline PBIP v${info.latest_version} is available (installed: v${info.current_version}).`,
          "Open Release",
          "Copy Upgrade Command"
        );
        if (pick === "Open Release") {
          await vscode.env.openExternal(vscode.Uri.parse(info.release_url));
        } else if (pick === "Copy Upgrade Command") {
          await vscode.env.clipboard.writeText(info.upgrade_command);
          vscode.window.showInformationMessage(`Copied: ${info.upgrade_command}`);
        }
      } else if (!silent) {
        vscode.window.showInformationMessage(
          `Streamline PBIP v${info.current_version} is up to date (latest: v${info.latest_version}).`
        );
      }
    } catch (err) {
      if (!silent) {
        vscode.window.showWarningMessage(`Streamline PBIP update check failed: ${String(err)}`);
      }
    }
  }

  const checkOnStartup = vscode.workspace
    .getConfiguration("streamlinePbip")
    .get<boolean>("checkUpdatesOnStartup", true);
  const lastCheck = Number(context.globalState.get(UPDATE_LAST_CHECK_KEY, 0));
  if (checkOnStartup && Date.now() - lastCheck > 12 * 60 * 60 * 1000) {
    setTimeout(() => {
      void runUpdateCheck(true);
    }, 8000);
  }
}

export function deactivate(): void {}
