"""Socket timeouts for rnsd, loaded as sitecustomize through PYTHONPATH.

rnsd writes to each local client with a blocking sendall while holding a transport
lock, so a client that stops reading stalls every relay; its RPC loop serves one
control client at a time and waits on it forever. This module gives every socket
the process accepts a send timeout, and every RPC connection a receive timeout, so
the stuck client is dropped instead. It then runs the next sitecustomize on sys.path.
"""

import errno
import importlib.machinery
import importlib.util
import os
import select
import socket
import struct
import sys
import time

SEND_TIMEOUT = 10
CONTROL_RECV_TIMEOUT = 5

_WSAETIMEDOUT = 10060
_TIMEOUT_ERRNOS = {errno.EAGAIN, errno.EWOULDBLOCK, _WSAETIMEDOUT}
_DONTWAIT = getattr(socket, "MSG_DONTWAIT", 0)
# macOS reports a socket writable once this much send buffer is free (SO_SNDLOWAT),
# so a send no larger than this after a writable poll does not block there.
_SEND_CHUNK = 2048


def _log(message):
    print(f"[coyote-rnsd-guard] {message}", file=sys.stderr, flush=True)


def _timed_out(exc):
    return (
        isinstance(exc, (BlockingIOError, TimeoutError))
        or exc.errno in _TIMEOUT_ERRNOS
        or getattr(exc, "winerror", None) == _WSAETIMEDOUT
    )


def _describe(peer):
    if isinstance(peer, tuple):
        return f"{peer[0]}:{peer[1]}"
    return "a local program"


def _timeval(seconds):
    if os.name == "nt":
        return seconds * 1000
    return struct.pack("ll", seconds, 0)


def _set_timeout(sock, option, seconds):
    sock.setsockopt(socket.SOL_SOCKET, option, _timeval(seconds))


def _check_readback(option, seconds):
    want = _timeval(seconds)
    with socket.socket() as probe:
        probe.setsockopt(socket.SOL_SOCKET, option, want)
        if isinstance(want, int):
            got = probe.getsockopt(socket.SOL_SOCKET, option)
        else:
            got = probe.getsockopt(socket.SOL_SOCKET, option, len(want))
    if got != want:
        raise OSError(f"socket option {option} reads back {got!r}, not {want!r}")


def _wait_writable(sock, timeout):
    if hasattr(select, "poll"):
        poller = select.poll()
        poller.register(sock, select.POLLOUT)
        return bool(poller.poll(timeout * 1000))
    return bool(select.select([], [sock], [], timeout)[1])


class _GuardedSocket(socket.socket):
    __slots__ = ()

    def sendall(self, data, flags=0):
        if self.gettimeout() is not None:
            return super().sendall(data, flags)
        try:
            self._sendall_by_deadline(data, flags)
        except OSError as exc:
            if _timed_out(exc):
                try:
                    peer = self.getpeername()
                except OSError:
                    peer = None
                _log(f"dropped client {_describe(peer)}: it read nothing for {SEND_TIMEOUT} s")
            raise

    # SO_SNDTIMEO alone does not bound a blocking sendall: a send that times out after
    # copying some bytes returns a partial count and sendall blocks again, and macOS
    # restarts the wait whenever the peer's receive buffer grows and ignores
    # MSG_DONTWAIT. Small sends only after a writable poll, against one deadline, keep
    # the whole call within SEND_TIMEOUT.
    def _sendall_by_deadline(self, data, flags):
        view = memoryview(data).cast("B")
        deadline = time.monotonic() + SEND_TIMEOUT
        while view:
            remaining = deadline - time.monotonic()
            if remaining <= 0 or not _wait_writable(self, remaining):
                raise TimeoutError(
                    errno.ETIMEDOUT, f"the peer did not take the data within {SEND_TIMEOUT} s"
                )
            try:
                view = view[self.send(view[:_SEND_CHUNK], flags | _DONTWAIT):]
            except BlockingIOError:
                pass


def _guarded_accept(self):
    fd, addr = self._accept()
    sock = _GuardedSocket(self.family, self.type, self.proto, fileno=fd)
    if socket.getdefaulttimeout() is None and self.gettimeout():
        sock.setblocking(True)
    _set_timeout(sock, socket.SO_SNDTIMEO, SEND_TIMEOUT)
    return sock, addr


def _patch_accept():
    _check_readback(socket.SO_SNDTIMEO, SEND_TIMEOUT)
    socket.socket.accept = _guarded_accept


def _patch_control_listener():
    import multiprocessing.connection as connection

    class _GuardedConnection(connection.Connection):
        def __init__(self, handle, peer):
            super().__init__(handle)
            self._peer = peer

        def _recv(self, size, *args):
            try:
                return super()._recv(size, *args)
            except OSError as exc:
                if _timed_out(exc):
                    _log(
                        f"dropped control client {_describe(self._peer)}: "
                        f"it sent nothing for {CONTROL_RECV_TIMEOUT} s"
                    )
                raise

        def _send(self, buf, *args):
            try:
                return super()._send(buf, *args)
            except OSError as exc:
                if _timed_out(exc):
                    _log(
                        f"dropped control client {_describe(self._peer)}: "
                        f"it read nothing for {SEND_TIMEOUT} s"
                    )
                raise

    def accept(self):
        s, self._last_accepted = self._socket.accept()
        _set_timeout(s, socket.SO_RCVTIMEO, CONTROL_RECV_TIMEOUT)
        s.setblocking(True)
        return _GuardedConnection(s.detach(), self._last_accepted)

    _check_readback(socket.SO_RCVTIMEO, CONTROL_RECV_TIMEOUT)
    connection.SocketListener.accept = accept


def _install(patch):
    try:
        patch()
    except Exception as exc:
        _log(f"not active: {type(exc).__name__}: {exc}")
        return False
    return True


def _run_next_sitecustomize():
    here = os.path.dirname(os.path.abspath(__file__))
    for entry in sys.path:
        try:
            if os.path.samefile(entry or os.curdir, here):
                continue
        except OSError:
            pass
        spec = importlib.machinery.PathFinder.find_spec("sitecustomize", [entry])
        if spec is not None:
            module = importlib.util.module_from_spec(spec)
            spec.loader.exec_module(module)
            return


if all([_install(_patch_accept), _install(_patch_control_listener)]):
    _log(
        f"on: a client that reads nothing for {SEND_TIMEOUT} s is dropped; "
        f"a control client that sends nothing for {CONTROL_RECV_TIMEOUT} s is dropped"
    )
_run_next_sitecustomize()
