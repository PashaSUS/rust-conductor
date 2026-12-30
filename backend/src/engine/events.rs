use serde_json::Value;

use super::WorkflowEngine;
use super::error::EngineError;
use crate::models::*;

impl WorkflowEngine {
    pub async fn register_event_handler(
        &self,
        handler: &EventHandler,
    ) -> Result<EventHandler, EngineError> {
        let json = serde_json::to_value(handler).map_err(|e| {
            tracing::error!(name = %handler.name, error = %e, "Failed to serialize event handler");
            EngineError::Serde(e.to_string())
        })?;
        sqlx::query(
            "INSERT INTO event_handler (name, event, definition) VALUES ($1, $2, $3)
             ON CONFLICT (name) DO UPDATE SET event = $2, definition = $3, updated_on = NOW()",
        )
        .bind(&handler.name)
        .bind(&handler.event)
        .bind(&json)
        .execute(self.shards.primary())
        .await
        .map_err(|e| {
            tracing::error!(name = %handler.name, error = %e, "DB error registering event handler");
            EngineError::Database(e.to_string())
        })?;
        Ok(handler.clone())
    }

    pub async fn get_event_handlers(&self) -> Result<Vec<EventHandler>, EngineError> {
        let rows =
            sqlx::query_scalar::<_, Value>("SELECT definition FROM event_handler ORDER BY name")
                .fetch_all(self.shards.primary())
                .await
                .map_err(|e| EngineError::Database(e.to_string()))?;
        rows.into_iter()
            .map(|r| serde_json::from_value(r).map_err(|e| EngineError::Serde(e.to_string())))
            .collect()
    }

    pub async fn get_event_handlers_for_event(
        &self,
        event: &str,
        active_only: bool,
    ) -> Result<Vec<EventHandler>, EngineError> {
        let query = if active_only {
            "SELECT definition FROM event_handler WHERE event = $1 AND (definition->>'active')::bool = true"
        } else {
            "SELECT definition FROM event_handler WHERE event = $1"
        };
        let rows = sqlx::query_scalar::<_, Value>(query)
            .bind(event)
            .fetch_all(self.shards.primary())
            .await
            .map_err(|e| EngineError::Database(e.to_string()))?;
        rows.into_iter()
            .map(|r| serde_json::from_value(r).map_err(|e| EngineError::Serde(e.to_string())))
            .collect()
    }

    pub async fn delete_event_handler(&self, name: &str) -> Result<(), EngineError> {
        let result = sqlx::query("DELETE FROM event_handler WHERE name = $1")
            .bind(name)
            .execute(self.shards.primary())
            .await
            .map_err(|e| EngineError::Database(e.to_string()))?;
        if result.rows_affected() == 0 {
            return Err(EngineError::NotFound(format!(
                "EventHandler with name {name} not found!"
            )));
        }
        Ok(())
    }
}
