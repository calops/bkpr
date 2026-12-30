"""Tap real chat and web links in a disposable, loopback-only Android emulator."""

import argparse
import contextlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import shlex
import ssl
import subprocess
import sys
from threading import Thread
from urllib.parse import urlsplit
from xml.etree import ElementTree

sys.path.insert(0, str(Path(__file__).resolve().parent))

from run import require, wait_for
from android import ACTIVITY, PACKAGE
from android_chat import COMPOSER
from android_checks import check_result, run
from android_glass import chat, onboard_release, sdk_view, traced
from android_prompts import DENY_BUTTON, ROLE_HEADING
from push import (boot_device, close_keyboard, editor, foreground_control, install, native_xml,
                  middle, node_labelled, tap_native_element, tap_shown)
from push_host import Host
from runtime import native

RECEIVER = "dev.bkpr.fixture.weblink"
RECEIVER_ACTIVITY = f"{RECEIVER}/{RECEIVER}.LinkActivity"
DOMAIN = "bkpr-native.localhost"
LONG_DOMAIN = "long-address-for-the-webview.middle-name-in-the-committed-origin.fixture-local-page.localhost"
LINK_LIMIT = 4096
CLOSE = "Close link"
DRAFT = "Unsent web link fixture draft"
CHECKS = ("WebView origin, navigation, Back and focus", "Direct and in-page App Links handoff",
          "Linked image and repeat tap", "Script mismatch and handoff byte limit",
          "Redirect, popup, unsupported scheme and untrusted TLS", "App consent and exact retained draft")


def sized_link(origin, size):
    prefix = f"{origin}/native/size-{size}?pad="
    return prefix + "x" * (size - len(prefix))


def pages(port):
    native_origin = f"http://{DOMAIN}:{port}"
    web = f"{native_origin}/native/"
    return {
        "/page": '<h1>Local web page</h1><p><a href="/next">Next local page</a></p>',
        "/next": f"""<h1>Second local page</h1>
            <p><a href="{web}tapped">Open native from page</a></p>
            <p><a href="{web}image"><img src="/icon.svg" width="72" height="48" alt="Open linked image"></a></p>
            <p><a href="{web}image" onclick="event.preventDefault(); location.href='{web}script';">Follow script link</a></p>
            <p><a href="{sized_link(native_origin, LINK_LIMIT)}">Open link at limit</a></p>
            <p><a href="{sized_link(native_origin, LINK_LIMIT + 1)}">Open oversized link</a></p>
            <p><a href="{web}popup" target="_blank">Blocked popup</a></p>
            <p><a href="intent://{DOMAIN}/native/unsafe#Intent;scheme=http;package={RECEIVER};end">Blocked scheme</a></p>
            <p><a href="/redirect">Follow local redirect</a></p>
            <p><a href="http://{LONG_DOMAIN}:{port}/inspect">Inspect long origin</a></p>""",
        "/native/redirect": "<h1>Redirect stayed here</h1>",
        "/native/script": "<h1>Script stayed here</h1>",
        f"/native/size-{LINK_LIMIT + 1}": "<h1>Long link stayed here</h1>",
        "/inspect": "<h1>Origin inspection</h1>",
        "/tls-denied": "<h1>WebView must not trust the fixture certificate</h1>",
    }


class Pages(BaseHTTPRequestHandler):
    def do_GET(self):
        port = self.server.server_port
        self.server.requests.append((self.headers["Host"], self.path))
        path = urlsplit(self.path).path
        if path == "/redirect":
            self.send_response(302)
            self.send_header("Location", f"http://{DOMAIN}:{port}/native/redirect")
            self.end_headers()
        elif path == "/icon.svg":
            body = b'<svg xmlns="http://www.w3.org/2000/svg" width="72" height="48"><rect width="72" height="48" fill="blue"/></svg>'
            self.send_body("image/svg+xml", body)
        elif page := pages(port).get(path):
            body = ('<!doctype html><meta name="viewport" content="width=device-width">' + page).encode()
            self.send_body("text/html; charset=utf-8", body)
        else:
            self.send_error(404)

    def send_body(self, mime, body):
        self.send_response(200)
        self.send_header("Content-Type", mime)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *_):
        pass


@contextlib.contextmanager
def listening(tls=None):
    with ThreadingHTTPServer(("127.0.0.1", 0), Pages) as server:
        server.requests = []
        if tls:
            server.socket = tls.wrap_socket(server.socket, server_side=True)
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


def web_control(rows, label):
    # Older Android themes apply all-caps to native button labels, including accessibility text.
    return node_labelled(rows, label) or node_labelled(rows, label.upper())


def web_page(lab, origin, headline, screenshot=None, *, failed=False):
    def ready():
        rows = controls(lab, PACKAGE)
        return rows if node_labelled(rows, headline) and node_labelled(rows, origin) else None

    rows = wait_for(ready, f"Web page {headline!r} with trusted origin {origin!r} was not visible", 35)
    contains_webview = any(row.get("class") == "android.webkit.WebView" for row in rows)
    require(contains_webview != failed, "A loaded page must show the WebView; a failed page must hide it")
    require(web_control(rows, CLOSE) and not node_labelled(rows, COMPOSER),
            "The close control was absent or the covered chat leaked into accessibility")
    require(lab.top_resumed_activity() == ACTIVITY, "Opening the WebView paused Bkpr's Activity")
    if screenshot:
        foreground_control(lab, headline, save=screenshot, text_only=True)
    return rows


def tap_web(lab, label, *, hold_ms=0):
    node = wait_for(lambda: web_control(controls(lab, PACKAGE), label), f"Missing web control {label}")
    require(lab.top_resumed_activity() == ACTIVITY, "Refusing to tap outside Bkpr's web surface")
    if hold_ms:
        lab.tap({"label": label, "tap": middle(node)}, hold_ms=hold_ms)
    else:
        tap_native_element(lab, node, f"tap web control {label}")


def tap_chat(lab, label):
    lab.tap(foreground_control(lab, label))


def native_receipt(lab, url, screenshot):
    def ready():
        if lab.top_resumed_activity() != RECEIVER_ACTIVITY:
            return None
        return any(row.get("text") == f"Native link received\n{url}" for row in controls(lab, RECEIVER))

    wait_for(ready, "The eligible installed app did not show the exact incoming link", 35)
    lab.save(screenshot, lab.screenshot()[0])
    lab.key("BACK", focus=RECEIVER_ACTIVITY)


def preserved_draft(lab):
    wait_for(lambda: (entry := editor(lab, COMPOSER)) and entry["text"] == DRAFT,
             "The chat did not return with the exact unsent draft")
    require(not lab.settled_keyboard(), "Returning to chat reopened the keyboard")


def check_links(lab, host, plain, secure, proof):
    origin = f"http://127.0.0.1:{plain.server_port}"
    native_origin = f"http://{DOMAIN}:{plain.server_port}"
    tls_origin = f"https://127.0.0.1:{secure.server_port}"
    direct = f"https://{DOMAIN}/native/direct"
    launched = f"{native_origin}/native/tapped"
    host.post_report(f"[Open local web]({origin}/page)\n\n[Open native app]({direct})"
                     f"\n\n[Untrusted local TLS]({tls_origin}/tls-denied)")
    for server in (plain, secure):
        port = f"tcp:{server.server_port}"
        lab.command("forward an owned loopback web endpoint", *lab.adb, "reverse", port, port)

    chat(lab)
    tap_shown(lab, COMPOSER)
    lab.shell("type the unsent draft", "input", "text", DRAFT.replace(" ", "%s"))
    wait_for(lambda: (entry := editor(lab, COMPOSER)) and entry["text"] == DRAFT, "The draft did not appear")
    close_keyboard(lab)
    original_pid = lab.process()
    original_key = lab.device_key()
    profile = ("run-as", PACKAGE, "sha256sum", "files/host-profile.json")
    original_profile = lab.shell("hash the private enrolled profile", *profile)

    control = foreground_control(lab, "Open local web")

    def cold_open():
        lab.tap(control)
        web_page(lab, origin, "Local web page", "01-webview")

    if lab.receipt["sdk"] == "37":
        _, proof["cold_open_trace"] = traced(lab, "cold-web-link", "Bkpr ", cold_open)
    else:
        cold_open()
    tap_web(lab, "Next local page")
    web_page(lab, origin, "Second local page", "02-webview-next")
    for label in ("Blocked popup", "Blocked scheme"):
        tap_web(lab, label)
        web_page(lab, origin, "Second local page")
    tap_web(lab, "Follow local redirect")
    web_page(lab, native_origin, "Redirect stayed here", "03-redirect-stayed")
    lab.key("BACK")
    web_page(lab, origin, "Second local page")
    tap_web(lab, "Open native from page", hold_ms=100)
    native_receipt(lab, launched, "04-native-from-page")
    web_page(lab, origin, "Second local page")

    linked_image = f"{native_origin}/native/image"
    for attempt in (1, 2):
        tap_web(lab, "Open linked image", hold_ms=100)
        native_receipt(lab, linked_image, f"04-image-handoff-{attempt}")
        web_page(lab, origin, "Second local page")
    tap_web(lab, "Follow script link", hold_ms=100)
    web_page(lab, native_origin, "Script stayed here", "04-script-stayed")
    lab.key("BACK")
    web_page(lab, origin, "Second local page")

    at_limit = sized_link(native_origin, LINK_LIMIT)
    tap_web(lab, "Open link at limit", hold_ms=100)
    native_receipt(lab, at_limit, "04-limit-handoff")
    web_page(lab, origin, "Second local page")
    tap_web(lab, "Open oversized link", hold_ms=100)
    web_page(lab, native_origin, "Long link stayed here", "04-oversized-stayed")
    lab.key("BACK")
    web_page(lab, origin, "Second local page")

    long_origin = f"http://{LONG_DOMAIN}:{plain.server_port}"
    tap_web(lab, "Inspect long origin")
    rows = web_page(lab, long_origin, "Origin inspection")
    collapsed = web_control(rows, long_origin)["bounds"]
    tap_web(lab, long_origin)
    wait_for(lambda: (entry := web_control(controls(lab, PACKAGE), long_origin))
             and entry["bounds"] != collapsed, "The full committed origin did not expand")
    lab.save("04-full-origin", lab.screenshot()[0])
    lab.key("BACK")
    web_page(lab, origin, "Second local page")
    lab.key("BACK")
    web_page(lab, origin, "Local web page")
    lab.key("BACK")
    preserved_draft(lab)

    tap_chat(lab, "Open native app")
    native_receipt(lab, direct, "05-native-from-chat")
    preserved_draft(lab)

    tap_chat(lab, "Untrusted local TLS")
    web_page(lab, tls_origin, "Could not verify this site's certificate.", "06-untrusted-tls", failed=True)
    require(not secure.requests, "WebView sent a request using an untrusted TLS certificate")
    tap_web(lab, CLOSE)
    preserved_draft(lab)

    tap_chat(lab, "Open local web")
    web_page(lab, origin, "Local web page")
    request = host.role("coordinator")
    require(request["state"] == "pending", "Private Coordinator request wasn't pending")
    tap_shown(lab, DENY_BUTTON, hold_ms=120)
    preserved_draft(lab)

    def denied():
        status = host.role("coordinator-status")
        return (status["request"]["request_id"] == request["request_id"]
                and status["request"]["state"] == "denied" and status["grant"] is None)

    wait_for(denied, f"{ROLE_HEADING} did not take precedence over the web surface", 20)
    require(lab.process() == original_pid and lab.device_key() == original_key
            and lab.shell("rehash the private enrolled profile", *profile) == original_profile,
            "Web links changed the enrolled key, host profile or running app process")
    require((f"{DOMAIN}:{plain.server_port}", "/native/redirect") in plain.requests
            and (f"{DOMAIN}:{plain.server_port}", "/native/script") in plain.requests
            and not any(urlsplit(path).path in ("/native/tapped", "/native/image", "/native/popup", "/native/unsafe",
                                               f"/native/size-{LINK_LIMIT}") for _, path in plain.requests),
            "An eligible handoff or a blocked navigation was fetched instead")
    oversized = sized_link(native_origin, LINK_LIMIT + 1)
    require((f"{DOMAIN}:{plain.server_port}", oversized.removeprefix(native_origin)) in plain.requests,
            "The over-limit activation didn't navigate normally in WebView")
    proof.update(web_requests=plain.requests, untrusted_tls_requests=secure.requests,
                 native_links=[direct, launched, linked_image, linked_image, at_limit],
                 coordinator_denied=True, exact_draft_preserved=True, activity_and_enrollment_preserved=True)
    lab.save("07-returned-chat", lab.screenshot()[0])


def exercise(args, root, owned, proof):
    api = "37.2" if args.image_dir else args.api
    if args.image_dir:
        args.sdk, proof["image_metadata_sha256"] = sdk_view(args.sdk, args.image_dir, root, api)
    ca = root / "h/ca.pem"
    owned.command([native("openssl"), "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
                   "-subj", "/CN=Bkpr private web fixture", "-addext", "subjectAltName=IP:127.0.0.1",
                   "-keyout", ca.with_suffix(".key"), "-out", ca])
    tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    tls.load_cert_chain(ca, ca.with_suffix(".key"))
    host = Host(args.pair, owned, ca.parent, ca, proof)
    lab = boot_device(args, root, owned, args.out, api=api, image_tag="google_apis" if args.image_dir else "default",
                      hardware_keyboard=False, gpu="lavapipe" if api == "29" else "swiftshader")
    lab.shell("use normal Rune transitions during the fixture", "settings", "put", "global", "animator_duration_scale", 1)
    proof["emulator"] = lab.receipt
    try:
        if args.legacy_raster_workaround:
            require(api == "29" and lab.shell("read build type", "getprop", "ro.build.type") in ("eng", "userdebug"),
                    "The raster workaround requires the disposable API 29 debug image")
            # Chromium 74 can fail to serialize fonts into its GPU process; see crbug.com/977231.
            flags = "_ --disable-oop-rasterization"
            command = f"set -C; printf '%s\\n' {shlex.quote(flags)} > /data/local/tmp/webview-command-line"
            lab.shell("choose in-process WebView raster for the old fixture", "sh", "-c", shlex.quote(command))
            proof["legacy_webview_flags"] = flags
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
        with listening() as plain, listening(tls) as secure:
            check_links(lab, host, plain, secure, proof)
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
    options.add_argument("--legacy-raster-workaround", action="store_true",
                         help="Disable the broken out-of-process rasterizer in the private API 29 image.")
    run(exercise, __doc__, options, select=lambda args: check_result(args, CHECKS),
        authority="real loopback SSH and web endpoints in an isolated namespace; no provider")
