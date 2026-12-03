# Tabula

A fast, native database IDE written 100% in Rust (GPUI + gpui-kit).

> Status: **MVP complete (Sprint 6)**. PostgreSQL, MySQL/MariaDB and SQLite; saved connections,
> TLS, SSH tunnels, console tabs with per-tab sessions, scripts, transactions, safety
> confirmations, a result grid with sort, filter, copy, export and a value viewer,
> metadata-aware code completion, query history, settings with light/dark themes, and
> Linux packages (.tar.gz, .deb).

## Workspace

```
crates/
├── tabula-core     # ConnectionConfig (+ SslMode, Environment, SshConfig), Value, Driver/Connection traits
├── tabula-drivers  # postgres (tokio-postgres + rustls), mysql (mysql_async), sqlite (rusqlite),
│                   # ssh (russh tunnels, known_hosts checks)
├── tabula-config   # connections / consoles / history stores, OS keychain for secrets
├── tabula-sql      # dialect-aware lexer, script splitter, statement classifier, completion
├── tabula-export   # CSV / TSV / JSON / SQL INSERT / Markdown writers (streaming)
└── tabula-app      # the desktop app (binary: `tabula`)
    ├── main.rs                app bootstrap, key bindings
    ├── workspace.rs           toolbar, explorer, console tabs, status bar, autosave
    ├── console.rs             one console: editor, session, script runner, transactions
    ├── connections.rs         saved-connections model, secret lookup, Source (session + SSH tunnel)
    ├── connection_manager.rs  "Connections…" dialog (edit, test, save, connect, SSH)
    ├── metadata.rs            metadata cache: schemas, tables, columns
    ├── databases.rs           databases of a connection, one cache (and session) per PG database
    ├── completion.rs          editor completion provider on top of the cache
    ├── explorer.rs            database / schema / table / column tree (from the caches)
    ├── history.rs             query history model + "Query History" dialog
    ├── settings.rs            settings global, theme / fonts, "Settings" dialog
    ├── results.rs             Output log, result grids, copy / export, value viewer
    ├── grid.rs                result storage (immutable batches), sort, quick + column filters
    ├── column_filter.rs       the column header filter popup (condition or value checklist)
    ├── edit.rs                grid editing: pending changes, UPDATE/INSERT/DELETE, saving
    ├── assets.rs              bundled icons
    └── runtime.rs             Tokio runtime bridge for driver I/O
```

The drivers are async (Tokio). The UI runs on GPUI's main-thread executor and
awaits driver work through `runtime::run`. Query results arrive as a stream of
`Columns → Rows(batch)… → Done` events, so the first rows show up immediately and
the grid fills while the query is still running.

## Requirements

- Rust **1.100+** (pinned in `rust-toolchain.toml`; install with `rustup`)
- Linux build deps: `sudo apt install libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev libvulkan-dev libfontconfig-dev libfreetype-dev`
- Linux keychain: a Secret Service provider (GNOME Keyring or KWallet), normally already running
- Docker (optional, for the test database)

## Install

### Quick install (Linux)

```sh
curl -fsSL https://raw.githubusercontent.com/trung-pc/Tabula/main/scripts/install.sh | sh
```

### Debian / Ubuntu (`.deb`)

```sh
sudo apt install ./dist/tabula_*.deb
```

### From source (Cargo)

```sh
cargo install --path crates/tabula-app --locked
```

### Build release packages locally

```sh
scripts/package.sh            # builds target/release and writes dist/
sha256sum -c dist/SHA256SUMS  # verify release artifacts
```

The packages contain the binary, a desktop entry and icons. Logs go to
`~/.local/state/tabula/tabula.log` (useful when started from the app menu). Pushing a
`v*` tag runs `.github/workflows/release.yml`, which builds the Linux packages (plus
experimental, untested macOS and Windows builds) into a draft GitHub release.

## Run

```sh
cargo run -p tabula-app
```

Click **Connections…** to add a database, **Test Connection**, then **Save & Connect**.
Saved connections appear in the toolbar picker.

- Connections are stored in `~/.config/tabula/connections.toml` (mode 600, no passwords).
  `TABULA_CONFIG_DIR` overrides the directory.
- Passwords (and SSH passwords / key passphrases) go to the OS keychain when "Save password"
  is checked; otherwise Tabula asks each time.
- `TABULA_DATABASE_URL=<url>` connects at startup without saving (handy for development).

SSL modes follow libpq: `disable`, `prefer` (default), `require` (encrypt, no verification),
`verify-ca` (trusted CA), `verify-full` (trusted CA + host name). A custom CA file can be set
per connection; otherwise the system store is used.

SSH tunnels: tick **Connect through an SSH server** and pick the authentication (SSH agent,
password, or key file with optional passphrase). Host/port of the database are as seen from
the SSH server. Host keys are checked against `~/.ssh/known_hosts` and then Tabula's own
`known_hosts`; a new host is trusted on first use and remembered (a notification shows its
fingerprint), a **changed** key is refused. One SSH session is shared by every console of a
connection and reopened automatically if it drops.

Environment colors: Development = green, Staging = yellow, **Production = red** (toolbar
stripe + status-bar badge). Read-only connections reject writes at the database level.

| Shortcut           | Action                                               |
|--------------------|------------------------------------------------------|
| `Ctrl+Enter`       | Run the statement at the cursor, or the selection    |
| `Ctrl+Shift+Enter` | Run the whole script                                 |
| `Ctrl+.`           | Cancel (stops the statement and the rest of the run) |
| `Ctrl+T` / `Ctrl+W`| New / close console                                  |
| `Ctrl+C` (grid)    | Copy the selected cell, row (TSV) or column          |
| `F2` / double-click (grid) | Edit the cell (Enter keeps it, Esc cancels)  |
| `Ctrl+S` (grid)    | Submit staged edits                                  |
| `Ctrl+Space`       | Code completion                                      |
| `Ctrl+Alt+E`       | Query history                                        |
| `Ctrl+,`           | Settings                                             |
| `Ctrl+Q`           | Quit                                                 |
| Double-click       | Open a table/view from the explorer (500 rows)       |

Consoles: each tab has its own session, so transactions are per tab. **Tx: Auto**
commits every statement; **Tx: Manual** opens a transaction before the first statement
and keeps it until **Commit** / **Rollback** (a typed `BEGIN`/`COMMIT` is tracked too).
Closing a tab or disconnecting with an open transaction asks first. Console text is
saved to `consoles.toml` and restored on the next start.

Scripts are split with the database's rules (strings, quoted identifiers, comments,
PostgreSQL `$$` bodies, MySQL `DELIMITER`, `BEGIN … END` in triggers/procedures). A run
stops at the first error, and the cursor jumps to the error position when the server
reports one. `UPDATE`/`DELETE` without `WHERE`, `DROP`, `TRUNCATE` and `ALTER … DROP`
ask for confirmation; on a **Production** connection every modifying statement does.

## Test

```sh
cargo test --workspace                       # unit tests + SQLite (no server needed)
eval "$(scripts/test-db.sh up)"              # PostgreSQL (TLS on) + MySQL in Docker
cargo test --workspace                       # now also the PostgreSQL/MySQL integration tests
cargo test -p tabula-config -- --ignored     # touches the real OS keychain
scripts/test-db.sh down
```

Result grid: click a header to sort (numbers numerically, NULLs last); type in the filter
box to match any column, or `column: text` for one column. **Copy** / right-click copies a
row or all visible rows as CSV, TSV, JSON, SQL INSERT or Markdown; **Export** writes the
visible rows to a file (streamed on a background thread; the INSERT target defaults to the
query's `FROM` table). **Value** opens a side panel with the full value of the selected cell
(pretty-printed JSON, hex dump for binary) or the whole row; double-clicking a cell opens it too.

Column filters (like Valentina Studio): every column header has a funnel. It opens a filter
for that column: a condition (contains, does not contain, =, ≠, starts / ends with, <, ≤, >,
≥ — numbers compare as numbers — is NULL, is not NULL) or a checklist of the column's
distinct values with their counts (searchable; computed under the other filters, NULL
listed first). Filters of several columns combine with AND, and with the quick filter box.
Active filters show as chips above the grid (× removes one, **Clear all**); the funnel of a
filtered column is highlighted. Right-click a cell for **Filter by this value** / **Exclude
this value**. Filtering works on the rows already fetched.

Explorer search and focus: the box at the top of the explorer filters databases (or schemas
when there is no database level); Enter focuses the first match. The crosshair button on a
database (shown on hover) **focuses** it: the tree shows only that database, the active
console switches to it, and the box then searches **tables** by name across its schemas
(loading the ones not fetched yet; system schemas are skipped). × on the focus bar shows
everything again.

Editing data: results of a plain `SELECT` from one table that has a primary key (all key
columns in the result, every result column a column of that table, no JOIN / GROUP BY /
DISTINCT / UNION) can be edited in the grid; otherwise the toolbar says **Read-only** and
why. Double-click or F2 edits a cell; **NULL** sets NULL; **+** adds a row (untouched cells
keep the database default); the trash button marks the selected row for deletion. Changes
are staged and highlighted (edited cells yellow, new rows green, deleted rows red and struck
through) until **Submit** (Ctrl+S); **Preview** shows the SQL, **Revert** drops everything.
Submitting runs the statements in one transaction — or inside a savepoint when the console
already has a transaction open (manual mode keeps it open for you to commit). Each UPDATE /
DELETE must hit exactly one row, found by the primary key values as fetched, or nothing is
saved. The grid then shows the rows as stored (`RETURNING` on PostgreSQL / SQLite, a re-read
on MySQL), so defaults and generated keys appear. Production connections ask first;
read-only connections cannot be edited. Running a new statement with unsaved edits asks
whether to discard them.

Several databases in one connection: on PostgreSQL (with **Show all databases**, on by
default) the explorer lists every database you may connect to; expanding one opens its own
session and metadata cache (the configured database is opened first). Each console has a
database picker (PostgreSQL and MySQL): switching closes the console's session and opens a
new one in that database (not while a transaction is open), and completion and grid editing
follow it — on MySQL, unqualified names then resolve in that database. Double-clicking a
table of another database opens it in a new console set to that database. Each console
remembers its database across restarts.

Completion: while typing, the editor suggests tables after `FROM` / `JOIN` / `UPDATE` /
`INTO`, columns of the tables the statement uses (in any order, aliases included),
`alias.` / `table.` / `schema.` members, keywords (in the case you type) and common
functions; names that need it are quoted on insert. It uses the metadata cache, which
loads the current schema on connect and other schemas when first needed (expanding them in
the explorer, or typing `schema.`). The explorer's ⟳ button reloads it.

Query history: every executed statement is recorded with time, connection, duration, rows
or error (`history.jsonl`, append-only, newest 5000 kept). **History** (Ctrl+Alt+E) searches
it (every word must match the SQL or the connection name, optionally only this connection);
Enter / double-click inserts the statement into the console, **Insert & Run** also runs it.

Settings (`Ctrl+,` or the gear icon) are saved to `settings.toml`: theme (System follows
the desktop's light/dark switch, or Light / Dark), UI and editor font sizes, editor font,
line numbers, wrapping, completion while typing, the row limit for opening tables,
confirmations (dangerous statements, Production writes), manual transactions for new
consoles, query history on/off, and whether new SSH hosts are trusted on first use. The
window size is remembered. A damaged settings file falls back to the defaults with a notice.

## Sprint 1 scope

- [x] Cargo workspace, `Driver` / `Connection` traits, normalized `Value`
- [x] PostgreSQL driver: connect, streaming execute, cancel, schemas/tables, server errors with position
- [x] GPUI window: toolbar, explorer / editor / results panels (resizable), status bar
- [x] SQL editor with syntax highlighting, run selection or all, cancel
- [x] Virtualized result grid, NULL/number styling
- [x] Integration tests against real PostgreSQL, CI

## Sprint 2 scope

- [x] Connection manager: create / edit / duplicate / delete, groups, paste-a-URL, Test Connection
- [x] `connections.toml` store (atomic writes, 0600) + OS keychain for passwords
- [x] TLS for PostgreSQL (rustls) and MySQL with libpq-style `sslmode`, custom CA file
- [x] MySQL / MariaDB driver (streaming, `KILL QUERY` cancel, TLS, read-only)
- [x] SQLite driver (streaming on the blocking pool, interrupt-based cancel, read-only)
- [x] Environment colors and read-only sessions
- [x] Integration tests for all three drivers (MySQL + TLS Postgres in Docker), CI

## Sprint 3 scope

- [x] `tabula-sql`: lexer, script splitter, statement-at-cursor, classifier (danger, writes, tx control)
- [x] Console tabs with their own sessions; autosaved and restored
- [x] Run statement at cursor / selection / whole script; Output log + one grid per result set
- [x] Error position → line/column and cursor jump
- [x] Transactions: auto / manual mode, Commit / Rollback, open-transaction indicators and guards
- [x] Confirmation for dangerous statements and for writes on Production

## Sprint 4 scope

- [x] Result storage in immutable batches: cheap snapshots, 200k rows stream in < 1 s
- [x] Client-side sort and quick filter (any column or `column: text`)
- [x] Copy cell / row / column (Ctrl+C) and copy as CSV, TSV, JSON, SQL INSERT, Markdown
- [x] Export to file in the same formats, streamed off the UI thread
- [x] Value viewer: pretty JSON, hex dump, whole-row view

## Sprint 5 scope

- [x] `list_columns` / `current_schema` in every driver; metadata cache shared by explorer and editor
- [x] Explorer shows columns (type, primary key) and has a refresh button
- [x] Context-aware completion (tables, columns, aliases, schemas, CTEs, keywords, functions)
- [x] Query history: append-only store, search dialog, insert / insert & run
- [x] SSH tunnels (pure Rust `russh`): agent / password / key + passphrase, known_hosts with
      trust-on-first-use and changed-key refusal, TLS verified against the real host
- [x] Tests: in-process SSH server (password, key, changed key), PostgreSQL + MySQL through a tunnel

## Sprint 6 scope

- [x] `settings.toml` (partial / damaged files tolerated, values clamped) and a Settings dialog
- [x] Light / Dark / System theme (live switch), UI and editor fonts, editor options
- [x] Confirmations, default transaction mode, history and SSH trust policy configurable
- [x] Window size remembered; log file; `--version` / `--help`
- [x] Linux packaging: icon, desktop entry, `.tar.gz` with installer, `.deb`; release workflow

## After the MVP

- [x] Editing data in the grid: staged edits / inserts / deletes, preview, transactional
      submit with one-row checks, stored rows shown back (tested on PostgreSQL, MySQL, SQLite)
- [x] Several databases per connection: database level in the explorer (PostgreSQL, one
      session per database), per-console database picker (PostgreSQL, MySQL)
- [x] Column filters in the grid header (condition or value checklist), filter-by-cell
- [x] Explorer: search databases, focus one database, search its tables

Next: ER diagrams, schema compare, jump hosts (SSH chains), persisted metadata cache, more
databases, signed macOS / Windows builds.
