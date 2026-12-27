//! Loading [`crate::structure`]. The DDL is the server's own `show create`.

use crate::Dialect;
use crate::Session;
use crate::schema::Object;
use crate::structure::{Column, Structure, flag, rows, text};

pub(crate) async fn structure(session: &Session, schema: &str, table: &str) -> Result<Structure, String> {
    let d = Dialect::MYSQL;
    let (s, t) = (d.literal(schema), d.literal(table));
    let rel = format!("table_schema = {s} and table_name = {t}");
    let c_rel = format!("c.table_schema = {s} and c.table_name = {t}");
    let info = rows(session, format!("select table_type, nullif(table_comment, '') from information_schema.tables where {rel}")).await?;
    let info = info.first().ok_or_else(|| format!("No table {schema}.{table}."))?;
    let kind = if text(info, 0) == "VIEW" { "view" } else { "table" };
    let columns: Vec<Column> = rows(session, format!(
        "select column_name, column_type, is_nullable = 'YES', column_key = 'PRI',
                case
                  when generation_expression <> '' then concat('generated always as (', generation_expression, ') ', if(extra like '%STORED%', 'stored', 'virtual'))
                  when extra like '%auto_increment%' then 'auto_increment'
                  when column_default is null then null
                  when extra like '%DEFAULT_GENERATED%' then column_default
                  else quote(column_default)
                end,
                nullif(column_comment, '')
         from information_schema.columns where {rel} order by ordinal_position"
    ))
    .await?
    .iter()
    .map(|r| Column { name: text(r, 0), data_type: text(r, 1), nullable: flag(r, 2), primary_key: flag(r, 3), default: r[4].clone(), comment: r[5].clone() })
    .collect();
    let constraints: Vec<Object> = rows(session, format!(
        "select c.constraint_name, lower(c.constraint_type),
                case c.constraint_type
                  when 'CHECK' then (select concat('CHECK ', k.check_clause) from information_schema.check_constraints k
                                     where k.constraint_schema = c.constraint_schema and k.constraint_name = c.constraint_name)
                  else concat(c.constraint_type, ' (', group_concat(u.column_name order by u.ordinal_position separator ', '), ')',
                              coalesce(concat(' REFERENCES ', max(u.referenced_table_name),
                                              '(', group_concat(u.referenced_column_name order by u.ordinal_position separator ', '), ')'), ''))
                end
         from information_schema.table_constraints c
         left join information_schema.key_column_usage u
           on u.constraint_schema = c.constraint_schema and u.constraint_name = c.constraint_name and u.table_name = c.table_name
         where {c_rel}
         group by c.constraint_schema, c.constraint_name, c.constraint_type
         order by field(c.constraint_type, 'PRIMARY KEY', 'UNIQUE', 'FOREIGN KEY', 'CHECK'), c.constraint_name"
    ))
    .await?
    .iter()
    .map(|r| Object { name: text(r, 0), detail: text(r, 1), definition: text(r, 2) })
    .collect();
    // An index that backs a constraint has the constraint's name.
    let indexes: Vec<Object> = rows(session, format!(
        "select index_name, if(min(non_unique) = 0, 'unique', ''),
                concat('create ', if(min(non_unique) = 0, 'unique ', ''), 'index `', replace(index_name, '`', '``'), '` on `', replace(table_name, '`', '``'), '` (',
                       group_concat(coalesce(concat('`', replace(column_name, '`', '``'), '`', coalesce(concat('(', sub_part, ')'), '')), concat('(', expression, ')'))
                                    order by seq_in_index separator ', '), ')'),
                exists (select 1 from information_schema.table_constraints c where {c_rel} and c.constraint_name = s.index_name)
         from information_schema.statistics s where {rel}
         group by index_name order by index_name"
    ))
    .await?
    .iter()
    .map(|r| Object {
        name: text(r, 0),
        detail: if flag(r, 3) { format!("{} (constraint)", text(r, 1)).trim().into() } else { text(r, 1) },
        definition: text(r, 2),
    })
    .collect();
    let q_schema = d.literal(&d.ident(schema));
    let triggers: Vec<Object> = rows(session, format!(
        "select trigger_name, '', concat('create trigger ', {q_schema}, '.`', replace(trigger_name, '`', '``'), '` ', action_timing, ' ', event_manipulation,
                                         ' on ', {q_schema}, '.`', replace(event_object_table, '`', '``'), '` for each row ', action_statement)
         from information_schema.triggers where event_object_schema = {s} and event_object_table = {t} order by trigger_name"
    ))
    .await?
    .iter()
    .map(|r| Object { name: text(r, 0), detail: text(r, 1), definition: text(r, 2) })
    .collect();
    let name = d.table(schema, table);
    let show = rows(session, format!("show create {kind} {name}")).await?;
    // `show create` names the table alone; with its database the DDL runs anywhere.
    let created = show.first().map(|r| text(r, 1)).unwrap_or_default();
    let created = match created.find(&d.ident(table)) {
        Some(i) if kind == "table" => format!("{}{name}{}", &created[..i], &created[i + d.ident(table).len()..]),
        _ => created,
    };
    let create = created.clone();
    let mut ddl = format!("{created};\n");
    for trigger in &triggers {
        ddl += &format!("\n{};", trigger.definition);
    }
    Ok(Structure { kind: kind.into(), comment: info[1].clone(), columns, constraints, indexes, triggers, create, ddl: ddl.trim_end().to_string() + "\n" })
}
