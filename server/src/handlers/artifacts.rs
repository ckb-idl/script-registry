use axum::{
    Json,
    body::Body,
    extract::{Path, State},
    http::{HeaderValue, header},
    response::Response,
};
use serde::Serialize;

use crate::{
    artifacts::{ArtifactError, ArtifactKind, ArtifactRecord, ArtifactService},
    error::{AppError, HttpResult},
    publication::sha256_bytes,
    state::AppState,
};

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct PublicArtifactResponse {
    pub sha256: String,
    pub byte_length: u64,
    pub media_type: String,
    pub kind: String,
    pub canonicalization: String,
}

#[utoipa::path(
    get,
    path = "/artifacts/{sha256}",
    params(("sha256" = String, Path, description = "0x-prefixed SHA-256 digest")),
    responses((status = 200, body = PublicArtifactResponse), (status = 400), (status = 404))
)]
pub async fn get_artifact(
    State(state): State<AppState>,
    Path(digest): Path<String>,
) -> HttpResult<Json<PublicArtifactResponse>> {
    let digest = public_digest(&digest)?;
    let service = ArtifactService::new(state.storage.clone(), state.db.clone(), Default::default());
    let record = service
        .metadata(digest)
        .await
        .map_err(artifact_error)?
        .ok_or_else(|| AppError::NotFound("artifact was not found".to_string()))?;
    Ok(Json(record.into()))
}

#[utoipa::path(
    get,
    path = "/artifacts/{sha256}/content",
    params(("sha256" = String, Path, description = "0x-prefixed SHA-256 digest")),
    responses((status = 200, description = "Exact immutable artifact bytes", content_type = "application/octet-stream"), (status = 400), (status = 404), (status = 503))
)]
pub async fn get_artifact_content(
    State(state): State<AppState>,
    Path(digest): Path<String>,
) -> HttpResult<Response> {
    let digest = public_digest(&digest)?;
    let service = ArtifactService::new(state.storage.clone(), state.db.clone(), Default::default());
    let retrieved = service.retrieve(digest).await.map_err(artifact_error)?;
    let digest = hex_digest(&retrieved.record.sha256);
    let media_type = HeaderValue::from_str(&retrieved.record.media_type)
        .map_err(|_| AppError::ServiceUnavailable("artifact media type is invalid".to_string()))?;
    let mut response = Response::new(Body::from(retrieved.bytes));
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, media_type);
    response.headers_mut().insert(
        header::ETAG,
        HeaderValue::from_str(&format!("\"{digest}\"")).expect("digest is a header value"),
    );
    response.headers_mut().insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_str(&format!("attachment; filename=\"{digest}\""))
            .expect("digest is a header value"),
    );
    Ok(response)
}

fn public_digest(value: &str) -> HttpResult<[u8; 32]> {
    sha256_bytes("sha256", value).map_err(|_| {
        AppError::BadRequest("sha256 must be a 0x-prefixed 32-byte digest".to_string())
    })
}

fn artifact_error(error: ArtifactError) -> AppError {
    match error {
        ArtifactError::NotFound { .. } => AppError::NotFound("artifact was not found".to_string()),
        ArtifactError::Storage(_) | ArtifactError::StorageCorruption { .. } => {
            AppError::ServiceUnavailable("artifact storage is unavailable or corrupt".to_string())
        }
        ArtifactError::Database(_) => {
            AppError::ServiceUnavailable("artifact metadata is unavailable".to_string())
        }
        _ => AppError::ServiceUnavailable("artifact retrieval failed".to_string()),
    }
}

fn hex_digest(value: &[u8; 32]) -> String {
    format!("0x{}", hex::encode(value))
}

impl From<ArtifactRecord> for PublicArtifactResponse {
    fn from(record: ArtifactRecord) -> Self {
        let kind = match record.kind {
            ArtifactKind::Idl => "idl",
            ArtifactKind::BindingManifest => "binding_manifest",
            ArtifactKind::Executable => "executable",
            ArtifactKind::SourceArchive => "source_archive",
            ArtifactKind::Documentation => "documentation",
            ArtifactKind::Other => "other",
        };
        let canonicalization = match record.canonicalization {
            crate::artifacts::Canonicalization::None => "none",
            crate::artifacts::Canonicalization::Rfc8785 => "rfc8785",
        };
        Self {
            sha256: hex_digest(&record.sha256),
            byte_length: record.byte_length,
            media_type: record.media_type,
            kind: kind.to_string(),
            canonicalization: canonicalization.to_string(),
        }
    }
}
