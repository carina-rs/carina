#[cfg(target_arch = "wasm32")]
use carina_provider_mock_http::provider_secrets::SecretProvider;

#[cfg(target_arch = "wasm32")]
carina_plugin_sdk::export_provider!(SecretProvider, http, egress: []);

fn main() {}
