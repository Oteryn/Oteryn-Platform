use super::{
    Error,
    catalog::{Column, MASK, Table},
};
use serde::Deserialize;
use sqlx::{PgConnection, Postgres, QueryBuilder};

pub(super) const PAGE_SIZE: i64 = 50;
const CELL_LIMIT: usize = 160;

#[derive(Default, Deserialize)]
pub(super) struct Browse {
    pub page: Option<u32>,
    pub filter: Option<String>,
    pub op: Option<String>,
    pub value: Option<String>,
    pub sort: Option<String>,
    pub direction: Option<String>,
    pub lang: Option<String>,
}

pub(super) fn identifier(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

impl Table {
    pub fn relation(&self) -> String {
        format!("public.{}", identifier(&self.name))
    }

    fn source(&self) -> String {
        if self.partitioned {
            self.relation()
        } else {
            format!("ONLY {}", self.relation())
        }
    }

    fn visible_column(&self, name: &str) -> Result<&Column, Error> {
        let (_, column) = self.column(name)?;
        if self.masked(column) {
            return Err(Error::Invalid("masked-control"));
        }
        Ok(column)
    }
}

type Sql = QueryBuilder<Postgres>;

fn text_column(column: &Column) -> String {
    format!(
        "t.{}::text COLLATE pg_catalog.\"C\"",
        identifier(&column.name)
    )
}

fn values(query: &mut Sql, table: &Table, abbreviated: bool) {
    query.push("ARRAY[");
    let mut fields = query.separated(", ");
    for column in &table.columns {
        if table.masked(column) {
            fields.push_bind(MASK);
        } else if abbreviated {
            fields.push(format!(
                "pg_catalog.left(t.{}::text, {})",
                identifier(&column.name),
                CELL_LIMIT + 1
            ));
        } else {
            fields.push(format!("t.{}::text", identifier(&column.name)));
        }
    }
    query.push("]::text[]");
}

fn pk_expression(query: &mut Sql, table: &Table, column: &Column, session_hash: &[u8]) {
    if table.masked(column) {
        // Use a session-bound locator so a masked PK can identify a row without
        // exposing its value in a link, form or referrer.
        query
            .push("pg_catalog.encode(pg_catalog.sha256(pg_catalog.convert_to(")
            .push(text_column(column))
            .push(", 'UTF8') || ")
            .push_bind(session_hash)
            .push("), 'hex')");
    } else {
        query.push(text_column(column));
    }
}

fn pk_projection(query: &mut Sql, table: &Table, session_hash: &[u8]) {
    query.push("ARRAY[");
    for (index, column) in table.pk().into_iter().enumerate() {
        if index > 0 {
            query.push(", ");
        }
        pk_expression(query, table, column, session_hash);
    }
    query.push("]::text[]");
}

pub(super) fn abbreviate(mut value: String) -> String {
    if let Some((boundary, _)) = value.char_indices().nth(CELL_LIMIT) {
        value.truncate(boundary);
        value.push('…');
    }
    value
}

#[derive(sqlx::FromRow)]
pub(super) struct ListRow {
    pub cells: Vec<Option<String>>,
    pub locator: Vec<String>,
}

pub(super) async fn browse(
    db: &mut PgConnection,
    table: &Table,
    selection: &Browse,
    session_hash: &[u8],
) -> Result<Vec<ListRow>, Error> {
    let mut query = Sql::new("SELECT ");
    values(&mut query, table, true);
    query.push(" AS cells, ");
    pk_projection(&mut query, table, session_hash);
    query
        .push(" AS locator FROM ")
        .push(table.source())
        .push(" AS t");
    let selected = |name: Option<&str>| {
        name.filter(|name| !name.is_empty())
            .map(|name| table.visible_column(name))
            .transpose()
    };
    let filter = selected(selection.filter.as_deref())?;
    let sort = selected(selection.sort.as_deref())?;
    if let Some(column) = filter {
        let column = text_column(column);
        let value = selection.value.as_deref().unwrap_or_default();
        query.push(" WHERE ");
        match selection.op.as_deref().unwrap_or("=") {
            "=" => {
                query.push(&column).push(" = ").push_bind(value);
            }
            "contains" => {
                query
                    .push("pg_catalog.strpos(")
                    .push(&column)
                    .push(", ")
                    .push_bind(value)
                    .push(") > 0");
            }
            "is null" => {
                query.push(&column).push(" IS NULL");
            }
            _ => return Err(Error::Invalid("invalid-selection")),
        }
    }
    query.push(" ORDER BY ");
    if let Some(column) = sort {
        let direction = match selection.direction.as_deref().unwrap_or("asc") {
            "asc" => " ASC",
            "desc" => " DESC",
            _ => return Err(Error::Invalid("invalid-selection")),
        };
        query.push(text_column(column)).push(direction).push(", ");
    }
    // A deterministic tie-breaker also works for tables without a primary key.
    query
        .push("t.tableoid, t.ctid LIMIT ")
        .push_bind(PAGE_SIZE + 1)
        .push(" OFFSET ")
        .push_bind(i64::from(selection.page.unwrap_or(1).max(1) - 1) * PAGE_SIZE);
    Ok(query
        .build_query_as()
        .persistent(false)
        .fetch_all(db)
        .await?)
}

fn pk_condition(query: &mut Sql, table: &Table, pk: &[String], session_hash: &[u8]) {
    query.push(" WHERE ");
    for (index, (column, key)) in table.pk().into_iter().zip(pk).enumerate() {
        if index > 0 {
            query.push(" AND ");
        }
        // Keep masked keys out of browser-controlled bind values and require
        // a match on the exact text representation used in the listing.
        pk_expression(query, table, column, session_hash);
        query.push(" = ").push_bind(key.as_str());
    }
}

/// Every committed write gives the row a new xmin, whichever column it changed, and
/// the value is unrelated to the row contents, so it can be sent to the browser.
const VERSION: &str = "t.xmin::text";

pub(super) fn guard(query: &mut Sql, version: &str) {
    query
        .push(" AND ")
        .push(VERSION)
        .push(" = ")
        .push_bind(version);
}

#[derive(sqlx::FromRow)]
pub(super) struct Row {
    pub cells: Vec<Option<String>>,
    pub version: String,
}

pub(super) async fn row(
    db: &mut PgConnection,
    table: &Table,
    pk: &[String],
    session_hash: &[u8],
    version: Option<&str>,
) -> Result<Row, Error> {
    let mut query = Sql::new("SELECT ");
    values(&mut query, table, false);
    query
        .push(" AS cells, ")
        .push(VERSION)
        .push(" AS version FROM ")
        .push(table.source())
        .push(" AS t");
    pk_condition(&mut query, table, pk, session_hash);
    query.push(" LIMIT 2");
    if version.is_some() {
        query.push(" FOR UPDATE");
    }
    let mut rows: Vec<Row> = query
        .build_query_as()
        .persistent(false)
        .fetch_all(db)
        .await?;
    if rows.len() != 1 {
        return Err(if version.is_some() {
            Error::Stale
        } else {
            Error::NotFound
        });
    }
    let row = rows.pop().ok_or(Error::NotFound)?;
    if version.is_some_and(|version| row.version != version) {
        return Err(Error::Stale);
    }
    Ok(row)
}

pub(super) type Change<'a> = (&'a Column, Option<&'a str>);

fn cast(query: &mut Sql, column: &Column, value: Option<&str>) {
    query.push_bind(value).push("::text::").push(&column.cast);
}

async fn returning(
    db: &mut PgConnection,
    query: &mut Sql,
    table: &Table,
) -> Result<Vec<Option<String>>, Error> {
    query.push(" RETURNING ");
    values(query, table, false);
    let mut rows = query
        .build_query_scalar()
        .persistent(false)
        .fetch_all(db)
        .await
        .map_err(Error::form_database)?;
    if rows.len() != 1 {
        return Err(Error::Stale);
    }
    rows.pop().ok_or(Error::Stale)
}

pub(super) async fn update(
    db: &mut PgConnection,
    table: &Table,
    pk: &[String],
    session_hash: &[u8],
    version: &str,
    changes: &[Change<'_>],
) -> Result<Vec<Option<String>>, Error> {
    let mut query = Sql::new("UPDATE ");
    query.push(table.source()).push(" AS t SET ");
    for (index, (column, value)) in changes.iter().enumerate() {
        if index > 0 {
            query.push(", ");
        }
        query.push(identifier(&column.name)).push(" = ");
        cast(&mut query, column, *value);
    }
    pk_condition(&mut query, table, pk, session_hash);
    guard(&mut query, version);
    returning(db, &mut query, table).await
}

pub(super) async fn delete(
    db: &mut PgConnection,
    table: &Table,
    pk: &[String],
    session_hash: &[u8],
    version: &str,
) -> Result<(), Error> {
    let mut query = Sql::new("DELETE FROM ");
    query.push(table.source()).push(" AS t");
    pk_condition(&mut query, table, pk, session_hash);
    guard(&mut query, version);
    let result = query
        .build()
        .persistent(false)
        .execute(db)
        .await
        .map_err(Error::form_database)?;
    if result.rows_affected() != 1 {
        return Err(Error::Stale);
    }
    Ok(())
}

pub(super) async fn insert(
    db: &mut PgConnection,
    table: &Table,
    changes: &[Change<'_>],
) -> Result<Vec<Option<String>>, Error> {
    let mut query = Sql::new("INSERT INTO ");
    query.push(table.relation()).push(" AS t");
    if changes.is_empty() {
        query.push(" DEFAULT VALUES");
    } else {
        query.push(" (");
        let mut fields = query.separated(", ");
        for (column, _) in changes {
            fields.push(identifier(&column.name));
        }
        query.push(") VALUES (");
        for (index, (column, value)) in changes.iter().enumerate() {
            if index > 0 {
                query.push(", ");
            }
            cast(&mut query, column, *value);
        }
        query.push(")");
    }
    returning(db, &mut query, table).await
}
