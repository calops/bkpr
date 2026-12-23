#!/usr/bin/env python3
"""Check the notices inside a built package against what the package contains.

PAYLOAD is an installed directory or an APK. Every crate whose source path is compiled
into a binary must be in the inventory, so a stale or partial notice set fails.
"""

import argparse
import hashlib
import json
from pathlib import Path
import re
import sys
import zipfile

# Panic locations keep the registry or Nix vendor directory of each crate.
CRATE_PATH = re.compile(
    rb"(?:registry/src/[^/\0]{1,80}|cargo-vendor-dir)/([A-Za-z0-9_-]+-\d+\.\d+\.\d+[A-Za-z0-9.+-]*)/")
NOTICES = "THIRD-PARTY-NOTICES.txt"


def problems(notices, binaries, output, target, components):
    """Yield every mismatch between the notices and the payload; both use Path or zipfile.Path."""
    if not notices.joinpath("inventory.json").is_file():
        yield "inventory.json is missing"
        return
    inventory = json.loads((notices / "inventory.json").read_text(encoding="utf-8"))
    for key, expected in (("output", output), ("target", target)):
        if inventory[key] != expected:
            yield f"{key} is {inventory[key]}, expected {expected}"
    if NOTICES not in inventory["files"]:
        yield f"{NOTICES} is not in the inventory"
    for name, expected in inventory["files"].items():
        path = notices.joinpath(name)
        if not path.is_file():
            yield f"{name} is missing"
        elif hashlib.sha256(path.read_bytes()).hexdigest() != expected:
            yield f"{name} differs from the inventory"
    present = {component["id"] for component in inventory["components"]}
    for name in sorted(components ^ present):
        yield f"component {name} is {'unexpected' if name in present else 'missing'}"
    for component in inventory["components"]:
        for name in component["files"]:
            if name not in inventory["files"]:
                yield f"component {component['id']} lacks {name}"
    listed = {f"{crate['name']}-{crate['version']}" for crate in inventory["crates"]}
    for binary in binaries:
        linked = {match.decode() for match in CRATE_PATH.findall(binary.read_bytes())}
        if not linked:
            yield f"{binary.name} has no crate paths to compare"
        for crate in sorted(linked - listed):
            yield f"{binary.name} contains {crate}, which has no notice"
        print(f"{binary.name}: {len(linked & listed)} crates seen in the binary are listed")
    print(f"{inventory['output']} {inventory['target']}: {len(listed)} crates, "
          f"{len(present)} components, {len(inventory['files'])} files")


def expected_components(output):
    import tomllib  # Python 3.11

    table = tomllib.loads(
        (Path(__file__).resolve().parent / "components.toml").read_text(encoding="utf-8"))
    return {key for key, component in table.items() if output in component["outputs"]}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output-name", required=True)
    parser.add_argument("--target", required=True)
    parser.add_argument("--notices", required=True, help="notice directory inside PAYLOAD")
    parser.add_argument("--binary", action="append", required=True,
                        help="Rust binary inside PAYLOAD; repeatable")
    parser.add_argument("--require", action="append", default=[],
                        help="another file PAYLOAD must contain; repeatable")
    parser.add_argument("payload", type=Path)
    args = parser.parse_args()
    root = args.payload if args.payload.is_dir() else zipfile.Path(args.payload)
    # zipfile.Path only treats names with a trailing slash as directories.
    notices = root.joinpath(args.notices + ("" if args.payload.is_dir() else "/"))
    failures = list(problems(notices, [root.joinpath(name) for name in args.binary],
                             args.output_name, args.target,
                             expected_components(args.output_name)))
    failures += [f"{name} is missing" for name in args.require if not root.joinpath(name).is_file()]
    if failures:
        sys.exit("Notice check failed:\n  " + "\n  ".join(failures))


if __name__ == "__main__":
    main()
