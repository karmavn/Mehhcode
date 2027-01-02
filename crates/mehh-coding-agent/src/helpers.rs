use std::path::{Path, PathBuf};

/// Resolve the installed Git executable without searching the project or relative PATH entries.
pub fn trusted_git(cwd: &Path) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    resolve_git(cwd, std::env::split_paths(&path))
}

fn resolve_git(cwd: &Path, dirs: impl Iterator<Item = PathBuf>) -> Option<PathBuf> {
    let project = cwd.canonicalize().ok()?;
    let name = if cfg!(windows) { "git.exe" } else { "git" };
    dirs.filter(|dir| dir.is_absolute()).find_map(|dir| {
        let path = dir.join(name).canonicalize().ok()?;
        if !path.is_file() || path.starts_with(&project) {
            return None;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if path.metadata().ok()?.permissions().mode() & 0o111 == 0 {
                return None;
            }
        }
        Some(path)
    })
}

#[test]
fn ignores_relative_and_project_git_paths() {
    let dir = crate::TempTestDir::new("git_lookup");
    let path = dir.path().join(if cfg!(windows) { "git.exe" } else { "git" });
    std::fs::write(&path, b"").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    assert!(resolve_git(dir.path(), [PathBuf::from("."), dir.path().to_owned()].into_iter()).is_none());
}
