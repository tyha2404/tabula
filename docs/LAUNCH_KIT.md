# Tabula — Phase 1 Launch Kit (GTM)

Bộ tài liệu sẵn sàng copy-paste để kéo **1.000 – 10.000+ developer đầu tiên** cho **Tabula** (`https://github.com/tyha2404/tabula`).

---

## 1. Kịch bản Video Demo 45 giây (Quay màn hình trước khi launch)

Mục tiêu: Cho người xem thấy **"Time-to-Wow" trong 10 giây đầu**. Không intro dài dòng, không nhạc ồn.

| Thời gian | Cảnh quay | Text overlay / Voiceover ngắn |
| :--- | :--- | :--- |
| **0:00 – 0:06** | Mở Tabula từ terminal / Spotlight — cửa sổ lên tức thì (< 1s). | *"Cold start in milliseconds. 100% Rust + GPUI."* |
| **0:06 – 0:15** | Kết nối PostgreSQL (hiện badge **Production** màu đỏ), chạy `SELECT` trả về hàng chục nghìn dòng, scroll + sort + filter cột mượt. | *"Streaming result grid. Zero JVM or Electron lag."* |
| **0:15 – 0:26** | Double-click sửa 1 cell, đổi giá trị, bấm **Preview** xem SQL `UPDATE` được sinh ra, rồi **Submit** trong transaction. | *"Inline grid editing with SQL preview & transaction control."* |
| **0:26 – 0:35** | Gõ `DELETE FROM users;` (không `WHERE`) trên Production → hiện hộp thoại cảnh báo an toàn. | *"Built-in guardrails for Production databases."* |
| **0:35 – 0:45** | Bấm `Ctrl+I` gọi AI Assistant giải thích / sinh SQL (schema-only context), kết thúc bằng link GitHub + lệnh cài. | *"Open source (Apache-2.0). Try Tabula today."* |

> Mẹo quay: Dùng độ phân giải 1920x1080 (zoom chữ editor lên 15-16px để xem trên điện thoại vẫn rõ), xuất MP4 < 15MB để nhúng trực tiếp vào Hacker News / Reddit / X.

---

## 2. Bài đăng Hacker News (`Show HN`)

**Title:**
> Show HN: Tabula – A fast, native database IDE written in Rust (GPUI)

**Body:**
```text
Hi HN,

I built Tabula, an open-source (Apache-2.0) native database IDE written 100% in Rust using GPUI (the GPU-accelerated UI framework behind Zed).

Repo: https://github.com/tyha2404/tabula

Why another SQL client?
I wanted something with the instant cold start and responsiveness of native macOS tools, but cross-platform (Linux, macOS, Windows), open source, and without JVM/Electron memory overhead or artificial tab limits.

What works today (MVP):
- PostgreSQL, MySQL/MariaDB, and SQLite (plus multi-DB per connection)
- Pure-Rust SSH tunnels (`russh`) with known_hosts TOFU verification & libpq-style TLS modes
- Credentials stored in OS Keychain (never plaintext on disk)
- Production safety: color-coded Dev/Staging/Prod badges, Read-only mode, manual/auto transactions, and confirmations before dangerous writes (e.g. UPDATE/DELETE without WHERE)
- Streaming result grid with column filters, CSV/TSV/JSON/SQL/Markdown export, and transactional inline editing with SQL preview
- Dialect-aware SQL splitting & metadata-backed autocomplete
- Optional BYOK AI assistant (Claude, Gemini, OpenAI-compatible) sending schema-only context

Would love feedback from folks who live in psql/DBeaver/DataGrip/TablePlus every day — especially on what's missing for your daily workflow.
```

---

## 3. Bài đăng Reddit (`r/rust`, `r/postgres`, `r/selfhosted`)

### `r/rust`
**Title:** `Tabula: A fast, native database IDE written 100% in Rust (GPUI + Tokio)`
- Nhấn mạnh kiến trúc Rust: GPUI UI thread + Tokio async drivers (`tokio-postgres`, `mysql_async`, `rusqlite`, `russh`), không phụ thuộc C/C++ runtime ngoài (trừ SQLite bundled), Apache-2.0.
- Mời cộng đồng góp ý về kiến trúc crate (`tabula-core`, `tabula-drivers`, `tabula-sql`, `tabula-app`).

### `r/postgres` & `r/selfhosted`
**Title:** `I built an open-source, native Postgres/MySQL/SQLite IDE in Rust with Production safety guardrails`
- Nhấn mạnh 3 điểm dev Postgres thích nhất:
  1. Badge **Production** (đỏ) + cảnh báo khi chạy `DELETE`/`UPDATE` thiếu `WHERE` hoặc `DROP/TRUNCATE`.
  2. Built-in SSH tunnel + TLS (`verify-full`) + OS Keychain.
  3. Inline editing có nút **Preview SQL** trước khi commit transaction.

---

## 4. Chuỗi bài X / Twitter (Launch Thread)

**Tweet 1 (kèm Video Demo 45s):**
> Meet Tabula — a fast, native database IDE written 100% in Rust (GPUI).
>
> • Instant startup, zero Electron/JVM bloat
> • PostgreSQL, MySQL, SQLite + pure-Rust SSH tunnels
> • Production guardrails & inline grid editing
> • Open-source (Apache-2.0)
>
> GitHub: https://github.com/tyha2404/tabula

**Tweet 2:**
> Why we built Production safety into the core:
> Every connection is tagged Dev (green), Staging (yellow), or Production (red).
> Try running `DELETE` without `WHERE` on Prod, and Tabula stops you before disaster strikes. Manual Tx mode keeps you in control.

**Tweet 3:**
> Install in one command on macOS/Linux (or grab Windows `.exe` / `.zip` on GitHub Releases):
> `curl -fsSL https://raw.githubusercontent.com/tyha2404/tabula/master/scripts/install.sh | sh`
>
> Stars & feedback on what DB/feature to prioritize next are hugely appreciated!

---

## 5. Checklist trước giờ G (Launch Day)

- [ ] Push tag `v0.1.0` để GitHub Actions build đủ Linux (`.tar.gz`, `.deb`), macOS Universal (`.dmg`, `.zip`), Windows (`.zip`, `-setup.exe`) và kiểm tra link tải hoạt động.
- [ ] Bật **GitHub Pages** (`Settings → Pages → Source: GitHub Actions`) để `docs/index.html` chạy tại `https://tyha2404.github.io/tabula/`.
- [ ] Gắn link GitHub Pages vào phần **About / Website** của repository trên GitHub.
- [ ] Quay video demo 45 giây theo kịch bản ở mục 1.
- [ ] Đăng `Show HN` vào khung giờ vàng (**19:30 – 21:30 giờ VN** / 07:30 – 09:30 EST) và trả lời mọi comment trong 3 giờ đầu.
