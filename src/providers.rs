//! Free and low-cost cloud brains that speak the OpenAI chat-completions API.
//!
//! Each provider turns on by itself once its key is in `duet.env` (or, for keyless ones like
//! Ollama, once its id is listed in `DUET_BRAINS`). Model ids in the Brain menu look like
//! `openrouter:openrouter/free`: the part before the first `:` picks the provider, the rest is
//! sent as `model`.
//!
//! Per-provider overrides, all optional:
//! - `DUET_<ID>_URL`    full chat-completions URL
//! - `DUET_<ID>_MODELS` comma-separated model names to offer instead of the defaults

/// Built-in description of a provider.
pub struct ProviderSpec {
    pub id: &'static str,
    pub label: &'static str,
    pub url: &'static str,
    /// Environment variables checked for the API key, first one set wins.
    pub key_env: &'static [&'static str],
    pub needs_key: bool,
    /// Where a user gets a free key (shown in Setup and the README).
    pub signup: &'static str,
    /// (model, label) offered by default. Pick models with vision and tool calling.
    pub models: &'static [(&'static str, &'static str)],
    /// Cheapest model with vision, used by the work checker. Empty means the first of `models`.
    pub check_model: &'static str,
}

pub const PROVIDERS: &[ProviderSpec] = &[
    ProviderSpec {
        id: "openrouter",
        label: "OpenRouter",
        url: "https://openrouter.ai/api/v1/chat/completions",
        key_env: &["OPENROUTER_API_KEY"],
        needs_key: true,
        signup: "https://openrouter.ai/settings/keys",
        models: &[("openrouter/free", "Best free model")],
        check_model: "openrouter/free",
    },
    ProviderSpec {
        id: "gemini",
        label: "Google AI Studio",
        url: "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions",
        key_env: &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
        needs_key: true,
        signup: "https://aistudio.google.com/apikey",
        models: &[
            ("gemini-flash-latest", "Gemini Flash"),
            ("gemini-flash-lite-latest", "Gemini Flash Lite"),
        ],
        check_model: "gemini-flash-lite-latest",
    },
    ProviderSpec {
        id: "groq",
        label: "Groq",
        url: "https://api.groq.com/openai/v1/chat/completions",
        key_env: &["GROQ_API_KEY"],
        needs_key: true,
        signup: "https://console.groq.com/keys",
        models: &[("meta-llama/llama-4-scout-17b-16e-instruct", "Llama 4 Scout")],
        check_model: "meta-llama/llama-4-scout-17b-16e-instruct",
    },
    ProviderSpec {
        id: "github",
        label: "GitHub Models",
        url: "https://models.github.ai/inference/chat/completions",
        key_env: &["GITHUB_MODELS_TOKEN"],
        needs_key: true,
        signup: "https://github.com/settings/personal-access-tokens",
        models: &[("openai/gpt-4.1-mini", "GPT-4.1 mini"), ("openai/gpt-4.1", "GPT-4.1")],
        check_model: "openai/gpt-4.1-mini",
    },
    ProviderSpec {
        id: "mistral",
        label: "Mistral",
        url: "https://api.mistral.ai/v1/chat/completions",
        key_env: &["MISTRAL_API_KEY"],
        needs_key: true,
        signup: "https://console.mistral.ai/api-keys",
        models: &[("mistral-small-latest", "Mistral Small")],
        check_model: "mistral-small-latest",
    },
    ProviderSpec {
        id: "nvidia",
        label: "NVIDIA NIM",
        url: "https://integrate.api.nvidia.com/v1/chat/completions",
        key_env: &["NVIDIA_API_KEY"],
        needs_key: true,
        signup: "https://build.nvidia.com/settings/api-keys",
        models: &[("meta/llama-4-maverick-17b-128e-instruct", "Llama 4 Maverick")],
        check_model: "",
    },
    ProviderSpec {
        id: "freellmapi",
        label: "FreeLLMAPI",
        url: "http://127.0.0.1:3001/v1/chat/completions",
        key_env: &["FREELLMAPI_API_KEY"],
        needs_key: true,
        signup: "https://github.com/tashfeenahmed/freellmapi",
        models: &[("auto", "Auto router")],
        check_model: "auto",
    },
    ProviderSpec {
        id: "omniroute",
        label: "OmniRoute",
        url: "http://127.0.0.1:20128/v1/chat/completions",
        key_env: &["OMNIROUTE_API_KEY"],
        needs_key: true,
        signup: "https://github.com/diegosouzapw/OmniRoute",
        models: &[("auto", "Auto router")],
        check_model: "auto",
    },
    ProviderSpec {
        id: "ollama",
        label: "Ollama",
        url: "http://127.0.0.1:11434/v1/chat/completions",
        key_env: &["OLLAMA_API_KEY"],
        needs_key: false,
        signup: "https://ollama.com/download",
        models: &[("qwen3-vl:8b", "Qwen3-VL 8B")],
        check_model: "",
    },
    ProviderSpec {
        id: "custom",
        label: "Custom endpoint",
        url: "",
        key_env: &["DUET_CUSTOM_API_KEY"],
        needs_key: false,
        signup: "",
        models: &[],
        check_model: "",
    },
];

/// Model id of the brain that walks through every enabled provider until one answers.
pub const FREE_AUTO_ID: &str = "free:auto";

/// A provider as configured for this install.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Provider {
    pub id: String,
    pub label: String,
    pub url: String,
    pub api_key: String,
    pub signup: String,
    pub needs_key: bool,
    /// (model, label) pairs offered in the Brain menu.
    pub models: Vec<(String, String)>,
    /// Shown in the Brain menu and tried by the Free (auto) brain.
    pub enabled: bool,
    /// Model the work checker uses on this provider (`DUET_<ID>_CHECK_MODEL` overrides it).
    pub check_model: String,
}

impl Provider {
    /// Menu id of one of this provider's models.
    pub fn model_id(&self, model: &str) -> String {
        format!("{}:{model}", self.id)
    }
}

/// Read every provider's settings. `brains` is `DUET_BRAINS`: a provider listed there is enabled
/// even without a key (useful for keyless local servers).
pub fn load_providers<F>(get_env: F, brains: &[String]) -> Vec<Provider>
where
    F: Fn(&str) -> Option<String>,
{
    let get = |name: &str| -> String { get_env(name).map(|v| v.trim().to_string()).unwrap_or_default() };
    PROVIDERS
        .iter()
        .map(|spec| {
            let upper = spec.id.to_ascii_uppercase();
            let url = Some(get(&format!("DUET_{upper}_URL")))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| spec.url.to_string());
            let api_key = spec
                .key_env
                .iter()
                .map(|k| get(k))
                .find(|v| !v.is_empty())
                .unwrap_or_default();
            let models_env = get(&format!("DUET_{upper}_MODELS"));
            let models: Vec<(String, String)> = if models_env.is_empty() {
                spec.models
                    .iter()
                    .map(|(m, l)| (m.to_string(), format!("{l} · {}", spec.label)))
                    .collect()
            } else {
                models_env
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|m| (m.to_string(), format!("{m} · {}", spec.label)))
                    .collect()
            };
            let listed = brains.iter().any(|b| b == spec.id);
            let has_key = !api_key.is_empty();
            let enabled = !url.is_empty()
                && !models.is_empty()
                && (listed || has_key || (spec.id == "custom" && !get("DUET_CUSTOM_URL").is_empty()));
            let check_model = Some(get(&format!("DUET_{upper}_CHECK_MODEL")))
                .filter(|s| !s.is_empty())
                .or_else(|| Some(spec.check_model.to_string()).filter(|s| !s.is_empty()))
                .or_else(|| models.first().map(|(m, _)| m.clone()))
                .unwrap_or_default();
            Provider {
                id: spec.id.to_string(),
                label: spec.label.to_string(),
                url,
                api_key,
                signup: spec.signup.to_string(),
                needs_key: spec.needs_key,
                models,
                enabled,
                check_model,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> =
            pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        move |k| map.get(k).cloned()
    }

    #[test]
    fn providers_turn_on_with_a_key() {
        let ps = load_providers(env(&[("OPENROUTER_API_KEY", "sk-or-x")]), &[]);
        let or = ps.iter().find(|p| p.id == "openrouter").unwrap();
        assert!(or.enabled);
        assert_eq!(or.api_key, "sk-or-x");
        assert_eq!(or.model_id(&or.models[0].0), "openrouter:openrouter/free");
        assert!(!ps.iter().find(|p| p.id == "groq").unwrap().enabled);
        assert!(!ps.iter().find(|p| p.id == "custom").unwrap().enabled);
        assert_eq!(or.check_model, "openrouter/free");
    }

    #[test]
    fn check_models_are_cheap_and_overridable() {
        let ps = load_providers(
            env(&[("GEMINI_API_KEY", "g"), ("DUET_GROQ_CHECK_MODEL", "small"), ("DUET_NVIDIA_MODELS", "a,b")]),
            &[],
        );
        let get = |id: &str| ps.iter().find(|p| p.id == id).unwrap().check_model.clone();
        assert_eq!(get("gemini"), "gemini-flash-lite-latest");
        assert_eq!(get("groq"), "small");
        assert_eq!(get("nvidia"), "a");
    }

    #[test]
    fn listing_and_overrides() {
        let ps = load_providers(
            env(&[
                ("DUET_OLLAMA_MODELS", "llava, qwen3-vl:4b"),
                ("DUET_CUSTOM_URL", "http://box:9000/v1/chat/completions"),
                ("DUET_CUSTOM_MODELS", "my-model"),
            ]),
            &["ollama".to_string()],
        );
        let ol = ps.iter().find(|p| p.id == "ollama").unwrap();
        assert!(ol.enabled);
        assert_eq!(ol.models.len(), 2);
        assert_eq!(ol.models[1].0, "qwen3-vl:4b");
        let c = ps.iter().find(|p| p.id == "custom").unwrap();
        assert!(c.enabled);
        assert_eq!(c.url, "http://box:9000/v1/chat/completions");
    }
}
