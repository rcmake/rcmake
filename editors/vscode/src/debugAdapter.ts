// SPDX-License-Identifier: MIT OR Apache-2.0
// Start `rcmake --debugger` and connect VS Code to its pipe. `rcmake` is the debug adapter.

import { type ChildProcess, spawn } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import { rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import * as vscode from 'vscode';
import { hostEnvironment, resolveCli } from './binary.ts';
import { createDebuggerPipePath, debuggerInvocation, parseLaunch, waitForDebuggerReady } from './pipe.ts';
import { binarySettings, primaryFolder, serverSettings } from './settings.ts';

const READY_TIMEOUT_MS = 15_000;
// After the session ends, `rcmake` gets this time to finish its writes and exit.
const EXIT_GRACE_MS = 2_000;

interface Debuggee {
  readonly child: ChildProcess;
  readonly pipePath: string;
  graceTimer?: ReturnType<typeof setTimeout> | undefined;
}

function parse(config: vscode.DebugConfiguration, folder: vscode.WorkspaceFolder | undefined) {
  const settings = serverSettings(folder);
  return parseLaunch(config, {
    sourceDirectory: folder?.uri.fsPath ?? '',
    buildDirectory: settings.buildDirectory,
    preset: settings.configurePreset,
  });
}

export class RcmakeDebugConfigurationProvider implements vscode.DebugConfigurationProvider {
  resolveDebugConfiguration(
    _folder: vscode.WorkspaceFolder | undefined,
    config: vscode.DebugConfiguration,
  ): vscode.DebugConfiguration {
    // F5 without a `launch.json` gives an empty configuration.
    if (!config.type && !config.request && !config.name) {
      return { type: 'rcmake', request: 'launch', name: 'Debug CMake configure', mode: 'configure' };
    }
    return config;
  }

  async resolveDebugConfigurationWithSubstitutedVariables(
    folder: vscode.WorkspaceFolder | undefined,
    config: vscode.DebugConfiguration,
  ): Promise<vscode.DebugConfiguration | undefined> {
    if (!vscode.workspace.isTrusted) {
      void vscode.window.showWarningMessage('Trust this workspace to debug CMake runs.');
      return undefined;
    }
    const parsed = parse(config, folder ?? primaryFolder());
    if (parsed.ok) {
      return config;
    }
    void vscode.window.showErrorMessage(`Rcmake debug configuration: ${parsed.error}`);
    return undefined;
  }
}

export class RcmakeDebugAdapterDescriptorFactory
  implements vscode.DebugAdapterDescriptorFactory, vscode.Disposable
{
  private readonly sessions = new Map<string, Debuggee>();
  private readonly output: vscode.OutputChannel;

  constructor(output: vscode.OutputChannel) {
    this.output = output;
  }

  async createDebugAdapterDescriptor(session: vscode.DebugSession): Promise<vscode.DebugAdapterDescriptor> {
    if (!vscode.workspace.isTrusted) {
      throw new Error('Trust this workspace to debug CMake runs.');
    }
    const folder = session.workspaceFolder ?? primaryFolder();
    const parsed = parse(session.configuration, folder);
    if (!parsed.ok) {
      throw new Error(parsed.error);
    }
    const cli = resolveCli(binarySettings(folder), hostEnvironment());
    if (!cli.found) {
      throw new Error(cli.reason);
    }

    const pipePath = createDebuggerPipePath({
      platform: process.platform,
      tmpDir: tmpdir(),
      pid: process.pid,
      token: randomBytes(8).toString('hex'),
    });
    const { args, cwd } = debuggerInvocation(parsed.launch, pipePath);
    this.output.appendLine(`> ${[cli.command, ...args].join(' ')}`);
    this.output.show(true);

    const child = spawn(cli.command, args, {
      cwd,
      env: { ...process.env, ...parsed.launch.env },
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    this.sessions.set(session.id, { child, pipePath });
    const ready = waitForDebuggerReady(child, READY_TIMEOUT_MS);
    child.stdout.on('data', (chunk: Buffer) => this.output.append(chunk.toString()));
    child.stderr.on('data', (chunk: Buffer) => this.output.append(chunk.toString()));
    child.on('error', (error) => this.output.appendLine(error.message));

    try {
      await ready;
    } catch (error) {
      this.release(session.id, 0);
      throw error;
    }
    return new vscode.DebugAdapterNamedPipeServer(pipePath);
  }

  /** Stop the process of a session and remove its socket file. Safe to call repeatedly. */
  release(sessionId: string, graceMs = EXIT_GRACE_MS): void {
    const debuggee = this.sessions.get(sessionId);
    if (!debuggee) {
      return;
    }
    const { child, pipePath } = debuggee;
    const removeSocket = () => {
      if (process.platform !== 'win32') {
        try {
          rmSync(pipePath, { force: true });
        } catch {
          // Best-effort cleanup of the temporary socket path.
        }
      }
    };
    const finish = () => {
      if (debuggee.graceTimer) {
        clearTimeout(debuggee.graceTimer);
        debuggee.graceTimer = undefined;
      }
      if (this.sessions.get(sessionId) === debuggee) {
        this.sessions.delete(sessionId);
      }
      removeSocket();
    };
    if (child.exitCode !== null || child.signalCode !== null) {
      finish();
      return;
    }
    const kill = () => {
      try {
        child.kill('SIGKILL');
      } catch {
        // Process already exited.
      }
      finish();
    };
    if (graceMs === 0) {
      kill();
      return;
    }
    if (debuggee.graceTimer) {
      return;
    }
    debuggee.graceTimer = setTimeout(kill, graceMs);
    child.once('exit', finish);
  }

  dispose(): void {
    for (const sessionId of [...this.sessions.keys()]) {
      this.release(sessionId, 0);
    }
  }
}
