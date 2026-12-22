#!/usr/bin/env python3
"""Inspect Oko JSONL captures without printing captured source or query text.

Inputs are explicit files, process directories containing events.jsonl, or capture
roots searched only for oko-*/events.jsonl. Nothing is modified or replayed.
Exit 0: complete capture; 2: incomplete capture; 1: invalid input/capture.
"""

import argparse
import collections
import datetime
import json
import pathlib
import re
import sys


MAX_FILES = 4096
MAX_FILE_BYTES = 1024 * 1024 * 1024
MAX_LINE_BYTES = 32 * 1024 * 1024
MAX_U64 = 2**64 - 1
CONTROL_STAGES = {
    "capture.start", "capture.loss", "capture.checkpoint", "capture.closed",
    "capture.limit_reached",
}
COUNTERS = ("attempted", "queued", "queueDropped", "oversized", "payloadFailed", "lossDetailsOmitted")
LOSS_COUNTERS = ("queueDropped", "oversized", "payloadFailed")
BACKENDS = {"jev", "lupa", "rerank-api", "clef", "openai-decisions", "input"}
IDENTIFIER = re.compile(r"[A-Za-z0-9_-]{1,256}\Z")
STAGE = re.compile(r"[a-z][a-z0-9_.]{0,127}\Z")


def integer(value, minimum=0):
    return type(value) is int and minimum <= value <= MAX_U64


def count(value):
    return len(value) if isinstance(value, list) else None


def object_value(value):
    return value if isinstance(value, dict) else {}


def number(value):
    return value if integer(value) else None


def boolean(value):
    return value if type(value) is bool else None


def label(value):
    """Only fixed-format metadata labels, never arbitrary payload text."""
    return value if isinstance(value, str) and re.fullmatch(r"[a-z0-9_:-]{1,64}", value) else None


def reject_constant(_):
    raise ValueError("non-finite JSON number")


def unique_keys(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError("duplicate JSON key")
        result[key] = value
    return result


class Issues:
    def __init__(self):
        self.counts = collections.Counter()
        self.details = []

    def add(self, code, line=None):
        self.counts[code] += 1
        if len(self.details) < 100:
            self.details.append({"code": code, **({"line": line} if line else {})})

    def summary(self):
        return {"counts": dict(self.counts), "details": self.details,
                "detailsOmitted": sum(self.counts.values()) - len(self.details)}


def new_trace(trace_id):
    return {
        "trace": trace_id, "events": 0, "requests": {}, "returns": {},
        "backends": set(), "rankings": {}, "contexts": {},
        "retrievalCandidateCounts": [], "responses": [], "failures": [],
        "knownLostEvents": 0,
    }


def request_summary(data):
    data = object_value(data)
    questions = data.get("questions")
    return {
        "questionChars": len(data["question"]) if isinstance(data.get("question"), str) else 0,
        "questionCount": len(questions) if isinstance(questions, list) else int(bool(data.get("question"))),
        "symbolsChars": len(data["symbols"]) if isinstance(data.get("symbols"), str) else 0,
        "intent": label(data.get("intent")), "mode": label(data.get("mode")),
        "deep": data.get("deep") is True, "prefetch": data.get("prefetch") is not None,
    }


def observe(trace, event):
    """Keep counts and safe metadata; release source-bearing payloads immediately."""
    stage, span, data = event["stage"], event["span"], object_value(event["data"])
    trace["events"] += 1
    if stage == "mcp.received.begin":
        trace["requests"][span] = {"span": span, **request_summary(data.get("input"))}
    if stage == "mcp.return":
        trace["returns"][span] = trace["returns"].get(span, 0) + 1
    if stage == "ranking.policy":
        backend = data.get("name", data.get("backend"))
        trace["backends"].add(backend if isinstance(backend, str) and backend in BACKENDS else "unknown")
    if stage in {"ranking.begin", "ranking.outcome"}:
        ranking = trace["rankings"].setdefault(span, {"span": span})
        if stage.endswith(".begin"):
            ranking.update(phase=label(data.get("phase")), intent=label(data.get("intent")),
                           candidateCount=count(data.get("candidates")))
        else:
            result = object_value(data.get("ranking"))
            ranking.update(success=boolean(data.get("success")), judgedCount=count(result.get("judged", [])),
                           selectedCount=count(result.get("results")),
                           omittedCount=number(result.get("omittedCount")),
                           errorClass=label(data.get("errorClass")))
    if stage.startswith("retrieval.") and isinstance(data.get("chunks"), list):
        trace["retrievalCandidateCounts"].append({"stage": stage, "count": len(data["chunks"])})
    if stage.startswith("context.") and stage not in {"context.policy", "context.build_input"} and span is not None:
        context = trace["contexts"].setdefault(span, {
            "span": span, "fitIterations": 0, "shrinkSteps": 0, "grownLines": 0,
            "refilledPieces": 0, "stubbed": 0, "notesCuts": 0,
            "growthTrials": 0, "acceptedGrowthTrials": 0,
            "refillTrials": 0, "acceptedRefillTrials": 0,
        })
        if stage == "context.fit.begin":
            context.update(limitBytes=number(data.get("limitBytes")), grow=boolean(data.get("grow")),
                           refill=data.get("refill") if isinstance(data.get("refill"), str) and data["refill"] in {"Off", "BeforeGrowing", "AfterGrowing"} else None,
                           initialResults=count(object_value(data.get("packet")).get("results")))
        increments = {
            "context.fit_iteration": "fitIterations", "context.fit_reduced": "shrinkSteps",
            "context.notes_cut": "notesCuts", "context.grow_trial": "growthTrials",
            "context.refill_trial": "refillTrials",
        }
        if stage in increments:
            context[increments[stage]] += 1
        if stage == "context.grow_after":
            context["grownLines"] += number(data.get("grownLines")) or 0
        if stage == "context.refill_after":
            context["refilledPieces"] += number(data.get("pieces")) or 0
        if stage == "context.stubbed":
            context["stubbed"] += number(data.get("stubbed")) or 0
        if stage == "context.grow_trial" and data.get("accepted") is True:
            context["acceptedGrowthTrials"] += 1
        if stage == "context.refill_trial" and data.get("accepted") is True:
            context["acceptedRefillTrials"] += 1
        if stage == "context.final":
            packet = object_value(data.get("packet"))
            context.update(finalResults=count(packet.get("results")),
                           droppedRemaining=count(packet.get("dropped")),
                           finalResponseBytes=number(object_value(data.get("response")).get("bytes")))
    if stage in {"mcp.return", "search.outcome", "hook.output", "cursor.stdout"}:
        response = object_value(data.get("response")) if stage == "mcp.return" else data
        trace["responses"].append({"stage": stage, "span": span,
                                   "bytes": number(response.get("bytes")),
                                   "success": boolean(response.get("success")),
                                   "elapsedMs": number(data.get("elapsedMs")),
                                   "clientConsumptionKnown": False})
    response = object_value(data.get("response"))
    if data.get("success") is False or response.get("success") is False or data.get("panicking") is True:
        trace["failures"].append({"stage": stage, "span": span,
                                  "errorClass": label(data.get("errorClass")),
                                  "panicking": data.get("panicking") is True})


def gap_ranges(sequences, through):
    """Ranges avoid allocating a malicious or very large attempted-event range."""
    gaps, expected = [], 1
    for sequence in sorted(sequences):
        if sequence > expected:
            gaps.append([expected, sequence - 1])
        expected = max(expected, sequence + 1)
    if through >= expected:
        gaps.append([expected, through])
    return gaps


def inspect_file(path):
    invalid, incomplete = Issues(), Issues()
    summary = {"path": str(path), "session": None, "schema": 1, "events": 0,
               "unscopedEvents": 0, "unscopedFailureEvents": 0, "clientConsumptionKnown": False}
    sequences, traces, spans, ends, span_traces = set(), {}, {}, {}, {}
    counters = {key: 0 for key in COUNTERS}
    detailed_losses = {}
    last_stage, checkpoint, lines, offset, starts = None, None, 0, 0, 0
    try:
        if path.stat().st_size > MAX_FILE_BYTES:
            invalid.add("file_exceeds_supported_process_limit")
            raise ValueError
        with path.open("rb") as stream:
            while raw := stream.readline(MAX_LINE_BYTES + 1):
                lines += 1
                line_offset = offset
                offset += len(raw)
                if len(raw) > MAX_LINE_BYTES:
                    invalid.add("event_exceeds_supported_limit", lines)
                    break
                terminated = raw.endswith(b"\n")
                if not terminated:
                    incomplete.add("unterminated_final_line", lines)
                try:
                    event = json.loads(raw, parse_constant=reject_constant, object_pairs_hook=unique_keys)
                except (ValueError, UnicodeError, RecursionError):
                    (invalid if terminated else incomplete).add(
                        "malformed_json" if terminated else "truncated_or_malformed_final_json", lines)
                    continue
                if not isinstance(event, dict):
                    invalid.add("event_must_be_object", lines)
                    continue
                stage, sequence, session = event.get("stage"), event.get("sequence"), event.get("session")
                trace_id, span, parent = event.get("trace"), event.get("span"), event.get("parentSpan")
                data = object_value(event.get("data"))
                if type(event.get("schema")) is not int or event["schema"] != 1:
                    invalid.add("unsupported_schema", lines)
                    continue
                if not isinstance(session, str) or not IDENTIFIER.fullmatch(session):
                    invalid.add("invalid_session", lines)
                    continue
                if summary["session"] is None:
                    summary["session"] = session
                elif summary["session"] != session:
                    invalid.add("mixed_sessions", lines)
                if not isinstance(stage, str) or not STAGE.fullmatch(stage):
                    invalid.add("invalid_stage", lines)
                    continue
                try:
                    timestamp = datetime.datetime.fromisoformat(event["time"].replace("Z", "+00:00"))
                    if timestamp.tzinfo is None:
                        raise ValueError
                except (KeyError, AttributeError, TypeError, ValueError):
                    invalid.add("invalid_timestamp", lines)
                if "data" not in event or not isinstance(event["data"], dict):
                    invalid.add("invalid_data_object", lines)
                if any(value is not None and (not isinstance(value, str) or not IDENTIFIER.fullmatch(value))
                       for value in (trace_id, span, parent)):
                    invalid.add("invalid_correlation_id", lines)
                    continue
                last_stage = stage
                summary["events"] += 1
                if stage.startswith("capture."):
                    if stage not in CONTROL_STAGES or any(value is not None for value in (sequence, trace_id, span, parent)):
                        invalid.add("invalid_control_envelope", lines)
                    if stage == "capture.start":
                        starts += 1
                        if lines != 1 or starts != 1:
                            invalid.add("duplicate_or_misplaced_capture_start", lines)
                    elif stage in {"capture.loss", "capture.limit_reached"}:
                        incomplete.add(stage, lines)
                    if "counters" in data:
                        current = data["counters"]
                        if not isinstance(current, dict) or any(not integer(current.get(key)) for key in COUNTERS):
                            invalid.add("invalid_counters", lines)
                        else:
                            counters = {key: max(counters[key], current[key]) for key in COUNTERS}
                    if stage == "capture.loss":
                        loss_events = data.get("events", [])
                        if not isinstance(loss_events, list):
                            invalid.add("invalid_loss_details", lines)
                            loss_events = []
                        for lost in loss_events:
                            if not isinstance(lost, dict) or not integer(lost.get("sequence"), 1):
                                invalid.add("invalid_loss_detail", lines)
                                continue
                            detailed_losses[lost["sequence"]] = lost.get("trace")
                    if stage in {"capture.checkpoint", "capture.closed"}:
                        checkpoint = {"line": lines, "counters": data.get("counters"),
                                      "incomplete": data.get("incomplete")}
                        if data.get("incomplete") is not False:
                            incomplete.add("checkpoint_marked_incomplete", lines)
                        if not isinstance(data.get("counters"), dict):
                            invalid.add("checkpoint_missing_counters", lines)
                        if "writtenEvents" in data and data["writtenEvents"] != lines - 1:
                            incomplete.add("checkpoint_record_count_mismatch", lines)
                        if "writtenBytesBeforeCheckpoint" in data and data["writtenBytesBeforeCheckpoint"] != line_offset:
                            incomplete.add("checkpoint_byte_count_mismatch", lines)
                    continue
                if not integer(sequence, 1):
                    invalid.add("invalid_attempted_sequence", lines)
                    continue
                if sequence in sequences:
                    invalid.add("duplicate_attempted_sequence", lines)
                sequences.add(sequence)
                if (trace_id is None) != (span is None) or (parent is not None and span is None):
                    invalid.add("partial_correlation", lines)
                    continue
                if span is None and (stage.endswith(".begin") or stage.endswith(".end") or stage == "mcp.return"):
                    invalid.add("missing_span_correlation", lines)
                if span is not None:
                    if span in span_traces and span_traces[span] != trace_id:
                        invalid.add("span_crosses_traces", lines)
                    span_traces[span] = trace_id
                    if stage.endswith(".begin"):
                        if span in spans:
                            invalid.add("duplicate_span_begin", lines)
                        spans[span] = {"stage": stage[:-6], "sequence": sequence,
                                       "trace": trace_id, "parent": parent}
                    if stage.endswith(".end"):
                        if span in ends:
                            invalid.add("duplicate_span_end", lines)
                        ends[span] = {"stage": stage[:-4], "sequence": sequence}
                    observe(traces.setdefault(trace_id, new_trace(trace_id)), event)
                else:
                    summary["unscopedEvents"] += 1
                    if data.get("success") is False or data.get("panicking") is True:
                        summary["unscopedFailureEvents"] += 1
    except OSError:
        invalid.add("cannot_read_input")
    except ValueError:
        pass

    if starts != 1:
        incomplete.add("missing_capture_start")
    if last_stage not in {"capture.checkpoint", "capture.closed"}:
        incomplete.add("missing_terminal_checkpoint")
    if any(counters[key] for key in LOSS_COUNTERS) or counters["lossDetailsOmitted"]:
        incomplete.add("lost_events")
    attempted = max(max(sequences, default=0), max(detailed_losses, default=0), counters["attempted"])
    missing = gap_ranges(sequences, attempted)
    missing_count = sum(end - start + 1 for start, end in missing)
    if missing_count:
        incomplete.add("missing_attempted_sequences")
    if checkpoint and isinstance(checkpoint["counters"], dict):
        final = checkpoint["counters"]
        if integer(final.get("attempted")) and final["attempted"] != len(sequences):
            incomplete.add("checkpoint_attempted_count_mismatch")
        if integer(final.get("queued")) and final["queued"] != len(sequences):
            incomplete.add("checkpoint_queued_count_mismatch")
        if all(integer(final.get(key)) for key in COUNTERS) and final["attempted"] != final["queued"] + sum(final[key] for key in LOSS_COUNTERS):
            incomplete.add("checkpoint_pending_attempts")
    for sequence, trace_id in detailed_losses.items():
        if sequence in sequences:
            invalid.add("lost_sequence_also_present")
        if isinstance(trace_id, str) and IDENTIFIER.fullmatch(trace_id):
            traces.setdefault(trace_id, new_trace(trace_id))["knownLostEvents"] += 1
    open_spans, orphan_ends, orphan_parents = [], [], []
    unbegun_spans = sorted(span_traces.keys() - spans.keys())
    for span, begin in spans.items():
        if begin["parent"] is None and begin["trace"] != span:
            invalid.add("root_span_trace_mismatch")
        if span not in ends:
            open_spans.append(span)
        elif ends[span]["stage"] != begin["stage"] or ends[span]["sequence"] < begin["sequence"]:
            invalid.add("span_end_mismatch")
        if begin["parent"] is not None and begin["parent"] not in spans:
            orphan_parents.append(span)
        elif begin["parent"] is not None and spans[begin["parent"]]["trace"] != begin["trace"]:
            invalid.add("parent_crosses_traces")
        elif begin["parent"] is not None and spans[begin["parent"]]["sequence"] >= begin["sequence"]:
            invalid.add("parent_sequence_mismatch")
    for span in ends.keys() - spans.keys():
        orphan_ends.append(span)
    if open_spans:
        incomplete.add("open_spans")
    if orphan_ends:
        incomplete.add("span_ends_without_begins")
    if orphan_parents:
        incomplete.add("missing_parent_spans")
    if unbegun_spans:
        incomplete.add("events_without_span_begin")
    # A receipt span ends before awaiting work. Its end is not a returned result.
    for trace in traces.values():
        unreturned = [span for span in trace["requests"] if trace["returns"].get(span, 0) == 0]
        orphan_returns = [span for span in trace["returns"] if span not in trace["requests"]]
        if unreturned:
            incomplete.add("mcp_requests_without_return")
        if orphan_returns:
            incomplete.add("mcp_returns_without_request")
        if any(value > 1 for value in trace["returns"].values()):
            invalid.add("duplicate_mcp_return")
        trace["unreturnedRequestSpans"] = unreturned
        trace["orphanReturnSpans"] = orphan_returns
        trace["openSpans"] = [span for span in open_spans if spans[span]["trace"] == trace["trace"]]
        trace["lifecycleComplete"] = not (unreturned or orphan_returns or trace["openSpans"]
            or any(span_traces.get(span) == trace["trace"] for span in unbegun_spans + orphan_parents))
        trace["requests"] = list(trace["requests"].values())
        trace["mcpReturnCount"] = sum(trace.pop("returns").values())
        trace["backends"] = sorted(trace["backends"])
        trace["rankings"] = list(trace["rankings"].values())
        trace["contexts"] = list(trace["contexts"].values())
    status = "invalid" if invalid.counts else "incomplete" if incomplete.counts else "complete"
    for trace in traces.values():
        trace["complete"] = status == "complete" and trace["lifecycleComplete"]
    summary.update(status=status, complete=status == "complete", bytes=offset, lines=lines,
                   terminalStage=last_stage, counters=counters, attemptedSequencesPresent=len(sequences),
                   missingSequenceCount=missing_count, missingSequenceRanges=missing[:100],
                   missingSequenceRangesOmitted=max(0, len(missing) - 100),
                   lossesWithSequenceDetails=len(detailed_losses),
                   missingSequencesWithoutDetails=max(0, missing_count - len(detailed_losses)),
                   openSpans=open_spans, orphanEndSpans=orphan_ends, orphanParentSpans=orphan_parents,
                   eventsWithoutBeginSpans=unbegun_spans,
                   invalid=invalid.summary(), incomplete=incomplete.summary(),
                   traces=sorted(traces.values(), key=lambda trace: trace["trace"]))
    return summary


def input_files(inputs):
    files, seen = [], set()
    for given in inputs:
        path = pathlib.Path(given).expanduser()
        if path.is_dir():
            direct = path / "events.jsonl"
            candidates = [direct] if direct.is_file() else sorted(path.glob("oko-*/events.jsonl"))
            if any(candidate.parent.is_symlink() for candidate in candidates):
                raise ValueError(f"Capture discovery does not follow process-directory symlinks: {path}")
        else:
            candidates = [path]
        if not candidates:
            raise ValueError(f"No events.jsonl captures directly under {path}")
        for candidate in candidates:
            if candidate.is_symlink() or not candidate.is_file():
                raise ValueError(f"Input must be a regular, non-symlink capture file: {candidate}")
            resolved = candidate.resolve()
            if resolved not in seen:
                seen.add(resolved)
                files.append(resolved)
            if len(files) > MAX_FILES:
                raise ValueError(f"At most {MAX_FILES} capture files may be inspected at once")
    return files


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("captures", nargs="+", help="events.jsonl file, process directory, or capture root")
    parser.add_argument("--json", action="store_true", help="emit machine-readable summaries without raw source/query payloads")
    args = parser.parse_args(argv)
    try:
        summaries = [inspect_file(path) for path in input_files(args.captures)]
    except (OSError, ValueError) as error:
        report = {"status": "invalid", "complete": False, "inputError": str(error), "captures": []}
    else:
        sessions = [item["session"] for item in summaries if item["session"] is not None]
        duplicate_sessions = len(sessions) != len(set(sessions))
        status = "invalid" if duplicate_sessions or any(item["status"] == "invalid" for item in summaries) else (
            "incomplete" if any(not item["complete"] for item in summaries) else "complete")
        report = {"status": status, "complete": status == "complete", "captures": summaries,
                  "duplicateSessions": duplicate_sessions, "clientConsumptionKnown": False,
                  "meaning": "Complete describes captured Oko events and returned results; it does not prove client consumption or task success."}
    if args.json:
        print(json.dumps(report, indent=2, sort_keys=True))
    else:
        print(f"{report['status'].upper()}: {len(report['captures'])} capture(s)")
        if "inputError" in report:
            print(report["inputError"])
        for capture in report["captures"]:
            print(f"{capture['path']}: {capture['status']}, {capture['events']} records, {len(capture['traces'])} traces")
            for kind in ("invalid", "incomplete"):
                if capture[kind]["counts"]:
                    print(f"  {kind}: {', '.join(capture[kind]['counts'])}")
            for trace in capture["traces"]:
                contexts = trace["contexts"]
                total = lambda key: sum(item.get(key, 0) or 0 for item in contexts)
                output = [str(item["bytes"]) for item in trace["responses"] if item["stage"] == "mcp.return"]
                candidate_count = sum(item.get("candidateCount") or 0 for item in trace["rankings"])
                print(f"  {trace['trace']}: requests={len(trace['requests'])}, returned={trace['mcpReturnCount']}, "
                      f"backends={','.join(trace['backends']) or '-'}, rankings={len(trace['rankings'])}, "
                      f"rankingCandidates={candidate_count}, "
                      f"shrink={total('shrinkSteps')}, grownLines={total('grownLines')}, "
                      f"refilled={total('refilledPieces')}, stubbed={total('stubbed')}, "
                      f"responseBytes={','.join(output) or '-'}, failureEvents={len(trace['failures'])}")
        print("Completeness does not prove that an agent consumed the response or completed its task.")
    return {"complete": 0, "incomplete": 2, "invalid": 1}[report["status"]]


if __name__ == "__main__":
    sys.exit(main())
