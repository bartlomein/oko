#!/usr/bin/env python3
"""Render docs/commands.md from Oko's own help text, so the page cannot drift from the tool.

  cargo build && python3 scripts/render-commands.py            # uses target/debug/oko
  python3 scripts/render-commands.py /path/to/oko

tests/cli.rs fails when the page no longer holds what `--help` prints.
"""
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
# (command, what it is for, where to read more)
COMMANDS = [
    ('setup', 'Connect Oko to a coding tool in a project', 'mcp.md#set-up-a-project'),
    ('lupa', 'Install, start or stop Lupa, the local ranking model', 'lupa.md'),
    ('ranker', 'Show or switch the model that ranks results: Lupa, Jev, Clef or OpenAI', 'configuration.md#ranking-model'),
    ('upgrade', 'Install the latest Oko release', 'installation.md'),
    ('auth', 'Save or remove a TypeSafe key (only for the Jev ranker)', 'configuration.md'),
    ('stats', 'What Jev ranking has cost you', 'configuration.md'),
    ('mcp', 'The server your coding tool talks to', 'mcp.md'),
]
# Explained by `oko --help` itself; they print no help of their own.
SHARED = [
    ('ask', 'Search a project from the terminal', 'search.md'),
    ('rank', 'Rank documents of your own', 'ranking.md'),
    ('benchmark', 'Time search on a repository', 'benchmarks.md'),
]


def help_of(oko, *command):
    done = subprocess.run([str(oko), *command, '--help'], capture_output=True, text=True, check=True)
    return done.stdout.strip('\n')


def main():
    oko = Path(sys.argv[1]) if len(sys.argv) > 1 else ROOT / 'target/debug/oko'
    out = ['# Commands', '', '[← Back to Oko](../README.md)', '',
           'Every Oko command, with the help text the tool itself prints. This page is generated',
           '(`scripts/render-commands.py`); to change it, change the help text.', '',
           '| Command | What it is for | More |', '| --- | --- | --- |']
    for name, what, more in COMMANDS:
        out.append(f'| [`oko {name}`](#oko-{name}) | {what} | [{more.split("#")[0][:-3]}]({more}) |')
    for name, what, more in SHARED:
        out.append(f'| [`oko {name}`](#oko) | {what} | [{more[:-3]}]({more}) |')
    out += ['', '## oko', '', '```text', help_of(oko), '```']
    for name, _, _ in COMMANDS:
        out += ['', f'## oko {name}', '', '```text', help_of(oko, name), '```']
    (ROOT / 'docs/commands.md').write_text('\n'.join(out) + '\n')
    print(f'wrote docs/commands.md from {oko}')


if __name__ == '__main__':
    main()
