#!/usr/bin/env python3
"""Tests for the notice collector and payload check: python3 licenses/test_notices.py"""

import contextlib
import hashlib
import io
import json
from pathlib import Path
import tempfile
import unittest
import zipfile

import check
import collect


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

    def collect(self, report, supplements=None, accepted=()):
        crates, texts = collect.collect_crates([report], supplements or {}, accepted)
        return crates["demo-1.0.0"], texts

    def test_missing_text_fails_until_supplied(self):
        report = self.report(("MIT", "generic", None), files=[("COPY", "Copyright Demo")])
        with self.assertRaisesRegex(SystemExit, "demo-1.0.0: MIT"):
            self.collect(report)
        _, texts = self.collect(report, {"demo-1.0.0": {"MIT": ["crate:COPY"]}})
        self.assertEqual(list(texts), ["Copyright Demo\n"])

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


class Check(unittest.TestCase):
    def payload(self, linked):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        root = Path(directory.name)
        inventory = {"output": "native", "target": "t", "components": [{"id": "a", "files": []}],
                     "crates": [{"name": "demo", "version": "1.0.0"}],
                     "files": {check.NOTICES: hashlib.sha256(b"text").hexdigest()}}
        (root / "n").mkdir()
        (root / "n" / check.NOTICES).write_bytes(b"text")
        (root / "n/inventory.json").write_text(json.dumps(inventory))
        (root / "app").write_bytes(b"\0".join(
            b"/x/registry/src/index-1/%s/src/lib.rs" % name for name in linked))
        return root

    def problems(self, root, components=("a",)):
        with contextlib.redirect_stdout(io.StringIO()):
            return list(check.problems(root / "n/", [root / "app"], "native", "t", set(components)))

    def test_complete_directory_and_archive_pass(self):
        root = self.payload([b"demo-1.0.0"])
        self.assertEqual(self.problems(root), [])
        archive = root / "app.zip"
        with zipfile.ZipFile(archive, "w") as output:
            for name in ("app", f"n/{check.NOTICES}", "n/inventory.json"):
                output.write(root / name, name)
        self.assertEqual(self.problems(zipfile.Path(archive)), [])

    def test_unlisted_crate_changed_text_and_missing_component_fail(self):
        root = self.payload([b"demo-1.0.0", b"other-2.0.0"])
        (root / "n" / check.NOTICES).write_bytes(b"edited")
        found = "\n".join(self.problems(root, ("a", "b")))
        self.assertIn("other-2.0.0", found)
        self.assertIn("differs", found)
        self.assertIn("component b is missing", found)

    def test_stripped_paths_do_not_pass_silently(self):
        self.assertIn("no crate paths", self.problems(self.payload([]))[0])


if __name__ == "__main__":
    unittest.main()
