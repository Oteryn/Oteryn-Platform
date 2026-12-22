use super::Error;
use sqlx::{AssertSqlSafe, PgExecutor, PgPool};
use std::{collections::BTreeMap, sync::LazyLock};

pub(super) const MASK: &str = "•••";
pub(super) const SENSITIVE: &[&str] = &[
    "password",
    "passwd",
    "hash",
    "secret",
    "token",
    "totp",
    "otp",
    "key",
    "nonce",
    "salt",
    "cookie",
    "credential",
    "recovery_code",
    "mfa_grant",
    "session",
    "signature",
    "private",
];

pub(super) fn sensitive(name: &str, binary: bool) -> bool {
    let lower = name.to_ascii_lowercase();
    binary || SENSITIVE.iter().any(|word| lower.contains(word))
}

/// What the browser does with a column. A listed table gives all its columns one access.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Access {
    Masked,
    ReadOnly,
    Editable,
}

/// Looks up the reviewed access of a table column.
pub(super) type Reviewed = fn(table: &str, column: &str) -> Access;

const COLUMNS: &str = include_str!("columns.txt");

pub(super) fn listed_columns() -> impl Iterator<Item = (&'static str, &'static str, Access)> {
    COLUMNS
        .lines()
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| line.split_once(": "))
        .flat_map(|(table, columns)| {
            let (table, access) = match table.strip_suffix(" [read-only]") {
                Some(table) => (table, Access::ReadOnly),
                None => (table, Access::Editable),
            };
            columns
                .split_ascii_whitespace()
                .map(move |column| (table, column, access))
        })
}

/// A column added by a later migration stays masked until it is listed.
pub(super) fn reviewed(table: &str, column: &str) -> Access {
    static LISTED: LazyLock<BTreeMap<(&str, &str), Access>> = LazyLock::new(|| {
        listed_columns()
            .map(|(table, column, access)| ((table, column), access))
            .collect()
    });
    LISTED
        .get(&(table, column))
        .copied()
        .unwrap_or(Access::Masked)
}

#[derive(sqlx::FromRow)]
pub(super) struct Summary {
    pub name: String,
    pub estimated_rows: i64,
    pub has_pk: bool,
}

pub(super) async fn tables(pool: &PgPool) -> Result<Vec<Summary>, Error> {
    Ok(sqlx::query_as(
        "SELECT c.relname::text AS name, greatest(c.reltuples, 0)::bigint AS estimated_rows,
                EXISTS (SELECT 1 FROM pg_catalog.pg_index i
                        WHERE i.indrelid = c.oid AND i.indisprimary) AS has_pk
         FROM pg_catalog.pg_class c
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
         WHERE n.nspname = 'public' AND c.relkind IN ('r', 'p')
           AND c.relname <> '_sqlx_migrations'
         ORDER BY c.relname",
    )
    .fetch_all(pool)
    .await?)
}

#[derive(sqlx::FromRow)]
pub(super) struct Column {
    pub name: String,
    pub cast: String,
    pub nullable: bool,
    pub generated: bool,
    pub identity_always: bool,
    pub pk_position: Option<i32>,
    pub binary: bool,
}

#[derive(sqlx::FromRow)]
struct Relation {
    name: String,
    oid: sqlx::postgres::types::Oid,
    partitioned: bool,
}

pub(super) struct Table {
    pub name: String,
    pub partitioned: bool,
    pub columns: Vec<Column>,
    pub reviewed: Reviewed,
}

impl Table {
    pub fn column(&self, name: &str) -> Result<(usize, &Column), Error> {
        self.columns
            .iter()
            .enumerate()
            .find(|(_, column)| column.name == name)
            .ok_or(Error::NotFound)
    }

    fn access(&self, column: &str) -> Access {
        (self.reviewed)(&self.name, column)
    }

    /// An unlisted or read-only table takes no edit, insert or delete.
    pub fn editable(&self) -> bool {
        self.columns
            .iter()
            .any(|column| self.access(&column.name) == Access::Editable)
    }

    pub fn masked(&self, column: &Column) -> bool {
        // The name and storage rules still apply to listed columns.
        self.access(&column.name) == Access::Masked
            || sensitive(&column.name, column.binary)
            || matches!(
                (self.name.as_str(), column.name.as_str()),
                ("web_sessions", "data")
                    | ("outbox", "payload")
                    | (
                        "email_outbox",
                        "subject" | "text_body" | "html_body" | "unsubscribe_url"
                    )
            )
    }

    pub fn writable(&self, column: &Column, insert: bool) -> bool {
        self.access(&column.name) == Access::Editable
            && !self.masked(column)
            && !column.generated
            && !column.identity_always
            && (insert || column.pk_position.is_none())
    }

    pub fn pk(&self) -> Vec<&Column> {
        let mut columns: Vec<_> = self
            .columns
            .iter()
            .filter(|c| c.pk_position.is_some())
            .collect();
        columns.sort_by_key(|c| c.pk_position);
        columns
    }
}

pub(super) fn match_table<'a>(catalog_name: &'a str, requested: &str) -> Result<&'a str, Error> {
    if catalog_name == requested {
        Ok(catalog_name)
    } else {
        Err(Error::NotFound)
    }
}

pub(super) async fn table(
    db: &mut sqlx::PgConnection,
    requested: &str,
    reviewed: Reviewed,
) -> Result<Table, Error> {
    let relation = lookup_relation(db, requested).await?;
    let table = Table {
        name: relation.name,
        partitioned: relation.partitioned,
        columns: Vec::new(),
        reviewed,
    };
    // Hold the relation definition stable from column introspection through execution.
    sqlx::query(AssertSqlSafe(format!(
        "LOCK TABLE ONLY {} IN ACCESS SHARE MODE",
        table.relation()
    )))
    .execute(&mut *db)
    .await?;
    let locked = lookup_relation(db, requested).await?;
    if locked.oid != relation.oid {
        return Err(Error::NotFound);
    }
    Ok(Table {
        columns: columns(db, locked.oid).await?,
        ..table
    })
}

async fn lookup_relation(db: &mut sqlx::PgConnection, requested: &str) -> Result<Relation, Error> {
    let relation: Relation = sqlx::query_as(
        "SELECT c.relname::text AS name, c.oid, c.relkind = 'p' AS partitioned
         FROM pg_catalog.pg_class c
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
         WHERE n.nspname = 'public' AND c.relkind IN ('r', 'p')
           AND c.relname <> '_sqlx_migrations' AND c.relname::text = $1",
    )
    .bind(requested)
    .fetch_optional(&mut *db)
    .await?
    .ok_or(Error::NotFound)?;
    match_table(&relation.name, requested)?;
    Ok(relation)
}

async fn columns(
    db: impl PgExecutor<'_>,
    oid: sqlx::postgres::types::Oid,
) -> Result<Vec<Column>, Error> {
    Ok(sqlx::query_as(
        "WITH RECURSIVE types AS (
            SELECT a.attnum, a.atttypid AS oid
            FROM pg_catalog.pg_attribute a WHERE a.attrelid = $1
            UNION ALL
            SELECT a.attnum, CASE WHEN t.typbasetype <> 0 THEN t.typbasetype ELSE t.typelem END
            FROM types a JOIN pg_catalog.pg_type t ON t.oid = a.oid
            WHERE t.typbasetype <> 0 OR (t.typcategory = 'A' AND t.typelem <> 0)
         )
         SELECT a.attname::text AS name, pg_catalog.format_type(a.atttypid, a.atttypmod) AS cast,
                NOT (a.attnotnull OR ty.typnotnull) AS nullable,
                a.attgenerated <> '' AS generated, a.attidentity = 'a' AS identity_always,
                (SELECT k.ord::int FROM pg_catalog.pg_index i,
                    unnest(i.indkey) WITH ORDINALITY AS k(num, ord)
                 WHERE i.indrelid = a.attrelid AND i.indisprimary
                   AND k.ord <= i.indnkeyatts AND k.num = a.attnum) AS pk_position,
                EXISTS (SELECT 1 FROM types
                        WHERE types.attnum = a.attnum AND types.oid = 'pg_catalog.bytea'::regtype) AS binary
         FROM pg_catalog.pg_attribute a
         JOIN pg_catalog.pg_type ty ON ty.oid = a.atttypid
         WHERE a.attrelid = $1 AND a.attnum > 0 AND NOT a.attisdropped
         ORDER BY a.attnum",
    )
    .bind(oid)
    .fetch_all(db)
    .await?)
}
