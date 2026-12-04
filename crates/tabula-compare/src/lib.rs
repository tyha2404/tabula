//! Schema Compare and Data Compare engines.

mod objects;
mod stream;

pub use objects::{Difference, ObjectKind, normalize_definition, object_ddl, requalify};
pub use stream::*;

use std::collections::{BTreeSet, HashMap, HashSet};

use tabula_core::{Row, Value};
use tabula_meta::{
    ConstraintKind, SchemaObjects, Table, diff_table, generate_add_constraint_ddl,
    generate_drop_constraint_ddl, generate_drop_table_ddl, generate_table_ddl,
};
use tabula_sql::Dialect;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SchemaChange {
    AddTable {
        name: String,
        ddl: String,
    },
    DropTable {
        name: String,
        ddl: String,
    },
    AlterTable {
        name: String,
        statements: Vec<String>,
    },
    /// A change to a view, materialized view, sequence, routine or trigger.
    /// A changed object may need two changes (a drop early in the script and
    /// a create late in it); both carry the same `kind`, `name` and
    /// `difference`.
    Object {
        kind: ObjectKind,
        /// The view / sequence name, `name(args)` for a routine,
        /// `table.trigger` for a trigger.
        name: String,
        difference: Difference,
        statements: Vec<String>,
        /// Why an object that does not differ is part of the script.
        note: Option<String>,
    },
}

impl SchemaChange {
    /// Name of the object the change concerns.
    pub fn name(&self) -> &str {
        match self {
            SchemaChange::AddTable { name, .. }
            | SchemaChange::DropTable { name, .. }
            | SchemaChange::AlterTable { name, .. }
            | SchemaChange::Object { name, .. } => name,
        }
    }

    pub fn object_kind(&self) -> ObjectKind {
        match self {
            SchemaChange::Object { kind, .. } => *kind,
            _ => ObjectKind::Table,
        }
    }

    /// The SQL statements of the change.
    pub fn statements(&self) -> Vec<String> {
        match self {
            SchemaChange::AddTable { ddl, .. } | SchemaChange::DropTable { ddl, .. } => {
                vec![ddl.clone()]
            }
            SchemaChange::AlterTable { statements, .. }
            | SchemaChange::Object { statements, .. } => statements.clone(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SchemaDiff {
    pub changes: Vec<SchemaChange>,
}

/// Compare two [`SchemaObjects`] and produce synchronization DDL statements; `target` is
/// transformed to match `source`.
///
/// Changes are ordered so the script can be run top to bottom:
/// 0. Triggers to drop (removed or changed), then views to drop (removed,
///    changed, and — on PostgreSQL / SQLite — views depending on a table or
///    view that is altered or dropped, which are re-created at the end),
///    dependents first; routines to drop; sequences to create / alter.
/// 1. `AddTable` for new tables, parents before children (foreign-key dependency order).
///    Foreign keys that form a cycle between new tables are left out of the `CREATE TABLE`
///    and added afterwards by `AlterTable` changes (`ALTER TABLE ... ADD CONSTRAINT`).
///    SQLite cannot add constraints later but accepts forward references, so there the
///    foreign keys stay inline.
/// 2. `AlterTable` for tables present on both sides.
/// 3. `DropTable` for removed tables, children before parents. Foreign keys forming a cycle
///    between dropped tables are dropped first (`AlterTable`; not possible on SQLite).
/// 4. Sequences to drop, routines to create (PostgreSQL: `CREATE OR REPLACE`
///    when the signature is unchanged), views to create (dependencies first;
///    MySQL replaces a changed view with `CREATE OR REPLACE VIEW`), triggers
///    to create.
///
/// Definitions of the source objects are re-qualified from the source schema
/// to `schema` (see [`requalify`]).
pub fn compare_schemas(
    dialect: Dialect,
    schema: Option<&str>,
    source: &SchemaObjects,
    target: &SchemaObjects,
) -> SchemaDiff {
    let mut changes = Vec::new();
    let mut touched: HashSet<String> = HashSet::new();
    let src_names: HashSet<&str> = source.tables.iter().map(|t| t.name.as_str()).collect();
    let tgt_tables: HashMap<&str, &Table> =
        target.tables.iter().map(|t| (t.name.as_str(), t)).collect();
    let can_alter_constraints = dialect != Dialect::Sqlite;

    // 1. New tables.
    let added: Vec<&Table> = source
        .tables
        .iter()
        .filter(|t| !tgt_tables.contains_key(t.name.as_str()))
        .collect();
    let plan = fk_order(&added, schema.or(Some(source.schema.as_str())));
    let mut deferred_adds = Vec::new();
    for &i in &plan.order {
        let t = added[i];
        let mut create = t.clone();
        if can_alter_constraints {
            let deferred: Vec<usize> = plan.deferred_of(i);
            create.constraints = t
                .constraints
                .iter()
                .enumerate()
                .filter(|(ci, _)| !deferred.contains(ci))
                .map(|(_, c)| c.clone())
                .collect();
            let statements: Vec<String> = deferred
                .iter()
                .map(|&ci| {
                    generate_add_constraint_ddl(dialect, schema, &t.name, &t.constraints[ci])
                })
                .collect();
            if !statements.is_empty() {
                deferred_adds.push(SchemaChange::AlterTable {
                    name: t.name.clone(),
                    statements,
                });
            }
        }
        changes.push(SchemaChange::AddTable {
            name: t.name.clone(),
            ddl: generate_table_ddl(dialect, schema, &create),
        });
    }
    changes.extend(deferred_adds);

    // 2. Tables on both sides.
    for t in &source.tables {
        if let Some(tgt) = tgt_tables.get(t.name.as_str()) {
            let statements = diff_table(dialect, schema, tgt, t);
            if !statements.is_empty() {
                touched.insert(t.name.clone());
                changes.push(SchemaChange::AlterTable {
                    name: t.name.clone(),
                    statements,
                });
            }
        }
    }

    // 3. Removed tables, children first.
    let dropped: Vec<&Table> = target
        .tables
        .iter()
        .filter(|t| !src_names.contains(t.name.as_str()))
        .collect();
    let plan = fk_order(&dropped, schema.or(Some(target.schema.as_str())));
    if can_alter_constraints {
        for &i in &plan.order {
            let t = dropped[i];
            let statements: Vec<String> = plan
                .deferred_of(i)
                .iter()
                .map(|&ci| {
                    generate_drop_constraint_ddl(dialect, schema, &t.name, &t.constraints[ci])
                })
                .collect();
            if !statements.is_empty() {
                changes.push(SchemaChange::AlterTable {
                    name: t.name.clone(),
                    statements,
                });
            }
        }
    }
    for &i in plan.order.iter().rev() {
        let t = dropped[i];
        touched.insert(t.name.clone());
        changes.push(SchemaChange::DropTable {
            name: t.name.clone(),
            ddl: generate_drop_table_ddl(dialect, schema, &t.name),
        });
    }

    let qualifier = schema.or(Some(target.schema.as_str()));
    let objects = objects::plan_objects(dialect, qualifier, source, target, &touched);
    let mut all = Vec::with_capacity(changes.len() + 16);
    all.extend(objects.drop_triggers);
    all.extend(objects.drop_views);
    all.extend(objects.drop_routines);
    all.extend(objects.sequences);
    all.extend(changes);
    all.extend(objects.drop_sequences);
    all.extend(objects.create_routines);
    all.extend(objects.create_views);
    all.extend(objects.create_triggers);
    SchemaDiff { changes: all }
}

/// Creation order for a set of tables plus the foreign keys that must be split off
/// because they form a cycle.
struct FkPlan {
    /// Table indices, parents before children.
    order: Vec<usize>,
    /// `(table index, constraint index)` of cyclic foreign keys.
    deferred: Vec<(usize, usize)>,
}

impl FkPlan {
    fn deferred_of(&self, table: usize) -> Vec<usize> {
        self.deferred
            .iter()
            .filter(|(t, _)| *t == table)
            .map(|(_, c)| *c)
            .collect()
    }
}

/// Topologically sort `tables` by foreign-key dependencies (stable w.r.t. input order).
/// Self references are ignored; foreign keys inside a strongly connected component (a
/// cycle) are reported as deferred and not used for ordering.
fn fk_order(tables: &[&Table], schema: Option<&str>) -> FkPlan {
    let schema = schema.filter(|s| !s.is_empty());
    let index: HashMap<&str, usize> = tables
        .iter()
        .enumerate()
        .map(|(i, t)| (t.name.as_str(), i))
        .collect();

    // (parent, child, constraint index on child)
    let mut edges = Vec::new();
    for (child, t) in tables.iter().enumerate() {
        for (ci, c) in t.constraints.iter().enumerate() {
            if let ConstraintKind::ForeignKey {
                ref_schema,
                ref_table,
                ..
            } = &c.kind
            {
                let other_schema = matches!(
                    (ref_schema.as_deref().filter(|s| !s.is_empty()), schema),
                    (Some(r), Some(s)) if r != s
                );
                if other_schema {
                    continue;
                }
                if let Some(&parent) = index.get(ref_table.as_str())
                    && parent != child
                {
                    edges.push((parent, child, ci));
                }
            }
        }
    }

    let n = tables.len();
    let mut adj = vec![Vec::new(); n];
    for &(p, c, _) in &edges {
        adj[p].push(c);
    }
    let comp = strongly_connected_components(&adj);
    let mut comp_size = HashMap::new();
    for &c in &comp {
        *comp_size.entry(c).or_insert(0usize) += 1;
    }

    let mut deferred = Vec::new();
    let mut in_deg = vec![0usize; n];
    let mut kept = vec![Vec::new(); n];
    for &(p, c, ci) in &edges {
        if comp[p] == comp[c] && comp_size[&comp[p]] > 1 {
            deferred.push((c, ci));
        } else {
            kept[p].push(c);
            in_deg[c] += 1;
        }
    }
    deferred.sort_unstable();

    let mut ready: BTreeSet<usize> = (0..n).filter(|&i| in_deg[i] == 0).collect();
    let mut order = Vec::with_capacity(n);
    while let Some(i) = ready.pop_first() {
        order.push(i);
        for &c in &kept[i] {
            in_deg[c] -= 1;
            if in_deg[c] == 0 {
                ready.insert(c);
            }
        }
    }
    debug_assert_eq!(order.len(), n, "cycles must have been removed");
    FkPlan { order, deferred }
}

/// Tarjan's algorithm; returns the component id of every node.
fn strongly_connected_components(adj: &[Vec<usize>]) -> Vec<usize> {
    struct State<'a> {
        adj: &'a [Vec<usize>],
        index: Vec<Option<usize>>,
        low: Vec<usize>,
        on_stack: Vec<bool>,
        stack: Vec<usize>,
        next: usize,
        comp: Vec<usize>,
        next_comp: usize,
    }
    fn visit(s: &mut State<'_>, v: usize) {
        s.index[v] = Some(s.next);
        s.low[v] = s.next;
        s.next += 1;
        s.stack.push(v);
        s.on_stack[v] = true;
        for &w in &s.adj[v] {
            match s.index[w] {
                None => {
                    visit(s, w);
                    s.low[v] = s.low[v].min(s.low[w]);
                }
                Some(iw) if s.on_stack[w] => s.low[v] = s.low[v].min(iw),
                _ => {}
            }
        }
        if Some(s.low[v]) == s.index[v] {
            while let Some(w) = s.stack.pop() {
                s.on_stack[w] = false;
                s.comp[w] = s.next_comp;
                if w == v {
                    break;
                }
            }
            s.next_comp += 1;
        }
    }
    let n = adj.len();
    let mut s = State {
        adj,
        index: vec![None; n],
        low: vec![0; n],
        on_stack: vec![false; n],
        stack: Vec::new(),
        next: 0,
        comp: vec![0; n],
        next_comp: 0,
    };
    for v in 0..n {
        if s.index[v].is_none() {
            visit(&mut s, v);
        }
    }
    s.comp
}

/// Rows sharing a key that occurs more than once on either side. Such rows are ambiguous
/// and are reported here instead of being matched.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DuplicateKey {
    /// The key values (a key column missing from the row is reported as `Null`).
    pub key: Vec<Value>,
    pub source_rows: Vec<Row>,
    pub target_rows: Vec<Row>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct DataDiff {
    pub only_in_source: Vec<Row>,
    pub only_in_target: Vec<Row>,
    pub different: Vec<(Row, Row)>,
    pub equal_count: usize,
    /// Keys that are not unique in the source and/or target, with all their rows.
    pub duplicates: Vec<DuplicateKey>,
}

/// A hashable, typed view of one key cell. Different variants never compare equal
/// (`Int(1)` ≠ `Text("1")`, `Null` ≠ `Text("NULL")`), byte strings are compared in full,
/// and floats are compared by value with all NaNs equal and `-0.0 == 0.0`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum KeyPart<'a> {
    Missing,
    Null,
    Bool(bool),
    Int(i64),
    Float(u64),
    Decimal(&'a str),
    Text(&'a str),
    Json(&'a str),
    Bytes(&'a [u8]),
    Unsupported(&'a str),
}

impl<'a> KeyPart<'a> {
    fn of(v: Option<&'a Value>) -> Self {
        match v {
            None => KeyPart::Missing,
            Some(Value::Null) => KeyPart::Null,
            Some(Value::Bool(b)) => KeyPart::Bool(*b),
            Some(Value::Int(i)) => KeyPart::Int(*i),
            Some(Value::Float(f)) => KeyPart::Float(float_bits(*f)),
            Some(Value::Decimal(s)) => KeyPart::Decimal(s),
            Some(Value::Text(s)) => KeyPart::Text(s),
            Some(Value::Json(s)) => KeyPart::Json(s),
            Some(Value::Bytes(b)) => KeyPart::Bytes(b),
            Some(Value::Unsupported(s)) => KeyPart::Unsupported(s),
        }
    }
}

fn float_bits(f: f64) -> u64 {
    if f.is_nan() {
        f64::NAN.to_bits()
    } else if f == 0.0 {
        0.0f64.to_bits()
    } else {
        f.to_bits()
    }
}

fn row_key<'a>(row: &'a Row, key_cols: &[usize]) -> Vec<KeyPart<'a>> {
    if key_cols.is_empty() {
        row.iter().map(|v| KeyPart::of(Some(v))).collect()
    } else {
        key_cols.iter().map(|&i| KeyPart::of(row.get(i))).collect()
    }
}

fn key_values(row: &Row, key_cols: &[usize]) -> Vec<Value> {
    if key_cols.is_empty() {
        row.clone()
    } else {
        key_cols
            .iter()
            .map(|&i| row.get(i).cloned().unwrap_or(Value::Null))
            .collect()
    }
}

/// Compare two sets of rows by the key column indices `key_cols` (all columns when empty).
///
/// Keys are compared by typed value (see [`KeyPart`]), never by display text. Keys that
/// occur more than once on either side are reported in [`DataDiff::duplicates`] and their
/// rows are excluded from the other buckets. Output rows keep their input order.
pub fn compare_rows(source: &[Row], target: &[Row], key_cols: &[usize]) -> DataDiff {
    let mut diff = DataDiff::default();
    let src_keys: Vec<Vec<KeyPart<'_>>> = source.iter().map(|r| row_key(r, key_cols)).collect();
    let tgt_keys: Vec<Vec<KeyPart<'_>>> = target.iter().map(|r| row_key(r, key_cols)).collect();

    let mut src_count: HashMap<&[KeyPart<'_>], usize> = HashMap::new();
    for k in &src_keys {
        *src_count.entry(k.as_slice()).or_default() += 1;
    }
    let mut tgt_index: HashMap<&[KeyPart<'_>], Vec<usize>> = HashMap::new();
    for (j, k) in tgt_keys.iter().enumerate() {
        tgt_index.entry(k.as_slice()).or_default().push(j);
    }
    let is_dup = |k: &[KeyPart<'_>]| {
        src_count.get(k).copied().unwrap_or(0) > 1 || tgt_index.get(k).is_some_and(|v| v.len() > 1)
    };

    let mut dup_pos: HashMap<&[KeyPart<'_>], usize> = HashMap::new();
    let mut matched = vec![false; target.len()];
    for (i, s) in source.iter().enumerate() {
        let k = src_keys[i].as_slice();
        if is_dup(k) {
            let pos = *dup_pos.entry(k).or_insert_with(|| {
                diff.duplicates.push(DuplicateKey {
                    key: key_values(s, key_cols),
                    ..Default::default()
                });
                diff.duplicates.len() - 1
            });
            diff.duplicates[pos].source_rows.push(s.clone());
            continue;
        }
        match tgt_index.get(k).and_then(|v| v.first()) {
            None => diff.only_in_source.push(s.clone()),
            Some(&j) => {
                matched[j] = true;
                let t = &target[j];
                if rows_equal(s, t) {
                    diff.equal_count += 1;
                } else {
                    diff.different.push((s.clone(), t.clone()));
                }
            }
        }
    }

    for (j, t) in target.iter().enumerate() {
        let k = tgt_keys[j].as_slice();
        if is_dup(k) {
            let pos = *dup_pos.entry(k).or_insert_with(|| {
                diff.duplicates.push(DuplicateKey {
                    key: key_values(t, key_cols),
                    ..Default::default()
                });
                diff.duplicates.len() - 1
            });
            diff.duplicates[pos].target_rows.push(t.clone());
        } else if !matched[j] {
            diff.only_in_target.push(t.clone());
        }
    }

    diff
}

fn values_equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Float(x), Value::Float(y)) => x == y || (x.is_nan() && y.is_nan()),
        _ => a == b,
    }
}

fn rows_equal(a: &[Value], b: &[Value]) -> bool {
    a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| values_equal(x, y))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tabula_meta::Column;

    #[test]
    fn compares_schemas_and_rows() {
        let col_id = Column {
            name: "id".into(),
            type_name: "integer".into(),
            nullable: false,
            default: None,
            primary_key: true,
            auto_increment: false,
            comment: None,
        };
        let src = SchemaObjects {
            schema: "public".into(),
            tables: vec![Table {
                name: "users".into(),
                columns: vec![
                    col_id.clone(),
                    Column {
                        name: "name".into(),
                        type_name: "text".into(),
                        nullable: false,
                        default: None,
                        primary_key: false,
                        auto_increment: false,
                        comment: None,
                    },
                ],
                indexes: vec![],
                constraints: vec![],
                comment: None,
            }],
            ..Default::default()
        };
        let tgt = SchemaObjects {
            schema: "public".into(),
            tables: vec![Table {
                name: "users".into(),
                columns: vec![col_id],
                indexes: vec![],
                constraints: vec![],
                comment: None,
            }],
            ..Default::default()
        };

        let sdiff = compare_schemas(Dialect::Postgres, Some("public"), &src, &tgt);
        assert_eq!(sdiff.changes.len(), 1);
        assert!(matches!(sdiff.changes[0], SchemaChange::AlterTable { .. }));

        let r1 = vec![Value::Int(1), Value::Text("ann".into())];
        let r2_src = vec![Value::Int(2), Value::Text("bob".into())];
        let r2_tgt = vec![Value::Int(2), Value::Text("bob2".into())];
        let r3 = vec![Value::Int(3), Value::Text("cat".into())];

        let ddiff = compare_rows(&[r1.clone(), r2_src], &[r1, r2_tgt, r3], &[0]);
        assert_eq!(ddiff.equal_count, 1);
        assert_eq!(ddiff.different.len(), 1);
        assert_eq!(ddiff.only_in_target.len(), 1);
        assert!(ddiff.only_in_source.is_empty());
    }
}
