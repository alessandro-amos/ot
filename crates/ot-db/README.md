# ot-db

`db` extension of `ot`: catalog, batched `describe`, guarded read-only `query`/`explain`, tiered
`exec`/`batch` (published as `db_exec_write`/`db_batch_write`) and tunnels, on Postgres, MySQL/MariaDB,
SQLite and SQL Server. Options and the trust rules for project files: `src/conn.rs`.

**Give it a read-only database role.** The classifier, READ ONLY transactions and tiers are fences
against mistakes and prompt injection, not a security boundary: a dialect corner, a server-side
function with side effects or a server setting (Postgres `standard_conforming_strings = off`) can
get past them, and SQL Server has no read-only transaction at all. A role that can only `SELECT`
(or a replica) is the guarantee; `prod = true` connections are never writable from `ot` either way.
