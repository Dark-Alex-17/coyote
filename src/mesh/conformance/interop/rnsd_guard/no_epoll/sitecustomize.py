"""Makes RNS take its blocking socket path on every platform, as it does on macOS.

On Linux and Android RNS serves local clients through epoll with non-blocking sends,
which no client can stall; elsewhere each client gets a blocking sendall. LocalInterface
asks use_epoll() each time it builds an interface, so replacing it here is enough.
"""

import RNS.vendor.platformutils as platformutils

platformutils.use_epoll = lambda: False
