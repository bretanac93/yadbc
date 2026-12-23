//! How each database spells the SQL that yadbc writes for you: table pages,
//! edits, CSV imports, a table's DDL, names inserted by autocomplete; and how
//! the editor reads its scripts: where statements end, which text is quoted.
//!
//! Plain data, one constant per driver; [`crate::Session::dialect`] gives a
//! session's. What's the same everywhere isn't here: `limit`/`offset` paging.

/// Which column names of a table are one name to the database, also when quoted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColumnCase {
    /// `id` and `ID` are two columns, as in Postgres.
    Distinct,
    /// They're one, but `é` and `É` are two, as in SQLite.
    SameAscii,
    /// Letters of any alphabet are the same in either case, as in MySQL.
    Same,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Dialect {
    /// The quote around names that need one: `"`, or `` ` `` for MySQL.
    pub quote: char,
    /// Whether table names are written with their schema. Not on SQLite,
    /// whose one schema here is "main".
    pub schemas: bool,
    /// Whether a backslash in a string escapes the next character, as in MySQL.
    pub backslash_escapes: bool,
    /// Whether `#` starts a comment, as in MySQL.
    pub hash_comments: bool,
    /// Whether `--` starts a comment only before a space, as in MySQL: `1--1` is 2.
    pub spaced_dash_comments: bool,
    /// Whether `[name]` is a quoted name, as in SQLite.
    pub bracket_names: bool,
    /// Whether `$tag$ … $tag$` quotes text, as in Postgres. Elsewhere `$` can be in names.
    pub dollar_quotes: bool,
    /// Whether `/* /* */ */` is one comment, as in Postgres. Elsewhere the first `*/` ends it.
    pub nested_comments: bool,
    pub column_case: ColumnCase,
    /// What follows `insert into t` for a row with every column's default.
    pub default_row: &'static str,
}

impl Dialect {
    pub const POSTGRES: Dialect = Dialect { quote: '"', schemas: true, backslash_escapes: false, hash_comments: false, spaced_dash_comments: false, bracket_names: false, dollar_quotes: true, nested_comments: true, column_case: ColumnCase::Distinct, default_row: "default values" };
    pub const SQLITE: Dialect = Dialect { quote: '"', schemas: false, backslash_escapes: false, hash_comments: false, spaced_dash_comments: false, bracket_names: true, dollar_quotes: false, nested_comments: false, column_case: ColumnCase::SameAscii, default_row: "default values" };
    /// A MySQL "database" is what the others call a schema.
    pub const MYSQL: Dialect = Dialect { quote: '`', schemas: true, backslash_escapes: true, hash_comments: true, spaced_dash_comments: true, bracket_names: false, dollar_quotes: false, nested_comments: false, column_case: ColumnCase::Same, default_row: "() values ()" };

    /// `text` as a string literal.
    pub fn literal(&self, text: &str) -> String {
        let text = text.replace('\'', "''");
        match self.backslash_escapes {
            true => format!("'{}'", text.replace('\\', "\\\\")),
            false => format!("'{text}'"),
        }
    }

    /// `name` quoted, inner quotes doubled.
    pub fn ident(&self, name: &str) -> String {
        let q = self.quote;
        format!("{q}{}{q}", name.replace(q, &format!("{q}{q}")))
    }

    /// The same for every spelling of a column that this database takes for one.
    pub(crate) fn column_key(&self, name: &str) -> String {
        match self.column_case {
            ColumnCase::Distinct => name.to_string(),
            ColumnCase::SameAscii => name.to_ascii_lowercase(),
            ColumnCase::Same => name.to_lowercase(),
        }
    }

    /// The table's name as SQL: `"schema"."table"`; without schemas, `"main"."table"`.
    pub fn table(&self, schema: &str, table: &str) -> String {
        match self.schemas {
            true => format!("{}.{}", self.ident(schema), self.ident(table)),
            // A temporary table of the same name would win over a bare one.
            false => format!("{}.{}", self.ident("main"), self.ident(table)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting() {
        assert_eq!(Dialect::POSTGRES.ident(r#"we"ird"#), r#""we""ird""#);
        assert_eq!(Dialect::POSTGRES.table("s", "t"), r#""s"."t""#);
        assert_eq!(Dialect::SQLITE.table("main", "t"), r#""main"."t""#);
        assert_eq!(Dialect::MYSQL.table("db", "a`b"), "`db`.`a``b`");
        assert_eq!(Dialect::POSTGRES.literal(r"it's C:\"), r"'it''s C:\'");
        assert_eq!(Dialect::MYSQL.literal(r"it's C:\"), r"'it''s C:\\'");
    }
}
