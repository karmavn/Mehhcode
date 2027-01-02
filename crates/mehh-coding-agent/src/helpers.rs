use std::path::{Path, PathBuf};

/// Resolve the installed Git executable without searching the project or relative PATH entries.
pub fn trusted_git(cwd: &Path) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    resolve_git(cwd, std::env::split_paths(&path))
}

fn enclosing_git_root(project: &Path) -> &Path {
    project
        .ancestors()
        .find(|dir| dir.join(".git").exists())
        .unwrap_or(project)
}

fn resolve_git(cwd: &Path, dirs: impl Iterator<Item = PathBuf>) -> Option<PathBuf> {
    let project = cwd.canonicalize().ok()?;
    let repo_root = enclosing_git_root(&project);
    let name = if cfg!(windows) { "git.exe" } else { "git" };
    dirs.filter(|dir| dir.is_absolute()).find_map(|dir| {
        let path = dir.join(name).canonicalize().ok()?;
        if !path.is_file() || path.starts_with(repo_root) {
            return None;
        }
        #[cfg(unix)]
        if !mehh_sandbox::is_executable_by_current_user(&path) {
            return None;
        }
        Some(path)
    })
}

#[test]
fn ignores_relative_and_project_git_paths() {
    let dir = crate::TempTestDir::new("git_lookup");
    let exe_name = if cfg!(windows) { "git.exe" } else { "git" };
    let path = dir.path().join(exe_name);
    std::fs::write(&path, b"").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    assert!(resolve_git(dir.path(), [PathBuf::from("."), dir.path().to_owned()].into_iter()).is_none());

    // Subdirectory invocation must still reject executables inside the enclosing git repo.
    let sub = dir.path().join("sub");
    let bin = dir.path().join("bin");
    std::fs::create_dir_all(dir.path().join(".git")).unwrap();
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::create_dir_all(&bin).unwrap();
    let repo_git = bin.join(exe_name);
    std::fs::write(&repo_git, b"").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&repo_git, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    assert!(resolve_git(&sub, [bin.clone()].into_iter()).is_none());

    // Symlink outside repo pointing into repo must also be rejected.
    #[cfg(unix)]
    {
        let ext = crate::TempTestDir::new("git_lookup_ext");
        use std::os::unix::fs::PermissionsExt;
        let ext_link = ext.path().join("git");
        if std::os::unix::fs::symlink(&repo_git, &ext_link).is_ok() {
            assert!(resolve_git(&sub, [ext.path().to_owned()].into_iter()).is_none());
        }
        // Non-executable owner-only file must be skipped in favor of a later valid entry.
        let bad_dir = ext.path().join("bad");
        let good_dir = ext.path().join("good");
        std::fs::create_dir_all(&bad_dir).unwrap();
        std::fs::create_dir_all(&good_dir).unwrap();
        let bad_git = bad_dir.join("git");
        let good_git = good_dir.join("git");
        std::fs::write(&bad_git, b"").unwrap();
        std::fs::write(&good_git, b"").unwrap();
        std::fs::set_permissions(&bad_git, std::fs::Permissions::from_mode(0o601)).unwrap();
        std::fs::set_permissions(&good_git, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            resolve_git(&sub, [bad_dir, good_dir].into_iter()),
            Some(good_git.canonicalize().unwrap())
        );
    }
}
