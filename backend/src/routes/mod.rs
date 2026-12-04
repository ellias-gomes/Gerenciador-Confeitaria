pub mod auth;
pub mod customers;
pub mod dashboard;
pub mod events;
pub mod ingredients;
pub mod orders;
pub mod planner;
pub mod recipes;
pub mod settings;
pub mod teams;
pub mod users;

use axum::{
    body::Bytes,
    extract::{FromRequest, Request},
};
use serde_json::{Map, Value};

use crate::error::AppError;

/// Extractor that parses JSON bodies and defaults empty bodies to `{}` (like Express `req.body || {}`).
pub struct JsonBody(pub Value);

impl<S> FromRequest<S> for JsonBody
where
    S: Send + Sync,
{
    type Rejection = AppError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let bytes = Bytes::from_request(req, state)
            .await
            .map_err(|e| AppError::bad_request(format!("Corpo da requisição inválido: {e}")))?;

        if bytes.is_empty() {
            return Ok(JsonBody(Value::Object(Map::new())));
        }

        let value: Value = serde_json::from_slice(&bytes)
            .map_err(|_| AppError::bad_request("JSON inválido no corpo da requisição."))?;
        Ok(JsonBody(value))
    }
}
