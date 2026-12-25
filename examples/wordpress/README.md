# WordPress on PostgreSQL, through the middleware

WordPress 6 with its unmodified `wpdb` class, which uses mysqli and writes MySQL's
dialect by hand rather than through an ORM or query builder.

```bash
docker compose --profile wordpress up -d --build
./examples/wordpress/smoke.sh
```

The site is on <http://localhost:8086>. The script **drops the example's schema**,
installs WordPress with WP-CLI, exercises posts, revisions, terms, meta queries,
comments, users, options and transients, visits the front page, the REST API and the
admin over HTTP, and reads the post straight out of PostgreSQL. It also fails if
WordPress logged a single database error.

Plugins bring their own SQL and are not covered.

To run it without access to the internet or to this machine, see
[docker-compose.isolated.yml](../../docker-compose.isolated.yml).
