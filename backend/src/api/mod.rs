pub mod admin;
pub mod agent;
pub mod bulk;
pub mod event;
pub mod external;
pub mod files;
#[cfg(feature = "graphql")]
pub mod graphql;
pub mod metadata;
pub mod proxy;
pub mod rate_limit;
pub mod schedule;
pub mod scheduler;
pub mod schemas;
pub mod secrets;
#[cfg(feature = "sse")]
pub mod sse;
pub mod tasks;
#[cfg(feature = "api-v2")]
pub mod v2;
#[cfg(feature = "websocket")]
pub mod websocket;
pub mod workflow;

use crate::engine::WorkflowEngine;
use actix_web::web;

/// Ids are returned as plain text, as Conductor does.
fn plain_text(body: impl ToString) -> actix_web::HttpResponse {
    actix_web::HttpResponse::Ok()
        .content_type("text/plain; charset=utf-8")
        .body(body.to_string())
}

/// An error in Conductor's format, for answers that no `EngineError` has.
fn error(status: actix_web::http::StatusCode, message: &str) -> actix_web::HttpResponse {
    actix_web::HttpResponse::build(status).json(crate::engine::error_body(status, message))
}

pub fn configure(cfg: &mut web::ServiceConfig) {
    cfg.service(
        web::scope("/api")
            .route("/health", web::get().to(health))
            .configure(agent::configure)
            .configure(metadata::configure)
            .configure(proxy::configure)
            .configure(bulk::configure)
            .configure(workflow::configure)
            .configure(tasks::configure)
            .configure(event::configure)
            .configure(admin::configure)
            .configure(schedule::configure)
            .configure(scheduler::configure)
            .configure(schemas::configure)
            .configure(secrets::configure)
            .configure(files::configure)
            .configure(external::configure)
            .configure(|_c| {
                #[cfg(feature = "graphql")]
                graphql::configure(_c);
                #[cfg(feature = "sse")]
                sse::configure(_c);
                #[cfg(feature = "websocket")]
                websocket::configure(_c);
                #[cfg(feature = "api-v2")]
                {
                    v2::configure_v2(_c);
                    v2::configure_batch(_c);
                }
            }),
    )
    .route("/health", web::get().to(health));
}

/// A list in a request body. Like Conductor, it takes a single item without the
/// brackets as well.
pub(crate) struct OneOrMany<T>(pub Vec<T>);

impl<T> std::ops::Deref for OneOrMany<T> {
    type Target = [T];
    fn deref(&self) -> &[T] {
        &self.0
    }
}

impl<'de, T: serde::de::DeserializeOwned> serde::Deserialize<'de> for OneOrMany<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let items = match serde_json::Value::deserialize(deserializer)? {
            serde_json::Value::Array(items) => items,
            item => vec![item],
        };
        items
            .into_iter()
            .map(serde_json::from_value)
            .collect::<Result<_, _>>()
            .map(Self)
            .map_err(serde::de::Error::custom)
    }
}

async fn health(engine: web::Data<WorkflowEngine>) -> actix_web::HttpResponse {
    match engine.health_check().await {
        Ok(status) => actix_web::HttpResponse::Ok().json(status),
        Err(_) => actix_web::HttpResponse::ServiceUnavailable().json(serde_json::json!({
            "healthy": false,
        })),
    }
}
