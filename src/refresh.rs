//! Daily download of pricing and FX data.
//!
//! Rendering never waits on the network: when data is older than a day or has no
//! price for the Claude model in use, the renderer starts
//! `tachobar refresh --quiet` as a detached background process and renders with
//! what it has. At most one attempt per hour is made, so an offline machine does
//! not spawn a process on every render.

use std::collections::BTreeMap;
#[cfg(windows)]
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use crate::currency::{self, FxFile};
use crate::http;
use crate::paths;
use crate::pricing::{self, PriceFile, PriceTable, TokenPrice};

const MAX_AGE_SECS: u64 = 24 * 3600;
const RETRY_SECS: u64 = 3600;

fn attempt_marker() -> PathBuf {
    paths::cache_dir().join("refresh-attempt")
}

/// litellm prices plus the fast mode prices from Anthropic's pricing page. If the
/// page cannot be read or fails validation, the prices already in use
/// (last download or bundled snapshot) are kept and the second value says why.
pub fn fetch_pricing() -> Result<(PriceFile, Option<String>), String> {
    let body = http::get(pricing::LITELLM_URL)?;
    let mut models = pricing::extract_from_litellm(&body)?;
    pricing::add_supplement(&mut models);
    let current = PriceTable::load();
    let mut file = PriceFile {
        fetched_at: paths::now_secs(),
        models,
        fast_mode: current.fast_mode,
    };
    let page = http::get(pricing::ANTHROPIC_PRICING_URL)
        .and_then(|md| pricing::parse_anthropic_pricing(&md))
        .and_then(|m| validate_fast_mode(&file, m));
    let warning = match page {
        Ok(m) => {
            file.fast_mode = m;
            None
        }
        Err(e) => Some(format!("kept previous fast mode prices: {e}")),
    };
    Ok((file, warning))
}

/// A fast mode price must belong to a model litellm knows and cost at least
/// the standard price, but not absurdly more.
fn validate_fast_mode(
    file: &PriceFile,
    m: BTreeMap<String, TokenPrice>,
) -> Result<BTreeMap<String, TokenPrice>, String> {
    for (id, f) in &m {
        let Some(base) = file.models.get(id) else {
            continue; // not in litellm yet: kept, used once litellm has the model
        };
        let (Some(bi), Some(bo)) = (base.input_cost_per_token, base.output_cost_per_token) else {
            continue;
        };
        let ri = f.input_cost_per_token / bi;
        let ro = f.output_cost_per_token / bo;
        if !(1.0..=10.0).contains(&ri) || !(1.0..=10.0).contains(&ro) {
            return Err(format!(
                "implausible fast mode price for {id} ({ri:.2}x / {ro:.2}x)"
            ));
        }
    }
    Ok(m)
}

pub fn fetch_fx() -> Result<FxFile, String> {
    let body = http::get(currency::FRANKFURTER_URL)?;
    currency::parse_frankfurter(&body, paths::now_secs())
}

/// Download both data sets into the cache. Returns one line per source.
pub fn run(need_fx: bool) -> Vec<Result<String, String>> {
    let mut out = Vec::new();
    out.push(fetch_pricing().and_then(|(f, warning)| {
        let msg = format!(
            "pricing: {} Claude models from litellm, fast mode prices for {} models",
            f.models.len(),
            f.fast_mode.len()
        );
        write_json(&pricing::cache_path(), &f)?;
        Ok(match warning {
            Some(w) => format!("{msg} ({w})"),
            None => msg,
        })
    }));
    if need_fx {
        out.push(fetch_fx().and_then(|f| {
            let msg = format!("fx: {} currencies, ECB rates of {}", f.rates.len(), f.date);
            write_json(&currency::cache_path(), &f)?;
            Ok(msg)
        }));
    }
    out
}

/// Write fresh snapshots for the bundled data (maintainers, before a release).
pub fn write_snapshots(dir: &Path) -> Result<(), String> {
    let (p, warning) = fetch_pricing()?;
    if let Some(w) = warning {
        return Err(w);
    }
    let fx = fetch_fx()?;
    write_json_pretty(&dir.join("pricing-snapshot.json"), &p)?;
    write_json_pretty(&dir.join("fx-snapshot.json"), &fx)?;
    Ok(())
}

fn write_json<T: serde::Serialize>(path: &Path, v: &T) -> Result<(), String> {
    let bytes = serde_json::to_vec(v).map_err(|e| e.to_string())?;
    paths::write_atomic(path, &bytes).map_err(|e| format!("{}: {e}", path.display()))
}

fn write_json_pretty<T: serde::Serialize>(path: &Path, v: &T) -> Result<(), String> {
    let mut bytes = serde_json::to_vec_pretty(v).map_err(|e| e.to_string())?;
    bytes.push(b'\n');
    paths::write_atomic(path, &bytes).map_err(|e| format!("{}: {e}", path.display()))
}

/// Should the renderer kick off a background refresh?
pub fn due(
    missing_price: bool,
    pricing_age: u64,
    pricing_from_cache: bool,
    fx_age: Option<u64>,
    now: u64,
) -> bool {
    let stale = missing_price
        || !pricing_from_cache
        || pricing_age > MAX_AGE_SECS
        || fx_age.is_some_and(|a| a > MAX_AGE_SECS);
    if !stale {
        return false;
    }
    let last_attempt = fs::metadata(attempt_marker())
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs());
    now.saturating_sub(last_attempt) > RETRY_SECS
}

/// Start `tachobar refresh --quiet` detached from this process.
pub fn spawn_background(need_fx: bool) {
    if paths::write_atomic(&attempt_marker(), b"").is_err() {
        return; // can't rate-limit attempts, so don't try at all
    }
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let mut args = vec!["refresh", "--quiet"];
    if !need_fx {
        args.push("--no-fx");
    }
    spawn_detached(&exe, &args);
}

#[cfg(unix)]
fn spawn_detached(exe: &Path, args: &[&str]) {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    let _ = Command::new(exe)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn();
}

/// `std::process::Command` lets a Windows child inherit every inheritable
/// handle. A refresh holding the status line's pipes would make Claude Code wait
/// for the download before it sees the end of the output, so nothing is inherited.
#[cfg(windows)]
fn spawn_detached(exe: &Path, args: &[&str]) {
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::null;
    use windows_sys::Win32::Foundation::{CloseHandle, FALSE};
    use windows_sys::Win32::System::Threading::{
        CreateProcessW, DETACHED_PROCESS, PROCESS_INFORMATION, STARTUPINFOW,
    };
    let wide = |s: &OsStr| s.encode_wide().chain([0]).collect::<Vec<u16>>();
    let application = wide(exe.as_os_str());
    let mut command_line = wide(OsStr::new(&format!("tachobar {}", args.join(" "))));
    // SAFETY: both strings are NUL-terminated and outlive the call, all-zero is a
    // valid value for both structs, and the returned handles are closed once.
    unsafe {
        let mut startup: STARTUPINFOW = std::mem::zeroed();
        startup.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
        let mut process: PROCESS_INFORMATION = std::mem::zeroed();
        let started = CreateProcessW(
            application.as_ptr(),
            command_line.as_mut_ptr(),
            null(),
            null(),
            FALSE,
            DETACHED_PROCESS,
            null(),
            null(),
            &startup,
            &mut process,
        );
        if started != FALSE {
            CloseHandle(process.hThread);
            CloseHandle(process.hProcess);
        }
    }
}
