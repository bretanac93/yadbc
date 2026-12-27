//! One run of a query: its phase, result sets and timings. No UI: the view
//! feeds it the query's events and does what each [`Step`] says.

use std::sync::Arc;
use std::time::{Duration, Instant};

use yadbc_core::{Chunk, Event, Query, Receiver, ResultSet};

use super::{row_count, rss_mb};

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) enum Phase {
    /// Nothing has run yet.
    #[default]
    Idle,
    Running,
    /// Stopped reading at the row cap; the rest waits on the server.
    Paused,
    /// `rows`: returned, or affected for a statement with no result.
    Done { elapsed: Duration, rows: u64 },
    Failed { message: String, elapsed: Duration },
    /// Stopped for taking longer than the connection's limit.
    TimedOut { message: String, after: Duration },
    /// Stopped by the user. The rows read before stay.
    Canceled,
}

/// What the view does after an event.
pub(super) enum Step {
    /// Nothing beyond redrawing.
    Nothing,
    /// A new result began and the grid should follow it: call [`Execution::show`].
    Follow(usize),
    /// Rows for the result in the grid; `first`: its first ones.
    GridRows { chunk: Chunk, first: bool },
    /// The run ended. `rows`, for history: shown, or affected; or its `error`.
    Ended { rows: Option<u64>, error: Option<Failure> },
}

/// Why a run failed, as the database said.
pub(super) struct Failure {
    pub(super) message: String,
    /// Where it points in the SQL.
    pub(super) at: Option<usize>,
    pub(super) code: Option<String>,
}

#[derive(Default)]
pub(super) struct Execution {
    query: Option<Query>,
    phase: Phase,
    started: Option<Instant>,
    first_rows: Option<Duration>,
    /// Every result set of the run. The one in the grid is lent to it, leaving an
    /// empty one here: one owner each, so appending rows never copies.
    results: Vec<Arc<ResultSet>>,
    /// Rows read into each result, the lent one included.
    rows: Vec<usize>,
    /// Which result the grid holds.
    shown: Option<usize>,
}

impl Execution {
    pub(super) fn start(query: Query) -> Self {
        Self { query: Some(query), phase: Phase::Running, started: Some(Instant::now()), ..Self::default() }
    }

    /// Before the first run, inputs can stay beside the confirmation.
    pub(super) fn needs_results(&self, parameters: bool, confirming: bool) -> bool {
        self.phase != Phase::Idle || (parameters && !confirming)
    }

    pub(super) fn is_running(&self) -> bool {
        self.phase == Phase::Running
    }

    pub(super) fn is_paused(&self) -> bool {
        self.phase == Phase::Paused
    }

    pub(super) fn is_done(&self) -> bool {
        matches!(self.phase, Phase::Done { .. })
    }

    /// Whether the result shown may be missing rows: a later one is only read
    /// once it's complete.
    pub(super) fn is_partial(&self) -> bool {
        !self.is_done() && self.shown.is_some_and(|i| i + 1 == self.results.len())
    }

    /// Why the rows in the grid aren't all of the result's, if so. Only the
    /// newest result can be cut short: the ones before it were read whole.
    pub(super) fn export_hint(&self) -> Option<&'static str> {
        if self.shown.is_some_and(|shown| shown + 1 < self.results.len()) {
            return None;
        }
        match self.phase {
            Phase::Paused => Some("More rows are available. Load all to include them."),
            Phase::Canceled | Phase::TimedOut { .. } | Phase::Failed { .. } => Some("The query didn't finish. Only loaded rows are included."),
            Phase::Idle | Phase::Running | Phase::Done { .. } => None,
        }
    }

    pub(super) fn error(&self) -> Option<&str> {
        match &self.phase {
            Phase::Failed { message, .. } | Phase::TimedOut { message, .. } => Some(message),
            _ => None,
        }
    }

    pub(super) fn result_count(&self) -> usize {
        self.results.len()
    }

    pub(super) fn shown(&self) -> usize {
        self.shown.unwrap_or(0)
    }

    /// The columns of result `i`, if the run gave one; `in_grid` is the one lent to the grid.
    pub(super) fn columns<'a>(&'a self, i: usize, in_grid: &'a ResultSet) -> Option<&'a [String]> {
        if self.shown == Some(i) {
            return Some(&in_grid.columns);
        }
        self.results.get(i).map(|rs| &rs.columns[..])
    }

    /// Every result with columns: its place in the run, its rows so far, and
    /// whether more may come. `in_grid` is the one lent to the grid.
    pub(super) fn loaded_results<'a>(&'a self, in_grid: &'a Arc<ResultSet>) -> impl Iterator<Item = (usize, &'a Arc<ResultSet>, bool)> {
        let last = self.results.len().saturating_sub(1);
        self.results
            .iter()
            .enumerate()
            .map(move |(i, rs)| (i, if self.shown == Some(i) { in_grid } else { rs }, i == last && !self.is_done()))
            .filter(|(_, rs, _)| !rs.columns.is_empty())
    }

    /// Rows read so far into the result being filled.
    pub(super) fn loaded(&self) -> usize {
        self.rows.last().copied().unwrap_or(0)
    }

    /// How long it ran, or has been running.
    pub(super) fn elapsed(&self) -> Duration {
        match &self.phase {
            Phase::Done { elapsed, .. } | Phase::Failed { elapsed, .. } => *elapsed,
            Phase::TimedOut { after, .. } => *after,
            _ => self.started.map_or(Duration::ZERO, |s| s.elapsed()),
        }
    }

    pub(super) fn events(&self) -> Option<Receiver<Event>> {
        self.query.as_ref().map(|q| q.events.clone())
    }

    /// Stops the query, on the server too. Its `Canceled` event ends the run.
    pub(super) fn cancel(&self) {
        if let Some(q) = &self.query {
            q.cancel();
        }
    }

    /// Ends the run without the rows still to come; see [`Query::skip_rest`].
    pub(super) fn skip_rest(&self) {
        if let Some(q) = &self.query {
            q.skip_rest();
        }
    }

    /// Reading again after a pause.
    pub(super) fn resume(&mut self) {
        if self.phase == Phase::Paused {
            self.phase = Phase::Running;
            self.hold(false);
        }
    }

    /// Pauses once the result being filled has `limit` rows; true if it did.
    pub(super) fn pause_at(&mut self, limit: Option<usize>) -> bool {
        if self.is_running() && limit.is_some_and(|l| self.loaded() >= l) {
            self.phase = Phase::Paused;
            self.hold(true);
        }
        self.is_paused()
    }

    /// The time a person spends on a paused result doesn't count towards the limit.
    fn hold(&self, held: bool) {
        if let Some(q) = &self.query {
            q.hold(held);
        }
    }

    /// Says more about a run that timed out than that it did.
    pub(super) fn explain_timeout(&mut self, explained: String) {
        if let Phase::TimedOut { message, .. } = &mut self.phase {
            *message = explained;
        }
    }

    pub(super) fn apply(&mut self, event: Event) -> Step {
        match event {
            Event::Columns(rs) => {
                // The grid follows the newest result unless an earlier one was picked.
                let follow = self.shown.is_none() || self.shown == self.results.len().checked_sub(1);
                self.results.push(Arc::new(rs));
                self.rows.push(0);
                if follow { Step::Follow(self.results.len() - 1) } else { Step::Nothing }
            }
            Event::Rows(chunk) => {
                let Some(last) = self.results.len().checked_sub(1) else { return Step::Nothing };
                let started = self.started;
                self.first_rows.get_or_insert_with(|| started.map_or(Duration::ZERO, |s| s.elapsed()));
                let first = self.rows[last] == 0;
                self.rows[last] += chunk.rows();
                if self.shown == Some(last) {
                    Step::GridRows { chunk, first }
                } else {
                    Arc::make_mut(&mut self.results[last]).append(chunk);
                    Step::Nothing
                }
            }
            Event::Done { elapsed, rows } => {
                self.phase = Phase::Done { elapsed, rows };
                let shown = self.shown.map(|i| self.rows[i] as u64);
                Step::Ended { rows: Some(shown.unwrap_or(rows)), error: None }
            }
            Event::Error { message, at, code } => {
                self.phase = Phase::Failed { message: message.clone(), elapsed: self.elapsed() };
                Step::Ended { rows: None, error: Some(Failure { message, at, code }) }
            }
            Event::TimedOut { after } => {
                let message = format!("Timed out after {} s.", after.as_secs());
                self.phase = Phase::TimedOut { message: message.clone(), after };
                Step::Ended { rows: None, error: Some(Failure { message, at: None, code: None }) }
            }
            Event::Canceled => {
                self.phase = Phase::Canceled;
                Step::Ended { rows: None, error: None }
            }
        }
    }

    /// Swaps result `i` into the grid: takes `in_grid` back and returns result
    /// `i`, or gives `in_grid` back when `i` is already shown or doesn't exist.
    pub(super) fn show(&mut self, i: usize, in_grid: Arc<ResultSet>) -> Result<Arc<ResultSet>, Arc<ResultSet>> {
        if self.shown == Some(i) || i >= self.results.len() {
            return Err(in_grid);
        }
        let slot = std::mem::take(&mut self.results[i]);
        if let Some(old) = self.shown {
            self.results[old] = in_grid;
        }
        self.shown = Some(i);
        Ok(slot)
    }

    /// The status bar line; `grid` is the result the grid shows.
    pub(super) fn status(&self, grid: &ResultSet, paged: bool) -> String {
        match &self.phase {
            Phase::Idle => "Ready".into(),
            Phase::Failed { elapsed, .. } => format!("Failed after {} ms", elapsed.as_millis()),
            Phase::TimedOut { after, .. } => format!("Timed out after {} s", after.as_secs()),
            Phase::Canceled if paged => "Canceled".into(),
            Phase::Canceled => format!("Canceled · {} kept", row_count(grid.rows() as u64)),
            Phase::Paused => format!("{} loaded · more available", row_count(grid.rows() as u64)),
            Phase::Done { elapsed, rows } if grid.columns.is_empty() => {
                format!("{} affected · {} ms", row_count(*rows), elapsed.as_millis())
            }
            Phase::Running if paged => "Running".into(),
            Phase::Running => format!("Running · {}", row_count(grid.rows() as u64)),
            Phase::Done { elapsed, .. } if paged => format!("{} ms", elapsed.as_millis()),
            Phase::Done { elapsed, .. } => format!("{} · {} ms", row_count(grid.rows() as u64), elapsed.as_millis()),
        }
    }

    pub(super) fn metrics(&self, grid: &ResultSet) -> String {
        let mut details = format!("Cells {} MB", grid.heap_bytes() / 1_048_576);
        if let Some(first) = self.first_rows {
            details.push_str(&format!(" · First rows {} ms", first.as_millis()));
        }
        if let Some(mb) = rss_mb() {
            details.push_str(&format!(" · RSS {mb} MB"));
        }
        details
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn running() -> Execution {
        Execution { phase: Phase::Running, started: Some(Instant::now()), ..Execution::default() }
    }

    fn rows(n: usize) -> Event {
        let mut chunk = Chunk::new(1);
        for i in 0..n {
            chunk.push(Some(&i.to_string()));
        }
        Event::Rows(chunk)
    }

    fn cols() -> Event {
        Event::Columns(ResultSet::new(vec!["x".into()], vec![]))
    }

    /// Plays the view's part: shows what it's told to, appends grid rows.
    fn feed(exec: &mut Execution, grid: &mut Arc<ResultSet>, events: Vec<Event>) -> Vec<&'static str> {
        let mut steps = vec![];
        for ev in events {
            steps.push(match exec.apply(ev) {
                Step::Nothing => "nothing",
                Step::Follow(i) => {
                    *grid = exec.show(i, std::mem::take(grid)).ok().unwrap();
                    "follow"
                }
                Step::GridRows { chunk, first } => {
                    Arc::make_mut(grid).append(chunk);
                    if first { "first rows" } else { "rows" }
                }
                Step::Ended { error: Some(_), .. } => "failed",
                Step::Ended { .. } => "ended",
            });
        }
        steps
    }

    #[test]
    fn the_grid_follows_the_newest_result_unless_another_is_picked() {
        let (mut exec, mut grid) = (running(), Arc::default());
        let steps = feed(&mut exec, &mut grid, vec![cols(), rows(2), rows(1), cols(), rows(5)]);
        assert_eq!(steps, ["follow", "first rows", "rows", "follow", "first rows"]);
        assert_eq!((exec.result_count(), exec.shown(), grid.rows()), (2, 1, 5));

        // Back to the first: its rows come back, the second's are kept aside.
        grid = exec.show(0, grid).ok().unwrap();
        assert_eq!(grid.rows(), 3);
        assert!(!exec.is_partial(), "complete, though the run goes on");
        // A third result doesn't take the grid from the picked one; its rows wait.
        assert_eq!(feed(&mut exec, &mut grid, vec![cols(), rows(4)]), ["nothing", "nothing"]);
        grid = exec.show(2, grid).ok().unwrap();
        assert_eq!(grid.rows(), 4);
        grid = exec.show(1, grid).ok().unwrap();
        assert_eq!(grid.rows(), 5);
        // The third stops short; the one shown was read to its end.
        assert!(exec.pause_at(Some(4)));
        assert_eq!(exec.export_hint(), None);
        // Already shown, or no such result: the grid keeps what it has.
        assert!(exec.show(1, grid.clone()).is_err_and(|kept| kept.rows() == 5));
        assert!(exec.show(9, grid).is_err());
    }

    #[test]
    fn pauses_at_the_cap_and_resumes() {
        let (mut exec, mut grid) = (running(), Arc::default());
        feed(&mut exec, &mut grid, vec![cols(), rows(3)]);
        assert!(!exec.pause_at(Some(4)));
        assert!(exec.pause_at(Some(3)));
        assert!(exec.is_partial());
        assert!(!exec.is_running());
        assert!(exec.export_hint().unwrap().contains("Load all"));
        exec.resume();
        assert!(exec.is_running() && !exec.pause_at(None));
    }

    #[test]
    fn a_confirmation_alone_needs_no_results_pane() {
        let mut exec = Execution::default();
        assert!(!exec.needs_results(false, true));
        assert!(!exec.needs_results(true, true));
        assert!(exec.needs_results(true, false));
        exec.apply(Event::Done { elapsed: Duration::ZERO, rows: 1 });
        assert!(exec.needs_results(false, true));
    }

    #[test]
    fn one_row_in_each_phase() {
        let (mut exec, mut grid) = (running(), Arc::default());
        feed(&mut exec, &mut grid, vec![cols(), rows(1)]);
        assert_eq!(exec.status(&grid, false), "Running · 1 row");
        assert!(exec.pause_at(Some(1)));
        assert_eq!(exec.status(&grid, false), "1 row loaded · more available");
        exec.resume();
        exec.apply(Event::Canceled);
        assert_eq!(exec.status(&grid, false), "Canceled · 1 row kept");
        assert_eq!(exec.status(&grid, true), "Canceled");
        let mut exec = running();
        exec.apply(Event::Done { elapsed: Duration::ZERO, rows: 1 });
        assert_eq!(exec.status(&ResultSet::default(), false), "1 row affected · 0 ms");
    }

    #[test]
    fn how_a_run_ends() {
        let (mut exec, mut grid) = (running(), Arc::default());
        feed(&mut exec, &mut grid, vec![cols(), rows(2)]);
        // History gets the rows shown, not the server's count.
        let Step::Ended { rows, error: None } = exec.apply(Event::Done { elapsed: Duration::from_millis(5), rows: 99 }) else { panic!() };
        assert_eq!(rows, Some(2));
        assert!(exec.is_done());
        assert_eq!(exec.status(&grid, true), "5 ms");
        assert_eq!(exec.status(&grid, false), "2 rows · 5 ms");
        assert!(exec.metrics(&grid).contains("First rows"));

        // No result set: the rows affected.
        let mut exec = running();
        let Step::Ended { rows, .. } = exec.apply(Event::Done { elapsed: Duration::ZERO, rows: 7 }) else { panic!() };
        assert_eq!(rows, Some(7));
        assert_eq!(exec.status(&ResultSet::default(), false), "7 rows affected · 0 ms");

        let mut exec = running();
        let Step::Ended { error: Some(Failure { message, at, code }), .. } = exec.apply(Event::Error { message: "bad".into(), at: Some(3), code: Some("42601".into()) }) else { panic!() };
        assert_eq!((message.as_str(), at, code.as_deref(), exec.error()), ("bad", Some(3), Some("42601"), Some("bad")));
        assert!(!exec.is_running() && !exec.is_done());

        let mut exec = running();
        let after = Duration::from_secs(30);
        let Step::Ended { rows: None, error: Some(Failure { message, at: None, code: None }) } = exec.apply(Event::TimedOut { after }) else { panic!() };
        assert_eq!((message.as_str(), exec.status(&grid, false).as_str()), ("Timed out after 30 s.", "Timed out after 30 s"));
        assert!(exec.export_hint().unwrap().contains("Only loaded rows"));
        exec.explain_timeout("Roll back.".into());
        assert_eq!((exec.error(), exec.elapsed(), exec.is_running()), (Some("Roll back."), after, false));

        let mut exec = running();
        exec.apply(Event::Canceled);
        assert!(exec.export_hint().unwrap().contains("Only loaded rows") && exec.error().is_none());
        assert_eq!(Execution::default().status(&ResultSet::default(), false), "Ready");
    }
}
