//! The rest of Conductor's API, described in one table.

use utoipa::openapi::path::{
    HttpMethod, OperationBuilder, ParameterBuilder, ParameterIn, PathItemBuilder,
};
use utoipa::openapi::request_body::RequestBodyBuilder;
use utoipa::openapi::response::ResponseBuilder;
use utoipa::openapi::schema::ObjectBuilder;
use utoipa::openapi::{ContentBuilder, PathsBuilder, Required};

/// What a request or an answer holds.
#[derive(Clone, Copy, PartialEq)]
enum Body {
    None,
    Json,
    Text,
    Binary,
}
use Body::{Binary, Json, None as Empty, Text};

/// Method, path, summary, query parameters, request, answer.
type Operation = (
    &'static str,
    &'static str,
    &'static str,
    &'static [&'static str],
    Body,
    Body,
);

const PAGE: &[&str] = &["start", "size", "sort", "freeText", "query"];
const LOCATION: &[&str] = &["path", "operation", "payloadType"];

#[rustfmt::skip]
const OPERATIONS: &[Operation] = &[
    ("GET", "/api/workflow/search-by-tasks", "Search workflows by conditions on their tasks", PAGE, Empty, Json),
    ("GET", "/api/workflow/search-by-tasks-v2", "Search workflows by their tasks, with whole workflows as results", PAGE, Empty, Json),
    ("POST", "/api/workflow/test", "Run a workflow definition with made-up task results", &[], Json, Json),
    ("POST", "/api/workflow/execute/{name}/{version}", "Start a workflow and wait until it ends or blocks",
        &["requestId", "waitUntilTaskRef", "waitForSeconds", "consistency", "returnStrategy"], Json, Json),
    ("POST", "/api/workflow/{workflowId}/resetcallbacks", "Make tasks that wait for their callback time available at once", &[], Empty, Empty),
    ("GET", "/api/workflow/external-storage-location", "Get where to upload or download a large payload", LOCATION, Empty, Json),
    ("GET", "/api/workflow/externalstoragelocation", "Get where to upload or download a large payload", LOCATION, Empty, Json),
    ("GET", "/api/tasks/external-storage-location", "Get where to upload or download a large payload", LOCATION, Empty, Json),
    ("GET", "/api/tasks/externalstoragelocation", "Get where to upload or download a large payload", LOCATION, Empty, Json),
    ("GET", "/api/external/postgres/{externalPayloadPath}", "Download a large payload", &[], Empty, Json),
    ("PUT", "/api/external/postgres/{externalPayloadPath}", "Upload a large payload; it is kept for a day", &[], Json, Empty),
    ("POST", "/api/tasks/{workflowId}/{taskRefName}/{status}/sync", "Update a task by reference name and return its workflow", &["workerid"], Json, Json),
    ("POST", "/api/tasks/{workflowId}/{status}/signal", "Finish the WAIT task a workflow is blocked on", &[], Json, Empty),
    ("POST", "/api/tasks/{workflowId}/{status}/signal/sync", "Finish the WAIT task a workflow is blocked on, then wait until it ends or blocks again",
        &["returnStrategy", "timeoutMillis"], Json, Json),
    ("GET", "/api/admin/queues", "Get the number of tasks in every queue", &["verbose"], Empty, Json),
    ("POST", "/api/admin/sweep/requeue/{workflowId}", "Have a workflow looked at now", &[], Empty, Text),
    ("POST", "/api/admin/consistency/verifyAndRepair/{workflowId}", "Queue the waiting tasks of a workflow again", &[], Empty, Text),
    ("GET", "/api/queue/", "Get the queues for external events", &[], Empty, Json),
    ("GET", "/api/queue/size", "Get the sizes of the queues for external events", &[], Empty, Json),
    ("POST", "/api/queue/update/{workflowId}/{taskRefName}/{status}", "Update a waiting task by reference name", &[], Json, Empty),
    ("POST", "/api/queue/update/{workflowId}/task/{taskId}/{status}", "Update a waiting task by id", &[], Json, Empty),
    ("GET", "/api/schema", "List schemas", &["short"], Empty, Json),
    ("POST", "/api/schema", "Save schemas", &["newVersion"], Json, Empty),
    ("GET", "/api/schema/{name}", "Get the latest version of a schema", &[], Empty, Json),
    ("DELETE", "/api/schema/{name}", "Delete all versions of a schema", &[], Empty, Empty),
    ("GET", "/api/schema/{name}/{version}", "Get a version of a schema", &[], Empty, Json),
    ("DELETE", "/api/schema/{name}/{version}", "Delete a version of a schema", &[], Empty, Empty),
    ("GET", "/api/secrets", "List the names of the secrets", &[], Empty, Json),
    ("POST", "/api/secrets", "List the names of the secrets", &[], Empty, Json),
    ("GET", "/api/secrets/v2", "List the secrets without their values", &[], Empty, Json),
    ("GET", "/api/secrets/{key}", "Get the value of a secret", &[], Empty, Text),
    ("PUT", "/api/secrets/{key}", "Not possible: secrets come from the server's environment", &[], Text, Json),
    ("DELETE", "/api/secrets/{key}", "Not possible: secrets come from the server's environment", &[], Empty, Json),
    ("GET", "/api/secrets/{key}/exists", "Check whether a secret exists", &[], Empty, Json),
    ("GET", "/api/environment", "List the environment variables for workflows", &[], Empty, Json),
    ("GET", "/api/environment/{key}", "Get an environment variable for workflows", &[], Empty, Text),
    ("GET", "/api/scheduler/schedules", "List schedules", &["workflowName"], Empty, Json),
    ("POST", "/api/scheduler/schedules", "Create or replace a schedule", &[], Json, Json),
    ("GET", "/api/scheduler/schedules/search", "Search schedules",
        &["workflowName", "scheduleName", "paused", "freeText", "start", "size", "sort"], Empty, Json),
    ("GET", "/api/scheduler/schedules/{name}", "Get a schedule", &[], Empty, Json),
    ("DELETE", "/api/scheduler/schedules/{name}", "Delete a schedule", &[], Empty, Empty),
    ("PUT", "/api/scheduler/schedules/{name}/pause", "Pause a schedule", &["reason"], Empty, Empty),
    ("PUT", "/api/scheduler/schedules/{name}/resume", "Resume a schedule", &[], Empty, Empty),
    ("PUT", "/api/scheduler/bulk/pause", "Pause several schedules", &[], Json, Json),
    ("PUT", "/api/scheduler/bulk/resume", "Resume several schedules", &[], Json, Json),
    ("GET", "/api/scheduler/search/executions", "Search the runs of schedules in the last 7 days", PAGE, Empty, Json),
    ("GET", "/api/scheduler/nextFewSchedules", "Get the next times of a cron expression",
        &["cronExpression", "scheduleStartTime", "scheduleEndTime", "limit"], Empty, Json),
    ("GET", "/api/scheduler/admin/pause", "Pause all schedules", &[], Empty, Json),
    ("GET", "/api/scheduler/admin/resume", "Resume all schedules", &[], Empty, Json),
    ("GET", "/api/scheduler/admin/requeue", "Look for due schedules now", &[], Empty, Json),
    ("POST", "/api/files", "Create a file of a workflow", &[], Json, Json),
    ("GET", "/api/files/{workflowId}/{fileId}", "Get a file's details", &[], Empty, Json),
    ("GET", "/api/files/content/{workflowId}/{fileId}", "Download a file", &[], Empty, Binary),
    ("PUT", "/api/files/content/{workflowId}/{fileId}", "Upload a file's content, up to 100 MB", &[], Binary, Empty),
    ("GET", "/api/files/{workflowId}/{fileId}/upload-url", "Get where to upload a file's content", &[], Empty, Json),
    ("GET", "/api/files/{workflowId}/{fileId}/download-url", "Get where to download a file", &[], Empty, Json),
    ("POST", "/api/files/{workflowId}/{fileId}/upload-complete", "Finish the upload of a file", &[], Empty, Json),
    ("POST", "/api/files/{workflowId}/{fileId}/multipart", "Not possible: files are uploaded in one part", &[], Empty, Json),
    ("DELETE", "/api/files/{workflowId}/{fileId}/multipart/{uploadId}", "Does nothing: files are uploaded in one part", &[], Empty, Empty),
    ("GET", "/api/files/{workflowId}/{fileId}/multipart/{uploadId}/part/{partNumber}", "Not possible: files are uploaded in one part", &[], Empty, Json),
    ("POST", "/api/files/{workflowId}/{fileId}/multipart/{uploadId}/complete", "Not possible: files are uploaded in one part", &[], Json, Json),
    ("GET", "/api/agent/list", "List the agents", &[], Empty, Json),
    ("POST", "/api/agent/compile", "Show the workflow that an agent becomes", &[], Json, Json),
    ("POST", "/api/agent/inspect-plan", "Check a plan and show the workflow it becomes", &[], Json, Json),
    ("POST", "/api/agent/deploy", "Register an agent", &[], Json, Json),
    ("POST", "/api/agent/start", "Register an agent, or take a registered one, and run it", &[], Json, Json),
    ("GET", "/api/agent/{name}", "Get the description an agent was made from", &["version"], Empty, Json),
    ("DELETE", "/api/agent/{name}", "Delete an agent", &["version"], Empty, Empty),
    ("GET", "/api/agent/definitions/{name}", "Get the workflow definition of an agent", &["version"], Empty, Json),
    ("GET", "/api/agent/stream/{executionId}", "Follow a run as server-sent events", &[], Empty, Text),
    ("POST", "/api/agent/events/{executionId}", "Add an event to the stream of a run", &[], Json, Empty),
    ("GET", "/api/agent/{executionId}/status", "Get the state of a run, and what it waits for", &[], Empty, Json),
    ("POST", "/api/agent/{executionId}/respond", "Answer the question or approval a run waits for", &[], Json, Empty),
    ("POST", "/api/agent/{executionId}/signal", "Tell a run something it reads before its next step", &[], Json, Empty),
    ("POST", "/api/agent/{executionId}/stop", "Let a run end after its current step", &[], Empty, Empty),
    ("PUT", "/api/agent/{executionId}/pause", "Pause a run", &[], Empty, Empty),
    ("PUT", "/api/agent/{executionId}/resume", "Resume a run", &[], Empty, Empty),
    ("DELETE", "/api/agent/{executionId}/cancel", "Cancel a run", &["reason"], Empty, Empty),
    ("POST", "/api/agent/{executionId}/tasks", "Add a task to a run", &[], Json, Json),
    ("POST", "/api/agent/tasks/{executionId}/{referenceTaskName}/{status}", "Update a task of a run", &[], Json, Empty),
    ("GET", "/api/agent/tasks/{taskId}/log", "Get the logs of a task", &[], Empty, Json),
    ("GET", "/api/agent/executions", "Find runs", &["agentName", "status", "sessionId", "classifier", "start", "size", "sort", "freeText"], Empty, Json),
    ("GET", "/api/agent/executions/search", "Search runs with a query", &["start", "size", "sort", "freeText", "query", "classifier"], Empty, Json),
    ("POST", "/api/agent/executions/prune", "Delete old runs", &["olderThanDays", "archiveTasks"], Empty, Json),
    ("GET", "/api/agent/executions/{executionId}", "Get a run", &[], Empty, Json),
    ("DELETE", "/api/agent/executions/{executionId}", "Cancel a run", &["reason"], Empty, Empty),
    ("GET", "/api/agent/executions/{executionId}/full", "Get a run with all its tasks", &[], Empty, Json),
    ("GET", "/api/agent/executions/{executionId}/tasks", "List the tasks of a run", &["status", "count", "start"], Empty, Json),
    ("POST", "/api/agent/executions/{executionId}/restart", "Restart a run", &["useLatestDefinitions"], Empty, Empty),
    ("POST", "/api/agent/executions/{executionId}/retry", "Retry a run", &["resumeSubworkflowTasks"], Empty, Empty),
    ("POST", "/api/agent/executions/{executionId}/rerun", "Run again from a task", &[], Json, Text),
    ("DELETE", "/api/agent/executions/{executionId}/record", "Delete a run", &["archiveTasks"], Empty, Empty),
    ("PUT", "/api/agent/executions/bulk/pause", "Pause several runs", &[], Json, Empty),
    ("PUT", "/api/agent/executions/bulk/resume", "Resume several runs", &[], Json, Empty),
    ("POST", "/api/agent/executions/bulk/restart", "Restart several runs", &["useLatestDefinitions"], Json, Empty),
    ("POST", "/api/agent/executions/bulk/retry", "Retry several runs", &[], Json, Empty),
    ("POST", "/api/agent/executions/bulk/terminate", "Cancel several runs", &["reason"], Json, Empty),
    ("POST", "/api/agent/execution", "Record a run that something else drives", &[], Json, Json),
    ("GET", "/api/agent/execution/{executionId}", "Get a run in short, with its tokens", &[], Empty, Json),
    ("POST", "/api/agent/execution/{executionId}/complete", "End a recorded run", &[], Json, Empty),
    ("POST", "/api/a2a/agent-card", "Get the card of an agent elsewhere", &[], Json, Json),
    ("POST", "/api/a2a/callback/{taskId}", "Tell that an agent elsewhere is done", &[], Json, Empty),
    ("GET", "/api/providers/status", "Show which model providers can be used", &[], Empty, Json),
];

/// The names in braces in a path.
fn path_parameters(path: &str) -> impl Iterator<Item = &str> {
    path.split('/')
        .filter_map(|part| part.strip_prefix('{')?.strip_suffix('}'))
}

/// `GET /api/schema/{name}` is `getSchemaByName`.
fn operation_id(method: &str, path: &str) -> String {
    let mut id = method.to_lowercase();
    let words = path.trim_start_matches("/api/").split(['/', '-']);
    for word in words.filter(|word| !word.is_empty()) {
        let (by, word) = match word.strip_prefix('{') {
            Some(name) => ("By", name.trim_end_matches('}')),
            None => ("", word),
        };
        let (first, rest) = word.split_at(1);
        id.push_str(by);
        id.push_str(&first.to_uppercase());
        id.push_str(rest);
    }
    id
}

fn media(body: Body) -> &'static str {
    match body {
        Text => "text/plain",
        Binary => "application/octet-stream",
        _ => "application/json",
    }
}

fn success(method: &str, path: &str, answer: Body) -> &'static str {
    match (method, path) {
        ("PUT" | "DELETE", "/api/secrets/{key}") => "501",
        ("POST", "/api/files") => "201",
        ("PUT", path) if path.contains("/content/") || path.contains("/external/") => "204",
        (_, path) if path.ends_with("/resetcallbacks") => "204",
        ("DELETE", path) if path.contains("/multipart/") => "204",
        (_, path) if path.contains("/multipart") && answer == Json => "500",
        _ => "200",
    }
}

/// Add these operations to the others.
pub fn describe(paths: PathsBuilder) -> PathsBuilder {
    let content = || {
        ContentBuilder::new()
            .schema(Some(ObjectBuilder::new()))
            .build()
    };
    OPERATIONS.iter().fold(
        paths,
        |paths, (method, path, summary, query, request, answer)| {
            let tag = path.split('/').nth(2).unwrap_or("conductor");
            let mut operation = OperationBuilder::new()
                .tags(Some(vec![tag.to_string()]))
                .summary(Some(*summary))
                .operation_id(Some(operation_id(method, path)));
            let in_path = path_parameters(path).map(|name| (name, ParameterIn::Path));
            let in_query = query.iter().map(|name| (*name, ParameterIn::Query));
            for (name, place) in in_path.chain(in_query) {
                let required = match place {
                    ParameterIn::Path => Required::True,
                    _ => Required::False,
                };
                operation = operation.parameter(
                    ParameterBuilder::new()
                        .name(name)
                        .parameter_in(place)
                        .required(required),
                );
            }
            if *request != Empty {
                let body = RequestBodyBuilder::new().content(media(*request), content());
                operation = operation.request_body(Some(body.build()));
            }
            let mut response = ResponseBuilder::new().description(*summary);
            if *answer != Empty {
                response = response.content(media(*answer), content());
            }
            operation = operation.response(success(method, path, *answer), response);
            let method = match *method {
                "POST" => HttpMethod::Post,
                "PUT" => HttpMethod::Put,
                "DELETE" => HttpMethod::Delete,
                _ => HttpMethod::Get,
            };
            paths.path(
                *path,
                PathItemBuilder::new().operation(method, operation).build(),
            )
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_give_parameters_and_ids() {
        let path = "/api/schema/{name}/{version}";
        let names: Vec<_> = path_parameters(path).collect();
        assert_eq!(names, ["name", "version"]);
        assert_eq!(operation_id("GET", path), "getSchemaByNameByVersion");
    }

    #[test]
    fn every_operation_has_its_own_id() {
        let mut ids: Vec<_> = OPERATIONS
            .iter()
            .map(|(method, path, ..)| operation_id(method, path))
            .collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), OPERATIONS.len());
    }

    #[test]
    fn operations_on_one_path_are_kept_together() {
        let paths = describe(PathsBuilder::new()).build();
        let item = &paths.paths["/api/secrets/{key}"];
        assert!(item.get.is_some() && item.put.is_some() && item.delete.is_some());
    }
}
