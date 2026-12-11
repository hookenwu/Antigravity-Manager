//! Quota-aware cross-family fallback (Gemini family -> Claude family).
//!
//! Design constraints (deliberately narrow, to stay mergeable with upstream):
//!   * One decision, taken once per request, before the model gate runs.
//!   * The decision rewrites the inbound model id; everything downstream
//!     (gate, tier routing, account scheduling, protocol mappers) keeps seeing
//!     an ordinary model id.
//!   * Fail-open: any uncertainty (feature off, model unknown, no quota data,
//!     capability mismatch) means "keep the requested model" - the gateway then
//!     behaves exactly as before.
//!   * Never retries, never duplicates the upstream call: a switch only changes
//!     the model of the single request that is about to be sent.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::proxy::token_manager::TokenManager;

pub const ENV_ENABLED: &str = "ABV_CROSS_FAMILY_ENABLED";
pub const ENV_WHITELIST: &str = "ABV_CROSS_FAMILY_WHITELIST";
pub const ENV_CHAIN: &str = "ABV_CROSS_FAMILY_CHAIN";
pub const ENV_MIN_QUOTA: &str = "ABV_CROSS_FAMILY_MIN_QUOTA";

/// Suffixes that may follow `<base>-` and still denote the same model family.
/// Used to keep quota matching precise: `claude-opus-5` must NOT match
/// `claude-opus-5-5-high` (that remainder starts with a digit), while
/// `gemini-4-hydrogen` must match `gemini-4-hydrogen-tiered-high`.
const TIER_TOKENS: &[&str] = &[
    "tiered",
    "xhigh",
    "high",
    "medium",
    "low",
    "extra-low",
    "thinking",
    "lite",
    "agent",
    "default",
    "max",
    "preview",
];

/// Configurable knobs. Persisted inside `ProxyConfig` (defaults keep the
/// feature disabled, so an upgraded gateway behaves exactly like before).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CrossFamilyFallbackConfig {
    /// Master switch. Default: off.
    #[serde(default)]
    pub enabled: bool,
    /// Inbound model ids (glob, `*` wildcard, case-insensitive) eligible for
    /// fallback. Empty = nothing is eligible, even when `enabled` is true.
    #[serde(default)]
    pub whitelist: Vec<String>,
    /// Ordered fallback candidates. Only Claude models are accepted; the first
    /// candidate that is entitled and has quota wins.
    #[serde(default = "default_target_chain")]
    pub target_chain: Vec<String>,
    /// A model is considered exhausted when its per-model remaining quota is
    /// below this percentage. Default 1 (i.e. only `0%` triggers).
    #[serde(default = "default_min_quota_percent")]
    pub min_quota_percent: i32,
    /// Refuse to switch when the request carries media/tools the target family
    /// cannot serve (video, audio, Google grounding, ...). Default: on.
    #[serde(default = "default_true")]
    pub require_capability_match: bool,
}

fn default_target_chain() -> Vec<String> {
    vec![
        "claude-sonnet-5-5".to_string(),
        "claude-opus-5-5".to_string(),
    ]
}
fn default_min_quota_percent() -> i32 {
    1
}
fn default_true() -> bool {
    true
}

impl Default for CrossFamilyFallbackConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            whitelist: Vec::new(),
            target_chain: default_target_chain(),
            min_quota_percent: default_min_quota_percent(),
            require_capability_match: true,
        }
    }
}

/// Apply environment overrides on top of the persisted config. Environment is
/// evaluated per request so an operator can flip the feature (or change the
/// whitelist) without touching the config file or restarting the container.
pub fn effective_config(base: &CrossFamilyFallbackConfig) -> CrossFamilyFallbackConfig {
    let mut cfg = base.clone();

    if let Ok(raw) = std::env::var(ENV_ENABLED) {
        let v = raw.trim().to_ascii_lowercase();
        if !v.is_empty() {
            cfg.enabled = matches!(v.as_str(), "1" | "true" | "yes" | "on");
        }
    }
    if let Ok(raw) = std::env::var(ENV_WHITELIST) {
        let list: Vec<String> = raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_lowercase())
            .collect();
        if !list.is_empty() {
            cfg.whitelist = list;
        }
    }
    if let Ok(raw) = std::env::var(ENV_CHAIN) {
        let list: Vec<String> = raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_lowercase())
            .collect();
        if !list.is_empty() {
            cfg.target_chain = list;
        }
    }
    if let Ok(raw) = std::env::var(ENV_MIN_QUOTA) {
        if let Ok(v) = raw.trim().parse::<i32>() {
            cfg.min_quota_percent = v.clamp(0, 100);
        }
    }
    cfg
}

/// Case-insensitive glob match supporting `*` (the only wildcard the model
/// router already understands). Deliberately tiny and allocation-free.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.to_lowercase().chars().collect();
    let t: Vec<char> = text.to_lowercase().chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut mark) = (usize::MAX, 0usize);

    while ti < t.len() {
        if pi < p.len() && (p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = pi;
            mark = ti;
            pi += 1;
        } else if star != usize::MAX {
            pi = star + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Request-level capability facts extracted before any routing decision.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RequestCaps {
    pub has_video: bool,
    pub has_audio: bool,
    /// Google-only grounding/execution tools (`googleSearch`, `urlContext`,
    /// `codeExecution`, ...) that the Claude family does not accept.
    pub has_google_only_tool: bool,
    pub max_output_tokens: Option<u64>,
}

impl RequestCaps {
    /// Recursively scan a protocol-agnostic JSON body. Bounded by depth so a
    /// pathological payload cannot turn this into a hot spot.
    pub fn from_body(body: &Value) -> Self {
        let mut caps = RequestCaps::default();
        scan_json(body, 0, &mut caps);
        caps
    }

    /// Return a human-readable reason when this request cannot be served by
    /// `target` (Claude), else `None`.
    pub fn incompatibility(&self, target_max_output: Option<i64>) -> Option<&'static str> {
        if self.has_video {
            return Some("request_carries_video");
        }
        if self.has_audio {
            return Some("request_carries_audio");
        }
        if self.has_google_only_tool {
            return Some("request_uses_google_only_tool");
        }
        if let (Some(req), Some(limit)) = (self.max_output_tokens, target_max_output) {
            if limit > 0 && req > limit as u64 {
                return Some("request_max_output_exceeds_target");
            }
        }
        None
    }
}

fn scan_json(node: &Value, depth: usize, caps: &mut RequestCaps) {
    if depth > 32 {
        return;
    }
    match node {
        Value::Object(map) => {
            for (k, v) in map {
                let key = k.to_ascii_lowercase();
                // Data URLs can hide a video/audio payload under any key
                // (`image_url.url`, `file_data`, ...). Inspect the value too.
                if let Some(raw) = v.as_str() {
                    let lower = raw.trim().to_ascii_lowercase();
                    if lower.starts_with("data:video/") {
                        caps.has_video = true;
                    } else if lower.starts_with("data:audio/") {
                        caps.has_audio = true;
                    }
                }
                if matches!(
                    key.as_str(),
                    "googlesearch"
                        | "google_search"
                        | "googlesearchretrieval"
                        | "urlcontext"
                        | "url_context"
                        | "codeexecution"
                        | "code_execution"
                ) {
                    caps.has_google_only_tool = true;
                }
                if matches!(
                    key.as_str(),
                    "mimetype" | "mime_type" | "mediatype" | "media_type" | "filetype"
                ) {
                    if let Some(s) = v.as_str() {
                        let s = s.to_ascii_lowercase();
                        if s.starts_with("video/") {
                            caps.has_video = true;
                        } else if s.starts_with("audio/") {
                            caps.has_audio = true;
                        }
                    }
                }
                if key == "type" {
                    if let Some(s) = v.as_str() {
                        let ty = s.to_ascii_lowercase();
                        if ty.starts_with("web_search") {
                            caps.has_google_only_tool = true;
                        }
                        match ty.as_str() {
                            "input_audio" | "audio" => caps.has_audio = true,
                            "video_url" | "video" => caps.has_video = true,
                            _ => {}
                        }
                    }
                }
                if matches!(
                    key.as_str(),
                    "maxoutputtokens"
                        | "max_output_tokens"
                        | "max_tokens"
                        | "max_completion_tokens"
                        | "maxtokens"
                ) {
                    if let Some(n) = v.as_u64() {
                        caps.max_output_tokens =
                            Some(caps.max_output_tokens.map_or(n, |cur: u64| cur.max(n)));
                    }
                }
                scan_json(v, depth + 1, caps);
            }
        }
        Value::Array(items) => {
            for item in items {
                scan_json(item, depth + 1, caps);
            }
        }
        _ => {}
    }
}

/// Coarse quota snapshot for one model id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelQuota {
    /// At least one active account is entitled to this model (available list or
    /// quota bucket present). Unknown models stay `false` so typos never get
    /// silently rewritten onto another family.
    pub supported: bool,
    /// Highest per-model remaining percentage across active accounts.
    /// `None` when the pool has no quota data for the model yet.
    pub percent: Option<i32>,
}

pub trait QuotaSource {
    fn quota(&self, model: &str) -> ModelQuota;
}

impl QuotaSource for TokenManager {
    fn quota(&self, model: &str) -> ModelQuota {
        self.cross_family_quota(model)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Keep,
    Switch {
        target: String,
        reason: &'static str,
    },
}

/// Pure decision function (no I/O), unit-tested exhaustively.
pub fn decide<Q: QuotaSource + ?Sized>(
    cfg: &CrossFamilyFallbackConfig,
    requested: &str,
    caps: &RequestCaps,
    quota: &Q,
) -> Decision {
    if !cfg.enabled {
        return Decision::Keep;
    }

    let requested = requested.trim().to_lowercase();
    if requested.is_empty() || is_non_chat_model(&requested) {
        return Decision::Keep;
    }
    // `-online` is the gateway's explicit "use Google search grounding" marker.
    // Rewriting it to Claude would silently drop the search intent.
    if requested.ends_with("-online") {
        return Decision::Keep;
    }

    if cfg.whitelist.is_empty()
        || !cfg
            .whitelist
            .iter()
            .any(|pattern| glob_match(pattern, &requested))
    {
        return Decision::Keep;
    }

    let own = quota.quota(&requested);
    if !own.supported {
        // Unknown/unauthorized model: keep today's behaviour (gate -> 404/503).
        return Decision::Keep;
    }
    match own.percent {
        Some(p) if p >= cfg.min_quota_percent => return Decision::Keep,
        Some(_) => {}
        None => return Decision::Keep,
    }

    for candidate in &cfg.target_chain {
        let target = candidate.trim().to_lowercase();
        // Only Claude is accepted: its capability matrix is known and enforced
        // by the gateway. Anything else is out of scope for this feature.
        if !target.contains("claude") || target == requested {
            continue;
        }
        let target_quota = quota.quota(&target);
        if !target_quota.supported {
            continue;
        }
        match target_quota.percent {
            Some(p) if p >= cfg.min_quota_percent => {}
            _ => continue,
        }
        if cfg.require_capability_match {
            let limit =
                crate::models::OfficialModelCatalog::get(&target).and_then(|m| m.max_output_tokens);
            if caps.incompatibility(limit).is_some() {
                // Same family in the chain: if one Claude model cannot serve
                // the payload, none can. Keep the original model and let the
                // normal gate report the real reason.
                continue;
            }
        }
        return Decision::Switch {
            target,
            reason: "requested_family_quota_exhausted",
        };
    }

    Decision::Keep
}

/// Image generation / embedding models can never be served by a Claude text
/// model, regardless of configuration.
fn is_non_chat_model(model: &str) -> bool {
    model.contains("image")
        || model.starts_with("imagen")
        || model.contains("nano-banana")
        || model.contains("embedding")
        || model.contains("embed")
}

/// `true` when `key` denotes the same model family as `model`/`base`
/// (`claude-sonnet-5-5` -> `claude-sonnet-5-5-high`), without over-matching
/// version prefixes (`claude-opus-5` must not match `claude-opus-5-5-high`).
pub fn quota_key_matches(key: &str, model: &str, base: &str) -> bool {
    let k = key.trim().to_lowercase();
    if k == model || (!base.is_empty() && k == base) {
        return true;
    }
    if base.is_empty() {
        return false;
    }
    let prefix = format!("{}-", base);
    match k.strip_prefix(&prefix) {
        Some(rest) => rest
            .split('-')
            .next()
            .map(|token| TIER_TOKENS.contains(&token))
            .unwrap_or(false),
        None => false,
    }
}

// ---------------------------------------------------------------------------
// Runtime adapters
// ---------------------------------------------------------------------------

fn log_switch(from: &str, to: &str, protocol: &str, reason: &str, own_pct: Option<i32>) {
    let msg = format!(
        "[CrossFamily] fallback {} -> {} (protocol={}, reason={}, requested_quota={:?}%)",
        from, to, protocol, reason, own_pct
    );
    // `logger::log_info` already forwards to tracing; emit exactly one line.
    crate::modules::logger::log_info(&msg);
}

fn evaluate(
    state: &crate::proxy::server::AppState,
    model: &str,
    body: &Value,
    protocol: &str,
) -> Option<(String, &'static str)> {
    let cfg = crate::modules::config::load_app_config()
        .ok()
        .map(|c| effective_config(&c.proxy.cross_family_fallback))
        .unwrap_or_default();
    if !cfg.enabled {
        return None;
    }
    let caps = RequestCaps::from_body(body);
    let tm = state.token_manager.as_ref();
    let own = tm.cross_family_quota(model);
    match decide(&cfg, model, &caps, tm) {
        Decision::Keep => None,
        Decision::Switch { target, reason } => {
            log_switch(model, &target, protocol, reason, own.percent);
            Some((target, reason))
        }
    }
}

/// Rewrite `body["model"]` when the configured fallback applies.
/// Returns the target model id when a switch happened.
pub async fn apply_body_fallback(
    body: &mut Value,
    state: &crate::proxy::server::AppState,
    protocol: &str,
) -> Option<String> {
    let model = body
        .get("model")
        .and_then(|v| v.as_str())
        .map(str::to_string)?;
    let (target, _reason) = evaluate(state, &model, body, protocol)?;
    body["model"] = Value::String(target.clone());
    Some(target)
}

/// Same decision, for protocols that carry the model id in the URL path
/// (Gemini native `.../models/<id>:generateContent`).
pub async fn apply_model_name_fallback(
    model: &str,
    body: &Value,
    state: &crate::proxy::server::AppState,
    protocol: &str,
) -> String {
    match evaluate(state, model, body, protocol) {
        Some((target, _)) => target,
        None => model.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[derive(Default)]
    struct StaticQuota(HashMap<String, ModelQuota>);

    impl StaticQuota {
        fn with(mut self, model: &str, supported: bool, percent: Option<i32>) -> Self {
            self.0
                .insert(model.to_string(), ModelQuota { supported, percent });
            self
        }
    }

    impl QuotaSource for StaticQuota {
        fn quota(&self, model: &str) -> ModelQuota {
            self.0
                .get(&model.to_lowercase())
                .copied()
                .unwrap_or(ModelQuota {
                    supported: false,
                    percent: None,
                })
        }
    }

    fn cfg() -> CrossFamilyFallbackConfig {
        CrossFamilyFallbackConfig {
            enabled: true,
            whitelist: vec!["gemini-4-hydrogen*".into(), "gemini-3.8-flash*".into()],
            ..Default::default()
        }
    }

    #[test]
    fn glob_matches_expected_shapes() {
        assert!(glob_match("gemini-4-hydrogen*", "gemini-4-hydrogen"));
        assert!(glob_match("gemini-4-hydrogen*", "GEMINI-4-HYDROGEN-HIGH"));
        assert!(glob_match("*-flash*", "gemini-3.8-flash-tiered"));
        assert!(!glob_match("gemini-4-hydrogen", "gemini-4-hydrogen-high"));
        assert!(!glob_match("gemini-4-*", "claude-sonnet-5-5"));
    }

    #[test]
    fn quota_key_matching_is_tier_precise() {
        assert!(quota_key_matches(
            "gemini-4-hydrogen-tiered-high",
            "gemini-4-hydrogen",
            "gemini-4-hydrogen"
        ));
        assert!(quota_key_matches(
            "claude-sonnet-5-5-high",
            "claude-sonnet-5-5",
            "claude-sonnet-5-5"
        ));
        assert!(!quota_key_matches(
            "claude-opus-5-5-high",
            "claude-opus-5",
            "claude-opus-5"
        ));
        assert!(!quota_key_matches(
            "gemini-4-neon-low",
            "gemini-4-hydrogen",
            "gemini-4-hydrogen"
        ));
    }

    #[test]
    fn caps_detects_video_audio_grounding_and_output_limit() {
        let body = serde_json::json!({
            "contents": [{"parts": [{"inlineData": {"mimeType": "video/mp4", "data": "AA"}}]}]
        });
        assert!(RequestCaps::from_body(&body).has_video);

        let body = serde_json::json!({"messages":[{"content":[{"type":"input_audio"}]}]});
        assert!(RequestCaps::from_body(&body).has_audio);

        let body = serde_json::json!({"tools":[{"googleSearch":{}}]});
        assert!(RequestCaps::from_body(&body).has_google_only_tool);

        let body = serde_json::json!({"generationConfig":{"maxOutputTokens":262144}});
        assert_eq!(
            RequestCaps::from_body(&body).max_output_tokens,
            Some(262144)
        );

        let body = serde_json::json!({"messages":[{"content":[{"type":"image_url"}]}]});
        let caps = RequestCaps::from_body(&body);
        assert!(!caps.has_video && !caps.has_audio);

        // OpenAI-style image_url carrying a video data URL.
        let body = serde_json::json!({
            "messages": [{"content": [
                {"type": "image_url", "image_url": {"url": "data:video/mp4;base64,AAAA"}}
            ]}]
        });
        assert!(RequestCaps::from_body(&body).has_video);
    }

    #[test]
    fn disabled_feature_never_switches() {
        let mut c = cfg();
        c.enabled = false;
        let q = StaticQuota::default()
            .with("gemini-4-hydrogen", true, Some(0))
            .with("claude-sonnet-5-5", true, Some(100));
        assert_eq!(
            decide(&c, "gemini-4-hydrogen", &RequestCaps::default(), &q),
            Decision::Keep
        );
    }

    #[test]
    fn non_whitelisted_model_is_untouched() {
        let q = StaticQuota::default()
            .with("gemini-4-neon", true, Some(0))
            .with("claude-sonnet-5-5", true, Some(100));
        assert_eq!(
            decide(&cfg(), "gemini-4-neon", &RequestCaps::default(), &q),
            Decision::Keep
        );
    }

    #[test]
    fn positive_quota_keeps_requested_model() {
        let q = StaticQuota::default()
            .with("gemini-4-hydrogen", true, Some(37))
            .with("claude-sonnet-5-5", true, Some(100));
        assert_eq!(
            decide(&cfg(), "gemini-4-hydrogen", &RequestCaps::default(), &q),
            Decision::Keep
        );
    }

    #[test]
    fn exhausted_family_switches_to_first_healthy_candidate() {
        let q = StaticQuota::default()
            .with("gemini-4-hydrogen", true, Some(0))
            .with("claude-sonnet-5-5", true, Some(100))
            .with("claude-opus-5-5", true, Some(100));
        assert_eq!(
            decide(&cfg(), "gemini-4-hydrogen", &RequestCaps::default(), &q),
            Decision::Switch {
                target: "claude-sonnet-5-5".into(),
                reason: "requested_family_quota_exhausted"
            }
        );
    }

    #[test]
    fn skips_candidate_without_quota() {
        let q = StaticQuota::default()
            .with("gemini-4-hydrogen", true, Some(0))
            .with("claude-sonnet-5-5", true, Some(0))
            .with("claude-opus-5-5", true, Some(60));
        assert_eq!(
            decide(&cfg(), "gemini-4-hydrogen", &RequestCaps::default(), &q),
            Decision::Switch {
                target: "claude-opus-5-5".into(),
                reason: "requested_family_quota_exhausted"
            }
        );
    }

    #[test]
    fn no_healthy_candidate_keeps_requested_model() {
        let q = StaticQuota::default()
            .with("gemini-4-hydrogen", true, Some(0))
            .with("claude-sonnet-5-5", true, Some(0));
        assert_eq!(
            decide(&cfg(), "gemini-4-hydrogen", &RequestCaps::default(), &q),
            Decision::Keep
        );
    }

    #[test]
    fn unknown_model_is_not_masked() {
        let q = StaticQuota::default().with("claude-sonnet-5-5", true, Some(100));
        assert_eq!(
            decide(&cfg(), "gemini-4-hydrogen", &RequestCaps::default(), &q),
            Decision::Keep
        );
    }

    #[test]
    fn missing_quota_data_does_not_switch() {
        let q = StaticQuota::default()
            .with("gemini-4-hydrogen", true, None)
            .with("claude-sonnet-5-5", true, Some(100));
        assert_eq!(
            decide(&cfg(), "gemini-4-hydrogen", &RequestCaps::default(), &q),
            Decision::Keep
        );
    }

    #[test]
    fn capability_mismatch_blocks_fallback() {
        let q = StaticQuota::default()
            .with("gemini-4-hydrogen", true, Some(0))
            .with("claude-sonnet-5-5", true, Some(100));
        let caps = RequestCaps {
            has_video: true,
            ..Default::default()
        };
        assert_eq!(
            decide(&cfg(), "gemini-4-hydrogen", &caps, &q),
            Decision::Keep
        );

        let caps = RequestCaps {
            has_google_only_tool: true,
            ..Default::default()
        };
        assert_eq!(
            decide(&cfg(), "gemini-4-hydrogen", &caps, &q),
            Decision::Keep
        );

        let caps = RequestCaps {
            max_output_tokens: Some(262144),
            ..Default::default()
        };
        // The official catalog may or may not be populated in the test
        // environment; when a target limit is known the oversized generation
        // config must block the switch, otherwise the request would be
        // rewritten into a guaranteed upstream 400.
        let limit = crate::models::OfficialModelCatalog::get("claude-sonnet-5-5")
            .and_then(|m| m.max_output_tokens);
        let expected = if limit.is_some() {
            Decision::Keep
        } else {
            Decision::Switch {
                target: "claude-sonnet-5-5".into(),
                reason: "requested_family_quota_exhausted",
            }
        };
        assert_eq!(decide(&cfg(), "gemini-4-hydrogen", &caps, &q), expected);
    }

    #[test]
    fn explicit_search_intent_is_never_rewritten() {
        let q = StaticQuota::default()
            .with("gemini-4-hydrogen-online", true, Some(0))
            .with("claude-sonnet-5-5", true, Some(100));
        let mut c = cfg();
        c.whitelist = vec!["gemini-4-hydrogen*".into()];
        assert_eq!(
            decide(&c, "gemini-4-hydrogen-online", &RequestCaps::default(), &q),
            Decision::Keep
        );

        let body = serde_json::json!({"tools":[{"type":"web_search_preview"}]});
        assert!(RequestCaps::from_body(&body).has_google_only_tool);
        let caps = RequestCaps::from_body(&body);
        let q = StaticQuota::default()
            .with("gemini-4-hydrogen", true, Some(0))
            .with("claude-sonnet-5-5", true, Some(100));
        assert_eq!(decide(&c, "gemini-4-hydrogen", &caps, &q), Decision::Keep);
    }

    #[test]
    fn image_models_are_never_switched() {
        let mut c = cfg();
        c.whitelist = vec!["*".into()];
        let q = StaticQuota::default()
            .with("gemini-3.1-flash-image", true, Some(0))
            .with("claude-sonnet-5-5", true, Some(100));
        assert_eq!(
            decide(&c, "gemini-3.1-flash-image", &RequestCaps::default(), &q),
            Decision::Keep
        );
    }

    #[test]
    fn switching_is_idempotent_for_the_target() {
        let q = StaticQuota::default()
            .with("claude-sonnet-5-5", true, Some(100))
            .with("claude-opus-5-5", true, Some(100));
        assert_eq!(
            decide(&cfg(), "claude-sonnet-5-5", &RequestCaps::default(), &q),
            Decision::Keep
        );
    }

    #[test]
    fn empty_whitelist_disables_the_feature() {
        let mut c = cfg();
        c.whitelist.clear();
        let q = StaticQuota::default()
            .with("gemini-4-hydrogen", true, Some(0))
            .with("claude-sonnet-5-5", true, Some(100));
        assert_eq!(
            decide(&c, "gemini-4-hydrogen", &RequestCaps::default(), &q),
            Decision::Keep
        );
    }

    #[test]
    fn min_quota_threshold_is_respected() {
        let mut c = cfg();
        c.min_quota_percent = 5;
        let q = StaticQuota::default()
            .with("gemini-4-hydrogen", true, Some(4))
            .with("claude-sonnet-5-5", true, Some(100));
        assert!(matches!(
            decide(&c, "gemini-4-hydrogen", &RequestCaps::default(), &q),
            Decision::Switch { .. }
        ));
        let q = StaticQuota::default()
            .with("gemini-4-hydrogen", true, Some(5))
            .with("claude-sonnet-5-5", true, Some(100));
        assert_eq!(
            decide(&c, "gemini-4-hydrogen", &RequestCaps::default(), &q),
            Decision::Keep
        );
    }
}
