#!/usr/bin/env node
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { cpSync, existsSync, mkdirSync, mkdtempSync, readFileSync, renameSync, rmSync, writeFileSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const output = resolve(process.argv[2] ?? join(root, 'dist/dsh'));
mkdirSync(join(root, 'target'), { recursive: true });
const work = mkdtempSync(join(root, 'target/dsh-package.'));
const env = { ...process.env, TMPDIR: work, npm_config_cache: join(work, 'npm-cache') };
const manifest = path => JSON.parse(readFileSync(join(path, 'package.json'), 'utf8'));
const writeJSON = (path, value) => writeFileSync(path, `${JSON.stringify(value, null, 2)}\n`);

function pack(directory) {
  const result = execFileSync('npm', ['pack', '--silent', '--ignore-scripts', '--pack-destination', work], {
    cwd: directory, env, encoding: 'utf8', stdio: ['ignore', 'pipe', 'inherit'],
  });
  const archive = join(work, result.trim());
  if (!result.trim().endsWith('.tgz') || !existsSync(archive)) {
    throw new Error(`npm pack did not produce a package for ${directory}`);
  }
  return archive;
}

try {
  // Existing component build scripts run sequentially before packaging.
  execFileSync('bash', [join(root, 'CensorGuard/scripts/build-dsh-plugin.sh')], { env, stdio: 'inherit' });
  execFileSync('bash', [join(root, 'CensorPrivate/scripts/build-dsh-plugin.sh')], { env, stdio: 'inherit' });

  const scopeSource = join(root, 'CensorScope/plugins');
  const scope = join(work, 'scope');
  mkdirSync(scope);
  cpSync(join(scopeSource, 'censorscope-host/lib'), join(scope, 'host'), { recursive: true });
  cpSync(join(scopeSource, 'agentcensor-session-proxy/lib'), join(scope, 'session-proxy'), { recursive: true });
  cpSync(join(scopeSource, 'censorscope-ui/lib'), join(scope, 'ui'), { recursive: true });
  cpSync(join(root, 'LICENSE'), join(scope, 'LICENSE'));
  const proxy = manifest(join(scopeSource, 'agentcensor-session-proxy'));
  const ui = manifest(join(scopeSource, 'censorscope-ui'));
  writeJSON(join(scope, 'package.json'), {
    name: 'censorscope-dsh', version: proxy.version, type: 'module', license: 'MulanPSL-2.0',
    main: './ui/index.js',
    exports: {
      '.': './ui/index.js', './host': './host/index.mjs',
      './session-proxy': './session-proxy/index.mjs', './client': './ui/client.js',
      './package.json': './package.json',
    },
    files: ['host', 'session-proxy', 'ui', 'cordis.patch.yml', 'LICENSE'],
    dependencies: proxy.dependencies,
    engines: { node: '>=24.9.0', dsh: '0.2.2-rc.1' },
    dsh: { bundle: { patch: './cordis.patch.yml' }, client: ui.dsh.client },
  });
  const clientPath = join(scope, 'ui/client.js');
  const client = readFileSync(clientPath, 'utf8');
  if (!client.includes('id: "censorscope-ui"')) throw new Error('CensorScope browser module ID is missing');
  writeFileSync(clientPath, client.replace('id: "censorscope-ui"', 'id: "censorscope-dsh"'));
  writeFileSync(join(scope, 'cordis.patch.yml'), `- id: agent-loop
  disabled: !!js "ctx.get('profileContext')?.name === 'web'"
- id: session-title-llm
  disabled: true
- insert:
    - id: censorscope-host
      name: 'censorscope-dsh/host'
    - id: agentcensor-session-proxy
      name: 'censorscope-dsh/session-proxy'
      disabled: !!js "ctx.get('profileContext')?.name !== 'web'"
    - id: censorscope-ui
      name: 'censorscope-dsh'
      disabled: !!js "ctx.get('profileContext')?.name !== 'web'"
`);

  const fsSource = join(root, 'CensorFs/integrations/deepseek-harness');
  const fs = join(work, 'fs');
  mkdirSync(fs);
  execFileSync('tar', ['-xzf', pack(fsSource), '-C', fs, '--strip-components=1']);
  cpSync(join(fsSource, 'event-exporter/src'), join(fs, 'event-exporter'), { recursive: true });
  const fsManifest = manifest(fs);
  fsManifest.files.push('event-exporter/');
  fsManifest.exports['./event-exporter'] = './event-exporter/index.js';
  writeJSON(join(fs, 'package.json'), fsManifest);
  writeFileSync(join(fs, 'cordis.patch.yml'), `${readFileSync(join(fs, 'cordis.patch.yml'), 'utf8')}
- insert:
    - id: event-exporter
      name: '@censorfs/deepseek-harness/event-exporter'
      config:
        socket: !!js 'process.env.DSH_EVENT_SOCKET ?? ""'
        enabled: !!js '!!process.env.DSH_EVENT_SOCKET'
`);

  const archives = [
    ['censorscope-dsh', scope],
    ['censorguard-dsh', join(root, 'CensorGuard/plugins/dsh-censorguard')],
    ['censorprivacy-dsh', join(root, 'CensorPrivate/plugins/dsh-censorprivacy')],
    ['censorfs-dsh', fs],
  ].map(([name, directory]) => ({
    archive: pack(directory), filename: `${name}-${manifest(directory).version}.tgz`,
  }));
  mkdirSync(output, { recursive: true });
  const checksums = [];
  for (const { archive, filename } of archives) {
    const bytes = readFileSync(archive);
    const pending = join(output, `.${filename}.${process.pid}`);
    writeFileSync(pending, bytes);
    renameSync(pending, join(output, filename));
    checksums.push(`${createHash('sha256').update(bytes).digest('hex')}  ${filename}`);
    console.log(join(output, filename));
  }
  writeFileSync(join(output, 'SHA256SUMS'), `${checksums.join('\n')}\n`);
  for (const { archive, filename } of archives) {
    const previousName = archive.slice(archive.lastIndexOf('/') + 1);
    if (previousName !== filename) rmSync(join(output, previousName), { force: true });
  }
} finally {
  rmSync(work, { recursive: true, force: true });
}
