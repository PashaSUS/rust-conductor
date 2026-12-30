//! AI agents, as in Conductor's `/api/agent`, `/api/a2a` and `/api/providers`.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use actix_web::{HttpRequest, HttpResponse, web};
use serde::Deserialize;
use serde_json::{Value, json};

use super::OneOrMany;
use crate::engine::agent::describe::{AgentRequest, inspect_plan};
use crate::engine::agent::service::RunSearch;
use crate::engine::agent::{provider_status, remote};
use crate::engine::search::WorkflowSearch;
use crate::engine::{EngineError, WorkflowEngine};
use crate::models::RerunWorkflowRequest;

type Engine = web::Data<WorkflowEngine>;
type Answer = Result<HttpResponse, EngineError>;

/// How often an open stream looks for new events.
const LOOK_EVERY: Duration = Duration::from_millis(250);
const HEARTBEAT: Duration = Duration::from_secs(15);

pub fn configure(cfg: &mut web::ServiceConfig) {
    cfg.service(
        web::scope("/agent")
            .route("/compile", web::post().to(compile))
            .route("/inspect-plan", web::post().to(inspect))
            .route("/deploy", web::post().to(deploy))
            .route("/start", web::post().to(start))
            .route("/list", web::get().to(list))
            .route("/stream/{id}", web::get().to(stream))
            .route("/events/{id}", web::post().to(push_event))
            .route("/definitions/{name}", web::get().to(definition))
            .route("/execution", web::post().to(track))
            .route("/execution/{id}", web::get().to(overview))
            .route("/execution/{id}/complete", web::post().to(complete_tracked))
            .route("/executions", web::get().to(search))
            .route("/executions/search", web::get().to(search_raw))
            .route("/executions/prune", web::post().to(prune))
            .route("/executions/bulk/pause", web::put().to(bulk_pause))
            .route("/executions/bulk/resume", web::put().to(bulk_resume))
            .route("/executions/bulk/restart", web::post().to(bulk_restart))
            .route("/executions/bulk/retry", web::post().to(bulk_retry))
            .route("/executions/bulk/terminate", web::post().to(bulk_terminate))
            .route("/executions/{id}", web::get().to(detail))
            .route("/executions/{id}", web::delete().to(cancel))
            .route("/executions/{id}/full", web::get().to(full))
            .route("/executions/{id}/restart", web::post().to(restart))
            .route("/executions/{id}/retry", web::post().to(retry))
            .route("/executions/{id}/rerun", web::post().to(rerun))
            .route("/executions/{id}/record", web::delete().to(delete_record))
            .route("/executions/{id}/tasks", web::get().to(tasks))
            .route("/tasks/{taskId}/log", web::get().to(task_log))
            .route(
                "/tasks/{id}/{reference}/{status}",
                web::post().to(update_task),
            )
            .route("/{id}/respond", web::post().to(respond))
            .route("/{id}/pause", web::put().to(pause))
            .route("/{id}/resume", web::put().to(resume))
            .route("/{id}/cancel", web::delete().to(cancel))
            .route("/{id}/stop", web::post().to(stop))
            .route("/{id}/signal", web::post().to(signal))
            .route("/{id}/status", web::get().to(status))
            .route("/{id}/tasks", web::post().to(inject_task))
            .route("/{name}", web::get().to(source))
            .route("/{name}", web::delete().to(delete)),
    )
    .service(
        web::scope("/a2a")
            .route("/agent-card", web::post().to(agent_card))
            .route("/callback/{taskId}", web::post().to(called_back)),
    )
    .route("/providers/status", web::get().to(providers));
}

fn done() -> Answer {
    Ok(HttpResponse::Ok().finish())
}

fn json_answer(body: impl serde::Serialize) -> Answer {
    Ok(HttpResponse::Ok().json(body))
}

// ── Definitions ──

async fn compile(body: web::Json<AgentRequest>) -> Answer {
    let described = body.describe("agent_plan")?;
    json_answer(
        json!({ "workflowDef": described.definition, "requiredWorkers": described.workers }),
    )
}

async fn inspect(body: web::Json<Value>) -> Answer {
    json_answer(inspect_plan(&body)?)
}

async fn deploy(engine: Engine, body: web::Json<AgentRequest>) -> Answer {
    json_answer(engine.deploy_agent(&body).await?)
}

async fn list(engine: Engine) -> Answer {
    json_answer(engine.list_agents().await?)
}

#[derive(Deserialize)]
struct Version {
    version: Option<i32>,
}

async fn source(engine: Engine, name: web::Path<String>, query: web::Query<Version>) -> Answer {
    json_answer(engine.agent_source(&name, query.version).await?)
}

async fn delete(engine: Engine, name: web::Path<String>, query: web::Query<Version>) -> Answer {
    engine.delete_agent(&name, query.version).await?;
    done()
}

async fn definition(engine: Engine, name: web::Path<String>, query: web::Query<Version>) -> Answer {
    let found = engine
        .get_workflow_def(&name, query.version)
        .await
        .map_err(|e| match e {
            EngineError::NotFound(_) => {
                EngineError::NotFound(format!("Definition not found: {name}"))
            }
            e => e,
        });
    json_answer(found?)
}

// ── Runs ──

async fn start(engine: Engine, body: web::Json<Value>) -> Answer {
    json_answer(engine.start_agent(&body).await?)
}

async fn status(engine: Engine, id: web::Path<String>) -> Answer {
    json_answer(engine.agent_status(&id).await?)
}

async fn detail(engine: Engine, id: web::Path<String>) -> Answer {
    json_answer(engine.agent_run_detail(&id).await?)
}

async fn overview(engine: Engine, id: web::Path<String>) -> Answer {
    json_answer(engine.agent_run_overview(&id).await?)
}

async fn full(engine: Engine, id: web::Path<String>) -> Answer {
    json_answer(engine.full_agent_run(&id).await?)
}

async fn search(engine: Engine, query: web::Query<RunSearch>) -> Answer {
    json_answer(engine.search_agent_runs(&query).await?)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawSearch {
    start: Option<i64>,
    size: Option<i64>,
    sort: Option<String>,
    free_text: Option<String>,
    query: Option<String>,
    classifier: Option<String>,
}

async fn search_raw(engine: Engine, search: web::Query<RawSearch>) -> Answer {
    let wanted = |text: &Option<String>| text.clone().filter(|text| !text.trim().is_empty());
    let classifier = wanted(&search.classifier).map(|list| format!("classifier IN ({list})"));
    let query: Vec<String> = [wanted(&search.query), classifier]
        .into_iter()
        .flatten()
        .collect();
    let query = query.join(" AND ");
    let found = engine.search_workflows(WorkflowSearch {
        status: None,
        name: None,
        free_text: search.free_text.as_deref(),
        query: Some(&query),
        by_tasks: false,
        tags: None,
        root_only: false,
        start: search.start.unwrap_or(0),
        size: search.size.unwrap_or(20),
        sort: Some(search.sort.as_deref().unwrap_or("startTime:DESC")),
        cursor: None,
    });
    json_answer(found.await?)
}

async fn tasks(
    engine: Engine,
    id: web::Path<String>,
    query: web::Query<Vec<(String, String)>>,
) -> Answer {
    let number = |name: &str, default: usize| {
        let value = query.iter().find(|(key, _)| key == name);
        value
            .map_or(Ok(default), |(_, v)| v.parse())
            .map_err(|_| EngineError::InvalidInput(format!("{name} is not a positive number")))
    };
    let statuses = query
        .iter()
        .filter(|(key, _)| key == "status")
        .flat_map(|(_, value)| value.split(','));
    let statuses: Vec<String> = statuses
        .map(|s| s.trim().to_uppercase())
        .filter(|s| !s.is_empty())
        .collect();
    json_answer(
        engine
            .agent_run_tasks(&id, &statuses, number("start", 0)?, number("count", 15)?)
            .await?,
    )
}

async fn task_log(engine: Engine, task_id: web::Path<String>) -> Answer {
    json_answer(engine.get_task_logs(&task_id).await?)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Prune {
    older_than_days: Option<i64>,
    #[serde(default)]
    archive_tasks: bool,
}

async fn prune(engine: Engine, query: web::Query<Prune>) -> Answer {
    let deleted = engine
        .prune_agent_runs(query.older_than_days.unwrap_or(30), query.archive_tasks)
        .await?;
    json_answer(json!({ "deleted": deleted }))
}

async fn delete_record(engine: Engine, id: web::Path<String>, query: web::Query<Prune>) -> Answer {
    engine.delete_workflow(&id, query.archive_tasks).await?;
    done()
}

// ── Steering ──

/// The object in a body. Clients may leave the body out.
fn optional_object(body: &web::Bytes) -> Result<Option<Value>, EngineError> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(None);
    }
    match serde_json::from_slice(body) {
        Ok(Value::Null) => Ok(None),
        Ok(value @ Value::Object(_)) => Ok(Some(value)),
        Ok(_) => Err(EngineError::InvalidInput(
            "The body must be a JSON object".into(),
        )),
        Err(e) => Err(EngineError::InvalidInput(format!(
            "The body is not valid JSON: {e}"
        ))),
    }
}

async fn respond(engine: Engine, id: web::Path<String>, body: web::Json<Value>) -> Answer {
    engine.answer_agent(&id, &body).await?;
    done()
}

async fn pause(engine: Engine, id: web::Path<String>) -> Answer {
    engine.pause_workflow(&id).await?;
    done()
}

async fn resume(engine: Engine, id: web::Path<String>) -> Answer {
    engine.resume_workflow(&id).await?;
    done()
}

#[derive(Deserialize)]
struct Reason {
    reason: Option<String>,
}

async fn cancel(engine: Engine, id: web::Path<String>, query: web::Query<Reason>) -> Answer {
    engine.cancel_agent(&id, query.reason.as_deref()).await?;
    done()
}

async fn stop(engine: Engine, id: web::Path<String>) -> Answer {
    engine
        .tell_agent(&id, "_stop_requested", true.into())
        .await?;
    done()
}

async fn signal(engine: Engine, id: web::Path<String>, body: web::Json<Value>) -> Answer {
    let message = body["message"].as_str().unwrap_or_default();
    engine
        .tell_agent(&id, "_signal_injection", message.into())
        .await?;
    done()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", default)]
#[derive(Default)]
struct Again {
    use_latest_definitions: bool,
    resume_subworkflow_tasks: bool,
}

async fn restart(engine: Engine, id: web::Path<String>, query: web::Query<Again>) -> Answer {
    engine
        .restart_workflow(&id, query.use_latest_definitions)
        .await?;
    done()
}

async fn retry(engine: Engine, id: web::Path<String>, query: web::Query<Again>) -> Answer {
    engine
        .retry_workflow(&id, query.resume_subworkflow_tasks)
        .await?;
    done()
}

async fn rerun(
    engine: Engine,
    id: web::Path<String>,
    body: web::Json<RerunWorkflowRequest>,
) -> Answer {
    Ok(super::plain_text(engine.rerun_workflow(&id, &body).await?))
}

#[derive(Deserialize)]
struct Worker {
    workerid: Option<String>,
}

async fn update_task(
    engine: Engine,
    path: web::Path<(String, String, String)>,
    query: web::Query<Worker>,
    body: web::Bytes,
) -> Answer {
    let (id, reference, status) = path.into_inner();
    let worker = query.workerid.as_deref().unwrap_or("agent-ui");
    engine
        .update_agent_task(&id, &reference, &status, worker, optional_object(&body)?)
        .await?;
    done()
}

// Conductor stops at the first run that it cannot change, and answers with its error.

async fn bulk_pause(engine: Engine, ids: web::Json<OneOrMany<String>>) -> Answer {
    for id in ids.iter() {
        engine.pause_workflow(id).await?;
    }
    done()
}

async fn bulk_resume(engine: Engine, ids: web::Json<OneOrMany<String>>) -> Answer {
    for id in ids.iter() {
        engine.resume_workflow(id).await?;
    }
    done()
}

async fn bulk_restart(
    engine: Engine,
    ids: web::Json<OneOrMany<String>>,
    query: web::Query<Again>,
) -> Answer {
    for id in ids.iter() {
        engine
            .restart_workflow(id, query.use_latest_definitions)
            .await?;
    }
    done()
}

async fn bulk_retry(engine: Engine, ids: web::Json<OneOrMany<String>>) -> Answer {
    for id in ids.iter() {
        engine.retry_workflow(id, false).await?;
    }
    done()
}

async fn bulk_terminate(
    engine: Engine,
    ids: web::Json<OneOrMany<String>>,
    query: web::Query<Reason>,
) -> Answer {
    for id in ids.iter() {
        engine.cancel_agent(id, query.reason.as_deref()).await?;
    }
    done()
}

// ── Runs of frameworks outside the engine ──

async fn track(engine: Engine, body: web::Json<Value>) -> Answer {
    json_answer(engine.track_agent_run(&body).await?)
}

async fn complete_tracked(engine: Engine, id: web::Path<String>, body: web::Bytes) -> Answer {
    engine
        .complete_tracked_run(&id, optional_object(&body)?)
        .await?;
    done()
}

async fn inject_task(engine: Engine, id: web::Path<String>, body: web::Json<Value>) -> Answer {
    json_answer(engine.inject_agent_task(&id, &body).await?)
}

async fn push_event(engine: Engine, id: web::Path<String>, body: web::Json<Value>) -> Answer {
    engine.push_agent_event(&id, &body).await?;
    done()
}

// ── Stream ──

struct Reader {
    engine: Engine,
    id: String,
    stream: String,
    after: u64,
    ready: VecDeque<web::Bytes>,
    beat: Instant,
    ended: bool,
}

impl Reader {
    async fn next(mut self) -> Option<(Result<web::Bytes, actix_web::Error>, Self)> {
        loop {
            if let Some(chunk) = self.ready.pop_front() {
                return Some((Ok(chunk), self));
            }
            if self.ended {
                return None;
            }
            tokio::time::sleep(LOOK_EVERY).await;
            self.look().await;
        }
    }

    async fn look(&mut self) {
        match self
            .engine
            .read_agent_stream(&self.stream, self.after)
            .await
        {
            Ok((events, ended)) => {
                self.ended = ended;
                for (id, event) in events {
                    self.after = id;
                    let kind = event["type"].as_str().unwrap_or("message");
                    self.ready
                        .push_back(format!("id:{id}\nevent:{kind}\ndata:{event}\n\n").into());
                }
            }
            Err(e) => {
                tracing::warn!(workflow_id = %self.id, error = %e, "Could not read the events of an agent")
            }
        }
        if self.ready.is_empty() && !self.ended && self.beat.elapsed() >= HEARTBEAT {
            self.beat = Instant::now();
            self.ready
                .push_back(web::Bytes::from_static(b":heartbeat\n\n"));
            // Catches what was missed, such as the end of a run whose server stopped.
            self.engine.publish_agent_events(&self.id).await;
        }
    }
}

async fn stream(engine: Engine, id: web::Path<String>, request: HttpRequest) -> Answer {
    let id = id.into_inner();
    let stream = engine.open_agent_stream(&id).await?;
    let last = request
        .headers()
        .get("Last-Event-ID")
        .and_then(|value| value.to_str().ok()?.trim().parse().ok());
    let mut reader = Reader {
        engine,
        id,
        stream,
        after: last.unwrap_or(0),
        ready: VecDeque::from([web::Bytes::from_static(b":connected\n\n")]),
        beat: Instant::now(),
        ended: false,
    };
    reader.look().await;
    Ok(HttpResponse::Ok()
        .content_type("text/event-stream")
        .insert_header(("Cache-Control", "no-cache"))
        .insert_header(("X-Accel-Buffering", "no"))
        .streaming(futures::stream::unfold(reader, Reader::next)))
}

// ── Other agents and models ──

async fn agent_card(body: web::Json<Value>) -> Answer {
    json_answer(json!({ "agentCard": remote::requested_card(&body).await? }))
}

async fn called_back(engine: Engine, task_id: web::Path<String>, request: HttpRequest) -> Answer {
    let header = |name: &str| {
        request
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
    };
    let bearer = header("Authorization").and_then(|value| value.strip_prefix("Bearer "));
    let token = bearer
        .or(header("X-Conductor-A2A-Token"))
        .map(str::trim)
        .filter(|token| !token.is_empty());
    let status = engine.agent_called_back(&task_id, token).await?;
    let status = actix_web::http::StatusCode::from_u16(status).unwrap_or_default();
    Ok(HttpResponse::build(status).finish())
}

async fn providers() -> Answer {
    json_answer(provider_status().await)
}
