//! Report designer model and HTML / Markdown renderer.

use serde::{Deserialize, Serialize};
use tabula_core::{Column, Row, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PageSize {
    A4,
    Letter,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Orientation {
    Portrait,
    Landscape,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    pub title: String,
    pub page_size: PageSize,
    pub orientation: Orientation,
    pub sql: String,
    pub show_row_numbers: bool,
}

#[derive(Debug, Clone)]
pub struct ReportData<'a> {
    pub columns: &'a [Column],
    pub rows: &'a [Row],
}

fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Render a [`Report`] with [`ReportData`] into a self-contained printable HTML document.
pub fn render_html(report: &Report, data: &ReportData<'_>) -> String {
    let mut out = String::new();
    let page_css = match (report.page_size, report.orientation) {
        (PageSize::A4, Orientation::Portrait) => "A4 portrait",
        (PageSize::A4, Orientation::Landscape) => "A4 landscape",
        (PageSize::Letter, Orientation::Portrait) => "letter portrait",
        (PageSize::Letter, Orientation::Landscape) => "letter landscape",
    };
    out.push_str(&format!(
        "<!DOCTYPE html>\n<html>\n<head>\n<meta charset=\"utf-8\">\n<title>{}</title>\n<style>@page {{ size: {page_css}; margin: 16mm; }} body {{ font-family: sans-serif; }} table {{ border-collapse: collapse; width: 100%; }} th, td {{ border: 1px solid #ccc; padding: 4px 8px; text-align: left; }} th {{ background: #f4f4f4; }}</style>\n</head>\n<body>\n<h1>{}</h1>\n<table>\n<thead><tr>",
        escape_html(&report.title),
        escape_html(&report.title)
    ));
    if report.show_row_numbers {
        out.push_str("<th>#</th>");
    }
    for col in data.columns {
        out.push_str(&format!("<th>{}</th>", escape_html(&col.name)));
    }
    out.push_str("</tr></thead>\n<tbody>\n");
    for (idx, row) in data.rows.iter().enumerate() {
        out.push_str("<tr>");
        if report.show_row_numbers {
            out.push_str(&format!("<td>{}</td>", idx + 1));
        }
        for val in row {
            let cell = match val {
                Value::Null => "<em>NULL</em>".to_string(),
                v => escape_html(&v.to_string()),
            };
            out.push_str(&format!("<td>{cell}</td>"));
        }
        out.push_str("</tr>\n");
    }
    out.push_str(&format!(
        "</tbody>\n</table>\n<p>Total rows: {}</p>\n</body>\n</html>\n",
        data.rows.len()
    ));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_html_report() {
        let report = Report {
            title: "Sales <2026>".into(),
            page_size: PageSize::A4,
            orientation: Orientation::Portrait,
            sql: "SELECT id, total FROM sales".into(),
            show_row_numbers: true,
        };
        let cols = vec![
            Column {
                name: "id".into(),
                type_name: "int".into(),
            },
            Column {
                name: "total".into(),
                type_name: "numeric".into(),
            },
        ];
        let rows = vec![vec![Value::Int(1), Value::Text("100.00".into())]];
        let html = render_html(
            &report,
            &ReportData {
                columns: &cols,
                rows: &rows,
            },
        );
        assert!(html.contains("Sales &lt;2026&gt;"));
        assert!(html.contains("<th>#</th><th>id</th><th>total</th>"));
        assert!(html.contains("<td>1</td><td>1</td><td>100.00</td>"));
        assert!(html.contains("Total rows: 1"));
    }
}
