//! Platform clipboard helper with OSC 52 terminal fallback.

use anyhow::{Context, Result};
use std::time::{Duration, Instant};

const CLIPBOARD_CMD_TIMEOUT: Duration = Duration::from_secs(3);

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

/// Emits an OSC 52 clipboard escape sequence to stdout (for non-TUI synchronous callers).
pub fn emit_osc52(text: &str) -> bool {
    use std::io::IsTerminal;
    if !std::io::stdout().is_terminal() {
        return false;
    }
    let Some(seq) = format_osc52(text) else {
        return false;
    };
    use std::io::Write;
    let mut stdout = std::io::stdout();
    stdout.write_all(seq.as_bytes()).is_ok() && stdout.flush().is_ok()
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

/// Copies `text` to the system clipboard using platform tools with OSC 52 fallback.
pub fn copy_to_clipboard(text: &str) -> Result<()> {
    let err = match copy_to_platform_clipboard(text) {
        Ok(()) => return Ok(()),
        Err(err) => err,
    };

    if !emit_osc52(text) {
        return Err(err).context(
            "Platform clipboard write failed and OSC 52 fallback unavailable (stdout is not a terminal or payload too large)",
        );
    }
    Ok(())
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
    fn test_copy_to_clipboard_does_not_panic() {
        let _ = copy_to_clipboard("test clipboard text");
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
}
