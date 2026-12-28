# Set up a read-only database role

QueryWise has two layers that stop writes:

1. **The database role (this page).** The database itself refuses anything but reads. This is the real permission boundary.
2. **QueryWise safe mode.** QueryWise checks every statement with a SQL parser and asks the database for a read-only session. It is on by default, but its list of blocked functions is best-effort. It is a second layer, not a replacement.

Safe mode can be turned off (`--allow-writes`, or `Ctrl+S` in the TUI). A read-only role keeps working even then, which is why you want one. It also covers the MCP server: an AI agent can only read what the role can read.

The SQL and the checks below were run against real PostgreSQL 16.2 and MySQL 8.4.8 servers and a SQLite file, using a QueryWise build from this repository. The outputs quoted are real. The cloud notes at the end come from the vendors' own documentation (linked); they were not run against live cloud accounts.

Replace `querywise_ro`, `app_owner`, `app` and `public` with your own names. `change-me` is a placeholder: use a long random password. A password typed inside a SQL statement ends up in your shell history and in `psql` or `mysql` history files, and may show in server logs, so clear it from history afterwards or set it another way (for example `\password querywise_ro` in `psql`).

## PostgreSQL

Run this as an admin user (connected to the database you want to expose):

```sql
CREATE ROLE querywise_ro WITH LOGIN PASSWORD 'change-me';

-- Let the role connect, see the schema, and read every table in it.
GRANT CONNECT ON DATABASE app TO querywise_ro;
GRANT USAGE ON SCHEMA public TO querywise_ro;
GRANT SELECT ON ALL TABLES IN SCHEMA public TO querywise_ro;

-- Cover tables created later. Without FOR ROLE this only covers tables
-- created by the role that runs the statement. Your migrations probably run
-- as the app's owner role, not as you, so name that role here.
ALTER DEFAULT PRIVILEGES FOR ROLE app_owner IN SCHEMA public GRANT SELECT ON TABLES TO querywise_ro;

-- Optional, and it affects every role that has no TEMP grant of its own:
-- PUBLIC can create temporary tables by default. Skip it on a shared database.
-- (A read-only transaction already blocks temp tables, so this is the least useful line.)
REVOKE TEMP ON DATABASE app FROM PUBLIC;

-- Extra layer: every session of this role starts read-only.
ALTER ROLE querywise_ro SET default_transaction_read_only = on;
```

`ALTER DEFAULT PRIVILEGES FOR ROLE app_owner` works if you are a superuser or a member of `app_owner` (PostgreSQL's docs say you can change the defaults of roles you are a member of). On managed services (RDS, Cloud SQL, Neon, Supabase) the admin is not a superuser, so run `GRANT app_owner TO your_admin;` first, or run the statement as `app_owner`.

Why `FOR ROLE`: default privileges belong to the role that creates the object. We tested both ways. With `FOR ROLE app_owner`, a table and a view that `app_owner` created after the grant were readable by `querywise_ro` straight away. With the statement run as `postgres` and no `FOR ROLE`, a table later created by `app_owner` gave `ERROR: permission denied for table after2`.

Other schemas need their own `GRANT USAGE ON SCHEMA ...`, `GRANT SELECT ON ALL TABLES IN SCHEMA ...` and `ALTER DEFAULT PRIVILEGES ... IN SCHEMA ...`. Views are covered by the table grants (we read one made by `app_owner`), but a view only works if its owner can read what it selects. Sequences are not covered, and a read-only role does not need them.

`default_transaction_read_only` is a convenience, not a boundary: any session can run `SET default_transaction_read_only = off`. Missing table privileges are what hold against writes to tables (see the check below), with one gap described under "What the role cannot stop".

On PostgreSQL 14 and newer, the built-in `pg_read_all_data` role is a shortcut: it can read every table and view, but you lose per-schema control.

Connect with it:

```bash
querywise -u postgres://querywise_ro:change-me@localhost:5432/app
```

That puts the password on the command line, so use it only for a throwaway local test. For the MCP server, keep the URL in an environment variable:

```bash
QUERYWISE_URL=postgres://querywise_ro:change-me@localhost:5432/app querywise mcp
```

### Check it

With `--allow-writes`, so QueryWise is not the thing stopping you:

```text
$ querywise -u postgres://querywise_ro:change-me@127.0.0.1:5432/app --allow-writes -e "SELECT * FROM orders"
id	note
1	a

1 rows (2 ms)

$ ... --allow-writes -e "INSERT INTO orders VALUES (9,'z')"
Error: error returned from database: cannot execute INSERT in a read-only transaction

$ ... --allow-writes -e "CREATE TABLE x(i int)"
Error: error returned from database: cannot execute CREATE TABLE in a read-only transaction
```

A table that `app_owner` created after the grant was readable at once.

The two settings protect each other. `default_transaction_read_only` is only a default, so a session can switch it off. When we did (`SET default_transaction_read_only = off`), the missing table privileges still stopped us: `ERROR: permission denied for table orders`, and `permission denied for schema public` for `CREATE TABLE`. Without the privileges, the role could write after that `SET`, so keep both.

On PostgreSQL 14 and older, `PUBLIC` can also create tables in the `public` schema, which would let this role write there. If you run an old server, also run `REVOKE CREATE ON SCHEMA public FROM PUBLIC;`. On 15 and newer that is already the default (we tested on 16).

### What the role cannot stop

A role that can only read can still call functions that PUBLIC may execute (the PostgreSQL default). A `SECURITY DEFINER` function that writes runs as its owner, so it can write even for this role, and `SET default_transaction_read_only = off` lets it. List them with `\df+` and run `REVOKE EXECUTE ON FUNCTION ... FROM PUBLIC` on any that should not be callable.

It can also make the server work hard. Tested on PG 16: `SELECT pg_sleep(2)` runs happily. Other things that read-only users can do: huge joins, `generate_series` over millions of rows, and reading any table you granted. Bound the cost on the role too:

```sql
ALTER ROLE querywise_ro SET statement_timeout = '30s';
```

We checked it: with `'500ms'`, `SELECT pg_sleep(2)` ended with `ERROR: canceling statement due to statement timeout`. A user can still lower or raise it for their own session, so treat it as a guard against mistakes, not a hard wall. QueryWise has its own row cap and timeout too (see [Configuration](../README.md#configuration)), but the server may keep working after QueryWise stops waiting.

## MySQL

Run this as an admin user:

```sql
CREATE USER 'querywise_ro'@'localhost' IDENTIFIED BY 'change-me';
GRANT SELECT ON app.* TO 'querywise_ro'@'localhost';
```

A MySQL account is a user plus a host. Use `localhost` if QueryWise runs on the same machine as the server, or the one address or subnet it connects from (for example `'querywise_ro'@'10.0.0.5'`). `'%'` means "from anywhere"; it is acceptable only when the address really changes (a laptop on different networks) and the server is behind a firewall or private network. Grant on `app.*` (one schema), never `*.*`. Do not give `FILE` (reads and writes files on the server host) or `PROCESS` (shows other people's running queries).

```bash
querywise -u mysql://querywise_ro:change-me@localhost:3306/app
```

(Command-line passwords are for a throwaway local test; use `QUERYWISE_URL` with `querywise mcp`.)

```text
mysql> SHOW GRANTS FOR 'querywise_ro'@'localhost';
GRANT USAGE ON *.* TO `querywise_ro`@`localhost`
GRANT SELECT ON `app`.* TO `querywise_ro`@`localhost`
```

### Check it

```text
$ querywise -u mysql://querywise_ro:change-me@127.0.0.1:3306/app --allow-writes -e "SELECT * FROM orders"
id	note
1	a

$ ... --allow-writes -e "INSERT INTO orders VALUES (9,'z')"
Error: ... 1142 (42000): INSERT command denied to user 'querywise_ro'@'localhost' for table 'orders'

$ ... --allow-writes -e "CREATE TABLE x(i int)"
Error: ... 1142 (42000): CREATE command denied to user 'querywise_ro'@'localhost' for table 'x'
```

`UPDATE`, `DROP TABLE` and `SELECT ... INTO OUTFILE` (`ERROR 1227 ... you need (at least one of) the FILE privilege(s)`) are also refused. A table created after the grant was readable straight away, since the grant is on the whole schema. `SELECT * FROM mysql.user` is denied.

Two notes from the test: `SHOW PROCESSLIST` works for this user (it showed only its own session). Heavy reads are still allowed, and this recipe sets no per-user time limit, so rely on QueryWise's timeout.

## SQLite

SQLite has no users, so the file is the boundary. Two options, and you can use both.

Open it read-only in the URL:

```bash
querywise -u "sqlite:./data.db?mode=ro"
```

Tested, with `--allow-writes` on:

```text
$ querywise -u "sqlite:./d.db?mode=ro" --allow-writes -e "SELECT * FROM orders"
id	note
1	a

$ ... -e "INSERT INTO orders VALUES (2,'b')"
Caused by:
    (code: 8) attempt to write a readonly database

$ ... -e "CREATE TABLE t(i int)"
Caused by:
    (code: 8) attempt to write a readonly database
```

Or take away write permission with the operating system. QueryWise runs as your own OS user, so it can write whatever you can: make the file read-only for you (`chmod 444 data.db`), or point QueryWise at a copy. A copy goes stale as the original changes, so refresh it. If the database uses WAL mode, a copy needs the `-wal` and `-shm` files next to it too, or you will miss recent writes. We did not test WAL copies. `querywise -f data.db --allow-writes` on a `chmod 444` file also ended with `(code: 8) attempt to write a readonly database`.

`-f ./data.db` is the same as `-u sqlite:./data.db`, so use `-u` when you want `?mode=ro`.

For the MCP server, use the URL form. `--file` cannot take `?mode=ro`:

```bash
querywise mcp --url "sqlite:/abs/path/data.db?mode=ro"
```

## Cloud databases

The same recipes work on managed databases. What changes is which account you start from and how you connect. QueryWise connects with a normal URL (host, user, password), over TLS when the server asks for it. That matters below.

The admin or "master" account these services give you is not a read-only account. Create the read-only role with the SQL above, and give QueryWise only that one. On PostgreSQL services the admin is not a superuser, so see the `GRANT app_owner TO your_admin;` note in the PostgreSQL section.

### AWS RDS and Aurora

- The master user is powerful. For RDS PostgreSQL it is a member of `rds_superuser` and can create roles and databases and extensions; for RDS MySQL it holds `SELECT, INSERT, UPDATE, DELETE, CREATE, DROP, ...` plus `PROCESS`, `CREATE USER`, `REPLICATION SLAVE` and more. AWS itself says not to use it in applications. [Master user account privileges](https://docs.aws.amazon.com/AmazonRDS/latest/UserGuide/UsingWithRDS.MasterAccounts.html)
- Connect as the master user once, run the PostgreSQL or MySQL recipe above, and hand QueryWise the new role. The SQL is plain PostgreSQL and MySQL; RDS needs no special version of it.
- **IAM database authentication is not supported yet.** AWS signs a short-lived token (15 minutes) that you use as the password, and it needs SSL, plus a user created with `GRANT rds_iam TO ...` (PostgreSQL) or `IDENTIFIED WITH AWSAuthenticationPlugin AS 'RDS'` (MySQL). QueryWise has no code to request or refresh that token (it only reads the URL you give it), so a token pasted into `-u` would stop working after 15 minutes. Use a password role for now. [IAM database authentication](https://docs.aws.amazon.com/AmazonRDS/latest/UserGuide/UsingWithRDS.IAMDBAuth.html), [creating an IAM account](https://docs.aws.amazon.com/AmazonRDS/latest/UserGuide/UsingWithRDS.IAMDBAuth.DBAccounts.html)
- Aurora PostgreSQL and Aurora MySQL speak the PostgreSQL and MySQL protocols, so the same SQL should apply. We did not check Aurora's own docs for this page, so test it.

### Google Cloud SQL

- PostgreSQL: the `postgres` user and any user you create in the console or with `gcloud` are members of `cloudsqlsuperuser` (a limited superuser role with `CREATEROLE`, `CREATEDB`, `LOGIN`). A user made with `CREATE ROLE` in `psql` is a plain role, so the recipe above gives it only what you grant. [PostgreSQL users](https://docs.cloud.google.com/sql/docs/postgres/users)
- MySQL: the default `'root'@'%'` has "all database privileges except for SUPER and FILE". A user created with the `mysql` client gets nothing until you `GRANT`, so the recipe above works as written. [MySQL users](https://docs.cloud.google.com/sql/docs/mysql/users)
- A user created through the Cloud SQL console or API as a built-in user gets `cloudsqlsuperuser` automatically (it is not read-only). Create the QueryWise user from SQL, or check what it holds, then run the grants above.
- Cloud SQL IAM database authentication is not supported by QueryWise yet, for the same reason as RDS: no token handling.

### Neon

- The default role (`neondb_owner`) and any role made in the Console or API are in `neon_superuser` (in newer projects it has `CREATEDB`, `CREATEROLE`, `BYPASSRLS`, `REPLICATION`). A role made with SQL gets only basic `public` schema privileges and starts with no table access. That is the one you want. [Neon roles](https://neon.com/docs/manage/roles)
- Neon's docs show the same PostgreSQL recipe: `CREATE ROLE ... WITH LOGIN PASSWORD`, `GRANT CONNECT`, `USAGE`, `SELECT ON ALL TABLES`, and `ALTER DEFAULT PRIVILEGES`. Neon also requires a strong password, and the CLI can do it for one database: `neon roles create --name ... --access read_only`. The SQL route is the one that matches this page.
- On Neon, if the role is made by an admin that is not `app_owner`, run `GRANT app_owner TO your_admin;` before the default-privileges line.
- Creating a role needs a read-write compute on the branch.

### Supabase

- You connect as `postgres` by default. It has admin rights (it can create roles and bypass Row Level Security) but is not a superuser. [Roles](https://supabase.com/docs/guides/database/postgres/roles)
- `CREATE ROLE "querywise_ro" WITH LOGIN PASSWORD '...'` and the PostgreSQL recipe above work for custom roles. Supabase's docs show `CREATE ROLE` for custom roles; the table grants are plain PostgreSQL. Note that a role you create is subject to Row Level Security on tables that have it, so it may see fewer rows than `postgres` does, which is usually what you want here.
- The username changes by connection type. Direct (`db.<ref>.supabase.co:5432`) uses the plain role name. The shared pooler (`aws-<n>-<region>.pooler.supabase.com`, port 5432 session mode or 6543 transaction mode) wants `<role>.<project-ref>`, for example `querywise_ro.abcdefgh`. The direct host is IPv6 by default, so use the pooler on an IPv4-only network. Copy the exact pooler host from the Dashboard's Connect dialog. [Connecting to Postgres](https://supabase.com/docs/guides/database/connecting-to-postgres)

### PlanetScale (Vitess, MySQL)

- PlanetScale has no SQL `GRANT` for you. The role is chosen when you create the password, in the database settings page: **Read-only**, **Write-only**, **Read/Write** or **Admin**. Pick **Read-only** for QueryWise. The role cannot be changed after the password is created, and passwords made from the Connect button default to Admin. [Password roles](https://planetscale.com/docs/vitess/security/password-roles.md)
- Read-only there means it can read rows. It is a PlanetScale permission, not a MySQL `GRANT`, so you cannot add or remove single tables.
- Passwords also have a connection type (`Primary`, `Replica`, `Read-only region`). A `Replica` password sends queries to replicas; that is about where reads go, and is separate from the role. [Connection strings](https://planetscale.com/docs/vitess/security/connection-strings)

## What to do next

- Point QueryWise at the new role and run a write on purpose, with `--allow-writes`. It must fail with a permission error. That is the proof the first layer works.
- To connect an AI client with this role, see [Connecting QueryWise to your AI client](mcp-clients.md).
- For columns the role can read but an AI should not see, see [Masking sensitive columns](../README.md#masking-sensitive-columns).
- Found something here that is wrong for your setup? Open an issue.
