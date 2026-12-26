//! The catalog queries behind [`crate::schema`].

pub(crate) const COLUMNS: &str = "
select 'main', m.name, m.type, p.name, p.type, not p.\"notnull\", p.pk > 0
from sqlite_master m
left join pragma_table_info(m.name, 'main') p
where m.type in ('table', 'view') and m.name not like 'sqlite\\_%' escape '\\'
order by m.name, p.cid";

// Every use of `sqlite_master` reads all of it, so the indexes' SQL is gathered once
// rather than looked for there by each index.
pub(crate) const OBJECTS: &str = "
with made as materialized (select name, sql from sqlite_master where type = 'index')
select 'main', m.name, 'index', il.name,
       case when il.\"unique\" then 'unique ' else '' end
         || '(' || (select group_concat(ii.name, ', ') from pragma_index_info(il.name, 'main') ii) || ')',
       coalesce((select s.sql || ';' from made s where s.name = il.name),
                '-- Made by SQLite for a primary key or unique constraint of ' || m.name || '.')
from sqlite_master m join pragma_index_list(m.name, 'main') il
where m.type = 'table' and m.name not like 'sqlite\\_%' escape '\\'
union all
select 'main', m.name, 'foreign key',
       '(' || group_concat(fk.\"from\", ', ') || ') → ' || fk.\"table\" || coalesce('(' || group_concat(fk.\"to\", ', ') || ')', ''),
       '',
       '-- In the definition of ' || m.name || ':' || char(10) || m.sql || ';'
from sqlite_master m join pragma_foreign_key_list(m.name, 'main') fk
where m.type = 'table'
group by m.name, fk.id
union all
select 'main', tbl_name, 'trigger', name, '', sql || ';' from sqlite_master where type = 'trigger'
order by 1, 2, 3, 4";

// Foreign keys have no names here: `id` tells them apart. `references t` names
// no columns (a NULL "to") and means t's primary key, in the key's own order,
// which can differ from the order of the table's columns.
pub(crate) const FOREIGN_KEYS: &str = "
select 'main', m.name, fk.id, fk.\"from\", 'main', fk.\"table\",
       coalesce(fk.\"to\", (select p.name from pragma_table_info(fk.\"table\", 'main') p where p.pk = fk.seq + 1))
from sqlite_master m join pragma_foreign_key_list(m.name, 'main') fk
where m.type = 'table'
order by m.name, fk.id, fk.seq";
