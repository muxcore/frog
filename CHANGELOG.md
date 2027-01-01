# Changelog

All notable changes to frog are documented here.

## [0.21.0] - 2027-01-01

### Added
- Expanded `F6` Performance & DBA Dashboard with engine-separated diagnostic,
  OS/HA, and Oracle Exadata views:
  - **Oracle (21 views)** grouped into `CORE`, `DIAG`, `OS/HA`, and `EXADATA`:
    - Diagnostics (no Diagnostics/Tuning Pack required): Live System Metrics
      (`v$sysmetric` 60s rates, fallback `v$sysstat`), DB Time Model
      (`v$sys_time_model`), Active TEMP Segment Usage (`v$tempseg_usage`,
      fallback `v$sort_segment`), and Resource Limits & High-Water Marks
      (`v$resource_limit`).
    - OS & RAC/HA: Host OS CPU, Load & Memory (`v$osstat`, fallback
      `SYS_CONTEXT('USERENV', ...)`), and RAC / HA Cluster Nodes & Session Load
      (`gv$instance` + `gv$session`, fallback `SYS_CONTEXT`).
    - Oracle Exadata: Smart Scan Offload by SQL (`v$sql` offload eligible,
      returned & interconnect MB + `offload_saved_pct`), Offload / Storage
      Index / Flash Cache Totals (`v$sysstat`), Exadata Cell Wait Events
      (`v$system_event`), Storage Cells (`v$cell`, manual-only), and Cell I/O
      Reasons (`v$cell_ioreason`, manual-only, fallback `v$sysstat`).
  - **PostgreSQL (18 views)** grouped into `CORE`, `DIAG`, and `OS/HA`:
    - Diagnostics & Storage: Low-Level I/O Profile (`pg_stat_io` PG 16+,
      fallback `pg_stat_database`), Checkpointer & Bgwriter Health
      (`pg_stat_checkpointer` PG 17+, fallback `pg_stat_bgwriter`), WAL
      Generation & Buffer Pressure (`pg_stat_wal` PG 14+, fallback WAL
      `pg_settings`), Live Maintenance Progress (`pg_stat_progress_vacuum` /
      `create_index` / `analyze`, fallback `pg_stat_progress_vacuum`), Unused &
      Low-Usage Indexes (`pg_stat_user_indexes`, manual-only), and Lock Summary
      by Type & Mode (`pg_locks`).
    - OS & HA / Replication: HA Role, Replication Lag & Slots (standby-safe
      `pg_stat_replication` + `pg_replication_slots`, fallback HA role &
      uptime) and Host OS Metrics via EDB `system_stats` extension (gracefully
      falling back to native PostgreSQL server info, uptime, version, and temp
      spill when the extension is absent).
  - `[` / `]` hotkeys in `F6` to jump directly between query categories, vertical
    scrollbar on the query list, category badges, and inline bars for new
    metrics (`OFFLOAD_SAVED_PCT`, `ELIGIBLE_MB`, `LAG_MB`, `UTIL_PCT`, etc.).
- Expanded `F2` Session Browser to 11 sortable columns with horizontal
  scrolling (`←`/`→`, `h`/`l`, `Shift+Scroll`, and trackpad horizontal scroll):
  - Shows sign-on **`OS User`** (Oracle `v$session.osuser` / Postgres GSSAPI
    principal or mTLS `client_dn`), sign-on **`Machine`** (Oracle
    `v$session.machine` / Postgres `client_hostname` or `client_addr`),
    **`RAC/Node`** / **`HA Node`** (Oracle `inst_id:instance_name@host_name`
    via `gv$session` + `gv$instance` with automatic fallback to local
    `v$session` + `SYS_CONTEXT`, and Postgres `PRIMARY`/`STANDBY@server_addr`),
    and **`Service`** / **`Type`** (Oracle `service_name` / Postgres
    `backend_type`).
  - Cross-node Oracle `GV$SQL` lookup by `INST_ID` (with `V$SQL` fallback) when
    inspecting session SQL on another RAC node.

### Changed
- `F6` live auto-refresh (`a`) now respects per-query `allow_auto_refresh` so
  heavy / cell-interconnect views (`V$CELL`, `V$CELL_IOREASON`, `SIZE`, `UIDX`)
  still update the top telemetry strip (`auto:snap-only(a)`) without polling
  heavy storage queries automatically.
- `F6` privilege/compatibility fallback now also catches `ORA-00904`, `42703`,
  and `42883` (missing column/function/extension) and displays a PostgreSQL
  `GRANT pg_monitor` hint on `42501` permission errors.
- `F2` Session Browser computes column widths across the full filtered/sorted
  list so widths stay stable while scrolling vertically, clamps right-scroll
  when all columns already fit, and labels Oracle local fallback as
  `v$session (local)`.

### Fixed
- Aligned `F6` auto-refresh status label (`auto:30s(a)`) with the actual 30s
  refresh interval.
- Prevented Oracle `GV$SQL` → `V$SQL` SQL lookup fallback from returning a
  stale `GV$SQL` privilege error when `V$SQL` executes cleanly with zero rows.
- Restricted PostgreSQL `F2` session-list fallback to SQLSTATEs `42703`,
  `42P01`, `42883`, and `42501` so connection loss or query cancellations are
  never masked.

## [0.20.0] - 2026-12-22

### Added
- Streaming CSV export triggered by pressing `e` when focused on a table
  (both in the main Query view `Results` pane and in the `F12` DB Explorer):
  - Pre-export row counting and sample-based file size estimation (samples up
    to 200 rows / 2 MiB, reports exact size for small tables without an extra
    `COUNT(*)`, or runs `COUNT(*)` and displays row count, average row size,
    and approximate file size before export begins).
  - Centered two-step modal popup: **Step 1 — CSV Delimiter** (`,`, `;`, `\t`,
    `|`, or custom character, recalculating estimated size live) followed by
    **Step 2 — Output file name** (editable path with `~/` expansion,
    overwrite warning, and validation), responsive compact layout on short
    terminals, animated progress bar, and clean cancellation (`Esc`/`Ctrl+C`).
  - Bounded-memory streaming for arbitrarily large tables: Oracle streams via
    `prefetch_rows(1000)` + 64 KiB `BufWriter` with zero per-row `Vec`
    allocations; PostgreSQL streams via `COPY (...) TO STDOUT` over a 64 KiB
    buffer (with bounded `NO SCROLL CURSOR` fallback for non-ASCII delimiters
    or duplicate column names), writing to a hidden sibling temp file and
    atomically renaming on completion.
  - Consistent CSV formatting across locales: numbers and PostgreSQL `money`
    always export with `.` decimal separators (stripping thousands grouping),
    `DATE`/`TIMESTAMP` columns export as `YYYY-MM-DD`, and `NULL` exports as
    an empty field without mutating session NLS/`DateStyle` settings.

### Changed
- `scripts/release.sh` now packages each architecture as a single
  `dist/frog-<arch>.tar.gz` archive containing both `frog-<arch>` and
  `keybindings.yml` (dropped redundant `.zip` and bare `.gz` assets).

### Fixed
- `Ctrl+Z` suspend (`SIGTSTP`) now signals the entire foreground process group
  (`kill(0, SIGTSTP)`) instead of only `frog`'s own PID, fixing hangs when
  launched via `cargo run` or wrapper scripts, and unblocks/restores `SIG_DFL`
  if a foreign library installed a custom handler.
- Non-paginatable statements (`SHOW`, `EXPLAIN`, `DESCRIBE`,
  `DML ... RETURNING`, `SELECT ... FOR UPDATE`) now clear `last_sql` so
  neither `Ctrl+F` paging nor Results CSV export can run a stale earlier
  query.
- In-memory CSV exports (disconnected or non-re-runnable results) now restore
  SQL `NULL`s to empty fields and preserve untruncated values up to 4 MiB,
  showing a warning in the popup when rows or cells are partial.
- Synchronized CSV export cancellation via `ExportCancelGate` so cancelling an
  export never interrupts a prior or subsequent query, and ensured quit cleans
  up any lingering `.frog.*.tmp` staging files.

## [0.19.0] - 2026-12-18

### Added
- Customizable keybindings via `keybindings.yml` (`~/.config/frog/keybindings.yml`
  or `.yaml`, or `--keybindings <PATH>` / `FROG_KEYBINDINGS`). A fully
  commented default template (`keybindings.yml`) is bundled inside each
  release `.zip` (`dist/frog-<arch>.zip`), documented in `frog --help`, and
  referenced in the `F1` help screen. Supports `global`, `query`, `ctrl_x`,
  and `editor` sections, single strings or lists, and `"none"` / `[]` to
  disable actions.
- Emacs-style editor navigation, region marking, kills, and undo/redo:
  - File bounds: `Ctrl+Home` / `Alt+<` (start) and `Ctrl+End` / `Alt+>` (end),
    with `REPORT_ALTERNATE_KEYS` enabled under Kitty keyboard protocol plus
    `Alt+Shift+,` / `Alt+Shift+.` fallbacks.
  - Persistent Emacs mark: `Ctrl+X Space` / `Ctrl+X m` (move to extend
    region), `Shift+` movement selection, `Alt+W` copy region & clear mark,
    `Ctrl+G` cancel mark, and `Backspace`/`Delete`/typing replacement.
    Selection highlight now also renders in `Mouse:OFF` (no-gutter) mode.
  - Kills saved to clipboard/copy buffer with consecutive accumulation:
    `Ctrl+K` (kill line), `Alt+K` / `Ctrl+Delete` / `Alt+Delete` (kill word
    forward), and `Alt+Backspace` / `Ctrl+Backspace` (kill word backward).
  - Undo/redo: `Ctrl+/` / `Ctrl+_` / `Ctrl+X u` (undo, including `0x1F`
    `Ctrl+7` decoding in `crossterm`), `Ctrl+?` / `Ctrl+Alt+_` / `Ctrl+X U`
    (redo), and classic Emacs `Ctrl+G` undo-direction reversal.
- Disk I/O throughput fields and sparkline series (`io_read_bytes_per_sec`,
  `io_write_bytes_per_sec`, `io_total_kbps_series`) in `PerfSnapshot` /
  `PerfHistory`.

### Changed
- `F3` SQL History `Enter` now inserts the selected statement at the current
  cursor position (as a single undoable edit, replacing any active selection)
  when a file is open, instead of overwriting the whole file. Scratch buffers
  still replace editor text as before.
- `scripts/release.sh` now builds and uploads `dist/frog-<arch>.zip` bundles
  containing both `frog-<arch>` and `keybindings.yml` alongside the `.gz`
  binaries.
- Updated stale `F6` performance auto-refresh labels from `5s` to `30s`.

### Performance
- Eliminated unconditional 20 Hz idle redraws with dirty-flag tracking
  (`dirty` / `ui_dirty` / `has_pending_work`), relaxing idle polling to
  200 ms.
- Dropped `?1003h` mouse hover tracking (keeping `?1000h`, `?1002h`,
  `?1006h`) and ignored `Moved` events so mouse hover no longer floods SSH
  with redraws or splits unbracketed paste bursts.
- Wrapped stdout in a 64 KB `BufWriter`, added synchronized output
  (`BeginSynchronizedUpdate` / `EndSynchronizedUpdate`), fixed double
  `needs_clear` repaints on resize/resume, batched terminal mode changes via
  `queue!`, skipped the Kitty keyboard probe over SSH/non-Kitty `$TERM`s,
  coalesced unbracketed paste bursts across non-key events, and lowered
  `MAX_OSC52_BYTES` to `74_994` (~100 KB base64).
- Routed paginatable initial queries through `execute_query_paged(sql, 0,
  initial_limit)` so Postgres no longer buffers unbounded tables on page 1.
- Moved `conn.cancel_query()` and stale `conn.close()` off the UI thread and
  allowed `Esc`/`Ctrl+C` to cancel active `paging` fetches.
- Configured Oracle `.prefetch_rows(...)` / `.fetch_array_size(...)` across
  queries and catalog scans, switched hot Postgres queries to 1-RTT
  `query_typed()`, and set Linux `tcp_user_timeout(30s)`.
- Added 200 ms debounce + `explorer_latest_seq` stale-skip for `F12` DB
  Explorer detail loads, and capped `BLOB`, `BYTEA`, and `CHARACTER VARYING`
  in preview SQL.
- Cached `SqlEditor::current_statement_rows`, `max_line_width`, transposed
  `QueryRow` (`refresh_transpose_cache`), and `help_lines()`; switched
  `undo_stack` to `VecDeque` with pre-clone dedup, `insert_str` to `O(N)`
  `Vec::splice`, `explorer_visible_rows` ancestor marking to `O(N)`, editor
  selection rendering to ≤3 slice spans, and added zero-alloc fast paths for
  `clean_cell_cow`, ASCII case-insensitive search, `dired` sorting/extension
  checks, and capped startup history loading.

## [0.18.0] - 2026-12-14

### Added
- Toad-style environment coloring (`FROG_COLOR` in `.env` or environment,
  `--color` CLI flag, per-connection/UI `color:` in `config.yml`, and
  `:color <name|none>` at runtime): draws a colored outer border around the
  app (top/bottom only in `Mouse:OFF` mode so native drag-select stays
  clean), plus matching tab bar and status bar mode badge accents. Supports
  named colors (`red`, `green`, `blue`, `yellow`, `cyan`, `magenta`/`purple`,
  `orange`, `white`, `gray`, `light-*`/`bright-*`), `#RRGGBB` hex, and
  `none`/`off`.
- Lightweight `mg`-style dired directory browser inside the SQL editor pane
  (`Ctrl+X d` / `Ctrl+X Ctrl+D`, `:dired [path]`, or opening a directory via
  `Ctrl+X Ctrl+F` / `:e <dir>`): browse with `n`/`p`/`j`/`k`/`↑`/`↓`/`PgUp`/
  `PgDn`/`Home`/`End`, open files or descend into directories with `Enter`/
  `f`/`e`/`o` (or mouse double-click), go to parent with `^`/`Backspace`,
  refresh with `g`/`r`, toggle hidden dotfiles with `.`, and close with
  `q`/`Esc`/`Ctrl+G`.
- Emacs/`mg`-style `Ctrl+X k` (`kill-buffer`): closes dired when active, or
  closes the open file and resets the SQL editor buffer. When the buffer has
  unsaved changes, prompts `Save '<name>' before killing buffer? [y]es · [n]o
  · [c]ancel` (`y` saves and kills, `n` discards and kills, `c`/`Esc`/`Ctrl+G`
  cancels).
- Emacs/`mg`-style minibuffer file prompts (`Find file: <dir>/` for
  `Ctrl+X Ctrl+F` and `Write file: <dir>/` for `Ctrl+X Ctrl+S` on untitled /
  `Ctrl+X Ctrl+W`) without `: e ` / `: w ` command prefixes. Pressing `Enter`
  on a directory (or immediately on `Ctrl+X Ctrl+F`) opens dired in that
  directory.

### Changed
- File open (`Ctrl+X Ctrl+F` / `:e`), file save (`Ctrl+X Ctrl+S` /
  `Ctrl+X Ctrl+W` / `:w`), and dired (`Ctrl+X d`) now share a per-session
  synced working directory (`file_dir`) instead of resolving relative save
  paths against frog's startup directory.

## [0.17.2] - 2026-12-12

### Added
- `--no-mouse` / `FROG_NO_MOUSE` / `defaults.mouse_capture: false` in
  `config.yml`: start with mouse capture OFF for terminal-native
  drag-select copy and right-click paste over SSH/proxies (toggle anytime
  with `Alt+M`).
- Right-click paste in the SQL editor (PuTTY/mintty muscle memory): reads
  the OS clipboard (or frog's copy buffer) when available.

### Fixed
- Mouse OFF now auto-hides the sidebar (gutter was already hidden) so a
  multi-line native drag-select never sweeps across sidebar text; focus
  moves out of the sidebar and the editor goes full-width. Status bar
  reads `Mouse:OFF (Alt+M on, native copy)`.
- OSC52 passthrough distinguishes `tmux` (`TMUX`) from GNU `screen`
  (`STY`): screen gets plain DCS wrapping instead of the `tmux;` prefix,
  so copy over screen/proxies lands on the local clipboard.
- Oracle F2 Explain on non-explainable statements (`BEGIN`/`DECLARE`
  PL/SQL blocks, `CALL`, `ALTER`/`DROP`/`TRUNCATE`/`GRANT`/`REVOKE`/
  `COMMIT`/`ROLLBACK` and other DDL/session-control) now shows a clear
  `No execution plan available: session … is running a …` notice instead
  of failing with `ORA-00905: missing keyword` on `EXPLAIN PLAN FOR`.
- `DBMS_XPLAN.DISPLAY_CURSOR` soft-error detection no longer echoes the
  session SQL text — only the diagnostic line(s) (`has no select
  privilege`, `cannot fetch plan`, `cannot be found`, `no longer in
  cursor cache`).
- Borderless (Mouse:OFF) editor no longer draws a horizontal scrollbar;
  F4/F2 plan-pane errors wrap instead of clipping.

## [0.17.1] - 2026-12-09

### Fixed
- F2 session Explain on Oracle now reads the actual cached execution plan
  via `DBMS_XPLAN.DISPLAY_CURSOR(sql_id, sql_child_number)` (TOAD-style)
  instead of re-parsing with `EXPLAIN PLAN FOR`. This works across schemas,
  privilege levels, long SQL (>2 KB display truncation) and bind types
  where re-parsing fails. Falls back to `EXPLAIN PLAN FOR` on the full,
  untruncated `V$SQL.SQL_FULLTEXT` when the cursor aged out or
  `DISPLAY_CURSOR` is unavailable, with a combined error naming both
  reasons (e.g. missing `SELECT` on `V$SQL_PLAN` vs. failed fallback).
- `v$session` list now also fetches `SQL_CHILD_NUMBER` (`DbSessionInfo`
  carries it; Postgres sets `None`) so the exact child cursor is explained;
  a missing/invalidated child retries with any cached child before the
  `EXPLAIN PLAN` fallback.
- `DBMS_XPLAN.DISPLAY_CURSOR` "soft errors" (1–3 diagnostic rows instead of
  an `ORA-` error when the plan aged out or the user lacks `V$SQL_PLAN`
  privileges) are detected so the fallback runs instead of showing a
  bogus one-line plan.

## [0.17.0] - 2026-12-06

### Security
- Untrusted `./.env` can no longer supply `FROG_CLIPBOARD_CMD` (shell-command
  execution) or `FROG_CONFIG` (config-file redirection). Clipboard helper
  precedence is now real-env `FROG_CLIPBOARD_CMD` > `config.yml`
  `defaults.clipboard_command`.
- Connect-descriptor isolation: when the backend differs from the descriptor,
  its endpoint, user, password and `sslmode` are dropped so credentials never
  leak across backends. `PGPASSWORD` no longer falls back to `ORACLE_PASSWORD`
  and vice versa.
- `Debug` output for `ConnectionEntry` / `ConnectionParams` redacts passwords
  (`[REDACTED]`).
- `.env` with credentials and loose permissions warns (`chmod 600` hint);
  non-regular `.env` files (FIFO/device) are ignored; quoted values may carry
  trailing `#` comments.

### Fixed
- Postgres TLS fails closed: unknown `PGSSLMODE` is an error instead of silent
  plaintext; `?sslmode=` in `DATABASE_URL` / `-d` URLs is honored (was silently
  ignored); the TLS attempt uses `SslMode::Require` so a `N` to `SSLRequest`
  can't silently downgrade `require`/`verify-*` (MITM); `verify-full` checks CA
  chain + hostname, `verify-ca` checks chain only, `require`/`prefer`/`allow`
  encrypt without rejecting self-signed certs (libpq semantics). Per-connection
  `sslmode:` in `config.yml` supported.
- Oracle autocommit moved off ODPI-C onto the wrapper: `EXPLAIN PLAN` +
  `DBMS_XPLAN.DISPLAY` no longer wipes its own `ON COMMIT DELETE ROWS`
  `PLAN_TABLE$`; DML commits explicitly, explain cleans up then commits, and
  mid-stream fetch errors / `ORA-01013` cancellations are never returned as
  partial rows. Fixed `ALL_COL_COMMENTS` (`:3`/`:4`) and synonym (`:3`) bind
  counts.
- Pagination safety: `FOR UPDATE` / `FOR SHARE` / `FOR NO KEY UPDATE` /
  `FOR KEY SHARE`, data-modifying CTEs (`WITH d AS (DELETE … RETURNING *)`),
  and `SELECT … INTO` are never wrapped in a paging subquery; `RETURNING`
  detection ignores quoted identifiers.
- Statement splitter: standalone `BEGIN` / `BEGIN TRANSACTION|WORK|…` is a
  Postgres transaction start (3 statements, not one PL/SQL block);
  comment-led PL/SQL (`-- header` before `BEGIN…END;`) stays one statement;
  head detection strips leading comments. `WITH RECURSIVE` CTE names complete.
- Editor/TUI: mid-char cursor floors to char boundaries (no panic on `é`);
  `set_text` normalizes `CRLF`/`CR`; new single-undo `insert_str` (tab→spaces,
  controls dropped) and `Ctrl+U` `clear_line`; paste in Help/History/F2/F4/F6/F12
  no longer mutates the hidden SQL buffer; search clamp honors
  transpose/`diff_only`; mouse-resize guards terminal width `0`; maximized pane
  zeroes hidden areas.
- Script includes: non-regular files rejected, 2 MB cap enforced pre-read, and
  a 5000-statement expansion cap stops diamond `@`/`@@` fan-out OOM. History
  compaction uses `O_EXCL` + `0600` unique temps (no symlink clobber, never
  world-readable); reverse-diagonal drag selections normalize columns.
- DDL target extraction no longer panics on unterminated multibyte block
  comments (`/* 你好`, `/*+ 日本語`).
- `--max-rows` precedence is CLI > real env > `.env` > `config.yml defaults` >
  built-in `1000` (invalid values warn); `--no-autocommit` / `autocommit:`
  default honored from config.

## [0.16.0] - 2026-12-06

### Changed
- Wire diet: halve bytes over the wire (single squashed commit).
  - Connection: per-host:port TLS probe cache kills the wasted second handshake on `prefer`/`allow` reconnects; `connect_timeout` 10s→5s; every TEXT/CLOB display value capped at `FROG_MAX_VALUE_BYTES` (default 2000) with `[…truncated N bytes]` marker, heavy dictionary fetches use SQL-side `SUBSTR`/`LEFT` so the saving happens server-side.
  - F2 session browser: 250ms debounce on cursor/filter/sort (only the settled row hits the wire), 1KB SQL preview (`SUBSTR`/`LEFT(…,1000)`, full text on Enter/EXPLAIN only), Postgres list pruned to `LEFT(query,40)`, default refresh 60s→180s (`0` still disables).
  - Paging + DDL: default `--max-rows`/`FROG_MAX_ROWS` 10000→1000, hard page cap 500 rows, first page doubles as initial display (no `COUNT(*)`); F12 previews project columns and truncate LOBs to 1k; Oracle DDL batches FK targets into one `IN()` query, index defs into 3 queries, comments into one `UNION ALL` (with `SUBSTR` caps); `ALL_SOURCE` 10000→1000 lines; object lists 20000→5000; F4 reuses cached DDL (`r` forces refetch).
  - F6 perf + metadata: `PERF_AUTO_REFRESH_SECS` 5s→30s, rows 200→100, per-session privilege-fallback cache (one query per tick instead of two on unprivileged sessions), snapshot skipped when F6 hidden; metadata lazy (no `ALL_OBJECTS`/`pg_class` scan at connect), caps 20k→5k objects / 100k→20k columns (env-overridable via `FROG_META_MAX_OBJECTS` / `FROG_META_MAX_COLUMNS`), TTL 600s→1800s, server-side `LIKE 'prefix%'` pushdown.
  - Steady-state estimate: F2 scroll ~99% less, wide results ~80% less, full-table fetches ~10× smaller, live F6 ~10–12× fewer bytes/min — comfortably past the 50% goal.

## [0.15.0] - 2026-12-03

### Fixed
- SQL splitter honors `''` / `""` doubled escapes (no more split inside string literals/identifiers); `word_before` floors to char boundaries; plain statements skip the PL/SQL re-tokenize pass.
- Completion insert now goes through undo (undoable, marks buffer dirty); stale popups and out-of-range editor rows can't panic; command-bar confirm only answers `y/Y/Enter`/`n/N/Esc` instead of wiping the typed command on any key.
- History marker lines inside SQL are escaped (no more split entries); compaction is temp-file + fsync + rename with unique names and `0o600`.
- File open rejects non-UTF8 strictly and re-checks the 2 MB cap after read; save writes through symlinks (incl. dangling), uses unique temp names, fsyncs before rename and preserves mode.
- Explorer render uses `.get()` chains (stale async indices show `…`, never panic); completion popup bounds-checked; `Ctrl+G` restores a clamped cursor column.
- Connect-string parsing trims `KEY = VAL` spacing, warns on invalid `PORT`/URL ports, trims password separators; explicit `*_PASSWORD` env beats connect-string passwords per documented precedence.
- `DATABASE_URL`/connect-string garbage no longer forces the Oracle backend; Postgres prefers `PG*` vars and Oracle prefers `ORACLE_*` (explicit CLI still wins outright).
- Postgres TLS: `.env` `PGSSLMODE` honored, unknown modes warn instead of silent plaintext, `?sslmode=` in URLs warns, `prefer`/`allow` no longer fall back to plaintext on auth errors.
- Paged queries refuse to wrap non-subquery statements; page append updates byte/total accounting, rejects stale offsets and keeps orphaned pages instead of dropping rows; `last_sql` cleared on DML/DDL; `max_history=0` guarded; `active_idx` clamped.
- `config.yml`/`config.yaml` fallback tries both files; invalid `FROG_MAX_ROWS` / session-refresh values warn; config-hint empty-env check fixed.
- Search stepping no longer steals pane focus; results scroll clamped to loaded data; DDL comment dead-zone fixed to half-open; ambiguous 4+-part standalone targets return `None`.
- `is_query_sql_for(Postgres)` detects `RETURNING` via token scan (string/comment safe); dotenv strips unquoted inline comments, handles `export<TAB>`, dedupes keys, caps file size, and treats empty real env as absent.

## [0.14.0] - 2026-12-02

### Added
- Differences-only view for transposed results: `Alt+D` (or `:diff [on|off]`)
  keeps just the original columns whose values are not identical across the
  loaded rows, leaving the `Column | Row 1 | Row 2 …` header in place. It is a
  pure view filter (copy, search, mouse selection and paging follow it), and
  pressing `Alt+D` from the normal view turns the transpose on as well.

## [0.13.0] - 2026-12-01

### Added
- SQL editor file open/save: `Ctrl+X Ctrl+F` open, `Ctrl+X Ctrl+S` save,
  `Ctrl+X Ctrl+W` save-as, `Ctrl+X Ctrl+N` new scratch buffer (or the
  command bar: `e <path>`, `w [<path>]`, `saveas <path>`, `new`, `wq`).
  The editor title, tab and status bar show the file name, and dirty buffers
  get a `*` marker. Saves are atomic (temp + rename), write through symlinks
  and preserve the original file mode; files over 2 MB and binary files are
  rejected with a clear message.
- Unsaved-work guards: `Ctrl+Q` and `Ctrl+W` ask for a second press when any
  tab is dirty, and `:e`/`:new` require a repeat press before discarding.
- Excel-style result transpose: `Alt+T` or `:transpose [on|off]` shows the
  original column names down the first column and each loaded row as a
  subsequent column (`Column | Row 1 | Row 2 …`). It uses only rows already
  loaded from memory; existing scroll clamping handles very wide tables.
  Render (all three formats), `Ctrl+Y`, drag-selection copy, `Ctrl+S` search
  and mouse hit-testing all follow the transposed view.

### Changed
- `Ctrl+Z` is now normal Linux job control: it suspends frog to the shell
  (`fg` resumes; raw mode is torn down and restored around the stop).
  Zoom/maximize is `F11` in every view (query, F2, F6, F12).
- Result search and copy follow the displayed orientation, so highlights and
  clipboard text always match the screen after a transpose.

### Fixed
- The `Ctrl+X` file prefix is ignored outside the query view, so it can no
  longer wipe the editor from F1/F2/F6/F12, the DDL view or a dialog.
- Resuming after `Ctrl+Z` respects the user's `Alt+M` choice instead of
  silently re-enabling mouse capture.
- Scrolling a transposed result no longer triggers hidden server-side page
  fetches (`Ctrl+F` still pages explicitly).
- Transposed paging keeps the source `page_offset`/`page_size`, so the
  "load more" footer and `[END]` indicator stay accurate.
- `:w!` is a normal force-save (previously it demanded a path like save-as).
- A pending second `Ctrl+Q`/`Ctrl+W` confirmation is cleared by a successful
  save/open/new, so later quits always re-check the dirty state.

## [0.12.2] - 2026-12-01

### Fixed
- `F2` session browser no longer flickers on sessions without `SQL_ID`
  (idle sessions): the Current-SQL and Explain panes previously bounced
  between `Loading…` states because every frame retried the failing load.
  The failed row is now recorded (`plan_sql_error`) and auto-load is guarded
  by the row label, so idle rows show a stable `-- No current SQL: …` /
  `No SQL to EXPLAIN (idle): …` message until the cursor moves or `r` retries.
- Postgres TLS no longer requires system `libssl`/`libcrypto` to start:
  `native-tls` now builds with `vendored`, so the binary has no dynamic
  `libssl.so`/`libcrypto.so` dependency and starts on minimal servers.
  TLS works via the bundled OpenSSL; if connector init still fails, `require`
  reports `TLS not supported on this system (libssl/libcrypto missing…)`
  while plaintext (`disable`) keeps working.

### Added
- TLS capability notice in the UI (red when unsupported): new line in the
  `F1` help popup and a hint in the `Ctrl+O` Postgres connection dialog
  showing `TLS status: available` or bold-red `TLS NOT SUPPORTED — …`.

## [0.12.1] - 2026-11-28

### Fixed
- `F4` Object DDL viewer now highlights I-search (`Ctrl+S`) hits: every
  match gets the yellow tint and the current match gets the green cursor
  tint, matching the editor/results highlighting (previously the view only
  scrolled with no visible highlight). Works in both bordered and
  `Mouse:OFF` native-copy modes and follows `ddl_hscroll`.

## [0.12.0] - 2026-11-27

### Added
- Saved-connection picker: `-c/--connection NAME` (`FROG_CONNECTION` env/`.env`)
  selects a `config.yml` `connections[]` entry as a per-setting fallback tier;
  `Alt+N`/`Alt+P` in `Ctrl+O` cycles the list. Startup warns on unknown names.
- Postgres TLS via `PGSSLMODE` (`FROG_SSLMODE` alias):
  `disable|prefer|allow|require|verify-ca|verify-full` (default `disable`;
  `prefer`/`allow` fall back to plaintext). Cancel-query uses TLS when connected
  over TLS; connect-error hints point at `PGSSLMODE`.
- SQL editor undo/redo (`Alt+Z` / `Alt+Shift+Z`, 100-step history) and
  Emacs-style word jumps (`Ctrl+Left/Right` in the editor, `Alt+B`/`Alt+F`
  everywhere; `Alt+Left/Right` still switches tabs).
- Editor horizontal scrolling: long lines scroll sideways with a scrollbar;
  cursor, click/drag, completion popup and `Shift+wheel` follow the viewport.
- Mouse: click the tab bar to switch tabs, wheel scrolls the editor, and the
  editor/results splitter drags to resize. Help no longer advertises hover-focus.

### Fixed
- `F2` session browser and `F12` explorer structure loads (schemas, groups,
  objects, columns) now run on background workers: arrow keys, expands and
  auto-refresh never block the UI thread, with stale-response dropping and
  `⟳` loading indicators.
- First-keypress swallow removed: dismissing the startup splash now processes
  the same key (e.g. `Ctrl+O`, `F2`) instead of eating it.
- `Ctrl+W` on a tab with SQL/running query now asks for a second press within
  5s instead of closing immediately.

## [0.11.0] - 2026-11-27

### Fixed
- `F3` History browser now scrolls: the viewport tracks `history_cursor`
  (newest entry visible on open), with `Up/Down`/`j`/`k`, `PgUp`/`PgDn`,
  `Home`/`End`, mouse wheel and click-to-select, a `[i/N]` counter and a
  scrollbar. `F1`/startup Help scrolls the same way (`Up/Down`/`j`/`k`,
  `PgUp`/`PgDn`/`Home`/`End`, wheel) instead of clipping past the first
  screen, and all Help lines are searchable via `Ctrl+S`.
- Command bar (`Ctrl+:`) no longer swallows unknown-command errors: the
  bar stays open with the typed text and shows the inline `⚠ Unknown
  command` hint until edited or dismissed with `Esc`.
- `@subdir/script.sql` nested `@@` includes now resolve relative to the
  including script's directory (previously a top-level `@file` lost its
  parent dir and nested `@@part.sql` resolved against CWD).
- `Ctrl+O` (`Esc`) cancels cleanly: the dialog snapshot is restored, and
  the sidebar, completion engine and `F12` previews now follow the live
  connection's backend/endpoint instead of unsubmitted dialog edits.
- Postgres honors `--no-autocommit` / `FROG_NO_AUTOCOMMIT`: mutating
  statements open an implicit `BEGIN` until `COMMIT`/`ROLLBACK` (with
  auto-rollback of an empty transaction when the first statement fails),
  while plain `SELECT`s and non-transactional commands (`VACUUM`,
  `CREATE INDEX CONCURRENTLY`, `CREATE DATABASE`, …) run outside a
  transaction.
- SQL statement splitter is scope-aware: named `END <label>;` endings,
  internal `CASE ... END;` and nested `BEGIN ... END;` blocks, package
  spec/body subprograms and `CREATE TYPE ... AS ENUM/OBJECT` no longer
  split prematurely or swallow the next query; Postgres `E'...'` escaped
  quotes are handled.
- SQL history is per-user (`~/.local/state/frog/frog_history.txt`,
  overridable via `FROG_HISTORY_FILE`, legacy binary-adjacent file kept
  as a read fallback) with strict timestamp-marker parsing, `0o700`/`0o600`
  permissions and 2 MB / 1000-entry compaction.
- `.env` now accepts `FROG_CLIPBOARD_CMD` as documented.
- Quoted / mixed-case Oracle identifiers work in `F12` and `F4`
  (dictionary binds keep exact case; `SELECT *` previews and sequence DDL
  quote via `ora_ident`).
- Postgres connect strings percent-decode URL-encoded credentials/hosts/
  dbnames and parse bracketed IPv6 hosts (`[::1]`, `[::1]:5432`).
- `--max-rows` is honored on the first page, not just on pagination.

### Fixed
- Search visibility on limited terminals (git-bash/mintty, jump proxies
  that strip 24-bit color): Markdown and ASCII result formats now
  highlight matches like the Table format does (previously only the
  Table format highlighted, so searching there looked broken); other
  matches are black-on-yellow, the current match is black-on-green +
  bold + underline, distinct from the cyan drag-selection. All styles
  use 4-bit ANSI colors so they survive restricted palettes.
- The search bar now shows a short snippet of the current match
  (`3/12 ▸ …`), so the aim is readable even where in-view highlighting
  can't be seen.
- Ghost characters after terminal resizes/moves or view switches: the
  app now repaints fully on `Resize` events and clears the content area
  whenever the fullscreen view changes.

## [0.10.0] - 2026-11-25

### Added
- **Emacs-style incremental search (`Ctrl+S`)**: I-search in the current
  view — SQL editor, result table, `F12` explorer (tree + detail
  preview/DDL), `F2` sessions (list/SQL/plan), `F4` DDL, `F6` perf
  (queries/results/SQL), history and help. Type to jump live,
  `Ctrl+S` / `Ctrl+R` steps next/previous (with wrap notice), `Enter` /
  `Esc` keeps the match, `Ctrl+G` aborts back to the pre-search cursor.
  Smart-case (all-lowercase queries match case-insensitively), editor
  substring and result-cell highlighting, paste lands in the query.

## [0.9.0] - 2026-11-24

### Added
- **Toad-style `F4` Object Describe / DDL viewer**: press `F4` with the cursor
  on any object name in the SQL editor (table, index, view, materialized view,
  sequence, package, procedure, function, trigger, type, or synonym) — or on
  any object in the `F12` DB explorer — to inspect its resolved metadata and
  full DDL script in a syntax-highlighted viewer.
  - Context-aware SQL target extraction: resolves `schema.object`, aliases and
    `alias.column` / `table.column` references back to their base relation,
    Oracle optimizer hints (`/*+ INDEX(e idx_name) */`), `package.member`
    calls, private/`PUBLIC` synonyms (emitting both the `CREATE SYNONYM` and
    underlying object DDL), and `search_path` objects on Postgres.
  - Rich Toad-grade table & object DDL on both Oracle and Postgres: column-aligned
    `CREATE TABLE` with exact lengths/precision/scale, `DEFAULT` / `IDENTITY`
    clauses, `PRIMARY KEY` / `UNIQUE` / `FOREIGN KEY` / `CHECK` constraints,
    partition keys, secondary/bitmap/function-based `CREATE INDEX` statements,
    table/column `COMMENT`s, full `PACKAGE` + `PACKAGE BODY` source, and all
    overloads for Postgres routines.
  - Actions inside `F4`: `Ctrl+C` / `Ctrl+Y` / `c` copies the DDL, `Enter` /
    `i` loads it into the SQL editor, `n` opens it in a new session tab, `r`
    reloads from the catalog, `Alt+M` (`Mouse:OFF`) hides borders and line
    numbers for clean terminal drag-copy, and `F4` / `Esc` returns to your
    prior view (`Query` or `F12` Explorer).
- **`F6` Performance & DBA Dashboard (`btop` + Toad style)**: dedicated
  database health and diagnostics view with lightweight terminal graphics for
  both Oracle and Postgres:
  - Top 4-card live telemetry strip with rolling `Sparkline`s (`▁▂▃▅▇`),
    sub-character smooth Unicode fractional bars (`█████▋░░`), active/total
    session load, blocking lock alerts, proportional multi-color CPU/Wait
    Class stacked bars, and SGA+PGA / Buffer Cache Hit gauges.
  - 10 curated DBA diagnostic queries per backend: blocking & waiting locks,
    top CPU consuming sessions, top SQL by CPU/elapsed time (`v$sql` /
    `pg_stat_statements` with automatic live-activity fallback), memory
    overview (SGA/PGA & `pg_settings`/buffer cache), top PGA memory sessions /
    idle-in-transaction sessions, wait event bottlenecks, long operations /
    storage & tablespace usage (with `USER_*` privilege fallback), I/O heavy
    SQL / sequential scan analysis, and active transactions / dead-tuple
    autovacuum health.
  - Inline high-resolution Unicode bar graphics inside percentage and resource
    metric cells (`SHARE_PCT`, `USED_PCT`, `CACHE_HIT_PCT`, `CPU_SEC`,
    `PGA_MB`, `WAIT_SECS`, …).
  - Controls inside `F6`: `1`–`0` or `↑`/`↓` picks a query (rapid cursor moves
    skip superseded DB executions), `Enter`/`r` runs, `R`/`F5` refreshes
    telemetry + query, `a` toggles 5-second live `btop` auto-refresh, `v`
    toggles the underlying diagnostic SQL preview, `s`/`i` sends the SQL to
    the editor, `n` opens it in a new session tab, `Tab` switches panes, and
    `Ctrl+Z`/`F11` zooms the focused pane.

## [0.8.2] - 2026-11-23

### Added
- Layered clipboard copy (drag-release, `Ctrl+C`, `Ctrl+Y`, `Alt+Y`):
  arboard first, then an external helper when the OS clipboard is not
  reachable — `win32yank.exe` / `clip.exe` on WSL/Windows, `wl-copy` /
  `xclip` / `xsel` / `pbcopy` on desktops — and OSC52 for SSH. A custom
  bridge can be plugged in with `FROG_CLIPBOARD_CMD` (env or `.env`) or
  `defaults.clipboard_command` in `config.yml` (text on stdin). The
  status line now names the backend that worked.
- Clearer copy hint over SSH: when only OSC52 was available, point at
  Shift+drag (the terminal's own copy-on-select) and at mintty's
  `AllowSetSelection` / Git Bash's `ssh` (Windows `ssh.exe` blocks OSC52).

### Fixed
- The OS clipboard handle is now created once and kept for the whole
  session. On X11/Wayland the clipboard content is served by a background
  thread owned by that handle, so creating it, setting the text and
  dropping it immediately could leave the clipboard empty (unless a
  clipboard manager grabbed the text first). Pasting and middle-click
  reads reuse the same handle instead of reconnecting.
- Pasting into the result table over git-bash/mintty (or any terminal or
  proxy that doesn't emit bracketed paste): a paste arrives as a burst of
  key events, and those were handled one by one, so text was silently
  dropped while the table/sidebar had focus, pasted tabs cycled focus and
  pasted newlines could run a statement. Bursts are now reassembled into a
  single paste, and typing or pasting while a read-only pane is focused
  moves focus to the SQL editor.

## [0.8.1] - 2026-11-22

### Fixed
- Terminal recovery on panic or early startup failure: an RAII terminal
  guard and panic hook now unconditionally restore raw mode, alternate
  screen, mouse capture, bracketed paste, and Kitty keyboard flags.
- Connection lifecycle & race safety: background connects now carry a
  per-session `conn_seq` token and register in `conn_map` on the main
  loop, closing superseded, replaced, or post-tab-close DB handles
  promptly so sessions never leak or overwrite a newer connection.
- Thread-safe `F2` / `F12` catalog queries: synchronous UI queries now
  fail fast while a user query is running and serialize on `exec_lock`
  (with mutex poison recovery), preventing concurrent ODPI-C calls and
  UI freezes.
- Multi-statement script state (`F5`): `pending_query` stays active
  across all statements in a script (keeping the `RUNNING` indicator and
  `Esc`/`Ctrl+C` cancellation working past statement 1) and drains up to
  32 results per frame.
- Oracle pagination & `RN` column preservation: `WITH` CTE pagination no
  longer strips real user columns named `RN` on page 2+, recognizes
  multiline `WITH` headers, uses saturating bounds, and renames the
  internal `ROWNUM` helper column to `FROG_RN__` to avoid `ORA-00918`.
- Safe pagination tracking & transaction commands: `INSERT`/`UPDATE`/
  `DELETE ... RETURNING`, `EXPLAIN`, and `SHOW` no longer overwrite
  `last_sql` for scroll pagination; `COMMIT`/`ROLLBACK` now tolerate
  leading SQL comments and trailing `;`.
- SQL splitter & UTF-8 cursor positioning: `statement_ranges` now
  respects Oracle `q'[...]'` alternative quotes and Postgres `$$...$$` /
  `$tag$...$tag$` dollar-quoted blocks/functions; fixed editor terminal
  cursor display-width alignment on multi-byte characters, clamped
  `ConnectionDialog::cursor_right`, and aligned masked password cursors
  by character index.

## [0.8.0] - 2026-11-20

### Fixed
- Editor crash on multi-byte border glyphs: vertical cursor move onto a
  line starting with `│` left the byte column mid-char, then `Delete` /
  `Backspace` panicked (`byte index 1 is not a char boundary`). All
  cursor setters now snap to char boundaries; added regression test.
- Result table string handling: column widths are content-based
  (header-only widths truncated long strings), embedded newlines/tabs
  in values are collapsed to single-line cells, Markdown export escapes
  pipes.
- Result scrolling parity across formats: Markdown/ASCII now use the
  same responsive column window as Table (no more fixed 10-col slice),
  correct per-format pane sizing, `▲▼◀▶` + scrollbars in every title,
  and scroll offsets are clamped into the loaded data each frame so
  overscrolling past the end can't wedge the opposite direction in any
  format. Fresh results also reset the column offset.
- Fixed paste-after-copy over SSH: the copy rides OSC52 to the *local*
  terminal but arboard only reads the *remote* clipboard, so a table
  just copied could never be pasted back. Every in-app copy is now also
  remembered internally and used when the OS clipboard is unavailable.

### Added
- Mouse:OFF native-copy mode renders the editor borderless with no
  gutter, so terminal drag-select copies clean SQL without `│`/`─`
  border junk (`Alt+M` restores).
- Explicit keyboard paste: `Ctrl+V` / `Shift+Ins` pastes the OS
  clipboard via the bracketed-paste path in editor, dialog and command
  bar, with capture ON or OFF; `Shift+wheel` scrolls result columns.
- Responsive table on big monitors: sidebar share is capped as the
  terminal widens (25% → 20/15/12%), so extra width goes to result
  columns; the column viewport fits the pane instead of a fixed 10-col
  slice, with leftover space distributed across columns. Short screens
  shrink the editor so results keep ~8 rows.
- Overflow signals beyond counts: `◀`/`▶` and `▲`/`▼` arrows in the
  result title plus vertical/horizontal scrollbars.
- In-editor drag selection with mouse capture ON: dragging across SQL
  text highlights it and auto-copies to the clipboard on release (OS +
  OSC52, so it works over SSH with no terminal-native selection or
  Mouse:OFF toggle needed). `Ctrl+C` copies the active selection when
  no query is running, typing/pasting replaces the selection, `Esc`
  clears it.
- `Ctrl+C` is now the standard copy key when no query is running (cancel
  still wins mid-query): same contextual copy as `Ctrl+Y` — selection
  first, else the statement/table the focused pane shows. `Ctrl+V`
  pastes the OS clipboard, falling back to frog's own copy buffer.
- Header-row selection: dragging from the header selects column names
  (highlighted in place); every table copy automatically includes the
  header row. The title shows the range (`[sel hdr c1-3]`,
  `[sel hdr-5 c2-4]`).
- `Ctrl+Y` is now contextual: in Results it copies the table
  drag-selection (or the full table), in the Editor the drag-selection
  (or the SQL statement at the cursor) — one copy key driven by focus.
  `Alt+Y` remains as the explicit copy-SQL key.
- Table drag-selection in every result format (Table, Markdown, ASCII):
  dragging highlights exactly the selected cells and copies on release
  in the view's own format — TSV (header + rows, no borders) in Table,
  Markdown with its `|` vertical lines kept in Markdown, the ASCII grid
  in ASCII. Works with mouse capture ON over SSH (OS clipboard + OSC52);
  `Ctrl+C` copies it when no query runs, `Esc` clears it, and the title
  shows the selected range (`[sel r3-5 c2-4]`).
- ARM builds: `scripts/build-old-glibc.sh` takes an arch (`x86_64` /
  `aarch64`, host arch by default) and produces `dist/frog-<arch>`;
  `scripts/release.sh` builds and publishes both (`frog-x86_64.gz`,
  `frog-aarch64.gz`), single-arch via `FROG_ARCHES="x86_64"`.

## [0.5.8] - 2026-11-13

### Added
- Toad-style SQL completion popup in the editor (`Ctrl+Space`, `Ctrl+.`
  fallback): alias → columns, schema → objects, table → columns, plus
  keywords/functions and identifiers already in the statement. `↑`/`↓`/
  `PgUp`/`PgDn` select, `Enter`/`Tab` insert, `Esc` closes.
- Background completion metadata: cached per session (schemas → object names
  → columns of referenced tables) with TTL, stale-while-revalidate and DDL
  invalidation. Keystrokes only read memory; catalog queries never run on the
  UI thread. Oracle uses `USER_TAB_COLUMNS` for the current schema and batched
  `ALL_TAB_COLUMNS` for others; Postgres resolves refs with `to_regclass` and
  fetches all requested tables in one `unnest … WITH ORDINALITY` query.
- `docs/sql-completion.md`: research notes, design and phased plan.

## [0.5.7] - 2026-10-22

### Added
- F12 DB explorer pane controls: `Tab` switches focus between the
  Objects tree and the Detail pane, `Ctrl+Z`/`F11` zooms the focused
  pane, and `Alt+Up`/`Down` resizes the split (mouse click focuses too).
- F12 detail pane scrolls like the result viewer/editor: `Up`/`Down`
  (or `j`/`k`) and `PgUp`/`PgDn` scroll rows/text, `Left`/`Right`
  (`h`/`l`) scroll preview columns, `Home` resets, wheel scrolls and
  `Shift+wheel`/horizontal wheel scrolls preview columns.
- Pagination for F12 previews: scrolling into the last few rows appends
  the next 20-row page in place (`Ctrl+F` fetches one explicitly), on
  both Oracle and Postgres. The main result viewer now also auto-fetches
  its next page when scrolling near the end, keeping the existing rows
  visible while the page loads.
- F2 session browser: the Current SQL pane now scrolls (wrapped) instead
  of clipping a long statement, and the Explain plan pane scrolls both
  vertically and horizontally. Scrolling follows the focused pane
  (`Tab` to switch): `↑`/`↓`/`PgUp`/`PgDn`, `Home`/`End` for top/bottom,
  `←`/`→` for plan sideways, and the mouse wheel scrolls the pane under
  the pointer (Shift+wheel scrolls the plan sideways).

## [0.5.6] - 2026-10-16

### Added
- F2 session viewer: `Alt+Up`/`Down` now grows/shrinks the focused
  pane, so `Current SQL` (and the explain plan) can be extended
  directly with the same keys as the query tab — `Tab` to focus,
  `Alt+Up` to grow, `Ctrl+Z`/`F11` to zoom. `Ctrl+Up`/`Down` still
  sizes SQL directly; pane titles and the status bar show the hints.
- `scripts/release.sh`: one-command old-glibc build + GitHub release
  refresh — calls `scripts/build-old-glibc.sh`, gzips `dist/frog`
  and creates (or refreshes) the version release with the gzipped
  binary as asset.

## [0.5.5] - 2026-10-15

### Added
- F2 session viewer pane layout matches the query tab: `Tab` cycles
  focus List/SQL/Plan, `Ctrl+Z`/`F11` maximizes the focused pane,
  `Alt+Up`/`Down` grows/shrinks the focused pane (so List, Current
  SQL and Plan can each be extended), `Ctrl+Up`/`Down` sizes SQL
  directly, mouse click focuses, drag on a horizontal splitter
  resizes, wheel scrolls list/plan.

## [0.5.0] - 2026-10-10

### Added
- `Alt+Y` copies the SQL statement at cursor to clipboard (built from
  the editor buffer, so line numbers can never leak in).
- Clipboard OSC52 fallback: `Ctrl+Y` / `Alt+Y` try the OS clipboard
  first, then OSC52, so copy lands on the local clipboard over SSH /
  headless (tmux needs `set -g set-clipboard on`, mintty needs
  `AllowSetSelection=true`).
- `Alt+M` toggles mouse capture (plain `ESC m` survives
  git-bash/mintty and jump-host proxies where `Ctrl+M` arrives as
  Enter). While `OFF` the editor gutter is hidden so a native
  drag-select copies clean SQL; status bar and editor title show the
  state.
- Paste hardening for git-bash/mintty (no bracketed paste): input
  queue is drained each frame so multi-KB pastes land quickly;
  `CRLF`/`CR`-only breaks normalized, pasted tabs expand to spaces.

### Fixed
- Kitty keyboard enhancements are only requested when the terminal
  reports support.
- Middle-click paste over SSH with no X display hints at
  `Shift+Ins` / `Ctrl+Shift+V` instead of failing silently.

## [0.4.0] - 2026-10-05

### Added
- F2 session browser: `a` toggles the ACTIVE-only filter (press again to
  show all), `s` cycles the sort column across all 8 visible columns
  (then back to DB order), `S` toggles sort direction. The header shows
  ▲/▼ on the sorted column and the title bar shows filter/sort state.

### Docs
- Keybinding docs synced for consistency across README, in-app help
  (F1), editor title and session browser title: execute statement is
  `Ctrl+Enter / Alt+Enter / Ctrl+J / F8 / F9`, run script is
  `F5 / Ctrl+R`, `Ctrl+D` cycles Table → Markdown → ASCII, session
  browser lists `Enter`/`e`, `r`, `R`/`F5`, `a`, `s`/`S` everywhere.

## [0.3.1] - 2026-10-02

### Added
- Configurable F2 session browser auto-refresh: `--session-refresh-secs`
  / `FROG_SESSION_REFRESH_SECS` (`FROG_SESSION_REFRESH` alias) / `.env`
  (same keys) / `config.yml` `defaults.session_refresh_secs`
  (`session_refresh` alias). Default 60s, `0` disables auto-refresh.
- Manual F2 list refresh with `R` / `F5` (`r` still reloads the row SQL);
  title bar shows interval and age (e.g. `auto 60s · 12s ago · R refresh`).
- Editor title now shows `Ctrl+Enter/F9` for running a statement;
  help lists `Ctrl+Enter / Alt+Enter / F8 / F9` (some terminals swallow
  `Ctrl+Enter`).

### Fixed
- F2 session list is now cached with TTL and refreshed on open / interval /
  manual key instead of querying `v$session` / `pg_stat_activity` on every
  UI frame and cursor move.

## [0.3.0] - 2026-09-27

- Added F12 database navigator (schema → type folders, 20-row preview,
  DDL/source detail).
- Version bump to 0.3.0.

## [0.2.0] - 2026-09-26

- Postgres alpha support (`--db-type postgres`, `PG*` env vars,
  `postgres://` URLs, `pg_stat_activity` browser, `LIMIT`/`OFFSET` paging).
- Per-setting precedence fix: CLI flag > env var > `.env` > default;
  connect descriptor belongs to its backend. Numeric parsing fixes.

## [0.1.0] - 2026-08-01

- Initial Oracle terminal client (tabs, SQL editor, result viewer,
  background execution, `v$session` browser, connection dialog).
