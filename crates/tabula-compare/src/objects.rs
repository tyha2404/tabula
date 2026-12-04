//! Schema compare for the objects other than tables: views (regular and
//! materialized), sequences, functions / procedures and triggers.
//!
//! Definitions are compared after normalization ([`normalize_definition`]):
//! qualifiers naming the object's own schema are removed, whitespace and
//! comments outside string literals are ignored, keywords / bare identifiers
//! are compared case-insensitively, and whitespace runs inside
//! PostgreSQL dollar-quoted bodies are collapsed.
//!
//! The synchronization statements use the stored `CREATE` text of the source
//! object, with qualifiers naming the source schema rewritten to the target
//! schema ([`requalify`]).

use std::collections::{BTreeSet, HashMap, HashSet};

use tabula_meta::{
    Routine, RoutineKind, SchemaObjects, Sequence, Trigger, View, generate_table_ddl,
    generate_view_ddl, qual_name, quote_ident,
};
use tabula_sql::{Dialect, Lexer, Token, TokenKind};

use crate::SchemaChange;

/// Kind of a schema object, in the order the diff tree lists them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ObjectKind {
    Table,
    View,
    MaterializedView,
    Sequence,
    Function,
    Procedure,
    Trigger,
}

impl ObjectKind {
    pub const ALL: [ObjectKind; 7] = [
        ObjectKind::Table,
        ObjectKind::View,
        ObjectKind::MaterializedView,
        ObjectKind::Sequence,
        ObjectKind::Function,
        ObjectKind::Procedure,
        ObjectKind::Trigger,
    ];

    pub fn label(self) -> &'static str {
        match self {
            ObjectKind::Table => "table",
            ObjectKind::View => "view",
            ObjectKind::MaterializedView => "materialized view",
            ObjectKind::Sequence => "sequence",
            ObjectKind::Function => "function",
            ObjectKind::Procedure => "procedure",
            ObjectKind::Trigger => "trigger",
        }
    }

    pub fn plural(self) -> &'static str {
        match self {
            ObjectKind::Table => "Tables",
            ObjectKind::View => "Views",
            ObjectKind::MaterializedView => "Materialized views",
            ObjectKind::Sequence => "Sequences",
            ObjectKind::Function => "Functions",
            ObjectKind::Procedure => "Procedures",
            ObjectKind::Trigger => "Triggers",
        }
    }

    fn of_view(v: &View) -> Self {
        if v.materialized {
            ObjectKind::MaterializedView
        } else {
            ObjectKind::View
        }
    }

    fn of_routine(r: &Routine) -> Self {
        match r.kind {
            RoutineKind::Function => ObjectKind::Function,
            RoutineKind::Procedure => ObjectKind::Procedure,
        }
    }
}

/// How an object differs between source and target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Difference {
    /// Only in the source: created in the target.
    Added,
    /// Only in the target: dropped.
    Removed,
    /// In both, with different definitions (or re-created because an object
    /// it depends on changes).
    Changed,
}

// ----- definition text --------------------------------------------------------

fn is_schema_token(t: &Token, sql: &str, schema: &str, dialect: Dialect) -> bool {
    match t.kind {
        TokenKind::QuotedIdent => unquote(t.text(sql)) == schema,
        TokenKind::Word => {
            let w = t.text(sql);
            w == schema || (dialect == Dialect::Postgres && w.to_lowercase() == schema)
        }
        _ => false,
    }
}

fn unquote(raw: &str) -> String {
    if raw.len() < 2 {
        return raw.to_owned();
    }
    let open = &raw[..1];
    let close = match open {
        "[" => "]",
        q => q,
    };
    raw[1..raw.len() - 1].replace(&format!("{close}{close}"), close)
}

fn is_dot(t: Option<&Token>, sql: &str) -> bool {
    t.is_some_and(|t| t.kind == TokenKind::Punct && t.text(sql) == ".")
}

fn is_name(t: Option<&Token>) -> bool {
    t.is_some_and(|t| matches!(t.kind, TokenKind::QuotedIdent | TokenKind::Word))
}

/// Rewrite the `schema.` qualifiers in front of another name: removed when
/// `replacement` is `None`, otherwise replaced by `replacement` (already
/// quoted). Qualifiers inside string literals (function bodies) are kept.
pub fn requalify(sql: &str, schema: &str, replacement: Option<&str>, dialect: Dialect) -> String {
    if schema.is_empty() {
        return sql.to_owned();
    }
    let tokens: Vec<Token> = Lexer::new(sql, dialect).collect();
    let mut out = String::with_capacity(sql.len());
    let mut i = 0;
    while i < tokens.len() {
        let t = &tokens[i];
        let after_dot = i > 0 && is_dot(tokens.get(i - 1), sql);
        if !after_dot
            && is_schema_token(t, sql, schema, dialect)
            && is_dot(tokens.get(i + 1), sql)
            && is_name(tokens.get(i + 2))
        {
            if let Some(r) = replacement {
                out.push_str(r);
                out.push('.');
            }
            i += 2;
            continue;
        }
        out.push_str(t.text(sql));
        i += 1;
    }
    out
}

/// Comparable form of a definition living in `schema` (see the module docs).
pub fn normalize_definition(sql: &str, schema: &str, dialect: Dialect) -> String {
    let stripped = requalify(sql, schema, None, dialect);
    let mut parts: Vec<String> = Lexer::new(&stripped, dialect)
        .filter(|t| !t.is_trivia())
        .map(|t| {
            let text = t.text(&stripped);
            match t.kind {
                TokenKind::Word => text.to_lowercase(),
                TokenKind::String if text.starts_with('$') => {
                    text.split_whitespace().collect::<Vec<_>>().join(" ")
                }
                _ => text.to_owned(),
            }
        })
        .collect();
    while parts.last().is_some_and(|p| p == ";") {
        parts.pop();
    }
    parts.join(" ")
}

/// Lower-cased names (bare or quoted, qualifiers ignored) a definition mentions.
fn referenced_names(sql: &str, dialect: Dialect) -> HashSet<String> {
    Lexer::new(sql, dialect)
        .filter_map(|t| match t.kind {
            TokenKind::Word => Some(t.text(sql).to_lowercase()),
            TokenKind::QuotedIdent => Some(unquote(t.text(sql)).to_lowercase()),
            _ => None,
        })
        .collect()
}

/// `name(args)` of a routine signature (the part before ` RETURNS `).
fn identity(r: &Routine) -> &str {
    r.signature
        .split_once(" RETURNS ")
        .map_or(r.signature.as_str(), |(head, _)| head)
}

/// Qualify the table after `ON` and the function after `EXECUTE FUNCTION |
/// PROCEDURE` of a PostgreSQL `CREATE TRIGGER` when they are bare, so the
/// trigger lands in `schema` whatever the `search_path` is.
fn pg_qualify_trigger(sql: &str, schema: &str) -> String {
    let tokens: Vec<Token> = Lexer::new(sql, Dialect::Postgres).collect();
    let solid: Vec<usize> = (0..tokens.len())
        .filter(|&i| !tokens[i].is_trivia())
        .collect();
    let mut insert_at = Vec::new();
    let mut seen_on = false;
    for (k, &i) in solid.iter().enumerate() {
        let t = &tokens[i];
        let target = if !seen_on && t.is_word(sql, "ON") {
            seen_on = true;
            Some(k + 1)
        } else if t.is_word(sql, "EXECUTE")
            && solid.get(k + 1).is_some_and(|&j| {
                tokens[j].is_word(sql, "FUNCTION") || tokens[j].is_word(sql, "PROCEDURE")
            })
        {
            Some(k + 2)
        } else {
            None
        };
        if let Some(&j) = target.and_then(|p| solid.get(p)) {
            let qualified = target
                .and_then(|p| solid.get(p + 1))
                .is_some_and(|&n| is_dot(tokens.get(n), sql));
            if is_name(tokens.get(j)) && !qualified {
                insert_at.push(tokens[j].range.start);
            }
        }
    }
    let prefix = format!("{}.", quote_ident(Dialect::Postgres, schema));
    let mut out = sql.to_owned();
    for pos in insert_at.into_iter().rev() {
        out.insert_str(pos, &prefix);
    }
    out
}

// ----- statements -------------------------------------------------------------

struct Ctx<'a> {
    dialect: Dialect,
    /// Qualifier for generated statements (the target schema).
    schema: Option<&'a str>,
    source_schema: &'a str,
}

impl Ctx<'_> {
    /// Source definition text rewritten for the target schema.
    fn requal(&self, sql: &str) -> String {
        match self.schema.filter(|s| !s.is_empty()) {
            Some(t) if t != self.source_schema => requalify(
                sql,
                self.source_schema,
                Some(&quote_ident(self.dialect, t)),
                self.dialect,
            ),
            _ => sql.to_owned(),
        }
    }

    fn qual(&self, name: &str) -> String {
        qual_name(self.dialect, self.schema, name)
    }

    fn create_view(&self, v: &View, replace: bool) -> String {
        let view = View {
            definition: self.requal(&v.definition),
            ..v.clone()
        };
        let ddl = generate_view_ddl(self.dialect, self.schema, &view);
        if replace {
            ddl.replacen("CREATE VIEW", "CREATE OR REPLACE VIEW", 1)
        } else {
            ddl
        }
    }

    fn drop_view(&self, v: &View) -> String {
        if v.materialized && self.dialect == Dialect::Postgres {
            format!("DROP MATERIALIZED VIEW {};", self.qual(&v.name))
        } else {
            format!("DROP VIEW {};", self.qual(&v.name))
        }
    }

    fn create_sequence(&self, s: &Sequence) -> String {
        match (&s.data_type, self.dialect) {
            (Some(ty), Dialect::Postgres) => {
                format!("CREATE SEQUENCE {} AS {ty};", self.qual(&s.name))
            }
            _ => format!("CREATE SEQUENCE {};", self.qual(&s.name)),
        }
    }

    fn create_routine(&self, r: &Routine) -> String {
        if r.body.trim().is_empty() {
            return format!(
                "-- The definition of {} {} is not readable: create it manually.",
                ObjectKind::of_routine(r).label(),
                r.signature
            );
        }
        self.requal(r.body.trim_end())
    }

    fn drop_routine(&self, r: &Routine) -> String {
        let what = match r.kind {
            RoutineKind::Function => "FUNCTION",
            RoutineKind::Procedure => "PROCEDURE",
        };
        let name = self.qual(&r.name);
        if self.dialect == Dialect::Postgres {
            let id = identity(r);
            let args = id
                .strip_prefix(r.name.as_str())
                .and_then(|a| a.strip_prefix('('))
                .and_then(|a| a.strip_suffix(')'))
                .unwrap_or("");
            format!("DROP {what} {name}({args});")
        } else {
            format!("DROP {what} {name};")
        }
    }

    fn create_trigger(&self, t: &Trigger) -> String {
        let sql = self.requal(t.definition.trim_end());
        match (self.dialect, self.schema.filter(|s| !s.is_empty())) {
            (Dialect::Postgres, Some(schema)) => pg_qualify_trigger(&sql, schema),
            _ => sql,
        }
    }

    fn drop_trigger(&self, t: &Trigger) -> String {
        match self.dialect {
            Dialect::Postgres => format!(
                "DROP TRIGGER {} ON {};",
                quote_ident(self.dialect, &t.name),
                self.qual(&t.table)
            ),
            _ => format!("DROP TRIGGER {};", self.qual(&t.name)),
        }
    }
}

/// Key of a trigger in the diff (`table.trigger`).
pub(crate) fn trigger_key(t: &Trigger) -> String {
    format!("{}.{}", t.table, t.name)
}

fn change(
    kind: ObjectKind,
    name: &str,
    difference: Difference,
    statement: String,
    note: Option<&str>,
) -> SchemaChange {
    SchemaChange::Object {
        kind,
        name: name.to_owned(),
        difference,
        statements: vec![statement],
        note: note.map(str::to_owned),
    }
}

/// The object changes, by script phase.
#[derive(Default)]
pub(crate) struct ObjectPlan {
    pub drop_triggers: Vec<SchemaChange>,
    pub drop_views: Vec<SchemaChange>,
    pub drop_routines: Vec<SchemaChange>,
    /// `CREATE` / `ALTER SEQUENCE`, before the tables (defaults may use them).
    pub sequences: Vec<SchemaChange>,
    /// `DROP SEQUENCE`, after the tables.
    pub drop_sequences: Vec<SchemaChange>,
    pub create_routines: Vec<SchemaChange>,
    pub create_views: Vec<SchemaChange>,
    pub create_triggers: Vec<SchemaChange>,
}

const RECREATED: &str = "re-created: it depends on an object that is dropped or altered";

/// Plan the non-table changes. `touched_tables` are the target tables that
/// are altered or dropped: on PostgreSQL and SQLite their dependent views
/// are dropped first and re-created afterwards.
pub(crate) fn plan_objects(
    dialect: Dialect,
    schema: Option<&str>,
    source: &SchemaObjects,
    target: &SchemaObjects,
    touched_tables: &HashSet<String>,
) -> ObjectPlan {
    let ctx = Ctx {
        dialect,
        schema,
        source_schema: &source.schema,
    };
    let mut plan = ObjectPlan::default();
    let norm_src = |sql: &str| normalize_definition(sql, &source.schema, dialect);
    let norm_tgt = |sql: &str| normalize_definition(sql, &target.schema, dialect);

    // Sequences.
    let tgt_seqs: HashMap<&str, &Sequence> = target
        .sequences
        .iter()
        .map(|s| (s.name.as_str(), s))
        .collect();
    let src_seqs: HashSet<&str> = source.sequences.iter().map(|s| s.name.as_str()).collect();
    for s in &source.sequences {
        match tgt_seqs.get(s.name.as_str()) {
            None => plan.sequences.push(change(
                ObjectKind::Sequence,
                &s.name,
                Difference::Added,
                ctx.create_sequence(s),
                None,
            )),
            Some(t) => {
                if let (Some(a), Some(b)) = (&s.data_type, &t.data_type)
                    && a != b
                    && dialect == Dialect::Postgres
                {
                    plan.sequences.push(change(
                        ObjectKind::Sequence,
                        &s.name,
                        Difference::Changed,
                        format!("ALTER SEQUENCE {} AS {a};", ctx.qual(&s.name)),
                        None,
                    ));
                }
            }
        }
    }
    for t in &target.sequences {
        if !src_seqs.contains(t.name.as_str()) {
            plan.drop_sequences.push(change(
                ObjectKind::Sequence,
                &t.name,
                Difference::Removed,
                format!("DROP SEQUENCE {};", ctx.qual(&t.name)),
                None,
            ));
        }
    }

    // Routines, keyed by kind + `name(args)`.
    let rkey = |r: &Routine| (ObjectKind::of_routine(r), identity(r).to_owned());
    let tgt_routines: HashMap<(ObjectKind, String), &Routine> =
        target.routines.iter().map(|r| (rkey(r), r)).collect();
    let src_routines: HashSet<(ObjectKind, String)> = source.routines.iter().map(rkey).collect();
    for r in &source.routines {
        let (kind, id) = rkey(r);
        match tgt_routines.get(&(kind, id.clone())) {
            None => plan.create_routines.push(change(
                kind,
                &id,
                Difference::Added,
                ctx.create_routine(r),
                None,
            )),
            Some(t) => {
                let same_body = r.body.trim().is_empty()
                    || t.body.trim().is_empty()
                    || norm_src(&r.body) == norm_tgt(&t.body);
                let same_signature = norm_src(&r.signature) == norm_tgt(&t.signature);
                if same_body && same_signature {
                    continue;
                }
                if !(dialect == Dialect::Postgres && same_signature) {
                    plan.drop_routines.push(change(
                        kind,
                        &id,
                        Difference::Changed,
                        ctx.drop_routine(t),
                        None,
                    ));
                }
                plan.create_routines.push(change(
                    kind,
                    &id,
                    Difference::Changed,
                    ctx.create_routine(r),
                    None,
                ));
            }
        }
    }
    for t in &target.routines {
        let (kind, id) = rkey(t);
        if !src_routines.contains(&(kind, id.clone())) {
            plan.drop_routines.push(change(
                kind,
                &id,
                Difference::Removed,
                ctx.drop_routine(t),
                None,
            ));
        }
    }

    // Views.
    let src_views: HashMap<&str, &View> =
        source.views.iter().map(|v| (v.name.as_str(), v)).collect();
    let tgt_views: HashMap<&str, &View> =
        target.views.iter().map(|v| (v.name.as_str(), v)).collect();
    let src_deps: HashMap<&str, HashSet<String>> = source
        .views
        .iter()
        .map(|v| (v.name.as_str(), referenced_names(&v.definition, dialect)))
        .collect();
    let tgt_deps: HashMap<&str, HashSet<String>> = target
        .views
        .iter()
        .map(|v| (v.name.as_str(), referenced_names(&v.definition, dialect)))
        .collect();
    let changed: BTreeSet<&str> = source
        .views
        .iter()
        .filter(|v| {
            tgt_views.get(v.name.as_str()).is_some_and(|t| {
                t.materialized != v.materialized
                    || norm_src(&v.definition) != norm_tgt(&t.definition)
            })
        })
        .map(|v| v.name.as_str())
        .collect();
    let removed: Vec<&View> = target
        .views
        .iter()
        .filter(|v| !src_views.contains_key(v.name.as_str()))
        .collect();
    // Views PostgreSQL / SQLite will not let us keep while their tables or
    // views are dropped / altered: drop and re-create them.
    let strict = matches!(dialect, Dialect::Postgres | Dialect::Sqlite);
    let mut recreated: BTreeSet<&str> = BTreeSet::new();
    if strict {
        let mut gone: HashSet<String> = touched_tables.iter().map(|t| t.to_lowercase()).collect();
        gone.extend(changed.iter().map(|v| v.to_lowercase()));
        gone.extend(removed.iter().map(|v| v.name.to_lowercase()));
        loop {
            let mut grew = false;
            for v in &target.views {
                let name = v.name.as_str();
                if changed.contains(name) || recreated.contains(name) {
                    continue;
                }
                if !src_views.contains_key(name) {
                    continue;
                }
                if tgt_deps[name].iter().any(|d| gone.contains(d)) {
                    recreated.insert(name);
                    gone.insert(name.to_lowercase());
                    grew = true;
                }
            }
            if !grew {
                break;
            }
        }
    }
    // Drops, dependents first.
    let mut to_drop: Vec<(&View, Difference, Option<&str>)> = removed
        .iter()
        .map(|v| (*v, Difference::Removed, None))
        .collect();
    for v in &target.views {
        let name = v.name.as_str();
        let must_drop = (changed.contains(name)
            && (strict || src_views[name].materialized != v.materialized))
            || recreated.contains(name);
        if must_drop {
            let note = recreated.contains(name).then_some(RECREATED);
            to_drop.push((v, Difference::Changed, note));
        }
    }
    let names: Vec<&str> = to_drop.iter().map(|(v, _, _)| v.name.as_str()).collect();
    for i in dependency_order(&names, &tgt_deps).into_iter().rev() {
        let (v, diff, note) = to_drop[i];
        plan.drop_views.push(change(
            ObjectKind::of_view(src_views.get(v.name.as_str()).copied().unwrap_or(v)),
            &v.name,
            diff,
            ctx.drop_view(v),
            note,
        ));
    }
    // Creates, dependencies first.
    let mut to_create: Vec<(&View, Difference, Option<&str>, bool)> = Vec::new();
    for v in &source.views {
        let name = v.name.as_str();
        if !tgt_views.contains_key(name) {
            to_create.push((v, Difference::Added, None, false));
        } else if changed.contains(name) {
            let dropped = strict || tgt_views[name].materialized != v.materialized;
            to_create.push((v, Difference::Changed, None, !dropped));
        } else if recreated.contains(name) {
            to_create.push((v, Difference::Changed, Some(RECREATED), false));
        }
    }
    let names: Vec<&str> = to_create.iter().map(|(v, ..)| v.name.as_str()).collect();
    for i in dependency_order(&names, &src_deps) {
        let (v, diff, note, replace) = to_create[i];
        plan.create_views.push(change(
            ObjectKind::of_view(v),
            &v.name,
            diff,
            ctx.create_view(v, replace),
            note,
        ));
    }

    // Triggers, keyed by table + name.
    let tgt_triggers: HashMap<String, &Trigger> = target
        .triggers
        .iter()
        .map(|t| (trigger_key(t), t))
        .collect();
    let src_triggers: HashSet<String> = source.triggers.iter().map(trigger_key).collect();
    for t in &source.triggers {
        let key = trigger_key(t);
        match tgt_triggers.get(&key) {
            None => plan.create_triggers.push(change(
                ObjectKind::Trigger,
                &key,
                Difference::Added,
                ctx.create_trigger(t),
                None,
            )),
            Some(old) => {
                if norm_src(&t.definition) == norm_tgt(&old.definition) {
                    continue;
                }
                plan.drop_triggers.push(change(
                    ObjectKind::Trigger,
                    &key,
                    Difference::Changed,
                    ctx.drop_trigger(old),
                    None,
                ));
                plan.create_triggers.push(change(
                    ObjectKind::Trigger,
                    &key,
                    Difference::Changed,
                    ctx.create_trigger(t),
                    None,
                ));
            }
        }
    }
    for t in &target.triggers {
        let key = trigger_key(t);
        if !src_triggers.contains(&key) {
            plan.drop_triggers.push(change(
                ObjectKind::Trigger,
                &key,
                Difference::Removed,
                ctx.drop_trigger(t),
                None,
            ));
        }
    }

    plan
}

/// Indices of `names`, each after the views (among `names`) it references.
/// Stable w.r.t. input order; reference cycles fall back to input order.
fn dependency_order(names: &[&str], deps: &HashMap<&str, HashSet<String>>) -> Vec<usize> {
    let lower: Vec<String> = names.iter().map(|n| n.to_lowercase()).collect();
    let n = names.len();
    let mut placed = vec![false; n];
    let mut order = Vec::with_capacity(n);
    while order.len() < n {
        let before = order.len();
        for i in 0..n {
            if placed[i] {
                continue;
            }
            let ready = (0..n).all(|j| {
                j == i || placed[j] || !deps.get(names[i]).is_some_and(|d| d.contains(&lower[j]))
            });
            if ready {
                placed[i] = true;
                order.push(i);
            }
        }
        if order.len() == before {
            // A cycle: keep the remaining ones in input order.
            for (i, p) in placed.iter_mut().enumerate() {
                if !*p {
                    *p = true;
                    order.push(i);
                }
            }
        }
    }
    order
}

/// The definition of one object of `objects`, as a statement for display
/// (`name` as used in [`SchemaChange::Object`]; tables by name).
pub fn object_ddl(
    dialect: Dialect,
    schema: Option<&str>,
    objects: &SchemaObjects,
    kind: ObjectKind,
    name: &str,
) -> Option<String> {
    match kind {
        ObjectKind::Table => objects
            .tables
            .iter()
            .find(|t| t.name == name)
            .map(|t| generate_table_ddl(dialect, schema, t)),
        ObjectKind::View | ObjectKind::MaterializedView => objects
            .views
            .iter()
            .find(|v| v.name == name)
            .map(|v| generate_view_ddl(dialect, schema, v)),
        ObjectKind::Sequence => objects
            .sequences
            .iter()
            .find(|s| s.name == name)
            .map(|s| match &s.data_type {
                Some(ty) => format!(
                    "CREATE SEQUENCE {} AS {ty};",
                    qual_name(dialect, schema, name)
                ),
                None => format!("CREATE SEQUENCE {};", qual_name(dialect, schema, name)),
            }),
        ObjectKind::Function | ObjectKind::Procedure => objects
            .routines
            .iter()
            .find(|r| ObjectKind::of_routine(r) == kind && identity(r) == name)
            .map(|r| r.body.clone()),
        ObjectKind::Trigger => objects
            .triggers
            .iter()
            .find(|t| trigger_key(t) == name)
            .map(|t| t.definition.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requalifies_and_normalizes() {
        let sql = "SELECT a.x FROM s1.t a JOIN \"s1\".u ON 's1.t' = u.y";
        assert_eq!(
            requalify(sql, "s1", Some("\"s2\""), Dialect::Postgres),
            "SELECT a.x FROM \"s2\".t a JOIN \"s2\".u ON 's1.t' = u.y"
        );
        assert_eq!(
            normalize_definition(sql, "s1", Dialect::Postgres),
            normalize_definition(
                "select a.x\n  from t a join u on 's1.t' = u.y;",
                "s9",
                Dialect::Postgres
            )
        );
        assert_ne!(
            normalize_definition("SELECT 'a  b'", "s", Dialect::Postgres),
            normalize_definition("SELECT 'a b'", "s", Dialect::Postgres)
        );
        assert_eq!(
            normalize_definition("AS $$ begin\n  return 1;\nend $$", "s", Dialect::Postgres),
            normalize_definition("AS $$ begin return 1; end $$", "s", Dialect::Postgres)
        );
    }

    #[test]
    fn qualifies_pg_trigger_targets() {
        let sql = "CREATE TRIGGER trg BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION f()";
        assert_eq!(
            pg_qualify_trigger(sql, "tgt"),
            "CREATE TRIGGER trg BEFORE INSERT ON \"tgt\".t FOR EACH ROW EXECUTE FUNCTION \"tgt\".f()"
        );
        let q = "CREATE TRIGGER trg AFTER UPDATE ON \"tgt\".t FOR EACH ROW EXECUTE PROCEDURE \"tgt\".f()";
        assert_eq!(pg_qualify_trigger(q, "tgt"), q);
    }

    #[test]
    fn orders_views_by_dependency() {
        let deps: HashMap<&str, HashSet<String>> = [
            ("a", HashSet::from(["b".to_string()])),
            ("b", HashSet::from(["c".to_string(), "t".to_string()])),
            ("c", HashSet::new()),
        ]
        .into_iter()
        .collect();
        assert_eq!(dependency_order(&["a", "b", "c"], &deps), vec![2, 1, 0]);
    }

    fn objects(schema: &str, view_def: &str, fn_body: &str, extra: bool) -> SchemaObjects {
        use tabula_meta::{Column, Table};
        let table = Table {
            name: "t".into(),
            columns: vec![Column {
                name: if extra { "a" } else { "b" }.into(),
                type_name: "integer".into(),
                nullable: true,
                default: None,
                primary_key: false,
                auto_increment: false,
                comment: None,
            }],
            indexes: vec![],
            constraints: vec![],
            comment: None,
        };
        let mut o = SchemaObjects {
            schema: schema.into(),
            tables: vec![table],
            views: vec![
                View {
                    name: "v1".into(),
                    materialized: false,
                    definition: format!("SELECT * FROM {schema}.t"),
                },
                View {
                    name: "v2".into(),
                    materialized: false,
                    definition: view_def.into(),
                },
            ],
            sequences: vec![Sequence {
                name: format!("seq_{schema}"),
                data_type: Some("bigint".into()),
            }],
            routines: vec![Routine {
                name: "f".into(),
                kind: RoutineKind::Function,
                signature: "f() RETURNS trigger".into(),
                body: format!(
                    "CREATE OR REPLACE FUNCTION {schema}.f()\n RETURNS trigger\n LANGUAGE plpgsql\nAS $function$ {fn_body} $function$"
                ),
            }],
            triggers: vec![Trigger {
                name: "trg".into(),
                table: "t".into(),
                definition: format!(
                    "CREATE TRIGGER trg BEFORE INSERT ON {schema}.t FOR EACH ROW EXECUTE FUNCTION {schema}.f()"
                ),
            }],
        };
        if extra {
            o.views.push(View {
                name: "mv".into(),
                materialized: true,
                definition: "SELECT 1 AS one".into(),
            });
        }
        o
    }

    #[test]
    fn plans_object_changes_in_dependency_order() {
        use crate::{SchemaChange, compare_schemas};
        let src = objects("src", "SELECT a FROM src.v1", "begin return new; end", true);
        let tgt = objects(
            "tgt",
            "SELECT b FROM tgt.v1",
            "begin return null; end",
            false,
        );
        let diff = compare_schemas(Dialect::Postgres, Some("tgt"), &src, &tgt);
        let summary: Vec<String> = diff
            .changes
            .iter()
            .map(|c| match c {
                SchemaChange::Object {
                    kind,
                    name,
                    difference,
                    ..
                } => format!("{} {name} {difference:?}", kind.label()),
                other => format!("table {}", other.name()),
            })
            .collect();
        assert_eq!(
            summary,
            [
                "view v2 Changed", // drop: depends on v1
                "view v1 Changed", // drop: depends on the altered table
                "sequence seq_src Added",
                "table t",
                "sequence seq_tgt Removed",
                "function f() Changed",
                "view v1 Changed",
                "view v2 Changed",
                "materialized view mv Added",
            ],
            "{diff:#?}"
        );
        let sql: Vec<String> = diff.changes.iter().flat_map(|c| c.statements()).collect();
        assert_eq!(sql[0], "DROP VIEW \"tgt\".\"v2\";");
        assert!(
            sql.iter()
                .any(|s| s.starts_with("CREATE OR REPLACE FUNCTION \"tgt\".f()"))
        );
        assert!(
            sql.contains(&"CREATE VIEW \"tgt\".\"v2\" AS\nSELECT a FROM \"tgt\".v1;".to_string())
        );
        // The unchanged trigger is not touched.
        assert!(!sql.iter().any(|s| s.contains("TRIGGER")));

        // Trigger changes: drop first, create last.
        let mut src2 = src.clone();
        src2.triggers[0].definition = src2.triggers[0].definition.replace("INSERT", "UPDATE");
        let diff = compare_schemas(Dialect::Postgres, Some("tgt"), &src2, &src);
        let sql: Vec<String> = diff.changes.iter().flat_map(|c| c.statements()).collect();
        assert_eq!(
            sql.first().unwrap(),
            "DROP TRIGGER \"trg\" ON \"tgt\".\"t\";"
        );
        assert!(
            sql.last()
                .unwrap()
                .starts_with("CREATE TRIGGER trg BEFORE UPDATE ON \"tgt\".t")
        );

        // Identical schemas (other names) give nothing.
        let mut same = objects(
            "other",
            "SELECT a FROM other.v1",
            "begin return new; end",
            true,
        );
        same.sequences = src.sequences.clone();
        assert!(
            compare_schemas(Dialect::Postgres, Some("other"), &src, &same)
                .changes
                .is_empty()
        );
    }
}
