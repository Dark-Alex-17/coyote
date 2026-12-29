#!/usr/bin/env python3
"""Plays the second Coyote session of a mesh tape, through its own pty.

record.sh starts this in the background before vhs films a tape whose
scenario has a "peer" object, so the filmed session has someone on the mesh
to find and talk to. The steps come from that object:

    "peer": {
      "name": "ben",
      "session": "ben",
      "steps": [
        {"until": ".mesh people list", "expect": "(?P<user>[0-9a-f]{8}) +\\\\S +[0-9a-f]{8} ",
         "timeout_s": 60},
        {"send": ".mesh people name {user} \\"ada\\""},
        {"expect": "is now ada"}
      ]
    }

Before the steps it enters the session and joins the mesh with
`.session <session>` and `.mesh on --yes`, so the steps start on the mesh.
The peer usually joins before the filmed session does, so the filmed session
hears it only at its next announce; a tape that needs the filmed session to
see the peer has the peer leave and rejoin (`.mesh off --yes`, then
`.mesh on --yes`) once `.mesh people list` shows the filmed session.
`send` waits for the REPL's next prompt, then types a line and Enter; a
command that would ask y/N needs its --yes. `expect` waits for a regex in
what Coyote printed since the last match, escape sequences taken out, and
keeps the regex's named groups, which later lines take in place of {name}:
the peer cannot know the filmed session's hashes before it hears them.
`until` types its line again every 2 seconds until what follows one of the
sends matches. `timeout_s` defaults to 30.

After the last step the session stays up, so the filmed session keeps seeing
a live peer, until SIGTERM, which types .exit and waits for Coyote to leave
the mesh and quit. Only then does the log get its closing done line; a step
that timed out, a SIGTERM before the steps finished or a Coyote that quit on
its own exits 1 without it. A step that is not one of these shapes, or whose
regex does not compile, exits 1 before Coyote starts. record.sh writes the
mesh block of both sessions' configs, so the scenario may not set mesh: in
its own config.

The log holds every step and every byte Coyote printed, so record.sh can scan
it for leaks like screen.log. Coyote runs under an env built here, with HOME,
COYOTE_CONFIG_DIR and COYOTE_CACHE_DIR under <peer dir>, so nothing of yours
reaches it and its mesh identity is not the filmed session's. --config-dir and
--cache-dir put those two on the filmed session's dirs instead, which makes
the peer another session of the filmed user.

Usage: mesh_peer.py --binary <coyote> --dir <peer dir> --scenario <file> --log <file>
                    [--config-dir <dir>] [--cache-dir <dir>]
"""

import argparse
import fcntl
import json
import os
import re
import select
import signal
import struct
import sys
import termios
import time

DEFAULT_TIMEOUT_S = 30
RESEND_S = 2
EXIT_TIMEOUT_S = 15
ROWS, COLUMNS = 50, 160
CURSOR_QUERY = b"\x1b[6n"
COLUMN_MOVE = re.compile(rb"\x1b\[(\d+)G")
# The same stripping as screen_text in leak_scan.sh, so a step's regex reads
# the text the leak scan reads.
COLOUR = re.compile(r"\x1b\[[0-9;?]*m")
CSI = re.compile(r"\x1b\[[0-9;?]*[ -/]*[@-~]")
OSC = re.compile(r"\x1b\][^\x07\x1b]*(\x07|\x1b\\)?")
OTHER_ESCAPE = re.compile(r"\x1b[()][0-9A-Za-z]|\x1b.")

stopping = False


class StepFailed(Exception):
    pass


class BadScenario(Exception):
    pass


STEP_KEYS = {
    "send": {"send"},
    "expect": {"expect", "timeout_s"},
    "until": {"until", "expect", "timeout_s"},
}


def checked_step(step):
    """Returns the step with its regex compiled, or raises BadScenario."""
    if not isinstance(step, dict):
        raise BadScenario("is not an object")
    kind = next((kind for kind in ("until", "send", "expect") if kind in step), None)
    if kind is None:
        raise BadScenario("has none of send, expect or until")
    extra = sorted(set(step) - STEP_KEYS[kind])
    if extra:
        raise BadScenario(f"{kind} steps do not take {', '.join(extra)}")
    if kind == "until" and "expect" not in step:
        raise BadScenario("an until step needs an expect")
    for key in ("send", "until", "expect"):
        if key in step and not isinstance(step[key], str):
            raise BadScenario(f"{key} must be a string")
    timeout_s = step.get("timeout_s", DEFAULT_TIMEOUT_S)
    if isinstance(timeout_s, bool) or not isinstance(timeout_s, (int, float)) or timeout_s <= 0:
        raise BadScenario("timeout_s must be a positive number")
    checked = dict(step, timeout_s=timeout_s)
    if "expect" in step:
        try:
            checked["expect"] = re.compile(step["expect"])
        except re.error as err:
            raise BadScenario(f"expect is not a valid regex: {err}") from None
    return checked


def load_steps(path):
    """Reads the peer's session and steps, the joining steps first, all checked."""
    try:
        with open(path, encoding="utf-8") as f:
            peer = json.load(f)["peer"]
    except (OSError, ValueError, KeyError, TypeError) as err:
        raise BadScenario(f"{path} has no readable peer object: {err!r}") from None
    session = peer.get("session", "ben") if isinstance(peer, dict) else None
    steps = peer.get("steps", []) if isinstance(peer, dict) else None
    if not isinstance(session, str) or not isinstance(steps, list):
        raise BadScenario(f"{path}: the peer object needs a string session and a list of steps")
    joining = [
        {"send": f".session {session}"},
        {"send": ".mesh on --yes"},
        {"expect": rf"Joined the mesh as you / {re.escape(session)} \("},
    ]
    checked = [checked_step(step) for step in joining]
    for number, step in enumerate(steps, 1):
        try:
            checked.append(checked_step(step))
        except BadScenario as err:
            raise BadScenario(f"{path}: peer step {number} {json.dumps(step)}: {err}") from None
    return checked


def write_all(fd, data):
    while data:
        data = data[os.write(fd, data) :]


def plain_text(raw):
    text = raw.decode("utf-8", "replace")
    text = COLOUR.sub("", text)
    text = CSI.sub("\n", text)
    text = OSC.sub("", text)
    return OTHER_ESCAPE.sub("", text)


class Peer:
    def __init__(self, pid, master, log):
        self.pid = pid
        self.master = master
        self.log = log
        self.raw = bytearray()
        # Offsets into raw just past the last cursor query answered, now and
        # when the last line was typed.
        self.answered_to = 0
        self.answered_at_send = 0
        self.last_output = time.monotonic()
        self.seen = 0
        self.captured = {}
        self.exited = False
        self.quitting = False

    def note(self, text):
        self.log.write(f"\nmesh_peer: {text}\n".encode())

    def interrupted(self):
        return stopping and not self.quitting

    def pump(self, seconds):
        """Copies what Coyote prints into the log for up to `seconds`."""
        deadline = time.monotonic() + seconds
        while not self.exited:
            left = deadline - time.monotonic()
            if left <= 0 or self.interrupted():
                return
            ready, _, _ = select.select([self.master], [], [], min(left, 0.2))
            if not ready:
                continue
            try:
                data = os.read(self.master, 65536)
            except OSError:
                data = b""
            if not data:
                self.exited = True
                return
            self.raw += data
            self.last_output = time.monotonic()
            self.log.write(data)
            self.answer_cursor_queries()

    def answer_cursor_queries(self):
        """Answers each cursor position query the way the REPL's pty tests do.

        Unanswered, every query would stall the REPL for its timeout.
        """
        while True:
            at = self.raw.find(CURSOR_QUERY, self.answered_to)
            if at < 0:
                return
            moves = COLUMN_MOVE.findall(bytes(self.raw[:at]))
            column = moves[-1].decode() if moves else "1"
            write_all(self.master, f"\x1b[2;{column}R".encode())
            self.answered_to = at + len(CURSOR_QUERY)

    def wait_for_prompt(self):
        """Waits until the REPL painted a prompt since the last send and went quiet.

        reedline asks for the cursor position only when it starts a prompt. A
        line typed before that lands in the terminal's cooked mode, where its
        Enter turns into a newline that reedline reads as a continuation.
        """
        deadline = time.monotonic() + DEFAULT_TIMEOUT_S
        while (
            self.answered_to <= self.answered_at_send
            or time.monotonic() - self.last_output < 0.3
        ):
            if self.exited:
                raise StepFailed("Coyote quit before showing its prompt")
            if self.interrupted():
                raise StepFailed("stopped while waiting for the prompt")
            if time.monotonic() >= deadline:
                raise StepFailed(f"no prompt within {DEFAULT_TIMEOUT_S}s")
            self.pump(0.1)

    def fill(self, line):
        """Puts the values that earlier expect steps captured in place of {name}."""

        def value(found):
            if found.group(1) not in self.captured:
                raise StepFailed(f"{line!r} names {found.group(0)}, which no expect captured")
            return self.captured[found.group(1)]

        return re.sub(r"\{(\w+)\}", value, line)

    def send(self, line):
        line = self.fill(line)
        self.wait_for_prompt()
        self.note(f"send {json.dumps(line)}")
        self.answered_at_send = self.answered_to
        write_all(self.master, line.encode() + b"\r")

    def expect(self, regex, timeout_s):
        """Waits for `regex` in the text printed since the last match."""
        pattern = regex.pattern
        self.note(f"expect {json.dumps(pattern)}")
        deadline = time.monotonic() + timeout_s
        while True:
            found = regex.search(plain_text(self.raw), self.seen)
            if found:
                self.seen = found.end()
                self.captured.update(
                    (name, text) for name, text in found.groupdict().items() if text is not None
                )
                return True
            if self.exited:
                raise StepFailed(f"Coyote quit while waiting for {pattern!r}")
            if self.interrupted():
                raise StepFailed(f"stopped while waiting for {pattern!r}")
            if time.monotonic() >= deadline:
                return False
            self.pump(min(0.2, deadline - time.monotonic()))

    def run(self, step):
        timeout_s = step["timeout_s"]
        if "until" in step:
            deadline = time.monotonic() + timeout_s
            while True:
                self.send(step["until"])
                self.seen = len(plain_text(self.raw))
                left = deadline - time.monotonic()
                if self.expect(step["expect"], min(RESEND_S, left)):
                    return
                if time.monotonic() >= deadline:
                    raise StepFailed(
                        f"{step['until']!r} never printed {step['expect'].pattern!r} in {timeout_s}s"
                    )
        elif "send" in step:
            self.send(step["send"])
        else:
            if not self.expect(step["expect"], timeout_s):
                raise StepFailed(f"no {step['expect'].pattern!r} in {timeout_s}s")

    def quit(self):
        """Types .exit, which leaves the mesh, and waits for Coyote to end."""
        self.quitting = True
        self.send(".exit")
        deadline = time.monotonic() + EXIT_TIMEOUT_S
        while not self.exited and time.monotonic() < deadline:
            self.pump(deadline - time.monotonic())
        if not self.exited:
            raise StepFailed(f"Coyote did not quit within {EXIT_TIMEOUT_S}s of .exit")
        _, status = os.waitpid(self.pid, 0)
        self.pid = None
        code = os.waitstatus_to_exitcode(status)
        if code != 0:
            raise StepFailed(f"Coyote exited with status {code}")

    def kill(self):
        if self.pid is None:
            return
        os.kill(self.pid, signal.SIGKILL)
        os.waitpid(self.pid, 0)
        self.pid = None


def child_env(peer_dir, config_dir=None, cache_dir=None):
    return {
        "PATH": "/usr/bin:/bin:/usr/sbin:/sbin",
        "HOME": os.path.join(peer_dir, "home"),
        "TERM": "xterm-256color",
        "LANG": "en_US.UTF-8",
        "LC_ALL": "en_US.UTF-8",
        "TZ": "UTC",
        "SHELL": "/bin/bash",
        "COYOTE_CONFIG_DIR": config_dir or os.path.join(peer_dir, "config"),
        "COYOTE_CACHE_DIR": cache_dir or os.path.join(peer_dir, "cache"),
    }


def on_sigterm(*_):
    global stopping
    stopping = True


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--binary", required=True)
    parser.add_argument("--dir", required=True)
    parser.add_argument("--scenario", required=True)
    parser.add_argument("--log", required=True)
    parser.add_argument("--config-dir")
    parser.add_argument("--cache-dir")
    args = parser.parse_args()

    # Unbuffered, so the log is complete even when the recorder kills us.
    log = open(args.log, "ab", buffering=0)

    def fail(reason):
        log.write(f"\nmesh_peer: failed: {reason}\n".encode())
        print(f"mesh_peer: {reason} (see {args.log})", file=sys.stderr)
        return 1

    try:
        steps = load_steps(args.scenario)
    except BadScenario as err:
        return fail(err)

    env = child_env(args.dir, args.config_dir, args.cache_dir)
    # Coyote warns, naming the path, when it joins the mesh from HOME.
    work = os.path.join(args.dir, "work")
    os.makedirs(env["HOME"], exist_ok=True)
    os.makedirs(work, exist_ok=True)
    signal.signal(signal.SIGTERM, on_sigterm)
    pid, master = os.forkpty()
    if pid == 0:
        try:
            fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack("HHHH", ROWS, COLUMNS, 0, 0))
            os.chdir(work)
            os.execve(args.binary, [args.binary, "--repl"], env)
        except Exception:
            os._exit(127)
    peer_session = Peer(pid, master, log)
    try:
        for number, step in enumerate(steps, 1):
            if stopping:
                raise StepFailed(f"stopped before step {number} of {len(steps)}")
            peer_session.note(f"step {number} of {len(steps)}")
            peer_session.run(step)
        peer_session.note("steps done, staying on the mesh until SIGTERM")
        while not stopping:
            peer_session.pump(1)
            if peer_session.exited:
                raise StepFailed("Coyote quit before the recorder stopped it")
        peer_session.quit()
    # Whatever went wrong, the peer Coyote must not outlive us on the mesh.
    except Exception as err:
        peer_session.kill()
        return fail(err if isinstance(err, StepFailed) else f"{type(err).__name__}: {err}")
    finally:
        os.close(master)
    log.write(b"\ndone\n")
    log.close()
    return 0


if __name__ == "__main__":
    sys.exit(main())
