"""Check that a webhook delivery came from your Memoryx server.

Each delivery carries ``X-Memoryx-Signature: t=<unix seconds>,v1=<hex>``,
where ``v1`` is HMAC-SHA256 of ``"<t>.<raw body>"`` with the webhook's
secret (``whsec_…``, shown once when the webhook is made).

    from llmwiki import verify_webhook

    @app.post("/memoryx-webhook")
    async def hook(request):
        body = await request.body()
        delivery = verify_webhook(SECRET, body, request.headers["x-memoryx-signature"])
        for event in delivery["events"]:
            ...  # event["type"] == "memory.added", event["userId"], event["content"], ...
"""
from __future__ import annotations

import hashlib
import hmac
import json
import time
from typing import Any

from llmwiki.errors import LlmWikiError

#: Deliveries older than this many seconds are refused (replays).
DEFAULT_TOLERANCE = 300


def webhook_signature(secret: str, timestamp: int, body: bytes) -> str:
    """The signature header value for ``body`` sent at ``timestamp``."""
    mac = hmac.new(secret.encode(), f"{timestamp}.".encode() + body, hashlib.sha256).hexdigest()
    return f"t={timestamp},v1={mac}"


def verify_webhook(secret: str, body: bytes | str, signature: str, *, tolerance: int = DEFAULT_TOLERANCE, now: float | None = None) -> dict[str, Any]:
    """The delivery as JSON, or ``LlmWikiError`` if the signature is wrong or too old.

    Pass the raw request body, exactly as received.
    """
    raw = body.encode() if isinstance(body, str) else body
    parts = dict(part.split("=", 1) for part in (signature or "").split(",") if "=" in part)
    try:
        timestamp = int(parts["t"])
        given = parts["v1"]
    except (KeyError, ValueError):
        raise LlmWikiError("webhook signature header is malformed") from None
    current = time.time() if now is None else now
    if tolerance and abs(current - timestamp) > tolerance:
        raise LlmWikiError("webhook signature is too old")
    expected = webhook_signature(secret, timestamp, raw).split("v1=", 1)[1]
    if not hmac.compare_digest(expected, given):
        raise LlmWikiError("webhook signature does not match")
    return json.loads(raw)
