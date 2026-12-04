use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct Env {
    pub root_dir: PathBuf,
    pub port: u16,
    pub host: String,
    pub node_env: String,
    pub jwt_secret: String,
    pub jwt_expires_in: String,
    pub db_path: String,
    pub cors_origin: String,
    pub default_register_role: String,
    pub admin_name: String,
    pub admin_email: String,
    pub admin_password: String,
    pub bakery_name: String,
}

fn find_root_dir() -> PathBuf {
    if let Ok(cwd) = std::env::current_dir() {
        if cwd.join(".env").exists() || cwd.join(".env.example").exists() || cwd.join("frontend").exists() {
            return cwd;
        }
        if let Some(parent) = cwd.parent() {
            if parent.join(".env").exists()
                || parent.join(".env.example").exists()
                || parent.join("frontend").exists()
            {
                return parent.to_path_buf();
            }
        }
    }

    if let Ok(exe) = std::env::current_exe() {
        for ancestor in exe.ancestors() {
            if ancestor.join(".env").exists()
                || ancestor.join(".env.example").exists()
                || ancestor.join("frontend").exists()
            {
                return ancestor.to_path_buf();
            }
        }
    }

    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

impl Env {
    pub fn load() -> Result<Self, String> {
        let root_dir = find_root_dir();
        let dotenv_path = root_dir.join(".env");
        if dotenv_path.exists() {
            let _ = dotenvy::from_path(&dotenv_path);
        }

        let node_env = std::env::var("NODE_ENV").unwrap_or_else(|_| "development".to_string());
        let port = std::env::var("PORT")
            .ok()
            .and_then(|v| v.parse::<u16>().ok())
            .filter(|&p| p > 0)
            .unwrap_or(8080);
        let host = std::env::var("HOST")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "0.0.0.0".to_string());

        let jwt_secret = std::env::var("JWT_SECRET")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                if node_env == "test" {
                    "test-secret-only-for-automated-tests".to_string()
                } else {
                    String::new()
                }
            });

        if jwt_secret.is_empty() {
            return Err(
                "JWT_SECRET não definido no arquivo .env. Configure um segredo antes de iniciar."
                    .to_string(),
            );
        }

        let jwt_expires_in = std::env::var("JWT_EXPIRES_IN")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "7d".to_string());

        let raw_db_path = std::env::var("DB_PATH")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "./backend/data/confeitaria.db".to_string());

        let db_path = if raw_db_path == ":memory:" {
            raw_db_path
        } else {
            let p = Path::new(&raw_db_path);
            if p.is_absolute() {
                raw_db_path
            } else {
                root_dir.join(p).to_string_lossy().to_string()
            }
        };

        let cors_origin = std::env::var("CORS_ORIGIN")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "*".to_string());

        let raw_role = std::env::var("DEFAULT_REGISTER_ROLE").unwrap_or_default();
        let default_register_role = if raw_role == "visualizador" || raw_role == "atendente" {
            raw_role
        } else {
            "visualizador".to_string()
        };

        let admin_name = std::env::var("ADMIN_NAME")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "Proprietária Confeitaria".to_string());
        let admin_email = std::env::var("ADMIN_EMAIL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "admin@confeitaria.local".to_string());
        let admin_password = std::env::var("ADMIN_PASSWORD")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "Confeitaria@2026".to_string());
        let bakery_name = std::env::var("BAKERY_NAME")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "Doce Encanto Confeitaria".to_string());

        Ok(Self {
            root_dir,
            port,
            host,
            node_env,
            jwt_secret,
            jwt_expires_in,
            db_path,
            cors_origin,
            default_register_role,
            admin_name,
            admin_email,
            admin_password,
            bakery_name,
        })
    }

    pub fn for_test() -> Self {
        let root_dir = find_root_dir();
        Self {
            root_dir,
            port: 0,
            host: "127.0.0.1".to_string(),
            node_env: "test".to_string(),
            jwt_secret: "test-secret-only-for-automated-tests".to_string(),
            jwt_expires_in: "7d".to_string(),
            db_path: ":memory:".to_string(),
            cors_origin: "*".to_string(),
            default_register_role: "visualizador".to_string(),
            admin_name: "Proprietária Confeitaria".to_string(),
            admin_email: "admin@confeitaria.local".to_string(),
            admin_password: "Confeitaria@2026".to_string(),
            bakery_name: "Doce Encanto Confeitaria".to_string(),
        }
    }
}

/// Parses JWT expiration strings like "7d", "24h", "30m", "3600s", or "3600" into seconds.
pub fn parse_duration_seconds(spec: &str) -> i64 {
    let s = spec.trim();
    if let Ok(secs) = s.parse::<i64>() {
        return secs.max(60);
    }
    if s.len() >= 2 {
        let (num_part, unit) = s.split_at(s.len() - 1);
        if let Ok(n) = num_part.trim().parse::<i64>() {
            let mult = match unit {
                "s" | "S" => 1,
                "m" | "M" => 60,
                "h" | "H" => 3600,
                "d" | "D" => 86400,
                "w" | "W" => 604800,
                _ => 0,
            };
            if mult > 0 && n > 0 {
                return n * mult;
            }
        }
    }
    7 * 86400
}
