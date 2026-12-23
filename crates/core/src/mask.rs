//! Masking sensitive columns: which columns of a result to hide, given a
//! connection's rules. Values stay in the [`crate::ResultSet`], since saving an
//! edit needs the real primary key; what shows or leaves the app is masked.
//!
//! This keeps values off screens and out of files. It isn't access control:
//! whoever writes the SQL can still filter or sort by a masked column.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::hash::Hash;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use serde::{Deserialize, Serialize};

/// Shown for every masked value, whatever its length. NULL still shows as NULL.
pub const PLACEHOLDER: &str = "••••••";

/// Columns to mask: `schema.table.column`, where a part left out or `*` is any.
/// Names match whatever their case, which can only mask more.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Rule {
    schema: Option<String>,
    table: Option<String>,
    column: String,
}

/// A result's column: its name, and the table or view column it shows, by the
/// key `K` the driver knows it by. `None` when it's computed, or not to be trusted.
pub(crate) type Column<K> = (String, Option<K>);

/// A column's key where the driver reports names: schema, table and column, in lowercase.
pub(crate) type Name = (String, String, String);

pub(crate) fn name(schema: &str, table: &str, column: &str) -> Name {
    (schema.to_lowercase(), table.to_lowercase(), column.to_lowercase())
}

impl Rule {
    fn covers(&self, schema: &str, table: &str, column: &str) -> bool {
        let same = |rule: &str, name: &str| rule.to_lowercase() == name.to_lowercase();
        let part = |rule: &Option<String>, name: &str| rule.as_deref().is_none_or(|r| same(r, name));
        part(&self.schema, schema) && part(&self.table, table) && same(&self.column, column)
    }
}

/// What's known of the database: every table and view column, and whether it's masked.
pub(crate) struct Known<K> {
    columns: HashMap<K, bool>,
    /// What SQL that reads a masked value has to name, in lowercase: the rules'
    /// columns, and the tables and views having a masked one.
    telling: HashSet<String>,
    /// The rules' columns, in lowercase.
    names: HashSet<String>,
}

impl<K: Eq + Hash> Known<K> {
    pub fn has(&self, key: &K) -> bool {
        self.columns.contains_key(key)
    }
}

/// A view being resolved to what it reads.
struct View<K> {
    name: String,
    columns: Vec<K>,
    sql: String,
    words: HashSet<String>,
    /// What each column shows, once asked for; `Err` when the database couldn't say.
    origins: Option<Result<Vec<Option<K>>, ()>>,
}

/// Builds a [`Known`]: give it the views, then every column, then answer
/// [`Catalog::next_view`] until it has no more questions.
pub(crate) struct Catalog<K> {
    rules: Arc<[Rule]>,
    known: Known<K>,
    views: Vec<View<K>>,
    /// Where a view is in `views`, by schema and name.
    index: HashMap<(String, String), usize>,
    /// The driver reports the table under a view, not the view: a rule on a
    /// view's column has to mask that table's.
    through_views: bool,
    /// With `through_views`, the table each column is in.
    tables: HashMap<K, String>,
    /// Whether the server copies other columns' values into this one.
    copies: fn(&str, &str, &str) -> bool,
}

impl<K: Clone + Eq + Hash> Catalog<K> {
    pub fn new(rules: &Arc<[Rule]>, through_views: bool) -> Self {
        let names: HashSet<String> = rules.iter().map(|r| r.column.to_lowercase()).collect();
        let telling = names.iter().cloned().chain(rules.iter().filter_map(|r| r.table.as_ref()).map(|t| t.to_lowercase())).collect();
        let known = Known { columns: HashMap::new(), telling, names };
        Self { rules: rules.clone(), known, views: vec![], index: HashMap::new(), through_views, tables: HashMap::new(), copies: |_, _, _| false }
    }

    /// Masks the system columns (schema, table, column) that `copies` picks,
    /// whatever the rules: they show other columns' values, masked ones included.
    pub fn with_copies(self, copies: fn(&str, &str, &str) -> bool) -> Self {
        Self { copies, ..self }
    }

    /// A view and the SQL it stands for, given before its columns. `None` when
    /// that can't be read, which masks them all.
    pub fn view(&mut self, schema: &str, name: &str, sql: Option<&str>) {
        self.index.insert((schema.into(), name.into()), self.views.len());
        let origins = if sql.is_some() { None } else { Some(Err(())) };
        let sql = sql.unwrap_or_default();
        self.views.push(View { name: name.to_lowercase(), columns: vec![], sql: sql.into(), words: words(sql), origins });
    }

    pub fn column(&mut self, schema: &str, table: &str, column: &str, key: K) {
        let masked = self.rules.iter().any(|r| r.covers(schema, table, column)) || (self.copies)(schema, table, column);
        if masked {
            self.known.telling.insert(table.to_lowercase());
        }
        if let Some(&i) = self.index.get(&(schema.to_string(), table.to_string())) {
            self.views[i].columns.push(key.clone());
        }
        if self.through_views {
            self.tables.insert(key.clone(), table.to_lowercase());
        }
        // Names differing only by case share a key: either being masked is enough.
        *self.known.columns.entry(key).or_default() |= masked;
    }

    /// A view that may read something masked, and its SQL: answer with [`Catalog::resolve`].
    pub fn next_view(&mut self) -> Option<(usize, String)> {
        self.settle();
        let known = &self.known;
        let asks = |v: &View<K>| v.origins.is_none() && (!v.words.is_disjoint(&known.telling) || v.columns.iter().any(|k| known.columns[k]));
        self.views.iter().position(asks).map(|i| (i, self.views[i].sql.clone()))
    }

    /// What each column of view `i` shows, `None` for a computed one; `Err` when
    /// the database couldn't say, which masks them all.
    pub fn resolve(&mut self, i: usize, origins: Result<Vec<Option<K>>, ()>) {
        self.views[i].origins = Some(origins);
    }

    /// Masks the view columns that read masked ones, until there are no more.
    fn settle(&mut self) {
        let Known { columns, telling, .. } = &mut self.known;
        loop {
            let mut changed = false;
            for view in &self.views {
                let Some(origins) = &view.origins else { continue };
                let reads = !view.words.is_disjoint(telling);
                for (i, key) in view.columns.iter().enumerate() {
                    let origin = origins.as_ref().map(|o| o.get(i).and_then(Option::as_ref));
                    let masked = match origin {
                        Err(()) => true,
                        Ok(Some(origin)) => columns.get(origin).copied().unwrap_or(true),
                        Ok(None) => reads,
                    };
                    if masked && !columns[key] {
                        columns.insert(key.clone(), true);
                        telling.insert(view.name.clone());
                        changed = true;
                    }
                    if let Ok(Some(origin)) = origin
                        && self.through_views
                        && columns[key]
                        && columns.get(origin) == Some(&false)
                    {
                        columns.insert(origin.clone(), true);
                        // Expressions over it, and views on its table, show it too.
                        telling.extend(self.tables.get(origin).cloned());
                        changed = true;
                    }
                }
            }
            if !changed {
                return;
            }
        }
    }

    pub fn finish(mut self) -> Known<K> {
        self.settle();
        self.known
    }
}

/// Longest a query waits for the tables to be read again.
const REFRESH_WITHIN: std::time::Duration = std::time::Duration::from_secs(10);

/// The same under the session's time `limit`: just past it, so the run then knows it's late.
pub(crate) fn refresh_within(limit: Option<std::time::Duration>) -> std::time::Duration {
    limit.map_or(REFRESH_WITHIN, |l| REFRESH_WITHIN.min(l.saturating_add(std::time::Duration::from_millis(50))))
}

/// The SQL about to run, as far as masking its results needs.
pub(crate) struct Statement {
    pub words: HashSet<String>,
    /// It may read what isn't known: SQL written elsewhere, or tables just made.
    pub uncertain: bool,
}

impl Statement {
    pub fn read(sql: &str) -> Self {
        let words = words(sql);
        // A prepared statement, a cursor, a procedure, another file, an identifier in escapes.
        let elsewhere = ["execute", "fetch", "call", "attach"].iter().any(|w| words.contains(*w)) || sql.to_lowercase().contains("u&\"");
        Self { uncertain: elsewhere || changes_schema(&words), words }
    }

    /// Whether it may add, rename or remove tables or columns.
    pub fn changes_schema(&self) -> bool {
        changes_schema(&self.words)
    }
}

/// Whether `sql` may switch to another role, which may see less of the catalog.
pub(crate) fn changes_role(sql: &str, words: &HashSet<String>) -> bool {
    let has = |w: &str| words.contains(w);
    if !["role", "authorization", "session_authorization"].iter().any(|w| has(w)) {
        return false;
    }
    // Not the `role` column in `update users set role = 'admin'`, unless a comment
    // could be keeping the words of a switch apart.
    let comment = sql.contains("--") || sql.contains("/*");
    let sql = sql.to_lowercase();
    let tokens: Vec<&str> = sql.split_whitespace().collect();
    let switches = |t: &[&str]| t[0].ends_with("set") && (["local", "session"].contains(&t[1]) || (["role", "authorization"].contains(&t[1]) && !t[2].starts_with('=')));
    has("set_config") || (has("set") && (comment || !has("update") || tokens.windows(3).any(switches)))
}

fn changes_schema(words: &HashSet<String>) -> bool {
    let has = |w: &str| words.contains(w);
    ["create", "alter", "drop", "rename", "import", "call", "execute"].iter().any(|w| has(w))
        || (has("do") && !has("conflict"))
        || (has("select") && has("into") && !has("insert"))
}

/// Which of a result's `columns` to mask. What a column shows decides on its own,
/// so an alias changes nothing. A computed one is masked when the SQL names
/// something masked; so is whatever isn't known. Without `known`, or when it may be
/// out of date, so is everything: pass `None`. Too much rather than too little.
pub(crate) fn masked<K: Eq + Hash>(known: Option<&Known<K>>, sql: &Statement, columns: &[Column<K>]) -> Vec<bool> {
    let Some(known) = known else { return vec![true; columns.len()] };
    let reads = sql.uncertain || !sql.words.is_disjoint(&known.telling);
    columns
        .iter()
        .map(|(name, origin)| {
            match origin {
                Some(key) => known.columns.get(key).copied().unwrap_or(true),
                None => reads || known.names.contains(&name.to_lowercase()),
            }
        })
        .collect()
}

/// Every word and quoted name in `sql`, in lowercase and without the quoting. Each
/// quote is tried as an opening one, so one in a string or comment hides nothing.
pub(crate) fn words(sql: &str) -> HashSet<String> {
    let mut out: HashSet<String> = HashSet::new();
    for run in sql.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$')).filter(|w| !w.is_empty()) {
        out.insert(run.to_lowercase());
        out.extend(run.split('$').filter(|w| !w.is_empty()).map(str::to_lowercase));
    }
    for (i, open) in sql.char_indices() {
        let close = match open {
            '"' | '`' | '\'' => open,
            '[' => ']',
            _ => continue,
        };
        let mut name = String::new();
        let mut rest = sql[i + 1..].chars().peekable();
        while let Some(c) = rest.next() {
            if c == close && rest.next_if_eq(&close).is_none() {
                out.insert(name.to_lowercase());
                break;
            }
            name.push(c);
            if name.len() > MAX_NAME {
                break;
            }
        }
    }
    out
}

/// Longer than any database's names, in bytes: what's quoted past it is text.
const MAX_NAME: usize = 1024;

/// How many times `sql` has `word`, given in lowercase, on its own.
pub(crate) fn count_word(sql: &str, word: &str) -> usize {
    sql.split(|c: char| !(c.is_alphanumeric() || c == '_')).filter(|w| w.eq_ignore_ascii_case(word)).count()
}

/// A session's rules, and what it knows of the database they apply to.
#[derive(Clone)]
pub(crate) struct Masks<K> {
    pub rules: Arc<[Rule]>,
    /// Counts the schema changes made through this connection and those opened from it.
    changes: Arc<AtomicU64>,
    /// `changes` as of the last load, and what it found; `None` if it failed.
    loaded: Arc<Mutex<Loaded<K>>>,
}

type Loaded<K> = (u64, Option<Arc<Known<K>>>);

impl<K> Default for Masks<K> {
    fn default() -> Self {
        Self { rules: Arc::default(), changes: Arc::default(), loaded: Arc::new(Mutex::new((0, None))) }
    }
}

impl<K> Masks<K> {
    pub fn new(rules: &[Rule]) -> Self {
        Self { rules: rules.into(), ..Self::default() }
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// The same rules for another session, which loads for itself.
    pub fn fork(&self) -> Self {
        Self { rules: self.rules.clone(), changes: self.changes.clone(), ..Self::default() }
    }

    /// What was loaded, unless the schema may have changed since.
    pub fn known(&self) -> Option<Arc<Known<K>>> {
        if self.is_stale() {
            return None;
        }
        self.loaded.lock().unwrap_or_else(PoisonError::into_inner).1.clone()
    }

    /// Notes that the schema may have changed, here or in another session.
    pub fn changed(&self) {
        self.changes.fetch_add(1, Ordering::Relaxed);
    }

    pub fn changes(&self) -> u64 {
        self.changes.load(Ordering::Relaxed)
    }

    pub fn is_stale(&self) -> bool {
        self.loaded.lock().unwrap_or_else(PoisonError::into_inner).0 != self.changes()
    }

    /// Keeps what a load found; `changes` is the count from before it started.
    pub fn set(&self, changes: u64, known: Result<Known<K>, String>) {
        let known = known.map_err(|e| eprintln!("Couldn't determine which columns to mask. All values are masked. {e}")).ok();
        *self.loaded.lock().unwrap_or_else(PoisonError::into_inner) = (changes, known.map(Arc::new));
    }
}

/// Refuses a value or SQL holding [`PLACEHOLDER`], as when a masked value was
/// copied or exported: writing it would replace the real one.
///
/// # Errors
/// When `text` holds the placeholder.
pub fn refuse_placeholder(text: &str) -> Result<(), String> {
    match text.contains(PLACEHOLDER) {
        true => Err(format!("{PLACEHOLDER} stands for a masked value and can't be written to the database.")),
        false => Ok(()),
    }
}

/// Rules as typed, separated by commas or line breaks.
///
/// # Errors
/// When one isn't a rule; says which.
pub fn parse(text: &str) -> Result<Vec<Rule>, String> {
    let mut quoted = false;
    text.split(|c| {
        quoted ^= c == '"';
        !quoted && (c == ',' || c == '\n')
    })
    .map(str::trim)
    .filter(|r| !r.is_empty())
    .map(str::parse)
    .collect()
}

/// `rules` as [`parse`] reads them.
pub fn to_text(rules: &[Rule]) -> String {
    rules.iter().map(Rule::to_string).collect::<Vec<_>>().join(", ")
}

impl FromStr for Rule {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        let bad = || format!("Invalid column “{s}”. Use column, table.column or schema.table.column.");
        // Each part, `None` for `*`. A quoted one may hold anything, with `""` for a quote.
        let mut parts: Vec<Option<String>> = vec![];
        let mut rest = s.trim();
        loop {
            let after = if let Some(mut inside) = rest.strip_prefix('"') {
                let mut name = String::new();
                loop {
                    let (text, after) = inside.split_once('"').ok_or_else(bad)?;
                    name += text;
                    match after.strip_prefix('"') {
                        Some(more) => {
                            name.push('"');
                            inside = more;
                        }
                        None => {
                            parts.push(Some(name));
                            break after;
                        }
                    }
                }
            } else {
                let end = rest.find('.').unwrap_or(rest.len());
                let name = rest[..end].trim();
                if name.contains('"') {
                    return Err(bad());
                }
                parts.push((name != "*").then(|| name.to_string()));
                &rest[end..]
            };
            match after.trim_start() {
                "" => break,
                more => rest = more.strip_prefix('.').ok_or_else(bad)?.trim_start(),
            }
        }
        if parts.len() > 3 || parts.iter().flatten().any(String::is_empty) {
            return Err(bad());
        }
        let column = parts.pop().flatten().ok_or_else(bad)?;
        let table = parts.pop().flatten();
        Ok(Self { schema: parts.pop().flatten(), table, column })
    }
}

impl TryFrom<String> for Rule {
    type Error = String;

    fn try_from(s: String) -> Result<Self, String> {
        s.parse()
    }
}

impl From<Rule> for String {
    fn from(r: Rule) -> Self {
        r.to_string()
    }
}

impl fmt::Display for Rule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let part = |name: &str| match name == "*" || name.contains(|c: char| c.is_whitespace() || ".,\"".contains(c)) {
            true => format!("\"{}\"", name.replace('"', "\"\"")),
            false => name.to_string(),
        };
        let any = |name: &Option<String>| name.as_deref().map_or("*".into(), part);
        if self.schema.is_some() {
            write!(f, "{}.", any(&self.schema))?;
        }
        if self.schema.is_some() || self.table.is_some() {
            write!(f, "{}.", any(&self.table))?;
        }
        f.write_str(&part(&self.column))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `users`, `shops` and views over them: `people` renames a column, `shouting`
    /// computes one, `outer` reads `people`, `broken` can't be resolved.
    fn known(rules: &str) -> Known<Name> {
        let rules: Arc<[Rule]> = parse(rules).unwrap().into();
        let mut catalog = Catalog::new(&rules, false);
        catalog.view("public", "people", Some("select id, email as address from users"));
        catalog.view("public", "shouting", Some("select id, upper(email) as loud from users"));
        catalog.view("public", "outer", Some("select address as a, id from people"));
        catalog.view("public", "broken", Some("select id from users"));
        catalog.view("public", "sales", Some("select id from shops"));
        let tables: [(&str, &[&str]); 7] = [
            ("users", &["id", "email"]),
            ("shops", &["id", "city"]),
            ("people", &["id", "address"]),
            ("shouting", &["id", "loud"]),
            ("outer", &["a", "id"]),
            ("broken", &["id"]),
            ("sales", &["id"]),
        ];
        for (table, columns) in tables {
            for column in columns {
                catalog.column("public", table, column, name("public", table, column));
            }
        }
        let of = |table: &str, column: &str| Some(name("public", table, column));
        while let Some((i, sql)) = catalog.next_view() {
            catalog.resolve(i, match i {
                0 => Ok(vec![of("users", "id"), of("users", "email")]),
                1 => Ok(vec![of("users", "id"), None]),
                2 => Ok(vec![of("people", "address"), of("people", "id")]),
                3 => Err(()),
                _ => panic!("nothing masked in {sql}"),
            });
        }
        catalog.finish()
    }

    fn check(rules: &str, sql: &str, as_name: &str, origin: Option<(&str, &str)>) -> bool {
        let column = (as_name.to_string(), origin.map(|(table, column)| name("public", table, column)));
        masked(Some(&known(rules)), &Statement::read(sql), &[column])[0]
    }

    #[test]
    fn what_a_column_shows_decides_whatever_the_alias() {
        for rule in ["email", "users.email", "public.users.email", "*.*.EMAIL", "PUBLIC.Users.email"] {
            assert!(check(rule, "", "x", Some(("users", "email"))), "{rule}");
            assert!(!check(rule, "select id as email from users", "email", Some(("users", "id"))), "{rule}");
        }
        assert!(!check("audit.users.email", "", "x", Some(("users", "email"))));
        assert!(check("email", "", "x", Some(("made_since", "id"))), "what isn't known is masked");
    }

    #[test]
    fn computed_columns_are_masked_when_the_sql_names_what_is_masked() {
        for rule in ["email", "public.users.email"] {
            for sql in [
                "select lower(EMAIL) as x from u",
                "select row_to_json(u) as x from public.\"Users\" u",
                "select 'public' as x union all select * from users",
                "with t(x) as (select * from users) select lower(x) from t",
                "select 'it\"s' as x from \"users\"",
                "select max(loud) as x from shouting",
                "execute find_someone",
                "fetch all from c",
                "select U&\"\\0065mail\"",
                "create table t as select 1; select x from t",
            ] {
                assert!(check(rule, sql, "x", None), "{rule}: {sql}");
            }
            assert!(check(rule, "select * from people_of()", "email", None), "by its own name");
            assert!(!check(rule, "select count(*) as x from shops", "x", None));
            assert!(!check(rule, "select user_emails, email2 from users_old", "x", None), "longer names are others");
        }
    }

    #[test]
    fn views_are_masked_by_what_they_read() {
        let rule = "public.users.email";
        assert!(check(rule, "", "x", Some(("people", "address"))) && !check(rule, "", "x", Some(("people", "id"))));
        assert!(check(rule, "", "x", Some(("shouting", "loud"))) && !check(rule, "", "x", Some(("shouting", "id"))));
        assert!(check(rule, "", "x", Some(("outer", "a"))) && !check(rule, "", "x", Some(("outer", "id"))));
        assert!(check(rule, "", "x", Some(("broken", "id"))), "a view that can't be read");
        assert!(!check(rule, "", "x", Some(("sales", "id"))));
        assert!(check("people.address", "", "x", Some(("people", "address"))));
        assert!(!check("people.address", "", "x", Some(("users", "email"))));
    }

    #[test]
    fn a_rule_seen_through_views_reaches_all_that_reads_the_table() {
        // As SQLite reports it: the table's column, under any number of views.
        let rules: Arc<[Rule]> = parse("main.top.c").unwrap().into();
        let mut catalog = Catalog::new(&rules, true);
        let views = [
            ("top", "c", "select b as c from middle", Some("email")),
            ("middle", "b", "select email as b from users", Some("email")),
            ("loud", "l", "select upper(email) as l from users", None),
            ("louder", "m", "select l || '!' as m from loud", None),
            ("ids", "id", "select id from users", Some("id")),
        ];
        for (view, _, sql, _) in views {
            catalog.view("main", view, Some(sql));
        }
        for (table, column) in [("users", "id"), ("users", "email"), ("shops", "id")].into_iter().chain(views.map(|(view, column, ..)| (view, column))) {
            catalog.column("main", table, column, name("main", table, column));
        }
        while let Some((i, _)) = catalog.next_view() {
            catalog.resolve(i, Ok(vec![views[i].3.map(|column| name("main", "users", column))]));
        }
        let known = catalog.finish();
        let hidden = |sql: &str, origin: Option<&str>| masked(Some(&known), &Statement::read(sql), &[("x".into(), origin.map(|c| name("main", "users", c)))])[0];
        assert!(hidden("select email from users", Some("email")) && !hidden("select id from users", Some("id")));
        for sql in ["select email || '' as x from users", "select b || '' as x from middle", "select l as x from loud", "select m as x from louder"] {
            assert!(hidden(sql, None), "{sql}");
        }
        assert!(!hidden("select count(*) as x from shops", None) && !hidden("select id + 1 as x from ids", None));
    }

    #[test]
    fn switching_roles_is_told_from_a_column_named_role() {
        let switches = |sql: &str| changes_role(sql, &words(sql));
        for sql in ["set role a", "begin; SET LOCAL ROLE a", "set role = 'a'", "/* x */ set session authorization a", "select set_config('role', 'a', true)", "update t set x = 1; set role a", "SET /* update */ LOCAL ROLE x", "set -- update\nrole x"] {
            assert!(switches(sql), "{sql}");
        }
        for sql in ["update users set role = 'admin'", "update users set role='admin' where id = 1", "select role from users", "set search_path to a"] {
            assert!(!switches(sql), "{sql}");
        }
    }

    #[test]
    fn quoted_names_are_read_without_their_quoting() {
        let rules: Arc<[Rule]> = parse(r#""private""email""#).unwrap().into();
        let mut catalog = Catalog::new(&rules, false);
        catalog.column("main", "t", "id", name("main", "t", "id"));
        let known = catalog.finish();
        let hidden = |sql: &str| masked(Some(&known), &Statement::read(sql), &[("x".into(), None)])[0];
        assert!(hidden(r#"select lower("private""email") as x from u"#));
        assert!(hidden(r#"select 'a "' || lower("Private""Email") as x from u"#), "after a stray quote");
        assert!(!hidden(r#"select "email" as x from u"#));
        assert!(words("select `a``b`, [c d], e$f").is_superset(&HashSet::from(["a`b", "c d", "e$f"].map(String::from))));
    }

    #[test]
    fn everything_is_masked_when_nothing_could_be_loaded() {
        assert_eq!(masked::<Name>(None, &Statement::read("select 1"), &[("x".into(), None)]), [true]);
    }

    #[test]
    fn rules_read_back_as_written() {
        let text = "email, users.email, public.users.email, public.*.ssn, \"a.b\".\"say \"\"hi\"\", you\".\"*\"";
        let rules = parse(text).unwrap();
        assert_eq!(rules.len(), 5);
        assert_eq!(to_text(&rules), text);
        assert_eq!(rules[4], Rule { schema: Some("a.b".into()), table: Some("say \"hi\", you".into()), column: "*".into() });
        assert_eq!(parse(" *.users . email ,\n\n ssn,").unwrap(), parse("users.email\nssn").unwrap());
        assert_eq!(parse("  ").unwrap(), []);
        for bad in ["*", "users.*", "a.b.c.d", "users.", ".email", "a..b", "\"open", "\"a\"b", "a\"b\"", "\"\""] {
            assert!(parse(bad).unwrap_err().contains("Invalid column"), "{bad}");
        }
    }

    #[test]
    fn the_placeholder_is_refused() {
        assert!(refuse_placeholder(&format!("set email = '{PLACEHOLDER}'")).is_err());
        assert!(refuse_placeholder("••• a list").is_ok());
    }
}
