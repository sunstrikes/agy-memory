//! Bounded plaintext and (multi-frame) Zstandard readers for external session transcripts.
//!
//! External tools write both plain `.jsonl` (Claude Code, newer Codex, uncompressed DSH)
//! and Zstandard-compressed logs:
//! - Codex legacy compressed rollouts: single-frame `.jsonl.zst`
//! - DSH sessions: concatenated multi-frame `.jsonl.zstd` where each flush appends
//!   a standalone Zstd frame (`0xFD2FB528` little-endian magic).
//!
//! All readers enforce strict byte caps so pathological or huge transcripts cannot
//! exhaust memory, and recover gracefully when a trailing frame was truncated mid-write.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use anyhow::{Context, Result};

/// Zstandard frame magic number (`0xFD2FB528` in little-endian bytes).
pub const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];
const ZSTD_MAGIC_U32: u32 = 0xFD2F_B528;
const ZSTD_SKIPPABLE_MIN: u32 = 0x184D_2A50;
const ZSTD_SKIPPABLE_MAX: u32 = 0x184D_2A5F;
/// Maximum uncompressed bytes accepted from any single Zstd frame during head/tail scans.
const MAX_SINGLE_FRAME_DECODED_BYTES: usize = 16 * 1024 * 1024;
/// Hard cumulative uncompressed byte cap across a full Zstd transcript stream or frame walk.
const MAX_TOTAL_ZSTD_DECODED_BYTES: u64 = 128 * 1024 * 1024;
/// Maximum raw compressed bytes read when attempting frame-by-frame fallback recovery.
const MAX_RECOVERY_RAW_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZstdFrame {
    pub start: usize,
    pub end: usize,
    pub skippable: bool,
}

/// Returns true when the path uses a Zstandard suffix (`.zst` or `.zstd`).
pub fn is_zstd_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("zst") || ext.eq_ignore_ascii_case("zstd"))
}

/// Locate the end offset of one complete Zstandard frame starting at `start` (RFC 8878).
/// Mirrors `dsh-tui`'s `src/dsh-adapter/sessions/frames.ts` plus skippable frame support.
pub fn parse_zstd_frame_end(buf: &[u8], start: usize) -> Option<(usize, bool)> {
    if start + 4 > buf.len() {
        return None;
    }
    let magic = u32::from_le_bytes(buf[start..start + 4].try_into().ok()?);
    if (ZSTD_SKIPPABLE_MIN..=ZSTD_SKIPPABLE_MAX).contains(&magic) {
        if start + 8 > buf.len() {
            return None;
        }
        let payload_len = u32::from_le_bytes(buf[start + 4..start + 8].try_into().ok()?) as usize;
        let end = start.checked_add(8)?.checked_add(payload_len)?;
        return (end <= buf.len()).then_some((end, true));
    }
    if magic != ZSTD_MAGIC_U32 || start + 5 > buf.len() {
        return None;
    }
    let mut at = start + 4;
    let descriptor = buf[at];
    at += 1;

    let content_size_flag = (descriptor >> 6) & 0b11;
    let single_segment = (descriptor >> 5) & 1;
    let has_checksum = (descriptor >> 2) & 1;
    let dict_id_flag = descriptor & 0b11;

    if single_segment == 0 {
        at += 1; // Window_Descriptor
    }
    at += match dict_id_flag {
        0 => 0,
        1 => 1,
        2 => 2,
        _ => 4,
    };
    at += match content_size_flag {
        0 => usize::from(single_segment),
        1 => 2,
        2 => 4,
        _ => 8,
    };
    if at > buf.len() {
        return None;
    }
    loop {
        if at + 3 > buf.len() {
            return None;
        }
        let header = (buf[at] as u32) | ((buf[at + 1] as u32) << 8) | ((buf[at + 2] as u32) << 16);
        at += 3;
        let is_last = header & 1;
        let block_type = (header >> 1) & 0b11;
        let block_size = (header >> 3) as usize;
        if block_type == 3 {
            // Reserved block type -> invalid frame.
            return None;
        }
        let payload = if block_type == 1 { 1 } else { block_size };
        at = at.checked_add(payload)?;
        if at > buf.len() {
            return None;
        }
        if is_last == 1 {
            break;
        }
    }
    if has_checksum == 1 {
        at = at.checked_add(4)?;
    }
    (at <= buf.len()).then_some((at, false))
}

/// Walk consecutive complete Zstd frames from `from` up to `max_frames`.
pub fn walk_zstd_frames(buf: &[u8], from: usize, max_frames: usize) -> Vec<ZstdFrame> {
    let mut frames = Vec::new();
    let mut at = from;
    while at < buf.len() && frames.len() < max_frames {
        let Some((end, skippable)) = parse_zstd_frame_end(buf, at) else {
            break;
        };
        if end <= at {
            break;
        }
        frames.push(ZstdFrame { start: at, end, skippable });
        at = end;
    }
    frames
}

fn trailing_looks_like_truncated_zstd(tail: &[u8]) -> bool {
    if tail.is_empty() {
        return true;
    }
    if tail.len() < 4 {
        return ZSTD_MAGIC.starts_with(tail);
    }
    tail[..4] == ZSTD_MAGIC
}

/// Resynchronize on complete Zstd frames in a tail window in O(N) time.
/// Prefers a chain reaching the exact end of `buf`, and falls back to the best valid
/// chain ending right before a truncated trailing Zstd frame.
pub fn resync_tail_zstd_frames(buf: &[u8]) -> Vec<ZstdFrame> {
    if buf.len() < 5 {
        return Vec::new();
    }
    let mut visited = vec![false; buf.len()];
    let mut best: Vec<ZstdFrame> = Vec::new();
    let mut best_end = 0usize;

    for at in 0..=buf.len() - 4 {
        if visited[at] || buf[at..at + 4] != ZSTD_MAGIC {
            continue;
        }
        let frames = walk_zstd_frames(buf, at, usize::MAX);
        if frames.is_empty() {
            continue;
        }
        for f in &frames {
            visited[f.start] = true;
        }
        let end = frames.last().map(|f| f.end).unwrap_or(0);
        if end == buf.len() {
            return frames;
        }
        // Recover complete frames preceding a truncated trailing Zstd frame.
        if (trailing_looks_like_truncated_zstd(&buf[end..]) || frames.len() >= 2)
            && (end > best_end || (end == best_end && frames.len() > best.len()))
        {
            best_end = end;
            best = frames;
        }
    }
    best
}

fn decode_single_frame_bounded(frame_bytes: &[u8], max_out: usize) -> Option<String> {
    let mut decoder = zstd::stream::read::Decoder::new(frame_bytes).ok()?;
    let mut out = Vec::new();
    let limit = max_out.min(MAX_SINGLE_FRAME_DECODED_BYTES) as u64;
    let mut limited = decoder.by_ref().take(limit);
    limited.read_to_end(&mut out).ok()?;
    Some(String::from_utf8_lossy(&out).into_owned())
}

/// Result of reading a bounded prefix of a plaintext or Zstd transcript.
#[derive(Debug, Clone)]
pub struct HeadChunk {
    pub text: String,
    /// True when the entire file fit inside the read window.
    pub whole: bool,
}

/// Read the beginning of a plaintext or Zstd JSONL file, bounded by both raw and decoded bytes.
pub fn read_head_text(path: &Path, max_raw_bytes: usize, max_decoded_bytes: usize) -> Result<HeadChunk> {
    let mut file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let file_len = file.metadata().map(|m| m.len()).unwrap_or(0);
    if file_len == 0 {
        return Ok(HeadChunk { text: String::new(), whole: true });
    }
    if !is_zstd_path(path) {
        let to_read = (file_len as usize).min(max_raw_bytes).min(max_decoded_bytes);
        let whole = (to_read as u64) >= file_len;
        let mut buf = vec![0u8; to_read];
        let mut read = 0usize;
        while read < to_read {
            let n = file.read(&mut buf[read..])?;
            if n == 0 {
                break;
            }
            read += n;
        }
        buf.truncate(read);
        let slice = if whole {
            &buf[..]
        } else if let Some(pos) = buf.iter().rposition(|&b| b == b'\n') {
            &buf[..=pos]
        } else {
            &buf[..]
        };
        return Ok(HeadChunk {
            text: String::from_utf8_lossy(slice).into_owned(),
            whole,
        });
    }

    // Zstd path: read up to `max_raw_bytes`, decode complete frames if multi-frame,
    // otherwise stream-decode the first `max_decoded_bytes` (for single large frames like Codex `.jsonl.zst`).
    let raw_cap = (file_len as usize).min(max_raw_bytes);
    let mut raw = vec![0u8; raw_cap];
    let mut read = 0usize;
    while read < raw_cap {
        let n = file.read(&mut raw[read..])?;
        if n == 0 {
            break;
        }
        read += n;
    }
    raw.truncate(read);
    let raw_whole = (read as u64) >= file_len;

    let frames = walk_zstd_frames(&raw, 0, 128);
    if !frames.is_empty() {
        let mut out = String::new();
        let mut remaining = max_decoded_bytes;
        let mut all_frames_consumed = raw_whole && frames.last().is_some_and(|f| f.end == raw.len());
        for frame in &frames {
            if frame.skippable {
                continue;
            }
            if remaining == 0 {
                all_frames_consumed = false;
                break;
            }
            if let Some(decoded) = decode_single_frame_bounded(&raw[frame.start..frame.end], remaining) {
                remaining = remaining.saturating_sub(decoded.len());
                out.push_str(&decoded);
                if !out.ends_with('\n') && !decoded.is_empty() {
                    out.push('\n');
                }
            } else {
                all_frames_consumed = false;
                break;
            }
        }
        if !all_frames_consumed
            && let Some(pos) = out.rfind('\n')
        {
            out.truncate(pos + 1);
        }
        return Ok(HeadChunk { text: out, whole: all_frames_consumed });
    }

    // Single large frame larger than `max_raw_bytes` (common for Codex `.jsonl.zst`):
    // reopen and stream-decode up to `max_decoded_bytes`.
    file.seek(SeekFrom::Start(0))?;
    let decoder = zstd::stream::read::Decoder::new(file)
        .with_context(|| format!("init zstd decoder for {}", path.display()))?;
    let mut buf = Vec::new();
    let mut limited = decoder.take((max_decoded_bytes + 1) as u64);
    let _ = limited.read_to_end(&mut buf);
    let whole = buf.len() <= max_decoded_bytes;
    if !whole {
        buf.truncate(max_decoded_bytes);
        if let Some(pos) = buf.iter().rposition(|&b| b == b'\n') {
            buf.truncate(pos + 1);
        }
    }
    Ok(HeadChunk {
        text: String::from_utf8_lossy(&buf).into_owned(),
        whole,
    })
}

/// Read the tail of a plaintext or multi-frame Zstd JSONL file.
/// For single-frame Zstd files larger than `max_raw_bytes`, returns an empty string
/// (callers should rely on head metadata or full bounded parse).
pub fn read_tail_text(path: &Path, max_raw_bytes: usize, max_decoded_bytes: usize) -> Result<String> {
    let mut file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let file_len = file.metadata().map(|m| m.len()).unwrap_or(0);
    if file_len == 0 {
        return Ok(String::new());
    }
    let raw_len = (file_len as usize).min(max_raw_bytes);
    let whole = (raw_len as u64) >= file_len;
    if !whole {
        file.seek(SeekFrom::Start(file_len - raw_len as u64))?;
    }
    let mut buf = vec![0u8; raw_len];
    let mut read = 0usize;
    while read < raw_len {
        let n = file.read(&mut buf[read..])?;
        if n == 0 {
            break;
        }
        read += n;
    }
    buf.truncate(read);

    if !is_zstd_path(path) {
        let slice = if whole {
            &buf[..]
        } else if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            &buf[pos + 1..]
        } else {
            &[]
        };
        let capped = if slice.len() > max_decoded_bytes {
            let start = slice.len() - max_decoded_bytes;
            match slice[start..].iter().position(|&b| b == b'\n') {
                Some(pos) => &slice[start + pos + 1..],
                None => &slice[start..],
            }
        } else {
            slice
        };
        return Ok(String::from_utf8_lossy(capped).into_owned());
    }

    let frames = if whole {
        walk_zstd_frames(&buf, 0, usize::MAX)
    } else {
        resync_tail_zstd_frames(&buf)
    };
    if frames.is_empty() {
        return Ok(String::new());
    }
    let mut chunks: Vec<String> = Vec::new();
    let mut total = 0usize;
    for frame in frames.iter().rev() {
        if frame.skippable {
            continue;
        }
        if total >= max_decoded_bytes {
            break;
        }
        let budget = max_decoded_bytes - total;
        if let Some(decoded) = decode_single_frame_bounded(&buf[frame.start..frame.end], budget) {
            total += decoded.len();
            chunks.push(decoded);
        }
    }
    chunks.reverse();
    let mut out = String::with_capacity(total);
    for chunk in chunks {
        out.push_str(&chunk);
        if !out.ends_with('\n') && !chunk.is_empty() {
            out.push('\n');
        }
    }
    Ok(out)
}

/// Bounded full-parse snapshot of a JSONL (plain or Zstd) transcript.
#[derive(Debug, Clone)]
pub struct BoundedTranscriptLines {
    /// Leading lines captured from the start of the transcript (for header/session_meta/cwd)
    /// when the body had to be truncated to the newest `max_decoded_bytes`.
    pub head_lines: Vec<String>,
    /// Chronological lines retained within the `max_decoded_bytes` tail window.
    pub lines: Vec<String>,
    /// Total non-empty lines observed (including lines dropped before the tail window).
    pub total_lines: usize,
    /// Oversized lines skipped (> `max_line_bytes`).
    pub oversized_lines: usize,
}

const HEAD_CAPTURE_LINES: usize = 8;

/// Read a plaintext or Zstd transcript for full parsing, retaining up to `max_decoded_bytes`
/// of the newest lines plus up to 8 leading lines for session headers/metadata.
pub fn read_bounded_jsonl_lines(
    path: &Path,
    max_decoded_bytes: usize,
    max_line_bytes: usize,
) -> Result<BoundedTranscriptLines> {
    if !is_zstd_path(path) {
        return read_bounded_plain_jsonl(path, max_decoded_bytes, max_line_bytes);
    }
    match read_bounded_zstd_stream(path, max_decoded_bytes, max_line_bytes) {
        Ok(res) => Ok(res),
        Err(stream_err) => {
            // Multi-frame fallback: if the final Zstd frame was truncated mid-flush,
            // recover every complete preceding frame rather than failing the whole session.
            read_bounded_zstd_frames_fallback(path, max_decoded_bytes, max_line_bytes)
                .map_err(|_| stream_err)
        }
    }
}

fn read_bounded_plain_jsonl(
    path: &Path,
    max_decoded_bytes: usize,
    max_line_bytes: usize,
) -> Result<BoundedTranscriptLines> {
    let mut file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let file_len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let mut head_lines = Vec::new();

    if max_decoded_bytes > 0 && file_len > max_decoded_bytes as u64 {
        {
            let mut head_reader = BufReader::new(&mut file);
            for _ in 0..HEAD_CAPTURE_LINES {
                match read_one_bounded_line(&mut head_reader, max_line_bytes)? {
                    Some(Some(bytes)) => {
                        if !bytes.iter().all(u8::is_ascii_whitespace) {
                            head_lines.push(String::from_utf8_lossy(&bytes).into_owned());
                        }
                    }
                    Some(None) => {}
                    None => break,
                }
            }
        }
        let tail_start = file_len - max_decoded_bytes as u64;
        file.seek(SeekFrom::Start(tail_start))
            .with_context(|| format!("seek tail of {}", path.display()))?;
        let mut tail_reader = BufReader::new(file);
        // Drop partial line at seek offset.
        let _ = read_one_bounded_line(&mut tail_reader, 0);
        let mut lines = Vec::new();
        let mut total_lines = 0usize;
        let mut oversized_lines = 0usize;
        while let Some(line) = read_one_bounded_line(&mut tail_reader, max_line_bytes)? {
            match line {
                None => {
                    total_lines += 1;
                    oversized_lines += 1;
                }
                Some(bytes) => {
                    if bytes.iter().all(u8::is_ascii_whitespace) {
                        continue;
                    }
                    total_lines += 1;
                    lines.push(String::from_utf8_lossy(&bytes).into_owned());
                }
            }
        }
        return Ok(BoundedTranscriptLines { head_lines, lines, total_lines, oversized_lines });
    }

    let mut reader = BufReader::new(file);
    let mut lines = Vec::new();
    let mut total_lines = 0usize;
    let mut oversized_lines = 0usize;
    while let Some(line) = read_one_bounded_line(&mut reader, max_line_bytes)? {
        match line {
            None => {
                total_lines += 1;
                oversized_lines += 1;
            }
            Some(bytes) => {
                if bytes.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                total_lines += 1;
                lines.push(String::from_utf8_lossy(&bytes).into_owned());
            }
        }
    }
    Ok(BoundedTranscriptLines { head_lines, lines, total_lines, oversized_lines })
}

fn read_bounded_zstd_stream(
    path: &Path,
    max_decoded_bytes: usize,
    max_line_bytes: usize,
) -> Result<BoundedTranscriptLines> {
    let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let decoder = zstd::stream::read::Decoder::new(file)
        .with_context(|| format!("init zstd decoder for {}", path.display()))?;
    let limited = decoder.take(MAX_TOTAL_ZSTD_DECODED_BYTES);
    let mut reader = BufReader::new(limited);
    collect_bounded_tail_lines(&mut reader, max_decoded_bytes, max_line_bytes)
}

fn read_bounded_zstd_frames_fallback(
    path: &Path,
    max_decoded_bytes: usize,
    max_line_bytes: usize,
) -> Result<BoundedTranscriptLines> {
    let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let file_len = file.metadata().map(|m| m.len()).unwrap_or(0);
    if file_len > MAX_RECOVERY_RAW_BYTES {
        anyhow::bail!("zstd fallback skipped: {} exceeds 64 MiB", path.display());
    }
    let mut raw = Vec::with_capacity(file_len as usize);
    file.take(MAX_RECOVERY_RAW_BYTES).read_to_end(&mut raw)?;
    let frames = walk_zstd_frames(&raw, 0, usize::MAX);
    if frames.is_empty() {
        anyhow::bail!("no valid zstd frames in {}", path.display());
    }
    let mut head_lines: Vec<String> = Vec::new();
    let mut window: VecDeque<String> = VecDeque::new();
    let mut window_bytes = 0usize;
    let mut total_lines = 0usize;
    let mut oversized_lines = 0usize;
    let mut dropped_any = false;
    let mut total_decoded: u64 = 0;

    for frame in &frames {
        if frame.skippable {
            continue;
        }
        let remaining = MAX_TOTAL_ZSTD_DECODED_BYTES.saturating_sub(total_decoded);
        if remaining == 0 {
            break;
        }
        let frame_cap = (remaining as usize).min(MAX_SINGLE_FRAME_DECODED_BYTES);
        let Some(decoded) = decode_single_frame_bounded(&raw[frame.start..frame.end], frame_cap) else {
            break;
        };
        total_decoded = total_decoded.saturating_add(decoded.len() as u64);
        for raw_line in decoded.split('\n') {
            let trimmed = raw_line.trim_end_matches('\r');
            if trimmed.trim().is_empty() {
                continue;
            }
            total_lines += 1;
            if trimmed.len() > max_line_bytes {
                oversized_lines += 1;
                continue;
            }
            let owned = trimmed.to_string();
            if head_lines.len() < HEAD_CAPTURE_LINES {
                head_lines.push(owned.clone());
            }
            push_tail_line(&mut window, &mut window_bytes, &mut dropped_any, owned, max_decoded_bytes);
        }
    }

    if !dropped_any {
        head_lines.clear();
    }
    Ok(BoundedTranscriptLines {
        head_lines,
        lines: window.into_iter().collect(),
        total_lines,
        oversized_lines,
    })
}

fn collect_bounded_tail_lines(
    reader: &mut impl BufRead,
    max_decoded_bytes: usize,
    max_line_bytes: usize,
) -> Result<BoundedTranscriptLines> {
    let mut head_lines: Vec<String> = Vec::new();
    let mut window: VecDeque<String> = VecDeque::new();
    let mut window_bytes = 0usize;
    let mut total_lines = 0usize;
    let mut oversized_lines = 0usize;
    let mut dropped_any = false;

    while let Some(line) = read_one_bounded_line(reader, max_line_bytes)? {
        match line {
            None => {
                total_lines += 1;
                oversized_lines += 1;
            }
            Some(bytes) => {
                if bytes.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                total_lines += 1;
                let text = String::from_utf8_lossy(&bytes).into_owned();
                if head_lines.len() < HEAD_CAPTURE_LINES {
                    head_lines.push(text.clone());
                }
                push_tail_line(&mut window, &mut window_bytes, &mut dropped_any, text, max_decoded_bytes);
            }
        }
    }

    if !dropped_any {
        head_lines.clear();
    }
    Ok(BoundedTranscriptLines {
        head_lines,
        lines: window.into_iter().collect(),
        total_lines,
        oversized_lines,
    })
}

fn push_tail_line(
    window: &mut VecDeque<String>,
    window_bytes: &mut usize,
    dropped_any: &mut bool,
    line: String,
    max_decoded_bytes: usize,
) {
    let add_len = line.len() + 1;
    window.push_back(line);
    *window_bytes += add_len;
    if max_decoded_bytes > 0 {
        while *window_bytes > max_decoded_bytes && window.len() > 1 {
            if let Some(old) = window.pop_front() {
                *window_bytes = window_bytes.saturating_sub(old.len() + 1);
                *dropped_any = true;
            }
        }
    }
}

/// Read one `\n`-delimited line without allocating beyond `max_bytes`.
/// Returns `Ok(None)` on EOF, `Ok(Some(None))` on oversized line, `Ok(Some(Some(bytes)))` otherwise.
fn read_one_bounded_line(
    reader: &mut impl BufRead,
    max_bytes: usize,
) -> std::io::Result<Option<Option<Vec<u8>>>> {
    let mut buf = Vec::new();
    let mut oversized = false;
    let mut saw_any = false;
    loop {
        let avail = reader.fill_buf()?;
        if avail.is_empty() {
            break;
        }
        saw_any = true;
        let (chunk, found_nl) = match avail.iter().position(|&b| b == b'\n') {
            Some(pos) => (&avail[..pos], true),
            None => (avail, false),
        };
        let consume_len = if found_nl { chunk.len() + 1 } else { chunk.len() };
        if !oversized {
            if buf.len().saturating_add(chunk.len()) > max_bytes {
                oversized = true;
                buf.clear();
            } else {
                buf.extend_from_slice(chunk);
            }
        }
        reader.consume(consume_len);
        if found_nl {
            break;
        }
    }
    if !saw_any {
        return Ok(None);
    }
    if oversized {
        Ok(Some(None))
    } else {
        Ok(Some(Some(buf)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::TempDir;

    fn compress_frame(text: &str) -> Vec<u8> {
        zstd::stream::encode_all(text.as_bytes(), 1).expect("zstd encode")
    }

    #[test]
    fn multi_frame_zstd_head_tail_and_truncated_recovery() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("session.v4.jsonl.zstd");
        let f1 = compress_frame("{\"type\":\"session\",\"id\":\"s1\",\"cwd\":\"/repo\"}\n");
        let f2 = compress_frame("{\"type\":\"user/message\",\"data\":{\"content\":\"hello\"}}\n");
        let f3 = compress_frame("{\"type\":\"session/title\",\"data\":{\"title\":\"Final Title\"}}\n");
        let mut combined = Vec::new();
        combined.extend_from_slice(&f1);
        combined.extend_from_slice(&f2);
        combined.extend_from_slice(&f3);
        std::fs::write(&path, &combined).unwrap();

        let frames = walk_zstd_frames(&combined, 0, 100);
        assert_eq!(frames.len(), 3);
        assert_eq!(frames.last().unwrap().end, combined.len());

        let head = read_head_text(&path, 64 * 1024, 64 * 1024).unwrap();
        assert!(head.whole);
        assert!(head.text.contains("\"id\":\"s1\""));
        assert!(head.text.contains("Final Title"));

        let tail = read_tail_text(&path, f3.len() + 10, 64 * 1024).unwrap();
        assert!(tail.contains("Final Title"));

        let full = read_bounded_jsonl_lines(&path, 1024 * 1024, 1024 * 1024).unwrap();
        assert_eq!(full.lines.len(), 3);

        // Append truncated 4th frame and verify fallback recovers all 3 valid frames.
        let mut broken = combined.clone();
        broken.extend_from_slice(&f3[..f3.len().min(8)]);
        let broken_path = tmp.path().join("broken.jsonl.zstd");
        let mut f = File::create(&broken_path).unwrap();
        f.write_all(&broken).unwrap();

        let recovered = read_bounded_jsonl_lines(&broken_path, 1024 * 1024, 1024 * 1024).unwrap();
        assert_eq!(recovered.lines.len(), 3);
        assert!(recovered.lines[2].contains("Final Title"));

        // Partial tail window ending with a truncated frame still resyncs and decodes f3.
        let truncated_tail_window = f3.len() + 12;
        let broken_tail = read_tail_text(&broken_path, truncated_tail_window, 64 * 1024).unwrap();
        assert!(
            broken_tail.contains("Final Title"),
            "expected truncated tail resync to recover f3, got: {broken_tail:?}"
        );
    }

    #[test]
    fn bounded_tail_retains_head_metadata_and_newest_lines() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("big.jsonl.zst");
        let mut text = String::from("{\"type\":\"session_meta\",\"payload\":{\"cwd\":\"/repo\"}}\n");
        for i in 0..80 {
            text.push_str(&format!("{{\"seq\":{i},\"body\":\"{}\"}}\n", "x".repeat(120)));
        }
        std::fs::write(&path, compress_frame(&text)).unwrap();

        let bounded = read_bounded_jsonl_lines(&path, 1200, 1024 * 1024).unwrap();
        assert!(!bounded.head_lines.is_empty());
        assert!(bounded.head_lines[0].contains("session_meta"));
        assert!(bounded.lines.last().unwrap().contains("\"seq\":79"));
        assert!(bounded.lines.len() < 80);
    }
}
