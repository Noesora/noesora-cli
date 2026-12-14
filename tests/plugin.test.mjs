import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import test from 'node:test';

async function readJson(relativePath) {
  return JSON.parse(await readFile(new URL(`../${relativePath}`, import.meta.url), 'utf8'));
}

test('Claude Code marketplace exposes only the local Noesora plugin', async () => {
  const marketplace = await readJson('.claude-plugin/marketplace.json');
  assert.equal(marketplace.name, 'noesora-cli');
  assert.equal(marketplace.owner?.name, 'Noesora');
  assert.equal(marketplace.plugins.length, 1);
  assert.deepEqual(marketplace.plugins[0], {
    name: 'noesora',
    source: './plugins/claude-code',
    description: 'Owner-mode local Noesora memory through MCP: cited search, raw sessions, read-only SQL, and approved writes.',
  });
});

test('Claude Code plugin starts the installed CLI MCP server without network configuration', async () => {
  const packageManifest = await readJson('package.json');
  for (const packagedPath of [
    '.claude-plugin/marketplace.json',
    'plugins/claude-code/.claude-plugin/plugin.json',
    'plugins/claude-code/.mcp.json',
    'plugins/claude-code/README.md',
    'docs/mcp.md',
  ]) {
    assert.ok(packageManifest.files.includes(packagedPath), `${packagedPath} must ship in the npm package`);
  }
  const plugin = await readJson('plugins/claude-code/.claude-plugin/plugin.json');
  assert.equal(plugin.name, 'noesora');
  assert.equal(plugin.version, packageManifest.version);
  assert.equal(plugin.license, 'Apache-2.0');
  assert.equal(plugin.repository, 'https://github.com/Noesora/noesora-cli');

  const mcp = await readJson('plugins/claude-code/.mcp.json');
  assert.deepEqual(mcp, {
    mcpServers: {
      noesora: {
        command: 'noesora',
        args: ['mcp'],
      },
    },
  });
});
