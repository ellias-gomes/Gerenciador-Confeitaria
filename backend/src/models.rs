use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const ROLES: [&str; 4] = ["admin", "confeiteira", "atendente", "visualizador"];
pub const VALID_JOIN_ROLES: [&str; 3] = ["confeiteira", "atendente", "visualizador"];
pub const VALID_ORDER_STATUSES: [&str; 6] = [
    "orcamento",
    "confirmado",
    "em_producao",
    "pronto",
    "entregue",
    "cancelado",
];
pub const VALID_PAYMENT_STATUSES: [&str; 3] = ["pendente", "sinal_pago", "pago"];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SafeUser {
    pub id: i64,
    pub team_id: i64,
    pub name: String,
    pub email: String,
    pub role: String,
    pub phone: String,
    pub active: i64,
    pub created_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
}

#[derive(Debug, Clone)]
pub struct UserRow {
    pub id: i64,
    pub team_id: i64,
    pub name: String,
    pub email: String,
    pub password_hash: String,
    pub role: String,
    pub phone: String,
    pub active: i64,
    pub created_at: String,
    pub updated_at: String,
}

impl UserRow {
    pub fn into_safe(self) -> SafeUser {
        SafeUser {
            id: self.id,
            team_id: if self.team_id > 0 { self.team_id } else { 1 },
            name: self.name,
            email: self.email,
            role: self.role,
            phone: self.phone,
            active: self.active,
            created_at: self.created_at,
            updated_at: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamInfo {
    pub id: i64,
    pub name: String,
    pub default_join_role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invite_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub members_count: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct TeamRow {
    pub id: i64,
    pub name: String,
    pub invite_code: String,
    pub default_join_role: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Ingredient {
    pub id: i64,
    pub team_id: i64,
    pub name: String,
    pub category: String,
    pub kind: String,
    pub purchase_unit: String,
    pub package_size: f64,
    pub current_price: f64,
    pub stock_quantity: f64,
    pub min_stock: f64,
    pub supplier: String,
    pub brand: String,
    pub notes: String,
    pub created_by: Option<i64>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PriceHistoryRow {
    pub id: i64,
    pub ingredient_id: i64,
    pub price: f64,
    pub package_size: f64,
    pub purchase_unit: String,
    pub supplier: String,
    pub brand: String,
    pub notes: String,
    pub recorded_by: Option<i64>,
    pub recorded_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecipeRow {
    pub id: i64,
    pub team_id: i64,
    pub name: String,
    pub category: String,
    pub description: String,
    pub yield_quantity: f64,
    pub yield_unit: String,
    pub prep_time_minutes: i64,
    pub instructions: String,
    pub pricing_mode: String,
    pub target_margin_pct: Option<f64>,
    pub markup_factor: f64,
    pub indirect_cost_pct: Option<f64>,
    pub extra_cost: f64,
    pub sale_price: f64,
    pub active: i64,
    pub created_by: Option<i64>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecipeItemJoined {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recipe_id: Option<i64>,
    pub ingredient_id: i64,
    pub quantity: f64,
    pub unit: String,
    pub notes: String,
    pub ingredient_name: String,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ingredient_category: Option<String>,
    pub purchase_unit: String,
    pub package_size: f64,
    pub current_price: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Customer {
    pub id: i64,
    pub team_id: i64,
    pub name: String,
    pub phone: String,
    pub whatsapp: String,
    pub email: String,
    pub address: String,
    pub neighborhood: String,
    pub reference_point: String,
    pub notes: String,
    pub created_by: Option<i64>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrderRow {
    pub id: i64,
    pub team_id: i64,
    pub order_code: String,
    pub customer_id: Option<i64>,
    pub customer_name: String,
    pub customer_phone: String,
    pub customer_address: String,
    pub delivery_date: String,
    pub delivery_time: String,
    pub delivery_type: String,
    pub delivery_fee: f64,
    pub discount: f64,
    pub deposit_paid: f64,
    pub payment_method: String,
    pub payment_status: String,
    pub status: String,
    pub theme_description: String,
    pub flavor_notes: String,
    pub allergy_notes: String,
    pub general_notes: String,
    pub total_cost: f64,
    pub total_amount: f64,
    pub created_by: Option<i64>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrderItemRow {
    pub id: i64,
    pub order_id: i64,
    pub recipe_id: Option<i64>,
    pub item_name: String,
    pub quantity: f64,
    pub unit_price: f64,
    pub unit_cost: f64,
    pub notes: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SimulationRow {
    pub id: i64,
    pub team_id: i64,
    pub title: String,
    pub payload_json: String,
    pub total_ingredients_cost: f64,
    pub total_services_cost: f64,
    pub total_estimated_spend: f64,
    pub created_by: Option<i64>,
    pub created_at: String,
}

// ---------- JS-compatible serde_json::Value helpers ----------

/// Converts a JSON value to String the way JS `String(v || '')` does (null -> "").
pub fn val_to_string(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(other) => other.to_string(),
    }
}

/// Converts a JSON value to String with JS `String(v)` semantics (used when key is explicitly provided).
pub fn val_to_trimmed_string(v: Option<&Value>) -> String {
    val_to_string(v).trim().to_string()
}

/// Parses a JSON value to f64 just like JavaScript's `Number(v)`:
/// - Number -> f64
/// - String -> trimmed parse (empty string -> 0.0, invalid -> NaN)
/// - Bool -> true=1.0, false=0.0
/// - Null -> 0.0
/// - None/Object/Array -> NaN
pub fn js_number(v: Option<&Value>) -> f64 {
    match v {
        None => f64::NAN,
        Some(Value::Null) => 0.0,
        Some(Value::Bool(true)) => 1.0,
        Some(Value::Bool(false)) => 0.0,
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                0.0
            } else {
                trimmed.parse::<f64>().unwrap_or(f64::NAN)
            }
        }
        Some(_) => f64::NAN,
    }
}

/// Equivalent to JS `Number(v) || default`.
pub fn js_number_or(v: Option<&Value>, default: f64) -> f64 {
    let n = js_number(v);
    if n.is_nan() || n == 0.0 {
        default
    } else {
        n
    }
}

/// Equivalent to JS `Number(v) > 0 ? Number(v) : default`.
pub fn js_positive_or(v: Option<&Value>, default: f64) -> f64 {
    let n = js_number(v);
    if !n.is_nan() && n > 0.0 {
        n
    } else {
        default
    }
}

/// Equivalent to JS `v ? Number(v) : null` for positive integer IDs.
pub fn js_opt_id(v: Option<&Value>) -> Option<i64> {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => None,
        Some(Value::String(s)) if s.trim().is_empty() => None,
        other => {
            let n = js_number(other);
            if n.is_finite() && n != 0.0 {
                Some(n as i64)
            } else {
                None
            }
        }
    }
}

/// Equivalent to JS `Boolean(v)`.
pub fn js_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map(|f| f != 0.0 && !f.is_nan()).unwrap_or(false),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(_)) | Some(Value::Object(_)) => true,
    }
}

/// Format currency with comma decimal separator (`12.34` -> `"12,34"`).
pub fn fmt_brl(value: f64) -> String {
    format!("{:.2}", value).replace('.', ",")
}

/// Parses an optional nullable numeric field (like `target_margin_pct` or `indirect_cost_pct`):
/// If key absent -> keep `existing`. If null or empty string -> None. Otherwise `Some(Number(v))`.
pub fn parse_nullable_f64_update(body: &Value, key: &str, existing: Option<f64>) -> Option<f64> {
    match body.get(key) {
        None => existing,
        Some(Value::Null) => None,
        Some(Value::String(s)) if s.trim().is_empty() => None,
        Some(v) => {
            let n = js_number(Some(v));
            if n.is_nan() {
                None
            } else {
                Some(n)
            }
        }
    }
}

pub fn parse_nullable_f64_create(body: &Value, key: &str) -> Option<f64> {
    parse_nullable_f64_update(body, key, None)
}
