#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error("Database error: {0}")]
    Database(String),
    #[error("Redis error: {0}")]
    Redis(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    InvalidState(String),
    #[error("{0}")]
    InvalidInput(String),
    #[error("Validation failed, check below errors for detail.")]
    Validation(Vec<super::validation::Violation>),
    #[error("Serialization error: {0}")]
    Serde(String),
    /// Something asked for cannot work, for a reason the caller has to read.
    #[error("{0}")]
    Internal(String),
}

impl actix_web::ResponseError for EngineError {
    fn status_code(&self) -> actix_web::http::StatusCode {
        match self {
            EngineError::NotFound(_) => actix_web::http::StatusCode::NOT_FOUND,
            EngineError::InvalidState(_) => actix_web::http::StatusCode::CONFLICT,
            EngineError::InvalidInput(_) | EngineError::Validation(_) => {
                actix_web::http::StatusCode::BAD_REQUEST
            }
            _ => actix_web::http::StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn error_response(&self) -> actix_web::HttpResponse {
        let status = self.status_code();
        if let EngineError::Validation(errors) = self {
            return actix_web::HttpResponse::build(status).json(serde_json::json!({
                "status": status.as_u16(),
                "message": self.to_string(),
                "retryable": false,
                "validationErrors": errors,
            }));
        }
        actix_web::HttpResponse::build(status).json(error_body(status, &self.to_string()))
    }
}

/// The body Conductor sends with an error.
pub(crate) fn error_body(status: actix_web::http::StatusCode, message: &str) -> serde_json::Value {
    serde_json::json!({
        "status": status.as_u16(),
        "message": message,
        "instance": std::env::var("HOSTNAME").unwrap_or_default(),
        "retryable": false,
    })
}
