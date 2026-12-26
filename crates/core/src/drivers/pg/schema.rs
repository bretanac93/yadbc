//! The catalog queries behind [`crate::schema`].

use crate::Dialect;

/// The tables' columns, of every schema or `only` one.
pub(crate) fn columns(only: Option<&str>) -> String {
    let and = only.map_or(String::new(), |s| format!("and n.nspname = {}", Dialect::POSTGRES.literal(s)));
    format!("
select n.nspname, c.relname,
       case c.relkind when 'v' then 'view' when 'm' then 'matview' when 'f' then 'foreign' else 'table' end,
       a.attname, format_type(a.atttypid, a.atttypmod),
       (not a.attnotnull)::int,
       (pk.indkey is not null)::int
from pg_class c
join pg_namespace n on n.oid = c.relnamespace
left join pg_attribute a on a.attrelid = c.oid and a.attnum > 0 and not a.attisdropped
left join pg_index pk on pk.indrelid = c.oid and pk.indisprimary and a.attnum = any(pk.indkey)
where c.relkind in ('r', 'p', 'v', 'm', 'f')
  and not c.relispartition
  and n.nspname <> 'information_schema' and n.nspname not like 'pg\\_%' {and}
order by array_position(current_schemas(false), n.nspname) nulls last, n.nspname, c.relname, a.attnum")
}

pub(crate) const OBJECTS: &str = "
select n.nspname, t.relname, 'index', i.relname,
       case when ix.indisunique then 'unique ' else '' end
         || regexp_replace(pg_get_indexdef(ix.indexrelid), '^.*? USING \\w+ ', ''),
       pg_get_indexdef(ix.indexrelid) || ';'
from pg_index ix
join pg_class i on i.oid = ix.indexrelid
join pg_class t on t.oid = ix.indrelid
join pg_namespace n on n.oid = t.relnamespace
where n.nspname <> 'information_schema' and n.nspname not like 'pg\\_%'
union all
select n.nspname, t.relname, 'foreign key', c.conname,
       replace(regexp_replace(pg_get_constraintdef(c.oid), '^FOREIGN KEY ', ''), ' REFERENCES ', ' → '),
       format('alter table %I.%I add constraint %I %s;', n.nspname, t.relname, c.conname, pg_get_constraintdef(c.oid))
from pg_constraint c
join pg_class t on t.oid = c.conrelid
join pg_namespace n on n.oid = t.relnamespace
where c.contype = 'f' and n.nspname <> 'information_schema' and n.nspname not like 'pg\\_%'
union all
select n.nspname, t.relname, 'trigger', tg.tgname, '', pg_get_triggerdef(tg.oid, true) || ';'
from pg_trigger tg
join pg_class t on t.oid = tg.tgrelid
join pg_namespace n on n.oid = t.relnamespace
where not tg.tgisinternal and n.nspname <> 'information_schema' and n.nspname not like 'pg\\_%'
union all
select n.nspname, '', 'function',
       -- Procedures spell out the default IN: `noop(IN n integer)`.
       p.proname || '(' || regexp_replace(pg_get_function_arguments(p.oid), '(^|, )IN ', '\\1', 'g') || ')',
       case p.prokind when 'p' then 'procedure' else pg_get_function_result(p.oid) end,
       pg_get_functiondef(p.oid) || ';'
from pg_proc p
join pg_namespace n on n.oid = p.pronamespace
where p.prokind <> 'a' and n.nspname <> 'information_schema' and n.nspname not like 'pg\\_%'
  and not exists (select 1 from pg_depend d where d.classid = 'pg_proc'::regclass and d.objid = p.oid and d.deptype = 'e')
order by 1, 2, 3, 4";

// `conparentid = 0`: a key that references a partitioned table is copied onto
// each partition; the copies aren't listed.
pub(crate) const FOREIGN_KEYS: &str = "
select n.nspname, t.relname, c.conname, a.attname, rn.nspname, rt.relname, ra.attname
from pg_constraint c
join pg_class t on t.oid = c.conrelid
join pg_namespace n on n.oid = t.relnamespace
join pg_class rt on rt.oid = c.confrelid
join pg_namespace rn on rn.oid = rt.relnamespace
cross join lateral unnest(c.conkey, c.confkey) with ordinality as k(col, ref, pos)
join pg_attribute a on a.attrelid = c.conrelid and a.attnum = k.col
join pg_attribute ra on ra.attrelid = c.confrelid and ra.attnum = k.ref
where c.contype = 'f' and c.conparentid = 0
  and n.nspname <> 'information_schema' and n.nspname not like 'pg\\_%'
order by n.nspname, t.relname, c.conname, k.pos";
