//! Drawing the query view.

use super::*;
use gpui_kit::component::menu::DropdownMenu as _;
use gpui_kit::component::tooltip::Tooltip;

impl Render for QueryView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let running = self.running();
        let toolbar = h_flex()
            .gap_1()
            .px_2()
            .h(px(30.))
            .flex_shrink_0()
            .map(|bar| {
                if running {
                    bar.child(Button::new("cancel").xsmall().label("Cancel").on_click(cx.listener(|this, _, _, _| this.cancel())))
                } else {
                    bar.child(
                        Button::new("run")
                            .ghost()
                            .xsmall()
                            .label("Run")
                            .tooltip("Run selection or current statement (Ctrl+Enter)")
                            .on_click(cx.listener(|this, _, window, cx| this.run(Run::Editor { current: true }, window, cx))),
                    )
                }
            })
            .child(
                Button::new("explain")
                    .xsmall()
                    .ghost()
                    .label("Explain")
                    .tooltip("How the database runs the statement under the cursor (Ctrl+Shift+E)")
                    .disabled(running)
                    .on_click(cx.listener(|this, _, window, cx| this.explain(window, cx))),
            )
            .child(
                Button::new("format")
                    .xsmall()
                    .ghost()
                    .label("Format")
                    .tooltip("Format the selection, or all (Ctrl+Shift+F)")
                    .on_click(cx.listener(|this, _, window, cx| this.format_sql(window, cx))),
            )
            .child(div().flex_1())
            .children(self.render_transaction(cx))
            .child(
                Button::new("vim")
                    .xsmall()
                    .ghost()
                    .selected(crate::vim::enabled(cx))
                    .label("Vim")
                    .tooltip("Vim keys in the editor")
                    .on_click(|_, _, cx| crate::vim::toggle(cx)),
            )
            .when(crate::vim::enabled(cx), |bar| {
                bar.child(
                    div()
                        .text_xs()
                        .font_family(cx.theme().mono_font_family.clone())
                        .text_color(cx.theme().muted_foreground)
                        .child(self.vim.label()),
                )
            });
        let error = self.exec.error().is_some();
        // Frame-time overlay for performance checks: YADBC_FPS=1.
        let fps = std::env::var_os("YADBC_FPS").is_some().then(|| gpui_fps::fps_monitor(window, cx));
        self.on_transaction_actions(v_flex(), cx)
            .size_full()
            .text_sm()
            .on_action(cx.listener(|this, _: &RunStatement, window, cx| this.run(Run::Editor { current: true }, window, cx)))
            .on_action(cx.listener(|this, _: &RunAll, window, cx| this.run(Run::Editor { current: false }, window, cx)))
            .on_action(cx.listener(|this, _: &FormatSql, window, cx| this.format_sql(window, cx)))
            .on_action(cx.listener(|this, _: &ExplainSql, window, cx| this.explain(window, cx)))
            // Esc cancels a running query; otherwise the editor gets it.
            .capture_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                if ev.keystroke.key != "escape" {
                    return;
                }
                if this.table.read(cx).delegate().editing.is_some() {
                    this.finish_edit(false, window, cx);
                    cx.stop_propagation();
                } else if this.running() {
                    this.cancel();
                    cx.stop_propagation();
                }
            }))
            .children(self.render_transaction_notice(cx))
            .child({
                let editor = v_flex()
                    .size_full()
                    .child(div().flex_1().min_h_0().child(crate::fonts::editor(&self.editor, cx).bordered(false).aria_label("SQL").size_full()))
                    .child(toolbar)
                    .when(self.vim.is_bare(), |panel| panel.child(VimCursor::bare_block(&self.editor, cx)));
                // Just the editor until there's something to show below it.
                if !self.has_results() {
                    div().flex_1().min_h_0().child(editor).into_any_element()
                } else {
                    // Beside the notice above, it takes what's left, not the whole height.
                    div().flex_1().min_h_0().child(v_resizable("editor-results")
                    .child(resizable_panel().size(px(200.)).size_range(px(90.)..px(2000.)).child(editor))
                    .child(
                        v_flex()
                            .size_full()
                            .children(self.render_confirm(cx))
                            .children(self.render_browse_bar(cx))
                            .children(self.render_params(cx))
                            .children(self.render_result_tabs(cx))
                            .child(match (&self.plan, self.exec.error()) {
                                _ if self.browsing.as_ref().is_some_and(|b| b.view > 0) => fill(self.render_structure(cx)),
                                _ if let Some(review) = self.reviewing() => fill(self.render_review(review, cx)),
                                (Load::Ready(plan), _) => fill(self.render_plan(plan, cx).into_any_element()),
                                (Load::Loading(_), _) => div()
                                    .p_3()
                                    .text_color(cx.theme().muted_foreground)
                                    .child("Explaining…")
                                    .into_any_element(),
                                (Load::Idle, Some(message)) => self.render_error(message, cx).into_any_element(),
                                (Load::Idle, None) => self.with_preview(div()
                                    .flex_1()
                                    .min_h_0()
                                    .on_action(cx.listener(|this, _: &CopySelection, _, cx| this.copy(cx)))
                                    .on_action(cx.listener(|this, _: &ExtendUp, _, cx| this.extend(-1, 0, cx)))
                                    .on_action(cx.listener(|this, _: &ExtendDown, _, cx| this.extend(1, 0, cx)))
                                    .on_action(cx.listener(|this, _: &ExtendLeft, _, cx| this.extend(0, -1, cx)))
                                    .on_action(cx.listener(|this, _: &ExtendRight, _, cx| this.extend(0, 1, cx)))
                                    .on_action(cx.listener(|this, _: &PreviewCell, window, cx| this.toggle_preview(window, cx)))
                                    .on_action(cx.listener(|this, _: &FollowReference, window, cx| this.follow_selected(window, cx)))
                                    .on_action(cx.listener(|this, _: &GoBack, window, cx| this.go_back(window, cx)))
                                    .on_action(cx.listener(|this, _: &GoForward, window, cx| this.go_forward(window, cx)))
                                    .child(crate::fonts::table(&self.table, cx))
                                    .into_any_element()),
                            })
                            .into_any_element(),
                    ))
                    .into_any_element()
                }
            })
            .child(
                h_flex()
                    .gap_2()
                    .px_2()
                    .py_1()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .text_color(if error || matches!(self.notice, Some(Err(_))) { cx.theme().danger } else { cx.theme().muted_foreground })
                    .child(
                        div()
                            .id("query-status")
                            .flex_1()
                            .text_xs()
                            .child(self.status(cx))
                            .when((self.exec.is_done() || self.exec.is_paused()) && !self.table.read(cx).delegate().rs.columns.is_empty(), |status| {
                                let view = cx.entity();
                                status.tooltip(move |window, cx| {
                                    let view = view.read(cx);
                                    let details = view.exec.metrics(&view.table.read(cx).delegate().rs);
                                    Tooltip::new(details).build(window, cx)
                                })
                            }),
                    )
                    .when(!running && !self.table.read(cx).delegate().rs.columns.is_empty(), |bar| {
                        bar.child(
                            Button::new("export-csv")
                                .xsmall()
                                .ghost()
                                .label("Export CSV")
                                .on_click(cx.listener(|this, _, _, cx| this.export_csv(cx))),
                        )
                    })
                    .when(self.exec.is_paused(), |bar| {
                        bar.child(
                            Button::new("load-more")
                                .xsmall()
                                .label(format!("Load {} more", fmt_count(ROW_CAP)))
                                .on_click(cx.listener(|this, _, window, cx| this.load_more(false, window, cx))),
                        )
                        .child(
                            Button::new("load-all")
                                .xsmall()
                                .ghost()
                                .label("Load all")
                                .on_click(cx.listener(|this, _, window, cx| this.load_more(true, window, cx))),
                        )
                    }),
            )
            .children(fps)
    }
}

impl QueryView {
    /// Filter and page controls while browsing a table.
    /// "Result 1 · Result 2 …" when a run gave more than one.
    pub(super) fn render_result_tabs(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if self.exec.result_count() < 2 {
            return None;
        }
        let tabs = (1..=self.exec.result_count()).map(|n| Tab::new().label(format!("Result {n}")));
        Some(
            div().px_2().py_1().border_b_1().border_color(cx.theme().border).child(
                TabBar::new("results")
                    .segmented()
                    .small()
                    .selected_index(self.exec.shown())
                    .on_click(cx.listener(|this, ix: &usize, window, cx| {
                        this.keep_open_edit(window, cx);
                        this.show_result(*ix, cx)
                    }))
                    .children(tabs),
            ),
        )
    }

    /// Asks before running an update or delete that has no `where`.
    pub(super) fn render_confirm(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let (_, _, statements) = self.confirm.as_ref()?;
        let what = statements.iter().map(|s| format!("`{s}`")).collect::<Vec<_>>().join(", ");
        Some(
            h_flex()
                .flex_wrap()
                .gap_2()
                .px_2()
                .py_1()
                .border_b_1()
                .border_color(cx.theme().border)
                .bg(cx.theme().warning.opacity(0.15))
                .child(div().flex_1().min_w(px(200.)).child(format!("{what} has no `where`: it changes every row.")))
                .child(
                    Button::new("cancel-run")
                        .small()
                        .ghost()
                        .label("Cancel")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.confirm = None;
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("run-anyway")
                        .small()
                        .danger()
                        .label("Run anyway")
                        .on_click(cx.listener(|this, _, window, cx| this.run_anyway(window, cx))),
                ),
        )
    }

    pub(super) fn render_browse_bar(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let b = self.browsing.as_ref()?;
        let browse = &b.browse;
        if let Some(review) = &b.review {
            return Some(self.render_review_bar(review, cx));
        }
        let view = TabBar::new("data-structure")
            .segmented()
            .small()
            .selected_index(b.view)
            .on_click(cx.listener(|this, ix: &usize, window, cx| this.show_table_view(*ix, window, cx)))
            .children([Tab::new().label("Data"), Tab::new().label("Structure"), Tab::new().label("SQL")]);
        if b.view > 0 {
            return Some(
                h_flex()
                    .gap_2()
                    .px_2()
                    .py_1()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .children(self.history_buttons(cx))
                    .child(view)
                    .child(div().flex_1())
                    .child(self.structure_actions(cx))
                    .child(
                        Button::new("reload-structure")
                            .small()
                            .ghost()
                            .icon(IconName::Redo)
                            .accessibility_label("Reload structure")
                            .on_click(cx.listener(|this, _, window, cx| this.load_structure(window, cx))),
                    )
                    .into_any_element(),
            );
        }
        let rows = self.table.read(cx).delegate().rs.rows();
        let first = browse.page * Browse::PAGE_ROWS;
        let finished = self.exec.is_done();
        let range = if rows == 0 { "No rows".to_string() } else {
            format!("Rows {}–{}", fmt_count(first + 1), fmt_count(first + rows))
        };
        Some(
            h_flex()
                .flex_wrap()
                .gap_2()
                .px_2()
                .py_1()
                .border_b_1()
                .border_color(cx.theme().border)
                .children(self.history_buttons(cx))
                .child(view)
                .when(finished && !self.session.is_read_only(), |bar| {
                    bar.child(
                        Button::new("import-csv")
                            .small()
                            .ghost()
                            .label("Import CSV")
                            .tooltip("Add the rows of a CSV file; its header names the columns")
                            .on_click(cx.listener(|this, _, window, cx| this.import_csv(window, cx))),
                    )
                })
                .child(div().flex_1().min_w(px(160.)).child(Input::new(&self.filter).small().cleanable(true).aria_label("Filter rows")))
                .children(self.related_button(cx))
                .map(|bar| match &b.pk {
                    None if finished => bar.child(div().text_color(cx.theme().muted_foreground).child(
                        if self.session.is_read_only() { "Read-only connection" } else { "Read-only: no primary key" },
                    )),
                    None => bar,
                    Some(_) => {
                        let grid = self.table.read(cx).delegate();
                        let (saving, can_add) = (grid.changes.is_saving(), grid.changes.can_add_row(grid.rs.columns.len()));
                        bar.child(Button::new("add-row").small().ghost().label("Add row").disabled(!can_add).on_click(cx.listener(|this, _, _, cx| this.add_row(cx))))
                            .child(Button::new("delete-row").small().ghost().label("Delete row").disabled(saving).on_click(cx.listener(|this, _, _, cx| {
                                this.change_selected(cx, |g, row, _| g.changes.toggle_delete(&g.rs, row))
                            })))
                            .child(Button::new("set-null").small().ghost().label("Set NULL").disabled(saving).on_click(cx.listener(|this, _, _, cx| {
                                this.change_selected(cx, |g, row, col| {
                                    if let Some(col) = col.filter(|_| !g.changes.deleted.contains(&row)) {
                                        g.changes.set(&g.rs, row, col, None);
                                    }
                                })
                            })))
                            .when(self.has_changes(cx), |bar| {
                                bar.child(
                                    Button::new("preview-sql")
                                        .small()
                                        .label("Preview SQL")
                                        .tooltip("The statements Save will run")
                                        .on_click(cx.listener(|this, _, window, cx| this.open_review(window, cx))),
                                )
                            })
                            .children(self.save_buttons(cx))
                    }
                })
                // The pager wraps as one piece.
                .child(
                    h_flex()
                        .child(
                            Button::new("prev-page")
                                .small()
                                .ghost()
                                .icon(IconName::ChevronLeft)
                                .accessibility_label("Previous page")
                                .disabled(browse.page == 0)
                                .on_click(cx.listener(|this, _, window, cx| this.turn_page(-1, window, cx))),
                        )
                        .child(div().text_color(cx.theme().muted_foreground).child(range))
                        .child(
                            Button::new("next-page")
                                .small()
                                .ghost()
                                .icon(IconName::ChevronRight)
                                .accessibility_label("Next page")
                                // A full page probably means more; an exactly full last page shows an empty next one.
                                .disabled(!finished || rows < Browse::PAGE_ROWS)
                                .on_click(cx.listener(|this, _, window, cx| this.turn_page(1, window, cx))),
                        ),
                )
                .into_any_element(),
        )
    }

    /// Discard and Save, while there are staged edits.
    pub(super) fn save_buttons(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let staged = &self.table.read(cx).delegate().changes;
        let (changes, saving) = (staged.count(), staged.is_saving());
        let save = match changes {
            _ if saving => "Saving…".to_string(),
            1 => "Save 1 row".into(),
            n => format!("Save {n} rows"),
        };
        (changes > 0).then(|| {
            h_flex()
                .gap_2()
                .flex_shrink_0()
                .child(Button::new("discard").small().label("Discard").disabled(saving).on_click(cx.listener(|this, _, window, cx| this.discard(window, cx))))
                .child(
                    Button::new("save")
                        .small()
                        .primary()
                        .label(save)
                        .disabled(saving)
                        .on_click(cx.listener(|this, _, window, cx| this.save(window, cx))),
                )
        })
    }

    /// Back and Forward, once a link has been followed or another table opened.
    fn history_buttons(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let (back, forward) = (self.history.can_go_back(), self.history.can_go_forward());
        if !back && !forward {
            return None;
        }
        let keys = if cfg!(target_os = "macos") { ("Cmd+[", "Cmd+]") } else { ("Alt+Left", "Alt+Right") };
        Some(
            h_flex()
                .child(
                    Button::new("go-back")
                        .small()
                        .ghost()
                        .icon(IconName::ArrowLeft)
                        .accessibility_label("Back")
                        .tooltip(format!("Back ({})", keys.0))
                        .disabled(!back)
                        .on_click(cx.listener(|this, _, window, cx| this.go_back(window, cx))),
                )
                .child(
                    Button::new("go-forward")
                        .small()
                        .ghost()
                        .icon(IconName::ArrowRight)
                        .accessibility_label("Forward")
                        .tooltip(format!("Forward ({})", keys.1))
                        .disabled(!forward)
                        .on_click(cx.listener(|this, _, window, cx| this.go_forward(window, cx))),
                ),
        )
    }

    /// The selected row's related rows, while the table has foreign keys either way.
    fn related_button(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if !self.has_links(cx) {
            return None;
        }
        let row = Grid::selected_row(self.table.read(cx).selection());
        let view = cx.entity().downgrade();
        Some(
            Button::new("related")
                .small()
                .ghost()
                .label("Related")
                .tooltip("Rows the selected row references, and rows that reference it (Alt+Enter opens the selected cell's)")
                .disabled(row.is_none())
                .dropdown_menu(move |menu, _, cx| {
                    let (Some(row), Some(this)) = (row, view.upgrade()) else { return menu };
                    let (outgoing, incoming) = this.read(cx).row_links(row, cx);
                    navigation::link_menu(view.clone(), menu.max_w(px(480.)), outgoing, incoming)
                }),
        )
    }

    pub(super) fn render_error(&self, message: &str, cx: &mut Context<Self>) -> impl IntoElement {
        let place = self.error_at.map(|at| {
            let pos = self.editor.read(cx).text().offset_to_position(at);
            format!("Line {}, column {}", pos.line + 1, pos.character + 1)
        });
        let mut lines = message.lines();
        v_flex()
            .id("error")
            .size_full()
            .overflow_y_scroll()
            .gap_2()
            .p_3()
            .child(div().text_color(cx.theme().danger).child(lines.next().unwrap_or("").to_string()))
            .children(lines.map(|l| div().child(l.to_string())))
            .children(place.map(|place| {
                h_flex()
                    .gap_2()
                    .text_color(cx.theme().muted_foreground)
                    .child(place)
                    .child(
                        Button::new("go-to-error")
                            .xsmall()
                            .label("Go to error")
                            .on_click(cx.listener(|this, _, window, cx| this.go_to_error(window, cx))),
                    )
            }))
    }
}

/// `content` in the space left, out of the layout's flow: content taller than
/// the space scrolls inside it rather than growing the panel past the window.
fn fill(content: AnyElement) -> AnyElement {
    div().flex_1().min_h_0().relative().child(v_flex().absolute().inset_0().child(content)).into_any_element()
}
