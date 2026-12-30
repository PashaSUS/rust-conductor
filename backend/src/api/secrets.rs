//! Secrets and environment variables. As in Conductor's default setup they come
//! from the server's environment and cannot be changed through the API.

use actix_web::{HttpResponse, web};
use serde_json::{Value, json};

use crate::engine::env_store::{self, ENV_PREFIX, SECRET_PREFIX};

pub fn configure(cfg: &mut web::ServiceConfig) {
    cfg.service(
        web::scope("/secrets")
            .route("", web::get().to(names))
            .route("", web::post().to(names))
            .route("/v2", web::get().to(details))
            .route("/{key}", web::get().to(get))
            .route("/{key}", web::put().to(put))
            .route("/{key}", web::delete().to(read_only))
            .route("/{key}/exists", web::get().to(exists)),
    );
    cfg.service(
        web::scope("/environment")
            .route("", web::get().to(variables))
            .route("/{key}", web::get().to(variable)),
    );
}

async fn names() -> HttpResponse {
    let names = env_store::list(SECRET_PREFIX).into_iter().map(|(n, _)| n);
    HttpResponse::Ok().json(names.collect::<Vec<_>>())
}

async fn details() -> HttpResponse {
    let secrets = env_store::list(SECRET_PREFIX).into_iter();
    let secrets: Vec<Value> = secrets.map(|(name, _)| json!({ "name": name })).collect();
    HttpResponse::Ok().json(secrets)
}

async fn get(key: web::Path<String>) -> HttpResponse {
    match env_store::get(SECRET_PREFIX, &key) {
        Some(value) => super::plain_text(value),
        None => HttpResponse::NotFound().finish(),
    }
}

async fn exists(key: web::Path<String>) -> HttpResponse {
    HttpResponse::Ok().json(env_store::get(SECRET_PREFIX, &key).is_some())
}

async fn put(value: web::Bytes) -> HttpResponse {
    if value.is_empty() {
        return HttpResponse::BadRequest().json("value is required");
    }
    read_only().await
}

async fn read_only() -> HttpResponse {
    HttpResponse::NotImplemented().json("env-backed secrets are read-only")
}

async fn variables() -> HttpResponse {
    let variables = env_store::list(ENV_PREFIX).into_iter();
    let variables: Vec<Value> = variables
        .map(|(name, value)| json!({ "name": name, "value": value }))
        .collect();
    HttpResponse::Ok().json(variables)
}

async fn variable(key: web::Path<String>) -> HttpResponse {
    match env_store::get(ENV_PREFIX, &key) {
        Some(value) => super::plain_text(value),
        None => HttpResponse::Ok().finish(),
    }
}
