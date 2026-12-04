use std::io::Write;
use std::net::{IpAddr, SocketAddr, UdpSocket};

use confeitaria_backend::config::database::init_database;
use confeitaria_backend::config::env::Env;
use confeitaria_backend::create_app;

fn get_lan_addresses() -> Vec<String> {
    let mut ips = Vec::new();
    for target in ["192.168.1.1:80", "10.0.0.1:80", "8.8.8.8:80"] {
        if let Ok(sock) = UdpSocket::bind("0.0.0.0:0") {
            if sock.connect(target).is_ok() {
                if let Ok(SocketAddr::V4(v4)) = sock.local_addr() {
                    let ip = v4.ip();
                    if !ip.is_loopback() && !ip.is_unspecified() {
                        let s = ip.to_string();
                        if !ips.contains(&s) {
                            ips.push(s);
                        }
                    }
                }
            }
        }
    }
    ips
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sigterm) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sigterm.recv().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

#[tokio::main]
async fn main() {
    let env = match Env::load() {
        Ok(e) => e,
        Err(msg) => {
            eprintln!("[erro] {msg}");
            std::process::exit(1);
        }
    };

    let cli_port = std::env::args()
        .nth(1)
        .and_then(|arg| arg.parse::<u16>().ok())
        .filter(|&p| p > 0);
    let port = cli_port.unwrap_or(env.port);
    let host = env.host.clone();

    let db = match init_database(&env, None, true) {
        Ok(pool) => pool,
        Err(err) => {
            eprintln!("[erro] {err}");
            std::process::exit(1);
        }
    };

    let bakery_name = env.bakery_name.clone();
    let db_path = env.db_path.clone();

    let app = create_app(db, env, None);

    let ip: IpAddr = host
        .parse()
        .unwrap_or_else(|_| IpAddr::from([0, 0, 0, 0]));
    let addr = SocketAddr::new(ip, port);

    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(err) => {
            eprintln!("[erro] Não foi possível iniciar servidor em {addr}: {err}");
            std::process::exit(1);
        }
    };

    let lan_ips = get_lan_addresses();
    println!();
    println!("======================================================");
    println!("  {bakery_name} - Sistema Web & API Android (Rust)");
    println!("======================================================");
    println!("  Web Local:    http://localhost:{port}");
    for lan_ip in lan_ips {
        println!("  Rede/Android: http://{lan_ip}:{port}");
    }
    println!("  Banco SQLite: {db_path}");
    println!("======================================================");
    println!();
    let _ = std::io::stdout().flush();

    if let Err(err) = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
    {
        eprintln!("[erro] Erro no servidor HTTP: {err}");
        std::process::exit(1);
    }
}
