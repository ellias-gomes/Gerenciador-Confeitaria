/// Conversão de unidades de medida para fichas técnicas de confeitaria.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnitGroup {
    Mass,
    Volume,
    Count,
}

#[derive(Debug, Clone, Copy)]
pub struct UnitDef {
    pub group: UnitGroup,
    pub factor: f64,
    pub label: &'static str,
}

pub fn get_unit_def(unit: &str) -> Option<UnitDef> {
    match unit {
        "mg" => Some(UnitDef { group: UnitGroup::Mass, factor: 0.001, label: "mg" }),
        "g" => Some(UnitDef { group: UnitGroup::Mass, factor: 1.0, label: "g" }),
        "kg" => Some(UnitDef { group: UnitGroup::Mass, factor: 1000.0, label: "kg" }),
        "ml" => Some(UnitDef { group: UnitGroup::Volume, factor: 1.0, label: "ml" }),
        "l" => Some(UnitDef { group: UnitGroup::Volume, factor: 1000.0, label: "L" }),
        "un" => Some(UnitDef { group: UnitGroup::Count, factor: 1.0, label: "un" }),
        "dz" => Some(UnitDef { group: UnitGroup::Count, factor: 12.0, label: "dz" }),
        "pct" => Some(UnitDef { group: UnitGroup::Count, factor: 1.0, label: "pct" }),
        "cx" => Some(UnitDef { group: UnitGroup::Count, factor: 1.0, label: "cx" }),
        "lata" => Some(UnitDef { group: UnitGroup::Count, factor: 1.0, label: "lata" }),
        "frasco" => Some(UnitDef { group: UnitGroup::Count, factor: 1.0, label: "frasco" }),
        _ => None,
    }
}

pub fn normalize_unit(unit: &str) -> String {
    let normalized = unit.trim().to_lowercase();
    if normalized.is_empty() {
        return "un".to_string();
    }
    match normalized.as_str() {
        "unidade" | "unidades" => "un".to_string(),
        "litro" | "litros" => "l".to_string(),
        "quilo" | "quilos" => "kg".to_string(),
        "grama" | "gramas" => "g".to_string(),
        other => {
            if get_unit_def(other).is_some() {
                other.to_string()
            } else {
                "un".to_string()
            }
        }
    }
}

pub fn get_unit_group(unit: &str) -> UnitGroup {
    let norm = normalize_unit(unit);
    get_unit_def(&norm)
        .map(|d| d.group)
        .unwrap_or(UnitGroup::Count)
}

pub fn are_units_compatible(unit_a: &str, unit_b: &str) -> bool {
    let norm_a = normalize_unit(unit_a);
    let norm_b = normalize_unit(unit_b);
    if norm_a == norm_b {
        return true;
    }
    let (Some(def_a), Some(def_b)) = (get_unit_def(&norm_a), get_unit_def(&norm_b)) else {
        return false;
    };
    if def_a.group != def_b.group {
        return false;
    }
    if def_a.group == UnitGroup::Count {
        let is_countable = |u: &str| u == "un" || u == "dz";
        return is_countable(&norm_a) && is_countable(&norm_b);
    }
    true
}

pub fn convert_quantity(quantity: f64, from_unit: &str, to_unit: &str) -> f64 {
    let num = if quantity.is_finite() { quantity } else { 0.0 };
    let norm_from = normalize_unit(from_unit);
    let norm_to = normalize_unit(to_unit);
    if norm_from == norm_to {
        return num;
    }
    if !are_units_compatible(&norm_from, &norm_to) {
        return num;
    }
    let from_factor = get_unit_def(&norm_from).map(|d| d.factor).unwrap_or(1.0);
    let to_factor = get_unit_def(&norm_to).map(|d| d.factor).unwrap_or(1.0);
    (num * from_factor) / to_factor
}

pub struct IngredientUsageCost {
    pub converted_qty: f64,
    pub unit_cost: f64,
    pub total_cost: f64,
}

pub fn compute_ingredient_usage_cost(
    package_price: f64,
    package_size: f64,
    purchase_unit: &str,
    used_qty: f64,
    used_unit: Option<&str>,
) -> IngredientUsageCost {
    let safe_size = if package_size.is_finite() && package_size > 0.0 {
        package_size
    } else {
        1.0
    };
    let safe_price = if package_price.is_finite() {
        package_price
    } else {
        0.0
    };
    let effective_used_unit = used_unit.filter(|u| !u.is_empty()).unwrap_or(purchase_unit);
    let converted_qty = convert_quantity(used_qty, effective_used_unit, purchase_unit);
    let unit_cost = safe_price / safe_size;
    IngredientUsageCost {
        converted_qty,
        unit_cost,
        total_cost: converted_qty * unit_cost,
    }
}
