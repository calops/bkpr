#!/usr/bin/env python3
"""Exercise Bkpr glass on a disposable loopback-only Android emulator.

Use the Android lab shell and namespace wrapper documented for android_motion.py.
For API 37.2 add --api 37.2 --image-dir /path/to/google_apis/x86_64; the lab SDK supplies
API 35. Pass --stock for a functional check of unchanged Rune glass. For release comparisons,
pass --timing-only {native,disabled,stock} instead, and repeat the run order in reverse.
Coordinates, renderer, APK, guest timestamps and raw compositor records stay in --out.
They describe guest composition, not physical display presentation.
"""

from __future__ import annotations

import argparse
import contextlib
from dataclasses import dataclass
from functools import partial
import math
from pathlib import Path
import re
import secrets
import shlex
import subprocess
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))

from PIL import Image, ImageChops, ImageStat

from run import require, wait_for
from android import ACTIVITY, PACKAGE
from android_chat import COMPOSER
from android_checks import check_result, run
from android_keyboard import rotate
from android_motion import (GESTURAL, JUMP, OPEN_CHAT, OPEN_SESSION, TOUCH, Stages, Views, bounds,
                            held_back, navigate_by, record, require_not_typing, shown, tap, travelled, visible)
from android_prompts import open_manage_sessions, pane_state, pane_views, show_line
from android_resume import GPU_DEVICES, verify_gpu
from labels import label_control, label_matches
from push import (app_nodes, boot_device, close_keyboard, editor, foreground_control, glass_unavailable,
                  install, launch_visible_home, middle, node_labelled, open_settings, sign_in_with_password,
                  tap_foreground, tap_shown)
from push_host import SESSION, SSH_PORT, WORKSPACE, Host
from runtime import digest, native, write_json
from usage_agent import UsageAgent, report as usage_report

APPEARANCE = "Glass effects"
BACK = "Back to workspaces"
CHAT_REPORTS = 14
REPORT = ("Glass stripe {index:02d}: black ink over a moving background.\n"
          "The quick brown fox jumps across a field of light and dark.\n"
          "Dedicated device test: no providers or real conversations.")
LAYER_TAG = f"SurfaceView[{ACTIVITY}]"
MARKER_TAG = "BkprGlassSmoke"
DRAW_SECTIONS = {"page": "Rune page drawn", "foreground": "Rune foreground drawn", "neither": "Rune neither drawn"}
USAGE_TILE = "Fixture Provider"
CLOSE_QUOTA = "Close quota details"
VISUAL_CAPTURES = 12


def sdk_view(sdk, image_dir, root, api):
    """Use a read-only system image without changing the lab SDK or installing packages."""
    image = root / "sdk/system-images" / f"android-{api}" / "google_apis/x86_64"
    props = image_dir / "source.properties"
    require((image_dir / "system.img").is_file() and props.is_file(), "The selected Android image is incomplete")
    meta = props.read_text()
    for key, value in (("AndroidVersion.ApiLevel", api), ("SystemImage.Abi", "x86_64"),
                       ("SystemImage.TagId", "google_apis")):
        require(f"{key}={value}" in meta.splitlines(), f"Expected {key}={value} in the image metadata")
    image.parent.mkdir(parents=True)
    image.symlink_to(image_dir, target_is_directory=True)
    for component in ("emulator", "platform-tools"):
        (root / "sdk" / component).symlink_to(sdk / component, target_is_directory=True)
    return root / "sdk", digest(props)


def onboard_release(lab, host, proof, *, key_auth=False):
    """Verify the saved host by its fingerprint and connect with a fixture password or device key."""
    launch_visible_home(lab, "Manage sessions", save="glass-initial-home")
    open_manage_sessions(lab)
    tap(lab, "Create device key")
    shown(lab, "Copy public key")
    key = wait_for(lab.device_key, "real Android public device key") if key_auth else None
    password = None if key_auth else secrets.token_hex(16)
    config, _ = host.prepare_ssh(key, password=password)
    host_key = host.owned.command([native("ssh-keygen"), "-lf", host.root / "host.pub", "-E", "sha256"])
    fingerprint = host_key.stdout.decode().split()[1]
    host.start_ssh("sshd")
    port = f"tcp:{SSH_PORT}"
    lab.command("forward owned SSH endpoint", *lab.adb, "reverse", port, port)
    config["address"] = f"localhost:{SSH_PORT}"
    identity = f"{config['username']}@{config['address']}"
    tap_shown(lab, "Add remote", hold_ms=120)
    shown(lab, "SSH host profile")
    for field, value in (("Address", config["address"]), ("SSH username", config["username"])):
        tap_shown(lab, field, hold_ms=120)
        wait_for(lambda: (entry := editor(lab, field)) and entry["focused"], f"{field} did not focus")
        lab.shell("type a fixture profile value", "input", "text", shlex.quote(value))
        wait_for(lambda: (entry := editor(lab, field)) and entry["text"] == value, f"{field} was not entered exactly")
        close_keyboard(lab)
    tap_shown(lab, "Save profile", hold_ms=120)
    tap_shown(lab, f"Connect to {identity}", hold_ms=120)
    seen = shown(lab, fingerprint)
    require(fingerprint in (seen.get("content-desc"), seen.get("text")), "Unexpected fixture host fingerprint")
    if key_auth:
        shown(lab, "Verify SSH host")
    else:
        foreground_control(lab, "Verify SSH host", save="glass-local-fingerprint", text_only=True)
    tap_shown(lab, "Trust and connect", hold_ms=120)
    if password is not None:
        sign_in_with_password(lab, password, save_prompt="glass-local-password")
    session = f"{SESSION} on {identity}, running"
    tap(lab, session)
    wait_for(lambda: (node := visible(app_nodes(lab), session)) and node["checked"] == "true",
             "Fixture session did not become selected", 60)
    lab.key("BACK")
    shown(lab, OPEN_SESSION)
    ssh = (lab.output / "sshd.log").read_text()
    if key_auth:
        require("Accepted publickey" in ssh and "Accepted password" not in ssh,
                "Fixture did not authenticate with its private device key")
        proof["device_key_loopback"] = True
    else:
        require("Accepted password" in ssh and "Accepted publickey" not in ssh,
                "Fixture did not authenticate over password-only loopback SSH")
        require(not (Path(host.owned.env["HOME"]) / ".ssh/authorized_keys").exists(),
                "Password-only fixture unexpectedly enrolled the app")
        proof["password_only_loopback"] = True
    proof["host_fingerprint_matched"] = fingerprint


def chat(lab):
    tap(lab, OPEN_SESSION)
    tap(lab, OPEN_CHAT)
    shown(lab, COMPOSER)
    shown(lab, BACK)
    shown(lab, "Channels")


def home(lab):
    tap(lab, BACK)
    shown(lab, OPEN_CHAT, gone=COMPOSER)
    lab.key("BACK")
    shown(lab, OPEN_SESSION)


def settings(lab, mode, proof, *, exercise_blur=False):
    open_settings(lab)
    shown(lab, "Back to sessions")
    screenshot = lab.save(f"settings-{mode}", lab.screenshot()[0])
    if mode == "fallback":
        glass_unavailable(lab, f"settings-{mode}-unavailable")
    else:
        switch = shown(lab, APPEARANCE)
        require(switch.get("checkable") == "true", f"{APPEARANCE} is not a switch")
        desired = "false" if mode == "disabled" else "true"
        if switch["checked"] != desired:
            tap(lab, APPEARANCE)
        wait_for(lambda: (after := visible(app_nodes(lab), APPEARANCE)) and after["checked"] == desired,
                 f"Glass effects did not become {desired}")
        if exercise_blur:
            slider = wait_for(lambda: next((node for node in app_nodes(lab)
                                           if node.get("content-desc") == "Blur radius"
                                           and node.get("class") == "android.widget.SeekBar"), None),
                              "Settings did not expose the blur slider")
            left, top, right, bottom = bounds(slider)
            crop = (left, max(0, top - round(30 * lab.display_scale())), right, bottom)

            def radius():
                text = lab.screen_text(lab.screenshot()[1].crop(crop))
                match = re.search(r"\b\d+\s*px\b", text)
                return match[0] if match else None

            old = wait_for(radius, "Settings did not show a readable blur radius")
            y = (top + bottom) // 2
            lab.swipe("adjust blur radius", ((3 * left + right) // 4, y), ((left + 3 * right) // 4, y))
            new = wait_for(lambda: (adjusted := radius()) and adjusted != old and adjusted,
                           "Dragging the blur setting did not change its shown value")
            tap(lab, "Reset glass")
            wait_for(lambda: radius() == old, "Reset glass did not restore the blur setting")
            proof["blur_setting"] = {"initial": old, "adjusted": new, "reset": old}
        screenshot = lab.save(f"settings-{mode}", lab.screenshot()[0])
    proof.setdefault("settings", {})[mode] = screenshot
    tap(lab, "Back to sessions")
    shown(lab, OPEN_SESSION)


def compositor_names(listing):
    for line in listing.splitlines():
        # New SurfaceFlinger versions wrap the same ID/name that TimeStats and --latency use.
        wrapped = re.fullmatch(r"RequestedLayerState\{(.+?#\d+)(?: .*)?\}", line)
        yield wrapped[1] if wrapped else line


def layer_names(lab, *, activity_window=False):
    listing = lab.shell("list compositor layers", "dumpsys", "SurfaceFlinger", "--list", timeout=25)
    return [name for name in compositor_names(listing) if (LAYER_TAG in name and "(BLAST)" in name)
            or (activity_window and name.startswith((f"{ACTIVITY}#", f"VRI-{ACTIVITY}#")))]


def layers(lab, tag):
    names = sorted(layer_names(lab))
    require(names, "SurfaceFlinger reported no Bkpr SurfaceView buffer layer")
    full = lab.shell("dump compositor layer state", "dumpsys", "SurfaceFlinger", timeout=25)
    (lab.output / f"layers-{tag}.txt").write_text(full + "\n")
    return names


def traced(lab, tag, prefix, action, *, transition=False):
    """Record a guest composition window and, for debug acceptance, actual region applications."""
    names = layer_names(lab, activity_window=True) if transition else []
    evidence = {}
    if prefix:
        lab.shell("start private glass trace", "atrace", "--async_start", "-b", 8192, "-a", PACKAGE, "gfx", "view")
    try:
        if transition:
            start_timestats(lab)
            lab.shell("mark transition start", "log", "-t", MARKER_TAG, tag, "begin")
        result = action()
        if transition:
            lab.shell("mark transition end", "log", "-t", MARKER_TAG, tag, "end")
    finally:
        if transition:
            evidence["time_stats"] = finish_timestats(lab, tag)
        if prefix:
            trace = lab.shell("stop and collect private glass trace", "atrace", "--async_stop", "-a", PACKAGE,
                              "gfx", "view",
                              timeout=25)
            (lab.output / f"{tag}.atrace").write_text(trace + "\n")
            evidence["applies"] = [line.strip() for line in trace.splitlines() if f"|{prefix}" in line]
            evidence["region_counts"] = [line.strip() for line in trace.splitlines() if "|RuneView.blurRegions|" in line]
            evidence["submitted"] = submission_counts(trace)
    if transition:
        # Resize can replace the content/overlay buffers; preserve both generations and the app window.
        names = sorted(set(names) | set(layer_names(lab, activity_window=True)))
        evidence["presentation"] = read_presentations(lab, tag, names)
    return result, evidence


def drag(lab, size, distance, duration=850):
    width, height = size
    x, y = width // 2, height * 2 // 5
    return f"input swipe {x} {y} {x} {y + round(height * distance)} {duration}"


def scroll(lab, size, distance):
    require(lab.focused_activity() == ACTIVITY, "Refusing to drag an unfocused foreground fixture")
    lab.shell("drag the private transcript", drag(lab, size, distance))


def inside(box, inset):
    left, top, right, bottom = box
    x, y = round((right - left) * inset), round((bottom - top) * inset)
    return left + x, top + y, right - x, bottom - y


def delta(one, other, box):
    return max(ImageStat.Stat(ImageChops.difference(one.crop(box), other.crop(box))).mean)


@dataclass
class Poses:
    header: tuple[int, int, int, int]
    pictures: list[Image.Image]
    idle: float


def visual_scroll(lab, proof, mode, trace_prefix):
    """Compare different backdrops under a stationary header after the jump control is already visible."""
    views = Views(lab, still=.001)
    if visible(app_nodes(lab), JUMP):
        tap(lab, JUMP)
    shown(lab, COMPOSER, gone=JUMP)
    latest = views.at_rest(f"{mode}-latest")
    clock = views.hidden(latest.size)

    def show_jump():
        scroll(lab, latest.size, .23)
        shown(lab, JUMP)
        return views.at_rest(f"{mode}-scroll-anchor")

    if mode == "native":
        anchor, change = traced(lab, "show-jump", trace_prefix, show_jump, transition=True)
    else:
        anchor, change = show_jump(), None
    # In the stock APK the channel header was one wide control labelled "Channels".
    label = "Channels" if mode == "stock" else "Current channel #desk"
    header = bounds(shown(lab, label))
    crop = inside(header, .2)
    require(crop[2] > crop[0] and crop[3] > crop[1], f"Empty channel header: {header}")
    pictures = [anchor]
    idle = delta(pictures[0], lab.screenshot()[1], crop)
    evidence = proof.setdefault("transcript", {}).setdefault(mode, {})
    evidence.update(header=header, header_sample=crop, header_idle_delta=idle,
                    initial_layers=layers(lab, f"{mode}-anchor"), scroll=[])
    if mode == "native":
        require(len(evidence["initial_layers"]) == 2, "Native glass did not show a content/overlay buffer pair")
    elif mode in ("stock", "fallback", "disabled"):
        require(len(evidence["initial_layers"]) == 1, f"Unexpected second buffer layer in {mode}")
    for index in range(3):
        scroll(lab, latest.size, .14)
        shown(lab, JUMP)
        after = views.at_rest(f"{mode}-scroll-{index}")
        travelled_levels = travelled(pictures[-1], after, clock)
        require(travelled_levels > 1, f"{mode}: alleged scrolling did not visibly move the Chat")
        require(bounds(shown(lab, label)) == header, "Channel header moved with the transcript")
        after_layers = layers(lab, f"{mode}-scroll-{index}")
        evidence["scroll"].append({"travelled_levels": travelled_levels, "layers": after_layers,
                                   "header_delta": delta(pictures[-1], after, crop)})
        require(after_layers == evidence["initial_layers"], "A settled scroll replaced a compositor layer")
        pictures.append(after)
    if mode == "native":
        names = evidence["initial_layers"]
        evidence["show_jump"] = change
        baseline = layer_histories(lab, "before-retention", names, 0, 0)
        tag = "retained-overlay"
        latches, regions = traced(lab, tag, trace_prefix, lambda: timed_drag(
            lab, tag, drag(lab, latest.size, .14, 1000), names))
        evidence["retention"] = {**latches, "before": baseline, "region_mutations": regions,
                                 "buffer_ids_after": sorted(layer_names(lab))}
    tap(lab, JUMP)
    shown(lab, COMPOSER, gone=JUMP)
    require_not_typing(lab, "Jump to latest")
    views.same(views.at_rest(f"{mode}-jumped"), latest, "Jump did not return to the same latest posts")
    return Poses(header, pictures, idle)


def check_retention(evidence, *, draw_trace):
    change, observed = evidence["show_jump"], evidence["retention"]
    require(evidence["initial_layers"] == observed["buffer_ids_after"], "Settled scroll replaced a tracked buffer")
    require(not observed["region_mutations"].get("applies"), "Equal settled-scroll blur regions were reapplied")
    if draw_trace:
        retained_submissions(change["submitted"], observed["region_mutations"]["submitted"])
        observed["submitted_overlay_retained"] = True
    if all(layer["presents"] is not None for layer in observed["layers"]):
        layer = retained_layer(change["presentation"]["layers"], observed["before"], observed["layers"])
        method = "SurfaceFlinger layer history"
    elif all(change["time_stats"].get(name, {}).get("frames", 0) > 0 for name in evidence["initial_layers"]):
        layer = retained_timestats(evidence["initial_layers"], change["time_stats"], observed["time_stats"])
        method = "SurfaceFlinger TimeStats buffer-frame counters"
    else:
        require(draw_trace, "Inconclusive retention: neither compositor source tracked both positive-control buffers")
        layer = "foreground"
        method = "Rune NDK submissions; no compositor present proof"
    observed["retained_layer"], observed["retention_method"] = layer, method


def compare_glass(native_pose, solid_pose, proof):
    require(native_pose.header == solid_pose.header, "Enabling glass changed the channel pill geometry")
    box = inside(native_pose.header, .2)
    first, second = native_pose.pictures, solid_pose.pictures
    report = proof["foreground_glass"] = {
        "on_scroll_delta": max(delta(a, b, box) for a, b in zip(first, first[1:])),
        "off_scroll_delta": max(delta(a, b, box) for a, b in zip(second, second[1:])),
        "on_off_delta": max(delta(a, b, box) for a, b in zip(first, second, strict=True)),
    }
    noise = max(native_pose.idle, solid_pose.idle, report["off_scroll_delta"])
    require(report["on_scroll_delta"] > noise + .15 and report["on_off_delta"] > noise + .15,
            f"No visible glass response beyond the solid/idle control in the same pill: {report}; noise={noise}")


def check_solid(poses, proof, mode):
    box = inside(poses.header, .2)
    changes = [delta(a, b, box) for a, b in zip(poses.pictures, poses.pictures[1:])]
    proof[f"{mode}_solid"] = {"moving_backdrop_header_delta": changes, "idle_header_delta": poses.idle}
    require(max(changes) <= poses.idle + .15, f"{mode}: scrolling showed through the solid pill: {changes}")


def predictive(lab, name, proof, open_control, parent_control, opened, closed):
    """Keep actual held and post-release frames with the accessibility outcome of each Back gesture."""
    views = Views(lab, still=.002)
    for action, edge in (("CANCEL", "left"), ("UP", "right")):
        tag = f"{name}-{action.lower()}"
        with held_back(lab, edge) as (x, y, lifted):
            held = views.at_rest(f"{tag}-held", gesture=True)
            require(views.travelled(opened, held) > 1 and views.travelled(closed, held) > 1,
                    f"{tag}: the foreground did not follow the finger between the endpoints")
            state = layers(lab, f"{tag}-held")
            after = record(lab, tag, f"{TOUCH} {action} {x} {y}", captures=VISUAL_CAPTURES)
            lifted.append(action)
        if action == "CANCEL":
            shown(lab, open_control)
            expected = opened
        else:
            shown(lab, parent_control, gone=open_control)
            expected = closed
        settled = views.at_rest(f"{tag}-settled")
        views.same(settled, expected, f"{tag}: Back ended on the wrong foreground frame")
        intermediate = views.on_the_way(after, held, opened, closed, leaving=action == "UP")
        proof[tag] = {"held_layers": state, "post_release_captures": len(after),
                      "post_release_intermediate": len(intermediate)}
        if not intermediate:
            print(f"{tag}: post-release motion not resolved by capture cadence", flush=True)


def gesture_and_resize(lab, proof, trace_prefix):
    views = Views(lab, still=.002)
    opened = views.at_rest("chat-gesture-open")
    tap(lab, BACK)
    shown(lab, OPEN_CHAT, gone=COMPOSER)
    closed = views.at_rest("chat-gesture-parent")
    tap(lab, OPEN_CHAT)
    shown(lab, COMPOSER)
    views.same(views.at_rest("chat-gesture-reopened"), opened, "Opening Chat again changed its starting pose")
    predictive(lab, "chat", proof.setdefault("predictive_back", {}), COMPOSER, OPEN_CHAT, opened, closed)
    tap(lab, OPEN_CHAT)
    portrait = bounds(shown(lab, "Channels"))
    size, changes = traced(lab, "glass-resize", trace_prefix, lambda: rotate(lab, True), transition=True)
    width, height = size
    landscape = bounds(shown(lab, "Channels"))
    require((width, height) == opened.size[::-1] and portrait != landscape,
            "Android resized without relayout of the accessible Chat chrome")
    shown(lab, COMPOSER)
    lab.save("chat-landscape", lab.screenshot()[0])
    proof["resize"] = {"portrait_channels": portrait, "landscape_channels": landscape, "landscape_size": [width, height],
                       "region_mutations": changes, "landscape_layers": layers(lab, "landscape")}
    tap(lab, BACK)
    shown(lab, OPEN_CHAT, gone=COMPOSER)
    rotate(lab, False)
    tap(lab, OPEN_CHAT)
    require(bounds(shown(lab, "Channels")) == portrait, "Returning to portrait did not restore Channels geometry")
    proof["resize"]["restored_layers"] = layers(lab, "portrait-restored")


def seeded_usage(host):
    request = partial(host.request, host.session_endpoint)
    workspace, = (entry["id"] for entry in request("inspect")["registry"]["workspaces"]
                  if entry["name"] == WORKSPACE)
    agent = UsageAgent(host.owned, {"sh": native("sh"), "python": native(sys.executable)}, host.bkpr,
                       host.family, host.session_endpoint, workspace, {"isolated_environment": False},
                       host.root / "usage", requester=request)
    agent.publish(usage_report(1, .28))
    return agent


def nested_usage(lab, proof, agent, trace_prefix):
    tap(lab, BACK)
    shown(lab, OPEN_CHAT, gone=COMPOSER)
    tile = shown(lab, USAGE_TILE)
    views = Views(lab, still=.002)
    closed = views.at_rest("usage-closed")
    x, y = middle(tile)

    def open_details():
        pictures = record(lab, "usage-open-motion", f"input tap {x} {y}", captures=VISUAL_CAPTURES)
        shown(lab, CLOSE_QUOTA)
        shown(lab, "28% used")
        opened = views.at_rest("usage-open")
        return {"intermediate": sum(views.apart(p, closed) > .002 and views.apart(p, opened) > .002 for p in pictures),
                "pictures": len(pictures)}, opened

    (motion, opened), changes = traced(lab, "glass-usage-open", trace_prefix, open_details, transition=True)
    usage = proof["usage"] = {"open_motion": motion, "region_mutations": changes, "layers": layers(lab, "usage-open")}
    require(not trace_prefix or changes["applies"],
            "No native region change was observed when opening the nested usage card")
    predictive(lab, "usage", usage, CLOSE_QUOTA, USAGE_TILE, opened, closed)
    tap(lab, USAGE_TILE)
    shown(lab, CLOSE_QUOTA)
    agent.publish(usage_report(2, .61))
    shown(lab, "61% used", gone="28% used")
    lab.save("usage-updated", lab.screenshot()[0])
    tap(lab, CLOSE_QUOTA)
    shown(lab, USAGE_TILE, gone=CLOSE_QUOTA)
    tap(lab, OPEN_CHAT)
    shown(lab, COMPOSER)


def composer_idle(lab, proof, trace_prefix):
    """Sample equal idle windows with and without a focused caret and visible IME."""
    views = Views(lab, still=.002)
    views.at_rest("idle-unfocused")
    require_not_typing(lab, "idle control")
    samples = proof["composer_idle"] = {}

    def idle():
        # This is the workload window, not a readiness delay.
        lab.shell("leave the foreground idle across caret blink periods", "sleep", 2)

    _, samples["unfocused"] = traced(lab, "idle-unfocused", trace_prefix, idle, transition=True)

    def focus():
        tap(lab, COMPOSER)
        wait_for(lambda: (field := editor(lab, COMPOSER)) and field["focused"] and lab.keyboard_visible(),
                 "The Chat composer did not focus above the IME")
        views.at_rest("idle-focused")

    _, samples["focus_change"] = traced(lab, "idle-focus-change", trace_prefix, focus, transition=True)
    _, samples["focused"] = traced(lab, "idle-focused", trace_prefix, idle, transition=True)
    close_keyboard(lab)


def sparse_terminal(lab, host, proof, trace_prefix):
    tap(lab, BACK)
    shown(lab, OPEN_CHAT, gone=COMPOSER)
    catalog_title = host.pane_state()["title"]
    host.emit("clip-ready")
    title = host.pane_state()["title"]
    tap_foreground(lab, WORKSPACE)

    def actor_row():
        nodes = app_nodes(lab)
        # The catalog can retain the title it fetched before the fixture changed it.
        row = node_labelled(nodes, title) or node_labelled(nodes, catalog_title)
        return row if row and row["enabled"] == "true" else None

    row = wait_for(actor_row, "The SSH workspace did not show the owned actor pane")
    lab.tap({"label": title, "tap": middle(row)})
    marker = "Clipboard fixture ready"
    try:
        wait_for(lambda: pane_views(pane_state(host)), "The displayed actor pane did not get input authority")
        show_line(lab, marker, save="terminal-idle-before-output")

        def output():
            # The actor repeats its existing title and writes one additional short line to its PTY.
            host.emit("clip-ready")

            def received():
                rows = pane_state(host)["frame"]["rows"]
                return sum("".join(cell["text"] or " " for cell in row["cells"]).strip() == marker for row in rows) == 2

            wait_for(received, "The canonical terminal did not receive a second output line")

            def displayed():
                png, screen, _ = lab.screenshot()
                crop = screen.crop((0, 0, screen.width, screen.height // 2))
                rows = label_matches(lab.words(crop, form=True), marker)
                return png if len(rows) == 2 else None

            frame = wait_for(displayed, "The terminal did not visibly present both output lines", 25)
            lab.save("terminal-sparse-output", frame)

        _, proof["sparse_terminal"] = traced(lab, "terminal-sparse", trace_prefix, output, transition=True)
        proof["sparse_terminal"]["canonical_title"] = {"before": title, "after": host.pane_state()["title"]}
    finally:
        lab.key("BACK")
        shown(lab, OPEN_CHAT)
        tap(lab, OPEN_CHAT)
        shown(lab, COMPOSER)


def selection_popups(windows, field_bounds, size):
    """Locate the native handle hit targets beneath the composer, not the floating toolbar."""
    left, top, right, bottom = field_bounds
    found = {}
    for block in re.split(r"(?m)^[ \t]+Window #\d+ ", windows)[1:]:
        header, _, body = block.partition("\n")
        popup = re.search(r"Window\{(\S+) [^}]*\bPopupWindow:", header)
        frame = re.search(r"\b(?:frame|mFrame)=\[(-?\d+),(-?\d+)\]\[(-?\d+),(-?\d+)\]", body)
        if popup and frame:
            x0, y0, x1, y1 = map(int, frame.groups())
            if (abs(x1 - x0 - size) <= 1 and abs(y1 - y0 - size) <= 1
                    and left - size <= x0 < right and top <= y0 <= bottom + size):
                found[popup[1]] = (x0, y0, x1, y1)
    return found


def selection_probe(lab, proof, trace_prefix):
    draft = "north amber river violet olive cedar"
    tap(lab, COMPOSER)
    wait_for(lambda: (field := editor(lab, COMPOSER)) and field["focused"], "Draft editor did not focus")
    lab.shell("enter the fixture draft", "input", "text", draft.replace(" ", "%s"))
    field = wait_for(lambda: (field := editor(lab, COMPOSER)) and field["text"] == draft and field,
                     "Draft text was not shown in the editor")
    left, top, right, bottom = field["bounds"]
    # Android's Rune selection overlay uses 48dp touch targets regardless of the visible glyph size.
    size = round(48 * lab.display_scale())
    context = lab.shell("locate native caret windows", "dumpsys", "window", "windows", timeout=25)
    known = selection_popups(context, field["bounds"], size)
    lab.tap({"label": "select a fixture word", "tap": (left + (right - left) // 3, (top + bottom) // 2)},
            hold_ms=650)
    latest = ""

    def handles():
        nonlocal latest
        latest = lab.shell("locate native selection handle windows", "dumpsys", "window", "windows", timeout=25)
        return selection_popups(latest, field["bounds"], size)

    def new_handles():
        return {key: box for key, box in handles().items() if key not in known}
    try:
        shown_handles = wait_for(lambda: len(current := new_handles()) >= 2 and current,
                                 "Android did not expose both native selection handles", 12)
    finally:
        (lab.output / "selection-handle-windows.txt").write_text(latest + "\n")
    png, screen, _ = lab.screenshot()
    toolbar_box = (0, max(0, top - size * 3), screen.width, bottom)
    edit_labels = ("Cut", "Copy", "Paste", "Select all")

    def toolbar(screen):
        words = lab.words(screen.crop(toolbar_box), form=True)
        return [label for label in edit_labels if label_matches(words, label)]

    initial_toolbar = toolbar(screen)
    lab.save("selection-handles", png)
    require(len(initial_toolbar) >= 2, "Missing visible Android edit toolbar before the native handle drag")
    x0, y0, x1, y1 = max(shown_handles.values(), key=lambda box: box[0])
    x, y = (x0 + x1) // 2, (y0 + y1) // 2
    # Drag away from the floating toolbar, which opens to the left of the current selection.
    destination = min(right - size // 4, x + (right - left) // 3)

    def hold():
        require(lab.focused_activity() == ACTIVITY, "Refusing selection outside the foreground fixture")
        before_layers = set(lab.shell("read layers before handle drag", "dumpsys",
                                     "SurfaceFlinger", "--list").splitlines())
        lab.shell("grab a native selection handle", f"{TOUCH} DOWN {x} {y}")
        try:
            lab.shell("drag the native selection handle", f"{TOUCH} MOVE {destination} {y}")
            seen = ""

            def lens():
                nonlocal seen
                seen = lab.shell("inspect held selection layers", "dumpsys", "SurfaceFlinger", "--list")
                return sorted(line for line in set(seen.splitlines()) - before_layers if "magnifier" in line.casefold())

            try:
                magnifier = wait_for(lens, "No new magnifier layer appeared", 7)
            except TimeoutError:
                magnifier = []

            def during_drag():
                png, screen, _ = lab.screenshot()
                return png if not toolbar(screen) else None

            try:
                held = wait_for(during_drag, "Android floating edit toolbar remained visible during drag", 6)
                toolbar_hidden = True
            except TimeoutError:
                held = lab.screenshot()[0]
                toolbar_hidden = False
            frame = lab.save("selection-held", held)
            composition = lab.shell("inspect magnifier visibility in the held gesture",
                                    "dumpsys", "SurfaceFlinger", timeout=25)
            (lab.output / "selection-composition.txt").write_text(composition + "\n")
            (lab.output / "selection-layers.txt").write_text(seen + "\n")
        finally:
            lab.shell("release the selection handle", f"{TOUCH} UP {destination} {y}")
        return {"handles": shown_handles, "while_held": frame, "toolbar_hidden_while_held": toolbar_hidden,
                "released": lab.save("selection-released", lab.screenshot()[0]), "magnifier_layers": magnifier,
                "visible_edit_actions_before_drag": initial_toolbar}

    result, motion = traced(lab, "selection", trace_prefix, hold, transition=True)
    proof["selection"] = {**result, "trace": motion}

    def select_all():
        _, frame, _ = lab.screenshot()
        words = lab.words(frame.crop(toolbar_box), form=True)
        return label_control(words, "Select all", top=toolbar_box[1])

    control = wait_for(select_all, "Android did not expose Select all after releasing the native handle", 12)
    partial = wait_for(lambda: len(current := handles()) == 2 and sorted(current.values()),
                       "Android did not expose both partial selection endpoints", 12)
    lab.tap(control)

    def whole_draft():
        current = sorted(handles().values())
        return current if len(current) == 2 and current[0][0] < partial[0][0] and current[1][0] > partial[1][0] else None

    endpoints = wait_for(whole_draft, "Select all did not expand both draft selection endpoints", 12)
    proof["selection"]["select_all"] = {"control": control, "partial": partial, "whole_draft": endpoints,
                                       "frame": lab.save("selection-all", lab.screenshot()[0])}
    lab.key("DEL")
    wait_for(lambda: (field := editor(lab, COMPOSER)) and field["text"] == "",
             "The fixture draft did not clear")
    close_keyboard(lab)
    require(result["toolbar_hidden_while_held"], "No verified held selection frame: edit toolbar did not disappear")


def percentile_summary(values):
    ordered = sorted(values)
    if not ordered:
        return {"count": 0}
    return {"count": len(ordered), "p50": ordered[math.ceil(.5 * len(ordered)) - 1],
            "p95": ordered[math.ceil(.95 * len(ordered)) - 1], "max": ordered[-1]}


def submission_counts(trace):
    """Count explicitly instrumented Rune submissions, not guest presentation."""
    return {name: len(re.findall(rf"(?m)tracing_mark_write:\s+B\|\d+\|{re.escape(marker)}\s*$", trace))
            for name, marker in DRAW_SECTIONS.items()}


def retained_submissions(changed, during):
    """A missing foreground marker matters only if both instrumentation paths are proven live."""
    require(changed["page"] > 0 and changed["foreground"] > 0,
            f"Inconclusive submissions: opening Jump did not exercise both draw markers: {changed}")
    require(during["page"] > 1 and not during["foreground"],
            f"Expected moving page submissions and no new foreground submission: {during}")


def parse_timestats(raw):
    """Report Android's guest frame counts and bucketed layer intervals, not exact fence times."""
    _, *sections = re.split(r"(?m)^layerName = ", raw)
    stats = {}
    for section in sections:
        name, _, data = section.partition("\n")
        count = re.search(r"(?m)^totalFrames = (\d+)$", data)
        if not count or name == "none":
            continue
        layer = stats.setdefault(name, {"frames": 0, "present2present_buckets_ms": {}})
        layer["frames"] += int(count[1])
        histogram = re.search(r"(?m)^present2present histogram is as below:\n([^\n]*)", data)
        if histogram:
            bins = layer["present2present_buckets_ms"]
            for ms, n in re.findall(r"(\d+)ms=(\d+)", histogram[1]):
                if count := int(n):
                    bucket = int(ms)
                    bins[bucket] = bins.get(bucket, 0) + count
    return stats


def start_timestats(lab):
    lab.shell("enable a fresh guest compositor stats window", "dumpsys", "SurfaceFlinger", "--timestats", "-clear", "-enable")


def finish_timestats(lab, tag):
    raw = lab.shell("finish and read the guest compositor stats window", "dumpsys", "SurfaceFlinger",
                    "--timestats", "-dump", "-disable", timeout=25)
    (lab.output / f"{tag}-timestats.txt").write_text(raw + "\n")
    return parse_timestats(raw)


def retained_timestats(names, changed, during):
    """Count an absent layer only after that same stable ID had frames during the positive control."""
    require(len(names) == 2 and all(changed.get(name, {}).get("frames", 0) > 0 for name in names),
            "Inconclusive retention: TimeStats did not track both buffers when the jump control appeared")
    drawn = {name: during.get(name, {}).get("frames", 0) for name in names}
    still = [name for name, count in drawn.items() if count == 0]
    require(len(still) == 1 and max(drawn.values()) > 1, f"Expected moving content and retained glass: {drawn}")
    return still[0]


def presentation(raw, begin, end):
    """Keep completed guest timestamps from SurfaceFlinger's actualPresentTime column."""
    if not raw:
        return {"refresh_period_ns": None, "presents": None, "latest_completed_ns": None}
    period, *rows = raw.splitlines()
    require(period.strip().isdecimal() and int(period) > 0, "No SurfaceFlinger refresh period")
    complete = {int(row.split()[1]) for row in rows if re.fullmatch(r"\s*\d+\s+\d+\s+\d+\s*", row)}
    complete.discard(0)
    complete.discard(2**63 - 1)
    stamps = sorted(stamp for stamp in complete if begin <= stamp <= end)
    return {"refresh_period_ns": int(period), "presents": len(stamps) if complete else None,
            "latest_completed_ns": max(complete, default=None),
            "interval_ms": percentile_summary((b - a) / 1e6 for a, b in zip(stamps, stamps[1:])),
            "first_present_after_marker_ms": (stamps[0] - begin) / 1e6 if stamps else None,
            "last_present_after_marker_ms": (stamps[-1] - begin) / 1e6 if stamps else None}


def retained_layer(changed, before, during):
    """A retained buffer must already have drawn on a real overlay change, with supported history."""
    changed = {record["layer"]: record["presents"] for record in changed}
    latest = {record["layer"]: record["latest_completed_ns"] for record in before}
    require(len(during) == 2 and latest.keys() == {record["layer"] for record in during},
            "Expected the same two content/overlay buffer layers")
    require(all((changed.get(name) or 0) > 0 and previous is not None for name, previous in latest.items()),
            "Inconclusive retention: both layers must report guest draws when the jump control appears")
    still = [record["layer"] for record in during if record["presents"] == 0
             and record["latest_completed_ns"] == latest[record["layer"]]]
    moving = [record["layer"] for record in during if (record["presents"] or 0) > 1]
    require(len(still) == len(moving) == 1,
            f"Inconclusive retention: expected one positively tracked unchanged buffer and one moving buffer: {during}")
    return still[0]


def gesture_window(log, trial):
    pairs = re.findall(rf"(?m)^\s*\[?\s*(\d+)\.(\d{{3,9}})[^\n]*\b{trial} (begin|end)\s*$", log)
    require([key for _, _, key in pairs] == ["begin", "end"], f"No unique guest clock window for {trial}")
    begin, end = [int(s) * 1_000_000_000 + int(ns.ljust(9, "0")) for s, ns, _ in pairs]
    require(0 < begin < end, f"Nonmonotonic guest markers for {trial}")
    return begin, end


def read_presentations(lab, tag, names):
    marks = lab.shell("read monotonic input bounds", "logcat", "-d", "-v", "threadtime", "-v", "monotonic",
                      "-v", "usec", "-s", MARKER_TAG, timeout=25)
    (lab.output / f"{tag}-markers.txt").write_text(marks + "\n")
    begin, end = gesture_window(marks, tag)
    return {"guest_begin_ns": begin, "guest_end_ns": end, "layers": layer_histories(lab, tag, names, begin, end)}


def layer_histories(lab, tag, names, begin, end):
    layers = []
    for number, layer in enumerate(names):
        history = lab.shell("read guest compositor layer history", "dumpsys", "SurfaceFlinger", "--latency",
                            shlex.quote(layer), timeout=25)
        path = lab.output / f"{tag}-latency-{number}.txt"
        path.write_text(history + "\n")
        layers.append({"layer": layer, "raw": path.name, **presentation(history, begin, end)})
    return layers


def timed_drag(lab, tag, input_command, names):
    """Read guest layer presents inside the clock bounds of one input command."""
    require(names and lab.focused_activity() == ACTIVITY, "Timed drag has no focused Bkpr SurfaceView")
    load_before = Path("/proc/loadavg").read_text().split()[:3]
    start_timestats(lab)
    try:
        lab.shell("time one real drag on the owned foreground", f"log -t {MARKER_TAG} {tag} begin"
                  f" && {input_command} && log -t {MARKER_TAG} {tag} end", timeout=25)
    finally:
        stats = finish_timestats(lab, tag)
    load_after = Path("/proc/loadavg").read_text().split()[:3]
    trial = read_presentations(lab, tag, names)
    trial["time_stats"] = stats
    return {**trial, "input_ms": (trial["guest_end_ns"] - trial["guest_begin_ns"]) / 1e6,
            "host_loadavg_before": load_before, "host_loadavg_after": load_after}


def timing(lab, proof, name, trials):
    """Repeat one real drag; no dumpsys, screenshot, OCR or app probe during the timed input."""
    report = proof["timing"] = {"mode": name, "trials": [], "timebase": "Android guest CLOCK_MONOTONIC",
                               "app_metric": "gfxinfo Android view frame stats; not Rune Vulkan CPU/GPU timings",
                               "present_metric": "SurfaceFlinger-reported guest layer timestamps; not hardware presentation"}
    views = Views(lab, still=.001)
    opened = views.at_rest(f"timing-{name}-reference")
    require(not visible(app_nodes(lab), JUMP), "Timing did not start at the latest message")
    # Exclude first-use pipeline/focus setup from warm timing, equally for every mode.
    scroll(lab, opened.size, .23)
    shown(lab, JUMP)
    tap(lab, JUMP)
    shown(lab, COMPOSER, gone=JUMP)
    views.same(views.at_rest(f"timing-{name}-warmed"), opened, "Warm-up failed to restore identical input state")
    report["input"] = input_command = drag(lab, opened.size, .23, 1000)
    for index in range(trials):
        tag = f"glass-{name}-{index}"
        names = layer_names(lab)
        lab.shell("reset private Android view frames", "dumpsys", "gfxinfo", PACKAGE, "reset")
        trial = timed_drag(lab, tag, input_command, names)
        report["trials"].append(trial)
        gfx = lab.shell("read Android view frame stats", "dumpsys", "gfxinfo", PACKAGE, "framestats", timeout=25)
        (lab.output / f"{tag}-gfxinfo.txt").write_text(gfx + "\n")
        guest_timestamps = max(layer["presents"] or 0 for layer in trial["layers"])
        guest_histogram = max((sum(trial["time_stats"].get(name, {}).get("present2present_buckets_ms", {}).values())
                               for name in names), default=0)
        require(guest_timestamps > 1 or guest_histogram > 0,
                "Inconclusive timing: no guest Bkpr layer intervals from layer history or TimeStats")
        shown(lab, JUMP)
        after = views.at_rest(f"{tag}-scrolled")
        require(views.travelled(opened, after) > 1, "Timed drag did not move the shown content")
        tap(lab, JUMP)
        shown(lab, COMPOSER, gone=JUMP)
        views.same(views.at_rest(f"{tag}-restored"), opened, "Timed trials do not start with the same pixels")


def exercise(args, root, owned, proof):
    require((args.api == "37.2") == bool(args.image_dir), "Pass a 37.2 system image only for --api 37.2")
    require(not (args.stock and args.api == "35"), "Stock comparison uses the same API 37.2 as native glass")
    require(not args.timing_only or args.api == "37.2", "Release timing compares modes on API 37.2")
    require(not args.interaction_probes or (args.api == "37.2" and not args.stock and not args.timing_only),
            "Use interaction probes only on the API 37.2 native functional run")
    require(not args.draw_trace or args.region_trace, "--draw-trace needs the candidate debug region trace")
    require(not args.region_trace or (args.api == "37.2" and not args.stock and not args.timing_only),
            "Use region tracing only on the API 37.2 debug native-glass acceptance run")
    require(1 <= args.trials <= 12, "Choose 1–12 bounded trials per timing run")
    if args.image_dir:
        args.sdk, proof["image_metadata_sha256"] = sdk_view(args.sdk, args.image_dir, root, args.api)
    host_root = root / "h"
    ca = host_root / "ca.pem"
    owned.command([native("openssl"), "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
                   "-subj", "/CN=Bkpr private glass fixture", "-keyout", host_root / "ca.key", "-out", ca])
    host = Host(args.pair, owned, host_root, ca, proof)
    for index in range(CHAT_REPORTS):
        host.post_report(REPORT.format(index=index))
    usage = seeded_usage(host) if args.api == "37.2" and not args.timing_only else None
    lab = boot_device(args, root, owned, args.out, api=args.api, image_tag="google_apis" if args.image_dir else "default",
                      hardware_keyboard=False, gpu=args.gpu)
    proof["emulator"] = lab.receipt
    try:
        verify_gpu(args.gpu, args.out / "emulator.log", lab.receipt)
        compositor = lab.shell("read guest compositor capabilities", "dumpsys", "SurfaceFlinger", timeout=25)
        (lab.output / "surface-flinger.txt").write_text(compositor + "\n")
        flags = re.search(r"\bPresentFences=(\w+)", compositor)
        proof["surface_flinger_present_fences"] = flags[1] if flags else None
        proof["device_build"] = lab.shell("read build fingerprint", "getprop", "ro.build.fingerprint")
        proof["installed"] = install(lab, args.apk, PACKAGE)
        lab.shell("choose the light theme", "cmd", "uimode", "night", "no")
        navigate_by(lab, GESTURAL)
        if not args.timing_only:
            lab.shell("enable predictive motion", "settings", "put", "global", "animator_duration_scale", 1)
        onboard_release(lab, host, proof)
        mode = args.timing_only or ("stock" if args.stock else "fallback" if args.api == "35" else "native")
        settings(lab, mode, proof, exercise_blur=mode == "native" and not args.timing_only)
        chat(lab)
        if args.timing_only:
            timing(lab, proof, mode, args.trials)
        else:
            stage = Stages(lab, proof)
            states = {}
            stage(mode, lambda: states.update({mode: visual_scroll(lab, proof, mode, args.region_trace)}))
            if mode == "native" and "native" in states:
                stage("retained-overlay", lambda: check_retention(proof["transcript"]["native"],
                                                                   draw_trace=args.draw_trace))
            stage("gesture-resize", lambda: gesture_and_resize(lab, proof, args.region_trace))
            if usage:
                stage("nested-usage", lambda: nested_usage(lab, proof, usage, args.region_trace))
            if mode == "native":
                def disabled():
                    home(lab)
                    settings(lab, "disabled", proof)
                    chat(lab)
                    states["disabled"] = visual_scroll(lab, proof, "disabled", None)

                stage("disabled", disabled)
                if {"disabled", "native"} <= states.keys():
                    stage("pixel-control", lambda: compare_glass(states["native"], states["disabled"], proof))
            if args.interaction_probes:
                def reopen_native():
                    home(lab)
                    settings(lab, "native", proof)
                    chat(lab)

                stage("reopen-native", reopen_native)
                stage("composer-idle", lambda: composer_idle(lab, proof, args.region_trace))
                stage("sparse-terminal", lambda: sparse_terminal(lab, host, proof, args.region_trace))
                stage("selection", lambda: selection_probe(lab, proof, args.region_trace))
            for solid in ("disabled", "fallback"):
                if solid in states:
                    stage(f"solid-{solid}", lambda solid=solid: check_solid(states[solid], proof, solid))
            stage.done()
        lab.shell("stop owned foreground app", "am", "force-stop", PACKAGE)
        host.stop()
    except Exception:
        with contextlib.suppress(RuntimeError, subprocess.SubprocessError):
            lab.save("last-android", lab.screenshot()[0])
            write_json(args.out / "last-android-tree.json", app_nodes(lab))
        raise
    finally:
        with contextlib.suppress(RuntimeError, subprocess.SubprocessError):
            (args.out / "android.log").write_bytes(lab.command(
                "collect private Android diagnostics", *lab.adb, "logcat", "-d", "-v", "threadtime", timeout=25))


def selection(args):
    checks = ["settings"]
    if args.timing_only:
        checks.append("timed-scroll")
    else:
        checks.extend(("scroll", "predictive-back", "resize"))
        if args.api == "37.2":
            checks.append("nested-usage")
        if args.api == "37.2" and not args.stock:
            checks.extend(("retained-overlay", "solid-control", "foreground-glass"))
        elif args.api == "35":
            checks.append("solid-fallback")
        if args.interaction_probes:
            checks.extend(("composer-idle", "sparse-terminal", "selection"))
    mode = f"timing-{args.timing_only}" if args.timing_only else f"device-{args.api}"
    proof = check_result(args, checks, mode=mode)
    proof["theme"] = "light"
    return proof


def main():
    options = argparse.ArgumentParser(add_help=False)
    options.add_argument("--api", choices=("35", "37.2"), default="37.2")
    options.add_argument("--image-dir", type=lambda path: Path(path).resolve(strict=True))
    options.add_argument("--gpu", choices=GPU_DEVICES, default="swiftshader")
    workload = options.add_mutually_exclusive_group()
    workload.add_argument("--stock", action="store_true", help="Functional reference: unchanged stock APK")
    workload.add_argument("--timing-only", choices=("stock", "native", "disabled"),
                          help="Release timing only; choose stock here for the stock APK")
    options.add_argument("--trials", type=int, default=3)
    options.add_argument("--region-trace", help="Prefix of the debug app's actual region-apply atrace section")
    options.add_argument("--draw-trace", action="store_true",
                         help="Require explicit debug NDK draw evidence independently of compositor counters")
    options.add_argument("--interaction-probes", action="store_true",
                         help="Collect debug composer, selection and sparse pane evidence")
    run(exercise, __doc__, options, select=selection)


if __name__ == "__main__":
    main()
