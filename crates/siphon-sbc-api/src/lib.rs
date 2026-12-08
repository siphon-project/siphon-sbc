//! The HTTP API of siphon-sbc.
//!
//! Two probes for the orchestrator so far:
//!
//! - `GET /health` (liveness): the process is up and serving. It touches nothing else, so a database
//!   outage never gets a healthy replica restarted.
//! - `GET /ready` (readiness): this replica can serve, meaning the database answers and its schema is
//!   the one this release was built for. A replica that is not ready is taken out of the Service and
//!   receives no traffic until it is.

pub mod error;

use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Json;
use axum::routing::get;
use serde::Serialize;
use siphon_sbc_core::db::Database;
use siphon_sbc_core::migrate;

pub use error::ApiError;

/// What every handler can reach.
#[derive(Clone)]
pub struct AppState {
    /// The Postgres pool.
    pub database: Database,
}

/// The router, with every route.
pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/ready", get(ready))
        .with_state(state)
}

#[derive(Debug, Serialize, PartialEq, Eq)]
struct Health {
    status: &'static str,
}

async fn health() -> Json<Health> {
    Json(Health { status: "ok" })
}

#[derive(Debug, Serialize, PartialEq, Eq)]
struct Ready {
    status: &'static str,
    schema_version: i32,
}

async fn ready(State(state): State<AppState>) -> Result<Json<Ready>, ApiError> {
    let connection = state
        .database
        .get()
        .await
        .map_err(|error| ApiError::database_unavailable(&error))?;
    let found = migrate::schema_version(&*connection)
        .await
        .map_err(|error| ApiError::database_unavailable(&error.into()))?;
    let expected = migrate::latest_version();
    if found != expected {
        // Behind: migrations have not run yet. Ahead: a newer release migrated, and this replica is
        // the old one in a rolling upgrade, still able to run but about to be replaced. Either way it
        // stays out of the Service until its schema matches.
        tracing::warn!(
            found,
            expected,
            "schema version does not match this release"
        );
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "schema_mismatch",
            format!("the database schema is version {found}, this release needs {expected}"),
        ));
    }
    Ok(Json(Ready {
        status: "ready",
        schema_version: found,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use siphon_sbc_core::config::Config;
    use tower::ServiceExt;

    /// A pool aimed at a port nothing listens on: it never connects, so only routes that leave the
    /// database alone can succeed.
    fn unreachable_state() -> AppState {
        let config = Config::parse(
            "node:\n  id: node-a\ndatabase:\n  url: postgresql://nobody@127.0.0.1:9/none\n",
        )
        .unwrap();
        AppState {
            database: Database::new(&config.database).unwrap(),
        }
    }

    async fn call(router: Router, path: &str) -> (StatusCode, serde_json::Value) {
        let response = router
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn health_answers_without_the_database() {
        let (status, body) = call(router(unreachable_state()), "/health").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, serde_json::json!({"status": "ok"}));
    }

    #[tokio::test]
    async fn ready_is_refused_while_the_database_is_unreachable() {
        let (status, body) = call(router(unreachable_state()), "/ready").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["error"]["code"], "database_unavailable");
    }

    #[tokio::test]
    async fn an_unknown_path_is_not_found() {
        let response = router(unreachable_state())
            .oneshot(Request::get("/nothing").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
}
