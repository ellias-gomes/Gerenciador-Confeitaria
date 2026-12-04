use std::collections::HashMap;

use axum::{extract::State, routing::get, Json, Router};
use chrono::{Duration, Utc};
use rusqlite::params;
use serde_json::{json, Value};

use crate::config::database::{
    get_settings_map, row_to_ingredient, row_to_order, row_to_price_history, row_to_recipe,
};
use crate::error::AppResult;
use crate::middleware::auth::AuthUser;
use crate::models::{PriceHistoryRow, RecipeItemJoined};
use crate::services::pricing::{
    analyze_ingredient_trend, calculate_recipe_metrics, round2, RecipePricingInput,
};
use crate::AppState;

async fn get_dashboard(
    State(state): State<AppState>,
    auth: AuthUser,
) -> AppResult<Json<Value>> {
    let team_id = auth.team_id();
    let conn = state.db.get()?;
    let settings = get_settings_map(&conn, team_id)?;

    let now = Utc::now();
    let today = now.format("%Y-%m-%d").to_string();
    let next_week = (now + Duration::days(7)).format("%Y-%m-%d").to_string();
    let current_month_prefix = &today[..7];

    let active_orders = {
        let mut stmt = conn.prepare_cached(
            "SELECT * FROM orders
             WHERE team_id = ?1 AND status NOT IN ('entregue', 'cancelado')
             ORDER BY delivery_date ASC, delivery_time ASC",
        )?;
        let rows = stmt
            .query_map(params![team_id], row_to_order)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };

    let (month_revenue_raw, month_cost_raw): (f64, f64) = conn.query_row(
        "SELECT COALESCE(SUM(total_amount), 0), COALESCE(SUM(total_cost), 0)
         FROM orders
         WHERE team_id = ?1 AND status != 'cancelado' AND substr(delivery_date, 1, 7) = ?2",
        params![team_id, current_month_prefix],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;

    let month_revenue = round2(month_revenue_raw);
    let month_cost = round2(month_cost_raw);
    let month_profit = round2(month_revenue - month_cost);
    let pending_to_receive = round2(
        active_orders
            .iter()
            .map(|o| (o.total_amount - o.deposit_paid).max(0.0))
            .sum(),
    );

    let upcoming_week_count = active_orders
        .iter()
        .filter(|o| o.delivery_date >= today && o.delivery_date <= next_week)
        .count();

    let ingredients = {
        let mut stmt = conn.prepare_cached(
            "SELECT * FROM ingredients WHERE team_id = ?1 ORDER BY name COLLATE NOCASE ASC",
        )?;
        let rows = stmt
            .query_map(params![team_id], row_to_ingredient)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };

    // Batch-load all price histories for this team
    let mut hist_map: HashMap<i64, Vec<PriceHistoryRow>> = HashMap::new();
    {
        let mut stmt = conn.prepare_cached(
            "SELECT h.*
             FROM ingredient_price_history h
             JOIN ingredients i ON i.id = h.ingredient_id
             WHERE i.team_id = ?1
             ORDER BY h.recorded_at ASC, h.id ASC",
        )?;
        let rows = stmt.query_map(params![team_id], row_to_price_history)?;
        for r in rows {
            let row = r?;
            hist_map.entry(row.ingredient_id).or_default().push(row);
        }
    }

    let mut low_stock_alerts = Vec::new();
    let mut rising_price_alerts = Vec::new();

    for ing in &ingredients {
        if ing.stock_quantity <= ing.min_stock {
            low_stock_alerts.push(json!({
                "id": ing.id,
                "name": ing.name,
                "stock_quantity": ing.stock_quantity,
                "min_stock": ing.min_stock,
                "purchase_unit": ing.purchase_unit,
            }));
        }

        let hist = hist_map.get(&ing.id).map(Vec::as_slice).unwrap_or(&[]);
        let analysis = analyze_ingredient_trend(hist, ing);
        if analysis.trend == "subindo" {
            rising_price_alerts.push(json!({
                "id": ing.id,
                "name": ing.name,
                "current_price": analysis.current_price,
                "variation_last_pct": analysis.variation_last_pct,
                "variation_overall_pct": analysis.variation_overall_pct,
                "supplier": ing.supplier,
            }));
        }
    }

    let recipes = {
        let mut stmt =
            conn.prepare_cached("SELECT * FROM recipes WHERE team_id = ?1 AND active = 1")?;
        let rows = stmt
            .query_map(params![team_id], row_to_recipe)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };

    // Batch-load recipe items for all active recipes in this team
    let mut items_by_recipe: HashMap<i64, Vec<RecipeItemJoined>> = HashMap::new();
    {
        let mut stmt = conn.prepare_cached(
            "SELECT ri.id, ri.recipe_id, ri.ingredient_id, ri.quantity, ri.unit, ri.notes,
                    i.name as ingredient_name, i.kind, i.purchase_unit, i.package_size, i.current_price
             FROM recipe_items ri
             JOIN ingredients i ON i.id = ri.ingredient_id
             JOIN recipes r ON r.id = ri.recipe_id
             WHERE r.team_id = ?1 AND r.active = 1",
        )?;
        let rows = stmt.query_map(params![team_id], |row| {
            let rid: i64 = row.get("recipe_id")?;
            Ok((
                rid,
                RecipeItemJoined {
                    id: Some(row.get("id")?),
                    recipe_id: Some(rid),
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
                },
            ))
        })?;
        for r in rows {
            let (rid, item) = r?;
            items_by_recipe.entry(rid).or_default().push(item);
        }
    }

    let mut low_margin_recipes = Vec::new();
    for r in &recipes {
        let items = items_by_recipe.get(&r.id).map(Vec::as_slice).unwrap_or(&[]);
        let pricing_input = RecipePricingInput::from(r);
        let calc = calculate_recipe_metrics(&pricing_input, items, &settings);
        if calc.metrics.actual_margin_pct < calc.metrics.target_margin_pct - 3.0 {
            low_margin_recipes.push(json!({
                "id": r.id,
                "name": r.name,
                "actual_margin_pct": calc.metrics.actual_margin_pct,
                "target_margin_pct": calc.metrics.target_margin_pct,
                "effective_price": calc.metrics.effective_price,
                "suggested_price": calc.metrics.suggested_price,
            }));
        }
    }

    let customers_count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM customers WHERE team_id = ?1",
        params![team_id],
        |r| r.get(0),
    )?;

    let upcoming_orders: Vec<_> = active_orders.iter().take(8).collect();

    Ok(Json(json!({
        "kpis": {
            "active_orders_count": active_orders.len(),
            "upcoming_week_count": upcoming_week_count,
            "month_revenue": month_revenue,
            "month_profit": month_profit,
            "pending_to_receive": pending_to_receive,
            "recipes_count": recipes.len(),
            "ingredients_count": ingredients.len(),
            "customers_count": customers_count,
            "connected_clients": state.events.get_connected_count(Some(team_id)),
        },
        "upcoming_orders": upcoming_orders,
        "alerts": {
            "low_stock": low_stock_alerts,
            "rising_prices": rising_price_alerts,
            "low_margin_recipes": low_margin_recipes,
        },
        "settings": settings,
    })))
}

pub fn router() -> Router<AppState> {
    Router::new().route("/", get(get_dashboard))
}
