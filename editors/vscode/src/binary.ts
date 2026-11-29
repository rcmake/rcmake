// SPDX-License-Identifier: MIT OR Apache-2.0
// Find `rcmake-lsp` and `rcmake`. This module has no `vscode` import, so Node can test it.

import { statSync, accessSync, constants } from 'node:fs';
import { homedir } from 'node:os';
import { posix, win32 } from 'node:path';

/** Facts about the machine that the resolver reads. Tests supply their own. */
export interface BinaryEnvironment {
  readonly platform: NodeJS.Platform;
  readonly env: Readonly<Record<string, string | undefined>>;
  readonly homeDir: string;
  isExecutableFile(path: string): boolean;
}

/** The two path settings. An empty string means "not set". */
export interface BinarySettings {
  readonly lspPath: string;
  readonly executablePath: string;
}

export type BinarySource = 'setting' | 'sibling' | 'path' | 'install-dir';

export type Resolution =
  | { readonly found: true; readonly command: string; readonly args: readonly string[]; readonly source: BinarySource }
  | { readonly found: false; readonly reason: string };

const LSP = 'rcmake-lsp';
const CLI = 'rcmake';

export function hostEnvironment(): BinaryEnvironment {
  return {
    platform: process.platform,
    env: process.env,
    homeDir: homedir(),
    isExecutableFile(path) {
      try {
        if (!statSync(path).isFile()) {
          return false;
        }
        if (process.platform !== 'win32') {
          accessSync(path, constants.X_OK);
        }
        return true;
      } catch {
        return false;
      }
    },
  };
}

/** Command and arguments that start the language server. */
export function resolveLsp(settings: BinarySettings, host: BinaryEnvironment): Resolution {
  if (settings.lspPath !== '') {
    return fromSetting('rcmake.lspPath', settings.lspPath, lspArgs(settings.lspPath, host), host);
  }
  if (settings.executablePath !== '') {
    const sibling = siblingOf(settings.executablePath, LSP, host);
    if (host.isExecutableFile(sibling)) {
      return found(sibling, ['--stdio'], 'sibling');
    }
    if (stem(settings.executablePath, host) !== CLI) {
      return {
        found: false,
        reason: `rcmake.executablePath has no ${LSP} next to it: ${settings.executablePath}`,
      };
    }
    return fromSetting('rcmake.executablePath', settings.executablePath, ['lsp', '--stdio'], host);
  }
  return search([LSP, CLI], host, (name) => (name === LSP ? ['--stdio'] : ['lsp', '--stdio']));
}

/** Command that runs `rcmake` itself, for the debugger and for configure runs. */
export function resolveCli(settings: BinarySettings, host: BinaryEnvironment): Resolution {
  if (settings.executablePath !== '') {
    return fromSetting('rcmake.executablePath', settings.executablePath, [], host);
  }
  if (settings.lspPath !== '') {
    const sibling = siblingOf(settings.lspPath, CLI, host);
    if (host.isExecutableFile(sibling)) {
      return found(sibling, [], 'sibling');
    }
  }
  return search([CLI], host, () => []);
}

/** Expand a leading `~` and each `${workspaceFolder}` in a path setting. */
export function expandPathSetting(value: string, workspaceFolder: string | undefined, homeDir: string): string {
  const trimmed = value.trim();
  const home = /^~(?=$|[/\\])/.test(trimmed) ? homeDir + trimmed.slice(1) : trimmed;
  return workspaceFolder === undefined ? home : home.replaceAll('${workspaceFolder}', () => workspaceFolder);
}

function found(command: string, args: readonly string[], source: BinarySource): Resolution {
  return { found: true, command, args, source };
}

function fromSetting(key: string, value: string, args: readonly string[], host: BinaryEnvironment): Resolution {
  // A wrong explicit path is an error. A silent fallback would hide the mistake.
  return host.isExecutableFile(value)
    ? found(value, args, 'setting')
    : { found: false, reason: `${key} is not an executable file: ${value}` };
}

function pathsFor(host: BinaryEnvironment): typeof posix {
  return host.platform === 'win32' ? win32 : posix;
}

function fileName(name: string, host: BinaryEnvironment): string {
  return host.platform === 'win32' ? `${name}.exe` : name;
}

function stem(path: string, host: BinaryEnvironment): string {
  const base = pathsFor(host).basename(path);
  return host.platform === 'win32' ? base.toLowerCase().replace(/\.exe$/, '') : base;
}

function lspArgs(path: string, host: BinaryEnvironment): readonly string[] {
  return stem(path, host) === CLI ? ['lsp', '--stdio'] : ['--stdio'];
}

function siblingOf(path: string, name: string, host: BinaryEnvironment): string {
  const paths = pathsFor(host);
  return paths.join(paths.dirname(path), fileName(name, host));
}

function envValue(name: string, host: BinaryEnvironment): string | undefined {
  if (host.platform !== 'win32') {
    return host.env[name];
  }
  // Windows environment names ignore case, but a copied object does not.
  const key = Object.keys(host.env).find((candidate) => candidate.toUpperCase() === name);
  return key === undefined ? undefined : host.env[key];
}

function pathDirectories(host: BinaryEnvironment): string[] {
  const paths = pathsFor(host);
  return (envValue('PATH', host) ?? '')
    .split(paths.delimiter)
    .map((entry) => entry.replace(/^"(.*)"$/, '$1'))
    // A relative entry such as `.` would run a program from the open workspace.
    .filter((entry) => paths.isAbsolute(entry));
}

function installDirectories(host: BinaryEnvironment): string[] {
  const paths = pathsFor(host);
  if (host.platform === 'win32') {
    const local = envValue('LOCALAPPDATA', host);
    return local ? [paths.join(local, 'rcmake', 'bin')] : [];
  }
  // Editors that start from the desktop often have a short PATH.
  return [paths.join(host.homeDir, '.local', 'bin'), '/opt/homebrew/bin', '/usr/local/bin'];
}

function search(
  names: readonly string[],
  host: BinaryEnvironment,
  argsFor: (name: string) => readonly string[],
): Resolution {
  const groups: ReadonlyArray<readonly [BinarySource, string[]]> = [
    ['path', pathDirectories(host)],
    ['install-dir', installDirectories(host)],
  ];
  for (const [source, directories] of groups) {
    for (const name of names) {
      for (const directory of directories) {
        const candidate = pathsFor(host).join(directory, fileName(name, host));
        if (host.isExecutableFile(candidate)) {
          return found(candidate, argsFor(name), source);
        }
      }
    }
  }
  return { found: false, reason: `${names.join(' or ')} was not found on PATH or in the default install directories.` };
}
