//! Saved diagram layouts (`.tabula-diagram` files, JSON).
//!
//! A layout stores where each table box is, its colour, which tables the
//! diagram shows and the view settings, not the schema itself: opening a
//! layout re-reads the schema from the database and puts the boxes back.

use serde::{Deserialize, Serialize};

use crate::Diagram;

/// `format` value of every layout file.
pub const FORMAT: &str = "tabula-diagram";
/// Current layout file version.
pub const VERSION: u32 = 1;
/// File extension (without the dot).
pub const EXTENSION: &str = "tabula-diagram";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedNode {
    pub table: String,
    pub x: f32,
    pub y: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_color: Option<String>,
}

/// View settings kept with a layout.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ViewSettings {
    pub zoom: f32,
    pub pan_x: f32,
    pub pan_y: f32,
    pub show_types: bool,
}

impl Default for ViewSettings {
    fn default() -> Self {
        Self {
            zoom: 1.0,
            pan_x: 0.0,
            pan_y: 0.0,
            show_types: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedLayout {
    pub format: String,
    pub version: u32,
    pub schema: String,
    /// The table filter the diagram was built with (empty: every table).
    #[serde(default)]
    pub filter: String,
    #[serde(default)]
    pub view: ViewSettings,
    pub tables: Vec<SavedNode>,
}

impl SavedLayout {
    /// The layout of `diagram` as it is now.
    pub fn capture(diagram: &Diagram, filter: &str, view: ViewSettings) -> Self {
        Self {
            format: FORMAT.into(),
            version: VERSION,
            schema: diagram.schema.clone(),
            filter: filter.into(),
            view,
            tables: diagram
                .nodes
                .iter()
                .map(|n| SavedNode {
                    table: n.table.clone(),
                    x: n.x,
                    y: n.y,
                    group_color: n.group_color.clone(),
                })
                .collect(),
        }
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).expect("layout serializes")
    }

    /// Parse a layout file, rejecting other JSON documents and newer versions.
    pub fn from_json(text: &str) -> Result<Self, String> {
        let layout: SavedLayout =
            serde_json::from_str(text).map_err(|e| format!("not a diagram layout: {e}"))?;
        if layout.format != FORMAT {
            return Err(format!("not a diagram layout (format `{}`)", layout.format));
        }
        if layout.version > VERSION {
            return Err(format!(
                "layout version {} is newer than this Tabula supports ({VERSION})",
                layout.version
            ));
        }
        Ok(layout)
    }

    /// Names of the tables in the layout.
    pub fn table_names(&self) -> Vec<String> {
        self.tables.iter().map(|t| t.table.clone()).collect()
    }

    /// Move the boxes of `diagram` to their saved places. Tables the layout
    /// does not know (new since it was saved) go in a row under the rest.
    pub fn apply(&self, diagram: &mut Diagram) -> ApplyReport {
        let mut report = ApplyReport::default();
        let mut placed = vec![false; diagram.nodes.len()];
        for saved in &self.tables {
            match diagram.nodes.iter().position(|n| n.table == saved.table) {
                Some(i) => {
                    let n = &mut diagram.nodes[i];
                    n.x = saved.x;
                    n.y = saved.y;
                    n.group_color = saved.group_color.clone();
                    placed[i] = true;
                    report.placed += 1;
                }
                None => report.missing.push(saved.table.clone()),
            }
        }
        let bottom = diagram
            .nodes
            .iter()
            .zip(&placed)
            .filter(|(_, p)| **p)
            .map(|(n, _)| n.y + n.height)
            .fold(f32::MIN, f32::max);
        let left = diagram
            .nodes
            .iter()
            .zip(&placed)
            .filter(|(_, p)| **p)
            .map(|(n, _)| n.x)
            .fold(f32::MAX, f32::min);
        let (mut x, y) = if report.placed == 0 {
            (24.0, 24.0)
        } else {
            (left, bottom + 60.0)
        };
        for (n, p) in diagram.nodes.iter_mut().zip(&placed) {
            if !*p {
                n.x = x;
                n.y = y;
                x += n.width + 40.0;
                report.added.push(n.table.clone());
            }
        }
        report
    }
}

/// What [`SavedLayout::apply`] did.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ApplyReport {
    /// Boxes moved to their saved place.
    pub placed: usize,
    /// Tables in the layout that are not in the diagram (dropped since).
    pub missing: Vec<String>,
    /// Tables in the diagram that the layout did not know.
    pub added: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DiagramColumn, DiagramNode};

    fn node(table: &str, x: f32, y: f32) -> DiagramNode {
        DiagramNode {
            table: table.into(),
            x,
            y,
            width: 200.0,
            height: 80.0,
            columns: vec![DiagramColumn {
                name: "id".into(),
                type_name: "int".into(),
                primary_key: true,
                foreign_key: false,
                nullable: false,
            }],
            group_color: None,
        }
    }

    fn diagram() -> Diagram {
        Diagram {
            schema: "public".into(),
            nodes: vec![node("a", 10.0, 20.0), node("b", 300.0, 40.0)],
            edges: vec![],
        }
    }

    #[test]
    fn round_trips_through_json() {
        let mut d = diagram();
        d.nodes[1].group_color = Some("#ff0000".into());
        let view = ViewSettings {
            zoom: 0.5,
            pan_x: 12.0,
            pan_y: -3.0,
            show_types: false,
        };
        let layout = SavedLayout::capture(&d, "s11_*", view);
        let json = layout.to_json();
        assert!(json.contains("\"format\": \"tabula-diagram\""));
        let back = SavedLayout::from_json(&json).unwrap();
        assert_eq!(back, layout);
        assert_eq!(back.table_names(), vec!["a", "b"]);

        let mut fresh = diagram();
        fresh.nodes[0].x = 0.0;
        fresh.nodes[1].y = 999.0;
        let report = back.apply(&mut fresh);
        assert_eq!(report.placed, 2);
        assert_eq!(fresh.nodes[0].x, 10.0);
        assert_eq!(fresh.nodes[1].y, 40.0);
        assert_eq!(fresh.nodes[1].group_color.as_deref(), Some("#ff0000"));
    }

    #[test]
    fn reports_missing_and_places_new_tables_below() {
        let layout = SavedLayout::capture(&diagram(), "", ViewSettings::default());
        let mut d = diagram();
        d.nodes.remove(0);
        d.nodes.push(node("c", 0.0, 0.0));
        let report = layout.apply(&mut d);
        assert_eq!(report.placed, 1);
        assert_eq!(report.missing, vec!["a"]);
        assert_eq!(report.added, vec!["c"]);
        let c = d.nodes.iter().find(|n| n.table == "c").unwrap();
        assert!(c.y >= 40.0 + 80.0);
    }

    #[test]
    fn rejects_foreign_documents() {
        assert!(SavedLayout::from_json("{}").is_err());
        assert!(SavedLayout::from_json("not json").is_err());
        let mut l = SavedLayout::capture(&diagram(), "", ViewSettings::default());
        l.format = "other".into();
        assert!(SavedLayout::from_json(&l.to_json()).is_err());
        l.format = FORMAT.into();
        l.version = VERSION + 1;
        assert!(
            SavedLayout::from_json(&l.to_json())
                .unwrap_err()
                .contains("newer")
        );
        // Older files without optional fields still load.
        let minimal = r#"{"format":"tabula-diagram","version":1,"schema":"s","tables":[{"table":"a","x":1,"y":2}]}"#;
        let l = SavedLayout::from_json(minimal).unwrap();
        assert_eq!(l.view, ViewSettings::default());
        assert_eq!(l.tables[0].x, 1.0);
    }
}
