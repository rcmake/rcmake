// SPDX-License-Identifier: MIT OR Apache-2.0
// Run with `node --test test/manifest.test.mjs`. This needs Node 22.18 or later and no install.

import assert from 'node:assert/strict';
import { Buffer } from 'node:buffer';
import { EventEmitter } from 'node:events';
import { existsSync, readFileSync } from 'node:fs';
import { join } from 'node:path';
import { describe, test } from 'node:test';
import { fileURLToPath } from 'node:url';

import { expandPathSetting, resolveCli, resolveLsp } from '../src/binary.ts';
import {
  configureArguments,
  createDebuggerPipePath,
  DEBUGGER_READY_LINE,
  debuggerInvocation,
  MAX_UNIX_SOCKET_PATH_BYTES,
  parseLaunch,
  waitForDebuggerReady,
} from '../src/pipe.ts';
import { readConfigurePresets } from '../src/presets.ts';
import { explainQuery, parseExplainQuery, parseTargetArgument } from '../src/explain.ts';

const root = fileURLToPath(new URL('..', import.meta.url));
const json = (path) => JSON.parse(readFileSync(join(root, path), 'utf8'));

const manifest = json('package.json');
const languageConfiguration = json('language-configuration.json');
const grammar = json('syntaxes/cmake.tmLanguage.json');

describe('package.json', () => {
  test('identity and engine', () => {
    assert.equal(manifest.name, 'wefti');
    assert.equal(manifest.displayName, 'Wefti (CMake)');
    assert.equal(manifest.publisher, 'wefti');
    assert.equal(manifest.version, '0.3.1');
    const lock = json('package-lock.json');
    assert.equal(lock.version, manifest.version);
    assert.equal(lock.packages[''].version, manifest.version);
    assert.equal(manifest.license, 'MIT OR Apache-2.0');
    assert.equal(manifest.repository, 'https://github.com/wefti/wefti');
    assert.equal(manifest.engines.vscode, '^1.85.0');
    assert.equal(manifest.main, './dist/extension.js');
    assert.equal(manifest.dependencies, undefined, 'the bundle has no runtime dependencies');
    for (const file of ['LICENSE-MIT', 'LICENSE-APACHE', 'README.md', '.vscodeignore', 'icon.png']) {
      assert.ok(existsSync(join(root, file)), file);
    }
  });

  test('the extension icon is a square PNG that the package includes', () => {
    assert.equal(manifest.icon, 'icon.png');
    const icon = readFileSync(join(root, manifest.icon));
    assert.deepEqual([...icon.subarray(0, 8)], [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a], 'PNG signature');
    const width = icon.readUInt32BE(16);
    assert.equal(width, icon.readUInt32BE(20), 'square');
    assert.ok(width >= 128, 'the marketplace needs at least 128 pixels');
    const ignore = readFileSync(join(root, '.vscodeignore'), 'utf8').split('\n');
    assert.ok(ignore.includes('!icon.png'));
  });

  test('activation events', () => {
    assert.deepEqual(manifest.activationEvents, [
      'onLanguage:cmake',
      'workspaceContains:**/CMakeLists.txt',
      'onDebugInitialConfigurations',
      'onDebugResolve:wefti',
    ]);
  });

  test('language, grammar, and formatter contributions', () => {
    const [language] = manifest.contributes.languages;
    assert.equal(language.id, 'cmake');
    assert.deepEqual(language.filenames, ['CMakeLists.txt']);
    assert.deepEqual(language.extensions, ['.cmake', '.cmake.in']);
    assert.ok(existsSync(join(root, language.configuration)));
    const [contribution] = manifest.contributes.grammars;
    assert.equal(contribution.language, 'cmake');
    assert.equal(contribution.scopeName, grammar.scopeName);
    assert.ok(existsSync(join(root, contribution.path)));
    assert.equal(
      manifest.contributes.configurationDefaults['[cmake]']['editor.defaultFormatter'],
      `${manifest.publisher}.${manifest.name}`,
    );
  });

  test('settings, with the same keys and defaults that the code reads', () => {
    const properties = manifest.contributes.configuration.properties;
    const expected = {
      'wefti.lspPath': ['string', ''],
      'wefti.executablePath': ['string', ''],
      'wefti.buildDirectory': ['string', ''],
      'wefti.configurePreset': ['string', ''],
      'wefti.dimInactiveBranches': ['boolean', true],
      'wefti.syncCompileCommandsOnSave': ['boolean', true],
    };
    assert.deepEqual(Object.keys(properties), Object.keys(expected));
    for (const [key, [type, fallback]] of Object.entries(expected)) {
      assert.equal(properties[key].type, type, key);
      assert.equal(properties[key].default, fallback, key);
    }
    // An untrusted workspace must not choose which program runs.
    assert.deepEqual(manifest.capabilities.untrustedWorkspaces.restrictedConfigurations, [
      'wefti.lspPath',
      'wefti.executablePath',
    ]);
  });

  test('each contributed command is registered', () => {
    const ids = manifest.contributes.commands.map((command) => command.command);
    assert.deepEqual(ids, ['wefti.restartLsp', 'wefti.selectPreset', 'wefti.syncCompileCommands', 'wefti.explain']);
    const source = readFileSync(join(root, 'src/extension.ts'), 'utf8');
    for (const id of ids) {
      assert.ok(source.includes(`registerCommand('${id}'`), id);
    }
  });

  test('the extension registers the target explanation provider', () => {
    const command = manifest.contributes.commands.find((entry) => entry.command === 'wefti.explain');
    assert.deepEqual(command, { command: 'wefti.explain', title: 'Explain Target', category: 'Wefti' });
    const source = readFileSync(join(root, 'src/extension.ts'), 'utf8');
    assert.ok(source.includes("registerTextDocumentContentProvider('wefti-explain'"));
  });

  test('debugger and breakpoints', () => {
    assert.deepEqual(manifest.contributes.breakpoints, [{ language: 'cmake' }]);
    const [debug] = manifest.contributes.debuggers;
    assert.equal(debug.type, 'wefti');
    assert.equal(debug.label, 'Wefti (CMake)');
    const properties = debug.configurationAttributes.launch.properties;
    assert.deepEqual(Object.keys(properties), [
      'mode',
      'sourceDirectory',
      'buildDirectory',
      'preset',
      'script',
      'configureArgs',
      'env',
      'dapLog',
    ]);
    assert.deepEqual(properties.mode.enum, ['configure', 'script']);
    assert.ok(debug.initialConfigurations.every((entry) => entry.request === 'launch'));
  });

  test('scripts', () => {
    for (const name of ['compile', 'typecheck', 'test', 'package']) {
      assert.ok(manifest.scripts[name], name);
    }
    assert.equal(manifest.scripts.test, 'node --test test/manifest.test.mjs');
  });
});

describe('language-configuration.json', () => {
  test('comments and brackets', () => {
    assert.equal(languageConfiguration.comments.lineComment, '#');
    assert.deepEqual(languageConfiguration.comments.blockComment, ['#[[', ']]']);
    assert.deepEqual(languageConfiguration.brackets, [['(', ')'], ['{', '}'], ['[', ']']]);
    assert.ok(languageConfiguration.autoClosingPairs.length >= 4);
    assert.ok(languageConfiguration.surroundingPairs.length >= 4);
    assert.doesNotThrow(() => new RegExp(languageConfiguration.wordPattern));
  });

  test('indentation follows CMake blocks, in any letter case', () => {
    const rule = ({ pattern, flags }) => new RegExp(pattern, flags);
    const increase = rule(languageConfiguration.indentationRules.increaseIndentPattern);
    const decrease = rule(languageConfiguration.indentationRules.decreaseIndentPattern);
    for (const line of ['if(A)', '  ELSEIF (B)', 'else()', 'foreach(x IN LISTS y)', 'while(z)', 'function(f)', 'macro(m)', 'block()']) {
      assert.match(line, increase);
    }
    for (const line of ['elseif(B)', 'else()', 'endif()', 'ENDFOREACH()', 'endwhile()', 'endfunction()', 'endmacro()', '  endblock()']) {
      assert.match(line, decrease);
    }
    assert.doesNotMatch('set(iffy ON)', increase);
    assert.doesNotMatch('endif()', increase);
  });
});

// JavaScript has no inline `(?i)` flag, so move a leading one to the RegExp flags.
function compile(source) {
  return source.startsWith('(?i)') ? new RegExp(source.slice(4), 'i') : new RegExp(source);
}

function* rules(node, path = 'grammar') {
  if (Array.isArray(node)) {
    for (const [index, item] of node.entries()) {
      yield* rules(item, `${path}[${index}]`);
    }
  } else if (node && typeof node === 'object') {
    yield [path, node];
    for (const [key, value] of Object.entries(node)) {
      yield* rules(value, `${path}.${key}`);
    }
  }
}

const repository = (name) => grammar.repository[name];
const matches = (source, text) => compile(source).exec(text)?.[0];
const anyMatch = (patterns, text) => patterns.some((rule) => rule.match && compile(rule.match).test(text));

describe('TextMate grammar', () => {
  test('each regular expression compiles', () => {
    let count = 0;
    for (const [path, rule] of rules(grammar)) {
      for (const key of ['match', 'begin', 'end']) {
        if (typeof rule[key] === 'string') {
          assert.doesNotThrow(() => compile(rule[key]), `${path}.${key}`);
          count += 1;
        }
      }
    }
    assert.ok(count > 25, `found ${count} expressions`);
  });

  test('each include names a repository entry', () => {
    for (const [path, rule] of rules(grammar)) {
      if (rule.include) {
        assert.ok(grammar.repository[rule.include.slice(1)], `${path}: ${rule.include}`);
      }
    }
  });

  test('if(TARGET Foo::Bar)', () => {
    assert.equal(matches(repository('condition-command').begin, 'if(TARGET Foo::Bar)'), 'if(');
    const operators = repository('condition-arguments').patterns;
    assert.ok(anyMatch(operators, 'TARGET Foo::Bar'));
    assert.ok(!anyMatch(operators, 'Foo::TARGET'));
    for (const word of ['AND', 'OR', 'NOT', 'STREQUAL', 'MATCHES', 'DEFINED', 'EXISTS', 'VERSION_LESS', 'VERSION_GREATER_EQUAL']) {
      assert.ok(anyMatch(operators, word), word);
    }
  });

  test('variable references', () => {
    const { begin, end } = repository('variable');
    assert.equal(matches(begin, '${MY_VAR}'), '${');
    assert.equal(matches(begin, '$ENV{HOME}'), '$ENV{');
    assert.equal(matches(begin, '$CACHE{X}'), '$CACHE{');
    assert.equal(matches(end, 'MY_VAR}'), '}');
  });

  test('$<CONFIG:Release>', () => {
    const genex = repository('generator-expression');
    assert.equal(matches(genex.begin, '$<CONFIG:Release>'), '$<');
    assert.equal(matches(genex.patterns[0].match, '$<CONFIG:Release>'), 'CONFIG');
    assert.equal(matches(genex.end, 'Release>'), '>');
  });

  test('bracket comments and line comments', () => {
    const [block, line] = repository('comments').patterns;
    for (const text of ['#[[bracket comment]]', '#[=[ has ]] inside ]=]']) {
      const open = compile(block.begin).exec(text);
      const close = new RegExp(block.end.replace('\\1', open[1]));
      assert.equal(close.exec(text).index + close.exec(text)[0].length, text.length, text);
    }
    assert.equal(matches(line.match, 'set(A) # note'), '# note');
  });

  test('bracket arguments, quoted strings, and escapes', () => {
    assert.equal(matches(repository('bracket-argument').begin, 'set(x [==[a]==])'), '[==[');
    assert.equal(matches(repository('bracket-argument').begin, 'a[[0]]'), undefined);
    assert.equal(matches(repository('string').begin, 'message("hi")'), '"');
    assert.equal(matches(repository('escape').match, 'a\\"b'), '\\"');
  });

  test('target_link_libraries(app PRIVATE lib)', () => {
    const line = 'target_link_libraries(app PRIVATE lib)';
    const found = compile(repository('builtin-command').begin).exec(line);
    assert.equal(found[1], 'target_link_libraries');
    assert.ok(anyMatch(repository('keywords').patterns, 'app PRIVATE lib'));
    for (const word of ['PUBLIC', 'INTERFACE', 'IMPORTED', 'ALIAS', 'CACHE', 'FORCE', 'PARENT_SCOPE', 'REQUIRED', 'QUIET', 'CONFIG', 'MODULE']) {
      assert.ok(anyMatch(repository('keywords').patterns, word), word);
    }
  });

  test('command names are classified without regard to letter case', () => {
    const name = (rule, text) => compile(repository(rule).begin).exec(text)?.[1];
    for (const command of [
      'cmake_minimum_required', 'project', 'add_executable', 'add_library', 'target_include_directories',
      'target_compile_definitions', 'target_compile_options', 'target_compile_features', 'target_sources',
      'find_package', 'set', 'option', 'include', 'add_subdirectory', 'install', 'export', 'add_test',
      'add_custom_command', 'add_custom_target', 'cmake_policy',
    ]) {
      assert.equal(name('builtin-command', `${command.toUpperCase()} (`), command.toUpperCase(), command);
    }
    for (const command of ['if', 'elseif', 'else', 'endif', 'while', 'endwhile']) {
      assert.equal(name('condition-command', `${command}()`), command);
    }
    for (const command of ['foreach', 'endforeach', 'endfunction', 'endmacro', 'block', 'endblock', 'return', 'break', 'continue']) {
      assert.equal(name('control-command', `${command}()`), command);
    }
    assert.equal(compile(repository('definition').begin).exec('function(my_helper arg)')[3], 'my_helper');
    assert.equal(name('builtin-command', 'my_set(x)'), undefined);
  });

  test('boolean and numeric constants', () => {
    const constants = repository('constants').patterns;
    for (const word of ['ON', 'off', 'TRUE', 'False', 'YES', 'NO', 'NOTFOUND', 'ZLIB-NOTFOUND', '3.20', '3.20...4.0']) {
      assert.ok(anyMatch(constants, word), word);
    }
    assert.ok(!anyMatch(constants, 'src/on.c'));
  });
});

// A fake machine: `files` are the executables that exist.
function machine(files, { platform = 'linux', env = {} } = {}) {
  return {
    platform,
    env,
    homeDir: platform === 'win32' ? 'C:\\u\\me' : '/u/me',
    isExecutableFile: (path) => files.includes(path),
  };
}

const none = { lspPath: '', executablePath: '' };
const pick = (result) => (result.found ? [result.command, ...result.args] : null);

describe('binary discovery', () => {
  const env = { PATH: '/a/bin:/b/bin' };

  test('precedence: setting, sibling, PATH, install directories', () => {
    const all = ['/set/wefti-lsp', '/exe/wefti', '/exe/wefti-lsp', '/b/bin/wefti-lsp', '/u/me/.local/bin/wefti-lsp'];
    const host = machine(all, { env });
    assert.deepEqual(pick(resolveLsp({ lspPath: '/set/wefti-lsp', executablePath: '/exe/wefti' }, host)), ['/set/wefti-lsp', '--stdio']);
    assert.deepEqual(pick(resolveLsp({ lspPath: '', executablePath: '/exe/wefti' }, host)), ['/exe/wefti-lsp', '--stdio']);
    assert.deepEqual(pick(resolveLsp(none, host)), ['/b/bin/wefti-lsp', '--stdio']);
    assert.deepEqual(pick(resolveLsp(none, machine(['/u/me/.local/bin/wefti-lsp'], { env }))), ['/u/me/.local/bin/wefti-lsp', '--stdio']);
    assert.deepEqual(pick(resolveLsp(none, machine(['/opt/homebrew/bin/wefti-lsp'], { env }))), ['/opt/homebrew/bin/wefti-lsp', '--stdio']);
  });

  test('`wefti lsp --stdio` is the fallback', () => {
    assert.deepEqual(pick(resolveLsp(none, machine(['/a/bin/wefti'], { env }))), ['/a/bin/wefti', 'lsp', '--stdio']);
    assert.deepEqual(pick(resolveLsp({ ...none, lspPath: '/x/wefti' }, machine(['/x/wefti']))), ['/x/wefti', 'lsp', '--stdio']);
    assert.deepEqual(pick(resolveLsp({ ...none, executablePath: '/x/wefti' }, machine(['/x/wefti']))), ['/x/wefti', 'lsp', '--stdio']);
    // PATH wins over an install directory, also when PATH has only `wefti`.
    const host = machine(['/a/bin/wefti', '/u/me/.local/bin/wefti-lsp'], { env });
    assert.deepEqual(pick(resolveLsp(none, host)), ['/a/bin/wefti', 'lsp', '--stdio']);
  });

  test('`wefti-lsp` wins over `wefti`, also when `wefti` is first on PATH', () => {
    const host = machine(['/a/bin/wefti', '/b/bin/wefti-lsp'], { env });
    assert.deepEqual(pick(resolveLsp(none, host)), ['/b/bin/wefti-lsp', '--stdio']);
  });

  test('a wrong explicit path is reported, not replaced', () => {
    const host = machine(['/a/bin/wefti-lsp', '/a/bin/wefti', '/c/cmake'], { env });
    assert.match(resolveLsp({ ...none, lspPath: '/gone' }, host).reason, /wefti\.lspPath/);
    assert.match(resolveCli({ ...none, executablePath: '/gone' }, host).reason, /wefti\.executablePath/);
    // A `cmake` alias has no `lsp` subcommand.
    assert.equal(resolveLsp({ ...none, executablePath: '/c/cmake' }, host).found, false);
  });

  test('relative PATH entries never run workspace programs', () => {
    assert.equal(resolveLsp(none, machine(['wefti-lsp', 'bin/wefti-lsp'], { env: { PATH: '.:bin' } })).found, false);
  });

  test('Windows names, `Path`, and %LOCALAPPDATA%', () => {
    const installed = 'C:\\data\\wefti\\bin\\wefti-lsp.exe';
    const options = { platform: 'win32', env: { Path: '"C:\\tools"', LOCALAPPDATA: 'C:\\data' } };
    assert.deepEqual(pick(resolveLsp(none, machine([installed], options))), [installed, '--stdio']);
    assert.deepEqual(pick(resolveCli(none, machine(['C:\\tools\\wefti.exe'], options))), ['C:\\tools\\wefti.exe']);
    const upper = 'C:\\x\\WEFTI.EXE';
    assert.deepEqual(pick(resolveLsp({ ...none, lspPath: upper }, machine([upper], options))), [upper, 'lsp', '--stdio']);
  });

  test('the debugger finds `wefti` next to a set language server', () => {
    const host = machine(['/s/wefti', '/a/bin/wefti'], { env });
    assert.deepEqual(pick(resolveCli({ ...none, lspPath: '/s/wefti-lsp' }, host)), ['/s/wefti']);
  });

  test('path settings expand `~` and `${workspaceFolder}`', () => {
    assert.equal(expandPathSetting('~/bin/wefti', undefined, '/u/me'), '/u/me/bin/wefti');
    assert.equal(expandPathSetting('${workspaceFolder}/out', '/w', '/u/me'), '/w/out');
    assert.equal(expandPathSetting('~other/x', '/w', '/u/me'), '~other/x');
  });
});

describe('debugger pipe and command line', () => {
  const pipe = (tmpDir, platform = 'darwin') => createDebuggerPipePath({ platform, tmpDir, pid: 4_194_304, token: 'a1b2c3d4' });

  test('Unix socket paths stay under 100 UTF-8 bytes', () => {
    assert.equal(pipe('/tmp'), '/tmp/wefti-dap-4194304-a1b2c3d4.sock');
    for (const tmpDir of ['/var/folders/' + 'x'.repeat(80), '/tmp/' + 'é'.repeat(33), '/' + 'y'.repeat(200)]) {
      const path = pipe(tmpDir);
      assert.equal(path, '/tmp/rc-a1b2c3d4.sock');
      assert.ok(Buffer.byteLength(path) < MAX_UNIX_SOCKET_PATH_BYTES);
    }
    // The limit counts bytes. These 90 characters are 120 bytes or more.
    assert.ok(Buffer.byteLength(pipe('/' + 'é'.repeat(60))) < MAX_UNIX_SOCKET_PATH_BYTES);
  });

  test('the limit is exact', () => {
    const fixed = '/wefti-dap-4194304-a1b2c3d4.sock'.length;
    const directory = (total) => '/' + 'x'.repeat(total - fixed - 1);
    assert.equal(Buffer.byteLength(pipe(directory(99))), 99);
    assert.equal(pipe(directory(100)), '/tmp/rc-a1b2c3d4.sock');
  });

  test('Windows named pipe', () => {
    assert.equal(pipe('C:\\Temp', 'win32'), '\\\\.\\pipe\\wefti-dap-4194304-a1b2c3d4');
  });

  const defaults = { sourceDirectory: '/w' };
  const args = (raw, fallback = defaults) => {
    const parsed = parseLaunch(raw, fallback);
    assert.ok(parsed.ok, parsed.error);
    return debuggerInvocation(parsed.launch, '/tmp/p.sock').args.slice(3);
  };

  test('configure mode', () => {
    const parsed = parseLaunch({}, defaults);
    assert.deepEqual(debuggerInvocation(parsed.launch, '/tmp/p.sock'), {
      args: ['--debugger', '--debugger-pipe', '/tmp/p.sock', '-S', '/w', '-B', '/w/build'],
      cwd: '/w',
    });
    assert.deepEqual(args({ buildDirectory: '/o', configureArgs: ['-DX=1'], dapLog: '/l' }), [
      '--debugger-dap-log', '/l', '-S', '/w', '-B', '/o', '-DX=1',
    ]);
  });

  test('a preset supplies the build directory', () => {
    assert.deepEqual(args({ preset: 'dev' }), ['-S', '/w', '--preset', 'dev']);
    assert.deepEqual(args({ preset: 'dev', buildDirectory: '/o' }), ['-S', '/w', '--preset', 'dev', '-B', '/o']);
    assert.deepEqual(configureArguments({ sourceDirectory: 'C:\\w' }), ['-S', 'C:\\w', '-B', 'C:/w/build']);
    assert.deepEqual(configureArguments({ sourceDirectory: '\\\\server\\share\\repo' }), [
      '-S', '\\\\server\\share\\repo', '-B', '\\\\server\\share\\repo\\build',
    ]);
  });

  test('settings apply only when the launch entry selects nothing', () => {
    const fallback = { sourceDirectory: '/w', preset: 'from-settings' };
    assert.deepEqual(args({}, fallback), ['-S', '/w', '--preset', 'from-settings']);
    assert.deepEqual(args({ buildDirectory: '/o' }, fallback), ['-S', '/w', '-B', '/o']);
  });

  test('script mode puts `-P <script>` last', () => {
    assert.deepEqual(args({ mode: 'script', script: 'a.cmake', configureArgs: ['-DX=1'] }), ['-DX=1', '-P', 'a.cmake']);
  });

  test('invalid launch entries are rejected', () => {
    for (const raw of [
      { mode: 'script' },
      { mode: 'build' },
      { preset: 3 },
      { configureArgs: '-DX=1' },
      { env: { A: 1 } },
      { env: [] },
    ]) {
      assert.equal(parseLaunch(raw, defaults).ok, false, JSON.stringify(raw));
    }
    assert.equal(parseLaunch({}, { sourceDirectory: '' }).ok, false);
  });
});

function fakeChild() {
  const child = new EventEmitter();
  child.stdout = new EventEmitter();
  return child;
}

describe('debugger ready handshake', () => {
  test('resolves when the line arrives in two chunks', async () => {
    const child = fakeChild();
    const ready = waitForDebuggerReady(child, 1_000);
    child.stdout.emit('data', Buffer.from(`Running with debugger on.\n${DEBUGGER_READY_LINE.slice(0, 10)}`));
    child.stdout.emit('data', Buffer.from(`${DEBUGGER_READY_LINE.slice(10)}\n`));
    await ready;
    assert.equal(child.stdout.listenerCount('data'), 0);
    assert.equal(child.listenerCount('close'), 0);
  });

  test('rejects on an early exit, a start error, and a timeout', async () => {
    const exited = fakeChild();
    const early = waitForDebuggerReady(exited, 1_000);
    exited.emit('close', 1);
    await assert.rejects(early, /exit code 1/);

    const missing = fakeChild();
    const failed = waitForDebuggerReady(missing, 1_000);
    missing.emit('error', new Error('ENOENT'));
    await assert.rejects(failed, /ENOENT/);

    await assert.rejects(waitForDebuggerReady(fakeChild(), 10), /did not open the debugger pipe/);
  });
});

describe('configure presets', () => {
  const files = {
    '/w/CMakePresets.json': JSON.stringify({
      version: 9,
      include: ['cmake/extra.json', '$penv{X}/skip.json'],
      configurePresets: [{ name: 'base', hidden: true }, { name: 'dev', displayName: 'Dev' }],
    }),
    // An include cycle must end.
    '/w/cmake/extra.json': JSON.stringify({ include: ['${sourceDir}/CMakePresets.json'], configurePresets: [{ name: 'ci' }] }),
    '/w/CMakeUserPresets.json': '\uFEFF{"configurePresets":[{"name":"mine"},{"hidden":false}]}',
  };

  test('reads visible presets from both files and their includes', () => {
    const { presets, errors } = readConfigurePresets('/w', (path) => files[path.replaceAll('\\', '/').replace(/^[A-Z]:/, '')]);
    assert.deepEqual(errors, []);
    assert.deepEqual(presets.map((preset) => preset.name), ['dev', 'mine', 'ci']);
    assert.equal(presets[0].displayName, 'Dev');
  });

  test('reports a file that is not valid JSON', () => {
    const { presets, errors } = readConfigurePresets('/w', (path) => (path.endsWith('CMakePresets.json') ? '{' : undefined));
    assert.deepEqual(presets, []);
    assert.equal(errors.length, 1);
  });
});


describe('target explanation requests', () => {
  test('preserves target case, double colons, and URI escapes', () => {
    const request = { sourceUri: 'file:///work/A%20B/CMakeLists.txt', target: 'Pkg::Core' };
    const query = explainQuery(request);
    assert.match(query, /Pkg%3A%3ACore/);
    assert.deepEqual(parseExplainQuery(query), request);
    assert.notEqual(query, explainQuery({ ...request, sourceUri: 'file:///other/CMakeLists.txt' }));
  });

  test('rejects raw queries above the length limit', () => {
    const request = { sourceUri: 'file:///work/CMakeLists.txt', target: 'Core' };
    const prefix = explainQuery(request) + '&padding=';
    const atLimit = prefix + 'x'.repeat(8192 - prefix.length);
    assert.deepEqual(parseExplainQuery(atLimit), request);
    assert.equal(parseExplainQuery(atLimit + 'x'), undefined);
  });

  test('round trips a command palette position and rejects invalid values', () => {
    const request = { sourceUri: 'file:///work/CMakeLists.txt', position: { line: 0, character: 3 } };
    assert.deepEqual(parseExplainQuery(explainQuery(request)), request);
    assert.equal(parseTargetArgument({ sourceUri: 'https://example.test', target: 'x' }), undefined);
    assert.equal(parseTargetArgument({ sourceUri: request.sourceUri, target: [] }), undefined);
    assert.equal(parseExplainQuery('sourceUri=file%3A%2Ftest&line=-1&character=2'), undefined);
  });
});
