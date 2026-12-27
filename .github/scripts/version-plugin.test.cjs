const assert = require('node:assert/strict');
const { mkdtempSync, mkdirSync, readFileSync, rmSync, writeFileSync } = require('node:fs');
const { tmpdir } = require('node:os');
const { join } = require('node:path');
const test = require('node:test');
const { prepare, validate } = require('./version-plugin.cjs');

const guiLock = (protocol, icons = protocol) =>
  `[[package]]\nname = "bkpr-file-icons"\nversion = "${icons}"\n\n[[package]]\nname = "bkpr-protocol"\nversion = "${protocol}"\n`;

function fixture(t) {
  const cwd = mkdtempSync(join(tmpdir(), 'bkpr-version-'));
  t.after(() => rmSync(cwd, { recursive: true, force: true }));
  const packages = ['bkpr', 'bkpr-server', 'bkpr-protocol', 'bkpr-file-icons'];
  const manifest = `[workspace]\nmembers = [${packages.map(name => `"crates/${name}"`).join(', ')}]\n\n[workspace.package]\nversion = "0.4.2"\n`;
  writeFileSync(join(cwd, 'Cargo.toml'), manifest);
  for (const name of packages) {
    mkdirSync(join(cwd, 'crates', name), { recursive: true });
    writeFileSync(join(cwd, 'crates', name, 'Cargo.toml'), `[package]\nname = "${name}"\nversion.workspace = true\n`);
  }
  const lock = [...packages, 'unrelated'].map(name => `[[package]]\nname = "${name}"\nversion = "0.4.2"\n`).join('\n');
  writeFileSync(join(cwd, 'Cargo.lock'), lock);
  mkdirSync(join(cwd, 'gui/rune'), { recursive: true });
  for (const file of ['gui/Cargo.lock', 'gui/rune/Cargo.lock']) {
    writeFileSync(join(cwd, file), guiLock('0.4.2'));
  }
  return { cwd, manifest, lock };
}

test('native workspace and daemon versions advance without changing dependencies or inherited manifests', t => {
  const { cwd } = fixture(t);
  prepare({}, { cwd, nextRelease: { version: '0.5.0' } });
  assert.match(readFileSync(join(cwd, 'Cargo.toml'), 'utf8'), /version = "0\.5\.0"/);
  const lock = readFileSync(join(cwd, 'Cargo.lock'), 'utf8');
  for (const name of ['bkpr', 'bkpr-server']) {
    assert.ok(lock.includes(`name = "${name}"\nversion = "0.5.0"`));
    assert.match(readFileSync(join(cwd, 'crates', name, 'Cargo.toml'), 'utf8'), /version\.workspace = true/);
  }
  assert.ok(lock.includes('name = "unrelated"\nversion = "0.4.2"'));
  for (const file of ['gui/Cargo.lock', 'gui/rune/Cargo.lock']) {
    const path = join(cwd, file);
    const updated = readFileSync(path, 'utf8');
    assert.equal(updated, guiLock('0.5.0'));
    validate(cwd, '0.5.0');
    for (const stale of [guiLock('0.4.2', '0.5.0'), guiLock('0.5.0', '0.4.2')]) {
      writeFileSync(path, stale);
      assert.throws(() => validate(cwd, '0.5.0'), error => error.message.startsWith(`${file}: `));
    }
    writeFileSync(path, updated);
  }
});

test('missing workspace lock entry fails before either version file changes', t => {
  const { cwd, manifest } = fixture(t);
  const lock = '[[package]]\nname = "bkpr"\nversion = "0.4.2"\n';
  writeFileSync(join(cwd, 'Cargo.lock'), lock);
  assert.throws(() => prepare({}, { cwd, nextRelease: { version: '0.5.0' } }), /expected one workspace package bkpr-server/);
  assert.equal(readFileSync(join(cwd, 'Cargo.toml'), 'utf8'), manifest);
  assert.equal(readFileSync(join(cwd, 'Cargo.lock'), 'utf8'), lock);
});

for (const version of ['1.0.0', '0.5', '0.05.0', '0.5.0junk']) {
  test(`invalid automatic version ${version} fails before reading or writing files`, () => {
    assert.throws(() => prepare({}, { cwd: '/nonexistent-bkpr-version-fixture', nextRelease: { version } }), /must remain in 0\.x/);
  });
}
