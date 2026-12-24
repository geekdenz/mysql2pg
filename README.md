# mysql2pg-middleware

Run MySQL/MariaDB applications on PostgreSQL without changing them. The middleware
speaks the MySQL wire protocol to the application, translates each statement to
PostgreSQL's dialect, and runs it on PostgreSQL. There is also an HTTP API.

```text
application ── MySQL protocol ──> middleware ── PostgreSQL protocol ──> PostgreSQL
```

1. SQL is parsed with the MySQL dialect and rewritten as a syntax tree.
2. What needs run-time support calls functions the middleware installs in PostgreSQL.
3. What depends on the schema (column types, which key a duplicate violates) is
   repaired from PostgreSQL's own error and catalog, and the statement retried.

It is a compatibility layer, not a complete MySQL. [Known limitations](#known-limitations)
lists what to check before relying on it.

## What works

- **Protocol**: text queries and prepared statements with bound `?` parameters.
  Numeric columns are announced with numeric types; dates, decimals and binary
  columns are announced as strings.
- **Queries**: joins, subqueries, relaxed `GROUP BY`, `LIMIT offset, count`,
  MySQL's functions, and its integer truth values.
- **Writes**: `AUTO_INCREMENT` and `LAST_INSERT_ID()`, `INSERT IGNORE`, `REPLACE`,
  `ON DUPLICATE KEY UPDATE`, transactions and savepoints.
- **DDL**: `CREATE TABLE` including inline `KEY`/`INDEX`, foreign keys, `ENUM`,
  `JSON` and unsigned types; common forms of `ALTER TABLE`.
- **Metadata**: `SHOW` and `DESCRIBE` statements, and `information_schema`.

[docs/compatibility.md](docs/compatibility.md) has the type mapping and the details.

## Quick start

```bash
cp .env.example .env
docker compose up --build -d
mysql -h 127.0.0.1 -P 3306 -u anyuser -e "SELECT 1"
curl http://localhost:8080/health
```

The MySQL frontend listens on port 3306 and the HTTP API on 8080. If 3306 is taken
by a local MySQL server, set `MYSQL_FRONTEND_PORT=3307` in `.env`.

A MySQL database becomes a PostgreSQL schema.

Applications gate features on the server version. The default is a MariaDB one; set
`MW_MYSQL_SERVER_VERSION` (for example `8.0.35`) for applications that insist on MySQL.

## Applications

| application | client | status |
| --- | --- | --- |
| [Matomo](docs/matomo.md) | PHP, PDO | tracking and report archiving |
| [SilverStripe](examples/silverstripe/README.md) 4.13 and 5 | PHP, PDO and mysqli | schema build and ORM; see its README for limits |
| [BookStack](examples/bookstack/README.md) | PHP, Laravel | migrations and query builder |
| [Ghost](examples/ghost/README.md) 5 | Node, Knex and mysql2 | migrations, admin API, publishing |
| [WordPress](examples/wordpress/README.md) 6 | PHP, mysqli | installation, content, admin; without plugins |

## Releases

Create a release from a clean checkout with:

```bash
scripts/release.sh
```

The script asks for the next `MAJOR.MINOR.PATCH` version, updates package metadata, runs `cargo check`, creates a release commit and annotated `vX.Y.Z` tag, then pushes the current branch and tag. The tag workflow publishes Linux `.deb`, `.rpm`, and Arch `.pkg.tar.zst` packages plus a Windows `.msi` installer to the GitHub release.

## Tests

| command | needs | covers |
| --- | --- | --- |
| `cargo test --locked` | nothing | translation and unit tests |
| `scripts/sandbox-cargo.sh test --locked` | Docker | the same, in a container without network or access to your files |
| `tests/generic-app-smoke.sh` | running stack | a plain schema over the MySQL protocol |
| `scripts/run-integration-tests.sh` | running stack | live wire-protocol tests |
| `scripts/run-mariadb-suite.sh` | running stack, `mariadb-test` | recorded results, see [docs/mariadb-test-suite.md](docs/mariadb-test-suite.md) |
| `scripts/mysql-differential.py` | running stack, a real MariaDB, MariaDB's `mysql-test` files | replays MariaDB's own tests against both servers and compares the answers |
| `examples/*/smoke.sh` | Docker | one real application each |

Third-party applications run third-party code. To give the examples no access to the
internet or to your machine, add `docker-compose.isolated.yml`; it explains how.

Run the Matomo browser suite against an already installed Matomo instance with:

```bash
MATOMO_E2E_URL=http://127.0.0.1:8081 \
MATOMO_E2E_USERNAME=root \
MATOMO_E2E_PASSWORD='ChangeMe123!' \
scripts/run-matomo-e2e.sh
```

The Playwright suite verifies administrator UI access and sends a real browser tracking request to `matomo.php`. GitHub Actions exposes the same suite as a manual workflow because installation state and URL are environment-specific; configure the administrator password as the `MATOMO_E2E_PASSWORD` repository secret.

## Known limitations

- **Authentication is permissive.** Any user and password are accepted, so do not
  expose the MySQL port to an untrusted network.
- `=` compares strings case-sensitively, where MySQL's default collations do not.
  `LIKE` ignores case, as in MySQL.
- `NULL`s sort last in ascending order; MySQL sorts them first.
- Stored procedures, triggers and events written in MySQL's language are not translated.
- `CREATE USER`, `LOAD DATA LOCAL`, TLS, geometry types and `SPATIAL` indexes are missing.
- `BIGINT UNSIGNED` holds values up to 9223372036854775807, `TIME` up to 24 hours, and
  text no NUL bytes.
- `UPDATE` reports the rows it matched, not those it changed.
- `SHOW CREATE` supports `TABLE` and `VIEW`, and `SHOW ... WHERE` is not implemented
  for every statement.

## Deployment

To deploy Matomo and the middleware, set `DEPLOY_HOST` in `.env` (see
`.env.example`) and run `./deploy.sh`. See [remote deployment](docs/deployment.md) for SSH access,
persistent settings, first installation and backup behavior.

To back up and reset an incomplete Matomo installation, run `./reset-matomo.sh`.

### Run Matomo against the middleware

The compose file includes an optional `matomo` service using the official Matomo Docker image. It defaults to `matomo:5.10.1-apache`.

The service is behind the `matomo` Compose profile, so a plain `docker compose up -d` starts only the middleware and PostgreSQL. Start Matomo explicitly with:

```bash
docker compose --profile matomo up -d matomo
```

To rebuild the middleware and start the whole Matomo stack:

```bash
docker compose --profile matomo up --build -d
```

To force the Matomo container to be recreated with the currently configured image tag:

```bash
docker compose --profile matomo up -d --pull always --force-recreate matomo
```

Then open:

```text
http://127.0.0.1:8081
```

If `MATOMO_PORT` is set in `.env`, use that port instead.

The Matomo app/config volume defaults to `mysql2pg-middleware_matomo_manual_install_data`:

```env
MATOMO_DATA_VOLUME=mysql2pg-middleware_matomo_manual_install_data
```

This intentionally avoids reusing older Matomo app/config volumes that can contain a generated `config.ini.php` pointing at a database where the required tables do not exist. That stale state shows up as errors such as `relation "matomo_changes" does not exist`.

The Matomo container does not set `MATOMO_DATABASE_*` environment variables. Configure the database manually in the installer. To test the middleware's MySQL-compatible frontend, use:

- host: `middleware`
- adapter: `PDO\MYSQL`
- database type: `MariaDB`
- database: `app`
- username: `anyuser`
- password: `matomo`

The real storage remains PostgreSQL behind the middleware.

If Matomo is not visible, first check whether the profile-gated service is running:

```bash
docker compose --profile matomo ps -a
docker compose --profile matomo logs --tail=120 matomo
```

`Exited (0)` with an Apache `caught SIGWINCH, shutting down gracefully` log line means the container was stopped cleanly; it is not a startup crash. Matomo application errors such as missing `matomo_user` or `matomo_changes` tables are separate install/database-state issues after Apache has started.

If you see `relation "matomo_changes" does not exist`, recreate Matomo with the clean app/config volume:

```bash
docker compose --profile matomo up -d --force-recreate matomo
```

To inspect the old stale volume instead of using the clean default, set:

```env
MATOMO_DATA_VOLUME=mysql2pg-middleware_matomo_data
```

### Load the compatibility fixture

The repository includes a broader integration fixture:

```bash
mariadb -h 127.0.0.1 -P 3306 -u anyuser < compatibility-suite.sql
```

That fixture exercises:

- translated `CREATE TABLE`
- foreign keys and composite uniqueness
- `JSON`
- `ENUM`
- joins and aggregates
- metadata commands such as `SHOW TABLES`, `DESC`, `SHOW CREATE TABLE`, and `SHOW VIEWS`
