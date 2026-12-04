use axum::{extract::State, routing::get, Json, Router};
use rusqlite::params;
use serde_json::{json, Value};

use crate::config::database::get_settings_map;
use crate::error::AppResult;
use crate::middleware::auth::AuthUser;
use crate::models::val_to_string;
use crate::routes::JsonBody;
use crate::AppState;

const ALLOWED_KEYS: [&str; 7] = [
    "bakery_name",
    "labor_hour_rate",
    "default_indirect_cost_pct",
    "default_profit_margin_pct",
    "card_fee_pct",
    "daily_order_limit",
    "whatsapp_greeting",
];

async fn get_settings(
    State(state): State<AppState>,
    auth: AuthUser,
) -> AppResult<Json<Value>> {
    let conn = state.db.get()?;
    let settings = get_settings_map(&conn, auth.team_id())?;
    Ok(Json(json!({ "settings": settings })))
}

async fn update_settings(
    State(state): State<AppState>,
    auth: AuthUser,
    JsonBody(body): JsonBody,
) -> AppResult<Json<Value>> {
    auth.authorize(&["admin"])?;
    let team_id = auth.team_id();

    let settings = {
        let mut conn = state.db.get()?;
        let tx = conn.transaction()?;
        {
            let mut upsert = tx.prepare(
                "INSERT INTO team_settings (team_id, key, value, updated_at)
                 VALUES (?1, ?2, ?3, datetime('now', 'localtime'))
                 ON CONFLICT(team_id, key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            )?;
            for key in ALLOWED_KEYS {
                if let Some(val) = body.get(key) {
                    if !val.is_null() {
                        upsert.execute(params![team_id, key, val_to_string(Some(val))])?;
                    }
                }
            }
        }
        if let Some(bn) = body.get("bakery_name") {
            let trimmed = val_to_string(Some(bn)).trim().to_string();
            if !trimmed.is_empty() {
                tx.execute(
                    "UPDATE teams SET name = ?1, updated_at = datetime('now', 'localtime') WHERE id = ?2",
                    params![&trimmed, team_id],
                )?;
            }
        }
        tx.commit()?;
        get_settings_map(&conn, team_id)?
    };

    state
        .events
        .broadcast("settings", "updated", json!(&settings), Some(team_id));
    Ok(Json(json!({ "settings": settings })))
}

pub fn router() -> Router<AppState> {
    Router::new().route("/", get(get_settings).put(update_settings))
}
