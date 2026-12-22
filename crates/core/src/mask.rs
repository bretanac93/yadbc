//! Masking sensitive columns: which columns of a result to hide, given a
//! connection's rules. Values stay in the [`crate::ResultSet`], since saving an
//! edit needs the real primary key; what shows or leaves the app is masked.
//!
//! This keeps values off screens and out of files. It isn't access control:
//! whoever writes the SQL can still filter or sort by a masked column.

use std::fmt;
use std::str::FromStr;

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

/// The table or view column that a result's column shows, as the database reports it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Origin {
    pub schema: String,
    pub table: String,
    pub column: String,
    /// What the view's own column is computed from isn't known.
    pub view: bool,
}

/// A result's column: its name, and its origin unless it's computed or unknown.
pub(crate) type Column = (String, Option<Origin>);

/// Statements that run SQL written elsewhere, so theirs says nothing about what they read.
const INDIRECT: [&str; 3] = ["execute", "fetch", "call"];

fn same(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

impl Rule {
    fn covers(&self, o: &Origin) -> bool {
        let part = |rule: &Option<String>, name: &str| rule.as_deref().is_none_or(|r| same(r, name));
        part(&self.schema, &o.schema) && part(&self.table, &o.table) && same(&self.column, &o.column)
    }

    /// Whether `sql` (lowercase) names this rule's column or table.
    fn mentioned(&self, sql: &str) -> bool {
        has_word(sql, &self.column) || self.table.as_deref().is_some_and(|t| has_word(sql, t))
    }

    fn masks(&self, name: &str, origin: Option<&Origin>, sql: &str) -> bool {
        match origin {
            Some(o) => self.covers(o) || (o.view && same(&self.column, &o.column)),
            None => same(&self.column, name) || self.mentioned(sql),
        }
    }
}

/// Whether `sql` runs SQL written elsewhere: a prepared statement, a cursor, a procedure.
pub(crate) fn is_indirect(sql: &str) -> bool {
    INDIRECT.iter().any(|w| has_word(sql, w))
}

/// Whether `sql` (lowercase) can show a column `rules` name, and by its name.
pub(crate) fn may_name(rules: &[Rule], sql: &str) -> bool {
    sql.contains('*') || has_word(sql, "table") || rules.iter().any(|r| has_word(sql, &r.column))
}

/// Which of a result's `columns` to mask. An origin decides on its own, so an
/// alias changes nothing. A computed column is masked when `sql` names a masked
/// column or its table anywhere, or runs SQL that can't be seen: too much rather
/// than too little.
pub(crate) fn masked(rules: &[Rule], sql: &str, columns: &[Column]) -> Vec<bool> {
    if rules.is_empty() {
        return vec![false; columns.len()];
    }
    let sql = sql.to_lowercase();
    let indirect = is_indirect(&sql);
    columns
        .iter()
        .map(|(name, origin)| (origin.is_none() && indirect) || rules.iter().any(|r| r.masks(name, origin.as_ref(), &sql)))
        .collect()
}

/// Whether `text` (lowercase) has `word` on its own, not inside a longer name.
pub(crate) fn has_word(text: &str, word: &str) -> bool {
    count_word(text, word) > 0
}

/// How many times `text` (lowercase) has `word` on its own.
pub(crate) fn count_word(text: &str, word: &str) -> usize {
    let word = word.to_lowercase();
    let part = |c: char| c.is_alphanumeric() || c == '_';
    text.match_indices(&word)
        .filter(|(i, _)| !text[..*i].chars().next_back().is_some_and(part) && !text[*i + word.len()..].chars().next().is_some_and(part))
        .count()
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
        let bad = || format!("“{s}” isn't a column to mask. Write column, table.column or schema.table.column.");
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

    fn from(name: &str, schema: &str, table: &str, column: &str, view: bool) -> Column {
        (name.into(), Some(Origin { schema: schema.into(), table: table.into(), column: column.into(), view }))
    }

    fn computed(name: &str) -> Column {
        (name.into(), None)
    }

    fn check(rules: &str, sql: &str, column: Column) -> bool {
        masked(&parse(rules).unwrap(), sql, &[column])[0]
    }

    #[test]
    fn an_origin_decides_whatever_the_alias() {
        let rule = "public.users.email";
        assert!(check(rule, "select email as x from users", from("x", "public", "users", "email", false)));
        assert!(check(rule, "", from("Email", "PUBLIC", "Users", "EMAIL", false)));
        // Another column under the masked one's name is still that other column.
        assert!(!check(rule, "select id as email from users", from("email", "public", "users", "id", false)));
        assert!(!check(rule, "", from("email", "public", "shops", "email", false)));
        assert!(!check(rule, "", from("email", "audit", "users", "email", false)));
        for any in ["email", "users.email", "*.users.email", "*.*.email", "public.*.email"] {
            assert!(check(any, "", from("x", "public", "users", "email", false)), "{any}");
        }
        assert!(!check("users.email", "", from("email", "public", "shops", "email", false)));
    }

    #[test]
    fn computed_columns_are_masked_when_the_sql_names_what_is_masked() {
        let rule = "public.users.email";
        for sql in [
            "select lower(EMAIL) as x from u",
            "select row_to_json(u) as x from public.\"Users\" u",
            "select x from (select 1 as x union select email from users) t",
            "execute find_someone",
            "fetch all from c",
        ] {
            assert!(check(rule, sql, computed("x")), "{sql}");
        }
        assert!(check(rule, "select * from people()", computed("email")), "by its own name");
        assert!(!check(rule, "select count(*) as x from orders", computed("x")));
        assert!(!check(rule, "select user_emails, email2 from users_old", computed("x")), "longer names are others");
    }

    #[test]
    fn a_views_column_is_masked_by_name() {
        let rule = "public.users.email";
        assert!(check(rule, "", from("x", "public", "active_users", "email", true)));
        assert!(!check(rule, "", from("x", "public", "active_users", "id", true)));
        assert!(check("active_users.contact", "", from("x", "public", "active_users", "contact", true)));
    }

    #[test]
    fn nothing_is_masked_without_rules() {
        assert_eq!(masked(&[], "execute x", &[computed("email")]), [false]);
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
            assert!(parse(bad).unwrap_err().contains("isn't a column"), "{bad}");
        }
    }

    #[test]
    fn the_placeholder_is_refused() {
        assert!(refuse_placeholder(&format!("set email = '{PLACEHOLDER}'")).is_err());
        assert!(refuse_placeholder("••• a list").is_ok());
    }
}
