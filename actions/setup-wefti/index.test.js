// SPDX-License-Identifier: MIT OR Apache-2.0
'use strict';

const assert = require('node:assert/strict');
const { spawnSync } = require('node:child_process');
const { createHash } = require('node:crypto');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { test } = require('node:test');

const archive = 'release archive data';
const digest = createHash('sha256').update(archive).digest('hex');
const token = 'fixture%token';

const preload = `
const fs = require('node:fs');
const path = require('node:path');
const { EventEmitter } = require('node:events');
const { Readable } = require('node:stream');

require('node:https').get = (url, options, callback) => {
  const isArchive = /\\.(zip|tar\\.gz)$/.test(url.pathname);
  if (!isArchive && process.env.FIXTURE_PIN) throw new Error('Unexpected checksum request.');
  const file = process.env.FIXTURE_ARCHIVE_NAME;
  const body = isArchive ? process.env.FIXTURE_ARCHIVE : process.env.FIXTURE_DIGEST + '  ' + file + '\\n';
  const response = Readable.from([Buffer.from(body)]);
  response.statusCode = 200;
  process.nextTick(() => callback(response));
  return new EventEmitter();
};

require('node:child_process').execFileSync = (program, args) => {
  const tar = process.platform === 'win32'
    ? path.join(process.env.SystemRoot || 'C:\\\\Windows', 'System32', 'tar.exe')
    : 'tar';
  if (program !== tar) throw new Error('Unexpected archive tool.');
  const root = path.basename(args[1]).replace(/\\.(zip|tar\\.gz)$/, '');
  const bin = path.join(args[3], root, 'bin');
  fs.mkdirSync(bin, { recursive: true });
  fs.writeFileSync(path.join(bin, process.platform === 'win32' ? 'wefti.exe' : 'wefti'), '');
};
`;

function run(context, event, pin = '') {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'wefti-setup-fixture-'));
  context.after(() => fs.rmSync(tmp, { recursive: true, force: true }));
  const mock = path.join(tmp, 'mock.cjs');
  fs.writeFileSync(mock, preload);
  const githubEnv = path.join(tmp, 'env');
  const arch = { arm64: 'aarch64', x64: 'x86_64' }[process.arch];
  const suffix = { darwin: 'apple-darwin.tar.gz', linux: 'unknown-linux-gnu.tar.gz', win32: 'pc-windows-msvc.zip' }[process.platform];
  const result = spawnSync(process.execPath, ['--require', mock, path.join(__dirname, 'index.js')], {
    encoding: 'utf8',
    timeout: 10_000,
    env: {
      ...process.env,
      RUNNER_TEMP: tmp,
      RUNNER_TOOL_CACHE: tmp,
      LOCALAPPDATA: tmp,
      GITHUB_ENV: githubEnv,
      GITHUB_OUTPUT: path.join(tmp, 'output'),
      GITHUB_PATH: path.join(tmp, 'path'),
      GITHUB_EVENT_NAME: event,
      ACTIONS_RUNTIME_TOKEN: token,
      ACTIONS_RESULTS_URL: 'https://results.example/',
      ACTIONS_CACHE_SERVICE_V2: 'true',
      INPUT_VERSION: 'v0.4.0',
      INPUT_SHA256: pin,
      INPUT_CACHE: 'true',
      'INPUT_CACHE-WRITE': 'true',
      'INPUT_INSTALL-PREFIX': '',
      FIXTURE_PIN: pin,
      FIXTURE_ARCHIVE: archive,
      FIXTURE_ARCHIVE_NAME: 'wefti-0.4.0-' + arch + '-' + suffix,
      FIXTURE_DIGEST: digest,
    },
  });
  return { ...result, exported: fs.existsSync(githubEnv) ? fs.readFileSync(githubEnv, 'utf8') : '' };
}

for (const event of ['pull_request_target', 'workflow_run']) {
  test(event + ' keeps the runner credentials out of later steps', context => {
    const result = run(context, event);
    assert.equal(result.status, 0, result.stderr);
    assert.match(result.exported, /^WEFTI_CACHE_GHA=off$/m);
    assert.match(result.exported, /^WEFTI_CACHE_REMOTE_WRITE=0$/m);
    assert.doesNotMatch(result.exported, /^ACTIONS_(RUNTIME_TOKEN|RESULTS_URL|CACHE_SERVICE_V2)=/m);
    assert.equal(result.stdout, '');
  });
}

test('push registers a mask and exports the runner credentials', context => {
  const result = run(context, 'push', digest.toUpperCase());
  assert.equal(result.status, 0, result.stderr);
  assert.equal(result.stdout, '::add-mask::fixture%25token\n');
  assert.match(result.exported, /^WEFTI_CACHE_GHA=auto$/m);
  assert.match(result.exported, /^ACTIONS_RUNTIME_TOKEN=fixture%token$/m);
  assert.match(result.exported, /^ACTIONS_RESULTS_URL=https:\/\/results\.example\/$/m);
  assert.match(result.exported, /^ACTIONS_CACHE_SERVICE_V2=true$/m);
});

test('the action rejects an archive that fails the supplied checksum', context => {
  const result = run(context, 'push', '0'.repeat(64));
  assert.equal(result.status, 1);
  assert.match(result.stderr, /checksum does not match/);
  assert.equal(result.stdout, '');
  assert.equal(result.exported, '');
});
