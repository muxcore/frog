# Frog

You occasionally need to ssh to a remote machine and debug some stuck session. You absolutely hate sqlplus visual (functionality is fine), I've got you:

Meet 'Frog' - A terminal-based Oracle + Postgres database client written in Rust — name inspired by Toad. Tmux, btop for UI.

**Before you start reading further: If you are against AI assisted development, look away. Otherwise continue.**

## Features

- **Multi-session tabs** — tmux-style windows with hover-to-focus and per-tab connections. `Ctrl+Z` suspends frog to the shell and `fg` brings it back with the terminal fully restored.
- **Oracle + Postgres** — pick the backend with `--db-type` or the `Type:` row in the connection dialog (`Ctrl+O`). Postgres needs no client libraries and TLS uses a vendored OpenSSL build, so frog starts even without a system `libssl`.
- **Embedded SQL editor** — real cursor movement, line numbers, statement-at-cursor highlighting, undo/redo, vertical scroll and wheel-based horizontal scroll for long lines. Open and save `.sql` files directly (`Ctrl+X Ctrl+F` / `Ctrl+X Ctrl+S`, or `:e` / `:w`): the title, tab and status bar show the file name, dirty buffers get a `*`, and unsaved work is guarded on quit, close, open and new. Saves are atomic, write through symlinks and preserve the original file mode.
- **Toad-style completion** — `Ctrl+Space` popup resolves aliases (`e.` → columns), schemas (`sc.` → tables/views), and tables; catalog metadata is cached and loaded in the background so typing never waits on the database.
- **Toad-style Object DDL (`F4`)** — press `F4` on any object under the cursor in the SQL editor (tables, indexes, views, matviews, packages, procedures, functions, sequences, triggers, synonyms — even `alias.column` or index names inside `/*+ INDEX(...) */` hints!) or in `F12` Explorer to inspect its full syntax-highlighted DDL (`Ctrl+C`/`Y` copies, `Enter`/`i` loads into editor, `n` opens in a new tab).
- **Performance & DBA Dashboard (`F6`)** — `btop`-inspired live health gauges, rolling activity sparklines, CPU/wait-class stacked bars, and 10 curated DBA diagnostic queries for Oracle & Postgres (blocking locks, top CPU sessions, top SQL, SGA/PGA & buffer cache memory, wait bottlenecks, tablespaces/storage, transactions/autovacuum) with inline `█████▋░░` cell graphics and one-key `s` to edit any diagnostic query in the SQL editor.
- **Result viewer** — pretty-printed tables (Table / Markdown / ASCII), 2D scrolling, clipboard copy, pagination, and an Excel-style **transpose** (`Alt+T` or `:transpose`) that shows the original column names down the first column and each loaded row as a subsequent column. Rendering, copy, drag-selection and incremental search all follow the displayed orientation. `Alt+D` (`:diff`) then hides every column whose values are identical across the loaded rows, so only the differences remain.
- **Session browser (F2)** — `v$session` / `pg_stat_activity` viewer. Pick a row to see its current SQL, `Enter` shows the explain plan (TOAD-style). Scroll/zoom the full SQL and plan panes, `a` filters ACTIVE sessions only, `s`/`S` sorts columns.
- **DB explorer (F12)** — schema → type folders (tables, views, matviews, indexes, sequences, …) with background loading, a paged result-style preview, and one-key `SELECT * FROM` or full DDL for the selected object.
- **Emacs-style incremental search** — `Ctrl+S` in the editor, results, explorer, session browser, DDL, performance, history and help; smart-case, with `Ctrl+S`/`Ctrl+R` to step and `Ctrl+G` to cancel.
- **SQL history** — persisted per user (`~/.local/state/frog/frog_history.txt` or `FROG_HISTORY_FILE`, with legacy fallback next to the binary) and browsable in-app (`F3`).
- **Background query execution** — queries run on a worker thread; kick a running query with `Ctrl+C`/`Esc`.
- **Mouse-friendly copy & paste** — drag-select and release to copy (in the editor or result table), middle-click paste, Shift+drag for terminal-native selection, and a mouse-capture toggle for tmux-style workflows. Clipboards work locally, over SSH (OSC52) and on WSL/Windows.
- **(experimental) sqlplus-style scripting** — run a `.sql` file with `@file.sql`; support nested includes with `@@rel/path.sql`.
- **`.env` support** — connection settings are also read from a `.env` file in the working directory (real environment variables take priority).

![Demo GIF](multimedia/tour.gif)

## Install

Prebuilt binaries for x86_64 and aarch64 are attached to every [GitHub release](https://github.com/muxcore/frog/releases):

```bash
# Pick the architecture of the machine that will run frog.
curl -L -o frog.tar.gz \
  https://github.com/muxcore/frog/releases/latest/download/frog-x86_64.tar.gz
tar -xzf frog.tar.gz
chmod +x frog-x86_64
mv frog-x86_64 ~/.local/bin/frog   # or anywhere on $PATH
# Optional: install the bundled default keybindings template
mkdir -p ~/.config/frog && mv keybindings.yml ~/.config/frog/

# Oracle still needs the matching-arch Instant Client at runtime:
export LD_LIBRARY_PATH=/path/to/instantclient:$LD_LIBRARY_PATH
frog --help
```

The release binaries are built in an Ubuntu 20.04 container, so they run on
glibc 2.34 servers (see [Building for older glibc](#building-for-older-glibc-containers)).
For ARM servers use `frog-aarch64.tar.gz` and the ARM64 Instant Client. On a
`DPI-1047` error, point `LD_LIBRARY_PATH` at the directory containing
`libclntsh.so`; some minimal systems also need `libaio` and `libgcc_s`.


## Requirements

- Rust toolchain (edition 2021).
- For Oracle: Oracle Instant Client (`libclntsh.so`) — the binary links against ODPI-C. On Arch install via AUR: `oracle-instantclient-basic`, then set `LD_LIBRARY_PATH` if you hit `DPI-1047`.
- For Postgres: nothing extra — the driver is pure Rust and TLS is built with a vendored OpenSSL, so no system `libssl`/`libcrypto` is required. Plaintext is the default; set `PGSSLMODE` when the server requires TLS.

## Build

```bash
cargo build --release
# Binary: ./target/release/frog
```

## Building for older glibc (containers)

### Why this is sometimes needed

A Rust binary is linked against the glibc of the machine that **built** it. If you
build on a distro with a newer glibc (e.g. glibc 2.43) and copy the binary to a
server with an older glibc (e.g. glibc 2.34), the loader aborts at startup with
something like:

```
version `GLIBC_2.39' not found (required by ./frog)
```

In frog's case the two extra symbol versions come from:

- `__isoc23_strtol` (needs glibc 2.38) — pulled in by compiling ODPI-C's `dpi.c`
  (`odpic-sys` uses `cc`) against current headers.
- `pidfd_getpid` / `pidfd_spawnp` (need glibc 2.39) — referenced by recent Rust `std`.

Since glibc symbol versions can't be retrofitted, the binary must be rebuilt on a
glibc that is **older than or equal to** the target server's. The scripts below do
exactly that inside a container based on Ubuntu 20.04 (glibc 2.31), which produces
a binary whose highest required symbol is `GLIBC_2.30` or lower — runnable on
glibc 2.34 servers.

> **Why not a fully static build?** ODPI-C `dlopen`s Oracle's `libclntsh.so` at
> runtime, and Oracle Instant Client only ships glibc-linked shared libraries. A
> fully static (musl) process cannot `dlopen` a glibc-linked `.so`, so a static
> frog would start but fail to connect (`DPI-1047`). A container build using an
> old glibc keeps normal dynamic linking, so `libclntsh.so` loads fine on the
> target server.
>
> Latest Oracle Instant Client (23) needs glibc ≥ 2.28, which the glibc-2.34
> server already satisfies, so using it doesn't raise the requirement.

### Usage

Requires [Docker](https://docs.docker.com/get-docker/).

```bash
# Build dist/frog-x86_64 (glibc <= 2.34 compatible, host arch by default)
./scripts/build-old-glibc.sh
./scripts/build-old-glibc.sh x86_64    # explicit
./scripts/build-old-glibc.sh aarch64   # ARM64 server build

# Remove everything the builds created (images, volumes, dist/)
./scripts/clean-old-glibc.sh
```

`build-old-glibc.sh` builds the binary, verifies with `objdump` that the highest
required GLIBC symbol is ≤ `2.34` (fail-fast otherwise), and writes the result to
`dist/frog-<arch>` (`frog-x86_64`, `frog-aarch64`). The produced binary is still
dynamically linked, so the server still needs Oracle Instant Client (`libclntsh.so`,
via `LD_LIBRARY_PATH`) and `libgcc_s` — in the **matching architecture** (ARM
servers need the ARM64 Instant Client).

`./scripts/release.sh` builds both architectures and publishes them as
`frog-x86_64.tar.gz` + `frog-aarch64.tar.gz` (each embedding `keybindings.yml`) on the GitHub release
(`FROG_ARCHES="x86_64"` limits it to one arch).

> **ARM builds on an x86_64 host** run the build container under QEMU emulation
> (slower, same result). The script probes for this and fails fast with setup
> instructions if emulation is missing (`tonistiigi/binfmt`); Docker Desktop
> includes it out of the box.

The scripts are opinionated (base image, target glibc, Rust toolchain) but easy to
tune — see the variables at the top of each script and `scripts/Dockerfile.oldglibc`.

## Run

```bash
# Oracle: CLI args
./target/release/frog -H localhost -P 1521 -S ORCL -U scott

# Oracle: env vars
export ORACLE_HOST=localhost ORACLE_PORT=1521 ORACLE_SERVICE=ORCL \
       ORACLE_USER=scott ORACLE_PASSWORD=tiger
./target/release/frog

# Oracle: connect string
./target/release/frog -d 'host=localhost;port=1521;service_name=ORCL;user=scott'

# Postgres: URL connect string
./target/release/frog -d 'postgres://scott:tiger@db1.local:5432/myapp'

# Postgres: CLI args
./target/release/frog --db-type postgres -H db1.local -D myapp -U scott

# Postgres: standard PG* env vars (frog picks postgres automatically
# when only PG* variables are set)
export FROG_DB_TYPE=postgres PGHOST=db1.local PGDATABASE=myapp \
       PGUSER=scott PGPASSWORD=tiger
./target/release/frog
```

All connection parameters can be supplied via CLI flags, environment variables, or the in-app connection dialog (`Ctrl+O`). Optional YAML config lives at `~/.config/frog/config.yml`.

### CLI flags

| Flag | Env / `.env` | Meaning |
|---|---|---|
| `-H`, `--host` | `ORACLE_HOST` / `PGHOST` | Database host |
| `-P`, `--port` | `ORACLE_PORT` / `PGPORT` | Port (default `1521` Oracle, `5432` Postgres) |
| `-S`, `--service` | `ORACLE_SERVICE` | Oracle service name |
| `-D`, `--database` | `PGDATABASE` | Postgres database (`-S` works as an alias when this is omitted) |
| `-U`, `--user` | `ORACLE_USER` / `PGUSER` | User name |
| `-d`, `--connect-string` | `ORACLE_CONNECT`, `DATABASE_URL` | Full `KEY=VAL` connect string or `postgres://…` URL; never overrides individual flags |
| `--db-type` | `FROG_DB_TYPE` | `oracle` (default) or `postgres` (`pg`/`postgresql` accepted) |
| `-c`, `--connection` | `FROG_CONNECTION` | Named entry from `config.yml` `connections[]` |
| `-f`, `--config` | `FROG_CONFIG` | Config file path (default `~/.config/frog/config.yml`) |
| `--max-rows` | `FROG_MAX_ROWS` | Maximum rows held in the result viewer (default `1000`) |
| `-n`, `--no-autocommit` | `FROG_NO_AUTOCOMMIT` | Start with autocommit off |
| `--session-refresh-secs` | `FROG_SESSION_REFRESH_SECS` | F2 auto-refresh interval in seconds (default `180`, `0` = manual only) |
| `-h`, `--help` / `-V`, `--version` | | Usage / version |

There is intentionally **no password flag** (it would leak via `ps`). Use
`ORACLE_PASSWORD` / `PGPASSWORD`, a `PASSWORD=` component or the user-info part
of a `postgres://` URL, or let frog prompt with echo off at startup. Passwords
are never written to disk.

### `.env` file

If a `.env` file exists in the directory frog is started from, its variables are used as a second-priority source — after real environment variables. Precedence per setting:

```
CLI flag  >  environment variable (ORACLE_* / PG* / FROG_* / DATABASE_URL)  >  .env  >  built-in default
```

Precedence is **per setting**: individual env vars/flags always beat the same field inside a connect string, no matter where the connect string came from. So real `PGHOST` beats `HOST=` inside a `.env` `ORACLE_CONNECT`. A connect descriptor also belongs to its backend: overriding `--db-type` drops the descriptor's host/port (names like service/database are kept, since `-S` doubles as a dbname alias).

Example `.env` (Oracle):

```bash
ORACLE_HOST=db1.local
ORACLE_PORT=1521
ORACLE_SERVICE=ORCL
ORACLE_USER=scott
ORACLE_PASSWORD=tiger
# or a full connect string instead of the individual fields:
# ORACLE_CONNECT=HOST=db1.local;PORT=1521;SERVICE_NAME=ORCL;USER=scott;PASSWORD=tiger
```

Example `.env` (Postgres):

```bash
FROG_DB_TYPE=postgres
PGHOST=db1.local
PGPORT=5432
PGDATABASE=myapp
PGUSER=scott
PGPASSWORD=tiger
# or a URL instead of the individual fields:
# ORACLE_CONNECT=postgres://scott:tiger@db1.local:5432/myapp
# (DATABASE_URL works as a fallback for ORACLE_CONNECT)
```

Supported keys: `ORACLE_CONNECT`, `DATABASE_URL`, `ORACLE_HOST`, `ORACLE_PORT`, `ORACLE_SERVICE`, `ORACLE_USER`, `ORACLE_PASSWORD`, `FROG_DB_TYPE`, `FROG_CONNECTION`, `FROG_CONFIG`, `FROG_MAX_ROWS`, `FROG_NO_AUTOCOMMIT`, `FROG_SESSION_REFRESH_SECS` (`FROG_SESSION_REFRESH` accepted as an alias), `FROG_CLIPBOARD_CMD`, `PGHOST`, `PGPORT`, `PGDATABASE`, `PGUSER`, `PGPASSWORD`, `PGSSLMODE`, `FROG_SSLMODE`, `FROG_MAX_VALUE_BYTES`. Comments (`#`) and quoted values are handled; keys already present in the environment keep their environment value and are reported as ignored. If `--db-type` is omitted, frog selects postgres when only `PG*` variables are set, otherwise oracle.

> **Dialog shows defaults?** The `.env` is read from the directory frog is *started* in — a `.env` elsewhere is ignored. If nothing configures the connection, frog prints `no connection settings from CLI flags, env vars or ./.env …` at startup and `frog --help` lists every variable it understands.

At startup frog prints one line summarizing what the `.env` contributed, for example:

```
frog: './.env': using ORACLE_USER, ORACLE_PASSWORD; ignored ORACLE_HOST (set in environment)
```

Opening the dialog with `Ctrl+O` **pre-fills its fields from the startup connection parameters** (CLI flags / `ORACLE_*`/`PG*` env vars / `.env` / `-d` connect string / `config.yml`). So if you launch with `ORACLE_HOST`/`ORACLE_SERVICE` set and type the user + password into the dialog, the host/port/service are already there — just fill in credentials and connect. You only need the user present if you want frog to auto-connect on startup.

Inside the dialog: the first row selects the backend (`Type: oracle/postgres` — `Space`/`Left`/`Right` toggles, `o`/`p` picks directly; switching updates the default port `1521`/`5432`). `Tab`/`Up`/`Down` switch fields (the current field is highlighted and shows a visible insertion cursor), `Left`/`Right`/`Home`/`End` move within the text, `Backspace`/`Delete` edit at the cursor, and `Ctrl+U` clears a field (handy for wiping a password that was pre-filled from `.env`). The port field accepts digits only. The third row is labeled `Service:` for Oracle and `Database:` for Postgres (`-S` and `-D`/`DATABASE=` are aliases for each other).

> **Passwords**: never pass a password on the command line (`-W` was removed so it can't leak via `ps`). FROG reads it from `ORACLE_PASSWORD` / `PGPASSWORD` (env or `.env`), a `PASSWORD=` connect-string component (or the `postgres://user:pass@…` URL), or prompts interactively (echo-off) at startup. Frog never persists passwords to disk.

## Keyboard Reference

| Key | Action |
|---|---|
| `Ctrl+Q` | Quit (press twice when any tab has unsaved changes; `Ctrl+X Ctrl+C` also quits) |
| `Ctrl+Z` | Suspend to the shell — `fg` resumes (normal Linux job control) |
| `Ctrl+T` / `Ctrl+W` | New / close session tab (`Ctrl+W` asks again when the editor has SQL or unsaved changes) |
| `Alt+1` … `Alt+9` | Switch to session tab n (or click the tab bar) |
| `Alt+Left` / `Alt+Right` | Previous / next session tab |
| `Tab` / `Shift+Tab` | Cycle focus: Editor → Results → Sidebar |
| `F11` | Zoom / restore the focused panel (query view and F2/F6/F12) |
| `Ctrl+B` | Toggle the connection/info sidebar |
| `Alt+Up` / `Alt+Down` | Grow / shrink the SQL editor (or drag the splitter) |
| `Ctrl+M` / `Alt+M` | Toggle mouse capture (tmux-style copy/paste mode) |
| `Ctrl+C` / `Esc` | Cancel the running query; otherwise copy the focused pane (selection, else statement/table) |
| `Ctrl+Y` | Contextual copy: table selection (else full table) in Results, selection (else statement) in the editor |
| `Alt+Y` | Copy the SQL statement at the cursor explicitly (never includes line numbers) |
| `Ctrl+V` / `Shift+Ins` | Paste (OS clipboard, else frog's copy buffer — works over SSH) |
| `Ctrl+S` | Incremental search in the current view: type to find, `Ctrl+S` next, `Ctrl+R` previous, `Enter`/`Esc` done, `Ctrl+G` cancel (smart-case: lowercase = case-insensitive) |
| `F1` | Help / welcome screen (scroll with `↑`/`↓` / `k`/`j`, `PgUp`/`PgDn`, `Home`/`End`; `Esc`/`F1`/`q` closes — the startup splash closes on any other key) |
| `Esc` / `q` | Leave a fullscreen view (F2/F3/F4/F6/F12) and return to the editor |
| Mouse | Click a tab to switch, click a panel to focus, drag splitters to resize, wheel to scroll, `Shift+wheel` sideways |

### SQL editor & execution

| Key | Action |
|---|---|
| `Ctrl+Enter` / `Alt+Enter` / `Ctrl+J` / `F8` / `F9` | Execute the statement at the cursor |
| `F5` / `Ctrl+R` | Run every statement as a script |
| `↑`/`↓`/`←`/`→`, `Home`/`End`, `PgUp`/`PgDn` | Move the cursor (`PgUp`/`PgDn` jump 10 lines) |
| `Ctrl+A` / `Ctrl+E` | Start / end of line (same as `Home` / `End`) |
| `Ctrl+Home` / `Ctrl+End` | Start / end of file (`Alt+<` / `Alt+>` also work) |
| `Ctrl+Left` / `Ctrl+Right` | Jump one word left / right (`Alt+B` / `Alt+F` also work) |
| `Ctrl+X Space` / `Ctrl+X m` | Toggle Emacs mark; move cursor to extend region (`Shift+` motions also select) |
| `Alt+W` / `Ctrl+G` | Copy active region & clear mark / cancel mark (`Backspace`, `Delete`, or typing replaces it) |
| `Ctrl+K` / `Ctrl+U` | Kill to end of line (copied to clipboard; consecutive kills append) / clear line |
| `Alt+K` / `Alt+Backspace` | Kill word forward / backward (`Ctrl+Delete`, `Alt+Delete`, `Ctrl+Backspace` also work) |
| `Delete` / `Backspace` | Delete a character |
| `Alt+Z` / `Ctrl+/` / `Ctrl+_` / `Ctrl+X u` | Undo (`Ctrl+G` right after undo reverses direction so the next undo redoes) |
| `Alt+Shift+Z` / `Ctrl+?` / `Ctrl+Alt+_` / `Ctrl+X U` | Redo |
| `Ctrl+Space` (`Ctrl+.` also accepted) | SQL completion popup: `↑`/`↓`/`PgUp`/`PgDn` select, `Enter`/`Tab` insert, `Esc` close |
| `F3` | SQL history (`↑`/`↓`/`k`/`j`/`PgUp`/`PgDn`/`Home`/`End` pick, `Enter` loads, `Esc`/`q` closes) |
| `F4` | Object DDL at the cursor (see F4 below) |
| `Shift+wheel` | Scroll long lines sideways |
| `Esc` | Clear the editor drag-selection |

### Files

The editor is also a small file editor. The title, tab and status bar show the
file name; dirty buffers get a `*`. Opening, `:new`, closing a tab and quitting
are guarded when the buffer has unsaved changes: press the key again within 5
seconds to discard. Files larger than 2 MB and binary files (NUL bytes) are
rejected. Saves are atomic (temp + rename), write through symlinks and keep the
original file mode.

| Key | Action |
|---|---|
| `Ctrl+X Ctrl+F` | Open a file into the editor (opens the command bar pre-filled with `e `) |
| `Ctrl+X Ctrl+S` | Save (an untitled buffer opens the command bar pre-filled with `w `) |
| `Ctrl+X Ctrl+W` | Save as (pre-fills the current path) |
| `Ctrl+X Ctrl+N` | New scratch buffer |
| `Ctrl+X Ctrl+G` / `Esc` | Cancel the armed `Ctrl+X` prefix |
| `Ctrl+X Ctrl+C` / `Ctrl+X Ctrl+Q` | Quit |
| `e <path>`, `open`, `re`, `read` | Open (command bar) |
| `w [<path>]`, `write`, `save`, `w!` | Save, or save-as when a path is given |
| `saveas <path>` / `save-as` | Save as |
| `new` / `enew` | New scratch buffer (guarded) |
| `wq [<path>]` | Save (when a path or associated file exists) then quit |
| `q` / `quit` | Quit (guarded when files are dirty) |

### Command bar (`Ctrl+:`)

| Command | Action |
|---|---|
| `e <path>` / `open` / `re` / `read` | Open a file into the editor |
| `w [<path>]` / `write` / `save` / `w!` | Save (path = save-as) |
| `saveas <path>` / `save-as` | Save as |
| `new` / `enew` | New scratch buffer (guarded) |
| `transpose [on\|off]` / `t` | Toggle or set the transposed result view |
| `diff [on\|off]` | Differences only: keep just the columns whose values differ between loaded rows (turns the transpose on if needed) |
| `q` / `quit` | Quit (guarded when files are dirty) |
| `wq [<path>]` | Save then quit |
| `@file.sql`, `@@relative/path.sql` | Run a script (`@@` resolves relative to the including file) |
| `clear` / `cls` | Clear the results |

### Results

| Key | Action |
|---|---|
| `↑`/`↓`/`←`/`→`, `PgUp`/`PgDn` | Scroll rows / columns |
| `Alt+T` | Transpose rows ↔ columns (Excel-style; only rows already loaded, no extra query) |
| `Alt+D` | Differences only: in the transposed view, hide columns whose values are identical in every loaded row (press again to show all) |
| `Ctrl+D` | Cycle result format: Table → Markdown → ASCII |
| `Ctrl+F` | Fetch the next page (more rows also load automatically when scrolling near the end) |
| `Ctrl+Y` | Copy the table selection, else the whole table |
| `Alt+Y` | Copy the SQL statement at the cursor (never with line numbers) |
| Mouse drag | Select cells; release copies them in the current format |
| Wheel / `Shift+wheel` | Scroll rows / columns |
| `Esc` | Clear the table selection; press again to return to the editor |

In the transposed view `Down`/`PageDown` walk the original **columns** (the
displayed columns), the header is `Column | Row 1 | Row 2 …`, and `Ctrl+F`
still pages the source rows, which become new columns. Toggling the view resets
the scroll position and selection.

Press `Alt+D` (or `:diff`) to focus on differences: the transposed body keeps
only the original columns whose values are not identical in every loaded row,
while the `Column | Row 1 | Row 2 …` header stays. It is a pure view filter, so
copy, search and mouse selection keep matching the screen; with a single loaded
row there is nothing to compare and all columns stay. Press `Alt+D` again (or
`Alt+T`) to show every column.

### Fullscreen views

| Key | Action |
|---|---|
| `F2` | Session browser — see F2 below |
| `F3` | SQL history |
| `F4` | Object DDL / describe — see F4 below |
| `F6` | Performance & DBA dashboard — see F6 below |
| `F12` | DB explorer — see F12 below |

#### F2 — Session browser

Pick a row and its SQL auto-loads in the background; `Enter`/`e` runs the
explain plan. Oracle reads `v$session`/`v$sql`, Postgres reads
`pg_stat_activity`.

| Key | Action |
|---|---|
| `↑`/`↓` / `k`/`j`, `PgUp`/`PgDn`, `Home`/`End` | Pick a session row |
| `Enter` / `e` | Run EXPLAIN for the selected session |
| `r` | Reload the SQL for the selected row |
| `R` / `F5` | Refresh the session list |
| `a` | Toggle the ACTIVE-only filter |
| `s` / `S` | Cycle the sort column / toggle the sort direction |
| `Tab` / `Shift+Tab` | Focus List / Current SQL / Plan |
| `F11` | Zoom the focused pane |
| `Alt+↑` / `Alt+↓` | Grow / shrink the focused pane |
| `Ctrl+↑` / `Ctrl+↓` | Size the Current SQL pane directly |
| `↑`/`↓`/`PgUp`/`PgDn`/`Home`/`End` | Scroll the focused SQL or plan pane (`←`/`→` scroll the plan sideways) |
| `F6` | Jump to the performance & DBA dashboard |
| `Esc` / `q` | Back to the editor |

#### F4 — Object DDL

Opens the full syntax-highlighted DDL for the object under the cursor in the
editor or in the DB explorer. Works for tables, indexes, views, matviews,
packages, procedures, functions, sequences, triggers and synonyms.

| Key | Action |
|---|---|
| `Ctrl+C` / `Ctrl+Y` / `c` | Copy the DDL |
| `Enter` / `i` / `s` | Load the DDL into the SQL editor |
| `n` | Open the DDL in a new session tab |
| `r` / `R` / `F5` | Reload |
| `↑`/`↓`/`PgUp`/`PgDn`/`Home`/`End` | Scroll |
| `←`/`→` / `h`/`l` | Scroll long DDL lines sideways |
| `Esc` / `F4` / `q` | Close (returns to the editor or F12) |

#### F6 — Performance & DBA dashboard

Live `btop`-style telemetry cards plus 10 curated DBA diagnostic queries with
inline `████░░` bars for Oracle and Postgres.

| Key | Action |
|---|---|
| `1` … `9`, `0` | Select a diagnostic query (`0` = the tenth) |
| `↑`/`↓` / `k`/`j`, `PgUp`/`PgDn`, `Home`/`End` | Move in the focused pane |
| `Enter` / `r` | Run the selected query |
| `R` / `F5` | Refresh all metrics and queries |
| `a` | Toggle 5-second live auto-refresh |
| `v` | Show / hide the SQL pane |
| `s` / `i` | Load the selected SQL into the editor |
| `n` | Open the selected SQL in a new tab |
| `Tab` / `Shift+Tab` | Cycle panes (Queries / Results / SQL) |
| `F11` | Zoom the dashboard |
| `Alt+↑` / `Alt+↓` | Resize the split |
| `Ctrl+C` / `Ctrl+Y` | Cancel loading / copy the dashboard |
| `Ctrl+D` | Cycle the result format |
| `Esc` / `q` / `F6` | Back to the editor |

#### F12 — DB explorer

Schema → type folders (tables, views, matviews, indexes, sequences, …), with
background loading, a paged result-style preview and one-key DDL.

| Key | Action |
|---|---|
| `↑`/`↓` / `k`/`j`, `PgUp`/`PgDn`, `Home`/`End` | Move in the tree |
| `←`/`→` / `h`/`l`, `Enter` / `Space` | Collapse / expand the selected node |
| `/` | Filter the tree (type to filter, `Enter` keep, `Esc` clear) |
| `r` / `R` | Reload the selected node / the whole tree |
| `d` | Reload the preview/DDL under the cursor |
| `s` | Copy `SELECT * FROM <object>` into the editor |
| `F4` | Open the full DDL script for the selected object |
| `Tab` / `Shift+Tab` | Focus Objects / Detail |
| `F11` | Zoom the focused pane |
| `Alt+↑` / `Alt+↓` | Resize the split |
| `↑`/`↓`/`PgUp`/`PgDn`, `←`/`→` | Scroll the detail pane (rows / columns) |
| `Ctrl+F` | Fetch the next preview page (20 rows each) |
| `Ctrl+D` | Cycle the preview format |
| `Esc` / `q` | Back to the editor |

### Connection dialog (`Ctrl+O`)

| Key | Action |
|---|---|
| `Tab` / `↑`/`↓` | Switch fields (the current field shows a cursor) |
| `Space` / `←`/`→` | Toggle backend (`Type: oracle/postgres`); `o`/`p` select directly |
| `Alt+N` / `Alt+P` | Cycle `config.yml` `connections[]` |
| `←`/`→`, `Home`/`End` | Move within a field |
| `Backspace` / `Delete` | Edit |
| `Ctrl+U` | Clear the field (e.g. a pre-filled password) |
| `Enter` | Connect |
| `Esc` | Cancel (restores the previous dialog values) |

### Copy & paste (tmux style)

- **Middle-click** pastes the primary selection at the clicked position in the editor (falls back to the regular clipboard; over SSH with no X display it shows a hint to use `Shift+Ins` / `Ctrl+Shift+V` instead). Bracketed paste works everywhere — editor, connection dialog and command bar. Git-bash/mintty doesn't emit bracketed paste, so pastes arrive as fast key bursts — frog reassembles each burst into one paste (so pasted tabs/newlines can't cycle focus or run a statement) and `CRLF`/`CR`-only line breaks are normalized and pasted tabs expand to spaces. Pasting works regardless of which pane has focus: the text lands in the SQL editor and focus moves there.
- Pressing **`Ctrl+M` or `Alt+M` turns mouse capture off**: select text with your terminal's native selection to copy it, paste freely, then press `Alt+M` again to re-enable frog's mouse handling (scrolling, click-to-focus, splitter drag). The status bar shows `Mouse:OFF` while capture is disabled. While `OFF` the editor gutter (line numbers) is hidden so a drag-select copies clean SQL without `  12 ` prefixes.
- On most terminals you can also hold **`Shift` while dragging** to use the native selection without toggling capture.
- **Drag to select, release to copy** (mouse capture ON, no toggle needed): dragging across the SQL editor highlights the text and copies it on release; dragging across the result table highlights exactly the selected cells in Table, Markdown and ASCII views and copies on release — TSV (header + rows, no borders) in Table view, the Markdown table with its `|` vertical lines kept in Markdown view, the ASCII grid in ASCII view. Every table copy automatically includes the header row; drag from the header row itself to copy column names only. Typing or pasting replaces the selection, `Ctrl+C` copies it when no query runs, `Esc` clears it.
- **Clipboard backends** (automatic, in order): the native OS clipboard via arboard; `win32yank.exe` / `clip.exe` on WSL or Windows when no display is reachable; `wl-copy` / `xclip` / `xsel` / `pbcopy` as desktop fallbacks; OSC52 to the terminal (works over SSH). Set `FROG_CLIPBOARD_CMD` (env or `.env`, or `defaults.clipboard_command` in `config.yml`) to any command that reads text on stdin to plug in a custom bridge (e.g. a reverse SSH tunnel).
- **Git Bash / mintty (over SSH)**: mintty ignores OSC52 unless you allow it, so plain drag-release only reaches the Windows clipboard after a one-time `echo 'AllowSetSelection=true' >> ~/.minttyrc` (then restart mintty). With default settings, **hold `Shift` while dragging**: that bypasses frog's mouse capture and mintty copies its own selection on release (zero setup). Also use Git Bash's bundled `ssh` (MSYS), not `C:\Windows\System32\OpenSSH\ssh.exe`, which blocks OSC52. In WSL, frog additionally tries `win32yank.exe` / `clip.exe`, which reaches the Windows clipboard without any terminal setting.
- `Ctrl+C` is the standard copy key when no query is running (same contextual copy as `Ctrl+Y`: Results → table/selection, Editor → selection/statement); `Alt+Y` always copies the SQL statement at the cursor, built from the editor buffer so line numbers can never leak in. `Ctrl+V` pastes the OS clipboard, falling back to frog's own copy buffer — which is what makes a table copied over SSH pasteable back into the editor.

> Like `Ctrl+Enter`, the `Ctrl+M` binding requires a terminal that emits modified-key (`CSI u`) sequences (e.g. Alacritty); otherwise it may arrive as plain Enter. Use **`Alt+M`** there — it is a plain `ESC m` sequence that survives git-bash/mintty and jump-host proxies. Frog only requests Kitty enhancements when the terminal reports support.

> **Note on `Ctrl+Enter`:** it isn't an ASCII control character, so it only reaches
> frog as a distinct key when the terminal emulator emits a modified-key (`CSI u`)
> escape sequence for it — which modern Linux terminals like Alacritty do.
> On limited/proxied clients (Git Bash on Windows, or sessions routed through a
> CyberArk PSM / jump-host proxy) `Ctrl+Enter` often arrives as a plain Enter and
> just inserts a newline instead of submitting. If that happens, use **`Alt+Enter`**
> (or `F8`/`F9`), which uses a plain `ESC Enter` sequence that survives any transport.

## Configuration

You are better off using .env, or env variables, but:

Optional `~/.config/frog/config.yml`:

```yaml
connections:
  - name: prod
    host: db.example.com
    port: 1521
    service: ORCL
    user: app
    password: secret
  - name: pg-dev
    db_type: postgres
    host: db1.local
    port: 5432
    database: myapp   # 'service:' works as an alias when 'database:' is omitted
    user: scott
defaults:
  max_rows: 1000
  autocommit: true
  max_history: 1000
  session_refresh_secs: 180  # F2 auto-refresh interval, seconds; 0 = manual (R) only
  # session_refresh: 180     # alias for the key above (use one or the other)
  # clipboard_command: "wl-copy"   # any command that reads text on stdin
ui:
  null_display: "(NULL)"
```

The file is read from `~/.config/frog/config.yml` unless you pass
`-f/--config <path>` or set `FROG_CONFIG`. Pick a saved connection with
`-c/--connection NAME` (`FROG_CONNECTION` env / `.env` alias); inside `Ctrl+O`,
`Alt+N`/`Alt+P` cycles the list. CLI/env/`.env` values still win per setting over
the saved entry. Passwords are optional in `connections[]`; omit them to be
prompted instead. Set `defaults.clipboard_command` (or `FROG_CLIPBOARD_CMD`) to
plug in a custom clipboard bridge.

## Backend notes

<- **Pagination**: Oracle pages with `ROWNUM`/`OFFSET … FETCH`, Postgres with `LIMIT`/`OFFSET` (each page capped at 500 rows on the wire). The result viewer and F12 previews append the next page automatically when you scroll near the end; `Ctrl+F` fetches one explicitly (20 rows per preview page, `page_size` for query results). The first fetched page doubles as the initial display — no extra `COUNT(*)` or re-execution. The viewer keeps at most `--max-rows` rows (default `1000`; raise with `--max-rows`/`FROG_MAX_ROWS`). F12 previews project known columns explicitly and truncate CLOB/TEXT payloads to 1k per value.
- **Session browser (F2)**: Oracle reads `v$session` (SQL text via `v$sql`), Postgres reads `pg_stat_activity`. `↑`/`↓` picks a row, its SQL preview (~1KB) loads automatically in the background once the cursor settles (250ms debounce, arrow keys never block, even over slow links), `Enter` runs `EXPLAIN` on the full text (`EXPLAIN PLAN` + `DBMS_XPLAN` on Oracle, plain `EXPLAIN` — never `ANALYZE` — on Postgres), `r` reloads the SQL, `R`/`F5` refreshes the list, `a` toggles the ACTIVE-only filter, `s` cycles the sort column, `S` toggles sort direction. `Tab` focuses List/SQL/Plan; `F11` zooms the focused pane, `Alt+↑`/`↓` grows/shrinks it, and `↑`/`↓`/`PgUp`/`PgDn`/`Home`/`End` scroll the focused SQL or plan pane (`←`/`→` scroll the plan sideways; the wheel scrolls the pane under the mouse). Auto-refresh interval (default 180s) via `--session-refresh-secs` / `FROG_SESSION_REFRESH_SECS` (`FROG_SESSION_REFRESH` alias) / `.env` (same) / `config.yml` `defaults.session_refresh_secs` (`session_refresh` alias); `0` disables auto-refresh.
- **F2 privileges (Oracle)**: the browser needs dictionary access. If F2 shows an error about it, ask your DBA for e.g.:
  ```sql
  GRANT SELECT_CATALOG_ROLE TO scott;
  -- or minimally:
  GRANT SELECT ON V_$SESSION TO scott;
  GRANT SELECT ON V_$SQL TO scott;
  ```
- **DB explorer (F12)**: schema / group / object / column levels load in the background too — expanding nodes never freezes the UI; a `⟳` in the tree title marks in-flight loads.
- **Postgres statements**: besides `SELECT`/`WITH`, `VALUES`/`TABLE`/`SHOW` and `… RETURNING` run as queries and return rows.
- **Postgres TLS**: plaintext by default (`FROG_SSLMODE=disable`, best on trusted LANs — skips the TLS handshake bytes entirely); set `PGSSLMODE=require` (`FROG_SSLMODE` alias, also via `.env`) for managed/`hostssl` servers (`prefer`/`allow` try TLS then fall back, caching the probe per host:port so later connects skip the wasted handshake; `verify-ca`/`verify-full` verify the chain with system certs). TLS uses a vendored OpenSSL build, so frog starts even on hosts without system `libssl`/`libcrypto`; the `Ctrl+O` dialog and `F1` help show `TLS status: available` or a red `TLS NOT SUPPORTED — …` hint, and connect errors point at `PGSSLMODE`. Connect timeout is 5s with TCP keepalive (30s idle / 10s interval).
- **Payload caps**: every TEXT/CLOB display value is capped at `FROG_MAX_VALUE_BYTES` (default 2000 bytes) with a `[…truncated N bytes]` marker; heavy dictionary fetches (Oracle `V$SQL` fulltext via `DBMS_LOB.SUBSTR`, `ALL_SOURCE`, comments; Postgres `pg_stat_activity` query, `pg_get_functiondef`, comments/defaults) use SQL-side `SUBSTR`/`LEFT` so the saving happens on the wire, not just in the UI.
- **Result transpose**: `Alt+T` (or `:transpose`) is a pure view transform over rows already in memory — it never issues another query. Column names go down the first column (`Column | Row 1 | Row 2 …`); `Ctrl+F` still pages the source rows, which appear as new columns. Rendering (Table/Markdown/ASCII), `Ctrl+Y`, drag-selection copy and incremental search all use the displayed orientation. `Alt+D` (or `:diff [on|off]`) further keeps only the original columns whose values differ across the loaded rows, leaving the header row in place — ideal for spotting what changed between similar records.

## Scripting

Experimental. Report bugs. SQL*Plus-style script files directly from the editor:

```sql
@setup.sql
```

- `@file.sql` — run the file, resolving paths from the current working directory.
- `@@dir/file.sql` — nested include, resolved relative to the including file.
- Scripts stop at the first failing statement, printing which statement and the failing SQL.

## Testing

```bash
cargo test
```

## Troubleshooting

| Symptom | Fix |
|---|---|
| `version 'GLIBC_2.39' not found` | Use the prebuilt release binary (built in Ubuntu 20.04) or run `./scripts/build-old-glibc.sh` |
| `DPI-1047: Cannot locate a 64-bit Oracle Client library` | `export LD_LIBRARY_PATH=/path/to/instantclient:$LD_LIBRARY_PATH`; use the matching-architecture Instant Client |
| `Ctrl+Enter` just inserts a newline | The terminal/transport doesn't emit CSI-u; use `Alt+Enter`, `F8` or `F9` |
| F2 shows a dictionary/permission error | Grant `SELECT_CATALOG_ROLE` or the `V_$SESSION` / `V_$SQL` grants (see above) |
| Clipboard does nothing over SSH | Allow OSC52 in the terminal, set `FROG_CLIPBOARD_CMD`, or hold `Shift` while dragging |
| Mouse wheel/click doesn't work | Press `Alt+M` (or `Ctrl+M`) to re-enable mouse capture; the status bar shows `Mouse:OFF` |
| A `.env` value is ignored | `.env` is read from the directory frog was started in, and real env vars win per setting |
| A `config.yml` connection is missing in `Ctrl+O` | Cycle with `Alt+N`/`Alt+P`, or start with `-c NAME`; the file must be valid YAML |
| Postgres refuses a plaintext connection | Set `PGSSLMODE=require` (or `verify-full` with system certs) |

## Known Issues

- Result transpose only covers rows already loaded into memory; `Ctrl+F` pages
  the source rows (which become new columns), there is no "load everything".
- The transposed view and the result format are global settings and persist
  across session tabs and queries.
- Editor horizontal scrolling is wheel-only (`Shift+wheel`); there is no
  horizontal scrollbar. Very wide result/preview tables scroll the same way.
- `connections[]` cannot be edited in-app; edit `config.yml` (or use the
  connection dialog for a one-off connection).
- Scratch SQL buffers are guarded too: `Ctrl+Q` asks twice when *any* tab is
  dirty, even if that tab was never saved to a file.
