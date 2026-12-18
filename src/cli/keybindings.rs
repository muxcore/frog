use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// A single parsed keybinding (e.g. `Ctrl+Q`, `Alt+Shift+Z`, `Ctrl+Home`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct KeySpec {
    pub modifiers: KeyModifiers,
    pub code: KeyCode,
}

impl KeySpec {
    /// Parse a human-readable key spec like `"Ctrl+A"`, `"Alt+Shift+Z"`,
    /// `"Shift+Insert"`, `"F11"`, `"Alt+<"`, `"Space"`, or `"u"`.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let s = raw.trim();
        if s.is_empty() {
            return Err("empty key specification".to_string());
        }

        // Split on '+', preserving a literal trailing '+' (e.g. "Ctrl++").
        let (mods_part, key_part) = if let Some(prefix) = s.strip_suffix("++") {
            (prefix, "+")
        } else if s == "+" {
            ("", "+")
        } else if let Some(idx) = s.rfind('+') {
            (&s[..idx], &s[idx + 1..])
        } else {
            ("", s)
        };

        let mut modifiers = KeyModifiers::NONE;
        if !mods_part.is_empty() {
            for tok in mods_part.split('+') {
                match tok.trim().to_ascii_lowercase().as_str() {
                    "ctrl" | "control" | "c" => modifiers |= KeyModifiers::CONTROL,
                    "alt" | "meta" | "opt" | "option" | "m" => modifiers |= KeyModifiers::ALT,
                    "shift" | "s" => modifiers |= KeyModifiers::SHIFT,
                    other => {
                        return Err(format!(
                            "unknown modifier '{}' in '{}' (expected Ctrl, Alt, or Shift)",
                            other, raw
                        ));
                    }
                }
            }
        }

        let k = key_part.trim();
        let lower = k.to_ascii_lowercase();
        let code = match lower.as_str() {
            "space" | "spc" => KeyCode::Char(' '),
            "enter" | "return" | "ret" | "cr" => KeyCode::Enter,
            "tab" => KeyCode::Tab,
            "backtab" | "btab" => {
                modifiers |= KeyModifiers::SHIFT;
                KeyCode::BackTab
            }
            "backspace" | "bksp" | "bs" => KeyCode::Backspace,
            "delete" | "del" => KeyCode::Delete,
            "insert" | "ins" => KeyCode::Insert,
            "esc" | "escape" => KeyCode::Esc,
            "home" => KeyCode::Home,
            "end" => KeyCode::End,
            "pageup" | "pgup" => KeyCode::PageUp,
            "pagedown" | "pgdn" | "pgdown" => KeyCode::PageDown,
            "left" => KeyCode::Left,
            "right" => KeyCode::Right,
            "up" => KeyCode::Up,
            "down" => KeyCode::Down,
            "null" | "nul" => KeyCode::Null,
            _ if lower.starts_with('f') && (2..=3).contains(&lower.len()) => {
                let num: u8 = lower[1..]
                    .parse()
                    .map_err(|_| format!("unknown key '{}' in '{}'", k, raw))?;
                if (1..=24).contains(&num) {
                    KeyCode::F(num)
                } else {
                    return Err(format!("function key out of range '{}' in '{}'", k, raw));
                }
            }
            _ => {
                let mut chars = k.chars();
                let ch = chars
                    .next()
                    .ok_or_else(|| format!("missing key in '{}'", raw))?;
                if chars.next().is_some() {
                    return Err(format!("unknown key '{}' in '{}'", k, raw));
                }
                if ch.is_ascii_alphabetic() {
                    if modifiers.contains(KeyModifiers::SHIFT) {
                        KeyCode::Char(ch.to_ascii_uppercase())
                    } else if modifiers.is_empty() && ch.is_ascii_uppercase() {
                        // Bare uppercase letter like "U" implies Shift+U.
                        modifiers |= KeyModifiers::SHIFT;
                        KeyCode::Char(ch)
                    } else {
                        KeyCode::Char(ch.to_ascii_lowercase())
                    }
                } else {
                    KeyCode::Char(ch)
                }
            }
        };

        Ok(KeySpec { modifiers, code })
    }

    /// Whether a crossterm `KeyEvent` matches this `KeySpec`.
    /// Accounts for terminal quirks:
    /// - `Ctrl+Space` arriving as `Char('\0')` or `KeyCode::Null`
    /// - `Alt+Shift+Z` / bare `U` arriving as `(ALT, Char('Z'))` or `(ALT|SHIFT, Char('Z'))`
    /// - Shifted punctuation (`<`, `>`, `_`, `?`, `:`, `@`, ...) arriving with or without `SHIFT`
    /// - `Ctrl+a` / `Alt+d` matching both `'a'` and `'A'` when `SHIFT` is not required
    pub fn matches(&self, key: KeyEvent) -> bool {
        let self_base = self.modifiers - KeyModifiers::SHIFT;
        let key_base = key.modifiers - KeyModifiers::SHIFT;
        if self_base != key_base {
            return false;
        }

        match (self.code, key.code) {
            (KeyCode::Char(sc), KeyCode::Char(kc)) => {
                if sc == ' ' && self.modifiers == KeyModifiers::CONTROL && kc == '\0' {
                    return true;
                }
                if sc == ':' && kc == '：' {
                    return true;
                }
                // Crossterm 0.28 decodes ASCII 0x1F (the byte terminals emit
                // for Ctrl+/ and Ctrl+_ over legacy TTY/SSH/tmux) as Ctrl+7
                // (and ESC 0x1F as Ctrl+Alt+7). Kitty CSI-u without
                // REPORT_ALTERNATE_KEYS sends Ctrl+Shift+- for Ctrl+_.
                if self.modifiers.contains(KeyModifiers::CONTROL)
                    && matches!(sc, '/' | '_')
                    && (matches!(kc, '7' | '\x1f')
                        || (sc == '_'
                            && kc == '-'
                            && key.modifiers.contains(KeyModifiers::SHIFT)))
                {
                    return true;
                }
                // Under Kitty CSI-u, Ctrl+? on US keyboards arrives as Ctrl+Shift+/.
                if self.modifiers.contains(KeyModifiers::CONTROL)
                    && sc == '?'
                    && kc == '/'
                    && key.modifiers.contains(KeyModifiers::SHIFT)
                {
                    return true;
                }
                // Fallback when a terminal supports CSI-u without REPORT_ALTERNATE_KEYS:
                // US Alt+Shift+, -> Alt+< and Alt+Shift+. -> Alt+>.
                if self.modifiers.contains(KeyModifiers::ALT)
                    && key.modifiers.contains(KeyModifiers::SHIFT)
                    && ((sc == '<' && kc == ',') || (sc == '>' && kc == '.'))
                {
                    return true;
                }
                if sc.is_ascii_alphabetic() {
                    if self.modifiers.contains(KeyModifiers::SHIFT) {
                        // Explicit Shift: require uppercase char or SHIFT flag.
                        kc.eq_ignore_ascii_case(&sc)
                            && (kc.is_ascii_uppercase()
                                || key.modifiers.contains(KeyModifiers::SHIFT))
                    } else if self.modifiers.is_empty() {
                        // Bare lowercase letter: exact match, no SHIFT.
                        !key.modifiers.contains(KeyModifiers::SHIFT) && kc == sc
                    } else {
                        // Ctrl/Alt + letter without Shift: match lower or upper
                        // without requiring SHIFT (so e.g. Alt+D works when
                        // terminals send `(ALT, Char('D'))`). Callers check
                        // explicit Shift bindings (like Alt+Shift+Z) first.
                        !key.modifiers.contains(KeyModifiers::SHIFT)
                            && kc.eq_ignore_ascii_case(&sc)
                    }
                } else if is_shifted_punctuation(sc) {
                    // Terminals differ on whether SHIFT is reported for '<', '_', '?', ':', etc.
                    kc == sc
                } else {
                    self.modifiers.contains(KeyModifiers::SHIFT)
                        == key.modifiers.contains(KeyModifiers::SHIFT)
                        && kc == sc
                }
            }
            (KeyCode::Char(' '), KeyCode::Null) if self.modifiers == KeyModifiers::CONTROL => true,
            (KeyCode::Null, KeyCode::Char('\0')) => true,
            (KeyCode::BackTab, KeyCode::BackTab) => true,
            (a, b) if a == b => {
                self.modifiers.contains(KeyModifiers::SHIFT)
                    == key.modifiers.contains(KeyModifiers::SHIFT)
            }
            _ => false,
        }
    }
}

fn is_shifted_punctuation(c: char) -> bool {
    matches!(
        c,
        '<' | '>' | '_' | '?' | ':' | '@' | '!' | '#' | '$' | '%' | '^' | '&' | '*' | '(' | ')'
            | '+' | '{' | '}' | '|' | '~' | '"'
    )
}

fn parse_list(specs: &[&str]) -> Vec<KeySpec> {
    specs
        .iter()
        .map(|s| KeySpec::parse(s).unwrap_or_else(|e| panic!("invalid default keybinding: {}", e)))
        .collect()
}

/// Returns true if `key` matches any `KeySpec` in `bindings`.
pub fn matches_any(bindings: &[KeySpec], key: KeyEvent) -> bool {
    bindings.iter().any(|spec| spec.matches(key))
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum KeyList {
    One(String),
    Many(Vec<String>),
}

impl KeyList {
    fn into_vec(self) -> Vec<String> {
        match self {
            KeyList::One(s) => {
                let t = s.trim();
                if t.is_empty() || t.eq_ignore_ascii_case("none") || t.eq_ignore_ascii_case("off") {
                    Vec::new()
                } else {
                    vec![s]
                }
            }
            KeyList::Many(v) => v,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
struct KeybindingsFile {
    #[serde(default)]
    global: BTreeMap<String, KeyList>,
    #[serde(default)]
    query: BTreeMap<String, KeyList>,
    #[serde(default)]
    ctrl_x: BTreeMap<String, KeyList>,
    #[serde(default)]
    editor: BTreeMap<String, KeyList>,
}

/// Global keybindings active in every view (including dialogs and browsers).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlobalKeybindings {
    pub quit: Vec<KeySpec>,
    pub suspend: Vec<KeySpec>,
    pub toggle_mouse: Vec<KeySpec>,
    pub paste: Vec<KeySpec>,
    pub search: Vec<KeySpec>,
}

impl Default for GlobalKeybindings {
    fn default() -> Self {
        Self {
            quit: parse_list(&["Ctrl+Q", "Ctrl+Shift+Q"]),
            suspend: parse_list(&["Ctrl+Z"]),
            toggle_mouse: parse_list(&["Ctrl+M", "Ctrl+Shift+M", "Alt+M", "Alt+Shift+M"]),
            paste: parse_list(&["Ctrl+V", "Ctrl+Shift+V", "Shift+Insert", "Insert"]),
            search: parse_list(&["Ctrl+S"]),
        }
    }
}

/// Keybindings active in the main Query view (editor, results, sidebar).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryKeybindings {
    pub command_bar: Vec<KeySpec>,
    pub new_tab: Vec<KeySpec>,
    pub close_tab: Vec<KeySpec>,
    pub next_tab: Vec<KeySpec>,
    pub prev_tab: Vec<KeySpec>,
    pub connect_dialog: Vec<KeySpec>,
    pub copy_or_cancel: Vec<KeySpec>,
    pub toggle_sidebar: Vec<KeySpec>,
    pub maximize_pane: Vec<KeySpec>,
    pub copy_focused: Vec<KeySpec>,
    pub copy_sql: Vec<KeySpec>,
    pub grow_editor: Vec<KeySpec>,
    pub shrink_editor: Vec<KeySpec>,
    pub next_page: Vec<KeySpec>,
    pub cycle_format: Vec<KeySpec>,
    pub toggle_transpose: Vec<KeySpec>,
    pub toggle_differences: Vec<KeySpec>,
    pub next_pane: Vec<KeySpec>,
    pub prev_pane: Vec<KeySpec>,
    pub execute_statement: Vec<KeySpec>,
    pub execute_script: Vec<KeySpec>,
    pub help: Vec<KeySpec>,
    pub session_view: Vec<KeySpec>,
    pub history: Vec<KeySpec>,
    pub describe_object: Vec<KeySpec>,
    pub performance: Vec<KeySpec>,
    pub db_explorer: Vec<KeySpec>,
    pub ctrl_x_prefix: Vec<KeySpec>,
}

impl Default for QueryKeybindings {
    fn default() -> Self {
        Self {
            command_bar: parse_list(&["Ctrl+:", "Ctrl+;"]),
            new_tab: parse_list(&["Ctrl+T"]),
            close_tab: parse_list(&["Ctrl+W"]),
            next_tab: parse_list(&["Alt+Right", "Ctrl+Right"]),
            prev_tab: parse_list(&["Alt+Left", "Ctrl+Left"]),
            connect_dialog: parse_list(&["Ctrl+O"]),
            copy_or_cancel: parse_list(&["Ctrl+C"]),
            toggle_sidebar: parse_list(&["Ctrl+B"]),
            maximize_pane: parse_list(&["F11"]),
            copy_focused: parse_list(&["Ctrl+Y"]),
            copy_sql: parse_list(&["Alt+Y"]),
            grow_editor: parse_list(&["Alt+Up"]),
            shrink_editor: parse_list(&["Alt+Down"]),
            next_page: parse_list(&["Ctrl+F"]),
            cycle_format: parse_list(&["Ctrl+D"]),
            toggle_transpose: parse_list(&["Alt+T"]),
            toggle_differences: parse_list(&["Alt+D"]),
            next_pane: parse_list(&["Tab"]),
            prev_pane: parse_list(&["Shift+BackTab"]),
            execute_statement: parse_list(&["Ctrl+Enter", "Alt+Enter", "Ctrl+J", "F8", "F9"]),
            execute_script: parse_list(&["F5", "Ctrl+R"]),
            help: parse_list(&["F1"]),
            session_view: parse_list(&["F2"]),
            history: parse_list(&["F3"]),
            describe_object: parse_list(&["F4"]),
            performance: parse_list(&["F6"]),
            db_explorer: parse_list(&["F12"]),
            ctrl_x_prefix: parse_list(&["Ctrl+X"]),
        }
    }
}

/// Second key pressed after `query.ctrl_x_prefix` (default `Ctrl+X`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CtrlXKeybindings {
    pub find_file: Vec<KeySpec>,
    pub dired: Vec<KeySpec>,
    pub kill_buffer: Vec<KeySpec>,
    pub save_file: Vec<KeySpec>,
    pub save_file_as: Vec<KeySpec>,
    pub new_file: Vec<KeySpec>,
    pub undo: Vec<KeySpec>,
    pub redo: Vec<KeySpec>,
    pub toggle_mark: Vec<KeySpec>,
    pub quit: Vec<KeySpec>,
    pub cancel: Vec<KeySpec>,
}

impl Default for CtrlXKeybindings {
    fn default() -> Self {
        Self {
            find_file: parse_list(&["Ctrl+F"]),
            dired: parse_list(&["d", "Ctrl+D"]),
            kill_buffer: parse_list(&["k", "Shift+K", "Ctrl+K"]),
            save_file: parse_list(&["Ctrl+S"]),
            save_file_as: parse_list(&["Ctrl+W"]),
            new_file: parse_list(&["Ctrl+N"]),
            undo: parse_list(&["u", "Ctrl+U"]),
            redo: parse_list(&["Shift+U", "Ctrl+Shift+U"]),
            toggle_mark: parse_list(&["Space", "m", "Shift+M"]),
            quit: parse_list(&["Ctrl+C", "Ctrl+Q"]),
            cancel: parse_list(&["Ctrl+G", "Esc"]),
        }
    }
}

/// Keybindings active when the SQL Editor pane has focus.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorKeybindings {
    pub complete: Vec<KeySpec>,
    pub line_start: Vec<KeySpec>,
    pub line_end: Vec<KeySpec>,
    pub file_start: Vec<KeySpec>,
    pub file_end: Vec<KeySpec>,
    pub word_left: Vec<KeySpec>,
    pub word_right: Vec<KeySpec>,
    pub select_left: Vec<KeySpec>,
    pub select_right: Vec<KeySpec>,
    pub select_up: Vec<KeySpec>,
    pub select_down: Vec<KeySpec>,
    pub select_word_left: Vec<KeySpec>,
    pub select_word_right: Vec<KeySpec>,
    pub select_line_start: Vec<KeySpec>,
    pub select_line_end: Vec<KeySpec>,
    pub select_file_start: Vec<KeySpec>,
    pub select_file_end: Vec<KeySpec>,
    pub select_page_up: Vec<KeySpec>,
    pub select_page_down: Vec<KeySpec>,
    pub undo: Vec<KeySpec>,
    pub undo_direct: Vec<KeySpec>,
    pub redo: Vec<KeySpec>,
    pub copy_region: Vec<KeySpec>,
    pub cancel_mark: Vec<KeySpec>,
    pub kill_line: Vec<KeySpec>,
    pub kill_word_forward: Vec<KeySpec>,
    pub kill_word_backward: Vec<KeySpec>,
    pub clear_line: Vec<KeySpec>,
    pub delete_char: Vec<KeySpec>,
    pub backspace: Vec<KeySpec>,
    pub page_up: Vec<KeySpec>,
    pub page_down: Vec<KeySpec>,
}

impl Default for EditorKeybindings {
    fn default() -> Self {
        Self {
            complete: parse_list(&["Ctrl+Space", "Ctrl+@", "Ctrl+.", "Ctrl+Null", "Null"]),
            line_start: parse_list(&["Ctrl+A", "Home"]),
            line_end: parse_list(&["Ctrl+E", "End"]),
            file_start: parse_list(&["Ctrl+Home", "Alt+<"]),
            file_end: parse_list(&["Ctrl+End", "Alt+>"]),
            word_left: parse_list(&["Alt+B", "Ctrl+Left"]),
            word_right: parse_list(&["Alt+F", "Ctrl+Right"]),
            select_left: parse_list(&["Shift+Left"]),
            select_right: parse_list(&["Shift+Right"]),
            select_up: parse_list(&["Shift+Up"]),
            select_down: parse_list(&["Shift+Down"]),
            select_word_left: parse_list(&["Ctrl+Shift+Left"]),
            select_word_right: parse_list(&["Ctrl+Shift+Right"]),
            select_line_start: parse_list(&["Shift+Home"]),
            select_line_end: parse_list(&["Shift+End"]),
            select_file_start: parse_list(&["Ctrl+Shift+Home"]),
            select_file_end: parse_list(&["Ctrl+Shift+End"]),
            select_page_up: parse_list(&["Shift+PageUp"]),
            select_page_down: parse_list(&["Shift+PageDown"]),
            undo: parse_list(&["Ctrl+/", "Ctrl+_"]),
            undo_direct: parse_list(&["Alt+Z"]),
            redo: parse_list(&["Alt+Shift+Z", "Ctrl+?", "Ctrl+Alt+_"]),
            copy_region: parse_list(&["Alt+W"]),
            cancel_mark: parse_list(&["Ctrl+G"]),
            kill_line: parse_list(&["Ctrl+K"]),
            kill_word_forward: parse_list(&["Alt+K", "Ctrl+Delete", "Alt+Delete"]),
            kill_word_backward: parse_list(&["Alt+Backspace", "Ctrl+Backspace"]),
            clear_line: parse_list(&["Ctrl+U"]),
            delete_char: parse_list(&["Delete", "Shift+Delete"]),
            backspace: parse_list(&["Backspace", "Shift+Backspace"]),
            page_up: parse_list(&["PageUp"]),
            page_down: parse_list(&["PageDown"]),
        }
    }
}

/// Complete resolved keybinding configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Keybindings {
    pub global: GlobalKeybindings,
    pub query: QueryKeybindings,
    pub ctrl_x: CtrlXKeybindings,
    pub editor: EditorKeybindings,
}

impl Keybindings {
    /// Load keybindings from `explicit_path` (from `--keybindings` /
    /// `FROG_KEYBINDINGS`), or from `~/.config/frog/keybindings.yml` / `.yaml`.
    /// Omitted or invalid entries keep their built-in defaults; warnings are
    /// printed to stderr so typos are never silent.
    pub fn load(explicit_path: Option<&Path>) -> Self {
        let try_paths: Vec<PathBuf> = if let Some(p) = explicit_path {
            vec![p.to_path_buf()]
        } else {
            let mut paths = Vec::new();
            if let Some(d) = dirs::config_dir() {
                paths.push(d.join("frog/keybindings.yml"));
                paths.push(d.join("frog/keybindings.yaml"));
            }
            paths
        };

        for p in &try_paths {
            if !p.exists() {
                continue;
            }
            const MAX_BYTES: u64 = 512 * 1024;
            match std::fs::metadata(p) {
                Ok(m) if !m.is_file() => {
                    eprintln!(
                        "frog: warning: keybindings '{}' is not a regular file — ignoring",
                        p.display()
                    );
                    continue;
                }
                Ok(m) if m.len() > MAX_BYTES => {
                    eprintln!(
                        "frog: warning: keybindings '{}' exceeds {} bytes — ignoring",
                        p.display(),
                        MAX_BYTES
                    );
                    continue;
                }
                Err(e) => {
                    eprintln!(
                        "frog: warning: cannot stat keybindings '{}': {} — ignoring",
                        p.display(),
                        e
                    );
                    continue;
                }
                Ok(_) => {}
            }
            match std::fs::read_to_string(p) {
                Ok(contents) => {
                    let (kb, warnings) = Self::from_yaml_str(&contents);
                    for w in warnings {
                        eprintln!("frog: warning ({}): {}", p.display(), w);
                    }
                    return kb;
                }
                Err(e) => {
                    eprintln!(
                        "frog: warning: cannot read keybindings '{}': {} — using defaults",
                        p.display(),
                        e
                    );
                }
            }
        }

        if let Some(p) = explicit_path {
            eprintln!(
                "frog: warning: keybindings file '{}' not found — using defaults",
                p.display()
            );
        }
        Self::default()
    }

    /// Parse YAML overrides on top of `Keybindings::default()`, returning the
    /// resolved bindings plus any non-fatal warnings (unknown action names or
    /// invalid key specs).
    pub fn from_yaml_str(contents: &str) -> (Self, Vec<String>) {
        let mut kb = Self::default();
        let mut warnings = Vec::new();
        let parsed: KeybindingsFile = match serde_yaml::from_str(contents) {
            Ok(f) => f,
            Err(e) => {
                warnings.push(format!("failed to parse YAML ({}); using defaults", e));
                return (kb, warnings);
            }
        };

        let parse_entry =
            |section: &str, name: &str, list: KeyList, warnings: &mut Vec<String>| -> Option<Vec<KeySpec>> {
                let mut out = Vec::new();
                let mut had_err = false;
                for raw in list.into_vec() {
                    match KeySpec::parse(&raw) {
                        Ok(spec) => out.push(spec),
                        Err(err) => {
                            warnings.push(format!("{}.{}: {}", section, name, err));
                            had_err = true;
                        }
                    }
                }
                if had_err && out.is_empty() {
                    None
                } else {
                    Some(out)
                }
            };

        for (name, list) in parsed.global {
            let slot = match name.as_str() {
                "quit" => &mut kb.global.quit,
                "suspend" => &mut kb.global.suspend,
                "toggle_mouse" => &mut kb.global.toggle_mouse,
                "paste" => &mut kb.global.paste,
                "search" => &mut kb.global.search,
                _ => {
                    warnings.push(format!("unknown action 'global.{}'", name));
                    continue;
                }
            };
            if let Some(specs) = parse_entry("global", &name, list, &mut warnings) {
                *slot = specs;
            }
        }

        for (name, list) in parsed.query {
            let slot = match name.as_str() {
                "command_bar" => &mut kb.query.command_bar,
                "new_tab" => &mut kb.query.new_tab,
                "close_tab" => &mut kb.query.close_tab,
                "next_tab" => &mut kb.query.next_tab,
                "prev_tab" => &mut kb.query.prev_tab,
                "connect_dialog" => &mut kb.query.connect_dialog,
                "copy_or_cancel" => &mut kb.query.copy_or_cancel,
                "toggle_sidebar" => &mut kb.query.toggle_sidebar,
                "maximize_pane" => &mut kb.query.maximize_pane,
                "copy_focused" => &mut kb.query.copy_focused,
                "copy_sql" => &mut kb.query.copy_sql,
                "grow_editor" => &mut kb.query.grow_editor,
                "shrink_editor" => &mut kb.query.shrink_editor,
                "next_page" => &mut kb.query.next_page,
                "cycle_format" => &mut kb.query.cycle_format,
                "toggle_transpose" => &mut kb.query.toggle_transpose,
                "toggle_differences" => &mut kb.query.toggle_differences,
                "next_pane" => &mut kb.query.next_pane,
                "prev_pane" => &mut kb.query.prev_pane,
                "execute_statement" => &mut kb.query.execute_statement,
                "execute_script" => &mut kb.query.execute_script,
                "help" => &mut kb.query.help,
                "session_view" => &mut kb.query.session_view,
                "history" => &mut kb.query.history,
                "describe_object" => &mut kb.query.describe_object,
                "performance" => &mut kb.query.performance,
                "db_explorer" => &mut kb.query.db_explorer,
                "ctrl_x_prefix" => &mut kb.query.ctrl_x_prefix,
                _ => {
                    warnings.push(format!("unknown action 'query.{}'", name));
                    continue;
                }
            };
            if let Some(specs) = parse_entry("query", &name, list, &mut warnings) {
                *slot = specs;
            }
        }

        for (name, list) in parsed.ctrl_x {
            let slot = match name.as_str() {
                "find_file" => &mut kb.ctrl_x.find_file,
                "dired" => &mut kb.ctrl_x.dired,
                "kill_buffer" => &mut kb.ctrl_x.kill_buffer,
                "save_file" => &mut kb.ctrl_x.save_file,
                "save_file_as" => &mut kb.ctrl_x.save_file_as,
                "new_file" => &mut kb.ctrl_x.new_file,
                "undo" => &mut kb.ctrl_x.undo,
                "redo" => &mut kb.ctrl_x.redo,
                "toggle_mark" => &mut kb.ctrl_x.toggle_mark,
                "quit" => &mut kb.ctrl_x.quit,
                "cancel" => &mut kb.ctrl_x.cancel,
                _ => {
                    warnings.push(format!("unknown action 'ctrl_x.{}'", name));
                    continue;
                }
            };
            if let Some(specs) = parse_entry("ctrl_x", &name, list, &mut warnings) {
                *slot = specs;
            }
        }

        for (name, list) in parsed.editor {
            let slot = match name.as_str() {
                "complete" => &mut kb.editor.complete,
                "line_start" => &mut kb.editor.line_start,
                "line_end" => &mut kb.editor.line_end,
                "file_start" => &mut kb.editor.file_start,
                "file_end" => &mut kb.editor.file_end,
                "word_left" => &mut kb.editor.word_left,
                "word_right" => &mut kb.editor.word_right,
                "select_left" => &mut kb.editor.select_left,
                "select_right" => &mut kb.editor.select_right,
                "select_up" => &mut kb.editor.select_up,
                "select_down" => &mut kb.editor.select_down,
                "select_word_left" => &mut kb.editor.select_word_left,
                "select_word_right" => &mut kb.editor.select_word_right,
                "select_line_start" => &mut kb.editor.select_line_start,
                "select_line_end" => &mut kb.editor.select_line_end,
                "select_file_start" => &mut kb.editor.select_file_start,
                "select_file_end" => &mut kb.editor.select_file_end,
                "select_page_up" => &mut kb.editor.select_page_up,
                "select_page_down" => &mut kb.editor.select_page_down,
                "undo" => &mut kb.editor.undo,
                "undo_direct" => &mut kb.editor.undo_direct,
                "redo" => &mut kb.editor.redo,
                "copy_region" => &mut kb.editor.copy_region,
                "cancel_mark" => &mut kb.editor.cancel_mark,
                "kill_line" => &mut kb.editor.kill_line,
                "kill_word_forward" => &mut kb.editor.kill_word_forward,
                "kill_word_backward" => &mut kb.editor.kill_word_backward,
                "clear_line" => &mut kb.editor.clear_line,
                "delete_char" => &mut kb.editor.delete_char,
                "backspace" => &mut kb.editor.backspace,
                "page_up" => &mut kb.editor.page_up,
                "page_down" => &mut kb.editor.page_down,
                _ => {
                    warnings.push(format!("unknown action 'editor.{}'", name));
                    continue;
                }
            };
            if let Some(specs) = parse_entry("editor", &name, list, &mut warnings) {
                *slot = specs;
            }
        }

        (kb, warnings)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyEventKind;

    fn ke(modifiers: KeyModifiers, code: KeyCode) -> KeyEvent {
        KeyEvent::new_with_kind(code, modifiers, KeyEventKind::Press)
    }

    #[test]
    fn bundled_default_keybindings_yaml_parses_cleanly_and_matches_defaults() {
        let yaml = include_str!("../../keybindings.yml");
        let (kb, warnings) = Keybindings::from_yaml_str(yaml);
        assert!(warnings.is_empty(), "unexpected warnings: {:?}", warnings);
        assert_eq!(kb, Keybindings::default());
    }

    #[test]
    fn parse_and_match_handles_modifiers_aliases_and_quirks() {
        let spec = KeySpec::parse("ctrl+alt+_").unwrap();
        assert!(spec.matches(ke(KeyModifiers::CONTROL | KeyModifiers::ALT, KeyCode::Char('_'))));
        assert!(spec.matches(ke(
            KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SHIFT,
            KeyCode::Char('_')
        )));
        // ESC 0x1F -> crossterm emits Ctrl+Alt+7.
        assert!(spec.matches(ke(KeyModifiers::CONTROL | KeyModifiers::ALT, KeyCode::Char('7'))));

        // 0x1F -> crossterm 0.28 emits Ctrl+7 for Ctrl+/ and Ctrl+_.
        let ctrl_slash = KeySpec::parse("Ctrl+/").unwrap();
        assert!(ctrl_slash.matches(ke(KeyModifiers::CONTROL, KeyCode::Char('/'))));
        assert!(ctrl_slash.matches(ke(KeyModifiers::CONTROL, KeyCode::Char('7'))));
        assert!(ctrl_slash.matches(ke(
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            KeyCode::Char('7')
        )));

        let ctrl_under = KeySpec::parse("Ctrl+_").unwrap();
        assert!(ctrl_under.matches(ke(KeyModifiers::CONTROL, KeyCode::Char('_'))));
        assert!(ctrl_under.matches(ke(KeyModifiers::CONTROL, KeyCode::Char('7'))));
        assert!(ctrl_under.matches(ke(
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            KeyCode::Char('-')
        )));

        let ctrl_qmark = KeySpec::parse("Ctrl+?").unwrap();
        assert!(ctrl_qmark.matches(ke(KeyModifiers::CONTROL, KeyCode::Char('?'))));
        assert!(ctrl_qmark.matches(ke(
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            KeyCode::Char('/')
        )));

        let lt = KeySpec::parse("Alt+<").unwrap();
        assert!(lt.matches(ke(KeyModifiers::ALT, KeyCode::Char('<'))));
        assert!(lt.matches(ke(KeyModifiers::ALT | KeyModifiers::SHIFT, KeyCode::Char('<'))));

        let sp = KeySpec::parse("Ctrl+Space").unwrap();
        assert!(sp.matches(ke(KeyModifiers::CONTROL, KeyCode::Char(' '))));
        assert!(sp.matches(ke(KeyModifiers::CONTROL, KeyCode::Char('\0'))));
        assert!(sp.matches(ke(KeyModifiers::CONTROL, KeyCode::Null)));

        let redo = KeySpec::parse("Alt+Shift+Z").unwrap();
        assert!(redo.matches(ke(KeyModifiers::ALT, KeyCode::Char('Z'))));
        assert!(redo.matches(ke(KeyModifiers::ALT | KeyModifiers::SHIFT, KeyCode::Char('Z'))));
        assert!(!redo.matches(ke(KeyModifiers::ALT, KeyCode::Char('z'))));

        let bare_u = KeySpec::parse("u").unwrap();
        assert!(bare_u.matches(ke(KeyModifiers::NONE, KeyCode::Char('u'))));
        assert!(!bare_u.matches(ke(KeyModifiers::SHIFT, KeyCode::Char('U'))));

        let upper_u = KeySpec::parse("Shift+U").unwrap();
        assert!(upper_u.matches(ke(KeyModifiers::SHIFT, KeyCode::Char('U'))));
        assert!(upper_u.matches(ke(KeyModifiers::NONE, KeyCode::Char('U'))));
        assert!(!upper_u.matches(ke(KeyModifiers::NONE, KeyCode::Char('u'))));

        assert!(KeySpec::parse("Meta+BogusKey").is_err());
        assert!(KeySpec::parse("Super+A").is_err());
    }

    #[test]
    fn yaml_overrides_support_single_string_list_and_disable() {
        let yaml = r#"
global:
  quit: "Alt+Q"
  suspend: "none"
editor:
  kill_line: ["Ctrl+L", "Alt+D"]
  clear_line: []
  unknown_action: "Ctrl+P"
"#;
        let (kb, warnings) = Keybindings::from_yaml_str(yaml);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("editor.unknown_action"));
        assert_eq!(kb.global.quit, parse_list(&["Alt+Q"]));
        assert!(kb.global.suspend.is_empty());
        assert_eq!(kb.editor.kill_line, parse_list(&["Ctrl+L", "Alt+D"]));
        assert!(kb.editor.clear_line.is_empty());
        // Unspecified actions keep built-in defaults.
        assert_eq!(kb.editor.line_start, Keybindings::default().editor.line_start);
    }
}
