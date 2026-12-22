"""Serve Lupa over the rerank API, so Oko (and anything else that speaks it) can call it.

`oko lupa install` writes this file next to the model and `oko lupa start` runs it; Oko starts it by
itself when a search needs it. The API is the Cohere/Jina one:

    POST /v1/rerank  {"query": "...", "documents": ["path\\nline\\nline", ...], "top_n": 30}
    ->               {"model": "...", "results": [{"index": 0, "relevance_score": 0.93}, ...]}
    GET  /health

Each document is read as Lupa was trained to read a chunk: its path, then its lines. The question is
prepared with the model's own lupa.json settings. A question on one line with no error-log marker is
a search for code ("find code: "); anything else is read as it is. On error output, test files rank
below code. Scores are the model's raw output, moved onto Oko's scale by --score-affine.
"""

import argparse
import http.server
import json
import math
import re
import threading
import time
from collections import Counter
from pathlib import Path

from query import PREFIX, TEST, TRACE_KINDS, clean, settings_of, shrink, tokenizer

ROOT = Path(__file__).resolve().parent.parent
TEST_SHIFT = 0.001
KINDS = set(PREFIX) | TRACE_KINDS | {'review'}  # every question kind Lupa trains on
# Error output: any one of these markers.
ERROR_LOG = re.compile(r'Traceback \(most recent|^\s*File "[^"]+", line \d+|^\s+at [\w$.<>]+\(.*:\d+\)|panicked at|'
                       r'^\s*--- FAIL|^FAIL\b|error(\[\w+\])?: |^E\s{3}|\w+(Error|Exception)(: |\b)|AssertionError|'
                       r'npm ERR!|exit code [1-9]|✕|●', re.M)
NO_KIND = 'none'  # calibration.json's key for questions with no kind
MIN_QUESTIONS = 20  # a kind fitted on fewer val questions than this is served raw


def guess_kind(question):
    """The kind of a question whose caller sent none: one line with no error marker is a code search."""
    return 'short' if '\n' not in question.strip() and not ERROR_LOG.search(question) else None


# Oko's own check (ranking.rs asks_for_tests), ported word for word: does the question ask FOR tests?
ASKS_TESTS = re.compile(r"(?i)\b(?:which|where|what|find|locate|list|show|add|write|update|extend|existing|related|relevant|unit|integration|regression)\b[^.\n]{0,40}\b(?:tests?|specs?|fixtures?)\b|\b(?:tests?|specs?|fixtures?)[ \t]+(?:for|of|that|which|covering|cover|exercising)\b")
ASKS_TESTS_NOT = re.compile(r"(?i)\b(?:not|never|without|no|don't|dont|exclude|excluding|ignore|ignoring|skip)\b")


def asks_for_tests(question):
    for found in ASKS_TESTS.finditer(question):
        clause = re.split(r'[.\n]', question[max(0, found.start() - 30):found.end()])[-1]
        if not ASKS_TESTS_NOT.search(clause):
            return True
    return False


def code_first(scores, paths):
    """Every test file just below the lowest code piece; each group keeps its own order."""
    tests = [i for i, p in enumerate(paths) if TEST.search(p)]
    code = [i for i in range(len(paths)) if i not in set(tests)]
    if tests and code:
        gap = max(scores[i] for i in tests) - min(scores[i] for i in code)
        if gap >= 0:
            scores = list(scores)
            for i in tests:
                scores[i] -= gap + 1e-3
    return scores


def logit(p):
    p = min(max(p, 1e-12), 1 - 1e-12)
    return math.log(p / (1 - p))


def usable_fits(calibration):
    """The fits serve.py applies: rising (a > 0, so the order stays) and fitted on enough val questions."""
    counts = calibration.get('fitted_on', {})
    return {kind: fit for kind, fit in calibration['fits'].items()
            if fit['a'] > 0 and counts.get(kind, {}).get('questions', 0) >= MIN_QUESTIONS}


def pick_device(name):
    """'auto': an NVIDIA card, else an Apple GPU, else the processor."""
    if name != 'auto':
        return name
    import torch
    if torch.cuda.is_available():
        return 'cuda'
    if getattr(torch.backends, 'mps', None) is not None and torch.backends.mps.is_available():
        return 'mps'
    return 'cpu'


class Lupa:
    def __init__(self, model, max_length, batch, device, calibrated=False, engine='torch'):
        from sentence_transformers import CrossEncoder
        self.name = str(model)
        self.settings = settings_of(model)
        use_coreml = False
        if engine != 'torch':  # Core ML is optional: its module is not shipped with Oko
            import coreml
            use_coreml = engine == 'coreml' or coreml.available()
        # With Core ML the PyTorch copy only tokenizes, so it stays on the CPU.
        device = pick_device(device)
        self.device = 'coreml' if use_coreml else device
        self.encoder = CrossEncoder(str(model), max_length=max_length, device='cpu' if use_coreml else device)
        self.batch = batch
        self.lock = threading.Lock()  # one forward pass at a time on the GPU
        self.scorer, self.engine = None, 'torch'
        if use_coreml:
            try:
                self.scorer, self.engine = coreml.Scorer(model, self.encoder), 'coreml'
            except Exception as error:
                if engine == 'coreml':
                    raise
                print(f'note: Core ML failed ({type(error).__name__}: {error}); using PyTorch', flush=True)
                self.encoder.to(device)
        found = Path(model) / 'calibration.json'
        self.calibration = usable_fits(json.loads(found.read_text())) if calibrated and found.exists() else None

    def question(self, text, kind):
        """query.prepare, with "no kind known" allowed."""
        if self.settings.get('clean'):
            text = clean(text)
        if kind is None:
            return text
        if self.settings.get('shrink') and kind in ('trace', 'ci'):
            text = shrink(text)
        prefix = self.settings.get('task_prefix')
        if (prefix is True or (isinstance(prefix, list) and kind in prefix)) and kind in PREFIX:
            text = PREFIX[kind] + text
        return text

    def raw(self, query, documents, kind):
        """The model's own scores for the prepared question (what calibrate.py fits on)."""
        question = self.question(query, kind)
        pairs = [(question, d) for d in documents]
        with self.lock:
            if self.scorer is not None:
                return [float(s) for s in self.scorer.predict(pairs)]
            return [float(s) for s in self.encoder.predict(pairs, batch_size=self.batch)]

    tests_last_all = False  # --experiment-tests-last-all (Nov 20 diagnosis only)
    code_first = False  # --code-first (Dec 16): tests below code unless the question asks for tests
    affine = None  # --score-affine
    cap = None  # --score-cap

    def scores(self, query, documents, kind):
        scores = self.raw(query, documents, kind)
        if self.tests_last_all:
            # Experiment: every test file below every code chunk, whatever the question; tests keep their own order.
            paths = [d.split('\n', 1)[0] for d in documents]
            return [s - 100.0 if TEST.search(p) else s for s, p in zip(scores, paths)]
        if self.settings.get('tests_last') and kind in TRACE_KINDS:
            paths = [d.split('\n', 1)[0] for d in documents]
            scores = [s * TEST_SHIFT if TEST.search(p) else s for s, p in zip(scores, paths)]
        elif self.code_first and kind != 'test' and not asks_for_tests(query):
            # --code-first: code before tests unless the question asks for tests (what Oko already tells Jev).
            scores = code_first(scores, [d.split('\n', 1)[0] for d in documents])
        if self.affine:  # --score-affine A,B: a rising map onto another model's scale (order unchanged)
            scores = [self.affine[0] * s + self.affine[1] for s in scores]
        if self.cap is not None:  # --score-cap C: squeeze scores above C into (C, C+10), order kept (Dec 11)
            scores = [s if s <= self.cap else self.cap + 10 * (1 - math.exp(-(s - self.cap) / 10)) for s in scores]
        # After the test shift, so the order is exactly the raw server's (the fit only rises).
        fit = (self.calibration or {}).get(kind or NO_KIND)
        if fit:
            scores = [1 / (1 + math.exp(min(700.0, -(fit['a'] * logit(s) + fit['b'])))) for s in scores]
        return scores


class Handler(http.server.BaseHTTPRequestHandler):
    lupa = None
    hint = None  # the test-only kind hint
    guess = True  # guess a kind when none is sent
    calls = 0
    served = Counter()  # requests by kind, guessed or given ("short guessed", "none guessed", "ci given")
    log = None  # --log: a JSONL file, one line per rerank request
    log_documents = False  # --log-documents: also the full question, the documents and the whole order
    log_lock = threading.Lock()
    last = time.monotonic()  # when the last rerank request arrived (--idle-exit)

    def reply(self, status, body):
        data = json.dumps(body).encode()
        self.send_response(status)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        if self.path == '/health':
            return self.reply(200, {'model': self.lupa.name, 'engine': self.lupa.engine, 'device': self.lupa.device, 'calls': Handler.calls, 'hint': Handler.hint,
                                    'guess': Handler.guess, 'calibrated': sorted(self.lupa.calibration or {}),
                                    'served': dict(Handler.served)})
        self.reply(404, {'error': 'not found'})

    def do_POST(self):
        try:
            request = json.loads(self.rfile.read(int(self.headers.get('Content-Length') or 0)) or b'{}')
        except json.JSONDecodeError:
            return self.reply(400, {'error': 'invalid JSON'})
        if self.path == '/hint':  # test-only: one value for every caller, so one harness at a time
            if request.get('kind') is not None and request.get('kind') not in KINDS:
                return self.reply(400, {'error': f'unknown kind {request.get("kind")!r}'})
            Handler.hint = request.get('kind')
            return self.reply(200, {'hint': Handler.hint})
        if self.path not in ('/v1/rerank', '/rerank'):
            return self.reply(404, {'error': 'not found'})
        Handler.last = time.monotonic()
        query, documents = request.get('query'), request.get('documents')
        if not isinstance(query, str) or not query.strip():
            return self.reply(400, {'error': '`query` must be a non-empty string'})
        if not isinstance(documents, list):
            return self.reply(400, {'error': '`documents` must be a list'})
        documents = [d if isinstance(d, str) else (d or {}).get('text', '') for d in documents]
        kind = (request.get('oko') or {}).get('kind') or Handler.hint
        if kind is not None and kind not in KINDS:
            return self.reply(400, {'error': f'unknown kind {kind!r}; use one of {sorted(KINDS)}'})
        guessed = kind is None and Handler.guess
        if guessed:
            kind = guess_kind(query)
        started = time.monotonic()
        try:
            scores = self.lupa.scores(query, documents, kind) if documents else []
        except Exception as error:  # a reply Oko can report, not a dropped connection
            return self.reply(500, {'error': f'{type(error).__name__}: {error}'[:500]})
        Handler.calls += 1
        Handler.served[f'{kind or NO_KIND} {"guessed" if guessed else "given"}'] += 1
        order = sorted(range(len(scores)), key=lambda i: -scores[i])
        if Handler.log is not None:  # --log: one line per request, for checking a run afterwards
            entry = {'time': time.strftime('%Y-%m-%dT%H:%M:%S%z'), 'call': Handler.calls, 'engine': self.lupa.engine,
                     'kind': kind, 'guessed': guessed, 'documents': len(documents),
                     'seconds': round(time.monotonic() - started, 3), 'queryChars': len(query),
                     'query': query[:300], 'top': [[i, round(scores[i], 4)] for i in order[:5]]}
            if Handler.log_documents:  # --log-documents: the whole question, every document and the full order
                entry.update(query=query, texts=documents, order=[[i, round(scores[i], 4)] for i in order])
            line = json.dumps(entry)
            with Handler.log_lock, Handler.log.open('a') as stream:
                stream.write(line + '\n')
        top_n = request.get('top_n') or len(order)
        self.reply(200, {'model': self.lupa.name, 'kind': kind, 'guessed': guessed,
                         'seconds': round(time.monotonic() - started, 3),
                         'results': [{'index': i, 'relevance_score': scores[i]} for i in order[:top_n]]})

    def log_message(self, *args):
        pass


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--model', type=Path, required=True)
    parser.add_argument('--port', type=int, default=8732)
    parser.add_argument('--idle-exit', type=float, default=0, metavar='SECONDS',
                        help='Stop after this long without a rerank request (0: never). Health checks do not count.')
    parser.add_argument('--max-length', type=int, help="default: the model's lupa.json max_length, else 512")
    parser.add_argument('--batch', type=int, default=16)
    parser.add_argument('--device', default='auto', help="PyTorch device: auto, cuda, mps or cpu")
    parser.add_argument('--engine', choices=('auto', 'torch', 'coreml'), default='torch',
                        help='auto: Core ML on a Mac when it builds (same answers, ~12%% faster), else PyTorch')
    parser.add_argument('--score-cap', type=float, default=None, metavar='C',
                        help='squeeze scores above C into (C, C+10), same order: keeps Oko from rounding the most '
                             'confident pieces to probability 1.0 and losing their order (ties); thresholds below C unchanged')
    parser.add_argument('--score-affine', default='', metavar='A,B',
                        help='Return A * raw + B (A > 0, so the order never changes): puts a new model on an older model\'s scale')
    parser.add_argument('--calibrated', action='store_true', help="Return calibration.json's chances, not raw scores")
    parser.add_argument('--log', type=Path, help='Append one JSON line per rerank request (kind, sizes, seconds, top 5, first 300 '
                                                  'characters of the question) to this file; off by default')
    parser.add_argument('--code-first', action='store_true',
                        help='Code before tests unless the question asks for tests (off by default)')
    parser.add_argument('--experiment-tests-last-all', action='store_true',
                        help='Diagnosis only (Nov 20): put every test file below every code chunk, for any question')
    parser.add_argument('--log-documents', action='store_true',
                        help='With --log: also log the whole question, every document and the full order (large; for diagnosis)')
    parser.add_argument('--no-guess', action='store_true',
                        help="Use no kind when the caller sends none (calibrated, those get the 'none' fit, made on error questions)")
    args = parser.parse_args()
    Handler.lupa = Lupa(args.model, args.max_length or settings_of(args.model).get('max_length', 512), args.batch, args.device,
                        calibrated=args.calibrated, engine=args.engine)
    Handler.guess = not args.no_guess
    Handler.log = args.log
    Handler.log_documents = args.log_documents
    Handler.lupa.tests_last_all = args.experiment_tests_last_all
    Handler.lupa.code_first = args.code_first
    if args.score_affine:
        a, b = (float(x) for x in args.score_affine.split(','))
        assert a > 0, '--score-affine needs A > 0'
        Handler.lupa.affine = (a, b)
    if args.score_cap is not None:
        Handler.lupa.cap = args.score_cap
    if args.log_documents and not args.log:
        parser.error('--log-documents needs --log')
    if args.calibrated and Handler.lupa.calibration is None:
        print(f'note: no {args.model / "calibration.json"}; serving raw scores (scripts/calibrate.py makes it)', flush=True)
    tokenizer()  # shrink's tokenizer, loaded now rather than inside the first error question's request
    server = http.server.ThreadingHTTPServer(('127.0.0.1', args.port), Handler)
    print(f'Lupa ({args.model}, {Handler.lupa.engine}) on http://127.0.0.1:{args.port}/v1/rerank', flush=True)
    if args.idle_exit > 0:
        def watch():
            while time.monotonic() - Handler.last < args.idle_exit:
                time.sleep(min(30.0, args.idle_exit / 4))
            print(f'No rerank request for {args.idle_exit:.0f} s: stopping. Oko starts Lupa again when a search needs it.', flush=True)
            server.shutdown()
        threading.Thread(target=watch, daemon=True).start()
    server.serve_forever()


if __name__ == '__main__':
    main()
