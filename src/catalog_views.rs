//! Read-only system catalogs (`pg_catalog.*`, `information_schema.*`),
//! built from the storage's table definitions when a query names them.

use crate::storage::Storage;
use crate::types::{DataType, Value};

pub type CatalogTable = (Vec<(&'static str, DataType)>, Vec<Vec<Value>>);

const NS_CATALOG: i64 = 11;
const NS_PUBLIC: i64 = 2200;
const NS_INFO: i64 = 13000;

fn t(s: &str) -> Value {
    Value::Text(s.to_string())
}
fn i(n: i64) -> Value {
    Value::Int(n)
}
fn b(x: bool) -> Value {
    Value::Bool(x)
}

thread_local! {
    static DEFS: std::cell::RefCell<std::collections::HashMap<i64, String>> = Default::default();
}

/// Definition text of an index / constraint seen by the last catalog scan
/// on this thread (pg_get_indexdef / pg_get_constraintdef).
pub fn lookup_def(oid: i64) -> Option<String> {
    DEFS.with(|d| d.borrow().get(&oid).cloned())
}

/// Type modifier as stored in pg_attribute.atttypmod.
fn typmod(ty: DataType) -> i64 {
    match ty {
        DataType::Varchar(Some(n)) | DataType::Char(Some(n)) => n as i64 + 4,
        DataType::Numeric(Some((p, s))) => ((p as i64) << 16 | s as i64) + 4,
        _ => -1,
    }
}

pub fn format_type(oid: i64, typmod: i64) -> String {
    let base = match oid {
        16 => "boolean",
        17 => "bytea",
        20 => "bigint",
        21 => "smallint",
        23 => "integer",
        25 => "text",
        114 => "json",
        700 => "real",
        701 => "double precision",
        1042 => "character",
        1043 => "character varying",
        1082 => "date",
        1083 => "time without time zone",
        1114 => "timestamp without time zone",
        1184 => "timestamp with time zone",
        1186 => "interval",
        1700 => "numeric",
        2950 => "uuid",
        3802 => "jsonb",
        _ => return "unknown".into(),
    };
    if typmod >= 4 {
        match oid {
            1042 | 1043 => return format!("{base}({})", typmod - 4),
            1700 => {
                let m = typmod - 4;
                return format!("{base}({},{})", m >> 16, m & 0xffff);
            }
            _ => {}
        }
    }
    base.into()
}

fn type_rows() -> Vec<(i64, &'static str, i16, &'static str)> {
    vec![
        (16, "bool", 1, "B"),
        (17, "bytea", -1, "U"),
        (20, "int8", 8, "N"),
        (21, "int2", 2, "N"),
        (23, "int4", 4, "N"),
        (25, "text", -1, "S"),
        (114, "json", -1, "U"),
        (700, "float4", 4, "N"),
        (701, "float8", 8, "N"),
        (1042, "bpchar", -1, "S"),
        (1043, "varchar", -1, "S"),
        (1082, "date", 4, "D"),
        (1083, "time", 8, "D"),
        (1114, "timestamp", 8, "D"),
        (1184, "timestamptz", 8, "D"),
        (1186, "interval", 16, "T"),
        (1700, "numeric", -1, "N"),
        (3802, "jsonb", -1, "U"),
    ]
}

fn sql_type_name(ty: DataType) -> String {
    match ty {
        DataType::Int2 => "smallint".into(),
        DataType::Int4 => "integer".into(),
        DataType::Int8 => "bigint".into(),
        DataType::Float4 => "real".into(),
        DataType::Float8 => "double precision".into(),
        DataType::Bool => "boolean".into(),
        DataType::Text => "text".into(),
        DataType::Varchar(_) => "character varying".into(),
        DataType::Char(_) => "character".into(),
        DataType::Numeric(_) => "numeric".into(),
        DataType::Timestamp => "timestamp without time zone".into(),
        DataType::Timestamptz => "timestamp with time zone".into(),
        DataType::Time => "time without time zone".into(),
        DataType::Array(_) => "ARRAY".into(),
        other => other.name(),
    }
}

/// Rows of a catalog relation, or None when `name` is not one.
pub fn catalog_table(st: &Storage, name: &str) -> Option<CatalogTable> {
    use DataType::*;
    let names = st.table_names();
    let defs: Vec<_> = names.iter().filter_map(|n| st.table(n)).collect();
    let seqs: Vec<String> = st.sequences.lock().unwrap().keys().cloned().collect();
    let seq_oid = |n: &str| 1_000_000 + n.bytes().fold(0i64, |a, c| (a * 31 + c as i64) % 900_000);
    DEFS.with(|m| {
        let mut m = m.borrow_mut();
        m.clear();
        for d in &defs {
            for ix in &d.indexes {
                m.insert(ix.oid as i64, format!(
                    "CREATE {}INDEX {} ON public.{} USING btree ({})",
                    if ix.unique { "UNIQUE " } else { "" },
                    ix.name,
                    d.name,
                    ix.columns.iter().map(|c| d.columns[*c].name.clone()).collect::<Vec<_>>().join(", ")
                ));
                if ix.constraint {
                    m.insert(ix.oid as i64 + 500_000, format!(
                        "{} ({})",
                        if ix.primary { "PRIMARY KEY" } else { "UNIQUE" },
                        ix.columns.iter().map(|c| d.columns[*c].name.clone()).collect::<Vec<_>>().join(", ")
                    ));
                }
            }
        }
    });
    let idx_def = |d: &crate::storage::catalog::TableDef, ix: &crate::storage::catalog::IndexDef| {
        format!(
            "CREATE {}INDEX {} ON public.{} USING btree ({})",
            if ix.unique { "UNIQUE " } else { "" },
            ix.name,
            d.name,
            ix.columns.iter().map(|c| d.columns[*c].name.clone()).collect::<Vec<_>>().join(", ")
        )
    };
    Some(match name {
        "pg_namespace" => (
            vec![("oid", Int8), ("nspname", Text), ("nspowner", Int8)],
            vec![
                vec![i(NS_CATALOG), t("pg_catalog"), i(10)],
                vec![i(NS_PUBLIC), t("public"), i(10)],
                vec![i(NS_INFO), t("information_schema"), i(10)],
            ],
        ),
        "pg_class" => {
            let mut rows = Vec::new();
            for d in &defs {
                rows.push(vec![
                    i(d.oid as i64), t(&d.name), i(NS_PUBLIC), i(10), t("r"), i(d.columns.len() as i64), b(!d.indexes.is_empty()),
                    t("p"), i(2), i(0), i(0), b(false), b(false), t("d"), b(false), i(0), b(false), b(false), i(0), Value::Null, Value::Null, Value::Null,
                ]);
                for ix in &d.indexes {
                    rows.push(vec![
                        i(ix.oid as i64), t(&ix.name), i(NS_PUBLIC), i(10), t("i"), i(ix.columns.len() as i64), b(false),
                        t("p"), i(403), i(0), i(0), b(false), b(false), t("n"), b(false), i(0), b(false), b(false), i(0), Value::Null, Value::Null, Value::Null,
                    ]);
                }
            }
            for s in &seqs {
                rows.push(vec![
                    i(seq_oid(s)), t(s), i(NS_PUBLIC), i(10), t("S"), i(3), b(false), t("p"), i(0), i(0), i(0), b(false), b(false), t("n"), b(false), i(0), b(false), b(false), i(0), Value::Null, Value::Null, Value::Null,
                ]);
            }
            (
                vec![
                    ("oid", Int8), ("relname", Text), ("relnamespace", Int8), ("relowner", Int8), ("relkind", Text), ("relnatts", Int4),
                    ("relhasindex", Bool), ("relpersistence", Text), ("relam", Int8), ("reltablespace", Int8), ("reltoastrelid", Int8),
                    ("relhasrules", Bool), ("relhastriggers", Bool), ("relreplident", Text), ("relispartition", Bool), ("relchecks", Int4),
                    ("relrowsecurity", Bool), ("relforcerowsecurity", Bool), ("reloftype", Int8), ("reloptions", Array(crate::types::ArrElem::Text)), ("relacl", Text), ("relpartbound", Text),
                ],
                rows,
            )
        }
        "pg_attribute" => {
            let mut rows = Vec::new();
            for d in &defs {
                for (n, c) in d.columns.iter().enumerate() {
                    rows.push(vec![
                        i(d.oid as i64), t(&c.name), i(c.ty.oid() as i64), i(n as i64 + 1), b(c.not_null), b(c.default.is_some()), b(false),
                        i(c.ty.typlen() as i64), i(typmod(c.ty)), t(""), t(""), i(0), t("p"), t(""), Value::Null, Value::Null,
                    ]);
                }
            }
            (
                vec![
                    ("attrelid", Int8), ("attname", Text), ("atttypid", Int8), ("attnum", Int4), ("attnotnull", Bool), ("atthasdef", Bool),
                    ("attisdropped", Bool), ("attlen", Int4), ("atttypmod", Int4), ("attidentity", Text), ("attgenerated", Text), ("attcollation", Int8), ("attstorage", Text), ("attcompression", Text), ("attstattarget", Int4), ("attoptions", Text),
                ],
                rows,
            )
        }
        "pg_attrdef" => {
            let mut rows = Vec::new();
            for d in &defs {
                for (n, c) in d.columns.iter().enumerate() {
                    if let Some(def) = &c.default {
                        rows.push(vec![i(d.oid as i64 * 1000 + n as i64), i(d.oid as i64), i(n as i64 + 1), t(def)]);
                    }
                }
            }
            (vec![("oid", Int8), ("adrelid", Int8), ("adnum", Int4), ("adbin", Text)], rows)
        }
        "pg_type" => (
            vec![("oid", Int8), ("typname", Text), ("typnamespace", Int8), ("typlen", Int4), ("typtype", Text), ("typcategory", Text), ("typrelid", Int8), ("typelem", Int8), ("typcollation", Int8)],
            type_rows().into_iter().map(|(o, n, l, c)| vec![i(o), t(n), i(NS_CATALOG), i(l as i64), t("b"), t(c), i(0), i(0), i(0)]).collect(),
        ),
        "pg_index" => {
            let mut rows = Vec::new();
            for d in &defs {
                for ix in &d.indexes {
                    rows.push(vec![
                        i(ix.oid as i64), i(d.oid as i64), i(ix.columns.len() as i64), b(ix.unique), b(ix.primary), b(true), b(false), b(false),
                        t(&ix.columns.iter().map(|c| (c + 1).to_string()).collect::<Vec<_>>().join(" ")),
                    ]);
                }
            }
            (
                vec![
                    ("indexrelid", Int8), ("indrelid", Int8), ("indnatts", Int4), ("indisunique", Bool), ("indisprimary", Bool),
                    ("indisvalid", Bool), ("indisclustered", Bool), ("indisreplident", Bool), ("indkey", Text),
                ],
                rows,
            )
        }
        "pg_constraint" => {
            let mut rows = Vec::new();
            for d in &defs {
                for ix in d.indexes.iter().filter(|x| x.constraint) {
                    rows.push(vec![
                        i(ix.oid as i64 + 500_000), t(&ix.name), i(NS_PUBLIC), t(if ix.primary { "p" } else { "u" }), i(d.oid as i64), i(ix.oid as i64),
                        t(&ix.columns.iter().map(|c| (c + 1).to_string()).collect::<Vec<_>>().join(" ")), b(false), b(false),
                    ]);
                }
            }
            (
                vec![("oid", Int8), ("conname", Text), ("connamespace", Int8), ("contype", Text), ("conrelid", Int8), ("conindid", Int8), ("conkey", Text), ("condeferrable", Bool), ("condeferred", Bool)],
                rows,
            )
        }
        "pg_tables" => (
            vec![("schemaname", Text), ("tablename", Text), ("tableowner", Text), ("tablespace", Text), ("hasindexes", Bool), ("hasrules", Bool), ("hastriggers", Bool), ("rowsecurity", Bool)],
            defs.iter()
                .map(|d| vec![t("public"), t(&d.name), t("postgres"), Value::Null, b(!d.indexes.is_empty()), b(false), b(false), b(false)])
                .collect(),
        ),
        "pg_indexes" => {
            let mut rows = Vec::new();
            for d in &defs {
                for ix in &d.indexes {
                    rows.push(vec![t("public"), t(&d.name), t(&ix.name), Value::Null, t(&idx_def(d, ix))]);
                }
            }
            (vec![("schemaname", Text), ("tablename", Text), ("indexname", Text), ("tablespace", Text), ("indexdef", Text)], rows)
        }
        "pg_views" | "pg_matviews" | "pg_inherits" | "pg_proc" | "pg_description" | "pg_trigger" | "pg_rewrite" | "pg_policy" | "pg_extension"
        | "pg_collation" | "pg_foreign_table" | "pg_publication_namespace" | "pg_subscription" | "pg_event_trigger" | "pg_statistic_ext_data" | "pg_statistic_ext" | "pg_publication" | "pg_publication_rel" => (
            match name {
                "pg_views" => vec![("schemaname", Text), ("viewname", Text), ("viewowner", Text), ("definition", Text)],
                "pg_inherits" => vec![("inhrelid", Int8), ("inhparent", Int8), ("inhseqno", Int4), ("inhdetachpending", Bool)],
                "pg_proc" => vec![("oid", Int8), ("proname", Text), ("pronamespace", Int8)],
                "pg_description" => vec![("objoid", Int8), ("classoid", Int8), ("objsubid", Int4), ("description", Text)],
                "pg_trigger" => vec![("oid", Int8), ("tgrelid", Int8), ("tgname", Text), ("tgisinternal", Bool), ("tgenabled", Text), ("tgconstraint", Int8)],
                "pg_extension" => vec![("oid", Int8), ("extname", Text)],
                "pg_policy" => vec![("oid", Int8), ("polname", Text), ("polrelid", Int8), ("polpermissive", Bool), ("polroles", Array(crate::types::ArrElem::Int8)), ("polqual", Text), ("polwithcheck", Text), ("polcmd", Text)],
                "pg_statistic_ext" => vec![("oid", Int8), ("stxrelid", Int8), ("stxname", Text), ("stxnamespace", Int8), ("stxkeys", Text), ("stxkind", Array(crate::types::ArrElem::Text)), ("stxstattarget", Int4)],
                "pg_publication" => vec![("oid", Int8), ("pubname", Text), ("puballtables", Bool), ("pubinsert", Bool), ("pubupdate", Bool), ("pubdelete", Bool), ("pubtruncate", Bool), ("pubviaroot", Bool)],
                "pg_publication_rel" => vec![("oid", Int8), ("prpubid", Int8), ("prrelid", Int8), ("prqual", Text), ("prattrs", Array(crate::types::ArrElem::Int2))],
                "pg_publication_namespace" => vec![("oid", Int8), ("pnpubid", Int8), ("pnnspid", Int8)],
                "pg_rewrite" => vec![("oid", Int8), ("rulename", Text), ("ev_class", Int8), ("ev_type", Text), ("is_instead", Bool), ("ev_action", Text)],
                "pg_foreign_table" => vec![("ftrelid", Int8), ("ftserver", Int8), ("ftoptions", Text)],
                "pg_collation" => vec![("oid", Int8), ("collname", Text)],
                _ => vec![("oid", Int8)],
            },
            vec![],
        ),
        "pg_am" => (
            vec![("oid", Int8), ("amname", Text), ("amtype", Text)],
            vec![vec![i(2), t("heap"), t("t")], vec![i(403), t("btree"), t("i")]],
        ),
        "pg_database" => (
            vec![("oid", Int8), ("datname", Text), ("datdba", Int8), ("encoding", Int4), ("datcollate", Text), ("datctype", Text), ("datistemplate", Bool), ("datallowconn", Bool), ("datlocprovider", Text), ("daticulocale", Text), ("daticurules", Text), ("datacl", Text), ("dattablespace", Int8)],
            vec![vec![i(5), t("postgres"), i(10), i(6), t("C"), t("C"), b(false), b(true), t("c"), Value::Null, Value::Null, Value::Null, i(1663)]],
        ),
        "pg_roles" | "pg_authid" => (
            vec![
                ("oid", Int8), ("rolname", Text), ("rolsuper", Bool), ("rolinherit", Bool), ("rolcreaterole", Bool), ("rolcreatedb", Bool),
                ("rolcanlogin", Bool), ("rolreplication", Bool), ("rolconnlimit", Int4), ("rolpassword", Text), ("rolvaliduntil", Text), ("rolbypassrls", Bool),
            ],
            vec![vec![i(10), t("postgres"), b(true), b(true), b(true), b(true), b(true), b(true), i(-1), Value::Null, Value::Null, b(true)]],
        ),
        "pg_user" => (
            vec![("usename", Text), ("usesysid", Int8), ("usecreatedb", Bool), ("usesuper", Bool)],
            vec![vec![t("postgres"), i(10), b(true), b(true)]],
        ),
        "pg_settings" => (
            vec![("name", Text), ("setting", Text)],
            vec![vec![t("server_version"), t("16.0")], vec![t("server_encoding"), t("UTF8")], vec![t("max_identifier_length"), t("63")]],
        ),
        "pg_sequences" => (
            vec![("schemaname", Text), ("sequencename", Text), ("sequenceowner", Text), ("last_value", Int8)],
            {
                let g = st.sequences.lock().unwrap();
                g.iter().map(|(n, s)| vec![t("public"), t(n), t("postgres"), if s.is_called { i(s.last_value) } else { Value::Null }]).collect()
            },
        ),
        // information_schema
        "schemata" => (
            vec![("catalog_name", Text), ("schema_name", Text), ("schema_owner", Text)],
            vec![
                vec![t("postgres"), t("pg_catalog"), t("postgres")],
                vec![t("postgres"), t("public"), t("postgres")],
                vec![t("postgres"), t("information_schema"), t("postgres")],
            ],
        ),
        "tables" => (
            vec![("table_catalog", Text), ("table_schema", Text), ("table_name", Text), ("table_type", Text)],
            defs.iter().map(|d| vec![t("postgres"), t("public"), t(&d.name), t("BASE TABLE")]).collect(),
        ),
        "columns" => {
            let mut rows = Vec::new();
            for d in &defs {
                for (n, c) in d.columns.iter().enumerate() {
                    let (clen, nprec) = match c.ty {
                        DataType::Varchar(Some(l)) | DataType::Char(Some(l)) => (i(l as i64), Value::Null),
                        DataType::Int2 => (Value::Null, i(16)),
                        DataType::Int4 => (Value::Null, i(32)),
                        DataType::Int8 => (Value::Null, i(64)),
                        _ => (Value::Null, Value::Null),
                    };
                    rows.push(vec![
                        t("postgres"), t("public"), t(&d.name), t(&c.name), i(n as i64 + 1),
                        c.default.as_deref().map(t).unwrap_or(Value::Null), t(if c.not_null { "NO" } else { "YES" }),
                        t(&sql_type_name(c.ty)), clen, nprec, t(&c.ty.name()),
                    ]);
                }
            }
            (
                vec![
                    ("table_catalog", Text), ("table_schema", Text), ("table_name", Text), ("column_name", Text), ("ordinal_position", Int4),
                    ("column_default", Text), ("is_nullable", Text), ("data_type", Text), ("character_maximum_length", Int4),
                    ("numeric_precision", Int4), ("udt_name", Text),
                ],
                rows,
            )
        }
        "table_constraints" => {
            let mut rows = Vec::new();
            for d in &defs {
                for ix in d.indexes.iter().filter(|x| x.constraint) {
                    rows.push(vec![t("postgres"), t("public"), t(&ix.name), t("public"), t(&d.name), t(if ix.primary { "PRIMARY KEY" } else { "UNIQUE" })]);
                }
            }
            (
                vec![("constraint_catalog", Text), ("constraint_schema", Text), ("constraint_name", Text), ("table_schema", Text), ("table_name", Text), ("constraint_type", Text)],
                rows,
            )
        }
        "key_column_usage" => {
            let mut rows = Vec::new();
            for d in &defs {
                for ix in d.indexes.iter().filter(|x| x.constraint) {
                    for (n, c) in ix.columns.iter().enumerate() {
                        rows.push(vec![t("public"), t(&ix.name), t("public"), t(&d.name), t(&d.columns[*c].name), i(n as i64 + 1)]);
                    }
                }
            }
            (
                vec![("constraint_schema", Text), ("constraint_name", Text), ("table_schema", Text), ("table_name", Text), ("column_name", Text), ("ordinal_position", Int4)],
                rows,
            )
        }
        _ => return None,
    })
}
