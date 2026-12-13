//! Honest billing: who pays for a run, and what that claim rests on.
//!
//! Precedence: a route's declaration stands (when native evidence contradicts it,
//! the declaration is kept and the contradiction is said loudly); else what the
//! adapter's `billing_from_evidence` proves; else `unknown`, with a note that
//! teaches how to make it certain. Absence of evidence never yields subscription.

use rhand_core::{Billing, Usage};

#[derive(Debug, Clone, PartialEq)]
pub struct BillingVerdict {
    pub effective: Billing,
    /// "declared" | "evidence" | "declared+evidence" | "none"
    pub basis: &'static str,
    pub note: String,
    /// Set when evidence contradicts the declaration (also surfaced as a run warning).
    pub warning: Option<String>,
}

fn name(b: Billing) -> &'static str {
    match b {
        Billing::Subscription => "subscription",
        Billing::CodingPlan => "coding_plan",
        Billing::ApiCredits => "api_credits",
        Billing::Payg => "payg",
        Billing::Unknown => "unknown",
    }
}

fn metered(b: Billing) -> bool {
    matches!(b, Billing::Payg | Billing::ApiCredits)
}

/// Evidence can say "metered API key" but not whether it is prepaid credits or
/// pay-as-you-go, so payg evidence agrees with an api_credits declaration.
pub(crate) fn agrees(declared: Billing, observed: Billing) -> bool {
    declared == observed || (metered(declared) && metered(observed))
}

fn route_hint(harness: &str) -> &'static str {
    match harness {
        "claude" => "--route claude-subscription (it strips API keys) or an api/coding-plan route",
        "codex" => "--route codex-chatgpt (it strips API keys) or an api route",
        "muse" => "--route muse-subscription (it strips META_API_KEY)",
        _ => "--route <name> with a declared billing (`rhand list routes` shows them)",
    }
}

fn describe(b: Billing) -> &'static str {
    match b {
        Billing::Subscription => "a logged-in subscription",
        Billing::CodingPlan => "a coding plan",
        Billing::ApiCredits | Billing::Payg => {
            "a metered API key (pay-as-you-go or prepaid credits; rhand cannot tell which)"
        }
        Billing::Unknown => "an unknown billing path",
    }
}

pub fn settle_billing(
    harness: &str,
    route_name: Option<&str>,
    declared: Billing,
    evidence: Option<&str>,
    from_evidence: Option<Billing>,
) -> BillingVerdict {
    let route = route_name.unwrap_or("(unnamed)");
    let ev = evidence.unwrap_or("none");
    match (declared != Billing::Unknown, from_evidence) {
        (true, Some(obs)) if agrees(declared, obs) => BillingVerdict {
            effective: declared,
            basis: "declared+evidence",
            note: format!("Route '{route}' declares {}, and native evidence ({ev}) agrees.", name(declared)),
            warning: None,
        },
        (true, Some(obs)) => {
            let w = format!(
                "BILLING CONTRADICTION: route '{route}' declares {} but native evidence ({ev}) indicates {}; \
                 rhand reports the declaration, but check the route's env (the harness may have billed {}).",
                name(declared),
                name(obs),
                describe(obs)
            );
            BillingVerdict { effective: declared, basis: "declared", note: w.clone(), warning: Some(w) }
        }
        (true, None) => BillingVerdict {
            effective: declared,
            basis: "declared",
            note: format!(
                "Route '{route}' declares {}; native evidence ({ev}) neither confirms nor contradicts it.",
                name(declared)
            ),
            warning: None,
        },
        (false, Some(obs)) if obs != Billing::Unknown => BillingVerdict {
            effective: obs,
            basis: "evidence",
            note: format!("No route declared billing; native evidence ({ev}) shows {}.", describe(obs)),
            warning: None,
        },
        (false, _) => BillingVerdict {
            effective: Billing::Unknown,
            basis: "none",
            note: format!(
                "rhand cannot tell who pays for this run: no route declared billing and native evidence ({ev}) \
                 does not settle it; pass {} to make it certain.",
                route_hint(harness)
            ),
            warning: None,
        },
    }
}

/// A harness's `cost_usd` is its API-price estimate. On a subscription or coding
/// plan it is not a charge; say so instead of dropping the number.
pub fn label_cost(usage: &mut Usage, effective: Billing) {
    if usage.cost_usd.is_none() {
        return;
    }
    match effective {
        Billing::Subscription | Billing::CodingPlan => {
            usage.cost_source = Some("native_estimate_not_billed".into())
        }
        Billing::Payg | Billing::ApiCredits => usage.cost_source = Some("native_estimate".into()),
        Billing::Unknown => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn precedence_and_contradiction() {
        let v = settle_billing(
            "claude",
            Some("claude-subscription"),
            Billing::Subscription,
            Some("apiKeySource: none"),
            Some(Billing::Subscription),
        );
        assert_eq!(
            (v.effective, v.basis, v.warning.is_none()),
            (Billing::Subscription, "declared+evidence", true)
        );
        let v = settle_billing(
            "claude",
            Some("sub"),
            Billing::Subscription,
            Some("apiKeySource: ANTHROPIC_API_KEY"),
            Some(Billing::Payg),
        );
        assert_eq!((v.effective, v.basis), (Billing::Subscription, "declared"));
        assert!(v.warning.unwrap().contains("CONTRADICTION"));
        let v = settle_billing(
            "api",
            Some("deepseek"),
            Billing::ApiCredits,
            Some("metered api key"),
            Some(Billing::Payg),
        );
        assert_eq!(v.basis, "declared+evidence");
        let v = settle_billing(
            "codex",
            None,
            Billing::Unknown,
            Some("codex auth.json auth_mode=chatgpt"),
            Some(Billing::Subscription),
        );
        assert_eq!((v.effective, v.basis), (Billing::Subscription, "evidence"));
        let v = settle_billing("claude", None, Billing::Unknown, None, None);
        assert_eq!((v.effective, v.basis), (Billing::Unknown, "none"));
        assert!(v.note.contains("--route claude-subscription"), "{}", v.note);
        let v = settle_billing("muse", None, Billing::Unknown, None, None);
        assert_eq!((v.effective, v.basis), (Billing::Unknown, "none"));
        assert!(v.note.contains("--route muse-subscription"), "{}", v.note);
    }

    #[test]
    fn cost_labels() {
        let mut u = Usage {
            cost_usd: Some(0.1),
            cost_source: Some("native_reported".into()),
            ..Default::default()
        };
        label_cost(&mut u, Billing::Subscription);
        assert_eq!(u.cost_source.as_deref(), Some("native_estimate_not_billed"));
        assert_eq!(u.cost_usd, Some(0.1));
        label_cost(&mut u, Billing::Payg);
        assert_eq!(u.cost_source.as_deref(), Some("native_estimate"));
        let mut u = Usage::default();
        label_cost(&mut u, Billing::Payg);
        assert_eq!(u.cost_source, None);
    }
}
