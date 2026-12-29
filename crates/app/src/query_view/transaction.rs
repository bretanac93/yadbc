//! The tab's transaction: its state and buttons beside Run, and what guards it
//! when the tab closes or the connection drops.

use std::time::Instant;

use yadbc_core::{Transaction, TxCommand, TxState};

use super::*;

/// What writes to the browsed table.
#[derive(Clone, Copy)]
pub(super) enum Work {
    Save,
    Import,
}

/// What the view keeps about it; the state itself is the session's.
#[derive(Default)]
pub(super) struct Tracked {
    /// As of the last look, to notice one that ended.
    seen: Transaction,
    /// Something wanted to close the tab, and it asks first.
    leaving: bool,
    /// It changed the schema, which other sessions see once it commits.
    schema_changed: bool,
    /// A begin, commit, rollback or reconnect under way.
    pub(super) busy: Option<Task<()>>,
    /// The session is its own until it's done.
    pub(super) work: Option<Work>,
    /// Redraws the elapsed time while one is open.
    clock: Option<Task<()>>,
}

/// The state, as the toolbar shows it.
fn label(tx: &Transaction, now: Instant) -> String {
    let elapsed = || clock(tx.since.map_or(Duration::ZERO, |since| now.saturating_duration_since(since)));
    match tx.state {
        TxState::AutoCommit => "Auto-commit".into(),
        TxState::Manual => "Auto-commit off".into(),
        TxState::Open => format!("Transaction open · {}", elapsed()),
        TxState::Failed => format!("Transaction failed · {}", elapsed()),
        TxState::Lost => "Transaction lost".into(),
    }
}

/// 75 s -> "1:15".
fn clock(elapsed: Duration) -> String {
    let s = elapsed.as_secs();
    match s / 3600 {
        0 => format!("{}:{:02}", s / 60, s % 60),
        h => format!("{h}:{:02}:{:02}", s / 60 % 60, s % 60),
    }
}

/// What to say once the connection is gone, with `tx` as the session has it.
fn lost(tx: &Transaction) -> &'static str {
    if tx.state == TxState::Lost {
        "Connection lost. Uncommitted changes roll back, but a commit may have succeeded. Reconnect and verify your data."
    } else {
        "The connection was lost."
    }
}

/// How `command` went, for the status bar. `ended`: it's over, though the
/// command failed. `stale`: rows from inside it still show.
fn outcome(command: TxCommand, result: Result<(), String>, ended: bool, stale: bool) -> Option<Result<String, String>> {
    let verb = match command {
        TxCommand::Begin => "begin",
        TxCommand::Commit => "commit",
        TxCommand::Rollback => "roll back",
    };
    match (result, command) {
        (Err(e), _) if ended => Some(Err(format!("Couldn't {verb}. The database rolled back the transaction. {e}"))),
        (Err(e), _) => Some(Err(format!("Couldn't {verb}: {e}"))),
        (Ok(()), TxCommand::Begin) => None,
        (Ok(()), TxCommand::Commit) => Some(Ok("Committed.".into())),
        (Ok(()), TxCommand::Rollback) if stale => Some(Ok("Rolled back. Displayed rows may be outdated.".into())),
        (Ok(()), TxCommand::Rollback) => Some(Ok("Rolled back.".into())),
    }
}

/// What became of a run that timed out, and how to go on. `ended`: the open
/// transaction is over.
pub(super) fn after_timeout(tx: &Transaction, ended: bool, ran: Ran, engine: Engine) -> String {
    let limit = "The limit is under Safety in the connection's settings.";
    let now = match tx.state {
        TxState::Failed => "Transaction failed. Roll back to continue.",
        TxState::Open => "Earlier changes remain uncommitted. Commit or roll back.",
        // SQLite undoes the whole transaction when a write is stopped.
        _ if ended && ran == Ran::One && engine == Engine::Sqlite => "The entire transaction was rolled back.",
        _ if ended => "Transaction ended. Commit status unknown. Verify your data.",
        _ if ran == Ran::Transacting => "Some changes may have committed. Verify your data.",
        _ if ran == Ran::Several && engine == Engine::Postgres => "No changes from this run were committed.",
        _ if ran == Ran::Several => "Earlier statements took effect.",
        _ => return limit.into(),
    };
    format!("{now}\n{limit}")
}

/// What a run consisted of.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Ran {
    One,
    /// Postgres runs them as one.
    Several,
    /// Several that may begin or end a transaction themselves.
    Transacting,
}

impl Ran {
    pub(super) fn of(sql: &str, dialect: yadbc_core::Dialect) -> Self {
        // `call` and `execute` run statements that aren't in the text.
        const WORDS: [&str; 8] = ["begin", "start", "savepoint", "commit", "rollback", "autocommit", "call", "execute"];
        let mut words = sql.split(|c: char| !(c.is_alphanumeric() || c == '_'));
        if yadbc_sql::statements(sql, dialect).len() < 2 {
            Ran::One
        } else if words.any(|word| WORDS.iter().any(|w| w.eq_ignore_ascii_case(word))) {
            Ran::Transacting
        } else {
            Ran::Several
        }
    }
}

/// The databases that differ in what a stopped run leaves behind.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Engine {
    Postgres,
    Sqlite,
    Other,
}

/// What to say when a `save` or an `import` failed. `closed`: the connection
/// was lost, so the commit may have arrived; not if it was part of a
/// transaction, which is lost whole.
pub(super) fn work_failed(work: Work, error: &str, tx: &Transaction, closed: bool) -> String {
    let done = match work {
        Work::Save => "saved",
        Work::Import => "imported",
    };
    if closed && tx.state != TxState::Lost {
        format!("Rows may have been {done}. Reconnect and verify before retrying. {error}")
    } else {
        format!("Nothing {done}: {error}")
    }
}

impl QueryView {
    /// Stops a paused query to make way for `next`. Canceling it would fail the
    /// transaction it's in, so there its rows are left unread instead, unless
    /// the transaction is to go anyway.
    pub(super) fn stop_paused(&self, next: Run) {
        let keep = !matches!(next, Run::Transact(TxCommand::Rollback));
        if keep && self.session.transaction().is_open() {
            self.exec.skip_rest();
        } else {
            self.exec.cancel();
        }
    }

    /// The session is in use, so a transaction command has to wait.
    pub(super) fn engaged(&self) -> bool {
        self.running() || self.held() || self.tx.work.is_some()
    }

    /// Nothing can run yet: a transaction command or a reconnect is under way,
    /// or the tab has no connection of its own.
    pub(super) fn held(&self) -> bool {
        self.tx.busy.is_some() || self.link != Link::Own
    }

    /// True, saying so, while a save or an import has the session.
    pub fn must_wait(&mut self, cx: &mut Context<Self>) -> bool {
        if let Some(work) = self.tx.work {
            let name = match work {
                Work::Save => "save",
                Work::Import => "import",
            };
            self.notice = Some(Err(format!("Wait for the {name} to finish.")));
            cx.notify();
        }
        self.tx.work.is_some()
    }

    /// Begins, commits or rolls back. Staged edits stay staged.
    pub(super) fn transact(&mut self, command: TxCommand, window: &mut Window, cx: &mut Context<Self>) {
        if self.engaged() {
            return;
        }
        self.notice = None;
        let session = self.session.clone();
        self.tx.busy = Some(cx.spawn_in(window, async move |this, cx| {
            let result = session.transact(command).await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.tx.busy = None;
                let ended = this.session.transaction().ended_since(&this.tx.seen);
                this.follow_transaction(false, cx);
                // A browsed table goes back to what's in the database.
                let rolled_back = command == TxCommand::Rollback && result.is_ok();
                let reload = (this.run_after.take().is_some() || rolled_back) && this.browsing.is_some() && !this.has_changes(cx);
                if reload {
                    this.run(Run::Browse, window, cx);
                }
                let stale = !reload && !this.table.read(cx).delegate().rs.columns.is_empty();
                this.notice = outcome(command, result, ended, stale);
                cx.notify();
            });
        }));
        cx.notify();
    }

    pub(super) fn after_timeout(&self, ran: Ran) -> String {
        let tx = self.session.transaction();
        let engine = match self.session {
            Session::Pg(_) => Engine::Postgres,
            Session::Sqlite(_) => Engine::Sqlite,
            _ => Engine::Other,
        };
        after_timeout(&tx, tx.ended_since(&self.tx.seen), ran, engine)
    }

    /// Looks at the state again after anything that may have changed it.
    /// `stopped`: a run ended in an error or was canceled.
    pub(super) fn follow_transaction(&mut self, stopped: bool, cx: &mut Context<Self>) {
        let now = self.session.transaction();
        if stopped && now.ended_since(&self.tx.seen) {
            self.notice = Some(Err("The open transaction ended during this run.".into()));
        }
        self.tx.seen = now;
        if now.is_open() {
            self.tx.schema_changed |= self.changes_schema;
            if self.tx.clock.is_none() {
                self.tx.clock = Some(cx.spawn(async move |this, cx| {
                    loop {
                        cx.background_executor().timer(Duration::from_secs(1)).await;
                        let open = this.update(cx, |this, cx| {
                            cx.notify();
                            let open = this.session.transaction().is_open();
                            if !open {
                                this.tx.clock = None;
                            }
                            // Whatever it said about the transaction no longer holds.
                            if this.session.is_closed() {
                                this.notice = None;
                            }
                            open
                        });
                        if !open.unwrap_or(false) {
                            return;
                        }
                    }
                }));
            }
        } else {
            self.tx.leaving &= now.may_be_open();
            if std::mem::take(&mut self.tx.schema_changed) {
                self.sidebar.update(cx, |s, cx| s.reload(cx));
            }
        }
    }

    /// Ends the note about saved rows: whether they're committed yet.
    pub(super) fn saved_where(&self) -> &'static str {
        if self.session.transaction().is_open() { " · uncommitted" } else { "." }
    }

    /// Whether one is open, or may be, as a run hasn't said yet.
    pub fn has_transaction(&self) -> bool {
        self.link == Link::Own && self.session.transaction().may_be_open()
    }

    pub fn writing(&self) -> bool {
        self.tx.work.is_some()
    }

    pub fn closing(&self) -> bool {
        self.tx.leaving
    }

    pub fn cancel_close(&mut self, cx: &mut Context<Self>) {
        self.tx.leaving = false;
        cx.notify();
    }

    /// True, saying why in the tab, when closing it would roll back a transaction
    /// or leave a save or an import without an answer.
    pub fn must_stay(&mut self, cx: &mut Context<Self>) -> bool {
        let waits = self.must_wait(cx);
        self.tx.leaving = self.has_transaction() && !waits;
        cx.notify();
        self.tx.leaving || waits
    }

    /// The session it was made with is the sidebar's: its own comes with [`Self::connected`].
    pub fn await_connection(&mut self) {
        self.link = Link::Connecting;
        self.notice = Some(Ok("Connecting…".into()));
    }

    /// The connection it waited for, or why there's none: it keeps its SQL and
    /// offers to try again.
    pub fn connected(&mut self, session: Result<Session, String>, cx: &mut Context<Self>) {
        match session {
            Ok(session) => {
                self.use_session(session.with_timeout(self.safety.timeout), cx);
                // An error said meanwhile, such as a failed save, stays.
                self.notice.take_if(|n| n.is_ok());
            }
            Err(e) => {
                self.link = Link::Failed;
                self.notice = Some(Err(format!("Couldn't connect: {e}")));
            }
        }
        cx.notify();
    }

    /// Whether it can run something now.
    #[cfg(test)]
    pub fn ready(&self) -> bool {
        !self.engaged()
    }

    fn use_session(&mut self, session: Session, cx: &mut Context<Self>) {
        (self.session, self.checker, self.link) = (session, None, Link::Own);
        // What waits to be confirmed was for the old connection.
        self.confirm = None;
        self.follow_transaction(false, cx);
    }

    fn reconnect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let session = self.session.clone();
        self.notice = Some(Ok("Reconnecting…".into()));
        self.tx.busy = Some(cx.spawn_in(window, async move |this, cx| {
            let result = session.fork().await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.tx.busy = None;
                // The rows may be from the transaction that was lost.
                let reload = (this.run_after.take().is_some() || result.is_ok()) && this.browsing.is_some() && !this.has_changes(cx);
                let notice = Some(match result {
                    Ok(session) => {
                        this.use_session(session, cx);
                        Ok("Reconnected.".into())
                    }
                    Err(e) => Err(format!("Couldn't reconnect: {e}")),
                });
                if reload {
                    this.run(Run::Browse, window, cx);
                }
                this.notice = notice;
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// The state, and the commands that apply to it.
    pub(super) fn render_transaction(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if !self.session.has_transactions() {
            return None;
        }
        let tx = self.session.transaction();
        let color = match tx.state {
            TxState::AutoCommit | TxState::Manual => cx.theme().muted_foreground,
            TxState::Open => cx.theme().foreground,
            TxState::Failed | TxState::Lost => cx.theme().danger,
        };
        let idle = !self.engaged();
        let button = |id: &'static str, label: &'static str, tooltip: &'static str, command: TxCommand, cx: &mut Context<Self>| {
            Button::new(id)
                .xsmall()
                .ghost()
                .label(label)
                .tooltip(tooltip)
                .disabled(!idle)
                .on_click(cx.listener(move |this, _, window, cx| this.run(Run::Transact(command), window, cx)))
        };
        Some(
            h_flex()
                .gap_1()
                .min_w_0()
                .child(
                    div()
                        .id("transaction")
                        .test_support()
                        .min_w_0()
                        .truncate()
                        .px_1()
                        .rounded_sm()
                        // Yellow text would be too faint on a light theme.
                        .when(tx.state == TxState::Open, |d| d.bg(cx.theme().warning.opacity(0.25)))
                        .text_xs()
                        .text_color(color)
                        .child(label(&tx, Instant::now())),
                )
                .map(|bar| match tx.state {
                    TxState::Lost => bar,
                    TxState::AutoCommit | TxState::Manual => {
                        bar.child(button("begin", "Begin", "Start a transaction", TxCommand::Begin, cx))
                    }
                    TxState::Open => bar
                        .child(button("commit", "Commit", "Commit all changes in this transaction", TxCommand::Commit, cx))
                        .child(button("rollback", "Roll back", "Undo all changes in this transaction", TxCommand::Rollback, cx)),
                    TxState::Failed => bar.child(button(
                        "rollback",
                        "Roll back",
                        "Roll back the failed transaction to continue",
                        TxCommand::Rollback,
                        cx,
                    )),
                }),
        )
    }

    /// Asks before closing over a transaction, or says the connection is gone.
    pub(super) fn render_transaction_notice(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let tx = self.session.transaction();
        let failed = self.link == Link::Failed;
        let (text, buttons) = if failed || self.link == Link::Own && self.session.is_closed() {
            let text = if failed { "This tab has no connection." } else { lost(&tx) };
            let reconnect = Button::new("reconnect")
                .small()
                .primary()
                .label("Reconnect")
                .disabled(self.tx.busy.is_some())
                .on_click(cx.listener(|this, _, window, cx| this.reconnect(window, cx)));
            (text, vec![reconnect])
        } else if self.tx.leaving && tx.may_be_open() {
            let stay = Button::new("keep-tab").small().ghost().label("Keep open").on_click(cx.listener(|this, _, _, cx| {
                this.cancel_close(cx);
            }));
            let close = Button::new("abandon-tab")
                .small()
                .danger()
                .label("Roll back and close tab")
                .on_click(cx.listener(|_, _, _, cx| cx.emit(TabEvent::Abandon)));
            let text = if tx.is_open() {
                "Closing this tab rolls back the transaction. Commit first to keep changes."
            } else {
                "Closing this tab rolls back any open transaction."
            };
            (text, vec![stay, close])
        } else {
            return None;
        };
        Some(
            h_flex()
                .flex_shrink_0()
                .flex_wrap()
                .gap_2()
                .px_2()
                .py_1()
                .border_b_1()
                .border_color(cx.theme().border)
                .bg(cx.theme().warning.opacity(0.15))
                .child(div().flex_1().min_w(px(200.)).child(text))
                .children(buttons),
        )
    }

    /// The commands that apply now, for the palette and shortcuts.
    pub(super) fn on_transaction_actions(&self, el: Div, cx: &mut Context<Self>) -> Div {
        let tx = self.session.transaction();
        let can_begin = self.session.has_transactions() && matches!(tx.state, TxState::AutoCommit | TxState::Manual);
        el.when(can_begin, |el| el.on_action(cx.listener(|this, _: &BeginTransaction, window, cx| this.run(Run::Transact(TxCommand::Begin), window, cx))))
            .when(tx.state == TxState::Open, |el| {
                el.on_action(cx.listener(|this, _: &CommitTransaction, window, cx| this.run(Run::Transact(TxCommand::Commit), window, cx)))
            })
            .when(tx.is_open(), |el| {
                el.on_action(cx.listener(|this, _: &RollbackTransaction, window, cx| this.run(Run::Transact(TxCommand::Rollback), window, cx)))
            })
    }
}

#[cfg(test)]
mod tests {
    // Not super::*: gpui's own `test` macro would replace the standard one.
    use super::{Engine, Ran, Work, after_timeout, work_failed, Duration, Instant, Transaction, TxCommand, TxState, label, lost, outcome};
    use super::{ParamStore, QueryView, Run, Safety, SchemaTree, Session};
    use gpui_kit::{AppContext as _, Context, TestAppContext, Window};

    #[gpui_kit::test]
    fn a_tab_runs_nothing_on_the_sidebars_connection(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::fonts::init(Default::default(), cx);
            cx.set_global(crate::vim::Enabled(false));
            crate::shortcuts::init(&Default::default(), cx);
        });
        let sidebars = Session::Synthetic { rows: 1, cols: 1 };
        let (tab, cx) = cx.add_window_view(|window, cx| {
            let sidebar = cx.new(|cx| SchemaTree::new(sidebars.clone(), window, cx));
            let params = cx.new(|_| ParamStore::new(None));
            QueryView::new(sidebars, sidebar, "Query 1".into(), None, params, Safety::new(None), window, cx)
        });
        let run = |tab: &mut QueryView, window: &mut Window, cx: &mut Context<QueryView>| {
            tab.run(Run::Editor { current: false }, window, cx);
            tab.running()
        };
        tab.update_in(cx, |tab, window, cx| {
            tab.set_sql("select 1".into(), window, cx);
            tab.await_connection();
            assert!(!run(tab, window, cx), "while connecting");
            tab.connected(Err("too many connections".into()), cx);
            assert!(tab.notice.as_ref().is_some_and(|n| n.as_ref().is_err_and(|e| e.contains("too many connections"))));
            assert!(!run(tab, window, cx), "after failing to connect");
            assert_eq!(tab.sql(cx), "select 1");
            tab.reconnect(window, cx);
        });
        cx.run_until_parked();
        // Not run: its thread could outlive the test, which GPUI's test scheduler aborts on.
        tab.update(cx, |tab, _| assert!(tab.ready(), "once it has its own"));
    }

    #[test]
    fn a_timeout_says_how_to_go_on() {
        let tx = |state| Transaction { state, ..Default::default() };
        let auto = tx(TxState::AutoCommit);
        assert!(after_timeout(&tx(TxState::Failed), false, Ran::Several, Engine::Postgres).contains("Roll back to continue"));
        assert!(after_timeout(&tx(TxState::Open), false, Ran::One, Engine::Other).contains("remain uncommitted"));
        assert!(after_timeout(&auto, true, Ran::One, Engine::Sqlite).contains("entire transaction was rolled back"));
        // `commit; select slow()`: it wasn't rolled back.
        for engine in [Engine::Postgres, Engine::Sqlite, Engine::Other] {
            assert!(after_timeout(&auto, true, Ran::Transacting, engine).contains("Commit status unknown"));
            // `begin; insert …; insert … select slow()`: SQLite undoes both.
            assert!(after_timeout(&auto, false, Ran::Transacting, engine).contains("Verify your data"));
        }
        assert!(after_timeout(&auto, false, Ran::Several, Engine::Postgres).starts_with("No changes from this run were committed"));
        assert!(after_timeout(&auto, false, Ran::Several, Engine::Other).contains("took effect"));
        assert!(after_timeout(&auto, false, Ran::One, Engine::Postgres).starts_with("The limit is under Safety"));
        let of = |sql| Ran::of(sql, yadbc_core::Dialect::SQLITE);
        assert_eq!(of("select 1;"), Ran::One);
        assert_eq!(of("insert into t values (1); select 2"), Ran::Several);
        assert_eq!(of("BEGIN; insert into t values (1); select 2"), Ran::Transacting);
        assert_eq!(of("insert into t values (1); /* */ savepoint a"), Ran::Transacting);
    }

    #[test]
    fn a_save_without_an_answer_isnt_called_unsaved() {
        let auto = Transaction::default();
        let lost = Transaction { state: TxState::Lost, ..Default::default() };
        assert_eq!(work_failed(Work::Save, "bad", &auto, false), "Nothing saved: bad");
        assert_eq!(work_failed(Work::Import, "bad", &auto, true), "Rows may have been imported. Reconnect and verify before retrying. bad");
        assert_eq!(work_failed(Work::Import, "bad", &lost, true), "Nothing imported: bad", "it went with the transaction");
    }

    #[test]
    fn the_label_counts_from_begin() {
        let since = Instant::now();
        let at = |state, secs| label(&Transaction { state, since: Some(since), ..Default::default() }, since + Duration::from_secs(secs));
        assert_eq!(at(TxState::Open, 0), "Transaction open · 0:00");
        assert_eq!(at(TxState::Open, 75), "Transaction open · 1:15");
        assert_eq!(at(TxState::Failed, 3725), "Transaction failed · 1:02:05");
        assert_eq!(label(&Transaction::default(), since), "Auto-commit");
    }

    #[test]
    fn a_lost_connection_says_what_became_of_the_transaction() {
        assert!(lost(&Transaction { state: TxState::Lost, ..Default::default() }).contains("verify your data"));
        assert!(!lost(&Transaction::default()).contains("transaction"));
    }

    #[test]
    fn a_failed_commit_says_whether_theres_anything_left() {
        let failed = |ended| outcome(TxCommand::Commit, Err("busy".into()), ended, false).unwrap().unwrap_err();
        assert_eq!(failed(false), "Couldn't commit: busy");
        assert!(failed(true).contains("rolled back the transaction"));
        let rolled_back = |stale| outcome(TxCommand::Rollback, Ok(()), true, stale).unwrap().unwrap();
        assert_eq!(rolled_back(false), "Rolled back.");
        assert!(rolled_back(true).contains("outdated"));
    }
}
