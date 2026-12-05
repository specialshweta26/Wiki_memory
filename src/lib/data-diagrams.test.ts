import { describe, expect, it } from "vitest"
import { label, lineageDiagram, nodeId, ontologyDiagram, recommendationDiagram, schemaDiagram, type SchemaTable } from "./data-diagrams"
import { emptyOntology, fkChoices, ontologyProblems } from "./data-model"

const tables: SchemaTable[] = [
  {
    connector: "shop",
    table: "orders",
    info: { columns: [{ name: "id", type: "INTEGER" }, { name: "amount", type: "NUMERIC" }, { name: "customer_id", type: "TEXT" }], primaryKey: ["id"], foreignKeys: [{ columns: ["customer_id"], table: "customers", refColumns: ["id"] }], rows: 3 },
    semantics: { businessName: "Sales Order", role: "fact" },
    columns: { amount: { businessName: "Order Amount", kind: "measure" } },
  },
  { connector: "shop", table: "customers", info: { columns: [{ name: "id", type: "TEXT" }, { name: "created", type: "DATE" }], primaryKey: ["id"], foreignKeys: [] } },
]

describe("data diagrams", () => {
  it("makes safe ids and labels", () => {
    expect(nodeId("shop/orders.amount")).toBe("shop_orders_amount")
    expect(nodeId("1st table")).toBe("n_1st_table")
    expect(label('A "quoted" <b>|x|</b>')).toBe("A 'quoted' b x /b")
  })

  it("draws the schema with keys, meanings and links", () => {
    const er = schemaDiagram(tables)
    expect(er).toContain('shop_orders["orders (Sales Order)"] {')
    expect(er).toContain("number id PK")
    expect(er).toContain('number amount "Order Amount"')
    expect(er).toContain("text customer_id FK")
    expect(er).toContain("date created")
    expect(er).toContain('shop_customers ||--o{ shop_orders : "customer_id"')
    expect(schemaDiagram(tables, ["shop/orders"])).not.toContain("||--o{")
    expect(schemaDiagram([], [])).toBe("")
  })

  it("draws the ontology with hierarchy and metrics", () => {
    const model = {
      ...emptyOntology(),
      entities: [{ name: "Customer", tables: ["shop/customers"] }, { name: "Sales Order", tables: ["shop/orders"], parent: "Transaction" }, { name: "Transaction" }],
      relations: [{ name: "places", from: "Customer", to: "Sales Order", cardinality: "one-to-many" }],
      metrics: [{ name: "Net Sales", columns: ["shop/orders.amount"] }],
    }
    const flow = ontologyDiagram(model)
    expect(flow).toContain('e_Customer -- "places (1 : n)" --> e_Sales_Order')
    expect(flow).toContain('e_Sales_Order -. "is a" .-> e_Transaction')
    expect(flow).toContain("e_Sales_Order -.-> m_Net_Sales")
    expect(ontologyDiagram(emptyOntology())).toBe("")
  })

  it("draws lineage from source to graph", () => {
    const flow = lineageDiagram({
      sources: [{ id: "con_1", connector: "shop", name: "Shop DB", kind: "sql_database" }],
      tables: [
        { table: "shop/orders", connector: "shop", businessName: "Sales Order", rows: 3, entity: "Sales Order", graphEntities: { sales_order: 3 } },
        { table: "shop/customers", connector: "shop", rows: 2, graphEntities: { customer: 2 } },
      ],
      tableLinks: [{ from: "shop/orders", to: "shop/customers", columns: ["customer_id"] }],
      ontologyVersion: 2,
      kpis: [{ name: "Net Sales", tables: ["shop/orders"] }],
    })
    expect(flow).toContain('subgraph src_shop["Shop DB (sql_database)"]')
    expect(flow).toContain("t_shop_orders -- maps to --> e_Sales_Order")
    expect(flow).toContain('e_Sales_Order -- "3 records" --> kg')
    expect(flow).toContain('t_shop_customers -- "2 records" --> kg')
    expect(flow).toContain('t_shop_orders -. "customer_id" .-> t_shop_customers')
    expect(flow).toContain("Business ontology v2")
    expect(flow).toContain("t_shop_orders --> k_Net_Sales")
  })

  it("draws what a recommendation uses and what is missing", () => {
    const flow = recommendationDiagram("Why are sales declining?", {
      concepts: [],
      tables: [{ table: "shop/orders", priority: "high" }, { table: "shop/customers", priority: "low" }],
      joins: [{ from: "shop/orders.customer_id", to: "shop/customers.id" }],
      metrics: [],
      missing: [{ data: "Marketing campaigns" }],
      investigations: [],
    })
    expect(flow).toContain("class t_shop_orders high")
    expect(flow).toContain('t_shop_orders -. "customer_id = id" .- t_shop_customers')
    expect(flow).toContain('miss0["Marketing campaigns<br/><small>missing</small>"]')
  })
})

describe("ontology studio checks", () => {
  it("matches the server's rules", () => {
    const bad = {
      ...emptyOntology(),
      entities: [{ name: "Customer", tables: ["shop/customers"] }, { name: "customer" }, { name: "Order", parent: "Nope", tables: ["shop/customers"] }],
      relations: [{ name: "", from: "Customer", to: "Ghost", cardinality: "lots" }],
      metrics: [{ name: "" }],
    }
    const problems = ontologyProblems(bad).join(" | ")
    for (const p of ["entity customer is defined twice", "parent Nope is not an entity", "mapped to both Customer and Order", "has no name", "Ghost is not an entity", "cardinality must be", "unnamed or defined twice"]) {
      expect(problems).toContain(p)
    }
    expect(ontologyProblems({ ...emptyOntology(), entities: [{ name: "Customer" }] })).toEqual([])
    expect(fkChoices(tables)).toEqual(["shop/orders.customer_id"])
  })
})

describe("renaming an entity", () => {
  it("carries relations and children along", async () => {
    const { renameEntity } = await import("./data-model")
    const model = {
      ...emptyOntology(),
      entities: [{ name: "Stock Movement" }, { name: "Store", parent: "Stock Movement" }],
      relations: [{ name: "located_at", from: "Stock Movement", to: "Store" }],
    }
    const renamed = renameEntity(model, 0, "Inventory Snapshot")
    expect(renamed.entities.map((e) => e.name)).toEqual(["Inventory Snapshot", "Store"])
    expect(renamed.entities[1].parent).toBe("Inventory Snapshot")
    expect(renamed.relations[0]).toMatchObject({ from: "Inventory Snapshot", to: "Store" })
    expect(ontologyProblems(renamed)).toEqual([])
  })
})
