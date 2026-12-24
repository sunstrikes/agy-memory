#!/usr/bin/env python3
"""Fetch and normalize mainstream industry memory benchmarks into `memory-bench` JSONL format.

All downloads and converted artifacts are stored outside git under `~/.cache/agy-memory-bench/`.
Supports: recall-eval, longmemeval, memory-agent-bench, locomo, stale, membench, all.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import sys
import urllib.error
import urllib.request
from pathlib import Path
from typing import Any

ALL_DATASETS = [
    "recall-eval",
    "longmemeval",
    "memory-agent-bench",
    "locomo",
    "stale",
    "membench",
]

LOCOMO_RAW_URL = (
    "https://raw.githubusercontent.com/snap-research/locomo/main/data/locomo10.json"
)
LONGMEMEVAL_REL = "longmemeval_s_cleaned.json"

STOPWORDS = {
    "a", "an", "the", "is", "are", "was", "were", "be", "been", "being",
    "do", "does", "did", "have", "has", "had", "will", "would", "could",
    "should", "may", "might", "can", "of", "in", "on", "at", "to", "for",
    "with", "by", "from", "as", "into", "about", "after", "before", "during",
    "what", "which", "who", "whom", "whose", "where", "when", "why", "how",
    "that", "this", "these", "those", "it", "its", "they", "them", "their",
    "he", "him", "his", "she", "her", "we", "us", "our", "you", "your",
    "i", "me", "my", "and", "or", "but", "not", "no", "if", "then", "so",
    "than", "too", "very", "just", "also", "any", "some", "many", "much",
    "tell", "please", "remember", "mentioned", "previous", "earlier", "last",
    "time", "session", "conversation", "user", "assistant", "say", "said",
}


def slugify(text: str, max_len: int = 48) -> str:
    s = re.sub(r"[^a-zA-Z0-9]+", "-", text.lower()).strip("-")
    return (s[:max_len] or "item").strip("-")


def short_hash(text: str) -> str:
    return hashlib.sha1(text.encode("utf-8", errors="ignore")).hexdigest()[:8]


def extract_query(question: str, mode: str) -> str:
    q = " ".join(question.split()).strip()
    if mode == "raw" or len(q) <= 24:
        return q
    # Keep quoted tokens and distinctive content words/identifiers (helps trigram FTS5 floor).
    tokens = re.findall(r"[A-Za-z0-9_./:-]{3,}|[\u4e00-\u9fff]{2,}", q)
    kept: list[str] = []
    for tok in tokens:
        low = tok.lower().strip(".,?!;:'\"()[]{}")
        if not low or low in STOPWORDS:
            continue
        if low not in {k.lower() for k in kept}:
            kept.append(tok.strip(".,?!;:'\"()[]{}"))
    if not kept:
        return q
    # Pick the longest/most specific term first (matches Engram FTS5 exact-phrase/trigram well).
    kept_sorted = sorted(kept, key=lambda t: (-int(any(c.isdigit() or c in "_./-:" for c in t)), -len(t)))
    return kept_sorted[0]


def make_record(
    rec_id: str,
    project: str,
    title: str,
    content: str,
    topic_key: str,
    age_days: int,
    *,
    obs_type: str = "discovery",
    tag: str = "external",
    usage_count: int = 1,
    pinned: bool = False,
    needed_in_future: bool = True,
    superseded: bool = False,
) -> dict[str, Any]:
    return {
        "id": rec_id,
        "scope": f"{project}__ext00001",
        "engram_project": project,
        "engram_scope": "project",
        "obs_type": obs_type,
        "slug": slugify(rec_id),
        "title": title[:160],
        "content": content.strip(),
        "topic_key": topic_key,
        "age_days": max(1, int(age_days)),
        "last_used_days_ago": max(1, int(age_days)),
        "usage_count": usage_count,
        "pinned": pinned,
        "needed_in_future": needed_in_future,
        "superseded": superseded,
        "is_global_pref": False,
        "tag": tag,
    }


def make_query(
    qid: str,
    category: str,
    language: str,
    target_repo: str,
    query: str,
    gold_ids: list[str],
    stale_ids: list[str] | None = None,
    is_negative: bool = False,
) -> dict[str, Any]:
    return {
        "id": qid,
        "category": category,
        "language": language,
        "target_repo": f"{target_repo}__ext00001",
        "query": query,
        "gold_ids": gold_ids,
        "stale_ids": stale_ids or [],
        "is_negative": is_negative,
    }


def write_jsonl(path: Path, rows: list[dict[str, Any]]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("w", encoding="utf-8") as f:
        for row in rows:
            f.write(json.dumps(row, ensure_ascii=False) + "\n")


def download_file(url: str, dest: Path) -> Path:
    dest.parent.mkdir(parents=True, exist_ok=True)
    if dest.is_file() and dest.stat().st_size > 0:
        return dest
    print(f"[fetch] {url} -> {dest}", file=sys.stderr)
    req = urllib.request.Request(url, headers={"User-Agent": "agy-memory-bench/1.0"})
    with urllib.request.urlopen(req, timeout=120) as resp, dest.open("wb") as out:
        while chunk := resp.read(1024 * 1024):
            out.write(chunk)
    return dest


def require_hf_hub() -> Any:
    try:
        import huggingface_hub  # type: ignore

        return huggingface_hub
    except ImportError:
        raise RuntimeError(
            "missing optional package `huggingface_hub`; install with: "
            f"{sys.executable} -m pip install huggingface_hub pyarrow"
        ) from None


def require_pyarrow_parquet() -> Any:
    try:
        import pyarrow.parquet as pq  # type: ignore

        return pq
    except ImportError:
        raise RuntimeError(
            "missing optional package `pyarrow`; install with: "
            f"{sys.executable} -m pip install pyarrow"
        ) from None


def read_hf_snapshot(repo_id: str, cache_dir: Path, hf_endpoint: str, patterns: list[str]) -> Path:
    hf = require_hf_hub()
    return Path(
        hf.snapshot_download(
            repo_id=repo_id,
            repo_type="dataset",
            local_dir=str(cache_dir / "raw"),
            allow_patterns=patterns,
            endpoint=hf_endpoint,
        )
    )


def convert_locomo(out_dir: Path, limit: int, query_mode: str, dry_run: bool) -> dict[str, Any]:
    raw_path = out_dir / "raw" / "locomo10.json"
    if dry_run:
        return {"dataset": "locomo", "url": LOCOMO_RAW_URL, "out_dir": str(out_dir)}
    download_file(LOCOMO_RAW_URL, raw_path)
    data = json.loads(raw_path.read_text(encoding="utf-8"))
    records: list[dict[str, Any]] = []
    queries: list[dict[str, Any]] = []

    for conv_idx, item in enumerate(data):
        conv_id = str(item.get("sample_id") or f"c{conv_idx}")
        conv = item.get("conversation", {})
        sess_keys = sorted(
            [k for k in conv if re.fullmatch(r"session_\d+", k)],
            key=lambda k: int(k.split("_")[1]),
        )
        total_sess = max(len(sess_keys), 1)
        for rank, sk in enumerate(sess_keys):
            sess_num = sk.split("_")[1]
            turns = conv.get(sk) or []
            lines = []
            for t in turns:
                speaker = t.get("speaker", "speaker")
                text = str(t.get("text", "")).strip()
                if text:
                    lines.append(f"{speaker}: {text}")
            age_days = max(1, (total_sess - rank) * 3)
            rec_id = f"locomo-{conv_id}-s{sess_num}"
            date_str = str(conv.get(f"{sk}_date_time", ""))
            records.append(
                make_record(
                    rec_id,
                    "locomo",
                    f"LoCoMo {conv_id} session {sess_num} ({date_str})".strip(),
                    "\n".join(lines),
                    f"locomo/{conv_id}/session-{sess_num}",
                    age_days,
                    obs_type="discovery",
                    tag="cold_archived" if age_days > 30 else "session",
                )
            )

        for qa_idx, qa in enumerate(item.get("qa") or []):
            if limit > 0 and len(queries) >= limit:
                break
            cat_num = qa.get("category")
            is_neg = cat_num == 5 or (
                not qa.get("answer") and bool(qa.get("adversarial_answer"))
            )
            cat_map = {
                1: "single_hop",
                2: "temporal",
                3: "open_domain",
                4: "multi_hop",
                5: "negative_abstention",
            }
            cat = cat_map.get(cat_num, "decision")
            gold_ids: list[str] = []
            for ev in qa.get("evidence") or []:
                m = re.match(r"D(\d+):", str(ev))
                if m:
                    rid = f"locomo-{conv_id}-s{m.group(1)}"
                    if rid not in gold_ids:
                        gold_ids.append(rid)
            if not is_neg and not gold_ids:
                continue
            q_text = str(qa.get("question", "")).strip()
            queries.append(
                make_query(
                    f"locomo-{conv_id}-q{qa_idx}",
                    cat,
                    "en",
                    "locomo",
                    extract_query(q_text, query_mode),
                    [] if is_neg else gold_ids,
                    is_negative=is_neg,
                )
            )
        if limit > 0 and len(queries) >= limit:
            break

    write_jsonl(out_dir / "records.jsonl", records)
    write_jsonl(out_dir / "queries.jsonl", queries)
    return {"dataset": "locomo", "records": len(records), "queries": len(queries), "out_dir": str(out_dir)}


def convert_longmemeval(
    out_dir: Path, limit: int, query_mode: str, hf_endpoint: str, dry_run: bool
) -> dict[str, Any]:
    url = f"{hf_endpoint.rstrip('/')}/datasets/xiaowu0162/longmemeval-cleaned/resolve/main/{LONGMEMEVAL_REL}"
    raw_path = out_dir / "raw" / LONGMEMEVAL_REL
    if dry_run:
        return {"dataset": "longmemeval", "url": url, "out_dir": str(out_dir)}
    download_file(url, raw_path)
    items = json.loads(raw_path.read_text(encoding="utf-8"))
    if limit > 0:
        items = items[:limit]

    records: list[dict[str, Any]] = []
    seen_recs: set[str] = set()
    queries: list[dict[str, Any]] = []

    for idx, item in enumerate(items):
        qid = str(item.get("question_id") or f"lme-{idx}")
        qtype = str(item.get("question_type") or "extraction")
        is_abs = qid.endswith("_abs") or "abstention" in qtype.lower()
        q_text = str(item.get("question") or "").strip()
        ans_sids = [str(s) for s in (item.get("answer_session_ids") or [])]
        haystack_ids = [str(s) for s in (item.get("haystack_session_ids") or [])]
        haystack_sessions = item.get("haystack_sessions") or []

        gold_ids: list[str] = []
        stale_ids: list[str] = []
        q_kw = extract_query(q_text, "keywords").lower()

        total = max(len(haystack_sessions), 1)
        for s_idx, turns in enumerate(haystack_sessions):
            sid = haystack_ids[s_idx] if s_idx < len(haystack_ids) else f"s{s_idx}"
            rid = f"lme-{qid}-{sid}"
            if rid not in seen_recs:
                seen_recs.add(rid)
                lines = [
                    f"{t.get('role', 'turn')}: {str(t.get('content', '')).strip()}"
                    for t in turns
                    if isinstance(t, dict) and str(t.get("content", "")).strip()
                ]
                body = "\n".join(lines)
                age_days = max(1, total - s_idx)
                is_gold = sid in ans_sids
                is_stale = (
                    not is_gold
                    and qtype == "knowledge-update"
                    and len(q_kw) >= 4
                    and q_kw in body.lower()
                )
                records.append(
                    make_record(
                        rid,
                        "longmemeval",
                        f"LongMemEval {qid} session {sid}",
                        body,
                        f"longmemeval/{qid}/{sid}",
                        age_days,
                        obs_type="decision" if is_gold else "discovery",
                        tag="knowledge_update_stale" if is_stale else ("gold" if is_gold else "haystack"),
                        needed_in_future=is_gold,
                        superseded=is_stale,
                    )
                )
            if sid in ans_sids:
                gold_ids.append(rid)
            elif qtype == "knowledge-update" and len(q_kw) >= 4:
                text_blob = " ".join(str(t.get("content", "")) for t in turns if isinstance(t, dict)).lower()
                if q_kw in text_blob:
                    stale_ids.append(rid)

        cat = "negative_abstention" if is_abs else (
            "updated_conflict" if qtype == "knowledge-update" else qtype
        )
        queries.append(
            make_query(
                qid,
                cat,
                "en",
                "longmemeval",
                extract_query(q_text, query_mode),
                [] if is_abs else gold_ids,
                stale_ids=stale_ids,
                is_negative=is_abs,
            )
        )

    write_jsonl(out_dir / "records.jsonl", records)
    write_jsonl(out_dir / "queries.jsonl", queries)
    return {"dataset": "longmemeval", "records": len(records), "queries": len(queries), "out_dir": str(out_dir)}


def _flatten_recall_eval_messages(raw_messages: Any, fallback_prompt: str, max_chars: int = 24000) -> str:
    parts: list[str] = []
    if isinstance(raw_messages, list):
        for item in raw_messages:
            if isinstance(item, str):
                try:
                    msg = json.loads(item)
                except json.JSONDecodeError:
                    parts.append(item.strip())
                    continue
            elif isinstance(item, dict):
                msg = item
            else:
                continue
            role = str(msg.get("role") or "msg")
            if role == "system":
                continue
            content = msg.get("content")
            if isinstance(content, list):
                content_str = "\n".join(
                    str(c.get("text", "")) if isinstance(c, dict) else str(c) for c in content
                )
            else:
                content_str = str(content or "")
            content_str = content_str.strip()
            if content_str:
                parts.append(f"{role}: {content_str}")
            if sum(len(p) for p in parts) >= max_chars:
                break
    text = "\n".join(parts).strip() or fallback_prompt.strip()
    return text[:max_chars]


def convert_recall_eval(
    out_dir: Path, limit: int, query_mode: str, hf_endpoint: str, dry_run: bool
) -> dict[str, Any]:
    if dry_run:
        return {
            "dataset": "recall-eval",
            "repo": "huggingface/recall-eval",
            "out_dir": str(out_dir),
        }
    snap = read_hf_snapshot(
        "huggingface/recall-eval",
        out_dir,
        hf_endpoint,
        ["*.py", "*.jsonl", "*.parquet", "**/*.jsonl", "**/*.parquet"],
    )
    pq = require_pyarrow_parquet()
    records: list[dict[str, Any]] = []
    queries: list[dict[str, Any]] = []
    seen_recs: set[str] = set()

    # Map each subset/lang parquet to its exact question file(s) so shared session IDs
    # (e.g. sharegpt EN vs ZH) never collide.
    pairs: list[tuple[str, Path, Path, str]] = [
        ("funes-memory", snap / "funes-memory/traces.parquet", snap / "funes-memory/questions.jsonl", "en"),
        ("sharegpt-en", snap / "sharegpt/traces-en.parquet", snap / "sharegpt/questions-en.jsonl", "en"),
        ("sharegpt-zh", snap / "sharegpt/traces-zh.parquet", snap / "sharegpt/questions-zh.jsonl", "zh"),
        ("swe-chat-zh", snap / "swe-chat/traces.parquet", snap / "swe-chat/questions-zh.jsonl", "zh"),
        ("swe-chat-pt", snap / "swe-chat/traces.parquet", snap / "swe-chat/questions-pt.jsonl", "pt"),
    ]
    loaded_parquets: dict[Path, list[dict[str, Any]]] = {}

    for subset, pfile, qfile, lang in pairs:
        if not pfile.is_file() or not qfile.is_file():
            continue
        if limit > 0 and len(queries) >= limit:
            break
        q_rows = [json.loads(ln) for ln in qfile.read_text(encoding="utf-8").splitlines() if ln.strip()]
        needed_sids: set[str] = set()
        subset_queries: list[dict[str, Any]] = []
        for i, obj in enumerate(q_rows):
            if limit > 0 and len(queries) + len(subset_queries) >= limit:
                break
            q_text = str(obj.get("question") or obj.get("query") or "").strip()
            if not q_text:
                continue
            gold_sids: list[str] = []
            for g in obj.get("gold") or []:
                if isinstance(g, dict) and g.get("session_id"):
                    sid = str(g["session_id"])
                    if sid not in gold_sids:
                        gold_sids.append(sid)
                        needed_sids.add(sid)
            if not gold_sids:
                continue
            cat = str(obj.get("kind") or obj.get("type") or "decision").lower()
            subset_queries.append(
                make_query(
                    f"{subset}:{obj.get('id') or f'q{i}'}",
                    cat,
                    lang,
                    "recall-eval",
                    extract_query(q_text, query_mode),
                    [f"{subset}:{sid}" for sid in gold_sids],
                    is_negative=False,
                )
            )
        if not subset_queries:
            continue
        queries.extend(subset_queries)

        if pfile not in loaded_parquets:
            loaded_parquets[pfile] = pq.read_table(
                pfile, columns=["harness", "session_id", "prompt", "messages"]
            ).to_pylist()
        rows = loaded_parquets[pfile]
        # Keep every gold session plus up to 120 distractor sessions per subset for fast realistic eval.
        distractors = 0
        total = max(len(rows), 1)
        for i, row in enumerate(rows):
            sid = str(row.get("session_id") or "")
            if not sid:
                continue
            if sid not in needed_sids:
                if distractors >= 120:
                    continue
                distractors += 1
            rec_id = f"{subset}:{sid}"
            if rec_id in seen_recs:
                continue
            seen_recs.add(rec_id)
            content = _flatten_recall_eval_messages(
                row.get("messages"), str(row.get("prompt") or "")
            )
            if not content:
                continue
            harness = str(row.get("harness") or subset)
            title = f"[{subset}/{harness}] session {sid[:12]}"
            records.append(
                make_record(
                    rec_id,
                    "recall-eval",
                    title,
                    content,
                    f"recall-eval/{subset}/{short_hash(sid)}",
                    max(1, (total - i) % 90 + 1),
                    obs_type="discovery",
                    tag=subset,
                    needed_in_future=(sid in needed_sids),
                )
            )

    write_jsonl(out_dir / "records.jsonl", records)
    write_jsonl(out_dir / "queries.jsonl", queries)
    return {
        "dataset": "recall-eval",
        "records": len(records),
        "queries": len(queries),
        "raw_score_py": str(snap / "score.py") if (snap / "score.py").is_file() else None,
        "out_dir": str(out_dir),
    }


def _convert_parquet_qa_repo(
    key: str,
    repo_id: str,
    out_dir: Path,
    limit: int,
    query_mode: str,
    hf_endpoint: str,
    dry_run: bool,
) -> dict[str, Any]:
    if dry_run:
        return {"dataset": key, "repo": repo_id, "out_dir": str(out_dir)}
    snap = read_hf_snapshot(
        repo_id,
        out_dir,
        hf_endpoint,
        ["*.parquet", "*.jsonl", "*.json", "**/*.parquet", "**/*.jsonl", "**/*.json"],
    )
    pq = require_pyarrow_parquet()
    records: list[dict[str, Any]] = []
    queries: list[dict[str, Any]] = []

    def ingest_row(split: str, idx: int, row: dict[str, Any]) -> None:
        if limit > 0 and len(queries) >= limit:
            return
        context = str(
            row.get("context") or row.get("document") or row.get("dialogue") or row.get("text") or ""
        ).strip()
        if not context:
            return
        chunks = [c.strip() for c in re.split(r"\n{2,}", context) if c.strip()]
        if not chunks:
            chunks = [context]
        # Cap chunks per scenario to keep local FTS5 indexing snappy while retaining order.
        if len(chunks) > 40:
            step = max(1, len(chunks) // 40)
            chunks = ["\n\n".join(chunks[j : j + step]) for j in range(0, len(chunks), step)]
        total_c = len(chunks)
        chunk_ids: list[str] = []
        for ci, ch in enumerate(chunks):
            cid = f"{key}-{split}-{idx}-c{ci}"
            chunk_ids.append(cid)
            records.append(
                make_record(
                    cid,
                    key,
                    f"{key} {split} #{idx} chunk {ci}",
                    ch,
                    f"{key}/{split}/{idx}/c{ci}",
                    max(1, (total_c - ci) * 2),
                    obs_type="discovery",
                    tag=split,
                    superseded=(("conflict" in split.lower() or key == "stale") and ci < total_c - 1),
                )
            )
        raw_qs = row.get("questions") or row.get("query") or row.get("question")
        q_list = raw_qs if isinstance(raw_qs, list) else ([raw_qs] if raw_qs else [])
        cat = "updated_conflict" if ("conflict" in split.lower() or key == "stale") else split.lower()
        for qi, q_item in enumerate(q_list):
            if limit > 0 and len(queries) >= limit:
                break
            q_text = str(q_item.get("question", "") if isinstance(q_item, dict) else q_item).strip()
            if not q_text:
                continue
            is_neg = bool(
                (isinstance(q_item, dict) and q_item.get("is_abstention"))
                or row.get("is_abstention")
                or "premise" in cat
            )
            gold = [] if is_neg else [chunk_ids[-1]]
            stale = chunk_ids[:-1] if ("conflict" in cat and len(chunk_ids) > 1) else []
            queries.append(
                make_query(
                    f"{key}-{split}-{idx}-q{qi}",
                    "negative_abstention" if is_neg else cat,
                    "en",
                    key,
                    extract_query(q_text, query_mode),
                    gold,
                    stale_ids=stale,
                    is_negative=is_neg,
                )
            )

    for pfile in sorted(snap.rglob("*.parquet")):
        split = pfile.stem
        for i, row in enumerate(pq.read_table(pfile).to_pylist()):
            ingest_row(split, i, row)
            if limit > 0 and len(queries) >= limit:
                break
    if not records:
        for jfile in sorted(snap.rglob("*.jsonl")):
            split = jfile.stem
            for i, line in enumerate(jfile.read_text(encoding="utf-8").splitlines()):
                if line.strip():
                    ingest_row(split, i, json.loads(line))
                if limit > 0 and len(queries) >= limit:
                    break
    if not records:
        for jfile in sorted(snap.rglob("*.json")):
            loaded = json.loads(jfile.read_text(encoding="utf-8"))
            rows = loaded if isinstance(loaded, list) else loaded.get("data") or loaded.get("items") or []
            for i, row in enumerate(rows):
                if isinstance(row, dict):
                    ingest_row(jfile.stem, i, row)
                if limit > 0 and len(queries) >= limit:
                    break

    write_jsonl(out_dir / "records.jsonl", records)
    write_jsonl(out_dir / "queries.jsonl", queries)
    return {"dataset": key, "records": len(records), "queries": len(queries), "out_dir": str(out_dir)}


def run_one(name: str, args: argparse.Namespace) -> dict[str, Any]:
    out_dir = Path(args.cache_dir).expanduser() / name
    if name == "locomo":
        return convert_locomo(out_dir, args.limit, args.query_mode, args.dry_run)
    if name == "longmemeval":
        return convert_longmemeval(out_dir, args.limit, args.query_mode, args.hf_endpoint, args.dry_run)
    if name == "recall-eval":
        return convert_recall_eval(out_dir, args.limit, args.query_mode, args.hf_endpoint, args.dry_run)
    if name == "memory-agent-bench":
        return _convert_parquet_qa_repo(
            name, "ai-hyz/MemoryAgentBench", out_dir, args.limit, args.query_mode, args.hf_endpoint, args.dry_run
        )
    if name == "stale":
        return _convert_parquet_qa_repo(
            name, "STALEproj/STALE", out_dir, args.limit, args.query_mode, args.hf_endpoint, args.dry_run
        )
    if name == "membench":
        return _convert_parquet_qa_repo(
            name, "mteb/MemBench", out_dir, args.limit, args.query_mode, args.hf_endpoint, args.dry_run
        )
    raise ValueError(f"unknown dataset: {name}")


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Fetch and convert mainstream industry memory benchmarks for `memory-bench`."
    )
    parser.add_argument(
        "--dataset",
        required=True,
        choices=[*ALL_DATASETS, "all"],
        help="Target benchmark dataset key (or `all`).",
    )
    parser.add_argument(
        "--cache-dir",
        default=os.path.expanduser("~/.cache/agy-memory-bench"),
        help="Directory outside git for raw downloads and converted JSONL files.",
    )
    parser.add_argument(
        "--limit",
        type=int,
        default=200,
        help="Max queries per dataset (0 = full split).",
    )
    parser.add_argument(
        "--query-mode",
        choices=["keywords", "raw"],
        default="keywords",
        help="Use extracted keyword terms for lexical FTS5 floor testing or raw natural-language questions.",
    )
    parser.add_argument(
        "--hf-endpoint",
        default=os.environ.get("HF_ENDPOINT", "https://huggingface.co"),
        help="Hugging Face endpoint override (e.g. https://hf-mirror.com).",
    )
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="Print planned dataset sources and output paths without downloading.",
    )
    args = parser.parse_args()

    targets = ALL_DATASETS if args.dataset == "all" else [args.dataset]
    exit_code = 0
    for name in targets:
        try:
            res = run_one(name, args)
            print(json.dumps(res, ensure_ascii=False))
        except (RuntimeError, urllib.error.URLError, ValueError) as exc:
            print(json.dumps({"dataset": name, "error": str(exc)}, ensure_ascii=False), file=sys.stderr)
            exit_code = 1
    return exit_code


if __name__ == "__main__":
    raise SystemExit(main())
