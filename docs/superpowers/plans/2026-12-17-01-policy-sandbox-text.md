# Parts 1–3 · Policy, Sandbox & Text Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Giữ đúng quyết định cấp quyền, bảo toàn phản hồi proxy và lọc dữ liệu đúng ngữ cảnh.

**Architecture:** Giữ API public và định dạng rule. Tách đường tạo rule khỏi đường khớp Deny, kiểm soát dữ liệu ở nơi nhận và giữ nguyên thứ tự áp chính sách.

**Tech Stack:** Rust, Tokio, std Unix sockets, Win32 UTF-16, reqwest.

**Spec:** [Mục A](../specs/2026-12-17-audit-remediation.md)

## Global Constraints

- Chỉ sửa A1–A8. Không di chuyển rule thủ công, đổi schema, đổi mount cha Linux hay backend shell Windows.
- Mốc kiểm chứng `6547a55`. Từ root chạy `git rev-parse --short HEAD` và `git status --short`. Khi HEAD khác, dùng `git diff 6547a55 HEAD -- <file của task>` và đọc lại caller, fixture, chữ ký trước khi áp dụng. Không sửa file bẩn ngoài phạm vi.
- Trước bàn giao chạy `cargo test -p mehh-cli --test workspace_guardrails` và `cargo test -p mehh-cli --test anti_drift_guardrails`. Mỗi suite phải chạy ít nhất một test và có 0 failed. Nếu cần tránh binary CLI đang khóa, dùng các lệnh standalone dưới đây trong phiên PowerShell 5.1 riêng từ root. Bản standalone của anti-drift cần `serde_json` đã build cùng toolchain. Nếu thiếu rlib tương thích, dùng hai lệnh Cargo với `--target-dir` tạm riêng theo AGENTS.md.

```powershell
$env:CARGO_MANIFEST_DIR = (Resolve-Path crates/mehh-cli).Path
$out = New-Item -ItemType Directory -Path (Join-Path $env:TEMP ([guid]::NewGuid().ToString()))
$deps = (Resolve-Path target/debug/deps).Path
$json = Get-ChildItem -LiteralPath $deps -Filter 'libserde_json-*.rlib' | Sort-Object LastWriteTime -Descending | Select-Object -First 1
if (!$json) { throw 'Missing serde_json rlib' }
rustc --edition 2021 --test crates/mehh-cli/tests/workspace_guardrails.rs -o "$out/workspace.exe"
if ($LASTEXITCODE) { throw 'workspace compile' }
& "$out/workspace.exe"
if ($LASTEXITCODE) { throw 'workspace tests' }
rustc --edition 2021 --test crates/mehh-cli/tests/anti_drift_guardrails.rs -L "dependency=$deps" --extern "serde_json=$($json.FullName)" -o "$out/drift.exe"
if ($LASTEXITCODE) { throw 'anti-drift compile' }
& "$out/drift.exe"
if ($LASTEXITCODE) { throw 'anti-drift tests' }
```

Dọn riêng thư mục tạm vừa tạo sau khi đối chiếu đường dẫn. Mốc kiểm chứng có 27 test workspace và 20 test anti-drift.

- Đọc AGENTS.md. Dùng fastsh, PowerShell 5.1 nối bằng `;`. Không đổi Cargo.toml, chạy release hay toàn workspace.
- Trước sửa policy, tìm caller bằng `rg -n 'safe_rule_prefix|is_dangerous_prefix|check_prefix|build_unicode_env_block|ProxyPolicy|sanitize_terminal_text|url_contains_potential_secret' crates`. Không sửa file bẩn của phiên khác.
- Mỗi task chỉ stage hunk thuộc task bằng `git add -p -- <file trong Files>`. Commit sau khi xanh. Các đoạn Rust dưới đây là assertion bên trong test cùng tên.
- Với từng crate P đã sửa, chạy `cargo test -p P --lib` và `cargo clippy --no-deps -p P --all-targets -- -D warnings`. Yêu cầu 0 failed và exit 0.

## Review Focus

1. A1 giữ nguyên executable có đường dẫn khi tạo rule.
2. A2 redirection có tên file chứa khoảng trắng không làm mất Deny.
3. A3 upstream đóng trước khi client gửi EOF vẫn giải phóng thread.
4. A4 CRLF bị chia giữa hai buffer vẫn hợp lệ.
5. A5 tên metadata viết hoa và có dấu chấm cuối vẫn bị chặn.

---

## Bản đồ file và số task

Đường dẫn tính từ `crates/`. Cột đầu giữ số yêu cầu trong mục A của đặc tả.

| Yêu cầu | Task | File và trách nhiệm |
|---|---|---|
| 1 | A1, A2 | `mehh-execpolicy/src/lib.rs` tạo prefix và phân tích lệnh. `mehh-coding-agent/src/permissions.rs` kiểm tra quyết định cuối. |
| 2 | A3 | `mehh-sandbox/src/bridge.rs` giữ chiều đọc khi đóng chiều ghi. |
| 3 | A4, A5 | `mehh-sandbox/src/net_proxy.rs` kiểm tra header và đích kết nối. |
| 4 | A6 | `mehh-sandbox/src/backend/windows.rs` lọc biến môi trường. |
| 5 | A7 | `mehh-ai/src/http_safety.rs` phân loại segment URL. |
| 6 | A8 | `mehh-tui/src/ansi.rs` giới hạn quét chuỗi điều khiển. |

### Task 1: Giới hạn prefix tự sinh

**Files:** Modify/Test `crates/mehh-execpolicy/src/lib.rs`.

**Interfaces:** `safe_rule_prefix_with_dialect(command: &str, dialect: ShellDialect) -> Option<String>` dùng `is_dangerous_argv(argv: &[String]) -> bool`.

- [ ] **A1 RED** Viết `a1_rule_scope`.

```rust
let scope = |cmd: &str| safe_rule_prefix_with_dialect(cmd, ShellDialect::Posix);
for cmd in ["fd . src","rg -n foo","git grep foo","git difftool","git mergetool",
    "git rm a","git stash list","git branch -a","git branch --show-current",
    "git tag -l","git commit -m x"] { assert_eq!(scope(cmd), None, "{cmd}"); }
for (cmd, p) in [("git status --short","git status"),("git rev-parse HEAD","git rev-parse"),
    ("ls -l","ls -l"),("ls -a","ls -a"),("ls src","ls src"),("ls -X","ls -X"),
    ("ls -x","ls -x"),("ls -O","ls -O"),
    ("/usr/bin/git status","/usr/bin/git status"),("ls -la","ls -la")] {
    assert_eq!(scope(cmd).as_deref(), Some(p));
}
```

- [ ] Chạy `cargo test -p mehh-execpolicy --lib a1_rule_scope`. Hiện trả Some cho fd.
- [ ] Giới hạn riêng safe_rule_prefix_with_dialect theo executable_key và subcommand nguyên văn. Git chỉ nhận status, rev-parse. ls nhận đối số qua kiểm tra an toàn hiện có, không hardcode -la. Giữ kiểm tra argv đầy đủ, prefix hai token và round-trip. fd/fdfind, rg và git grep luôn bị loại ngay ở allowlist, kể cả cờ rời hoặc dính giá trị (-x/-X/--exec cho fd, --pre cho rg, -O/--open-files-in-pager cho git grep). Không thêm cờ cấm toàn cục, không thay hợp đồng public is_dangerous_prefix hoặc is_dangerous_argv. Không rút branch thành hai token. Giữ test Git Windows. Bàn giao yêu cầu rà soát rule đã lưu vì schema không phân biệt nguồn, không tự xóa quyền thủ công.
- [ ] Chạy lại A1, `cargo test -p mehh-execpolicy --lib` và `cargo test -p mehh-coding-agent --lib`, yêu cầu PASS.
- [ ] `git commit -m "restrict generated shell permission prefixes"`

### Task 2: Giữ Deny khi parse POSIX không chắc chắn

**Files:** Modify/Test `crates/mehh-execpolicy/src/lib.rs`. Test `crates/mehh-coding-agent/src/permissions.rs`.

**Interfaces:** `split_commands_for_dialect(input: &str, dialect: ShellDialect) -> Option<Vec<Vec<String>>>` và `best_effort_segments_for_dialect(input: &str, dialect: ShellDialect) -> Vec<Vec<String>>` cấp dữ liệu cho ParsedCommand.

- [ ] **A2 RED** Viết `a2_posix_deny` và `a2_store_deny` (sau dòng trống là test ở permissions).

```rust
let d = ShellDialect::Posix;
for cmd in [">/dev/null rm -rf /","rm >/dev/null -rf /","$'rm' -rf /",
            "rm 2>>'log file' -rf /", "rm &>log -rf /", "$\"rm\" -rf /"] {
    let eval = check_prefix_for_dialect("rm -rf", cmd, d);
    assert!(eval.matched && !eval.safe_parse);
    assert_eq!(verdict_for(eval,false), Verdict::Deny);
}
assert!(!ParsedCommand::parse_with_dialect("git\u{a0}status", d).is_safe_parse());
for sep in ['\x0b','\x0c'] {
    assert!(!ParsedCommand::parse_with_dialect(&format!("git{sep}status"),d).is_safe_parse());
}
for target in ["$(probe arg)", "`probe arg`", "${v:-$(probe arg)}"] {
    let eval = check_prefix_for_dialect("probe arg", &format!("echo >{target}"), d);
    assert!(eval.matched && !eval.safe_parse);
    assert_eq!(verdict_for(eval, false), Verdict::Deny);
}

let store = PermissionStore::new(vec![PermissionRule { tool_name:"sh".into(),
    arg_prefix:Some("rm -rf".into()), path_glob:None, action:PermissionAction::NeverAllow }],None);
assert!(matches!(store.evaluate(&make_ctx("sh",Some("rm >/dev/null -rf /"),None)),
                 Some(InspectionVerdict::Deny { .. })));
```

- [ ] Chạy `cargo test -p mehh-execpolicy --lib a2_posix_deny` và `cargo test -p mehh-coding-agent --lib a2_store_deny`. Mong đợi thiếu match và RequireApproval.
- [ ] POSIX ngoài quote chỉ tách word ở space/tab, giữ xử lý LF/CR theo nhánh ranh giới lệnh hiện có. Với whitespace còn lại (kể cả VT, FF, NBSP) trả None, không dùng is_ascii_whitespace. Không thay dialect khác. Trong fallback:
  1. Nhận toán tử dài nhất trước `&>>`, `<<<`, `<<-`, `&>`, `>&`, `<&`, `<>`, `>>`, `<<`, `>|`, `>`, `<` trước nhánh phân cách. Chỉ loại fd số liền kề chưa quote khi đúng cú pháp.
  2. Đánh dấu bỏ đúng một word đích khỏi argv, không nhảy qua scanner. Giữ quote, escape, đối số trước/sau, không vượt ranh giới lệnh nếu thiếu đích. Với heredoc chỉ xử lý delimiter, không coi fallback là parse an toàn.
  3. Vẫn thu thập embedded_segments trong đích qua các nhánh substitution hiện có. Bộ test probe ở trên chỉ phân tích chuỗi.
  4. Nhận hai dạng quote có tiền tố dollar. Fallback chỉ phục vụ Deny, không cấp Allow.
- [ ] Chạy lại cả hai lệnh A2, yêu cầu PASS.
- [ ] `git commit -m "preserve POSIX deny decisions across redirects"`

### Task 3: Half-close UDS

**Files:** Modify/Test `crates/mehh-sandbox/src/bridge.rs`.

**Interfaces:** Tách phần clone, copy và join thành `fn pipe_connection(tcp: std::net::TcpStream, unix: std::os::unix::net::UnixStream)` dưới cùng cfg Unix với bridge. Giữ guard giới hạn kết nối ở caller.

- [ ] **A3 RED** Di chuyển nguyên logic kể cả Both để test `a3_half_close` dưới cfg(unix) trên Linux và macOS. Dùng TCP loopback port 0 và UnixStream::pair, đặt read_timeout và write_timeout 3s trên cả 4 socket trước clone. Thread mock đọc tới EOF rồi ghi `response` gồm HTTP 200 và 64 KiB body. Thêm `a3_proxy_first` đóng mock ngay, giữ client mở, đợi báo hoàn tất bằng channel với timeout 1s (ngắn hơn timeout I/O). Thu kết quả, đóng client, join mock và thread chạy pipe trước khi assert.

```rust
client.write_all(b"GET / HTTP/1.0\r\n\r\n").unwrap();
client.shutdown(std::net::Shutdown::Write).unwrap();
client.read_to_end(&mut received).unwrap();
assert_eq!(received,response);

// a3_proxy_first
let done_result = done.recv_timeout(std::time::Duration::from_secs(1));
drop(client);
mock_handle.join().unwrap();
pipe_handle.join().unwrap();
assert!(done_result.is_ok());
```

- [ ] `cargo test -p mehh-sandbox --lib a3_` trên Linux phải thấy thiếu phản hồi hoặc BrokenPipe ở mock.
- [ ] Chỉ đổi shutdown của unix_write sang Write, giữ tcp_write Both. Chiều ngược chạy trên thread hiện tại, sau đó join duy nhất t1.
- [ ] Chạy lại A3 trên Linux và macOS, mỗi nơi 2 passed.
- [ ] `git commit -m "preserve bridge responses after TCP half-close"`

### Task 4: Kiểm tra header trước chuyển tiếp

**Files:** Modify/Test `crates/mehh-sandbox/src/net_proxy.rs`.

**Interfaces:** `async fn read_header_lines<R: AsyncRead + Unpin>(reader: &mut BufReader<R>) -> Result<Vec<String>, &'static str>`.

- [ ] **A4 RED** Viết Tokio test `a4_header_controls`. Dùng duplex với `handle_proxy_conn`, policy Off và `Mutex::new(BlockedLog::default())`. Gửi GET hợp lệ với header `X-Foo: 1\rTransfer-Encoding: chunked\r\n`, đọc reply dưới timeout 2s. Dùng tokio::io::duplex(4096), đặt timeout 2s quanh tokio::join! của future server sở hữu đầu server và future client ghi đủ request, shutdown chiều ghi rồi đọc tới EOF. Khi policy Off, RED trả 403, GREEN trả 400.

```rust
assert!(reply.starts_with("HTTP/1.1 400 Bad Request"));
for byte in [0, 1, 13, 31, 127] {
    let line = [b'X',b':',byte,b'a',13,10,13,10];
    assert!(read_header_lines(&mut BufReader::new(&line[..])).await.is_err());
}
let mut r = BufReader::with_capacity(1,&b"X:\ta\r\n\r\n"[..]);
assert_eq!(read_header_lines(&mut r).await.unwrap(), ["X:\ta"]);
```

- [ ] `cargo test -p mehh-sandbox --lib a4_header_controls` phải thiếu 400.
- [ ] Sau khi bỏ tối đa một CR cuối, từ chối byte dưới 0x20 trừ HTAB và byte 0x7f trên mọi dòng, giữ deadline và giới hạn kích thước.
- [ ] Chạy lại A4, yêu cầu PASS.
- [ ] `git commit -m "reject control bytes in proxy headers"`

### Task 5: Chặn metadata độc lập với private IP

**Files:** Modify/Test `crates/mehh-sandbox/src/net_proxy.rs`.

**Interfaces:** `async fn resolve_and_validate_target(host: &str, port: u16, is_connect: bool, policy: &ProxyPolicy) -> Result<Vec<SocketAddr>, ResolveTargetError>`.

- [ ] **A5 RED** Viết Tokio test `a5_metadata_floor`, chỉ resolve, không mở kết nối. Tách vòng lọc sau DNS hiện có nguyên trạng thành `fn filter_target_addrs(addrs: impl IntoIterator<Item=SocketAddr>, policy: &ProxyPolicy) -> Result<Vec<SocketAddr>, ResolveTargetError>` để thử tập hỗn hợp không dùng DNS thật. Chạy các IP trước hostname, chỉ thử hostname sau khi đã cài chặn trước DNS.

```rust
let p = ProxyPolicy { mode:NetworkMode::Full,allow_private_ips:true,..Default::default() };
for host in ["169.254.169.254","100.100.100.200","192.0.0.192","fd00:ec2::254","fe80::1",
             "64:ff9b::169.254.169.254","2002:a9fe:a9fe::1","2001:0000:a9fe:a9fe::1",
             "2001:0:4136:e378:8000:63bf:5601:5601","64:ff9b:1::169.254.169.254",
             "::ffff:169.254.169.254","metadata.google.internal","metadata.goog","METADATA.GOOG."] {
    assert!(matches!(resolve_and_validate_target(host,443,true,&p).await,
                     Err(ResolveTargetError::PolicyBlocked(_))));
}
assert!(resolve_and_validate_target("127.0.0.1",443,true,&p).await.is_ok());
let local: SocketAddr = "127.0.0.1:443".parse().unwrap();
let meta: SocketAddr = "169.254.169.254:443".parse().unwrap();
assert_eq!(filter_target_addrs([meta, local], &p).unwrap(), vec![local]);
```

- [ ] `cargo test -p mehh-sandbox --lib a5_metadata_floor` phải thấy IP đầu được chấp nhận.
- [ ] Trước lookup_host, chuẩn hóa host (dấu chấm cuối, ngoặc IP) rồi chặn hostname và IP literal bị cấm qua parse::<IpAddr>(). Lọc từng IP sau DNS trước allow_private_ips và ip_validator. Sao khớp `is_always_blocked_hostname(&str) -> bool` và `is_always_blocked_ip(IpAddr) -> bool` với toàn bộ vector test_always_blocked_metadata_floor của `crates/mehh-ai/src/http_safety.rs` bằng hàm private trong sandbox. Giữ DnsFailed cho tập rỗng và PolicyBlocked nếu lọc hết. Không thêm dependency.
- [ ] Chạy lại A5, yêu cầu PASS.
- [ ] `git commit -m "enforce metadata exclusions in sandbox proxy"`

### Task 6: Lọc environment Windows

**Files:** Modify/Test `crates/mehh-sandbox/src/backend/windows.rs`.

**Interfaces:** `build_unicode_env_block(extra_env: &[(String,String)], explicit_env: &[(String,String)], strip_inherited_proxy: bool) -> Result<Vec<u16>,SandboxError>`.

- [ ] **A6 RED** Viết test Windows `a6_env_sources`. Trong process test con cô lập, truyền BASH_ENV và LD_PRELOAD qua Command::env, không đổi môi trường cha. Lặp hai lần với explicit rỗng và explicit chứa BASH_ENV, LD_PRELOAD, HTTP_PROXY, ftp_proxy. Tách UTF-16 theo NUL, lấy key trước dấu bằng, uppercase. Dùng Command::new(std::env::current_exe().unwrap()) với filter a6_env_sources, env MEHH_A6_CHILD=1 và HTTP_PROXY giả. Cha khi thiếu sentinel chỉ spawn, assert exit success và return. Con khi có sentinel chạy assertions, không spawn lại.

```rust
let block = build_unicode_env_block(&[], &explicit, true).unwrap();
let text = String::from_utf16(&block).unwrap();
for entry in text.split('\0').filter(|s| !s.is_empty()) {
    let key = entry.split('=').next().unwrap().to_ascii_uppercase();
    assert!(!crate::redact::is_dangerous_wrapper_env_key(&key));
    assert!(!crate::redact::is_proxy_env_key(&key));
}
assert!(block.ends_with(&[0,0]));
// Chỉ trong lượt explicit không rỗng với HTTP_PROXY=http://example.invalid:8080
let trusted = [("HTTP_PROXY".into(),"http://127.0.0.1:9001".into())];
for (extra, strip, expected) in [
    (&trusted[..], true, "http://127.0.0.1:9001"),
    (&[][..], false, "http://example.invalid:8080"),
] {
    let buf = build_unicode_env_block(extra, &explicit, strip).unwrap();
    let env = String::from_utf16(&buf).unwrap();
    let mut proxy = vec![];
    for (k,v) in env.split('\0').filter_map(|s| s.split_once('=')) {
        assert!(!crate::redact::is_dangerous_wrapper_env_key(k));
        if k.eq_ignore_ascii_case("HTTP_PROXY") { proxy.push(v); }
    }
    assert_eq!(proxy, vec![expected]);
}
```

- [ ] `cargo test -p mehh-sandbox --lib a6_env_sources` trên Windows phải thấy key bị cấm.
- [ ] Áp dụng hai predicate trên cho inherited và explicit, predicate proxy chỉ khi strip bật. Giữ xác thực key/value và chèn extra_env tin cậy cuối.
- [ ] Chạy lại A6 và `cargo test -p mehh-sandbox --lib windows_env_block`, yêu cầu PASS.
- [ ] `git commit -m "filter Windows sandbox environment sources"`

### Task 7: Phân biệt slug và token URL

**Files:** Modify/Test `crates/mehh-ai/src/http_safety.rs`.

**Interfaces:** `has_sensitive_token_prefix(raw: &str) -> bool` được gọi cho cả segment thô và đã decode.

- [ ] **A7 RED** Viết `a7_extract_slug`.

```rust
let ok = |s: &str| is_eligible_for_remote_extract(
    &reqwest::Url::parse(&format!("https://example.com/{s}")).unwrap()).is_ok();
for s in ["docs/sk-learn","pypi-mirror","hf_hub","xai-grok","xai-grok-beta","Bearer%20docs"] { assert!(ok(s)); }
for s in ["sk-proj-0123456789abcdef","ghp_0123456789abcdefghij","AKIA0123456789ABCDEF",
          "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.c2lnbmVk","hf_0123456789abcdefghij",
          "eyJhbGciOiJIUzI1NiJ9","xai-Abcd1234","Bearer%20sk-ant-123456",
          "sk%2DAb1234567890Ab1234567890"] { assert!(!ok(s)); }
```

- [ ] `cargo test -p mehh-ai --lib a7_extract_slug` phải từ chối sk-learn.
- [ ] Dùng `fn path_segment_has_secret(raw: &str) -> bool` cho segment thô và đã decode. Trim rồi bỏ tiền tố Bearer kèm space không phân biệt hoa thường và trim_start, tiếp tục kiểm tra token. Giữ chặn bảo thủ cho sk-ant-, eyJ (fixture chỉ có header ở dòng 898, đồng thời phủ JWT 3 phần base64url với chữ ký 8 byte), query và fragment. Với prefix path mơ hồ áp ngưỡng và lớp ký tự STRONG_PREFIXES trong `crates/mehh-sandbox/src/redact.rs`. sk- chung cần ≥24, xai- cần ≥8, cả hai cần ít nhất hai nhóm ASCII trong chữ hoa, chữ thường, số. Riêng xai- dài ≥16 vẫn chặn nếu toàn ký tự token. Giữ fixture dòng 895, 1067, 1112.
- [ ] Chạy lại A7, `cargo test -p mehh-ai --lib http_safety` và `cargo test -p mehh-tools --lib`, yêu cầu PASS.
- [ ] `git commit -m "distinguish documentation slugs from token-shaped URL paths"`

### Task 8: TUI C1 và bidi

**Files:** Modify/Test `crates/mehh-tui/src/ansi.rs`.

**Interfaces:** `sanitize_terminal_text_owned(s: &str, allow_newlines: bool) -> String`, `scan_string_terminated_seq(b: &[u8], start: usize) -> usize`.

- [ ] **A8 RED** Viết `a8_c1_payload`.

```rust
assert_eq!(sanitize_terminal_text("\u{9b}31mhello\u{9b}0m",false),"hello");
assert_eq!(sanitize_terminal_text("\x1b]0;title\u{9c}visible",false),"visible");
assert_eq!(sanitize_terminal_text("a\u{200e}b\u{200f}c",false),"abc");
for intro in ['\u{90}','\u{98}','\u{9d}','\u{9e}','\u{9f}'] {
    assert_eq!(sanitize_terminal_text(&format!("{intro}名\u{9c}ok"),false),"ok");
}
assert_eq!(sanitize_terminal_text("a\u{9b}b",false),"a");
assert_eq!(sanitize_terminal_text("a\u{9d}title\nb",true),"a\nb");
let long = format!("\x1b]{}TAIL","名".repeat(1024));
assert_eq!(sanitize_terminal_text(&long,false),"TAIL");
let apc = format!("\x1b_{}\x1b\\","x".repeat(2048));
assert_eq!(ansi_code_len(&apc,0),apc.len());
assert_eq!(visible_width(&apc),0);
assert_eq!(extract_apc_sequences(&apc),apc);
```

- [ ] `cargo test -p mehh-tui --lib a8_c1_payload` hiện còn 31m.
- [ ] Thêm LRM/RLM vào predicate dùng chung. Nhận ST UTF-8 trong scan_string_terminated_seq, giữ đường render ESC dài không giới hạn cho ansi_code_len, visible_width và extract_apc_sequences. Xử lý CSI C1 và năm introducer C1 ngay trong sanitize_terminal_text_owned. Chỉ đường sanitize giới hạn CSI và string (ESC lẫn C1) ở 1024 scalar sau introducer, không gọi scanner không giới hạn trước. Tiêu thụ tới final/BEL/ST tương ứng hoặc hết ngân sách rồi tiếp tục tại biên UTF-8, dừng trước CR/LF theo unicode.rs. Với CSI gặp ký tự ngoài grammar bỏ introducer, xử lý lại ký tự đó. Giữ test Cow::Owned dòng 1805 vì chỉ kiểm tra cấp phát. Thay cặp introducer C1 liên tiếp chưa kết thúc trong payload dòng 1794 bằng C1 không mở chuỗi (U+0085, U+0080), giữ kỳ vọng abc và thêm test riêng cho control string chưa kết thúc.
- [ ] Chạy lại A8 và toàn bộ lib, yêu cầu PASS.
- [ ] `git commit -m "bound terminal escape scans and consume C1 sequences"`

## Đối chiếu follow-up

- [ ] #5 Kiểm tra `crates/mehh-sandbox/src/prepare.rs` và `backend/bwrap.rs`. Ghi vào báo cáo Linux rằng mask áp dụng theo đường dẫn đã tìm thấy, scan tối đa depth 12, 2048 thư mục, 512 file. Vượt depth hoặc lỗi đọc có thể bị bỏ qua. Không ro-bind toàn bộ cha vì ảnh hưởng WorkspaceWrite. Tách thay đổi phạm vi mount thành quyết định riêng.
- [ ] #6 Xác nhận `prepare.rs` vẫn thêm cả hai tên Cargo credentials vào deny_read_paths và `backend/seatbelt.rs` tiêu thụ danh sách. Đóng nếu khớp.
- [ ] #7 Đối chiếu `crates/mehh-tools/src/bash.rs` và `core/shell.rs` với ShellDialect::for_tool_on_host. WindowsPowerShellCompat khớp PowerShell. Đóng nếu vẫn khớp.
