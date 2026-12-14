"""The company's own systems: customers, orders, returns.

DEMO DATA. Replace each method with a call to your real systems (CRM, order
management, returns portal). Keep the same return shapes and the bot works
unchanged. Every lookup is bound to the signed-in customer, so the model can
never read another customer's data, whatever it is asked.
"""

from __future__ import annotations

from dataclasses import dataclass
from datetime import date, timedelta
from typing import Any

TODAY = date.today()


def _days_ago(n: int) -> str:
    return (TODAY - timedelta(days=n)).isoformat()


CUSTOMERS: dict[str, dict[str, Any]] = {
    "cus_1001": {"id": "cus_1001", "name": "Priya Sharma", "email": "priya@example.com", "tier": "gold", "city": "Pune", "card_last4": "4242", "contacts_last_30_days": 1},
    "cus_1002": {"id": "cus_1002", "name": "Daniel Okafor", "email": "daniel@example.com", "tier": "standard", "city": "Leeds", "card_last4": "1881", "contacts_last_30_days": 3},
}

ORDERS: dict[str, dict[str, Any]] = {
    "ORD-5001": {"id": "ORD-5001", "customer_id": "cus_1001", "items": [{"sku": "TENT-2P", "name": "Trail 2P tent", "price": 249.0, "final_sale": False}],
                 "shipping": "standard", "status": "delivered", "ordered": _days_ago(40), "delivered": _days_ago(38), "carrier": "BlueDart", "last_scan": _days_ago(38)},
    "ORD-5002": {"id": "ORD-5002", "customer_id": "cus_1001", "items": [{"sku": "LAMP-01", "name": "Camp lantern", "price": 39.0, "final_sale": True}],
                 "shipping": "express", "status": "in_transit", "ordered": _days_ago(6), "promised_by": _days_ago(3), "carrier": "BlueDart", "last_scan": _days_ago(2)},
    "ORD-5003": {"id": "ORD-5003", "customer_id": "cus_1002", "items": [{"sku": "BOOT-44", "name": "Ridge hiking boots", "price": 179.0, "final_sale": False}],
                 "shipping": "standard", "status": "in_transit", "ordered": _days_ago(14), "promised_by": _days_ago(9), "carrier": "Royal Mail", "last_scan": _days_ago(8)},
}

RETURNS: dict[str, dict[str, Any]] = {
    "RET-9001": {"id": "RET-9001", "order_id": "ORD-5003", "customer_id": "cus_1002", "status": "label_scanned", "label_scanned": _days_ago(12),
                 "received_at_warehouse": None, "refund_amount": None, "reason": "too small"},
}


@dataclass
class Backend:
    """Lookups for one signed-in customer."""

    customer_id: str

    def customer(self) -> dict[str, Any]:
        c = CUSTOMERS.get(self.customer_id)
        if not c:
            return {"error": "unknown customer"}
        # Only what support needs: no full address or card number.
        return {k: c[k] for k in ("id", "name", "email", "tier", "city", "card_last4", "contacts_last_30_days")}

    def orders(self) -> list[dict[str, Any]]:
        return [{"id": o["id"], "status": o["status"], "ordered": o["ordered"]} for o in ORDERS.values() if o["customer_id"] == self.customer_id]

    def order(self, order_id: str) -> dict[str, Any]:
        o = ORDERS.get(order_id.strip().upper())
        if not o or o["customer_id"] != self.customer_id:
            return {"error": f"No order {order_id} on this customer's account"}
        # Day counts the SOPs use, so the model doesn't do date arithmetic.
        since = lambda d: (TODAY - date.fromisoformat(d)).days if d else None  # noqa: E731
        facts = {
            "today": TODAY.isoformat(),
            "days_since_last_scan": since(o.get("last_scan")),
            "days_past_promised_date": max(0, since(o.get("promised_by")) or 0) if o["status"] != "delivered" else 0,
            "days_since_delivery": since(o.get("delivered")),
        }
        return {**o, **{k: v for k, v in facts.items() if v is not None}}

    def returns(self, order_id: str = "") -> list[dict[str, Any]]:
        found = [r for r in RETURNS.values() if r["customer_id"] == self.customer_id]
        if order_id:
            found = [r for r in found if r["order_id"] == order_id.strip().upper()]
        since = lambda d: (TODAY - date.fromisoformat(d)).days if d else None  # noqa: E731
        return [{**r, "today": TODAY.isoformat(), "days_since_label_scan": since(r.get("label_scanned"))} for r in found]
