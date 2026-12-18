# ot

One MCP server for coding agents in [OpenCode](https://opencode.ai) Code Mode. Every tool returns
typed, paged data (`{total, items, next?}`) instead of terminal output, so an agent can call several
tools in one script and keep only what it needs. Fewer tokens per answer, fewer round trips.

Tools are published as `tools.ot.<extension>_<tool>`:

| Extension | Tools | What for |
|---|---|---|
| `search` | `search_grep`, `search_find` | ripgrep-style search and file listing, honoring `.gitignore` and the deny list |
| `ast` | `ast_grep` | structural search (ast-grep patterns, metavariable constraints) |
| `lsp` | `lsp_symbols`, `lsp_source`, `lsp_definition`, `lsp_references`, `lsp_hover`, `lsp_callers`, `lsp_workspace_symbols` | read code by symbol instead of by file |
| `git` | `git_status`, `git_log`, `git_changes` | review helper: changes mapped to the definitions they touch |
| `db` | `db_connections`, `db_databases`, `db_tables`, `db_describe`, `db_find_columns`, `db_query`, `db_explain`, `db_server`, `db_tunnels`, `db_tunnel_close_write`; `db_exec_write`, `db_batch_write` from tier `unsafe` up | guarded SQL: read-only by default, one statement per call, tiers, tunnels, audit log |
| `docker` | `docker_ps`, `docker_logs`, `docker_inspect`, `docker_stats`, `docker_compose` | read-only container views, logs filtered by level, secrets masked |
| `django` | `django_projects`, `django_overview`, `django_models`, `django_urls`, `django_settings`, `django_commands`, `django_migrations` | the app registry, introspected in the project's own interpreter |
| `test` | `test_suites`, `test_run_write`, `test_last`, `test_failure` | run a declared suite (django, pytest, vitest, cargo) and get counts and the failures with file:line, not the log |
| `vue` | `vue_components`, `vue_component`, `vue_check`, `vue_where` | find the design-system component to use, its props and real usages; flag hand-written UI (raw elements, hex colors, Tailwind arbitrary values, visual inline styles) |

`ot tools` prints every tool with its schema.

## Install

Needs Rust stable 1.96 or newer (`rust-version` in `Cargo.toml`).

```sh
cargo install --locked --git https://github.com/alessandro-amos/ot ot-mcp   # installs the `ot` binary
```

Runtime needs, per extension: `docker` CLI (docker), `ast-grep` is built in, a language server on
`PATH` for each language you use with `lsp` (e.g. `pyright-langserver`, `typescript-language-server`,
`rust-analyzer`), `uv` or a project `.venv` (django), `ssh` for db tunnels.

## Wire it into OpenCode

`opencode.json` in the project (or the global OpenCode config):

```json
{
  "$schema": "https://opencode.ai/config.json",
  "mcp": {
    "servers": {
      "ot": { "type": "local", "command": ["ot", "serve"] }
    }
  }
}
```

That is OpenCode V2 (`mcp.servers`); V1 configs with `"mcp": { "ot": { … } }` are still accepted.

The server's working directory is the project root; paths in tool calls and results are relative
to it.

## Wire it into Claude Code

`ot` is a plain stdio MCP server, so Claude Code needs no adapter:

```sh
claude mcp add ot --scope project -- ot serve   # writes .mcp.json, commit it to share
```

or by hand in `.mcp.json` at the project root:

```json
{ "mcpServers": { "ot": { "type": "stdio", "command": "ot", "args": ["serve"] } } }
```

Tools show up as `mcp__ot__<extension>_<tool>` (deferred: Claude Code loads a schema when the tool is
first needed, so 40-odd tools cost no context up front). Differences from OpenCode Code Mode:

- One tool call per round trip: there is no script to batch calls and trim results. The tools
  already page and summarize, so pass `limit`, `count`, `level`, `max_rows` instead of fetching
  everything.
- Permissions are Claude Code's. Allow the read tools and keep the writers on ask, e.g. in
  `.claude/settings.json`:

  ```json
  { "permissions": {
      "allow": ["mcp__ot"],
      "ask": ["mcp__ot__db_exec_write", "mcp__ot__db_batch_write", "mcp__ot__db_tunnel_close_write", "mcp__ot__test_run_write"]
  } }
  ```

  (`db_exec_write` and `db_batch_write` exist only when `[ext.db] tier` is `unsafe` or higher;
  `db_tunnel_close_write` and `test_run_write` exist whenever their extension is on.)
- Results over `MAX_MCP_OUTPUT_TOKENS` (25k by default) are cut by Claude Code; lower `limit`.

## Windows

Native Windows (`x86_64-pc-windows-msvc`) is supported.

- Build: install Rust with `rustup-init.exe` and the Visual Studio Build Tools with the "Desktop
  development with C++" workload (MSVC and the Windows SDK; the tree-sitter grammars are C). Then
  the same `cargo install` as above; the binary is `ot.exe`.
- Config: `%USERPROFILE%\.config\ot\config.toml` (the same `~/.config/ot/config.toml` as
  elsewhere, with `~` = `%HOME%` if set, else `%USERPROFILE%`; `$XDG_CONFIG_HOME` and `$OT_CONFIG`
  still win). Caches go to `~/.cache/ot`, tunnel state to `~/.local/state/ot`. `~/` in `trust`
  and db paths expands the same way.
- Programs are looked up in `PATH` with `PATHEXT`, so npm's `.cmd` shims
  (`typescript-language-server.cmd`, `pyright-langserver.cmd`, `npx.cmd`) work as plain names;
  arguments to `.cmd`/`.bat` files are escaped by Rust's standard library (or refused).
- django uses `.venv\Scripts\python.exe` when present, else `uv run`, else `python`.
- Test runs and other subprocesses run in a Job Object: a timeout kills the whole process tree.
- Paths in results are root-relative with `/`.

Limits: `keychain:` secrets are Unix-only (use `env:`, `file:` or `cmd:`, which runs through
`cmd.exe`); deny patterns ignore case on Windows. db tunnels (`ssh -N -L`, `kubectl
port-forward`) work with the OpenSSH client that ships with Windows. Symlink and `sh`-based tests
run on Unix only; CI builds and tests Linux, macOS and Windows.

## Configure

Two files are merged: the **global** one (`~/.config/ot/config.toml`, or `$OT_CONFIG`) and the nearest
**project** `.ot.toml` walking up from the root. A `[ext.<name>]` table turns an extension on; with
neither file, `search`, `ast`, `lsp` and `git` are on.

### Project `.ot.toml` (versioned with the repository)

```toml
# Contents no tool reads (gitignore syntax). A project deny replaces the global one.
deny = [".env", ".env.*", "!.env.example"]

[ext.search]
[ext.ast]
[ext.lsp]
[ext.git]
[ext.docker]
[ext.django]

[ext.test.suites.api]
runner = "django"            # django | pytest | vitest | cargo
dir = "backend"
command = ["uv", "run", "python", "manage.py", "test", "--noinput", "--keepdb"]

[ext.vue]
libraries = [{ dir = "packages/ui/src/components", import = "@acme/ui/components", name = "ui" }]
apps = ["apps/*/src"]
replace = { button = "Button", input = "TextInput", select = "Select", textarea = "Textarea" }
# named = true when the library exports components from a barrel (import { Button } from '…');
# `import` may be a list (first shown, all recognized as the same library).
check = ["native", "hex", "arbitrary", "inline-style"]   # default: all
ignore = ["**/__tests__/**", "**/*.test.ts"]
```

### Global `~/.config/ot/config.toml` (yours, never committed)

```toml
# Projects whose .ot.toml may run programs (test suites, django, lsp servers, external extensions).
trust = ["~/code/app"]

[ext.db]
tier = "safe"        # safe (read only) < unsafe (+ DML) < dangerously-unsafe (+ DDL)
max_rows = 200

[ext.db.connections.app-local]
engine = "postgres"  # postgres | mysql | sqlite | mssql
description = "Local development database. Test data only."   # agents read this first
host = "127.0.0.1"
port = 5432
user = "app"
password = "env:APP_DB_PASSWORD"   # env:VAR | keychain:[service/]account | file:path | cmd:shell
database = "app"
local = true

[ext.db.connections.app-prod]
engine = "postgres"
description = "Production. Read only."
user = "readonly"
password = "keychain:ot/app-prod"
database = "app"
prod = true          # capped at safe: never writable
tunnel = { kind = "ssh", host = "my-bastion", local_port = 15432, target = "10.0.0.10:5432" }
```

### Trust

A project file arrives with whatever repository you open, so it is **untrusted** unless the global
file lists its directory in `trust` (like `direnv allow`). Untrusted project files can only lower
privileges: options that run a program or reach a secret (test suites, django introspection, lsp
servers, external extensions, db secrets other than a `file:` inside the project, tunnels) are
honoured only from trusted files.

## Safety, in short

- No free-form shell: programs run only from argv lists declared in trusted config.
- `db`: one statement per call, a SQL classifier, a real `READ ONLY` transaction where the engine has one, tiers per
  connection, `prod` connections never writable, every statement in an audit log. A read-only
  database role is still the only real guarantee.
- Secrets: env values, settings and URL credentials that look secret are masked; the deny list
  keeps file contents out of every tool.

## External extensions

A project can mount its own tools: `[ext.<name>] command = ["path/to/binary"]` starts an MCP child
on first call and publishes its tools as `tools.ot.<name>_<tool>`. Project-specific tools belong
there, in the project's repository, not in `ot`.

## Develop

```sh
cargo test -q
cargo clippy --all-targets
cargo build --release   # target/release/ot
```

Design notes and status: [docs/plan.md](docs/plan.md).

## License

MIT
