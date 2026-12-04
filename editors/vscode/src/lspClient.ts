// SPDX-License-Identifier: MIT OR Apache-2.0
// Thin client that runs `wefti-lsp` over standard input and output.

import { posix, win32 } from 'node:path';
import * as vscode from 'vscode';
import {
  DidChangeConfigurationNotification,
  LanguageClient,
  type LanguageClientOptions,
  type ServerOptions,
  State,
} from 'vscode-languageclient/node';
import { hostEnvironment, resolveLsp } from './binary.ts';
import type { ExplainTargetRequest } from './explain.ts';
import { binarySettings, serverSettings } from './settings.ts';

export type LspState =
  | { readonly kind: 'stopped' }
  | { readonly kind: 'starting' }
  | { readonly kind: 'running' }
  | { readonly kind: 'missing'; readonly reason: string }
  | { readonly kind: 'failed'; readonly reason: string };

export class LspController {
  private client: LanguageClient | undefined;
  private queue: Promise<void> = Promise.resolve();
  private readonly changed = new vscode.EventEmitter<LspState>();
  readonly onDidChangeState = this.changed.event;
  state: LspState = { kind: 'stopped' };
  private readonly output: vscode.OutputChannel;

  constructor(output: vscode.OutputChannel) {
    this.output = output;
  }

  /** Stop the current server, if there is one, and start a new one. */
  restart(): Promise<void> {
    return this.enqueue(async () => {
      await this.shutdown();
      await this.launch();
    });
  }

  stop(): Promise<void> {
    return this.enqueue(() => this.shutdown());
  }

  dispose(): void {
    void this.stop();
    this.changed.dispose();
  }

  /** Send the current settings to a running server. */
  async pushSettings(): Promise<void> {
    if (this.client?.isRunning()) {
      await this.client.sendNotification(DidChangeConfigurationNotification.type, { settings: serverSettings() });
    }
  }

  /** Read the explanation from the running language server. */
  async explainTarget(request: ExplainTargetRequest, token: vscode.CancellationToken): Promise<string | undefined> {
    const client = this.client;
    if (!client?.isRunning() || token.isCancellationRequested) {
      return undefined;
    }
    try {
      const result: unknown = await client.sendRequest('wefti/explainTarget', request, token);
      if (this.client === client && client.isRunning() && !token.isCancellationRequested && typeof result === 'string') {
        return result;
      }
    } catch {
      // The server can stop while the request is in progress.
    }
    return undefined;
  }

  // Starts and stops run one at a time, so two quick requests cannot leave two servers.
  private enqueue(task: () => Promise<void>): Promise<void> {
    this.queue = this.queue.then(task).catch((error: unknown) => {
      this.set({ kind: 'failed', reason: error instanceof Error ? error.message : String(error) });
    });
    return this.queue;
  }

  private set(state: LspState): void {
    this.state = state;
    this.changed.fire(state);
  }

  private async launch(): Promise<void> {
    const resolution = resolveLsp(binarySettings(), hostEnvironment());
    if (!resolution.found) {
      this.output.appendLine(resolution.reason);
      this.set({ kind: 'missing', reason: resolution.reason });
      return;
    }
    this.set({ kind: 'starting' });
    this.output.appendLine(`Starting ${[resolution.command, ...resolution.args].join(' ')}`);

    // `wefti lsp` reads an `lsp` directory in the working directory as a source tree.
    // The directory of the binary has no such directory.
    const paths = process.platform === 'win32' ? win32 : posix;
    const serverOptions: ServerOptions = {
      command: resolution.command,
      args: [...resolution.args],
      options: { cwd: paths.dirname(resolution.command) },
    };
    const clientOptions: LanguageClientOptions = {
      documentSelector: [
        { scheme: 'file', language: 'cmake' },
        { scheme: 'file', pattern: '**/{CMakePresets,CMakeUserPresets}.json' },
      ],
      // The server then registers its formatter for CMake files only, not for the JSON presets files.
      initializationOptions: () => ({ ...serverSettings(), listfileFormattingOnly: true }),
      outputChannel: this.output,
      middleware: {
        // A `.cmake.in` template is not valid CMake before `configure_file` fills it.
        handleDiagnostics: (uri, diagnostics, next) => next(uri, uri.path.endsWith('.cmake.in') ? [] : diagnostics),
      },
    };
    const client = new LanguageClient('wefti', 'Wefti', serverOptions, clientOptions);
    await client.start();
    this.client = client;
    this.set({ kind: 'running' });
    // The client restarts a server that crashes. Keep the status bar correct.
    client.onDidChangeState(({ newState }) => {
      if (this.client !== client) {
        return;
      }
      if (newState === State.Running) {
        this.set({ kind: 'running' });
      } else if (newState === State.Starting) {
        this.set({ kind: 'starting' });
      } else {
        this.set({ kind: 'failed', reason: 'The language server stopped.' });
      }
    });
  }

  private async shutdown(): Promise<void> {
    const client = this.client;
    this.client = undefined;
    if (client) {
      try {
        await client.dispose();
      } catch (error) {
        this.output.appendLine(`The language server did not stop cleanly: ${String(error)}`);
      }
    }
    this.set({ kind: 'stopped' });
  }
}
