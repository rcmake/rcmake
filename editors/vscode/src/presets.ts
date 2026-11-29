// SPDX-License-Identifier: MIT OR Apache-2.0
// Read configure preset names for the preset picker. This module has no `vscode` import.

import { isAbsolute, join, dirname, resolve } from 'node:path';

export interface ConfigurePreset {
  readonly name: string;
  readonly displayName?: string | undefined;
  readonly description?: string | undefined;
}

export interface PresetList {
  readonly presets: readonly ConfigurePreset[];
  /** Files that exist but could not be read as presets. */
  readonly errors: readonly string[];
}

const MAX_PRESET_FILES = 64;

/**
 * Collect the visible configure presets of `CMakePresets.json`, `CMakeUserPresets.json`,
 * and their `include` files. `readFile` returns `undefined` for a missing file.
 * This function does not evaluate preset conditions. `rcmake` does that at configure time.
 */
export function readConfigurePresets(sourceDirectory: string, readFile: (path: string) => string | undefined): PresetList {
  const presets = new Map<string, ConfigurePreset>();
  const errors: string[] = [];
  const seen = new Set<string>();
  const queue = ['CMakePresets.json', 'CMakeUserPresets.json'].map((name) => join(sourceDirectory, name));

  for (let next = queue.shift(); next !== undefined && seen.size < MAX_PRESET_FILES; next = queue.shift()) {
    const file = resolve(next);
    if (seen.has(file)) {
      continue;
    }
    seen.add(file);
    const text = readFile(file);
    if (text === undefined) {
      continue;
    }
    let root: unknown;
    try {
      root = JSON.parse(text.replace(/^﻿/, ''));
    } catch {
      errors.push(`${file} is not valid JSON.`);
      continue;
    }
    if (!isRecord(root)) {
      errors.push(`${file} does not hold a JSON object.`);
      continue;
    }
    for (const entry of asArray(root['include'])) {
      if (typeof entry !== 'string') {
        continue;
      }
      const path = entry.replaceAll('${sourceDir}', () => sourceDirectory);
      // Other macros need `rcmake` to expand them.
      if (!path.includes('$')) {
        queue.push(isAbsolute(path) ? path : join(dirname(file), path));
      }
    }
    for (const entry of asArray(root['configurePresets'])) {
      if (!isRecord(entry) || typeof entry['name'] !== 'string' || entry['hidden'] === true) {
        continue;
      }
      presets.set(entry['name'], {
        name: entry['name'],
        displayName: asString(entry['displayName']),
        description: asString(entry['description']),
      });
    }
  }
  return { presets: [...presets.values()], errors };
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

function asArray(value: unknown): readonly unknown[] {
  return Array.isArray(value) ? value : [];
}

function asString(value: unknown): string | undefined {
  return typeof value === 'string' ? value : undefined;
}
