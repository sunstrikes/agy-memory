---
name: memory-bench
description: >-
  Run isolated benchmarks comparing agy-memory against codex-native across
  eviction, recall, Contamination@5, token consumption, and latency using the
  built-in suite or mainstream industry datasets (recall-eval, LongMemEval,
  MemoryAgentBench, LoCoMo, STALE, MemBench). Manual invocation only.
disable-model-invocation: true
---

# Memory Benchmark (`/memory-bench`)

Project-only manual runbook for evaluating `agy-memory` optimization changes against `codex-native` (`openai/codex@52baeae2` flat 30d/64cap Markdown rules). Always keep runs isolated from `~/.agy-memory/` and `~/.engram/`; download external datasets outside git under `~/.cache/agy-memory-bench/`.

For dataset licenses, splits, schema mappings, and `Contamination@5` caveats, read [references/datasets.md](./references/datasets.md).

## 1. Build `memory-bench`

Use the TUNA sparse Cargo mirror when running in this environment:

```bash
CFG='source.mirror.registry="sparse+https://mirrors.tuna.tsinghua.edu.cn/crates.io-index/"'
cargo --config "$CFG" test --offline -p memory-bench
cargo --config "$CFG" build --offline --release -p memory-bench
```

## 2. Run the Built-in Baseline (`codex-native` vs `agy-memory`)

```bash
./target/release/memory-bench \
  --dataset-name builtin \
  --scales 1000,10000 \
  --queries-per-scale 120 \
  --include-engram-cli \
  --out-json ~/.cache/agy-memory-bench/reports/builtin.json \
  --out-jsonl ~/.cache/agy-memory-bench/reports/history.jsonl
```

Covers Layer 1 deterministic eviction replay (`codex-native` vs `agy-memory` vs `agy-memory-cited` 90d/365d citation retention), Layer 2 isolated `Ctx::for_home` `SessionStart` hook latency, summary token caps & `MEMORY.md` byte caps, Layer 3 recall / `Contamination@5` (over conflict queries with `stale_ids`, `n/a` when absent) / abstention (`n/a` when no negative queries) across `hot-markdown-scan`, `all-markdown-scan`, `engram-fts5-direct` (with & without scoped `topic_key` upsert), `engram-mcp-warm`, and `engram-cli-cold` (with dynamic per-category & per-language breakdowns), plus Layer 4 `1k/10k` Engram scale latency & recall-stability sweep and Layer 5 symmetric offline token ledger.

## 3. Fetch & Convert Mainstream Industry Datasets

Supported keys: `recall-eval`, `longmemeval`, `memory-agent-bench`, `locomo`, `stale`, `membench`, or `all`.

```bash
# Preview URLs & cache paths without downloading
/root/venv-314/bin/python3 .agents/skills/memory-bench/scripts/fetch_and_convert.py \
  --dataset all --dry-run

# Download & convert one dataset (cap at 200 queries for fast iteration; 0 = full split)
/root/venv-314/bin/python3 .agents/skills/memory-bench/scripts/fetch_and_convert.py \
  --dataset locomo --limit 200

# Optional Hugging Face mirror (if direct access is slow/blocked)
HF_ENDPOINT=https://hf-mirror.com \
/root/venv-314/bin/python3 .agents/skills/memory-bench/scripts/fetch_and_convert.py \
  --dataset longmemeval --limit 200
```

Outputs per dataset land at:
- `~/.cache/agy-memory-bench/<name>/records.jsonl`
- `~/.cache/agy-memory-bench/<name>/queries.jsonl`

If a Parquet / Hugging Face dataset requires optional Python packages (`huggingface_hub`, `pyarrow`), the script prints the exact `pip install` command instead of failing opaquely. For `recall-eval`, pass `--max-distractors 0` to keep all distractor sessions (default `120` per subset).

## 4. Evaluate an External Dataset

```bash
NAME=locomo
./target/release/memory-bench \
  --dataset-name "$NAME" \
  --engram-project "$NAME" \
  --records-jsonl "$HOME/.cache/agy-memory-bench/$NAME/records.jsonl" \
  --dataset "$HOME/.cache/agy-memory-bench/$NAME/queries.jsonl" \
  --skip-eviction \
  --scales 1000,10000 \
  --queries-per-scale 120 \
  --out-json "$HOME/.cache/agy-memory-bench/reports/$NAME.json" \
  --out-jsonl "$HOME/.cache/agy-memory-bench/reports/history.jsonl"
```

- Remove `--skip-eviction` only when the converted records carry meaningful `needed_in_future` / `pinned` labels (e.g., `builtin` or curated internal regression sets).
- Add `--include-engram-cli` when checking process cold-start regressions; use `--skip-mcp` for rapid inner-loop FTS5 iterations.
- For `recall-eval` upstream comparability, you can also run `recall-eval`'s own `score.py` directly on its cached output directory.

## 5. Regression Gates (Compare Before & After Changes)

Compare the new run against the previous baseline in `history.jsonl` across **all 4 axes** so no single metric games the others:
1. **Quality**: `hit@5` and `mrr` do not drop; `abstention_acc` does not regress.
2. **Staleness**: `contam@5` (computed strictly over positive queries with non-empty `stale_ids`; `n/a` if none) does not increase — `updated_conflict` (shared `topic_key`) must stay at `0%`, while `implicit_invalidation` intentionally uses distinct `topic_key`s to expose lexical-only contamination honestly.
3. **Tokens**: `session_start_tok` stays under caps (`global <= 1000`, `project <= 1500`); `q_tok_p50` / `q_tok_p95` do not inflate; `consol_total` is reported as `estimated_offline` unless measured via live gateway `GatewayTokenUsage`.
4. **Latency**: `ss_ms_p95`, `engram-fts5-direct p95`, and `engram-mcp-warm p95` stay flat across `1k -> 10k` (avoid comparing in-memory linear scans as if they were 10k disk files).

## 6. Verification Checklist

- Confirm reports are written outside git (default `~/.cache/agy-memory-bench/reports/`).
- Confirm `git status` shows no stray downloaded datasets inside the repository.
- When adding a real-world failure case, sanitize secrets/paths and append it to a private JSONL regression file fed via `--dataset`.
