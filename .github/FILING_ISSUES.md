# Filing yadbc issues

1. Search [existing issues](https://github.com/bretanac93/yadbc/issues)
   for the same problem. If an open issue already covers it, return its link
   and explain what matches.
2. Read the [bug report](ISSUE_TEMPLATE/bug_report.yml) for unexpected
   behavior or the [feature request](ISSUE_TEMPLATE/feature_request.yml)
   for a new capability or improvement.
3. Use a short title describing the symptom or requested outcome. For each
   input or textarea, use its `attributes.label` verbatim as a `###` heading,
   in form order. Put the answer below it. Skip unanswered optional fields.
4. Start with what the reporter described. Ask for any missing required
   details in one message. Never guess versions or claim you reproduced
   a bug unless you did.

For bugs, number the steps, separate actual and expected behavior, and include
the affected yadbc version and OS. Include the database engine and version
when relevant. A small schema and query using synthetic data can help.

For features, describe the task, what gets in the way and the desired result.
Include a workaround if the reporter has one.

Remove credentials, connection strings and private data from the entire
report, including SQL, logs and screenshots.

If asked for a draft, return the draft. If asked to file, create the issue in
`bretanac93/yadbc` using the form's `labels` when permitted. When using
`gh issue create`, pass `--repo bretanac93/yadbc` and `--body-file` to preserve
Markdown. Verify the posted issue and return its URL.
