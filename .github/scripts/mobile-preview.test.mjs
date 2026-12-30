import assert from 'node:assert/strict';
import { execFileSync, spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { cpSync, existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { delimiter, dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import test from 'node:test';
import { load } from 'js-yaml';

const root = resolve(dirname(fileURLToPath(import.meta.url)), '../..');
const workflow = load(readFileSync(join(root, '.github/workflows/mobile-preview.yml'), 'utf8'));
const steps = workflow.jobs.apk.steps;

// apksigner's public certificate digest from the published v0.23.0 build:
// https://github.com/calops/bkpr/actions/runs/51850199571/job/160301024608
const releaseSigner = 'cb8f0222ed67417e650d342f1f1c681bb5fd40e03806c402e962c0805cd3d69f';

function runStep(name) {
  const step = steps.find(step => step.name === name);
  assert.equal(typeof step?.run, 'string', `missing APK workflow script: ${name}`);
  return step;
}

function workflowBoolean(condition, inputs) {
  if (typeof condition === 'boolean') return condition;
  const expression = condition.match(/^\s*\$\{\{(.*)\}\}\s*$/s)?.[1] ?? condition;
  // The gates here use boolean literals and typed inputs; an absent input is falsey.
  return expression.split('||').some(clause => clause.split('&&').every(term => {
    const atom = term.trim().match(/^(!\s*)?(true|false|inputs\.([\w-]+))$/);
    assert.ok(atom, `unsupported APK workflow condition: ${condition}`);
    const [, negate, value, input] = atom;
    const enabled = input ? inputs[input] === true : value === 'true';
    return negate ? !enabled : enabled;
  }));
}

function fixture(t) {
  const cwd = mkdtempSync(join(tmpdir(), 'bkpr-mobile-'));
  t.after(() => rmSync(cwd, { recursive: true, force: true }));
  // Like GitHub's default shell, and with nothing of the caller's environment but PATH.
  const shell = (program, env) => spawnSync('bash', ['--noprofile', '--norc', '-e', '-c', program], {
    cwd, env: { PATH: process.env.PATH, ...env }, encoding: 'utf8',
  });
  const run = (name, env) => {
    const step = runStep(name);
    return shell(step.run, { ...step.env, ...env });
  };
  return { cwd, shell, run };
}

function versionFixture(t) {
  const f = fixture(t);
  mkdirSync(join(f.cwd, 'gui/rune'), { recursive: true });
  cpSync(join(root, 'gui/rune/variant.sh'), join(f.cwd, 'gui/rune/variant.sh'));
  const setVersion = version => writeFileSync(join(f.cwd, 'Cargo.toml'), `[workspace.package]\nversion = "${version}"\n`);
  return { ...f, setVersion };
}

function checkRef(t, version, expected, type, name) {
  const f = versionFixture(t);
  f.setVersion(version);
  return f.run('Check the ref', { EXPECTED: expected, GITHUB_REF_TYPE: type, GITHUB_REF_NAME: name });
}

test('official Android version codes preserve upgrade order across component rollovers', t => {
  const f = versionFixture(t);
  // Slint releases through 0.23.0 shipped version code 1.
  for (const [version, code] of [
    ['0.24.0', 24_000], ['0.24.1', 24_001], ['0.24.999', 24_999], ['0.25.0', 25_000],
    ['0.999.999', 999_999], ['1.0.0', 1_000_000], ['1.23.4', 1_023_004],
  ]) {
    f.setVersion(version);
    const result = f.shell(`
      host_dir=gui/rune variant=official origin=ci
      source "$host_dir/variant.sh"
      printf '%s\\n' "$version_name" "$version_code"
    `);
    assert.equal(result.status, 0, result.stderr);
    assert.equal(result.stdout, `${version}\n${code}\n`);
  }
});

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
  for (const version of ['0.1000.0', '0.24.1000']) {
    const result = checkRef(t, version, 'tag', 'tag', `v${version}`);
    assert.notEqual(result.status, 0);
    assert.match(result.stderr, /does not contain one release version/);
  }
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

function apkFixture(t) {
  const f = versionFixture(t);
  f.setVersion('0.24.0');
  const write = (path, data, mode) => {
    const file = join(f.cwd, path);
    mkdirSync(dirname(file), { recursive: true });
    writeFileSync(file, data, { mode });
  };
  const exec = (path, body) => write(path, `#!/usr/bin/env bash\n${body}\n`, 0o755);

  // Run the real verifiers, with no build, Nix evaluation, or signing key.
  exec('bin/nix', `
    while (( $# )) && [[ $1 != -c ]]; do shift; done
    shift
    if [[ $1 == bash ]]; then shift; fi
    case "$1" in
      experiments/psychoscript-widget/android/build.sh|gui/rune/build-apk.sh|gui/rune/smoke/verify-apk.sh|gui/rune/smoke/verify-signed.sh)
        exec bash --noprofile --norc "$@" ;;
      *) exit 99 ;;
    esac
  `);
  exec('experiments/psychoscript-widget/android/build.sh', 'printf "%s\\n" "$1 $2" > widget-host');
  exec('gui/rune/build-apk.sh', `
    [[ $(< widget-host) == "$1 $2" ]] || { echo 'no widget host for this build' >&2; exit 1; }
    cp -- "$BUILD_INPUT" "$BUILT"
  `);
  for (const path of [
    'gui/rune/smoke/verify-apk.sh', 'gui/rune/smoke/verify-signed.sh', 'gui/android/apk.sh', 'nix/mobile-ndk.json',
  ]) {
    write(path, readFileSync(join(root, path)));
  }
  const { revision } = JSON.parse(readFileSync(join(root, 'nix/mobile-ndk.json'), 'utf8'));
  const tools = 'sdk/build-tools/35.0.0';
  write('sdk/platforms/android-37.0/android.jar', '');
  write('ndk/source.properties', `Pkg.Revision = ${revision}\n`);
  write(`${tools}/lib/d8.jar`, '');
  write(`${tools}/aapt2`, '');
  exec(`${tools}/zipalign`, 'exit 0');
  exec(`${tools}/apksigner`, `
    [[ $1 == verify ]] || exit 99
    printf '%s\\n' 'Verified using v2 scheme (APK Signature Scheme v2): true' \\
      'Verified using v3 scheme (APK Signature Scheme v3): true' 'Number of signers: 1' \\
      "Signer #1 certificate SHA-256 digest: $FIXTURE_SIGNER"
  `);

  const abi = 'arm64-v8a';
  const signed = `target/gui-android/bkpr-mobile-phone-test-${abi}.apk`;
  mkdirSync(join(f.cwd, dirname(signed)), { recursive: true });
  const unsigned = 'unsigned.apk';
  const env = {
    PATH: `${join(f.cwd, 'bin')}${delimiter}${process.env.PATH}`,
    ANDROID_HOME: join(f.cwd, 'sdk'), BKPR_ANDROID_NDK: join(f.cwd, 'ndk'), TMPDIR: f.cwd,
    ABI: abi, PROFILE: 'release', BUILT: unsigned, FIXTURE_SIGNER: releaseSigner,
  };
  const archive = (path, entries) => execFileSync('python3', ['-I', '-c', `
import json
import sys
import zipfile

with zipfile.ZipFile(sys.argv[1], "w") as archive:
    for name, content in json.loads(sys.argv[2]).items():
        archive.writestr(name, content)
`, path, JSON.stringify(entries)], { cwd: f.cwd });
  return { signed, unsigned, archive, run: (name, overrides) => f.run(name, { ...env, ...overrides }) };
}

test('a tagged release rejects an already signed build before signing', t => {
  const f = apkFixture(t);
  f.archive('repacked.apk', { 'classes.dex': 'original', 'META-INF/OLD.RSA': 'stale signature' });
  const result = f.run('Build offline and verify', { BUILD_INPUT: 'repacked.apk' });
  assert.notEqual(result.status, 0);
  assert.match(result.stderr, /FAIL no signature/);
});

test('only tagged releases publish a phone APK, after checking the released signer and verified contents', t => {
  const sign = runStep('Sign the tagged APK for phone testing');
  const verify = runStep('Verify the signed APK');
  const upload = steps.find(step => step.uses?.startsWith('actions/upload-artifact@')
    && step.with?.name?.startsWith('bkpr-mobile-phone-test-'));
  assert.ok(upload, 'missing phone APK upload');
  const release = { 'phone-test': true };
  const dispatchDefault = workflow.on.workflow_dispatch.inputs['unsigned-release'].default;
  for (const [mode, inputs, expected] of [
    ['tagged release', release, [sign.name, verify.name, 'upload']],
    ['reusable debug build', { 'phone-test': false }, []],
    ['default dispatch', { 'unsigned-release': dispatchDefault }, []],
    ['unsigned release dispatch', { 'unsigned-release': true }, []],
  ]) {
    const plan = steps
      .filter(step => (step === sign || step === verify || step === upload) && workflowBoolean(step.if ?? true, inputs))
      .map(step => step === upload ? 'upload' : step.name);
    assert.deepEqual(plan, expected, mode);
  }
  assert.equal(workflowBoolean(verify['continue-on-error'] ?? false, release), false, 'verification failure must block upload');

  const f = apkFixture(t);
  f.archive(f.unsigned, { 'classes.dex': 'original' });
  f.archive(f.signed, { 'classes.dex': 'original' });
  let result = f.run(verify.name);
  assert.equal(result.status, 0, result.stderr);

  result = f.run(verify.name, { FIXTURE_SIGNER: 'b'.repeat(64) });
  assert.notEqual(result.status, 0);
  assert.match(result.stderr, /FAIL the signature report lacks: Signer #1 certificate SHA-256 digest/);

  f.archive(f.signed, { 'classes.dex': 'changed' });
  result = f.run(verify.name);
  assert.notEqual(result.status, 0);
  assert.match(result.stderr, /FAIL signing changed .*classes\.dex/);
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
