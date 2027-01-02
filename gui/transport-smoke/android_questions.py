"""Verify an agent's question forms on a fresh isolated Android device.

Run like `android_chat.py`, with a `--pair` that supports questions. The synthetic agent asks through Bkpr's own
agent command, and the official CLI is signed in beside the app as another client of the same user.
"""

import contextlib
from pathlib import Path
import sys
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))

from run import require, wait_for
from android import PACKAGE
from android_chat import COMPOSER, PAGE, frozen, sever
from android_checks import check_result, run
from android_keyboard import keyboard_top
from android_motion import OPEN_CHAT, OPEN_SESSION, Stages, bounds, shown, tap, visible
from android_prompts import onboard, set_screen
from interactive_lab import second_user_client
from push import app_nodes, background, boot_device, close_keyboard, editor, install, middle, tap_shown
from push_host import Host
from runtime import digest, native

# Width, height, density and text size: 411 and 320 points wide.
SCREEN, NARROW = (1080, 2160, 420, 1.0), (1080, 2160, 540, 2.0)
ANSWER_LINE = "You answered Claude"
DRAFT = "unsent spruce draft"
PLACE, SHIP, NAME, MOOT = "Where should the button go?", "Ship it now?", "What is it called?", "Still needed?"
LATE, AGAIN = "Anything else?", "Once more?"
FLOATING = ("waiting. Show the oldest", "Jump to latest message")
STAGES = ("oldest form outside the loaded history", "answer line", "another client", "lost receipt",
          "withdrawal", "narrow screen", "background", "ended agent")


class Chat:
    """The open chat on the device, with the agent and the other client that change it."""

    def __init__(self, lab, host, proof):
        self.lab, self.host, self.proof = lab, host, proof
        self.commands = second_user_client(host)
        self.forms = {}

    def ask(self, ask, kind, **fields):
        question = {"id": "q", "ask": ask, "kind": kind, **fields}
        posted = self.host.agent_request("channel_post", channel_id="#desk", intent="question", text=f"About: {ask}",
                                         questions=[question])
        self.desk = posted["channel_id"]
        self.forms[ask] = posted["message"]["id"]

    def request(self, label, method, **fields):
        reply, = self.commands(label.replace(" ", "-"), [{"method": method, "channel_id": self.desk, **fields}])
        return reply

    def resolve(self, ask, action):
        return self.request(f"resolve {self.forms[ask]}", "resolve_question", message_id=self.forms[ask],
                            idempotency_key=f"other-{self.forms[ask]}", action=action)["receipt"]

    def state(self, ask):
        """What the daemon holds of one form."""
        message = self.request("read", "read", message_id=self.forms[ask], supports_events=True,
                               supports_questions=True)["message"]
        return message["question_form"]["state"]

    def settled(self, ask, status):
        state = wait_for(lambda: (state := self.state(ask))["status"] == status and state, f"{ask!r} is not {status}")
        self.proof.setdefault("states", {})[f"{ask} {status}"] = state
        return state

    def save(self, name):
        self.lab.save(name, self.lab.screenshot()[0])

    def draft_kept(self):
        field = wait_for(lambda: editor(self.lab, COMPOSER), "no message field")
        require(field["text"] == DRAFT, f"The message draft became {field['text']!r}")

    def write(self, ask, text):
        """Type into the answer field of `ask`, which must stay above the on-screen keyboard."""
        label = f"Your answer to: {ask}"
        tap_shown(self.lab, label)
        wait_for(lambda: (seen := editor(self.lab, label)) and seen["focused"] and self.lab.keyboard_visible(),
                 "the answer field did not open the keyboard")
        self.lab.shell("type the answer", "input", "text", text.replace(" ", "%s"))
        field = wait_for(lambda: (seen := editor(self.lab, label)) and seen["text"] == text and seen,
                         "the answer field does not show what was typed")
        top = wait_for(lambda: keyboard_top(self.lab), "no keyboard above the navigation bar")
        require(field["bounds"][3] <= top, f"The answer field {field['bounds']} is under the keyboard at {top}")

    def find(self, ask):
        """Show the only form that waits. The button for it makes way while the end of a form is where it floats."""
        def found():
            nodes = app_nodes(self.lab)
            if button := visible(nodes, "1 question waiting"):
                return button
            return visible(nodes, ask) and visible(nodes, "Dismiss") and {}

        button = wait_for(lambda: (seen := found()) is not None and [seen], f"no way to {ask!r}", 90)[0]
        if button:
            self.lab.tap({"label": "waiting questions", "tap": middle(button)})
        shown(self.lab, ask)

    def unobstructed(self, *labels):
        """Require that nothing above the message field covers a form's buttons, which are all on the screen."""
        def clear():
            nodes = app_nodes(self.lab)
            buttons = [visible(nodes, label) for label in labels]
            floats = [node for node in nodes if any(name in node.get("content-desc", "") for name in FLOATING)]
            rects = [bounds(node) for node in floats] + [editor(self.lab, COMPOSER)["bounds"]]
            seen = {label: button and bounds(button) for label, button in zip(labels, buttons)}
            return all(buttons) and not any(a[0] < b[2] and b[0] < a[2] and a[1] < b[3] and b[1] < a[3]
                                            for a in seen.values() for b in rects) and seen
        return wait_for(clear, f"something covers {labels}")

    def reopen_with_double_tap(self, ask):
        """Two quick taps on Answer anyway only open the form. Returns where they landed."""
        x, y = middle(shown(self.lab, "Answer anyway"))
        self.lab.shell("double tap Answer anyway", "input", "tap", x, y, ";", "input", "tap", x, y)
        shown(self.lab, "Cancel", gone="Answer anyway")
        time.sleep(1)
        require(self.state(ask)["status"] == "dismissed", "The second tap answered the form")
        return [x, y]

    def type_draft(self):
        """Have the message draft in the composer, which a new start of the app empties."""
        tap_shown(self.lab, COMPOSER)
        if (editor(self.lab, COMPOSER) or {}).get("text") != DRAFT:
            self.lab.shell("type a message draft", "input", "text", DRAFT.replace(" ", "%s"))
        close_keyboard(self.lab)

    def choose(self, label):
        """Scroll up to a choice and tick it."""
        def chosen():
            node, header = visible(app_nodes(self.lab), label), visible(app_nodes(self.lab), "Current channel")
            if node and header and bounds(node)[1] >= bounds(header)[3]:
                if node["checked"] == "true":
                    return True
                self.lab.tap({"label": label, "tap": middle(node)})
            else:
                middle_x, height = (size // 2 for size in self.lab.screenshot()[1].size)
                self.lab.swipe("drag the form down", (middle_x, height - 200), (middle_x, height + 200))
            time.sleep(1)
            return None

        wait_for(chosen, f"{label!r} is not chosen", 60)

    def reach_send(self):
        """Bring the enabled Send answer where it can be tapped."""
        def clear():
            """Send once it is not under the message field, which a long form takes a drag for."""
            button, composer = visible(app_nodes(self.lab), "Send answer"), editor(self.lab, COMPOSER)
            if not composer:
                return None
            if button and button["enabled"] == "true" and bounds(button)[3] <= composer["bounds"][1]:
                return button
            middle_x = self.lab.screenshot()[1].width // 2
            bottom = composer["bounds"][1] - 40
            self.lab.swipe("drag the form up", (middle_x, bottom), (middle_x, bottom - 300))
            return None

        return {"label": "Send answer", "tap": middle(wait_for(clear, "Send is not in reach", 60))}

    def send(self):
        self.lab.tap(self.reach_send())
        wait_for(lambda: not self.lab.settled_keyboard(), "the keyboard stayed after sending")


def check_oldest(chat):
    """Jump to a form on an older page and answer it in words, with a message draft in the composer."""
    lab = chat.lab
    chat.type_draft()
    require(not visible(app_nodes(lab), "Above the composer"), "The oldest form was already loaded")
    chat.save("waiting")
    shown(lab, "2 questions waiting")
    lab.tap({"label": "waiting questions", "tap": middle(shown(lab, "2 questions waiting"))})
    shown(lab, "Above the composer", timeout=60)
    chat.save("oldest")
    require(visible(app_nodes(lab), "Send answer")["enabled"] == "false", "An unanswered form could be sent")
    tap_shown(lab, "Other…")
    chat.write(PLACE, "Beside the avatar")
    chat.save("typed")
    chat.send()
    state = chat.settled(PLACE, "answered")
    require("Beside the avatar" in str(state), f"Another answer was saved: {state}")
    shown(lab, "You answered")
    shown(lab, "1 question waiting")
    chat.draft_kept()
    chat.save("answered")


def check_answer_line(chat):
    """Start again at the newest posts and open the answered form from the line about it."""
    lab = chat.lab
    lab.restart()
    tap_shown(lab, OPEN_SESSION, timeout=90)
    tap_shown(lab, OPEN_CHAT)
    line = shown(lab, ANSWER_LINE, timeout=60)
    chat.type_draft()
    chat.save("answer-line")
    line = shown(lab, ANSWER_LINE)
    lab.tap({"label": "answer line", "tap": middle(line)})
    shown(lab, PLACE, timeout=60)
    shown(lab, "Beside the avatar")
    chat.draft_kept()
    chat.save("answer-line-opened")


def check_other_client(chat):
    """A dismissal elsewhere shows here, and Answer anyway replaces it with one tap on Yes."""
    lab = chat.lab
    lab.tap({"label": "waiting questions", "tap": middle(shown(lab, "1 question waiting"))})
    shown(lab, SHIP)
    shown(lab, "Yes")
    chat.proof["dismissed_elsewhere"] = chat.resolve(SHIP, {"kind": "dismiss"})
    shown(lab, "Dismissed")
    shown(lab, "Answer anyway", gone="1 question waiting")
    chat.save("dismissed-elsewhere")
    chat.proof["double_tap"] = {"at": chat.reopen_with_double_tap(SHIP), **chat.unobstructed("Yes", "No", "Cancel")}
    chat.save("opened-anyway")
    tap(lab, "Yes")
    require("Yes" in str(chat.settled(SHIP, "answered")), "Yes was not saved")
    shown(lab, "You answered", gone="Answer anyway")
    chat.save("answered-anyway")
    late = chat.request("late", "resolve_question", message_id=chat.forms[SHIP], idempotency_key="late",
                        action={"kind": "dismiss"})["receipt"]
    require(late["accepted"] is False and late["state"]["status"] == "answered", f"A late dismissal won: {late}")


def check_lost_receipt(chat, sshd):
    """An answer that never left is kept to send again. One whose receipt is lost is not sent again."""
    lab, host = chat.lab, chat.host
    chat.ask(NAME, "text")
    chat.find(NAME)
    chat.write(NAME, "Willow")
    button = chat.reach_send()
    # A frozen daemon can't accept the connection an answer needs, so nothing is dispatched.
    with frozen(host):
        lab.tap(button)
        time.sleep(1.5)
        sever(sshd)
        time.sleep(0.5)
    # The confirmation watch reports its own loss over the page.
    tap_shown(lab, "Close")
    chat.save("link-lost")
    tap_shown(lab, "Retry")
    wait_for(lambda: (button := visible(app_nodes(lab), "Send answer")) and button["enabled"] == "true",
             "the unsent answer can't be sent again", 60)
    chat.save("not-sent")
    require(chat.state(NAME)["status"] == "open", "An answer that was not sent was saved")
    require(editor(lab, f"Your answer to: {NAME}")["text"] == "Willow", "The unsent answer was lost")
    host.withhold_receipt("Willow")
    chat.send()
    chat.settled(NAME, "answered")
    # The app's own watch of the channel can confirm it before the lost receipt is missed.
    shown(lab, "Willow", gone="Send answer", timeout=90)
    (host.root / "withhold").unlink()
    chat.save("confirmed")
    chat.proof["dispatches"] = host.dispatches()
    require(chat.proof["dispatches"] == 1, f"The answer was dispatched {chat.proof['dispatches']} times")


def check_withdrawal(chat):
    lab = chat.lab
    chat.ask(MOOT, "yes_no")
    chat.find(MOOT)
    chat.host.agent_request("channel_withdraw", channel_id=chat.desk, message_id=chat.forms[MOOT],
                            reason="Found it in the notes")
    shown(lab, "Withdrawn", gone="1 question waiting")
    shown(lab, "Found it in the notes")
    chat.save("withdrawn")


def check_background(chat):
    """A chosen answer waits while the app is away."""
    lab = chat.lab
    chat.ask(LATE, "one", options=[{"label": "More tests"}, {"label": "Nothing"}])
    chat.find(LATE)
    tap_shown(lab, "More tests")
    wait_for(lambda: (node := visible(app_nodes(lab), "More tests")) and node["checked"] == "true", "not chosen")
    background(lab)
    lab.launch()
    shown(lab, "More tests", timeout=60)
    require(visible(app_nodes(lab), "More tests")["checked"] == "true", "The chosen answer was lost")
    chat.draft_kept()


def resize(chat, screen):
    """Open the chat again on another screen."""
    lab = chat.lab
    set_screen(lab, screen)
    lab.launch()
    tap_shown(lab, OPEN_SESSION, timeout=90)
    tap_shown(lab, OPEN_CHAT)


def check_narrow(chat):
    """A double tap on Answer anyway answers nothing, and a later Yes does."""
    lab = chat.lab
    chat.ask(AGAIN, "yes_no", other=True)
    chat.resolve(AGAIN, {"kind": "dismiss"})
    resize(chat, NARROW)
    shown(lab, "Answer anyway", timeout=60)
    chat.save("narrow-dismissed")
    spot = chat.reopen_with_double_tap(AGAIN)
    chat.save("narrow-opened")
    chat.proof["narrow_double_tap"] = {"at": spot, **chat.unobstructed("Yes", "No", "Cancel")}
    tap(lab, "Yes")
    require("Yes" in str(chat.settled(AGAIN, "answered")), "Yes was not saved")
    resize(chat, SCREEN)
    chat.type_draft()


def keep_workspace(host):
    """Open a second window, without which the workspace and its chat would end with the agent."""
    workspace, = host.request(host.session_endpoint, "inspect")["registry"]["workspaces"]
    spec = {"argv": [str(native("bash")), "--noprofile", "--norc"], "cwd": str(host.root), "title": "bash",
            "home": str(host.root / "kept-home"), "isolated_environment": True,
            "size": {"cols": 80, "rows": 24, "cell_width": 8, "cell_height": 16}}
    host.request(host.session_endpoint, "window_create", workspace_id=workspace["id"],
                 expected_revision=workspace["revision"], name="Kept", spec=spec)


def check_ended_agent(chat):
    """The form says that its agent left and still takes an answer."""
    lab, host = chat.lab, chat.host
    keep_workspace(host)
    host.end_agent()
    wait_for(lambda: any("has left. Your answer will be saved here" in (node.get("content-desc") or node.get("text", ""))
                         for node in app_nodes(lab)), "the form does not say that its agent left", 60)
    chat.proof["agent_left"] = chat.unobstructed("Dismiss", "Send answer")
    chat.save("agent-left")
    resize(chat, NARROW)
    chat.choose("More tests")
    chat.reach_send()
    chat.proof["agent_left_narrow"] = chat.unobstructed("Dismiss", "Send answer")
    chat.save("agent-left-narrow")
    tap_shown(lab, "Send answer")
    chat.settled(LATE, "answered")
    shown(lab, "You answered", gone="1 question waiting")
    require(not visible(app_nodes(lab), "Saved. The agent"), "An ended agent was reported as not notified")
    chat.save("answered-after-leaving")


def exercise(args, root, owned, proof):
    host_root = root / "h"
    ca = host_root / "ca.pem"
    owned.command([native("openssl"), "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
                   "-subj", "/CN=Bkpr private questions fixture", "-keyout", host_root / "ca.key", "-out", ca])
    host = Host(args.pair, owned, host_root, ca, proof)
    lab = boot_device(args, root, owned, args.out, hardware_keyboard=False)
    proof["emulator"] = lab.receipt
    try:
        install(lab, args.apk, PACKAGE)
        proof["apk_sha256"] = digest(args.apk)
        sshd = onboard(lab, host)
        chat = Chat(lab, host, proof)
        chat.ask(PLACE, "one", options=[{"label": "Above the composer"}, {"label": "Under the header"}])
        chat.commands("filler", [{"method": "post", "channel_id": chat.desk, "post": {
            "idempotency_key": f"note-{index}", "text": f"Note {index}"}} for index in range(PAGE + 8)])
        chat.ask(SHIP, "yes_no")
        tap_shown(lab, OPEN_SESSION)
        tap_shown(lab, OPEN_CHAT)
        shown(lab, SHIP, timeout=60)
        stage = Stages(lab, proof)
        for name, check in zip(STAGES, (
                lambda: check_oldest(chat), lambda: check_answer_line(chat), lambda: check_other_client(chat),
                lambda: check_lost_receipt(chat, sshd), lambda: check_withdrawal(chat),
                lambda: check_narrow(chat), lambda: check_background(chat),
                lambda: check_ended_agent(chat)), strict=True):
            stage(name.replace(" ", "-"), check)
        stage.done()
        lab.shell("stop owned foreground app", "am", "force-stop", PACKAGE)
    finally:
        with contextlib.suppress(RuntimeError, OSError):
            proof["last_frame"] = lab.save("last-android", lab.screenshot()[0])
        with contextlib.suppress(RuntimeError, OSError):
            (args.out / "android.log").write_bytes(lab.command(
                "collect owned Android diagnostics", *lab.adb, "logcat", "-d", "-v", "threadtime", timeout=20))


if __name__ == "__main__":
    run(exercise, __doc__, select=lambda args: check_result(args, STAGES))
