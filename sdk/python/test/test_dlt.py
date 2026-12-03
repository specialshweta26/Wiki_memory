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

    def sync_documents(self, connector, *, table, upserts, deletes, project_id=None):
        self.syncs.append({"connector": connector, "table": table, "upserts": upserts, "deletes": deletes})
        return {"ok": True, "summary": {"added": len(upserts), "deleted": len(deletes)}}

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


if __name__ == "__main__":
    unittest.main()
