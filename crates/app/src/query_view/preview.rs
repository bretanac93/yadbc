//! The cell preview: Shift+Enter in the grid shows the selected cell's whole
//! value beside it, JSON formatted and highlighted.

use gpui_kit::component::input::{Editor, EditorState};

use super::*;

/// `s` indented two spaces a level, if it is a JSON object or array; `None`
/// otherwise. Re-indents the text instead of re-serializing it, so keys keep
/// their order and numbers their digits.
pub(super) fn pretty_json(s: &str) -> Option<String> {
    let s = s.trim();
    if !(s.starts_with('{') || s.starts_with('[')) || serde_json::from_str::<serde_json::Value>(s).is_err() {
        return None;
    }
    let mut out = String::with_capacity(s.len() * 2);
    let mut depth = 0usize;
    let newline = |out: &mut String, depth: usize| {
        out.push('\n');
        out.extend(std::iter::repeat_n("  ", depth));
    };
    let (mut in_string, mut escaped) = (false, false);
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if in_string {
            out.push(c);
            match c {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                '"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match c {
            '"' => {
                in_string = true;
                out.push(c);
            }
            '{' | '[' => {
                out.push(c);
                while chars.next_if(|c| c.is_whitespace()).is_some() {}
                // `{}` and `[]` stay on one line.
                if let Some(close) = chars.next_if(|&n| n == if c == '{' { '}' } else { ']' }) {
                    out.push(close);
                } else {
                    depth += 1;
                    newline(&mut out, depth);
                }
            }
            '}' | ']' => {
                depth = depth.saturating_sub(1);
                newline(&mut out, depth);
                out.push(c);
            }
            ',' => {
                out.push(c);
                newline(&mut out, depth);
            }
            ':' => out.push_str(": "),
            c if c.is_whitespace() => {}
            c => out.push(c),
        }
    }
    Some(out)
}

impl QueryView {
    /// Shift+Enter in the grid: opens the preview, or closes it.
    pub(super) fn toggle_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.preview.take().is_none() {
            self.preview = Some(cx.new(|cx| EditorState::new(window, cx).language("json").line_number(true)));
            self.update_preview(window, cx);
        }
        cx.notify();
    }

    /// Shows the selected cell in the open preview.
    pub(super) fn update_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = &self.preview else { return };
        let table = self.table.read(cx);
        let TableSelection::Cell(row, place) = table.selection() else { return };
        let Some(col) = table.delegate().columns.at(place) else { return };
        let text = match table.delegate().value(row, col) {
            None => "DEFAULT".to_string(),
            Some(None) => "NULL".to_string(),
            Some(Some(s)) => pretty_json(s).unwrap_or_else(|| s.to_string()),
        };
        editor.update(cx, |e, cx| e.set_value(text, window, cx));
    }

    /// The grid, with the preview beside it while it's open.
    pub(super) fn with_preview(&self, grid: AnyElement) -> AnyElement {
        let Some(editor) = &self.preview else { return grid };
        h_resizable("grid-preview")
            // Clipped: the table is otherwise as wide as its columns and runs under the preview.
            .child(resizable_panel().child(v_flex().size_full().min_w_0().overflow_hidden().child(grid)))
            .child(
                resizable_panel()
                    .size(px(460.))
                    .size_range(px(200.)..px(2000.))
                    // The divider is its only edge, as between the editor and the grid.
                    .child(Editor::new(editor).bordered(false).readonly(true).aria_label("Cell preview").size_full()),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::pretty_json;

    #[test]
    fn indents_objects_and_arrays_keeping_key_order() {
        assert_eq!(
            pretty_json(r#"{"b": 1, "a": [1, {"x": "y"}], "e": {}, "f": []}"#).unwrap(),
            "{\n  \"b\": 1,\n  \"a\": [\n    1,\n    {\n      \"x\": \"y\"\n    }\n  ],\n  \"e\": {},\n  \"f\": []\n}"
        );
    }

    #[test]
    fn leaves_strings_alone() {
        assert_eq!(
            pretty_json(r#"{"k": "a, {b}: \"c\" \\"}"#).unwrap(),
            "{\n  \"k\": \"a, {b}: \\\"c\\\" \\\\\"\n}"
        );
    }

    #[test]
    fn keeps_number_digits() {
        assert_eq!(pretty_json("[12345678901234567890.000]").unwrap(), "[\n  12345678901234567890.000\n]");
    }

    #[test]
    fn only_objects_and_arrays() {
        assert_eq!(pretty_json("42"), None);
        assert_eq!(pretty_json(r#""text""#), None);
        assert_eq!(pretty_json("{not json"), None);
        assert_eq!(pretty_json("plain text"), None);
    }
}
