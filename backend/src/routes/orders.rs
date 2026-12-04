use std::collections::HashMap;

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{get, patch},
    Json, Router,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::config::database::{
    get_settings_map, row_to_order, row_to_order_item, row_to_recipe,
};
use crate::error::{AppError, AppResult};
use crate::middleware::auth::AuthUser;
use crate::models::{
    fmt_brl, js_number_or, js_opt_id, js_truthy, val_to_string, val_to_trimmed_string,
    OrderItemRow, OrderRow, RecipeItemJoined, VALID_ORDER_STATUSES, VALID_PAYMENT_STATUSES,
};
use crate::routes::customers::normalize_whatsapp;
use crate::routes::JsonBody;
use crate::services::pricing::{calculate_recipe_metrics, round2, RecipePricingInput};
use crate::services::units::convert_quantity;
use crate::AppState;

fn generate_order_code(conn: &Connection, team_id: i64) -> rusqlite::Result<String> {
    let total: i64 = conn.query_row(
        "SELECT COUNT(*) FROM orders WHERE team_id = ?1",
        params![team_id],
        |r| r.get(0),
    )?;
    let mut seq = total + 1;
    let prefix = if team_id == 1 {
        "PED".to_string()
    } else {
        format!("PED-T{team_id}")
    };
    let mut exists_stmt = conn.prepare_cached("SELECT 1 FROM orders WHERE order_code = ?1")?;
    loop {
        let candidate = format!("{prefix}-{seq:04}");
        let exists: Option<i64> = exists_stmt
            .query_row(params![&candidate], |r| r.get(0))
            .optional()?;
        if exists.is_none() {
            return Ok(candidate);
        }
        seq += 1;
    }
}

#[derive(Serialize)]
struct HydratedOrder {
    #[serde(flatten)]
    order: OrderRow,
    items: Vec<OrderItemRow>,
    remaining_amount: f64,
    estimated_profit: f64,
    whatsapp_summary: String,
}

fn hydrate_order_with_items(
    order: OrderRow,
    items: Vec<OrderItemRow>,
    settings: &HashMap<String, String>,
) -> HydratedOrder {
    let remaining_amount = round2((order.total_amount - order.deposit_paid).max(0.0));
    let estimated_profit = round2(order.total_amount - order.total_cost);

    let greeting = settings
        .get("whatsapp_greeting")
        .filter(|s| !s.is_empty())
        .map(String::as_str)
        .unwrap_or("Olá! Segue o resumo do seu pedido:");

    let delivery_time_label = if order.delivery_time.is_empty() {
        "a combinar"
    } else {
        order.delivery_time.as_str()
    };
    let delivery_type_label = if order.delivery_type == "entrega" {
        "Entrega"
    } else {
        "Retirada"
    };

    let mut lines: Vec<String> = vec![
        greeting.to_string(),
        format!("*Pedido:* {}", order.order_code),
        format!("*Cliente:* {}", order.customer_name),
        format!(
            "*Entrega/Retirada:* {} às {} ({})",
            order.delivery_date, delivery_time_label, delivery_type_label
        ),
        String::new(),
        "*Itens:*".to_string(),
    ];

    for it in &items {
        lines.push(format!(
            "- {}x {}: R$ {}",
            it.quantity,
            it.item_name,
            fmt_brl(it.unit_price * it.quantity)
        ));
    }

    if order.delivery_fee > 0.0 {
        lines.push(format!(
            "- Taxa de entrega: R$ {}",
            fmt_brl(order.delivery_fee)
        ));
    }
    if order.discount > 0.0 {
        lines.push(format!("- Desconto: -R$ {}", fmt_brl(order.discount)));
    }
    lines.push(String::new());
    lines.push(format!("*Total:* R$ {}", fmt_brl(order.total_amount)));
    lines.push(format!("*Sinal pago:* R$ {}", fmt_brl(order.deposit_paid)));
    lines.push(format!("*Restante:* R$ {}", fmt_brl(remaining_amount)));
    if !order.theme_description.is_empty() {
        lines.push(format!("*Detalhes:* {}", order.theme_description));
    }

    HydratedOrder {
        order,
        items,
        remaining_amount,
        estimated_profit,
        whatsapp_summary: lines.join("\n"),
    }
}

fn hydrate_order(
    conn: &Connection,
    order: OrderRow,
    settings: &HashMap<String, String>,
) -> rusqlite::Result<HydratedOrder> {
    let mut stmt =
        conn.prepare_cached("SELECT * FROM order_items WHERE order_id = ?1 ORDER BY id ASC")?;
    let items = stmt
        .query_map(params![order.id], row_to_order_item)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(hydrate_order_with_items(order, items, settings))
}

struct ResolvedOrderItem {
    recipe_id: Option<i64>,
    item_name: String,
    quantity: f64,
    unit_price: f64,
    unit_cost: f64,
    notes: String,
}

fn resolve_order_items(
    conn: &Connection,
    raw_items: &[Value],
    settings: &HashMap<String, String>,
    team_id: i64,
) -> rusqlite::Result<(Vec<ResolvedOrderItem>, f64, f64)> {
    let mut recipe_stmt =
        conn.prepare_cached("SELECT * FROM recipes WHERE id = ?1 AND team_id = ?2")?;
    let mut recipe_items_stmt = conn.prepare_cached(
        "SELECT ri.id, ri.recipe_id, ri.ingredient_id, ri.quantity, ri.unit, ri.notes,
                i.name as ingredient_name, i.kind, i.purchase_unit, i.package_size, i.current_price
         FROM recipe_items ri
         JOIN ingredients i ON i.id = ri.ingredient_id
         WHERE ri.recipe_id = ?1",
    )?;

    let mut total_cost = 0.0;
    let mut subtotal = 0.0;
    let mut resolved = Vec::with_capacity(raw_items.len());

    for raw in raw_items {
        let qty = js_number_or(raw.get("quantity"), 1.0).max(0.01);
        let mut item_name = val_to_trimmed_string(raw.get("item_name"));
        let raw_unit_price = js_number_or(raw.get("unit_price"), 0.0);
        let raw_unit_cost = js_number_or(raw.get("unit_cost"), 0.0);
        let mut unit_price = raw_unit_price.max(0.0);
        let mut unit_cost = raw_unit_cost.max(0.0);
        let recipe_id = js_opt_id(raw.get("recipe_id"));

        if let Some(rid) = recipe_id {
            if let Some(recipe) = recipe_stmt
                .query_row(params![rid, team_id], row_to_recipe)
                .optional()?
            {
                let r_items: Vec<RecipeItemJoined> = recipe_items_stmt
                    .query_map(params![recipe.id], |row| {
                        Ok(RecipeItemJoined {
                            id: Some(row.get("id")?),
                            recipe_id: Some(row.get("recipe_id")?),
                            ingredient_id: row.get("ingredient_id")?,
                            quantity: row.get("quantity")?,
                            unit: row.get("unit")?,
                            notes: row.get::<_, Option<String>>("notes")?.unwrap_or_default(),
                            ingredient_name: row.get("ingredient_name")?,
                            kind: row.get("kind")?,
                            ingredient_category: None,
                            purchase_unit: row.get("purchase_unit")?,
                            package_size: row.get("package_size")?,
                            current_price: row.get("current_price")?,
                        })
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;

                let pricing_input = RecipePricingInput::from(&recipe);
                let calc = calculate_recipe_metrics(&pricing_input, &r_items, settings);
                if item_name.is_empty() {
                    item_name = recipe.name;
                }
                if !(raw_unit_price > 0.0) {
                    unit_price = calc.metrics.effective_price;
                }
                if !(raw_unit_cost > 0.0) {
                    unit_cost = calc.metrics.total_cost;
                }
            }
        }

        if item_name.is_empty() {
            continue;
        }

        subtotal += qty * unit_price;
        total_cost += qty * unit_cost;

        resolved.push(ResolvedOrderItem {
            recipe_id,
            item_name,
            quantity: qty,
            unit_price: round2(unit_price),
            unit_cost: round2(unit_cost),
            notes: val_to_trimmed_string(raw.get("notes")),
        });
    }

    Ok((resolved, round2(subtotal), round2(total_cost)))
}

#[derive(Deserialize)]
struct OrderQuery {
    #[serde(default)]
    status: String,
    #[serde(default)]
    date_from: String,
    #[serde(default)]
    date_to: String,
    #[serde(default)]
    search: String,
}

async fn list_orders(
    State(state): State<AppState>,
    auth: AuthUser,
    Query(query): Query<OrderQuery>,
) -> AppResult<Json<Value>> {
    let team_id = auth.team_id();
    let conn = state.db.get()?;
    let settings = get_settings_map(&conn, team_id)?;

    let mut stmt = conn.prepare_cached(
        "SELECT * FROM orders WHERE team_id = ?1 ORDER BY delivery_date ASC, delivery_time ASC, id DESC",
    )?;
    let orders = stmt
        .query_map(params![team_id], row_to_order)?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    // Batch-load all order_items for this team in one query
    let mut items_by_order: HashMap<i64, Vec<OrderItemRow>> = HashMap::new();
    {
        let mut oi_stmt = conn.prepare_cached(
            "SELECT oi.*
             FROM order_items oi
             JOIN orders o ON o.id = oi.order_id
             WHERE o.team_id = ?1
             ORDER BY oi.id ASC",
        )?;
        let rows = oi_stmt.query_map(params![team_id], row_to_order_item)?;
        for r in rows {
            let item = r?;
            items_by_order.entry(item.order_id).or_default().push(item);
        }
    }

    let search_lower = query.search.to_lowercase();
    let mut filtered = Vec::with_capacity(orders.len());
    for o in orders {
        if !query.status.is_empty() && o.status != query.status {
            continue;
        }
        if !query.date_from.is_empty() && o.delivery_date < query.date_from {
            continue;
        }
        if !query.date_to.is_empty() && o.delivery_date > query.date_to {
            continue;
        }
        if !search_lower.is_empty() {
            let matches = o.order_code.to_lowercase().contains(&search_lower)
                || o.customer_name.to_lowercase().contains(&search_lower)
                || o.customer_phone.to_lowercase().contains(&search_lower)
                || o.theme_description.to_lowercase().contains(&search_lower)
                || o.flavor_notes.to_lowercase().contains(&search_lower);
            if !matches {
                continue;
            }
        }
        let items = items_by_order.remove(&o.id).unwrap_or_default();
        filtered.push(hydrate_order_with_items(o, items, &settings));
    }

    Ok(Json(json!({ "orders": filtered })))
}

async fn get_order(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(id): Path<i64>,
) -> AppResult<Json<Value>> {
    let team_id = auth.team_id();
    let conn = state.db.get()?;
    let order = conn
        .query_row(
            "SELECT * FROM orders WHERE id = ?1 AND team_id = ?2",
            params![id, team_id],
            row_to_order,
        )
        .optional()?;
    let Some(order) = order else {
        return Err(AppError::not_found("Pedido não encontrado."));
    };
    let settings = get_settings_map(&conn, team_id)?;
    let hydrated = hydrate_order(&conn, order, &settings)?;
    Ok(Json(json!({ "order": hydrated })))
}

async fn create_order(
    State(state): State<AppState>,
    auth: AuthUser,
    JsonBody(body): JsonBody,
) -> AppResult<(StatusCode, Json<Value>)> {
    auth.authorize(&["admin", "confeiteira", "atendente"])?;
    let team_id = auth.team_id();

    let customer_name = val_to_trimmed_string(body.get("customer_name"));
    let customer_phone = val_to_trimmed_string(body.get("customer_phone"));
    let delivery_date = val_to_trimmed_string(body.get("delivery_date"));

    if customer_name.is_empty() || customer_phone.is_empty() || delivery_date.is_empty() {
        return Err(AppError::bad_request(
            "Nome do cliente, telefone e data de entrega são obrigatórios.",
        ));
    }

    let raw_items = body
        .get("items")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let delivery_type = if val_to_string(body.get("delivery_type")) == "entrega" {
        "entrega"
    } else {
        "retirada"
    };
    let delivery_fee = if delivery_type == "entrega" {
        js_number_or(body.get("delivery_fee"), 0.0).max(0.0)
    } else {
        0.0
    };
    let discount = js_number_or(body.get("discount"), 0.0).max(0.0);
    let deposit_paid = js_number_or(body.get("deposit_paid"), 0.0).max(0.0);

    let raw_status = val_to_string(body.get("status"));
    let status = if VALID_ORDER_STATUSES.contains(&raw_status.as_str()) {
        raw_status
    } else {
        "orcamento".to_string()
    };

    let customer_address = val_to_trimmed_string(body.get("customer_address"));
    let delivery_time = {
        let s = val_to_trimmed_string(body.get("delivery_time"));
        if s.is_empty() { "14:00".to_string() } else { s }
    };
    let payment_method = {
        let s = val_to_trimmed_string(body.get("payment_method"));
        if s.is_empty() { "Pix".to_string() } else { s }
    };
    let theme_description = val_to_trimmed_string(body.get("theme_description"));
    let flavor_notes = val_to_trimmed_string(body.get("flavor_notes"));
    let allergy_notes = val_to_trimmed_string(body.get("allergy_notes"));
    let general_notes = val_to_trimmed_string(body.get("general_notes"));
    let save_customer = body.get("save_customer") != Some(&Value::Bool(false));

    let (new_id, created) = {
        let mut conn = state.db.get()?;
        let settings = get_settings_map(&conn, team_id)?;
        let (resolved, subtotal, total_cost) =
            resolve_order_items(&conn, &raw_items, &settings, team_id)?;

        if resolved.is_empty() {
            return Err(AppError::bad_request(
                "Adicione pelo menos um item ao pedido.",
            ));
        }

        let total_amount = round2((subtotal + delivery_fee - discount).max(0.0));
        let raw_pay_status = val_to_string(body.get("payment_status"));
        let payment_status = if !raw_pay_status.is_empty() {
            if VALID_PAYMENT_STATUSES.contains(&raw_pay_status.as_str()) {
                raw_pay_status
            } else {
                "pendente".to_string()
            }
        } else if deposit_paid >= total_amount && total_amount > 0.0 {
            "pago".to_string()
        } else if deposit_paid > 0.0 {
            "sinal_pago".to_string()
        } else {
            "pendente".to_string()
        };

        let tx = conn.transaction()?;
        let mut customer_id = js_opt_id(body.get("customer_id"));
        if let Some(cid) = customer_id {
            let owned: Option<i64> = tx
                .query_row(
                    "SELECT id FROM customers WHERE id = ?1 AND team_id = ?2",
                    params![cid, team_id],
                    |r| r.get(0),
                )
                .optional()?;
            if owned.is_none() {
                customer_id = None;
            }
        }

        if customer_id.is_none() && save_customer {
            let existing_cust: Option<i64> = tx
                .query_row(
                    "SELECT id FROM customers WHERE phone = ?1 AND team_id = ?2 LIMIT 1",
                    params![&customer_phone, team_id],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(cid) = existing_cust {
                customer_id = Some(cid);
            } else {
                let whatsapp = normalize_whatsapp(&customer_phone, None);
                tx.execute(
                    "INSERT INTO customers (team_id, name, phone, whatsapp, address, created_by)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        team_id,
                        &customer_name,
                        &customer_phone,
                        &whatsapp,
                        &customer_address,
                        auth.0.id
                    ],
                )?;
                customer_id = Some(tx.last_insert_rowid());
            }
        }

        let order_code = generate_order_code(&tx, team_id)?;
        tx.execute(
            "INSERT INTO orders (
               team_id, order_code, customer_id, customer_name, customer_phone, customer_address,
               delivery_date, delivery_time, delivery_type, delivery_fee, discount,
               deposit_paid, payment_method, payment_status, status, theme_description,
               flavor_notes, allergy_notes, general_notes, total_cost, total_amount, created_by
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22)",
            params![
                team_id,
                &order_code,
                customer_id,
                &customer_name,
                &customer_phone,
                &customer_address,
                &delivery_date,
                &delivery_time,
                delivery_type,
                delivery_fee,
                discount,
                deposit_paid,
                &payment_method,
                &payment_status,
                &status,
                &theme_description,
                &flavor_notes,
                &allergy_notes,
                &general_notes,
                round2(total_cost),
                total_amount,
                auth.0.id
            ],
        )?;
        let order_id = tx.last_insert_rowid();

        {
            let mut insert_item = tx.prepare(
                "INSERT INTO order_items (order_id, recipe_id, item_name, quantity, unit_price, unit_cost, notes)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?;
            for item in &resolved {
                insert_item.execute(params![
                    order_id,
                    item.recipe_id,
                    &item.item_name,
                    item.quantity,
                    item.unit_price,
                    item.unit_cost,
                    &item.notes
                ])?;
            }
        }
        tx.commit()?;

        let row = conn.query_row(
            "SELECT * FROM orders WHERE id = ?1 AND team_id = ?2",
            params![order_id, team_id],
            row_to_order,
        )?;
        let hydrated = hydrate_order(&conn, row, &settings)?;
        (order_id, hydrated)
    };

    state
        .events
        .broadcast("orders", "created", json!({ "id": new_id }), Some(team_id));
    state
        .events
        .broadcast("customers", "synced", json!({}), Some(team_id));

    Ok((StatusCode::CREATED, Json(json!({ "order": created }))))
}

async fn update_order(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(id): Path<i64>,
    JsonBody(body): JsonBody,
) -> AppResult<Json<Value>> {
    auth.authorize(&["admin", "confeiteira", "atendente"])?;
    let team_id = auth.team_id();

    let updated = {
        let mut conn = state.db.get()?;
        let existing = conn
            .query_row(
                "SELECT * FROM orders WHERE id = ?1 AND team_id = ?2",
                params![id, team_id],
                row_to_order,
            )
            .optional()?;
        let Some(existing) = existing else {
            return Err(AppError::not_found("Pedido não encontrado."));
        };

        let settings = get_settings_map(&conn, team_id)?;

        let customer_name = if body.get("customer_name").is_some() {
            val_to_trimmed_string(body.get("customer_name"))
        } else {
            existing.customer_name.clone()
        };
        let customer_phone = if body.get("customer_phone").is_some() {
            val_to_trimmed_string(body.get("customer_phone"))
        } else {
            existing.customer_phone.clone()
        };
        let delivery_date = if body.get("delivery_date").is_some() {
            val_to_trimmed_string(body.get("delivery_date"))
        } else {
            existing.delivery_date.clone()
        };

        if customer_name.is_empty() || customer_phone.is_empty() || delivery_date.is_empty() {
            return Err(AppError::bad_request(
                "Nome do cliente, telefone e data de entrega são obrigatórios.",
            ));
        }

        let delivery_type = if body.get("delivery_type").is_some() {
            if val_to_string(body.get("delivery_type")) == "entrega" {
                "entrega".to_string()
            } else {
                "retirada".to_string()
            }
        } else {
            existing.delivery_type.clone()
        };
        let delivery_fee = if body.get("delivery_fee").is_some() {
            if delivery_type == "entrega" {
                js_number_or(body.get("delivery_fee"), 0.0).max(0.0)
            } else {
                0.0
            }
        } else {
            existing.delivery_fee
        };
        let discount = if body.get("discount").is_some() {
            js_number_or(body.get("discount"), 0.0).max(0.0)
        } else {
            existing.discount
        };
        let deposit_paid = if body.get("deposit_paid").is_some() {
            js_number_or(body.get("deposit_paid"), 0.0).max(0.0)
        } else {
            existing.deposit_paid
        };
        let status = {
            let raw = val_to_string(body.get("status"));
            if VALID_ORDER_STATUSES.contains(&raw.as_str()) {
                raw
            } else {
                existing.status.clone()
            }
        };

        let tx = conn.transaction()?;
        let mut total_cost = existing.total_cost;
        let subtotal: f64;

        if let Some(raw_items) = body.get("items").and_then(|v| v.as_array()) {
            let (resolved, parsed_sub, parsed_cost) =
                resolve_order_items(&tx, raw_items, &settings, team_id)?;
            if resolved.is_empty() {
                return Err(AppError::bad_request(
                    "O pedido precisa de pelo menos um item.",
                ));
            }
            subtotal = parsed_sub;
            total_cost = parsed_cost;

            tx.execute("DELETE FROM order_items WHERE order_id = ?1", params![id])?;
            let mut insert_item = tx.prepare(
                "INSERT INTO order_items (order_id, recipe_id, item_name, quantity, unit_price, unit_cost, notes)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?;
            for item in &resolved {
                insert_item.execute(params![
                    id,
                    item.recipe_id,
                    &item.item_name,
                    item.quantity,
                    item.unit_price,
                    item.unit_cost,
                    &item.notes
                ])?;
            }
        } else {
            let mut stmt = tx.prepare("SELECT quantity, unit_price FROM order_items WHERE order_id = ?1")?;
            let pairs = stmt
                .query_map(params![id], |r| {
                    Ok((r.get::<_, f64>(0)?, r.get::<_, f64>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            subtotal = pairs.into_iter().map(|(q, p)| q * p).sum();
        }

        let total_amount = round2((subtotal + delivery_fee - discount).max(0.0));
        let raw_pay_status = val_to_string(body.get("payment_status"));
        let payment_status = if !raw_pay_status.is_empty() {
            if VALID_PAYMENT_STATUSES.contains(&raw_pay_status.as_str()) {
                raw_pay_status
            } else {
                existing.payment_status.clone()
            }
        } else if deposit_paid >= total_amount && total_amount > 0.0 {
            "pago".to_string()
        } else if deposit_paid > 0.0 {
            "sinal_pago".to_string()
        } else {
            "pendente".to_string()
        };

        let customer_id = if body.get("customer_id").is_some() {
            js_opt_id(body.get("customer_id"))
        } else {
            existing.customer_id
        };
        let customer_address = if body.get("customer_address").is_some() {
            val_to_trimmed_string(body.get("customer_address"))
        } else {
            existing.customer_address
        };
        let delivery_time = if body.get("delivery_time").is_some() {
            val_to_trimmed_string(body.get("delivery_time"))
        } else {
            existing.delivery_time
        };
        let payment_method = if body.get("payment_method").is_some() {
            val_to_trimmed_string(body.get("payment_method"))
        } else {
            existing.payment_method
        };
        let theme_description = if body.get("theme_description").is_some() {
            val_to_trimmed_string(body.get("theme_description"))
        } else {
            existing.theme_description
        };
        let flavor_notes = if body.get("flavor_notes").is_some() {
            val_to_trimmed_string(body.get("flavor_notes"))
        } else {
            existing.flavor_notes
        };
        let allergy_notes = if body.get("allergy_notes").is_some() {
            val_to_trimmed_string(body.get("allergy_notes"))
        } else {
            existing.allergy_notes
        };
        let general_notes = if body.get("general_notes").is_some() {
            val_to_trimmed_string(body.get("general_notes"))
        } else {
            existing.general_notes
        };

        tx.execute(
            "UPDATE orders SET
               customer_id = ?1, customer_name = ?2, customer_phone = ?3, customer_address = ?4,
               delivery_date = ?5, delivery_time = ?6, delivery_type = ?7, delivery_fee = ?8,
               discount = ?9, deposit_paid = ?10, payment_method = ?11, payment_status = ?12,
               status = ?13, theme_description = ?14, flavor_notes = ?15, allergy_notes = ?16,
               general_notes = ?17, total_cost = ?18, total_amount = ?19,
               updated_at = datetime('now', 'localtime')
             WHERE id = ?20 AND team_id = ?21",
            params![
                customer_id,
                &customer_name,
                &customer_phone,
                &customer_address,
                &delivery_date,
                &delivery_time,
                &delivery_type,
                delivery_fee,
                discount,
                deposit_paid,
                &payment_method,
                &payment_status,
                &status,
                &theme_description,
                &flavor_notes,
                &allergy_notes,
                &general_notes,
                round2(total_cost),
                total_amount,
                id,
                team_id
            ],
        )?;
        tx.commit()?;

        let row = conn.query_row(
            "SELECT * FROM orders WHERE id = ?1 AND team_id = ?2",
            params![id, team_id],
            row_to_order,
        )?;
        hydrate_order(&conn, row, &settings)?
    };

    state
        .events
        .broadcast("orders", "updated", json!({ "id": id }), Some(team_id));
    Ok(Json(json!({ "order": updated })))
}

async fn patch_order_status(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(id): Path<i64>,
    JsonBody(body): JsonBody,
) -> AppResult<Json<Value>> {
    auth.authorize(&["admin", "confeiteira", "atendente"])?;
    let team_id = auth.team_id();

    let status = val_to_string(body.get("status"));
    if !VALID_ORDER_STATUSES.contains(&status.as_str()) {
        return Err(AppError::bad_request("Status inválido."));
    }
    let deduct_stock = js_truthy(body.get("deduct_stock"));

    let updated = {
        let mut conn = state.db.get()?;
        let exists: Option<i64> = conn
            .query_row(
                "SELECT id FROM orders WHERE id = ?1 AND team_id = ?2",
                params![id, team_id],
                |r| r.get(0),
            )
            .optional()?;
        if exists.is_none() {
            return Err(AppError::not_found("Pedido não encontrado."));
        }

        let tx = conn.transaction()?;
        tx.execute(
            "UPDATE orders SET status = ?1, updated_at = datetime('now', 'localtime') WHERE id = ?2 AND team_id = ?3",
            params![&status, id, team_id],
        )?;

        if deduct_stock {
            let order_items: Vec<(i64, f64)> = {
                let mut stmt = tx.prepare(
                    "SELECT recipe_id, quantity FROM order_items WHERE order_id = ?1 AND recipe_id IS NOT NULL",
                )?;
                let rows = stmt
                    .query_map(params![id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?)))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                rows
            };

            let mut ri_stmt = tx.prepare(
                "SELECT ri.ingredient_id, ri.quantity, ri.unit, i.purchase_unit
                 FROM recipe_items ri
                 JOIN ingredients i ON i.id = ri.ingredient_id
                 WHERE ri.recipe_id = ?1 AND i.team_id = ?2",
            )?;
            let mut update_stock = tx.prepare(
                "UPDATE ingredients SET stock_quantity = MAX(0, stock_quantity - ?1), updated_at = datetime('now', 'localtime')
                 WHERE id = ?2 AND team_id = ?3",
            )?;

            for (recipe_id, order_qty) in order_items {
                let r_items = ri_stmt
                    .query_map(params![recipe_id, team_id], |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, f64>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                        ))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;

                for (ing_id, ri_qty, ri_unit, purchase_unit) in r_items {
                    let qty_in_purchase = convert_quantity(ri_qty * order_qty, &ri_unit, &purchase_unit);
                    update_stock.execute(params![qty_in_purchase, ing_id, team_id])?;
                }
            }
        }
        tx.commit()?;

        let settings = get_settings_map(&conn, team_id)?;
        let row = conn.query_row(
            "SELECT * FROM orders WHERE id = ?1 AND team_id = ?2",
            params![id, team_id],
            row_to_order,
        )?;
        hydrate_order(&conn, row, &settings)?
    };

    state.events.broadcast(
        "orders",
        "status_changed",
        json!({ "id": id, "status": status }),
        Some(team_id),
    );
    if deduct_stock {
        state.events.broadcast(
            "ingredients",
            "stock_deducted",
            json!({ "order_id": id }),
            Some(team_id),
        );
    }

    Ok(Json(json!({ "order": updated })))
}

async fn delete_order(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(id): Path<i64>,
) -> AppResult<Json<Value>> {
    auth.authorize(&["admin", "confeiteira"])?;
    let team_id = auth.team_id();

    let changes = {
        let conn = state.db.get()?;
        conn.execute(
            "DELETE FROM orders WHERE id = ?1 AND team_id = ?2",
            params![id, team_id],
        )?
    };
    if changes == 0 {
        return Err(AppError::not_found("Pedido não encontrado."));
    }

    state
        .events
        .broadcast("orders", "deleted", json!({ "id": id }), Some(team_id));
    Ok(Json(json!({ "ok": true })))
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(list_orders).post(create_order))
        .route("/{id}/status", patch(patch_order_status))
        .route(
            "/{id}",
            get(get_order).put(update_order).delete(delete_order),
        )
}
