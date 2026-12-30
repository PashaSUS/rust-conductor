//! Large payloads that clients upload on their own and then name in a request
//! (`externalInputPayloadStoragePath`, `externalOutputPayloadStoragePath`). The
//! engine copies them into the workflow or task, so they are only kept for a while.

use serde_json::Value;
use uuid::Uuid;

use super::WorkflowEngine;
use super::error::EngineError;

/// Largest payload that can be uploaded.
pub const MAX_PAYLOAD_BYTES: usize = 50 * 1024 * 1024;

fn db_error(e: sqlx::Error) -> EngineError {
    EngineError::Database(e.to_string())
}

/// The path to use for a payload. Without one, a new path is made up.
pub fn payload_path(wanted: &str) -> String {
    match wanted.trim().trim_matches('/') {
        "" => format!("{}.json", Uuid::new_v4()),
        path => path.to_string(),
    }
}

impl WorkflowEngine {
    pub async fn save_payload(&self, path: &str, data: &Value) -> Result<(), EngineError> {
        sqlx::query(
            "INSERT INTO external_payload (path, data) VALUES ($1, $2) \
             ON CONFLICT (path) DO UPDATE SET data = $2, created_on = NOW()",
        )
        .bind(path)
        .bind(data)
        .execute(self.shards.primary())
        .await
        .map_err(db_error)?;
        Ok(())
    }

    pub async fn find_payload(&self, path: &str) -> Result<Option<Value>, EngineError> {
        sqlx::query_scalar("SELECT data FROM external_payload WHERE path = $1")
            .bind(path)
            .fetch_optional(self.shards.primary())
            .await
            .map_err(db_error)
    }

    /// The payload a request names instead of having it in its body.
    pub(crate) async fn named_payload(
        &self,
        path: Option<&str>,
    ) -> Result<Option<Value>, EngineError> {
        let Some(path) = path.map(str::trim).filter(|path| !path.is_empty()) else {
            return Ok(None);
        };
        match self.find_payload(path.trim_matches('/')).await? {
            Some(data) => Ok(Some(data)),
            None => Err(EngineError::InvalidInput(format!(
                "No payload was uploaded to {path}"
            ))),
        }
    }

    pub(crate) async fn prune_payloads(&self) -> Result<(), EngineError> {
        sqlx::query("DELETE FROM external_payload WHERE created_on < NOW() - INTERVAL '1 day'")
            .execute(self.shards.primary())
            .await
            .map_err(db_error)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_blank_path_gets_a_new_one() {
        assert_eq!(payload_path("/a/b.json"), "a/b.json");
        let made_up = payload_path(" ");
        assert!(made_up.ends_with(".json") && made_up.len() > 30);
        assert_ne!(made_up, payload_path(""));
    }
}
