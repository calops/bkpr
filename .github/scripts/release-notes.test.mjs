import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { chmodSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import test from 'node:test';

const script = fileURLToPath(new URL('release-notes.mjs', import.meta.url));
const changelog = '# Changelog\n\n## [1.2.0](x) (2026-01-02)\n\n* new\n\n## 1.1.0\n\n* old\n';

function notes(t, tag) {
  const cwd = mkdtempSync(join(tmpdir(), 'bkpr-notes-'));
  t.after(() => rmSync(cwd, { recursive: true, force: true }));
  mkdirSync(join(cwd, 'bin'));
  writeFileSync(join(cwd, 'CHANGELOG.md'), changelog);
  writeFileSync(join(cwd, 'bin/gh'), '#!/bin/sh\necho "generated notes"\n');
  chmodSync(join(cwd, 'bin/gh'), 0o755);
  const env = { ...process.env, PATH: `${join(cwd, 'bin')}:${process.env.PATH}`, GITHUB_REPOSITORY: 'x/y' };
  const result = spawnSync(process.execPath, [resolve(script), tag], { cwd, env, encoding: 'utf8' });
  assert.equal(result.status, 0, result.stderr);
  return result.stdout;
}

const section = '## [1.2.0](x) (2026-01-02)\n\n* new\n';

test('a release shows its changelog', (t) => {
  assert.equal(notes(t, 'v1.2.0'), section);
});

test('a preview tag gets generated notes', (t) => {
  assert.equal(notes(t, 'v1.3.0-rc.1'), 'generated notes\n');
});
