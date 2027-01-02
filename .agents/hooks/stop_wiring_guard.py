#!/usr/bin/env python3
"""Zero-latency Stop lifecycle hook preventing half-wired edits and logic duplication in Mehhcode."""

from __future__ import annotations

import json
import pathlib
import re
import sys
import tempfile

HOST_DEFAULT_PATS = [
    line.strip()
    for line in (
        pathlib.Path(__file__).resolve().parents[1] / "host_default_calls.txt"
    ).read_text(encoding="utf-8-sig").splitlines()
    if line.strip() and not line.lstrip().startswith("#")
]

GENERIC_FILENAMES = {
    "mod.rs",
    "lib.rs",
    "tool.rs",
    "runner.rs",
    "config.rs",
    "policy.rs",
    "input.rs",
    "types.rs",
}

EDIT_TOOL_NAMES = {
    "edit_file",
    "write_file",
    "replace_file_content",
    "multi_replace_file_content",
    "write_to_file",
}
READ_TOOL_NAMES = {"read_file", "view_file"}

SEARCH_CMD_RE = re.compile(r"\b(rg|grep|git\s+grep|Select-String)\b", re.IGNORECASE)
VERIFY_CMD_RE = re.compile(r"^cargo(?:\s+\+\S+)?\s+(test|check|clippy)\b")
CARGO_TEST_RE = re.compile(r"^cargo(?:\s+\+\S+)?\s+test\b")
VERBATIM_STRIP_RE = re.compile(r'strip_prefix\(\s*(?:r(#*)"\\\\\?\\"\1|"\\\\\\\\\?\\\\")\s*\)')
EXIT_CODE_RE = re.compile(r"^Command exited with code (\d+)\.", re.MULTILINE)
FASTSH_FAIL_RE = re.compile(
    r"(?:^Encountered error in tool execution:|MCP tool call .* timed out|\[\d+(?:\.\d+)?(?:ms|s)\s*·[^\]]*(?:\bexit\s+[1-9]\d*|\b[1-9]\d*\s+failed)\b)",
    re.MULTILINE,
)
FASTSH_OK_RE = re.compile(
    r"(?:\[\d+(?:\.\d+)?(?:ms|s)\s*·\s*(?:built-in|external|\d+\s+jobs?(?:\s*·[^\]]*)?)\]|\bThe output was large and was saved to:\s*file:///([^\s\r\n]+))",
    re.MULTILINE,
)
BG_TASK_ID_RE = re.compile(r"background task with task id:\s*([^\s\r\n]+)")
SYS_TASK_FINISH_RE = re.compile(r'(?:^|\bcontent=)Task id "([^"]+)" finished with result:', re.MULTILINE)
FD_REDIR_RE = re.compile(r"^\d*>&\d+$")
LIBTEST_VALUE_FLAGS = {"--test-threads", "--format", "--color", "--logfile"}
PWSH_EXIT_IF_RE = re.compile(
    r"^\s*if\s*\(\s*\$LASTEXITCODE\s*-ne\s*0\s*\)\s*\{[^}]*\bexit\b[^}]*\}\s*$",
    re.IGNORECASE,
)
PWSH_CAPTURE_EC_RE = re.compile(
    r"^\s*\$([A-Za-z_][A-Za-z0-9_]*)\s*=\s*\$LASTEXITCODE\s*$",
    re.IGNORECASE,
)

REQUIRED_GUARDRAIL_SUITES = (
    "anti_drift_guardrails",
    "workspace_guardrails",
    "wiring_contracts",
)

CARGO_VALUE_FLAGS = {
    "-p",
    "--package",
    "--target-dir",
    "--features",
    "-F",
    "--profile",
    "--jobs",
    "-j",
    "--target",
    "--color",
    "--message-format",
    "--config",
    "-Z",
    "--bin",
    "--example",
    "--bench",
    "--test",
}


def strip_leading_dot_slash(s: str) -> str:
    return re.sub(r"^(?:\./)+", "", s)


def is_pure_test_rs(rel: str) -> bool:
    return rel.endswith("/tests.rs") or "/tests/" in rel


def is_prod_crate_rs(rel: str) -> bool:
    return rel.startswith("crates/") and rel.endswith(".rs") and not is_pure_test_rs(rel)


def is_ident_char(ch: str) -> bool:
    return ch.isalnum() or ch == "_"


def decode_arg_str(val: object) -> str | None:
    if not isinstance(val, str):
        return None
    s = val.strip()
    if s.startswith('"'):
        try:
            decoded = json.loads(s)
            if isinstance(decoded, str):
                return decoded
        except json.JSONDecodeError:
            pass
    return val


def decode_arg_dict(val: object) -> dict | None:
    if isinstance(val, dict):
        return val
    if not isinstance(val, str):
        return None
    s = val.strip()
    if not s:
        return None
    try:
        decoded = json.loads(s)
        if isinstance(decoded, str):
            decoded = json.loads(decoded)
        return decoded if isinstance(decoded, dict) else None
    except json.JSONDecodeError:
        return None


def parse_fastsh_exit_code(content: str) -> int:
    if FASTSH_FAIL_RE.search(content):
        return -1
    m_ok = FASTSH_OK_RE.search(content)
    if not m_ok:
        return -1
    saved_uri = m_ok.group(1)
    if saved_uri:
        local_raw = saved_uri.lstrip("/") if len(saved_uri) > 2 and saved_uri[2] == ":" else saved_uri
        saved_path = pathlib.Path(local_raw)
        if saved_path.is_file():
            try:
                size = saved_path.stat().st_size
                with saved_path.open("rb") as fh:
                    if size > 1024:
                        fh.seek(size - 1024)
                    tail = fh.read().decode("utf-8", errors="replace")
                if FASTSH_FAIL_RE.search(tail):
                    return -1
            except OSError:
                pass
    return 0


def normalize_rel_path(raw: str, repo_root: pathlib.Path) -> str | None:
    norm = raw.strip().replace("\\", "/")
    root_norm = str(repo_root.resolve()).replace("\\", "/").rstrip("/")
    if norm.lower().startswith(root_norm.lower() + "/"):
        return strip_leading_dot_slash(norm[len(root_norm) + 1 :])
    p = pathlib.Path(raw)
    if p.is_absolute():
        try:
            return strip_leading_dot_slash(p.resolve().relative_to(repo_root.resolve()).as_posix())
        except ValueError:
            return None
    return strip_leading_dot_slash(norm)


def load_wiring_manifest(repo_root: pathlib.Path) -> tuple[dict | None, str | None]:
    manifest_path = repo_root / ".agents" / "wiring_manifest.json"
    if not manifest_path.is_file():
        return None, "Missing `.agents/wiring_manifest.json` (fail-closed)."
    try:
        data = json.loads(manifest_path.read_text(encoding="utf-8"))
    except Exception as exc:
        return None, f"Invalid `.agents/wiring_manifest.json`: {exc}"
    if not isinstance(data, dict):
        return None, "Invalid `.agents/wiring_manifest.json`: root must be a JSON object."
    for key in (
        "legacy_verbatim_strip_files",
        "sibling_families",
        "tracked_registries",
        "registry_consumers",
        "directional_wiring",
    ):
        if key not in data:
            return None, f"Invalid `.agents/wiring_manifest.json`: missing `{key}`."
    if not isinstance(data["legacy_verbatim_strip_files"], list):
        return None, "Invalid `.agents/wiring_manifest.json`: `legacy_verbatim_strip_files` must be a list."
    if (
        not isinstance(data["sibling_families"], dict)
        or not isinstance(data["tracked_registries"], dict)
        or not isinstance(data["registry_consumers"], dict)
        or not isinstance(data["directional_wiring"], dict)
    ):
        return (
            None,
            "Invalid `.agents/wiring_manifest.json`: `sibling_families`, `tracked_registries`, `registry_consumers`, and `directional_wiring` must be objects.",
        )
    return data, None


def parse_outer_attr_end(buf: str, start: int) -> tuple[int, str] | None:
    n = len(buf)
    if start >= n or buf[start] != "#":
        return None
    i = start + 1
    while i < n and buf[i].isspace():
        i += 1
    if i >= n or buf[i] != "[":
        return None
    inner_start = i + 1
    depth = 1
    i += 1
    while i < n and depth > 0:
        if buf[i] == "[":
            depth += 1
        elif buf[i] == "]":
            depth -= 1
        i += 1
    if depth != 0:
        return None
    inner_end = i - 1
    compact = "".join(ch for ch in buf[inner_start:inner_end] if not ch.isspace())
    return i, compact


def read_word(buf: str, pos: int) -> tuple[str, int]:
    end = pos
    n = len(buf)
    while end < n and is_ident_char(buf[end]):
        end += 1
    return buf[pos:end], end


def skip_ws(buf: str, pos: int) -> int:
    n = len(buf)
    while pos < n and buf[pos].isspace():
        pos += 1
    return pos


def find_annotated_node_end(buf: str, cursor: int) -> int:
    n = len(buf)
    peek = skip_ws(buf, cursor)

    first_kw = ""
    while True:
        peek = skip_ws(buf, peek)
        if peek >= n or not is_ident_char(buf[peek]):
            first_kw = ""
            break
        word, next_pos = read_word(buf, peek)
        if word == "pub":
            peek = skip_ws(buf, next_pos)
            if peek < n and buf[peek] == "(":
                p = 1
                peek += 1
                while peek < n and p > 0:
                    if buf[peek] == "(":
                        p += 1
                    elif buf[peek] == ")":
                        p -= 1
                    peek += 1
        elif word in ("default", "async", "unsafe"):
            after = skip_ws(buf, next_pos)
            if after < n and buf[after] == "{":
                peek = after
                first_kw = ""
                break
            peek = after
        elif word == "extern":
            after = skip_ws(buf, next_pos)
            next_word, _ = read_word(buf, after)
            if next_word in ("fn", "crate") or (after < n and buf[after] == "{"):
                peek = after
            else:
                first_kw = "extern"
                break
        elif word == "const":
            after = skip_ws(buf, next_pos)
            next_word, _ = read_word(buf, after)
            if next_word in ("fn", "unsafe", "extern"):
                peek = after
            else:
                first_kw = "const"
                break
        else:
            first_kw = word
            break

    p = 0
    b = 0
    c = 0

    if first_kw in ("use", "type", "static", "const", "crate", "let"):
        k = cursor
        while k < n:
            ch = buf[k]
            if ch == "(":
                p += 1
            elif ch == ")":
                if p == 0 and b == 0 and c == 0:
                    return k
                p -= 1
            elif ch == "[":
                b += 1
            elif ch == "]":
                if p == 0 and b == 0 and c == 0:
                    return k
                b -= 1
            elif ch == "{":
                c += 1
            elif ch == "}":
                if p == 0 and b == 0 and c == 0:
                    return k
                c -= 1
            elif ch == ";" and p == 0 and b == 0 and c == 0:
                return k + 1
            k += 1
        return n

    if (peek < n and buf[peek] == "{") or first_kw in (
        "mod",
        "fn",
        "struct",
        "enum",
        "union",
        "trait",
        "impl",
        "extern",
        "macro_rules",
        "if",
        "while",
        "for",
        "loop",
        "match",
    ):
        entered_body = False
        k = cursor
        while k < n:
            ch = buf[k]
            if ch == "(":
                p += 1
            elif ch == ")":
                if p == 0 and b == 0 and c == 0:
                    return k
                p -= 1
            elif ch == "[":
                b += 1
            elif ch == "]":
                if p == 0 and b == 0 and c == 0:
                    return k
                b -= 1
            elif ch == "{":
                if p == 0 and b == 0 and c == 0:
                    entered_body = True
                c += 1
            elif ch == "}":
                if p == 0 and b == 0 and c == 0:
                    return k
                c -= 1
                if entered_body and p == 0 and b == 0 and c == 0:
                    after = skip_ws(buf, k + 1)
                    next_kw, _ = read_word(buf, after)
                    if first_kw == "if" and next_kw == "else":
                        entered_body = False
                    else:
                        return k + 1
            elif ch == ";" and not entered_body and p == 0 and b == 0 and c == 0:
                return k + 1
            k += 1
        return n

    entered_brace = False
    k = cursor
    while k < n:
        ch = buf[k]
        if ch == "(":
            p += 1
        elif ch == ")":
            if p == 0 and b == 0 and c == 0:
                return k
            p -= 1
        elif ch == "[":
            b += 1
        elif ch == "]":
            if p == 0 and b == 0 and c == 0:
                return k
            b -= 1
        elif ch == "{":
            if p == 0 and b == 0 and c == 0:
                entered_brace = True
            c += 1
        elif ch == "}":
            if p == 0 and b == 0 and c == 0:
                return k
            c -= 1
            if entered_brace and p == 0 and b == 0 and c == 0:
                return k + 1
        elif ch in (",", ";") and p == 0 and b == 0 and c == 0:
            return k + 1
        k += 1
    return n


def is_cfg_all_body_test(inner: str) -> bool:
    def matches_test(item: str) -> bool:
        if item == "test":
            return True
        if item.startswith("all(") and item.endswith(")"):
            return is_cfg_all_body_test(item[4:-1])
        return False

    depth = 0
    start = 0
    for idx, ch in enumerate(inner):
        if ch == "(":
            depth += 1
        elif ch == ")":
            depth = max(0, depth - 1)
        elif ch == "," and depth == 0:
            if matches_test(inner[start:idx]):
                return True
            start = idx + 1
    return matches_test(inner[start:])


def is_cfg_test_attr(compact: str) -> bool:
    if compact == "cfg(test)":
        return True
    if compact.startswith("cfg(all(") and compact.endswith("))"):
        return is_cfg_all_body_test(compact[8:-2])
    return False


def strip_cfg_test_and_comments(src: str) -> tuple[str, str]:
    """Return (comment_free_prod, code_only_prod) ignoring #[cfg(test)] blocks."""
    n = len(src)
    comment_free = list(src)
    code_only = list(src)

    def blank_range(buf: list[str], start: int, end: int) -> None:
        for k in range(start, end):
            if buf[k] != "\n":
                buf[k] = " "

    i = 0
    while i < n:
        ch = src[i]
        prev_is_ident = i > 0 and is_ident_char(src[i - 1])

        if ch == "/" and i + 1 < n and src[i + 1] == "/":
            start = i
            nl = src.find("\n", i + 2)
            end = n if nl == -1 else nl
            blank_range(comment_free, start, end)
            blank_range(code_only, start, end)
            i = end
            continue

        if ch == "/" and i + 1 < n and src[i + 1] == "*":
            start = i
            depth = 1
            i += 2
            while i < n and depth > 0:
                if src[i : i + 2] == "/*":
                    depth += 1
                    i += 2
                elif src[i : i + 2] == "*/":
                    depth -= 1
                    i += 2
                else:
                    i += 1
            blank_range(comment_free, start, i)
            blank_range(code_only, start, i)
            continue

        if ch in ("r", "b", "c") and not prev_is_ident:
            r_pos = i if ch == "r" else (i + 1 if i + 1 < n and src[i + 1] == "r" else -1)
            if r_pos != -1:
                j = r_pos + 1
                while j < n and src[j] == "#":
                    j += 1
                if j < n and src[j] == '"':
                    hashes = j - (r_pos + 1)
                    end_pat = '"' + ("#" * hashes)
                    pos = src.find(end_pat, j + 1)
                    end = n if pos == -1 else pos + len(end_pat)
                    blank_range(code_only, i, end)
                    i = end
                    continue

        if ch == '"' or (ch in ("b", "c") and not prev_is_ident and i + 1 < n and src[i + 1] == '"'):
            start = i
            i += 1 if ch == '"' else 2
            while i < n:
                if src[i] == "\\" and i + 1 < n:
                    i += 2
                elif src[i] == '"':
                    i += 1
                    break
                else:
                    i += 1
            blank_range(code_only, start, i)
            continue

        char_quote = -1
        if ch == "'":
            char_quote = i
        elif not prev_is_ident and ch == "b" and i + 1 < n and src[i + 1] == "'":
            char_quote = i + 1
        if char_quote != -1:
            q = char_quote
            if q + 3 < n and src[q + 1] == "\\":
                limit = min(q + 16, n)
                end_q = -1
                k = q + 3
                while k < limit and src[k] != "\n":
                    if src[k] == "'":
                        end_q = k
                        break
                    k += 1
                if end_q != -1:
                    blank_range(code_only, i, end_q + 1)
                    i = end_q + 1
                    continue
            elif q + 2 < n and src[q + 1] not in ("'", "\n") and src[q + 2] == "'":
                blank_range(code_only, i, q + 3)
                i = q + 3
                continue

        i += 1

    code_str = "".join(code_only)
    idx = 0
    while idx < n:
        if code_str[idx] == "#":
            parsed = parse_outer_attr_end(code_str, idx)
            if parsed is not None:
                cursor, compact = parsed
                if is_cfg_test_attr(compact):
                    while True:
                        ws = skip_ws(code_str, cursor)
                        nxt = parse_outer_attr_end(code_str, ws)
                        if nxt is not None:
                            cursor = nxt[0]
                        else:
                            cursor = ws
                            break
                    node_end = find_annotated_node_end(code_str, cursor)
                    blank_range(comment_free, idx, node_end)
                    blank_range(code_only, idx, node_end)
                    idx = node_end
                    continue
                idx = cursor
                continue
        idx += 1

    return "".join(comment_free), "".join(code_only)


def extract_brace_body(src: str, start_idx: int) -> tuple[int, str] | None:
    open_idx = src.find("{", start_idx)
    if open_idx == -1:
        return None
    depth = 0
    for idx in range(open_idx, len(src)):
        ch = src[idx]
        if ch == "{":
            depth += 1
        elif ch == "}":
            depth -= 1
            if depth == 0:
                return open_idx, src[open_idx : idx + 1]
    return None


def preceded_by_non_literal_kw(src: str, ident_start: int) -> bool:
    before = src[:ident_start].rstrip()
    while before.endswith("::"):
        before = before[:-2].rstrip()
        end = len(before)
        while end > 0 and is_ident_char(before[end - 1]):
            end -= 1
        if end == len(before):
            break
        before = before[:end].rstrip()
    if before.endswith("->"):
        return True
    for kw in ("struct", "let", "impl", "trait", "enum"):
        if before.endswith(kw):
            idx = len(before) - len(kw)
            if idx == 0 or not is_ident_char(before[idx - 1]):
                return True
    return False


def has_struct_update_rest(brace_body: str) -> bool:
    n = len(brace_body)
    if n < 2 or brace_body[0] != "{":
        return False
    paren_depth = 0
    bracket_depth = 0
    brace_depth = 1
    last_non_ws = "{"
    i = 1
    while i < n:
        ch = brace_body[i]
        if brace_depth == 1 and paren_depth == 0 and bracket_depth == 0:
            if brace_body[i : i + 2] == ".." and (i + 2 >= n or brace_body[i + 2] != "."):
                if last_non_ws in ("{", ","):
                    j = i + 2
                    while j < n and brace_body[j].isspace():
                        j += 1
                    if j < n and brace_body[j] != "}":
                        return True
        if ch == "(":
            paren_depth += 1
        elif ch == ")":
            paren_depth = max(0, paren_depth - 1)
        elif ch == "[":
            bracket_depth += 1
        elif ch == "]":
            bracket_depth = max(0, bracket_depth - 1)
        elif ch == "{":
            brace_depth += 1
        elif ch == "}":
            brace_depth -= 1
            if brace_depth == 0:
                break
        if not ch.isspace():
            last_non_ws = ch
        i += 1
    return False


def find_struct_update_shorthands(code_only: str, struct_name: str) -> list[int]:
    lines_out: list[int] = []
    for m in re.finditer(rf"\b{re.escape(struct_name)}\s*\{{", code_only):
        if preceded_by_non_literal_kw(code_only, m.start()):
            continue
        res = extract_brace_body(code_only, m.start())
        if not res:
            continue
        open_idx, body = res
        if has_struct_update_rest(body):
            lineno = code_only[:open_idx].count("\n") + 1
            lines_out.append(lineno)
    return lines_out


def find_fn_body_struct_shorthands(
    code_only: str, fn_sig_prefixes: list[str], struct_names: tuple[str, ...]
) -> list[tuple[str, int]]:
    hits: list[tuple[str, int]] = []
    for prefix in fn_sig_prefixes:
        from_idx = 0
        while True:
            start = code_only.find(prefix, from_idx)
            if start == -1:
                break
            from_idx = start + 1
            if start > 0 and is_ident_char(code_only[start - 1]):
                continue
            res = extract_brace_body(code_only, start)
            if not res:
                continue
            fn_open_idx, fn_body = res
            base_line = code_only[:fn_open_idx].count("\n")
            for sname in struct_names:
                for rel_line in find_struct_update_shorthands(fn_body, sname):
                    hits.append((prefix, base_line + rel_line))
    return hits


def find_disallowed_execpolicy_imports(code_only: str) -> list[tuple[int, str]]:
    hits: list[tuple[int, str]] = []
    n = len(code_only)
    for m in re.finditer(r"\buse\s+", code_only):
        start = m.start()
        if start >= 2 and code_only[start - 2 : start] == "r#":
            continue
        semi = code_only.find(";", m.end())
        stmt_end = n if semi == -1 else semi + 1
        stmt = code_only[start:stmt_end]
        if not re.search(r"\bmehh_execpolicy::", stmt):
            continue
        lineno = code_only[:start].count("\n") + 1
        for helper in ("check_prefix", "safe_rule_prefix", "is_dangerous_prefix"):
            if re.search(rf"\b{helper}\b", stmt):
                hits.append((lineno, helper))
        if "::*" in stmt or re.search(r"[{,]\s*\*\s*[,}]", stmt):
            hits.append((lineno, "*"))
    return hits


def scan_prod_file_anti_drift(rel: str, src: str, legacy_verbatim_files: set[str]) -> list[str]:
    comment_free, code_only = strip_cfg_test_and_comments(src)
    issues: list[str] = []

    if rel != "crates/mehh-execpolicy/src/lib.rs":
        for idx, line in enumerate(code_only.splitlines(), start=1):
            for pat in HOST_DEFAULT_PATS:
                if pat in line:
                    issues.append(f"{rel}:{idx}: avoid `{pat}` in production; use explicit `ShellDialect::for_tool`")
            if "detect_outbound_egress_command(" in line and not (
                rel == "crates/mehh-coding-agent/src/tool_inspection.rs"
                and "fn detect_outbound_egress_command(" in line
            ):
                issues.append(f"{rel}:{idx}: use `detect_outbound_egress_for_tool` instead of `detect_outbound_egress_command`")
            if re.search(r"\bstruct\s+PosixCaseTracker\b", line):
                issues.append(f"{rel}:{idx}: duplicate `struct PosixCaseTracker`; reuse `mehh_execpolicy::PosixCaseTracker`")
        for lineno, sym in find_disallowed_execpolicy_imports(code_only):
            issues.append(
                f"{rel}:{lineno}: avoid importing host-default `mehh_execpolicy::{sym}`; use explicit `*_for_dialect` APIs"
            )

    if rel != "crates/mehh-coding-agent/src/agent_session/tools.rs":
        for idx, line in enumerate(code_only.splitlines(), start=1):
            if "SubagentTool::new(" in line:
                issues.append(
                    f"{rel}:{idx}: duplicate `SubagentTool::new(` outside `agent_session/tools.rs`; reuse `AgentSession::build_subagent_tool`"
                )

    if rel != "crates/mehh-coding-agent/src/models_config.rs":
        for idx, line in enumerate(code_only.splitlines(), start=1):
            if "ModelRegistry::load_default(" in line:
                issues.append(
                    f"{rel}:{idx}: unscoped `ModelRegistry::load_default(`; use `ModelRegistry::load_or_default(...)` with active config path"
                )

    if rel == "crates/mehh-coding-agent/src/subagent/mod.rs":
        for lineno in find_struct_update_shorthands(code_only, "SubagentTool"):
            issues.append(
                f"{rel}:{lineno}: avoid `..` struct-update shorthand in `SubagentTool`; forward all fields explicitly"
            )
        for prefix, lineno in find_fn_body_struct_shorthands(
            code_only,
            ["fn clone_for_child("],
            ("Self", "SubagentTool"),
        ):
            issues.append(
                f"{rel}:{lineno}: avoid `..` struct-update shorthand inside `{prefix}` so child subagents forward all fields"
            )

    if rel == "crates/mehh-coding-agent/src/agent_session/mod.rs":
        for lineno in find_struct_update_shorthands(code_only, "ToolRuntimeOptions"):
            issues.append(
                f"{rel}:{lineno}: avoid `..Default::default()` in `ToolRuntimeOptions`; construct all fields explicitly"
            )

    if rel == "crates/mehh-coding-agent/src/settings.rs":
        for prefix, lineno in find_fn_body_struct_shorthands(
            code_only,
            ["pub fn merge(", "fn merge_web_settings(", "fn merge_sandbox_settings("],
            ("Settings", "WebSettings", "SandboxSettings"),
        ):
            issues.append(
                f"{rel}:{lineno}: avoid `..` struct-update shorthand inside `{prefix}` so new settings fields cannot be dropped"
            )

    for idx, line in enumerate(comment_free.splitlines(), start=1):
        if rel != "crates/mehh-execpolicy/src/lib.rs" and 'strip_suffix(".exe")' in line:
            issues.append(f"{rel}:{idx}: duplicate `.strip_suffix(\".exe\")`; reuse `mehh_execpolicy::executable_key`")
        if rel != "crates/mehh-coding-agent/src/audit.rs" and any(
            pat in line
            for pat in (
                '"bash" | "powershell"',
                '"bash"|"powershell"',
                '"powershell" | "bash"',
                '"powershell"|"bash"',
            )
        ):
            issues.append(f"{rel}:{idx}: hardcoded `\"bash\" | \"powershell\"`; reuse `mehh_execpolicy::is_shell_tool`")
        if rel not in legacy_verbatim_files and VERBATIM_STRIP_RE.search(line):
            issues.append(f"{rel}:{idx}: new `strip_prefix(r\"\\\\?\\\\\")` copy outside legacy ratchet")

    return issues


def load_current_turn_records(transcript_path: pathlib.Path) -> list[dict]:
    full_path = transcript_path.with_name("transcript_full.jsonl")
    target = full_path if full_path.is_file() else transcript_path
    if not target.is_file():
        return []
    records: list[dict] = []
    for raw_line in target.read_text(encoding="utf-8", errors="replace").splitlines():
        raw_line = raw_line.strip()
        if not raw_line:
            continue
        try:
            records.append(json.loads(raw_line))
        except json.JSONDecodeError:
            continue
    last_user_idx = -1
    for i, rec in enumerate(records):
        if rec.get("type") == "USER_INPUT" or rec.get("source") == "USER_EXPLICIT":
            last_user_idx = i
    return records[last_user_idx + 1 :] if last_user_idx >= 0 else records


def search_scope_is_specific(broad_scope: str) -> bool:
    cleaned = strip_leading_dot_slash(broad_scope.replace("\\", "/").strip()).rstrip("/")
    return bool(cleaned) and cleaned != "crates"


def split_shell_tokens(seg: str) -> list[str]:
    tokens: list[str] = []
    buf: list[str] = []
    quote: str | None = None
    for ch in seg:
        if quote is not None:
            if ch == quote:
                quote = None
            else:
                buf.append(ch)
        elif ch in ('"', "'"):
            quote = ch
        elif ch.isspace():
            if buf:
                tokens.append("".join(buf))
                buf.clear()
        else:
            buf.append(ch)
    if buf:
        tokens.append("".join(buf))
    return tokens


def extract_search_tokens(seg: str, repo_root: pathlib.Path) -> list[tuple[str, str]]:
    root_norm = str(repo_root.resolve()).replace("\\", "/").rstrip("/")
    out: list[tuple[str, str]] = []
    for raw_tok in split_shell_tokens(seg):
        parts = [raw_tok] if ("{" in raw_tok or "}" in raw_tok) else raw_tok.split(",")
        for part in parts:
            cleaned = part.strip().strip('"\';,').replace("\\", "/")
            if not cleaned:
                continue
            raw_slash = cleaned
            if cleaned.lower().startswith(root_norm.lower() + "/"):
                cleaned = cleaned[len(root_norm) + 1 :]
            cleaned = strip_leading_dot_slash(cleaned)
            out.append((cleaned, raw_slash))
    return out


def token_matches_scope(tok: str, norm_scope: str) -> bool:
    stripped = tok.rstrip("/")
    return (
        stripped == norm_scope
        or tok in (f"{norm_scope}/*", f"{norm_scope}/*.rs", f"{norm_scope}/**")
    )


def token_matches_target(tok: str, raw_slash: str, norm_target: str) -> bool:
    if tok == norm_target:
        return True
    p = pathlib.PurePosixPath(norm_target)
    parts = p.parts
    if p.name in GENERIC_FILENAMES:
        if len(parts) >= 3 and parts[-2] == "src":
            sub = f"{parts[-3]}/src/{parts[-1]}"
            return tok == sub or tok.endswith("/" + sub)
        if len(parts) >= 2:
            sub = f"{parts[-2]}/{parts[-1]}"
            if tok == sub or tok.endswith("/" + sub):
                return True
            if "/" in raw_slash:
                stripped = tok.rstrip("/")
                d = parts[-2]
                return (
                    stripped == d
                    or stripped.endswith(f"/{d}")
                    or stripped in (f"{d}/*", f"{d}/*.rs")
                    or stripped.endswith(f"/{d}/*")
                    or stripped.endswith(f"/{d}/*.rs")
                )
        return False
    return tok == p.name or tok.endswith("/" + p.name)


def counterpart_checked(
    target: str,
    broad_scope: str | None,
    touched_or_read: set[str],
    search_token_lists: list[list[tuple[str, str]]],
    *,
    allow_broad_scope: bool,
) -> bool:
    norm_target = strip_leading_dot_slash(target.replace("\\", "/"))
    if norm_target in touched_or_read:
        return True
    norm_scope = (
        strip_leading_dot_slash(broad_scope.replace("\\", "/").strip()).rstrip("/")
        if broad_scope
        else ""
    )
    use_scope = (
        allow_broad_scope
        and bool(norm_scope)
        and search_scope_is_specific(norm_scope)
        and norm_target.startswith(norm_scope + "/")
    )
    for tok_list in search_token_lists:
        for tok, raw_slash in tok_list:
            if token_matches_target(tok, raw_slash, norm_target):
                return True
            if use_scope and token_matches_scope(tok, norm_scope):
                return True
    return False


def command_segments(cmd: str) -> list[str]:
    return [seg.strip() for seg in re.split(r"(?:\|\||&&|[;\r\n])", cmd) if seg.strip()]


def split_top_level_statements(cmd: str) -> tuple[bool, list[str]]:
    """Split shell command on top-level `;` / newlines outside quotes and `{}`/`()`.
    Returns `(has_or_fallback, statements)`.
    """
    stmts: list[str] = []
    buf: list[str] = []
    quote: str | None = None
    brace_depth = 0
    paren_depth = 0
    has_or = False
    n = len(cmd)
    i = 0
    while i < n:
        ch = cmd[i]
        if quote is not None:
            buf.append(ch)
            if ch == "\\" and quote == '"' and i + 1 < n:
                buf.append(cmd[i + 1])
                i += 2
                continue
            if ch == quote:
                quote = None
            i += 1
            continue
        if ch in ('"', "'"):
            quote = ch
            buf.append(ch)
            i += 1
            continue
        if ch == "{":
            brace_depth += 1
            buf.append(ch)
            i += 1
            continue
        if ch == "}":
            brace_depth = max(0, brace_depth - 1)
            buf.append(ch)
            i += 1
            continue
        if ch == "(":
            paren_depth += 1
            buf.append(ch)
            i += 1
            continue
        if ch == ")":
            paren_depth = max(0, paren_depth - 1)
            buf.append(ch)
            i += 1
            continue
        if brace_depth == 0 and paren_depth == 0:
            if cmd[i : i + 2] == "||":
                has_or = True
                buf.append("||")
                i += 2
                continue
            if ch in (";", "\r", "\n"):
                s = "".join(buf).strip()
                if s:
                    stmts.append(s)
                buf.clear()
                i += 1
                continue
        buf.append(ch)
        i += 1
    s = "".join(buf).strip()
    if s:
        stmts.append(s)
    return has_or, stmts


def split_top_level_and_then(stmt: str) -> list[str]:
    """Split a single statement on top-level `&&` outside quotes and `{}`/`()`."""
    segs: list[str] = []
    buf: list[str] = []
    quote: str | None = None
    brace_depth = 0
    paren_depth = 0
    n = len(stmt)
    i = 0
    while i < n:
        ch = stmt[i]
        if quote is not None:
            buf.append(ch)
            if ch == "\\" and quote == '"' and i + 1 < n:
                buf.append(stmt[i + 1])
                i += 2
                continue
            if ch == quote:
                quote = None
            i += 1
            continue
        if ch in ('"', "'"):
            quote = ch
            buf.append(ch)
            i += 1
            continue
        if ch == "{":
            brace_depth += 1
        elif ch == "}":
            brace_depth = max(0, brace_depth - 1)
        elif ch == "(":
            paren_depth += 1
        elif ch == ")":
            paren_depth = max(0, paren_depth - 1)
        elif brace_depth == 0 and paren_depth == 0 and stmt[i : i + 2] == "&&":
            s = "".join(buf).strip()
            if s:
                segs.append(s)
            buf.clear()
            i += 2
            continue
        buf.append(ch)
        i += 1
    s = "".join(buf).strip()
    if s:
        segs.append(s)
    return segs


def pwsh_guards_exit(stmts: list[str], idx: int) -> bool:
    if idx == len(stmts) - 1:
        return True
    nxt = stmts[idx + 1]
    if PWSH_EXIT_IF_RE.match(nxt):
        return True
    m_cap = PWSH_CAPTURE_EC_RE.match(nxt)
    if not m_cap:
        return False
    var = re.escape(m_cap.group(1))
    var_if_re = re.compile(
        rf"^\s*if\s*\(\s*\${var}\s*-ne\s*0\s*\)\s*\{{[^}}]*\bexit\b[^}}]*\}}\s*$",
        re.IGNORECASE,
    )
    var_overwrite_re = re.compile(rf"^\s*\${var}\s*=", re.IGNORECASE)
    for later in stmts[idx + 2 :]:
        if var_if_re.match(later):
            return True
        if var_overwrite_re.match(later) or any(
            VERIFY_CMD_RE.search(strip_leading_env_assignments(seg))
            for seg in split_top_level_and_then(later)
        ):
            return False
    return False


def passing_verify_segments(cmd: str) -> list[str]:
    """Return only fail-fast verification segments guaranteed by a 0 process exit code."""
    has_or, stmts = split_top_level_statements(cmd)
    if has_or or not stmts:
        return []
    out: list[str] = []
    for idx, stmt in enumerate(stmts):
        if pwsh_guards_exit(stmts, idx):
            out.extend(split_top_level_and_then(stmt))
    return out


def strip_leading_env_assignments(seg: str) -> str:
    s = seg.strip()
    while True:
        m = re.match(r"^(?:[A-Za-z_][A-Za-z0-9_]*=(?:\"[^\"]*\"|'[^']*'|[^\s]+)|&\s*)\s*", s)
        if not m:
            break
        s = s[m.end() :].lstrip()
    return s


def segment_runs_cargo_verify(seg: str) -> bool:
    cleaned = strip_leading_env_assignments(seg)
    return bool(VERIFY_CMD_RE.search(cleaned))


def segment_guardrail_suites_covered(seg: str) -> set[str]:
    cleaned = strip_leading_env_assignments(seg)
    if not CARGO_TEST_RE.search(cleaned):
        return set()
    tokens = split_shell_tokens(cleaned)
    if len(tokens) < 2:
        return set()
    idx = 1
    if idx < len(tokens) and tokens[idx].startswith("+"):
        idx += 1
    if idx >= len(tokens) or tokens[idx] != "test":
        return set()
    idx += 1

    if "--" in tokens[idx:]:
        split_at = tokens.index("--", idx)
        cargo_args = tokens[idx:split_at]
        runner_args = tokens[split_at + 1 :]
    else:
        cargo_args = tokens[idx:]
        runner_args = []

    r = 0
    while r < len(runner_args):
        rarg = runner_args[r]
        if FD_REDIR_RE.match(rarg):
            r += 1
            continue
        if rarg in ("--list", "--ignored", "--skip") or rarg.startswith("--skip="):
            return set()
        if rarg in LIBTEST_VALUE_FLAGS:
            if r + 1 >= len(runner_args):
                return set()
            r += 2
            continue
        if any(rarg.startswith(f + "=") for f in LIBTEST_VALUE_FLAGS) or rarg.startswith("-"):
            r += 1
            continue
        return set()

    has_workspace = False
    pkg_mehh_cli = False
    other_pkg = False
    narrows_away = False
    test_targets: list[str] = []
    positional_filters: list[str] = []

    k = 0
    while k < len(cargo_args):
        tok = cargo_args[k]
        if FD_REDIR_RE.match(tok):
            k += 1
            continue
        if tok in ("--no-run", "--doc", "--examples", "--benches", "--list", "--manifest-path"):
            return set()
        if (
            tok.startswith("--example=")
            or tok.startswith("--bench=")
            or tok.startswith("--bin=")
            or tok.startswith("--manifest-path=")
        ):
            return set()
        if tok in ("--lib", "--bins"):
            narrows_away = True
            k += 1
            continue
        if tok == "--workspace":
            has_workspace = True
            k += 1
            continue
        if tok.startswith("--package="):
            pkg = tok.split("=", 1)[1]
            if pkg == "mehh-cli":
                pkg_mehh_cli = True
            else:
                other_pkg = True
            k += 1
            continue
        if tok.startswith("--test="):
            test_targets.append(tok.split("=", 1)[1])
            k += 1
            continue
        if tok == "-p" or tok == "--package":
            if k + 1 < len(cargo_args):
                if cargo_args[k + 1] == "mehh-cli":
                    pkg_mehh_cli = True
                else:
                    other_pkg = True
            k += 2
            continue
        if tok == "--test":
            if k + 1 < len(cargo_args):
                test_targets.append(cargo_args[k + 1])
            k += 2
            continue
        if tok in ("--bin", "--example", "--bench"):
            return set()
        if tok in CARGO_VALUE_FLAGS or any(tok.startswith(f + "=") for f in CARGO_VALUE_FLAGS if f.startswith("--")):
            k += 1 if "=" in tok else 2
            continue
        if tok.startswith("-"):
            k += 1
            continue
        positional_filters.append(tok)
        k += 1

    if positional_filters or other_pkg:
        return set()
    if test_targets:
        return {t for t in test_targets if t in REQUIRED_GUARDRAIL_SUITES}
    if (has_workspace or pkg_mehh_cli) and not narrows_away:
        return set(REQUIRED_GUARDRAIL_SUITES)
    return set()


def is_successful_cargo_command(cmd_entry: dict) -> bool:
    return cmd_entry.get("exit_code") == 0


def evaluate_stop(payload: dict, repo_root: pathlib.Path) -> dict[str, str]:
    term = payload.get("terminationReason", "")
    if term and term != "NO_TOOL_CALL":
        return {}
    if payload.get("continuationActive"):
        return {}
    if payload.get("fullyIdle") is False:
        return {}
    transcript_raw = payload.get("transcriptPath")
    if not isinstance(transcript_raw, str) or not transcript_raw.strip():
        return {}

    turn_records = load_current_turn_records(pathlib.Path(transcript_raw))
    if not turn_records:
        return {}

    edited_all_rs: dict[str, int] = {}
    edited_prod_rs: dict[str, int] = {}
    touched_or_read: set[str] = set()
    direct_search_tokens: list[list[tuple[str, str]]] = []
    commands: list[dict] = []
    pending_tool_slots: list[tuple[str, list[int]]] = []
    bg_task_map: dict[str, int] = {}

    for rec in turn_records:
        step_idx = int(rec.get("step_index") or 0)
        rec_type = rec.get("type")
        if rec_type == "GENERIC" and pending_tool_slots:
            slot_kind, cmd_indices = pending_tool_slots.pop(0)
            content = rec.get("content") or ""
            if isinstance(content, str) and cmd_indices:
                if slot_kind == "run_command":
                    cmd_idx = cmd_indices[0]
                    header = content.split("\nCommand output:", 1)[0]
                    m_task = BG_TASK_ID_RE.search(header)
                    if m_task:
                        commands[cmd_idx]["exit_code"] = -1
                        bg_task_map[m_task.group(1)] = cmd_idx
                    else:
                        m_exit = EXIT_CODE_RE.search(header)
                        if m_exit:
                            commands[cmd_idx]["exit_code"] = int(m_exit.group(1))
                        else:
                            commands[cmd_idx]["exit_code"] = -1
                elif slot_kind == "fastsh":
                    ec = parse_fastsh_exit_code(content)
                    for cmd_idx in cmd_indices:
                        commands[cmd_idx]["exit_code"] = ec
            continue

        if rec_type == "SYSTEM_MESSAGE":
            content = rec.get("content") or ""
            if isinstance(content, str):
                envelope = content.split("\nCommand output:", 1)[0]
                matches = list(SYS_TASK_FINISH_RE.finditer(envelope))
                for idx, m_fin in enumerate(matches):
                    tid = m_fin.group(1)
                    end_pos = matches[idx + 1].start() if idx + 1 < len(matches) else len(envelope)
                    header = envelope[m_fin.end() : end_pos]
                    m_exit = EXIT_CODE_RE.search(header)
                    if m_exit:
                        cmd_idx = bg_task_map.pop(tid, None)
                        if cmd_idx is not None:
                            commands[cmd_idx]["exit_code"] = int(m_exit.group(1))
            continue

        if rec_type == "PLANNER_RESPONSE":
            pending_tool_slots.clear()

        for tc in rec.get("tool_calls") or []:
            name = tc.get("name", "")
            args = tc.get("args") or {}
            slot_kind = "other"
            cmd_slots: list[int] = []
            if name in EDIT_TOOL_NAMES:
                raw_path = decode_arg_str(args.get("Path") or args.get("TargetFile"))
                if raw_path:
                    rel = normalize_rel_path(raw_path, repo_root)
                    if rel:
                        touched_or_read.add(rel)
                        if rel.endswith(".rs") and rel.startswith("crates/"):
                            edited_all_rs[rel] = max(edited_all_rs.get(rel, 0), step_idx)
                            if is_prod_crate_rs(rel):
                                edited_prod_rs[rel] = max(edited_prod_rs.get(rel, 0), step_idx)
            elif name in READ_TOOL_NAMES:
                raw_path = decode_arg_str(args.get("Path") or args.get("AbsolutePath"))
                if raw_path:
                    rel = normalize_rel_path(raw_path, repo_root)
                    if rel:
                        touched_or_read.add(rel)
            elif name == "grep_search":
                search_path = decode_arg_str(args.get("SearchPath"))
                if search_path:
                    rel = normalize_rel_path(search_path, repo_root) or search_path.replace("\\", "/")
                    direct_search_tokens.append([(rel, rel)])
            elif name == "run_command":
                cmd = decode_arg_str(args.get("CommandLine"))
                if cmd:
                    slot_kind = "run_command"
                    cmd_slots.append(len(commands))
                    commands.append({"step": step_idx, "cmd": cmd, "exit_code": None})
            elif name == "call_mcp_tool":
                server = decode_arg_str(args.get("ServerName"))
                tool_name = decode_arg_str(args.get("ToolName"))
                mcp_args = decode_arg_dict(args.get("Arguments"))
                if server == "fastsh" and mcp_args is not None:
                    slot_kind = "fastsh"
                    if tool_name == "run":
                        cmd = decode_arg_str(mcp_args.get("cmd"))
                        if cmd:
                            cmd_slots.append(len(commands))
                            commands.append({"step": step_idx, "cmd": cmd, "exit_code": None})
                    elif tool_name == "run_batch":
                        cmds = mcp_args.get("cmds")
                        if isinstance(cmds, list):
                            for raw_cmd in cmds:
                                cmd = decode_arg_str(raw_cmd)
                                if cmd:
                                    cmd_slots.append(len(commands))
                                    commands.append({"step": step_idx, "cmd": cmd, "exit_code": None})
            if rec_type == "PLANNER_RESPONSE":
                pending_tool_slots.append((slot_kind, cmd_slots))

    if not edited_prod_rs:
        return {}

    manifest, manifest_err = load_wiring_manifest(repo_root)
    if manifest is None:
        return {"decision": "continue", "reason": manifest_err or "Invalid `.agents/wiring_manifest.json`."}

    legacy_verbatim_files = {
        strip_leading_dot_slash(str(p).replace("\\", "/"))
        for p in manifest["legacy_verbatim_strip_files"]
    }
    sibling_families: dict = manifest["sibling_families"]
    tracked_registries: dict = manifest["tracked_registries"]
    registry_consumers: dict = manifest["registry_consumers"]
    directional_wiring: dict = manifest["directional_wiring"]

    reasons: list[str] = []

    for rel in sorted(edited_prod_rs):
        abs_path = repo_root / rel
        if abs_path.is_file():
            src = abs_path.read_text(encoding="utf-8", errors="replace")
            reasons.extend(scan_prod_file_anti_drift(rel, src, legacy_verbatim_files))

    search_token_lists = direct_search_tokens + [
        extract_search_tokens(seg, repo_root)
        for entry in commands
        for seg in command_segments(entry["cmd"])
        if SEARCH_CMD_RE.search(seg)
    ]

    for group_name, group_spec in sibling_families.items():
        if not isinstance(group_spec, dict):
            continue
        broad_scope = str(group_spec.get("search_scope", ""))
        members = [
            strip_leading_dot_slash(str(m).replace("\\", "/"))
            for m in group_spec.get("members", [])
        ]
        if any(m in edited_prod_rs for m in members):
            missing = [
                m
                for m in members
                if not counterpart_checked(
                    m,
                    broad_scope,
                    touched_or_read,
                    search_token_lists,
                    allow_broad_scope=True,
                )
            ]
            if missing:
                reasons.append(
                    f"Sibling family `{group_name}` was edited without inspecting or grepping counterparts: {', '.join(missing)}"
                )

    for reg_name, members in tracked_registries.items():
        if not isinstance(members, list):
            continue
        norm_members = [
            strip_leading_dot_slash(str(m).replace("\\", "/")) for m in members
        ]
        if any(m in edited_prod_rs for m in norm_members):
            consumers = registry_consumers.get(reg_name, [])
            if isinstance(consumers, list):
                missing = [
                    str(c)
                    for c in consumers
                    if not counterpart_checked(
                        str(c),
                        None,
                        touched_or_read,
                        search_token_lists,
                        allow_broad_scope=False,
                    )
                ]
                if missing:
                    reasons.append(
                        f"Tracked registry `{reg_name}` changed without inspecting consumer(s): {', '.join(missing)}"
                    )

    for trigger, targets in directional_wiring.items():
        norm_trigger = strip_leading_dot_slash(str(trigger).replace("\\", "/"))
        if norm_trigger in edited_prod_rs and isinstance(targets, list):
            missing = [
                str(t)
                for t in targets
                if not counterpart_checked(
                    str(t),
                    None,
                    touched_or_read,
                    search_token_lists,
                    allow_broad_scope=False,
                )
            ]
            if missing:
                reasons.append(
                    f"`{norm_trigger}` changed without verifying downstream wiring entrypoints: {', '.join(missing)}"
                )

    last_prod_step = max(edited_prod_rs.values())
    post_edit_ok_segs: list[str] = []
    for entry in commands:
        if entry["step"] > last_prod_step and is_successful_cargo_command(entry):
            post_edit_ok_segs.extend(passing_verify_segments(entry["cmd"]))

    has_post_edit_cargo = any(segment_runs_cargo_verify(seg) for seg in post_edit_ok_segs)
    covered_suites: set[str] = set()
    for seg in post_edit_ok_segs:
        covered_suites.update(segment_guardrail_suites_covered(seg))
    missing_suites = [s for s in REQUIRED_GUARDRAIL_SUITES if s not in covered_suites]

    if not has_post_edit_cargo:
        reasons.append("No passing `cargo test`/`check`/`clippy` ran after the last production Rust edit.")
    if missing_suites:
        flags = " ".join(f"--test {s}" for s in missing_suites)
        reasons.append(
            f"Missing passing guardrail/contract suite(s) after last production edit ({', '.join(missing_suites)}); run `cargo test -p mehh-cli {flags}` (or `cargo test -p mehh-cli`)."
        )

    if not reasons:
        return {}

    summary = "Mehhcode anti-drift / wiring Stop check flagged:\n- " + "\n- ".join(reasons[:8])
    return {"decision": "continue", "reason": summary}


def run_self_test() -> None:
    manifest_fixture = {
        "version": 1,
        "legacy_verbatim_strip_files": [],
        "sibling_families": {
            "ai_providers": {
                "search_scope": "crates/mehh-ai/src",
                "members": [
                    "crates/mehh-ai/src/anthropic.rs",
                    "crates/mehh-ai/src/azure_openai.rs",
                    "crates/mehh-ai/src/bedrock.rs",
                    "crates/mehh-ai/src/google.rs",
                    "crates/mehh-ai/src/mistral.rs",
                    "crates/mehh-ai/src/openai.rs",
                    "crates/mehh-ai/src/openai_responses.rs",
                ],
            },
            "execpolicy_pipeline": {
                "search_scope": "",
                "members": [
                    "crates/mehh-execpolicy/src/lib.rs",
                    "crates/mehh-coding-agent/src/tool_inspection.rs",
                ],
            },
        },
        "tracked_registries": {"builtin_tools": ["crates/mehh-tools/src/grep.rs"]},
        "registry_consumers": {"builtin_tools": ["crates/mehh-tools/src/lib.rs"]},
        "directional_wiring": {
            "crates/mehh-coding-agent/src/settings.rs": [
                "crates/mehh-cli/src/bootstrap.rs",
                "crates/mehh-coding-agent/src/rpc/mod.rs",
            ]
        },
    }

    with tempfile.TemporaryDirectory() as tmpdir:
        tmp = pathlib.Path(tmpdir)
        repo = tmp / "repo"
        src_dir = repo / "crates" / "mehh-ai" / "src"
        src_dir.mkdir(parents=True)
        for name in (
            "anthropic.rs",
            "azure_openai.rs",
            "bedrock.rs",
            "google.rs",
            "mistral.rs",
            "openai.rs",
            "openai_responses.rs",
        ):
            (src_dir / name).write_text("pub fn ok() {}\n", encoding="utf-8")

        exec_src = repo / "crates" / "mehh-execpolicy" / "src"
        exec_src.mkdir(parents=True)
        (exec_src / "lib.rs").write_text("pub fn ok() {}\n", encoding="utf-8")

        agent_src = repo / "crates" / "mehh-coding-agent" / "src"
        (agent_src / "agent_session").mkdir(parents=True)
        (agent_src / "rpc").mkdir(parents=True)
        (agent_src / "settings.rs").write_text("pub fn ok() {}\n", encoding="utf-8")
        (agent_src / "tool_inspection.rs").write_text("pub fn ok() {}\n", encoding="utf-8")
        (agent_src / "rpc" / "mod.rs").write_text("pub fn ok() {}\n", encoding="utf-8")
        (agent_src / "agent_session" / "mod.rs").write_text("pub fn ok() {}\n", encoding="utf-8")

        tools_src = repo / "crates" / "mehh-tools" / "src"
        tools_src.mkdir(parents=True)
        (tools_src / "grep.rs").write_text("pub fn ok() {}\n", encoding="utf-8")
        (tools_src / "lib.rs").write_text("pub fn ok() {}\n", encoding="utf-8")

        cli_src = repo / "crates" / "mehh-cli" / "src"
        cli_src.mkdir(parents=True)
        (cli_src / "bootstrap.rs").write_text("pub fn ok() {}\n", encoding="utf-8")

        transcript = tmp / "transcript.jsonl"
        full = tmp / "transcript_full.jsonl"

        def write_turn(records: list[dict]) -> None:
            text = "\n".join(json.dumps(r) for r in records) + "\n"
            full.write_text(text, encoding="utf-8")
            transcript.write_text(text, encoding="utf-8")

        # 1. No production edits -> {}
        write_turn([{"step_index": 1, "type": "USER_INPUT", "source": "USER_EXPLICIT"}])
        assert evaluate_stop({"terminationReason": "NO_TOOL_CALL", "transcriptPath": str(transcript)}, repo) == {}

        # 2. continuationActive -> {}
        write_turn([
            {"step_index": 1, "type": "USER_INPUT", "source": "USER_EXPLICIT"},
            {
                "step_index": 2,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [{"name": "edit_file", "args": {"Path": json.dumps(str(src_dir / "anthropic.rs"))}}],
            },
        ])
        assert (
            evaluate_stop(
                {
                    "terminationReason": "NO_TOOL_CALL",
                    "continuationActive": True,
                    "transcriptPath": str(transcript),
                },
                repo,
            )
            == {}
        )

        # 3. Missing .agents/wiring_manifest.json -> fail closed (continue)
        res_missing = evaluate_stop(
            {"terminationReason": "NO_TOOL_CALL", "transcriptPath": str(transcript)}, repo
        )
        assert res_missing.get("decision") == "continue"
        assert "wiring_manifest.json" in res_missing["reason"]

        agents_dir = repo / ".agents"
        agents_dir.mkdir(parents=True)
        (agents_dir / "wiring_manifest.json").write_text(
            json.dumps(manifest_fixture, indent=2), encoding="utf-8"
        )

        # 4. Static duplicates + multi-line import + r#"..."# strip + missing siblings/tests
        (src_dir / "anthropic.rs").write_text(
            'use mehh_execpolicy::{\n    ShellDialect,\n    check_prefix,\n};\nstruct PosixCaseTracker;\nfn bad(s: &str) { let _ = s.strip_suffix(".exe"); let _ = s.strip_prefix(r#"\\\\?\\"#); }\n'.replace("\\\\\\\\?\\\\", "\\\\?\\"),
            encoding="utf-8",
        )
        (agent_src / "agent_session" / "mod.rs").write_text(
            "fn f() { let _ = ToolRuntimeOptions { web, ..Default::default() }; }\n",
            encoding="utf-8",
        )
        (agent_src / "settings.rs").write_text(
            "pub fn merge(base: Settings) -> Settings { Settings { default_model: None, ..base } }\n",
            encoding="utf-8",
        )
        write_turn([
            {"step_index": 1, "type": "USER_INPUT", "source": "USER_EXPLICIT"},
            {
                "step_index": 2,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [
                    {"name": "edit_file", "args": {"Path": json.dumps(str(src_dir / "anthropic.rs"))}},
                    {"name": "edit_file", "args": {"Path": json.dumps(str(agent_src / "agent_session" / "mod.rs"))}},
                    {"name": "edit_file", "args": {"Path": json.dumps(str(agent_src / "settings.rs"))}},
                ],
            },
        ])
        res_bad = evaluate_stop({"terminationReason": "NO_TOOL_CALL", "transcriptPath": str(transcript)}, repo)
        assert res_bad.get("decision") == "continue"
        assert "check_prefix" in res_bad["reason"]
        assert "PosixCaseTracker" in res_bad["reason"]
        assert "strip_suffix" in res_bad["reason"]
        assert "strip_prefix" in res_bad["reason"]
        assert "ToolRuntimeOptions" in res_bad["reason"]
        assert "struct-update shorthand" in res_bad["reason"]
        assert "ai_providers" in res_bad["reason"]
        assert "crates/mehh-coding-agent/src/settings.rs" in res_bad["reason"]

        # 5. Loophole regression: broad `rg foo crates/` MUST NOT satisfy ai_providers or directional_wiring
        (src_dir / "anthropic.rs").write_text("pub fn clean() {}\n", encoding="utf-8")
        (agent_src / "agent_session" / "mod.rs").write_text("pub fn clean() {}\n", encoding="utf-8")
        (agent_src / "settings.rs").write_text("pub fn clean() {}\n", encoding="utf-8")
        write_turn([
            {"step_index": 1, "type": "USER_INPUT", "source": "USER_EXPLICIT"},
            {
                "step_index": 2,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [
                    {"name": "edit_file", "args": {"Path": json.dumps(str(src_dir / "anthropic.rs"))}},
                    {"name": "edit_file", "args": {"Path": json.dumps(str(agent_src / "settings.rs"))}},
                ],
            },
            {
                "step_index": 3,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [
                    {"name": "run_command", "args": {"CommandLine": json.dumps("rg foo crates/")}},
                    {
                        "name": "run_command",
                        "args": {
                            "CommandLine": json.dumps(
                                "cargo test -p mehh-ai; cargo test -p mehh-cli --test anti_drift_guardrails --test workspace_guardrails --test wiring_contracts"
                            )
                        },
                    },
                ],
            },
            {"step_index": 4, "type": "GENERIC", "content": "Command exited with code 0."},
            {"step_index": 5, "type": "GENERIC", "content": "Command exited with code 0."},
        ])
        res_loophole = evaluate_stop({"terminationReason": "NO_TOOL_CALL", "transcriptPath": str(transcript)}, repo)
        assert res_loophole.get("decision") == "continue"
        assert "ai_providers" in res_loophole["reason"]
        assert "bootstrap.rs" in res_loophole["reason"]
        assert "rpc/mod.rs" in res_loophole["reason"]

        # 6. Explicit read_file of directional targets + narrow rg across crates/mehh-ai/src + passing cargo/guardrails -> {}
        write_turn([
            {"step_index": 1, "type": "USER_INPUT", "source": "USER_EXPLICIT"},
            {
                "step_index": 2,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [
                    {"name": "edit_file", "args": {"Path": json.dumps(str(src_dir / "anthropic.rs"))}},
                    {"name": "edit_file", "args": {"Path": json.dumps(str(agent_src / "settings.rs"))}},
                    {"name": "read_file", "args": {"Path": json.dumps(str(cli_src / "bootstrap.rs"))}},
                    {"name": "read_file", "args": {"Path": json.dumps(str(agent_src / "rpc" / "mod.rs"))}},
                ],
            },
            {
                "step_index": 3,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [
                    {"name": "run_command", "args": {"CommandLine": json.dumps("rg -n clean crates/mehh-ai/src")}},
                    {
                        "name": "run_command",
                        "args": {
                            "CommandLine": json.dumps(
                                "cargo test -p mehh-ai; cargo test -p mehh-cli --test anti_drift_guardrails --test workspace_guardrails --test wiring_contracts"
                            )
                        },
                    },
                ],
            },
            {"step_index": 4, "type": "GENERIC", "content": "Command exited with code 0."},
            {"step_index": 5, "type": "GENERIC", "content": "Command exited with code 0."},
        ])
        assert evaluate_stop({"terminationReason": "NO_TOOL_CALL", "transcriptPath": str(transcript)}, repo) == {}

        # 7. Ignored #[cfg(test)] block + [u8; 4] + nested cfg + `let` semicolon item
        (src_dir / "anthropic.rs").write_text(
            'pub fn ok() {}\n'
            '#[cfg(all(unix, all(test, not(windows))))]\n'
            'mod tests {\n'
            '    struct PosixCaseTracker;\n'
            '    fn f() -> [u8; 4] { let _ = ParsedCommand::parse("x"); [0; 4] }\n'
            '}\n'
            '#[cfg(test)]\n'
            'let _x = if true { 1 } else { ParsedCommand::parse("y") };\n',
            encoding="utf-8",
        )
        write_turn([
            {"step_index": 1, "type": "USER_INPUT", "source": "USER_EXPLICIT"},
            {
                "step_index": 2,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [{"name": "edit_file", "args": {"Path": json.dumps(str(src_dir / "anthropic.rs"))}}],
            },
            {
                "step_index": 3,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [
                    {"name": "run_command", "args": {"CommandLine": json.dumps("rg -n clean crates/mehh-ai/src")}},
                    {
                        "name": "run_command",
                        "args": {"CommandLine": json.dumps("cargo test --workspace")},
                    },
                ],
            },
            {"step_index": 4, "type": "GENERIC", "content": "Command exited with code 0."},
            {"step_index": 5, "type": "GENERIC", "content": "Command exited with code 0."},
        ])
        assert evaluate_stop({"terminationReason": "NO_TOOL_CALL", "transcriptPath": str(transcript)}, repo) == {}

        # 8. Rust char literals ('"', '\'', "/*/") must NOT blind static anti-drift checks
        (agent_src / "tool_inspection.rs").write_text(
            'fn lex(c: char) -> bool {\n'
            '    if c == \'"\' || c == \'\\\'\' { return true; }\n'
            '    let pat = "/*/";\n'
            '    false\n'
            '}\n'
            'fn leak(cmd: &str) {\n'
            '    let _ = ParsedCommand::parse(cmd);\n'
            '}\n',
            encoding="utf-8",
        )
        write_turn([
            {"step_index": 1, "type": "USER_INPUT", "source": "USER_EXPLICIT"},
            {
                "step_index": 2,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [
                    {"name": "edit_file", "args": {"Path": json.dumps(str(agent_src / "tool_inspection.rs"))}},
                    {"name": "read_file", "args": {"Path": json.dumps(str(exec_src / "lib.rs"))}},
                ],
            },
            {
                "step_index": 3,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [
                    {
                        "name": "run_command",
                        "args": {"CommandLine": json.dumps("cargo test -p mehh-cli --test anti_drift_guardrails")},
                    }
                ],
            },
            {"step_index": 4, "type": "GENERIC", "content": "Command exited with code 0."},
        ])
        res_char_lit = evaluate_stop({"terminationReason": "NO_TOOL_CALL", "transcriptPath": str(transcript)}, repo)
        assert res_char_lit.get("decision") == "continue"
        assert "ParsedCommand::parse(" in res_char_lit["reason"]

        real_tool_inspection = pathlib.Path(__file__).resolve().parents[2] / "crates" / "mehh-coding-agent" / "src" / "tool_inspection.rs"
        if real_tool_inspection.is_file():
            raw_ti = real_tool_inspection.read_text(encoding="utf-8")
            cf_ti, _ = strip_cfg_test_and_comments(raw_ti)
            non_ws_cf = sum(1 for ch in cf_ti if not ch.isspace())
            assert non_ws_cf > 50_000, f"tool_inspection.rs comment_free unexpectedly truncated ({non_ws_cf} chars)"

        # 9. Unresolved background task + output-body spoof must fail-closed; resolved bg task code 0 passes
        (src_dir / "anthropic.rs").write_text("pub fn clean() {}\n", encoding="utf-8")
        write_turn([
            {"step_index": 1, "type": "USER_INPUT", "source": "USER_EXPLICIT"},
            {
                "step_index": 2,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [{"name": "edit_file", "args": {"Path": json.dumps(str(src_dir / "anthropic.rs"))}}],
            },
            {
                "step_index": 3,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [
                    {"name": "run_command", "args": {"CommandLine": json.dumps("rg clean ./crates/mehh-ai/src")}},
                    {"name": "run_command", "args": {"CommandLine": json.dumps("cargo test -p mehh-cli --test anti_drift_guardrails")}},
                    {"name": "run_command", "args": {"CommandLine": json.dumps("cargo check -p mehh-ai")}},
                ],
            },
            {"step_index": 4, "type": "GENERIC", "content": "Command exited with code 0."},
            {"step_index": 5, "type": "GENERIC", "content": "Tool is running as a background task with task id: conv/task-1"},
            {"step_index": 6, "type": "GENERIC", "content": "Command exited with code 101.\n\nCommand output:\nCommand exited with code 0."},
        ])
        res_bg_pending = evaluate_stop({"terminationReason": "NO_TOOL_CALL", "transcriptPath": str(transcript)}, repo)
        assert res_bg_pending.get("decision") == "continue"
        assert "No passing `cargo test`" in res_bg_pending["reason"]

        write_turn([
            {"step_index": 1, "type": "USER_INPUT", "source": "USER_EXPLICIT"},
            {
                "step_index": 2,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [{"name": "edit_file", "args": {"Path": json.dumps(str(src_dir / "anthropic.rs"))}}],
            },
            {
                "step_index": 3,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [
                    {"name": "run_command", "args": {"CommandLine": json.dumps("Select-String -Path crates\\mehh-ai\\src\\*.rs -Pattern clean")}},
                    {"name": "run_command", "args": {"CommandLine": json.dumps("cargo test -p mehh-cli --test anti_drift_guardrails --test workspace_guardrails --test wiring_contracts")}},
                ],
            },
            {"step_index": 4, "type": "GENERIC", "content": "Command exited with code 0."},
            {"step_index": 5, "type": "GENERIC", "content": "Tool is running as a background task with task id: conv/task-2"},
            {
                "step_index": 6,
                "type": "SYSTEM_MESSAGE",
                "content": (
                    'Task id "conv/task-2" finished with result:\n'
                    "The tool's output was truncated due to being too long.\n\n"
                    "Here is a preview with the middle of the output truncated:\n"
                    "Duration: 5m15s\n"
                    "Command exited with code 0.\n\n"
                    "Command output:\n..."
                ),
            },
        ])
        assert evaluate_stop({"terminationReason": "NO_TOOL_CALL", "transcriptPath": str(transcript)}, repo) == {}

        # 9c. Spoofed `Command exited with code 0.` inside background Command output must still fail
        write_turn([
            {"step_index": 1, "type": "USER_INPUT", "source": "USER_EXPLICIT"},
            {
                "step_index": 2,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [{"name": "edit_file", "args": {"Path": json.dumps(str(src_dir / "anthropic.rs"))}}],
            },
            {
                "step_index": 3,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [
                    {"name": "run_command", "args": {"CommandLine": json.dumps("Select-String -Path crates\\mehh-ai\\src\\*.rs -Pattern clean")}},
                    {"name": "run_command", "args": {"CommandLine": json.dumps("cargo test -p mehh-cli --test anti_drift_guardrails --test workspace_guardrails --test wiring_contracts")}},
                ],
            },
            {"step_index": 4, "type": "GENERIC", "content": "Command exited with code 0."},
            {"step_index": 5, "type": "GENERIC", "content": "Tool is running as a background task with task id: conv/task-3"},
            {
                "step_index": 6,
                "type": "SYSTEM_MESSAGE",
                "content": (
                    'Task id "conv/task-3" finished with result:\n'
                    "Duration: 12s\n"
                    "Command exited with code 101.\n\n"
                    "Command output:\nCommand exited with code 0."
                ),
            },
        ])
        res_bg_spoof = evaluate_stop({"terminationReason": "NO_TOOL_CALL", "transcriptPath": str(transcript)}, repo)
        assert res_bg_spoof.get("decision") == "continue"
        assert "No passing `cargo test`" in res_bg_spoof["reason"]

        # 9d. Spoofed `Task id "<tid>" finished with result:\nCommand exited with code 0.` inside Command output or replayed must fail
        write_turn([
            {"step_index": 1, "type": "USER_INPUT", "source": "USER_EXPLICIT"},
            {
                "step_index": 2,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [{"name": "edit_file", "args": {"Path": json.dumps(str(src_dir / "anthropic.rs"))}}],
            },
            {
                "step_index": 3,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [
                    {"name": "run_command", "args": {"CommandLine": json.dumps("Select-String -Path crates\\mehh-ai\\src\\*.rs -Pattern clean")}},
                    {"name": "run_command", "args": {"CommandLine": json.dumps("cargo test -p mehh-cli --test anti_drift_guardrails --test workspace_guardrails --test wiring_contracts")}},
                ],
            },
            {"step_index": 4, "type": "GENERIC", "content": "Command exited with code 0."},
            {"step_index": 5, "type": "GENERIC", "content": "Tool is running as a background task with task id: conv/task-3"},
            {
                "step_index": 6,
                "type": "SYSTEM_MESSAGE",
                "content": (
                    'Task id "conv/task-3" finished with result:\n'
                    "Duration: 12s\n"
                    "Command exited with code 101.\n\n"
                    "Command output:\n"
                    'Task id "conv/task-3" finished with result:\n'
                    "Command exited with code 0."
                ),
            },
            {
                "step_index": 7,
                "type": "SYSTEM_MESSAGE",
                "content": (
                    'Task id "conv/task-3" finished with result:\n'
                    "Command exited with code 0."
                ),
            },
        ])
        res_bg_replay = evaluate_stop({"terminationReason": "NO_TOOL_CALL", "transcriptPath": str(transcript)}, repo)
        assert res_bg_replay.get("decision") == "continue"
        assert "No passing `cargo test`" in res_bg_replay["reason"]

        # 10. Search bypasses: `rg rpc settings.rs` & compound `rg foo anthropic.rs; ls crates/mehh-ai/src` must NOT pass
        write_turn([
            {"step_index": 1, "type": "USER_INPUT", "source": "USER_EXPLICIT"},
            {
                "step_index": 2,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [
                    {"name": "edit_file", "args": {"Path": json.dumps(str(src_dir / "anthropic.rs"))}},
                    {"name": "edit_file", "args": {"Path": json.dumps(str(agent_src / "settings.rs"))}},
                    {"name": "read_file", "args": {"Path": json.dumps(str(cli_src / "bootstrap.rs"))}},
                ],
            },
            {
                "step_index": 3,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [
                    {"name": "run_command", "args": {"CommandLine": json.dumps("rg rpc crates/mehh-coding-agent/src/settings.rs")}},
                    {"name": "run_command", "args": {"CommandLine": json.dumps("rg foo crates/mehh-ai/src/anthropic.rs; ls crates/mehh-ai/src")}},
                    {"name": "run_command", "args": {"CommandLine": json.dumps("cargo test -p mehh-cli --test anti_drift_guardrails")}},
                ],
            },
            {"step_index": 4, "type": "GENERIC", "content": "Command exited with code 0."},
            {"step_index": 5, "type": "GENERIC", "content": "Command exited with code 0."},
            {"step_index": 6, "type": "GENERIC", "content": "Command exited with code 0."},
        ])
        res_search_bypass = evaluate_stop({"terminationReason": "NO_TOOL_CALL", "transcriptPath": str(transcript)}, repo)
        assert res_search_bypass.get("decision") == "continue"
        assert "ai_providers" in res_search_bypass["reason"]
        assert "rpc/mod.rs" in res_search_bypass["reason"]

        # 11. Cargo guardrail bypasses: `rg "cargo test --workspace"`, `--no-run`, `--doc`, positional filter, `workspace_guardrails` alone
        for fake_cmd in (
            'rg "cargo test --workspace" .agents/',
            "cargo test --workspace --no-run",
            "cargo test --workspace --doc",
            "cargo test -p mehh-cli some_other_test",
            "cargo test -p mehh-cli --test workspace_guardrails",
        ):
            write_turn([
                {"step_index": 1, "type": "USER_INPUT", "source": "USER_EXPLICIT"},
                {
                    "step_index": 2,
                    "type": "PLANNER_RESPONSE",
                    "tool_calls": [{"name": "edit_file", "args": {"Path": json.dumps(str(src_dir / "anthropic.rs"))}}],
                },
                {
                    "step_index": 3,
                    "type": "PLANNER_RESPONSE",
                    "tool_calls": [
                        {"name": "run_command", "args": {"CommandLine": json.dumps("rg clean ./crates/mehh-ai/src")}},
                        {"name": "run_command", "args": {"CommandLine": json.dumps(fake_cmd)}},
                    ],
                },
                {"step_index": 4, "type": "GENERIC", "content": "Command exited with code 0."},
                {"step_index": 5, "type": "GENERIC", "content": "Command exited with code 0."},
            ])
            res_fake_cargo = evaluate_stop({"terminationReason": "NO_TOOL_CALL", "transcriptPath": str(transcript)}, repo)
            assert res_fake_cargo.get("decision") == "continue", f"expected continue for {fake_cmd}"
            assert "anti_drift_guardrails" in res_fake_cargo["reason"], f"expected guardrail prompt for {fake_cmd}"

        # 12. Valid `CARGO_INCREMENTAL=0 cargo test -p mehh-cli` without narrowing passes
        write_turn([
            {"step_index": 1, "type": "USER_INPUT", "source": "USER_EXPLICIT"},
            {
                "step_index": 2,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [{"name": "edit_file", "args": {"Path": json.dumps(str(src_dir / "anthropic.rs"))}}],
            },
            {
                "step_index": 3,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [
                    {"name": "run_command", "args": {"CommandLine": json.dumps("rg clean ./crates/mehh-ai/src")}},
                    {"name": "run_command", "args": {"CommandLine": json.dumps("CARGO_INCREMENTAL=0 cargo test -p mehh-cli")}},
                ],
            },
            {"step_index": 4, "type": "GENERIC", "content": "Command exited with code 0."},
            {"step_index": 5, "type": "GENERIC", "content": "Command exited with code 0."},
        ])
        assert evaluate_stop({"terminationReason": "NO_TOOL_CALL", "transcriptPath": str(transcript)}, repo) == {}

        # 13. Non-shorthand `-> mehh_tools::ToolRuntimeOptions { let _ = &s[..4]; }`, destructuring, and &[..4] do NOT false-positive
        (agent_src / "agent_session" / "mod.rs").write_text(
            "pub fn tool_runtime_options(s: &str, opts: ToolRuntimeOptions) -> mehh_tools::ToolRuntimeOptions {\n"
            "    let _slice = &s[..4];\n"
            "    let ToolRuntimeOptions { web, .. } = opts;\n"
            "    ToolRuntimeOptions { web, undo_store: opts.undo_store, path_policy: opts.path_policy, sandbox_config: opts.sandbox_config, sandbox_explicit_network_off: opts.sandbox_explicit_network_off }\n"
            "}\n",
            encoding="utf-8",
        )
        write_turn([
            {"step_index": 1, "type": "USER_INPUT", "source": "USER_EXPLICIT"},
            {
                "step_index": 2,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [
                    {"name": "edit_file", "args": {"Path": json.dumps(str(agent_src / "agent_session" / "mod.rs"))}},
                ],
            },
            {
                "step_index": 3,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [
                    {"name": "run_command", "args": {"CommandLine": json.dumps("cargo test -p mehh-cli --test anti_drift_guardrails --test workspace_guardrails --test wiring_contracts")}},
                ],
            },
            {"step_index": 4, "type": "GENERIC", "content": "Command exited with code 0."},
        ])
        assert evaluate_stop({"terminationReason": "NO_TOOL_CALL", "transcriptPath": str(transcript)}, repo) == {}

        # 14. Missing one of the 3 guardrail suites fails; covering them across separate commands passes
        write_turn([
            {"step_index": 1, "type": "USER_INPUT", "source": "USER_EXPLICIT"},
            {
                "step_index": 2,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [
                    {"name": "edit_file", "args": {"Path": json.dumps(str(src_dir / "anthropic.rs"))}},
                ],
            },
            {
                "step_index": 3,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [
                    {"name": "run_command", "args": {"CommandLine": json.dumps("rg clean ./crates/mehh-ai/src")}},
                    {"name": "run_command", "args": {"CommandLine": json.dumps("cargo test -p mehh-cli --test anti_drift_guardrails")}},
                ],
            },
            {"step_index": 4, "type": "GENERIC", "content": "Command exited with code 0."},
            {"step_index": 5, "type": "GENERIC", "content": "Command exited with code 0."},
        ])
        res_partial_suites = evaluate_stop({"terminationReason": "NO_TOOL_CALL", "transcriptPath": str(transcript)}, repo)
        assert res_partial_suites.get("decision") == "continue"
        assert "workspace_guardrails" in res_partial_suites["reason"]
        assert "wiring_contracts" in res_partial_suites["reason"]

        write_turn([
            {"step_index": 1, "type": "USER_INPUT", "source": "USER_EXPLICIT"},
            {
                "step_index": 2,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [
                    {"name": "edit_file", "args": {"Path": json.dumps(str(src_dir / "anthropic.rs"))}},
                ],
            },
            {
                "step_index": 3,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [
                    {"name": "run_command", "args": {"CommandLine": json.dumps("rg clean ./crates/mehh-ai/src")}},
                    {"name": "run_command", "args": {"CommandLine": json.dumps("cargo test -p mehh-cli --test anti_drift_guardrails")}},
                    {"name": "run_command", "args": {"CommandLine": json.dumps("cargo test -p mehh-cli --test workspace_guardrails")}},
                    {"name": "run_command", "args": {"CommandLine": json.dumps("cargo test -p mehh-cli --test wiring_contracts")}},
                ],
            },
            {"step_index": 4, "type": "GENERIC", "content": "Command exited with code 0."},
            {"step_index": 5, "type": "GENERIC", "content": "Command exited with code 0."},
            {"step_index": 6, "type": "GENERIC", "content": "Command exited with code 0."},
            {"step_index": 7, "type": "GENERIC", "content": "Command exited with code 0."},
        ])
        assert evaluate_stop({"terminationReason": "NO_TOOL_CALL", "transcriptPath": str(transcript)}, repo) == {}

        # 15. Tracked registry consumer wiring: editing grep.rs without checking lib.rs fails; reading lib.rs passes
        write_turn([
            {"step_index": 1, "type": "USER_INPUT", "source": "USER_EXPLICIT"},
            {
                "step_index": 2,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [
                    {"name": "edit_file", "args": {"Path": json.dumps(str(tools_src / "grep.rs"))}},
                ],
            },
            {
                "step_index": 3,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [
                    {"name": "run_command", "args": {"CommandLine": json.dumps("cargo test -p mehh-cli")}},
                ],
            },
            {"step_index": 4, "type": "GENERIC", "content": "Command exited with code 0."},
        ])
        res_reg = evaluate_stop({"terminationReason": "NO_TOOL_CALL", "transcriptPath": str(transcript)}, repo)
        assert res_reg.get("decision") == "continue"
        assert "builtin_tools" in res_reg["reason"]
        assert "crates/mehh-tools/src/lib.rs" in res_reg["reason"]

        write_turn([
            {"step_index": 1, "type": "USER_INPUT", "source": "USER_EXPLICIT"},
            {
                "step_index": 2,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [
                    {"name": "edit_file", "args": {"Path": json.dumps(str(tools_src / "grep.rs"))}},
                    {"name": "read_file", "args": {"Path": json.dumps(str(tools_src / "lib.rs"))}},
                ],
            },
            {
                "step_index": 3,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [
                    {"name": "run_command", "args": {"CommandLine": json.dumps("cargo test -p mehh-cli")}},
                ],
            },
            {"step_index": 4, "type": "GENERIC", "content": "Command exited with code 0."},
        ])
        assert evaluate_stop({"terminationReason": "NO_TOOL_CALL", "transcriptPath": str(transcript)}, repo) == {}

        # 16. New static anti-drift checks: SubagentTool::new, ModelRegistry::load_default, SubagentTool::clone_for_child shorthand
        sub_dir = agent_src / "subagent"
        sub_dir.mkdir(parents=True)
        (agent_src / "agent_session" / "mod.rs").write_text(
            "fn dup() { let _ = SubagentTool::new(); let _ = ModelRegistry::load_default(); }\n",
            encoding="utf-8",
        )
        (sub_dir / "mod.rs").write_text(
            "fn clone_for_child(&self) -> Self { Self { depth: 1, ..self } }\n",
            encoding="utf-8",
        )
        write_turn([
            {"step_index": 1, "type": "USER_INPUT", "source": "USER_EXPLICIT"},
            {
                "step_index": 2,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [
                    {"name": "edit_file", "args": {"Path": json.dumps(str(agent_src / "agent_session" / "mod.rs"))}},
                    {"name": "edit_file", "args": {"Path": json.dumps(str(sub_dir / "mod.rs"))}},
                ],
            },
            {
                "step_index": 3,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [
                    {"name": "run_command", "args": {"CommandLine": json.dumps("cargo test -p mehh-cli")}},
                ],
            },
            {"step_index": 4, "type": "GENERIC", "content": "Command exited with code 0."},
        ])
        res_new_static = evaluate_stop({"terminationReason": "NO_TOOL_CALL", "transcriptPath": str(transcript)}, repo)
        assert res_new_static.get("decision") == "continue"
        assert "SubagentTool::new(" in res_new_static["reason"]
        assert "ModelRegistry::load_default(" in res_new_static["reason"]
        assert "clone_for_child" in res_new_static["reason"]

        # 17. Shell chaining: `|| true`, unguarded `; echo done`, and unguarded `;` chains fail; `$LASTEXITCODE` guards & `&&` pass
        (agent_src / "agent_session" / "mod.rs").write_text("pub fn clean() {}\n", encoding="utf-8")
        (sub_dir / "mod.rs").write_text("pub fn clean() {}\n", encoding="utf-8")
        for masked_cmd in (
            "cargo test -p mehh-cli --test anti_drift_guardrails --test workspace_guardrails --test wiring_contracts || true",
            "cargo test -p mehh-cli --test anti_drift_guardrails --test workspace_guardrails --test wiring_contracts; echo done",
            "cargo test -p mehh-cli --test anti_drift_guardrails; cargo test -p mehh-cli --test workspace_guardrails; cargo test -p mehh-cli --test wiring_contracts",
        ):
            write_turn([
                {"step_index": 1, "type": "USER_INPUT", "source": "USER_EXPLICIT"},
                {
                    "step_index": 2,
                    "type": "PLANNER_RESPONSE",
                    "tool_calls": [{"name": "edit_file", "args": {"Path": json.dumps(str(src_dir / "anthropic.rs"))}}],
                },
                {
                    "step_index": 3,
                    "type": "PLANNER_RESPONSE",
                    "tool_calls": [
                        {"name": "run_command", "args": {"CommandLine": json.dumps("rg clean ./crates/mehh-ai/src")}},
                        {"name": "run_command", "args": {"CommandLine": json.dumps(masked_cmd)}},
                    ],
                },
                {"step_index": 4, "type": "GENERIC", "content": "Command exited with code 0."},
                {"step_index": 5, "type": "GENERIC", "content": "Command exited with code 0."},
            ])
            res_masked = evaluate_stop({"terminationReason": "NO_TOOL_CALL", "transcriptPath": str(transcript)}, repo)
            assert res_masked.get("decision") == "continue", f"expected continue for masked command: {masked_cmd}"

        for guarded_cmd in (
            "cargo test -p mehh-cli --test anti_drift_guardrails; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }; cargo test -p mehh-cli --test workspace_guardrails; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }; cargo test -p mehh-cli --test wiring_contracts; $ec = $LASTEXITCODE; Remove-Item tmp -ErrorAction SilentlyContinue; if ($ec -ne 0) { exit $ec }",
            "cargo test -p mehh-cli --test anti_drift_guardrails && cargo test -p mehh-cli --test workspace_guardrails && cargo test -p mehh-cli --test wiring_contracts",
        ):
            write_turn([
                {"step_index": 1, "type": "USER_INPUT", "source": "USER_EXPLICIT"},
                {
                    "step_index": 2,
                    "type": "PLANNER_RESPONSE",
                    "tool_calls": [{"name": "edit_file", "args": {"Path": json.dumps(str(src_dir / "anthropic.rs"))}}],
                },
                {
                    "step_index": 3,
                    "type": "PLANNER_RESPONSE",
                    "tool_calls": [
                        {"name": "run_command", "args": {"CommandLine": json.dumps("rg clean ./crates/mehh-ai/src")}},
                        {"name": "run_command", "args": {"CommandLine": json.dumps(guarded_cmd)}},
                    ],
                },
                {"step_index": 4, "type": "GENERIC", "content": "Command exited with code 0."},
                {"step_index": 5, "type": "GENERIC", "content": "Command exited with code 0."},
            ])
            assert evaluate_stop({"terminationReason": "NO_TOOL_CALL", "transcriptPath": str(transcript)}, repo) == {}

        # 18. `--skip=`, `--skip`, and `--manifest-path` bypasses fail; `--test-threads 1` and `2>&1` pass
        for bypass_cmd in (
            "cargo test -p mehh-cli -- --skip=",
            "cargo test -p mehh-cli -- --skip workspace",
            "cargo test --manifest-path /tmp/other/Cargo.toml --workspace",
        ):
            write_turn([
                {"step_index": 1, "type": "USER_INPUT", "source": "USER_EXPLICIT"},
                {
                    "step_index": 2,
                    "type": "PLANNER_RESPONSE",
                    "tool_calls": [{"name": "edit_file", "args": {"Path": json.dumps(str(src_dir / "anthropic.rs"))}}],
                },
                {
                    "step_index": 3,
                    "type": "PLANNER_RESPONSE",
                    "tool_calls": [
                        {"name": "run_command", "args": {"CommandLine": json.dumps("rg clean ./crates/mehh-ai/src")}},
                        {"name": "run_command", "args": {"CommandLine": json.dumps(bypass_cmd)}},
                    ],
                },
                {"step_index": 4, "type": "GENERIC", "content": "Command exited with code 0."},
                {"step_index": 5, "type": "GENERIC", "content": "Command exited with code 0."},
            ])
            res_bypass = evaluate_stop({"terminationReason": "NO_TOOL_CALL", "transcriptPath": str(transcript)}, repo)
            assert res_bypass.get("decision") == "continue", f"expected continue for {bypass_cmd}"

        write_turn([
            {"step_index": 1, "type": "USER_INPUT", "source": "USER_EXPLICIT"},
            {
                "step_index": 2,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [{"name": "edit_file", "args": {"Path": json.dumps(str(src_dir / "anthropic.rs"))}}],
            },
            {
                "step_index": 3,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [
                    {"name": "run_command", "args": {"CommandLine": json.dumps("rg clean ./crates/mehh-ai/src")}},
                    {"name": "run_command", "args": {"CommandLine": json.dumps("cargo test -p mehh-cli 2>&1 -- --test-threads 1")}},
                ],
            },
            {"step_index": 4, "type": "GENERIC", "content": "Command exited with code 0."},
            {"step_index": 5, "type": "GENERIC", "content": "Command exited with code 0."},
        ])
        assert evaluate_stop({"terminationReason": "NO_TOOL_CALL", "transcriptPath": str(transcript)}, repo) == {}

        # 19. `grep_search` does not spoof targets via Query and is unaffected by `;`/`||` in Query
        write_turn([
            {"step_index": 1, "type": "USER_INPUT", "source": "USER_EXPLICIT"},
            {
                "step_index": 2,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [
                    {"name": "edit_file", "args": {"Path": json.dumps(str(agent_src / "settings.rs"))}},
                    {"name": "grep_search", "args": {"SearchPath": json.dumps(str(src_dir)), "Query": json.dumps("bootstrap.rs; rpc/mod.rs || foo")}},
                    {"name": "read_file", "args": {"Path": json.dumps(str(agent_src / "rpc" / "mod.rs"))}},
                ],
            },
            {
                "step_index": 3,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [
                    {"name": "run_command", "args": {"CommandLine": json.dumps("cargo test -p mehh-cli")}},
                ],
            },
            {"step_index": 4, "type": "GENERIC", "content": "Command exited with code 0."},
        ])
        res_grep_spoof = evaluate_stop({"terminationReason": "NO_TOOL_CALL", "transcriptPath": str(transcript)}, repo)
        assert res_grep_spoof.get("decision") == "continue"
        assert "bootstrap.rs" in res_grep_spoof["reason"]

        write_turn([
            {"step_index": 1, "type": "USER_INPUT", "source": "USER_EXPLICIT"},
            {
                "step_index": 2,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [
                    {"name": "edit_file", "args": {"Path": json.dumps(str(src_dir / "anthropic.rs"))}},
                    {"name": "grep_search", "args": {"SearchPath": json.dumps(str(src_dir)), "Query": json.dumps("foo; bar || baz")}},
                ],
            },
            {
                "step_index": 3,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [
                    {"name": "run_command", "args": {"CommandLine": json.dumps("cargo test -p mehh-cli")}},
                ],
            },
            {"step_index": 4, "type": "GENERIC", "content": "Command exited with code 0."},
        ])
        assert evaluate_stop({"terminationReason": "NO_TOOL_CALL", "transcriptPath": str(transcript)}, repo) == {}

        # 20. `call_mcp_tool` fastsh (`run_batch` + `run`) with JSON-encoded string Arguments and fastsh output envelopes
        write_turn([
            {"step_index": 1, "type": "USER_INPUT", "source": "USER_EXPLICIT"},
            {
                "step_index": 2,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [
                    {"name": "edit_file", "args": {"Path": json.dumps(str(src_dir / "anthropic.rs"))}},
                    {
                        "name": "call_mcp_tool",
                        "args": {
                            "ServerName": json.dumps("fastsh"),
                            "ToolName": json.dumps("run_batch"),
                            "Arguments": json.dumps({"cmds": ["rg clean ./crates/mehh-ai/src", "echo done"], "cwd": str(repo)}),
                        },
                    },
                ],
            },
            {"step_index": 3, "type": "GENERIC", "content": "ok"},
            {"step_index": 4, "type": "GENERIC", "content": "[12ms · 2 jobs · 2 built-in]"},
            {
                "step_index": 5,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [
                    {
                        "name": "call_mcp_tool",
                        "args": {
                            "ServerName": json.dumps("fastsh"),
                            "ToolName": json.dumps("run"),
                            "Arguments": json.dumps({"cmd": "cargo test -p mehh-cli", "cwd": str(repo)}),
                        },
                    },
                ],
            },
            {"step_index": 6, "type": "GENERIC", "content": "[942ms · external]"},
        ])
        assert evaluate_stop({"terminationReason": "NO_TOOL_CALL", "transcriptPath": str(transcript)}, repo) == {}

        # 21. `call_mcp_tool` fastsh failure footer (`exit 101` / `1 failed`) must still block Stop
        write_turn([
            {"step_index": 1, "type": "USER_INPUT", "source": "USER_EXPLICIT"},
            {
                "step_index": 2,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [
                    {"name": "edit_file", "args": {"Path": json.dumps(str(src_dir / "anthropic.rs"))}},
                    {
                        "name": "call_mcp_tool",
                        "args": {
                            "ServerName": json.dumps("fastsh"),
                            "ToolName": json.dumps("run_batch"),
                            "Arguments": json.dumps({"cmds": ["rg clean ./crates/mehh-ai/src"], "cwd": str(repo)}),
                        },
                    },
                ],
            },
            {"step_index": 3, "type": "GENERIC", "content": "ok"},
            {"step_index": 4, "type": "GENERIC", "content": "[4ms · 1 job · 1 built-in]"},
            {
                "step_index": 5,
                "type": "PLANNER_RESPONSE",
                "tool_calls": [
                    {
                        "name": "call_mcp_tool",
                        "args": {
                            "ServerName": json.dumps("fastsh"),
                            "ToolName": json.dumps("run_batch"),
                            "Arguments": json.dumps({"cmds": ["echo hi", "cargo test -p mehh-cli"], "cwd": str(repo)}),
                        },
                    },
                ],
            },
            {"step_index": 6, "type": "GENERIC", "content": "[47ms · 2 jobs · 1 built-in · 1 failed]"},
        ])
        res_fastsh_fail = evaluate_stop({"terminationReason": "NO_TOOL_CALL", "transcriptPath": str(transcript)}, repo)
        assert res_fastsh_fail.get("decision") == "continue"

    print("stop_wiring_guard self-test passed (21/21 scenarios)")


def main() -> int:
    if len(sys.argv) > 1 and sys.argv[1] == "--self-test":
        run_self_test()
        return 0
    try:
        raw = sys.stdin.read()
        payload = json.loads(raw) if raw.strip() else {}
        repo_root = pathlib.Path(__file__).resolve().parents[2]
        result = evaluate_stop(payload, repo_root)
    except Exception as exc:
        print(f"stop_wiring_guard error (fail-closed): {exc}", file=sys.stderr)
        result = {
            "decision": "continue",
            "reason": f"stop_wiring_guard failed closed due to an internal error: {exc}",
        }
    sys.stdout.write(json.dumps(result))
    return 0


if __name__ == "__main__":
    sys.exit(main())
