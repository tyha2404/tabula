# Tabula — Đặc tả các Sprint còn lại (S7 → S19)

> Phiên bản tài liệu: 1.0 · Ngày: 2026-12-03 · Trạng thái hiện tại: **MVP hoàn tất (S1–S6)** +
> sửa dữ liệu trên lưới, nhiều database trong một kết nối, lọc theo cột, tìm/focus trong Explorer.
>
> Mục tiêu dài hạn (từ đầu dự án): một IDE cơ sở dữ liệu **100% Rust**, gộp điểm mạnh của
> **Valentina Studio** và **DataGrip**, có **mọi tính năng chỉ có ở bản Pro / trả phí** của cả hai.

---

## Mục lục

1. [Hiện trạng](#1-hiện-trạng)
2. [Nguyên tắc chung và Definition of Done](#2-nguyên-tắc-chung-và-definition-of-done)
3. [Lộ trình tổng quan](#3-lộ-trình-tổng-quan)
4. [Đặc tả từng sprint](#4-đặc-tả-từng-sprint)
   - [S7 — Data Editor nâng cao](#s7--data-editor-nâng-cao)
   - [S8 — Đối tượng CSDL và DDL](#s8--đối-tượng-csdl-và-ddl)
   - [S9 — SQL Intelligence 2](#s9--sql-intelligence-2)
   - [S10 — Import, Export và Data Transfer](#s10--import-export-và-data-transfer)
   - [S11 — ER Diagram](#s11--er-diagram)
   - [S12 — Schema Compare và Data Compare](#s12--schema-compare-và-data-compare)
   - [S13 — Visual Query Builder](#s13--visual-query-builder)
   - [S14 — Reports](#s14--reports)
   - [S15 — Quản trị server](#s15--quản-trị-server)
   - [S16 — Thêm loại CSDL](#s16--thêm-loại-csdl)
   - [S17 — Năng suất và kết nối nâng cao](#s17--năng-suất-và-kết-nối-nâng-cao)
   - [S18 — AI Assistant](#s18--ai-assistant)
   - [S19 — Phát hành 1.0](#s19--phát-hành-10)
5. [Ma trận tính năng Pro → Sprint](#5-ma-trận-tính-năng-pro--sprint)
6. [Backlog tồn đọng (từ các sprint trước)](#6-backlog-tồn-đọng-từ-các-sprint-trước)
7. [Rủi ro chung](#7-rủi-ro-chung)

---

## 1. Hiện trạng

| Khu vực | Đã có |
|---|---|
| Crates | `tabula-core` (cấu hình, `Driver`/`Connection`, `Value`), `tabula-drivers` (PostgreSQL, MySQL/MariaDB, SQLite, SSH tunnel), `tabula-config` (connections, consoles, history, settings, keychain), `tabula-sql` (lexer, splitter, analyzer, completion, `editable_source`), `tabula-export` (CSV/TSV/JSON/SQL INSERT/Markdown), `tabula-app` (GPUI + gpui-kit) |
| Kết nối | Connection manager, keychain, TLS (libpq `sslmode`), SSH tunnel (agent/password/key, known_hosts TOFU), môi trường Dev/Staging/Prod, read-only, nhiều database trong một kết nối (PG), ô chọn database theo console |
| Console | Tab console với session riêng, chạy câu tại con trỏ/script, transaction Auto/Manual, xác nhận câu lệnh nguy hiểm, lỗi có dòng/cột, gợi ý code theo metadata, Query History |
| Lưới kết quả | Stream theo batch, sắp xếp/lọc client-side, lọc theo cột (điều kiện hoặc danh sách giá trị, kiểu Valentina), menu chuột phải, copy/export, value viewer, **sửa dữ liệu** (UPDATE/INSERT/DELETE theo khoá chính, transactional, RETURNING) |
| Explorer | Database → schema → bảng → cột, cache metadata, tìm kiếm, focus một database và tìm bảng, double-click mở tab riêng cho bảng |
| Hệ thống | Settings (theme Light/Dark/System, font, các xác nhận...), nhớ kích thước cửa sổ, log file, đóng gói `.tar.gz` + `.deb`, workflow phát hành |
| Chất lượng | 121 test (unit + integration với PG/MySQL thật trong Docker + SSH server in-process), clippy `-D warnings`, kiểm thử UI thật qua X11 + XTest |

---

## 2. Nguyên tắc chung và Definition of Done

### 2.1 Nguyên tắc kỹ thuật

- **100% Rust.** Không dùng thư viện cần runtime C/C++ ngoài (OCI, ODBC, libpq...). Ngoại lệ phải
  ghi rõ trong sprint (ví dụ `ring`, SQLite bundled vốn đã dùng).
- **Logic thuần nằm ở crate thư viện** (`tabula-sql`, `tabula-core`, crate mới), có unit test.
  `tabula-app` chỉ giữ UI và nối dây.
- **Driver mở rộng qua trait.** Tính năng mới cần dữ liệu từ server thì thêm method vào
  `Connection` (có default `Unsupported` khi hợp lý) và cài cho đủ PG/MySQL/SQLite + `Tunneled`.
- **Không chặn UI thread.** I/O đi qua `runtime::run`, tác vụ nặng CPU đi qua `background_spawn`.
- **An toàn dữ liệu là mặc định.** Mọi thao tác ghi sinh ra SQL xem trước được, chạy trong
  transaction hoặc savepoint, tôn trọng read-only và xác nhận Production.
- **Bí mật không bao giờ ra file hay log.** Dùng keychain; `Debug` phải che mật khẩu.

### 2.2 Definition of Done (áp dụng cho mọi sprint)

1. `cargo fmt --all` sạch; `cargo clippy --workspace --all-targets -- -D warnings` sạch.
2. Có test cho logic mới; test integration với PG/MySQL (`scripts/test-db.sh up`) và SQLite.
3. **Kiểm thử UI thật**: chạy app ở X11 (`env -u WAYLAND_DISPLAY XMODIFIERS=@im=none`), thao tác
   bằng XTest, chụp màn hình xác nhận từng luồng chính. Ghi rõ luồng nào chưa thử bằng tay.
4. Cập nhật `README.md` (cách dùng, phím tắt, mục "Sprint N scope").
5. Không làm hỏng tính năng cũ (chạy lại toàn bộ test và các luồng UI chính).
6. Báo cáo cuối sprint: đã kiểm tra gì, chưa kiểm tra gì, giới hạn còn lại.

### 2.3 Quy ước ước lượng

Mỗi sprint khoảng 2 tuần. Độ phức tạp: **S** (nhỏ), **M** (vừa), **L** (lớn), **XL** (rất lớn, có thể tách).

---

## 3. Lộ trình tổng quan

| Sprint | Chủ đề | Độ phức tạp | Phụ thuộc |
|---|---|---|---|
| S7 | Data Editor nâng cao | L | — |
| S8 | Đối tượng CSDL và DDL | L | — |
| S9 | SQL Intelligence 2 | L | S8 (metadata đầy đủ) |
| S10 | Import, Export và Data Transfer | L | S8 (kiểu cột) |
| S11 | ER Diagram | XL | S8 |
| S12 | Schema Compare và Data Compare | L | S8 |
| S13 | Visual Query Builder | L | S8, S11 (canvas) |
| S14 | Reports | XL | S10 (export PDF), S13 |
| S15 | Quản trị server | M | — |
| S16 | Thêm loại CSDL | XL | S8 (API introspection ổn định) |
| S17 | Năng suất và kết nối nâng cao | M | — |
| S18 | AI Assistant | M | S8, S9 |
| S19 | Phát hành 1.0 | M | tất cả |

Thứ tự S15, S17 có thể đổi linh hoạt (không phụ thuộc).

---

## 4. Đặc tả từng sprint

### S7 — Data Editor nâng cao

**Mục tiêu:** biến lưới kết quả thành Data Editor ngang DataGrip/Valentina: làm việc với bảng
lớn ở phía server, đi theo khoá ngoại, xem từng bản ghi, thao tác nhiều ô.

**Phạm vi**

- **Lọc và sắp xếp phía server (tuỳ chọn cho tab mở từ bảng):** bộ lọc cột và sắp xếp được
  dịch thành `WHERE` / `ORDER BY` rồi chạy lại truy vấn, thay vì chỉ lọc dữ liệu đã tải. Có công
  tắc "Client / Server" trên thanh công cụ.
- **Phân trang và "Load more":** tab bảng tải theo trang (mặc định 500 dòng), hiển thị tổng số
  dòng (`SELECT count(*)` chạy nền, huỷ được), nút trang trước/sau, nhảy tới trang.
- **Điều hướng khoá ngoại:** ô thuộc cột FK có biểu tượng →; click mở bảng đích đã lọc theo giá
  trị (tab mới hoặc panel bên). Ngược lại: "Referencing rows" liệt kê các bảng tham chiếu tới
  dòng hiện tại.
- **Record view (dạng form):** xem/sửa một dòng theo chiều dọc, mũi tên chuyển dòng.
- **Chọn nhiều ô:** chọn vùng chữ nhật bằng Shift+click / kéo chuột; copy (TSV), **dán nhiều ô**
  từ clipboard (tạo các thay đổi chờ lưu), xoá nội dung vùng (đặt NULL).
- **Nhân bản dòng** (Duplicate row → dòng mới với giá trị copy, trừ khoá tự sinh).
- **Tìm và thay thế trong kết quả** (Ctrl+F trong lưới, Replace sinh thay đổi chờ lưu).
- **Value editor đầy đủ:** sửa JSON có định dạng và kiểm tra cú pháp, text dài nhiều dòng, BLOB
  (nạp từ file / lưu ra file / xem hex), ngày giờ với bộ chọn.
- **Optimistic locking:** khi lưu, `WHERE` thêm điều kiện giá trị cũ của các cột đã sửa (tuỳ chọn
  "Detect concurrent changes"); nếu 0 dòng khớp, báo xung đột và cho chọn ghi đè / tải lại.
- **Sửa kết quả có JOIN** khi mỗi cột map được về đúng một bảng có khoá chính trong kết quả
  (chỉ cho các cột của bảng đó).

**Thiết kế kỹ thuật**

- `tabula-sql`: module `rewrite` — bọc truy vấn gốc thành
  `SELECT * FROM (<query>) t WHERE … ORDER BY … LIMIT … OFFSET …` cho truy vấn tuỳ ý; với tab
  bảng thì sinh trực tiếp `SELECT * FROM schema.table WHERE …`. Dịch `ColumnFilter` → biểu thức
  SQL theo dialect (literal qua `tabula_export::sql_literal`, so sánh không phân biệt hoa thường:
  `ILIKE` cho PG, `LIKE` + collation cho MySQL, `LIKE` cho SQLite).
- `tabula-core`: `ColumnInfo` thêm `foreign_key: Option<ForeignKeyRef>`; trait thêm
  `list_foreign_keys(schema)` (dùng chung với S8).
- `grid.rs`: model selection vùng `(row_range, col_range)`; `PendingEdits` nhận batch thay đổi.
- `edit.rs`: `EditTarget` thêm chế độ optimistic (lưu giá trị gốc của cột đã sửa); hỗ trợ nhiều
  target trong một kết quả (JOIN).
- Lưu ý DataTable của gpui-component chưa có chọn vùng: cần lớp overlay tự vẽ, hoặc fork
  `TableState` (đánh giá ngay đầu sprint).

**Tiêu chí chấp nhận**

- Bảng 1 triệu dòng mở dưới 1 giây (trang đầu), RAM không tăng theo tổng số dòng.
- Lọc `price > 100` ở chế độ Server sinh đúng `WHERE` cho cả 3 dialect (test snapshot SQL).
- Click giá trị FK mở đúng dòng đích; "Referencing rows" đếm đúng.
- Dán vùng 3×4 từ bảng tính tạo đúng 12 thay đổi chờ lưu; Submit lưu đúng.
- Hai phiên sửa cùng một dòng: phiên lưu sau nhận cảnh báo xung đột (test integration).

**Rủi ro:** chọn vùng phụ thuộc khả năng mở rộng DataTable; truy vấn bọc subquery có thể chậm
với một số planner (cho phép tắt).

---

### S8 — Đối tượng CSDL và DDL

**Mục tiêu:** Explorer hiển thị đủ mọi loại đối tượng; xem và sinh DDL; tạo/sửa bảng bằng giao
diện; cache metadata lưu xuống đĩa.

**Phạm vi**

- **Introspection đầy đủ:** indexes, primary/unique/foreign keys, check constraints, views (kèm
  định nghĩa), materialized views, sequences, functions/procedures (chữ ký + body), triggers,
  types/enums (PG), extensions (PG), events (MySQL).
- **Explorer:** nhóm theo loại (Tables, Views, Functions, Sequences…), biểu tượng riêng, đếm số
  lượng; menu chuột phải: Open, View DDL, Copy name, Drop… (có xác nhận), Refresh.
- **DDL viewer:** tab chỉ đọc hiển thị `CREATE …` của đối tượng (PG: dựng từ catalog vì không có
  `SHOW CREATE`; MySQL: `SHOW CREATE TABLE/VIEW/…`; SQLite: `sqlite_master.sql`).
- **Table designer:** tạo/sửa bảng bằng form (cột, kiểu, NULL, default, PK, unique, FK, index,
  comment); luôn có tab **SQL preview** của `CREATE/ALTER`; áp dụng trong transaction.
- **Generate SQL:** SELECT/INSERT/UPDATE/DELETE mẫu cho bảng; "Copy as DDL" cho nhiều đối tượng.
- **Cache metadata lưu đĩa:** lưu theo `connection id + database`, nạp ngay khi kết nối, làm mới
  nền và chỉ cập nhật phần thay đổi; tuỳ chọn tự làm mới khi chạy DDL trong console.

**Thiết kế kỹ thuật**

- Crate mới **`tabula-meta`**: mô hình đối tượng (`Table`, `Column`, `Index`, `Constraint`,
  `Routine`, `Trigger`, `Sequence`, `View`…), serialize (bincode/serde) cho cache đĩa, và
  **DDL generator theo dialect**. `tabula_sql::Catalog` trở thành view rút gọn của mô hình này.
- `Connection`: thêm `introspect(schema, kinds) -> SchemaObjects` (một lần quét theo loại, tránh
  N+1), cài cho PG (pg_catalog), MySQL (information_schema), SQLite (pragma).
- `tabula-sql::ddl_diff` (dùng lại ở S12): từ mô hình cũ và mới sinh `ALTER` tối thiểu, có test
  khứ hồi (generate → apply → introspect → so sánh).

**Tiêu chí chấp nhận**

- DDL sinh ra cho bảng mẫu (đủ loại ràng buộc) chạy lại được trên database trống và introspect
  ra mô hình giống hệt (test khứ hồi trên cả 3 CSDL).
- Table designer: thêm cột + FK + index, preview SQL đúng, áp dụng thành công, Explorer tự cập nhật.
- Kết nối lại một database 2 000 bảng: Explorer hiện ngay từ cache (< 200 ms), làm mới nền.

**Rủi ro:** độ phủ cú pháp DDL rất rộng (partition, generated columns, collation…): bắt đầu
từ tập phổ biến, đánh dấu "không hỗ trợ" thay vì sinh sai.

---

### S9 — SQL Intelligence 2

**Mục tiêu:** trình soạn SQL ngang DataGrip: định dạng, kiểm tra lỗi khi gõ, điều hướng,
refactor, tham số truy vấn, xem kế hoạch thực thi.

**Phạm vi**

- **SQL formatter** (Ctrl+Alt+L): cấu hình hoa/thường keyword, thụt lề, xuống dòng mệnh đề, dấu
  phẩy đầu/cuối dòng; định dạng vùng chọn hoặc toàn bộ; giữ nguyên comment.
- **Inspections khi gõ** (gạch chân + tooltip + quick fix):
  - bảng/cột không tồn tại (theo metadata), alias trùng, cột mơ hồ;
  - `UPDATE/DELETE` không `WHERE`; `SELECT *` trong `INSERT … SELECT`;
  - so sánh với `NULL` bằng `=`; lỗi cú pháp cơ bản (parser chịu lỗi).
- **Điều hướng:** Ctrl+click / F12 vào bảng, cột, alias → mở trong Explorer hoặc DDL; tìm tham
  chiếu của alias trong câu.
- **Refactor:** đổi tên alias/CTE trong câu; "Expand `*`" thành danh sách cột; "Qualify columns".
- **Live templates / snippets:** `sel`, `ins`, `upd`, `join`… có biến nhảy Tab; người dùng tự
  định nghĩa (lưu trong `snippets.toml`).
- **Tham số truy vấn:** nhận `:name`, `$1`, `?`, `${var}`; khi chạy hiện hộp thoại nhập giá trị
  (nhớ lần trước), gửi dưới dạng tham số bind thật (không nối chuỗi).
- **Explain plan:** nút "Explain" / "Explain Analyze" — PG `EXPLAIN (FORMAT JSON)`, MySQL
  `EXPLAIN FORMAT=JSON`, SQLite `EXPLAIN QUERY PLAN`; hiển thị cây node + bảng chi phí, tô màu
  node đắt nhất; xuất JSON.
- **Gợi ý code nâng cao:** gợi ý JOIN theo FK (`JOIN orders o ON o.user_id = u.id`), cột của CTE và
  subquery, tham số hàm (signature help), mọi schema trong `search_path`.

**Thiết kế kỹ thuật**

- `tabula-sql`: **parser chịu lỗi** sinh AST rút gọn (statement → clauses → table refs → column
  refs, kèm span) trên nền lexer hiện có. Dùng chung cho formatter, inspections, điều hướng,
  completion. Không phụ thuộc parser C.
- Inspections chạy nền theo debounce (~300 ms) trên tab đang mở; trả về `Vec<Diagnostic>` hiển thị
  qua API diagnostics của editor gpui-component.
- `Connection::execute_with_params(sql, params)` cho tham số bind (PG `$n`, MySQL `?`, SQLite `?`).
- Explain: module `explain` chuẩn hoá plan của 3 CSDL về `PlanNode { op, cost, rows, time, children }`.

**Tiêu chí chấp nhận**

- Định dạng 200 câu SQL mẫu ra đúng, không đổi ngữ nghĩa (so sánh token trước/sau, bỏ khoảng trắng).
- Gõ `SELECT nope FROM users` hiện gạch chân "unknown column" trong vòng 0,5 giây.
- `:id` hỏi giá trị và chạy dạng bind trên cả 3 CSDL (test integration).
- Explain hiển thị cây đúng cho một truy vấn JOIN trên PG và MySQL.

---

### S10 — Import, Export và Data Transfer

**Mục tiêu:** đưa dữ liệu vào/ra mọi định dạng phổ biến và chuyển dữ liệu giữa các CSDL.

**Phạm vi**

- **Export:** thêm **Excel (.xlsx)**, XML, HTML, JSON Lines, SQL `UPDATE`/`MERGE`/upsert; export
  **cả bảng hoặc kết quả truy vấn đầy đủ** (không chỉ phần đã tải) bằng cursor phía server, có
  thanh tiến độ và nút huỷ; tuỳ chọn định dạng số/ngày, encoding, dấu phân cách, nén `.gz`.
- **Import vào bảng:** CSV/TSV, Excel, JSON/JSONL; wizard: chọn file → xem trước 100 dòng → map
  cột (tự khớp theo tên, chuyển kiểu) → chế độ (append / truncate trước / upsert theo khoá) → chạy
  theo batch trong transaction, báo dòng lỗi (bỏ qua / dừng).
- **Tạo bảng từ file:** suy luận kiểu cột từ dữ liệu mẫu, sinh `CREATE TABLE` cho người dùng sửa.
- **Data transfer DB → DB:** chọn bảng nguồn (khác kết nối, khác loại CSDL) → đích (bảng có sẵn
  hoặc tạo mới, map kiểu tự động: PG ⇄ MySQL ⇄ SQLite) → copy theo stream, song song nhiều bảng,
  giữ thứ tự theo FK.
- **Lưu cấu hình import/export** thành preset để chạy lại.

**Thiết kế kỹ thuật**

- `tabula-export`: thêm writer `xlsx` (crate `rust_xlsxwriter`, thuần Rust), `xml`, `html`, `jsonl`.
- Crate mới **`tabula-transfer`**: reader (CSV qua `csv`, Excel qua `calamine`, JSON qua `serde_json`
  stream) → pipeline `RowSource → Transform → RowSink`; sink ghi bằng multi-row `INSERT`
  (PG có thể dùng `COPY FROM STDIN` qua tokio-postgres).
- Bảng map kiểu giữa các dialect ở `tabula-meta`.
- `Connection::open_cursor(sql)` / server-side cursor cho export lớn (PG `DECLARE CURSOR`,
  MySQL stream unbuffered, SQLite step).

**Tiêu chí chấp nhận**

- Export 5 triệu dòng ra CSV với RAM ổn định (< 200 MB) và huỷ được giữa chừng.
- Import file Excel 100 000 dòng vào PG qua wizard, dòng lỗi được liệt kê kèm lý do.
- Chuyển một schema 20 bảng có FK từ MySQL sang PG; số dòng và kiểu cột đúng (test integration).

---

### S11 — ER Diagram

**Mục tiêu:** sơ đồ thực thể–quan hệ tương tác: dựng từ CSDL, chỉnh sửa và sinh DDL (Valentina
Diagram Editor + DataGrip Diagrams).

**Phạm vi**

- **Reverse engineering:** chọn schema/bảng → sơ đồ bảng (cột, kiểu, PK/FK) + đường quan hệ.
- **Canvas:** kéo thả, zoom, pan, minimap, chọn nhiều, căn lề, tự sắp xếp (layered / force-directed),
  ẩn/hiện cột, gom nhóm màu, ghi chú.
- **Ký hiệu:** crow's foot, IDEF1X (tuỳ chọn), cardinality theo nullability/unique.
- **Forward engineering:** thêm bảng/cột/quan hệ trên sơ đồ → sinh DDL (dùng generator S8) → xem
  trước → áp dụng; đồng bộ sơ đồ ↔ CSDL (hiện chênh lệch, dùng diff S12).
- **Lưu sơ đồ** (`.tabula-diagram`, JSON: vị trí, màu, nhóm) cạnh project; export **PNG, SVG, PDF**.
- Mở sơ đồ từ Explorer (chuột phải schema → "Show diagram").

**Thiết kế kỹ thuật**

- Crate mới **`tabula-diagram`**: mô hình sơ đồ, thuật toán layout (thuần Rust; tham khảo Sugiyama
  cho layered), hit-testing, định tuyến đường nối tránh bảng (orthogonal routing).
- UI: element GPUI tự vẽ (`canvas` / custom `Element`) với paint path; virtual hoá khi > 300 bảng.
- Export SVG tự sinh từ mô hình; PNG qua render offscreen (`resvg`/`tiny-skia`, thuần Rust).

**Tiêu chí chấp nhận**

- Schema 150 bảng dựng sơ đồ dưới 2 giây, kéo/zoom mượt (≥ 50 fps trên máy dev).
- Thêm quan hệ trên sơ đồ sinh đúng `ALTER TABLE … ADD FOREIGN KEY`, áp dụng xong sơ đồ khớp CSDL.
- Export SVG/PNG mở được trong trình xem ảnh, đúng nội dung.

**Rủi ro:** khối lượng UI lớn nhất dự án; nên làm bản chỉ đọc (reverse + layout + export) trước,
phần chỉnh sửa (forward) có thể sang sprint sau nếu trễ.

---

### S12 — Schema Compare và Data Compare

**Mục tiêu:** so sánh và đồng bộ cấu trúc lẫn dữ liệu giữa hai CSDL (tính năng Pro của cả hai sản phẩm).

**Phạm vi**

- **Schema compare:** chọn nguồn và đích (hai kết nối / hai database / hai schema / snapshot đã lưu)
  → cây khác biệt theo đối tượng (Added / Removed / Changed), xem DDL hai bên cạnh nhau có tô màu.
- **Migration script:** chọn các khác biệt cần áp dụng → sinh script theo thứ tự phụ thuộc
  (drop FK trước, tạo bảng trước khi thêm FK…), cảnh báo thao tác mất dữ liệu, chạy trong transaction
  (nơi CSDL hỗ trợ DDL transactional) hoặc lưu ra file.
- **Snapshot schema:** lưu mô hình metadata ra file để so sánh sau (ví dụ trước/sau release).
- **Data compare:** hai bảng (khác kết nối) so theo khoá chính: dòng chỉ có ở nguồn / đích / khác
  nhau (tô ô khác); sinh script `INSERT/UPDATE/DELETE` đồng bộ; xử lý bảng lớn theo khối khoá
  (hash từng khối, chỉ tải chi tiết khối lệch).
- **SQL diff:** so sánh hai đoạn SQL/hai file (hai console).

**Thiết kế kỹ thuật**

- `tabula-meta::diff`: so sánh mô hình đối tượng (khớp theo tên, phát hiện đổi tên theo heuristic
  có xác nhận), sinh `Vec<Change>` → `ddl_diff` sinh SQL theo dialect đích.
- Data compare: crate `tabula-transfer` (đọc stream có sắp xếp theo PK), so khối bằng hash
  (`xxhash`/`blake3`), merge-join hai luồng.

**Tiêu chí chấp nhận**

- So sánh hai database PG lệch 30 thay đổi: phát hiện đủ, script áp dụng xong thì so sánh lại ra 0 khác biệt.
- Data compare hai bảng 1 triệu dòng lệch 100 dòng hoàn tất < 30 giây trên localhost, script đồng bộ đúng.

---

### S13 — Visual Query Builder

**Mục tiêu:** xây truy vấn bằng kéo thả (Valentina Query Builder), đồng bộ hai chiều với SQL.

**Phạm vi**

- Canvas: kéo bảng từ Explorer vào, tự nối theo FK, đổi loại JOIN (inner/left/right/full) bằng
  menu trên đường nối.
- Lưới thiết kế: cột chọn, alias, aggregate (count/sum/avg/min/max), GROUP BY, sắp xếp, điều kiện
  (AND/OR lồng nhau), HAVING, LIMIT, DISTINCT.
- **Đồng bộ hai chiều:** sửa trên builder → SQL cập nhật; sửa SQL → builder dựng lại nếu parse được
  (dùng parser S9), báo rõ phần không biểu diễn được.
- Chạy thử ngay (xem trước 100 dòng); gửi SQL sang console; lưu truy vấn đã dựng.

**Thiết kế kỹ thuật**

- Mô hình `QueryModel` trong `tabula-sql` ⇄ AST S9 (render và parse); canvas dùng lại engine
  vẽ/kéo của `tabula-diagram` (S11).

**Tiêu chí chấp nhận**

- Dựng truy vấn 3 bảng có JOIN, GROUP BY, HAVING chỉ bằng chuột; SQL sinh ra chạy đúng trên cả 3 CSDL.
- Dán một truy vấn JOIN + WHERE vào SQL: builder dựng lại đúng bảng, join và điều kiện.

---

### S14 — Reports

**Mục tiêu:** thiết kế và xuất báo cáo từ dữ liệu (Valentina Reports — tính năng Pro đặc trưng).

**Phạm vi**

- **Report designer:** các band (header/detail/group/footer), phần tử text, field, hình ảnh, đường kẻ,
  barcode/QR, biểu thức tính toán (tổng, đếm, định dạng số/ngày), nhóm nhiều cấp, ngắt trang.
- Nguồn dữ liệu: truy vấn SQL (có tham số S9) hoặc truy vấn từ Query Builder.
- **Xem trước** trong app; **xuất PDF**, HTML, PNG; in.
- **Biểu đồ** trong báo cáo và trong lưới kết quả (cột, đường, tròn) từ kết quả truy vấn.
- Lưu report (`.tabula-report`, JSON), chạy lại với tham số; tuỳ chọn chạy định kỳ (xem S17).

**Thiết kế kỹ thuật**

- Crate mới **`tabula-report`**: mô hình layout, engine phân trang, renderer ra PDF (thuần Rust,
  ví dụ `printpdf`/`krilla`), HTML và ảnh (dùng chung `tiny-skia` với S11). Font nhúng, hỗ trợ
  tiếng Việt (Unicode, shaping).

**Tiêu chí chấp nhận**

- Báo cáo bán hàng nhóm theo tháng có tổng phụ, 2 000 dòng xuất PDF đúng phân trang trong < 3 giây.
- Văn bản tiếng Việt có dấu hiển thị đúng trong PDF.

**Rủi ro:** XL — có thể tách S14a (engine + PDF + designer cơ bản) và S14b (biểu đồ, barcode, lập lịch).

---

### S15 — Quản trị server

**Mục tiêu:** công cụ DBA cơ bản trong IDE (DataGrip Sessions + Valentina Admin).

**Phạm vi**

- **Sessions / processes:** danh sách phiên (user, db, trạng thái, câu đang chạy, thời gian), làm mới
  tự động; **Cancel query / Kill session** (có xác nhận).
- **Locks:** ai đang chặn ai (PG `pg_locks` + `pg_blocking_pids`, MySQL `performance_schema`).
- **Users & roles:** liệt kê, tạo/sửa/xoá, đổi mật khẩu, **GRANT/REVOKE** bằng lưới quyền theo
  đối tượng; luôn xem trước SQL.
- **Server dashboard:** kích thước database/bảng/index, kết nối hiện tại, cache hit ratio, câu chậm
  (PG `pg_stat_statements` nếu có), biến cấu hình server (chỉ đọc + tìm kiếm).
- **Maintenance:** VACUUM/ANALYZE/REINDEX (PG), OPTIMIZE/ANALYZE TABLE (MySQL), VACUUM/integrity
  check (SQLite).
- **Backup / Restore:** dump logic (schema + dữ liệu) ra file SQL bằng engine export của Tabula
  (không cần `pg_dump`); restore = chạy script có tiến độ; tuỳ chọn gọi `pg_dump`/`mysqldump` nếu
  có trên máy (ghi rõ là công cụ ngoài).

**Tiêu chí chấp nhận**

- Kill một phiên đang chạy `pg_sleep(100)` từ màn hình Sessions; phiên đó nhận lỗi bị huỷ.
- Tạo user, cấp SELECT trên một bảng, đăng nhập bằng user đó chỉ đọc được bảng đó (test integration).
- Backup database mẫu rồi restore vào database trống: schema compare (S12) ra 0 khác biệt.

---

### S16 — Thêm loại CSDL

**Mục tiêu:** mở rộng ra các CSDL phổ biến khác **có driver thuần Rust**.

**Phạm vi (theo thứ tự ưu tiên)**

| CSDL | Driver đề xuất | Ghi chú |
|---|---|---|
| Microsoft SQL Server | `tiberius` (TDS, thuần Rust, TLS rustls) | Dialect T-SQL, `GO` batch, `TOP`, schema `dbo` |
| ClickHouse | `clickhouse` crate (HTTP/native) | Read-mostly, không transaction; editor dữ liệu chỉ cho MergeTree có khoá |
| MongoDB | `mongodb` (official, thuần Rust) | Không phải SQL: console dùng cú pháp shell/JSON, lưới hiển thị document, cây field |
| Redis | `redis` crate | Trình duyệt key theo pattern, xem/sửa string/hash/list/set/zset/stream, TTL |
| CockroachDB, YugabyteDB, TimescaleDB, Supabase, Neon | Dùng driver PostgreSQL | Kiểm thử tương thích và đặc thù introspection |
| MariaDB, TiDB, PlanetScale | Dùng driver MySQL | Kiểm thử tương thích |
| libSQL / Turso | `libsql` client | Kiểm tra mức thuần Rust trước khi nhận |

**Ngoài phạm vi (vi phạm nguyên tắc 100% Rust):** Oracle (cần OCI), DB2, DuckDB (bundled C++),
ODBC chung. Ghi nhận để xem xét lại nếu có driver thuần Rust.

**Thiết kế kỹ thuật**

- `DriverKind` mở rộng; `Dialect` mới trong `tabula-sql` (lexer: `[ident]` và `GO` cho T-SQL…).
- Tách khái niệm **SQL driver** và **non-SQL driver** (Mongo/Redis) trong `tabula-core`: trait
  `Connection` hiện có cho SQL; trait riêng `DocumentConnection` / `KeyValueConnection`, mỗi loại có
  view UI riêng.
- Ma trận khả năng (`Capabilities`): transaction, sửa dữ liệu, schema, explain… để UI tự ẩn/hiện.

**Tiêu chí chấp nhận**

- SQL Server: kết nối (TLS), duyệt schema, chạy truy vấn, sửa dữ liệu, cancel — integration test
  với container `mcr.microsoft.com/mssql/server`.
- MongoDB và Redis: duyệt, truy vấn, sửa một document/key — integration test với container.

---

### S17 — Năng suất và kết nối nâng cao

**Mục tiêu:** quy trình làm việc hằng ngày nhanh hơn, kết nối được các hạ tầng phức tạp.

**Phạm vi**

- **SSH nâng cao:** jump host nhiều chặng (ProxyJump), nhập cấu hình từ `~/.ssh/config`, hỏi xác nhận
  host key mới bằng hộp thoại (thay vì TOFU im lặng), SSH certificate.
- **Proxy:** SOCKS5/HTTP proxy cho kết nối; kết nối qua Unix socket (PG/MySQL).
- **Projects / workspaces:** nhóm kết nối, console, sơ đồ, report theo dự án; mở nhiều project.
- **File SQL:** mở/lưu console thành file `.sql` trong thư mục dự án (thân thiện Git), theo dõi thay
  đổi file từ ngoài.
- **Local history:** lịch sử phiên bản của từng console/file, xem diff, khôi phục.
- **Search everywhere** (Shift Shift / Ctrl+Shift+A): tìm bảng, cột, console, lệnh, kết nối, history.
- **Bookmarks:** đánh dấu đối tượng/truy vấn hay dùng.
- **Keymap tuỳ biến** (`keymap.toml`) và preset kiểu DataGrip/VS Code.
- **Tác vụ định kỳ:** chạy truy vấn/export/report theo lịch khi app mở (cron đơn giản), lưu kết quả ra file.
- **Lưu trạng thái Explorer:** focus, nút đang mở, theo từng kết nối.
- **Lọc danh sách database** theo mẫu tên trong cấu hình kết nối.

**Tiêu chí chấp nhận**

- Kết nối PG qua 2 chặng SSH (bastion → app server → DB) trong integration test (server SSH in-process
  chuỗi 2 tầng).
- Mở `~/.ssh/config` có `Host`/`ProxyJump`, tạo kết nối chỉ bằng chọn alias.
- Search everywhere tìm một cột trong database 2 000 bảng dưới 100 ms (từ cache S8).

---

### S18 — AI Assistant

**Mục tiêu:** trợ lý AI trong IDE (tương đương DataGrip AI Assistant — tính năng trả phí), tôn
trọng quyền riêng tư.

**Phạm vi**

- **Hỏi bằng ngôn ngữ tự nhiên → SQL** (tiếng Việt và tiếng Anh), dùng ngữ cảnh schema của
  database đang dùng (chỉ metadata, không gửi dữ liệu dòng trừ khi người dùng cho phép).
- **Giải thích truy vấn**, **giải thích lỗi và đề xuất sửa** (từ lỗi server + vị trí lỗi),
  **tối ưu truy vấn** dựa trên Explain (S9).
- **Sinh** tên cột/comment/test data; chuyển SQL giữa các dialect.
- Kết quả luôn hiển thị dạng **diff/đề xuất**, người dùng bấm chèn hoặc chạy (không tự chạy).
- **Kiểm soát riêng tư:** tắt hoàn toàn được; chọn phạm vi ngữ cảnh gửi đi (schema hiện tại / bảng
  được chọn); không gửi gì từ kết nối Production trừ khi bật riêng; API key lưu keychain.

**Thiết kế kỹ thuật**

- Crate mới **`tabula-ai`**: client Claude API (streaming), mặc định model mới nhất
  (`claude-opus-5-5` cho chất lượng, `claude-haiku-5-5` cho gợi ý nhanh), cho phép đổi trong Settings;
  dựng prompt có ngữ cảnh schema rút gọn (giới hạn token, ưu tiên bảng liên quan theo tên/FK).
- Kiểm tra SQL sinh ra bằng parser S9 và `analyze` (đánh dấu câu nguy hiểm như mọi câu khác).

**Tiêu chí chấp nhận**

- "Tổng doanh thu theo tháng năm 2026 của từng khách hàng" sinh SQL đúng cho schema mẫu, chạy được.
- Lỗi "column does not exist" → đề xuất sửa đúng tên cột.
- Khi tắt AI, không có request mạng nào tới API (kiểm tra bằng test).

---

### S19 — Phát hành 1.0

**Mục tiêu:** sẵn sàng phát hành rộng rãi trên Linux, macOS, Windows.

**Phạm vi**

- **Build đa nền tảng chính thức:** macOS (ký + notarize, `.dmg`, universal), Windows (ký, MSI/MSIX),
  Linux (`.deb`, `.rpm`, AppImage, Flatpak); kiểm thử thật trên từng hệ.
- **Keychain từng nền tảng:** macOS Keychain, Windows Credential Manager (crate `keyring` tương ứng).
- **Tự cập nhật** (kiểm tra phiên bản, tải và xác minh chữ ký), kênh stable/beta.
- **Hiệu năng:** lưới 10 triệu dòng với giới hạn RAM (spill ra đĩa hoặc paging bắt buộc), khởi động
  < 1 giây, profiling và benchmark trong CI.
- **Báo lỗi crash** (opt-in, không gửi dữ liệu nhạy cảm), màn hình "Report a problem" kèm log.
- **Đa ngôn ngữ giao diện:** tiếng Anh + **tiếng Việt** (hạ tầng i18n, file dịch).
- **Accessibility:** điều hướng bàn phím đầy đủ, nhãn cho screen reader (gpui-component đã có role/aria).
- **Tài liệu:** site hướng dẫn, phím tắt, FAQ; license chính thức (file `LICENSE`), changelog.
- **Theme:** thêm theme có sẵn và nạp theme tuỳ biến (ThemeRegistry của gpui-component).

**Tiêu chí chấp nhận**

- Gói cài trên 3 hệ điều hành cài/chạy/gỡ sạch; tự cập nhật từ bản 1.0.0 lên 1.0.1 thành công.
- Bộ test UI chính (kết nối, chạy truy vấn, sửa dữ liệu, export) chạy tự động trong CI trên Linux.
- Toàn bộ giao diện có bản tiếng Việt.

---

## 5. Ma trận tính năng Pro → Sprint

| Tính năng (bản Pro / trả phí) | Valentina Studio Pro | DataGrip | Trạng thái / Sprint |
|---|---|---|---|
| Gợi ý code theo metadata | ✓ | ✓ | **Đã có** (nâng cấp S9) |
| Sửa dữ liệu trong lưới, lọc/sắp xếp | ✓ | ✓ | **Đã có** (nâng cấp S7) |
| Lọc theo cột kiểu Excel | ✓ | ✓ | **Đã có** (server-side S7) |
| SSH tunnel, SSL | ✓ | ✓ | **Đã có** (jump host S17) |
| Query history | ✓ | ✓ | **Đã có** |
| Điều hướng khoá ngoại, record view | ✓ | ✓ | S7 |
| Table designer, DDL viewer/generator | ✓ | ✓ | S8 |
| SQL formatter, inspections, refactor | — | ✓ | S9 |
| Explain plan trực quan | ✓ | ✓ | S9 |
| Tham số truy vấn | ✓ | ✓ | S9 |
| Import/Export Excel, XML, JSON | ✓ | ✓ | S10 |
| Data transfer giữa các CSDL | ✓ | ✓ | S10 |
| ER Diagram (reverse + forward) | ✓ | ✓ | S11 |
| Schema compare & migration | ✓ | ✓ | S12 |
| Data compare | ✓ | ✓ | S12 |
| Visual query builder | ✓ | — | S13 |
| Report designer, PDF | ✓ | — | S14 |
| Biểu đồ từ dữ liệu | ✓ | ✓ | S14 |
| Sessions, kill, locks | ✓ | ✓ | S15 |
| Users, roles, grants | ✓ | ✓ | S15 |
| Backup / restore | ✓ | ✓ | S15 |
| SQL Server, Mongo, Redis, ClickHouse | ✓ (một phần) | ✓ | S16 |
| Projects, file SQL, local history | ✓ | ✓ | S17 |
| Search everywhere, bookmarks, keymap | — | ✓ | S17 |
| Tác vụ định kỳ | ✓ | — | S17 |
| AI Assistant | — | ✓ (trả phí) | S18 |
| Đa nền tảng, tự cập nhật | ✓ | ✓ | S19 (Linux đã có) |

---

## 6. Backlog tồn đọng (từ các sprint trước)

Đưa vào sprint tương ứng hoặc xử lý xen kẽ:

| # | Mục | Đề xuất |
|---|---|---|
| B1 | Bộ lọc cột chỉ chạy trên dữ liệu đã tải | S7 (server-side) |
| B2 | Danh sách giá trị của bộ lọc tối đa 1 000 giá trị | S7 (lấy `DISTINCT … LIMIT` từ server) |
| B3 | Chưa phát hiện dòng bị phiên khác sửa trước khi Submit | S7 (optimistic locking) |
| B4 | Chưa dán nhiều ô, nhân bản dòng, sửa kết quả JOIN | S7 |
| B5 | Mọi giá trị nhập gửi dạng chuỗi; cột nhị phân cần cú pháp riêng | S7 (value editor theo kiểu) |
| B6 | Cache metadata chưa lưu đĩa | S8 |
| B7 | Gợi ý code chưa biết cột của CTE/subquery, chưa đủ `search_path` | S9 |
| B8 | Mỗi database đã mở trong Explorer giữ một kết nối tới khi ngắt | S8: đóng kết nối nhàn rỗi sau N phút, mở lại khi cần |
| B9 | Console nhớ database nhưng chưa nhớ thuộc kết nối nào | S17 (projects) |
| B10 | Focus/trạng thái Explorer chưa nhớ sau khi mở lại app | S17 |
| B11 | TOFU host key không hỏi người dùng | S17 |
| B12 | Chưa lọc danh sách database theo mẫu | S17 |
| B13 | macOS/Windows build chưa từng chạy; chưa có file `LICENSE`; `Maintainer` của `.deb` là placeholder | S19 (license và maintainer cần chủ dự án quyết định) |
| B14 | DataTable của gpui-component: menu chuột phải không mở trên ô (đã vá phía Tabula), chưa có chọn vùng | Báo upstream; S7 cân nhắc fork |
| B15 | Kiểm thử UI hiện chạy thủ công bằng script XTest | S19: đưa vào CI (Xvfb + script) |

---

## 7. Rủi ro chung

| Rủi ro | Ảnh hưởng | Giảm thiểu |
|---|---|---|
| Giới hạn của gpui-component (DataTable, canvas, menu) | Chậm S7, S11, S13 | Spike kỹ thuật đầu sprint; sẵn sàng fork component; báo lỗi upstream |
| Nguyên tắc 100% Rust loại bỏ một số CSDL/thư viện | Thiếu Oracle, DuckDB | Ghi rõ ngoài phạm vi; theo dõi driver thuần Rust mới |
| Độ phủ cú pháp SQL/DDL rộng | Sinh SQL sai | Test khứ hồi trên DB thật; đánh dấu "không hỗ trợ" thay vì đoán |
| Khối lượng S11/S14 lớn | Trễ tiến độ | Tách a/b; bản chỉ đọc trước |
| Thao tác ghi nhầm trên Production | Mất dữ liệu người dùng | Mọi thao tác ghi: preview SQL, transaction/savepoint, xác nhận Production, read-only |
| Rò rỉ dữ liệu qua AI (S18) | Vi phạm riêng tư | Mặc định chỉ gửi metadata, tắt cho Production, có công tắc tắt hẳn |
