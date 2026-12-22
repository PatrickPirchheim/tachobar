//! End-to-end: run the binary the way Claude Code does.

mod common;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

struct Sandbox {
    dir: common::TempDir,
}

impl Sandbox {
    /// Pinned pricing (as a fresh download) and a fixed EUR rate.
    fn new(config: &str) -> Sandbox {
        let dir = common::tempdir();
        let cache = dir.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let mut pricing: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(fixtures().join("pricing.json")).unwrap(),
        )
        .unwrap();
        pricing["fetched_at"] = now.into();
        std::fs::write(cache.join("pricing.json"), pricing.to_string()).unwrap();
        std::fs::write(
            cache.join("fx.json"),
            format!(
                r#"{{"fetched_at":{now},"date":"2026-01-01","rates":{{"EUR":0.5,"GBP":0.25}}}}"#
            ),
        )
        .unwrap();
        std::fs::write(dir.path().join("config.toml"), config).unwrap();
        Sandbox { dir }
    }

    fn attempt_marker(&self) -> PathBuf {
        self.dir.path().join("cache/refresh-attempt")
    }

    fn last_attempt(&self) -> Option<std::time::SystemTime> {
        std::fs::metadata(self.attempt_marker())
            .and_then(|m| m.modified())
            .ok()
    }

    fn command(&self) -> Command {
        self.configure(Command::new(env!("CARGO_BIN_EXE_tachobar")))
    }

    fn configure(&self, mut cmd: Command) -> Command {
        cmd.env("TACHOBAR_CACHE_DIR", self.dir.path().join("cache"))
            .env("TACHOBAR_STATE_DIR", self.dir.path().join("state"))
            .env("TACHOBAR_CONFIG", self.dir.path().join("config.toml"))
            .env("CLAUDE_CONFIG_DIR", self.dir.path().join("claude"))
            .env("TACHOBAR_NO_REFRESH", "1")
            .env("NO_COLOR", "1")
            .env("COLUMNS", "200")
            .env_remove("CLAUDE_EFFORT_LEVEL")
            .env_remove("CLAUDE_CODE_EFFORT_LEVEL")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        cmd
    }

    fn run(&self, stdin: &str, extra_env: &[(&str, &str)]) -> String {
        let mut cmd = self.command();
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        Self::output(cmd, stdin)
    }

    fn output(mut cmd: Command, stdin: &str) -> String {
        let mut child = cmd.spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap()
    }
}

fn stdin(model: &str, cost: f64) -> String {
    serde_json::json!({
        "session_id": "e2e-session",
        "transcript_path": fixtures().join("session/sess-1.jsonl"),
        "workspace": { "current_dir": "/work/myproject" },
        "model": { "id": model, "display_name": "Opus 5.5" },
        "cost": { "total_cost_usd": cost },
        "context_window": {
            "context_window_size": 1000000,
            "current_usage": { "input_tokens": 2000, "cache_creation_input_tokens": 10000, "cache_read_input_tokens": 130000 }
        },
        "effort": { "level": "high" }
    })
    .to_string()
}

#[test]
fn renders_full_line_in_eur_without_adding_subagents() {
    let sb = Sandbox::new("currency = \"EUR\"\n");
    let out = sb.run(&stdin("claude-opus-5-5", 1.5), &[]);
    assert_eq!(
        out,
        "myproject Opus 5.5 high €2/€10/M 142k/1M ctx (14%) €0.75\n"
    );
    assert!(!out.contains('\r'));
}

#[test]
fn cost_is_claude_codes_total_with_subagents_present() {
    let dir = fixtures().join("subagent-cost");
    assert!(dir.join("sub-cost-1/subagents/agent-a.jsonl").is_file());
    let mut v: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("stdin.json")).unwrap()).unwrap();
    v["transcript_path"] = dir.join("sub-cost-1.jsonl").to_string_lossy().into();
    let sb = Sandbox::new("segments = [\"cost\"]\n");
    let out = sb.run(&v.to_string(), &[]);
    assert_eq!(out, "$0.01 [unpriced model claude-haiku-5-5]\n");
}

#[test]
fn colors_unless_no_color() {
    let sb = Sandbox::new("");
    let mut cmd_out = sb.run(&stdin("claude-opus-5-5", 1.0), &[("NO_COLOR", "")]);
    assert!(cmd_out.contains("\x1b[38;5;"));
    cmd_out = sb.run(&stdin("claude-opus-5-5", 1.0), &[]);
    assert!(!cmd_out.contains('\x1b'));
}

#[test]
fn unknown_model_is_flagged() {
    let sb = Sandbox::new("segments = [\"model\", \"price\"]\n");
    let out = sb.run(&stdin("claude-opus-9-9", 1.0), &[]);
    assert_eq!(out, "Opus 5.5 ?/?/M [unpriced model claude-opus-9-9]\n");
}

/// Accepts connections but never answers, so a refresh hangs until its timeout.
struct SilentProxy(std::net::TcpListener);

impl SilentProxy {
    fn new() -> SilentProxy {
        SilentProxy(std::net::TcpListener::bind("127.0.0.1:0").unwrap())
    }

    /// Render with refreshes on; fails if the render waits for the refresh.
    fn render(&self, mut cmd: Command, stdin: &str) {
        let url = format!("http://{}", self.0.local_addr().unwrap());
        cmd.env_remove("TACHOBAR_NO_REFRESH")
            .env_remove("NO_PROXY")
            .env_remove("no_proxy")
            .env("https_proxy", &url)
            .env("HTTPS_PROXY", &url);
        let start = std::time::Instant::now();
        Sandbox::output(cmd, stdin);
        let took = start.elapsed();
        assert!(
            took.as_secs() < 10,
            "render waited for the refresh: {took:?}"
        );
    }
}

#[test]
fn missing_claude_price_starts_a_refresh_at_most_hourly() {
    let sb = Sandbox::new("");
    let proxy = SilentProxy::new();
    let render = |model: &str| proxy.render(sb.command(), &stdin(model, 1.0));
    render("claude-opus-5-5");
    assert_eq!(sb.last_attempt(), None, "fresh prices, priced model");
    render("acme-x");
    assert_eq!(sb.last_attempt(), None, "not a Claude model");

    render("claude-opus-9-9");
    let first = sb.last_attempt();
    assert!(first.is_some(), "fresh prices, unpriced Claude model");
    proxy.0.accept().expect("the refresh goes online");
    render("claude-opus-9-9");
    assert_eq!(sb.last_attempt(), first, "retried within the hour");

    let two_hours_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
    std::fs::File::options()
        .write(true)
        .open(sb.attempt_marker())
        .unwrap()
        .set_modified(two_hours_ago)
        .unwrap();
    render("claude-opus-9-9");
    assert!(sb.last_attempt() > first, "not retried after an hour");
}

#[test]
fn missing_fast_mode_price_starts_a_refresh() {
    let sb = Sandbox::new("");
    let path = sb.dir.path().join("cache/pricing.json");
    let mut prices: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    prices["fast_mode"] = serde_json::json!({
        "claude-opus-5": { "input_cost_per_token": 1e-5, "output_cost_per_token": 5e-5 }
    });
    std::fs::write(&path, prices.to_string()).unwrap();
    let proxy = SilentProxy::new();
    let mut input: serde_json::Value =
        serde_json::from_str(&stdin("claude-opus-5-5", 1.0)).unwrap();
    proxy.render(sb.command(), &input.to_string());
    assert_eq!(sb.last_attempt(), None, "standard price is known");
    input["fast_mode"] = true.into();
    proxy.render(sb.command(), &input.to_string());
    assert!(sb.last_attempt().is_some(), "fast mode price is missing");
}

/// Windows PowerShell hands its children extra inheritable copies of its pipes.
#[cfg(windows)]
#[test]
fn refresh_does_not_hold_the_output_of_windows_powershell() {
    let sb = Sandbox::new("");
    let mut cmd = Command::new("powershell.exe");
    cmd.args(["-NoProfile", "-Command"])
        .arg(format!("& '{}'", env!("CARGO_BIN_EXE_tachobar")));
    let proxy = SilentProxy::new();
    proxy.render(sb.configure(cmd), &stdin("claude-opus-9-9", 1.0));
    proxy.0.accept().expect("the refresh goes online");
}

#[test]
fn wraps_to_columns() {
    let sb = Sandbox::new("");
    let out = sb.run(&stdin("claude-opus-5-5", 1.0), &[("COLUMNS", "30")]);
    assert!(out.lines().count() > 1);
    assert!(out.lines().all(|l| l.chars().count() <= 30), "{out:?}");
}

#[test]
fn survives_garbage_and_empty_input() {
    let sb = Sandbox::new("");
    assert!(sb
        .run("{not json", &[])
        .starts_with("tachobar: invalid status line JSON"));
    assert_eq!(sb.run("", &[]), "?/?/M\n");
}

#[test]
fn broken_config_still_renders() {
    let sb = Sandbox::new("currency = 12\n");
    let out = sb.run(&stdin("claude-opus-5-5", 1.0), &[]);
    assert!(out.contains("$4/$20/M"), "{out}");
    assert!(out.contains("[config.toml:"), "{out}");
}

#[test]
fn stale_bundled_prices_are_flagged() {
    let sb = Sandbox::new("segments = [\"price\"]\n[thresholds]\nstale_days = 0\n");
    std::fs::remove_file(sb.dir.path().join("cache/pricing.json")).unwrap();
    let out = sb.run(&stdin("claude-opus-5-5", 1.0), &[]);
    assert!(out.contains("[bundled prices"), "{out}");
}

#[test]
fn effort_falls_back_to_env() {
    let sb = Sandbox::new("segments = [\"effort\"]\n");
    let mut v: serde_json::Value = serde_json::from_str(&stdin("claude-opus-5-5", 1.0)).unwrap();
    v.as_object_mut().unwrap().remove("effort");
    assert_eq!(
        sb.run(&v.to_string(), &[("CLAUDE_CODE_EFFORT_LEVEL", "low")]),
        "low\n"
    );
}

#[test]
fn init_prints_snippet() {
    let out = Command::new(env!("CARGO_BIN_EXE_tachobar"))
        .arg("--init")
        .output()
        .unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("\"statusLine\""));
    assert!(text.contains("\"type\": \"command\""));
}

#[test]
fn raw_model_id_shows_family_and_version() {
    let sb = Sandbox::new(
        "[thresholds]
stale_days = 100000
",
    );
    std::fs::remove_file(sb.dir.path().join("cache/pricing.json")).unwrap();
    let run = |id: &str| {
        let input = serde_json::json!({
            "workspace": { "current_dir": "/work/project" },
            "model": { "id": id, "display_name": id },
            "cost": { "total_cost_usd": 1.5 },
            "context_window": { "context_window_size": 1000000, "current_usage": { "input_tokens": 2000 } },
            "effort": { "level": "high" }
        })
        .to_string();
        sb.run(&input, &[])
    };
    let out = run("claude-sonnet-5-5");
    assert_eq!(
        out,
        "project Sonnet 5.5 high $2/$10/M 2k/1M ctx (0%) $1.50\n"
    );
    assert!(!out.contains("...") && !out.contains('\u{2026}'));
    assert!(run("claude-sonnet-5").starts_with("project Sonnet 5 "));
    assert!(run("claude-fable-5-2").starts_with("project Fable 5.2 "));
    assert!(run("claude-haiku-4-5-20251001").starts_with("project Haiku 4.5 "));
    assert!(run("claude-opus-5-5-fast").starts_with("project claude-opus-5-5-fast "));
    assert!(run("acme-x").starts_with("project acme-x "));
}

#[test]
fn price_follows_prompt_size_and_fast_mode() {
    let sb = Sandbox::new("segments = [\"price\"]\n[thresholds]\nstale_days = 100000\n");
    std::fs::remove_file(sb.dir.path().join("cache/pricing.json")).unwrap();
    let price = |model: &str, input_tokens: u64, fast: bool| {
        let input = serde_json::json!({
            "model": { "id": model },
            "fast_mode": fast,
            "context_window": { "current_usage": { "input_tokens": input_tokens } }
        });
        sb.run(&input.to_string(), &[])
    };
    // Haiku 5.5 bills prompts over 100k tokens at 5x: $0.1 -> $0.5, $0.5 -> $2.5.
    assert_eq!(price("claude-haiku-5-5", 100_000, false), "$0.1/$0.5/M\n");
    assert_eq!(price("claude-haiku-5-5", 100_001, false), "$0.5/$2.5/M\n");
    // Opus 5.5 fast mode is 2x: $4 -> $8, $20 -> $40.
    assert_eq!(price("claude-opus-5-5", 2_000, false), "$4/$20/M\n");
    assert_eq!(price("claude-opus-5-5", 2_000, true), "$8/$40/M\n");
}

#[test]
fn never_hides_values_behind_ellipsis() {
    let sb = Sandbox::new("");
    let long_dir = format!("/work/{}", "d".repeat(150));
    let long_model = format!("acme-{}", "x".repeat(150));
    let input = serde_json::json!({
        "session_id": "e2e-session",
        "transcript_path": fixtures().join("session/sess-1.jsonl"),
        "workspace": { "current_dir": long_dir },
        "model": { "id": long_model, "display_name": long_model },
        "cost": { "total_cost_usd": 1.0 },
        "context_window": { "context_window_size": 1000000, "current_usage": { "input_tokens": 2000 } },
        "effort": { "level": "high" }
    })
    .to_string();
    for cols in ["10", "30", "80", "300"] {
        let out = sb.run(&input, &[("COLUMNS", cols)]);
        assert!(
            !out.contains("...") && !out.contains('\u{2026}'),
            "{cols}: {out:?}"
        );
        assert!(out.contains(&"d".repeat(150)), "{cols}: {out:?}");
        assert!(out.contains(&"x".repeat(150)), "{cols}: {out:?}");
    }
}
