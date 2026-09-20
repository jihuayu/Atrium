use std::{str::FromStr, time::Duration};

use async_trait::async_trait;
use base64::{Engine, engine::general_purpose};
use serde_json::{Map, Value};
use sqlx::{
    Column, PgPool, Row,
    postgres::{PgArguments, PgConnectOptions, PgPoolOptions, PgRow},
};

use crate::{Result, db::Database, db::DbValue, error::ApiError};

// A NULL must let PostgreSQL infer its type from the target column. Binding
// Option<String> would incorrectly declare nullable integer IDs as TEXT.
struct UntypedNull;
impl sqlx::Type<sqlx::Postgres> for UntypedNull {
    fn type_info() -> sqlx::postgres::PgTypeInfo {
        sqlx::postgres::PgTypeInfo::with_oid(sqlx::postgres::types::Oid(0))
    }
}
impl<'q> sqlx::Encode<'q, sqlx::Postgres> for UntypedNull {
    fn encode_by_ref(
        &self,
        _: &mut sqlx::postgres::PgArgumentBuffer,
    ) -> std::result::Result<sqlx::encode::IsNull, sqlx::error::BoxDynError> {
        Ok(sqlx::encode::IsNull::Yes)
    }
}

/// Shared queries use D1 numbered parameters. Rewrite only SQL tokens, never
/// user values, quoted strings/identifiers or comments. Parameters stay bound.
fn postgres_sql(sql: &str) -> Result<String> {
    let mut out = String::with_capacity(sql.len());
    let mut chars = sql.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' | '"' => {
                out.push(c);
                while let Some(next) = chars.next() {
                    out.push(next);
                    if next == c {
                        if chars.peek() == Some(&c) {
                            out.push(chars.next().unwrap_or(c));
                        } else {
                            break;
                        }
                    }
                }
            }
            '-' if chars.peek() == Some(&'-') => {
                out.push(c);
                for next in chars.by_ref() {
                    out.push(next);
                    if next == '\n' {
                        break;
                    }
                }
            }
            '/' if chars.peek() == Some(&'*') => {
                out.push(c);
                out.push(chars.next().unwrap_or('*'));
                while let Some(next) = chars.next() {
                    out.push(next);
                    if next == '*' && chars.peek() == Some(&'/') {
                        out.push(chars.next().unwrap_or('/'));
                        break;
                    }
                }
            }
            '?' => {
                if !chars.peek().is_some_and(char::is_ascii_digit) {
                    return Err(ApiError::internal("unnumbered database parameter"));
                }
                out.push('$');
            }
            _ => out.push(c),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod dialect_tests {
    use super::postgres_sql;
    #[test]
    fn only_rewrites_parameters() {
        assert_eq!(
            postgres_sql("SELECT ?1, ?12, '?2', 'it''s ?3', \"?4\" -- ?5\n/* ?6 */ WHERE x=?1")
                .unwrap(),
            "SELECT $1, $12, '?2', 'it''s ?3', \"?4\" -- ?5\n/* ?6 */ WHERE x=$1"
        );
        assert!(postgres_sql("SELECT ?").is_err());
    }
}

static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations-postgres");

/// Tests use distinct schemas in a disposable PostgreSQL database. Never point
/// TEST_DATABASE_URL at production; the test runner drops its container.
#[cfg(test)]
pub(crate) async fn test_database_url() -> String {
    let value = std::env::var("TEST_DATABASE_URL")
        .expect("TEST_DATABASE_URL must point to disposable PostgreSQL");
    let schema = format!("test_{:016x}", rand::random::<u64>());
    let pool = PgPool::connect(&value)
        .await
        .expect("connect test PostgreSQL");
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(&pool)
        .await
        .expect("create test schema");
    pool.close().await;
    let mut url = url::Url::parse(&value).expect("test database URL");
    url.query_pairs_mut()
        .append_pair("options", &format!("-c search_path={schema}"));
    url.to_string()
}

#[derive(Clone)]
pub struct PostgresDatabase {
    pool: PgPool,
}

impl PostgresDatabase {
    pub async fn connect_and_migrate(database_url: &str) -> Result<Self> {
        let options = PgConnectOptions::from_str(database_url)
            .map_err(|e| ApiError::internal(format!("parse db url failed: {}", e)))?;

        let pool = PgPoolOptions::new()
            .max_connections(6)
            .acquire_timeout(Duration::from_secs(10))
            .connect_with(options)
            .await
            .map_err(|e| ApiError::internal(format!("db connect failed: {}", e)))?;

        MIGRATOR
            .run(&pool)
            .await
            .map_err(|e| ApiError::internal(format!("migration failed: {}", e)))?;

        Ok(Self { pool })
    }

    fn bind_all<'q>(
        mut query: sqlx::query::Query<'q, sqlx::Postgres, PgArguments>,
        params: &'q [DbValue],
    ) -> sqlx::query::Query<'q, sqlx::Postgres, PgArguments> {
        for param in params {
            query = match param {
                DbValue::Null => query.bind(UntypedNull),
                DbValue::Integer(value) => query.bind(*value),
                DbValue::Text(value) => query.bind(value.clone()),
            };
        }
        query
    }

    fn row_to_json(row: &PgRow) -> Value {
        let mut out = Map::new();
        for (index, column) in row.columns().iter().enumerate() {
            let key = column.name();
            let value = if let Ok(value) = row.try_get::<Option<i64>, _>(index) {
                value.map(Value::from).unwrap_or(Value::Null)
            } else if let Ok(value) = row.try_get::<Option<i32>, _>(index) {
                value.map(Value::from).unwrap_or(Value::Null)
            } else if let Ok(value) = row.try_get::<Option<f64>, _>(index) {
                value.map(Value::from).unwrap_or(Value::Null)
            } else if let Ok(value) = row.try_get::<Option<String>, _>(index) {
                value.map(Value::from).unwrap_or(Value::Null)
            } else if let Ok(value) = row.try_get::<Option<Vec<u8>>, _>(index) {
                match value {
                    Some(bytes) => Value::from(general_purpose::STANDARD.encode(bytes)),
                    None => Value::Null,
                }
            } else {
                Value::Null
            };
            out.insert(key.to_string(), value);
        }
        Value::Object(out)
    }
}

#[async_trait]
impl Database for PostgresDatabase {
    async fn execute(&self, sql: &str, params: &[DbValue]) -> Result<u64> {
        let sql = postgres_sql(sql)?;
        let query = Self::bind_all(sqlx::query(&sql), params);
        let result = query
            .execute(&self.pool)
            .await
            .map_err(|e| ApiError::internal(format!("execute failed: {}", e)))?;
        Ok(result.rows_affected())
    }

    async fn query_opt_value(&self, sql: &str, params: &[DbValue]) -> Result<Option<Value>> {
        let sql = postgres_sql(sql)?;
        let query = Self::bind_all(sqlx::query(&sql), params);
        let row = query
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| ApiError::internal(format!("query_opt failed: {}", e)))?;
        match row {
            None => Ok(None),
            Some(row) => Ok(Some(Self::row_to_json(&row))),
        }
    }

    async fn query_all_value(&self, sql: &str, params: &[DbValue]) -> Result<Vec<Value>> {
        let sql = postgres_sql(sql)?;
        let query = Self::bind_all(sqlx::query(&sql), params);
        let rows = query
            .fetch_all(&self.pool)
            .await
            .map_err(|e| ApiError::internal(format!("query_all failed: {}", e)))?;

        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            out.push(Self::row_to_json(&row));
        }

        Ok(out)
    }

    async fn batch(&self, stmts: Vec<(&str, Vec<DbValue>)>) -> Result<()> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| ApiError::internal(format!("begin tx failed: {}", e)))?;

        for (sql, params) in stmts {
            let sql = postgres_sql(sql)?;
            let query = Self::bind_all(sqlx::query(&sql), &params);
            query
                .execute(&mut *tx)
                .await
                .map_err(|e| ApiError::internal(format!("batch execute failed: {}", e)))?;
        }

        tx.commit()
            .await
            .map_err(|e| ApiError::internal(format!("commit tx failed: {}", e)))?;

        Ok(())
    }
}
