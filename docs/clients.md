# Connect your coding tool

[← Back to Oko](../README.md)

[Install Oko](../README.md#quick-start) first. Lupa, the default ranking model,
needs no key ([lupa](lupa.md)); run `oko auth login` only if Jev is your ranker.
Use absolute paths for both the executable and project so the connection also
works when a GUI app has a different PATH. Examples below use placeholders;
replace them with your actual paths. `command -v oko` shows your installed binary.

Oko uses local stdio MCP: the coding tool starts the process. There is no separate
HTTP server to deploy. Oko exposes one tool, `search`.

## Setup

```sh
cd /path/to/your/project
oko setup                     # Codex
oko setup --client claude     # Claude Code
oko setup --client opencode   # OpenCode 1 and 2
oko setup --client pi         # Pi 1.0+
oko setup --client cursor     # Cursor 3.x
oko setup --client antigravity # Antigravity app and agy
oko setup --client all
```

This connects the tool for the current project, adds Oko’s search guidance to the
instructions that tool reads, and checks MCP tool discovery. Start a new session
(in Codex, trust the project if prompted). See [setup details](mcp.md#set-up-a-project)
for changed files, backups, credential handling, and optional flags. The sections
below make the same connection by hand.

## Claude Code by hand

From the project directory, add a connection scoped to this project and user:

```sh
cd /path/to/your/project
claude mcp add-json --scope local oko \
  "{\"type\":\"stdio\",\"command\":\"/absolute/path/to/oko\",\"args\":[\"mcp\",\"--root\",\"$PWD\"],\"alwaysLoad\":true}"
claude mcp list
```

`alwaysLoad` makes Claude Code load Oko's tool at startup. Otherwise it defers
MCP tools behind a tool search, and agents, including the subagents Claude Code
starts to explore code, see only the tool's name. Start a new Claude Code session
and check `/mcp` for Oko. The `local` scope keeps this machine’s paths out of your
shared project configuration. See [Claude Code’s MCP documentation](https://code.claude.com/docs/en/mcp).

## OpenCode by hand

Merge this entry into your project’s `opencode.json` (preserve existing settings):

```json
{
  "$schema": "https://opencode.ai/config.json",
  "mcp": {
    "oko": {
      "type": "local",
      "command": ["/absolute/path/to/oko", "mcp", "--root", "/absolute/path/to/project"],
      "enabled": true
    }
  }
}
```

Start a new OpenCode session and check the connection with `opencode mcp list`
(OpenCode 2 may show nothing until its background server has started; run it again).
Keep machine-specific configuration out of shared commits.
This example follows the [OpenCode MCP guide](https://opencode.ai/docs/mcp-servers/).
OpenCode 2 reads this entry too. Add `"codemode": false` to it there: otherwise
OpenCode 2 hides MCP tools behind its `execute` tool and the agent sees only the
server's name. In its [own layout](https://opencode.ai/v2/docs/mcp-servers), the entry
goes under `mcp.servers`, without `enabled`. By hand you get the search tool only;
`oko setup` also adds the plugin that answers a code question before the first turn.

## Verify a real search

Ask your agent:

> Use Oko to find where authentication is handled in this project.

Check that it calls Oko’s `search` tool. A connected status confirms tool discovery;
it does not check that Lupa is installed, validate a TypeSafe key, or guarantee
the agent will choose Oko.

Setup adds Oko’s guidance to your project’s agent instructions. After a manual
connection, add the contents of [`src/guidance.md`](../src/guidance.md) yourself
(`AGENTS.md` for Codex, OpenCode, Pi, Cursor and Antigravity, `CLAUDE.md` for Claude Code). It says when to use Oko, that excerpts
are exact file contents, and when to stop searching, with good and bad examples;
project instructions are where agents look for this, not tool descriptions.

To search with no ranking model, in keyword order and with no network request,
append `--no-jev` to the server arguments. This also disables deep mode, which
needs Jev. When Jev is the ranker on a server without a credential store, put
the TypeSafe key in the configured project root’s ignored `.env` or provide it
in the process environment; do not embed it in shared MCP configuration.

## Pi 1.0+ by hand

Pi 1.0 uses built-in MCP. Install the current package
`@earendil-works/pi-coding-agent` (Node 22.19+), then merge this entry into
`.pi/mcp.json` in your project:

```json
{
  "mcpServers": {
    "oko": {
      "command": "/absolute/path/to/oko",
      "args": ["mcp", "--root", "/absolute/path/to/project"],
      "description": "Find relevant code by intent and return bounded source excerpts.",
      "exposure": "direct"
    }
  }
}
```

`direct` declares `mcp__oko__search` to the model without discovery and also
allows codemode calls. Trust the project when Pi asks, then check `/mcp`.
Use `/reload` after editing configuration in an existing session.
`pi mcp list` checks connectivity, but does not load extensions: an old
`pi-mcp-adapter` extension can still replace built-in MCP inside a session.
Remove that adapter or enable built-in MCP in `pi config` when needed.

Manual configuration connects search only. `oko setup --client pi` also installs
search guidance and the optional prefetch extension described in
[setup details](mcp.md#set-up-a-project). Pi Durable is a separate experimental
framework and is not covered by this integration.

References: [Pi MCP](https://pi.dev/docs/latest/mcp),
[extensions](https://pi.dev/docs/latest/extensions),
[Pi 1.0 release](https://github.com/earendil-works/pi/releases/tag/v1.0.0).

## Cursor by hand

Merge this into `.cursor/mcp.json` in your project:

```json
{
  "mcpServers": {
    "oko": {
      "command": "/absolute/path/to/oko",
      "args": ["mcp", "--root", "/absolute/path/to/project"]
    }
  }
}
```

Cursor adds new project servers switched off: open **Customize > MCPs**, click
**oko**, and turn it on. For the prompt hook, add this to `.cursor/hooks.json`:

```json
{
  "version": 1,
  "hooks": {
    "beforeSubmitPrompt": [
      {"command": "/absolute/path/to/oko hook cursor-prompt --root /absolute/path/to/project", "timeout": 15}
    ]
  }
}
```

For the Cursor CLI (`agent`), allow Oko's tool in `.cursor/cli.json`:
`{"permissions": {"allow": ["Mcp(oko:search)"]}}`. The CLI does not run the
prompt hook.

## Antigravity by hand

Merge this into `.agents/mcp_config.json` in your project. `eager` shows the model
the search tool itself; otherwise it sees only the name:

```json
{
  "mcpServers": {
    "oko": {
      "command": "/absolute/path/to/oko",
      "args": ["mcp", "--root", "/absolute/path/to/project"],
      "tools": {"search": {"eager": true}}
    }
  }
}
```

For the prompt hook, add this to `.agents/hooks.json`:

```json
{
  "oko": {
    "PreInvocation": [
      {"type": "command", "command": "/absolute/path/to/oko hook antigravity-prompt --root /absolute/path/to/project", "timeout": 15}
    ]
  }
}
```

Trust the folder when Antigravity asks: until then the app ignores a project's
hooks and tools. See Antigravity's documentation on [MCP](https://antigravity.google/docs/mcp)
and [hooks](https://antigravity.google/docs/hooks).
