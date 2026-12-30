//! Bulk workflow operations — pause, resume, retry, restart, terminate multiple
//! workflows concurrently and collect per-workflow success/failure results.

use std::collections::HashMap;

use futures::future::join_all;

use super::WorkflowEngine;
use super::error::EngineError;
use crate::models::*;

impl WorkflowEngine {
    // ── Bulk Operations ──

    pub async fn bulk_pause(&self, workflow_ids: &[String]) -> Result<BulkResponse, EngineError> {
        let futs: Vec<_> = workflow_ids
            .iter()
            .map(|id| {
                let id = id.clone();
                async move { (id.clone(), self.pause_workflow(&id).await) }
            })
            .collect();
        Ok(collect_bulk_results(join_all(futs).await))
    }

    pub async fn bulk_resume(&self, workflow_ids: &[String]) -> Result<BulkResponse, EngineError> {
        let futs: Vec<_> = workflow_ids
            .iter()
            .map(|id| {
                let id = id.clone();
                async move { (id.clone(), self.resume_workflow(&id).await) }
            })
            .collect();
        Ok(collect_bulk_results(join_all(futs).await))
    }

    pub async fn bulk_retry(&self, workflow_ids: &[String]) -> Result<BulkResponse, EngineError> {
        let futs: Vec<_> = workflow_ids
            .iter()
            .map(|id| {
                let id = id.clone();
                async move {
                    let result = self.retry_workflow(&id, false).await;
                    (id, result)
                }
            })
            .collect();
        Ok(collect_bulk_results(join_all(futs).await))
    }

    pub async fn bulk_restart(
        &self,
        workflow_ids: &[String],
        use_latest_definitions: bool,
    ) -> Result<BulkResponse, EngineError> {
        let futs: Vec<_> = workflow_ids
            .iter()
            .map(|id| {
                let id = id.clone();
                async move {
                    let result = self.restart_workflow(&id, use_latest_definitions).await;
                    (id, result)
                }
            })
            .collect();
        Ok(collect_bulk_results(join_all(futs).await))
    }

    pub async fn bulk_terminate(
        &self,
        workflow_ids: &[String],
        reason: Option<&str>,
    ) -> Result<BulkResponse, EngineError> {
        let futs: Vec<_> = workflow_ids
            .iter()
            .map(|id| {
                let id = id.clone();
                async move { (id.clone(), self.terminate_workflow(&id, reason).await) }
            })
            .collect();
        Ok(collect_bulk_results(join_all(futs).await))
    }

    /// Removes workflows, terminating them first when `terminate` is set.
    pub async fn bulk_remove(
        &self,
        workflow_ids: &[String],
        archive: bool,
        terminate: bool,
        reason: Option<&str>,
    ) -> Result<BulkResponse, EngineError> {
        let futs = workflow_ids.iter().map(|id| async move {
            let removed = if terminate {
                self.terminate_and_remove(id, reason, archive).await
            } else {
                self.delete_workflow(id, archive).await
            };
            (id.clone(), removed)
        });
        Ok(collect_bulk_results(join_all(futs).await))
    }

    pub async fn terminate_and_remove(
        &self,
        workflow_id: &str,
        reason: Option<&str>,
        archive: bool,
    ) -> Result<(), EngineError> {
        self.terminate_workflow(workflow_id, reason).await?;
        self.delete_workflow(workflow_id, archive).await
    }
}

fn collect_bulk_results(results: Vec<(String, Result<(), EngineError>)>) -> BulkResponse {
    let mut successful = vec![];
    let mut errors = HashMap::new();
    for (id, result) in results {
        match result {
            Ok(()) => successful.push(id),
            Err(e) => {
                errors.insert(id, e.to_string());
            }
        }
    }
    BulkResponse {
        bulk_successful_results: successful,
        bulk_error_results: errors,
    }
}

#[cfg(test)]
mod tests {
    use super::collect_bulk_results;
    use crate::engine::EngineError;

    #[test]
    fn collect_bulk_results_splits_successes_and_errors() {
        let response = collect_bulk_results(vec![
            ("wf-ok".to_string(), Ok(())),
            (
                "wf-missing".to_string(),
                Err(EngineError::NotFound("missing".to_string())),
            ),
        ]);

        assert_eq!(response.bulk_successful_results, vec!["wf-ok"]);
        assert_eq!(
            response.bulk_error_results.get("wf-missing"),
            Some(&"missing".to_string())
        );
    }

    #[test]
    fn collect_bulk_results_handles_empty_batches() {
        let response = collect_bulk_results(vec![]);
        assert!(response.bulk_successful_results.is_empty());
        assert!(response.bulk_error_results.is_empty());
    }
}
