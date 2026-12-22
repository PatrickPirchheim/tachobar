//! Model prices from litellm's `model_prices_and_context_window.json`.
//!
//! Only first-party Anthropic `claude-*` entries are kept. Field names are
//! litellm's own, so the cache file and the bundled snapshot are plain subsets
//! of the upstream JSON.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use crate::paths;

pub const LITELLM_URL: &str =
    "https://raw.githubusercontent.com/BerriAI/litellm/main/model_prices_and_context_window.json";

/// Requests whose total input (fresh + cache reads + cache writes) exceeds this
/// are billed at the long-context rates, when a model has them and sets no
/// `long_context_threshold_tokens` of its own.
pub const LONG_CONTEXT_THRESHOLD: u64 = 200_000;

const SNAPSHOT: &str = include_str!("../data/pricing-snapshot.json");

/// Prices litellm may not list yet. Fills only fields litellm leaves empty.
const SUPPLEMENT: &str = include_str!("../data/pricing-supplement.json");

pub fn add_supplement(models: &mut BTreeMap<String, ModelPrice>) {
    let extra: BTreeMap<String, serde_json::Map<String, serde_json::Value>> =
        serde_json::from_str(SUPPLEMENT).expect("bundled pricing supplement is valid JSON");
    for (k, fields) in extra {
        let current = models.remove(&k).unwrap_or_default();
        let serde_json::Value::Object(mut merged) =
            serde_json::to_value(&current).expect("ModelPrice serializes")
        else {
            unreachable!("ModelPrice serializes to an object")
        };
        for (f, v) in fields {
            merged.entry(f).or_insert(v);
        }
        let price = serde_json::from_value(merged.into())
            .expect("bundled pricing supplement matches ModelPrice");
        models.insert(k, price);
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ModelPrice {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_cost_per_token: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_cost_per_token: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation_input_token_cost: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation_input_token_cost_above_1hr: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_input_token_cost: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation_input_token_cost_above_200k_tokens: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation_input_token_cost_above_1hr_above_200k_tokens: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_input_token_cost_above_200k_tokens: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_cost_per_token_above_200k_tokens: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_cost_per_token_above_200k_tokens: Option<f64>,
    /// Prompt size above which the `_above_200k_tokens` prices apply, for
    /// models whose long-prompt tier starts elsewhere (Haiku 5.5: 100k).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub long_context_threshold_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_input_tokens: Option<u64>,
}

/// USD per token.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq)]
pub struct TokenPrice {
    pub input_cost_per_token: f64,
    pub output_cost_per_token: f64,
}

impl ModelPrice {
    /// Price of a request, picking the long-prompt tier when the prompt is over
    /// the model's threshold and it has a long-prompt price. `None` if the base
    /// input/output prices are missing.
    pub fn price(&self, prompt_tokens: u64) -> Option<TokenPrice> {
        let base_in = self.input_cost_per_token?;
        let base_out = self.output_cost_per_token?;
        let threshold = self
            .long_context_threshold_tokens
            .unwrap_or(LONG_CONTEXT_THRESHOLD);
        let (input, output) = match self.input_cost_per_token_above_200k_tokens {
            Some(long_in) if prompt_tokens > threshold => (
                long_in,
                self.output_cost_per_token_above_200k_tokens
                    .unwrap_or(base_out),
            ),
            _ => (base_in, base_out),
        };
        Some(TokenPrice {
            input_cost_per_token: input,
            output_cost_per_token: output,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// Downloaded copy in the cache dir.
    Cache,
    /// Snapshot compiled into the binary.
    Bundled,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PriceFile {
    /// Unix seconds when the data was fetched from litellm.
    pub fetched_at: u64,
    pub models: BTreeMap<String, ModelPrice>,
    /// Fast mode prices by model id (not in litellm; from Anthropic's pricing page).
    #[serde(default)]
    pub fast_mode: BTreeMap<String, TokenPrice>,
}

#[derive(Debug, Clone)]
pub struct PriceTable {
    pub fetched_at: u64,
    pub source: Source,
    pub models: BTreeMap<String, ModelPrice>,
    pub fast_mode: BTreeMap<String, TokenPrice>,
}

pub fn cache_path() -> PathBuf {
    paths::cache_dir().join("pricing.json")
}

impl PriceTable {
    pub fn bundled() -> PriceTable {
        let mut file: PriceFile =
            serde_json::from_str(SNAPSHOT).expect("bundled pricing snapshot is valid JSON");
        add_supplement(&mut file.models);
        Self::from_file(file, Source::Bundled)
    }

    pub fn from_file(file: PriceFile, source: Source) -> PriceTable {
        PriceTable {
            fetched_at: file.fetched_at,
            source,
            models: file.models,
            fast_mode: file.fast_mode,
        }
    }

    /// Load the downloaded cache, falling back to the bundled snapshot when the
    /// cache is missing, corrupt, or older than the snapshot.
    pub fn load() -> PriceTable {
        let bundled = Self::bundled();
        match fs::read(cache_path())
            .ok()
            .and_then(|b| serde_json::from_slice::<PriceFile>(&b).ok())
        {
            Some(mut f) if !f.models.is_empty() && f.fetched_at >= bundled.fetched_at => {
                if f.fast_mode.is_empty() {
                    f.fast_mode = bundled.fast_mode;
                }
                Self::from_file(f, Source::Cache)
            }
            _ => bundled,
        }
    }

    /// Fast mode prices for a resolved table key (dated keys share the
    /// undated model's entry).
    fn fast_price(&self, key: &str) -> Option<TokenPrice> {
        self.fast_mode
            .get(key)
            .or_else(|| self.fast_mode.get(&normalize_model_id(key)))
            .copied()
    }

    /// Price of a request to the model under a resolved table key. Fast mode has
    /// one price across the whole context window.
    pub fn price(
        &self,
        key: &str,
        model: &ModelPrice,
        fast: bool,
        prompt_tokens: u64,
    ) -> Option<TokenPrice> {
        if fast {
            self.fast_price(key)
        } else {
            model.price(prompt_tokens)
        }
    }

    pub fn age_secs(&self, now: u64) -> u64 {
        now.saturating_sub(self.fetched_at)
    }

    /// Find the table entry for a model id: the exact id first, then the
    /// normalised id, then the longest `-`-segment prefix of it, as long as
    /// the leftover does not start with a version number. So
    /// `claude-opus-5-5-thinking` finds `claude-opus-5-5`, but an unknown
    /// `claude-opus-5-6` does not silently become `claude-opus-5`.
    pub fn lookup(&self, model_id: &str) -> Option<(&str, &ModelPrice)> {
        if let Some((k, v)) = self.models.get_key_value(model_id) {
            return Some((k, v));
        }
        let norm = normalize_model_id(model_id);
        let seg: Vec<&str> = norm.split('-').collect();
        // Keys have at least three segments (`claude-<family>-<version>`), so
        // a bare family name never matches.
        (3..=seg.len())
            .rev()
            .filter(|&n| n == seg.len() || !seg[n].starts_with(|c: char| c.is_ascii_digit()))
            .find_map(|n| self.models.get_key_value(&seg[..n].join("-")))
            .map(|(k, v)| (k.as_str(), v))
    }

    /// A Claude model without a price, which a newer download may have. Other
    /// models never get one, since only Claude entries are kept.
    pub fn misses_claude_price(&self, model_id: &str, fast: bool) -> bool {
        normalize_model_id(model_id).starts_with("claude-")
            && self
                .lookup(model_id)
                .and_then(|(key, p)| self.price(key, p, fast, 0))
                .is_none()
    }
}

/// Lower-case, strip provider prefixes (`anthropic/`, `us.anthropic.`,
/// `vertex_ai/`...), a trailing `[1m]`-style tag, Bedrock `-v1:0` and Vertex
/// `@20250101` suffixes, and a trailing `-YYYYMMDD` date.
pub fn normalize_model_id(id: &str) -> String {
    let mut s = id.trim().to_ascii_lowercase();
    if let Some(i) = s.find('[') {
        s.truncate(i);
    }
    if let Some(i) = s.find("claude-") {
        s.drain(..i);
    }
    if let Some(i) = s.find('@') {
        s.truncate(i);
    }
    if let Some(i) = s.find(':') {
        s.truncate(i);
    }
    if let Some(stripped) = strip_suffix_version(&s) {
        s = stripped;
    }
    if let Some(i) = s.rfind('-') {
        let tail = &s[i + 1..];
        if tail.len() == 8 && tail.chars().all(|c| c.is_ascii_digit()) {
            s.truncate(i);
        }
    }
    s.trim_end_matches('-').to_string()
}

/// Strip a Bedrock-style `-v1` / `-v2` suffix.
fn strip_suffix_version(s: &str) -> Option<String> {
    let i = s.rfind("-v")?;
    let tail = &s[i + 2..];
    (!tail.is_empty() && tail.chars().all(|c| c.is_ascii_digit())).then(|| s[..i].to_string())
}

/// Reduce litellm's full JSON to first-party Anthropic Claude entries.
pub fn extract_from_litellm(body: &str) -> Result<BTreeMap<String, ModelPrice>, String> {
    let value: serde_json::Value =
        serde_json::from_str(body).map_err(|e| format!("invalid litellm JSON: {e}"))?;
    let obj = value.as_object().ok_or("litellm JSON is not an object")?;
    let mut out = BTreeMap::new();
    for (key, entry) in obj {
        if !key.starts_with("claude-") {
            continue;
        }
        if entry.get("litellm_provider").and_then(|p| p.as_str()) != Some("anthropic") {
            continue;
        }
        if let Ok(price) = serde_json::from_value::<ModelPrice>(entry.clone()) {
            if price.input_cost_per_token.is_some() && price.output_cost_per_token.is_some() {
                out.insert(key.clone(), price);
            }
        }
    }
    if out.is_empty() {
        return Err("no Anthropic Claude models found in litellm JSON".into());
    }
    Ok(out)
}

/// Anthropic's pricing page in Markdown. Source of the fast mode prices,
/// which litellm does not carry.
pub const ANTHROPIC_PRICING_URL: &str =
    "https://platform.claude.com/docs/en/about-claude/pricing.md";

/// `$8 / MTok` -> USD per token.
fn parse_mtok(cell: &str) -> Option<f64> {
    let n = cell.trim().strip_prefix('$')?.split('/').next()?.trim();
    // The page writes either `$8 / MTok` or `$8 USD / MTok`; any other unit fails.
    let n = n.strip_suffix("USD").unwrap_or(n).trim().replace(',', "");
    let n: f64 = n.parse().ok()?;
    (n > 0.0 && n < 10_000.0).then_some(n / 1e6)
}

/// `Claude Opus 5.5` -> `claude-opus-5-5`.
fn model_id_from_name(name: &str) -> Option<String> {
    let id = name.trim().to_ascii_lowercase().replace(['.', ' '], "-");
    let valid = id.starts_with("claude-")
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    valid.then_some(id)
}

/// Parse the "Fast mode pricing" table. Strict: any row that does not parse
/// fails the whole page, so a layout change leaves the last good data in place
/// instead of half-reading it.
pub fn parse_anthropic_pricing(md: &str) -> Result<BTreeMap<String, TokenPrice>, String> {
    let section = md
        .split("### Fast mode pricing")
        .nth(1)
        .ok_or("no \"Fast mode pricing\" section")?;
    let section = section.split("\n#").next().unwrap_or(section);
    let mut fast_mode = BTreeMap::new();
    let rows = section
        .lines()
        .map(str::trim)
        .skip_while(|l| !l.starts_with('|'))
        .take_while(|l| l.starts_with('|'))
        .skip(2); // header + separator
    for row in rows {
        let cells: Vec<&str> = row.trim_matches('|').split('|').collect();
        let [names, input, output] = cells[..] else {
            return Err(format!("unexpected fast mode row: {row}"));
        };
        let price = TokenPrice {
            input_cost_per_token: parse_mtok(input).ok_or_else(|| format!("bad price: {row}"))?,
            output_cost_per_token: parse_mtok(output).ok_or_else(|| format!("bad price: {row}"))?,
        };
        for name in names.split('/') {
            let id = model_id_from_name(name).ok_or_else(|| format!("bad model: {row}"))?;
            fast_mode.insert(id, price);
        }
    }
    if fast_mode.is_empty() {
        return Err("fast mode table is empty".into());
    }
    Ok(fast_mode)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table() -> PriceTable {
        let mut models = BTreeMap::new();
        for k in [
            "claude-opus-5",
            "claude-opus-5-5",
            "claude-sonnet-5",
            "claude-haiku-4-5",
        ] {
            models.insert(
                k.to_string(),
                ModelPrice {
                    input_cost_per_token: Some(1e-6),
                    output_cost_per_token: Some(5e-6),
                    ..Default::default()
                },
            );
        }
        PriceTable::from_file(
            PriceFile {
                models,
                ..Default::default()
            },
            Source::Bundled,
        )
    }

    const PAGE: &str = "## Model pricing\n| x | y |\n\n### Fast mode pricing\n\nIntro text.\n\n\
        | Model                           | Input      | Output     |\n\
        | ------------------------------- | ---------- | ---------- |\n\
        | Claude Opus 5.5                 | $8 / MTok  | $40 / MTok |\n\
        | Claude Opus 5 / Claude Opus 4.8 | $10 / MTok | $50 / MTok |\n\n\
        Fast mode is not available on Claude Opus 4.7.\n\n### Batch processing\n\n\
        | Model | Batch input | Batch output |\n|--|--|--|\n| Claude Opus 5.5 | $2 / MTok | $10 / MTok |\n";

    #[test]
    fn parses_anthropic_pricing_page() {
        let m = parse_anthropic_pricing(PAGE).unwrap();
        assert_eq!(m.len(), 3);
        assert_eq!(m["claude-opus-5-5"].input_cost_per_token, 8e-6);
        assert_eq!(m["claude-opus-4-8"].output_cost_per_token, 50e-6);
        assert!(!m.contains_key("claude-opus-5-5-batch"));
    }

    #[test]
    fn parses_prices_with_usd_unit() {
        // $8 USD / MTok = 8 / 1,000,000 = 8e-6 per token; $50 USD / MTok = 50e-6.
        let page = PAGE.replace(" / MTok", " USD / MTok");
        let m = parse_anthropic_pricing(&page).unwrap();
        assert_eq!(m["claude-opus-5-5"].input_cost_per_token, 8e-6);
        assert_eq!(m["claude-opus-4-8"].output_cost_per_token, 50e-6);
        let eur = PAGE.replace("$8 / MTok", "$8 EUR / MTok");
        assert!(parse_anthropic_pricing(&eur).is_err());
    }

    #[test]
    fn rejects_changed_page_layout() {
        assert!(parse_anthropic_pricing("nothing here").is_err());
        let broken = PAGE.replace("$8 / MTok", "eight dollars");
        assert!(parse_anthropic_pricing(&broken).is_err());
    }

    #[test]
    fn dated_ids_share_the_fast_price() {
        let mut t = table();
        let fast = TokenPrice {
            input_cost_per_token: 8e-6,
            output_cost_per_token: 40e-6,
        };
        t.fast_mode.insert("claude-opus-5-5".into(), fast);
        let p = &t.models["claude-opus-5-5"];
        assert_eq!(t.price("claude-opus-5-5-20270101", p, true, 0), Some(fast));
        assert_eq!(t.price("claude-sonnet-5", p, true, 0), None);
    }

    #[test]
    fn normalizes_ids() {
        assert_eq!(
            normalize_model_id("claude-haiku-4-5-20251001"),
            "claude-haiku-4-5"
        );
        assert_eq!(normalize_model_id("claude-opus-5-5[1m]"), "claude-opus-5-5");
        assert_eq!(
            normalize_model_id("us.anthropic.claude-sonnet-5-20260101-v1:0"),
            "claude-sonnet-5"
        );
        assert_eq!(
            normalize_model_id("anthropic/claude-opus-5"),
            "claude-opus-5"
        );
        assert_eq!(
            normalize_model_id("vertex_ai/claude-opus-5@20260101"),
            "claude-opus-5"
        );
        assert_eq!(normalize_model_id("Claude-Opus-5-5"), "claude-opus-5-5");
        assert_eq!(normalize_model_id("<synthetic>"), "<synthetic>");
    }

    #[test]
    fn finds_models() {
        let t = table();
        let key = |id: &str| t.lookup(id).map(|(k, _)| k.to_string());
        assert_eq!(key("claude-opus-5-5"), Some("claude-opus-5-5".into()));
        assert_eq!(
            key("claude-haiku-4-5-20251001"),
            Some("claude-haiku-4-5".into())
        );
        assert_eq!(
            key("claude-opus-5-5-thinking"),
            Some("claude-opus-5-5".into())
        );
        // Unknown point release must not silently borrow another version's price.
        assert_eq!(key("claude-opus-5-6"), None);
        assert_eq!(key("claude-sonnet-6"), None);
        assert_eq!(key("gpt-5"), None);
        assert_eq!(key("<synthetic>"), None);
        assert_eq!(key(""), None);
    }

    #[test]
    fn long_context_tier_applies_above_200k() {
        let p = ModelPrice {
            input_cost_per_token: Some(3e-6),
            output_cost_per_token: Some(15e-6),
            input_cost_per_token_above_200k_tokens: Some(6e-6),
            output_cost_per_token_above_200k_tokens: Some(22.5e-6),
            ..Default::default()
        };
        let at = |n| {
            p.price(n)
                .map(|r| (r.input_cost_per_token, r.output_cost_per_token))
        };
        assert_eq!(at(200_000), Some((3e-6, 15e-6)));
        assert_eq!(at(200_001), Some((6e-6, 22.5e-6)));
    }

    #[test]
    fn downloaded_prices_keep_cache_prices_for_other_tools() {
        let prices = serde_json::json!({
            "input_cost_per_token": 4e-6,
            "output_cost_per_token": 20e-6,
            "cache_creation_input_token_cost": 5e-6,
            "cache_creation_input_token_cost_above_1hr": 8e-6,
            "cache_read_input_token_cost": 2e-7,
            "cache_creation_input_token_cost_above_200k_tokens": 10e-6,
            "cache_creation_input_token_cost_above_1hr_above_200k_tokens": 16e-6,
            "cache_read_input_token_cost_above_200k_tokens": 4e-7,
        });
        let mut entry = prices.clone();
        entry["litellm_provider"] = "anthropic".into();
        let body = serde_json::json!({ "claude-opus-5-5": entry }).to_string();
        let models = extract_from_litellm(&body).unwrap();
        assert_eq!(
            serde_json::to_value(&models["claude-opus-5-5"]).unwrap(),
            prices
        );
    }

    #[test]
    fn bundled_snapshot_parses() {
        let t = PriceTable::bundled();
        assert!(t.fetched_at > 0);
        assert!(!t.models.is_empty());
        assert!(t.models.keys().all(|k| k.starts_with("claude-")));
    }

    #[test]
    fn current_models_are_priced() {
        let t = PriceTable::bundled();
        let cases = [
            ("claude-sonnet-5-6", 2.0, 10.0),
            ("claude-sonnet-5-5", 2.0, 10.0),
            ("claude-sonnet-5", 2.0, 10.0),
            ("claude-opus-5-6", 4.0, 20.0),
            ("claude-opus-5-5", 4.0, 20.0),
            ("claude-fable-5-1", 10.0, 50.0),
            ("claude-haiku-5-5", 0.1, 0.5),
            ("claude-haiku-4-5", 1.0, 5.0),
            ("claude-haiku-4-5-20251001", 1.0, 5.0),
        ];
        for (id, i, o) in cases {
            let (_, p) = t.lookup(id).unwrap_or_else(|| panic!("{id} is unpriced"));
            let r = p.price(0).unwrap();
            let close = |a: f64, b: f64| (a * 1e6 - b).abs() < 1e-9;
            assert!(
                close(r.input_cost_per_token, i) && close(r.output_cost_per_token, o),
                "{id}"
            );
        }
    }

    #[test]
    fn supplement_never_overrides_litellm() {
        let mut m = BTreeMap::new();
        let own = ModelPrice {
            input_cost_per_token: Some(9.0),
            output_cost_per_token: Some(9.0),
            ..Default::default()
        };
        m.insert("claude-sonnet-5-5".to_string(), own.clone());
        add_supplement(&mut m);
        let p = &m["claude-sonnet-5-5"];
        assert_eq!(p.input_cost_per_token, Some(9.0));
        assert_eq!(p.output_cost_per_token, Some(9.0));
        assert_eq!(p.max_input_tokens, Some(1_000_000));
    }

    #[test]
    fn haiku_5_5_long_prompt_tier_starts_above_100k() {
        let mut m = BTreeMap::new();
        m.insert(
            "claude-haiku-5-5".to_string(),
            ModelPrice {
                input_cost_per_token: Some(1e-7),
                output_cost_per_token: Some(5e-7),
                ..Default::default()
            },
        );
        add_supplement(&mut m);
        let p = &m["claude-haiku-5-5"];
        let at = |n| {
            p.price(n)
                .map(|r| (r.input_cost_per_token, r.output_cost_per_token))
        };
        assert_eq!(at(100_000), Some((1e-7, 5e-7)));
        assert_eq!(at(100_001), Some((5e-7, 2.5e-6)));
    }
}
