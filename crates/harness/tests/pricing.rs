//! Prices: from the config file to the cost of a call.

use milyan::Error;
use milyan::config::Config;
use milyan::engine::Usage;
use milyan::providers::pricing::{Price, PriceTable};

const CONFIG: &str = "tenant: local
policy: policy.yaml
models:
  - name: main
    dialect: anthropic
    baseUrl: https://gateway.example/v1
    apiKeyRef: MAIN_MODEL_KEY
    model: big-model
    promptCaching: true
    price:
      inputPerMtok: 3
      outputPerMtok: 15
      cachedInputPerMtok: 0.3
      cacheWritePerMtok: 3.75
  - name: judge
    dialect: openai
    baseUrl: https://gateway.example/v1
    apiKeyRef: JUDGE_MODEL_KEY
    model: small-model
    price:
      inputPerMtok: 0.25
      outputPerMtok: 1.25
  - name: local
    dialect: openai
    baseUrl: http://localhost:11434/v1
    apiKeyRef: LOCAL_KEY
    model: free-model
sandbox:
  driver: local
  image: none
";

#[test]
fn unknown_model_has_no_cost() {
    let table = PriceTable::new();
    let usage = Usage {
        input_tokens: 1000,
        ..Usage::default()
    };
    assert_eq!(table.price("test-model"), None);
    assert_eq!(table.cost_micro_usd("test-model", usage), None);
}

#[test]
fn prices_come_from_the_config_in_dollars_per_million_tokens() {
    let config = Config::from_yaml(CONFIG).expect("parses");
    assert!(config.models[0].prompt_caching);
    assert!(!config.models[1].prompt_caching);
    let table = config.price_table();
    assert_eq!(
        table.price("big-model"),
        Some(Price {
            input_micro_usd_per_mtok: 3_000_000,
            cached_input_micro_usd_per_mtok: 300_000,
            cache_write_micro_usd_per_mtok: 3_750_000,
            output_micro_usd_per_mtok: 15_000_000,
        })
    );
    // Cache prices that are not set fall back to the input price.
    assert_eq!(
        table.price("small-model"),
        Some(Price {
            input_micro_usd_per_mtok: 250_000,
            cached_input_micro_usd_per_mtok: 250_000,
            cache_write_micro_usd_per_mtok: 250_000,
            output_micro_usd_per_mtok: 1_250_000,
        })
    );
    assert_eq!(table.price("free-model"), None);
}

#[test]
fn each_kind_of_token_is_charged_at_its_own_price() {
    let table = Config::from_yaml(CONFIG).expect("parses").price_table();
    let usage = Usage {
        input_tokens: 1_000_000,
        cached_input_tokens: 2_000_000,
        cache_write_input_tokens: 400_000,
        output_tokens: 100_000,
    };
    // $3.00 + $0.60 + $1.50 + $1.50
    assert_eq!(table.cost_micro_usd("big-model", usage), Some(6_600_000));
}

#[test]
fn small_calls_round_to_the_nearest_millionth_of_a_dollar() {
    let table = Config::from_yaml(CONFIG).expect("parses").price_table();
    let call = |input_tokens| {
        table.cost_micro_usd(
            "small-model",
            Usage {
                input_tokens,
                ..Usage::default()
            },
        )
    };
    // 1 token at $0.25 per million is a quarter of a millionth: rounds to 0.
    assert_eq!(call(1), Some(0));
    assert_eq!(call(2), Some(1));
    assert_eq!(call(10), Some(3));
    // Token counts far past any real session do not overflow.
    assert!(call(u64::MAX).is_some());
}

#[test]
fn a_negative_price_is_refused() {
    let yaml = CONFIG.replace("inputPerMtok: 3\n", "inputPerMtok: -3\n");
    assert_eq!(
        Config::from_yaml(&yaml).err(),
        Some(Error::Config(
            "config: model main: a price must be a number, 0 or above".into()
        ))
    );
}
