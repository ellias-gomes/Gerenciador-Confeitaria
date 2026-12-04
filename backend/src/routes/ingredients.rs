use std::collections::HashMap;

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{get, patch, post},
    Json, Router,
};
use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::config::database::{
    get_settings_map, row_to_ingredient, row_to_price_history, row_to_recipe,
};
use crate::error::{AppError, AppResult};
use crate::middleware::auth::AuthUser;
use crate::models::{
    js_number, js_number_or, js_positive_or, js_truthy, val_to_string, val_to_trimmed_string,
    Ingredient, PriceHistoryRow, RecipeItemJoined,
};
use crate::routes::JsonBody;
use crate::services::pricing::{
    analyze_ingredient_trend, calculate_recipe_metrics, round2, IngredientTrendAnalysis,
    RecipePricingInput,
};
use crate::services::units::normalize_unit;
use crate::AppState;

#[derive(Serialize)]
struct RecipeImpact {
    recipe_id: i64,
    recipe_name: String,
    category: String,
    current_total_cost: f64,
    previous_total_cost: f64,
    cost_diff: f64,
    cost_diff_pct: f64,
    suggested_price: f64,
    effective_price: f64,
    actual_margin_pct: f64,
}

fn get_recipe_impact_for_ingredient(
    conn: &Connection,
    ingredient_id: i64,
    old_price: Option<f64>,
    team_id: i64,
) -> rusqlite::Result<Vec<RecipeImpact>> {
    let mut r_stmt = conn.prepare_cached(
        "SELECT DISTINCT r.*
         FROM recipes r
         JOIN recipe_items ri ON ri.recipe_id = r.id
         WHERE ri.ingredient_id = ?1 AND r.team_id = ?2",
    )?;
    let recipes = r_stmt
        .query_map(params![ingredient_id, team_id], row_to_recipe)?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    if recipes.is_empty() {
        return Ok(vec![]);
    }

    let settings = get_settings_map(conn, team_id)?;
    let mut items_stmt = conn.prepare_cached(
        "SELECT ri.id, ri.recipe_id, ri.ingredient_id, ri.quantity, ri.unit, ri.notes,
                i.name as ingredient_name, i.kind, i.purchase_unit, i.package_size, i.current_price
         FROM recipe_items ri
         JOIN ingredients i ON i.id = ri.ingredient_id
         WHERE ri.recipe_id = ?1",
    )?;

    let mut impacts = Vec::with_capacity(recipes.len());
    for recipe in recipes {
        let items: Vec<RecipeItemJoined> = items_stmt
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
        let current_calc = calculate_recipe_metrics(&pricing_input, &items, &settings);

        let previous_cost = if let Some(prev_p) = old_price.filter(|&p| p > 0.0) {
            let prev_items: Vec<RecipeItemJoined> = items
                .into_iter()
                .map(|mut it| {
                    if it.ingredient_id == ingredient_id {
                        it.current_price = prev_p;
                    }
                    it
                })
                .collect();
            calculate_recipe_metrics(&pricing_input, &prev_items, &settings)
                .metrics
                .total_cost
        } else {
            current_calc.metrics.total_cost
        };

        let diff = round2(current_calc.metrics.total_cost - previous_cost);
        let diff_pct = if previous_cost > 0.0 {
            round2((diff / previous_cost) * 100.0)
        } else {
            0.0
        };

        impacts.push(RecipeImpact {
            recipe_id: recipe.id,
            recipe_name: recipe.name,
            category: recipe.category,
            current_total_cost: current_calc.metrics.total_cost,
            previous_total_cost: round2(previous_cost),
            cost_diff: diff,
            cost_diff_pct: diff_pct,
            suggested_price: current_calc.metrics.suggested_price,
            effective_price: current_calc.metrics.effective_price,
            actual_margin_pct: current_calc.metrics.actual_margin_pct,
        });
    }

    Ok(impacts)
}

#[derive(Deserialize)]
struct IngredientQuery {
    #[serde(default)]
    search: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    category: String,
}

#[derive(Serialize)]
struct EnrichedIngredient {
    #[serde(flatten)]
    ingredient: Ingredient,
    recipes_count: i64,
    is_low_stock: bool,
    analysis: IngredientTrendAnalysis,
}

async fn list_ingredients(
    State(state): State<AppState>,
    auth: AuthUser,
    Query(query): Query<IngredientQuery>,
) -> AppResult<Json<Value>> {
    let team_id = auth.team_id();
    let conn = state.db.get()?;

    let mut ing_stmt = conn.prepare_cached(
        "SELECT * FROM ingredients WHERE team_id = ?1 ORDER BY name COLLATE NOCASE ASC",
    )?;
    let ingredients = ing_stmt
        .query_map(params![team_id], row_to_ingredient)?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    // Batch-load all price histories for this team in a single query
    let mut hist_map: HashMap<i64, Vec<PriceHistoryRow>> = HashMap::new();
    {
        let mut h_stmt = conn.prepare_cached(
            "SELECT h.*
             FROM ingredient_price_history h
             JOIN ingredients i ON i.id = h.ingredient_id
             WHERE i.team_id = ?1
             ORDER BY h.recorded_at ASC, h.id ASC",
        )?;
        let rows = h_stmt.query_map(params![team_id], row_to_price_history)?;
        for r in rows {
            let row = r?;
            hist_map.entry(row.ingredient_id).or_default().push(row);
        }
    }

    // Batch-load recipe usage counts for this team in a single query
    let mut usage_map: HashMap<i64, i64> = HashMap::new();
    {
        let mut u_stmt = conn.prepare_cached(
            "SELECT ri.ingredient_id, COUNT(DISTINCT ri.recipe_id) as recipes_count
             FROM recipe_items ri
             JOIN ingredients i ON i.id = ri.ingredient_id
             WHERE i.team_id = ?1
             GROUP BY ri.ingredient_id",
        )?;
        let rows = u_stmt.query_map(params![team_id], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
        })?;
        for r in rows {
            let (ing_id, cnt) = r?;
            usage_map.insert(ing_id, cnt);
        }
    }

    let search_lower = query.search.to_lowercase();
    let mut enriched = Vec::with_capacity(ingredients.len());
    for ing in ingredients {
        if !query.kind.is_empty() && ing.kind != query.kind {
            continue;
        }
        if !query.category.is_empty() && ing.category != query.category {
            continue;
        }
        if !search_lower.is_empty() {
            let matches = ing.name.to_lowercase().contains(&search_lower)
                || ing.supplier.to_lowercase().contains(&search_lower)
                || ing.brand.to_lowercase().contains(&search_lower)
                || ing.category.to_lowercase().contains(&search_lower);
            if !matches {
                continue;
            }
        }

        let history = hist_map.get(&ing.id).map(Vec::as_slice).unwrap_or(&[]);
        let analysis = analyze_ingredient_trend(history, &ing);
        let recipes_count = *usage_map.get(&ing.id).unwrap_or(&0);
        let is_low_stock = ing.stock_quantity <= ing.min_stock;

        enriched.push(EnrichedIngredient {
            ingredient: ing,
            recipes_count,
            is_low_stock,
            analysis,
        });
    }

    Ok(Json(json!({ "ingredients": enriched })))
}

async fn get_ingredient_analysis(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(id): Path<i64>,
) -> AppResult<Json<Value>> {
    let team_id = auth.team_id();
    let conn = state.db.get()?;

    let ingredient = conn
        .query_row(
            "SELECT * FROM ingredients WHERE id = ?1 AND team_id = ?2",
            params![id, team_id],
            row_to_ingredient,
        )
        .optional()?;
    let Some(ingredient) = ingredient else {
        return Err(AppError::not_found("Insumo não encontrado."));
    };

    let mut h_stmt = conn.prepare_cached(
        "SELECT * FROM ingredient_price_history WHERE ingredient_id = ?1 ORDER BY recorded_at ASC, id ASC",
    )?;
    let history = h_stmt
        .query_map(params![id], row_to_price_history)?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let analysis = analyze_ingredient_trend(&history, &ingredient);

    struct SupplierAcc {
        supplier: String,
        entries: Vec<f64>,
        latest_price: f64,
        latest_date: String,
    }
    let mut supplier_list: Vec<SupplierAcc> = Vec::new();
    let mut supplier_idx: HashMap<String, usize> = HashMap::new();

    for h in &analysis.history {
        let sup = {
            let t = h.row.supplier.trim();
            if t.is_empty() {
                "Sem fornecedor".to_string()
            } else {
                t.to_string()
            }
        };
        if let Some(&idx) = supplier_idx.get(&sup) {
            let acc = &mut supplier_list[idx];
            acc.entries.push(h.row.price);
            acc.latest_price = h.row.price;
            acc.latest_date = h.row.recorded_at.clone();
        } else {
            let idx = supplier_list.len();
            supplier_idx.insert(sup.clone(), idx);
            supplier_list.push(SupplierAcc {
                supplier: sup,
                entries: vec![h.row.price],
                latest_price: h.row.price,
                latest_date: h.row.recorded_at.clone(),
            });
        }
    }

    let suppliers: Vec<Value> = supplier_list
        .into_iter()
        .map(|s| {
            let min_p = s.entries.iter().copied().fold(f64::INFINITY, f64::min);
            let avg_p = s.entries.iter().sum::<f64>() / (s.entries.len() as f64);
            json!({
                "supplier": s.supplier,
                "purchases_count": s.entries.len(),
                "min_price": round2(min_p),
                "avg_price": round2(avg_p),
                "latest_price": round2(s.latest_price),
                "latest_date": s.latest_date,
            })
        })
        .collect();

    let previous_price = if analysis.history.len() >= 2 {
        analysis.history[analysis.history.len() - 2].row.price
    } else {
        ingredient.current_price
    };

    let affected_recipes =
        get_recipe_impact_for_ingredient(&conn, id, Some(previous_price), team_id)?;

    Ok(Json(json!({
        "ingredient": ingredient,
        "analysis": analysis,
        "suppliers": suppliers,
        "affected_recipes": affected_recipes,
    })))
}

async fn create_ingredient(
    State(state): State<AppState>,
    auth: AuthUser,
    JsonBody(body): JsonBody,
) -> AppResult<(StatusCode, Json<Value>)> {
    auth.authorize(&["admin", "confeiteira"])?;
    let team_id = auth.team_id();

    let name = val_to_trimmed_string(body.get("name"));
    if name.is_empty() {
        return Err(AppError::bad_request("O nome do insumo é obrigatório."));
    }

    let category = {
        let s = val_to_trimmed_string(body.get("category"));
        if s.is_empty() {
            "Ingrediente".to_string()
        } else {
            s
        }
    };
    let kind = if val_to_string(body.get("kind")) == "embalagem" {
        "embalagem"
    } else {
        "ingrediente"
    };
    let purchase_unit = {
        let raw = val_to_string(body.get("purchase_unit"));
        normalize_unit(if raw.is_empty() { "un" } else { &raw })
    };
    let package_size = js_positive_or(body.get("package_size"), 1.0);
    let current_price = js_number_or(body.get("current_price"), 0.0).max(0.0);
    let stock_quantity = js_number_or(body.get("stock_quantity"), 0.0).max(0.0);
    let min_stock = js_number_or(body.get("min_stock"), 0.0).max(0.0);
    let supplier = val_to_trimmed_string(body.get("supplier"));
    let brand = val_to_trimmed_string(body.get("brand"));
    let notes = val_to_trimmed_string(body.get("notes"));

    let created = {
        let mut conn = state.db.get()?;
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO ingredients (
               team_id, name, category, kind, purchase_unit, package_size, current_price,
               stock_quantity, min_stock, supplier, brand, notes, created_by
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![
                team_id,
                &name,
                &category,
                kind,
                &purchase_unit,
                package_size,
                current_price,
                stock_quantity,
                min_stock,
                &supplier,
                &brand,
                &notes,
                auth.0.id
            ],
        )?;
        let id = tx.last_insert_rowid();

        tx.execute(
            "INSERT INTO ingredient_price_history (
               ingredient_id, price, package_size, purchase_unit, supplier, brand, notes, recorded_by
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                id,
                current_price,
                package_size,
                &purchase_unit,
                &supplier,
                &brand,
                "Cadastro inicial",
                auth.0.id
            ],
        )?;
        tx.commit()?;

        conn.query_row(
            "SELECT * FROM ingredients WHERE id = ?1 AND team_id = ?2",
            params![id, team_id],
            row_to_ingredient,
        )?
    };

    state.events.broadcast(
        "ingredients",
        "created",
        json!({ "id": created.id }),
        Some(team_id),
    );
    Ok((StatusCode::CREATED, Json(json!({ "ingredient": created }))))
}

async fn update_ingredient(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(id): Path<i64>,
    JsonBody(body): JsonBody,
) -> AppResult<Json<Value>> {
    auth.authorize(&["admin", "confeiteira"])?;
    let team_id = auth.team_id();

    let (updated, price_changed) = {
        let mut conn = state.db.get()?;
        let existing = conn
            .query_row(
                "SELECT * FROM ingredients WHERE id = ?1 AND team_id = ?2",
                params![id, team_id],
                row_to_ingredient,
            )
            .optional()?;
        let Some(existing) = existing else {
            return Err(AppError::not_found("Insumo não encontrado."));
        };

        let name = if body.get("name").is_some() {
            val_to_trimmed_string(body.get("name"))
        } else {
            existing.name.clone()
        };
        if name.is_empty() {
            return Err(AppError::bad_request("O nome do insumo é obrigatório."));
        }

        let category = if body.get("category").is_some() {
            val_to_trimmed_string(body.get("category"))
        } else {
            existing.category.clone()
        };
        let kind = if body.get("kind").is_some() {
            if val_to_string(body.get("kind")) == "embalagem" {
                "embalagem".to_string()
            } else {
                "ingrediente".to_string()
            }
        } else {
            existing.kind.clone()
        };
        let purchase_unit = if body.get("purchase_unit").is_some() {
            normalize_unit(&val_to_string(body.get("purchase_unit")))
        } else {
            existing.purchase_unit.clone()
        };
        let package_size = if body.get("package_size").is_some() {
            js_positive_or(body.get("package_size"), existing.package_size)
        } else {
            existing.package_size
        };
        let current_price = if body.get("current_price").is_some() {
            js_number_or(body.get("current_price"), 0.0).max(0.0)
        } else {
            existing.current_price
        };
        let stock_quantity = if body.get("stock_quantity").is_some() {
            js_number_or(body.get("stock_quantity"), 0.0).max(0.0)
        } else {
            existing.stock_quantity
        };
        let min_stock = if body.get("min_stock").is_some() {
            js_number_or(body.get("min_stock"), 0.0).max(0.0)
        } else {
            existing.min_stock
        };
        let supplier = if body.get("supplier").is_some() {
            val_to_trimmed_string(body.get("supplier"))
        } else {
            existing.supplier.clone()
        };
        let brand = if body.get("brand").is_some() {
            val_to_trimmed_string(body.get("brand"))
        } else {
            existing.brand.clone()
        };
        let notes = if body.get("notes").is_some() {
            val_to_trimmed_string(body.get("notes"))
        } else {
            existing.notes.clone()
        };

        let price_changed =
            (current_price != existing.current_price) || (package_size != existing.package_size);
        let skip_history = js_truthy(body.get("skip_history"));

        let tx = conn.transaction()?;
        tx.execute(
            "UPDATE ingredients SET
               name = ?1, category = ?2, kind = ?3, purchase_unit = ?4, package_size = ?5,
               current_price = ?6, stock_quantity = ?7, min_stock = ?8, supplier = ?9,
               brand = ?10, notes = ?11, updated_at = datetime('now', 'localtime')
             WHERE id = ?12 AND team_id = ?13",
            params![
                &name,
                &category,
                &kind,
                &purchase_unit,
                package_size,
                current_price,
                stock_quantity,
                min_stock,
                &supplier,
                &brand,
                &notes,
                id,
                team_id
            ],
        )?;

        if price_changed && !skip_history {
            tx.execute(
                "INSERT INTO ingredient_price_history (
                   ingredient_id, price, package_size, purchase_unit, supplier, brand, notes, recorded_by
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    id,
                    current_price,
                    package_size,
                    &purchase_unit,
                    &supplier,
                    &brand,
                    "Atualização de preço",
                    auth.0.id
                ],
            )?;
        }
        tx.commit()?;

        let updated = conn.query_row(
            "SELECT * FROM ingredients WHERE id = ?1 AND team_id = ?2",
            params![id, team_id],
            row_to_ingredient,
        )?;
        (updated, price_changed)
    };

    state
        .events
        .broadcast("ingredients", "updated", json!({ "id": id }), Some(team_id));
    if price_changed {
        state.events.broadcast(
            "recipes",
            "recalculated",
            json!({ "ingredient_id": id }),
            Some(team_id),
        );
    }

    Ok(Json(json!({ "ingredient": updated })))
}

async fn patch_ingredient_stock(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(id): Path<i64>,
    JsonBody(body): JsonBody,
) -> AppResult<Json<Value>> {
    auth.authorize(&["admin", "confeiteira"])?;
    let team_id = auth.team_id();

    let updated = {
        let conn = state.db.get()?;
        let existing = conn
            .query_row(
                "SELECT * FROM ingredients WHERE id = ?1 AND team_id = ?2",
                params![id, team_id],
                row_to_ingredient,
            )
            .optional()?;
        let Some(existing) = existing else {
            return Err(AppError::not_found("Insumo não encontrado."));
        };

        let next_stock = if body.get("delta").is_some() {
            let delta = js_number(body.get("delta"));
            if delta.is_nan() {
                return Err(AppError::bad_request("Ajuste de estoque inválido."));
            }
            round2(existing.stock_quantity + delta).max(0.0)
        } else if body.get("stock_quantity").is_some() {
            let qty = js_number(body.get("stock_quantity"));
            if qty.is_nan() || qty < 0.0 {
                return Err(AppError::bad_request("Quantidade em estoque inválida."));
            }
            round2(qty)
        } else {
            return Err(AppError::bad_request("Informe delta ou stock_quantity."));
        };

        conn.execute(
            "UPDATE ingredients
             SET stock_quantity = ?1, updated_at = datetime('now', 'localtime')
             WHERE id = ?2 AND team_id = ?3",
            params![next_stock, id, team_id],
        )?;

        conn.query_row(
            "SELECT * FROM ingredients WHERE id = ?1 AND team_id = ?2",
            params![id, team_id],
            row_to_ingredient,
        )?
    };

    state.events.broadcast(
        "ingredients",
        "stock_updated",
        json!({ "id": id }),
        Some(team_id),
    );
    Ok(Json(json!({ "ingredient": updated })))
}

async fn record_ingredient_price(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(id): Path<i64>,
    JsonBody(body): JsonBody,
) -> AppResult<(StatusCode, Json<Value>)> {
    auth.authorize(&["admin", "confeiteira"])?;
    let team_id = auth.team_id();

    let price = js_number(body.get("price"));
    if price.is_nan() || price < 0.0 {
        return Err(AppError::bad_request("Informe um preço válido."));
    }

    let (updated, analysis, affected_recipes) = {
        let mut conn = state.db.get()?;
        let existing = conn
            .query_row(
                "SELECT * FROM ingredients WHERE id = ?1 AND team_id = ?2",
                params![id, team_id],
                row_to_ingredient,
            )
            .optional()?;
        let Some(existing) = existing else {
            return Err(AppError::not_found("Insumo não encontrado."));
        };

        let package_size = js_positive_or(body.get("package_size"), existing.package_size);
        let purchase_unit = match body.get("purchase_unit") {
            Some(v) if !val_to_string(Some(v)).is_empty() => normalize_unit(&val_to_string(Some(v))),
            _ => existing.purchase_unit.clone(),
        };
        let supplier = if body.get("supplier").is_some() {
            val_to_trimmed_string(body.get("supplier"))
        } else {
            existing.supplier.clone()
        };
        let brand = if body.get("brand").is_some() {
            val_to_trimmed_string(body.get("brand"))
        } else {
            existing.brand.clone()
        };
        let notes = {
            let s = val_to_trimmed_string(body.get("notes"));
            if s.is_empty() {
                "Nova cotação / compra".to_string()
            } else {
                s
            }
        };
        let add_to_stock_qty = js_number_or(body.get("add_to_stock_qty"), 0.0).max(0.0);
        let recorded_at = match body.get("recorded_at") {
            Some(v) if !val_to_string(Some(v)).is_empty() => val_to_string(Some(v)),
            _ => Utc::now().format("%Y-%m-%d %H:%M:%S").to_string(),
        };

        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO ingredient_price_history (
               ingredient_id, price, package_size, purchase_unit, supplier, brand, notes, recorded_by, recorded_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                id,
                price,
                package_size,
                &purchase_unit,
                &supplier,
                &brand,
                &notes,
                auth.0.id,
                &recorded_at
            ],
        )?;

        let new_stock = existing.stock_quantity + add_to_stock_qty;
        tx.execute(
            "UPDATE ingredients SET
               current_price = ?1, package_size = ?2, purchase_unit = ?3,
               supplier = ?4, brand = ?5, stock_quantity = ?6,
               updated_at = datetime('now', 'localtime')
             WHERE id = ?7 AND team_id = ?8",
            params![
                price,
                package_size,
                &purchase_unit,
                &supplier,
                &brand,
                new_stock,
                id,
                team_id
            ],
        )?;
        tx.commit()?;

        let updated = conn.query_row(
            "SELECT * FROM ingredients WHERE id = ?1 AND team_id = ?2",
            params![id, team_id],
            row_to_ingredient,
        )?;
        let mut h_stmt = conn.prepare_cached(
            "SELECT * FROM ingredient_price_history WHERE ingredient_id = ?1 ORDER BY recorded_at ASC, id ASC",
        )?;
        let history = h_stmt
            .query_map(params![id], row_to_price_history)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let analysis = analyze_ingredient_trend(&history, &updated);
        let affected_recipes =
            get_recipe_impact_for_ingredient(&conn, id, Some(existing.current_price), team_id)?;
        (updated, analysis, affected_recipes)
    };

    state.events.broadcast(
        "ingredients",
        "price_recorded",
        json!({ "id": id }),
        Some(team_id),
    );
    state.events.broadcast(
        "recipes",
        "recalculated",
        json!({ "ingredient_id": id }),
        Some(team_id),
    );

    Ok((
        StatusCode::CREATED,
        Json(json!({
            "ingredient": updated,
            "analysis": analysis,
            "affected_recipes": affected_recipes,
        })),
    ))
}

async fn delete_ingredient(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(id): Path<i64>,
) -> AppResult<Json<Value>> {
    auth.authorize(&["admin", "confeiteira"])?;
    let team_id = auth.team_id();

    let conn = state.db.get()?;
    let exists: Option<i64> = conn
        .query_row(
            "SELECT id FROM ingredients WHERE id = ?1 AND team_id = ?2",
            params![id, team_id],
            |r| r.get(0),
        )
        .optional()?;
    if exists.is_none() {
        return Err(AppError::not_found("Insumo não encontrado."));
    }

    let used: i64 = conn.query_row(
        "SELECT COUNT(*) FROM recipe_items WHERE ingredient_id = ?1",
        params![id],
        |r| r.get(0),
    )?;
    if used > 0 {
        return Err(AppError::conflict(format!(
            "Este insumo está sendo usado em {used} item(ns) de receita. Remova-o das receitas antes de excluir."
        )));
    }

    let changes = conn.execute(
        "DELETE FROM ingredients WHERE id = ?1 AND team_id = ?2",
        params![id, team_id],
    )?;
    if changes == 0 {
        return Err(AppError::not_found("Insumo não encontrado."));
    }

    state
        .events
        .broadcast("ingredients", "deleted", json!({ "id": id }), Some(team_id));
    Ok(Json(json!({ "ok": true })))
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(list_ingredients).post(create_ingredient))
        .route("/{id}/analysis", get(get_ingredient_analysis))
        .route("/{id}/stock", patch(patch_ingredient_stock))
        .route("/{id}/prices", post(record_ingredient_price))
        .route("/{id}", axum::routing::put(update_ingredient).delete(delete_ingredient))
}
