# AI agents

`yadbc mcp` (or `yadbc-mcp`) lets an AI assistant use the connections saved in the app, over MCP (stdio), with the same saved passwords, password commands and SSH tunnels. Tools: `list_connections`, `list_tables`, `run_query` (JSON rows, 100 by default, `max_rows` up to 5,000) and `add_to_scratchpad`, which proposes SQL for you to review. It starts the app if it's closed.

**Settings → AI agents** sets up Claude Code, Claude Desktop, Cursor, Codex and opencode with one click (or copies the setup to add by hand), shows when each last used yadbc and what it did, and chooses what agents may run:

- **Scratchpad only** sends all SQL to you for review. Nothing runs or is approved by itself.
- **Read only** (default) lets agents run reads and propose writes. On Postgres and MySQL a read is one statement in a read-only transaction that is always rolled back; SQLite files are opened read-only. A function that opens its own connection (`dblink`) could still write, so for a hard guarantee, connect as a read-only role.
- **Read and write** allows immediate writes and schema changes. Use only with disposable databases.

Save applies SQL access to all clients. Client setup and removal take effect immediately.

A connection can have its own access, under **Safety** in its settings: one of the three above, or **Disabled**, which hides it from agents entirely. That way agents can write to a local database, read staging and never reach production, with all three open. A connection's own access replaces the global setting, whether it allows more or less; **Same as Settings** follows it. Either way, agents can't write on a read-only connection. Changes apply from the agent's next call.

## Reviewing proposals

SQL an agent proposes waits under **Review proposals**, at the top right, or **Review agent proposals** in the commands (Ctrl+Shift+P). Each shows who sent it, the connection and database it's for, and the exact SQL.

- **Approve and run** runs that SQL, as shown, in a new tab of its connection, once. A second approval does nothing, in another window or after a restart too. It asks first whenever your own SQL would: before an `update` or `delete` with no `where`, or before every write if the connection is set to. Confirming runs the SQL you approved, even if you edited the tab meanwhile; canceling, or running something else there, uses the approval up without running it. The connection's timeout applies too.
- **Open in editor** puts it in a new tab without running it, or in the connection's latest script when it isn't open. From then on it's your own SQL, so it can't be approved any more.
- **Decline** keeps it in the list, marked declined.

An approval is you running the SQL, so it works at any access except **Disabled**. Right before sending the SQL, also after such a question, yadbc reads the connection and its access again. It refuses if agents were disabled there, or if the connection was deleted, edited since (apart from its name, color, group and agent access), isn't open, or is on another database. If the tab can't connect, nothing is used up: approve it again. If yadbc closes or the connection drops before the result comes, the proposal says its result is unknown and can't run again. If the SQL leaves its transaction open, the proposal says it only counts once you commit it. If you cancel once it's running, some of it may have taken effect, and the proposal says so. SQL with `:name` parameters or invisible characters can't be approved, only opened in the editor. If a proposal's SQL changes while you look at it, it's shown again and an approval of the old text runs nothing.

A proposal can hold up to 100,000 bytes of SQL, and 50 can wait at once. Past that, the agent is told to split the SQL or to ask you to review the ones waiting.

## Activity log

**Settings → AI agents → Activity** lists every call and decision with its time, client, connection, database and outcome, and filters by client, connection, tool and outcome. Clients name themselves, and yadbc doesn't verify the name.

The log leaves out text values and comments in SQL. Of a database error it keeps only the code, such as `Database error 42P01.` A statement that sets a password is logged as its first two words, such as `alter role …`. Numbers, and table and column names, stay. Proposals keep their full SQL, and the full error if one failed, in `proposals.db`, in yadbc's data folder, and what you run also goes in your query history. On macOS and Linux, only your user can read `proposals.db`, the proposals on their way to the app, and the log.

By hand, with Claude Code:

```sh
claude mcp add --scope user yadbc -- "$(command -v yadbc)" mcp
```
