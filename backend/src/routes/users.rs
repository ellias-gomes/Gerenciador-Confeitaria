use axum::{
    extract::{Path, State},
    http::StatusCode,
    routing::{get, put},
    Json, Router,
};
use rusqlite::{params, OptionalExtension};
use serde_json::json;

use crate::config::database::{row_to_safe_user, row_to_user};
use crate::error::{AppError, AppResult};
use crate::middleware::auth::AuthUser;
use crate::models::{js_truthy, val_to_string, val_to_trimmed_string, ROLES};
use crate::routes::JsonBody;
use crate::AppState;

fn bcrypt_cost(state: &AppState) -> u32 {
    if state.env.node_env == "test" {
        4
    } else {
        10
    }
}

async fn list_users(
    State(state): State<AppState>,
    auth: AuthUser,
) -> AppResult<Json<serde_json::Value>> {
    auth.authorize(&["admin"])?;
    let team_id = auth.team_id();

    let conn = state.db.get()?;
    let mut stmt = conn.prepare_cached(
        "SELECT id, team_id, name, email, role, phone, active, created_at, updated_at
         FROM users WHERE team_id = ?1 ORDER BY id ASC",
    )?;
    let users = stmt
        .query_map(params![team_id], |r| row_to_safe_user(r, true))?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    Ok(Json(json!({ "users": users })))
}

async fn create_user(
    State(state): State<AppState>,
    auth: AuthUser,
    JsonBody(body): JsonBody,
) -> AppResult<(StatusCode, Json<serde_json::Value>)> {
    auth.authorize(&["admin"])?;
    let team_id = auth.team_id();

    let name = val_to_trimmed_string(body.get("name"));
    let email = val_to_trimmed_string(body.get("email")).to_lowercase();
    let password = val_to_string(body.get("password"));
    let raw_role = val_to_string(body.get("role"));
    let role = if ROLES.contains(&raw_role.as_str()) {
        raw_role
    } else {
        "atendente".to_string()
    };
    let phone = val_to_trimmed_string(body.get("phone"));

    if name.is_empty() || email.is_empty() || password.is_empty() {
        return Err(AppError::bad_request(
            "Nome, e-mail e senha são obrigatórios.",
        ));
    }
    if password.chars().count() < 6 {
        return Err(AppError::bad_request(
            "A senha deve ter pelo menos 6 caracteres.",
        ));
    }

    {
        let conn = state.db.get()?;
        let existing: Option<i64> = conn
            .query_row(
                "SELECT id FROM users WHERE email = ?1",
                params![&email],
                |r| r.get(0),
            )
            .optional()?;
        if existing.is_some() {
            return Err(AppError::conflict("Já existe um usuário com este e-mail."));
        }
    }

    let cost = bcrypt_cost(&state);
    let pw = password.clone();
    let hash = tokio::task::spawn_blocking(move || bcrypt::hash(pw, cost))
        .await?
        .map_err(AppError::internal)?;

    let user = {
        let conn = state.db.get()?;
        conn.execute(
            "INSERT INTO users (team_id, name, email, password_hash, role, phone, active)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1)",
            params![team_id, &name, &email, &hash, &role, &phone],
        )?;
        let id = conn.last_insert_rowid();
        conn.query_row(
            "SELECT id, team_id, name, email, role, phone, active, created_at FROM users WHERE id = ?1",
            params![id],
            |r| row_to_safe_user(r, false),
        )?
    };

    state
        .events
        .broadcast("users", "created", json!({ "id": user.id }), Some(team_id));
    Ok((StatusCode::CREATED, Json(json!({ "user": user }))))
}

async fn update_user(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(target_id): Path<i64>,
    JsonBody(body): JsonBody,
) -> AppResult<Json<serde_json::Value>> {
    auth.authorize(&["admin"])?;
    let team_id = auth.team_id();

    let existing = {
        let conn = state.db.get()?;
        conn.query_row(
            "SELECT * FROM users WHERE id = ?1 AND team_id = ?2",
            params![target_id, team_id],
            row_to_user,
        )
        .optional()?
    };

    let Some(existing) = existing else {
        return Err(AppError::not_found("Usuário não encontrado nesta equipe."));
    };

    let name = if body.get("name").is_some() {
        val_to_trimmed_string(body.get("name"))
    } else {
        existing.name
    };
    let phone = if body.get("phone").is_some() {
        val_to_trimmed_string(body.get("phone"))
    } else {
        existing.phone
    };
    let role = if body.get("role").is_some() {
        val_to_string(body.get("role"))
    } else {
        existing.role
    };
    let active = if body.get("active").is_some() {
        if js_truthy(body.get("active")) { 1 } else { 0 }
    } else {
        existing.active
    };
    let new_password = val_to_string(body.get("password"));

    if !ROLES.contains(&role.as_str()) {
        return Err(AppError::bad_request("Nível de acesso inválido."));
    }

    if target_id == auth.0.id && (role != "admin" || active == 0) {
        return Err(AppError::bad_request(
            "Você não pode rebaixar ou desativar seu próprio usuário administrador.",
        ));
    }

    let hash_opt = if !new_password.is_empty() {
        if new_password.chars().count() < 6 {
            return Err(AppError::bad_request(
                "A senha deve ter pelo menos 6 caracteres.",
            ));
        }
        let cost = bcrypt_cost(&state);
        let pw = new_password.clone();
        let h = tokio::task::spawn_blocking(move || bcrypt::hash(pw, cost))
            .await?
            .map_err(AppError::internal)?;
        Some(h)
    } else {
        None
    };

    let updated = {
        let conn = state.db.get()?;
        if let Some(hash) = hash_opt {
            conn.execute(
                "UPDATE users SET name = ?1, phone = ?2, role = ?3, active = ?4, password_hash = ?5, updated_at = datetime('now', 'localtime')
                 WHERE id = ?6 AND team_id = ?7",
                params![&name, &phone, &role, active, &hash, target_id, team_id],
            )?;
        } else {
            conn.execute(
                "UPDATE users SET name = ?1, phone = ?2, role = ?3, active = ?4, updated_at = datetime('now', 'localtime')
                 WHERE id = ?5 AND team_id = ?6",
                params![&name, &phone, &role, active, target_id, team_id],
            )?;
        }

        conn.query_row(
            "SELECT id, team_id, name, email, role, phone, active, created_at, updated_at FROM users WHERE id = ?1",
            params![target_id],
            |r| row_to_safe_user(r, true),
        )?
    };

    state
        .events
        .broadcast("users", "updated", json!({ "id": target_id }), Some(team_id));
    Ok(Json(json!({ "user": updated })))
}

async fn delete_user(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(target_id): Path<i64>,
) -> AppResult<Json<serde_json::Value>> {
    auth.authorize(&["admin"])?;
    let team_id = auth.team_id();

    if target_id == auth.0.id {
        return Err(AppError::bad_request(
            "Você não pode excluir o próprio usuário conectado.",
        ));
    }

    let changes = {
        let conn = state.db.get()?;
        conn.execute(
            "DELETE FROM users WHERE id = ?1 AND team_id = ?2",
            params![target_id, team_id],
        )?
    };

    if changes == 0 {
        return Err(AppError::not_found("Usuário não encontrado nesta equipe."));
    }

    state
        .events
        .broadcast("users", "deleted", json!({ "id": target_id }), Some(team_id));
    Ok(Json(json!({ "ok": true })))
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(list_users).post(create_user))
        .route("/{id}", put(update_user).delete(delete_user))
}
