"""Selection, evidence and teardown for the private Android smokes."""

import argparse
import os
from pathlib import Path
import subprocess
import tempfile

from android import fixture_scripts
from run import private_env
from runtime import OwnedProcesses, native, write_json


def check_result(args, checks, *, mode="full", skipped=(), not_applicable=()):
    """Record the requested scope before attempting any device checks."""
    return {
        "mode": mode,
        "arguments": {name: str(value) if isinstance(value, Path) else value
                      for name, value in vars(args).items() if name != "fixture_root"},
        "selected_checks": list(checks),
        "skipped_checks": list(skipped),
        "not_applicable_checks": list(not_applicable),
        "selected_passed": False,
        "passed": False,
    }


def finish_checks(proof):
    """Mark success only after the selected checks and fixture teardown have finished."""
    proof["selected_passed"] = True
    proof["passed"] = proof["mode"] == "full" and not proof["skipped_checks"]


def run(exercise, description, *options, select=None, authority="real SSH and native daemon; no model services"):
    """Run an Android exercise and preserve its receipt, including failures and selected scope."""
    from push import private_network

    parser = argparse.ArgumentParser(description=description, parents=options)
    for name in ("sdk", "pair", "apk", "out"):
        parser.add_argument(f"--{name}", type=lambda path: Path(path).absolute(), required=True)
    parser.add_argument("--ocr", default="tesseract")
    args = parser.parse_args()
    os.umask(0o077)
    args.out.mkdir(mode=0o700, parents=True, exist_ok=False)
    proof = select(args) if select else {"passed": False}
    proof.update(authority=authority, scripts=fixture_scripts())
    try:
        proof["network"] = private_network()
        with tempfile.TemporaryDirectory(prefix="bkh.", dir="/tmp") as directory:
            root = Path(directory)
            (root / "h").mkdir(mode=0o700)
            owned = OwnedProcesses(private_env(root / "h/e"), args.out)
            try:
                exercise(args, root, owned, proof)
            finally:
                try:
                    proof["cleanup"] = owned.close()
                finally:
                    jail = root / "h/jail"
                    if jail.exists():
                        subprocess.run([native("umount"), "--lazy", jail], check=True, timeout=15)
        if select:
            finish_checks(proof)
    except BaseException as error:
        proof["failure"] = str(error)
        proof["passed"] = False
        raise
    finally:
        write_json(args.out / "acceptance.json", proof)
