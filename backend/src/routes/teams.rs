use axum::{
    extract::State,
    http::StatusCode,
    routing::{get, post},
    Json, Router,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::json;

use crate::config::database::{
    generate_invite_code, row_to_safe_user, row_to_team, seed_team_settings,
};
use crate::error::{AppError, AppResult};
use crate::middleware::auth::{sign_token, AuthUser};
use crate::models::{js_truthy, val_to_string, val_to_trimmed_string, SafeUser, VALID_JOIN_ROLES};
use crate::routes::auth::get_team_info;
use crate::routes::JsonBody;
use crate::AppState;

fn ensure_can_leave_current_team(conn: &Connection, user: &SafeUser) -> AppResult<()> {
    if user.role != "admin" {
        return Ok(());
    }
    let team_id = if user.team_id > 0 { user.team_id } else { 1 };
    let others_count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM users WHERE team_id = ?1 AND id != ?2 AND active = 1",
        params![team_id, user.id],
        |r| r.get(0),
    )?;
    let other_admins_count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM users WHERE team_id = ?1 AND id != ?2 AND role = 'admin' AND active = 1",
        params![team_id, user.id],
        |r| r.get(0),
    )?;

    if others_count > 0 && other_admins_count == 0 {
        return Err(AppError::bad_request(
            "Você é a única administradora da equipe atual. Promova outro integrante para Admin antes de sair desta equipe.",
        ));
    }
    Ok(())
}

async fn get_current_team(
    State(state): State<AppState>,
    auth: AuthUser,
) -> AppResult<Json<serde_json::Value>> {
    let team_id = auth.team_id();
    let conn = state.db.get()?;
    let Some(mut team) = get_team_info(&conn, team_id, &auth.0.role)? else {
        return Err(AppError::not_found("Equipe não encontrada."));
    };
    let members_count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM users WHERE team_id = ?1 AND active = 1",
        params![team_id],
        |r| r.get(0),
    )?;
    team.members_count = Some(members_count);
    Ok(Json(json!({ "team": team })))
}

async fn update_current_team(
    State(state): State<AppState>,
    auth: AuthUser,
    JsonBody(body): JsonBody,
) -> AppResult<Json<serde_json::Value>> {
    auth.authorize(&["admin"])?;
    let team_id = auth.team_id();

    let team = {
        let conn = state.db.get()?;
        let existing = conn
            .query_row(
                "SELECT id, name, invite_code, default_join_role, created_at FROM teams WHERE id = ?1",
                params![team_id],
                row_to_team,
            )
            .optional()?;
        let Some(existing) = existing else {
            return Err(AppError::not_found("Equipe não encontrada."));
        };

        let name = if body.get("name").is_some() {
            val_to_trimmed_string(body.get("name"))
        } else {
            existing.name.clone()
        };
        if name.is_empty() {
            return Err(AppError::bad_request(
                "O nome da equipe não pode ficar em branco.",
            ));
        }

        let default_join_role = if body.get("default_join_role").is_some() {
            val_to_string(body.get("default_join_role"))
        } else {
            existing.default_join_role.clone()
        };
        if !VALID_JOIN_ROLES.contains(&default_join_role.as_str()) {
            return Err(AppError::bad_request(
                "Nível de acesso inicial inválido para convites.",
            ));
        }

        let invite_code = if js_truthy(body.get("regenerate_code")) {
            generate_invite_code(&conn)
        } else {
            existing.invite_code.clone()
        };

        conn.execute(
            "UPDATE teams
             SET name = ?1, default_join_role = ?2, invite_code = ?3, updated_at = datetime('now', 'localtime')
             WHERE id = ?4",
            params![&name, &default_join_role, &invite_code, team_id],
        )?;

        if body.get("name").is_some() {
            conn.execute(
                "INSERT INTO team_settings (team_id, key, value, updated_at)
                 VALUES (?1, 'bakery_name', ?2, datetime('now', 'localtime'))
                 ON CONFLICT(team_id, key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                params![team_id, &name],
            )?;
        }

        get_team_info(&conn, team_id, &auth.0.role)?
    };

    state
        .events
        .broadcast("settings", "updated", json!({ "team_id": team_id }), Some(team_id));
    state
        .events
        .broadcast("users", "updated", json!({ "team_id": team_id }), Some(team_id));

    Ok(Json(json!({ "team": team })))
}

async fn create_team(
    State(state): State<AppState>,
    auth: AuthUser,
    JsonBody(body): JsonBody,
) -> AppResult<(StatusCode, Json<serde_json::Value>)> {
    let name = val_to_trimmed_string(body.get("name"));
    if name.is_empty() {
        return Err(AppError::bad_request(
            "Informe o nome da nova equipe ou confeitaria.",
        ));
    }

    let raw_join_role = val_to_string(body.get("default_join_role"));
    let default_join_role = if VALID_JOIN_ROLES.contains(&raw_join_role.as_str()) {
        raw_join_role
    } else {
        "atendente".to_string()
    };

    let old_team_id = auth.team_id();

    let (new_team_id, updated_user, team) = {
        let mut conn = state.db.get()?;
        ensure_can_leave_current_team(&conn, &auth.0)?;

        let tx = conn.transaction()?;
        let code = generate_invite_code(&tx);
        tx.execute(
            "INSERT INTO teams (name, invite_code, default_join_role, created_by)
             VALUES (?1, ?2, ?3, ?4)",
            params![&name, &code, &default_join_role, auth.0.id],
        )?;
        let created_id = tx.last_insert_rowid();
        seed_team_settings(&tx, created_id, &name)?;

        tx.execute(
            "UPDATE users
             SET team_id = ?1, role = 'admin', updated_at = datetime('now', 'localtime')
             WHERE id = ?2",
            params![created_id, auth.0.id],
        )?;
        tx.commit()?;

        let updated_user = conn.query_row(
            "SELECT id, team_id, name, email, role, phone, active, created_at FROM users WHERE id = ?1",
            params![auth.0.id],
            |r| row_to_safe_user(r, false),
        )?;
        let team = get_team_info(&conn, created_id, "admin")?;
        (created_id, updated_user, team)
    };

    state.events.broadcast(
        "users",
        "updated",
        json!({ "id": updated_user.id }),
        Some(old_team_id),
    );
    state.events.broadcast(
        "users",
        "created",
        json!({ "id": updated_user.id }),
        Some(new_team_id),
    );

    let token = sign_token(&updated_user, &state.env)?;
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "token": token,
            "user": updated_user,
            "team": team,
        })),
    ))
}

async fn join_team(
    State(state): State<AppState>,
    auth: AuthUser,
    JsonBody(body): JsonBody,
) -> AppResult<Json<serde_json::Value>> {
    let invite_code = val_to_trimmed_string(body.get("invite_code")).to_uppercase();
    if invite_code.is_empty() {
        return Err(AppError::bad_request(
            "Informe o código de convite da equipe.",
        ));
    }

    let old_team_id = auth.team_id();
    let (target_team_id, updated_user, team) = {
        let conn = state.db.get()?;
        let target = conn
            .query_row(
                "SELECT id, name, invite_code, default_join_role, created_at FROM teams WHERE UPPER(invite_code) = ?1",
                params![&invite_code],
                row_to_team,
            )
            .optional()?;
        let Some(target) = target else {
            return Err(AppError::not_found("Código de convite não encontrado."));
        };

        if target.id == old_team_id {
            return Err(AppError::bad_request("Você já faz parte desta equipe."));
        }

        ensure_can_leave_current_team(&conn, &auth.0)?;

        let assigned_role = if VALID_JOIN_ROLES.contains(&target.default_join_role.as_str()) {
            target.default_join_role.as_str()
        } else {
            "visualizador"
        };

        conn.execute(
            "UPDATE users
             SET team_id = ?1, role = ?2, updated_at = datetime('now', 'localtime')
             WHERE id = ?3",
            params![target.id, assigned_role, auth.0.id],
        )?;

        let updated_user = conn.query_row(
            "SELECT id, team_id, name, email, role, phone, active, created_at FROM users WHERE id = ?1",
            params![auth.0.id],
            |r| row_to_safe_user(r, false),
        )?;
        let team = get_team_info(&conn, target.id, &updated_user.role)?;
        (target.id, updated_user, team)
    };

    state.events.broadcast(
        "users",
        "updated",
        json!({ "id": updated_user.id }),
        Some(old_team_id),
    );
    state.events.broadcast(
        "users",
        "created",
        json!({ "id": updated_user.id }),
        Some(target_team_id),
    );

    let token = sign_token(&updated_user, &state.env)?;
    Ok(Json(json!({
        "token": token,
        "user": updated_user,
        "team": team,
    })))
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/current", get(get_current_team).put(update_current_team))
        .route("/", post(create_team))
        .route("/join", post(join_team))
}
