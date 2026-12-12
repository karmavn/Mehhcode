---
name: review-export
description: Export uncommitted diff (`modified_files_dump.txt`, `modified_diff_dump.txt`), `--area execpolicy` (`execpolicy_dump.txt`), or <=10 production-only codebase parts (`mehhcode_dump_parts/`) as UTF-8 (no BOM) `.txt` files.
---

- Uncommitted diff dump: `python .agents/skills/review-export/scripts/export_review_dumps.py`
- Area dump (`execpolicy`, UTF-8 no BOM): `python .agents/skills/review-export/scripts/export_review_dumps.py --area execpolicy`
- Full production dump (`<= N` parts): `python .agents/skills/review-export/scripts/export_review_dumps.py --full-parts 10`
- Do not stage/commit generated `.txt` dumps or `mehhcode_dump_parts/`. On external review feedback, verify cited `file:line` against source and label `Agree` / `Partially Agree` / `Disagree`.
