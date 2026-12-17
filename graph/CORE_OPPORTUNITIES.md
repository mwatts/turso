# Core Engine Opportunities Beyond `graph/*`

This document lists seven additions outside `graph/*` that add high value to Turso as a whole (SQLite, PostgreSQL, Graph, and future frontends) and simplify or accelerate `graph/*`.
Each section records the current gap in `core/` or surrounding crates, the project-wide benefit, the graph-specific impact, and the verified status in `tursodatabase/turso` branches, pull requests, and issues (audited against `main` @ `d301b04a9` and GitHub on 2026-12-17).

## Summary Matrix
| # | Capability | Primary Area | Upstream Status (`tursodatabase/turso`) |
|---|---|---|---|
| 1 | FTS v2 `json_fields` on JSONB `BLOB` columns | `core/index_method/fts/` | **Not started** (TEXT-only landed in PR `#9331`; MVCC gap in `#7800`) |
| 2 | Production ANN vector `IndexMethod` + missing vector ops | `core/vector/`, `core/index_method/` | **Proposed only** (open issues `#832`, `#6566`; no active ANN PR) |
| 3 | Mixed-AST `Expr::TypedCall` lowering | `core/translate/expr/` | **In progress for PG only** (merged `#13342`, `#13424`; open `#13425`, `#12622`, `#12621`) |
| 4 | Per-table change tokens & async attached VTabs | `core/vtab.rs`, `core/lib.rs` | **Partial** (`DialectHost` async VTabs merged in `#9539`; no attach/token PR) |
| 5 | Recursive CTE `SEARCH`/`CYCLE` & correlated CTEs | `core/translate/` | **In progress (perf)** (open `#12350`, `#12355`, `#12169`; no `SEARCH`/`CYCLE` PR) |
| 6 | Compiled-VDBE IVM with custom types & live streams | `core/incremental/` | **In progress (adjacent)** (open DBSP PR `#13813`; open custom-type bugs `#10257`, `#11034`) |
| 7 | Shared temporal/duration crate & multi-frontend SDK hook | `bindings/rust`, `serverless/rust`, `cli/` | **Early PG-only work** (merged `#13695`; open `#12638`; no SDK hook) |

## 1. FTS v2 `json_fields` Support for JSONB `BLOB` Columns
**Current gap:** `core/index_method/fts/mod.rs` indexes JSON fields only from `TEXT` columns and ignores JSONB `BLOB` columns.
**Project-wide value:** SQLite JSONB tables, PostgreSQL `jsonb` columns, and document stores can attach Tantivy FTS v2 indexes directly without duplicating JSON into `TEXT` columns.
**Graph value:** `graph/frontend/src/fts.rs` can drop its `g_<graph>_fts_*` managed companion tables and mutation sync code. FTS indexes will attach directly to `g_<graph>_nodes(props)` and `g_<graph>_edges(props)`.
**Upstream status:** **Not started.**
- **Merged:** PR `#9331` (`fts-json-fields`) added native Tantivy queries on JSON `TEXT` fields.
- **Open related issues:** Issue `#7800` tracks custom index modules (Tantivy FTS and vector) in MVCC mode. Issues `#10880`, `#10879`, and `#10997` track FTS column/table rename and statement-journal interactions.
- **Open related PRs and branches:** PR `#12425` (branch `claude/jsonb-contains-in-indexes`) lets core select `@>` in JSONB indexes and generated columns. Active `fts/*` branches (`fts/async-tantivy`, `fts/async-directory`, `fts/async-fst-traversal`) focus on async I/O. No issue or branch adds JSONB `BLOB` support to FTS `json_fields`.

## 2. Production ANN Vector `IndexMethod` and Missing Vector Primitives
**Current gap:** `core/vector/mod.rs` and `core/function.rs` expose SimSIMD-accelerated `vector_distance_cos`, `vector_distance_l2`, `vector_distance_dot`, `vector_distance_jaccard`, `vector_slice`, `vector_concat`, and `vector_extract`. Only a prototype sparse index exists in `core/index_method/toy_vector_sparse_ivf.rs`. Core lacks a production dense ANN index (`USING hnsw` or `USING diskann`) and lacks `vector_dims`, `vector_norm`, `l2_normalize`, `l1_distance`, `binary_quantize`, and element-wise `+`/`-`/`*`.
**Project-wide value:** SQLite, PostgreSQL (`pgvector`), and Graph all gain sub-linear `ORDER BY col <=> ? LIMIT k` execution through Turso's existing `IndexMethod` planner hook, plus complete vector scalar parity.
**Graph value:** `graph/frontend/src/functions/stats.rs` and `graph/frontend/src/functions/cypher_ops.rs` can delete `cypher_vector_op` and `try_vector_elemwise`. Embedding similarity queries (`ORDER BY m.embedding <=> $q LIMIT 10`) switch from full table scans to indexed ANN lookups.
**Upstream status:** **Proposed in issues; no active implementation PR.**
- **Merged:** PR `#798` and PR `#902` (`core-vector`) moved vector primitives into `core/`. PR `#12884` cleaned up `toy_vector_sparse_ivf.rs`.
- **Open issues:** Issue `#832` tracks DiskANN vector search. Issue `#6566` proposes RaBitQ vector quantization and indexing. Issue `#7800` tracks MVCC support for custom index modules.
- **Closed context:** Issue `#3778` prioritized SIMD brute-force search first, and Issue `#8235` clarified ANN differences from legacy libSQL.
- **Missing upstream:** No open issue or PR implements a dense ANN `IndexMethod` or adds `vector_dims`, `vector_norm`, `l2_normalize`, `l1_distance`, `binary_quantize`, or vector arithmetic.

## 3. Generalize `Expr::TypedCall` Lowering for Non-PostgreSQL Dialects
**Current gap:** `core/translate/expr/translator.rs` (`translate_typed_call`) asserts that every argument to `ast::Expr::TypedCall` is `TypedConst`, `TypedCall`, `Column`, or `Register`. Frontends cannot mix `Expr::TypedCall` inside standard `turso_ast::Expr` trees.
**Project-wide value:** Any dialect or custom frontend can dispatch built-in functions by `FunctionId` and expose `DialectTyping` planner hooks (`comparison: Option<ast::Operator>`) without rewriting the entire expression AST into typed-only nodes.
**Graph value:** `DialectHost` can emit `Expr::TypedCall` directly for all 43 registered Cypher functions, avoiding string-name resolution at prepare time and enabling index seeks through `GraphDialectTyping`.
**Upstream status:** **Actively developed for PostgreSQL; not yet generalized for mixed ASTs.**
- **Merged:** PRs `#13342` (`pg-typing-hook`), `#13389` (`pg-typing-followup`), `#13424` (`pg-typed-comparisons`), `#13432` (`pg-boolean-test`), and `#13435` (`pg-expr-type`).
- **Open PRs:** PR `#13425` (`pg-typed-null-tests`), PR `#12622` (`typed-operands`), and PR `#12621` (`pg-resolver`).
- **Active branches:** `pg-typed-boolean-errors`, `pg-typed-domains`, `pg-typed-scalar-returns`, `pg-typed-subquery-columns`, and `typed-operands-small`.
- **Missing upstream:** No issue or PR relaxes the `translate_typed_call` argument assertion so non-PostgreSQL frontends can embed `Expr::TypedCall` in general `Expr` trees.

## 4. Per-Table Change Tokens and Cooperative Async Virtual Tables for Attached Connections
**Current gap:** `core/vtab.rs` keeps `VirtualTable::function` `pub(crate)`, so `Connection::register_internal_vtab` on an existing SQLite connection runs synchronous virtual tables only. `ConnectionHooks` and resumable `native_ext::VirtualTableCursor` (`Completion::new_yield()`) attach only at `Database::open` through a custom `Dialect`. Also, `Connection` exposes database-wide `total_changes()` and `PRAGMA data_version`, not per-table change counters.
**Project-wide value:** Any extension, secondary cache, or attached multi-model frontend on a plain SQLite `Connection` gains fine-grained table invalidation and non-blocking async virtual tables.
**Graph value:** `AttachHost` stops invalidating CSR snapshots when writes hit unrelated SQLite tables. It also reaches full async-yielding parity with `DialectHost` on `graph_expand`, which shrinks host-specific code in `graph/frontend`.
**Upstream status:** **Landed for `DialectHost`; not started for attached connections or per-table tokens.**
- **Merged:** PR `#9539` (`native-async-extensions`) and PR `#9541` (`native-extension-tests`) added resumable native Rust extensions on `Dialect`. PR `#10249` added session/transaction values and `ConnectionHooks`. PR `#13397` invalidated prepared statements on compile-time flag changes.
- **Unmerged branch:** `claude/dialect-catalog-remove-hooks` exists with no open PR.
- **Missing upstream:** No open issue or PR exposes async yielding through `register_internal_vtab` or adds a per-table `table_change_token(table)` API.

## 5. Recursive CTE `SEARCH`/`CYCLE` Clauses and Correlated CTE Support
**Current gap:** SQL CTEs inside correlated subqueries cannot reference outer query columns. Recursive CTEs also lack SQL-standard `SEARCH BREADTH/DEPTH FIRST` and `CYCLE ... SET ... USING ...` cycle-tracking clauses, which keeps multi-hop SQL walks `72x` to `1,152x` slower than CSR at 1–4 hops (`phase5_cte_vs_csr`).
**Project-wide value:** Accelerates SQLite and PostgreSQL hierarchical workloads (org charts, bills of material, DAG reachability) and closes SQL-standard gaps for `postgres/*`.
**Graph value:** Removes the `inline_with` derived-table workaround in `graph/frontend/src/lower/read/projection.rs` for correlated `EXISTS { ... WITH ... }` subqueries and lets deeper variable-length patterns stay in pure SQL without materializing a CSR snapshot.
**Upstream status:** **Active performance PRs open; `SEARCH`/`CYCLE` and outer-correlated CTE bodies not started.**
- **Open recursive CTE issues and PRs:** Issue `#8976` tracks slow recursive CTEs vs `sqlite3`. Issue `#12327` / PR `#12355` (`auto/12327-...`) keep the queued recursive row as one record. Issue `#12328` / PR `#12350` (`auto/12328-...`) enable automatic index searches in the recursive step.
- **Open correlated/reuse CTE issues and PRs:** Issues `#12540` and `#12819` track correlated subqueries re-running CTE bodies per outer row (`680 ms` vs `24 ms` in SQLite). Issue `#12820` tracks pruning unused CTE columns (`46 ms` vs `1.3 ms`). PR `#12169` (`auto/8108-...`) computes eligible CTEs once per statement.
- **Missing upstream:** No open issue or PR adds `SEARCH` / `CYCLE` syntax or allows CTE bodies to reference outer correlated columns.

## 6. Compiled-VDBE IVM with Custom Types and Live Views
**Current gap:** Compiled-VDBE incremental view maintenance (IVM) does not support custom-typed columns (one reason `g_<graph>_*` tables keep plain SQLite affinities, documented in `graph/frontend/src/schema_init.rs`).
**Project-wide value:** Unifies Turso's custom types (`CREATE TYPE` / PostgreSQL types) with live materialized views and streaming queries.
**Graph value:** Enables incrementally maintained graph projections (node degree caches, label counts, 2-hop rollups) inside Turso's VDBE IVM engine and allows optional custom types on graph columns without breaking IVM.
**Upstream status:** **Active adjacent IVM and custom-type work; custom-type + IVM blockers remain open.**
- **Open IVM PRs:** PR `#13813` (`lilienblum/dbsp-live-selects`) streams live `SELECT` patches with DBSP.
- **Closed earlier IVM PRs:** PR `#8015` (`ivm-vdbe-rewrite`) and PR `#4412` (`recursive-matviews`, recursive CTE materialized views) were closed without merge in those branches.
- **Open custom-type + IVM issues:** Issue `#10257` (encoded custom type `ADD COLUMN` in materialized views), Issue `#11034` (materialized view on numeric/array key collation failure), and Issue `#12205` (PostgreSQL views and materialized views).
- **Open custom-type cleanup PRs:** PR `#13861` (`remove-custom-types`) removes dead legacy custom-types flags while PR `#13851` (`pg-type-catalog`) persists user types in `pg_type` and PR `#13018` (`stored-values-comparisons`) compares custom types by stored value.

## 7. Shared Temporal/Duration Crate and Multi-Frontend SDK Hook
**Current gap:** `postgres/` and `graph/` maintain separate ISO-8601 / RFC 9557 calendar, timezone, and duration implementations (only the IANA database crate `turso_pg_tz` is shared). `bindings/rust`, `serverless/rust`, and `cli/` expose only the default SQLite frontend.
**Project-wide value:** A shared temporal/duration crate removes duplicate calendar and timezone math across frontends. A thin dialect/frontend attach hook in `bindings/rust`, `serverless/rust`, and `cli/` makes single-file multi-model databases (SQL + Graph + FTS + Vector) first-class for SDK users.
**Graph value:** `graph/frontend/src/functions/temporal/` can share core calendar/duration types with `postgres/`, and applications can run Cypher queries directly through `turso` SDK connections without a separate wrapper.
**Upstream status:** **PostgreSQL temporal work is active; no shared crate or multi-frontend SDK hook exists.**
- **Merged:** PR `#13695` (`pg-timezones`) added `TimeZone`, `AT TIME ZONE`, and zoned `date_trunc` in `postgres/`.
- **Open PRs and issues:** PR `#12638` (`pg-temporal-types`) stores PostgreSQL `date`, `timestamp`, and `timestamptz` as integers. Issue `#11936` tracks centralizing date/time type recognition. PR `#13465` (`postgres/remove-sqlite-fallback`) separates `PostgresDialect::parse`. PR `#13850` (`sdk-kit-interrupt-progress-status`) extends `sdk-kit` hooks.
- **Missing upstream:** No open issue or PR extracts a shared temporal/duration crate or exposes a dialect/frontend attach API in `bindings/rust`, `serverless/rust`, or `cli/`.

## Highest Immediate ROI
Items **#1 (FTS v2 on JSONB)** and **#2 (production ANN vector `IndexMethod` + missing vector ops)** give the highest return per line of `core/` change.
Both live cleanly inside `core/index_method/` and `core/vector/`, have clear upstream demand (Issues `#832`, `#6566`, `#7800`, PR `#9331`), benefit SQLite and PostgreSQL immediately, and let `graph/frontend` delete companion FTS tables and vector shims while gaining indexed ANN search.
