//! Forward-reference resolution and identifier-scope checks.
//!
//! Extracted from `parser/mod.rs` per #2263 (part 2/2).

use super::ProviderContext;
use super::ast::{ExportParamLike, File, ParsedFile, ProviderConfig};
use super::entry::BindingSeed;
use super::error::{ParseError, undefined_identifier_error};
use super::{ParsedDataSource as DataSource, ParsedResource as Resource, ParsedValue as Value};
#[cfg(test)]
use crate::config_loader::analysis_resolution_context;
use crate::config_loader::{
    ResolutionContext, diagnostics_resolution_context, strict_resolution_context,
};
use crate::parser::ParseErrorLeaf;
use crate::resource::{
    AbsoluteBindingAddress, AccessMissPolicy, AccessPath, BindingAddress, ConcreteValue,
    ConcreteValue as GenericConcreteValue, DeferredValue, DiagnosticSourceLine, InterpolationPart,
    LoopSlot, NoPlaceholder, ParserPlaceholder, RelativeBindingName, UnavailableReason,
    Value as GenericValue, ValueShape,
};
use crate::resource::{DiagnosticPath, DiagnosticScope, ReferencePath};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet};
use thiserror::Error;

type RuntimeValue = GenericValue<NoPlaceholder, AbsoluteBindingAddress>;
type RuntimeProviderConfig = ProviderConfig<NoPlaceholder, AbsoluteBindingAddress>;
type ExecutableProviderConfig =
    ProviderConfig<NoPlaceholder, AbsoluteBindingAddress, super::ResolvedProviderConfigValue>;

type S<B> = GenericValue<ParserPlaceholder, B>;
type V<P, B> = GenericValue<P, B>;
type Bindings<B> = HashMap<String, HashMap<String, S<B>>>;

// Packaging is private to this resolver. Reader kinds never gain these operations.
trait ResolveKind: ValueShape {
    type Operand<B: BindingAddress>;
    fn embed_plain<B: BindingAddress>(value: S<B>) -> V<Self, B>;
    fn project<B: BindingAddress>(value: &V<Self, B>) -> Cow<'_, S<B>>;
    fn split_operand<B: BindingAddress>(value: V<Self, B>) -> (S<B>, Self::Operand<B>);
    fn protect_operand<B: BindingAddress>(
        payload: &crate::resource::SecretPayload<ParserPlaceholder, B>,
        operand: Self::Operand<B>,
    ) -> Self::Operand<B>;
    fn read<B: BindingAddress>(path: &AccessPath<B>, plain_result: S<B>) -> V<Self, B>;
    fn computed<B: BindingAddress>(
        operands: Vec<Self::Operand<B>>,
        plain_result: S<B>,
    ) -> V<Self, B>;
}

impl ResolveKind for ParserPlaceholder {
    type Operand<B: BindingAddress> = ();
    fn embed_plain<B: BindingAddress>(value: S<B>) -> S<B> {
        value
    }
    fn project<B: BindingAddress>(value: &S<B>) -> Cow<'_, S<B>> {
        Cow::Borrowed(value)
    }
    fn split_operand<B: BindingAddress>(value: S<B>) -> (S<B>, ()) {
        (value, ())
    }
    fn protect_operand<B: BindingAddress>(
        _: &crate::resource::SecretPayload<ParserPlaceholder, B>,
        (): (),
    ) {
    }
    fn read<B: BindingAddress>(_: &AccessPath<B>, plain_result: S<B>) -> S<B> {
        plain_result
    }
    fn computed<B: BindingAddress>(_: Vec<()>, plain_result: S<B>) -> S<B> {
        plain_result
    }
}

#[derive(Clone, Copy)]
enum RootKind {
    Full,
    CallsOnly,
}

macro_rules! resolver_events {
    (resolution { $($resolution:ident => $name:literal),* $(,)? }
     storage { $($storage:ident => $storage_name:literal),* $(,)? }) => {
        #[derive(Clone, Copy)]
        pub(crate) enum Event {
            $($resolution,)*
            $(#[cfg(feature = "test-utils")] $storage,)*
        }
        #[cfg(feature = "test-utils")]
        pub(crate) const RESOLUTION_EVENTS: &[&str] = &[$($name,)*];
        #[cfg(feature = "test-utils")]
        pub(crate) const STORAGE_EVENTS: &[&str] = &[$($storage_name,)*];
    };
}
resolver_events! {
    resolution {
        Lookup => "lookup",
        IntegerArithmetic => "integer_arithmetic",
        Interpolation => "interpolation",
        UserFunction => "user_function",
        Builtin => "builtin",
        BuiltinSuccess => "builtin_success",
        Access => "access",
        TakePresent => "take_present",
        LookupHit => "lookup_hit",
        KernelVisit => "kernel_visit",
        CallsOnlyVisit => "calls_only_visit",
        Canonicalize => "canonicalize",
    }
    storage {
        ReferenceEnvelope => "reference_envelope",
        ConversionEnvelope => "conversion_envelope",
        ProjectionVisit => "projection_visit",
    }
}

pub(crate) fn count(event: Event) {
    #[cfg(feature = "test-utils")]
    crate::test_utils::resolver_kind::count(event as usize);
    #[cfg(not(feature = "test-utils"))]
    let _ = event;
}

#[cfg(all(test, feature = "test-utils"))]
mod kind_tests;
#[cfg(feature = "test-utils")]
mod oracle;
#[cfg(feature = "test-utils")]
mod output_kind;
/// Authored provider attribute holding defaults for desired resource tags.
pub const DEFAULT_TAGS_ATTRIBUTE: &str = "default_tags";

mod provider_configuration_sealed {
    pub trait Configuration {}
    pub trait Collection {}
}

/// Resolved construction attributes shared by desired and read/delete providers.
/// This interface deliberately exposes no default tags or raw parser config.
pub trait ProviderConfiguration:
    provider_configuration_sealed::Configuration + Send + Sync
{
    fn name(&self) -> &str;
    fn attributes(&self) -> &super::ConfigurationAttributes<super::ResolvedProviderConfigValue>;
    fn source(&self) -> Option<&crate::provider_source::ProviderSource>;
    fn binding(&self) -> Option<&str>;
    fn is_default(&self) -> bool {
        self.binding().is_none()
    }
}

/// Sealed collection view for provider initialization, which consumes only
/// construction attributes. Desired consumers require `ResolvedProviderConfigs`.
pub trait ProviderConfigurations: provider_configuration_sealed::Collection + Send + Sync {
    type Configuration: ProviderConfiguration + Clone;
    fn configurations(&self) -> &[Self::Configuration];
    fn provider_or_implicit(&self, name: &str) -> Cow<'_, Self::Configuration>;
}

/// An analysis pass either rejects an unsealed input or reports an authored
/// semantic error. A semantic finding always has parser-owned provenance.
#[derive(Debug, thiserror::Error)]
pub enum AnalysisResolutionError {
    #[error(transparent)]
    Invariant(#[from] super::AnalysisTreeError),
    #[error(transparent)]
    Diagnostic(Box<super::Located<ParseError>>),
}

impl AnalysisResolutionError {
    pub(crate) fn from_parse_failure(error: ParseError) -> Self {
        match error {
            ParseError::AtElement(finding) => Self::Diagnostic(finding),
            error @ (ParseError::Located { .. }
            | ParseError::DeferredForBodyTemplate { .. }
            | ParseError::Leaf(_)) => Self::Invariant(super::AnalysisTreeError::new(
                super::AnalysisTreeErrorKind::MissingSyntaxProvenance {
                    element: format!("semantic failure: {error}"),
                },
            )),
        }
    }
}

fn provider_analysis_failure(
    locations: &[HashMap<super::AttributeKey, super::DeclarationLocation>],
    index: usize,
    key: &super::AttributeKey,
    error: ParseError,
) -> AnalysisResolutionError {
    let error = match error {
        ParseError::AtElement(finding) => {
            return AnalysisResolutionError::Diagnostic(finding);
        }
        error @ (ParseError::Located { .. }
        | ParseError::DeferredForBodyTemplate { .. }
        | ParseError::Leaf(_)) => error,
    };
    match locations
        .get(index)
        .and_then(|attributes| attributes.get(key))
    {
        Some(location) => AnalysisResolutionError::Diagnostic(Box::new(super::Located::new(
            location.clone(),
            error,
        ))),
        None => {
            super::AnalysisTreeError::new(super::AnalysisTreeErrorKind::MissingSyntaxProvenance {
                element: format!("provider {index} attribute {key}"),
            })
            .into()
        }
    }
}

trait ProviderAttributeBindingPhase: BindingAddress {
    fn evaluate_resolved_user_function(
        function: &super::UserFunction<Self>,
        functions: &std::sync::Arc<IndexMap<String, super::UserFunction<Self>>>,
        arguments: &[crate::resource::FunctionArgument<ParserPlaceholder, Self>],
        config: &ProviderContext,
        session: Option<&dyn crate::validation::deferred_types::ProviderTypeCheckContext>,
        call_line: usize,
    ) -> Result<GenericValue<ParserPlaceholder, Self>, ParseError>;
}

impl ProviderAttributeBindingPhase for RelativeBindingName {
    fn evaluate_resolved_user_function(
        function: &super::UserFunction<Self>,
        functions: &std::sync::Arc<IndexMap<String, super::UserFunction<Self>>>,
        arguments: &[crate::resource::FunctionArgument<ParserPlaceholder, Self>],
        config: &ProviderContext,
        session: Option<&dyn crate::validation::deferred_types::ProviderTypeCheckContext>,
        call_line: usize,
    ) -> Result<GenericValue<ParserPlaceholder, Self>, ParseError> {
        super::functions::evaluate_resolved_user_function(
            function, functions, arguments, config, session, call_line,
        )
    }
}

impl ProviderAttributeBindingPhase for AbsoluteBindingAddress {
    fn evaluate_resolved_user_function(
        function: &super::UserFunction<Self>,
        functions: &std::sync::Arc<IndexMap<String, super::UserFunction<Self>>>,
        arguments: &[crate::resource::FunctionArgument<ParserPlaceholder, Self>],
        _config: &ProviderContext,
        session: Option<&dyn crate::validation::deferred_types::ProviderTypeCheckContext>,
        call_line: usize,
    ) -> Result<GenericValue<ParserPlaceholder, Self>, ParseError> {
        match session {
            Some(session) => crate::resolver::evaluate_module_resolved_user_function(
                function, arguments, session, call_line,
            ),
            None => Ok(GenericValue::Deferred(
                DeferredValue::ResolvedFunctionCall {
                    function: std::sync::Arc::new(function.clone()),
                    functions: std::sync::Arc::clone(functions),
                    args: arguments.to_vec(),
                    source_line: call_line.into(),
                },
            )),
        }
    }
}

/// One provider configuration whose construction-time attributes have crossed
/// an allowed resolution seam.
///
/// The inner parser value is private so provider construction cannot accept a
/// raw [`ProviderConfig`]. Instances come only from
/// [`resolve_provider_attributes_with_remote`], a checked
/// [`TryFrom`](std::convert::TryFrom) conversion of a deserialized
/// [`SavedProviderConfigs`], or the collection-owned implicit fallback returned
/// only when no block of the requested provider kind is declared.
#[derive(Debug, Clone)]
pub struct ResolvedProviderConfig {
    config: ExecutableProviderConfig,
}

impl ResolvedProviderConfig {
    fn from_resolved(config: RuntimeProviderConfig) -> Result<Self, ProviderConfigInvariantError> {
        let ProviderConfig {
            name,
            attributes,
            default_tags,
            source,
            version,
            revision,
            unresolved_attributes,
            binding,
        } = config;
        let attributes = attributes
            .into_iter()
            .map(|(key, value)| {
                value
                    .into_resolved()
                    .map(|value| (key.clone(), value))
                    .map_err(|_| ProviderConfigInvariantError::UnresolvedSecret {
                        provider: name.clone(),
                        attribute: key,
                    })
            })
            .collect::<Result<_, _>>()?;
        Ok(Self {
            config: ProviderConfig {
                name,
                attributes,
                default_tags,
                source,
                version,
                revision,
                unresolved_attributes,
                binding,
            },
        })
    }

    fn implicit(name: impl Into<String>) -> Self {
        Self {
            config: ProviderConfig {
                name: name.into(),
                attributes: crate::parser::ConfigurationAttributes::new(),
                default_tags: crate::parser::ConfigurationAttributes::new(),
                source: None,
                version: None,
                revision: None,
                unresolved_attributes: crate::parser::ConfigurationAttributes::new(),
                binding: None,
            },
        }
    }

    pub fn name(&self) -> &str {
        &self.config.name
    }

    pub fn attributes(
        &self,
    ) -> &super::ConfigurationAttributes<super::ResolvedProviderConfigValue> {
        &self.config.attributes
    }

    pub fn source(&self) -> Option<&crate::provider_source::ProviderSource> {
        self.config.source.as_ref()
    }

    pub fn binding(&self) -> Option<&str> {
        self.config.binding.as_deref()
    }

    pub fn is_default(&self) -> bool {
        self.config.is_default()
    }

    /// Borrow the serializable parser representation for metadata consumers.
    ///
    /// Provider-construction APIs intentionally do not accept this raw type.
    pub fn as_provider_config(&self) -> &ExecutableProviderConfig {
        &self.config
    }
}

impl provider_configuration_sealed::Configuration for ResolvedProviderConfig {}
impl ProviderConfiguration for ResolvedProviderConfig {
    fn name(&self) -> &str {
        self.name()
    }
    fn attributes(&self) -> &super::ConfigurationAttributes<super::ResolvedProviderConfigValue> {
        self.attributes()
    }
    fn source(&self) -> Option<&crate::provider_source::ProviderSource> {
        self.source()
    }
    fn binding(&self) -> Option<&str> {
        self.binding()
    }
}

/// Provider configurations whose construction-time attributes have crossed an
/// allowed resolution seam.
///
/// There is intentionally no `Default`, `From<Vec<ProviderConfig>>`, or
/// deserialization implementation. Raw parser configs cannot be used for
/// provider construction without first resolving upstream bindings or
/// validating a saved-plan payload.
///
/// ```compile_fail
/// use carina_core::parser::{ProviderConfig, ResolvedProviderConfigs};
///
/// let raw = Vec::<ProviderConfig>::new();
/// let _: ResolvedProviderConfigs = raw.into();
/// ```
#[derive(Debug, Clone)]
pub struct ResolvedProviderConfigs {
    configs: Vec<ResolvedProviderConfig>,
    provider_configs: Vec<RuntimeProviderConfig>,
}

impl ResolvedProviderConfigs {
    fn from_resolved(
        configs: Vec<RuntimeProviderConfig>,
    ) -> Result<Self, ProviderConfigInvariantError> {
        Self::validate_known(&configs)?;
        let resolved = configs
            .iter()
            .cloned()
            .map(ResolvedProviderConfig::from_resolved)
            .collect::<Result<_, _>>()?;
        Ok(Self {
            configs: resolved,
            provider_configs: configs,
        })
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn from_test_configs(
        configs: Vec<RuntimeProviderConfig>,
    ) -> Result<Self, ProviderConfigInvariantError> {
        Self::from_resolved(configs)
    }

    pub fn iter(&self) -> impl Iterator<Item = &ResolvedProviderConfig> {
        self.configs.iter()
    }

    fn find_default(&self, name: &str) -> Option<&ResolvedProviderConfig> {
        self.configs
            .iter()
            .find(|config| config.is_default() && config.name() == name)
    }

    /// Select the configuration for an implicit operation of `name`.
    ///
    /// A default block wins. If the project declares only named instances,
    /// retain the historical first-declaration behavior. The empty fallback
    /// can be produced only here, and only when no block of this provider kind
    /// exists in this already-validated collection.
    pub fn provider_or_implicit(&self, name: &str) -> Cow<'_, ResolvedProviderConfig> {
        self.find_default(name)
            .or_else(|| self.configs.iter().find(|config| config.name() == name))
            .map_or_else(
                || Cow::Owned(ResolvedProviderConfig::implicit(name)),
                Cow::Borrowed,
            )
    }

    /// Borrow the resolved serializable shape used by saved plans and
    /// metadata-only consumers.
    pub fn as_provider_configs(&self) -> &[RuntimeProviderConfig] {
        &self.provider_configs
    }
}

impl provider_configuration_sealed::Collection for ResolvedProviderConfigs {}
impl ProviderConfigurations for ResolvedProviderConfigs {
    type Configuration = ResolvedProviderConfig;
    fn configurations(&self) -> &[Self::Configuration] {
        &self.configs
    }
    fn provider_or_implicit(&self, name: &str) -> Cow<'_, Self::Configuration> {
        self.provider_or_implicit(name)
    }
}

/// Construction inputs for read/delete commands. There is no default-tag
/// field, parser-config projection, or conversion into desired configuration.
///
/// ```
/// use carina_core::{executor::prepare_provider_ready_config,
///     parser::ReadOnlyProviderConfig, provider::ProviderFactory};
/// fn prepare(factory: &dyn ProviderFactory, config: &ReadOnlyProviderConfig) {
///     let _ = prepare_provider_ready_config(factory, config);
/// }
/// ```
///
/// ```compile_fail,E0308
/// use carina_core::{parser::ReadOnlyProviderConfig, provider::merge_default_tags,
///     resource::Resource, schema::SchemaRegistry};
/// fn merge(config: &ReadOnlyProviderConfig, resources: &mut [Resource], schemas: &SchemaRegistry) {
///     merge_default_tags(config, resources, schemas).unwrap();
/// }
/// ```
#[derive(Debug, Clone)]
pub struct ReadOnlyProviderConfig {
    name: String,
    attributes: super::ConfigurationAttributes<super::ResolvedProviderConfigValue>,
    source: Option<crate::provider_source::ProviderSource>,
    binding: Option<String>,
}

impl ReadOnlyProviderConfig {
    fn implicit(name: &str) -> Self {
        Self {
            name: name.into(),
            attributes: super::ConfigurationAttributes::new(),
            source: None,
            binding: None,
        }
    }
}
impl provider_configuration_sealed::Configuration for ReadOnlyProviderConfig {}
impl ProviderConfiguration for ReadOnlyProviderConfig {
    fn name(&self) -> &str {
        &self.name
    }
    fn attributes(&self) -> &super::ConfigurationAttributes<super::ResolvedProviderConfigValue> {
        &self.attributes
    }
    fn source(&self) -> Option<&crate::provider_source::ProviderSource> {
        self.source.as_ref()
    }
    fn binding(&self) -> Option<&str> {
        self.binding.as_deref()
    }
}

/// Resolved read/delete configuration cannot authorize desired-input dispatch.
/// It never resolves or stores provider defaults.
///
/// read_only_configs_cannot_authorize_desired_inputs:
/// ```compile_fail,E0308
/// use carina_core::{executor::LiveExecutionInput, parser::ReadOnlyProviderConfigs};
/// fn dispatch<'a>(input: &mut LiveExecutionInput<'a>, configs: &'a ReadOnlyProviderConfigs) {
///     input.provider_configs = configs;
/// }
/// ```
/// ```compile_fail,E0599
/// use carina_core::parser::ReadOnlyProviderConfigs;
/// fn strip(configs: &ReadOnlyProviderConfigs) {
///     let _ = configs.as_provider_configs();
/// }
/// ```
#[derive(Debug, Clone)]
pub struct ReadOnlyProviderConfigs {
    configs: Vec<ReadOnlyProviderConfig>,
}
impl provider_configuration_sealed::Collection for ReadOnlyProviderConfigs {}
impl ProviderConfigurations for ReadOnlyProviderConfigs {
    type Configuration = ReadOnlyProviderConfig;
    fn configurations(&self) -> &[Self::Configuration] {
        &self.configs
    }
    fn provider_or_implicit(&self, name: &str) -> Cow<'_, Self::Configuration> {
        self.configs
            .iter()
            .find(|config| config.is_default() && config.name() == name)
            .or_else(|| self.configs.iter().find(|config| config.name() == name))
            .map_or_else(
                || Cow::Owned(ReadOnlyProviderConfig::implicit(name)),
                Cow::Borrowed,
            )
    }
}

/// Provider configurations crossing the saved-plan serialization seam.
///
/// The transparent representation preserves the historical JSON array shape.
/// Values can be created only from already-resolved configs or by
/// deserialization; converting them back to [`ResolvedProviderConfigs`]
/// revalidates every construction-time attribute.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(transparent)]
#[serde(bound(
    serialize = "P: crate::resource::PlanValueKind",
    deserialize = "P: crate::resource::PlanValueKind"
))]
pub struct SavedProviderConfigs<P: crate::resource::PlanValueKind = crate::resource::SnapshotLeaf>(
    Vec<ProviderConfig<P, AbsoluteBindingAddress>>,
);

#[derive(Clone, Copy)]
enum ProviderConfigSection {
    DefaultTag,
    UnresolvedAttribute,
}

const PROVIDER_CONFIG_SECTIONS: [ProviderConfigSection; 2] = [
    ProviderConfigSection::DefaultTag,
    ProviderConfigSection::UnresolvedAttribute,
];

fn provider_config_section<P: crate::resource::ValueKind>(
    config: &ProviderConfig<P, AbsoluteBindingAddress>,
    section: ProviderConfigSection,
) -> &super::ConfigurationAttributes<crate::resource::PublicValue<P>> {
    match section {
        ProviderConfigSection::DefaultTag => &config.default_tags,
        ProviderConfigSection::UnresolvedAttribute => &config.unresolved_attributes,
    }
}

fn provider_config_section_mut<P: crate::resource::ValueKind>(
    config: &mut ProviderConfig<P, AbsoluteBindingAddress>,
    section: ProviderConfigSection,
) -> &mut super::ConfigurationAttributes<crate::resource::PublicValue<P>> {
    match section {
        ProviderConfigSection::DefaultTag => &mut config.default_tags,
        ProviderConfigSection::UnresolvedAttribute => &mut config.unresolved_attributes,
    }
}

fn provider_config_secret_location<P: crate::resource::ValueKind>(
    config: &ProviderConfig<P, AbsoluteBindingAddress>,
    section: ProviderConfigSection,
    key: &super::AttributeKey,
) -> String {
    match section {
        ProviderConfigSection::UnresolvedAttribute => {
            format!("provider {}.{key}", config.name)
        }
        ProviderConfigSection::DefaultTag => {
            format!(
                "provider {}.{}",
                config.name,
                ResolvedProviderConfigs::default_tag_attribute(key)
            )
        }
    }
}

impl<P: crate::resource::PlanValueKind> SavedProviderConfigs<P> {
    pub fn as_provider_configs(&self) -> &[ProviderConfig<P, AbsoluteBindingAddress>] {
        &self.0
    }

    pub fn contains_redacted_secret(&self) -> bool {
        self.0.iter().any(|config| {
            config.attributes.values().any(|value| match value {
                super::ProviderConfigValue::Resolved(value) => {
                    crate::value::contains_redacted_secret(value)
                }
                super::ProviderConfigValue::Saved(_) => true,
                super::ProviderConfigValue::Authored(_) | super::ProviderConfigValue::Unjudged => {
                    false
                }
            }) || config
                .default_tags
                .values()
                .chain(config.unresolved_attributes.values())
                .any(|value| crate::value::contains_redacted_secret(value))
        })
    }

    pub fn redact_secrets(&self) -> Result<SavedProviderConfigs, crate::value::SerializationError> {
        let configs = self
            .0
            .iter()
            .map(|config| {
                let mut out = config.try_map_value_stage(&mut |value| {
                    Ok::<_, crate::value::SerializationError>(
                        crate::resource::state_value_snapshot(value),
                    )
                })?;
                out.attributes = config.attributes.try_map(|value| value.redact())?;
                Ok::<_, crate::value::SerializationError>(out)
            })
            .collect::<Result<_, _>>()?;
        Ok(SavedProviderConfigs(configs))
    }
}

impl SavedProviderConfigs {
    pub fn rehydrate_secrets(
        &self,
        evaluated: &Self,
    ) -> Result<SavedProviderConfigs<NoPlaceholder>, crate::value::SecretRehydrationSiteError> {
        let configs = self
            .0
            .iter()
            .map(|saved| {
                let candidate = evaluated.0.iter().find(|candidate| {
                    candidate.name == saved.name && candidate.binding == saved.binding
                });
                let mut out = ProviderConfig {
                    name: saved.name.clone(),
                    binding: saved.binding.clone(),
                    source: saved.source.clone(),
                    version: saved.version.clone(),
                    revision: saved.revision.clone(),
                    attributes: super::ConfigurationAttributes::new(),
                    default_tags: super::ConfigurationAttributes::new(),
                    unresolved_attributes: super::ConfigurationAttributes::new(),
                };
                for (key, value) in &saved.attributes {
                    let candidate = candidate.and_then(|config| config.attributes.get(key));
                    out.attributes.insert(
                        key.clone(),
                        value.rehydrate(candidate, &saved.name, &key.to_string())?,
                    );
                }
                for section in PROVIDER_CONFIG_SECTIONS {
                    for (key, value) in provider_config_section(saved, section) {
                        let location = provider_config_secret_location(saved, section, key);
                        let candidate = candidate
                            .and_then(|candidate| {
                                provider_config_section(candidate, section).get(key)
                            })
                            .map(|value| value.to_value_at(&location))
                            .transpose()?;
                        let restored = crate::value::rehydrate_secret_entry(
                            value,
                            candidate.as_ref(),
                            location.clone(),
                            crate::value::SecretRehydrationCandidate::Evaluated,
                        )?;
                        let restored = match restored {
                            Some(value) => value,
                            None => value.to_value_at(location)?,
                        };
                        provider_config_section_mut(&mut out, section)
                            .insert(key.clone(), crate::resource::PublicValue::admit(restored)?);
                    }
                }
                Ok(out)
            })
            .collect::<Result<_, crate::value::SecretRehydrationSiteError>>()?;
        Ok(SavedProviderConfigs(configs))
    }
}

impl From<&ResolvedProviderConfigs> for SavedProviderConfigs {
    fn from(configs: &ResolvedProviderConfigs) -> Self {
        Self(
            configs
                .provider_configs
                .iter()
                .map(|config| {
                    config.try_map_value_stage(&mut |value| {
                        Ok::<_, crate::resource::SecretInPublicPosition>(value.to_snapshot())
                    })
                })
                .collect::<Result<_, _>>()
                .expect("infallible snapshot projection"),
        )
    }
}

impl<P: crate::resource::PlanValueKind> TryFrom<SavedProviderConfigs<P>>
    for ResolvedProviderConfigs
{
    type Error = ProviderConfigInvariantError;
    fn try_from(configs: SavedProviderConfigs<P>) -> Result<Self, Self::Error> {
        let configs = configs
            .0
            .into_iter()
            .map(|config| {
                config.try_map_value_stage(&mut |value| {
                    crate::resource::state_value_snapshot(value)
                        .to_value_at(format!("provider {}", config.name))
                })
            })
            .collect::<Result<_, _>>()
            .map_err(ProviderConfigInvariantError::UnavailableSecret)?;
        Self::from_resolved(configs)
    }
}

#[cfg(test)]
mod saved_provider_config_secret_tests {
    use super::*;

    fn provider(token: &str) -> RuntimeProviderConfig {
        ProviderConfig {
            name: "mock".to_string(),
            attributes: (IndexMap::<String, _>::from([(
                "token".to_string(),
                GenericValue::Concrete(GenericConcreteValue::String(token.into())),
            )]))
            .try_into()
            .unwrap(),
            default_tags: (IndexMap::<String, _>::from([(
                "Token".to_string(),
                GenericValue::Concrete(GenericConcreteValue::String(token.into())),
            )]))
            .try_into()
            .unwrap(),
            source: None,
            version: None,
            revision: None,
            unresolved_attributes: crate::parser::ConfigurationAttributes::new(),
            binding: Some("secondary".to_string()),
        }
    }

    #[test]
    fn issue_4304_3a_review5_whole_map_wrong_shape_has_a_typed_provider_error() {
        let mut config = provider("unused");
        config.attributes.clear();
        config.default_tags.clear();
        config.unresolved_attributes.insert(
            DEFAULT_TAGS_ATTRIBUTE,
            crate::resource::PublicValue::admit(RuntimeValue::Concrete(
                GenericConcreteValue::String("private-invalid-map".into()),
            ))
            .unwrap(),
        );
        let file = crate::parser::ExpandedInferredFile {
            providers: vec![config],
            ..Default::default()
        };
        let context = ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let error = crate::validation::deferred_types::with_session_for_test(&context, |session| {
            ResolvedProviderConfigs::resolve_with_remote(
                &file,
                &crate::upstream_exports::remote_bindings_for_test(HashMap::new()),
                session,
                &crate::parser::PreReadProviderSecrets::new([]),
            )
        })
        .unwrap_err();
        assert!(
            matches!(&error, ProviderConfigResolutionError::Invariant(_)),
            "{error:?}"
        );
        assert_eq!(
            error.to_string(),
            "provider mock: default_tags must resolve to a map"
        );
        assert!(!format!("{error:?}").contains("private-invalid-map"));
    }

    #[test]
    fn issue_4304_3a_cleanup_provider_knownness_has_one_error_shape() {
        let mut config = provider("unused");
        config.attributes.clear();
        config.default_tags = [(
            "Owner",
            RuntimeValue::root_resource_ref("management", "owner", vec![]),
        )]
        .into_iter()
        .map(|(key, value)| (key, crate::resource::PublicValue::admit(value).unwrap()))
        .collect();
        let live = ResolvedProviderConfigs::from_resolved(vec![config.clone()]).unwrap_err();
        let editor = ResolvedProviderConfigs::validate_known(&[config]).unwrap_err();
        assert_eq!(live.to_string(), editor.to_string());
        assert!(
            !live.to_string().to_ascii_lowercase().contains("wasm"),
            "{live}"
        );
    }

    #[test]
    fn issue_4304_3a_review2_live_and_saved_configs_report_all_unknown_inputs() {
        let unknown = || RuntimeValue::root_resource_ref("management", "computed", vec![]);
        let configs = [None, Some("secondary")]
            .into_iter()
            .map(|binding| {
                let mut config = provider("unused");
                config.binding = binding.map(str::to_owned);
                config.attributes = [("token", unknown()), ("region", unknown())]
                    .into_iter()
                    .map(|(key, value)| (key, crate::resource::PublicValue::admit(value).unwrap()))
                    .collect();
                config.default_tags = [("Owner", unknown()), ("Team", unknown())]
                    .into_iter()
                    .map(|(key, value)| (key, crate::resource::PublicValue::admit(value).unwrap()))
                    .collect();
                config
            })
            .collect::<Vec<_>>();
        let saved: SavedProviderConfigs = serde_json::from_value(
            serde_json::to_value(snapshot_configs(&SavedProviderConfigs(configs.clone()))).unwrap(),
        )
        .unwrap();
        let file = crate::parser::ExpandedInferredFile {
            providers: configs.clone(),
            ..Default::default()
        };
        let context = ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let live = crate::validation::deferred_types::with_session_for_test(&context, |session| {
            resolve_provider_attributes_with_remote(
                &file,
                &crate::upstream_exports::remote_bindings_for_test(HashMap::new()),
                session,
                &crate::parser::PreReadProviderSecrets::new([]),
            )
        })
        .unwrap_err();
        let ProviderConfigResolutionError::Invariant(live) = live else {
            panic!("expected typed live knownness findings, got {live:?}")
        };
        for error in [
            live,
            ResolvedProviderConfigs::from_resolved(configs.clone()).unwrap_err(),
            ResolvedProviderConfigs::validate_known(&configs).unwrap_err(),
            ResolvedProviderConfigs::try_from(saved).unwrap_err(),
        ] {
            let findings = error.into_findings();
            assert_eq!(
                findings.len(),
                8,
                "all providers/attributes/tags: {findings:?}"
            );
            for slot in ["token", "region", "default_tags.Owner", "default_tags.Team"] {
                assert_eq!(
                    findings
                        .iter()
                        .filter(|finding| matches!(finding,
                            ProviderConfigInvariantError::UnresolvedAttribute { attribute, .. }
                            if attribute == slot
                        ))
                        .count(),
                    2,
                    "{findings:?}"
                );
            }
        }
    }

    #[test]
    fn issue_4304_3a_cleanup_default_tag_resolution_includes_cause_once() {
        let error = ProviderConfigInvariantError::DefaultTagResolution {
            provider: "mock".into(),
            key: "Owner".into(),
            error: Box::new(crate::resolver::ResolutionError::Message(
                "resolution cause".into(),
            )),
        };
        assert_eq!(error.to_string().matches("resolution cause").count(), 1);
    }

    #[test]
    fn provider_config_gate_rejects_coalesce_with_known_collection_children() {
        for value in crate::resource::known_value_gate_tests::coalesces() {
            let Ok(value) = crate::resource::PublicValue::admit(value) else {
                continue;
            };
            let mut config = provider("unused");
            config.attributes = [("token", value)].into_iter().collect();
            assert!(matches!(
                ResolvedProviderConfigs::validate_known(&[config]),
                Err(ProviderConfigInvariantError::UnresolvedAttribute { error, .. })
                    if matches!(*error, ProviderConfigValueError::Deferred { .. })
            ));
        }
    }

    fn snapshot_configs(configs: &SavedProviderConfigs<NoPlaceholder>) -> SavedProviderConfigs {
        SavedProviderConfigs(
            configs
                .0
                .iter()
                .map(|config| {
                    config
                        .try_map_value_stage(&mut |value| {
                            Ok::<_, crate::resource::SecretInPublicPosition>(value.to_snapshot())
                        })
                        .expect("infallible saved config projection")
                })
                .collect(),
        )
    }

    #[test]
    fn rehydrate_secrets_reconstructs_all_provider_sections() {
        let mut config = provider("public-token");
        config.source = Some("example/mock".parse().unwrap());
        config.version = Some(crate::version_constraint::VersionConstraint::parse("^1.0").unwrap());
        config.unresolved_attributes.insert(
            DEFAULT_TAGS_ATTRIBUTE,
            crate::resource::PublicValue::admit(RuntimeValue::Concrete(
                GenericConcreteValue::String("unresolved-public-value".into()),
            ))
            .unwrap(),
        );
        let saved = snapshot_configs(&SavedProviderConfigs(vec![config.clone()]));
        let restored = saved.rehydrate_secrets(&saved).unwrap();
        crate::assert_differ_eq!(restored.as_provider_configs(), [config].as_slice());
    }
}

/// Provider construction has one knownness rule for live, saved and editor
/// inputs. Diagnostics inspect cached Knowledge sites, never a second value walk.
fn require_provider_config_known<P: crate::resource::PlaceholderKind, B: BindingAddress>(
    value: &GenericValue<P, B>,
) -> Result<(), ProviderConfigValueError> {
    use crate::resource::knowledge::{KnowledgeContext, KnowledgeError, WaitOn};
    let classification = value
        .knowledge(&KnowledgeContext::validation())
        .map_err(|error| ProviderConfigValueError::Knowledge(Box::new(error.into())))?
        .into_classification();
    classification.project_known(|classification| {
        if let Some(error) = classification.failure() {
            return ProviderConfigValueError::Knowledge(Box::new(error.into()));
        }
        let sites = classification.sites().collect::<Vec<_>>();
        let dependencies = sites.iter().filter_map(|site| {
            site.inspect(|_, _, wait| -> Result<(), crate::resource::SecretDiagnosticError<String>> {
                let dependency = match wait {
                    WaitOn::Resource(path) => path.to_dot_string(),
                    WaitOn::Binding(binding) => binding.to_string(),
                    _ => return Ok(()),
                };
                Err(crate::resource::SecretDiagnosticError::Public(dependency))
            }).err()
        }).collect();
        ProviderConfigValueError::Deferred {
            dependencies: ProviderConfigDependencies(dependencies),
            error: Box::new(KnowledgeError::UnresolvedAtBoundary { sites }.into()),
        }
    }).map(|_| ())
}

#[derive(Debug)]
pub struct ProviderConfigDependencies(Vec<crate::resource::SecretDiagnosticError<String>>);
impl std::fmt::Display for ProviderConfigDependencies {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for dependency in &self.0 {
            write!(
                f,
                "; unresolved reference {}",
                crate::provider_text::DiagnosticText::new(dependency.to_string())
            )?;
        }
        Ok(())
    }
}

#[derive(Debug, Error)]
pub enum ProviderConfigValueError {
    #[error(transparent)]
    Knowledge(Box<crate::resource::knowledge::KnowledgeDiagnostic>),
    #[error("provider config is unresolved{dependencies}")] // error-chain: caller-renders-sources
    Deferred {
        dependencies: ProviderConfigDependencies,
        #[source]
        error: Box<crate::resource::knowledge::KnowledgeDiagnostic>,
    },
}

#[derive(Debug, Error)]
pub enum ProviderConfigInvariantError {
    #[error(
        "provider {provider}: secret attribute {attribute} must be resolved before provider construction"
    )]
    UnresolvedSecret {
        provider: String,
        attribute: super::AttributeKey,
    },
    #[error(transparent)]
    Findings(ProviderConfigFindings),

    #[error(transparent)]
    UnavailableSecret(#[from] crate::resource::UnavailableSecretError),

    #[error("provider {provider}: {attribute} must resolve to a map")]
    ExpectedMap {
        provider: String,
        attribute: super::AttributeKey,
    },

    // Composite leaf: retain the typed knownness error and render it once.
    #[error("provider {provider}: {attribute}: {error}")]
    UnresolvedAttribute {
        provider: String,
        attribute: super::AttributeKey,
        error: Box<ProviderConfigValueError>,
    },

    // Composite leaf, like UnresolvedAttribute: keep the typed cause and render it once.
    #[error("provider {provider}: {attribute}: {error}", attribute = ResolvedProviderConfigs::default_tag_attribute(.key))]
    DefaultTagResolution {
        provider: String,
        key: super::AttributeKey,
        error: Box<crate::resolver::ResolutionError>,
    },
}

/// A terminal collection owns every typed provider-config finding.
#[derive(Debug)]
pub struct ProviderConfigFindings(Vec<ProviderConfigInvariantError>);

impl std::fmt::Display for ProviderConfigFindings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (index, error) in self.0.iter().enumerate() {
            if index != 0 {
                writeln!(f)?;
            }
            write!(f, "{error}")?;
        }
        Ok(())
    }
}
impl std::error::Error for ProviderConfigFindings {}

impl ProviderConfigInvariantError {
    fn collect(errors: Vec<Self>) -> Result<(), Self> {
        match errors.len() {
            0 => Ok(()),
            1 => Err(errors.into_iter().next().expect("one finding")),
            _ => Err(Self::Findings(ProviderConfigFindings(errors))),
        }
    }

    pub fn into_findings(self) -> Vec<Self> {
        match self {
            Self::Findings(errors) => errors.0,
            error => vec![error],
        }
    }

    /// Borrow each typed finding for structured diagnostic transports.
    pub fn findings(&self) -> &[Self] {
        match self {
            Self::Findings(errors) => &errors.0,
            error => std::slice::from_ref(error),
        }
    }
}

impl ResolvedProviderConfigs {
    /// Canonical diagnostic slot for a provider default.
    pub fn default_tag_attribute(key: &super::AttributeKey) -> super::AttributeKey {
        key.clone()
            .with_diagnostic_prefix(&format!("{DEFAULT_TAGS_ATTRIBUTE}."))
    }

    /// Shared upstream-only exception; mixed local/apply references are not exempt.
    pub fn references_only<P: crate::resource::ValueKind, B: BindingAddress>(
        value: &GenericValue<P, B>,
        bindings: &HashSet<String>,
    ) -> bool {
        Self::references_within(value, bindings).is_some()
    }

    /// Retain the references that justify the upstream-only exception so its
    /// diagnostic does not name unrelated missing bindings.
    fn references_within<P: crate::resource::ValueKind, B: BindingAddress>(
        value: &GenericValue<P, B>,
        bindings: &HashSet<String>,
    ) -> Option<HashSet<B>> {
        let mut references = HashSet::new();
        value.visit_resource_refs(&mut |path, _| {
            path.binding_key().record_graph_key(&mut references)
        });
        value.visit_binding_refs(&mut |binding| binding.record_graph_key(&mut references));
        (!references.is_empty()
            && references
                .iter()
                .all(|binding| bindings.contains(binding.as_str())))
        .then_some(references)
    }

    /// Frontends cannot fetch upstream state. Resolve local defaults only and
    /// apply the same construction-time knownness rule used by the constructor.
    pub fn validate_default_tag_knownness<
        P: crate::resource::PlaceholderKind,
        B: BindingAddress,
    >(
        providers: &[ProviderConfig<P, B>],
        upstream: &HashSet<String>,
        bindings: &crate::binding_index::ResolvedBindings<P, B>,
        session: &dyn crate::validation::deferred_types::ProviderTypeCheckContext,
    ) -> Result<(), ProviderConfigInvariantError> {
        let mut errors = Vec::new();
        for provider in providers {
            for (key, value) in &provider.default_tags {
                if Self::references_only(value, upstream) {
                    continue;
                }
                let result = crate::resolver::resolve_deferred_ref_value(value, bindings, session)
                    .map_err(|error| ProviderConfigInvariantError::DefaultTagResolution {
                        provider: provider.name.clone(),
                        key: key.clone(),
                        error: Box::new(error),
                    })
                    .and_then(|resolved| {
                        Self::check_value(
                            &provider.name,
                            &Self::default_tag_attribute(key),
                            &resolved,
                        )
                    });
                if let Err(error) = result {
                    errors.push(error);
                }
            }
        }
        ProviderConfigInvariantError::collect(errors)
    }

    fn check_value<P: crate::resource::PlaceholderKind, B: BindingAddress>(
        provider: &str,
        attribute: &super::AttributeKey,
        value: &GenericValue<P, B>,
    ) -> Result<(), ProviderConfigInvariantError> {
        require_provider_config_known(value).map_err(|error| {
            ProviderConfigInvariantError::UnresolvedAttribute {
                provider: provider.into(),
                attribute: attribute.clone(),
                error: Box::new(error),
            }
        })
    }

    /// Check construction-time knownness without constructing provider instances.
    pub fn validate_known<P: crate::resource::PlaceholderKind, B: BindingAddress>(
        configs: &[ProviderConfig<P, B>],
    ) -> Result<(), ProviderConfigInvariantError> {
        let mut errors = Vec::new();
        for provider in configs {
            for (attribute, value) in &provider.attributes {
                match value {
                    super::ProviderConfigValue::Resolved(value) => {
                        if let Err(error) = Self::check_value(&provider.name, attribute, value) {
                            errors.push(error);
                        }
                    }
                    super::ProviderConfigValue::Authored(_)
                    | super::ProviderConfigValue::Saved(_)
                    | super::ProviderConfigValue::Unjudged => {
                        errors.push(ProviderConfigInvariantError::UnresolvedSecret {
                            provider: provider.name.clone(),
                            attribute: attribute.clone(),
                        })
                    }
                }
            }
            for (key, value) in &provider.default_tags {
                if let Err(error) =
                    Self::check_value(&provider.name, &Self::default_tag_attribute(key), value)
                {
                    errors.push(error);
                }
            }
        }
        ProviderConfigInvariantError::collect(errors)
    }
}

/// Failure while resolving a parsed provider configuration.
#[derive(Debug, Error)]
pub enum ProviderConfigResolutionError {
    #[error(transparent)]
    Secret(#[from] crate::validation::provider_secrets::ProviderSecretResolutionError),
    #[error(transparent)]
    Parse(#[from] ParseError),
    #[error(transparent)]
    Invariant(#[from] ProviderConfigInvariantError),
    #[error(transparent)]
    Value(#[from] crate::resolver::ResolutionError),
    #[error(transparent)]
    Placeholder(#[from] crate::resource::LeftoverPlaceholder),
}

/// Mutable pre-apply traversal — the resolver mutates `attributes` and
/// `dependency_bindings` of every resource whose references are resolved
/// **before** apply: managed [`Resource`]s and [`DataSource`]s.
///
/// `LiveComposition` is excluded on purpose — a composition resource's
/// attributes may carry refs whose resolution is deferred to the
/// post-apply path, so the pre-apply resolver must never rewrite them
/// (carina#3181; see the `composition.rs` module doc).
/// Pre-apply mutable accessors. Self-contained since #3308 retired
/// the `ResourceLike` trait — this trait keeps the read+write surface
/// the pre-apply resolver needs while staying scoped to the two
/// types that actually go through it ([`Resource`] and [`DataSource`]).
trait PreApplyResourceMut {
    fn id(&self) -> &crate::resource::ResourceId;
    fn attributes(&self) -> &IndexMap<String, Value>;
    fn dependency_bindings(&self) -> &BTreeSet<RelativeBindingName>;
    fn attributes_mut(&mut self) -> &mut IndexMap<String, Value>;
    fn authored_slots_mut(&mut self) -> &mut super::retained::AuthoredSlots;
    fn directives_mut(&mut self) -> &mut crate::resource::AuthoredDirectives;
    fn dependency_bindings_mut(&mut self) -> &mut BTreeSet<RelativeBindingName>;
    fn declaration(&self) -> &super::DeclarationProvenance;
}

impl PreApplyResourceMut for Resource {
    fn declaration(&self) -> &super::DeclarationProvenance {
        &self.declaration
    }
    fn id(&self) -> &crate::resource::ResourceId {
        &self.id
    }
    fn attributes(&self) -> &IndexMap<String, Value> {
        &self.attributes
    }
    fn dependency_bindings(&self) -> &BTreeSet<RelativeBindingName> {
        &self.dependencies.value_bindings
    }
    fn authored_slots_mut(&mut self) -> &mut super::retained::AuthoredSlots {
        &mut self.authored_slots
    }
    fn attributes_mut(&mut self) -> &mut IndexMap<String, Value> {
        &mut self.attributes
    }
    fn directives_mut(&mut self) -> &mut crate::resource::AuthoredDirectives {
        &mut self.directives
    }
    fn dependency_bindings_mut(&mut self) -> &mut BTreeSet<RelativeBindingName> {
        &mut self.dependencies.value_bindings
    }
}

impl PreApplyResourceMut for DataSource {
    fn declaration(&self) -> &super::DeclarationProvenance {
        &self.declaration
    }
    fn id(&self) -> &crate::resource::ResourceId {
        &self.id
    }
    fn attributes(&self) -> &IndexMap<String, Value> {
        &self.attributes
    }
    fn dependency_bindings(&self) -> &BTreeSet<RelativeBindingName> {
        &self.dependencies.value_bindings
    }
    fn authored_slots_mut(&mut self) -> &mut super::retained::AuthoredSlots {
        &mut self.authored_slots
    }
    fn attributes_mut(&mut self) -> &mut IndexMap<String, Value> {
        &mut self.attributes
    }
    fn directives_mut(&mut self) -> &mut crate::resource::AuthoredDirectives {
        &mut self.directives
    }
    fn dependency_bindings_mut(&mut self) -> &mut BTreeSet<RelativeBindingName> {
        &mut self.dependencies.value_bindings
    }
}

/// Mutable iterator over the pre-apply resolvable resources — managed
/// resources then data sources (carina#3181). Used by the resolver to
/// rewrite refs in place across both typed slices in one walk.
fn iter_pre_apply_resources_mut<E>(
    parsed: &mut File<E>,
) -> impl Iterator<Item = &mut dyn PreApplyResourceMut> + '_ {
    parsed
        .resources
        .iter_mut()
        .map(|r| r as &mut dyn PreApplyResourceMut)
        .chain(
            parsed
                .data_sources
                .iter_mut()
                .map(|d| d as &mut dyn PreApplyResourceMut),
        )
}

/// Resolve resource references in a ParsedFile
/// This replaces ResourceRef values with the actual attribute values from referenced resources
pub fn resolve_resource_refs(
    parsed: &mut ParsedFile,
    config: &ProviderContext,
) -> Result<(), ParseError> {
    resolve_resource_refs_with_config(parsed, config)
}

/// Resolve resource references with the given parser configuration.
///
/// `parsed.user_functions` is consulted when resolving `Value::Deferred(DeferredValue::FunctionCall)`
/// values — a name that isn't a builtin but is a user-defined function in
/// the merged directory parse triggers user-fn evaluation here, even when
/// the per-file parse couldn't evaluate it because the `fn` declaration
/// lived in a sibling `.crn` (#2444).
pub fn resolve_resource_refs_with_config<E: ExportParamLike>(
    parsed: &mut File<E>,
    config: &ProviderContext,
) -> Result<(), ParseError> {
    resolve_resource_refs_in_context(parsed, config, None, strict_resolution_context())
}

/// Resolve pending checks with the same session used for declaration checks.
pub fn resolve_resource_refs_in_session<E: ExportParamLike>(
    parsed: &mut File<E>,
    session: &dyn crate::validation::deferred_types::ProviderTypeCheckContext,
) -> Result<(), AnalysisResolutionError> {
    super::AnalysisTree::try_from_file(parsed)?;
    resolve_resource_refs_in_context(
        parsed,
        session.catalog(),
        Some(session),
        strict_resolution_context(),
    )
    .map_err(AnalysisResolutionError::from_parse_failure)
}

/// Resolve a copy of the already sealed input. The original remains a valid
/// read-only analysis view; no independently supplied raw file can bypass it.
///
/// ```compile_fail,E0308
/// use carina_core::parser::{ParsedFile, resolve_resource_refs_from_analysis};
/// use carina_core::validation::deferred_types::ProviderTypeCheckContext;
/// fn resolve(file: &ParsedFile, session: &dyn ProviderTypeCheckContext) {
///     resolve_resource_refs_from_analysis(file, session);
/// }
/// ```
pub fn resolve_resource_refs_from_analysis<E: ExportParamLike + Clone>(
    tree: &super::AnalysisTree<
        '_,
        ParserPlaceholder,
        ParserPlaceholder,
        super::ParsedDeferredForPhase<ParserPlaceholder, RelativeBindingName>,
        RelativeBindingName,
        E,
    >,
    session: &dyn crate::validation::deferred_types::ProviderTypeCheckContext,
) -> Result<File<E>, AnalysisResolutionError> {
    let mut parsed = tree.file().clone();
    resolve_resource_refs_in_context(
        &mut parsed,
        session.catalog(),
        Some(session),
        strict_resolution_context(),
    )
    .map_err(AnalysisResolutionError::from_parse_failure)?;
    Ok(parsed)
}

/// Parser/module-loader evaluation before the analysis boundary is sealed.
pub(crate) fn resolve_resource_refs_in_session_unsealed<E: ExportParamLike>(
    parsed: &mut File<E>,
    session: &dyn crate::validation::deferred_types::ProviderTypeCheckContext,
    resolution: ResolutionContext,
) -> Result<(), ParseError> {
    resolve_resource_refs_in_context(parsed, session.catalog(), Some(session), resolution)
}

/// Evaluate deferred function calls in the raw resource snapshot retained for
/// identity and dependency provenance, while leaving ordinary references in
/// expression form. Sibling functions require the directory-merged function
/// table, so this runs after file merge rather than during each file's parse.
pub(crate) fn resolve_snapshot_function_calls_in_context(
    parsed: &mut ParsedFile,
    config: &ProviderContext,
    resolution: ResolutionContext,
) -> Result<(), ParseError> {
    let mut binding_map: HashMap<String, HashMap<String, Value>> = HashMap::new();
    for resource in parsed.iter_top_level_resources() {
        if let Some(binding) = resource.binding() {
            binding_map.insert(binding.to_string(), resource.resolved_attributes());
        }
    }

    let mut fn_ctx = super::ParseContext::for_evaluation(config);
    fn_ctx.replace_user_functions(parsed.user_functions.clone());

    // This snapshot preserves authored references for identity/dependency
    // provenance; it is not a second validation surface. Provider-backed
    // annotations cannot be classified in the bootstrap context, and the
    // resolved tree runs their authoritative checks after schemas load.
    // Evaluate the same function bodies here without annotations so the raw
    // snapshot does not retain a user-function call that plan-time value
    // resolution would later mistake for an unknown builtin.
    for function in fn_ctx.user_functions_mut().values_mut() {
        for parameter in &mut function.params {
            parameter.param_type = None;
        }
        function.return_type = None;
    }
    for resource in iter_pre_apply_resources_mut(parsed) {
        for value in resource.attributes_mut().values_mut() {
            *value = resolve_function_calls_only::<ParserPlaceholder, _>(
                value,
                &binding_map,
                fn_ctx.config,
                None,
                resolution,
            )?;
        }
    }
    Ok(())
}

/// Resolve one file before its sibling declarations have been merged.
/// Unknown function names are preserved for the directory-wide pass, where
/// the complete function table can distinguish a sibling function from a
/// genuinely unknown call.
#[cfg(test)]
pub(crate) fn resolve_resource_refs_defer_unknown_functions(
    parsed: &mut ParsedFile,
    config: &ProviderContext,
) -> Result<(), ParseError> {
    resolve_resource_refs_in_context(
        parsed,
        config,
        None,
        crate::config_loader::analysis_resolution_context(),
    )
}

/// Resolve the directory-wide semantic view used by diagnostics.
///
/// This keeps an authored user-function call when eager evaluation fails. The
/// boundary checker can then compare nested calls using the merged function
/// declarations instead of losing the call behind the evaluation error.
/// Truly unknown function names remain errors once this directory-wide pass
/// has the complete function table.
pub(crate) fn resolve_resource_refs_for_diagnostics(
    parsed: &mut ParsedFile,
    config: &ProviderContext,
) -> Result<(), ParseError> {
    // The diagnostic loader uses this facade for its per-file semantic copies;
    // unlike strict snapshots, their context also demands available values.
    #[cfg(feature = "test-utils")]
    let _per_file = crate::test_utils::resolver_kind::PerFileGuard::enter();
    resolve_resource_refs_in_context(parsed, config, None, diagnostics_resolution_context())
}

pub(crate) fn resolve_resource_refs_in_context<E: ExportParamLike>(
    parsed: &mut File<E>,
    config: &ProviderContext,
    session: Option<&dyn crate::validation::deferred_types::ProviderTypeCheckContext>,
    resolution: ResolutionContext,
) -> Result<(), ParseError> {
    resolve_resource_refs_with_backend_failure(parsed, config, session, resolution)
        .map_err(RootInputFailure::into_parse_error)
}

#[derive(Debug)]
pub(crate) enum RootInputFailure {
    Backend(ParseError),
    Value(ParseError),
}
impl RootInputFailure {
    pub(crate) fn is_backend(&self) -> bool {
        matches!(self, Self::Backend(_))
    }
    pub(crate) fn into_parse_error(self) -> ParseError {
        match self {
            Self::Backend(error) | Self::Value(error) => error,
        }
    }

    pub(crate) fn with_authored_secret_read(self, syntax: &super::SyntaxInventory) -> Self {
        if let Self::Value(error) = &self
            && error.is_public_secret_failure()
        {
            let report = syntax.judge_failed_public_evaluation();
            if !report.findings().is_empty() {
                return ParseError::Leaf(ParseErrorLeaf::ProtectedFile(Box::new(
                    super::ProtectedParseFailure::secret_positions(report),
                )))
                .into();
            }
        }
        self
    }
}
impl From<ParseError> for RootInputFailure {
    fn from(error: ParseError) -> Self {
        Self::Value(error)
    }
}

pub(crate) fn resolve_resource_refs_with_backend_failure<E: ExportParamLike>(
    parsed: &mut File<E>,
    config: &ProviderContext,
    session: Option<&dyn crate::validation::deferred_types::ProviderTypeCheckContext>,
    resolution: ResolutionContext,
) -> Result<(), RootInputFailure> {
    let syntax = parsed.parser_binding_metadata.syntax().clone();
    #[cfg(feature = "test-utils")]
    if crate::test_utils::resolver_kind::is_observing() {
        assert!(
            session.is_none(),
            "resolver-kind observation requires a None session; live session checks must not be replayed"
        );
        if crate::test_utils::resolver_kind::is_plain_capture() {
            return oracle::collect_plain_invocation(parsed, config, resolution)
                .map_err(|error| error.with_authored_secret_read(&syntax));
        }
        return oracle::compare_invocation(parsed, config, session, resolution)
            .map_err(|error| error.with_authored_secret_read(&syntax));
    }
    resolve_resource_refs_output::<ParserPlaceholder, E>(
        parsed,
        config,
        session,
        resolution,
        &mut |_, _, _, value| value,
    )
    .map_err(|error| error.with_authored_secret_read(&syntax))
}

fn resolve_resource_refs_output<P: ResolveKind, E: ExportParamLike>(
    parsed: &mut File<E>,
    config: &ProviderContext,
    session: Option<&dyn crate::validation::deferred_types::ProviderTypeCheckContext>,
    resolution: ResolutionContext,
    publish: &mut impl FnMut(
        &S<RelativeBindingName>,
        RootKind,
        &Bindings<RelativeBindingName>,
        V<P, RelativeBindingName>,
    ) -> S<RelativeBindingName>,
) -> Result<(), RootInputFailure> {
    let syntax = parsed.parser_binding_metadata.syntax().clone();
    let locate_named = |kind, name: &str, error: ParseError| match syntax
        .declarations()
        .iter()
        .rev()
        .find(|record| record.kind() == kind && record.name() == name)
    {
        // Retaining a let's authored RHS must not move ordinary
        // evaluation errors off the binding name. In the LSP that would also
        // make this backstop suppress the authored call's type diagnostic.
        Some(record) if kind == crate::config_loader::DeclarationKind::Binding => {
            error.at(record.location())
        }
        Some(record) => error.at(record.value_location().unwrap_or(record.location())),
        None => error,
    };
    if let Some(session) = session {
        for check in parsed
            .parser_binding_metadata
            .pending_function_type_checks()
        {
            super::functions::validate_pending_function_type_check(
                check,
                &parsed.user_functions,
                session,
            )
            .map_err(|error| error.at(&check.location))?;
        }
    }

    // Preserve actual expressions, including already-inlined top-level lets,
    // before the first resolution pass can replace managed refs with literals.
    for source in &mut parsed.data_sources {
        if matches!(
            source.authored_slots.read_inputs_before_folding(),
            super::retained::ReadInputs::NotCaptured
        ) {
            source
                .authored_slots
                .preserve_read_inputs_before_folding(&source.attributes);
        }
    }

    // Save dependency bindings before resolution may change ResourceRef binding names.
    // This preserves direct dependencies that would be lost by recursive resolution
    // (e.g., tgw_attach.transit_gateway_id resolves to tgw.id, losing the tgw_attach dep).
    //
    // carina#3181: walk managed resources *and* data sources — a data
    // source's attributes can carry refs too, and `parsed.resources` is
    // now managed-only.
    for resource in iter_pre_apply_resources_mut(parsed) {
        // #3308: compute the value-ref dependency snapshot inline from
        // the trait's read accessors. The previous shared helper took
        // `&dyn ResourceLike`; with that trait gone, the equivalent is
        // a one-line attribute walk + dependency_bindings copy.
        let mut deps: std::collections::HashSet<RelativeBindingName> =
            std::collections::HashSet::new();
        for value in resource.attributes().values() {
            crate::deps::collect_dependencies(value, &mut deps);
        }
        for name in resource.dependency_bindings() {
            deps.insert(name.clone());
        }
        if !deps.is_empty() {
            *resource.dependency_bindings_mut() = deps.into_iter().collect();
        }
    }

    // Build a map of binding_name -> attributes for quick lookup. Walk
    // every top-level resource (managed, data source, composition) so a
    // `ResourceRef` to any binding resolves. `binding_map` only needs
    // key-based lookup, not source order, so the inner map stays a plain
    // `HashMap`.
    let mut binding_map: HashMap<String, HashMap<String, Value>> = HashMap::new();
    for rref in parsed.iter_top_level_resources() {
        if let Some(binding_name) = rref.binding() {
            binding_map.insert(binding_name.to_string(), rref.resolved_attributes());
        }
    }

    // Register argument parameters so they're recognized as valid bindings
    for arg in &parsed.arguments {
        binding_map.entry(arg.name.clone()).or_default();
    }

    // Register module call bindings so ResourceRefs to them are not rejected.
    // The actual attribute values will be resolved after module expansion.
    for call in &parsed.module_calls {
        if let Some(ref name) = call.binding_name {
            binding_map.entry(name.to_string()).or_default();
        }
    }

    // Register upstream_state bindings so ResourceRefs to them are not rejected.
    // The actual attribute values will be resolved at plan time when the state file is loaded.
    for us in &parsed.upstream_states {
        binding_map.entry(us.binding.to_string()).or_default();
    }

    // Register `wait` bindings the same way: downstream `<wait>.<attr>`
    // refs are passthrough of the target's snapshot, resolved at apply time.
    for wb in &parsed.wait_bindings {
        binding_map
            .entry(wb.binding.as_str().to_string())
            .or_default();
    }

    // Build a `ParseContext` once, populated with the merged
    // directory's user functions so a `Value::Deferred(DeferredValue::FunctionCall)` whose name
    // is a sibling-defined user-fn (visible only in the merged parse —
    // #2444) is evaluated here rather than rejected as "Unknown
    // built-in function". The HashMap is small (typically a handful of
    // user-defined functions). Restructuring the surrounding
    // `&mut parsed` borrow to avoid the clone is hairy on the error
    // path (would need to restore on every `?` exit), so we accept a
    // single map clone per call.
    let mut fn_ctx = super::ParseContext::for_evaluation(config);
    fn_ctx.replace_user_functions(parsed.user_functions.clone());

    let resource_source_files: HashMap<crate::resource::ResourceId, std::path::PathBuf> = parsed
        .resources
        .iter()
        .map(|resource| &resource.id)
        .chain(parsed.data_sources.iter().map(|resource| &resource.id))
        .filter_map(|id| {
            parsed
                .parser_binding_metadata
                .resource_source_file(id)
                .map(|path| (id.clone(), path.to_path_buf()))
        })
        .collect();

    // The typed backend resolver consumes ordinary values directly and has no
    // secret transport/writeback seam. Evaluate backend function calls with
    // the same semantics as resource attributes, then reject any
    // secret-derived result before validate/plan/apply can resolve a backend.
    if let Some(backend) = &mut parsed.backend {
        for (key, value) in &mut backend.attributes {
            let evaluated = resolve_function_calls_only::<ParserPlaceholder, _>(
                value,
                &binding_map,
                fn_ctx.config,
                session,
                crate::config_loader::backend_resolution_context(resolution),
            )
            .map_err(|error| {
                match syntax
                    .backend_keys()
                    .iter()
                    .rev()
                    .find(|record| record.detail() == key)
                {
                    Some(record) => error.at(record.location()),
                    None => error,
                }
            })
            .map_err(RootInputFailure::Backend)?;
            if resolution.backend_is_demanded() && crate::value::contains_secret(&evaluated) {
                let span = backend.attribute_spans.get(key).copied().ok_or_else(|| {
                    ParseError::Leaf(ParseErrorLeaf::InternalError {
                        expected: format!("source span for backend attribute '{key}'"),
                        context: "secret-derived backend attribute validation".to_string(),
                    })
                })?;
                let error = ParseError::Leaf(ParseErrorLeaf::SecretDerivedBackendAttribute {
                    backend_type: backend.backend_type.clone(),
                    attribute: key.clone(),
                    line: span.start_line(),
                    start_column: span.start_column(),
                    end_column: span.end_column(),
                });
                return Err(RootInputFailure::Backend(
                    match syntax
                        .backend_keys()
                        .iter()
                        .rev()
                        .find(|record| record.detail() == key)
                    {
                        Some(record) => error.at(record.location()),
                        None => error,
                    },
                ));
            }
            *value = crate::resource::PublicValue::admit(evaluated)
                .map_err(ParseError::from)
                .map_err(RootInputFailure::Backend)?;
        }
    }

    // Resolve references in each resource. Keep `IndexMap` to preserve
    // the user's source order through resolution (#2222).
    //
    // carina#3181: managed resources and data sources both go through
    // pre-apply ref resolution; `LiveComposition` is excluded — its refs
    // are resolved on the post-apply path.
    for resource in iter_pre_apply_resources_mut(parsed) {
        let source_file = resource_source_files.get(resource.id()).cloned();
        let mut resolved_attrs: IndexMap<String, Value> = IndexMap::new();

        for (key, expr) in resource.attributes().iter() {
            let resolved = resolve_value_with_config::<P, _>(
                expr,
                &binding_map,
                fn_ctx.config,
                session,
                resolution,
            )
            .map_err(|error| match resource.declaration().location() {
                Some(location) => error.at(location),
                None => match &source_file {
                    Some(path) => error.in_file(path.clone()),
                    None => error,
                },
            })?;
            resolved_attrs.insert(
                key.clone(),
                publish(expr, RootKind::Full, &binding_map, resolved),
            );
        }

        resource
            .authored_slots_mut()
            .replace_projections(&resolved_attrs);
        *resource.attributes_mut() = resolved_attrs;
        resolve_directive_function_calls(
            resource.directives_mut(),
            &binding_map,
            fn_ctx.config,
            session,
            resolution,
        )?;
    }

    // Residual `for` bodies are not part of `iter_pre_apply_resources_mut`:
    // their iterable is still unknown, but function calls in the template
    // can nevertheless have fully-known arguments. Evaluate those calls at
    // the same semantic seam as ordinary resources. In particular this turns
    // `secret(...)` and expressions derived from it into
    // `DeferredValue::Secret` before saved-plan redaction; leaving the raw
    // call here would serialize its plaintext arguments from a deferred plan
    // effect. Keep resource references deferred so apply-time expansion still
    // substitutes the loop value and other runtime bindings normally.
    for deferred in parsed.parsed_deferred_for_expressions_mut() {
        let location = match deferred.body() {
            super::DeferredForBody::Resource(resource) => {
                resource.as_resource().declaration.location().cloned()
            }
            super::DeferredForBody::Read(source) => source.declaration.location().cloned(),
            super::DeferredForBody::ModuleCall(call) => {
                Some(call.id().declaration_location().clone())
            }
        };
        match &mut deferred.body {
            crate::parser::DeferredForBody::Resource(resource) => resolve_directive_function_calls(
                resource.directives_mut(),
                &binding_map,
                fn_ctx.config,
                session,
                resolution,
            )?,
            crate::parser::DeferredForBody::Read(source) => resolve_directive_function_calls(
                &mut source.directives,
                &binding_map,
                fn_ctx.config,
                session,
                resolution,
            )?,
            crate::parser::DeferredForBody::ModuleCall(_) => {}
        }
        let Some(attributes) = deferred.template_attributes_mut() else {
            continue;
        };
        for value in attributes.values_mut() {
            let lowered = resolve_function_calls_only::<P, _>(
                value,
                &binding_map,
                fn_ctx.config,
                session,
                resolution,
            )
            .map_err(|error| match &location {
                Some(location) => error.at(location),
                None => error,
            })?;
            *value = publish(value, RootKind::CallsOnly, &binding_map, lowered);
        }
    }

    for conditional in &mut parsed.deferred_module_ifs {
        for body in conditional.branches_mut() {
            match body {
                crate::parser::DeferredIfBody::Resource(resource) => {
                    resolve_directive_function_calls(
                        &mut resource.directives,
                        &binding_map,
                        fn_ctx.config,
                        session,
                        resolution,
                    )?
                }
                crate::parser::DeferredIfBody::DataSource(source) => {
                    resolve_directive_function_calls(
                        &mut source.directives,
                        &binding_map,
                        fn_ctx.config,
                        session,
                        resolution,
                    )?
                }
                crate::parser::DeferredIfBody::ModuleCall(_) => {}
            }
        }
    }

    // Resolve top-level `let v = ...` bindings that contain
    // `Value::Deferred(DeferredValue::FunctionCall)` placeholders deferred by the per-file
    // parse — typically `fn X(...)` lives in a sibling `.crn` (#2444).
    // The variant below only mutates `FunctionCall` arms, leaving
    // other shapes (`Value::Deferred(DeferredValue::BindingRef)` references,
    // `Value::Deferred(DeferredValue::ResourceRef)`, etc.) untouched so earlier passes
    // (`upstream_exports`, `BindingNameSet`) keep seeing the raw
    // unresolved forms they expect.
    let var_keys: Vec<String> = parsed.variables.keys().cloned().collect();
    for key in var_keys {
        let expr = parsed.variables[&key].clone();
        let resolved = resolve_function_calls_only::<P, _>(
            &expr,
            &binding_map,
            fn_ctx.config,
            session,
            resolution,
        )
        .map_err(|error| {
            locate_named(crate::config_loader::DeclarationKind::Binding, &key, error)
        })?;
        parsed.variables[&key] = crate::resource::PublicValue::admit(publish(
            &expr,
            RootKind::CallsOnly,
            &binding_map,
            resolved,
        ))?;
    }

    // Resolve calls in every other value-bearing declaration as well. These
    // expressions may name a user function declared in a sibling `.crn`
    // file, so the per-file parser necessarily leaves a FunctionCall behind.
    // Type checking module arguments, attributes, or exports before this pass
    // would treat that deferred call as unknown and silently accept it.
    for call in &mut parsed.module_calls {
        let location = call.id().declaration_location().clone();
        for argument in call.arguments_mut() {
            argument.try_rewrite(|value| {
                let lowered = resolve_function_calls_only::<P, _>(
                    value,
                    &binding_map,
                    fn_ctx.config,
                    session,
                    resolution,
                )
                .map_err(|error| error.at(&location))?;
                Ok::<_, ParseError>(publish(value, RootKind::CallsOnly, &binding_map, lowered))
            })?;
        }
    }
    for argument in &mut parsed.arguments {
        if let Some(default) = &mut argument.default {
            let lowered = resolve_function_calls_only::<P, _>(
                default,
                &binding_map,
                fn_ctx.config,
                session,
                resolution,
            )
            .map_err(|error| {
                locate_named(
                    crate::config_loader::DeclarationKind::Argument,
                    &argument.name,
                    error,
                )
            })?;
            *default = crate::resource::PublicValue::admit(publish(
                default,
                RootKind::CallsOnly,
                &binding_map,
                lowered,
            ))?;
        }
    }
    for attribute in &mut parsed.attribute_params {
        // Keep unannotated outputs in expression form until inference has
        // classified the function's return type. In particular, eagerly
        // reducing an `Any` builtin such as `lookup()` would incorrectly make
        // an otherwise-uninferrable output look like a concrete String.
        if attribute.static_type.is_some()
            && let Some(crate::parser::BoundaryExpression::Value(value)) = &mut attribute.value
        {
            let lowered = resolve_function_calls_only::<P, _>(
                value,
                &binding_map,
                fn_ctx.config,
                session,
                resolution,
            )
            .map_err(|error| {
                locate_named(
                    crate::config_loader::DeclarationKind::ModuleAttribute,
                    &attribute.name,
                    error,
                )
            })?;
            *value = crate::resource::PublicValue::admit(publish(
                value,
                RootKind::CallsOnly,
                &binding_map,
                lowered,
            ))?;
        }
    }
    for export in &mut parsed.export_params {
        // See the matching attribute-output guard above. Annotated exports
        // need their concrete values for boundary checking; unannotated
        // exports must retain the expression for return-type inference.
        let has_static_type = export.type_expr_opt().is_some();
        if has_static_type && let Some(value) = export.value() {
            let resolved = resolve_function_calls_only::<P, _>(
                value,
                &binding_map,
                fn_ctx.config,
                session,
                resolution,
            )
            .map_err(|error| {
                locate_named(
                    crate::config_loader::DeclarationKind::Export,
                    export.name(),
                    error,
                )
            })?;
            let resolved = publish(value, RootKind::CallsOnly, &binding_map, resolved);
            export.replace_value(crate::resource::PublicValue::admit(resolved)?);
        }
    }

    // Provider attribute resolution lives in
    // `resolve_provider_unresolved_attributes` (generic over export-
    // parameter shape so it works on both `ParsedFile` and `InferredFile`),
    // and is called by consumers after `module_resolver::resolve_modules_with_config`
    // produces composition resources. See #2717.

    Ok(())
}

/// Every binding name declared in the merged `ParsedFile`: resources,
/// arguments, module calls, upstream states, imports, user functions,
/// variables, and for/if structural bindings.
///
/// This is the canonical answer to "is this identifier in scope?" for
/// directory-wide checks. The same set feeds [`check_identifier_scope`]
/// and the LSP borrows it (via `carina_lsp::diagnostics::checks`) to
/// keep diagnostic suggestions consistent with the CLI.
///
/// Thin wrapper over [`crate::binding_index::BindingNameSet::from_parsed`]
/// (#2301). Prefer the new type at fresh call sites; this helper is kept
/// because `accumulate_*` helpers below still take `&HashSet<&str>` as a
/// borrowed view (changing that signature would force `undefined_identifier_error`
/// to rebuild a borrowed view per call).
pub fn collect_known_bindings_merged<E>(parsed: &File<E>) -> std::collections::HashSet<&str> {
    let mut known = parsed.structural_binding_names();
    known.extend(parsed.variables.keys().map(String::as_str));
    known
}

/// Directory-wide parse seeds for Pass 2.
///
/// Plain value-shaped `let` bindings carry their pass-1 value so bare
/// sibling identifiers parse to that value instead of a deferred
/// placeholder. Structural names always become typed structural seeds and
/// remain outside `parsed.variables`.
#[cfg(test)]
pub(crate) fn collect_seed_bindings_merged(parsed: &ParsedFile) -> Vec<BindingSeed<'_>> {
    let structural = parsed.structural_binding_names();
    let module_parameters: HashMap<&str, &super::TypeExpr> = parsed
        .arguments
        .iter()
        .map(|argument| (argument.name.as_str(), &argument.static_type))
        .collect();

    collect_seed_bindings_from_parts(
        &structural,
        &module_parameters,
        &parsed.variables,
        &parsed.parser_binding_metadata,
    )
}

pub(crate) fn collect_seed_bindings_from_parts<'a>(
    structural: &HashSet<&'a str>,
    module_parameters: &HashMap<&'a str, &'a super::TypeExpr>,
    variables: &'a IndexMap<
        String,
        crate::resource::PublicValue<ParserPlaceholder, RelativeBindingName>,
    >,
    metadata: &'a impl super::ast::BindingSeedMetadata,
) -> Vec<BindingSeed<'a>> {
    let mut names: Vec<&'a str> = structural.iter().copied().collect();
    names.extend(variables.keys().map(String::as_str));
    names.extend(
        metadata
            .structural_handles()
            .keys()
            .map(BindingAddress::as_str),
    );
    names.sort_unstable();
    names.dedup();

    names
        .into_iter()
        .map(|name| {
            if let Some(declared_type) = module_parameters.get(name) {
                match metadata.structural_handles().get(name) {
                    Some(handle) => BindingSeed::typed_structural(name, handle),
                    None => BindingSeed::module_parameter(name, declared_type),
                }
            } else if let Some(handle) = metadata.structural_aliases().get(name) {
                BindingSeed::structural_alias(name, handle)
            } else if let Some(handle) = metadata.structural_handles().get(name) {
                BindingSeed::typed_structural(name, handle)
            } else if let Some(value) = variables.get(name) {
                // The bootstrap structural-name set can conservatively
                // contain an `if` binding whose provisional condition made
                // us inspect a structural branch. Once the fixed point has a
                // real value for that binding, the classified value wins.
                match metadata.value_structural_handles_by_name(name) {
                    Some(structural_handles) => {
                        BindingSeed::value_with_structural_handles(name, value, structural_handles)
                    }
                    None => BindingSeed::value(name, value),
                }
            } else if structural.contains(name) {
                // Function names participate in directory scope checks but
                // are not value-position structural handles.
                BindingSeed::provisional(name)
            } else {
                unreachable!(
                    "collect_seed_bindings_from_parts names are either structural or in variables"
                )
            }
        })
        .collect()
}

pub(crate) fn reject_cyclic_let_bindings(parsed: &ParsedFile) -> Result<(), ParseError> {
    let structural = parsed.structural_binding_names();
    reject_cyclic_let_bindings_in_variables(&parsed.variables, &structural)
}

pub(crate) fn reject_cyclic_let_bindings_in_variables(
    variables: &IndexMap<
        String,
        crate::resource::PublicValue<ParserPlaceholder, RelativeBindingName>,
    >,
    structural: &HashSet<&str>,
) -> Result<(), ParseError> {
    if let Some(chain) = find_let_binding_cycle(variables, structural) {
        return Err(ParseError::Leaf(ParseErrorLeaf::CyclicLetBinding { chain }));
    }

    Ok(())
}

fn find_let_binding_cycle(
    variables: &IndexMap<
        String,
        crate::resource::PublicValue<ParserPlaceholder, RelativeBindingName>,
    >,
    structural: &HashSet<&str>,
) -> Option<Vec<DiagnosticPath<RelativeBindingName>>> {
    enum Work {
        Enter(usize, DiagnosticPath<RelativeBindingName>),
        Finish(usize),
    }
    let mut visited = vec![false; variables.len()];
    let mut visiting: Vec<DiagnosticPath<RelativeBindingName>> = Vec::new();
    let mut positions = vec![None; variables.len()];
    let mut work = Vec::new();
    let mut roots = IndexMap::new();
    for (index, name) in variables.keys().enumerate() {
        if structural.contains(name.as_str()) || visited[index] {
            continue;
        }
        work.push(Work::Enter(
            index,
            DiagnosticScope::Public.path(ReferencePath::Binding(name.as_str().into())),
        ));
        while let Some(item) = work.pop() {
            match item {
                Work::Enter(index, diagnostic_path) => {
                    if visited[index] {
                        continue;
                    }
                    if let Some(pos) = positions[index] {
                        let mut cycle = visiting[pos..].to_vec();
                        cycle.push(diagnostic_path);
                        if cycle.iter().any(DiagnosticPath::is_secret) {
                            cycle.fill(DiagnosticScope::Secret.path(None));
                        }
                        return Some(cycle);
                    }
                    let (_, value) = variables.get_index(index).expect("indexed cycle binding");
                    positions[index] = Some(visiting.len());
                    visiting.push(diagnostic_path);
                    collect_reference_roots(
                        value,
                        variables,
                        structural,
                        DiagnosticScope::Public,
                        &mut roots,
                    );
                    work.push(Work::Finish(index));
                    work.extend(
                        roots
                            .drain(..)
                            .rev()
                            .map(|(root, path)| Work::Enter(root, path)),
                    );
                }
                Work::Finish(index) => {
                    visiting.pop();
                    positions[index] = None;
                    visited[index] = true;
                }
            }
        }
    }
    None
}

fn collect_reference_roots(
    value: &Value,
    variables: &IndexMap<
        String,
        crate::resource::PublicValue<ParserPlaceholder, RelativeBindingName>,
    >,
    structural: &HashSet<&str>,
    scope: DiagnosticScope,
    roots: &mut IndexMap<usize, DiagnosticPath<RelativeBindingName>>,
) {
    match value {
        GenericValue::Deferred(DeferredValue::ModuleIf(deferred)) => {
            for nested in deferred.values() {
                collect_reference_roots(nested, variables, structural, scope, roots);
            }
        }
        Value::Concrete(ConcreteValue::EnumIdentifier(name)) => {
            // Bare-identifier fallback (`EnumIdentifier("B")`) and dotted-access
            // fallback (`EnumIdentifier("B.attr")`) both appear before the parser
            // classifies the RHS as a binding ref or resource ref.
            push_root(name.as_str(), variables, structural, scope, roots);
            if let Some((root, _)) = name.as_str().split_once('.') {
                push_root(root, variables, structural, scope, roots);
            }
        }
        Value::Concrete(ConcreteValue::List(items)) => {
            for item in items {
                collect_reference_roots(item, variables, structural, scope, roots);
            }
        }
        Value::Concrete(ConcreteValue::Map(map)) => {
            for item in map.values() {
                collect_reference_roots(item, variables, structural, scope, roots);
            }
        }
        Value::Deferred(DeferredValue::BindingRef { binding }) => {
            push_root(binding, variables, structural, scope, roots);
        }
        Value::Deferred(DeferredValue::ResourceRef { path }) => {
            push_root(path.binding(), variables, structural, scope, roots);
        }
        GenericValue::Deferred(
            DeferredValue::FunctionCall { args, .. }
            | DeferredValue::Unavailable { args, .. }
            | DeferredValue::ResolvedFunctionCall { args, .. },
        ) => {
            for arg in args {
                collect_reference_roots(arg.walker_value(), variables, structural, scope, roots);
            }
        }
        Value::Deferred(DeferredValue::Access(access)) => {
            collect_reference_roots(access.base(), variables, structural, scope, roots);
        }
        Value::Deferred(DeferredValue::Interpolation(parts)) => {
            for part in parts {
                if let InterpolationPart::Expr(expr) = part {
                    collect_reference_roots(expr, variables, structural, scope, roots);
                }
            }
        }
        Value::Deferred(DeferredValue::Secret(inner)) => {
            inner.visit_plaintext_reference_inventory(|value, scope| {
                collect_reference_roots(value, variables, structural, scope, roots)
            });
        }
        Value::Deferred(DeferredValue::Coalesce { value, default }) => {
            collect_reference_roots(value, variables, structural, scope, roots);
            collect_reference_roots(default, variables, structural, scope, roots);
        }
        Value::Deferred(DeferredValue::IntegerArithmetic(expression)) => {
            collect_reference_roots(expression.lhs(), variables, structural, scope, roots);
            collect_reference_roots(expression.rhs(), variables, structural, scope, roots);
        }
        Value::Concrete(
            ConcreteValue::Int(_)
            | ConcreteValue::Float(_)
            | ConcreteValue::Bool(_)
            | ConcreteValue::Duration(_)
            | ConcreteValue::String(_)
            | ConcreteValue::CanonicalEnum(_)
            | ConcreteValue::StringList(_),
        )
        | Value::Deferred(DeferredValue::ProviderFunction(_) | DeferredValue::Unknown(_))
        | Value::Deferred(DeferredValue::Placeholder(_)) => {}
        crate::resource::Value::Reference(never) | crate::resource::Value::Conversion(never) => {
            match *never {}
        }
    }
}

fn push_root(
    root: &str,
    variables: &IndexMap<
        String,
        crate::resource::PublicValue<ParserPlaceholder, RelativeBindingName>,
    >,
    structural: &HashSet<&str>,
    scope: DiagnosticScope,
    roots: &mut IndexMap<usize, DiagnosticPath<RelativeBindingName>>,
) {
    if let Some(index) = variables.get_index_of(root)
        && !structural.contains(root)
    {
        if let Some(path) = roots.get_mut(&index) {
            if scope.is_secret() {
                *path = crate::resource::DiagnosticScope::Secret.path(None);
            }
        } else {
            roots.insert(index, scope.path(ReferencePath::Binding(root.into())));
        }
    }
}

/// Directory-wide identifier-scope validation for a merged [`ParsedFile`].
///
/// Emits one flat list of `UndefinedIdentifier` errors covering:
///
/// - Every `ResourceRef` whose root binding is not in scope (roots in
///   resource attributes, attribute-parameter values, module-call
///   arguments, and export-parameter values).
/// - Every deferred for-expression reference root whose iterable is not in
///   scope, including bare identifiers represented by the parser's distinct
///   undefined-iterable state.
///
/// **This is the canonical entry point for "is this identifier in
/// scope?" checks.** Follow the #2104 rule: any new semantic check in
/// that family gets added *here*, not as a new sibling function.
pub fn check_identifier_scope<E: ExportParamLike>(parsed: &File<E>) -> Vec<ParseError> {
    let known = collect_known_bindings_merged(parsed);
    let mut errors = Vec::new();
    accumulate_undefined_reference_errors(parsed, &known, &mut errors);
    accumulate_deferred_iterable_errors(parsed, &known, &mut errors);
    errors
}

/// Validate every `directives { provider = <ident> }` reference and
/// every implicit default-instance lookup against `parsed.providers`.
///
/// Emits an error for each:
///
/// - `provider = <binding>` whose binding is not a declared
///   `ProviderInstance` (typo or undeclared name).
/// - `provider = <binding>` whose binding's kind does not match the
///   resource's kind (e.g. `aws.s3.Bucket { directives { provider =
///   <awscc-binding> } }`).
/// - Resource that omits `directives { provider = ... }` but whose
///   kind has no default instance (the kind was registered via a
///   top-level `provider <kind> { source = ..., version = ... }`
///   block with no instance attributes, and every instance of that
///   kind is named).
///
/// The check is a sibling of `check_identifier_scope` rather than
/// folded into it: the errors are provider-specific, the inputs
/// (`parsed.providers`) and outputs (kind-aware diagnostics) differ
/// from the generic "is this identifier in scope" walk, and folding
/// them together would force callers that only want one kind of
/// validation to pay for both.
pub use crate::validation::routing::check_provider_instance_routing;

/// Source body inputs use the same identifier-scope owner when preparing a
/// module template, before resource expansion can discover their references.
pub fn check_function_body_reference_scope<E: ExportParamLike>(
    parsed: &File<E>,
) -> Vec<ParseError> {
    let known = collect_known_bindings_merged(parsed);
    let mut checker = UndefinedReferenceChecker::new(&known);
    checker.demanded_bodies(parsed);
    checker.errors
}

struct UndefinedReferenceChecker<'a, 'names> {
    known: &'a std::collections::HashSet<&'names str>,
    seen: std::collections::HashSet<crate::resource::DependencyKey<String>>,
    errors: Vec<ParseError>,
}
impl<'a, 'names> UndefinedReferenceChecker<'a, 'names> {
    fn new(known: &'a std::collections::HashSet<&'names str>) -> Self {
        Self {
            known,
            seen: Default::default(),
            errors: Vec::new(),
        }
    }
    fn check(
        &mut self,
        root: crate::resource::DependencyKey<String>,
        error: impl FnOnce() -> ParseError,
    ) {
        if !root.is_in_strings(self.known) && self.seen.insert(root) {
            self.errors.push(error());
        }
    }
    fn demanded_bodies(&mut self, parsed: &File<impl ExportParamLike>) {
        for reference in parsed.expression_report().demanded_body_references() {
            self.check(reference.detail().identity(), || {
                reference.detail().error().at(reference.location())
            });
        }
    }
}

fn accumulate_undefined_reference_errors(
    parsed: &File<impl ExportParamLike>,
    known: &std::collections::HashSet<&str>,
    errors: &mut Vec<ParseError>,
) {
    let mut checker = UndefinedReferenceChecker::new(known);
    checker.demanded_bodies(parsed);
    let mut check = |value: &Value| {
        value.visit_resource_refs_for_diagnostics(&mut |reference, _| {
            checker.check(reference.root_identifier_key(), || {
                undefined_identifier_error(
                    known,
                    reference.root_identifier_path().to_dot_string(),
                    0,
                )
            });
        });
    };

    // carina#3181: walk the typed top-level slices (managed, composition,
    // data source) — `parsed.resources` is managed-only now. Deferred
    // for-expression templates are handled separately by
    // `accumulate_deferred_iterable_errors`, so they are excluded here.
    for rref in parsed.iter_top_level_resources() {
        for value in rref.attributes().values() {
            check(value);
        }
    }
    for attr in &parsed.attribute_params {
        if let Some(crate::parser::BoundaryExpression::Value(value)) = &attr.value {
            check(value);
        }
    }
    for call in &parsed.module_calls {
        for (_, v) in call.arguments() {
            check(v.walker_value());
        }
    }
    for export in &parsed.export_params {
        if let Some(value) = export.value() {
            check(value);
        }
    }
    for provider in &parsed.providers {
        for value in provider.attributes.values() {
            if let super::ProviderConfigValue::Resolved(value) = value {
                check(value);
            }
        }
        for value in provider.unresolved_attributes.values() {
            check(value);
        }
    }
    errors.extend(checker.errors);
}

fn accumulate_deferred_iterable_errors(
    parsed: &File<impl ExportParamLike>,
    known: &std::collections::HashSet<&str>,
    errors: &mut Vec<ParseError>,
) {
    let mut known_bindings = known
        .iter()
        .map(|name| (*name).to_string())
        .collect::<Vec<_>>();
    known_bindings.sort_unstable();
    for deferred in parsed.parsed_deferred_for_expressions() {
        if let Some(error) = deferred.undefined_iterable_error(&known_bindings) {
            errors.push(error);
            continue;
        }
        for root in deferred.root_bindings() {
            if known.contains(root.as_str()) {
                continue;
            }
            errors.push(undefined_identifier_error(
                known,
                root.to_string(),
                deferred.line(),
            ));
        }
    }
}

fn resolve_value_with_config<P: ResolveKind, B: ProviderAttributeBindingPhase>(
    value: &GenericValue<ParserPlaceholder, B>,
    binding_map: &HashMap<String, HashMap<String, GenericValue<ParserPlaceholder, B>>>,
    config: &ProviderContext,
    session: Option<&dyn crate::validation::deferred_types::ProviderTypeCheckContext>,
    resolution: ResolutionContext,
) -> Result<V<P, B>, ParseError> {
    resolve_value_with_binding_lookup::<P, _>(
        value,
        &|binding: &B, attribute: &str| {
            binding_map
                .get(binding.as_str())
                .and_then(|attributes| attributes.get(attribute))
                .cloned()
        },
        config,
        session,
        resolution,
        DiagnosticScope::Public,
    )
}

// Referenced values can contain more expressions and references. Keep their
// dependencies and continuations on the heap; node policy never re-enters this
// traversal.
fn resolve_value_with_binding_lookup<P: ResolveKind, B: ProviderAttributeBindingPhase>(
    value: &S<B>,
    binding_lookup: &impl Fn(&B, &str) -> Option<S<B>>,
    config: &ProviderContext,
    session: Option<&dyn crate::validation::deferred_types::ProviderTypeCheckContext>,
    resolution: ResolutionContext,
    scope: DiagnosticScope,
) -> Result<V<P, B>, ParseError> {
    // Ordinary scalar attributes have no work to schedule. In particular,
    // avoid cloning each string into a frame only to clone it again at finish.
    if resolution_leaf(value) {
        count(Event::KernelVisit);
        return Ok(P::embed_plain(value.clone()));
    }
    // Lookup targets use the same traversal and node policy at the plain kind.
    // Their completed result is wrapped only at Read; no enriched target is
    // built and discarded, and a lookup chain never re-enters this function.
    enum Resolved<P: ResolveKind, B: BindingAddress> {
        Output(V<P, B>),
        Plain(S<B>),
    }
    enum Work<'a, P: ResolveKind, B: BindingAddress> {
        Enter(Cow<'a, S<B>>, ResolutionContext, DiagnosticScope, bool),
        Finish(
            Cow<'a, S<B>>,
            usize,
            ResolutionContext,
            DiagnosticScope,
            bool,
        ),
        Coalesce(Cow<'a, S<B>>, ResolutionContext, DiagnosticScope),
        Default(Resolved<P, B>),
        Read(Cow<'a, S<B>>, bool),
    }
    let mut work = vec![Work::Enter(Cow::Borrowed(value), resolution, scope, false)];
    let mut values: Vec<Resolved<P, B>> = Vec::new();
    let mut in_progress: HashMap<B, HashSet<String>> = HashMap::new();
    let mut cycle_detected = false;
    while let Some(item) = work.pop() {
        match item {
            Work::Enter(value, resolution, scope, plain) => {
                count(Event::KernelVisit);
                if resolution_leaf(&value) {
                    values.push(if plain {
                        Resolved::Plain(value.into_owned())
                    } else {
                        Resolved::Output(P::embed_plain(value.into_owned()))
                    });
                    continue;
                }
                match value.as_ref() {
                    GenericValue::Deferred(DeferredValue::ResourceRef { path }) => {
                        // Preserve suffixes for BindingIndex and runtime selection.
                        let target = if cycle_detected || !path.segments().is_empty() {
                            None
                        } else if in_progress
                            .get(path.binding_address())
                            .is_some_and(|attributes| attributes.contains(path.attribute()))
                        {
                            // Stop further lookups to avoid exploring every simple path
                            // through a dense cyclic graph. Pending reads stay as written.
                            cycle_detected = true;
                            None
                        } else {
                            count(Event::Lookup);
                            binding_lookup(path.binding_address(), path.attribute())
                        };
                        if let Some(target) = target {
                            let target = crate::resolver::project_public_binding_read(
                                &target,
                                &[],
                                AccessMissPolicy::Error,
                            )
                            .map_err(|error| {
                                ParseError::from_resolution(
                                    error,
                                    path.reference_locations().map_or(0, |locations| {
                                        locations.occurrence().span().start_line()
                                    }),
                                )
                            })?
                            .into_value();
                            count(Event::LookupHit);
                            in_progress
                                .entry(path.binding_address().clone())
                                .or_default()
                                .insert(path.attribute().to_owned());
                            work.push(Work::Read(value, plain));
                            work.push(Work::Enter(Cow::Owned(target), resolution, scope, true));
                        } else if plain {
                            values.push(Resolved::Plain(value.into_owned()));
                        } else {
                            values.push(Resolved::Output(P::read(path, value.as_ref().clone())));
                        }
                        continue;
                    }
                    GenericValue::Deferred(DeferredValue::Coalesce { .. }) => {
                        let (left, default) = match value {
                            Cow::Borrowed(GenericValue::Deferred(DeferredValue::Coalesce {
                                value: left,
                                default,
                            })) => (
                                Cow::Borrowed(left.as_ref()),
                                Cow::Borrowed(default.as_ref()),
                            ),
                            Cow::Owned(GenericValue::Deferred(DeferredValue::Coalesce {
                                value: left,
                                default,
                            })) => (Cow::Owned(*left), Cow::Owned(*default)),
                            _ => unreachable!("matched coalesce"),
                        };
                        work.push(Work::Coalesce(default, resolution, scope));
                        work.push(Work::Enter(left, resolution, scope, plain));
                        continue;
                    }
                    GenericValue::Concrete(_)
                    | GenericValue::Deferred(
                        DeferredValue::ModuleIf(_)
                        | DeferredValue::IntegerArithmetic(_)
                        | DeferredValue::Interpolation(_)
                        | DeferredValue::Unavailable { .. }
                        | DeferredValue::ResolvedFunctionCall { .. }
                        | DeferredValue::FunctionCall { .. }
                        | DeferredValue::Access(_)
                        | DeferredValue::Secret(_)
                        | DeferredValue::BindingRef { .. }
                        | DeferredValue::ProviderFunction(_)
                        | DeferredValue::Unknown(_)
                        | DeferredValue::Placeholder(_),
                    ) => {}
                    GenericValue::Reference(never) | GenericValue::Conversion(never) => {
                        match *never {}
                    }
                }
                let start = work.len();
                match &value {
                    Cow::Borrowed(value) => {
                        for_each_resolution_child(*value, scope, |child, child_scope| {
                            work.push(Work::Enter(
                                Cow::Borrowed(child),
                                resolution,
                                child_scope,
                                plain,
                            ));
                        });
                    }
                    Cow::Owned(value) => {
                        for_each_resolution_child(value, scope, |child, child_scope| {
                            work.push(Work::Enter(
                                Cow::Owned(child.clone()),
                                resolution,
                                child_scope,
                                plain,
                            ));
                        });
                    }
                }
                let count = work.len() - start;
                work.push(Work::Finish(value, count, resolution, scope, plain));
                // Finish stays below its children, which execute in source order.
                work[start..].reverse();
            }
            Work::Finish(value, count, resolution, scope, plain) => {
                let start = values.len() - count;
                let mut children = values.drain(start..);
                let resolved = if plain {
                    resolve_value_node::<ParserPlaceholder, _>(
                        &value,
                        config,
                        session,
                        resolution,
                        scope,
                        &mut |_| match children.next().expect("scheduled resolver child") {
                            Resolved::Plain(value) => Ok(value),
                            Resolved::Output(_) => unreachable!("plain lookup target child"),
                        },
                    )
                    .map(Resolved::Plain)
                } else {
                    resolve_value_node::<P, _>(
                        &value,
                        config,
                        session,
                        resolution,
                        scope,
                        &mut |_| match children.next().expect("scheduled resolver child") {
                            Resolved::Output(value) => Ok(value),
                            Resolved::Plain(_) => unreachable!("output resolver child"),
                        },
                    )
                    .map(Resolved::Output)
                }
                .map_err(|error| {
                    if scope.is_secret() {
                        crate::resource::InsideSecret::inside_secret(error)
                    } else {
                        error
                    }
                })?;
                debug_assert!(children.next().is_none());
                drop(children);
                values.push(resolved);
            }
            Work::Coalesce(default, resolution, scope) => {
                let left = values.pop().expect("scheduled coalesce left operand");
                let rebuilt = match &left {
                    Resolved::Output(left) => resolved_present::<P, _>(left),
                    Resolved::Plain(left) => resolved_present::<ParserPlaceholder, _>(left),
                };
                if let Some(rebuilt) = rebuilt {
                    values.push(match left {
                        Resolved::Output(left) => {
                            let (_, operand) = P::split_operand(left);
                            Resolved::Output(P::computed(vec![operand], rebuilt))
                        }
                        Resolved::Plain(_) => Resolved::Plain(rebuilt),
                    });
                } else {
                    let plain = match &left {
                        Resolved::Plain(_) => true,
                        Resolved::Output(_) => false,
                    };
                    work.push(Work::Default(left));
                    work.push(Work::Enter(default, resolution.retained(), scope, plain));
                }
            }
            Work::Default(left) => {
                let default = values.pop().expect("scheduled coalesce default");
                values.push(match (left, default) {
                    (Resolved::Output(left), Resolved::Output(default)) => {
                        Resolved::Output(GenericValue::Deferred(DeferredValue::Coalesce {
                            value: Box::new(left),
                            default: Box::new(default),
                        }))
                    }
                    (Resolved::Plain(left), Resolved::Plain(default)) => {
                        Resolved::Plain(GenericValue::Deferred(DeferredValue::Coalesce {
                            value: Box::new(left),
                            default: Box::new(default),
                        }))
                    }
                    (Resolved::Output(_), Resolved::Plain(_))
                    | (Resolved::Plain(_), Resolved::Output(_)) => {
                        unreachable!("coalesce operands use the same output kind")
                    }
                });
            }
            Work::Read(value, plain) => {
                let result = match values.pop().expect("scheduled lookup target") {
                    Resolved::Plain(result) => result,
                    Resolved::Output(_) => {
                        unreachable!("lookup targets are resolved at the plain kind")
                    }
                };
                let GenericValue::Deferred(DeferredValue::ResourceRef { path }) = value.as_ref()
                else {
                    unreachable!("read continuation retains its reference")
                };
                let attributes = in_progress
                    .get_mut(path.binding_address())
                    .expect("lookup target is in progress");
                attributes.remove(path.attribute());
                if attributes.is_empty() {
                    in_progress.remove(path.binding_address());
                }
                if cycle_detected {
                    values.push(if plain {
                        Resolved::Plain(value.into_owned())
                    } else {
                        Resolved::Output(P::read(path, value.as_ref().clone()))
                    });
                    continue;
                }
                if plain {
                    values.push(Resolved::Plain(result));
                    continue;
                }
                let result = crate::resolver::project_public_binding_read(
                    &result,
                    &[],
                    AccessMissPolicy::Error,
                )
                .map_err(|error| {
                    ParseError::from_resolution(
                        error,
                        path.reference_locations()
                            .map_or(0, |locations| locations.occurrence().span().start_line()),
                    )
                })?
                .into_value();
                values.push(Resolved::Output(P::read(path, result)));
            }
        }
    }
    match values.pop().expect("scheduled resolver root") {
        Resolved::Output(value) => Ok(value),
        Resolved::Plain(_) => unreachable!("resolver root uses the requested output kind"),
    }
}

fn resolved_present<P: ResolveKind, B: BindingAddress>(left: &V<P, B>) -> Option<S<B>> {
    let projected = P::project(left);
    if let Ok(crate::resource::knowledge::Classification::Known(known)) = projected
        .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
        .map(|proof| proof.into_classification())
        && !known.is_secret()
    {
        count(Event::TakePresent);
        Some(crate::resource::knowledge::take_present(known))
    } else {
        None
    }
}

fn resolution_leaf<B: BindingAddress>(value: &GenericValue<ParserPlaceholder, B>) -> bool {
    matches!(
        value,
        GenericValue::Concrete(
            ConcreteValue::String(_)
                | ConcreteValue::EnumIdentifier(_)
                | ConcreteValue::CanonicalEnum(_)
                | ConcreteValue::Int(_)
                | ConcreteValue::Float(_)
                | ConcreteValue::Bool(_)
                | ConcreteValue::Duration(_)
                | ConcreteValue::StringList(_),
        ) | GenericValue::Deferred(
            DeferredValue::BindingRef { .. }
                | DeferredValue::Unknown(_)
                | DeferredValue::Placeholder(_),
        )
    )
}

fn for_each_resolution_child<'a, B: BindingAddress>(
    value: &'a GenericValue<ParserPlaceholder, B>,
    scope: DiagnosticScope,
    mut enqueue: impl FnMut(&'a GenericValue<ParserPlaceholder, B>, DiagnosticScope),
) {
    match value {
        GenericValue::Deferred(DeferredValue::ModuleIf(deferred)) => {
            for child in deferred.values() {
                enqueue(child, scope);
            }
        }
        GenericValue::Deferred(DeferredValue::IntegerArithmetic(expression)) => {
            enqueue(expression.lhs(), scope);
            enqueue(expression.rhs(), scope);
        }
        GenericValue::Concrete(ConcreteValue::List(items)) => {
            for child in items {
                enqueue(child, scope);
            }
        }
        GenericValue::Concrete(ConcreteValue::Map(map)) => {
            for child in map.values() {
                enqueue(child, scope);
            }
        }
        GenericValue::Deferred(DeferredValue::Interpolation(parts)) => {
            for part in parts {
                if let InterpolationPart::Expr(child) = part {
                    enqueue(child, scope);
                }
            }
        }
        GenericValue::Deferred(
            DeferredValue::FunctionCall { args, .. }
            | DeferredValue::ResolvedFunctionCall { args, .. },
        ) => {
            for argument in args {
                enqueue(argument.walker_value(), scope);
            }
        }
        GenericValue::Deferred(DeferredValue::Access(access)) => {
            enqueue(access.base(), scope);
        }
        GenericValue::Deferred(DeferredValue::Secret(secret)) => {
            // Protection travels with every queued descendant.
            // Mask errors even if a child fails before Secret finishes.
            secret.visit_plaintext_reference_inventory(enqueue);
        }
        GenericValue::Concrete(
            ConcreteValue::String(_)
            | ConcreteValue::EnumIdentifier(_)
            | ConcreteValue::CanonicalEnum(_)
            | ConcreteValue::Int(_)
            | ConcreteValue::Float(_)
            | ConcreteValue::Bool(_)
            | ConcreteValue::Duration(_)
            | ConcreteValue::StringList(_),
        )
        | GenericValue::Deferred(
            DeferredValue::Coalesce { .. }
            | DeferredValue::ResourceRef { .. }
            | DeferredValue::Unavailable { .. }
            | DeferredValue::BindingRef { .. }
            | DeferredValue::ProviderFunction(_)
            | DeferredValue::Unknown(_)
            | DeferredValue::Placeholder(_),
        ) => {}
        GenericValue::Reference(never) | GenericValue::Conversion(never) => match *never {},
    }
}

fn resolve_value_node<P: ResolveKind, B: ProviderAttributeBindingPhase>(
    value: &GenericValue<ParserPlaceholder, B>,
    config: &ProviderContext,
    session: Option<&dyn crate::validation::deferred_types::ProviderTypeCheckContext>,
    resolution: ResolutionContext,
    scope: DiagnosticScope,
    resolve: &mut impl FnMut(&S<B>) -> Result<V<P, B>, ParseError>,
) -> Result<V<P, B>, ParseError> {
    match value {
        GenericValue::Deferred(DeferredValue::ModuleIf(deferred)) => {
            // HEAD validates known failures in both retained module-if branches.
            // Argument substitution still owns branch selection at runtime.
            let mut operands = Vec::new();
            let deferred = deferred.try_map(|value| {
                let lowered = resolve(value)?;
                let (plain, operand) = P::split_operand(lowered);
                operands.push(operand);
                Ok::<_, ParseError>(plain)
            })?;
            Ok(P::computed(
                operands,
                GenericValue::Deferred(DeferredValue::ModuleIf(Box::new(deferred))),
            ))
        }
        GenericValue::Deferred(
            DeferredValue::Coalesce { .. } | DeferredValue::ResourceRef { .. },
        ) => {
            unreachable!("reference and coalesce continuations are scheduled by the resolver")
        }
        GenericValue::Deferred(DeferredValue::IntegerArithmetic(expression)) => {
            let lhs = resolve(expression.lhs())?;
            let rhs = resolve(expression.rhs())?;
            let (lhs, lhs_p) = P::split_operand(lhs);
            let (rhs, rhs_p) = P::split_operand(rhs);
            let span = expression.operator_span();
            count(Event::IntegerArithmetic);
            let plain = expression
                .evaluate_with_operands(lhs, rhs)
                .map_err(|error| ParseError::integer_arithmetic(span, 0, error))?;
            Ok(P::computed(vec![lhs_p, rhs_p], plain))
        }
        GenericValue::Concrete(ConcreteValue::List(items)) => {
            let resolved: Result<Vec<_>, ParseError> = items.iter().map(resolve).collect();
            Ok(GenericValue::Concrete(ConcreteValue::List(resolved?)))
        }
        GenericValue::Concrete(ConcreteValue::Map(map)) => {
            let mut resolved = IndexMap::new();
            for (k, v) in map {
                resolved.insert(k.clone(), resolve(v)?);
            }
            Ok(GenericValue::Concrete(ConcreteValue::Map(resolved)))
        }
        GenericValue::Deferred(DeferredValue::Interpolation(parts)) => {
            let mut operands = Vec::new();
            let resolved = parts
                .iter()
                .map(|part| match part {
                    InterpolationPart::Literal(text) => {
                        Ok(InterpolationPart::Literal(text.clone()))
                    }
                    InterpolationPart::Expr(value) => {
                        let lowered = resolve(value)?;
                        let (plain, operand) = P::split_operand(lowered);
                        operands.push(operand);
                        Ok::<_, ParseError>(InterpolationPart::Expr(plain))
                    }
                })
                .collect::<Result<Vec<_>, _>>()?;
            reject_required_interpolation_unavailable(&resolved, resolution)?;
            count(Event::Interpolation);
            count(Event::Canonicalize);
            let plain =
                GenericValue::Deferred(DeferredValue::Interpolation(resolved)).canonicalize();
            Ok(P::computed(operands, plain))
        }
        GenericValue::Deferred(DeferredValue::Unavailable {
            name,
            reason,
            source_line,
            ..
        }) => {
            if !resolution.requires_available() {
                Ok(P::embed_plain(value.clone()))
            } else {
                Err(unavailable_builtin_error(*name, reason, *source_line))
            }
        }
        GenericValue::Deferred(DeferredValue::ResolvedFunctionCall {
            function,
            functions,
            args,
            source_line,
        }) => {
            let evaluation_line = source_line.get().unwrap_or(function.body.source_line);
            let mut operands = Vec::new();
            let resolved_args = args
                .iter()
                .map(|argument| {
                    argument.try_map_value(|value| {
                        let lowered = resolve(value)?;
                        let (plain, operand) = P::split_operand(lowered);
                        operands.push(operand);
                        Ok::<_, ParseError>(plain)
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
            count(Event::UserFunction);
            let evaluated = B::evaluate_resolved_user_function(
                function,
                functions,
                &resolved_args,
                config,
                session,
                evaluation_line,
            );
            if resolution.retains_failed_calls() && evaluated.is_err() {
                return Ok(P::computed(operands, value.clone()));
            }
            evaluated.map(|plain| P::computed(operands, plain))
        }
        GenericValue::Deferred(DeferredValue::FunctionCall {
            name,
            args,
            source_line,
        }) => {
            let authored_line = source_line.get();
            let mut operands = Vec::new();
            let resolved_args: Result<Vec<_>, ParseError> = args
                .iter()
                .map(|argument| {
                    argument.try_map_value(|value| {
                        let lowered = resolve(value)?;
                        let (plain, operand) = P::split_operand(lowered);
                        operands.push(operand);
                        Ok::<_, ParseError>(plain)
                    })
                })
                .collect();
            let resolved_args = resolved_args?;

            let all_args_resolved = resolved_args.iter().all(|argument| {
                argument.handle().is_some()
                    || argument.value().is_some_and(|value| {
                        (value)
                            .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
                            .map(|proof| proof.into_classification())
                            .is_ok_and(|knowledge| knowledge.permits_static_evaluation())
                    })
            });

            let eval_args: Vec<_> = resolved_args
                .iter()
                .map(super::functions::function_argument_as_eval)
                .collect();
            count(Event::Builtin);
            let plain = match crate::builtins::evaluate_builtin_with_config(
                name.as_str(),
                &eval_args,
                config,
                *source_line,
            ) {
                Ok(result) => {
                    count(Event::BuiltinSuccess);
                    result.into_value().map_err(|error| match authored_line {
                        Some(line) => ParseError::from_eval_value(error, line),
                        None => {
                            ParseError::Leaf(ParseErrorLeaf::UserFunctionError(error.to_string()))
                        }
                    })
                }
                Err(e) => {
                    if all_args_resolved {
                        let reason = if scope.is_secret() {
                            UnavailableReason::inside_secret()
                        } else {
                            UnavailableReason::from_builtin_error(e.to_string())
                        };
                        if !resolution.requires_available() {
                            Ok(GenericValue::Deferred(DeferredValue::Unavailable {
                                name: *name,
                                args: resolved_args,
                                reason,
                                source_line: *source_line,
                            }))
                        } else {
                            Err(unavailable_builtin_error(*name, &reason, *source_line))
                        }
                    } else {
                        // Args contain unresolved refs — keep as FunctionCall for later resolution
                        Ok(GenericValue::Deferred(DeferredValue::FunctionCall {
                            name: *name,
                            args: resolved_args,
                            source_line: *source_line,
                        }))
                    }
                }
            }?;
            Ok(P::computed(operands, plain))
        }
        GenericValue::Deferred(DeferredValue::Access(access)) => {
            let resolved_base = resolve(access.base())?;
            let (resolved_base, operand) = P::split_operand(resolved_base);
            count(Event::Access);
            let plain = access
                .rebuild_with_base(resolved_base, AccessMissPolicy::Error)
                .map_err(|error| {
                    ParseError::Leaf(ParseErrorLeaf::InvalidExpression {
                        line: access.source_line(),
                        message: error.to_string(),
                    })
                })?;
            Ok(P::computed(vec![operand], plain))
        }
        GenericValue::Deferred(DeferredValue::Secret(inner)) => {
            let mut operands = Vec::new();
            let plain = inner.try_map(|value| {
                let lowered = resolve(value)?;
                let (plain, operand) = P::split_operand(lowered);
                operands.push(P::protect_operand(inner, operand));
                Ok::<_, ParseError>(plain)
            })?;
            Ok(P::computed(
                operands,
                GenericValue::Deferred(DeferredValue::Secret(plain)),
            ))
        }
        GenericValue::Concrete(
            ConcreteValue::String(_)
            | ConcreteValue::EnumIdentifier(_)
            | ConcreteValue::CanonicalEnum(_)
            | ConcreteValue::Int(_)
            | ConcreteValue::Float(_)
            | ConcreteValue::Bool(_)
            | ConcreteValue::Duration(_)
            | ConcreteValue::StringList(_),
        )
        | GenericValue::Deferred(
            DeferredValue::BindingRef { .. }
            | DeferredValue::ProviderFunction(_)
            | DeferredValue::Unknown(_)
            | DeferredValue::Placeholder(_),
        ) => Ok(P::embed_plain(value.clone())),
        crate::resource::Value::Reference(never) | crate::resource::Value::Conversion(never) => {
            match *never {}
        }
    }
}

// Demanded roots reject attempted builtin failures; retained roots preserve
// their evidence. Protection controls masking independently of demand.
fn unavailable_builtin_error(
    name: crate::builtins::BuiltinFunction,
    reason: &UnavailableReason,
    source_line: DiagnosticSourceLine,
) -> ParseError {
    let message = format!("{name}(): {reason}");
    match source_line.get() {
        Some(line) => ParseError::Leaf(ParseErrorLeaf::InvalidExpression { line, message }),
        None => ParseError::Leaf(ParseErrorLeaf::UserFunctionError(message)),
    }
}

fn reject_required_interpolation_unavailable<B: BindingAddress>(
    parts: &[InterpolationPart<ParserPlaceholder, B>],
    resolution: ResolutionContext,
) -> Result<(), ParseError> {
    if !resolution.requires_available() {
        return Ok(());
    }
    for part in parts {
        if let InterpolationPart::Expr(value) = part
            && let Some(error) = crate::value_walk::find_required_unavailable(value, resolution)?
        {
            return Err(error);
        }
    }
    Ok(())
}

fn resolve_directive_function_calls(
    directives: &mut crate::resource::AuthoredDirectives,
    binding_map: &HashMap<String, HashMap<String, Value>>,
    config: &ProviderContext,
    session: Option<&dyn crate::validation::deferred_types::ProviderTypeCheckContext>,
    resolution: ResolutionContext,
) -> Result<(), ParseError> {
    directives.try_update_expressions(|_, expression| {
        expression.value = resolve_function_calls_only::<ParserPlaceholder, _>(
            &expression.value,
            binding_map,
            config,
            session,
            resolution,
        )
        .map_err(|error| match expression.source().declaration_location() {
            Some(location) => error.at(location),
            None => error,
        })?;
        Ok(())
    })
}

/// Retain user-function error locations before runtime resolution renders them.
pub(in crate::parser) fn resolve_backend_user_function_calls(
    value: &Value,
    session: &dyn crate::validation::deferred_types::ProviderTypeCheckContext,
) -> Result<Value, ParseError> {
    resolve_function_calls_only::<ParserPlaceholder, _>(
        value,
        &HashMap::new(),
        session.catalog(),
        Some(session),
        crate::config_loader::backend_resolution_context(strict_resolution_context()),
    )
}

/// Walk a value tree and finalize any `Value::Deferred(DeferredValue::FunctionCall)` placeholder
/// that the per-file parse deferred (typically because the user-fn
/// lives in a sibling `.crn` — #2444). Recurses through `List` / `Map`
/// / `Interpolation` containers so deferred calls inside them surface
/// too. Non-FunctionCall arms (`String`, `ResourceRef`,
/// `Interpolation` literals, etc.) pass through unchanged so earlier
/// passes that read raw forms keep working.
fn resolve_function_calls_only<P: ResolveKind, B: ProviderAttributeBindingPhase>(
    value: &GenericValue<ParserPlaceholder, B>,
    binding_map: &HashMap<String, HashMap<String, GenericValue<ParserPlaceholder, B>>>,
    config: &ProviderContext,
    session: Option<&dyn crate::validation::deferred_types::ProviderTypeCheckContext>,
    resolution: ResolutionContext,
) -> Result<V<P, B>, ParseError> {
    count(Event::CallsOnlyVisit);
    match value {
        GenericValue::Deferred(
            DeferredValue::ModuleIf(_)
            | DeferredValue::FunctionCall { .. }
            | DeferredValue::Unavailable { .. }
            | DeferredValue::ResolvedFunctionCall { .. }
            | DeferredValue::Access(_)
            | DeferredValue::Coalesce { .. }
            | DeferredValue::IntegerArithmetic(_)
            | DeferredValue::Secret(_),
        ) => resolve_value_with_config::<P, _>(value, binding_map, config, session, resolution),
        GenericValue::Concrete(ConcreteValue::List(items)) => {
            let resolved: Result<Vec<_>, ParseError> = items
                .iter()
                .map(|v| {
                    resolve_function_calls_only::<P, _>(v, binding_map, config, session, resolution)
                })
                .collect();
            Ok(GenericValue::Concrete(ConcreteValue::List(resolved?)))
        }
        GenericValue::Concrete(ConcreteValue::Map(map)) => {
            let mut resolved = IndexMap::new();
            for (k, v) in map {
                resolved.insert(
                    k.clone(),
                    resolve_function_calls_only::<P, _>(
                        v,
                        binding_map,
                        config,
                        session,
                        resolution,
                    )?,
                );
            }
            Ok(GenericValue::Concrete(ConcreteValue::Map(resolved)))
        }
        GenericValue::Deferred(DeferredValue::Interpolation(parts)) => {
            let mut operands = Vec::new();
            let resolved = parts
                .iter()
                .map(|part| match part {
                    InterpolationPart::Literal(text) => {
                        Ok(InterpolationPart::Literal(text.clone()))
                    }
                    InterpolationPart::Expr(value) => {
                        let lowered = resolve_function_calls_only::<P, _>(
                            value,
                            binding_map,
                            config,
                            session,
                            resolution,
                        )?;
                        let (plain, operand) = P::split_operand(lowered);
                        operands.push(operand);
                        Ok::<_, ParseError>(InterpolationPart::Expr(plain))
                    }
                })
                .collect::<Result<Vec<_>, _>>()?;
            reject_required_interpolation_unavailable(&resolved, resolution)?;
            count(Event::Interpolation);
            count(Event::Canonicalize);
            let plain =
                GenericValue::Deferred(DeferredValue::Interpolation(resolved)).canonicalize();
            Ok(P::computed(operands, plain))
        }
        GenericValue::Concrete(
            ConcreteValue::String(_)
            | ConcreteValue::EnumIdentifier(_)
            | ConcreteValue::CanonicalEnum(_)
            | ConcreteValue::Int(_)
            | ConcreteValue::Float(_)
            | ConcreteValue::Bool(_)
            | ConcreteValue::Duration(_)
            | ConcreteValue::StringList(_),
        )
        | GenericValue::Deferred(
            DeferredValue::ResourceRef { .. }
            | DeferredValue::BindingRef { .. }
            | DeferredValue::ProviderFunction(_)
            | DeferredValue::Unknown(_)
            | DeferredValue::Placeholder(_),
        ) => Ok(P::embed_plain(value.clone())),
        crate::resource::Value::Reference(never) | crate::resource::Value::Conversion(never) => {
            match *never {}
        }
    }
}

pub fn resolve_provider_unresolved_attributes_for_analysis<
    E: ExportParamLike<ParserPlaceholder, RelativeBindingName>,
    D,
>(
    parsed: &mut File<E, ParserPlaceholder, ParserPlaceholder, D, RelativeBindingName>,
    config: &ProviderContext,
) -> Result<(), AnalysisResolutionError>
where
    D: super::DeferredForPhaseTraversal<ParserPlaceholder, ParserPlaceholder, RelativeBindingName>,
{
    let locations = super::AnalysisTree::try_from_file(parsed)?
        .provider_attribute_locations()
        .to_vec();
    resolve_provider_unresolved_attributes_mapped(parsed, config, |index, key, error| {
        provider_analysis_failure(&locations, index, key, error)
    })
}

pub fn resolve_expanded_provider_unresolved_attributes_for_analysis<
    E: ExportParamLike<ParserPlaceholder, AbsoluteBindingAddress>,
    D,
>(
    parsed: &mut File<E, ParserPlaceholder, ParserPlaceholder, D, AbsoluteBindingAddress>,
    config: &ProviderContext,
) -> Result<(), AnalysisResolutionError>
where
    D: super::DeferredForPhaseTraversal<
            ParserPlaceholder,
            ParserPlaceholder,
            AbsoluteBindingAddress,
        >,
{
    let locations = super::AnalysisTree::try_from_file(parsed)?
        .provider_attribute_locations()
        .to_vec();
    resolve_provider_unresolved_attributes_mapped(parsed, config, |index, key, error| {
        provider_analysis_failure(&locations, index, key, error)
    })
}

pub fn finalize_provider_configs_for_analysis<
    E: ExportParamLike<ParserPlaceholder, B>,
    B: BindingAddress,
    D,
>(
    parsed: &mut File<E, ParserPlaceholder, ParserPlaceholder, D, B>,
) -> Result<(), AnalysisResolutionError>
where
    D: super::DeferredForPhaseTraversal<ParserPlaceholder, ParserPlaceholder, B>,
{
    let locations = super::AnalysisTree::try_from_file(parsed)?
        .provider_attribute_locations()
        .to_vec();
    finalize_provider_configs_mapped(parsed, |index, key, error| {
        provider_analysis_failure(&locations, index, key, error)
    })
}

/// Resolve `ResourceRef` values inside provider blocks'
/// `unresolved_attributes` against the merged binding map produced by
/// `parsed.resources` + `parsed.arguments` + `parsed.module_calls` +
/// `parsed.upstream_states`.
///
/// Call this **after** `module_resolver::resolve_modules_with_config`
/// has produced composition resources for module-call bindings, so that
/// `default_tags = mod.tags` can see the module's exported attribute
/// values. Then call [`finalize_provider_configs`] to drain the
/// (now-literal) values into the typed `default_tags` field.
///
/// Generic over the export-parameter shape so callers can pass either
/// `ParsedFile` or `InferredFile` — we only touch
/// `provider.unresolved_attributes`, never `export_params`.
pub fn resolve_provider_unresolved_attributes<E, D>(
    parsed: &mut super::File<E, ParserPlaceholder, ParserPlaceholder, D, RelativeBindingName>,
    config: &ProviderContext,
) -> Result<(), ParseError>
where
    D: super::DeferredForPhaseTraversal<ParserPlaceholder, ParserPlaceholder, RelativeBindingName>,
{
    resolve_provider_unresolved_attributes_for_phase(parsed, config)
}

/// Resolve deferred provider attributes after root/module binding expansion.
pub fn resolve_expanded_provider_unresolved_attributes<E, D>(
    parsed: &mut super::File<E, ParserPlaceholder, ParserPlaceholder, D, AbsoluteBindingAddress>,
    config: &ProviderContext,
) -> Result<(), ParseError>
where
    D: super::DeferredForPhaseTraversal<
            ParserPlaceholder,
            ParserPlaceholder,
            AbsoluteBindingAddress,
        >,
{
    resolve_provider_unresolved_attributes_for_phase(parsed, config)
}

fn resolve_provider_unresolved_attributes_for_phase<E, B: ProviderAttributeBindingPhase, D>(
    parsed: &mut super::File<E, ParserPlaceholder, ParserPlaceholder, D, B>,
    config: &ProviderContext,
) -> Result<(), ParseError>
where
    D: super::DeferredForPhaseTraversal<ParserPlaceholder, ParserPlaceholder, B>,
{
    resolve_provider_unresolved_attributes_mapped(parsed, config, |_, _, error| error)
}

fn resolve_provider_unresolved_attributes_mapped<E, B: ProviderAttributeBindingPhase, D, Failure>(
    parsed: &mut super::File<E, ParserPlaceholder, ParserPlaceholder, D, B>,
    config: &ProviderContext,
    mut map_error: impl FnMut(usize, &super::AttributeKey, ParseError) -> Failure,
) -> Result<(), Failure>
where
    D: super::DeferredForPhaseTraversal<ParserPlaceholder, ParserPlaceholder, B>,
{
    resolve_provider_unresolved_attributes_reporting(parsed, config, |index, key, error| {
        std::ops::ControlFlow::Break(map_error(index, key, error))
    })
}

fn resolve_provider_unresolved_attributes_reporting<
    E,
    B: ProviderAttributeBindingPhase,
    D,
    Failure,
>(
    parsed: &mut super::File<E, ParserPlaceholder, ParserPlaceholder, D, B>,
    config: &ProviderContext,
    mut report_error: impl FnMut(
        usize,
        &super::AttributeKey,
        ParseError,
    ) -> std::ops::ControlFlow<Failure>,
) -> Result<(), Failure>
where
    D: super::DeferredForPhaseTraversal<ParserPlaceholder, ParserPlaceholder, B>,
{
    let mut binding_map: HashMap<String, HashMap<String, GenericValue<ParserPlaceholder, B>>> =
        HashMap::new();
    // carina#3181: walk every top-level resource — managed, data source,
    // and composition. This runs after module expansion, so composition resources
    // exist and a provider attr like `default_tags = mod.tags` resolves
    // through the module-call composition.
    for rref in parsed.iter_top_level_resources() {
        if let Some(binding_name) = rref.binding() {
            binding_map.insert(binding_name.to_string(), rref.resolved_attributes());
        }
    }
    for arg in &parsed.arguments {
        binding_map.entry(arg.name.clone()).or_default();
    }
    for call in &parsed.module_calls {
        if let Some(ref name) = call.binding_name {
            binding_map.entry(name.to_string()).or_default();
        }
    }
    for us in &parsed.upstream_states {
        binding_map.entry(us.binding.to_string()).or_default();
    }
    for wb in &parsed.wait_bindings {
        binding_map
            .entry(wb.binding.as_str().to_string())
            .or_default();
    }
    for (index, provider) in parsed.providers.iter_mut().enumerate() {
        let mut resolved = IndexMap::new();
        for (key, expr) in &provider.unresolved_attributes {
            let r = match resolve_value_with_config::<ParserPlaceholder, _>(
                expr,
                &binding_map,
                config,
                None,
                strict_resolution_context(),
            )
            .and_then(|value| crate::resource::PublicValue::admit(value).map_err(ParseError::from))
            {
                Ok(value) => value,
                Err(error) => match report_error(index, key, error) {
                    std::ops::ControlFlow::Break(error) => return Err(error),
                    std::ops::ControlFlow::Continue(()) => expr.clone(),
                },
            };
            resolved.insert(key.clone(), r);
        }
        provider.unresolved_attributes = resolved.into();
    }
    Ok(())
}

/// Resolve `ResourceRef` values inside provider blocks' `attributes`
/// against a binding map built from `parsed`'s resources and `remote_bindings`
/// (the values fetched by the CLI's shared upstream-loading step).
///
/// This is the strict plan/apply-time counterpart to the edit-tolerant
/// [`resolve_provider_unresolved_attributes`] pass. It resolves both regular
/// provider attributes and the values inside `default_tags`; tag merging
/// remains deferred until desired normalization. The regular
/// `provider.attributes` map can contain refs nested inside
/// struct literals — `assume_role = { role_arn = upstream.arn }` is the
/// motivating case (carina#3182) — and those refs need to be substituted
/// before the attributes cross the WASM provider boundary in
/// `create_provider`.
///
/// Every construction-time provider attribute is resolved and then checked
/// before the typed result is minted. Unknown references therefore fail here;
/// validation/LSP paths that intentionally tolerate incomplete edits use the
/// lower-level parser resolution passes and never receive
/// [`ResolvedProviderConfigs`].
pub fn resolve_provider_attributes_with_remote<E, D>(
    parsed: &super::File<E, NoPlaceholder, LoopSlot, D, AbsoluteBindingAddress>,
    remote_bindings: &crate::upstream_exports::AdmittedRemoteBindings,
    config: &dyn crate::validation::deferred_types::ProviderTypeCheckContext,
    preread: &super::PreReadProviderSecrets,
) -> Result<ResolvedProviderConfigs, ProviderConfigResolutionError> {
    ResolvedProviderConfigs::resolve_with_remote(parsed, remote_bindings, config, preread)
}

/// One binding snapshot serves both typed provider-configuration routes.
struct ProviderAttributeBindings {
    resolved: crate::binding_index::ResolvedBindings<NoPlaceholder, AbsoluteBindingAddress>,
    parser: std::collections::BTreeMap<String, std::collections::BTreeMap<String, RuntimeValue>>,
}

#[cfg(test)]
mod provider_attribute_binding_tests {
    use super::*;
    use crate::binding_index::BindingValueSource;
    use crate::resource::{
        LiveComposition, LiveCompositionSignature, ResolvedResourceId, RootScope,
    };

    fn fixture() -> File<(), NoPlaceholder, LoopSlot, (), AbsoluteBindingAddress> {
        let scope = RootScope::new();
        let mut file = File::default();
        file.resources.push(
            crate::resource::Resource::with_provider("mock", "test.resource", "managed", None)
                .with_absolute_binding(scope.resolve(RelativeBindingName::new("managed"))),
        );
        let mut data_source =
            crate::resource::DataSource::with_provider("mock", "test.Lookup", "query", None);
        data_source.binding = Some(scope.resolve(RelativeBindingName::new("query")));
        file.data_sources.push(data_source);
        file.compositions.push(LiveComposition {
            id: ResolvedResourceId::new(crate::resource::ResourceId::with_identity(
                "_virtual.module",
                "component",
            )),
            signature: LiveCompositionSignature {
                arguments: IndexMap::new(),
                attributes: IndexMap::new(),
                pending_constraints: Vec::new(),
            },
            binding: Some(scope.resolve(RelativeBindingName::new("component"))),
            dependency_bindings: BTreeSet::new(),
            module_name: "component".into(),
            instance: "component".into(),
            call_path: Default::default(),
            quoted_string_attrs: HashSet::new(),
            declaration: Default::default(),
        });
        file
    }

    #[test]
    fn provider_attribute_bindings_keep_managed_provenance() {
        let bindings = ProviderAttributeBindings::new(&fixture(), &Default::default());
        assert_eq!(
            bindings.resolved.source("managed"),
            Some(&BindingValueSource::Managed)
        );
    }

    #[test]
    fn provider_attribute_bindings_keep_data_source_provenance() {
        let bindings = ProviderAttributeBindings::new(&fixture(), &Default::default());
        assert_eq!(
            bindings.resolved.source("query"),
            Some(&BindingValueSource::DataSource)
        );
    }

    #[test]
    fn provider_attribute_bindings_keep_composition_provenance() {
        let bindings = ProviderAttributeBindings::new(&fixture(), &Default::default());
        assert_eq!(
            bindings.resolved.source("component"),
            Some(&BindingValueSource::Composition)
        );
    }
}

impl ProviderAttributeBindings {
    fn new<E, D>(
        parsed: &super::File<E, NoPlaceholder, LoopSlot, D, AbsoluteBindingAddress>,
        remote: &crate::upstream_exports::AdmittedRemoteBindings,
    ) -> Self {
        let mut resolved = crate::binding_index::ResolvedBindings::default();
        let mut parser = std::collections::BTreeMap::new();
        for rref in parsed.iter_top_level_resources() {
            if let Some(binding) = rref.binding() {
                let (attributes, source) = match rref {
                    super::TopLevelResourceRef::Resource(resource) => (
                        resource
                            .resolved_attributes()
                            .into_iter()
                            .collect::<std::collections::BTreeMap<_, _>>(),
                        crate::binding_index::BindingValueSource::Managed,
                    ),
                    super::TopLevelResourceRef::DataSource(data_source) => (
                        data_source
                            .attributes
                            .iter()
                            .map(|(key, value)| (key.clone(), value.clone()))
                            .collect(),
                        crate::binding_index::BindingValueSource::DataSource,
                    ),
                    super::TopLevelResourceRef::LiveComposition(composition) => (
                        composition
                            .signature
                            .attributes
                            .iter()
                            .filter_map(|(name, attribute)| {
                                attribute.value().map(|value| (name.clone(), value))
                            })
                            .collect(),
                        crate::binding_index::BindingValueSource::Composition,
                    ),
                };
                parser.insert(binding.to_string(), attributes.clone());
                resolved.set_values_with_completeness(
                    binding,
                    attributes,
                    source,
                    crate::binding_index::BindingCompleteness::Incomplete,
                );
            }
        }
        resolved.install_upstream(remote);
        for (binding, attributes) in remote {
            parser.insert(binding.clone(), (**attributes).clone());
        }
        Self { resolved, parser }
    }

    fn resolve(
        &self,
        expr: &crate::resource::PublicValue,
        session: &dyn crate::validation::deferred_types::ProviderTypeCheckContext,
    ) -> Result<crate::resource::PublicValue, ProviderConfigResolutionError> {
        let parser_expr = expr
            .as_value()
            .clone()
            .into_placeholder_type::<ParserPlaceholder>();
        let parser_resolved = resolve_value_with_binding_lookup::<ParserPlaceholder, _>(
            &parser_expr,
            &|binding: &AbsoluteBindingAddress, attribute: &str| {
                self.parser
                    .get(binding.as_str())
                    .and_then(|attributes| attributes.get(attribute))
                    .cloned()
                    .map(RuntimeValue::into_placeholder_type)
            },
            session.catalog(),
            Some(session),
            strict_resolution_context(),
            DiagnosticScope::Public,
        )?;
        let expanded = parser_resolved.into_expanded()?;
        Ok(
            crate::resource::PublicValue::admit(crate::resolver::resolve_deferred_ref_value(
                &expanded,
                &self.resolved,
                session,
            )?)
            .map_err(crate::resolver::ResolutionError::from)?,
        )
    }

    fn attributes(
        &self,
        provider: &str,
        attributes: &super::ConfigurationAttributes<super::ProviderConfigValue>,
        session: &dyn crate::validation::deferred_types::ProviderTypeCheckContext,
        instance: &crate::provider::ProviderInstanceKey,
        preread: &super::PreReadProviderSecrets,
    ) -> Result<
        super::ConfigurationAttributes<super::ProviderConfigValue>,
        ProviderConfigResolutionError,
    > {
        let mut resolved: super::ConfigurationAttributes<super::ProviderConfigValue> = attributes
            .iter()
            .map(|(key, value)| {
                let value = match value {
                    super::ProviderConfigValue::Authored(recipe) => {
                        super::ProviderConfigValue::secret(recipe.resolve(
                            provider,
                            &key.to_string(),
                            &session.catalog().environment,
                        )?)
                    }
                    super::ProviderConfigValue::Resolved(resolved) => {
                        if let Some(public) = resolved.as_public() {
                            super::ProviderConfigValue::public(self.resolve(public, session)?)
                        } else {
                            value.clone()
                        }
                    }
                    super::ProviderConfigValue::Saved(_) | super::ProviderConfigValue::Unjudged => {
                        return Err(ProviderConfigInvariantError::UnresolvedSecret {
                            provider: provider.into(),
                            attribute: key.clone(),
                        }
                        .into());
                    }
                };
                Ok((key.clone(), value))
            })
            .collect::<Result<_, ProviderConfigResolutionError>>()?;
        if let Some(schema) = session.catalog().provider_config_schemas.get(provider) {
            for (attribute, candidates) in schema.credential_defaults() {
                if resolved.contains_key(attribute.as_str()) {
                    continue;
                }
                let Some(declaration) = schema.parts().get(attribute) else {
                    continue;
                };
                let crate::schema::ConfigSecrecy::Secret(requirement) = declaration.secrecy()
                else {
                    continue;
                };
                if let Some(secret) = preread.get(instance, attribute) {
                    resolved.insert(
                        attribute.as_str(),
                        super::ProviderConfigValue::secret(secret.clone()),
                    );
                } else if requirement == crate::schema::SecretRequirement::Required {
                    return Err(crate::validation::provider_secrets::ProviderSecretResolutionError::RequiredDefault { provider: provider.into(), attribute: attribute.clone(), candidates: candidates.clone() }.into());
                }
            }
        }
        Ok(resolved)
    }
}

impl ResolvedProviderConfigs {
    /// Strict desired-input resolution retains and resolves every default.
    pub fn resolve_with_remote<E, D>(
        parsed: &super::File<E, NoPlaceholder, LoopSlot, D, AbsoluteBindingAddress>,
        remote: &crate::upstream_exports::AdmittedRemoteBindings,
        session: &dyn crate::validation::deferred_types::ProviderTypeCheckContext,
        preread: &super::PreReadProviderSecrets,
    ) -> Result<Self, ProviderConfigResolutionError> {
        let providers = resolve_desired_provider_configs(parsed, remote, session, preread)?;
        Self::from_resolved(providers).map_err(Into::into)
    }
}

fn resolve_desired_provider_configs<E, D>(
    parsed: &super::File<E, NoPlaceholder, LoopSlot, D, AbsoluteBindingAddress>,
    remote: &crate::upstream_exports::AdmittedRemoteBindings,
    session: &dyn crate::validation::deferred_types::ProviderTypeCheckContext,
    preread: &super::PreReadProviderSecrets,
) -> Result<Vec<RuntimeProviderConfig>, ProviderConfigResolutionError> {
    let bindings = ProviderAttributeBindings::new(parsed, remote);
    let mut providers = Vec::with_capacity(parsed.providers.len());
    let mut checked = parsed.providers.clone();
    crate::validation::provider_secrets::admit_sources(
        &mut checked,
        parsed.parser_binding_metadata.syntax(),
        session.catalog(),
    )?;
    for original in &checked {
        let mut provider = original.clone();
        provider.attributes = bindings.attributes(
            &original.name,
            &original.attributes,
            session,
            &crate::provider::ProviderInstanceKey::from(original),
            preread,
        )?;
        // Read-only validation retains the authored default map. A later
        // desired consumer must resolve it, never silently ignore it.
        if let Some(expr) = provider
            .unresolved_attributes
            .shift_remove(DEFAULT_TAGS_ATTRIBUTE)
        {
            let value = bindings.resolve(&expr, session)?;
            provider.default_tags = match value.into_value() {
                GenericValue::Concrete(GenericConcreteValue::Map(tags)) => {
                    super::ConfigurationAttributes::from_literal_map(tags)
                        .into_try_map(crate::resource::PublicValue::admit)
                        .map_err(crate::resolver::ResolutionError::from)?
                }
                value => {
                    ResolvedProviderConfigs::check_value(
                        &provider.name,
                        &DEFAULT_TAGS_ATTRIBUTE.into(),
                        &value,
                    )?;
                    return Err(ProviderConfigInvariantError::ExpectedMap {
                        provider: provider.name.clone(),
                        attribute: DEFAULT_TAGS_ATTRIBUTE.into(),
                    }
                    .into());
                }
            };
        }
        let mut tags = super::ConfigurationAttributes::new();
        for (key, value) in &provider.default_tags {
            tags.insert(key.clone(), bindings.resolve(value, session)?);
        }
        provider.default_tags = tags;
        providers.push(provider);
    }
    Ok(providers)
}

impl ReadOnlyProviderConfigs {
    /// Resolve only construction attributes. Default tags and their deferred
    /// whole-map expression are never read, evaluated, or copied into this type.
    pub fn resolve_with_remote<E, D>(
        parsed: &super::File<E, NoPlaceholder, LoopSlot, D, AbsoluteBindingAddress>,
        remote: &crate::upstream_exports::AdmittedRemoteBindings,
        session: &dyn crate::validation::deferred_types::ProviderTypeCheckContext,
        preread: &super::PreReadProviderSecrets,
    ) -> Result<Self, ProviderConfigResolutionError> {
        let bindings = ProviderAttributeBindings::new(parsed, remote);
        let mut configs = Vec::with_capacity(parsed.providers.len());
        let mut errors = Vec::new();
        let mut checked = parsed.providers.clone();
        crate::validation::provider_secrets::admit_sources(
            &mut checked,
            parsed.parser_binding_metadata.syntax(),
            session.catalog(),
        )?;
        for provider in &checked {
            let attributes = bindings
                .attributes(
                    &provider.name,
                    &provider.attributes,
                    session,
                    &crate::provider::ProviderInstanceKey::from(provider),
                    preread,
                )?
                .into_iter()
                .map(|(key, value)| {
                    value
                        .into_resolved()
                        .map(|value| (key.clone(), value))
                        .map_err(|_| ProviderConfigInvariantError::UnresolvedSecret {
                            provider: provider.name.clone(),
                            attribute: key,
                        })
                })
                .collect::<Result<super::ConfigurationAttributes<_>, _>>()?;
            for (key, value) in &attributes {
                if let Err(error) = ResolvedProviderConfigs::check_value(&provider.name, key, value)
                {
                    errors.push(error);
                }
            }
            configs.push(ReadOnlyProviderConfig {
                name: provider.name.clone(),
                attributes,
                source: provider.source.clone(),
                binding: provider.binding.clone(),
            });
        }
        ProviderConfigInvariantError::collect(errors)?;
        Ok(Self { configs })
    }
}

/// Drain `ProviderConfig.unresolved_attributes` and promote resolved
/// well-known attributes into their typed fields. Run **after**
/// [`resolve_resource_refs`] (and, for module-call deferrals,
/// [`resolve_provider_unresolved_attributes`]) so deferred references
/// have a chance to resolve to literals first.
///
/// Today only `default_tags` is handled; `source` / `version` /
/// `revision` peel sites still use the legacy parse-time shape (#2757).
///
/// Errors when a resolved value has the wrong shape (e.g.
/// `default_tags = "string"`).
pub fn finalize_provider_configs<E, B: BindingAddress, D>(
    parsed: &mut super::File<
        E,
        crate::resource::ParserPlaceholder,
        crate::resource::ParserPlaceholder,
        D,
        B,
    >,
) -> Result<(), ParseError> {
    finalize_provider_configs_mapped(parsed, |_, _, error| error)
}

fn finalize_provider_configs_mapped<E, B: BindingAddress, D, Failure>(
    parsed: &mut super::File<
        E,
        crate::resource::ParserPlaceholder,
        crate::resource::ParserPlaceholder,
        D,
        B,
    >,
    mut map_error: impl FnMut(usize, &super::AttributeKey, ParseError) -> Failure,
) -> Result<(), Failure> {
    for (index, provider) in parsed.providers.iter_mut().enumerate() {
        if let Some(value) = provider
            .unresolved_attributes
            .shift_remove(DEFAULT_TAGS_ATTRIBUTE)
        {
            provider.default_tags = super::ConfigurationAttributes::from_literal_map(
                provider_default_tags_map(&provider.name, &value)
                    .map_err(|error| map_error(index, &DEFAULT_TAGS_ATTRIBUTE.into(), error))?
                    .iter()
                    .map(|(key, value)| {
                        (
                            key.clone(),
                            crate::resource::PublicValue::admit(value.clone())
                                .expect("children of a public map are public"),
                        )
                    })
                    .collect::<IndexMap<_, _>>(),
            );
        }
        debug_assert!(
            provider.unresolved_attributes.is_empty(),
            "unresolved_attributes must be drained by finalize",
        );
    }
    Ok(())
}

fn provider_default_tags_map<'a, B: BindingAddress>(
    name: &str,
    value: &'a GenericValue<ParserPlaceholder, B>,
) -> Result<&'a IndexMap<String, GenericValue<ParserPlaceholder, B>>, ParseError> {
    match value {
        GenericValue::Concrete(GenericConcreteValue::Map(tags)) => Ok(tags),
        other => Err(ParseError::Leaf(ParseErrorLeaf::InvalidExpression {
            line: 0,
            message: format!(
                "Provider '{name}': {DEFAULT_TAGS_ATTRIBUTE} must resolve to a map, got {other:?}"
            ),
        })),
    }
}

/// A provider's preview and its resolution status have one private owner.
pub(crate) struct ProviderInputPreview {
    config: super::ProviderConfig<ParserPlaceholder, AbsoluteBindingAddress>,
    status: ProviderInputStatus,
}

#[derive(Clone, Copy)]
pub(crate) enum ProviderInputStatus {
    Complete,
    Failed,
}

impl ProviderInputPreview {
    pub(crate) fn config(
        &self,
    ) -> &super::ProviderConfig<ParserPlaceholder, AbsoluteBindingAddress> {
        &self.config
    }
    pub(crate) fn status(&self) -> ProviderInputStatus {
        self.status
    }
}

/// Diagnostic preview shares the ordinary resolver and default-map gate, but
/// retains each failed expression and continues with independent providers.
pub(crate) fn preview_expanded_provider_inputs<E>(
    source: &super::ModuleResolvedFile<E>,
    config: &ProviderContext,
) -> Vec<ProviderInputPreview>
where
    E: ExportParamLike<ParserPlaceholder, AbsoluteBindingAddress> + Clone,
{
    let mut file = source.clone();
    let mut statuses = vec![ProviderInputStatus::Complete; file.providers.len()];
    let resolved: Result<(), std::convert::Infallible> =
        resolve_provider_unresolved_attributes_reporting(
            &mut file,
            config,
            |index, _key, _error| {
                statuses[index] = ProviderInputStatus::Failed;
                std::ops::ControlFlow::Continue(())
            },
        );
    match resolved {
        Ok(()) => {}
        Err(never) => match never {},
    }
    for (index, provider) in file.providers.iter_mut().enumerate() {
        if let Some(value) = provider
            .unresolved_attributes
            .shift_remove(DEFAULT_TAGS_ATTRIBUTE)
        {
            match provider_default_tags_map(&provider.name, &value) {
                Ok(tags) => {
                    provider.default_tags = super::ConfigurationAttributes::from_literal_map(
                        tags.iter()
                            .map(|(key, value)| {
                                (
                                    key.clone(),
                                    crate::resource::PublicValue::admit(value.clone())
                                        .expect("children of a public map are public"),
                                )
                            })
                            .collect::<IndexMap<_, _>>(),
                    )
                }
                Err(_error) => {
                    statuses[index] = ProviderInputStatus::Failed;
                    provider
                        .unresolved_attributes
                        .insert(DEFAULT_TAGS_ATTRIBUTE, value);
                }
            }
        }
    }
    file.providers
        .into_iter()
        .zip(statuses)
        .map(|(config, status)| ProviderInputPreview { config, status })
        .collect()
}

#[cfg(test)]
mod resolve_access_tests {
    use super::*;

    #[test]
    fn resource_ref_resolution_never_discards_authored_path_segments() {
        let mut parsed = crate::parser::parse(
            r#"
let q = mock.test.resource { name = "q-z" }
let consumer = mock.test.resource { name = q.name[0] }
"#,
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("parse resource path fixture");
        let authored = parsed.resources[1]
            .get_attr("name")
            .expect("consumer name")
            .clone();
        assert!(matches!(
            &authored,
            Value::Deferred(DeferredValue::ResourceRef { path })
                if path.segments().len() == 1
        ));

        resolve_resource_refs_with_config(
            &mut parsed,
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("resolution keeps validation-owned paths deferred");

        crate::assert_differ_eq!(
            parsed.resources[1].get_attr("name"),
            Some(&authored),
            "resolving the known base attribute must not erase its postfix path",
        );
    }
}

#[cfg(test)]
#[path = "resolve_context_tests.rs"]
mod context_tests;

#[cfg(test)]
mod unavailable_evaluation_tests {
    use super::*;

    const MISSING_ENV: &str = "CARINA_TEST_UNAVAILABLE_EVALUATION_3974";

    fn parsed_with_comment(expression: &str) -> ParsedFile {
        parsed_with_comment_and_config(
            expression,
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
    }

    fn parsed_with_comment_and_config(expression: &str, config: &ProviderContext) -> ParsedFile {
        crate::parser::parse(
            &format!(
                r#"
let item = mock.test.resource {{
  name    = "unavailable-evaluation"
  comment = {expression}
}}
"#,
            ),
            config,
        )
        .expect("parse unavailable evaluation fixture")
    }

    fn comment(parsed: &ParsedFile) -> &Value {
        parsed.resources[0]
            .get_attr("comment")
            .expect("fixture comment")
    }

    #[test]
    fn permissive_resolution_distinguishes_failed_and_pending_builtin_calls() {
        let mut failed = parsed_with_comment(&format!(r#"env("{MISSING_ENV}")"#));
        resolve_resource_refs_defer_unknown_functions(
            &mut failed,
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("permissive resolution retains a diagnostic value");

        match comment(&failed) {
            Value::Deferred(DeferredValue::Unavailable {
                name, args, reason, ..
            }) => {
                assert_eq!(*name, crate::builtins::BuiltinFunction::env);
                assert!(matches!(
                    args.as_slice(),
                    [argument]
                        if matches!(
                            argument.value(),
                            Some(Value::Concrete(ConcreteValue::String(value)))
                                if value == MISSING_ENV
                        )
                ));
                assert_eq!(
                    reason.as_str(),
                    format!("environment variable '{MISSING_ENV}' is not set")
                );
            }
            other => panic!("failed ready call must be Unavailable, got {other:?}"),
        }
        assert!(!matches!(
            (comment(&failed))
                .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
                .map(|proof| proof.into_classification()),
            Ok(crate::resource::knowledge::Classification::Known(_))
        ));
        assert!(
            !(comment(&failed))
                .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
                .map(|proof| proof.into_classification())
                .is_ok_and(|knowledge| knowledge.permits_static_evaluation())
        );

        let mut pending = crate::parser::parse(
            r#"
let origin = mock.test.resource { name = "origin" }
let item = mock.test.resource {
  name    = "pending-evaluation"
  comment = upper(origin.identifier)
}
"#,
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("parse pending evaluation fixture");
        resolve_resource_refs_defer_unknown_functions(
            &mut pending,
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("pending call remains deferred");
        assert!(matches!(
            pending.resources[1].get_attr("comment"),
            Some(Value::Deferred(DeferredValue::FunctionCall {
                name: crate::builtins::BuiltinFunction::upper,
                ..
            }))
        ));
    }

    #[test]
    fn strict_resolution_reports_the_original_unavailable_builtin_error() {
        let mut parsed = parsed_with_comment(&format!(r#"env("{MISSING_ENV}")"#));
        resolve_resource_refs_defer_unknown_functions(
            &mut parsed,
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("permissive pass");

        let error = resolve_resource_refs_with_config(
            &mut parsed,
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect_err("strict pass must reject an unavailable unwrapped builtin");
        assert!(
            error
                .to_string()
                .contains(&format!("environment variable '{MISSING_ENV}' is not set")),
            "strict pass lost the original builtin diagnostic: {error}",
        );
    }

    #[test]
    fn secret_origin_4275_round3_strict_resolution_rejects_recorded_static_failure() {
        let config = ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let mut parsed =
            parsed_with_comment(r#"secret(cidr_subnet("private-invalid-cidr", 1, 1))"#);
        resolve_resource_refs_defer_unknown_functions(&mut parsed, &config)
            .expect("permissive pass retains the protected failure");
        let error = resolve_resource_refs_with_config(&mut parsed, &config)
            .expect_err("a deterministic builtin failure must fail the strict pass");
        assert!(
            error
                .to_string()
                .contains(crate::resource::INSIDE_SECRET_MESSAGE),
            "{error}"
        );
        for rendered in [error.to_string(), format!("{error:?}")] {
            assert!(!rendered.contains("private-invalid-cidr"), "{rendered}");
        }
    }

    #[test]
    fn secret_wraps_an_unavailable_value_without_losing_taint() {
        let mut parsed = parsed_with_comment(&format!(r#"secret(env("{MISSING_ENV}"))"#));
        resolve_resource_refs_defer_unknown_functions(
            &mut parsed,
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("permissive pass");

        assert!(matches!(
            comment(&parsed),
            Value::Deferred(DeferredValue::Secret(inner))
                if matches!(inner.value().expose_plaintext(), Value::Deferred(DeferredValue::Unavailable {
                    name: crate::builtins::BuiltinFunction::env,
                    ..
                }))
        ));
    }

    #[test]
    fn unavailable_reason_shows_an_env_derived_variable_name() {
        const NAME_SOURCE: &str = "CARINA_TEST_UNAVAILABLE_NAME_SOURCE_3974";
        const MISSING_NAME: &str = "CARINA_TEST_MISSING_VARIABLE_NAME_3974";
        let config = ProviderContext::new(crate::EnvironmentSnapshot::new([(
            NAME_SOURCE.to_string(),
            MISSING_NAME.into(),
        )]));
        let mut parsed =
            parsed_with_comment_and_config(&format!(r#"env(env("{NAME_SOURCE}"))"#), &config);
        resolve_resource_refs_defer_unknown_functions(&mut parsed, &config)
            .expect("permissive pass");

        let Value::Deferred(DeferredValue::Unavailable { reason, .. }) = comment(&parsed) else {
            panic!(
                "nested env failure must be unavailable: {:?}",
                comment(&parsed)
            );
        };
        assert_eq!(
            reason.as_str(),
            format!("environment variable '{MISSING_NAME}' is not set")
        );
        assert!(format!("{reason:?}").contains(MISSING_NAME));
    }
}

#[cfg(test)]
mod seed_precedence_tests {
    use super::*;
    use crate::parser::entry::SeedKind;

    #[test]
    fn structural_let_stays_out_of_value_model_and_seeds_as_typed_structural() {
        let parsed = crate::parser::parse(
            "let cluster = mock.compute.Instance { name = \"example\" }",
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("parse structural let");
        assert!(
            !parsed.variables.contains_key("cluster"),
            "structural handles must not enter the Value model"
        );

        let seeds = collect_seed_bindings_merged(&parsed);
        let cluster_seed = seeds
            .iter()
            .find(|seed| seed.name() == "cluster")
            .expect("cluster seed missing");

        match cluster_seed.kind() {
            SeedKind::TypedStructural(_)
            | SeedKind::Provisional
            | SeedKind::StructuralAlias(_)
            | SeedKind::ModuleParameter(_) => {}
            SeedKind::Value { value, .. } => {
                panic!("structural binding `cluster` must seed as Structural, not Value({value:?})")
            }
        }
    }

    #[test]
    fn plain_let_literal_seeds_as_value() {
        // A `let bad_name = 'literal'` shape: `bad_name` appears in
        // `parsed.variables` only, not in any structural source.
        let mut parsed = ParsedFile::default();
        parsed.variables.insert(
            "bad_name".to_string(),
            crate::resource::PublicValue::admit(Value::Concrete(ConcreteValue::String(
                "literal".into(),
            )))
            .unwrap(),
        );

        let seeds = collect_seed_bindings_merged(&parsed);
        let bad_seed = seeds
            .iter()
            .find(|seed| seed.name() == "bad_name")
            .expect("bad_name seed missing");

        match bad_seed.kind() {
            SeedKind::Value { value, .. } => {
                crate::assert_differ_eq!(
                    value,
                    &Value::Concrete(ConcreteValue::String("literal".into())),
                    "Value seed must carry the actual literal"
                );
            }
            SeedKind::TypedStructural(_)
            | SeedKind::Provisional
            | SeedKind::StructuralAlias(_)
            | SeedKind::ModuleParameter(_) => {
                panic!("plain value let must seed as Value, not a non-value seed")
            }
        }
    }

    #[test]
    fn deferred_for_templates_receive_function_evaluation() {
        let mut parsed = crate::parser::parse(
            r#"
let source = mock.compute.Instance {
  name = "source"
}

for item in source.arn {
  mock.test.resource {
    name    = "child"
    comment = secret("DEFERRED_TEMPLATE_PLAINTEXT")
  }
}
"#,
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("parse deferred for fixture");
        let crate::parser::DeferredForBody::Resource(template) =
            parsed.parsed_deferred_for_expressions()[0].body()
        else {
            panic!("deferred fixture body must be a resource")
        };
        assert!(matches!(
            template.attributes().get("comment"),
            Some(Value::Deferred(DeferredValue::Secret(_)))
        ));

        resolve_resource_refs_with_config(
            &mut parsed,
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("resolve deferred template functions");

        let crate::parser::DeferredForBody::Resource(template) =
            parsed.parsed_deferred_for_expressions()[0].body()
        else {
            panic!("deferred fixture body must be a resource")
        };
        assert!(matches!(
            template.attributes().get("comment"),
            Some(Value::Deferred(DeferredValue::Secret(_)))
        ));
    }
}

#[cfg(test)]
mod review2_cycle_tests {
    use super::*;

    #[test]
    fn long_value_binding_cycle_checks_preserve_the_existing_cycle_diagnostic() {
        for last in [127, 128, 256, 5000] {
            let mut variables = IndexMap::new();
            for index in (1..=last).rev() {
                variables.insert(
                    format!("r{index}"),
                    Value::Deferred(DeferredValue::BindingRef {
                        binding: format!("r{}", index - 1).into(),
                    }),
                );
            }
            variables.insert("r0".into(), Value::Concrete(ConcreteValue::Int(0)));
            let structural = HashSet::new();
            assert!(
                find_let_binding_cycle(
                    &variables
                        .iter()
                        .map(|(key, value)| (
                            key.clone(),
                            crate::resource::PublicValue::admit(value.clone()).unwrap()
                        ))
                        .collect(),
                    &structural
                )
                .is_none()
            );
            variables.insert(
                "r0".into(),
                Value::Deferred(DeferredValue::BindingRef {
                    binding: format!("r{last}").into(),
                }),
            );
            let cycle = find_let_binding_cycle(
                &variables
                    .iter()
                    .map(|(key, value)| {
                        (
                            key.clone(),
                            crate::resource::PublicValue::admit(value.clone()).unwrap(),
                        )
                    })
                    .collect(),
                &structural,
            )
            .unwrap();
            assert_eq!(cycle.len(), last + 2);
            assert!(cycle.iter().all(|path| !path.is_secret()));
        }
    }
    #[test]
    fn review2_f8_let_cycle_keeps_public_chain_and_protects_secret_roots() {
        let reference = |name: &str| {
            Value::Deferred(DeferredValue::BindingRef {
                binding: name.into(),
            })
        };
        let public = IndexMap::from([("a".into(), reference("b")), ("b".into(), reference("a"))]);
        assert_eq!(
            reject_cyclic_let_bindings_in_variables(
                &public
                    .into_iter()
                    .map(|(key, value)| (key, crate::resource::PublicValue::admit(value).unwrap()))
                    .collect(),
                &HashSet::new()
            )
            .unwrap_err()
            .to_string(),
            "Cyclic let binding detected: a -> b -> a"
        );
        assert!(
            crate::resource::PublicValue::admit(Value::Deferred(DeferredValue::Secret(
                crate::resource::SecretPayload::from_observation(reference("root")),
            )))
            .is_err()
        );
    }
}

impl From<crate::resource::SecretInPublicPosition> for RootInputFailure {
    fn from(error: crate::resource::SecretInPublicPosition) -> Self {
        ParseError::from(error).into()
    }
}
