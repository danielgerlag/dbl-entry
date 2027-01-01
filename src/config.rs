use std::net::SocketAddr;

use clap::Parser;
use serde::Deserialize;

#[derive(Parser, Debug)]
#[command(
    name = "dblentry",
    about = "DblEntry - A Layer 2 database for double-entry bookkeeping"
)]
pub struct CliArgs {
    /// Path to config file (defaults to dblentry.toml if present)
    #[arg(short, long)]
    pub config: Option<std::path::PathBuf>,

    /// Port to listen on (overrides config file)
    #[arg(short, long)]
    pub port: Option<u16>,

    /// Log level (overrides config file)
    #[arg(short, long)]
    pub log_level: Option<String>,

    /// Run as MCP server over stdio (for AI agent integration)
    #[arg(long)]
    pub mcp: bool,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default = "default_server")]
    pub server: ServerConfig,

    #[serde(default = "default_logging")]
    pub logging: LoggingConfig,

    #[serde(default)]
    pub auth: AuthConfig,

    #[serde(default)]
    pub storage: StorageConfig,

    #[serde(default)]
    pub grpc: GrpcConfig,

    #[serde(default)]
    pub nl: NlConfig,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct StorageConfig {
    /// Storage backend: "memory", "sqlite", or "postgres"
    #[serde(default)]
    pub backend: Backend,

    /// Path to SQLite database file (only used when backend = "sqlite")
    #[serde(default = "default_sqlite_path")]
    pub sqlite_path: String,

    /// PostgreSQL connection string (only used when backend = "postgres")
    #[serde(default = "default_postgres_url")]
    pub postgres_url: String,
    #[serde(default = "default_postgres_pool_size")]
    pub postgres_pool_size: u32,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            backend: Backend::default(),
            sqlite_path: default_sqlite_path(),
            postgres_url: default_postgres_url(),
            postgres_pool_size: default_postgres_pool_size(),
        }
    }
}

#[derive(Debug, Deserialize, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Backend {
    #[default]
    Memory,
    Sqlite,
    Postgres,
}

fn default_sqlite_path() -> String {
    "dblentry.db".to_string()
}

fn default_postgres_pool_size() -> u32 {
    dblentry_postgres::DEFAULT_POOL_SIZE
}

fn default_postgres_url() -> String {
    "host=localhost user=dblentry password=dblentry dbname=dblentry".to_string()
}

#[derive(Debug, Deserialize, Clone)]
pub struct GrpcConfig {
    /// Enable the gRPC server
    #[serde(default)]
    pub enabled: bool,

    /// gRPC server port
    #[serde(default = "default_grpc_port")]
    pub port: u16,
}

impl Default for GrpcConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            port: default_grpc_port(),
        }
    }
}

fn default_grpc_port() -> u16 {
    50051
}

#[derive(Debug, Deserialize, Clone, Default)]
pub struct NlConfig {
    /// Enable the natural language endpoint
    #[serde(default)]
    pub enabled: bool,

    /// LLM provider: "openai", "anthropic", or "azure_openai"
    #[serde(default = "default_nl_provider")]
    pub provider: String,

    /// API key for the LLM provider
    #[serde(default)]
    pub api_key: String,

    /// Model name (e.g., "gpt-4", "claude-sonnet-4-20250514")
    #[serde(default = "default_nl_model")]
    pub model: String,

    /// API base URL (for Azure OpenAI or custom endpoints)
    #[serde(default)]
    pub api_base: String,
}

fn default_nl_provider() -> String {
    "openai".to_string()
}

fn default_nl_model() -> String {
    "gpt-4".to_string()
}

#[derive(Debug, Deserialize, Clone)]
pub struct ServerConfig {
    #[serde(default = "default_host")]
    pub host: String,

    #[serde(default = "default_port")]
    pub port: u16,
}

#[derive(Debug, Deserialize, Clone)]
pub struct LoggingConfig {
    #[serde(default = "default_log_level")]
    pub level: String,

    #[serde(default)]
    pub json: bool,
}

#[derive(Debug, Deserialize, Clone, Default)]
pub struct AuthConfig {
    /// When true, all API endpoints (except /health and /metrics) require authentication.
    #[serde(default)]
    pub enabled: bool,

    /// Static API keys. Each key has a name (for audit) and a role.
    #[serde(default)]
    pub api_keys: Vec<ApiKeyEntry>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct ApiKeyEntry {
    pub name: String,
    pub key: String,
    #[serde(default = "default_role")]
    pub role: String,
}

fn default_role() -> String {
    "reader".to_string()
}

fn default_server() -> ServerConfig {
    ServerConfig {
        host: default_host(),
        port: default_port(),
    }
}

fn default_logging() -> LoggingConfig {
    LoggingConfig {
        level: default_log_level(),
        json: false,
    }
}

fn default_host() -> String {
    "0.0.0.0".to_string()
}

fn default_port() -> u16 {
    3000
}

fn default_log_level() -> String {
    "info".to_string()
}

impl Default for Config {
    fn default() -> Self {
        Config {
            server: default_server(),
            logging: default_logging(),
            auth: AuthConfig::default(),
            storage: StorageConfig::default(),
            grpc: GrpcConfig::default(),
            nl: NlConfig::default(),
        }
    }
}

impl Config {
    pub fn load(cli: &CliArgs) -> Result<Self, String> {
        let path = cli
            .config
            .as_deref()
            .unwrap_or_else(|| std::path::Path::new("dblentry.toml"));
        let mut config = match std::fs::read_to_string(path) {
            Ok(contents) => toml::from_str::<Self>(&contents).map_err(|error| {
                // TOML's formatted diagnostic includes the input line, which may contain secrets.
                let position = error
                    .span()
                    .map(|span| format!(" at byte {}", span.start))
                    .unwrap_or_default();
                format!(
                    "Invalid configuration in {}{position}. Check TOML syntax and field names. \
                     Supported storage backends are memory, sqlite and postgres.",
                    path.display()
                )
            })?,
            // A dangling link also reads as NotFound. Require the directory
            // entry itself to be missing before selecting volatile defaults.
            Err(error)
                if cli.config.is_none()
                    && error.kind() == std::io::ErrorKind::NotFound
                    && path
                        .symlink_metadata()
                        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
            {
                Config::default()
            }
            Err(error) => {
                return Err(format!(
                    "Cannot read configuration {}: {error}",
                    path.display()
                ))
            }
        };

        // CLI overrides
        if let Some(port) = cli.port {
            config.server.port = port;
        }
        if let Some(ref level) = cli.log_level {
            config.logging.level = level.clone();
        }

        Ok(config)
    }

    pub fn listen_addr(&self) -> SocketAddr {
        format!("{}:{}", self.server.host, self.server.port)
            .parse()
            .expect("Invalid listen address")
    }
}
