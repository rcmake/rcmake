// SPDX-License-Identifier: MIT OR Apache-2.0
// Debugger pipe paths, `rcmake` command lines, and the ready handshake.
// This module has no `vscode` import, so Node can test it.

import { Buffer } from 'node:buffer';
import { posix, resolve as resolvePath, win32 } from 'node:path';

/** A Unix socket path must be shorter than this. macOS limits `sun_path` to 104 bytes. */
export const MAX_UNIX_SOCKET_PATH_BYTES = 100;

/** Line that `rcmake` prints when its debugger pipe accepts a client. */
export const DEBUGGER_READY_LINE = 'Waiting for debugger client to connect...';

export interface PipeRequest {
  readonly platform: NodeJS.Platform;
  readonly tmpDir: string;
  readonly pid: number;
  /** Random text that makes the path unique. */
  readonly token: string;
}

export function createDebuggerPipePath({ platform, tmpDir, pid, token }: PipeRequest): string {
  if (platform === 'win32') {
    return `\\\\.\\pipe\\rcmake-dap-${pid}-${token}`;
  }
  const preferred = posix.join(tmpDir, `rcmake-dap-${pid}-${token}.sock`);
  return Buffer.byteLength(preferred, 'utf8') < MAX_UNIX_SOCKET_PATH_BYTES ? preferred : `/tmp/rc-${token}.sock`;
}

/** The inputs of one configure run. An empty or absent value means "not set". */
export interface ConfigureTarget {
  readonly sourceDirectory: string;
  readonly buildDirectory?: string | undefined;
  readonly preset?: string | undefined;
}

/**
 * Arguments that select the source tree and build tree of a configure run.
 * A preset supplies its own build directory, so `-B` is only added to override it.
 */
function defaultBuildDirectory(sourceDirectory: string): string {
  if (/^(?:\\\\|\/\/)/.test(sourceDirectory)) {
    return win32.join(sourceDirectory, 'build');
  }
  return posix.join(sourceDirectory.replaceAll('\\', '/'), 'build');
}

export function configureArguments({ sourceDirectory, buildDirectory, preset }: ConfigureTarget): string[] {
  const args = ['-S', sourceDirectory];
  if (preset) {
    args.push('--preset', preset);
  }
  const build = buildDirectory || (preset ? undefined : defaultBuildDirectory(sourceDirectory));
  if (build) {
    args.push('-B', build);
  }
  return args;
}

interface LaunchBase {
  readonly sourceDirectory: string;
  readonly configureArgs: readonly string[];
  readonly env: Readonly<Record<string, string>>;
  readonly dapLog?: string | undefined;
}

export type DebugLaunch =
  | (LaunchBase & { readonly mode: 'configure'; readonly buildDirectory?: string | undefined; readonly preset?: string | undefined })
  | (LaunchBase & { readonly mode: 'script'; readonly script: string });

/** Values from the extension settings for fields that a launch configuration omits. */
export interface LaunchDefaults {
  readonly sourceDirectory: string;
  readonly buildDirectory?: string | undefined;
  readonly preset?: string | undefined;
}

export type ParsedLaunch = { readonly ok: true; readonly launch: DebugLaunch } | { readonly ok: false; readonly error: string };

/** Check a `launch.json` entry. The user writes it by hand, so each field is untrusted. */
export function parseLaunch(raw: Readonly<Record<string, unknown>>, defaults: LaunchDefaults): ParsedLaunch {
  const fail = (error: string): ParsedLaunch => ({ ok: false, error });
  const strings: Record<string, string | undefined> = {};
  for (const key of ['mode', 'sourceDirectory', 'buildDirectory', 'preset', 'script', 'dapLog']) {
    const value = raw[key];
    if (value !== undefined && typeof value !== 'string') {
      return fail(`"${key}" must be a string.`);
    }
    strings[key] = value || undefined;
  }

  const configureArgs = raw['configureArgs'] ?? [];
  if (!Array.isArray(configureArgs) || !configureArgs.every((item): item is string => typeof item === 'string')) {
    return fail('"configureArgs" must be an array of strings.');
  }
  const env = raw['env'] ?? {};
  if (typeof env !== 'object' || env === null || Array.isArray(env) || !Object.values(env).every((v) => typeof v === 'string')) {
    return fail('"env" must be an object with string values.');
  }

  // A relative source directory starts at the workspace folder.
  const sourceDirectory = strings['sourceDirectory'];
  const base: LaunchBase = {
    sourceDirectory: sourceDirectory ? resolvePath(defaults.sourceDirectory, sourceDirectory) : defaults.sourceDirectory,
    configureArgs,
    env: env as Record<string, string>,
    dapLog: strings['dapLog'],
  };
  if (!base.sourceDirectory) {
    return fail('Open a folder, or set "sourceDirectory".');
  }

  const mode = strings['mode'] ?? 'configure';
  if (mode === 'script') {
    const script = strings['script'];
    return script ? { ok: true, launch: { ...base, mode, script } } : fail('Script mode needs "script".');
  }
  if (mode !== 'configure') {
    return fail('"mode" must be "configure" or "script".');
  }
  // The settings apply only when the entry selects neither a preset nor a build directory.
  const explicit = strings['preset'] !== undefined || strings['buildDirectory'] !== undefined;
  const source = explicit ? { preset: strings['preset'], buildDirectory: strings['buildDirectory'] } : defaults;
  return { ok: true, launch: { ...base, mode, preset: source.preset, buildDirectory: source.buildDirectory } };
}

/** The `rcmake` command line of one debug run. Run it in `cwd`. */
export function debuggerInvocation(launch: DebugLaunch, pipePath: string): { args: string[]; cwd: string } {
  // The debugger flags go first. In script mode, `rcmake` starts the debugger while it reads them.
  const args = ['--debugger', '--debugger-pipe', pipePath];
  if (launch.dapLog) {
    args.push('--debugger-dap-log', launch.dapLog);
  }
  if (launch.mode === 'script') {
    // Each argument after `-P <script>` belongs to the script, so `-P` is last.
    args.push(...launch.configureArgs, '-P', launch.script);
  } else {
    args.push(...configureArguments(launch), ...launch.configureArgs);
  }
  return { args, cwd: launch.sourceDirectory };
}

/** The part of a Node `ChildProcess` that the ready handshake reads. */
export interface DebuggeeProcess {
  readonly stdout: {
    on(event: 'data', listener: (chunk: Buffer | string) => void): unknown;
    off(event: 'data', listener: (chunk: Buffer | string) => void): unknown;
  } | null;
  on(event: 'error', listener: (error: Error) => void): unknown;
  on(event: 'close', listener: (code: number | null) => void): unknown;
  off(event: 'error', listener: (error: Error) => void): unknown;
  off(event: 'close', listener: (code: number | null) => void): unknown;
}

/** Resolve when the process is ready for the client. Reject if it ends first or takes too long. */
export function waitForDebuggerReady(child: DebuggeeProcess, timeoutMs: number): Promise<void> {
  return new Promise((resolve, reject) => {
    const { stdout } = child;
    if (stdout === null) {
      reject(new Error('The rcmake process has no standard output.'));
      return;
    }
    let tail = '';
    const settle = (error?: Error) => {
      clearTimeout(timer);
      stdout.off('data', onData);
      child.off('error', onError);
      child.off('close', onClose);
      if (error) {
        reject(error);
      } else {
        resolve();
      }
    };
    const onData = (chunk: Buffer | string) => {
      const text = tail + chunk.toString();
      if (text.includes(DEBUGGER_READY_LINE)) {
        settle();
      } else {
        // The line can arrive in two chunks.
        tail = text.slice(-DEBUGGER_READY_LINE.length);
      }
    };
    const onError = (error: Error) => settle(new Error(`rcmake did not start: ${error.message}`));
    const onClose = (code: number | null) =>
      settle(new Error(`rcmake stopped before the debugger was ready (exit code ${code ?? 'none'}).`));
    const timer = setTimeout(
      () => settle(new Error(`rcmake did not open the debugger pipe in ${timeoutMs / 1000} seconds.`)),
      timeoutMs,
    );
    stdout.on('data', onData);
    child.on('error', onError);
    child.on('close', onClose);
  });
}
