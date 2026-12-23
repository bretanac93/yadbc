//! Results written to a file as CSV, JSON, SQL inserts, Markdown or Excel, from
//! the rows already loaded and never by asking the database again. Every value
//! goes out as [`ResultSet::shown`]: a masked one as the placeholder.
//!
//! What a format can't hold is refused or noted, never dropped in silence.

use std::collections::{HashMap, HashSet};
use std::io::{self, BufWriter, Write};
use std::ops::Range;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use zip::ZipWriter;
use zip::write::SimpleFileOptions;

use crate::csv::INSERT_ROWS;
use crate::{Dialect, ResultSet, fmt_count};

/// A statement stops growing here even with fewer than [`INSERT_ROWS`] rows:
/// databases and their clients limit how long one may be.
const INSERT_BYTES: usize = 1 << 20;

/// Rows of an Excel sheet, the header included.
const SHEET_ROWS: usize = 1_048_576;
/// A sheet's XML stops short of 4 GB: past it the file needs an extension of
/// the ZIP format (zip64) that Excel doesn't reliably open.
const SHEET_BYTES: usize = 4_000_000_000;
const SHEET_COLUMNS: usize = 16_384;
/// Characters of an Excel cell, counted in UTF-16 as Excel does.
const CELL_CHARS: usize = 32_767;

#[derive(Clone, Debug, PartialEq)]
pub enum Format {
    Csv,
    Json,
    /// `into`: the table, as [`table_name`] spells it.
    Sql { dialect: Dialect, into: String },
    Markdown,
    Excel,
}

impl Format {
    pub fn extension(&self) -> &'static str {
        match self {
            Format::Csv => "csv",
            Format::Json => "json",
            Format::Sql { .. } => "sql",
            Format::Markdown => "md",
            Format::Excel => "xlsx",
        }
    }
}

/// The table named by `text`, typed as `table` or `schema.table`, as SQL. Names
/// are taken as written, so one holding a dot has to be quoted.
///
/// # Errors
/// When it isn't one or two names.
pub fn table_name(text: &str, dialect: Dialect) -> Result<String, String> {
    let bad = || "Enter a table name, or schema.table.".to_string();
    let q = dialect.quote;
    let (mut names, mut rest) = (vec![], text.trim());
    loop {
        let (name, after) = match rest.strip_prefix(q) {
            Some(inside) => unquote(inside, q).ok_or_else(|| format!("Missing closing {q} in the table name."))?,
            None => {
                let end = rest.find('.').unwrap_or(rest.len());
                (rest[..end].trim().to_string(), &rest[end..])
            }
        };
        if name.is_empty() {
            return Err(bad());
        }
        names.push(name);
        match after.trim_start() {
            "" => break,
            more => rest = more.strip_prefix('.').ok_or_else(bad)?.trim_start(),
        }
    }
    match &names[..] {
        [table] if !dialect.schemas => Ok(dialect.table("main", table)),
        [table] => Ok(dialect.ident(table)),
        // Not `Dialect::table`, which would drop the name of an attached database.
        [schema, table] => Ok(format!("{}.{}", dialect.ident(schema), dialect.ident(table))),
        _ => Err(bad()),
    }
}

/// The name up to the closing quote, with doubled ones undone, and what follows.
fn unquote(mut inside: &str, q: char) -> Option<(String, &str)> {
    let mut name = String::new();
    loop {
        let (text, after) = inside.split_once(q)?;
        name += text;
        match after.strip_prefix(q) {
            Some(more) => {
                name.push(q);
                inside = more;
            }
            None => return Some((name, after)),
        }
    }
}

/// `schema.table` as [`table_name`] reads it back, quoted only where needed.
pub fn spell_table(schema: &str, table: &str, dialect: Dialect) -> String {
    let name = |n: &str| if n.contains(['.', dialect.quote]) || n.trim() != n { dialect.ident(n) } else { n.to_string() };
    if dialect.schemas { format!("{}.{}", name(schema), name(table)) } else { name(table) }
}

/// Why `rows` can't be written as `format`, as far as it shows without reading
/// every cell.
pub fn refusal(rs: &ResultSet, rows: Range<usize>, format: &Format) -> Option<String> {
    match format {
        Format::Sql { dialect, .. } => {
            let mut seen = HashSet::new();
            if let Some(name) = rs.columns.iter().find(|c| !seen.insert(dialect.column_key(c))) {
                return Some(format!("Two columns are named “{name}”, and an insert can name each only once. Rename one with AS and run again."));
            }
            rs.sizes(rows).next().map(|(_, col)| {
                format!("“{}” holds binary values, and the result has only their sizes. Select hex() of it, or leave it out.", rs.columns[col])
            })
        }
        Format::Excel if rs.columns.len() > SHEET_COLUMNS => {
            Some(format!("An Excel sheet holds {} columns. Export as CSV or JSON instead.", fmt_count(SHEET_COLUMNS as u64)))
        }
        _ => None,
    }
}

/// Writes `rows` of `rs` as `format`, until `stop` is set. Returns what the user
/// should know about the file, a sentence each.
///
/// # Errors
/// When `out` fails, or the format can't hold the rows: see [`refusal`]; Excel
/// also refuses a cell that's too long for it, and SQL one with a NUL character.
/// Being stopped is an error too.
///
/// # Panics
/// If `rows` goes past the result's.
pub fn write(rs: &ResultSet, rows: Range<usize>, format: &Format, out: impl Write, stop: &AtomicBool) -> io::Result<Vec<String>> {
    if let Some(why) = refusal(rs, rows.clone(), format) {
        return Err(io::Error::other(why));
    }
    let mut out = BufWriter::with_capacity(1 << 16, Stoppable { out, stop });
    let mut notes = vec![];
    match format {
        Format::Csv => match crate::csv::write(rs, rows.clone(), &mut out)? {
            0 => {}
            1 => notes.push("1 value starts like a formula: a spreadsheet may run it. Excel format keeps it as text.".into()),
            n => notes.push(format!("{} values start like formulas: a spreadsheet may run them. Excel format keeps them as text.", fmt_count(n))),
        },
        Format::Json => json(rs, rows.clone(), &mut out, stop)?,
        Format::Sql { dialect, into } => inserts(rs, rows.clone(), *dialect, into, &mut out)?,
        Format::Markdown => markdown(rs, rows.clone(), &mut out)?,
        Format::Excel => {
            let sheets = excel(rs, rows.clone(), SHEET_ROWS, &mut out, stop)?;
            if sheets > 1 {
                notes.push(format!("The rows continue across {sheets} sheets, as one holds {}.", fmt_count(SHEET_ROWS as u64)));
            }
        }
    }
    out.flush()?;
    match rs.sizes(rows).count() {
        0 => {}
        1 => notes.push("1 binary value was written as its size.".into()),
        n => notes.push(format!("{} binary values were written as their sizes.", fmt_count(n as u64))),
    }
    Ok(notes)
}

/// Like [`write()`], to the file at `path`, which appears or changes only once
/// everything is written: until then the rows are in a temporary file beside it.
/// `None` when `stop` was set before that.
///
/// # Errors
/// As there, or if the file can't be made or replaced.
pub fn save(rs: &ResultSet, rows: Range<usize>, format: &Format, path: &Path, stop: &AtomicBool) -> Result<Option<Vec<String>>, String> {
    match replace(rs, rows, format, path, stop) {
        // Whatever it failed with: stopping is one way to fail.
        Err(_) if stop.load(Ordering::Relaxed) => Ok(None),
        done => done.map_err(|e| format!("Couldn't export to {}: {e}", path.display())),
    }
}

fn replace(rs: &ResultSet, rows: Range<usize>, format: &Format, path: &Path, stop: &AtomicBool) -> io::Result<Option<Vec<String>>> {
    // Through a link, so that what it points to is replaced and not the link.
    let path = &match std::fs::canonicalize(path) {
        Ok(real) => real,
        Err(e) if std::fs::symlink_metadata(path).is_ok_and(|m| m.is_symlink()) => {
            return Err(io::Error::new(e.kind(), "it's a link to a file that doesn't exist or can't be reached"));
        }
        Err(_) => path.to_path_buf(),
    };
    let old = std::fs::metadata(path).ok();
    if old.as_ref().is_some_and(|m| m.permissions().readonly()) {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "the file is read-only"));
    }
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let file = temporary(dir, old.is_some())?;
    let notes = write(rs, rows, format, file.as_file(), stop)?;
    if let Some(old) = old {
        take_access(file.as_file(), &old)?;
    }
    // On the disk before it takes the old one's place, also if the power fails.
    file.as_file().sync_all()?;
    if stop.load(Ordering::Relaxed) {
        return Ok(None);
    }
    file.persist(path)?;
    Ok(Some(notes))
}

/// The file to write to first, removed when dropped. When it `replaces` another,
/// only the owner may read it until it gets that one's permissions, which can be
/// as strict; otherwise it's as any new file, with what the umask leaves.
fn temporary(dir: &Path, replaces: bool) -> io::Result<tempfile::NamedTempFile> {
    let mut temp = tempfile::Builder::new();
    temp.prefix(".yadbc-export-");
    #[cfg(unix)]
    let everyone = std::os::unix::fs::PermissionsExt::from_mode(0o666);
    #[cfg(unix)]
    if !replaces {
        temp.permissions(everyone);
    }
    #[cfg(not(unix))]
    let _ = replaces;
    temp.tempfile_in(dir)
}

/// Lets those read and write `file` who could `old`, which it's about to replace.
fn take_access(file: &std::fs::File, old: &std::fs::Metadata) -> io::Result<()> {
    #[cfg(unix)]
    let permissions = {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt, fchown};
        // A new file has its directory's group, which the old one's mode isn't about.
        let same_group = fchown(file, None, Some(old.gid())).is_ok();
        PermissionsExt::from_mode(mode_for(old.permissions().mode(), same_group))
    };
    #[cfg(not(unix))]
    let permissions = old.permissions();
    file.set_permissions(permissions)
}

/// The old file's `mode`, without what it lets its group do if the new file is
/// another group's.
#[cfg(unix)]
fn mode_for(mode: u32, same_group: bool) -> u32 {
    if same_group { mode } else { mode & !0o070 }
}

/// Fails the next write once `stop` is set.
struct Stoppable<'a, W> {
    out: W,
    stop: &'a AtomicBool,
}

impl<W: Write> Write for Stoppable<'_, W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        go_on(self.stop)?;
        self.out.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

/// Fails once `stop` is set.
fn go_on(stop: &AtomicBool) -> io::Result<()> {
    match stop.load(Ordering::Relaxed) {
        // Not `Interrupted`, which `write_all` tries again.
        true => Err(io::Error::other(crate::transaction::CANCELED)),
        false => Ok(()),
    }
}

/// An error naming the cell that `format` can't hold.
fn bad_cell(rs: &ResultSet, row: usize, col: usize, why: impl std::fmt::Display) -> io::Error {
    io::Error::other(format!("Row {}, “{}”: {why}", fmt_count(row as u64 + 1), rs.columns[col]))
}

/// Which columns hold only numbers (and NULLs) in the whole result. The rows
/// come as text whatever their type, so this goes by their looks, and by column:
/// one zip code with a leading zero keeps all of them text.
fn numeric(rs: &ResultSet, stop: &AtomicBool) -> io::Result<Vec<bool>> {
    // Nothing is written meanwhile, which is when a stop is noticed otherwise.
    const CHECK_EVERY: usize = 4096;
    let column = |c| {
        if rs.is_masked(c) {
            return Ok(false);
        }
        for r in 0..rs.rows() {
            if r % CHECK_EVERY == 0 {
                go_on(stop)?;
            }
            if !rs.get(r, c).is_none_or(is_number) {
                return Ok(false);
            }
        }
        Ok(true)
    };
    (0..rs.columns.len()).map(column).collect()
}

/// Whether `text` is a JSON number that a program reading it as a double, as
/// Excel and JavaScript do, gets right: a long id would come out as another one.
fn is_number(text: &str) -> bool {
    let unsigned = text.strip_prefix('-').unwrap_or(text);
    let (mantissa, exponent) = unsigned.split_once(['e', 'E']).map_or((unsigned, None), |(m, e)| (m, Some(e)));
    let (whole, fraction) = mantissa.split_once('.').map_or((mantissa, None), |(w, f)| (w, Some(f)));
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if !digits(whole)
        || (whole.len() > 1 && whole.starts_with('0'))
        || !fraction.is_none_or(digits)
        || !exponent.is_none_or(|e| digits(e.strip_prefix(['+', '-']).unwrap_or(e)))
    {
        return false;
    }
    if exponent.is_none() && mantissa.len() <= 15 {
        return true;
    }
    let significant = |mantissa: &str| mantissa.replace('.', "").trim_matches('0').to_string();
    let (value, ours) = (unsigned.parse::<f64>().unwrap_or(f64::INFINITY), significant(mantissa));
    // Within what both a double and Excel hold.
    if !ours.is_empty() && !(1e-307..1e307).contains(&value) {
        return false;
    }
    // Excel shows 15 digits. A float's last ones may go past that; a whole number's may not.
    ours.len() <= 15 || ((fraction.is_some() || exponent.is_some()) && format!("{value:e}").split('e').next().is_some_and(|m| significant(m) == ours))
}

/// `names` with a number added to a repeated one: a JSON object with a key twice
/// loses one of the values in most readers.
pub fn unique(names: &[impl AsRef<str>]) -> Vec<String> {
    let mut taken: HashSet<String> = names.iter().map(|n| n.as_ref().to_string()).collect();
    // The number to try next for each name seen.
    let mut next: HashMap<&str, usize> = HashMap::new();
    names
        .iter()
        .map(|name| {
            let name = name.as_ref();
            let Some(number) = next.get_mut(name) else {
                next.insert(name, 2);
                return name.to_string();
            };
            loop {
                let numbered = format!("{name}_{number}");
                *number += 1;
                if taken.insert(numbered.clone()) {
                    return numbered;
                }
            }
        })
        .collect()
}

/// An array with an object a row, each on its own line.
fn json(rs: &ResultSet, rows: Range<usize>, out: &mut impl Write, stop: &AtomicBool) -> io::Result<()> {
    let numeric = numeric(rs, stop)?;
    let keys = unique(&rs.columns).iter().map(serde_json::to_string).collect::<Result<Vec<_>, _>>()?;
    out.write_all(b"[")?;
    for (i, r) in rows.enumerate() {
        out.write_all(if i == 0 { b"\n{" } else { b",\n{" })?;
        for (c, key) in keys.iter().enumerate() {
            if c > 0 {
                out.write_all(b",")?;
            }
            write!(out, "{key}:")?;
            match rs.shown(r, c) {
                None => out.write_all(b"null")?,
                Some(number) if numeric[c] => out.write_all(number.as_bytes())?,
                Some(text) => serde_json::to_writer(&mut *out, text)?,
            }
        }
        out.write_all(b"}")?;
    }
    out.write_all(b"\n]\n")
}

/// Values go in as quoted text, as in a grid's edits: see [`crate::edit::literal`].
fn inserts(rs: &ResultSet, rows: Range<usize>, dialect: Dialect, into: &str, out: &mut impl Write) -> io::Result<()> {
    let names = rs.columns.iter().map(|c| dialect.ident(c)).collect::<Vec<_>>().join(", ");
    let (mut line, mut in_statement, mut bytes) = (String::new(), 0, 0);
    let last = rows.end;
    for r in rows {
        line.clear();
        for c in 0..rs.columns.len() {
            line += if c == 0 { "(" } else { ", " };
            match rs.shown(r, c) {
                None => line += "NULL",
                // Databases and their clients take it for the end of the script, or refuse it.
                Some(text) if text.contains('\0') => {
                    return Err(bad_cell(rs, r, c, "holds a NUL character, which SQL text can't. Export as CSV or JSON instead."));
                }
                Some(text) => line += &dialect.literal(text),
            }
        }
        if in_statement == 0 {
            writeln!(out, "insert into {into} ({names}) values")?;
        }
        out.write_all(line.as_bytes())?;
        (in_statement, bytes) = (in_statement + 1, bytes + line.len());
        let ends = in_statement == INSERT_ROWS || bytes >= INSERT_BYTES || r + 1 == last;
        out.write_all(if ends { b");\n" } else { b"),\n" })?;
        if ends {
            (in_statement, bytes) = (0, 0);
        }
    }
    Ok(())
}

/// A GitHub-flavoured table. NULL is in italics, which no text comes out as.
fn markdown(rs: &ResultSet, rows: Range<usize>, out: &mut impl Write) -> io::Result<()> {
    let mut line = String::new();
    let mut row = |cells: &mut dyn Iterator<Item = Option<&str>>| {
        line.clear();
        for cell in cells {
            line += "| ";
            match cell {
                Some(text) => markdown_cell(&mut line, text),
                None => line += "*NULL*",
            }
            line.push(' ');
        }
        line += "|\n";
        out.write_all(line.as_bytes())
    };
    row(&mut rs.columns.iter().map(|c| Some(c.as_str())))?;
    row(&mut rs.columns.iter().map(|_| Some("---")))?;
    for r in rows {
        row(&mut (0..rs.columns.len()).map(|c| rs.shown(r, c)))?;
    }
    Ok(())
}

/// `text` so that it's read as is: no cell ends early, no tag or emphasis appears.
fn markdown_cell(out: &mut String, text: &str) {
    let mut before = ' ';
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' if chars.peek() == Some(&'\n') => {}
            '\n' | '\r' => *out += "<br>",
            // Within a word it's only itself: `user_id` stays readable.
            '_' if before.is_alphanumeric() && chars.peek().is_some_and(|n| n.is_alphanumeric()) => out.push(c),
            '\\' | '|' | '`' | '*' | '_' | '[' | ']' | '<' | '>' | '&' | '~' => out.extend(['\\', c]),
            c => out.push(c),
        }
        before = c;
    }
}

const XML: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n";
const SPREADSHEET: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
const RELATIONS: &str = "http://schemas.openxmlformats.org/package/2006/relationships";
const OFFICE: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const CONTENT: &str = "application/vnd.openxmlformats-officedocument.spreadsheetml";

/// A workbook with the header on top of each sheet and at most `sheet_rows` rows
/// in one. Text is never a formula there. NULL is a cell left out, an empty
/// string an empty text. Returns how many sheets it took.
fn excel(rs: &ResultSet, rows: Range<usize>, sheet_rows: usize, out: &mut impl Write, stop: &AtomicBool) -> io::Result<usize> {
    let numeric = numeric(rs, stop)?;
    let letters: Vec<String> = (0..rs.columns.len()).map(column_letters).collect();
    let mut zip = ZipWriter::new_stream(out);
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    let mut rows = rows.peekable();
    let (mut sheets, mut xml) = (0, String::new());
    // One sheet even without rows, for the header.
    while sheets == 0 || rows.peek().is_some() {
        sheets += 1;
        zip.start_file(format!("xl/worksheets/sheet{sheets}.xml"), options)?;
        xml.clear();
        xml += &format!("{XML}<worksheet xmlns=\"{SPREADSHEET}\"><sheetData><row r=\"1\">");
        for (name, letter) in rs.columns.iter().zip(&letters) {
            text_cell(&mut xml, letter, 1, name)?;
        }
        xml += "</row>";
        let (mut n, mut bytes) = (1, 0);
        while n < sheet_rows && bytes < SHEET_BYTES && let Some(r) = rows.next() {
            n += 1;
            xml += &format!("<row r=\"{n}\">");
            for (c, letter) in letters.iter().enumerate() {
                match rs.shown(r, c) {
                    None => {}
                    Some(number) if numeric[c] => xml += &format!("<c r=\"{letter}{n}\"><v>{number}</v></c>"),
                    Some(text) => text_cell(&mut xml, letter, n, text).map_err(|e| bad_cell(rs, r, c, e))?,
                }
            }
            xml += "</row>";
            bytes += xml.len();
            zip.write_all(xml.as_bytes())?;
            xml.clear();
        }
        xml += "</sheetData></worksheet>";
        zip.write_all(xml.as_bytes())?;
    }
    let each = |part: &dyn Fn(usize) -> String| (1..=sheets).map(part).collect::<String>();
    let parts = [
        (
            "[Content_Types].xml",
            format!(
                "<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\">\
                 <Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/>\
                 <Default Extension=\"xml\" ContentType=\"application/xml\"/>\
                 <Override PartName=\"/xl/workbook.xml\" ContentType=\"{CONTENT}.sheet.main+xml\"/>{}</Types>",
                each(&|n| format!("<Override PartName=\"/xl/worksheets/sheet{n}.xml\" ContentType=\"{CONTENT}.worksheet+xml\"/>"))
            ),
        ),
        (
            "_rels/.rels",
            format!("<Relationships xmlns=\"{RELATIONS}\"><Relationship Id=\"rId1\" Type=\"{OFFICE}/officeDocument\" Target=\"xl/workbook.xml\"/></Relationships>"),
        ),
        (
            "xl/workbook.xml",
            format!(
                "<workbook xmlns=\"{SPREADSHEET}\" xmlns:r=\"{OFFICE}\"><sheets>{}</sheets></workbook>",
                each(&|n| format!("<sheet name=\"Sheet{n}\" sheetId=\"{n}\" r:id=\"rId{n}\"/>"))
            ),
        ),
        (
            "xl/_rels/workbook.xml.rels",
            format!(
                "<Relationships xmlns=\"{RELATIONS}\">{}</Relationships>",
                each(&|n| format!("<Relationship Id=\"rId{n}\" Type=\"{OFFICE}/worksheet\" Target=\"worksheets/sheet{n}.xml\"/>"))
            ),
        ),
    ];
    for (name, part) in parts {
        zip.start_file(name, options)?;
        zip.write_all(XML.as_bytes())?;
        zip.write_all(part.as_bytes())?;
    }
    zip.finish()?;
    Ok(sheets)
}

/// The column's name in a cell reference: A to Z, then AA.
fn column_letters(col: usize) -> String {
    let last = char::from(b'A' + (col % 26) as u8);
    if col < 26 { last.to_string() } else { column_letters(col / 26 - 1) + &last.to_string() }
}

fn text_cell(xml: &mut String, letter: &str, row: usize, text: &str) -> io::Result<()> {
    // Bytes first: they're at least as many, and already known.
    if text.len() > CELL_CHARS && text.encode_utf16().count() > CELL_CHARS {
        return Err(io::Error::other(format!("longer than the {} characters an Excel cell holds. Export as CSV or JSON instead.", fmt_count(CELL_CHARS as u64))));
    }
    *xml += &format!("<c r=\"{letter}{row}\" t=\"inlineStr\"><is><t xml:space=\"preserve\">");
    for (i, c) in text.char_indices() {
        match c {
            '&' => *xml += "&amp;",
            '<' => *xml += "&lt;",
            '>' => *xml += "&gt;",
            // XML can't hold these, so Excel spells them out, and a text that
            // already looks like that has its underscore spelled out.
            '\0'..='\x08' | '\x0b'..='\x1f' | '\u{fffe}' | '\u{ffff}' => *xml += &format!("_x{:04X}_", c as u32),
            '_' if is_escape(&text.as_bytes()[i..]) => *xml += "_x005F_",
            c => xml.push(c),
        }
    }
    *xml += "</t></is></c>";
    Ok(())
}

/// Whether Excel would read the start of `text` as a character spelled out: `_x000D_`.
fn is_escape(text: &[u8]) -> bool {
    matches!(text, [b'_', b'x', hex @ ..] if hex.len() > 4 && hex[..4].iter().all(u8::is_ascii_hexdigit) && hex[4] == b'_')
}

#[cfg(test)]
mod tests {
    use calamine::{Data, Reader as _};

    use super::*;
    use crate::query::RT;
    use crate::schema::collect;
    use crate::{Chunk, Session};

    /// Never set.
    static GO: AtomicBool = AtomicBool::new(false);

    fn result(columns: &[&str], cells: &[Option<&str>]) -> ResultSet {
        let mut rs = ResultSet::new(columns.iter().map(|c| c.to_string()).collect(), vec![]);
        // A chunk a row, so that cells are found across chunks.
        for row in cells.chunks(columns.len()) {
            let mut chunk = Chunk::new(columns.len());
            row.iter().for_each(|cell| chunk.push(*cell));
            rs.append(chunk);
        }
        rs
    }

    fn text(rs: &ResultSet, rows: Range<usize>, format: &Format) -> String {
        let mut out = vec![];
        write(rs, rows, format, &mut out, &GO).unwrap();
        String::from_utf8(out).unwrap()
    }

    fn sheets(file: Vec<u8>) -> Vec<Vec<Vec<Data>>> {
        let mut book = calamine::Xlsx::new(io::Cursor::new(file)).unwrap();
        book.worksheets().into_iter().map(|(_, sheet)| sheet.rows().map(<[Data]>::to_vec).collect()).collect()
    }

    fn sql(dialect: Dialect) -> Format {
        Format::Sql { dialect, into: dialect.ident("t") }
    }

    #[test]
    fn numbers_a_double_would_change_stay_text() {
        for number in ["0", "-5", "1.50", "0.001", "1e+20", "-1.5E-7", "123456789012345", "0.30000000000000004", "1.2345678901234567e+20", "0.000000000000000000", "1000000000000000000"] {
            assert!(is_number(number), "{number}");
        }
        for text in ["", "-", "007", "+1", "1.", ".5", "1e", "NaN", "inf", "0x10", "1,000", " 1", "1 ", "1e999", "1e-999", "9007199254740993", "9007199254740992", "3.14159265358979323846"] {
            assert!(!is_number(text), "{text}");
        }
    }

    #[test]
    fn json_reads_back() {
        let rs = result(
            &["id", "zip", "id", "id_2", "big"],
            &[
                Some("1"), Some("02134"), Some("a \"b\"\n\u{1}\\"), None, Some("9007199254740993"),
                Some("2.50"), Some("90210"), Some(""), Some("NULL"), Some("1"),
            ],
        );
        let json: serde_json::Value = serde_json::from_str(&text(&rs, 0..2, &Format::Json)).unwrap();
        assert_eq!(json, serde_json::json!([
            {"id": 1, "zip": "02134", "id_3": "a \"b\"\n\u{1}\\", "id_2": null, "big": "9007199254740993"},
            {"id": 2.5, "zip": "90210", "id_3": "", "id_2": "NULL", "big": "1"},
        ]));
        // The type goes by the whole result, whichever rows are picked.
        assert_eq!(text(&rs, 1..2, &Format::Json), "[\n{\"id\":2.50,\"zip\":\"90210\",\"id_3\":\"\",\"id_2\":\"NULL\",\"big\":\"1\"}\n]\n");
        assert_eq!(serde_json::from_str::<Vec<()>>(&text(&rs, 0..0, &Format::Json)).unwrap(), []);
    }

    #[test]
    fn markdown_shows_text_as_it_is() {
        let rs = result(&["user_id", "a|b"], &[Some("x\r\ny"), None, Some("NULL"), Some(r"<b>*\_|"), Some("__init__"), Some("")]);
        assert_eq!(
            text(&rs, 0..3, &Format::Markdown),
            "| user_id | a\\|b |\n| --- | --- |\n| x<br>y | *NULL* |\n| NULL | \\<b\\>\\*\\\\\\_\\| |\n| \\_\\_init\\_\\_ |  |\n"
        );
    }

    #[test]
    fn excel_reads_back_with_formulas_as_text() {
        let rs = result(
            &["n", "v", "n"],
            &[Some("1.5"), Some("=1+1"), Some("007"), None, Some("a <b> & \"c\"\n  d "), Some("8"), Some("-2"), Some(""), Some("9")],
        );
        let mut out = vec![];
        assert_eq!(write(&rs, 0..3, &Format::Excel, &mut out, &GO).unwrap(), [""; 0]);
        let s = |v: &str| Data::String(v.into());
        assert_eq!(sheets(out), [[
            vec![s("n"), s("v"), s("n")],
            vec![Data::Float(1.5), s("=1+1"), s("007")],
            vec![Data::Empty, s("a <b> & \"c\"\n  d "), s("8")],
            vec![Data::Float(-2.), s(""), s("9")],
        ]]);
    }

    #[test]
    fn excel_spells_out_what_xml_cant_hold() {
        let mut xml = String::new();
        text_cell(&mut xml, "A", 1, "\u{1}\r_x000D_ _x_ \u{ffff}").unwrap();
        assert!(xml.contains(">_x0001__x000D__x005F_x000D_ _x_ _xFFFF_<"), "{xml}");
        assert_eq!([0, 25, 26, 701, 702, 16_383].map(column_letters), ["A", "Z", "AA", "ZZ", "AAA", "XFD"]);
    }

    #[test]
    fn excel_goes_on_in_another_sheet() {
        let rs = result(&["n"], &["1", "2", "3", "4", "5"].map(Some));
        let split = |rows, limit| {
            let mut out = vec![];
            let count = excel(&rs, rows, limit, &mut out, &GO).unwrap();
            let sheets = sheets(out);
            assert_eq!(count, sheets.len());
            sheets.iter().map(|rows| rows.iter().map(|row| row[0].to_string()).collect::<Vec<_>>().join(" ")).collect::<Vec<_>>()
        };
        assert_eq!(split(0..5, 3), ["n 1 2", "n 3 4", "n 5"]);
        assert_eq!(split(0..4, 3), ["n 1 2", "n 3 4"], "no empty sheet after a full one");
        assert_eq!(split(0..0, 3), ["n"]);
    }

    #[test]
    fn excel_refuses_a_cell_it_would_cut() {
        // Two bytes and one unit each: the longest that fits, then one more.
        let (fits, long) = ("é".repeat(CELL_CHARS), "é".repeat(CELL_CHARS + 1));
        assert!(write(&result(&["doc"], &[Some(&fits)]), 0..1, &Format::Excel, vec![], &GO).is_ok());
        let error = write(&result(&["doc"], &[Some("x"), Some(&long)]), 0..2, &Format::Excel, vec![], &GO).unwrap_err().to_string();
        assert!(error.starts_with("Row 2, “doc”: longer than the 32,767"), "{error}");
    }

    #[test]
    fn values_kept_as_sizes_are_noted_or_refused() {
        let mut chunk = Chunk::new(2);
        for i in 0..3 {
            chunk.push(Some("<blob 3 bytes>"));
            if i == 1 { chunk.push_size(3) } else { chunk.push(None) }
        }
        let mut rs = ResultSet::new(vec!["a".into(), "b".into()], vec![]);
        rs.append(chunk.clone());
        rs.append(chunk.clone());
        assert_eq!(rs.sizes(0..6).collect::<Vec<_>>(), [(1, 1), (4, 1)], "the text that looks like one isn't");
        assert_eq!(write(&rs, 2..6, &Format::Json, vec![], &GO).unwrap(), ["1 binary value was written as its size."]);
        assert!(refusal(&rs, 0..2, &sql(Dialect::SQLITE)).unwrap().starts_with("“b” holds binary"));
        assert!(write(&rs, 0..2, &sql(Dialect::SQLITE), vec![], &GO).is_err());
        assert_eq!(refusal(&rs, 2..4, &sql(Dialect::SQLITE)), None, "not among these rows");
        let mut masked = ResultSet::new(rs.columns.clone(), vec![false, true]);
        masked.append(chunk);
        assert_eq!(refusal(&masked, 0..3, &sql(Dialect::SQLITE)), None);
    }

    #[test]
    fn masked_values_leave_as_placeholders() {
        let mut rs = ResultSet::new(vec!["id".into(), "pin".into()], vec![false, true]);
        let mut chunk = Chunk::new(2);
        [Some("1"), Some("4321"), Some("2"), None].into_iter().for_each(|cell| chunk.push(cell));
        rs.append(chunk);
        for format in [Format::Csv, Format::Json, Format::Markdown, sql(Dialect::POSTGRES)] {
            let out = text(&rs, 0..2, &format);
            assert!(out.contains("••••••") && !out.contains("4321"), "{out}");
        }
        let mut out = vec![];
        write(&rs, 0..2, &Format::Excel, &mut out, &GO).unwrap();
        assert_eq!(sheets(out)[0][1..], [[Data::Float(1.), Data::String("••••••".into())], [Data::Float(2.), Data::Empty]]);
    }

    #[test]
    fn table_names_are_quoted_as_typed() {
        let (pg, lite, my) = (Dialect::POSTGRES, Dialect::SQLITE, Dialect::MYSQL);
        for (text, dialect, name) in [
            ("users", pg, r#""users""#),
            (" public . Users ", pg, r#""public"."Users""#),
            (r#""a.b"."c""d""#, pg, r#""a.b"."c""d""#),
            ("users", lite, r#""main"."users""#),
            ("temp.users", lite, r#""temp"."users""#),
            ("shop.odd name", my, "`shop`.`odd name`"),
            ("`a``b`", my, "`a``b`"),
        ] {
            assert_eq!(table_name(text, dialect).as_deref(), Ok(name), "{text}");
        }
        for bad in ["", " ", "a.", ".a", "a.b.c", r#""open"#, r#""a"b"#] {
            assert!(table_name(bad, pg).is_err(), "{bad}");
        }
        for (dialect, table) in [(pg, "a.b"), (pg, " c"), (my, "d`e"), (lite, "f")] {
            assert_eq!(table_name(&spell_table("main", table, dialect), dialect), Ok(dialect.table("main", table)));
        }
        assert_eq!(spell_table("public", "users", pg), "public.users");
    }

    #[test]
    fn inserts_come_in_statements_of_a_bounded_size() {
        let rs = result(&["id"], &vec![Some("1"); INSERT_ROWS + 1]);
        let out = text(&rs, 0..INSERT_ROWS + 1, &sql(Dialect::SQLITE));
        assert_eq!(out.matches("insert into").count(), 2);
        assert!(out.ends_with("('1');\ninsert into \"t\" (\"id\") values\n('1');\n"), "{}", &out[out.len() - 60..]);
        let big = "x".repeat(INSERT_BYTES / 2);
        let rs = result(&["doc"], &[Some(&big), Some(&big), Some("y")]);
        assert_eq!(text(&rs, 0..3, &sql(Dialect::SQLITE)).matches("insert into").count(), 2);
        assert!(refusal(&result(&["id", "id"], &[]), 0..0, &sql(Dialect::SQLITE)).unwrap().contains("“id”"));
    }

    /// The script puts the same rows in a copy of the table, on each database.
    #[test]
    fn inserts_run_where_they_came_from() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        rusqlite::Connection::open(&path).unwrap();
        let mut sessions = vec![(Session::Sqlite(crate::Sqlite::new(path.to_string_lossy())), "main", "blob")];
        if let Ok(url) = std::env::var("YADBC_TEST_PG") {
            sessions.push((Session::Pg(RT.block_on(crate::Pg::connect_url(&url)).unwrap()), "public", "bytea"));
        }
        if let Some(my) = crate::tests::mysql() {
            sessions.push((Session::Mysql(my), "yadbc_test", "blob"));
        }
        for (session, schema, binary) in sessions {
            let d = session.dialect();
            let run = |sql: String| RT.block_on(collect(session.query(sql))).map_err(|e| format!("{d:?}: {e}")).unwrap();
            let (from, to) = (d.table(schema, "yadbc_export"), d.table(schema, "yadbc_export 'copy"));
            let (odd, note) = (d.ident("odd \"`name"), d.literal("it's C:\\n \"q\"\n-- ; $$ é"));
            for table in [&from, &to] {
                run(format!("drop table if exists {table}"));
                run(format!("create table {table} (id int primary key, {odd} text, n double precision, d decimal(20, 4), b {binary})"));
            }
            run(format!("insert into {from} (id, {odd}, n, d) values (1, {note}, 0.1, 1234567890.5), (2, '', null, -1), (3, null, -1e30, null)"));
            // Postgres sends the bytes themselves, so they go along.
            if binary == "bytea" {
                run(format!("update {from} set b = '\\x00ff27' where id = 2"));
            }
            let query = |table: &str| run(format!("select * from {table} order by id"));
            let rs = query(&from);
            let into = table_name(&spell_table(schema, "yadbc_export 'copy", d), d).unwrap();
            run(text(&rs, 0..rs.rows(), &Format::Sql { dialect: d, into }));
            let copy = query(&to);
            assert_eq!(copy.rows(), 3, "{d:?}");
            for (r, c) in (0..3).flat_map(|r| (0..5).map(move |c| (r, c))) {
                assert_eq!(copy.get(r, c), rs.get(r, c), "{d:?} row {r}, column {c}");
            }
            run(format!("drop table {from}"));
            run(format!("drop table {to}"));
        }
    }

    #[test]
    fn a_column_named_twice_goes_by_the_database() {
        let refused = |names: &[&str], dialect| refusal(&result(names, &[]), 0..0, &sql(dialect)).is_some();
        let (pg, lite, my) = (Dialect::POSTGRES, Dialect::SQLITE, Dialect::MYSQL);
        assert_eq!([pg, lite, my].map(|d| refused(&["id", "ID"], d)), [false, true, true]);
        assert_eq!([pg, lite, my].map(|d| refused(&["é", "É"], d)), [false, false, true]);
        assert_eq!([pg, lite, my].map(|d| refused(&["id", "id"], d)), [true; 3]);
    }

    #[test]
    fn a_nul_stops_a_script_and_is_named() {
        let rs = result(&["id", "note"], &[Some("1"), Some("fine"), Some("2"), Some("a\0b")]);
        let error = write(&rs, 0..2, &sql(Dialect::SQLITE), vec![], &GO).unwrap_err().to_string();
        assert!(error.starts_with("Row 2, “note”: holds a NUL"), "{error}");
        assert!(text(&rs, 0..2, &Format::Json).contains("a\\u0000b"));
    }

    #[test]
    fn stopping_ends_the_look_for_numbers() {
        let rs = result(&["n"], &[Some("1")]);
        assert_eq!(numeric(&rs, &GO).unwrap(), [true]);
        assert!(numeric(&rs, &AtomicBool::new(true)).is_err());
    }

    #[test]
    fn sizes_are_found_in_the_chunks_asked_for() {
        let mut rs = ResultSet::new(vec!["b".into()], vec![]);
        for rows in [2, 0, 1, 3] {
            let mut chunk = Chunk::new(1);
            (0..rows).for_each(|n| chunk.push_size(n));
            rs.append(chunk);
        }
        for (start, end) in (0..=6).flat_map(|start| (start..=6).map(move |end| (start, end))) {
            let found: Vec<_> = rs.sizes(start..end).map(|(row, _)| row).collect();
            assert_eq!(found, (start..end).collect::<Vec<_>>(), "{start}..{end}");
        }
    }

    fn files(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir).unwrap().map(|f| f.unwrap().file_name().into_string().unwrap()).collect()
    }

    #[test]
    fn a_file_is_replaced_whole_or_not_at_all() {
        let dir = tempfile::tempdir().unwrap();
        let (path, go) = (dir.path().join("out.xlsx"), AtomicBool::new(false));
        let long = "x".repeat(CELL_CHARS + 1);
        // It fails at the last row, after writing the others.
        let bad = result(&["doc"], &[Some("a"), Some(&long)]);
        let error = save(&bad, 0..2, &Format::Excel, &path, &go).unwrap_err();
        assert!(error.contains("out.xlsx") && error.contains("Row 2"), "{error}");
        assert_eq!(files(dir.path()), [""; 0]);

        std::fs::write(&path, "before").unwrap();
        assert!(save(&bad, 0..2, &Format::Excel, &path, &go).is_err());
        assert_eq!(save(&bad, 0..2, &Format::Csv, &path, &AtomicBool::new(true)), Ok(None));
        assert_eq!((files(dir.path()), std::fs::read_to_string(&path).unwrap()), (vec!["out.xlsx".into()], "before".into()));

        assert_eq!(save(&bad, 0..1, &Format::Csv, &path, &go), Ok(Some(vec![])));
        assert_eq!((files(dir.path()), std::fs::read_to_string(&path).unwrap()), (vec!["out.xlsx".into()], "doc\r\na\r\n".into()));
    }

    /// Stops the export while it's writing: it doesn't go on to the end.
    #[test]
    fn stopping_ends_it_midway() {
        struct StopAfterFirst<'a>(&'a AtomicBool, usize);
        impl Write for StopAfterFirst<'_> {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.store(true, Ordering::Relaxed);
                self.1 += 1;
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let rs = result(&["v"], &vec![Some("some text to fill the buffer"); 20_000]);
        for format in [Format::Csv, Format::Json, Format::Markdown, sql(Dialect::MYSQL)] {
            let stop = AtomicBool::new(false);
            let mut out = StopAfterFirst(&stop, 0);
            assert!(write(&rs, 0..rs.rows(), &format, &mut out, &stop).is_err());
            assert_eq!(out.1, 1, "{format:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_file_on_its_way_to_replace_another_is_private() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let mode = |file: &Path| std::fs::metadata(file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(temporary(dir.path(), true).unwrap().path()), 0o600);
        // A new one is as the umask has any other.
        let plain = dir.path().join("plain");
        std::fs::write(&plain, "").unwrap();
        assert_eq!(mode(temporary(dir.path(), false).unwrap().path()), mode(&plain));
    }

    #[cfg(unix)]
    #[test]
    fn a_replaced_file_stays_with_its_group() {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, chown};
        assert_eq!([0o640, 0o664, 0o600].map(|mode| mode_for(mode, true)), [0o640, 0o664, 0o600]);
        assert_eq!([0o640, 0o664, 0o600].map(|mode| mode_for(mode, false)), [0o600, 0o604, 0o600]);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.csv");
        std::fs::write(&path, "old").unwrap();
        // One that a new file here wouldn't get, if this user is in several.
        let ids = std::process::Command::new("id").arg("-G").output().unwrap().stdout;
        let ids = String::from_utf8(ids).unwrap();
        let usual = std::fs::metadata(&path).unwrap().gid();
        let other = ids.split_whitespace().map(|id| id.parse().unwrap()).find(|&id| id != usual && chown(&path, None, Some(id)).is_ok());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        save(&result(&["a"], &[Some("1")]), 0..1, &Format::Csv, &path, &GO).unwrap();
        let new = std::fs::metadata(&path).unwrap();
        assert_eq!((new.gid(), new.permissions().mode() & 0o777), (other.unwrap_or(usual), 0o640));
    }

    #[cfg(unix)]
    #[test]
    fn a_link_to_nothing_stays() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("link.csv");
        std::os::unix::fs::symlink(dir.path().join("gone.csv"), &link).unwrap();
        let error = save(&result(&["a"], &[Some("1")]), 0..1, &Format::Csv, &link, &GO).unwrap_err();
        assert!(error.contains("a link to a file that doesn't exist"), "{error}");
        assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(files(dir.path()), ["link.csv"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_replaced_file_keeps_its_permissions_and_its_link() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let (real, link, go) = (dir.path().join("real.csv"), dir.path().join("link.csv"), AtomicBool::new(false));
        let mode = |mode| std::fs::set_permissions(&real, std::fs::Permissions::from_mode(mode)).unwrap();
        std::fs::write(&real, "before").unwrap();
        mode(0o640);
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let rs = result(&["a"], &[Some("1")]);
        assert!(save(&rs, 0..1, &Format::Csv, &link, &go).unwrap().is_some());
        assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "a\r\n1\r\n");
        assert_eq!(std::fs::metadata(&real).unwrap().permissions().mode() & 0o777, 0o640);
        mode(0o440);
        assert!(save(&rs, 0..1, &Format::Csv, &real, &go).unwrap_err().contains("read-only"));
    }
}
