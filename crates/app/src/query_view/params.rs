//! `:name` parameters: stored values, binding before a run, the inputs.

use super::*;

/// Values for `:name` parameters, shared by a connection's tabs and kept on disk.
pub struct ParamStore {
    /// `None` keeps them in memory only.
    path: Option<PathBuf>,
    values: BTreeMap<String, String>,
}

impl ParamStore {
    pub fn new(path: Option<PathBuf>) -> Self {
        let values = path.as_deref().map(yadbc_core::params::load).unwrap_or_default();
        Self { path, values }
    }

    pub(super) fn get(&self, name: &str) -> Option<String> {
        self.values.get(name).filter(|v| !v.trim().is_empty()).cloned()
    }

    pub(super) fn set(&mut self, name: &str, value: String) {
        if self.values.get(name) == Some(&value) {
            return;
        }
        self.values.insert(name.to_string(), value);
        // ponytail: rewrites the small file on each keystroke; debounce if it ever shows.
        if let Some(path) = &self.path
            && let Err(e) = yadbc_core::params::save(path, &self.values)
        {
            crate::report(format!("couldn't save parameter values: {e}"));
        }
    }
}

impl QueryView {
    /// Fills in `:name` parameters from the shared values, showing an input for each.
    /// `None` when one has no value yet: its input gets the focus instead.
    pub(super) fn bind_parameters(&mut self, sql: String, browsing: bool, window: &mut Window, cx: &mut Context<Self>) -> Option<String> {
        self.bound = None;
        if browsing {
            self.param_inputs.clear();
            return Some(sql);
        }
        let mut names: Vec<String> = vec![];
        let dialect = self.session.dialect();
        for (_, name) in parameters(&sql, dialect) {
            if !names.contains(&name) {
                names.push(name);
            }
        }
        if !self.param_inputs.iter().map(|(n, _)| n).eq(names.iter()) {
            self.make_param_inputs(names, window, cx);
        }
        if self.param_inputs.is_empty() {
            return Some(sql);
        }
        let store = self.params.read(cx);
        match bind(&sql, |name| store.get(name), dialect) {
            Ok(bound) => {
                let sql = bound.sql.clone();
                self.bound = Some(bound);
                Some(sql)
            }
            Err(missing) => {
                let list = missing.iter().map(|n| format!(":{n}")).collect::<Vec<_>>().join(", ");
                self.notice = Some(Err(format!("Give {list} a value, then run again.")));
                if let Some((_, input)) = self.param_inputs.iter().find(|(n, _)| *n == missing[0]) {
                    input.update(cx, |i, cx| i.focus(window, cx));
                }
                cx.notify();
                None
            }
        }
    }

    pub(super) fn make_param_inputs(&mut self, names: Vec<String>, window: &mut Window, cx: &mut Context<Self>) {
        self._param_subscriptions.clear();
        self.param_inputs = names
            .into_iter()
            .map(|name| {
                let value = self.params.read(cx).values.get(&name).cloned().unwrap_or_default();
                let input = cx.new(|cx| InputState::new(window, cx).placeholder("text, 42, null, (expression)").default_value(value));
                let key = name.clone();
                self._param_subscriptions.push(cx.subscribe_in(&input, window, move |this, input, ev, window, cx| match ev {
                    InputEvent::Change => {
                        let value = input.read(cx).value().to_string();
                        this.params.update(cx, |p, _| p.set(&key, value));
                    }
                    InputEvent::PressEnter { .. } => this.run(this.last_run, window, cx),
                    _ => {}
                }));
                (name, input)
            })
            .collect();
    }

    /// One input per `:name` parameter of the SQL last run from the editor.
    pub(super) fn render_params(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if self.param_inputs.is_empty() {
            return None;
        }
        let theme = cx.theme();
        Some(
            h_flex()
                .flex_wrap()
                .gap_x_3()
                .gap_y_1()
                .px_2()
                .py_1()
                .border_b_1()
                .border_color(theme.border)
                .children(self.param_inputs.iter().map(|(name, input)| {
                    h_flex()
                        .gap_1()
                        .child(div().font_family(theme.mono_font_family.clone()).text_color(theme.muted_foreground).child(format!(":{name}")))
                        .child(div().w(px(180.)).child(Input::new(input).small().aria_label(format!("Value of :{name}"))))
                })),
        )
    }
}
