//! Stored schemas, by name and version. They live on the primary shard.

use serde_json::{Value, json};

use super::WorkflowEngine;
use super::error::EngineError;
use crate::models::SchemaDef;

type SchemaRow = (Value, i64, i64);

const SELECT: &str = "SELECT definition, (EXTRACT(EPOCH FROM created_on) * 1000)::bigint, \
                      (EXTRACT(EPOCH FROM updated_on) * 1000)::bigint FROM schema_def";

fn db_error(e: sqlx::Error) -> EngineError {
    EngineError::Database(e.to_string())
}

fn from_row((mut schema, created, updated): SchemaRow) -> Value {
    schema["createTime"] = json!(created);
    schema["updateTime"] = json!(updated);
    schema
}

/// Check a schema and drop what is empty or set by the server.
fn normalised(mut schema: Value) -> Result<(String, Value), EngineError> {
    let invalid = |why: &str| EngineError::InvalidInput(why.to_string());
    let fields = schema
        .as_object_mut()
        .ok_or_else(|| invalid("A schema must be an object"))?;
    let name = fields
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_string();
    if name.is_empty() {
        return Err(invalid("Schema name cannot be blank"));
    }
    if fields.get("version").is_none_or(|v| v.is_null() || *v == 0) {
        fields.insert("version".into(), json!(1));
    }
    let checked: SchemaDef = serde_json::from_value(schema)
        .map_err(|e| EngineError::InvalidInput(format!("Invalid schema {name}: {e}")))?;
    if checked.version < 1 {
        return Err(invalid("Schema version must be positive"));
    }
    let mut schema = json!(checked);
    if let Some(fields) = schema.as_object_mut() {
        fields.retain(|_, value| !value.is_null());
        fields.insert("name".into(), json!(name));
    }
    Ok((name, schema))
}

impl WorkflowEngine {
    /// Save schemas, all or none. With `new_version` each gets the version after
    /// its latest one, otherwise an existing version is replaced.
    pub async fn save_schemas(
        &self,
        schemas: Vec<Value>,
        new_version: bool,
    ) -> Result<(), EngineError> {
        let mut schemas = schemas
            .into_iter()
            .map(normalised)
            .collect::<Result<Vec<_>, _>>()?;
        // Always in the same order, so that two requests cannot block each other.
        schemas.sort_by(|a, b| a.0.cmp(&b.0));

        let mut tx = self.shards.primary().begin().await.map_err(db_error)?;
        for (name, mut schema) in schemas {
            sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('schema:' || $1, 0))")
                .bind(&name)
                .execute(&mut *tx)
                .await
                .map_err(db_error)?;
            if new_version {
                let latest: i32 = sqlx::query_scalar(
                    "SELECT COALESCE(MAX(version), 0) FROM schema_def WHERE name = $1",
                )
                .bind(&name)
                .fetch_one(&mut *tx)
                .await
                .map_err(db_error)?;
                schema["version"] = json!(latest + 1);
            }
            sqlx::query(
                "INSERT INTO schema_def (name, version, definition) VALUES ($1, ($2->>'version')::int, $2) \
                 ON CONFLICT (name, version) DO UPDATE SET definition = $2, updated_on = NOW()",
            )
            .bind(&name)
            .bind(&schema)
            .execute(&mut *tx)
            .await
            .map_err(db_error)?;
        }
        tx.commit().await.map_err(db_error)
    }

    /// Every version of every schema.
    pub async fn list_schemas(&self) -> Result<Vec<Value>, EngineError> {
        let rows: Vec<SchemaRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "{SELECT} ORDER BY name, version"
        )))
        .fetch_all(self.shards.primary())
        .await
        .map_err(db_error)?;
        Ok(rows.into_iter().map(from_row).collect())
    }

    /// One schema, the latest version unless one is named.
    pub async fn get_schema(&self, name: &str, version: Option<i32>) -> Result<Value, EngineError> {
        let row: Option<SchemaRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "{SELECT} WHERE name = $1 AND ($2::int IS NULL OR version = $2) ORDER BY version DESC LIMIT 1"
        )))
        .bind(name)
        .bind(version)
        .fetch_optional(self.shards.primary())
        .await
        .map_err(db_error)?;
        row.map(from_row).ok_or_else(|| {
            let version = version.map_or(String::new(), |v| format!(" and version {v}"));
            EngineError::NotFound(format!("No such schema found by name {name}{version}"))
        })
    }

    /// Delete one version, or all of them.
    pub async fn delete_schema(&self, name: &str, version: Option<i32>) -> Result<(), EngineError> {
        let deleted = sqlx::query(
            "DELETE FROM schema_def WHERE name = $1 AND ($2::int IS NULL OR version = $2)",
        )
        .bind(name)
        .bind(version)
        .execute(self.shards.primary())
        .await
        .map_err(db_error)?;
        if deleted.rows_affected() == 0 {
            let version = version.map_or(String::new(), |v| format!(" and version {v}"));
            return Err(EngineError::NotFound(format!(
                "No schema found by name {name}{version}"
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schemas_are_checked_and_tidied() {
        let (name, schema) = normalised(
            json!({ "name": " s ", "type": "JSON", "data": { "a": 1 }, "ownerApp": null }),
        )
        .unwrap();
        assert_eq!(name, "s");
        assert_eq!(
            schema,
            json!({ "name": "s", "version": 1, "type": "JSON", "data": { "a": 1 } })
        );
        for bad in [
            json!({ "type": "JSON" }),
            json!({ "name": "", "type": "JSON" }),
            json!({ "name": "s", "type": "XML" }),
            json!({ "name": "s", "type": "JSON", "version": -1 }),
            json!("s"),
        ] {
            assert!(matches!(normalised(bad), Err(EngineError::InvalidInput(_))));
        }
    }
}
