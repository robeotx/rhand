//! Accounting over rhand's own run store. Missing native counters stay missing.
use crate::store::RunState;
use chrono::{DateTime, NaiveDate, Utc};
use rhand_config::Price;
use rhand_core::{Billing, RhandError, Usage};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::str::FromStr;

pub const USAGE_SCHEMA: &str = "rhand.usage/v1";

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum CostSource {
    Native,
    ListPriceEstimate,
    #[default]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Cost {
    pub usd: Option<f64>,
    pub source: CostSource,
    pub basis: String,
}

impl Default for Cost {
    fn default() -> Self {
        Self::unknown("no cost evidence")
    }
}

impl Cost {
    pub fn unknown(basis: impl Into<String>) -> Self {
        Self {
            usd: None,
            source: CostSource::Unknown,
            basis: basis.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Caller {
    pub harness: String,
    pub session_id: String,
    pub source: String,
}

impl Caller {
    pub(crate) fn same_session(&self, other: &Self) -> bool {
        self.harness == other.harness && self.session_id == other.session_id
    }
}

/// Only session/thread IDs, captured from the launcher before native env scrubbing.
pub fn detect_caller(env: &BTreeMap<String, String>) -> Option<Caller> {
    for (key, harness) in [
        ("CLAUDE_CODE_SESSION_ID", "claude"),
        ("CODEX_SESSION_ID", "codex"),
        ("CODEX_THREAD_ID", "codex"),
        ("MUSE_SESSION_ID", "muse"),
        ("MUSE_THREAD_ID", "muse"),
    ] {
        if let Some(id) = env.get(key).filter(|id| !id.trim().is_empty()) {
            return Some(Caller {
                harness: harness.into(),
                session_id: id.clone(),
                source: key.into(),
            });
        }
    }
    None
}

pub fn current_caller() -> Option<Caller> {
    let keys = [
        "CLAUDE_CODE_SESSION_ID",
        "CODEX_SESSION_ID",
        "CODEX_THREAD_ID",
        "MUSE_SESSION_ID",
        "MUSE_THREAD_ID",
    ];
    detect_caller(
        &keys
            .into_iter()
            .filter_map(|key| std::env::var(key).ok().map(|value| (key.into(), value)))
            .collect(),
    )
}

pub fn cost_for(
    usage: &Usage,
    harness: &str,
    model: Option<&str>,
    billing: Billing,
    prices: &BTreeMap<String, Price>,
) -> Cost {
    let billing_basis = match billing {
        Billing::Subscription | Billing::CodingPlan => "list-price equivalent, not billed",
        Billing::Payg | Billing::ApiCredits => "token cost estimate, not a billing receipt",
        Billing::Unknown => "billing unknown; not a billing receipt",
    };
    if let Some(usd) = usage.cost_usd {
        return if usd.is_finite() && usd >= 0.0 {
            Cost {
                usd: Some(usd),
                source: CostSource::Native,
                basis: format!(
                    "harness reported {}; {billing_basis}",
                    usage.cost_source.as_deref().unwrap_or("cost_usd")
                ),
            }
        } else {
            Cost::unknown("native cost was negative or nonfinite")
        };
    }
    let Some((model, price)) =
        model.and_then(|model| prices.get(model).map(|price| (model, price)))
    else {
        return Cost::unknown("no dated price for the exact model ID");
    };
    if harness == "muse" && usage.cache_read_tokens.is_some_and(|n| n > 0) {
        return Cost::unknown("Muse input/cache overlap is undocumented; no double counting");
    }
    if usage.input_tokens.is_none() || usage.output_tokens.is_none() {
        return Cost::unknown("input or output counter unreported");
    }
    let prompt = [
        usage.input_tokens,
        usage.cache_read_tokens,
        usage.cache_write_tokens,
    ]
    .into_iter()
    .flatten()
    .try_fold(0u64, |sum, n| sum.checked_add(n));
    if prompt.is_none()
        || price
            .max_prompt_tokens
            .is_some_and(|limit| prompt.unwrap_or(u64::MAX) > limit)
    {
        return Cost::unknown(format!("{model}: aggregate prompt exceeds base-rate ceiling; per-request tier unknown (table {})", price.date));
    }
    let mut usd = 0.0;
    for (tokens, rate) in [
        (usage.input_tokens, Some(price.input)),
        (usage.output_tokens, Some(price.output)),
        (usage.cache_read_tokens, price.cache_read),
        (usage.cache_write_tokens, price.cache_write),
    ] {
        if let Some(tokens) = tokens.filter(|n| *n > 0) {
            let Some(rate) = rate else {
                return Cost::unknown(format!(
                    "{model}: reported token class has no published rate (table {})",
                    price.date
                ));
            };
            usd += tokens as f64 * rate / 1_000_000.0;
        }
    }
    if !usd.is_finite() {
        return Cost::unknown("estimated cost overflow");
    }
    Cost {
        usd: Some(usd), source: CostSource::ListPriceEstimate,
        basis: format!("table {} {model} {}; {}; reported classes only, unreported classes excluded; reasoning not added to output; {billing_basis}", price.date, price.source_url, price.basis),
    }
}

fn overflow() -> RhandError {
    RhandError::Other("usage ledger total overflow; narrow --since or grouping".into())
}

fn add(target: &mut Option<u64>, value: Option<u64>) -> Result<(), RhandError> {
    if let Some(value) = value {
        *target = Some(
            target
                .unwrap_or(0)
                .checked_add(value)
                .ok_or_else(overflow)?,
        );
    }
    Ok(())
}

/// Usage snapshots replace prior observations; deltas sum only observed fields.
pub fn observe(target: &mut Usage, usage: &Usage, delta: bool) -> Result<(), RhandError> {
    if !delta {
        let previous = target.clone();
        *target = usage.clone();
        retain_observed(target, &previous);
        return Ok(());
    }
    let first = target == &Usage::default();
    add(&mut target.input_tokens, usage.input_tokens)?;
    add(&mut target.output_tokens, usage.output_tokens)?;
    add(&mut target.cache_read_tokens, usage.cache_read_tokens)?;
    add(&mut target.cache_write_tokens, usage.cache_write_tokens)?;
    add(&mut target.reasoning_tokens, usage.reasoning_tokens)?;
    target.cost_usd = match (target.cost_usd, usage.cost_usd) {
        (None, Some(now)) if first => Some(now),
        (Some(before), Some(now)) => Some(before + now),
        _ => None,
    };
    if target.cost_usd.is_some_and(|cost| !cost.is_finite()) {
        return Err(overflow());
    }
    target.cost_source = target.cost_usd.and(usage.cost_source.clone());
    Ok(())
}

/// Preserve observed token counters if an interrupted adapter omits them at finish.
pub(crate) fn retain_observed(usage: &mut Usage, observed: &Usage) {
    usage.input_tokens = usage.input_tokens.or(observed.input_tokens);
    usage.output_tokens = usage.output_tokens.or(observed.output_tokens);
    usage.cache_read_tokens = usage.cache_read_tokens.or(observed.cache_read_tokens);
    usage.cache_write_tokens = usage.cache_write_tokens.or(observed.cache_write_tokens);
    usage.reasoning_tokens = usage.reasoning_tokens.or(observed.reasoning_tokens);
}

pub fn parse_since(value: &str) -> Result<DateTime<Utc>, String> {
    if let Ok(date) = DateTime::parse_from_rfc3339(value) {
        return Ok(date.with_timezone(&Utc));
    }
    if let Ok(date) = NaiveDate::parse_from_str(value, "%Y-%m-%d") {
        return Ok(date.and_hms_opt(0, 0, 0).expect("midnight").and_utc());
    }
    let parsed = value
        .strip_suffix(['s', 'm', 'h', 'd', 'w'])
        .and_then(|digits| {
            let n: i64 = digits.parse().ok()?;
            if n <= 0 || !digits.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let scale = match value.as_bytes().last()? {
                b's' => 1,
                b'm' => 60,
                b'h' => 3600,
                b'd' => 86400,
                b'w' => 604800,
                _ => return None,
            };
            let seconds = n.checked_mul(scale)?;
            Utc::now().checked_sub_signed(chrono::TimeDelta::try_seconds(seconds)?)
        });
    parsed.ok_or_else(|| format!("invalid --since '{value}': use RFC3339 (with timezone), YYYY-MM-DD (UTC), or a positive duration such as 24h"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GroupBy {
    Harness,
    Model,
    Session,
    Tag(String),
    Caller,
}

impl GroupBy {
    pub fn name(&self) -> String {
        match self {
            Self::Harness => "harness".into(),
            Self::Model => "model".into(),
            Self::Session => "session".into(),
            Self::Caller => "caller".into(),
            Self::Tag(key) => format!("tag:{key}"),
        }
    }
    fn key(&self, state: &RunState) -> String {
        match self {
            Self::Harness => state.harness.clone(),
            Self::Model => state.model.clone().unwrap_or_else(|| "unknown".into()),
            Self::Session => state
                .native_session_id
                .as_ref()
                .map(|id| format!("{}:{id}", state.harness))
                .unwrap_or_else(|| format!("unreported:{}", state.run_id)),
            Self::Caller => state
                .caller
                .as_ref()
                .map(|c| format!("{}:{}", c.harness, c.session_id))
                .unwrap_or_else(|| format!("unreported:{}", state.run_id)),
            Self::Tag(key) => state
                .tags
                .get(key)
                .cloned()
                .unwrap_or_else(|| "unreported".into()),
        }
    }
}

impl FromStr for GroupBy {
    type Err = String;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "harness" => Ok(Self::Harness),
            "model" => Ok(Self::Model),
            "session" => Ok(Self::Session),
            "caller" => Ok(Self::Caller),
            _ => value
                .strip_prefix("tag:")
                .filter(|key| !key.is_empty())
                .map(|key| Self::Tag(key.into()))
                .ok_or_else(|| "--by expects harness, model, session, caller or tag:<key>".into()),
        }
    }
}

#[derive(Debug, Default, Serialize, schemars::JsonSchema)]
pub struct CostTotal {
    pub usd: Option<f64>,
    pub runs: u64,
}
#[derive(Debug, Default, Serialize, schemars::JsonSchema)]
pub struct CostTotals {
    pub native: CostTotal,
    pub list_price_estimate: CostTotal,
    pub unknown: u64,
}
#[derive(Debug, Default, Serialize, schemars::JsonSchema)]
pub struct UsageGroup {
    pub keys: BTreeMap<String, String>,
    pub runs: u64,
    pub usage: Usage,
    pub reported: BTreeMap<String, u64>,
    pub costs: CostTotals,
}
#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct UsageReport {
    pub schema: String,
    pub basis: String,
    pub group_by: Vec<String>,
    pub groups: Vec<UsageGroup>,
}

/// Separate cost sources and counter coverage make partial totals explicit.
pub fn rollup(states: &[RunState], by: &[GroupBy]) -> Result<UsageReport, RhandError> {
    let mut groups = BTreeMap::<Vec<String>, UsageGroup>::new();
    for state in states {
        let values: Vec<String> = by.iter().map(|group| group.key(state)).collect();
        let group = groups.entry(values.clone()).or_default();
        group.keys = by.iter().map(GroupBy::name).zip(values).collect();
        group.runs = group.runs.checked_add(1).ok_or_else(overflow)?;
        for (name, target, value) in [
            (
                "input_tokens",
                &mut group.usage.input_tokens,
                state.usage.input_tokens,
            ),
            (
                "output_tokens",
                &mut group.usage.output_tokens,
                state.usage.output_tokens,
            ),
            (
                "cache_read_tokens",
                &mut group.usage.cache_read_tokens,
                state.usage.cache_read_tokens,
            ),
            (
                "cache_write_tokens",
                &mut group.usage.cache_write_tokens,
                state.usage.cache_write_tokens,
            ),
            (
                "reasoning_tokens",
                &mut group.usage.reasoning_tokens,
                state.usage.reasoning_tokens,
            ),
        ] {
            add(target, value)?;
            if value.is_some() {
                let count = group.reported.entry(name.into()).or_default();
                *count = count.checked_add(1).ok_or_else(overflow)?;
            }
        }
        let total = match state.cost.source {
            CostSource::Native => Some(&mut group.costs.native),
            CostSource::ListPriceEstimate => Some(&mut group.costs.list_price_estimate),
            CostSource::Unknown => None,
        };
        if let (Some(total), Some(usd)) = (total, state.cost.usd) {
            if !usd.is_finite() || usd < 0.0 {
                return Err(RhandError::Parse(format!(
                    "run {} has invalid cost",
                    state.run_id
                )));
            }
            let sum = total.usd.unwrap_or(0.0) + usd;
            if !sum.is_finite() {
                return Err(overflow());
            }
            total.usd = Some(sum);
            total.runs = total.runs.checked_add(1).ok_or_else(overflow)?;
        } else {
            group.costs.unknown = group.costs.unknown.checked_add(1).ok_or_else(overflow)?;
        }
    }
    Ok(UsageReport { schema: USAGE_SCHEMA.into(), basis: "rhand runs only; reported token counters may be partial; native and list-price estimates are separate, never subscription charges; no quota percentage inferred".into(), group_by: by.iter().map(GroupBy::name).collect(), groups: groups.into_values().collect() })
}
