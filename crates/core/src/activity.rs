//! What agents did through the MCP server, and what the person did with their
//! proposals: one JSON entry a line in the `mcp` log, which Settings shows.
//! Lines from before entries had fields are plain text, and still read.

use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::log;

/// The tool name of entries the app writes about a proposal, not the client.
pub const REVIEW: &str = "review";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Outcome {
    Succeeded,
    Failed,
    Proposed,
    Approved,
    /// yadbc didn't allow the approval, or discarded the SQL.
    Refused,
    Declined,
    Opened,
    Canceled,
    Interrupted,
}

impl Outcome {
    pub const ALL: [Outcome; 9] = [
        Outcome::Succeeded,
        Outcome::Failed,
        Outcome::Proposed,
        Outcome::Approved,
        Outcome::Refused,
        Outcome::Declined,
        Outcome::Opened,
        Outcome::Canceled,
        Outcome::Interrupted,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Outcome::Succeeded => "Succeeded",
            Outcome::Failed => "Failed",
            Outcome::Proposed => "Proposed",
            Outcome::Approved => "Approved",
            Outcome::Refused => "Refused",
            Outcome::Declined => "Declined",
            Outcome::Opened => "Opened in editor",
            Outcome::Canceled => "Canceled",
            Outcome::Interrupted => "Result unknown",
        }
    }
}

/// What an entry says of an error the database gave: never its message, which
/// can hold values from the SQL or from rows. A `raise` can say anything.
pub fn database_error(code: Option<&str>) -> String {
    code.map_or("Database error.".into(), |code| format!("Database error {code}."))
}

/// One call or decision. `sql` must already be redacted, and `error` be
/// yadbc's own words or a [`database_error`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    /// As the client named itself: not verified.
    pub client: String,
    pub tool: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    pub outcome: Outcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sql: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// A line of the log.
#[derive(Clone, Debug, PartialEq)]
pub enum Line {
    Entry(Entry),
    /// Plain text: `client · tool · …` from an older version.
    Text(String),
}

impl Line {
    fn parse(text: String) -> Line {
        serde_json::from_str(&text).map_or(Line::Text(text), Line::Entry)
    }

    pub fn client(&self) -> Option<&str> {
        match self {
            Line::Entry(e) => Some(&e.client),
            Line::Text(t) => t.split_once(" · ").map(|(client, _)| client),
        }
    }

    pub fn tool(&self) -> Option<&str> {
        match self {
            Line::Entry(e) => Some(&e.tool),
            Line::Text(t) => t.split(" · ").nth(1),
        }
    }

    pub fn connection(&self) -> Option<&str> {
        match self {
            Line::Entry(e) => e.connection.as_deref(),
            Line::Text(_) => None,
        }
    }

    pub fn outcome(&self) -> Option<Outcome> {
        match self {
            Line::Entry(e) => Some(e.outcome),
            Line::Text(_) => None,
        }
    }
}

/// # Errors
/// When the log can't be written.
pub fn append(path: &Path, time: u64, entry: &Entry) -> io::Result<()> {
    log::append(path, time, &serde_json::to_string(entry)?)
}

/// Every entry in the current log file, newest first: (time, line).
pub fn read(path: &Path) -> Vec<(u64, Line)> {
    log::tail(path, usize::MAX).into_iter().map(|(time, text)| (time, Line::parse(text))).collect()
}

/// Which entries to show; `None` is any. A plain-text line has no connection
/// or outcome to match, so choosing one leaves it out.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Filter {
    pub client: Option<String>,
    pub connection: Option<String>,
    pub tool: Option<String>,
    pub outcome: Option<Outcome>,
}

impl Filter {
    pub fn matches(&self, line: &Line) -> bool {
        let text = |wanted: &Option<String>, got: Option<&str>| wanted.is_none() || wanted.as_deref() == got;
        text(&self.client, line.client())
            && text(&self.connection, line.connection())
            && text(&self.tool, line.tool())
            && (self.outcome.is_none() || self.outcome == line.outcome())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_and_older_lines_read_back_and_filter() {
        let dir = std::env::temp_dir().join(format!("yadbc-activity-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("mcp.log");
        let entry = |client: &str, connection: &str, outcome| Entry {
            client: client.into(),
            tool: "run_query".into(),
            connection: Some(connection.into()),
            database: Some("archive".into()),
            outcome,
            sql: Some("select 1 · 2".into()),
            error: None,
        };
        let old = "Codex · run_query · shop · select 'a · b' · failed: no";
        log::append(&path, 1, old).unwrap();
        let (failed, fine) = (entry("Codex", "shop", Outcome::Failed), entry("Cursor", "billing", Outcome::Succeeded));
        append(&path, 2, &failed).unwrap();
        append(&path, 3, &fine).unwrap();
        // From a newer version, with an outcome this one doesn't know.
        log::append(&path, 4, r#"{"client":"x","tool":"y","outcome":"new"}"#).unwrap();
        let all = read(&path);
        assert_eq!(all[1..], [(3, Line::Entry(fine)), (2, Line::Entry(failed)), (1, Line::Text(old.into()))]);
        assert!(matches!(&all[0].1, Line::Text(t) if t.contains("new")));

        let times = |f: Filter| all.iter().filter(|(_, l)| f.matches(l)).map(|(t, _)| *t).collect::<Vec<_>>();
        assert_eq!(times(Filter::default()), [4, 3, 2, 1]);
        assert_eq!(times(Filter { client: Some("Codex".into()), ..Filter::default() }), [2, 1]);
        assert_eq!(times(Filter { tool: Some("run_query".into()), ..Filter::default() }), [3, 2, 1]);
        assert_eq!(times(Filter { connection: Some("shop".into()), ..Filter::default() }), [2]);
        assert_eq!(times(Filter { outcome: Some(Outcome::Succeeded), ..Filter::default() }), [3]);
        let both = Filter { client: Some("Codex".into()), outcome: Some(Outcome::Succeeded), ..Filter::default() };
        assert!(times(both).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
