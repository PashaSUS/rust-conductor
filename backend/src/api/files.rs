//! Files of a workflow, as in Conductor's file API.

use actix_web::http::{StatusCode, header};
use actix_web::{HttpRequest, HttpResponse, web};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::engine::files::{MAX_FILE_BYTES, WorkflowFile};
use crate::engine::{EngineError, WorkflowEngine};

/// The links are not limited in time. Conductor's clients expect one, though,
/// and ask for a new link after it.
const LINK_VALID_MS: i64 = 3_600_000;

pub fn configure(cfg: &mut web::ServiceConfig) {
    cfg.service(
        web::scope("/files")
            .route("", web::post().to(create))
            .service(
                web::resource("/content/{workflowId}/{fileId}")
                    .app_data(web::PayloadConfig::new(MAX_FILE_BYTES))
                    .route(web::get().to(download))
                    .route(web::put().to(upload)),
            )
            .route("/{workflowId}/{fileId}", web::get().to(get))
            .route(
                "/{workflowId}/{fileId}/upload-url",
                web::get().to(upload_url),
            )
            .route(
                "/{workflowId}/{fileId}/download-url",
                web::get().to(download_url),
            )
            .route(
                "/{workflowId}/{fileId}/upload-complete",
                web::post().to(upload_complete),
            )
            .route(
                "/{workflowId}/{fileId}/multipart",
                web::post().to(multipart),
            )
            .route(
                "/{workflowId}/{fileId}/multipart/{uploadId}",
                web::delete().to(abort_multipart),
            )
            .route(
                "/{workflowId}/{fileId}/multipart/{uploadId}/part/{partNumber}",
                web::get().to(multipart),
            )
            .route(
                "/{workflowId}/{fileId}/multipart/{uploadId}/complete",
                web::post().to(multipart),
            ),
    );
}

type FilePath = web::Path<(String, String)>;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FileUploadRequest {
    workflow_id: Option<String>,
    task_id: Option<String>,
    file_name: Option<String>,
    content_type: Option<String>,
}

/// The address of a file's content, on the host the client used.
fn link(request: &HttpRequest, file: &WorkflowFile) -> String {
    let connection = request.connection_info();
    format!(
        "{}://{}/api/files/content/{}/{}",
        connection.scheme(),
        connection.host(),
        file.workflow_id,
        file.file_id
    )
}

fn expiry() -> i64 {
    chrono::Utc::now().timestamp_millis() + LINK_VALID_MS
}

async fn create(
    engine: web::Data<WorkflowEngine>,
    request: HttpRequest,
    body: web::Json<FileUploadRequest>,
) -> Result<HttpResponse, EngineError> {
    let workflow_id = body.workflow_id.as_deref().unwrap_or_default();
    if workflow_id.is_empty() {
        return Err(EngineError::InvalidInput("workflowId is required".into()));
    }
    let file = engine
        .create_file(
            workflow_id,
            body.task_id.as_deref(),
            body.file_name.as_deref(),
            body.content_type.as_deref(),
        )
        .await?;
    Ok(HttpResponse::Created().json(json!({
        "fileHandleId": file.handle(),
        "fileName": file.file_name,
        "contentType": file.content_type,
        "storageType": "CONDUCTOR",
        "uploadStatus": file.status(),
        "uploadUrl": link(&request, &file),
        "uploadUrlExpiresAt": expiry(),
        "createdAt": file.created,
    })))
}

async fn get(
    engine: web::Data<WorkflowEngine>,
    path: FilePath,
) -> Result<HttpResponse, EngineError> {
    let file = engine.get_file(&path.0, &path.1).await?;
    Ok(HttpResponse::Ok().json(file.details()))
}

fn link_answer(name: &str, request: &HttpRequest, file: &WorkflowFile) -> HttpResponse {
    let mut answer = json!({ "fileHandleId": file.handle(), "expiresAt": expiry() });
    answer[name] = Value::String(link(request, file));
    HttpResponse::Ok().json(answer)
}

async fn upload_url(
    engine: web::Data<WorkflowEngine>,
    request: HttpRequest,
    path: FilePath,
) -> Result<HttpResponse, EngineError> {
    let file = engine.get_file(&path.0, &path.1).await?;
    Ok(link_answer("uploadUrl", &request, &file))
}

async fn download_url(
    engine: web::Data<WorkflowEngine>,
    request: HttpRequest,
    path: FilePath,
) -> Result<HttpResponse, EngineError> {
    let file = engine.uploaded_file(&path.0, &path.1).await?;
    Ok(link_answer("downloadUrl", &request, &file))
}

async fn upload(
    engine: web::Data<WorkflowEngine>,
    path: FilePath,
    content: web::Bytes,
) -> Result<HttpResponse, EngineError> {
    engine.write_file(&path.0, &path.1, &content).await?;
    Ok(HttpResponse::NoContent().finish())
}

async fn upload_complete(
    engine: web::Data<WorkflowEngine>,
    path: FilePath,
) -> Result<HttpResponse, EngineError> {
    let file = engine.finish_file(&path.0, &path.1).await?;
    Ok(HttpResponse::Ok()
        .json(json!({ "fileHandleId": file.handle(), "uploadStatus": file.status() })))
}

/// The content was uploaded by somebody else, so browsers must not run it as a
/// page of this server.
async fn download(
    engine: web::Data<WorkflowEngine>,
    path: FilePath,
) -> Result<HttpResponse, EngineError> {
    let (file, content) = engine.read_file(&path.0, &path.1).await?;
    let content_type = file
        .content_type
        .and_then(|kind| header::HeaderValue::from_str(&kind).ok())
        .unwrap_or(header::HeaderValue::from_static("application/octet-stream"));
    let name = file.file_name.unwrap_or(file.file_id);
    let name: String = name.chars().filter(|c| !c.is_control()).collect();
    Ok(HttpResponse::Ok()
        .insert_header((header::CONTENT_TYPE, content_type))
        .insert_header((header::X_CONTENT_TYPE_OPTIONS, "nosniff"))
        .insert_header(header::ContentDisposition::attachment(name))
        .body(content))
}

/// Conductor's own storage has no uploads in parts either.
async fn multipart() -> HttpResponse {
    super::error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Conductor filesystem storage does not support multipart uploads",
    )
}

async fn abort_multipart() -> HttpResponse {
    HttpResponse::NoContent().finish()
}
