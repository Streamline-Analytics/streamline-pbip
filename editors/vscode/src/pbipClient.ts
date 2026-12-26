import { ChildProcessWithoutNullStreams, spawn } from "child_process";
import * as readline from "readline";

interface PendingCall {
  resolve: (val: unknown) => void;
  reject: (err: Error) => void;
  timer: NodeJS.Timeout;
}

/**
 * Crash-isolated stdio JSON-RPC 2.0 client for `streamline-pbip mcp`.
 * Drains stderr continuously (no pipe deadlock), recovers cleanly from init failures,
 * and cleans up all pending timers and listeners on dispose.
 */
export class PbipMcpClient {
  private proc: ChildProcessWithoutNullStreams | null = null;
  private rl: readline.Interface | null = null;
  private nextId = 1;
  private pending = new Map<number, PendingCall>();
  private initPromise: Promise<void> | null = null;

  constructor(
    private readonly binaryPath: string,
    private readonly workspaceRoot: string,
    private readonly logStderr?: (msg: string) => void,
    private readonly clientVersion = "0.2.3"
  ) {}

  private rejectAllPending(reason: string): void {
    for (const [, p] of this.pending) {
      clearTimeout(p.timer);
      p.reject(new Error(reason));
    }
    this.pending.clear();
  }

  private cleanupChild(): void {
    if (this.rl) {
      this.rl.close();
      this.rl = null;
    }
    if (this.proc && !this.proc.killed) {
      this.proc.kill();
    }
    this.proc = null;
    this.initPromise = null;
  }

  private ensureStarted(): Promise<void> {
    if (this.proc && !this.proc.killed && this.initPromise) {
      return this.initPromise;
    }
    this.initPromise = new Promise<void>((resolve, reject) => {
      const child = spawn(
        this.binaryPath,
        ["mcp", "--workspace-root", this.workspaceRoot],
        { stdio: ["pipe", "pipe", "pipe"] }
      );
      this.proc = child;

      // Continuously drain stderr so the 64KB OS pipe buffer can never deadlock the Rust binary
      child.stderr.on("data", (chunk: Buffer) => {
        if (this.logStderr) {
          this.logStderr(chunk.toString("utf8"));
        }
      });

      child.stdin.on("error", (err) => {
        this.logStderr?.(`stdin error: ${err.message}`);
      });

      const rl = readline.createInterface({ input: child.stdout });
      this.rl = rl;
      rl.on("line", (line) => {
        if (!line.trim().startsWith("{")) return;
        try {
          const msg = JSON.parse(line);
          if (typeof msg.id === "number" && this.pending.has(msg.id)) {
            const p = this.pending.get(msg.id)!;
            this.pending.delete(msg.id);
            clearTimeout(p.timer);
            if (msg.error) {
              p.reject(new Error(msg.error.message || "MCP protocol error"));
            } else {
              p.resolve(msg.result);
            }
          }
        } catch {
          // ignore stray lines
        }
      });

      child.on("exit", () => {
        this.cleanupChild();
        this.rejectAllPending("streamline-pbip MCP process exited");
      });

      child.on("error", (err) => {
        this.cleanupChild();
        this.rejectAllPending(err.message);
        reject(err);
      });

      this.rawRpc("initialize", {
        protocolVersion: "2024-11-05",
        capabilities: {},
        clientInfo: { name: "streamline-pbip-vscode", version: this.clientVersion },
      })
        .then(() => {
          child.stdin.write(
            JSON.stringify({ jsonrpc: "2.0", method: "notifications/initialized" }) + "\n"
          );
          resolve();
        })
        .catch((err) => {
          this.cleanupChild();
          this.rejectAllPending(String(err));
          reject(err);
        });
    });
    return this.initPromise;
  }

  private rawRpc(method: string, params: Record<string, unknown>, timeoutMs = 30000): Promise<unknown> {
    return new Promise((resolve, reject) => {
      if (!this.proc || this.proc.killed) {
        return reject(new Error("streamline-pbip process not running"));
      }
      const id = this.nextId++;
      const timer = setTimeout(() => {
        this.pending.delete(id);
        reject(new Error(`streamline-pbip ${method} timed out after ${timeoutMs}ms`));
      }, timeoutMs);
      this.pending.set(id, { resolve, reject, timer });
      const payload = JSON.stringify({ jsonrpc: "2.0", id, method, params }) + "\n";
      this.proc.stdin.write(payload);
    });
  }

  async callTool<T = unknown>(name: string, args: Record<string, unknown>): Promise<T> {
    await this.ensureStarted();
    const res = (await this.rawRpc("tools/call", { name, arguments: args })) as {
      isError?: boolean;
      content?: Array<{ text?: string }>;
    };
    const text = res?.content?.[0]?.text ?? "";
    if (res?.isError) {
      throw new Error(text || `Tool ${name} failed`);
    }
    return JSON.parse(text) as T;
  }

  dispose(): void {
    this.cleanupChild();
    this.rejectAllPending("streamline-pbip client disposed");
  }
}
