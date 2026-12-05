//! `write_file` and `edit_file`: the models' tools for changing files (ports
//! `core/files.py`).
//!
//! Only inside the project, never into `.git` or omx's own folder, text
//! only, and atomically (a temporary file renamed over the target). The
//! path check here is the safety boundary: the target is resolved with
//! symlinks and must stay inside the project folder.
//!
//! Flow: [`prepare_write`] / [`prepare_edit`] check everything and compute
//! the change (nothing is written); the user approves it; [`apply`] writes
//! it, after checking that the file didn't change in the meantime.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use sha2_lite::digest;

use crate::security::{SecretMask, secret_mark};

/// A file larger than this isn't written or edited.
pub const MAX_BYTES: usize = 1_000_000;
/// Diff lines shown in the approval and the chat.
pub const DIFF_LINES: usize = 400;
/// write_file may not cut a file this long to half its lines or less.
pub const SHRINK_MIN_LINES: usize = 20;

#[derive(Debug, Clone, PartialEq)]
pub struct FileError(pub String);

impl std::fmt::Display for FileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for FileError {}

fn err<T>(msg: impl Into<String>) -> Result<T, FileError> {
    Err(FileError(msg.into()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Create,
    Replace,
    Edit,
}

impl Op {
    pub fn as_str(self) -> &'static str {
        match self {
            Op::Create => "create",
            Op::Replace => "replace",
            Op::Edit => "edit",
        }
    }
}

/// A checked change, ready for approval.
#[derive(Debug, Clone, PartialEq)]
pub struct Change {
    pub abs: PathBuf,
    pub path: String,
    pub op: Op,
    pub new_text: String,
    before_digest: Option<String>,
    pub lines_before: usize,
    pub lines_after: usize,
    pub added: usize,
    pub removed: usize,
    /// Unified diff with saved keys hidden.
    pub diff: String,
}

impl Change {
    /// The one-line label shown in the approval and the chat.
    pub fn describe(&self) -> String {
        match self.op {
            Op::Create => format!("✎ create {} ({} lines)", self.path, self.lines_after),
            op => format!(
                "✎ {} {} (+{} −{})",
                op.as_str(),
                self.path,
                self.added,
                self.removed
            ),
        }
    }
}

/// (absolute real path, path relative to the project) for `path`, relative to
/// the project or absolute inside it. Symlinks are followed, so a link out of
/// the project is refused like a path that leaves it. `omx_home` is never
/// written.
pub fn resolve_target(
    project: &Path,
    path: &str,
    omx_home: &Path,
) -> Result<(PathBuf, String), FileError> {
    let raw = path.trim();
    if raw.is_empty() {
        return err("path is empty.");
    }
    if raw.contains('\0') {
        return err("path contains a NUL character.");
    }
    let root = project
        .canonicalize()
        .map_err(|e| FileError(format!("the project folder can't be read: {e}")))?;
    let joined = if Path::new(raw).is_absolute() {
        PathBuf::from(raw)
    } else {
        root.join(raw)
    };
    let real = realpath(&joined);
    if !real.starts_with(&root) || real == root {
        return err(format!(
            "{raw} is outside the project folder; only files inside {} can be written.",
            root.display()
        ));
    }
    let rel = real
        .strip_prefix(&root)
        .unwrap()
        .to_string_lossy()
        .to_string();
    if Path::new(&rel)
        .components()
        .any(|c| c.as_os_str() == ".git")
    {
        return err(format!(
            "{rel} is inside .git; git's own files are never written by these tools."
        ));
    }
    let home = realpath(omx_home);
    if real.starts_with(&home) {
        return err(format!("{rel} is in omx's own data folder."));
    }
    if real.is_dir() {
        return err(format!("{rel} is a folder, not a file."));
    }
    Ok((real, rel))
}

/// Like `realpath`: the longest existing prefix is canonicalized (following
/// symlinks) and the rest normalized onto it.
fn realpath(p: &Path) -> PathBuf {
    let mut existing = p.to_path_buf();
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(c) = existing.canonicalize() {
            let mut out = c;
            for part in rest.iter().rev() {
                if part == ".." {
                    out.pop();
                } else if part != "." {
                    out.push(part);
                }
            }
            return out;
        }
        match (
            existing.file_name().map(|n| n.to_os_string()),
            existing.parent(),
        ) {
            (Some(name), Some(parent)) => {
                rest.push(name);
                existing = parent.to_path_buf();
            }
            _ => {
                // a trailing `..` or `.`: keep it for the lexical pass
                if let Some(parent) = existing.parent() {
                    rest.push(
                        existing
                            .components()
                            .next_back()
                            .map(|c| c.as_os_str().to_os_string())
                            .unwrap_or_default(),
                    );
                    existing = parent.to_path_buf();
                } else {
                    return p.to_path_buf();
                }
            }
        }
    }
}

fn read_text(real: &Path, rel: &str) -> Result<String, FileError> {
    let data = std::fs::read(real).map_err(|e| FileError(format!("{rel} can't be read: {e}")))?;
    if data.len() > MAX_BYTES {
        return err(format!(
            "{rel} is {} bytes; files over {MAX_BYTES} bytes aren't edited by these tools.",
            data.len()
        ));
    }
    if data.contains(&0) {
        return err(format!(
            "{rel} looks like a binary file; only text files can be changed."
        ));
    }
    String::from_utf8(data).map_err(|_| {
        FileError(format!(
            "{rel} isn't UTF-8 text; only UTF-8 text files can be changed."
        ))
    })
}

fn lines(text: &str) -> usize {
    text.lines().count()
}

fn is_bad_control(c: char) -> bool {
    matches!(c as u32, 0x00..=0x08 | 0x0b | 0x0e..=0x1f | 0x7f)
}

fn surrogate_escapes(s: &str) -> usize {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"\\u[dD][89a-fA-F][0-9a-fA-F]{2}").unwrap())
        .find_iter(s)
        .count()
}

/// Refuse new text mangled on the way: control characters or emoji escape
/// codes the file didn't have (small models escape special characters wrongly).
fn check_text(rel: &str, before: Option<&str>, after: &str) -> Result<(), FileError> {
    let old = before.unwrap_or("");
    let mut bad: Vec<char> = after
        .chars()
        .filter(|c| is_bad_control(*c) && !old.contains(*c))
        .collect();
    bad.sort();
    bad.dedup();
    if !bad.is_empty() {
        let line = after
            .split('\n')
            .position(|l| l.chars().any(|c| bad.contains(&c)))
            .unwrap_or(0)
            + 1;
        let codes: Vec<String> = bad
            .iter()
            .take(3)
            .map(|c| format!("U+{:04X}", *c as u32))
            .collect();
        return err(format!(
            "the new text for {rel} has control characters ({}, first on line {line}) that the file didn't have. \
             Special characters were probably escaped wrongly: write them as themselves (—, ©, emoji), not as escape codes.",
            codes.join(", ")
        ));
    }
    if surrogate_escapes(after) > surrogate_escapes(old) {
        return err(format!(
            "the new text for {rel} has emoji escape codes such as \\ud83d written as text. Write emoji and other \
             special characters as themselves."
        ));
    }
    Ok(())
}

/// Saved keys are shown to models as `••••(NAME)`. A mark where the file
/// already has that key is written back as the key; a model can't add a key
/// the file doesn't have.
fn keep_keys(
    mask: &SecretMask,
    rel: &str,
    before: Option<&str>,
    text: &str,
) -> Result<String, FileError> {
    if !text.contains("••••(") {
        return Ok(text.to_string());
    }
    let old = before.unwrap_or("");
    let mut text = text.to_string();
    for (name, value) in mask.values() {
        let mark = secret_mark(name);
        let n = text.matches(&mark).count();
        if n == 0 {
            continue;
        }
        if n > old.matches(value.as_str()).count() {
            return err(format!(
                "the new text for {rel} has {mark}, a key saved in omx that is hidden from models. A key can stay \
                 where it already is, but can't be added or copied. Leave that part out, or ask the user to put the \
                 key in by hand."
            ));
        }
        text = text.replace(&mark, value);
    }
    Ok(text)
}

fn change(
    mask: &SecretMask,
    real: PathBuf,
    rel: String,
    op: Op,
    before: Option<&str>,
    after: String,
) -> Result<Change, FileError> {
    check_text(&rel, before, &after)?;
    if after.len() > MAX_BYTES {
        return err(format!("the new content is over {MAX_BYTES} bytes."));
    }
    let old = before.unwrap_or("");
    let diff = similar::TextDiff::from_lines(old, &after);
    let (mut added, mut removed) = (0, 0);
    for c in diff.iter_all_changes() {
        match c.tag() {
            similar::ChangeTag::Insert => added += 1,
            similar::ChangeTag::Delete => removed += 1,
            similar::ChangeTag::Equal => {}
        }
    }
    let unified = diff.unified_diff().context_radius(2).to_string();
    let mut shown: Vec<&str> = unified.lines().collect();
    if shown.len() > DIFF_LINES {
        let more = shown.len() - DIFF_LINES;
        shown.truncate(DIFF_LINES);
        let note = format!("… {more} more diff lines");
        return Ok(Change {
            diff: mask.mask_str(&format!("{}\n{note}", shown.join("\n"))),
            ..base(real, rel, op, before, after, added, removed)
        });
    }
    Ok(Change {
        diff: mask.mask_str(&shown.join("\n")),
        ..base(real, rel, op, before, after, added, removed)
    })
}

fn base(
    abs: PathBuf,
    path: String,
    op: Op,
    before: Option<&str>,
    after: String,
    added: usize,
    removed: usize,
) -> Change {
    Change {
        abs,
        path,
        op,
        lines_before: before.map(lines).unwrap_or(0),
        lines_after: lines(&after),
        before_digest: before.map(digest),
        new_text: after,
        added,
        removed,
        diff: String::new(),
    }
}

/// The change for write_file (create, or replace the whole file). Writes nothing.
pub fn prepare_write(
    project: &Path,
    omx_home: &Path,
    mask: &SecretMask,
    path: &str,
    content: &str,
) -> Result<Change, FileError> {
    let (real, rel) = resolve_target(project, path, omx_home)?;
    let before = if real.exists() {
        Some(read_text(&real, &rel)?)
    } else {
        None
    };
    let content = keep_keys(mask, &rel, before.as_deref(), content)?;
    if before.as_deref() == Some(content.as_str()) {
        return err(format!(
            "{rel} already has exactly this content; nothing to change."
        ));
    }
    if let Some(b) = &before {
        let (n_before, n_after) = (lines(b), lines(&content));
        if n_before >= SHRINK_MIN_LINES && n_after * 2 <= n_before {
            return err(format!(
                "{rel} has {n_before} lines and this would leave {n_after}. write_file replaces the whole file, so \
                 the rest would be lost. Use edit_file to change part of the file, or to remove a part on purpose."
            ));
        }
    }
    let op = if before.is_some() {
        Op::Replace
    } else {
        Op::Create
    };
    change(mask, real, rel, op, before.as_deref(), content)
}

/// The change for edit_file: old_text must appear exactly once. Writes nothing.
pub fn prepare_edit(
    project: &Path,
    omx_home: &Path,
    mask: &SecretMask,
    path: &str,
    old_text: &str,
    new_text: &str,
) -> Result<Change, FileError> {
    if old_text.is_empty() {
        return err("old_text is empty; use write_file to create or replace a whole file.");
    }
    if old_text == new_text {
        return err("old_text and new_text are the same; nothing to change.");
    }
    let (real, rel) = resolve_target(project, path, omx_home)?;
    if !real.exists() {
        return err(format!("{rel} doesn't exist; use write_file to create it."));
    }
    let before = read_text(&real, &rel)?;
    // A model copies old_text from output where keys are hidden: find the real text
    let old_text = keep_keys(mask, &rel, Some(&before), old_text)?;
    let new_text = keep_keys(mask, &rel, Some(&old_text), new_text)?;
    let count = before.matches(old_text.as_str()).count();
    if count != 1 {
        let hint = if count == 0 {
            "Read the file again and copy the exact text, including spaces, quotes and special characters."
        } else {
            "Include more surrounding lines so the text is unique."
        };
        return err(format!(
            "old_text was found {count} times in {rel}; it must appear exactly once. {hint}"
        ));
    }
    let after = before.replacen(old_text.as_str(), &new_text, 1);
    change(mask, real, rel, Op::Edit, Some(&before), after)
}

/// Write an approved change atomically. Refuses if the file changed (or
/// appeared) since it was prepared, so an approval never overwrites newer work.
pub fn apply(c: &Change) -> Result<String, FileError> {
    let folder = c.abs.parent().unwrap_or(Path::new("/"));
    let mut existing = folder.to_path_buf();
    while !existing.exists() {
        if !existing.pop() {
            break;
        }
    }
    let link_swapped = existing
        .canonicalize()
        .map(|r| r != existing)
        .unwrap_or(true)
        || c.abs
            .symlink_metadata()
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false);
    if link_swapped {
        return err(format!(
            "{}: a folder or the file was replaced by a link after the approval; nothing was written.",
            c.path
        ));
    }
    let current = if c.abs.exists() {
        Some(read_text(&c.abs, &c.path)?)
    } else {
        None
    };
    if current.as_deref().map(digest) != c.before_digest {
        return err(format!(
            "{} changed while waiting for approval; nothing was written. Read it again.",
            c.path
        ));
    }
    std::fs::create_dir_all(folder).map_err(|e| FileError(format!("{}: {e}", c.path)))?;
    let perms = std::fs::metadata(&c.abs).ok().map(|m| m.permissions());
    let tmp = folder.join(format!(
        ".omx-write-{}-{}",
        std::process::id(),
        c.path.len()
    ));
    let write = || -> std::io::Result<()> {
        std::fs::write(&tmp, c.new_text.as_bytes())?;
        if let Some(p) = &perms {
            std::fs::set_permissions(&tmp, p.clone())?;
        }
        std::fs::File::open(&tmp)?.sync_all()?;
        std::fs::rename(&tmp, &c.abs)
    };
    if let Err(e) = write() {
        let _ = std::fs::remove_file(&tmp);
        return err(format!("{}: {e}", c.path));
    }
    Ok(format!(
        "{} {}: {} → {} lines (+{} −{})",
        c.op.as_str(),
        c.path,
        c.lines_before,
        c.lines_after,
        c.added,
        c.removed
    ))
}

/// A small, dependency-free SHA-256 (only used to notice a file changed).
mod sha2_lite {
    pub fn digest(text: &str) -> String {
        const K: [u32; 64] = [
            0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
            0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
            0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
            0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
            0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
            0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
            0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
            0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
            0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
            0xc67178f2,
        ];
        let mut h: [u32; 8] = [
            0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
            0x5be0cd19,
        ];
        let mut data = text.as_bytes().to_vec();
        let bit_len = (data.len() as u64) * 8;
        data.push(0x80);
        while data.len() % 64 != 56 {
            data.push(0);
        }
        data.extend_from_slice(&bit_len.to_be_bytes());
        for chunk in data.chunks(64) {
            let mut w = [0u32; 64];
            for i in 0..16 {
                w[i] = u32::from_be_bytes([
                    chunk[4 * i],
                    chunk[4 * i + 1],
                    chunk[4 * i + 2],
                    chunk[4 * i + 3],
                ]);
            }
            for i in 16..64 {
                let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
                let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
                w[i] = w[i - 16]
                    .wrapping_add(s0)
                    .wrapping_add(w[i - 7])
                    .wrapping_add(s1);
            }
            let mut v = h;
            for i in 0..64 {
                let s1 = v[4].rotate_right(6) ^ v[4].rotate_right(11) ^ v[4].rotate_right(25);
                let ch = (v[4] & v[5]) ^ (!v[4] & v[6]);
                let t1 = v[7]
                    .wrapping_add(s1)
                    .wrapping_add(ch)
                    .wrapping_add(K[i])
                    .wrapping_add(w[i]);
                let s0 = v[0].rotate_right(2) ^ v[0].rotate_right(13) ^ v[0].rotate_right(22);
                let maj = (v[0] & v[1]) ^ (v[0] & v[2]) ^ (v[1] & v[2]);
                let t2 = s0.wrapping_add(maj);
                v = [
                    t1.wrapping_add(t2),
                    v[0],
                    v[1],
                    v[2],
                    v[3].wrapping_add(t1),
                    v[4],
                    v[5],
                    v[6],
                ];
            }
            for (a, b) in h.iter_mut().zip(v) {
                *a = a.wrapping_add(b);
            }
        }
        h.iter().map(|x| format!("{x:08x}")).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Secrets;

    struct T {
        _dir: tempfile::TempDir,
        root: PathBuf,
        home: PathBuf,
    }

    fn setup() -> T {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("proj");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        let home = dir.path().join(".omx");
        std::fs::create_dir_all(&home).unwrap();
        T {
            root,
            home,
            _dir: dir,
        }
    }

    fn none() -> SecretMask {
        SecretMask::default()
    }

    #[test]
    fn sha256_matches_a_known_value() {
        assert_eq!(
            digest("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            digest(""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn path_scope_refusals() {
        let t = setup();
        let outside = t.root.parent().unwrap().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, t.root.join("sneaky")).unwrap();
        let refuse = |p: &str, why: &str| {
            let e = resolve_target(&t.root, p, &t.home).unwrap_err().0;
            assert!(e.contains(why), "{p}: {e}");
        };
        refuse("", "empty");
        refuse("../x.txt", "outside the project");
        refuse("/etc/passwd", "outside the project");
        refuse(".", "outside the project");
        #[cfg(unix)]
        refuse("sneaky/x.txt", "outside the project");
        refuse(".git/config", "inside .git");
        refuse("sub/../../x", "outside the project");
        std::fs::create_dir_all(t.root.join("src")).unwrap();
        refuse("src", "is a folder");
        let (real, rel) = resolve_target(&t.root, "src/new/a.rs", &t.home).unwrap();
        assert_eq!(rel, "src/new/a.rs");
        assert!(real.ends_with("proj/src/new/a.rs"));
        let abs = t.root.join("b.txt");
        assert_eq!(
            resolve_target(&t.root, abs.to_str().unwrap(), &t.home)
                .unwrap()
                .1,
            "b.txt"
        );
        // omx's home inside a project is never written
        let inner_home = t.root.join("home");
        std::fs::create_dir_all(&inner_home).unwrap();
        assert!(
            resolve_target(&t.root, "home/omx.db", &inner_home)
                .unwrap_err()
                .0
                .contains("omx's own")
        );
    }

    #[test]
    fn write_create_replace_and_apply() {
        let t = setup();
        let c = prepare_write(&t.root, &t.home, &none(), "src/a.txt", "one\ntwo\n").unwrap();
        assert_eq!((c.op, c.lines_after, c.added), (Op::Create, 2, 2));
        assert_eq!(c.describe(), "✎ create src/a.txt (2 lines)");
        apply(&c).unwrap();
        assert_eq!(
            std::fs::read_to_string(t.root.join("src/a.txt")).unwrap(),
            "one\ntwo\n"
        );
        let same = prepare_write(&t.root, &t.home, &none(), "src/a.txt", "one\ntwo\n").unwrap_err();
        assert!(same.0.contains("already has exactly this content"));
        let c = prepare_write(&t.root, &t.home, &none(), "src/a.txt", "one\n2\n").unwrap();
        assert_eq!((c.op, c.added, c.removed), (Op::Replace, 1, 1));
        assert!(c.diff.contains("-two") && c.diff.contains("+2"));
        // the file changed after it was prepared: refused
        std::fs::write(t.root.join("src/a.txt"), "changed\n").unwrap();
        assert!(apply(&c).unwrap_err().0.contains("changed while waiting"));
    }

    #[test]
    fn write_refuses_shrinking_and_mangled_text() {
        let t = setup();
        let long: String = (0..40).map(|i| format!("line {i}\n")).collect();
        std::fs::write(t.root.join("big.txt"), &long).unwrap();
        let e = prepare_write(&t.root, &t.home, &none(), "big.txt", "line 0\n").unwrap_err();
        assert!(e.0.contains("has 40 lines and this would leave 1"));
        let e = prepare_write(&t.root, &t.home, &none(), "c.txt", "a\u{1}b").unwrap_err();
        assert!(e.0.contains("U+0001"));
        let e =
            prepare_write(&t.root, &t.home, &none(), "d.txt", "smile \\ud83d\\ude00").unwrap_err();
        assert!(e.0.contains("emoji escape codes"));
        std::fs::write(t.root.join("bin.dat"), [0u8, 1, 2]).unwrap();
        assert!(
            prepare_write(&t.root, &t.home, &none(), "bin.dat", "x")
                .unwrap_err()
                .0
                .contains("binary")
        );
    }

    #[test]
    fn edit_needs_exactly_one_match() {
        let t = setup();
        std::fs::write(t.root.join("a.py"), "x = 1\ny = 1\n").unwrap();
        let e = prepare_edit(&t.root, &t.home, &none(), "a.py", "= 1", "= 2").unwrap_err();
        assert!(e.0.contains("found 2 times"));
        let e = prepare_edit(&t.root, &t.home, &none(), "a.py", "z = 1", "z = 2").unwrap_err();
        assert!(e.0.contains("found 0 times"));
        assert!(
            prepare_edit(&t.root, &t.home, &none(), "nope.py", "a", "b")
                .unwrap_err()
                .0
                .contains("doesn't exist")
        );
        assert!(
            prepare_edit(&t.root, &t.home, &none(), "a.py", "", "b")
                .unwrap_err()
                .0
                .contains("old_text is empty")
        );
        let c = prepare_edit(&t.root, &t.home, &none(), "a.py", "y = 1", "y = 2").unwrap();
        assert_eq!(c.describe(), "✎ edit a.py (+1 −1)");
        apply(&c).unwrap();
        assert_eq!(
            std::fs::read_to_string(t.root.join("a.py")).unwrap(),
            "x = 1\ny = 2\n"
        );
    }

    #[test]
    fn keys_stay_where_they_are_but_cant_be_added() {
        let t = setup();
        let key = "sk-ant-api03-REALSECRETVALUE1234567890";
        let mask = SecretMask::new(
            &Secrets::parse(&format!("ANTHROPIC_API_KEY={key}\n")),
            Vec::new(),
        );
        std::fs::write(t.root.join(".env"), format!("KEY={key}\nDEBUG=1\n")).unwrap();
        // the model saw the file with the key hidden and edits next to it
        let c = prepare_edit(
            &t.root,
            &t.home,
            &mask,
            ".env",
            "KEY=••••(ANTHROPIC_API_KEY)\nDEBUG=1",
            "KEY=••••(ANTHROPIC_API_KEY)\nDEBUG=0",
        )
        .unwrap();
        assert!(!c.diff.contains(key));
        apply(&c).unwrap();
        assert_eq!(
            std::fs::read_to_string(t.root.join(".env")).unwrap(),
            format!("KEY={key}\nDEBUG=0\n")
        );
        let e = prepare_write(
            &t.root,
            &t.home,
            &mask,
            "leak.txt",
            "••••(ANTHROPIC_API_KEY)",
        )
        .unwrap_err();
        assert!(e.0.contains("can't be added or copied"));
    }
}
