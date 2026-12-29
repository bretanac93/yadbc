# Using yadbc

See also [connections and safety](connections.md) and [AI agents](agents.md).

## Starting it

Started with no arguments, yadbc opens the saved connections screen. It can also open straight onto a query:

```sh
yadbc pg 'postgres://user:pw@host/db' 'select ...'
yadbc sqlite ./file.db 'select ...'
yadbc synth 1000000 30          # generated rows, for benchmarking the grid
```

Set `YADBC_FPS=1` to show a frame-time overlay.

## The editor

| Keys | Does |
|---|---|
| Ctrl+P | Go to a connection, database, schema, table, view, function, script or past statement |
| Ctrl+Shift+P | Run a command by name |
| Ctrl+Enter | Run the selection, or the statement under the cursor |
| Ctrl+Shift+Enter | Run everything; each statement that returns rows gets its own "Result N" tab |
| Esc | Cancel the running query |
| Ctrl+Shift+E | Explain the selection or the statement under the cursor |
| Ctrl+Shift+F | Format the selection, or all the SQL |
| Ctrl+Space | Autocomplete (it also pops up as you type; Up/Down or Ctrl+P/Ctrl+N move) |
| Ctrl+C in the grid | Copy the selected cell, row or column |
| Shift+Enter in the grid | Inspect the selected row, field by field; again to close |
| Ctrl+F in the grid | Search the result |

On macOS, use Cmd for these, except Ctrl+Space.

**Changing shortcuts.** Settings → Shortcuts lists every command with its key and where it works, including those without one. Search by name, place or key. Click a key and press the new one (Esc cancels), or remove it or reset it to the default. A key that already does something else in the same place, in another command, the editor, the grid or Vim's modes, is flagged. Tooltips and the command list follow once you save.

They're kept in `~/.config/yadbc/settings.toml`, only the ones you changed. An entry that can't be read leaves the default, and App log says which:

```toml
[shortcuts]
RunStatement = "f5"
FormatSql = "secondary-alt-l"   # Cmd on macOS, Ctrl elsewhere
CloseTab = ""                   # no shortcut
```

**Going to things.** Ctrl+P searches every open connection at once, and the saved ones by name; each match shows its connection and database. Letters in order are enough (`oi` finds `order_items`), `audit.events` names a schema, and a second word narrows by place (`orders production`). Functions and the 200 newest statements of each connection's history open in a new tab to review; nothing runs. Ctrl+Shift+P lists the commands that work where you are, with their shortcuts. Esc goes back to where you were typing.

**Running.** A query loads its first 50,000 rows, then waits for Load more or Load all; the rest stays on the server until then. When the database reports where an error is, the spot is underlined and "Go to error" jumps to it.

**Checked as you type.** Once typing pauses, the statement under the cursor is prepared by the database itself (never run, on a connection of its own), and what it finds wrong is underlined: unknown tables and columns, type errors, syntax. DDL, statements with `:name` parameters, and objects the script creates before that statement are left for the run.

**Autocomplete** offers keywords and the loaded tables and columns, the statement's own tables first. It reads the statement with a tree-sitter SQL parser, so after `alias.` it lists that table's columns with their types (and primary key / not null), including for CTEs and `from (select …) s` subqueries. A table without a schema is looked up along the connection's search path. Resting the mouse on a table shows its columns and foreign keys; on a column, its type, nullability, table and what it references.

**Explain** shows the plan as a tree: each step with its own time, a bar for its share of the run, and its rows against the planner's estimate (flagged when 10× off).
- Postgres measures it with `EXPLAIN ANALYZE` and rolls back, so a write leaves nothing behind.
- MySQL measures queries the same way, in a transaction that's rolled back. For an update or delete, which its `EXPLAIN ANALYZE` can't measure, it shows the estimates.
- SQLite shows the plan's steps, without timings.

**Format** lays out the SQL one clause per line; Undo takes it back. Functions and other dollar-quoted bodies are left as written.

**Parameters.** Write `:name` in SQL (`where category = :category`) and an input for each appears above the results when it runs. Values are kept per connection and shared by its tabs; Enter in one reruns. A value goes in as quoted text unless it's a number, `true`/`false`/`null`, already quoted, or an expression in parentheses (`(now() - interval '1 day')`). `::casts`, strings and comments are left alone. History records the SQL with the values filled in.

**Transactions.** Each tab has its own. It starts in auto-commit; Begin, beside the editor's buttons and in the command palette, keeps changes uncommitted until Commit or Roll back, and so does `begin` typed by hand. The tab shows the database's own state (open, failed or lost) and the time since it began. Closing the tab, disconnecting, switching database or closing the window asks first while one is open. If the connection drops, the tab says what became of the transaction and offers Reconnect.

**Vim keys.** The Vim button above the editor turns them on (and is remembered). Normal, insert, visual and visual line modes; counts; `h j k l w b e 0 ^ $ gg G f t`; `d c y` with motions and the `iw aw i" i' i(` text objects; `dd cc yy x D C s S p P J r o O u Ctrl+R`; `.` to repeat; `/ ? n N` search (case-insensitive unless the pattern has a capital). Ctrl shortcuts work in every mode, and Ctrl+Enter in visual mode runs the selection. Not there: named registers, marks, macros, `:` commands.

## Browsing and editing tables

Double-click a table in the sidebar to browse it, 1,000 rows a page. The filter bar takes a `where` condition, clicking a header sorts on the server, and the SQL that runs shows in the editor so you can tweak it. The sort, the column widths you set, and the columns you pin or hide are remembered per table for saved connections.

**Columns.** Point at a column's header and open its menu to pin it, which keeps it in view on the left while the rest scroll, or to hide it. "N hidden", in the status bar, brings hidden columns back, one or all. Reset columns, in the header's menu, undoes pins, hidden columns and widths. This works on any result, and SQL run again keeps it while the columns stay the same. Hiding only changes the grid: copying a row or a range takes the columns shown, in their order, while Export writes every column. A table's layout goes by column name, so a renamed column shows again, unpinned, and the last column shown can't be hidden.

**Following foreign keys.** Related, beside the filter bar, lists the rows the selected row references and the rows that reference it; pick one to open them in the same tab, filtered to that key. A foreign key's values are links, underlined with dashes: click one, or press Alt+Enter on its cell, to open the row it references. Back and Forward (Cmd+[ and Cmd+] on macOS, Alt+Left and Alt+Right elsewhere) return to each table with its filter, sort, page, scroll and selection. Save or discard staged edits first.

**Structure** lists the table's columns (type, null, default, comment), constraints, indexes and triggers. **SQL** shows the statements that create them, to copy or open in a new tab.

**Editing** works on tables with a primary key: double-click a cell to change it (Enter keeps it, Esc drops it), or use Add row, Delete row and Set NULL. Changes stay highlighted until Save, which applies them all in one transaction (within the tab's own, if one is open, to be committed with it), or Discard; closing the tab or leaving the connection waits until then.

**Selecting.** Shift+click or Shift+arrows select a range, copied as tab-separated rows that paste into a spreadsheet (values with tabs, line breaks or quotes are quoted).

**Inspecting a row.** Shift+Enter in the grid opens the selected row beside it, one field under the other, whether or not the grid shows the column. JSON (indented and highlighted) and long text expand, and stay expanded from row to row. NULL, an empty text and a new row's DEFAULT each show as such. It follows the selection, staged edits and new rows. Find field narrows the list by name; Up and Down there change the row, and Esc goes back to the grid. Copy a single value, or the row as JSON: numbers, booleans and JSON columns keep their kind where the type is known, everything else is text, and fields left at their default are omitted. Types come from the schema for a browsed table and from the database for a query; where it doesn't say (an expression in SQLite, your own types in Postgres, the text and blob types in MySQL), none shows.

**Searching a result.** Ctrl+F in the grid (Cmd+F on macOS) finds text in the rows already loaded, whatever its case, without running the query again. (Letters whose lower case takes another length, such as the Kelvin sign and the capital sharp s, match only themselves.) Matching cells are highlighted and counted; Enter goes to the next one, Shift+Enter to the one before, Esc closes the bar. It reads in the background, so you can keep working, and typing something else starts over at once.
- Only loaded rows are searched, and the bar says so when there may be more: a paused or cancelled result, or one page of a table. Rows that load later are added to the matches; a new result starts the search again.
- A cell matches on its whole value, also the part too long to show. Staged edits and new rows match as they're shown, not by the value they replace; rows marked for deletion still match.
- NULL and a new row's DEFAULT are not text and never match: `null` finds only cells holding that word. Hidden columns are left out, and so are masked ones, whose values a match would give away.
- It stops at a million matches and says how many rows that took.

**Exporting.** Export, in the status bar, writes the grid's rows to a file in the background as CSV, JSON, SQL inserts, Markdown or Excel. It never reruns the query. The menu says which rows those are: for a paused result, Load all first to include the rest; for a browsed table, it's the page shown. With cells or rows selected, it also offers just their rows. Every column goes along, and staged edits don't. Cancel export stops it, as closing the tab does. The file appears, or replaces the one it's named after, only once it's complete.

- **CSV**: a header row, RFC 4180 quoting, NULL as an empty field and the empty string as `""`. Values starting like a formula (`=`, `+`, `-`, `@`) are kept as they are, and the status bar counts them, since a spreadsheet may run them.
- **JSON**: an array with one object per row. A repeated column name gets a number (`id`, `id_2`).
- **SQL inserts**: asks for the table, as `table` or `schema.table`, and quotes names and values the way the connection's database does. Names are taken exactly as typed; quote one that holds a dot. It refuses a result with a repeated column name, and stops at a text holding a NUL character. The script assumes the database's default string settings: no `NO_BACKSLASH_ESCAPES` in MySQL, `standard_conforming_strings` on in Postgres.
- **Markdown**: a table to paste in an issue. NULL is in italics.
- **Excel**: text is never a formula, and NULL is an empty cell. Rows past Excel's 1,048,576 continue on another sheet. A value longer than the 32,767 characters a cell holds stops the export and says where it is; use CSV or JSON for those.

JSON and Excel get numbers from the columns that hold nothing else, text otherwise. Numbers that lose digits when read as floating point, such as long ids, stay text, with their whole column.

SQLite and MySQL binary values are loaded only as their size (`<blob 16 bytes>`). SQL inserts refuse them (select `hex(column)` instead); the other formats write the size and the status bar says how many. Postgres `bytea` is exported whole, as `\x…`. Masked values are exported as `••••••`.

**Comparing results.** Compare, in the status bar, shows how two loaded results differ, from any tabs of any open connections, such as the same query on staging and production. Rows are matched by the columns you choose, starting from the primary key when it's known, so their order doesn't matter. Added, removed and changed rows show with the values before and after, and Copy differences copies them to paste in a spreadsheet.
- Only rows already loaded are compared, and it says so when either result has more.
- Rows whose key repeats can't be matched, so they're listed apart. Columns that only one side has, and masked ones, are named and left out.

**Importing CSV.** Import CSV, on a browsed table, reads a CSV file back: the header names the columns, and the rows go in as one transaction (all or none).

**The sidebar** also lists each table's indexes, foreign keys and triggers, and each schema's functions and procedures (not those of extensions). Double-click one to open its definition in a new tab.

## Seeing how tables relate

Show schema diagram, above the sidebar's tables, draws the tables and their foreign keys, each line from a column to the one it references. It opens on the table you're browsing, if any. A large schema starts with its most connected tables: `+7` on a table adds those related to it, and Find a table brings in any other. Tables that a key names but your user can't see are outlined with dashes. Views aren't drawn.

Scroll or drag to move, Ctrl+scroll (Cmd on macOS) or `+` and `-` to zoom, `0` to fit it all. Select a table to read its keys in words, show only what's related to it, or open its rows or definition; a double-click opens the rows. Reset restores the initial tables and zoom. Export saves all that's shown as a PNG or SVG image.

## Comparing schemas

Compare schemas, in the commands (Ctrl+Shift+P), lists what differs between two schemas of the open connections: tables, columns, types, defaults, constraints and indexes. Both have to be the same kind of database. It then writes the SQL that makes the **target** match the **source**.

Select the changes to include. Clear deselects all changes. Reset restores the default selection. Changes that can lose data, such as dropping a column or changing its type, say so, start unticked, and are marked `DESTRUCTIVE` in the script. A renamed table or column shows as one removed and one added: rename it by hand first to keep its data.

Nothing runs from there. Open in editor puts the script in a new tab of the target's connection, to read, change and run. On Postgres and SQLite it's one transaction; MySQL can't undo such changes, so if a step fails the ones before it stay.

Some differences are listed without SQL, to change by hand: views, triggers, partitioned and foreign tables, table options, whatever couldn't be read, and in SQLite most changes to an existing column or constraint. Functions, sequences of their own, comments and permissions aren't compared.

## Tabs, scripts and history

Each query or table opens in its own tab, **with its own connection**, so a slow query in one tab doesn't hold up the others. Ctrl+T opens a tab, Ctrl+W or a middle click closes it, Ctrl+Tab / Ctrl+Shift+Tab switch. Opening a table that's already open switches to its tab.

Each query tab is a scratch file, `~/.local/share/yadbc/scripts/<connection>/Script-N.sql`, saved half a second after you stop typing; there's nothing to save by hand. Reconnecting reopens the scripts that had tabs, and the sidebar's Scripts view lists them to open, rename or delete. Closing a tab keeps its script unless it's empty.

Every statement run from the editor goes into a per-connection **history** (`~/.local/share/yadbc/history.db`, the newest 10,000 per connection). The sidebar's History view lists it with timing and outcome, searches it, and opens an entry in a new tab. Browsing tables isn't recorded.

## Themes

In **Settings → Fonts**, choose a family and size for the interface, SQL editor and results table separately. Preview changes before saving. Choose **Default** to reset an individual setting.

**Text rendering** applies to the whole app. Choose **System default**, **Grayscale** or **Subpixel**. If subpixel rendering is unavailable, GPUI uses grayscale.

The palette button (on the connections screen and in the sidebar) lists System, which follows the desktop's light or dark setting, and the bundled themes: Nord, Nord Light, Catppuccin, Tokyo Night, Gruvbox, Solarized and more. Change theme, in the commands (Ctrl+Shift+P), shows each theme as you move through the list: Enter keeps it, Esc goes back to the one before. The choice is kept in `~/.config/yadbc/settings.toml`.

Theme files in GPUI Kit's JSON format, put in `~/.config/yadbc/themes/`, are added to the list and reload when they change.
