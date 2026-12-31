use std::path::{Component, Path, PathBuf};

/// Boundary policy shared by every tool. `Unrestricted` preserves the
/// documented behavior (absolute paths and `..` are allowed);
/// `WorkspaceOnly` fails closed for anything that resolves outside the roots.
#[derive(Debug, Clone, Default)]
pub enum PathPolicy {
    #[default]
    Unrestricted,
    WorkspaceOnly(Vec<PathBuf>),
}

fn canonicalize_lossy_checked(path: &Path) -> Result<(PathBuf, bool), String> {
    let anchored = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .map_err(|e| {
                format!(
                    "Failed to determine current directory for {}: {e}",
                    path.display()
                )
            })?
    };

    if !anchored
        .components()
        .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        if let Ok(canon) = anchored.canonicalize() {
            return Ok((canon, false));
        }

        // Fast path for non-existent paths without `.` / `..`: rebuild normalized components
        // (stripping trailing `/` and non-leading `.`) before calling `symlink_metadata` so OS
        // `lstat`/`GetFileAttributesExW` never dereferences a dangling symlink at a missing boundary.
        let clean: PathBuf = anchored.components().collect();
        let mut cur = clean.as_path();
        let mut missing_tail: Vec<&std::ffi::OsStr> = Vec::new();
        let mut hit_existing = false;
        loop {
            match std::fs::symlink_metadata(cur) {
                Ok(_) => {
                    hit_existing = true;
                    break;
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    let Some(name) = cur.file_name() else {
                        break;
                    };
                    let Some(parent) = cur.parent() else {
                        break;
                    };
                    missing_tail.push(name);
                    cur = parent;
                }
                Err(_) => break,
            }
        }
        if hit_existing && !missing_tail.is_empty() {
            if let Ok(mut canon_base) = cur.canonicalize() {
                for seg in missing_tail.into_iter().rev() {
                    canon_base.push(seg);
                }
                return Ok((canon_base, false));
            }
        }
    }

    mehh_ai::resolve_path_components(&anchored, false, false)
}

/// Resolve an existing or not-yet-created path to an absolute form. Relative
/// paths are anchored to `current_dir()`, and each existing prefix is
/// canonicalized left-to-right before any subsequent `..` is folded.
pub fn canonicalize_lossy(path: &Path) -> PathBuf {
    canonicalize_lossy_checked(path)
        .map(|(resolved, _)| resolved)
        .unwrap_or_else(|_| path.to_path_buf())
}

/// Normalize a path for equality/prefix comparison: strip Windows verbatim
/// prefixes (`\\?\UNC\` -> `\\`, `\\?\` -> ``) and fold case on Windows/macOS.
pub fn normalize_path_for_comparison(path: &Path) -> PathBuf {
    let Some(raw) = path.to_str() else {
        return path.to_path_buf();
    };
    let stripped = mehh_ai::strip_windows_verbatim_prefix(raw);

    // macOS APFS is case-insensitive by default, like Windows NTFS.
    if cfg!(any(windows, target_os = "macos")) {
        PathBuf::from(stripped.to_lowercase())
    } else {
        PathBuf::from(stripped.as_ref())
    }
}

pub(crate) fn relative_components_if_within(path: &Path, cwd: &Path) -> Option<String> {
    let path_raw = path.to_str()?;
    let _cwd_raw = cwd.to_str()?;
    let stripped_path_str = mehh_ai::strip_windows_verbatim_prefix(path_raw);
    let norm_path = normalize_path_for_comparison(Path::new(stripped_path_str.as_ref()));
    let norm_cwd = normalize_path_for_comparison(cwd);

    let stripped_comps: Vec<Component<'_>> = Path::new(stripped_path_str.as_ref())
        .components()
        .filter(|c| !matches!(c, Component::CurDir))
        .collect();
    let norm_path_comps: Vec<Component<'_>> = norm_path
        .components()
        .filter(|c| !matches!(c, Component::CurDir))
        .collect();
    let norm_cwd_comps: Vec<Component<'_>> = norm_cwd
        .components()
        .filter(|c| !matches!(c, Component::CurDir))
        .collect();

    if norm_cwd_comps.is_empty()
        || stripped_comps.len() != norm_path_comps.len()
        || norm_path_comps.len() < norm_cwd_comps.len()
        || norm_path_comps[..norm_cwd_comps.len()] != norm_cwd_comps[..]
    {
        return None;
    }

    let tail = &stripped_comps[norm_cwd_comps.len()..];
    if tail.is_empty() {
        return Some(".".to_string());
    }
    if tail.iter().any(|c| !matches!(c, Component::Normal(_))) {
        return None;
    }
    let parts: Vec<String> = tail
        .iter()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    Some(parts.join("/"))
}

/// Strips a `/`-separated directory prefix from a `/`-separated relative index
/// path, matching case-insensitively on Windows/macOS so tail casing preserved
/// by `relative_components_if_within` never drops indexed entries.
pub(crate) fn strip_rel_dir_prefix<'a>(rel_path: &'a str, prefix: &str) -> Option<&'a str> {
    let prefix = prefix.trim_end_matches('/');
    if prefix.is_empty() {
        return Some(rel_path);
    }
    let mut rest = rel_path;
    for seg in prefix.split('/') {
        let (head, tail) = rest.split_once('/')?;
        let matched = if cfg!(any(windows, target_os = "macos")) {
            head == seg
                || if head.is_ascii() && seg.is_ascii() {
                    head.eq_ignore_ascii_case(seg)
                } else {
                    head.to_lowercase() == seg.to_lowercase()
                }
        } else {
            head == seg
        };
        if !matched {
            return None;
        }
        rest = tail;
    }
    Some(rest)
}

/// Formats `path` relative to `cwd` (forward slashes, case-preserving on the
/// path's tail, case-insensitive prefix matching on Windows/macOS, and stripping
/// Windows verbatim prefixes). Falls back to `/`-normalized `path` outside `cwd`.
pub fn display_relative_path(path: &Path, cwd: &Path) -> String {
    if let Some(rel) = relative_components_if_within(path, cwd) {
        return rel;
    }
    if path.is_absolute() {
        let canon_path = if std::fs::symlink_metadata(path)
            .map(|m| !m.file_type().is_symlink())
            .unwrap_or(true)
        {
            match (path.parent(), path.file_name()) {
                (Some(parent), Some(name)) if !parent.as_os_str().is_empty() => {
                    canonicalize_lossy(parent).join(name)
                }
                _ => canonicalize_lossy(path),
            }
        } else {
            canonicalize_lossy(path)
        };
        if let Some(rel) = relative_components_if_within(&canon_path, &canonicalize_lossy(cwd)) {
            return rel;
        }
    }
    match path.to_str() {
        Some(raw) => mehh_ai::strip_windows_verbatim_prefix(raw).replace('\\', "/"),
        None => path.to_string_lossy().replace('\\', "/"),
    }
}

pub(crate) fn is_protected_credential_name(name: &str) -> bool {
    // Strip NTFS Alternate Data Streams (`auth.json::$DATA`) before comparing.
    let base = name.split_once(':').map_or(name, |(head, _)| head);
    let cleaned = base.trim_end_matches(['.', ' ']);
    if mehh_sandbox::is_public_env_template_name(cleaned) {
        return false;
    }
    cleaned.eq_ignore_ascii_case(".mehh")
        || cleaned.eq_ignore_ascii_case(".ssh")
        || cleaned.eq_ignore_ascii_case(".env")
        || cleaned
            .as_bytes()
            .get(..5)
            .is_some_and(|p| p.eq_ignore_ascii_case(b".env."))
        || cleaned.eq_ignore_ascii_case("auth.json")
        || cleaned.eq_ignore_ascii_case("mcp-auth.json")
        || cleaned.eq_ignore_ascii_case("trust.json")
}

pub(crate) fn path_targets_protected_credential(cwd: &Path, resolved: &Path) -> bool {
    let resolved_abs = if resolved.is_absolute() {
        resolved.to_path_buf()
    } else {
        cwd.join(resolved)
    };
    let (canon_cwd_raw, _) = match canonicalize_lossy_checked(cwd) {
        Ok(v) => v,
        Err(_) => return false,
    };
    let (canon_target_raw, _) = match canonicalize_lossy_checked(&resolved_abs) {
        Ok(v) => v,
        Err(_) => return false,
    };
    let canon_cwd = normalize_path_for_comparison(&canon_cwd_raw);
    let canon_target = normalize_path_for_comparison(&canon_target_raw);
    let cwd_comps: Vec<Component<'_>> = canon_cwd
        .components()
        .filter(|c| !matches!(c, Component::CurDir))
        .collect();
    let target_comps: Vec<Component<'_>> = canon_target
        .components()
        .filter(|c| !matches!(c, Component::CurDir))
        .collect();
    let common_len = cwd_comps
        .iter()
        .zip(target_comps.iter())
        .take_while(|(a, b)| a == b)
        .count();
    target_comps[common_len..].iter().any(|c| {
        matches!(
            c,
            Component::Normal(s) if s.to_str().is_some_and(is_protected_credential_name)
        )
    })
}

impl PathPolicy {
    pub fn validate(&self, candidate: &Path) -> Result<(), String> {
        let roots = match self {
            PathPolicy::Unrestricted => return Ok(()),
            PathPolicy::WorkspaceOnly(roots) if roots.is_empty() => {
                return Err("WorkspaceOnly policy has no allowed roots".to_string());
            }
            PathPolicy::WorkspaceOnly(roots) => roots,
        };

        let (resolved_raw, escaped) = canonicalize_lossy_checked(candidate)?;
        if escaped {
            return Err(format!(
                "Path {} is outside the allowed workspace",
                candidate.display()
            ));
        }
        let resolved = normalize_path_for_comparison(&resolved_raw);
        if resolved.as_os_str().is_empty() {
            return Err(format!(
                "Path {} is outside the allowed workspace",
                candidate.display()
            ));
        }
        let allowed = roots.iter().any(|root| {
            if root.as_os_str().is_empty() {
                return false;
            }
            let Ok((root_raw, root_escaped)) = canonicalize_lossy_checked(root) else {
                return false;
            };
            if root_escaped {
                return false;
            }
            let normalized_root = normalize_path_for_comparison(&root_raw);
            if normalized_root.as_os_str().is_empty() {
                return false;
            }
            resolved.starts_with(&normalized_root)
        });
        if allowed {
            Ok(())
        } else {
            Err(format!(
                "Path {} is outside the allowed workspace",
                candidate.display()
            ))
        }
    }
}

/// Resolve `raw` against `cwd` and enforce `policy` in one place.
pub fn resolve_path(cwd: &Path, policy: &PathPolicy, raw: &str) -> Result<PathBuf, String> {
    let path = Path::new(raw);
    let candidate = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    // Do not rewrite the path for the caller: lexical `..` folding changes
    // meaning when a symlink is involved. Normalization is only for policy
    // validation; Unrestricted passes the original joined path through.
    policy.validate(&candidate)?;
    Ok(candidate)
}

/// Computes the effective write `PathPolicy` combining a static `PathPolicy` with
/// live `SharedSandboxConfig` (`ReadOnly` blocks writes, `WorkspaceWrite` adds
/// `extra_writable_roots` and constrains `Unrestricted` to `cwd + extra_writable_roots`).
pub fn effective_write_path_policy(
    cwd: &Path,
    static_policy: &PathPolicy,
    sandbox_config: Option<&crate::SharedSandboxConfig>,
) -> Result<PathPolicy, String> {
    let Some(sb) = sandbox_config else {
        return Ok(static_policy.clone());
    };
    let cfg = mehh_ai::read_recover(sb);
    match cfg.policy {
        mehh_sandbox::SandboxPolicy::ReadOnly => {
            Err("Blocked by sandbox policy: workspace is read-only".to_string())
        }
        mehh_sandbox::SandboxPolicy::DangerFullAccess => Ok(static_policy.clone()),
        mehh_sandbox::SandboxPolicy::WorkspaceWrite => {
            let mut roots = match static_policy {
                PathPolicy::WorkspaceOnly(existing) if existing.is_empty() => {
                    return Ok(PathPolicy::WorkspaceOnly(Vec::new()));
                }
                PathPolicy::WorkspaceOnly(existing) => existing.clone(),
                PathPolicy::Unrestricted => vec![cwd.to_path_buf()],
            };
            append_anchored_extra_roots(cwd, &mut roots, &cfg.extra_writable_roots);
            Ok(PathPolicy::WorkspaceOnly(roots))
        }
    }
}

/// Computes the effective read `PathPolicy` combining a static `PathPolicy` with
/// live `SharedSandboxConfig`. Under `WorkspaceWrite`, non-empty `WorkspaceOnly`
/// policies also allow reading `extra_writable_roots` anchored to `cwd`; `Unrestricted`
/// and `ReadOnly` leave `static_policy` intact.
pub fn effective_read_path_policy(
    cwd: &Path,
    static_policy: &PathPolicy,
    sandbox_config: Option<&crate::SharedSandboxConfig>,
) -> PathPolicy {
    let Some(sb) = sandbox_config else {
        return static_policy.clone();
    };
    let cfg = mehh_ai::read_recover(sb);
    if cfg.policy != mehh_sandbox::SandboxPolicy::WorkspaceWrite {
        return static_policy.clone();
    }
    let PathPolicy::WorkspaceOnly(existing) = static_policy else {
        return static_policy.clone();
    };
    if existing.is_empty() {
        return PathPolicy::WorkspaceOnly(Vec::new());
    }
    let mut roots = existing.clone();
    append_anchored_extra_roots(cwd, &mut roots, &cfg.extra_writable_roots);
    PathPolicy::WorkspaceOnly(roots)
}

/// Resolves `raw_path` using the tool's effective read-path policy (anchoring
/// runtime `sandbox_config` `extra_writable_roots` to `cwd`).
pub(crate) fn resolve_read_path(
    cwd: &Path,
    path_policy: &PathPolicy,
    sandbox_config: Option<&crate::SharedSandboxConfig>,
    raw_path: &str,
) -> Result<PathBuf, String> {
    let policy = effective_read_path_policy(cwd, path_policy, sandbox_config);
    resolve_path(cwd, &policy, raw_path)
}

fn append_anchored_extra_roots(cwd: &Path, roots: &mut Vec<PathBuf>, extras: &[PathBuf]) {
    for extra in extras {
        if extra.as_os_str().is_empty() {
            continue;
        }
        let anchored = if extra.is_absolute() {
            extra.clone()
        } else {
            cwd.join(extra)
        };
        if !roots.contains(&anchored) {
            roots.push(anchored);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unrestricted_allows_absolute_and_parent_paths() {
        let cwd = Path::new("/work/project");
        let policy = PathPolicy::Unrestricted;
        assert_eq!(resolve_path(cwd, &policy, "src/lib.rs").unwrap(), cwd.join("src/lib.rs"));
        assert_eq!(resolve_path(cwd, &policy, "../other").unwrap(), cwd.join("../other"));
    }

    #[test]
    fn workspace_only_rejects_escape_and_empty_roots_fail_closed() {
        let dir = crate::TempTestDir::new("policy_root");
        let root = dir.path().to_path_buf();
        let policy = PathPolicy::WorkspaceOnly(vec![root.clone()]);
        assert!(resolve_path(&root, &policy, "inside.txt").is_ok());
        assert!(resolve_path(&root, &policy, "../outside.txt").is_err());

        let empty = PathPolicy::WorkspaceOnly(Vec::new());
        assert!(resolve_path(&root, &empty, "inside.txt").is_err());
    }

    #[test]
    fn workspace_only_rejects_parent_traversal_through_symlink() {
        let ws = crate::TempTestDir::new("policy_symlink_ws");
        let outside = crate::TempTestDir::new("policy_symlink_outside");
        let outside_sub = outside.path().join("sub");
        std::fs::create_dir_all(&outside_sub).unwrap();
        let link = ws.path().join("symlink");

        #[cfg(unix)]
        let link_res = std::os::unix::fs::symlink(&outside_sub, &link);
        #[cfg(windows)]
        let link_res = std::os::windows::fs::symlink_dir(&outside_sub, &link);
        #[cfg(not(any(unix, windows)))]
        let link_res: std::io::Result<()> = Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "unsupported",
        ));

        if let Err(e) = link_res {
            eprintln!("skipping symlink traversal test: {e}");
            return;
        }

        let policy = PathPolicy::WorkspaceOnly(vec![ws.path().to_path_buf()]);
        let err = resolve_path(ws.path(), &policy, "symlink/../new.txt").unwrap_err();
        assert!(
            err.contains("outside the allowed workspace"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn workspace_only_handles_relative_cwd_dot() {
        let cwd_abs = std::env::current_dir().unwrap();
        let policy_dot = PathPolicy::WorkspaceOnly(vec![PathBuf::from(".")]);
        assert!(resolve_path(Path::new("."), &policy_dot, "inside.txt").is_ok());
        assert!(resolve_path(Path::new("."), &policy_dot, "../outside.txt").is_err());

        let policy_abs = PathPolicy::WorkspaceOnly(vec![cwd_abs]);
        assert!(resolve_path(Path::new("."), &policy_abs, "inside.txt").is_ok());
    }

    #[test]
    fn workspace_only_rejects_parent_dir_above_root() {
        #[cfg(unix)]
        {
            let policy = PathPolicy::WorkspaceOnly(vec![PathBuf::from("/")]);
            assert!(policy.validate(Path::new("/../outside.txt")).is_err());
        }
        #[cfg(windows)]
        {
            let sys_drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".to_string());
            let root = PathBuf::from(format!(r"{sys_drive}\"));
            let policy = PathPolicy::WorkspaceOnly(vec![root.clone()]);
            assert!(policy.validate(&root.join(r"..\outside.txt")).is_err());
        }
    }

    #[test]
    fn workspace_only_matches_case_insensitively_on_windows_and_macos() {
        let dir = crate::TempTestDir::new("policy_case");
        let sub = dir.path().join("CamelCaseDir");
        std::fs::create_dir_all(&sub).unwrap();

        let swapped_root = PathBuf::from(
            dir.path()
                .to_string_lossy()
                .chars()
                .map(|c| {
                    if c.is_ascii_lowercase() {
                        c.to_ascii_uppercase()
                    } else if c.is_ascii_uppercase() {
                        c.to_ascii_lowercase()
                    } else {
                        c
                    }
                })
                .collect::<String>(),
        );
        let policy = PathPolicy::WorkspaceOnly(vec![swapped_root]);
        let candidate = sub.join("NewFile.txt");

        if cfg!(any(windows, target_os = "macos")) {
            assert!(
                policy.validate(&candidate).is_ok(),
                "expected case-insensitive match on Windows/macOS"
            );
        }

        assert_eq!(
            normalize_path_for_comparison(Path::new(r"\\?\UNC\Server\Share\File.txt")),
            if cfg!(any(windows, target_os = "macos")) {
                PathBuf::from(r"\\server\share\file.txt")
            } else {
                PathBuf::from(r"\\Server\Share\File.txt")
            }
        );
        assert_eq!(
            normalize_path_for_comparison(Path::new(r"\\?\C:\Work\File.txt")),
            if cfg!(any(windows, target_os = "macos")) {
                PathBuf::from(r"c:\work\file.txt")
            } else {
                PathBuf::from(r"C:\Work\File.txt")
            }
        );
    }

    #[test]
    fn workspace_only_rejects_empty_root_path() {
        let dir = crate::TempTestDir::new("policy_empty_root");
        let policy = PathPolicy::WorkspaceOnly(vec![PathBuf::from("")]);
        assert!(
            policy.validate(&dir.path().join("file.txt")).is_err(),
            "empty root must never match arbitrary paths"
        );
    }

    #[test]
    fn b9_index_prefix() {
        #[cfg(windows)]
        let (root, mixed, sibling) = (r"C:\repo", r"\\?\C:\Repo\Src", r"C:\repo2");
        #[cfg(not(windows))]
        let (root, mixed, sibling) = ("/repo", "/Repo/Src", "/repo2");
        let prefix = |p| relative_components_if_within(Path::new(p), Path::new(root));
        assert_eq!(prefix(root).as_deref(), Some("."));
        assert_eq!(prefix(mixed).as_deref(), if cfg!(any(windows, target_os = "macos")) { Some("Src") } else { None });
        assert!(prefix(sibling).is_none());
    }

    #[test]
    fn display_relative_path_handles_case_mismatch_verbatim_prefix_and_outside_paths() {
        let dir = crate::TempTestDir::new("rel_display_case");
        let sub_dir = dir.path().join("CamelCaseDir");
        std::fs::create_dir_all(&sub_dir).unwrap();
        let file = sub_dir.join("NewFile.txt");
        std::fs::write(&file, "x").unwrap();

        #[cfg(windows)]
        {
            assert_eq!(
                display_relative_path(
                    Path::new(r"\\?\C:\Work\Repo\src\Foo.rs"),
                    Path::new(r"c:\work\repo"),
                ),
                "src/Foo.rs"
            );
            assert_eq!(
                display_relative_path(Path::new(r"\\?\C:\Work\Repo"), Path::new(r"c:\work\repo")),
                "."
            );
        }

        if cfg!(any(windows, target_os = "macos")) {
            let swapped_root = PathBuf::from(
                dir.path()
                    .to_string_lossy()
                    .chars()
                    .map(|c| {
                        if c.is_ascii_lowercase() {
                            c.to_ascii_uppercase()
                        } else if c.is_ascii_uppercase() {
                            c.to_ascii_lowercase()
                        } else {
                            c
                        }
                    })
                    .collect::<String>(),
            );
            assert_eq!(
                display_relative_path(&file, &swapped_root),
                "CamelCaseDir/NewFile.txt"
            );
        }

        let outside = PathBuf::from(if cfg!(windows) {
            r"D:\Outside\other.rs"
        } else {
            "/outside/other.rs"
        });
        assert_eq!(
            display_relative_path(&outside, dir.path()),
            if cfg!(windows) {
                "D:/Outside/other.rs"
            } else {
                "/outside/other.rs"
            }
        );
    }

    #[test]
    fn workspace_only_rejects_dangling_symlink_and_intermediate_dangling_chain() {
        let ws = crate::TempTestDir::new("policy_dangling_sym");
        let outside = crate::TempTestDir::new("policy_dangling_out");
        let missing_file = outside.path().join("missing_target.txt");
        let missing_dir = outside.path().join("missing_dir");
        let link_file = ws.path().join("escape.txt");
        let link_dir = ws.path().join("escape_dir");

        #[cfg(unix)]
        let (r1, r2) = (
            std::os::unix::fs::symlink(&missing_file, &link_file),
            std::os::unix::fs::symlink(&missing_dir, &link_dir),
        );
        #[cfg(windows)]
        let (r1, r2) = (
            std::os::windows::fs::symlink_file(&missing_file, &link_file),
            std::os::windows::fs::symlink_dir(&missing_dir, &link_dir),
        );
        #[cfg(not(any(unix, windows)))]
        let (r1, r2): (std::io::Result<()>, std::io::Result<()>) = (
            Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "u")),
            Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "u")),
        );

        if r1.is_err() || r2.is_err() {
            eprintln!("skipping dangling symlink test on restricted environment");
            return;
        }

        let policy = PathPolicy::WorkspaceOnly(vec![ws.path().to_path_buf()]);
        for candidate in [
            "escape.txt",
            "escape.txt/",
            "escape_dir/",
            "escape_dir/.",
            "escape_dir/./new.txt",
            "./escape_dir/",
            "escape_dir/sub/new.txt",
        ] {
            let err = resolve_path(ws.path(), &policy, candidate).unwrap_err();
            assert!(
                err.contains("outside the allowed workspace"),
                "{candidate}: got {err}"
            );
        }
    }

    #[test]
    fn protected_credential_names_trim_trailing_dots_and_spaces_but_allow_backups() {
        assert!(is_protected_credential_name(".env."));
        assert!(is_protected_credential_name(".env "));
        assert!(is_protected_credential_name(".mehh."));
        assert!(is_protected_credential_name("trust.json. "));
        assert!(is_protected_credential_name(".env.prod."));
        assert!(!is_protected_credential_name("trust.json.bak"));
        // NTFS Alternate Data Streams must not bypass the protected-name check.
        assert!(is_protected_credential_name("auth.json::$DATA"));
        assert!(is_protected_credential_name(".env:stream"));
        assert!(is_protected_credential_name("trust.json:hidden"));
    }

    #[test]
    fn path_targets_protected_credential_anchors_relative_resolved_to_cwd() {
        let base = crate::TempTestDir::new("cred_relative_anchor");
        let ws = base.path().join("ws");
        let env_dir = base.path().join(".env");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&env_dir).unwrap();
        let link = ws.join("link");
        #[cfg(unix)]
        let link_res = std::os::unix::fs::symlink(&env_dir, &link);
        #[cfg(windows)]
        let link_res = std::os::windows::fs::symlink_dir(&env_dir, &link);
        #[cfg(not(any(unix, windows)))]
        let link_res: std::io::Result<()> = Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "unsupported",
        ));
        if link_res.is_err() {
            eprintln!("skipping relative-anchor symlink test on restricted environment");
            return;
        }
        // Relative `resolved` must anchor to `cwd` (where `link` lives), not
        // process current_dir: resolving `link` through cwd reaches the
        // protected `.env` dir outside the workspace root.
        assert!(path_targets_protected_credential(&ws, Path::new("link")));
        assert!(!path_targets_protected_credential(&ws, Path::new("file.txt")));
    }

    #[test]
    fn path_targets_protected_credential_resists_dotdot_traversal_and_protected_cwd_ancestors() {
        let base = crate::TempTestDir::new("cred_traversal");
        let hidden_parent = base.path().join(".mehh");
        let work_under_hidden = hidden_parent.join("work");
        let src = work_under_hidden.join("src");
        let ws_mehh = work_under_hidden.join(".mehh");
        let ws_mehh_sub = ws_mehh.join("sub");
        let outside_mehh = base.path().join("outside").join(".mehh");
        let outside_sub = outside_mehh.join("sub");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&ws_mehh_sub).unwrap();
        std::fs::create_dir_all(&outside_sub).unwrap();

        assert!(!path_targets_protected_credential(
            &work_under_hidden,
            &work_under_hidden
        ));
        assert!(!path_targets_protected_credential(
            &work_under_hidden,
            &src
        ));
        assert!(!path_targets_protected_credential(
            &work_under_hidden,
            &ws_mehh.join("..")
        ));
        assert!(path_targets_protected_credential(
            &work_under_hidden,
            &ws_mehh
        ));
        assert!(path_targets_protected_credential(
            &work_under_hidden,
            &ws_mehh_sub
        ));
        assert!(path_targets_protected_credential(
            &work_under_hidden,
            &outside_sub
        ));
        assert!(!path_targets_protected_credential(
            &work_under_hidden,
            &outside_mehh.join("..")
        ));
    }

    #[test]
    fn effective_policies_anchor_relative_extras_and_keep_empty_workspace_fail_closed() {
        let base = crate::TempTestDir::new("eff_policy");
        let ws = base.path().join("ws");
        let extra = ws.join("extra");
        std::fs::create_dir_all(&extra).unwrap();

        let cfg = mehh_sandbox::SandboxConfig {
            policy: mehh_sandbox::SandboxPolicy::WorkspaceWrite,
            extra_writable_roots: vec![PathBuf::from("extra")],
            ..Default::default()
        };
        let sb = std::sync::Arc::new(std::sync::RwLock::new(cfg));

        let empty_static = PathPolicy::WorkspaceOnly(Vec::new());
        let w_empty = effective_write_path_policy(&ws, &empty_static, Some(&sb)).unwrap();
        assert!(resolve_path(&ws, &w_empty, "extra/f.txt").is_err());
        let r_empty = effective_read_path_policy(&ws, &empty_static, Some(&sb));
        assert!(resolve_path(&ws, &r_empty, "extra/f.txt").is_err());

        let ws_only = PathPolicy::WorkspaceOnly(vec![ws.join("src")]);
        let w_eff = effective_write_path_policy(&ws, &ws_only, Some(&sb)).unwrap();
        assert!(resolve_path(&ws, &w_eff, "extra/f.txt").is_ok());
        let r_eff = effective_read_path_policy(&ws, &ws_only, Some(&sb));
        assert!(resolve_path(&ws, &r_eff, "extra/f.txt").is_ok());

        // ReadOnly still allows reading ws/src, rejects extra, and blocks writes.
        {
            let mut guard = sb.write().unwrap();
            guard.policy = mehh_sandbox::SandboxPolicy::ReadOnly;
        }
        assert!(effective_write_path_policy(&ws, &ws_only, Some(&sb)).is_err());
        let r_ro = effective_read_path_policy(&ws, &ws_only, Some(&sb));
        assert!(resolve_path(&ws, &r_ro, "extra/f.txt").is_err());
    }

    #[test]
    fn is_protected_credential_name_exempts_public_env_templates_only() {
        for allowed in [".env.example", ".env.sample", ".env.template", ".ENV.EXAMPLE"] {
            assert!(
                !is_protected_credential_name(allowed),
                "public template '{allowed}' must be readable"
            );
        }
        for blocked in [
            ".env",
            ".env.local",
            ".env.production",
            ".env.example.local",
            ".mehh",
            ".ssh",
            "auth.json",
        ] {
            assert!(
                is_protected_credential_name(blocked),
                "protected name '{blocked}' must remain blocked"
            );
        }
    }
}
