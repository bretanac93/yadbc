//! Results as CSV (RFC 4180): a header row, fields quoted only when needed, NULL as an empty field.

use std::io::{self, Write};

use crate::ResultSet;

pub fn write(rs: &ResultSet, out: impl Write) -> io::Result<()> {
    let mut out = io::BufWriter::with_capacity(1 << 16, out);
    let row = |out: &mut io::BufWriter<_>, cells: &mut dyn Iterator<Item = Option<&str>>| -> io::Result<()> {
        for (i, cell) in cells.enumerate() {
            if i > 0 {
                out.write_all(b",")?;
            }
            if let Some(text) = cell {
                field(out, text)?;
            }
        }
        out.write_all(b"\r\n")
    };
    row(&mut out, &mut rs.columns.iter().map(|c| Some(c.as_str())))?;
    for r in 0..rs.rows() {
        row(&mut out, &mut (0..rs.columns.len()).map(|c| rs.get(r, c)))?;
    }
    out.flush()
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
    use crate::{Chunk, ResultSet};

    #[test]
    fn writes_rfc4180() {
        let mut rs = ResultSet::new(vec!["id".into(), "note, \"quoted\"".into()]);
        let mut chunk = Chunk::new(2);
        for cell in [Some("1"), Some("plain"), Some("2"), None, Some("3"), Some("a,b\n\"c\""), Some("4"), Some("")] {
            chunk.push(cell);
        }
        rs.append(chunk);
        let mut out = vec![];
        super::write(&rs, &mut out).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "id,\"note, \"\"quoted\"\"\"\r\n1,plain\r\n2,\r\n3,\"a,b\n\"\"c\"\"\"\r\n4,\"\"\r\n"
        );
    }
}
