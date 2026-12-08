//! The router against a real Postgres: what readiness says about a database in each state.
#![cfg(feature = "postgres-tests")]
// Test helpers unwrap: a failure here is the test failing, which is what should happen.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use axum::body::Body;
use axum::http::{Request, StatusCode};
use siphon_sbc_api::{AppState, router};
use siphon_sbc_core::migrate::latest_version;
use siphon_sbc_core::testing::TestDatabase;
use tower::ServiceExt;

async fn ready(test: &TestDatabase) -> (StatusCode, serde_json::Value) {
    let state = AppState {
        database: test.database.clone(),
    };
    let response = router(state)
        .oneshot(Request::get("/ready").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn a_migrated_database_is_ready_at_this_releases_schema() {
    let test = TestDatabase::migrated().await.expect("test database");
    let (status, body) = ready(&test).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        serde_json::json!({"status": "ready", "schema_version": latest_version()})
    );
    test.finish().await.expect("drop test database");
}

#[tokio::test]
async fn an_unmigrated_database_is_not_ready() {
    let test = TestDatabase::empty().await.expect("test database");
    let (status, body) = ready(&test).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["error"]["code"], "schema_mismatch");
    test.finish().await.expect("drop test database");
}
