#!/usr/bin/env python3
"""Tests for the notice collector and payload check: python3 licenses/test_notices.py"""

import contextlib
import hashlib
import io
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
import unittest
import zipfile

import check
import collect
import table


class Collect(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)

    def report(self, *licenses, declared="MIT", source="registry+x", files=()):
        for name, text in files:
            path = self.root / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text)
        package = {"name": "demo", "version": "1.0.0", "license": declared, "source": source,
                   "manifest_path": str(self.root / "Cargo.toml")}
        return {"crates": [{"package": package}],
                "licenses": [{"id": name, "text": text, "source_path": path,
                              "used_by": [{"crate": package}]} for name, text, path in licenses]}

    def collect(self, report, supplements=None, accepted=(), repositories=()):
        crates, texts = collect.collect_crates([report], supplements or {}, accepted, repositories)
        return crates["demo-1.0.0"], texts

    def test_missing_text_fails_until_supplied(self):
        report = self.report(("MIT", "generic", None), files=[("COPY", "Copyright Demo")])
        with self.assertRaisesRegex(SystemExit, "demo-1.0.0: MIT"):
            self.collect(report)
        _, texts = self.collect(report, {"demo-1.0.0": {"MIT": ["crate:COPY"]}})
        self.assertEqual(list(texts), ["Copyright Demo\n"])

    def test_a_component_covers_the_crates_of_its_repository(self):
        repository = "https://example.org/kit"
        report = self.report(("MIT", "generic", None), source=f"git+{repository}?rev=1#1")
        record, _ = self.collect(report, repositories=[repository])
        self.assertEqual(record["selected"], {"MIT"})
        with self.assertRaisesRegex(SystemExit, "demo-1.0.0: MIT"):
            self.collect(report, repositories=["https://example.org/other"])

    def test_a_local_crate_is_credited_only_to_the_component_that_claims_it(self):
        kit = {"source": "https://example.org/kit", "crates": "kit", "files": ["kit:LICENSE"]}
        notices = {"source": "https://example.org/notices", "files": ["shared:LICENSE"]}
        crates = {name: {"source": source, "root": self.root / path} for name, source, path in (
            ("patched", None, "kit/crates/a"), ("ours", None, "kitchen"),
            ("fetched", "registry+x", "kit/b"), ("beside a notice", None, "shared/c"))}
        roots = {"kit": self.root / "kit/crates/..", "shared": self.root / "shared"}
        collect.credit_components(crates, roots, [kit, notices])
        self.assertEqual([record["source"] for record in crates.values()],
                         ["https://example.org/kit", None, "registry+x", None])

    def test_a_git_revision_can_cover_its_crates(self):
        report = self.report(("MIT", "generic", None), source="git+https://x/y?rev=1#1",
                             files=[("COPY", "Copyright Demo")])
        text = {"MIT": ["crate:COPY"]}
        _, texts = self.collect(report, {"git+https://x/y?rev=1": text})
        self.assertEqual(list(texts), ["Copyright Demo\n"])
        with self.assertRaisesRegex(SystemExit, "demo-1.0.0: MIT"):
            self.collect(report, {"git+https://x/y?rev=2": text})

    def test_unfilled_template_needs_a_copyright_line(self):
        report = self.report(("MIT", "Copyright (c) <year> <copyright holders>", "/LICENSE"))
        with self.assertRaises(SystemExit):
            self.collect(report)

    def test_attribution_and_vendored_licenses_are_kept(self):
        report = self.report(("MIT", "mit text", "/LICENSE"), files=[
            ("NOTICE", "notice"), ("third_party/x/LICENSE", "vendored"),
            ("tests/fonts/LICENSE", "test only"), ("LICENSE-APACHE", "not selected")])
        _, texts = self.collect(report)
        self.assertEqual(set(texts), {"mit text\n", "notice\n", "vendored\n"})

    def test_only_the_selected_slint_grant_is_shipped(self):
        grant = "LicenseRef-Slint-Royalty-free-2.0"
        report = self.report(declared=f"GPL-3.0-only OR {grant} OR LicenseRef-Paid", files=[
            (f"LICENSES/{grant}.md", "royalty-free"), ("LICENSES/LicenseRef-Paid.md", "paid"),
            ("LICENSES/GPL-3.0-only.txt", "gpl")])
        record, texts = self.collect(report, accepted=[grant])
        self.assertEqual(record["selected"], {grant})
        self.assertEqual(list(texts), ["royalty-free\n"])
        with self.assertRaisesRegex(SystemExit, "no license selected"):
            self.collect(report)

    def test_listed_source_headers_are_kept_for_the_reviewed_version(self):
        report = self.report(("MIT", "mit text", "/LICENSE"), files=[
            ("a.rs", "//! Docs\n\n// Copyright A\n// grant\n\nfn a() {}\n"),
            ("b.c", "/* Copyright B\n * grant */\nint b;\n"), ("c.rs", "fn c() {}\n")])
        _, texts = self.collect(report, {"demo-1.0.0": {"headers": ["a.rs", "b.c"]}})
        self.assertEqual(set(texts), {"mit text\n", "// Copyright A\n// grant\n",
                                      "/* Copyright B\n * grant */\n"})
        with self.assertRaisesRegex(SystemExit, "no copyright header"):
            self.collect(report, {"demo-1.0.0": {"headers": ["c.rs"]}})
        with self.assertRaisesRegex(SystemExit, "another version"):
            self.collect(report, {"demo-0.9.0": {"headers": ["a.rs"]}})

    def test_rune_notices_credit_the_source_pin(self):
        revision = subprocess.check_output(
            ["bash", "--noprofile", "--norc", "-eu", "-c", r"""
rune_host=gui/rune
source "$rune_host/rune-sdk/source.sh"
printf '%s\n' "$rune_revision"
"""],
            cwd=table.HERE.parent, env={"PATH": os.environ["PATH"]}, text=True,
        ).strip()

        output = "android-rune"
        roots = {}
        # The dependency trees need not be prepared to check Bkpr's own shipped notices.
        for _, origins in table.expected(table.load(), output).values():
            for root, relative in origins.values():
                if root:
                    roots[root] = self.root / root
                    path = roots[root] / relative
                    path.parent.mkdir(parents=True, exist_ok=True)
                    path.write_text("external dependency notice\n", encoding="utf-8")
        destination = self.root / "notices"
        components = collect.collect_components(output, roots, destination)
        rune = next(component for component in components if component["id"] == "rune")
        self.assertEqual(rune["version"], revision, "Rune inventory credits the wrong revision")
        notice = (destination / "components/rune/RUNE-MODIFICATIONS.txt").read_text(encoding="utf-8")
        credited = re.findall(r"^Original revision:[ \t]*(\S+)[ \t]*$", notice, re.MULTILINE)
        self.assertEqual(credited, [revision], "Rune modifications notice credits the wrong revision")


class Check(unittest.TestCase):
    COMPONENT = {"name": "A", "outputs": ["native"], "license": "MIT", "source": "x",
                 "version": "1", "files": ["licenses/README.md", "engine:LICENSE"]}

    def payload(self, linked, drop=(), prefix=b"/x/registry/src/index-1/", suffix=b""):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        root = Path(directory.name)
        record, _ = table.expected({"a": self.COMPONENT}, "native")["a"]
        record["files"] = [name for name in record["files"] if name not in drop]
        contents = {check.NOTICES: b"text", "components/a/LICENSE": b"engine",
                    "components/a/README.md": (table.HERE / "README.md").read_bytes()}
        contents = {name: data for name, data in contents.items() if name not in drop}
        inventory = {"output": "native", "target": "t", "components": [record],
                     "crates": [{"name": "demo", "version": "1.0.0"}],
                     "files": {name: hashlib.sha256(data).hexdigest()
                               for name, data in contents.items()}}
        (root / "n/components/a").mkdir(parents=True)
        for name, data in contents.items():
            (root / "n" / name).write_bytes(data)
        (root / "n/inventory.json").write_text(json.dumps(inventory))
        (root / "app").write_bytes(b"\0".join(
            prefix + name + suffix + b"/src/lib.rs" for name in linked))
        return root

    def problems(self, root, **components):
        with contextlib.redirect_stdout(io.StringIO()):
            return list(check.problems(root / "n/", [root / "app"], "native", "t",
                                       {"a": self.COMPONENT, **components}))

    def test_complete_directory_and_archive_pass(self):
        root = self.payload([b"demo-1.0.0"])
        self.assertEqual(self.problems(root), [])
        archive = root / "app.zip"
        with zipfile.ZipFile(archive, "w") as output:
            for path in [root / "app", *(root / "n").rglob("*.*"), root / "n/components/a/LICENSE"]:
                output.write(path, path.relative_to(root).as_posix())
        self.assertEqual(self.problems(zipfile.Path(archive)), [])

    def test_unlisted_crate_changed_text_and_missing_component_fail(self):
        root = self.payload([b"demo-1.0.0", b"other-2.0.0"])
        (root / "n" / check.NOTICES).write_bytes(b"edited")
        found = "\n".join(self.problems(root, b=self.COMPONENT))
        self.assertIn("other-2.0.0", found)
        self.assertIn("differs", found)
        self.assertIn("component b is missing", found)

    def test_required_file_missing_from_payload_and_inventory_fails(self):
        for name in ("components/a/README.md", "components/a/LICENSE"):
            root = self.payload([b"demo-1.0.0"], drop=(name,))
            self.assertIn(f"component a lacks {name}", self.problems(root))

    def test_stale_component_metadata_and_text_fail(self):
        root = self.payload([b"demo-1.0.0"])
        self.assertIn("component a differs from components.toml",
                      self.problems(root, a={**self.COMPONENT, "version": "2"}))
        changed = {**self.COMPONENT, "files": ["LICENSE", "README.md"]}
        self.assertIn("components/a/README.md differs from README.md",
                      self.problems(root, a=changed))

    def test_linked_component_without_a_notice_fails(self):
        root = self.payload([b"demo-1.0.0"])
        with (root / "app").open("ab") as binary:
            binary.write(b"\0b_symbol_x\0")
        other = {**self.COMPONENT, "outputs": [], "symbols": ["b_symbol_"]}
        self.assertEqual(self.problems(root, b=other), ["app contains b, which has no notice"])

    def test_patched_crate_directories_are_compared(self):
        layout = {"prefix": b"/target/gui-android/", "suffix": b"-" + b"0f" * 32}
        self.assertEqual(self.problems(self.payload([b"demo-1.0.0"], **layout)), [])
        self.assertEqual(self.problems(self.payload([b"demo-1.0.0", b"patched-1.19.1"], **layout)),
                         ["app contains patched-1.19.1, which has no notice"])

    def test_stripped_paths_do_not_pass_silently(self):
        self.assertIn("no crate paths", self.problems(self.payload([]))[0])


if __name__ == "__main__":
    unittest.main()
