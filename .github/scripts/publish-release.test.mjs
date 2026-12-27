import assert from 'node:assert/strict';
import { execFileSync, spawnSync } from 'node:child_process';
import { mkdtempSync, mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import test from 'node:test';

const root = resolve(dirname(fileURLToPath(import.meta.url)), '../..');
const cli = join(root, '.github/scripts/tag-release.mjs');

// Crates of ours that Rune's lock records, one of them outside the root workspace, and one of another project.
function runeLock({ protocol = '0.1.0', icons = protocol, source = '', extra = '' } = {}) {
  return `[[package]]\nname = "bkpr-file-icons"\nversion = "${icons}"\n\n[[package]]\nname = "bkpr-mobile-rune"\nversion = "0.1.0"\n\n[[package]]\nname = "bkpr-protocol"\nversion = "${protocol}"\n${source}\n[[package]]\nname = "other"\nversion = "0.1.0"\nsource = "registry+https://example.invalid"\n${extra}`;
}

function fixture(t) {
  const directory = mkdtempSync(join(tmpdir(), 'bkpr-release-'));
  t.after(() => rmSync(directory, { recursive: true, force: true }));
  const cwd = join(directory, 'work');
  const remote = join(directory, 'remote.git');
  const bin = join(directory, 'bin');
  for (const path of [cwd, bin, join(directory, 'home')]) mkdirSync(path);
  const env = {
    PATH: `${bin}:${process.env.PATH}`,
    HOME: join(directory, 'home'),
    GIT_CONFIG_NOSYSTEM: '1',
    GIT_CONFIG_GLOBAL: '/dev/null',
    GIT_ALLOW_PROTOCOL: 'file',
    GIT_AUTHOR_NAME: 'Release fixture',
    GIT_AUTHOR_EMAIL: 'release@example.invalid',
    GIT_COMMITTER_NAME: 'Release fixture',
    GIT_COMMITTER_EMAIL: 'release@example.invalid',
    RELEASE_TYPE: 'patch',
    FIXTURE_REMOTE: remote,
    DISPATCH_LOG: join(directory, 'dispatch.log'),
    DISPATCH_TAG: join(directory, 'dispatch-tag'),
  };
  const git = (...args) => execFileSync('git', args, { cwd, env, encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] }).trim();
  git('init', '--bare', '--initial-branch=main', remote);
  git('init', '--initial-branch=main');
  git('remote', 'add', 'origin', remote);
  // Keep real release-note URL generation, but forbid every network transport.
  const repositoryUrl = 'https://release-fixture.invalid/fixture/bkpr';
  git('config', `url.file://${remote}.insteadOf`, repositoryUrl);
  writeFileSync(join(cwd, 'release.config.cjs'), `
const config = require(${JSON.stringify(join(root, '.github/release.config.cjs'))});
config.repositoryUrl = ${JSON.stringify(repositoryUrl)};
module.exports = config;
`);
  const packages = ['bkpr', 'bkpr-client', 'bkpr-tui-framework', 'bkpr-server', 'bkpr-core', 'bkpr-protocol', 'bkpr-file-icons', 'bkpr-terminal-engine'];
  writeFileSync(join(cwd, 'Cargo.toml'), `[workspace]\nmembers = [${packages.map(name => `"crates/${name}"`).join(', ')}]\n\n[workspace.package]\nversion = "0.1.0"\n`);
  for (const name of packages) {
    mkdirSync(join(cwd, 'crates', name), { recursive: true });
    writeFileSync(join(cwd, 'crates', name, 'Cargo.toml'), `[package]\nname = "${name}"\nversion.workspace = true\n`);
  }
  writeFileSync(join(cwd, 'Cargo.lock'), packages.map(name => `[[package]]\nname = "${name}"\nversion = "0.1.0"\n`).join('\n'));
  mkdirSync(join(cwd, 'gui'));
  writeFileSync(join(cwd, 'gui/Cargo.lock'), runeLock());
  mkdirSync(join(cwd, 'gui/rune'));
  writeFileSync(join(cwd, 'gui/rune/Cargo.lock'), runeLock());
  writeFileSync(join(cwd, 'flake.nix'), 'version = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).workspace.package.version;\n');
  writeFileSync(join(cwd, 'CHANGELOG.md'), '# Changelog\n\n## 0.1.0\n');
  git('add', '.');
  git('commit', '-m', 'feat: initial fixture');
  git('tag', 'v0.1.0');
  git('commit', '--allow-empty', '-m', 'test: synchronize fixture startup');
  git('push', '--tags', '--set-upstream', 'origin', 'main');
  const head = git('rev-parse', 'HEAD');
  writeFileSync(join(remote, 'hooks/update'), `#!/bin/sh
case "$1" in
  refs/heads/main) [ "\${ALLOW_MAIN:-}" = 1 ] || exit 1 ;;
  refs/tags/*) if [ "\${REJECT_TAG:-}" = 1 ]; then exit 1; fi ;;
esac
`, { mode: 0o755 });
  writeFileSync(join(bin, 'gh'), `#!/bin/sh
set -eu
if [ "$1" = pr ]; then
  case "$2" in
    list) echo "\${RELEASE_PRS:-[]}" ;;
    create|edit) printf '%s\\n' "$@" > "$DISPATCH_LOG.pr" ;;
    *) exit 2 ;;
  esac
  exit
fi
git --git-dir="$FIXTURE_REMOTE" rev-parse "refs/tags/$5" > "$DISPATCH_TAG"
printf '%s\\n' "$@" > "$DISPATCH_LOG"
[ "\${FAIL_DISPATCH:-}" != 1 ]
`, { mode: 0o755 });
  const run = (...args) => spawnSync(process.execPath, [cli, ...args], { cwd, env, encoding: 'utf8' });
  const remoteRef = ref => git('--git-dir', remote, 'rev-parse', '--verify', ref);
  const noRemoteRef = ref => assert.throws(() => remoteRef(ref));
  const publish = (sha, version = '0.1.1') => run('--publish-merged', version, sha);
  function merge(version = '0.1.1') {
    git('fetch', 'origin', `refs/heads/bkpr-release/v${version}`);
    git('reset', '--hard', 'origin/main');
    git('merge', '--squash', 'FETCH_HEAD');
    git('commit', '-m', `chore(release): ${version} (#123)`);
    env.ALLOW_MAIN = '1';
    git('push', 'origin', 'main');
    delete env.ALLOW_MAIN;
    return remoteRef('refs/heads/main');
  }
  return { cwd, remote, env, git, head, run, remoteRef, noRemoteRef, merge, publish };
}

function succeeds(result) {
  assert.equal(result.status, 0, result.stdout + result.stderr);
}

test('preparation opens a PR without touching protected main or tagging', t => {
  const f = fixture(t);
  succeeds(f.run());
  const pr = f.remoteRef('refs/heads/bkpr-release/v0.1.1');
  assert.equal(f.git('rev-parse', `${pr}^`), f.head);
  assert.equal(f.remoteRef('refs/heads/main'), f.head);
  assert.match(readFileSync(`${f.env.DISPATCH_LOG}.pr`, 'utf8'), /pr\ncreate\n--base\nmain\n--head\nbkpr-release\/v0\.1\.1\n/);
  assert.equal((readFileSync(join(f.cwd, 'Cargo.lock'), 'utf8').match(/version = "0.1.1"/g) || []).length, 8);
  assert.match(readFileSync(join(f.cwd, 'gui/Cargo.lock'), 'utf8'), /name = "bkpr-protocol"\nversion = "0\.1\.1"/);
  f.noRemoteRef('refs/tags/v0.1.1');
  assert.throws(() => readFileSync(f.env.DISPATCH_LOG));
});

test('preparation updates only the release crates in the Rune lock', t => {
  const f = fixture(t);
  succeeds(f.run());
  assert.equal(readFileSync(join(f.cwd, 'gui/rune/Cargo.lock'), 'utf8'), runeLock({ protocol: '0.1.1' }));
});

for (const [name, lock] of [
  ['a stale version', runeLock({ protocol: '0.0.9' })],
  ['a stale second crate', runeLock({ icons: '0.0.9' })],
  ['a registry crate under our name', runeLock({ source: 'source = "registry+https://example.invalid"\n' })],
  ['the same crate twice', runeLock({ extra: '\n[[package]]\nname = "bkpr-protocol"\nversion = "0.1.0"\n' })],
  ['no protocol crate', runeLock().replace('name = "bkpr-protocol"', 'name = "another"')],
  ['no file icon crate', runeLock().replace('name = "bkpr-file-icons"', 'name = "another"')],
]) {
  test(`preparation refuses a Rune lock with ${name}`, t => {
    const f = fixture(t);
    writeFileSync(join(f.cwd, 'gui/rune/Cargo.lock'), lock);
    const manifest = readFileSync(join(f.cwd, 'Cargo.toml'), 'utf8');
    const result = f.run();
    assert.notEqual(result.status, 0);
    assert.match(result.stderr, /gui\/rune\/Cargo\.lock: /);
    assert.equal(readFileSync(join(f.cwd, 'Cargo.toml'), 'utf8'), manifest);
    f.noRemoteRef('refs/heads/bkpr-release/v0.1.1');
  });
}

test('publication refuses a release commit without exactly the version files', t => {
  for (const change of [
    f => f.git('checkout', 'HEAD^', '--', 'CHANGELOG.md'),
    f => { writeFileSync(join(f.cwd, 'extra'), ''); f.git('add', 'extra'); },
  ]) {
    const f = fixture(t);
    succeeds(f.run());
    f.merge();
    change(f);
    f.git('commit', '--amend', '--no-edit');
    f.env.ALLOW_MAIN = '1';
    f.git('push', '--force', 'origin', 'main');
    const result = f.publish(f.git('rev-parse', 'HEAD'));
    assert.match(result.stderr, /must change only/);
    f.noRemoteRef('refs/tags/v0.1.1');
  }
});

test('the build workflow recognizes exactly a prepared release commit', t => {
  const workflow = readFileSync(join(root, '.github/workflows/cache.yml'), 'utf8');
  const check = workflow.match(/^ {10}version_only\(\) \{\n[^]*?^ {10}\}$/m)[0];
  const f = fixture(t);
  succeeds(f.run());
  const versionOnly = () => spawnSync('bash', ['--norc', '-c', `${check}\nversion_only`], { cwd: f.cwd, env: f.env }).status;
  assert.equal(versionOnly(), 0);
  writeFileSync(join(f.cwd, 'extra'), '');
  f.git('add', 'extra');
  f.git('commit', '--amend', '--no-edit');
  assert.equal(versionOnly(), 1);
});

test('preparation refreshes the same automation-owned PR when main changes', t => {
  const f = fixture(t);
  succeeds(f.run());
  const previous = f.remoteRef('refs/heads/bkpr-release/v0.1.1');
  f.git('reset', '--hard', 'origin/main');
  f.git('commit', '--allow-empty', '-m', 'fix: include a late change');
  f.env.ALLOW_MAIN = '1';
  f.git('push', 'origin', 'main');
  delete f.env.ALLOW_MAIN;
  f.env.RELEASE_PRS = JSON.stringify([{ author: { login: 'app/github-actions' }, number: 42, headRefOid: previous }]);
  succeeds(f.run());
  const refreshed = f.remoteRef('refs/heads/bkpr-release/v0.1.1');
  assert.equal(f.git('rev-parse', `${refreshed}^`), f.remoteRef('refs/heads/main'));
  assert.match(readFileSync(`${f.env.DISPATCH_LOG}.pr`, 'utf8'), /pr\nedit\n42\n/);
  f.noRemoteRef('refs/tags/v0.1.1');
});

test('publication tags the exact merged commit even after main advances', t => {
  const f = fixture(t);
  succeeds(f.run());
  const merge = f.merge();
  f.env.ALLOW_MAIN = '1';
  f.git('commit', '--allow-empty', '-m', 'fix: unrelated subsequent change');
  f.git('push', 'origin', 'main');
  delete f.env.ALLOW_MAIN;
  f.git('checkout', '--detach', merge);
  succeeds(f.publish(merge));
  assert.equal(f.remoteRef('refs/tags/v0.1.1'), merge);
  assert.notEqual(f.remoteRef('refs/heads/main'), merge);
  assert.equal(readFileSync(f.env.DISPATCH_TAG, 'utf8').trim(), merge);
});

test('dry run leaves versions, main, tags and dispatch untouched', t => {
  const f = fixture(t);
  const result = f.run('--dry-run');
  assert.equal(result.status, 0, result.stdout + result.stderr);
  assert.match(result.stdout + result.stderr, /0\.1\.1/);
  assert.equal(f.remoteRef('refs/heads/main'), f.head);
  assert.equal(f.git('rev-parse', 'HEAD'), f.head);
  assert.equal(f.git('status', '--porcelain'), '');
  f.noRemoteRef('refs/tags/v0.1.1');
  assert.throws(() => readFileSync(f.env.DISPATCH_LOG));
});

test('rejects a release branch commit that has not been merged', t => {
  const f = fixture(t);
  succeeds(f.run());
  const result = f.publish(f.git('rev-parse', 'HEAD'));
  assert.notEqual(result.status, 0);
  f.noRemoteRef('refs/tags/v0.1.1');
  assert.throws(() => readFileSync(f.env.DISPATCH_LOG));
});

test('an existing immutable tag cannot be moved', t => {
  const f = fixture(t);
  succeeds(f.run());
  const merge = f.merge();
  f.git('--git-dir', f.remote, 'update-ref', 'refs/tags/v0.1.1', f.head);
  const result = f.publish(merge);
  assert.match(result.stderr, /already points at another commit/);
  assert.equal(f.remoteRef('refs/tags/v0.1.1'), f.head);
  assert.throws(() => readFileSync(f.env.DISPATCH_LOG));
});

test('dispatch failure can be retried without moving the merged tag', t => {
  const f = fixture(t);
  succeeds(f.run());
  const merge = f.merge();
  f.env.FAIL_DISPATCH = '1';
  const result = f.publish(merge);
  assert.notEqual(result.status, 0);
  assert.match(result.stderr, /Do not move the tag/);
  assert.equal(f.remoteRef('refs/tags/v0.1.1'), merge);
  delete f.env.FAIL_DISPATCH;
  succeeds(f.publish(merge));
  assert.equal(readFileSync(f.env.DISPATCH_TAG, 'utf8').trim(), merge);
});

test('breaking commits prepare the next 0.x minor version', t => {
  const f = fixture(t);
  f.git('commit', '--allow-empty', '-m', 'feat!: change the fixture protocol');
  succeeds(f.run());
  assert.match(readFileSync(join(f.cwd, 'Cargo.toml'), 'utf8'), /version = "0\.2\.0"/);
  f.remoteRef('refs/heads/bkpr-release/v0.2.0');
  f.noRemoteRef('refs/tags/v1.0.0');
  assert.match(f.publish(f.head, '1.0.0').stderr, /Automatic releases must remain in 0\.x/);
});
