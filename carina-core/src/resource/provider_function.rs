//! An authored invocation is a recipe, never a value-bearing secret payload.
use super::*;
use crate::provider::{HostError, ProviderInstanceKey, ProviderRouter};
use crate::validation::secret_uses::{AllowedSecretPosition, KnownProviderArguments};
use std::sync::{Arc, Mutex};

/// A retained recipe has no value projection or conversion to a secret payload.
///
/// ```compile_fail,E0308
/// use carina_core::resource::{ProviderFunctionCall, SecretPayload, NoPlaceholder, AbsoluteBindingAddress};
/// fn bypass(call: ProviderFunctionCall) -> SecretPayload<NoPlaceholder, AbsoluteBindingAddress> { call }
/// ```
///
/// A validation/resolution catalog cannot carry a function dispatch capability.
///
/// ```compile_fail,E0609
/// use carina_core::parser::ProviderContext;
/// fn dispatch_capability(catalog: &ProviderContext) {
///     let _runtime = &catalog.function_runtime;
/// }
/// ```
#[derive(Clone)]
pub struct ProviderFunctionCall {
    position: AllowedSecretPosition,
    instance: String,
    function: String,
    args: KnownProviderArguments,
    site: Option<Arc<ProviderFunctionSite>>,
}

/// Authored ownership, without expression text, arguments, or result material.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ProviderFunctionSite {
    resource: ResourceId,
    attribute: crate::parser::AttributeKey,
}
impl ProviderFunctionSite {
    pub(crate) fn new(resource: ResourceId, attribute: crate::parser::AttributeKey) -> Self {
        Self {
            resource,
            attribute,
        }
    }
}
impl std::fmt::Display for ProviderFunctionSite {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}: ", self.resource, self.attribute)
    }
}

impl std::fmt::Debug for ProviderFunctionCall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ProviderFunctionCall(<protected>)")
    }
}

impl ProviderFunctionCall {
    pub(crate) fn same_operation(&self, other: &Self) -> bool {
        self.instance == other.instance
            && self.function == other.function
            && self.args.same_content(&other.args)
    }

    pub(crate) fn identity_label(&self) -> String {
        use sha2::{Digest, Sha256};
        fn component(hasher: &mut Sha256, value: &[u8]) {
            hasher.update((value.len() as u64).to_le_bytes());
            hasher.update(value);
        }
        let mut hasher = Sha256::new();
        component(&mut hasher, b"carina-provider-function-v1");
        component(&mut hasher, self.instance.as_bytes());
        component(&mut hasher, self.function.as_bytes());
        // Identity describes the authored route, without argument or result
        // material. Re-encrypting a value must not change its resource address.
        format!("ProviderFunction({})", hex::encode(&hasher.finalize()[..8]))
    }

    pub(crate) fn hash_into(&self, hasher: &mut impl std::hash::Hasher) {
        use std::hash::Hash;
        self.instance.hash(hasher);
        self.function.hash(hasher);
        for argument in self.args.values() {
            argument.hash_into(hasher);
        }
    }

    fn resolve<P: PlaceholderKind, B: BindingAddress>(
        &self,
        runtime: &ProviderFunctionRuntime,
    ) -> Result<Value<P, B>, crate::resolver::ResolutionError> {
        self.position
            .call_provider(self, runtime)
            .map_err(|error| error.at_provider_function_site(self.site.as_deref()))
            .map(|payload| Value::Deferred(DeferredValue::Secret(payload)))
    }
}

/// A declared call admitted by its authored position after instance routing.
/// Only that position can mint this request; read-only provider handles cannot
/// initiate a function call.
///
/// ```compile_fail,E0451
/// use carina_core::{provider::ProviderFunctionRequest, resource::Value,
///     schema::{FunctionDeclaration, Compiled}};
/// fn forge<'a>(declaration: &'a FunctionDeclaration<Compiled>, args: &'a [Value]) -> ProviderFunctionRequest<'a> {
///     ProviderFunctionRequest { declaration, args }
/// }
/// ```
pub struct ProviderFunctionRequest<'a> {
    declaration: &'a crate::schema::FunctionDeclaration<crate::schema::Compiled>,
    args: &'a [Value],
}
impl ProviderFunctionRequest<'_> {
    pub fn name(&self) -> &str {
        &self.declaration.name
    }
    pub fn arguments(&self) -> &[Value] {
        self.args
    }
}

#[cfg(test)]
impl<'a> ProviderFunctionRequest<'a> {
    pub(crate) fn fixture(
        declaration: &'a crate::schema::FunctionDeclaration<crate::schema::Compiled>,
        args: &'a [Value],
    ) -> Self {
        Self { declaration, args }
    }
}

/// A real provider failure retains its complete, already masked error chain.
#[derive(Clone, Debug)]
pub struct ProviderFunctionFailure {
    error: Arc<HostError>,
    site: Option<Arc<ProviderFunctionSite>>,
}
impl ProviderFunctionFailure {
    pub(crate) fn at_site(mut self, site: &ProviderFunctionSite) -> Self {
        self.site = Some(Arc::new(site.clone()));
        self
    }
}
impl std::fmt::Display for ProviderFunctionFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(site) = &self.site {
            site.fmt(f)?;
        }
        self.error.fmt(f)
    }
}
impl std::error::Error for ProviderFunctionFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        // HostError already presents its masked cause chain. Preserve its
        // source behavior without adding a second rendering of the diagnostic.
        std::error::Error::source(self.error.as_ref())
    }
}
impl PartialEq for ProviderFunctionFailure {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.error, &other.error) && self.site == other.site
    }
}
impl Eq for ProviderFunctionFailure {}
impl From<HostError> for ProviderFunctionFailure {
    fn from(error: HostError) -> Self {
        Self {
            error: Arc::new(error),
            site: None,
        }
    }
}

/// A private capability owned only by the desired preparation below. Catalogs,
/// ordinary resolvers, and read-only configurations cannot obtain it.
struct ProviderFunctionRuntime {
    router: ProviderRouter,
    routes: std::collections::BTreeMap<String, ProviderInstanceKey>,
    cache: Mutex<
        Vec<(
            ProviderFunctionCall,
            SecretPayload<NoPlaceholder, AbsoluteBindingAddress>,
        )>,
    >,
}

impl ProviderFunctionRuntime {
    fn new(configs: &crate::parser::ResolvedProviderConfigs, router: &ProviderRouter) -> Self {
        let routes = configs
            .iter()
            .filter(|config| config.binding().is_none())
            .chain(configs.iter().filter(|config| config.binding().is_some()))
            .map(|config| {
                (
                    config.binding().unwrap_or(config.name()).to_owned(),
                    ProviderInstanceKey::new(config.name(), config.binding().map(str::to_owned)),
                )
            })
            .collect();
        Self {
            router: router.clone(),
            routes,
            cache: Mutex::new(Vec::new()),
        }
    }
}

impl crate::parser::ResolvedProviderConfigs {
    /// Finish every owned desired secret position, including retained loop
    /// templates, before expansion snapshots, normalization and saved hash
    /// verification. Read-only configurations have no such operation.
    /// Nonliteral expressions cannot contain a recipe: public admission and
    /// the authored-position judgement prohibit that shape.
    /// Both evaluated and authored resource views share this call cache.
    ///
    /// ```compile_fail,E0599
    /// use carina_core::{parser::{ReadOnlyProviderConfigs, ExpandedFile},
    ///     provider::ProviderRouter, resource::Resource};
    /// fn read_only(configs: &ReadOnlyProviderConfigs, file: &mut ExpandedFile,
    ///     authored: &mut [Resource], router: &ProviderRouter) {
    ///     configs.resolve_desired_functions(file, authored, router);
    /// }
    /// ```
    pub fn resolve_desired_functions<
        E,
        P: PlaceholderKind,
        T: PlaceholderKind,
        B: BindingAddress,
    >(
        &self,
        file: &mut crate::parser::File<
            E,
            P,
            T,
            crate::parser::ResolvedDeferredForPhase<P, T, B>,
            B,
        >,
        authored: &mut [Resource<ModuleSource, P, B>],
        router: &ProviderRouter,
    ) -> Result<(), crate::resolver::ResolutionError> {
        let runtime = ProviderFunctionRuntime::new(self, router);
        fn resolve<P: PlaceholderKind, B: BindingAddress>(
            value: &mut Value<P, B>,
            site: &ProviderFunctionSite,
            runtime: &ProviderFunctionRuntime,
        ) -> Result<(), crate::resolver::ResolutionError> {
            match value {
                Value::Deferred(DeferredValue::ProviderFunction(call)) => {
                    call.site = Some(Arc::new(ProviderFunctionSite::new(
                        site.resource.clone(),
                        // Preserve parser-admitted key presentation while
                        // refreshing an expanded/module resource's address.
                        call.site.as_ref().map_or_else(
                            || site.attribute.clone(),
                            |authored| authored.attribute.clone(),
                        ),
                    )));
                    *value = call.resolve(runtime)?;
                }
                Value::Concrete(ConcreteValue::Map(values)) => {
                    for value in values.values_mut() {
                        resolve(value, site, runtime)?;
                    }
                }
                Value::Concrete(ConcreteValue::List(values)) => {
                    for value in values {
                        resolve(value, site, runtime)?;
                    }
                }
                Value::Concrete(
                    ConcreteValue::String(_)
                    | ConcreteValue::EnumIdentifier(_)
                    | ConcreteValue::CanonicalEnum(_)
                    | ConcreteValue::Int(_)
                    | ConcreteValue::Float(_)
                    | ConcreteValue::Bool(_)
                    | ConcreteValue::Duration(_)
                    | ConcreteValue::StringList(_),
                )
                | Value::Deferred(
                    DeferredValue::ModuleIf(_)
                    | DeferredValue::ResourceRef { .. }
                    | DeferredValue::BindingRef { .. }
                    | DeferredValue::Coalesce { .. }
                    | DeferredValue::IntegerArithmetic(_)
                    | DeferredValue::Interpolation(_)
                    | DeferredValue::FunctionCall { .. }
                    | DeferredValue::Unavailable { .. }
                    | DeferredValue::ResolvedFunctionCall { .. }
                    | DeferredValue::Access(_)
                    | DeferredValue::Secret(_)
                    | DeferredValue::Unknown(_)
                    | DeferredValue::Placeholder(_),
                )
                | Value::Reference(_)
                | Value::Conversion(_) => {}
            }
            Ok(())
        }
        for resource in file.resources.iter_mut().chain(authored) {
            for (attribute, value) in &mut resource.attributes {
                resolve(
                    value,
                    &ProviderFunctionSite::new(resource.id.clone(), attribute.as_str().into()),
                    &runtime,
                )?;
            }
        }
        for source in &mut file.data_sources {
            for (attribute, value) in &mut source.attributes {
                resolve(
                    value,
                    &ProviderFunctionSite::new(source.id.clone(), attribute.as_str().into()),
                    &runtime,
                )?;
            }
        }
        for template in file.deferred_for_expressions_mut().iter_mut() {
            let id = template.template_resource_id().clone();
            for (attribute, value) in template.template_attributes_mut() {
                resolve(
                    value,
                    &ProviderFunctionSite::new(id.clone(), attribute.as_str().into()),
                    &runtime,
                )?;
            }
        }
        Ok(())
    }
}

impl AllowedSecretPosition {
    pub(crate) fn provider_call(
        &self,
        instance: String,
        function: String,
        args: KnownProviderArguments,
        site: Option<ProviderFunctionSite>,
    ) -> ProviderFunctionCall {
        ProviderFunctionCall {
            position: self.clone(),
            instance,
            function,
            args,
            site: site.map(Arc::new),
        }
    }

    /// The sole result mint. Dispatch returns an opaque envelope; masking is
    /// complete before it reaches this method. It never admits a public value.
    fn call_provider<P: PlaceholderKind, B: BindingAddress>(
        &self,
        call: &ProviderFunctionCall,
        runtime: &ProviderFunctionRuntime,
    ) -> Result<SecretPayload<P, B>, crate::resolver::ResolutionError> {
        let mut cache = runtime.cache.lock().unwrap();
        let payload = if let Some((_, payload)) =
            cache.iter().find(|(cached, _)| cached.same_operation(call))
        {
            payload.clone()
        } else {
            let route = runtime.routes.get(&call.instance).ok_or_else(|| {
                crate::resolver::ResolutionError::Message(format!(
                    "unknown provider instance {}",
                    call.instance
                ))
            })?;
            let declaration = runtime
                .router
                .function_declaration(route, &call.instance, &call.function)
                .map_err(ProviderFunctionFailure::from)?;
            let args = call.args.values().collect::<Vec<_>>();
            declaration
                .check_arguments(&format!("{}.{}", call.instance, call.function), &args)
                .map_err(|message| {
                    ProviderFunctionFailure::from(HostError::invalid_input(message))
                })?;
            let provider = runtime
                .router
                .function_provider(route)
                .map_err(ProviderFunctionFailure::from)?;
            let output = provider
                .call_function(ProviderFunctionRequest {
                    declaration,
                    args: &args,
                })
                .map_err(ProviderFunctionFailure::from)?;
            let payload = self.seal_provider_result(output, declaration, call)?;
            cache.push((call.clone(), payload.clone()));
            payload
        };
        payload.try_map(|value| {
            let concrete = match value {
                Value::Concrete(ConcreteValue::String(value)) => {
                    ConcreteValue::String(value.clone())
                }
                Value::Concrete(ConcreteValue::EnumIdentifier(value)) => {
                    ConcreteValue::EnumIdentifier(value.clone())
                }
                Value::Concrete(ConcreteValue::CanonicalEnum(value)) => {
                    ConcreteValue::CanonicalEnum(value.clone())
                }
                Value::Concrete(ConcreteValue::Int(value)) => ConcreteValue::Int(*value),
                Value::Concrete(ConcreteValue::Float(value)) => ConcreteValue::Float(*value),
                Value::Concrete(ConcreteValue::Bool(value)) => ConcreteValue::Bool(*value),
                Value::Concrete(ConcreteValue::Duration(value)) => ConcreteValue::Duration(*value),
                _ => {
                    return Err(ProviderFunctionFailure::from(HostError::internal(
                        "provider function returned a non-scalar result",
                    ))
                    .into());
                }
            };
            Ok(Value::Concrete(concrete))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recipe(instance: &str) -> ProviderFunctionCall {
        let inventory = crate::parser::parse_syntax_inventory(
            "provider mock {} mock.Resource { value = secret(mock.kms.decrypt('ciphertext')) }",
            std::path::Path::new("provider-call.crn"),
        )
        .unwrap();
        inventory.syntax().secret_uses().allowed_positions()[0].provider_call(
            instance.into(),
            "kms.decrypt".into(),
            Default::default(),
            None,
        )
    }

    fn recipe_with_ciphertext(ciphertext: &str) -> ProviderFunctionCall {
        use crate::parser::retained::ExprKind;
        let inventory = crate::parser::parse_syntax_inventory(
            "provider mock {} mock.Resource { value = secret(mock.kms.decrypt('ciphertext')) }",
            std::path::Path::new("provider-call.crn"),
        )
        .unwrap();
        let mut nodes = inventory
            .syntax()
            .expressions()
            .roots()
            .iter()
            .collect::<Vec<_>>();
        let location = loop {
            let node = nodes.pop().unwrap();
            if matches!(node.authored_kind(), ExprKind::ProviderCall { .. }) {
                break node.location();
            }
            nodes.extend(node.authored_children());
        };
        let args = inventory
            .syntax()
            .provider_argument_syntax(location)
            .unwrap()
            .lower(vec![
                PublicValue::admit(AuthoredValue::Concrete(ConcreteValue::String(
                    ciphertext.into(),
                )))
                .unwrap(),
            ])
            .unwrap();
        inventory.syntax().secret_uses().allowed_positions()[0].provider_call(
            "mock".into(),
            "kms.decrypt".into(),
            args,
            None,
        )
    }

    #[test]
    fn round2_provider_function_identity_label_is_stable() {
        assert_eq!(
            recipe_with_ciphertext("ciphertext").identity_label(),
            "ProviderFunction(9c0127db15f31ee5)"
        );
    }

    #[test]
    fn round4_provider_function_identity_ignores_arguments() {
        let first = recipe_with_ciphertext("C1");
        let second = recipe_with_ciphertext("C2");
        assert_eq!(first.identity_label(), second.identity_label());
        assert!(
            !first.same_operation(&second),
            "execution caching must still distinguish arguments"
        );
    }

    #[test]
    fn round4_provider_function_identity_distinguishes_instance_and_function() {
        let first = recipe_with_ciphertext("C1");
        let mut second = first.clone();
        second.instance = "us".into();
        assert_ne!(first.identity_label(), second.identity_label());
        second.instance = first.instance.clone();
        second.function = "decrypt".into();
        assert_ne!(first.identity_label(), second.identity_label());
    }

    #[test]
    fn round2_provider_failure_keeps_typed_site_and_masked_causes_through_wrappers() {
        use crate::resource::InsideSecret;
        let context = crate::test_utils::provider_text::context(&["ARG_CANARY", "RESULT_CANARY"]);
        let error = crate::provider::ProviderError::internal_caused_by(
            "failure ARG_CANARY",
            std::io::Error::other("underlying RESULT_CANARY"),
        )
        .with_secrets(context.session().redaction_set());
        let site = ProviderFunctionSite::new(
            ResourceId::with_provider_identity("mock", "test.resource", "failing", None),
            "comment".into(),
        );
        let error = crate::resolver::ResolutionError::ProviderFunction(
            ProviderFunctionFailure::from(error),
        )
        .at_provider_function_site(Some(&site))
        .with_context("EXPRESSION_CANARY")
        .inside_secret();
        let parsed = crate::parser::ParseError::from_resolution(error, 1);
        let error = crate::resolver::ResolutionError::from(parsed);
        let text = crate::executor::render_error_chain(&error);
        assert!(
            text.starts_with("mock.test.resource.failing.comment: "),
            "{text}"
        );
        assert_eq!(text.matches("failure (secret)").count(), 1, "{text}");
        assert_eq!(text.matches("underlying (secret)").count(), 1, "{text}");
        assert!(!text.contains("CANARY"), "{text}");
    }

    #[test]
    fn provider_call_payload_never_enters_ordinary_resolution() {
        let call = recipe("mock");
        let context = crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let original: AuthoredValue =
            Value::Deferred(DeferredValue::ProviderFunction(call.clone()));
        let value = crate::resolver::project_deferred_ref_value_status(
            &original,
            &crate::binding_index::ResolvedBindings::default(),
            &context,
        )
        .unwrap();
        assert!(matches!(
            value,
            crate::resolver::ValueResolution::Unknown(Value::Deferred(
                DeferredValue::ProviderFunction(_)
            ))
        ));
        assert!(PublicValue::admit(original).is_err());
        assert!(!call.same_operation(&recipe("other")));
        assert_ne!(call.identity_label(), recipe("other").identity_label());
        assert!(crate::builtins::Builtin::from_name("mock.kms.decrypt").is_none());
    }

    #[test]
    fn round3_general_resolver_cannot_dispatch_a_provider_recipe() {
        let loaded = crate::parser::LoadedProviderContext::empty_for_test();
        // An initialized desired capability must never become authority for
        // ordinary reference/projection resolution, even in the same command.
        let _desired_runtime = ProviderFunctionRuntime {
            router: ProviderRouter::new(),
            routes: Default::default(),
            cache: Mutex::new(Vec::new()),
        };
        let value: AuthoredValue = Value::Deferred(DeferredValue::ProviderFunction(recipe("mock")));
        let resolved =
            crate::validation::deferred_types::with_session_for_test(&loaded, |session| {
                crate::resolver::resolve_required_ref_value(
                    &value,
                    &crate::binding_index::ResolvedBindings::default(),
                    session,
                )
            })
            .expect("ordinary resolution cannot initiate a provider operation");
        assert!(matches!(
            resolved,
            Value::Deferred(DeferredValue::ProviderFunction(_))
        ));
    }

    #[test]
    fn provider_calls_have_no_value_and_mapping_cannot_read_one() {
        let value: AuthoredValue = Value::Deferred(DeferredValue::ProviderFunction(recipe("mock")));
        let mapped: Value<NoPlaceholder, RelativeBindingName> = value
            .try_map_placeholder(&mut |_| -> Result<
                Value<NoPlaceholder, RelativeBindingName>,
                crate::resolver::ResolutionError,
            > {
                panic!("a provider recipe has no ordinary substitution slot")
            })
            .unwrap();
        assert!(matches!(
            mapped,
            Value::Deferred(DeferredValue::ProviderFunction(_))
        ));
        assert!(crate::value::contains_secret(&mapped));
        assert!(serde_json::to_string(&mapped).is_err());
    }
}
