//! Geometry shared by every renderer of a [`Diagram`] (the interactive canvas
//! and the SVG export): box metrics, relationship routing, cardinality
//! markers, and the SVG writer itself.
//!
//! All coordinates are diagram units (1 unit = 1 px at 100% zoom).

use std::collections::HashMap;
use std::fmt::Write as _;

use crate::{Cardinality, Diagram, DiagramEdge, DiagramNode};

/// Height of a table box's title bar.
pub const HEADER_HEIGHT: f32 = 30.0;
/// Height of one column row.
pub const ROW_HEIGHT: f32 = 22.0;
/// Empty space under the last column row.
pub const FOOTER_PAD: f32 = 6.0;
/// Horizontal text padding inside a box.
pub const PAD_X: f32 = 8.0;
/// Width reserved for the PK/FK marker column.
pub const MARKER_WIDTH: f32 = 24.0;
/// Font size of column rows (the title is one point larger).
pub const FONT_SIZE: f32 = 12.0;

const MIN_WIDTH: f32 = 150.0;
const MAX_WIDTH: f32 = 440.0;
/// Approximate advance of one character at [`FONT_SIZE`] (proportional UI font).
const CHAR_WIDTH: f32 = 7.0;
/// Length of the straight part of a relationship line next to a box.
const STUB: f32 = 22.0;

/// Height of a box with `columns` rows.
pub fn node_height(columns: usize) -> f32 {
    HEADER_HEIGHT + columns as f32 * ROW_HEIGHT + FOOTER_PAD
}

/// Estimated width needed to show `node` without truncation.
pub fn fit_width(node: &DiagramNode, show_types: bool) -> f32 {
    let chars = |s: &str| s.chars().count() as f32;
    let title = chars(&node.table) * (CHAR_WIDTH + 0.5) + 2.0 * PAD_X;
    let name = node
        .columns
        .iter()
        .map(|c| chars(&c.name))
        .fold(0.0, f32::max);
    let ty = if show_types {
        node.columns
            .iter()
            .map(|c| chars(&c.type_name))
            .fold(0.0, f32::max)
    } else {
        0.0
    };
    let row = MARKER_WIDTH
        + PAD_X * 2.0
        + name * CHAR_WIDTH
        + if ty > 0.0 {
            16.0 + ty * (CHAR_WIDTH - 0.5)
        } else {
            0.0
        };
    title.max(row).clamp(MIN_WIDTH, MAX_WIDTH).ceil()
}

/// Resize every box to fit its content (see [`fit_width`]).
pub fn fit_node_widths(diagram: &mut Diagram, show_types: bool) {
    for n in &mut diagram.nodes {
        n.width = fit_width(n, show_types);
        n.height = node_height(n.columns.len());
    }
}

/// A point in diagram units.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pt {
    pub x: f32,
    pub y: f32,
}

impl Pt {
    pub fn new(x: f32, y: f32) -> Self {
        Self { x, y }
    }
}

/// A primitive of a cardinality marker.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Mark {
    Line(Pt, Pt),
    /// Centre and radius; drawn hollow (background fill, line colour stroke).
    Circle(Pt, f32),
}

/// A routed relationship: `start` → `a` (straight), cubic `a` → `b` with
/// controls `c1`/`c2`, then `b` → `end` (straight). `start` touches the
/// child (referencing) box, `end` the parent (referenced) box.
#[derive(Debug, Clone, PartialEq)]
pub struct EdgeGeometry {
    pub start: Pt,
    pub a: Pt,
    pub c1: Pt,
    pub c2: Pt,
    pub b: Pt,
    pub end: Pt,
    pub marks: Vec<Mark>,
}

/// Map from table name to node index.
pub fn node_index(diagram: &Diagram) -> HashMap<&str, usize> {
    diagram
        .nodes
        .iter()
        .enumerate()
        .map(|(i, n)| (n.table.as_str(), i))
        .collect()
}

/// Vertical centre of the row showing `column` (the title bar when it is not shown).
fn row_center(node: &DiagramNode, column: Option<&str>) -> f32 {
    match column.and_then(|c| node.columns.iter().position(|col| col.name == c)) {
        Some(i) => node.y + HEADER_HEIGHT + (i as f32 + 0.5) * ROW_HEIGHT,
        None => node.y + HEADER_HEIGHT / 2.0,
    }
}

/// Route `edge` between its boxes, or `None` when a box is missing.
pub fn edge_geometry(diagram: &Diagram, edge: &DiagramEdge) -> Option<EdgeGeometry> {
    let index = node_index(diagram);
    let from = &diagram.nodes[*index.get(edge.from_table.as_str())?];
    let to = &diagram.nodes[*index.get(edge.to_table.as_str())?];
    Some(route(from, to, edge))
}

/// Route `edge` from box `from` (child) to box `to` (parent).
pub fn route(from: &DiagramNode, to: &DiagramNode, edge: &DiagramEdge) -> EdgeGeometry {
    let fy = row_center(from, edge.from_columns.first().map(String::as_str));
    let ty = row_center(to, edge.to_columns.first().map(String::as_str));
    // Which side of each box the line leaves from: +1 right, -1 left.
    let self_ref = from.table == to.table;
    let (fd, td): (f32, f32) = if self_ref {
        (1.0, 1.0)
    } else if from.x + from.width + 2.0 * STUB <= to.x {
        (1.0, -1.0)
    } else if to.x + to.width + 2.0 * STUB <= from.x {
        (-1.0, 1.0)
    } else if from.x + from.width / 2.0 <= to.x + to.width / 2.0 {
        // Overlapping columns: go around on the same side.
        (-1.0, -1.0)
    } else {
        (1.0, 1.0)
    };
    let side_x = |n: &DiagramNode, d: f32| if d > 0.0 { n.x + n.width } else { n.x };
    let start = Pt::new(side_x(from, fd), fy);
    let end = Pt::new(side_x(to, td), ty);
    let a = Pt::new(start.x + fd * STUB, fy);
    let b = Pt::new(end.x + td * STUB, ty);
    let pull = if fd == td {
        // Same side: bulge outwards beyond both boxes.
        let outer = if fd > 0.0 {
            a.x.max(b.x) + 40.0
        } else {
            a.x.min(b.x) - 40.0
        };
        ((outer - a.x).abs(), (outer - b.x).abs())
    } else {
        let d = ((b.x - a.x).abs() / 2.0).max(30.0);
        (d, d)
    };
    let c1 = Pt::new(a.x + fd * pull.0, a.y);
    let c2 = Pt::new(b.x + td * pull.1, b.y);

    let mut marks = Vec::new();
    // Child end ("many" side, or "one" for one-to-one).
    match edge.cardinality {
        Cardinality::OneToOne => {
            bar(&mut marks, start, fd, 8.0);
            bar(&mut marks, start, fd, 13.0);
        }
        Cardinality::OneToMany | Cardinality::ZeroOrOneToMany => {
            crow_foot(&mut marks, start, fd);
            marks.push(Mark::Circle(Pt::new(start.x + fd * 18.0, start.y), 3.5));
        }
    }
    // Parent end: exactly one, or zero-or-one when the key is nullable.
    match edge.cardinality {
        Cardinality::ZeroOrOneToMany => {
            bar(&mut marks, end, td, 8.0);
            marks.push(Mark::Circle(Pt::new(end.x + td * 16.5, end.y), 3.5));
        }
        _ => {
            bar(&mut marks, end, td, 8.0);
            bar(&mut marks, end, td, 13.0);
        }
    }
    EdgeGeometry {
        start,
        a,
        c1,
        c2,
        b,
        end,
        marks,
    }
}

/// A perpendicular bar `dist` away from the box edge at `at`, on side `dir`.
fn bar(marks: &mut Vec<Mark>, at: Pt, dir: f32, dist: f32) {
    let x = at.x + dir * dist;
    marks.push(Mark::Line(Pt::new(x, at.y - 6.0), Pt::new(x, at.y + 6.0)));
}

/// Crow's foot: three prongs meeting 12 units out from the box edge.
fn crow_foot(marks: &mut Vec<Mark>, at: Pt, dir: f32) {
    let tip = Pt::new(at.x + dir * 12.0, at.y);
    for dy in [-6.5, 0.0, 6.5] {
        marks.push(Mark::Line(tip, Pt::new(at.x, at.y + dy)));
    }
}

/// `(min_x, min_y, max_x, max_y)` of all boxes, or `None` for an empty diagram.
pub fn bounds(diagram: &Diagram) -> Option<(f32, f32, f32, f32)> {
    let mut it = diagram.nodes.iter();
    let first = it.next()?;
    let init = (
        first.x,
        first.y,
        first.x + first.width,
        first.y + first.height,
    );
    Some(it.fold(init, |(x0, y0, x1, y1), n| {
        (
            x0.min(n.x),
            y0.min(n.y),
            x1.max(n.x + n.width),
            y1.max(n.y + n.height),
        )
    }))
}

/// Index of the topmost box containing `p` (boxes later in the list are on top).
pub fn hit_test(diagram: &Diagram, p: Pt) -> Option<usize> {
    diagram
        .nodes
        .iter()
        .rposition(|n| p.x >= n.x && p.x <= n.x + n.width && p.y >= n.y && p.y <= n.y + n.height)
}

/// Marker shown before a column name.
pub fn column_marker(c: &crate::DiagramColumn) -> &'static str {
    match (c.primary_key, c.foreign_key) {
        (true, true) => "PF",
        (true, false) => "PK",
        (false, true) => "FK",
        (false, false) => "",
    }
}

/// Type label of a column (`?` marks a nullable column).
pub fn type_label(c: &crate::DiagramColumn) -> String {
    if c.nullable && !c.primary_key {
        format!("{}?", c.type_name)
    } else {
        c.type_name.clone()
    }
}

fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}

/// A standalone SVG document of the whole diagram (boxes, columns with PK/FK
/// markers, optionally types, relationship lines with crow's-foot markers).
pub fn to_svg(diagram: &Diagram, show_types: bool) -> String {
    const MARGIN: f32 = 30.0;
    let (x0, y0, x1, y1) = bounds(diagram).unwrap_or((0.0, 0.0, 200.0, 100.0));
    let (ox, oy) = (x0 - MARGIN, y0 - MARGIN);
    let (w, h) = (x1 - x0 + 2.0 * MARGIN, y1 - y0 + 2.0 * MARGIN);
    let mut s = String::new();
    let _ = writeln!(
        s,
        r##"<?xml version="1.0" encoding="UTF-8"?>
<svg xmlns="http://www.w3.org/2000/svg" width="{w:.0}" height="{h:.0}" viewBox="{ox:.1} {oy:.1} {w:.1} {h:.1}" font-family="Segoe UI, Helvetica, Arial, sans-serif" font-size="{FONT_SIZE}">
<title>{}</title>
<rect x="{ox:.1}" y="{oy:.1}" width="{w:.1}" height="{h:.1}" fill="#ffffff"/>
<g class="edges" fill="none" stroke="#6b7280" stroke-width="1.2">"##,
        esc(&diagram.schema)
    );
    let index = node_index(diagram);
    for e in &diagram.edges {
        let (Some(&f), Some(&t)) = (
            index.get(e.from_table.as_str()),
            index.get(e.to_table.as_str()),
        ) else {
            continue;
        };
        let g = route(&diagram.nodes[f], &diagram.nodes[t], e);
        let _ = writeln!(
            s,
            r#"<g class="edge"><title>{}</title><path d="M{:.1},{:.1} L{:.1},{:.1} C{:.1},{:.1} {:.1},{:.1} {:.1},{:.1} L{:.1},{:.1}"/>"#,
            esc(&format!(
                "{}({}) → {}({})",
                e.from_table,
                e.from_columns.join(", "),
                e.to_table,
                e.to_columns.join(", ")
            )),
            g.start.x,
            g.start.y,
            g.a.x,
            g.a.y,
            g.c1.x,
            g.c1.y,
            g.c2.x,
            g.c2.y,
            g.b.x,
            g.b.y,
            g.end.x,
            g.end.y
        );
        for m in &g.marks {
            match m {
                Mark::Line(p, q) => {
                    let _ = writeln!(
                        s,
                        r#"<line x1="{:.1}" y1="{:.1}" x2="{:.1}" y2="{:.1}"/>"#,
                        p.x, p.y, q.x, q.y
                    );
                }
                Mark::Circle(c, r) => {
                    let _ = writeln!(
                        s,
                        r##"<circle cx="{:.1}" cy="{:.1}" r="{r:.1}" fill="#ffffff"/>"##,
                        c.x, c.y
                    );
                }
            }
        }
        s.push_str("</g>\n");
    }
    s.push_str("</g>\n<g class=\"tables\">\n");
    for n in &diagram.nodes {
        let _ = writeln!(
            s,
            r##"<g class="table" id="table-{id}">
<rect x="{x:.1}" y="{y:.1}" width="{w:.1}" height="{h:.1}" rx="4" fill="#ffffff" stroke="#9ca3af"/>
<path d="M{x:.1},{hy:.1} h{w:.1}" stroke="#9ca3af"/>
<rect x="{x:.1}" y="{y:.1}" width="{w:.1}" height="{HEADER_HEIGHT}" rx="4" fill="{fill}" fill-opacity="0.18"/>
<text x="{tx:.1}" y="{ty:.1}" font-weight="600" font-size="{tfs}">{name}</text>"##,
            id = esc(&n.table),
            x = n.x,
            y = n.y,
            w = n.width,
            h = n.height,
            hy = n.y + HEADER_HEIGHT,
            fill = n
                .group_color
                .as_deref()
                .map(esc)
                .unwrap_or_else(|| "#3b82f6".into()),
            tx = n.x + PAD_X,
            ty = n.y + HEADER_HEIGHT / 2.0 + 4.5,
            tfs = FONT_SIZE + 1.0,
            name = esc(&n.table),
        );
        for (i, c) in n.columns.iter().enumerate() {
            let base = n.y + HEADER_HEIGHT + i as f32 * ROW_HEIGHT + ROW_HEIGHT / 2.0 + 4.0;
            let marker = column_marker(c);
            if !marker.is_empty() {
                let color = if c.primary_key { "#b45309" } else { "#2563eb" };
                let _ = writeln!(
                    s,
                    r#"<text x="{:.1}" y="{base:.1}" font-size="9" font-weight="700" fill="{color}">{marker}</text>"#,
                    n.x + PAD_X
                );
            }
            let weight = if c.primary_key {
                r#" font-weight="600""#
            } else {
                ""
            };
            let _ = writeln!(
                s,
                r##"<text x="{:.1}" y="{base:.1}" fill="#111827"{weight}>{}</text>"##,
                n.x + PAD_X + MARKER_WIDTH,
                esc(&c.name)
            );
            if show_types {
                let _ = writeln!(
                    s,
                    r##"<text x="{:.1}" y="{base:.1}" text-anchor="end" fill="#6b7280">{}</text>"##,
                    n.x + n.width - PAD_X,
                    esc(&type_label(c))
                );
            }
        }
        s.push_str("</g>\n");
    }
    s.push_str("</g>\n</svg>\n");
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DiagramColumn, DiagramEdge, DiagramNode};

    fn col(name: &str, pk: bool, fk: bool, nullable: bool) -> DiagramColumn {
        DiagramColumn {
            name: name.into(),
            type_name: "integer".into(),
            primary_key: pk,
            foreign_key: fk,
            nullable,
        }
    }

    fn node(table: &str, x: f32, cols: Vec<DiagramColumn>) -> DiagramNode {
        DiagramNode {
            table: table.into(),
            x,
            y: 10.0,
            width: 200.0,
            height: node_height(cols.len()),
            columns: cols,
            group_color: None,
        }
    }

    fn sample(card: Cardinality) -> Diagram {
        Diagram {
            schema: "shop & co".into(),
            nodes: vec![
                node("customers", 0.0, vec![col("id", true, false, false)]),
                node(
                    "orders",
                    400.0,
                    vec![
                        col("id", true, false, false),
                        col("customer_id", false, true, true),
                    ],
                ),
            ],
            edges: vec![DiagramEdge {
                name: "fk".into(),
                from_table: "orders".into(),
                from_columns: vec!["customer_id".into()],
                to_table: "customers".into(),
                to_columns: vec!["id".into()],
                cardinality: card,
            }],
        }
    }

    #[test]
    fn routes_between_facing_sides_at_column_rows() {
        let d = sample(Cardinality::OneToMany);
        let g = edge_geometry(&d, &d.edges[0]).unwrap();
        // orders is right of customers: leave orders' left side, enter customers' right side.
        assert_eq!(g.start.x, 400.0);
        assert_eq!(g.end.x, 200.0);
        // At the customer_id row (index 1) and the id row (index 0).
        assert_eq!(g.start.y, 10.0 + HEADER_HEIGHT + 1.5 * ROW_HEIGHT);
        assert_eq!(g.end.y, 10.0 + HEADER_HEIGHT + 0.5 * ROW_HEIGHT);
        assert!(g.a.x < g.start.x && g.b.x > g.end.x);
        // Crow's foot (3 prongs) + circle on the child; two bars on the parent.
        let lines = g
            .marks
            .iter()
            .filter(|m| matches!(m, Mark::Line(..)))
            .count();
        let circles = g
            .marks
            .iter()
            .filter(|m| matches!(m, Mark::Circle(..)))
            .count();
        assert_eq!((lines, circles), (5, 1));
    }

    #[test]
    fn nullable_key_marks_parent_as_optional() {
        let d = sample(Cardinality::ZeroOrOneToMany);
        let g = edge_geometry(&d, &d.edges[0]).unwrap();
        let circles: Vec<_> = g
            .marks
            .iter()
            .filter_map(|m| match m {
                Mark::Circle(c, _) => Some(*c),
                _ => None,
            })
            .collect();
        assert_eq!(circles.len(), 2);
        assert!(circles.iter().any(|c| c.x > 200.0 && c.x < 230.0));
    }

    #[test]
    fn self_reference_loops_on_the_right() {
        let mut d = sample(Cardinality::OneToMany);
        d.edges[0].to_table = "orders".into();
        d.edges[0].to_columns = vec!["id".into()];
        let g = edge_geometry(&d, &d.edges[0]).unwrap();
        assert_eq!(g.start.x, 600.0);
        assert_eq!(g.end.x, 600.0);
        assert!(g.c1.x > 600.0 && g.c2.x > 600.0);
    }

    #[test]
    fn svg_contains_tables_columns_and_edges() {
        let d = sample(Cardinality::OneToMany);
        let svg = to_svg(&d, true);
        assert!(svg.starts_with("<?xml"));
        assert!(svg.trim_end().ends_with("</svg>"));
        assert!(svg.contains("<title>shop &amp; co</title>"));
        assert!(svg.contains(">customers</text>"));
        assert!(svg.contains(">customer_id</text>"));
        assert!(svg.contains(">PK</text>"));
        assert!(svg.contains(">FK</text>"));
        assert!(svg.contains(">integer?</text>"));
        assert_eq!(svg.matches("<g class=\"edge\">").count(), 1);
        assert_eq!(svg.matches("<g class=\"table\"").count(), 2);
        assert!(svg.contains("<circle"));
        // Balanced groups.
        assert_eq!(svg.matches("<g").count(), svg.matches("</g>").count());
        // Types hidden.
        assert!(!to_svg(&d, false).contains("integer"));
    }

    #[test]
    fn svg_escapes_names() {
        let mut d = sample(Cardinality::OneToOne);
        d.nodes[0].table = "a<b>\"c\"".into();
        d.edges[0].to_table = d.nodes[0].table.clone();
        let svg = to_svg(&d, false);
        assert!(svg.contains("a&lt;b&gt;&quot;c&quot;"));
        assert!(!svg.contains("a<b>"));
    }

    #[test]
    fn fits_width_to_content_and_hits_topmost() {
        let mut d = sample(Cardinality::OneToMany);
        d.nodes[1].columns[1].name = "a_really_long_column_name_for_testing".into();
        fit_node_widths(&mut d, true);
        assert!(d.nodes[1].width > d.nodes[0].width);
        assert!(
            d.nodes
                .iter()
                .all(|n| n.width >= MIN_WIDTH && n.width <= MAX_WIDTH)
        );
        assert_eq!(hit_test(&d, Pt::new(10.0, 20.0)), Some(0));
        assert_eq!(hit_test(&d, Pt::new(-5.0, 20.0)), None);
        let (x0, _, x1, _) = bounds(&d).unwrap();
        assert_eq!(x0, 0.0);
        assert_eq!(x1, 400.0 + d.nodes[1].width);
    }
}
