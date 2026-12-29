#!/usr/bin/env python3
"""Private Android UnifiedPush acceptance using the unmodified F-Droid ntfy release.

Run on Linux as a non-root user with the repo's API 35 x86_64 emulator SDK,
KVM, network/user namespaces, Pillow, English Tesseract, OpenSSH and OpenSSL.
Fetch and verify the upstream release APK and server before entering isolation:
  ntfy-1.25.2-fdroid-release.apk (ntfy-android v1.25.2)
  ntfy_2.38.3_linux_amd64.tar.gz (ntfy v2.38.3)
Pass the untouched archive, not an installed ntfy service. The new AVD and all
services are disposable and have no uplink. No existing ADB server is queried.

  python3 gui/transport-smoke/push.py --sdk SDK --pair BIN_DIR --apk BKPR_APK \
      --distributor NTFY_APK --server NTFY_ARCHIVE --out NEW_DIR
"""

from __future__ import annotations

import argparse
import contextlib
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import socket
import subprocess
import sys
import tarfile
import tempfile
import time
from xml.etree import ElementTree
from zipfile import ZipFile

from run import private_env, require, wait_for
from android import ACTIVITY, AVD, PACKAGE, SERIAL, AndroidLab, fixture_scripts
from android_checks import check_result, finish_checks
from push_host import Host, PROMPT, SESSION, SSH_PORT, WORKSPACE, ssh_connections, ssh_listening
from runtime import OwnedProcesses, digest, native, write_json
from labels import label_control, label_matches

DISTRO = "io.heckel.ntfy"
DISTRO_APK_SHA256 = "8a1075c0963caa1e0dc404996531bc641cb2b982f92a4bc692d4999f9eb53f39"
SERVER_SHA256 = "b47bbfb7f93f0993aa19fc0412a686f11ea350644fcea598b8c37bcae3ced9e8"
SERVER_MEMBER = "ntfy_2.38.3_linux_amd64/ntfy"
HTTPS_PORT = 8443
ADB_PORT = 5038
ORIGIN = f"https://127.0.0.1:{HTTPS_PORT}"


def command(*argv, env=None, data=None, timeout=30):
    return subprocess.run(argv, env=env, input=data, capture_output=True, timeout=timeout, check=True).stdout


def certificate(root: Path, owned: OwnedProcesses):
    openssl = native("openssl")
    ca, ca_key = root / "ca.pem", root / "ca.key"
    cert, key = root / "ntfy.pem", root / "ntfy.key"
    csr = root / "ntfy.csr"
    extensions = root / "ntfy.ext"
    extensions.write_text("""basicConstraints=critical,CA:FALSE
keyUsage=critical,digitalSignature,keyEncipherment
extendedKeyUsage=serverAuth
subjectAltName=IP:127.0.0.1
""")
    owned.command([openssl, "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
                   "-subj", "/CN=Bkpr private UnifiedPush CA", "-addext", "basicConstraints=critical,CA:TRUE",
                   "-addext", "keyUsage=critical,keyCertSign,cRLSign", "-keyout", ca_key, "-out", ca])
    owned.command([openssl, "req", "-new", "-newkey", "rsa:2048", "-nodes", "-subj", "/CN=127.0.0.1",
                   "-keyout", key, "-out", csr])
    owned.command([openssl, "x509", "-req", "-days", "1", "-in", csr, "-CA", ca, "-CAkey", ca_key,
                   "-CAcreateserial", "-extfile", extensions, "-out", cert])
    return ca, cert, key


def listen(port: int) -> bool:
    with socket.socket() as connection:
        connection.settimeout(0.2)
        return connection.connect_ex(("127.0.0.1", port)) == 0


def private_network() -> dict:
    require(os.getuid() != 0, "Use the current non-root host UID")
    uid = str(os.getuid())
    require(Path("/proc/self/uid_map").read_text().split() == [uid, uid, "1"], "No private user namespace")
    ip = native("ip")
    command(ip, "link", "set", "lo", "up")
    links = json.loads(command(ip, "-j", "link", "show"))
    require([link["ifname"] for link in links] == ["lo"], "Fixture network is not loopback-only")
    require(not command(ip, "route") and not command(ip, "-6", "route", "show", "default"),
            "Fixture must not have an uplink route")
    return {"interfaces": ["lo"], "uplink": False, "namespace": os.readlink("/proc/self/ns/net")}


def run_server(args, root, owned, ca, cert, key):
    server = root / "ntfy"
    with tarfile.open(args.server, "r:gz") as archive, server.open("xb") as output:
        with archive.extractfile(SERVER_MEMBER) as member:
            shutil.copyfileobj(member, output)
    server.chmod(0o500)
    config = root / "ntfy.yml"
    config.write_text(f"""base-url: {ORIGIN}
listen-http: "-"
listen-https: "127.0.0.1:{HTTPS_PORT}"
cert-file: {cert}
key-file: {key}
cache-file: {root / 'ntfy.db'}
enable-web: false
log-file: {root / 'ntfy-private.log'}
log-level: ERROR
""")
    process = owned.start("ntfy", [server, "serve", "--config", config])
    wait_for(lambda: listen(HTTPS_PORT) or process.poll() is not None, "ntfy HTTPS listener")
    health = json.loads(command(native("curl"), "--noproxy", "*", "--cacert", ca,
                                "-fsS", f"{ORIGIN}/v1/health"))
    require(health.get("healthy") is True, "Private ntfy HTTPS health did not pass")
    return {"version": "v2.38.3", "archive_sha256": digest(args.server), "https_health": health}


def boot_device(args, root, owned, log, *, api="35", image_tag="default",
                hardware_keyboard=True, machine=None, gpu="swiftshader"):
    """Boot the selected owned emulator. `machine` is an optional new socket to control its virtual hardware."""
    avd_root = root / "avd"
    avd = avd_root / f"{AVD}.avd"
    avd.mkdir(parents=True)
    (avd_root / f"{AVD}.ini").write_text(f"avd.ini.encoding=UTF-8\npath={avd}\ntarget=android-{api}\n")
    (avd / "config.ini").write_text(f"""AvdId={AVD}
abi.type=x86_64
hw.cpu.arch=x86_64
hw.gpu.enabled=yes
hw.keyboard={"yes" if hardware_keyboard else "no"}
hw.lcd.height=2160
hw.lcd.width=1080
hw.lcd.density=420
hw.mainKeys=no
image.sysdir.1=system-images/android-{api}/{image_tag}/x86_64/
tag.id={image_tag}
PlayStore.enabled=false
""")
    device_env = {**owned.env, "ANDROID_HOME": str(args.sdk), "ANDROID_SDK_ROOT": str(args.sdk),
                  "ANDROID_USER_HOME": owned.env["HOME"], "ANDROID_AVD_HOME": str(avd_root),
                  "ANDROID_ADB_SERVER_PORT": str(ADB_PORT), "ADB_USB": "0", "ADB_MDNS": "0", "ADB_EMU": "0"}
    functional_lavapipe = api == "35" and gpu == "lavapipe"
    if functional_lavapipe:
        # Mesa's default pool scales with host CPUs, independently of the 2 emulated cores.
        device_env["LP_NUM_THREADS"] = "4"
    adb = args.sdk / "platform-tools/adb"
    previous, owned.env = owned.env, device_env
    try:
        adb_server = owned.start("adb", [adb, "-L", f"tcp:{ADB_PORT}", "--one-device", SERIAL,
                                        "server", "nodaemon"])
        def ready():
            require(adb_server.poll() is None, "Owned ADB server exited before binding")
            return listen(ADB_PORT)
        wait_for(ready, "owned loopback ADB readiness")
        emulator = owned.start("emulator", [args.sdk / "emulator/emulator", "-avd", AVD, "-port", "5556",
                                             "-accel", "on", "-gpu", gpu, "-no-window", "-noaudio",
                                             "-no-boot-anim", "-no-snapshot", "-cores", "2", "-memory", "2048",
                                             *(["-qemu", "-qmp", f"unix:{machine},server,nowait"] if machine else [])])
    finally:
        owned.env = previous
    ocr = Path(shutil.which(args.ocr) or args.ocr).resolve(strict=True)
    lab = AndroidLab(adb, ocr, ADB_PORT, device_env, log, serial=SERIAL)
    lab.machine = machine
    def device_ready():
        require(emulator.poll() is None, "Owned emulator exited before Android was ready")
        with contextlib.suppress(RuntimeError, subprocess.TimeoutExpired):
            return lab.command("wait for Android boot", *lab.adb_server, "-s", SERIAL, "shell", "-T",
                               "getprop", "sys.boot_completed", timeout=3).strip() == b"1"
        return False
    wait_for(device_ready, "boot of new owned emulator", 180)
    lab.verify_emulator()
    if functional_lavapipe:
        lab.receipt["lp_num_threads_requested"] = int(device_env["LP_NUM_THREADS"])
    major, _, minor = api.partition(".")
    require(lab.receipt["sdk"] == major, f"Expected disposable Android API {api}")
    if minor:
        full_sdk = lab.shell("read full API level", "getprop", "ro.build.version.sdk_full")
        lab.receipt["sdk_full"] = full_sdk
        require(full_sdk == api, f"Expected Android API {api}, got full SDK {full_sdk!r}")
    if not hardware_keyboard:
        detach_keyboard(lab)
    # First-boot broadcasts still change resource overlays, which recreates a running activity.
    lab.shell("let first-boot broadcasts finish", "am", "wait-for-broadcast-idle", timeout=90)
    lab.shell("set portrait geometry", "wm", "size", "1080x2160")
    lab.shell("set portrait density", "wm", "density", "420")
    lab.shell("wake emulator", "input", "keyevent", "KEYCODE_WAKEUP")
    lab.shell("unlock emulator", "wm", "dismiss-keyguard")
    lab.shell("keep owned screen awake", "svc", "power", "stayon", "true")
    for animation in ("window_animation_scale", "transition_animation_scale", "animator_duration_scale"):
        lab.shell("stabilize Android fixture controls", "settings", "put", "global", animation, 0)
    return lab


def start_distributor_settings(lab, owned, ca, apk):
    install(lab, apk, DISTRO)
    lab.shell("allow the fixture distributor notification", "pm", "grant", DISTRO, "android.permission.POST_NOTIFICATIONS")
    lab.shell("allow the fixture distributor background service", "dumpsys", "deviceidle", "whitelist", f"+{DISTRO}")
    hash_name = owned.command([native("openssl"), "x509", "-subject_hash_old", "-noout", "-in", ca]).stdout.strip().decode()
    require(re.fullmatch(r"[a-f0-9]{8}", hash_name), "Invalid fixture CA subject hash")
    labs = (*lab.adb_server, "-s", lab.serial)
    restart_adbd(lab, labs, "root", 0)
    destination = f"/data/misc/user/0/cacerts-added/{hash_name}.0"
    lab.shell("create fixture Android trust store", "mkdir", "-p", str(Path(destination).parent))
    lab.command("push private fixture CA to owned emulator", *lab.adb, "push", ca, destination)
    lab.shell("apply trust-store ownership and label", "sh", "-c", shlex.quote(
        f"chown system:system {destination} && chmod 644 {destination} && restorecon {destination}"))
    # Open the pinned upstream app's unexported Settings only on this owned AVD.
    # The preference is submitted and verified through the normal visible UI.
    launched = lab.shell("open owned upstream distributor settings", "am", "start", "-W", "-n",
                         f"{DISTRO}/.ui.SettingsActivity")
    require("Status: ok" in launched, "ntfy Settings did not launch")
    restart_adbd(lab, labs, "unroot", 2000)
    lab.command("reverse fixture HTTPS loopback", *lab.adb, "reverse", f"tcp:{HTTPS_PORT}", f"tcp:{HTTPS_PORT}")


def restart_adbd(lab, labs, verb, uid):
    restart = subprocess.run([*labs, verb], env=lab.env, capture_output=True, timeout=15)
    if restart.returncode:
        # adbd can close the transport before ADB receives the advisory status.
        unclean = restart.stderr.decode(errors="replace").strip()
        require("closed" in unclean or "offline" in unclean, f"Could not {verb} private adbd: {unclean}")
    lab.command("wait for restarted owned adbd", *labs, "wait-for-device")
    lab.verify_emulator()
    require(lab.shell("verify private adbd uid", "id", "-u") == str(uid), f"Owned adbd did not reach UID {uid}")


def detach_keyboard(lab):
    """Leave the owned emulator with only its on-screen keyboard and an unprivileged adbd."""
    def unprivileged():
        uid = lab.shell("verify private adbd uid", "id", "-u")
        require(uid == "2000", f"Owned adbd runs as UID {uid}")
        lab.receipt["adbd_uid"] = uid

    def detached():
        lab.verify_emulator()
        return "nokeys" in lab.receipt["android_configuration"].split("-")

    unprivileged()
    if not detached():
        # hw.keyboard=no still leaves QEMU's PS/2 keyboard, which Android counts as a hardware one.
        labs = (*lab.adb_server, "-s", lab.serial)
        try:
            restart_adbd(lab, labs, "root", 0)
            lab.shell("detach the PS/2 keyboard", "sh", "-c", shlex.quote(
                "set -e; cd /sys/bus/serio/drivers/atkbd; for port in serio*; do echo $port > unbind; done"))
        finally:
            restart_adbd(lab, labs, "unroot", 2000)
    wait_for(detached, "Android still reports a hardware keyboard")
    lab.expected_keyboard = "software"
    unprivileged()


def native_xml(lab):
    path = "/data/local/tmp/bkpr-push-window.xml"
    # A failed dump reports success and leaves the previous file, which shows an earlier screen.
    lab.shell("discard the previous UI hierarchy", "rm", "-f", path)
    lab.shell("inspect accessible native Android UI", "uiautomator", "dump", path, timeout=15)
    return ElementTree.fromstring(lab.shell("read UI hierarchy", "cat", path))


def editor(lab, label):
    """The named editor in the foreground app, or None while Android cannot describe it."""
    if lab.focused_activity() != ACTIVITY:
        return None
    try:
        nodes = native_xml(lab).iter("node")
    except (RuntimeError, subprocess.TimeoutExpired, ElementTree.ParseError):
        return None
    node = next((node.attrib for node in nodes if node.get("package") == PACKAGE
                 and node.get("class") == "android.widget.EditText" and node.get("content-desc") == label), None)
    if node is None:
        return None
    left, top, right, bottom = map(int, re.findall(r"-?\d+", node["bounds"]))
    require(right > left and bottom > top, f"{label} has empty bounds")
    return {"text": node["text"], "focused": node["focused"] == "true", "bounds": (left, top, right, bottom)}


def app_nodes(lab):
    """What accessibility reports of the foreground app, or nothing while the screen is changing."""
    if lab.focused_activity() != ACTIVITY:
        return []
    try:
        return [node.attrib for node in native_xml(lab).iter("node") if node.get("package") == PACKAGE]
    except (RuntimeError, subprocess.TimeoutExpired, ElementTree.ParseError):
        return []


def labelled(lab, label):
    """The first node whose label is `label`, alone or followed by its details."""
    return node_labelled(app_nodes(lab), label)


def node_labelled(nodes, label):
    names = lambda node: (node.get("content-desc", ""), node.get("text", ""))
    return next((node for node in nodes
                 if any(name == label or name.startswith(f"{label},") for name in names(node))), None)


def middle(node):
    left, top, right, bottom = map(int, re.findall(r"-?\d+", node["bounds"]))
    return (left + right) // 2, (top + bottom) // 2


def tap_shown(lab, label, timeout=40, *, hold_ms=0):
    """Tap the control `label` where it is, once it takes taps."""
    def ready():
        node = labelled(lab, label)
        return node if node and node["enabled"] == "true" else None

    lab.tap({"label": label, "tap": middle(wait_for(ready, f"{label} is not shown or stays disabled", timeout))},
            hold_ms=hold_ms)


def native_tap(lab, label, predicate, timeout=18):
    def node():
        tree = native_xml(lab)
        return next((element.attrib for element in tree.iter("node") if predicate(element.attrib)), None)
    element = wait_for(node, label, timeout)
    tap_native_element(lab, element, label)


def tap_native_element(lab, element, label):
    left, top, right, bottom = map(int, re.findall(r"\d+", element["bounds"]))
    require(right > left and bottom > top, "Native Android control has empty bounds")
    lab.shell(label, "input", "tap", (left + right) // 2, (top + bottom) // 2)


def select_text(lab, label, *, resource=None, timeout=18):
    native_tap(lab, f"tap native {label}", lambda row: row.get("text", "").casefold() == label.casefold()
               and (resource is None or row.get("resource-id", "").endswith(resource)), timeout=timeout)


def install(lab, apk, package):
    """Install on the pristine device and return the verified installed APK identity."""
    packages = lab.shell("check uninstalled package", "pm", "list", "packages", "-u", "--user", 0, package)
    require(f"package:{package}" not in packages.splitlines(), "Expected a pristine fixture package")
    status = lab.command(f"install {package}", *lab.adb, "install", apk, timeout=90)
    require(b"Success" in status.splitlines(), f"APK install did not confirm {package}")
    state = installed(lab, package)
    require(state["apk_sha256"] == digest(apk), f"Android runs another APK as {package}")
    return state


def installed(lab, package=PACKAGE):
    """The one APK that Android runs as `package`, its version and when the package was first installed."""
    path, = lab.shell("locate installed app", "pm", "path", "--user", 0, package).splitlines()
    require(path.startswith("package:"), "Android did not report the installed APK")
    state = lab.shell("read installed app state", "dumpsys", "package", package)
    fields = {name: re.search(rf"(?m)^\s*{key}=(.*?)(?: minSdk=.*)?$", state)[1]
              for name, key in (("version_code", "versionCode"), ("version_name", "versionName"),
                                ("first_installed", "firstInstallTime"))}
    apk = lab.shell("hash installed app", "sha256sum", path.removeprefix("package:"), timeout=30).split()[0]
    return {"apk_sha256": apk, **fields}


def replace(lab, old, new):
    """Require a Slint to Rune update of the same installed package, not a reinstall or downgrade."""
    slint, rune = ("lib/x86_64/libbkpr_mobile_android.so", "lib/x86_64/libbkpr_mobile_rune.so")
    for apk, expected, unexpected in ((old, slint, rune), (new, rune, slint)):
        with ZipFile(apk) as archive:
            libraries = {entry.filename for entry in archive.infolist() if entry.filename.startswith("lib/x86_64/")}
            require(expected in libraries and unexpected not in libraries,
                    f"{apk} must contain {expected} and not {unexpected}")
    before = installed(lab)
    require(before["apk_sha256"] == digest(old), "The app to upgrade is not the installed one")
    status = lab.command(f"upgrade {PACKAGE}", *lab.adb, "install", "-r", new, timeout=90)
    require(b"Success" in status.splitlines(), "APK upgrade was not confirmed")
    after = installed(lab)
    # A side-by-side package would install as successfully and leave the old app running.
    require(after["apk_sha256"] == digest(new), "Android still runs another APK after the upgrade")
    require(after["first_installed"] == before["first_installed"], "The upgrade reinstalled the package")
    require(int(after["version_code"]) > int(before["version_code"]), "The Rune version code did not increase")
    return {"before": before | {"native_library": slint}, "after": after | {"native_library": rune}}


def configure_ntfy(lab):
    control = screen_control(lab, "Default server")
    lab.shell("open ntfy Default server", "input", "tap", *control["tap"])
    edit = "io.heckel.ntfy:id/default_server_dialog_url"
    native_tap(lab, "focus ntfy default server field", lambda row: row.get("resource-id") == edit)
    lab.shell("select previous ntfy URL", "input", "keycombination", "KEYCODE_CTRL_LEFT", "KEYCODE_A")
    lab.shell("type private HTTPS URL", "input", "text", ORIGIN)
    save = "io.heckel.ntfy:id/default_server_dialog_action_save"
    native_tap(lab, "save private ntfy server", lambda row: row.get("resource-id") == save)
    wait_for(lambda: any(node.attrib.get("text") == ORIGIN for node in native_xml(lab).iter("node")),
             "ntfy Settings retained the private default server")
    return lab.save("private-ntfy-server", lab.screenshot()[0])


def screen_control(lab, label, *, save=None, timeout=35, activity=None, edge=None, beside=None, below=None,
                   text_only=False, form=False):
    previous = None
    def control():
        nonlocal previous
        if activity is None or lab.focused_activity() == activity:
            png, screen, _ = lab.screenshot()
            top = screen.height * 3 // 4 if edge == "bottom" else 0
            bottom = screen.height // 4 if edge == "top" else screen.height
            words = lab.words(screen.crop((0, top, screen.width, bottom)), form=form)
            if edge == "top":
                words = min(label_matches(words, label), key=lambda match: int(match[0]["top"]), default=[])
            if text_only and label_matches(words, label):
                return {"label": label}, png
            if result := label_control(words, label, 0, top, beside=beside, below=below):
                if result == previous:
                    return result, png
                previous = result
                return None
        previous = None
        return None

    result, png = wait_for(control, f"Android did not render {label!r}", timeout)
    if save:
        lab.save(save, png)
    return result


def foreground_control(lab, label, **kwargs):
    return screen_control(lab, label, activity=ACTIVITY, **kwargs)


def launch_visible_home(lab, label, *, save):
    """Launch once and require physical Home content even if the guest Activity wait times out."""
    began = time.monotonic()
    report = lab.receipt["home_launch"] = {"visible_after_s": None}
    result = lab.shell("start the owned foreground activity", "am", "start", "-W", "-a", "android.intent.action.MAIN",
                       "-c", "android.intent.category.LAUNCHER", "-n", ACTIVITY, timeout=30)
    report["activity_manager"] = result
    require("Status: ok" in result or "Status: timeout" in result, "Android rejected the foreground activity launch")
    if "Status: timeout" in result:
        with contextlib.suppress(RuntimeError, subprocess.SubprocessError):
            lab.save(f"{save}-activity-timeout", lab.screenshot()[0])
        diagnostics = [("last-anr", ("dumpsys", "activity", "lastanr"))]
        with contextlib.suppress(RuntimeError, subprocess.SubprocessError):
            pid = lab.process()
            report["diagnostic_pid"] = pid
            diagnostics[:0] = [("native-stacks", ("debuggerd", "-b", pid)),
                               ("art-sigquit", ("run-as", PACKAGE, "kill", "-3", pid))]
        for name, args in diagnostics:
            try:
                if name != "last-anr" and lab.process() != pid:
                    report[name] = "original app process retired"
                    continue
                reply = subprocess.run([*lab.adb, "shell", "-T", *map(str, args)], env=lab.env, capture_output=True,
                                       timeout=15, check=False)
                (lab.output / f"{save}-{name}.txt").write_bytes(reply.stdout + b"\n[stderr]\n" + reply.stderr)
                report[name] = reply.returncode
            except subprocess.TimeoutExpired:
                report[name] = "diagnostic timed out"
            except RuntimeError as error:
                report[name] = str(error)
    foreground_control(lab, label, save=save, text_only=True, timeout=60)
    report["visible_after_s"] = round(time.monotonic() - began, 3)


def close_keyboard(lab):
    """Hide an open keyboard with Back, so that the next Back can leave the page."""
    if lab.settled_keyboard():
        lab.key("BACK")
        wait_for(lambda: not lab.settled_keyboard(), "Back did not hide the keyboard")


def leave_app(lab):
    """Go Home and return what Android shows once Bkpr has neither the focus nor the resumed activity."""
    lab.key("HOME")

    def inactive():
        current, resumed = lab.focused_activity(), lab.top_resumed_activity()
        if current and resumed and PACKAGE not in current and PACKAGE not in resumed:
            return {"focused": current, "top_resumed": resumed}
        return None

    try:
        return wait_for(inactive, "Android Home did not background Bkpr")
    except TimeoutError:
        (lab.output / "activities.txt").write_text(
            lab.shell("keep Android's activity report", "dumpsys", "activity", "activities"))
        raise


def background(lab):
    state = leave_app(lab)
    wait_for(lambda: not ssh_connections(), "foreground SSH remained after backgrounding")
    return state


def active_alerts(lab):
    report = lab.shell("read Android active notification records", "dumpsys", "notification", "--noredact")
    _, _, listing = report.partition("  Notification List:")
    active = listing.partition("\n  mMaxPackageEnqueueRate=")[0]
    return [record for record in re.split(r"(?m)(?=^\s*NotificationRecord\()", active)
            if re.match(r"\s*NotificationRecord\([^\n]*\bpkg=" + re.escape(PACKAGE) + r"\b", record)]


def tap_foreground(lab, label, **options):
    lab.tap(foreground_control(lab, label, **options))


def glass_unavailable(lab, save):
    """Require a visible explanation and no glass controls on Settings on an unsupported Android release."""
    foreground_control(lab, "Appearance", text_only=True)
    foreground_control(lab, "Android 17", save=save, text_only=True)
    nodes = app_nodes(lab)
    require(node_labelled(nodes, "Back to sessions"), "No foreground Settings tree for fallback")
    controls = ("Glass effects", "Blur radius", "Tint opacity", "Reset glass")
    require(not any(node_labelled(nodes, label) for label in controls),
            "Android Settings exposed controls for unsupported glass")


def open_settings(lab, *, slint=False):
    if slint:
        title = foreground_control(lab, "Sessions", edge="top")
        _, screen, _ = lab.screenshot()
        # The Slint fixture has no exposed label for the icon-only button on the title row.
        center = round(screen.width - 42 * lab.display_scale())
        lab.tap({"label": "Settings", "tap": (center, title["tap"][1])})
    else:
        tap_shown(lab, "Settings", hold_ms=120)
    foreground_control(lab, "Settings", edge="top")
    foreground_control(lab, "Notifications", save="bkpr-settings", text_only=True)


def native_step(lab, name, action):
    """Run one step in an Android system screen, keeping what it looked like."""
    lab.save(name, lab.screenshot()[0])
    try:
        action()
    except TimeoutError:
        (lab.output / f"{name}.xml").write_bytes(
            b"\n".join(repr(node.attrib).encode() for node in native_xml(lab).iter("node")))
        raise


def choose_download_folder(lab, folder, *, save, slint=False):
    """Grant an existing folder through the OS picker and require the app to show its name."""
    open_settings(lab, slint=slint)
    tap_foreground(lab, "Choose folder", save=f"{save}-settings")
    wait_for(lambda: lab.focused_activity() not in (None, ACTIVITY), "the folder picker did not open")
    for step, label in (("folder", folder), ("folder-open", "Use this folder"), ("folder-grant", "Allow")):
        native_step(lab, f"{save}-{step}", lambda: select_text(lab, label))
    wait_for(lambda: lab.focused_activity() == ACTIVITY, "the folder picker did not return")
    foreground_control(lab, folder, save=f"{save}-folder-chosen", text_only=True)


def reveal_pairing(lab):
    """Scroll down half a screen: pairing controls and their results open below the fold."""
    _, screen, _ = lab.screenshot()
    middle = screen.width // 2
    # A slow drag ends without a fling, so the next control lookup sees a settled page.
    lab.shell("scroll to notification pairing", "input", "swipe", middle, screen.height * 3 // 4,
              middle, screen.height // 4, 1200)


def connect_host(lab, host, receipt, *, enable_session=False, password=None):
    def tap(label, **options):
        tap_foreground(lab, label, **options)

    lab.shell("keep owned screen awake", "svc", "power", "stayon", "true")
    lab.launch()
    tap("Manage sessions", save="bkpr-home", edge="bottom")
    require(lab.device_key() is None, "Fresh Bkpr unexpectedly had a device key")
    tap("Create device key")
    public = wait_for(lab.device_key, "Public device key export")
    config, _ = host.prepare_ssh(public, password=password)
    ssh_bridge = f"tcp:{SSH_PORT}"
    lab.command("open owned SSH transport", *lab.adb, "reverse", ssh_bridge, ssh_bridge)
    lab.add_host({"address": f"localhost:{SSH_PORT}", "username": config["username"]}, None,
                 label="bkpr-private-host")
    with socket.socket() as stalled:
        stalled.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        stalled.bind(("127.0.0.1", SSH_PORT))
        stalled.listen(1)
        tap("Off", save="bkpr-enable-remote")
        foreground_control(lab, "Reading SSH host fingerprint…", save="bkpr-host-probe-spinner",
                           text_only=True, timeout=9)
        foreground_control(lab, "deadline has elapsed", save="bkpr-host-probe-error", text_only=True)
    sshd = host.start_ssh("sshd")
    tap("Retry")
    foreground_control(lab, "Verify SSH host", save="bkpr-first-host-fingerprint", text_only=True)
    wait_for(lambda: not ssh_connections(), "Host probe left an SSH socket open")
    ssh_log = lab.output / "sshd.log"
    pre_auth = wait_for(lambda: text if "preauth" in (text := ssh_log.read_text()) else None,
                        "OpenSSH did not log the closed pre-authentication probe")
    require("Accepted" not in pre_auth, "The host-key probe attempted authentication")
    _, screen, _ = lab.screenshot()
    lab.tap({"label": "Outside the trust dialog", "tap": (screen.width // 2, screen.height // 5)})
    foreground_control(lab, "Verify SSH host", text_only=True)
    lab.key("BACK")
    foreground_control(lab, "Manage sessions", edge="top", text_only=True)
    tap("Off")
    tap("Trust and connect", save="bkpr-trust-and-connect", form=True)
    if password is not None:
        verify_password_choices(lab, host, ssh_log, public, password, receipt)
    foreground_control(lab, SESSION, save="bkpr-verified-sessions")
    require("Accepted publickey" in ssh_log.read_text(), "Trusted host did not authenticate the device key")
    receipt["ssh_onboarding"] = {"address": f"localhost:{SSH_PORT}", "preauth": True,
                                 "authenticated_after_explicit_trust": True}
    if enable_session:
        tap(SESSION)
    lab.key("BACK")
    return sshd, ssh_bridge


def sign_in_with_password(lab, password, *, install_key=False, save_prompt="bkpr-password-prompt"):
    """Submit the visible SSH password form once, leaving key installation off unless requested."""
    foreground_control(lab, "SSH password", save=save_prompt, text_only=True, timeout=60)
    if install_key:
        tap_foreground(lab, "public key for future", form=True)
    field = wait_for(lambda: editor(lab, "Password"), "the SSH password field did not appear")
    require(not field["text"], "The SSH password field was already filled in")
    left, top, right, bottom = field["bounds"]
    lab.tap({"label": "Password entry", "tap": ((left + right) // 2, (top + bottom) // 2)})
    wait_for(lambda: (seen := editor(lab, "Password")) and seen["focused"], "the password field took no focus")
    # Keep the password out of the command arguments that a timeout would report.
    lab.shell("type the disposable fixture password", "sh", "-c",
              shlex.quote('IFS= read -r secret && input text "$secret"'), data=f"{password}\n".encode())
    submit_password(lab)


def submit_password(lab):
    """Submit the password typed in the focused SSH form."""
    # Enter in the editor moves focus to Connect; it doesn't submit.
    lab.key("ENTER")
    previous = None

    def settled():
        # The form moves as the keyboard closes. OCR can miss a button inside its focus ring.
        nonlocal previous
        node = labelled(lab, "Connect")
        seen = middle(node) if node and node["enabled"] == "true" else None
        previous, equal = seen, seen is not None and seen == previous
        return seen if equal else None

    lab.tap({"label": "Connect", "tap": wait_for(settled, "the password form offers no Connect button", 35)})


def verify_password_choices(lab, host, ssh_log, public, password, receipt):
    askpass = host.root / "fixture-askpass"
    askpass.write_text(f"#!{native('sh')}\nprintf '%s\\n' {shlex.quote(password)}\n")
    askpass.chmod(0o500)
    known_hosts = host.root / "known_hosts"
    known_hosts.write_text(f"[127.0.0.1]:{SSH_PORT} " + (host.root / "host.pub").read_text())
    host.owned.command([native("env"), f"SSH_ASKPASS={askpass}", "SSH_ASKPASS_REQUIRE=force",
                        native("ssh"), "-F", "/dev/null", "-p", SSH_PORT,
                        "-o", "PreferredAuthentications=password", "-o", "NumberOfPasswordPrompts=1",
                        "-o", f"UserKnownHostsFile={known_hosts}", "-o", "StrictHostKeyChecking=yes",
                        "bkpr-push-fixture@127.0.0.1", "exec 'bkpr' list"], timeout=12)
    askpass.unlink()
    initial_log = ssh_log.read_text()

    keys = Path(host.owned.env["HOME"]) / ".ssh/authorized_keys"
    sign_in_with_password(lab, password)
    foreground_control(lab, SESSION, save="bkpr-password-connected")
    require(not keys.exists(), "Unchecked key installation wrote to authorized_keys")
    require("Accepted password" in ssh_log.read_text()[len(initial_log):]
            and "Accepted publickey" not in ssh_log.read_text()[len(initial_log):],
            "Password-only visit did not sign in with only the password")
    lab.restart()
    tap_foreground(lab, "Manage sessions", edge="bottom")
    sign_in_with_password(lab, password, install_key=True)
    foreground_control(lab, SESSION, save="bkpr-password-enrolled")
    require(keys.read_bytes().strip() == b" ".join(public.split()[:2]),
            "Enrollment did not install exactly the device public key")
    baseline = ssh_log.read_text()
    lab.restart()
    tap_foreground(lab, "Manage sessions", edge="bottom")
    foreground_control(lab, SESSION, save="bkpr-key-only-after-restart")
    require("Accepted publickey" in ssh_log.read_text()[len(baseline):]
            and "Accepted password" not in ssh_log.read_text()[len(baseline):],
            "Restart did not use only the enrolled key")
    receipt["password_choices"] = {"unchecked_left_keys_untouched": True,
                                   "checked_verified_key_after_restart": True}


def enroll(lab, host, receipt, *, enable_session=False, slint=False):
    sshd, ssh_bridge = connect_host(lab, host, receipt, enable_session=enable_session)

    def tap(label, **options):
        tap_foreground(lab, label, **options)

    require(host.push("list")["destinations"] == [], "Fresh fixture daemon already had a push destination")
    require(not active_alerts(lab), "Bkpr posted before explicit pairing")
    open_settings(lab, slint=slint)
    reveal_pairing(lab)
    tap("Allow notifications")
    select_text(lab, "Allow", resource=":id/permission_allow_button")
    try:
        wait_for(lambda: lab.focused_activity() == ACTIVITY, "Android permission flow did not return to Bkpr")
    except TimeoutError as error:
        raise RuntimeError(f"Android permission dialog did not return to Bkpr "
                           f"(focus={lab.focused_activity()}, resumed={lab.top_resumed_activity()})") from error
    _, screen, _ = lab.screenshot()
    if label_matches(lab.words(screen.crop((0, 0, screen.width, screen.height // 4))), "Sessions"):
        open_settings(lab, slint=slint)
    reveal_pairing(lab)
    tap("Pair notifications", save="bkpr-explicit-pair")
    reveal_pairing(lab)
    tap("Advanced options")
    reveal_pairing(lab)
    private_cidrs = foreground_control(lab, "Trusted private push server")
    private_cidrs["tap"][1] += round(27 * lab.display_scale())
    lab.tap(private_cidrs)
    lab.shell("type narrow HTTPS exception", "input", "text", "127.0.0.1/32")
    if lab.keyboard_visible():
        lab.key("BACK")
    tap("ntfy", save="bkpr-select-ntfy")

    def destination(state):
        return next((row for row in host.push("list")["destinations"] if row["state"] == state), None)

    try:
        active = wait_for(lambda: destination("active"), "Encrypted challenge did not prove the real distributor route", 65)
    finally:
        receipt["enrollment_diagnostics"] = host.push("diagnostics")
        receipt["enrollment_destinations"] = host.push("list")["destinations"]
    receipt["enrollment"] = active
    challenges = [job for job in receipt["enrollment_diagnostics"]["jobs"] if job["kind"] == "challenge"]
    require(len(challenges) == 1 and challenges[0]["state"] == "accepted"
            and challenges[0]["destination_id"] == active["destination_id"],
            "Proven enrollment lacked the expected owned HTTPS challenge acceptance")
    foreground_control(lab, "Notifications paired", save="bkpr-paired", text_only=True)
    require(not active_alerts(lab), "Encrypted challenge should not create OS notification content")
    return sshd, ssh_bridge


MARKDOWN = """## Build **ready**

The `mobile` check *passed*; ~~retry~~ is not needed. See [the report](https://example.org/report).

- [x] Unit tests
- [ ] Review &amp; merge

```sh
just android-notify
```

![Shade](https://example.org/shade.png)"""
READABLE = ("Build ready The mobile check passed; [struck: retry] is not needed. See the report. ☑ Unit tests "
            "☐ Review & merge just android-notify [image: Shade]")


def shade_row(lab, text):
    """Find the expandable shade row showing exactly this body."""
    for row in native_xml(lab).iter("node"):
        if row.get("resource-id") == "com.android.systemui:id/expandableNotificationRow":
            if any(node.get("text") == text for node in row.iter("node")):
                return row
    return None


def verify_markdown(lab, host, receipt):
    """Show rendered chat bodies in both real shade layouts, then open the original chat."""
    result = receipt["markdown"] = {}

    def deliver(body, text):
        host.post_report(body)
        wait_for(lambda: any("CATEGORY_MESSAGE" in alert or "category=msg" in alert for alert in active_alerts(lab)),
                 "Chat attention did not reach Android", 45)
        lab.shell("open Android notification shade", "cmd", "statusbar", "expand-notifications")
        return wait_for(lambda: shade_row(lab, text), f"The shade did not show {text!r}")

    def toggle(row):
        button, = [node for node in row.iter("node") if node.get("resource-id") == "android:id/expand_button"]
        state = button.get("content-desc")
        tap_native_element(lab, button.attrib, f"{state} the Android notification")

        def toggled():
            current = shade_row(lab, READABLE)
            labels = [] if current is None else [node.get("content-desc") for node in current.iter("node")
                                                 if node.get("resource-id") == "android:id/expand_button"]
            return current if labels and labels != [state] else None

        return state, wait_for(toggled, "The notification did not change layout")

    def open_chat(row, save):
        title = next(node for node in row.iter("node") if node.get("resource-id") == "android:id/title")
        tap_native_element(lab, title.attrib, "tap the chat notification")
        foreground_control(lab, "Message #desk", save=save, timeout=40, text_only=True)
        require(not active_alerts(lab), "The tapped chat notification is still active")
        return title.get("text")

    background(lab)
    # Only the UnifiedPush receiver may start the process that renders this alert.
    def ended():
        # Android ignores the request until the stopped activity's process is cached.
        lab.shell("end the cached Bkpr process", "am", "kill", PACKAGE)
        return PACKAGE not in lab.shell("list Android processes", "ps", "-A", "-o", "NAME").split()

    wait_for(ended, "Android kept the cached Bkpr process")
    result["cold_receiver"] = True
    row = deliver(MARKDOWN, READABLE)
    for _ in range(2):
        png = lab.screenshot()[0]
        state, row = toggle(row)
        # The button names the action, so "Collapse" describes an expanded layout.
        name = {"Collapse": "expanded", "Expand": "collapsed"}[state]
        result[name] = lab.save(f"android-markdown-{name}", png)
    require({"expanded", "collapsed"} <= result.keys(), "Both notification layouts were not captured")
    result["title"] = open_chat(row, "bkpr-markdown-tap-destination")
    background(lab)
    # A body of invisible characters reaches Android exactly like an opted-out one: without message_text.
    row = deliver("\u200b", "Needs attention")
    result["without_text"] = lab.save("android-markdown-without-text", lab.screenshot()[0])
    open_chat(row, "bkpr-without-text-tap-destination")


def accept(args, lab, owned, root, ca, receipt):
    apk = root / "bkpr.apk"
    shutil.copyfile(args.upgrade_from or args.apk, apk)
    apk.chmod(0o400)
    receipt["apk_sha256"] = digest(apk)
    install(lab, apk, PACKAGE)
    host = Host(args.pair, owned, root, ca, receipt)
    sshd, ssh_bridge = enroll(lab, host, receipt, slint=bool(args.upgrade_from))
    active = receipt["enrollment"]
    updated = host.push("update", request_id="fixture-filters",
                        destination_id=active["destination_id"], generation=active["generation"],
                        scope={"session_id": host.session["session_id"], "workspace_id": None, "pane_id": None},
                        kinds=["attention"])
    require(updated["generation"] > active["generation"], "Host filters did not change revision")
    receipt["filter_update"] = updated
    lab.shell("stop Bkpr to discard process-local push state", "am", "force-stop", PACKAGE)
    if args.upgrade_from:
        # Android itself drops the notifications of an app it replaces, so upgrade before the first.
        receipt["upgrade"] = replace(lab, args.upgrade_from, args.apk)
    lab.launch()
    open_settings(lab)
    reveal_pairing(lab)
    tap_foreground(lab, "View paired devices", beside="Pair notifications")
    reveal_pairing(lab)
    foreground_control(lab, "Notifications paired", save="bkpr-paired-after-restart", text_only=True)
    receipt["paired_after_restart"] = True
    receipt["background"] = background(lab)
    sshd.terminate()
    sshd.wait(timeout=15)
    lab.command("remove Android SSH route while backgrounded", *lab.adb, "reverse", "--remove", ssh_bridge)
    require(not ssh_listening() and not ssh_connections(), "SSH is still available during push delivery")
    receipt["background"].update(ssh_listener=False, android_ssh_route=False, established_ssh=0)
    lab.save("background-launcher", lab.screenshot()[0])

    require(not host.records(), "Fixture source had preexisting attention notifications")
    host.emit("attention")
    record, = wait_for(host.records, "Canonical OSC question did not produce durable attention")
    require(record["source"]["pane_id"] == host.pane and record["attention_kind"] == "question",
            "Unexpected authority or semantic status on durable attention")

    def accepted_job():
        matches = [row for row in host.push("diagnostics")["jobs"]
                   if row["kind"] == "notification" and row["state"] == "accepted"]
        return matches[0] if len(matches) == 1 else None

    job = wait_for(accepted_job, "Owned HTTPS provider did not accept the notification")
    require(job["destination_id"] == active["destination_id"] and job["generation"] == updated["generation"],
            "Notification job did not use the updated filters for the original subscription")
    alert, = wait_for(lambda: active_alerts(lab), "Background Bkpr did not post a native Android notification", 45)
    heading, text = "Claude", "Question needs attention"
    require(heading in alert and text in alert and SESSION in alert and WORKSPACE in alert
            and PROMPT not in alert and "processed-attention" not in alert,
            "Android notification content/labels did not match")
    require(not ssh_listening() and not ssh_connections() and PACKAGE not in (lab.top_resumed_activity() or ""),
            "Android notification was not delivered with Bkpr backgrounded and SSH offline")
    receipt["attention"] = {"record": record, "provider_job": job, "android_notification_posted": True}
    lab.shell("open Android notification shade", "cmd", "statusbar", "expand-notifications")

    def displayed():
        nodes = list(native_xml(lab).iter("node"))
        if any(node.get("text") == text for node in nodes):
            return next((node.attrib for node in nodes if node.get("text") == heading), None)
        return None

    shade = wait_for(displayed, "Real Android notification shade did not render the title and fixed status")
    receipt["visible_notification"] = {**lab.save("android-notification-shade", lab.screenshot()[0]),
                                       "title": heading, "text": text,
                                       "session": SESSION, "workspace": WORKSPACE}
    if args.pairing_only:
        host.stop()
        return
    host.start_ssh("sshd-for-explicit-tap")
    lab.command("restore Android SSH route for explicit tap", *lab.adb, "reverse", ssh_bridge, ssh_bridge)
    tap_native_element(lab, shade, "tap actual Android notification")
    foreground_control(lab, WORKSPACE, save="bkpr-notification-tap-destination", timeout=40)
    receipt["tap"] = {"session_id": host.session["session_id"], "workspace": WORKSPACE}
    require(not active_alerts(lab), "OS notification still active after the actual tap")
    verify_markdown(lab, host, receipt)

    # Start from the root page for the revocation checks.
    lab.shell("stop Bkpr after its notification taps", "am", "force-stop", PACKAGE)
    lab.launch()
    open_settings(lab)
    reveal_pairing(lab)
    tap_foreground(lab, "View paired devices", beside="Pair notifications")
    reveal_pairing(lab)
    row = foreground_control(lab, "active", save="bkpr-revoke-exact-destination")
    _, screen, _ = lab.screenshot()
    scale = lab.display_scale()
    width = min(screen.width / scale, 574)
    gutter = 14 if screen.width / scale < 345 else 18
    # The trailing icon is centered in its 36px button inside the panel's 10px padding.
    center = round(screen.width / 2 + (width / 2 - gutter - 10 - 18) * scale)
    lab.tap({"label": "Revoke exact destination", "tap": (center, row["tap"][1])})
    reveal_pairing(lab)
    tap_foreground(lab, "Confirm revoke", save="bkpr-confirm-revoke")
    revoked = wait_for(lambda: next((row for row in host.push("list")["destinations"]
                                    if row["destination_id"] == active["destination_id"]
                                    and row["generation"] == updated["generation"]
                                    and row["state"] == "revoked"), None),
                       "Visible Android Revoke did not retire the updated enrollment")
    receipt["revocation"] = revoked
    baseline = host.push("diagnostics")
    retained = {row["id"] for row in host.records()}
    background(lab)
    host.emit("working")
    host.emit("attention")
    later = wait_for(lambda: [row for row in host.records() if row["id"] not in retained],
                     "A distinct post-revocation attention was not durably recorded")
    second, = later
    require(second["source"]["pane_id"] == host.pane and second["sequence"] > record["sequence"],
            "Post-revocation event did not belong to the original source")
    # The durable commit fixes outbox admission; also observe the OS for late replay.
    time.sleep(8)
    require(host.push("diagnostics") == baseline and not active_alerts(lab),
            "Revoked destination admitted or displayed another push")
    receipt["revocation_after_attention"] = {"record": second, "new_push_jobs": 0, "android_notification_posted": False}
    host.stop()


def selection(args):
    ssh, distributor, delivery, tap, revoke = (
        "SSH onboarding", "configure private distributor", "pair and receive background notification",
        "notification tap and Markdown", "revocation")
    upgrade = "upgrade the paired Slint app to Rune"
    if args.ssh_only:
        return check_result(args, (ssh,), mode="ssh-only", skipped=(distributor, delivery, tap, revoke),
                            not_applicable=(upgrade,))
    if args.preflight:
        return check_result(args, (distributor,), mode="preflight", skipped=(ssh, delivery, tap, revoke),
                            not_applicable=(upgrade,))
    if args.pairing_only:
        return check_result(args, (ssh, distributor, delivery), mode="pairing-only", skipped=(tap, revoke),
                            not_applicable=(upgrade,))
    checks = (ssh, distributor, delivery, tap, revoke)
    return (check_result(args, (*checks, upgrade)) if args.upgrade_from
            else check_result(args, checks, not_applicable=(upgrade,)))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for arg in ("sdk", "pair", "apk", "out"):
        parser.add_argument(f"--{arg}", type=lambda path: Path(path).absolute(), required=True)
    for arg in ("distributor", "server"):
        parser.add_argument(f"--{arg}", type=lambda path: Path(path).absolute())
    parser.add_argument("--upgrade-from", type=lambda path: Path(path).absolute(),
                        help="Pair this APK first, then install --apk over it before the first notification")
    parser.add_argument("--ocr", default="tesseract")
    modes = parser.add_mutually_exclusive_group()
    modes.add_argument("--preflight", action="store_true", help="Configure the real private distributor only")
    modes.add_argument("--pairing-only", action="store_true",
                       help="Stop once the paired app received its first notification in the background")
    modes.add_argument("--ssh-only", action="store_true", help="Verify SSH onboarding without starting ntfy")
    parser.add_argument("--fixture-root", type=Path, help=argparse.SUPPRESS)
    args = parser.parse_args()
    if not args.ssh_only and (args.distributor is None or args.server is None):
        parser.error("--distributor and --server are required unless --ssh-only is set")
    if args.upgrade_from and (args.ssh_only or args.preflight or args.pairing_only):
        parser.error("--upgrade-from requires the full push exercise")
    os.umask(0o077)
    if args.fixture_root is None:
        if not args.ssh_only:
            require(digest(args.distributor) == DISTRO_APK_SHA256 and digest(args.server) == SERVER_SHA256,
                    "Expected exact upstream ntfy Android v1.25.2 and ntfy server v2.38.3 releases")
        require(os.access("/dev/kvm", os.R_OK | os.W_OK), "Owned emulator requires KVM access")
        args.out.mkdir(mode=0o700, parents=True)
        with tempfile.TemporaryDirectory(prefix="bp-", dir="/tmp") as root:
            argv = [native("unshare"), "--map-current-user", "--keep-caps", "--mount", "--propagation", "private",
                    "--net", "--pid", "--fork", "--kill-child=KILL", "--mount-proc", "--", sys.executable, __file__,
                    *sys.argv[1:], "--fixture-root", root]
            result = subprocess.run(argv, timeout=900)
        path = args.out / "acceptance.json"
        receipt = json.loads(path.read_text()) if path.is_file() else selection(args)
        receipt["private_root_removed"] = not Path(root).exists()
        write_json(path, receipt)
        result.check_returncode()
        require(receipt["selected_passed"], "Android push fixture returned without completing its selected checks")
        return
    receipt = selection(args)
    receipt.update(preflight=args.preflight, network=private_network(), scripts=fixture_scripts())
    root = args.fixture_root
    require(root.is_dir() and not any(root.iterdir()), "Expected empty owned fixture root")
    owned = OwnedProcesses(private_env(root / "e"), args.out)
    owned.env["PATH"] = os.defpath
    lab = None
    try:
        ca, cert, key = certificate(root, owned)
        if not args.ssh_only:
            receipt["upstream_distributor_sha256"] = digest(args.distributor)
            receipt["provider"] = run_server(args, root, owned, ca, cert, key)
        lab = boot_device(args, root, owned, args.out)
        receipt["emulator"] = lab.receipt
        if args.ssh_only:
            install(lab, args.apk, PACKAGE)
            host = Host(args.pair, owned, root, ca, receipt)
            connect_host(lab, host, receipt, password="DisposableFixturePassword28")
            host.stop()
        else:
            start_distributor_settings(lab, owned, ca, args.distributor)
            receipt["private_configuration"] = configure_ntfy(lab)
            if not args.preflight:
                accept(args, lab, owned, root, ca, receipt)
    except BaseException as error:
        receipt["failure"] = str(error)
        if lab is not None:
            with contextlib.suppress(RuntimeError, subprocess.SubprocessError):
                lab.save("last-android", lab.screenshot()[0])
        raise
    finally:
        if lab is not None:
            with contextlib.suppress(RuntimeError, subprocess.SubprocessError):
                (args.out / "android.log").write_bytes(lab.command(
                    "collect owned Android diagnostics", *lab.adb, "logcat", "-d", "-v", "threadtime", timeout=20))
        try:
            receipt["cleanup"] = owned.close()
            if "failure" not in receipt:
                finish_checks(receipt)
        finally:
            write_json(args.out / "acceptance.json", receipt)


if __name__ == "__main__":
    main()
