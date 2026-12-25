# Ghost on PostgreSQL, through the middleware

Ghost is the first **non-PHP** proof here: Node, Knex, and the `mysql2` driver,
so it exercises a second independent implementation of the MySQL wire protocol.
It is also MySQL-only upstream — Ghost dropped every other database — so there
is no PostgreSQL path in the application to fall back on.

```bash
MW_MYSQL_SERVER_VERSION=8.0.35 docker compose --profile ghost up -d --build
```

The site is on <http://localhost:8085>. `./examples/ghost/smoke.sh` drops the schema,
lets Ghost migrate from nothing, sets up a site over the admin API, publishes a post,
restarts Ghost, and reads the rows straight out of PostgreSQL.

`MW_MYSQL_SERVER_VERSION` is required: Ghost checks the server version and
refuses to run against MariaDB, while Matomo and SilverStripe expect MariaDB.
The reported version is therefore configurable per deployment rather than fixed.

## What it took

| gap | why it mattered |
|---|---|
| result columns were all announced as strings | `"0"` is falsy in PHP but **truthy in JavaScript**, so a Node client read every boolean backwards. Numeric columns are now announced as numbers |
| the server version was a hardcoded MariaDB string | applications gate features on it, and they do not agree on what they want |
| a failed statement aborts a PostgreSQL transaction, but not a MySQL one | Knex creates its lock table with a primary key and then adds the key again, expecting a harmless failure. Statements inside a transaction run under a savepoint |
| dates, decimals and JSON arrived as strings | `mysql2` returns objects for them, according to the announced column type |
