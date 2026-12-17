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
#[derive(Clone)]
pub struct ProviderFunctionCall {
    position: AllowedSecretPosition,
    instance: String,
    function: String,
    args: KnownProviderArguments,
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
        use std::hash::Hasher;
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.hash_into(&mut hasher);
        format!("ProviderFunction({:016x})", hasher.finish())
    }

    pub(crate) fn hash_into(&self, hasher: &mut impl std::hash::Hasher) {
        use std::hash::Hash;
        self.instance.hash(hasher);
        self.function.hash(hasher);
        for argument in self.args.values() {
            argument.hash_into(hasher);
        }
    }

    pub(crate) fn resolve<P: PlaceholderKind, B: BindingAddress>(
        &self,
        context: &crate::parser::ProviderContext,
    ) -> Result<Value<P, B>, crate::resolver::ResolutionError> {
        let runtime = context.function_runtime.0.lock().unwrap().clone();
        match runtime {
            Some(runtime) => self
                .position
                .call_provider(self, &runtime)
                .map(|payload| Value::Deferred(DeferredValue::Secret(payload))),
            None => Ok(Value::Deferred(DeferredValue::ProviderFunction(
                self.clone(),
            ))),
        }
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

/// A real provider failure retains its complete, already masked error chain.
#[derive(Clone, Debug, thiserror::Error)]
#[error(transparent)]
pub struct ProviderFunctionFailure(Arc<HostError>);
impl PartialEq for ProviderFunctionFailure {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
impl Eq for ProviderFunctionFailure {}
impl From<HostError> for ProviderFunctionFailure {
    fn from(error: HostError) -> Self {
        Self(Arc::new(error))
    }
}

/// Command-scoped slot. Its private contents can only be installed by desired
/// configuration after provider initialization; an empty slot grants no calls.
/// ```compile_fail,E0599
/// use carina_core::{parser::{ReadOnlyProviderConfigs, ProviderContext}, provider::ProviderRouter};
/// fn read_only(configs: &ReadOnlyProviderConfigs, context: &ProviderContext, router: &ProviderRouter) {
///     configs.enable_provider_functions(context, router);
/// }
/// ```
#[derive(Clone, Default)]
pub struct ProviderFunctionContext(Arc<Mutex<Option<Arc<ProviderFunctionRuntime>>>>);

/// Only desired configuration can install this initialized call capability.
pub(crate) struct ProviderFunctionRuntime {
    router: ProviderRouter,
    routes: std::collections::BTreeMap<String, ProviderInstanceKey>,
    cache: Mutex<
        Vec<(
            ProviderFunctionCall,
            SecretPayload<NoPlaceholder, AbsoluteBindingAddress>,
        )>,
    >,
}

impl crate::parser::ResolvedProviderConfigs {
    /// Finish literal desired secret positions before normalization and saved
    /// hash verification. Read-only configurations have no such operation.
    /// Nonliteral expressions cannot contain a recipe: public admission and
    /// the authored-position judgement prohibit that shape.
    pub fn resolve_desired_functions<'a, P: PlaceholderKind + 'a, B: BindingAddress + 'a>(
        &self,
        values: impl IntoIterator<Item = &'a mut Value<P, B>>,
        context: &crate::parser::ProviderContext,
    ) -> Result<(), crate::resolver::ResolutionError> {
        fn resolve<P: PlaceholderKind, B: BindingAddress>(
            value: &mut Value<P, B>,
            context: &crate::parser::ProviderContext,
        ) -> Result<(), crate::resolver::ResolutionError> {
            match value {
                Value::Deferred(DeferredValue::ProviderFunction(call)) => {
                    if context.function_runtime.0.lock().unwrap().is_none() {
                        return Err(crate::resolver::ResolutionError::Message(
                            "desired provider functions require initialized instances".into(),
                        ));
                    }
                    *value = call.resolve(context)?;
                }
                Value::Concrete(ConcreteValue::Map(values)) => {
                    for value in values.values_mut() {
                        resolve(value, context)?;
                    }
                }
                Value::Concrete(ConcreteValue::List(values)) => {
                    for value in values {
                        resolve(value, context)?;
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
        for value in values {
            resolve(value, context)?;
        }
        Ok(())
    }

    pub fn enable_provider_functions(
        &self,
        context: &crate::parser::ProviderContext,
        router: &ProviderRouter,
    ) {
        let routes = self
            .iter()
            .filter(|config| config.binding().is_none())
            .chain(self.iter().filter(|config| config.binding().is_some()))
            .map(|config| {
                (
                    config.binding().unwrap_or(config.name()).to_owned(),
                    ProviderInstanceKey::new(config.name(), config.binding().map(str::to_owned)),
                )
            })
            .collect();
        *context.function_runtime.0.lock().unwrap() = Some(Arc::new(ProviderFunctionRuntime {
            router: router.clone(),
            routes,
            cache: Mutex::new(Vec::new()),
        }));
    }
}

impl AllowedSecretPosition {
    pub(crate) fn provider_call(
        &self,
        instance: String,
        function: String,
        args: KnownProviderArguments,
    ) -> ProviderFunctionCall {
        ProviderFunctionCall {
            position: self.clone(),
            instance,
            function,
            args,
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
            let payload = self.seal_provider_result(output)?;
            payload.value().try_inspect(|value| {
                declaration.check_result(value).map_err(|message| {
                    crate::resolver::ResolutionError::ProviderFunction(
                        ProviderFunctionFailure::from(HostError::invalid_input(message)),
                    )
                })
            })?;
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
        )
    }

    #[test]
    fn provider_call_payload_never_enters_ordinary_resolution() {
        let call = recipe("mock");
        let context = crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let value: AuthoredValue = call.resolve(&context).unwrap();
        assert!(matches!(
            value,
            Value::Deferred(DeferredValue::ProviderFunction(_))
        ));
        assert!(PublicValue::admit(value).is_err());
        assert!(!call.same_operation(&recipe("other")));
        assert_ne!(call.identity_label(), recipe("other").identity_label());
        assert!(crate::builtins::Builtin::from_name("mock.kms.decrypt").is_none());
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
