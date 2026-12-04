use std::collections::HashMap;

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{get, post},
    Json, Router,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::config::database::{get_settings_map, row_to_ingredient, row_to_recipe};
use crate::error::{AppError, AppResult};
use crate::middleware::auth::AuthUser;
use crate::models::{
    js_number_or, js_opt_id, js_positive_or, js_truthy, parse_nullable_f64_create,
    parse_nullable_f64_update, val_to_string, val_to_trimmed_string, RecipeItemJoined, RecipeRow,
};
use crate::routes::JsonBody;
use crate::services::pricing::{
    calculate_recipe_metrics, CalculatedRecipeItem, RecipeMetrics, RecipePricingInput,
};
use crate::services::units::normalize_unit;
use crate::AppState;

#[derive(Serialize)]
struct HydratedRecipe {
    #[serde(flatten)]
    recipe: RecipeRow,
    items: Vec<CalculatedRecipeItem>,
    metrics: RecipeMetrics,
}

fn load_recipe_items(conn: &Connection, recipe_id: i64) -> rusqlite::Result<Vec<RecipeItemJoined>> {
    let mut stmt = conn.prepare_cached(
        "SELECT ri.id, ri.recipe_id, ri.ingredient_id, ri.quantity, ri.unit, ri.notes,
                i.name as ingredient_name, i.kind, i.category as ingredient_category,
                i.purchase_unit, i.package_size, i.current_price
         FROM recipe_items ri
         JOIN ingredients i ON i.id = ri.ingredient_id
         WHERE ri.recipe_id = ?1
         ORDER BY i.kind ASC, ri.id ASC",
    )?;
    let rows = stmt
        .query_map(params![recipe_id], |row| {
            Ok(RecipeItemJoined {
                id: Some(row.get("id")?),
                recipe_id: Some(row.get("recipe_id")?),
                ingredient_id: row.get("ingredient_id")?,
                quantity: row.get("quantity")?,
                unit: row.get("unit")?,
                notes: row.get::<_, Option<String>>("notes")?.unwrap_or_default(),
                ingredient_name: row.get("ingredient_name")?,
                kind: row.get("kind")?,
                ingredient_category: Some(row.get("ingredient_category")?),
                purchase_unit: row.get("purchase_unit")?,
                package_size: row.get("package_size")?,
                current_price: row.get("current_price")?,
            })
        })?
        .collect();
    rows
}

fn hydrate_recipe_with_items(
    recipe: RecipeRow,
    items: &[RecipeItemJoined],
    settings: &HashMap<String, String>,
) -> HydratedRecipe {
    let pricing_input = RecipePricingInput::from(&recipe);
    let calculated = calculate_recipe_metrics(&pricing_input, items, settings);
    HydratedRecipe {
        recipe,
        items: calculated.items,
        metrics: calculated.metrics,
    }
}

fn hydrate_recipe(
    conn: &Connection,
    recipe: RecipeRow,
    settings: &HashMap<String, String>,
) -> rusqlite::Result<HydratedRecipe> {
    let items = load_recipe_items(conn, recipe.id)?;
    Ok(hydrate_recipe_with_items(recipe, &items, settings))
}

#[derive(Deserialize)]
struct RecipeQuery {
    #[serde(default)]
    search: String,
    #[serde(default)]
    category: String,
}

async fn list_recipes(
    State(state): State<AppState>,
    auth: AuthUser,
    Query(query): Query<RecipeQuery>,
) -> AppResult<Json<Value>> {
    let team_id = auth.team_id();
    let conn = state.db.get()?;
    let settings = get_settings_map(&conn, team_id)?;

    let mut r_stmt = conn.prepare_cached(
        "SELECT * FROM recipes WHERE team_id = ?1 ORDER BY name COLLATE NOCASE ASC",
    )?;
    let recipes = r_stmt
        .query_map(params![team_id], row_to_recipe)?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    // Batch-load all recipe items for this team in one query
    let mut items_by_recipe: HashMap<i64, Vec<RecipeItemJoined>> = HashMap::new();
    {
        let mut i_stmt = conn.prepare_cached(
            "SELECT ri.id, ri.recipe_id, ri.ingredient_id, ri.quantity, ri.unit, ri.notes,
                    i.name as ingredient_name, i.kind, i.category as ingredient_category,
                    i.purchase_unit, i.package_size, i.current_price
             FROM recipe_items ri
             JOIN ingredients i ON i.id = ri.ingredient_id
             JOIN recipes r ON r.id = ri.recipe_id
             WHERE r.team_id = ?1
             ORDER BY i.kind ASC, ri.id ASC",
        )?;
        let rows = i_stmt.query_map(params![team_id], |row| {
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
                    ingredient_category: Some(row.get("ingredient_category")?),
                    purchase_unit: row.get("purchase_unit")?,
                    package_size: row.get("package_size")?,
                    current_price: row.get("current_price")?,
                },
            ))
        })?;
        for row in rows {
            let (rid, item) = row?;
            items_by_recipe.entry(rid).or_default().push(item);
        }
    }

    let search_lower = query.search.to_lowercase();
    let mut hydrated = Vec::with_capacity(recipes.len());
    for r in recipes {
        if !query.category.is_empty() && r.category != query.category {
            continue;
        }
        if !search_lower.is_empty() {
            let matches = r.name.to_lowercase().contains(&search_lower)
                || r.description.to_lowercase().contains(&search_lower)
                || r.category.to_lowercase().contains(&search_lower);
            if !matches {
                continue;
            }
        }
        let items = items_by_recipe.get(&r.id).map(Vec::as_slice).unwrap_or(&[]);
        hydrated.push(hydrate_recipe_with_items(r, items, &settings));
    }

    Ok(Json(json!({ "recipes": hydrated, "settings": settings })))
}

async fn get_recipe(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(id): Path<i64>,
) -> AppResult<Json<Value>> {
    let team_id = auth.team_id();
    let conn = state.db.get()?;
    let recipe = conn
        .query_row(
            "SELECT * FROM recipes WHERE id = ?1 AND team_id = ?2",
            params![id, team_id],
            row_to_recipe,
        )
        .optional()?;
    let Some(recipe) = recipe else {
        return Err(AppError::not_found("Receita não encontrada."));
    };
    let settings = get_settings_map(&conn, team_id)?;
    let hydrated = hydrate_recipe(&conn, recipe, &settings)?;
    Ok(Json(json!({ "recipe": hydrated })))
}

async fn preview_recipe(
    State(state): State<AppState>,
    auth: AuthUser,
    JsonBody(body): JsonBody,
) -> AppResult<Json<Value>> {
    let team_id = auth.team_id();
    let conn = state.db.get()?;
    let settings = get_settings_map(&conn, team_id)?;

    let raw_items = body
        .get("items")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let mut ing_stmt =
        conn.prepare_cached("SELECT * FROM ingredients WHERE id = ?1 AND team_id = ?2")?;
    let mut resolved_items = Vec::with_capacity(raw_items.len());

    for item in &raw_items {
        let Some(ing_id) = js_opt_id(item.get("ingredient_id")) else {
            continue;
        };
        let ing = ing_stmt
            .query_row(params![ing_id, team_id], row_to_ingredient)
            .optional()?;
        let Some(ing) = ing else {
            continue;
        };
        let qty = js_number_or(item.get("quantity"), 0.0).max(0.0);
        let raw_unit = val_to_string(item.get("unit"));
        let unit = normalize_unit(if raw_unit.is_empty() {
            &ing.purchase_unit
        } else {
            &raw_unit
        });
        resolved_items.push(RecipeItemJoined {
            id: None,
            recipe_id: None,
            ingredient_id: ing.id,
            quantity: qty,
            unit,
            notes: val_to_string(item.get("notes")),
            ingredient_name: ing.name,
            kind: ing.kind,
            ingredient_category: None,
            purchase_unit: ing.purchase_unit,
            package_size: ing.package_size,
            current_price: ing.current_price,
        });
    }

    let pricing_input = RecipePricingInput::from(&body);
    let calculated = calculate_recipe_metrics(&pricing_input, &resolved_items, &settings);
    Ok(Json(json!(calculated)))
}

async fn create_recipe(
    State(state): State<AppState>,
    auth: AuthUser,
    JsonBody(body): JsonBody,
) -> AppResult<(StatusCode, Json<Value>)> {
    auth.authorize(&["admin", "confeiteira"])?;
    let team_id = auth.team_id();

    let name = val_to_trimmed_string(body.get("name"));
    if name.is_empty() {
        return Err(AppError::bad_request("O nome da receita é obrigatório."));
    }

    let category = {
        let s = val_to_trimmed_string(body.get("category"));
        if s.is_empty() { "Bolo".to_string() } else { s }
    };
    let description = val_to_trimmed_string(body.get("description"));
    let yield_quantity = js_number_or(body.get("yield_quantity"), 1.0).max(1.0);
    let yield_unit = {
        let s = val_to_trimmed_string(body.get("yield_unit"));
        if s.is_empty() { "un".to_string() } else { s }
    };
    let prep_time_minutes = js_number_or(body.get("prep_time_minutes"), 0.0).max(0.0) as i64;
    let instructions = val_to_trimmed_string(body.get("instructions"));
    let pricing_mode = if val_to_string(body.get("pricing_mode")) == "markup" {
        "markup"
    } else {
        "margin"
    };
    let target_margin_pct = parse_nullable_f64_create(&body, "target_margin_pct");
    let markup_factor = js_positive_or(body.get("markup_factor"), 2.2);
    let indirect_cost_pct = parse_nullable_f64_create(&body, "indirect_cost_pct");
    let extra_cost = js_number_or(body.get("extra_cost"), 0.0).max(0.0);
    let sale_price = js_number_or(body.get("sale_price"), 0.0).max(0.0);
    let active = if body.get("active") == Some(&Value::Bool(false)) {
        0
    } else {
        1
    };

    let items = body
        .get("items")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let (id, created) = {
        let mut conn = state.db.get()?;
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO recipes (
               team_id, name, category, description, yield_quantity, yield_unit, prep_time_minutes,
               instructions, pricing_mode, target_margin_pct, markup_factor,
               indirect_cost_pct, extra_cost, sale_price, active, created_by
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
            params![
                team_id,
                &name,
                &category,
                &description,
                yield_quantity,
                &yield_unit,
                prep_time_minutes,
                &instructions,
                pricing_mode,
                target_margin_pct,
                markup_factor,
                indirect_cost_pct,
                extra_cost,
                sale_price,
                active,
                auth.0.id
            ],
        )?;
        let recipe_id = tx.last_insert_rowid();

        {
            let mut check_ing =
                tx.prepare("SELECT id FROM ingredients WHERE id = ?1 AND team_id = ?2")?;
            let mut insert_item = tx.prepare(
                "INSERT INTO recipe_items (recipe_id, ingredient_id, quantity, unit, notes)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;

            for item in &items {
                let Some(ing_id) = js_opt_id(item.get("ingredient_id")) else {
                    continue;
                };
                let qty = js_number_or(item.get("quantity"), 0.0);
                if !(qty > 0.0) {
                    continue;
                }
                let exists: Option<i64> = check_ing
                    .query_row(params![ing_id, team_id], |r| r.get(0))
                    .optional()?;
                if exists.is_none() {
                    continue;
                }
                let raw_unit = val_to_string(item.get("unit"));
                let unit = normalize_unit(if raw_unit.is_empty() { "g" } else { &raw_unit });
                let notes = val_to_trimmed_string(item.get("notes"));
                insert_item.execute(params![recipe_id, ing_id, qty, &unit, &notes])?;
            }
        }
        tx.commit()?;

        let settings = get_settings_map(&conn, team_id)?;
        let row = conn.query_row(
            "SELECT * FROM recipes WHERE id = ?1 AND team_id = ?2",
            params![recipe_id, team_id],
            row_to_recipe,
        )?;
        let hydrated = hydrate_recipe(&conn, row, &settings)?;
        (recipe_id, hydrated)
    };

    state
        .events
        .broadcast("recipes", "created", json!({ "id": id }), Some(team_id));
    Ok((StatusCode::CREATED, Json(json!({ "recipe": created }))))
}

async fn duplicate_recipe(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(source_id): Path<i64>,
) -> AppResult<(StatusCode, Json<Value>)> {
    auth.authorize(&["admin", "confeiteira"])?;
    let team_id = auth.team_id();

    let (new_id, duplicated) = {
        let mut conn = state.db.get()?;
        let source = conn
            .query_row(
                "SELECT * FROM recipes WHERE id = ?1 AND team_id = ?2",
                params![source_id, team_id],
                row_to_recipe,
            )
            .optional()?;
        let Some(source) = source else {
            return Err(AppError::not_found("Receita original não encontrada."));
        };

        let source_items: Vec<(i64, f64, String, String)> = {
            let mut stmt = conn.prepare_cached(
                "SELECT ingredient_id, quantity, unit, notes FROM recipe_items WHERE recipe_id = ?1",
            )?;
            let rows = stmt
                .query_map(params![source_id], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, f64>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows
        };

        let tx = conn.transaction()?;
        let copy_name = format!("{} (Cópia)", source.name);
        tx.execute(
            "INSERT INTO recipes (
               team_id, name, category, description, yield_quantity, yield_unit, prep_time_minutes,
               instructions, pricing_mode, target_margin_pct, markup_factor,
               indirect_cost_pct, extra_cost, sale_price, active, created_by
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
            params![
                team_id,
                &copy_name,
                &source.category,
                &source.description,
                source.yield_quantity,
                &source.yield_unit,
                source.prep_time_minutes,
                &source.instructions,
                &source.pricing_mode,
                source.target_margin_pct,
                source.markup_factor,
                source.indirect_cost_pct,
                source.extra_cost,
                source.sale_price,
                source.active,
                auth.0.id
            ],
        )?;
        let new_id = tx.last_insert_rowid();

        {
            let mut insert_item = tx.prepare(
                "INSERT INTO recipe_items (recipe_id, ingredient_id, quantity, unit, notes)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            for (ing_id, qty, unit, notes) in source_items {
                insert_item.execute(params![new_id, ing_id, qty, &unit, &notes])?;
            }
        }
        tx.commit()?;

        let settings = get_settings_map(&conn, team_id)?;
        let row = conn.query_row(
            "SELECT * FROM recipes WHERE id = ?1 AND team_id = ?2",
            params![new_id, team_id],
            row_to_recipe,
        )?;
        let hydrated = hydrate_recipe(&conn, row, &settings)?;
        (new_id, hydrated)
    };

    state
        .events
        .broadcast("recipes", "created", json!({ "id": new_id }), Some(team_id));
    Ok((StatusCode::CREATED, Json(json!({ "recipe": duplicated }))))
}

async fn update_recipe(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(id): Path<i64>,
    JsonBody(body): JsonBody,
) -> AppResult<Json<Value>> {
    auth.authorize(&["admin", "confeiteira"])?;
    let team_id = auth.team_id();

    let updated = {
        let mut conn = state.db.get()?;
        let existing = conn
            .query_row(
                "SELECT * FROM recipes WHERE id = ?1 AND team_id = ?2",
                params![id, team_id],
                row_to_recipe,
            )
            .optional()?;
        let Some(existing) = existing else {
            return Err(AppError::not_found("Receita não encontrada."));
        };

        let name = if body.get("name").is_some() {
            val_to_trimmed_string(body.get("name"))
        } else {
            existing.name
        };
        if name.is_empty() {
            return Err(AppError::bad_request("O nome da receita é obrigatório."));
        }

        let category = if body.get("category").is_some() {
            val_to_trimmed_string(body.get("category"))
        } else {
            existing.category
        };
        let description = if body.get("description").is_some() {
            val_to_trimmed_string(body.get("description"))
        } else {
            existing.description
        };
        let yield_quantity = if body.get("yield_quantity").is_some() {
            js_number_or(body.get("yield_quantity"), 1.0).max(1.0)
        } else {
            existing.yield_quantity
        };
        let yield_unit = if body.get("yield_unit").is_some() {
            val_to_trimmed_string(body.get("yield_unit"))
        } else {
            existing.yield_unit
        };
        let prep_time_minutes = if body.get("prep_time_minutes").is_some() {
            js_number_or(body.get("prep_time_minutes"), 0.0).max(0.0) as i64
        } else {
            existing.prep_time_minutes
        };
        let instructions = if body.get("instructions").is_some() {
            val_to_trimmed_string(body.get("instructions"))
        } else {
            existing.instructions
        };
        let pricing_mode = if body.get("pricing_mode").is_some() {
            if val_to_string(body.get("pricing_mode")) == "markup" {
                "markup".to_string()
            } else {
                "margin".to_string()
            }
        } else {
            existing.pricing_mode
        };
        let target_margin_pct =
            parse_nullable_f64_update(&body, "target_margin_pct", existing.target_margin_pct);
        let markup_factor = if body.get("markup_factor").is_some() {
            js_positive_or(body.get("markup_factor"), existing.markup_factor)
        } else {
            existing.markup_factor
        };
        let indirect_cost_pct =
            parse_nullable_f64_update(&body, "indirect_cost_pct", existing.indirect_cost_pct);
        let extra_cost = if body.get("extra_cost").is_some() {
            js_number_or(body.get("extra_cost"), 0.0).max(0.0)
        } else {
            existing.extra_cost
        };
        let sale_price = if body.get("sale_price").is_some() {
            js_number_or(body.get("sale_price"), 0.0).max(0.0)
        } else {
            existing.sale_price
        };
        let active = if body.get("active").is_some() {
            if js_truthy(body.get("active")) { 1 } else { 0 }
        } else {
            existing.active
        };

        let tx = conn.transaction()?;
        tx.execute(
            "UPDATE recipes SET
               name = ?1, category = ?2, description = ?3, yield_quantity = ?4, yield_unit = ?5,
               prep_time_minutes = ?6, instructions = ?7, pricing_mode = ?8, target_margin_pct = ?9,
               markup_factor = ?10, indirect_cost_pct = ?11, extra_cost = ?12, sale_price = ?13,
               active = ?14, updated_at = datetime('now', 'localtime')
             WHERE id = ?15 AND team_id = ?16",
            params![
                &name,
                &category,
                &description,
                yield_quantity,
                &yield_unit,
                prep_time_minutes,
                &instructions,
                &pricing_mode,
                target_margin_pct,
                markup_factor,
                indirect_cost_pct,
                extra_cost,
                sale_price,
                active,
                id,
                team_id
            ],
        )?;

        if let Some(items) = body.get("items").and_then(|v| v.as_array()) {
            tx.execute("DELETE FROM recipe_items WHERE recipe_id = ?1", params![id])?;
            let mut check_ing =
                tx.prepare("SELECT id FROM ingredients WHERE id = ?1 AND team_id = ?2")?;
            let mut insert_item = tx.prepare(
                "INSERT INTO recipe_items (recipe_id, ingredient_id, quantity, unit, notes)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;

            for item in items {
                let Some(ing_id) = js_opt_id(item.get("ingredient_id")) else {
                    continue;
                };
                let qty = js_number_or(item.get("quantity"), 0.0);
                if !(qty > 0.0) {
                    continue;
                }
                let exists: Option<i64> = check_ing
                    .query_row(params![ing_id, team_id], |r| r.get(0))
                    .optional()?;
                if exists.is_none() {
                    continue;
                }
                let raw_unit = val_to_string(item.get("unit"));
                let unit = normalize_unit(if raw_unit.is_empty() { "g" } else { &raw_unit });
                let notes = val_to_trimmed_string(item.get("notes"));
                insert_item.execute(params![id, ing_id, qty, &unit, &notes])?;
            }
        }
        tx.commit()?;

        let settings = get_settings_map(&conn, team_id)?;
        let row = conn.query_row(
            "SELECT * FROM recipes WHERE id = ?1 AND team_id = ?2",
            params![id, team_id],
            row_to_recipe,
        )?;
        hydrate_recipe(&conn, row, &settings)?
    };

    state
        .events
        .broadcast("recipes", "updated", json!({ "id": id }), Some(team_id));
    Ok(Json(json!({ "recipe": updated })))
}

async fn delete_recipe(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(id): Path<i64>,
) -> AppResult<Json<Value>> {
    auth.authorize(&["admin", "confeiteira"])?;
    let team_id = auth.team_id();

    let changes = {
        let conn = state.db.get()?;
        conn.execute(
            "DELETE FROM recipes WHERE id = ?1 AND team_id = ?2",
            params![id, team_id],
        )?
    };
    if changes == 0 {
        return Err(AppError::not_found("Receita não encontrada."));
    }

    state
        .events
        .broadcast("recipes", "deleted", json!({ "id": id }), Some(team_id));
    Ok(Json(json!({ "ok": true })))
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(list_recipes).post(create_recipe))
        .route("/preview", post(preview_recipe))
        .route("/{id}/duplicate", post(duplicate_recipe))
        .route(
            "/{id}",
            get(get_recipe).put(update_recipe).delete(delete_recipe),
        )
}
