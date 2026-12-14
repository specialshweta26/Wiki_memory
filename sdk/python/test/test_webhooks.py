import json
import unittest

from llmwiki import LlmWikiError, verify_webhook, webhook_signature


class WebhookSignatureTests(unittest.TestCase):
    body = json.dumps({"type": "memory.changes", "events": [{"type": "memory.added", "userId": "alice"}]}).encode()

    def test_valid_delivery(self):
        sig = webhook_signature("whsec_x", 1000, self.body)
        self.assertEqual(verify_webhook("whsec_x", self.body, sig, now=1010)["events"][0]["userId"], "alice")

    def test_matches_server_format(self):
        # Same framing as the server (src-tauri/src/server/webhooks.rs): HMAC-SHA256 of "<t>.<body>".
        import hashlib
        import hmac

        mac = hmac.new(b"Jefe", b"0.what do ya want for nothing?", hashlib.sha256).hexdigest()
        self.assertEqual(webhook_signature("Jefe", 0, b"what do ya want for nothing?"), f"t=0,v1={mac}")

    def test_rejects_tampering_wrong_secret_old_and_malformed(self):
        sig = webhook_signature("whsec_x", 1000, self.body)
        with self.assertRaises(LlmWikiError):
            verify_webhook("whsec_x", self.body + b" ", sig, now=1000)
        with self.assertRaises(LlmWikiError):
            verify_webhook("whsec_other", self.body, sig, now=1000)
        with self.assertRaises(LlmWikiError):
            verify_webhook("whsec_x", self.body, sig, now=1000 + 301)
        with self.assertRaises(LlmWikiError):
            verify_webhook("whsec_x", self.body, "nonsense", now=1000)


if __name__ == "__main__":
    unittest.main()
