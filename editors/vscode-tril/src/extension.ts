import * as fs from "fs";
import * as os from "os";
import * as path from "path";
import * as vscode from "vscode";
import {
  LanguageClient,
  LanguageClientOptions,
  ServerOptions,
  TransportKind,
} from "vscode-languageclient/node";

let client: LanguageClient | undefined;
let outputChannel: vscode.OutputChannel | undefined;

function binName(base: string): string {
  return process.platform === "win32" ? `${base}.exe` : base;
}

function isExecutableFile(p: string): boolean {
  try {
    return fs.statSync(p).isFile();
  } catch {
    return false;
  }
}

function findOnPath(cmd: string): string | undefined {
  const pathEnv = process.env.PATH ?? "";
  const sep = process.platform === "win32" ? ";" : ":";
  const exe = binName(cmd);
  for (const dir of pathEnv.split(sep)) {
    if (!dir) continue;
    const candidate = path.join(dir, exe);
    if (isExecutableFile(candidate)) {
      return candidate;
    }
  }
  return undefined;
}

function resolveBinary(settingKey: string, baseName: string): string | undefined {
  const cfg = vscode.workspace.getConfiguration("tril");
  const explicit = cfg.get<string | null>(settingKey);
  if (explicit && explicit.trim().length > 0) {
    return explicit.trim();
  }

  const exe = binName(baseName);
  const candidates: string[] = [];

  for (const folder of vscode.workspace.workspaceFolders ?? []) {
    candidates.push(path.join(folder.uri.fsPath, "target", "release", exe));
    candidates.push(path.join(folder.uri.fsPath, "target", "debug", exe));
  }

  const activeFile = vscode.window.activeTextEditor?.document.uri.fsPath;
  if (activeFile) {
    let cur = path.dirname(activeFile);
    for (let i = 0; i < 6; i++) {
      candidates.push(path.join(cur, "target", "release", exe));
      candidates.push(path.join(cur, "target", "debug", exe));
      const parent = path.dirname(cur);
      if (parent === cur) break;
      cur = parent;
    }
  }

  candidates.push(path.join(os.homedir(), ".cargo", "bin", exe));

  for (const candidate of candidates) {
    if (isExecutableFile(candidate)) {
      return candidate;
    }
  }
  return findOnPath(baseName);
}

function findProjectDirForActiveFile(): string | undefined {
  const active = vscode.window.activeTextEditor?.document.uri.fsPath;
  if (active) {
    let cur = path.dirname(active);
    while (true) {
      if (fs.existsSync(path.join(cur, "trit.toml"))) {
        return cur;
      }
      const parent = path.dirname(cur);
      if (parent === cur) break;
      cur = parent;
    }
    return path.dirname(active);
  }
  return vscode.workspace.workspaceFolders?.[0]?.uri.fsPath;
}

function runTritSubcommand(subcmd: "check" | "run" | "test"): void {
  const tritBin = resolveBinary("trit.path", "trit") ?? "trit";
  const cwd = findProjectDirForActiveFile();
  const term =
    vscode.window.terminals.find((t) => t.name === "Tril") ??
    vscode.window.createTerminal({ name: "Tril", cwd });
  term.show(true);
  const quoted = tritBin.includes(" ") ? `"${tritBin}"` : tritBin;
  term.sendText(`${quoted} ${subcmd}`);
}

async function startClient(context: vscode.ExtensionContext): Promise<void> {
  const serverPath = resolveBinary("lsp.path", "tril-lsp");
  if (!serverPath) {
    const choice = await vscode.window.showWarningMessage(
      "Could not find `tril-lsp`. Build it with `cargo build --release --bin tril-lsp` or set `tril.lsp.path`.",
      "Open Settings"
    );
    if (choice === "Open Settings") {
      await vscode.commands.executeCommand("workbench.action.openSettings", "tril.lsp.path");
    }
    return;
  }

  const cfg = vscode.workspace.getConfiguration("tril");
  const extraArgs = cfg.get<string[]>("lsp.extraArgs") ?? [];
  const serverOptions: ServerOptions = {
    run: { command: serverPath, args: extraArgs, transport: TransportKind.stdio },
    debug: { command: serverPath, args: extraArgs, transport: TransportKind.stdio },
  };

  outputChannel ??= vscode.window.createOutputChannel("Tril Language Server");
  const clientOptions: LanguageClientOptions = {
    documentSelector: [{ scheme: "file", language: "tril" }],
    synchronize: {
      fileEvents: [
        vscode.workspace.createFileSystemWatcher("**/*.tril"),
        vscode.workspace.createFileSystemWatcher("**/trit.toml"),
      ],
    },
    outputChannel,
  };

  client = new LanguageClient("tril", "Tril Language Server", serverOptions, clientOptions);
  context.subscriptions.push(client);
  await client.start();
  outputChannel.appendLine(`[tril-lsp] started: ${serverPath}`);
}

async function restartClient(context: vscode.ExtensionContext): Promise<void> {
  if (client) {
    await client.stop();
    client = undefined;
  }
  await startClient(context);
}

export async function activate(context: vscode.ExtensionContext): Promise<void> {
  context.subscriptions.push(
    vscode.commands.registerCommand("tril.restartServer", () => restartClient(context)),
    vscode.commands.registerCommand("tril.checkProject", () => runTritSubcommand("check")),
    vscode.commands.registerCommand("tril.runProject", () => runTritSubcommand("run")),
    vscode.commands.registerCommand("tril.testProject", () => runTritSubcommand("test")),
    vscode.workspace.onDidChangeConfiguration((e) => {
      if (e.affectsConfiguration("tril.lsp.path") || e.affectsConfiguration("tril.lsp.extraArgs")) {
        void restartClient(context);
      }
    })
  );

  await startClient(context);
}

export async function deactivate(): Promise<void> {
  if (client) {
    await client.stop();
    client = undefined;
  }
}
