#!/usr/bin/env python3
"""Compare the answers of two Oko builds, byte for byte.

Example:
  python3 scripts/compare-answers.py --old /opt/homebrew/bin/oko \
      --new target/release/oko --root /path/to/repo

Each build serves the same questions over MCP with keyword ranking only
(--no-jev): first from an empty cache, then in a second server from the cache
the first one wrote. Any difference in the answer text is printed and the exit
status is 1. Give the same build as --old and --new to see whether that build
is stable against itself.

With --ask the builds are run as `oko ask --no-jev --json`, once per question
and intent, and the five results plus the sixty shortlisted candidates are
compared with their exact scores. That checks keyword ranking to the last bit.

A questions file has one question per line. A line that starts with "{" is
the search tool's arguments as JSON, for symbols, several questions or a
directory. Without a file a short general list is used.
"""

import argparse
import difflib
import importlib.util
import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path

QUESTIONS = [
    "where is the config loaded",
    "how are errors reported to the user",
    "parse command line arguments",
    "where do we write the cache file",
    "test for the retry logic",
    "database connection setup",
    "how does authentication work",
    "render the main view",
    "handle a file change event",
    "what happens on shutdown",
    "who calls the main entry point",
    "which code is unused",
]
SESSIONS = ("cold", "disk")
INTENTS = ("implementation", "explanation", "general")
DIFF_LINES = 40


def client_class():
    """The MCP client of the cache profiler; one implementation to maintain."""
    path = Path(__file__).with_name("profile-cache.py")
    spec = importlib.util.spec_from_file_location("profile_cache", path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module.Client


def arguments(line):
    return json.loads(line) if line.startswith("{") else {"question": line}


def answers(client_type, binary, root, questions, timeout, extra_env):
    """Answer text per session and question, from this build's own cache."""
    texts = {}
    with tempfile.TemporaryDirectory(prefix="oko-compare-") as cache:
        if Path(cache).resolve().is_relative_to(root):
            raise SystemExit("temporary cache would be inside root; set TMPDIR outside root")
        for session in SESSIONS:
            client = client_type(binary, root, cache, timeout, extra_env=extra_env)
            try:
                client.initialize()
                for question in questions:
                    result = client.request("tools/call", {
                        "name": "search", "arguments": arguments(question),
                    })
                    text = "\n".join(part.get("text", "") for part in result.get("content", []))
                    if result.get("isError"):
                        text = "isError\n" + text
                    texts[session, question] = text
            finally:
                client.close()
    return texts


def ranked(binary, root, questions, timeout, extra_env):
    """Results and shortlist of `oko ask` per intent and question, as text."""
    env = {k: v for k, v in os.environ.items() if not k.startswith(("TYPESAFE_", "OKO_"))}
    texts = {}
    with tempfile.TemporaryDirectory(prefix="oko-compare-") as cache:
        if Path(cache).resolve().is_relative_to(root):
            raise SystemExit("temporary cache would be inside root; set TMPDIR outside root")
        env.update(OKO_CACHE_DIR=cache, OKO_NO_CACHE="0", TYPESAFE_API_KEY="", **extra_env)
        for question in questions:
            # A leading dash would be read as an option.
            if question.startswith(("-", "{")):
                continue
            for intent in INTENTS:
                done = subprocess.run(
                    [str(binary), "ask", "--intent", intent, "--no-jev", "--json", question],
                    cwd=root, env=env, capture_output=True, text=True, timeout=timeout)
                if done.returncode != 0:
                    texts[intent, question] = f"exit {done.returncode}\n{done.stderr[-400:]}"
                    continue
                answer = json.loads(done.stdout)
                texts[intent, question] = json.dumps({
                    "results": answer.get("results"),
                    "candidates": answer.get("retrieval", {}).get("candidates"),
                }, indent=1, ensure_ascii=False)
    return texts


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--old", type=Path, required=True, help="the build to trust")
    parser.add_argument("--new", type=Path, required=True, help="the build under test")
    parser.add_argument("--root", type=Path, action="append", required=True,
                        help="a repository to search; repeat for several")
    parser.add_argument("--questions", type=Path, help="one question per line")
    parser.add_argument("--timeout", type=float, default=300.0, help="seconds per request")
    parser.add_argument("--budget-mb", type=int,
                        help="OKO_MEMORY_BUDGET_MB for both builds")
    parser.add_argument("--watch", action="store_true",
                        help="leave the file watcher on; the index line then says "
                             "'watched' or 'rescanned' depending on timing")
    parser.add_argument("--any-folder", action="store_true",
                        help="allow a root that is not a git repository")
    parser.add_argument("--out", type=Path, help="write every answer here, for reading")
    parser.add_argument("--ask", action="store_true",
                        help="compare `oko ask` results and shortlists with exact scores")
    args = parser.parse_args()

    questions = QUESTIONS
    if args.questions:
        lines = args.questions.read_text(encoding="utf-8").splitlines()
        questions = [line.strip() for line in lines if line.strip()]
    # Without the watcher every search re-reads the folder, so the answer does
    # not depend on when the periodic full check happens to fall.
    extra_env = {} if args.watch else {"OKO_NO_WATCH": "1"}
    if args.budget_mb is not None:
        extra_env["OKO_MEMORY_BUDGET_MB"] = str(args.budget_mb)
    client_type = client_class()

    compared = different = 0
    for root in args.root:
        root = root.resolve()
        # A plain folder can hold millions of files; ask for it on purpose.
        if not args.any_folder and not (root / ".git").exists():
            parser.error(f"{root} is not a git repository; pass --any-folder to search it anyway")
        if args.ask:
            old = ranked(args.old.resolve(), root, questions, args.timeout, extra_env)
            new = ranked(args.new.resolve(), root, questions, args.timeout, extra_env)
        else:
            old = answers(client_type, args.old.resolve(), root, questions, args.timeout,
                          extra_env)
            new = answers(client_type, args.new.resolve(), root, questions, args.timeout,
                          extra_env)
        for index, key in enumerate(old):
            session, question = key
            compared += 1
            if args.out:
                folder = args.out / root.name
                folder.mkdir(parents=True, exist_ok=True)
                stem = f"{index:03}-{session}"
                (folder / f"{stem}.old.txt").write_text(old[key], encoding="utf-8")
                (folder / f"{stem}.new.txt").write_text(new[key], encoding="utf-8")
            if old[key] == new[key]:
                continue
            different += 1
            print(f"DIFFERENT {root.name} [{session}] {question}")
            diff = list(difflib.unified_diff(
                old[key].splitlines(), new[key].splitlines(), "old", "new", lineterm="", n=1))
            for line in diff[:DIFF_LINES]:
                print("  " + line)
            if len(diff) > DIFF_LINES:
                print(f"  ... {len(diff) - DIFF_LINES} more diff lines")
    print(json.dumps({"compared": compared, "different": different,
                      "roots": [str(root) for root in args.root],
                      "questions": len(questions),
                      "runs": list(INTENTS) if args.ask else list(SESSIONS)}))
    return 1 if different else 0


if __name__ == "__main__":
    sys.exit(main())
