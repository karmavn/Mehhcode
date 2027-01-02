// SPDX-License-Identifier: AGPL-3.0-or-later

use std::io::{Seek, Write};
use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};

const MAX_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
const EXTRACT_TIMEOUT: Duration = Duration::from_secs(8);

// The host can provide a sandbox launcher implementing the pdftotext CLI.
// This setting is deliberately process-only, never read from project settings.
async fn extractor_command() -> Result<Command, String> {
    let mut cmd = match std::env::var_os("MEHH_PDF_LAUNCHER") {
        Some(path) => {
            let path = std::path::PathBuf::from(path);
            if !path.is_absolute() || !path.is_file() {
                return Err("MEHH_PDF_LAUNCHER must be an absolute file path".into());
            }
            Command::new(path)
        }
        None => system_extractor().await?,
    };
    // No ambient credentials, project CWD or user-controlled loader paths.
    cmd.env_clear().env("LANG", "C");
    #[cfg(unix)]
    cmd.current_dir("/").env("PATH", "/usr/bin:/bin");
    #[cfg(windows)]
    {
        // Note: TEMP, TMP, and PATH are cleared; custom MEHH_PDF_LAUNCHER binaries
        // on Windows must not rely on ambient temp/path environment variables.
        let root = std::env::var_os("SystemRoot").ok_or("Missing SystemRoot")?;
        cmd.current_dir(&root).env("SystemRoot", &root);
    }
    Ok(cmd)
}

#[cfg(any(target_os = "linux", test))]
fn linux_bwrap_common_args() -> &'static [&'static str] {
    &[
        "--die-with-parent",
        "--new-session",
        "--unshare-user",
        "--unshare-pid",
        "--unshare-ipc",
        "--unshare-uts",
        "--unshare-cgroup-try",
        "--unshare-net",
        "--cap-drop",
        "ALL",
        "--ro-bind",
        "/usr",
        "/usr",
        "--ro-bind-try",
        "/lib",
        "/lib",
        "--ro-bind-try",
        "/lib64",
        "/lib64",
        "--ro-bind-try",
        "/etc/fonts",
        "/etc/fonts",
        "--ro-bind-try",
        "/etc/ld.so.cache",
        "/etc/ld.so.cache",
        "--dev",
        "/dev",
        "--tmpfs",
        "/tmp",
        "--",
    ]
}

#[cfg(any(target_os = "linux", test))]
fn linux_bwrap_args(pdftotext: &std::path::Path) -> Vec<String> {
    linux_bwrap_common_args()
        .iter()
        .copied()
        .map(str::to_string)
        .chain(std::iter::once(pdftotext.to_string_lossy().into_owned()))
        .collect()
}

#[cfg(target_os = "linux")]
fn is_executable_file(path: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
}

#[cfg(target_os = "linux")]
fn find_trusted_linux_bwrap() -> Option<std::path::PathBuf> {
    // Never resolve bwrap from ambient PATH; operators can use MEHH_PDF_LAUNCHER for custom paths.
    ["/usr/bin/bwrap", "/bin/bwrap", "/usr/local/bin/bwrap"]
        .into_iter()
        .map(std::path::PathBuf::from)
        .find(|p| is_executable_file(p))
}

#[cfg(target_os = "linux")]
fn find_mounted_linux_pdftotext() -> Option<std::path::PathBuf> {
    for candidate in ["/usr/bin/pdftotext", "/usr/local/bin/pdftotext"] {
        let p = std::path::PathBuf::from(candidate);
        if is_executable_file(&p) {
            return Some(p);
        }
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        if !dir.is_absolute() {
            continue;
        }
        let candidate = dir.join("pdftotext");
        if !is_executable_file(&candidate) {
            continue;
        }
        let Ok(canon) = candidate.canonicalize() else {
            continue;
        };
        if canon.starts_with("/usr/") {
            return Some(canon);
        }
    }
    None
}

#[cfg(target_os = "linux")]
async fn bwrap_is_usable(bwrap: &std::path::Path) -> bool {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};

    static PROBE_CACHE: OnceLock<Mutex<HashMap<std::path::PathBuf, bool>>> = OnceLock::new();
    let cache = PROBE_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(&cached) = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(bwrap)
    {
        return cached;
    }
    let true_bin = "/usr/bin/true";
    let mut cmd = Command::new(bwrap);
    cmd.args(linux_bwrap_args(std::path::Path::new(true_bin)))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let usable = tokio::time::timeout(Duration::from_secs(3), cmd.status())
        .await
        .ok()
        .and_then(Result::ok)
        .is_some_and(|s| s.success());
    cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(bwrap.to_path_buf(), usable);
    usable
}

#[cfg(target_os = "linux")]
async fn system_extractor() -> Result<Command, String> {
    let Some(bwrap) = find_trusted_linux_bwrap() else {
        return Err("PDF extraction requires bubblewrap and Poppler or MEHH_PDF_LAUNCHER".into());
    };
    let Some(pdftotext) = find_mounted_linux_pdftotext() else {
        return Err("PDF extraction requires bubblewrap and Poppler or MEHH_PDF_LAUNCHER".into());
    };
    if !bwrap_is_usable(&bwrap).await {
        return Err(
            "PDF extraction requires usable bubblewrap (unprivileged user namespaces blocked) or MEHH_PDF_LAUNCHER"
                .into(),
        );
    }
    let mut cmd = Command::new(bwrap);
    cmd.args(linux_bwrap_args(&pdftotext));
    Ok(cmd)
}

#[cfg(any(target_os = "macos", test))]
fn macos_seatbelt_profile() -> &'static str {
    // Keep in sync with minimal runtime permissions in mehh-sandbox seatbelt.rs.
    r#"(version 1)
(deny default)
(allow process-exec sysctl-read)
(allow file-read-metadata)
(allow file-read* (literal "/") (literal "/etc") (subpath "/usr") (subpath "/System") (subpath "/opt/homebrew") (subpath "/Library/Fonts") (subpath "/private/etc") (literal "/dev/null") (literal "/dev/zero") (literal "/dev/urandom"))
(allow file-map-executable (subpath "/System") (subpath "/usr") (subpath "/opt/homebrew"))
(allow file-write* (literal "/dev/null"))"#
}

#[cfg(target_os = "macos")]
async fn system_extractor() -> Result<Command, String> {
    let binary = ["/opt/homebrew/bin/pdftotext", "/usr/local/bin/pdftotext"]
        .into_iter().find(|path| std::path::Path::new(path).is_file())
        .ok_or("PDF extraction requires Poppler or MEHH_PDF_LAUNCHER")?;
    let mut cmd = Command::new("/usr/bin/sandbox-exec");
    cmd.args(["-p", macos_seatbelt_profile(), binary]);
    Ok(cmd)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
async fn system_extractor() -> Result<Command, String> {
    Err("PDF extraction needs a sandboxed MEHH_PDF_LAUNCHER on this platform".into())
}

/// A PDF text extraction with page boundaries preserved.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PdfDocument {
    pub pages: Vec<String>,
    pub text: String,
    pub page_count: usize,
}

pub async fn extract(bytes: Vec<u8>, max_chars: usize) -> Result<String, String> {
    let document =
        extract_document_with_command(bytes, usize::MAX, extractor_command().await?).await?;
    // The legacy reader API is a flat text stream; paragraph structure remains
    // available through extract_document for structured callers.
    let text = crate::content::normalise(&document.text);
    if text.is_empty() {
        return Err("PDF has no extractable text; scanned documents require OCR".into());
    }
    Ok(crate::content::truncate(&text, max_chars))
}

pub async fn extract_document(bytes: Vec<u8>, max_chars: usize) -> Result<PdfDocument, String> {
    extract_document_with_command(bytes, max_chars, extractor_command().await?).await
}

#[cfg(test)]
async fn extract_with_command(
    bytes: Vec<u8>,
    max_chars: usize,
    command: Command,
) -> Result<String, String> {
    let document = extract_document_with_command(bytes, usize::MAX, command).await?;
    let text = crate::content::normalise(&document.text);
    if text.is_empty() {
        return Err("PDF has no extractable text; scanned documents require OCR".into());
    }
    Ok(crate::content::truncate(&text, max_chars))
}

async fn extract_document_with_command(
    bytes: Vec<u8>,
    max_chars: usize,
    mut command: Command,
) -> Result<PdfDocument, String> {
    let input = tokio::task::spawn_blocking(move || {
        let mut input = tempfile::tempfile()?;
        input.write_all(&bytes)?;
        input.rewind()?;
        Ok::<_, std::io::Error>(input)
    })
    .await
    .map_err(|error| format!("PDF preparation failed: {error}"))?
    .map_err(|error| format!("PDF preparation failed: {error}"))?;
    let mut child = command
        .args(["-enc", "UTF-8", "-", "-"])
        .stdin(Stdio::from(input))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                "PDF extractor or sandbox launcher is missing".to_string()
            } else {
                format!("PDF extractor could not be started: {error}")
            }
        })?;
    let bytes = collect_output(&mut child, EXTRACT_TIMEOUT, MAX_OUTPUT_BYTES).await?;
    let text = String::from_utf8(bytes).map_err(|_| "PDF extractor returned invalid UTF-8")?;
    pdf_pages(&text, max_chars)
}

fn pdf_pages(extracted: &str, max_chars: usize) -> Result<PdfDocument, String> {
    const SEPARATOR: &str = "\n\n\x0c\n\n";
    if extracted.trim().is_empty() {
        return Err("PDF has no extractable text; scanned documents require OCR".into());
    }
    // Poppler writes a terminal form feed even when the final page is blank.
    let extracted = extracted.strip_suffix('\x0c').unwrap_or(extracted);
    let mut page_count = 0;
    let mut remaining = max_chars;
    let mut pages = Vec::new();
    let mut text = String::new();
    for page in extracted.split('\x0c') {
        page_count += 1;
        if remaining == 0 {
            continue;
        }
        if page_count > 1 {
            if remaining < SEPARATOR.len() {
                remaining = 0;
                continue;
            }
            remaining -= SEPARATOR.len();
            text.push_str(SEPARATOR);
        }
        let page = clean_pdf_page(page);
        let prefix = crate::content::utf8_prefix(&page, remaining);
        remaining -= prefix.chars().count();
        text.push_str(prefix);
        pages.push(prefix.to_string());
    }
    Ok(PdfDocument {
        pages,
        text,
        page_count,
    })
}

/// Keep paragraph breaks while joining the line wraps pdftotext emits inside them.
fn clean_pdf_page(page: &str) -> String {
    let page = page.replace("\r\n", "\n").replace('\r', "\n");
    let mut paragraphs = Vec::new();
    let mut lines = Vec::new();
    let flush = |lines: &mut Vec<String>, paragraphs: &mut Vec<String>| {
        if !lines.is_empty() {
            paragraphs.push(lines.join(" "));
            lines.clear();
        }
    };
    for line in page.lines() {
        let line = line.trim();
        if line.is_empty() {
            flush(&mut lines, &mut paragraphs);
        } else {
            lines.push(line.to_string());
        }
    }
    flush(&mut lines, &mut paragraphs);
    paragraphs.join("\n\n")
}

const MAX_STDERR_BYTES: usize = 4096;
const MAX_STDERR_SNIPPET_CHARS: usize = 256;

fn sanitize_stderr_snippet(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    let mut cleaned = String::new();
    for line in text.lines() {
        let trimmed = line
            .chars()
            .filter(|c| !c.is_control() || *c == '\t')
            .collect::<String>();
        let trimmed = trimmed.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !cleaned.is_empty() {
            cleaned.push(' ');
        }
        cleaned.push_str(trimmed);
        if cleaned.chars().count() >= MAX_STDERR_SNIPPET_CHARS {
            break;
        }
    }
    cleaned
        .chars()
        .take(MAX_STDERR_SNIPPET_CHARS)
        .collect::<String>()
        .trim()
        .to_string()
}

async fn drain_stderr_bounded(stderr: Option<tokio::process::ChildStderr>) -> Vec<u8> {
    let mut kept = Vec::new();
    let Some(mut err) = stderr else {
        return kept;
    };
    let mut buf = [0u8; 1024];
    loop {
        match err.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                // Keep draining past the cap until EOF so verbose warnings never trigger SIGPIPE.
                if kept.len() < MAX_STDERR_BYTES {
                    let take = (MAX_STDERR_BYTES - kept.len()).min(n);
                    kept.extend_from_slice(&buf[..take]);
                }
            }
        }
    }
    kept
}

async fn collect_output(
    child: &mut Child,
    timeout: Duration,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let stdout = child.stdout.take().ok_or("PDF extractor output pipe is missing")?;
    let stderr = child.stderr.take();
    let result = tokio::time::timeout(timeout, async {
        let mut stdout_done = std::pin::pin!(async {
            let mut bytes = Vec::new();
            stdout
                .take(max_bytes as u64 + 1)
                .read_to_end(&mut bytes)
                .await
                .map_err(|error| format!("PDF text could not be read: {error}"))?;
            Ok::<_, String>(bytes)
        });
        let mut stderr_done = std::pin::pin!(drain_stderr_bounded(stderr));
        let mut err_bytes = None;
        let bytes = loop {
            tokio::select! {
                res = &mut stdout_done => {
                    let bytes = res?;
                    // Abort immediately on oversized stdout instead of waiting for stderr EOF.
                    if bytes.len() > max_bytes {
                        return Err(format!(
                            "PDF text exceeds the {max_bytes} byte extraction limit"
                        ));
                    }
                    break bytes;
                }
                captured = &mut stderr_done, if err_bytes.is_none() => {
                    err_bytes = Some(captured);
                }
            }
        };
        let err_bytes = match err_bytes {
            Some(captured) => captured,
            None => stderr_done.await,
        };
        let status = child
            .wait()
            .await
            .map_err(|error| format!("PDF extractor could not be awaited: {error}"))?;
        if !status.success() {
            let snippet = sanitize_stderr_snippet(&err_bytes);
            if snippet.is_empty() {
                return Err(format!("PDF text extraction failed ({status})"));
            }
            return Err(format!("PDF text extraction failed ({status}): {snippet}"));
        }
        Ok(bytes)
    })
    .await
    .unwrap_or_else(|_| Err("PDF text extraction timed out".into()));
    if result.is_err() {
        let _ = child.kill().await;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_limit_preserves_real_blank_pages_and_caps_the_joined_text() {
        let pages = pdf_pages("一二三\x0c\x0c第四頁\x0c\x0c", 100).unwrap();
        assert_eq!(pages.page_count, 4);
        assert_eq!(pages.pages, ["一二三", "", "第四頁", ""]);
        let clipped = pdf_pages("一二三\x0c第四頁\x0c\x0c", 10).unwrap();
        assert_eq!(clipped.page_count, 3);
        assert_eq!(clipped.pages, ["一二三", "第四"]);
        assert_eq!(clipped.text, "一二三\n\n\x0c\n\n第四");
        assert_eq!(clipped.text.chars().count(), 10);
    }

    #[tokio::test]
    async fn missing_extractor_has_an_installation_error() {
        let directory = tempfile::tempdir().unwrap();
        let command = Command::new(directory.path().join("missing-pdftotext"));
        let error = extract_with_command(Vec::new(), 100, command)
            .await
            .unwrap_err();
        assert!(error.contains("sandbox launcher is missing"));
    }

    #[tokio::test]
    async fn default_pdf_command_never_runs_a_bare_program() {
        if let Ok(cmd) = system_extractor().await {
            let program = std::path::Path::new(cmd.as_std().get_program());
            assert!(program.is_absolute());
            assert!(matches!(program.file_name().and_then(|v| v.to_str()), Some("bwrap" | "sandbox-exec")));
        }
    }

    fn pdftotext_available() -> bool {
        std::process::Command::new("pdftotext")
            .arg("-v")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    fn require_pdftotext(test_name: &str) -> bool {
        if pdftotext_available() {
            return true;
        }
        assert!(
            std::env::var_os("CI").is_none(),
            "{test_name}: pdftotext (Poppler) must be installed in CI"
        );
        eprintln!("SKIPPED ({test_name}): pdftotext not found on PATH");
        false
    }

    #[test]
    fn macos_seatbelt_profile_allows_dynamic_linking_and_dev_null() {
        let profile = macos_seatbelt_profile();
        for rule in [
            "(allow file-read-metadata)",
            "(allow file-map-executable",
            "(literal \"/\")",
            "(literal \"/etc\")",
            "(subpath \"/private/etc\")",
            "(literal \"/dev/zero\")",
            "(literal \"/dev/urandom\")",
            "(allow file-write* (literal \"/dev/null\"))",
        ] {
            assert!(profile.contains(rule), "missing SBPL rule {rule} in:\n{profile}");
        }
    }

    #[test]
    fn linux_bwrap_args_drop_caps_and_mount_ld_cache() {
        let args = linux_bwrap_args(std::path::Path::new("/usr/bin/pdftotext"));
        assert!(args.windows(2).any(|w| w == ["--cap-drop", "ALL"]), "{args:?}");
        assert!(args.contains(&"--unshare-cgroup-try".to_string()), "{args:?}");
        assert!(
            args.windows(3)
                .any(|w| w == ["--ro-bind-try", "/etc/ld.so.cache", "/etc/ld.so.cache"]),
            "{args:?}"
        );
        assert_eq!(args.last().map(String::as_str), Some("/usr/bin/pdftotext"));
    }

    #[tokio::test]
    async fn pdf_without_text_requires_ocr() {
        // Exercise the production sandboxed extractor whenever available (Linux/macOS CI).
        let bytes = include_bytes!("../../tests/fixtures/empty.pdf").to_vec();
        let error = if system_extractor().await.is_ok() {
            extract(bytes, 100).await.unwrap_err()
        } else {
            if !require_pdftotext("pdf_without_text_requires_ocr") {
                return;
            }
            extract_with_command(bytes, 100, Command::new("pdftotext"))
                .await
                .unwrap_err()
        };
        assert!(error.contains("no extractable text"), "{error}");
    }

    #[tokio::test]
    async fn malformed_pdf_is_an_error() {
        let bytes = b"%PDF-1.4\ninvalid\n".to_vec();
        let error = if system_extractor().await.is_ok() {
            extract(bytes, 100).await.unwrap_err()
        } else {
            if !require_pdftotext("malformed_pdf_is_an_error") {
                return;
            }
            extract_with_command(bytes, 100, Command::new("pdftotext"))
                .await
                .unwrap_err()
        };
        assert!(error.contains("PDF text extraction failed"), "{error}");
    }

    fn output_child(mode: &str) -> Child {
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "fetch::pdf::tests::child_output", "--nocapture"])
            .env("MEHHSEARCH_PDF_TEST_CHILD", mode)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    }

    #[test]
    fn child_output() {
        let Ok(mode) = std::env::var("MEHHSEARCH_PDF_TEST_CHILD") else {
            return;
        };
        if mode == "output" {
            std::io::stdout().write_all(b"fixture output").unwrap();
            std::io::stdout().flush().unwrap();
            std::process::exit(0);
        }
        if mode == "excess" {
            std::io::stdout().write_all(&[b'x'; 4096]).unwrap();
            std::io::stdout().flush().unwrap();
        }
        if mode == "fail_stderr" {
            std::io::stderr().write_all(b"bwrap: loopback setup failed").unwrap();
            std::io::stderr().flush().unwrap();
            std::process::exit(1);
        }
        if mode == "verbose_stderr_ok" {
            std::io::stderr().write_all(&vec![b'w'; 128 * 1024]).unwrap();
            std::io::stderr().flush().unwrap();
            std::io::stdout().write_all(b"ok").unwrap();
            std::io::stdout().flush().unwrap();
            std::process::exit(0);
        }
        std::thread::sleep(Duration::from_secs(30));
    }

    #[tokio::test]
    async fn extraction_limits_terminate_and_reap_the_child() {
        let mut excess = output_child("excess");
        let error = collect_output(&mut excess, EXTRACT_TIMEOUT, 64)
            .await
            .unwrap_err();
        assert!(error.contains("extraction limit"), "{error}");
        assert!(excess.try_wait().unwrap().is_some());

        let mut stalled = output_child("stall");
        let error = collect_output(&mut stalled, Duration::from_millis(200), 64)
            .await
            .unwrap_err();
        assert!(error.contains("timed out"), "{error}");
        assert!(stalled.try_wait().unwrap().is_some());
    }

    #[tokio::test]
    async fn output_limit_accepts_exactly_the_cap() {
        let output = collect_output(&mut output_child("output"), EXTRACT_TIMEOUT, 1024)
            .await
            .unwrap();
        let exact = collect_output(&mut output_child("output"), EXTRACT_TIMEOUT, output.len())
            .await
            .unwrap();
        assert_eq!(exact, output);
        assert!(
            collect_output(
                &mut output_child("output"),
                EXTRACT_TIMEOUT,
                output.len() - 1,
            )
            .await
            .unwrap_err()
            .contains("extraction limit")
        );
    }

    #[tokio::test]
    async fn failed_extractor_surfaces_bounded_stderr_snippet() {
        let mut child = output_child("fail_stderr");
        let err = collect_output(&mut child, EXTRACT_TIMEOUT, 64).await.unwrap_err();
        assert!(err.contains("loopback setup failed"), "{err}");
    }

    #[tokio::test]
    async fn verbose_stderr_does_not_sigpipe_valid_extraction() {
        let mut child = output_child("verbose_stderr_ok");
        let out = collect_output(&mut child, EXTRACT_TIMEOUT, 64).await.unwrap();
        assert!(out.ends_with(b"ok"), "{}", String::from_utf8_lossy(&out));
    }

    #[test]
    fn sanitize_stderr_snippet_strips_controls_and_caps_length() {
        let mut raw = b"\x1b[31merr\x07\n".to_vec();
        raw.extend(std::iter::repeat_n(b'a', 600));
        let cleaned = sanitize_stderr_snippet(&raw);
        assert!(!cleaned.chars().any(char::is_control), "{cleaned:?}");
        assert!(cleaned.chars().count() <= MAX_STDERR_SNIPPET_CHARS);
    }
}
