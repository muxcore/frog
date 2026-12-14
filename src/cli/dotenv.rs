use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Keys frog reads from the environment; these are also picked up from a
/// `.env` file in the current working directory.
/// Security: `FROG_CLIPBOARD_CMD` (shell command execution) and `FROG_CONFIG`
/// (config file redirection) are intentionally excluded so an untrusted
/// `./.env` in a shared directory cannot trigger arbitrary command execution.
const ENV_KEYS: &[&str] = &[
    "ORACLE_CONNECT",
    "ORACLE_HOST",
    "ORACLE_PORT",
    "ORACLE_SERVICE",
    "ORACLE_USER",
    "ORACLE_PASSWORD",
    "FROG_MAX_ROWS",
    "FROG_NO_AUTOCOMMIT",
    "FROG_SESSION_REFRESH_SECS",
    "FROG_SESSION_REFRESH",
    "FROG_CONNECTION",
    "FROG_DB_TYPE",
    "PGHOST",
    "PGPORT",
    "PGDATABASE",
    "PGUSER",
    "PGPASSWORD",
    "PGSSLMODE",
    "FROG_SSLMODE",
    "FROG_MAX_VALUE_BYTES",
    "FROG_COLOR",
    "DATABASE_URL",
];

/// What was read from a `.env` file.
pub struct DotEnvInfo {
    pub path: PathBuf,
    /// Keys whose values were applied (not present in the real environment).
    pub applied: Vec<String>,
    /// Keys present in `.env` but ignored because the real environment wins.
    pub overridden: Vec<String>,
}

fn strip_inline_comment(value: &str) -> &str {
    // Find a '#' preceded by whitespace (or at start) outside quotes.
    // parse_dotenv only calls this for unquoted values, so a simple scan
    // is enough: values with quotes were already handled above.
    let mut prev_is_space = true;
    for (i, c) in value.char_indices() {
        if c == '#' && prev_is_space {
            return value[..i].trim_end();
        }
        prev_is_space = c.is_whitespace();
    }
    value
}

/// Parse `.env`-style contents: `KEY=VALUE` lines, `#` comments, optional
/// `export` prefix and matching single/double quotes around values.
/// Unquoted inline ` # comment` suffixes are stripped; quoted values keep
/// their content verbatim.
fn parse_dotenv(contents: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in contents.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        // `export KEY=..`, `export  KEY=..`, `export\tKEY=..`.
        let line = match line.strip_prefix("export") {
            Some(rest) if rest.starts_with(char::is_whitespace) => rest.trim_start(),
            _ => line,
        };
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty() {
            continue;
        }
        let value = unquote_dotenv_value(value.trim());
        out.push((key.to_string(), value.to_string()));
    }
    out
}

fn unquote_dotenv_value(value: &str) -> &str {
    for q in ['"', '\''] {
        if let Some(rest) = value.strip_prefix(q) {
            // Find the closing quote whose trailing text is empty or a `#` comment.
            for (idx, ch) in rest.char_indices().rev() {
                if ch == q {
                    let tail = rest[idx + 1..].trim_start();
                    if tail.is_empty() || tail.starts_with('#') {
                        return &rest[..idx];
                    }
                }
            }
        }
    }
    strip_inline_comment(value)
}

/// Load `<cwd>/.env` (if any) WITHOUT touching the process environment.
///
/// Returns the summary info plus a map of the values to use as fallbacks:
/// only keys absent from the real environment are included, so precedence
/// stays CLI flag > env var > `.env` > built-in default *per setting*.
/// (An earlier design exported `.env` via `set_var`, which made `.env`
/// values indistinguishable from real env vars and let a `.env`
/// connect string silently beat real `PG*`/`ORACLE_*` variables.)
pub fn load_dotenv() -> Option<(DotEnvInfo, HashMap<String, String>)> {
    let path = PathBuf::from(".env");
    load_from(&path)
}

fn load_from(path: &Path) -> Option<(DotEnvInfo, HashMap<String, String>)> {
    // Cap the file size and require a regular file: a multi-GB `.env` or
    // FIFO/device node must not hang or blow up startup.
    const MAX_DOTENV_BYTES: u64 = 1024 * 1024;
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_DOTENV_BYTES {
        return None;
    }
    let contents = std::fs::read_to_string(path).ok()?;
    let mut info = DotEnvInfo {
        path: path.to_path_buf(),
        applied: Vec::new(),
        overridden: Vec::new(),
    };
    let mut map = HashMap::new();
    // Empty real-env values count as absent everywhere else in resolution
    // (env_get filters them), so they must not block `.env` here either.
    let real_set = |key: &str| {
        std::env::var(key)
            .ok()
            .is_some_and(|s| !s.is_empty())
    };
    for (key, value) in parse_dotenv(&contents) {
        if !ENV_KEYS.contains(&key.as_str()) {
            continue;
        }
        if real_set(&key) {
            if !info.overridden.contains(&key) {
                info.overridden.push(key);
            }
            continue;
        }
        // Last wins on duplicates; count each key once in `applied`.
        if !map.contains_key(&key) {
            info.applied.push(key.clone());
        }
        map.insert(key, value);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let has_secret = map.contains_key("ORACLE_PASSWORD")
            || map.contains_key("PGPASSWORD")
            || map.contains_key("ORACLE_CONNECT")
            || map.contains_key("DATABASE_URL");
        let mode = meta.permissions().mode() & 0o777;
        if has_secret && (mode & 0o077) != 0 {
            eprintln!(
                "frog: warning: '{}' has loose permissions ({:04o}) and contains credentials; run `chmod 600 {}`",
                path.display(),
                mode,
                path.display()
            );
        }
    }
    Some((info, map))
}

/// Human-readable one-liner about what the `.env` file contributed.
impl DotEnvInfo {
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        if !self.applied.is_empty() {
            parts.push(format!("using {}", self.applied.join(", ")));
        }
        if !self.overridden.is_empty() {
            parts.push(format!(
                "ignored {} (set in environment)",
                self.overridden.join(", ")
            ));
        }
        if parts.is_empty() {
            format!("found '{}' but no relevant keys", self.path.display())
        } else {
            format!("'{}': {}", self.path.display(), parts.join("; "))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_basic_entries_and_comments() {
        let vars = parse_dotenv(
            "# comment\nORACLE_HOST=db1\n\nexport ORACLE_PORT=1522\nORACLE_USER='scott'\n\
             ORACLE_PASSWORD=\"ti=ger\"\nNOT_A_FROG_KEY=x\nbroken line\n",
        );
        assert_eq!(
            vars,
            vec![
                ("ORACLE_HOST".into(), "db1".into()),
                ("ORACLE_PORT".into(), "1522".into()),
                ("ORACLE_USER".into(), "scott".into()),
                ("ORACLE_PASSWORD".into(), "ti=ger".into()),
                ("NOT_A_FROG_KEY".into(), "x".into()),
            ]
        );
    }

    #[test]
    fn summary_reports_applied_and_overridden() {
        let info = DotEnvInfo {
            path: PathBuf::from("./.env"),
            applied: vec!["ORACLE_HOST".into()],
            overridden: vec!["ORACLE_USER".into()],
        };
        assert_eq!(
            info.summary(),
            "'./.env': using ORACLE_HOST; ignored ORACLE_USER (set in environment)"
        );
    }

    #[test]
    fn blocks_exec_and_config_keys_in_dotenv() {
        assert!(!ENV_KEYS.contains(&"FROG_CLIPBOARD_CMD"));
        assert!(!ENV_KEYS.contains(&"FROG_CONFIG"));
    }

    #[test]
    fn parses_quoted_values_with_inline_comments() {
        let vars = parse_dotenv("PGPASSWORD=\"my#pass\" # prod\nORACLE_USER='scott' # user\n");
        assert_eq!(
            vars,
            vec![
                ("PGPASSWORD".into(), "my#pass".into()),
                ("ORACLE_USER".into(), "scott".into()),
            ]
        );
    }
}
