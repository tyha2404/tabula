//! Visual Query Builder canvas state: table node positions and FK auto-join.

use tabula_core::ForeignKeyInfo;
use tabula_sql::{JoinKind, QbJoin, QbTable, QueryModel};

#[derive(Debug, Clone, PartialEq)]
pub struct CanvasTableNode {
    pub table: QbTable,
    pub x: f32,
    pub y: f32,
}

#[derive(Debug, Clone, Default)]
pub struct QueryCanvas {
    pub nodes: Vec<CanvasTableNode>,
    pub model: QueryModel,
}

/// One foreign-key constraint with its column pairs in key order.
struct FkGroup<'a> {
    source_table: &'a str,
    target_table: &'a str,
    /// `(source_column, target_column)`, paired by position.
    pairs: Vec<(&'a str, &'a str)>,
}

/// Group per-column [`ForeignKeyInfo`] rows by constraint, keeping first-seen order of
/// constraints and the row order (= key position) of their columns.
fn group_fks(fks: &[ForeignKeyInfo]) -> Vec<FkGroup<'_>> {
    let mut groups: Vec<(&str, FkGroup<'_>)> = Vec::new();
    for fk in fks {
        let pair = (fk.source_column.as_str(), fk.target_column.as_str());
        match groups.iter_mut().find(|(name, g)| {
            *name == fk.constraint_name
                && g.source_table == fk.source_table
                && g.target_table == fk.target_table
        }) {
            Some((_, g)) => g.pairs.push(pair),
            None => groups.push((
                fk.constraint_name.as_str(),
                FkGroup {
                    source_table: &fk.source_table,
                    target_table: &fk.target_table,
                    pairs: vec![pair],
                },
            )),
        }
    }
    groups.into_iter().map(|(_, g)| g).collect()
}

impl QueryCanvas {
    /// Add `table` to the canvas and auto-join it with every table already on the canvas
    /// that a foreign key links it to (in either direction). For each existing table the
    /// first matching constraint is used; a composite key yields one [`QbJoin`] per column
    /// pair (paired by key position), all between the same two tables.
    pub fn add_table(&mut self, table: QbTable, x: f32, y: f32, fks: &[ForeignKeyInfo]) {
        let new_q = table.qualifier().to_string();
        let new_name = table.name.clone();
        let groups = group_fks(fks);

        for existing in &self.model.tables {
            let ex_q = existing.qualifier().to_string();
            for g in &groups {
                let new_is_child = g.source_table.eq_ignore_ascii_case(&new_name)
                    && g.target_table.eq_ignore_ascii_case(&existing.name);
                let new_is_parent = g.source_table.eq_ignore_ascii_case(&existing.name)
                    && g.target_table.eq_ignore_ascii_case(&new_name);
                if !new_is_child && !new_is_parent {
                    continue;
                }
                for &(src, tgt) in &g.pairs {
                    let (left_column, right_column) =
                        if new_is_child { (tgt, src) } else { (src, tgt) };
                    self.model.joins.push(QbJoin {
                        kind: JoinKind::Inner,
                        left_table: ex_q.clone(),
                        left_column: left_column.to_string(),
                        right_table: new_q.clone(),
                        right_column: right_column.to_string(),
                    });
                }
                break;
            }
        }

        self.model.tables.push(table.clone());
        self.nodes.push(CanvasTableNode { table, x, y });
    }

    pub fn set_join_kind(&mut self, idx: usize, kind: JoinKind) {
        if let Some(j) = self.model.joins.get_mut(idx) {
            j.kind = kind;
        }
    }
}
