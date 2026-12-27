# License notices for shipped builds

Every distributed build carries the notices of the code, fonts, icons and data it contains.
[`collect.py`](collect.py) writes them while the package is built, without network access:

- `THIRD-PARTY-NOTICES.txt` lists the components and Rust crates with their versions, licenses and
  sources, followed by the license texts of the crates.
- `components/` holds the original notices of everything Cargo cannot see.
- `inventory.json` lists the same contents with file hashes. [`check.py`](check.py) compares it with
  the built package.

| Output | Where the notices are | Name in `components.toml` |
| --- | --- | --- |
| Nix package | `share/licenses/bkpr/third-party` | `native` |
| Chat widget programs, in the Linux Nix package | `share/licenses/bkpr-widget-host/third-party` | `widgets` |
| macOS installer | `/usr/local/share/licenses/bkpr/third-party`; OpenSSL's is in `share/licenses/openssl` | `native` |
| Android app APK, including releases | `assets/licenses` | `android-rune` |
| Slint app APK, in releases up to v0.23.0 | `assets/licenses` | `android-foreground` |
| Slint preview APK | `assets/licenses` | `android` |

Not covered, because these outputs do not ship the code:

- Libraries and tools the Nix package uses at run time, such as glibc, GLib, OpenSSL, Git and OpenSSH.
  They are separate Nix packages. The macOS installer does bundle OpenSSL.
- `bkpr-xvnc-host`, a small script that refers to separate TigerVNC, xauth and font packages.
- Compilers, SDKs and crates used only by build scripts. Procedural macros are listed anyway.
- The browser preview and the Linux foreground app, which are not distributed.

## Rust crates

[cargo-about](https://github.com/EmbarkStudios/cargo-about) resolves each target's locked graph with
its real features. [`about.toml`](about.toml) is the license policy: a crate that offers a choice gets
the first accepted license, and a crate with no accepted license fails the build. Slint is used under
its royalty-free license only.

cargo-about substitutes a generic text when a crate ships none, which would lose the copyright line.
`collect.py` refuses that. Add the missing file to [`crates.toml`](crates.toml) from the crate's exact
source revision, and record its address in [`texts/SOURCES`](texts/SOURCES). An entry can also name a
git source, for repositories that keep one license file for all their crates. It also copies the `NOTICE`,
`COPYRIGHT` and vendored license files that cargo-about leaves out.

A crate fetched from the Git repository named as a component's `source` takes its license text from that
component. A crate built from a local copy, such as the modified Rune, is credited to a component only if
that component's `crates` entry names the copy's `--root`. Every other local crate is Bkpr's.

Some crates contain files under a separate grant to other authors, for example the BoringSSL code in
`ring`. A `headers` entry in `crates.toml` names those files, and `collect.py` copies their copyright
comments from the locked crate. When such a crate changes version, the build fails until its headers are
reviewed again.

`cargo-deny` checks a license policy but does not produce notices, so it is not used here.

## Everything else

Add native libraries, fonts, icons, Java archives and generated files to
[`components.toml`](components.toml), with the outputs that contain them. Take the notice from the exact
version shipped, never from a `main` branch. When updating Skia, the NDK, the terminal engine, a font or
a Maven archive, update its entry and texts in the same change.

`check.py` derives the required files, versions and licenses from this table, not from the package's own
inventory. `symbols` names functions of a component, so a binary that contains them fails without the
notice. The crate paths in a binary are also compared with the inventory. That is a partial check: a crate
that leaves no path in the binary isn't detected.

A new shipped helper or output uses the same files: give it a name in `outputs`, call `collect.py` from
its build, and run `check.py` on the result in CI.

## Slint badge

Slint's royalty-free license requires its attribution badge on a public page that is easy to find. The
Android releases up to v0.23.0 use Slint and stay available, so the README keeps the badge and their
release notes keep theirs. New releases don't contain Slint, so `release-notes.mjs` no longer adds it.
Remove the `LicenseRef-Slint-Royalty-free-2.0` policy entry together with the Slint sources.

## Tests

```sh
python3 licenses/test_notices.py
```
