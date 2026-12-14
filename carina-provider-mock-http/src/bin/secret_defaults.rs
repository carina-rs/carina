#[cfg(target_arch = "wasm32")]
use carina_provider_mock_http::provider_secrets::SecretProvider;

#[cfg(target_arch = "wasm32")]
carina_plugin_sdk::export_provider!(
    SecretProvider, http, egress: [],
    credentials: {
        api_token: ["ACME_TOKEN", "ACME_TOKEN_FALLBACK"],
        opt_token: ["OPT_TOKEN"],
    },
);

fn main() {}
