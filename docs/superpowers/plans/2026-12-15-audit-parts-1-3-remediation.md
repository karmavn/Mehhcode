# Audit Parts 1–3 Remediation Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Remediate every codebase-verified critical, important, dead-code, and performance finding from the Parts 1–3 audit across `mehh-sandbox`, `mehh-ai`, `mehh-execpolicy`, `mehh-agent`, and `mehh-tui`, with cross-crate anti-drift parity tests in `mehh-tools`.

**Architecture:** Group fixes into 11 self-contained, independently testable tasks ordered by risk: Critical security/framing/retry/sandbox fixes first (Tasks 1–3), cross-crate security parity & backend/OAuth/schema hardening next (Tasks 4–7), execpolicy/agent/TUI correctness & render optimizations (Tasks 8–9), high-impact zero-clone `Cow::Borrowed` message history optimization (Task 10), and verified dead-code/catalog cleanup plus workspace guardrail verification (Task 11).

**Tech Stack:** Rust workspace (`crates/mehh-sandbox`, `crates/mehh-ai`, `crates/mehh-execpolicy`, `crates/mehh-agent`, `crates/mehh-tui`, `crates/mehh-tools`, `crates/mehh-cli`), Tokio, Reqwest, Regex, Unicode Segmentation, PowerShell 5.1 / `fastsh`.

**Spec:** User-supplied Parts 1–3 audit report, cross-verified against the full Parts 1–10 workspace (`d:\Mehhcode`).

## Verified Triage — Non-Issues & False Positives Excluded

Verified directly against live source files across Parts 1–10 so no unnecessary or harmful edits are made:
- **Mojibake in `mehh-sandbox/src/policy.rs:514` and `mehh-ai/src/oauth.rs:844` — FALSE POSITIVE:** Files contain valid UTF-8 (`∩` and `—`); the audit saw `âˆ©`/`â€”` only due to Windows-1252 decoding of the dump file.
- **OpenAI-compatible providers (`openrouter`, `deepseek`, `groq`, `xai`, `together`, `fireworks`, `cerebras`), `openai.rs:550` (`google/gemini-3` on OpenRouter), `model_discovery.rs:501-503` (`gemini-omni`/`nano-banana` OpenRouter utility-model excludes), and `ABSK`/`bedrock-api-key-` redaction prefixes — INTENTIONAL:** `SCOPE.md:5` explicitly retains `openai-completions` endpoints; `SCOPE.md:15` only pruned native Bedrock/Azure/Google/Mistral/Copilot providers. Redacting Bedrock key shapes is defense-in-depth. Only `"pageToken"` (`model_discovery.rs:1323`) is genuinely dead and is removed in Task 11.

## Global Constraints

- Workspace Clippy denies `unwrap_used`, `expect_used`, `panic`, and `await_holding_lock` in non-test code.
- Never add or bump `Cargo.toml` dependencies (`mehh-sandbox` and `mehh-ai` remain independent leaf crates; cross-crate parity tests live in `mehh-tools`, which already depends on both).
- Never touch unrelated dirty files (`AGENTS.md`, `crates/mehh-mcp/.684d68371f40.lock`, `docs/superpowers/plans/2026-12-14-audit-parts-19-28-remediation.md`).
- Run targeted crate checks only (`cargo check|clippy --no-deps -p <crate>`, `cargo test -p <crate> --lib|--test <file>`); never run `--release` or full-workspace builds.
- Windows PowerShell 5.1 shell: chain with `;`, never `&&`. Prefer `fastsh` MCP for searches/checks.
- Every bug fix follows TDD: write failing test first, verify failure, apply minimal fix, verify pass, commit.

## Review Focus

1. **Chunked framing with extensions, bare `\r`/`\n`, or `u64::MAX - 1` hex size:** `forward_single_http_body` must validate `\r\n`, reject bare `\r` inside chunk headers/extensions (`5;ext=a\rb\r\n`), enforce chunk size bounds and trailer line/byte limits (`64` lines / `16 KiB`) *before* forwarding bytes upstream, and reject bare `\n` payload terminators. (Pinned in Task 1.)
2. **IPv6 special-case compatibility vs fail-closed `2000::/3`:** Both `mehh-ai` and `mehh-sandbox` must allow `::ffff:1.1.1.1` (IPv4-mapped public) and `3ffe::1`, while blocking `2001:4860::5efe:127.0.0.1` (ISATAP), `fd00::5efe:1.1.1.1`, `3fff::1`, `4000::1`, `8000::1`, and NAT64 `64:ff9b::1.1.1.1` (verified no existing `http_safety.rs` test expects NAT64 allowed). (Pinned in Task 4.)
3. **Seatbelt SBPL `#"..."` regex with literal `\`, `\"`, and `\.` in workspace path:** Escaping `\` as `\\\\`, `"` as `\"`, and ERE metacharacters as `\x` must preserve existing `.env` regex tests while preventing `\b` or `\\.` escapes from corrupting POSIX ERE after SBPL string unescaping. (Pinned in Task 6.)
4. **OAuth file-lock contention timeout releases in-process mutex cleanly:** Both `in_process_mutex.lock_owned().await` and the `spawn_blocking` `file.try_lock()` loop must share a single deadline; on timeout, `acquire_file_lock_with_timeout` returns an error without hanging or leaking the in-process `tokio::sync::Mutex` guard. (Pinned in Task 7.)
5. **Editor wrap & filter cache invariants:** `visual_wrap_chunks` must never emit an empty `(0, 0)` chunk (which traps `Up` cursor navigation at chunk 1) and must return `(start_char, end_char, row_indent)`; in `SelectList`/`SettingsList`, checking `(version, items.len(), filter)` prevents out-of-bounds indices if `pub items` length changes directly. (Pinned in Tasks 9.)

---

## File Map

- Modify: `crates/mehh-sandbox/src/net_proxy.rs` — chunked framing overflow/CRLF validation, `ProxyPool` custom `ip_validator` bypass, IPv6 ISATAP blocking.
- Modify: `crates/mehh-ai/src/retry.rs` — non-retryable source-chain check before `is_timeout`/`is_connect`, 250ms `parse_retry_after` floor, unified `TOKEN_SHAPED` prefixes.
- Modify: `crates/mehh-sandbox/src/backend/bwrap.rs` — `--size 1048576` and unconditional `--remount-ro` for `/run` and `proxy_dir`.
- Modify: `crates/mehh-ai/src/http_safety.rs` — fail-closed `2000::/3` IPv6 SSRF parity, unified `has_sensitive_token_prefix`.
- Modify: `crates/mehh-sandbox/src/redact.rs` — unified `STRONG_PREFIXES`, PEM footer trailing delimiter handling.
- Modify: `crates/mehh-ai/src/oauth.rs` — remove `redact_error_body_with_limit` shim, ignore empty `error=` callback param, bounded timeout in `acquire_file_lock`.
- Modify: `crates/mehh-ai/src/anthropic.rs`, `openai.rs`, `openai_responses.rs`, `stream.rs` — import `crate::retry::redact_error_body_with_limit` directly (and clean up dead `ToolCallArgumentsStream` partial-arg branches across the three providers in Task 11).
- Modify: `crates/mehh-ai/src/model_discovery.rs` — reuse `crate::retry::read_error_body_bytes_capped` in `read_error_snippet`, remove dead `"pageToken"`.
- Create: `crates/mehh-tools/tests/cross_crate_security_parity.rs` — cross-crate IPv6 SSRF and secret-prefix parity guardrails between `mehh-ai` and `mehh-sandbox`.
- Modify: `crates/mehh-sandbox/src/backend/seatbelt.rs` — fix `escape_posix_ere` SBPL `\\` double-escape, delete dead `ProfileGuard`.
- Modify: `crates/mehh-sandbox/src/backend/windows.rs` — extract `find_token_group` in-place helper to halve `unsafe` `GetTokenInformation(TOKEN_GROUPS)` code without allocating `Vec<(String, Dword)>`.
- Modify: `crates/mehh-sandbox/src/process_tree.rs` — align Windows `kill_process_tree` doc comment with PID-reuse `child.id() == Some(p)` guard.
- Modify: `crates/mehh-ai/src/validation.rs` — root `$ref`/`allOf`/`anyOf`/`oneOf` validation in `validate_tool_arguments`, bounded/cached `pattern` regex compiler.
- Modify: `crates/mehh-execpolicy/src/lib.rs` — shared `is_non_executable_command_head` for PowerShell `.` fast-path parity, `PosixCaseTracker` method usage in `collect_balanced_parens`.
- Modify: `crates/mehh-agent/src/agent_loop.rs`, `crates/mehh-agent/src/agent.rs` — `owned.insert(...)` removing `unreachable!()`, monotonic `next_listener_id`.
- Modify: `crates/mehh-tui/src/components/editor.rs` — align `visual_wrap_chunks` with `wrap_text_with_ansi` (CJK + prefix before long word), reset `history_idx`/`history_draft` on Ctrl+R accept.
- Modify: `crates/mehh-tui/src/ansi.rs` — `tracker_dirty: bool` guard avoiding per-grapheme `AnsiCodeTracker` clones in `slice_by_column_with_width`.
- Create: `crates/mehh-tui/src/components/filter_cache.rs` — shared `ListFilterCache` helper.
- Modify: `crates/mehh-tui/src/components/mod.rs`, `basic.rs`, `settings_list.rs` — migrate both lists to `ListFilterCache` + `items_version: u64` + borrowed slice lookups.
- Modify: `crates/mehh-ai/src/transform_messages.rs` — remove `tr.details.is_some()` check from `needs_transform` to unlock zero-clone `Cow::Borrowed`.
- Modify: `crates/mehh-ai/src/streaming_json.rs` (plus lockstep callers in `anthropic.rs`, `openai.rs`, `openai_responses.rs`) — remove dead `StreamingJsonParser`, simplify `ToolCallArgumentsStream` to `new`/`push`/`replace`/`text`/`finish`, delete dead partial-arg branches in providers.
- Modify: `crates/mehh-ai/src/catalog.rs` — deduplicate 8 `openai-responses` catalog entries and expose `canonical_catalog_provider`.
- Modify: `crates/mehh-ai/src/model_discovery.rs`, `crates/mehh-coding-agent/src/models_config.rs` — wire `canonical_catalog_provider` across `enrich_discovered_model_indexed`, `catalog_index`, and `ModelRegistry::resolve_exact`/`resolve`.

---

### Task 1: Fix Chunked Framing Overflow/Smuggling & `ProxyPool` `ip_validator` Leak (`mehh-sandbox`)

**Files:**
- Modify: `crates/mehh-sandbox/src/net_proxy.rs:776-815, 1413-1470`
- Test: `crates/mehh-sandbox/src/net_proxy.rs` (`#[cfg(test)] mod tests`)

**Interfaces:**
- Modifies `forward_single_http_body` (private async fn) and `ProxyPool::acquire` (existing public signature unchanged).
- Adds `const MAX_HTTP_CHUNK_BYTES: u64 = 64 * 1024 * 1024;`, `const MAX_HTTP_TRAILER_LINES: usize = 64;`, and `const MAX_HTTP_TRAILER_BYTES: usize = 16 * 1024;`.

- [ ] **Step 1: Write failing unit tests in `crates/mehh-sandbox/src/net_proxy.rs`**

Add tests in `net_proxy.rs`'s test module:
1. `forward_chunked_rejects_overflow_size_and_does_not_forward_smuggled_request`: feeds `b"fffffffffffffffe\r\nGET /smuggled HTTP/1.1\r\n\r\n"` to `forward_single_http_body(..., RequestBodyFraming::Chunked)` and asserts `Err(_)` and that the upstream buffer is empty (nothing forwarded before validation).
2. `forward_chunked_rejects_oversized_chunk_bare_cr_bare_lf_and_excessive_trailers`:
   - feeds `b"4000001\r\n..."` (`64 MiB + 1`) -> asserts `Err(_)`.
   - feeds `b"+5\r\nhello\r\n0\r\n\r\n"` (leading `+`) and `b" 5\r\nhello\r\n0\r\n\r\n"` (leading space) -> asserts `Err(_)`.
   - feeds `b"5;ext=a\rb\r\nhello\r\n0\r\n\r\n"` (bare `\r` inside chunk header/extension) -> asserts `Err(_)`.
   - feeds `b"5\r\nhello\n0\r\n\r\n"` (bare `\n` after payload) -> asserts `Err("Malformed chunked terminator")`.
   - feeds `b"5\nhello\r\n0\r\n\r\n"` (bare `\n` on chunk header) -> asserts `Err(_)`.
   - feeds `0\r\n` followed by `64` trailer lines -> `Ok(())`; `65` trailer lines (`X-T: 1\r\n` * 65) and separately a trailer exceeding `16 KiB` -> asserts `Err(_)`.
   - feeds valid `b"5;ext=1\r\nhello\r\n0\r\n\r\n"` -> asserts `Ok(())` and upstream received exact bytes.
3. `proxy_pool_does_not_reuse_proxy_with_custom_ip_validator`:
   - Acquires a lease from `ProxyPool::new()` with `ip_validator: Some(Arc::new(|_| true))`, drops it, and asserts `format!("{pool:?}").contains("has_parked_proxy: false")` (custom-validator proxy is never parked, avoiding flaky ephemeral port comparison).
   - Verifies behavioral isolation: a proxy parked under default policy is NOT handed to a subsequent `ip_validator: Some(...)` caller, and validator 1 allowing an IP vs validator 2 denying it produces distinct outcomes.

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test -p mehh-sandbox --lib net_proxy::tests::forward_chunked` and `cargo test -p mehh-sandbox --lib net_proxy::tests::proxy_pool_does_not_reuse_proxy_with_custom_ip_validator`
Expected: FAIL (panic/overflow or accepted `+5`/leading space/bare `\n`/`\r`/unbounded trailers; custom-validator proxy gets parked in `pool.slot`).

- [ ] **Step 3: Implement chunked framing fix and ephemeral `ip_validator` path in `crates/mehh-sandbox/src/net_proxy.rs`**

1. In `forward_single_http_body` (`RequestBodyFraming::Chunked` branch):
   - Require `size_line.ends_with(b"\r\n")` AND `!size_line[..size_line.len() - 2].contains(&b'\r')` (reject bare `\n` and embedded bare `\r`).
   - On `size_text.split(';').next().unwrap_or("")`, trim ONLY trailing BWS with `.trim_end_matches([' ', '\t'])` (no `.trim()`, rejecting leading whitespace), require `!hex_part.is_empty() && hex_part.bytes().all(|b| b.is_ascii_hexdigit())` (rejecting leading `+`), then parse `chunk_len = u64::from_str_radix(hex_part, 16)` (rejecting `chunk_len > MAX_HTTP_CHUNK_BYTES`) *before* calling `upstream.write_all(&size_line)`.
   - When `chunk_len == 0`: track `trailer_lines` and `trailer_bytes`, read trailer lines via `read_line_crlf(4096)`, enforce `trailer.ends_with(b"\r\n") && !trailer[..trailer.len() - 2].contains(&b'\r')` and `trailer_bytes += trailer.len(); trailer_bytes <= MAX_HTTP_TRAILER_BYTES`; if `trailer == b"\r\n"` forward `trailer` and `break` **before** incrementing `trailer_lines` (so 64 real trailer lines are allowed and the 65th fails `trailer_lines >= MAX_HTTP_TRAILER_LINES`), then reject non-empty `reader.remaining_prefix()`.
   - When `chunk_len > 0`: loop reading exact `rem: u64 = chunk_len` payload bytes into `buf` and writing to `upstream`. Then read exact 2 terminator bytes into `let mut crlf = [0u8; 2];` (looping on `read_more` until 2 bytes read, returning `Err("Truncated chunked payload")` on EOF), verify `crlf == *b"\r\n"` (returning `Err("Malformed chunked terminator")` otherwise), then `upstream.write_all(&crlf).await`.
2. In `ProxyPool::acquire`:
   - Validate policy via `let key = ProxyPolicyKey::from_config_and_policy(cfg, &policy)?;`.
   - If `policy.ip_validator.is_some()`, skip `self.slot` lookup entirely, start a fresh proxy via `SandboxNetworkProxy::start_for_sandbox(cfg, policy, unix_prefix).await?`, and return `Ok(PooledProxyLease::ephemeral(proxy))`.

- [ ] **Step 4: Run tests and Clippy to verify**

Run: `cargo test -p mehh-sandbox --lib net_proxy`; `cargo clippy --no-deps -p mehh-sandbox`
Expected: PASS with 0 warnings.

- [ ] **Step 5: Commit**

```bash
git add crates/mehh-sandbox/src/net_proxy.rs
git commit -m "fix(sandbox): prevent chunked framing overflow/smuggling and ProxyPool ip_validator leak"
```

---

### Task 2: Fix TLS/SSRF Non-Retryable Ordering & `Retry-After: 0` Floor (`mehh-ai`)

**Files:**
- Modify: `crates/mehh-ai/src/retry.rs:171-204, 344-380, 590-665`
- Test: `crates/mehh-ai/src/retry.rs` (`#[cfg(test)] mod tests`)

**Interfaces:**
- `pub fn parse_retry_after(headers: &HeaderMap) -> Option<Duration>` — now enforces `MIN_RETRY_AFTER_DELAY = Duration::from_millis(250)`.
- `fn is_retryable_transport_error(err: &reqwest::Error) -> bool` — private, unchanged signature.

- [ ] **Step 1: Write failing tests in `crates/mehh-ai/src/retry.rs`**

Add/update tests:
1. `is_retryable_transport_error_rejects_ssrf_blocked_and_tls_even_when_is_connect`:
   - Build a `reqwest::Client` using `crate::http_safety::SafeDnsResolver` (with `DnsPolicy::PublicOnly`) and send requests to hostnames `http://localhost:9/` (triggers `http_safety.rs:44` `"Local or internal hostname blocked: 'localhost'"`) and `http://metadata.google.internal/` (triggers `http_safety.rs:41` `"Blocked cloud metadata hostname: 'metadata.google.internal'"`) — do NOT use an IP literal like `127.0.0.1`, which bypasses `reqwest`'s DNS resolver — and assert `!is_retryable_transport_error(&err)` for both.
   - Trigger a real `rustls` error against a local TCP listener that replies `b"HTTP/1.1 400 Bad Request\r\n\r\n"` to a TLS ClientHello over `https://127.0.0.1:<port>/`: assert `!is_retryable_transport_error(&err)` (inspecting the actual `rustls` error source chain so no `rustls` corrupt-message/handshake wording slips through).
2. `parse_retry_after_enforces_minimum_delay_floor`:
   - `retry-after: 0` -> `Some(Duration::from_millis(250))`
   - `retry-after-ms: 0` and `retry-after-ms: 50` -> `Some(Duration::from_millis(250))`
   - `retry-after: 0.0` -> `Some(Duration::from_millis(250))`
   - Past HTTP-date (`Wed, 21 Oct 2015 07:28:00 GMT`) -> `Some(Duration::from_millis(250))`
   - Update existing assertions at `retry.rs:598` and `retry.rs:651` from `Duration::from_secs(0)` to `Duration::from_millis(250)`.

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test -p mehh-ai --lib retry::tests::is_retryable_transport_error_rejects_ssrf` and `cargo test -p mehh-ai --lib retry::tests::parse_retry_after`
Expected: FAIL (`is_retryable_transport_error` returns `true` for blocked/TLS errors; `parse_retry_after` returns `0s`).

- [ ] **Step 3: Fix `is_retryable_transport_error` and `parse_retry_after` in `crates/mehh-ai/src/retry.rs`**

1. Extract a shared helper `fn is_non_retryable_transport_message(src_lower: &str) -> bool` matching `"tls"`, `"certificate"`, `"corrupt message"`, `"handshake"`, `"invalid contenttype"`, `"unexpected message"`, `"inappropriate message"`, `"peer is incompatible"`, `"peer misbehaved"`, `"bad certificate"`, `"unrecognized name"`, `"protocol version"`, `"blocked "`, `"blocked:"`, `"invalid url"`, and `"decode"`. Use it in both `is_retryable_transport_message` (`retry.rs:318-326`) and `is_retryable_transport_error` (`retry.rs:344-380`).
2. In `is_retryable_transport_error`:
   - Keep `if err.is_builder() { return false; }`.
   - First pass over the entire error source chain (`let mut source: Option<&(dyn std::error::Error + 'static)> = Some(err);`): if `is_non_retryable_transport_message(&cur.to_string().to_ascii_lowercase())`, immediately `return false;`.
   - Only after the full source chain is clean, check `if err.is_timeout() || err.is_connect() { return true; }`.
   - Second pass over the source chain checking retryable `std::io::ErrorKind` (`ConnectionReset | ConnectionAborted | BrokenPipe | UnexpectedEof | TimedOut`) and `is_retryable_transport_message(&src_lower)`.
3. In `parse_retry_after`:
   - Define `const MIN_RETRY_AFTER_DELAY: Duration = Duration::from_millis(250);` alongside `MAX_RETRY_DELAY`.
   - Clamp every parsed `Duration` with `.clamp(MIN_RETRY_AFTER_DELAY, MAX_RETRY_DELAY)` (covers `retry-after-ms`, integer `retry-after`, float `retry-after`, and HTTP-date).

- [ ] **Step 4: Run tests and Clippy to verify**

Run: `cargo test -p mehh-ai --lib retry`; `cargo clippy --no-deps -p mehh-ai`
Expected: PASS with 0 warnings.

- [ ] **Step 5: Commit**

```bash
git add crates/mehh-ai/src/retry.rs
git commit -m "fix(ai): check non-retryable TLS/SSRF errors before is_connect and clamp Retry-After floor"
```

---

### Task 3: Bound `/run` & `proxy_dir` Tmpfs Sizes and Always Remount Read-Only (`mehh-sandbox`)

**Files:**
- Modify: `crates/mehh-sandbox/src/backend/bwrap.rs:149-157, 248-295`
- Test: `crates/mehh-sandbox/src/lib.rs` (existing bwrap arg unit tests)

**Interfaces:**
- `pub(crate) fn linux_wrapper_args_with_wsl_drives(...) -> Vec<String>` — unchanged signature.
- Adds `const SMALL_TMPFS_SIZE_BYTES: &str = "1048576";`.

- [ ] **Step 1: Write failing unit test in `crates/mehh-sandbox/src/lib.rs`**

Add `bwrap_workspace_write_allowlist_bounds_and_remounts_run_and_proxy_dir_ro`:
- Construct a `SandboxPlan` with `SandboxPolicy::WorkspaceWrite`, `NetworkMode::Allowlist`, `proxy_uds_path: Some("/tmp/host-proxy.sock")`, `bridge_exe: Some("/usr/local/bin/mehh")`, and call `backend::bwrap::linux_wrapper_args_with_wsl_drives(&plan, &prepared, &[])`.
- Assert the generated `args` contain adjacent slices:
  - `["--size", "1048576", "--tmpfs", "/run"]`
  - `["--size", "1048576", "--tmpfs", "/run/mehh-sandbox"]`
  - `["--remount-ro", "/run/mehh-sandbox"]` appearing *after* `["--bind", "/tmp/host-proxy.sock", "/run/mehh-sandbox/proxy.sock"]`
  - `["--remount-ro", "/run"]` appearing *after* `["--remount-ro", "/run/mehh-sandbox"]`
  - Does NOT contain `["--remount-ro", "/tmp"]` (since `WorkspaceWrite` keeps `/tmp` writable with `--size 536870912`).
- Also test `SandboxPolicy::ReadOnly` + `NetworkMode::Allowlist` with `bridge_exe: Some("/tmp/test-mehh")`: assert `["--ro-bind", "/tmp/test-mehh", "/tmp/test-mehh"]` appears *before* `["--remount-ro", "/tmp"]`.
- Before editing `bwrap.rs`, grep existing `bwrap` assertions in `crates/mehh-sandbox/src/lib.rs` (lines `1171-1190`, `1724-1740`, `2207-2208`, `2499`, `2726-2755`) and adjust any slice-position check affected by inserting `--size 1048576` or deferring `--remount-ro /tmp` past `bridge_exe`.

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p mehh-sandbox --lib bwrap_workspace_write_allowlist_bounds_and_remounts_run_and_proxy_dir_ro`
Expected: FAIL (missing `--size 1048576` and missing `--remount-ro` in `WorkspaceWrite`).

- [ ] **Step 3: Update `linux_wrapper_args_with_wsl_drives` in `crates/mehh-sandbox/src/backend/bwrap.rs`**

1. Before `--tmpfs /run` (when `mounted_run_tmpfs`), push `"--size"` and `SMALL_TMPFS_SIZE_BYTES` (`"1048576"`).
2. Before `--tmpfs <proxy_dir>`, push `"--size"` and `SMALL_TMPFS_SIZE_BYTES`.
3. After `--bind <uds> <proxy_sock>` and the `bridge_exe` `--ro-bind`, ALWAYS push:
   - `"--remount-ro"`, `proxy_dir`
   - if `mounted_run_tmpfs`: `"--remount-ro"`, `"/run"`
   (regardless of `writable_cwd`).
4. Move `if !writable_cwd && !host_binds_tmp { args.push("--remount-ro"); args.push("/tmp"); }` right after `bridge_exe`'s `--ro-bind` (alongside `proxy_dir`, `/run`, and `masked_wsl_drives` remount-ro) so a `bridge_exe` binary located under `/tmp` can be bound before `/tmp` is remounted read-only.

- [ ] **Step 4: Run tests and Clippy to verify**

Run: `cargo test -p mehh-sandbox --lib bwrap`; `cargo clippy --no-deps -p mehh-sandbox`
Expected: PASS with 0 warnings.

- [ ] **Step 5: Commit**

```bash
git add crates/mehh-sandbox/src/backend/bwrap.rs crates/mehh-sandbox/src/lib.rs
git commit -m "fix(sandbox): cap /run and proxy_dir tmpfs size and always remount read-only in bwrap"
```

---

### Task 4: Unify Fail-Closed IPv6 Anti-SSRF (`2000::/3` + ISATAP) Across `mehh-sandbox` & `mehh-ai`

**Files:**
- Modify: `crates/mehh-sandbox/src/net_proxy.rs:68-89`
- Modify: `crates/mehh-ai/src/http_safety.rs:233-262`
- Create: `crates/mehh-tools/tests/cross_crate_security_parity.rs`

**Interfaces:**
- `mehh_sandbox::default_public_ip_allowed(ip: IpAddr) -> bool`
- `mehh_ai::http_safety::is_private_or_local_ip(ip: IpAddr) -> bool`
- Invariant: for every `ip: IpAddr`, `!is_private_or_local_ip(ip) == default_public_ip_allowed(ip)`.

- [ ] **Step 1: Write failing unit tests & cross-crate parity test**

1. In `crates/mehh-sandbox/src/net_proxy.rs`: add `default_public_ip_blocks_isatap_inside_global_unicast` asserting `!default_public_ip_allowed("2001:4860::5efe:127.0.0.1".parse().unwrap())` and `!default_public_ip_allowed("2001:4860::5efe:169.254.169.254".parse().unwrap())` and `!default_public_ip_allowed("2001:4860::0200:5efe:10.0.0.1".parse().unwrap())`.
2. In `crates/mehh-ai/src/http_safety.rs`: add `is_private_or_local_ip_blocks_non_global_unicast_reserved_ipv6` asserting `is_private_or_local_ip` returns `true` for `4000::1`, `8000::1`, `c000::1`, `0200::1`, `2001:10::1` (ORCHIDv1), while keeping `::ffff:1.1.1.1`, `3ffe::1`, and `2606:4700:4700::1111` as `false` (allowed).
3. Create `crates/mehh-tools/tests/cross_crate_security_parity.rs` with `ipv6_and_ipv4_ssrf_classification_matches_between_ai_and_sandbox` testing a matrix of >=25 IPv4 & IPv6 addresses (public, loopback, RFC1918, CGNAT, link-local, metadata, `::ffff:1.1.1.1`, `::ffff:127.0.0.1`, `::1`, `::`, NAT64 `64:ff9b::1.1.1.1`, local NAT64 `64:ff9b:1::1`, 6to4 `2002:0101:0101::1`, Teredo `2001:0000::1`, ORCHIDv1 `2001:10::1`, ORCHIDv2 `2001:20::1`, benchmark `2001:2::1`, doc `2001:db8::1`, RFC9637 `3fff::1`, `3ffe::1`, ISATAP `2001:4860::5efe:127.0.0.1`, ISATAP `2001:4860::5efe:1.1.1.1`, ULA `fc00::1`, unassigned `4000::1`, `8000::1`, public `2606:4700:4700::1111`), asserting `!mehh_ai::http_safety::is_private_or_local_ip(ip) == mehh_sandbox::default_public_ip_allowed(ip)` for every entry.

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test -p mehh-tools --test cross_crate_security_parity`
Expected: FAIL (ISATAP allowed by `mehh-sandbox`; reserved ranges `4000::1`/`8000::1` and `2001:10::1` allowed by `mehh-ai`).

- [ ] **Step 3: Align `is_public_ipv6` and `is_private_or_local_ip`**

1. In `crates/mehh-sandbox/src/net_proxy.rs::is_public_ipv6`: add `let is_isatap = (seg[4] & 0xfcff) == 0 && seg[5] == 0x5efe;` and include `|| is_isatap` in the blocked disjunction.
2. In `crates/mehh-ai/src/http_safety.rs::is_private_or_local_ip` (`IpAddr::V6(v6)` arm):
   - First check `if let Some(v4) = v6.to_ipv4_mapped() { return is_private_or_local_ip(IpAddr::V4(v4)); }` (preserves `::ffff:1.1.1.1` allowed and `::ffff:127.0.0.1` blocked).
   - Fail-closed allowlist: `let segs = v6.segments(); if (segs[0] & 0xe000) != 0x2000 { return true; }`.
   - Within `2000::/3`, return `true` for Teredo (`2001:0000::/32`), Benchmarking (`2001:0002:0000::/48`), ORCHIDv1 & ORCHIDv2 (`2001:0010::/28` and `2001:0020::/28`), Documentation (`2001:0db8::/32`), 6to4 (`2002::/16`), RFC 9637 Documentation (`3fff:0000::/20`), and ISATAP (`(segs[4] & 0xfcff) == 0 && segs[5] == 0x5efe`).
   - Keep `is_always_blocked_ip` / `embedded_v4_from_v6` untouched so `AllowPrivate` still blocks metadata IPv4 embeddings.
   - Note: Switching `is_private_or_local_ip` to fail-closed `2000::/3` intentionally blocks NAT64 `64:ff9b::1.1.1.1` (matching `mehh-sandbox`); existing `http_safety.rs:771-812` tests only expect private/metadata NAT64 addresses to be blocked.

- [ ] **Step 4: Run all affected tests and Clippy**

Run: `cargo test -p mehh-sandbox --lib net_proxy`; `cargo test -p mehh-ai --lib http_safety`; `cargo test -p mehh-tools --test cross_crate_security_parity`; `cargo clippy --no-deps -p mehh-sandbox -p mehh-ai`
Expected: PASS with 0 warnings.

- [ ] **Step 5: Commit**

```bash
git add crates/mehh-sandbox/src/net_proxy.rs crates/mehh-ai/src/http_safety.rs crates/mehh-tools/tests/cross_crate_security_parity.rs
git commit -m "fix(security): unify fail-closed IPv6 2000::/3 and ISATAP SSRF checks with cross-crate parity test"
```

---

### Task 5: Unify Secret Redaction Prefixes, PEM Footer Delimiters, Shim Removal & Error-Snippet Reuse

**Files:**
- Modify: `crates/mehh-sandbox/src/redact.rs:264-282, 319-346`
- Modify: `crates/mehh-ai/src/retry.rs:240-247`
- Modify: `crates/mehh-ai/src/http_safety.rs:541-586`
- Modify: `crates/mehh-ai/src/oauth.rs:205-212`
- Modify: `crates/mehh-ai/src/anthropic.rs:5`, `crates/mehh-ai/src/openai.rs:6`, `crates/mehh-ai/src/openai_responses.rs`, `crates/mehh-ai/src/stream.rs:9` (note `sse_driver.rs:9` already imports from `crate::retry`)
- Modify: `crates/mehh-ai/src/model_discovery.rs:973-990`
- Modify: `crates/mehh-tools/tests/cross_crate_security_parity.rs`

**Interfaces:**
- Removes `crate::oauth::redact_error_body_with_limit` re-export; callers use `crate::retry::redact_error_body_with_limit`.
- `mehh_ai::model_discovery::read_error_snippet` delegates body reading to `crate::retry::read_error_body_bytes_capped(resp).await`.

- [ ] **Step 1: Write failing unit tests & cross-crate secret-prefix parity test**

1. In `crates/mehh-sandbox/src/redact.rs`:
   - Add `redact_pem_block_swallows_footer_with_trailing_json_quote_and_comma`: input containing a multiline PEM block ending with `-----END PRIVATE KEY-----",` asserts the output contains NO `-----END PRIVATE KEY-----` while preserving the trailing `",`.
   - Add `redact_covers_ai_provider_prefixes`: tests `xai-` (8+ suffix chars), `fw_`, `csk-`, `pplx-`, plus Bedrock tokens containing Base64 `+`, `/`, and `=` characters (`ABSKabc+def/ghi=123456` and `bedrock-api-key-abc+def/ghi=1234`), asserting the ENTIRE token (including suffix after `+`/`/`/`=`) is redacted with no leaked tail.
2. In `crates/mehh-ai/src/retry.rs`: add `redact_error_body_covers_all_secret_token_prefixes` covering the full unified table (~36 prefixes across all three modules, not just the 15 newly added ones), since `cross_crate_security_parity.rs` cannot call `pub(crate) fn redact_error_body_with_limit`.
3. In `crates/mehh-tools/tests/cross_crate_security_parity.rs`: add `secret_prefix_redaction_matches_between_ai_and_sandbox` using `reqwest::Url::parse(...)` (not `url::Url`, which is not a direct dep of `mehh-tools`), iterating over one canonical table of sample tokens satisfying the strictest min-length & charset of all 3 modules (`sk-ant-`, `sk-proj-`, `sk_live_`, `rk_live_`, `whsec_`, `github_pat_`, `ghp_`, `gho_`, `ghu_`, `ghs_`, `ghr_`, `glpat-`, `gloas-`, `glrt-`, `npm_` alnum >=24, `pypi-`, `dop_v1_` hex >=32, `doo_v1_` hex >=32, `SG.<16>.<16>`, `xoxb-`, `xoxp-`, `xoxs-`, `xoxa-`, `AIza` >=28, `ya29.` >=20, `hf_` >=20, `gsk_` >=20, `xai-`, `fw_`, `csk-`, `pplx-`, `AKIA`, `ASIA`, `ABSK` with `+`/`/`/`=`, `bedrock-api-key-` with `+`/`/`/`=`, `eyJ` JWT) and asserting BOTH:
   - `let (redacted, summary) = mehh_sandbox::redact_secrets(token); assert!(summary.count > 0); assert_eq!(redacted, expected_placeholder);` (`"[REDACTED:jwt]"` for `eyJ`, `"[REDACTED:api_key]"` for the rest)
   - `mehh_ai::http_safety::url_contains_potential_secret(&reqwest::Url::parse(&format!("https://example.com/{token}")).unwrap())` — and for Bedrock tokens containing `/`, test them as percent-encoded query values (`?k=...`) so `reqwest::Url` does not split the token across two path segments.
   Also assert non-secret path `https://example.com/SG.pdf` is NOT flagged by `url_contains_potential_secret`.

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test -p mehh-sandbox --lib redact::tests::redact_pem_block_swallows_footer`; `cargo test -p mehh-tools --test cross_crate_security_parity secret_prefix`
Expected: FAIL on missing prefixes, truncated Base64 Bedrock tokens, and PEM footer with `",`.

- [ ] **Step 3: Unify prefixes, fix PEM footer, remove `oauth` shim, and reuse `read_error_body_bytes_capped`**

1. `crates/mehh-sandbox/src/redact.rs`:
   - Add `("xai-", 8)`, `("fw_", 12)`, `("csk-", 12)`, `("pplx-", 12)` to `STRONG_PREFIXES` (unifying `xai-` min suffix to `8` across `redact.rs` and `retry.rs`).
   - Do NOT put `ABSK` or `bedrock-api-key-` in `STRONG_PREFIXES` (whose `is_token_char` stops at `+`/`/`/`=`). Instead, add a dedicated Base64-token branch in `try_match_prefixed_key` scanning `is_token_char(b) || matches!(b, b'+' | b'/' | b'=')` for `("ABSK", 16)` and `("bedrock-api-key-", 12)`, and set `table[b'b' as usize] = true;` in `FAST_PREFIX_BYTES` (`b'A'` is already set).
   - In `try_match_pem_block` (line 270): replace `after.trim().is_empty()` with `after.trim().is_empty() || after.bytes().next().is_some_and(|b| matches!(b, b'"' | b'\'' | b',' | b';' | b')' | b']' | b'}' | b'\\' | b' ' | b'\t'))` so `scan_end = cur + rel + end_marker.len()` consumes the footer line marker without eating surrounding JSON punctuation.
2. `crates/mehh-ai/src/retry.rs`:
   - Extend `TOKEN_SHAPED` regex to include `\bglpat-[A-Za-z0-9_-]{16,}`, `\bgloas-[A-Za-z0-9_-]{16,}`, `\bglrt-[A-Za-z0-9_-]{16,}`, `\bnpm_[A-Za-z0-9]{24,}`, `\bpypi-[A-Za-z0-9_-]{32,}`, `\bdop_v1_[0-9a-fA-F]{32,}`, `\bdoo_v1_[0-9a-fA-F]{32,}`, `\bSG\.[A-Za-z0-9_-]{16,}\.[A-Za-z0-9_-]{16,}`, `\bwhsec_[A-Za-z0-9_-]{16,}`, `\b[sr]k_live_[A-Za-z0-9_-]{16,}`, `\bxox[bpsa]-[A-Za-z0-9_-]{15,}`.
3. `crates/mehh-ai/src/http_safety.rs`:
   - Update `has_sensitive_token_prefix` (matching on `candidate.as_bytes().first()`): add new match arms `b'r'` (`rk_live_`), `b'w'` (`whsec_`), `b'n'` (`npm_`), `b'd'` (`dop_v1_`, `doo_v1_`), and `b'S'` (tightened SendGrid check `candidate.starts_with("SG.") && candidate.len() >= 36 && candidate[3..].contains('.')`, preventing false positives on `/SG.pdf`), alongside extending existing `b's'` (`sk_live_`), `b'g'` (`glpat-`, `gloas-`, `glrt-`), and `b'p'` (`pypi-`) arms.
4. `crates/mehh-ai/src/oauth.rs` & callers:
   - Delete `pub(crate) use crate::retry::redact_error_body_with_limit;` (`oauth.rs:206-207`) and change `oauth.rs:211`, `anthropic.rs`, `openai.rs`, `openai_responses.rs`, `stream.rs:9`, and `model_discovery.rs` to import/call `crate::retry::redact_error_body_with_limit` directly.
5. `crates/mehh-ai/src/model_discovery.rs`:
   - Replace manual chunk loop in `read_error_snippet` with `let raw = crate::retry::read_error_body_bytes_capped(resp).await; crate::retry::redact_error_body_with_limit(&raw, secrets, MAX_DISCOVERY_ERROR_CHARS)` (remove now-unused `MAX_DISCOVERY_ERROR_BYTES` if no other references remain).

- [ ] **Step 4: Run tests and Clippy**

Run: `cargo test -p mehh-sandbox --lib redact`; `cargo test -p mehh-ai --lib retry`; `cargo test -p mehh-ai --lib http_safety`; `cargo test -p mehh-ai --lib model_discovery`; `cargo test -p mehh-tools --test cross_crate_security_parity`; `cargo clippy --no-deps -p mehh-sandbox -p mehh-ai`
Expected: PASS with 0 warnings.

- [ ] **Step 5: Commit**

```bash
git add crates/mehh-sandbox/src/redact.rs crates/mehh-ai/src/retry.rs crates/mehh-ai/src/http_safety.rs crates/mehh-ai/src/oauth.rs crates/mehh-ai/src/anthropic.rs crates/mehh-ai/src/openai.rs crates/mehh-ai/src/openai_responses.rs crates/mehh-ai/src/stream.rs crates/mehh-ai/src/model_discovery.rs crates/mehh-tools/tests/cross_crate_security_parity.rs
git commit -m "fix(security): unify secret redaction prefixes, fix PEM footer, remove oauth shim, reuse error reader"
```

---

### Task 6: Seatbelt ERE Double-Escape & Dead `ProfileGuard`, Windows `find_token_group` Dedup, `process_tree` Doc Alignment (`mehh-sandbox`)

**Files:**
- Modify: `crates/mehh-sandbox/src/backend/seatbelt.rs:72-82, 150-178`
- Modify: `crates/mehh-sandbox/src/lib.rs:283, 457-472`
- Modify: `crates/mehh-sandbox/src/backend/windows.rs:586-665`
- Modify: `crates/mehh-sandbox/src/process_tree.rs:177-190`
- Test: `crates/mehh-sandbox/src/lib.rs` and `crates/mehh-sandbox/src/backend/windows.rs`

**Interfaces:**
- Removes dead `pub(crate) struct ProfileGuard` (and its dead import/test in `lib.rs`).
- Widens `escape_posix_ere` in `seatbelt.rs:151` from private `fn` to `pub(crate) fn`.
- Adds internal Windows helper `fn find_token_group<T>(token: Handle, mut pred: impl FnMut(*mut c_void, Dword) -> Option<T>) -> Option<T>`.

- [ ] **Step 1: Write failing Seatbelt escaping test in `crates/mehh-sandbox/src/lib.rs`**

Add `seatbelt_escape_posix_ere_double_escapes_backslashes_for_sbpl`:
- Verify `escape_posix_ere(r"/tmp/a\b")` produces `r"/tmp/a\\\\b"` (4 backslashes so SBPL `#"..."` unescapes to `\\` for POSIX ERE literal `\`).
- Verify `escape_posix_ere(r#"/tmp/a"b"#)` produces `r#"/tmp/a\"b"#`.
- Verify `escape_posix_ere(r"/tmp/a\.b")` produces `r"/tmp/a\\\\\.b"` (literal `\` followed by literal `.`).
- Verify existing `lib.rs:2127` test for `.env` regex stays unchanged and green.

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p mehh-sandbox --lib seatbelt_escape_posix_ere_double_escapes_backslashes_for_sbpl`
Expected: FAIL (returns `\\` instead of `\\\\`).

- [ ] **Step 3: Apply Seatbelt, Windows, and `process_tree` changes**

1. `crates/mehh-sandbox/src/backend/seatbelt.rs` & `crates/mehh-sandbox/src/lib.rs`:
   - Delete dead `ProfileGuard` struct and its `Drop` impl (`seatbelt.rs:72-81`; keep `PROFILE_COUNTER`, which is used on lines 92 & 123). Also delete the `ProfileGuard` import at `lib.rs:283` and the dead test `profile_guard_removes_profile_on_drop` at `lib.rs:457-472` so `lib.rs` compiles cleanly.
   - Change `fn escape_posix_ere` (`seatbelt.rs:151`) to `pub(crate) fn escape_posix_ere`, and handle `'\\'` -> `out.push_str("\\\\\\\\")`, `'"'` -> `out.push_str("\\\"")`, and ERE metacharacters `'.' | '^' | '$' | '*' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|'` -> `out.push('\\'); out.push(ch);`.
2. `crates/mehh-sandbox/src/backend/windows.rs`:
   - Extract `fn find_token_group<T>(token: Handle, mut pred: impl FnMut(*mut c_void, Dword) -> Option<T>) -> Option<T>` containing the single `unsafe` `GetTokenInformation(TOKEN_GROUPS)` size-query + aligned `vec![0u64; words]` read + `SidAndAttributes` loop invoking `pred(entry.sid, entry.attributes)` in place (returning early on `Some`, avoiding allocating a `Vec<(String, Dword)>` for all 20–50 groups and calling `sid_to_string` only when the group attribute flag matches).
   - Rewrite `token_has_enabled_sid` and `token_logon_sid` as short callers over `find_token_group(token, ...)`.
3. `crates/mehh-sandbox/src/process_tree.rs`:
   - Update `kill_process_tree` doc comment (`lines 177-180`) to state accurately: on Unix, passing the spawn-time PID allows `kill_pgid` to clean up background descendants even after the child exits (`child.id() == None`); on Windows, `taskkill /T /F` is intentionally gated on `child.id() == Some(p)` to prevent terminating a recycled PID after reap, and post-exit descendant containment is handled by `ProcessTreeGuard` (Windows Job Object).

- [ ] **Step 4: Run tests and Clippy**

Run: `cargo test -p mehh-sandbox --lib`; `cargo clippy --no-deps -p mehh-sandbox`
Expected: PASS with 0 warnings.

- [ ] **Step 5: Commit**

```bash
git add crates/mehh-sandbox/src/backend/seatbelt.rs crates/mehh-sandbox/src/backend/windows.rs crates/mehh-sandbox/src/process_tree.rs crates/mehh-sandbox/src/lib.rs
git commit -m "fix(sandbox): double-escape SBPL ERE backslashes, deduplicate Win32 TOKEN_GROUPS, clean seatbelt/process_tree"
```

---

### Task 7: Harden OAuth Callback & File-Lock Timeout and JSON Schema Root Combinators / Pattern Cache (`mehh-ai`)

**Files:**
- Modify: `crates/mehh-ai/src/oauth.rs:736-775, 975-1014`
- Modify: `crates/mehh-ai/src/validation.rs:60-140, 316-325`
- Test: `crates/mehh-ai/src/oauth.rs` and `crates/mehh-ai/src/validation.rs`

**Interfaces:**
- `pub async fn acquire_file_lock(lock_path: &Path, in_process_mutex: Arc<tokio::sync::Mutex<()>>) -> anyhow::Result<FileLockGuard>` — delegates to `pub async fn acquire_file_lock_with_timeout(..., Duration::from_secs(30))`.
- `pub fn validate_tool_arguments(tool: &ToolDefinition, tool_call: &ToolCall) -> Result<Map<String, Value>, String>` — unchanged signature.

- [ ] **Step 1: Write failing unit tests in `oauth.rs` and `validation.rs`**

1. In `crates/mehh-ai/src/oauth.rs`:
   - `wait_for_loopback_callback_ignores_empty_error_param`: send `GET /callback?code=ok123&state=expected-state&error= HTTP/1.1` and assert `Ok("ok123")`, AND send `GET /callback?state=expected-state&error=access_denied&error= HTTP/1.1` asserting `Err(_)` containing `"access_denied"` (trailing empty `error=` must not erase an earlier error).
   - `acquire_file_lock_times_out_when_os_lock_held`: open a temp lock file and hold `file.lock()` on a separate `std::fs::File`, call `acquire_file_lock_with_timeout(&path, mutex.clone(), Duration::from_millis(80)).await`, assert `Err(_)` containing `"Timed out"`, AND assert `mutex.try_lock().is_ok()` (in-process lock was released on error).
   - `acquire_file_lock_times_out_when_in_process_mutex_held`: hold `let _held = mutex.lock().await;`, call `acquire_file_lock_with_timeout(&path, mutex.clone(), Duration::from_millis(80)).await`, and assert `Err(_)` containing `"Timed out"` without blocking past the deadline.
2. In `crates/mehh-ai/src/validation.rs`:
   - `validate_tool_arguments_enforces_root_one_of_any_of_all_of_and_ref`:
     - Root `oneOf`: two variants requiring mutually exclusive properties (`a` vs `b`) -> rejects `{}` and `{"a":1,"b":2}`, accepts `{"a":1}` AND coerces `{"a": "42"}` to `{"a": 42}` when `a` has `"type": "integer"`.
     - Root `anyOf`: accepts matching branch, rejects non-matching.
     - Root `allOf`: enforces both sub-schemas.
     - Root `$ref`: `{"$ref": "#/$defs/Root", "$defs": {"Root": {"type": "object", "additionalProperties": false, "required": ["x"], "properties": {"x": {"type": "integer"}}}}}` -> coerces `"42"` to `42`, rejects missing `x`, AND rejects undeclared property `{"x": 1, "extra": 2}` (`additionalProperties: false` inside `$defs/Root`).
   - `validate_tool_arguments_handles_oversized_pattern_regex_safely`: schema with an oversized regex pattern (e.g. `a{1000000}` exceeding `1 MiB` compiled DFA/size limit) and a long pattern `pat.len() > 2048` do not panic, OOM, or bloat the cache, and return cleanly.

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test -p mehh-ai --lib oauth::tests::wait_for_loopback_callback_ignores_empty_error`; `cargo test -p mehh-ai --lib validation::tests::validate_tool_arguments_enforces_root`
Expected: FAIL (empty `error=` triggers auth failure; root combinators/$ref ignored).

- [ ] **Step 3: Implement fixes in `oauth.rs` and `validation.rs`**

1. `crates/mehh-ai/src/oauth.rs`:
   - At line 746 (`"error"` match arm): `if !decoded.trim().is_empty() { error_opt = Some(decoded); }` (ignoring empty `error=` without clearing an earlier non-empty error).
   - Extract `pub async fn acquire_file_lock_with_timeout(lock_path: &std::path::Path, in_process_mutex: std::sync::Arc<tokio::sync::Mutex<()>>, timeout: Duration) -> anyhow::Result<FileLockGuard>`. Compute `let deadline = tokio::time::Instant::now() + timeout;` at the top, wrap `in_process_mutex.lock_owned()` in `tokio::time::timeout_at(deadline, ...)`, compute `let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());`, and pass `remaining` plus a `cancelled: Arc<AtomicBool>` (flipped to `true` by a drop guard if the future is dropped/cancelled before completion) into `spawn_blocking` where `let os_deadline = std::time::Instant::now() + remaining;` bounds `match file.try_lock()` (`Ok(()) => break`, `WouldBlock` -> bail if `cancelled.load(Ordering::Relaxed)` or `Instant::now() >= os_deadline`, else sleep `15ms`, `Error(e)` -> return error) so cancelled futures exit within `<= 15ms` and release `in_process_guard`. Have `acquire_file_lock` call `acquire_file_lock_with_timeout(..., Duration::from_secs(30))`.
2. `crates/mehh-ai/src/validation.rs`:
   - In `validate_tool_arguments`: resolve root `$ref` (`let root = resolve_local_ref(&tool.parameters, &tool.parameters);`). If `let Some(allowed) = root.as_bool()`, return `Ok(args)` when `true` or `Err(...)` when `false`.
   - Run root-level coercion *before* reading `args` for validation (`let mut root_val = Value::Object(args); coerce_value(&tool.parameters, root, &mut root_val); let args = match root_val { Value::Object(m) => m, _ => Map::new() };` — no `.unwrap()`). Read `properties`, `required`, and `additionalProperties` from `root`.
   - Pass `root` (NOT `&tool.parameters`) as the 3rd argument to `check_additional_properties(None, &tool.parameters, root, properties, &args, &tool.name, 0)?` so `additionalProperties: false` inside a root `$ref` target is enforced.
   - After step 3 & `check_additional_properties`, run ONLY the 3 root combinator blocks (`allOf`, `anyOf`, `oneOf`) on `&Value::Object(args.clone())` (do NOT re-run full `validate_schema_depth` on `root`, which would duplicate `properties`/`required` checks).
   - Extract `fn get_or_compile_pattern_regex(pat: &str) -> Option<regex::Regex>` using `regex::RegexBuilder::new(pat).size_limit(1 << 20).dfa_size_limit(1 << 20).build().ok()`: if `pat.len() > 2048`, compile directly without caching; otherwise consult/insert into `static PATTERN_REGEX_CACHE: LazyLock<Mutex<HashMap<String, Option<regex::Regex>>>>` (capped at 256 entries, clear on `len() >= 256` before insert) locked via `crate::lock_recover(&PATTERN_REGEX_CACHE)` (no `.unwrap()`).

- [ ] **Step 4: Run tests and Clippy**

Run: `cargo test -p mehh-ai --lib oauth`; `cargo test -p mehh-ai --lib validation`; `cargo clippy --no-deps -p mehh-ai`
Expected: PASS with 0 warnings.

- [ ] **Step 5: Commit**

```bash
git add crates/mehh-ai/src/oauth.rs crates/mehh-ai/src/validation.rs
git commit -m "fix(ai): ignore empty OAuth error param, bound file lock wait, validate root schema combinators and cache patterns"
```

---

### Task 8: `mehh-execpolicy` Fast-Path & Encapsulation + `mehh-agent` Panic-Free Helper & Monotonic Listener IDs

**Files:**
- Modify: `crates/mehh-execpolicy/src/lib.rs:492, 860-1018, 1415-1440`
- Modify: `crates/mehh-agent/src/agent_loop.rs:688-708`
- Modify: `crates/mehh-agent/src/agent.rs:60-110, 221-230`

**Interfaces:**
- Internal helper `fn is_non_executable_command_head(tok: &str, dialect: ShellDialect) -> bool` in `mehh-execpolicy`.
- `Agent::subscribe` signature unchanged; IDs strictly monotonic across unsubscribes.

- [ ] **Step 1: Write failing unit tests in `mehh-execpolicy` and `mehh-agent`**

1. In `crates/mehh-execpolicy/src/lib.rs`: add `check_prefix_powershell_fast_path_rejects_dot_source_prefix` asserting `ParsedCommand::parse_with_dialect("echo hi", ShellDialect::PowerShell).check_prefix(". ./script.ps1")` returns `PrefixEval { matched: false, all_covered: false, safe_parse: false }` (using a valid parsed command so it actually exercises the `check_prefix` fast path, which returned `safe_parse: true` before the fix).
2. In `crates/mehh-agent/src/agent.rs`: add `subscribe_never_reuses_unsubscribed_listener_id`: subscribe `id0`, subscribe `id1`, `unsubscribe(id1)`, subscribe `id2`, assert `id2 > id1`, and assert calling stale `unsubscribe(id1)` does NOT remove `id2`.

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test -p mehh-execpolicy --lib check_prefix_powershell_fast_path_rejects_dot_source_prefix`; `cargo test -p mehh-agent --lib subscribe_never_reuses_unsubscribed_listener_id`
Expected: FAIL.

- [ ] **Step 3: Implement fixes in `mehh-execpolicy` and `mehh-agent`**

1. `crates/mehh-execpolicy/src/lib.rs`:
   - Add `fn is_non_executable_command_head(tok: &str, dialect: ShellDialect) -> bool { is_reserved_shell_keyword(tok) || (dialect.is_powershell() && tok == ".") }` and call it at ALL 3 sites: `push_token` (`lines 101-103`), `push_best_effort_token` (`lines 492-495`), and `ParsedCommand::check_prefix` fast path (`line 1429`, using `self.dialect`).
   - Replace direct `case_tracker.at_cmd_pos = ...` and `case_tracker.word_buf.push(...)` calls in `collect_balanced_parens` (`lines 862-1014`) with `case_tracker.set_at_cmd_pos(...)`, `case_tracker.mark_non_keyword()`, and `case_tracker.push_char(c)`.
2. `crates/mehh-agent/src/agent_loop.rs`:
   - In `find_tool_def` (`lines 700-706`), replace `*owned = Some(...); match owned.as_ref() { Some(d) => d, None => unreachable!() }` with `owned.insert(tool_to_definition(tool.as_ref()))`.
3. `crates/mehh-agent/src/agent.rs`:
   - Add `next_listener_id: usize` to `Agent` (initialized to `0` in constructor(s)).
   - In `Agent::subscribe`: `let id = self.next_listener_id; self.next_listener_id = self.next_listener_id.wrapping_add(1); self.listeners.push((id, Arc::new(listener))); id`.

- [ ] **Step 4: Run tests and Clippy**

Run: `cargo test -p mehh-execpolicy --lib`; `cargo test -p mehh-agent --lib`; `cargo clippy --no-deps -p mehh-execpolicy -p mehh-agent`
Expected: PASS with 0 warnings.

- [ ] **Step 5: Commit**

```bash
git add crates/mehh-execpolicy/src/lib.rs crates/mehh-agent/src/agent_loop.rs crates/mehh-agent/src/agent.rs
git commit -m "fix(execpolicy,agent): align PowerShell dot-source fast path, encapsulate PosixCaseTracker, remove unreachable! and monotonic listener IDs"
```

---

### Task 9: `mehh-tui` Editor Wrap/Ctrl+R Fixes, ANSI Tracker Dirty Flag & Unified `ListFilterCache`

**Files:**
- Modify: `crates/mehh-tui/src/components/editor.rs:796-803, 1257-1275, 1311-1335, 1485-1560, 1910-2040, 3085-3091`
- Modify: `crates/mehh-tui/src/ansi.rs:1585-1715`
- Create: `crates/mehh-tui/src/components/filter_cache.rs`
- Modify: `crates/mehh-tui/src/components/mod.rs`, `crates/mehh-tui/src/components/basic.rs`, `crates/mehh-tui/src/components/settings_list.rs`

**Interfaces:**
- `visual_wrap_chunks(line: &str, prefix_w: usize, total_width: usize) -> Vec<(usize, usize, usize)>` keeps its 3-parameter signature (no unused `prefix_is_whitespace` param and no `visual_wrap_params_for_row` helper) and returns `(start_char, end_char, row_indent)`.
- New internal helper in `crates/mehh-tui/src/components/filter_cache.rs`:
  ```rust
  #[derive(Default)]
  pub(crate) struct ListFilterCache(std::sync::Mutex<Option<ListFilterCacheInner>>);
  impl ListFilterCache {
      pub(crate) fn invalidate(&self);
      pub(crate) fn with_indices<R>(&self, filter: &str, version: u64, items_len: usize, compute: impl FnOnce() -> Vec<usize>, f: impl FnOnce(&[usize]) -> R) -> R;
  }
  ```
- Existing public APIs of `Editor`, `SelectList`, `SettingsList`, and `ansi::slice_by_column_with_width` remain unchanged; `invalidate_filter_cache(&self)` becomes `pub fn` on both `SelectList` and `SettingsList`.

- [ ] **Step 1: Write failing tests in `editor.rs`, `ansi.rs`, `basic.rs`, and `settings_list.rs`**

1. In `crates/mehh-tui/src/components/editor.rs`:
   - Update existing test `visual_wrap_chunks_handles_vietnamese_nfd_and_wide_cjk` (`lines 3085-3091`) to assert `Vec<(usize, usize, usize)>`.
   - `visual_wrap_chunks_matches_wrap_text_with_ansi_for_cjk_and_long_word_after_prefix`:
     - With `prefix_w = 2` (`"> "` or `"  "`) and `total_width = 10`, test BOTH a word longer than width (`"https://example.com/path"`, `tok_w > total_width`) AND a word shorter than width that overflows past `prefix_w` (`"abcdefghi"`, `tok_w = 9 <= 10` but `prefix_w + tok_w = 11 > 10`): verify `visual_wrap_chunks` returns non-empty chunks where chunk 0 has `row_indent == 0` (NO empty `(0, 0, _)` chunk!), matching `wrap_text_with_ansi` (`ansi.rs:1462`).
     - Test mixed ASCII + CJK text (`"abc日本語テストdef"`, width 8) and assert `visual_wrap_chunks` splits CJK graphemes identically to `wrap_text_with_ansi`.
   - `up_key_from_wrapped_long_url_after_prefix_escapes_to_previous_line_and_history`: set two lines (`"first"` and `"https://example.com/very/long/path"`), place cursor on visual row 1 of line 1 (after wrap below `"> "`/`"  "`), press `Up` to reach char 0 of row 0, and press `Up` again to assert `editor.cursor_row == 0` (never trapped in an infinite `cur_chunk_idx == 1` loop!).
   - `ctrl_r_accept_resets_history_idx_and_history_draft`: push 2 history entries, press Up (`history_idx == Some(_)` and `history_draft.is_some()`), enter Ctrl+R, accept a match with Enter/Tab, and assert `editor.history_idx.is_none()` and pressing Down afterward does NOT resurrect the old `history_draft`.
2. In `crates/mehh-tui/src/ansi.rs`:
   - `slice_by_column_with_width_preserves_osc8_and_sgr_across_runs`: slice across styled text with OSC-8 hyperlink + raw SGR color, asserting identical output and reset codes.
3. In `crates/mehh-tui/src/components/basic.rs` and `settings_list.rs`:
   - `filter_cache_serves_navigation_without_recomputing_and_invalidates_on_set_items_or_direct_len_change`: set filter, call `move_down()` / `selected_item()` / `filtered_len()`, mutate via `set_items(...)` and via direct `items.push(...)` (and `cycle_with_delta` in `SettingsList`), assert updated results without stale indices.

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test -p mehh-tui --lib editor::tests::visual_wrap_chunks_matches_wrap_text`; `cargo test -p mehh-tui --lib editor::tests::up_key_from_wrapped_long_url`; `cargo test -p mehh-tui --lib editor::tests::ctrl_r_accept_resets_history`
Expected: FAIL.

- [ ] **Step 3: Implement Editor, ANSI, and `ListFilterCache` changes**

1. `crates/mehh-tui/src/components/editor.rs`:
   - Change `visual_wrap_chunks` to `fn visual_wrap_chunks(line: &str, prefix_w: usize, total_width: usize) -> Vec<(usize, usize, usize)>` returning `(start_char, end_char, row_indent)`:
     - Tokenize using `grapheme_indices(true)` and split each CJK grapheme (`g.chars().next().is_some_and(crate::ansi::is_cjk)`) into its own token (matching `ansi::split_tokens_with_ansi`; make `is_cjk` `pub(crate)` in `ansi.rs`).
     - For `line.is_empty()`, ALWAYS return `vec![(0, 0, prefix_w.min(total_width))]` (because `"  <CURSOR_MARKER>"` hits `wrap_text_with_ansi`'s fast path without trimming spaces, keeping the cursor at column `prefix_w.min(total_width)`).
     - NEVER emit an empty `(0, 0, ...)` chunk for non-empty lines! Reset `row_indent = 0; cur_w = 0; row_min_w = 0;` for chunk 0 whenever `!has_content && cur_w > 0` hits overflow in EITHER branch: (a) `tok_w > total_width`, OR (b) `!is_space && cur_w + tok_w > total_width` (`tok_w <= total_width` but `prefix_w + tok_w > total_width`, matching `ansi.rs:1462`). For `has_content == true` later in the line, flush the accumulated chunk as before and start the new chunk with `indent = 0`.
   - Update all 4 consumer sites explicitly:
     - `chunk_index_for_char_col(chunks: &[(usize, usize, usize)], cursor_col: usize)`
     - `vertical_cursor_context`: destructure `let (cur_start, _, cur_indent) = chunks[cur_chunk_idx];`
     - `CursorUp`: destructure `(prev_start, prev_end, prev_indent)` and `(last_start, last_end, last_indent)`
     - `CursorDown`: destructure `(next_start, next_end, next_indent)` with `let target_local = target_screen_x.saturating_sub(next_indent);` and `(first_start, first_end, first_indent)`
   - In `handle_history_search_key` (lines 1311-1327): when accepting a match, set `self.history_idx = None; self.history_draft = None;`.
2. `crates/mehh-tui/src/ansi.rs`:
   - In `slice_by_column_with_width`: add `let mut tracker_dirty = false;`. Set `tracker_dirty = true;` whenever `tracker.process(code)` runs. Since `emitted_tracker` starts equal to `tracker` via `Default`, replace unconditional `emitted_tracker = tracker.clone();` (both ASCII-run and grapheme-loop sites) with `if tracker_dirty { emitted_tracker = tracker.clone(); tracker_dirty = false; }` (zero clones on plain non-ANSI text).
3. `crates/mehh-tui/src/components/filter_cache.rs` + `basic.rs` + `settings_list.rs`:
   - Create `ListFilterCache` storing `{ filter: String, version: u64, items_len: usize, indices: Vec<usize> }` behind `Mutex<Option<...>>`, locking via `.lock().unwrap_or_else(std::sync::PoisonError::into_inner)` (honoring workspace `unwrap_used = "deny"` since `mehh-tui` does not depend on `mehh-ai`), and implementing `Clone` (empty cache) and `Debug`.
   - Add `items_version: u64` to `SelectList` and `SettingsList` (initialized to `0` in `SelectList::new_with_theme` and `SettingsList::new`), incrementing it in `set_items` (both lists) and `cycle_with_delta` (called by `cycle_current` / `cycle_prev` in `SettingsList`). Promote `invalidate_filter_cache(&self)` to `pub fn` on both `SelectList` and `SettingsList` and document it on `pub items`.
   - Rewrite `filtered_len()`, `selected_item()`, `SettingsList::cycle_with_delta` (`settings_list.rs:308`), AND the render entrypoints (`SelectList::render` -> `render_with_filtered` and `SettingsList::render_with_row_map_themed` -> `render_with_layout_and_map`, neither of which re-locks `filtered_cache`) to borrow `&[usize]` directly via `with_indices(...)` (zero `Vec<usize>` clone and zero FNV-1a re-hash). Remove duplicate `SelectFilterCache`, `SettingsFilterCache`, and `fnv_feed`.

- [ ] **Step 4: Run tests and Clippy**

Run: `cargo test -p mehh-tui --lib`; `cargo clippy --no-deps -p mehh-tui`
Expected: PASS with 0 warnings.

- [ ] **Step 5: Commit**

```bash
git add crates/mehh-tui/src/ansi.rs crates/mehh-tui/src/components/mod.rs crates/mehh-tui/src/components/filter_cache.rs crates/mehh-tui/src/components/basic.rs crates/mehh-tui/src/components/settings_list.rs crates/mehh-tui/src/components/editor.rs
git commit -m "fix(tui): align editor wrap/Ctrl+R state, avoid per-grapheme ANSI tracker clones, unify ListFilterCache"
```

---

### Task 10: Unlock Zero-Clone `Cow::Borrowed` in `mehh-ai/src/transform_messages.rs`

**Files:**
- Modify: `crates/mehh-ai/src/transform_messages.rs:208-235, 1593-1672`

**Interfaces:**
- `pub fn transform_messages_cow<'a>(...) -> Cow<'a, [Message]>` — unchanged signature; now returns `Cow::Borrowed(messages)` even when `ToolResultMessage.details.is_some()` (since wire serializers in `anthropic.rs`, `openai.rs`, and `openai_responses.rs` never read `tr.details`).

- [ ] **Step 1: Update unit test in `crates/mehh-ai/src/transform_messages.rs`**

In `transform_messages_cow_borrows_clean_same_model_history_and_clones_when_mutation_needed` (`lines 1649-1671`):
- Assert that setting `tr.details = Some(serde_json::json!({"heavy": true}))` on a clean same-model history STILL returns `Cow::Borrowed(_)` (zero deep-clone!).
- Add a separate assertion that an actual wire-mutating case (e.g., a tool result with an `Image` block when `model.input` does not contain `"image"`, or an orphaned tool call) returns `Cow::Owned(_)` and matches `transform_messages(...)`.

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p mehh-ai --lib transform_messages::tests::transform_messages_cow_borrows`
Expected: FAIL (currently returns `Cow::Owned` when `tr.details.is_some()`).

- [ ] **Step 3: Remove `tr.details.is_some()` trigger from `needs_transform`**

In `crates/mehh-ai/src/transform_messages.rs`:
- Remove `if tr.details.is_some() { return true; }` (`lines 220-222`) from `needs_transform`.
- Add a doc note on `transform_messages_cow` explaining that `Cow::Borrowed` preserves `ToolResultMessage.details` untouched because provider wire encoders never serialize `details`.
- Keep `details: None` inside the owned transform path so `transform_messages(...)` retains existing behavior (`line 1585`).

- [ ] **Step 4: Run tests and Clippy**

Run: `cargo test -p mehh-ai --lib transform_messages`; `cargo clippy --no-deps -p mehh-ai`
Expected: PASS with 0 warnings.

- [ ] **Step 5: Commit**

```bash
git add crates/mehh-ai/src/transform_messages.rs
git commit -m "perf(ai): unlock zero-clone Cow::Borrowed in transform_messages_cow when ToolResult.details is set"
```

---

### Task 11: Remove Dead `StreamingJsonParser`, Deduplicate `catalog.rs` (`openai-responses`), Drop Dead `"pageToken"`, and Run Workspace Guardrails

**Files:**
- Modify: `crates/mehh-ai/src/streaming_json.rs`
- Modify: `crates/mehh-ai/src/anthropic.rs`, `crates/mehh-ai/src/openai.rs`, `crates/mehh-ai/src/openai_responses.rs`
- Modify: `crates/mehh-ai/src/catalog.rs:300-490, 979-1045`
- Modify: `crates/mehh-ai/src/model_discovery.rs:124, 796-812, 1322-1326, 1586-1591`
- Modify: `crates/mehh-coding-agent/src/models_config.rs:1280-1327`

**Interfaces:**
- `mehh_ai::streaming_json::ToolCallArgumentsStream` is simplified to an honest bounded deferred buffer API: `new()` (plus `Default`), `push(&mut self, delta: &str)`, `replace(&mut self, text: &str)`, `text(&self) -> &str`, and `finish(self) -> (Map<String, Value>, Option<String>)`. `StreamingJsonParser` and misleading no-op partial-arg methods (`new_deferred`, `append`, `append_if_changed`, `replace_if_changed`) are removed (verified 0 `StreamingJsonParser` callers across Parts 1–10).
- `pub fn canonical_catalog_provider(provider: &str) -> &str` in `crates/mehh-ai/src/catalog.rs` maps `"openai-responses"` (case-insensitive) to `"openai"` and preserves all other providers.
- `mehh_ai::catalog::resolve_model`, `mehh_ai::model_discovery::enrich_discovered_model_indexed` / `catalog_index`, and `mehh_coding_agent::models_config::ModelRegistry::resolve_exact` / `resolve` all share `canonical_catalog_provider` in lockstep, preserving `model.provider = "openai-responses"` when `"openai-responses"` was explicitly requested.

- [ ] **Step 1: Write/update unit tests in `catalog.rs`, `models_config.rs`, `model_discovery.rs`, and `streaming_json.rs`**

1. In `crates/mehh-ai/src/catalog.rs`: add `catalog_has_no_duplicate_openai_responses_entries_and_aliases_resolve_model`:
   - Assert `builtin_models_slice().iter().all(|m| m.provider != "openai-responses")`.
   - Assert `resolve_model("openai-responses", Some("gpt-6.2-sol"))` returns `Some(m)` with `m.api == "openai-responses"` and `m.provider == "openai-responses"`.
   - Assert `resolve_model("openai-responses/gpt-6.2-sol", None)` returns `Some(m)` with `m.api == "openai-responses"` and `m.provider == "openai-responses"`.
   - Assert `resolve_model("openai-responses", None)` returns `Some(m)` (first OpenAI model).
2. In `crates/mehh-coding-agent/src/models_config.rs`: add `model_registry_resolves_openai_responses_via_canonical_alias` asserting `registry.resolve("openai-responses", None)`, `registry.resolve("openai-responses", Some("gpt-6.2-sol"))`, and `registry.resolve("openai-responses/gpt-6.2-sol", None)` return `Some(m)` with canonical `context_window`/`cost` and `m.provider == "openai-responses"`.
3. In `crates/mehh-ai/src/model_discovery.rs`: grep existing `find_provider_spec` tests first (e.g., line `1897`), then add/verify `enrich_discovered_model("openai-responses", ...)` populates canonical catalog pricing/limits from `"openai"` entries, AND newly discovered unknown models under `"openai-responses"` resolve via `find_provider_spec` to `api == "openai-responses"` and OpenAI's default `base_url` while keeping `provider == "openai-responses"`.
4. In `crates/mehh-ai/src/streaming_json.rs`: keep focused `ToolCallArgumentsStream` tests (valid JSON, malformed JSON error, `MAX_TOOL_ARGS_BYTES` overflow, `replace` prefix vs overwrite).

- [ ] **Step 2: Run catalog test to verify it fails**

Run: `cargo test -p mehh-ai --lib catalog::tests::catalog_has_no_duplicate_openai_responses`
Expected: FAIL (8 duplicate `provider: "openai-responses"` entries still exist).

- [ ] **Step 3: Apply dead-code & duplication cleanups**

1. `crates/mehh-ai/src/streaming_json.rs` + lockstep provider updates:
   - Remove `StreamingJsonParser` and all parser-only helpers/types (~750 lines).
   - Simplify `ToolCallArgumentsStream` to hold `{ text: String, overflowed: bool }` with `MAX_TOOL_ARGS_BYTES`, exposing `new()`, `push(&mut self, delta: &str)`, `replace(&mut self, text: &str)` (retaining the `!self.overflowed && text.starts_with(&self.text)` fast path so cumulative snapshots only push `&text[self.text.len()..]`), `text(&self) -> &str`, and `finish(self) -> (Map<String, Value>, Option<String>)`.
   - Update all callers in `anthropic.rs`, `openai.rs`, and `openai_responses.rs` in lockstep: use `ToolCallArgumentsStream::new()`, call `stream.push(...)` / `stream.replace(...)`, and remove the dead `if let Some(args) = stream.append_if_changed(...)` partial-emission branches.
2. `crates/mehh-ai/src/catalog.rs`, `model_discovery.rs`, and `mehh-coding-agent/src/models_config.rs`:
   - Delete section `// 3. OpenAI Responses models (openai-responses)` (the 8 duplicate `Model` entries) in `catalog.rs` and export `pub fn canonical_catalog_provider(provider: &str) -> &str` (`"openai-responses"` -> `"openai"`, case-insensitive).
   - Wire `canonical_catalog_provider` in lockstep across:
     1. `catalog.rs::resolve_model` (both `(provider, Some(id))`, `"provider/id"` slash notation, and bare `"openai-responses"` provider lookup, setting `model.provider = "openai-responses".to_string()` on the returned clone when explicitly requested)
     2. `model_discovery.rs` (`find_provider_spec:124`, `enrich_discovered_model_indexed:796-812`, and `catalog_index:1586-1591`) so both catalog enrichment and unknown discovered models under `"openai-responses"` get canonical `"openai"` spec (`api: "openai-responses"`, `base_url`) while preserving `enriched.provider = provider_norm`
     3. `models_config.rs` (`ModelRegistry::resolve_exact:1280-1289` and `ModelRegistry::resolve:1292-1327`): check exact requested provider first (so custom `"openai-responses"` entries in `models.json` are never overridden), then fall back via `canonical_catalog_provider` to `"openai"` and restore `model.provider = "openai-responses".to_string()` on the returned clone when `"openai-responses"` was requested.
3. `crates/mehh-ai/src/model_discovery.rs`:
   - Line 1323: simplify `if matches!(k, "after_id" | "pageToken")` to `if k == "after_id"`.

- [ ] **Step 4: Run targeted tests, cross-crate checks, Clippy, and workspace guardrails**

Run:
1. `cargo test -p mehh-ai --lib catalog`; `cargo test -p mehh-ai --lib`; `cargo clippy --no-deps -p mehh-ai`
2. `cargo test -p mehh-coding-agent --lib models_config`; `cargo test -p mehh-coding-agent --lib auth`; `cargo clippy --no-deps -p mehh-coding-agent`
3. `cargo check --no-deps -p mehh-tools -p mehh-cli`
4. `cargo test -p mehh-cli --bin mehh` (verifying `mehh-cli`'s `"openai-responses"` and catalog tests remain green)
5. Standalone guardrail tests per `AGENTS.md`:
   - `$env:CARGO_MANIFEST_DIR = 'd:\Mehhcode\crates\mehh-cli'; rustc --edition 2021 --test crates/mehh-cli/tests/workspace_guardrails.rs -o "$env:TEMP\workspace_guardrails.exe"; & "$env:TEMP\workspace_guardrails.exe"; Remove-Item "$env:TEMP\workspace_guardrails.exe" -Force`
   - `$env:CARGO_MANIFEST_DIR = 'd:\Mehhcode\crates\mehh-cli'; rustc --edition 2021 --test crates/mehh-cli/tests/anti_drift_guardrails.rs -o "$env:TEMP\anti_drift_guardrails.exe"; & "$env:TEMP\anti_drift_guardrails.exe"; Remove-Item "$env:TEMP\anti_drift_guardrails.exe" -Force`
Expected: ALL PASS with 0 warnings.

- [ ] **Step 5: Commit**

```bash
git add crates/mehh-ai/src/streaming_json.rs crates/mehh-ai/src/anthropic.rs crates/mehh-ai/src/openai.rs crates/mehh-ai/src/openai_responses.rs crates/mehh-ai/src/catalog.rs crates/mehh-ai/src/model_discovery.rs crates/mehh-coding-agent/src/models_config.rs
git commit -m "chore(ai,coding-agent): remove dead StreamingJsonParser, unify canonical openai-responses alias, drop dead pageToken"
```
