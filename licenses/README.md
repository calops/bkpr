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
| macOS installer | `/usr/local/share/licenses/bkpr/third-party`; OpenSSL's is in `share/licenses/openssl` | `native` |
| Android preview APK | `assets/licenses` | `android` |
| Android app APK, including releases | `assets/licenses` | `android-foreground` |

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
source revision, and record its address in [`texts/SOURCES`](texts/SOURCES). It also copies the `NOTICE`,
`COPYRIGHT` and vendored license files that cargo-about leaves out.

`cargo-deny` checks a license policy but does not produce notices, so it is not used here.

## Everything else

Add native libraries, fonts, icons, Java archives and generated files to
[`components.toml`](components.toml), with the outputs that contain them. Take the notice from the exact
version shipped, never from a `main` branch. When updating Skia, the NDK, the terminal engine, a font or
a Maven archive, update its entry and texts in the same change.

A new shipped helper or output uses the same files: give it a name in `outputs`, call `collect.py` from
its build, and run `check.py` on the result in CI.

## Slint badge

Slint's royalty-free license requires its attribution badge on a public page that is easy to find. The
[README](../README.md#install-and-start) shows it beside the Android download, and
[`release-notes.mjs`](../.github/scripts/release-notes.mjs) adds it to each release while
`gui/Cargo.lock` contains Slint. When the last distributed app stops using Slint, remove the README badge
and that block, its test, and the `LicenseRef-Slint-Royalty-free-2.0` policy entry.

## Tests

```sh
python3 licenses/test_notices.py
```
