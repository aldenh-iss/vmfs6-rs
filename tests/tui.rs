// Drives the `browse` file explorer with key presses and checks what it
// draws, using ratatui's in-memory backend.
#![cfg(feature = "tui")]

mod common;

use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use common::{Partition, standard};
use vmfs6::Filesystem;
use vmfs6::export::Format;
use vmfs6::tui::{Action, App, ExtractDialog, Field, OutChoice, Outcome, Place};

fn key(app: &mut App, code: KeyCode) -> Option<Action> {
    app.handle_key(KeyEvent::new(code, KeyModifiers::NONE))
}

fn screen(term: &mut Terminal<TestBackend>, app: &mut App) -> String {
    term.draw(|f| app.draw(f)).unwrap();
    let buf = term.backend().buffer();
    let w = buf.area.width as usize;
    buf.content
        .chunks(w)
        .map(|row| row.iter().map(|c| c.symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Move the selection to `name` in the current folder.
fn select(app: &mut App, name: &str) {
    key(app, KeyCode::Home);
    for _ in 0..200 {
        if app.selected().is_some_and(|e| e.name == name) {
            return;
        }
        key(app, KeyCode::Down);
    }
    panic!("{name} not found in {}", app.cwd());
}

#[test]
fn browse_view_and_extract() {
    let dir = tempfile::tempdir().unwrap();
    let std = standard(dir.path(), Partition::Gpt, &[10]);
    let fs = Filesystem::open(&std.image.paths, false).unwrap();
    let mut term = Terminal::new(TestBackend::new(140, 45)).unwrap();
    let mut app = App::new(&fs, "/").unwrap();

    // Root: folders first, label in the title bar, dot files hidden.
    let s = screen(&mut term, &mut app);
    assert!(s.contains("testds"), "{s}");
    let first = app.selected().unwrap();
    assert!(
        first.inode.as_ref().unwrap().is_dir(),
        "folders sort first, got {}",
        first.name
    );
    assert!(s.contains("vm1/"), "{s}");
    assert!(!s.contains(".fdc.sf"), "{s}");
    // Help opens on ? and closes on any key.
    key(&mut app, KeyCode::Char('?'));
    assert!(screen(&mut term, &mut app).contains("Keys (any key to close)"));
    key(&mut app, KeyCode::Char('z'));
    assert!(!screen(&mut term, &mut app).contains("Keys (any key to close)"));
    key(&mut app, KeyCode::Char('.'));
    assert!(screen(&mut term, &mut app).contains(".fdc.sf"));
    key(&mut app, KeyCode::Char('.'));

    // Into vm1; the descriptor shows the flat file it uses.
    select(&mut app, "vm1");
    key(&mut app, KeyCode::Enter);
    assert_eq!(app.cwd(), "/vm1");
    select(&mut app, "vm1.vmdk");
    let s = screen(&mut term, &mut app);
    assert!(s.contains("/vm1/vm1-flat.vmdk (3.0 TiB)"), "{s}");
    assert!(s.contains("x: extract this disk"), "{s}");

    // The .vmx shows the VM and where its disk is.
    select(&mut app, "vm1.vmx");
    let s = screen(&mut term, &mut app);
    assert!(s.contains("Virtual machine") && s.contains("vm one"), "{s}");
    assert!(
        s.contains("scsi0:0") && s.contains("/vm1/vm1.vmdk (3.0 TiB)"),
        "{s}"
    );

    // Back up: vm1 stays selected.
    key(&mut app, KeyCode::Left);
    assert_eq!(app.cwd(), "/");
    assert_eq!(app.selected().unwrap().name, "vm1");

    // A symlink to a folder opens the folder.
    select(&mut app, "link-vm1");
    key(&mut app, KeyCode::Enter);
    assert_eq!(app.cwd(), "/link-vm1");
    key(&mut app, KeyCode::Left);

    // View a text file, scroll, close.
    select(&mut app, "inline.txt");
    key(&mut app, KeyCode::Char('v'));
    let s = screen(&mut term, &mut app);
    assert!(
        s.contains("hello from an inline VMFS6 file") && s.contains("line 1/1"),
        "{s}"
    );
    key(&mut app, KeyCode::Char('q'));
    assert!(!screen(&mut term, &mut app).contains("line 1/1"));

    // Binary or huge files are not viewed.
    select(&mut app, "lfb.bin");
    key(&mut app, KeyCode::Char('v'));
    assert!(screen(&mut term, &mut app).contains("too large to view"));

    // A descriptor that is not readable shows the flat file picked instead.
    select(&mut app, "vm-bad-desc");
    key(&mut app, KeyCode::Enter);
    select(&mut app, "bad.vmdk");
    let s = screen(&mut term, &mut app);
    assert!(s.contains("/vm-bad-desc/bad-flat.vmdk"), "{s}");
    assert!(s.contains("note:"), "{s}");

    // Extract: the dialog proposes <disk>.qcow2; Esc cancels.
    key(&mut app, KeyCode::Char('x'));
    let s = screen(&mut term, &mut app);
    assert!(s.contains("Extract /vm-bad-desc/bad.vmdk (1.0 MiB)"), "{s}");
    assert!(s.contains("Places"), "{s}");
    assert!(s.contains("Name    bad.qcow2"), "{s}");
    assert_eq!(key(&mut app, KeyCode::Esc), None);
    assert!(screen(&mut term, &mut app).contains("extraction cancelled"));

    // Choose a folder by typing it, and raw format; Enter starts.
    key(&mut app, KeyCode::Char('x'));
    app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    let dest = dir.path().join("out");
    std::fs::create_dir(&dest).unwrap();
    for c in dest.to_str().unwrap().chars() {
        key(&mut app, KeyCode::Char(c));
    }
    key(&mut app, KeyCode::Tab); // places
    key(&mut app, KeyCode::Tab); // name
    key(&mut app, KeyCode::Tab); // format
    key(&mut app, KeyCode::Right); // qcow2 -> raw
    let s = screen(&mut term, &mut app);
    let out = dest.join("bad.raw");
    assert!(s.contains(&format!("Writes  {}", out.display())), "{s}");
    let action = key(&mut app, KeyCode::Enter).unwrap();
    assert_eq!(
        action,
        Action::Extract {
            path: "/vm-bad-desc/bad.vmdk".into(),
            out: out.clone(),
            format: Format::Raw,
        }
    );
    // Run the extraction the way the explorer's worker thread does.
    let msg = vmfs6::tui::extract(&fs, "/vm-bad-desc/bad.vmdk", &out, Format::Raw).unwrap();
    assert!(msg.contains("extracted"), "{msg}");
    let exp = &std.files["/vm-bad-desc/bad-flat.vmdk"];
    assert!(std::fs::read(&out).unwrap() == exp.bytes(0, exp.size as usize));

    // The next dialog remembers the folder and format, and will not
    // overwrite what is there.
    key(&mut app, KeyCode::Char('x'));
    let s = screen(&mut term, &mut app);
    assert!(s.contains(&format!("Writes  {}", out.display())), "{s}");
    assert_eq!(key(&mut app, KeyCode::Enter), None);
    assert!(screen(&mut term, &mut app).contains("already exists"));
    key(&mut app, KeyCode::Esc);

    // Quit.
    assert_eq!(key(&mut app, KeyCode::Char('q')), Some(Action::Quit));
}

#[test]
fn starts_at_a_file() {
    let dir = tempfile::tempdir().unwrap();
    let std = standard(dir.path(), Partition::Raw, &[10]);
    let fs = Filesystem::open(&std.image.paths, false).unwrap();
    let app = App::new(&fs, "/vm1/vm1.vmx").unwrap();
    assert_eq!(app.cwd(), "/vm1");
    assert_eq!(app.selected().unwrap().name, "vm1.vmx");
    assert!(App::new(&fs, "/nope").is_err());
}

fn press(d: &mut ExtractDialog, code: KeyCode) -> Option<Outcome> {
    d.handle_key(KeyEvent::new(code, KeyModifiers::NONE))
}

fn places(dirs: &[&std::path::Path]) -> Vec<Place> {
    dirs.iter()
        .map(|p| Place {
            path: p.to_path_buf(),
            kind: "test".into(),
            free: Some(1 << 30),
        })
        .collect()
}

#[test]
fn extract_dialog_places_names_and_formats() {
    let tmp = tempfile::tempdir().unwrap();
    let a = tmp.path().join("a");
    let b = tmp.path().join("b");
    std::fs::create_dir(&a).unwrap();
    std::fs::create_dir(&b).unwrap();

    // A disk: qcow2, raw, .img. Picking a place fills the folder.
    let mut d = ExtractDialog::new(
        "/vm/x.vmdk",
        1 << 30,
        true,
        "x",
        a.to_str().unwrap(),
        None,
        places(&[&a, &b]),
    );
    assert_eq!(
        d.choices,
        [OutChoice::Qcow2, OutChoice::Raw, OutChoice::Img]
    );
    assert_eq!(d.place, Some(0));
    press(&mut d, KeyCode::Tab);
    assert_eq!(d.focus, Field::Filesystems);
    press(&mut d, KeyCode::Down);
    assert_eq!(d.folder, b.to_str().unwrap());
    assert_eq!(d.output(), b.join("x.qcow2"));
    // Format: the extension follows.
    press(&mut d, KeyCode::Tab);
    press(&mut d, KeyCode::Tab);
    press(&mut d, KeyCode::Left);
    assert_eq!(d.choice(), OutChoice::Img);
    assert_eq!(d.output(), b.join("x.img"));
    // Rename.
    press(&mut d, KeyCode::BackTab);
    assert_eq!(d.focus, Field::Name);
    press(&mut d, KeyCode::Backspace);
    for c in "disk".chars() {
        press(&mut d, KeyCode::Char(c));
    }
    assert_eq!(
        press(&mut d, KeyCode::Enter),
        Some(Outcome::Extract {
            out: b.join("disk.img"),
            format: Format::Raw
        })
    );

    // Bad names are refused in the dialog.
    d.name = "sub/disk".into();
    assert_eq!(press(&mut d, KeyCode::Enter), None);
    assert!(d.error.as_deref().unwrap().contains("cannot contain '/'"));
    d.name = " ".into();
    assert_eq!(press(&mut d, KeyCode::Enter), None);

    // A folder that does not exist: warn first, create on the second Enter.
    let new = tmp.path().join("new/deeper");
    let mut d = ExtractDialog::new(
        "/f.log",
        10,
        false,
        "f.log",
        new.to_str().unwrap(),
        None,
        vec![],
    );
    assert_eq!(d.choice(), OutChoice::AsIs);
    assert_eq!(d.output(), new.join("f.log"));
    assert_eq!(press(&mut d, KeyCode::Enter), None);
    assert!(d.error.as_deref().unwrap().contains("press Enter again"));
    assert!(!new.exists());
    assert_eq!(
        press(&mut d, KeyCode::Enter),
        Some(Outcome::Extract {
            out: new.join("f.log"),
            format: Format::Raw
        })
    );
    assert!(new.is_dir());

    // Last choice is offered again.
    let d = ExtractDialog::new(
        "/vm/x.vmdk",
        1,
        true,
        "x",
        "/",
        Some(OutChoice::Raw),
        vec![],
    );
    assert_eq!(d.choice(), OutChoice::Raw);
}
