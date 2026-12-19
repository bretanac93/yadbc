---
name: ui
description: Design, implement, or review yadbc's native GPUI interface. Use for workspace layout, editor and grid interactions, settings, dialogs, UI copy, keyboard access, themes, and visual verification. Skip backend-only changes.
---

# UI in yadbc

Give the space to SQL and data. A frequent user should recognize the
current connection, see what is happening and know what the next action
will do. Keep the interface quiet until something needs attention.

## Decide what belongs on screen

Start with the task. For example, “compare a result with the query that
produced it.” Trace the shortest path with the keyboard and the mouse.
Find where the user loses context, has to guess, or repeats work. Fix
that point first. For a review, describe the concrete friction and a way
to reproduce it. Keep review-only requests read-only.

Use these questions to decide whether to add a label, control or panel.

1. **Can the existing control do it?** Reuse the nearest GPUI Kit pattern.
   One Run button becomes Cancel while a query runs.
2. **Does it change a decision right now?** Keep the connection, read-only
   state, pending edits and consequences of writes visible. Put secondary
   detail such as memory use in a tooltip or an existing detail view.
3. **What owns the action?** Place it beside the thing it changes. Keep
   query actions attached to the editor even when results collapse.
4. **Can it disappear safely?** Hide an empty results pane until needed.
   Keep a temporarily unavailable action in place when hiding it would
   shift the next click. Preserve space for focus rings and useful targets.

## Make the wording carry the design

- Use sentence case and familiar verbs. Prefer “Copy SQL”, “Discard” and
  “Retry” over generic confirmations. Delete sentences that repeat a heading.
- Name choices by their effect. “Scratchpad only”, “Read only” and “Read and
  write” let people compare permissions without opening a menu. “Off” made
  the most permissive option sound like it disabled access.
- Show a short warning where risk changes. Keep the consequence visible
  before commitment. A tooltip can explain a shortcut or show a full path.
  It cannot be the only warning.
- Distinguish immediate actions from drafts. Show Save and Discard only
  while dirty. A failed save keeps the draft and a path to retry. Give
  local feedback for small actions, such as a checkmark after copying.

## Keep the desktop layout coherent

- Follow [the workspace](../../../crates/app/src/workspace.rs) for connection
  controls in the sidebar and underlined tabs above the editor. Prefer
  alignment, spacing and one divider between regions. Skip decorative cards,
  repeated badges, oversized headers and explanatory banners.
- Follow [the query view](../../../crates/app/src/query_view/render.rs) for
  compact rows and a short status line such as “10 rows · 4 ms”. Use the
  theme's monospace font for SQL, values and logs. Use the UI font for controls.
- Let long names yield space before actions do. Use `min_w_0()` or
  `min_h_0()` on shrinking flex children. Keep truncated values accessible.
  Choose semantic theme colors and pair color cues with text or shape.
- Preserve focus, selection, scroll position and shortcuts. Restore focus
  on dismissal. Escape should handle the innermost active operation first.
  Give icon buttons an accessible name and a tooltip. Prefer native controls
  with built-in keyboard behavior.
- Follow [Settings](../../../crates/app/src/settings_view.rs) for live output.
  Append chronologically, follow the tail only at the bottom, and leave the
  reader's place alone when new data arrives. Keep I/O off the render path.

## Check the interaction

For implementation work, follow [AGENTS.md](../../../AGENTS.md) for the
headless display, scratch directories, driver and workspace checks. Use
synthetic data. Compare the same task before and after the change.

- Check a narrow and a normal window in light and dark themes. Stress long
  names, muted text, selected rows, focus and disabled controls.
- Inspect driver bounds for clipping and overlap. For example, send
  `click label:Settings`, `click label:"AI agents"`, then
  `find label:"Read only"`. Check the selected state and bounds. Use
  `.test_support()` for custom elements the driver cannot observe.
- Exercise the affected transitions, including cancellation or failure
  where applicable. For a live log, append while scrolled up, then return
  to the bottom. For a form, fail Save, retry, and reopen to check persistence.

Report the visible change and what you verified. Identify any untested
platforms or states. Keep implementation details out of the interface.
