//! Platform clipboard helper with OSC 52 terminal fallback.

use anyhow::{Context, Result};
use std::path::PathBuf;
use std::time::{Duration, Instant};

const CLIPBOARD_CMD_TIMEOUT: Duration = Duration::from_secs(3);
const CLIPBOARD_READ_TIMEOUT: Duration = Duration::from_secs(5);
pub const MAX_CLIPBOARD_IMAGE_BYTES: usize = 20 * 1024 * 1024;
const MAX_CLIPBOARD_STDOUT_BYTES: usize = 28 * 1024 * 1024;
const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

/// Content read from the OS clipboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardContent {
    Text(String),
    /// Raw PNG image bytes (validated magic bytes and size limit).
    ImagePng(Vec<u8>),
    /// File paths copied in the OS file manager (e.g., Explorer / Finder).
    Files(Vec<PathBuf>),
    Empty,
}

fn run_clipboard_command(
    program: &str,
    args: &[&str],
    input: &[u8],
    timeout: Duration,
) -> Result<()> {
    let mut child = std::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .with_context(|| format!("Failed to spawn clipboard command '{program}'"))?;

    let write_rx = child.stdin.take().map(|mut stdin| {
        let bytes = input.to_vec();
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        std::thread::spawn(move || {
            use std::io::Write;
            let res = stdin.write_all(&bytes).and_then(|()| stdin.flush());
            drop(stdin);
            let _ = tx.send(res);
        });
        rx
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    anyhow::bail!(
                        "Clipboard command '{program}' timed out after {:?}",
                        timeout
                    );
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e).with_context(|| {
                    format!("Failed waiting for clipboard command '{program}'")
                });
            }
        }
    };

    if let Some(rx) = write_rx {
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                return Err(e).with_context(|| {
                    format!("Failed writing stdin to clipboard command '{program}'")
                });
            }
            Err(_) => {
                anyhow::bail!("Timed out flushing stdin to clipboard command '{program}'");
            }
        }
    }

    if !status.success() {
        anyhow::bail!("Clipboard command '{program}' exited with status {status}");
    }
    Ok(())
}

pub fn base64_encode(input: &[u8]) -> String {
    const CHARSET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let (chunks, rem) = input.as_chunks::<3>();
    for chunk in chunks {
        let b0 = chunk[0];
        let b1 = chunk[1];
        let b2 = chunk[2];
        out.push(CHARSET[(b0 >> 2) as usize] as char);
        out.push(CHARSET[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        out.push(CHARSET[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        out.push(CHARSET[(b2 & 0x3f) as usize] as char);
    }
    if rem.len() == 1 {
        let b0 = rem[0];
        out.push(CHARSET[(b0 >> 2) as usize] as char);
        out.push(CHARSET[((b0 & 0x03) << 4) as usize] as char);
        out.push('=');
        out.push('=');
    } else if rem.len() == 2 {
        let b0 = rem[0];
        let b1 = rem[1];
        out.push(CHARSET[(b0 >> 2) as usize] as char);
        out.push(CHARSET[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        out.push(CHARSET[((b1 & 0x0f) << 2) as usize] as char);
        out.push('=');
    }
    out
}

/// Decodes standard padded or unpadded base64, ignoring ASCII whitespace.
pub fn base64_decode(input: &str) -> Result<Vec<u8>> {
    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let cleaned: Vec<u8> = input
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    if cleaned.is_empty() {
        return Ok(Vec::new());
    }
    if cleaned.len() % 4 == 1 {
        anyhow::bail!("Invalid base64 length");
    }
    let mut out = Vec::with_capacity(cleaned.len() / 4 * 3);
    let mut i = 0;
    while i < cleaned.len() {
        let c0 = cleaned[i];
        let c1 = *cleaned.get(i + 1).ok_or_else(|| anyhow::anyhow!("Invalid base64"))?;
        let v0 = val(c0).ok_or_else(|| anyhow::anyhow!("Invalid base64 character"))?;
        let v1 = val(c1).ok_or_else(|| anyhow::anyhow!("Invalid base64 character"))?;
        out.push((v0 << 2) | (v1 >> 4));
        if let Some(&c2) = cleaned.get(i + 2) {
            if c2 == b'=' {
                let c3 = *cleaned
                    .get(i + 3)
                    .ok_or_else(|| anyhow::anyhow!("Invalid base64 padding"))?;
                if c3 != b'=' || i + 4 != cleaned.len() {
                    anyhow::bail!("Invalid base64 padding");
                }
                if (v1 & 0x0f) != 0 {
                    anyhow::bail!("Invalid non-zero base64 padding bits");
                }
                break;
            }
            let v2 = val(c2).ok_or_else(|| anyhow::anyhow!("Invalid base64 character"))?;
            out.push((v1 << 4) | (v2 >> 2));
            if let Some(&c3) = cleaned.get(i + 3) {
                if c3 == b'=' {
                    if i + 4 != cleaned.len() {
                        anyhow::bail!("Invalid base64 padding");
                    }
                    if (v2 & 0x03) != 0 {
                        anyhow::bail!("Invalid non-zero base64 padding bits");
                    }
                    break;
                }
                let v3 = val(c3).ok_or_else(|| anyhow::anyhow!("Invalid base64 character"))?;
                out.push((v2 << 6) | v3);
            }
        }
        i += 4;
    }
    Ok(out)
}

fn read_clipboard_command(
    program: &str,
    args: &[&str],
    max_bytes: usize,
    timeout: Duration,
) -> Result<Vec<u8>> {
    let mut child = std::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .with_context(|| format!("Failed to spawn clipboard command '{program}'"))?;

    let read_rx = child.stdout.take().map(|stdout| {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        std::thread::spawn(move || {
            use std::io::Read;
            let mut buf = Vec::new();
            let res = stdout
                .take((max_bytes as u64).saturating_add(1))
                .read_to_end(&mut buf)
                .map(|_| buf);
            let _ = tx.send(res);
        });
        rx
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    anyhow::bail!(
                        "Clipboard command '{program}' timed out after {:?}",
                        timeout
                    );
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e).with_context(|| {
                    format!("Failed waiting for clipboard command '{program}'")
                });
            }
        }
    };

    let bytes = match read_rx {
        Some(rx) => match rx.recv_timeout(Duration::from_millis(500)) {
            Ok(Ok(buf)) => buf,
            Ok(Err(e)) => {
                return Err(e).with_context(|| {
                    format!("Failed reading stdout from clipboard command '{program}'")
                });
            }
            Err(_) => {
                anyhow::bail!("Timed out reading stdout from clipboard command '{program}'");
            }
        },
        None => Vec::new(),
    };

    if bytes.len() > max_bytes {
        anyhow::bail!("Clipboard output from '{program}' exceeded {max_bytes} byte limit");
    }
    if !status.success() {
        anyhow::bail!("Clipboard command '{program}' exited with status {status}");
    }
    Ok(bytes)
}

pub fn validate_png_bytes(bytes: Vec<u8>) -> Result<Vec<u8>> {
    if bytes.len() > MAX_CLIPBOARD_IMAGE_BYTES {
        anyhow::bail!(
            "Clipboard image exceeds the {} MiB limit",
            MAX_CLIPBOARD_IMAGE_BYTES / (1024 * 1024)
        );
    }
    if !bytes.starts_with(PNG_MAGIC) {
        anyhow::bail!("Clipboard image is not a valid PNG payload");
    }
    Ok(bytes)
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
fn parse_windows_clipboard_output(raw: &str) -> Result<ClipboardContent> {
    let text = mehh_ai::strip_utf8_bom(raw);
    if text.is_empty() || text == "EMPTY" {
        return Ok(ClipboardContent::Empty);
    }
    if let Some(msg) = text.strip_prefix("ERR:") {
        anyhow::bail!("Clipboard error: {}", msg.trim());
    }
    if let Some(b64) = text.strip_prefix("IMG:") {
        let bytes = base64_decode(b64)?;
        return Ok(ClipboardContent::ImagePng(validate_png_bytes(bytes)?));
    }
    if let Some(list) = text.strip_prefix("FILES:") {
        let files: Vec<PathBuf> = list
            .lines()
            .map(|l| l.trim_end_matches('\r'))
            .filter(|l| !l.is_empty())
            .map(PathBuf::from)
            .collect();
        return if files.is_empty() {
            Ok(ClipboardContent::Empty)
        } else {
            Ok(ClipboardContent::Files(files))
        };
    }
    if let Some(body) = text.strip_prefix("TEXT:") {
        return if body.is_empty() {
            Ok(ClipboardContent::Empty)
        } else {
            Ok(ClipboardContent::Text(body.to_string()))
        };
    }
    anyhow::bail!("Unexpected clipboard reader output")
}

#[cfg_attr(not(any(unix, test)), allow(dead_code))]
fn parse_uri_list(raw: &str) -> Vec<PathBuf> {
    fn percent_decode(s: &str) -> String {
        let bytes = s.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%' && i + 2 < bytes.len() {
                if let (Some(hi), Some(lo)) = (
                    (bytes[i + 1] as char).to_digit(16),
                    (bytes[i + 2] as char).to_digit(16),
                ) {
                    out.push(((hi << 4) | lo) as u8);
                    i += 3;
                    continue;
                }
            }
            out.push(bytes[i]);
            i += 1;
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    raw.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|line| {
            let rest = line.strip_prefix("file://")?;
            let path = if let Some(after_local) = rest.strip_prefix("localhost") {
                after_local
            } else {
                rest
            };
            if !path.starts_with('/') {
                return None;
            }
            let decoded = percent_decode(path);
            if decoded.contains('\0') || decoded.contains('\r') || decoded.contains('\n') {
                return None;
            }
            Some(PathBuf::from(decoded))
        })
        .collect()
}

#[cfg(target_os = "windows")]
const WINDOWS_CLIPBOARD_READ_SCRIPT: &str = "\
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8;\
Add-Type -AssemblyName System.Windows.Forms, System.Drawing;\
try {\
  if ([System.Windows.Forms.Clipboard]::ContainsImage()) {\
    $img = [System.Windows.Forms.Clipboard]::GetImage();\
    if ($null -ne $img) {\
      $ms = New-Object System.IO.MemoryStream;\
      try {\
        $img.Save($ms, [System.Drawing.Imaging.ImageFormat]::Png);\
        if ($ms.Length -gt 20971520) { [Console]::Write('ERR:image exceeds 20 MiB limit') }\
        else { [Console]::Write('IMG:' + [Convert]::ToBase64String($ms.ToArray())) }\
      } finally { $ms.Dispose(); $img.Dispose() }\
      exit 0\
    }\
  }\
} catch {\
  [Console]::Write('ERR:' + $_.Exception.Message);\
  exit 0\
};\
if ([System.Windows.Forms.Clipboard]::ContainsFileDropList()) {\
  $files = [System.Windows.Forms.Clipboard]::GetFileDropList();\
  if ($null -ne $files -and $files.Count -gt 0) {\
    $sb = New-Object System.Text.StringBuilder;\
    [void]$sb.Append('FILES:');\
    foreach ($f in $files) { [void]$sb.Append(\"`n\"); [void]$sb.Append($f) };\
    [Console]::Write($sb.ToString());\
    exit 0\
  }\
};\
if ([System.Windows.Forms.Clipboard]::ContainsText()) {\
  $t = [System.Windows.Forms.Clipboard]::GetText();\
  if ($null -ne $t -and $t.Length -gt 0) { [Console]::Write('TEXT:' + $t); exit 0 }\
};\
[Console]::Write('EMPTY')";

#[cfg(target_os = "windows")]
fn read_from_platform_clipboard() -> Result<ClipboardContent> {
    let raw = read_clipboard_command(
        "powershell",
        &[
            "-NoProfile",
            "-NonInteractive",
            "-STA",
            "-Command",
            WINDOWS_CLIPBOARD_READ_SCRIPT,
        ],
        MAX_CLIPBOARD_STDOUT_BYTES,
        CLIPBOARD_READ_TIMEOUT,
    )?;
    let text = String::from_utf8(raw).context("Clipboard reader output was not valid UTF-8")?;
    parse_windows_clipboard_output(&text)
}

#[cfg(target_os = "macos")]
fn read_from_platform_clipboard() -> Result<ClipboardContent> {
    if let Ok(png) = read_clipboard_command(
        "pngpaste",
        &["-"],
        MAX_CLIPBOARD_IMAGE_BYTES,
        CLIPBOARD_READ_TIMEOUT,
    ) {
        if !png.is_empty() {
            return Ok(ClipboardContent::ImagePng(validate_png_bytes(png)?));
        }
    }
    if let Ok(raw_hex) = read_clipboard_command(
        "osascript",
        &["-e", "the clipboard as «class PNGf»"],
        MAX_CLIPBOARD_IMAGE_BYTES * 2 + 64,
        CLIPBOARD_READ_TIMEOUT,
    ) {
        if let Ok(s) = std::str::from_utf8(&raw_hex) {
            let trimmed = s.trim();
            if let Some(hex) = trimmed
                .strip_prefix("«data PNGf")
                .and_then(|r| r.strip_suffix('»'))
            {
                let mut bytes = Vec::with_capacity(hex.len() / 2);
                let hb = hex.as_bytes();
                let mut i = 0;
                while i + 1 < hb.len() {
                    if let (Some(hi), Some(lo)) = (
                        (hb[i] as char).to_digit(16),
                        (hb[i + 1] as char).to_digit(16),
                    ) {
                        bytes.push(((hi << 4) | lo) as u8);
                    }
                    i += 2;
                }
                if !bytes.is_empty() {
                    return Ok(ClipboardContent::ImagePng(validate_png_bytes(bytes)?));
                }
            }
        }
    }
    let raw = read_clipboard_command("pbpaste", &[], MAX_CLIPBOARD_STDOUT_BYTES, CLIPBOARD_READ_TIMEOUT)?;
    let text = String::from_utf8_lossy(&raw).into_owned();
    if text.is_empty() {
        Ok(ClipboardContent::Empty)
    } else {
        Ok(ClipboardContent::Text(text))
    }
}

#[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
fn is_supported_text_mime(line: &str) -> bool {
    let trimmed = line.trim();
    if matches!(trimmed, "UTF8_STRING" | "STRING") {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    let base = lower.split(';').next().unwrap_or("").trim();
    if base != "text/plain" {
        return false;
    }
    lower.split(';').skip(1).all(|param| {
        let p = param.trim();
        if p.is_empty() {
            return true;
        }
        let Some((k, v)) = p.split_once('=') else {
            return false;
        };
        let key: String = k.chars().filter(|c| !c.is_ascii_whitespace()).collect();
        let val: String = v.chars().filter(|c| !c.is_ascii_whitespace()).collect();
        let unquoted = val
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .unwrap_or(&val);
        key == "charset" && unquoted == "utf-8"
    })
}

#[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
fn read_from_platform_clipboard() -> Result<ClipboardContent> {
    if let Ok(types_raw) = read_clipboard_command(
        "wl-paste",
        &["--list-types"],
        64 * 1024,
        CLIPBOARD_READ_TIMEOUT,
    ) {
        let types = String::from_utf8_lossy(&types_raw);
        if types.lines().any(|t| t.trim() == "image/png") {
            let png = read_clipboard_command(
                "wl-paste",
                &["--no-newline", "--type", "image/png"],
                MAX_CLIPBOARD_IMAGE_BYTES,
                CLIPBOARD_READ_TIMEOUT,
            )?;
            return Ok(ClipboardContent::ImagePng(validate_png_bytes(png)?));
        }
        if types.lines().any(|t| t.trim() == "text/uri-list") {
            let raw = read_clipboard_command(
                "wl-paste",
                &["--no-newline", "--type", "text/uri-list"],
                MAX_CLIPBOARD_STDOUT_BYTES,
                CLIPBOARD_READ_TIMEOUT,
            )?;
            let files = parse_uri_list(&String::from_utf8_lossy(&raw));
            if !files.is_empty() {
                return Ok(ClipboardContent::Files(files));
            }
        }
        let has_text = types.lines().any(is_supported_text_mime);
        if !has_text {
            return Ok(ClipboardContent::Empty);
        }
        let raw = read_clipboard_command(
            "wl-paste",
            &["--no-newline"],
            MAX_CLIPBOARD_STDOUT_BYTES,
            CLIPBOARD_READ_TIMEOUT,
        )?;
        let text = String::from_utf8_lossy(&raw).into_owned();
        return if text.is_empty() {
            Ok(ClipboardContent::Empty)
        } else {
            Ok(ClipboardContent::Text(text))
        };
    }

    if let Ok(types_raw) = read_clipboard_command(
        "xclip",
        &["-selection", "clipboard", "-t", "TARGETS", "-o"],
        64 * 1024,
        CLIPBOARD_READ_TIMEOUT,
    ) {
        let types = String::from_utf8_lossy(&types_raw);
        if types.lines().any(|t| t.trim() == "image/png") {
            let png = read_clipboard_command(
                "xclip",
                &["-selection", "clipboard", "-t", "image/png", "-o"],
                MAX_CLIPBOARD_IMAGE_BYTES,
                CLIPBOARD_READ_TIMEOUT,
            )?;
            return Ok(ClipboardContent::ImagePng(validate_png_bytes(png)?));
        }
        if types.lines().any(|t| t.trim() == "text/uri-list") {
            let raw = read_clipboard_command(
                "xclip",
                &["-selection", "clipboard", "-t", "text/uri-list", "-o"],
                MAX_CLIPBOARD_STDOUT_BYTES,
                CLIPBOARD_READ_TIMEOUT,
            )?;
            let files = parse_uri_list(&String::from_utf8_lossy(&raw));
            if !files.is_empty() {
                return Ok(ClipboardContent::Files(files));
            }
        }
        let has_text = types.lines().any(is_supported_text_mime);
        if !has_text {
            return Ok(ClipboardContent::Empty);
        }
    }

    let raw = read_clipboard_command(
        "xclip",
        &["-selection", "clipboard", "-o"],
        MAX_CLIPBOARD_STDOUT_BYTES,
        CLIPBOARD_READ_TIMEOUT,
    )?;
    let text = String::from_utf8_lossy(&raw).into_owned();
    if text.is_empty() {
        Ok(ClipboardContent::Empty)
    } else {
        Ok(ClipboardContent::Text(text))
    }
}

/// Non-blocking async clipboard read for Tokio/TUI callers.
pub async fn read_from_clipboard_async() -> Result<ClipboardContent> {
    tokio::task::spawn_blocking(read_from_platform_clipboard)
        .await
        .map_err(|e| anyhow::anyhow!("Clipboard read task panicked: {e}"))?
}

/// Result of an async clipboard copy operation for terminal-owning callers (such as the TUI).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardCopyOutcome {
    /// Copied via the OS clipboard utility (`clip`, `pbcopy`, `wl-copy`, `xclip`, or `xsel`).
    Platform,
    /// Platform clipboard tools failed; caller should write this OSC 52 escape sequence
    /// synchronously through its own terminal writer between frames.
    Osc52(String),
}

/// Formats an OSC 52 clipboard escape sequence if the base64 payload fits within 100 KB.
pub fn format_osc52(text: &str) -> Option<String> {
    // 75_000 raw bytes encode to exactly 100_000 base64 bytes; reject larger inputs before allocating.
    if text.len() > 75_000 {
        return None;
    }
    let encoded = base64_encode(text.as_bytes());
    Some(format!("\x1b]52;c;{encoded}\x07"))
}

fn copy_to_platform_clipboard(text: &str) -> Result<()> {
    if cfg!(target_os = "windows") {
        let mut utf16_bytes = vec![0xFF, 0xFE];
        for u in text.encode_utf16() {
            utf16_bytes.extend_from_slice(&u.to_le_bytes());
        }
        run_clipboard_command("clip", &[], &utf16_bytes, CLIPBOARD_CMD_TIMEOUT)
    } else if cfg!(target_os = "macos") {
        run_clipboard_command("pbcopy", &[], text.as_bytes(), CLIPBOARD_CMD_TIMEOUT)
    } else {
        let commands: &[(&str, &[&str])] = &[
            ("wl-copy", &[]),
            ("xclip", &["-selection", "clipboard"]),
            ("xsel", &["--clipboard", "--input"]),
        ];
        let mut last_err = None;
        let mut ok = false;
        for &(cmd, args) in commands {
            match run_clipboard_command(cmd, args, text.as_bytes(), CLIPBOARD_CMD_TIMEOUT) {
                Ok(()) => {
                    ok = true;
                    break;
                }
                Err(err) => last_err = Some(err),
            }
        }
        if ok {
            Ok(())
        } else {
            Err(last_err.unwrap_or_else(|| anyhow::anyhow!("No clipboard command succeeded")))
        }
    }
}

fn copy_with_osc52_fallback<F>(text: &str, platform_copy: F) -> Result<ClipboardCopyOutcome>
where
    F: FnOnce(&str) -> Result<()>,
{
    match platform_copy(text) {
        Ok(()) => Ok(ClipboardCopyOutcome::Platform),
        Err(err) => match format_osc52(text) {
            Some(seq) => Ok(ClipboardCopyOutcome::Osc52(seq)),
            None => Err(err).context(
                "Platform clipboard write failed and OSC 52 fallback payload exceeds 100 KB limit",
            ),
        },
    }
}

/// Non-blocking async clipboard copy for Tokio/TUI callers.
/// Never writes directly to `std::io::stdout()` from the blocking thread; returns
/// [`ClipboardCopyOutcome::Osc52`] when platform tools fail so the TUI writes it safely
/// through its `Terminal` handle between frames.
pub async fn copy_to_clipboard_async(text: String) -> Result<ClipboardCopyOutcome> {
    tokio::task::spawn_blocking(move || copy_with_osc52_fallback(&text, copy_to_platform_clipboard))
        .await
        .map_err(|e| anyhow::anyhow!("Clipboard task panicked: {e}"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_base64_encode() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn copy_with_osc52_fallback_returns_sequence_and_rejects_oversized_payload() {
        let ok_platform = copy_with_osc52_fallback("hello", |_| Ok(())).unwrap();
        assert_eq!(ok_platform, ClipboardCopyOutcome::Platform);

        let fallback = copy_with_osc52_fallback("foo", |_| anyhow::bail!("no display")).unwrap();
        assert_eq!(
            fallback,
            ClipboardCopyOutcome::Osc52("\x1b]52;c;Zm9v\x07".to_string())
        );

        let exact_max = "a".repeat(75_000);
        assert!(format_osc52(&exact_max).is_some());
        let just_over = "a".repeat(75_001);
        assert!(format_osc52(&just_over).is_none());

        let huge = "a".repeat(80_000);
        assert!(
            format_osc52(&huge).is_none(),
            "encoded base64 > 100_000 bytes must be rejected"
        );
        let err = copy_with_osc52_fallback(&huge, |_| anyhow::bail!("no display")).unwrap_err();
        assert!(err.to_string().contains("OSC 52"));
    }

    #[test]
    fn run_clipboard_command_checks_status_and_enforces_timeout() {
        #[cfg(windows)]
        {
            let fail_res =
                run_clipboard_command("cmd", &["/C", "exit 1"], b"hi", Duration::from_secs(2));
            assert!(fail_res.is_err());

            let timeout_res = run_clipboard_command(
                "powershell",
                &["-NoProfile", "-Command", "Start-Sleep -Seconds 5"],
                b"hi",
                Duration::from_millis(100),
            );
            assert!(timeout_res.is_err());
            assert!(timeout_res.unwrap_err().to_string().contains("timed out"));
        }
        #[cfg(unix)]
        {
            let fail_res =
                run_clipboard_command("sh", &["-c", "exit 1"], b"hi", Duration::from_secs(2));
            assert!(fail_res.is_err());

            let timeout_res =
                run_clipboard_command("sh", &["-c", "sleep 5"], b"hi", Duration::from_millis(100));
            assert!(timeout_res.is_err());
            assert!(timeout_res.unwrap_err().to_string().contains("timed out"));
        }
    }

    #[test]
    fn base64_decode_round_trips_and_rejects_invalid_input() {
        for raw in [b"".as_slice(), b"f", b"fo", b"foo", b"foobar", b"\x89PNG\r\n\x1a\n\x00\xff"] {
            let encoded = base64_encode(raw);
            let decoded = base64_decode(&encoded).unwrap();
            assert_eq!(decoded, raw);
        }
        assert!(base64_decode("a").is_err());
        assert!(base64_decode("!!!!").is_err());
        assert!(base64_decode("AA=garbage").is_err());
        assert!(base64_decode("AA=A").is_err());
        assert!(base64_decode("AB==").is_err(), "non-zero padding bits must fail");
        assert_eq!(base64_decode("Zm 9v\r\n").unwrap(), b"foo");
    }

    #[test]
    fn parse_windows_clipboard_output_handles_text_images_files_and_errors() {
        assert_eq!(parse_windows_clipboard_output("EMPTY").unwrap(), ClipboardContent::Empty);
        assert_eq!(parse_windows_clipboard_output("").unwrap(), ClipboardContent::Empty);
        assert_eq!(parse_windows_clipboard_output("TEXT:").unwrap(), ClipboardContent::Empty);
        assert_eq!(parse_windows_clipboard_output("FILES:\n\r\n").unwrap(), ClipboardContent::Empty);
        assert_eq!(
            parse_windows_clipboard_output("\u{feff}TEXT:Xin chào\r\ndòng 2").unwrap(),
            ClipboardContent::Text("Xin chào\r\ndòng 2".to_string())
        );

        let png = b"\x89PNG\r\n\x1a\nfake-png-data".to_vec();
        let img_payload = format!("IMG:{}", base64_encode(&png));
        assert_eq!(
            parse_windows_clipboard_output(&img_payload).unwrap(),
            ClipboardContent::ImagePng(png)
        );
        let bad_img = format!("IMG:{}", base64_encode(b"not-a-png"));
        assert!(parse_windows_clipboard_output(&bad_img).is_err());
        assert!(parse_windows_clipboard_output("ERR:image exceeds 20 MiB limit").is_err());

        assert_eq!(
            parse_windows_clipboard_output("FILES:\nC:\\a\\one.png\r\nC:\\b\\two txt.rs").unwrap(),
            ClipboardContent::Files(vec![
                PathBuf::from("C:\\a\\one.png"),
                PathBuf::from("C:\\b\\two txt.rs"),
            ])
        );
        assert!(parse_windows_clipboard_output("GARBAGE").is_err());
    }

    #[test]
    fn parse_uri_list_decodes_file_uris_and_ignores_comments() {
        let raw = "# comment\nfile:///tmp/my%20photo.png\r\nfile://localhost/home/u/note.txt\nfile:///tmp/bad%00name.png\nhttps://example.com/ignored\n";
        assert_eq!(
            parse_uri_list(raw),
            vec![
                PathBuf::from("/tmp/my photo.png"),
                PathBuf::from("/home/u/note.txt"),
            ]
        );
    }

    #[test]
    fn read_clipboard_command_enforces_byte_limit_and_timeout() {
        #[cfg(windows)]
        {
            let big = read_clipboard_command(
                "cmd",
                &[
                    "/C",
                    "echo aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                ],
                50,
                Duration::from_secs(5),
            );
            let err_msg = big.unwrap_err().to_string();
            assert!(err_msg.contains("byte limit"), "unexpected error: {err_msg}");

            let timeout_res = read_clipboard_command(
                "powershell",
                &["-NoProfile", "-Command", "Start-Sleep -Seconds 5"],
                1024,
                Duration::from_millis(100),
            );
            let t_msg = timeout_res.unwrap_err().to_string();
            assert!(t_msg.contains("timed out"), "unexpected error: {t_msg}");
        }
        #[cfg(unix)]
        {
            let big = read_clipboard_command(
                "sh",
                &["-c", "printf '%200s' ''"],
                50,
                Duration::from_secs(3),
            );
            assert!(big.is_err());
            assert!(big.unwrap_err().to_string().contains("byte limit"));
        }
    }
}
