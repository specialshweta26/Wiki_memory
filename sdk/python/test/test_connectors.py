import os
import sqlite3
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))

from llmwiki import connectors as kinds  # noqa: E402
from llmwiki.connectors import Context, Field, register_connector  # noqa: E402

try:
    import sqlalchemy  # noqa: F401
    import dlt  # noqa: F401

    HAS_SQL = True
except ImportError:
    HAS_SQL = False


class CatalogTest(unittest.TestCase):
    def test_built_in_kinds_describe_their_forms(self):
        catalog = {k["id"]: k for k in kinds.catalog()}
        self.assertTrue({"folder", "sql_database", "rest_api", "github"} <= set(catalog))
        sql = catalog["sql_database"]
        self.assertEqual(sql["defaultMode"], "records")
        fields = {f["name"]: f for f in sql["fields"]}
        self.assertEqual(fields["password"]["type"], "secret")
        self.assertEqual(fields["host"]["showIf"], {"field": "engine", "values": ["postgres", "mysql", "mssql", "oracle", "redshift", "databricks"]})
        self.assertIn({"value": "sqlite", "label": "SQLite file"}, fields["engine"]["options"])
        self.assertEqual(set(sql["probes"]), {"browse", "discover", "test"}, "every kind can browse")

    def test_developers_register_their_own_kinds(self):
        @register_connector(id="test_crm", label="Test CRM", category="CRM", default_mode="records",
                            fields=[Field("token", "Token", type="secret", required=True), Field("objects", type="multiselect", options=["a", "b"])])
        def crm(values, ctx):
            return ("source", values)

        @crm.probe("test")
        def _(values, ctx):
            return {"message": f"token {len(values['token'])} chars"}

        spec = next(k for k in kinds.catalog() if k["id"] == "test_crm")
        self.assertEqual(spec["fields"][1]["label"], "Objects")
        self.assertEqual(kinds.run_probe("test_crm", "test", {}, {"token": "abcd"}, Context()), {"message": "token 4 chars"})
        os.environ["TEST_CRM_TOKEN"] = "xyz"
        self.assertEqual(kinds.build_source("test_crm", {"token": "env:TEST_CRM_TOKEN"}, {}, Context()), ("source", {"token": "xyz"}))
        with self.assertRaises(ValueError):
            kinds.run_probe("test_crm", "discover", {}, {}, Context())
        with self.assertRaises(ValueError):
            register_connector(id="bad id", label="x")
        with self.assertRaises(ValueError):
            register_connector(id="bad_field", label="x", fields=[Field("f", type="colour")])(lambda v, c: None)

    def test_plugins_load_from_the_environment(self):
        with tempfile.TemporaryDirectory() as tmp:
            Path(tmp, "my_kinds.py").write_text(
                "from llmwiki.connectors import register_connector\n"
                "@register_connector(id='plugin_kind', label='Plugin')\n"
                "def build(values, ctx):\n    return None\n"
            )
            sys.path.insert(0, tmp)
            try:
                self.assertEqual(kinds.load_plugins("my_kinds"), ["my_kinds"])
                self.assertIn("plugin_kind", {k["id"] for k in kinds.catalog()})
                self.assertEqual(kinds.load_plugins("my_kinds"), [], "once")
            finally:
                sys.path.remove(tmp)


class FormTest(unittest.TestCase):
    def test_sql_urls_come_from_the_form(self):
        ctx = Context()
        url = kinds.sql_url({"engine": "postgres", "host": "db", "database": "shop", "user": "me", "password": "p@ss:w/rd"}, ctx)
        self.assertEqual(url, "postgresql://me:p%40ss%3Aw%2Frd@db:5432/shop")
        self.assertEqual(kinds.sql_url({"engine": "mysql", "host": "db", "database": "s", "port": 3307}, ctx), "mysql+pymysql://db:3307/s")
        self.assertEqual(kinds.sql_url({"engine": "url", "url": "postgres://u:p@h/db"}, ctx), "postgresql://u:p@h/db")
        self.assertEqual(kinds.sql_url({"connection": "postgres://u@h/db", "engine": "postgres"}, ctx), "postgresql://u@h/db", "older connectors")
        with self.assertRaises(PermissionError):
            kinds.sql_url({"engine": "sqlite", "file": "/etc/passwd"}, ctx)

    def test_rest_form_becomes_a_dlt_config(self):
        config = kinds.rest_config({"base_url": "https://api.x/v1", "auth": "api_key", "token": "k", "endpoints": ["issues?state=all", "users"], "data_selector": "data"})
        self.assertEqual(config["client"]["base_url"], "https://api.x/v1/")
        self.assertEqual(config["client"]["auth"], {"type": "api_key", "name": "X-API-Key", "api_key": "k", "location": "header"})
        self.assertEqual([r["name"] for r in config["resources"]], ["issues", "users"])
        self.assertEqual(config["resources"][0]["endpoint"], {"path": "issues", "params": {"state": "all"}, "data_selector": "data"})
        self.assertEqual(kinds.rest_config({"raw_config": {"client": {}, "resources": []}}), {"client": {}, "resources": []})
        with self.assertRaises(ValueError):
            kinds.rest_config({"base_url": "https://api.x", "endpoints": []})
        gh = kinds.github_config({"repo": "https://github.com/acme/app", "resources": ["issues", "releases"]})
        self.assertEqual(gh["client"]["base_url"], "https://api.github.com/repos/acme/app/")
        self.assertNotIn("auth", gh["client"])

    def test_mapping_reads_the_form(self):
        sql = kinds.get_kind("sql_database")
        mapping = kinds.mapping_for(sql, {"records": {"orders": {"name_column": "title", "value_columns": ["status"], "entity_type": ""}}})
        self.assertEqual(mapping, {"records": {"orders": {"name_column": "title", "value_columns": ["status"]}}})
        self.assertEqual(kinds.mapping_for(kinds.get_kind("github"), {}), {"title_column": "title", "url_column": "html_url"})

    def test_browse_stays_inside_the_roots(self):
        with tempfile.TemporaryDirectory() as root:
            os.makedirs(os.path.join(root, "notes", "team"))
            Path(root, "notes", "a.md").write_text("x")
            ctx = Context(roots=[Path(root).resolve()])
            top = kinds.run_probe("folder", "browse", {}, {}, ctx)
            self.assertEqual([f["path"] for f in top["folders"]], [str(Path(root).resolve())])
            notes = kinds.run_probe("folder", "browse", {"path": os.path.join(root, "notes"), "files": True}, {}, ctx)
            self.assertEqual([f["name"] for f in notes["folders"]], ["team"])
            self.assertEqual([f["name"] for f in notes["files"]], ["a.md"])
            self.assertEqual(notes["parent"], str(Path(root).resolve()))
            self.assertIn("1 file", kinds.run_probe("folder", "test", {"path": os.path.join(root, "notes")}, {}, ctx)["message"])
            with self.assertRaises(PermissionError):
                kinds.run_probe("folder", "browse", {"path": "/"}, {}, ctx)


@unittest.skipUnless(HAS_SQL, "sqlalchemy and dlt are not installed")
class SqlProbeTest(unittest.TestCase):
    def test_discover_lists_tables_keys_and_suggestions(self):
        with tempfile.TemporaryDirectory() as tmp:
            db = os.path.join(tmp, "shop.db")
            con = sqlite3.connect(db)
            con.executescript(
                "CREATE TABLE customers (id TEXT PRIMARY KEY, name TEXT, country TEXT);"
                "CREATE TABLE orders (id INTEGER PRIMARY KEY, title TEXT, status TEXT, customer_id TEXT REFERENCES customers(id));"
                + "".join(f"INSERT INTO customers VALUES ('c{i}', 'Customer {i}', '{['IT', 'DE'][i % 2]}');" for i in range(10))
                + "".join(f"INSERT INTO orders VALUES ({i}, 'Order {i}', '{['open', 'paid'][i % 2]}', 'c{i % 10}');" for i in range(20))
            )
            con.commit()
            con.close()
            ctx = Context(roots=[Path(tmp).resolve()])
            values = {"engine": "sqlite", "file": db}
            self.assertIn("2 tables", kinds.run_probe("sql_database", "test", values, {}, ctx)["message"])
            found = {t["name"]: t for t in kinds.run_probe("sql_database", "discover", values, {}, ctx)["tables"]}
            self.assertEqual(found["orders"]["rows"], 20)
            self.assertEqual(found["orders"]["foreignKeys"], [{"columns": ["customer_id"], "table": "customers", "refColumns": ["id"]}])
            self.assertEqual(found["customers"]["suggest"], {"nameColumn": "name", "valueColumns": ["country"]})
            self.assertEqual(found["orders"]["suggest"], {"nameColumn": "title", "valueColumns": ["status"]})
            with self.assertRaises(Exception):
                kinds.run_probe("sql_database", "test", {"engine": "url", "url": f"sqlite:///{tmp}/missing/x.db"}, {}, ctx)

    def test_runner_answers_probes_without_raising(self):
        from llmwiki.connector_worker import answer_probe

        bad = answer_probe({"kind": "sql_database", "action": "test", "config": {"engine": "postgres", "host": "127.0.0.1", "port": 1, "database": "x"}}, [], Path("."))
        self.assertFalse(bad["ok"])
        self.assertTrue(bad["error"])
        unknown = answer_probe({"kind": "nope", "action": "test"}, [], Path("."))
        self.assertEqual(unknown, {"ok": False, "error": "unknown connector kind: nope"})


if __name__ == "__main__":
    unittest.main()


class MoreSourcesTest(unittest.TestCase):
    def test_warehouse_urls(self):
        ctx = Context()
        self.assertEqual(kinds.sql_url({"engine": "oracle", "host": "db", "database": "ORCL", "user": "u", "password": "p"}, ctx), "oracle+oracledb://u:p@db:1521/?service_name=ORCL")
        self.assertEqual(kinds.sql_url({"engine": "redshift", "host": "rs", "database": "dw", "user": "u", "password": "p"}, ctx), "postgresql://u:p@rs:5439/dw?sslmode=require")
        self.assertEqual(
            kinds.sql_url({"engine": "snowflake", "account": "xy1", "user": "u", "password": "p", "database": "DB", "schema": "PUBLIC", "warehouse": "WH"}, ctx),
            "snowflake://u:p@xy1/DB/PUBLIC?warehouse=WH",
        )
        self.assertEqual(kinds.sql_url({"engine": "bigquery", "project": "proj", "dataset": "sales"}, ctx), "bigquery://proj/sales")
        self.assertEqual(kinds.sql_url({"engine": "databricks", "host": "adb.net", "http_path": "/sql/1", "token": "t", "schema": "gold"}, ctx), "databricks://token:t@adb.net?http_path=%2Fsql%2F1&schema=gold")
        with tempfile.TemporaryDirectory() as tmp:
            self.assertEqual(kinds.sql_url({"engine": "duckdb", "file": os.path.join(tmp, "x.duckdb")}, Context(roots=[Path(tmp).resolve()])), f"duckdb:///{Path(tmp).resolve()}/x.duckdb")

    def test_documents_reveal_fields_and_links(self):
        docs = [{"_id": "1", "title": "Order 1", "customer_id": "c1", "amount": 10, "email": "a@b.c"}, {"_id": "2", "title": "Order 2", "customer_id": "c2", "amount": 12.5, "note": None}]
        shape = kinds.infer_documents("orders", docs, ["orders", "customers", "stores"])
        self.assertEqual({c["name"]: c["type"] for c in shape["columns"]}["amount"], "float|int")
        self.assertEqual(shape["foreignKeys"], [{"columns": ["customer_id"], "table": "customers", "refColumns": ["_id"], "inferred": True}])
        self.assertNotIn("email", shape["samples"], "personal values are not sampled")
        self.assertEqual(shape["samples"]["title"], ["Order 1", "Order 2"])
        self.assertTrue(kinds.looks_personal("customer_email"))
        self.assertIn("mongodb", {k["id"] for k in kinds.catalog()})


class SingleFileTest(unittest.TestCase):
    def test_a_folder_connector_takes_one_file(self):
        with tempfile.TemporaryDirectory() as root:
            Path(root, "a.md").write_text("# A")
            Path(root, "b.md").write_text("# B")
            ctx = Context(roots=[Path(root).resolve()])
            self.assertEqual(kinds.run_probe("folder", "test", {"path": os.path.join(root, "a.md")}, {}, ctx)["message"], "1 file to sync: a.md")
            with self.assertRaises(ValueError):
                Path(root, "x.pdf").write_text("x")
                kinds.run_probe("folder", "test", {"path": os.path.join(root, "x.pdf")}, {}, ctx)
            if HAS_SQL:
                rows = list(kinds.build_source("folder", {"path": os.path.join(root, "a.md")}, {}, ctx))
                self.assertEqual([r["id"] for r in rows], ["a.md"])


class NameGuessTest(unittest.TestCase):
    def test_rows_are_named_by_name_columns_not_codes(self):
        self.assertEqual(kinds.guess_name_column(["email", "cust_nm", "loy_tier", "cty"]), "cust_nm")
        self.assertIsNone(kinds.guess_name_column(["ord_sts"]), "a status is not a name: use the ID")
        self.assertEqual(kinds.guess_name_column(["code", "title"]), "title")
        self.assertEqual(kinds.guess_name_column(["prd_name", "brnd"]), "prd_name")


class WorkerSideLoopTests(unittest.TestCase):
    def test_check_ins_and_probes_go_on_during_a_long_sync(self):
        import threading
        import time
        from pathlib import Path
        from unittest import mock

        from llmwiki import connector_worker as worker

        calls: list[str] = []
        probes = [{"id": "p1", "kind": "nope", "action": "test", "config": {}, "secrets": {}}]
        lock = threading.Lock()

        def fake_post(server, token, path, body):
            with lock:
                calls.append(path)
                if path.endswith("/probes/claim"):
                    return {"probe": probes.pop()} if probes else {}
            return {}

        with mock.patch.object(worker, "_post", fake_post), mock.patch.object(worker, "parent_alive", lambda: True):
            side = worker.SideLoop("http://x", "t", "w", [], Path("."), hello_every=0.05, probe_poll=0.01)
            side.start()
            self.assertTrue(side.checked_in.wait(2))
            time.sleep(0.4)  # the main thread is "syncing" all this time
            side.stop()
            side.join(2)
        hellos = [c for c in calls if c.endswith("/hello")]
        self.assertGreaterEqual(len(hellos), 3, "check-ins stopped")
        self.assertIn("/api/v1/worker/connectors/probes/p1/finish", calls, "a probe waited for the sync")

    def test_databricks_needs_a_schema(self):
        from llmwiki.connectors import sql_url, Context

        values = {"engine": "databricks", "host": "h", "http_path": "/sql/1.0/warehouses/a", "token": "t", "catalog": "c"}
        with self.assertRaisesRegex(ValueError, "schema"):
            sql_url(values, Context(roots=[], state_dir=Path(".")))
        self.assertIn("schema=gold", sql_url({**values, "schema": "gold"}, Context(roots=[], state_dir=Path("."))))
