//! The catalog queries behind [`crate::schema`]. A MySQL "database" is listed
//! as a schema: the one connected to first.

use crate::Dialect;

/// The system databases, left out.
macro_rules! user_schemas {
    ($column:literal) => {
        concat!($column, " not in ('mysql', 'information_schema', 'performance_schema', 'sys')")
    };
}

/// The tables' columns, of every database or `only` one.
pub(crate) fn columns(only: Option<&str>) -> String {
    let and = only.map_or(String::new(), |s| format!("and t.table_schema = {}", Dialect::MYSQL.literal(s)));
    format!(
        concat!(
            "
select t.table_schema, t.table_name, if(t.table_type = 'VIEW', 'view', 'table'),
       c.column_name, c.column_type, c.is_nullable = 'YES', c.column_key = 'PRI'
from information_schema.tables t
left join information_schema.columns c on c.table_schema = t.table_schema and c.table_name = t.table_name
where ",
            user_schemas!("t.table_schema"),
            " {}
order by t.table_schema <> coalesce(database(), ''), t.table_schema, t.table_name, c.ordinal_position"
        ),
        and
    )
}

/// `` `name` ``, as SQL that builds it from a column.
macro_rules! q {
    ($e:literal) => {
        concat!("concat('`', replace(", $e, ", '`', '``'), '`')")
    };
}

// A foreign key's name is enough to find its rules, but without the table's too
// MySQL may go through all the keys of the database for each one.
pub(crate) const OBJECTS: &str = concat!(
    "
select s.table_schema, s.table_name, 'index', s.index_name,
       concat(if(min(s.non_unique) = 0, 'unique ', ''), '(', group_concat(coalesce(s.column_name, s.expression) order by s.seq_in_index separator ', '), ')'),
       concat(if(s.index_name = 'PRIMARY',
                 concat('alter table ', ",
    q!("s.table_schema"),
    ", '.', ",
    q!("s.table_name"),
    ", ' add primary key'),
                 concat('create ', case when min(s.non_unique) = 0 then 'unique ' when max(s.index_type) in ('FULLTEXT', 'SPATIAL') then concat(lower(max(s.index_type)), ' ') else '' end,
                        'index ', ",
    q!("s.index_name"),
    ", ' on ', ",
    q!("s.table_schema"),
    ", '.', ",
    q!("s.table_name"),
    ")),
              ' (', group_concat(coalesce(concat(",
    q!("s.column_name"),
    ", coalesce(concat('(', s.sub_part, ')'), '')), concat('(', s.expression, ')')) order by s.seq_in_index separator ', '), ');')
from information_schema.statistics s
where ",
    user_schemas!("s.table_schema"),
    "
group by s.table_schema, s.table_name, s.index_name
union all
select k.table_schema, k.table_name, 'foreign key', k.constraint_name,
       concat('(', group_concat(k.column_name order by k.ordinal_position separator ', '), ') → ',
              if(k.referenced_table_schema = k.table_schema, '', concat(k.referenced_table_schema, '.')), k.referenced_table_name,
              '(', group_concat(k.referenced_column_name order by k.ordinal_position separator ', '), ')'),
       concat('alter table ', ",
    q!("k.table_schema"),
    ", '.', ",
    q!("k.table_name"),
    ", ' add constraint ', ",
    q!("k.constraint_name"),
    ", ' foreign key (', group_concat(",
    q!("k.column_name"),
    " order by k.ordinal_position separator ', '), ') references ', ",
    q!("k.referenced_table_schema"),
    ", '.', ",
    q!("k.referenced_table_name"),
    ", ' (', group_concat(",
    q!("k.referenced_column_name"),
    " order by k.ordinal_position separator ', '), ')',
              if(max(r.delete_rule) in ('NO ACTION', 'RESTRICT'), '', concat(' on delete ', lower(max(r.delete_rule)))),
              if(max(r.update_rule) in ('NO ACTION', 'RESTRICT'), '', concat(' on update ', lower(max(r.update_rule)))), ';')
from information_schema.key_column_usage k
join information_schema.referential_constraints r on r.constraint_schema = k.constraint_schema and r.constraint_name = k.constraint_name and r.table_name = k.table_name
where k.referenced_table_name is not null and ",
    user_schemas!("k.table_schema"),
    "
group by k.table_schema, k.table_name, k.constraint_name, k.referenced_table_schema, k.referenced_table_name
union all
select trigger_schema, event_object_table, 'trigger', trigger_name, '',
       concat('create trigger ', ",
    q!("trigger_name"),
    ", ' ', action_timing, ' ', event_manipulation, ' on ', ",
    q!("event_object_table"),
    ", ' for each row ', action_statement, ';')
from information_schema.triggers
where ",
    user_schemas!("trigger_schema"),
    "
union all
select routine_schema, '', 'function', concat(routine_name, '(', params, ')'),
       if(routine_type = 'PROCEDURE', 'procedure', dtd_identifier),
       concat('create ', lower(routine_type), ' ', ",
    q!("routine_name"),
    ", '(', params, ')', if(routine_type = 'FUNCTION', concat(' returns ', dtd_identifier), ''), char(10),
              coalesce(routine_definition, '-- The body is hidden: it takes the routine''s owner or SHOW_ROUTINE.'), ';')
from (
  select r.routine_schema, r.routine_name, r.routine_type, r.dtd_identifier, r.routine_definition,
         coalesce((select group_concat(concat(if(p.parameter_mode = 'IN', '', concat(lower(p.parameter_mode), ' ')), p.parameter_name, ' ', p.dtd_identifier)
                                       order by p.ordinal_position separator ', ')
                   from information_schema.parameters p
                   where p.specific_schema = r.routine_schema and p.specific_name = r.specific_name and p.ordinal_position > 0), '') params
  from information_schema.routines r
  where ",
    user_schemas!("r.routine_schema"),
    "
) x
order by 1, 2, 3, 4"
);

pub(crate) const FOREIGN_KEYS: &str = concat!(
    "
select k.table_schema, k.table_name, k.constraint_name, k.column_name,
       k.referenced_table_schema, k.referenced_table_name, k.referenced_column_name
from information_schema.key_column_usage k
where k.referenced_table_name is not null and ",
    user_schemas!("k.table_schema"),
    "
order by k.table_schema, k.table_name, k.constraint_name, k.ordinal_position"
);
