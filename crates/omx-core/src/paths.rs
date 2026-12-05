//! Where omx keeps its files (ports `core/paths.py`).
//!
//! Everything lives in `~/.omx` (or `$OMX_HOME`), apart from per-project
//! overrides in `<project>/.omx/config.toml`.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

/// `$OMX_HOME`, or `~/.omx`.
pub fn home() -> PathBuf {
    if let Some(dir) = std::env::var_os("OMX_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(dir);
    }
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".omx")
}

/// The files under one omx home. Tests build one on a temporary folder.
#[derive(Debug, Clone)]
pub struct Paths {
    pub home: PathBuf,
}

impl Paths {
    pub fn new(home: impl Into<PathBuf>) -> Self {
        Paths { home: home.into() }
    }

    pub fn default_home() -> Self {
        Paths::new(home())
    }

    pub fn db(&self) -> PathBuf {
        self.home.join("omx.db")
    }

    pub fn config(&self) -> PathBuf {
        self.home.join("config.toml")
    }

    pub fn secrets(&self) -> PathBuf {
        self.home.join("secrets.env")
    }
}

/// `<project>/.omx/config.toml`.
pub fn project_config(project_dir: &Path) -> PathBuf {
    project_dir.join(".omx").join("config.toml")
}

/// Write a file only the owner can read (keys, tokens). Created with mode 600
/// from the start and swapped in atomically, so it is never briefly readable
/// or half-written.
pub fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp = dir.join(format!(".{name}.{}.tmp", std::process::id()));
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let result = (|| {
        let mut f = opts.open(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Write a file atomically (tmp + rename) with default permissions.
pub fn write_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp = dir.join(format!(".{name}.{}.tmp", std::process::id()));
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)
}

/// `~` or `~/x` → the home folder; anything else unchanged.
pub fn expand_tilde(path: &str) -> PathBuf {
    match path.strip_prefix('~') {
        Some("") => dirs::home_dir().unwrap_or_default(),
        Some(rest) if rest.starts_with('/') => {
            dirs::home_dir().unwrap_or_default().join(&rest[1..])
        }
        _ => PathBuf::from(path),
    }
}

/// Optimux's home: `$OPTIMUX_HOME` or `~/.optimux` (read by `omx import` only).
pub fn optimux_home() -> PathBuf {
    match std::env::var("OPTIMUX_HOME") {
        Ok(h) if !h.is_empty() => expand_tilde(&h),
        _ => dirs::home_dir().unwrap_or_default().join(".optimux"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn private_files_are_mode_600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a").join("secrets.env");
        write_private(&p, "X_API_KEY=1\n").unwrap();
        let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "X_API_KEY=1\n");
        // replacing keeps it private and leaves no temp file behind
        write_private(&p, "X_API_KEY=2\n").unwrap();
        assert_eq!(std::fs::read_dir(p.parent().unwrap()).unwrap().count(), 1);
    }
}
