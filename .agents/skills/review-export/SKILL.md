---
name: review-export
description: >-
  Exports either uncommitted changes (`modified_files_dump.txt` +
  `modified_diff_dump.txt`) or bounded `<= 10`-part production-only codebase
  dumps (`mehhcode_dump_parts/`) into UTF-8 (no BOM) `.txt` files for external
  web-model review, returns copyable paths and clickable links, and verifies
  returned review feedback against actual source before editing.
---

# External Review Export & Verification

Export uncommitted changes or full production source cleanly for external LLM review without exceeding web-attachment truncation caps or introducing Windows PowerShell BOM/UTF-16LE issues.

## Steps

1. **Generate UTF-8 (no BOM) dumps** using the bundled helper script:
   - **Uncommitted diff review (default):**
   ```powershell
   python .agents/skills/review-export/scripts/export_review_dumps.py
   ```
   - Writes `modified_files_dump.txt` (every file from `git diff --name-only`, verbatim, separated by `FILE: <path> (<N> lines)` headers) and `modified_diff_dump.txt` (`git diff`) at the repository root, verifies `BOM=False`, and prints exact file counts, output lines, and byte sizes. Do not run follow-up `python -c` verification one-liners.
   - **Full codebase review (bounded multi-part, e.g., when user asks for <= 10 `.txt` parts):**
   ```powershell
   python .agents/skills/review-export/scripts/export_review_dumps.py --full-parts 10
   ```
   - Clears old `.txt` files in `mehhcode_dump_parts/`, collects workspace configs/CI + crate `Cargo.toml` + `src/**/*.rs` (skipping `tests/` / `src/**/tests.rs` and stripping `#[cfg(test)]` / `#[cfg(all(test, ...))]` blocks with line markers via Rust-aware scanning so test code does not bloat attachments), packs crates into `<= N` parts (`mehhcode_part01_*.txt` ..) with a Table of Contents per file under ~10k lines, verifies `BOM=False`, and prints part metrics.
   - Never use PowerShell `>` / `Out-File` / `Set-Content` for these dumps, and never stage/commit generated `.txt` dumps or `mehhcode_dump_parts/`.

2. **Return exact paths immediately** in the reply:
   - Include both raw copyable paths (`D:\Mehhcode\modified_files_dump.txt`, `D:\Mehhcode\modified_diff_dump.txt`) and clickable `file:///` links, along with file count, total lines, and byte sizes.

3. **When the user pastes external review feedback to verify (`kiểm chứng`):**
   - Inspect every cited `file:line`, its surrounding helpers, and caller signatures (sync vs async, existing guards, enum definitions) before agreeing or editing.
   - Report each finding explicitly as **Agree / Partially Agree / Disagree** with exact `file:line` evidence.
   - Wait for confirmation before editing unless the user explicitly asks to fix right away.
