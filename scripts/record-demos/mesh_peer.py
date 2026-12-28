#!/usr/bin/env python3
"""Runs the hidden peer of a mesh tape on a pty of its own.

The peer is a second Coyote on the demo config dir. It starts once the
filmed session's screen log shows the --start-after text, so the filmed
session hears the peer's announce when it joins: a session that joined
earlier is never heard, and a session that was never heard cannot be
replied to. Once the peer shows the --joined text, `joined` goes into the
status file.

In repl mode (the default) the peer is a REPL session. When the screen log
also shows the trigger text and the peer REPL has drawn its prompt, the
peer types the send line, waits for the sent text, and adds `sent` to the
status file. In worker mode the peer is `coyote --worker`, which only
answers the tasks it gets, so nothing is typed. Either way the peer keeps
running until SIGTERM. Then a REPL is quit with Ctrl+D and a worker gets
SIGTERM, and a peer that lingers is killed.

Everything the peer draws goes to --log. Cursor position queries are
answered here, since no terminal is attached to the pty.

Usage: mesh_peer.py [--mode repl] --log <file> --status <file> --watch <file>
                    --start-after <text> --joined <text> --prompt <text>
                    --trigger <text> --send <line> --sent <text>
                    -- <program> [args...]
       mesh_peer.py --mode worker --log <file> --status <file> --watch <file>
                    --start-after <text> --joined <text>
                    -- <program> [args...]
"""

import argparse
import fcntl
import os
import re
import select
import signal
import struct
import sys
import termios
import time

START_TIMEOUT_S = 120
JOIN_TIMEOUT_S = 30
TRIGGER_TIMEOUT_S = 60
SENT_TIMEOUT_S = 30
EXIT_GRACE_S = 5
# A worker stops its scheduler and its runs daemon before its node.
WORKER_EXIT_GRACE_S = 25
COLUMNS, ROWS = 100, 30
CURSOR_QUERY = b"\x1b[6n"
ESCAPE = re.compile(rb"\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(\x07|\x1b\\)?|\x1b.")
COLUMN_MOVE = re.compile(rb"\x1b\[(\d+)G")
REPL_ONLY = ("--prompt", "--trigger", "--send", "--sent")


class Failure(Exception):
    pass


class Stopping:
    requested = False


def text_of(data):
    return ESCAPE.sub(b"", data).decode("utf-8", "replace")


def file_shows(path, text):
    try:
        with open(path, "rb") as f:
            return text in text_of(f.read())
    except FileNotFoundError:
        return False


def write_all(fd, data):
    while data:
        data = data[os.write(fd, data) :]


def wait_for(what, timeout, found, step):
    """Runs `step` until `found()` holds; `step` returns False when the peer is gone."""
    deadline = time.monotonic() + timeout
    while not found():
        if Stopping.requested:
            raise Failure(f"stopped while waiting for {what}")
        if time.monotonic() > deadline:
            raise Failure(f"timed out after {timeout} s waiting for {what}")
        if not step():
            raise Failure(f"the peer exited while waiting for {what}")


class Peer:
    def __init__(self, argv, log_path):
        self.pid, self.master = os.forkpty()
        if self.pid == 0:
            try:
                fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack("HHHH", ROWS, COLUMNS, 0, 0))
                os.execvp(argv[0], argv)
            except Exception:
                os._exit(127)
        self.log = open(log_path, "ab", buffering=0)
        self.output = b""
        self.status = None

    def pump(self, seconds=0.2):
        """Reads what the peer draws for up to `seconds`; False once it has exited."""
        try:
            ready, _, _ = select.select([self.master], [], [], seconds)
        except InterruptedError:
            return True
        if not ready:
            return True
        try:
            data = os.read(self.master, 65536)
        except OSError:
            data = b""
        if not data:
            return False
        self.log.write(data)
        before = self.output
        self.output += data
        # The REPL waits for an answer to each query before it draws on, and
        # reedline anchors its prompt at the column it last moved to.
        for _ in range(data.count(CURSOR_QUERY)):
            moves = COLUMN_MOVE.findall(before + data)
            column = moves[-1].decode() if moves else "1"
            write_all(self.master, f"\x1b[2;{column}R".encode())
        return True

    def shows(self, text, since=0):
        return text in text_of(self.output[since:])

    def shows_after(self, first, then):
        text = text_of(self.output)
        at = text.find(first)
        return at >= 0 and then in text[at + len(first) :]

    def type_line(self, line):
        write_all(self.master, line.encode() + b"\r")

    def stop(self, worker):
        """Quits a REPL with Ctrl+D or a worker with SIGTERM; True when it lingered and was killed."""
        try:
            if worker:
                os.kill(self.pid, signal.SIGTERM)
            else:
                write_all(self.master, b"\x04")
        except OSError:
            pass
        deadline = time.monotonic() + (WORKER_EXIT_GRACE_S if worker else EXIT_GRACE_S)
        while time.monotonic() < deadline and self.reaped() is None:
            self.pump(0.1)
        killed = self.reaped() is None
        if killed:
            os.kill(self.pid, signal.SIGKILL)
            os.waitpid(self.pid, 0)
        self.log.close()
        os.close(self.master)
        return killed

    def reaped(self):
        if self.status is None:
            pid, status = os.waitpid(self.pid, os.WNOHANG)
            if pid:
                self.status = status
        return self.status


def note(path, word):
    with open(path, "a", encoding="utf-8") as f:
        f.write(word + "\n")


def run(args, peer):
    wait_for("the peer to join the mesh", JOIN_TIMEOUT_S, lambda: peer.shows(args.joined), peer.pump)
    note(args.status, "joined")
    if args.mode == "repl":
        send(args, peer)
    while not Stopping.requested and peer.pump(0.5):
        pass


def send(args, peer):
    # A line typed before the prompt reaches the pty in cooked mode, where
    # Enter turns into a newline the REPL adds to the line instead of running it.
    wait_for(
        "the peer's prompt",
        JOIN_TIMEOUT_S,
        lambda: peer.shows_after(args.joined, args.prompt),
        peer.pump,
    )
    wait_for(
        "the filmed session to show the trigger",
        TRIGGER_TIMEOUT_S,
        lambda: file_shows(args.watch, args.trigger),
        peer.pump,
    )
    since = len(peer.output)
    peer.type_line(args.send)
    wait_for("the message to be sent", SENT_TIMEOUT_S, lambda: peer.shows(args.sent, since), peer.pump)
    note(args.status, "sent")


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--mode", choices=("repl", "worker"), default="repl")
    for flag in ("--log", "--status", "--watch", "--start-after", "--joined"):
        parser.add_argument(flag, required=True)
    for flag in REPL_ONLY:
        parser.add_argument(flag)
    parser.add_argument("program", nargs="+")
    args = parser.parse_args()
    given = [flag for flag in REPL_ONLY if getattr(args, flag[2:]) is not None]
    if args.mode == "repl" and len(given) < len(REPL_ONLY):
        parser.error("repl mode needs " + " ".join(REPL_ONLY))
    if args.mode == "worker" and given:
        parser.error("worker mode types nothing, so it takes none of " + " ".join(REPL_ONLY))

    signal.signal(signal.SIGTERM, lambda *_: setattr(Stopping, "requested", True))
    try:
        wait_for(
            "the filmed session to show the start text",
            START_TIMEOUT_S,
            lambda: file_shows(args.watch, args.start_after),
            lambda: time.sleep(0.2) or True,
        )
    except Failure as err:
        print(f"mesh_peer: {err}", file=sys.stderr)
        return 1
    peer = Peer(args.program, args.log)
    failed = False
    try:
        run(args, peer)
    except Failure as err:
        print(f"mesh_peer: {err} (see {args.log})", file=sys.stderr)
        failed = True
    finally:
        if peer.stop(args.mode == "worker"):
            print(
                f"mesh_peer: the peer ignored {'SIGTERM' if args.mode == 'worker' else 'Ctrl+D'}"
                f" and was killed (see {args.log})",
                file=sys.stderr,
            )
            failed = True
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
