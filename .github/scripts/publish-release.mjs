import { execFileSync } from 'node:child_process';
import { prepare as prepareChangelog } from '@semantic-release/changelog';
import versionPlugin from './version-plugin.cjs';

const assets = ['CHANGELOG.md', 'Cargo.toml', 'Cargo.lock', 'gui/Cargo.lock', 'gui/rune/Cargo.lock'];

export async function prepareReleasePR({ nextRelease, lastRelease }, { cwd = process.cwd(), env = process.env } = {}) {
  versionPlugin.assertVersion(nextRelease.version);
  if (nextRelease.gitTag !== `v${nextRelease.version}`) {
    throw new Error('Release tag must match the planned version.');
  }
  if (lastRelease.version) versionPlugin.validate(cwd, lastRelease.version);
  const options = {
    cwd,
    env: {
      ...env,
      GIT_AUTHOR_NAME: env.GIT_AUTHOR_NAME || 'github-actions[bot]',
      GIT_AUTHOR_EMAIL: env.GIT_AUTHOR_EMAIL || '41898282+github-actions[bot]@users.noreply.github.com',
      GIT_COMMITTER_NAME: env.GIT_COMMITTER_NAME || 'github-actions[bot]',
      GIT_COMMITTER_EMAIL: env.GIT_COMMITTER_EMAIL || '41898282+github-actions[bot]@users.noreply.github.com',
    },
    stdio: 'inherit',
  };
  const git = (...args) => execFileSync('git', args, options);
  const { gitTag, version } = nextRelease;
  const branch = `bkpr-release/${gitTag}`;
  const ref = `refs/heads/${branch}`;
  const output = (cmd, ...args) =>
    execFileSync(cmd, args, { ...options, encoding: 'utf8', stdio: ['ignore', 'pipe', 'inherit'] }).trim();
  const prs = JSON.parse(output('gh', 'pr', 'list', '--base', 'main', '--head', branch, '--json', 'author,number,headRefOid,isCrossRepository'));
  if (prs.length > 1 || prs.some(pr => pr.isCrossRepository ||
      !['app/github-actions', 'github-actions[bot]'].includes(pr.author.login))) {
    throw new Error(`Not an automation-owned release PR: ${branch}`);
  }
  const previous = output('git', 'ls-remote', 'origin', ref).split(/\s+/)[0];
  if (prs[0] && prs[0].headRefOid !== previous) {
    throw new Error(`Release PR head changed: ${branch}`);
  }

  await prepareChangelog({}, { cwd, nextRelease, logger: console });
  versionPlugin.prepare({}, { cwd, nextRelease });
  git('add', '--', ...assets);
  git('commit', '--only', '-m', `chore(release): ${version}`, '--', ...assets);
  if (previous && !prs.length) {
    // A prior dispatch may have pushed its branch before PR creation failed.
    // Adopt it only if it represents exactly the same prepared commit.
    git('fetch', '--no-tags', 'origin', ref);
    git('diff', '--exit-code', previous, 'HEAD');
    if (output('git', 'rev-parse', `${previous}^`) !== output('git', 'rev-parse', 'HEAD^')) {
      throw new Error(`Unowned release branch from a different base: ${branch}`);
    }
  } else {
    git('push', `--force-with-lease=${ref}:${previous}`, 'origin', `HEAD:${ref}`);
  }
  if (prs.length === 0) {
    execFileSync('gh', ['pr', 'create', '--base', 'main', '--head', branch,
      '--title', `chore(release): ${version}`, '--body', nextRelease.notes], options);
  } else {
    execFileSync('gh', ['pr', 'edit', String(prs[0].number), '--body', nextRelease.notes], options);
  }
}

export function publishRelease(version, sha, { cwd = process.cwd(), env = process.env } = {}) {
  versionPlugin.assertVersion(version);
  if (!/^[a-f0-9]{40}$/.test(sha)) throw new Error('Expected the exact merged commit SHA');
  const options = { cwd, env, stdio: 'inherit' };
  const git = (...args) => execFileSync('git', args, options);
  const output = (...args) =>
    execFileSync('git', args, { ...options, encoding: 'utf8', stdio: ['ignore', 'pipe', 'inherit'] }).trim();
  if (output('rev-parse', 'HEAD') !== sha) throw new Error('Checkout is not the merged release commit');
  git('merge-base', '--is-ancestor', sha, 'refs/remotes/origin/main');
  versionPlugin.validate(cwd, version);
  const changes = output('diff', '--name-only', `${sha}^`, sha).split('\n');
  if (changes.length !== assets.length || !assets.every(file => changes.includes(file))) {
    throw new Error('Release PR must change only the changelog and Cargo version files');
  }
  const gitTag = `v${version}`;
  const ref = `refs/tags/${gitTag}`;
  const existing = output('ls-remote', 'origin', ref).split(/\s+/)[0];
  if (existing && existing !== sha) throw new Error(`${gitTag} already points at another commit`);
  if (!existing) git('push', 'origin', `${sha}:${ref}`);

  // Tag pushes from GITHUB_TOKEN don't trigger workflows.
  try {
    execFileSync('gh', ['workflow', 'run', 'cache.yml', '--ref', gitTag], options);
  } catch (cause) {
    throw new Error(
      `${gitTag} is published, but its cache build was not dispatched. Do not move the tag; run gh workflow run cache.yml --ref ${gitTag}.`,
      { cause },
    );
  }
}
