# ot — plan

One MCP server (`ot`) for coding agents in Code Mode. Tools come from extensions and are published
as `<ext>_<tool>`; the client turns schemas into TypeScript (`tools.ot.search_grep(...)`).

## Decisions (tested in OpenCode, Dec 2026)

- **Types are free.** OpenCode renders `inputSchema` and `outputSchema` as a TS signature; rmcp's
  `Json<T>` + schemars publish both from the Rust structs (doc comments → JSDoc). Text-only tools
  show `Promise<unknown>`, so every tool returns `Json<T>`.
- **No nested names.** MCP tool names with `.`/`/` become `_`: hence `<ext>_<tool>`.
- **One global entry is enough.** OpenCode runs one `ot` process per open directory with
  `cwd` = that directory (`$PWD` is `/`, never read it). So startup must be cheap: heavy state
  (language servers, DB pools, child processes) starts on the first call that needs it.
- **Code Mode has no shell.** `execute` cannot reach `shell`/`read`, so a CLI is one round trip per
  call; anything an agent should batch has to be an MCP tool.
- **Arg names follow the tool agents already know** (ripgrep flags, SQL, git), so most fields need
  no doc. Document only what is not obvious; never repeat defaults in prose.
- **Data, not prose.** Results are structured (`Page<T>`: `{total, items, next?}`); the script
  filters, the model only reads what the script returns.
- **No TOON.** In Code Mode the model never reads tool output (the script does), so a lean text
  format only helps direct calls and script returns, while models read JSON more reliably, code
  lines are full of commas (quoting eats the gain) and the spec is still 0.x. Text stays compact JSON.
- **Generic vs project.** Anything that works on any codebase (LSP, ast-grep, search, test runs) is
  an `ot` extension usable for Rust, C/C++, Python, TS…; only what depends on one project's data
  (open-sc: address-keyed recomp index, `#[recomp]` tracing, the C++ oracle, game assets) lives in
  that project's external extension.
- **Grouped by file.** Results that carry a `file` are `{file, <items>: [...]}` so the path is
  written once per file (−19 to −33% on open-sc greps); `total`/`offset`/`next` count the inner items
  and a file split across pages starts the next page again. Paths are root-relative, `line`/`col`
  1-based, so one tool's output feeds another.
- **Read-only by name.** A tool without `readOnlyHint: true` is published as `<ext>_<tool>_write`;
  one permission rule `ot_*_write → deny` makes an agent read-only (OpenCode permissions have only
  action = tool name, resource `*`).
- **One deny list per project.** Top-level `deny = [...]` in `.ot.toml` (gitignore syntax; default
  `.env`, `.env.*`, `!.env.example`) lives in `Root`; every built-in extension withholds those
  contents (`search`/`ast` skip them, `lsp` refuses the file, omits results and snippets in withheld
  files, and refuses a hover whose definition, declaration or type is withheld). Values a language
  server computes from withheld files (a local initialized from a denied constant) cannot be policed
  without hiding those files from the server. External servers read files themselves and are not
  covered.

## Extensions

| ext | status | backend | notes |
|---|---|---|---|
| `search` | done | `ignore` + `grep-searcher` (ripgrep) | find / grep (`count` = rg -c), rg flags |
| external (MCP child) | next | rmcp client, stdio | `[ext.<name>] command = [...]`; tool list cached on disk (key: command + binary mtime) so listing never spawns the child; child starts on first call |
| `ast` | planned | `ast-grep-core` in-process | replaces open-sc `rs_grep`; any tree-sitter language |
| `lsp` | planned | LSP client (`lsp-types`), lazy server | replaces open-sc `rs_symbols/definition/references/hover/callers`; rust-analyzer, pyright, tsserver by config |
| `db` | planned | `sqlx` (pg, mysql, sqlite) + `tiberius` (mssql) | port of the earlier Python `db` (see below) |
| `git` | planned | `gix` | status, changed files → symbols (with `ast`), log, blame |
| `test` | done | declared suites only (`[ext.test.suites.<name>]`: runner, dir, argv) | structured results (status, counts, failures with file:line), last run on disk; see "bash / rtk" |
| `run` | planned | declared tasks only | see "bash / rtk" |
| `vue` | done | tree-sitter TypeScript (via `ast-grep-core`) + a template tag scanner, in-process, cached by mtime | component libraries from `.ot.toml`: list/rank, API (props, emits, slots, models, expose, one relative import followed), real uses as examples, `check` for raw UI; see "vue" |
| `docker` | later | docker CLI (as today) or `bollard` | ps / logs / inspect / stats / compose |
| `py`, `django` | later | `py`: `ruff_python_parser` or `ast`; `django`: keep `django_dump.py` (embedded), run in the project's interpreter | port of the earlier Python server |

### vue (design system first)

Agents building screens write `<button class=…>`, hex colors and `w-[320px]` because they do not
know what the project's component library has. `vue_components` makes the right component cheap to
find (ranked by a regex over name, summary, props and path; most-used first), `vue_component` gives
its API and up to three real uses chosen to show different props, `vue_check` flags raw UI with
the component and import line to use instead, `vue_where` lists every use. Libraries are declared
(`dir` + import path, `named` for barrels), never guessed. A use counts only when the app file
imports the component from its library (by named import, path or relative file) and writes its
tag; globally registered components are not counted. Read-only: nothing runs, the deny list
applies. 555 components in a real monorepo (two libraries, six apps): `vue_components` ~0.2 s
cold, ~0.1 s warm. Open: following types from packages (`Omit<…>`, `ExtractPropTypes`), TSX
components, per-file exceptions for `check` (today: `ignore` globs or a `rules` subset).

### db (port of the earlier Python `db_server.py` + `sqlguard.py`)

Keep: connections from config (`url` or parts; secrets `env:`/`keychain:`/`file:`; `dotenv`),
tiers (`safe` < `unsafe` < `dangerously-unsafe`, per-connection `maxTier`, `prod` caps at safe),
the sqlguard classifier (port its test cases first), reads in a real READ ONLY transaction (pg,
mysql, sqlite; mssql relies on the classifier), audit log, tunnels (ssh / kube / command, global
config only, opened on first use), `describe as: "ts"`.
Drop: `fields` projection (the Code Mode script projects), TOON in tool results (only matters for
direct calls; revisit as a gateway-level text renderer if direct calls matter).

### bash / rtk

No free-form shell in `ot`: it would bypass OpenCode's shell permission prompts for every agent.
Instead `run` exposes **tasks declared in `.ot.toml`** (fixed argv templates with typed params,
timeout, output filter). `rtk` needs no integration: a task can be `["rtk", "test", "cargo",
"test", "-p", "{crate}"]`. Shell work that does not need batching stays on OpenCode's `shell` tool.

Tests got their own extension first (`test`, Dec 2026), since they are the task agents run most
and the one whose log wastes the most tokens. Each suite is a fixed argv with a runner (`django`,
`pytest`, `vitest`, `cargo`) that picks the parser; the agent adds only labels (checked: never a
flag, no whitespace). `test_run_write` returns status, counts and the failures (id, kind,
file:line inside the project, first useful line); `test_failure` gives one traceback from the
saved run; `test_last` re-reads it. `only_failed` turns the last failures into runner labels and
`changed` takes labels from a declared argv (e.g. a script mapping the diff to test modules).
Trusted config only, like `django`. Still open: streaming partial results, keeping the partial
output of a run that times out, killing a runner's whole process group, more runners (jest,
go test, nextest) and `run` for non-test tasks.

## open-sc migration

Generic tools move into `ot` builtins; open-sc keeps only what is about the SimCity original.

| open-sc tool | goes to |
|---|---|
| `rs_symbols`, `rs_definition`, `rs_references`, `rs_hover`, `rs_callers` (tools/lsp.py) | `ot` `lsp` |
| `rs_grep` (ast-grep subprocess) | `ot` `ast` |
| `server_info` | dropped (gateway concern; `ot tools` + load errors on stderr) |
| `fn`, `calls`, `callers`, `class`, `disasm` (idx.py) | open-sc extension `opensc` |
| `trace_ls`, `trace_pair`, `trace_gaps`, `trace_callers` (trace.py) | `opensc` |
| `oracle_call`, `oracle_fns` (tools/oracle_call.py) | `opensc` |
| `assets` (opensc-sim-cli packages --json), `test_status` (verify.py) | `opensc` |

Done (Dec 2026). The `opensc` extension (`tools/opensc-ot`) is a small Rust binary beside the open-sc workspace (rmcp + `ot-core`), mounted by
`ot` as an external extension (`.ot.toml` in open-sc). First version calls the existing CLIs with
`--json` and returns typed structs; pure SQL lookups (`calls`, `callers`, `class`, `trace_gaps`)
can move to `rusqlite` on `oracle/recomp_index.sqlite` later for speed.

Removed from open-sc: `tools/mcp_server.py`, `tools/mcptools/`, `tools/test_mcp_server.py`,
`tools/lsp.py`. Kept: `idx.py`, `trace.py`, `verify.py` (CLIs used by humans, CI and skills) and
`oracle_call.py` (the oracle harness, `oracle/harness/diff_*.py`, drives it). Docs, skills and
agents now name `tools.ot.*`; the reviewer agent denies `ot_*_write`.

## Order

1. ✓ External extensions in `ot` (+ tool-list cache).
2. ✓ `opensc` extension in open-sc; switch open-sc `opencode.json` to `ot`; delete the Python MCP
   server; update docs/skills/agents.
3. ✓ `ast`, `lsp` (closes the generic half of open-sc).
4. ✓ `db` (sqlguard tests first), `git`; ✓ `test` (declared suites); `run` (other tasks from
   `.ot.toml`) still open.
5. ✓ `docker`, `django`; `py` covered by generic tools (`lsp_source`, `git_changes`, `lsp_*`, an
   `ast_grep` import query). The earlier Python MCP server is retired (Dec 2026).
6. ✓ `vue` (component libraries, API, examples, raw-UI check).
- Trust: the global config's `trust = [...]` lists projects whose `.ot.toml` may run programs or
  use secrets; untrusted project files can only lower privileges.
