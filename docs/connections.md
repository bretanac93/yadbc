# Connections and safety

Saved connections live in `~/.config/yadbc/connections.toml`. Passwords live only in the OS keyring (Secret Service on Linux), never in that file.

**Paste URL** beside **Add connection** fills a new, editable connection from the clipboard. Review the fields, then choose **Test**, **Save** or **Connect**. Examples:

- `postgresql://alice@localhost:5432/shop?sslmode=require` (`postgres://` also works)
- `mysql://alice@localhost/shop?ssl-mode=REQUIRED`
- `sqlite:///tmp/shop.db?mode=ro` or `sqlite://shop.db` for a relative path

Percent-encode special characters in credentials, such as `%40` for `@`. Unsupported URL options stop the import.

## Importing from DBeaver or TablePlus

**Import**, below **Add connection**, lists the connections DBeaver and TablePlus saved on this computer. Tick the ones you want; nothing is written until you choose **Import**, and the other app's files are never changed. **Choose file…** reads a file from elsewhere: DBeaver's `data-sources.json` (in a project's `.dbeaver` folder), or TablePlus's `Connections.plist` (`connections.json` on Linux) with its groups file beside it. TablePlus's encrypted exports and DBeaver's project exports can't be read.

- PostgreSQL, MySQL and SQLite connections come over with their SSH tunnel, TLS files, folder (as a group), color and DBeaver's read-only setting. The rest are listed with the reason they can't be imported, and settings to check are noted under each connection. MariaDB is used as MySQL, and isn't tested.
- **Passwords aren't imported**, nor the user when DBeaver keeps it with the password. The connection shows "needs sign-in", and asks for them the first time you open it.
- A connection that goes to the same place as a saved one is marked "already saved" and left unticked, so importing again adds only what's missing. Saved connections are never changed.
- TLS is never set lower than it was. TablePlus's setting can't always be told, and is then set to Require.

## Signing in

- **Password**, kept in the OS keyring. On PostgreSQL, if it's left empty it's looked up in `~/.pgpass` (or `$PGPASSFILE`) as libpq does; the file is ignored if others can read it.
- **A command's output**, run at every connect (new tabs too, since tokens expire), with nothing stored. Use it for cloud IAM or a password manager:
  - AWS RDS: `aws rds generate-db-auth-token --hostname … --port 5432 --username …`
  - Cloud SQL: `gcloud sql generate-login-token`
  - Azure: `az account get-access-token --resource-type oss-rdbms --query accessToken -o tsv`
  - `op read …`, `pass show …`

  Cloud tokens need TLS set to Require.
- **Client certificate** (`sslcert`/`sslkey`): PEM files with an unencrypted key, for servers that require one (`cert` or `clientcert=verify-full` in Postgres' `pg_hba.conf`). It can be combined with either of the above.
- Kerberos/GSSAPI isn't supported: the Postgres driver (tokio-postgres) doesn't implement it.

MySQL defaults to port 3306 and user `root`.

## TLS

Server certificates are always checked against the system's trusted CAs. A connection can instead trust a certificate file (a private CA, or the server's own self-signed certificate), or skip the check (insecure).

On MySQL the certificate must also name the host. The certificates MySQL generates for itself name none, so a server using them connects only with the check turned off.

## SSH tunnels

PostgreSQL and MySQL connections can go through SSH (Connection: Through SSH). Host and port are then as the SSH server sees the database, often `localhost`.

- Login tries the key file if one is set, otherwise the SSH agent and `~/.ssh/id_*`, then the password. A passphrase or password is kept in the keyring.
- The server's key is checked against `~/.ssh/known_hosts`. An unknown server is refused with its key's fingerprint and a "Trust this host key" button that adds it (like answering yes to `ssh`). A changed key is always refused.
- Every connection the session opens, cancel requests included, goes through the tunnel.

## Several databases on one server

On PostgreSQL, a **Database** picker next to the connection's name lists the server's other databases you may connect to. Picking one reopens the workspace on it with the same credentials, TLS and tunnel (and read-only, if set). Tabs, scripts and history stay with the saved connection, and table layouts are kept per database.

MySQL has no picker: the server's databases are the sidebar's schemas, the connected one first.

## Production safety

- **Color**: draws a strip across the top of the connection's tabs (and a dot in the list), so production stands out.
- **Read-only**: the database itself refuses writes. Postgres starts every transaction read-only (`default_transaction_read_only`), MySQL sessions are set `transaction read only`, SQLite files open read-only, and tables can't be edited. New tabs inherit it.
- On every connection, an `update` or `delete` without `where` waits for "Run anyway".
- **Confirm → All writes and schema changes** shows the connection, the database and the exact SQL before a run, a grid save or an Explain that writes, and waits for you to confirm it. A CSV import shows the file, how many rows and statements it has, and where its SQL starts. Anything that isn't certain to only read counts as a write, such as calling a function that isn't the database's own. The SQL can't show everything: a view, an operator or your own overload of a built-in function may still write. Read-only connections don't ask.
- **Time limit (seconds)** stops a run, save, import or Explain that has waited that long for the database; there's no limit by default. Reading a paused result doesn't count, and the Commit button and the commit of a save are never stopped; a `commit` typed by hand is. yadbc then says what became of the transaction and how to go on. If the database doesn't stop within 30 more seconds, its connection is closed and the tab offers to reconnect. Postgres may keep a statement's locks until that statement ends, because it doesn't notice the closed connection sooner. On a very slow network, a cancel that arrives more than 5 seconds late can stop the next query on that connection instead.
- **Cancel** works the same way with or without a time limit: a database that hasn't answered 30 seconds later has its connection closed, and an open transaction is lost with it. Without a limit, MySQL is asked first, and gets the time it needs if it's still undoing the run.
- The **Confirm** setting and the time limit are for what runs in the app, including the agent SQL you approve there. AI agents with **Read and write** access aren't asked and have no timeout: give them less under **AI agents**, next to those settings.
- **Masking**: hides the values of sensitive columns, see below.

## Masked columns

List a connection's sensitive columns under **Masking**, separated by commas: `public.users.email`, `users.phone` (any schema) or `ssn` (any table). On MySQL the schema is the database; on SQLite, `main`. Quote names holding a dot, comma or space. Changes apply the next time you connect, and from an agent's next call.

Their values show as `••••••` in the grid, row inspector, copies, exports and `run_query` over MCP, which also lists them as `masked`. NULL still shows as NULL. Masked cells can't be edited, foreign keys on them can't be followed, and SQL holding `••••••` is refused, whether typed, bound as a parameter, imported, saved or sent by an agent. Rows are still saved by their real primary key, masked or not. **Preview SQL** hides masked values too, and can't be copied when it does; Save runs the real statements. So do the questions before a save or an import.

In a query's results the database says which table column each one shows, so an alias doesn't unmask it. Where it can't say, too much is masked rather than too little:

- A computed column (`lower(email)`, `row_to_json(users)`, a `union`) is masked if the SQL names a masked column, or a table or view that has one, even `count(*)` from that table. So is every computed column of an `execute`, `fetch` or `call`.
- This also goes for every column of several PostgreSQL statements run at once, and of MySQL queries with a nested `select`. Run one statement at a time to see the rest.
- A view's column is masked if it shows or is computed from a masked one, or has a rule of its own. On SQLite, a rule on a view's column masks the table's column under it too.
- The tables are read when you connect, and again after SQL that changes them. Until that's possible, such as inside a PostgreSQL transaction that changed them, every column is masked. So is every column if they can't be read at all, or after `set role` or `set session authorization` on PostgreSQL: reconnect to lift it.
- System columns where PostgreSQL and MySQL copy values are masked for every table: the planner's samples (`pg_stats`, `information_schema.column_statistics`) and the SQL that ran (`pg_stat_activity`, `processlist`, `performance_schema`).
- While a SQLite session has another file attached, computed columns are masked, and so are the attached file's own.
- Once a MySQL session may have a temporary table (`create temporary table`, `call`, `execute`), its computed columns stay masked, and so do the temporary table's own, until you reconnect.

Masking keeps values off the screen and out of shared output. It isn't access control:

- Anyone who writes SQL can still filter, sort or join by a masked column, and so learn about its values.
- A rule covers a whole column, not a key inside it: an address kept in another column's JSON shows unless that column is masked too.
- A function that returns a masked column under another name gives it away. So does a table, temporary or not, it was copied to under another name, or a partition queried by its own name.
- A column renamed by another client, or by a function you call, keeps its old rule until you reconnect.
- Database error messages, and SQL you type or an agent proposes (kept in the editor, history and `proposals.db`), are shown as they are. The activity log leaves out both the messages and text values in SQL.
- To keep data from someone, or from an agent, connect as a role that can't read it.
