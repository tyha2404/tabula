# Tabula

**A fast, native database editor for PostgreSQL, MySQL / MariaDB and SQLite.**

Tabula is a desktop SQL client written 100% in Rust. It has no Electron and no JVM, starts quickly, stays light on memory, and runs on macOS, Linux and Windows.

[Download](https://github.com/tyha2404/tabula/releases) · [Website](https://tyha2404.github.io/tabula/) · [Report a bug](https://github.com/tyha2404/tabula/issues)

---

## Features

**Connect anywhere**
- PostgreSQL, MySQL / MariaDB and SQLite
- TLS / SSL and built-in SSH tunnels (agent, password or key file)
- Passwords kept in the OS keychain, never in plain text

**Write SQL comfortably**
- Smart autocomplete for tables, columns, aliases and keywords
- Errors and risky statements are underlined as you type, with quick fixes
- SQL formatter, query parameters, `EXPLAIN` plans as a tree
- Every tab has its own session; tabs are restored when you reopen the app

**Browse and edit data**
- Fast results grid that streams millions of rows without freezing
- Filter and sort on the server, follow foreign keys with one click
- Edit cells, add or delete rows, preview the SQL, then save in one transaction
- JSON and array values shown as a tree, paste rows straight from Excel

**Work safely**
- Color-coded environments: Development, Staging, **Production**
- Production writes run in a transaction and ask for confirmation
- Warnings for `UPDATE` / `DELETE` without `WHERE`, `DROP`, `TRUNCATE`
- Read-only connections and a log of every data change, with undo SQL

**Tools**
- Table designer, DDL viewer, ER diagrams and a visual query builder
- Schema compare and data compare, with migration / sync scripts
- Import CSV, Excel and JSON; export to CSV, Excel, JSON, SQL, HTML, PDF and more
- Copy tables between connections, even between different databases
- Server monitor (sessions, locks, kill), query history and bookmarks
- **AI assistant** (Claude, Gemini, OpenAI-compatible): writes, explains and fixes SQL. It only sends your schema, never your rows.

Light and dark themes are included.

---

## Install

**macOS / Linux**, quick install:

```sh
curl -fsSL https://raw.githubusercontent.com/tyha2404/tabula/master/scripts/install.sh | sh
```

Or download a package from [Releases](https://github.com/tyha2404/tabula/releases):

| Platform | Package |
| --- | --- |
| macOS (Apple Silicon & Intel) | `.dmg`, `.zip` |
| Linux | `.deb`, `.tar.gz` |
| Windows | `-setup.exe` installer, portable `.zip` |

> **macOS:** if the app is blocked as coming from an unidentified developer, run
> `xattr -cr /Applications/Tabula.app` once.

---

## Getting started

1. Open Tabula and click **Connections**.
2. Pick the database type, fill in the host and user (or paste a connection URL and click **Fill form**).
3. Click **Test Connection**, then **Save & Connect**.
4. Double-click a table in the explorer to see its data, or type SQL in the console and press `Ctrl+Enter`.

To connect without saving anything, start Tabula with
`TABULA_DATABASE_URL=postgres://user:pass@host/db`.

---

## Keyboard shortcuts

On macOS use `Cmd` instead of `Ctrl` (except `Ctrl+Space`).

| Shortcut | Action |
| --- | --- |
| `Ctrl+Enter` | Run the statement at the cursor |
| `Ctrl+Shift+Enter` | Run the whole script |
| `Ctrl+.` | Cancel the running query |
| `Ctrl+Space` | Autocomplete |
| `Ctrl+T` / `Ctrl+W` | New / close tab |
| `Ctrl+S` | Save grid edits |
| `Ctrl+Alt+L` | Format SQL |
| `Alt+Enter` | Quick fixes |
| `Ctrl+E` | Explain plan |
| `Ctrl+I` | AI assistant |
| `Ctrl+Alt+E` | Query history |
| `Ctrl+,` | Settings |

---

## Build from source

You need [Rust](https://rustup.rs) (the version is pinned in `rust-toolchain.toml`).

```sh
git clone https://github.com/tyha2404/tabula.git
cd tabula
cargo run -p tabula-app
```

On Linux, install these libraries first:

```sh
sudo apt install libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev libvulkan-dev libfontconfig-dev libfreetype-dev
```

To build installable packages, use `scripts/package.sh` (Linux / macOS), `scripts/package-macos.sh --universal` or `scripts/package-windows.ps1`. The packages are written to `dist/`.

---

## Contributing

Bug reports, ideas and pull requests are welcome.

```sh
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

The PostgreSQL and MySQL tests need Docker:

```sh
eval "$(scripts/test-db.sh up)"   # start test databases
cargo test --workspace
scripts/test-db.sh down
```

The code is a Cargo workspace in `crates/`. Database drivers are in `tabula-drivers`, SQL tooling in `tabula-sql`, and the desktop UI (built with [GPUI](https://www.gpui.rs)) in `tabula-app`. See [CLAUDE.md](CLAUDE.md) for an architecture overview.

---

## Roadmap

- SSH jump hosts
- More databases: DuckDB, ClickHouse, Redis, MongoDB
- Signed and notarized macOS builds

## License

[Apache-2.0](https://www.apache.org/licenses/LICENSE-2.0)
