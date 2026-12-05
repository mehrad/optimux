//! Which project omx is working in: the git top-level folder, or the
//! current folder. Every repo is a project; no workspace root is needed.

use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Project {
    /// The folder.
    pub root: PathBuf,
    /// The key that memory, sessions and usage are stored under: the
    /// folder's absolute path, so two repos with the same name never mix.
    pub key: String,
    /// The folder's name, for people.
    pub name: String,
    pub is_git: bool,
}

impl Project {
    pub fn detect(cwd: &Path) -> Project {
        let cwd = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
        let git_root = cwd
            .ancestors()
            .find(|d| d.join(".git").exists())
            .map(Path::to_path_buf);
        let is_git = git_root.is_some();
        Self::at(git_root.unwrap_or(cwd), is_git)
    }

    pub fn at(root: PathBuf, is_git: bool) -> Project {
        let name = root
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| root.display().to_string());
        Project {
            key: root.display().to_string(),
            name,
            root,
            is_git,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_top_level_or_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("alpha");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join("src/deep")).unwrap();
        let p = Project::detect(&repo.join("src/deep"));
        assert_eq!(p.name, "alpha");
        assert!(p.is_git);
        assert_eq!(p.root, repo.canonicalize().unwrap());
        assert_eq!(p.key, p.root.display().to_string());

        let plain = dir.path().join("notes");
        std::fs::create_dir_all(&plain).unwrap();
        let p = Project::detect(&plain);
        assert!(!p.is_git);
        assert_eq!(p.name, "notes");
    }
}
