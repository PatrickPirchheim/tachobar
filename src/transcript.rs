//! Claude Code transcript (`*.jsonl`) parsing.
//!
//! Each assistant API response is written as one line per content block
//! (thinking, text, tool_use...), and every one of those lines repeats the
//! same `message.id`, `requestId` and `usage`. Summing lines naively counts a
//! response two or three times, so consecutive lines of one response count once.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::paths;

#[derive(Deserialize)]
struct Line {
    #[serde(rename = "requestId")]
    request_id: Option<String>,
    uuid: Option<String>,
    #[serde(rename = "isSidechain", default)]
    is_sidechain: bool,
    message: Option<Message>,
}

#[derive(Deserialize)]
struct Message {
    id: Option<String>,
    usage: Option<Usage>,
}

#[derive(Deserialize)]
struct Usage {
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
    #[serde(default)]
    cache_creation_input_tokens: u64,
    #[serde(default)]
    cache_read_input_tokens: u64,
}

impl Usage {
    fn prompt_tokens(&self) -> u64 {
        self.input_tokens + self.cache_creation_input_tokens + self.cache_read_input_tokens
    }

    fn total_tokens(&self) -> u64 {
        self.prompt_tokens() + self.output_tokens
    }
}

struct Entry {
    key: Option<String>,
    usage: Usage,
    sidechain: bool,
}

/// Usage of one transcript line. `None` without tokens, as in the zero-usage
/// `<synthetic>` lines of errors and Code Mode's inner tool calls.
fn parse_line(line: &str) -> Option<Entry> {
    // Cheap pre-filter: most lines (tool results, attachments) have no usage.
    if !line.contains("\"usage\"") {
        return None;
    }
    let l: Line = serde_json::from_str(line).ok()?;
    let msg = l.message?;
    let usage = msg.usage.filter(|u| u.total_tokens() > 0)?;
    let key = match (&msg.id, &l.request_id) {
        (Some(m), Some(r)) => Some(format!("{m}:{r}")),
        (Some(m), None) => Some(m.clone()),
        (None, Some(r)) => Some(r.clone()),
        (None, None) => l.uuid.clone(),
    };
    Some(Entry {
        key,
        usage,
        sidechain: l.is_sidechain,
    })
}

/// `<dir>/<session-id>.jsonl` -> `<dir>/<session-id>/subagents`.
pub fn subagents_dir(transcript: &Path) -> Option<PathBuf> {
    let stem = transcript.file_stem()?;
    Some(transcript.parent()?.join(stem).join("subagents"))
}

/// Collect every `agent-*.jsonl` under `dir`. Dynamic workflows keep theirs in
/// `workflows/<run-id>/`.
fn agent_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for ent in entries.flatten() {
        let name = ent.file_name().to_string_lossy().into_owned();
        if ent.file_type().is_ok_and(|t| t.is_dir()) {
            agent_files(&ent.path(), out);
        } else if name.starts_with("agent-") && name.ends_with(".jsonl") {
            out.push(ent.path());
        }
    }
}

/// Incremental scan state of one transcript (for burn-rate tokens).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
struct Scan {
    offset: u64,
    tokens: u64,
    last_key: Option<String>,
}

fn session_cache_path(session_id: &str) -> PathBuf {
    paths::sessions_dir().join(format!("{}.json", paths::sanitize(session_id)))
}

/// Tokens of the main conversation and all its agents, for the burn rate. The
/// per-session cache keeps each file's scan state, so only appended bytes are
/// read.
pub fn session_tokens(transcript: &Path, session_id: &str) -> u64 {
    let cache_path = session_cache_path(session_id);
    let before: BTreeMap<String, Scan> = fs::read(&cache_path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();

    let mut files = vec![transcript.to_path_buf()];
    if let Some(dir) = subagents_dir(transcript) {
        agent_files(&dir, &mut files);
    }
    let mut scans = BTreeMap::new();
    for path in files {
        let key = path.to_string_lossy().into_owned();
        let mut scan = before.get(&key).cloned().unwrap_or_default();
        scan_file(&path, &mut scan);
        scans.insert(key, scan);
    }

    if scans != before {
        if let Ok(bytes) = serde_json::to_vec(&scans) {
            let _ = paths::write_atomic(&cache_path, &bytes);
        }
    }
    scans.values().map(|s| s.tokens).sum()
}

/// Read only the bytes appended since the last scan.
fn scan_file(path: &Path, state: &mut Scan) {
    let Ok(len) = fs::metadata(path).map(|m| m.len()) else {
        return;
    };
    if len < state.offset {
        *state = Scan::default(); // truncated or replaced
    }
    if len == state.offset {
        return;
    }
    let Ok(mut f) = File::open(path) else { return };
    if f.seek(SeekFrom::Start(state.offset)).is_err() {
        return;
    }
    let mut buf = Vec::with_capacity((len - state.offset) as usize);
    if f.take(len - state.offset).read_to_end(&mut buf).is_err() {
        return;
    }
    // Only consume complete lines; a partially written last line is re-read next time.
    let Some(end) = buf.iter().rposition(|b| *b == b'\n') else {
        return;
    };
    let text = String::from_utf8_lossy(&buf[..=end]);
    for line in text.lines() {
        let Some(entry) = parse_line(line) else {
            continue;
        };
        if entry.key.is_some() && entry.key == state.last_key {
            continue;
        }
        state.tokens += entry.usage.total_tokens();
        state.last_key = entry.key;
    }
    state.offset += end as u64 + 1;
}

/// Context tokens from the newest main-chain usage line, reading only the
/// tail of the transcript. Fallback for Claude Code versions whose stdin has
/// no `context_window` block.
pub fn context_tokens_from_tail(path: &Path) -> Option<u64> {
    const TAIL: u64 = 256 * 1024;
    let mut f = File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let start = len.saturating_sub(TAIL);
    f.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    text.lines()
        .rev()
        .filter_map(parse_line)
        .find(|e| !e.sidechain)
        .map(|e| e.usage.prompt_tokens())
}

#[cfg(test)]
mod tests {
    use super::*;

    const DUP: &str = r#"{"type":"assistant","requestId":"r1","message":{"id":"m1","model":"claude-opus-5-5","usage":{"input_tokens":2,"output_tokens":10,"cache_read_input_tokens":100,"cache_creation_input_tokens":50,"cache_creation":{"ephemeral_5m_input_tokens":0,"ephemeral_1h_input_tokens":50}}}}
{"type":"assistant","requestId":"r1","message":{"id":"m1","model":"claude-opus-5-5","usage":{"input_tokens":2,"output_tokens":10,"cache_read_input_tokens":100,"cache_creation_input_tokens":50,"cache_creation":{"ephemeral_5m_input_tokens":0,"ephemeral_1h_input_tokens":50}}}}
{"type":"user","message":{"role":"user","content":"hi"}}
{"type":"assistant","requestId":"r2","message":{"id":"m2","model":"claude-opus-5-5","usage":{"input_tokens":1,"output_tokens":5,"cache_creation_input_tokens":7}}}
"#;

    #[test]
    fn scan_is_incremental_and_deduped() {
        let dir = crate::testutil::tempdir();
        let p = dir.path().join("s.jsonl");
        let (first, rest) = DUP.split_at(DUP.find('\n').unwrap() + 1);
        fs::write(&p, first).unwrap();
        let mut st = Scan::default();
        scan_file(&p, &mut st);
        assert_eq!(st.tokens, 162);
        fs::write(&p, DUP).unwrap();
        let _ = rest;
        scan_file(&p, &mut st);
        assert_eq!(st.tokens, 162 + 13);
        assert_eq!(st.offset, DUP.len() as u64);
    }

    #[test]
    fn scan_counts_code_mode_response_once() {
        let dir = crate::testutil::tempdir();
        let p = dir.path().join("s.jsonl");
        let block = DUP.lines().next().unwrap();
        let inner = r#"{"type":"assistant","isVirtual":true,"message":{"id":"v1","model":"<synthetic>","usage":{"input_tokens":0,"output_tokens":0}}}"#;
        fs::write(&p, format!("{block}\n{inner}\n{block}\n")).unwrap();
        let mut st = Scan::default();
        scan_file(&p, &mut st);
        assert_eq!(st.tokens, 162);
    }

    #[test]
    fn partial_last_line_is_not_consumed() {
        let dir = crate::testutil::tempdir();
        let p = dir.path().join("s.jsonl");
        let first_len = DUP.find('\n').unwrap() + 1;
        fs::write(&p, &DUP[..first_len + 20]).unwrap();
        let mut st = Scan::default();
        scan_file(&p, &mut st);
        assert_eq!(st.offset, first_len as u64);
    }

    #[test]
    fn context_from_tail_skips_sidechain() {
        let dir = crate::testutil::tempdir();
        let p = dir.path().join("s.jsonl");
        let side = r#"{"isSidechain":true,"requestId":"r9","message":{"id":"m9","model":"claude-haiku-4-5","usage":{"input_tokens":1,"output_tokens":1}}}"#;
        fs::write(&p, format!("{DUP}{side}\n")).unwrap();
        assert_eq!(context_tokens_from_tail(&p), Some(8));
    }
}
