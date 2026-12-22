"""What the model reads as the question, and how its scores become an order: the same in training,
the bake-off and the exams.

A model trained with these settings keeps them in lupa.json beside its weights, so every
script that scores it prepares questions the way it learned them and ranks the way it is meant to.
Models without the file read the raw question and rank by score alone, as before.
"""

import functools
import json
import os
import re
from collections import Counter
from pathlib import Path

ANSI = re.compile(r'\x1b\[[0-9;?]*[ -/]*[@-~]')
NOISE = re.compile(r'^npm notice\b.*\n?', re.M)  # "new major version of npm available" banners
COMMAND = 120  # characters of a "$ command" first line kept: long ones are mostly lists of test paths

# The kind of search, said first (run I). ARB's task types map to the training kinds they match.
PREFIX = {'bug': 'find code: ', 'short': 'find code: ', 'test': 'find tests: ', 'ripple': 'what else changes: ',
          'review': 'review comment: ', 'trace': 'error: ', 'ci': 'error: ', 'error': 'error: '}
ARB_KIND = {'trace2code': 'trace', 'code2test': 'test', 'comment2context': 'review', 'edit2ripple': 'ripple'}
TRACE_KINDS = {'trace', 'ci', 'error'}  # error output: tests it names are where it failed, not what to fix (as ARB grades)
TEST = re.compile(r'(^|/)(tests?|__tests__|specs?|testing|testdata|e2e)(/|$)'
                  r'|(_test|\.test|\.spec|_spec|Test|Tests|IT)\.[A-Za-z]+$|(^|/)test_[^/]*$')  # as label.py


def clean(question):
    """The question without terminal colour codes or npm banners, and a long command line cut short."""
    question = NOISE.sub('', ANSI.sub('', question))
    if question.startswith('$ '):
        first, _, rest = question.partition('\n')
        if len(first) > COMMAND:
            question = first[:COMMAND] + ' …\n' + rest
    return question


# Error output lines worth reading first: the error itself, failed tests, the frames that say where,
# and for format and lint checks the files they name.
KEY = re.compile(r'^E\s|^>\s|Error\b|Exception\b|\bFAIL(ED)?\b|\berror(\[\w+\])?:|\bpanicked\b|^Traceback|Caused by|'
                 r'^\s*File "|^\s*at [\w$.<>]+\(|^\s*--> |[\w./-]+\.[A-Za-z]\w{0,4}:\d+|\bassert|npm ERR!|\d+ (failed|errors?)\b|'
                 r'^diff --git|^(---|\+\+\+) [ab]/|would reformat|\breformatted |^Fixing |Failed$|Expected:|Received:|●', re.I)
FRAME = re.compile(r'^\s*File "|^\s*at |[\w./-]+\.[A-Za-z]\w{0,4}:\d+')  # 127.0.0.1:8000 is not a frame
# Frames inside installed libraries and the runtime: rarely where the fix goes, so they make room first.
LIBRARY = re.compile(r'site-packages/|dist-packages/|node_modules/|/lib/python\d|<frozen |\bat (java|javax|jdk|sun|kotlin|'
                     r'scala)\.|\bat java\.\w+/|\(node:internal|/rustc/[0-9a-f]+/|/usr/(local/)?(lib|go)/|/\.cargo/registry/')
PACKAGE = re.compile(r'(?:site-packages|dist-packages|node_modules)/((?:@[\w.-]+/)?[\w.-]+)')
RULE = re.compile(r'^[\s=_\-*#~.]*$|^(_ )+_?$')  # banners like ===== FAILURES ===== keep their words, bare rules go
SHRINK_TOKENS = 245  # of error output kept: what fits beside a long chunk in 512, with the label and special tokens
SHRINK_VERSION = 2  # saved in lupa.json: a model reads questions the way the version it trained with cut them
LINE = 240  # characters of any one line


@functools.cache
def tokenizer():
    from transformers import AutoTokenizer  # noqa: PLC0415 (only needed when shrinking)
    # Oko points this at Lupa's own folder: the same tokenizer, so nothing else is downloaded.
    return AutoTokenizer.from_pretrained(os.environ.get('LUPA_SHRINK_TOKENIZER') or 'Alibaba-NLP/gte-reranker-modernbert-base')


def tokens(text):
    return len(tokenizer()(text, add_special_tokens=False)['input_ids'])


def shrink(question):
    """Long error output cut to what the model can read: the lines that say what failed and where
    first, then the end of the log, then the rest, in their own order.

    The model reads at most 512 tokens of question and code together and drops the end of what
    doesn't fit, which is where a log's error usually is (68% of the error exam's CI logs lost it).
    """
    question = clean(question)
    if tokens(question) <= SHRINK_TOKENS:
        return question
    lines = [line.rstrip()[:LINE] for line in question.splitlines()]
    command = [lines.pop(0)] if lines and lines[0].startswith('$ ') else []
    frames = [line for line in lines if FRAME.search(line)]
    # A package named in several frames is most likely the repo itself, installed (pip install .):
    # its frames are the repo's own code, not a library's.
    named = Counter(found.group(1) for line in frames if (found := PACKAGE.search(line)))
    library = lambda line: LIBRARY.search(line) and not ((found := PACKAGE.search(line)) and named[found.group(1)] > 1)
    own = any(not library(line) for line in frames)
    rank, seen = {}, set()
    for i, line in enumerate(lines):
        same = re.sub(r'0x[0-9a-f]+|\d+', '#', line.strip())  # the same line again for another test
        if RULE.match(line) or same in seen:
            continue
        seen.add(same)
        above = lines[i - 1] if i else ''
        after_frame = any(FRAME.search(x) for x in lines[max(0, i - 3):i])
        if own and (library(line) or (re.match(r'^\s*File "', above) and library(above))):
            rank[i] = 2  # a library frame, or the code line under one: room for these last
        elif KEY.search(line) or re.match(r'^\s*File "', above) or (after_frame and re.match(r'^[\w.]+: \S', line)):
            rank[i] = 0  # ... the last of these: a traceback's final "pkg.BadThing: message" line
        else:
            rank[i] = 1
    cost = {i: tokens(lines[i]) + 1 for i in rank}
    room = SHRINK_TOKENS - sum(tokens(c) + 1 for c in command)
    key = [i for i in rank if rank[i] == 0]
    head = []
    for i in key:  # the first error lines take 2/5, the end (summary, final exception) the rest
        if sum(cost[j] for j in head) + cost[i] > room * 2 // 5:
            break
        head.append(i)
    picked = set(head)
    used = sum(cost[i] for i in head)
    for wanted in (0, 1, 2):  # then fill from the end: key lines, the rest, library frames
        for i in reversed([i for i in rank if rank[i] == wanted and i not in picked]):
            if used + cost[i] <= room:
                picked.add(i)
                used += cost[i]
    order = sorted(picked)
    out, last = [], None
    for i in order:
        if last is not None and any(rank.get(j) == 0 for j in range(last + 1, i)):
            out.append('…')  # error lines left out here
        out.append(lines[i])
        last = i
    return '\n'.join(command + out)


def prepare(question, kind, settings):
    """The question as a model with these settings reads it."""
    if settings.get('clean'):
        question = clean(question)
    if settings.get('shrink') and kind in ('trace', 'ci'):
        question = shrink(question)
    prefix = settings.get('task_prefix')
    if prefix is True or (isinstance(prefix, list) and kind in prefix):  # a list: only those kinds get it
        question = PREFIX[kind] + question
    return question


def order_of(kind, scores, paths, settings):
    """Chunk indices, best first, as a model with these settings ranks them; Python's sort is stable, so
    ties keep Oko's order. With `tests_last`, every test file goes below every code file on an error
    question: a test is never the answer there, and training leaves those tests out of the lists (marked
    wrong, they taught "tests rank low" to every kind of question), so the model can't learn it (Nov 4:
    +0.022 on real errors, +0.029 on ARB trace2code, for R). The exams save finished ranks, so a model whose
    lupa.json changes gets a new run folder rather than an edited one."""
    last = bool(settings.get('tests_last')) and kind in TRACE_KINDS
    return sorted(range(len(scores)), key=lambda i: (last and bool(TEST.search(paths[i])), -scores[i]))


def settings_of(model_path):
    path = Path(model_path) / 'lupa.json'
    return json.loads(path.read_text()) if path.exists() else {}
