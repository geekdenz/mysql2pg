-- MySQL semantics PostgreSQL has no equivalent for, installed into "public".
--
-- The translator (src/semantics.rs) emits calls to these mw_* functions. Most are
-- one-line SQL functions so the planner can inline them. Everything here is
-- idempotent: the middleware runs the whole file at startup, and again if a
-- statement ever finds one of them missing.

-- --------------------------------------------------------------------------
-- Coercion. MySQL converts between types implicitly; a string used as a number is
-- worth its leading numeric prefix ('12abc' is 12, 'abc' is 0).
-- --------------------------------------------------------------------------
CREATE OR REPLACE FUNCTION public.mw_num(text) RETURNS double precision AS $$
    SELECT CASE WHEN $1 IS NULL THEN NULL
                ELSE COALESCE(substring($1 from '^\s*([-+]?(?:[0-9]+\.?[0-9]*|\.[0-9]+)(?:[eE][-+]?[0-9]{1,2})?)')::double precision, 0) END
$$ LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_num(numeric) RETURNS numeric AS 'SELECT $1' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_num(double precision) RETURNS double precision AS 'SELECT $1' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_num(real) RETURNS double precision AS 'SELECT $1::double precision' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_num(bigint) RETURNS numeric AS 'SELECT $1::numeric' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_num(integer) RETURNS numeric AS 'SELECT $1::numeric' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_num(smallint) RETURNS numeric AS 'SELECT $1::numeric' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_num(boolean) RETURNS numeric AS 'SELECT $1::integer::numeric' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_num(bytea) RETURNS double precision AS $$ SELECT public.mw_num(encode($1, 'escape')) $$ LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_num(timestamp) RETURNS numeric AS $$ SELECT to_char($1, 'YYYYMMDDHH24MISS')::numeric $$ LANGUAGE sql STABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_num(date) RETURNS numeric AS $$ SELECT to_char($1, 'YYYYMMDD')::numeric $$ LANGUAGE sql STABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_num(time) RETURNS numeric AS $$ SELECT to_char($1, 'HH24MISS')::numeric $$ LANGUAGE sql STABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_num(jsonb) RETURNS double precision AS $$ SELECT public.mw_num($1 #>> '{}') $$ LANGUAGE sql IMMUTABLE PARALLEL SAFE;

CREATE OR REPLACE FUNCTION public.mw_text(text) RETURNS text AS 'SELECT $1' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_text(bytea) RETURNS text AS $$ SELECT convert_from($1, 'UTF8') $$ LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_text(boolean) RETURNS text AS 'SELECT $1::integer::text' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_text(smallint) RETURNS text AS 'SELECT $1::text' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_text(integer) RETURNS text AS 'SELECT $1::text' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_text(bigint) RETURNS text AS 'SELECT $1::text' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_text(numeric) RETURNS text AS 'SELECT $1::text' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_text(real) RETURNS text AS $$ SELECT replace($1::text, 'e+', 'e') $$ LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_text(double precision) RETURNS text AS $$ SELECT replace($1::text, 'e+', 'e') $$ LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_text(timestamp) RETURNS text AS $$
    SELECT CASE WHEN $1 = '-infinity' THEN '0000-00-00 00:00:00'
                WHEN date_trunc('second', $1) = $1 THEN to_char($1, 'YYYY-MM-DD HH24:MI:SS')
                ELSE to_char($1, 'YYYY-MM-DD HH24:MI:SS.US') END
$$ LANGUAGE sql STABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_text(date) RETURNS text AS $$
    SELECT CASE WHEN $1 = '-infinity' THEN '0000-00-00' ELSE to_char($1, 'YYYY-MM-DD') END
$$ LANGUAGE sql STABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_text(time) RETURNS text AS $$
    SELECT CASE WHEN extract(microseconds FROM $1)::bigint % 1000000 = 0 THEN to_char($1, 'HH24:MI:SS') ELSE to_char($1, 'HH24:MI:SS.US') END
$$ LANGUAGE sql STABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_text(interval) RETURNS text AS $$
    SELECT (CASE WHEN $1 < interval '0' THEN '-' ELSE '' END)
        || lpad((abs(extract(epoch FROM $1))::bigint / 3600)::text, greatest(2, length((abs(extract(epoch FROM $1))::bigint / 3600)::text)), '0')
        || ':' || lpad((abs(extract(epoch FROM $1))::bigint / 60 % 60)::text, 2, '0')
        || ':' || lpad((abs(extract(epoch FROM $1))::bigint % 60)::text, 2, '0')
$$ LANGUAGE sql STABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_text(jsonb) RETURNS text AS 'SELECT $1::text' LANGUAGE sql IMMUTABLE PARALLEL SAFE;

-- Like mw_text, but binary strings stay binary.
DO $do$
DECLARE t text;
BEGIN
    FOREACH t IN ARRAY ARRAY['text','boolean','smallint','integer','bigint','numeric','real','double precision','timestamp','date','time','interval','jsonb'] LOOP
        EXECUTE format('CREATE OR REPLACE FUNCTION public.mw_str(%s) RETURNS text AS ''SELECT public.mw_text($1)'' LANGUAGE sql STABLE PARALLEL SAFE', t);
    END LOOP;
END $do$;
CREATE OR REPLACE FUNCTION public.mw_str(bytea) RETURNS bytea AS 'SELECT $1' LANGUAGE sql IMMUTABLE PARALLEL SAFE;

-- Truth. Any non-zero number is true, and a string is judged by its number.
CREATE OR REPLACE FUNCTION public.mw_truth(boolean) RETURNS boolean AS 'SELECT $1' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
DO $do$
DECLARE t text;
BEGIN
    FOREACH t IN ARRAY ARRAY['smallint','integer','bigint','numeric','real','double precision'] LOOP
        EXECUTE format('CREATE OR REPLACE FUNCTION public.mw_truth(%s) RETURNS boolean AS ''SELECT $1 <> 0'' LANGUAGE sql IMMUTABLE PARALLEL SAFE', t);
    END LOOP;
    FOREACH t IN ARRAY ARRAY['text','bytea','jsonb'] LOOP
        EXECUTE format('CREATE OR REPLACE FUNCTION public.mw_truth(%s) RETURNS boolean AS ''SELECT public.mw_num($1) <> 0'' LANGUAGE sql IMMUTABLE PARALLEL SAFE', t);
    END LOOP;
    FOREACH t IN ARRAY ARRAY['timestamp','date'] LOOP
        EXECUTE format('CREATE OR REPLACE FUNCTION public.mw_truth(%s) RETURNS boolean AS ''SELECT $1 <> ''''-infinity'''''' LANGUAGE sql IMMUTABLE PARALLEL SAFE', t);
    END LOOP;
END $do$;
CREATE OR REPLACE FUNCTION public.mw_truth(time) RETURNS boolean AS $$ SELECT $1 <> '00:00:00' $$ LANGUAGE sql IMMUTABLE PARALLEL SAFE;

-- Dates. An unparseable string is NULL, not an error, and the zero date is stored
-- as -infinity: it sorts before every real date, as it does in MySQL.
CREATE OR REPLACE FUNCTION public.mw_ts(text) RETURNS timestamp AS $$
DECLARE m text[]; y int;
BEGIN
    IF $1 IS NULL THEN RETURN NULL; END IF;
    IF $1 LIKE '0000-00-00%' THEN RETURN '-infinity'; END IF;
    -- YYYYMMDD[hhmmss] and YYMMDD[hhmmss]; other lengths lack leading zeros.
    m := regexp_match($1, '^\s*(\d{5,14})(?:\.\d*)?\s*$');
    IF m IS NOT NULL THEN
        IF length(m[1]) IN (5, 7, 11, 13) THEN m[1] := '0' || m[1]; END IF;
        m := COALESCE(regexp_match(m[1], '^(\d{4})(\d{2})(\d{2})(?:(\d{2})(\d{2})(\d{2}))?$'),
                      regexp_match(m[1], '^(\d{2})(\d{2})(\d{2})(?:(\d{2})(\d{2})(\d{2}))?$'));
    END IF;
    IF m IS NULL THEN
        m := regexp_match($1, '^\s*(\d{1,4})[^0-9A-Za-z\s:](\d{1,2})[^0-9A-Za-z\s:](\d{1,2})(?:[ T]+(\d{1,2})(?:\D(\d{1,2})(?:\D(\d{1,2}(?:\.\d*)?))?)?)?');
    END IF;
    IF m IS NULL THEN
        m := regexp_match($1, '^\s*(\d{1,2}):(\d{1,2})(?::(\d{1,2}(?:\.\d*)?))?');
        IF m IS NULL THEN RETURN NULL; END IF;
        RETURN CURRENT_DATE + make_time(m[1]::int, m[2]::int, COALESCE(m[3], '0')::double precision);
    END IF;
    y := m[1]::int;
    IF length(m[1]) <= 2 THEN y := y + CASE WHEN y < 70 THEN 2000 ELSE 1900 END; END IF;
    RETURN make_timestamp(y, m[2]::int, m[3]::int, COALESCE(m[4], '0')::int, COALESCE(m[5], '0')::int, COALESCE(m[6], '0')::double precision);
EXCEPTION WHEN datetime_field_overflow OR invalid_datetime_format THEN RETURN NULL;
END $$ LANGUAGE plpgsql STABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_ts(timestamp) RETURNS timestamp AS 'SELECT $1' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_ts(timestamptz) RETURNS timestamp AS 'SELECT $1::timestamp' LANGUAGE sql STABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_ts(date) RETURNS timestamp AS 'SELECT $1::timestamp' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_ts(time) RETURNS timestamp AS 'SELECT CURRENT_DATE + $1' LANGUAGE sql STABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_ts(bigint) RETURNS timestamp AS $$
    SELECT CASE WHEN $1 = 0 THEN '-infinity'::timestamp ELSE public.mw_ts($1::text) END
$$ LANGUAGE sql STABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_ts(numeric) RETURNS timestamp AS 'SELECT public.mw_ts(trunc($1)::bigint)' LANGUAGE sql STABLE PARALLEL SAFE;

DO $do$
DECLARE t text;
BEGIN
    FOREACH t IN ARRAY ARRAY['smallint','integer','real','double precision'] LOOP
        EXECUTE format('CREATE OR REPLACE FUNCTION public.mw_ts(%s) RETURNS timestamp AS ''SELECT public.mw_ts($1::numeric)'' LANGUAGE sql STABLE PARALLEL SAFE', t);
    END LOOP;
END $do$;
CREATE OR REPLACE FUNCTION public.mw_ts(bytea) RETURNS timestamp AS 'SELECT public.mw_ts(public.mw_text($1))' LANGUAGE sql STABLE PARALLEL SAFE;

CREATE OR REPLACE FUNCTION public.mw_bigint(numeric) RETURNS bigint AS 'SELECT round($1)::bigint' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_bigint(double precision) RETURNS bigint AS $$
    SELECT CASE WHEN $1 >= 9223372036854775807 THEN 9223372036854775807 WHEN $1 <= -9223372036854775808 THEN -9223372036854775808
                ELSE round($1::numeric)::bigint END
$$ LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_bigint(text) RETURNS bigint AS $$
    SELECT CASE WHEN $1 IS NULL THEN NULL ELSE COALESCE(LEAST(GREATEST(substring($1 from '^\s*([-+]?[0-9]+)')::numeric, -9223372036854775808), 9223372036854775807)::bigint, 0) END
$$ LANGUAGE sql IMMUTABLE PARALLEL SAFE;
DO $do$
DECLARE t text;
BEGIN
    FOREACH t IN ARRAY ARRAY['smallint','integer','bigint'] LOOP
        EXECUTE format('CREATE OR REPLACE FUNCTION public.mw_bigint(%s) RETURNS bigint AS ''SELECT $1::bigint'' LANGUAGE sql IMMUTABLE PARALLEL SAFE', t);
    END LOOP;
    FOREACH t IN ARRAY ARRAY['boolean','timestamp','date','time','bytea','jsonb','real'] LOOP
        EXECUTE format('CREATE OR REPLACE FUNCTION public.mw_bigint(%s) RETURNS bigint AS ''SELECT round(public.mw_num($1)::numeric)::bigint'' LANGUAGE sql STABLE PARALLEL SAFE', t);
    END LOOP;
END $do$;

CREATE OR REPLACE FUNCTION public.mw_bytes(bytea) RETURNS bytea AS 'SELECT $1' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_bytes(text) RETURNS bytea AS $$ SELECT convert_to($1, 'UTF8') $$ LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_bytes(double precision) RETURNS bytea AS $$ SELECT convert_to(public.mw_text($1), 'UTF8') $$ LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_bytes(timestamp) RETURNS bytea AS $$ SELECT convert_to(public.mw_text($1), 'UTF8') $$ LANGUAGE sql STABLE PARALLEL SAFE;

-- What is stored for a value that does not fit its column when sql_mode is not strict,
-- or with INSERT IGNORE. The last argument stands in for NULL.
CREATE OR REPLACE FUNCTION public.mw_fit_text(text, integer, text) RETURNS text AS 'SELECT COALESCE(left($1, $2), $3)' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_fit_num(numeric, numeric, numeric, numeric) RETURNS numeric AS 'SELECT CASE WHEN $1 IS NULL THEN $4 ELSE least(greatest($1, $2), $3) END' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_fit_ts(timestamp, boolean, timestamp) RETURNS timestamp AS $$ SELECT COALESCE($1, CASE WHEN $2 THEN '-infinity'::timestamp ELSE $3 END) $$ LANGUAGE sql IMMUTABLE PARALLEL SAFE;

-- --------------------------------------------------------------------------
-- Operators MySQL accepts between mismatched types. A string and a number compare
-- as doubles. PostgreSQL still resolves literals and same-type operands first, so
-- these are only reached where the statement would otherwise have failed.
-- --------------------------------------------------------------------------
CREATE OR REPLACE FUNCTION public.mw_cmp_ops_installed() RETURNS boolean AS 'SELECT true' LANGUAGE sql IMMUTABLE;
DO $do$
DECLARE
    op record; pair record; fname text;
BEGIN
    FOR pair IN SELECT * FROM (VALUES
        ('text', 'double precision', 'public.mw_num($1)', '$2'),
        ('double precision', 'text', '$1', 'public.mw_num($2)'),
        ('boolean', 'integer', '$1::integer', '$2'),
        ('integer', 'boolean', '$1', '$2::integer'),
        ('bytea', 'text', '$1', 'convert_to($2, ''UTF8'')'),
        ('text', 'bytea', 'convert_to($1, ''UTF8'')', '$2'),
        ('timestamp', 'text', '$1', 'public.mw_ts($2)'),
        ('text', 'timestamp', 'public.mw_ts($1)', '$2'),
        -- A date used as a number is YYYYMMDDhhmmss.
        ('timestamp', 'double precision', 'public.mw_num($1)', '$2'),
        ('double precision', 'timestamp', '$1', 'public.mw_num($2)'),
        ('date', 'double precision', 'public.mw_num($1)', '$2'),
        ('double precision', 'date', '$1', 'public.mw_num($2)'),
        ('time', 'double precision', 'public.mw_num($1)', '$2'),
        ('double precision', 'time', '$1', 'public.mw_num($2)'),
        ('time', 'text', 'public.mw_text($1)', '$2'),
        ('text', 'time', '$1', 'public.mw_text($2)'),
        ('date', 'text', 'public.mw_ts($1)', 'public.mw_ts($2)'),
        ('text', 'date', 'public.mw_ts($1)', 'public.mw_ts($2)'),
        ('time', 'timestamp', 'public.mw_ts($1)', '$2'),
        ('timestamp', 'time', '$1', 'public.mw_ts($2)'),
        ('time', 'date', 'public.mw_ts($1)', '$2'),
        ('date', 'time', '$1', 'public.mw_ts($2)'),
        ('bytea', 'double precision', 'public.mw_num($1)', '$2'),
        ('double precision', 'bytea', '$1', 'public.mw_num($2)'),
        ('jsonb', 'text', '$1 #>> ''{}''', '$2'),
        ('text', 'jsonb', '$1', '$2 #>> ''{}''')
    ) AS v(l, r, le, re) LOOP
        FOR op IN SELECT * FROM (VALUES ('=', 'eq', '=', '<>'), ('<>', 'ne', '<>', '='), ('<', 'lt', '>', '>='),
                                        ('<=', 'le', '>=', '>'), ('>', 'gt', '<', '<='), ('>=', 'ge', '<=', '<')) AS o(sym, tag, comm, neg) LOOP
            fname := 'public.mw_op_' || op.tag;
            EXECUTE format('CREATE OR REPLACE FUNCTION %s(%s, %s) RETURNS boolean AS %L LANGUAGE sql STABLE PARALLEL SAFE',
                           fname, pair.l, pair.r, format('SELECT %s %s %s', pair.le, op.sym, pair.re));
            BEGIN
                EXECUTE format('CREATE OPERATOR public.%s (LEFTARG = %s, RIGHTARG = %s, FUNCTION = %s, COMMUTATOR = OPERATOR(public.%s), NEGATOR = OPERATOR(public.%s), RESTRICT = %s, JOIN = %s)',
                               op.sym, pair.l, pair.r, fname, op.comm, op.neg,
                               CASE op.sym WHEN '=' THEN 'eqsel' WHEN '<>' THEN 'neqsel' ELSE 'scalarltsel' END,
                               CASE op.sym WHEN '=' THEN 'eqjoinsel' WHEN '<>' THEN 'neqjoinsel' ELSE 'scalarltjoinsel' END);
            EXCEPTION WHEN duplicate_function THEN NULL;
            END;
        END LOOP;
    END LOOP;

    -- Arithmetic on strings.
    FOR op IN SELECT * FROM (VALUES ('+', 'add'), ('-', 'sub'), ('*', 'mul')) AS o(sym, tag) LOOP
        FOR pair IN SELECT * FROM (VALUES ('text', 'double precision'), ('double precision', 'text'), ('text', 'text'),
                                          ('timestamp', 'double precision'), ('double precision', 'timestamp'), ('time', 'double precision'), ('double precision', 'time')) AS v(l, r) LOOP
            fname := 'public.mw_op_' || op.tag;
            EXECUTE format('CREATE OR REPLACE FUNCTION %s(%s, %s) RETURNS double precision AS %L LANGUAGE sql IMMUTABLE PARALLEL SAFE',
                           fname, pair.l, pair.r, format('SELECT public.mw_num($1) %s public.mw_num($2)', op.sym));
            BEGIN
                EXECUTE format('CREATE OPERATOR public.%s (LEFTARG = %s, RIGHTARG = %s, FUNCTION = %s)', op.sym, pair.l, pair.r, fname);
            EXCEPTION WHEN duplicate_function THEN NULL;
            END;
        END LOOP;
    END LOOP;

    -- LIKE against a non-string column.
    FOR pair IN SELECT unnest(ARRAY['smallint','integer','bigint','numeric','double precision','timestamp','date','time','boolean','jsonb']) AS l LOOP
        FOR op IN SELECT * FROM (VALUES ('~~', 'like', 'LIKE', '!~~'), ('!~~', 'notlike', 'NOT LIKE', '~~'),
                                          ('~~*', 'ilike', 'ILIKE', '!~~*'), ('!~~*', 'notilike', 'NOT ILIKE', '~~*')) AS o(sym, tag, word, neg) LOOP
            fname := 'public.mw_op_' || op.tag;
            EXECUTE format('CREATE OR REPLACE FUNCTION %s(%s, text) RETURNS boolean AS %L LANGUAGE sql STABLE PARALLEL SAFE',
                           fname, pair.l, format('SELECT public.mw_text($1) %s $2', op.word));
            BEGIN
                EXECUTE format('CREATE OPERATOR public.%s (LEFTARG = %s, RIGHTARG = text, FUNCTION = %s, NEGATOR = OPERATOR(public.%s))',
                               op.sym, pair.l, fname, op.neg);
            EXCEPTION WHEN duplicate_function THEN NULL;
            END;
        END LOOP;
    END LOOP;

    -- A binary column keeps its case even where LIKE would not.
    FOR op IN SELECT * FROM (VALUES ('~~*', 'ilike', 'LIKE', '!~~*'), ('!~~*', 'notilike', 'NOT LIKE', '~~*')) AS o(sym, tag, word, neg) LOOP
        EXECUTE format('CREATE OR REPLACE FUNCTION public.mw_op_%s(bytea, text) RETURNS boolean AS %L LANGUAGE sql STABLE PARALLEL SAFE',
                       op.tag, format('SELECT $1 %s convert_to($2, ''UTF8'')', op.word));
        BEGIN
            EXECUTE format('CREATE OPERATOR public.%s (LEFTARG = bytea, RIGHTARG = text, FUNCTION = public.mw_op_%s, NEGATOR = OPERATOR(public.%s))', op.sym, op.tag, op.neg);
        EXCEPTION WHEN duplicate_function THEN NULL;
        END;
    END LOOP;
END $do$;

-- --------------------------------------------------------------------------
-- Arithmetic. `/` never truncates, and dividing by zero is NULL. Overloads cover
-- every pair of numeric types so that resolution is always exact.
-- --------------------------------------------------------------------------
DO $do$
DECLARE l text; r text; types text[] := ARRAY['smallint','integer','bigint','numeric','real','double precision','text'];
        inexact boolean; both_int boolean;
BEGIN
    FOREACH l IN ARRAY types LOOP
        FOREACH r IN ARRAY types LOOP
            inexact := l IN ('real','double precision','text') OR r IN ('real','double precision','text');
            both_int := l IN ('smallint','integer','bigint') AND r IN ('smallint','integer','bigint');
            IF inexact THEN
                EXECUTE format('CREATE OR REPLACE FUNCTION public.mw_div(%s, %s) RETURNS double precision AS ''SELECT public.mw_num($1)::double precision / NULLIF(public.mw_num($2)::double precision, 0)'' LANGUAGE sql IMMUTABLE PARALLEL SAFE', l, r);
                EXECUTE format('CREATE OR REPLACE FUNCTION public.mw_mod(%s, %s) RETURNS double precision AS ''SELECT (public.mw_num($1)::numeric %% NULLIF(public.mw_num($2)::numeric, 0))::double precision'' LANGUAGE sql IMMUTABLE PARALLEL SAFE', l, r);
            ELSE
                EXECUTE format('CREATE OR REPLACE FUNCTION public.mw_div(%s, %s) RETURNS numeric AS ''SELECT round($1::numeric / NULLIF($2::numeric, 0), %s)'' LANGUAGE sql IMMUTABLE PARALLEL SAFE',
                               l, r, CASE WHEN l = 'numeric' THEN 'scale($1) + 4' ELSE '4' END);
                EXECUTE format('CREATE OR REPLACE FUNCTION public.mw_mod(%s, %s) RETURNS %s AS ''SELECT $1 %% NULLIF($2, 0)'' LANGUAGE sql IMMUTABLE PARALLEL SAFE',
                               l, r, CASE WHEN both_int THEN CASE WHEN 'bigint' IN (l, r) THEN 'bigint' WHEN 'integer' IN (l, r) THEN 'integer' ELSE 'smallint' END ELSE 'numeric' END);
            END IF;
            EXECUTE format('CREATE OR REPLACE FUNCTION public.mw_idiv(%s, %s) RETURNS bigint AS ''SELECT trunc(public.mw_num($1)::numeric / NULLIF(public.mw_num($2)::numeric, 0))::bigint'' LANGUAGE sql IMMUTABLE PARALLEL SAFE', l, r);
        END LOOP;
    END LOOP;
EXCEPTION WHEN invalid_function_definition THEN
    RAISE NOTICE 'mw arithmetic functions already present with other signatures';
END $do$;

-- Rounding is half away from zero.
CREATE OR REPLACE FUNCTION public.mw_round(numeric, integer) RETURNS numeric AS 'SELECT round($1, $2)' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_round(numeric) RETURNS numeric AS 'SELECT round($1)' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_round(double precision, integer) RETURNS double precision AS 'SELECT round($1::numeric, $2)::double precision' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_round(double precision) RETURNS double precision AS 'SELECT round($1::numeric)::double precision' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_truncate(numeric, integer) RETURNS numeric AS 'SELECT trunc($1, $2)' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_truncate(double precision, integer) RETURNS double precision AS 'SELECT trunc($1::numeric, $2)::double precision' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_ln(double precision) RETURNS double precision AS 'SELECT CASE WHEN $1 > 0 THEN ln($1) END' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_log(double precision) RETURNS double precision AS 'SELECT CASE WHEN $1 > 0 THEN ln($1) END' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_log(double precision, double precision) RETURNS double precision AS 'SELECT CASE WHEN $1 > 0 AND $1 <> 1 AND $2 > 0 THEN ln($2) / ln($1) END' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_log2(double precision) RETURNS double precision AS 'SELECT CASE WHEN $1 > 0 THEN (ln($1) / ln(2::double precision)) END' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_log10(double precision) RETURNS double precision AS 'SELECT CASE WHEN $1 > 0 THEN log($1) END' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_sqrt(double precision) RETURNS double precision AS 'SELECT CASE WHEN $1 >= 0 THEN sqrt($1) END' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_acos(double precision) RETURNS double precision AS 'SELECT CASE WHEN $1 BETWEEN -1 AND 1 THEN acos($1) END' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_asin(double precision) RETURNS double precision AS 'SELECT CASE WHEN $1 BETWEEN -1 AND 1 THEN asin($1) END' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_atan(double precision) RETURNS double precision AS 'SELECT atan($1)' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_atan(double precision, double precision) RETURNS double precision AS 'SELECT atan2($1, $2)' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_format(numeric, integer) RETURNS text AS $$
    SELECT to_char(round($1, greatest($2, 0)), 'FM999,999,999,999,999,999,999,999,999,990' || CASE WHEN $2 > 0 THEN '.' || repeat('0', least($2, 30)) ELSE '' END)
$$ LANGUAGE sql STABLE PARALLEL SAFE;

-- --------------------------------------------------------------------------
-- Strings
-- --------------------------------------------------------------------------
CREATE OR REPLACE FUNCTION public.mw_substr(text, integer) RETURNS text AS $$
    SELECT CASE WHEN $2 > 0 THEN substr($1, $2) WHEN $2 = 0 OR -$2 > length($1) THEN '' ELSE right($1, -$2) END
$$ LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT;
CREATE OR REPLACE FUNCTION public.mw_substr(text, integer, integer) RETURNS text AS $$
    SELECT CASE WHEN $3 <= 0 OR $2 = 0 OR -$2 > length($1) THEN ''
                WHEN $2 > 0 THEN substr($1, $2, $3) ELSE left(right($1, -$2), $3) END
$$ LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT;
CREATE OR REPLACE FUNCTION public.mw_substr(bytea, integer) RETURNS bytea AS $$
    SELECT CASE WHEN $2 > 0 THEN substr($1, $2) WHEN $2 = 0 OR -$2 > length($1) THEN ''::bytea ELSE substr($1, length($1) + $2 + 1) END
$$ LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT;
CREATE OR REPLACE FUNCTION public.mw_substr(bytea, integer, integer) RETURNS bytea AS $$
    SELECT CASE WHEN $3 <= 0 OR $2 = 0 OR -$2 > length($1) THEN ''::bytea
                WHEN $2 > 0 THEN substr($1, $2, $3) ELSE substr($1, length($1) + $2 + 1, $3) END
$$ LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT;
CREATE OR REPLACE FUNCTION public.mw_left(text, integer) RETURNS text AS 'SELECT left($1, greatest($2, 0))' LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT;
CREATE OR REPLACE FUNCTION public.mw_right(text, integer) RETURNS text AS 'SELECT right($1, greatest($2, 0))' LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT;
CREATE OR REPLACE FUNCTION public.mw_left(bytea, integer) RETURNS bytea AS 'SELECT substr($1, 1, greatest($2, 0))' LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT;
CREATE OR REPLACE FUNCTION public.mw_right(bytea, integer) RETURNS bytea AS 'SELECT substr($1, greatest(length($1) - greatest($2, 0) + 1, 1))' LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT;
CREATE OR REPLACE FUNCTION public.mw_pad(text, integer, text, boolean) RETURNS text AS $$
    SELECT CASE WHEN $2 < 0 OR $2 > 67108864 THEN NULL WHEN $2 <= length($1) THEN left($1, $2) WHEN $3 = '' THEN ''
                WHEN $4 THEN lpad($1, $2, $3) ELSE rpad($1, $2, $3) END
$$ LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT;
CREATE OR REPLACE FUNCTION public.mw_lpad(text, integer, text DEFAULT ' ') RETURNS text AS 'SELECT public.mw_pad($1, $2, $3, true)' LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT;
CREATE OR REPLACE FUNCTION public.mw_rpad(text, integer, text DEFAULT ' ') RETURNS text AS 'SELECT public.mw_pad($1, $2, $3, false)' LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT;
CREATE OR REPLACE FUNCTION public.mw_locate(text, text) RETURNS bigint AS 'SELECT strpos(lower($2), lower($1))::bigint' LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT;
CREATE OR REPLACE FUNCTION public.mw_locate(text, text, integer) RETURNS bigint AS $$
    SELECT CASE WHEN $3 < 1 OR $3 > length($2) + 1 THEN 0 WHEN strpos(lower(substr($2, $3)), lower($1)) = 0 THEN 0
                ELSE strpos(lower(substr($2, $3)), lower($1)) + $3 - 1 END::bigint
$$ LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT;
CREATE OR REPLACE FUNCTION public.mw_instr(text, text) RETURNS bigint AS 'SELECT public.mw_locate($2, $1)' LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT;
CREATE OR REPLACE FUNCTION public.mw_substring_index(text, text, integer) RETURNS text AS $$
    SELECT CASE WHEN $3 = 0 OR $2 = '' OR $1 = '' THEN ''
                WHEN $3 > 0 THEN array_to_string((string_to_array($1, $2))[1:$3], $2)
                ELSE array_to_string((string_to_array($1, $2))[greatest(cardinality(string_to_array($1, $2)) + $3 + 1, 1):], $2) END
$$ LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT;
CREATE OR REPLACE FUNCTION public.mw_concat_ws(text, VARIADIC text[]) RETURNS text AS 'SELECT array_to_string($2, $1)' LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT;
CREATE OR REPLACE FUNCTION public.mw_field(text, VARIADIC text[]) RETURNS bigint AS $$
    SELECT COALESCE((SELECT i FROM generate_subscripts($2, 1) AS i WHERE lower($2[i]) = lower($1) ORDER BY i LIMIT 1), 0)::bigint
$$ LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_elt(integer, VARIADIC text[]) RETURNS text AS 'SELECT CASE WHEN $1 >= 1 THEN $2[$1] END' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_field_list(text, text[]) RETURNS bigint AS 'SELECT public.mw_field($1, VARIADIC $2)' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_elt_list(integer, text[]) RETURNS text AS 'SELECT public.mw_elt($1, VARIADIC $2)' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_concat_ws_list(text, text[]) RETURNS text AS 'SELECT public.mw_concat_ws($1, VARIADIC $2)' LANGUAGE sql IMMUTABLE PARALLEL SAFE;

-- GET_LOCK and its relatives. Like MySQL's, these locks belong to the session.
CREATE OR REPLACE FUNCTION public.mw_lock_key(text) RETURNS bigint AS 'SELECT hashtextextended(lower($1), 0)' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_get_lock(name text, timeout double precision) RETURNS integer AS $$
DECLARE until timestamptz := clock_timestamp() + make_interval(secs => LEAST(timeout, 31536000));
BEGIN
    IF name IS NULL THEN RETURN NULL; END IF;
    IF timeout < 0 THEN PERFORM pg_advisory_lock(public.mw_lock_key(name)); RETURN 1; END IF;
    LOOP
        IF pg_try_advisory_lock(public.mw_lock_key(name)) THEN RETURN 1; END IF;
        IF clock_timestamp() >= until THEN RETURN 0; END IF;
        PERFORM pg_sleep(0.02);
    END LOOP;
END $$ LANGUAGE plpgsql;
CREATE OR REPLACE FUNCTION public.mw_is_used_lock(name text) RETURNS bigint AS $$
    SELECT pid::bigint FROM pg_locks WHERE locktype = 'advisory' AND granted AND objsubid = 1 AND database = (SELECT oid FROM pg_database WHERE datname = current_database())
        AND ((classid::bigint << 32) | objid::bigint) = public.mw_lock_key(name) LIMIT 1
$$ LANGUAGE sql;
CREATE OR REPLACE FUNCTION public.mw_is_free_lock(name text) RETURNS integer AS 'SELECT CASE WHEN name IS NOT NULL THEN (public.mw_is_used_lock(name) IS NULL)::integer END' LANGUAGE sql;
CREATE OR REPLACE FUNCTION public.mw_release_lock(name text) RETURNS integer AS $$
    -- NULL if nobody holds it, 0 if another session does.
    SELECT CASE public.mw_is_used_lock(name) WHEN pg_backend_pid() THEN pg_advisory_unlock(public.mw_lock_key(name))::integer ELSE 0 * public.mw_is_used_lock(name)::integer END
$$ LANGUAGE sql;
CREATE OR REPLACE FUNCTION public.mw_release_all_locks() RETURNS bigint AS $$
DECLARE held bigint;
BEGIN
    SELECT count(*) INTO held FROM pg_locks WHERE locktype = 'advisory' AND pid = pg_backend_pid();
    PERFORM pg_advisory_unlock_all();
    RETURN held;
END $$ LANGUAGE plpgsql;
CREATE OR REPLACE FUNCTION public.mw_find_in_set(text, text) RETURNS bigint AS $$
    SELECT CASE WHEN $2 = '' THEN 0 ELSE COALESCE(array_position(string_to_array(lower($2), ','), lower($1)), 0) END::bigint
$$ LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT;
CREATE OR REPLACE FUNCTION public.mw_strcmp(text, text) RETURNS integer AS $$
    SELECT CASE WHEN lower($1) = lower($2) THEN 0 WHEN lower($1) COLLATE "C" < lower($2) COLLATE "C" THEN -1 ELSE 1 END
$$ LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT;
CREATE OR REPLACE FUNCTION public.mw_ascii(text) RETURNS integer AS $$ SELECT CASE WHEN $1 = '' THEN 0 ELSE get_byte(convert_to($1, 'UTF8'), 0) END $$ LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT;
CREATE OR REPLACE FUNCTION public.mw_char(VARIADIC integer[]) RETURNS text AS $$
    SELECT COALESCE(string_agg(chr(c), '' ORDER BY o), '') FROM unnest($1) WITH ORDINALITY AS u(c, o) WHERE c > 0
$$ LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_quote(text) RETURNS text AS $$
    SELECT CASE WHEN $1 IS NULL THEN 'NULL' ELSE '''' || replace(replace($1, '\', '\\'), '''', '\''') || '''' END
$$ LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_insert(text, integer, integer, text) RETURNS text AS $$
    SELECT CASE WHEN $2 < 1 OR $2 > length($1) THEN $1 WHEN $3 < 0 OR $2 + $3 > length($1) THEN left($1, $2 - 1) || $4
                ELSE left($1, $2 - 1) || $4 || substr($1, $2 + $3) END
$$ LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT;
CREATE OR REPLACE FUNCTION public.mw_hex(text) RETURNS text AS $$ SELECT upper(encode(convert_to($1, 'UTF8'), 'hex')) $$ LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT;
CREATE OR REPLACE FUNCTION public.mw_hex(bytea) RETURNS text AS $$ SELECT upper(encode($1, 'hex')) $$ LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT;
CREATE OR REPLACE FUNCTION public.mw_hex(bigint) RETURNS text AS $$ SELECT upper(to_hex($1)) $$ LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT;
CREATE OR REPLACE FUNCTION public.mw_hex(numeric) RETURNS text AS $$ SELECT upper(to_hex(round($1)::bigint)) $$ LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT;
CREATE OR REPLACE FUNCTION public.mw_hex(double precision) RETURNS text AS $$ SELECT upper(to_hex(round($1)::bigint)) $$ LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT;
CREATE OR REPLACE FUNCTION public.mw_unhex(text) RETURNS bytea AS $$
    SELECT CASE WHEN $1 ~ '^[0-9A-Fa-f]*$' THEN decode(CASE WHEN length($1) % 2 = 1 THEN '0' || $1 ELSE $1 END, 'hex') END
$$ LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT;
CREATE OR REPLACE FUNCTION public.mw_md5(text) RETURNS text AS 'SELECT md5($1)' LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT;
CREATE OR REPLACE FUNCTION public.mw_md5(bytea) RETURNS text AS 'SELECT md5($1)' LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT;
CREATE OR REPLACE FUNCTION public.mw_conv(text, integer, integer) RETURNS text AS $$
DECLARE digits text := '0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ'; n numeric := 0; c text; d int; out text := ''; neg boolean := false; s text := upper(trim($1));
BEGIN
    IF $1 IS NULL OR abs($2) NOT BETWEEN 2 AND 36 OR abs($3) NOT BETWEEN 2 AND 36 THEN RETURN NULL; END IF;
    IF left(s, 1) = '-' THEN neg := true; s := substr(s, 2); END IF;
    FOREACH c IN ARRAY regexp_split_to_array(s, '') LOOP
        d := strpos(digits, c) - 1;
        EXIT WHEN c = '' OR d < 0 OR d >= abs($2);
        n := n * abs($2) + d;
    END LOOP;
    IF neg AND $3 > 0 THEN n := 18446744073709551616 - n; neg := false; END IF;
    LOOP
        out := substr(digits, (n % abs($3))::int + 1, 1) || out;
        n := div(n, abs($3));
        EXIT WHEN n = 0;
    END LOOP;
    RETURN CASE WHEN neg THEN '-' ELSE '' END || out;
END $$ LANGUAGE plpgsql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_sha1(bytea) RETURNS text AS $$
DECLARE
    h0 bigint := 1732584193; h1 bigint := 4023233417; h2 bigint := 2562383102; h3 bigint := 271733878; h4 bigint := 3285377520;
    m bytea; len int := length($1); w bigint[]; a bigint; b bigint; c bigint; d bigint; e bigint; f bigint; k bigint; t bigint;
    mask bigint := 4294967295; chunk int; i int;
BEGIN
    IF $1 IS NULL THEN RETURN NULL; END IF;
    m := $1 || '\x80'::bytea || decode(repeat('00', (119 - len % 64) % 64), 'hex') || int8send(len::bigint * 8);
    FOR chunk IN 0 .. length(m) / 64 - 1 LOOP
        FOR i IN 0 .. 15 LOOP
            w[i] := (get_byte(m, chunk*64+i*4)::bigint << 24) | (get_byte(m, chunk*64+i*4+1) << 16) | (get_byte(m, chunk*64+i*4+2) << 8) | get_byte(m, chunk*64+i*4+3);
        END LOOP;
        FOR i IN 16 .. 79 LOOP
            t := w[i-3] # w[i-8] # w[i-14] # w[i-16];
            w[i] := ((t << 1) | (t >> 31)) & mask;
        END LOOP;
        a := h0; b := h1; c := h2; d := h3; e := h4;
        FOR i IN 0 .. 79 LOOP
            IF i < 20 THEN f := (b & c) | ((~b & mask) & d); k := 1518500249;
            ELSIF i < 40 THEN f := b # c # d; k := 1859775393;
            ELSIF i < 60 THEN f := (b & c) | (b & d) | (c & d); k := 2400959708;
            ELSE f := b # c # d; k := 3395469782; END IF;
            t := ((((a << 5) | (a >> 27)) & mask) + f + e + k + w[i]) & mask;
            e := d; d := c; c := ((b << 30) | (b >> 2)) & mask; b := a; a := t;
        END LOOP;
        h0 := (h0 + a) & mask; h1 := (h1 + b) & mask; h2 := (h2 + c) & mask; h3 := (h3 + d) & mask; h4 := (h4 + e) & mask;
    END LOOP;
    RETURN lpad(to_hex(h0), 8, '0') || lpad(to_hex(h1), 8, '0') || lpad(to_hex(h2), 8, '0') || lpad(to_hex(h3), 8, '0') || lpad(to_hex(h4), 8, '0');
END $$ LANGUAGE plpgsql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_sha1(text) RETURNS text AS $$ SELECT public.mw_sha1(convert_to($1, 'UTF8')) $$ LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_inet_aton(text) RETURNS bigint AS $$
    SELECT CASE WHEN $1 ~ '^\d{1,3}(\.\d{1,3}){3}$' THEN split_part($1,'.',1)::bigint*16777216 + split_part($1,'.',2)::bigint*65536 + split_part($1,'.',3)::bigint*256 + split_part($1,'.',4)::bigint END
$$ LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_inet_ntoa(bigint) RETURNS text AS $$ SELECT ($1 >> 24 & 255) || '.' || ($1 >> 16 & 255) || '.' || ($1 >> 8 & 255) || '.' || ($1 & 255) $$ LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_make_set(bigint, VARIADIC text[]) RETURNS text AS $$
    SELECT COALESCE(string_agg(v, ',' ORDER BY o) FILTER (WHERE $1 >> (o - 1)::int & 1 = 1), '') FROM unnest($2) WITH ORDINALITY AS u(v, o) WHERE o <= 64
$$ LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_export_set(bigint, text, text, text DEFAULT ',', integer DEFAULT 64) RETURNS text AS $$
    SELECT string_agg(CASE WHEN $1 >> i & 1 = 1 THEN $2 ELSE $3 END, $4 ORDER BY i) FROM generate_series(0, least($5, 64) - 1) AS i
$$ LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT;
CREATE OR REPLACE FUNCTION public.mw_crc32(bytea) RETURNS bigint AS $$
DECLARE crc bigint := 4294967295; i int;
BEGIN
    FOR i IN 0 .. length($1) - 1 LOOP
        crc := crc # get_byte($1, i);
        FOR j IN 1 .. 8 LOOP
            crc := CASE WHEN crc & 1 = 1 THEN (crc >> 1) # 3988292384 ELSE crc >> 1 END;
        END LOOP;
    END LOOP;
    RETURN crc # 4294967295;
END $$ LANGUAGE plpgsql IMMUTABLE PARALLEL SAFE STRICT;
CREATE OR REPLACE FUNCTION public.mw_crc32(text) RETURNS bigint AS $$ SELECT public.mw_crc32(convert_to($1, 'UTF8')) $$ LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT;
CREATE OR REPLACE FUNCTION public.mw_to_base64(text) RETURNS text AS $$ SELECT encode(convert_to($1, 'UTF8'), 'base64') $$ LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT;
CREATE OR REPLACE FUNCTION public.mw_to_base64(bytea) RETURNS text AS $$ SELECT encode($1, 'base64') $$ LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT;
CREATE OR REPLACE FUNCTION public.mw_from_base64(text) RETURNS bytea AS $$
BEGIN RETURN decode($1, 'base64'); EXCEPTION WHEN invalid_parameter_value THEN RETURN NULL; END $$ LANGUAGE plpgsql IMMUTABLE PARALLEL SAFE STRICT;
CREATE OR REPLACE FUNCTION public.mw_sha2(bytea, integer) RETURNS text AS $$
    SELECT CASE $2 WHEN 224 THEN encode(sha224($1), 'hex') WHEN 256 THEN encode(sha256($1), 'hex') WHEN 0 THEN encode(sha256($1), 'hex')
                   WHEN 384 THEN encode(sha384($1), 'hex') WHEN 512 THEN encode(sha512($1), 'hex') END
$$ LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT;
CREATE OR REPLACE FUNCTION public.mw_sha2(text, integer) RETURNS text AS $$ SELECT public.mw_sha2(convert_to($1, 'UTF8'), $2) $$ LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT;
CREATE OR REPLACE FUNCTION public.mw_bit_count(bigint) RETURNS bigint AS $$ SELECT bit_count($1::bit(64)) $$ LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT;
CREATE OR REPLACE FUNCTION public.mw_charset(anyelement) RETURNS text AS $$
    SELECT CASE WHEN pg_typeof($1) IN ('text'::regtype, 'varchar'::regtype) THEN 'utf8mb4' ELSE 'binary' END
$$ LANGUAGE sql STABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_regexp_replace(text, text, text) RETURNS text AS $$ SELECT regexp_replace($1, $2, $3, 'gi') $$ LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT;
CREATE OR REPLACE FUNCTION public.mw_regexp_substr(text, text) RETURNS text AS $$ SELECT COALESCE(regexp_substr($1, $2, 1, 1, 'i'), '') $$ LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT;
CREATE OR REPLACE FUNCTION public.mw_regexp_instr(text, text) RETURNS bigint AS $$ SELECT regexp_instr($1, $2, 1, 1, 0, 'i')::bigint $$ LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT;
CREATE OR REPLACE FUNCTION public.mw_regexp_like(text, text) RETURNS integer AS 'SELECT ($1 ~* $2)::integer' LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT;
CREATE OR REPLACE FUNCTION public.mw_format(double precision, integer) RETURNS text AS 'SELECT public.mw_format($1::numeric, $2)' LANGUAGE sql STABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_format(double precision, integer, text) RETURNS text AS 'SELECT public.mw_format($1::numeric, $2)' LANGUAGE sql STABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_repeat(text, integer) RETURNS text AS $$
    SELECT CASE WHEN $2 <= 0 THEN '' WHEN octet_length($1)::bigint * $2 <= 67108864 THEN repeat($1, $2) END
$$ LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT;
CREATE OR REPLACE FUNCTION public.mw_format(numeric, integer, text) RETURNS text AS 'SELECT public.mw_format($1, $2)' LANGUAGE sql STABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_sleep(double precision) RETURNS integer AS $$ BEGIN PERFORM pg_sleep($1); RETURN 0; END $$ LANGUAGE plpgsql;

-- --------------------------------------------------------------------------
-- Dates and times. NOW() is the start of the *statement*; PostgreSQL's now() is
-- the start of the transaction.
-- --------------------------------------------------------------------------
CREATE OR REPLACE FUNCTION public.mw_now(integer DEFAULT 0) RETURNS timestamp AS $$
    SELECT CASE WHEN $1 = 0 THEN date_trunc('second', statement_timestamp()::timestamp) ELSE statement_timestamp()::timestamp END
$$ LANGUAGE sql STABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_utc_now() RETURNS timestamp AS $$ SELECT date_trunc('second', statement_timestamp() AT TIME ZONE 'UTC') $$ LANGUAGE sql STABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_part(text, timestamp) RETURNS bigint AS $$
    SELECT CASE WHEN $2 = '-infinity' THEN CASE WHEN $1 NOT IN ('to_days', 'weekday', 'dayofweek', 'doy') THEN 0 END ELSE
        CASE $1 WHEN 'dayofweek' THEN extract(dow FROM $2)::bigint + 1 WHEN 'weekday' THEN extract(isodow FROM $2)::bigint - 1
                WHEN 'microsecond' THEN extract(microseconds FROM $2)::bigint % 1000000 WHEN 'second' THEN floor(extract(second FROM $2))::bigint
                WHEN 'year_month' THEN to_char($2, 'YYYYMM')::bigint WHEN 'to_days' THEN ($2::date - date '0001-01-01')::bigint + 366
                ELSE date_part($1, $2)::bigint END END
$$ LANGUAGE sql STABLE PARALLEL SAFE STRICT;
CREATE OR REPLACE FUNCTION public.mw_week(timestamp, integer DEFAULT 0) RETURNS bigint AS $$
DECLARE monday boolean := ($2 & 1) = 1; year_mode boolean := ($2 & 2) = 2; first_weekday boolean := (($2 & 4) = 4) <> (($2 & 1) = 1) ;
        d date := $1::date; jan1 date; wd int; daynr int; y int := extract(year FROM $1)::int; days int;
BEGIN
    IF $1 IS NULL THEN RETURN NULL; END IF;
    -- A port of the server's calc_week().
    first_weekday := ($2 & 4) = 4;
    IF NOT monday THEN first_weekday := NOT first_weekday; END IF;
    jan1 := make_date(y, 1, 1);
    daynr := d - jan1;
    wd := CASE WHEN monday THEN extract(isodow FROM jan1)::int - 1 ELSE extract(dow FROM jan1)::int END;
    IF extract(month FROM d) = 1 AND extract(day FROM d) <= 7 - wd THEN
        IF NOT year_mode AND ((first_weekday AND wd <> 0) OR (NOT first_weekday AND wd >= 4)) THEN RETURN 0; END IF;
        year_mode := true;
        IF (first_weekday AND wd <> 0) OR (NOT first_weekday AND wd >= 4) THEN
            y := y - 1; days := make_date(y + 1, 1, 1) - make_date(y, 1, 1);
            daynr := daynr + days; wd := (wd + 53 * 7 - days) % 7;
        END IF;
    END IF;
    IF (first_weekday AND wd <> 0) OR (NOT first_weekday AND wd >= 4) THEN days := daynr - (7 - wd); ELSE days := daynr + wd; END IF;
    IF year_mode AND days >= 52 * 7 THEN
        wd := (wd + (make_date(y + 1, 1, 1) - make_date(y, 1, 1))) % 7;
        IF (NOT first_weekday AND wd < 4) OR (first_weekday AND wd = 0) THEN RETURN 1; END IF;
    END IF;
    RETURN days / 7 + 1;
END $$ LANGUAGE plpgsql STABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_yearweek(timestamp, integer DEFAULT 0) RETURNS bigint AS $$
    SELECT (extract(year FROM $1)::bigint
            + CASE WHEN extract(month FROM $1) = 1 AND public.mw_week($1, $2 | 2) > 50 THEN -1
                   WHEN extract(month FROM $1) = 12 AND public.mw_week($1, $2 | 2) = 1 THEN 1 ELSE 0 END) * 100 + public.mw_week($1, $2 | 2)
$$ LANGUAGE sql STABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_last_day(timestamp) RETURNS date AS $$ SELECT CASE WHEN $1 <> '-infinity' THEN (date_trunc('month', $1) + interval '1 month - 1 day')::date END $$ LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_from_days(bigint) RETURNS date AS $$ SELECT date '0001-01-01' + ($1 - 366)::int $$ LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_datediff(timestamp, timestamp) RETURNS bigint AS 'SELECT ($1::date - $2::date)::bigint' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_timestampdiff(text, timestamp, timestamp) RETURNS bigint AS $$
    SELECT CASE lower($1)
        WHEN 'microsecond' THEN (extract(epoch FROM $3 - $2) * 1000000)::bigint
        WHEN 'second' THEN trunc(extract(epoch FROM $3 - $2))::bigint
        WHEN 'minute' THEN trunc(extract(epoch FROM $3 - $2) / 60)::bigint
        WHEN 'hour' THEN trunc(extract(epoch FROM $3 - $2) / 3600)::bigint
        WHEN 'day' THEN trunc(extract(epoch FROM $3 - $2) / 86400)::bigint
        WHEN 'week' THEN trunc(extract(epoch FROM $3 - $2) / 604800)::bigint
        ELSE trunc((extract(year FROM age($3, $2)) * 12 + extract(month FROM age($3, $2)))
                   / CASE lower($1) WHEN 'month' THEN 1 WHEN 'quarter' THEN 3 WHEN 'year' THEN 12 END)::bigint END
$$ LANGUAGE sql STABLE PARALLEL SAFE STRICT;
-- A TIME value, which in MySQL may be negative or exceed a day: [-][D ]hh:mm:ss[.f].
CREATE OR REPLACE FUNCTION public.mw_time_interval(text) RETURNS interval AS $$
DECLARE m text[] := regexp_match($1, '^\s*(-?)(?:(\d+)\s+)?(\d+):(\d{1,2})(?::(\d{1,2}(?:\.\d*)?))?\s*$'); n numeric;
BEGIN
    IF m IS NULL AND $1 ~ '^\s*-?\d{1,7}(\.\d*)?\s*$' THEN
        n := abs($1::numeric);
        RETURN make_interval(hours => (trunc(n) / 10000)::int, mins => (trunc(n)::int / 100) % 100, secs => (n % 100)::double precision) * CASE WHEN $1 ~ '^\s*-' THEN -1 ELSE 1 END;
    END IF;
    IF m IS NULL THEN RETURN public.mw_ts($1)::time::interval; END IF;
    RETURN make_interval(hours => COALESCE(m[2], '0')::int * 24 + m[3]::int, mins => m[4]::int, secs => COALESCE(m[5], '0')::double precision) * CASE m[1] WHEN '-' THEN -1 ELSE 1 END;
END $$ LANGUAGE plpgsql STABLE PARALLEL SAFE;
-- Adding an interval keeps a DATE a date unless the interval has a time part, and
-- returns a string for a string.
CREATE OR REPLACE FUNCTION public.mw_date_add(timestamp, interval) RETURNS timestamp AS 'SELECT $1 + $2' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_date_add(timestamptz, interval) RETURNS timestamp AS 'SELECT $1::timestamp + $2' LANGUAGE sql STABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_date_add(time, interval) RETURNS time AS 'SELECT $1 + $2' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_date_add(date, interval) RETURNS timestamp AS 'SELECT $1 + $2' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_date_add_days(date, interval) RETURNS date AS 'SELECT ($1 + $2)::date' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_date_add_days(timestamp, interval) RETURNS timestamp AS 'SELECT $1 + $2' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_date_add_days(timestamptz, interval) RETURNS timestamp AS 'SELECT $1::timestamp + $2' LANGUAGE sql STABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_date_add(text, interval) RETURNS text AS $$
    SELECT CASE WHEN $1 ~ ':' OR extract(epoch FROM $2)::bigint % 86400 <> 0 THEN public.mw_text(public.mw_ts($1) + $2)
                ELSE public.mw_text((public.mw_ts($1) + $2)::date) END
$$ LANGUAGE sql STABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_date_add_days(text, interval) RETURNS text AS $$
    SELECT CASE WHEN $1 ~ ':' THEN public.mw_text(public.mw_ts($1) + $2) ELSE public.mw_text((public.mw_ts($1) + $2)::date) END
$$ LANGUAGE sql STABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_date_add(bigint, interval) RETURNS text AS 'SELECT public.mw_date_add(public.mw_text(public.mw_ts($1)::date), $2)' LANGUAGE sql STABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_date_add_days(bigint, interval) RETURNS text AS 'SELECT public.mw_date_add($1, $2)' LANGUAGE sql STABLE PARALLEL SAFE;

-- `INTERVAL '1:30' HOUR_MINUTE`, in microseconds, or in months for YEAR_MONTH. The
-- fields may be separated by anything; missing ones are the most significant.
CREATE OR REPLACE FUNCTION public.mw_compound_interval(text, text) RETURNS double precision AS $$
DECLARE
    parts text[] := (SELECT array_agg(m[1]) FROM regexp_matches($1, '\d+', 'g') AS m);
    units text[] := CASE WHEN $2 = 'YEAR_MONTH' THEN ARRAY['YEAR','MONTH'] ELSE ARRAY['DAY','HOUR','MINUTE','SECOND','MICROSECOND'] END;
    sizes double precision[] := CASE WHEN $2 = 'YEAR_MONTH' THEN ARRAY[12, 1] ELSE ARRAY[86400e6, 3600e6, 60e6, 1e6, 1] END;
    first int := array_position(units, split_part($2, '_', 1)); last int := array_position(units, split_part($2, '_', 2));
    total double precision := 0; n int := COALESCE(cardinality(parts), 0); field text;
BEGIN
    IF $1 IS NULL OR n > last - first + 1 THEN RETURN NULL; END IF;
    FOR i IN 1 .. n LOOP
        field := parts[i];
        IF i = n AND $2 LIKE '%\_MICROSECOND' THEN field := rpad(left(field, 6), 6, '0'); END IF;
        total := total + field::double precision * sizes[last - n + i];
    END LOOP;
    RETURN CASE WHEN $1 ~ '^\s*-' THEN -total ELSE total END;
END $$ LANGUAGE plpgsql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_compound_interval(numeric, text) RETURNS double precision AS 'SELECT public.mw_compound_interval($1::text, $2)' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_addtime(timestamp, text, integer) RETURNS timestamp AS $$
    SELECT $1 + $3 * public.mw_time_interval($2)
$$ LANGUAGE sql STABLE PARALLEL SAFE STRICT;
CREATE OR REPLACE FUNCTION public.mw_addtime(time, text, integer) RETURNS text AS $$
    SELECT public.mw_text($1::interval + $3 * public.mw_time_interval($2))
$$ LANGUAGE sql STABLE PARALLEL SAFE STRICT;
CREATE OR REPLACE FUNCTION public.mw_addtime(text, text, integer) RETURNS text AS $$
    SELECT CASE WHEN $1 ~ '^\s*-?\d+:' THEN public.mw_text(public.mw_time_interval($1) + $3 * public.mw_time_interval($2))
                ELSE public.mw_text(public.mw_ts($1) + $3 * public.mw_time_interval($2)) END
$$ LANGUAGE sql STABLE PARALLEL SAFE STRICT;

CREATE OR REPLACE FUNCTION public.mw_date_format(timestamp, text) RETURNS text AS $$
DECLARE out text := ''; i int := 1; c text; n int := length($2); h int;
BEGIN
    IF $1 IS NULL OR $2 IS NULL THEN RETURN NULL; END IF;
    WHILE i <= n LOOP
        c := substr($2, i, 1);
        IF c <> '%' OR i = n THEN out := out || c; i := i + 1; CONTINUE; END IF;
        c := substr($2, i + 1, 1); i := i + 2;
        IF $1 = '-infinity' THEN
            out := out || CASE WHEN c = 'Y' THEN '0000' WHEN c IN ('m','d','H','i','s','S','y') THEN '00' WHEN c = 'T' THEN '00:00:00' ELSE '0' END;
            CONTINUE;
        END IF;
        h := extract(hour FROM $1)::int;
        out := out || CASE c
            WHEN 'Y' THEN to_char($1, 'YYYY') WHEN 'y' THEN to_char($1, 'YY') WHEN 'm' THEN to_char($1, 'MM') WHEN 'c' THEN to_char($1, 'FMMM')
            WHEN 'M' THEN to_char($1, 'FMMonth') WHEN 'b' THEN to_char($1, 'Mon') WHEN 'd' THEN to_char($1, 'DD') WHEN 'e' THEN to_char($1, 'FMDD')
            WHEN 'D' THEN to_char($1, 'FMDDth') WHEN 'j' THEN to_char($1, 'DDD') WHEN 'H' THEN to_char($1, 'HH24') WHEN 'k' THEN h::text
            WHEN 'h' THEN to_char($1, 'HH12') WHEN 'I' THEN to_char($1, 'HH12') WHEN 'l' THEN to_char($1, 'FMHH12') WHEN 'i' THEN to_char($1, 'MI')
            WHEN 's' THEN to_char($1, 'SS') WHEN 'S' THEN to_char($1, 'SS') WHEN 'f' THEN to_char($1, 'US') WHEN 'p' THEN CASE WHEN h < 12 THEN 'AM' ELSE 'PM' END
            WHEN 'r' THEN to_char($1, 'HH12:MI:SS ') || CASE WHEN h < 12 THEN 'AM' ELSE 'PM' END WHEN 'T' THEN to_char($1, 'HH24:MI:SS')
            WHEN 'W' THEN to_char($1, 'FMDay') WHEN 'a' THEN to_char($1, 'Dy') WHEN 'w' THEN extract(dow FROM $1)::int::text
            WHEN 'U' THEN lpad(public.mw_week($1, 0)::text, 2, '0') WHEN 'u' THEN lpad(public.mw_week($1, 1)::text, 2, '0')
            WHEN 'V' THEN lpad(public.mw_week($1, 2)::text, 2, '0') WHEN 'v' THEN lpad(public.mw_week($1, 3)::text, 2, '0')
            WHEN 'X' THEN (public.mw_yearweek($1, 2) / 100)::text WHEN 'x' THEN (public.mw_yearweek($1, 3) / 100)::text
            ELSE c END;
    END LOOP;
    RETURN out;
END $$ LANGUAGE plpgsql STABLE PARALLEL SAFE;

CREATE OR REPLACE FUNCTION public.mw_str_to_date(text, text) RETURNS timestamp AS $$
DECLARE f text := $2; s text := $1; i int := 1; c text; m text[]; re text; months text[] := ARRAY['jan','feb','mar','apr','may','jun','jul','aug','sep','oct','nov','dec'];
        y int := 0; mo int := 0; d int := 0; h int := 0; mi int := 0; sec double precision := 0; pm int; doy int; has_date boolean := false;
BEGIN
    IF s IS NULL OR f IS NULL THEN RETURN NULL; END IF;
    f := replace(replace(f, '%T', '%H:%i:%s'), '%r', '%h:%i:%s %p');
    WHILE i <= length(f) LOOP
        c := substr(f, i, 1);
        IF c ~ '\s' THEN s := ltrim(s); i := i + 1; CONTINUE; END IF;
        IF c <> '%' THEN
            EXIT WHEN s = '';
            IF left(ltrim(s), 1) <> c THEN RETURN NULL; END IF;
            s := substr(ltrim(s), 2); i := i + 1; CONTINUE;
        END IF;
        c := substr(f, i + 1, 1); i := i + 2; s := ltrim(s);
        EXIT WHEN s = '';
        re := CASE WHEN c = 'Y' THEN '^\d{1,4}' WHEN c IN ('M','W','b','a') THEN '^[A-Za-z]+' WHEN c = 'p' THEN '^[AaPp][Mm]' WHEN c = 'j' THEN '^\d{1,3}'
                   WHEN c = 'f' THEN '^\d{1,6}' WHEN c = 'D' THEN '^\d{1,2}(?:st|nd|rd|th)' ELSE '^\d{1,2}' END;
        m := regexp_match(s, '(' || re || ')');
        IF m IS NULL THEN RETURN NULL; END IF;
        s := substr(s, length(m[1]) + 1);
        CASE c
            WHEN 'Y' THEN y := m[1]::int; IF length(m[1]) <= 2 THEN y := y + CASE WHEN y < 70 THEN 2000 ELSE 1900 END; END IF; has_date := true;
            WHEN 'y' THEN y := m[1]::int; y := y + CASE WHEN y < 70 THEN 2000 ELSE 1900 END; has_date := true;
            WHEN 'm', 'c' THEN mo := m[1]::int; has_date := true;
            WHEN 'M', 'b' THEN mo := array_position(months, lower(left(m[1], 3))); has_date := true; IF mo IS NULL THEN RETURN NULL; END IF;
            WHEN 'd', 'e' THEN d := m[1]::int; has_date := true;
            WHEN 'D' THEN d := regexp_replace(m[1], '\D', '', 'g')::int; has_date := true;
            WHEN 'j' THEN doy := m[1]::int; has_date := true;
            WHEN 'H', 'k', 'h', 'I', 'l' THEN h := m[1]::int;
            WHEN 'i' THEN mi := m[1]::int;
            WHEN 's', 'S' THEN sec := sec + m[1]::int;
            WHEN 'f' THEN sec := sec + ('0.' || m[1])::double precision;
            WHEN 'p' THEN pm := CASE WHEN upper(m[1]) = 'PM' THEN 12 ELSE 0 END;
            ELSE NULL;
        END CASE;
    END LOOP;
    IF pm IS NOT NULL THEN h := h % 12 + pm; END IF;
    IF doy IS NOT NULL THEN RETURN make_timestamp(y, 1, 1, h, mi, sec) + make_interval(days => doy - 1); END IF;
    IF NOT has_date THEN RETURN CURRENT_DATE + make_time(h, mi, sec); END IF;
    RETURN make_timestamp(y, mo, d, h, mi, sec);
EXCEPTION WHEN datetime_field_overflow THEN RETURN NULL;
END $$ LANGUAGE plpgsql STABLE PARALLEL SAFE;

CREATE OR REPLACE FUNCTION public.mw_unix_timestamp(timestamp) RETURNS bigint AS $$
    SELECT CASE WHEN $1 = '-infinity' THEN 0 ELSE greatest(floor(extract(epoch FROM $1::timestamptz)), 0)::bigint END
$$ LANGUAGE sql STABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_unix_timestamp() RETURNS bigint AS 'SELECT floor(extract(epoch FROM statement_timestamp()))::bigint' LANGUAGE sql STABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_from_unixtime(double precision) RETURNS timestamp AS 'SELECT to_timestamp($1)::timestamp' LANGUAGE sql STABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_time_to_sec(timestamp) RETURNS bigint AS 'SELECT floor(extract(epoch FROM $1::time))::bigint' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_sec_to_time(double precision) RETURNS text AS 'SELECT public.mw_text(make_interval(secs => $1))' LANGUAGE sql STABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_timediff(timestamp, timestamp) RETURNS text AS 'SELECT public.mw_text($1 - $2)' LANGUAGE sql STABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_makedate(integer, integer) RETURNS date AS 'SELECT CASE WHEN $2 > 0 THEN make_date($1, 1, 1) + $2 - 1 END' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_maketime(integer, integer, double precision) RETURNS text AS $$ SELECT CASE WHEN $2 BETWEEN 0 AND 59 AND $3 >= 0 AND $3 < 60 THEN public.mw_text(make_interval(hours => $1, mins => CASE WHEN $1 < 0 THEN -$2 ELSE $2 END, secs => CASE WHEN $1 < 0 THEN -$3 ELSE $3 END)) END $$ LANGUAGE sql STABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_period_add(integer, integer) RETURNS bigint AS $$
    SELECT to_char(to_date(CASE WHEN $1 < 10000 THEN (CASE WHEN $1 / 100 < 70 THEN 200000 ELSE 190000 END + $1)::text ELSE $1::text END, 'YYYYMM') + make_interval(months => $2), 'YYYYMM')::bigint
$$ LANGUAGE sql STABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_period_diff(integer, integer) RETURNS bigint AS $$
    SELECT ((p1 / 100 * 12 + p1 % 100) - (p2 / 100 * 12 + p2 % 100))::bigint FROM (SELECT
        CASE WHEN $1 < 10000 THEN CASE WHEN $1 / 100 < 70 THEN 200000 ELSE 190000 END + $1 ELSE $1 END AS p1,
        CASE WHEN $2 < 10000 THEN CASE WHEN $2 / 100 < 70 THEN 200000 ELSE 190000 END + $2 ELSE $2 END AS p2) s
$$ LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_convert_tz(timestamp, text, text) RETURNS timestamp AS $$
BEGIN
    -- PostgreSQL reads '+02:00' as a POSIX offset, with the sign reversed.
    RETURN ($1 AT TIME ZONE CASE WHEN $2 ~ '^[-+]' THEN translate($2, '+-', '-+') WHEN $2 = 'SYSTEM' THEN current_setting('TimeZone') ELSE $2 END)
               AT TIME ZONE CASE WHEN $3 ~ '^[-+]' THEN translate($3, '+-', '-+') WHEN $3 = 'SYSTEM' THEN current_setting('TimeZone') ELSE $3 END;
EXCEPTION WHEN invalid_parameter_value THEN RETURN NULL;
END $$ LANGUAGE plpgsql STABLE PARALLEL SAFE;

-- Backs `ON UPDATE CURRENT_TIMESTAMP`: the named columns take the current time when
-- an UPDATE changes the row without assigning them.
CREATE OR REPLACE FUNCTION public.mw_on_update_timestamp() RETURNS trigger AS $$
DECLARE col text; changed jsonb := '{}';
BEGIN
    IF NEW IS NOT DISTINCT FROM OLD THEN RETURN NEW; END IF;
    FOREACH col IN ARRAY TG_ARGV LOOP
        IF to_jsonb(NEW) -> col IS NOT DISTINCT FROM to_jsonb(OLD) -> col THEN
            changed := changed || jsonb_build_object(col, statement_timestamp()::timestamp);
        END IF;
    END LOOP;
    RETURN jsonb_populate_record(NEW, changed);
END $$ LANGUAGE plpgsql;

-- --------------------------------------------------------------------------
-- JSON
-- --------------------------------------------------------------------------
CREATE OR REPLACE FUNCTION public.mw_json(text) RETURNS jsonb AS $$ BEGIN RETURN $1::jsonb; EXCEPTION WHEN invalid_text_representation THEN RETURN NULL; END $$ LANGUAGE plpgsql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_json(jsonb) RETURNS jsonb AS 'SELECT $1' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_json(json) RETURNS jsonb AS 'SELECT $1::jsonb' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_json_path(text) RETURNS text[] AS $$
    SELECT COALESCE(array_agg(COALESCE(m[1], m[2], m[3]) ORDER BY o), '{}')
    FROM regexp_matches($1, '\.\s*"([^"]*)"|\.\s*([^.\[\s"]+)|\[\s*(\d+)\s*\]', 'g') WITH ORDINALITY AS r(m, o)
$$ LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT;
CREATE OR REPLACE FUNCTION public.mw_json_extract(jsonb, VARIADIC text[]) RETURNS jsonb AS $$
    SELECT CASE WHEN cardinality($2) = 1 AND position('*' IN $2[1]) = 0 THEN $1 #> public.mw_json_path($2[1])
                ELSE (SELECT jsonb_agg(v ORDER BY o, i) FROM unnest($2) WITH ORDINALITY AS p(path, o),
                      LATERAL jsonb_path_query($1, ('lax ' || path)::jsonpath) WITH ORDINALITY AS q(v, i)) END
$$ LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_json_unquote(jsonb) RETURNS text AS $$ SELECT CASE WHEN jsonb_typeof($1) = 'null' THEN 'null' ELSE $1 #>> '{}' END $$ LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_json_unquote(text) RETURNS text AS $$ SELECT CASE WHEN $1 ~ '^".*"$' THEN COALESCE(public.mw_json($1) #>> '{}', $1) ELSE $1 END $$ LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_json_length(jsonb, text DEFAULT '$') RETURNS bigint AS $$
    SELECT CASE jsonb_typeof(j) WHEN 'array' THEN jsonb_array_length(j) WHEN 'object' THEN (SELECT count(*) FROM jsonb_object_keys(j)) ELSE CASE WHEN j IS NULL THEN NULL ELSE 1 END END::bigint
    FROM (SELECT $1 #> public.mw_json_path($2) AS j) s
$$ LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_json_type(jsonb) RETURNS text AS $$
    SELECT CASE jsonb_typeof($1) WHEN 'number' THEN CASE WHEN ($1 #>> '{}') ~ '[.eE]' THEN 'DOUBLE' ELSE 'INTEGER' END ELSE upper(jsonb_typeof($1)) END
$$ LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_json_valid(text) RETURNS integer AS $$ SELECT CASE WHEN $1 IS NULL THEN NULL WHEN public.mw_json($1) IS NULL THEN 0 ELSE 1 END $$ LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_json_valid(jsonb) RETURNS integer AS 'SELECT CASE WHEN $1 IS NOT NULL THEN 1 END' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_json_contains(jsonb, jsonb, text DEFAULT '$') RETURNS integer AS 'SELECT ($1 #> public.mw_json_path($3) @> $2)::integer' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_json_keys(jsonb, text DEFAULT '$') RETURNS jsonb AS $$
    SELECT CASE WHEN jsonb_typeof($1 #> public.mw_json_path($2)) = 'object' THEN (SELECT COALESCE(jsonb_agg(k), '[]') FROM jsonb_object_keys($1 #> public.mw_json_path($2)) k) END
$$ LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_json_set(jsonb, text, jsonb, text) RETURNS jsonb AS $$
    SELECT CASE WHEN $1 IS NULL THEN NULL
                WHEN $4 = 'insert' AND $1 #> public.mw_json_path($2) IS NOT NULL THEN $1
                WHEN $4 = 'replace' AND $1 #> public.mw_json_path($2) IS NULL THEN $1
                ELSE jsonb_set($1, public.mw_json_path($2), COALESCE($3, 'null'), true) END
$$ LANGUAGE sql IMMUTABLE PARALLEL SAFE;
CREATE OR REPLACE FUNCTION public.mw_json_remove(jsonb, text) RETURNS jsonb AS 'SELECT $1 #- public.mw_json_path($2)' LANGUAGE sql IMMUTABLE PARALLEL SAFE;
