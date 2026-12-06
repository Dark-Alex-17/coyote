#!/usr/bin/env python3
"""Runs a program on its own pty and turns Ctrl+] <key> into Alt+<key>.

vhs on macOS cannot send Alt chords: its Alt+<key> arrives as the bare key.
The tapes send Ctrl+] and then the key instead, and this relay hands the
program ESC and the key in one write, the way a terminal sends Alt+<key>.
Every other byte passes through untouched.

With --log, every byte the program writes is also appended to that file, so
record.sh can scan all of it for leaks and not just the frames vhs dumps.

Usage: alt_keys.py [--log <file>] <program> [args...]
"""

import fcntl
import os
import select
import signal
import sys
import termios
import tty

TRIGGER = 0x1D
WINSIZE_BYTES = b"\0" * 8


def write_all(fd, data):
    while data:
        data = data[os.write(fd, data) :]


def winsize(fd):
    return fcntl.ioctl(fd, termios.TIOCGWINSZ, WINSIZE_BYTES)


def relay(master, stdin, stdout, log):
    pending = False
    while True:
        try:
            ready, _, _ = select.select([master, stdin], [], [])
        except InterruptedError:
            continue
        if master in ready:
            try:
                data = os.read(master, 65536)
            except OSError:
                return
            if not data:
                return
            write_all(stdout, data)
            if log:
                log.write(data)
        if stdin in ready:
            try:
                data = os.read(stdin, 1024)
            except OSError:
                return
            if not data:
                return
            out = bytearray()
            for byte in data:
                if pending:
                    out += bytes([0x1B, byte])
                    pending = False
                elif byte == TRIGGER:
                    pending = True
                else:
                    out.append(byte)
            if out:
                write_all(master, bytes(out))


def main():
    argv = sys.argv[1:]
    log_path = None
    if len(argv) >= 2 and argv[0] == "--log":
        log_path, argv = argv[1], argv[2:]
    if not argv:
        print(__doc__.strip().splitlines()[-1], file=sys.stderr)
        return 2
    stdin, stdout = sys.stdin.fileno(), sys.stdout.fileno()
    size = winsize(stdin)
    pid, master = os.forkpty()
    if pid == 0:
        try:
            fcntl.ioctl(0, termios.TIOCSWINSZ, size)
            os.execvp(argv[0], argv)
        except Exception:
            os._exit(127)
    signal.signal(
        signal.SIGWINCH, lambda *_: fcntl.ioctl(master, termios.TIOCSWINSZ, winsize(stdin))
    )
    # Unbuffered, so the log is complete even when the recorder kills us.
    log = open(log_path, "ab", buffering=0) if log_path else None
    saved = termios.tcgetattr(stdin)
    tty.setraw(stdin)
    try:
        relay(master, stdin, stdout, log)
    finally:
        termios.tcsetattr(stdin, termios.TCSAFLUSH, saved)
        if log:
            log.close()
        # Closing the pty hangs up a program that is still running, so the
        # wait below cannot block when the relay stopped early.
        os.close(master)
        _, status = os.waitpid(pid, 0)
    code = os.waitstatus_to_exitcode(status)
    # A shell reports a death by signal N as 128 + N.
    return 128 - code if code < 0 else code


if __name__ == "__main__":
    sys.exit(main())
