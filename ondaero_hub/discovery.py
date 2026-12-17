# SPDX-License-Identifier: GPL-3.0-or-later
"""Found on the local network: a device broadcasts `ONDAERO?` to UDP port 47802; the server answers who it is.

Finding a server is not trusting it: the answer's fingerprint is checked again when the device joins
(joining.proof), and nothing is shared before a device already in says yes.
"""

from __future__ import annotations

import asyncio
import json
from collections.abc import Callable
from typing import Any

ASK = b"ONDAERO?"


class Discovery(asyncio.DatagramProtocol):
    def __init__(self, announcement: Callable[[], dict[str, Any]]) -> None:
        self.announcement = announcement
        self.transport: asyncio.DatagramTransport | None = None

    def connection_made(self, transport: asyncio.BaseTransport) -> None:
        assert isinstance(transport, asyncio.DatagramTransport)
        self.transport = transport

    def datagram_received(self, data: bytes, addr: tuple[str | Any, int]) -> None:
        if data.strip() == ASK and self.transport is not None:
            self.transport.sendto(json.dumps(self.announcement()).encode(), addr)
