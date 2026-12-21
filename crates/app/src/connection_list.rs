//! The saved connections list: which connections show under which group
//! header, and which match the search. No GPUI here.

use yadbc_core::connections::{Connection, Group, Kind, Saved};

/// A run of the list: ungrouped connections have no header.
#[derive(Debug, PartialEq)]
pub struct Section<'a> {
    pub group: Option<&'a Group>,
    pub connections: Vec<&'a Connection>,
}

/// Ungrouped connections first, so a list from before groups looks as it
/// did, then each group in its order. Without a search an empty group still
/// shows, to be filled; while searching, only sections with a match do.
pub fn sections<'a>(saved: &'a Saved, query: &str) -> Vec<Section<'a>> {
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    let in_group = |group: Option<&'a Group>| Section {
        group,
        connections: saved
            .connections
            .iter()
            .filter(|c| saved.group_of(c).map(|g| &g.id) == group.map(|g| &g.id))
            .filter(|c| matches(c, group, &words))
            .collect(),
    };
    std::iter::once(in_group(None))
        .filter(|s| !s.connections.is_empty())
        .chain(saved.groups.iter().map(|g| in_group(Some(g))).filter(|s| words.is_empty() || !s.connections.is_empty()))
        .collect()
}

/// Every word appears in the connection's name, group, engine, host,
/// database or file, ignoring case.
fn matches(conn: &Connection, group: Option<&Group>, words: &[String]) -> bool {
    if words.is_empty() {
        return true;
    }
    let mut text = format!("{} {} {}", conn.name, group.map_or("", |g| g.name.as_str()), conn.kind.label());
    match (&conn.kind, conn.kind.server()) {
        (_, Some(s)) => text += &format!(" {} {}", s.host, s.database),
        (Kind::Sqlite { path }, None) => text += &format!(" {path}"),
        (_, None) => {}
    }
    let text = text.to_lowercase();
    words.iter().all(|w| text.contains(w.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use yadbc_core::connections::ServerSettings;

    fn names(sections: &[Section]) -> Vec<(Option<String>, Vec<String>)> {
        sections
            .iter()
            .map(|s| (s.group.map(|g| g.name.clone()), s.connections.iter().map(|c| c.name.clone()).collect()))
            .collect()
    }

    fn sample() -> Saved {
        let mut saved = Saved::default();
        let shop = saved.add_group("Shop".into());
        saved.add_group("Empty".into());
        let pg = |name: &str, host: &str, group: Option<&String>| {
            let mut c = Connection::new(name.into(), Kind::Postgres(ServerSettings { host: host.into(), ..Default::default() }));
            c.group = group.cloned();
            c
        };
        saved.connections = vec![
            pg("local", "localhost", Some(&shop)),
            Connection::new("scratch".into(), Kind::Sqlite { path: "/tmp/scratch.db".into() }),
            pg("production", "db.example.com", Some(&shop)),
        ];
        saved
    }

    #[test]
    fn ungrouped_first_then_groups_in_order() {
        let saved = sample();
        assert_eq!(
            names(&sections(&saved, "")),
            [
                (None, vec!["scratch".into()]),
                (Some("Shop".into()), vec!["local".into(), "production".into()]),
                (Some("Empty".into()), vec![]),
            ]
        );
    }

    #[test]
    fn no_ungrouped_header_when_all_are_grouped() {
        let mut saved = sample();
        saved.connections.remove(1);
        assert_eq!(sections(&saved, "")[0].group.map(|g| g.name.as_str()), Some("Shop"));
    }

    #[test]
    fn search_matches_every_word_anywhere() {
        let saved = sample();
        assert_eq!(names(&sections(&saved, "PROD")), [(Some("Shop".into()), vec!["production".into()])]);
        assert_eq!(names(&sections(&saved, "shop example")), [(Some("Shop".into()), vec!["production".into()])]);
        assert_eq!(names(&sections(&saved, "scratch.db")), [(None, vec!["scratch".into()])]);
        assert_eq!(names(&sections(&saved, "sqlite")), [(None, vec!["scratch".into()])]);
        assert!(sections(&saved, "nothing").is_empty());
    }
}
