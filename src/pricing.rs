//! Estimated token prices, in USD per million tokens. Local catalogs override defaults.
use crate::types::Usage;
use std::path::Path;

#[derive(Clone, Copy, Debug)]
pub struct Price {
    pub input: f64,
    pub output: f64,
    pub cached: f64,
    /// Prompt-cache writes (Anthropic `cache_creation`); the input rate when unlisted.
    pub cache_write: f64,
}
/// Anthropic's fast mode costs this many times the standard rates, for every
/// kind of token (platform.claude.com, fast mode, read 2026-12-23).
const FAST: f64 = 2.0;

impl Price {
    pub fn cost(self, u: Usage) -> f64 {
        let cached = u.cached_tokens.min(u.input_tokens);
        let written = u.cache_write_tokens.min(u.input_tokens - cached);
        ((u.input_tokens - cached - written) as f64 * self.input
            + cached as f64 * self.cached
            + written as f64 * self.cache_write
            + u.output_tokens as f64 * self.output)
            * if u.fast { FAST } else { 1.0 }
            / 1_000_000.0
    }
}
/// A model's price from the models.dev catalog (see `crate::catalog`). A
/// `provider/model` id (as on aggregators) is looked up under that provider.
fn from_catalog(home: &Path, provider: &str, model: &str) -> Option<Price> {
    let lookup = |p: &str, m: &str| {
        let meta = crate::catalog::load(home, p).remove(m)?;
        let (input, output) = meta.cost?;
        let cached = meta.cached_cost.unwrap_or(input);
        let cache_write = meta.cache_write_cost.unwrap_or(input);
        [input, output, cached, cache_write]
            .iter()
            .all(|n| n.is_finite() && *n >= 0.0)
            .then_some(Price {
                input,
                output,
                cached,
                cache_write,
            })
    };
    model
        .split_once('/')
        .and_then(|(p, m)| lookup(p, m))
        .or_else(|| lookup(provider, model))
}

/// DeepSeek's own API (api.deepseek.com) list prices, USD per million tokens,
/// at the standard (peak) rate; DeepSeek's off-peak hours are half price.
/// Source: api-docs.deepseek.com/quick_start/pricing (read 2026-11-13).
pub fn deepseek_official(model: &str) -> Option<Price> {
    let m = model.to_ascii_lowercase();
    let (cached, input, output) = if m.starts_with("deepseek-v4-pro") {
        (0.044, 1.32, 3.96)
    } else if m.starts_with("deepseek-flash") {
        (0.006, 0.3, 1.2)
    } else {
        return None;
    };
    Some(Price {
        input,
        output,
        cached,
        cache_write: input,
    })
}

/// The price for a run's cost report. A `deepseek` route is priced only on
/// DeepSeek's own API (the catalog, else [`deepseek_official`]); on any other
/// endpoint serving a DeepSeek model the price is unknown.
pub fn for_run(home: &Path, provider: &str, model: &str, endpoint: Option<&str>) -> Option<Price> {
    if provider == "deepseek" {
        if !endpoint.is_some_and(crate::provider::deepseek::is_official) {
            return None;
        }
        return from_catalog(home, provider, model).or_else(|| deepseek_official(model));
    }
    lookup(home, provider, model)
}

pub fn lookup(home: &Path, provider: &str, model: &str) -> Option<Price> {
    // Subscription plans: usage counts against the plan, not a token price.
    if provider == "zalthar" {
        return None;
    }
    if let Some(price) = from_catalog(home, provider, model) {
        return Some(price);
    }
    if provider != "openai" {
        return None;
    }
    let (input, output, cached) = match model.strip_prefix("openai/").unwrap_or(model) {
        "gpt-4o" => (2.5, 10.0, 1.25),
        "gpt-4o-mini" => (0.15, 0.6, 0.075),
        "gpt-4.1" => (2.0, 8.0, 0.5),
        "gpt-4.1-mini" => (0.4, 1.6, 0.1),
        "gpt-5" => (1.25, 10.0, 0.125),
        "gpt-5-mini" => (0.25, 2.0, 0.025),
        _ => return None,
    };
    Some(Price {
        input,
        output,
        cached,
        cache_write: input,
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn deepseek_is_priced_only_on_its_own_api() {
        // The catalog falls back to the user's real OpenCode cache under
        // $HOME, whose live prices would override the official table here.
        let _lock = crate::provider::sse::tests::ENV
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let user = tempfile::tempdir().unwrap();
        let old_home = std::env::var_os("HOME");
        std::env::set_var("HOME", user.path());
        struct Restore(Option<std::ffi::OsString>);
        impl Drop for Restore {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(h) => std::env::set_var("HOME", h),
                    None => std::env::remove_var("HOME"),
                }
            }
        }
        let _restore = Restore(old_home);
        let home = tempfile::tempdir().unwrap();
        let u = Usage {
            input_tokens: 1_000_000,
            cached_tokens: 500_000,
            output_tokens: 100_000,
            ..Usage::default()
        };
        let p = for_run(
            home.path(),
            "deepseek",
            "deepseek-v4-pro",
            Some("https://api.deepseek.com/anthropic/v1"),
        )
        .unwrap();
        // 0.5M miss * 1.32 + 0.5M hit * 0.044 + 0.1M out * 3.96
        assert!((p.cost(u) - (0.66 + 0.022 + 0.396)).abs() < 1e-9);
        assert!(for_run(
            home.path(),
            "deepseek",
            "deepseek-v4-pro",
            Some("https://llm.example.test/v1")
        )
        .is_none());
        assert!(for_run(
            home.path(),
            "deepseek",
            "some-other-model",
            Some("https://api.deepseek.com/v1")
        )
        .is_none());
    }
    #[test]
    fn a_fast_reply_costs_twice_the_standard_one() {
        let p = Price {
            input: 5.0,
            output: 25.0,
            cached: 0.5,
            cache_write: 6.25,
        };
        let u = Usage {
            input_tokens: 1000,
            cached_tokens: 500,
            cache_write_tokens: 200,
            output_tokens: 100,
            ..Usage::default()
        };
        let fast = Usage { fast: true, ..u };
        assert!((p.cost(fast) - 2.0 * p.cost(u)).abs() < 1e-12);
    }
    #[test]
    fn cached_input_is_not_billed_twice() {
        let p = Price {
            input: 2.0,
            output: 8.0,
            cached: 0.5,
            cache_write: 2.0,
        };
        assert_eq!(
            p.cost(Usage {
                input_tokens: 1_000_000,
                cached_tokens: 400_000,
                output_tokens: 100_000,
                ..Default::default()
            }),
            2.2
        );
        assert_eq!(
            p.cost(Usage {
                input_tokens: 10,
                cached_tokens: 20,
                output_tokens: 0,
                ..Default::default()
            }),
            0.000005
        );
    }
    #[test]
    fn cache_writes_use_their_own_rate() {
        let p = Price {
            input: 3.0,
            output: 15.0,
            cached: 0.3,
            cache_write: 3.75,
        };
        let cost = p.cost(Usage {
            input_tokens: 1_000_000,
            cached_tokens: 200_000,
            cache_write_tokens: 400_000,
            ..Default::default()
        });
        assert!(
            (cost - (0.4 * 3.0 + 0.2 * 0.3 + 0.4 * 3.75)).abs() < 1e-9,
            "{cost}"
        );
    }
    #[test]
    fn catalog_supports_provider_prefix_and_zero_prices() {
        let home = tempfile::tempdir().unwrap();
        let doc = serde_json::json!({"opencode":{"models":{"free":{"cost":{"input":0,"output":0}},"paid":{"cost":{"input":2,"output":3,"cache_read":1,"cache_write":2.5}}}}});
        std::fs::write(home.path().join("models.json"), doc.to_string()).unwrap();
        let paid = from_catalog(home.path(), "openai", "opencode/paid").unwrap();
        assert_eq!((paid.cached, paid.cache_write), (1.0, 2.5));
        let free = from_catalog(home.path(), "opencode", "free").unwrap();
        assert_eq!((free.input, free.cache_write), (0.0, 0.0));
        assert!(from_catalog(home.path(), "openai", "unknown").is_none());
    }
}
