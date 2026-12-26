use crate::core::fs::MAX_DIFF_INPUT_BYTES;
use crate::core::output::truncate_head;

use super::{DiskSnapshot, PreparedUndoOp, MAX_DIFF_BYTES};

pub(super) async fn build_transaction_undo_diff(
    prepared: Vec<PreparedUndoOp>,
) -> Result<String, tokio::task::JoinError> {
    tokio::task::spawn_blocking(move || {
        let push_non_empty = |chunks: &mut Vec<String>, rendered: String| {
            if !rendered.is_empty() {
                chunks.push(rendered);
            }
        };
        let render_utf8_diff = |chunks: &mut Vec<String>,
                                before_bytes: &[u8],
                                after_bytes: &[u8],
                                old_hdr: &str,
                                new_hdr: &str| {
            if before_bytes.len() > MAX_DIFF_INPUT_BYTES
                || after_bytes.len() > MAX_DIFF_INPUT_BYTES
            {
                chunks.push(format!(
                    "--- {old_hdr}\n+++ {new_hdr}\n(file exceeded diff size limit)"
                ));
                return;
            }
            match (
                std::str::from_utf8(before_bytes).ok(),
                std::str::from_utf8(after_bytes).ok(),
            ) {
                (Some(before), Some(after)) => {
                    push_non_empty(
                        chunks,
                        similar::TextDiff::from_lines(before, after)
                            .unified_diff()
                            .context_radius(3)
                            .header(old_hdr, new_hdr)
                            .to_string(),
                    );
                }
                _ => {
                    chunks.push(format!("--- {old_hdr}\n+++ {new_hdr}\n(binary content)"));
                }
            }
        };
        let mut chunks = Vec::with_capacity(prepared.len());
        for item in prepared {
            match item {
                PreparedUndoOp::RestoreExisted {
                    path,
                    pre_bytes,
                    prev_disk,
                    ..
                } => {
                    let header = path.to_string_lossy();
                    match prev_disk {
                        DiskSnapshot::Present(prev) => {
                            render_utf8_diff(&mut chunks, &prev, &pre_bytes, &header, &header);
                        }
                        DiskSnapshot::Absent => {
                            render_utf8_diff(&mut chunks, b"", &pre_bytes, &header, &header);
                        }
                        DiskSnapshot::PresentOversized => {
                            chunks.push(format!(
                                "--- {header}\n(overwrote oversized file with restored content)"
                            ));
                        }
                    }
                }
                PreparedUndoOp::DeleteCreated {
                    path, prev_disk, ..
                } => {
                    let header = path.to_string_lossy();
                    match prev_disk {
                        DiskSnapshot::Present(prev) => {
                            render_utf8_diff(&mut chunks, &prev, b"", &header, &header);
                        }
                        DiskSnapshot::Absent => {
                            chunks.push(format!("--- {header}\n(already absent)"));
                        }
                        DiskSnapshot::PresentOversized => {
                            chunks.push(format!("--- {header}\n(deleted oversized file)"));
                        }
                    }
                }
                PreparedUndoOp::RevertMove {
                    from_path,
                    to_path,
                    pre_bytes,
                    prev_to_disk,
                    ..
                } => {
                    let old_hdr = to_path.to_string_lossy();
                    let new_hdr = from_path.to_string_lossy();
                    match prev_to_disk {
                        DiskSnapshot::Present(prev) => {
                            render_utf8_diff(&mut chunks, &prev, &pre_bytes, &old_hdr, &new_hdr);
                        }
                        DiskSnapshot::Absent => {
                            render_utf8_diff(&mut chunks, b"", &pre_bytes, &old_hdr, &new_hdr);
                        }
                        DiskSnapshot::PresentOversized => {
                            chunks.push(format!(
                                "--- {old_hdr}\n+++ {new_hdr}\n(deleted oversized moved file and restored original)"
                            ));
                        }
                    }
                }
            }
        }
        let combined = chunks.join("\n");
        truncate_head(&combined, MAX_DIFF_BYTES, "\n... [diff truncated]")
    })
    .await
}
