//! Token counts of a fixture session with hand-computed results.

mod common;
use std::path::Path;

use tachobar::transcript::{context_tokens_from_tail, session_tokens};

fn main_transcript() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/session/sess-1.jsonl")
}

#[test]
fn session_totals_and_cache_reuse() {
    let dir = common::tempdir();
    std::env::set_var("TACHOBAR_CACHE_DIR", dir.path());
    // Main: 8 + 682 + 231276 + 22241.
    let main = 254_207;
    // a: (10 + 200 + 5000 + 3000) + (5 + 100 + 8000 + 500)
    // b: (100 + 1000 + 150000 + 10000) + (1000 + 2000 + 250000 + 4000)
    // c: 1 + 1; d: 100 + 1000 + 20000 + 5000; workflow e: 3 + 20 + 400
    let agents = 16_815 + 418_100 + 2 + 26_100 + 423;
    let t = main_transcript();
    assert_eq!(session_tokens(&t, "sess-1-test"), main + agents);
    assert_eq!(session_tokens(&t, "sess-1-test"), main + agents);
}

#[test]
fn context_fallback_from_transcript_tail() {
    assert_eq!(
        context_tokens_from_tail(&main_transcript()),
        Some(8 + 231_276 + 22_241)
    );
}
