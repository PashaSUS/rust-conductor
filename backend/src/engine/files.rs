//! Files that belong to a workflow. Their content is stored next to it and is
//! deleted with it.

use serde_json::{Value, json};
use uuid::Uuid;

use super::WorkflowEngine;
use super::error::EngineError;

/// Largest file that can be uploaded.
pub const MAX_FILE_BYTES: usize = 100 * 1024 * 1024;

const COLUMNS: &str = "file_id, workflow_id, task_id, file_name, content_type, uploaded, \
     COALESCE(octet_length(content), 0)::bigint AS size, content IS NOT NULL AS has_content, \
     (EXTRACT(EPOCH FROM created_on) * 1000)::bigint AS created, \
     (EXTRACT(EPOCH FROM updated_on) * 1000)::bigint AS updated";

#[derive(sqlx::FromRow)]
pub struct WorkflowFile {
    pub file_id: String,
    pub workflow_id: String,
    pub task_id: Option<String>,
    pub file_name: Option<String>,
    pub content_type: Option<String>,
    pub uploaded: bool,
    pub size: i64,
    has_content: bool,
    pub created: i64,
    updated: i64,
}

impl WorkflowFile {
    pub fn handle(&self) -> String {
        format!("conductor://file/{}", self.file_id)
    }

    pub fn status(&self) -> &'static str {
        if self.uploaded {
            "UPLOADED"
        } else {
            "UPLOADING"
        }
    }

    /// As in Conductor's API.
    pub fn details(&self) -> Value {
        let mut details = json!({
            "fileHandleId": self.handle(),
            "fileName": self.file_name,
            "contentType": self.content_type,
            "fileSize": self.size,
            "storageType": "CONDUCTOR",
            "uploadStatus": self.status(),
            "workflowId": self.workflow_id,
            "taskId": self.task_id,
            "createdAt": self.created,
            "updatedAt": self.updated,
        });
        if let Some(fields) = details.as_object_mut() {
            fields.retain(|_, value| !value.is_null());
        }
        details
    }
}

fn db_error(e: sqlx::Error) -> EngineError {
    EngineError::Database(e.to_string())
}

/// Files are named by id or by handle.
fn id_of(file: &str) -> &str {
    file.strip_prefix("conductor://file/").unwrap_or(file)
}

fn missing(file: &str) -> EngineError {
    EngineError::NotFound(format!("File not found: {}", id_of(file)))
}

impl WorkflowEngine {
    pub async fn create_file(
        &self,
        workflow_id: &str,
        task_id: Option<&str>,
        file_name: Option<&str>,
        content_type: Option<&str>,
    ) -> Result<WorkflowFile, EngineError> {
        self.get_workflow_status(workflow_id, false).await?;
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "INSERT INTO workflow_file (file_id, workflow_id, task_id, file_name, content_type) \
             VALUES ($1, $2, $3, $4, $5) RETURNING {COLUMNS}"
        )))
        .bind(Uuid::new_v4().to_string())
        .bind(workflow_id)
        .bind(task_id)
        .bind(file_name)
        .bind(content_type)
        .fetch_one(self.shards.shard_for(workflow_id))
        .await
        .map_err(db_error)
    }

    pub async fn get_file(
        &self,
        workflow_id: &str,
        file: &str,
    ) -> Result<WorkflowFile, EngineError> {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM workflow_file WHERE workflow_id = $1 AND file_id = $2"
        )))
        .bind(workflow_id)
        .bind(id_of(file))
        .fetch_optional(self.shards.shard_for(workflow_id))
        .await
        .map_err(db_error)?
        .ok_or_else(|| missing(file))
    }

    /// Store the content. An uploaded file does not change any more.
    pub async fn write_file(
        &self,
        workflow_id: &str,
        file: &str,
        content: &[u8],
    ) -> Result<(), EngineError> {
        let written = sqlx::query(
            "UPDATE workflow_file SET content = $3, updated_on = NOW() \
             WHERE workflow_id = $1 AND file_id = $2 AND NOT uploaded",
        )
        .bind(workflow_id)
        .bind(id_of(file))
        .bind(content)
        .execute(self.shards.shard_for(workflow_id))
        .await
        .map_err(db_error)?;
        if written.rows_affected() == 0 {
            self.get_file(workflow_id, file).await?;
            return Err(EngineError::InvalidState(format!(
                "File already uploaded: {}",
                id_of(file)
            )));
        }
        Ok(())
    }

    /// The upload is over, so the file can be downloaded.
    pub async fn finish_file(
        &self,
        workflow_id: &str,
        file: &str,
    ) -> Result<WorkflowFile, EngineError> {
        let found = self.get_file(workflow_id, file).await?;
        if !found.has_content {
            return Err(EngineError::InvalidInput(format!(
                "File has no content yet: {}",
                found.file_id
            )));
        }
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "UPDATE workflow_file SET uploaded = TRUE, updated_on = NOW() \
             WHERE workflow_id = $1 AND file_id = $2 RETURNING {COLUMNS}"
        )))
        .bind(workflow_id)
        .bind(&found.file_id)
        .fetch_optional(self.shards.shard_for(workflow_id))
        .await
        .map_err(db_error)?
        .ok_or_else(|| missing(file))
    }

    /// A file that can be downloaded.
    pub async fn uploaded_file(
        &self,
        workflow_id: &str,
        file: &str,
    ) -> Result<WorkflowFile, EngineError> {
        let found = self.get_file(workflow_id, file).await?;
        if !found.uploaded {
            return Err(EngineError::InvalidInput(format!(
                "File not yet uploaded: {}, status={}",
                found.file_id,
                found.status()
            )));
        }
        Ok(found)
    }

    pub async fn read_file(
        &self,
        workflow_id: &str,
        file: &str,
    ) -> Result<(WorkflowFile, Vec<u8>), EngineError> {
        let found = self.uploaded_file(workflow_id, file).await?;
        let content: Option<Vec<u8>> = sqlx::query_scalar(
            "SELECT content FROM workflow_file WHERE workflow_id = $1 AND file_id = $2 AND content IS NOT NULL",
        )
        .bind(workflow_id)
        .bind(&found.file_id)
        .fetch_optional(self.shards.shard_for(workflow_id))
        .await
        .map_err(db_error)?;
        content
            .map(|content| (found, content))
            .ok_or_else(|| missing(file))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn details_have_conductors_names_and_no_nulls() {
        let file = WorkflowFile {
            file_id: "f".into(),
            workflow_id: "w".into(),
            task_id: None,
            file_name: Some("a.txt".into()),
            content_type: None,
            uploaded: false,
            size: 0,
            has_content: false,
            created: 1,
            updated: 2,
        };
        assert_eq!(
            file.details(),
            json!({
                "fileHandleId": "conductor://file/f", "fileName": "a.txt", "fileSize": 0,
                "storageType": "CONDUCTOR", "uploadStatus": "UPLOADING", "workflowId": "w",
                "createdAt": 1, "updatedAt": 2,
            })
        );
        assert_eq!(id_of("conductor://file/f"), "f");
        assert_eq!(id_of("f"), "f");
    }
}
