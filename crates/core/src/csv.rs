//! CSV (RFC 4180): a header row, fields quoted only when needed, NULL as an
//! empty field and an empty string as `""`. Written from results, read into a table.

use std::io::{self, Write};
use std::ops::Range;

use crate::{Dialect, ResultSet, Session, Transaction};

/// Rows per `insert`: big enough to load fast, small enough for any driver.
pub(crate) const INSERT_ROWS: usize = 500;

/// The rows of a CSV text, the header first; an unquoted empty field is NULL.
pub fn read(text: &str) -> Result<Vec<Vec<Option<String>>>, String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let (mut rows, mut row, mut field) = (vec![], vec![], String::new());
    let (mut quoted, mut in_quotes, mut line) = (false, false, 1);
    let mut chars = text.chars().peekable();
    let end_field = |row: &mut Vec<Option<String>>, field: &mut String, quoted: &mut bool| {
        row.push((*quoted || !field.is_empty()).then(|| std::mem::take(field)));
        *quoted = false;
    };
    while let Some(c) = chars.next() {
        match c {
            '"' if in_quotes && chars.peek() == Some(&'"') => {
                chars.next();
                field.push('"');
            }
            '"' if in_quotes => in_quotes = false,
            '"' if field.is_empty() && !quoted => (quoted, in_quotes) = (true, true),
            ',' if !in_quotes => end_field(&mut row, &mut field, &mut quoted),
            '\r' if !in_quotes && chars.peek() == Some(&'\n') => {}
            '\n' | '\r' if !in_quotes => {
                end_field(&mut row, &mut field, &mut quoted);
                rows.push(std::mem::take(&mut row));
                line += 1;
            }
            c => {
                if c == '\n' {
                    line += 1;
                }
                field.push(c);
            }
        }
    }
    if in_quotes {
        return Err(format!("Line {line}: missing closing quote."));
    }
    if !field.is_empty() || quoted || !row.is_empty() {
        end_field(&mut row, &mut field, &mut quoted);
        rows.push(row);
    }
    Ok(rows)
}

impl Session {
    /// Inserts the CSV `rows` (header first, naming the columns) into
    /// `schema.table`, all or none, and returns how many were inserted. `within`
    /// is the session's transaction from when the file was chosen: if one was
    /// open and has ended since, nothing is inserted.
    pub async fn import(&self, schema: &str, table: &str, rows: &[Vec<Option<String>>], within: Transaction) -> Result<usize, String> {
        self.apply_within(self.import_statements(schema, table, rows)?, within).await?;
        Ok(rows.len() - 1)
    }

    /// The statements [`Session::import`] runs, to show before importing.
    ///
    /// # Errors
    /// If the header or a row doesn't fit the others.
    pub fn import_statements(&self, schema: &str, table: &str, rows: &[Vec<Option<String>>]) -> Result<Vec<String>, String> {
        inserts(self.dialect(), schema, table, rows, |_| false)
    }

    /// The first of [`Session::import_statements`] to show, not to run: with the
    /// values of the columns that `hide` names as the placeholder.
    ///
    /// # Errors
    /// As there, for the rows it has.
    pub fn import_preview(&self, schema: &str, table: &str, rows: &[Vec<Option<String>>], hide: impl Fn(&str) -> bool) -> Result<String, String> {
        let first = &rows[..rows.len().min(1 + INSERT_ROWS)];
        Ok(inserts(self.dialect(), schema, table, first, hide)?.into_iter().next().unwrap_or_default())
    }
}

/// `insert` statements for the CSV `rows` (header first) into `schema.table`, with
/// the placeholder for the values of the columns that `hide` names.
fn inserts(dialect: Dialect, schema: &str, table: &str, rows: &[Vec<Option<String>>], hide: impl Fn(&str) -> bool) -> Result<Vec<String>, String> {
    let (header, rows) = rows.split_first().ok_or("The file is empty.")?;
    let names: Vec<String> = header.iter().map(|h| h.as_deref().unwrap_or("").trim().to_string()).collect();
    if let Some(i) = names.iter().position(String::is_empty) {
        return Err(format!("Missing name for header column {}.", i + 1));
    }
    if let Some((i, row)) = rows.iter().enumerate().find(|(_, r)| r.len() != names.len()) {
        return Err(format!("Row {} has {} fields; the header has {}.", i + 2, row.len(), names.len()));
    }
    for (i, row) in rows.iter().enumerate() {
        for (name, cell) in names.iter().zip(row) {
            crate::mask::refuse_placeholder(cell.as_deref().unwrap_or("")).map_err(|e| format!("Row {}, {name}: {e}", i + 2))?;
        }
    }
    let hidden: Vec<bool> = names.iter().map(|n| hide(n)).collect();
    let placeholder = Some(crate::mask::PLACEHOLDER.to_string());
    let shown = |(v, &hidden)| if hidden && Option::is_some(v) { &placeholder } else { v };
    let into = format!(
        "insert into {} ({}) values\n",
        dialect.table(schema, table),
        names.iter().map(|n| dialect.ident(n)).collect::<Vec<_>>().join(", ")
    );
    Ok(rows
        .chunks(INSERT_ROWS)
        .map(|chunk| {
            let values: Vec<String> = chunk
                .iter()
                .map(|r| format!("({})", r.iter().zip(&hidden).map(|c| crate::edit::literal(dialect, shown(c))).collect::<Vec<_>>().join(", ")))
                .collect();
            into.clone() + &values.join(",\n")
        })
        .collect())
}

/// Writes `rows` of `rs` as shown: masked values as the placeholder, which
/// [`Session::import`] refuses. Returns how many cells a spreadsheet would take
/// for a formula: they're written as they are, or reading them back would differ.
pub(crate) fn write(rs: &ResultSet, rows: Range<usize>, out: &mut impl Write) -> io::Result<u64> {
    let mut formulas = 0;
    let mut row = |cells: &mut dyn Iterator<Item = Option<&str>>| -> io::Result<()> {
        for (i, cell) in cells.enumerate() {
            if i > 0 {
                out.write_all(b",")?;
            }
            if let Some(text) = cell {
                formulas += u64::from(is_formula(text));
                field(out, text)?;
            }
        }
        out.write_all(b"\r\n")
    };
    row(&mut rs.columns.iter().map(|c| Some(c.as_str())))?;
    for r in rows {
        row(&mut (0..rs.columns.len()).map(|c| rs.shown(r, c)))?;
    }
    Ok(formulas)
}

/// Whether a spreadsheet opening `text` in a CSV would run it.
fn is_formula(text: &str) -> bool {
    text.starts_with(['=', '+', '-', '@', '\t', '\r']) && text.parse::<f64>().is_err()
}

fn field(out: &mut impl Write, text: &str) -> io::Result<()> {
    // An empty string is quoted, so it reads back differently from NULL.
    if text.is_empty() || text.contains([',', '"', '\n', '\r']) {
        write!(out, "\"{}\"", text.replace('"', "\"\""))
    } else {
        out.write_all(text.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::RT;
    use crate::{Chunk, ResultSet};

    #[test]
    fn reads_rfc4180() {
        let rows = read("\u{feff}id,note\r\n1,plain\r\n2,\r\n3,\"a,b\n\"\"c\"\"\"\r\n4,\"\"\n").unwrap();
        let s = |v: &str| Some(v.to_string());
        assert_eq!(rows, [vec![s("id"), s("note")], vec![s("1"), s("plain")], vec![s("2"), None], vec![s("3"), s("a,b\n\"c\"")], vec![s("4"), s("")]]);
        assert_eq!(read("a,b\n1,2").unwrap().len(), 2);
        assert!(read("a\n\"open").unwrap_err().contains("Line 2"));
    }

    /// What export writes, import reads back into a table: NULLs, empty strings,
    /// quotes, commas, line breaks, numbers.
    #[test]
    fn a_preview_hides_columns_but_not_null() {
        let session = Session::Synthetic { rows: 0, cols: 0 };
        let rows = read("id,email\n1,ana@example.com\n2,\n").unwrap();
        let shown = session.import_preview("public", "t", &rows, |c| c == "email").unwrap();
        assert!(shown.ends_with("values\n('1', '••••••'),\n('2', NULL)"), "{shown}");
        assert!(session.import_statements("public", "t", &rows).unwrap()[0].contains("ana@example.com"));
    }

    #[test]
    fn imports_what_export_wrote() {
        let mut sessions = vec![];
        let dir = std::env::temp_dir().join(format!("yadbc-csv-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.db");
        let _ = std::fs::remove_file(&path);
        rusqlite::Connection::open(&path).unwrap();
        sessions.push((Session::Sqlite(crate::Sqlite::new(path.to_string_lossy())), "main"));
        if let Ok(url) = std::env::var("YADBC_TEST_PG") {
            sessions.push((Session::Pg(RT.block_on(crate::Pg::connect_url(&url)).unwrap()), "public"));
        }
        if let Some(my) = crate::tests::mysql() {
            sessions.push((Session::Mysql(my), "yadbc_test"));
        }
        for (session, schema) in sessions {
            let run = |sql: &str| RT.block_on(session.apply(vec![sql.into()])).unwrap();
            run("drop table if exists yadbc_csv");
            run("create table yadbc_csv (id int primary key, note text, n double precision)");
            let mut csv = "note,id,n\n".to_string();
            for i in 0..1200 {
                csv += &format!("\"line {i}, \"\"q\"\"\nnext\",{i},{}.5\n", i * 2);
            }
            csv += ",5000,\n\"\",5001,1\n";
            let rows = read(&csv).unwrap();
            assert_eq!(inserts(session.dialect(), schema, "yadbc_csv", &rows, |_| false).unwrap().len(), 3);
            assert_eq!(RT.block_on(session.import(schema, "yadbc_csv", &rows, session.transaction())).unwrap(), 1202);
            let rs = RT.block_on(crate::schema::collect(session.query("select * from yadbc_csv order by id".into()))).unwrap();
            let mut out = vec![];
            write(&rs, 0..rs.rows(), &mut out).unwrap();
            let out = String::from_utf8(out).unwrap();
            assert_eq!(rs.rows(), 1202);
            assert!(out.contains("7,\"line 7, \"\"q\"\"\nnext\",14.5\r\n"), "{}", &out[..300]);
            assert!(out.ends_with("5000,,\r\n5001,\"\",1\r\n"), "{}", &out[out.len() - 60..]);
            // A bad row (a duplicate key) stops all of it.
            assert!(RT.block_on(session.import(schema, "yadbc_csv", &read("id\n9000\n1").unwrap(), session.transaction())).is_err());
            assert_eq!(RT.block_on(crate::schema::collect(session.query("select count(*) from yadbc_csv".into()))).unwrap().get(0, 0), Some("1202"));
            run("drop table yadbc_csv");
        }
        assert!(inserts(Dialect::SQLITE, "main", "t", &read("a,b\n1").unwrap(), |_| false).unwrap_err().contains("Row 2"));
    }

    #[test]
    fn masked_values_leave_as_placeholders_and_dont_come_back() {
        let mut rs = ResultSet::new(vec!["id".into(), "email".into()], vec![false, true]);
        let mut chunk = Chunk::new(2);
        for cell in [Some("1"), Some("ana@example.com"), Some("2"), None] {
            chunk.push(cell);
        }
        rs.append(chunk);
        let mut out = vec![];
        super::write(&rs, 0..rs.rows(), &mut out).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert_eq!(out, "id,email\r\n1,••••••\r\n2,\r\n");
        let error = inserts(Dialect::SQLITE, "main", "t", &read(&out).unwrap(), |_| false).unwrap_err();
        assert!(error.starts_with("Row 2, email: ••••••"), "{error}");
    }

    #[test]
    fn writes_rfc4180() {
        let mut rs = ResultSet::new(vec!["id".into(), "note, \"quoted\"".into()], vec![]);
        let mut chunk = Chunk::new(2);
        for cell in [Some("1"), Some("plain"), Some("2"), None, Some("3"), Some("a,b\n\"c\""), Some("4"), Some("")] {
            chunk.push(cell);
        }
        rs.append(chunk);
        let mut out = vec![];
        super::write(&rs, 0..rs.rows(), &mut out).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "id,\"note, \"\"quoted\"\"\"\r\n1,plain\r\n2,\r\n3,\"a,b\n\"\"c\"\"\"\r\n4,\"\"\r\n"
        );
    }

    #[test]
    fn formulas_are_told_from_numbers() {
        for text in ["=1+1", "@SUM(A1)", "+cmd|' /C calc'!A0", "-2+3", "\t=1"] {
            assert!(is_formula(text), "{text:?}");
        }
        for text in ["-5", "+1.5", "-1e-7", "a=1", ""] {
            assert!(!is_formula(text), "{text:?}");
        }
    }
}
