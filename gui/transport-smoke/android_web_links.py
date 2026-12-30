"""Tap real chat links in a disposable, loopback-only Android emulator and see what Android opens."""

import argparse
import contextlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import re
import shlex
import subprocess
import sys
from threading import Thread
from xml.etree import ElementTree

sys.path.insert(0, str(Path(__file__).resolve().parent))

from run import require, wait_for
from android import ACTIVITY, PACKAGE
from android_chat import COMPOSER
from android_checks import check_result, run
from android_glass import chat, onboard_release, sdk_view
from labels import label_matches
from push import (boot_device, close_keyboard, editor, foreground_control, install, native_xml, node_labelled,
                  tap_native_element, tap_shown)
from push_host import Host
from runtime import native

RECEIVER = "dev.bkpr.fixture.weblink"
RECEIVER_ACTIVITY = f"{RECEIVER}/{RECEIVER}.LinkActivity"
DOMAIN = "bkpr-native.localhost"
CHROME = "com.android.chrome"
CUSTOM_TAB = f"{CHROME}/org.chromium.chrome.browser.customtabs.CustomTabActivity"
# The AOSP image's only browser, which has no Custom Tabs.
PLAIN_BROWSER = "org.chromium.webview_shell"
DRAFT = "Unsent web link fixture draft"
UNAVAILABLE = "No app can open this link"
CHECKS = ("Browser presentation, navigation and Back", "App Link handoff", "No browser", "Exact retained draft")
PAGES = {
    "/page": '<h1>Local web page</h1><p><a href="/next">Next local page</a></p>',
    "/next": "<h1>Second local page</h1>",
}


class Pages(BaseHTTPRequestHandler):
    def do_GET(self):
        self.server.requests.append(self.path)
        if page := PAGES.get(self.path):
            body = f'<!doctype html><meta name="viewport" content="width=device-width">{page}'.encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        else:
            self.send_error(404)

    def log_message(self, *_):
        pass


@contextlib.contextmanager
def listening():
    with ThreadingHTTPServer(("127.0.0.1", 0), Pages) as server:
        server.requests = []
        thread = Thread(target=server.serve_forever)
        thread.start()
        try:
            yield server
        finally:
            server.shutdown()
            thread.join()


def controls(lab, package):
    with contextlib.suppress(RuntimeError, subprocess.TimeoutExpired, ElementTree.ParseError):
        return [node.attrib for node in native_xml(lab).iter("node") if node.get("package") == package]
    return []


def browser_page(lab, browser, headline, screenshot=None):
    """Wait for `headline` in the browser's page, and return the component that shows it."""
    def ready():
        # In this order, as the browser may first pass the link through another activity.
        if not node_labelled(controls(lab, browser), headline):
            return None
        component = lab.top_resumed_activity()
        return component if component and component.startswith(f"{browser}/") else None

    component = wait_for(ready, f"{browser} did not show {headline!r}", 60)
    if browser == CHROME:
        require(component == CUSTOM_TAB, f"Chrome opened {component}, not a Custom Tab")
    if screenshot:
        lab.save(screenshot, lab.screenshot()[0])
    return component


def task_of(lab, component):
    """The task that holds `component`, whose class Android may print in its short form."""
    package, name = component.split("/")
    names = {name, name.removeprefix(package)}
    report = lab.shell("read the activity tasks", "dumpsys", "activity", "activities")
    tasks = {task for shown, task in re.findall(
        rf"ActivityRecord\{{\S+ u0 {re.escape(package)}/(\S+) t(\d+)", report) if shown in names}
    require(len(tasks) == 1, f"Expected {component} in one task, found {tasks}")
    return tasks.pop()


def tap_chat(lab, label):
    lab.tap(foreground_control(lab, label))


def preserved_draft(lab):
    wait_for(lambda: (entry := editor(lab, COMPOSER)) and entry["text"] == DRAFT,
             "The chat did not return with the exact unsent draft")
    require(not lab.settled_keyboard(), "Returning to chat reopened the keyboard")


def without_browser(lab, browser):
    """Tap a link while no app can open it: Bkpr must stay in front and say so."""
    lab.shell("take the only browser away", "pm", "disable-user", "--user", 0, browser)
    try:
        tap_chat(lab, "Open local web")
        # The toast is gone after two seconds, so read the pictures afterwards.
        shots = [lab.screenshot() for _ in range(5)]
        said = next((png for png, screen, _ in shots if label_matches(lab.words(screen), UNAVAILABLE)), None)
        lab.save("04-no-browser", said or shots[0][0])
        require(said, "Bkpr did not say that nothing can open the link")
        require(lab.top_resumed_activity() == ACTIVITY, "Bkpr left the front without a browser")
    finally:
        lab.shell("give the browser back", "pm", "enable", "--user", 0, browser)


def check_links(lab, host, web, browser, proof):
    direct = f"https://{DOMAIN}/native/direct"
    host.post_report(f"[Open local web](http://127.0.0.1:{web.server_port}/page)\n\n[Open native app]({direct})")
    port = f"tcp:{web.server_port}"
    lab.command("forward the owned loopback web endpoint", *lab.adb, "reverse", port, port)

    chat(lab)
    tap_shown(lab, COMPOSER)
    lab.shell("type the unsent draft", "input", "text", DRAFT.replace(" ", "%s"))
    wait_for(lambda: (entry := editor(lab, COMPOSER)) and entry["text"] == DRAFT, "The draft did not appear")
    close_keyboard(lab)
    original_pid = lab.process()

    tap_chat(lab, "Open local web")
    component = browser_page(lab, browser, "Local web page", "01-browser")
    proof["browser_component"] = component
    if browser == CHROME:
        require(task_of(lab, component) == task_of(lab, ACTIVITY), "The Custom Tab is not in Bkpr's own task")
    tap_native_element(lab, node_labelled(controls(lab, browser), "Next local page"), "follow the page's link")
    browser_page(lab, browser, "Second local page", "02-browser-next")
    lab.shell("go back in the browser", "input", "keyevent", "KEYCODE_BACK")
    browser_page(lab, browser, "Local web page")
    lab.shell("go back to Bkpr", "input", "keyevent", "KEYCODE_BACK")
    preserved_draft(lab)

    tap_chat(lab, "Open native app")
    wait_for(lambda: lab.top_resumed_activity() == RECEIVER_ACTIVITY and any(
        row.get("text") == f"Native link received\n{direct}" for row in controls(lab, RECEIVER)),
        "The eligible installed app did not show the exact incoming link", 35)
    lab.save("03-native-app", lab.screenshot()[0])
    lab.key("BACK", focus=RECEIVER_ACTIVITY)
    preserved_draft(lab)

    without_browser(lab, browser)
    preserved_draft(lab)
    require(lab.process() == original_pid, "A link replaced the running app process")
    proof.update(web_requests=web.requests, native_link=direct, exact_draft_preserved=True)
    lab.save("05-returned-chat", lab.screenshot()[0])


def exercise(args, root, owned, proof):
    api = "37.2" if args.image_dir else args.api
    if args.image_dir:
        args.sdk, proof["image_metadata_sha256"] = sdk_view(args.sdk, args.image_dir, root, api)
    ca = root / "h/ca.pem"
    owned.command([native("openssl"), "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
                   "-subj", "/CN=Bkpr private web fixture", "-addext", "subjectAltName=IP:127.0.0.1",
                   "-keyout", ca.with_suffix(".key"), "-out", ca])
    host = Host(args.pair, owned, ca.parent, ca, proof)
    lab = boot_device(args, root, owned, args.out, api=api, image_tag="google_apis" if args.image_dir else "default",
                      hardware_keyboard=False, gpu="lavapipe" if api == "29" else "swiftshader")
    lab.shell("use normal Rune transitions during the fixture", "settings", "put", "global", "animator_duration_scale", 1)
    proof["emulator"] = lab.receipt
    try:
        browser = CHROME if api == "37.2" else PLAIN_BROWSER
        # Skip Chrome's first-run pages without accepting its terms, and its tips, which take the
        # first Back. The image's old WebView must draw in process: its GPU process fails on fonts
        # (crbug.com/977231). Debug images only.
        file, flags = (("chrome-command-line", "_ --disable-fre --no-first-run --propagate-iph-for-testing")
                       if browser == CHROME else ("webview-command-line", "_ --disable-oop-rasterization"))
        require(lab.shell("read build type", "getprop", "ro.build.type") in ("eng", "userdebug"),
                "The browser's flags need a debug system image")
        lab.shell("write the browser's flags", "sh", "-c", shlex.quote(
            f"set -C; printf '%s\\n' {shlex.quote(flags)} > /data/local/tmp/{file} && chmod 644 /data/local/tmp/{file}"))
        if browser == CHROME:
            # Chrome reads its flags only as the app chosen for debugging.
            lab.shell("let Chrome read its flags", "am", "set-debug-app", "--persistent", CHROME)
        proof["browser_flags"] = flags
        proof["apk"] = install(lab, args.apk, PACKAGE)
        if api == "37.2":
            # Keep unrelated software-emulated Rune glass transitions out of the web link oracle.
            appearance = """umask 077; mkdir -p files &&
                printf '%s' '{"glass":false,"blur":4,"tint_percent":100}' > files/appearance.json"""
            lab.shell("choose solid app controls on the disposable device", "run-as", PACKAGE, "sh", "-c",
                      shlex.quote(appearance))
            proof["solid_controls_in_fixture"] = True
        proof["app_link_receiver"] = install(lab, args.link_app, RECEIVER)
        if api == "29":
            lab.shell("approve the fixture app's test domain", "pm", "set-app-link", "--user", 0, RECEIVER, "always")
            proof["domain_state"] = lab.shell("read legacy fixture domain approval", "pm", "get-app-link",
                                              "--user", 0, RECEIVER)
        else:
            # This private domain has no public assetlinks endpoint. Set the test package's
            # administrative approval on the disposable device and let Android do the actual launch.
            lab.shell("approve the fixture app's test domain", "pm", "set-app-links",
                      "--package", RECEIVER, "2", DOMAIN)
            proof["domain_state"] = lab.shell("read the fixture domain's approval", "pm", "get-app-links",
                                              "--user", 0, RECEIVER)
        proof["native_resolution"] = lab.shell(
            "inspect default candidates for the private App Link", "cmd", "package", "resolve-activity", "--brief",
            "--query-flags", 65536, "-a", "android.intent.action.VIEW", "-c", "android.intent.category.BROWSABLE",
            "-d", f"https://{DOMAIN}/native/direct")
        onboard_release(lab, host, proof, key_auth=True)
        with listening() as web:
            check_links(lab, host, web, browser, proof)
    except Exception:
        with contextlib.suppress(RuntimeError, subprocess.SubprocessError, ElementTree.ParseError):
            lab.save("last-android", lab.screenshot()[0])
            (args.out / "last-android.xml").write_bytes(ElementTree.tostring(native_xml(lab)))
        raise
    finally:
        (args.out / "android.log").write_bytes(lab.command(
            "collect owned Android diagnostics", *lab.adb, "logcat", "-d", "-v", "threadtime", timeout=25))
        for package in (PACKAGE, RECEIVER):
            lab.shell("stop owned fixture app", "am", "force-stop", package)
        host.stop()


if __name__ == "__main__":
    options = argparse.ArgumentParser(add_help=False)
    options.add_argument("--link-app", type=lambda path: Path(path).resolve(strict=True), required=True)
    options.add_argument("--image-dir", type=lambda path: Path(path).resolve(strict=True))
    options.add_argument("--api", choices=("29", "35"), default="35", help="Bundled image API without --image-dir.")
    run(exercise, __doc__, options, select=lambda args: check_result(args, CHECKS),
        authority="real loopback SSH and web endpoints in an isolated namespace; no provider")
