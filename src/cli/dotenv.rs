use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Keys frog reads from the environment; these are also picked up from a
/// `.env` file in the current working directory.
const ENV_KEYS: &[&str] = &[
    "ORACLE_CONNECT",
    "ORACLE_HOST",
    "ORACLE_PORT",
    "ORACLE_SERVICE",
    "ORACLE_USER",
    "ORACLE_PASSWORD",
    "FROG_CONFIG",
    "FROG_MAX_ROWS",
    "FROG_NO_AUTOCOMMIT",
    "FROG_SESSION_REFRESH_SECS",
    "FROG_SESSION_REFRESH",
    "FROG_CLIPBOARD_CMD",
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

/// Parse `.env`-style contents: `KEY=VALUE` lines, `#` comments, optional
/// `export` prefix and matching single/double quotes around values.
/// Unquoted inline ` # comment` suffixes are stripped; quoted values keep
/// their content verbatim.
fn parse_dotenv(contents: &str) -> Vec<(String, String)> {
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
        let value = value.trim();
        let value = if value.len() >= 2
            && ((value.starts_with('"') && value.ends_with('"') && value.len() > 1)
                || (value.starts_with('\'') && value.ends_with('\'') && value.len() > 1))
        {
            &value[1..value.len() - 1]
        } else {
            strip_inline_comment(value)
        };
        out.push((key.to_string(), value.to_string()));
    }
    out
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
    // Cap the file size: a multi-GB `.env` (or device node) must not blow up startup.
    const MAX_DOTENV_BYTES: u64 = 1024 * 1024;
    let meta = std::fs::metadata(path).ok()?;
    if meta.len() > MAX_DOTENV_BYTES {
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
    fn allows_frog_clipboard_cmd_in_dotenv() {
        assert!(ENV_KEYS.contains(&"FROG_CLIPBOARD_CMD"));
    }
}
