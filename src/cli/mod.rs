pub mod dotenv;
pub mod keybindings;
pub use keybindings::Keybindings;

use crate::db::DbType;
use clap::Parser;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Parser, Clone, Debug)]
#[command(
    name = "frog",
    version,
    about = "Terminal database client (Oracle + Postgres)",
    after_help = "\nExamples:\n\n\
Connect to Oracle with a full connection string (host/port/service/user/password):\n\
    frog -d \"HOST=db1.local;PORT=1521;SERVICE_NAME=ORCL;USER=scott;PASSWORD=tiger\"\n\n\
Connect to Oracle with individual parameters (env variables can be used instead):\n\
    frog -H db1.local -P 1521 -S ORCL -U scott\n\n\
Connect to Postgres with a URL:\n\
    frog -d \"postgres://scott@db1.local:5432/myapp\"\n\n\
Connect to Postgres with individual parameters:\n\
    frog --db-type postgres -H db1.local -D myapp -U scott\n\n\
Same Oracle connection using only environment variables:\n\
    ORACLE_HOST=db1.local ORACLE_SERVICE=ORCL ORACLE_USER=scott ORACLE_PASSWORD=tiger frog\n\n\
Same Postgres connection using standard PG* variables:\n\
    FROG_DB_TYPE=postgres PGHOST=db1.local PGDATABASE=myapp PGUSER=scott frog\n\
\n\
Environment variables (all optional; per setting: CLI flag > env var > .env > default):\n\
A connect string never overrides individual env vars/flags, and a connect\n\
descriptor belongs to its backend (switching backend drops its host/port).\n\
\n\
  Backend selection:\n\
    FROG_DB_TYPE=postgres\n\
        oracle (default) | postgres (pg, postgresql accepted)\n\
        May be omitted when only PG* variables are set (postgres is then picked\n\
        automatically).\n\
\n\
  Oracle (same as -H/-P/-S/-U flags):\n\
    ORACLE_HOST=db1.local ORACLE_PORT=1521 ORACLE_SERVICE=ORCL \\\n\
    ORACLE_USER=scott ORACLE_PASSWORD=tiger\n\
    ORACLE_CONNECT='HOST=db1.local;PORT=1521;SERVICE_NAME=ORCL;USER=scott'\n\
        Full connect string (KEY=VAL, or a postgres://user:pass@host:port/db URL).\n\
        DATABASE_URL is accepted as a fallback for ORACLE_CONNECT.\n\
\n\
  Postgres (standard PG* names):\n\
    PGHOST=db1.local PGPORT=5432 PGDATABASE=myapp PGUSER=scott PGPASSWORD=tiger\n\
    PGSSLMODE=require (disable|prefer|allow|require|verify-ca|verify-full;\n\
        FROG_SSLMODE alias; default disable; require+ for managed/hostssl servers)\n\
        (disable skips the TLS handshake entirely — use it on trusted LANs)\n\
\n\
  Other:\n\
    FROG_CONFIG=~/.config/frog/prod.yml  FROG_MAX_ROWS=1000  FROG_NO_AUTOCOMMIT=true\n\
    FROG_KEYBINDINGS=~/.config/frog/keybindings.yml (--keybindings; default template shipped in release .tar.gz)\n\
    -c/--connection NAME (FROG_CONNECTION): saved entry from config.yml connections[]\n\
    FROG_SESSION_REFRESH_SECS=60 (F2 auto-refresh, seconds; 0 = manual only)\n\
    FROG_CLIPBOARD_CMD='clip.exe' (custom copy helper; auto-detected on WSL/Windows)\n\
    FROG_NO_MOUSE=true (--no-mouse; native terminal drag-copy & right-click paste)\n\
    FROG_MAX_VALUE_BYTES=2000 (per-value display/wire cap; […truncated N bytes] past it)\n\
    FROG_COLOR=red (environment border & accent: red|green|blue|yellow|cyan|magenta|orange|#RRGGBB|none)\n\
    FROG_SSLMODE=disable saves the TLS handshake bytes on trusted LANs (default)\n\
\n\
  A .env file in the startup directory is read as a fallback for all of the above.\n"
)]
pub struct CliArgs {
    #[arg(short = 'H', long, env = "ORACLE_HOST")]
    pub host: Option<String>,

    #[arg(short = 'P', long, env = "ORACLE_PORT")]
    pub port: Option<u16>,

    #[arg(short = 'S', long, env = "ORACLE_SERVICE")]
    pub service: Option<String>,

    /// Postgres database name. `-S` works as an alias when this is omitted.
    #[arg(short = 'D', long, env = "PGDATABASE")]
    pub database: Option<String>,

    /// Backend to use: `oracle` (default) or `postgres` (`pg`/`postgresql` accepted).
    #[arg(long = "db-type", env = "FROG_DB_TYPE")]
    pub db_type: Option<String>,

    #[arg(short = 'U', long = "user", env = "ORACLE_USER")]
    pub user: Option<String>,

    #[arg(short = 'd', long = "connect-string", env = "ORACLE_CONNECT")]
    pub connect_string: Option<String>,

    #[arg(short = 'f', long, env = "FROG_CONFIG")]
    pub config_file: Option<PathBuf>,

    /// Path to a custom keybindings YAML file (default: ~/.config/frog/keybindings.yml).
    /// A commented template filled with all defaults (`keybindings.yml`) is included in the release `.tar.gz`.
    #[arg(long = "keybindings", env = "FROG_KEYBINDINGS")]
    pub keybindings_file: Option<PathBuf>,

    /// Saved connection to use from `config.yml` `connections[]` (by `name`).
    #[arg(short = 'c', long, env = "FROG_CONNECTION")]
    pub connection: Option<String>,

    #[arg(long, env = "FROG_MAX_ROWS")]
    pub max_rows: Option<usize>,

    #[arg(short = 'n', long, env = "FROG_NO_AUTOCOMMIT")]
    pub no_autocommit: bool,

    /// How often the F2 session browser auto-refreshes, in seconds (default 180).
    /// 0 disables auto-refresh (manual refresh with R).
    #[arg(long = "session-refresh-secs", env = "FROG_SESSION_REFRESH_SECS")]
    pub session_refresh_secs: Option<u64>,

    /// Start with mouse capture OFF (terminal-native drag-select copy and
    /// right-click paste, like PuTTY; toggle anytime with Alt+M).
    #[arg(long = "no-mouse", env = "FROG_NO_MOUSE")]
    pub no_mouse: bool,

    /// Environment border & accent color (e.g. red, green, blue, yellow, cyan,
    /// magenta, orange, white, gray, #RRGGBB, or none).
    #[arg(long = "color", env = "FROG_COLOR")]
    pub color: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfigFile {
    pub connections: Option<Vec<ConnectionEntry>>,
    pub ui: Option<UiConfig>,
    pub defaults: Option<DefaultsConfig>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ConnectionEntry {
    pub name: String,
    pub host: String,
    pub port: u16,
    pub service: String,
    pub user: String,
    pub password: Option<String>,
    /// Backend for this entry (`oracle` default). Missing = oracle (backward compat).
    #[serde(default)]
    pub db_type: Option<DbType>,
    /// Postgres database name. When omitted for postgres entries, `service` is used.
    #[serde(default)]
    pub database: Option<String>,
    /// Optional Postgres TLS mode (`disable`, `allow`, `prefer`, `require`, `verify-ca`, `verify-full`).
    #[serde(default)]
    pub sslmode: Option<String>,
    /// Optional environment border & accent color (e.g. `red`, `green`, `blue`, `yellow`, `#RRGGBB`).
    #[serde(default)]
    pub color: Option<String>,
}

impl std::fmt::Debug for ConnectionEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectionEntry")
            .field("name", &self.name)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("service", &self.service)
            .field("user", &self.user)
            .field("password", &self.password.as_ref().map(|_| "[REDACTED]"))
            .field("db_type", &self.db_type)
            .field("database", &self.database)
            .field("sslmode", &self.sslmode)
            .field("color", &self.color)
            .finish()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiConfig {
    pub null_display: Option<String>,
    /// Default environment border & accent color (overridden by FROG_COLOR / --color / connection color).
    #[serde(default)]
    pub color: Option<String>,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            null_display: Some("(NULL)".into()),
            color: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DefaultsConfig {
    pub max_rows: Option<usize>,
    pub autocommit: Option<bool>,
    pub max_history: Option<usize>,
    /// F2 session browser auto-refresh interval in seconds (default 180, 0 = manual only).
    /// Accepts `session_refresh` as a YAML alias for convenience.
    #[serde(default, alias = "session_refresh")]
    pub session_refresh_secs: Option<u64>,
    /// Custom clipboard copy helper (reads text on stdin), e.g. `clip.exe`.
    #[serde(default)]
    pub clipboard_command: Option<String>,
    /// Start with mouse capture enabled (default true). Set false for
    /// terminal-native drag-select copy and right-click paste over SSH/proxies.
    #[serde(default)]
    pub mouse_capture: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub connection: ConnectionParams,
    pub ui: UiConfig,
    pub max_rows: usize,
    pub autocommit: bool,
    pub max_history: usize,
    pub session_refresh_secs: u64,
    pub clipboard_command: Option<String>,
    pub mouse_capture: bool,
    pub env_color: Option<ratatui::style::Color>,
    pub saved_connections: Vec<ConnectionEntry>,
    pub keybindings: Keybindings,
}

/// Parse an environment color name or `#RRGGBB` hex string into a ratatui `Color`.
/// Returns `Ok(None)` for `"none"`, `"off"`, `"default"`, or empty string.
pub fn parse_env_color(spec: &str) -> Result<Option<ratatui::style::Color>, String> {
    use ratatui::style::Color;
    let s = spec.trim();
    if s.is_empty() {
        return Ok(None);
    }
    let lower = s.to_ascii_lowercase();
    match lower.as_str() {
        "none" | "off" | "default" => Ok(None),
        "red" => Ok(Some(Color::Red)),
        "green" => Ok(Some(Color::Green)),
        "blue" => Ok(Some(Color::Blue)),
        "yellow" => Ok(Some(Color::Yellow)),
        "cyan" => Ok(Some(Color::Cyan)),
        "magenta" | "purple" => Ok(Some(Color::Magenta)),
        "white" => Ok(Some(Color::White)),
        "gray" | "grey" => Ok(Some(Color::Gray)),
        "orange" => Ok(Some(Color::Rgb(255, 165, 0))),
        "lightred" | "light-red" | "light_red" | "bright-red" | "bright_red" => {
            Ok(Some(Color::LightRed))
        }
        "lightgreen" | "light-green" | "light_green" | "bright-green" | "bright_green" => {
            Ok(Some(Color::LightGreen))
        }
        "lightblue" | "light-blue" | "light_blue" | "bright-blue" | "bright_blue" => {
            Ok(Some(Color::LightBlue))
        }
        "lightyellow" | "light-yellow" | "light_yellow" | "bright-yellow" | "bright_yellow" => {
            Ok(Some(Color::LightYellow))
        }
        "lightcyan" | "light-cyan" | "light_cyan" | "bright-cyan" | "bright_cyan" => {
            Ok(Some(Color::LightCyan))
        }
        "lightmagenta" | "light-magenta" | "light_magenta" | "bright-magenta"
        | "bright_magenta" => Ok(Some(Color::LightMagenta)),
        _ => {
            if let Some(hex) = lower.strip_prefix('#') {
                if hex.len() == 6 {
                    if let (Ok(r), Ok(g), Ok(b)) = (
                        u8::from_str_radix(&hex[0..2], 16),
                        u8::from_str_radix(&hex[2..4], 16),
                        u8::from_str_radix(&hex[4..6], 16),
                    ) {
                        return Ok(Some(Color::Rgb(r, g, b)));
                    }
                }
            }
            Err(format!(
                "unknown color '{}' (expected red, green, blue, yellow, cyan, magenta, orange, white, gray, #RRGGBB, or none)",
                s
            ))
        }
    }
}

#[derive(Clone)]
pub struct ConnectionParams {
    pub db_type: DbType,
    pub host: String,
    pub port: u16,
    /// Oracle service name. For postgres this mirrors `database` when set via `-S`.
    pub service: String,
    /// Postgres database name. For oracle this mirrors `service`.
    pub database: String,
    pub user: String,
    pub password: Option<String>,
    /// Resolved Postgres TLS mode (from env, URL `?sslmode=`, `.env`, or `config.yml`).
    pub sslmode: Option<String>,
}

impl std::fmt::Debug for ConnectionParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectionParams")
            .field("db_type", &self.db_type)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("service", &self.service)
            .field("database", &self.database)
            .field("user", &self.user)
            .field("password", &self.password.as_ref().map(|_| "[REDACTED]"))
            .field("sslmode", &self.sslmode)
            .finish()
    }
}

impl ConnectionParams {
    /// The service/database name for the active backend.
    pub fn db_name(&self) -> &str {
        match self.db_type {
            DbType::Oracle => &self.service,
            DbType::Postgres => &self.database,
        }
    }

    /// Human-readable session label, e.g. `scott@db1:1521/ORCL` or `scott@db1:5432/myapp [pg]`.
    pub fn display_name(&self) -> String {
        let base = format!(
            "{}@{}:{}/{}",
            self.user,
            self.host,
            self.port,
            self.db_name()
        );
        match self.db_type {
            DbType::Oracle => base,
            DbType::Postgres => format!("{} [pg]", base),
        }
    }

    /// Oracle EZCONNECT string (`//host:port/service`). Only meaningful for Oracle.
    pub fn oracle_connect_string(&self) -> String {
        format!("//{}:{}/{}", self.host, self.port, self.service)
    }
}

impl Config {
    pub fn parse() -> Self {
        // Second-priority configuration source: a `.env` file in the working
        // directory, consulted as an explicit fallback map (never injected
        // into the process env, so real env vars keep their priority).
        // Precedence per setting: CLI flag > env var > `.env` > default.
        let dotenv_map = match dotenv::load_dotenv() {
            Some((info, map)) => {
                eprintln!("frog: {}", info.summary());
                map
            }
            None => std::collections::HashMap::new(),
        };

        let args = CliArgs::parse();
        // Security: `FROG_CONFIG` is never taken from `./.env` so an untrusted
        // working directory cannot redirect frog to a malicious config file.
        let config_file = load_config_file(args.config_file.as_deref());
        let defaults_cfg = config_file.as_ref().and_then(|c| c.defaults.as_ref());

        // Non-connection settings: strict CLI / real env > `.env` > `config.yml defaults` > built-in default.
        // Invalid numbers warn instead of silently falling back.
        let dotenv_max_rows = dotenv_map.get("FROG_MAX_ROWS").and_then(|s| {
            match s.trim().parse::<usize>() {
                Ok(n) => Some(n),
                Err(_) => {
                    eprintln!(
                        "frog: warning: ignoring invalid FROG_MAX_ROWS='{}' in .env (expected integer)",
                        s
                    );
                    None
                }
            }
        });
        let max_rows = args
            .max_rows
            .or(dotenv_max_rows)
            .or_else(|| defaults_cfg.and_then(|d| d.max_rows))
            .unwrap_or(1000);
        let autocommit = if args.no_autocommit || dotenv_flag(&dotenv_map, "FROG_NO_AUTOCOMMIT") {
            false
        } else {
            defaults_cfg.and_then(|d| d.autocommit).unwrap_or(true)
        };
        let mouse_capture = if args.no_mouse || dotenv_flag(&dotenv_map, "FROG_NO_MOUSE") {
            false
        } else {
            defaults_cfg.and_then(|d| d.mouse_capture).unwrap_or(true)
        };
        let configured_conns = config_file
            .as_ref()
            .and_then(|c| c.connections.clone())
            .unwrap_or_default();

        // Named saved connection (`-c/--connection`, `FROG_CONNECTION` env or
        // `.env`): used as a fallback tier below CLI/env/connect-string/`.env`
        // and above built-in defaults, per setting.
        let wanted = args
            .connection
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| env_get("FROG_CONNECTION"))
            .or_else(|| dotenv_map.get("FROG_CONNECTION").cloned());
        let named = wanted.as_deref().and_then(|name| {
            let found = configured_conns.iter().find(|c| c.name == name);
            if found.is_none() {
                eprintln!(
                    "frog: warning: connection '{}' not found in config.yml connections[] — ignoring",
                    name
                );
            }
            found
        });
        if let Some(entry) = named {
            eprintln!("frog: using saved connection '{}'", entry.name);
        }
        let connection = Self::resolve_connection(&args, &dotenv_map, named);
        // Tell the user when nothing configured the connection: this is the
        // "my env vars didn't reach the dialog" situation (e.g. `.env` in a
        // different directory, or unsupported variable names).
        if connection.user.is_empty()
            && is_default_target(&connection)
            && !cli_gave_connection()
            && !CONN_ENV_KEYS.iter().any(|k| env_get(k).is_some())
            && !CONN_ENV_KEYS.iter().any(|k| dotenv_map.contains_key(*k))
        {
            let cwd = std::env::current_dir()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| ".".into());
            eprintln!(
                "frog: no connection settings from CLI flags, env vars or ./.env \
                 (looked for ./.env in '{}') — using {} defaults; \
                 see `frog --help` for the ORACLE_*/PG* variables",
                cwd, connection.db_type
            );
        }
        let extra_saved = Self::saved_entry(&connection);

        let ui = config_file
            .as_ref()
            .and_then(|c| c.ui.clone())
            .unwrap_or_default();

        // Environment color: CLI `--color` / real env `FROG_COLOR` > `.env` `FROG_COLOR`
        // > named saved connection `color` > `config.yml` `ui.color` > None.
        let color_candidates: [(&str, Option<&str>); 4] = [
            ("--color / FROG_COLOR", args.color.as_deref()),
            ("FROG_COLOR (.env)", dotenv_map.get("FROG_COLOR").map(String::as_str)),
            ("connection color", named.and_then(|e| e.color.as_deref())),
            ("ui.color", ui.color.as_deref()),
        ];
        let mut env_color = None;
        for (src, cand) in color_candidates {
            let Some(raw) = cand else { continue };
            match parse_env_color(raw) {
                Ok(parsed) => {
                    env_color = parsed;
                    break;
                }
                Err(err) => {
                    eprintln!("frog: warning: ignoring invalid {}: {}", src, err);
                }
            }
        }

        let max_history = config_file
            .as_ref()
            .and_then(|c| c.defaults.as_ref())
            .and_then(|d| d.max_history)
            .unwrap_or(1000);

        // F2 session browser auto-refresh interval, seconds. Default 180, 0 = manual only.
        // Precedence: CLI flag / FROG_SESSION_REFRESH_SECS env > FROG_SESSION_REFRESH
        // env alias > .env (either key) > config.yml defaults.session_refresh_secs
        // (alias: session_refresh) > built-in default.
        fn parse_refresh(s: &str, src: &str) -> Option<u64> {
            match s.trim().parse::<u64>() {
                Ok(n) => Some(n),
                Err(_) if !s.trim().is_empty() => {
                    eprintln!(
                        "frog: warning: ignoring invalid {}='{}' (expected seconds)",
                        src, s
                    );
                    None
                }
                _ => None,
            }
        }
        let session_refresh_secs = args
            .session_refresh_secs
            .or_else(|| env_get("FROG_SESSION_REFRESH").and_then(|s| parse_refresh(&s, "FROG_SESSION_REFRESH")))
            .or_else(|| {
                dotenv_map
                    .get("FROG_SESSION_REFRESH_SECS")
                    .or_else(|| dotenv_map.get("FROG_SESSION_REFRESH"))
                    .and_then(|s| {
                        parse_refresh(
                            s,
                            if dotenv_map.contains_key("FROG_SESSION_REFRESH_SECS") {
                                "FROG_SESSION_REFRESH_SECS (.env)"
                            } else {
                                "FROG_SESSION_REFRESH (.env)"
                            },
                        )
                    })
            })
            .or_else(|| {
                config_file
                    .as_ref()
                    .and_then(|c| c.defaults.as_ref())
                    .and_then(|d| d.session_refresh_secs)
            })
            .unwrap_or(180);

        // Custom clipboard copy helper (reads text on stdin).
        // Security: never read from `./.env` (untrusted CWD must not supply a
        // shell command). Precedence: FROG_CLIPBOARD_CMD real env > config.yml.
        let clipboard_command = env_get("FROG_CLIPBOARD_CMD")
            .or_else(|| {
                config_file
                    .as_ref()
                    .and_then(|c| c.defaults.as_ref())
                    .and_then(|d| d.clipboard_command.clone())
            })
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let mut saved_connections = config_file
            .as_ref()
            .and_then(|c| c.connections.clone())
            .unwrap_or_default();
        saved_connections.extend(extra_saved);

        // Security: like `FROG_CONFIG`, `FROG_KEYBINDINGS` is never read from `./.env`.
        let keybindings = Keybindings::load(args.keybindings_file.as_deref());

        Config {
            connection,
            ui,
            max_rows,
            autocommit,
            max_history,
            session_refresh_secs,
            clipboard_command,
            mouse_capture,
            env_color,
            saved_connections,
            keybindings,
        }
    }

    fn saved_entry(connection: &ConnectionParams) -> Vec<ConnectionEntry> {
        if connection.user.is_empty() || connection.host.is_empty() {
            return vec![];
        }
        vec![ConnectionEntry {
            // Do not retain the plaintext password in the saved list.
            name: connection.display_name(),
            host: connection.host.clone(),
            port: connection.port,
            service: connection.service.clone(),
            user: connection.user.clone(),
            password: None,
            db_type: Some(connection.db_type),
            database: Some(connection.database.clone()),
            sslmode: connection.sslmode.clone(),
            color: None,
        }]
    }

    fn params_from_entry(entry: &ConnectionEntry) -> ConnectionParams {
        let db_type = entry.db_type.unwrap_or(DbType::Oracle);
        let (service, database) = match db_type {
            DbType::Oracle => {
                let mut service = entry.service.clone();
                if service.is_empty() {
                    service = entry.database.clone().unwrap_or_default();
                }
                if service.is_empty() {
                    service = String::from("ORCL");
                }
                let database = service.clone();
                (service, database)
            }
            DbType::Postgres => {
                let mut database = entry.database.clone().unwrap_or_default();
                if database.is_empty() {
                    database = entry.service.clone();
                }
                if database.is_empty() {
                    database = default_pg_database(&entry.user);
                }
                let service = database.clone();
                (service, database)
            }
        };
        ConnectionParams {
            db_type,
            host: entry.host.clone(),
            port: entry.port,
            service,
            database,
            user: entry.user.clone(),
            password: entry.password.clone(),
            sslmode: entry.sslmode.clone(),
        }
    }

    fn resolve_connection(
        args: &CliArgs,
        dotenv: &std::collections::HashMap<String, String>,
        named: Option<&ConnectionEntry>,
    ) -> ConnectionParams {
        // Tiers per setting: CLI-or-real-env (tier 1) > `.env` map (tier 2) >
        // connect-string value > built-in default. A connect string never
        // overrides tier-1 fields, so real `PG*`/`ORACLE_*` vars always beat a
        // `.env` `ORACLE_CONNECT`.
        let denv = |k: &str| dotenv.get(k).cloned().filter(|s| !s.is_empty());

        // Connect string source + its tier.
        let cs_tier1 = args.connect_string.clone().or_else(|| env_get("DATABASE_URL"));
        let cs_text = cs_tier1.clone().or_else(|| {
            denv("ORACLE_CONNECT").or_else(|| denv("DATABASE_URL"))
        });
        let cs_is_tier1 = cs_tier1.is_some();
        let parsed = cs_text.as_deref().map(parse_connect_string);

        // Tier 1: CLI flags (via clap) or real process env.
        // Warn loudly on invalid numeric env instead of silently defaulting.
        fn parse_port_env(key: &str) -> Option<u16> {
            match env_get(key) {
                Some(s) => match s.trim().parse::<u16>() {
                    Ok(p) => Some(p),
                    Err(_) => {
                        eprintln!(
                            "frog: warning: ignoring invalid {}='{}' (expected 1-65535)",
                            key, s
                        );
                        None
                    }
                },
                None => None,
            }
        }
        let cli_host_explicit =
            cli_flag_present(&["-H", "--host"]);
        let cli_user_explicit =
            cli_flag_present(&["-U", "--user"]);
        let cli_port_explicit = args.port.is_some() && cli_flag_present(&["-P", "--port"]);
        // args.host/user merge CLI + ORACLE_* env via clap; keep the raw
        // backend-specific env values too so the backend can prefer its own.
        let oracle_host_env = env_get("ORACLE_HOST");
        let pg_host_env = env_get("PGHOST");
        let oracle_user_env = env_get("ORACLE_USER");
        let pg_user_env = env_get("PGUSER");
        let t1_host_generic = args
            .host
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| pg_host_env.clone());
        let t1_port_generic = args.port.or_else(|| {
            parse_port_env("PGPORT").or_else(|| parse_port_env("ORACLE_PORT"))
        });
        let t1_service = args.service.clone().filter(|s| !s.is_empty());
        let t1_database = args
            .database
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| env_get("PGDATABASE"));
        let t1_db_type = match args.db_type.as_deref() {
            Some(t) => match t.parse::<DbType>() {
                Ok(db_type) => Some(db_type),
                Err(e) => {
                    eprintln!("frog: warning: {} — using oracle", e);
                    Some(DbType::Oracle)
                }
            },
            None => None,
        };

        // Tier 2: `.env` map (already excludes keys set in the real env).
        fn parse_dotenv_port(v: Option<String>, key: &str) -> Option<u16> {
            match v {
                Some(s) => match s.trim().parse::<u16>() {
                    Ok(p) => Some(p),
                    Err(_) if !s.trim().is_empty() => {
                        eprintln!(
                            "frog: warning: ignoring invalid {}='{}' in .env (expected 1-65535)",
                            key, s
                        );
                        None
                    }
                    _ => None,
                },
                None => None,
            }
        }
        let t2_oracle_host = denv("ORACLE_HOST");
        let t2_pg_host = denv("PGHOST");
        let t2_host_generic = t2_oracle_host.clone().or(t2_pg_host.clone());
        let t2_port_generic = parse_dotenv_port(
            denv("ORACLE_PORT").or_else(|| denv("PGPORT")),
            "ORACLE_PORT/PGPORT",
        );
        let t2_service = denv("ORACLE_SERVICE");
        let t2_database = denv("PGDATABASE");
        let t2_oracle_user = denv("ORACLE_USER");
        let t2_pg_user = denv("PGUSER");
        let t2_user_generic = t2_oracle_user.clone().or(t2_pg_user.clone());
        let t2_oracle_password = denv("ORACLE_PASSWORD");
        let t2_pg_password = denv("PGPASSWORD");
        let t2_db_type = denv("FROG_DB_TYPE").and_then(|t| t.parse::<DbType>().ok());

        // Tier 3: named saved connection (`-c/--connection` from config.yml).
        let named_params = named.map(Self::params_from_entry);
        let t3_db_type = named_params.as_ref().map(|p| p.db_type);
        let t3_host = named_params
            .as_ref()
            .map(|p| p.host.clone())
            .filter(|s| !s.is_empty());
        let t3_port = named_params.as_ref().map(|p| p.port).filter(|p| *p != 0);
        let t3_service = named_params
            .as_ref()
            .map(|p| p.service.clone())
            .filter(|s| !s.is_empty());
        let t3_database = named_params
            .as_ref()
            .map(|p| p.database.clone())
            .filter(|s| !s.is_empty());
        let t3_user = named_params
            .as_ref()
            .map(|p| p.user.clone())
            .filter(|s| !s.is_empty());
        let t3_password = named_params.as_ref().and_then(|p| p.password.clone());

        // Garbage connect strings (no usable fields) must not force the
        // Oracle backend and defeat PG auto-detection.
        let parsed_meaningful = parsed.as_ref().is_some_and(|p| {
            p.host.is_some()
                || p.port.is_some()
                || p.service.is_some()
                || p.database.is_some()
                || !p.user.is_empty()
                || p.password.is_some()
        });
        let cs_db_type = if parsed_meaningful {
            parsed.as_ref().map(|p| p.db_type)
        } else {
            if cs_text.is_some() {
                eprintln!(
                    "frog: warning: ignoring unrecognized connect string (no KEY=VAL pairs or postgres:// URL found)"
                );
            }
            None
        };

        // Backend: tier 1 > connect string > tier 2 > named > auto-detect > oracle.
        let db_type = t1_db_type
            .or(cs_db_type)
            .or(t2_db_type)
            .or(t3_db_type)
            .unwrap_or_else(|| {
            if t1_database.is_some() {
                return DbType::Postgres;
            }
            let pg_set = ["PGHOST", "PGPORT", "PGDATABASE", "PGUSER", "PGPASSWORD"]
                .iter()
                .any(|k| env_get(k).is_some() || dotenv.contains_key(*k));
            let oracle_set = ["ORACLE_HOST", "ORACLE_PORT", "ORACLE_SERVICE", "ORACLE_USER"]
                .iter()
                .any(|k| env_get(k).is_some() || dotenv.contains_key(*k));
            if pg_set && !oracle_set {
                DbType::Postgres
            } else {
                DbType::Oracle
            }
        });

        // Backend-aware tier-1/tier-2 picks: explicit CLI wins outright;
        // otherwise the active backend's env vars beat the other backend's.
        // (Previously ORACLE_* always beat PG* even for postgres targets.)
        let (t1_host, t1_port, t1_user, t1_password_be, t2_host, t2_port, t2_user, t2_password_be) =
            match db_type {
                DbType::Postgres => (
                    if cli_host_explicit {
                        t1_host_generic.clone()
                    } else {
                        pg_host_env.clone().or(t1_host_generic.clone())
                    },
                    if cli_port_explicit {
                        t1_port_generic
                    } else {
                        parse_port_env("PGPORT").or(t1_port_generic)
                    },
                    if cli_user_explicit {
                        args.user.clone().filter(|s| !s.is_empty())
                    } else {
                        pg_user_env.clone().or_else(|| {
                            args.user.clone().filter(|s| !s.is_empty())
                        })
                    },
                    env_get("PGPASSWORD"),
                    t2_pg_host.clone().or(t2_host_generic.clone()),
                    parse_dotenv_port(denv("PGPORT"), "PGPORT")
                        .or(t2_port_generic),
                    t2_pg_user.clone().or(t2_user_generic.clone()),
                    t2_pg_password.clone(),
                ),
                DbType::Oracle => (
                    if cli_host_explicit {
                        t1_host_generic.clone()
                    } else {
                        oracle_host_env.clone().or(t1_host_generic.clone())
                    },
                    t1_port_generic,
                    if cli_user_explicit {
                        args.user.clone().filter(|s| !s.is_empty())
                    } else {
                        oracle_user_env.clone().or_else(|| {
                            args.user.clone().filter(|s| !s.is_empty())
                        })
                    },
                    env_get("ORACLE_PASSWORD"),
                    t2_oracle_host.clone().or(t2_host_generic.clone()),
                    t2_port_generic,
                    t2_oracle_user.clone().or(t2_user_generic.clone()),
                    t2_oracle_password.clone(),
                ),
            };

        // A connect descriptor belongs to its backend: when the final backend
        // differs from the descriptor's, its endpoint, credentials, and TLS
        // mode are dropped so passwords never leak across backends. Names
        // (service/database) are kept, since `-S` doubles as a dbname alias.
        let cs_matches_backend = parsed
            .as_ref()
            .is_some_and(|p| parsed_meaningful && p.db_type == db_type);
        let (cs_host, cs_port) = if cs_matches_backend {
            let p = parsed.as_ref().unwrap();
            (p.host.clone(), p.port)
        } else {
            (None, None)
        };
        let cs_service = if parsed_meaningful {
            parsed.as_ref().and_then(|p| p.service.clone())
        } else {
            None
        };
        let cs_database = if parsed_meaningful {
            parsed.as_ref().and_then(|p| p.database.clone())
        } else {
            None
        };
        let cs_user = if cs_matches_backend {
            parsed
                .as_ref()
                .map(|p| p.user.clone())
                .filter(|s| !s.is_empty())
        } else {
            None
        };
        let cs_password = if cs_matches_backend {
            parsed.as_ref().and_then(|p| p.password.clone())
        } else {
            None
        };
        let cs_sslmode = if cs_matches_backend {
            parsed.as_ref().and_then(|p| p.sslmode.clone())
        } else {
            None
        };

        let host = t1_host
            .or(cs_host)
            .or(t2_host)
            .or(t3_host)
            .unwrap_or_else(|| String::from("localhost"));
        let port = t1_port
            .or(cs_port)
            .or(t2_port)
            .or(t3_port)
            .unwrap_or_else(|| db_type.default_port());
        let mut service = t1_service
            .or(cs_service)
            .or(t2_service)
            .or(t3_service)
            .unwrap_or_default();
        let mut database = t1_database
            .or(cs_database)
            .or(t2_database)
            .or(t3_database)
            .unwrap_or_default();
        let user = t1_user
            .or(cs_user)
            .or(t2_user)
            .or(t3_user)
            .unwrap_or_default();
        // Password order: explicit tier-1 env > tier-1 connect string >
        // tier-2 env > tier-2 connect string > named entry. A connect string
        // never overrides explicit password env vars (per-setting precedence).
        let password = t1_password_be
            .or(if cs_is_tier1 { cs_password.clone() } else { None })
            .or(t2_password_be)
            .or(if cs_is_tier1 { None } else { cs_password })
            .or(t3_password);

        match db_type {
            DbType::Oracle => {
                if service.is_empty() {
                    service = database.clone();
                }
                if service.is_empty() {
                    service = String::from("ORCL");
                }
                database = service.clone();
            }
            DbType::Postgres => {
                if database.is_empty() {
                    database = service.clone();
                }
                if database.is_empty() {
                    database = default_pg_database(&user);
                }
                service = database.clone();
            }
        }

        let t1_sslmode = env_get("PGSSLMODE").or_else(|| env_get("FROG_SSLMODE"));
        let t2_sslmode = denv("PGSSLMODE").or_else(|| denv("FROG_SSLMODE"));
        let t3_sslmode = named
            .filter(|e| e.db_type.unwrap_or(DbType::Oracle) == db_type)
            .and_then(|e| e.sslmode.clone())
            .filter(|s| !s.is_empty());
        let sslmode = t1_sslmode
            .or(if cs_is_tier1 { cs_sslmode.clone() } else { None })
            .or(t2_sslmode)
            .or(if cs_is_tier1 { None } else { cs_sslmode })
            .or(t3_sslmode)
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());

        ConnectionParams {
            db_type,
            host,
            port,
            service,
            database,
            user,
            password,
            sslmode,
        }
    }

}

/// Default postgres database: the user name, else `postgres` (psql convention).
fn default_pg_database(user: &str) -> String {
    if user.is_empty() {
        String::from("postgres")
    } else {
        user.to_string()
    }
}

/// Every env var frog reads for connection setup (used for the "nothing
/// configured me" startup hint).
const CONN_ENV_KEYS: &[&str] = &[
    "ORACLE_CONNECT",
    "ORACLE_HOST",
    "ORACLE_PORT",
    "ORACLE_SERVICE",
    "ORACLE_USER",
    "ORACLE_PASSWORD",
    "FROG_DB_TYPE",
    "FROG_CONNECTION",
    "PGHOST",
    "PGPORT",
    "PGDATABASE",
    "PGUSER",
    "PGPASSWORD",
    "DATABASE_URL",
];

/// Whether the connection is just built-in defaults (nothing was configured).
fn is_default_target(c: &ConnectionParams) -> bool {
    c.host == "localhost"
        && c.port == c.db_type.default_port()
        && ((c.db_type == DbType::Oracle && c.service == "ORCL")
            || (c.db_type == DbType::Postgres && c.database == "postgres"))
}

/// Whether any connection-related CLI flag was passed (exact or `--flag=value`).
fn cli_gave_connection() -> bool {
    const FLAGS: &[&str] = &[
        "-H", "--host", "-P", "--port", "-S", "--service", "-D", "--database", "-U",
        "--user", "-d", "--connect-string", "--db-type", "-c", "--connection",
    ];
    std::env::args().skip(1).any(|a| {
        FLAGS
            .iter()
            .any(|f| a == *f || a.starts_with(&format!("{}=", f)))
    })
}

/// Whether any of the given CLI flags was passed explicitly (exact, `=value`,
/// or short-flag-attached `-Hvalue` form).
fn cli_flag_present(names: &[&str]) -> bool {
    std::env::args().skip(1).any(|a| {
        names.iter().any(|f| {
            if f.starts_with("--") {
                a == *f || a.starts_with(&format!("{}=", f))
            } else {
                // Short flag: `-H`, `-H=value`, or attached `-Hvalue`.
                a == *f || a.starts_with(&format!("{}=", f)) || (a.starts_with(f) && a.len() > f.len() && !a.starts_with("--"))
            }
        })
    })
}

/// Real (process) env var, ignoring empty values. (The `.env` map is never
/// injected into the process env, so this is always the real environment.)
fn env_get(key: &str) -> Option<String> {
    env_get_public(key)
}

/// `pub(crate)` accessor for `env_get` (used by the postgres TLS plumbing).
pub(crate) fn env_get_public(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|s| !s.is_empty())
}

/// Parse a dotenv truthy flag (`1`/`true`/`yes`/`on`).
fn dotenv_flag(map: &std::collections::HashMap<String, String>, key: &str) -> bool {
    map.get(key).map(|s| {
        matches!(
            s.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    }).unwrap_or(false)
}

/// A connect string broken into fields. `None` = key absent (resolve applies
/// tiers/defaults). The environment is never consulted here.
struct ParsedConnect {
    db_type: DbType,
    host: Option<String>,
    port: Option<u16>,
    service: Option<String>,
    database: Option<String>,
    user: String,
    password: Option<String>,
    sslmode: Option<String>,
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            } else {
                // Stray '%' (not hex): keep it verbatim instead of dropping.
                out.push(bytes[i]);
                i += 1;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_postgres_url(cs: &str) -> Option<ParsedConnect> {
    let rest = cs
        .strip_prefix("postgres://")
        .or_else(|| cs.strip_prefix("postgresql://"))?;
    // Extract `?sslmode=...` from URL query parameters so TLS intent in
    // `DATABASE_URL` / `-d postgres://...` is honored rather than silently ignored.
    let (rest, query) = match rest.split_once('?') {
        Some((r, q)) => (r, Some(q)),
        None => (rest, None),
    };
    let mut sslmode: Option<String> = None;
    if let Some(q) = query {
        for pair in q.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                if k.trim().eq_ignore_ascii_case("sslmode") {
                    let val = percent_decode(v.trim()).trim().to_ascii_lowercase();
                    if !val.is_empty() {
                        sslmode = Some(val);
                    }
                }
            }
        }
    }
    // [user[:password]@]host[:port][/dbname]
    let (auth, hostpart) = match rest.rsplit_once('@') {
        Some((a, h)) => (a, h),
        None => ("", rest),
    };
    let (user, password) = match auth.split_once(':') {
        Some((u, p)) => (
            percent_decode(u),
            Some(percent_decode(p)).filter(|s| !s.is_empty()),
        ),
        None => (percent_decode(auth), None),
    };
    let (hostport, database) = match hostpart.split_once('/') {
        Some((h, d)) => (h, percent_decode(d)),
        None => (hostpart, String::new()),
    };
    let (host, port) = if let Some(after_open) = hostport.strip_prefix('[') {
        match after_open.split_once(']') {
            Some((ipv6, tail)) => (
                (!ipv6.is_empty()).then(|| ipv6.to_string()),
                tail.strip_prefix(':').and_then(|p| {
                    if p.is_empty() {
                        None
                    } else {
                        match p.parse::<u16>() {
                            Ok(n) => Some(n),
                            Err(_) => {
                                eprintln!(
                                    "frog: warning: ignoring invalid port ':{}' in URL",
                                    p
                                );
                                None
                            }
                        }
                    }
                }),
            ),
            // Unbalanced '[': reject the endpoint instead of passing
            // brackets to the driver (which would fail confusingly).
            None => {
                eprintln!(
                    "frog: warning: ignoring malformed IPv6 host '{}' (missing ']')",
                    hostport
                );
                (None, None)
            }
        }
    } else {
        match hostport.rsplit_once(':') {
            Some((h, p)) => (
                (!h.is_empty()).then(|| percent_decode(h)),
                if p.is_empty() {
                    None
                } else {
                    match p.parse::<u16>() {
                        Ok(n) => Some(n),
                        Err(_) => {
                            eprintln!(
                                "frog: warning: ignoring invalid port ':{}' in URL",
                                p
                            );
                            None
                        }
                    }
                },
            ),
            None => ((!hostport.is_empty()).then(|| percent_decode(hostport)), None),
        }
    };
    let database = (!database.is_empty()).then_some(database);
    Some(ParsedConnect {
        db_type: DbType::Postgres,
        host,
        port,
        service: database.clone(),
        database,
        user,
        password,
        sslmode,
    })
}

fn parse_connect_string(cs: &str) -> ParsedConnect {
    if let Some(params) = parse_postgres_url(cs.trim()) {
        return params;
    }

    let normalized = cs.trim().trim_end_matches(';');
    let mut host: Option<String> = None;
    let mut port: Option<u16> = None;
    let mut service: Option<String> = None;
    let mut database: Option<String> = None;
    let mut user = String::new();
    let mut password: Option<String> = None;
    let mut db_type: Option<DbType> = None;
    let mut sslmode: Option<String> = None;

    for part in normalized.split(';') {
        // split_once keeps '=' inside values (e.g. base64 passwords).
        if let Some((key, value)) = part.trim().split_once('=') {
            match key.trim().to_ascii_uppercase().as_str() {
                "HOST" => host = Some(value.trim().to_string()),
                "PORT" => match value.trim().parse::<u16>() {
                    Ok(p) => port = Some(p),
                    Err(_) if !value.trim().is_empty() => eprintln!(
                        "frog: warning: ignoring invalid PORT '{}' in connect string",
                        value.trim()
                    ),
                    _ => {}
                },
                "SERVICE_NAME" | "SERVICE" => service = Some(value.trim().to_string()),
                "DATABASE" | "DBNAME" | "DB" => database = Some(value.trim().to_string()),
                "DB_TYPE" | "DBTYPE" | "TYPE" => {
                    if let Ok(t) = value.trim().parse::<DbType>() {
                        db_type = Some(t);
                    }
                }
                "USER" => user = value.trim().to_string(),
                // Surrounding whitespace around the value is a separator,
                // not part of the password (use a URL-encoded connect string
                // if the password itself starts/ends with spaces).
                "PASSWORD" => password = Some(value.trim().to_string()),
                "SSLMODE" => {
                    let v = value.trim().to_ascii_lowercase();
                    if !v.is_empty() {
                        sslmode = Some(v);
                    }
                }
                _ => {}
            }
        }
    }

    // Infer the backend when not stated explicitly.
    let db_type = db_type.unwrap_or_else(|| {
        if database.is_some() && service.is_none() {
            DbType::Postgres
        } else {
            DbType::Oracle
        }
    });
    // `-S` and `DATABASE=` are aliases: fill the missing side.
    if service.is_none() {
        service = database.clone();
    }
    if database.is_none() {
        database = service.clone();
    }

    ParsedConnect {
        db_type,
        host,
        port,
        service,
        database,
        user,
        password,
        sslmode,
    }
}

fn load_config_file(path: Option<&Path>) -> Option<ConfigFile> {
    let try_paths: Vec<PathBuf> = if let Some(p) = path {
        vec![p.to_path_buf()]
    } else {
        let mut paths = Vec::new();
        if let Some(d) = dirs::config_dir() {
            paths.push(d.join("frog/config.yml"));
            paths.push(d.join("frog/config.yaml"));
        }
        paths
    };

    // Surface config load/parse problems on stderr instead of silently using
    // defaults, so misconfiguration isn't invisible to the user.
    // Try every candidate: an unreadable/unparseable config.yml falls
    // through to config.yaml instead of discarding the whole file.
    let mut found_missing = Vec::new();
    let mut last_error: Option<String> = None;
    for p in &try_paths {
        if !p.exists() {
            found_missing.push(p.clone());
            continue;
        }
        const MAX_CONFIG_BYTES: u64 = 1024 * 1024;
        let file_meta = match std::fs::metadata(p) {
            Ok(meta) if !meta.is_file() => {
                last_error = Some(format!("config '{}' is not a regular file", p.display()));
                continue;
            }
            Ok(meta) if meta.len() > MAX_CONFIG_BYTES => {
                last_error = Some(format!(
                    "config '{}' exceeds {} byte limit",
                    p.display(),
                    MAX_CONFIG_BYTES
                ));
                continue;
            }
            Err(e) => {
                last_error = Some(format!("could not stat config '{}': {}", p.display(), e));
                continue;
            }
            Ok(meta) => meta,
        };
        match std::fs::read_to_string(p) {
            Ok(contents) => match serde_yaml::from_str::<ConfigFile>(&contents) {
                Ok(cfg) => {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let has_secret = cfg.connections.as_ref().is_some_and(|list| {
                            list.iter()
                                .any(|c| c.password.as_deref().is_some_and(|pw| !pw.is_empty()))
                        });
                        let mode = file_meta.permissions().mode() & 0o777;
                        if has_secret && (mode & 0o077) != 0 {
                            eprintln!(
                                "frog: warning: '{}' has loose permissions ({:04o}) and contains saved passwords; run `chmod 600 {}`",
                                p.display(),
                                mode,
                                p.display()
                            );
                        }
                    }
                    if let Some(err) = last_error.take() {
                        eprintln!("frog: warning: {}", err);
                    }
                    return Some(cfg);
                }
                Err(e) => {
                    last_error = Some(format!(
                        "could not parse config '{}': {}",
                        p.display(),
                        e
                    ));
                    continue;
                }
            },
            Err(e) => {
                last_error = Some(format!(
                    "could not read config '{}': {}",
                    p.display(),
                    e
                ));
                continue;
            }
        }
    }
    if let Some(err) = last_error {
        eprintln!("frog: warning: {}", err);
    }

    // An explicit -f path that doesn't exist is a hard error worth flagging.
    if let Some(p) = path {
        if found_missing.iter().any(|x| x == p) {
            eprintln!("frog: warning: config file not found: '{}'", p.display());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cli_parse_connect_string_without_user() {
        // parse_from reads process env: exclude env-mutating tests.
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let args = CliArgs::parse_from([
            "frog",
            "-d",
            "host=localhost;port=1521;service_name=ORCL;user=scott",
        ]);
        assert_eq!(
            args.connect_string.as_deref(),
            Some("host=localhost;port=1521;service_name=ORCL;user=scott")
        );
        assert_eq!(args.user, None);
    }

    #[test]
    fn test_parse_connect_string() {
        let params = parse_connect_string(
            "host=myhost;port=1522;service_name=mysvc;user=myuser;password=mypass",
        );
        assert_eq!(params.db_type, DbType::Oracle);
        assert_eq!(params.host.as_deref(), Some("myhost"));
        assert_eq!(params.port, Some(1522));
        assert_eq!(params.service.as_deref(), Some("mysvc"));
        assert_eq!(params.user, "myuser");
        assert_eq!(params.password.as_deref(), Some("mypass"));
    }

    #[test]
    fn test_parse_connect_string_value_with_equals_and_mixed_case() {
        let params =
            parse_connect_string("Host=db1;Password=ab==cd;SERVICE_NAME=orcl;User=u");
        assert_eq!(params.host.as_deref(), Some("db1"));
        assert_eq!(params.password.as_deref(), Some("ab==cd"));
        assert_eq!(params.service.as_deref(), Some("orcl"));
        assert_eq!(params.user, "u");
    }

    #[test]
    fn test_parse_postgres_url() {
        let params = parse_connect_string("postgres://scott@db1.local:5432/myapp");
        assert_eq!(params.db_type, DbType::Postgres);
        assert_eq!(params.host.as_deref(), Some("db1.local"));
        assert_eq!(params.port, Some(5432));
        assert_eq!(params.database.as_deref(), Some("myapp"));
        assert_eq!(params.user, "scott");
    }

    #[test]
    fn test_parse_postgres_url_with_password_defaults_port() {
        let params =
            parse_connect_string("postgresql://bob:s3cret@db2/mydb");
        assert_eq!(params.db_type, DbType::Postgres);
        assert_eq!(params.port, None);
        assert_eq!(params.password.as_deref(), Some("s3cret"));
    }

    #[test]
    fn test_parse_postgres_url_percent_decodes_and_handles_ipv6() {
        let params =
            parse_connect_string("postgres://b%40b:p%40ss%3Aw%2Frd@[::1]:5433/my%2Ddb");
        assert_eq!(params.db_type, DbType::Postgres);
        assert_eq!(params.user, "b@b");
        assert_eq!(params.password.as_deref(), Some("p@ss:w/rd"));
        assert_eq!(params.host.as_deref(), Some("::1"));
        assert_eq!(params.port, Some(5433));
        assert_eq!(params.database.as_deref(), Some("my-db"));

        let ipv6_no_port = parse_connect_string("postgresql://u@[fe80::1]/app");
        assert_eq!(ipv6_no_port.host.as_deref(), Some("fe80::1"));
        assert_eq!(ipv6_no_port.port, None);
        assert_eq!(ipv6_no_port.database.as_deref(), Some("app"));
    }

    #[test]
    fn test_parse_pg_keyval() {
        let params =
            parse_connect_string("HOST=db1;PORT=5433;DATABASE=myapp;USER=bob");
        assert_eq!(params.db_type, DbType::Postgres);
        assert_eq!(params.port, Some(5433));
        assert_eq!(params.database.as_deref(), Some("myapp"));
        // Alias: service mirrors database for postgres.
        assert_eq!(params.service.as_deref(), Some("myapp"));
    }

    #[test]
    fn test_parse_keeps_absence() {
        // Absent keys stay absent so resolve can apply tiers/defaults.
        let params = parse_connect_string("USER=bob");
        assert_eq!(params.db_type, DbType::Oracle);
        assert_eq!(params.host, None);
        assert_eq!(params.port, None);
        assert_eq!(params.service, None);
        assert_eq!(params.database, None);
    }

    /// Save/remove process env keys for the test, restoring them on drop.
    /// Tests share one process, so env-mutating tests serialize on ENV_LOCK.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct EnvGuard {
        saved: Vec<(String, Option<String>)>,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl EnvGuard {
        fn clear(keys: &[&str]) -> Self {
            let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let saved = keys
                .iter()
                .map(|k| (k.to_string(), std::env::var(k).ok()))
                .collect();
            for k in keys {
                std::env::remove_var(k);
            }
            Self { saved, _lock: lock }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (k, v) in &self.saved {
                match v {
                    Some(val) => std::env::set_var(k, val),
                    None => std::env::remove_var(k),
                }
            }
        }
    }

    /// Parse args as the real binary would (clap picks up `env = ...`
    /// values), so env handling is tested end to end. Callers must hold
    /// the ENV_LOCK via EnvGuard.
    fn parse_args() -> CliArgs {
        CliArgs::parse_from(["frog"])
    }

    #[test]
    fn resolve_honors_pg_env() {
        let _g = EnvGuard::clear(CONN_ENV_KEYS);
        std::env::set_var("PGHOST", "pg.test");
        std::env::set_var("PGDATABASE", "mydb");
        std::env::set_var("PGUSER", "bob");
        let empty = std::collections::HashMap::new();
        let c = Config::resolve_connection(&parse_args(), &empty, None);
        assert_eq!(c.db_type, DbType::Postgres);
        assert_eq!(c.host, "pg.test");
        assert_eq!(c.port, 5432);
        assert_eq!(c.database, "mydb");
        assert_eq!(c.service, "mydb");
        assert_eq!(c.user, "bob");
    }

    #[test]
    fn resolve_honors_oracle_env() {
        let _g = EnvGuard::clear(CONN_ENV_KEYS);
        std::env::set_var("ORACLE_HOST", "ora.test");
        std::env::set_var("ORACLE_SERVICE", "XE");
        std::env::set_var("ORACLE_USER", "scott");
        let empty = std::collections::HashMap::new();
        let c = Config::resolve_connection(&parse_args(), &empty, None);
        assert_eq!(c.db_type, DbType::Oracle);
        assert_eq!(c.host, "ora.test");
        assert_eq!(c.port, 1521);
        assert_eq!(c.service, "XE");
        assert_eq!(c.user, "scott");
    }

    #[test]
    fn resolve_honors_database_url() {
        let _g = EnvGuard::clear(CONN_ENV_KEYS);
        std::env::set_var("DATABASE_URL", "postgres://bob@db:5433/app");
        let empty = std::collections::HashMap::new();
        let c = Config::resolve_connection(&parse_args(), &empty, None);
        assert_eq!(c.db_type, DbType::Postgres);
        assert_eq!(c.host, "db");
        assert_eq!(c.port, 5433);
        assert_eq!(c.database, "app");
        assert_eq!(c.user, "bob");
    }

    #[test]
    fn resolve_real_env_beats_dotenv_connect_string() {
        // The reported bug: a `.env` ORACLE_CONNECT must not override real
        // PG* variables — per setting, env wins over `.env`.
        let _g = EnvGuard::clear(CONN_ENV_KEYS);
        std::env::set_var("FROG_DB_TYPE", "postgres");
        std::env::set_var("PGHOST", "pg.real");
        std::env::set_var("PGDATABASE", "realdb");
        std::env::set_var("PGUSER", "realuser");
        std::env::set_var("PGPASSWORD", "realpw");
        let dotenv: std::collections::HashMap<String, String> = [(
            "ORACLE_CONNECT".to_string(),
            "HOST=ora.env;PORT=1521;SERVICE_NAME=ORCL;USER=envuser;PASSWORD=envpw".to_string(),
        )]
        .into_iter()
        .collect();
        let c = Config::resolve_connection(&parse_args(), &dotenv, None);
        assert_eq!(c.db_type, DbType::Postgres);
        assert_eq!(c.host, "pg.real");
        // Endpoint came from the Oracle descriptor for a Postgres target:
        // dropped in favor of the backend default.
        assert_eq!(c.port, 5432);
        assert_eq!(c.database, "realdb");
        assert_eq!(c.user, "realuser");
        assert_eq!(c.password.as_deref(), Some("realpw"));
    }

    #[test]
    fn resolve_dotenv_applies_when_env_empty() {
        // `.env` alone still configures everything.
        let _g = EnvGuard::clear(CONN_ENV_KEYS);
        let dotenv: std::collections::HashMap<String, String> = [
            ("ORACLE_HOST".to_string(), "ora.env".to_string()),
            ("ORACLE_SERVICE".to_string(), "XE".to_string()),
            ("ORACLE_USER".to_string(), "envuser".to_string()),
        ]
        .into_iter()
        .collect();
        let c = Config::resolve_connection(&parse_args(), &dotenv, None);
        assert_eq!(c.db_type, DbType::Oracle);
        assert_eq!(c.host, "ora.env");
        assert_eq!(c.port, 1521);
        assert_eq!(c.service, "XE");
        assert_eq!(c.user, "envuser");
    }

    #[test]
    fn resolve_named_connection_used_as_fallback_tier() {
        let _g = EnvGuard::clear(CONN_ENV_KEYS);
        let empty = std::collections::HashMap::new();
        let entry = ConnectionEntry {
            name: "pg-dev".into(),
            host: "db1.local".into(),
            port: 5433,
            service: String::new(),
            user: "bob".into(),
            password: None,
            db_type: Some(DbType::Postgres),
            database: Some("myapp".into()),
            sslmode: None,
            color: None,
        };
        let c = Config::resolve_connection(&parse_args(), &empty, Some(&entry));
        assert_eq!(c.db_type, DbType::Postgres);
        assert_eq!(c.host, "db1.local");
        assert_eq!(c.port, 5433);
        assert_eq!(c.database, "myapp");
        assert_eq!(c.user, "bob");

        // Real env beats the named entry per setting.
        std::env::set_var("PGHOST", "pg.real");
        let c2 = Config::resolve_connection(&parse_args(), &empty, Some(&entry));
        assert_eq!(c2.host, "pg.real");
        assert_eq!(c2.port, 5433);
    }

    #[test]
    fn postgres_url_and_keyval_extract_sslmode() {
        let p = parse_postgres_url("postgres://bob:pw@db1:5432/app?sslmode=verify-full&foo=bar")
            .unwrap();
        assert_eq!(p.sslmode.as_deref(), Some("verify-full"));

        let kv = parse_connect_string("HOST=db1;DATABASE=app;USER=bob;SSLMODE=require");
        assert_eq!(kv.sslmode.as_deref(), Some("require"));
    }

    #[test]
    fn resolve_isolates_passwords_across_backends_and_redacts_debug() {
        let _g = EnvGuard::clear(CONN_ENV_KEYS);
        let empty = std::collections::HashMap::new();
        std::env::set_var("ORACLE_PASSWORD", "ora_secret");
        std::env::set_var("PGHOST", "pg.local");
        std::env::set_var("PGUSER", "bob");
        let pg = Config::resolve_connection(&parse_args(), &empty, None);
        assert_eq!(pg.db_type, DbType::Postgres);
        assert_eq!(pg.password, None);

        // Redacted Debug output never contains plaintext secrets.
        let entry = ConnectionEntry {
            name: "prod".into(),
            host: "db1".into(),
            port: 5432,
            service: String::new(),
            user: "bob".into(),
            password: Some("super_secret_pw".into()),
            db_type: Some(DbType::Postgres),
            database: Some("app".into()),
            sslmode: Some("verify-full".into()),
            color: None,
        };
        let dbg_entry = format!("{:?}", entry);
        assert!(!dbg_entry.contains("super_secret_pw"));
        assert!(dbg_entry.contains("[REDACTED]"));

        let params = Config::params_from_entry(&entry);
        let dbg_params = format!("{:?}", params);
        assert!(!dbg_params.contains("super_secret_pw"));
        assert!(dbg_params.contains("[REDACTED]"));
    }

    #[test]
    fn no_mouse_flag_and_config_default_parse() {
        let parsed = CliArgs::try_parse_from(["frog", "--no-mouse"]).expect("parse --no-mouse");
        assert!(parsed.no_mouse);
        let default_args = CliArgs::try_parse_from(["frog"]).expect("parse default");
        assert!(!default_args.no_mouse);

        let cfg: ConfigFile = serde_yaml::from_str("defaults:\n  mouse_capture: false\n")
            .expect("parse yaml");
        assert_eq!(cfg.defaults.and_then(|d| d.mouse_capture), Some(false));
    }

    #[test]
    fn parse_env_color_supports_named_hex_and_none() {
        use ratatui::style::Color;
        assert_eq!(parse_env_color("red").unwrap(), Some(Color::Red));
        assert_eq!(parse_env_color("GREEN").unwrap(), Some(Color::Green));
        assert_eq!(parse_env_color(" blue ").unwrap(), Some(Color::Blue));
        assert_eq!(parse_env_color("yellow").unwrap(), Some(Color::Yellow));
        assert_eq!(parse_env_color("orange").unwrap(), Some(Color::Rgb(255, 165, 0)));
        assert_eq!(parse_env_color("#ff2244").unwrap(), Some(Color::Rgb(0xff, 0x22, 0x44)));
        assert_eq!(parse_env_color("none").unwrap(), None);
        assert_eq!(parse_env_color("off").unwrap(), None);
        assert_eq!(parse_env_color("").unwrap(), None);
        assert!(parse_env_color("notacolor").is_err());
        assert!(parse_env_color("#123").is_err());

        let parsed = CliArgs::try_parse_from(["frog", "--color", "red"]).expect("parse --color");
        assert_eq!(parsed.color.as_deref(), Some("red"));

        let cfg: ConfigFile = serde_yaml::from_str(
            "ui:\n  color: yellow\nconnections:\n  - name: prod\n    host: db1\n    port: 1521\n    service: ORCL\n    user: scott\n    color: red\n",
        )
        .expect("parse yaml");
        assert_eq!(cfg.ui.and_then(|u| u.color).as_deref(), Some("yellow"));
        assert_eq!(
            cfg.connections.unwrap()[0].color.as_deref(),
            Some("red")
        );
    }
}
