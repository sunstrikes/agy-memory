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
from typing import Any, Callable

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

ZH_STOP_PATTERN = re.compile(
    r"(请问|什么|怎么|如何|为什么|哪个|哪些|是否|多少|时候|之前|上次|记得|提到|关于|以及|或者|但是|如果|因为|所以|我们|你们|他们|这个|那个|这些|那些|的|了|吗|呢|吧|啊|在|是|有|和|与|把|被|给|对|中)"
)


def slugify(text: str, max_len: int = 48) -> str:
    s = re.sub(r"[^a-zA-Z0-9]+", "-", text.lower()).strip("-")
    return (s[:max_len] or "item").strip("-")


def short_hash(text: str) -> str:
    return hashlib.sha1(text.encode("utf-8", errors="ignore")).hexdigest()[:8]


def extract_keywords(question: str, max_terms: int = 3) -> list[str]:
    """Extract 2-3 distinctive ASCII/identifier or CJK keyword terms for lexical FTS5."""
    q = " ".join(question.split()).strip()
    if not q:
        return []
    raw_terms: list[str] = []
    # 1) Technical identifiers & ASCII words (>= 3 chars).
    for tok in re.findall(r"[A-Za-z0-9_./:-]{3,}", q):
        cleaned = tok.strip(".,?!;:'\"()[]{}")
        low = cleaned.lower()
        if len(low) >= 3 and low not in STOPWORDS:
            raw_terms.append(cleaned)
    # 2) CJK runs split on common question particles/stopwords so a full clause isn't kept as 1 token.
    for span in re.findall(r"[\u4e00-\u9fff]{2,}", q):
        for seg in ZH_STOP_PATTERN.split(span):
            seg = seg.strip()
            if len(seg) >= 2 and not ZH_STOP_PATTERN.fullmatch(seg):
                # Cap overly long unbroken CJK fragments to a compact 6-char phrase.
                raw_terms.append(seg[:6])

    deduped: list[str] = []
    seen: set[str] = set()
    for term in raw_terms:
        low = term.lower()
        if low not in seen:
            seen.add(low)
            deduped.append(term)
    if not deduped:
        return []

    def score(t: str) -> tuple[int, int, int]:
        has_ident = int(any(c.isdigit() or c in "_./-:" for c in t))
        is_cjk = int(any("\u4e00" <= c <= "\u9fff" for c in t))
        return (-has_ident, -is_cjk, -len(t))

    return sorted(deduped, key=score)[:max_terms]


def extract_query(question: str, mode: str) -> str:
    q = " ".join(question.split()).strip()
    if mode == "raw" or len(q) <= 24:
        return q
    terms = extract_keywords(q, max_terms=3)
    return " ".join(terms) if terms else q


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
    cited_in_handbook: bool = False,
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
        "cited_in_handbook": cited_in_handbook,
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
    raw_dir = cache_dir / "raw"
    # Reuse already-cached local snapshot offline when parquet/jsonl/json files exist.
    if raw_dir.is_dir() and any(
        raw_dir.rglob(ext) for ext in ("*.parquet", "*.jsonl", "*.json")
    ):
        for ext in ("*.parquet", "*.jsonl", "*.json"):
            if next(raw_dir.rglob(ext), None) is not None:
                return raw_dir
    hf = require_hf_hub()
    return Path(
        hf.snapshot_download(
            repo_id=repo_id,
            repo_type="dataset",
            local_dir=str(raw_dir),
            allow_patterns=patterns,
            endpoint=hf_endpoint,
        )
    )


def _scaled_recent_age(index: int, total: int, max_days: int = 24) -> int:
    """Monotonic recency inside the active 30d window so QA benchmarks without real
    retention timestamps don't suffer arbitrary modulo-90 drops in `codex-native`."""
    if total <= 1:
        return 1
    frac = 1.0 - (index / max(total - 1, 1))
    return max(1, int(round(1 + frac * (max_days - 1))))


def convert_locomo(out_dir: Path, args: argparse.Namespace) -> dict[str, Any]:
    raw_path = out_dir / "raw" / "locomo10.json"
    if args.dry_run:
        return {"dataset": "locomo", "url": LOCOMO_RAW_URL, "out_dir": str(out_dir)}
    download_file(LOCOMO_RAW_URL, raw_path)
    data = json.loads(raw_path.read_text(encoding="utf-8"))
    records: list[dict[str, Any]] = []
    queries: list[dict[str, Any]] = []

    # Official LoCoMo taxonomy (`snap-research/locomo`):
    # 1 = multi-hop, 2 = temporal, 3 = open-domain, 4 = single-hop, 5 = adversarial (abstention).
    cat_map = {
        1: "multi_hop",
        2: "temporal",
        3: "open_domain",
        4: "single_hop",
        5: "negative_abstention",
    }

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
            if args.limit > 0 and len(queries) >= args.limit:
                break
            cat_num = qa.get("category")
            is_neg = cat_num == 5 or (
                not qa.get("answer") and bool(qa.get("adversarial_answer"))
            )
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
                    extract_query(q_text, args.query_mode),
                    [] if is_neg else gold_ids,
                    is_negative=is_neg,
                )
            )
        if args.limit > 0 and len(queries) >= args.limit:
            break

    write_jsonl(out_dir / "records.jsonl", records)
    write_jsonl(out_dir / "queries.jsonl", queries)
    return {"dataset": "locomo", "records": len(records), "queries": len(queries), "out_dir": str(out_dir)}


def convert_longmemeval(out_dir: Path, args: argparse.Namespace) -> dict[str, Any]:
    url = f"{args.hf_endpoint.rstrip('/')}/datasets/xiaowu0162/longmemeval-cleaned/resolve/main/{LONGMEMEVAL_REL}"
    raw_path = out_dir / "raw" / LONGMEMEVAL_REL
    if args.dry_run:
        return {"dataset": "longmemeval", "url": url, "out_dir": str(out_dir)}
    download_file(url, raw_path)
    items = json.loads(raw_path.read_text(encoding="utf-8"))
    if args.limit > 0:
        items = items[: args.limit]

    records: list[dict[str, Any]] = []
    seen_recs: set[str] = set()
    queries: list[dict[str, Any]] = []

    for idx, item in enumerate(items):
        qid = str(item.get("question_id") or f"lme-{idx}")
        qtype = str(item.get("question_type") or "extraction")
        is_abs = qid.endswith("_abs") or "abstention" in qtype.lower()
        q_text = str(item.get("question") or "").strip()
        ans_sids = {str(s) for s in (item.get("answer_session_ids") or [])}
        haystack_ids = [str(s) for s in (item.get("haystack_session_ids") or [])]
        haystack_sessions = item.get("haystack_sessions") or []

        # Locate the latest answer session index so only *older* non-answer sessions
        # (`s_idx < max_gold_idx`) can be marked as superseded `stale_ids`.
        gold_indices = [
            s_idx
            for s_idx in range(len(haystack_sessions))
            if (haystack_ids[s_idx] if s_idx < len(haystack_ids) else f"s{s_idx}") in ans_sids
        ]
        max_gold_idx = max(gold_indices) if gold_indices else -1

        gold_ids: list[str] = []
        stale_ids: list[str] = []
        q_terms = [t.lower() for t in extract_keywords(q_text, max_terms=3) if len(t) >= 4]

        total = max(len(haystack_sessions), 1)
        for s_idx, turns in enumerate(haystack_sessions):
            sid = haystack_ids[s_idx] if s_idx < len(haystack_ids) else f"s{s_idx}"
            rid = f"lme-{qid}-{sid}"
            lines = [
                f"{t.get('role', 'turn')}: {str(t.get('content', '')).strip()}"
                for t in turns
                if isinstance(t, dict) and str(t.get("content", "")).strip()
            ]
            body = "\n".join(lines)
            body_lower = body.lower()
            is_gold = sid in ans_sids
            is_stale = (
                not is_gold
                and qtype == "knowledge-update"
                and max_gold_idx >= 0
                and s_idx < max_gold_idx
                and bool(q_terms)
                and any(term in body_lower for term in q_terms)
            )
            if rid not in seen_recs:
                seen_recs.add(rid)
                records.append(
                    make_record(
                        rid,
                        "longmemeval",
                        f"LongMemEval {qid} session {sid}",
                        body,
                        f"longmemeval/{qid}/{sid}",
                        _scaled_recent_age(s_idx, total, max_days=28),
                        obs_type="decision" if is_gold else "discovery",
                        tag="knowledge_update_stale" if is_stale else ("gold" if is_gold else "haystack"),
                        needed_in_future=is_gold,
                        superseded=is_stale,
                    )
                )
            if is_gold:
                gold_ids.append(rid)
            elif is_stale:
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
                extract_query(q_text, args.query_mode),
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


def convert_recall_eval(out_dir: Path, args: argparse.Namespace) -> dict[str, Any]:
    if args.dry_run:
        return {
            "dataset": "recall-eval",
            "repo": "huggingface/recall-eval",
            "max_distractors": args.max_distractors,
            "out_dir": str(out_dir),
        }
    snap = read_hf_snapshot(
        "huggingface/recall-eval",
        out_dir,
        args.hf_endpoint,
        ["*.py", "*.jsonl", "*.parquet", "**/*.jsonl", "**/*.parquet"],
    )
    pq = require_pyarrow_parquet()
    records: list[dict[str, Any]] = []
    queries: list[dict[str, Any]] = []
    seen_recs: set[str] = set()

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
        if args.limit > 0 and len(queries) >= args.limit:
            break
        q_rows = [json.loads(ln) for ln in qfile.read_text(encoding="utf-8").splitlines() if ln.strip()]
        needed_sids: set[str] = set()
        subset_queries: list[dict[str, Any]] = []
        for i, obj in enumerate(q_rows):
            if args.limit > 0 and len(queries) + len(subset_queries) >= args.limit:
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
                    extract_query(q_text, args.query_mode),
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
        distractors = 0
        kept_rows: list[dict[str, Any]] = []
        for row in rows:
            sid = str(row.get("session_id") or "")
            if not sid:
                continue
            if sid not in needed_sids:
                if args.max_distractors > 0 and distractors >= args.max_distractors:
                    continue
                distractors += 1
            kept_rows.append(row)

        total = max(len(kept_rows), 1)
        for i, row in enumerate(kept_rows):
            sid = str(row.get("session_id") or "")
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
                    # Keep within active 30d window since recall-eval traces have no synthetic eviction ages.
                    _scaled_recent_age(i, total, max_days=24),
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
        "max_distractors": args.max_distractors,
        "raw_score_py": str(snap / "score.py") if (snap / "score.py").is_file() else None,
        "out_dir": str(out_dir),
    }


def _extract_string_list(val: Any) -> list[str]:
    if val is None:
        return []
    if isinstance(val, str):
        s = val.strip()
        return [s] if s else []
    if isinstance(val, list):
        out: list[str] = []
        for item in val:
            if isinstance(item, str) and item.strip():
                out.append(item.strip())
            elif isinstance(item, list):
                out.extend(_extract_string_list(item))
            elif isinstance(item, dict):
                for k in ("answer", "text", "value"):
                    if isinstance(item.get(k), str) and item[k].strip():
                        out.append(item[k].strip())
        return out
    return []


def _ground_chunks_from_answers(
    chunks: list[str],
    chunk_ids: list[str],
    answers: list[str],
    stale_answers: list[str],
    q_terms: list[str],
    is_conflict: bool,
) -> tuple[list[str], list[str]]:
    """Ground gold and stale chunk IDs from real answer/evidence strings rather than fabricating
    `chunk_ids[-1]`. Returns `([], [])` if no chunk matches."""
    chunks_lower = [c.lower() for c in chunks]
    matched_gold_indices: list[int] = []
    for ans in answers:
        norm = " ".join(ans.lower().split())
        if len(norm) < 2:
            continue
        for ci, cl in enumerate(chunks_lower):
            if norm in cl and ci not in matched_gold_indices:
                matched_gold_indices.append(ci)
    if not matched_gold_indices:
        return [], []

    # On conflict splits, the latest chunk matching the current answer is authoritative.
    if is_conflict:
        gold_idx = max(matched_gold_indices)
        gold_ids = [chunk_ids[gold_idx]]
    else:
        gold_idx = max(matched_gold_indices)
        gold_ids = [chunk_ids[i] for i in sorted(matched_gold_indices)]

    stale_ids: list[str] = []
    if is_conflict:
        stale_indices: set[int] = set()
        for old_ans in stale_answers:
            norm = " ".join(old_ans.lower().split())
            if len(norm) < 2:
                continue
            for ci in range(gold_idx):
                if norm in chunks_lower[ci]:
                    stale_indices.add(ci)
        # Fallback when upstream omits explicit `old_answer`: earlier chunks mentioning the
        # query's distinctive terms (excluding the gold chunk itself).
        if not stale_indices and q_terms:
            for ci in range(gold_idx):
                if any(t in chunks_lower[ci] for t in q_terms):
                    stale_indices.add(ci)
        stale_ids = [chunk_ids[i] for i in sorted(stale_indices)]

    return gold_ids, stale_ids


def _convert_parquet_qa_repo(
    key: str,
    repo_id: str,
    out_dir: Path,
    args: argparse.Namespace,
) -> dict[str, Any]:
    if args.dry_run:
        return {"dataset": key, "repo": repo_id, "out_dir": str(out_dir)}
    snap = read_hf_snapshot(
        repo_id,
        out_dir,
        args.hf_endpoint,
        ["*.parquet", "*.jsonl", "*.json", "**/*.parquet", "**/*.jsonl", "**/*.json"],
    )
    records: list[dict[str, Any]] = []
    queries: list[dict[str, Any]] = []
    skipped_ungrounded = 0

    def ingest_row(split: str, idx: int, row: dict[str, Any]) -> None:
        nonlocal skipped_ungrounded
        if args.limit > 0 and len(queries) >= args.limit:
            return
        context = str(
            row.get("context") or row.get("document") or row.get("dialogue") or row.get("text") or ""
        ).strip()
        if not context:
            return
        chunks = [c.strip() for c in re.split(r"\n{2,}", context) if c.strip()]
        if not chunks:
            chunks = [context]
        if len(chunks) > 40:
            step = max(1, len(chunks) // 40)
            chunks = ["\n\n".join(chunks[j : j + step]) for j in range(0, len(chunks), step)]

        raw_qs = row.get("questions") or row.get("query") or row.get("question")
        q_list = raw_qs if isinstance(raw_qs, list) else ([raw_qs] if raw_qs else [])
        row_answers = row.get("answers") or row.get("answer")
        row_stale_answers = (
            row.get("old_answers")
            or row.get("old_answer")
            or row.get("outdated_answer")
            or row.get("pre_change_answer")
        )
        is_conflict = "conflict" in split.lower() or key == "stale"
        cat = "updated_conflict" if is_conflict else split.lower()

        total_c = len(chunks)
        chunk_ids = [f"{key}-{split}-{idx}-c{ci}" for ci in range(total_c)]
        row_queries: list[dict[str, Any]] = []
        row_gold_set: set[str] = set()
        row_stale_set: set[str] = set()

        for qi, q_item in enumerate(q_list):
            if args.limit > 0 and len(queries) + len(row_queries) >= args.limit:
                break
            q_text = str(q_item.get("question", "") if isinstance(q_item, dict) else q_item).strip()
            if not q_text:
                continue
            is_neg = bool(
                (isinstance(q_item, dict) and q_item.get("is_abstention"))
                or row.get("is_abstention")
                or "premise" in cat
            )
            if is_neg:
                gold, stale = [], []
            else:
                q_ans_raw = (
                    q_item.get("answers") or q_item.get("answer")
                    if isinstance(q_item, dict)
                    else (row_answers[qi] if isinstance(row_answers, list) and qi < len(row_answers) else row_answers)
                )
                q_stale_raw = (
                    q_item.get("old_answer") or q_item.get("outdated_answer")
                    if isinstance(q_item, dict)
                    else (
                        row_stale_answers[qi]
                        if isinstance(row_stale_answers, list) and qi < len(row_stale_answers)
                        else row_stale_answers
                    )
                )
                q_terms = [t.lower() for t in extract_keywords(q_text, max_terms=3) if len(t) >= 4]
                gold, stale = _ground_chunks_from_answers(
                    chunks,
                    chunk_ids,
                    _extract_string_list(q_ans_raw),
                    _extract_string_list(q_stale_raw),
                    q_terms,
                    is_conflict,
                )
                if not gold:
                    skipped_ungrounded += 1
                    continue

            row_gold_set.update(gold)
            row_stale_set.update(stale)
            row_queries.append(
                make_query(
                    f"{key}-{split}-{idx}-q{qi}",
                    "negative_abstention" if is_neg else cat,
                    "en",
                    key,
                    extract_query(q_text, args.query_mode),
                    gold,
                    stale_ids=stale,
                    is_negative=is_neg,
                )
            )

        if not row_queries:
            return
        for ci, ch in enumerate(chunks):
            cid = chunk_ids[ci]
            records.append(
                make_record(
                    cid,
                    key,
                    f"{key} {split} #{idx} chunk {ci}",
                    ch,
                    f"{key}/{split}/{idx}/c{ci}",
                    _scaled_recent_age(ci, total_c, max_days=28),
                    obs_type="decision" if cid in row_gold_set else "discovery",
                    tag=split,
                    needed_in_future=(cid in row_gold_set),
                    superseded=(cid in row_stale_set),
                )
            )
        queries.extend(row_queries)

    # Require `pyarrow` lazily only when parquet files actually exist.
    parquet_files = sorted(snap.rglob("*.parquet"))
    if parquet_files:
        pq = require_pyarrow_parquet()
        for pfile in parquet_files:
            split = pfile.stem
            for i, row in enumerate(pq.read_table(pfile).to_pylist()):
                ingest_row(split, i, row)
                if args.limit > 0 and len(queries) >= args.limit:
                    break
    if not records:
        for jfile in sorted(snap.rglob("*.jsonl")):
            split = jfile.stem
            for i, line in enumerate(jfile.read_text(encoding="utf-8").splitlines()):
                if line.strip():
                    ingest_row(split, i, json.loads(line))
                if args.limit > 0 and len(queries) >= args.limit:
                    break
    if not records:
        for jfile in sorted(snap.rglob("*.json")):
            loaded = json.loads(jfile.read_text(encoding="utf-8"))
            rows = loaded if isinstance(loaded, list) else loaded.get("data") or loaded.get("items") or []
            for i, row in enumerate(rows):
                if isinstance(row, dict):
                    ingest_row(jfile.stem, i, row)
                if args.limit > 0 and len(queries) >= args.limit:
                    break

    write_jsonl(out_dir / "records.jsonl", records)
    write_jsonl(out_dir / "queries.jsonl", queries)
    return {
        "dataset": key,
        "records": len(records),
        "queries": len(queries),
        "skipped_ungrounded": skipped_ungrounded,
        "out_dir": str(out_dir),
    }


DATASET_HANDLERS: dict[str, Callable[[Path, argparse.Namespace], dict[str, Any]]] = {
    "recall-eval": convert_recall_eval,
    "longmemeval": convert_longmemeval,
    "memory-agent-bench": lambda out_dir, args: _convert_parquet_qa_repo(
        "memory-agent-bench", "ai-hyz/MemoryAgentBench", out_dir, args
    ),
    "locomo": convert_locomo,
    "stale": lambda out_dir, args: _convert_parquet_qa_repo(
        "stale", "STALEproj/STALE", out_dir, args
    ),
    "membench": lambda out_dir, args: _convert_parquet_qa_repo(
        "membench", "mteb/MemBench", out_dir, args
    ),
}

ALL_DATASETS = list(DATASET_HANDLERS.keys())


def run_one(name: str, args: argparse.Namespace) -> dict[str, Any]:
    handler = DATASET_HANDLERS.get(name)
    if handler is None:
        raise ValueError(f"unknown dataset: {name}")
    out_dir = Path(args.cache_dir).expanduser() / name
    return handler(out_dir, args)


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
        "--max-distractors",
        type=int,
        default=120,
        help="Max non-gold distractor sessions per subset in `recall-eval` (0 = keep all).",
    )
    parser.add_argument(
        "--query-mode",
        choices=["keywords", "raw"],
        default="keywords",
        help="Use 2-3 extracted keywords for lexical FTS5 floor testing or raw natural-language questions.",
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
