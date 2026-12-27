#!/usr/bin/env python3
"""Collect the license notices for one shipped output. See README.md."""

import argparse
import hashlib
import json
from pathlib import Path, PurePosixPath
import re
import shutil
import subprocess
import sys
import tempfile
import tomllib

import table

HERE = Path(__file__).resolve().parent
# Attribution files that cargo-about does not report because they are not license texts.
ATTRIBUTION = re.compile(r"(notice|copyright|authors|patents|third[-_]?party)([-_.].*)?", re.I)
LICENSE = re.compile(r"((un)?licen[cs]e|copying|ofl)([-_.].*)?", re.I)
# An SPDX template shipped without its copyright line filled in.
TEMPLATE = "<copyright holders>"
UNSHIPPED = {"tests", "test", "testdata", "docs", "doc", "examples", "benches", "fuzz"}
CODE = {".rs", ".py", ".sh", ".toml", ".cfg"}


def digest(data):
    return hashlib.sha256(data).hexdigest()


def read_text(path):
    text = path.read_text(encoding="utf-8", errors="replace")
    return "\n".join(line.rstrip() for line in text.splitlines()).strip("\n") + "\n"


def source_header(path):
    """Return the first comment of a source file that holds a copyright notice."""
    text = read_text(path)
    for comment in re.findall(r"/\*.*?\*/|(?:^[ \t]*//[^\n]*\n)+", text, re.M | re.S):
        if "copyright" in comment.lower():
            return comment.strip("\n") + "\n"
    sys.exit(f"{path}: no copyright header")


def crate_id(package):
    return f"{package['name']}-{package['version']}"


def scan(manifest, target, features):
    """Run cargo-about for one root crate and return its JSON report."""
    with tempfile.TemporaryDirectory() as work:
        report = Path(work) / "about.json"
        command = ["cargo-about", "generate", "--offline", "--locked", "--fail", "--format", "json",
                   "--config", str(HERE / "about.toml"), "--manifest-path", str(manifest),
                   "--target", target, "--output-file", str(report)]
        if features:
            command += ["--features", " ".join(features)]
        subprocess.run(command, check=True, stdin=subprocess.DEVNULL)
        return json.loads(report.read_text(encoding="utf-8"))


def bundled_files(root, selected):
    """Yield notices inside a crate that cargo-about leaves out."""
    for path in sorted(root.rglob("*")):
        relative = path.relative_to(root)
        if not path.is_file() or path.suffix in CODE or UNSHIPPED & set(relative.parts[:-1]):
            continue
        if ATTRIBUTION.fullmatch(path.name):
            yield relative
        elif len(relative.parts) > 1:
            if relative.parts[0] == "LICENSES":  # REUSE layout: one file per SPDX identifier
                if path.stem in selected:
                    yield relative
            elif LICENSE.fullmatch(path.name):
                yield relative


def collect_crates(reports, supplements, accepted, repositories=()):
    """Merge reports into crate records and unique texts, failing on any missing text.

    A crate taken from one of the Git repositories has its license in a component entry.
    """
    crates, texts, missing = {}, {}, set()

    def add(text, crate, name):
        texts.setdefault(text, {}).setdefault(crate, name)

    for report in reports:
        for entry in report["crates"]:
            package = entry["package"]
            crates[crate_id(package)] = {
                "name": package["name"],
                "version": package["version"],
                "declared": package["license"] or "",
                "source": package.get("source"),
                "root": Path(package["manifest_path"]).parent,
                "selected": set(),
            }
        for entry in report["licenses"]:
            for user in entry["used_by"]:
                crate = crate_id(user["crate"])
                record = crates[crate]
                record["selected"].add(entry["id"])
                found = bool(entry.get("source_path"))
                if found:
                    add(entry["text"].strip("\n") + "\n", crate, entry["id"])
                extra = supplements.get(crate, {}).get(entry["id"], [])
                if not extra and not found:
                    # Crates of one git revision share the license at its root.
                    origin = (record["source"] or "").partition("#")[0]
                    extra = supplements.get(origin, {}).get(entry["id"], [])
                for name in extra:
                    path = (record["root"] / name.removeprefix("crate:")
                            if name.startswith("crate:") else HERE / name)
                    add(read_text(path), crate, entry["id"])
                # First-party and vendored crates have a component entry instead.
                listed = not record["source"] or any(
                    record["source"].startswith(f"git+{repository}?") for repository in repositories)
                if not listed and not extra and (not found or TEMPLATE in entry["text"]):
                    missing.add(f"{crate}: {entry['id']}")
    reviewed = {crate.rpartition("-")[0] for crate, entry in supplements.items()
                if "headers" in entry}
    for crate, record in crates.items():
        headers = supplements.get(crate, {}).get("headers", [])
        if record["name"] in reviewed and not headers:
            missing.add(f"{crate}: review the source headers listed for another version")
        for name in headers:
            add(source_header(record["root"] / name), crate, name)
        # cargo-about omits LicenseRef identifiers; REUSE packages carry their text.
        record["selected"].update(
            name for name in re.findall(r"LicenseRef-[\w.-]+", record["declared"])
            if name in accepted and any((record["root"] / "LICENSES").glob(f"{name}.*")))
        if not record["selected"]:
            missing.add(f"{crate}: no license selected")
        for relative in bundled_files(record["root"], record["selected"]):
            add(read_text(record["root"] / relative), crate, str(PurePosixPath(relative)))
    if missing:
        sys.exit("Crates without a complete license text; add it to licenses/crates.toml:\n  "
                 + "\n  ".join(sorted(missing)))
    return crates, texts


def credit_components(crates, roots, components):
    """Credit the crates built from a component's `crates` directory to that component.

    Cargo reports no source for a crate at a local path, such as a patched copy.
    """
    for component in components:
        if "crates" not in component:
            continue
        home = roots[component["crates"]].resolve()
        for record in crates.values():
            if not record["source"] and record["root"].resolve().is_relative_to(home):
                record["source"] = component["source"]


def source_of(record):
    if (record["source"] or "").startswith("registry+"):
        return f"https://crates.io/crates/{record['name']}/{record['version']}"
    if record["source"]:
        return record["source"].removeprefix("git+")
    return "https://github.com/calops/bkpr"


def render(output, target, crates, components, texts):
    lines = [
        f"Third-party notices for {output} ({target})",
        "",
        "Bkpr is MIT licensed; see components/bkpr. This output also contains the components",
        "and Rust crates below. Where a crate offers a choice of licenses, the selected one is",
        "shown. The source code of every crate, including those under the Mozilla Public",
        "License 2.0, is available from the address beside it.",
        "",
        "Components",
        "",
    ]
    for component in components:
        lines.append(f"  {component['name']} {component['version']}".rstrip())
        lines.append(f"    License: {component['license']}")
        lines.append(f"    Source: {component['source']}")
        if component["statement"]:
            lines.append(f"    {component['statement']}")
        lines += [f"    Notice: {path}" for path in component["files"]]
    lines += ["", "Rust crates", ""]
    for _, record in sorted(crates.items()):
        lines.append(f"  {record['name']} {record['version']}")
        lines.append(f"    License: {' AND '.join(sorted(record['selected']))}"
                     f" (declared: {record['declared']})")
        lines.append(f"    Source: {source_of(record)}")
    ordered = sorted(texts.items(), key=lambda item: (sorted(item[1]), item[0]))
    for text, users in ordered:
        lines += ["", "=" * 80]
        lines += [f"{crate}: {name}" for crate, name in sorted(users.items())]
        lines += ["-" * 80, text.rstrip("\n")]
    return "\n".join(lines) + "\n"


def collect_components(output, roots, destination):
    """Copy the notices of everything Cargo cannot see."""
    result = []
    for key, (record, origins) in table.expected(table.load(), output).items():
        for name, (root, relative) in origins.items():
            if root and root not in roots:
                sys.exit(f"{key}: pass --root {root}=DIRECTORY")
            source = (roots[root] if root else HERE.parent) / relative
            if not source.is_file():
                sys.exit(f"{key}: missing notice {source}")
            copy = destination / name
            copy.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(source, copy)
        result.append(record)
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output-name", required=True, help="an output listed in components.toml")
    parser.add_argument("--target", required=True, help="Rust target triple")
    parser.add_argument("--manifest", type=Path, action="append", required=True,
                        help="Cargo.toml of a shipped root crate; repeatable")
    parser.add_argument("--features", action="append", default=[], help="repeatable")
    parser.add_argument("--root", action="append", default=[], metavar="NAME=DIRECTORY",
                        help="directory behind a NAME: prefix in components.toml; repeatable")
    parser.add_argument("destination", type=Path, help="new directory for the notices")
    args = parser.parse_args()

    supplements = tomllib.loads((HERE / "crates.toml").read_text(encoding="utf-8"))
    accepted = tomllib.loads((HERE / "about.toml").read_text(encoding="utf-8"))["accepted"]
    roots = {name: Path(path) for name, _, path in (root.partition("=") for root in args.root)}
    args.destination.mkdir(parents=True)
    reports = [scan(manifest, args.target, args.features) for manifest in args.manifest]
    components = collect_components(args.output_name, roots, args.destination)
    repositories = [component["source"] for component in components]
    crates, texts = collect_crates(reports, supplements, accepted, repositories)
    credit_components(crates, roots, [component for component in table.load().values()
                                      if args.output_name in component["outputs"]])
    notices = render(args.output_name, args.target, crates, components, texts)
    (args.destination / "THIRD-PARTY-NOTICES.txt").write_text(notices, encoding="utf-8")

    files = sorted(path for path in args.destination.rglob("*") if path.is_file())
    inventory = {
        "output": args.output_name,
        "target": args.target,
        "features": sorted(args.features),
        "components": components,
        "crates": [{"name": record["name"], "version": record["version"],
                    "declared": record["declared"], "selected": sorted(record["selected"])}
                   for _, record in sorted(crates.items())],
        "files": {path.relative_to(args.destination).as_posix(): digest(path.read_bytes())
                  for path in files},
    }
    (args.destination / "inventory.json").write_text(
        json.dumps(inventory, indent=1, sort_keys=True) + "\n", encoding="utf-8")
    print(f"{args.output_name} {args.target}: {len(crates)} crates, {len(texts)} crate texts, "
          f"{len(components)} components")


if __name__ == "__main__":
    main()
