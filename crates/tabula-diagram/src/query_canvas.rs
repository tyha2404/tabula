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

impl QueryCanvas {
    pub fn add_table(&mut self, table: QbTable, x: f32, y: f32, fks: &[ForeignKeyInfo]) {
        let new_q = table.qualifier().to_string();
        let new_name = table.name.clone();

        // Auto-join with existing tables if a matching FK exists.
        for existing in &self.model.tables {
            let ex_q = existing.qualifier().to_string();
            for fk in fks {
                if fk.source_table.eq_ignore_ascii_case(&new_name)
                    && fk.target_table.eq_ignore_ascii_case(&existing.name)
                {
                    self.model.joins.push(QbJoin {
                        kind: JoinKind::Inner,
                        left_table: ex_q.clone(),
                        left_column: fk.target_column.clone(),
                        right_table: new_q.clone(),
                        right_column: fk.source_column.clone(),
                    });
                    break;
                } else if fk.source_table.eq_ignore_ascii_case(&existing.name)
                    && fk.target_table.eq_ignore_ascii_case(&new_name)
                {
                    self.model.joins.push(QbJoin {
                        kind: JoinKind::Inner,
                        left_table: ex_q.clone(),
                        left_column: fk.source_column.clone(),
                        right_table: new_q.clone(),
                        right_column: fk.target_column.clone(),
                    });
                    break;
                }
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
