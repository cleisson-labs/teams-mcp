import contextlib
import importlib.util
import io
import json
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parents[1] / "scripts/smoke-clients.py"
SPEC = importlib.util.spec_from_file_location("smoke_clients", SCRIPT)
MODULE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(MODULE)


class SmokeClientReportingTests(unittest.TestCase):
    def test_authentication_errors_print_only_the_error_code(self):
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            MODULE.report("codex", "browser", "teams_status", {
                "success": False,
                "error": {
                    "code": "AUTH_REQUIRED",
                    "message": "synthetic private diagnostic",
                    "recovery": {"account": "person@example.test"},
                },
            })
        result = json.loads(output.getvalue())
        self.assertEqual(result["error"], {"code": "AUTH_REQUIRED"})
        self.assertNotIn("private diagnostic", output.getvalue())
        self.assertNotIn("person@example.test", output.getvalue())

    def test_antigravity_stream_events_extract_eager_lazy_and_error_tool_results(self):
        payload = {"success": False, "error": {"code": "AUTH_SETUP_REQUIRED"}}
        eager = {
            "event": "step_update",
            "step_update": {
                "step_type": "tool",
                "state": "DONE",
                "tool_name": "mcp_teams_rust_teams_status",
                "tool_info": {
                    "name": "mcp_teams_rust_teams_status",
                    "output": json.dumps(payload),
                },
            },
        }
        lazy = {
            "event": "step_update",
            "step_update": {
                "step_type": "tool",
                "state": "DONE",
                "tool_name": "call_mcp_tool",
                "tool_info": {
                    "name": "call_mcp_tool",
                    "parameters": {"ServerName": "teams_rust", "ToolName": "teams_search"},
                    "output": json.dumps([{"type": "text", "text": json.dumps({"success": True, "returned": 0})}]),
                },
            },
        }
        error_event = {
            "event": "step_update",
            "step_update": {
                "step_type": "tool",
                "state": "ERROR",
                "tool_name": "mcp_teams_rust_teams_status",
                "tool_info": {
                    "name": "mcp_teams_rust_teams_status",
                    "error": {"type": "TOOL_ERROR", "message": json.dumps(payload)},
                },
            },
        }
        unrelated = {
            "event": "step_update",
            "step_update": {
                "step_type": "tool",
                "state": "DONE",
                "tool_name": "call_mcp_tool",
                "tool_info": {
                    "name": "call_mcp_tool",
                    "parameters": {"ServerName": "other", "ToolName": "teams_status"},
                    "output": json.dumps({"success": True}),
                },
            },
        }
        self.assertEqual(list(MODULE.antigravity_tool_results(eager)), [("teams_status", payload)])
        self.assertEqual(
            list(MODULE.antigravity_tool_results(lazy)),
            [("teams_search", {"success": True, "returned": 0})],
        )
        self.assertEqual(
            list(MODULE.antigravity_tool_results(error_event)),
            [("teams_status", payload)],
        )
        self.assertEqual(list(MODULE.antigravity_tool_results(unrelated)), [])

    def test_antigravity_example_configs_match_mcp_config_schema(self):
        examples = SCRIPT.parents[1] / "examples"
        expected = {
            "antigravity.json": [],
            "antigravity-browser.json": ["--auth-source", "browser"],
            "antigravity-headless.json": ["--auth-source", "headless"],
            "antigravity-app.json": ["--auth-source", "app"],
        }
        for name, args in expected.items():
            with self.subTest(name=name):
                data = json.loads((examples / name).read_text(encoding="utf-8"))
                server = data["mcpServers"]["teams_rust"]
                self.assertEqual(server["args"], args)
                self.assertEqual(server["timeoutSeconds"], 90)
                self.assertNotIn("type", server)


if __name__ == "__main__":
    unittest.main()
