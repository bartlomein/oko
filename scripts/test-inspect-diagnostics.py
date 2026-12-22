#!/usr/bin/env python3
"""Synthetic capture tests; no servers, repository scans, or real code inputs."""

import contextlib
import copy
import importlib.util
import io
import json
import pathlib
import sys
import tempfile
import unittest


SPEC = importlib.util.spec_from_file_location("inspect_diagnostics", pathlib.Path(__file__).with_name("inspect-diagnostics.py"))
INSPECT = importlib.util.module_from_spec(SPEC)
sys.dont_write_bytecode = True
SPEC.loader.exec_module(INSPECT)


def event(sequence, stage, data=None, span="trace-1", parent=None, trace="trace-1"):
    return {"schema": 1, "session": "session-1", "sequence": sequence,
            "time": "2026-11-26T12:00:00.000000Z", "trace": trace,
            "span": span, "parentSpan": parent, "stage": stage, "data": data or {}}


def control(stage, data=None):
    return event(None, stage, data, span=None, trace=None)


def basic_events():
    # Receipt's synchronous span ends before asynchronous work and its return.
    return [
        event(1, "mcp.received.begin", {"input": {"question": "DO_NOT_PRINT_QUERY", "intent": "implementation"}}),
        event(2, "mcp.received.end", {"durationMs": 0.1}),
        event(3, "mcp.return", {"response": {"success": True, "bytes": 432,
                                               "result": {"content": "DO_NOT_PRINT_SOURCE"}}}),
    ]


def full_events():
    events = basic_events()[:2]
    events.extend([
        event(3, "search.begin", {"input": {"question": "DO_NOT_PRINT_QUERY"}}, "search-1", "trace-1"),
        event(4, "ranking.begin", {"candidates": [{"text": "DO_NOT_PRINT_SOURCE"}, {}], "phase": "normal", "intent": "implementation"}, "rank-1", "search-1"),
        event(5, "ranking.policy", {"name": "lupa"}, "rank-1", "search-1"),
        event(6, "ranking.outcome", {"success": True, "ranking": {"judged": [["a", 0.8], ["b", 0.2]], "results": [{"text": "DO_NOT_PRINT_SOURCE"}], "omittedCount": 0}}, "rank-1", "search-1"),
        event(7, "ranking.end", {}, "rank-1", "search-1"),
        event(8, "context.fit.begin", {"limitBytes": 9500, "grow": True, "refill": "BeforeGrowing", "packet": {"results": [{}, {}]}}, "fit-1", "search-1"),
        event(9, "context.stubbed", {"stubbed": 1}, "fit-1", "search-1"),
        event(10, "context.fit_iteration", {"responseBytes": 10000}, "fit-1", "search-1"),
        event(11, "context.fit_reduced", {"packet": {"results": [{}]}}, "fit-1", "search-1"),
        event(12, "context.grow_after", {"grownLines": 7}, "fit-1", "search-1"),
        event(13, "context.refill_after", {"pieces": 1}, "fit-1", "search-1"),
        event(14, "context.final", {"packet": {"results": [{}, {}], "dropped": []}, "response": {"bytes": 9000}}, "fit-1", "search-1"),
        event(15, "context.fit.end", {}, "fit-1", "search-1"),
        event(16, "search.outcome", {"success": True, "bytes": 9000}, "search-1", "trace-1"),
        event(17, "search.end", {}, "search-1", "trace-1"),
        event(18, "mcp.return", {"response": {"success": True, "bytes": 9000}, "elapsedMs": 13}),
    ])
    return events


class InspectorTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.root = pathlib.Path(self.temp.name)
        self.path = self.root / "events.jsonl"

    def tearDown(self):
        self.temp.cleanup()

    def write(self, events, *, checkpoint=True, counter_overrides=None, marked_incomplete=False, path=None):
        events = copy.deepcopy(events)
        records = [control("capture.start", {"maxBytes": 134217728})] + events
        if checkpoint:
            sequences = [record["sequence"] for record in events if record["sequence"] is not None]
            counters = dict.fromkeys(INSPECT.COUNTERS, 0)
            counters.update(attempted=max(sequences, default=0), queued=len(sequences))
            counters.update(counter_overrides or {})
            records.append(control("capture.checkpoint", {"incomplete": marked_incomplete, "counters": counters}))
        raw = bytearray()
        for index, record in enumerate(records):
            if record["stage"] == "capture.checkpoint":
                record["data"].update(writtenEvents=index, writtenBytesBeforeCheckpoint=len(raw))
            raw.extend((json.dumps(record, separators=(",", ":")) + "\n").encode())
        target = path or self.path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes(raw)
        return target

    def inspect(self, events=None, **options):
        return INSPECT.inspect_file(self.write(basic_events() if events is None else events, **options))

    def test_complete_counts_policy_and_does_not_print_code_or_query(self):
        result = self.inspect(full_events())
        self.assertEqual(result["status"], "complete")
        trace = result["traces"][0]
        self.assertEqual(trace["backends"], ["lupa"])
        self.assertEqual(trace["mcpReturnCount"], 1)
        self.assertTrue(trace["complete"])
        self.assertEqual(trace["rankings"][0]["candidateCount"], 2)
        self.assertEqual(trace["rankings"][0]["judgedCount"], 2)
        self.assertEqual(trace["rankings"][0]["selectedCount"], 1)
        context = trace["contexts"][0]
        self.assertEqual([context[key] for key in ["shrinkSteps", "grownLines", "refilledPieces", "stubbed", "finalResponseBytes"]], [1, 7, 1, 1, 9000])
        self.assertFalse(trace["responses"][-1]["clientConsumptionKnown"])
        self.assertNotIn("DO_NOT_PRINT", json.dumps(result))

    def test_receipt_end_is_not_a_return_even_with_final_checkpoint(self):
        result = self.inspect(basic_events()[:2])
        self.assertEqual(result["status"], "incomplete")
        self.assertEqual(result["openSpans"], [])
        self.assertEqual(result["traces"][0]["unreturnedRequestSpans"], ["trace-1"])
        self.assertIn("mcp_requests_without_return", result["incomplete"]["counts"])

    def test_open_worker_span_remains_incomplete_after_return(self):
        records = basic_events()[:2] + [event(3, "search.begin", {}, "search-1", "trace-1")]
        returned = basic_events()[2]
        returned["sequence"] = 4
        result = self.inspect(records + [returned])
        self.assertEqual(result["status"], "incomplete")
        self.assertEqual(result["openSpans"], ["search-1"])

    def test_loss_detail_and_sequence_gap_are_reported(self):
        records = basic_events()
        records[-1]["sequence"] = 4
        records.append(control("capture.loss", {
            "incomplete": True, "events": [{"sequence": 3, "trace": "trace-1", "stage": "search.begin"}],
            "counters": {**dict.fromkeys(INSPECT.COUNTERS, 0), "attempted": 4, "queued": 3, "oversized": 1},
        }))
        result = self.inspect(records, counter_overrides={"oversized": 1}, marked_incomplete=True)
        self.assertEqual(result["status"], "incomplete")
        self.assertEqual(result["missingSequenceRanges"], [[3, 3]])
        self.assertEqual(result["missingSequencesWithoutDetails"], 0)
        self.assertEqual(result["traces"][0]["knownLostEvents"], 1)
        self.assertFalse(result["traces"][0]["complete"])

    def test_concurrent_event_file_order_need_not_match_sequence_order(self):
        records = full_events()
        records[4], records[5] = records[5], records[4]
        result = self.inspect(records)
        self.assertEqual(result["status"], "complete")

    def test_duplicate_sequence_is_invalid(self):
        records = basic_events()
        records[-1]["sequence"] = 2
        result = self.inspect(records)
        self.assertEqual(result["status"], "invalid")
        self.assertIn("duplicate_attempted_sequence", result["invalid"]["counts"])

    def test_malformed_terminated_json_is_invalid(self):
        self.write(basic_events())
        with self.path.open("ab") as stream:
            stream.write(b"{broken}\n")
        result = INSPECT.inspect_file(self.path)
        self.assertEqual(result["status"], "invalid")

    def test_truncated_json_and_missing_newline_are_incomplete(self):
        for tail in (b'{"schema":1', b'{}'):
            self.write(basic_events(), checkpoint=False)
            with self.path.open("ab") as stream:
                stream.write(tail)
            result = INSPECT.inspect_file(self.path)
            self.assertIn("unterminated_final_line", result["incomplete"]["counts"])
        self.write(basic_events())
        self.path.write_bytes(self.path.read_bytes()[:-1])
        self.assertEqual(INSPECT.inspect_file(self.path)["status"], "incomplete")

    def test_missing_terminal_checkpoint_is_incomplete(self):
        result = self.inspect(checkpoint=False)
        self.assertEqual(result["status"], "incomplete")
        self.assertIn("missing_terminal_checkpoint", result["incomplete"]["counts"])

    def test_schema_and_session_mismatch_are_invalid(self):
        for key, value, code in [("schema", 2, "unsupported_schema"), ("session", "session-other", "mixed_sessions")]:
            records = basic_events()
            records[1][key] = value
            result = self.inspect(records)
            self.assertEqual(result["status"], "invalid")
            self.assertIn(code, result["invalid"]["counts"])

    def test_reported_request_failure_can_be_a_complete_capture(self):
        records = basic_events()
        records[-1]["data"]["response"] = {"success": False, "bytes": 90, "errorTextOmitted": True}
        result = self.inspect(records)
        self.assertTrue(result["complete"])
        self.assertEqual(len(result["traces"][0]["failures"]), 1)

    def test_exit_codes_are_complete_zero_incomplete_two_invalid_one(self):
        cases = [(basic_events(), 0), (basic_events()[:2], 2)]
        invalid = basic_events()
        invalid[0]["schema"] = 99
        cases.append((invalid, 1))
        for records, expected in cases:
            self.write(records)
            output = io.StringIO()
            with contextlib.redirect_stdout(output):
                actual = INSPECT.main([str(self.path), "--json"])
            self.assertEqual(actual, expected)
            self.assertNotIn("DO_NOT_PRINT", output.getvalue())
            self.assertEqual(json.loads(output.getvalue())["complete"], expected == 0)

    def test_directory_discovery_is_one_level_only(self):
        root = self.root / "captures"
        wanted = self.write(basic_events(), path=root / "oko-session" / "events.jsonl")
        self.write(basic_events(), path=root / "nested" / "oko-private" / "events.jsonl")
        self.write(basic_events(), path=root / "unrelated" / "events.jsonl")
        self.assertEqual(INSPECT.input_files([str(root)]), [wanted.resolve()])

    def test_directory_discovery_does_not_follow_child_symlinks(self):
        outside = self.write(basic_events(), path=self.root / "outside" / "events.jsonl")
        root = self.root / "captures"
        root.mkdir()
        (root / "oko-linked").symlink_to(outside.parent, target_is_directory=True)
        with self.assertRaises(ValueError):
            INSPECT.input_files([str(root)])

    def test_malformed_summary_fields_never_dump_payload_text(self):
        records = full_events()
        for record in records:
            if record["stage"] == "ranking.policy":
                record["data"]["name"] = {"text": "DO_NOT_PRINT_SOURCE"}
            if record["stage"] == "ranking.outcome":
                record["data"]["success"] = "DO_NOT_PRINT_SOURCE"
            if record["stage"] == "context.fit.begin":
                record["data"]["grow"] = "DO_NOT_PRINT_SOURCE"
                record["data"]["refill"] = ["DO_NOT_PRINT_SOURCE"]
            if record["stage"] == "mcp.return":
                record["data"]["response"]["success"] = "DO_NOT_PRINT_SOURCE"
        self.assertNotIn("DO_NOT_PRINT", json.dumps(self.inspect(records)))

    def test_large_gap_is_counted_without_allocating_every_missing_sequence(self):
        records = basic_events()
        records[-1]["sequence"] = 10**15
        result = self.inspect(records)
        self.assertEqual(result["status"], "incomplete")
        self.assertEqual(result["missingSequenceCount"], 10**15 - 3)

    def test_malformed_loss_details_are_invalid_without_crashing(self):
        result = self.inspect(basic_events() + [control("capture.loss", {"events": None})])
        self.assertEqual(result["status"], "invalid")
        self.assertIn("invalid_loss_details", result["invalid"]["counts"])

    def test_events_without_begin_are_incomplete(self):
        records = basic_events()
        records.append(event(4, "ranking.policy", {"name": "lupa"}, "missing-span", "trace-1"))
        result = self.inspect(records)
        self.assertEqual(result["status"], "incomplete")
        self.assertEqual(result["eventsWithoutBeginSpans"], ["missing-span"])

    def test_duplicate_mcp_return_is_invalid(self):
        records = basic_events()
        extra = copy.deepcopy(records[-1])
        extra["sequence"] = 4
        result = self.inspect(records + [extra])
        self.assertEqual(result["status"], "invalid")
        self.assertIn("duplicate_mcp_return", result["invalid"]["counts"])

    def test_byte_mismatch_prevents_complete_claim(self):
        self.write(basic_events())
        self.path.write_bytes(self.path.read_bytes().replace(b'"maxBytes":134217728', b'"maxBytes":134217728 '))
        result = INSPECT.inspect_file(self.path)
        self.assertEqual(result["status"], "incomplete")
        self.assertIn("checkpoint_byte_count_mismatch", result["incomplete"]["counts"])


if __name__ == "__main__":
    unittest.main()
