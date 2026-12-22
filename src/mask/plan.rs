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
//!
//! The same pass finds the uses of a masked column that would tell the
//! reader about its values without showing them (`Plan::refusal`). The rule:
//! a masked or unknown column may be a plain select-list item, or one side of
//! an equality between two masked base columns of different table
//! references. Every other use is a finding: filters, sort and group keys,
//! DISTINCT and set operations that compare it, table function arguments,
//! and any expression over it (an expression can fail for some values only,
//! and whether the query failed is visible). A query that cannot be analysed
//! is a finding too.
//!
//! Names are resolved pessimistically. Only a column that a visible relation
//! lists settles what a name means; a relation whose columns are not known,
//! an output alias of the same SELECT or of any enclosing one (SQLite reads
//! those from WHERE, GROUP BY, HAVING, ORDER BY, table function arguments
//! and every subquery inside them, before anything further out), a sibling
//! in FROM that may not be visible, and a later
//! entry of a WITH list are readings the database may or may not take, so
//! the search continues outwards and the result covers all of them. The
//! same holds for comparing names (`same_name`): two names that some
//! database takes for one are a possible match, and only a match this
//! database surely makes settles anything.

use super::functions::is_pure;
use super::rules::{MaskConfig, MaskFilters, MaskMode};
use crate::db::{SchemaInfo, TableKind, TableSpecial};
use crate::policy::DbKind;
use sqlparser::ast::{
    Distinct, Expr, FunctionArg, FunctionArgExpr, FunctionArguments, GroupByExpr, Ident, Join,
    JoinConstraint, JoinOperator, LimitClause, ObjectName, ObjectNamePart, OrderByKind, Query,
    Select, SelectItem, SelectItemQualifiedWildcardKind, SetExpr, SetOperator, SetQuantifier,
    ShowCreateObject, Statement, TableAlias, TableFactor, TableWithJoins, Value, Visit, Visitor,
    WildcardAdditionalOptions, With,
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
/// Most (sub)queries one statement may make us analyse. Recursive CTEs are
/// analysed several times and nest, so depth alone does not bound the work.
const MAX_QUERIES: usize = 20_000;
/// Whether a statement holds any expression or query.
fn has_expression(s: &Statement) -> bool {
    struct Any;
    impl Visitor for Any {
        type Break = ();
        fn pre_visit_expr(&mut self, _: &Expr) -> ControlFlow<()> {
            ControlFlow::Break(())
        }
        fn pre_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
            ControlFlow::Break(())
        }
    }
    s.visit(&mut Any).is_break()
}

/// The MySQL `SHOW` statements without a parser rule of their own that print
/// names and settings only.
const MYSQL_SHOW_METADATA: &[&[&str]] = &[
    &["engines"],
    &["storage", "engines"],
    &["plugins"],
    &["privileges"],
    &["charset"],
    &["character", "set"],
];

/// The `information_schema` relations that hold names, types and privileges
/// only. Others of that schema hold data: MySQL's `column_statistics` has
/// histograms of the values, `processlist` and `optimizer_trace` the SQL of
/// other sessions, `routines` and `triggers` source text. Those, and every
/// relation of `pg_catalog` (`pg_stats.most_common_vals`), are unknown like
/// any relation outside the loaded schema. `statistics` is left out too: its
/// CARDINALITY is close to `count(DISTINCT column)` for an indexed column.
const INFORMATION_SCHEMA_METADATA: &[&str] = &[
    "tables",
    "columns",
    "views",
    "schemata",
    "table_constraints",
    "key_column_usage",
    "referential_constraints",
    "check_constraints",
    "constraint_column_usage",
    "constraint_table_usage",
    "sequences",
    "character_sets",
    "collations",
    "collation_character_set_applicability",
    "engines",
    "table_privileges",
    "column_privileges",
    "schema_privileges",
    "user_privileges",
    "enabled_roles",
    "applicable_roles",
];
const UNMODELLED: &str =
    "it uses syntax the masking analysis does not follow, or is nested too deep";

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
    /// A statement that may be a query and could not be analysed (`why`).
    /// Under `mask_filters = "refuse"` it is not run: with every column
    /// masked, the number of rows would still answer a filter on a masked
    /// column that nobody checked.
    fn blind(cfg: &MaskConfig, why: &str) -> Self {
        let mut p = Plan::all();
        if cfg.filters == MaskFilters::Refuse {
            p.filter = Some(format!(
                "blocked: QueryWise could not analyse this statement ({why}), so it cannot tell \
                 whether it filters or sorts on a masked column. Make it simpler, or set \
                 mask_filters = \"allow\" in config.toml to run such statements with every \
                 column masked"
            ));
        }
        p
    }
    /// A SHOW statement that can print row data or the text of statements.
    fn show(cfg: &MaskConfig) -> Self {
        let mut p = Plan::all();
        if cfg.filters == MaskFilters::Refuse {
            p.filter = Some(
                "blocked: while columns are masked, only SHOW statements that print names and \
                 settings run (TABLES, COLUMNS, DATABASES, VARIABLES, STATUS, CREATE TABLE, ...), \
                 and only without a WHERE (LIKE 'pattern' is fine). This SHOW can print row \
                 data or the text of other statements, or filters on something QueryWise has \
                 not checked. Set mask_filters \
                 = \"allow\" in config.toml to run it with every column masked"
                    .to_string(),
            );
        }
        p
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
        return Plan::blind(cfg, "it is longer than 64 KiB");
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
        // Not parseable, several statements, or a kind of statement whose
        // rows we cannot place: masked whole. (The read-only policy refuses
        // the first two before they run.)
        Ok(Ok(None)) => Plan::all(),
        Ok(Err(_)) => Plan::blind(cfg, "the analysis failed"),
        Err(_) => Plan::blind(
            cfg,
            "the analysis thread could not start; it needs 256 MiB of address space",
        ),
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
    FOLD_UNQUOTED.with(|f| f.set(kind == DbKind::Postgres));
    let mut an = Analyzer::new(kind, catalog, cfg);
    let mode = match &statements[0] {
        Statement::Query(q) => match an.query(q) {
            Ok(out) => PlanMode::Segs(an.segs(out)),
            Err(Fail) => return Some(Plan::blind(cfg, UNMODELLED)),
        },
        Statement::Explain { statement, .. } => {
            // A plan holds no row data, but a masked column in its filters
            // is still a filter on a masked column.
            match statement.as_ref() {
                Statement::Query(q) => {
                    if an.query(q).is_err() {
                        return Some(Plan::blind(cfg, UNMODELLED));
                    }
                    if an.touched && kind != DbKind::Sqlite {
                        // PostgreSQL (ANALYZE, VERBOSE) and MySQL
                        // (FORMAT=JSON or TREE, rows of constant tables) can
                        // print values in a plan. SQLite prints its program,
                        // which holds the text of the query only.
                        an.flag_what(
                            "blocked: EXPLAIN of a query that reads a masked column (or one \
                             QueryWise cannot trace) is refused, because this database can \
                             print values in a plan. Set mask_filters = \"allow\" in \
                             config.toml to get the plan with every column masked",
                        );
                        PlanMode::All
                    } else {
                        PlanMode::Clear
                    }
                }
                _ => return None,
            }
        }
        // A SHOW with a WHERE is a query with a filter, and the filter can
        // hold a subquery on a masked column. Nothing here analyses it, so
        // any SHOW that carries an expression is not metadata. `LIKE
        // 'pattern'` is a string, not an expression, and passes.
        s @ (Statement::ShowTables { .. }
        | Statement::ShowColumns { .. }
        | Statement::ShowVariable { .. }
        | Statement::ShowVariables { .. }
        | Statement::ShowStatus { .. }
        | Statement::ShowCreate { .. }
        | Statement::ShowDatabases { .. }
        | Statement::ShowSchemas { .. }
        | Statement::ShowCollation { .. }
        | Statement::ShowCharset(_)
        | Statement::ShowFunctions { .. })
            if has_expression(s) =>
        {
            return Some(Plan::show(cfg));
        }
        // The parser reads every SHOW it has no rule for as a variable:
        // `SHOW ENGINE INNODB STATUS`, `SHOW BINLOG EVENTS`, `SHOW WARNINGS`,
        // `SHOW PROFILES`. On MySQL several of those print rows or the text
        // of statements, so only the forms known to print names and
        // settings pass. PostgreSQL's SHOW prints settings only.
        Statement::ShowVariable { variable } if kind == DbKind::MySql => {
            let words: Vec<String> = variable
                .iter()
                .map(|i| i.value.to_ascii_lowercase())
                .collect();
            let words: Vec<&str> = words.iter().map(String::as_str).collect();
            if !MYSQL_SHOW_METADATA.contains(&words.as_slice()) {
                return Some(Plan::show(cfg));
            }
            PlanMode::Clear
        }
        // The source of a routine, trigger or event is program text.
        Statement::ShowCreate { obj_type, .. }
            if !matches!(obj_type, ShowCreateObject::Table | ShowCreateObject::View) =>
        {
            return Some(Plan::show(cfg));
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
        | Statement::ShowCharset(_)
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
    /// Which table reference in the query a `base` column was read from
    /// (0: none). Two columns of the same reference are the same row.
    src: u32,
    /// Read from a column of an FTS3/FTS4 table that has a masked column.
    /// There `col MATCH 'secret:abc*'` searches `secret` whatever `col` is,
    /// so MATCH on such a column is refused.
    fts: bool,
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
            src: 0,
            fts: self.fts | o.fts,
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
            src: if self.src == o.src { self.src } else { 0 },
            fts: self.fts | o.fts,
        }
    }
    /// A reading that may not be the one the database takes (`maybe`) next
    /// to the one found further out: both count, and nothing is certain
    /// enough to be a join key.
    fn either(self, maybe: Taint) -> Taint {
        if maybe.is_clear() {
            Taint {
                base: false,
                src: 0,
                ..self
            }
        } else {
            self.union(maybe)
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
    /// Not returned by `*` (a hidden column of a SQLite virtual table).
    hidden: bool,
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
    /// Columns that only some of the tables the name can mean have (the same
    /// table name in two schemas): never enough to settle a name.
    some: Vec<Col>,
    /// SQLite: what the implicit `rowid` column of this relation shows, when
    /// we know. It is the INTEGER PRIMARY KEY column under another name, so
    /// it is as masked as the key. `None`: not a table whose key we know.
    /// `lookup` reads it like any other column of the relation.
    rowid: Option<Taint>,
}

#[derive(Debug, Default)]
struct Scope {
    rels: Vec<Relation>,
    /// A USING or NATURAL join is in this FROM: `*` merges columns, so it
    /// cannot be expanded by position.
    merged: bool,
    /// Relations from this index on may or may not be visible to what is
    /// being analysed (the siblings of a FROM subquery, the tables to the
    /// right of an ON clause). A name found there is one possible reading;
    /// the search goes on outwards and takes both.
    soft_from: Option<usize>,
    /// The output columns of this SELECT, once its list has been analysed.
    alias: Option<AliasCtx>,
    /// Until then: the lower-case names its list gives to expressions.
    pending: Vec<String>,
}

/// Names visible to ORDER BY / GROUP BY / HAVING besides the FROM columns.
#[derive(Debug, Clone, Default)]
struct AliasCtx {
    named: Vec<(String, Taint)>,
    /// Output column by position (`ORDER BY 2`); `None` when positions are
    /// not known.
    pos: Option<Vec<Taint>>,
}

/// One name of a WITH list that is in scope.
#[derive(Debug)]
struct Cte {
    name: String,
    out: Out,
    /// Not visible right now: a CTE that is not recursive does not see
    /// itself, so its name means whatever it meant outside.
    hidden: bool,
    /// Something read it since this was last cleared.
    used: bool,
}

/// Work on a FROM clause that waits until every relation of it is known.
enum Deferred<'s> {
    /// A join condition, and how many relations were in scope where it is
    /// written.
    On(&'s Expr, usize, &'static str),
    /// The arguments of the table function that is relation number `.1`.
    Args(&'s [FunctionArg], usize),
    /// The same for UNNEST.
    Exprs(&'s [Expr], usize),
}

#[derive(Debug)]
struct Fail;
type R<T> = Result<T, Fail>;

struct Analyzer<'a> {
    kind: DbKind,
    catalog: Option<&'a SchemaInfo>,
    cfg: &'a MaskConfig,
    scopes: Vec<Scope>,
    ctes: Vec<Cte>,
    next_src: u32,
    /// Queries analysed so far, re-analysis of recursive CTEs included.
    work: usize,
    depth: usize,
    finding: Option<String>,
    touched: bool,
}

thread_local! {
    /// PostgreSQL folds an identifier written without quotes to lower case
    /// before it looks it up. Set for the analysis thread in `analyse`.
    static FOLD_UNQUOTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// An identifier as the database will look it up.
fn ident(i: &Ident) -> String {
    if i.quote_style.is_none() && FOLD_UNQUOTED.with(|f| f.get()) {
        i.value.to_ascii_lowercase()
    } else {
        i.value.clone()
    }
}

fn part_str(p: &ObjectNamePart) -> String {
    match p {
        ObjectNamePart::Identifier(i) => ident(i),
        ObjectNamePart::Function(f) => ident(&f.name),
    }
}

fn name_parts(n: &ObjectName) -> Vec<String> {
    n.0.iter().map(part_str).collect()
}

/// A bare column reference: `a` or `t.a`, not parenthesised.
fn bare_ref(e: &Expr) -> Option<Vec<String>> {
    match e {
        Expr::Identifier(i) => Some(vec![ident(i)]),
        Expr::CompoundIdentifier(v) => Some(v.iter().map(ident).collect()),
        _ => None,
    }
}

/// Whether two names are the same name to the database.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Same {
    No,
    /// Under some way of comparing names that a database we may face uses,
    /// but not surely under the one this database uses.
    Maybe,
    Sure,
}

/// Compares a name in the query with a candidate (`relation`: table names
/// and aliases, else column names).
///
/// The databases differ: SQLite ignores the case of ASCII letters only, so
/// `"É"` and `"é"` are two names; PostgreSQL compares exactly once unquoted
/// names are folded (`ident`); MySQL ignores case and accents in column
/// names, and compares table aliases exactly on some systems. `Sure` is only
/// given when this database surely takes the two for one name; `Maybe` when
/// any of these ways of comparing would. A `Sure` candidate settles what a
/// name means, a `Maybe` one is only one more reading.
fn same_name(kind: DbKind, a: &str, b: &str, relation: bool) -> Same {
    let ascii = a.eq_ignore_ascii_case(b);
    let sure = match kind {
        DbKind::Sqlite => ascii,
        DbKind::Postgres => a == b,
        DbKind::MySql if relation => a == b,
        DbKind::MySql => ascii && a.is_ascii() && b.is_ascii(),
    };
    if sure {
        return Same::Sure;
    }
    if a.is_ascii() && b.is_ascii() {
        // Every way of comparing agrees on ASCII up to letter case.
        return if ascii { Same::Maybe } else { Same::No };
    }
    let loose = ascii
        || a.to_lowercase() == b.to_lowercase()
        || a.to_uppercase() == b.to_uppercase()
        // Accent-insensitive collations: nothing short of the collation
        // itself says which names outside ASCII are equal.
        || (kind == DbKind::MySql && !(a.is_ascii() && b.is_ascii()));
    if loose {
        Same::Maybe
    } else {
        Same::No
    }
}

/// `x` for a name of the form `x:N`, which is what SQLite calls the second
/// and later of several output columns named `x`.
fn numbered_base(name: &str) -> Option<&str> {
    let (base, n) = name.rsplit_once(':')?;
    (!n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).then_some(base)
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
            next_src: 0,
            work: 0,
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

    /// A finding with its own text.
    fn flag_what(&mut self, message: &str) {
        self.touched = true;
        if self.finding.is_none() {
            self.finding = Some(message.to_string());
        }
    }

    /// How a call names its function: the name to look up (lower case where
    /// the database ignores case), the full dotted name in lower case for
    /// `mask_trusted_functions`, and whether the name can be a built-in at
    /// all. A schema-qualified name is the built-in only in the database's
    /// own schema (`pg_catalog`); `public.lower` or `myschema.md5` is
    /// somebody's function, whatever it is called.
    fn function_name(&self, name: &ObjectName) -> (String, String, bool) {
        let parts = name_parts(name);
        let full = parts.join(".").to_ascii_lowercase();
        let last = parts.last().cloned().unwrap_or_default();
        // PostgreSQL folds unquoted names itself (`ident`); a quoted "Lower"
        // is not `lower` there. The others ignore the case of function names.
        let last = if self.kind == DbKind::Postgres {
            last
        } else {
            last.to_ascii_lowercase()
        };
        let built_in_scope = match parts.len() {
            1 => true,
            2 => self.kind == DbKind::Postgres && parts[0] == "pg_catalog",
            _ => false,
        };
        (last, full, built_in_scope)
    }

    fn flag(&mut self, what: &str) {
        self.touched = true;
        if self.finding.is_none() {
            self.finding = Some(format!(
                "blocked: a masked column (or one QueryWise cannot trace) cannot be used in \
                 {what}: the rows that come back, their order, or an error would tell the reader \
                 about its values. It can only be selected as it is, and it comes back masked. \
                 Set mask_filters = \"allow\" in config.toml to turn this check off"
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
        let (columns, functions) = self.visit_parts(node)?;
        Ok(self.note(columns.union(functions)))
    }

    /// The taint of `node` in two parts: what comes from the columns,
    /// relations and subqueries it reads, and what comes only from calling a
    /// function that is not known to be pure.
    fn visit_parts<V: Visit>(&mut self, node: &V) -> R<(Taint, Taint)> {
        let mut w = Walker {
            an: self,
            taint: Taint::default(),
            functions: Taint::default(),
            skip: None,
            err: false,
        };
        let _ = node.visit(&mut w);
        if w.err {
            return Err(Fail);
        }
        let (columns, functions) = (w.taint, w.functions);
        self.note(columns);
        self.note(functions);
        Ok((columns, functions))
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

    /// `e` filters rows (WHERE, ON, ...). `a.x = b.y` between two masked
    /// columns, each a plain copy of a column of a different table reference,
    /// only says which rows pair up, which is what a join is, so a conjunct
    /// like that is let through. Everything else that touches a masked or
    /// unknown column is a finding. (A clear column on one side is not let
    /// through: selecting it would show the masked value it matched.)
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
                if !(l.is_clear() && r.is_clear() || join_key(l, r)) {
                    self.flag(what);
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
        Ok(found.unwrap_or_else(Taint::unknown))
    }

    /// `name` is a name this database has for a column no schema lists:
    /// SQLite's row id (`rowid`, `_rowid_`, `oid`), MySQL's `_rowid` (the
    /// single integer PRIMARY KEY or UNIQUE NOT NULL column).
    fn is_rowid_name(&self, name: &str) -> bool {
        let l = name.to_ascii_lowercase();
        match self.kind {
            DbKind::Sqlite => matches!(l.as_str(), "rowid" | "_rowid_" | "oid"),
            DbKind::MySql => l == "_rowid",
            DbKind::Postgres => false,
        }
    }

    fn same(&self, a: &str, b: &str, relation: bool) -> Same {
        same_name(self.kind, a, b, relation)
    }

    /// What `name` (or `qualifier.name`) can refer to, innermost scope first.
    ///
    /// Only one thing settles the search: a column that a relation lists
    /// under a name this database surely takes for `name`, in a relation
    /// that is surely visible and, for a qualified name, surely the one the
    /// qualifier means. Everything else is a reading the database may or may
    /// not take, so it is kept and the search goes on outwards:
    ///
    /// - a column or relation whose name is the same only under some other
    ///   way of comparing names (`Same::Maybe`);
    /// - a relation whose columns we cannot list (it may not have the column);
    /// - a relation the qualifier names that lists no such column, and a
    ///   name of SQLite's `x:N` form next to a column `x`: we do not model
    ///   what that means, so it is unknown;
    /// - SQLite's implicit `rowid` column of a table (it may be WITHOUT ROWID);
    /// - an output alias (only some clauses and dialects see those);
    /// - a relation that may not be visible from here (`Scope::soft_from`).
    ///
    /// The result covers every reading, so a name is never clearer than the
    /// least clear thing it can mean.
    fn lookup(&self, qualifier: Option<&str>, name: &str) -> Option<Taint> {
        let mut soft: Vec<Taint> = Vec::new();
        let maybe = |t: Taint, soft: &mut Vec<Taint>| {
            if !soft.contains(&t) {
                soft.push(t);
            }
        };
        // Several readings together: nothing is certain enough to be a join
        // key, and only a single one keeps its mode.
        let fold = |soft: &[Taint]| -> Option<Taint> {
            let (first, rest) = soft.split_first()?;
            let first = Taint {
                base: false,
                src: 0,
                ..*first
            };
            Some(rest.iter().fold(first, |a, b| a.union(*b)))
        };
        let base = numbered_base(name);
        let rowid = self.is_rowid_name(name);
        for scope in self.scopes.iter().rev() {
            let mut hit: Option<Taint> = None;
            let add = |t: Taint, hit: &mut Option<Taint>| {
                *hit = Some(match *hit {
                    Some(h) => h.same_name(t),
                    None => t,
                });
            };
            for (i, rel) in scope.rels.iter().enumerate() {
                let mut certain = scope.soft_from.is_none_or(|from| i < from);
                if let Some(q) = qualifier {
                    match self.same(&rel.name, q, true) {
                        Same::No => continue,
                        Same::Maybe => certain = false,
                        Same::Sure => {}
                    }
                }
                let mut found = false;
                for c in &rel.cols {
                    match self.same(&c.name, name, false) {
                        Same::No => {
                            if base.is_some_and(|b| self.same(&c.name, b, false) != Same::No) {
                                maybe(Taint::unknown(), &mut soft);
                                found = true;
                            }
                        }
                        Same::Sure if certain => {
                            add(c.taint, &mut hit);
                            found = true;
                        }
                        _ => {
                            maybe(c.taint, &mut soft);
                            found = true;
                        }
                    }
                }
                // Columns only some of the tables this name can mean have.
                for c in &rel.some {
                    if self.same(&c.name, name, false) != Same::No {
                        maybe(c.taint, &mut soft);
                        found = true;
                    }
                }
                if let Some(o) = &rel.opq {
                    maybe(self.opq_taint(o, name), &mut soft);
                    found = true;
                }
                // SQLite: every table has a column `rowid` (`_rowid_`, `oid`)
                // unless it has a real column of that name or is WITHOUT
                // ROWID. We do not know the latter, and a subquery or view
                // has none, so this is never more than one reading: the
                // name may as well belong to a table further out. It shows
                // what the INTEGER PRIMARY KEY shows (`Relation::rowid`);
                // of anything that is not a table we know, it is unknown.
                if rowid && !found {
                    maybe(rel.rowid.unwrap_or_else(Taint::unknown), &mut soft);
                    found = true;
                }
                if !found && qualifier.is_some() {
                    // The qualifier names this relation and we know no such
                    // column of it: not something to guess around.
                    maybe(Taint::unknown(), &mut soft);
                }
            }
            // The output aliases of this SELECT. They stay readable from
            // every subquery inside it, however deep: SQLite looks at them
            // right after the tables of the same SELECT and before anything
            // further out.
            if qualifier.is_none() {
                match &scope.alias {
                    Some(ctx) => {
                        for (n, t) in &ctx.named {
                            if self.same(n, name, false) != Same::No {
                                maybe(*t, &mut soft);
                            } else if base.is_some_and(|b| self.same(n, b, false) != Same::No) {
                                maybe(Taint::unknown(), &mut soft);
                            }
                        }
                    }
                    // Not analysed yet (we are inside this SELECT's own
                    // list or table function arguments). A table of the same
                    // SELECT wins over its alias; without one, the name may
                    // be the alias, whose taint is not known yet.
                    None => {
                        if hit.is_none()
                            && scope.pending.iter().any(|p| {
                                self.same(p, name, false) != Same::No
                                    || base.is_some_and(|b| self.same(p, b, false) != Same::No)
                            })
                        {
                            maybe(Taint::unknown(), &mut soft);
                        }
                    }
                }
            }
            if let Some(h) = hit {
                // An output alias that is this very column is no second
                // reading.
                if h.src != 0 && soft.iter().all(|s| *s == h) {
                    return Some(h);
                }
                return Some(match fold(&soft) {
                    Some(s) => h.either(s),
                    None => h,
                });
            }
        }
        fold(&soft)
    }

    /// A column called `name` in a relation whose columns we cannot list,
    /// if it has one.
    fn opq_taint(&self, o: &Opq, name: &str) -> Taint {
        if o.unknown {
            return Taint::unknown();
        }
        // `email:1` is a second column called `email`.
        for n in [Some(name), numbered_base(name)].into_iter().flatten() {
            if o.names.iter().any(|m| self.same(m, n, false) != Same::No) {
                return Taint {
                    masked: true,
                    ..Taint::default()
                };
            }
            if let Some(m) = self.cfg.mode_for_name(n) {
                return Taint {
                    masked: true,
                    direct: if n == name { Some(m) } else { None },
                    ..Taint::default()
                };
            }
        }
        Taint::default()
    }

    /// `u` where `u` is a relation alias: every column of it.
    fn whole_row(&self, name: &str) -> Option<Taint> {
        let mut soft: Option<Taint> = None;
        for scope in self.scopes.iter().rev() {
            let mut hit: Option<Taint> = None;
            for (i, rel) in scope.rels.iter().enumerate() {
                let same = self.same(&rel.name, name, true);
                if same == Same::No {
                    continue;
                }
                let t = self.rel_taint(rel);
                if same == Same::Sure && scope.soft_from.is_none_or(|from| i < from) {
                    hit = Some(hit.unwrap_or_default().union(t));
                } else {
                    // Maybe not this relation, or not visible from here: see
                    // `lookup`.
                    soft = Some(soft.unwrap_or_default().union(t));
                }
            }
            if let Some(h) = hit {
                return Some(h.union(soft.unwrap_or_default()));
            }
        }
        soft
    }

    fn rel_taint(&self, rel: &Relation) -> Taint {
        let mut t = Taint::default();
        for c in rel.cols.iter().chain(&rel.some) {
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
        self.work += 1;
        if self.depth > MAX_QUERY_DEPTH || self.work > MAX_QUERIES {
            self.depth -= 1;
            return Err(Fail);
        }
        let cte_mark = self.ctes.len();
        let r = self.query_inner(q);
        self.ctes.truncate(cte_mark);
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
            self.with_list(w)?;
        }
        match body.as_ref() {
            SetExpr::Select(s) => self.select(s, Some(q)),
            other => {
                let out = self.set_expr(other)?;
                // ORDER BY and LIMIT of a compound query see its output
                // columns and no table: a scope with aliases only.
                self.scopes.push(Scope {
                    alias: Some(alias_ctx_of(&out)),
                    ..Scope::default()
                });
                let r = self.tail(q);
                self.scopes.pop();
                r?;
                Ok(out)
            }
        }
    }

    /// Binds the names of a WITH list.
    ///
    /// Which sibling a CTE body may read differs by database: SQLite lets it
    /// read any name of the list, also a later one, and itself without the
    /// RECURSIVE keyword; PostgreSQL does the same under RECURSIVE; otherwise
    /// only earlier names are visible. A name read as the catalog table when
    /// the database reads the CTE is a leak, so every name of the list is
    /// bound before any body is analysed. A later sibling is bound as
    /// unknown (masked). The body's own name is bound to itself where the
    /// database allows recursion, and left to mean what it meant outside
    /// where it does not.
    fn with_list(&mut self, w: &With) -> R<()> {
        let first = self.ctes.len();
        for cte in &w.cte_tables {
            self.ctes.push(Cte {
                name: ident(&cte.alias.name),
                out: vec![Item::Opq(Opq {
                    unknown: true,
                    names: vec![],
                })],
                hidden: false,
                used: false,
            });
        }
        for (i, cte) in w.cte_tables.iter().enumerate() {
            let slot = first + i;
            let out = if w.recursive || self.kind == DbKind::Sqlite {
                self.recursive_cte(slot, &cte.alias, &cte.query)?
            } else {
                self.ctes[slot].hidden = true;
                let r = self.query(&cte.query);
                self.ctes[slot].hidden = false;
                rename(r?, &cte.alias)?
            };
            self.ctes[slot].out = out;
        }
        Ok(())
    }

    fn recursive_cte(&mut self, slot: usize, alias: &TableAlias, q: &Query) -> R<Out> {
        // Round 0 binds the name to "something clear of unknown width"; each
        // later round binds it to what the last round produced, until the
        // taints stop changing.
        let mut bound: Out = vec![Item::Opq(Opq::default())];
        for _ in 0..MAX_CTE_ROUNDS {
            self.ctes[slot].out = bound.clone();
            self.ctes[slot].used = false;
            let out = rename(self.query(q)?, alias)?;
            // A body that never read its own name gives the same answer
            // whatever the name was bound to.
            if !self.ctes[slot].used || same_taints(&out, &bound) {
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
                set_quantifier,
                right,
            } => {
                let l = self.set_expr(left)?;
                let r = self.set_expr(right)?;
                let combined = combine_set(l, r);
                // Only UNION ALL compares nothing. Every other form drops or
                // keeps rows by comparing them (and SQLite sorts to do it), so
                // which rows come back, and in what order, depends on the
                // values.
                let keeps_all = matches!(op, SetOperator::Union)
                    && matches!(
                        set_quantifier,
                        SetQuantifier::All | SetQuantifier::AllByName
                    );
                if !keeps_all && any_tainted(&combined) {
                    self.flag("UNION, INTERSECT or EXCEPT (only UNION ALL compares nothing)");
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
                        let t = self.item(e)?;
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
        // SQLite reads `(2)`, `+2` and `2 COLLATE nocase` as position 2 too
        // (checked against real SQLite), so look through all of them. The
        // other dialects treat them as constants; reading them as a position
        // only makes us stricter.
        let mut e = e;
        loop {
            e = match e {
                Expr::Nested(i) => i,
                Expr::UnaryOp {
                    op: sqlparser::ast::UnaryOperator::Plus | sqlparser::ast::UnaryOperator::Minus,
                    expr,
                } => expr,
                Expr::Collate { expr, .. } => expr,
                _ => break,
            };
        }
        let Expr::Value(v) = e else { return None };
        // SQLite also reads a hex literal (`0x2`) as a position; sqlparser
        // parses it as a hex string, the same node as the blob `X'02'`, so
        // that is refused too (harmless). A decimal with a point or exponent
        // (`2.0`, `2e0`) is a plain constant in SQLite. Any other number we
        // can't read is treated as a possible position.
        let i: usize = match &v.value {
            Value::HexStringLiteral(h) => usize::from_str_radix(h, 16).unwrap_or(usize::MAX),
            Value::Number(n, _) => match n.strip_prefix("0x").or_else(|| n.strip_prefix("0X")) {
                Some(h) => usize::from_str_radix(h, 16).unwrap_or(usize::MAX),
                None if n.contains(['.', 'e', 'E']) => return None,
                None => n.parse().unwrap_or(usize::MAX),
            },
            _ => return None,
        };
        let ctx = self.scopes.last()?.alias.as_ref()?;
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
        self.scopes.push(Scope {
            pending: pending_aliases(projection),
            ..Scope::default()
        });
        let r = (|| -> R<Out> {
            let mut later: Vec<Deferred> = Vec::new();
            for twj in from {
                self.table_with_joins(twj, &mut later)?;
            }
            // Table function arguments and join conditions are judged with
            // the whole FROM clause known: SQLite lets them name a table
            // written further right.
            self.table_function_args(&later)?;
            let out = self.projection(projection)?;
            // SQLite also reads output aliases in WHERE, ON and GROUP BY, and
            // in every subquery inside them, so from here on a name can mean
            // an output column as well. The aliases stay on the scope until
            // this SELECT is done.
            self.scopes.last_mut().ok_or(Fail)?.alias = Some(alias_ctx_of(&out));
            for d in &later {
                if let Deferred::On(e, visible, what) = d {
                    self.with_soft(*visible, |an| an.flag_expr(e, what))?;
                }
            }
            match distinct {
                None | Some(Distinct::All) => {}
                Some(Distinct::Distinct) => {
                    if any_tainted(&out) {
                        self.flag("SELECT DISTINCT");
                    }
                }
                Some(Distinct::On(exprs)) => {
                    for e in exprs {
                        self.flag_visit(e, "DISTINCT ON")?;
                    }
                }
            }
            if let Some(e) = prewhere {
                self.flag_expr(e, "WHERE")?;
            }
            if let Some(e) = selection {
                self.flag_expr(e, "WHERE")?;
            }
            match group_by {
                GroupByExpr::All(_) => {
                    if any_tainted(&out) {
                        self.flag("GROUP BY");
                    }
                }
                GroupByExpr::Expressions(exprs, modifiers) => {
                    for e in exprs {
                        self.group_expr(e)?;
                    }
                    self.flag_visit(modifiers, "GROUP BY")?;
                }
            }
            for e in cluster_by.iter().chain(distribute_by.iter()) {
                self.flag_visit(e, "CLUSTER BY")?;
            }
            for oe in sort_by {
                self.flag_visit(&oe.expr, "SORT BY")?;
            }
            if let Some(e) = having {
                self.flag_visit(e, "HAVING")?;
            }
            if let Some(e) = qualify {
                self.flag_visit(e, "QUALIFY")?;
            }
            for w in named_window {
                self.flag_visit(w, "a WINDOW definition")?;
            }
            if let Some(q) = tail_of {
                self.tail(q)?;
            }
            Ok(out)
        })();
        self.scopes.pop();
        r
    }

    /// Runs `f` while the relations of the innermost FROM from number
    /// `visible` on only may be visible (see `Scope::soft_from`).
    fn with_soft<T>(&mut self, visible: usize, f: impl FnOnce(&mut Self) -> R<T>) -> R<T> {
        let Some(scope) = self.scopes.last_mut() else {
            return Err(Fail);
        };
        let saved = scope.soft_from.replace(visible);
        let r = f(self);
        if let Some(scope) = self.scopes.last_mut() {
            scope.soft_from = saved;
        }
        r
    }

    /// The arguments of every table function of the innermost FROM. One that
    /// reads a masked column decides which rows there are (`json_each` of a
    /// CASE over the column is a filter), so that is a finding, and what the
    /// function returns is unknown. One function can read another's output,
    /// in either order, so all of them are unknown then.
    fn table_function_args(&mut self, later: &[Deferred]) -> R<()> {
        let mut functions = Vec::new();
        let mut tainted = false;
        for d in later {
            let (t, idx) = match d {
                Deferred::On(..) => continue,
                Deferred::Args(args, idx) => {
                    let mut t = Taint::default();
                    for a in *args {
                        t = t.union(self.with_soft(*idx, |an| an.visit_taint(a))?);
                    }
                    (t, *idx)
                }
                Deferred::Exprs(exprs, idx) => {
                    let mut t = Taint::default();
                    for e in *exprs {
                        t = t.union(self.with_soft(*idx, |an| an.visit_taint(e))?);
                    }
                    (t, *idx)
                }
            };
            functions.push(idx);
            tainted |= !t.is_clear();
        }
        if tainted {
            self.flag("the arguments of a table function");
            let scope = self.scopes.last_mut().ok_or(Fail)?;
            for idx in functions {
                if let Some(o) = scope.rels.get_mut(idx).and_then(|r| r.opq.as_mut()) {
                    o.unknown = true;
                }
            }
        }
        Ok(())
    }

    /// GROUP BY: rows that share a value land in one group, and SQLite
    /// returns the groups in the order of the key, so grouping on a masked
    /// column, on an alias of one or on its position is a finding.
    fn group_expr(&mut self, e: &Expr) -> R<()> {
        if let Some(t) = self.positional(e) {
            if !t.is_clear() {
                self.flag("GROUP BY");
            }
            return Ok(());
        }
        self.flag_visit(e, "GROUP BY")
    }

    /// One expression of a select list or VALUES row.
    ///
    /// A masked or unknown column may be selected as it is: `email`,
    /// `(u.email)`, a whole row, or a scalar subquery (whose own select list
    /// is held to the same rule). Anything computed from one is a finding,
    /// although its output would be masked: an expression can fail for some
    /// values and not for others (`CASE WHEN email LIKE 'b%' THEN
    /// abs(-9223372036854775808) END`, an invalid cast, `json(email)`), and
    /// whether the query failed is visible. An aggregate over the column also
    /// decides which row SQLite takes the bare columns next to it from.
    fn item(&mut self, e: &Expr) -> R<Taint> {
        let mut peeled = e;
        while let Expr::Nested(inner) = peeled {
            peeled = inner;
        }
        if let Some(parts) = bare_ref(peeled) {
            let t = self.resolve(&parts)?;
            return Ok(self.note(t));
        }
        let (columns, functions) = self.visit_parts(e)?;
        if !columns.is_clear() && !matches!(peeled, Expr::Subquery(_)) {
            self.flag(
                "an expression (a function, an aggregate, a cast, an operator, CASE or a \
                 window)",
            );
        }
        Ok(self.note(columns.union(functions)))
    }

    fn projection(&mut self, items: &[SelectItem]) -> R<Out> {
        let mut out: Out = Vec::new();
        for item in items {
            match item {
                SelectItem::UnnamedExpr(e) => {
                    let t = self.item(e)?;
                    let parts = bare_ref(e);
                    let plain = match &parts {
                        // SQLite reports the row id under the name of the
                        // INTEGER PRIMARY KEY column when there is one, so
                        // its header cannot be checked.
                        Some(p) if p.last().is_some_and(|n| self.is_rowid_name(n)) => None,
                        Some(p) => p.last().cloned(),
                        None => None,
                    };
                    let name = parts
                        .and_then(|p| p.last().cloned())
                        .unwrap_or_else(|| "?column?".into());
                    out.push(Item::Col(OutCol {
                        name,
                        taint: t,
                        plain,
                    }));
                }
                SelectItem::ExprWithAlias { expr, alias } => {
                    let t = self.item(expr)?;
                    out.push(Item::Col(OutCol {
                        name: ident(alias),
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
                            self.star(Some(rel), &mut out)?;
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
        let kind = self.kind;
        let how = |r: &Relation| match &rel {
            Some(q) => same_name(kind, &r.name, q, true),
            None => Same::Sure,
        };
        // `q.*` where it is not sure which relations `q` means: no telling
        // which columns come back.
        let unsure = scope.rels.iter().any(|r| how(r) == Same::Maybe);
        let rels: Vec<Relation> = scope
            .rels
            .iter()
            .filter(|r| how(r) == Same::Sure)
            .cloned()
            .collect();
        if rel.is_some() && (rels.is_empty() || unsure) {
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
            if r.opq.is_none() && r.some.is_empty() {
                for c in r.cols.iter().filter(|c| !c.hidden) {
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
                o.unknown |= !r.some.is_empty();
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

    fn table_with_joins<'s>(
        &mut self,
        t: &'s TableWithJoins,
        later: &mut Vec<Deferred<'s>>,
    ) -> R<()> {
        self.factor(&t.relation, later)?;
        for j in &t.joins {
            self.join(j, later)?;
        }
        Ok(())
    }

    fn join<'s>(&mut self, j: &'s Join, later: &mut Vec<Deferred<'s>>) -> R<()> {
        let Join {
            relation,
            global: _,
            join_operator,
        } = j;
        let left = self.scopes.last().ok_or(Fail)?.rels.len();
        self.factor(relation, later)?;
        let visible = self.scopes.last().ok_or(Fail)?.rels.len();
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
                later.push(Deferred::On(match_condition, visible, "a JOIN condition"));
                Some(constraint)
            }
            JoinOperator::CrossApply
            | JoinOperator::OuterApply
            | JoinOperator::ArrayJoin
            | JoinOperator::LeftArrayJoin
            | JoinOperator::InnerArrayJoin => None,
        };
        match constraint {
            Some(JoinConstraint::On(e)) => {
                later.push(Deferred::On(e, visible, "a JOIN condition"));
            }
            Some(JoinConstraint::Using(cols) | JoinConstraint::UsingAlias(cols, _)) => {
                for c in cols {
                    let name = name_parts(c).last().cloned().ok_or(Fail)?;
                    self.using_column(&name, left);
                }
                if let Some(s) = self.scopes.last_mut() {
                    s.merged = true;
                }
            }
            Some(JoinConstraint::Natural) => {
                self.natural_join(left);
                if let Some(s) = self.scopes.last_mut() {
                    s.merged = true;
                }
            }
            Some(JoinConstraint::None) | None => {}
        }
        Ok(())
    }

    /// `USING (name)` is `left.name = right.name`: held to the same rule as
    /// an equality in ON. `left` is how many relations the left side has.
    fn using_column(&mut self, name: &str, left: usize) {
        let Some(scope) = self.scopes.last() else {
            return;
        };
        let mut sides = [Vec::new(), Vec::new()];
        let mut unlisted = false;
        for (i, rel) in scope.rels.iter().enumerate() {
            let side = &mut sides[usize::from(i >= left)];
            for c in rel.cols.iter().chain(&rel.some) {
                match self.same(&c.name, name, false) {
                    Same::No => {}
                    Same::Sure => side.push(c.taint),
                    // Maybe this column, maybe not: no join key.
                    Same::Maybe => {
                        unlisted = true;
                        side.push(c.taint);
                    }
                }
            }
            unlisted |= !rel.some.is_empty();
            if let Some(o) = &rel.opq {
                unlisted = true;
                side.push(self.opq_taint(o, name));
            }
            // `USING (rowid)`, `USING (_rowid)`: the implicit column, if the
            // database takes it. Never a join key.
            if self.is_rowid_name(name) {
                unlisted = true;
                side.push(rel.rowid.unwrap_or_else(Taint::unknown));
            }
        }
        let all: Vec<Taint> = sides.iter().flatten().copied().collect();
        if all.iter().all(Taint::is_clear) {
            return;
        }
        // The join reads the column, whether or not it is let through:
        // `USING (email)` is `ON a.email = b.email`.
        self.touched = true;
        // A relation whose columns we cannot list may hold a clear column of
        // that name; then the join would show what the masked one equals.
        let ok = !unlisted
            && !sides[0].is_empty()
            && !sides[1].is_empty()
            && all
                .iter()
                .enumerate()
                .all(|(i, a)| all[i + 1..].iter().all(|b| join_key(*a, *b)));
        if !ok {
            self.flag("a JOIN ... USING or NATURAL JOIN with a column that is not masked too");
        }
    }

    /// NATURAL JOIN: USING over every name the two sides share.
    fn natural_join(&mut self, left: usize) {
        let Some(scope) = self.scopes.last() else {
            return;
        };
        if scope
            .rels
            .iter()
            .any(|r| r.opq.is_some() || !r.some.is_empty())
        {
            // The shared names are not known: any masked column may be one.
            let tainted = scope.rels.iter().any(|r| !self.rel_taint(r).is_clear());
            if tainted {
                self.flag("a NATURAL JOIN with a relation whose columns are not known");
            }
            return;
        }
        let (l, r) = scope.rels.split_at(left.min(scope.rels.len()));
        let kind = self.kind;
        let shared: Vec<String> = l
            .iter()
            .flat_map(|rel| rel.cols.iter())
            .filter(|c| {
                r.iter()
                    .flat_map(|rel| rel.cols.iter())
                    .any(|d| same_name(kind, &c.name, &d.name, false) != Same::No)
            })
            .map(|c| c.name.clone())
            .collect();
        for n in shared {
            self.using_column(&n, left);
        }
    }

    fn push_rel(&mut self, rel: Relation) -> R<usize> {
        let rels = &mut self.scopes.last_mut().ok_or(Fail)?.rels;
        rels.push(rel);
        Ok(rels.len() - 1)
    }

    fn alias_name(alias: &Option<TableAlias>, default: &str) -> String {
        match alias {
            Some(a) => ident(&a.name),
            None => default.to_string(),
        }
    }

    /// A relation we cannot follow at all.
    fn unknown_factor(&mut self, alias: &Option<TableAlias>) -> R<()> {
        self.touched = true;
        self.push_rel(Relation {
            name: Self::alias_name(alias, ""),
            cols: vec![],
            opq: Some(Opq {
                unknown: true,
                names: vec![],
            }),
            trusted: false,
            some: vec![],
            rowid: None,
        })?;
        Ok(())
    }

    /// A table function: what it returns is clean if the function is known
    /// and, as `table_function_args` checks later, its arguments are.
    fn function_factor(
        &mut self,
        name: &ObjectName,
        last: &str,
        alias: &Option<TableAlias>,
    ) -> R<usize> {
        let (_, full, built_in_scope) = self.function_name(name);
        // SQLite's table-valued functions are modules of the connection, not
        // objects of a schema: `main.json_each(...)` is `json_each(...)`.
        let parts = name_parts(name);
        let built_in_scope = built_in_scope
            || (self.kind == DbKind::Sqlite
                && parts.len() == 2
                && (parts[0].eq_ignore_ascii_case("main")
                    || parts[0].eq_ignore_ascii_case("temp")));
        let unknown = !(built_in_scope && crate::policy::is_allowed_table_function(last))
            && !self.cfg.trusted_functions.contains(&full);
        self.touched |= unknown;
        self.push_rel(Relation {
            name: Self::alias_name(alias, last),
            cols: vec![],
            opq: Some(Opq {
                unknown,
                names: vec![],
            }),
            trusted: false,
            some: vec![],
            rowid: None,
        })
    }

    fn factor<'s>(&mut self, f: &'s TableFactor, later: &mut Vec<Deferred<'s>>) -> R<()> {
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
                    let idx = self.function_factor(name, &last, alias)?;
                    later.push(Deferred::Args(&a.args, idx));
                    return Ok(());
                }
                let mut rel = self.table_relation(&parts)?;
                rel.name = Self::alias_name(alias, &last);
                if let Some(a) = alias {
                    rel = rename_relation(rel, a);
                }
                self.push_rel(rel)?;
                Ok(())
            }
            TableFactor::Derived {
                lateral,
                subquery,
                alias,
                sample: _,
            } => {
                // Without LATERAL a FROM subquery does not see the tables
                // next to it: a name in it that one of them has may as well
                // belong to an outer query.
                let out = if *lateral {
                    self.query(subquery)?
                } else {
                    self.with_soft(0, |an| an.query(subquery))?
                };
                let out = match alias {
                    Some(a) => rename(out, a)?,
                    None => out,
                };
                let name = Self::alias_name(alias, "");
                let rel = relation_of(name, &out);
                self.push_rel(rel)?;
                Ok(())
            }
            TableFactor::NestedJoin {
                table_with_joins,
                alias: _,
            } => self.table_with_joins(table_with_joins, later),
            TableFactor::Function {
                lateral: _,
                name,
                args,
                with_ordinality: _,
                alias,
            } => {
                let parts = name_parts(name);
                let last = parts.last().cloned().ok_or(Fail)?;
                let idx = self.function_factor(name, &last, alias)?;
                later.push(Deferred::Args(args, idx));
                Ok(())
            }
            TableFactor::UNNEST {
                alias,
                array_exprs,
                with_offset: _,
                with_offset_alias: _,
                with_ordinality: _,
            } => {
                let idx = self.push_rel(Relation {
                    name: Self::alias_name(alias, "unnest"),
                    cols: vec![],
                    opq: Some(Opq::default()),
                    trusted: false,
                    some: vec![],
                    rowid: None,
                })?;
                later.push(Deferred::Exprs(array_exprs, idx));
                Ok(())
            }
            // Everything below reads data in ways we do not follow: an
            // unnameable-width relation that is unknown, and since it can
            // filter on anything inside itself, a finding.
            TableFactor::TableFunction { alias, .. }
            | TableFactor::JsonTable { alias, .. }
            | TableFactor::OpenJsonTable { alias, .. }
            | TableFactor::Pivot { alias, .. }
            | TableFactor::Unpivot { alias, .. }
            | TableFactor::MatchRecognize { alias, .. }
            | TableFactor::XmlTable { alias, .. }
            | TableFactor::SemanticView { alias, .. } => {
                self.flag("a table expression QueryWise does not follow");
                self.unknown_factor(alias)
            }
            TableFactor::UnpivotExpr { .. } => Err(Fail),
        }
    }

    /// The relation a table name refers to: a CTE, a catalog table, a trusted
    /// or built-in metadata relation, or an unknown one.
    fn table_relation(&mut self, parts: &[String]) -> R<Relation> {
        let table = parts.last().cloned().ok_or(Fail)?;
        let mut maybe_cte = false;
        let lt = table.clone();
        let schema = if parts.len() >= 2 {
            Some(parts[parts.len() - 2].clone())
        } else {
            None
        };
        if parts.len() == 1 {
            let kind = self.kind;
            // The innermost CTE the name can mean. If it is not sure that
            // the database takes the two names for one, the name may as well
            // be a table: unknown.
            let found = self
                .ctes
                .iter_mut()
                .rev()
                .filter(|c| !c.hidden)
                .map(|c| (same_name(kind, &c.name, &lt, true), c))
                .find(|(same, _)| *same != Same::No);
            if let Some((same, c)) = found {
                c.used = true;
                if same == Same::Sure {
                    let out = c.out.clone();
                    return Ok(relation_of(lt, &out));
                }
                maybe_cte = true;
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
                some: vec![],
                rowid: None,
            }
        };
        let clean_rel = |name: String, trusted: bool| Relation {
            name,
            cols: vec![],
            opq: Some(Opq::default()),
            trusted,
            some: vec![],
            rowid: None,
        };
        if maybe_cte {
            return Ok(unknown_rel(self, lt));
        }
        // Names of built-in relations: PostgreSQL has already folded what
        // was written without quotes, so there the match is exact (a quoted
        // "Information_Schema" is a user's schema); the others ignore case.
        let kind = self.kind;
        let is = |name: &str, want: &str| match kind {
            DbKind::Postgres => name == want,
            _ => name.eq_ignore_ascii_case(want),
        };
        let own_schema = match &schema {
            None => true,
            Some(s) => kind == DbKind::Sqlite && is(s, "main"),
        };
        let is_meta = match &schema {
            // SQLite has no information_schema; one could only be attached.
            Some(s) if kind != DbKind::Sqlite && is(s, "information_schema") => {
                INFORMATION_SCHEMA_METADATA.iter().any(|t| is(&lt, t))
            }
            _ => {
                kind == DbKind::Sqlite
                    && own_schema
                    && (["sqlite_master", "sqlite_schema", "sqlite_temp_master", "sqlite_temp_schema"]
                        .iter()
                        .any(|t| is(&lt, t))
                        // A read-only pragma function written without
                        // parentheses: `FROM pragma_database_list`.
                        || (lt.to_ascii_lowercase().starts_with("pragma_")
                            && crate::policy::is_allowed_table_function(&lt)))
            }
        };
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
        // A table whose name is this one only under some other way of
        // comparing names: the database may mean it, or a table we do not
        // know.
        let mut unsure = false;
        for t in &cat.tables {
            let by_name = self.same(&t.name, &lt, true);
            let by_schema = match (&schema, &t.schema) {
                (None, _) => Same::Sure,
                (Some(q), Some(ts)) => self.same(ts, q, true),
                // SQLite: the one schema is "main" (or "temp" for temp tables).
                (Some(q), None) if q.eq_ignore_ascii_case("main") => Same::Sure,
                (Some(_), None) => Same::No,
            };
            if by_name == Same::No || by_schema == Same::No {
                continue;
            }
            unsure |= by_name == Same::Maybe || by_schema == Same::Maybe;
            cands.push(t);
        }
        if unsure {
            return Ok(unknown_rel(self, lt));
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
        let mut cols: Vec<(Col, usize)> = Vec::new();
        let mut any_view = false;
        let mut key_taint = Taint::default();
        let mut all_taint = Taint::default();
        let cfg = self.cfg;
        let any_masked = |t: &crate::db::TableInfo| {
            t.columns
                .iter()
                .any(|c| c.masked || cfg.column_mode(t, c).is_some())
        };
        // A virtual table's row id is the row id of the table it reads.
        let special = cands.iter().any(|t| t.special != TableSpecial::None);
        self.next_src += 1;
        let src = self.next_src;
        for t in &cands {
            let fts34 = matches!(&t.special, TableSpecial::Virtual { sql: Some(sql) }
                if super::special::parse_virtual(sql)
                    .is_some_and(|d| matches!(d.module.as_str(), "fts3" | "fts4")));
            if t.kind == TableKind::View
                && !self.cfg.is_trusted_relation(t.schema.as_deref(), &t.name)
            {
                return Ok(unknown_rel(self, lt));
            }
            if t.columns.is_empty() {
                return Ok(unknown_rel(self, lt));
            }
            let view = t.kind == TableKind::View;
            any_view |= view;
            for c in &t.columns {
                let mode = if view {
                    // Only a trusted view gets here: masked by column name.
                    self.cfg
                        .mode_for_trusted(t.schema.as_deref(), &t.name, &c.name)
                } else {
                    // `masked` without a rule: the gate marked the column
                    // when it read the schema (a table that is masked whole,
                    // see `mask::special`).
                    self.cfg
                        .column_mode(t, c)
                        .or(c.masked.then_some(MaskMode::Redact))
                };
                // A hidden column of a SQLite virtual table (the FTS column
                // named like the table, `rank`) is an input or an output of
                // the whole table: `t.t MATCH 'secret:abc*'` filters on the
                // column `secret`. It is as masked as any column of the
                // table, and nothing to join on.
                let of_virtual = c.hidden && t.special != TableSpecial::None;
                let mode = if of_virtual && any_masked(t) {
                    Some(MaskMode::Redact)
                } else {
                    mode
                };
                let taint = Taint {
                    fts: fts34 && any_masked(t),
                    masked: mode.is_some(),
                    unknown: false,
                    direct: mode,
                    // A view column is whatever the view computes, and so is
                    // a generated column: no join key.
                    base: !view && !c.generated && !of_virtual,
                    src: if view || c.generated || of_virtual {
                        0
                    } else {
                        src
                    },
                };
                all_taint = all_taint.union(taint);
                if c.is_primary_key {
                    key_taint = key_taint.union(taint);
                }
                match cols.iter_mut().find(|(x, _)| x.name == c.name) {
                    Some((x, n)) => {
                        x.taint = x.taint.same_name(taint);
                        *n += 1;
                    }
                    None => cols.push((
                        Col {
                            name: c.name.clone(),
                            taint,
                            hidden: c.hidden,
                        },
                        1,
                    )),
                }
            }
        }
        // The same table name in several schemas: which one the database
        // reads depends on its search path. A column they all have is a
        // column of the relation; one that only some have may not be there.
        let (cols, some): (Vec<_>, Vec<_>) = cols.into_iter().partition(|(_, n)| *n == cands.len());
        let cols: Vec<Col> = cols.into_iter().map(|(c, _)| c).collect();
        let some: Vec<Col> = some.into_iter().map(|(c, _)| c).collect();
        Ok(Relation {
            name: lt,
            cols,
            opq: None,
            trusted: false,
            rowid: (some.is_empty() && cands.len() == 1 && !any_view)
                .then_some(match self.kind {
                    DbKind::Sqlite if special => Some(key_taint.union(all_taint)),
                    DbKind::Sqlite => Some(key_taint),
                    // `_rowid` is the single integer PRIMARY KEY column, or
                    // a UNIQUE NOT NULL one, and the schema does not say
                    // which: any column of the table.
                    DbKind::MySql => Some(all_taint),
                    DbKind::Postgres => None,
                })
                .flatten(),
            some,
        })
    }
}

/// The two sides of an equality that is let through as a join: both masked,
/// both plain copies of base columns, from two different table references.
fn join_key(l: Taint, r: Taint) -> bool {
    let key = |t: Taint| t.masked && !t.unknown && t.base && t.src != 0;
    key(l) && key(r) && l.src != r.src
}

fn any_tainted(out: &Out) -> bool {
    out.iter().any(|i| match i {
        Item::Col(c) => !c.taint.is_clear(),
        Item::Opq(_) => true,
    })
}

fn push_opq(out: &mut Out, o: Opq) {
    if let Some(Item::Opq(last)) = out.last_mut() {
        last.merge(&o);
    } else {
        out.push(Item::Opq(o));
    }
}

/// The names a select list gives to its expressions with `AS`. (`x AS x`
/// and a bare column name nothing new.)
fn pending_aliases(items: &[SelectItem]) -> Vec<String> {
    items
        .iter()
        .filter_map(|i| match i {
            SelectItem::ExprWithAlias { expr, alias } => {
                let l = ident(alias);
                let same = bare_ref(expr)
                    .and_then(|p| p.last().cloned())
                    .is_some_and(|n| n == l);
                (!same).then_some(l)
            }
            _ => None,
        })
        .collect()
}

fn alias_ctx_of(out: &Out) -> AliasCtx {
    let mut ctx = AliasCtx::default();
    let mut pos = Vec::new();
    let mut known = true;
    for i in out {
        match i {
            Item::Col(c) => {
                ctx.named.push((c.name.clone(), c.taint));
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
                    c.name = ident(&def.name);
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
        c.name = ident(&def.name);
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
                hidden: false,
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
            some: vec![],
            rowid: None,
        };
    }
    Relation {
        name,
        cols,
        opq: None,
        trusted: false,
        some: vec![],
        rowid: None,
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
    /// Unknown only because of a function that is not known to be pure.
    functions: Taint,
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
        let (name, full, built_in_scope) = self.an.function_name(&f.name);
        if built_in_scope && name == "count" {
            return self.count(f);
        }
        if !(built_in_scope && is_pure(self.an.kind, &name))
            && !self.an.cfg.trusted_functions.contains(&full)
        {
            self.functions = Taint::unknown();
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

    /// `count(...)`: counting rows is allowed, anything else inside it is a
    /// filter. Returns true when handled whole.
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
                // `count(col)` is a number, not a value, so its output stays
                // clear; but it says which rows are NULL, and with DISTINCT
                // whether a value is already there, so it is a finding.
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
            // FTS3/4: the column on the left of MATCH is only the default
            // column, a `col:` prefix in the query string overrides it. A
            // MATCH on any column of such a table with a masked column can
            // search that column: treated as a read of a masked column.
            Expr::BinaryOp {
                left,
                op: sqlparser::ast::BinaryOperator::Match,
                right,
            } => {
                for side in [left, right] {
                    match self.an.expr(side) {
                        Ok(t) if t.fts => {
                            self.add(Taint {
                                masked: true,
                                ..Taint::default()
                            });
                        }
                        Ok(_) => {}
                        Err(_) => {
                            self.err = true;
                            return ControlFlow::Break(());
                        }
                    }
                }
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
                        // Columns we cannot list: one of them may be masked
                        // by its name alone.
                        Item::Opq(o) => Taint {
                            masked: true,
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
