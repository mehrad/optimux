//! `omx memory` end to end: the real binary, a temporary omx home, a repo
//! folder, and a scripted "editor".

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Env {
    _dir: tempfile::TempDir,
    home: PathBuf,
    repo: PathBuf,
    editor: PathBuf,
}

fn setup() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("omx-home");
    let repo = dir.path().join("alpha");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    let editor = dir.path().join("editor.sh");
    Env {
        home,
        repo,
        editor,
        _dir: dir,
    }
}

impl Env {
    /// The "editor" replaces the file with `text`.
    fn editor_writes(&self, text: &str) {
        std::fs::write(
            &self.editor,
            format!("#!/bin/sh\ncat > \"$1\" <<'OMX_EOF'\n{text}OMX_EOF\n"),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&self.editor, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    fn omx(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_omx"))
            .args(args)
            .current_dir(&self.repo)
            .env("OMX_HOME", &self.home)
            .env("EDITOR", &self.editor)
            .env_remove("VISUAL")
            .output()
            .unwrap()
    }
}

fn out(o: &Output) -> String {
    assert!(
        o.status.success(),
        "failed: {}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8_lossy(&o.stdout).to_string()
}

#[test]
fn edit_then_undo_brings_the_earlier_text_back() {
    let e = setup();
    let first = out(&e.omx(&["memory", "show", "project"]));
    assert!(
        first.contains("project memory: alpha") && first.contains("# Project Memory"),
        "{first}"
    );

    e.editor_writes("# Project Memory\nUse tabs, never spaces.\n");
    assert!(out(&e.omx(&["memory", "edit"])).contains("Saved project memory"));
    assert!(out(&e.omx(&["memory", "show", "project"])).contains("Use tabs, never spaces."));

    assert!(out(&e.omx(&["memory", "undo"])).contains("Undid change #1 to project alpha memory"));
    let back = out(&e.omx(&["memory", "show", "project"]));
    assert!(
        !back.contains("Use tabs") && back.contains("This file contains project-specific rules"),
        "{back}"
    );

    let history = out(&e.omx(&["memory", "history"]));
    let lines: Vec<&str> = history.lines().collect();
    assert_eq!(lines.len(), 2, "{history}");
    assert!(
        lines[0].starts_with("#2") && lines[0].contains("undo"),
        "{history}"
    );
    assert!(
        lines[1].starts_with("#1") && lines[1].contains("user"),
        "{history}"
    );
    assert!(e.home.join("omx.db").exists());
}

#[test]
fn personal_memory_is_shared_by_projects() {
    let e = setup();
    e.editor_writes("# Personal Memory\nCall me Sam.\n");
    out(&e.omx(&["memory", "edit", "personal"]));
    let other = e.repo.parent().unwrap().join("beta");
    std::fs::create_dir_all(&other).unwrap();
    let o = Command::new(env!("CARGO_BIN_EXE_omx"))
        .args(["memory", "show"])
        .current_dir(&other)
        .env("OMX_HOME", &e.home)
        .output()
        .unwrap();
    let shown = out(&o);
    assert!(
        shown.contains("Call me Sam.") && shown.contains("project memory: beta"),
        "{shown}"
    );
}

#[test]
fn too_much_text_is_refused_and_kept() {
    let e = setup();
    e.editor_writes(&format!("{}\n", "x".repeat(20_001)));
    let o = e.omx(&["memory", "edit"]);
    assert!(!o.status.success());
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(
        err.contains("limit is 20,000") && err.contains("your text is in"),
        "{err}"
    );
    let kept = err.rsplit("your text is in ").next().unwrap().trim();
    assert!(Path::new(kept).exists());
    std::fs::remove_file(kept).ok();
    assert!(out(&e.omx(&["memory", "history"])).contains("No memory changes yet."));
}

#[test]
fn export_and_import() {
    let e = setup();
    e.editor_writes("# Professional Memory\nConventional commits.\n");
    out(&e.omx(&["memory", "edit", "professional"]));
    let file = e.home.join("mem.md");
    out(&e.omx(&["memory", "export", "-o", file.to_str().unwrap()]));
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(text.contains(
        "<!-- omx memory: professional -->\n# Professional Memory\nConventional commits."
    ));
    std::fs::write(
        &file,
        text.replace("Conventional commits.", "Signed commits."),
    )
    .unwrap();
    assert!(
        out(&e.omx(&["memory", "import", file.to_str().unwrap()]))
            .contains("1 memory text(s) changed")
    );
    assert!(out(&e.omx(&["memory", "show", "professional"])).contains("Signed commits."));
}
