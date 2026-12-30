use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use pdm_core::PdmError;

/// Error wrapper for axum handlers. Carries the domain error and maps it to an HTTP status.
#[derive(Debug)]
pub struct AppError(pub PdmError);

impl From<PdmError> for AppError {
    fn from(e: PdmError) -> Self {
        Self(e)
    }
}

/// The unique constraint a database error broke, if it was one.
fn unique_violation(e: &sqlx::Error) -> Option<&str> {
    e.as_database_error()
        .filter(|d| d.is_unique_violation())
        .and_then(|d| d.constraint())
}

/// The 409 message for a unique constraint that a request broke, when the constraint is one
/// that a caller can hit: a project name in use, or an external ID already on another project
/// (a create that races a PUT).
fn unique_conflict_message(constraint: &str) -> Option<&'static str> {
    match constraint {
        "projects_org_id_name_key" => Some("conflict: a project with this name already exists"),
        "project_external_ids_org_system_id_key" => {
            Some("conflict: this external ID is already on another project")
        }
        "item_external_ids_org_system_id_key" => {
            Some("conflict: this external ID is already on another item")
        }
        "projects_name_key_unique" => Some(
            "A project with this name already exists. Names that differ only by case count as the same name.",
        ),
        "folders_name_key_unique" => Some(
            "A folder with this name already exists here. Names that differ only by case count as the same name.",
        ),
        "items_path_key_unique" => Some(
            "A file with this name already exists in this folder. Names that differ only by case count as the same name.",
        ),
        "folder_file_name_clash" => Some(
            "A folder and a file cannot have the same name in one place. Names that differ only by case count as the same name.",
        ),
        _ => None,
    }
}

/// The `error.reason` for a unique constraint that is a name clash: `name_taken`.
fn unique_conflict_reason(constraint: &str) -> Option<&'static str> {
    match constraint {
        "projects_org_id_name_key"
        | "projects_name_key_unique"
        | "folders_name_key_unique"
        | "items_path_key_unique"
        | "folder_file_name_clash" => Some("name_taken"),
        _ => None,
    }
}

impl AppError {
    /// `name_taken` when a database unique constraint broke by a name clash (see migration 0051).
    fn name_clash_reason(&self) -> Option<&'static str> {
        match &self.0 {
            PdmError::Db(e) => unique_violation(e).and_then(unique_conflict_reason),
            _ => None,
        }
    }

    /// The status, code and message sent for this error. Two database errors that are the
    /// caller's, not the server's, are answered as such; they were 500s:
    /// - a query that expected a row and found none (e.g. releasing an NC program that isn't
    ///   there): 404;
    /// - a unique constraint a request broke (a project name the organization already uses,
    ///   or an external ID already on another project): 409.
    fn parts(&self) -> (StatusCode, &'static str, String) {
        if let PdmError::Db(e) = &self.0
            && let Some(message) = unique_violation(e).and_then(unique_conflict_message)
        {
            return (StatusCode::CONFLICT, "conflict", message.to_string());
        }
        match &self.0 {
            PdmError::Db(sqlx::Error::RowNotFound) => {
                (StatusCode::NOT_FOUND, "not_found", "not found".to_string())
            }
            e => (
                StatusCode::from_u16(e.status_code()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                e.code(),
                e.to_string(),
            ),
        }
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        // A sign-in that must wait says when to try again.
        let retry_after = match &self.0 {
            PdmError::TooManyRequests { retry_after_secs, .. } => Some((*retry_after_secs).max(1)),
            _ => None,
        };
        let reason = self.0.reason().or_else(|| self.name_clash_reason());
        let (status, code, message) = self.parts();
        let body = serde_json::json!({
            "error": {
                "code": code,
                "reason": reason,
                "message": message,
            }
        });
        let mut response = (status, axum::Json(body)).into_response();
        if let Some(secs) = retry_after
            && let Ok(value) = axum::http::HeaderValue::from_str(&secs.to_string())
        {
            response.headers_mut().insert(axum::http::header::RETRY_AFTER, value);
        }
        response
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn a_clash_on_a_project_name_or_an_external_id_is_a_conflict() {
        assert_eq!(
            unique_conflict_message("projects_org_id_name_key"),
            Some("conflict: a project with this name already exists")
        );
        assert_eq!(
            unique_conflict_message("project_external_ids_org_system_id_key"),
            Some("conflict: this external ID is already on another project")
        );
        assert_eq!(unique_conflict_message("items_pkey"), None);
    }

    #[test]
    fn a_name_clash_is_a_conflict_with_the_name_taken_reason() {
        for constraint in [
            "projects_name_key_unique",
            "folders_name_key_unique",
            "items_path_key_unique",
            "folder_file_name_clash",
        ] {
            assert!(unique_conflict_message(constraint).is_some(), "{constraint}");
            assert_eq!(unique_conflict_reason(constraint), Some("name_taken"), "{constraint}");
        }
        assert_eq!(unique_conflict_reason("projects_org_id_name_key"), Some("name_taken"));
        assert_eq!(unique_conflict_reason("items_pkey"), None);
    }

    #[test]
    fn a_bad_name_is_a_400_with_its_reason() {
        let error = PdmError::BadRequestBecause {
            reason: "bad_name",
            message: "Folder name ends in a dot or a space.".into(),
        };
        assert_eq!(error.status_code(), 400);
        assert_eq!(error.code(), "bad_request");
        assert_eq!(error.reason(), Some("bad_name"));
    }

    #[test]
    fn a_sign_in_that_must_wait_says_when_to_try_again() {
        let response = AppError(PdmError::TooManyRequests {
            retry_after_secs: 0,
            message: "wait".into(),
        })
        .into_response();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(response.headers().get(axum::http::header::RETRY_AFTER).and_then(|v| v.to_str().ok()), Some("1"));
        let plain = AppError(PdmError::BadCredentials).into_response();
        assert!(plain.headers().get(axum::http::header::RETRY_AFTER).is_none());
    }

    #[tokio::test]
    async fn a_conflict_with_a_reason_names_it_in_the_body() {
        let response = AppError(PdmError::conflict_because("settings_key_not_set", "no key")).into_response();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("body");
        let body: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(body["error"]["code"], "conflict");
        assert_eq!(body["error"]["reason"], "settings_key_not_set");
        let plain = AppError(PdmError::Conflict("x".into())).into_response();
        let bytes = axum::body::to_bytes(plain.into_body(), usize::MAX).await.expect("body");
        let body: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert!(body["error"]["reason"].is_null(), "{body}");
    }

    #[test]
    fn a_missing_row_is_not_found_and_other_errors_keep_their_status() {
        let (status, code, _) = AppError(PdmError::Db(sqlx::Error::RowNotFound)).parts();
        assert_eq!((status, code), (StatusCode::NOT_FOUND, "not_found"));
        let (status, code, _) = AppError(PdmError::Db(sqlx::Error::PoolTimedOut)).parts();
        assert_eq!(
            (status, code),
            (StatusCode::INTERNAL_SERVER_ERROR, "db_error")
        );
        let (status, code, message) = AppError(PdmError::Conflict("x".into())).parts();
        assert_eq!(
            (status, code, message.as_str()),
            (StatusCode::CONFLICT, "conflict", "conflict: x")
        );
    }
}
