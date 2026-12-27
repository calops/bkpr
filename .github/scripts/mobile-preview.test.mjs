import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { cpSync, existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import test from 'node:test';

const root = resolve(dirname(fileURLToPath(import.meta.url)), '../..');
const workflow = readFileSync(join(root, '.github/workflows/mobile-preview.yml'), 'utf8');

function script(name) {
  const step = workflow.split('\n      - ').find(step => step.startsWith(`name: ${name}\n`));
  return step.split('        run: |\n')[1].replace(/^ {10}/gm, '');
}

function fixture(t) {
  const cwd = mkdtempSync(join(tmpdir(), 'bkpr-mobile-'));
  t.after(() => rmSync(cwd, { recursive: true, force: true }));
  // Like GitHub's default shell, and with nothing of the caller's environment but PATH.
  const run = (name, env) => spawnSync('bash', ['--noprofile', '--norc', '-e', '-c', script(name)], {
    cwd, env: { PATH: process.env.PATH, ...env }, encoding: 'utf8',
  });
  return { cwd, run };
}

function checkRef(t, version, expected, type, name) {
  const f = fixture(t);
  mkdirSync(join(f.cwd, 'gui/rune'), { recursive: true });
  cpSync(join(root, 'gui/rune/variant.sh'), join(f.cwd, 'gui/rune/variant.sh'));
  writeFileSync(join(f.cwd, 'Cargo.toml'), `[workspace.package]\nversion = "${version}"\n`);
  return f.run('Check the ref', { EXPECTED: expected, GITHUB_REF_TYPE: type, GITHUB_REF_NAME: name });
}

test('a tagged build accepts only the tag of the app version', t => {
  for (const version of ['0.23.0', '0.24.0-rc.1']) {
    const result = checkRef(t, version, 'tag', 'tag', `v${version}`);
    assert.equal(result.status, 0, result.stderr);
  }
  for (const [version, tag] of [
    ['0.23.0', 'v0.23.1'], ['0.23.0', 'v0.23.0-rc.1'], ['0.23.0', '0.23.0'], ['0.23.0', 'v0.23.0+build'],
    ['0.23.0', 'unstable'], ['0.24.0-rc.1', 'v0.24.0'],
  ]) {
    const result = checkRef(t, version, 'tag', 'tag', tag);
    assert.notEqual(result.status, 0, `${tag} for ${version}`);
    assert.match(result.stderr, /does not match Android version/);
  }
});

test('a tagged build refuses a version that Android cannot order', t => {
  const result = checkRef(t, '0.1000.0', 'tag', 'tag', 'v0.1000.0');
  assert.notEqual(result.status, 0);
  assert.match(result.stderr, /does not contain one release version/);
});

test('signed builds need a tag and unsigned release builds need a branch', t => {
  assert.notEqual(checkRef(t, '0.23.0', 'tag', 'branch', 'v0.23.0').status, 0);
  assert.notEqual(checkRef(t, '0.23.0', 'branch', 'tag', 'v0.23.0').status, 0);
  assert.equal(checkRef(t, '0.23.0', 'branch', 'branch', 'feat/x').status, 0);
});

test('signing reaches the signer only for a tag with both secrets', t => {
  const f = fixture(t);
  const tools = join(f.cwd, 'sdk/build-tools/35.0.0');
  const signed = join(f.cwd, 'signed');
  mkdirSync(tools, { recursive: true });
  writeFileSync(join(tools, 'apksigner'), '#!/usr/bin/env bash\nprintf "%s\\n" "$@" > "$SIGNER_LOG"\n', { mode: 0o755 });
  const secrets = { KEYSTORE_B64: 'Zml4dHVyZQ==', KEYSTORE_PASSWORD: 'fixture' };
  const sign = env => f.run('Sign the tagged APK for phone testing', {
    ABI: 'arm64-v8a', ANDROID_HOME: join(f.cwd, 'sdk'), RUNNER_TEMP: f.cwd, BUILT: 'unsigned.apk', SIGNER_LOG: signed,
    GITHUB_REF_TYPE: 'tag', ...secrets, ...env,
  });
  const keystores = () => readdirSync(f.cwd).filter(name => name.startsWith('android-test.'));

  for (const [env, message] of [
    [{ GITHUB_REF_TYPE: 'branch' }, /^$/],
    [{ KEYSTORE_B64: '' }, /Missing Android phone-test keystore\n/],
    [{ KEYSTORE_PASSWORD: '' }, /Missing Android phone-test keystore password\n/],
  ]) {
    const result = sign(env);
    assert.notEqual(result.status, 0);
    assert.match(result.stderr, message);
    assert.equal(existsSync(signed), false);
    assert.deepEqual(keystores(), []);
  }

  const result = sign({});
  assert.equal(result.status, 0, result.stderr);
  assert.match(readFileSync(signed, 'utf8'), /^sign\n/);
  assert.deepEqual(keystores(), []);
});

test('the unsigned release reports the same size and hash in the log and the summary', t => {
  const f = fixture(t);
  const apk = 'not really an APK';
  const summary = join(f.cwd, 'summary');
  writeFileSync(join(f.cwd, 'unsigned.apk'), apk);
  const result = f.run('Record the unsigned release', { BUILT: 'unsigned.apk', GITHUB_SHA: 'abc', GITHUB_STEP_SUMMARY: summary });
  assert.equal(result.status, 0, result.stderr);
  assert.ok(result.stdout.includes(`${apk.length} bytes, SHA-256 ${createHash('sha256').update(apk).digest('hex')}`));
  assert.equal(readFileSync(summary, 'utf8'), result.stdout);
});
