//! Whether an as-you-type check's error gets underlined, decided apart from the UI.

use yadbc_core::check::CheckError;

/// Where to underline `error`, found checking `sql`, which started at byte
/// `start` of the editor; `text` is the editor's text now. None leaves it be.
pub(super) fn underline_at(text: &str, start: usize, sql: &str, error: &CheckError) -> Option<usize> {
    // Typing went on: the result is about text that's gone.
    if text.get(start..start + sql.len()) != Some(sql) {
        return None;
    }
    // Probably made by an earlier statement that hasn't run yet.
    if error.missing && text.to_lowercase().contains("create ") {
        return None;
    }
    Some(start + error.at.unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn error(at: Option<usize>, missing: bool) -> CheckError {
        CheckError { message: "x".into(), at, missing }
    }

    #[test]
    fn underlines_only_what_still_applies() {
        let text = "select 1;\nselect nope from t";
        let (start, sql) = (10, "select nope from t");
        assert_eq!(underline_at(text, start, sql, &error(Some(7), true)), Some(17));
        assert_eq!(underline_at(text, start, sql, &error(None, false)), Some(10), "no offset: the statement's start");
        assert_eq!(underline_at("select 1;\nselect nop", start, sql, &error(Some(7), false)), None, "typed since");
        assert_eq!(underline_at(text, 40, sql, &error(Some(7), false)), None, "out of range");
        let script = "CREATE TABLE t (x int);\nselect nope from t";
        assert_eq!(underline_at(script, 24, sql, &error(Some(7), true)), None, "the script makes it");
        assert_eq!(underline_at(script, 24, sql, &error(Some(7), false)), Some(31), "a syntax error still shows");
    }
}
