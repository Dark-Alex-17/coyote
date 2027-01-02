#!/usr/bin/env python3
"""A shared-instance client of a test rnsd, driven over stdin/stdout lines.

    flood.py <config dir> <shared port> <control port> flood <count>
    flood.py <config dir> <shared port> <control port> observe

Both modes attach to the rnsd sharing its instance over TCP on the given ports and
print READY once attached. `flood` announces <count> fresh destinations, prints
FLOODED, and on the next stdin line announces one marker destination and prints
MARKED <hash>. `observe` prints HEARD <hash> for each marker announce it hears. Either
mode exits when stdin closes. Log noise goes to stderr only.
"""

import os
import sys
import traceback

import RNS

APP = "coyoteguard"
MARKER = "marker"
# The most an announce carries: 500 bytes of MTU, less the header, the transport id rnsd
# inserts when it relays, the keys, hashes and signature, and the stamp.
APP_DATA_SIZE = 299


def log(message):
    print(f"[flood] {message}", file=sys.stderr, flush=True)


def write_config(config_dir, shared_port, control_port):
    # Stamps cost nothing here so a flood of fresh destinations needs no grinding;
    # the rnsd under test is configured to match.
    with open(os.path.join(config_dir, "config"), "w") as handle:
        handle.write(
            "[reticulum]\n"
            "  share_instance = Yes\n"
            "  shared_instance_type = tcp\n"
            f"  shared_instance_port = {shared_port}\n"
            f"  instance_control_port = {control_port}\n"
            "\n"
            "[stamps]\n"
            "  destination_cost = 0\n"
            "  destination_value = 0\n"
            "\n"
            "[interfaces]\n"
        )


def announce(*aspects):
    destination = RNS.Destination(
        RNS.Identity(), RNS.Destination.IN, RNS.Destination.SINGLE, APP, *aspects
    )
    # send=False grinds the stamp on this thread instead of queueing it for RNS's
    # stamper, so the announces go out in order and none is dropped from a full queue.
    destination.announce(app_data=os.urandom(APP_DATA_SIZE), send=False).send()
    return destination


class MarkerWatch:
    aspect_filter = f"{APP}.{MARKER}"

    def received_announce(self, destination_hash, announced_identity, app_data):
        print(f"HEARD {destination_hash.hex()}", flush=True)


def flood(count):
    for index in range(count):
        announce("flood", str(index))
    print("FLOODED", flush=True)
    if sys.stdin.readline():
        marker = announce(MARKER)
        print(f"MARKED {marker.hash.hex()}", flush=True)


def main():
    config_dir, shared_port, control_port, mode, *rest = sys.argv[1:]
    exit_code = 0
    try:
        write_config(config_dir, shared_port, control_port)
        level = RNS.LOG_DEBUG if os.environ.get("COYOTE_MESH_INTEROP_DEBUG") else RNS.LOG_CRITICAL
        reticulum = RNS.Reticulum(configdir=config_dir, loglevel=level, logdest=log)
        if not reticulum.is_connected_to_shared_instance:
            raise RuntimeError(f"no shared instance answers on port {shared_port}")
        if mode == "observe":
            RNS.Transport.register_announce_handler(MarkerWatch())
        print("READY", flush=True)
        if mode == "flood":
            flood(int(rest[0]))
        sys.stdin.read()
    except Exception:
        log(traceback.format_exc())
        exit_code = 1
    finally:
        # Reticulum leaves non-daemon threads behind.
        os._exit(exit_code)


if __name__ == "__main__":
    main()
