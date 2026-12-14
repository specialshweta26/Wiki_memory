/**
 * The company's own systems: customers, orders, returns.
 *
 * DEMO DATA. Replace each method with a call to your real systems (CRM, order
 * management, returns portal) and keep the return shapes. Every lookup is bound
 * to the signed-in customer, so the model can never read another customer's
 * data, whatever it is asked. Day counts are computed here: models apply SOP
 * thresholds far more reliably to a number than to dates they must subtract.
 */

const today = new Date(new Date().toISOString().slice(0, 10))
const iso = (d: Date) => d.toISOString().slice(0, 10)
const daysAgo = (n: number) => iso(new Date(today.getTime() - n * 86_400_000))
const since = (d?: string | null) => (d ? Math.round((today.getTime() - new Date(d).getTime()) / 86_400_000) : undefined)

interface Customer { id: string; name: string; email: string; tier: "gold" | "standard"; city: string; cardLast4: string; contactsLast30Days: number }
interface Order {
  id: string; customerId: string; items: { sku: string; name: string; price: number; finalSale: boolean }[]
  shipping: "standard" | "express"; status: "processing" | "in_transit" | "delivered"
  ordered: string; promisedBy?: string; delivered?: string; carrier: string; lastScan?: string
}
interface Return { id: string; orderId: string; customerId: string; status: string; labelScanned?: string; receivedAtWarehouse: string | null; refundAmount: number | null; reason: string }

const CUSTOMERS: Customer[] = [
  { id: "cus_1001", name: "Priya Sharma", email: "priya@example.com", tier: "gold", city: "Pune", cardLast4: "4242", contactsLast30Days: 1 },
  { id: "cus_1002", name: "Daniel Okafor", email: "daniel@example.com", tier: "standard", city: "Leeds", cardLast4: "1881", contactsLast30Days: 3 },
]

const ORDERS: Order[] = [
  { id: "ORD-5001", customerId: "cus_1001", items: [{ sku: "TENT-2P", name: "Trail 2P tent", price: 249, finalSale: false }],
    shipping: "standard", status: "delivered", ordered: daysAgo(40), delivered: daysAgo(38), carrier: "BlueDart", lastScan: daysAgo(38) },
  { id: "ORD-5002", customerId: "cus_1001", items: [{ sku: "LAMP-01", name: "Camp lantern", price: 39, finalSale: true }],
    shipping: "express", status: "in_transit", ordered: daysAgo(6), promisedBy: daysAgo(3), carrier: "BlueDart", lastScan: daysAgo(2) },
  { id: "ORD-5003", customerId: "cus_1002", items: [{ sku: "BOOT-44", name: "Ridge hiking boots", price: 179, finalSale: false }],
    shipping: "standard", status: "in_transit", ordered: daysAgo(14), promisedBy: daysAgo(9), carrier: "Royal Mail", lastScan: daysAgo(8) },
]

const RETURNS: Return[] = [
  { id: "RET-9001", orderId: "ORD-5003", customerId: "cus_1002", status: "label_scanned", labelScanned: daysAgo(12), receivedAtWarehouse: null, refundAmount: null, reason: "too small" },
]

/** Lookups for one signed-in customer. */
export class Backend {
  constructor(readonly customerId: string) {}

  customer() {
    return CUSTOMERS.find((c) => c.id === this.customerId) ?? { error: "unknown customer" }
  }

  orders() {
    return ORDERS.filter((o) => o.customerId === this.customerId).map(({ id, status, ordered }) => ({ id, status, ordered }))
  }

  order(orderId: string) {
    const o = ORDERS.find((x) => x.id === orderId.trim().toUpperCase())
    if (!o || o.customerId !== this.customerId) return { error: `No order ${orderId} on this customer's account` }
    return {
      ...o,
      today: iso(today),
      daysSinceLastScan: since(o.lastScan),
      daysPastPromisedDate: o.status === "delivered" ? 0 : Math.max(0, since(o.promisedBy) ?? 0),
      daysSinceDelivery: since(o.delivered),
    }
  }

  returns(orderId = "") {
    return RETURNS.filter((r) => r.customerId === this.customerId && (!orderId || r.orderId === orderId.trim().toUpperCase()))
      .map((r) => ({ ...r, today: iso(today), daysSinceLabelScan: since(r.labelScanned) }))
  }
}
