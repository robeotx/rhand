//! Real store files and deterministic accounting; no provider or harness mocks.
use rhand_config::Config;
use rhand_core::{Billing, Event, EventKind, RunRequest, Status, Usage};
use rhand_runtime::ledger::{
    cost_for, detect_caller, observe, parse_since, rollup, CostSource, GroupBy,
};
use rhand_runtime::store::RunFilter;
use rhand_runtime::{Lifecycle, RunStore};
use std::collections::BTreeMap;

fn dead_owner() -> u32 {
    let mut owner = std::process::Command::new("true").spawn().unwrap();
    let pid = owner.id();
    assert!(owner.wait().unwrap().success());
    pid
}

#[test]
fn native_cost_wins_and_subscription_is_equivalent() {
    let usage = Usage {
        cost_usd: Some(0.25),
        ..Default::default()
    };
    let cost = cost_for(
        &usage,
        "claude",
        Some("missing"),
        Billing::Subscription,
        &BTreeMap::new(),
    );
    assert_eq!(cost.source, CostSource::Native);
    assert_eq!(cost.usd, Some(0.25));
    assert!(cost.basis.contains("not billed"));
    assert_eq!(
        cost_for(
            &Usage::default(),
            "api",
            None,
            Billing::Unknown,
            &BTreeMap::new()
        )
        .source,
        CostSource::Unknown
    );
}

#[test]
fn estimate_disjoint_tokens_without_adding_reasoning_twice() {
    let cfg = Config::builtin();
    let usage = Usage {
        input_tokens: Some(100),
        output_tokens: Some(20),
        cache_read_tokens: Some(50),
        cache_write_tokens: Some(10),
        reasoning_tokens: Some(12),
        ..Default::default()
    };
    let cost = cost_for(
        &usage,
        "codex",
        Some("gpt-6-luna"),
        Billing::Subscription,
        &cfg.prices,
    );
    assert_eq!(cost.source, CostSource::ListPriceEstimate);
    assert!((cost.usd.unwrap() - 0.00002175).abs() < 1e-12);
    assert!(cost.basis.contains("2026-11-11"));
    assert!(cost.basis.contains("not billed"));
    assert!(
        usage.cost_usd.is_none(),
        "an estimate must not become native Usage"
    );
}

#[test]
fn uncertain_prices_and_muse_overlap_stay_unknown() {
    let cfg = Config::builtin();
    let mut usage = Usage {
        input_tokens: Some(10),
        output_tokens: Some(2),
        cache_read_tokens: Some(3),
        ..Default::default()
    };
    let cost = cost_for(
        &usage,
        "muse",
        Some("muse-ember-1.0"),
        Billing::Subscription,
        &cfg.prices,
    );
    assert_eq!(cost.source, CostSource::Unknown);
    assert!(cost.basis.contains("overlap"));
    usage.cache_read_tokens = None;
    usage.input_tokens = Some(300_000);
    assert_eq!(
        cost_for(
            &usage,
            "codex",
            Some("gpt-6-luna"),
            Billing::Payg,
            &cfg.prices
        )
        .source,
        CostSource::Unknown
    );
    usage.input_tokens = Some(10);
    usage.cache_write_tokens = Some(1);
    assert_eq!(
        cost_for(
            &usage,
            "muse",
            Some("muse-ember-1.0"),
            Billing::Payg,
            &cfg.prices
        )
        .source,
        CostSource::Unknown
    );
    assert_eq!(
        cost_for(&usage, "api", Some("unpriced"), Billing::Payg, &cfg.prices).source,
        CostSource::Unknown
    );
}

#[test]
fn caller_uses_only_known_session_id_fields() {
    let env = BTreeMap::from([
        ("CODEX_THREAD_ID".into(), "thread-123".into()),
        ("SECRET_TOKEN".into(), "not-caller".into()),
    ]);
    let caller = detect_caller(&env).unwrap();
    assert_eq!(caller.harness, "codex");
    assert_eq!(caller.session_id, "thread-123");
    let encoded = serde_json::to_string(&caller).unwrap();
    assert!(!encoded.contains("SECRET_TOKEN"));
    assert!(detect_caller(&BTreeMap::from([("CLAUDECODE".into(), "1".into())])).is_none());
}

#[test]
fn snapshots_replace_deltas_add_and_absent_fields_stay_absent() {
    let mut usage = Usage::default();
    observe(
        &mut usage,
        &Usage {
            input_tokens: Some(3),
            ..Default::default()
        },
        true,
    )
    .unwrap();
    observe(
        &mut usage,
        &Usage {
            input_tokens: Some(4),
            ..Default::default()
        },
        true,
    )
    .unwrap();
    assert_eq!(usage.input_tokens, Some(7));
    observe(
        &mut usage,
        &Usage {
            input_tokens: Some(9),
            ..Default::default()
        },
        false,
    )
    .unwrap();
    assert_eq!(usage.input_tokens, Some(9));
    assert_eq!(usage.output_tokens, None);
}

#[test]
fn filters_precede_limit_and_match_exact_harness() {
    let tmp = tempfile::tempdir().unwrap();
    let store = RunStore::at(tmp.path().join("runs"));
    let muse = store
        .create(&RunRequest {
            harness: "muse".into(),
            ..Default::default()
        })
        .unwrap();
    let mut state = muse.state().unwrap();
    state.started_at = "2026-11-10T00:00:00Z".into();
    state.state = Lifecycle::Settled;
    state.status = Some(Status::Cancelled);
    state.usage.input_tokens = Some(7);
    muse.write_state(&state).unwrap();
    let other = store
        .create(&RunRequest {
            harness: "codex".into(),
            cwd: Some(tmp.path().join("sample-project")),
            ..Default::default()
        })
        .unwrap();
    let mut other_state = other.state().unwrap();
    other_state.started_at = "2026-11-11T00:00:00Z".into();
    other.write_state(&other_state).unwrap();
    let rows = store
        .query(&RunFilter {
            harness: Some("muse".into()),
            status: Some(Status::Cancelled),
            limit: 1,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].run_id, muse.run_id);
    assert_eq!(rows[0].usage.input_tokens, Some(7));
    assert!(store
        .query(&RunFilter {
            harness: Some("mus".into()),
            ..Default::default()
        })
        .unwrap()
        .is_empty());
    let since = parse_since("2026-11-10T01:00:00+00:00").unwrap();
    assert_eq!(
        store
            .query(&RunFilter {
                since: Some(since),
                ..Default::default()
            })
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn session_rollup_preserves_cost_sources_and_counter_coverage() {
    let tmp = tempfile::tempdir().unwrap();
    let store = RunStore::at(tmp.path().join("runs"));
    let h = store
        .create(&RunRequest {
            harness: "claude".into(),
            ..Default::default()
        })
        .unwrap();
    let mut first = h.state().unwrap();
    first.native_session_id = Some("native-123".into());
    first.usage.input_tokens = Some(7);
    first.cost = cost_for(
        &Usage {
            cost_usd: Some(0.2),
            ..Default::default()
        },
        "claude",
        None,
        Billing::Subscription,
        &BTreeMap::new(),
    );
    let mut second = first.clone();
    second.run_id = "another-run".into();
    second.usage.input_tokens = Some(5);
    second.usage.output_tokens = Some(2);
    second.cost = Default::default();
    let result = rollup(&[first, second], &[GroupBy::Session]).unwrap();
    assert_eq!(result.groups.len(), 1);
    let group = &result.groups[0];
    assert_eq!(group.runs, 2);
    assert_eq!(group.usage.input_tokens, Some(12));
    assert_eq!(group.usage.output_tokens, Some(2));
    assert_eq!(group.usage.cache_read_tokens, None);
    assert_eq!(group.reported["output_tokens"], 1);
    assert_eq!(group.costs.native.usd, Some(0.2));
    assert_eq!(group.costs.native.runs, 1);
    assert_eq!(group.costs.list_price_estimate.usd, None);
    assert_eq!(group.costs.unknown, 1);
}

#[test]
fn old_states_default_to_absent_counters_and_unknown_cost() {
    let tmp = tempfile::tempdir().unwrap();
    let store = RunStore::at(tmp.path().join("runs"));
    let h = store.create(&RunRequest::default()).unwrap();
    let mut value = serde_json::to_value(h.state().unwrap()).unwrap();
    for key in ["usage", "cost", "caller", "model", "invoker"] {
        value.as_object_mut().unwrap().remove(key);
    }
    let old: rhand_runtime::RunState = serde_json::from_value(value).unwrap();
    assert_eq!(old.usage, Usage::default());
    assert_eq!(old.cost.source, CostSource::Unknown);
}

#[test]
fn usage_events_survive_orphan_recovery() {
    let tmp = tempfile::tempdir().unwrap();
    let store = RunStore::at(tmp.path().join("runs"));
    let h = store
        .create(&RunRequest {
            harness: "missing".into(),
            ..Default::default()
        })
        .unwrap();
    let mut state = h.state().unwrap();
    state.state = Lifecycle::Unknown;
    state.pid = Some(dead_owner());
    h.write_state(&state).unwrap();
    h.append_event(&Event {
        seq: 1,
        ts: None,
        src: Some(1),
        kind: EventKind::Usage {
            usage: Usage {
                input_tokens: Some(17),
                ..Default::default()
            },
            delta: false,
        },
    })
    .unwrap();
    let app = rhand_runtime::App::new(rhand_core::Registry::new(), Config::builtin(), store);
    let settled = app.status(&h.run_id).unwrap();
    assert_eq!(settled.state, Lifecycle::Settled);
    assert_eq!(settled.usage.input_tokens, Some(17));
}

#[test]
fn malformed_since_and_group_names_fail() {
    for text in [
        "",
        "yesterday",
        "-1h",
        "9999999999999999999999d",
        "2026-02-30",
        "0h",
    ] {
        assert!(parse_since(text).is_err(), "{text}");
    }
    assert!(parse_since("24h").is_ok());
    assert!(parse_since("2026-11-11").is_ok());
    assert!("tag:".parse::<GroupBy>().is_err());
    assert!("cwd".parse::<GroupBy>().is_err());
}

#[test]
fn a_missing_delta_cost_does_not_turn_later_partial_cost_into_a_total() {
    let mut usage = Usage::default();
    for cost in [Some(0.1), None, Some(0.2)] {
        observe(
            &mut usage,
            &Usage {
                input_tokens: Some(2),
                cost_usd: cost,
                ..Default::default()
            },
            true,
        )
        .unwrap();
    }
    assert_eq!(usage.input_tokens, Some(6));
    assert_eq!(usage.cost_usd, None);
    observe(
        &mut usage,
        &Usage {
            output_tokens: Some(5),
            ..Default::default()
        },
        false,
    )
    .unwrap();
    assert_eq!(
        usage.input_tokens,
        Some(6),
        "keep a previously observed counter if a snapshot omits it"
    );
}

#[test]
fn native_and_estimated_cost_totals_never_merge() {
    let tmp = tempfile::tempdir().unwrap();
    let store = RunStore::at(tmp.path().join("runs"));
    let h = store.create(&RunRequest::default()).unwrap();
    let mut a = h.state().unwrap();
    a.cost = rhand_runtime::ledger::Cost {
        usd: Some(1.0),
        source: CostSource::Native,
        basis: "native".into(),
    };
    let mut b = a.clone();
    b.run_id = "b".into();
    b.cost.source = CostSource::ListPriceEstimate;
    b.cost.usd = Some(2.0);
    let report = rollup(&[a, b], &[]).unwrap();
    assert_eq!(report.groups[0].costs.native.usd, Some(1.0));
    assert_eq!(report.groups[0].costs.list_price_estimate.usd, Some(2.0));
    assert_eq!(report.groups[0].costs.unknown, 0);
    assert_eq!(report.groups[0].usage, Usage::default());
}

#[test]
fn rollup_rejects_integer_overflow() {
    let tmp = tempfile::tempdir().unwrap();
    let h = RunStore::at(tmp.path().join("runs"))
        .create(&RunRequest::default())
        .unwrap();
    let mut state = h.state().unwrap();
    state.usage.input_tokens = Some(u64::MAX);
    assert!(rollup(&[state.clone(), state], &[]).is_err());
}

#[test]
fn orphan_recovery_keeps_adapter_message_counters_without_terminal_usage() {
    use rhand_core::{
        CommandSpec, Harness, HarnessManifest, LaunchContext, RhandError, StreamParser,
    };
    struct NamedClaude(&'static str);
    impl Harness for NamedClaude {
        fn manifest(&self) -> HarnessManifest {
            let mut manifest = rhand_claude::Claude.manifest();
            manifest.id = self.0.into();
            manifest
        }
        fn command(
            &self,
            req: &RunRequest,
            ctx: &LaunchContext,
        ) -> Result<CommandSpec, RhandError> {
            rhand_claude::Claude.command(req, ctx)
        }
        fn parser(&self, req: &RunRequest) -> Box<dyn StreamParser> {
            rhand_claude::Claude.parser(req)
        }
    }
    // A synthetic interrupted message is necessary: its boundary cannot be requested live.
    // The real parser under a second adapter ID proves recovery uses the hook, not the name.
    for harness in ["claude", "renamed-claude"] {
        let tmp = tempfile::tempdir().unwrap();
        let store = RunStore::at(tmp.path().join("runs"));
        let h = store
            .create(&RunRequest {
                harness: harness.into(),
                ..Default::default()
            })
            .unwrap();
        let mut state = h.state().unwrap();
        state.state = Lifecycle::Unknown;
        state.pid = Some(dead_owner());
        h.write_state(&state).unwrap();
        std::fs::write(h.stdout_path(), concat!(
            "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s\"}\n",
            "{\"type\":\"assistant\",\"session_id\":\"s\",\"message\":{\"id\":\"m\",\"model\":\"claude-haiku-5-5\",\"content\":[],\"usage\":{\"input_tokens\":8,\"output_tokens\":2}}}\n"
        )).unwrap();
        let mut registry = rhand_core::Registry::new();
        registry.register(std::sync::Arc::new(NamedClaude(harness)));
        let app = rhand_runtime::App::new(registry, Config::builtin(), store);
        let state = app.status(&h.run_id).unwrap();
        assert_eq!(state.status, Some(Status::Failed));
        assert_eq!(state.usage.input_tokens, Some(8));
        assert_eq!(state.usage.output_tokens, Some(2));
    }
}

#[test]
fn pricing_snapshot_is_private_and_not_changed_by_later_config_edits() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = Config::builtin();
    let mut registry = rhand_core::Registry::new();
    registry.register(std::sync::Arc::new(rhand_codex::Codex));
    let mut app =
        rhand_runtime::App::new(registry, cfg.clone(), RunStore::at(tmp.path().join("runs")));
    let handle = app
        .prepare_detached(&RunRequest {
            harness: "codex".into(),
            model: Some("gpt-6-luna".into()),
            ..Default::default()
        })
        .unwrap();
    let file = handle.dir.join("prices.json");
    let before = std::fs::read(&file).unwrap();
    cfg.prices.get_mut("gpt-6-luna").unwrap().input = 999.0;
    app.config = std::sync::Arc::new(cfg);
    let mut state = handle.state().unwrap();
    state.state = Lifecycle::Unknown;
    state.pid = Some(dead_owner());
    handle.write_state(&state).unwrap();
    let mut result = app.result(&handle.run_id).unwrap().unwrap();
    result.usage = Usage {
        input_tokens: Some(100),
        output_tokens: Some(20),
        ..Default::default()
    };
    handle.write_result(&result).unwrap();
    let projected = app.status(&handle.run_id).unwrap();
    assert_eq!(projected.cost.source, CostSource::ListPriceEstimate);
    assert!(
        (projected.cost.usd.unwrap() - 0.00002).abs() < 1e-12,
        "must use acceptance rates despite config edit and stale state"
    );
    assert_eq!(std::fs::read(&file).unwrap(), before);
    assert_eq!(
        std::fs::metadata(file).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[test]
fn cost_for_finds_every_new_r46_price_row_and_keeps_unpriced_unknown() {
    let cfg = Config::builtin();
    // 100k input + 100k output stays under OpenAI's 272k base-rate ceiling.
    let usage = Usage {
        input_tokens: Some(100_000),
        output_tokens: Some(100_000),
        ..Default::default()
    };
    for (harness, model, expected_usd) in [
        ("codex", "gpt-6.1-terra", 0.60),
        ("codex", "gpt-6.2-sol", 1.20),
        ("codex", "gpt-6.2-astra", 4.80),
        ("muse", "muse-ember-1.1", 0.042),
        ("muse", "muse-wonder-1.0", 2.40),
        ("api", "gemini-4-neon", 1.80),
        ("agy", "gemini-4-neon-low", 1.80),
        ("agy", "gemini-4-neon-medium", 1.80),
        ("agy", "gemini-4-neon-high", 1.80),
        ("agy", "gemini-4-neon-xhigh", 1.80),
        ("api", "gemini-4-hydrogen", 0.90),
        ("agy", "gemini-4-hydrogen-low", 0.90),
        ("agy", "gemini-4-hydrogen-medium", 0.90),
        ("agy", "gemini-4-hydrogen-high", 0.90),
        ("agy", "gemini-4-hydrogen-xhigh", 0.90),
        ("api", "gemini-4-argon", 2.40),
        ("agy", "gemini-4-argon-low", 2.40),
        ("agy", "gemini-4-argon-medium", 2.40),
        ("agy", "gemini-4-argon-high", 2.40),
        ("api", "gemini-3.8-flash", 0.45),
        ("agy", "gemini-3.8-flash-low", 0.45),
        ("agy", "gemini-3.8-flash-medium", 0.45),
        ("agy", "gemini-3.8-flash-high", 0.45),
    ] {
        let cost = cost_for(&usage, harness, Some(model), Billing::Payg, &cfg.prices);
        assert_eq!(cost.source, CostSource::ListPriceEstimate, "{model}");
        assert!(
            (cost.usd.unwrap() - expected_usd).abs() < 1e-9,
            "{model}: got {:?}, expected {expected_usd}",
            cost.usd
        );
    }
    for (harness, model) in [("muse", "muse-wonder-full-1.0"), ("api", "deepseek-chat")] {
        let cost = cost_for(&usage, harness, Some(model), Billing::Payg, &cfg.prices);
        assert_eq!(cost.source, CostSource::Unknown, "{model}");
    }
    // OpenAI >272K prompts stay unknown; flat-tier models (muse-ember-1.1, gemini-4-neon-medium) price.
    let long_usage = Usage {
        input_tokens: Some(300_000),
        output_tokens: Some(1_000),
        ..Default::default()
    };
    for model in ["gpt-6.1-terra", "gpt-6.2-sol", "gpt-6.2-astra"] {
        assert_eq!(
            cost_for(
                &long_usage,
                "codex",
                Some(model),
                Billing::Payg,
                &cfg.prices
            )
            .source,
            CostSource::Unknown,
            "{model} >272k"
        );
    }
    for (harness, model) in [
        ("muse", "muse-ember-1.1"),
        ("muse", "muse-wonder-1.0"),
        ("agy", "gemini-4-neon-medium"),
    ] {
        assert_eq!(
            cost_for(
                &long_usage,
                harness,
                Some(model),
                Billing::Payg,
                &cfg.prices
            )
            .source,
            CostSource::ListPriceEstimate,
            "{model} flat tier"
        );
    }
}
