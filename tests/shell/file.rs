//! Commands that touch files: saving, reverting, opening, and quitting with unsaved changes.
//! They run against real files in a temporary directory.

use crate::common::{keys, text, typ};

use neonemacs::core::effect::{Effect, Event, StatTarget, WriteRequest};
use neonemacs::core::{
    Backing, Code, Config, Confirm, DiskState, Doc, Editor, Eol, FilePath, Key, Mode, Prefix,
    Setting, Value, Window, request_open, step, switch_to,
};
use neonemacs::shell::{RecoveryPolicy, file, perform_all};

use std::fs;
use std::path::Path;

fn core_path(path: &Path) -> FilePath {
    FilePath::resolve("", path.to_str().unwrap())
}

fn visit(ed: Editor, path: &Path) -> Editor {
    let path = ed.resolve_path(path.to_str().unwrap());
    let (ed, fx) = request_open(ed, path, None, true, Vec::new());
    let ed = perform_all(ed, None, fx, &RecoveryPolicy::Disabled);
    ed.with_window(|w| Window { point: 0, ..w })
}

#[test]
fn oversized_file_is_refused_and_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("big.txt");
    fs::write(&path, b"0123456789").unwrap();
    let ed = Editor::default().set_config(
        Config::default()
            .set(Setting::MaxFileSize, Value::Int(4))
            .unwrap(),
    );
    let count = ed.buffers().iter().count();
    let ed = visit(ed, &path);

    assert_eq!(ed.buffers().iter().count(), count);
    assert_eq!(ed.message(), "File too large: 10 bytes (max-file-size 4)");
    assert_eq!(fs::read(&path).unwrap(), b"0123456789");
}

#[test]
fn external_change_asks_before_overwrite() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("f.txt");
    fs::write(&path, b"one").unwrap();
    let ed = visit(Editor::default(), &path);
    let mut ed = typ(ed, "x");

    fs::write(&path, b"external change").unwrap();
    ed = keys(ed, "C-x C-s");
    assert!(matches!(
        ed.mode(),
        Mode::Confirm {
            kind: Confirm::SaveExternal { .. },
            ..
        }
    ));
    assert_eq!(fs::read(&path).unwrap(), b"external change");

    ed = keys(ed, "n");
    assert_eq!(
        ed.mode(),
        &Mode::Normal {
            prefix: Prefix::None
        }
    );
    assert_eq!(fs::read(&path).unwrap(), b"external change");

    let _ = keys(ed, "C-x C-s y");
    assert_eq!(fs::read(&path).unwrap(), b"xone");
}

#[test]
fn own_save_is_not_external() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("f.txt");
    fs::write(&path, b"abc").unwrap();
    let ed = visit(Editor::default(), &path);

    let mut ed = typ(ed, "d");
    ed = keys(ed, "C-x C-s");
    assert_eq!(
        ed.mode(),
        &Mode::Normal {
            prefix: Prefix::None
        }
    );
    assert_eq!(fs::read(&path).unwrap(), b"dabc");

    ed = typ(ed, "e");
    ed = keys(ed, "C-x C-s");
    assert_eq!(
        ed.mode(),
        &Mode::Normal {
            prefix: Prefix::None
        }
    );
    assert_eq!(fs::read(&path).unwrap(), b"deabc");
}

#[test]
fn toggle_eol_allows_a_lossless_retry_after_a_rejected_lf_save() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("f.txt");
    fs::write(&path, b"a\nb\n").unwrap();
    let ed = visit(Editor::default(), &path).insert_at(1, b"\r");
    assert_eq!(ed.buffer().eol(), Eol::Lf);

    let ed = keys(ed, "C-x C-s");
    assert_eq!(fs::read(&path).unwrap(), b"a\nb\n");
    assert!(ed.buffer().modified());

    let ed = keys(typ(keys(ed, "M-x"), "toggle-eol"), "RET C-x C-s");
    assert_eq!(fs::read(&path).unwrap(), b"a\r\r\nb\r\n");
    assert!(!ed.buffer().modified());

    let reopened = visit(Editor::default(), &path);
    assert_eq!(reopened.buffer().eol(), Eol::Crlf);
    assert_eq!(reopened.buffer().text(), ed.buffer().text());
    assert_eq!(text(&reopened), "a\r\nb\n");
}

#[test]
fn confirmed_missing_file_saves_without_asking() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("new.txt");
    let ed = visit(Editor::default(), &path);
    let mut ed = typ(ed, "hi");
    ed = keys(ed, "C-x C-s");
    assert_eq!(
        ed.mode(),
        &Mode::Normal {
            prefix: Prefix::None
        }
    );
    assert_eq!(fs::read(&path).unwrap(), b"hi");
}

#[test]
fn quit_asks_only_with_unsaved_changes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("f.txt");
    fs::write(&path, b"abc").unwrap();

    let clean = visit(Editor::default(), &path);
    let clean = keys(clean, "C-x C-c");
    assert!(clean.quit());

    let dirty = visit(Editor::default(), &path);
    let mut dirty = typ(dirty, "x");
    dirty = keys(dirty, "C-x C-c");
    assert!(matches!(
        dirty.mode(),
        Mode::Confirm {
            kind: Confirm::QuitUnsaved,
            ..
        }
    ));
    assert!(!dirty.quit());
    dirty = keys(dirty, "n");
    assert!(!dirty.quit());
    dirty = keys(dirty, "C-x C-c y");
    assert!(dirty.quit());
}

#[test]
fn file_commands_find_goto_revert_write() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("f.txt");
    fs::write(&path, b"one\ntwo\nthree\n").unwrap();
    let mut ed = Editor::default();

    ed = keys(ed, "C-x C-f");
    ed = typ(ed, &path.display().to_string());
    ed = keys(ed, "RET");
    assert_eq!(text(&ed), "one\ntwo\nthree\n");

    ed = keys(ed, "M-x");
    ed = typ(ed, "goto-line");
    ed = keys(ed, "RET");
    ed = typ(ed, "2");
    ed = keys(ed, "RET");
    assert_eq!(ed.window().point, 4);

    ed = typ(ed, "x");
    ed = keys(ed, "M-x");
    ed = typ(ed, "revert-buffer");
    ed = keys(ed, "RET");
    assert!(matches!(
        ed.mode(),
        Mode::Confirm {
            kind: Confirm::RevertModified(_),
            ..
        }
    ));
    ed = keys(ed, "y");
    assert_eq!(text(&ed), "one\ntwo\nthree\n");

    let copy = dir.path().join("copy.txt");
    ed = keys(ed, "M-x");
    ed = typ(ed, "write-file");
    ed = keys(ed, "RET");
    ed = typ(ed, &copy.display().to_string());
    let _ = keys(ed, "RET");
    assert_eq!(fs::read(&copy).unwrap(), b"one\ntwo\nthree\n");
}

#[test]
fn write_file_over_existing_file_asks_first() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("f.txt");
    let other = dir.path().join("other.txt");
    fs::write(&path, b"abc").unwrap();
    fs::write(&other, b"precious").unwrap();
    let mut ed = visit(Editor::default(), &path);

    ed = keys(ed, "M-x");
    ed = typ(ed, "write-file");
    ed = keys(ed, "RET");
    ed = typ(ed, &other.display().to_string());
    ed = keys(ed, "RET");
    assert!(matches!(
        ed.mode(),
        Mode::Confirm {
            kind: Confirm::OverwriteFile { .. },
            ..
        }
    ));
    assert_eq!(fs::read(&other).unwrap(), b"precious");

    ed = keys(ed, "n");
    assert_eq!(fs::read(&other).unwrap(), b"precious");
    assert_eq!(ed.buffer().name(), "f.txt");

    ed = keys(ed, "M-x");
    ed = typ(ed, "write-file");
    ed = keys(ed, "RET");
    ed = typ(ed, &other.display().to_string());
    ed = keys(ed, "RET y");
    assert_eq!(fs::read(&other).unwrap(), b"abc");
    assert_eq!(ed.buffer().name(), "other.txt");
}

#[test]
fn save_detects_file_created_after_opening_missing_path() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("new.txt");
    let ed = visit(Editor::default(), &path);
    let mut ed = typ(ed, "mine");

    fs::write(&path, b"theirs").unwrap();
    ed = keys(ed, "C-x C-s");
    assert!(matches!(
        ed.mode(),
        Mode::Confirm {
            kind: Confirm::SaveExternal { .. },
            ..
        }
    ));
    assert_eq!(fs::read(&path).unwrap(), b"theirs");
}

#[test]
fn save_requests_disk_stat_first() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("f.txt");
    fs::write(&path, b"abc").unwrap();
    let ed = visit(Editor::default(), &path);
    let id = ed.window().buffer;
    let mut ed = typ(ed, "x");

    let mut fx: Vec<Effect> = Vec::new();
    for k in [Key::ctrl('x'), Key::ctrl('s')] {
        let (next, effects) = step(ed, Event::Key(k));
        ed = next;
        fx.extend(effects);
    }
    assert_eq!(
        fx,
        vec![Effect::StatDisk {
            target: StatTarget::Save(id),
            path: core_path(&path)
        }]
    );
    assert_eq!(fs::read(&path).unwrap(), b"abc");
}

fn request_own_write(ed: Editor, path: &Path) -> (Editor, WriteRequest) {
    let id = ed.buffer().id();
    let (ed, fx) = step(
        ed,
        Event::Disk {
            target: StatTarget::Save(id),
            path: core_path(path),
            outcome: file::inspect_disk(path),
        },
    );
    let [Effect::WriteFile(request)] = fx.as_slice() else {
        panic!("expected an own-file write");
    };
    (ed, request.clone())
}

#[test]
fn written_records_disk_and_reports_wrote() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("f.txt");
    let cp = core_path(&path);
    fs::write(&path, b"abc").unwrap();
    let ed = visit(Editor::default(), &path);
    let id = ed.window().buffer;
    let (ed, request) = request_own_write(typ(ed, "x"), &path);
    let disk =
        file::save_doc_checked(&path, ed.buffer().eol(), ed.buffer().text(), |_| Ok(())).unwrap();
    let revision = ed.buffer().write_revision();

    let (ed, fx) = step(
        ed,
        Event::Written {
            request,
            result: Ok((disk, revision)),
        },
    );
    let buf = ed.buffer_by_id(id);
    assert!(!buf.modified());
    assert_eq!(
        *buf.backing(),
        Backing::File {
            path: FilePath::resolve("", path.to_str().unwrap()),
            disk: disk.into()
        }
    );
    assert_eq!(fx, [] as [Effect; 0]);
    assert_eq!(ed.message(), format!("Wrote {}", cp.as_str()));
}

#[test]
fn write_failure_keeps_buffer_modified() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("f.txt");
    fs::write(&path, b"abc").unwrap();
    let ed = visit(Editor::default(), &path);
    let id = ed.window().buffer;
    let (ed, request) = request_own_write(typ(ed, "x"), &path);

    let (ed, fx) = step(
        ed,
        Event::Written {
            request,
            result: Err("disk full".to_owned()),
        },
    );
    assert_eq!(fx, [] as [Effect; 0]);
    assert_eq!(ed.message(), "Save failed: disk full");
    assert!(ed.buffer_by_id(id).modified());
}

#[test]
fn confirmed_external_writes_without_recheck() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("f.txt");
    fs::write(&path, b"abc").unwrap();
    let ed = visit(Editor::default(), &path);
    let id = ed.window().buffer;
    let ed = typ(ed, "x");
    fs::write(&path, b"external").unwrap();

    let ed = keys(ed, "C-x C-s");
    assert!(matches!(
        ed.mode(),
        Mode::Confirm {
            kind: Confirm::SaveExternal { id: k, path: checked },
            ..
        } if *k == id && *checked == core_path(&path)
    ));
    let (_, fx) = step(ed, Event::Key(Key::plain(Code::Char('y'))));
    let [Effect::WriteFile(request)] = fx.as_slice() else {
        panic!("expected confirmed own-file write");
    };
    assert_eq!(request.id(), id);
    assert_eq!(request.source_path(), Some(&core_path(&path)));
    assert_eq!(request.path(), &core_path(&path));
}

#[test]
fn save_as_allows_a_missing_target_beside_a_long_existing_filename() {
    save_as_beside_a_long_filename(true);
}

#[test]
fn save_as_allows_a_missing_target_beside_a_long_missing_filename() {
    save_as_beside_a_long_filename(false);
}

fn save_as_beside_a_long_filename(existing: bool) {
    let dir = tempfile::tempdir().unwrap();
    let visited = dir.path().join(format!("new.{}é", "a".repeat(249)));
    if existing {
        fs::write(&visited, b"keep").unwrap();
    }
    let target = dir.path().join("new.txt");

    let ed = Editor::default();
    let scratch = ed.buffer().id();
    let ed = visit(ed, &visited);
    assert_eq!(ed.buffer().file_path(), Some(core_path(&visited).as_str()));
    let ed = keys(typ(switch_to(ed, scratch), "replace"), "M-x");
    let ed = keys(typ(ed, "write-file"), "RET");
    let ed = keys(typ(ed, target.to_str().unwrap()), "RET");

    assert_eq!(fs::read(&target).unwrap(), b"replace");
    if existing {
        assert_eq!(fs::read(&visited).unwrap(), b"keep");
    } else {
        assert!(!visited.exists());
    }
    assert_eq!(ed.buffer().file_path(), Some(core_path(&target).as_str()));
    assert!(!ed.buffer().modified());
    assert_eq!(
        fs::read_dir(dir.path()).unwrap().count(),
        1 + usize::from(existing)
    );
}

#[test]
fn save_as_refuses_an_unproven_missing_alias_without_writing() {
    let dir = tempfile::tempdir().unwrap();
    let visited = dir.path().join("New.txt");
    let target = dir.path().join("new.txt");

    let ed = Editor::default();
    let scratch = ed.buffer().id();
    let ed = visit(ed, &visited);
    let owner = ed.buffer().id();
    assert_eq!(ed.buffer().file_path(), Some(core_path(&visited).as_str()));
    let save_as = |ed| {
        let ed = keys(ed, "M-x");
        let ed = keys(typ(ed, "write-file"), "RET");
        keys(typ(ed, target.to_str().unwrap()), "RET")
    };
    let ed = save_as(typ(switch_to(ed, scratch), "replace"));
    assert!(!target.exists());
    assert!(ed.buffer().modified());
    assert_eq!(ed.buffer().file_path(), None);
    assert!(
        ed.message()
            .contains("cannot determine whether another buffer visits the destination")
    );
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);

    let ed = save_as(ed.kill_buffer_id(owner));
    assert_eq!(fs::read(&target).unwrap(), b"replace");
    assert_eq!(ed.buffer().file_path(), Some(core_path(&target).as_str()));
    assert!(!ed.buffer().modified());
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[cfg(windows)]
fn directory_junction(path: &Path, target: &Path) {
    let output = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command",
            "New-Item -ItemType Junction -Path $env:TEST_LINK -Target $env:TEST_TARGET -ErrorAction Stop"])
        .env("TEST_LINK", path)
        .env("TEST_TARGET", target)
        .output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(any(unix, windows))]
#[test]
fn save_as_does_not_create_a_missing_target_visited_through_a_link() {
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("new.txt");
    let alias = dir.path().join("link.txt");
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        symlink("middle.txt", &alias).unwrap();
        symlink("new.txt", dir.path().join("middle.txt")).unwrap();
    }
    #[cfg(windows)]
    {
        // Leave a dangling junction without requiring the Windows symlink privilege.
        fs::create_dir(&real).unwrap();
        directory_junction(&alias, &real);
        fs::remove_dir(&real).unwrap();
    }

    let ed = Editor::default();
    let scratch = ed.buffer().id();
    #[cfg(unix)]
    let ed = visit(ed, &alias);
    #[cfg(windows)]
    let ed = {
        // Windows may reject opening a dangling junction as a file. Retain its backing
        // in the editor as if the target disappeared after the buffer was opened.

        let (ed, id) = ed.add_buffer(
            "link.txt",
            Doc::default(),
            Backing::File {
                path: core_path(&alias),
                disk: DiskState::Unknown,
            },
        );
        switch_to(ed, id)
    };
    assert_eq!(ed.buffer().file_path(), Some(core_path(&alias).as_str()));
    let owner = ed.buffer().id();
    let save_as = |ed| {
        let ed = keys(ed, "M-x");
        let ed = keys(typ(ed, "write-file"), "RET");
        keys(typ(ed, real.to_str().unwrap()), "RET")
    };
    let ed = save_as(typ(switch_to(ed, scratch), "replace"));
    assert!(!real.exists());
    assert!(ed.buffer().modified());
    assert_eq!(ed.buffer().file_path(), None);

    let ed = save_as(ed.kill_buffer_id(owner));
    assert_eq!(fs::read(&real).unwrap(), b"replace");
    assert!(!ed.buffer().modified());
}

#[cfg(any(unix, windows))]
#[test]
fn save_as_refuses_an_alias_of_another_buffers_file() {
    let dir = tempfile::tempdir().unwrap();
    let real_dir = dir.path().join("real");
    fs::create_dir(&real_dir).unwrap();
    let real = real_dir.join("file.txt");
    fs::write(&real, b"keep").unwrap();

    #[cfg(unix)]
    let alias = {
        let alias = dir.path().join("link.txt");
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        alias
    };
    #[cfg(windows)]
    let alias = {
        let junction = dir.path().join("link");
        directory_junction(&junction, &real_dir);
        junction.join("file.txt")
    };

    for (visited, destination) in [(&real, &alias), (&alias, &real)] {
        let ed = visit(Editor::default(), visited);
        let ed = keys(ed, "M-x");
        let ed = keys(typ(ed, "switch-to-buffer"), "RET");
        let ed = keys(typ(ed, "*scratch*"), "RET");
        assert_eq!(ed.buffer().name(), "*scratch*");
        let ed = keys(typ(ed, "replace"), "M-x");
        let ed = keys(typ(ed, "write-file"), "RET");
        let ed = keys(typ(ed, destination.to_str().unwrap()), "RET");
        assert!(matches!(
            ed.mode(),
            Mode::Confirm {
                kind: Confirm::OverwriteFile { .. },
                ..
            }
        ));
        let ed = keys(ed, "y");
        assert_eq!(
            fs::read(&real).unwrap(),
            b"keep",
            "{visited:?} -> {destination:?}"
        );
        assert!(ed.buffer().modified());
        assert_eq!(ed.buffer().file_path(), None);
    }
}

#[cfg(windows)]
#[test]
fn save_as_through_a_windows_alias_keeps_the_existing_name_and_marks_clean() {
    for alias in ["note.txt", "Note.txt."] {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("Note.txt");
        let requested = dir.path().join(alias);
        fs::write(&target, b"old").unwrap();

        let ed = keys(typ(Editor::default(), "new"), "M-x");
        let ed = keys(typ(ed, "write-file"), "RET");
        let ed = keys(typ(ed, requested.to_str().unwrap()), "RET");
        assert!(matches!(
            ed.mode(),
            Mode::Confirm {
                kind: Confirm::OverwriteFile { .. },
                ..
            }
        ));
        let ed = keys(ed, "y");

        assert!(!ed.buffer().modified(), "{alias}: {}", ed.message());
        assert_eq!(
            ed.buffer().file_path(),
            Some(core_path(&requested).as_str())
        );
        assert_eq!(fs::read(target).unwrap(), b"new");
        let names: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, [std::ffi::OsStr::new("Note.txt")]);
    }
}

#[test]
fn save_symlink_target_and_stat_disk_consistency() {
    let dir = tempfile::tempdir().unwrap();
    let real_file = dir.path().join("real.txt");
    fs::write(&real_file, b"original real data").unwrap();

    let link_file = dir.path().join("link.txt");
    #[cfg(unix)]
    let link_created = std::os::unix::fs::symlink(&real_file, &link_file).is_ok();
    #[cfg(windows)]
    let link_created = std::os::windows::fs::symlink_file(&real_file, &link_file).is_ok();

    if !link_created {
        // Skipping test on Windows when Developer Mode / Elevation is not enabled
        return;
    }

    // Save through link_file
    let state_after_save = file::save_doc_checked(
        &link_file,
        Eol::Lf,
        &Doc::from_bytes(b"updated through symlink"),
        |_| Ok(()),
    )
    .unwrap();
    let stat_via_link = file::disk_state(&link_file);
    let stat_via_target = file::disk_state(&real_file);

    assert_eq!(
        DiskState::from(state_after_save),
        stat_via_link,
        "The saved checkpoint must match disk_state(link)"
    );
    assert_eq!(
        stat_via_link, stat_via_target,
        "StatDisk on link must match target file metadata"
    );
    assert_eq!(fs::read(&real_file).unwrap(), b"updated through symlink");
}

#[test]
fn save_creates_missing_parent_directories() {
    let dir = tempfile::tempdir().unwrap();
    let nested = dir.path().join("a/b/c/new.txt");

    let ed = visit(Editor::default(), &nested);
    let ed = keys(typ(ed, "hello"), "C-x C-s");

    assert_eq!(fs::read(&nested).unwrap(), b"hello");
    assert!(!ed.buffer().modified());
    assert_eq!(ed.buffer().backing().disk(), file::disk_state(&nested));
}

#[test]
fn save_fails_gracefully_when_parent_is_a_regular_file() {
    let dir = tempfile::tempdir().unwrap();
    let blocker = dir.path().join("blocker");
    fs::write(&blocker, b"original").unwrap();

    let blocked_target = blocker.join("sub/new.txt");
    let err = file::save_doc_checked(&blocked_target, Eol::Lf, &Doc::from_bytes(b"x"), |_| Ok(()))
        .unwrap_err();
    assert_ne!(err.kind(), std::io::ErrorKind::NotFound);

    let ed = keys(typ(Editor::default(), "unsaved"), "M-x");
    let ed = keys(typ(ed, "write-file"), "RET");
    let ed = keys(typ(ed, blocked_target.to_str().unwrap()), "RET");

    assert!(ed.buffer().modified());
    assert_eq!(ed.buffer().file_path(), None);
    if cfg!(windows) {
        assert!(ed.message().starts_with("Save failed: "));
    } else {
        assert!(ed.message().starts_with("Cannot check "));
    }
    assert_eq!(fs::read(&blocker).unwrap(), b"original");
}

#[test]
fn write_file_to_visited_missing_path_does_not_create_parent_dir() {
    let dir = tempfile::tempdir().unwrap();
    let shared_dir = dir.path().join("new_dir");
    let shared_file = shared_dir.join("shared.txt");

    let ed = Editor::default();
    let scratch = ed.buffer().id();

    let ed = visit(ed, &shared_file);
    assert_eq!(
        ed.buffer().file_path(),
        Some(core_path(&shared_file).as_str())
    );

    let ed = keys(typ(switch_to(ed, scratch), "conflict"), "M-x");
    let ed = keys(typ(ed, "write-file"), "RET");
    let ed = keys(typ(ed, shared_file.to_str().unwrap()), "RET");

    assert!(!shared_dir.exists());
    assert!(ed.buffer().modified());
    assert_eq!(ed.buffer().file_path(), None);
}
