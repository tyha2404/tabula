# Tabula

A fast, native database IDE written 100% in Rust (**GPUI** + **gpui-kit**).

> Status: **MVP Complete** — Supports PostgreSQL, MySQL/MariaDB, and SQLite with TLS, SSH tunnels, per-tab console sessions, transactions, safety confirmations, a streaming result grid with inline editing, metadata-aware completion, query history, AI assistant, and Linux, macOS & Windows packaging (`.tar.gz`, `.deb`, `.dmg`, `.zip`, `-setup.exe`).

---

## Features

### Connections & Security
- **Multi-database support**: PostgreSQL, MySQL/MariaDB, and SQLite; supports multiple databases per connection (PostgreSQL & MySQL).
- **Connection management**: Saved to `~/.config/tabula/connections.toml` (mode `0600`, no plaintext passwords). Database passwords and SSH passphrases are stored securely in the **OS Keychain** (GNOME Keyring / KWallet).
- **TLS / SSL**: Follows libpq modes (`disable`, `prefer`, `require`, `verify-ca`, `verify-full`) with optional custom CA files.
- **SSH Tunnels**: Built-in pure Rust (`russh`) supporting SSH agent, password, or key file authentication. Checks `~/.ssh/known_hosts` (trust-on-first-use with fingerprint notification, refuses changed keys). One SSH session is shared across all consoles of a connection and reconnects automatically if dropped.
- **Environment safety**: Color-coded environment indicators (**Development** = green, **Staging** = yellow, **Production** = red) and database-level **Read-only** mode.

### SQL Editor & Execution
- **Per-tab consoles**: Each tab maintains its own session; console text and selected database are autosaved (`consoles.toml`) and restored on restart.
- **Dialect-aware script splitting**: `tabula-sql` handles strings, quoted identifiers, comments, PostgreSQL `$$` bodies, MySQL `DELIMITER`, and `BEGIN … END` blocks. Automatically jumps the cursor to server-reported error positions.
- **Transaction control**: **Tx: Auto** (commits each statement) or **Tx: Manual** (keeps a transaction open until **Commit** / **Rollback**). Prompts before closing tabs or disconnecting with an open transaction.
- **Safety confirmations**: Prompts before running `UPDATE`/`DELETE` without `WHERE`, `DROP`, `TRUNCATE`, `ALTER … DROP`, or any modifying statement on a **Production** connection.
- **Code completion**: Context-aware suggestions for tables, columns (including aliases), schemas, CTEs, keywords, and common functions backed by the metadata cache, plus live templates (`sel`, `ins`, `upd`, `join`; user snippets in `snippets.toml`).
- **Inspections while typing**: unknown tables/columns, `= NULL` comparisons, `UPDATE`/`DELETE` without `WHERE`, syntax errors — underlined with tooltips. **Alt+Enter** offers quick fixes and refactorings (Expand `*`, Qualify columns, Format statement); **Shift+F6** renames an alias or CTE.
- **Formatter** (`Ctrl+Alt+L`): token-preserving, undoable, formats the selection or the whole buffer.
- **Query parameters**: `:name`, `$1`, `?`, `${var}` prompt for values (remembered) and are sent as real bind parameters on all three databases.
- **Explain plans**: `Ctrl+E` (Explain) and `Ctrl+Shift+E` (Explain Analyze — PostgreSQL runs it inside a transaction or savepoint that is always rolled back), shown as a cost tree with the expensive nodes highlighted.

### Result Grid & Inline Editing
- **Fast streaming**: Results stream in immutable batches (`Columns → Rows… → Done`), rendering initial rows immediately without blocking the UI.
- **Sorting & Filtering**:
  - Click column headers to sort (numeric sorting, `NULL`s last).
  - Quick filter box: matches across all columns or a specific column via `column: text`.
  - **Column filters**: Header funnel popup supporting conditions (`contains`, `=`, `≠`, `<`, `≤`, `>`, `≥`, `is NULL`, etc.) or a searchable checklist of distinct values with counts.
- **Server paging**: fetch one page (500 rows) at a time with a background `count(*)`; column filters and sorting are pushed to the server as `WHERE` / `ORDER BY` (dialect-correct literals, injection-safe).
- **Foreign-key navigation**: right-click a cell to open the referenced row, or the rows of other tables referencing this one.
- **Copy & Export**: Copy cells, rows, or columns, and export to CSV, TSV, **Excel (.xlsx)**, JSON, JSON Lines, SQL `INSERT`, SQL `UPDATE` / upsert (keyed results), Markdown, XML, or HTML; print a **PDF / HTML report** (embedded Unicode font, paginated).
- **Value viewer**: Inspect full cell values (pretty-printed JSON, hex dump for binary) or entire rows.
- **Inline grid editing**: Available for plain `SELECT` queries from a single table with a primary key. Edits, inserts, deletes and duplicated rows are staged with color highlights, previewable as SQL (**Preview**), and committed in a single transaction (**Submit** / `Ctrl+S`). Optional optimistic locking detects rows changed by someone else since they were loaded.

### Explorer, History & Settings
- **Database Explorer**: Tree view of Database → Schema → Table → Column (with types and primary keys). Supports database search, focusing a single database, and searching tables across its schemas.
- **Query History**: Append-only log (`history.jsonl`, newest 5,000 kept). Searchable by SQL or connection name (`Ctrl+Alt+E`).
- **AI Assistant (`Ctrl+I` / `Cmd+I`)**: Natural-language to SQL, query explanation, error fixing, optimization, and dialect conversion. Supports **Anthropic (Claude)**, **Google AI Studio (Gemini)**, and **OpenAI / Compatible** endpoints with API keys stored in the OS keychain and schema-only context.
- **Explorer objects**: each schema groups Tables, Views, Materialized views, Functions / Procedures, Sequences and Triggers (full introspection); right-click for Open, View DDL, Generate SQL (SELECT / INSERT / UPDATE / DELETE), Edit table, Drop (with the exact SQL confirmed), Refresh.
- **Tools menu**:
  - **DDL Viewer** and **Table Designer** (create / alter with live SQL preview, applied in a transaction where the database allows it).
  - **ER Diagram** (crow's-foot notation, drag / pan / zoom, auto layout, SVG export, saved `.tabula-diagram` layouts) and **Query Builder** (tables, FK joins, columns / aggregates, WHERE / HAVING groups, two-way SQL sync, preview).
  - **Schema Compare** (tables, views, materialized views, sequences, functions, triggers; diff tree, side-by-side DDL, dependency-ordered migration script, apply, snapshots), **Data Compare** (streaming merge by key — 1M-row tables in seconds — with highlighted differences, cancel and a sync script) and **SQL Diff** (two consoles or pasted texts).
  - **Import Data**: CSV / TSV, Excel (.xlsx / .xls / .ods) and JSON / JSON Lines; preview, column mapping with type conversion or a new table with inferred types; append / truncate first / upsert by key; stop at the first error or skip bad rows (listed with row number and reason, saveable as CSV).
  - **Export Data**: every row of a query or table streamed straight to a file (CSV / TSV / Excel / JSON / SQL …, optional gzip) with progress and Cancel, bounded memory.
  - **Data Transfer**: several tables at once between connections and database types, created with mapped types, copied in foreign-key order (optionally in parallel) with verified row counts.
  - Import and transfer settings can be saved as **presets** and re-run.
  - **Server Monitor** (sessions with confirmed Cancel / Kill, auto refresh, backup via `pg_dump` / `mysqldump` / `sqlite3`), **Bookmarks** (`Ctrl+D`), and the **AI Assistant**.
- **Settings (`settings.toml`)**: Configure theme (Light / Dark / System), UI and editor fonts, line numbers, wrapping, row limits, confirmation prompts, default transaction mode, and SSH trust policy.

---

## Requirements

- **Rust**: `1.100+` (pinned in [rust-toolchain.toml](rust-toolchain.toml); install via `rustup`).
- **Linux**:
  - Build dependencies:
    ```sh
    sudo apt install libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev libvulkan-dev libfontconfig-dev libfreetype-dev
    ```
  - Keychain: A Secret Service provider (GNOME Keyring or KWallet).
- **macOS**:
  - macOS `11.0+` (Apple Silicon & Intel). Uses the native macOS Keychain.
  - Building from source requires Xcode Command Line Tools (`xcode-select --install`).
- **Docker** *(optional)*: Required only for running PostgreSQL and MySQL integration tests.

---

## Install

### Quick install (Linux & macOS)
```sh
curl -fsSL https://raw.githubusercontent.com/tyha2404/tabula/main/scripts/install.sh | sh
```
On macOS, this downloads the latest Universal `Tabula.app`, moves it to `/Applications` (or `~/Applications`), and clears the Gatekeeper quarantine attribute.

### Debian / Ubuntu (`.deb`)
```sh
sudo apt install ./dist/tabula_*.deb
```

### macOS (`.dmg` / `.zip` / Homebrew)
Universal (`arm64` + `x86_64`) `.dmg` and `.zip` packages are available on GitHub Releases:

1. Open `tabula-*-macos-universal.dmg` (or unzip `tabula-*-macos-universal.zip`) and drag `Tabula.app` to `/Applications`.
2. If installing an unsigned build, remove the quarantine attribute before launching:
   ```sh
   xattr -cr /Applications/Tabula.app
   ```
3. **Homebrew Cask** (when using your tap `homebrew-tabula`):
   ```sh
   brew install --cask tyha2404/tabula/tabula
   ```

### Windows (`.exe` Installer / `.zip`)
1. Download `tabula-*-windows-x86_64-setup.exe` (installer) or `tabula-*-windows-x86_64.zip` (portable) from GitHub Releases.
2. Package manager manifests (`tabula.rb` for Homebrew, `tabula.json` for Scoop, and `Tabula.Tabula.yaml` for Winget) are generated automatically with each release.

### From source (Cargo)
```sh
cargo install --path crates/tabula-app --locked
```

### Build release packages locally
```sh
scripts/package.sh            # builds target/release and writes to dist/ (Linux & macOS)
sha256sum -c dist/SHA256SUMS  # verify release artifacts (Linux; use `shasum -a 256 -c` on macOS)
```
On macOS, `scripts/package-macos.sh --universal` builds a Universal Binary (`.app`, `.zip`, and `.dmg`; install `librsvg` via Homebrew for `.icns` icon generation). Set `APPLE_SIGNING_IDENTITY` (and optionally `APPLE_NOTARY_KEY_PATH`, `APPLE_NOTARY_KEY_ID`, `APPLE_NOTARY_ISSUER_ID`) to code-sign and notarize macOS builds.
On Windows, `scripts/package-windows.ps1` builds `tabula-*-windows-x86_64.zip` and (when Inno Setup `iscc` is installed) `tabula-*-windows-x86_64-setup.exe`.
Logs are written to `~/.local/state/tabula/tabula.log` on Linux or `~/Library/Caches/tabula/tabula.log` on macOS.

---

## Usage & Shortcuts

Run from source:
```sh
cargo run -p tabula-app
```

- Click **Connections…** to add a database, **Test Connection**, then **Save & Connect**.
- Set `TABULA_DATABASE_URL=<url>` to connect at startup without saving, or `TABULA_CONFIG_DIR` to override the config directory.

On macOS, replace `Ctrl` with `Cmd` for all shortcuts below except `Ctrl+Space`.

| Shortcut | Action |
| :--- | :--- |
| `Ctrl+Enter` | Run statement at cursor or selection |
| `Ctrl+Shift+Enter` | Run the whole script |
| `Ctrl+.` | Cancel running query / script |
| `Ctrl+T` / `Ctrl+W` | New / close console tab |
| `Ctrl+Space` | Trigger code completion |
| `Ctrl+C` *(grid)* | Copy selected cell, row (TSV), or column |
| `F2` / Double-click *(grid)* | Edit cell (`Enter` keeps, `Esc` cancels) |
| `Ctrl+S` *(grid)* | Submit staged edits |
| `Ctrl+Alt+L` | Format SQL (undoable) |
| `Alt+Enter` | Quick fixes & refactorings |
| `Shift+F6` | Rename alias / CTE |
| `Ctrl+E` / `Ctrl+Shift+E` | Explain / Explain Analyze |
| `Ctrl+I` | AI assistant |
| `Ctrl+D` | Bookmark the current statement |
| `Ctrl+Alt+E` | Open Query History |
| `Ctrl+,` | Open Settings |
| `Ctrl+Q` | Quit |
| Double-click *(Explorer)* | Open table/view preview (default 500 rows) |

---

## Workspace Architecture

```text
crates/
├── tabula-core     # ConnectionConfig (+ SslMode, Environment, SshConfig), Value, Driver/Connection traits
├── tabula-drivers  # postgres (tokio-postgres + rustls), mysql (mysql_async), sqlite (rusqlite), ssh (russh)
├── tabula-config   # connections / consoles / history stores, OS keychain integration
├── tabula-sql      # dialect-aware lexer, script splitter, statement classifier, completion
├── tabula-meta     # schema & database object metadata models
├── tabula-export   # streaming CSV / TSV / JSON / SQL / Markdown / XML / HTML writers
├── tabula-transfer # data import / export & cross-connection transfer
├── tabula-compare  # schema and data comparison / diff generation
├── tabula-diagram  # ER diagram layout & models
├── tabula-introspect # full schema introspection (tables, indexes, constraints, views, routines, triggers) into tabula-meta
├── tabula-report   # report models, HTML and PDF rendering
├── tabula-ai       # AI assistant clients and SQL prompt builders
└── tabula-app      # GPUI desktop application (binary: `tabula`)
```

Drivers run asynchronously on **Tokio**, while the UI runs on **GPUI**'s main-thread executor and awaits driver work via `runtime::run`.

---

## Testing

```sh
cargo test --workspace                       # unit tests + SQLite (no server needed)
eval "$(scripts/test-db.sh up)"              # start PostgreSQL (TLS) + MySQL in Docker
cargo test --workspace                       # run PostgreSQL & MySQL integration tests
cargo test -p tabula-config -- --ignored     # test against the real OS keychain
scripts/test-db.sh down                      # stop test containers
```

---

## Roadmap

- **Completed**: Core workspace & driver traits, PostgreSQL / MySQL / SQLite drivers, TLS & SSH tunnels, multi-tab consoles with transactions & safety prompts, streaming result grid with column filters & inline editing, metadata cache & completion, query history, settings, AI assistant, and Linux / macOS / Windows packaging pipelines.
- **Next**: SSH jump hosts, persisted metadata cache, additional databases (DuckDB, ClickHouse, Redis, MongoDB), and signed production releases.
