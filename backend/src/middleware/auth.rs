use axum::{
    extract::{FromRef, FromRequestParts},
    http::{header, request::Parts},
};
use chrono::Utc;
use jsonwebtoken::{decode, encode, DecodingKey, EncodingKey, Header, Validation};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Deserializer, Serialize};

use crate::config::database::row_to_safe_user;
use crate::config::env::{parse_duration_seconds, Env};
use crate::error::{AppError, AppResult};
use crate::models::SafeUser;
use crate::AppState;

fn deserialize_sub<'de, D>(deserializer: D) -> Result<i64, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum IntOrStr {
        Int(i64),
        Str(String),
    }

    match IntOrStr::deserialize(deserializer)? {
        IntOrStr::Int(i) => Ok(i),
        IntOrStr::Str(s) => s.parse::<i64>().map_err(serde::de::Error::custom),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JwtClaims {
    #[serde(deserialize_with = "deserialize_sub")]
    pub sub: i64,
    #[serde(default = "default_team_id")]
    pub team_id: i64,
    pub role: String,
    pub email: String,
    pub iat: usize,
    pub exp: usize,
}

fn default_team_id() -> i64 {
    1
}

pub fn sign_token(user: &SafeUser, env: &Env) -> AppResult<String> {
    let now = Utc::now().timestamp();
    let ttl = parse_duration_seconds(&env.jwt_expires_in);
    let claims = JwtClaims {
        sub: user.id,
        team_id: if user.team_id > 0 { user.team_id } else { 1 },
        role: user.role.clone(),
        email: user.email.clone(),
        iat: now as usize,
        exp: (now + ttl) as usize,
    };

    encode(
        &Header::default(),
        &claims,
        &EncodingKey::from_secret(env.jwt_secret.as_bytes()),
    )
    .map_err(AppError::internal)
}

pub fn verify_token(token: &str, env: &Env) -> Result<JwtClaims, jsonwebtoken::errors::Error> {
    let mut validation = Validation::default();
    validation.validate_exp = true;
    decode::<JwtClaims>(
        token,
        &DecodingKey::from_secret(env.jwt_secret.as_bytes()),
        &validation,
    )
    .map(|data| data.claims)
}

fn extract_token_from_parts(parts: &Parts) -> Option<String> {
    if let Some(auth_val) = parts.headers.get(header::AUTHORIZATION) {
        if let Ok(auth_str) = auth_val.to_str() {
            if let Some(rest) = auth_str.strip_prefix("Bearer ") {
                let trimmed = rest.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        }
    }

    if let Some(query) = parts.uri.query() {
        for pair in query.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                if k == "token" {
                    let decoded = percent_decode(v);
                    let trimmed = decoded.trim();
                    if !trimmed.is_empty() {
                        return Some(trimmed.to_string());
                    }
                }
            }
        }
    }

    None
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Axum extractor that validates JWT and loads the active user from SQLite.
#[derive(Debug, Clone)]
pub struct AuthUser(pub SafeUser);

impl AuthUser {
    pub fn team_id(&self) -> i64 {
        if self.0.team_id > 0 {
            self.0.team_id
        } else {
            1
        }
    }

    pub fn authorize(&self, allowed_roles: &[&str]) -> AppResult<()> {
        if !allowed_roles.contains(&self.0.role.as_str()) {
            return Err(AppError::forbidden(format!(
                "Acesso negado para o perfil \"{}\". Permissão necessária: {}.",
                self.0.role,
                allowed_roles.join(", ")
            )));
        }
        Ok(())
    }
}

impl<S> FromRequestParts<S> for AuthUser
where
    AppState: FromRef<S>,
    S: Send + Sync,
{
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let app_state = AppState::from_ref(state);
        let token = extract_token_from_parts(parts).ok_or_else(|| {
            AppError::unauthorized("Autenticação necessária. Faça login para continuar.")
        })?;

        let claims = verify_token(&token, &app_state.env).map_err(|_| {
            AppError::unauthorized("Sessão expirada ou token inválido. Faça login novamente.")
        })?;

        let conn = app_state.db.get()?;
        let user = conn
            .query_row(
                "SELECT id, team_id, name, email, role, phone, active, created_at FROM users WHERE id = ?1",
                params![claims.sub],
                |row| row_to_safe_user(row, false),
            )
            .optional()?;

        match user {
            Some(u) if u.active != 0 => Ok(AuthUser(u)),
            _ => Err(AppError::unauthorized("Usuário inativo ou não encontrado.")),
        }
    }
}
