use std::collections::HashMap;

use chrono::{DateTime, NaiveDateTime};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::models::{
    js_number_or, js_positive_or, parse_nullable_f64_create, val_to_string, Ingredient,
    PriceHistoryRow, RecipeItemJoined, RecipeRow,
};
use crate::services::units::compute_ingredient_usage_cost;

/// Matches JavaScript `Math.round((Number(value) + Number.EPSILON) * 100) / 100`.
pub fn round2(value: f64) -> f64 {
    if !value.is_finite() {
        return 0.0;
    }
    let scaled = ((value + f64::EPSILON) * 100.0 + 0.5).floor() / 100.0;
    if scaled == 0.0 {
        0.0
    } else {
        scaled
    }
}

/// Matches JavaScript `Math.round((Number(value) + Number.EPSILON) * 10000) / 10000`.
pub fn round4(value: f64) -> f64 {
    if !value.is_finite() {
        return 0.0;
    }
    let scaled = ((value + f64::EPSILON) * 10000.0 + 0.5).floor() / 10000.0;
    if scaled == 0.0 {
        0.0
    } else {
        scaled
    }
}

#[derive(Debug, Clone)]
pub struct RecipePricingInput {
    pub indirect_cost_pct: Option<f64>,
    pub target_margin_pct: Option<f64>,
    pub prep_time_minutes: f64,
    pub extra_cost: f64,
    pub yield_quantity: f64,
    pub pricing_mode: String,
    pub markup_factor: f64,
    pub sale_price: f64,
}

impl From<&RecipeRow> for RecipePricingInput {
    fn from(r: &RecipeRow) -> Self {
        Self {
            indirect_cost_pct: r.indirect_cost_pct,
            target_margin_pct: r.target_margin_pct,
            prep_time_minutes: r.prep_time_minutes as f64,
            extra_cost: r.extra_cost,
            yield_quantity: r.yield_quantity,
            pricing_mode: r.pricing_mode.clone(),
            markup_factor: r.markup_factor,
            sale_price: r.sale_price,
        }
    }
}

impl From<&Value> for RecipePricingInput {
    fn from(v: &Value) -> Self {
        Self {
            indirect_cost_pct: parse_nullable_f64_create(v, "indirect_cost_pct"),
            target_margin_pct: parse_nullable_f64_create(v, "target_margin_pct"),
            prep_time_minutes: js_number_or(v.get("prep_time_minutes"), 0.0),
            extra_cost: js_number_or(v.get("extra_cost"), 0.0),
            yield_quantity: js_number_or(v.get("yield_quantity"), 1.0),
            pricing_mode: val_to_string(v.get("pricing_mode")),
            markup_factor: js_positive_or(v.get("markup_factor"), 2.2),
            sale_price: js_number_or(v.get("sale_price"), 0.0),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalculatedRecipeItem {
    #[serde(flatten)]
    pub item: RecipeItemJoined,
    pub converted_qty: f64,
    pub unit_cost: f64,
    pub item_cost: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecipeMetrics {
    pub ingredients_cost: f64,
    pub packaging_cost: f64,
    pub direct_cost: f64,
    pub indirect_cost: f64,
    pub indirect_cost_pct: f64,
    pub labor_cost: f64,
    pub labor_hour_rate: f64,
    pub extra_cost: f64,
    pub total_cost: f64,
    pub unit_cost: f64,
    pub suggested_price: f64,
    pub suggested_unit_price: f64,
    pub effective_price: f64,
    pub effective_unit_price: f64,
    pub estimated_profit: f64,
    pub actual_margin_pct: f64,
    pub target_margin_pct: f64,
    pub cmv_pct: f64,
    pub card_fee_pct: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecipeCalculation {
    pub items: Vec<CalculatedRecipeItem>,
    pub metrics: RecipeMetrics,
}

fn setting_f64(settings: &HashMap<String, String>, key: &str, default: f64) -> f64 {
    settings
        .get(key)
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(default)
}

pub fn calculate_recipe_metrics(
    recipe: &RecipePricingInput,
    items: &[RecipeItemJoined],
    settings: &HashMap<String, String>,
) -> RecipeCalculation {
    let indirect_pct = recipe
        .indirect_cost_pct
        .unwrap_or_else(|| setting_f64(settings, "default_indirect_cost_pct", 10.0));
    let labor_hour_rate = setting_f64(settings, "labor_hour_rate", 20.0);
    let card_fee_pct = setting_f64(settings, "card_fee_pct", 0.0);
    let target_margin_pct = recipe
        .target_margin_pct
        .unwrap_or_else(|| setting_f64(settings, "default_profit_margin_pct", 40.0));

    let mut ingredients_cost = 0.0;
    let mut packaging_cost = 0.0;

    let calculated_items: Vec<CalculatedRecipeItem> = items
        .iter()
        .map(|item| {
            let usage = compute_ingredient_usage_cost(
                item.current_price,
                item.package_size,
                &item.purchase_unit,
                item.quantity,
                Some(&item.unit),
            );
            if item.kind == "embalagem" {
                packaging_cost += usage.total_cost;
            } else {
                ingredients_cost += usage.total_cost;
            }

            CalculatedRecipeItem {
                item: item.clone(),
                converted_qty: round4(usage.converted_qty),
                unit_cost: round4(usage.unit_cost),
                item_cost: round2(usage.total_cost),
            }
        })
        .collect();

    let direct_cost = ingredients_cost + packaging_cost;
    let indirect_cost = direct_cost * (indirect_pct / 100.0);
    let prep_hours = recipe.prep_time_minutes / 60.0;
    let labor_cost = prep_hours * labor_hour_rate;
    let extra_cost = if recipe.extra_cost.is_finite() {
        recipe.extra_cost
    } else {
        0.0
    };

    let total_cost = direct_cost + indirect_cost + labor_cost + extra_cost;
    let yield_qty = if recipe.yield_quantity > 1.0 {
        recipe.yield_quantity
    } else {
        1.0
    };
    let unit_cost = total_cost / yield_qty;

    let pricing_mode = if recipe.pricing_mode == "markup" {
        "markup"
    } else {
        "margin"
    };
    let markup_factor = if recipe.markup_factor > 0.0 {
        recipe.markup_factor
    } else {
        2.2
    };

    let suggested_price = if pricing_mode == "markup" {
        total_cost * markup_factor
    } else {
        let deduction = (target_margin_pct + card_fee_pct) / 100.0;
        let denominator = (1.0 - deduction).max(0.1);
        total_cost / denominator
    };

    let manual_price = if recipe.sale_price.is_finite() {
        recipe.sale_price
    } else {
        0.0
    };
    let effective_price = if manual_price > 0.0 {
        manual_price
    } else {
        suggested_price
    };
    let effective_unit_price = effective_price / yield_qty;
    let suggested_unit_price = suggested_price / yield_qty;

    let card_fee_value = effective_price * (card_fee_pct / 100.0);
    let net_profit = effective_price - total_cost - card_fee_value;
    let actual_margin_pct = if effective_price > 0.0 {
        (net_profit / effective_price) * 100.0
    } else {
        0.0
    };
    let cmv_pct = if effective_price > 0.0 {
        (direct_cost / effective_price) * 100.0
    } else {
        0.0
    };

    RecipeCalculation {
        items: calculated_items,
        metrics: RecipeMetrics {
            ingredients_cost: round2(ingredients_cost),
            packaging_cost: round2(packaging_cost),
            direct_cost: round2(direct_cost),
            indirect_cost: round2(indirect_cost),
            indirect_cost_pct: round2(indirect_pct),
            labor_cost: round2(labor_cost),
            labor_hour_rate: round2(labor_hour_rate),
            extra_cost: round2(extra_cost),
            total_cost: round2(total_cost),
            unit_cost: round2(unit_cost),
            suggested_price: round2(suggested_price),
            suggested_unit_price: round2(suggested_unit_price),
            effective_price: round2(effective_price),
            effective_unit_price: round2(effective_unit_price),
            estimated_profit: round2(net_profit),
            actual_margin_pct: round2(actual_margin_pct),
            target_margin_pct: round2(target_margin_pct),
            cmv_pct: round2(cmv_pct),
            card_fee_pct: round2(card_fee_pct),
        },
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PriceHistoryWithUnit {
    #[serde(flatten)]
    pub row: PriceHistoryRow,
    pub unit_price: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IngredientTrendAnalysis {
    pub records_count: usize,
    pub current_price: f64,
    pub current_unit_price: f64,
    pub min_price: f64,
    pub max_price: f64,
    pub avg_price: f64,
    pub previous_price: f64,
    pub variation_last_pct: f64,
    pub variation_overall_pct: f64,
    pub trend: String,
    pub history: Vec<PriceHistoryWithUnit>,
}

fn parse_timestamp_key(s: &str) -> Option<i64> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Some(dt.timestamp_millis());
    }
    if let Ok(ndt) = NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S") {
        return Some(ndt.and_utc().timestamp_millis());
    }
    if let Ok(ndt) = NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S") {
        return Some(ndt.and_utc().timestamp_millis());
    }
    if let Ok(d) = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return d.and_hms_opt(0, 0, 0).map(|dt| dt.and_utc().timestamp_millis());
    }
    None
}

pub fn analyze_ingredient_trend(
    history_rows: &[PriceHistoryRow],
    ingredient: &Ingredient,
) -> IngredientTrendAnalysis {
    let mut sorted = history_rows.to_vec();
    sorted.sort_by(|a, b| {
        match (
            parse_timestamp_key(&a.recorded_at),
            parse_timestamp_key(&b.recorded_at),
        ) {
            (Some(ta), Some(tb)) => ta.cmp(&tb),
            _ => a.recorded_at.cmp(&b.recorded_at),
        }
    });

    let current_price = if ingredient.current_price.is_finite() {
        ingredient.current_price
    } else {
        0.0
    };
    let package_size = if ingredient.package_size > 0.0 {
        ingredient.package_size
    } else {
        1.0
    };
    let current_unit_price = current_price / package_size;

    if sorted.is_empty() {
        return IngredientTrendAnalysis {
            records_count: 0,
            current_price: round2(current_price),
            current_unit_price: round4(current_unit_price),
            min_price: round2(current_price),
            max_price: round2(current_price),
            avg_price: round2(current_price),
            previous_price: round2(current_price),
            variation_last_pct: 0.0,
            variation_overall_pct: 0.0,
            trend: "estavel".to_string(),
            history: vec![],
        };
    }

    let mut min_price = f64::INFINITY;
    let mut max_price = f64::NEG_INFINITY;
    let mut sum_price = 0.0;
    for r in &sorted {
        let p = if r.price.is_finite() { r.price } else { 0.0 };
        if p < min_price {
            min_price = p;
        }
        if p > max_price {
            max_price = p;
        }
        sum_price += p;
    }
    let avg_price = sum_price / (sorted.len() as f64);

    let first = &sorted[0];
    let latest = &sorted[sorted.len() - 1];
    let previous = if sorted.len() >= 2 {
        &sorted[sorted.len() - 2]
    } else {
        latest
    };

    let row_pkg = |r: &PriceHistoryRow| -> f64 {
        let ps = if r.package_size > 0.0 {
            r.package_size
        } else {
            package_size
        };
        ps.max(0.0001)
    };

    let previous_price = previous.price;
    let first_unit_price = first.price / row_pkg(first);
    let prev_unit_price = previous_price / row_pkg(previous);
    let latest_unit_price = latest.price / row_pkg(latest);

    let variation_last_pct = if prev_unit_price > 0.0 {
        ((latest_unit_price - prev_unit_price) / prev_unit_price) * 100.0
    } else {
        0.0
    };

    let variation_overall_pct = if first_unit_price > 0.0 {
        ((latest_unit_price - first_unit_price) / first_unit_price) * 100.0
    } else {
        0.0
    };

    let compare_pct = if sorted.len() >= 3 {
        let avg_unit = avg_price / package_size;
        ((latest_unit_price - avg_unit) / avg_unit.max(0.0001)) * 100.0
    } else {
        variation_last_pct
    };

    let trend = if variation_last_pct >= 2.0 || compare_pct >= 3.0 {
        "subindo"
    } else if variation_last_pct <= -2.0 || compare_pct <= -3.0 {
        "caindo"
    } else {
        "estavel"
    };

    let history = sorted
        .into_iter()
        .map(|row| {
            let denom = if row.package_size > 0.0 {
                row.package_size
            } else {
                package_size
            }
            .max(0.0001);
            let unit_price = round4(row.price / denom);
            PriceHistoryWithUnit { row, unit_price }
        })
        .collect();

    IngredientTrendAnalysis {
        records_count: history_rows.len(),
        current_price: round2(current_price),
        current_unit_price: round4(current_unit_price),
        min_price: round2(min_price),
        max_price: round2(max_price),
        avg_price: round2(avg_price),
        previous_price: round2(previous_price),
        variation_last_pct: round2(variation_last_pct),
        variation_overall_pct: round2(variation_overall_pct),
        trend: trend.to_string(),
        history,
    }
}
