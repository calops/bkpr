"""Verify New agent against an isolated SSH host with a different harness set from the phone.

Run like android_motion.py. Use --older-host with a pre-catalog executable pair of the same wire family.
"""

import argparse
from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))

from android_chat import input_views, inspect_pane, panes
from android_checks import run
from android_motion import OPEN_SESSION, shown, tap, visit
from android_resume import verify_gpu
from push import app_nodes, foreground_control, tap_shown
from push_host import WORKSPACE
from run import require, wait_for
from runtime import native

NEW_AGENT = f"New agent in {WORKSPACE}"


def choices(lab):
    return sorted(label for node in app_nodes(lab) if node["clickable"] == "true"
                  and (label := node.get("content-desc") or node.get("text", "")).startswith("Start "))


def check_picker(lab, host, older_host, proof):
    client = lab.shell("look up client harnesses without running them",
                       "for name in claude codex omp pi agy opencode; do command -v $name || :; done")
    require(not client, "Expected a fresh Android image without harnesses")
    proof["android_harnesses"] = []
    initial = host.pane_state()
    tap(lab, OPEN_SESSION)
    tap(lab, f"Expand {WORKSPACE}")
    shown(lab, NEW_AGENT)
    shown(lab, f"New shell in {WORKSPACE}")
    lab.save("workspace-actions", lab.screenshot()[0])
    actor = host.root / "bin/claude"
    other = actor.with_name("codex")
    other.symlink_to(native("false"))
    tap_shown(lab, NEW_AGENT)
    if older_host:
        shown(lab, "Update Bkpr on this host")
        require(not choices(lab) and [p["id"] for p in panes(host)] == [host.pane],
                "An older daemon offered a launch or created a pane")
        lab.save("host-needs-update", lab.screenshot()[0])
        return

    shown(lab, "Start Claude")
    proof["host_choices"] = choices(lab)
    require(proof["host_choices"] == ["Start Claude", "Start Codex"], "Picker did not match the host")
    lab.save("host-choices", lab.screenshot()[0])
    # Leave an alternative installed. Selecting the removed one must not start it or a shell.
    hidden = actor.rename(actor.with_name("absent"))
    tap_shown(lab, "Start Claude")
    shown(lab, "This harness is no longer available")
    lab.save("choice-removed", lab.screenshot()[0])
    lab.key("BACK")
    other.unlink()
    tap_shown(lab, NEW_AGENT)
    shown(lab, "No managed harnesses are available to this client")
    require(not choices(lab) and [p["id"] for p in panes(host)] == [host.pane],
            "A running agent leaked into discovery or a missing choice launched a substitute")
    lab.save("empty-picker", lab.screenshot()[0])
    lab.key("BACK")
    hidden.rename(actor)
    tap_shown(lab, NEW_AGENT)
    shown(lab, "Start Claude")
    require(choices(lab) == ["Start Claude"], "Picker kept the previous host catalog")
    tap_shown(lab, "Start Claude")

    def attached():
        for pane in panes(host):
            if pane["id"] == host.pane:
                continue
            harness = pane.get("harness") or {}
            managed = harness.get("managed") or {}
            if (managed.get("conversation") or {}).get("id") == "MOBILE_SYNTHETIC_1":
                require(harness["kind"] == "claude" and pane["workspace_id"] == initial["workspace_id"]
                        and pane["window_id"] != initial["window_id"], "Wrong launch or window owner")
                if input_views(inspect_pane(host, pane["id"])):
                    return {"pane": pane["id"], "window": pane["window_id"], "workspace": pane["workspace_id"],
                            "launch": managed["launch_id"], "harness": harness["kind"]}
        return None

    proof["opened"] = wait_for(attached, "New agent did not open the managed pane with input", 60)
    foreground_control(lab, "Remote agent ready", text_only=True, save="opened-agent")
    require({p["id"] for p in panes(host)} == {host.pane, proof["opened"]["pane"]},
            "Launch created another pane or replaced the original")


def exercise(args, root, owned, proof):
    def checks(lab, host, stage):
        verify_gpu("lavapipe", args.out / "emulator.log", lab.receipt)
        stage("older-host" if args.older_host else "managed-launch",
              lambda: check_picker(lab, host, args.older_host, proof))

    visit(args, root, owned, proof, checks, gpu="lavapipe")


if __name__ == "__main__":
    options = argparse.ArgumentParser(add_help=False)
    options.add_argument("--older-host", action="store_true", help="Expect an explicit upgrade message")
    run(exercise, __doc__, options)
