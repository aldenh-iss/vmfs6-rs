//! `vmfs6 browse`: a read-only file explorer for a datastore.
//!
//! The left pane lists the current folder, the right pane describes the
//! selected entry: a disk's descriptor and flat file, a VM's settings from
//! its .vmx, or the start of a text file. Files and disks can be extracted
//! to the local machine from here.

use std::io;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::time::{Duration, Instant};

use ratatui::Frame;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap};

use crate::display::{fmt_time, mode_string};
use crate::error::Result;
use crate::export::{self, DiskSource, ExportOptions, Format, human};
use crate::fs::Filesystem;
use crate::inode::{FileType, Inode};
use crate::vmx::{self, Vmx};
use crate::{format_uuid, vmdk};

/// Text files up to this size are previewed and can be viewed.
const TEXT_MAX: u64 = 1 << 20;

#[derive(Debug, Clone)]
pub struct Entry {
    pub name: String,
    /// `None` if the inode could not be read (shown, not fatal).
    pub inode: Option<Inode>,
}

impl Entry {
    fn is_dir(&self) -> bool {
        self.inode.as_ref().is_some_and(Inode::is_dir)
    }
}

/// What the main loop should do after a key press.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Quit,
    /// Extract `path` on the datastore to `out` on this machine.
    Extract {
        path: String,
        out: PathBuf,
    },
}

#[derive(Debug)]
enum Mode {
    Browse,
    /// Full-screen view of a text file.
    View {
        title: String,
        lines: Vec<String>,
        top: usize,
    },
    /// Asking where to extract the selected entry.
    Prompt {
        path: String,
        input: String,
    },
    Help,
}

struct Job {
    label: String,
    started: Instant,
    rx: Receiver<std::result::Result<String, String>>,
}

pub struct App<'a> {
    fs: &'a Filesystem,
    cwd: String,
    entries: Vec<Entry>,
    state: ListState,
    show_hidden: bool,
    mode: Mode,
    status: String,
    job: Option<Job>,
    /// Cache of the detail text for the selected entry.
    detail: Option<(String, Text<'static>)>,
}

fn join(dir: &str, name: &str) -> String {
    if dir == "/" {
        format!("/{name}")
    } else {
        format!("{dir}/{name}")
    }
}

fn parent(dir: &str) -> String {
    match dir.rsplit_once('/') {
        Some(("", _)) | None => "/".into(),
        Some((p, _)) => p.into(),
    }
}

/// Whether bytes look like text worth showing.
fn is_text(b: &[u8]) -> bool {
    let head = &b[..b.len().min(4096)];
    !head.contains(&0)
        && head
            .iter()
            .filter(|&&c| c < 0x20 && !b"\t\r\n".contains(&c))
            .count()
            * 100
            <= head.len()
}

fn label(k: &str) -> Span<'static> {
    Span::styled(format!("{k:<10}"), Style::new().fg(Color::DarkGray))
}

fn kv(k: &str, v: impl Into<String>) -> Line<'static> {
    Line::from(vec![label(k), Span::raw(v.into())])
}

fn heading(s: &str) -> Line<'static> {
    Line::from(Span::styled(
        s.to_owned(),
        Style::new().add_modifier(Modifier::BOLD),
    ))
}

impl<'a> App<'a> {
    pub fn new(fs: &'a Filesystem, start: &str) -> Result<Self> {
        let mut app = App {
            fs,
            cwd: "/".into(),
            entries: Vec::new(),
            state: ListState::default(),
            show_hidden: false,
            mode: Mode::Browse,
            status: "? for help".into(),
            job: None,
            detail: None,
        };
        let start = if start.is_empty() { "/" } else { start };
        let inode = fs.lookup(start, true)?;
        if inode.is_dir() {
            app.open_dir(start.trim_end_matches('/').to_owned(), None)?;
        } else {
            let dir = parent(start.trim_end_matches('/'));
            let name = start.rsplit('/').next().unwrap_or("").to_owned();
            app.open_dir(dir, Some(&name))?;
        }
        Ok(app)
    }

    pub fn cwd(&self) -> &str {
        &self.cwd
    }

    pub fn selected(&self) -> Option<&Entry> {
        self.state.selected().and_then(|i| self.entries.get(i))
    }

    fn selected_path(&self) -> Option<String> {
        self.selected().map(|e| join(&self.cwd, &e.name))
    }

    /// List `dir`, selecting `select` if present.
    fn open_dir(&mut self, dir: String, select: Option<&str>) -> Result<()> {
        let dir = if dir.is_empty() { "/".to_owned() } else { dir };
        let inode = self.fs.lookup(&dir, true)?;
        let mut entries: Vec<Entry> = self
            .fs
            .read_dir(&inode)?
            .into_iter()
            .filter(|e| e.name != "." && e.name != "..")
            .filter(|e| self.show_hidden || !e.name.starts_with('.'))
            .map(|e| Entry {
                inode: self.fs.inode(e.block_id).ok(),
                name: e.name,
            })
            .collect();
        entries.sort_by(|a, b| {
            b.is_dir()
                .cmp(&a.is_dir())
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        let pos = select
            .and_then(|n| entries.iter().position(|e| e.name == n))
            .unwrap_or(0);
        self.cwd = dir;
        self.entries = entries;
        self.state.select(if self.entries.is_empty() {
            None
        } else {
            Some(pos)
        });
        self.detail = None;
        Ok(())
    }

    fn reload(&mut self) {
        let keep = self.selected().map(|e| e.name.clone());
        if let Err(e) = self.open_dir(self.cwd.clone(), keep.as_deref()) {
            self.status = format!("error: {e}");
        }
    }

    fn move_by(&mut self, delta: isize) {
        if self.entries.is_empty() {
            return;
        }
        let cur = self.state.selected().unwrap_or(0) as isize;
        let last = self.entries.len() as isize - 1;
        self.state
            .select(Some((cur + delta).clamp(0, last) as usize));
    }

    fn enter(&mut self) {
        let Some(e) = self.selected().cloned() else {
            return;
        };
        let path = join(&self.cwd, &e.name);
        // Follow symlinks to folders.
        let target = self.fs.lookup(&path, true);
        match target {
            Ok(i) if i.is_dir() => {
                if let Err(err) = self.open_dir(path, None) {
                    self.status = format!("error: {err}");
                }
            }
            Ok(_) => self.view(),
            Err(err) => self.status = format!("error: {err}"),
        }
    }

    fn up(&mut self) {
        if self.cwd == "/" {
            return;
        }
        let name = self.cwd.rsplit('/').next().unwrap_or("").to_owned();
        if let Err(e) = self.open_dir(parent(&self.cwd), Some(&name)) {
            self.status = format!("error: {e}");
        }
    }

    fn view(&mut self) {
        let Some(path) = self.selected_path() else {
            return;
        };
        let inode = match self.fs.lookup(&path, true) {
            Ok(i) => i,
            Err(e) => {
                self.status = format!("error: {e}");
                return;
            }
        };
        if inode.size > TEXT_MAX {
            self.status = format!(
                "{path} is {}; too large to view. Press x to extract it.",
                human(inode.size)
            );
            return;
        }
        match self.fs.read_all(&inode, TEXT_MAX) {
            Ok(b) if is_text(&b) => {
                let lines = String::from_utf8_lossy(&b)
                    .lines()
                    .map(|l| l.replace('\t', "    "))
                    .collect();
                self.mode = Mode::View {
                    title: path,
                    lines,
                    top: 0,
                };
            }
            Ok(_) => self.status = format!("{path} is binary. Press x to extract it."),
            Err(e) => self.status = format!("error: {e}"),
        }
    }
// Start the extraction process for the selected file or disk.
    fn start_extract(&mut self) {
        if self.job.is_some() {
            self.status = "an extraction is already running".into();
            return;
        }
        let Some(e) = self.selected().cloned() else {
            return;
        };
        let path = join(&self.cwd, &e.name);
        // Default name: the disk's name as qcow2, or the file's own name.
        let default = match DiskSource::open(self.fs, &path, true) {
            Ok(src) if src.descriptor.is_some() || e.name.ends_with(".vmdk") => {
                let base = src
                    .descriptor
                    .as_deref()
                    .unwrap_or(&path)
                    .rsplit('/')
                    .next()
                    .unwrap_or("disk")
                    .trim_end_matches(".vmdk")
                    .trim_end_matches("-flat")
                    .to_owned();
                format!("{base}.qcow2")
            }
            Ok(_) => e.name.clone(),
            Err(err) => {
                self.status = format!("cannot extract {path}: {err}");
                return;
            }
        };
        self.mode = Mode::Prompt {
            path,
            input: default,
        };
    }

    /// Handle one key press. Returns what the caller should do, if anything.
    pub fn handle_key(&mut self, key: KeyEvent) -> Option<Action> {
        if key.kind != KeyEventKind::Press {
            return None;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return Some(Action::Quit);
        }
        match &mut self.mode {
            Mode::Help => {
                self.mode = Mode::Browse;
                None
            }
            Mode::View { lines, top, .. } => {
                let max = lines.len().saturating_sub(1);
                match key.code {
                    KeyCode::Esc | KeyCode::Char('q') | KeyCode::Left | KeyCode::Char('h') => {
                        self.mode = Mode::Browse;
                    }
                    KeyCode::Down | KeyCode::Char('j') => *top = (*top + 1).min(max),
                    KeyCode::Up | KeyCode::Char('k') => *top = top.saturating_sub(1),
                    KeyCode::PageDown | KeyCode::Char(' ') => *top = (*top + 20).min(max),
                    KeyCode::PageUp => *top = top.saturating_sub(20),
                    KeyCode::Home | KeyCode::Char('g') => *top = 0,
                    KeyCode::End | KeyCode::Char('G') => *top = max,
                    _ => {}
                }
                None
            }
            Mode::Prompt { path, input } => match key.code {
                KeyCode::Esc => {
                    self.mode = Mode::Browse;
                    self.status = "extraction cancelled".into();
                    None
                }
                KeyCode::Enter => {
                    let out = input.trim().to_owned();
                    let path = path.clone();
                    self.mode = Mode::Browse;
                    if out.is_empty() {
                        self.status = "no output file given".into();
                        return None;
                    }
                    Some(Action::Extract {
                        path,
                        out: PathBuf::from(out),
                    })
                }
                KeyCode::Backspace => {
                    input.pop();
                    None
                }
                KeyCode::Char(c) => {
                    input.push(c);
                    None
                }
                _ => None,
            },
            Mode::Browse => {
                match key.code {
                    KeyCode::Char('q') | KeyCode::Esc => return Some(Action::Quit),
                    KeyCode::Down | KeyCode::Char('j') => self.move_by(1),
                    KeyCode::Up | KeyCode::Char('k') => self.move_by(-1),
                    KeyCode::PageDown => self.move_by(20),
                    KeyCode::PageUp => self.move_by(-20),
                    KeyCode::Home | KeyCode::Char('g') => self.move_by(isize::MIN / 2),
                    KeyCode::End | KeyCode::Char('G') => self.move_by(isize::MAX / 2),
                    KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => self.enter(),
                    KeyCode::Left | KeyCode::Backspace | KeyCode::Char('h') => self.up(),
                    KeyCode::Char('v') => self.view(),
                    KeyCode::Char('x') => self.start_extract(),
                    KeyCode::Char('.') => {
                        self.show_hidden = !self.show_hidden;
                        self.reload();
                        self.status = if self.show_hidden {
                            "showing hidden files".into()
                        } else {
                            "hiding hidden files".into()
                        };
                    }
                    KeyCode::Char('?') => self.mode = Mode::Help,
                    _ => {}
                }
                None
            }
        }
    }

    /// Describe the selected entry for the right pane.
    fn describe(&self, e: &Entry) -> Text<'static> {
        let path = join(&self.cwd, &e.name);
        let mut t: Vec<Line> = vec![heading(&path), Line::raw("")];
        let Some(i) = &e.inode else {
            t.push(Line::raw("cannot read this entry's inode"));
            return Text::from(t);
        };
        let kind = match i.file_type {
            FileType::Directory => "folder",
            FileType::File => "file",
            FileType::Symlink => "symbolic link",
            FileType::Rdm => "raw device mapping (data on another LUN)",
            FileType::Meta => "VMFS metadata",
            FileType::Other(_) => "other",
        };
        t.push(kv("Type", kind));
        if i.file_type != FileType::Directory {
            t.push(kv("Size", format!("{} ({} bytes)", human(i.size), i.size)));
        }
        t.push(kv("Mode", mode_string(i)));
        t.push(kv("Modified", fmt_time(i.mtime)));
        if i.file_type == FileType::Symlink
            && let Ok(target) = self.fs.read_link(i)
        {
            t.push(kv("Target", target));
        }

        let lower = e.name.to_ascii_lowercase();
        if i.is_dir() {
            if let Ok(disks) = export::disks_in(self.fs, &path)
                && !disks.is_empty()
            {
                t.push(Line::raw(""));
                t.push(heading("Disks in this folder"));
                for d in disks {
                    t.push(Line::raw(format!("  {d}")));
                }
            }
        } else if lower.ends_with(".vmx") {
            self.describe_vmx(&path, i, &mut t);
        } else if lower.ends_with(".vmdk") {
            self.describe_disk(&path, &mut t);
        } else if i.file_type == FileType::File
            && i.size <= 64 << 10
            && let Ok(b) = self.fs.read_all(i, 64 << 10)
            && is_text(&b)
        {
            t.push(Line::raw(""));
            t.push(heading("Contents"));
            for l in String::from_utf8_lossy(&b).lines().take(200) {
                t.push(Line::raw(l.replace('\t', "    ")));
            }
        }
        Text::from(t)
    }

    fn describe_disk(&self, path: &str, t: &mut Vec<Line<'static>>) {
        t.push(Line::raw(""));
        t.push(heading("Virtual disk"));
        match DiskSource::open(self.fs, path, true) {
            Ok(src) => {
                if let Some(d) = &src.descriptor {
                    t.push(kv("Descriptor", d.clone()));
                }
                for s in &src.segments {
                    t.push(kv("Data", format!("{} ({})", s.path, human(s.len))));
                }
                t.push(kv("Disk size", human(src.size)));
                for n in &src.notes {
                    t.push(Line::styled(
                        format!("note: {n}"),
                        Style::new().fg(Color::Yellow),
                    ));
                }
                if src.missing() > 0 {
                    t.push(Line::styled(
                        format!(
                            "flat file is {} short of the descriptor",
                            human(src.missing())
                        ),
                        Style::new().fg(Color::Red),
                    ));
                }
                t.push(Line::raw(""));
                t.push(Line::raw("x: extract this disk"));
            }
            Err(e) => t.push(Line::styled(
                format!("cannot extract: {e}"),
                Style::new().fg(Color::Red),
            )),
        }
        // Show the descriptor text itself when it is one.
        if let Ok(i) = self.fs.lookup(path, true)
            && i.size <= 64 << 10
            && let Ok(b) = self.fs.read_all(&i, 64 << 10)
            && vmdk::is_descriptor(&b)
        {
            t.push(Line::raw(""));
            t.push(heading("Descriptor"));
            for l in String::from_utf8_lossy(&b).lines() {
                let l = l.trim_end_matches('\0');
                if !l.is_empty() {
                    t.push(Line::raw(l.to_owned()));
                }
            }
        }
    }

    fn describe_vmx(&self, path: &str, i: &Inode, t: &mut Vec<Line<'static>>) {
        let Ok(b) = self.fs.read_all(i, TEXT_MAX) else {
            return;
        };
        let cfg = Vmx::parse(&String::from_utf8_lossy(&b)).config();
        t.push(Line::raw(""));
        t.push(heading("Virtual machine"));
        t.push(kv("Name", cfg.name.clone()));
        t.push(kv(
            "Memory",
            cfg.memory_mb
                .map_or("not set".into(), |m| format!("{m} MiB")),
        ));
        t.push(kv(
            "CPUs",
            format!(
                "{} ({} socket(s) x {} core(s))",
                cfg.vcpus,
                cfg.sockets(),
                cfg.cores_per_socket
            ),
        ));
        t.push(kv(
            "Firmware",
            if cfg.efi { "UEFI" } else { "BIOS" }.to_owned(),
        ));
        t.push(kv("Guest OS", cfg.guest_os.clone()));
        for n in &cfg.nics {
            t.push(kv(
                &format!("NIC {}", n.index),
                format!("{} {}", n.model, n.mac.as_deref().unwrap_or("")),
            ));
        }
        let dir = parent(path);
        let uuid = format_uuid(&self.fs.info.uuid);
        for d in &cfg.disks {
            let where_ = match vmx::disk_path(&d.file, &dir, &self.fs.info.label, &uuid) {
                Ok(p) => match DiskSource::open(self.fs, &p, true) {
                    Ok(src) => format!("{p} ({})", human(src.size)),
                    Err(e) => format!("{p}: {e}"),
                },
                Err(ds) => format!("{} (on datastore {ds})", d.file),
            };
            t.push(kv(&d.slot(), where_));
        }
        t.push(Line::raw(""));
        t.push(Line::raw(
            "Convert with: vmfs6 vm convert <this .vmx> --target proxmox|qemu --to DIR",
        ));
    }

    fn poll_job(&mut self) {
        let Some(job) = &self.job else {
            return;
        };
        match job.rx.try_recv() {
            Ok(Ok(msg)) => {
                self.status = msg;
                self.job = None;
            }
            Ok(Err(e)) => {
                self.status = format!("extraction failed: {e}");
                self.job = None;
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                self.status = "extraction stopped unexpectedly".into();
                self.job = None;
            }
        }
    }

    pub fn draw(&mut self, f: &mut Frame) {
        let [top, main, bottom] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(3),
            Constraint::Length(1),
        ])
        .areas(f.area());

        let title = format!(
            " vmfs6  {}  {} ",
            if self.fs.info.label.is_empty() {
                "(no label)"
            } else {
                &self.fs.info.label
            },
            self.cwd
        );
        f.render_widget(
            Paragraph::new(title).style(Style::new().add_modifier(Modifier::REVERSED)),
            top,
        );

        if let Mode::View { title, lines, top } = &self.mode {
            let height = main.height.saturating_sub(2) as usize;
            let body: Vec<Line> = lines
                .iter()
                .skip(*top)
                .take(height)
                .map(|l| Line::raw(l.as_str()))
                .collect();
            f.render_widget(
                Paragraph::new(body).block(
                    Block::default()
                        .borders(Borders::ALL)
                        .title(format!(" {title} ")),
                ),
                main,
            );
            let pos = format!(
                " line {}/{}   ↑↓ PgUp PgDn scroll   q back ",
                top + 1,
                lines.len()
            );
            f.render_widget(Paragraph::new(pos), bottom);
            return;
        }

        let [left, right] =
            Layout::horizontal([Constraint::Percentage(45), Constraint::Percentage(55)])
                .areas(main);
        let width = left.width.saturating_sub(4) as usize;
        let items: Vec<ListItem> = self
            .entries
            .iter()
            .map(|e| {
                let (suffix, style) = match e.inode.as_ref().map(|i| i.file_type) {
                    Some(FileType::Directory) => ("/", Style::new().fg(Color::Blue)),
                    Some(FileType::Symlink) => ("@", Style::new().fg(Color::Cyan)),
                    Some(FileType::Rdm) => ("", Style::new().fg(Color::Magenta)),
                    None => ("", Style::new().fg(Color::Red)),
                    _ if e.name.to_ascii_lowercase().ends_with(".vmdk") => {
                        ("", Style::new().fg(Color::Green))
                    }
                    _ => ("", Style::new()),
                };
                let size = match &e.inode {
                    Some(i) if !i.is_dir() => human(i.size),
                    _ => String::new(),
                };
                let name = format!("{}{suffix}", e.name);
                let pad = width
                    .saturating_sub(name.chars().count() + size.len())
                    .max(1);
                ListItem::new(Line::from(vec![
                    Span::styled(name, style),
                    Span::raw(" ".repeat(pad)),
                    Span::styled(size, Style::new().fg(Color::DarkGray)),
                ]))
            })
            .collect();
        let count = format!(" {} item(s) ", self.entries.len());
        let list = List::new(items)
            .block(Block::default().borders(Borders::ALL).title(count))
            .highlight_style(Style::new().add_modifier(Modifier::REVERSED))
            .highlight_symbol("> ");
        f.render_stateful_widget(list, left, &mut self.state);

        let detail = match self.selected().cloned() {
            None => Text::raw("(empty folder)"),
            Some(e) => {
                let key = join(&self.cwd, &e.name);
                match &self.detail {
                    Some((k, t)) if *k == key => t.clone(),
                    _ => {
                        let t = self.describe(&e);
                        self.detail = Some((key, t.clone()));
                        t
                    }
                }
            }
        };
        f.render_widget(
            Paragraph::new(detail)
                .wrap(Wrap { trim: false })
                .block(Block::default().borders(Borders::ALL).title(" Details ")),
            right,
        );

        let status = match &self.job {
            Some(j) => {
                let spin =
                    ['|', '/', '-', '\\'][(j.started.elapsed().as_millis() / 200 % 4) as usize];
                format!(
                    " {spin} {} ({}s)   q quit  ? help ",
                    j.label,
                    j.started.elapsed().as_secs()
                )
            }
            None => format!(
                " {}   ↑↓ move  ⏎ open  ← back  v view  x extract  . hidden  q quit ",
                self.status
            ),
        };
        f.render_widget(Paragraph::new(status), bottom);

        match &self.mode {
            Mode::Prompt { path, input } => {
                let area = centered(main, 70, 5);
                f.render_widget(Clear, area);
                f.render_widget(
                    Paragraph::new(vec![
                        Line::raw(format!(
                            "Extract {path} to (.raw/.img for raw, else qcow2):"
                        )),
                        Line::from(vec![
                            Span::raw("> "),
                            Span::raw(input.clone()),
                            Span::raw("█"),
                        ]),
                        Line::styled(
                            "Enter to start, Esc to cancel",
                            Style::new().fg(Color::DarkGray),
                        ),
                    ])
                    .block(Block::default().borders(Borders::ALL).title(" Extract ")),
                    area,
                );
            }
            Mode::Help => {
                let area = centered(main, 60, 16);
                f.render_widget(Clear, area);
                f.render_widget(
                    Paragraph::new(HELP).block(
                        Block::default()
                            .borders(Borders::ALL)
                            .title(" Keys (any key to close) "),
                    ),
                    area,
                );
            }
            _ => {}
        }
    }
}

const HELP: &str = "  ↑ ↓ / j k      move
  PgUp PgDn      move by a page
  Home End / g G first / last entry
  Enter → l      open folder, or view a text file
  ← Backspace h  parent folder
  v              view a text file (.vmx, .log, ...)
  x              extract the selected file or disk
                 (a .vmdk descriptor extracts its disk)
  .              show or hide dot files
  q Esc          quit

Nothing on the datastore is ever changed.";

fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let w = width.min(area.width);
    let h = height.min(area.height);
    Rect {
        x: area.x + (area.width - w) / 2,
        y: area.y + (area.height - h) / 2,
        width: w,
        height: h,
    }
}

/// Run the explorer in the terminal until the user quits.
pub fn run(fs: &Filesystem, start: &str) -> std::result::Result<(), RunError> {
    let mut app = App::new(fs, start)?;
    let mut terminal = ratatui::init();
    let result = std::thread::scope(|scope| -> std::result::Result<(), RunError> {
        loop {
            app.poll_job();
            terminal.draw(|f| app.draw(f))?;
            if !event::poll(Duration::from_millis(200))? {
                continue;
            }
            let Event::Key(key) = event::read()? else {
                continue;
            };
            match app.handle_key(key) {
                Some(Action::Quit) => {
                    if app.job.is_some() {
                        app.status = "an extraction is still running; wait for it to finish".into();
                        continue;
                    }
                    return Ok(());
                }
                Some(Action::Extract { path, out }) => {
                    let (tx, rx) = channel();
                    let label = format!("extracting {path} to {}", out.display());
                    app.job = Some(Job {
                        label,
                        started: Instant::now(),
                        rx,
                    });
                    scope.spawn(move || {
                        let r = extract(fs, &path, &out);
                        let _ = tx.send(r);
                    });
                }
                None => {}
            }
        }
    });
    ratatui::restore();
    result
}

/// Extract `path` to `out` the way the explorer does: disks as qcow2 unless
/// `out` ends in .raw/.img/.bin/.dd, plain files byte for byte. Returns a
/// message for the status line.
pub fn extract(
    fs: &Filesystem,
    path: &str,
    out: &std::path::Path,
) -> std::result::Result<String, String> {
    let src = DiskSource::open(fs, path, true).map_err(|e| e.to_string())?;
    if src.missing() > 0 {
        return Err(format!(
            "the flat file is {} short of its descriptor; use `vmfs6 extract --allow-short-extents`",
            human(src.missing())
        ));
    }
    let raw = out.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        matches!(
            e.to_ascii_lowercase().as_str(),
            "raw" | "img" | "bin" | "dd"
        )
    });
    // Plain files keep their bytes as-is unless a qcow2 name was asked for.
    let qcow2 = out
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("qcow2"));
    let format = if raw || (!qcow2 && src.descriptor.is_none()) {
        Format::Raw
    } else {
        Format::Qcow2
    };
    let opts = ExportOptions {
        format,
        cluster_bits: 16,
        progress: false,
        overwrite: false,
        allow_short_extents: false,
    };
    let stats = export::export(fs, &src, out, &opts).map_err(|e| e.to_string())?;
    Ok(format!(
        "extracted {path} to {} ({} written)",
        out.display(),
        human(stats.output_size)
    ))
}

/// Why the explorer stopped with an error.
#[derive(Debug, thiserror::Error)]
pub enum RunError {
    #[error("terminal: {0}")]
    Io(#[from] io::Error),
    #[error(transparent)]
    Vmfs(#[from] crate::error::Error),
}
