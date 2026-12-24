#!/usr/bin/env python3
"""Replay MariaDB/MySQL server tests against a real server and the middleware.

mysql-test-run.pl needs a mysqld it can configure and restart, so the server's own
.test files cannot be run against the middleware directly. This instead extracts the
SQL statements from each file, runs every one on both a reference MariaDB/MySQL and
the middleware, and compares the outcome statement by statement:

  match     same rows (order ignored without ORDER BY), or same OK
  differ    both succeeded with different rows   <- silent wrong answers
  rejected  the reference accepted it, the middleware did not
  lenient   the reference rejected it, the middleware did not

Statements the reference and the middleware both reject count as matches but are
reported separately, so they cannot inflate the score.

  scripts/mysql-differential.py --suite path/to/mysql-test/main func_str select ...
"""
import argparse, collections, concurrent.futures, decimal, glob, os, re, sys

import pymysql

COMMANDS = set("""append_file assert break cat_file change_user character_set chmod connect
connection copy_file dec delimiter diff_files die dirty_close disable_abort_on_error
disable_connect_log disable_info disable_metadata disable_ps_protocol disable_query_log
disable_reconnect disable_result_log disable_rpl_parse disable_session_track_info
disable_warnings disable_ps2_protocol disable_view_protocol disable_cursor_protocol
disable_service_connection disable_column_names disconnect echo enable_abort_on_error
enable_connect_log enable_info enable_metadata enable_ps_protocol enable_query_log
enable_reconnect enable_result_log enable_rpl_parse enable_session_track_info
enable_warnings enable_ps2_protocol enable_view_protocol enable_cursor_protocol
enable_service_connection enable_column_names end end_timer error eval eval_horizontal
eval_vertical evalp exec exec_in_background execw exit file_exists horizontal_results if
inc let list_files list_files_append_file list_files_write_file lowercase_result mkdir
move_file output perl ping query query_attributes query_get_value query_horizontal
query_vertical reap remove_file remove_files_wildcard replace_column replace_numeric_round
replace_regex replace_result require reset_connection result_format rmdir save_master_pos
send send_eval send_quit send_shutdown shutdown_server skip sleep sorted_result
partially_sorted_result source start_timer sync_slave_with_master sync_with_master system
vertical_results wait_for_slave_to_stop while write_file real_sleep""".split())

# Server administration and storage internals: not what the middleware claims to do.
OUT_OF_SCOPE = re.compile(
    r"""^\s*(?:FLUSH|RESET|GRANT|REVOKE|CREATE\s+(?:USER|ROLE|SERVER)|DROP\s+(?:USER|ROLE|SERVER)
    |SET\s+(?:GLOBAL|@@GLOBAL|PASSWORD|DEFAULT\s+ROLE|ROLE)|INSTALL|UNINSTALL|CHANGE\s+MASTER|SHUTDOWN
    |CACHE\s+INDEX|LOAD\s+|HANDLER|XA|BINLOG|PURGE|START\s+SLAVE|STOP\s+SLAVE|EXPLAIN|ANALYZE|DESC(?:RIBE)?\s+SELECT
    |(?:CHECK|REPAIR|OPTIMIZE|CHECKSUM)\s+TABLE|LOCK\s+TABLE|UNLOCK
    |CREATE\s+(?:OR\s+REPLACE\s+)?(?:DEFINER\s*=\s*\S+\s+)?(?:AGGREGATE\s+)?(?:PROCEDURE|FUNCTION|TRIGGER|EVENT|PACKAGE)
    |DROP\s+(?:PROCEDURE|FUNCTION|TRIGGER|EVENT|PACKAGE)|CALL|ALTER\s+(?:EVENT|USER|PROCEDURE)
    |SHOW\s+(?:ENGINE|MASTER|SLAVE|BINLOG|STATUS|GLOBAL|PLUGINS|PRIVILEGES|EXPLAIN|WARNINGS|ERRORS|PROFILE|PROCEDURE|FUNCTION|EVENTS|TRIGGERS|GRANTS))\b
    |INTO\s+(?:OUTFILE|DUMPFILE)|performance_schema|mysql\.""",
    re.I | re.X,
)


def statements(path):
    """Yield the SQL statements of a .test file in order."""
    delimiter, buffer, in_block = ";", "", None
    for raw in open(path, encoding="utf-8", errors="replace"):
        line = raw.rstrip("\n")
        if in_block is not None:  # body of --write_file / --perl
            if line.strip() == in_block:
                in_block = None
            continue
        stripped = line.strip()
        if not buffer.strip():
            if not stripped or stripped.startswith("#") or stripped in ("{", "}"):
                continue
            word = re.match(r"(?:--\s*)?([A-Za-z_0-9]+)", stripped)
            name = word.group(1).lower() if word else ""
            if stripped.startswith("--") or (name in COMMANDS and not re.match(r"(?i)replace\s+into", stripped)):
                m = re.match(r"(?i)(?:--\s*)?delimiter\s+(\S+)", stripped)
                if m:
                    new = m.group(1)
                    if delimiter != ";" and new.endswith(delimiter) and new != delimiter:
                        new = new[: -len(delimiter)]
                    delimiter = new
                elif name in ("write_file", "append_file", "perl"):
                    end = re.search(r"\s(\w+);?$", stripped) if name == "perl" else None
                    in_block = end.group(1) if end else "EOF"
                elif not stripped.startswith("--") and not stripped.endswith((delimiter, "{", ")")):
                    buffer = "\0"  # multi-line mysqltest command: swallow it
                continue
        buffer += line + "\n"
        while True:
            cut = split_at(buffer, delimiter)
            if cut is None:
                break
            text, buffer = buffer[:cut].strip(), buffer[cut + len(delimiter):]
            if text and not text.startswith("\0") and text not in ("}",):
                yield text


def split_at(text, delimiter):
    quote, i = None, 0
    while i < len(text):
        c = text[i]
        if quote:
            if c == "\\" and quote != "`":
                i += 2
                continue
            if c == quote:
                quote = None
        elif c in "'\"`":
            quote = c
        elif text.startswith("/*", i):
            end = text.find("*/", i)
            if end < 0:
                return None
            i = end + 2
            continue
        elif c == "#" or text.startswith("-- ", i):
            end = text.find("\n", i)
            if end < 0:
                return None
            i = end
        elif text.startswith(delimiter, i):
            return i
        i += 1
    return None


def norm(value):
    if value is None:
        return None
    if isinstance(value, bytes):
        try:
            value = value.decode()
        except UnicodeDecodeError:
            return "0x" + value.hex()
    if isinstance(value, (int, float, decimal.Decimal)) or re.fullmatch(r"[+-]?\d*\.?\d+(e[+-]?\d+)?", str(value), re.I):
        try:
            number = float(value)
            return float(f"{number:.10g}")
        except (ValueError, OverflowError):
            pass
    return str(value)


class Server:
    def __init__(self, host, port, user, password):
        self.args = dict(host=host, port=port, user=user, password=password, connect_timeout=10,
                         read_timeout=20, charset="utf8mb4", autocommit=True, use_unicode=True,
                         conv={})
        self.conn = None

    def open(self, database):
        self.close()
        self.conn = pymysql.connect(**self.args)
        for sql in (f"DROP DATABASE IF EXISTS {database}", f"CREATE DATABASE {database}", f"USE {database}"):
            self.run(sql)
        self.database = database

    def close(self):
        if self.conn:
            try:
                self.conn.close()
            except Exception:
                pass
            self.conn = None

    def run(self, sql):
        if self.conn is None:
            self.conn = pymysql.connect(**self.args)
            self.conn.query(f"USE {self.database}")
        try:
            with self.conn.cursor() as cursor:
                cursor.execute(sql)
                if cursor.description is None:
                    return "ok", None, None
                return "rows", [d[0] for d in cursor.description], [tuple(map(norm, r)) for r in cursor.fetchall()]
        except (pymysql.err.OperationalError, pymysql.err.InterfaceError, OSError) as err:
            if not err.args or err.args[0] in (0, 2006, 2013, 2014) or isinstance(err, (OSError, pymysql.err.InterfaceError)):
                self.close()
                return "error", "lost connection", str(err)
            return "error", err.args[0], str(err.args[-1])
        except pymysql.err.MySQLError as err:
            return "error", err.args[0] if err.args else 0, str(err.args[-1] if err.args else err)
        except UnicodeError as err:
            self.close()
            return "error", "client", str(err)


def compare(sql, ref, got):
    if ref[0] == "error":
        return "both-reject" if got[0] == "error" else "lenient"
    if got[0] == "error":
        return "rejected"
    if ref[0] != got[0]:
        return "differ"
    if ref[0] == "ok":
        return "match"
    a, b = ref[2], got[2]
    if not re.search(r"(?i)\border\s+by\b", sql):
        a, b = sorted(a, key=repr), sorted(b, key=repr)
    return "match" if a == b else "differ"


def endpoint(text):
    host, port = text.rsplit(":", 1)
    return host, int(port)


def replay(path, opts):
    """Runs one test file against both servers, in a database of its own."""
    database = f"mdiff_{os.getpid()}"
    ref = Server(*opts.reference, opts.reference_user, opts.password)
    got = Server(*opts.middleware, opts.middleware_user, opts.password)
    name = os.path.basename(path)[:-5]
    ref.open(database)
    got.open(database)
    tally, details = collections.Counter(), []
    for sql in statements(path):
        if "$" in sql or OUT_OF_SCOPE.search(sql) or len(sql) > 100000:
            tally["skipped"] += 1
            continue
        a = ref.run(sql)
        b = got.run(sql)
        verdict = compare(sql, a, b)
        tally[verdict] += 1
        if verdict not in ("match", "both-reject"):
            details.append((name, verdict, sql, a, b))
    for server in (ref, got):
        server.run(f"DROP DATABASE IF EXISTS {database}")
        server.close()
    return name, tally, details


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("tests", nargs="+", help="test names or globs within --suite")
    ap.add_argument("--suite", required=True, help="directory holding the .test files")
    ap.add_argument("--reference", type=endpoint, default=("127.0.0.1", 13399))
    ap.add_argument("--middleware", type=endpoint, default=("127.0.0.1", 3306))
    ap.add_argument("--reference-user", default="root")
    ap.add_argument("--middleware-user", default="anyuser")
    ap.add_argument("--password", default="")
    ap.add_argument("--details", help="write every non-matching statement to this file")
    ap.add_argument("--jobs", type=int, default=1, help="test files to replay at once; they share databases, so more than one disturbs the results")
    ap.add_argument("--quiet", action="store_true", help="only print the total")
    opts = ap.parse_args()

    files = []
    for name in opts.tests:
        files += sorted(glob.glob(os.path.join(opts.suite, name + ".test")))
    if not files:
        sys.exit("no matching tests")

    total, details = collections.Counter(), []
    with concurrent.futures.ProcessPoolExecutor(opts.jobs) as pool:
        for name, tally, found in pool.map(replay, files, [opts] * len(files)):
            total += tally
            details += found
            if not opts.quiet:
                report(name, tally)
    report("TOTAL", total)
    if opts.details:
        with open(opts.details, "w") as out:
            for name, verdict, sql, a, b in details:
                out.write(f"=== {verdict} [{name}]\n{sql}\n--- reference: {str(a)[:600]}\n--- middleware: {str(b)[:600]}\n\n")


def report(name, tally):
    accepted = tally["match"] + tally["differ"] + tally["rejected"]
    score = 100 * tally["match"] / accepted if accepted else 100
    print(f"{name:28} {score:5.1f}%  match={tally['match']} differ={tally['differ']} "
          f"rejected={tally['rejected']} lenient={tally['lenient']} both-reject={tally['both-reject']} skipped={tally['skipped']}", flush=True)


if __name__ == "__main__":
    main()
