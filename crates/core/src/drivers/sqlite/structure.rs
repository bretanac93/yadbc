//! Loading [`crate::structure`].

use crate::Session;
use crate::Dialect;
use crate::schema::Object;
use crate::structure::{Column, Structure, flag, rows, text};

pub(crate) async fn structure(session: &Session, table: &str) -> Result<Structure, String> {
    let t = Dialect::SQLITE.literal(table);
    let info = rows(session, format!("select type, sql from sqlite_master where name = {t} and type in ('table', 'view')")).await?;
    let info = info.first().ok_or_else(|| format!("No table {table}."))?;
    let columns: Vec<Column> = rows(session, format!("select name, type, not \"notnull\", pk > 0, dflt_value from pragma_table_info({t}, 'main') order by cid"))
        .await?
        .iter()
        .map(|r| Column { name: text(r, 0), data_type: text(r, 1), nullable: flag(r, 2), primary_key: flag(r, 3), default: r[4].clone(), comment: None })
        .collect();
    let mut constraints = vec![];
    let pk: Vec<String> = rows(session, format!("select name from pragma_table_info({t}, 'main') where pk > 0 order by pk"))
        .await?
        .iter()
        .map(|r| Dialect::SQLITE.ident(&text(r, 0)))
        .collect();
    if !pk.is_empty() {
        constraints.push(Object { name: String::new(), detail: "primary key".into(), definition: format!("PRIMARY KEY ({})", pk.join(", ")) });
    }
    let names = |column: &str| format!("group_concat('\"' || replace(\"{column}\", '\"', '\"\"') || '\"', ', ')");
    let fks = rows(session, format!(
        "select {}, \"table\", {} from pragma_foreign_key_list({t}, 'main') group by id order by id",
        names("from"), names("to")
    ))
    .await?;
    constraints.extend(fks.iter().map(|r| Object {
        name: String::new(),
        detail: "foreign key".into(),
        // Without columns, it's the other table's primary key.
        definition: format!("FOREIGN KEY ({}) REFERENCES {}{}", text(r, 0), Dialect::SQLITE.ident(&text(r, 1)), r[2].as_ref().map_or(String::new(), |c| format!("({c})"))),
    }));
    let indexes: Vec<Object> = rows(session, format!(
        "select l.name, case when l.\"unique\" then 'unique' else '' end, m.sql, l.origin
         from pragma_index_list({t}, 'main') l left join sqlite_master m on m.name = l.name order by l.name"
    ))
    .await?
    .iter()
    .map(|r| Object {
        name: text(r, 0),
        detail: text(r, 1),
        definition: r[2].clone().unwrap_or_else(|| match text(r, 3).as_str() {
            "pk" => "-- made by SQLite for the primary key".into(),
            _ => "-- made by SQLite for a unique constraint".into(),
        }),
    })
    .collect();
    let triggers: Vec<Object> = rows(session, format!("select name, '', sql from sqlite_master where type = 'trigger' and tbl_name = {t} order by name"))
        .await?
        .iter()
        .map(|r| Object { name: text(r, 0), detail: text(r, 1), definition: text(r, 2) })
        .collect();
    let create = text(info, 1);
    let mut ddl = format!("{create};\n");
    for sql in indexes.iter().map(|i| &i.definition).chain(triggers.iter().map(|t| &t.definition)).filter(|d| !d.starts_with("--")) {
        ddl += &format!("\n{sql};");
    }
    Ok(Structure { kind: text(info, 0), comment: None, columns, constraints, indexes, triggers, create, ddl: ddl.trim_end().to_string() + "\n" })
}
