// SPDX-License-Identifier: MIT OR Apache-2.0
'use strict';

const https = require('node:https');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { execFileSync } = require('node:child_process');
const { createHash } = require('node:crypto');
const { Transform } = require('node:stream');
const { pipeline } = require('node:stream/promises');

const repo = 'wefti/wefti';
const releases = 'https://github.com/' + repo + '/releases/';
const versionPattern = /^v?[0-9]+\.[0-9]+\.[0-9]+(?:[-+][A-Za-z0-9.+-]+)?$/;
const downloadHosts = new Set([
  'github.com', 'release-assets.githubusercontent.com', 'objects.githubusercontent.com',
]);

function oneLine(value) {
  if (/[\r\n\0]/.test(value)) throw new Error('A setup value must be on one line.');
  return value;
}

function input(name, fallback = '') {
  return oneLine(process.env['INPUT_' + name.toUpperCase()] ?? fallback);
}

function choice(name, fallback, allowed) {
  const value = input(name, fallback);
  if (!allowed.includes(value)) throw new Error('Invalid ' + name + ' input.');
  return value;
}

function append(file, row) {
  const destination = process.env[file];
  if (!destination) throw new Error('The runner did not provide ' + file + '.');
  fs.appendFileSync(destination, oneLine(row) + '\n', 'utf8');
}

function exportEnv(name, value) {
  append('GITHUB_ENV', name + '=' + value);
}

function request(url, redirects = 4, signal = AbortSignal.timeout(120_000)) {
  const address = new URL(url);
  if (address.protocol !== 'https:' || !downloadHosts.has(address.hostname)
      || address.username || address.password || address.port) {
    throw new Error('The release server supplied an invalid download address.');
  }
  return new Promise((resolve, reject) => {
    const headers = { 'User-Agent': 'setup-wefti' };
    https.get(address, { headers, signal }, response => {
      const status = response.statusCode;
      if ([301, 302, 303, 307, 308].includes(status) && redirects && response.headers.location) {
        response.resume();
        Promise.resolve().then(() => request(
          new URL(response.headers.location, address), redirects - 1, signal,
        )).then(resolve, reject);
      } else if (status === 200) {
        resolve(response);
      } else {
        response.resume();
        if (status === 404) resolve(null);
        else reject(new Error('The release server returned HTTP ' + status + '.'));
      }
    }).on('error', () => reject(new Error('The release request failed.')));
  });
}

async function readText(url, limit) {
  const response = await request(url);
  if (!response) return null;
  const chunks = [];
  let length = 0;
  for await (const chunk of response) {
    length += chunk.length;
    if (length > limit) throw new Error('Release metadata exceeds the size limit.');
    chunks.push(chunk);
  }
  return Buffer.concat(chunks).toString('utf8');
}

async function resolveVersion(requested, target) {
  if (requested !== 'latest') {
    if (!versionPattern.test(requested)) throw new Error('Invalid version input.');
    return requested.replace(/^v/, '');
  }
  const suffix = '-' + target + (process.platform === 'win32' ? '.zip' : '.tar.gz');
  for (const manifest of ['SHA256SUMS.txt', 'SHA256SUMS']) {
    const sums = await readText(releases + 'latest/download/' + manifest, 1024 * 1024);
    if (!sums) continue;
    for (const line of sums.split(/\r?\n/)) {
      const file = checksumLine(line)?.[2];
      if (file?.startsWith('wefti-') && file.endsWith(suffix)) {
        const version = file.slice(6, -suffix.length);
        if (versionPattern.test(version)) return version.replace(/^v/, '');
      }
    }
  }
  throw new Error('The latest release did not list an archive for this runner.');
}

function releaseTarget() {
  const arch = { arm64: 'aarch64', x64: 'x86_64' }[process.arch];
  const platform = { darwin: 'apple-darwin', linux: 'unknown-linux-gnu', win32: 'pc-windows-msvc' }[process.platform];
  if (!arch || !platform) throw new Error('Wefti has no release for this runner.');
  return arch + '-' + platform;
}

async function releaseDigest(url, archive) {
  for (const file of ['SHA256SUMS.txt', 'SHA256SUMS', archive + '.sha256']) {
    const sums = await readText(url + file, 1024 * 1024);
    if (sums === null) continue;
    for (const line of sums.split(/\r?\n/)) {
      const match = checksumLine(line);
      if (match && match[2] === archive) return match[1].toLowerCase();
    }
  }
  throw new Error('The release did not supply a SHA-256 checksum for this archive.');
}

function checksumLine(line) {
  return /^([0-9a-fA-F]{64})[ \t]+\*?(.+)$/.exec(line);
}

async function downloadArchive(url, file, expected) {
  const response = await request(url);
  if (!response) throw new Error('The release archive is unavailable.');
  const digest = createHash('sha256');
  let bytes = 0;
  const hash = new Transform({
    transform(chunk, _, done) {
      bytes += chunk.length;
      if (bytes > 512 * 1024 * 1024) {
        done(new Error('The release archive exceeds the size limit.'));
        return;
      }
      digest.update(chunk);
      done(null, chunk);
    },
  });
  await pipeline(response, hash, fs.createWriteStream(file, { flags: 'wx', mode: 0o600 }));
  if (digest.digest('hex') !== expected) throw new Error('The release archive checksum does not match.');
}

async function install(version, target, runnerTemp, prefix, dropIn, checksum) {
  const archiveRoot = 'wefti-' + version + '-' + target;
  const archive = archiveRoot + (process.platform === 'win32' ? '.zip' : '.tar.gz');
  const url = releases + 'download/' + encodeURIComponent('v' + version) + '/';
  const temporary = fs.mkdtempSync(path.join(runnerTemp, 'setup-wefti-'));
  try {
    const archivePath = path.join(temporary, archive);
    const expected = checksum || await releaseDigest(url, archive);
    await downloadArchive(url + encodeURIComponent(archive), archivePath, expected);
    try {
      const tar = process.platform === 'win32'
        ? path.join(process.env.SystemRoot || 'C:\\Windows', 'System32', 'tar.exe')
        : 'tar';
      execFileSync(tar, ['-xf', archivePath, '-C', temporary], { stdio: 'ignore', timeout: 120_000 });
    } catch {
      throw new Error('Could not extract the Wefti release archive.');
    }
    const extracted = path.join(temporary, archiveRoot);
    const exe = process.platform === 'win32' ? '.exe' : '';
    if (!fs.statSync(path.join(extracted, 'bin', 'wefti' + exe), { throwIfNoEntry: false })?.isFile()) {
      throw new Error('The Wefti release archive has no Wefti executable.');
    }
    if (!dropIn) {
      for (const tool of ['cmake', 'ctest', 'cpack', 'ccmake']) {
        fs.rmSync(path.join(extracted, 'bin', tool + exe), { force: true });
      }
    }
    fs.mkdirSync(prefix, { recursive: true });
    fs.cpSync(extracted, prefix, { recursive: true, verbatimSymlinks: true });
  } finally {
    fs.rmSync(temporary, { recursive: true, force: true });
  }
}

function setupCache(runnerTemp, trust, write, suffix) {
  const windows = process.platform === 'win32';
  const directory = path.join(
    windows ? (process.env.LOCALAPPDATA || process.env.USERPROFILE || os.homedir()) : runnerTemp,
    'wefti-actions-cache',
  );
  fs.mkdirSync(directory, { recursive: true, mode: 0o700 });
  if (!windows) fs.chmodSync(directory, 0o700);
  exportEnv('WEFTI_CACHE_DIR', directory);
  exportEnv('WEFTI_PROBE_CACHE', 'on');
  if (['pull_request_target', 'workflow_run'].includes(process.env.GITHUB_EVENT_NAME)) {
    exportEnv('WEFTI_CACHE_GHA', 'off');
    exportEnv('WEFTI_CACHE_REMOTE_WRITE', '0');
    return;
  }
  exportEnv('WEFTI_CACHE_GHA', 'auto');
  exportEnv('WEFTI_CACHE_REMOTE_TRUST', trust);
  if (suffix) exportEnv('WEFTI_CACHE_REMOTE_SCOPE', suffix);
  if (write === 'false') {
    exportEnv('WEFTI_CACHE_REMOTE_WRITE', '0');
  } else if (write === 'true') {
    exportEnv('WEFTI_CACHE_REMOTE_WRITE', '1');
  }
  for (const name of ['ACTIONS_RUNTIME_TOKEN', 'ACTIONS_RESULTS_URL', 'ACTIONS_CACHE_SERVICE_V2']) {
    const value = process.env[name];
    if (!value) continue;
    if (name === 'ACTIONS_RUNTIME_TOKEN') {
      process.stdout.write('::add-mask::' + oneLine(value).replace(/%/g, '%25') + '\n');
    }
    exportEnv(name, value);
  }
}

async function main() {
  const requested = input('version', 'latest');
  const checksum = input('sha256').toLowerCase();
  if (checksum && !/^[0-9a-f]{64}$/.test(checksum)) throw new Error('Invalid sha256 input.');
  const cache = choice('cache', 'true', ['true', 'false']) === 'true';
  const trust = choice('cache-trust', 'scoped', ['pinned', 'scoped', 'signed']);
  const write = choice('cache-write', 'auto', ['auto', 'true', 'false']);
  const dropIn = choice('drop-in', 'true', ['true', 'false']) === 'true';
  const suffix = input('cache-key-suffix');
  if (!/^[A-Za-z0-9._-]{0,128}$/.test(suffix)) throw new Error('Invalid cache-key-suffix input.');
  const requestedPrefix = input('install-prefix');
  const target = releaseTarget();
  const version = await resolveVersion(requested, target);
  const runnerTemp = process.env.RUNNER_TEMP || os.tmpdir();
  const toolCache = process.env.RUNNER_TOOL_CACHE || runnerTemp;
  const prefix = path.resolve(requestedPrefix || path.join(
    toolCache, 'wefti', version, target, dropIn ? 'with-aliases' : 'native',
  ));
  await install(version, target, runnerTemp, prefix, dropIn, checksum);
  append('GITHUB_PATH', path.join(prefix, 'bin'));
  append('GITHUB_OUTPUT', 'version=' + version);
  append('GITHUB_OUTPUT', 'prefix=' + prefix);
  append('GITHUB_OUTPUT', 'cache-hit=false');
  if (cache) setupCache(runnerTemp, trust, write, suffix);
  else exportEnv('WEFTI_CACHE_GHA', 'off');
}

main().catch(error => {
  const message = error instanceof Error ? error.message : 'Setup Wefti failed.';
  // Report only errors with fixed text. System errors can contain file paths.
  process.stderr.write((error?.code || /[\r\n]/.test(message) ? 'Setup Wefti failed.' : message) + '\n');
  process.exitCode = 1;
});
