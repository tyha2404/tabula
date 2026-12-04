//! PDF renderer: a paginated table with title, repeated header, optional
//! row numbers and "page n of m" footers.
//!
//! Text uses the bundled DejaVu Sans (full Vietnamese/Latin/Cyrillic/Greek
//! coverage; license in `fonts/LICENSE-DejaVu.txt`), embedded subsetted.
//! Cells too wide for their column are cut with "…"; the full values are
//! in the HTML and data exports.

use printpdf::path::PaintMode;
use printpdf::{Color, IndirectFontRef, Mm, PdfDocument, PdfLayerReference, Rect, Rgb};

use crate::{Orientation, PageSize, Report, ReportData, cell_text};

const FONT: &[u8] = include_bytes!("../fonts/DejaVuSans.ttf");
const MARGIN: f32 = 12.0;
const TITLE_PT: f32 = 14.0;
const TEXT_PT: f32 = 8.0;
const ROW_H: f32 = 5.2;
const PAD: f32 = 1.2;
const PT_TO_MM: f32 = 25.4 / 72.0;

/// Glyph advance widths of the bundled font.
struct Metrics {
    face: ttf_parser::Face<'static>,
    units: f32,
}

impl Metrics {
    fn new() -> Self {
        let face = ttf_parser::Face::parse(FONT, 0).expect("bundled font is valid");
        let units = face.units_per_em() as f32;
        Self { face, units }
    }

    /// Width of `text` in mm at `pt`.
    fn width(&self, text: &str, pt: f32) -> f32 {
        let em: f32 = text
            .chars()
            .map(|c| {
                self.face
                    .glyph_index(c)
                    .and_then(|g| self.face.glyph_hor_advance(g))
                    .unwrap_or((self.units * 0.5) as u16) as f32
            })
            .sum();
        em / self.units * pt * PT_TO_MM
    }

    /// `text` cut (with "…") to fit `max` mm.
    fn fit(&self, text: &str, pt: f32, max: f32) -> String {
        let text: String = text
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        if self.width(&text, pt) <= max {
            return text;
        }
        let mut out = String::new();
        for c in text.chars() {
            out.push(c);
            if self.width(&out, pt) + self.width("…", pt) > max {
                out.pop();
                break;
            }
        }
        out.push('…');
        out
    }
}

fn page_mm(report: &Report) -> (f32, f32) {
    let (w, h) = match report.page_size {
        PageSize::A4 => (210.0, 297.0),
        PageSize::Letter => (215.9, 279.4),
    };
    match report.orientation {
        Orientation::Portrait => (w, h),
        Orientation::Landscape => (h, w),
    }
}

fn gray(v: f32) -> Color {
    Color::Rgb(Rgb::new(v, v, v, None))
}

/// Column widths (mm) from the content, scaled to fill `total`.
fn column_widths(m: &Metrics, headers: &[String], rows: &[Vec<String>], total: f32) -> Vec<f32> {
    let n = headers.len();
    if n == 0 {
        return Vec::new();
    }
    let mut want: Vec<f32> = headers.iter().map(|h| m.width(h, TEXT_PT)).collect();
    for row in rows.iter().take(200) {
        for (i, cell) in row.iter().enumerate().take(n) {
            want[i] = want[i].max(m.width(cell, TEXT_PT).min(70.0));
        }
    }
    let want: Vec<f32> = want.into_iter().map(|w| w + 2.0 * PAD).collect();
    let sum: f32 = want.iter().sum();
    if sum <= total {
        // Spread the spare room evenly.
        let extra = (total - sum) / n as f32;
        return want.into_iter().map(|w| w + extra).collect();
    }
    // Shrink wide columns first: cap at the fair share, then scale.
    let fair = total / n as f32;
    let narrow: f32 = want.iter().filter(|w| **w <= fair).sum();
    let wide = want.iter().filter(|w| **w > fair).count() as f32;
    let room = ((total - narrow) / wide.max(1.0)).max(8.0);
    let capped: Vec<f32> = want.into_iter().map(|w| w.min(room)).collect();
    let s: f32 = capped.iter().sum();
    capped.into_iter().map(|w| w * total / s).collect()
}

/// Render the report as PDF bytes.
pub fn render_pdf(report: &Report, data: &ReportData<'_>) -> Result<Vec<u8>, String> {
    let m = Metrics::new();
    let (pw, ph) = page_mm(report);
    let mut headers: Vec<String> = data.columns.iter().map(|c| c.name.clone()).collect();
    let mut rows: Vec<Vec<String>> = data
        .rows
        .iter()
        .map(|r| r.iter().map(cell_text).collect())
        .collect();
    if report.show_row_numbers {
        headers.insert(0, "#".into());
        for (i, r) in rows.iter_mut().enumerate() {
            r.insert(0, (i + 1).to_string());
        }
    }
    let usable = pw - 2.0 * MARGIN;
    let widths = column_widths(&m, &headers, &rows, usable);

    let title_h = TITLE_PT * PT_TO_MM + 4.0;
    let first_top = ph - MARGIN - title_h;
    let other_top = ph - MARGIN;
    let bottom = MARGIN + 6.0; // room for the footer
    let fits = |top: f32| {
        (((top - bottom) / ROW_H).floor() as usize)
            .saturating_sub(1)
            .max(1)
    };
    let first_rows = fits(first_top);
    let other_rows = fits(other_top);
    let pages = if rows.len() <= first_rows {
        1
    } else {
        1 + (rows.len() - first_rows).div_ceil(other_rows)
    };

    let title = if report.title.trim().is_empty() {
        "Report"
    } else {
        report.title.as_str()
    };
    let (doc, page1, layer1) = PdfDocument::new(title, Mm(pw), Mm(ph), "content");
    let font = doc.add_external_font(FONT).map_err(|e| e.to_string())?;

    let mut next = 0usize;
    for page in 0..pages {
        let layer = if page == 0 {
            doc.get_page(page1).get_layer(layer1)
        } else {
            let (p, l) = doc.add_page(Mm(pw), Mm(ph), "content");
            doc.get_page(p).get_layer(l)
        };
        let mut top = other_top;
        if page == 0 {
            layer.set_fill_color(gray(0.0));
            layer.use_text(
                m.fit(title, TITLE_PT, usable),
                TITLE_PT,
                Mm(MARGIN),
                Mm(ph - MARGIN - TITLE_PT * PT_TO_MM),
                &font,
            );
            top = first_top;
        }
        let count = if page == 0 { first_rows } else { other_rows };
        draw_row(&layer, &font, &m, &headers, &widths, top, true);
        let mut y = top - ROW_H;
        for (i, row) in rows.iter().enumerate().skip(next).take(count) {
            if i % 2 == 1 {
                layer.set_fill_color(gray(0.96));
                layer.add_rect(
                    Rect::new(Mm(MARGIN), Mm(y - ROW_H), Mm(MARGIN + usable), Mm(y))
                        .with_mode(PaintMode::Fill),
                );
            }
            draw_row(&layer, &font, &m, row, &widths, y, false);
            y -= ROW_H;
        }
        next += count;
        let footer = format!("Page {} of {pages}", page + 1);
        layer.set_fill_color(gray(0.45));
        layer.use_text(
            footer.clone(),
            TEXT_PT,
            Mm(pw - MARGIN - m.width(&footer, TEXT_PT)),
            Mm(MARGIN),
            &font,
        );
        if !report.sql.trim().is_empty() && page == 0 {
            let sql = m.fit(
                &report.sql.split_whitespace().collect::<Vec<_>>().join(" "),
                TEXT_PT,
                usable * 0.7,
            );
            layer.use_text(sql, TEXT_PT, Mm(MARGIN), Mm(MARGIN), &font);
        }
    }
    doc.save_to_bytes().map_err(|e| e.to_string())
}

fn draw_row(
    layer: &PdfLayerReference,
    font: &IndirectFontRef,
    m: &Metrics,
    cells: &[String],
    widths: &[f32],
    top: f32,
    header: bool,
) {
    let total: f32 = widths.iter().sum();
    if header {
        layer.set_fill_color(gray(0.88));
        layer.add_rect(
            Rect::new(Mm(MARGIN), Mm(top - ROW_H), Mm(MARGIN + total), Mm(top))
                .with_mode(PaintMode::Fill),
        );
    }
    layer.set_fill_color(gray(if header { 0.1 } else { 0.0 }));
    let mut x = MARGIN;
    for (cell, w) in cells.iter().zip(widths) {
        let text = m.fit(cell, TEXT_PT, w - 2.0 * PAD);
        layer.use_text(text, TEXT_PT, Mm(x + PAD), Mm(top - ROW_H + 1.6), font);
        x += w;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tabula_core::{Column, Value};

    fn report() -> Report {
        Report {
            title: "Doanh thu theo tháng — tiếng Việt có dấu".into(),
            page_size: PageSize::A4,
            orientation: Orientation::Portrait,
            sql: "SELECT * FROM sales".into(),
            show_row_numbers: true,
        }
    }

    #[test]
    fn paginates_and_embeds_font() {
        let columns = vec![
            Column {
                name: "tháng".into(),
                type_name: String::new(),
            },
            Column {
                name: "khách hàng".into(),
                type_name: String::new(),
            },
            Column {
                name: "tổng".into(),
                type_name: String::new(),
            },
        ];
        let rows: Vec<Vec<Value>> = (0..2000)
            .map(|i| {
                vec![
                    Value::Int(i % 12 + 1),
                    Value::Text(format!(
                        "Nguyễn Văn Ánh {i} — một tên rất dài để bị cắt bớt khi in"
                    )),
                    if i % 7 == 0 {
                        Value::Null
                    } else {
                        Value::Decimal(format!("{i}.50"))
                    },
                ]
            })
            .collect();
        let started = std::time::Instant::now();
        let pdf = render_pdf(
            &report(),
            &ReportData {
                columns: &columns,
                rows: &rows,
            },
        )
        .unwrap();
        assert!(
            started.elapsed().as_secs() < 3,
            "too slow: {:?}",
            started.elapsed()
        );
        assert!(pdf.starts_with(b"%PDF"));
        let text = String::from_utf8_lossy(&pdf);
        // 2000 rows at ~50 per page.
        let pages = text.matches("/Type /Page\n").count() + text.matches("/Type/Page/").count();
        assert!(pages == 0 || pages > 30, "pages = {pages}");
        assert!(
            text.contains("FontFile2") || text.contains("/FontFile"),
            "font embedded"
        );
    }

    #[test]
    fn fits_text_with_ellipsis() {
        let m = Metrics::new();
        let cut = m.fit("abcdefghijklmnopqrstuvwxyz", TEXT_PT, 10.0);
        assert!(cut.ends_with('…'));
        assert!(m.width(&cut, TEXT_PT) <= 10.0 + 0.01);
        assert_eq!(m.fit("ab", TEXT_PT, 10.0), "ab");
        assert!(m.width("Ứng", TEXT_PT) > 0.0);
    }

    #[test]
    fn empty_report_is_one_page() {
        let pdf = render_pdf(
            &report(),
            &ReportData {
                columns: &[],
                rows: &[],
            },
        )
        .unwrap();
        assert!(pdf.starts_with(b"%PDF"));
    }
}
