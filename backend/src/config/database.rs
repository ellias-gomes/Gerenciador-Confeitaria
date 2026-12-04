use std::collections::HashMap;
use std::fs;
use std::ops::{Deref, DerefMut};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex};

use chrono::{Duration, Utc};
use rand::RngCore;
use rusqlite::{params, Connection, OptionalExtension, Row};

use crate::config::env::Env;
use crate::models::{
    Customer, Ingredient, OrderItemRow, OrderRow, PriceHistoryRow, RecipeRow, SafeUser,
    SimulationRow, TeamRow, UserRow,
};

struct PoolInner {
    conns: Vec<Connection>,
    total_created: usize,
    max_size: usize,
    is_memory: bool,
    path: String,
}

#[derive(Clone)]
pub struct DbPool {
    inner: Arc<(Mutex<PoolInner>, Condvar)>,
}

pub struct DbConn {
    conn: Option<Connection>,
    pool: DbPool,
}

impl Deref for DbConn {
    type Target = Connection;
    fn deref(&self) -> &Self::Target {
        self.conn.as_ref().expect("DbConn already returned")
    }
}

impl DerefMut for DbConn {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.conn.as_mut().expect("DbConn already returned")
    }
}

impl Drop for DbConn {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            let (lock, cvar) = &*self.pool.inner;
            if let Ok(mut guard) = lock.lock() {
                guard.conns.push(conn);
                cvar.notify_one();
            }
        }
    }
}

fn configure_sqlite_conn(conn: &Connection, is_memory: bool) -> rusqlite::Result<()> {
    if !is_memory {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
    }
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.pragma_update(None, "busy_timeout", 5000)?;
    conn.pragma_update(None, "temp_store", "MEMORY")?;
    conn.pragma_update(None, "cache_size", -16000)?;
    Ok(())
}

impl DbPool {
    fn open_new(path: &str, is_memory: bool) -> Result<Connection, String> {
        let conn = if is_memory {
            Connection::open_in_memory()
        } else {
            Connection::open(path)
        }
        .map_err(|e| format!("Falha ao abrir conexão SQLite: {e}"))?;
        configure_sqlite_conn(&conn, is_memory)
            .map_err(|e| format!("Falha ao configurar SQLite: {e}"))?;
        Ok(conn)
    }

    pub fn new(path: &str, is_memory: bool, max_size: usize) -> Result<Self, String> {
        let initial = Self::open_new(path, is_memory)?;
        Ok(Self {
            inner: Arc::new((
                Mutex::new(PoolInner {
                    conns: vec![initial],
                    total_created: 1,
                    max_size: max_size.max(1),
                    is_memory,
                    path: path.to_string(),
                }),
                Condvar::new(),
            )),
        })
    }

    pub fn get(&self) -> Result<DbConn, crate::error::AppError> {
        let (lock, cvar) = &*self.inner;
        let mut guard = lock
            .lock()
            .map_err(|_| crate::error::AppError::internal("Pool SQLite corrompido"))?;

        loop {
            if let Some(conn) = guard.conns.pop() {
                return Ok(DbConn {
                    conn: Some(conn),
                    pool: self.clone(),
                });
            }
            if guard.total_created < guard.max_size {
                guard.total_created += 1;
                let path = guard.path.clone();
                let is_memory = guard.is_memory;
                drop(guard);

                match Self::open_new(&path, is_memory) {
                    Ok(conn) => {
                        return Ok(DbConn {
                            conn: Some(conn),
                            pool: self.clone(),
                        });
                    }
                    Err(e) => {
                        if let Ok(mut g) = lock.lock() {
                            g.total_created = g.total_created.saturating_sub(1);
                            cvar.notify_one();
                        }
                        return Err(crate::error::AppError::internal(e));
                    }
                }
            }
            guard = cvar
                .wait(guard)
                .map_err(|_| crate::error::AppError::internal("Pool SQLite corrompido"))?;
        }
    }
}

pub fn generate_invite_code(conn: &Connection) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let mut rng = rand::thread_rng();
    for _ in 0..20 {
        let mut bytes = [0u8; 6];
        rng.fill_bytes(&mut bytes);
        let mut code = String::from("DOCE-");
        for &b in &bytes[..4] {
            code.push(ALPHABET[(b as usize) % ALPHABET.len()] as char);
        }
        let exists: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM teams WHERE invite_code = ?1",
                params![&code],
                |r| r.get(0),
            )
            .optional()
            .unwrap_or(None);
        if exists.is_none() {
            return code;
        }
    }
    let mut fallback = [0u8; 3];
    rng.fill_bytes(&mut fallback);
    format!(
        "DOCE-{:02X}{:02X}{:02X}",
        fallback[0], fallback[1], fallback[2]
    )
}

fn create_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS teams (
          id INTEGER PRIMARY KEY AUTOINCREMENT,
          name TEXT NOT NULL,
          invite_code TEXT NOT NULL UNIQUE,
          default_join_role TEXT NOT NULL CHECK(default_join_role IN ('confeiteira', 'atendente', 'visualizador')) DEFAULT 'visualizador',
          created_by INTEGER,
          created_at TEXT NOT NULL DEFAULT (datetime('now', 'localtime')),
          updated_at TEXT NOT NULL DEFAULT (datetime('now', 'localtime'))
        );

        CREATE TABLE IF NOT EXISTS users (
          id INTEGER PRIMARY KEY AUTOINCREMENT,
          team_id INTEGER NOT NULL DEFAULT 1 REFERENCES teams(id) ON DELETE CASCADE,
          name TEXT NOT NULL,
          email TEXT NOT NULL UNIQUE,
          password_hash TEXT NOT NULL,
          role TEXT NOT NULL CHECK(role IN ('admin', 'confeiteira', 'atendente', 'visualizador')) DEFAULT 'visualizador',
          phone TEXT DEFAULT '',
          active INTEGER NOT NULL DEFAULT 1,
          created_at TEXT NOT NULL DEFAULT (datetime('now', 'localtime')),
          updated_at TEXT NOT NULL DEFAULT (datetime('now', 'localtime'))
        );

        CREATE TABLE IF NOT EXISTS settings (
          key TEXT PRIMARY KEY,
          value TEXT NOT NULL,
          updated_at TEXT NOT NULL DEFAULT (datetime('now', 'localtime'))
        );

        CREATE TABLE IF NOT EXISTS team_settings (
          team_id INTEGER NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
          key TEXT NOT NULL,
          value TEXT NOT NULL,
          updated_at TEXT NOT NULL DEFAULT (datetime('now', 'localtime')),
          PRIMARY KEY (team_id, key)
        );

        CREATE TABLE IF NOT EXISTS ingredients (
          id INTEGER PRIMARY KEY AUTOINCREMENT,
          team_id INTEGER NOT NULL DEFAULT 1 REFERENCES teams(id) ON DELETE CASCADE,
          name TEXT NOT NULL,
          category TEXT NOT NULL DEFAULT 'Ingrediente',
          kind TEXT NOT NULL CHECK(kind IN ('ingrediente', 'embalagem')) DEFAULT 'ingrediente',
          purchase_unit TEXT NOT NULL DEFAULT 'un',
          package_size REAL NOT NULL DEFAULT 1,
          current_price REAL NOT NULL DEFAULT 0,
          stock_quantity REAL NOT NULL DEFAULT 0,
          min_stock REAL NOT NULL DEFAULT 0,
          supplier TEXT DEFAULT '',
          brand TEXT DEFAULT '',
          notes TEXT DEFAULT '',
          created_by INTEGER REFERENCES users(id) ON DELETE SET NULL,
          created_at TEXT NOT NULL DEFAULT (datetime('now', 'localtime')),
          updated_at TEXT NOT NULL DEFAULT (datetime('now', 'localtime'))
        );

        CREATE TABLE IF NOT EXISTS ingredient_price_history (
          id INTEGER PRIMARY KEY AUTOINCREMENT,
          ingredient_id INTEGER NOT NULL REFERENCES ingredients(id) ON DELETE CASCADE,
          price REAL NOT NULL,
          package_size REAL NOT NULL DEFAULT 1,
          purchase_unit TEXT NOT NULL DEFAULT 'un',
          supplier TEXT DEFAULT '',
          brand TEXT DEFAULT '',
          notes TEXT DEFAULT '',
          recorded_by INTEGER REFERENCES users(id) ON DELETE SET NULL,
          recorded_at TEXT NOT NULL DEFAULT (datetime('now', 'localtime'))
        );

        CREATE TABLE IF NOT EXISTS recipes (
          id INTEGER PRIMARY KEY AUTOINCREMENT,
          team_id INTEGER NOT NULL DEFAULT 1 REFERENCES teams(id) ON DELETE CASCADE,
          name TEXT NOT NULL,
          category TEXT NOT NULL DEFAULT 'Bolo',
          description TEXT DEFAULT '',
          yield_quantity REAL NOT NULL DEFAULT 1,
          yield_unit TEXT NOT NULL DEFAULT 'un',
          prep_time_minutes INTEGER NOT NULL DEFAULT 60,
          instructions TEXT DEFAULT '',
          pricing_mode TEXT NOT NULL CHECK(pricing_mode IN ('margin', 'markup')) DEFAULT 'margin',
          target_margin_pct REAL DEFAULT NULL,
          markup_factor REAL NOT NULL DEFAULT 2.2,
          indirect_cost_pct REAL DEFAULT NULL,
          extra_cost REAL NOT NULL DEFAULT 0,
          sale_price REAL DEFAULT 0,
          active INTEGER NOT NULL DEFAULT 1,
          created_by INTEGER REFERENCES users(id) ON DELETE SET NULL,
          created_at TEXT NOT NULL DEFAULT (datetime('now', 'localtime')),
          updated_at TEXT NOT NULL DEFAULT (datetime('now', 'localtime'))
        );

        CREATE TABLE IF NOT EXISTS recipe_items (
          id INTEGER PRIMARY KEY AUTOINCREMENT,
          recipe_id INTEGER NOT NULL REFERENCES recipes(id) ON DELETE CASCADE,
          ingredient_id INTEGER NOT NULL REFERENCES ingredients(id) ON DELETE RESTRICT,
          quantity REAL NOT NULL,
          unit TEXT NOT NULL,
          notes TEXT DEFAULT ''
        );

        CREATE TABLE IF NOT EXISTS customers (
          id INTEGER PRIMARY KEY AUTOINCREMENT,
          team_id INTEGER NOT NULL DEFAULT 1 REFERENCES teams(id) ON DELETE CASCADE,
          name TEXT NOT NULL,
          phone TEXT NOT NULL,
          whatsapp TEXT DEFAULT '',
          email TEXT DEFAULT '',
          address TEXT DEFAULT '',
          neighborhood TEXT DEFAULT '',
          reference_point TEXT DEFAULT '',
          notes TEXT DEFAULT '',
          created_by INTEGER REFERENCES users(id) ON DELETE SET NULL,
          created_at TEXT NOT NULL DEFAULT (datetime('now', 'localtime')),
          updated_at TEXT NOT NULL DEFAULT (datetime('now', 'localtime'))
        );

        CREATE TABLE IF NOT EXISTS orders (
          id INTEGER PRIMARY KEY AUTOINCREMENT,
          team_id INTEGER NOT NULL DEFAULT 1 REFERENCES teams(id) ON DELETE CASCADE,
          order_code TEXT NOT NULL,
          customer_id INTEGER REFERENCES customers(id) ON DELETE SET NULL,
          customer_name TEXT NOT NULL,
          customer_phone TEXT NOT NULL,
          customer_address TEXT DEFAULT '',
          delivery_date TEXT NOT NULL,
          delivery_time TEXT DEFAULT '14:00',
          delivery_type TEXT NOT NULL CHECK(delivery_type IN ('retirada', 'entrega')) DEFAULT 'retirada',
          delivery_fee REAL NOT NULL DEFAULT 0,
          discount REAL NOT NULL DEFAULT 0,
          deposit_paid REAL NOT NULL DEFAULT 0,
          payment_method TEXT DEFAULT 'Pix',
          payment_status TEXT NOT NULL CHECK(payment_status IN ('pendente', 'sinal_pago', 'pago')) DEFAULT 'pendente',
          status TEXT NOT NULL CHECK(status IN ('orcamento', 'confirmado', 'em_producao', 'pronto', 'entregue', 'cancelado')) DEFAULT 'orcamento',
          theme_description TEXT DEFAULT '',
          flavor_notes TEXT DEFAULT '',
          allergy_notes TEXT DEFAULT '',
          general_notes TEXT DEFAULT '',
          total_cost REAL NOT NULL DEFAULT 0,
          total_amount REAL NOT NULL DEFAULT 0,
          created_by INTEGER REFERENCES users(id) ON DELETE SET NULL,
          created_at TEXT NOT NULL DEFAULT (datetime('now', 'localtime')),
          updated_at TEXT NOT NULL DEFAULT (datetime('now', 'localtime')),
          UNIQUE(team_id, order_code)
        );

        CREATE TABLE IF NOT EXISTS order_items (
          id INTEGER PRIMARY KEY AUTOINCREMENT,
          order_id INTEGER NOT NULL REFERENCES orders(id) ON DELETE CASCADE,
          recipe_id INTEGER REFERENCES recipes(id) ON DELETE SET NULL,
          item_name TEXT NOT NULL,
          quantity REAL NOT NULL DEFAULT 1,
          unit_price REAL NOT NULL DEFAULT 0,
          unit_cost REAL NOT NULL DEFAULT 0,
          notes TEXT DEFAULT ''
        );

        CREATE TABLE IF NOT EXISTS simulations (
          id INTEGER PRIMARY KEY AUTOINCREMENT,
          team_id INTEGER NOT NULL DEFAULT 1 REFERENCES teams(id) ON DELETE CASCADE,
          title TEXT NOT NULL,
          payload_json TEXT NOT NULL,
          total_ingredients_cost REAL NOT NULL DEFAULT 0,
          total_services_cost REAL NOT NULL DEFAULT 0,
          total_estimated_spend REAL NOT NULL DEFAULT 0,
          created_by INTEGER REFERENCES users(id) ON DELETE SET NULL,
          created_at TEXT NOT NULL DEFAULT (datetime('now', 'localtime'))
        );

        CREATE INDEX IF NOT EXISTS idx_price_history_ing ON ingredient_price_history(ingredient_id, recorded_at);
        CREATE INDEX IF NOT EXISTS idx_recipe_items_recipe ON recipe_items(recipe_id);
        CREATE INDEX IF NOT EXISTS idx_orders_delivery_date ON orders(delivery_date, status);
        CREATE INDEX IF NOT EXISTS idx_order_items_order ON order_items(order_id);
        "#,
    )
}

fn ensure_column(conn: &Connection, table: &str, column: &str, definition: &str) -> rusqlite::Result<()> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let cols: Vec<String> = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .filter_map(Result::ok)
        .collect();
    if !cols.iter().any(|c| c == column) {
        conn.execute_batch(&format!(
            "ALTER TABLE {table} ADD COLUMN {column} {definition}"
        ))?;
    }
    Ok(())
}

pub fn seed_team_settings(conn: &Connection, team_id: i64, bakery_name: &str) -> rusqlite::Result<()> {
    let defaults = [
        ("bakery_name", bakery_name),
        ("labor_hour_rate", "22.00"),
        ("default_indirect_cost_pct", "10"),
        ("default_profit_margin_pct", "40"),
        ("card_fee_pct", "3.5"),
        ("daily_order_limit", "8"),
        (
            "whatsapp_greeting",
            "Olá! Segue o resumo do seu pedido na nossa confeitaria:",
        ),
    ];

    let mut stmt = conn.prepare(
        "INSERT INTO team_settings (team_id, key, value) VALUES (?1, ?2, ?3)
         ON CONFLICT(team_id, key) DO NOTHING",
    )?;
    for (key, value) in defaults {
        stmt.execute(params![team_id, key, value])?;
    }
    Ok(())
}

fn migrate_schema(conn: &Connection, env: &Env) -> rusqlite::Result<()> {
    let team_count: i64 = conn.query_row("SELECT COUNT(*) FROM teams", [], |r| r.get(0))?;
    if team_count == 0 {
        let code = generate_invite_code(conn);
        conn.execute(
            "INSERT INTO teams (id, name, invite_code, default_join_role)
             VALUES (1, ?1, ?2, 'visualizador')",
            params![&env.bakery_name, &code],
        )?;
    }

    for table in [
        "users",
        "ingredients",
        "recipes",
        "customers",
        "orders",
        "simulations",
    ] {
        ensure_column(conn, table, "team_id", "INTEGER NOT NULL DEFAULT 1")?;
    }

    conn.execute_batch(
        r#"
        CREATE INDEX IF NOT EXISTS idx_users_team ON users(team_id);
        CREATE INDEX IF NOT EXISTS idx_ingredients_team ON ingredients(team_id);
        CREATE INDEX IF NOT EXISTS idx_recipes_team ON recipes(team_id);
        CREATE INDEX IF NOT EXISTS idx_customers_team ON customers(team_id);
        CREATE INDEX IF NOT EXISTS idx_orders_team ON orders(team_id);
        CREATE INDEX IF NOT EXISTS idx_simulations_team ON simulations(team_id);

        INSERT OR IGNORE INTO team_settings (team_id, key, value, updated_at)
        SELECT 1, key, value, updated_at FROM settings;
        "#,
    )?;

    Ok(())
}

struct SampleHistory {
    price: f64,
    days_ago: i64,
    supplier: &'static str,
}

struct SampleIngredient {
    name: &'static str,
    category: &'static str,
    kind: &'static str,
    purchase_unit: &'static str,
    package_size: f64,
    current_price: f64,
    stock_quantity: f64,
    min_stock: f64,
    supplier: &'static str,
    brand: &'static str,
    notes: &'static str,
    history: &'static [SampleHistory],
}

fn seed_defaults(conn: &Connection, env: &Env, seed_demo_data: bool) -> rusqlite::Result<()> {
    let default_settings = [
        ("bakery_name", env.bakery_name.as_str()),
        ("labor_hour_rate", "22.00"),
        ("default_indirect_cost_pct", "10"),
        ("default_profit_margin_pct", "40"),
        ("card_fee_pct", "3.5"),
        ("daily_order_limit", "8"),
        (
            "whatsapp_greeting",
            "Olá! Segue o resumo do seu pedido na nossa confeitaria:",
        ),
    ];

    {
        let mut upsert = conn.prepare(
            "INSERT INTO settings (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO NOTHING",
        )?;
        for (key, value) in default_settings {
            upsert.execute(params![key, value])?;
        }
    }

    seed_team_settings(conn, 1, &env.bakery_name)?;

    let users_count: i64 = conn.query_row("SELECT COUNT(*) FROM users", [], |r| r.get(0))?;
    let admin_id: Option<i64> = if users_count == 0 {
        let cost = if env.node_env == "test" { 4 } else { 10 };
        let hash = bcrypt::hash(&env.admin_password, cost).expect("Falha ao gerar hash bcrypt");
        conn.execute(
            "INSERT INTO users (team_id, name, email, password_hash, role, phone, active)
             VALUES (1, ?1, ?2, ?3, 'admin', '', 1)",
            params![&env.admin_name, env.admin_email.to_lowercase(), hash],
        )?;
        Some(conn.last_insert_rowid())
    } else {
        conn.query_row(
            "SELECT id FROM users WHERE role = 'admin' LIMIT 1",
            [],
            |r| r.get(0),
        )
        .optional()?
    };

    if !seed_demo_data {
        return Ok(());
    }

    let ingredients_count: i64 =
        conn.query_row("SELECT COUNT(*) FROM ingredients", [], |r| r.get(0))?;
    if ingredients_count > 0 {
        return Ok(());
    }

    let sample_ingredients = [
        SampleIngredient {
            name: "Leite Condensado Integral",
            category: "Laticínios",
            kind: "ingrediente",
            purchase_unit: "g",
            package_size: 395.0,
            current_price: 6.49,
            stock_quantity: 2370.0,
            min_stock: 1185.0,
            supplier: "Atacadão Doce Lar",
            brand: "Moça / Piracanjuba",
            notes: "Caixinha 395g (8% gordura)",
            history: &[
                SampleHistory { price: 5.49, days_ago: 45, supplier: "Atacadão Doce Lar" },
                SampleHistory { price: 5.89, days_ago: 25, supplier: "Supermercado Central" },
                SampleHistory { price: 6.19, days_ago: 10, supplier: "Atacadão Doce Lar" },
                SampleHistory { price: 6.49, days_ago: 1, supplier: "Atacadão Doce Lar" },
            ],
        },
        SampleIngredient {
            name: "Creme de Leite UHT 20%",
            category: "Laticínios",
            kind: "ingrediente",
            purchase_unit: "g",
            package_size: 200.0,
            current_price: 3.79,
            stock_quantity: 1200.0,
            min_stock: 600.0,
            supplier: "Atacadão Doce Lar",
            brand: "Italac",
            notes: "Caixinha 200g",
            history: &[
                SampleHistory { price: 3.99, days_ago: 40, supplier: "Supermercado Central" },
                SampleHistory { price: 3.85, days_ago: 15, supplier: "Atacadão Doce Lar" },
                SampleHistory { price: 3.79, days_ago: 2, supplier: "Atacadão Doce Lar" },
            ],
        },
        SampleIngredient {
            name: "Chocolate em Pó 50% Cacau",
            category: "Chocolates",
            kind: "ingrediente",
            purchase_unit: "g",
            package_size: 500.0,
            current_price: 26.90,
            stock_quantity: 1000.0,
            min_stock: 500.0,
            supplier: "Casa da Confeiteira",
            brand: "Melken / Sicao",
            notes: "Pacote 500g",
            history: &[
                SampleHistory { price: 22.50, days_ago: 50, supplier: "Casa da Confeiteira" },
                SampleHistory { price: 24.90, days_ago: 20, supplier: "Casa da Confeiteira" },
                SampleHistory { price: 26.90, days_ago: 3, supplier: "Casa da Confeiteira" },
            ],
        },
        SampleIngredient {
            name: "Manteiga Sem Sal Extra",
            category: "Laticínios",
            kind: "ingrediente",
            purchase_unit: "g",
            package_size: 200.0,
            current_price: 11.90,
            stock_quantity: 600.0,
            min_stock: 400.0,
            supplier: "Supermercado Central",
            brand: "Itambé",
            notes: "Tablete 200g",
            history: &[
                SampleHistory { price: 11.50, days_ago: 35, supplier: "Supermercado Central" },
                SampleHistory { price: 11.80, days_ago: 14, supplier: "Atacadão Doce Lar" },
                SampleHistory { price: 11.90, days_ago: 2, supplier: "Supermercado Central" },
            ],
        },
        SampleIngredient {
            name: "Farinha de Trigo Tipo 1",
            category: "Secos",
            kind: "ingrediente",
            purchase_unit: "kg",
            package_size: 1.0,
            current_price: 5.40,
            stock_quantity: 4.0,
            min_stock: 2.0,
            supplier: "Atacadão Doce Lar",
            brand: "Dona Benta",
            notes: "Pacote 1kg",
            history: &[
                SampleHistory { price: 5.90, days_ago: 40, supplier: "Supermercado Central" },
                SampleHistory { price: 5.60, days_ago: 18, supplier: "Atacadão Doce Lar" },
                SampleHistory { price: 5.40, days_ago: 4, supplier: "Atacadão Doce Lar" },
            ],
        },
        SampleIngredient {
            name: "Açúcar Refinado",
            category: "Secos",
            kind: "ingrediente",
            purchase_unit: "kg",
            package_size: 1.0,
            current_price: 4.80,
            stock_quantity: 5.0,
            min_stock: 2.0,
            supplier: "Atacadão Doce Lar",
            brand: "União",
            notes: "Pacote 1kg",
            history: &[
                SampleHistory { price: 4.75, days_ago: 30, supplier: "Atacadão Doce Lar" },
                SampleHistory { price: 4.80, days_ago: 5, supplier: "Atacadão Doce Lar" },
            ],
        },
        SampleIngredient {
            name: "Ovos Brancos Grandes",
            category: "Ovos e Frescos",
            kind: "ingrediente",
            purchase_unit: "un",
            package_size: 30.0,
            current_price: 21.00,
            stock_quantity: 30.0,
            min_stock: 12.0,
            supplier: "Granja Bom Ovo",
            brand: "Pente 30 un",
            notes: "Pente com 30 unidades",
            history: &[
                SampleHistory { price: 18.50, days_ago: 35, supplier: "Granja Bom Ovo" },
                SampleHistory { price: 19.90, days_ago: 15, supplier: "Supermercado Central" },
                SampleHistory { price: 21.00, days_ago: 1, supplier: "Granja Bom Ovo" },
            ],
        },
        SampleIngredient {
            name: "Granulado Belga ao Leite",
            category: "Confeitos",
            kind: "ingrediente",
            purchase_unit: "g",
            package_size: 400.0,
            current_price: 19.50,
            stock_quantity: 800.0,
            min_stock: 400.0,
            supplier: "Casa da Confeiteira",
            brand: "Callebaut / Sicao",
            notes: "Pacote 400g",
            history: &[
                SampleHistory { price: 18.00, days_ago: 30, supplier: "Casa da Confeiteira" },
                SampleHistory { price: 19.50, days_ago: 4, supplier: "Casa da Confeiteira" },
            ],
        },
        SampleIngredient {
            name: "Forminha nº 4 Kraft/Branca",
            category: "Embalagens",
            kind: "embalagem",
            purchase_unit: "un",
            package_size: 100.0,
            current_price: 7.50,
            stock_quantity: 300.0,
            min_stock: 100.0,
            supplier: "Casa das Embalagens",
            brand: "Ultrafest",
            notes: "Pacote com 100 forminhas",
            history: &[
                SampleHistory { price: 7.20, days_ago: 25, supplier: "Casa das Embalagens" },
                SampleHistory { price: 7.50, days_ago: 3, supplier: "Casa das Embalagens" },
            ],
        },
        SampleIngredient {
            name: "Caixa para Bolo 25cm c/ Visor",
            category: "Embalagens",
            kind: "embalagem",
            purchase_unit: "un",
            package_size: 10.0,
            current_price: 38.00,
            stock_quantity: 12.0,
            min_stock: 5.0,
            supplier: "Casa das Embalagens",
            brand: "Ideia Embalagens",
            notes: "Pacote com 10 caixas",
            history: &[
                SampleHistory { price: 36.00, days_ago: 30, supplier: "Casa das Embalagens" },
                SampleHistory { price: 38.00, days_ago: 6, supplier: "Casa das Embalagens" },
            ],
        },
    ];

    let now = Utc::now();
    let mut ingredient_ids: HashMap<&str, i64> = HashMap::new();

    for ing in &sample_ingredients {
        conn.execute(
            "INSERT INTO ingredients (
              name, category, kind, purchase_unit, package_size, current_price,
              stock_quantity, min_stock, supplier, brand, notes, created_by
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                ing.name,
                ing.category,
                ing.kind,
                ing.purchase_unit,
                ing.package_size,
                ing.current_price,
                ing.stock_quantity,
                ing.min_stock,
                ing.supplier,
                ing.brand,
                ing.notes,
                admin_id
            ],
        )?;
        let id = conn.last_insert_rowid();
        ingredient_ids.insert(ing.name, id);

        for h in ing.history {
            let date_str = (now - Duration::days(h.days_ago))
                .format("%Y-%m-%d %H:%M:%S")
                .to_string();
            conn.execute(
                "INSERT INTO ingredient_price_history (
                  ingredient_id, price, package_size, purchase_unit, supplier, brand, notes, recorded_by, recorded_at
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    id,
                    h.price,
                    ing.package_size,
                    ing.purchase_unit,
                    h.supplier,
                    ing.brand,
                    "Registro histórico",
                    admin_id,
                    date_str
                ],
            )?;
        }
    }

    conn.execute(
        "INSERT INTO recipes (
          name, category, description, yield_quantity, yield_unit, prep_time_minutes,
          instructions, pricing_mode, target_margin_pct, markup_factor, indirect_cost_pct,
          extra_cost, sale_price, created_by
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        params![
            "Brigadeiro Gourmet Tradicional",
            "Docinho",
            "Brigadeiro cremoso enrolado de 18g com granulado nobre.",
            25.0,
            "un",
            45,
            "1. Misturar leite condensado, creme de leite, chocolate 50% e manteiga em fogo médio.\n2. Mexer até ponto de enrolar (soltando do fundo da panela).\n3. Descansar 6h em plástico filme, bolear 18g e passar no granulado.",
            "margin",
            40.0,
            2.2,
            10.0,
            0.0,
            85.00,
            admin_id
        ],
    )?;
    let brigadeiro_id = conn.last_insert_rowid();

    let brigadeiro_items = [
        ("Leite Condensado Integral", 395.0, "g", "1 caixinha"),
        ("Creme de Leite UHT 20%", 100.0, "g", "1/2 caixinha"),
        ("Chocolate em Pó 50% Cacau", 45.0, "g", "3 colheres de sopa cheias"),
        ("Manteiga Sem Sal Extra", 15.0, "g", "1 colher de sopa rasa"),
        ("Granulado Belga ao Leite", 120.0, "g", "Para finalizar"),
        ("Forminha nº 4 Kraft/Branca", 25.0, "un", "1 por unidade"),
    ];
    for (name, qty, unit, notes) in brigadeiro_items {
        conn.execute(
            "INSERT INTO recipe_items (recipe_id, ingredient_id, quantity, unit, notes)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![brigadeiro_id, ingredient_ids[name], qty, unit, notes],
        )?;
    }

    conn.execute(
        "INSERT INTO recipes (
          name, category, description, yield_quantity, yield_unit, prep_time_minutes,
          instructions, pricing_mode, target_margin_pct, markup_factor, indirect_cost_pct,
          extra_cost, sale_price, created_by
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        params![
            "Bolo Vulcão de Chocolate (Aro 20cm)",
            "Bolo",
            "Massa fofinha de chocolate com cobertura generosa de brigadeiro cremoso.",
            1.0,
            "bolo",
            75,
            "1. Bater ovos, açúcar e manteiga.\n2. Intercalar farinha e chocolate 50% com água morna.\n3. Assar a 180°C por 35 minutos.\n4. Cobrir com brigadeiro cremoso no centro.",
            "margin",
            40.0,
            2.2,
            10.0,
            0.0,
            95.00,
            admin_id
        ],
    )?;
    let bolo_id = conn.last_insert_rowid();

    let bolo_items = [
        ("Ovos Brancos Grandes", 3.0, "un", "Temperatura ambiente"),
        ("Açúcar Refinado", 250.0, "g", ""),
        ("Farinha de Trigo Tipo 1", 240.0, "g", "Peneirada"),
        ("Chocolate em Pó 50% Cacau", 90.0, "g", "Massa + cobertura"),
        ("Manteiga Sem Sal Extra", 80.0, "g", ""),
        ("Leite Condensado Integral", 395.0, "g", "Cobertura vulcão"),
        ("Creme de Leite UHT 20%", 200.0, "g", "Cobertura vulcão"),
        ("Caixa para Bolo 25cm c/ Visor", 1.0, "un", "Embalagem de entrega"),
    ];
    for (name, qty, unit, notes) in bolo_items {
        conn.execute(
            "INSERT INTO recipe_items (recipe_id, ingredient_id, quantity, unit, notes)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![bolo_id, ingredient_ids[name], qty, unit, notes],
        )?;
    }

    conn.execute(
        "INSERT INTO customers (name, phone, whatsapp, email, address, neighborhood, reference_point, notes, created_by)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            "Mariana Souza",
            "(11) 99876-5432",
            "5511998765432",
            "mariana@exemplo.com",
            "Rua das Flores, 145 - Apto 22",
            "Centro",
            "Próximo à praça matriz",
            "Prefere doces menos doces (chocolate 50%)",
            admin_id
        ],
    )?;
    let customer_id = conn.last_insert_rowid();

    let tomorrow = (now + Duration::days(2)).format("%Y-%m-%d").to_string();
    conn.execute(
        "INSERT INTO orders (
          order_code, customer_id, customer_name, customer_phone, customer_address,
          delivery_date, delivery_time, delivery_type, delivery_fee, discount,
          deposit_paid, payment_method, payment_status, status, theme_description,
          flavor_notes, allergy_notes, general_notes, total_cost, total_amount, created_by
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21)",
        params![
            "PED-0001",
            customer_id,
            "Mariana Souza",
            "(11) 99876-5432",
            "Rua das Flores, 145 - Apto 22, Centro",
            tomorrow,
            "16:00",
            "entrega",
            12.00,
            0.0,
            90.00,
            "Pix",
            "sinal_pago",
            "confirmado",
            "Aniversário intimista - Laço dourado na caixa e tag \"Parabéns!\"",
            "Bolo Vulcão Chocolate + 25 Brigadeiros Gourmet",
            "Sem restrições informadas",
            "Confirmar saída da entrega 30 min antes via WhatsApp",
            76.50,
            192.00,
            admin_id
        ],
    )?;
    let order_id = conn.last_insert_rowid();

    conn.execute(
        "INSERT INTO order_items (order_id, recipe_id, item_name, quantity, unit_price, unit_cost, notes)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            order_id,
            bolo_id,
            "Bolo Vulcão de Chocolate (Aro 20cm)",
            1.0,
            95.00,
            44.50,
            "Com laço dourado"
        ],
    )?;
    conn.execute(
        "INSERT INTO order_items (order_id, recipe_id, item_name, quantity, unit_price, unit_cost, notes)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            order_id,
            brigadeiro_id,
            "Brigadeiro Gourmet Tradicional (lote 25 un)",
            1.0,
            85.00,
            32.00,
            "Forminhas kraft"
        ],
    )?;

    Ok(())
}

pub fn init_database(
    env: &Env,
    custom_path: Option<&str>,
    seed_demo_data: bool,
) -> Result<DbPool, String> {
    let target_path = custom_path.unwrap_or(&env.db_path);
    let is_memory = target_path == ":memory:";

    if !is_memory {
        if let Some(parent) = Path::new(target_path).parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("Falha ao criar diretório do banco: {e}"))?;
            }
        }
    }

    let max_size = if is_memory { 1 } else { 16 };
    let pool = DbPool::new(target_path, is_memory, max_size)?;

    {
        let conn = pool
            .get()
            .map_err(|e| format!("Falha ao abrir conexão SQLite: {}", e.message))?;
        create_schema(&conn).map_err(|e| format!("Falha ao criar schema SQLite: {e}"))?;
        migrate_schema(&conn, env).map_err(|e| format!("Falha na migração SQLite: {e}"))?;
        seed_defaults(&conn, env, seed_demo_data)
            .map_err(|e| format!("Falha ao popular dados iniciais: {e}"))?;
    }

    Ok(pool)
}

pub fn get_settings_map(conn: &Connection, team_id: i64) -> rusqlite::Result<HashMap<String, String>> {
    let mut map = HashMap::new();
    {
        let mut stmt =
            conn.prepare_cached("SELECT key, value FROM team_settings WHERE team_id = ?1")?;
        let rows = stmt.query_map(params![team_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (k, v) = row?;
            map.insert(k, v);
        }
    }
    if map.is_empty() && team_id == 1 {
        let mut stmt = conn.prepare_cached("SELECT key, value FROM settings")?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (k, v) = row?;
            map.insert(k, v);
        }
    }
    Ok(map)
}

// ---------- Shared Row Mappers ----------

pub fn row_to_user(row: &Row) -> rusqlite::Result<UserRow> {
    Ok(UserRow {
        id: row.get("id")?,
        team_id: row.get("team_id")?,
        name: row.get("name")?,
        email: row.get("email")?,
        password_hash: row.get("password_hash")?,
        role: row.get("role")?,
        phone: row.get::<_, Option<String>>("phone")?.unwrap_or_default(),
        active: row.get("active")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
    })
}

pub fn row_to_safe_user(row: &Row, include_updated: bool) -> rusqlite::Result<SafeUser> {
    Ok(SafeUser {
        id: row.get("id")?,
        team_id: row.get("team_id")?,
        name: row.get("name")?,
        email: row.get("email")?,
        role: row.get("role")?,
        phone: row.get::<_, Option<String>>("phone")?.unwrap_or_default(),
        active: row.get("active")?,
        created_at: row.get("created_at")?,
        updated_at: if include_updated {
            Some(row.get("updated_at")?)
        } else {
            None
        },
    })
}

pub fn row_to_team(row: &Row) -> rusqlite::Result<TeamRow> {
    Ok(TeamRow {
        id: row.get("id")?,
        name: row.get("name")?,
        invite_code: row.get("invite_code")?,
        default_join_role: row.get("default_join_role")?,
        created_at: row.get("created_at")?,
    })
}

pub fn row_to_ingredient(row: &Row) -> rusqlite::Result<Ingredient> {
    Ok(Ingredient {
        id: row.get("id")?,
        team_id: row.get("team_id")?,
        name: row.get("name")?,
        category: row.get("category")?,
        kind: row.get("kind")?,
        purchase_unit: row.get("purchase_unit")?,
        package_size: row.get("package_size")?,
        current_price: row.get("current_price")?,
        stock_quantity: row.get("stock_quantity")?,
        min_stock: row.get("min_stock")?,
        supplier: row.get::<_, Option<String>>("supplier")?.unwrap_or_default(),
        brand: row.get::<_, Option<String>>("brand")?.unwrap_or_default(),
        notes: row.get::<_, Option<String>>("notes")?.unwrap_or_default(),
        created_by: row.get("created_by")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
    })
}

pub fn row_to_price_history(row: &Row) -> rusqlite::Result<PriceHistoryRow> {
    Ok(PriceHistoryRow {
        id: row.get("id")?,
        ingredient_id: row.get("ingredient_id")?,
        price: row.get("price")?,
        package_size: row.get("package_size")?,
        purchase_unit: row.get("purchase_unit")?,
        supplier: row.get::<_, Option<String>>("supplier")?.unwrap_or_default(),
        brand: row.get::<_, Option<String>>("brand")?.unwrap_or_default(),
        notes: row.get::<_, Option<String>>("notes")?.unwrap_or_default(),
        recorded_by: row.get("recorded_by")?,
        recorded_at: row.get("recorded_at")?,
    })
}

pub fn row_to_recipe(row: &Row) -> rusqlite::Result<RecipeRow> {
    Ok(RecipeRow {
        id: row.get("id")?,
        team_id: row.get("team_id")?,
        name: row.get("name")?,
        category: row.get("category")?,
        description: row
            .get::<_, Option<String>>("description")?
            .unwrap_or_default(),
        yield_quantity: row.get("yield_quantity")?,
        yield_unit: row.get("yield_unit")?,
        prep_time_minutes: row.get("prep_time_minutes")?,
        instructions: row
            .get::<_, Option<String>>("instructions")?
            .unwrap_or_default(),
        pricing_mode: row.get("pricing_mode")?,
        target_margin_pct: row.get("target_margin_pct")?,
        markup_factor: row.get("markup_factor")?,
        indirect_cost_pct: row.get("indirect_cost_pct")?,
        extra_cost: row.get("extra_cost")?,
        sale_price: row.get::<_, Option<f64>>("sale_price")?.unwrap_or(0.0),
        active: row.get("active")?,
        created_by: row.get("created_by")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
    })
}

pub fn row_to_customer(row: &Row) -> rusqlite::Result<Customer> {
    Ok(Customer {
        id: row.get("id")?,
        team_id: row.get("team_id")?,
        name: row.get("name")?,
        phone: row.get("phone")?,
        whatsapp: row.get::<_, Option<String>>("whatsapp")?.unwrap_or_default(),
        email: row.get::<_, Option<String>>("email")?.unwrap_or_default(),
        address: row.get::<_, Option<String>>("address")?.unwrap_or_default(),
        neighborhood: row
            .get::<_, Option<String>>("neighborhood")?
            .unwrap_or_default(),
        reference_point: row
            .get::<_, Option<String>>("reference_point")?
            .unwrap_or_default(),
        notes: row.get::<_, Option<String>>("notes")?.unwrap_or_default(),
        created_by: row.get("created_by")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
    })
}

pub fn row_to_order(row: &Row) -> rusqlite::Result<OrderRow> {
    Ok(OrderRow {
        id: row.get("id")?,
        team_id: row.get("team_id")?,
        order_code: row.get("order_code")?,
        customer_id: row.get("customer_id")?,
        customer_name: row.get("customer_name")?,
        customer_phone: row.get("customer_phone")?,
        customer_address: row
            .get::<_, Option<String>>("customer_address")?
            .unwrap_or_default(),
        delivery_date: row.get("delivery_date")?,
        delivery_time: row
            .get::<_, Option<String>>("delivery_time")?
            .unwrap_or_else(|| "14:00".to_string()),
        delivery_type: row.get("delivery_type")?,
        delivery_fee: row.get("delivery_fee")?,
        discount: row.get("discount")?,
        deposit_paid: row.get("deposit_paid")?,
        payment_method: row
            .get::<_, Option<String>>("payment_method")?
            .unwrap_or_else(|| "Pix".to_string()),
        payment_status: row.get("payment_status")?,
        status: row.get("status")?,
        theme_description: row
            .get::<_, Option<String>>("theme_description")?
            .unwrap_or_default(),
        flavor_notes: row
            .get::<_, Option<String>>("flavor_notes")?
            .unwrap_or_default(),
        allergy_notes: row
            .get::<_, Option<String>>("allergy_notes")?
            .unwrap_or_default(),
        general_notes: row
            .get::<_, Option<String>>("general_notes")?
            .unwrap_or_default(),
        total_cost: row.get("total_cost")?,
        total_amount: row.get("total_amount")?,
        created_by: row.get("created_by")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
    })
}

pub fn row_to_order_item(row: &Row) -> rusqlite::Result<OrderItemRow> {
    Ok(OrderItemRow {
        id: row.get("id")?,
        order_id: row.get("order_id")?,
        recipe_id: row.get("recipe_id")?,
        item_name: row.get("item_name")?,
        quantity: row.get("quantity")?,
        unit_price: row.get("unit_price")?,
        unit_cost: row.get("unit_cost")?,
        notes: row.get::<_, Option<String>>("notes")?.unwrap_or_default(),
    })
}

pub fn row_to_simulation(row: &Row) -> rusqlite::Result<SimulationRow> {
    Ok(SimulationRow {
        id: row.get("id")?,
        team_id: row.get("team_id")?,
        title: row.get("title")?,
        payload_json: row.get("payload_json")?,
        total_ingredients_cost: row.get("total_ingredients_cost")?,
        total_services_cost: row.get("total_services_cost")?,
        total_estimated_spend: row.get("total_estimated_spend")?,
        created_by: row.get("created_by")?,
        created_at: row.get("created_at")?,
    })
}
