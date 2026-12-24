import contextlib
import io
import json
import tempfile
import unittest
from pathlib import Path

import tool_token_analysis as analysis


class JsonlSessionTests(unittest.TestCase):
    def write_session(self, directory, name, records):
        path = Path(directory) / name
        path.write_text("\n".join(json.dumps(record) for record in records) + "\n", encoding="utf-8")
        return path

    def test_reads_current_messages_latest_meta_and_batch_state(self):
        records = [
            {"t": "header", "v": 3},
            {"t": "msg", "d": {"role": "assistant", "content": [
                {"type": "tool_use", "id": "b1", "name": "batch", "input": {"tool_calls": []}},
            ]}},
            {"t": "sub_msg", "sub": "child", "d": {"content": [
                {"type": "tool_result", "tool_use_id": "b1", "content": "wrong"},
            ]}},
            {"t": "msg", "d": {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "b1", "content": "result text"},
            ]}},
            {"t": "out", "id": "b1", "d": {"Plain": {"text": "result", "state": {
                "children": [{"tool": "read", "output": "contents"}],
            }}}},
            {"t": "meta", "token_usage": {"input_tokens": 1}},
            {"t": "meta", "token_usage": {"input_tokens": 9}},
        ]
        with tempfile.TemporaryDirectory() as directory:
            path = self.write_session(directory, "session.jsonl", records)
            session = analysis.load_session(path)
        calls = analysis.extract_tool_calls(session)
        self.assertEqual(len(calls), 1)
        self.assertEqual(calls[0]["name"], "batch")
        self.assertEqual(calls[0]["output_chars"], len("result text"))
        self.assertEqual(session["token_usage"]["input_tokens"], 9)
        children = analysis.extract_batch_subtool_calls(session)
        self.assertEqual([(child["name"], child["output_chars"]) for child in children], [("read", 8)])

    def test_report_does_not_expose_tool_input(self):
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            analysis.print_top_expensive_calls([{
                "name": "bash",
                "input": {"command": "private-command-marker"},
                "input_tokens_est": 5,
                "output_tokens_est": 10,
                "output_chars": 40,
            }])
        self.assertNotIn("private-command-marker", output.getvalue())

    def test_load_reports_corruption_and_rejects_future_format(self):
        with tempfile.TemporaryDirectory() as directory:
            path = self.write_session(directory, "good.jsonl", [{"t": "header", "v": 2}])
            with path.open("a", encoding="utf-8") as target:
                target.write("{broken\n")
            self.write_session(directory, "future.jsonl", [{"t": "header", "v": 999}])
            self.write_session(directory, "no-header.jsonl", [{"t": "msg", "d": {}}])
            diagnostics = io.StringIO()
            with contextlib.redirect_stderr(diagnostics):
                sessions = analysis.load_sessions(Path(directory))
            self.assertEqual(len(sessions), 1)
            self.assertIn("skipped invalid JSON", diagnostics.getvalue())
            self.assertIn("unsupported log version", diagnostics.getvalue())
            self.assertIn("missing supported header", diagnostics.getvalue())


if __name__ == "__main__":
    unittest.main()
