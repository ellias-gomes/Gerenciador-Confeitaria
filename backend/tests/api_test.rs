use axum::{
    body::Body,
    http::{header, Method, Request, StatusCode},
    Router,
};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

use confeitaria_backend::config::database::init_database;
use confeitaria_backend::config::env::Env;
use confeitaria_backend::create_app;

fn make_test_app() -> (Router, Env) {
    let env = Env::for_test();
    let db = init_database(&env, Some(":memory:"), false).expect("init_database failed");
    let app = create_app(db, env.clone(), None);
    (app, env)
}

async fn req(
    app: &Router,
    method: Method,
    path: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(path);
    if let Some(tok) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {tok}"));
    }
    let request = if let Some(b) = body {
        builder
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(b.to_string()))
            .unwrap()
    } else {
        builder.body(Body::empty()).unwrap()
    };

    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let data: Value = if bytes.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({ "raw": String::from_utf8_lossy(&bytes) }))
    };
    (status, data)
}

#[tokio::test]
async fn full_api_integration_flow() {
    let (app, env) = make_test_app();

    // 1. GET /api/health responde ok sem autenticação
    let (status, data) = req(&app, Method::GET, "/api/health", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(data["ok"], json!(true));
    assert!(!data["bakery_name"].as_str().unwrap_or("").is_empty());

    // 404 para rota da API desconhecida
    let (status, data) = req(&app, Method::GET, "/api/nao-existe", None, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(data["error"], json!("Rota da API não encontrada."));

    // 2. Autenticação e RBAC: bloqueio anônimo, login admin e cadastro seguro
    let (status, _) = req(&app, Method::GET, "/api/ingredients", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, login_data) = req(
        &app,
        Method::POST,
        "/api/auth/login",
        None,
        Some(json!({
            "email": env.admin_email,
            "password": env.admin_password,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(login_data["user"]["role"], json!("admin"));
    let admin_token = login_data["token"].as_str().unwrap().to_string();

    let (status, reg_data) = req(
        &app,
        Method::POST,
        "/api/auth/register",
        None,
        Some(json!({
            "name": "Irmã Atendente",
            "email": "irma@confeitaria.local",
            "password": "senha123",
            "role": "admin" // tentativa de escalação deve ser ignorada
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(reg_data["user"]["role"], json!(env.default_register_role));
    let viewer_token = reg_data["token"].as_str().unwrap().to_string();
    let viewer_id = reg_data["user"]["id"].as_i64().unwrap();

    // Visualizador não pode criar insumo nem listar usuários
    let (status, _) = req(
        &app,
        Method::POST,
        "/api/ingredients",
        Some(&viewer_token),
        Some(json!({ "name": "Teste", "purchase_unit": "g", "package_size": 100, "current_price": 5 })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _) = req(&app, Method::GET, "/api/users", Some(&viewer_token), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // 3. Insumos, histórico de preços e detecção de tendência de alta
    let (status, create_ing) = req(
        &app,
        Method::POST,
        "/api/ingredients",
        Some(&admin_token),
        Some(json!({
            "name": "Açúcar Especial",
            "category": "Secos",
            "kind": "ingrediente",
            "purchase_unit": "kg",
            "package_size": 1,
            "current_price": 5.0,
            "stock_quantity": 1,
            "min_stock": 2,
            "supplier": "Mercado A"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let ing_id = create_ing["ingredient"]["id"].as_i64().unwrap();

    let (status, _) = req(
        &app,
        Method::POST,
        &format!("/api/ingredients/{ing_id}/prices"),
        Some(&admin_token),
        Some(json!({ "price": 5.5, "supplier": "Mercado B", "add_to_stock_qty": 1 })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, p2) = req(
        &app,
        Method::POST,
        &format!("/api/ingredients/{ing_id}/prices"),
        Some(&admin_token),
        Some(json!({ "price": 6.5, "supplier": "Mercado A", "add_to_stock_qty": 0 })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(p2["analysis"]["trend"], json!("subindo"));
    assert_eq!(p2["analysis"]["records_count"], json!(3));
    assert_eq!(p2["ingredient"]["stock_quantity"], json!(2.0));

    let (status, analysis_res) = req(
        &app,
        Method::GET,
        &format!("/api/ingredients/{ing_id}/analysis"),
        Some(&admin_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(analysis_res["suppliers"].as_array().unwrap().len(), 2);

    // 4. Receitas com conversão de unidades (kg <-> g) e cálculo automático de custo
    let (status, preview_res) = req(
        &app,
        Method::POST,
        "/api/recipes/preview",
        Some(&admin_token),
        Some(json!({
            "yield_quantity": 1,
            "prep_time_minutes": 30,
            "pricing_mode": "margin",
            "target_margin_pct": 40,
            "indirect_cost_pct": 10,
            "items": [{ "ingredient_id": ing_id, "quantity": 500, "unit": "g" }]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(preview_res["metrics"]["direct_cost"], json!(3.25));
    assert_eq!(preview_res["metrics"]["indirect_cost"], json!(0.33));

    let (status, rec_res) = req(
        &app,
        Method::POST,
        "/api/recipes",
        Some(&admin_token),
        Some(json!({
            "name": "Calda de Caramelo",
            "category": "Recheio",
            "yield_quantity": 1,
            "yield_unit": "lote",
            "prep_time_minutes": 30,
            "pricing_mode": "margin",
            "target_margin_pct": 40,
            "indirect_cost_pct": 10,
            "items": [{ "ingredient_id": ing_id, "quantity": 500, "unit": "g" }]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(rec_res["recipe"]["metrics"]["direct_cost"], json!(3.25));
    assert_eq!(rec_res["recipe"]["metrics"]["indirect_cost"], json!(0.33));
    assert!(
        rec_res["recipe"]["metrics"]["suggested_price"].as_f64().unwrap()
            > rec_res["recipe"]["metrics"]["total_cost"].as_f64().unwrap()
    );
    let recipe_id = rec_res["recipe"]["id"].as_i64().unwrap();

    // Não permite excluir insumo usado em receita (409)
    let (status, _) = req(
        &app,
        Method::DELETE,
        &format!("/api/ingredients/{ing_id}"),
        Some(&admin_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    let (status, dup_res) = req(
        &app,
        Method::POST,
        &format!("/api/recipes/{recipe_id}/duplicate"),
        Some(&admin_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert!(dup_res["recipe"]["name"]
        .as_str()
        .unwrap()
        .contains("(Cópia)"));

    // 5. Admin promove usuária para atendente, cria pedido e calcula lista de compras + serviços
    let (status, promote_res) = req(
        &app,
        Method::PUT,
        &format!("/api/users/{viewer_id}"),
        Some(&admin_token),
        Some(json!({ "role": "atendente" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(promote_res["user"]["role"], json!("atendente"));

    let (status, order_res) = req(
        &app,
        Method::POST,
        "/api/orders",
        Some(&viewer_token),
        Some(json!({
            "customer_name": "Ana Paula",
            "customer_phone": "(11) 98888-7777",
            "delivery_date": "2026-12-20",
            "delivery_type": "entrega",
            "delivery_fee": 15,
            "deposit_paid": 30,
            "theme_description": "Festa infantil tema jardim",
            "items": [{ "recipe_id": recipe_id, "quantity": 6, "unit_price": 50 }]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(order_res["order"]["order_code"], json!("PED-0001"));
    assert_eq!(order_res["order"]["total_amount"], json!(315.0));
    assert_eq!(order_res["order"]["remaining_amount"], json!(285.0));
    assert_eq!(order_res["order"]["payment_status"], json!("sinal_pago"));
    assert!(order_res["order"]["whatsapp_summary"]
        .as_str()
        .unwrap()
        .contains("*Pedido:* PED-0001"));
    let order_id = order_res["order"]["id"].as_i64().unwrap();

    // Calculadora de produção: pedido precisa de 6 * 500g = 3kg de açúcar; estoque tem 2kg -> falta comprar 1kg!
    let (status, calc_res) = req(
        &app,
        Method::POST,
        "/api/planner/calculate",
        Some(&viewer_token),
        Some(json!({
            "order_ids": [order_id],
            "services": [{ "name": "Topo de bolo", "cost": 25 }],
            "consider_stock": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(calc_res["shopping_list"].as_array().unwrap().len(), 1);
    assert_eq!(calc_res["shopping_list"][0]["needed_qty"], json!(3.0));
    assert_eq!(calc_res["shopping_list"][0]["missing_qty"], json!(1.0));
    assert_eq!(calc_res["shopping_list"][0]["packages_to_buy"], json!(1));
    assert_eq!(calc_res["summary"]["total_services_cost"], json!(25.0));
    assert_eq!(calc_res["summary"]["total_out_of_pocket_spend"], json!(31.5));

    // Salva e lista simulação do planejador
    let (status, sim_res) = req(
        &app,
        Method::POST,
        "/api/planner/simulations",
        Some(&viewer_token),
        Some(json!({
            "title": "Encomenda Dezembro",
            "payload": { "order_ids": [order_id] },
            "total_ingredients_cost": 6.5,
            "total_services_cost": 25.0,
            "total_estimated_spend": 31.5
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let sim_id = sim_res["simulation"]["id"].as_i64().unwrap();

    let (status, sims_list) = req(
        &app,
        Method::GET,
        "/api/planner/simulations",
        Some(&viewer_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(sims_list["simulations"].as_array().unwrap().len(), 1);

    let (status, _) = req(
        &app,
        Method::DELETE,
        &format!("/api/planner/simulations/{sim_id}"),
        Some(&admin_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Dashboard
    let (status, dash_res) = req(&app, Method::GET, "/api/dashboard", Some(&viewer_token), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(dash_res["kpis"]["active_orders_count"], json!(1));

    // 6. Ajuste rápido de estoque e baixa automática ao mudar status do pedido
    let (status, patch_delta) = req(
        &app,
        Method::PATCH,
        &format!("/api/ingredients/{ing_id}/stock"),
        Some(&admin_token),
        Some(json!({ "delta": 1.5 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(patch_delta["ingredient"]["stock_quantity"], json!(3.5));

    let (status, patch_exact) = req(
        &app,
        Method::PATCH,
        &format!("/api/ingredients/{ing_id}/stock"),
        Some(&admin_token),
        Some(json!({ "stock_quantity": 2.25 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(patch_exact["ingredient"]["stock_quantity"], json!(2.25));

    // Baixa de estoque via PATCH /api/orders/:id/status (6 * 0.5kg = 3kg -> 2.25 - 3 -> clamped to 0)
    let (status, status_res) = req(
        &app,
        Method::PATCH,
        &format!("/api/orders/{order_id}/status"),
        Some(&admin_token),
        Some(json!({ "status": "em_producao", "deduct_stock": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(status_res["order"]["status"], json!("em_producao"));

    let (status, ing_after) = req(&app, Method::GET, "/api/ingredients", Some(&admin_token), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ing_after["ingredients"][0]["stock_quantity"], json!(0.0));

    // 7. Isolamento e compartilhamento entre equipes
    let (status, team2_reg) = req(
        &app,
        Method::POST,
        "/api/auth/register",
        None,
        Some(json!({
            "name": "Clara Chef",
            "email": "clara@doceatelier.local",
            "password": "senhaSegura123",
            "team_name": "Doce Atelier"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(team2_reg["user"]["role"], json!("admin"));
    assert_eq!(team2_reg["team"]["name"], json!("Doce Atelier"));
    let team2_token = team2_reg["token"].as_str().unwrap().to_string();
    let team2_invite = team2_reg["team"]["invite_code"].as_str().unwrap().to_string();

    // Equipe 2 não enxerga dados da Equipe 1
    let (status, t2_ings) = req(&app, Method::GET, "/api/ingredients", Some(&team2_token), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(t2_ings["ingredients"].as_array().unwrap().len(), 0);

    // Cria insumo na Equipe 2
    let (status, _) = req(
        &app,
        Method::POST,
        "/api/ingredients",
        Some(&team2_token),
        Some(json!({
            "name": "Chocolate Belga 70%",
            "purchase_unit": "kg",
            "package_size": 1,
            "current_price": 89.9,
            "stock_quantity": 3
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    // Altera cargo padrão de entrada na Equipe 2 para 'confeiteira'
    let (status, update_team) = req(
        &app,
        Method::PUT,
        "/api/teams/current",
        Some(&team2_token),
        Some(json!({ "default_join_role": "confeiteira" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(update_team["team"]["default_join_role"], json!("confeiteira"));

    // Novo membro entra via invite_code da Equipe 2 e compartilha os mesmos insumos
    let (status, member_reg) = req(
        &app,
        Method::POST,
        "/api/auth/register",
        None,
        Some(json!({
            "name": "Lucas Auxiliar",
            "email": "lucas@doceatelier.local",
            "password": "senhaSegura123",
            "invite_code": team2_invite
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(member_reg["user"]["role"], json!("confeiteira"));
    assert_eq!(member_reg["team"]["id"], team2_reg["team"]["id"]);
    let member_token = member_reg["token"].as_str().unwrap().to_string();

    let (status, member_ing) = req(&app, Method::GET, "/api/ingredients", Some(&member_token), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(member_ing["ingredients"].as_array().unwrap().len(), 1);
    assert_eq!(member_ing["ingredients"][0]["name"], json!("Chocolate Belga 70%"));

    // Equipe 1 continua vendo apenas seus próprios dados
    let (status, t1_ings) = req(&app, Method::GET, "/api/ingredients", Some(&admin_token), None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(t1_ings["ingredients"]
        .as_array()
        .unwrap()
        .iter()
        .all(|i| i["name"] != json!("Chocolate Belga 70%")));

    // 8. Settings & Perfil (/api/auth/me) & Clientes CRUD
    let (status, settings_res) = req(
        &app,
        Method::PUT,
        "/api/settings",
        Some(&team2_token),
        Some(json!({ "bakery_name": "Atelier Clara", "labor_hour_rate": "35.00" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(settings_res["settings"]["bakery_name"], json!("Atelier Clara"));
    assert_eq!(settings_res["settings"]["labor_hour_rate"], json!("35.00"));

    let (status, me_upd) = req(
        &app,
        Method::PUT,
        "/api/auth/me",
        Some(&member_token),
        Some(json!({ "name": "Lucas Silva", "phone": "11999990000" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(me_upd["user"]["name"], json!("Lucas Silva"));

    let (status, cust_create) = req(
        &app,
        Method::POST,
        "/api/customers",
        Some(&team2_token),
        Some(json!({ "name": "Beatriz", "phone": "(11) 91234-5678", "neighborhood": "Jardins" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(cust_create["customer"]["whatsapp"], json!("5511912345678"));
}

#[tokio::test]
async fn sse_live_sync_and_legacy_db_migration() {
    let (app, env) = make_test_app();

    let (status, login_data) = req(
        &app,
        Method::POST,
        "/api/auth/login",
        None,
        Some(json!({
            "email": env.admin_email,
            "password": env.admin_password,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let token = login_data["token"].as_str().unwrap().to_string();

    // Conecta via SSE usando ?token=... (igual ao EventSource do frontend)
    let sse_req = Request::builder()
        .method(Method::GET)
        .uri(format!("/api/events?token={token}"))
        .body(Body::empty())
        .unwrap();

    let sse_resp = app.clone().oneshot(sse_req).await.unwrap();
    assert_eq!(sse_resp.status(), StatusCode::OK);
    assert!(sse_resp
        .headers()
        .get(header::CONTENT_TYPE)
        .unwrap()
        .to_str()
        .unwrap()
        .contains("text/event-stream"));

    let mut body = sse_resp.into_body();
    let first_frame = body.frame().await.unwrap().unwrap();
    let chunk = String::from_utf8_lossy(first_frame.data_ref().unwrap()).to_string();
    assert!(chunk.contains("event: connected"), "Expected connected event, got: {chunk}");

    // Dispara mutação para gerar broadcast SSE
    let (status, _) = req(
        &app,
        Method::POST,
        "/api/ingredients",
        Some(&token),
        Some(json!({
            "name": "Leite Ninho",
            "purchase_unit": "g",
            "package_size": 400,
            "current_price": 18.5
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let sync_frame = body.frame().await.unwrap().unwrap();
    let sync_chunk = String::from_utf8_lossy(sync_frame.data_ref().unwrap()).to_string();
    assert!(sync_chunk.contains("event: sync"), "Expected sync event, got: {sync_chunk}");
    assert!(sync_chunk.contains("\"resource\":\"ingredients\""));
}

#[tokio::test]
async fn demo_seed_and_string_form_inputs_and_team_switching() {
    let env = Env::for_test();
    let db = init_database(&env, Some(":memory:"), true).expect("init_database with demo seed failed");
    let app = create_app(db, env.clone(), None);

    let (status, login) = req(
        &app,
        Method::POST,
        "/api/auth/login",
        None,
        Some(json!({ "email": env.admin_email, "password": env.admin_password })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let token = login["token"].as_str().unwrap().to_string();

    // Verifica dados demo semeados (10 insumos, 2 receitas, 1 cliente, 1 pedido)
    let (status, dash) = req(&app, Method::GET, "/api/dashboard", Some(&token), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(dash["kpis"]["ingredients_count"], json!(10));
    assert_eq!(dash["kpis"]["recipes_count"], json!(2));
    assert_eq!(dash["kpis"]["customers_count"], json!(1));
    assert_eq!(dash["kpis"]["active_orders_count"], json!(1));

    // Testa inputs de formulário HTML enviados como strings e strings vazias
    let (status, ing_str) = req(
        &app,
        Method::POST,
        "/api/ingredients",
        Some(&token),
        Some(json!({
            "name": "Leite Integral",
            "category": "Laticínios",
            "kind": "ingrediente",
            "purchase_unit": "litro",
            "package_size": "1",
            "current_price": "5.50",
            "stock_quantity": "6",
            "min_stock": "2"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(ing_str["ingredient"]["purchase_unit"], json!("l"));
    assert_eq!(ing_str["ingredient"]["current_price"], json!(5.5));
    let ing_id = ing_str["ingredient"]["id"].as_i64().unwrap();

    // Receita com ml -> L conversão e campos numéricos como string/vazio
    let (status, rec_str) = req(
        &app,
        Method::POST,
        "/api/recipes",
        Some(&token),
        Some(json!({
            "name": "Pudim de Leite",
            "yield_quantity": "1",
            "prep_time_minutes": "60",
            "pricing_mode": "markup",
            "markup_factor": "2.5",
            "target_margin_pct": "",
            "indirect_cost_pct": "",
            "extra_cost": "2.00",
            "items": [{ "ingredient_id": ing_id.to_string(), "quantity": "500", "unit": "ml" }]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    // 500ml de 1L a R$ 5,50 = R$ 2,75
    assert_eq!(rec_str["recipe"]["metrics"]["direct_cost"], json!(2.75));
    let rec_id = rec_str["recipe"]["id"].as_i64().unwrap();

    // Atualiza e exclui receita
    let (status, rec_upd) = req(
        &app,
        Method::PUT,
        &format!("/api/recipes/{rec_id}"),
        Some(&token),
        Some(json!({ "name": "Pudim Gourmet", "sale_price": "75.00" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(rec_upd["recipe"]["name"], json!("Pudim Gourmet"));

    let (status, _) = req(&app, Method::DELETE, &format!("/api/recipes/{rec_id}"), Some(&token), None).await;
    assert_eq!(status, StatusCode::OK);

    // Criação de equipe via POST /api/teams (admin sozinha pode criar nova equipe)
    let (status, new_team) = req(
        &app,
        Method::POST,
        "/api/teams",
        Some(&token),
        Some(json!({ "name": "Nova Confeitaria" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(new_team["team"]["name"], json!("Nova Confeitaria"));
    let new_token = new_team["token"].as_str().unwrap().to_string();

    // GET /api/teams/current
    let (status, cur_team) = req(&app, Method::GET, "/api/teams/current", Some(&new_token), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(cur_team["team"]["members_count"], json!(1));
}

#[tokio::test]
async fn legacy_schema_migration_and_bcrypt_2a_compatibility() {
    let tmp_path = std::env::temp_dir().join(format!(
        "confeitaria_legacy_test_{}.db",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&tmp_path);

    // Cria banco no formato antigo (sem tabela teams, sem coluna team_id, hash $2a$10$)
    {
        let conn = rusqlite::Connection::open(&tmp_path).unwrap();
        let legacy_hash = bcrypt::hash_with_result("senhaLegada123", 4)
            .unwrap()
            .format_for_version(bcrypt::Version::TwoA);
        assert!(legacy_hash.starts_with("$2a$"));

        conn.execute_batch(
            "CREATE TABLE users (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                name TEXT NOT NULL,
                email TEXT NOT NULL UNIQUE,
                password_hash TEXT NOT NULL,
                role TEXT NOT NULL DEFAULT 'visualizador',
                phone TEXT DEFAULT '',
                active INTEGER NOT NULL DEFAULT 1,
                created_at TEXT NOT NULL DEFAULT (datetime('now', 'localtime')),
                updated_at TEXT NOT NULL DEFAULT (datetime('now', 'localtime'))
            );
            CREATE TABLE settings (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL,
                updated_at TEXT NOT NULL DEFAULT (datetime('now', 'localtime'))
            );
            CREATE TABLE ingredients (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                name TEXT NOT NULL,
                category TEXT NOT NULL DEFAULT 'Ingrediente',
                kind TEXT NOT NULL DEFAULT 'ingrediente',
                purchase_unit TEXT NOT NULL DEFAULT 'un',
                package_size REAL NOT NULL DEFAULT 1,
                current_price REAL NOT NULL DEFAULT 0,
                stock_quantity REAL NOT NULL DEFAULT 0,
                min_stock REAL NOT NULL DEFAULT 0,
                supplier TEXT DEFAULT '',
                brand TEXT DEFAULT '',
                notes TEXT DEFAULT '',
                created_by INTEGER,
                created_at TEXT NOT NULL DEFAULT (datetime('now', 'localtime')),
                updated_at TEXT NOT NULL DEFAULT (datetime('now', 'localtime'))
            );
            CREATE TABLE recipes (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                name TEXT NOT NULL,
                category TEXT NOT NULL DEFAULT 'Bolo',
                description TEXT DEFAULT '',
                yield_quantity REAL NOT NULL DEFAULT 1,
                yield_unit TEXT NOT NULL DEFAULT 'un',
                prep_time_minutes INTEGER NOT NULL DEFAULT 60,
                instructions TEXT DEFAULT '',
                pricing_mode TEXT NOT NULL DEFAULT 'margin',
                target_margin_pct REAL DEFAULT NULL,
                markup_factor REAL NOT NULL DEFAULT 2.2,
                indirect_cost_pct REAL DEFAULT NULL,
                extra_cost REAL NOT NULL DEFAULT 0,
                sale_price REAL DEFAULT 0,
                active INTEGER NOT NULL DEFAULT 1,
                created_by INTEGER,
                created_at TEXT NOT NULL DEFAULT (datetime('now', 'localtime')),
                updated_at TEXT NOT NULL DEFAULT (datetime('now', 'localtime'))
            );
            CREATE TABLE customers (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                name TEXT NOT NULL,
                phone TEXT NOT NULL,
                whatsapp TEXT DEFAULT '',
                email TEXT DEFAULT '',
                address TEXT DEFAULT '',
                neighborhood TEXT DEFAULT '',
                reference_point TEXT DEFAULT '',
                notes TEXT DEFAULT '',
                created_by INTEGER,
                created_at TEXT NOT NULL DEFAULT (datetime('now', 'localtime')),
                updated_at TEXT NOT NULL DEFAULT (datetime('now', 'localtime'))
            );
            CREATE TABLE orders (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                order_code TEXT NOT NULL,
                customer_id INTEGER,
                customer_name TEXT NOT NULL,
                customer_phone TEXT NOT NULL,
                customer_address TEXT DEFAULT '',
                delivery_date TEXT NOT NULL,
                delivery_time TEXT DEFAULT '14:00',
                delivery_type TEXT NOT NULL DEFAULT 'retirada',
                delivery_fee REAL NOT NULL DEFAULT 0,
                discount REAL NOT NULL DEFAULT 0,
                deposit_paid REAL NOT NULL DEFAULT 0,
                payment_method TEXT DEFAULT 'Pix',
                payment_status TEXT NOT NULL DEFAULT 'pendente',
                status TEXT NOT NULL DEFAULT 'orcamento',
                theme_description TEXT DEFAULT '',
                flavor_notes TEXT DEFAULT '',
                allergy_notes TEXT DEFAULT '',
                general_notes TEXT DEFAULT '',
                total_cost REAL NOT NULL DEFAULT 0,
                total_amount REAL NOT NULL DEFAULT 0,
                created_by INTEGER,
                created_at TEXT NOT NULL DEFAULT (datetime('now', 'localtime')),
                updated_at TEXT NOT NULL DEFAULT (datetime('now', 'localtime'))
            );
            CREATE TABLE simulations (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                title TEXT NOT NULL,
                payload_json TEXT NOT NULL,
                total_ingredients_cost REAL NOT NULL DEFAULT 0,
                total_services_cost REAL NOT NULL DEFAULT 0,
                total_estimated_spend REAL NOT NULL DEFAULT 0,
                created_by INTEGER,
                created_at TEXT NOT NULL DEFAULT (datetime('now', 'localtime'))
            );",
        )
        .unwrap();

        conn.execute(
            "INSERT INTO users (name, email, password_hash, role, active) VALUES ('Admin Antigo', 'legacy@confeitaria.local', ?1, 'admin', 1)",
            rusqlite::params![legacy_hash],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO settings (key, value) VALUES ('bakery_name', 'Confeitaria Legada')",
            [],
        )
        .unwrap();
    }

    let env = Env::for_test();
    let db = init_database(&env, Some(tmp_path.to_str().unwrap()), false)
        .expect("Legacy migration failed");
    let app = create_app(db, env, None);

    // Login com hash $2a$ legado deve funcionar perfeitamente
    let (status, login) = req(
        &app,
        Method::POST,
        "/api/auth/login",
        None,
        Some(json!({ "email": "legacy@confeitaria.local", "password": "senhaLegada123" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(login["user"]["team_id"], json!(1));
    assert_eq!(login["user"]["role"], json!("admin"));
    let token = login["token"].as_str().unwrap();

    // Configurações antigas migradas para team_settings do time 1
    let (status, settings) = req(&app, Method::GET, "/api/settings", Some(token), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(settings["settings"]["bakery_name"], json!("Confeitaria Legada"));

    let _ = std::fs::remove_file(&tmp_path);
    let _ = std::fs::remove_file(format!("{}-wal", tmp_path.display()));
    let _ = std::fs::remove_file(format!("{}-shm", tmp_path.display()));
}

