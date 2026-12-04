pub mod config;
pub mod error;
pub mod middleware;
pub mod models;
pub mod routes;
pub mod services;

use std::path::PathBuf;
use std::sync::Arc;

use axum::{
    extract::{DefaultBodyLimit, State},
    http::{header, HeaderName, HeaderValue, StatusCode},
    routing::get,
    Json, Router,
};
use chrono::{SecondsFormat, Utc};
use serde_json::{json, Value};
use tower_http::{
    compression::{
        predicate::{DefaultPredicate, NotForContentType, Predicate},
        CompressionLayer,
    },
    cors::{AllowHeaders, AllowMethods, AllowOrigin, CorsLayer},
    services::{ServeDir, ServeFile},
    set_header::SetResponseHeaderLayer,
};

use crate::config::database::{get_settings_map, DbPool};
use crate::config::env::Env;
use crate::error::AppResult;
use crate::services::events::EventHub;

#[derive(Clone)]
pub struct AppState {
    pub db: DbPool,
    pub env: Arc<Env>,
    pub events: EventHub,
}

async fn health(State(state): State<AppState>) -> AppResult<Json<Value>> {
    let conn = state.db.get()?;
    let settings = get_settings_map(&conn, 1)?;
    let bakery_name = settings
        .get("bakery_name")
        .filter(|s| !s.is_empty())
        .cloned()
        .unwrap_or_else(|| state.env.bakery_name.clone());

    Ok(Json(json!({
        "ok": true,
        "bakery_name": bakery_name,
        "timestamp": Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
    })))
}

async fn api_not_found() -> (StatusCode, Json<Value>) {
    (
        StatusCode::NOT_FOUND,
        Json(json!({ "error": "Rota da API não encontrada." })),
    )
}

fn build_cors_layer(cors_origin: &str) -> CorsLayer {
    let base = CorsLayer::new()
        .allow_credentials(true)
        .allow_methods(AllowMethods::mirror_request())
        .allow_headers(AllowHeaders::mirror_request());

    if cors_origin.trim() == "*" {
        base.allow_origin(AllowOrigin::mirror_request())
    } else {
        let origins: Vec<HeaderValue> = cors_origin
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .filter_map(|s| HeaderValue::from_str(s).ok())
            .collect();
        if origins.is_empty() {
            base.allow_origin(AllowOrigin::mirror_request())
        } else {
            base.allow_origin(AllowOrigin::list(origins))
        }
    }
}

pub fn create_app(db: DbPool, env: Env, frontend_dist: Option<PathBuf>) -> Router {
    let dist_dir = frontend_dist.unwrap_or_else(|| env.root_dir.join("frontend").join("dist"));
    let cors = build_cors_layer(&env.cors_origin);

    let state = AppState {
        db,
        env: Arc::new(env),
        events: EventHub::new(),
    };

    let api_router = Router::new()
        .route("/health", get(health))
        .nest("/auth", routes::auth::router())
        .nest("/teams", routes::teams::router())
        .nest("/users", routes::users::router())
        .nest("/settings", routes::settings::router())
        .nest("/ingredients", routes::ingredients::router())
        .nest("/recipes", routes::recipes::router())
        .nest("/customers", routes::customers::router())
        .nest("/orders", routes::orders::router())
        .nest("/planner", routes::planner::router())
        .nest("/dashboard", routes::dashboard::router())
        .nest("/events", routes::events::router())
        .fallback(api_not_found);

    let mut app = Router::new().nest("/api", api_router);

    if dist_dir.exists() {
        let index_file = dist_dir.join("index.html");
        let serve_dir = ServeDir::new(&dist_dir).fallback(ServeFile::new(index_file));
        app = app.fallback_service(serve_dir);
    }

    let compression_predicate =
        DefaultPredicate::new().and(NotForContentType::new("text/event-stream"));

    app.layer(CompressionLayer::new().compress_when(compression_predicate))
        .layer(DefaultBodyLimit::max(2 * 1024 * 1024))
        .layer(cors)
        .layer(SetResponseHeaderLayer::if_not_present(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        ))
        .layer(SetResponseHeaderLayer::if_not_present(
            header::X_FRAME_OPTIONS,
            HeaderValue::from_static("SAMEORIGIN"),
        ))
        .layer(SetResponseHeaderLayer::if_not_present(
            header::REFERRER_POLICY,
            HeaderValue::from_static("no-referrer"),
        ))
        .layer(SetResponseHeaderLayer::if_not_present(
            HeaderName::from_static("x-dns-prefetch-control"),
            HeaderValue::from_static("off"),
        ))
        .layer(SetResponseHeaderLayer::if_not_present(
            HeaderName::from_static("x-download-options"),
            HeaderValue::from_static("noopen"),
        ))
        .layer(SetResponseHeaderLayer::if_not_present(
            HeaderName::from_static("x-permitted-cross-domain-policies"),
            HeaderValue::from_static("none"),
        ))
        .with_state(state)
}
