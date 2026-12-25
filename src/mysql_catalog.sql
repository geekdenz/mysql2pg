-- MySQL's view of the PostgreSQL catalog, and the DDL that keeps it accurate.
--
-- Several MySQL types share one PostgreSQL type, so what a client declared cannot be
-- worked out afterwards: `enum('a','b')` is stored as text. Applications that compare
-- the schema they find with the one they want would then "fix" the same column on
-- every start. The declaration is therefore kept as JSON in the comment of the column,
-- index or table it belongs to, prefixed `mysql2pg:`.
--
-- Installed together with mysql_compat.sql.

CREATE SCHEMA IF NOT EXISTS mysql2pg;

CREATE OR REPLACE FUNCTION public.mw_meta(text) RETURNS jsonb AS $$ SELECT CASE WHEN $1 LIKE 'mysql2pg:%' THEN substr($1, 10)::jsonb END $$ LANGUAGE sql IMMUTABLE;
CREATE OR REPLACE FUNCTION public.mw_comment(text) RETURNS text AS $$ SELECT CASE WHEN $1 LIKE 'mysql2pg:%' THEN COALESCE(substr($1, 10)::jsonb ->> 'comment', '') ELSE COALESCE($1, '') END $$ LANGUAGE sql IMMUTABLE;

-- The table a statement names, or MySQL's "table doesn't exist".
CREATE OR REPLACE FUNCTION public.mw_table(text, text) RETURNS oid AS $$
DECLARE found oid := to_regclass(CASE WHEN $1 IS NULL THEN '' ELSE quote_ident($1) || '.' END || quote_ident($2));
BEGIN
    IF found IS NULL THEN RAISE EXCEPTION 'Table ''%.%'' doesn''t exist', COALESCE($1, current_schema()), $2 USING ERRCODE = 'undefined_table'; END IF;
    RETURN found;
END $$ LANGUAGE plpgsql STABLE;

-- The declared type, or for a column created some other way, the closest MySQL one.
CREATE OR REPLACE FUNCTION public.mw_column_type(rel oid, att smallint) RETURNS text AS $$
    SELECT COALESCE(public.mw_meta(col_description(rel, att)) ->> 'type',
        CASE WHEN f = 'integer' THEN 'int(11)' WHEN f = 'smallint' THEN 'smallint(6)' WHEN f = 'bigint' THEN 'bigint(20)'
             WHEN f = 'boolean' THEN 'tinyint(1)' WHEN f = 'text' THEN 'mediumtext' WHEN f = 'character varying' THEN 'varchar(255)'
             WHEN f = 'double precision' THEN 'double' WHEN f = 'real' THEN 'float' WHEN f = 'bytea' THEN 'blob' WHEN f IN ('json', 'jsonb') THEN 'json'
             WHEN f LIKE 'character varying%' THEN replace(f, 'character varying', 'varchar') WHEN f LIKE 'character%' THEN replace(f, 'character', 'char')
             WHEN f = 'numeric' THEN 'decimal(65,30)' WHEN f LIKE 'numeric%' THEN replace(f, 'numeric', 'decimal')
             WHEN f LIKE 'timestamp%' THEN 'datetime' WHEN f LIKE 'time%' THEN 'time' ELSE f END)
    FROM (SELECT format_type(atttypid, atttypmod) AS f FROM pg_attribute WHERE attrelid = rel AND attnum = att) t
$$ LANGUAGE sql STABLE;

-- PostgreSQL reports a default as a typed expression, MySQL as the bare value.
CREATE OR REPLACE FUNCTION public.mw_default_value(expr text) RETURNS text AS $$
    SELECT CASE WHEN expr LIKE 'nextval(%' OR expr LIKE 'NULL::%' THEN NULL
                WHEN expr ~ '^(public\.)?mw_now\(' THEN 'CURRENT_TIMESTAMP' || COALESCE('(' || substring(expr FROM '\((\d+)') || ')', '')
                WHEN expr ~ '^''.*''(::[a-z0-9_ ,()"]+)?$' THEN
                    CASE WHEN expr ~ '^''-infinity''' THEN CASE WHEN expr ~ '::date$' THEN '0000-00-00' ELSE '0000-00-00 00:00:00' END
                         ELSE replace(substring(expr FROM '^''(.*)''(?:::[a-z0-9_ ,()"]+)?$'), '''''', '''') END
                ELSE regexp_replace(expr, '::[a-z0-9_ ,()"]+$', '') END
$$ LANGUAGE sql IMMUTABLE;

CREATE OR REPLACE FUNCTION public.mw_index_meta(idx oid) RETURNS jsonb AS $$ SELECT public.mw_meta(obj_description(idx, 'pg_class')) $$ LANGUAGE sql STABLE;

-- Index names are per table in MySQL but per schema in PostgreSQL, so indexes are
-- created with the table's name in front. This is the name the client knows.
CREATE OR REPLACE FUNCTION public.mw_index_name(idx oid) RETURNS text AS $$
    SELECT CASE WHEN i.indisprimary THEN 'PRIMARY'
                ELSE COALESCE(public.mw_index_meta(idx) ->> 'name',
                              CASE WHEN starts_with(c.relname, lower(t.relname) || '_') AND length(c.relname) > length(t.relname) + 1
                                   THEN substr(c.relname, length(t.relname) + 2) ELSE c.relname END) END
    FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid JOIN pg_class t ON t.oid = i.indrelid WHERE i.indexrelid = idx
$$ LANGUAGE sql STABLE;

-- One row per index column, with the declared prefix length.
CREATE OR REPLACE FUNCTION public.mw_index_columns(idx oid) RETURNS TABLE (seq bigint, name text, sub_part bigint) AS $$
    SELECT o, m.c ->> 0, (m.c ->> 1)::bigint FROM jsonb_array_elements(public.mw_index_meta(idx) -> 'columns') WITH ORDINALITY AS m(c, o)
    UNION ALL
    SELECT k.o, COALESCE(a.attname::text, substring(pg_get_indexdef(idx, k.o::int, true) FROM '"?([A-Za-z0-9_]+)"?[,)]')), substring(pg_get_indexdef(idx, k.o::int, true) FROM ', (\d+)\)')::bigint
    FROM pg_index i, LATERAL unnest(i.indkey) WITH ORDINALITY AS k(att, o) LEFT JOIN pg_attribute a ON a.attrelid = (SELECT indrelid FROM pg_index WHERE indexrelid = idx) AND a.attnum = k.att AND k.att > 0
    WHERE i.indexrelid = idx AND public.mw_index_meta(idx) -> 'columns' IS NULL
$$ LANGUAGE sql STABLE;

CREATE OR REPLACE FUNCTION public.mw_is_text_type(text) RETURNS boolean AS $$ SELECT $1 ~ '^(char|varchar|tinytext|text|mediumtext|longtext|enum|set)' $$ LANGUAGE sql IMMUTABLE;

CREATE OR REPLACE FUNCTION public.mw_table_collation(rel oid) RETURNS text AS $$ SELECT COALESCE(public.mw_meta(obj_description(rel, 'pg_class')) ->> 'collation', 'utf8mb4_general_ci') $$ LANGUAGE sql STABLE;

CREATE OR REPLACE FUNCTION public.mw_foreign_key_rule("char") RETURNS text AS $$ SELECT CASE $1 WHEN 'c' THEN 'CASCADE' WHEN 'n' THEN 'SET NULL' WHEN 'd' THEN 'SET DEFAULT' WHEN 'r' THEN 'RESTRICT' ELSE 'NO ACTION' END $$ LANGUAGE sql IMMUTABLE;

-- --------------------------------------------------------------------------
-- information_schema as MySQL has it
-- --------------------------------------------------------------------------
CREATE OR REPLACE VIEW mysql2pg.columns AS
SELECT 'def'::text AS table_catalog, n.nspname::text AS table_schema, c.relname::text AS table_name, a.attname::text AS column_name,
       -- Not row_number(): a window function would keep conditions on the table from
       -- being applied before the rest of this view is worked out for every table.
       (SELECT count(*) FROM pg_attribute p WHERE p.attrelid = c.oid AND p.attnum BETWEEN 1 AND a.attnum AND NOT p.attisdropped) AS ordinal_position,
       CASE WHEN a.attidentity = '' AND a.attgenerated = '' THEN public.mw_default_value(pg_get_expr(d.adbin, d.adrelid)) END AS column_default,
       CASE WHEN a.attnotnull THEN 'NO' ELSE 'YES' END AS is_nullable,
       substring(t.column_type FROM '^[a-z]+') AS data_type,
       CASE WHEN t.column_type ~ '^(var)?(char|binary)\(' THEN substring(t.column_type FROM '\((\d+)')::bigint
            WHEN t.column_type ~ '^tiny(text|blob)' THEN 255 WHEN t.column_type ~ '^(text|blob)' THEN 65535
            WHEN t.column_type ~ '^medium(text|blob)' THEN 16777215 WHEN t.column_type ~ '^long(text|blob)' THEN 4294967295 END AS character_maximum_length,
       CASE WHEN t.column_type ~ '^(var)?char\(' THEN 4 * substring(t.column_type FROM '\((\d+)')::bigint
            WHEN t.column_type ~ '^(var)?binary\(' THEN substring(t.column_type FROM '\((\d+)')::bigint
            WHEN t.column_type ~ '^tiny(text|blob)' THEN 255 WHEN t.column_type ~ '^(text|blob)' THEN 65535
            WHEN t.column_type ~ '^medium(text|blob)' THEN 16777215 WHEN t.column_type ~ '^long(text|blob)' THEN 4294967295 END AS character_octet_length,
       CASE substring(t.column_type FROM '^[a-z]+') WHEN 'tinyint' THEN 3 WHEN 'smallint' THEN 5 WHEN 'mediumint' THEN 7 WHEN 'int' THEN 10
            WHEN 'bigint' THEN CASE WHEN t.column_type LIKE '%unsigned%' THEN 20 ELSE 19 END WHEN 'float' THEN 12 WHEN 'double' THEN 22
            WHEN 'decimal' THEN substring(t.column_type FROM '\((\d+)')::bigint END AS numeric_precision,
       CASE WHEN t.column_type ~ '^[a-z]*int' THEN 0 WHEN t.column_type ~ '^decimal' THEN COALESCE(substring(t.column_type FROM ',(\d+)')::bigint, 0) END AS numeric_scale,
       CASE WHEN t.column_type ~ '^(datetime|timestamp|time)' THEN COALESCE(substring(t.column_type FROM '\((\d+)')::bigint, 0) END AS datetime_precision,
       CASE WHEN public.mw_is_text_type(t.column_type) THEN split_part(COALESCE(m.meta ->> 'collation', public.mw_table_collation(c.oid)), '_', 1) END AS character_set_name,
       CASE WHEN public.mw_is_text_type(t.column_type) THEN COALESCE(m.meta ->> 'collation', public.mw_table_collation(c.oid)) END AS collation_name,
       t.column_type,
       CASE WHEN EXISTS (SELECT 1 FROM pg_index i WHERE i.indrelid = c.oid AND i.indisprimary AND a.attnum = ANY (i.indkey)) THEN 'PRI'
            WHEN EXISTS (SELECT 1 FROM pg_index i WHERE i.indrelid = c.oid AND i.indisunique AND i.indnatts = 1 AND i.indkey[0] = a.attnum) THEN 'UNI'
            WHEN EXISTS (SELECT 1 FROM pg_index i, LATERAL public.mw_index_columns(i.indexrelid) k WHERE i.indrelid = c.oid AND k.seq = 1 AND k.name = a.attname) THEN 'MUL'
            ELSE '' END AS column_key,
       CASE WHEN a.attidentity <> '' OR pg_get_expr(d.adbin, d.adrelid) LIKE 'nextval(%' THEN 'auto_increment'
            WHEN (m.meta ->> 'on_update')::boolean THEN 'on update CURRENT_TIMESTAMP'
            WHEN a.attgenerated <> '' THEN 'STORED GENERATED' ELSE '' END AS extra,
       'select,insert,update,references'::text AS privileges,
       public.mw_comment(col_description(c.oid, a.attnum)) AS column_comment,
       CASE WHEN a.attgenerated <> '' THEN pg_get_expr(d.adbin, d.adrelid) ELSE '' END AS generation_expression,
       NULL::bigint AS srs_id
FROM pg_attribute a
JOIN pg_class c ON c.oid = a.attrelid AND c.relkind IN ('r', 'p', 'v', 'm', 'f')
JOIN pg_namespace n ON n.oid = c.relnamespace AND n.nspname NOT IN ('pg_catalog', 'pg_toast', 'mysql2pg')
LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
CROSS JOIN LATERAL (SELECT public.mw_column_type(c.oid, a.attnum) AS column_type) t
CROSS JOIN LATERAL (SELECT public.mw_meta(col_description(c.oid, a.attnum)) AS meta) m
WHERE a.attnum > 0 AND NOT a.attisdropped
ORDER BY n.nspname, c.relname, a.attnum;

CREATE OR REPLACE VIEW mysql2pg.statistics AS
SELECT 'def'::text AS table_catalog, n.nspname::text AS table_schema, c.relname::text AS table_name, CASE WHEN i.indisunique THEN 0 ELSE 1 END AS non_unique,
       n.nspname::text AS index_schema, public.mw_index_name(i.indexrelid) AS index_name, k.seq AS seq_in_index, k.name AS column_name, 'A'::text AS collation,
       GREATEST(c.reltuples, 0)::bigint AS cardinality, k.sub_part, NULL::text AS packed, CASE WHEN a.attnotnull THEN '' ELSE 'YES' END AS nullable,
       COALESCE(public.mw_index_meta(i.indexrelid) ->> 'kind', 'BTREE') AS index_type, ''::text AS comment,
       COALESCE(public.mw_index_meta(i.indexrelid) ->> 'comment', '') AS index_comment, 'YES'::text AS is_visible, NULL::text AS expression
FROM pg_index i
JOIN pg_class c ON c.oid = i.indrelid
JOIN pg_namespace n ON n.oid = c.relnamespace AND n.nspname NOT IN ('pg_catalog', 'pg_toast', 'information_schema')
CROSS JOIN LATERAL public.mw_index_columns(i.indexrelid) k
LEFT JOIN pg_attribute a ON a.attrelid = c.oid AND a.attname = k.name;

CREATE OR REPLACE VIEW mysql2pg.tables AS
SELECT 'def'::text AS table_catalog, n.nspname::text AS table_schema, c.relname::text AS table_name,
       CASE WHEN n.nspname = 'information_schema' THEN 'SYSTEM VIEW' WHEN c.relkind IN ('v', 'm') THEN 'VIEW' ELSE 'BASE TABLE' END AS table_type,
       CASE WHEN c.relkind NOT IN ('v', 'm') THEN 'InnoDB' END AS engine, 10::bigint AS version, 'Dynamic'::text AS row_format,
       GREATEST(c.reltuples, 0)::bigint AS table_rows, 0::bigint AS avg_row_length, pg_table_size(c.oid)::bigint AS data_length, 0::bigint AS max_data_length,
       pg_indexes_size(c.oid)::bigint AS index_length, 0::bigint AS data_free,
       (SELECT COALESCE(pg_sequence_last_value(d.objid::regclass) + 1, 1) FROM pg_depend d JOIN pg_class s ON s.oid = d.objid AND s.relkind = 'S' WHERE d.refobjid = c.oid AND d.refobjsubid > 0 AND d.deptype IN ('a', 'i') LIMIT 1) AS auto_increment,
       NULL::timestamp AS create_time, NULL::timestamp AS update_time, NULL::timestamp AS check_time,
       CASE WHEN c.relkind NOT IN ('v', 'm') THEN public.mw_table_collation(c.oid) END AS table_collation, NULL::bigint AS checksum, ''::text AS create_options,
       CASE WHEN c.relkind IN ('v', 'm') THEN 'VIEW' ELSE public.mw_comment(obj_description(c.oid, 'pg_class')) END AS table_comment
FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f') AND n.nspname NOT IN ('pg_catalog', 'pg_toast', 'mysql2pg') AND NOT pg_is_other_temp_schema(n.oid) AND c.relpersistence <> 't';

CREATE OR REPLACE VIEW mysql2pg.schemata AS
SELECT 'def'::text AS catalog_name, nspname::text AS schema_name, 'utf8mb4'::text AS default_character_set_name, 'utf8mb4_general_ci'::text AS default_collation_name, NULL::text AS sql_path
FROM pg_namespace WHERE nspname NOT LIKE 'pg\_%' AND nspname <> 'mysql2pg';

CREATE OR REPLACE VIEW mysql2pg.key_column_usage AS
SELECT 'def'::text AS constraint_catalog, s.table_schema AS constraint_schema, s.index_name AS constraint_name, 'def'::text AS table_catalog, s.table_schema, s.table_name, s.column_name,
       s.seq_in_index AS ordinal_position, NULL::bigint AS position_in_unique_constraint, NULL::text AS referenced_table_schema, NULL::text AS referenced_table_name, NULL::text AS referenced_column_name
FROM mysql2pg.statistics s WHERE s.non_unique = 0
UNION ALL
SELECT 'def', n.nspname, f.conname, 'def', n.nspname, c.relname, a.attname, k.o, k.o, rn.nspname, rc.relname, ra.attname
FROM pg_constraint f JOIN pg_class c ON c.oid = f.conrelid JOIN pg_namespace n ON n.oid = c.relnamespace JOIN pg_class rc ON rc.oid = f.confrelid JOIN pg_namespace rn ON rn.oid = rc.relnamespace
CROSS JOIN LATERAL unnest(f.conkey, f.confkey) WITH ORDINALITY AS k(att, ratt, o)
JOIN pg_attribute a ON a.attrelid = f.conrelid AND a.attnum = k.att JOIN pg_attribute ra ON ra.attrelid = f.confrelid AND ra.attnum = k.ratt
WHERE f.contype = 'f' AND f.conparentid = 0;

CREATE OR REPLACE VIEW mysql2pg.referential_constraints AS
SELECT 'def'::text AS constraint_catalog, n.nspname::text AS constraint_schema, f.conname::text AS constraint_name, 'def'::text AS unique_constraint_catalog, rn.nspname::text AS unique_constraint_schema,
       public.mw_index_name(f.conindid) AS unique_constraint_name, 'NONE'::text AS match_option, public.mw_foreign_key_rule(f.confupdtype) AS update_rule, public.mw_foreign_key_rule(f.confdeltype) AS delete_rule,
       c.relname::text AS table_name, rc.relname::text AS referenced_table_name
FROM pg_constraint f JOIN pg_class c ON c.oid = f.conrelid JOIN pg_namespace n ON n.oid = c.relnamespace JOIN pg_class rc ON rc.oid = f.confrelid JOIN pg_namespace rn ON rn.oid = rc.relnamespace
WHERE f.contype = 'f' AND f.conparentid = 0;

CREATE OR REPLACE VIEW mysql2pg.table_constraints AS
SELECT DISTINCT 'def'::text AS constraint_catalog, constraint_schema, constraint_name, table_schema, table_name,
       CASE WHEN referenced_table_name IS NOT NULL THEN 'FOREIGN KEY' WHEN constraint_name = 'PRIMARY' THEN 'PRIMARY KEY' ELSE 'UNIQUE' END AS constraint_type, 'YES'::text AS enforced
FROM mysql2pg.key_column_usage;

CREATE OR REPLACE FUNCTION public.mw_mysql_literal(text) RETURNS text AS $$ SELECT '''' || replace(replace($1, '\', '\\'), '''', '''''') || '''' $$ LANGUAGE sql IMMUTABLE;

CREATE OR REPLACE FUNCTION public.mw_show_create_view(rel oid) RETURNS text AS $$
    SELECT 'CREATE ALGORITHM=UNDEFINED DEFINER=' || chr(96) || 'root' || chr(96) || '@' || chr(96) || '%' || chr(96) || ' SQL SECURITY DEFINER VIEW ' || chr(96) || relname || chr(96)
           || ' AS ' || rtrim(btrim(pg_get_viewdef(oid)), ';')
    FROM pg_class WHERE oid = rel AND relkind IN ('v', 'm')
$$ LANGUAGE sql STABLE;

CREATE OR REPLACE VIEW mysql2pg.views AS
SELECT 'def'::text AS table_catalog, n.nspname::text AS table_schema, c.relname::text AS table_name, rtrim(btrim(pg_get_viewdef(c.oid)), ';') AS view_definition,
       'NONE'::text AS check_option, 'YES'::text AS is_updatable, 'root@%'::text AS definer, 'DEFINER'::text AS security_type, 'utf8mb4'::text AS character_set_client, 'utf8mb4_general_ci'::text AS collation_connection
FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE c.relkind IN ('v', 'm') AND n.nspname NOT IN ('pg_catalog', 'information_schema', 'mysql2pg');

CREATE OR REPLACE VIEW mysql2pg.engines AS
SELECT * FROM (VALUES ('InnoDB'::text, 'DEFAULT'::text, 'Supports transactions, row-level locking, and foreign keys'::text, 'YES'::text, 'YES'::text, 'YES'::text),
                      ('MyISAM', 'YES', 'Accepted, stored like InnoDB', 'NO', 'NO', 'NO'), ('MEMORY', 'YES', 'Accepted, stored like InnoDB', 'NO', 'NO', 'NO')) AS e(engine, support, comment, transactions, xa, savepoints);

CREATE OR REPLACE VIEW mysql2pg.plugins AS
SELECT * FROM (VALUES ('mysql_native_password'::text, '1.0'::text, 'ACTIVE'::text, 'AUTHENTICATION'::text, NULL::text, 'GPL'::text), ('InnoDB', '1.0', 'ACTIVE', 'STORAGE ENGINE', NULL, 'GPL')) AS p(plugin_name, plugin_version, plugin_status, plugin_type, plugin_library, plugin_license);

CREATE OR REPLACE VIEW mysql2pg.processlist AS
SELECT pid::bigint AS id, 'root'::text AS "user", COALESCE(host(client_addr) || ':' || client_port, 'localhost') AS host, NULL::text AS db, CASE WHEN state = 'active' THEN 'Query' ELSE 'Sleep' END AS command,
       GREATEST(extract(epoch FROM now() - state_change), 0)::bigint AS time, COALESCE(wait_event, '')::text AS state, CASE WHEN state = 'active' THEN query END AS info
FROM pg_stat_activity WHERE datname = current_database() AND backend_type = 'client backend';

CREATE OR REPLACE VIEW mysql2pg.character_sets AS
SELECT * FROM (VALUES ('utf8mb4'::text, 'utf8mb4_general_ci'::text, 'UTF-8 Unicode'::text, 4::bigint), ('utf8', 'utf8_general_ci', 'UTF-8 Unicode', 3), ('latin1', 'latin1_swedish_ci', 'cp1252 West European', 1), ('binary', 'binary', 'Binary pseudo charset', 1)) AS c(character_set_name, default_collate_name, description, maxlen);

CREATE OR REPLACE VIEW mysql2pg.collations AS
SELECT * FROM (VALUES ('utf8mb4_general_ci'::text, 'utf8mb4'::text, 45::bigint, 'Yes'::text, 'Yes'::text, 1::bigint), ('utf8mb4_unicode_ci', 'utf8mb4', 224, '', 'Yes', 8), ('utf8mb4_bin', 'utf8mb4', 46, '', 'Yes', 1),
                      ('utf8_general_ci', 'utf8', 33, 'Yes', 'Yes', 1), ('latin1_swedish_ci', 'latin1', 8, 'Yes', 'Yes', 1), ('binary', 'binary', 63, 'Yes', 'Yes', 1)) AS c(collation_name, character_set_name, id, is_default, is_compiled, sortlen);

-- MySQL's own versions of these cannot be created here, so there are none to list.
-- PostgreSQL's would mean nothing to the client.
CREATE OR REPLACE VIEW mysql2pg.triggers AS
SELECT NULL::text AS trigger_catalog, NULL::text AS trigger_schema, NULL::text AS trigger_name, NULL::text AS event_manipulation, NULL::text AS event_object_catalog, NULL::text AS event_object_schema, NULL::text AS event_object_table,
       NULL::bigint AS action_order, NULL::text AS action_condition, NULL::text AS action_statement, NULL::text AS action_orientation, NULL::text AS action_timing, NULL::text AS created, NULL::text AS sql_mode, NULL::text AS definer WHERE false;
CREATE OR REPLACE VIEW mysql2pg.routines AS
SELECT NULL::text AS specific_name, NULL::text AS routine_catalog, NULL::text AS routine_schema, NULL::text AS routine_name, NULL::text AS routine_type, NULL::text AS data_type, NULL::text AS dtd_identifier, NULL::text AS routine_body,
       NULL::text AS routine_definition, NULL::text AS is_deterministic, NULL::text AS sql_data_access, NULL::text AS security_type, NULL::timestamp AS created, NULL::timestamp AS last_altered, NULL::text AS sql_mode, NULL::text AS routine_comment, NULL::text AS definer WHERE false;
CREATE OR REPLACE VIEW mysql2pg.parameters AS
SELECT NULL::text AS specific_catalog, NULL::text AS specific_schema, NULL::text AS specific_name, NULL::bigint AS ordinal_position, NULL::text AS parameter_mode, NULL::text AS parameter_name, NULL::text AS data_type, NULL::text AS dtd_identifier, NULL::text AS routine_type WHERE false;
CREATE OR REPLACE VIEW mysql2pg.events AS
SELECT NULL::text AS event_catalog, NULL::text AS event_schema, NULL::text AS event_name, NULL::text AS definer, NULL::text AS event_definition, NULL::text AS event_type, NULL::text AS status WHERE false;
CREATE OR REPLACE VIEW mysql2pg.partitions AS
SELECT table_catalog, table_schema, table_name, NULL::text AS partition_name, NULL::text AS subpartition_name, NULL::bigint AS partition_ordinal_position, NULL::text AS partition_method, NULL::text AS partition_expression,
       NULL::text AS partition_description, table_rows, avg_row_length, data_length, index_length FROM mysql2pg.tables WHERE table_type = 'BASE TABLE';

-- Whoever can connect may do everything as far as MySQL's privileges go; PostgreSQL's
-- own, those of the middleware's role, still apply.
CREATE OR REPLACE VIEW mysql2pg.user_privileges AS
SELECT quote_literal('root') || '@' || quote_literal('%') AS grantee, 'def'::text AS table_catalog, p::text AS privilege_type, 'YES'::text AS is_grantable
FROM unnest(ARRAY['SELECT', 'INSERT', 'UPDATE', 'DELETE', 'CREATE', 'DROP', 'REFERENCES', 'INDEX', 'ALTER', 'CREATE TEMPORARY TABLES', 'LOCK TABLES', 'CREATE VIEW', 'SHOW VIEW']) AS p;
CREATE OR REPLACE VIEW mysql2pg.schema_privileges AS SELECT NULL::text AS grantee, NULL::text AS table_catalog, NULL::text AS table_schema, NULL::text AS privilege_type, NULL::text AS is_grantable WHERE false;
CREATE OR REPLACE VIEW mysql2pg.table_privileges AS SELECT NULL::text AS grantee, NULL::text AS table_catalog, NULL::text AS table_schema, NULL::text AS table_name, NULL::text AS privilege_type, NULL::text AS is_grantable WHERE false;

-- SHOW CREATE TABLE, in MySQL's dialect so that it can be replayed.
CREATE OR REPLACE FUNCTION public.mw_show_create_table(rel oid) RETURNS text AS $$
DECLARE lines text; tail text; bt text := chr(96); in_schema text; in_table text;
BEGIN
    -- As values, so that the view is only worked out for this table.
    SELECT n.nspname, c.relname INTO in_schema, in_table FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE c.oid = rel;
    SELECT string_agg(line, E',\n' ORDER BY part, ord) INTO lines FROM (
        SELECT 1 AS part, c.ordinal_position AS ord,
               '  ' || bt || c.column_name || bt || ' ' || c.column_type
               || CASE WHEN c.collation_name <> public.mw_table_collation(rel) THEN ' CHARACTER SET ' || c.character_set_name || ' COLLATE ' || c.collation_name ELSE '' END
               || CASE WHEN c.is_nullable = 'NO' THEN ' NOT NULL' WHEN c.data_type = 'timestamp' THEN ' NULL' ELSE '' END
               || CASE WHEN c.extra = 'auto_increment' THEN ' AUTO_INCREMENT'
                       WHEN c.column_default IS NULL THEN CASE WHEN c.is_nullable = 'YES' AND c.data_type !~ '(text|blob)$' THEN ' DEFAULT NULL' ELSE '' END
                       WHEN c.column_default ~* '^current_timestamp' OR (c.column_default ~ '^-?[0-9.]+$' AND c.data_type ~ 'int|decimal|float|double') THEN ' DEFAULT ' || c.column_default
                       ELSE ' DEFAULT ' || public.mw_mysql_literal(c.column_default) END
               || CASE WHEN c.extra LIKE 'on update%' THEN ' ' || upper(split_part(c.extra, ' ', 1) || ' ' || split_part(c.extra, ' ', 2)) || ' CURRENT_TIMESTAMP' ELSE '' END
               || CASE WHEN c.column_comment <> '' THEN ' COMMENT ' || public.mw_mysql_literal(c.column_comment) ELSE '' END AS line
        FROM mysql2pg.columns c WHERE c.table_schema = in_schema AND c.table_name = in_table
        UNION ALL
        SELECT 2, CASE WHEN i.indisprimary THEN 0 WHEN i.indisunique THEN 1 ELSE 2 END * 1000000000::bigint + i.indexrelid::bigint % 1000000000,
               '  ' || CASE WHEN i.indisprimary THEN 'PRIMARY KEY' ELSE CASE WHEN i.indisunique THEN 'UNIQUE ' WHEN public.mw_index_meta(i.indexrelid) ->> 'kind' = 'FULLTEXT' THEN 'FULLTEXT ' ELSE '' END || 'KEY ' || bt || public.mw_index_name(i.indexrelid) || bt END
               || ' (' || (SELECT string_agg(bt || k.name || bt || COALESCE('(' || k.sub_part || ')', ''), ',' ORDER BY k.seq) FROM public.mw_index_columns(i.indexrelid) k) || ')'
        FROM pg_index i WHERE i.indrelid = rel
        UNION ALL
        SELECT 3, f.oid::bigint, '  CONSTRAINT ' || bt || f.conname || bt || ' FOREIGN KEY ('
               || (SELECT string_agg(bt || a.attname || bt, ', ' ORDER BY k.o) FROM unnest(f.conkey) WITH ORDINALITY k(att, o) JOIN pg_attribute a ON a.attrelid = f.conrelid AND a.attnum = k.att) || ') REFERENCES ' || bt || r.relname || bt || ' ('
               || (SELECT string_agg(bt || a.attname || bt, ', ' ORDER BY k.o) FROM unnest(f.confkey) WITH ORDINALITY k(att, o) JOIN pg_attribute a ON a.attrelid = f.confrelid AND a.attnum = k.att) || ')'
               || CASE WHEN f.confdeltype IN ('a', 'r') THEN '' ELSE ' ON DELETE ' || public.mw_foreign_key_rule(f.confdeltype) END || CASE WHEN f.confupdtype IN ('a', 'r') THEN '' ELSE ' ON UPDATE ' || public.mw_foreign_key_rule(f.confupdtype) END
        FROM pg_constraint f JOIN pg_class r ON r.oid = f.confrelid WHERE f.conrelid = rel AND f.contype = 'f'
    ) parts;
    SELECT CASE WHEN t.auto_increment > 1 THEN ' AUTO_INCREMENT=' || t.auto_increment ELSE '' END || ' DEFAULT CHARSET=' || split_part(t.table_collation, '_', 1) || ' COLLATE=' || t.table_collation
           || CASE WHEN t.table_comment <> '' THEN ' COMMENT=' || public.mw_mysql_literal(t.table_comment) ELSE '' END
    INTO tail FROM (SELECT public.mw_table_collation(rel) AS table_collation, public.mw_comment(obj_description(rel, 'pg_class')) AS table_comment,
        (SELECT COALESCE(pg_sequence_last_value(d.objid::regclass) + 1, 1) FROM pg_depend d JOIN pg_class s ON s.oid = d.objid AND s.relkind = 'S' WHERE d.refobjid = rel AND d.refobjsubid > 0 AND d.deptype IN ('a', 'i') LIMIT 1) AS auto_increment) t;
    RETURN 'CREATE TABLE ' || bt || (SELECT relname FROM pg_class WHERE oid = rel) || bt || E' (\n' || lines || E'\n) ENGINE=InnoDB' || COALESCE(tail, '');
END $$ LANGUAGE plpgsql STABLE;

-- --------------------------------------------------------------------------
-- DDL support. Procedures, because a CALL returns no rows to the client.
-- --------------------------------------------------------------------------

-- (Re)creates the trigger behind ON UPDATE CURRENT_TIMESTAMP from the declarations.
CREATE OR REPLACE PROCEDURE public.mw_sync_on_update(rel regclass) AS $$
DECLARE cols text;
BEGIN
    SELECT string_agg(quote_literal(attname), ', ' ORDER BY attnum) INTO cols FROM pg_attribute
    WHERE attrelid = rel AND attnum > 0 AND NOT attisdropped AND (public.mw_meta(col_description(rel, attnum)) ->> 'on_update')::boolean;
    IF EXISTS (SELECT 1 FROM pg_trigger WHERE tgrelid = rel AND tgname = 'mw_on_update') THEN EXECUTE format('DROP TRIGGER mw_on_update ON %s', rel); END IF;
    IF cols IS NOT NULL THEN EXECUTE format('CREATE TRIGGER mw_on_update BEFORE UPDATE ON %s FOR EACH ROW EXECUTE FUNCTION public.mw_on_update_timestamp(%s)', rel, cols); END IF;
END $$ LANGUAGE plpgsql;

-- Records declarations: {"table": {...}, "columns": {name: {...}}, "indexes": {pg name: {...}}}.
-- `keep` leaves existing ones alone, for CREATE TABLE IF NOT EXISTS on a table that does.
CREATE OR REPLACE PROCEDURE public.mw_declare(tbl text, decl jsonb, keep boolean) AS $$
DECLARE rel regclass := tbl::regclass; item record;
BEGIN
    IF decl -> 'table' IS NOT NULL AND NOT (keep AND obj_description(rel, 'pg_class') IS NOT NULL) THEN
        EXECUTE format('COMMENT ON TABLE %s IS %L', rel, 'mysql2pg:' || (COALESCE(public.mw_meta(obj_description(rel, 'pg_class')), '{}') || (decl -> 'table'))::text);
    END IF;
    FOR item IN SELECT a.attname, a.attnum, e.value FROM jsonb_each(decl -> 'columns') e JOIN pg_attribute a ON a.attrelid = rel AND a.attname = e.key AND NOT a.attisdropped LOOP
        IF NOT (keep AND col_description(rel, item.attnum) IS NOT NULL) THEN EXECUTE format('COMMENT ON COLUMN %s.%I IS %L', rel, item.attname, 'mysql2pg:' || item.value::text); END IF;
    END LOOP;
    FOR item IN SELECT i.indexrelid::regclass AS idx, e.value FROM jsonb_each(decl -> 'indexes') e JOIN pg_index i ON i.indrelid = rel JOIN pg_class c ON c.oid = i.indexrelid AND c.relname = left(e.key, 63) LOOP
        EXECUTE format('COMMENT ON INDEX %s IS %L', item.idx, 'mysql2pg:' || item.value::text);
    END LOOP;
    IF decl::text LIKE '%"on_update"%' OR EXISTS (SELECT 1 FROM pg_trigger WHERE tgrelid = rel AND tgname = 'mw_on_update') THEN CALL public.mw_sync_on_update(rel); END IF;
END $$ LANGUAGE plpgsql;

CREATE OR REPLACE PROCEDURE public.mw_rename_column(tbl text, old_name text, new_name text) AS $$
DECLARE rel regclass := tbl::regclass; item record;
BEGIN
    IF old_name = new_name THEN RETURN; END IF;
    EXECUTE format('ALTER TABLE %s RENAME COLUMN %I TO %I', rel, old_name, new_name);
    FOR item IN SELECT indexrelid::regclass AS idx, public.mw_index_meta(indexrelid) AS meta FROM pg_index WHERE indrelid = rel LOOP
        IF item.meta -> 'columns' IS NOT NULL THEN
            EXECUTE format('COMMENT ON INDEX %s IS %L', item.idx, 'mysql2pg:' || jsonb_set(item.meta, '{columns}',
                (SELECT jsonb_agg(CASE WHEN c ->> 0 = old_name THEN jsonb_build_array(new_name, c -> 1) ELSE c END ORDER BY o) FROM jsonb_array_elements(item.meta -> 'columns') WITH ORDINALITY x(c, o)))::text);
        END IF;
    END LOOP;
    CALL public.mw_sync_on_update(rel);
END $$ LANGUAGE plpgsql;

-- MODIFY / CHANGE COLUMN: brings a column to a complete new definition.
CREATE OR REPLACE PROCEDURE public.mw_modify_column(tbl text, col text, new_type text, converted text, not_null boolean, new_default text, auto_increment boolean, implicit_default text, checks text[]) AS $$
DECLARE rel regclass := tbl::regclass; att pg_attribute; item text; current_default text;
BEGIN
    SELECT * INTO att FROM pg_attribute WHERE attrelid = rel AND attname = col AND NOT attisdropped;
    IF NOT FOUND THEN RAISE EXCEPTION 'column "%" of relation "%" does not exist', col, rel USING ERRCODE = 'undefined_column'; END IF;
    -- Range and ENUM checks belong to the old type.
    FOR item IN SELECT conname FROM pg_constraint WHERE conrelid = rel AND contype = 'c' AND conkey = ARRAY[att.attnum] AND conname ~ '_check\d*$' LOOP
        EXECUTE format('ALTER TABLE %s DROP CONSTRAINT %I', rel, item);
    END LOOP;
    IF att.attidentity <> '' AND NOT auto_increment THEN EXECUTE format('ALTER TABLE %s ALTER COLUMN %I DROP IDENTITY', rel, col); END IF;
    SELECT pg_get_expr(adbin, adrelid) INTO current_default FROM pg_attrdef WHERE adrelid = rel AND adnum = att.attnum;
    IF current_default IS NOT NULL AND NOT (auto_increment AND current_default LIKE 'nextval(%') THEN EXECUTE format('ALTER TABLE %s ALTER COLUMN %I DROP DEFAULT', rel, col); END IF;
    -- Rewriting the table is expensive; skip it when only attributes change.
    IF format_type(att.atttypid, att.atttypmod) <> public.mw_canonical_type(new_type) THEN
        EXECUTE format('ALTER TABLE %s ALTER COLUMN %I TYPE %s USING %s', rel, col, new_type, converted);
    END IF;
    IF not_null AND NOT att.attnotnull THEN
        IF implicit_default IS NOT NULL THEN EXECUTE format('UPDATE %s SET %I = %s WHERE %I IS NULL', rel, col, implicit_default, col); END IF;
        EXECUTE format('ALTER TABLE %s ALTER COLUMN %I SET NOT NULL', rel, col);
    ELSIF NOT not_null AND att.attnotnull AND NOT EXISTS (SELECT 1 FROM pg_index WHERE indrelid = rel AND indisprimary AND att.attnum = ANY (indkey)) THEN
        EXECUTE format('ALTER TABLE %s ALTER COLUMN %I DROP NOT NULL', rel, col);
    END IF;
    IF new_default IS NOT NULL THEN EXECUTE format('ALTER TABLE %s ALTER COLUMN %I SET DEFAULT %s', rel, col, new_default); END IF;
    IF auto_increment AND att.attidentity = '' AND COALESCE(current_default, '') NOT LIKE 'nextval(%' THEN
        IF NOT att.attnotnull AND NOT not_null THEN EXECUTE format('ALTER TABLE %s ALTER COLUMN %I SET NOT NULL', rel, col); END IF;
        EXECUTE format('ALTER TABLE %s ALTER COLUMN %I ADD GENERATED BY DEFAULT AS IDENTITY', rel, col);
        EXECUTE format('SELECT setval(pg_get_serial_sequence(%L, %L), COALESCE(max(%I), 0) + 1, false) FROM %s', rel::text, col, col, rel);
    END IF;
    FOREACH item IN ARRAY checks LOOP EXECUTE format('ALTER TABLE %s ADD %s', rel, item); END LOOP;
END $$ LANGUAGE plpgsql;

-- PostgreSQL's own spelling of a type name.
CREATE OR REPLACE FUNCTION public.mw_canonical_type(name text) RETURNS text AS $$
DECLARE result text;
BEGIN
    DROP TABLE IF EXISTS pg_temp.mw_type_probe;
    EXECUTE format('CREATE TEMPORARY TABLE mw_type_probe (x %s)', name);
    SELECT format_type(atttypid, atttypmod) INTO result FROM pg_attribute WHERE attrelid = 'pg_temp.mw_type_probe'::regclass AND attnum = 1;
    DROP TABLE pg_temp.mw_type_probe;
    RETURN result;
END $$ LANGUAGE plpgsql;

-- The index a client knows as `name`, however it came to be called in PostgreSQL.
CREATE OR REPLACE FUNCTION public.mw_find_index(rel regclass, name text) RETURNS oid AS $$
DECLARE found oid;
BEGIN
    SELECT i.indexrelid INTO found FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid
    WHERE i.indrelid = rel AND (lower(public.mw_index_name(i.indexrelid)) = lower(name) OR lower(c.relname) = lower(name))
    ORDER BY lower(public.mw_index_name(i.indexrelid)) = lower(name) DESC LIMIT 1;
    IF found IS NULL THEN RAISE EXCEPTION 'Can''t DROP ''%''; check that column/key exists', name USING ERRCODE = 'undefined_object'; END IF;
    RETURN found;
END $$ LANGUAGE plpgsql STABLE;

CREATE OR REPLACE PROCEDURE public.mw_drop_index(tbl text, name text) AS $$
DECLARE rel regclass := tbl::regclass; idx regclass := public.mw_find_index(tbl::regclass, name); con text;
BEGIN
    SELECT conname INTO con FROM pg_constraint WHERE conindid = idx AND conrelid = rel AND contype IN ('p', 'u');
    IF con IS NOT NULL THEN EXECUTE format('ALTER TABLE %s DROP CONSTRAINT %I', rel, con); ELSE EXECUTE format('DROP INDEX %s', idx); END IF;
END $$ LANGUAGE plpgsql;

-- The indexes carry the table's name, which has to be free for the next table of it.
CREATE OR REPLACE PROCEDURE public.mw_rename_table(tbl text, new_name text) AS $$
DECLARE rel regclass := tbl::regclass; idx record; renamed text; prefix text := lower(regexp_replace(new_name, '[^A-Za-z0-9_]', '_', 'g')) || '_';
BEGIN
    FOR idx IN
        SELECT i.indexrelid::regclass AS id, c.relname, public.mw_index_name(i.indexrelid) AS name, lower(regexp_replace(t.relname, '[^A-Za-z0-9_]', '_', 'g')) || '_' AS old_prefix, public.mw_index_meta(i.indexrelid) AS meta
        FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid JOIN pg_class t ON t.oid = i.indrelid
        WHERE i.indrelid = rel AND NOT i.indisprimary AND starts_with(c.relname, lower(regexp_replace(t.relname, '[^A-Za-z0-9_]', '_', 'g')) || '_')
    LOOP
        renamed := prefix || substr(idx.relname, length(idx.old_prefix) + 1);
        IF length(renamed) > 63 THEN renamed := left(renamed, 54) || '_' || left(md5(renamed), 8); END IF;
        IF idx.meta ->> 'name' IS NULL THEN
            EXECUTE format('COMMENT ON INDEX %s IS %L', idx.id, 'mysql2pg:' || (COALESCE(idx.meta, '{}') || jsonb_build_object('name', idx.name))::text);
        END IF;
        EXECUTE format('ALTER INDEX %s RENAME TO %I', idx.id, renamed);
    END LOOP;
    EXECUTE format('ALTER TABLE %s RENAME TO %I', rel, new_name);
END $$ LANGUAGE plpgsql;

CREATE OR REPLACE PROCEDURE public.mw_rename_index(tbl text, old_name text, new_name text, pg_name text) AS $$
DECLARE idx regclass := public.mw_find_index(tbl::regclass, old_name); meta jsonb := COALESCE(public.mw_index_meta(idx), '{}');
BEGIN
    EXECUTE format('COMMENT ON INDEX %s IS %L', idx, 'mysql2pg:' || (meta || jsonb_build_object('name', new_name))::text);
    EXECUTE format('ALTER INDEX %s RENAME TO %I', idx, left(pg_name, 63));
END $$ LANGUAGE plpgsql;

-- MySQL indexes every foreign key; without one, deleting a referenced row scans.
CREATE OR REPLACE PROCEDURE public.mw_index_foreign_key(tbl text, name text, pg_name text, cols text[]) AS $$
DECLARE rel regclass := tbl::regclass;
BEGIN
    IF EXISTS (SELECT 1 FROM pg_index i WHERE i.indrelid = rel AND cols = (SELECT array_agg(k.name ORDER BY k.seq) FROM public.mw_index_columns(i.indexrelid) k WHERE k.seq <= cardinality(cols) AND k.sub_part IS NULL)) THEN RETURN; END IF;
    IF EXISTS (SELECT 1 FROM pg_class c JOIN pg_class t ON t.relnamespace = c.relnamespace AND t.oid = rel WHERE c.relname = left(pg_name, 63)) THEN RETURN; END IF;
    EXECUTE format('CREATE INDEX %I ON %s (%s)', left(pg_name, 63), rel, (SELECT string_agg(quote_ident(c), ', ' ORDER BY o) FROM unnest(cols) WITH ORDINALITY x(c, o)));
    CALL public.mw_declare(tbl, jsonb_build_object('indexes', jsonb_build_object(pg_name, jsonb_build_object('name', name))), false);
END $$ LANGUAGE plpgsql;

-- CREATE TABLE t (declared columns) SELECT ...
CREATE OR REPLACE PROCEDURE public.mw_create_select(target text, query text) AS $$
DECLARE col record; names text := '';
BEGIN
    DROP TABLE IF EXISTS pg_temp.mw_selected;
    EXECUTE 'CREATE TEMPORARY TABLE mw_selected AS ' || query;
    FOR col IN SELECT a.attname, format_type(a.atttypid, a.atttypmod) AS type, t.attname IS NOT NULL AS declared, format_type(t.atttypid, t.atttypmod) AS target_type
               FROM pg_attribute a LEFT JOIN pg_attribute t ON t.attrelid = target::regclass AND t.attname = a.attname AND NOT t.attisdropped
               WHERE a.attrelid = 'pg_temp.mw_selected'::regclass AND a.attnum > 0 ORDER BY a.attnum LOOP
        IF NOT col.declared THEN
            EXECUTE format('ALTER TABLE %s ADD COLUMN %I %s', target, col.attname, col.type);
        END IF;
        names := names || CASE WHEN names = '' THEN '' ELSE ', ' END || quote_ident(col.attname);
    END LOOP;
    EXECUTE format('INSERT INTO %s (%s) SELECT %s FROM pg_temp.mw_selected', target, names, names);
    DROP TABLE pg_temp.mw_selected;
END $$ LANGUAGE plpgsql;

CREATE OR REPLACE PROCEDURE public.mw_set_auto_increment(tbl text, value bigint) AS $$
DECLARE seq text;
BEGIN
    SELECT pg_get_serial_sequence(tbl, attname) INTO seq FROM pg_attribute a LEFT JOIN pg_attrdef d ON d.adrelid = attrelid AND d.adnum = attnum
    WHERE attrelid = tbl::regclass AND attnum > 0 AND NOT attisdropped AND (attidentity <> '' OR pg_get_expr(d.adbin, d.adrelid) LIKE 'nextval(%') LIMIT 1;
    IF seq IS NOT NULL THEN PERFORM setval(seq::regclass, GREATEST(value, 1), false); END IF;
END $$ LANGUAGE plpgsql;

-- --------------------------------------------------------------------------
-- Views outlive their tables in MySQL: they are invalid while a table is missing and
-- work again once it is back, which is what restoring a dump over an existing schema
-- relies on. PostgreSQL has to drop them, so their definitions are kept here.
-- --------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS mysql2pg.invalid_views (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY, schema_name text NOT NULL, view_name text NOT NULL, definition text NOT NULL
);

CREATE OR REPLACE PROCEDURE public.mw_drop(kind text, names text[], if_exists boolean) AS $$
DECLARE name text; rel oid; rels oid[] := '{}'; missing text[] := '{}'; path text := current_setting('search_path'); bad text; parts text[];
BEGIN
    FOREACH name IN ARRAY names LOOP
        rel := to_regclass(name);
        parts := parse_ident(name);
        IF kind = 'VIEW' AND rel IS NULL THEN
            DELETE FROM mysql2pg.invalid_views WHERE view_name = parts[cardinality(parts)] AND schema_name = CASE WHEN cardinality(parts) > 1 THEN parts[1] ELSE current_schema() END;
            IF FOUND THEN CONTINUE; END IF;
        END IF;
        IF rel IS NULL THEN missing := missing || name;
        ELSIF (SELECT relkind = 'v' FROM pg_class WHERE oid = rel) <> (kind = 'VIEW') THEN
            RAISE EXCEPTION '% is not a %', name, lower(kind) USING ERRCODE = 'wrong_object_type';
        ELSE rels := rels || rel; END IF;
    END LOOP;
    IF cardinality(missing) > 0 AND NOT if_exists THEN
        RAISE EXCEPTION '% % does not exist', lower(kind), array_to_string(missing, ', ') USING ERRCODE = 'undefined_table';
    END IF;
    IF cardinality(rels) = 0 THEN RETURN; END IF;
    SELECT string_agg(conname, ', ') INTO bad FROM pg_constraint WHERE contype = 'f' AND confrelid = ANY (rels) AND conrelid <> ALL (rels);
    IF bad IS NOT NULL THEN
        RAISE EXCEPTION 'Cannot drop table referenced by a foreign key constraint: %', bad USING ERRCODE = 'dependent_objects_still_exist';
    END IF;
    -- With an empty path every name in the definitions is written out in full.
    PERFORM set_config('search_path', 'pg_catalog', true);
    INSERT INTO mysql2pg.invalid_views (schema_name, view_name, definition)
    WITH RECURSIVE dependent(view, depth) AS (
        SELECT r.ev_class, 1 FROM pg_depend d JOIN pg_rewrite r ON r.oid = d.objid
        WHERE d.classid = 'pg_rewrite'::regclass AND d.refclassid = 'pg_class'::regclass AND d.refobjid = ANY (rels) AND r.ev_class <> ALL (rels)
        UNION
        SELECT r.ev_class, p.depth + 1 FROM dependent p JOIN pg_depend d ON d.refobjid = p.view AND d.refclassid = 'pg_class'::regclass
        JOIN pg_rewrite r ON r.oid = d.objid AND d.classid = 'pg_rewrite'::regclass WHERE r.ev_class <> p.view AND p.depth < 50
    )
    SELECT n.nspname, c.relname, rtrim(pg_get_viewdef(c.oid), ';')
           || COALESCE((SELECT ' WITH ' || upper(split_part(o, '=', 2)) || ' CHECK OPTION' FROM unnest(c.reloptions) o WHERE o LIKE 'check_option=%'), '')
    FROM (SELECT view, max(depth) AS depth FROM dependent GROUP BY view) v JOIN pg_class c ON c.oid = v.view AND c.relkind = 'v' JOIN pg_namespace n ON n.oid = c.relnamespace
    ORDER BY v.depth, c.oid;
    PERFORM set_config('search_path', path, true);
    EXECUTE format('DROP %s %s CASCADE', kind, (SELECT string_agg(format('%I.%I', n.nspname, c.relname), ', ') FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE c.oid = ANY (rels)));
END $$ LANGUAGE plpgsql;

-- Brings back the views that have everything they need again.
CREATE OR REPLACE PROCEDURE public.mw_restore_views() AS $$
DECLARE v record;
BEGIN
    FOR v IN SELECT * FROM mysql2pg.invalid_views ORDER BY id LOOP
        BEGIN
            IF to_regclass(format('%I.%I', v.schema_name, v.view_name)) IS NULL THEN
                EXECUTE format('CREATE VIEW %I.%I AS %s', v.schema_name, v.view_name, v.definition);
            END IF;
            DELETE FROM mysql2pg.invalid_views WHERE id = v.id;
        EXCEPTION WHEN OTHERS THEN NULL;
        END;
    END LOOP;
END $$ LANGUAGE plpgsql;

-- ANALYZE TABLE, from within the query that reports its outcome.
CREATE OR REPLACE FUNCTION public.mw_analyze(rel text) RETURNS text AS $$
BEGIN
    EXECUTE format('ANALYZE %s', rel::regclass);
    RETURN 'OK';
END
$$ LANGUAGE plpgsql;
