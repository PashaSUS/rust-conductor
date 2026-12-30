# API Reference

rust-conductor provides multiple API interfaces: REST (V1 & V2), GraphQL, gRPC, SSE, and WebSocket.

## REST API V1

The core Conductor-compatible REST API.

### Workflow Definitions
| Method | Path | Description |
|--------|------|-------------|
| `GET` | `/api/metadata/workflow` | List all workflow definitions |
| `GET` | `/api/metadata/workflow/{name}` | Get latest version of a workflow definition |
| `GET` | `/api/metadata/workflow/{name}/{version}` | Get specific version |
| `GET` | `/api/metadata/workflow/names` | List workflow names |
| `GET` | `/api/metadata/workflow/names-and-versions` | List names with their versions |
| `GET` | `/api/metadata/workflow/latest-versions` | List the latest version of every definition |
| `GET` | `/api/metadata/workflow/{name}/versions` | List the versions of a workflow |
| `POST` | `/api/metadata/workflow` | Create a workflow definition; 409 if it exists, unless `overwrite=true` |
| `PUT` | `/api/metadata/workflow` | Update a workflow definition |
| `DELETE` | `/api/metadata/workflow/{name}/{version}` | Delete a workflow definition version |
| `POST` | `/api/metadata/workflow/validate` | Validate a workflow definition graph (109) |

### Task Definitions
| Method | Path | Description |
|--------|------|-------------|
| `GET` | `/api/metadata/taskdefs` | List all task definitions |
| `GET` | `/api/metadata/taskdefs/{name}` | Get a task definition |
| `POST` | `/api/metadata/taskdefs` | Register task definitions |
| `DELETE` | `/api/metadata/taskdefs/{name}` | Delete a task definition |

### Workflow Execution
| Method | Path | Description |
|--------|------|-------------|
| `POST` | `/api/workflow` | Start a workflow; the latest version when none is given. Returns the id as plain text |
| `GET` | `/api/workflow/{workflowId}` | Get workflow execution status; `includeTasks=false` leaves out the tasks |
| `GET` | `/api/workflow/{workflowId}/tasks` | Page through the tasks, optionally by `status` |
| `GET` | `/api/workflow/search`, `/search-v2` | Search workflow executions, as summaries or whole workflows |
| `GET` | `/api/workflow/{name}/correlated/{correlationId}` | Find workflows by correlation id |
| `POST` | `/api/workflow/{name}/correlated` | The same for a list of correlation ids |
| `POST` | `/api/workflow/bulk/search` | Get workflows by id |
| `DELETE` | `/api/workflow/bulk/remove`, `/bulk/terminate-remove` | Remove workflows |
| `DELETE` | `/api/workflow/{workflowId}/terminate-remove` | Terminate and remove a workflow |
| `PUT` | `/api/workflow/decide/{workflowId}` | Evaluate a workflow now |
| `PUT` | `/api/workflow/{workflowId}/pause` | Pause a running workflow |
| `PUT` | `/api/workflow/{workflowId}/resume` | Resume a paused workflow |
| `POST` | `/api/workflow/{workflowId}/restart` | Start an ended workflow from the beginning, under the same id. `useLatestDefinitions=true` takes the current definition. Returns 204 |
| `POST` | `/api/workflow/{workflowId}/retry` | Continue a failed workflow from its failed tasks, under the same id. `resumeSubworkflowTasks=true` continues a failed child instead of starting a new one. Returns 204 |
| `POST` | `/api/workflow/{workflowId}/rerun` | Run again from `reRunFromTaskId`, or from the beginning, under the same id. Returns the id as plain text |
| `POST` | `/api/workflow/execute/{name}/{version}` | Start a workflow and wait for it, up to `waitForSeconds` |
| `POST` | `/api/workflow/test` | Run a definition with mocked task results |
| `GET` | `/api/workflow/search-by-tasks`, `/search-by-tasks-v2` | Search workflows by conditions on their tasks |
| `DELETE` | `/api/workflow/{workflowId}` | Terminate a workflow |
| `POST` | `/api/workflow/{workflowId}/modify` | Modify a running workflow (102) |
| `POST` | `/api/workflow/signal` | Send a signal to waiting workflows (103) |
| `POST` | `/api/workflow/{workflowId}/checkpoint` | Create a workflow checkpoint/snapshot (105) |
| `GET` | `/api/workflow/{workflowId}/checkpoints` | List checkpoints for a workflow (105) |
| `POST` | `/api/workflow/{workflowId}/restore/{checkpointId}` | Restore workflow from checkpoint (105) |

#### Search Expressions

`query` takes conditions joined by `AND`: `workflowType IN (a,b) AND status = FAILED AND startTime > 1700000000000`.
Operators are `=`, `<`, `>` and `IN`; `*` is a wildcard after `=`; times are epoch milliseconds. An unknown
field is a 400. Results are newest first unless `sort` says otherwise, for example `sort=startTime:ASC`. The `taskType` of
a worker task is its name.

- Workflows: `workflowId`, `workflowType`, `version`, `status`, `correlationId`, `parentWorkflowId`, `startTime`,
  `endTime`, `updateTime`
- Tasks: `taskId`, `taskType`, `taskDefName`, `referenceTaskName`, `workflowId`, `workflowType`, `status`,
  `scheduledTime`, `startTime`, `endTime`, `updateTime`

#### Advanced Endpoint Details

**POST `/api/workflow/{workflowId}/modify`** — Adds, removes, or replaces tasks in a running workflow. Body: `ModifyWorkflowRequest { workflow_id, add_tasks[], remove_task_refs[], replace_tasks {} }`. Only non-terminal workflows can be modified.

**POST `/api/workflow/signal`** — Delivers a named signal to all workflows with a `WAIT_FOR_SIGNAL` task listening for that signal name. Body: `SendSignalRequest { signal_name, payload }`. Returns `{ signal_name, delivered_count }`.

**POST `/api/workflow/{workflowId}/checkpoint`** — Snapshots the current workflow state (tasks, variables). Body: `{ label? }`. Returns the created `WorkflowCheckpoint`.

**GET `/api/workflow/{workflowId}/checkpoints`** — Lists all checkpoints for a workflow, ordered by creation time descending.

**POST `/api/workflow/{workflowId}/restore/{checkpointId}`** — Resets the workflow to the state captured in the given checkpoint. The workflow is paused after restoration.

**POST `/api/metadata/workflow/validate`** — Validates a workflow definition without registering it. Body: `WorkflowDef`. Returns `ValidationResult { valid, errors[], warnings[] }`. A definition that registering would refuse is a 400 with `validationErrors`, see [Refused requests](#refused-requests).

**POST `/api/tasks/{taskId}/heartbeat`** — Extends the heartbeat timeout for a long-running task. Workers should call this periodically (at less than `heartbeatTimeoutSeconds` intervals) to prevent the sweeper from timing out the task.

#### Refused requests

Definitions, starts and task updates are checked by the same rules as in Conductor OSS. A 400 lists every problem:

```json
{ "status": 400, "message": "Validation failed, check below errors for detail.", "retryable": false,
  "validationErrors": [{ "path": "registerWorkflowDef.arg0.tasks[0]",
    "message": "evaluatorType field is required for taskType: SWITCH taskName: route" }] }
```

A `SWITCH` may use the `caseValueParam` or `caseExpression` of a `DECISION` instead, and an `EVENT` may name its `sink` in
`inputParameters`. Conductor OSS refuses both.

### Tasks
| Method | Path | Description |
|--------|------|-------------|
| `GET` | `/api/tasks/poll/{taskType}` | Poll for a task |
| `GET` | `/api/tasks/poll/batch/{taskType}` | Batch poll for tasks |
| `POST` | `/api/tasks` | Update task status. Returns the id as plain text |
| `POST` | `/api/tasks/update-v2` | Update a task and get the next one of the same type |
| `GET` | `/api/tasks/search`, `/search-v2` | Search tasks, as summaries or whole tasks |
| `POST` | `/api/tasks/{taskId}/ack` | Acknowledge a task |
| `GET` | `/api/tasks/queue/sizes` | Get task queue sizes, optionally by `taskType` |
| `GET` | `/api/tasks/queue/size` | Get the size of one queue |
| `POST` | `/api/tasks/queue/requeue/{taskType}` | Requeue waiting tasks |
| `GET` | `/api/tasks/{taskId}` | Get task details |
| `GET` | `/api/tasks/{taskId}/log` | Get task execution logs |
| `POST` | `/api/tasks/{taskId}/log` | Add a log line; the body is the line |
| `POST` | `/api/tasks/{taskId}/heartbeat` | Send task heartbeat (110) |

### Events
| Method | Path | Description |
|--------|------|-------------|
| `POST` | `/api/event` | Register an event handler |
| `GET` | `/api/event` | List event handlers |
| `DELETE` | `/api/event/{name}` | Delete an event handler |

### Admin
| Method | Path | Description |
|--------|------|-------------|
| `GET` | `/api/admin/config` | Get system configuration |
| `POST` | `/api/admin/sweep` | Trigger a manual sweeper run |

### Schemas, files, secrets and environment
| Method | Path | Description |
|--------|------|-------------|
| `GET`, `POST` | `/api/schema` | List or save schemas; `newVersion=true` saves a new version |
| `GET`, `DELETE` | `/api/schema/{name}`, `/api/schema/{name}/{version}` | Get or delete a schema |
| `POST` | `/api/files` | Create a file of a workflow and get its upload address |
| `GET` | `/api/files/{workflowId}/{fileId}` | Get the details of a file |
| `GET` | `/api/secrets`, `/api/secrets/{key}` | Names of the secrets, and the value of one |
| `GET` | `/api/environment`, `/api/environment/{key}` | Environment variables for workflows |

Secrets and variables are read-only: they come from the server's `CONDUCTOR_SECRET_<name>` and `CONDUCTOR_ENV_<name>`
environment variables. As in Conductor OSS, the API returns secret values to every caller, so do not expose it without
authentication in front.

### Conductor Schedules

The same schedules as in Conductor OSS, with six-field cron expressions that begin with seconds.

| Method | Path | Description |
|--------|------|-------------|
| `GET`, `POST` | `/api/scheduler/schedules` | List or save schedules |
| `GET` | `/api/scheduler/schedules/search` | Search schedules |
| `GET`, `DELETE` | `/api/scheduler/schedules/{name}` | Get or delete a schedule |
| `PUT` | `/api/scheduler/schedules/{name}/pause`, `/resume` | Pause or resume a schedule |
| `PUT` | `/api/scheduler/bulk/pause`, `/bulk/resume` | The same for a list of names |
| `GET` | `/api/scheduler/search/executions` | Search what the schedules started |
| `GET` | `/api/scheduler/nextFewSchedules` | Preview the next times of a cron expression |
| `GET` | `/api/scheduler/admin/pause`, `/admin/resume`, `/admin/requeue` | Pause, resume or queue again all schedules |

### Schedules
| Method | Path | Description |
|--------|------|-------------|
| `POST` | `/api/schedule` | Create a schedule |
| `GET` | `/api/schedule` | List schedules |
| `GET` | `/api/schedule/{scheduleId}` | Get a schedule |
| `DELETE` | `/api/schedule/{scheduleId}` | Delete a schedule |
| `PUT` | `/api/schedule/{scheduleId}/enable` | Enable a schedule |
| `PUT` | `/api/schedule/{scheduleId}/disable` | Disable a schedule |

A schedule has either `cronExpression` (recurring) or `runAt` (one time, epoch milliseconds):

```json
{ "scheduleId": "nightly-report", "name": "Nightly report", "cronExpression": "0 2 * * *",
  "timezone": "Europe/Belgrade", "workflowName": "report", "workflowInput": {} }
{ "scheduleId": "launch-drop", "name": "Launch drop", "runAt": 1798761600000,
  "misfireGraceSeconds": 3600, "workflowName": "drop", "workflowInput": {} }
```

- Cron is standard 5-field syntax evaluated in `timezone` (IANA name), including DST changes.
- Each occurrence starts at most one workflow, even with several backend replicas or a crash mid-start.
  The workflow id is derived from the schedule id and the occurrence time.
- Missed cron occurrences collapse into one late run. `misfireGraceSeconds` skips runs later than that.
- A failed start is retried every minute: a one-time schedule until it succeeds or its grace runs out,
  a cron schedule until its next occurrence. The reason is in `lastError`.
- A one-time schedule disables itself after running. Posting it again with the same `scheduleId` and
  `runAt` does not run it twice; a new `runAt` re-arms it.
- Object inputs receive `_schedule: { scheduleId, scheduledTime }`.

### Agents

An agent is a model with instructions, tools, guardrails and other agents. It is compiled to a workflow, so everything
that works for workflows works for its runs. [engine.md](engine.md#agents) tells how they run and
[configuration.md](configuration.md#ai-models) how to reach the models.

| Method | Path | Description |
|--------|------|-------------|
| `GET` | `/agent/list` | List the agents |
| `POST` | `/agent/compile` | Show the workflow that an agent becomes |
| `POST` | `/agent/inspect-plan` | Check a plan and show the workflow it becomes |
| `POST` | `/agent/deploy` | Register an agent |
| `POST` | `/agent/start` | Register an agent, or take a registered one, and run it |
| `GET` | `/agent/{name}` | Get the description an agent was made from |
| `DELETE` | `/agent/{name}` | Delete an agent |
| `GET` | `/agent/definitions/{name}` | Get the workflow definition of an agent |
| `GET` | `/agent/stream/{executionId}` | Follow a run as server-sent events |
| `POST` | `/agent/events/{executionId}` | Add an event to the stream of a run |
| `GET` | `/agent/{executionId}/status` | Get the state of a run, and what it waits for |
| `POST` | `/agent/{executionId}/respond` | Answer the question or approval a run waits for |
| `POST` | `/agent/{executionId}/signal` | Tell a run something it reads before its next step |
| `POST` | `/agent/{executionId}/stop` | Let a run end after its current step |
| `PUT` | `/agent/{executionId}/pause` | Pause a run |
| `PUT` | `/agent/{executionId}/resume` | Resume a run |
| `DELETE` | `/agent/{executionId}/cancel` | Cancel a run |
| `POST` | `/agent/{executionId}/tasks` | Add a task to a run |
| `POST` | `/agent/tasks/{executionId}/{referenceTaskName}/{status}` | Update a task of a run |
| `GET` | `/agent/tasks/{taskId}/log` | Get the logs of a task |
| `GET` | `/agent/executions` | Find runs |
| `GET` | `/agent/executions/search` | Search runs with a query |
| `POST` | `/agent/executions/prune` | Delete old runs |
| `GET` | `/agent/executions/{executionId}` | Get a run |
| `DELETE` | `/agent/executions/{executionId}` | Cancel a run |
| `GET` | `/agent/executions/{executionId}/full` | Get a run with all its tasks |
| `GET` | `/agent/executions/{executionId}/tasks` | List the tasks of a run |
| `POST` | `/agent/executions/{executionId}/restart` | Restart a run |
| `POST` | `/agent/executions/{executionId}/retry` | Retry a run |
| `POST` | `/agent/executions/{executionId}/rerun` | Run again from a task |
| `DELETE` | `/agent/executions/{executionId}/record` | Delete a run |
| `PUT` | `/agent/executions/bulk/pause` | Pause several runs |
| `PUT` | `/agent/executions/bulk/resume` | Resume several runs |
| `POST` | `/agent/executions/bulk/restart` | Restart several runs |
| `POST` | `/agent/executions/bulk/retry` | Retry several runs |
| `POST` | `/agent/executions/bulk/terminate` | Cancel several runs |
| `POST` | `/agent/execution` | Record a run that something else drives |
| `GET` | `/agent/execution/{executionId}` | Get a run in short, with its tokens |
| `POST` | `/agent/execution/{executionId}/complete` | End a recorded run |
| `POST` | `/a2a/agent-card` | Get the card of an agent elsewhere |
| `POST` | `/a2a/callback/{taskId}` | Tell that an agent elsewhere is done |
| `GET` | `/providers/status` | Show which model providers can be used |

### Differences from Conductor OSS

Compared with version 3.34.12:

- Agents: skills that are named by reference are refused, as there is no registry for them. An event stream ends with the run
  instead of staying open. Where Conductor passes `{}` to a script because it cannot read an object, the object arrives.
- Unset and zero-valued fields are left out of tasks instead of being sent as `null` or `0`.
- `GET /api/workflow/search-v2`, updating tasks through `/api/queue`, and `verifyAndRepair` work without extra setup.
- A schedule with an invalid cron expression is refused instead of saved.

## REST API V2 (feature: `api-v2`)

Enhanced API with envelope format, richer error details, and batch operations.

| Method | Path | Description |
|--------|------|-------------|
| `POST` | `/v2/workflow` | Start workflow (V2 envelope) |
| `GET` | `/v2/workflow/{workflowId}` | Get workflow (V2 envelope) |
| `GET` | `/v2/workflow/search` | Search workflows (V2 envelope) |
| `GET` | `/v2/metadata/workflow` | List definitions (V2 envelope) |
| `GET` | `/v2/metadata/workflow/{name}` | Get definition (V2 envelope) |
| `GET` | `/v2/metadata/taskdefs` | List task definitions (V2 envelope) |
| `POST` | `/v2/batch` | Execute multiple API calls in one request |
| `GET` | `/v2/workflow/{workflowId}/poll` | Long-poll for workflow completion |

## GraphQL (feature: `graphql`)

Available at `/api/graphql` (GET for playground, POST for queries).

### Queries
- `workflowDefs` — List all workflow definitions
- `workflowDef(name, version)` — Get a specific definition
- `taskDefs` — List all task definitions
- `workflow(id)` — Get a workflow execution
- `searchWorkflows(query, start, size)` — Search executions
- `queueSizes` — Get task queue sizes

### Mutations
- `startWorkflow(name, version, input, correlationId)` — Start a workflow
- `pauseWorkflow(id)` — Pause a workflow
- `resumeWorkflow(id)` — Resume a workflow
- `terminateWorkflow(id)` — Terminate a workflow

## SSE — Server-Sent Events (feature: `sse`)

| Path | Description |
|------|-------------|
| `/api/sse/workflow/{workflowId}` | Stream workflow status updates |
| `/api/sse/queue/sizes` | Stream task queue size changes |

Query parameter: `?intervalMs=2000` (polling interval, min 500ms)

## WebSocket (feature: `websocket`)

| Path | Description |
|------|-------------|
| `/api/ws/workflow/{workflowId}` | Bidirectional workflow status |
| `/api/ws/tasks/{taskType}` | Real-time task feed for workers |

### Client Messages
```json
{ "type": "subscribe", "workflowId": "..." }
{ "type": "unsubscribe", "workflowId": "..." }
{ "type": "getStatus" }
```

## gRPC

Available on port 50055 (configurable via `GRPC_PORT`).

Services registered under both `conductor.*` and `conductor.grpc.*` packages for compatibility with the official Conductor SDK.

When the `grpc-reflection` feature is enabled, clients can use gRPC reflection to discover available services dynamically.

See [grpc.md](grpc.md) for detailed proto definitions.

## Health Check

| Method | Path | Description |
|--------|------|-------------|
| `GET` | `/health` | Returns health status JSON |

## Swagger UI

Interactive API documentation available at `/swagger-ui/`.
