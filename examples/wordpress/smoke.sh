#!/usr/bin/env bash
# Proves WordPress runs on PostgreSQL through the middleware.
#
#   docker compose --profile wordpress up -d --build
#   ./examples/wordpress/smoke.sh
#
# The stock image with its stock mysqli driver. The script drops its schema, installs
# WordPress, exercises it through WP-CLI and over HTTP, and reads the rows straight out
# of PostgreSQL.
set -uo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/../.."

SCHEMA="${WORDPRESS_DB_NAME:-wordpress}"
started_at="$(date -u +%Y-%m-%dT%H:%M:%SZ)"

failures=0
check() { # name expected actual
    if [[ "$3" == *"$2"* ]]; then printf '  ok   %s\n' "$1"
    else printf '  FAIL %s\n       expected to contain: %s\n       got: %s\n' "$1" "$2" "${3:0:900}"; failures=$((failures+1)); fi
}
log="$(mktemp)"; trap 'rm -f "$log"' EXIT
# Its stderr is kept as well: that is where WordPress reports database errors.
wp() { docker compose --profile wordpress-cli run --rm -T wordpress-cli wp "$@" 2> >(tee -a "$log" >&2); }
pg() { docker compose exec -T postgres psql -U postgres -d app -tAc "$1" 2>&1; }
base="${SMOKE_URL:-http://$(docker compose --profile wordpress port wordpress 80)}"
base="${base/0.0.0.0/localhost}"

echo "=== install ==="
docker compose exec -T postgres psql -U postgres -d app -q \
    -c "DROP SCHEMA IF EXISTS $SCHEMA CASCADE" >/dev/null 2>&1
wp db create >/dev/null 2>&1
out="$(wp core install --url="$base" --title=mysql2pg --admin_user=admin --admin_password=mysql2pg-proof --admin_email=admin@example.com --skip-email 2>&1)"
check "WordPress installs"                  "WordPress installed successfully" "$out"
check "all tables are there"                "12"           "$(pg "SELECT count(*) FROM pg_tables WHERE schemaname = '$SCHEMA'")"
# dbDelta compares the tables it finds with the ones it wants.
check "the schema needs no further change"  "changes=[]"   "$(wp eval 'require_once ABSPATH . "wp-admin/includes/upgrade.php"; echo "changes=", json_encode(array_values(dbDelta("all", false)));' 2>&1)"

echo
echo "=== posts, terms, meta, comments, users ==="
id="$(wp post create --post_title='mysql2pg proof' --post_content='stored in PostgreSQL — ünïcödé 🐘' --post_status=publish --tags_input=proof,database --meta_input='{"rating":"5"}' --porcelain | tr -d '\r')"
check "a post is published"                 "publish"      "$(wp post get "$id" --field=post_status 2>&1)"
check "it is edited"                        "Success"      "$(wp post update "$id" --post_title='mysql2pg edited' 2>&1)"
check "the edit left a revision"            "revision"     "$(wp post list --post_type=revision --post_status=inherit --post_parent="$id" --field=post_type 2>&1)"
check "terms are counted"                   "proof,1"      "$(wp term list post_tag --fields=slug,count --format=csv 2>&1)"
check "query by tag"                        "mysql2pg edited" "$(wp post list --tag=proof --field=post_title 2>&1)"
check "search"                              "mysql2pg edited" "$(wp post list --s='postgresql' --field=post_title 2>&1)"
check "numeric meta query, paged"           "found=1 mysql2pg edited" \
      "$(wp eval '$q = new WP_Query(["meta_query" => [["key" => "rating", "value" => 4, "compare" => ">", "type" => "NUMERIC"]], "orderby" => "meta_value_num", "meta_key" => "rating", "posts_per_page" => 1]); echo "found=", $q->found_posts, " ", $q->posts[0]->post_title;' 2>&1)"
check "random order"                        "3"            "$(wp eval 'echo count(get_posts(["orderby" => "rand", "post_type" => "any"]));' 2>&1)"
check "monthly archives"                    "$(date +%Y)"  "$(wp eval 'wp_get_archives();' 2>&1)"
check "a comment is added"                  "Success"      "$(wp comment create --comment_post_ID="$id" --comment_content='works' --comment_author=reader 2>&1)"
check "comments are counted"                "1"            "$(wp post get "$id" --field=comment_count 2>&1)"
check "a user is added"                     "Success"      "$(wp user create editor editor@example.com --role=editor 2>&1)"
check "users are counted by role"           "editor"       "$(wp user list --role=editor --field=user_login 2>&1)"
check "options are updated in place"        "second"       "$(wp option update proof first >/dev/null 2>&1; wp option update proof second >/dev/null 2>&1; wp option get proof 2>&1)"
check "transients expire"                   "Success"      "$(wp transient set proof 1 1 >/dev/null 2>&1; sleep 2; wp transient delete --expired 2>&1)"
check "search and replace over all tables"  "Success"      "$(wp search-replace 'stored in PostgreSQL' 'kept in PostgreSQL' --all-tables 2>&1)"
check "a post is deleted with its meta"     "0"            "$(wp post delete 1 --force >/dev/null 2>&1; pg "SELECT count(*) FROM $SCHEMA.wp_posts WHERE \"ID\" = 1 OR post_parent = 1")"

echo
echo "=== over HTTP ==="
check "the front page lists the post"       "mysql2pg edited" "$(curl -sL "$base/")"
check "the post page shows the comment"     "works"        "$(curl -sL "$base/?p=$id")"
check "the REST API"                        "mysql2pg edited" "$(curl -s "$base/?rest_route=/wp/v2/posts&search=edited")"
jar="$(mktemp)"
curl -s -o /dev/null -c "$jar" -b 'wordpress_test_cookie=WP%20Cookie%20check' --data 'log=admin&pwd=mysql2pg-proof&testcookie=1' "$base/wp-login.php"
check "login, and the dashboard"            "At a Glance"  "$(curl -s -b "$jar" "$base/wp-admin/")"
check "the post list in the admin"          "mysql2pg edited" "$(curl -s -b "$jar" "$base/wp-admin/edit.php")"
check "site health finds a database server" "wp-database"  "$(curl -s -b "$jar" "$base/wp-admin/site-health.php?tab=debug")"
rm -f "$jar"

echo
echo "=== the data is genuinely in PostgreSQL ==="
check "the post row is there"               "mysql2pg edited|kept in PostgreSQL — ünïcödé 🐘" \
      "$(pg "SELECT post_title, post_content FROM $SCHEMA.wp_posts WHERE \"ID\" = $id")"
errors="$(cat "$log" <(docker compose --profile wordpress logs --since "$started_at" wordpress 2>&1) | grep 'WordPress database error' | sort -u)"
check "WordPress reported no database error" "none"        "${errors:-none}"

echo
if (( failures )); then echo "$failures check(s) failed"; exit 1; fi
echo "all checks passed"
