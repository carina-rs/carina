//! Function declarations are admitted with their provider's schema witness.
use super::*;

/// Compiled parameters can only be produced by schema admission.
///
/// ```compile_fail,E0451
/// use carina_core::schema::{Compiled, FunctionParameter, PatternAttributeType};
/// fn forge(attr_type: PatternAttributeType<Compiled>) -> FunctionParameter<Compiled> {
///     FunctionParameter { name: "ciphertext".into(), attr_type, optional: false }
/// }
/// ```
#[derive(Debug, Clone)]
pub struct FunctionParameter<R: PatternForm = Draft> {
    pub(crate) name: String,
    pub(crate) attr_type: PatternAttributeType<R>,
    pub(crate) optional: bool,
}

/// Exhaustive read-only parameter view for schema transport.
#[derive(Debug, Clone, Copy)]
pub struct FunctionParameterParts<'a, R: PatternForm = Draft> {
    pub name: &'a str,
    pub attr_type: &'a PatternAttributeType<R>,
    pub optional: bool,
}

impl FunctionParameter {
    pub fn required(name: impl Into<String>, attr_type: AttributeType) -> Self {
        Self {
            name: name.into(),
            attr_type,
            optional: false,
        }
    }
    pub fn optional(name: impl Into<String>, attr_type: AttributeType) -> Self {
        Self {
            name: name.into(),
            attr_type,
            optional: true,
        }
    }
}

impl<R: PatternForm> FunctionParameter<R> {
    pub fn parts(&self) -> FunctionParameterParts<'_, R> {
        FunctionParameterParts {
            name: &self.name,
            attr_type: &self.attr_type,
            optional: self.optional,
        }
    }
    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn attribute_type(&self) -> &PatternAttributeType<R> {
        &self.attr_type
    }
    pub fn is_optional(&self) -> bool {
        self.optional
    }
}

/// All provider functions return secrets. There is no public-return constructor.
/// Compiled declarations can only be produced by schema admission.
///
/// ```compile_fail,E0451
/// use carina_core::schema::{Compiled, FunctionDeclaration, PatternAttributeType};
/// fn forge(returns: PatternAttributeType<Compiled>) -> FunctionDeclaration<Compiled> {
///     FunctionDeclaration { name: "kms.decrypt".into(), params: vec![], returns }
/// }
/// ```
#[derive(Debug, Clone)]
pub struct FunctionDeclaration<R: PatternForm = Draft> {
    pub(crate) name: String,
    pub(crate) params: Vec<FunctionParameter<R>>,
    pub(crate) returns: PatternAttributeType<R>,
}

/// Exhaustive read-only declaration view for schema transport.
#[derive(Debug, Clone, Copy)]
pub struct FunctionDeclarationParts<'a, R: PatternForm = Draft> {
    pub name: &'a str,
    pub params: &'a [FunctionParameter<R>],
    pub returns: &'a PatternAttributeType<R>,
}

impl FunctionDeclaration {
    /// Start a draft declaration whose result is always secret.
    pub fn new(name: impl Into<String>, returns: AttributeType) -> Self {
        Self {
            name: name.into(),
            params: Vec::new(),
            returns,
        }
    }
    pub fn parameter(mut self, parameter: FunctionParameter) -> Self {
        self.params.push(parameter);
        self
    }
}

impl<R: PatternForm> FunctionDeclaration<R> {
    pub fn parts(&self) -> FunctionDeclarationParts<'_, R> {
        FunctionDeclarationParts {
            name: &self.name,
            params: &self.params,
            returns: &self.returns,
        }
    }
    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn params(&self) -> &[FunctionParameter<R>] {
        &self.params
    }
    pub fn returns(&self) -> &PatternAttributeType<R> {
        &self.returns
    }
}

/// Function and resource declarations share a provider's namespace. A known
/// function must never be diagnosed as an unknown resource by schema clients.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderNameKind {
    Resource,
    Function,
    Unknown,
}

impl FunctionDeclaration<Compiled> {
    pub(crate) fn check_result(&self, value: &Value) -> Result<(), String> {
        RootlessType::from_validated_config_type(self.returns.clone())
            .validate(value)
            .map_err(|_| {
                "provider function returned a value outside its declared return type".into()
            })
    }
    pub fn check_arity(&self, name: &str, count: usize) -> Result<(), String> {
        let required = self
            .params
            .iter()
            .take_while(|parameter| !parameter.optional)
            .count();
        let maximum = self.params.len();
        if (required..=maximum).contains(&count) {
            return Ok(());
        }
        let range = if required == maximum {
            required.to_string()
        } else {
            format!("{required} to {maximum}")
        };
        Err(format!("{name}() expects {range} arguments, got {count}"))
    }

    /// Shared by native and guest dispatch. Validation errors describe types,
    /// never the argument value or a callback's value-bearing diagnostic.
    pub fn check_arguments(&self, name: &str, args: &[Value]) -> Result<(), String> {
        self.check_arity(name, args.len())?;
        for (parameter, value) in self.params.iter().zip(args) {
            if RootlessType::from_validated_config_type(parameter.attr_type.clone())
                .validate(value)
                .is_err()
            {
                return Err(format!(
                    "{name}(): argument {} expects {}, got {}",
                    parameter.name,
                    parameter.attr_type.type_name(),
                    crate::builtins::value_type_name(value)
                ));
            }
        }
        Ok(())
    }
}

impl SchemaRegistry {
    pub fn provider_name_kind(&self, provider: &str, name: &str) -> ProviderNameKind {
        if self.get(provider, name, SchemaKind::Resource).is_some()
            || self.get(provider, name, SchemaKind::DataSource).is_some()
        {
            ProviderNameKind::Resource
        } else if self
            .functions(provider)
            .is_some_and(|functions| functions.iter().any(|function| function.name == name))
        {
            ProviderNameKind::Function
        } else {
            ProviderNameKind::Unknown
        }
    }

    pub(crate) fn judge_function_name(
        &self,
        provider: &str,
        instance: &str,
        name: &str,
    ) -> Result<Option<&FunctionDeclaration<Compiled>>, String> {
        let Some(functions) = self.functions(provider) else {
            return Ok(None);
        };
        if self.provider_name_kind(provider, name) == ProviderNameKind::Resource {
            return Err(format!(
                "{instance}.{name} is a resource type, not a function; write it as {instance}.{name} {{ ... }}"
            ));
        }
        if let Some(function) = functions.iter().find(|function| function.name == name) {
            return Ok(Some(function));
        }
        let names = functions
            .iter()
            .map(|function| function.name.as_str())
            .collect::<Vec<_>>();
        let suggestion = suggest_similar_name(name, &names, &[])
            .map(|name| format!(" (did you mean {name}?)"))
            .unwrap_or_default();
        Err(format!(
            "provider {instance} declares no function {name}{suggestion}"
        ))
    }
}

pub(super) fn admit_functions(
    functions: Vec<FunctionDeclaration>,
    resources: &[ValidatedResourceSchema],
) -> Result<Vec<FunctionDeclaration<Compiled>>, ProviderSchemaValidationError> {
    let invalid = |message| ProviderSchemaValidationError::FunctionDeclaration { message };
    let mut names = std::collections::BTreeSet::new();
    functions
        .into_iter()
        .map(|function| {
            let FunctionDeclaration {
                name,
                params,
                returns,
            } = function;
            let segments = name.split('.').collect::<Vec<_>>();
            if !(1..=2).contains(&segments.len())
                || !segments.iter().all(|part| function_word(part))
            {
                return Err(invalid(format!("invalid provider function name {name}")));
            }
            if !names.insert(name.clone()) {
                return Err(invalid(format!("duplicate provider function {name}")));
            }
            if resources
                .iter()
                .any(|resource| resource.as_schema().resource_type() == name)
            {
                return Err(invalid(format!(
                    "provider function {name} conflicts with a resource type"
                )));
            }
            let mut parameter_names = std::collections::BTreeSet::new();
            let mut optional_seen = false;
            let mut types = BTreeMap::new();
            for (index, parameter) in params.iter().enumerate() {
                if !function_word(&parameter.name) {
                    return Err(invalid(format!(
                        "invalid parameter name {:?} in function {name}",
                        parameter.name
                    )));
                }
                if !parameter_names.insert(parameter.name.clone()) {
                    return Err(invalid(format!(
                        "duplicate parameter {} in function {name}",
                        parameter.name
                    )));
                }
                if optional_seen && !parameter.optional {
                    return Err(invalid(format!(
                        "optional parameters must be trailing in function {name}"
                    )));
                }
                optional_seen |= parameter.optional;
                types.insert(format!("param_{index}"), parameter.attr_type.clone());
            }
            // Reuse the schema graph compiler; the synthetic return key cannot
            // collide with the admitted parameter spelling.
            types.insert("$return".into(), returns);
            let types = ValidatedConfigSchema::validate(types)
                .map_err(|error| invalid(format!("function {name}: {error}")))?;
            let returns = types.parts()["$return"].attr_type.clone();
            if !scalar_return(&returns, &mut ShapeWalkBudget::new(256)) {
                return Err(invalid(format!(
                    "function {name} must declare a scalar secret return type"
                )));
            }
            let params = params
                .into_iter()
                .enumerate()
                .map(|(index, parameter)| FunctionParameter {
                    attr_type: types.parts()[&format!("param_{index}")].attr_type.clone(),
                    name: parameter.name,
                    optional: parameter.optional,
                })
                .collect();
            Ok(FunctionDeclaration {
                name,
                params,
                returns,
            })
        })
        .collect()
}

fn function_word(word: &str) -> bool {
    word.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && word
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
        && word.split('_').all(|part| !part.is_empty())
}

fn scalar_return(ty: &CompiledAttributeType, budget: &mut ShapeWalkBudget) -> bool {
    if !budget.take() {
        return false;
    }
    match ty.raw_shape() {
        RawShape::String { .. }
        | RawShape::Int { .. }
        | RawShape::Float { .. }
        | RawShape::Bool
        | RawShape::Duration
        | RawShape::Reference { .. } => true,
        RawShape::Enum { base, .. } => scalar_return(base, budget),
        RawShape::Union(members) => {
            !members.is_empty() && members.iter().all(|member| scalar_return(member, budget))
        }
        RawShape::List { .. }
        | RawShape::Map { .. }
        | RawShape::Struct { .. }
        | RawShape::Ref(_)
        | RawShape::UnloadedSchemaType(_) => false,
    }
}
