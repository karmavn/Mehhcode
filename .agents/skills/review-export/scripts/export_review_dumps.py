import argparse
from bisect import bisect_right
import os
import pathlib
import subprocess
import sys

CRATE_ORDER = [
    "mehh-agent",
    "mehh-execpolicy",
    "mehh-sandbox",
    "mehh-ai",
    "mehh-tui",
    "mehh-mcp",
    "mehh-tools",
    "mehh-coding-agent",
    "mehh-cli",
]

ROOT_CONFIGS = [
    "Cargo.toml",
    "deny.toml",
    "clippy.toml",
    "README.md",
    "SCOPE.md",
    "AGENTS.md",
]

AREA_PRESETS: dict[str, tuple[str, str, list[str]]] = {
    "execpolicy": (
        "execpolicy_dump.txt",
        "MEHH-EXECPOLICY AREA",
        [
            "crates/mehh-execpolicy/Cargo.toml",
            "crates/mehh-execpolicy/src/lib.rs",
            "crates/mehh-coding-agent/src/permissions.rs",
            "crates/mehh-coding-agent/src/tool_inspection.rs",
            "crates/mehh-interactive/src/events/input.rs",
            "crates/mehh-coding-agent/tests/integration/test_tool_inspection.rs",
            "crates/mehh-tools/src/bash.rs",
            "crates/mehh-tools/src/powershell.rs",
            "crates/mehh-tools/src/core/shell.rs",
        ],
    ),
}


def assert_no_bom(path: pathlib.Path) -> bytes:
    raw = path.read_bytes()
    if raw.startswith(b"\xef\xbb\xbf"):
        raise ValueError(f"UTF-8 BOM detected in {path}")
    return raw


def _has_git_head(repo_dir: pathlib.Path) -> bool:
    return (
        subprocess.run(
            ["git", "rev-parse", "--verify", "HEAD"],
            cwd=repo_dir,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        ).returncode
        == 0
    )


def export_modified_dumps(repo_dir: pathlib.Path) -> int:
    files_out = repo_dir / "modified_files_dump.txt"
    diff_out = repo_dir / "modified_diff_dump.txt"
    diff_base = ["HEAD"] if _has_git_head(repo_dir) else ["--cached"]

    res = subprocess.run(
        ["git", "diff", "--name-only", *diff_base],
        cwd=repo_dir,
        capture_output=True,
        text=True,
        encoding="utf-8",
        check=True,
    )
    files = sorted(f.strip() for f in res.stdout.splitlines() if f.strip())
    files = [f for f in files if (repo_dir / f).is_file()]

    total_lines = 0
    with files_out.open("w", encoding="utf-8", newline="\n") as out:
        out.write(f"# DUMP OF ALL MODIFIED FILES ({len(files)} files)\n\n")
        for rel in files:
            content = (repo_dir / rel).read_text(encoding="utf-8", errors="replace")
            lines_count = len(content.splitlines())
            total_lines += lines_count
            out.write("=" * 80 + "\n")
            out.write(f"FILE: {rel} ({lines_count} lines)\n")
            out.write("=" * 80 + "\n\n")
            out.write(content)
            if not content.endswith("\n"):
                out.write("\n")
            out.write("\n")

    diff_res = subprocess.run(
        ["git", "diff", *diff_base],
        cwd=repo_dir,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        check=True,
    )
    diff_out.write_text(diff_res.stdout, encoding="utf-8", newline="\n")

    for label, path in [("Files", files_out), ("Diff", diff_out)]:
        raw = assert_no_bom(path)
        out_lines = len(raw.splitlines())
        extra = f"{len(files)} files ({total_lines} source lines), " if label == "Files" else ""
        print(f"{label} dump: {extra}{out_lines} lines, {len(raw)} bytes, BOM=False -> {path}")
    return 0


def _is_ident_prefix(src: str, i: int) -> bool:
    return i == 0 or not (src[i - 1].isalnum() or src[i - 1] == "_")


def _skip_rust_comment_or_literal(src: str, i: int) -> int | None:
    n = len(src)
    ch = src[i]
    if ch == "/" and i + 1 < n and src[i + 1] == "/":
        nl = src.find("\n", i)
        return n if nl == -1 else nl + 1
    if ch == "/" and i + 1 < n and src[i + 1] == "*":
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
        return i
    if ch in ("r", "b", "c") and _is_ident_prefix(src, i):
        k = i + (1 if src[i : i + 2] in ("br", "cr") else 0)
        if k < n and src[k] == "r":
            j = k + 1
            while j < n and src[j] == "#":
                j += 1
            if j < n and src[j] == '"':
                hashes = j - (k + 1)
                end_pat = '"' + ("#" * hashes)
                pos = src.find(end_pat, j + 1)
                return n if pos == -1 else pos + len(end_pat)
    if ch == '"' or (ch in ("b", "c") and _is_ident_prefix(src, i) and i + 1 < n and src[i + 1] == '"'):
        i += 2 if ch != '"' else 1
        while i < n:
            if src[i] == "\\":
                i += 2
            elif src[i] == '"':
                return i + 1
            else:
                i += 1
        return n
    if (ch == "'" or (ch == "b" and _is_ident_prefix(src, i) and i + 1 < n and src[i + 1] == "'")) and i + 1 < n:
        q = i + (1 if ch == "b" else 0)
        if q + 3 < n and src[q + 1] == "\\":
            limit = min(q + 16, n)
            k = q + 3
            while k < limit and src[k] != "\n":
                if src[k] == "'":
                    return k + 1
                k += 1
        elif q + 2 < n and src[q + 1] not in ("\\", "'", "\n") and src[q + 2] == "'":
            return q + 3
    return None


def _is_cfg_all_test_body(inner: str) -> bool:
    depth = 0
    start = 0
    items = []
    for idx, ch in enumerate(inner):
        if ch == "(":
            depth += 1
        elif ch == ")":
            depth = max(0, depth - 1)
        elif ch == "," and depth == 0:
            items.append(inner[start:idx])
            start = idx + 1
    items.append(inner[start:])
    for item in items:
        if item == "test":
            return True
        if item.startswith("all(") and item.endswith(")") and _is_cfg_all_test_body(item[4:-1]):
            return True
    return False


def _is_cfg_test_attr(attr_body: str) -> bool:
    compact = "".join(attr_body.split())
    if compact == "cfg(test)":
        return True
    if compact.startswith("cfg(all(") and compact.endswith("))"):
        return _is_cfg_all_test_body(compact[8:-2])
    return False


def _parse_outer_attr(src: str, pos: int) -> tuple[int, str] | None:
    n = len(src)
    if pos >= n or src[pos] != "#":
        return None
    j = pos + 1
    while j < n and src[j].isspace():
        j += 1
    if j >= n or src[j] != "[":
        return None
    depth = 0
    start_body = j + 1
    i = j
    while i < n:
        skipped = _skip_rust_comment_or_literal(src, i)
        if skipped is not None:
            i = skipped
            continue
        if src[i] == "[":
            depth += 1
        elif src[i] == "]":
            depth -= 1
            if depth == 0:
                return i + 1, src[start_body:i]
        i += 1
    return None


def _find_item_end(src: str, start: int) -> int:
    n = len(src)
    i = start
    paren = bracket = brace = 0
    while i < n:
        skipped = _skip_rust_comment_or_literal(src, i)
        if skipped is not None:
            i = skipped
            continue
        ch = src[i]
        if ch == "(":
            paren += 1
        elif ch == ")":
            paren = max(0, paren - 1)
        elif ch == "[":
            bracket += 1
        elif ch == "]":
            bracket = max(0, bracket - 1)
        elif ch == "{":
            brace += 1
        elif ch == "}":
            brace = max(0, brace - 1)
            if brace == 0 and paren == 0 and bracket == 0:
                return i + 1
        elif ch == ";" and brace == 0 and paren == 0 and bracket == 0:
            return i + 1
        i += 1
    return n


def strip_cfg_test(src: str) -> str:
    n = len(src)
    line_starts = [0] + [idx + 1 for idx, ch in enumerate(src) if ch == "\n"]

    def line_of(offset: int) -> int:
        return bisect_right(line_starts, offset)

    ranges: list[tuple[int, int]] = []
    i = 0
    while i < n:
        skipped = _skip_rust_comment_or_literal(src, i)
        if skipped is not None:
            i = skipped
            continue
        if src[i] == "#":
            parsed = _parse_outer_attr(src, i)
            if parsed is not None:
                cursor, body = parsed
                if _is_cfg_test_attr(body):
                    while True:
                        ws = cursor
                        while ws < n and src[ws].isspace():
                            ws += 1
                        nxt = _parse_outer_attr(src, ws)
                        if nxt is None:
                            cursor = ws
                            break
                        cursor = nxt[0]
                    end = _find_item_end(src, cursor)
                    ranges.append((i, end))
                    i = end
                    continue
                i = cursor
                continue
        i += 1

    if not ranges:
        return src
    out: list[str] = []
    prev = 0
    for start, end in ranges:
        out.append(src[prev:start])
        out.append(f"// [omitted #[cfg(test)] lines {line_of(start)}..{line_of(max(start, end - 1))}]")
        prev = end
    out.append(src[prev:])
    return "".join(out)


def _collect_production_entries(repo_dir: pathlib.Path) -> list[tuple[str, str, str, int]]:
    entries: list[tuple[str, str, str, int]] = []

    def add_file(group: str, path: pathlib.Path, strip_tests: bool = False) -> None:
        rel = path.relative_to(repo_dir).as_posix()
        text = path.read_text(encoding="utf-8", errors="replace")
        if strip_tests:
            text = strip_cfg_test(text)
        entries.append((group, rel, text, len(text.splitlines())))

    for name in ROOT_CONFIGS:
        p = repo_dir / name
        if p.is_file():
            add_file("configs", p)

    wf_dir = repo_dir / ".github" / "workflows"
    if wf_dir.is_dir():
        for p in sorted(wf_dir.iterdir()):
            if p.is_file() and p.suffix in (".yml", ".yaml"):
                add_file("configs", p)

    crates_dir = repo_dir / "crates"
    discovered = {d.name: d for d in crates_dir.iterdir() if d.is_dir()} if crates_dir.is_dir() else {}
    ordered = [c for c in CRATE_ORDER if c in discovered] + sorted(c for c in discovered if c not in CRATE_ORDER)

    for crate in ordered:
        cdir = discovered[crate]
        slug = crate.removeprefix("mehh-")
        toml = cdir / "Cargo.toml"
        if toml.is_file():
            add_file(slug, toml)
        src_dir = cdir / "src"
        if src_dir.is_dir():
            for rs in sorted(src_dir.rglob("*.rs")):
                if rs.name == "tests.rs":
                    continue
                add_file(slug, rs, strip_tests=True)

    return entries


def _pack_into_parts(
    entries: list[tuple[str, str, str, int]], max_parts: int
) -> list[list[tuple[str, str, str, int]]]:
    if not entries:
        return []
    if max_parts >= len(entries):
        return [[item] for item in entries]

    def split_with_limit(limit: int) -> list[list[tuple[str, str, str, int]]]:
        parts: list[list[tuple[str, str, str, int]]] = []
        cur: list[tuple[str, str, str, int]] = []
        cur_lines = 0
        for item in entries:
            item_lines = item[3] + 6
            if cur and cur_lines + item_lines > limit:
                parts.append(cur)
                cur = [item]
                cur_lines = item_lines
            else:
                cur.append(item)
                cur_lines += item_lines
        if cur:
            parts.append(cur)
        return parts

    lo = max(item[3] + 6 for item in entries)
    hi = sum(item[3] + 6 for item in entries)
    best = hi
    while lo <= hi:
        mid = (lo + hi) // 2
        if len(split_with_limit(mid)) <= max_parts:
            best = mid
            hi = mid - 1
        else:
            lo = mid + 1
    return split_with_limit(best)


def export_full_parts(repo_dir: pathlib.Path, out_dir: pathlib.Path, max_parts: int) -> int:
    if out_dir.resolve() == repo_dir.resolve():
        raise ValueError(f"Refusing to write part dumps directly into repo root: {out_dir}")
    entries = _collect_production_entries(repo_dir)
    parts = _pack_into_parts(entries, max_parts)
    out_dir.mkdir(parents=True, exist_ok=True)
    for old in out_dir.glob("mehhcode_part*.txt"):
        old.unlink()

    total_parts = len(parts)
    for idx, items in enumerate(parts, start=1):
        seen_groups: list[str] = []
        for g, _, _, _ in items:
            if g not in seen_groups:
                seen_groups.append(g)
        slug = "_".join(seen_groups[:5]) + ("_etc" if len(seen_groups) > 5 else "")
        out_path = out_dir / f"mehhcode_part{idx:02d}_{slug}.txt"
        prod_lines = sum(it[3] for it in items)
        header_groups = ", ".join("workspace-configs" if g == "configs" else f"mehh-{g}" for g in seen_groups)
        with out_path.open("w", encoding="utf-8", newline="\n") as f:
            f.write(f"# MEHHCODE PRODUCTION SOURCE DUMP PART {idx}/{total_parts}: {header_groups}\n")
            f.write(f"# Files: {len(items)} | Production Lines (#[cfg(test)] & tests/ omitted): {prod_lines}\n")
            f.write("# Encoding: UTF-8 (no BOM)\n\n")
            f.write("## TABLE OF CONTENTS\n")
            for toc_i, (_, rel, _, lc) in enumerate(items, start=1):
                f.write(f"{toc_i:4d}. {rel} ({lc} lines)\n")
            f.write("\n")
            for _, rel, text, lc in items:
                f.write("=" * 80 + "\n")
                f.write(f"FILE: {rel} ({lc} lines)\n")
                f.write("=" * 80 + "\n\n")
                f.write(text)
                if not text.endswith("\n"):
                    f.write("\n")
                f.write("\n")

        raw = assert_no_bom(out_path)
        print(
            f"{out_path.name} | {len(items)} src | {len(raw.splitlines())} lines | "
            f"{len(raw)} bytes | BOM=False"
        )
    return 0


def export_area_dump(repo_dir: pathlib.Path, area: str, out_override: str | None) -> int:
    default_name, title, files = AREA_PRESETS[area]
    out_path = pathlib.Path(out_override) if out_override else repo_dir / default_name
    if not out_path.is_absolute():
        out_path = repo_dir / out_path

    missing = [rel for rel in files if not (repo_dir / rel).is_file()]
    if missing:
        raise FileNotFoundError(f"Missing files for area '{area}': {missing}")

    total_lines = 0
    with out_path.open("w", encoding="utf-8", newline="\n") as out:
        out.write(f"# DUMP OF {title} ({len(files)} files)\n\n")
        for rel in files:
            content = (repo_dir / rel).read_text(encoding="utf-8", errors="replace").replace("\r\n", "\n")
            lines_count = len(content.splitlines())
            total_lines += lines_count
            out.write("=" * 80 + "\n")
            out.write(f"FILE: {rel} ({lines_count} lines)\n")
            out.write("=" * 80 + "\n\n")
            out.write(content)
            if not content.endswith("\n"):
                out.write("\n")
            out.write("\n")

    raw = assert_no_bom(out_path)
    print(
        f"Area '{area}' dump: {len(files)} files ({total_lines} source lines), "
        f"{len(raw.splitlines())} lines, {len(raw)} bytes, BOM=False -> {out_path}"
    )
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Export UTF-8 (no BOM) diff, area preset, or bounded multi-part production dumps for external review."
    )
    parser.add_argument(
        "--area",
        choices=sorted(AREA_PRESETS),
        help="Export a focused area dump (e.g., execpolicy) instead of uncommitted diff.",
    )
    parser.add_argument(
        "--out",
        default=None,
        help="Optional output path relative to repo root when using --area.",
    )
    parser.add_argument(
        "--full-parts",
        nargs="?",
        const=10,
        type=int,
        metavar="N",
        help="Export production-only workspace dump split into at most N bounded .txt parts (default: 10).",
    )
    parser.add_argument(
        "--out-dir",
        default="mehhcode_dump_parts",
        help="Output directory relative to repo root for --full-parts (default: mehhcode_dump_parts).",
    )
    args = parser.parse_args()
    if args.area is not None and args.full_parts is not None:
        parser.error("--area and --full-parts are mutually exclusive")
    if args.full_parts is not None and args.full_parts < 1:
        parser.error("--full-parts must be >= 1")

    repo_dir = pathlib.Path(
        subprocess.check_output(["git", "rev-parse", "--show-toplevel"], text=True, encoding="utf-8").strip()
    )
    if args.area is not None:
        return export_area_dump(repo_dir, args.area, args.out)
    if args.full_parts is None:
        return export_modified_dumps(repo_dir)
    return export_full_parts(repo_dir, repo_dir / args.out_dir, args.full_parts)


if __name__ == "__main__":
    sys.exit(main())
