//! Column provenance: which output columns of a query can show a masked
//! value, worked out on the parsed SQL before the query runs.
//!
//! Every output column gets a [`Taint`]: whether it can depend on a masked
//! column, whether we could not tell ("unknown", treated as masked), and
//! whether it is a plain copy of exactly one masked column (only then do the
//! `hash` and `partial` modes apply; anything computed is redacted).
//!
//! The rule everywhere: when in doubt, redact. Unresolvable names, relations
//! outside the loaded catalog, views, functions that are not known to be pure,
//! and anything the analyser does not model make the column unknown. Any
//! failure while analysing (parse error, too deep, too big, panic) masks the
//! whole result. `Select` and `Query` are destructured with every field named,
//! so a sqlparser upgrade that adds a field stops the build instead of
//! leaving a new place for a value to hide.

use super::functions::is_pure;
use super::rules::{MaskConfig, MaskFilters, MaskMode};
use crate::db::{SchemaInfo, TableKind};
use crate::policy::DbKind;
use sqlparser::ast::{
    Distinct, Expr, FunctionArg, FunctionArgExpr, FunctionArguments, GroupByExpr, Join,
    JoinConstraint, JoinOperator, LimitClause, ObjectName, ObjectNamePart, OrderByKind, Query,
    Select, SelectItem, SelectItemQualifiedWildcardKind, SetExpr, SetOperator, Statement,
    TableAlias, TableFactor, TableWithJoins, Value, Visit, Visitor, WildcardAdditionalOptions,
};
use sqlparser::dialect::{MySqlDialect, PostgreSqlDialect, SQLiteDialect};
use sqlparser::parser::Parser;
use std::ops::ControlFlow;

/// Longest statement we analyse. Longer ones are masked whole: nesting depth
/// is bounded by length, and nobody reads the result of a 64 KiB statement
/// without wanting to know where it came from.
pub const MAX_SQL_BYTES: usize = 64 * 1024;
/// Most levels of nested queries we follow.
const MAX_QUERY_DEPTH: usize = 48;
/// Stack for the analysis thread. Expression trees are as deep as the
/// statement is long, and the visitor recurses; this leaves a wide margin
/// under `MAX_SQL_BYTES`.
const STACK_BYTES: usize = 256 * 1024 * 1024;
/// Rounds of re-analysis a recursive CTE gets before it is given up on.
const MAX_CTE_ROUNDS: usize = 8;

/// Columns of unknown number and position (a `*` over something whose
/// columns we cannot list). A result column in that stretch is masked when
/// `unknown`, when its name is in `names`, or when a rule names it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Opq {
    pub unknown: bool,
    /// Lower-case names of masked columns that can appear.
    pub names: Vec<String>,
}

impl Opq {
    fn merge(&mut self, o: &Opq) {
        self.unknown |= o.unknown;
        for n in &o.names {
            if !self.names.contains(n) {
                self.names.push(n.clone());
            }
        }
    }
}

/// One slot of the output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Seg {
    /// One column. `plain` is the header name the database must report for a
    /// plain column; a different header means the plan is stale.
    Col {
        action: Option<MaskMode>,
        plain: Option<String>,
    },
    Opq(Opq),
}

#[derive(Debug, Clone)]
pub enum PlanMode {
    /// No rules: masking is off.
    Off,
    /// A statement whose output holds no row data (EXPLAIN, SHOW).
    Clear,
    /// Could not analyse: mask every column.
    All,
    Segs(Vec<Seg>),
}

/// What to do with a query's result.
#[derive(Debug, Clone)]
pub struct Plan {
    pub(crate) mode: PlanMode,
    /// Why the query is refused under `mask_filters = "refuse"`.
    pub(crate) filter: Option<String>,
    /// The query reads a masked or unknown column anywhere, so a database
    /// error about it could echo a value.
    pub(crate) touched: bool,
}

impl Plan {
    fn off() -> Self {
        Plan {
            mode: PlanMode::Off,
            filter: None,
            touched: false,
        }
    }
    fn all() -> Self {
        Plan {
            mode: PlanMode::All,
            filter: None,
            touched: true,
        }
    }
    /// True when every column will be masked because analysis gave up.
    pub fn masks_everything(&self) -> bool {
        matches!(self.mode, PlanMode::All)
    }
    /// Why the query must not run (it uses a masked column to filter or sort
    /// and `mask_filters` is `refuse`), if so.
    pub fn refusal(&self) -> Option<&str> {
        self.filter.as_deref()
    }
    /// Whether the query reads a masked or unknown column anywhere.
    pub fn touched(&self) -> bool {
        self.touched
    }
}

/// Builds the plan for `sql`. Never panics and never overflows the stack:
/// anything that goes wrong gives a plan that masks everything.
pub fn plan(sql: &str, kind: DbKind, catalog: Option<&SchemaInfo>, cfg: &MaskConfig) -> Plan {
    if !cfg.is_active() {
        return Plan::off();
    }
    if sql.len() > MAX_SQL_BYTES {
        return Plan::all();
    }
    // MySQL runs the inside of `/*! ... */` as SQL, but the parser drops
    // comments: judge it on the raw text, like the read-only policy does.
    if kind == DbKind::MySql && (sql.contains("/*!") || sql.contains("/*M!")) {
        return Plan::all();
    }
    let spawned = std::thread::scope(|s| {
        std::thread::Builder::new()
            .name("qw-mask-plan".into())
            .stack_size(STACK_BYTES)
            .spawn_scoped(s, || analyse(sql, kind, catalog, cfg))
            .map(|h| h.join())
    });
    match spawned {
        Ok(Ok(Some(p))) => p,
        _ => Plan::all(),
    }
}

fn analyse(
    sql: &str,
    kind: DbKind,
    catalog: Option<&SchemaInfo>,
    cfg: &MaskConfig,
) -> Option<Plan> {
    let statements = match kind {
        DbKind::Postgres => Parser::parse_sql(&PostgreSqlDialect {}, sql),
        DbKind::MySql => Parser::parse_sql(&MySqlDialect {}, sql),
        DbKind::Sqlite => Parser::parse_sql(&SQLiteDialect {}, sql),
    }
    .ok()?;
    if statements.len() != 1 {
        return None;
    }
    let mut an = Analyzer::new(kind, catalog, cfg);
    let mode = match &statements[0] {
        Statement::Query(q) => {
            let out = an.query(q).ok()?;
            PlanMode::Segs(an.segs(out))
        }
        Statement::Explain { statement, .. } => {
            // A plan holds no row data, but a masked column in its filters
            // is still a filter on a masked column.
            match statement.as_ref() {
                Statement::Query(q) => {
                    an.query(q).ok()?;
                    PlanMode::Clear
                }
                _ => return None,
            }
        }
        Statement::ExplainTable { .. }
        | Statement::ShowTables { .. }
        | Statement::ShowColumns { .. }
        | Statement::ShowVariable { .. }
        | Statement::ShowVariables { .. }
        | Statement::ShowStatus { .. }
        | Statement::ShowCreate { .. }
        | Statement::ShowDatabases { .. }
        | Statement::ShowSchemas { .. }
        | Statement::ShowCollation { .. }
        | Statement::ShowFunctions { .. } => PlanMode::Clear,
        // Anything else that returns rows (INSERT ... RETURNING with safe
        // mode off): we cannot say where they come from.
        _ => return None,
    };
    let filter = if cfg.filters == MaskFilters::Refuse {
        an.finding.take()
    } else {
        None
    };
    Some(Plan {
        mode,
        filter,
        touched: an.touched,
    })
}

// ---------------------------------------------------------------------------
// Taint

/// What one value can depend on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Taint {
    /// Can show a masked column.
    masked: bool,
    /// Provenance not known: treated as masked.
    unknown: bool,
    /// A plain copy of exactly one masked column, with that column's mode.
    direct: Option<MaskMode>,
    /// A plain copy of a column of a real table (not a literal or an
    /// expression). Join equality is only let through between two of these.
    base: bool,
}

impl Taint {
    fn unknown() -> Self {
        Taint {
            unknown: true,
            ..Taint::default()
        }
    }
    fn is_clear(&self) -> bool {
        !self.masked && !self.unknown
    }
    /// Both values feed into one result.
    fn union(self, o: Taint) -> Taint {
        Taint {
            masked: self.masked | o.masked,
            unknown: self.unknown | o.unknown,
            direct: None,
            base: false,
        }
    }
    /// The same column found twice (two schemas, a USING join): still a plain
    /// copy if both are.
    fn same_name(self, o: Taint) -> Taint {
        Taint {
            masked: self.masked | o.masked,
            unknown: self.unknown | o.unknown,
            direct: if self.direct == o.direct {
                self.direct
            } else {
                None
            },
            base: self.base && o.base,
        }
    }
    fn action(&self) -> Option<MaskMode> {
        if self.unknown {
            Some(MaskMode::Redact)
        } else if self.masked {
            Some(self.direct.unwrap_or(MaskMode::Redact))
        } else {
            None
        }
    }
}

#[derive(Debug, Clone)]
struct OutCol {
    name: String,
    taint: Taint,
    /// Header the database reports, when the item is a plain column.
    plain: Option<String>,
}

#[derive(Debug, Clone)]
enum Item {
    Col(OutCol),
    Opq(Opq),
}

type Out = Vec<Item>;

#[derive(Debug, Clone)]
struct Col {
    name: String,
    taint: Taint,
}

#[derive(Debug, Clone)]
struct Relation {
    /// Lower-case alias, or table name when there is no alias; empty when
    /// the relation cannot be named.
    name: String,
    cols: Vec<Col>,
    opq: Option<Opq>,
    /// The table name for rule matching on opaque (trusted) relations.
    trusted: bool,
}

#[derive(Debug, Default)]
struct Scope {
    rels: Vec<Relation>,
    /// A USING or NATURAL join is in this FROM: `*` merges columns, so it
    /// cannot be expanded by position.
    merged: bool,
}

/// Names visible to ORDER BY / GROUP BY / HAVING besides the FROM columns.
#[derive(Debug, Clone, Default)]
struct AliasCtx {
    named: Vec<(String, Taint)>,
    /// Output column by position (`ORDER BY 2`); `None` when positions are
    /// not known.
    pos: Option<Vec<Taint>>,
}

#[derive(Debug)]
struct Fail;
type R<T> = Result<T, Fail>;

struct Analyzer<'a> {
    kind: DbKind,
    catalog: Option<&'a SchemaInfo>,
    cfg: &'a MaskConfig,
    scopes: Vec<Scope>,
    ctes: Vec<(String, Out)>,
    alias_ctx: Option<AliasCtx>,
    depth: usize,
    finding: Option<String>,
    touched: bool,
}

fn part_str(p: &ObjectNamePart) -> String {
    match p {
        ObjectNamePart::Identifier(i) => i.value.clone(),
        ObjectNamePart::Function(f) => f.name.value.clone(),
    }
}

fn name_parts(n: &ObjectName) -> Vec<String> {
    n.0.iter().map(part_str).collect()
}

/// A bare column reference: `a` or `t.a`, not parenthesised.
fn bare_ref(e: &Expr) -> Option<Vec<String>> {
    match e {
        Expr::Identifier(i) => Some(vec![i.value.clone()]),
        Expr::CompoundIdentifier(v) => Some(v.iter().map(|i| i.value.clone()).collect()),
        _ => None,
    }
}

fn opts_plain(o: &WildcardAdditionalOptions) -> bool {
    let WildcardAdditionalOptions {
        wildcard_token: _,
        opt_ilike,
        opt_exclude,
        opt_except,
        opt_replace,
        opt_rename,
        opt_alias,
    } = o;
    opt_ilike.is_none()
        && opt_exclude.is_none()
        && opt_except.is_none()
        && opt_replace.is_none()
        && opt_rename.is_none()
        && opt_alias.is_none()
}

impl<'a> Analyzer<'a> {
    fn new(kind: DbKind, catalog: Option<&'a SchemaInfo>, cfg: &'a MaskConfig) -> Self {
        Self {
            kind,
            catalog,
            cfg,
            scopes: Vec::new(),
            ctes: Vec::new(),
            alias_ctx: None,
            depth: 0,
            finding: None,
            touched: false,
        }
    }

    fn note(&mut self, t: Taint) -> Taint {
        if !t.is_clear() {
            self.touched = true;
        }
        t
    }

    fn flag(&mut self, what: &str) {
        self.touched = true;
        if self.finding.is_none() {
            self.finding = Some(format!(
                "blocked: a masked column cannot be used in {what}: the rows that come back would \
                 tell the reader about its values. Set mask_filters = \"allow\" in config.toml to \
                 turn this check off"
            ));
        }
    }

    // --- expressions ------------------------------------------------------

    /// The taint of an expression. A bare column reference keeps its
    /// `direct` mode; anything else is the union of what is inside it.
    fn expr(&mut self, e: &Expr) -> R<Taint> {
        let mut peeled = e;
        while let Expr::Nested(inner) = peeled {
            peeled = inner;
        }
        if let Some(parts) = bare_ref(peeled) {
            let t = self.resolve(&parts)?;
            return Ok(self.note(t));
        }
        self.visit_taint(e)
    }

    fn visit_taint<V: Visit>(&mut self, node: &V) -> R<Taint> {
        let mut w = Walker {
            an: self,
            taint: Taint::default(),
            skip: None,
            err: false,
        };
        let _ = node.visit(&mut w);
        if w.err {
            return Err(Fail);
        }
        let t = w.taint;
        Ok(self.note(t))
    }

    /// `node` is used to filter, sort or the like: any masked or unknown
    /// column in it is a finding.
    fn flag_visit<V: Visit>(&mut self, node: &V, what: &str) -> R<()> {
        let t = self.visit_taint(node)?;
        if !t.is_clear() {
            self.flag(what);
        }
        Ok(())
    }

    /// `e` filters rows (WHERE, ON, ...). `a.x = b.y` between two plain
    /// columns of real tables only says which rows pair up, which is what a
    /// join is, so a conjunct like that is let through. Everything else that
    /// touches a masked or unknown column is a finding.
    fn flag_expr(&mut self, e: &Expr, what: &str) -> R<()> {
        match e {
            Expr::Nested(inner) => self.flag_expr(inner, what),
            Expr::BinaryOp {
                left,
                op: sqlparser::ast::BinaryOperator::And,
                right,
            } => {
                self.flag_expr(left, what)?;
                self.flag_expr(right, what)
            }
            Expr::BinaryOp {
                left,
                op: sqlparser::ast::BinaryOperator::Eq,
                right,
            } if bare_ref(left).is_some() && bare_ref(right).is_some() => {
                let l = self.expr(left)?;
                let r = self.expr(right)?;
                if !(l.base && r.base && !l.unknown && !r.unknown) {
                    self.flag_visit(e, what)?;
                }
                Ok(())
            }
            _ => self.flag_visit(e, what),
        }
    }

    // --- name resolution --------------------------------------------------

    fn resolve(&mut self, parts: &[String]) -> R<Taint> {
        let n = parts.len();
        if n == 0 {
            return Ok(Taint::unknown());
        }
        // `a.b.c` can be schema.table.column or alias.column.field: try every
        // reading and take the union of those that resolve.
        let mut found: Option<Taint> = None;
        let take = |t: Option<Taint>, found: &mut Option<Taint>| {
            if let Some(t) = t {
                *found = Some(match *found {
                    Some(f) => f.union(t),
                    None => t,
                });
            }
        };
        if n == 1 {
            let t = self.lookup(None, &parts[0]);
            take(t, &mut found);
        } else {
            for i in 0..n - 1 {
                let t = self.lookup(Some(&parts[i]), &parts[i + 1]);
                take(t, &mut found);
            }
            let t = self.lookup(None, &parts[0]);
            take(t, &mut found);
        }
        // A name that is a relation alias is a whole-row reference.
        let rel_name = if n == 1 { Some(&parts[0]) } else { None };
        if let Some(r) = rel_name {
            if let Some(t) = self.whole_row(r) {
                found = Some(match found {
                    Some(f) => f.union(t),
                    None => t,
                });
            }
        }
        if found.is_none() && n == 1 && self.kind == DbKind::Sqlite {
            let l = parts[0].to_lowercase();
            if matches!(l.as_str(), "rowid" | "_rowid_" | "oid") && self.has_scope_rel() {
                found = Some(Taint::default());
            }
        }
        Ok(found.unwrap_or_else(Taint::unknown))
    }

    fn has_scope_rel(&self) -> bool {
        self.scopes.iter().any(|s| !s.rels.is_empty())
    }

    fn lookup(&self, qualifier: Option<&str>, name: &str) -> Option<Taint> {
        let lname = name.to_lowercase();
        let q = qualifier.map(str::to_lowercase);
        for scope in self.scopes.iter().rev() {
            let mut hit: Option<Taint> = None;
            let add = |t: Taint, hit: &mut Option<Taint>| {
                *hit = Some(match *hit {
                    Some(h) => h.same_name(t),
                    None => t,
                });
            };
            for rel in &scope.rels {
                if let Some(q) = &q {
                    if &rel.name != q {
                        continue;
                    }
                }
                for c in &rel.cols {
                    if c.name.to_lowercase() == lname {
                        add(c.taint, &mut hit);
                    }
                }
                if let Some(o) = &rel.opq {
                    add(self.opq_taint(o, rel.trusted, &lname), &mut hit);
                }
            }
            if let Some(ctx) = &self.alias_ctx {
                if q.is_none() {
                    for (n, t) in &ctx.named {
                        if *n == lname {
                            hit = Some(match hit {
                                Some(h) => h.union(*t),
                                None => *t,
                            });
                        }
                    }
                }
            }
            if hit.is_some() {
                return hit;
            }
        }
        None
    }

    fn opq_taint(&self, o: &Opq, _trusted: bool, lname: &str) -> Taint {
        if o.unknown {
            return Taint::unknown();
        }
        if o.names.iter().any(|n| n == lname) {
            return Taint {
                masked: true,
                ..Taint::default()
            };
        }
        if let Some(m) = self.cfg.mode_for_name(lname) {
            return Taint {
                masked: true,
                direct: Some(m),
                ..Taint::default()
            };
        }
        Taint::default()
    }

    /// `u` where `u` is a relation alias: every column of it.
    fn whole_row(&self, name: &str) -> Option<Taint> {
        let l = name.to_lowercase();
        for scope in self.scopes.iter().rev() {
            let mut hit: Option<Taint> = None;
            for rel in scope.rels.iter().filter(|r| r.name == l) {
                hit = Some(hit.unwrap_or_default().union(self.rel_taint(rel)));
            }
            if hit.is_some() {
                return hit;
            }
        }
        None
    }

    fn rel_taint(&self, rel: &Relation) -> Taint {
        let mut t = Taint::default();
        for c in &rel.cols {
            t = t.union(c.taint);
        }
        if let Some(o) = &rel.opq {
            if o.unknown {
                t = t.union(Taint::unknown());
            }
            if !o.names.is_empty() || rel.trusted {
                // A trusted relation may hold masked columns by name.
                t = t.union(Taint {
                    masked: true,
                    ..Taint::default()
                });
            }
        }
        t
    }

    // --- queries ----------------------------------------------------------

    fn query(&mut self, q: &Query) -> R<Out> {
        self.depth += 1;
        if self.depth > MAX_QUERY_DEPTH {
            return Err(Fail);
        }
        let saved_alias = self.alias_ctx.take();
        let cte_mark = self.ctes.len();
        let r = self.query_inner(q);
        self.ctes.truncate(cte_mark);
        self.alias_ctx = saved_alias;
        self.depth -= 1;
        r
    }

    fn query_inner(&mut self, q: &Query) -> R<Out> {
        let Query {
            with,
            body,
            order_by: _,
            limit_clause: _,
            fetch: _,
            locks: _,
            for_clause,
            settings,
            format_clause,
            pipe_operators,
        } = q;
        if for_clause.is_some()
            || settings.is_some()
            || format_clause.is_some()
            || !pipe_operators.is_empty()
        {
            return Err(Fail);
        }
        if let Some(w) = with {
            for cte in &w.cte_tables {
                let name = cte.alias.name.value.to_lowercase();
                let out = if w.recursive {
                    self.recursive_cte(&name, &cte.alias, &cte.query)?
                } else {
                    self.query(&cte.query)?
                };
                let out = rename(out, &cte.alias)?;
                self.ctes.push((name, out));
            }
        }
        match body.as_ref() {
            SetExpr::Select(s) => self.select(s, Some(q)),
            other => {
                let out = self.set_expr(other)?;
                self.alias_ctx = Some(alias_ctx_of(&out));
                self.tail(q)?;
                self.alias_ctx = None;
                Ok(out)
            }
        }
    }

    fn recursive_cte(&mut self, name: &str, alias: &TableAlias, q: &Query) -> R<Out> {
        // Round 0 binds the name to "something clear of unknown width"; each
        // later round binds it to what the last round produced, until the
        // taints stop changing.
        let mut bound: Out = vec![Item::Opq(Opq::default())];
        for _ in 0..MAX_CTE_ROUNDS {
            self.ctes.push((name.to_string(), bound.clone()));
            let r = self.query(q);
            self.ctes.pop();
            let out = rename(r?, alias)?;
            if same_taints(&out, &bound) {
                return Ok(out);
            }
            bound = out;
        }
        Err(Fail)
    }

    fn set_expr(&mut self, e: &SetExpr) -> R<Out> {
        match e {
            SetExpr::Select(s) => self.select(s, None),
            SetExpr::Query(q) => self.query(q),
            SetExpr::SetOperation {
                left,
                op,
                set_quantifier: _,
                right,
            } => {
                let l = self.set_expr(left)?;
                let r = self.set_expr(right)?;
                let combined = combine_set(l, r);
                if matches!(
                    op,
                    SetOperator::Intersect | SetOperator::Except | SetOperator::Minus
                ) && combined.iter().any(|i| match i {
                    Item::Col(c) => !c.taint.is_clear(),
                    Item::Opq(_) => true,
                }) {
                    // Which rows survive depends on the masked values.
                    self.flag("INTERSECT or EXCEPT");
                }
                Ok(combined)
            }
            SetExpr::Values(v) => {
                let mut cols: Vec<Taint> = Vec::new();
                for row in &v.rows {
                    if cols.is_empty() {
                        cols = vec![Taint::default(); row.content.len()];
                    } else if cols.len() != row.content.len() {
                        return Err(Fail);
                    }
                    for (i, e) in row.content.iter().enumerate() {
                        let t = self.expr(e)?;
                        cols[i] = cols[i].union(t);
                    }
                }
                Ok(cols
                    .into_iter()
                    .enumerate()
                    .map(|(i, t)| {
                        Item::Col(OutCol {
                            name: format!("column{}", i + 1),
                            taint: t,
                            plain: None,
                        })
                    })
                    .collect())
            }
            SetExpr::Insert(_)
            | SetExpr::Update(_)
            | SetExpr::Delete(_)
            | SetExpr::Merge(_)
            | SetExpr::Table(_) => Err(Fail),
        }
    }

    /// ORDER BY, LIMIT, OFFSET, FETCH of `q`: all of them decide which rows
    /// and in what order, so a masked column there is a finding.
    fn tail(&mut self, q: &Query) -> R<()> {
        if let Some(ob) = &q.order_by {
            match &ob.kind {
                OrderByKind::All(_) => self.flag("ORDER BY ALL"),
                OrderByKind::Expressions(v) => {
                    for oe in v {
                        self.order_expr(&oe.expr)?;
                        if let Some(wf) = &oe.with_fill {
                            self.flag_visit(wf, "ORDER BY ... WITH FILL")?;
                        }
                    }
                }
            }
            if let Some(i) = &ob.interpolate {
                self.flag_visit(i, "ORDER BY ... INTERPOLATE")?;
            }
        }
        match &q.limit_clause {
            Some(LimitClause::LimitOffset {
                limit,
                offset,
                limit_by,
            }) => {
                if let Some(l) = limit {
                    self.flag_expr(l, "LIMIT")?;
                }
                if let Some(o) = offset {
                    self.flag_expr(&o.value, "OFFSET")?;
                }
                for e in limit_by {
                    self.flag_expr(e, "LIMIT BY")?;
                }
            }
            Some(LimitClause::OffsetCommaLimit { offset, limit }) => {
                self.flag_expr(offset, "LIMIT")?;
                self.flag_expr(limit, "LIMIT")?;
            }
            None => {}
        }
        if let Some(f) = &q.fetch {
            if let Some(e) = &f.quantity {
                self.flag_expr(e, "FETCH")?;
            }
        }
        Ok(())
    }

    /// An ORDER BY item: a bare number is an output column by position.
    fn order_expr(&mut self, e: &Expr) -> R<()> {
        if let Some(t) = self.positional(e) {
            if !t.is_clear() {
                self.flag("ORDER BY");
            }
            return Ok(());
        }
        self.flag_visit(e, "ORDER BY")
    }

    fn positional(&mut self, e: &Expr) -> Option<Taint> {
        let Expr::Value(v) = e else { return None };
        let Value::Number(n, _) = &v.value else {
            return None;
        };
        let i: usize = n.parse().ok()?;
        let ctx = self.alias_ctx.as_ref()?;
        Some(match &ctx.pos {
            Some(p) if i >= 1 && i <= p.len() => p[i - 1],
            _ => Taint::unknown(),
        })
    }

    fn select(&mut self, s: &Select, tail_of: Option<&Query>) -> R<Out> {
        let Select {
            select_token: _,
            optimizer_hints: _,
            distinct,
            select_modifiers: _,
            top,
            top_before_distinct: _,
            projection,
            exclude,
            into,
            from,
            lateral_views,
            prewhere,
            selection,
            connect_by,
            group_by,
            cluster_by,
            distribute_by,
            sort_by,
            having,
            named_window,
            qualify,
            window_before_qualify: _,
            value_table_mode,
            flavor: _,
        } = s;
        if top.is_some()
            || exclude.is_some()
            || into.is_some()
            || !lateral_views.is_empty()
            || !connect_by.is_empty()
            || value_table_mode.is_some()
        {
            return Err(Fail);
        }
        self.scopes.push(Scope::default());
        let r = (|| -> R<Out> {
            for twj in from {
                self.table_with_joins(twj)?;
            }
            if let Some(Distinct::On(exprs)) = distinct {
                for e in exprs {
                    self.flag_expr(e, "DISTINCT ON")?;
                }
            }
            if let Some(e) = prewhere {
                self.flag_expr(e, "WHERE")?;
            }
            if let Some(e) = selection {
                self.flag_expr(e, "WHERE")?;
            }
            let out = self.projection(projection)?;
            // From here on names can also mean output columns.
            self.alias_ctx = Some(alias_ctx_of(&out));
            match group_by {
                GroupByExpr::All(_) => {}
                GroupByExpr::Expressions(exprs, _modifiers) => {
                    for e in exprs {
                        self.group_expr(e)?;
                    }
                }
            }
            for e in cluster_by.iter().chain(distribute_by.iter()) {
                self.flag_expr(e, "CLUSTER BY")?;
            }
            for oe in sort_by {
                self.flag_expr(&oe.expr, "SORT BY")?;
            }
            if let Some(e) = having {
                self.flag_expr(e, "HAVING")?;
            }
            if let Some(e) = qualify {
                self.flag_expr(e, "QUALIFY")?;
            }
            for w in named_window {
                self.flag_visit(w, "a WINDOW definition")?;
            }
            if let Some(q) = tail_of {
                self.tail(q)?;
            }
            self.alias_ctx = None;
            Ok(out)
        })();
        self.scopes.pop();
        r
    }

    /// GROUP BY: a plain column (or position of one) is fine, grouping by an
    /// expression over a masked column is not.
    fn group_expr(&mut self, e: &Expr) -> R<()> {
        if bare_ref(e).is_some() {
            return Ok(());
        }
        if let Some(t) = self.positional(e) {
            if t.unknown || (t.masked && t.direct.is_none()) {
                self.flag("GROUP BY");
            }
            return Ok(());
        }
        self.flag_visit(e, "GROUP BY")
    }

    fn projection(&mut self, items: &[SelectItem]) -> R<Out> {
        let mut out: Out = Vec::new();
        for item in items {
            match item {
                SelectItem::UnnamedExpr(e) => {
                    let t = self.expr(e)?;
                    let plain = bare_ref(e).and_then(|p| p.last().cloned());
                    let name = plain.clone().unwrap_or_else(|| "?column?".into());
                    out.push(Item::Col(OutCol {
                        name,
                        taint: t,
                        plain,
                    }));
                }
                SelectItem::ExprWithAlias { expr, alias } => {
                    let t = self.expr(expr)?;
                    out.push(Item::Col(OutCol {
                        name: alias.value.clone(),
                        taint: t,
                        plain: None,
                    }));
                }
                SelectItem::ExprWithAliases { .. } => return Err(Fail),
                SelectItem::Wildcard(opts) => {
                    if !opts_plain(opts) {
                        return Err(Fail);
                    }
                    self.star(None, &mut out)?;
                }
                SelectItem::QualifiedWildcard(kind, opts) => {
                    if !opts_plain(opts) {
                        return Err(Fail);
                    }
                    match kind {
                        SelectItemQualifiedWildcardKind::ObjectName(n) => {
                            let parts = name_parts(n);
                            let rel = parts.last().cloned().ok_or(Fail)?;
                            self.star(Some(rel.to_lowercase()), &mut out)?;
                        }
                        SelectItemQualifiedWildcardKind::Expr(_) => return Err(Fail),
                    }
                }
            }
        }
        Ok(out)
    }

    /// Expands `*` or `rel.*` over the innermost FROM.
    fn star(&mut self, rel: Option<String>, out: &mut Out) -> R<()> {
        let scope = self.scopes.last().ok_or(Fail)?;
        let merged = rel.is_none() && scope.merged;
        let rels: Vec<Relation> = scope
            .rels
            .iter()
            .filter(|r| rel.as_ref().is_none_or(|q| &r.name == q))
            .cloned()
            .collect();
        if rel.is_some() && rels.is_empty() {
            out.push(Item::Opq(Opq {
                unknown: true,
                names: vec![],
            }));
            self.touched = true;
            return Ok(());
        }
        if merged {
            let mut o = Opq::default();
            for r in &rels {
                for c in &r.cols {
                    if c.taint.unknown {
                        o.unknown = true;
                    } else if c.taint.masked {
                        o.names.push(c.name.to_lowercase());
                    }
                }
                if let Some(x) = &r.opq {
                    o.merge(x);
                }
            }
            self.touched |= o.unknown || !o.names.is_empty();
            push_opq(out, o);
            return Ok(());
        }
        for r in rels {
            if r.opq.is_none() {
                for c in &r.cols {
                    self.note(c.taint);
                    out.push(Item::Col(OutCol {
                        name: c.name.clone(),
                        taint: c.taint,
                        plain: Some(c.name.clone()),
                    }));
                }
            } else {
                let o = r.opq.clone().unwrap_or_default();
                // Columns known by name sit inside the opaque stretch too.
                let mut o = o;
                for c in &r.cols {
                    if c.taint.unknown {
                        o.unknown = true;
                    } else if c.taint.masked {
                        o.names.push(c.name.to_lowercase());
                    }
                }
                self.touched |= o.unknown || !o.names.is_empty();
                push_opq(out, o);
            }
        }
        Ok(())
    }

    // --- FROM -------------------------------------------------------------

    fn table_with_joins(&mut self, t: &TableWithJoins) -> R<()> {
        self.factor(&t.relation)?;
        for j in &t.joins {
            self.join(j)?;
        }
        Ok(())
    }

    fn join(&mut self, j: &Join) -> R<()> {
        let Join {
            relation,
            global: _,
            join_operator,
        } = j;
        self.factor(relation)?;
        let constraint = match join_operator {
            JoinOperator::Join(c)
            | JoinOperator::Inner(c)
            | JoinOperator::Left(c)
            | JoinOperator::LeftOuter(c)
            | JoinOperator::Right(c)
            | JoinOperator::RightOuter(c)
            | JoinOperator::FullOuter(c)
            | JoinOperator::CrossJoin(c)
            | JoinOperator::Semi(c)
            | JoinOperator::LeftSemi(c)
            | JoinOperator::RightSemi(c)
            | JoinOperator::Anti(c)
            | JoinOperator::LeftAnti(c)
            | JoinOperator::RightAnti(c)
            | JoinOperator::StraightJoin(c) => Some(c),
            JoinOperator::AsOf {
                match_condition,
                constraint,
            } => {
                self.flag_expr(match_condition, "a JOIN condition")?;
                Some(constraint)
            }
            JoinOperator::CrossApply
            | JoinOperator::OuterApply
            | JoinOperator::ArrayJoin
            | JoinOperator::LeftArrayJoin
            | JoinOperator::InnerArrayJoin => None,
        };
        match constraint {
            Some(JoinConstraint::On(e)) => self.flag_expr(e, "a JOIN condition")?,
            Some(
                JoinConstraint::Using(_) | JoinConstraint::UsingAlias(..) | JoinConstraint::Natural,
            ) => {
                if let Some(s) = self.scopes.last_mut() {
                    s.merged = true;
                }
            }
            Some(JoinConstraint::None) | None => {}
        }
        Ok(())
    }

    fn push_rel(&mut self, rel: Relation) -> R<()> {
        self.scopes.last_mut().ok_or(Fail)?.rels.push(rel);
        Ok(())
    }

    fn alias_name(alias: &Option<TableAlias>, default: &str) -> String {
        match alias {
            Some(a) => a.name.value.to_lowercase(),
            None => default.to_lowercase(),
        }
    }

    fn factor(&mut self, f: &TableFactor) -> R<()> {
        match f {
            TableFactor::Table {
                name,
                alias,
                args,
                with_hints: _,
                version: _,
                with_ordinality: _,
                partitions: _,
                json_path: _,
                sample: _,
                index_directives: _,
                inheritance: _,
            } => {
                let parts = name_parts(name);
                let last = parts.last().cloned().ok_or(Fail)?;
                if let Some(a) = args {
                    let unknown = !crate::policy::is_allowed_table_function(&last)
                        && !self.cfg.trusted_functions.contains(&last.to_lowercase());
                    let mut t = Taint::default();
                    for arg in &a.args {
                        t = t.union(self.visit_taint(arg)?);
                    }
                    let o = Opq {
                        unknown: unknown || !t.is_clear(),
                        names: vec![],
                    };
                    self.touched |= o.unknown;
                    let rel = Relation {
                        name: Self::alias_name(alias, &last),
                        cols: vec![],
                        opq: Some(o),
                        trusted: false,
                    };
                    return self.push_rel(rel);
                }
                let mut rel = self.table_relation(&parts)?;
                rel.name = Self::alias_name(alias, &last);
                if let Some(a) = alias {
                    rel = rename_relation(rel, a);
                }
                self.push_rel(rel)
            }
            TableFactor::Derived {
                lateral: _,
                subquery,
                alias,
                sample: _,
            } => {
                let out = self.query(subquery)?;
                let out = match alias {
                    Some(a) => rename(out, a)?,
                    None => out,
                };
                let name = Self::alias_name(alias, "");
                let rel = relation_of(name, &out);
                self.push_rel(rel)
            }
            TableFactor::NestedJoin {
                table_with_joins,
                alias: _,
            } => self.table_with_joins(table_with_joins),
            TableFactor::Function {
                lateral: _,
                name,
                args,
                with_ordinality: _,
                alias,
            } => {
                let parts = name_parts(name);
                let last = parts.last().cloned().ok_or(Fail)?;
                let unknown = !crate::policy::is_allowed_table_function(&last)
                    && !self.cfg.trusted_functions.contains(&last.to_lowercase());
                let mut t = Taint::default();
                for a in args {
                    t = t.union(self.visit_taint(a)?);
                }
                let o = Opq {
                    unknown: unknown || !t.is_clear(),
                    names: vec![],
                };
                self.touched |= o.unknown;
                self.push_rel(Relation {
                    name: Self::alias_name(alias, &last),
                    cols: vec![],
                    opq: Some(o),
                    trusted: false,
                })
            }
            TableFactor::UNNEST {
                alias,
                array_exprs,
                with_offset: _,
                with_offset_alias: _,
                with_ordinality: _,
            } => {
                let mut t = Taint::default();
                for e in array_exprs {
                    t = t.union(self.expr(e)?);
                }
                let o = Opq {
                    unknown: !t.is_clear(),
                    names: vec![],
                };
                self.push_rel(Relation {
                    name: Self::alias_name(alias, "unnest"),
                    cols: vec![],
                    opq: Some(o),
                    trusted: false,
                })
            }
            // Everything below reads data in ways we do not follow: an
            // unnameable-width relation that is unknown.
            TableFactor::TableFunction { alias, .. }
            | TableFactor::JsonTable { alias, .. }
            | TableFactor::OpenJsonTable { alias, .. }
            | TableFactor::Pivot { alias, .. }
            | TableFactor::Unpivot { alias, .. }
            | TableFactor::MatchRecognize { alias, .. }
            | TableFactor::XmlTable { alias, .. }
            | TableFactor::SemanticView { alias, .. } => {
                self.touched = true;
                self.push_rel(Relation {
                    name: Self::alias_name(alias, ""),
                    cols: vec![],
                    opq: Some(Opq {
                        unknown: true,
                        names: vec![],
                    }),
                    trusted: false,
                })
            }
            TableFactor::UnpivotExpr { .. } => Err(Fail),
        }
    }

    /// The relation a table name refers to: a CTE, a catalog table, a trusted
    /// or built-in metadata relation, or an unknown one.
    fn table_relation(&mut self, parts: &[String]) -> R<Relation> {
        let table = parts.last().cloned().ok_or(Fail)?;
        let lt = table.to_lowercase();
        let schema = if parts.len() >= 2 {
            Some(parts[parts.len() - 2].to_lowercase())
        } else {
            None
        };
        if parts.len() == 1 {
            if let Some((_, out)) = self.ctes.iter().rev().find(|(n, _)| *n == lt) {
                let out = out.clone();
                return Ok(relation_of(lt, &out));
            }
        }
        let unknown_rel = |this: &mut Self, name: String| {
            this.touched = true;
            Relation {
                name,
                cols: vec![],
                opq: Some(Opq {
                    unknown: true,
                    names: vec![],
                }),
                trusted: false,
            }
        };
        let clean_rel = |name: String, trusted: bool| Relation {
            name,
            cols: vec![],
            opq: Some(Opq::default()),
            trusted,
        };
        let is_meta = schema.as_deref() == Some("information_schema")
            || (self.kind == DbKind::Sqlite
                && matches!(
                    lt.as_str(),
                    "sqlite_master" | "sqlite_schema" | "sqlite_temp_master" | "sqlite_temp_schema"
                ));
        let Some(cat) = self.catalog else {
            // Before the schema is read nothing is known. Metadata tables
            // hold no row data of the user's tables.
            return Ok(if is_meta {
                clean_rel(lt, false)
            } else {
                unknown_rel(self, lt)
            });
        };
        let mut cands = Vec::new();
        for t in &cat.tables {
            if t.name.to_lowercase() != lt {
                continue;
            }
            let ok = match (&schema, &t.schema) {
                (None, _) => true,
                (Some(q), Some(ts)) => ts.to_lowercase() == *q,
                // SQLite: the one schema is "main" (or "temp" for temp tables).
                (Some(q), None) => q == "main",
            };
            if ok {
                cands.push(t);
            }
        }
        if cands.is_empty() {
            if is_meta {
                return Ok(clean_rel(lt, false));
            }
            if self.cfg.is_trusted_relation(schema.as_deref(), &table) {
                return Ok(clean_rel(lt, true));
            }
            return Ok(unknown_rel(self, lt));
        }
        let mut cols: Vec<Col> = Vec::new();
        for t in &cands {
            if t.kind == TableKind::View
                && !self.cfg.is_trusted_relation(t.schema.as_deref(), &t.name)
            {
                return Ok(unknown_rel(self, lt));
            }
            if t.columns.is_empty() {
                return Ok(unknown_rel(self, lt));
            }
            for c in &t.columns {
                let mode = self.cfg.mode_for(t.schema.as_deref(), &t.name, &c.name);
                let taint = Taint {
                    masked: mode.is_some(),
                    unknown: false,
                    direct: mode,
                    base: true,
                };
                match cols
                    .iter_mut()
                    .find(|x| x.name.to_lowercase() == c.name.to_lowercase())
                {
                    Some(x) => x.taint = x.taint.same_name(taint),
                    None => cols.push(Col {
                        name: c.name.clone(),
                        taint,
                    }),
                }
            }
        }
        Ok(Relation {
            name: lt,
            cols,
            opq: None,
            trusted: false,
        })
    }
}

fn push_opq(out: &mut Out, o: Opq) {
    if let Some(Item::Opq(last)) = out.last_mut() {
        last.merge(&o);
    } else {
        out.push(Item::Opq(o));
    }
}

fn alias_ctx_of(out: &Out) -> AliasCtx {
    let mut ctx = AliasCtx::default();
    let mut pos = Vec::new();
    let mut known = true;
    for i in out {
        match i {
            Item::Col(c) => {
                ctx.named.push((c.name.to_lowercase(), c.taint));
                pos.push(c.taint);
            }
            Item::Opq(_) => known = false,
        }
    }
    ctx.pos = known.then_some(pos);
    ctx
}

fn same_taints(a: &Out, b: &Out) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(x, y)| match (x, y) {
            (Item::Col(x), Item::Col(y)) => {
                x.taint.masked == y.taint.masked && x.taint.unknown == y.taint.unknown
            }
            (Item::Opq(x), Item::Opq(y)) => x == y,
            _ => false,
        })
}

/// Two arms of a set operation: per position the union, names from the left.
/// Arms of different shape are one unknown stretch.
fn combine_set(l: Out, r: Out) -> Out {
    let simple = l.len() == r.len() && l.iter().chain(r.iter()).all(|i| matches!(i, Item::Col(_)));
    if simple {
        return l
            .into_iter()
            .zip(r)
            .map(|(a, b)| match (a, b) {
                (Item::Col(a), Item::Col(b)) => Item::Col(OutCol {
                    name: a.name,
                    taint: a.taint.union(b.taint),
                    plain: None,
                }),
                (a, _) => a,
            })
            .collect();
    }
    vec![Item::Opq(Opq {
        unknown: true,
        names: vec![],
    })]
}

/// Applies `AS t(a, b)` or `WITH c(a, b)` column renames by position.
fn rename(out: Out, alias: &TableAlias) -> R<Out> {
    if alias.columns.is_empty() {
        return Ok(out);
    }
    if out.iter().any(|i| matches!(i, Item::Opq(_))) || alias.columns.len() > out.len() {
        // Positions are not known: nothing can be said about any name.
        return Ok(vec![Item::Opq(Opq {
            unknown: true,
            names: vec![],
        })]);
    }
    Ok(out
        .into_iter()
        .enumerate()
        .map(|(i, item)| match item {
            Item::Col(mut c) => {
                if let Some(def) = alias.columns.get(i) {
                    c.name = def.name.value.clone();
                    c.plain = Some(c.name.clone());
                }
                Item::Col(c)
            }
            other => other,
        })
        .collect())
}

fn rename_relation(mut rel: Relation, alias: &TableAlias) -> Relation {
    if alias.columns.is_empty() {
        return rel;
    }
    if rel.opq.is_some() || alias.columns.len() > rel.cols.len() {
        return Relation {
            opq: Some(Opq {
                unknown: true,
                names: vec![],
            }),
            cols: vec![],
            ..rel
        };
    }
    for (c, def) in rel.cols.iter_mut().zip(&alias.columns) {
        c.name = def.name.value.clone();
    }
    rel
}

/// A relation made of a subquery's or CTE's output.
fn relation_of(name: String, out: &Out) -> Relation {
    let mut cols = Vec::new();
    let mut opq: Option<Opq> = None;
    for i in out {
        match i {
            Item::Col(c) => cols.push(Col {
                name: c.name.clone(),
                taint: Taint {
                    // A derived column is a copy of a base column only if it
                    // was a plain copy there.
                    base: c.plain.is_some() && c.taint.base,
                    ..c.taint
                },
            }),
            Item::Opq(o) => match &mut opq {
                Some(x) => x.merge(o),
                None => opq = Some(o.clone()),
            },
        }
    }
    if let Some(mut o) = opq {
        // Positions are not known, so every column goes by name.
        for c in cols.drain(..) {
            if c.taint.unknown {
                o.unknown = true;
            } else if c.taint.masked {
                o.names.push(c.name.to_lowercase());
            }
        }
        return Relation {
            name,
            cols: vec![],
            opq: Some(o),
            trusted: false,
        };
    }
    Relation {
        name,
        cols,
        opq: None,
        trusted: false,
    }
}

impl Analyzer<'_> {
    fn segs(&mut self, out: Out) -> Vec<Seg> {
        out.into_iter()
            .map(|i| match i {
                Item::Col(c) => Seg::Col {
                    action: c.taint.action(),
                    plain: c.plain,
                },
                Item::Opq(o) => Seg::Opq(o),
            })
            .collect()
    }
}

// ---------------------------------------------------------------------------
// Expression walker

struct Walker<'x, 'a> {
    an: &'x mut Analyzer<'a>,
    taint: Taint,
    /// While set, everything inside the node at this address is ignored (it
    /// was handled whole).
    skip: Option<usize>,
    err: bool,
}

impl Walker<'_, '_> {
    fn add(&mut self, t: Taint) {
        self.taint = self.taint.union(t);
    }

    fn function(&mut self, f: &sqlparser::ast::Function) -> bool {
        let name = f
            .name
            .0
            .last()
            .map(part_str)
            .unwrap_or_default()
            .to_lowercase();
        if name == "count" {
            return self.count(f);
        }
        if !is_pure(&name) && !self.an.cfg.trusted_functions.contains(&name) {
            self.add(Taint::unknown());
            self.an.touched = true;
        }
        // `row_to_json(u.*)`, `f(*)`: whole rows.
        if let FunctionArguments::List(l) = &f.args {
            for a in &l.args {
                let ae = match a {
                    FunctionArg::Named { arg, .. } | FunctionArg::ExprNamed { arg, .. } => arg,
                    FunctionArg::Unnamed(arg) => arg,
                };
                match ae {
                    FunctionArgExpr::QualifiedWildcard(n) => {
                        let parts = name_parts(n);
                        let t = parts
                            .last()
                            .and_then(|r| self.an.whole_row(r))
                            .unwrap_or_else(Taint::unknown);
                        let t = self.an.note(t);
                        self.add(t);
                    }
                    FunctionArgExpr::Wildcard | FunctionArgExpr::WildcardWithOptions(_) => {
                        let all = self.an.all_rows_taint();
                        let all = self.an.note(all);
                        self.add(all);
                    }
                    FunctionArgExpr::Expr(_) => {}
                }
            }
        }
        false
    }

    /// `count(...)`: counting rows or non-null values is allowed, anything
    /// cleverer inside it is a filter. Returns true when handled whole.
    fn count(&mut self, f: &sqlparser::ast::Function) -> bool {
        let sqlparser::ast::Function {
            name: _,
            uses_odbc_syntax: _,
            parameters,
            args,
            filter,
            null_treatment: _,
            over,
            within_group,
        } = f;
        let mut ok = true;
        if let FunctionArguments::List(l) = args {
            for a in &l.args {
                let e = match a {
                    FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => e,
                    FunctionArg::Unnamed(
                        FunctionArgExpr::Wildcard | FunctionArgExpr::QualifiedWildcard(_),
                    ) => continue,
                    other => {
                        ok &= self.an.flag_visit(other, "count()").is_ok();
                        continue;
                    }
                };
                if bare_ref(e).is_some() {
                    continue;
                }
                ok &= self.an.flag_visit(e, "count()").is_ok();
            }
            ok &= self.an.flag_visit(&l.clauses, "count()").is_ok();
        } else {
            ok &= self.an.flag_visit(args, "count()").is_ok();
        }
        ok &= self.an.flag_visit(parameters, "count()").is_ok();
        if let Some(e) = filter {
            ok &= self.an.flag_visit(e.as_ref(), "FILTER").is_ok();
        }
        if let Some(o) = over {
            ok &= self.an.flag_visit(o, "a window").is_ok();
        }
        ok &= self.an.flag_visit(within_group, "WITHIN GROUP").is_ok();
        if !ok {
            self.err = true;
        }
        true
    }
}

impl Analyzer<'_> {
    fn all_rows_taint(&self) -> Taint {
        let mut t = Taint::default();
        for s in &self.scopes {
            for r in &s.rels {
                t = t.union(self.rel_taint(r));
            }
        }
        t
    }
}

impl Visitor for Walker<'_, '_> {
    type Break = ();

    fn pre_visit_expr(&mut self, e: &Expr) -> ControlFlow<()> {
        if self.skip.is_some() {
            return ControlFlow::Continue(());
        }
        if self.err {
            return ControlFlow::Break(());
        }
        match e {
            Expr::Identifier(_) | Expr::CompoundIdentifier(_) => {
                if let Some(parts) = bare_ref(e) {
                    match self.an.resolve(&parts) {
                        Ok(t) => {
                            let t = self.an.note(t);
                            self.add(t);
                        }
                        Err(_) => {
                            self.err = true;
                            return ControlFlow::Break(());
                        }
                    }
                }
            }
            // MySQL with ANSI_QUOTES reads "email" as a column; without, as a
            // string. If it names a column in scope, treat it as the column.
            Expr::Value(v) if self.an.kind == DbKind::MySql => {
                if let Value::DoubleQuotedString(s) = &v.value {
                    if let Some(t) = self.an.lookup(None, s) {
                        let t = self.an.note(t);
                        self.add(t);
                    }
                }
            }
            Expr::Wildcard(_) => {
                let t = self.an.all_rows_taint();
                let t = self.an.note(t);
                self.add(t);
            }
            Expr::QualifiedWildcard(n, _) => {
                let parts = name_parts(n);
                let t = parts
                    .last()
                    .and_then(|r| self.an.whole_row(r))
                    .unwrap_or_else(Taint::unknown);
                let t = self.an.note(t);
                self.add(t);
            }
            Expr::MatchAgainst { columns, .. } => {
                for c in columns {
                    let parts = name_parts(c);
                    match self.an.resolve(&parts) {
                        Ok(t) => {
                            let t = self.an.note(t);
                            self.add(t);
                        }
                        Err(_) => {
                            self.err = true;
                            return ControlFlow::Break(());
                        }
                    }
                }
            }
            Expr::Function(f) => {
                if self.function(f) {
                    self.skip = Some(e as *const Expr as usize);
                }
                if self.err {
                    return ControlFlow::Break(());
                }
            }
            // A lambda parameter is not a column of ours: resolution fails
            // closed (unknown) if it is used.
            _ => {}
        }
        ControlFlow::Continue(())
    }

    fn post_visit_expr(&mut self, e: &Expr) -> ControlFlow<()> {
        if self.skip == Some(e as *const Expr as usize) {
            self.skip = None;
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_query(&mut self, q: &Query) -> ControlFlow<()> {
        if self.skip.is_some() {
            return ControlFlow::Continue(());
        }
        match self.an.query(q) {
            Ok(out) => {
                for i in &out {
                    let t = match i {
                        Item::Col(c) => c.taint,
                        Item::Opq(o) => Taint {
                            masked: !o.names.is_empty(),
                            unknown: o.unknown,
                            ..Taint::default()
                        },
                    };
                    let t = self.an.note(t);
                    self.add(t);
                }
                self.skip = Some(q as *const Query as usize);
                ControlFlow::Continue(())
            }
            Err(_) => {
                self.err = true;
                ControlFlow::Break(())
            }
        }
    }

    fn post_visit_query(&mut self, q: &Query) -> ControlFlow<()> {
        if self.skip == Some(q as *const Query as usize) {
            self.skip = None;
        }
        ControlFlow::Continue(())
    }
}
