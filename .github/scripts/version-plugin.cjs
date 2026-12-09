const { readFileSync, writeFileSync } = require('node:fs');
const { resolve } = require('node:path');

function assertVersion(version) {
  if (!/^0\.(0|[1-9]\d*)\.(0|[1-9]\d*)$/.test(version)) {
    throw new Error('Automatic releases must remain in 0.x; leaving 0.x requires a deliberate policy update.');
  }
}

function versionFiles(cwd, version, validateOnly) {
    assertVersion(version);
    const manifestPath = resolve(cwd, 'Cargo.toml');
    const manifest = readFileSync(manifestPath, 'utf8');
    const previous = manifest.match(/\[workspace\.package\]\s*\nversion = "([^"]+)"/);
    if (!previous) throw new Error('Missing workspace package version');
    const oldVersion = previous[1];
    if (validateOnly && oldVersion !== version) {
      throw new Error(`Cargo.toml version ${oldVersion} does not match ${version}`);
    }
    const members = manifest.match(/^members\s*=\s*\[([^\]]*)\]/m);
    if (!members) throw new Error('Missing explicit workspace members');
    const paths = [...members[1].matchAll(/"([^"]+)"/g)].map(match => match[1]);
    if (!paths.length) throw new Error('Empty workspace members');
    const packages = paths.map(path => {
      const source = readFileSync(resolve(cwd, path, 'Cargo.toml'), 'utf8');
      const name = source.match(/^name\s*=\s*"([^"]+)"/m)?.[1];
      if (!name || !/^version\.workspace\s*=\s*true\s*$/m.test(source)) {
        throw new Error(`${path}: expected a named package inheriting the workspace version`);
      }
      return name;
    });
    const rootLock = resolve(cwd, 'Cargo.lock');
    const guiLock = resolve(cwd, 'gui/Cargo.lock');
    const gui = readFileSync(guiLock, 'utf8');
    const guiPackages = packages.filter(name => gui.includes(`\nname = "${name}"\n`));
    if (!guiPackages.includes('bkpr-protocol')) {
      throw new Error('gui/Cargo.lock: missing workspace protocol dependency');
    }
    const updates = new Map([
      [rootLock, bumpLock('Cargo.lock', readFileSync(rootLock, 'utf8'), packages, oldVersion, version)],
      [guiLock, bumpLock('gui/Cargo.lock', gui, guiPackages, oldVersion, version)],
    ]);
    updates.set(manifestPath, manifest.replace(
      /(\[workspace\.package\]\s*\nversion = ")[^"]+(")/,
      (_, prefix, suffix) => `${prefix}${version}${suffix}`,
    ));
    return updates;
}

function bumpLock(file, lock, packages, oldVersion, version) {
    for (const name of packages) {
      const escapedName = name.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
      const pattern = new RegExp(`(\\[\\[package\\]\\]\\nname = "${escapedName}"\\nversion = ")([^"]+)(")`, 'g');
      const matches = [...lock.matchAll(pattern)];
      if (matches.length !== 1 || matches[0][2] !== oldVersion) {
        throw new Error(`${file}: expected one workspace package ${name} at ${oldVersion}`);
      }
      lock = lock.replace(pattern, (_, prefix, _version, suffix) => `${prefix}${version}${suffix}`);
    }
    return lock;
}

module.exports = {
  assertVersion,
  validate: (cwd, version) => { versionFiles(cwd, version, true); },
  prepare: (_, { cwd = process.cwd(), nextRelease }) => {
    for (const [path, content] of versionFiles(cwd, nextRelease.version, false)) {
      writeFileSync(path, content);
    }
  },
};
