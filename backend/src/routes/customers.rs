use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    routing::get,
    Json, Router,
};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::config::database::{row_to_customer, row_to_order};
use crate::error::{AppError, AppResult};
use crate::middleware::auth::AuthUser;
use crate::models::{val_to_trimmed_string, Customer};
use crate::routes::JsonBody;
use crate::AppState;

pub fn normalize_whatsapp(phone: &str, explicit_whatsapp: Option<&str>) -> String {
    let source = explicit_whatsapp
        .filter(|s| !s.is_empty())
        .unwrap_or(phone);
    let digits: String = source.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return String::new();
    }
    if digits.len() == 10 || digits.len() == 11 {
        return format!("55{digits}");
    }
    digits
}

#[derive(Deserialize)]
struct CustomerQuery {
    #[serde(default)]
    search: String,
}

#[derive(Serialize)]
struct CustomerWithStats {
    #[serde(flatten)]
    customer: Customer,
    orders_count: i64,
    total_spent: f64,
    last_order_date: Option<String>,
}

async fn list_customers(
    State(state): State<AppState>,
    auth: AuthUser,
    Query(query): Query<CustomerQuery>,
) -> AppResult<Json<Value>> {
    let team_id = auth.team_id();
    let search = query.search.trim().to_lowercase();

    let conn = state.db.get()?;
    let mut stmt = conn.prepare_cached(
        "SELECT c.*,
                COUNT(o.id) as orders_count,
                COALESCE(SUM(CASE WHEN o.status != 'cancelado' THEN o.total_amount ELSE 0 END), 0) as total_spent,
                MAX(o.delivery_date) as last_order_date
         FROM customers c
         LEFT JOIN orders o ON o.customer_id = c.id AND o.team_id = c.team_id
         WHERE c.team_id = ?1
         GROUP BY c.id
         ORDER BY c.name COLLATE NOCASE ASC",
    )?;

    let customers: Vec<CustomerWithStats> = stmt
        .query_map(params![team_id], |row| {
            Ok(CustomerWithStats {
                customer: row_to_customer(row)?,
                orders_count: row.get("orders_count")?,
                total_spent: row.get("total_spent")?,
                last_order_date: row.get("last_order_date")?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let filtered: Vec<CustomerWithStats> = if search.is_empty() {
        customers
    } else {
        customers
            .into_iter()
            .filter(|c| {
                c.customer.name.to_lowercase().contains(&search)
                    || c.customer.phone.to_lowercase().contains(&search)
                    || c.customer.neighborhood.to_lowercase().contains(&search)
                    || c.customer.email.to_lowercase().contains(&search)
            })
            .collect()
    };

    Ok(Json(json!({ "customers": filtered })))
}

async fn get_customer(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(id): Path<i64>,
) -> AppResult<Json<Value>> {
    let team_id = auth.team_id();
    let conn = state.db.get()?;
    let customer = conn
        .query_row(
            "SELECT * FROM customers WHERE id = ?1 AND team_id = ?2",
            params![id, team_id],
            row_to_customer,
        )
        .optional()?;

    let Some(customer) = customer else {
        return Err(AppError::not_found("Cliente não encontrado."));
    };

    let mut stmt = conn.prepare_cached(
        "SELECT * FROM orders WHERE customer_id = ?1 AND team_id = ?2 ORDER BY delivery_date DESC, id DESC",
    )?;
    let orders = stmt
        .query_map(params![id, team_id], row_to_order)?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    Ok(Json(json!({ "customer": customer, "orders": orders })))
}

async fn create_customer(
    State(state): State<AppState>,
    auth: AuthUser,
    JsonBody(body): JsonBody,
) -> AppResult<(StatusCode, Json<Value>)> {
    auth.authorize(&["admin", "confeiteira", "atendente"])?;
    let team_id = auth.team_id();

    let name = val_to_trimmed_string(body.get("name"));
    let phone = val_to_trimmed_string(body.get("phone"));
    if name.is_empty() || phone.is_empty() {
        return Err(AppError::bad_request(
            "Nome e telefone do cliente são obrigatórios.",
        ));
    }

    let explicit_wa = val_to_trimmed_string(body.get("whatsapp"));
    let whatsapp = normalize_whatsapp(&phone, Some(&explicit_wa));
    let email = val_to_trimmed_string(body.get("email"));
    let address = val_to_trimmed_string(body.get("address"));
    let neighborhood = val_to_trimmed_string(body.get("neighborhood"));
    let reference_point = val_to_trimmed_string(body.get("reference_point"));
    let notes = val_to_trimmed_string(body.get("notes"));

    let customer = {
        let conn = state.db.get()?;
        conn.execute(
            "INSERT INTO customers (team_id, name, phone, whatsapp, email, address, neighborhood, reference_point, notes, created_by)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                team_id,
                &name,
                &phone,
                &whatsapp,
                &email,
                &address,
                &neighborhood,
                &reference_point,
                &notes,
                auth.0.id
            ],
        )?;
        let id = conn.last_insert_rowid();
        conn.query_row(
            "SELECT * FROM customers WHERE id = ?1",
            params![id],
            row_to_customer,
        )?
    };

    state.events.broadcast(
        "customers",
        "created",
        json!({ "id": customer.id }),
        Some(team_id),
    );
    Ok((StatusCode::CREATED, Json(json!({ "customer": customer }))))
}

async fn update_customer(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(id): Path<i64>,
    JsonBody(body): JsonBody,
) -> AppResult<Json<Value>> {
    auth.authorize(&["admin", "confeiteira", "atendente"])?;
    let team_id = auth.team_id();

    let customer = {
        let conn = state.db.get()?;
        let existing = conn
            .query_row(
                "SELECT * FROM customers WHERE id = ?1 AND team_id = ?2",
                params![id, team_id],
                row_to_customer,
            )
            .optional()?;
        let Some(existing) = existing else {
            return Err(AppError::not_found("Cliente não encontrado."));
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
        if name.is_empty() || phone.is_empty() {
            return Err(AppError::bad_request(
                "Nome e telefone do cliente são obrigatórios.",
            ));
        }

        let wa_input = if body.get("whatsapp").is_some() {
            val_to_trimmed_string(body.get("whatsapp"))
        } else {
            existing.whatsapp
        };
        let whatsapp = normalize_whatsapp(&phone, Some(&wa_input));

        let email = if body.get("email").is_some() {
            val_to_trimmed_string(body.get("email"))
        } else {
            existing.email
        };
        let address = if body.get("address").is_some() {
            val_to_trimmed_string(body.get("address"))
        } else {
            existing.address
        };
        let neighborhood = if body.get("neighborhood").is_some() {
            val_to_trimmed_string(body.get("neighborhood"))
        } else {
            existing.neighborhood
        };
        let reference_point = if body.get("reference_point").is_some() {
            val_to_trimmed_string(body.get("reference_point"))
        } else {
            existing.reference_point
        };
        let notes = if body.get("notes").is_some() {
            val_to_trimmed_string(body.get("notes"))
        } else {
            existing.notes
        };

        conn.execute(
            "UPDATE customers SET
               name = ?1, phone = ?2, whatsapp = ?3, email = ?4, address = ?5,
               neighborhood = ?6, reference_point = ?7, notes = ?8,
               updated_at = datetime('now', 'localtime')
             WHERE id = ?9 AND team_id = ?10",
            params![
                &name,
                &phone,
                &whatsapp,
                &email,
                &address,
                &neighborhood,
                &reference_point,
                &notes,
                id,
                team_id
            ],
        )?;

        conn.query_row(
            "SELECT * FROM customers WHERE id = ?1",
            params![id],
            row_to_customer,
        )?
    };

    state
        .events
        .broadcast("customers", "updated", json!({ "id": id }), Some(team_id));
    Ok(Json(json!({ "customer": customer })))
}

async fn delete_customer(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(id): Path<i64>,
) -> AppResult<Json<Value>> {
    auth.authorize(&["admin", "confeiteira"])?;
    let team_id = auth.team_id();

    let changes = {
        let conn = state.db.get()?;
        conn.execute(
            "DELETE FROM customers WHERE id = ?1 AND team_id = ?2",
            params![id, team_id],
        )?
    };

    if changes == 0 {
        return Err(AppError::not_found("Cliente não encontrado."));
    }

    state
        .events
        .broadcast("customers", "deleted", json!({ "id": id }), Some(team_id));
    Ok(Json(json!({ "ok": true })))
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(list_customers).post(create_customer))
        .route(
            "/{id}",
            get(get_customer).put(update_customer).delete(delete_customer),
        )
}
