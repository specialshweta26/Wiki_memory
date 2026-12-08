import { describe, expect, it } from "vitest"
import type { SchemaTable } from "@/lib/data-diagrams"
import { entityMapping, entityNameFor, isLinkTable, layoutNodes, mappedConnectors, modelFromSchema, relationMapping, viaChoices } from "@/lib/graph-model"

const table = (name: string, columns: string[], extra: Partial<SchemaTable["info"]> = {}, businessName?: string): SchemaTable => ({
  connector: "shop",
  table: name,
  info: { columns: columns.map((c) => ({ name: c })), ...extra },
  semantics: businessName ? { businessName } : null,
})

const schema: SchemaTable[] = [
  table("dim_customers", ["customer_id", "name", "city"], { primaryKey: ["customer_id"] }),
  table("orders", ["order_id", "customer_id", "billing_address_id", "total"], {
    primaryKey: ["order_id"],
    foreignKeys: [
      { columns: ["customer_id"], table: "dim_customers" },
      { columns: ["billing_address_id"], table: "addresses" },
    ],
  }),
  table("addresses", ["address_id", "line_1"], { primaryKey: ["address_id"] }, "Postal Address"),
  table("products", ["product_id", "title"], { primaryKey: ["product_id"] }),
  table("order_products", ["order_id", "product_id", "created_at"], {
    primaryKey: ["order_id", "product_id"],
    foreignKeys: [
      { columns: ["order_id"], table: "orders" },
      { columns: ["product_id"], table: "products" },
    ],
  }),
]

describe("graph model", () => {
  it("names entities from tables", () => {
    expect(entityNameFor("dim_customers")).toBe("Customer")
    expect(entityNameFor("sales_orders")).toBe("Sales Order")
    expect(entityNameFor("gold.fact_inventories")).toBe("Inventory")
    expect(entityNameFor("addresses")).toBe("Address")
    expect(entityNameFor("SalesOrder")).toBe("Sales Order")
  })

  it("spots join tables", () => {
    expect(isLinkTable(schema[4])).toBe(true)
    expect(isLinkTable(schema[1])).toBe(false)
  })

  it("generates nodes from tables and relationships from foreign keys", () => {
    const model = modelFromSchema(schema)
    expect(model.entities.map((e) => e.name)).toEqual(["Customer", "Order", "Postal Address", "Product"])
    expect(model.entities[0].tables).toEqual(["shop/dim_customers"])
    expect(model.entities[0].attributes?.map((a) => a.column)).toContain("shop/dim_customers.city")
    const rel = (name: string) => model.relations.find((r) => r.name === name)
    expect(rel("has_customer")).toMatchObject({ from: "Order", to: "Customer", cardinality: "many-to-one", via: "shop/orders.customer_id" })
    expect(rel("billing_address")).toMatchObject({ from: "Order", to: "Postal Address", via: "shop/orders.billing_address_id" })
    expect(rel("order_product")).toMatchObject({ from: "Order", to: "Product", cardinality: "many-to-many" })
  })

  it("reports what is mapped to data", () => {
    const model = modelFromSchema(schema)
    expect(model.entities.every((e) => entityMapping(e, schema) === "mapped")).toBe(true)
    expect(model.relations.every((r) => relationMapping(r, model, schema) === "mapped")).toBe(true)
    expect(entityMapping({ name: "Ghost", tables: [] }, schema)).toBe("unmapped")
    expect(entityMapping({ name: "Bare", tables: ["shop/products"], attributes: [] }, schema)).toBe("partial")
    expect(relationMapping({ name: "x", from: "Customer", to: "Product", via: "" }, model, schema)).toBe("unmapped")
    expect(relationMapping({ name: "x", from: "Customer", to: "Product", via: "shop/orders.customer_id" }, model, schema)).toBe("partial")
    expect(viaChoices({ name: "x", from: "Order", to: "Customer" }, model, schema)).toEqual(["shop/orders.customer_id", "shop/orders.billing_address_id"])
    expect(mappedConnectors(model)).toEqual(["shop"])
  })

  it("places new nodes and keeps placed ones", () => {
    const out = layoutNodes(["A", "B", "C"], { A: { x: 5, y: 6 } })
    expect(out.A).toEqual({ x: 5, y: 6 })
    expect(out.B).toBeDefined()
    expect(out.B).not.toEqual(out.C)
  })
})
