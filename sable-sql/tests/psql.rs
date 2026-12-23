//! The queries that `psql` sends for its commands, as version 16 and 17 write them for a server
//! of version 16. They are taken from its source, and `psql` itself does not run here.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use sable_kv::EngineOptions;
use sable_sql::{Database, QueryResult};

/// Runs `test` with two tables and an index.
fn with_db(name: &str, test: impl FnOnce(&Database)) {
    let dir = std::env::temp_dir().join(format!("sable_psql_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let db = Database::open(&dir, EngineOptions::default()).unwrap();
    db.execute(
        "CREATE TABLE people (
             id BIGINT PRIMARY KEY,
             email TEXT UNIQUE,
             score DOUBLE PRECISION NOT NULL DEFAULT 1.5,
             tags TEXT[]
         );
         CREATE TABLE people2 (a BIGINT);
         CREATE INDEX by_score ON people (score, id);",
    )
    .unwrap();
    test(&db);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Runs one query and returns its rows as text, with `|` between columns and `-` for NULL.
fn rows(db: &Database, sql: &str) -> Vec<String> {
    let mut results = db.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let QueryResult::Rows { rows, .. } = results.pop().unwrap() else {
        panic!("no rows: {sql}");
    };
    rows.iter()
        .map(|r| {
            let fields = r.iter().map(|v| v.to_pg_text().unwrap_or("-".into()));
            fields.collect::<Vec<_>>().join("|")
        })
        .collect()
}

/// `\d`, `\dt` and `\di`, whose queries differ in the kinds of relations and in `extra` parts.
fn list(kinds: &str, columns: &str, joins: &str, condition: &str) -> String {
    format!(
        "SELECT n.nspname as \"Schema\",
  c.relname as \"Name\",
  CASE c.relkind WHEN 'r' THEN 'table' WHEN 'v' THEN 'view' WHEN 'm' THEN 'materialized view' WHEN 'i' THEN 'index' WHEN 'S' THEN 'sequence' WHEN 't' THEN 'TOAST table' WHEN 'f' THEN 'foreign table' WHEN 'p' THEN 'partitioned table' WHEN 'I' THEN 'partitioned index' END as \"Type\",
  pg_catalog.pg_get_userbyid(c.relowner) as \"Owner\"{columns}
FROM pg_catalog.pg_class c
     LEFT JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
     LEFT JOIN pg_catalog.pg_am am ON am.oid = c.relam{joins}
WHERE c.relkind IN ({kinds})
{condition}
ORDER BY 1,2;"
    )
}

const NOT_SYSTEM: &str = "      AND n.nspname <> 'pg_catalog'
      AND n.nspname !~ '^pg_toast'
      AND n.nspname <> 'information_schema'
  AND pg_catalog.pg_table_is_visible(c.oid)";

#[test]
fn relations_are_listed() {
    with_db("lists", |db| {
        let tables = ["public|people|table|sable", "public|people2|table|sable"];
        assert_eq!(
            rows(db, &list("'r','p','v','m','S','f',''", "", "", NOT_SYSTEM)),
            tables
        );
        assert_eq!(rows(db, &list("'r','p',''", "", "", NOT_SYSTEM)), tables);
        // `\dt people`
        let named = "  AND c.relname OPERATOR(pg_catalog.~) '^(people)$' COLLATE pg_catalog.default
  AND pg_catalog.pg_table_is_visible(c.oid)";
        assert_eq!(
            rows(db, &list("'r','p','t','s',''", "", "", named)),
            tables[..1]
        );
        // `\dt public.*2`
        let in_schema =
            "  AND c.relname OPERATOR(pg_catalog.~) '^(.*2)$' COLLATE pg_catalog.default
  AND n.nspname OPERATOR(pg_catalog.~) '^(public)$' COLLATE pg_catalog.default";
        assert_eq!(
            rows(db, &list("'r','p','t','s',''", "", "", in_schema)),
            tables[1..]
        );
        // `\dt+`. How much space a table takes is not known.
        let columns = ",
  CASE c.relpersistence WHEN 'p' THEN 'permanent' WHEN 't' THEN 'temporary' WHEN 'u' THEN 'unlogged' END as \"Persistence\",
  am.amname as \"Access method\",
  pg_catalog.pg_size_pretty(pg_catalog.pg_table_size(c.oid)) as \"Size\",
  pg_catalog.obj_description(c.oid, 'pg_class') as \"Description\"";
        assert_eq!(
            rows(db, &list("'r','p',''", columns, "", NOT_SYSTEM)),
            tables.map(|t| format!("{t}|permanent|heap|-|-"))
        );
        // `\di`
        let joins = "
     LEFT JOIN pg_catalog.pg_index i ON i.indexrelid = c.oid
     LEFT JOIN pg_catalog.pg_class c2 ON i.indrelid = c2.oid";
        let indexes = list(
            "'i','I',''",
            ",\n  c2.relname as \"Table\"",
            joins,
            NOT_SYSTEM,
        );
        assert_eq!(
            rows(db, &indexes),
            [
                "public|__uniq_people_email|index|sable|people",
                "public|by_score|index|sable|people",
                "public|people_pkey|index|sable|people",
            ]
        );
    });
}

#[test]
fn schemas_databases_and_roles_are_listed() {
    with_db("others", |db| {
        // `\dn`
        let sql = "SELECT n.nspname AS \"Name\",
  pg_catalog.pg_get_userbyid(n.nspowner) AS \"Owner\"
FROM pg_catalog.pg_namespace n
WHERE n.nspname !~ '^pg_' AND n.nspname <> 'information_schema'
ORDER BY 1;";
        assert_eq!(rows(db, sql), ["public|sable"]);
        // `\dn+ public`, and what it asks for after that
        let sql = r#"SELECT n.nspname AS "Name",
  pg_catalog.pg_get_userbyid(n.nspowner) AS "Owner",
  CASE WHEN pg_catalog.array_length(n.nspacl, 1) = 0 THEN '(none)' ELSE pg_catalog.array_to_string(n.nspacl, E'\n') END AS "Access privileges",
  pg_catalog.obj_description(n.oid, 'pg_namespace') AS "Description"
FROM pg_catalog.pg_namespace n
WHERE n.nspname OPERATOR(pg_catalog.~) '^(public)$' COLLATE pg_catalog.default
ORDER BY 1;"#;
        assert_eq!(rows(db, sql), ["public|sable|-|-"]);
        let sql = "SELECT pubname
FROM pg_catalog.pg_publication p
     JOIN pg_catalog.pg_publication_namespace pn ON p.oid = pn.pnpubid
     JOIN pg_catalog.pg_namespace n ON n.oid = pn.pnnspid
WHERE n.nspname = 'public'
ORDER BY 1";
        assert_eq!(rows(db, sql), [""; 0]);

        // `\l+`
        let sql = r"SELECT
  d.datname as Name,
  pg_catalog.pg_get_userbyid(d.datdba) as Owner,
  pg_catalog.pg_encoding_to_char(d.encoding) as Encoding,
  CASE d.datlocprovider WHEN 'b' THEN 'builtin' WHEN 'c' THEN 'libc' WHEN 'i' THEN 'icu' END AS Locale_Provider,
  d.datcollate as Collate,
  d.datctype as Ctype,
  d.daticulocale as ICU_Locale,
  d.daticurules as ICU_Rules,
  CASE WHEN pg_catalog.array_length(d.datacl, 1) = 0 THEN '(none)' ELSE pg_catalog.array_to_string(d.datacl, E'\n') END AS Access_privileges,
  CASE WHEN pg_catalog.has_database_privilege(d.datname, 'CONNECT')
       THEN pg_catalog.pg_size_pretty(pg_catalog.pg_database_size(d.datname))
       ELSE 'No Access'
  END as Size,
  t.spcname as Tablespace,
  pg_catalog.shobj_description(d.oid, 'pg_database') as Description
FROM pg_catalog.pg_database d
  JOIN pg_catalog.pg_tablespace t on d.dattablespace = t.oid
ORDER BY 1;";
        assert_eq!(
            rows(db, sql),
            ["sable|sable|UTF8|libc|C|C|-|-|-|-|pg_default|-"]
        );

        // `\du`, first of version 16 and then of the ones before
        let sql = "SELECT r.rolname, r.rolsuper, r.rolinherit,
  r.rolcreaterole, r.rolcreatedb, r.rolcanlogin,
  r.rolconnlimit, r.rolvaliduntil
, r.rolreplication
, r.rolbypassrls
FROM pg_catalog.pg_roles r
WHERE r.rolname !~ '^pg_'
ORDER BY 1;";
        assert_eq!(rows(db, sql), ["sable|f|t|f|f|t|-1|-|f|f"]);
        let sql = "SELECT r.rolname, r.rolsuper, r.rolinherit,
  r.rolcreaterole, r.rolcreatedb, r.rolcanlogin,
  r.rolconnlimit, r.rolvaliduntil,
  ARRAY(SELECT b.rolname
        FROM pg_catalog.pg_auth_members m
        JOIN pg_catalog.pg_roles b ON (m.roleid = b.oid)
        WHERE m.member = r.oid) as memberof
, pg_catalog.shobj_description(r.oid, 'pg_authid') AS description
, r.rolreplication
, r.rolbypassrls
FROM pg_catalog.pg_roles r
WHERE r.rolname OPERATOR(pg_catalog.~) '^(sable)$' COLLATE pg_catalog.default
ORDER BY 1;";
        assert_eq!(rows(db, sql), ["sable|f|t|f|f|t|-1|-|{}|-|f|f"]);
    });
}

/// The query that finds the OIDs for `\d name`.
fn oid(db: &Database, name: &str) -> String {
    let found = rows(
        db,
        &format!(
            "SELECT c.oid,
  n.nspname,
  c.relname
FROM pg_catalog.pg_class c
     LEFT JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
WHERE c.relname OPERATOR(pg_catalog.~) '^({name})$' COLLATE pg_catalog.default
  AND pg_catalog.pg_table_is_visible(c.oid)
ORDER BY 2, 3;"
        ),
    );
    assert_eq!(found.len(), 1, "{found:?}");
    let (oid, rest) = found[0].split_once('|').unwrap();
    assert_eq!(rest, format!("public|{name}"));
    oid.into()
}

#[test]
fn a_table_is_described() {
    with_db("table", |db| {
        let oid = oid(db, "people");
        // With the options that only `\d+` shows.
        let sql = format!(
            "SELECT c.relchecks, c.relkind, c.relhasindex, c.relhasrules, c.relhastriggers, c.relrowsecurity, c.relforcerowsecurity, false AS relhasoids, c.relispartition, pg_catalog.array_to_string(c.reloptions || array(select 'toast.' || x from pg_catalog.unnest(tc.reloptions) x), ', ')
, c.reltablespace, CASE WHEN c.reloftype = 0 THEN '' ELSE c.reloftype::pg_catalog.regtype::pg_catalog.text END, c.relpersistence, c.relreplident, am.amname
FROM pg_catalog.pg_class c
 LEFT JOIN pg_catalog.pg_class tc ON (c.reltoastrelid = tc.oid)
LEFT JOIN pg_catalog.pg_am am ON (c.relam = am.oid)
WHERE c.oid = '{oid}';"
        );
        assert_eq!(rows(db, &sql), ["0|r|t|f|f|f|f|f|f||0||p|d|heap"]);

        let sql = format!(
            "SELECT a.attname,
  pg_catalog.format_type(a.atttypid, a.atttypmod),
  (SELECT pg_catalog.pg_get_expr(d.adbin, d.adrelid, true)
   FROM pg_catalog.pg_attrdef d
   WHERE d.adrelid = a.attrelid AND d.adnum = a.attnum AND a.atthasdef),
  a.attnotnull,
  (SELECT c.collname FROM pg_catalog.pg_collation c, pg_catalog.pg_type t
   WHERE c.oid = a.attcollation AND t.oid = a.atttypid AND a.attcollation <> t.typcollation) AS attcollation,
  a.attidentity,
  a.attgenerated,
  a.attstorage,
  a.attcompression AS attcompression,
  CASE WHEN a.attstattarget=-1 THEN NULL ELSE a.attstattarget END AS attstattarget,
  pg_catalog.col_description(a.attrelid, a.attnum)
FROM pg_catalog.pg_attribute a
WHERE a.attrelid = '{oid}' AND a.attnum > 0 AND NOT a.attisdropped
ORDER BY a.attnum;"
        );
        assert_eq!(
            rows(db, &sql),
            [
                "id|bigint|-|t|-|||p||-|-",
                "email|text|-|f|-|||x||-|-",
                "score|double precision|1.5|t|-|||p||-|-",
                "tags|text[]|-|f|-|||x||-|-",
            ]
        );

        let sql = format!(
            "SELECT c2.relname, i.indisprimary, i.indisunique, i.indisclustered, i.indisvalid, pg_catalog.pg_get_indexdef(i.indexrelid, 0, true),
  pg_catalog.pg_get_constraintdef(con.oid, true), contype, condeferrable, condeferred, i.indisreplident, c2.reltablespace
FROM pg_catalog.pg_class c, pg_catalog.pg_class c2, pg_catalog.pg_index i
  LEFT JOIN pg_catalog.pg_constraint con ON (conrelid = i.indrelid AND conindid = i.indexrelid AND contype IN ('p','u','x'))
WHERE c.oid = '{oid}' AND c.oid = i.indrelid AND i.indexrelid = c2.oid
ORDER BY i.indisprimary DESC, c2.relname;"
        );
        assert_eq!(
            rows(db, &sql),
            [
                "people_pkey|t|t|f|t|CREATE UNIQUE INDEX people_pkey ON public.people USING btree (id)|PRIMARY KEY (id)|p|f|f|f|0",
                "__uniq_people_email|f|t|f|t|CREATE UNIQUE INDEX __uniq_people_email ON public.people USING btree (email)|UNIQUE (email)|u|f|f|f|0",
                "by_score|f|f|f|t|CREATE INDEX by_score ON public.people USING btree (score, id)|-|-|-|-|f|0",
            ]
        );

        // What a table cannot have here: policies, statistics, publications and parents.
        for sql in [
            "SELECT pol.polname, pol.polpermissive,
  CASE WHEN pol.polroles = '{0}' THEN NULL ELSE pg_catalog.array_to_string(array(select rolname from pg_catalog.pg_roles where oid = any (pol.polroles) order by 1),',') END,
  pg_catalog.pg_get_expr(pol.polqual, pol.polrelid),
  pg_catalog.pg_get_expr(pol.polwithcheck, pol.polrelid),
  CASE pol.polcmd
    WHEN 'r' THEN 'SELECT'
    WHEN 'a' THEN 'INSERT'
    WHEN 'w' THEN 'UPDATE'
    WHEN 'd' THEN 'DELETE'
    END AS cmd
FROM pg_catalog.pg_policy pol
WHERE pol.polrelid = '$OID' ORDER BY 1;",
            "SELECT oid, stxrelid::pg_catalog.regclass, stxnamespace::pg_catalog.regnamespace::pg_catalog.text AS nsp, stxname,
pg_catalog.pg_get_statisticsobjdef_columns(oid) AS columns,
  'd' = any(stxkind) AS ndist_enabled,
  'f' = any(stxkind) AS deps_enabled,
  'm' = any(stxkind) AS mcv_enabled,
stxstattarget
FROM pg_catalog.pg_statistic_ext
WHERE stxrelid = '$OID'
ORDER BY nsp, stxname;",
            "SELECT pubname
     , NULL
     , NULL
FROM pg_catalog.pg_publication p
     JOIN pg_catalog.pg_publication_namespace pn ON p.oid = pn.pnpubid
     JOIN pg_catalog.pg_class pc ON pc.relnamespace = pn.pnnspid
WHERE pc.oid ='$OID' and pg_catalog.pg_relation_is_publishable('$OID')
UNION
SELECT pubname
     , pg_get_expr(pr.prqual, c.oid)
     , (CASE WHEN pr.prattrs IS NOT NULL THEN
         (SELECT string_agg(attname, ', ')
           FROM pg_catalog.generate_series(0, pg_catalog.array_upper(pr.prattrs::pg_catalog.int2[], 1)) s,
                pg_catalog.pg_attribute
          WHERE attrelid = pr.prrelid AND attnum = prattrs[s])
        ELSE NULL END) FROM pg_catalog.pg_publication p
     JOIN pg_catalog.pg_publication_rel pr ON p.oid = pr.prpubid
     JOIN pg_catalog.pg_class c ON c.oid = pr.prrelid
WHERE pr.prrelid = '$OID'
UNION
SELECT pubname
     , NULL
     , NULL
FROM pg_catalog.pg_publication p
WHERE p.puballtables AND pg_catalog.pg_relation_is_publishable('$OID')
ORDER BY 1;",
            "SELECT c.oid::pg_catalog.regclass
FROM pg_catalog.pg_class c, pg_catalog.pg_inherits i
WHERE c.oid = i.inhparent AND i.inhrelid = '$OID'
  AND c.relkind != 'p' AND c.relkind != 'I'
ORDER BY inhseqno;",
            "SELECT c.oid::pg_catalog.regclass, c.relkind, inhdetachpending, pg_catalog.pg_get_expr(c.relpartbound, c.oid)
FROM pg_catalog.pg_class c, pg_catalog.pg_inherits i
WHERE c.oid = i.inhrelid AND i.inhparent = '$OID'
ORDER BY pg_catalog.pg_get_expr(c.relpartbound, c.oid) = 'DEFAULT', c.oid::pg_catalog.regclass::pg_catalog.text;",
        ] {
            assert_eq!(rows(db, &sql.replace("$OID", &oid)), [""; 0]);
        }
    });
}

#[test]
fn an_index_is_described() {
    with_db("index", |db| {
        let oid = oid(db, "by_score");
        let sql = format!(
            "SELECT a.attname,
  pg_catalog.format_type(a.atttypid, a.atttypmod),
  CASE WHEN a.attnum <= (SELECT i.indnkeyatts FROM pg_catalog.pg_index i WHERE i.indexrelid = '{oid}') THEN 'yes' ELSE 'no' END AS is_key,
  pg_catalog.pg_get_indexdef(a.attrelid, a.attnum, TRUE) AS indexdef
FROM pg_catalog.pg_attribute a
WHERE a.attrelid = '{oid}' AND a.attnum > 0 AND NOT a.attisdropped
ORDER BY a.attnum;"
        );
        assert_eq!(
            rows(db, &sql),
            ["score|double precision|yes|score", "id|bigint|yes|id"]
        );
        let sql = format!(
            "SELECT i.indisunique, i.indisprimary, i.indisclustered, i.indisvalid,
  (NOT i.indimmediate) AND EXISTS (SELECT 1 FROM pg_catalog.pg_constraint WHERE conrelid = i.indrelid AND conindid = i.indexrelid AND contype IN ('p','u','x') AND condeferrable) AS condeferrable,
  (NOT i.indimmediate) AND EXISTS (SELECT 1 FROM pg_catalog.pg_constraint WHERE conrelid = i.indrelid AND conindid = i.indexrelid AND contype IN ('p','u','x') AND condeferred) AS condeferred,
i.indisreplident,
i.indnullsnotdistinct,
  a.amname, c2.relname, pg_catalog.pg_get_expr(i.indpred, i.indrelid, true)
FROM pg_catalog.pg_index i, pg_catalog.pg_class c, pg_catalog.pg_class c2, pg_catalog.pg_am a
WHERE i.indexrelid = c.oid AND c.oid = '{oid}' AND c.relam = a.oid
AND i.indrelid = c2.oid;"
        );
        assert_eq!(rows(db, &sql), ["f|f|f|t|f|f|f|f|btree|people|-"]);
    });
}

/// `\ds`, and `\d name` for a sequence.
#[test]
fn a_sequence_is_described() {
    with_db("sequence", |db| {
        db.execute(
            "CREATE SEQUENCE tickets AS integer INCREMENT 5 CYCLE OWNED BY people.score;
             CREATE TABLE numbered (id INT GENERATED ALWAYS AS IDENTITY, n SERIAL)",
        )
        .unwrap();
        assert_eq!(
            rows(db, &list("'S',''", "", "", NOT_SYSTEM)),
            [
                "public|numbered_id_seq|sequence|sable",
                "public|numbered_n_seq|sequence|sable",
                "public|tickets|sequence|sable",
            ]
        );
        for (name, definition, owner) in [
            (
                "tickets",
                "integer|1|1|2147483647|5|yes|1",
                "public.people.score|a",
            ),
            (
                "numbered_id_seq",
                "bigint|1|1|9223372036854775807|1|no|1",
                "public.numbered.id|i",
            ),
            (
                "numbered_n_seq",
                "bigint|1|1|9223372036854775807|1|no|1",
                "public.numbered.n|a",
            ),
        ] {
            let oid = oid(db, name);
            let sql = format!(
                "SELECT pg_catalog.format_type(seqtypid, NULL) AS \"Type\",
       seqstart AS \"Start\",
       seqmin AS \"Minimum\",
       seqmax AS \"Maximum\",
       seqincrement AS \"Increment\",
       CASE WHEN seqcycle THEN 'yes' ELSE 'no' END AS \"Cycles?\",
       seqcache AS \"Cache\"
FROM pg_catalog.pg_sequence
WHERE seqrelid = '{oid}';"
            );
            assert_eq!(rows(db, &sql), [definition]);
            let sql = format!(
                "SELECT pg_catalog.quote_ident(nspname) || '.' ||
   pg_catalog.quote_ident(relname) || '.' ||
   pg_catalog.quote_ident(attname),
   d.deptype
FROM pg_catalog.pg_class c
INNER JOIN pg_catalog.pg_depend d ON c.oid=d.refobjid
INNER JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
INNER JOIN pg_catalog.pg_attribute a ON (
 a.attrelid=c.oid AND
 a.attnum=d.refobjsubid)
WHERE d.classid='pg_catalog.pg_class'::pg_catalog.regclass
 AND d.refclassid='pg_catalog.pg_class'::pg_catalog.regclass
 AND d.objid='{oid}'
 AND d.deptype IN ('a', 'i')"
            );
            assert_eq!(rows(db, &sql), [owner]);
        }
    });
}
