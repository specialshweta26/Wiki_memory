import os
import sys
import tempfile
import unittest
from datetime import datetime, timezone

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))

from llmwiki.dlt import iso, table_keys, to_documents, to_message_turns  # noqa: E402

try:
    import dlt  # noqa: F401

    HAS_DLT = True
except ImportError:  # pragma: no cover
    HAS_DLT = False


class FakeClient:
    """Records what the destination sends; answers like the server."""

    def __init__(self):
        self.syncs = []
        self.adds = []
        self.finished = []
        self.forgotten = []
        self.records = []

    def sync_documents(self, connector, *, table, upserts, deletes, run_id=None, project_id=None):
        self.syncs.append({"connector": connector, "table": table, "upserts": upserts, "deletes": deletes, "run_id": run_id})
        return {"ok": True, "summary": {"added": len(upserts), "deleted": len(deletes)}}

    def sync_finish(self, connector, *, table, run_id, allow_empty=False, project_id=None):
        self.finished.append({"connector": connector, "table": table, "run_id": run_id, "allow_empty": allow_empty})
        return {"ok": True, "summary": {"deleted": 1}}

    def sync_records(self, connector, **kwargs):
        self.records.append({"connector": connector, **kwargs})
        return {"ok": True, "summary": {"added": len(kwargs.get("upserts") or []), "facts": 3}}

    def forget_messages(self, ids, **kwargs):
        self.forgotten.append({"ids": ids, **kwargs})
        return {"ok": True, "messages": len(ids), "memories": 0}

    def add(self, messages, **kwargs):
        self.adds.append({"messages": messages, **kwargs})


PAGES_SCHEMA = {
    "name": "pages",
    "write_disposition": "merge",
    "columns": {
        "id": {"name": "id", "data_type": "text", "primary_key": True},
        "_deleted": {"name": "_deleted", "data_type": "bool", "hard_delete": True},
    },
}


class MappingTests(unittest.TestCase):
    def test_timestamps_become_iso_with_t(self):
        self.assertEqual(iso("2026-11-01 00:00:00+00:00"), "2026-11-01T00:00:00+00:00")
        self.assertEqual(iso(datetime(2026, 11, 1, tzinfo=timezone.utc)), "2026-11-01T00:00:00+00:00")
        self.assertEqual(iso("2026-11-01"), "2026-11-01")
        self.assertIsNone(iso(None))
        self.assertTrue(iso(1683554160).startswith("2023-05-0"))

    def test_schema_keys_and_documents(self):
        self.assertEqual(table_keys(PAGES_SCHEMA), (["id"], "_deleted"))
        rows = [
            {"id": "a", "title": "Onboarding", "content": "Day one.", "url": "https://n.so/a", "updated_at": "2026-11-01 00:00:00+00:00", "owner": "hr", "_deleted": False},
            {"id": "b", "_deleted": True},
            {"id": "c", "name": "Acme", "plan": "enterprise", "seats": 40},
            {"id": "", "title": "no id"},
        ]
        upserts, deletes = to_documents(rows, PAGES_SCHEMA)
        self.assertEqual(deletes, ["b"])
        self.assertEqual([u["id"] for u in upserts], ["a", "c"])
        first = upserts[0]
        self.assertEqual((first["title"], first["content"], first["url"], first["updatedAt"]), ("Onboarding", "Day one.", "https://n.so/a", "2026-11-01T00:00:00+00:00"))
        self.assertEqual(first["metadata"], {"owner": "hr"})
        self.assertIn("- **name**: Acme", upserts[1]["content"], "rows without a text column are rendered field by field")

    def test_compound_keys_folders_and_tree_position(self):
        schema = {"columns": {"space": {"primary_key": True}, "page": {"primary_key": True}}}
        upserts, _ = to_documents(
            [
                {"space": "eng", "page": "7", "text": "x", "folder": "/Runbooks/Payments/"},
                {"space": "eng", "page": "8", "text": "y", "cognee_structure": {"ancestors": [{"name": "Payments"}, {"name": "Runbooks"}]}},
            ],
            schema,
        )
        self.assertEqual([u["id"] for u in upserts], ["eng:7", "eng:8"])
        self.assertEqual([u["folder"] for u in upserts], ["Runbooks/Payments", "Runbooks/Payments"])

    def test_messages_group_by_thread_in_time_order(self):
        threads = to_message_turns(
            [
                {"id": 2, "channel": "C1", "user": "Dana", "text": "On it", "ts": "2026-11-02 09:05:00+00:00"},
                {"id": 1, "channel": "C1", "user": "Asha", "text": "Brake recall?", "ts": "2026-11-02 09:00:00+00:00"},
                {"id": 3, "channel": "C2", "user": "Ravi", "text": "Hello"},
                {"id": 4, "channel": "C2", "user": "Ravi", "text": "", "ts": "x"},
            ]
        )
        self.assertEqual([t["speaker"] for t in threads["C1"]], ["Asha", "Dana"])
        self.assertEqual(threads["C1"][0]["sentAt"], "2026-11-02T09:00:00+00:00")
        self.assertEqual(len(threads["C2"]), 1, "empty messages are skipped")


@unittest.skipUnless(HAS_DLT, "dlt is not installed")
class PipelineTests(unittest.TestCase):
    def test_three_runs_add_update_delete_then_nothing(self):
        from llmwiki.dlt import agilitas_mind

        rounds = {
            1: [
                {"id": "a", "title": "Onboarding", "content": "Laptops ship day one.", "updated_at": "2026-11-01T00:00:00Z", "_deleted": False},
                {"id": "b", "title": "Expenses", "content": "Claims within 30 days.", "updated_at": "2026-11-02T00:00:00Z", "_deleted": False},
            ],
            2: [
                {"id": "b", "title": "Expenses", "content": "Claims within 45 days.", "updated_at": "2026-11-05T00:00:00Z", "_deleted": False},
                {"id": "a", "updated_at": "2026-11-06T00:00:00Z", "_deleted": True},
                {"id": "c", "title": "Travel", "content": "Book via portal.", "updated_at": "2026-11-06T00:00:00Z", "_deleted": False},
            ],
        }
        rounds[3] = rounds[2]
        client = FakeClient()
        with tempfile.TemporaryDirectory() as pipes:
            for n in (1, 2, 3):
                current = rounds[n]

                @dlt.resource(name="pages", primary_key="id", write_disposition="merge", columns={"_deleted": {"data_type": "bool", "hard_delete": True}})
                def pages(cursor=dlt.sources.incremental("updated_at", initial_value="2020-01-01T00:00:00Z")):
                    yield from current

                pipeline = dlt.pipeline("agilitas_test", destination=agilitas_mind(connector="notion", client=client), pipelines_dir=pipes)
                pipeline.run(pages())
        self.assertEqual(len(client.syncs), 2, "the third run sends nothing")
        first, second = client.syncs
        self.assertEqual((first["connector"], first["table"]), ("notion", "pages"))
        self.assertEqual(sorted(u["id"] for u in first["upserts"]), ["a", "b"])
        self.assertEqual(sorted(u["id"] for u in second["upserts"]), ["b", "c"])
        self.assertEqual(second["deletes"], ["a"])
        changed = next(u for u in second["upserts"] if u["id"] == "b")
        self.assertEqual(changed["content"], "Claims within 45 days.")
        self.assertTrue(changed["updatedAt"].startswith("2026-11-05T"), changed["updatedAt"])

    def test_messages_mode_adds_dated_threads(self):
        from llmwiki.dlt import agilitas_mind

        client = FakeClient()

        @dlt.resource(name="messages", primary_key="id", write_disposition="merge")
        def messages():
            yield [
                {"id": 1, "channel": "C1", "user": "Asha", "text": "Is the brake recall out?", "ts": "2026-11-02T09:00:00Z"},
                {"id": 2, "channel": "C1", "user": "Dana", "text": "Yes, bulletin 24-117.", "ts": "2026-11-02T09:05:00Z"},
            ]

        with tempfile.TemporaryDirectory() as pipes:
            dlt.pipeline("agilitas_msgs", destination=agilitas_mind(connector="slack", mode="messages", client=client), pipelines_dir=pipes).run(messages())
        self.assertEqual(len(client.adds), 1)
        call = client.adds[0]
        self.assertEqual((call["run_id"], call["session_id"]), ("slack", "slack:C1"))
        self.assertTrue(call["messages"][0]["content"].startswith("[2026-11-02T09:00:00"), call["messages"][0])
        self.assertTrue(call["messages"][1]["content"].endswith("Dana: Yes, bulletin 24-117."))
        self.assertEqual([m["id"] for m in call["messages"]], ["1", "2"], "message ids travel so they can be forgotten")

    def test_messages_mode_forgets_deleted_messages(self):
        from llmwiki.dlt import agilitas_mind

        client = FakeClient()

        @dlt.resource(name="messages", primary_key="id", write_disposition="merge", columns={"_deleted": {"data_type": "bool", "hard_delete": True}})
        def messages():
            yield [{"id": "m7", "_deleted": True}, {"id": "m8", "channel": "C1", "user": "Asha", "text": "New plan.", "ts": "2026-11-03T10:00:00Z", "_deleted": False}]

        with tempfile.TemporaryDirectory() as pipes:
            dlt.pipeline("agilitas_forget", destination=agilitas_mind(connector="slack", mode="messages", client=client), pipelines_dir=pipes).run(messages())
        self.assertEqual(client.forgotten, [{"ids": ["m7"], "user_id": "", "run_id": "slack"}])
        self.assertEqual([m["id"] for m in client.adds[0]["messages"]], ["m8"])

    def test_snapshot_stamps_every_record_then_finishes_each_table(self):
        from llmwiki.dlt import sync_snapshot

        client = FakeClient()

        @dlt.resource(name="Policies", primary_key="id", write_disposition="merge")
        def policies():
            yield [{"id": "p1", "title": "Leave", "content": "25 days."}, {"id": "p2", "title": "Travel", "content": "Economy."}]

        with tempfile.TemporaryDirectory() as pipes:
            finished = sync_snapshot(policies(), connector="hr", client=client, pipelines_dir=pipes)
        run_ids = {s["run_id"] for s in client.syncs}
        self.assertEqual(len(run_ids), 1)
        run_id = run_ids.pop()
        self.assertTrue(run_id and run_id.startswith("run_"))
        self.assertEqual(client.finished, [{"connector": "hr", "table": "policies", "run_id": run_id, "allow_empty": False}])
        self.assertIn("policies", finished)


if __name__ == "__main__":
    unittest.main()


class RecordsTests(unittest.TestCase):
    def test_rows_keep_their_columns_and_id(self):
        from llmwiki.dlt import record_id_column, table_relations, to_records

        table = {
            "name": "orders",
            "columns": {"order_no": {"primary_key": True}, "_deleted": {"data_type": "bool", "hard_delete": True}},
            "references": [
                {"columns": ["customer_id"], "referenced_table": "Customers", "referenced_columns": ["id"], "label": "placed_by"},
                {"columns": ["a", "b"], "referenced_table": "pairs", "referenced_columns": ["a", "b"]},
            ],
        }
        upserts, deletes = to_records(
            [
                {"order_no": 7, "amount": 12.5, "placed": datetime(2026, 11, 1, tzinfo=timezone.utc), "customer_id": "c1", "_dlt_id": "x", "_deleted": False},
                {"order_no": 8, "_deleted": True},
            ],
            table,
        )
        self.assertEqual(deletes, ["8"])
        self.assertEqual(upserts, [{"order_no": 7, "amount": 12.5, "placed": "2026-11-01T00:00:00+00:00", "customer_id": "c1"}])
        self.assertEqual(record_id_column(table), "order_no", "a single key column is the id")
        compound = {"name": "lines", "columns": {"order_no": {"primary_key": True}, "line": {"primary_key": True}}}
        self.assertEqual(record_id_column(compound), "_record_id")
        self.assertEqual(to_records([{"order_no": 7, "line": 2, "sku": "x"}], compound)[0], [{"order_no": 7, "line": 2, "sku": "x", "_record_id": "7:2"}])
        self.assertEqual(
            table_relations(table),
            [{"table": "customers", "column": "customer_id", "predicate": "placed_by"}, {"table": "pairs", "columns": ["a", "b"]}],
        )

    @unittest.skipUnless(HAS_DLT, "dlt not installed")
    def test_records_mode_sends_tables_with_their_foreign_keys(self):
        from llmwiki.dlt import agilitas_mind

        client = FakeClient()

        @dlt.resource(name="customers", primary_key="id", write_disposition="merge")
        def customers():
            yield [{"id": "c1", "name": "Acme", "plan": "pro"}]

        @dlt.resource(
            name="orders",
            primary_key="id",
            write_disposition="merge",
            references=[{"columns": ["customer_id"], "referenced_table": "customers", "referenced_columns": ["id"]}],
        )
        def orders():
            yield [{"id": 1, "title": "Order 1", "customer_id": "c1"}]

        destination = agilitas_mind(
            connector="crm",
            client=client,
            mode="records",
            records={
                "orders": {"entity_type": "purchase", "value_columns": ["status"], "relations": [{"column": "rep_id", "table": "reps"}]},
                "customers": {"entity_type": "client"},
            },
        )
        with tempfile.TemporaryDirectory() as pipes:
            dlt.pipeline("records_test", destination=destination, pipelines_dir=pipes).run([customers(), orders()])
        by_table = {r["table"]: r for r in client.records}
        self.assertEqual(set(by_table), {"customers", "orders"})
        self.assertEqual(by_table["customers"]["id_column"], "id")
        self.assertEqual(by_table["customers"]["relations"], [])
        orders_sent = by_table["orders"]
        self.assertEqual(orders_sent["entity_type"], "purchase")
        self.assertEqual(orders_sent["value_columns"], ["status"])
        self.assertEqual(orders_sent["id_column"], "id")
        self.assertEqual(
            sorted(r["column"] for r in orders_sent["relations"]),
            ["customer_id", "rep_id"],
            "foreign keys from dlt's schema plus the ones given",
        )
        by_column = {r["column"]: r for r in orders_sent["relations"]}
        self.assertEqual(by_column["customer_id"].get("entity_type"), "client", "a linked row takes its table's mapped type")
        self.assertIsNone(by_column["rep_id"].get("entity_type"), "an unmapped table keeps the server's default")


class ConnectorWorkerTests(unittest.TestCase):
    def test_env_references_and_folder_roots(self):
        from llmwiki.connector_worker import allowed_roots, check_folder, resolve_env

        os.environ["AGILITAS_TEST_TOKEN"] = "s3cret"
        try:
            resolved = resolve_env({"auth": {"token": "env:AGILITAS_TEST_TOKEN"}, "list": ["env:AGILITAS_TEST_TOKEN", 3]})
            self.assertEqual(resolved, {"auth": {"token": "s3cret"}, "list": ["s3cret", 3]})
        finally:
            del os.environ["AGILITAS_TEST_TOKEN"]
        with self.assertRaises(KeyError):
            resolve_env("env:AGILITAS_MISSING_VAR")
        with tempfile.TemporaryDirectory() as allowed, tempfile.TemporaryDirectory() as other:
            roots = allowed_roots(allowed)
            os.makedirs(os.path.join(allowed, "team"))
            self.assertEqual(check_folder(os.path.join(allowed, "team"), roots).name, "team")
            with self.assertRaises(PermissionError):
                check_folder(other, roots)
            with self.assertRaises(PermissionError):
                check_folder(os.path.join(allowed, "..", os.path.basename(other)), roots)
            with self.assertRaises(PermissionError):
                check_folder(allowed, allowed_roots(""))

    def test_postgres_urls_are_spelled_for_sqlalchemy(self):
        from llmwiki.connector_worker import sqlalchemy_url

        self.assertEqual(sqlalchemy_url("postgres://u:p@h:5432/db"), "postgresql://u:p@h:5432/db")
        self.assertEqual(sqlalchemy_url("postgresql+psycopg2://u@h/db"), "postgresql+psycopg2://u@h/db")
        self.assertEqual(sqlalchemy_url("sqlite:///x.db"), "sqlite:///x.db")

    def test_unknown_kinds_are_refused(self):
        from llmwiki.connector_worker import build_source

        with self.assertRaises(ValueError):
            build_source({"kind": "notion", "config": {}}, [])

    @unittest.skipUnless(HAS_DLT, "dlt is not installed")
    @unittest.skipUnless(HAS_DLT, "dlt not installed")
    def test_sql_connector_loads_tables_as_a_snapshot(self):
        import sqlite3
        from pathlib import Path

        from llmwiki.connector_worker import run_connector

        client = FakeClient()
        with tempfile.TemporaryDirectory() as tmp, tempfile.TemporaryDirectory() as state:
            db = os.path.join(tmp, "shop.db")
            con = sqlite3.connect(db)
            con.executescript(
                "CREATE TABLE customers (id TEXT PRIMARY KEY, name TEXT);"
                "CREATE TABLE orders (id INTEGER PRIMARY KEY, title TEXT, customer_id TEXT REFERENCES customers(id));"
                "CREATE TABLE audit (id INTEGER PRIMARY KEY, note TEXT);"
                "INSERT INTO customers VALUES ('c1', 'Acme'); INSERT INTO orders VALUES (1, 'Order 1', 'c1'); INSERT INTO audit VALUES (1, 'x');"
            )
            con.commit()
            con.close()
            os.environ["TEST_SHOP_DB"] = f"sqlite:///{db}"
            connector = {"id": "con_sql", "name": "Shop", "kind": "sql_database", "connector": "shop", "mode": "records",
                         "config": {"connection": "env:TEST_SHOP_DB", "tables": ["customers", "orders"]}, "projectPath": "/p", "ownerId": "usr_1"}
            run_connector(connector, server="http://x", token="t", state_root=Path(state), roots=[], client=client)
        sent = {r["table"]: r for r in client.records}
        self.assertEqual(set(sent), {"customers", "orders"}, "only the listed tables")
        self.assertEqual([r["column"] for r in sent["orders"]["relations"]], ["customer_id"], "foreign keys from the database")
        run_ids = {r["run_id"] for r in client.records}
        self.assertEqual(len(run_ids), 1)
        self.assertEqual(sorted(f["table"] for f in client.finished), ["customers", "orders"], "each table finished as a snapshot")
        self.assertEqual({f["run_id"] for f in client.finished}, run_ids)

    def test_folder_connector_runs_as_its_owner(self):
        from llmwiki.connector_worker import run_connector

        client = FakeClient()
        with tempfile.TemporaryDirectory() as root, tempfile.TemporaryDirectory() as state:
            os.makedirs(os.path.join(root, "hr"))
            with open(os.path.join(root, "hr", "leave.md"), "w") as f:
                f.write("# Leave\n\n25 days a year.")
            connector = {"id": "con_1", "name": "Handbook", "kind": "folder", "connector": "handbook", "mode": "documents",
                         "config": {"path": root}, "projectPath": "/p", "ownerId": "usr_1"}
            totals = run_connector(connector, server="http://x", token="t", state_root=__import__("pathlib").Path(state), roots=[__import__("pathlib").Path(root).resolve()], client=client)
            self.assertEqual(totals["added"], 1)
            sync = client.syncs[0]
            self.assertEqual((sync["connector"], sync["table"]), ("handbook", "files"))
            self.assertEqual((sync["upserts"][0]["id"], sync["upserts"][0]["folder"]), ("hr/leave.md", "hr"))
            again = run_connector(connector, server="http://x", token="t", state_root=__import__("pathlib").Path(state), roots=[__import__("pathlib").Path(root).resolve()], client=client)
            self.assertEqual(again["added"], 0)
            self.assertEqual(len(client.syncs), 1, "state is kept between runs: nothing new, nothing sent")
