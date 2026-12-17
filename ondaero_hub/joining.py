# SPDX-License-Identifier: GPL-3.0-or-later
"""How a new device joins: an invite code, a proof of it, and a yes on a device already in.

1. A device already in asks for an invite (POST /v1/invites) and shows its code as a QR code or as text.
2. The new device never sends the code. It sends proof(code, fingerprint), the fingerprint being that of the
   certificate it sees. A server in the middle would show another certificate, so the proof would not match, and it
   cannot make a proof of its own without the code.
3. The new device shows a check number. The device that invited it shows the same number and asks to allow it.
   The first device of an empty server needs no yes: its code comes from the server's own console.
"""

from __future__ import annotations

import asyncio
import hashlib
import hmac
import secrets
import time
from dataclasses import dataclass, field
from typing import Any

from ondaero_hub.store import Device

ALPHABET = "ABCDEFGHJKLMNPQRSTUVWXYZ23456789"
CODE_LENGTH = 12
INVITE_SECONDS = 600
JOIN_SECONDS = 300
# Wrong proofs from one address before it waits.
TRIES = 10
TRIES_SECONDS = 600


def new_code() -> str:
    return "".join(secrets.choice(ALPHABET) for _ in range(CODE_LENGTH))


def shown(code: str) -> str:
    return "-".join(code[i : i + 4] for i in range(0, len(code), 4))


def normal(text: str) -> str:
    return "".join(ch for ch in text.upper() if ch.isalnum())


def proof(code: str, fingerprint: str) -> str:
    return hmac.new(normal(code).encode(), f"ondaero-join:{fingerprint}".encode(), hashlib.sha256).hexdigest()


@dataclass(slots=True)
class Invite:
    code: str
    # The device that asked for it (it says yes), or None for the server's own first code.
    by: str | None
    role: str
    until: float


@dataclass(slots=True)
class Join:
    id: str
    name: str
    kind: str
    platform: str
    app_version: str
    check: str
    by: str | None
    role: str
    until: float
    status: str = "pending"
    token: str | None = None
    device: Device | None = None
    changed: asyncio.Event = field(default_factory=asyncio.Event)

    def request(self) -> dict[str, Any]:
        """What the device that says yes is shown."""
        return {
            "t": "join_request",
            "join_id": self.id,
            "name": self.name,
            "kind": self.kind,
            "platform": self.platform,
            "check": self.check,
            "expires_in": max(0, round(self.until - time.monotonic())),
        }


@dataclass(slots=True)
class Tries:
    """Wrong proofs per address: a guesser waits."""

    seen: dict[str, list[float]] = field(default_factory=dict)

    def blocked(self, address: str) -> bool:
        recent = [at for at in self.seen.get(address, []) if at > time.monotonic() - TRIES_SECONDS]
        self.seen[address] = recent
        return len(recent) >= TRIES

    def failed(self, address: str) -> None:
        self.seen.setdefault(address, []).append(time.monotonic())
        if len(self.seen) > 10000:
            self.seen.clear()
