use std::{path::PathBuf, sync::Arc};

use rusqlite::Connection;
use tokio::sync::Mutex;

use crate::{db, hub::NotifyHub};

/// Runtime configuration. Every setting can be changed with an environment variable.
#[derive(Clone, Debug)]
pub struct Config {
    pub bind: String,
    pub port: u16,
    /// Public base URL the game client can reach this server on.
    pub public_url: String,
    /// Base domain used for host-based service discovery.
    pub domain: String,
    pub jwt_secret: String,
    pub database_path: PathBuf,
    pub allow_password_signup: bool,
    pub allow_insecure_signup: bool,
    pub allow_room_creation: bool,
    pub roomie_enabled: bool,
    pub photon_realtime_app_id: String,
    pub photon_voice_app_id: String,
    pub photon_chat_app_id: String,
    pub tachyon_host_port: String,
}

impl Config {
    pub fn from_env() -> Self {
        load_dotenv();
        let port = env_parse("RECFLARE_PORT", 8787u16);
        let bind = std::env::var("RECFLARE_BIND").unwrap_or_else(|_| "127.0.0.1".into());
        let public_url = std::env::var("RECFLARE_PUBLIC_URL")
            .unwrap_or_else(|_| format!("http://127.0.0.1:{port}"));
        let public_url = public_url.trim_end_matches('/').to_string();
        let domain = std::env::var("RECFLARE_DOMAIN").unwrap_or_else(|_| "localhost".into());
        let jwt_secret = std::env::var("RECFLARE_JWT_SECRET")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "recflare-local-development-secret-change-me".into());
        let database_path = std::env::var("RECFLARE_DATABASE_PATH")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("data/recflare.db"));
        Self {
            bind,
            port,
            public_url,
            domain,
            jwt_secret,
            database_path,
            allow_password_signup: env_bool("RECFLARE_PASSWORD_SIGNUP", false),
            allow_insecure_signup: env_bool("RECFLARE_ALLOW_INSECURE_SIGNUP", false),
            allow_room_creation: env_bool("RECFLARE_ALLOW_ROOM_CREATION", true),
            roomie_enabled: env_bool("RECFLARE_ROOMIE_ENABLED", false),
            photon_realtime_app_id: std::env::var("RECFLARE_PHOTON_REALTIME_APP_ID")
                .unwrap_or_default(),
            photon_voice_app_id: std::env::var("RECFLARE_PHOTON_VOICE_APP_ID").unwrap_or_default(),
            photon_chat_app_id: std::env::var("RECFLARE_PHOTON_CHAT_APP_ID").unwrap_or_default(),
            tachyon_host_port: std::env::var("RECFLARE_TACHYON_HOST_PORT").unwrap_or_default(),
        }
    }
}

fn env_parse<T: std::str::FromStr>(name: &str, default: T) -> T {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn env_bool(name: &str, default: bool) -> bool {
    match std::env::var(name).ok().as_deref() {
        Some("1" | "true" | "TRUE" | "yes" | "on") => true,
        Some("0" | "false" | "FALSE" | "no" | "off") => false,
        _ => default,
    }
}

/// Load `.env` from the working directory before reading the configuration. Variables
/// already set in the process environment take precedence over the file.
fn load_dotenv() {
    let Ok(text) = std::fs::read_to_string(".env") else {
        return;
    };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty() || std::env::var_os(key).is_some() {
            continue;
        }
        let value = value.trim();
        let value = if value.len() >= 2
            && ((value.starts_with('"') && value.ends_with('"'))
                || (value.starts_with('\'') && value.ends_with('\'')))
        {
            &value[1..value.len() - 1]
        } else {
            value
        };
        // Startup is single-threaded, so no other thread can observe the environment
        // while it is being modified here.
        unsafe {
            std::env::set_var(key, value);
        }
    }
}

/// Shared state handed to every service handler.
#[derive(Clone)]
pub struct AppState {
    pub db: Arc<Mutex<Connection>>,
    pub config: Arc<Config>,
    pub hub: NotifyHub,
}

impl AppState {
    pub fn new(config: Config) -> anyhow_lite::Result<Self> {
        if let Some(parent) = config.database_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| anyhow_lite::Error(format!("create data directory: {e}")))?;
            }
        }
        let conn = Connection::open(&config.database_path)
            .map_err(|e| anyhow_lite::Error(format!("open database: {e}")))?;
        db::init(&conn)?;
        Ok(Self {
            db: Arc::new(Mutex::new(conn)),
            config: Arc::new(config),
            hub: NotifyHub::new(),
        })
    }
}

/// Tiny error type so the crate does not need another dependency just for startup errors.
pub mod anyhow_lite {
    #[derive(Debug)]
    pub struct Error(pub String);

    impl std::fmt::Display for Error {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(&self.0)
        }
    }

    impl std::error::Error for Error {}

    pub type Result<T> = std::result::Result<T, Error>;
}
