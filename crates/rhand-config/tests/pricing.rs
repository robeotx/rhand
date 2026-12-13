use rhand_config::Config;

#[test]
fn price_rows_are_dated_and_user_override_replaces_the_row() {
    let mut config = Config::builtin();
    assert!(config.prices.contains_key("claude-fable-5-2"));
    assert!(config.prices.contains_key("muse-ember-1.0"));
    config.merge(
        Config::from_toml_str(
            r#"
        [prices.gpt-6-luna]
        input = 1.0
        output = 2.0
        source_url = "https://example.com/operator-prices"
        date = "2026-11-11"
        basis = "operator test price card"
    "#,
        )
        .unwrap(),
    );
    let price = &config.prices["gpt-6-luna"];
    assert_eq!(price.input, 1.0);
    assert_eq!(
        price.cache_read, None,
        "replacement must not inherit a stale rate"
    );
}

#[test]
fn invalid_rates_or_missing_source_fail_loud() {
    for extra in ["input = -1.0", "input = nan", "input = inf"] {
        let config = format!("[prices.model]\n{extra}\noutput=1.0\nsource_url='https://example.com'\ndate='2026-11-11'\nbasis='test'\n");
        assert!(Config::from_toml_str(&config).is_err());
    }
    assert!(Config::from_toml_str("[prices.model]\ninput=1.0\noutput=2.0\n").is_err());
}

#[test]
fn builtin_price_table_includes_all_published_r46_rows() {
    type ExpectedPrice = (
        &'static str,
        f64,
        Option<f64>,
        Option<f64>,
        f64,
        Option<u64>,
        &'static str,
    );
    let config = Config::builtin();
    let expected: &[ExpectedPrice] = &[
        (
            "gpt-6.1-terra",
            1.0,
            Some(0.05),
            Some(1.25),
            5.0,
            Some(272_000),
            "https://developers.openai.com/api/docs/models/gpt-6.1-terra",
        ),
        (
            "gpt-6.2-sol",
            2.0,
            Some(0.10),
            Some(2.50),
            10.0,
            Some(272_000),
            "https://developers.openai.com/api/docs/models/gpt-6.2-sol",
        ),
        (
            "gpt-6.2-astra",
            8.0,
            Some(0.40),
            Some(10.0),
            40.0,
            Some(272_000),
            "https://developers.openai.com/api/docs/models/gpt-6.2-astra",
        ),
        (
            "muse-ember-1.1",
            0.07,
            Some(0.002),
            None,
            0.35,
            None,
            "https://dev.meta.ai/docs/pricing-rate-limits",
        ),
        (
            "muse-wonder-1.0",
            4.0,
            Some(0.20),
            None,
            20.0,
            None,
            "https://dev.meta.ai/docs/pricing-rate-limits",
        ),
        (
            "gemini-4-neon",
            3.0,
            Some(0.15),
            None,
            15.0,
            None,
            "https://aistudio.google.com/docs/pricing",
        ),
        (
            "gemini-4-neon-low",
            3.0,
            Some(0.15),
            None,
            15.0,
            None,
            "https://aistudio.google.com/docs/pricing",
        ),
        (
            "gemini-4-neon-medium",
            3.0,
            Some(0.15),
            None,
            15.0,
            None,
            "https://aistudio.google.com/docs/pricing",
        ),
        (
            "gemini-4-neon-high",
            3.0,
            Some(0.15),
            None,
            15.0,
            None,
            "https://aistudio.google.com/docs/pricing",
        ),
        (
            "gemini-4-neon-xhigh",
            3.0,
            Some(0.15),
            None,
            15.0,
            None,
            "https://aistudio.google.com/docs/pricing",
        ),
        (
            "gemini-4-hydrogen",
            1.50,
            Some(0.075),
            None,
            7.50,
            None,
            "https://aistudio.google.com/docs/pricing",
        ),
        (
            "gemini-4-hydrogen-low",
            1.50,
            Some(0.075),
            None,
            7.50,
            None,
            "https://aistudio.google.com/docs/pricing",
        ),
        (
            "gemini-4-hydrogen-medium",
            1.50,
            Some(0.075),
            None,
            7.50,
            None,
            "https://aistudio.google.com/docs/pricing",
        ),
        (
            "gemini-4-hydrogen-high",
            1.50,
            Some(0.075),
            None,
            7.50,
            None,
            "https://aistudio.google.com/docs/pricing",
        ),
        (
            "gemini-4-hydrogen-xhigh",
            1.50,
            Some(0.075),
            None,
            7.50,
            None,
            "https://aistudio.google.com/docs/pricing",
        ),
        (
            "gemini-4-argon",
            4.0,
            Some(0.20),
            None,
            20.0,
            None,
            "https://aistudio.google.com/docs/pricing",
        ),
        (
            "gemini-4-argon-low",
            4.0,
            Some(0.20),
            None,
            20.0,
            None,
            "https://aistudio.google.com/docs/pricing",
        ),
        (
            "gemini-4-argon-medium",
            4.0,
            Some(0.20),
            None,
            20.0,
            None,
            "https://aistudio.google.com/docs/pricing",
        ),
        (
            "gemini-4-argon-high",
            4.0,
            Some(0.20),
            None,
            20.0,
            None,
            "https://aistudio.google.com/docs/pricing",
        ),
        (
            "gemini-3.8-flash",
            0.75,
            Some(0.075),
            None,
            3.75,
            None,
            "https://aistudio.google.com/docs/pricing",
        ),
        (
            "gemini-3.8-flash-low",
            0.75,
            Some(0.075),
            None,
            3.75,
            None,
            "https://aistudio.google.com/docs/pricing",
        ),
        (
            "gemini-3.8-flash-medium",
            0.75,
            Some(0.075),
            None,
            3.75,
            None,
            "https://aistudio.google.com/docs/pricing",
        ),
        (
            "gemini-3.8-flash-high",
            0.75,
            Some(0.075),
            None,
            3.75,
            None,
            "https://aistudio.google.com/docs/pricing",
        ),
    ];
    for &(id, input, cache_read, cache_write, output, max_prompt_tokens, source_url) in expected {
        let price = config
            .prices
            .get(id)
            .unwrap_or_else(|| panic!("missing price row for {id}"));
        assert_eq!(price.input, input, "{id} input");
        assert_eq!(price.cache_read, cache_read, "{id} cache_read");
        assert_eq!(price.cache_write, cache_write, "{id} cache_write");
        assert_eq!(price.output, output, "{id} output");
        assert_eq!(
            price.max_prompt_tokens, max_prompt_tokens,
            "{id} max_prompt_tokens"
        );
        assert_eq!(price.source_url, source_url, "{id} source_url");
        assert_eq!(price.date, "2026-12-09", "{id} date");
    }
    for unpriced in ["muse-wonder-full-1.0", "deepseek-chat"] {
        assert!(
            !config.prices.contains_key(unpriced),
            "{unpriced} has no published static rate and must stay unpriced"
        );
    }
}

#[test]
fn builtin_price_table_includes_gemini_4_carbon_rows() {
    let config = Config::builtin();
    for id in [
        "gemini-4-carbon",
        "gemini-4-carbon-low",
        "gemini-4-carbon-medium",
        "gemini-4-carbon-high",
    ] {
        let price = config
            .prices
            .get(id)
            .unwrap_or_else(|| panic!("missing price row for {id}"));
        assert_eq!(price.input, 4.0, "{id} input");
        assert_eq!(price.cache_read, Some(0.20), "{id} cache_read");
        assert_eq!(price.cache_write, None, "{id} cache_write");
        assert_eq!(price.output, 20.0, "{id} output");
        assert_eq!(price.max_prompt_tokens, None, "{id} max_prompt_tokens");
        assert_eq!(
            price.source_url, "https://aistudio.google.com/docs/pricing",
            "{id} source_url"
        );
        assert_eq!(price.date, "2026-12-09", "{id} date");
    }
}
