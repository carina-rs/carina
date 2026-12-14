//! Component metadata for provider-declared secret environment defaults.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const CREDENTIALS_SECTION_NAME: &str = "carina:credentials";
pub const CREDENTIALS_SECTION_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CredentialDeclaration {
    pub version: u32,
    pub attributes: BTreeMap<String, CredentialAttribute>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CredentialAttribute {
    pub env: Vec<String>,
}
