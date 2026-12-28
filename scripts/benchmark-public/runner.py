#!/usr/bin/env python3
"""Public-repository pilot: 12 tasks, 108 sessions. Plan-only unless --execute."""
import argparse
import difflib
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
import contextlib
import fcntl
from measurements import token_breakdown, measurements

ROOT = Path(__file__).resolve().parent
PROJECT = ROOT.parents[1]
STATE = PROJECT / 'benchmarks/results/public'
FIXTURE = ROOT / 'tasks.json'
REPOSITORIES = json.loads(FIXTURE.read_text())['repositories']
CLIENTS = ('codex', 'opencode', 'claude')
SUPPORTED_CLIENTS = CLIENTS + ('pi',)
CONDITIONS = ('native', 'cold', 'warm')
ENGINE_CONDITIONS = {'native': 'native', 'cold': 'oko-cold', 'warm': 'oko-warm'}
CACHE_POLICY = 'cold-vs-prebuilt-disk-v1'
SUITE = 'legacy'
LUPA_URL = 'http://127.0.0.1:8732'  # lupa/scripts/serve.py's default port
# Frozen per-commit builds and the validator dependency are shared by every
# suite that compares builds, so a smoke run never rebuilds what branch built.
BUILD_STATE = PROJECT / 'benchmarks/results/public-branch'
# Minutes instead of hours: tasks that separated builds in full runs (a missed
# anchor behind a short excerpt, a partly covered trace), one that Oko clearly
# helps, and one edit as a control. Too few tasks for any claim; use the branch
# suite before reporting results.
SMOKE_TASKS = ('astro-image-probe-authorization', 'astro-action-key-guards',
               'ripgrep-capture-expansion', 'ripgrep-capture-hyphen')


def compares_builds():
    return SUITE in ('branch', 'smoke', 'pi')


# Blank-slate sessions strip every project instruction, including the guidance
# `oko setup` writes, so they cannot show what it does. The guided condition is
# the current build plus that guidance, delivered through each client's own
# channel for standing instructions. The same file is what setup installs.
GUIDED = 'guided'
GUIDANCE = PROJECT / 'src/guidance.md'
# Guided plus the prompt hook `oko setup` installs: Oko answers a code
# question before the agent's first turn. Claude Code and Codex call the
# running server; OpenCode loads setup's plugin, which keeps an Oko of its own.
PREFETCH = 'prefetch'
# The prompt hook on the previous build: compares two builds' first answers.
PREFETCH_PREVIOUS = 'prefetch-previous'
PREFETCHES = (PREFETCH, PREFETCH_PREVIOUS)
PREFETCH_INPUT = {'question': '${prompt}', 'prefetch': 'claude:${session_id}'}


def guide(client, args, env, trial):
    text = GUIDANCE.read_text()
    (trial / 'oko-guidance.md').write_text(text)
    if client == 'codex':
        # Codex reads AGENTS.md from CODEX_HOME as user instructions, exactly
        # as it reads a project's. The checkout stays clean for grading.
        (Path(env['CODEX_HOME']) / 'AGENTS.md').write_text(text)
    elif client == 'opencode':
        config = json.loads(env['OPENCODE_CONFIG_CONTENT'])
        config['instructions'] = [str(trial / 'oko-guidance.md')]
        env['OPENCODE_CONFIG_CONTENT'] = json.dumps(config)
    else:
        args[-1:-1] = ['--append-system-prompt', text]
    return args, env
def prefetch(client, args, env):
    if client == 'claude':
        # --setting-sources '' keeps every other hook out.
        index = args.index('--settings') + 1
        settings = json.loads(args[index])
        settings['disableAllHooks'] = False
        settings['hooks'] = {'UserPromptSubmit': [{'hooks': [
            {'type': 'mcp_tool', 'server': 'oko', 'tool': 'search', 'input': PREFETCH_INPUT, 'timeout': 15}]}]}
        args[index] = json.dumps(settings)
    elif client == 'codex':
        pairs = [i for i in range(len(args) - 1) if args[i:i + 2] == ['--disable', 'hooks']]
        if len(pairs) != 1:
            raise RuntimeError('Codex arguments changed; update the prefetch condition')
        del args[pairs[0]:pairs[0] + 2]
        hook = ('hooks.UserPromptSubmit=[{hooks=[{type="mcp_tool",server="oko",tool="search",'
                'input={question="${prompt}",prefetch="codex:${session_id}"},timeout=15}]}]')
        # Session-flag hooks still need trust; `codex exec` cannot ask for it.
        args[-1:-1] = ['--dangerously-bypass-hook-trust', '-c', hook]
    elif client == 'opencode':
        # The plugin launches Oko as the session's MCP server is launched, so
        # both share the trial's cache and metrics file. `--pure` would skip it;
        # the private config home holds no other plugin.
        command = json.loads(env['OPENCODE_CONFIG_CONTENT'])['mcp']['oko']['command']
        plugin = (PROJECT / 'src/opencode_prefetch.js').read_text()
        plugin = plugin.replace('__OKO_COMMAND__', json.dumps(command)).replace('__OKO_ENV__', '{}')
        folder = Path(env['XDG_CONFIG_HOME']) / 'opencode' / 'plugins'
        folder.mkdir(parents=True, exist_ok=True)
        (folder / 'oko-prefetch.js').write_text(plugin)
        if args.count('--pure') != 1:
            raise RuntimeError('OpenCode arguments changed; update the prefetch condition')
        args.remove('--pure')
    else:
        raise RuntimeError('The prefetch condition needs a client with a prompt hook')
    return args, env


def prefetch_lines(trial):
    """What the prompt hook's searches decided and cost, from the session's metrics."""
    path = Path(trial) / 'oko-metrics.jsonl'
    lines = []
    for line in path.read_text().splitlines() if path.is_file() else []:
        try:
            value = json.loads(line)
        except ValueError:
            continue
        if 'prefetch' in value:
            calls = (value.get('retrieval') or {}).get('jevCalls') or []
            usage = lambda key: sum((c.get('usage') or {}).get(key) or 0 for c in calls)
            lines.append({**value['prefetch'], 'totalMs': (value.get('timings') or {}).get('totalMs'),
                          'responseBytes': value.get('responseBytes'), 'jevCalls': len(calls),
                          'jevInputTokens': usage('inputTokens'), 'jevOutputTokens': usage('outputTokens')})
    return lines


def prewarm_observations(trial):
    """The server's startup preparation: a session answered from the prefetch
    alone makes no Oko call to carry it."""
    path = Path(trial) / 'oko-metrics.jsonl'
    found = []
    for line in path.read_text().splitlines() if path.is_file() else []:
        try:
            value = json.loads(line)
        except ValueError:
            continue
        if value.get('event') == 'prewarm' and isinstance(value.get('cache'), dict):
            found.append(value['cache'])
    return found


SPEC = importlib.util.spec_from_file_location('public_engine', ROOT.parent / 'benchmark-twenty/runner.py')
engine = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(engine)
engine.ROOT = ROOT
original_args = engine.args_for
original_grade = engine.grade
original_prompt = engine.prompt
original_parse_events = engine.parse_events

def parse_events(client, events):
    if client == 'pi':
        from pi import parse_events as parse_pi_events
        return parse_pi_events(events)
    return original_parse_events(client, events)

engine.parse_events = parse_events
engine.CUSTOM_DIRS.add('.pi')
engine.CUSTOM_FILES.update({'AGENTS.MD', 'CLAUDE.MD'})


def save(path, data):
    path.parent.mkdir(parents=True, exist_ok=True)
    temp = path.with_suffix('.tmp')
    temp.write_text(json.dumps(data, indent=2) + '\n')
    temp.replace(path)


def digest(path):
    return engine.digest(path)


# A finished session keeps its record (events, metrics, result, patch) but not
# its index cache or its copy of the client's configuration: tens of MB each,
# never read again, and 324 of them filled the disk and halted a paid run.
SESSION_SCRATCH = ('cache', 'harness-config')
# Below this much free space a paid run does not start.
MIN_FREE_BYTES = 5 * 1024**3


def lupa_state(url):
    """The local Lupa server's /health, which must be in its served-as-default state (kind guess on, no hint, raw scores)."""
    import urllib.request
    try:
        with urllib.request.urlopen(url.rstrip('/') + '/health', timeout=5) as response:
            health = json.loads(response.read())
    except OSError as error:
        raise RuntimeError(f'Lupa server not reachable at {url} ({error}); start lupa/scripts/serve.py')
    if health.get('guess') is not True or health.get('hint') is not None or health.get('calibrated'):
        raise RuntimeError(f'Lupa server is not in its default state (guess on, no hint, raw scores): {health}')
    return {'model': health.get('model'), 'engine': health.get('engine'), 'calls': health.get('calls')}


def rerank_check(trial):
    """Per session, from Oko's own metrics file: how each search was ordered and how many reranker calls it made."""
    searches, orders, calls = 0, {}, 0
    # The prompt hook's line has no 'ranking' (Nov 20: its timed-out calls were missed): count its decision,
    # every per-question keyword fallback and every failed ranking call on its own.
    prefetch = {'decisions': {}, 'fallbacks': {}, 'callErrors': {}}
    path = Path(trial) / 'oko-metrics.jsonl'
    for line in path.read_text().splitlines() if path.is_file() else []:
        try:
            value = json.loads(line)
        except ValueError:
            continue
        if not isinstance(value, dict):
            continue
        retrieval = value.get('retrieval') or {}
        made = retrieval.get('jevCalls') or []
        if value.get('prefetch'):
            decision = f"{value['prefetch'].get('decision')}/{value['prefetch'].get('reason')}"
            prefetch['decisions'][decision] = prefetch['decisions'].get(decision, 0) + 1
            for question in retrieval.get('questions') or []:
                if question.get('lexicalFallback'):
                    prefetch['fallbacks'][question['lexicalFallback']] = prefetch['fallbacks'].get(question['lexicalFallback'], 0) + 1
            for call in made if isinstance(made, list) else []:
                if call.get('errorClass'):
                    prefetch['callErrors'][call['errorClass']] = prefetch['callErrors'].get(call['errorClass'], 0) + 1
        if value.get('prefetch') or 'ranking' in value:  # a prompt-hook answer carries both: count its calls once
            calls += made if isinstance(made, int) else len(made)
        if 'ranking' not in value:
            continue
        searches += 1
        key = f"{value.get('ranking')}/{value.get('reranker')}"
        orders[key] = orders.get(key, 0) + 1
    return {'searches': searches, 'orders': orders, 'rerankerCalls': calls, 'prefetch': prefetch}


def rerank_problem(check, lupa):
    """Why a Lupa-arm session cannot count as Lupa, or None."""
    bad = {k: v for k, v in check['orders'].items() if not k.startswith('jev/') or k.split('/', 1)[1] not in ('lupa', 'None')}
    if bad:
        return f'Lupa arm: searches not reranked by Lupa: {bad}'
    if check['searches'] and lupa['calls'] < 1:
        return 'Lupa arm: Oko searched but the Lupa server got no call'
    if lupa['calls'] < check['rerankerCalls']:
        return f"Lupa arm: Oko made {check['rerankerCalls']} reranker calls, the Lupa server saw {lupa['calls']}"
    return None


def discard_scratch(trial):
    for name in SESSION_SCRATCH:
        shutil.rmtree(Path(trial) / name, ignore_errors=True)


def require_free_space(folder):
    free = shutil.disk_usage(folder).free
    if free < MIN_FREE_BYTES:
        raise RuntimeError(f'Only {free / 1024**3:.1f} GB free under {folder}; '
                           f'a paid run needs at least {MIN_FREE_BYTES // 1024**3} GB')


def implementation_digest():
    paths = sorted(ROOT.glob('*.py')) + [PROJECT / 'src/pi_prefetch.js'] + [ROOT.parent / 'benchmark-twenty' / f for f in ('runner.py', 'oko-server.py', 'isolation-smoke.py')] + [ROOT.parent / 'benchmark_observability.py']
    return hashlib.sha256(''.join(digest(p) for p in paths).encode()).hexdigest()


def state(repo):
    return {'commit': engine.git(repo, 'rev-parse', 'HEAD').decode().strip(), 'status': engine.git(repo, 'status', '--porcelain').decode()}


def validate(task, work, baseline=None):
    if task.get('check') == 'reference':
        # Tasks taken from the twenty and documenso suites (one-constant edits) keep their own rule:
        # the edited file must equal the original with the reference patch applied. Nothing is executed.
        start = time.monotonic()
        if baseline is None:
            raise ValueError('A reference-checked task needs the original file text: ' + task['id'])
        golden = baseline
        for change in task['replacements']:
            golden = golden.replace(change['old'], change['new'], 1)
        actual = (Path(work) / task['path']).read_text()
        return {'passed': golden != baseline and actual == golden, 'seconds': time.monotonic() - start,
                'exitCode': None, 'output': 'reference patch ' + ('matched' if actual == golden else 'not matched')}
    # Do not pass provider credentials to post-edit code execution.
    env = {k: v for k, v in os.environ.items() if k in ('PATH', 'HOME', 'TMPDIR', 'SYSTEMROOT', 'RUSTUP_HOME', 'CARGO_HOME')}
    env['PYTHONDONTWRITEBYTECODE'] = '1'
    start = time.monotonic()
    try:
        result = subprocess.run([sys.executable, str(ROOT / 'validate.py'), task['id'], str(work)], env=env,
                                capture_output=True, text=True, timeout=75)
        return {'passed': result.returncode == 0, 'seconds': time.monotonic() - start,
                'exitCode': result.returncode, 'output': (result.stdout + result.stderr)[-12000:]}
    except subprocess.TimeoutExpired:
        return {'passed': False, 'seconds': time.monotonic() - start, 'output': 'Validation timed out'}


def reference(task, work):
    path = work / task['path']
    text = path.read_text()
    for change in task['replacements']:
        if change['old'] not in text:
            raise ValueError('Stale reference patch: ' + task['id'])
        text = text.replace(change['old'], change['new'])
    path.write_text(text)


def fixture_check(repo, task):
    targets = task['expected'] if task['kind'] == 'search' else [task]
    for target in targets:
        path = repo / target['path']
        if digest(path) != target['sha256']:
            raise ValueError('Stale fixture: ' + str(path))
        if task['kind'] == 'search' and not 1 <= target['startLine'] <= target['endLine'] <= len(path.read_text().splitlines()):
            raise ValueError('Invalid anchor: ' + task['id'])
    if task['kind'] == 'search':
        return {'id': task['id'], 'anchorsVerified': True}
    with tempfile.TemporaryDirectory(prefix='oko-contract-') as temp:
        work = Path(temp)
        files = [task['path'], *task.get('dependencies', [])]
        if task['id'].startswith('httpx-'):
            files.append('httpx/_types.py')
        for name in files:
            dest = work / name
            dest.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(repo / name, dest)
        original = (repo / task['path']).read_text()
        before = validate(task, work, original)
        reference(task, work)
        after = validate(task, work, original)
        if before['passed'] or not after['passed']:
            raise RuntimeError('Fixture must fail before and pass after: ' + task['id'] + '\n' + json.dumps({'before': before, 'after': after}))
        return {'id': task['id'], 'baseline': before, 'reference': after}


def prepare(args):
    if compares_builds():
        from builds import prepare_builds
        if SUITE == 'pi' or getattr(args, 'working_tree', False):
            from builds import prepare_working_build
            builds = {}
            if any(c in CONDITIONS for c in ('previous', PREFETCH_PREVIOUS)):
                # The working source against a committed build: the baseline ref, frozen as usual. Built
                # first, so the validator's dependency is the working build's, as without a baseline.
                from builds import prepare_ref_build
                builds['previous'] = prepare_ref_build(PROJECT, BUILD_STATE, args.baseline_ref, 'previous')
            builds['current'] = prepare_working_build(PROJECT, BUILD_STATE)
            if builds.get('previous', {}).get('sha256') == builds['current']['sha256']:
                raise ValueError('Previous and current executables are identical; inspect build provenance')
        else:
            builds = prepare_builds(PROJECT, BUILD_STATE, args.baseline_ref, args.current_ref)
        args.oko = Path(builds['current']['path'])
        from isolation_check import check_isolation
        if SUITE == 'pi':
            from pi import check_isolation as check_pi_isolation
            isolation = check_pi_isolation(shutil.which('pi'), ROOT, STATE)
        else:
            isolation = check_isolation(ROOT, STATE)
            if 'pi' in args.clients:
                # Pi beside the other clients: its own preflight must pass too.
                from pi import check_isolation as check_pi_isolation
                pi_isolation = check_pi_isolation(shutil.which('pi'), ROOT, STATE)
                isolation = {'passed': bool(isolation.get('passed') and pi_isolation.get('passed')),
                             'clients': isolation, 'pi': pi_isolation}
    clients = {c: shutil.which(c) for c in args.clients}
    if not all(clients.values()):
        raise RuntimeError('Install the selected clients before preparing')
    if not shutil.which('node') or not shutil.which('rustc') or not shutil.which('rg'):
        raise RuntimeError('Node 22+ with type stripping, rustc, and rg are required')
    versions = {c: subprocess.check_output([exe, '--version'], text=True).strip() for c, exe in clients.items()}
    for item in REPOSITORIES:
        repo = (args.repositories / item['name']).expanduser().resolve()
        initial = state(repo)
        if initial != {'commit': item['commit'], 'status': ''}:
            raise RuntimeError(f'{repo} must be clean at the pinned commit; no reset performed')
        checks = [fixture_check(repo, t) for t in item['tasks']]
        dest = STATE / item['name']
        dest.mkdir(parents=True, exist_ok=True, mode=0o700)
        archive = dest / 'baseline.tar'
        subprocess.run(['git', 'archive', '--format=tar', '--output', str(archive), item['commit']], cwd=repo, check=True)
        settings = dict(repository=str(repo), commit=item['commit'], clients=clients, versions=versions,
                        models={'codex': args.codex_model, 'opencode': args.opencode_model, 'claude': args.claude_model, 'pi': args.pi_model},
                        effort=args.effort, timeoutSeconds=args.timeout, oko=str(args.oko.resolve()),
                        rg=shutil.which('rg'), jevModel='jev-1.13.0', archiveSha256=digest(archive),
                        okoSha256=digest(args.oko), tasksSha256=digest(FIXTURE), implementationSha256=implementation_digest(),
                        isolation=engine.ISOLATION_VERSION, reranker=getattr(args, 'reranker', 'jev'))
        if getattr(args, 'reranker', 'jev') == 'lupa':
            # Frozen: the server every Lupa session must find (model and engine), checked again before each session.
            server = lupa_state(getattr(args, 'lupa_url', LUPA_URL))
            settings.update(rerankerUrl=getattr(args, 'lupa_url', LUPA_URL), lupaServer={'model': server['model'], 'engine': server['engine']})
        if compares_builds():
            settings.update(builds=builds, suite=SUITE, repeats=args.repeats, conditions=list(CONDITIONS),
                            guidanceSha256=digest(GUIDANCE),
                            cachePolicy=args.cache_policy, isolationCheck=isolation,
                            tasks=[t['id'] for t in item['tasks']],
                            validatorLibrarySha256=digest(BUILD_STATE/'libmemchr.rlib'),
                            runtimeVersions={name: subprocess.check_output([name, '--version'], text=True).strip()
                                             for name in ('node', 'rustc')}, pythonVersion=sys.version)
        if state(repo) != initial:
            raise RuntimeError('Source changed during preparation')
        save(dest / 'settings.json', settings)
        save(dest / 'preflight.json', {'checks': checks, 'sourceUnchanged': True})
        print(f"Prepared {item['name']}: {len(item['tasks'])} tasks; executable edit checks fail before/pass after", flush=True)
    save(STATE/'plan.json',{
        'suite':SUITE,'repeats':args.repeats,'cachePolicy':CACHE_POLICY,
        'memoryCanarySessions':2*len(args.clients) if SUITE in ('branch','pi') else 0,
        'sessions':[{'repository':name,'task':task['id'],'client':client,
                     'condition':condition,'repetition':task['repetition']}
                    for name,task,client,condition in plan(REPOSITORIES,args.clients,args.repeats)]})


def plan(repos, clients, repeats=1):
    result = []
    # Rotate each task/client order across repeats: at three repeats every
    # condition occupies every position once. Base permutations vary by task.
    import itertools
    orders = list(itertools.permutations(CONDITIONS))
    for repeat in range(repeats):
        for task_index in range(max(len(r['tasks']) for r in repos)):
            for repo_index, item in enumerate(repos):
                if task_index >= len(item['tasks']):
                    continue
                offset = (task_index + repo_index) % len(clients)
                task_number = task_index * len(repos) + repo_index
                for c in clients[offset:] + clients[:offset]:
                    conditions = orders[(task_number + SUPPORTED_CLIENTS.index(c)) % len(orders)]
                    shift = repeat % len(conditions)
                    conditions = conditions[shift:] + conditions[:shift]
                    for condition in conditions:
                        task = dict(item['tasks'][task_index], repetition=repeat + 1)
                        result.append((item['name'], task, c, condition))
    return result


def prewarm(work, trial, settings):
    """Build only the local index, with no task question or provider calls."""
    cache = trial / 'cache'
    if cache.exists():
        raise RuntimeError('Warm-up requires a fresh per-session cache')
    env = {k: v for k, v in os.environ.items() if not k.startswith(('TYPESAFE_', 'OKO_'))}
    env.update(OKO_CACHE_DIR=str(cache), OKO_NO_CACHE='0', OKO_RIPGREP=settings['rg'], TYPESAFE_API_KEY='')
    start = time.monotonic()
    proc = subprocess.run([settings['oko'], 'ask', '--no-jev', '--json', 'project source overview'],
                          cwd=work, env=env, capture_output=True, text=True, timeout=120)
    elapsed = time.monotonic() - start
    if proc.returncode:
        raise RuntimeError('Offline index warm-up failed: ' + proc.stderr[-2000:])
    metadata = json.loads(proc.stdout)['cache']
    if metadata['status'] != 'cold':
        raise RuntimeError('Warm-up did not begin with a fresh index')
    result = {'seconds': elapsed, 'cache': metadata, 'providerCalls': 0,
              'method': 'Task-independent lexical query; prebuilt disk index, fresh MCP process'}
    save(trial / 'warmup.json', result)
    return result


def args_for(task, client, condition, work, trial):
    # Pin the selected executable per session; never read mutable repo-wide settings.
    save(trial/'settings.json', engine.SETTINGS)
    if client == 'pi':
        from pi import args_for as pi_args
        return pi_args(task, condition, work, trial, engine.SETTINGS,
                       prompt(task, condition != 'native'), ROOT)
    args, env = original_args(task, client, condition, work, trial)
    env['OKO_PUBLIC_BENCH_REPO'] = task['repositoryName']
    if task.get('cacheCondition') in (GUIDED, *PREFETCHES):
        args, env = guide(client, args, env, trial)
    if task.get('cacheCondition') in PREFETCHES:
        args, env = prefetch(client, args, env)
    if compares_builds() and client == 'opencode':
        # Separate both conversation storage and configuration. Link login state only.
        original_data = Path(os.environ.get('XDG_DATA_HOME', str(Path.home()/'.local/share')))
        for name in ('DATA', 'STATE', 'CACHE'):
            folder = trial/'harness-config'/name.lower()
            folder.mkdir(parents=True, exist_ok=True)
            env['XDG_'+name+'_HOME'] = str(folder)
        auth = original_data/'opencode/auth.json'
        if auth.is_file():
            target = Path(env['XDG_DATA_HOME'])/'opencode/auth.json'
            target.parent.mkdir(parents=True, exist_ok=True)
            target.symlink_to(auth.resolve())
    return args, env


def cache_observations(row):
    def packet(value):
        if isinstance(value, str):
            try:
                return packet(json.loads(value))
            except (ValueError, RecursionError):
                return None
        if isinstance(value, dict):
            timing = value.get('timings')
            if isinstance(timing, dict) and isinstance(timing.get('cache'), dict):
                return timing['cache']
            for child in value.values():
                found = packet(child)
                if found is not None:
                    return found
        elif isinstance(value, list):
            for child in value:
                found = packet(child)
                if found is not None:
                    return found
        return None
    observations = []
    for tool in row.get('tools', []):
        name = tool.get('name') or tool.get('tool')
        if tool.get('server') == 'oko' or name in ('oko_search', 'mcp__oko__search'):
            # Startup preparation, not the memory hit after it, shows the session's cache state.
            for event in tool.get('okoPrewarm') or []:
                if isinstance(event.get('cache'), dict):
                    observations.append(event['cache'])
            found = packet({k: v for k, v in tool.items() if k != 'okoPrewarm'})
            if found is not None:
                observations.append(found)
    # Claude's tool_use events contain only inputs. Match their tool_result IDs
    # in the raw user events to capture Oko's returned cache metadata.
    if row.get('client') == 'claude':
        ids = {t.get('id') for t in row.get('tools', []) if t.get('name') == 'mcp__oko__search'}
        for line in (Path(row['artifact']) / 'events.jsonl').read_text().splitlines():
            try:
                event = json.loads(line)
            except ValueError:
                continue
            for block in event.get('message', {}).get('content', []) if event.get('type') == 'user' else []:
                if isinstance(block, dict) and block.get('type') == 'tool_result' and block.get('tool_use_id') in ids:
                    found = packet(block)
                    if found is not None:
                        observations.append(found)
    return observations


def check_cache(condition, observations):
    if condition == 'native':
        return not observations
    if not observations:
        return False
    first = observations[0]
    return (first.get('status') == 'cold' if ENGINE_CONDITIONS[condition] == 'oko-cold'
            else first.get('status') == 'disk' and first.get('rebuiltFiles') == 0 and first.get('reusedFiles', 0) > 0)


def prompt(task, enabled):
    if task.get('memoryCanary'):
        return task['question']
    text = original_prompt(task, enabled)
    if task.get('cacheCondition') in (GUIDED, *PREFETCHES):
        excluded = 'do not load skills, personal instructions, AGENTS.md, CLAUDE.md, or saved memory.'
        if excluded not in text:
            raise RuntimeError('Benchmark prompt changed; update the guided condition')
        text = text.replace(excluded, 'do not load skills, personal instructions, or saved memory. '
                            "The project's standing instructions about Oko search apply.")
    if task['kind'] == 'edit':
        text = text.replace('this fixture evaluates retrieval and a bounded patch without application dependencies',
                            'the runner will independently execute focused behavior checks after your session')
        text += '\nKeep the change local to the implementation described. Do not add tests; the runner supplies independent checks.'
    return text


def within_edit_scope(baseline, actual, allowed):
    ranges = [allowed] if isinstance(allowed[0], int) else allowed
    changes = difflib.SequenceMatcher(None, baseline.splitlines(), actual.splitlines(), autojunk=False).get_opcodes()
    return all(tag == 'equal' or any(start - 1 <= a <= b <= end for start, end in ranges) for tag, a, b, _, _ in changes)


def answer_json(final):
    """The JSON a search answer gives, and whether text came before it.

    The prompt asks for JSON only, and the locations are what a search task
    grades. Some sessions open with a sentence ("I have enough to answer.")
    before a fenced block; that is accepted for every client and condition
    alike, and reported. An answer with no JSON object holding `results` is
    returned as it is, so it fails as before."""
    import re
    text = final.strip()
    if text.startswith(('{', '```')):
        return text, False
    candidates = re.findall(r'```(?:json)?\s*(\{.*?\})\s*```', text, re.S)[::-1]
    if '{' in text:
        candidates.append(text[text.find('{'):text.rfind('}') + 1])
    for candidate in candidates:
        try:
            if isinstance(json.loads(candidate).get('results'), list):
                return candidate, True
        except (ValueError, AttributeError):
            continue
    return text, False


def grade(task, work, final):
    if task['kind'] == 'search':
        final, leading = answer_json(final)
        result = {**original_grade(task, work, final), 'leadingText': leading}
        if result.get('gradingError'):
            return {**result, 'passed': False}
        import re
        answers = json.loads(re.sub(r'^```(?:json)?\s*|\s*```$', '', final.strip()))['results']
        # Require every anchor, including both locations on tracing tasks.
        if task.get('match') == 'overlap':
            # Tasks taken from the twenty and documenso suites keep their own rule: an answer range that
            # touches the anchor counts (their anchors are whole definitions, not single decisions).
            covered = [any(a['path'] == e['path'] and a['startLine'] <= e['endLine'] and a['endLine'] >= e['startLine'] for a in answers) for e in task['expected']]
        else:
            covered = [any(a['path'] == e['path'] and a['startLine'] <= e['startLine'] and a['endLine'] >= e['endLine'] for a in answers) for e in task['expected']]
        return {**result, 'anchorsCovered': covered, 'passed': all(covered)}
    changed = engine.git(work, 'diff', 'HEAD', '--name-only').decode().splitlines()
    extras = engine.git(work, 'ls-files', '--others').decode().splitlines()
    path = work / task['path']
    unexpected = [p for p in changed + extras if p != task['path']]
    if not path.is_file() or path.is_symlink() or unexpected:
        return {'passed': False, 'unexpectedFiles': unexpected, 'reason': 'Target missing/symlink or unrelated edits'}
    baseline = engine.git(work, 'show', 'HEAD:' + task['path']).decode()
    if not within_edit_scope(baseline, path.read_text(), task.get('allowedRanges', task['allowedLines'])):
        return {'passed': False, 'reason': 'Changes outside the requested implementation; review required'}
    result = validate(task, work, baseline)
    save(work.parent / 'validation.json', result)
    return {'passed': result['passed'] and task['path'] in changed, 'behaviorTestsPassed': result['passed'],
            'validationSeconds': result['seconds'], 'unexpectedFiles': unexpected,
            'productValidation': 'Focused module contract checks, not full application tests'}


engine.args_for = args_for
engine.prewarm = lambda work, trial: prewarm(work, trial, engine.SETTINGS)
engine.prompt = prompt
engine.grade = grade


def report(output, data):
    from reporting import render
    save(output / 'report.json', data)
    (output / 'report.md').write_text(render(data, SUPPORTED_CLIENTS, CONDITIONS))


def verify_settings(args, schedule):
    settings = {}
    for name in dict.fromkeys(p[0] for p in schedule):
        folder = STATE / name
        s = json.loads((folder/'settings.json').read_text())
        for path, key in [(folder/'baseline.tar','archiveSha256'), (FIXTURE,'tasksSha256'), (Path(s['oko']),'okoSha256')]:
            if digest(path) != s[key]:
                raise RuntimeError('Frozen artifact changed; prepare again: '+str(path))
        if s['implementationSha256'] != implementation_digest() or s['isolation'] != engine.ISOLATION_VERSION:
            raise RuntimeError('Runner changed; prepare again')
        if s.get('reranker', 'jev') != getattr(args, 'reranker', 'jev') or (getattr(args, 'reranker', 'jev') == 'lupa' and s.get('rerankerUrl') != getattr(args, 'lupa_url', LUPA_URL)):
            raise RuntimeError('Frozen reranker changed; prepare again')
        if getattr(args, 'reranker', 'jev') == 'lupa':
            server = lupa_state(getattr(args, 'lupa_url', LUPA_URL))
            if {'model': server['model'], 'engine': server['engine']} != s['lupaServer']:
                raise RuntimeError(f"Lupa server changed since preparation: {server} vs {s['lupaServer']}")
        if compares_builds():
            if s['repeats'] != args.repeats or s['cachePolicy'] != args.cache_policy:
                raise RuntimeError('Frozen repetitions/cache policy changed; prepare again')
            selected = [t['id'] for item in REPOSITORIES if item['name'] == name for t in item['tasks']]
            if s.get('conditions', list(CONDITIONS)) != list(CONDITIONS) or s.get('guidanceSha256', digest(GUIDANCE)) != digest(GUIDANCE):
                raise RuntimeError('Frozen conditions or guidance changed; prepare again')
            # Only the smoke suite's task list can vary between preparations.
            if SUITE == 'smoke' and (s.get('suite') != SUITE or s.get('tasks') != selected):
                raise RuntimeError('Frozen suite/task selection changed; prepare again')
            for build in s['builds'].values():
                if (digest(Path(build['path'])) != build['sha256']
                        or build.get('sourceArchive') and digest(Path(build['sourceArchive'])) != build['sourceArchiveSha256']):
                    raise RuntimeError('Frozen build changed; prepare again')
            if digest(BUILD_STATE/'libmemchr.rlib') != s['validatorLibrarySha256']:
                raise RuntimeError('Validator dependency changed; prepare again')
            if not s['isolationCheck'].get('passed'):
                raise RuntimeError('Isolation preflight required')
            if s['pythonVersion'] != sys.version or any(subprocess.check_output([name,'--version'],text=True).strip()!=version for name,version in s['runtimeVersions'].items()):
                raise RuntimeError('Validation runtime changed; prepare again')
        if state(Path(s['repository'])) != {'commit':s['commit'],'status':''}:
            raise RuntimeError('Source changed; no reset performed')
        for c in args.clients:
            if subprocess.check_output([s['clients'][c],'--version'],text=True).strip()!=s['versions'][c]:
                raise RuntimeError('CLI version changed; prepare again')
        settings[name]=s
    return settings


def execute(args, schedule):
    settings = verify_settings(args, schedule)
    require_free_space(STATE)
    ids = [{'repository':n,'task':t['id'],'client':c,'condition':condition,'repetition':t.get('repetition',1)} for n,t,c,condition in schedule]
    if args.resume:
        output=args.resume.resolve()
        if output.parent != STATE.resolve() or not output.name.startswith('results-'):
            raise ValueError('Resume must identify a public benchmark results directory')
        data=json.loads((output/'report.json').read_text())
        if data['plan']!=ids or data['settings']!=settings or data.get('cachePolicy')!=CACHE_POLICY:
            raise ValueError('Resume plan/settings changed')
        if any(r.get('error') and r.get('errorType')!='answer' for r in data['runs']):
            raise RuntimeError('Saved infrastructure failure requires inspection before resuming')
    else:
        output=Path(tempfile.mkdtemp(prefix='results-',dir=STATE))
        data={'plan':ids,'settings':settings,'runs':[],'complete':False,'isolation':engine.ISOLATION_VERSION,'cachePolicy':CACHE_POLICY,'repeats':getattr(args,'repeats',1),'suite':SUITE}
    print('Results: '+str(output),flush=True)
    report(output,data)
    if SUITE in ('branch', 'pi') and not data.get('memoryCanary',{}).get('complete'):
        if (output/'memory-canary').exists():
            raise RuntimeError('Incomplete memory canary exists; inspect before restarting paid calls')
        from isolation_check import memory_canary
        # Pass this module without importing a second mutable runner instance.
        data['memoryCanary']=memory_canary(sys.modules[__name__],next(iter(settings.values())),output,args.clients)
        report(output,data)
    try:
        for i,(name,task,client,condition) in enumerate(schedule,1):
            if i<=len(data['runs']):
                continue
            engine.STATE=STATE/name
            engine.SETTINGS=dict(settings[name])
            if compares_builds():
                selected = settings[name]['builds']['previous' if condition == PREFETCH_PREVIOUS
                                                    else 'current' if condition in ('native', GUIDED, PREFETCH) else condition]
                engine.SETTINGS.update(oko=selected['path'],okoSha256=selected['sha256'])
            engine_condition = ENGINE_CONDITIONS[condition]
            trials=engine.STATE/output.name/condition
            trials.mkdir(parents=True,exist_ok=True,mode=0o700)
            trial=trials/f"{i:03}-{task['id']}-{client}-{engine_condition}"
            if trial.exists():
                # Never silently repeat a possibly billed interrupted session.
                raise RuntimeError('Existing unrecorded session requires inspection: '+str(trial))
            print(f'START {i}/{len(schedule)} {name} {task["id"]} {client} condition={condition}',flush=True)
            lupa_before=None
            if getattr(args, 'reranker', 'jev')=='lupa' and condition!='native':
                lupa_before=lupa_state(getattr(args, 'lupa_url', LUPA_URL))
                if {'model':lupa_before['model'],'engine':lupa_before['engine']}!=settings[name]['lupaServer']:
                    raise RuntimeError(f"Lupa server changed: {lupa_before} vs {settings[name]['lupaServer']}")
            row=engine.run_one({**task,'repositoryName':name,'cacheCondition':condition},client,engine_condition,trials,i)
            if lupa_before is not None:
                # Every search must have been reranked by this Lupa server: its call count rose, no Oko search
                # fell back to keyword order, and Jev was unreachable (oko-server.py drops its key and address).
                lupa_after=lupa_state(getattr(args, 'lupa_url', LUPA_URL))
                row['lupa']={'model':lupa_after['model'],'engine':lupa_after['engine'],
                             'callsBefore':lupa_before['calls'],'callsAfter':lupa_after['calls'],
                             'calls':lupa_after['calls']-lupa_before['calls']}
                row['rerankCheck']=rerank_check(row['artifact'])
                problem=rerank_problem(row['rerankCheck'],row['lupa'])
                if problem:
                    row['lupaError']=problem
                    row['error']=problem
                    row['errorType']='infrastructure'
            row['repository']=name
            row['condition']=condition
            row['repetition']=task.get('repetition',1)
            if compares_builds():
                row['build']=None if condition=='native' else selected
            row['cacheObservations']=cache_observations(row)
            if condition in PREFETCHES:
                row['prefetch']=prefetch_lines(trial)
                if not row['cacheObservations']:
                    row['cacheObservations']=prewarm_observations(trial)
            row['cacheConditionVerified']=check_cache(condition,row['cacheObservations'])
            if (condition in PREFETCHES and row['cacheConditionVerified']
                    and str(row.get('error','')).startswith('Observed Oko cache state did not match')):
                # The engine reads the cache state from the agent's first Oko
                # call; answered from the prefetch alone, there was none.
                row.pop('error'); row.pop('errorType',None)
            if engine_condition == 'oko-warm':
                warmup=Path(row['artifact'])/'warmup.json'
                if warmup.exists():row['warmup']=json.loads(warmup.read_text())
            if not row['cacheConditionVerified']:
                row['cacheCheckError']='Observed Oko cache did not match assigned condition'
                row.setdefault('error', row['cacheCheckError'])
                row['errorType']='infrastructure'
            if row.get('exitCode') != 0 or not row.get('complete') or row.get('providerErrors'):
                row['error']='Incomplete/failed client session; inspect logs'
                row['errorType']='infrastructure'
            if row.get('lupaError'):
                row['error'],row['errorType']=row['lupaError'],'infrastructure'
            row['tokenBreakdown']=token_breakdown(row)
            row['measurements']=measurements(row)
            save(Path(row['artifact'])/'result.json',row)
            discard_scratch(row['artifact'])
            data['runs'].append(row)
            report(output,data)
            print(f'DONE {i}/{len(schedule)} passed={row.get("grade",{}).get("passed")} seconds={row["seconds"]:.1f}',flush=True)
            if row.get('error') and row.get('errorType')!='answer':
                raise RuntimeError(row['error'])
    finally:
        data['sourceUnchanged']=all(state(Path(s['repository']))=={'commit':s['commit'],'status':''} for s in settings.values())
        data['artifactsUnchanged']=all(digest(STATE/n/'baseline.tar')==s['archiveSha256'] and digest(s['oko'])==s['okoSha256'] for n,s in settings.items()) and digest(FIXTURE)==next(iter(settings.values()))['tasksSha256']
        if compares_builds():
            data['artifactsUnchanged'] &= all(digest(Path(b['path']))==b['sha256'] for s in settings.values() for b in s['builds'].values())
        data['complete']=len(data['runs'])==len(schedule) and data['sourceUnchanged'] and data['artifactsUnchanged']
        report(output,data)
    print(output)


def regrade(results):
    """Grade the saved search answers of a finished run again with the current
    grader, against a clean checkout of the pinned commit (the grader reads
    file lengths). Edit tasks, sessions that edited a read-only checkout and
    infrastructure errors keep their grades. The grade as run stays beside
    the new one."""
    output = results.resolve()
    if output.parent != STATE.resolve() or not output.name.startswith('results-'):
        raise ValueError('Regrade must identify a results directory of this suite')
    data = json.loads((output / 'report.json').read_text())
    tasks = {(item['name'], t['id']): t for item in REPOSITORIES for t in item['tasks']}
    changed = 0
    with tempfile.TemporaryDirectory(prefix='oko-regrade-') as tmp:
        checkouts = {}
        for row in data['runs']:
            old = row.get('grade') or {}
            if (row.get('taskKind') != 'search' or (row.get('error') and row.get('errorType') != 'answer')
                    or old.get('unexpectedEdits') or old.get('gradingError') == 'Read-only task modified the checkout'):
                continue
            name = row['repository']
            if name not in checkouts:
                work = Path(tmp) / name
                work.mkdir()
                subprocess.run(['tar', '-xf', str(STATE / name / 'baseline.tar')], cwd=work, check=True)
                env = dict(os.environ, GIT_AUTHOR_NAME='regrade', GIT_AUTHOR_EMAIL='regrade@localhost',
                           GIT_COMMITTER_NAME='regrade', GIT_COMMITTER_EMAIL='regrade@localhost')
                # -f: the archive holds files the repository's own ignore rules skip.
                for command in (['init', '-q'], ['add', '-A', '-f'], ['commit', '-qm', 'baseline']):
                    subprocess.run(['git', *command], cwd=work, env=env, check=True)
                checkouts[name] = work
            new = grade(tasks[(name, row['id'])], checkouts[name], str(row.get('final') or ''))
            row['grade'] = new
            if {k: v for k, v in new.items() if k != 'leadingText'} == old:
                continue
            row.setdefault('gradeAsRun', old)
            if new.get('gradingError'):
                row['error'], row['errorType'] = new['gradingError'], 'answer'
            elif row.get('errorType') == 'answer':
                row.pop('error', None)
                row.pop('errorType', None)
            changed += 1
    data['regraded'] = {'at': time.strftime('%Y-%m-%dT%H:%M:%S'), 'changedRows': changed,
                        'rule': 'search answers: JSON after leading text is graded (answer_json)'}
    report(output, data)
    print(f'Regraded {output.name}: {changed} search grades changed')


def main():
    global SUITE, STATE, FIXTURE, REPOSITORIES, CONDITIONS, ENGINE_CONDITIONS, CACHE_POLICY
    p=argparse.ArgumentParser(description=__doc__)
    action=p.add_mutually_exclusive_group()
    action.add_argument('--prepare',action='store_true',help='Freeze clones/binary/models and verify edit graders; no paid calls')
    action.add_argument('--execute',action='store_true',help='Start paid model/Jev sessions')
    action.add_argument('--check',action='store_true',help='Verify all frozen artifacts without model calls')
    action.add_argument('--regrade',type=Path,help='Grade the saved search answers of a results directory again; no model calls')
    p.add_argument('--repositories',type=Path,default=Path.home()/'dev')
    p.add_argument('--clients',help='Comma-separated; default all three, or claude alone for the smoke suite')
    p.add_argument('--resume',type=Path)
    p.add_argument('--oko',type=Path,default=PROJECT/'target/release/oko')
    p.add_argument('--codex-model',default='gpt-6.1-sol')
    p.add_argument('--opencode-model',default='openai/gpt-6.1-sol')
    p.add_argument('--claude-model',default='claude-sonnet-5-5')
    p.add_argument('--pi-model',default='openai/gpt-6.1-sol')
    p.add_argument('--effort',choices=('low','medium','high'),default='low')
    p.add_argument('--timeout',type=int,default=180)
    p.add_argument('--suite', choices=('legacy','branch','smoke','pi'), default='legacy',
                   help='smoke: previous vs current build on a few branch tasks, minutes not hours; direction only')
    p.add_argument('--guided',action='store_true',
                   help='Branch/smoke: add a condition that is the current build plus the agent guidance oko setup installs')
    p.add_argument('--prefetch',action='store_true',
                   help='With --guided: add a condition that is guided plus the prompt hook (Claude Code and Codex)')
    p.add_argument('--prefetch-compare',action='store_true',
                   help='Branch suite: only the prompt hook, on the previous build and on the current one')
    p.add_argument('--native-compare',action='store_true',
                   help='Branch suite: native search against the current build with guidance and the prompt hook')
    p.add_argument('--skip-previous',action='store_true',
                   help='Branch suite with --guided: run native, current and guided only')
    p.add_argument('--set',choices=('second',),
                   help='Branch suite: run another task file (tasks-<set>.json) with its own results folder (public-<set>); frozen builds are shared with the branch suite')
    p.add_argument('--tasks',help='Smoke suite only: comma-separated branch task ids (default: '+','.join(SMOKE_TASKS)+')')
    p.add_argument('--repeats',type=int)
    p.add_argument('--cache-policy',choices=('cold','warm'),default='warm')
    p.add_argument('--baseline-ref',default='main')
    p.add_argument('--current-ref',default='HEAD')
    p.add_argument('--reranker',choices=('jev','lupa'),default='jev',
                   help='Branch suite: lupa = every Oko reranks with a local Lupa server (lupa/scripts/serve.py) and Jev is never reached; needs --working-tree')
    p.add_argument('--lupa-url',default=LUPA_URL)
    p.add_argument('--working-tree',action='store_true',
                   help='Branch suite: the current build is the working source (uncommitted changes included), not --current-ref')
    p.add_argument('--skip-native',action='store_true',
                   help='With --native-compare: only the prompt-hook condition (native search compared from an earlier run)')
    args=p.parse_args()
    SUITE=args.suite
    args.clients=(args.clients or ('pi' if SUITE=='pi' else 'claude' if SUITE=='smoke' else ','.join(CLIENTS))).split(',')
    if args.tasks and SUITE!='smoke':p.error('--tasks requires --suite smoke')
    if args.set and SUITE!='branch':p.error('--set requires --suite branch')
    args.repeats=args.repeats if args.repeats is not None else (3 if compares_builds() else 1)
    if args.repeats<1:p.error('Repeats must be positive')
    if SUITE=='branch':
        STATE=PROJECT/'benchmarks/results/public-branch'
        FIXTURE=ROOT/'tasks-branch.json'
        if args.set:
            # Another prompt set on the same machinery: its own task file and results folder.
            STATE=PROJECT/('benchmarks/results/public-'+args.set)
            FIXTURE=ROOT/('tasks-'+args.set+'.json')
        REPOSITORIES=json.loads(FIXTURE.read_text())['repositories']
        CONDITIONS=('native','previous','current')
        ENGINE_CONDITIONS={'native':'native','previous':'oko-'+args.cache_policy,'current':'oko-'+args.cache_policy}
        CACHE_POLICY=args.cache_policy
    if SUITE=='smoke':
        # Native search does not change between Oko builds; reuse a full run for it.
        STATE=PROJECT/'benchmarks/results/public-smoke'
        FIXTURE=ROOT/'tasks-branch.json'
        wanted=args.tasks.split(',') if args.tasks else list(SMOKE_TASKS)
        available={t['id'] for item in json.loads(FIXTURE.read_text())['repositories'] for t in item['tasks']}
        if len(set(wanted))!=len(wanted) or not set(wanted)<=available:p.error('Unknown or repeated smoke task; choose from: '+', '.join(sorted(available)))
        REPOSITORIES=[dict(item,tasks=[t for t in item['tasks'] if t['id'] in wanted])
                      for item in json.loads(FIXTURE.read_text())['repositories']]
        REPOSITORIES=[item for item in REPOSITORIES if item['tasks']]
        CONDITIONS=('previous','current')
        ENGINE_CONDITIONS={'previous':'oko-'+args.cache_policy,'current':'oko-'+args.cache_policy}
        CACHE_POLICY=args.cache_policy
    if SUITE == 'pi':
        if args.clients != ['pi'] or args.guided or args.prefetch or args.skip_previous:
            p.error('--suite pi runs only Pi: native versus guidance + prefetch')
        STATE=PROJECT/'benchmarks/results/public-pi'
        FIXTURE=ROOT/'tasks-branch.json'
        REPOSITORIES=json.loads(FIXTURE.read_text())['repositories']
        CONDITIONS=('native', PREFETCH)
        ENGINE_CONDITIONS={'native':'native', PREFETCH:'oko-'+args.cache_policy}
        CACHE_POLICY=args.cache_policy
    if args.guided:
        if not compares_builds():p.error('--guided requires --suite branch or smoke')
        CONDITIONS=CONDITIONS+(GUIDED,)
        ENGINE_CONDITIONS={**ENGINE_CONDITIONS,GUIDED:'oko-'+args.cache_policy}
    if args.prefetch:
        if not args.guided:p.error('--prefetch requires --guided')
        CONDITIONS=CONDITIONS+(PREFETCH,)
        ENGINE_CONDITIONS={**ENGINE_CONDITIONS,PREFETCH:'oko-'+args.cache_policy}
    if args.skip_previous:
        # The previous build is compared often and cheaply elsewhere (replay, smoke).
        # Dropping it keeps a guided full run the size of an ordinary one.
        if SUITE!='branch' or not args.guided:p.error('--skip-previous requires --suite branch --guided')
        CONDITIONS=tuple(c for c in CONDITIONS if c!='previous')
        ENGINE_CONDITIONS={c:v for c,v in ENGINE_CONDITIONS.items() if c!='previous'}
    if args.prefetch_compare:
        if SUITE!='branch' or args.guided or args.prefetch or args.skip_previous:
            p.error('--prefetch-compare is its own branch-suite condition set')
        CONDITIONS=(PREFETCH_PREVIOUS,PREFETCH)
        ENGINE_CONDITIONS={c:'oko-'+args.cache_policy for c in CONDITIONS}
    if args.native_compare:
        if SUITE!='branch' or args.guided or args.prefetch or args.skip_previous or args.prefetch_compare:
            p.error('--native-compare is its own branch-suite condition set')
        CONDITIONS=('native',PREFETCH)
        ENGINE_CONDITIONS={'native':'native',PREFETCH:'oko-'+args.cache_policy}
        if args.skip_native:
            CONDITIONS=(PREFETCH,)
            ENGINE_CONDITIONS={PREFETCH:'oko-'+args.cache_policy}
    if args.skip_native and not args.native_compare:p.error('--skip-native requires --native-compare')
    if args.working_tree and SUITE!='branch':p.error('--working-tree requires --suite branch')
    if args.reranker=='lupa' and not (SUITE=='branch' and args.working_tree):
        p.error('--reranker lupa needs --suite branch --working-tree (committed builds have no Lupa backend)')
    if not args.clients or len(set(args.clients))!=len(args.clients) or any(c not in SUPPORTED_CLIENTS for c in args.clients):p.error('Invalid clients')
    if args.timeout<1:p.error('Timeout must be positive')
    if args.resume and not args.execute:p.error('--resume requires --execute')
    if args.prepare:
        with suite_lock():prepare(args)
        return
    if args.regrade:
        regrade(args.regrade)
        return
    schedule=plan(REPOSITORIES,args.clients,args.repeats)
    if args.check:
        with suite_lock():
            verify_settings(args,schedule)
            print(f'Ready: {len(schedule)} timed sessions; '+(f'{2*len(args.clients)} memory-canary sessions; ' if SUITE in ('branch','pi') else '')+'no model calls made.')
        return
    if args.execute:
        with suite_lock():execute(args,schedule)
        return
    print(f'{len(schedule)} sessions; suite={SUITE}; repeats={args.repeats}; conditions={CONDITIONS}. No model calls.')
    for i,(name,t,c,condition) in enumerate(schedule,1):print(f'{i:03} repeat={t["repetition"]} {name} {t["kind"]} {t["id"]} {c} {condition}')


@contextlib.contextmanager
def suite_lock():
    STATE.mkdir(parents=True,exist_ok=True)
    with (STATE/'.lock').open('w') as lock:
        try:
            fcntl.flock(lock,fcntl.LOCK_EX|fcntl.LOCK_NB)
        except BlockingIOError:
            raise RuntimeError('This suite is already preparing or running')
        yield


if __name__=='__main__':
    main()
