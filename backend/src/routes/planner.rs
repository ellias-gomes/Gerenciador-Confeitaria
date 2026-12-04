use std::collections::HashMap;

use axum::{
    extract::{Path, State},
    http::StatusCode,
    routing::{delete, get, post},
    Json, Router,
};
use chrono::Local;
use rusqlite::{params, params_from_iter, OptionalExtension};
use serde::Serialize;
use serde_json::{json, Value};

use crate::config::database::{get_settings_map, row_to_recipe, row_to_simulation};
use crate::error::{AppError, AppResult};
use crate::middleware::auth::AuthUser;
use crate::models::{
    fmt_brl, js_number_or, js_opt_id, parse_nullable_f64_create, val_to_trimmed_string,
    SimulationRow,
};
use crate::routes::JsonBody;
use crate::services::pricing::{round2, round4};
use crate::services::units::convert_quantity;
use crate::AppState;

fn setting_f64(settings: &HashMap<String, String>, key: &str, default: f64) -> f64 {
    settings
        .get(key)
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(default)
}

#[derive(Serialize)]
struct PlannedRecipeSummary {
    recipe_id: i64,
    name: String,
    batches: f64,
    yield_total: f64,
    yield_unit: String,
}

#[derive(Serialize)]
struct ShoppingItem {
    ingredient_id: i64,
    name: String,
    kind: String,
    category: String,
    purchase_unit: String,
    package_size: f64,
    current_price: f64,
    stock_quantity: f64,
    supplier: String,
    needed_qty: f64,
    stock_used: f64,
    missing_qty: f64,
    packages_to_buy: i64,
    full_value: f64,
    proportional_buy_cost: f64,
    full_packages_buy_cost: f64,
}

#[derive(Serialize)]
struct PlannerService {
    name: String,
    cost: f64,
}

#[derive(Serialize)]
struct SimulationWithPayload {
    #[serde(flatten)]
    row: SimulationRow,
    payload: Value,
}

async fn calculate_plan(
    State(state): State<AppState>,
    auth: AuthUser,
    JsonBody(body): JsonBody,
) -> AppResult<Json<Value>> {
    let team_id = auth.team_id();
    let conn = state.db.get()?;
    let settings = get_settings_map(&conn, team_id)?;

    let consider_stock = body.get("consider_stock") != Some(&Value::Bool(false));
    let indirect_pct = parse_nullable_f64_create(&body, "indirect_cost_pct")
        .unwrap_or_else(|| setting_f64(&settings, "default_indirect_cost_pct", 10.0));
    let labor_hour_rate = setting_f64(&settings, "labor_hour_rate", 22.0);
    let target_margin_pct = parse_nullable_f64_create(&body, "target_margin_pct")
        .unwrap_or_else(|| setting_f64(&settings, "default_profit_margin_pct", 40.0));

    // Ordered list of (recipe_id, batches) to preserve insertion order like JS Map
    let mut recipe_batches: Vec<(i64, f64)> = Vec::new();
    let mut recipe_batch_idx: HashMap<i64, usize> = HashMap::new();
    let mut add_batch = |r_id: i64, qty: f64| {
        if r_id > 0 && qty > 0.0 {
            if let Some(&idx) = recipe_batch_idx.get(&r_id) {
                recipe_batches[idx].1 += qty;
            } else {
                let idx = recipe_batches.len();
                recipe_batch_idx.insert(r_id, idx);
                recipe_batches.push((r_id, qty));
            }
        }
    };

    if let Some(arr) = body.get("recipes").and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(r_id) = js_opt_id(item.get("recipe_id")) {
                let batches = js_number_or(item.get("batches"), 0.0);
                add_batch(r_id, batches);
            }
        }
    }

    let order_ids: Vec<i64> = body
        .get("order_ids")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(|v| js_opt_id(Some(v))).collect())
        .unwrap_or_default();

    if !order_ids.is_empty() {
        let placeholders: Vec<String> = (1..=order_ids.len()).map(|i| format!("?{i}")).collect();
        let team_param_idx = order_ids.len() + 1;
        let sql = format!(
            "SELECT oi.recipe_id, oi.quantity
             FROM order_items oi
             JOIN orders o ON o.id = oi.order_id
             WHERE oi.order_id IN ({}) AND o.team_id = ?{} AND oi.recipe_id IS NOT NULL",
            placeholders.join(","),
            team_param_idx
        );

        let mut bind_vals: Vec<i64> = order_ids.clone();
        bind_vals.push(team_id);

        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(params_from_iter(bind_vals.iter()), |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        for (r_id, qty) in rows {
            add_batch(r_id, qty);
        }
    }

    struct AggIngredient {
        ingredient_id: i64,
        name: String,
        kind: String,
        category: String,
        purchase_unit: String,
        package_size: f64,
        current_price: f64,
        stock_quantity: f64,
        supplier: String,
        needed_qty: f64,
    }

    let mut recipe_stmt =
        conn.prepare_cached("SELECT * FROM recipes WHERE id = ?1 AND team_id = ?2")?;
    let mut recipe_items_stmt = conn.prepare_cached(
        "SELECT ri.ingredient_id, ri.quantity, ri.unit,
                i.name, i.kind, i.category, i.purchase_unit, i.package_size,
                i.current_price, i.stock_quantity, i.supplier
         FROM recipe_items ri
         JOIN ingredients i ON i.id = ri.ingredient_id
         WHERE ri.recipe_id = ?1",
    )?;

    let mut aggregated: Vec<AggIngredient> = Vec::new();
    let mut agg_idx: HashMap<i64, usize> = HashMap::new();
    let mut planned_recipes_summary = Vec::new();
    let mut total_prep_minutes = 0.0;
    let mut total_recipe_extra_costs = 0.0;

    for (recipe_id, batches) in recipe_batches {
        let Some(recipe) = recipe_stmt
            .query_row(params![recipe_id, team_id], row_to_recipe)
            .optional()?
        else {
            continue;
        };

        total_prep_minutes += (recipe.prep_time_minutes as f64) * batches;
        total_recipe_extra_costs += recipe.extra_cost * batches;

        let yield_qty = if recipe.yield_quantity > 0.0 {
            recipe.yield_quantity
        } else {
            1.0
        };
        planned_recipes_summary.push(PlannedRecipeSummary {
            recipe_id: recipe.id,
            name: recipe.name,
            batches: round2(batches),
            yield_total: round2(yield_qty * batches),
            yield_unit: recipe.yield_unit,
        });

        let items = recipe_items_stmt
            .query_map(params![recipe_id], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, f64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, f64>(7)?,
                    r.get::<_, f64>(8)?,
                    r.get::<_, f64>(9)?,
                    r.get::<_, Option<String>>(10)?.unwrap_or_default(),
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        for (
            ing_id,
            ri_qty,
            ri_unit,
            name,
            kind,
            category,
            purchase_unit,
            package_size,
            current_price,
            stock_quantity,
            supplier,
        ) in items
        {
            let needed = convert_quantity(ri_qty * batches, &ri_unit, &purchase_unit);
            if let Some(&idx) = agg_idx.get(&ing_id) {
                aggregated[idx].needed_qty += needed;
            } else {
                let idx = aggregated.len();
                agg_idx.insert(ing_id, idx);
                aggregated.push(AggIngredient {
                    ingredient_id: ing_id,
                    name,
                    kind,
                    category,
                    purchase_unit,
                    package_size: if package_size > 0.0 { package_size } else { 1.0 },
                    current_price,
                    stock_quantity,
                    supplier,
                    needed_qty: needed,
                });
            }
        }
    }

    let mut total_ingredients_full_value = 0.0;
    let mut total_to_buy_cost = 0.0;
    let mut total_packages_cost = 0.0;

    let mut shopping_list: Vec<ShoppingItem> = aggregated
        .into_iter()
        .map(|entry| {
            let unit_price = entry.current_price / entry.package_size;
            let full_value = entry.needed_qty * unit_price;
            total_ingredients_full_value += full_value;

            let stock_used = if consider_stock {
                entry.stock_quantity.min(entry.needed_qty)
            } else {
                0.0
            };
            let missing_qty = (entry.needed_qty - stock_used).max(0.0);
            let packages_to_buy = if missing_qty > 0.0 {
                (missing_qty / entry.package_size).ceil() as i64
            } else {
                0
            };
            let proportional_buy_cost = missing_qty * unit_price;
            let full_packages_buy_cost = (packages_to_buy as f64) * entry.current_price;

            total_to_buy_cost += proportional_buy_cost;
            total_packages_cost += full_packages_buy_cost;

            ShoppingItem {
                ingredient_id: entry.ingredient_id,
                name: entry.name,
                kind: entry.kind,
                category: entry.category,
                purchase_unit: entry.purchase_unit,
                package_size: entry.package_size,
                current_price: entry.current_price,
                stock_quantity: entry.stock_quantity,
                supplier: entry.supplier,
                needed_qty: round4(entry.needed_qty),
                stock_used: round4(stock_used),
                missing_qty: round4(missing_qty),
                packages_to_buy,
                full_value: round2(full_value),
                proportional_buy_cost: round2(proportional_buy_cost),
                full_packages_buy_cost: round2(full_packages_buy_cost),
            }
        })
        .collect();

    shopping_list.sort_by(|a, b| {
        b.missing_qty
            .total_cmp(&a.missing_qty)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });

    let services: Vec<PlannerService> = body
        .get("services")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|s| {
                    let name = val_to_trimmed_string(s.get("name"));
                    let cost = js_number_or(s.get("cost"), 0.0).max(0.0);
                    if !name.is_empty() && cost >= 0.0 {
                        Some(PlannerService { name, cost })
                    } else {
                        None
                    }
                })
                .collect()
        })
        .unwrap_or_default();

    let total_services_cost: f64 = services.iter().map(|s| s.cost).sum();
    let indirect_cost = total_ingredients_full_value * (indirect_pct / 100.0);
    let labor_cost = (total_prep_minutes / 60.0) * labor_hour_rate;

    let total_production_cost = total_ingredients_full_value
        + indirect_cost
        + labor_cost
        + total_recipe_extra_costs
        + total_services_cost;
    let total_out_of_pocket_spend = total_packages_cost + total_services_cost;
    let denominator = (1.0 - target_margin_pct / 100.0).max(0.1);
    let suggested_quote_price = total_production_cost / denominator;

    let mut whatsapp_lines: Vec<String> = Vec::new();
    whatsapp_lines.push("*Lista de Compras & Gastos - Confeitaria*".to_string());
    if !planned_recipes_summary.is_empty() {
        let joined = planned_recipes_summary
            .iter()
            .map(|r| format!("{}x {}", r.batches, r.name))
            .collect::<Vec<_>>()
            .join(", ");
        whatsapp_lines.push(format!("Produção: {joined}"));
    }
    whatsapp_lines.push("*Itens para comprar:*".to_string());
    for i in shopping_list.iter().filter(|i| i.missing_qty > 0.0) {
        whatsapp_lines.push(format!(
            "- {}: faltam {} {} ({} emb. ≈ R$ {})",
            i.name,
            i.missing_qty,
            i.purchase_unit,
            i.packages_to_buy,
            fmt_brl(i.full_packages_buy_cost)
        ));
    }
    if !services.is_empty() {
        whatsapp_lines.push("*Serviços e Extras:*".to_string());
        for s in &services {
            whatsapp_lines.push(format!("- {}: R$ {}", s.name, fmt_brl(s.cost)));
        }
    }
    whatsapp_lines.push(format!(
        "*Desembolso estimado (compras + serviços):* R$ {}",
        fmt_brl(total_out_of_pocket_spend)
    ));
    whatsapp_lines.push(format!(
        "*Custo total da produção:* R$ {}",
        fmt_brl(total_production_cost)
    ));

    Ok(Json(json!({
        "planned_recipes": planned_recipes_summary,
        "services": services,
        "shopping_list": shopping_list,
        "summary": {
            "total_prep_minutes": total_prep_minutes.round() as i64,
            "total_ingredients_full_value": round2(total_ingredients_full_value),
            "total_to_buy_proportional": round2(total_to_buy_cost),
            "total_packages_to_buy_cost": round2(total_packages_cost),
            "indirect_cost": round2(indirect_cost),
            "labor_cost": round2(labor_cost),
            "recipe_extra_costs": round2(total_recipe_extra_costs),
            "total_services_cost": round2(total_services_cost),
            "total_out_of_pocket_spend": round2(total_out_of_pocket_spend),
            "total_production_cost": round2(total_production_cost),
            "suggested_quote_price": round2(suggested_quote_price),
        },
        "whatsapp_shopping_text": whatsapp_lines.join("\n"),
    })))
}

async fn list_simulations(
    State(state): State<AppState>,
    auth: AuthUser,
) -> AppResult<Json<Value>> {
    let team_id = auth.team_id();
    let conn = state.db.get()?;
    let mut stmt = conn.prepare_cached(
        "SELECT * FROM simulations WHERE team_id = ?1 ORDER BY id DESC LIMIT 30",
    )?;
    let rows = stmt
        .query_map(params![team_id], row_to_simulation)?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let simulations: Vec<SimulationWithPayload> = rows
        .into_iter()
        .map(|row| {
            let payload: Value =
                serde_json::from_str(&row.payload_json).unwrap_or_else(|_| json!({}));
            SimulationWithPayload { row, payload }
        })
        .collect();

    Ok(Json(json!({ "simulations": simulations })))
}

async fn create_simulation(
    State(state): State<AppState>,
    auth: AuthUser,
    JsonBody(body): JsonBody,
) -> AppResult<(StatusCode, Json<Value>)> {
    auth.authorize(&["admin", "confeiteira", "atendente"])?;
    let team_id = auth.team_id();

    let title = {
        let s = val_to_trimmed_string(body.get("title"));
        if s.is_empty() {
            format!("Planejamento {}", Local::now().format("%d/%m/%Y"))
        } else {
            s
        }
    };
    let payload = body.get("payload").cloned().unwrap_or_else(|| json!({}));
    let payload_json = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string());
    let total_ingredients_cost = js_number_or(body.get("total_ingredients_cost"), 0.0);
    let total_services_cost = js_number_or(body.get("total_services_cost"), 0.0);
    let total_estimated_spend = js_number_or(body.get("total_estimated_spend"), 0.0);

    let created = {
        let conn = state.db.get()?;
        conn.execute(
            "INSERT INTO simulations (team_id, title, payload_json, total_ingredients_cost, total_services_cost, total_estimated_spend, created_by)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                team_id,
                &title,
                &payload_json,
                total_ingredients_cost,
                total_services_cost,
                total_estimated_spend,
                auth.0.id
            ],
        )?;
        let id = conn.last_insert_rowid();
        conn.query_row(
            "SELECT * FROM simulations WHERE id = ?1 AND team_id = ?2",
            params![id, team_id],
            row_to_simulation,
        )?
    };

    state.events.broadcast(
        "planner",
        "created",
        json!({ "id": created.id }),
        Some(team_id),
    );
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "simulation": SimulationWithPayload {
                row: created,
                payload,
            }
        })),
    ))
}

async fn delete_simulation(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(id): Path<i64>,
) -> AppResult<Json<Value>> {
    auth.authorize(&["admin", "confeiteira"])?;
    let team_id = auth.team_id();

    let changes = {
        let conn = state.db.get()?;
        conn.execute(
            "DELETE FROM simulations WHERE id = ?1 AND team_id = ?2",
            params![id, team_id],
        )?
    };
    if changes == 0 {
        return Err(AppError::not_found("Simulação não encontrada."));
    }

    state
        .events
        .broadcast("planner", "deleted", json!({ "id": id }), Some(team_id));
    Ok(Json(json!({ "ok": true })))
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/calculate", post(calculate_plan))
        .route("/simulations", get(list_simulations).post(create_simulation))
        .route("/simulations/{id}", delete(delete_simulation))
}
