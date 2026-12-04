// SPDX-License-Identifier: MIT OR Apache-2.0

import { spawn } from 'node:child_process';
import { readFileSync, statSync } from 'node:fs';
import { isAbsolute, relative, resolve } from 'node:path';
import * as vscode from 'vscode';
import { hostEnvironment, resolveCli } from './binary.ts';
import { WeftiDebugAdapterDescriptorFactory, WeftiDebugConfigurationProvider } from './debugAdapter.ts';
import { LspController, type LspState } from './lspClient.ts';
import { explainQuery, parseExplainQuery, parseTargetArgument, type ExplainTargetRequest } from './explain.ts';
import { configureArguments } from './pipe.ts';
import { readConfigurePresets } from './presets.ts';
import { binarySettings, primaryFolder, serverSettings } from './settings.ts';

const INSTALL_GUIDE = 'https://github.com/wefti/wefti#quick-start';
const MAX_PRESET_BYTES = 4 * 1024 * 1024;

let controller: LspController | undefined;

export function activate(context: vscode.ExtensionContext): void {
  const output = vscode.window.createOutputChannel('Wefti');
  const debugOutput = vscode.window.createOutputChannel('Wefti Debug');
  const lsp = new LspController(output);
  controller = lsp;

  const status = vscode.window.createStatusBarItem('wefti.status', vscode.StatusBarAlignment.Left, 0);
  status.name = 'Wefti';
  const refreshStatus = () => renderStatus(status, lsp.state);
  refreshStatus();
  status.show();

  const debugFactory = new WeftiDebugAdapterDescriptorFactory(debugOutput);
  const explanationChanged = new vscode.EventEmitter<vscode.Uri>();

  context.subscriptions.push(
    output,
    debugOutput,
    status,
    lsp,
    debugFactory,
    lsp.onDidChangeState((state) => {
      refreshStatus();
      if (state.kind === 'missing') {
        void reportMissingBinary(state.reason);
      }
    }),
    explanationChanged,
    vscode.workspace.registerTextDocumentContentProvider('wefti-explain', {
      onDidChange: explanationChanged.event,
      async provideTextDocumentContent(uri, token) {
        const request = parseExplainQuery(uri.query);
        if (!request) {
          return 'The target explanation link is invalid.';
        }
        const open = vscode.workspace.textDocuments.some(
          (document) => document.languageId === 'cmake' &&
            (document.uri.toString() === request.sourceUri || document.uri.toString(true) === request.sourceUri),
        );
        if (!open) {
          return 'Open the source CMake document and run Explain Target again.';
        }
        return await lsp.explainTarget(request, token) ?? 'The Wefti language server could not provide a target explanation.';
      },
    }),
    vscode.commands.registerCommand('wefti.explain', (argument?: unknown) => showExplanation(argument, explanationChanged)),
    vscode.commands.registerCommand('wefti.restartLsp', () => lsp.restart()),
    vscode.commands.registerCommand('wefti.selectPreset', selectPreset),
    vscode.commands.registerCommand('wefti.syncCompileCommands', () => syncCompileCommands(output)),
    vscode.debug.registerDebugConfigurationProvider('wefti', new WeftiDebugConfigurationProvider()),
    vscode.debug.registerDebugAdapterDescriptorFactory('wefti', debugFactory),
    vscode.debug.onDidTerminateDebugSession((session) => debugFactory.release(session.id)),
    vscode.workspace.onDidChangeConfiguration((event) => {
      if (event.affectsConfiguration('wefti.lspPath') || event.affectsConfiguration('wefti.executablePath')) {
        void lsp.restart();
      } else if (event.affectsConfiguration('wefti')) {
        void lsp.pushSettings();
        refreshStatus();
      }
    }),
    // Workspace binary paths start to apply when the user trusts the workspace.
    vscode.workspace.onDidGrantWorkspaceTrust(() => void lsp.restart()),
  );

  void lsp.restart();
}

export function deactivate(): Thenable<void> | undefined {
  return controller?.stop();
}

async function showExplanation(argument: unknown, changed: vscode.EventEmitter<vscode.Uri>): Promise<void> {
  const editor = vscode.window.activeTextEditor;
  let request: ExplainTargetRequest | undefined;
  if (argument !== undefined) {
    request = parseTargetArgument(argument);
  } else if (editor?.document.languageId === 'cmake' && editor.document.uri.scheme === 'file') {
    const { line, character } = editor.selection.active;
    request = { sourceUri: editor.document.uri.toString(), position: { line, character } };
  }
  if (!request) {
    await vscode.window.showInformationMessage('Open a CMake document and select a target declaration.');
    return;
  }
  const title = 'target' in request ? request.target : 'Target Explanation';
  const uri = vscode.Uri.from({
    scheme: 'wefti-explain',
    authority: encodeURIComponent(title),
    path: `/${title.replaceAll('/', '_')}.md`,
    query: explainQuery(request),
  });
  const open = vscode.workspace.textDocuments.find((document) => document.uri.toString() === uri.toString());
  if (open) {
    changed.fire(uri);
  }
  const document = open ?? await vscode.workspace.openTextDocument(uri);
  await vscode.window.showTextDocument(document, { preview: false });
}

function renderStatus(item: vscode.StatusBarItem, state: LspState): void {
  const preset = serverSettings().configurePreset;
  const label = preset ? `wefti: ${preset}` : 'wefti';
  const failed = state.kind === 'missing' || state.kind === 'failed';
  const icon = failed ? '$(error)' : state.kind === 'running' ? '$(check)' : state.kind === 'starting' ? '$(loading~spin)' : '$(circle-slash)';
  item.text = `${icon} ${label}`;
  item.tooltip = failed ? `${state.reason} Select to restart.` : `Language server ${state.kind}. Select a configure preset.`;
  item.command = failed || state.kind === 'stopped' ? 'wefti.restartLsp' : 'wefti.selectPreset';
  item.backgroundColor = failed ? new vscode.ThemeColor('statusBarItem.errorBackground') : undefined;
}

async function reportMissingBinary(reason: string): Promise<void> {
  const install = 'Install Guide';
  const configure = 'Set Path';
  const retry = 'Retry';
  const command =
    process.platform === 'win32'
      ? 'irm https://raw.githubusercontent.com/wefti/wefti/main/scripts/install.ps1 | iex'
      : 'curl -fsSL https://raw.githubusercontent.com/wefti/wefti/main/scripts/install.sh | bash';
  const choice = await vscode.window.showErrorMessage(`${reason} To install wefti, run: ${command}`, install, configure, retry);
  if (choice === install) {
    await vscode.env.openExternal(vscode.Uri.parse(INSTALL_GUIDE));
  } else if (choice === configure) {
    await vscode.commands.executeCommand('workbench.action.openSettings', 'wefti.lspPath');
  } else if (choice === retry) {
    await vscode.commands.executeCommand('wefti.restartLsp');
  }
}

function isWithinRoot(root: string, target: string): boolean {
  const rel = relative(resolve(root), resolve(target));
  return rel === '' || (!rel.startsWith('..') && !isAbsolute(rel));
}

function readPresetFile(root: string, trusted: boolean, path: string): string | undefined {
  if (!trusted && !isWithinRoot(root, path)) {
    return undefined;
  }
  try {
    const info = statSync(path);
    return info.isFile() && info.size <= MAX_PRESET_BYTES ? readFileSync(path, 'utf8') : undefined;
  } catch {
    return undefined;
  }
}

async function selectPreset(): Promise<void> {
  const folder = primaryFolder();
  if (!folder) {
    await vscode.window.showInformationMessage('Open a folder to select a configure preset.');
    return;
  }
  const trusted = vscode.workspace.isTrusted;
  const { presets, errors } = readConfigurePresets(folder.uri.fsPath, (path) =>
    readPresetFile(folder.uri.fsPath, trusted, path),
  );
  if (errors.length > 0) {
    // Do not wait. The user can still pick a preset from the files that parse.
    void vscode.window.showWarningMessage(errors.join(' '));
  }
  if (presets.length === 0) {
    await vscode.window.showInformationMessage('No configure presets in CMakePresets.json or CMakeUserPresets.json.');
    return;
  }
  const current = serverSettings(folder).configurePreset;
  const items: Array<vscode.QuickPickItem & { preset: string }> = [
    { label: 'No preset', preset: '' },
    ...presets.map((preset) => ({
      label: preset.name,
      ...(preset.displayName && { description: preset.displayName }),
      ...(preset.description && { detail: preset.description }),
      preset: preset.name,
    })),
  ];
  const picked = await vscode.window.showQuickPick(items, {
    title: 'Configure preset',
    placeHolder: current ?? 'No preset',
  });
  if (picked) {
    const target = vscode.workspace.workspaceFile
      ? vscode.ConfigurationTarget.WorkspaceFolder
      : vscode.ConfigurationTarget.Workspace;
    await vscode.workspace
      .getConfiguration('wefti', folder.uri)
      .update('configurePreset', picked.preset || undefined, target);
  }
}

async function syncCompileCommands(output: vscode.OutputChannel): Promise<void> {
  // A configure run executes project code.
  if (!vscode.workspace.isTrusted) {
    await vscode.window.showWarningMessage('Trust this workspace to run configure.');
    return;
  }
  const folder = primaryFolder();
  if (!folder) {
    await vscode.window.showInformationMessage('Open a folder to sync compile_commands.json.');
    return;
  }
  const cli = resolveCli(binarySettings(folder), hostEnvironment());
  if (!cli.found) {
    void reportMissingBinary(cli.reason);
    return;
  }
  await vscode.workspace.saveAll(false);
  const settings = serverSettings(folder);
  const args = [
    ...configureArguments({
      sourceDirectory: folder.uri.fsPath,
      buildDirectory: settings.buildDirectory,
      preset: settings.configurePreset,
    }),
    '-DCMAKE_EXPORT_COMPILE_COMMANDS=ON',
  ];
  output.appendLine(`> ${[cli.command, ...args].join(' ')}`);

  const code = await vscode.window.withProgress(
    { location: vscode.ProgressLocation.Notification, title: 'Wefti: configure', cancellable: true },
    (_progress, token) =>
      new Promise<number | null>((resolve) => {
        const child = spawn(cli.command, args, { cwd: folder.uri.fsPath, stdio: ['ignore', 'pipe', 'pipe'] });
        const cancel = token.onCancellationRequested(() => child.kill());
        child.stdout.on('data', (chunk: Buffer) => output.append(chunk.toString()));
        child.stderr.on('data', (chunk: Buffer) => output.append(chunk.toString()));
        child.on('error', (error) => output.appendLine(error.message));
        child.on('close', (exit) => {
          cancel.dispose();
          resolve(token.isCancellationRequested ? 0 : exit);
        });
      }),
  );
  if (code !== 0) {
    // The command ends now. A notification can stay open for a long time.
    const show = 'Show Output';
    void vscode.window.showErrorMessage('Configure failed. compile_commands.json is not current.', show).then((choice) => {
      if (choice === show) {
        output.show();
      }
    });
  }
}
