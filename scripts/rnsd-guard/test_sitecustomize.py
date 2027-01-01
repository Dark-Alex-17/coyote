#!/usr/bin/env python3
"""Regression tests for the rnsd guard, run as `python3 scripts/rnsd-guard/test_sitecustomize.py`.

Each scenario runs in its own interpreter with the guard and a dummy sitecustomize on
PYTHONPATH, the way rnsd loads it. The scenarios start together in setUpModule because
the timeout cases each wait out a real socket timeout.
"""

import json
import os
import subprocess
import sys
import tempfile
import textwrap
import unittest

GUARD_DIR = os.path.dirname(os.path.abspath(__file__))
GUARD_FILE = os.path.join(GUARD_DIR, "sitecustomize.py")
PREFIX = "[coyote-rnsd-guard] "
ON_LINE = (
    PREFIX + "on: a client that reads nothing for 10 s is dropped; "
    "a control client that sends nothing for 5 s is dropped"
)
DUMMY_MARKER = "[dummy-sitecustomize] ran"
SCENARIO_TIMEOUT = 60

REPORT_PATCHES = """
import json, socket
import multiprocessing.connection as connection
print(json.dumps({
    "accept": socket.socket.accept.__qualname__,
    "listener": connection.SocketListener.accept.__qualname__,
}))
"""

BIG_SEND = """
import json, socket, time
server = socket.create_server(("127.0.0.1", 0))
client = socket.create_connection(server.getsockname())
conn, _ = server.accept()
chunk = b"x" * (4 << 20)
error = None
# Windows loopback can absorb tens of MB, so send until the buffer is full.
for _ in range(256):
    start = time.monotonic()
    try:
        conn.sendall(chunk)
    except OSError as exc:
        error = type(exc).__name__
        break
print(json.dumps({
    "port": client.getsockname()[1],
    "elapsed": time.monotonic() - start,
    "error": error,
}))
"""

SMALL_SENDS = """
import json, socket, time
server = socket.create_server(("127.0.0.1", 0))
client = socket.create_connection(server.getsockname())
conn, _ = server.accept()
while True:
    start = time.monotonic()
    try:
        conn.sendall(b"x" * 500)
    except OSError as exc:
        error = type(exc).__name__
        break
print(json.dumps({
    "port": client.getsockname()[1],
    "elapsed": time.monotonic() - start,
    "error": error,
}))
"""

CONTROL = """
import json, socket, sys, threading, time
from multiprocessing.connection import Client, Listener
listener = Listener(("127.0.0.1", 0), authkey=b"guard-test")
authed = threading.Thread(target=lambda: Client(listener.address, authkey=b"guard-test").close())
authed.start()
conn = listener.accept()
authed.join()
probe = socket.socket(fileno=conn.fileno())
try:
    raw = probe.getsockopt(socket.SOL_SOCKET, socket.SO_RCVTIMEO, 16)
finally:
    probe.detach()
silent = socket.create_connection(listener.address)
start = time.monotonic()
try:
    listener.accept()
    error = None
except OSError as exc:
    error = type(exc).__name__
print(json.dumps({
    "rcvtimeo": int.from_bytes(raw, sys.byteorder),
    "port": silent.getsockname()[1],
    "elapsed": time.monotonic() - start,
    "error": error,
}))
"""

# -S keeps site from importing sitecustomize at startup, so the stub is in place before
# the guard runs; the guard's getsockopt readback then never matches. Under -S the
# working directory leads sys.path while site runs, which is why scenarios run in an
# empty one.
BROKEN_READBACK = """
import socket
socket.socket.getsockopt = lambda *args: b""
import site
site.main()
""" + REPORT_PATCHES

SCENARIOS = {
    "startup": ([], REPORT_PATCHES),
    "big_send": ([], BIG_SEND),
    "small_sends": ([], SMALL_SENDS),
    "control": ([], CONTROL),
    "broken_readback": (["-S"], BROKEN_READBACK),
}

_tmp = None
_procs = {}
_results = {}


def setUpModule():
    global _tmp
    _tmp = tempfile.TemporaryDirectory()
    chained = os.path.join(_tmp.name, "chained")
    cwd = os.path.join(_tmp.name, "cwd")
    os.mkdir(chained)
    os.mkdir(cwd)
    with open(os.path.join(chained, "sitecustomize.py"), "w", encoding="ascii") as f:
        f.write(f"import sys\nsys.stderr.write({DUMMY_MARKER + chr(10)!r})\n")
    env = dict(os.environ, PYTHONPATH=GUARD_DIR + os.pathsep + chained)
    for name, (flags, code) in SCENARIOS.items():
        _procs[name] = subprocess.Popen(
            [sys.executable, *flags, "-c", textwrap.dedent(code)],
            cwd=cwd,
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )


def tearDownModule():
    for proc in _procs.values():
        if proc.poll() is None:
            proc.kill()
        proc.communicate()
    _tmp.cleanup()


class GuardTest(unittest.TestCase):
    def finish(self, name):
        if name in _results:
            return _results[name]
        proc = _procs[name]
        try:
            stdout, stderr = proc.communicate(timeout=SCENARIO_TIMEOUT)
        except subprocess.TimeoutExpired:
            proc.kill()
            stdout, stderr = proc.communicate()
            self.fail(f"{name} did not finish in {SCENARIO_TIMEOUT} s; stderr:\n{stderr}")
        self.assertEqual(proc.returncode, 0, f"{name} stderr:\n{stderr}")
        _results[name] = json.loads(stdout.strip().splitlines()[-1]), stderr.splitlines()
        return _results[name]

    def test_chains_to_the_next_sitecustomize(self):
        report, stderr = self.finish("startup")
        self.assertIn(DUMMY_MARKER, stderr)
        self.assertEqual(report["accept"], "_guarded_accept")
        self.assertIn("_patch_control_listener", report["listener"])

    def test_announces_itself_on_stderr(self):
        _, stderr = self.finish("startup")
        self.assertIn(ON_LINE, stderr)
        self.assertFalse([line for line in stderr if "not active" in line], stderr)

    def assert_client_dropped(self, name):
        report, stderr = self.finish(name)
        self.assertIsNotNone(report["error"], stderr)
        self.assertLess(report["elapsed"], 12, report)
        self.assertIn(
            f"{PREFIX}dropped client 127.0.0.1:{report['port']}: it read nothing for 10 s",
            stderr,
        )

    def test_one_large_sendall_to_a_client_that_never_reads_fails_within_12_s(self):
        self.assert_client_dropped("big_send")

    def test_small_sendalls_to_a_client_that_never_reads_fail_within_12_s(self):
        self.assert_client_dropped("small_sends")

    def test_silent_control_client_is_dropped_by_the_rpc_listener(self):
        report, stderr = self.finish("control")
        self.assertNotEqual(report["rcvtimeo"], 0)
        self.assertIsNotNone(report["error"], stderr)
        self.assertLess(report["elapsed"], 8, report)
        self.assertIn(
            f"{PREFIX}dropped control client 127.0.0.1:{report['port']}: it sent nothing for 5 s",
            stderr,
        )

    def test_a_failing_patch_leaves_the_interpreter_running_unguarded(self):
        report, stderr = self.finish("broken_readback")
        not_active = [line for line in stderr if line.startswith(PREFIX + "not active: ")]
        self.assertEqual(len(not_active), 2, stderr)
        self.assertNotIn(ON_LINE, stderr)
        self.assertIn(DUMMY_MARKER, stderr)
        self.assertEqual(report["accept"], "socket.accept")
        self.assertEqual(report["listener"], "SocketListener.accept")

    def test_file_text_survives_heredoc_and_here_string_embedding(self):
        with open(GUARD_FILE, encoding="ascii") as f:
            text = f.read()
        lines = text.splitlines()
        self.assertNotIn("COYOTE_RNSD_GUARD", lines)
        self.assertNotIn("}", lines)
        self.assertFalse([line for line in lines if line.startswith("'@")])


if __name__ == "__main__":
    unittest.main()
