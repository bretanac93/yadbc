//! Drawing a query plan: the steps as an indented tree, each with its own time.

use yadbc_core::explain::{Node, Plan};

use super::*;

fn ms(t: f64) -> String {
    if t < 1. { format!("{t:.2} ms") } else { format!("{t:.1} ms") }
}

impl QueryView {
    /// The plan in place of the results: the Explain button's answer.
    pub(super) fn render_plan(&self, plan: &Result<Plan, String>, cx: &mut Context<Self>) -> impl IntoElement {
        let close = Button::new("close-plan")
            .xsmall()
            .ghost()
            .label("Back to results")
            .on_click(cx.listener(|this, _, _, cx| {
                this.plan = Load::Idle;
                cx.notify();
            }));
        let header = |summary: String| {
            h_flex()
                .gap_2()
                .px_2()
                .py_1()
                .border_b_1()
                .border_color(cx.theme().border)
                .child(div().flex_1().text_color(cx.theme().muted_foreground).child(summary))
                .child(close)
        };
        let plan = match plan {
            Ok(plan) => plan,
            Err(e) => {
                return v_flex()
                    .flex_1().min_h_0().w_full()
                    .child(header("Plan".into()))
                    .child(div().p_3().text_color(cx.theme().danger).child(e.clone()))
                    .into_any_element();
            }
        };
        let summary = match (plan.planning_ms, plan.execution_ms) {
            (Some(p), Some(e)) => format!("Plan · ran in {} (planning {}) · changes rolled back", ms(e), ms(p)),
            (None, Some(e)) => format!("Plan · ran in {} · changes rolled back", ms(e)),
            _ => "Plan · estimated, not run".into(),
        };
        // Each step's share of the run, from its own time.
        let total = plan.execution_ms.or_else(|| plan.roots.iter().filter_map(|n| n.total_ms).reduce(f64::max)).unwrap_or(0.);
        let mut rows = vec![];
        fn walk<'a>(node: &'a Node, depth: usize, out: &mut Vec<(usize, &'a Node)>) {
            out.push((depth, node));
            for child in &node.children {
                walk(child, depth + 1, out);
            }
        }
        for root in &plan.roots {
            walk(root, 0, &mut rows);
        }
        let theme = cx.theme();
        let steps = rows.into_iter().enumerate().map(|(i, (depth, node))| {
            let share = node.self_ms.filter(|_| total > 0.).map_or(0., |t| (t / total).clamp(0., 1.));
            let off = node.misestimate().filter(|m| *m >= Node::MISESTIMATE);
            let rows = rows_label(node);
            div()
                .id(("plan-step", i))
                .relative()
                .border_b_1()
                .border_color(theme.border)
                // The step's share of the time, as a bar behind it.
                .child(div().absolute().top_0().left_0().h_full().w(relative(share as f32)).bg(theme.danger.opacity(0.18)))
                .child(
                    h_flex()
                        .items_start()
                        .gap_3()
                        .py_1()
                        .pr_2()
                        .pl(px(8. + 18. * depth as f32))
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .child(div().font_weight(FontWeight::MEDIUM).child(node.title.clone()))
                                .children(node.details.iter().map(|d| {
                                    div().text_xs().text_color(theme.muted_foreground).font_family(theme.mono_font_family.clone()).child(d.clone())
                                })),
                        )
                        .children(rows.map(|r| {
                            div()
                                .flex_shrink_0()
                                .text_color(if off.is_some() { theme.warning } else { theme.muted_foreground })
                                .child(match off {
                                    Some(m) => format!("{r} · {m:.0}× off"),
                                    None => r,
                                })
                        }))
                        .children(node.self_ms.map(|t| div().flex_shrink_0().w(px(80.)).text_right().child(ms(t)))),
                )
        });
        v_flex()
            .flex_1().min_h_0().w_full()
            .child(header(summary))
            .child(v_flex().id("plan").flex_1().min_h_0().overflow_y_scroll().children(steps))
            .into_any_element()
    }
}

/// What a step says about its rows: how many against the estimate, or the
/// estimate alone when the plan wasn't run.
fn rows_label(node: &Node) -> Option<String> {
    match (node.rows, node.estimated_rows) {
        (Some(rows), Some(est)) => Some(format!("{} (est. {})", row_count(rows as u64), fmt_count(est as u64))),
        (Some(rows), None) => Some(row_count(rows as u64)),
        (None, est) => est.map(|est| format!("est. {}", row_count(est as u64))),
    }
}

#[cfg(test)]
mod tests {
    use super::{Node, rows_label};

    #[test]
    fn estimates_show_without_a_run() {
        let label = |rows, estimated_rows| rows_label(&Node { rows, estimated_rows, ..Node::default() });
        assert_eq!(label(Some(2.), Some(1200.)).as_deref(), Some("2 rows (est. 1,200)"));
        assert_eq!(label(Some(1.), None).as_deref(), Some("1 row"));
        assert_eq!(label(None, Some(1200.)).as_deref(), Some("est. 1,200 rows"), "only planned");
        assert_eq!(label(None, None), None);
    }
}
