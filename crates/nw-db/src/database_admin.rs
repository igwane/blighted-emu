// SPDX-License-Identifier: AGPL-3.0-or-later
//! Bounded PostgreSQL table browsing and optimistic single-row editing for head admins.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{PgPool, Postgres, QueryBuilder, Transaction};

/// A database browser error. SQL details must not be sent to a browser or audit log.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Invalid request.
    #[error("{0}")]
    Invalid(&'static str),
    /// Table not found.
    #[error("User table not found")]
    NotFound,
    /// Row has changed or disappeared.
    #[error("Row changed or disappeared; refresh before retrying")]
    Conflict,
    /// Database failure.
    #[error("Database operation failed")]
    Sql(#[from] sqlx::Error),
}

/// A user table.
#[derive(Debug, Serialize)]
pub struct Table {
    /// Schema.
    pub schema: String,
    /// Table name.
    pub name: String,
    /// PostgreSQL row estimate, not an exact count.
    pub estimated_rows: Option<i64>,
    /// Potentially sensitive table.
    pub sensitive: bool,
}

/// A table column.
#[derive(Debug, Serialize)]
pub struct Column {
    /// Column name.
    pub name: String,
    /// PostgreSQL type, including modifiers.
    pub data_type: String,
    // Cast to the base type, then let assignment enforce the column's type modifier.
    #[serde(skip)]
    cast_type: String,
    /// Whether SQL NULL is allowed.
    pub nullable: bool,
    /// Whether PostgreSQL generates this column.
    pub generated: bool,
    /// Whether the column belongs to the primary key.
    pub primary_key: bool,
    /// Whether the column may contain sensitive data.
    pub sensitive: bool,
}

/// Physical tuple and MVCC version; valid only until the row changes.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Locator {
    /// Physical relation OID (also distinguishes partitions).
    pub table_oid: String,
    /// PostgreSQL tuple ID.
    pub tuple_id: String,
    /// Inserting transaction ID.
    pub version: String,
}

impl Locator {
    /// Check bounds and syntax before storing a locator in an audit record.
    pub fn valid(&self) -> bool {
        self.table_oid.parse::<u32>().is_ok() && self.version.parse::<u32>().is_ok() &&
            self.tuple_id.strip_prefix('(').and_then(|s| s.strip_suffix(')'))
                .and_then(|s| s.split_once(','))
                .is_some_and(|(block, slot)| block.parse::<u32>().is_ok() && slot.parse::<u16>().is_ok()) &&
            self.table_oid.len() <= 10 && self.version.len() <= 10 && self.tuple_id.len() <= 24
    }
}

/// A single SQL text value to write; null means SQL NULL.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Change {
    /// Exact catalog column name.
    pub column: String,
    /// Text accepted by that PostgreSQL type's input function.
    pub value: Option<String>,
}

/// A row and its cells in catalog column order.
#[derive(Debug, Serialize)]
pub struct Row {
    /// Optimistic row locator.
    pub locator: Locator,
    /// Cell objects with text value, masked and truncated flags.
    pub cells: Value,
}

/// The table structure and a bounded page of rows.
#[derive(Debug, Serialize)]
pub struct Page {
    /// Table columns.
    pub columns: Vec<Column>,
    /// Page rows.
    pub rows: Vec<Row>,
    /// Whether another page exists.
    pub has_more: bool,
}

/// Page or individual-row query.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Read {
    /// Selected schema.
    pub schema: String,
    /// Selected table.
    pub table: String,
    /// Zero-based row offset.
    #[serde(default)]
    pub offset: i64,
    /// Optional column for literal substring filtering.
    pub filter_column: Option<String>,
    /// Literal substring to filter by.
    pub filter: Option<String>,
    /// If provided, fetch only this exact row, with larger cell previews.
    pub locator: Option<Locator>,
}

fn sensitive(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    ["account", "auth", "password", "passhash", "secret", "credential", "token",
        "session", "contact", "email", "ip_address", "admin", "audit", "report",
        "ban", "chat", "private", "privacy", "login", "mail", "totp", "discord",
        "salt", "hash", "key", "moderation", "social"].iter().any(|part| name.contains(part))
}

fn ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn qualified(schema: &str, table: &str) -> String {
    format!("{}.{}", ident(schema), ident(table))
}

async fn begin(pool: &PgPool) -> Result<Transaction<'_, Postgres>, Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL statement_timeout = '5000ms'").execute(&mut *tx).await?;
    sqlx::query("SET LOCAL lock_timeout = '2000ms'").execute(&mut *tx).await?;
    sqlx::query("SET LOCAL search_path = pg_catalog").execute(&mut *tx).await?;
    Ok(tx)
}

const USER_TABLE: &str = "c.relkind IN ('r','p') AND n.nspname !~ '^pg_' AND n.nspname <> 'information_schema'";

/// List all user base and partitioned tables in this database.
pub async fn tables(pool: &PgPool, global: bool) -> Result<Vec<Table>, Error> {
    let mut tx = begin(pool).await?;
    let sql = format!("SELECT n.nspname::text, c.relname::text,
        CASE WHEN c.reltuples < 0 THEN NULL ELSE c.reltuples::bigint END
        FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace
        WHERE {USER_TABLE} ORDER BY 1,2");
    let rows = sqlx::query_as::<_, (String, String, Option<i64>)>(sqlx::AssertSqlSafe(sql))
        .fetch_all(&mut *tx).await?;
    tx.commit().await?;
    Ok(rows.into_iter().map(|(schema, name, estimated_rows)| Table {
        sensitive: global || sensitive(&schema) || sensitive(&name),
        schema, name, estimated_rows,
    }).collect())
}

async fn columns(tx: &mut Transaction<'_, Postgres>, global: bool, schema: &str, table: &str)
    -> Result<Vec<Column>, Error>
{
    let sql = format!("SELECT a.attname::text, format_type(a.atttypid,a.atttypmod),
        format_type(a.atttypid,NULL), NOT a.attnotnull, a.attgenerated <> '', EXISTS (
            SELECT 1 FROM pg_index i WHERE i.indrelid=c.oid AND i.indisprimary
            AND a.attnum=ANY(i.indkey))
        FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace
        JOIN pg_attribute a ON a.attrelid=c.oid
        WHERE {USER_TABLE} AND n.nspname=$1 AND c.relname=$2
        AND a.attnum>0 AND NOT a.attisdropped ORDER BY a.attnum");
    let rows = sqlx::query_as::<_, (String, String, String, bool, bool, bool)>(sqlx::AssertSqlSafe(sql))
        .bind(schema).bind(table).fetch_all(&mut **tx).await?;
    if rows.is_empty() { return Err(Error::NotFound); }
    let table_sensitive = global || sensitive(schema) || sensitive(table);
    Ok(rows.into_iter().map(|(name, data_type, cast_type, nullable, generated, primary_key)| Column {
        sensitive: table_sensitive || sensitive(&name),
        name, data_type, cast_type, nullable, generated, primary_key,
    }).collect())
}

fn locator_where(q: &mut QueryBuilder<Postgres>, locator: &Locator) {
    q.push("t.tableoid::text = ").push_bind(&locator.table_oid)
        .push(" AND t.ctid = CAST(").push_bind(&locator.tuple_id)
        .push(" AS tid) AND t.xmin::text = ").push_bind(&locator.version);
}

/// Read a page of at most 25 rows, or one exact version with larger values.
/// Sensitive values are never selected in the masked response.
pub async fn read(pool: &PgPool, global: bool, req: &Read, reveal: bool) -> Result<Page, Error> {
    if req.offset < 0 || req.filter.as_ref().is_some_and(|s| s.chars().count() > 256) {
        return Err(Error::Invalid("Invalid offset or filter (maximum 256 characters)"));
    }
    let mut tx = begin(pool).await?;
    let cols = columns(&mut tx, global, &req.schema, &req.table).await?;
    let per_page = 25_i64;
    let cap = if req.locator.is_some() { 65536 } else { 1024 };
    let mut q = QueryBuilder::<Postgres>::new(
        "SELECT t.tableoid::text, t.ctid::text, t.xmin::text, to_jsonb(ARRAY[");
    for (i, col) in cols.iter().enumerate() {
        if i > 0 { q.push(","); }
        if col.sensitive && !reveal {
            q.push("jsonb_build_object('value',NULL::text,'masked',true,'truncated',false)");
        } else {
            let value = format!("t.{}::text", ident(&col.name));
            q.push(format!("jsonb_build_object('value',left({value},{cap}),                'masked',false,'truncated',coalesce(length({value})>{cap},false))"));
        }
    }
    q.push("]::jsonb[]) FROM ").push(qualified(&req.schema, &req.table)).push(" AS t");
    if let Some(locator) = &req.locator {
        q.push(" WHERE ");
        locator_where(&mut q, locator);
    } else if let Some(filter) = req.filter.as_ref().filter(|s| !s.is_empty()) {
        let col = cols.iter().find(|c| Some(&c.name) == req.filter_column.as_ref())
            .ok_or(Error::Invalid("Select a filter column"))?;
        if col.sensitive && !reveal { return Err(Error::Invalid("Reveal sensitive data before filtering it")); }
        q.push(" WHERE strpos(lower(t.").push(ident(&col.name))
            .push("::text),lower(").push_bind(filter).push("))>0");
    }
    q.push(" ORDER BY t.tableoid,t.ctid");
    if req.locator.is_none() {
        q.push(" LIMIT ").push_bind(per_page + 1).push(" OFFSET ").push_bind(req.offset);
    } else { q.push(" LIMIT 2"); }
    let rows = q.build_query_as::<(String, String, String, Value)>().fetch_all(&mut *tx).await?;
    tx.commit().await?;
    if req.locator.is_some() && rows.len() != 1 { return Err(Error::Conflict); }
    let has_more = rows.len() > per_page as usize;
    let rows = rows.into_iter().take(per_page as usize).map(|(table_oid, tuple_id, version, cells)| Row {
        locator: Locator { table_oid, tuple_id, version }, cells,
    }).collect();
    Ok(Page { columns: cols, rows, has_more })
}

/// Validate catalog names and update exactly one unchanged row in a transaction.
/// Values are bound as text and cast by PostgreSQL to the catalog type.
pub async fn update(pool: &PgPool, global: bool, schema: &str, table: &str,
    locator: &Locator, changes: &[Change], sensitive_confirmed: bool) -> Result<(), Error>
{
    if changes.is_empty() || changes.len() > 100 ||
        changes.iter().any(|c| c.value.as_ref().is_some_and(|v| v.len() > 262144)) {
        return Err(Error::Invalid("Provide 1–100 changes, at most 256 KiB each"));
    }
    let mut tx = begin(pool).await?;
    let cols = columns(&mut tx, global, schema, table).await?;
    let mut seen = std::collections::BTreeSet::new();
    let mut q = QueryBuilder::<Postgres>::new("UPDATE ");
    q.push(qualified(schema, table)).push(" AS t SET ");
    for (i, change) in changes.iter().enumerate() {
        if !seen.insert(&change.column) { return Err(Error::Invalid("Duplicate column")); }
        let col = cols.iter().find(|c| c.name == change.column)
            .ok_or(Error::Invalid("Unknown column"))?;
        if col.generated { return Err(Error::Invalid("Generated columns cannot be edited")); }
        if change.value.is_none() && !col.nullable { return Err(Error::Invalid("Column does not allow NULL")); }
        if col.sensitive && !sensitive_confirmed { return Err(Error::Invalid("Sensitive column requires explicit confirmation")); }
        if i > 0 { q.push(","); }
        q.push(ident(&col.name)).push("=CAST(CAST(").push_bind(change.value.as_deref())
            .push(" AS text) AS ").push(&col.cast_type).push(")");
    }
    q.push(" WHERE ");
    locator_where(&mut q, locator);
    let affected = q.build().execute(&mut *tx).await?.rows_affected();
    if affected != 1 { tx.rollback().await?; return Err(Error::Conflict); }
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn identifiers_are_quoted_and_sensitive_names_flagged() {
        assert_eq!(ident("a\"b"), "\"a\"\"b\"");
        assert!(sensitive("password_hash"));
        assert!(sensitive("admin_audit"));
        assert!(!sensitive("inventory"));
    }
}

#[cfg(all(test, feature = "infra"))]
mod infra_tests {
    use super::*;
    use crate::test_db::with_test_schema;

    #[tokio::test]
    async fn masks_and_updates_one_version_of_a_keyless_row() {
        with_test_schema(async |pool| {
            let schema: String = sqlx::query_scalar("SELECT current_schema()::text")
                .fetch_one(pool).await.expect("test schema");
            let table = "db_browser_test";
            let name = qualified(&schema, table);
            sqlx::query(sqlx::AssertSqlSafe(format!("CREATE TABLE {name} (value bigint NOT NULL, password_hash text, note jsonb)")))
                .execute(pool).await.expect("table");
            sqlx::query(sqlx::AssertSqlSafe(format!("INSERT INTO {name} VALUES (9007199254740993,'redacted',NULL),(7,'other',NULL)")))
                .execute(pool).await.expect("rows");
            assert!(tables(pool, false).await.expect("tables").iter()
                .any(|t| t.schema == schema && t.name == table));
            let read_req = Read { schema: schema.clone(), table: table.to_owned(), offset: 0,
                filter_column: Some("value".to_owned()), filter: Some("9007199254740993".to_owned()), locator: None };
            let page = read(pool, false, &read_req, false).await.expect("masked page");
            assert_eq!(page.rows.len(), 1);
            let row = &page.rows[0];
            assert_eq!(row.cells[0]["value"], "9007199254740993");
            assert_eq!(row.cells[1]["masked"], true);
            assert!(row.cells[1]["value"].is_null());
            assert!(row.cells[2]["value"].is_null());
            let secret = Change { column: "password_hash".to_owned(), value: Some("changed".to_owned()) };
            assert!(matches!(update(pool, false, &schema, table, &row.locator, &[secret], false).await,
                Err(Error::Invalid(_))));
            let changes = [Change { column: "value".to_owned(), value: Some("9007199254740995".to_owned()) },
                Change { column: "note".to_owned(), value: Some("{\"ok\":true}".to_owned()) }];
            update(pool, false, &schema, table, &row.locator, &changes, false).await.expect("update");
            assert!(matches!(update(pool, false, &schema, table, &row.locator, &changes, false).await,
                Err(Error::Conflict)));
            let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT count(*) FROM {name} WHERE value=9007199254740995")))
                .fetch_one(pool).await.expect("check count");
            assert_eq!(count, 1);
            let all = Read { filter_column: None, filter: None, ..read_req };
            let revealed = read(pool, false, &all, true).await.expect("revealed page");
            assert_eq!(revealed.rows.len(), 2);
            assert!(revealed.rows.iter().any(|r| r.cells[1]["value"] == "redacted"));
        }).await;
    }
}
