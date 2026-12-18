//! How each database spells the SQL that yadbc writes for you: table pages,
//! edits, CSV imports, a table's DDL, names inserted by autocomplete.
//!
//! Plain data, one constant per driver; [`crate::Session::dialect`] gives a
//! session's. What's the same everywhere isn't here: `limit`/`offset` paging,
//! and string literals with `''` for a quote (a driver whose server reads
//! backslashes in strings, as MySQL does, turns that off when it connects).

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Dialect {
    /// The quote around names that need one: `"`, or `` ` `` for MySQL.
    pub quote: char,
    /// Whether table names are written with their schema. Not on SQLite,
    /// whose one schema here is "main".
    pub schemas: bool,
}

impl Dialect {
    pub const POSTGRES: Dialect = Dialect { quote: '"', schemas: true };
    pub const SQLITE: Dialect = Dialect { quote: '"', schemas: false };

    /// `name` quoted, inner quotes doubled.
    pub fn ident(&self, name: &str) -> String {
        let q = self.quote;
        format!("{q}{}{q}", name.replace(q, &format!("{q}{q}")))
    }

    /// The table's name as SQL: `"schema"."table"`, or just `"table"`.
    pub fn table(&self, schema: &str, table: &str) -> String {
        match self.schemas {
            true => format!("{}.{}", self.ident(schema), self.ident(table)),
            false => self.ident(table),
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
        assert_eq!(Dialect::SQLITE.table("main", "t"), r#""t""#);
        let backtick = Dialect { quote: '`', schemas: true };
        assert_eq!(backtick.table("db", "a`b"), "`db`.`a``b`");
    }
}
