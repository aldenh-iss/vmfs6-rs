//! The explorer's extract dialog: where to put the file (folder, with the
//! local filesystems to pick from), its name, and its format.

use std::path::{Path, PathBuf};

use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};

use crate::export::{Format, human};
use crate::localfs::{self, LocalFs};

/// Output format, which also decides the file extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutChoice {
    /// qcow2 image (`.qcow2`), sparse and compact.
    Qcow2,
    /// Raw image (`.raw`), sparse where the filesystem allows.
    Raw,
    /// Raw image named `.img`.
    Img,
    /// The file's bytes unchanged, under its own name.
    AsIs,
}

impl OutChoice {
    pub fn extension(self) -> &'static str {
        match self {
            OutChoice::Qcow2 => ".qcow2",
            OutChoice::Raw => ".raw",
            OutChoice::Img => ".img",
            OutChoice::AsIs => "",
        }
    }

    pub fn format(self) -> Format {
        match self {
            OutChoice::Qcow2 => Format::Qcow2,
            _ => Format::Raw,
        }
    }

    fn label(self) -> &'static str {
        match self {
            OutChoice::Qcow2 => "qcow2",
            OutChoice::Raw => "raw",
            OutChoice::Img => "raw .img",
            OutChoice::AsIs => "as is",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    Folder,
    Filesystems,
    Name,
    Format,
}

const FIELDS: [Field; 4] = [
    Field::Folder,
    Field::Filesystems,
    Field::Name,
    Field::Format,
];

/// A place offered in the filesystem list.
#[derive(Debug, Clone)]
pub struct Place {
    pub path: PathBuf,
    /// "home", "current folder", or the filesystem type.
    pub kind: String,
    pub free: Option<u64>,
}

/// What the dialog decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Cancel,
    Extract { out: PathBuf, format: Format },
}

#[derive(Debug, Clone)]
pub struct ExtractDialog {
    /// What is extracted, on the datastore.
    pub source: String,
    /// Size of the disk or file.
    pub size: u64,
    pub folder: String,
    pub name: String,
    pub choices: Vec<OutChoice>,
    pub choice: usize,
    pub places: Vec<Place>,
    pub place: Option<usize>,
    pub focus: Field,
    pub error: Option<String>,
    /// Set after warning that the folder does not exist: Enter again
    /// creates it.
    create_ok: bool,
}

/// Home folder, the current folder, then every real local filesystem.
pub fn default_places() -> Vec<Place> {
    let mut v = Vec::new();
    let mut add = |path: PathBuf, kind: String, free: Option<u64>| {
        if !v.iter().any(|p: &Place| p.path == path) {
            v.push(Place { path, kind, free });
        }
    };
    if let Some(h) = std::env::var_os("HOME") {
        let h = PathBuf::from(h);
        let free = localfs::space(&h).map(|s| s.0);
        add(h, "home".into(), free);
    }
    if let Ok(c) = std::env::current_dir() {
        let free = localfs::space(&c).map(|s| s.0);
        add(c, "current folder".into(), free);
    }
    for LocalFs {
        mount,
        fstype,
        free,
        ..
    } in localfs::local_filesystems()
    {
        add(mount, fstype, Some(free));
    }
    v
}

impl ExtractDialog {
    /// `disk` decides the formats offered: a disk image (qcow2, raw, .img)
    /// or a plain file (as is, or raw/qcow2 if wanted).
    pub fn new(
        source: &str,
        size: u64,
        disk: bool,
        stem: &str,
        folder: &str,
        last: Option<OutChoice>,
        places: Vec<Place>,
    ) -> Self {
        let choices = if disk {
            vec![OutChoice::Qcow2, OutChoice::Raw, OutChoice::Img]
        } else {
            vec![OutChoice::AsIs, OutChoice::Raw, OutChoice::Qcow2]
        };
        let choice = last
            .and_then(|l| choices.iter().position(|c| *c == l))
            .unwrap_or(0);
        let place = places.iter().position(|p| p.path == Path::new(folder));
        ExtractDialog {
            source: source.to_owned(),
            size,
            folder: folder.to_owned(),
            name: stem.to_owned(),
            choices,
            choice,
            places,
            place,
            focus: Field::Folder,
            error: None,
            create_ok: false,
        }
    }

    /// Whether a disk image is being extracted (rather than a plain file).
    pub fn is_disk(&self) -> bool {
        self.choices[0] != OutChoice::AsIs
    }

    pub fn choice(&self) -> OutChoice {
        self.choices[self.choice]
    }

    /// The file that would be written.
    pub fn output(&self) -> PathBuf {
        let folder = shellexpand_home(self.folder.trim());
        folder.join(format!("{}{}", self.name.trim(), self.choice().extension()))
    }

    fn text_field(&mut self) -> Option<&mut String> {
        match self.focus {
            Field::Folder => Some(&mut self.folder),
            Field::Name => Some(&mut self.name),
            _ => None,
        }
    }

    fn cycle_focus(&mut self, back: bool) {
        let i = FIELDS.iter().position(|f| *f == self.focus).unwrap_or(0);
        let n = FIELDS.len();
        self.focus = FIELDS[if back { (i + n - 1) % n } else { (i + 1) % n }];
    }

    fn pick_place(&mut self, delta: isize) {
        if self.places.is_empty() {
            return;
        }
        let last = self.places.len() as isize - 1;
        let i = match self.place {
            None => 0,
            Some(i) => (i as isize + delta).clamp(0, last) as usize,
        };
        self.place = Some(i);
        self.folder = self.places[i].path.display().to_string();
        self.create_ok = false;
    }

    /// Check the choices before extracting; `Err` is shown in the dialog.
    fn validate(&mut self) -> Result<PathBuf, String> {
        let name = self.name.trim();
        if name.is_empty() {
            return Err("give the file a name".into());
        }
        if name.contains('/') {
            return Err("the name cannot contain '/'; put folders in the folder field".into());
        }
        if self.folder.trim().is_empty() {
            return Err("choose a destination folder".into());
        }
        let folder = shellexpand_home(self.folder.trim());
        if !folder.is_dir() {
            if folder.exists() {
                return Err(format!("{} is not a folder", folder.display()));
            }
            if !self.create_ok {
                self.create_ok = true;
                return Err(format!(
                    "{} does not exist: press Enter again to create it",
                    folder.display()
                ));
            }
            std::fs::create_dir_all(&folder)
                .map_err(|e| format!("cannot create {}: {e}", folder.display()))?;
        }
        let out = self.output();
        if out.exists() {
            return Err(format!("{} already exists", out.display()));
        }
        Ok(out)
    }

    /// Handle a key; `Some` when the dialog is finished.
    pub fn handle_key(&mut self, key: KeyEvent) -> Option<Outcome> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => return Some(Outcome::Cancel),
            KeyCode::Enter => {
                return match self.validate() {
                    Ok(out) => Some(Outcome::Extract {
                        out,
                        format: self.choice().format(),
                    }),
                    Err(e) => {
                        self.error = Some(e);
                        None
                    }
                };
            }
            KeyCode::Tab => self.cycle_focus(false),
            KeyCode::BackTab => self.cycle_focus(true),
            _ => {}
        }
        if !matches!(key.code, KeyCode::Enter) {
            // Any edit clears a stale message.
            if !matches!(key.code, KeyCode::Tab | KeyCode::BackTab) {
                self.error = None;
            }
        }
        match self.focus {
            Field::Filesystems => match key.code {
                KeyCode::Down | KeyCode::Char('j') => self.pick_place(1),
                KeyCode::Up | KeyCode::Char('k') => self.pick_place(-1),
                KeyCode::Home => self.pick_place(isize::MIN / 2),
                KeyCode::End => self.pick_place(isize::MAX / 2),
                _ => {}
            },
            Field::Format => match key.code {
                KeyCode::Right | KeyCode::Char(' ') | KeyCode::Char('l') => {
                    self.choice = (self.choice + 1) % self.choices.len();
                }
                KeyCode::Left | KeyCode::Char('h') => {
                    self.choice = (self.choice + self.choices.len() - 1) % self.choices.len();
                }
                KeyCode::Up => self.cycle_focus(true),
                KeyCode::Down => self.cycle_focus(false),
                _ => {}
            },
            Field::Folder | Field::Name => match key.code {
                KeyCode::Up => self.cycle_focus(true),
                KeyCode::Down => self.cycle_focus(false),
                KeyCode::Char('u') if ctrl => {
                    if let Some(t) = self.text_field() {
                        t.clear();
                    }
                }
                KeyCode::Backspace => {
                    if let Some(t) = self.text_field() {
                        t.pop();
                    }
                }
                KeyCode::Char(c) if !ctrl => {
                    if let Some(t) = self.text_field() {
                        t.push(c);
                    }
                }
                _ => {}
            },
        }
        if self.focus == Field::Folder && !matches!(key.code, KeyCode::Tab | KeyCode::BackTab) {
            // Typing a folder by hand: highlight it in the list if it is one.
            let typed = shellexpand_home(self.folder.trim());
            self.place = self.places.iter().position(|p| p.path == typed);
            self.create_ok = false;
        }
        None
    }

    pub fn draw(&self, f: &mut Frame, area: Rect) {
        let rows = self.places.len().min(8) as u16;
        let width = 84.min(area.width);
        let height = (12 + rows).min(area.height);
        let r = Rect {
            x: area.x + (area.width - width) / 2,
            y: area.y + (area.height - height) / 2,
            width,
            height,
        };
        f.render_widget(Clear, r);

        let dim = Style::new().fg(Color::DarkGray);
        let focus = |fld: Field| {
            if self.focus == fld {
                Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD)
            } else {
                Style::new()
            }
        };
        let cursor = |fld: Field| if self.focus == fld { "█" } else { "" };

        let mut lines = vec![
            Line::from(vec![
                Span::styled("Folder  ", focus(Field::Folder)),
                Span::raw(self.folder.clone()),
                Span::raw(cursor(Field::Folder)),
            ]),
            Line::styled(format!("        {}", self.space_note()), dim),
            Line::styled(
                "Places (Tab here, then ↑↓ to choose)",
                focus(Field::Filesystems),
            ),
        ];
        // Keep the chosen place in view.
        let start = self
            .place
            .unwrap_or(0)
            .saturating_sub(rows.saturating_sub(1) as usize);
        for (i, p) in self
            .places
            .iter()
            .enumerate()
            .skip(start)
            .take(rows as usize)
        {
            let mark = if Some(i) == self.place { "> " } else { "  " };
            let free = p
                .free
                .map(|b| format!("{} free", human(b)))
                .unwrap_or_default();
            let style = if Some(i) == self.place && self.focus == Field::Filesystems {
                Style::new().add_modifier(Modifier::REVERSED)
            } else if Some(i) == self.place {
                Style::new().add_modifier(Modifier::BOLD)
            } else {
                Style::new()
            };
            lines.push(Line::styled(
                format!("{mark}{:<44} {:<14} {free}", p.path.display(), p.kind),
                style,
            ));
        }
        lines.push(Line::raw(""));
        lines.push(Line::from(vec![
            Span::styled("Name    ", focus(Field::Name)),
            Span::raw(self.name.clone()),
            Span::raw(cursor(Field::Name)),
            Span::styled(self.choice().extension(), dim),
        ]));
        let mut fmt = vec![Span::styled("Format  ", focus(Field::Format))];
        for (i, c) in self.choices.iter().enumerate() {
            let s = format!(" {} ", c.label());
            fmt.push(if i == self.choice {
                Span::styled(s, Style::new().add_modifier(Modifier::REVERSED))
            } else {
                Span::raw(s)
            });
            fmt.push(Span::raw(" "));
        }
        if self.focus == Field::Format {
            fmt.push(Span::styled("  ←→ to change", dim));
        }
        lines.push(Line::from(fmt));
        lines.push(Line::raw(""));
        lines.push(Line::from(vec![
            Span::styled("Writes  ", dim),
            Span::raw(self.output().display().to_string()),
        ]));
        match &self.error {
            Some(e) => lines.push(Line::styled(e.clone(), Style::new().fg(Color::Red))),
            None => lines.push(Line::styled(
                "Tab next field · Ctrl-U clear · Enter extract · Esc cancel",
                dim,
            )),
        }
        f.render_widget(
            Paragraph::new(lines).block(Block::default().borders(Borders::ALL).title(format!(
                " Extract {} ({}) ",
                self.source,
                human(self.size)
            ))),
            r,
        );
    }

    /// Free space where the output would go.
    fn space_note(&self) -> String {
        let folder = shellexpand_home(self.folder.trim());
        let Some(existing) = localfs::existing_ancestor(&folder) else {
            return String::new();
        };
        let Some((free, _)) = localfs::space(existing) else {
            return String::new();
        };
        let on = localfs::filesystem_of(existing)
            .map(|(m, t)| format!(" on {} ({t})", m.display()))
            .unwrap_or_default();
        let missing = if existing != folder {
            " · folder will be created"
        } else {
            ""
        };
        let warn = if self.choice() != OutChoice::Qcow2 && free < self.size {
            " · raw output may need more than this unless the filesystem keeps it sparse"
        } else {
            ""
        };
        format!("{} free{on}{missing}{warn}", human(free))
    }
}

/// Expand a leading `~` to the home folder.
fn shellexpand_home(s: &str) -> PathBuf {
    match (s.strip_prefix('~'), std::env::var_os("HOME")) {
        (Some(rest), Some(h)) if rest.is_empty() || rest.starts_with('/') => {
            PathBuf::from(format!("{}{rest}", PathBuf::from(h).display()))
        }
        _ => PathBuf::from(s),
    }
}
