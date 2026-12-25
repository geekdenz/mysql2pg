#!/usr/bin/env bash
# Proves Ghost runs on PostgreSQL through the middleware.
#
#   export MW_MYSQL_SERVER_VERSION=8.0.35      # Ghost refuses MariaDB
#   docker compose --profile ghost up -d --build
#   ./examples/ghost/smoke.sh
#
# Ghost supports MySQL 8 only and talks to it through Knex and mysql2. The script
# drops its schema, lets it migrate from nothing, sets up a site over the admin API,
# publishes a post, restarts Ghost, and reads the rows straight out of PostgreSQL.
set -uo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/../.."

SCHEMA="${GHOST_DB_NAME:-ghost}"
export MW_MYSQL_SERVER_VERSION="${MW_MYSQL_SERVER_VERSION:-8.0.35}"

failures=0
started_at="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
check() { # name expected actual
    if [[ "$3" == *"$2"* ]]; then printf '  ok   %s\n' "$1"
    else printf '  FAIL %s\n       expected to contain: %s\n       got: %s\n' "$1" "$2" "${3:0:600}"; failures=$((failures+1)); fi
}
pg() { docker compose exec -T postgres psql -U postgres -d app -tAc "$1" 2>&1; }

base="${SMOKE_URL:-http://$(docker compose --profile ghost port ghost 2368 2>/dev/null || echo localhost:8085)}"
base="${base/0.0.0.0/localhost}"
site="$(docker compose --profile ghost exec -T ghost printenv url 2>/dev/null || echo http://localhost:8085)"
jar="$(mktemp)"; trap 'rm -f "$jar"' EXIT
api() { # method path [json]
    # Not -d: that would make a GET a POST.
    curl -s --globoff -X "$1" -b "$jar" -c "$jar" -H "Origin: $site" -H 'Content-Type: application/json' \
         -H 'Accept-Version: v5.0' "$base/ghost/api/admin/$2" ${3:+--data "$3"}
}
wait_for_ghost() {
    for _ in $(seq 1 "${GHOST_WAIT:-120}"); do
        [[ "$(curl -s -o /dev/null -w '%{http_code}' "$base/ghost/api/admin/site/")" == 200 ]] && return 0
        sleep 2
    done
    return 1
}

echo "=== migrating an empty schema ==="
docker compose --profile ghost stop ghost >/dev/null 2>&1
docker compose exec -T postgres psql -U postgres -d app -q \
    -c "DROP SCHEMA IF EXISTS $SCHEMA CASCADE" -c "CREATE SCHEMA $SCHEMA" >/dev/null 2>&1
docker compose --profile ghost start ghost >/dev/null 2>&1
started="$(wait_for_ghost && echo up)"
check "migrations finish and Ghost starts"  "up"           "$started"
if [[ "$started" != up ]]; then docker compose --profile ghost logs --tail 40 ghost; exit 1; fi
check "the migration lock is released"      "0" \
      "$(pg "SELECT locked FROM $SCHEMA.migrations_lock")"
check "it needs setting up"                 '"status":false' "$(api GET authentication/setup/)"

echo
echo "=== admin API: setup, login, publish ==="
out="$(api POST authentication/setup/ '{"setup":[{"name":"Proof Admin","email":"admin@example.com","password":"mysql2pg-Proof-1","blogTitle":"mysql2pg"}]}')"
check "the owner account is created"        "admin@example.com" "$out"
check "login"                               "Created"      "$(api POST session/ '{"username":"admin@example.com","password":"mysql2pg-Proof-1"}')"
check "the session is recognised"           '"name":"Proof Admin"' "$(api GET users/me/)"
out="$(api POST 'posts/?source=html' '{"posts":[{"title":"mysql2pg proof","html":"<p>stored in PostgreSQL</p>","status":"published","tags":["proof"]}]}')"
check "a post is published"                 '"status":"published"' "$out"
id="$(grep -o '"posts":\[{"id":"[a-f0-9]*' <<<"$out" | grep -o '[a-f0-9]*$')"
updated="$(grep -o '"updated_at":"[^"]*"' <<<"$out" | head -1)"
check "the post is edited"                  "mysql2pg edited" \
      "$(api PUT "posts/$id/" "{\"posts\":[{\"title\":\"mysql2pg edited\",$updated}]}")"
check "filter by tag, with relations"       '"tags":[{' "$(api GET 'posts/?filter=tag:proof&include=tags,authors')"
check "search in titles"                    "mysql2pg edited" "$(api GET "posts/?filter=title:~'edited'")"
check "tag with its post count"             '"count":{"posts":1}' "$(api GET 'tags/?filter=slug:proof&include=count.posts')"
check "a member is added"                   "reader@example.com" "$(api POST members/ '{"members":[{"email":"reader@example.com","name":"Reader","labels":["proof"]}]}')"
check "members are filtered by label"       "reader@example.com" "$(api GET 'members/?filter=label:proof')"
check "member statistics"                   '"free":1'     "$(api GET stats/member_count/)"

echo
echo "=== after a restart ==="
docker compose --profile ghost restart ghost >/dev/null 2>&1
check "Ghost starts on the existing schema" "up"           "$(wait_for_ghost && echo up)"
check "the session survives"                '"name":"Proof Admin"' "$(api GET users/me/)"
check "the post is served to readers"       "stored in PostgreSQL" "$(curl -s "$base/mysql2pg-proof/")"
check "Ghost logged no database error"      "errors=0" \
      "errors=$(docker compose --profile ghost logs --since "$started_at" ghost 2>&1 | grep -cE 'ER_[A-Z_]+|SQLSTATE')"

echo
echo "=== the data is genuinely in PostgreSQL ==="
check "the post row is there"               "mysql2pg edited|published" \
      "$(pg "SELECT title, status FROM $SCHEMA.posts WHERE slug = 'mysql2pg-proof'")"
check "it is joined to its tag"             "proof" \
      "$(pg "SELECT t.slug FROM $SCHEMA.posts_tags pt JOIN $SCHEMA.tags t ON t.id = pt.tag_id JOIN $SCHEMA.posts p ON p.id = pt.post_id WHERE p.slug = 'mysql2pg-proof'")"

echo
if (( failures )); then echo "$failures check(s) failed"; exit 1; fi
echo "all checks passed"
