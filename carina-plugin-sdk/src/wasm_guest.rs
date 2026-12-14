//! WASM guest-side helpers for the carina-provider WIT interface.
//!
//! Provides type conversion functions between WIT guest types and protocol types.
//! The `export_provider!` macro implements SDK-owned Guest traits in the
//! consumer crate and exports the adapter with SDK-owned bindings.

use carina_provider_protocol::PERSISTED_SECRET_KEY;
use carina_provider_protocol::types as proto;

#[cfg(target_arch = "wasm32")]
use carina_plugin_bindings_diagnostics::carina::provider::types as wit_types;

#[cfg(target_arch = "wasm32")]
#[doc(hidden)]
pub fn proto_to_wit_retryability(
    retryability: proto::ProviderErrorRetryability,
) -> wit_types::ErrorRetryability {
    match retryability {
        proto::ProviderErrorRetryability::Unclassified => {
            wit_types::ErrorRetryability::Unclassified
        }
        proto::ProviderErrorRetryability::Transient => wit_types::ErrorRetryability::Transient,
        proto::ProviderErrorRetryability::DependencyBlocked => {
            wit_types::ErrorRetryability::DependencyBlocked
        }
    }
}

/// Flattened transport projections. Error records preserve typed retry policy;
/// native typed causes remain in the authored values.
pub type EncodedProviderError = proto::ProviderError;
pub type EncodedPartial = proto::PartialReadDiagnostic;
pub type EncodedUpdateOutcome = proto::UpdateOutcome;

/// Flatten an authored error at the SDK transport boundary.
#[doc(hidden)]
pub fn encode_provider_error(error: crate::types::ProviderError) -> EncodedProviderError {
    #[cfg(target_arch = "wasm32")]
    {
        error.to_wire()
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        carina_core::test_utils::provider_text::NativeWireFixture::to_wire(&error)
    }
}
#[doc(hidden)]
pub fn encode_partial(diagnostic: &crate::types::PartialReadDiagnostic) -> EncodedPartial {
    #[cfg(target_arch = "wasm32")]
    {
        diagnostic.to_wire()
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        carina_core::test_utils::provider_text::NativeWireFixture::to_wire(diagnostic)
    }
}
#[doc(hidden)]
pub fn encode_create_step<T>(
    step: crate::ProtocolCreateStep<T>,
) -> proto::CreateStep<std::collections::BTreeMap<String, proto::Value>, EncodedPartial, T> {
    match step {
        proto::CreateStep::Success {
            identifier,
            attributes,
        } => proto::CreateStep::Success {
            identifier,
            attributes,
        },
        proto::CreateStep::PartialSuccess {
            identifier,
            attributes,
            diagnostic,
        } => proto::CreateStep::PartialSuccess {
            identifier,
            attributes,
            diagnostic: encode_partial(&diagnostic),
        },
        proto::CreateStep::Pending(pending) => proto::CreateStep::Pending(pending),
    }
}
#[doc(hidden)]
pub fn encode_resume_step<T>(
    step: crate::ProtocolResumeStep<T>,
) -> proto::ResumeStep<std::collections::BTreeMap<String, proto::Value>, EncodedPartial, T> {
    match step {
        proto::ResumeStep::Completed {
            identifier,
            attributes,
        } => proto::ResumeStep::Completed {
            identifier,
            attributes,
        },
        proto::ResumeStep::PartialSuccess {
            identifier,
            attributes,
            diagnostic,
        } => proto::ResumeStep::PartialSuccess {
            identifier,
            attributes,
            diagnostic: encode_partial(&diagnostic),
        },
        proto::ResumeStep::Pending(pending) => proto::ResumeStep::Pending(pending),
        proto::ResumeStep::Resent(step) => proto::ResumeStep::Resent(encode_create_step(step)),
    }
}
#[doc(hidden)]
pub fn encode_update_result(outcome: &crate::types::UpdateOutcome) -> EncodedUpdateOutcome {
    match outcome {
        crate::types::UpdateOutcome::Success { state } => EncodedUpdateOutcome::Success {
            state: state.clone(),
        },
        crate::types::UpdateOutcome::PartialSuccess { state, diagnostic } => {
            EncodedUpdateOutcome::PartialSuccess {
                state: state.clone(),
                diagnostic: encode_partial(diagnostic),
            }
        }
    }
}

/// Decode and validate a host-owned update continuation before dispatch.
#[doc(hidden)]
pub fn decode_pending_update<T: serde::de::DeserializeOwned + crate::PhasedToken>(
    token: &str,
    poll_after_secs: u32,
    host_phase: crate::PendingPhase,
) -> Result<crate::Pending<T>, serde_json::Error> {
    let pending = crate::Pending::new(serde_json::from_str::<T>(token)?, poll_after_secs);
    if crate::continuation_phase_regresses(host_phase, pending.phase()) {
        return Err(<serde_json::Error as serde::de::Error>::custom(
            "update continuation phase does not match its token",
        ));
    }
    Ok(pending)
}

/// Structural failures that can be diagnosed in a provider's const context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EgressPatternStructureError {
    Empty,
    NonAscii,
    InvalidWildcard,
    EmptyLabel,
    LabelTooLong,
    InvalidLabel,
    IpLiteral,
}

/// Return the structural error in an egress pattern, if any.
///
/// This is public because [`crate::export_provider!`] expands in the provider
/// crate. The host performs the same checks again on the untrusted section.
#[doc(hidden)]
pub const fn egress_pattern_structure_error(pattern: &str) -> Option<EgressPatternStructureError> {
    let bytes = pattern.as_bytes();
    let mut end = bytes.len();
    if end > 0 && bytes[end - 1] == b'.' {
        end -= 1;
    }
    if end == 0 {
        return Some(EgressPatternStructureError::Empty);
    }

    let mut start = 0;
    if bytes[0] == b'*' {
        if end >= 3 && bytes[1] == b'*' && bytes[2] == b'.' {
            start = 3;
        } else if end >= 2 && bytes[1] == b'.' {
            start = 2;
        } else {
            return Some(EgressPatternStructureError::InvalidWildcard);
        }
    }
    if start == end {
        return Some(EgressPatternStructureError::Empty);
    }

    let mut index = start;
    let mut label_len = 0;
    let mut label_starts_with_hyphen = false;
    let mut previous_was_hyphen = false;
    while index < end {
        let byte = bytes[index];
        if !byte.is_ascii() {
            return Some(EgressPatternStructureError::NonAscii);
        }
        if byte == b'*' {
            return Some(EgressPatternStructureError::InvalidWildcard);
        }
        if byte == b'.' {
            if label_len == 0 {
                return Some(EgressPatternStructureError::EmptyLabel);
            }
            if label_starts_with_hyphen || previous_was_hyphen {
                return Some(EgressPatternStructureError::InvalidLabel);
            }
            label_len = 0;
            label_starts_with_hyphen = false;
            previous_was_hyphen = false;
        } else {
            if !byte.is_ascii_alphanumeric() && byte != b'-' {
                return Some(EgressPatternStructureError::InvalidLabel);
            }
            if label_len == 0 {
                label_starts_with_hyphen = byte == b'-';
            }
            previous_was_hyphen = byte == b'-';
            label_len += 1;
            if label_len > 63 {
                return Some(EgressPatternStructureError::LabelTooLong);
            }
        }
        index += 1;
    }
    if label_len == 0 {
        return Some(EgressPatternStructureError::EmptyLabel);
    }
    if label_starts_with_hyphen || previous_was_hyphen {
        return Some(EgressPatternStructureError::InvalidLabel);
    }
    if ends_in_number(bytes, start, end) {
        return Some(EgressPatternStructureError::IpLiteral);
    }
    None
}

const fn ends_in_number(bytes: &[u8], start: usize, end: usize) -> bool {
    let mut label_start = end;
    while label_start > start && bytes[label_start - 1] != b'.' {
        label_start -= 1;
    }
    if label_start == end {
        return false;
    }

    let mut index = label_start;
    let mut decimal = true;
    while index < end {
        if bytes[index] < b'0' || bytes[index] > b'9' {
            decimal = false;
            break;
        }
        index += 1;
    }
    if decimal {
        return true;
    }

    if end - label_start <= 2
        || bytes[label_start] != b'0'
        || (bytes[label_start + 1] != b'x' && bytes[label_start + 1] != b'X')
    {
        return false;
    }
    index = label_start + 2;
    while index < end {
        let byte = bytes[index];
        if !((byte >= b'0' && byte <= b'9')
            || (byte >= b'a' && byte <= b'f')
            || (byte >= b'A' && byte <= b'F'))
        {
            return false;
        }
        index += 1;
    }
    true
}

/// Fail compilation when an exported HTTP provider declares an invalid shape.
#[doc(hidden)]
pub const fn assert_egress_pattern_structure(pattern: &str) {
    if egress_pattern_structure_error(pattern).is_some() {
        panic!("invalid provider egress host pattern");
    }
}

/// Copy a compile-time JSON string into the fixed-size custom-section static.
#[doc(hidden)]
pub const fn egress_json_bytes<const N: usize>(json: &str) -> [u8; N] {
    let bytes = json.as_bytes();
    if bytes.len() != N {
        panic!("invalid provider egress declaration length");
    }
    let mut output = [0; N];
    let mut index = 0;
    while index < N {
        output[index] = bytes[index];
        index += 1;
    }
    output
}

/// Visit checked normalization output; ordinary protocol values cannot carry slots.
#[doc(hidden)]
pub fn visit_normalized_resource<T>(
    resource: &crate::NormalizedResource,
    visitor: impl FnOnce(&carina_provider_protocol::normalization::NormalizationResource) -> T,
) -> T {
    visitor(&resource.resource)
}

/// Render one error chain for protocol metadata's string-only failure
/// channel. Each source is appended at most once even when a legacy outer
/// display already includes its immediate source text.
#[doc(hidden)]
pub fn render_error_chain(error: &(dyn std::error::Error + 'static)) -> String {
    let mut rendered = Vec::new();
    let mut current = Some(error);
    while let Some(error) = current {
        let text = error.to_string();
        if rendered
            .last()
            .is_none_or(|outer: &String| !outer.ends_with(&text))
        {
            rendered.push(text);
        }
        current = error.source();
    }
    rendered.join(": ")
}

/// Decode a plain WIT managed-resource identifier into the protocol's
/// validated representation before a guest provider can observe the request.
pub fn wit_to_proto_applied_identifier(
    identifier: String,
) -> Result<proto::AppliedIdentifier, proto::EmptyAppliedIdentifier> {
    proto::AppliedIdentifier::new(identifier)
}

/// Return the honest directive default for current WIT resource records.
///
/// The current protocol does not transport directives on create, poll-create,
/// resume-create, or read-data-source requests. Providers
/// therefore receive all-false directives on those paths (see carina#4151).
/// Desired normalization uses a separate record without directive fields.
/// Delete-request directives are transported separately after host resolution.
#[doc(hidden)]
pub fn protocol_20_default_resource_directives() -> proto::Directives {
    proto::Directives::default()
}

// -- JSON conversion helpers --

/// JSON-backed WIT value variant being decoded.
#[derive(Debug, Clone, Copy)]
pub enum WitValueVariant {
    FloatVal,
    StringListVal,
    ListVal,
    MapVal,
    SecretVal,
    RedactedSecretVal,
}

impl std::fmt::Display for WitValueVariant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::FloatVal => "float-val",
            Self::StringListVal => "string-list-val",
            Self::ListVal => "list-val",
            Self::MapVal => "map-val",
            Self::SecretVal => "secret-val",
            Self::RedactedSecretVal => "redacted-secret-val",
        })
    }
}

/// Failure to decode a raw scalar or JSON-backed value received from the WASM host.
///
/// The raw JSON is never retained because `secret-val` can contain plaintext
/// credentials. Syntax errors retain their structured serde source.
#[derive(Debug)]
pub struct WasmValueDecodeError {
    wit_variant: WitValueVariant,
    attribute_path: Vec<String>,
    kind: WasmValueDecodeErrorKind,
}

#[derive(Debug)]
enum WasmValueDecodeErrorKind {
    InvalidFloat(carina_provider_protocol::NonFiniteFloatError),
    InvalidJson(serde_json::Error),
    ExpectedArray,
    ExpectedObject,
    ExpectedString { index: usize },
    Null,
    UnsupportedNumber,
    MalformedPersistedSecret,
    ReservedPersistedKey,
}

impl WasmValueDecodeError {
    fn new(wit_variant: WitValueVariant, kind: WasmValueDecodeErrorKind) -> Self {
        Self {
            wit_variant,
            attribute_path: Vec::new(),
            kind,
        }
    }

    pub fn prepend_attribute(mut self, name: &str) -> Self {
        self.attribute_path.insert(0, name.to_string());
        self
    }
}

impl std::fmt::Display for WasmValueDecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "failed to decode WIT {}", self.wit_variant)?;
        if !self.attribute_path.is_empty() {
            write!(f, " attribute '{}'", self.attribute_path.join("."))?;
        }
        match &self.kind {
            WasmValueDecodeErrorKind::InvalidFloat(_) => Ok(()),
            WasmValueDecodeErrorKind::InvalidJson(error) => {
                write!(f, ": invalid JSON: {error}")
            }
            WasmValueDecodeErrorKind::ExpectedArray => f.write_str(": expected a JSON array"),
            WasmValueDecodeErrorKind::ExpectedObject => f.write_str(": expected a JSON object"),
            WasmValueDecodeErrorKind::ExpectedString { index } => {
                write!(f, ": expected a JSON string at array index {index}")
            }
            WasmValueDecodeErrorKind::Null => {
                f.write_str(": JSON null is not supported by the value protocol")
            }
            WasmValueDecodeErrorKind::UnsupportedNumber => {
                f.write_str(": JSON number cannot be represented by the value protocol")
            }
            WasmValueDecodeErrorKind::MalformedPersistedSecret => {
                f.write_str(": malformed persisted redacted-secret tag")
            }
            WasmValueDecodeErrorKind::ReservedPersistedKey => {
                f.write_str(": unescaped reserved persisted-state object key")
            }
        }
    }
}

impl std::error::Error for WasmValueDecodeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match &self.kind {
            WasmValueDecodeErrorKind::InvalidFloat(source) => Some(source),
            WasmValueDecodeErrorKind::InvalidJson(_source) => None,
            WasmValueDecodeErrorKind::ExpectedArray
            | WasmValueDecodeErrorKind::ExpectedObject
            | WasmValueDecodeErrorKind::ExpectedString { index: _ }
            | WasmValueDecodeErrorKind::Null
            | WasmValueDecodeErrorKind::UnsupportedNumber
            | WasmValueDecodeErrorKind::MalformedPersistedSecret
            | WasmValueDecodeErrorKind::ReservedPersistedKey => None,
        }
    }
}

#[doc(hidden)]
pub fn decode_float(
    value: f64,
) -> Result<carina_provider_protocol::FiniteF64, WasmValueDecodeError> {
    carina_provider_protocol::FiniteF64::new(value).map_err(|source| {
        WasmValueDecodeError::new(
            WitValueVariant::FloatVal,
            WasmValueDecodeErrorKind::InvalidFloat(source),
        )
    })
}

fn json_to_proto_value_for_variant(
    v: serde_json::Value,
    wit_variant: WitValueVariant,
) -> Result<proto::Value, WasmValueDecodeError> {
    match v {
        serde_json::Value::Bool(b) => Ok(proto::Value::Bool(b)),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(proto::Value::Int(i))
            } else if let Some(f) = n.as_f64() {
                Ok(proto::Value::Float(
                    carina_provider_protocol::FiniteF64::new(f).map_err(|source| {
                        WasmValueDecodeError::new(
                            wit_variant,
                            WasmValueDecodeErrorKind::InvalidFloat(source),
                        )
                    })?,
                ))
            } else {
                Err(WasmValueDecodeError::new(
                    wit_variant,
                    WasmValueDecodeErrorKind::UnsupportedNumber,
                ))
            }
        }
        serde_json::Value::String(s) => Ok(proto::Value::String(s)),
        serde_json::Value::Array(items) => {
            let items = items
                .into_iter()
                .map(|item| json_to_proto_value_for_variant(item, wit_variant))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(proto::Value::List(items))
        }
        serde_json::Value::Object(entries) => {
            let entries = entries
                .into_iter()
                .map(|(key, value)| {
                    json_to_proto_value_for_variant(value, wit_variant)
                        .map(|value| (key.clone(), value))
                        .map_err(|error| error.prepend_attribute(&key))
                })
                .collect::<Result<std::collections::BTreeMap<_, _>, _>>()?;
            Ok(proto::Value::Map(entries))
        }
        serde_json::Value::Null => Err(WasmValueDecodeError::new(
            wit_variant,
            WasmValueDecodeErrorKind::Null,
        )),
    }
}

fn json_to_proto_persisted_value_for_variant(
    v: serde_json::Value,
    wit_variant: WitValueVariant,
) -> Result<proto::PersistedValue, WasmValueDecodeError> {
    match v {
        serde_json::Value::Bool(value) => Ok(proto::PersistedValue::Bool(value)),
        serde_json::Value::Number(value) => {
            if let Some(value) = value.as_i64() {
                Ok(proto::PersistedValue::Int(value))
            } else if let Some(value) = value.as_f64() {
                Ok(proto::PersistedValue::Float(
                    carina_provider_protocol::FiniteF64::new(value).map_err(|source| {
                        WasmValueDecodeError::new(
                            wit_variant,
                            WasmValueDecodeErrorKind::InvalidFloat(source),
                        )
                    })?,
                ))
            } else {
                Err(WasmValueDecodeError::new(
                    wit_variant,
                    WasmValueDecodeErrorKind::UnsupportedNumber,
                ))
            }
        }
        serde_json::Value::String(value) => Ok(proto::PersistedValue::String(value)),
        serde_json::Value::Array(values) => values
            .into_iter()
            .map(|value| json_to_proto_persisted_value_for_variant(value, wit_variant))
            .collect::<Result<Vec<_>, _>>()
            .map(proto::PersistedValue::List),
        serde_json::Value::Object(entries) => {
            if entries.contains_key(PERSISTED_SECRET_KEY) {
                if entries.len() != 1 {
                    return Err(WasmValueDecodeError::new(
                        wit_variant,
                        WasmValueDecodeErrorKind::MalformedPersistedSecret,
                    ));
                }
                let Some(serde_json::Value::String(digest)) = entries.get(PERSISTED_SECRET_KEY)
                else {
                    return Err(WasmValueDecodeError::new(
                        wit_variant,
                        WasmValueDecodeErrorKind::MalformedPersistedSecret,
                    ));
                };
                return Ok(proto::PersistedValue::RedactedSecret(digest.clone()));
            }
            let entries = entries
                .into_iter()
                .map(|(key, value)| {
                    let decoded_key = if let Some(key) = key.strip_prefix("$$") {
                        format!("${key}")
                    } else if key.starts_with('$') {
                        return Err(WasmValueDecodeError::new(
                            wit_variant,
                            WasmValueDecodeErrorKind::ReservedPersistedKey,
                        )
                        .prepend_attribute(&key));
                    } else {
                        key.clone()
                    };
                    json_to_proto_persisted_value_for_variant(value, wit_variant)
                        .map(|value| (decoded_key, value))
                        .map_err(|error| error.prepend_attribute(&key))
                })
                .collect::<Result<std::collections::BTreeMap<_, _>, _>>()?;
            Ok(proto::PersistedValue::Map(entries))
        }
        serde_json::Value::Null => Err(WasmValueDecodeError::new(
            wit_variant,
            WasmValueDecodeErrorKind::Null,
        )),
    }
}

pub fn decode_string_list_val(json: &str) -> Result<proto::Value, WasmValueDecodeError> {
    let value: serde_json::Value = serde_json::from_str(json).map_err(|source| {
        WasmValueDecodeError::new(
            WitValueVariant::StringListVal,
            WasmValueDecodeErrorKind::InvalidJson(source),
        )
    })?;
    let serde_json::Value::Array(items) = value else {
        return Err(WasmValueDecodeError::new(
            WitValueVariant::StringListVal,
            WasmValueDecodeErrorKind::ExpectedArray,
        ));
    };
    let items = items
        .into_iter()
        .enumerate()
        .map(|(index, item)| match item {
            serde_json::Value::String(item) => Ok(item),
            _ => Err(WasmValueDecodeError::new(
                WitValueVariant::StringListVal,
                WasmValueDecodeErrorKind::ExpectedString { index },
            )),
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(proto::Value::StringList(items))
}

pub fn decode_list_val(json: &str) -> Result<proto::Value, WasmValueDecodeError> {
    let value: serde_json::Value = serde_json::from_str(json).map_err(|source| {
        WasmValueDecodeError::new(
            WitValueVariant::ListVal,
            WasmValueDecodeErrorKind::InvalidJson(source),
        )
    })?;
    if !value.is_array() {
        return Err(WasmValueDecodeError::new(
            WitValueVariant::ListVal,
            WasmValueDecodeErrorKind::ExpectedArray,
        ));
    }
    json_to_proto_value_for_variant(value, WitValueVariant::ListVal)
}

pub fn decode_map_val(json: &str) -> Result<proto::Value, WasmValueDecodeError> {
    let value: serde_json::Value = serde_json::from_str(json).map_err(|source| {
        WasmValueDecodeError::new(
            WitValueVariant::MapVal,
            WasmValueDecodeErrorKind::InvalidJson(source),
        )
    })?;
    if !value.is_object() {
        return Err(WasmValueDecodeError::new(
            WitValueVariant::MapVal,
            WasmValueDecodeErrorKind::ExpectedObject,
        ));
    }
    json_to_proto_value_for_variant(value, WitValueVariant::MapVal)
}

pub fn decode_secret_val(json: &str) -> Result<proto::Value, WasmValueDecodeError> {
    let inner = serde_json::from_str(json).map_err(|source| {
        WasmValueDecodeError::new(
            WitValueVariant::SecretVal,
            WasmValueDecodeErrorKind::InvalidJson(source),
        )
    })?;
    json_to_proto_value_for_variant(inner, WitValueVariant::SecretVal)
}

pub fn decode_persisted_string_list_val(
    json: &str,
) -> Result<proto::PersistedValue, WasmValueDecodeError> {
    decode_string_list_val(json).map(proto::PersistedValue::from)
}

pub fn decode_persisted_list_val(
    json: &str,
) -> Result<proto::PersistedValue, WasmValueDecodeError> {
    let value: serde_json::Value = serde_json::from_str(json).map_err(|source| {
        WasmValueDecodeError::new(
            WitValueVariant::ListVal,
            WasmValueDecodeErrorKind::InvalidJson(source),
        )
    })?;
    if !value.is_array() {
        return Err(WasmValueDecodeError::new(
            WitValueVariant::ListVal,
            WasmValueDecodeErrorKind::ExpectedArray,
        ));
    }
    json_to_proto_persisted_value_for_variant(value, WitValueVariant::ListVal)
}

pub fn decode_persisted_map_val(json: &str) -> Result<proto::PersistedValue, WasmValueDecodeError> {
    let value: serde_json::Value = serde_json::from_str(json).map_err(|source| {
        WasmValueDecodeError::new(
            WitValueVariant::MapVal,
            WasmValueDecodeErrorKind::InvalidJson(source),
        )
    })?;
    if !value.is_object() {
        return Err(WasmValueDecodeError::new(
            WitValueVariant::MapVal,
            WasmValueDecodeErrorKind::ExpectedObject,
        ));
    }
    json_to_proto_persisted_value_for_variant(value, WitValueVariant::MapVal)
}

pub fn decode_redacted_secret_val(digest: &str) -> proto::PersistedValue {
    proto::PersistedValue::RedactedSecret(digest.to_string())
}

/// Render a decode error for boundaries that cannot transport a typed error.
pub fn format_wasm_value_decode_error(error: &WasmValueDecodeError) -> String {
    render_error_chain(error)
}

pub fn proto_value_to_json(v: &proto::Value) -> serde_json::Value {
    match v {
        proto::Value::Bool(value) => (*value).into(),
        proto::Value::Int(value) => (*value).into(),
        proto::Value::Float(value) => serde_json::Value::Number(value.to_json_number()),
        proto::Value::String(value) => value.clone().into(),
        proto::Value::StringList(values) => {
            serde_json::Value::Array(values.iter().cloned().map(Into::into).collect())
        }
        proto::Value::List(values) => {
            serde_json::Value::Array(values.iter().map(proto_value_to_json).collect())
        }
        proto::Value::Map(values) => serde_json::Value::Object(
            values
                .iter()
                .map(|(key, value)| (key.clone(), proto_value_to_json(value)))
                .collect(),
        ),
    }
}

pub fn proto_persisted_value_to_json(v: &proto::PersistedValue) -> serde_json::Value {
    match v {
        proto::PersistedValue::Bool(value) => (*value).into(),
        proto::PersistedValue::Int(value) => (*value).into(),
        proto::PersistedValue::Float(value) => serde_json::Value::Number(value.to_json_number()),
        proto::PersistedValue::String(value) => value.clone().into(),
        proto::PersistedValue::RedactedSecret(digest) => {
            serde_json::json!({ PERSISTED_SECRET_KEY: digest })
        }
        proto::PersistedValue::StringList(values) => {
            serde_json::Value::Array(values.iter().cloned().map(Into::into).collect())
        }
        proto::PersistedValue::List(values) => {
            serde_json::Value::Array(values.iter().map(proto_persisted_value_to_json).collect())
        }
        proto::PersistedValue::Map(values) => serde_json::Value::Object(
            values
                .iter()
                .map(|(key, value)| {
                    let key = if key.starts_with('$') {
                        format!("${key}")
                    } else {
                        key.clone()
                    };
                    (key, proto_persisted_value_to_json(value))
                })
                .collect(),
        ),
    }
}

/// Parse a ResourceId string (provider.resource_type.identity) into a proto::ResourceId.
///
/// Delegates to `crate::parse_resource_id_string` which is available on all targets.
pub fn parse_resource_id_string(key: &str) -> crate::types::ResourceId {
    crate::parse_resource_id_string(key)
}

#[doc(hidden)]
#[macro_export]
macro_rules! __carina_egress_json {
    () => {
        "{\"version\":1,\"hosts\":[]}"
    };
    ($first:literal $(, $rest:literal)* $(,)?) => {
        concat!(
            "{\"version\":1,\"hosts\":[\"",
            $first,
            "\""
            $(, ",\"", $rest, "\"")*,
            "]}"
        )
    };
}

/// Macro to export a `CarinaProvider` implementation as a WASM component.
///
/// This macro implements the SDK-owned Guest trait for a consumer-local adapter
/// that bridges to CarinaProvider. The SDK owns the WIT and binding generator;
/// consumers need neither WIT files nor a wit-bindgen dependency.
///
/// Usage:
/// ```ignore
/// // Non-HTTP provider (e.g., MockProvider)
/// #[cfg(target_arch = "wasm32")]
/// carina_plugin_sdk::export_provider!(MyProvider);
///
/// // Generic HTTP-capable provider
/// #[cfg(target_arch = "wasm32")]
/// carina_plugin_sdk::export_provider!(
///     MyProvider,
///     http,
///     egress: ["**.amazonaws.com", "**.amazonaws.com.cn"],
/// );
///
/// // AWS-kind provider with host-resolved credentials and HTTP
/// #[cfg(target_arch = "wasm32")]
/// carina_plugin_sdk::export_provider!(
///     MyProvider,
///     aws,
///     egress: ["**.amazonaws.com", "**.amazonaws.com.cn"],
/// );
/// ```
#[macro_export]
macro_rules! export_provider {
    ($provider_type:ty, credentials: { $($attribute:ident: [$($variable:literal),* $(,)?]),* $(,)? } $(,)?) => {
        $crate::__carina_credentials_section!($($attribute: [$($variable),*]),*);
        $crate::export_provider!(@internal $provider_type, provider);
    };
    ($provider_type:ty, $world:ident, egress: [$($host:literal),* $(,)?], credentials: { $($attribute:ident: [$($variable:literal),* $(,)?]),* $(,)? } $(,)?) => {
        $crate::__carina_credentials_section!($($attribute: [$($variable),*]),*);
        $crate::export_provider!($provider_type, $world, egress: [$($host),*]);
    };
    ($provider_type:ty) => {
        $crate::export_provider!(@internal $provider_type, provider);
    };
    ($provider_type:ty, http, egress: [$($host:literal),* $(,)?] $(,)?) => {
        const _: () = {
            $(
                $crate::wasm_guest::assert_egress_pattern_structure($host);
            )*
        };

        #[used]
        #[unsafe(link_section = "carina:egress")]
        static __CARINA_EGRESS_DECLARATION: [u8; $crate::__carina_egress_json!($($host),*).len()] =
            $crate::wasm_guest::egress_json_bytes($crate::__carina_egress_json!($($host),*));

        $crate::export_provider!(@internal $provider_type, http);
    };
    ($provider_type:ty, aws, egress: [$($host:literal),* $(,)?] $(,)?) => {
        const _: () = {
            $(
                $crate::wasm_guest::assert_egress_pattern_structure($host);
            )*
        };

        #[used]
        #[unsafe(link_section = "carina:egress")]
        static __CARINA_EGRESS_DECLARATION: [u8; $crate::__carina_egress_json!($($host),*).len()] =
            $crate::wasm_guest::egress_json_bytes($crate::__carina_egress_json!($($host),*));

            // Keep the AWS-world import in the component even when the
            // provider never calls it. The host uses the import itself as the
            // type-safe proof that an AWS-kind provider selected this world.
            #[used]
            static __CARINA_AWS_CREDENTIALS_IMPORT: fn() =
                __carina_keep_aws_credentials_import;

            fn __carina_keep_aws_credentials_import() {
                let _ = $crate::aws_credentials::current();
            }
        $crate::export_provider!(@internal $provider_type, aws);
    };
    (@internal $provider_type:ty, $world:ident) => {
        mod __carina_wasm_guest {
            use super::*;
            use $crate::protocol::types as proto;
            use $crate::wasm_guest as helpers;
            use std::collections::{BTreeMap, HashMap};

            use $crate::__private::$world as wit_types;

            fn get_provider() -> &'static ::std::sync::Mutex<$provider_type> {
                static PROVIDER: ::std::sync::OnceLock<::std::sync::Mutex<$provider_type>> =
                    ::std::sync::OnceLock::new();
                PROVIDER.get_or_init(|| ::std::sync::Mutex::new(<$provider_type>::default()))
            }

            fn get_provider_schema_cache() -> Result<
                &'static $crate::ProviderSchemaCache,
                &'static $crate::core::schema::ProviderSchemaValidationError,
            > {
                static CACHE: ::std::sync::OnceLock<Result<
                    $crate::ProviderSchemaCache,
                    $crate::core::schema::ProviderSchemaValidationError,
                >> = ::std::sync::OnceLock::new();
                CACHE.get_or_init(|| {
                    let provider = get_provider().lock().unwrap();
                    $crate::ProviderSchemaCache::from_provider(&*provider)
                })
                .as_ref()
            }

            fn schema_metadata_error_json(
                operation: &str,
                error: &(dyn ::std::error::Error + 'static),
            ) -> String {
                // Protocol v21 metadata exports return a bare string rather
                // than `result`. A JSON string is deliberately the wrong
                // top-level shape for both schema records and config maps, so
                // the host reports its normal typed schema-decode failure
                // without trapping the guest.
                serde_json::Value::String(format!(
                    "{operation}: {}",
                    helpers::render_error_chain(error)
                ))
                .to_string()
            }

            // -- WIT <-> proto conversion functions --
            // These bridge the selected SDK-owned world to protocol types.

            fn wit_to_proto_resource_id(id: &wit_types::ResourceId) -> proto::ResourceId {
                proto::ResourceId {
                    provider: id.provider.clone(),
                    resource_type: id.resource_type.clone(),
                    identity: id.identity.clone(),
                }
            }

            fn wit_to_proto_type_identity(
                ty: &wit_types::TypeIdentity,
            ) -> proto::TypeIdentity {
                proto::TypeIdentity {
                    provider: ty.provider.clone(),
                    segments: ty.segments.clone(),
                    kind: ty.kind.clone(),
                }
            }

            fn proto_to_wit_resource_id(id: &proto::ResourceId) -> wit_types::ResourceId {
                wit_types::ResourceId {
                    provider: id.provider.clone(),
                    resource_type: id.resource_type.clone(),
                    identity: id.identity.clone(),
                }
            }

            fn wit_to_proto_value(
                v: &wit_types::Value,
            ) -> Result<proto::Value, helpers::WasmValueDecodeError> {
                match v {
                    wit_types::Value::BoolVal(b) => Ok(proto::Value::Bool(*b)),
                    wit_types::Value::IntVal(i) => Ok(proto::Value::Int(*i)),
                    wit_types::Value::FloatVal(f) => Ok(proto::Value::Float(helpers::decode_float(*f)?)),
                    wit_types::Value::StrVal(s) => Ok(proto::Value::String(s.clone())),
                    wit_types::Value::StringListVal(json) => helpers::decode_string_list_val(json),
                    wit_types::Value::ListVal(json) => helpers::decode_list_val(json),
                    wit_types::Value::MapVal(json) => helpers::decode_map_val(json),
                    // Desired-state `normalize_desired` round trips are
                    // structural and use the separate DesiredValue type.
                    // CRUD inputs decode the inner JSON into an ordinary
                    // provider value because
                    // `proto::Value` has no `Secret` arm. Malformed or null
                    // payloads remain boundary errors. Providers MUST NOT log
                    // or persist the plaintext.
                    wit_types::Value::SecretVal(json) => helpers::decode_secret_val(json),
                }
            }

            fn wit_to_proto_persisted_value(
                v: &wit_types::PersistedValue,
            ) -> Result<proto::PersistedValue, helpers::WasmValueDecodeError> {
                match v {
                    wit_types::PersistedValue::BoolVal(value) => {
                        Ok(proto::PersistedValue::Bool(*value))
                    }
                    wit_types::PersistedValue::IntVal(value) => {
                        Ok(proto::PersistedValue::Int(*value))
                    }
                    wit_types::PersistedValue::FloatVal(value) => {
                        Ok(proto::PersistedValue::Float(helpers::decode_float(*value)?))
                    }
                    wit_types::PersistedValue::StrVal(value) => {
                        Ok(proto::PersistedValue::String(value.clone()))
                    }
                    wit_types::PersistedValue::RedactedSecretVal(digest) => {
                        Ok(helpers::decode_redacted_secret_val(digest))
                    }
                    wit_types::PersistedValue::StringListVal(json) => {
                        helpers::decode_persisted_string_list_val(json)
                    }
                    wit_types::PersistedValue::ListVal(json) => {
                        helpers::decode_persisted_list_val(json)
                    }
                    wit_types::PersistedValue::MapVal(json) => {
                        helpers::decode_persisted_map_val(json)
                    }
                }
            }

            fn proto_to_wit_value(
                v: &proto::Value,
            ) -> wit_types::Value {
                match v {
                    proto::Value::Bool(b) => wit_types::Value::BoolVal(*b),
                    proto::Value::Int(i) => wit_types::Value::IntVal(*i),
                    proto::Value::Float(f) => wit_types::Value::FloatVal(f.get()),
                    proto::Value::String(s) => wit_types::Value::StrVal(s.clone()),
                    proto::Value::StringList(items) => {
                        wit_types::Value::StringListVal(serde_json::to_string(items).unwrap())
                    }
                    proto::Value::List(_) => {
                        let json = helpers::proto_value_to_json(v);
                        wit_types::Value::ListVal(serde_json::to_string(&json).unwrap())
                    }
                    proto::Value::Map(_) => {
                        let json = helpers::proto_value_to_json(v);
                        wit_types::Value::MapVal(serde_json::to_string(&json).unwrap())
                    }
                }
            }

            fn proto_to_wit_persisted_value(
                v: &proto::PersistedValue,
            ) -> wit_types::PersistedValue {
                match v {
                    proto::PersistedValue::Bool(value) => {
                        wit_types::PersistedValue::BoolVal(*value)
                    }
                    proto::PersistedValue::Int(value) => {
                        wit_types::PersistedValue::IntVal(*value)
                    }
                    proto::PersistedValue::Float(value) => {
                        wit_types::PersistedValue::FloatVal(value.get())
                    }
                    proto::PersistedValue::String(value) => {
                        wit_types::PersistedValue::StrVal(value.clone())
                    }
                    proto::PersistedValue::RedactedSecret(digest) => {
                        wit_types::PersistedValue::RedactedSecretVal(digest.clone())
                    }
                    proto::PersistedValue::StringList(values) => {
                        wit_types::PersistedValue::StringListVal(
                            serde_json::to_string(values).unwrap(),
                        )
                    }
                    proto::PersistedValue::List(_) => {
                        let json = helpers::proto_persisted_value_to_json(v);
                        wit_types::PersistedValue::ListVal(serde_json::to_string(&json).unwrap())
                    }
                    proto::PersistedValue::Map(_) => {
                        let json = helpers::proto_persisted_value_to_json(v);
                        wit_types::PersistedValue::MapVal(serde_json::to_string(&json).unwrap())
                    }
                }
            }

            fn wit_to_proto_value_map(
                entries: &[(String, wit_types::Value)],
            ) -> Result<BTreeMap<String, proto::Value>, helpers::WasmValueDecodeError> {
                entries
                    .iter()
                    .map(|(key, value): &(String, wit_types::Value)| {
                        wit_to_proto_value(value)
                            .map(|value| (key.clone(), value))
                            .map_err(|error| error.prepend_attribute(key))
                    })
                    .collect()
            }

            fn wit_to_proto_persisted_value_map(
                entries: &[(String, wit_types::PersistedValue)],
            ) -> Result<BTreeMap<String, proto::PersistedValue>, helpers::WasmValueDecodeError> {
                entries
                    .iter()
                    .map(|(key, value)| {
                        wit_to_proto_persisted_value(value)
                            .map(|value| (key.clone(), value))
                            .map_err(|error| error.prepend_attribute(key))
                    })
                    .collect()
            }

            fn proto_to_wit_value_map(
                map: &BTreeMap<String, proto::Value>,
            ) -> Vec<(String, wit_types::Value)> {
                map.iter()
                    .map(|(key, value)| (key.clone(), proto_to_wit_value(value)))
                    .collect()
            }

            fn proto_to_wit_persisted_value_map(
                map: &BTreeMap<String, proto::PersistedValue>,
            ) -> Vec<(String, wit_types::PersistedValue)> {
                map.iter()
                    .map(|(key, value)| (key.clone(), proto_to_wit_persisted_value(value)))
                    .collect()
            }

            fn wit_to_proto_state(
                id: &proto::ResourceId,
                state: &wit_types::State,
            ) -> Result<proto::State, helpers::WasmValueDecodeError> {
                Ok(proto::State {
                    id: id.clone(),
                    identifier: state.identifier.clone(),
                    attributes: wit_to_proto_value_map(&state.attributes)?,
                    exists: state.exists,
                })
            }

            fn wit_to_proto_persisted_state(
                id: &proto::ResourceId,
                state: &wit_types::PersistedState,
            ) -> Result<proto::PersistedState, helpers::WasmValueDecodeError> {
                Ok(proto::PersistedState {
                    id: id.clone(),
                    identifier: state.identifier.clone(),
                    attributes: wit_to_proto_persisted_value_map(&state.attributes)?,
                    exists: state.exists,
                })
            }

            fn proto_to_wit_state(
                state: &proto::State,
            ) -> wit_types::State {
                wit_types::State {
                    identifier: state.identifier.clone(),
                    attributes: proto_to_wit_value_map(&state.attributes),
                    exists: state.exists,
                }
            }

            fn proto_to_wit_persisted_state(
                state: &proto::PersistedState,
            ) -> wit_types::PersistedState {
                wit_types::PersistedState {
                    identifier: state.identifier.clone(),
                    attributes: proto_to_wit_persisted_value_map(&state.attributes),
                    exists: state.exists,
                }
            }

            fn proto_to_wit_applied_state(
                state: &proto::AppliedState,
            ) -> wit_types::AppliedState {
                let proto::AppliedState {
                    id: _protocol_id,
                    identifier,
                    attributes,
                } = state;
                wit_types::AppliedState {
                    identifier: identifier.as_str().to_string(),
                    attributes: proto_to_wit_value_map(attributes),
                }
            }

            fn proto_to_wit_read_outcome(
                outcome: &proto::ReadOutcome,
            ) -> wit_types::ReadOutcome {
                match outcome {
                    proto::ReadOutcome::NotFound { id: _protocol_id } => {
                        wit_types::ReadOutcome::NotFound
                    }
                    proto::ReadOutcome::Found { state } => {
                        wit_types::ReadOutcome::Found(proto_to_wit_applied_state(state))
                    }
                }
            }

            fn proto_to_wit_applied_persisted_state(
                state: &proto::AppliedPersistedState,
            ) -> wit_types::AppliedPersistedState {
                let proto::AppliedPersistedState {
                    id: _protocol_id,
                    identifier,
                    attributes,
                } = state;
                wit_types::AppliedPersistedState {
                    identifier: identifier.as_str().to_string(),
                    attributes: proto_to_wit_persisted_value_map(attributes),
                }
            }

            fn proto_to_wit_update_outcome(
                outcome: &$crate::types::UpdateOutcome,
            ) -> wit_types::UpdateOutcome {
                let outcome = $crate::wasm_guest::encode_update_result(outcome);
                match &outcome {
                    helpers::EncodedUpdateOutcome::Success { state } => {
                        wit_types::UpdateOutcome::Success(proto_to_wit_applied_persisted_state(
                            state,
                        ))
                    }
                    helpers::EncodedUpdateOutcome::PartialSuccess { state, diagnostic } => {
                        wit_types::UpdateOutcome::PartialSuccess(
                            wit_types::UpdatePartialSuccess {
                                state: proto_to_wit_applied_persisted_state(state),
                                diagnostic: proto_to_wit_partial_read_diagnostic(diagnostic.clone()),
                            },
                        )
                    }
                }
            }

            fn sdk_to_wit_pending<T: serde::Serialize + $crate::PhasedToken>(
                pending: &$crate::Pending<T>,
            ) -> Result<wit_types::PendingUpdate, serde_json::Error> {
                Ok(wit_types::PendingUpdate {
                    operation: wit_types::PendingOperation {
                        token: serde_json::to_string(&pending.token)?,
                        poll_after_secs: pending.poll_after_secs,
                    },
                    phase: proto_to_wit_pending_phase(pending.phase()),
                })
            }

            fn wit_to_sdk_pending<T: serde::de::DeserializeOwned + $crate::PhasedToken>(
                pending: wit_types::PendingUpdate,
            ) -> Result<$crate::Pending<T>, serde_json::Error> {
                helpers::decode_pending_update(
                    &pending.operation.token,
                    pending.operation.poll_after_secs,
                    wit_to_proto_pending_phase(pending.phase),
                )
            }

            fn sdk_to_wit_pending_delete<T: serde::Serialize>(
                pending: &$crate::PendingDelete<T>,
            ) -> Result<wit_types::PendingDelete, serde_json::Error> {
                Ok(wit_types::PendingDelete {
                    token: serde_json::to_string(&pending.token)?,
                    poll_after_secs: pending.poll_after_secs,
                })
            }

            fn wit_to_sdk_pending_delete<T: serde::de::DeserializeOwned>(
                pending: wit_types::PendingDelete,
            ) -> Result<$crate::PendingDelete<T>, serde_json::Error> {
                Ok($crate::PendingDelete::new(
                    serde_json::from_str(&pending.token)?,
                    pending.poll_after_secs,
                ))
            }

            fn proto_to_wit_pending_phase(
                phase: $crate::PendingPhase,
            ) -> wit_types::PendingPhase {
                match phase {
                    $crate::PendingPhase::Operation => wit_types::PendingPhase::Operation,
                    $crate::PendingPhase::ReadBack => wit_types::PendingPhase::ReadBack,
                }
            }

            fn wit_to_proto_pending_phase(
                phase: wit_types::PendingPhase,
            ) -> $crate::PendingPhase {
                match phase {
                    wit_types::PendingPhase::Operation => $crate::PendingPhase::Operation,
                    wit_types::PendingPhase::ReadBack => $crate::PendingPhase::ReadBack,
                }
            }

            fn wit_to_sdk_poll_request(request: wit_types::PollRequest) -> $crate::PollRequest {
                let finality = match request.finality {
                    wit_types::PollFinality::Continue => $crate::PollFinality::Continue,
                    wit_types::PollFinality::FinalAttempt => {
                        $crate::PollFinality::FinalAttempt
                    }
                };
                $crate::PollRequest { finality }
            }

            fn proto_to_wit_sent(sent: &proto::Sent) -> wit_types::SentAttributes {
                match sent {
                    proto::Sent::AllRequestAttributes => wit_types::SentAttributes::All,
                    proto::Sent::Only(attributes) => {
                        wit_types::SentAttributes::Only(attributes.iter().cloned().collect())
                    }
                }
            }

            fn wit_to_proto_sent(sent: wit_types::SentAttributes) -> proto::Sent {
                match sent {
                    wit_types::SentAttributes::All => proto::Sent::AllRequestAttributes,
                    wit_types::SentAttributes::Only(attributes) => {
                        proto::Sent::only(attributes)
                    }
                }
            }

            fn proto_to_wit_partial_read_diagnostic(
                diagnostic: helpers::EncodedPartial,
            ) -> wit_types::PartialReadDiagnostic {
                let proto::PartialReadDiagnostic {
                    reason,
                    missing_attributes,
                } = diagnostic;
                wit_types::PartialReadDiagnostic {
                    reason,
                    missing_attributes,
                }
            }

            fn proto_to_wit_reference_scope(
                scope: proto::ReferenceScope,
            ) -> wit_types::ReferenceScope {
                match scope {
                    proto::ReferenceScope::Available(values) => wit_types::ReferenceScope::Available(
                        wit_types::ReferenceScopeValues {
                            partition: values.partition().to_string(),
                            region: values.region().to_string(),
                            account: values.account().to_string(),
                        },
                    ),
                    proto::ReferenceScope::Unavailable => wit_types::ReferenceScope::Unavailable,
                }
            }

            fn proto_to_wit_created_state(
                identifier: proto::AppliedIdentifier,
                attributes: BTreeMap<String, proto::Value>,
            ) -> wit_types::AppliedState {
                wit_types::AppliedState {
                    identifier: identifier.into_inner(),
                    attributes: proto_to_wit_value_map(&attributes),
                }
            }

            fn proto_to_wit_create_progress(progress: proto::CreateProgress) -> wit_types::CreateProgress {
                match progress {
                    proto::CreateProgress::Operating { identifier } => wit_types::CreateProgress::Operating(
                        identifier.map(proto::AppliedIdentifier::into_inner),
                    ),
                    proto::CreateProgress::ReadingBack { identifier } => {
                        wit_types::CreateProgress::ReadingBack(identifier.into_inner())
                    }
                }
            }

            fn wit_create_identifier(progress: wit_types::CreateProgress) -> Option<String> {
                match progress {
                    wit_types::CreateProgress::Operating(identifier) => identifier,
                    wit_types::CreateProgress::ReadingBack(identifier) => Some(identifier),
                }
            }

            enum CreateStepEncodeFailure {
                /// A dispatched continuation failed token encoding. An
                /// initial create without an identifier must trap so the host
                /// classifies its per-call egress record; a poll can instead
                /// reuse its last decodable token. Once an identifier exists,
                /// the failure becomes `IdentifierReported` plus `ReadFailed`.
                PendingToken {
                    progress: wit_types::CreateProgress,
                    sent: wit_types::SentAttributes,
                    poll_after_secs: u32,
                    error: wit_types::ProviderError,
                },
            }

            impl CreateStepEncodeFailure {
                fn into_create_verdict(self) -> wit_types::CreateVerdict {
                    match self {
                        Self::PendingToken {
                            progress,
                            sent,
                            poll_after_secs: _poll_after_secs,
                            error,
                        } => match wit_create_identifier(progress) {
                            Some(identifier) => {
                                wit_types::CreateVerdict::IdentifierReported(wit_types::CreateIdentified {
                                    identifier,
                                    read: wit_types::Observation::ReadFailed(error.clone()),
                                    sent,
                                    error,
                                })
                            }
                            None => panic!(
                                "WASM boundary failed to encode a dispatched create continuation token without an identifier; refusing to report the create as not created"
                            ),
                        },
                    }
                }

                fn into_poll_verdict(
                    self,
                    previous: wit_types::PendingCreate,
                ) -> wit_types::PollVerdict {
                    match self {
                        Self::PendingToken {
                            progress,
                            sent,
                            poll_after_secs,
                            error,
                        } => {
                            let wit_types::PendingCreate {
                                operation,
                                progress: _previous_progress,
                                sent: _previous_sent,
                            } = previous;
                            let wit_types::PendingOperation {
                                token,
                                poll_after_secs: _previous_poll_after_secs,
                            } = operation;
                            wit_types::PollVerdict::InFlight(wit_types::CreateInFlight {
                                pending: wit_types::PendingCreate {
                                    operation: wit_types::PendingOperation {
                                        token,
                                        poll_after_secs,
                                    },
                                    progress,
                                    sent,
                                },
                                error,
                            })
                        }
                    }
                }
            }

            enum ResumeStepEncodeFailure {
                /// A resume reuses its last decodable token while retaining
                /// any identifier and poll interval returned by this call.
                PendingToken {
                    progress: wit_types::CreateProgress,
                    poll_after_secs: u32,
                    error: wit_types::ProviderError,
                },
                /// A resent create still has the persisted pre-call resume
                /// continuation available if its replacement token cannot be
                /// encoded.
                Resent(CreateStepEncodeFailure),
            }

            impl ResumeStepEncodeFailure {
                fn into_resume_verdict(
                    self,
                    previous: wit_types::ResumePending,
                ) -> wit_types::ResumeVerdict {
                    match self {
                        Self::PendingToken {
                            progress,
                            poll_after_secs,
                            error,
                        } => {
                            let wit_types::ResumePending {
                                operation,
                                progress: _previous_progress,
                            } = previous;
                            let wit_types::PendingOperation {
                                token,
                                poll_after_secs: _previous_poll_after_secs,
                            } = operation;
                            wit_types::ResumeVerdict::InFlight(wit_types::ResumeInFlight {
                                pending: wit_types::ResumePending {
                                    operation: wit_types::PendingOperation {
                                        token,
                                        poll_after_secs,
                                    },
                                    progress,
                                },
                                error,
                            })
                        }
                        Self::Resent(error) => {
                            error.into_resent_resume_verdict(previous)
                        }
                    }
                }
            }

            impl CreateStepEncodeFailure {
                fn into_resent_resume_verdict(
                    self,
                    previous: wit_types::ResumePending,
                ) -> wit_types::ResumeVerdict {
                    match self {
                        Self::PendingToken {
                            progress: wit_types::CreateProgress::Operating(None),
                            sent: _sent,
                            poll_after_secs: _poll_after_secs,
                            error,
                        } => wit_types::ResumeVerdict::InFlight(
                            wit_types::ResumeInFlight {
                                pending: previous,
                                error,
                            },
                        ),
                        failure => wit_types::ResumeVerdict::Resent(
                            failure.into_create_verdict(),
                        ),
                    }
                }
            }

            fn sdk_to_wit_pending_create<T: serde::Serialize>(
                pending: proto::PendingCreate<T>,
                operation: &'static str,
            ) -> Result<wit_types::PendingCreate, CreateStepEncodeFailure> {
                let (token, progress, sent, poll_after_secs) = pending.into_parts();
                let sent = proto_to_wit_sent(&sent);
                let progress = proto_to_wit_create_progress(progress);
                let token = match serde_json::to_string(&token) {
                    Ok(token) => token,
                    Err(error) => {
                        let error = boundary_token_encode_to_provider_error(operation, error);
                        return Err(CreateStepEncodeFailure::PendingToken {
                            progress,
                            sent,
                            poll_after_secs,
                            error,
                        });
                    }
                };
                Ok(wit_types::PendingCreate {
                    operation: wit_types::PendingOperation {
                        token,
                        poll_after_secs,
                    },
                    progress,
                    sent,
                })
            }

            fn sdk_to_wit_resume_pending<T: serde::Serialize>(
                pending: proto::ResumePending<T>,
                operation: &'static str,
            ) -> Result<wit_types::ResumePending, ResumeStepEncodeFailure> {
                let (token, progress, poll_after_secs) = pending.into_parts();
                let progress = proto_to_wit_create_progress(progress);
                let token = serde_json::to_string(&token).map_err(|error| {
                    ResumeStepEncodeFailure::PendingToken {
                        progress: progress.clone(),
                        poll_after_secs,
                        error: boundary_token_encode_to_provider_error(operation, error),
                    }
                })?;
                Ok(wit_types::ResumePending {
                    operation: wit_types::PendingOperation {
                        token,
                        poll_after_secs,
                    },
                    progress,
                })
            }

            fn sdk_to_wit_create_step<T: serde::Serialize>(
                step: $crate::ProtocolCreateStep<T>,
                operation: &'static str,
            ) -> Result<wit_types::CreateStep, CreateStepEncodeFailure> {
                sdk_to_wit_protocol_create_step($crate::wasm_guest::encode_create_step(step), operation)
            }

            fn sdk_to_wit_protocol_create_step<T: serde::Serialize>(
                step: proto::CreateStep<BTreeMap<String, proto::Value>, helpers::EncodedPartial, T>,
                operation: &'static str,
            ) -> Result<wit_types::CreateStep, CreateStepEncodeFailure> {
                match step {
                    proto::CreateStep::Success {
                        identifier,
                        attributes,
                    } => Ok(wit_types::CreateStep::Success(proto_to_wit_created_state(
                        identifier, attributes,
                    ))),
                    proto::CreateStep::PartialSuccess {
                        identifier,
                        attributes,
                        diagnostic,
                    } => Ok(wit_types::CreateStep::PartialSuccess(
                        wit_types::CreatePartialSuccess {
                            state: proto_to_wit_created_state(identifier, attributes),
                            diagnostic: proto_to_wit_partial_read_diagnostic(diagnostic),
                        },
                    )),
                    proto::CreateStep::Pending(pending) => {
                        sdk_to_wit_pending_create(pending, operation)
                            .map(wit_types::CreateStep::Pending)
                    }
                }
            }

            fn proto_to_wit_observation(
                observation: proto::Observation<proto::ReadOutcome, $crate::types::ProviderError>,
            ) -> wit_types::Observation {
                match observation {
                    proto::Observation::Read(read) => {
                        wit_types::Observation::Read(proto_to_wit_read_outcome(&read))
                    }
                    proto::Observation::ReadFailed(error) => {
                        wit_types::Observation::ReadFailed(proto_to_wit_provider_error(error))
                    }
                }
            }

            fn sdk_to_wit_create_identified(
                identified: proto::CreateIdentified<proto::ReadOutcome, $crate::types::ProviderError>,
            ) -> wit_types::CreateIdentified {
                let (identifier, observation, sent, error) = identified.into_parts();
                wit_types::CreateIdentified {
                    identifier: identifier.into_inner(),
                    read: proto_to_wit_observation(observation),
                    sent: proto_to_wit_sent(&sent),
                    error: proto_to_wit_provider_error(error),
                }
            }

            fn sdk_to_wit_resume_identified(
                identified: proto::ResumeIdentified<proto::ReadOutcome, $crate::types::ProviderError>,
            ) -> wit_types::ResumeIdentified {
                let (identifier, observation, error) = identified.into_parts();
                wit_types::ResumeIdentified {
                    identifier: identifier.into_inner(),
                    read: proto_to_wit_observation(observation),
                    error: proto_to_wit_provider_error(error),
                }
            }

            fn sdk_to_wit_create_verdict<T: serde::Serialize>(
                verdict: proto::CreateVerdict<proto::ReadOutcome, T, $crate::types::ProviderError>,
                operation: &'static str,
            ) -> Result<wit_types::CreateVerdict, CreateStepEncodeFailure> {
                match verdict {
                    proto::CreateVerdict::NotCreated(error) => Ok(
                        wit_types::CreateVerdict::NotCreated(proto_to_wit_provider_error(error)),
                    ),
                    proto::CreateVerdict::IdentifierReported(identified) => Ok(
                        wit_types::CreateVerdict::IdentifierReported(
                            sdk_to_wit_create_identified(identified),
                        ),
                    ),
                    proto::CreateVerdict::NoResource(error) => Ok(
                        wit_types::CreateVerdict::NoResource(proto_to_wit_provider_error(error)),
                    ),
                    proto::CreateVerdict::InFlight(in_flight) => {
                        let proto::CreateInFlight { pending, error } = in_flight;
                        sdk_to_wit_pending_create(pending, operation).map(|pending| {
                            wit_types::CreateVerdict::InFlight(wit_types::CreateInFlight {
                                pending,
                                error: proto_to_wit_provider_error(error),
                            })
                        })
                    }
                }
            }

            fn sdk_to_wit_poll_verdict<T: serde::Serialize>(
                verdict: $crate::ProtocolPollVerdict<T>,
                operation: &'static str,
                previous_pending: wit_types::PendingCreate,
            ) -> wit_types::PollVerdict {
                match verdict {
                    proto::PollVerdict::NotCreated(error) => {
                        wit_types::PollVerdict::NotCreated(proto_to_wit_provider_error(error))
                    }
                    proto::PollVerdict::IdentifierReported(identified) => {
                        wit_types::PollVerdict::IdentifierReported(
                            sdk_to_wit_create_identified(identified),
                        )
                    }
                    proto::PollVerdict::NoResource(error) => {
                        wit_types::PollVerdict::NoResource(proto_to_wit_provider_error(error))
                    }
                    proto::PollVerdict::Unchanged(error) => {
                        wit_types::PollVerdict::Unchanged(proto_to_wit_provider_error(error))
                    }
                    proto::PollVerdict::InFlight(in_flight) => {
                        let proto::CreateInFlight { pending, error } = in_flight;
                        match sdk_to_wit_pending_create(pending, operation) {
                            Ok(pending) => {
                                wit_types::PollVerdict::InFlight(wit_types::CreateInFlight {
                                    pending,
                                    error: proto_to_wit_provider_error(error),
                                })
                            }
                            Err(failure) => failure.into_poll_verdict(previous_pending),
                        }
                    }
                }
            }

            fn sdk_to_wit_resume_step<T: serde::Serialize>(
                step: $crate::ProtocolResumeStep<T>,
                operation: &'static str,
            ) -> Result<wit_types::ResumeStep, ResumeStepEncodeFailure> {
                match $crate::wasm_guest::encode_resume_step(step) {
                    proto::ResumeStep::Completed {
                        identifier,
                        attributes,
                    } => Ok(wit_types::ResumeStep::Completed(proto_to_wit_created_state(
                        identifier, attributes,
                    ))),
                    proto::ResumeStep::PartialSuccess {
                        identifier,
                        attributes,
                        diagnostic,
                    } => Ok(wit_types::ResumeStep::PartialSuccess(
                        wit_types::CreatePartialSuccess {
                            state: proto_to_wit_created_state(identifier, attributes),
                            diagnostic: proto_to_wit_partial_read_diagnostic(diagnostic),
                        },
                    )),
                    proto::ResumeStep::Pending(pending) => {
                        sdk_to_wit_resume_pending(pending, operation)
                            .map(wit_types::ResumeStep::Pending)
                    }
                    proto::ResumeStep::Resent(step) => {
                        sdk_to_wit_protocol_create_step(step, operation)
                            .map(wit_types::ResumeStep::Resent)
                            .map_err(ResumeStepEncodeFailure::Resent)
                    }
                }
            }

            fn sdk_to_wit_resume_verdict<T: serde::Serialize>(
                verdict: $crate::ProtocolResumeVerdict<T>,
                operation: &'static str,
                previous_pending: wit_types::ResumePending,
            ) -> wit_types::ResumeVerdict {
                match verdict {
                    proto::ResumeVerdict::NotCreated(error) => {
                        wit_types::ResumeVerdict::NotCreated(proto_to_wit_provider_error(error))
                    }
                    proto::ResumeVerdict::IdentifierReported(identified) => {
                        wit_types::ResumeVerdict::IdentifierReported(
                            sdk_to_wit_resume_identified(identified),
                        )
                    }
                    proto::ResumeVerdict::NoResource(error) => {
                        wit_types::ResumeVerdict::NoResource(proto_to_wit_provider_error(error))
                    }
                    proto::ResumeVerdict::Unchanged(error) => {
                        wit_types::ResumeVerdict::Unchanged(proto_to_wit_provider_error(error))
                    }
                    proto::ResumeVerdict::InFlight(in_flight) => {
                        let proto::ResumeInFlight { pending, error } = in_flight;
                        match sdk_to_wit_resume_pending(pending, operation) {
                            Ok(pending) => {
                                wit_types::ResumeVerdict::InFlight(wit_types::ResumeInFlight {
                                    pending,
                                    error: proto_to_wit_provider_error(error),
                                })
                            }
                            Err(failure) => failure.into_resume_verdict(previous_pending),
                        }
                    }
                    proto::ResumeVerdict::Resent(verdict) => {
                        match sdk_to_wit_create_verdict(verdict, operation) {
                            Ok(verdict) => wit_types::ResumeVerdict::Resent(verdict),
                            Err(failure) => {
                                failure.into_resent_resume_verdict(previous_pending)
                            }
                        }
                    }
                }
            }

            fn decode_create_progress(
                operation: &'static str,
                progress: wit_types::CreateProgress,
            ) -> Result<proto::CreateProgress, wit_types::ProviderError> {
                let decode_identifier = |identifier| {
                    proto::AppliedIdentifier::new(identifier).map_err(|error| {
                        boundary_applied_identifier_decode_to_provider_error(operation, error)
                    })
                };
                Ok(match progress {
                    wit_types::CreateProgress::Operating(identifier) => {
                        proto::CreateProgress::Operating {
                            identifier: identifier.map(decode_identifier).transpose()?,
                        }
                    }
                    wit_types::CreateProgress::ReadingBack(identifier) => {
                        proto::CreateProgress::ReadingBack {
                            identifier: decode_identifier(identifier)?,
                        }
                    }
                })
            }

            fn wit_to_sdk_poll<T: serde::de::DeserializeOwned>(
                pending: wit_types::PendingCreate,
                request: &proto::CreateRequest,
            ) -> Result<(proto::CreateProgress, proto::Sent, T), wit_types::ProviderError> {
                let wit_types::PendingCreate {
                    operation,
                    progress,
                    sent,
                } = pending;
                let wit_types::PendingOperation {
                    token,
                    poll_after_secs: _poll_after_secs,
                } = operation;
                let sent = wit_to_proto_sent(sent);
                let request_attributes = request
                    .resource
                    .attributes
                    .keys()
                    .cloned()
                    .collect::<std::collections::BTreeSet<_>>();
                if !sent.is_valid_for(&request_attributes) {
                    return Err(wit_types::ProviderError::Internal(wit_types::ErrorDetail {
                        retryability: wit_types::ErrorRetryability::Unclassified,
                        message: "WASM boundary rejected pending create with sent attributes outside the request".to_string(),
                        resource_id: None,
                        cause: None,
                        provider_name: None,
                        operation: Some("poll_create".to_string()),
                        status: None,
                        code: None,
                        request_id: None,
                    }));
                }
                let token = serde_json::from_str(&token).map_err(|error| {
                    boundary_token_decode_to_provider_error("poll_create", error)
                })?;
                let progress = decode_create_progress("poll_create", progress)?;
                Ok((progress, sent, token))
            }

            fn wit_to_sdk_resume<T: serde::de::DeserializeOwned>(
                pending: wit_types::ResumePending,
            ) -> Result<(proto::CreateProgress, T), wit_types::ProviderError> {
                let wit_types::ResumePending {
                    operation,
                    progress,
                } = pending;
                let wit_types::PendingOperation {
                    token,
                    poll_after_secs: _poll_after_secs,
                } = operation;
                let token = serde_json::from_str(&token).map_err(|error| {
                    boundary_token_decode_to_provider_error("resume_create", error)
                })?;
                let progress = decode_create_progress("resume_create", progress)?;
                Ok((progress, token))
            }

            fn sdk_to_wit_update_outcome<T: serde::Serialize + $crate::PhasedToken>(
                outcome: &$crate::UpdateOutcome<T>,
                operation: &'static str,
            ) -> Result<wit_types::UpdateOutcome, wit_types::ProviderError> {
                match outcome {
                    $crate::UpdateOutcome::Done(outcome) => {
                        Ok(proto_to_wit_update_outcome(outcome))
                    }
                    $crate::UpdateOutcome::Pending(pending) => sdk_to_wit_pending(pending)
                        .map(wit_types::UpdateOutcome::Pending)
                        .map_err(|error| {
                            boundary_token_encode_to_provider_error(operation, error)
                        }),
                }
            }

            fn sdk_to_wit_delete_outcome<T: serde::Serialize>(
                outcome: &$crate::DeleteOutcome<T>,
                operation: &'static str,
            ) -> Result<wit_types::DeleteOutcome, wit_types::ProviderError> {
                match outcome {
                    $crate::DeleteOutcome::Deleted => Ok(wit_types::DeleteOutcome::Deleted),
                    $crate::DeleteOutcome::Pending(pending) => sdk_to_wit_pending_delete(pending)
                        .map(wit_types::DeleteOutcome::Pending)
                        .map_err(|error| {
                            boundary_token_encode_to_provider_error(operation, error)
                        }),
                }
            }

            fn wit_to_proto_resource(
                res: &wit_types::ResourceDef,
                directives: proto::Directives,
            ) -> Result<proto::Resource, helpers::WasmValueDecodeError> {
                Ok(proto::Resource {
                    id: wit_to_proto_resource_id(&res.id),
                    attributes: wit_to_proto_value_map(&res.attributes)?,
                    directives,
                })
            }

            fn desired_from_wit_value(value: &wit_types::DesiredValue, id: &proto::ResourceId, attribute: &str) -> Result<$crate::protocol::normalization::NormalizationValue, $crate::DesiredNormalizationError> {
                use $crate::protocol::normalization::NormalizationValue as V;
                Ok(match value {
                    wit_types::DesiredValue::BoolVal(value) => V::Bool(*value),
                    wit_types::DesiredValue::IntVal(value) => V::Int(*value),
                    wit_types::DesiredValue::FloatVal(value) => {
                        V::Float($crate::FiniteF64::new(*value).map_err(|source| {
                            $crate::DesiredNormalizationError::new(
                                id.clone(),
                                attribute,
                                $crate::protocol::normalization::NormalizationErrorKind::Conversion,
                            )
                            .with_source(source)
                        })?)
                    }
                    wit_types::DesiredValue::StrVal(value) => V::String(value.clone()),
                    wit_types::DesiredValue::DeferredVal(slot) => V::Deferred(*slot),
                    wit_types::DesiredValue::ListVal(json) => V::from_json_list(json, id, attribute)?,
                    wit_types::DesiredValue::MapVal(json) => V::from_json_map(json, id, attribute)?,
                    wit_types::DesiredValue::StringListVal(json) => V::from_json_string_list(json, id, attribute)?,
                })
            }

            fn desired_to_wit_value(
                value: &$crate::protocol::normalization::NormalizationValue,
            ) -> wit_types::DesiredValue {
                use $crate::protocol::normalization::NormalizationValue as V;
                match value {
                    V::Bool(value) => wit_types::DesiredValue::BoolVal(*value),
                    V::Int(value) => wit_types::DesiredValue::IntVal(*value),
                    V::Float(value) => wit_types::DesiredValue::FloatVal(value.get()),
                    V::String(value) => wit_types::DesiredValue::StrVal(value.clone()),
                    V::Deferred(slot) => wit_types::DesiredValue::DeferredVal(*slot),
                    V::StringList(_) => wit_types::DesiredValue::StringListVal(value.to_json()),
                    V::List(_) => wit_types::DesiredValue::ListVal(value.to_json()),
                    V::Map(_) => wit_types::DesiredValue::MapVal(value.to_json()),
                }
            }

            fn normalized_to_wit_resource(
                res: &$crate::NormalizedResource,
            ) -> wit_types::DesiredResource {
                helpers::visit_normalized_resource(res, |resource| wit_types::DesiredResource {
                    id: proto_to_wit_resource_id(&resource.id),
                    attributes: resource.attributes
                        .iter()
                        .map(|(name, value)| (name.clone(), desired_to_wit_value(value)))
                        .collect(),
                })
            }

            fn proto_to_wit_provider_error(err: $crate::types::ProviderError) -> wit_types::ProviderError {
                wire_to_wit_provider_error($crate::wasm_guest::encode_provider_error(err))
            }
            fn wire_to_wit_provider_error(err: proto::ProviderError) -> wit_types::ProviderError {
                let detail = wit_types::ErrorDetail {
                    retryability: $crate::wasm_guest::proto_to_wit_retryability(err.retryability),
                    message: err.message,
                    resource_id: err.resource_id.as_ref().map(proto_to_wit_resource_id),
                    cause: err.cause,
                    provider_name: err.provider_name,
                    operation: err.operation,
                    status: err.status,
                    code: err.code,
                    request_id: err.request_id,
                };
                match err.kind {
                    proto::ProviderErrorKind::InvalidInput => {
                        wit_types::ProviderError::InvalidInput(detail)
                    }
                    proto::ProviderErrorKind::ApiError => {
                        wit_types::ProviderError::ApiError(detail)
                    }
                    proto::ProviderErrorKind::NotFound => {
                        wit_types::ProviderError::NotFound(detail)
                    }
                    proto::ProviderErrorKind::Timeout => {
                        wit_types::ProviderError::Timeout(detail)
                    }
                    proto::ProviderErrorKind::Internal => {
                        wit_types::ProviderError::Internal(detail)
                    }
                }
            }

            fn validate_string_to_provider_error(
                msg: String,
            ) -> wit_types::ProviderError {
                wit_types::ProviderError::InvalidInput(wit_types::ErrorDetail {
                    retryability: wit_types::ErrorRetryability::Unclassified,
                    message: msg,
                    resource_id: None,
                    cause: None,
                    provider_name: None,
                    operation: None,
                    status: None,
                    code: None,
                    request_id: None,
                })
            }

            fn boundary_decode_to_provider_error(
                operation: &'static str,
                part: Option<&'static str>,
                error: helpers::WasmValueDecodeError,
            ) -> wit_types::ProviderError {
                let error = helpers::format_wasm_value_decode_error(&error);
                let location = part.map_or_else(
                    || operation.to_string(),
                    |part| format!("{operation} {part}"),
                );
                wit_types::ProviderError::Internal(wit_types::ErrorDetail {
                    retryability: wit_types::ErrorRetryability::Unclassified,
                    message: format!("WASM boundary decode error in {location}: {error}"),
                    resource_id: None,
                    cause: None,
                    provider_name: None,
                    operation: Some(operation.to_string()),
                    status: None,
                    code: None,
                    request_id: None,
                })
            }

            fn desired_resource_decode_to_provider_error(error: $crate::DesiredNormalizationError) -> wit_types::ProviderError {
                desired_resource_boundary_to_provider_error("decode", error)
            }

            fn desired_resource_boundary_to_provider_error(direction: &str, error: $crate::DesiredNormalizationError) -> wit_types::ProviderError {
                let mut error: proto::ProviderError = error.into();
                error.message = format!("WASM boundary {direction} error in normalize_desired: {}", error.message);
                wire_to_wit_provider_error(error)
            }

            fn boundary_applied_identifier_decode_to_provider_error(
                operation: &'static str,
                error: proto::EmptyAppliedIdentifier,
            ) -> wit_types::ProviderError {
                wit_types::ProviderError::InvalidInput(wit_types::ErrorDetail {
                    retryability: wit_types::ErrorRetryability::Unclassified,
                    message: format!(
                        "WASM boundary decode error in {operation} identifier: {error}"
                    ),
                    resource_id: None,
                    cause: None,
                    provider_name: None,
                    operation: Some(operation.to_string()),
                    status: None,
                    code: None,
                    request_id: None,
                })
            }

            fn boundary_token_decode_to_provider_error(
                operation: &'static str,
                error: serde_json::Error,
            ) -> wit_types::ProviderError {
                wit_types::ProviderError::Internal(wit_types::ErrorDetail {
                    retryability: wit_types::ErrorRetryability::Unclassified,
                    message: format!("WASM boundary decode error in {operation} pending token"),
                    resource_id: None,
                    cause: Some(format!(
                        "serde_json {:?} error at line {}, column {}",
                        error.classify(),
                        error.line(),
                        error.column()
                    )),
                    provider_name: None,
                    operation: Some(operation.to_string()),
                    status: None,
                    code: None,
                    request_id: None,
                })
            }

            fn boundary_token_encode_to_provider_error(
                operation: &'static str,
                error: serde_json::Error,
            ) -> wit_types::ProviderError {
                wit_types::ProviderError::Internal(wit_types::ErrorDetail {
                    retryability: wit_types::ErrorRetryability::Unclassified,
                    message: format!("WASM boundary encode error in {operation} pending token"),
                    resource_id: None,
                    cause: Some(format!(
                        "serde_json {:?} error at line {}, column {}",
                        error.classify(),
                        error.line(),
                        error.column()
                    )),
                    provider_name: None,
                    operation: Some(operation.to_string()),
                    status: None,
                    code: None,
                    request_id: None,
                })
            }

            fn provider_export_or_trap<T>(
                operation: &'static str,
                result: Result<T, $crate::types::ProviderError>,
            ) -> T {
                result.unwrap_or_else(|error| {
                    panic!("Provider export error in {operation}: {}", $crate::wasm_guest::encode_provider_error(error).message)
                })
            }

            fn wit_to_proto_patch_op(
                op: wit_types::PatchOp,
            ) -> Result<proto::PatchOp, helpers::WasmValueDecodeError> {
                Ok(match op {
                    wit_types::PatchOp::Add(value) => proto::PatchOp::Add {
                        key: value.key,
                        value: wit_to_proto_value(&value.value)?,
                    },
                    wit_types::PatchOp::Replace(value) => proto::PatchOp::Replace {
                        key: value.key,
                        value: wit_to_proto_value(&value.value)?,
                    },
                    wit_types::PatchOp::Reassert(value) => proto::PatchOp::Reassert {
                        key: value.key,
                        value: wit_to_proto_value(&value.value)?,
                    },
                    wit_types::PatchOp::Remove(key) => proto::PatchOp::Remove { key },
                })
            }

            fn wit_to_proto_update_request(
                req: wit_types::UpdateRequest,
                proto_id: &proto::ResourceId,
            ) -> Result<proto::UpdateRequest, helpers::WasmValueDecodeError> {
                let from = wit_to_proto_persisted_state(proto_id, &req.current)?;
                let ops = req
                    .patch
                    .ops
                    .into_iter()
                    .map(wit_to_proto_patch_op)
                    .collect::<Result<Vec<_>, helpers::WasmValueDecodeError>>()?;
                Ok(proto::UpdateRequest {
                    from,
                    patch: proto::UpdatePatch { ops },
                })
            }

            fn wit_to_proto_create_request(
                req: wit_types::CreateRequest,
                directives: proto::Directives,
            ) -> Result<proto::CreateRequest, helpers::WasmValueDecodeError> {
                Ok(proto::CreateRequest {
                    resource: wit_to_proto_resource(&req.res, directives)?,
                })
            }

            fn wit_to_proto_delete_request(
                req: wit_types::DeleteRequest,
            ) -> proto::DeleteRequest {
                proto::DeleteRequest {
                    directives: proto::Directives {
                        force_delete: req.directives.force_delete,
                        create_before_destroy: req.directives.create_before_destroy,
                        prevent_destroy: req.directives.prevent_destroy,
                    },
                }
            }

            fn wit_to_sdk_plan_op(
                op: wit_types::PlanOp,
            ) -> $crate::PlanOp {
                match op {
                    wit_types::PlanOp::Create => $crate::PlanOp::Create,
                    wit_types::PlanOp::Read => $crate::PlanOp::Read,
                    wit_types::PlanOp::Update => $crate::PlanOp::Update,
                    wit_types::PlanOp::Delete => $crate::PlanOp::Delete,
                }
            }

            fn sdk_to_wit_binding_pattern(
                pattern: &$crate::BindingPattern,
            ) -> wit_types::BindingPattern {
                match pattern {
                    $crate::BindingPattern::Exact(name) => {
                        wit_types::BindingPattern::Exact(name.clone())
                    }
                    $crate::BindingPattern::ForLoopChildren { base } => {
                        wit_types::BindingPattern::ForLoopChildren(base.clone())
                    }
                    $crate::BindingPattern::AttributeMatch {
                        resource_type,
                        attr,
                        from,
                    } => wit_types::BindingPattern::AttributeMatch(
                        wit_types::AttributeMatchPattern {
                            resource_type: resource_type.clone(),
                            attr: attr.clone(),
                            from: from.clone(),
                        },
                    ),
                }
            }

            struct WasmGuest;

            impl wit_types::Guest for WasmGuest {
                fn info() -> String {
                    $crate::wasm_guest::enter_export();
                    let provider = get_provider().lock().unwrap();
                    let info = $crate::CarinaProvider::info(&*provider);
                    let envelope = $crate::protocol::types::ProviderInfoEnvelope {
                        info,
                        protocol_version: $crate::protocol::PROTOCOL_VERSION,
                    };
                    serde_json::to_string(&envelope)
                        .expect("provider info serialization is infallible")
                }

                fn schemas() -> String {
                    $crate::wasm_guest::enter_export();
                    let cache = match get_provider_schema_cache() {
                        Ok(cache) => cache,
                        Err(error) => {
                            return schema_metadata_error_json(
                                "schema cache validation failed",
                                error,
                            );
                        }
                    };
                    // The shared projection retains scoped input rules, including [].
                    match $crate::provider_schema_to_json(cache.witness()) {
                        Ok(json) => json,
                        Err(error) => {
                            schema_metadata_error_json("schema serialization failed", &error)
                        }
                    }
                }

                fn provider_config_attribute_types() -> String {
                    $crate::wasm_guest::enter_export();
                    let cache = match get_provider_schema_cache() {
                        Ok(cache) => cache,
                        Err(error) => {
                            return schema_metadata_error_json(
                                "schema cache validation failed",
                                error,
                            );
                        }
                    };
                    match $crate::provider_config_schema_to_json(cache.config()) {
                        Ok(json) => json,
                        Err(error) => schema_metadata_error_json(
                            "provider config schema serialization failed",
                            &error,
                        ),
                    }
                }

                fn validate_config(
                    attrs: Vec<(String, wit_types::Value)>,
                ) -> Result<(), wit_types::ProviderError> {
                    $crate::wasm_guest::enter_export();
                    let map = wit_to_proto_value_map(&attrs).map_err(|error| {
                        boundary_decode_to_provider_error("validate_config", None, error)
                    })?;
                    let provider = get_provider().lock().unwrap();
                    $crate::CarinaProvider::validate_config(&*provider, &map)
                        .map_err(proto_to_wit_provider_error)
                }

                fn initialize(
                    attrs: Vec<(String, wit_types::Value)>,
                ) -> Result<wit_types::InitializeResult, wit_types::ProviderError> {
                    $crate::wasm_guest::enter_export();
                    let map = wit_to_proto_value_map(&attrs).map_err(|error| {
                        boundary_decode_to_provider_error("initialize", None, error)
                    })?;
                    let mut provider = get_provider().lock().unwrap();
                    $crate::CarinaProvider::initialize(&mut *provider, &map)
                        .map(|reference_scope| wit_types::InitializeResult {
                            reference_scope: proto_to_wit_reference_scope(reference_scope),
                        })
                        .map_err(proto_to_wit_provider_error)
                }

                fn read(
                    id: wit_types::ResourceId,
                    identifier: String,
                    _request: wit_types::ReadRequest,
                ) -> Result<wit_types::ReadOutcome, wit_types::ProviderError> {
                    $crate::wasm_guest::enter_export();
                    let identifier = helpers::wit_to_proto_applied_identifier(identifier).map_err(|error| {
                        boundary_applied_identifier_decode_to_provider_error("read", error)
                    })?;
                    let provider = get_provider().lock().unwrap();
                    let proto_id = wit_to_proto_resource_id(&id);
                    match $crate::CarinaProvider::read(
                        &*provider,
                        &proto_id,
                        &identifier,
                        proto::ReadRequest,
                    ) {
                        Ok(outcome) => Ok(proto_to_wit_read_outcome(&outcome)),
                        Err(e) => Err(proto_to_wit_provider_error(e)),
                    }
                }

                fn read_data_source(
                    res: wit_types::ResourceDef,
                ) -> Result<wit_types::State, wit_types::ProviderError> {
                    $crate::wasm_guest::enter_export();
                    let directives = helpers::protocol_20_default_resource_directives();
                    let proto_res = wit_to_proto_resource(&res, directives).map_err(|error| {
                        boundary_decode_to_provider_error("read_data_source", None, error)
                    })?;
                    let provider = get_provider().lock().unwrap();
                    match $crate::CarinaProvider::read_data_source(&*provider, &proto_res) {
                        Ok(state) => Ok(proto_to_wit_state(&state)),
                        Err(e) => Err(proto_to_wit_provider_error(e)),
                    }
                }

                fn create(
                    id: wit_types::ResourceId,
                    request: wit_types::CreateRequest,
                ) -> Result<wit_types::CreateStep, wit_types::CreateVerdict> {
                    $crate::wasm_guest::enter_export();
                    let proto_id = wit_to_proto_resource_id(&id);
                    let directives = helpers::protocol_20_default_resource_directives();
                    let proto_request = match wit_to_proto_create_request(request, directives) {
                        Ok(request) => request,
                        Err(error) => {
                            return Err(wit_types::CreateVerdict::NotCreated(
                                boundary_decode_to_provider_error("create", None, error),
                            ));
                        }
                    };
                    let provider = get_provider().lock().unwrap();
                    match $crate::dispatch_create(
                        &*provider,
                        &proto_id,
                        proto_request,
                    ) {
                        Ok(step) => sdk_to_wit_create_step(step, "create")
                            .map_err(CreateStepEncodeFailure::into_create_verdict),
                        Err(verdict) => Err(match sdk_to_wit_create_verdict(*verdict, "create") {
                            Ok(verdict) => verdict,
                            Err(failure) => failure.into_create_verdict(),
                        }),
                    }
                }

                fn poll_create(
                    id: wit_types::ResourceId,
                    request: wit_types::CreateRequest,
                    pending: wit_types::PendingCreate,
                    poll_request: wit_types::PollRequest,
                ) -> Result<wit_types::CreateStep, wit_types::PollVerdict> {
                    $crate::wasm_guest::enter_export();
                    let proto_id = wit_to_proto_resource_id(&id);
                    let previous_pending = pending.clone();
                    let directives = helpers::protocol_20_default_resource_directives();
                    let proto_request = match wit_to_proto_create_request(request, directives) {
                        Ok(request) => request,
                        Err(error) => {
                            return Err(wit_types::PollVerdict::Unchanged(
                                boundary_decode_to_provider_error("poll_create", None, error),
                            ));
                        }
                    };
                    let (progress, sent, token) = match wit_to_sdk_poll::<
                        <$provider_type as $crate::CarinaProvider>::CreateToken,
                    >(pending, &proto_request) {
                        Ok(poll) => poll,
                        Err(error) => {
                            return Err(wit_types::PollVerdict::Unchanged(error));
                        }
                    };
                    let provider = get_provider().lock().unwrap();
                    let poll_request = wit_to_sdk_poll_request(poll_request);
                    match $crate::dispatch_poll_create(
                        &*provider,
                        &proto_id,
                        proto_request,
                        progress,
                        sent,
                        token,
                        poll_request,
                    ) {
                        Ok(step) => sdk_to_wit_create_step(step, "poll_create")
                            .map_err(|failure| {
                                failure.into_poll_verdict(previous_pending)
                            }),
                        Err(verdict) => Err(sdk_to_wit_poll_verdict(
                            *verdict,
                            "poll_create",
                            previous_pending,
                        )),
                    }
                }

                fn resume_create(
                    id: wit_types::ResourceId,
                    request: wit_types::CreateRequest,
                    pending: wit_types::ResumePending,
                    poll_request: wit_types::PollRequest,
                ) -> Result<wit_types::ResumeStep, wit_types::ResumeVerdict> {
                    $crate::wasm_guest::enter_export();
                    let proto_id = wit_to_proto_resource_id(&id);
                    let previous_pending = pending.clone();
                    let directives = helpers::protocol_20_default_resource_directives();
                    let proto_request = match wit_to_proto_create_request(request, directives) {
                        Ok(request) => request,
                        Err(error) => {
                            return Err(wit_types::ResumeVerdict::Unchanged(
                                boundary_decode_to_provider_error("resume_create", None, error),
                            ));
                        }
                    };
                    let (progress, token) = match wit_to_sdk_resume::<
                        <$provider_type as $crate::CarinaProvider>::CreateToken,
                    >(pending) {
                        Ok(resume) => resume,
                        Err(error) => {
                            return Err(wit_types::ResumeVerdict::Unchanged(error));
                        }
                    };
                    let provider = get_provider().lock().unwrap();
                    let poll_request = wit_to_sdk_poll_request(poll_request);
                    match $crate::dispatch_resume_create(
                        &*provider,
                        &proto_id,
                        proto_request,
                        progress,
                        token,
                        poll_request,
                    ) {
                        Ok(step) => sdk_to_wit_resume_step(step, "resume_create")
                            .map_err(|failure| {
                                failure.into_resume_verdict(previous_pending)
                            }),
                        Err(verdict) => Err(sdk_to_wit_resume_verdict(
                            *verdict,
                            "resume_create",
                            previous_pending,
                        )),
                    }
                }

                fn update(
                    id: wit_types::ResourceId,
                    identifier: String,
                    request: wit_types::UpdateRequest,
                ) -> Result<wit_types::UpdateOutcome, wit_types::ProviderError> {
                    $crate::wasm_guest::enter_export();
                    let proto_id = wit_to_proto_resource_id(&id);
                    let identifier = helpers::wit_to_proto_applied_identifier(identifier).map_err(|error| {
                        boundary_applied_identifier_decode_to_provider_error("update", error)
                    })?;
                    let proto_request = wit_to_proto_update_request(request, &proto_id)
                        .map_err(|error| {
                            boundary_decode_to_provider_error("update", None, error)
                        })?;
                    let provider = get_provider().lock().unwrap();
                    match $crate::CarinaProvider::update(
                        &*provider,
                        &proto_id,
                        &identifier,
                        proto_request,
                    ) {
                        Ok(outcome) => sdk_to_wit_update_outcome(&outcome, "update"),
                        Err(e) => Err(proto_to_wit_provider_error(e)),
                    }
                }

                fn poll_update(
                    id: wit_types::ResourceId,
                    identifier: String,
                    request: wit_types::UpdateRequest,
                    pending: wit_types::PendingUpdate,
                    poll_request: wit_types::PollRequest,
                ) -> Result<wit_types::UpdateOutcome, wit_types::ProviderError> {
                    $crate::wasm_guest::enter_export();
                    let proto_id = wit_to_proto_resource_id(&id);
                    let identifier = helpers::wit_to_proto_applied_identifier(identifier).map_err(|error| {
                        boundary_applied_identifier_decode_to_provider_error("poll_update", error)
                    })?;
                    let proto_request = wit_to_proto_update_request(request, &proto_id)
                        .map_err(|error| {
                            boundary_decode_to_provider_error("poll_update", None, error)
                        })?;
                    let pending = wit_to_sdk_pending::<
                        <$provider_type as $crate::CarinaProvider>::UpdateToken,
                    >(pending)
                    .map_err(|error| {
                        boundary_token_decode_to_provider_error("poll_update", error)
                    })?;
                    let provider = get_provider().lock().unwrap();
                    let poll_request = wit_to_sdk_poll_request(poll_request);
                    match $crate::CarinaProvider::poll_update(
                        &*provider,
                        &proto_id,
                        &identifier,
                        proto_request,
                        pending,
                        poll_request,
                    ) {
                        Ok(outcome) => sdk_to_wit_update_outcome(&outcome, "poll_update"),
                        Err(e) => Err(proto_to_wit_provider_error(e)),
                    }
                }

                fn delete(
                    id: wit_types::ResourceId,
                    identifier: String,
                    request: wit_types::DeleteRequest,
                ) -> Result<wit_types::DeleteOutcome, wit_types::ProviderError> {
                    $crate::wasm_guest::enter_export();
                    let proto_id = wit_to_proto_resource_id(&id);
                    let identifier = helpers::wit_to_proto_applied_identifier(identifier).map_err(|error| {
                        boundary_applied_identifier_decode_to_provider_error("delete", error)
                    })?;
                    let proto_request = wit_to_proto_delete_request(request);
                    let provider = get_provider().lock().unwrap();
                    match $crate::CarinaProvider::delete(
                        &*provider,
                        &proto_id,
                        &identifier,
                        proto_request,
                    ) {
                        Ok(outcome) => sdk_to_wit_delete_outcome(&outcome, "delete"),
                        Err(e) => Err(proto_to_wit_provider_error(e)),
                    }
                }

                fn poll_delete(
                    id: wit_types::ResourceId,
                    identifier: String,
                    request: wit_types::DeleteRequest,
                    pending: wit_types::PendingDelete,
                ) -> Result<wit_types::DeleteOutcome, wit_types::ProviderError> {
                    $crate::wasm_guest::enter_export();
                    let proto_id = wit_to_proto_resource_id(&id);
                    let identifier = helpers::wit_to_proto_applied_identifier(identifier).map_err(|error| {
                        boundary_applied_identifier_decode_to_provider_error("poll_delete", error)
                    })?;
                    let proto_request = wit_to_proto_delete_request(request);
                    let pending = wit_to_sdk_pending_delete::<
                        <$provider_type as $crate::CarinaProvider>::DeleteToken,
                    >(pending)
                    .map_err(|error| {
                        boundary_token_decode_to_provider_error("poll_delete", error)
                    })?;
                    let provider = get_provider().lock().unwrap();
                    match $crate::CarinaProvider::poll_delete(
                        &*provider,
                        &proto_id,
                        &identifier,
                        proto_request,
                        pending,
                    ) {
                        Ok(outcome) => sdk_to_wit_delete_outcome(&outcome, "poll_delete"),
                        Err(e) => Err(proto_to_wit_provider_error(e)),
                    }
                }

                fn required_permissions(
                    id: wit_types::ResourceId,
                    operation: wit_types::PlanOp,
                ) -> Vec<String> {
                    $crate::wasm_guest::enter_export();
                    let proto_id = wit_to_proto_resource_id(&id);
                    let result = {
                        let provider = get_provider().lock().unwrap();
                        $crate::CarinaProvider::required_permissions(
                            &*provider,
                            &proto_id,
                            wit_to_sdk_plan_op(operation),
                        )
                    };
                    provider_export_or_trap("required_permissions", result)
                }

                fn satisfier_hint(
                    target_id: wit_types::ResourceId,
                    attr_path: Vec<String>,
                ) -> Vec<wit_types::BindingPattern> {
                    $crate::wasm_guest::enter_export();
                    let proto_id = wit_to_proto_resource_id(&target_id);
                    let result = {
                        let provider = get_provider().lock().unwrap();
                        $crate::CarinaProvider::satisfier_hint(&*provider, &proto_id, &attr_path)
                    };
                    provider_export_or_trap("satisfier_hint", result)
                        .iter()
                        .map(sdk_to_wit_binding_pattern)
                        .collect()
                }

                fn provider_config_completions() -> String {
                    $crate::wasm_guest::enter_export();
                    let provider = get_provider().lock().unwrap();
                    let completions = $crate::CarinaProvider::config_completions(&*provider);
                    serde_json::to_string(&completions)
                        .expect("provider config completion serialization is infallible")
                }

                fn identity_attributes() -> Vec<String> {
                    $crate::wasm_guest::enter_export();
                    let provider = get_provider().lock().unwrap();
                    $crate::CarinaProvider::identity_attributes(&*provider)
                }

                fn validate_custom_type(
                    ty: wit_types::TypeIdentity,
                    value: String,
                ) -> Result<(), wit_types::ProviderError> {
                    $crate::wasm_guest::enter_export();
                    let cache = get_provider_schema_cache()
                        .map_err(|error| {
                            validate_string_to_provider_error(helpers::render_error_chain(error))
                        })?;
                    $crate::dispatch_custom_type_validation(
                        cache,
                        &wit_to_proto_type_identity(&ty),
                        &value,
                    )
                    .map_err(|error| proto_to_wit_provider_error($crate::types::ProviderError::from_diagnostic($crate::types::ProviderErrorKind::InvalidInput, error)))
                }

                fn resolve_references(
                    requests: Vec<wit_types::ReferenceRequest>,
                ) -> Result<Vec<Result<wit_types::ReferenceOutcome, wit_types::ReferenceError>>, wit_types::ProviderError> {
                    $crate::wasm_guest::enter_export();
                    let requests = requests.into_iter().map(|request| {
                        let wit_types::ReferenceRequest { ty, value } = request;
                        proto::ReferenceRequest { ty: wit_to_proto_type_identity(&ty), value }
                    }).collect();
                    let results = {
                        let provider = get_provider().lock().unwrap();
                        $crate::CarinaProvider::resolve_references(&*provider, requests)
                    }.map_err(proto_to_wit_provider_error)?;
                    Ok(results.into_iter().map(|result| match result {
                        Ok($crate::types::ReferenceOutcome::Resolved(value)) => Ok(wit_types::ReferenceOutcome::Resolved(value)),
                        Ok($crate::types::ReferenceOutcome::NotFound(error)) => Ok(wit_types::ReferenceOutcome::NotFound(proto_to_wit_provider_error(*error))),
                        Err($crate::types::ReferenceError::AccessDenied(error)) => Err(wit_types::ReferenceError::AccessDenied(proto_to_wit_provider_error(*error))),
                        Err($crate::types::ReferenceError::InvalidReference(error)) => Err(wit_types::ReferenceError::InvalidReference(proto_to_wit_provider_error(*error))),
                    }).collect())
                }

                fn normalize_desired(
                    resources: Vec<wit_types::DesiredResource>,
                ) -> Result<Vec<wit_types::DesiredResource>, wit_types::ProviderError> {
                    $crate::wasm_guest::enter_export();
                    let proto_resources = resources.into_iter().map(|resource| {
                        let id = wit_to_proto_resource_id(&resource.id);
                        let mut attributes = std::collections::BTreeMap::new();
                        for (name, value) in resource.attributes {
                            if attributes.contains_key(&name) {
                                return Err(desired_resource_decode_to_provider_error($crate::DesiredNormalizationError::new(id.clone(), &name, $crate::protocol::normalization::NormalizationErrorKind::DuplicateKey { key: name.clone() })));
                            }
                            let value = desired_from_wit_value(&value, &id, &name).map_err(desired_resource_decode_to_provider_error)?;
                            attributes.insert(name,value);
                        }
                        Ok($crate::__private::decode_desired_resource($crate::protocol::normalization::NormalizationResource { id, attributes }))
                    }).collect::<Result<Vec<_>,wit_types::ProviderError>>()?;
                    // Keep the mutex guard's lexical scope limited to the
                    // provider call; bridge result and encoding work does not
                    // require access to the shared provider.
                    let result = {
                        let provider = get_provider().lock().unwrap();
                        $crate::CarinaProvider::normalize_desired(&*provider, proto_resources)
                    }
                    .map_err(proto_to_wit_provider_error)?;
                    Ok(result
                        .iter()
                        .map(normalized_to_wit_resource)
                        .collect())
                }

                fn normalize_state(
                    states: Vec<(String, wit_types::PersistedState)>,
                ) -> Result<Vec<(String, wit_types::PersistedState)>, wit_types::ProviderError> {
                    $crate::wasm_guest::enter_export();
                    let proto_states = states
                        .iter()
                        .map(|(key, state)| {
                            let parsed_id = helpers::parse_resource_id_string(key);
                            wit_to_proto_persisted_state(&parsed_id, state)
                                .map(|state| (key.clone(), state))
                        })
                        .collect::<Result<HashMap<_, _>, _>>()
                        .map_err(|error| {
                            boundary_decode_to_provider_error("normalize_state", None, error)
                        })?;
                    let result = {
                        let provider = get_provider().lock().unwrap();
                        $crate::CarinaProvider::normalize_state(&*provider, proto_states)
                    }
                    .map_err(proto_to_wit_provider_error)?;
                    Ok(result
                        .into_iter()
                        .map(|(key, state)| (key, proto_to_wit_persisted_state(&state)))
                        .collect())
                }

                fn hydrate_read_state(
                    states: Vec<(String, wit_types::PersistedState)>,
                    saved_attrs: Vec<(String, Vec<(String, wit_types::PersistedValue)>)>,
                ) -> Result<Vec<(String, wit_types::PersistedState)>, wit_types::ProviderError> {
                    $crate::wasm_guest::enter_export();
                    let mut proto_states = states
                        .iter()
                        .map(|(key, state)| {
                            let parsed_id = helpers::parse_resource_id_string(key);
                            wit_to_proto_persisted_state(&parsed_id, state)
                                .map(|state| (key.clone(), state))
                        })
                        .collect::<Result<HashMap<_, _>, _>>()
                        .map_err(|error| {
                            boundary_decode_to_provider_error(
                                "hydrate_read_state",
                                Some("states"),
                                error,
                            )
                        })?;
                    let proto_saved = saved_attrs
                        .iter()
                        .map(|(key, attributes)| {
                            wit_to_proto_persisted_value_map(attributes)
                                .map(|attributes| (key.clone(), attributes))
                        })
                        .collect::<Result<HashMap<_, _>, _>>()
                        .map_err(|error| {
                            boundary_decode_to_provider_error(
                                "hydrate_read_state",
                                Some("saved attributes"),
                                error,
                            )
                        })?;
                    let result = {
                        let provider = get_provider().lock().unwrap();
                        $crate::CarinaProvider::hydrate_read_state(
                            &*provider,
                            &mut proto_states,
                            &proto_saved,
                        )
                    }
                    .map_err(proto_to_wit_provider_error)?;
                    Ok(proto_states
                        .into_iter()
                        .map(|(key, state)| (key, proto_to_wit_persisted_state(&state)))
                        .collect())
                }

            }

            $crate::__private::$world::export!(WasmGuest);
        }
    };
}

// Const encoding keeps the declaration in a used section without guest execution.
#[doc(hidden)]
pub const fn credentials_json_size(attributes: &[(&str, &[&str])]) -> usize {
    let mut size = b"{\"version\":1,\"attributes\":{".len() + 2;
    let mut i = 0;
    while i < attributes.len() {
        let (attribute, names) = attributes[i];
        assert!(
            !names.is_empty(),
            "credential candidate lists must not be empty"
        );
        size += if i == 0 { 0 } else { 1 };
        size += json_string_size(attribute) + b":{\"env\":[".len() + 2;
        let mut j = 0;
        while j < names.len() {
            let name = names[j].as_bytes();
            assert!(!name.is_empty(), "credential names must not be empty");
            let mut k = 0;
            while k < name.len() {
                assert!(
                    name[k] != b'=' && name[k] != 0,
                    "credential names cannot contain '=' or NUL"
                );
                k += 1;
            }
            k = 0;
            while k < j {
                assert!(
                    !same_bytes(name, names[k].as_bytes()),
                    "duplicate credential candidate"
                );
                k += 1;
            }
            size += json_string_size(names[j]) + if j == 0 { 0 } else { 1 };
            j += 1;
        }
        i += 1;
    }
    size
}
const fn same_bytes(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}
const fn json_string_size(value: &str) -> usize {
    let bytes = value.as_bytes();
    let mut i = 0;
    let mut size = 2;
    while i < bytes.len() {
        size += match bytes[i] {
            b'"' | b'\\' => 2,
            0..=31 => 6,
            _ => 1,
        };
        i += 1;
    }
    size
}
const fn put<const N: usize>(output: &mut [u8; N], mut offset: usize, bytes: &[u8]) -> usize {
    let mut i = 0;
    while i < bytes.len() {
        output[offset] = bytes[i];
        offset += 1;
        i += 1;
    }
    offset
}
const fn put_json<const N: usize>(output: &mut [u8; N], mut offset: usize, value: &str) -> usize {
    offset = put(output, offset, b"\"");
    let bytes = value.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let byte = bytes[i];
        if byte == b'"' || byte == b'\\' {
            output[offset] = b'\\';
            output[offset + 1] = byte;
            offset += 2;
        } else if byte < 32 {
            offset = put(output, offset, b"\\u00");
            output[offset] = b"0123456789abcdef"[(byte >> 4) as usize];
            output[offset + 1] = b"0123456789abcdef"[(byte & 15) as usize];
            offset += 2;
        } else {
            output[offset] = byte;
            offset += 1;
        }
        i += 1;
    }
    put(output, offset, b"\"")
}
#[doc(hidden)]
pub const fn credentials_json_bytes<const N: usize>(attributes: &[(&str, &[&str])]) -> [u8; N] {
    assert!(N == credentials_json_size(attributes));
    let mut output = [0; N];
    let mut offset = put(&mut output, 0, b"{\"version\":1,\"attributes\":{");
    let mut i = 0;
    while i < attributes.len() {
        if i != 0 {
            offset = put(&mut output, offset, b",");
        }
        let (attribute, names) = attributes[i];
        offset = put_json(&mut output, offset, attribute);
        offset = put(&mut output, offset, b":{\"env\":[");
        let mut j = 0;
        while j < names.len() {
            if j != 0 {
                offset = put(&mut output, offset, b",");
            }
            offset = put_json(&mut output, offset, names[j]);
            j += 1;
        }
        offset = put(&mut output, offset, b"]}");
        i += 1;
    }
    let _ = put(&mut output, offset, b"}}");
    output
}
#[doc(hidden)]
#[macro_export]
macro_rules! __carina_credentials_json {
    ($($attribute:ident: [$($variable:literal),* $(,)?]),* $(,)?) => {{
        const ATTRIBUTES: &[(&str, &[&str])] = &[$((stringify!($attribute), &[$($variable),*])),*];
        const SIZE: usize = $crate::wasm_guest::credentials_json_size(ATTRIBUTES);
        const BYTES: [u8; SIZE] = $crate::wasm_guest::credentials_json_bytes(ATTRIBUTES);
        match ::core::str::from_utf8(&BYTES) { Ok(value) => value, Err(_) => panic!("invalid credential declaration encoding") }
    }};
}
#[doc(hidden)]
#[macro_export]
macro_rules! __carina_credentials_section {
    ($($attribute:ident: [$($variable:literal),* $(,)?]),* $(,)?) => {
        #[used]
        #[unsafe(link_section = "carina:credentials")]
        static __CARINA_CREDENTIAL_DECLARATION: [u8; $crate::__carina_credentials_json!($($attribute: [$($variable),*]),*).len()] =
            $crate::wasm_guest::egress_json_bytes($crate::__carina_credentials_json!($($attribute: [$($variable),*]),*));
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn const_checker_is_a_strict_subset_of_shared_validation() {
        for pattern in [
            "api.example.com",
            "*.example.com",
            "**.example.com",
            "API.Example.COM.",
            "a-b.com",
        ] {
            assert_eq!(egress_pattern_structure_error(pattern), None, "{pattern}");
            assert!(
                crate::protocol::HostPattern::parse(pattern).is_ok(),
                "{pattern}"
            );
        }

        for pattern in [
            "",
            "api.*.com",
            "a..example.com",
            "169.254.169.254",
            "[::1]",
            "café.example.com",
            "127.1",
            "2130706433",
            "0x7f.1",
            "0177.0.0.1",
            "a_b.com",
            "x\"y.com",
            "host:443",
            "-a.com",
            "a-.com",
        ] {
            assert!(
                egress_pattern_structure_error(pattern).is_some(),
                "{pattern}"
            );
            assert!(
                crate::protocol::HostPattern::parse(pattern).is_err(),
                "{pattern}"
            );
        }

        for pattern in ["*.com", "localhost", "metadata.google.internal"] {
            assert_eq!(egress_pattern_structure_error(pattern), None, "{pattern}");
            assert!(
                crate::protocol::HostPattern::parse(pattern).is_err(),
                "{pattern}"
            );
        }
    }

    #[test]
    fn egress_json_macro_emits_the_versioned_payload() {
        const PAYLOAD: &str =
            crate::__carina_egress_json!("api.example.com", "**.service.example.com");
        assert_eq!(
            PAYLOAD,
            r#"{"version":1,"hosts":["api.example.com","**.service.example.com"]}"#
        );
    }

    #[test]
    fn schema_metadata_error_chain_keeps_the_typed_conversion_detail_once() {
        let identity = carina_core::schema::TypeIdentity::new(Some("test"), ["widget"], "Mode");
        let error = crate::SchemaSerializationError::Convert(
            carina_core::protocol_convert::ProtocolConvertError::OpenEnumWithoutNamespace {
                identity,
            },
        );

        let rendered = render_error_chain(&error);

        assert!(
            rendered.contains("schema protocol conversion failed"),
            "{rendered}"
        );
        assert!(rendered.contains("has no namespace"), "{rendered}");
        assert_eq!(
            rendered.matches("test.widget.Mode").count(),
            1,
            "{rendered}"
        );
    }

    #[test]
    fn mutation_identifier_decode_rejects_empty_wit_string() {
        assert!(matches!(
            wit_to_proto_applied_identifier(String::new()),
            Err(proto::EmptyAppliedIdentifier)
        ));
    }

    #[test]
    fn wit_resource_protocol_directives_are_all_false_without_transport() {
        let directives = protocol_20_default_resource_directives();

        assert!(!directives.force_delete);
        assert!(!directives.create_before_destroy);
        assert!(!directives.prevent_destroy);
    }

    #[test]
    fn malformed_wit_json_container_values_are_rejected() {
        let errors = [
            decode_string_list_val("not json").unwrap_err(),
            decode_list_val("not json").unwrap_err(),
            decode_map_val("not json").unwrap_err(),
            decode_secret_val("not json").unwrap_err(),
        ];

        for (error, variant) in
            errors
                .into_iter()
                .zip(["string-list-val", "list-val", "map-val", "secret-val"])
        {
            let rendered = error.to_string();
            assert!(rendered.contains(variant), "{rendered}");
            assert_eq!(rendered.matches("invalid JSON").count(), 1, "{rendered}");
            assert!(rendered.contains("line 1 column"), "{rendered}");
            assert!(std::error::Error::source(&error).is_none());
        }

        assert!(decode_list_val("{}").is_err());
        assert!(decode_map_val("[]").is_err());
    }

    #[test]
    fn null_wit_json_container_values_are_rejected() {
        assert!(decode_string_list_val("[null]").is_err());
        assert!(decode_list_val("[null]").is_err());
        assert!(decode_map_val(r#"{"key":null}"#).is_err());
        assert!(decode_secret_val("null").is_err());
    }

    #[test]
    fn malformed_secret_error_does_not_expose_payload() {
        let plaintext = "guest-boundary-secret-do-not-log";
        let error = decode_secret_val(&format!("\"{plaintext}"))
            .expect_err("unterminated secret JSON must fail");

        assert!(!error.to_string().contains(plaintext));
        assert!(!format!("{error:?}").contains(plaintext));
        let rendered = error.to_string();
        assert_eq!(rendered.matches("invalid JSON").count(), 1, "{rendered}");
        assert!(rendered.contains("line 1 column"), "{rendered}");
        assert!(std::error::Error::source(&error).is_none());
    }

    #[test]
    fn wrong_container_shapes_do_not_expose_payloads() {
        let plaintext = "guest-wrong-shape-secret-do-not-log";
        let scalar = serde_json::to_string(plaintext).unwrap();
        let errors = [
            decode_string_list_val(&scalar).unwrap_err(),
            decode_list_val(&scalar).unwrap_err(),
            decode_map_val(&scalar).unwrap_err(),
            decode_string_list_val(&format!(r#"[{{"secret":"{plaintext}"}}]"#)).unwrap_err(),
        ];

        for error in errors {
            assert!(!error.to_string().contains(plaintext), "{error}");
            assert!(!format!("{error:?}").contains(plaintext), "{error:?}");
        }
    }

    #[test]
    fn raw_non_finite_float_is_rejected_during_guest_decoding() {
        use std::error::Error;
        for (raw, category) in [
            (f64::NAN, crate::NonFiniteFloatError::NaN),
            (f64::INFINITY, crate::NonFiniteFloatError::PositiveInfinity),
            (
                f64::NEG_INFINITY,
                crate::NonFiniteFloatError::NegativeInfinity,
            ),
        ] {
            let error = decode_float(raw).unwrap_err().prepend_attribute("ratio");
            assert_eq!(
                error
                    .source()
                    .unwrap()
                    .downcast_ref::<crate::NonFiniteFloatError>(),
                Some(&category)
            );
            let rendered = render_error_chain(&error);
            assert_eq!(
                rendered.matches("float-val attribute 'ratio'").count(),
                1,
                "{rendered}"
            );
            assert_eq!(
                rendered.matches(&category.to_string()).count(),
                1,
                "{rendered}"
            );
            assert_eq!(format_wasm_value_decode_error(&error), rendered);
        }
    }

    #[test]
    fn persisted_json_policy_is_structural_and_restores_escaped_user_keys() {
        let digest = "$argon2id$v=19$m=19456,t=2,p=1$c2FsdHNhbHRzYWx0MTIzNA$aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let marker = format!("_secret:{digest}");
        let json = serde_json::json!([
            marker,
            {"$secret": digest},
            {"$$secret": "user"}
        ]);
        let decoded = decode_persisted_list_val(&json.to_string()).expect("decode persisted list");

        assert_eq!(
            decoded,
            proto::PersistedValue::List(vec![
                proto::PersistedValue::String(marker),
                proto::PersistedValue::RedactedSecret(digest.to_string()),
                proto::PersistedValue::Map(std::collections::BTreeMap::from([(
                    "$secret".to_string(),
                    proto::PersistedValue::String("user".to_string()),
                )])),
            ])
        );
    }

    #[test]
    fn persisted_json_encoding_tags_only_typed_redacted_secrets() {
        let digest = "argon2-legacy:73616c74:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let marker = format!("_secret:{digest}");
        let value = proto::PersistedValue::Map(std::collections::BTreeMap::from([
            (
                "plain".to_string(),
                proto::PersistedValue::String(marker.clone()),
            ),
            (
                "typed".to_string(),
                proto::PersistedValue::RedactedSecret(digest.to_string()),
            ),
            (
                "$secret".to_string(),
                proto::PersistedValue::String("user".to_string()),
            ),
        ]));
        let encoded = proto_persisted_value_to_json(&value);

        assert_eq!(encoded["plain"], marker);
        assert_eq!(encoded["typed"], serde_json::json!({"$secret": digest}));
        assert_eq!(encoded["$$secret"], "user");
        let ordinary = proto::Value::Map(std::collections::BTreeMap::from([(
            "$secret".to_string(),
            proto::Value::String(digest.to_string()),
        )]));
        assert_eq!(
            proto_value_to_json(&ordinary),
            serde_json::json!({"$secret": digest}),
            "the ordinary type treats a $secret key as user data",
        );
    }

    #[test]
    fn malformed_persisted_json_tags_and_reserved_keys_are_rejected() {
        for json in [
            serde_json::json!([{"$secret": 42}]),
            serde_json::json!([{"$secret": "digest", "extra": true}]),
            serde_json::json!([{"$reserved": "value"}]),
        ] {
            assert!(decode_persisted_list_val(&json.to_string()).is_err());
        }
    }
}

/// Install the SDK hook before any export decoding or provider construction.
#[cfg(target_arch = "wasm32")]
#[doc(hidden)]
pub fn enter_export() {
    crate::diagnostics::install_panic_hook();
}

#[cfg(test)]
mod credential_declaration_tests {
    #[test]
    fn credentials_macro_emits_version1_ordered_attributes() {
        let json = crate::__carina_credentials_json!(api_token: ["ACME_TOKEN", "ACME_TOKEN_FALLBACK"], opt_token: ["OPT_TOKEN"]);
        let declaration: serde_json::Value = serde_json::from_str(json).unwrap();
        assert_eq!(declaration["version"], 1);
        assert_eq!(
            declaration["attributes"]["api_token"]["env"],
            serde_json::json!(["ACME_TOKEN", "ACME_TOKEN_FALLBACK"])
        );
    }
    #[test]
    fn credentials_macro_without_defaults_is_compatible() {
        assert_eq!(
            crate::__carina_credentials_json!(),
            "{\"version\":1,\"attributes\":{}}"
        );
    }
}
