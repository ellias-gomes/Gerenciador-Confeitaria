use axum::{
    extract::State,
    http::StatusCode,
    routing::{get, post},
    Json, Router,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::json;

use crate::config::database::{
    generate_invite_code, row_to_safe_user, row_to_team, row_to_user, seed_team_settings,
};
use crate::error::{AppError, AppResult};
use crate::middleware::auth::{sign_token, AuthUser};
use crate::models::{val_to_string, val_to_trimmed_string, TeamInfo, VALID_JOIN_ROLES};
use crate::routes::JsonBody;
use crate::AppState;

pub fn get_team_info(conn: &Connection, team_id: i64, role: &str) -> rusqlite::Result<Option<TeamInfo>> {
    let team = conn
        .query_row(
            "SELECT id, name, invite_code, default_join_role, created_at FROM teams WHERE id = ?1",
            params![team_id],
            row_to_team,
        )
        .optional()?;

    Ok(team.map(|t| TeamInfo {
        id: t.id,
        name: t.name,
        default_join_role: t.default_join_role,
        invite_code: if role == "admin" {
            Some(t.invite_code)
        } else {
            None
        },
        members_count: None,
    }))
}

fn bcrypt_cost(state: &AppState) -> u32 {
    if state.env.node_env == "test" {
        4
    } else {
        10
    }
}

async fn login(
    State(state): State<AppState>,
    JsonBody(body): JsonBody,
) -> AppResult<Json<serde_json::Value>> {
    let email = val_to_trimmed_string(body.get("email")).to_lowercase();
    let password = val_to_string(body.get("password"));

    if email.is_empty() || password.is_empty() {
        return Err(AppError::bad_request("Informe e-mail e senha."));
    }

    let user = {
        let conn = state.db.get()?;
        conn.query_row(
            "SELECT * FROM users WHERE email = ?1",
            params![&email],
            row_to_user,
        )
        .optional()?
    };

    let Some(user) = user else {
        return Err(AppError::unauthorized("E-mail ou senha inválidos."));
    };

    let hash = user.password_hash.clone();
    let pw = password.clone();
    let valid = tokio::task::spawn_blocking(move || bcrypt::verify(pw, &hash).unwrap_or(false))
        .await?;

    if !valid {
        return Err(AppError::unauthorized("E-mail ou senha inválidos."));
    }

    if user.active == 0 {
        return Err(AppError::forbidden(
            "Sua conta está desativada. Fale com a administradora.",
        ));
    }

    let safe_user = user.into_safe();
    let token = sign_token(&safe_user, &state.env)?;
    let team = {
        let conn = state.db.get()?;
        get_team_info(&conn, safe_user.team_id, &safe_user.role)?
    };

    Ok(Json(json!({
        "token": token,
        "user": safe_user,
        "team": team,
    })))
}

async fn register(
    State(state): State<AppState>,
    JsonBody(body): JsonBody,
) -> AppResult<(StatusCode, Json<serde_json::Value>)> {
    let name = val_to_trimmed_string(body.get("name"));
    let email = val_to_trimmed_string(body.get("email")).to_lowercase();
    let password = val_to_string(body.get("password"));
    let phone = val_to_trimmed_string(body.get("phone"));
    let team_name = val_to_trimmed_string(body.get("team_name"));
    let invite_code = val_to_trimmed_string(body.get("invite_code")).to_uppercase();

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
            return Err(AppError::conflict("Este e-mail já está cadastrado."));
        }
    }

    let cost = bcrypt_cost(&state);
    let pw = password.clone();
    let hash = tokio::task::spawn_blocking(move || bcrypt::hash(pw, cost))
        .await?
        .map_err(AppError::internal)?;

    if !team_name.is_empty() {
        let (new_user, team_id, team) = {
            let mut conn = state.db.get()?;
            let tx = conn.transaction()?;
            let code = generate_invite_code(&tx);
            tx.execute(
                "INSERT INTO teams (name, invite_code, default_join_role) VALUES (?1, ?2, 'atendente')",
                params![&team_name, &code],
            )?;
            let new_team_id = tx.last_insert_rowid();
            seed_team_settings(&tx, new_team_id, &team_name)?;

            tx.execute(
                "INSERT INTO users (team_id, name, email, password_hash, role, phone, active)
                 VALUES (?1, ?2, ?3, ?4, 'admin', ?5, 1)",
                params![new_team_id, &name, &email, &hash, &phone],
            )?;
            let user_id = tx.last_insert_rowid();

            tx.execute(
                "UPDATE teams SET created_by = ?1 WHERE id = ?2",
                params![user_id, new_team_id],
            )?;
            tx.commit()?;

            let new_user = conn.query_row(
                "SELECT id, team_id, name, email, role, phone, active, created_at FROM users WHERE id = ?1",
                params![user_id],
                |r| row_to_safe_user(r, false),
            )?;
            let team = get_team_info(&conn, new_team_id, "admin")?;
            (new_user, new_team_id, team)
        };

        let token = sign_token(&new_user, &state.env)?;
        state
            .events
            .broadcast("users", "created", json!({ "id": new_user.id }), Some(team_id));

        return Ok((
            StatusCode::CREATED,
            Json(json!({
                "token": token,
                "user": new_user,
                "team": team,
            })),
        ));
    }

    let mut team_id: i64 = 1;
    let mut assigned_role = state.env.default_register_role.clone();

    let (new_user, team) = {
        let conn = state.db.get()?;

        if !invite_code.is_empty() {
            let target_team = conn
                .query_row(
                    "SELECT id, name, invite_code, default_join_role, created_at FROM teams WHERE UPPER(invite_code) = ?1",
                    params![&invite_code],
                    row_to_team,
                )
                .optional()?;

            let Some(target) = target_team else {
                return Err(AppError::not_found(
                    "Código de convite não encontrado. Verifique com a administradora da equipe.",
                ));
            };
            team_id = target.id;
            assigned_role = if VALID_JOIN_ROLES.contains(&target.default_join_role.as_str()) {
                target.default_join_role
            } else {
                "visualizador".to_string()
            };
        }

        conn.execute(
            "INSERT INTO users (team_id, name, email, password_hash, role, phone, active)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1)",
            params![team_id, &name, &email, &hash, &assigned_role, &phone],
        )?;
        let user_id = conn.last_insert_rowid();

        let new_user = conn.query_row(
            "SELECT id, team_id, name, email, role, phone, active, created_at FROM users WHERE id = ?1",
            params![user_id],
            |r| row_to_safe_user(r, false),
        )?;
        let team = get_team_info(&conn, team_id, &new_user.role)?;
        (new_user, team)
    };

    let token = sign_token(&new_user, &state.env)?;
    state
        .events
        .broadcast("users", "created", json!({ "id": new_user.id }), Some(team_id));

    Ok((
        StatusCode::CREATED,
        Json(json!({
            "token": token,
            "user": new_user,
            "team": team,
        })),
    ))
}

async fn get_me(
    State(state): State<AppState>,
    auth: AuthUser,
) -> AppResult<Json<serde_json::Value>> {
    let conn = state.db.get()?;
    let team = get_team_info(&conn, auth.team_id(), &auth.0.role)?;
    Ok(Json(json!({
        "user": auth.0,
        "team": team,
    })))
}

async fn update_me(
    State(state): State<AppState>,
    auth: AuthUser,
    JsonBody(body): JsonBody,
) -> AppResult<Json<serde_json::Value>> {
    let name = match body.get("name") {
        Some(v) if !val_to_string(Some(v)).is_empty() => val_to_trimmed_string(Some(v)),
        _ => auth.0.name.trim().to_string(),
    };
    let phone = match body.get("phone") {
        Some(v) => val_to_trimmed_string(Some(v)),
        None => auth.0.phone.clone(),
    };
    let new_password = val_to_string(body.get("new_password"));

    if name.is_empty() {
        return Err(AppError::bad_request("O nome não pode ficar em branco."));
    }

    let hash_opt = if !new_password.is_empty() {
        if new_password.chars().count() < 6 {
            return Err(AppError::bad_request(
                "A nova senha deve ter pelo menos 6 caracteres.",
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

    let (updated, team) = {
        let conn = state.db.get()?;
        if let Some(hash) = hash_opt {
            conn.execute(
                "UPDATE users SET name = ?1, phone = ?2, password_hash = ?3, updated_at = datetime('now', 'localtime') WHERE id = ?4",
                params![&name, &phone, &hash, auth.0.id],
            )?;
        } else {
            conn.execute(
                "UPDATE users SET name = ?1, phone = ?2, updated_at = datetime('now', 'localtime') WHERE id = ?3",
                params![&name, &phone, auth.0.id],
            )?;
        }

        let updated = conn.query_row(
            "SELECT id, team_id, name, email, role, phone, active, created_at FROM users WHERE id = ?1",
            params![auth.0.id],
            |r| row_to_safe_user(r, false),
        )?;
        let team = get_team_info(&conn, updated.team_id, &updated.role)?;
        (updated, team)
    };

    Ok(Json(json!({
        "user": updated,
        "team": team,
    })))
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/login", post(login))
        .route("/register", post(register))
        .route("/me", get(get_me).put(update_me))
}
