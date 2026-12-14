import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { spawn, spawnSync } from 'node:child_process';
import { createServer } from 'node:http';
import { access, mkdtemp, readFile, rm, stat } from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { checkReleaseAssets } from './check-release-assets.mjs';
import { targetFor } from './install-binary.mjs';

const [packageTarballArg, binaryArg] = process.argv.slice(2);
assert(packageTarballArg && binaryArg, 'Usage: node scripts/assert-npm-install.mjs <package-tarball> <native-binary>');
const packageTarball = path.resolve(packageTarballArg);
const nativeBinary = path.resolve(binaryArg);
const packageManifest = JSON.parse(await readFile(new URL('../package.json', import.meta.url), 'utf8'));
const targets = ['darwin-arm64', 'darwin-x64', 'linux-arm64', 'linux-x64', 'win32-x64'];
const target = targetFor(process.platform, process.arch);
const assetNames = targets.map((item) => `noesora-${item}${item === 'win32-x64' ? '.exe' : ''}`);
const assetName = `noesora-${target}${process.platform === 'win32' ? '.exe' : ''}`;
const binaryName = process.platform === 'win32' ? 'noesora.exe' : 'noesora';
const bytes = await readFile(nativeBinary);
assert(bytes.length > 0, 'Release fixture binary must not be empty');
const digest = createHash('sha256').update(bytes).digest('hex');
const tarballBytes = await readFile(packageTarball);
const tarballIntegrity = `sha512-${createHash('sha512').update(tarballBytes).digest('base64')}`;
assert.throws(() => targetFor('freebsd', 'x64'), /Unsupported target/);

const requests = [];
const checksumFor = (mode, name) => mode === 'bad' && name === assetName ? '0'.repeat(64) : digest;
const checksumManifest = (mode) => assetNames.map((name) => `${checksumFor(mode, name)}  ${name}`).join('\n') + '\n';
const server = createServer((request, response) => {
  const url = new URL(request.url || '/', 'http://127.0.0.1');
  requests.push({ method: request.method, path: url.pathname });
  const serverAddress = server.address();
  assert(serverAddress && typeof serverAddress === 'object');
  const loopbackBase = `http://127.0.0.1:${serverAddress.port}`;
  const tarballPath = `/npm/noesora/-/noesora-${packageManifest.version}.tgz`;
  if (request.method === 'GET' && url.pathname === '/npm/noesora') {
    const versionManifest = {
      ...packageManifest,
      dist: { tarball: `${loopbackBase}${tarballPath}`, integrity: tarballIntegrity },
    };
    response.writeHead(200, { 'content-type': 'application/json' }).end(JSON.stringify({
      _id: 'noesora',
      name: 'noesora',
      'dist-tags': { latest: packageManifest.version },
      versions: { [packageManifest.version]: versionManifest },
      time: { [packageManifest.version]: new Date().toISOString() },
    }));
    return;
  }
  if (request.method === 'GET' && url.pathname === tarballPath) {
    response.writeHead(200, { 'content-type': 'application/octet-stream' }).end(tarballBytes);
    return;
  }
  const [mode, name] = url.pathname.split('/').filter(Boolean);
  if (!['good', 'bad', 'missing'].includes(mode) || request.method !== 'GET') {
    response.writeHead(404).end();
    return;
  }
  if (name === 'SHA256SUMS') {
    response.writeHead(200, { 'content-type': 'text/plain' }).end(checksumManifest(mode));
    return;
  }
  if (mode === 'missing' && name === assetName) {
    response.writeHead(404).end();
    return;
  }
  if (assetNames.includes(name)) {
    response.writeHead(200, { 'content-type': 'application/octet-stream' }).end(bytes);
    return;
  }
  response.writeHead(404).end();
});
await new Promise((resolve, reject) => {
  server.once('error', reject);
  server.listen(0, '127.0.0.1', resolve);
});
const address = server.address();
assert(address && typeof address === 'object');
const releaseBase = `http://127.0.0.1:${address.port}`;
const tempRoot = await mkdtemp(path.join(os.tmpdir(), 'noesora-npm-install-'));

function runNpmInstall(prefix, mode) {
  return runCommand('npm', [
    'install', '--global', '--prefix', prefix, '--registry', `${releaseBase}/npm`, '--no-save', '--no-audit', '--no-fund',
    '--ignore-scripts=false', '--allow-scripts=noesora', `noesora@${packageManifest.version}`,
  ], { NOESORA_RELEASE_BASE_URL: `${releaseBase}/${mode}` }, process.platform === 'win32');
}

function installedPackageRoot(prefix) {
  return process.platform === 'win32'
    ? path.join(prefix, 'node_modules', 'noesora')
    : path.join(prefix, 'lib', 'node_modules', 'noesora');
}

function runCommand(command, args, env, shell = false) {
  return new Promise((resolve, reject) => {
    const child = spawn(command, args, {
      shell,
      env: { ...process.env, ...env },
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    let output = '';
    child.stdout.setEncoding('utf8').on('data', (chunk) => { output += chunk; });
    child.stderr.setEncoding('utf8').on('data', (chunk) => { output += chunk; });
    child.once('error', reject);
    child.once('close', (status) => resolve({ status, output }));
  });
}

function runInstalled(launcher, args, { env, input } = {}) {
  const result = spawnSync(process.execPath, [launcher, ...args], {
    encoding: 'utf8',
    env: { ...process.env, ...env },
    input,
    timeout: 20_000,
  });
  assert.ifError(result.error);
  return result;
}

function assertRunSucceeded(result, label) {
  assert.equal(
    result.status,
    0,
    `${label} failed:\nstdout:\n${result.stdout}\nstderr:\n${result.stderr}`,
  );
}

try {
  await checkReleaseAssets({ baseUrl: `${releaseBase}/good` });
  await assert.rejects(checkReleaseAssets({ baseUrl: `${releaseBase}/missing` }), /Release asset is unavailable/);

  const goodPrefix = path.join(tempRoot, 'good');
  const goodInstall = await runNpmInstall(goodPrefix, 'good');
  assert.equal(goodInstall.status, 0, goodInstall.output);
  assert.doesNotMatch(goodInstall.output, /install scripts not yet covered/i);

  const packageRoot = installedPackageRoot(goodPrefix);
  const launcher = path.join(packageRoot, 'bin', 'noesora.js');
  const installedBinary = path.join(packageRoot, 'vendor', target, binaryName);
  const versionResult = spawnSync(process.execPath, [launcher, '--version'], { encoding: 'utf8' });
  assert.equal(versionResult.status, 0, versionResult.stderr || versionResult.error?.message);
  assert.equal(versionResult.stdout.trim(), `noesora ${packageManifest.version}`);
  const invalidResult = spawnSync(process.execPath, [launcher, '--noesora-test-invalid-option'], { encoding: 'utf8' });
  assert.equal(invalidResult.status, 2, invalidResult.stderr || 'Native CLI exit code must be preserved');
  assert.match(invalidResult.stderr, /error/i);
  if (process.platform !== 'win32') {
    assert.notEqual((await stat(installedBinary)).mode & 0o111, 0, 'Installed binary must be executable');
  }

  const shimPath = process.platform === 'win32'
    ? path.join(goodPrefix, 'noesora.cmd')
    : path.join(goodPrefix, 'bin', 'noesora');
  await access(shimPath);
  if (process.platform !== 'win32') {
    const shimVersion = spawnSync(shimPath, ['--version'], { encoding: 'utf8' });
    assert.equal(shimVersion.status, 0, shimVersion.stderr || shimVersion.error?.message);
    assert.equal(shimVersion.stdout.trim(), `noesora ${packageManifest.version}`);
  }
  const marketplacePath = path.join(packageRoot, '.claude-plugin', 'marketplace.json');
  const pluginManifestPath = path.join(packageRoot, 'plugins', 'claude-code', '.claude-plugin', 'plugin.json');
  const pluginMcpPath = path.join(packageRoot, 'plugins', 'claude-code', '.mcp.json');
  await access(marketplacePath);
  await access(pluginManifestPath);
  await access(pluginMcpPath);
  await access(path.join(packageRoot, 'docs', 'mcp.md'));
  const pluginManifest = JSON.parse(await readFile(pluginManifestPath, 'utf8'));
  assert.equal(pluginManifest.version, packageManifest.version);

  const requestsAfterInstall = requests.length;
  const localHome = path.join(tempRoot, 'local-home');
  const localEnv = { NOESORA_HOME: localHome, HOME: localHome, USERPROFILE: localHome };
  const initResult = runInstalled(launcher, ['init'], { env: localEnv });
  assertRunSucceeded(initResult, 'installed init');
  assert.match(initResult.stdout, /Initialized Noesora store/);

  const statusResult = runInstalled(launcher, ['status'], { env: localEnv });
  assertRunSucceeded(statusResult, 'installed status');
  assert.match(statusResult.stdout, /0 sessions/);
  assert.match(statusResult.stdout, /0 records/);

  const jsonStatusResult = runInstalled(launcher, ['--json', 'status'], { env: localEnv });
  assertRunSucceeded(jsonStatusResult, 'installed JSON status');
  const jsonStatus = JSON.parse(jsonStatusResult.stdout);
  assert.equal(jsonStatus.ok, true);

  const noteResult = runInstalled(
    launcher,
    ['note', '--title', 'Install check', 'Local', 'install', 'evidence.'],
    { env: localEnv },
  );
  assertRunSucceeded(noteResult, 'installed note write');
  assert.match(noteResult.stdout, /Wrote note /);

  const searchResult = runInstalled(launcher, ['search', 'install evidence', '--mode', 'text'], { env: localEnv });
  assertRunSucceeded(searchResult, 'installed text search');
  assert.match(searchResult.stdout, /Local install evidence\./);
  assert.match(searchResult.stdout, /Hash: sha256:[0-9a-f]{64}/);

  const mcpInput = [
    {
      jsonrpc: '2.0',
      id: 1,
      method: 'initialize',
      params: {
        protocolVersion: '2025-06-18',
        capabilities: {},
        clientInfo: { name: 'npm-install-smoke', version: '1' },
      },
    },
    { jsonrpc: '2.0', method: 'notifications/initialized' },
    { jsonrpc: '2.0', id: 2, method: 'tools/list', params: {} },
  ].map((message) => JSON.stringify(message)).join('\n') + '\n';
  const mcpResult = runInstalled(launcher, ['mcp'], { env: localEnv, input: mcpInput });
  assertRunSucceeded(mcpResult, 'installed MCP initialize');
  assert.equal(mcpResult.stderr, '');
  const mcpLines = mcpResult.stdout.trim().split(/\r?\n/).filter(Boolean);
  assert.equal(mcpLines.length, 2, `unexpected MCP stdout frames: ${mcpResult.stdout}`);
  const initializeResponse = JSON.parse(mcpLines[0]);
  assert.equal(initializeResponse.jsonrpc, '2.0');
  assert.equal(initializeResponse.id, 1);
  assert.equal(typeof initializeResponse.result?.capabilities?.tools, 'object');
  assert.match(initializeResponse.result?.instructions ?? '', /Noesora local archive/);
  const toolsResponse = JSON.parse(mcpLines[1]);
  assert.equal(toolsResponse.id, 2);
  const ownerToolNames = toolsResponse.result.tools.map((tool) => tool.name).sort();
  assert.deepEqual(ownerToolNames, ['handoff', 'note', 'query', 'search', 'session_list', 'session_read']);

  assert.equal(
    requests.length,
    requestsAfterInstall,
    'installed local CLI and MCP flows must not download release assets at runtime',
  );
  assert(requests.some(({ method, path: requestPath }) => method === 'GET' && requestPath === `/good/SHA256SUMS`));
  assert(requests.some(({ method, path: requestPath }) => method === 'GET' && requestPath === `/good/${assetName}`));

  const badPrefix = path.join(tempRoot, 'bad');
  const badInstall = await runNpmInstall(badPrefix, 'bad');
  assert.notEqual(badInstall.status, 0, 'Install must reject a checksum mismatch');
  assert.match(badInstall.output, /SHA-256 mismatch/i);
  await assert.rejects(access(path.join(installedPackageRoot(badPrefix), 'vendor', target, binaryName)), { code: 'ENOENT' });

  const missingPrefix = path.join(tempRoot, 'missing');
  const missingInstall = await runNpmInstall(missingPrefix, 'missing');
  assert.notEqual(missingInstall.status, 0, 'Install must reject an unavailable binary asset');
  assert.match(missingInstall.output, /Binary download failed with HTTP 404/i);
  await assert.rejects(access(path.join(installedPackageRoot(missingPrefix), 'vendor', target, binaryName)), { code: 'ENOENT' });
  console.log(`npm install smoke passed for ${target}; global shim, native version, checksum, plugin files, local CLI flow, owner MCP initialize/tools list, missing asset, and network-free launcher paths were checked.`);
} finally {
  await new Promise((resolve) => server.close(resolve));
  await rm(tempRoot, { recursive: true, force: true });
}
