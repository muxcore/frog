use chrono::{DateTime, Local};
use ratatui::{prelude::*, widgets::*};
use std::path::{Path, PathBuf};

/// One row in the mg-style directory browser (dired) inside the SQL editor pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiredEntry {
    pub name: String,
    pub path: PathBuf,
    pub is_dir: bool,
    pub is_parent: bool,
    pub size: u64,
    pub modified: Option<DateTime<Local>>,
}

/// Lightweight mg-style read-only directory browser hosted inside the SQL editor pane.
#[derive(Debug, Clone)]
pub struct DiredState {
    pub dir: PathBuf,
    pub entries: Vec<DiredEntry>,
    pub cursor: usize,
    pub scroll_offset: usize,
    pub show_hidden: bool,
    pub error: Option<String>,
}

impl DiredState {
    /// Open `dir`, optionally pre-highlighting `select_name` if present.
    pub fn open(dir: PathBuf, show_hidden: bool, select_name: Option<&str>) -> Self {
        let resolved = std::fs::canonicalize(&dir).unwrap_or(dir);
        let mut state = Self {
            dir: resolved,
            entries: Vec::new(),
            cursor: 0,
            scroll_offset: 0,
            show_hidden,
            error: None,
        };
        state.reload(select_name);
        state
    }

    /// Re-read the current directory, preserving the highlighted entry if it still exists.
    pub fn refresh(&mut self) {
        let current_name = self.selected().map(|e| e.name.clone());
        self.reload(current_name.as_deref());
    }

    /// Toggle visibility of dotfiles (`.` prefix) and reload.
    pub fn toggle_hidden(&mut self) {
        self.show_hidden = !self.show_hidden;
        self.refresh();
    }

    /// Navigate into `target` directory. If `target` is the parent of `self.dir`,
    /// pre-selects the directory we just left so going up feels natural.
    pub fn enter_dir(&mut self, target: PathBuf) {
        let leaving_name = if self.dir.parent().is_some_and(|p| p == target) {
            self.dir
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
        } else {
            None
        };
        self.dir = std::fs::canonicalize(&target).unwrap_or(target);
        self.cursor = 0;
        self.scroll_offset = 0;
        self.reload(leaving_name.as_deref());
    }

    /// Navigate to the parent directory (if not already at filesystem root).
    /// Returns `true` if the directory changed.
    pub fn go_parent(&mut self) -> bool {
        if let Some(parent) = self.dir.parent().map(Path::to_path_buf) {
            self.enter_dir(parent);
            true
        } else {
            false
        }
    }

    pub fn selected(&self) -> Option<&DiredEntry> {
        self.entries.get(self.cursor)
    }

    pub fn move_cursor(&mut self, delta: isize) {
        if self.entries.is_empty() {
            self.cursor = 0;
            return;
        }
        let max = self.entries.len().saturating_sub(1);
        self.cursor = if delta >= 0 {
            self.cursor.saturating_add(delta as usize).min(max)
        } else {
            self.cursor.saturating_sub(delta.unsigned_abs())
        };
    }

    pub fn move_top(&mut self) {
        self.cursor = 0;
    }

    pub fn move_bottom(&mut self) {
        self.cursor = self.entries.len().saturating_sub(1);
    }

    pub fn ensure_cursor_visible(&mut self, vis_height: usize) {
        if vis_height == 0 {
            return;
        }
        if self.cursor < self.scroll_offset {
            self.scroll_offset = self.cursor;
        } else if self.cursor >= self.scroll_offset + vis_height {
            self.scroll_offset = self.cursor + 1 - vis_height;
        }
        let max_scroll = self.entries.len().saturating_sub(vis_height);
        if self.scroll_offset > max_scroll {
            self.scroll_offset = max_scroll;
        }
    }

    fn reload(&mut self, select_name: Option<&str>) {
        self.entries.clear();
        self.error = None;

        if let Some(parent) = self.dir.parent() {
            self.entries.push(DiredEntry {
                name: "..".to_string(),
                path: parent.to_path_buf(),
                is_dir: true,
                is_parent: true,
                size: 0,
                modified: None,
            });
        }

        let read = match std::fs::read_dir(&self.dir) {
            Ok(rd) => rd,
            Err(e) => {
                self.error = Some(format!("Cannot read '{}': {}", self.dir.display(), e));
                self.cursor = 0;
                self.scroll_offset = 0;
                return;
            }
        };

        let mut dirs = Vec::new();
        let mut files = Vec::new();

        for item in read.flatten() {
            let name = item.file_name().to_string_lossy().into_owned();
            if !self.show_hidden && name.starts_with('.') {
                continue;
            }
            let path = item.path();
            // Follow symlinks for directory detection; fall back to symlink metadata if broken.
            let meta = std::fs::metadata(&path).or_else(|_| item.metadata()).ok();
            let is_dir = meta.as_ref().is_some_and(|m| m.is_dir());
            let size = meta.as_ref().map_or(0, |m| m.len());
            let modified = meta
                .as_ref()
                .and_then(|m| m.modified().ok())
                .map(DateTime::<Local>::from);

            let entry = DiredEntry {
                name,
                path,
                is_dir,
                is_parent: false,
                size,
                modified,
            };
            if is_dir {
                dirs.push(entry);
            } else {
                files.push(entry);
            }
        }

        dirs.sort_by(|a, b| {
            a.name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
                .then_with(|| a.name.cmp(&b.name))
        });
        files.sort_by(|a, b| {
            a.name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
                .then_with(|| a.name.cmp(&b.name))
        });

        self.entries.extend(dirs);
        self.entries.extend(files);

        if let Some(target) = select_name {
            if let Some(pos) = self.entries.iter().position(|e| e.name == target) {
                self.cursor = pos;
                return;
            }
        }
        if self.entries.is_empty() {
            self.cursor = 0;
        } else if self.cursor >= self.entries.len() {
            self.cursor = self.entries.len() - 1;
        }
    }
}

/// Concise right-aligned human-readable file size (6 chars).
pub fn format_size(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = 1024 * 1024;
    const GB: u64 = 1024 * 1024 * 1024;
    if bytes >= GB {
        format!("{:>5.1}G", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:>5.1}M", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:>5.1}K", bytes as f64 / KB as f64)
    } else {
        format!("{:>5}B", bytes)
    }
}

fn is_sql_file(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".sql")
        || lower.ends_with(".pls")
        || lower.ends_with(".plsql")
        || lower.ends_with(".pks")
        || lower.ends_with(".pkb")
}

/// Render the mg-style dired browser inside the SQL editor pane area.
pub fn render_dired(
    dired: &DiredState,
    focused: bool,
    show_borders: bool,
    f: &mut Frame,
    area: Rect,
) {
    let border_color = if focused {
        Color::Cyan
    } else {
        Color::DarkGray
    };
    let hidden_tag = if dired.show_hidden { " [hidden]" } else { "" };
    let title = format!(
        " Dired — {}{} (n/p/↑↓: move | Enter/f: open | ^/Bksp: up | g: refresh | .: hidden | q/Esc: close) ",
        dired.dir.display(),
        hidden_tag
    );

    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_style(Style::default().fg(border_color));

    let inner = if show_borders {
        let i = block.inner(area);
        f.render_widget(block, area);
        i
    } else {
        area
    };

    if inner.height == 0 || inner.width == 0 {
        return;
    }

    let mut lines: Vec<Line> = Vec::with_capacity(inner.height as usize);
    let vis_height = inner.height as usize;

    if let Some(ref err) = dired.error {
        lines.push(Line::from(Span::styled(
            format!("  ⚠ {}", err),
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        )));
    }

    if dired.entries.is_empty() && dired.error.is_none() {
        lines.push(Line::from(Span::styled(
            "  (empty directory)",
            Style::default().fg(Color::DarkGray),
        )));
    } else {
        let remaining = vis_height.saturating_sub(lines.len());
        let start = dired.scroll_offset.min(dired.entries.len());
        let end = (start + remaining).min(dired.entries.len());
        let width = inner.width as usize;

        for (idx, entry) in dired.entries[start..end].iter().enumerate() {
            let abs_idx = start + idx;
            let selected = abs_idx == dired.cursor;

            let marker = if selected { "▸ " } else { "  " };
            let kind = if entry.is_dir { "d" } else { "-" };
            let size_str = if entry.is_dir {
                " <DIR>".to_string()
            } else {
                format_size(entry.size)
            };
            let date_str = match entry.modified {
                Some(dt) => dt.format("%Y-%m-%d %H:%M").to_string(),
                None => "                ".to_string(),
            };
            let display_name = if entry.is_dir {
                format!("{}/", entry.name)
            } else {
                entry.name.clone()
            };

            if selected {
                let sel_style = if focused {
                    Style::default()
                        .bg(Color::Cyan)
                        .fg(Color::Black)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().bg(Color::DarkGray).fg(Color::White)
                };
                let mut row_text = format!(
                    "{}{} {}  {}  {}",
                    marker, kind, size_str, date_str, display_name
                );
                let cur_len = row_text.chars().count();
                if cur_len < width {
                    row_text.push_str(&" ".repeat(width - cur_len));
                }
                lines.push(Line::from(Span::styled(row_text, sel_style)));
            } else {
                let kind_style = if entry.is_dir {
                    Style::default().fg(Color::Cyan)
                } else {
                    Style::default().fg(Color::DarkGray)
                };
                let name_style = if entry.is_dir {
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD)
                } else if is_sql_file(&entry.name) {
                    Style::default().fg(Color::Green)
                } else {
                    Style::default().fg(Color::White)
                };
                lines.push(Line::from(vec![
                    Span::raw(marker),
                    Span::styled(kind, kind_style),
                    Span::raw(" "),
                    Span::styled(size_str, Style::default().fg(Color::DarkGray)),
                    Span::raw("  "),
                    Span::styled(date_str, Style::default().fg(Color::DarkGray)),
                    Span::raw("  "),
                    Span::styled(display_name, name_style),
                ]));
            }
        }
    }

    let para = Paragraph::new(lines);
    f.render_widget(para, inner);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn dired_lists_dirs_before_files_and_toggles_hidden() {
        let tmp = std::env::temp_dir().join(format!(
            "frog_dired_test_{}_{}",
            std::process::id(),
            chrono::Local::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("b_dir")).unwrap();
        fs::create_dir_all(tmp.join("a_dir")).unwrap();
        fs::write(tmp.join("z.sql"), "SELECT 1;").unwrap();
        fs::write(tmp.join("a.txt"), "hello").unwrap();
        fs::write(tmp.join(".env"), "FROG_COLOR=red").unwrap();

        let mut dired = DiredState::open(tmp.clone(), false, Some("z.sql"));
        let names: Vec<&str> = dired.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["..", "a_dir", "b_dir", "a.txt", "z.sql"]);
        assert_eq!(dired.selected().unwrap().name, "z.sql");

        // Toggle hidden reveals `.env`.
        dired.toggle_hidden();
        assert!(dired.entries.iter().any(|e| e.name == ".env"));
        assert_eq!(dired.selected().unwrap().name, "z.sql");

        // Enter a_dir and go back up -> cursor lands on a_dir.
        dired.enter_dir(tmp.join("a_dir"));
        assert_eq!(dired.entries[0].name, "..");
        assert!(dired.go_parent());
        assert_eq!(dired.selected().unwrap().name, "a_dir");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn format_size_scales_units() {
        assert_eq!(format_size(0), "    0B");
        assert_eq!(format_size(512), "  512B");
        assert_eq!(format_size(2048), "  2.0K");
        assert_eq!(format_size(3 * 1024 * 1024), "  3.0M");
    }
}
