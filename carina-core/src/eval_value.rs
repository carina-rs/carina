//! Evaluator-internal values.
//!
//! `Value` is the public, user-facing type that flows through `ParsedFile`,
//! `Resource.attributes`, plan display, state serialization, and the LSP.
//! Every variant of `Value` is something a `.crn` author can directly
//! observe in their configuration.
//!
//! `EvalValue` is the strictly internal type used while the evaluator is
//! reducing expressions. In addition to `Closure` for partial application it
//! carries parser-only structural handles so they can never masquerade as
//! user values. Closures are produced when a
//! function receives fewer arguments than its arity, and are consumed by the
//! next pipe / call that finishes the application.
//!
//! The split is enforced by the type system: a `Closure` cannot appear
//! anywhere a `Value` is expected. The boundary is `EvalValue::into_value`,
//! which returns a typed error if a closure or bare structural handle tried to
//! escape the evaluator. Consumers that match on `Value` therefore never need
//! either arm — the variants do not exist for them.
//!
//! See #2230 for the design discussion.

use crate::parser::ParseErrorLeaf;
use crate::parser::{PendingValueSlot, ResourceTypePath};
use crate::resource::{
    AbsoluteBindingAddress, BindingAddress, DiagnosticSourceSpan, LoopSlot, NoPlaceholder,
    ParserPlaceholder, PathSegment, RelativeBindingName, Subscript, Value as GenericValue,
};
use crate::resource::{PublicValue, SecretInPublicPosition};
use indexmap::IndexMap;

type Value<B = RelativeBindingName> = GenericValue<ParserPlaceholder, B>;

/// Evidence that a named structural handle is a loop group. Only a `For`
/// handle can construct this view; collection shapes are not addressing authority.
pub(crate) struct LoopGroupRef<'a, B: BindingAddress> {
    binding: &'a B,
    pattern: &'a crate::parser::ForBinding,
}

impl<'a, B: BindingAddress> LoopGroupRef<'a, B> {
    pub(crate) fn binding(&self) -> &'a B {
        self.binding
    }

    fn new(handle: &'a UnexpandedStructuralHandle<B>) -> Option<Self> {
        let UnexpandedStructuralHandleKind::For(pattern) = handle.kind() else {
            return None;
        };
        Some(Self {
            binding: handle.canonical_binding(),
            pattern,
        })
    }
}

/// A direct `for` declaration carries its addressing pattern structurally.
/// It cannot be a resource, module, parameter or alias handle.
#[derive(Debug, Clone)]
pub(crate) struct ForExprHeader {
    binding: RelativeBindingName,
    pattern: crate::parser::ForBinding,
}
impl ForExprHeader {
    pub(crate) fn new(binding: &str, pattern: crate::parser::ForBinding) -> Self {
        Self {
            binding: RelativeBindingName::new(binding),
            pattern,
        }
    }
    pub(crate) fn loop_group(&self) -> LoopGroupRef<'_, RelativeBindingName> {
        LoopGroupRef {
            binding: &self.binding,
            pattern: &self.pattern,
        }
    }
    pub(crate) fn into_handle(self) -> UnexpandedStructuralHandle {
        UnexpandedStructuralHandle {
            reference: UnexpandedStructuralReference::Addressable(self.binding),
            kind: UnexpandedStructuralHandleKind::For(self.pattern),
            resource_type: None,
        }
    }
}

pub(crate) struct SelectedLoopChild<B: BindingAddress> {
    lookup: crate::resource::binding_address::BindingLookup<B>,
    subscript: Subscript,
}

impl<B: BindingAddress> SelectedLoopChild<B> {
    pub(crate) fn into_lookup(self) -> crate::resource::binding_address::BindingLookup<B> {
        self.lookup
    }

    pub(crate) fn binding(&self) -> &B {
        self.lookup.binding()
    }

    pub(crate) fn step(&self) -> PathSegment {
        PathSegment::Subscript {
            index: self.subscript.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InvalidLoopDot {
    field: String,
    target: InvalidLoopDotTarget,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum InvalidLoopDotTarget {
    Indexed,
    Keyed,
}

impl InvalidLoopDot {
    pub(crate) fn step(&self) -> PathSegment {
        PathSegment::Field {
            name: self.field.clone(),
        }
    }

    pub(crate) fn error(&self, member_type: &str) -> crate::static_type::InferenceError {
        crate::static_type::InferenceError::InvalidAccess {
            base_type: match self.target {
                InvalidLoopDotTarget::Indexed => format!("list({member_type})"),
                InvalidLoopDotTarget::Keyed => "keyed loop group".to_owned(),
            },
            step: self.step(),
        }
    }

    pub(crate) fn preserve<B: BindingAddress>(&self, binding: &B, line: usize) -> Value<B> {
        crate::resource::parser_rejected_loop_dot_access(binding.clone(), self, line)
    }
}

/// The sole dot-selection rule for named loop groups. A successful field is
/// exactly a String subscript; a rejected field is terminal, never an attribute.
pub(crate) fn select_dot<B: BindingAddress>(
    group: LoopGroupRef<'_, B>,
    field: &str,
) -> Result<SelectedLoopChild<B>, InvalidLoopDot> {
    use crate::parser::ForBinding;
    let target = match group.pattern {
        ForBinding::Indexed(_, _) => InvalidLoopDotTarget::Indexed,
        ForBinding::Simple(_) | ForBinding::Map(_, _) => {
            let mut bytes = field.bytes();
            if bytes.next().is_some_and(|byte| byte.is_ascii_alphabetic())
                && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            {
                let subscript = Subscript::Str { key: field.into() };
                return Ok(SelectedLoopChild {
                    lookup: crate::resource::binding_address::BindingLookup::new(group.binding())
                        .select(&subscript),
                    subscript,
                });
            }
            InvalidLoopDotTarget::Keyed
        }
    };
    Err(InvalidLoopDot {
        field: field.to_owned(),
        target,
    })
}

/// Parser-only representation of a structural binding used as an operand.
///
/// A structural handle is deliberately not part of [`Value`]. It can be
/// consumed only by syntax whose contract explicitly accepts a handle (for
/// example `directives.depends_on` or a function/module argument boundary).
/// The argument shape stays typed independently of its annotation; every
/// ordinary value boundary rejects a bare handle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UnexpandedStructuralHandle<B: BindingAddress = RelativeBindingName> {
    reference: UnexpandedStructuralReference<B>,
    kind: UnexpandedStructuralHandleKind,
    resource_type: Option<ResourceTypePath>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnexpandedStructuralHandleKind {
    Resource(ResourceTypePath),
    For(crate::parser::ForBinding),
    If,
    Use,
    Module,
    Wait,
    UpstreamState,
    Provider,
    ModuleParameter,
    FunctionParameter,
}

impl UnexpandedStructuralHandleKind {
    /// Whether this structural kind denotes an ordering target that the
    /// dependency graph can actually honor.
    pub(crate) fn is_dependency_target(&self) -> bool {
        matches!(
            self,
            Self::Resource(_) | Self::If | Self::Module | Self::ModuleParameter
        )
    }

    pub(crate) fn description(&self) -> &'static str {
        match self {
            Self::Resource(_) => "a resource",
            Self::For(_) => "a for binding",
            Self::If => "an if binding",
            Self::Use => "a module import",
            Self::Module => "a module call",
            Self::Wait => "a wait binding",
            Self::UpstreamState => "an upstream state",
            Self::Provider => "a provider instance",
            Self::ModuleParameter | Self::FunctionParameter => "a resource handle",
        }
    }

    fn rewrite(&self, binding: &str) -> String {
        match self {
            Self::Module => format!("reference one of its outputs, e.g. '{binding}.<output>'"),
            Self::Use => {
                "instantiate the module, then reference an output from the module call".to_string()
            }
            Self::For(crate::parser::ForBinding::Indexed(_, _)) => {
                format!("reference an instance attribute, e.g. '{binding}[0].<attribute>'")
            }
            Self::For(
                crate::parser::ForBinding::Simple(_) | crate::parser::ForBinding::Map(_, _),
            ) => {
                format!("reference an instance attribute, e.g. '{binding}['key'].<attribute>'")
            }
            Self::Provider => {
                "use it only in 'directives.provider' where a provider handle is expected"
                    .to_string()
            }
            Self::Resource(_)
            | Self::If
            | Self::Wait
            | Self::UpstreamState
            | Self::ModuleParameter
            | Self::FunctionParameter => {
                format!("reference one of its attributes, e.g. '{binding}.<attribute>'")
            }
        }
    }
}

/// Parser-only shape metadata retained while a provisionally typed directory
/// reference flows through a computed expression. The fixed-point pass either
/// resolves it to ordinary value data or rejects it once the referenced name
/// is known to be a structural handle.
#[derive(Debug, Clone)]
pub(crate) enum UnexpandedStructuralHandleMetadata<B: BindingAddress = RelativeBindingName> {
    Handle {
        access_base: Option<Value<B>>,
    },
    List(Vec<Option<UnexpandedStructuralHandleMetadata<B>>>),
    Map(IndexMap<String, UnexpandedStructuralHandleMetadata<B>>),
    /// Provisional handles consumed by a computed scalar expression. This
    /// preserves every operand for the directory fixed point without making
    /// the scalar result itself look like a handle alias.
    ExpressionOperands(Vec<UnexpandedStructuralHandleMetadata<B>>),
}

impl<B: BindingAddress> crate::resource::SameContent for UnexpandedStructuralHandleMetadata<B> {
    fn same_content(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Handle {
                    access_base: left_access_base,
                },
                Self::Handle {
                    access_base: right_access_base,
                },
            ) => crate::resource::SameContent::same_content(left_access_base, right_access_base),
            (Self::List(left_0), Self::List(right_0)) => {
                crate::resource::SameContent::same_content(left_0, right_0)
            }
            (Self::Map(left_0), Self::Map(right_0)) => {
                crate::resource::SameContent::same_content(left_0, right_0)
            }
            (Self::ExpressionOperands(left_0), Self::ExpressionOperands(right_0)) => {
                crate::resource::SameContent::same_content(left_0, right_0)
            }
            (
                Self::Handle {
                    access_base: _left_access_base,
                },
                Self::List(_right_0),
            ) => false,
            (
                Self::Handle {
                    access_base: _left_access_base,
                },
                Self::Map(_right_0),
            ) => false,
            (
                Self::Handle {
                    access_base: _left_access_base,
                },
                Self::ExpressionOperands(_right_0),
            ) => false,
            (
                Self::List(_left_0),
                Self::Handle {
                    access_base: _right_access_base,
                },
            ) => false,
            (Self::List(_left_0), Self::Map(_right_0)) => false,
            (Self::List(_left_0), Self::ExpressionOperands(_right_0)) => false,
            (
                Self::Map(_left_0),
                Self::Handle {
                    access_base: _right_access_base,
                },
            ) => false,
            (Self::Map(_left_0), Self::List(_right_0)) => false,
            (Self::Map(_left_0), Self::ExpressionOperands(_right_0)) => false,
            (
                Self::ExpressionOperands(_left_0),
                Self::Handle {
                    access_base: _right_access_base,
                },
            ) => false,
            (Self::ExpressionOperands(_left_0), Self::List(_right_0)) => false,
            (Self::ExpressionOperands(_left_0), Self::Map(_right_0)) => false,
        }
    }
}

impl<B: BindingAddress> UnexpandedStructuralHandleMetadata<B> {
    pub(crate) fn is_handle(&self) -> bool {
        matches!(self, Self::Handle { .. })
    }

    pub(crate) fn access_base(&self) -> Option<&Value<B>> {
        match self {
            Self::Handle { access_base } => access_base.as_ref(),
            Self::List(_) | Self::Map(_) | Self::ExpressionOperands(_) => None,
        }
    }

    pub(crate) fn from_expression_operands(
        operands: impl IntoIterator<Item = Option<Self>>,
    ) -> Option<Self> {
        let mut collected = Vec::new();
        for operand in operands.into_iter().flatten() {
            match operand {
                Self::ExpressionOperands(nested) => collected.extend(nested),
                other => collected.push(other),
            }
        }
        (!collected.is_empty()).then_some(Self::ExpressionOperands(collected))
    }

    pub(crate) fn select(&self, step: &PathSegment) -> Option<Self> {
        match (self, step) {
            (
                Self::List(items),
                PathSegment::Subscript {
                    index: Subscript::Int { index },
                },
            ) => usize::try_from(*index)
                .ok()
                .and_then(|index| items.get(index))
                .cloned()
                .flatten(),
            (Self::Map(entries), PathSegment::Field { name }) => entries.get(name).cloned(),
            (
                Self::Map(entries),
                PathSegment::Subscript {
                    index: Subscript::Str { key },
                },
            ) => entries.get(key.expose_plaintext()).cloned(),
            (Self::Handle { .. }, _)
            | (Self::List(_), _)
            | (Self::Map(_), _)
            | (Self::ExpressionOperands(_), _) => None,
        }
    }

    pub(crate) fn try_visit_values<E>(
        &self,
        visit: &mut impl FnMut(&Value<B>) -> Result<(), E>,
    ) -> Result<(), E> {
        match self {
            Self::Handle { access_base } => {
                if let Some(value) = access_base {
                    visit(value)?;
                }
            }
            Self::List(items) => {
                for item in items.iter().flatten() {
                    item.try_visit_values(visit)?;
                }
            }
            Self::Map(entries) => {
                for item in entries.values() {
                    item.try_visit_values(visit)?;
                }
            }
            Self::ExpressionOperands(operands) => {
                for operand in operands {
                    operand.try_visit_values(visit)?;
                }
            }
        }
        Ok(())
    }
}

impl UnexpandedStructuralHandleMetadata<RelativeBindingName> {
    pub(crate) fn resolve_bindings(
        self,
        resolve: &mut impl FnMut(RelativeBindingName) -> AbsoluteBindingAddress,
    ) -> UnexpandedStructuralHandleMetadata<AbsoluteBindingAddress> {
        match self {
            Self::Handle { access_base } => UnexpandedStructuralHandleMetadata::Handle {
                access_base: access_base.map(|value| value.resolve_bindings(resolve)),
            },
            Self::List(items) => UnexpandedStructuralHandleMetadata::List(
                items
                    .into_iter()
                    .map(|item| item.map(|metadata| metadata.resolve_bindings(resolve)))
                    .collect(),
            ),
            Self::Map(entries) => UnexpandedStructuralHandleMetadata::Map(
                entries
                    .into_iter()
                    .map(|(name, metadata)| (name, metadata.resolve_bindings(resolve)))
                    .collect(),
            ),
            Self::ExpressionOperands(operands) => {
                UnexpandedStructuralHandleMetadata::ExpressionOperands(
                    operands
                        .into_iter()
                        .map(|metadata| metadata.resolve_bindings(resolve))
                        .collect(),
                )
            }
        }
    }
}

impl UnexpandedStructuralHandleMetadata<AbsoluteBindingAddress> {
    pub(crate) fn map_absolute_bindings(
        &mut self,
        map: &mut impl FnMut(&AbsoluteBindingAddress) -> AbsoluteBindingAddress,
    ) {
        match self {
            Self::Handle { access_base } => {
                if let Some(access_base) = access_base {
                    access_base.map_absolute_bindings(map);
                }
            }
            Self::List(items) => {
                for item in items.iter_mut().flatten() {
                    item.map_absolute_bindings(map);
                }
            }
            Self::Map(entries) => {
                for metadata in entries.values_mut() {
                    metadata.map_absolute_bindings(map);
                }
            }
            Self::ExpressionOperands(operands) => {
                for metadata in operands {
                    metadata.map_absolute_bindings(map);
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum UnexpandedStructuralReference<B: BindingAddress> {
    Addressable(B),
    ModuleAttribute {
        call: B,
        attribute: String,
        binding: B,
    },
    Alias {
        name: String,
        target: B,
        root: B,
    },
}

impl<B: BindingAddress> UnexpandedStructuralHandle<B> {
    pub(crate) fn with_alias(mut self, alias: impl Into<String>) -> Self {
        let target = self.canonical_binding().clone();
        let root = self.root_binding().clone();
        self.reference = UnexpandedStructuralReference::Alias {
            name: alias.into(),
            target,
            root,
        };
        self
    }

    pub(crate) fn addressable_binding(&self) -> Option<&str> {
        match &self.reference {
            UnexpandedStructuralReference::Addressable(binding) => Some(binding.as_str()),
            UnexpandedStructuralReference::Alias { .. }
            | UnexpandedStructuralReference::ModuleAttribute { .. } => None,
        }
    }

    pub(crate) fn alias_name(&self) -> Option<&str> {
        match &self.reference {
            UnexpandedStructuralReference::Alias { name, .. } => Some(name),
            UnexpandedStructuralReference::Addressable(_)
            | UnexpandedStructuralReference::ModuleAttribute { .. } => None,
        }
    }

    pub(crate) fn canonical_binding_name(&self) -> &str {
        match &self.reference {
            UnexpandedStructuralReference::Addressable(binding)
            | UnexpandedStructuralReference::ModuleAttribute { binding, .. } => binding.as_str(),
            UnexpandedStructuralReference::Alias { target, .. } => target.as_str(),
        }
    }

    pub(crate) fn canonical_binding(&self) -> &B {
        match &self.reference {
            UnexpandedStructuralReference::Addressable(binding)
            | UnexpandedStructuralReference::ModuleAttribute { binding, .. } => binding,
            UnexpandedStructuralReference::Alias { target, .. } => target,
        }
    }

    pub(crate) fn resource_handle(&self) -> Option<UnexpandedResourceHandle<B>> {
        Some(UnexpandedResourceHandle {
            structural: self.clone(),
            resource_type: self.resource_type.clone()?,
        })
    }

    pub(crate) fn root_binding(&self) -> &B {
        match &self.reference {
            UnexpandedStructuralReference::ModuleAttribute { call, .. } => call,
            UnexpandedStructuralReference::Addressable(binding) => binding,
            UnexpandedStructuralReference::Alias { root, .. } => root,
        }
    }

    pub(crate) fn kind(&self) -> &UnexpandedStructuralHandleKind {
        &self.kind
    }

    pub(crate) fn is_for_binding(&self) -> bool {
        matches!(self.kind, UnexpandedStructuralHandleKind::For(_))
    }

    pub(crate) fn loop_group(&self) -> Option<LoopGroupRef<'_, B>> {
        LoopGroupRef::new(self)
    }

    pub(crate) fn is_parameter_handle(&self) -> bool {
        matches!(
            &self.kind,
            UnexpandedStructuralHandleKind::ModuleParameter
                | UnexpandedStructuralHandleKind::FunctionParameter
        )
    }

    /// Select while structural kind evidence is still available, before the
    /// generic access primitive can lower a binding field to an attribute.
    pub(crate) fn select_access(
        &self,
        step: PathSegment,
        location: &crate::parser::DeclarationLocation,
    ) -> Result<Value<B>, crate::parser::ParseError> {
        use crate::parser::{ForBinding, ParseError};
        let line = location.span().start_line();
        if let Some(group) = self.loop_group()
            && let PathSegment::Field { name } = &step
        {
            return Ok(match select_dot(group, name) {
                Ok(child) => child.into_lookup().reference(),
                Err(rejected) => rejected.preserve(self.canonical_binding(), line),
            });
        }
        if let PathSegment::Subscript { index } = &step {
            if matches!(
                self.kind(),
                UnexpandedStructuralHandleKind::For(ForBinding::Simple(_))
            ) && matches!(index, Subscript::Int { .. })
            {
                return Err(ParseError::AtElement(Box::new(
                    ParseError::Leaf(ParseErrorLeaf::ValueKeyedSubscript {
                        span: location.span(),
                    })
                    .into_element_at(location),
                )));
            }
            return Ok(crate::resource::binding_address::BindingLookup::new(
                self.canonical_binding(),
            )
            .select(index)
            .reference());
        }
        crate::resource::apply_value_path_segment(
            self.access_base_value(),
            step,
            line,
            crate::resource::AccessMissPolicy::Error,
        )
        .and_then(crate::resource::ValuePathSegmentResult::into_value)
        .map_err(|error| {
            ParseError::Leaf(ParseErrorLeaf::InvalidExpression {
                line,
                message: error.to_string(),
            })
        })
    }

    /// Traversal/transport projection. Semantic access must use `select_access`
    /// so a loop group cannot become a resource attribute by generic lowering.
    pub(crate) fn access_base_value(&self) -> Value<B> {
        let binding = self.canonical_binding_name();
        match &self.kind {
            UnexpandedStructuralHandleKind::ModuleParameter => Value::Deferred(
                crate::resource::DeferredValue::Placeholder(ParserPlaceholder::ModuleArgument {
                    name: binding.to_string(),
                    diagnostic: Default::default(),
                }),
            ),
            UnexpandedStructuralHandleKind::FunctionParameter => Value::Deferred(
                crate::resource::DeferredValue::Placeholder(ParserPlaceholder::FnParam {
                    name: binding.to_string(),
                }),
            ),
            _ => Value::Deferred(crate::resource::DeferredValue::BindingRef {
                binding: self.canonical_binding().clone(),
            }),
        }
    }

    pub(crate) fn bare_error(&self) -> BareStructuralHandle {
        let binding = self
            .alias_name()
            .unwrap_or_else(|| self.canonical_binding_name())
            .to_string();
        BareStructuralHandle {
            binding,
            kind: self.kind.clone(),
        }
    }

    pub(crate) fn map_bindings<T: BindingAddress>(
        self,
        map: &mut impl FnMut(B) -> T,
    ) -> UnexpandedStructuralHandle<T> {
        let reference = match self.reference {
            UnexpandedStructuralReference::Addressable(binding) => {
                UnexpandedStructuralReference::Addressable(map(binding))
            }
            UnexpandedStructuralReference::ModuleAttribute {
                call,
                attribute,
                binding,
            } => UnexpandedStructuralReference::ModuleAttribute {
                call: map(call),
                attribute,
                binding: map(binding),
            },
            UnexpandedStructuralReference::Alias { name, target, root } => {
                UnexpandedStructuralReference::Alias {
                    name,
                    target: map(target),
                    root: map(root),
                }
            }
        };
        UnexpandedStructuralHandle {
            reference,
            kind: self.kind,
            resource_type: self.resource_type,
        }
    }
}

impl UnexpandedStructuralHandle<RelativeBindingName> {
    pub(crate) fn new(kind: UnexpandedStructuralHandleKind, name: impl Into<String>) -> Self {
        Self {
            reference: UnexpandedStructuralReference::Addressable(RelativeBindingName::new(
                name.into(),
            )),
            resource_type: match &kind {
                UnexpandedStructuralHandleKind::Resource(resource_type) => {
                    Some(resource_type.clone())
                }
                _ => None,
            },
            kind,
        }
    }

    pub(crate) fn module_parameter(
        name: impl Into<String>,
        resource_type: ResourceTypePath,
    ) -> Self {
        let mut handle = Self::new(UnexpandedStructuralHandleKind::ModuleParameter, name);
        handle.resource_type = Some(resource_type);
        handle
    }

    pub(crate) fn module_attribute(
        call: impl Into<String>,
        attribute: impl AsRef<str>,
        resource_type: ResourceTypePath,
    ) -> Self {
        let call = call.into();
        let attribute = attribute.as_ref().to_owned();
        Self {
            reference: UnexpandedStructuralReference::ModuleAttribute {
                binding: RelativeBindingName::new(format!("{call}.{attribute}")),
                call: RelativeBindingName::new(call),
                attribute,
            },
            kind: UnexpandedStructuralHandleKind::Resource(resource_type.clone()),
            resource_type: Some(resource_type),
        }
    }

    pub(crate) fn resolve_bindings(
        self,
        resolve: &mut impl FnMut(RelativeBindingName) -> AbsoluteBindingAddress,
    ) -> UnexpandedStructuralHandle<AbsoluteBindingAddress> {
        self.map_bindings(resolve)
    }
}

impl UnexpandedStructuralHandle<AbsoluteBindingAddress> {
    pub(crate) fn map_absolute_bindings(
        &mut self,
        map: &mut impl FnMut(&AbsoluteBindingAddress) -> AbsoluteBindingAddress,
    ) {
        match &mut self.reference {
            UnexpandedStructuralReference::Addressable(binding)
            | UnexpandedStructuralReference::Alias {
                target: binding, ..
            } => *binding = map(binding),
            UnexpandedStructuralReference::ModuleAttribute { call, binding, .. } => {
                *call = map(call);
                *binding = map(binding);
            }
        }
    }
}

/// A managed resource capability before graph resolution. Its binding phase
/// follows scope expansion; it cannot enter values, payloads or persistence.
/// Resource capabilities cannot become value data or saved JSON.
///
/// ```compile_fail,E0308
/// use carina_core::{parser::UnexpandedResourceHandle, resource::Value};
/// fn use_as_value(handle: UnexpandedResourceHandle) { let _: Value = handle; }
/// ```
///
/// ```compile_fail,E0277
/// use carina_core::parser::UnexpandedResourceHandle;
/// fn save(handle: UnexpandedResourceHandle) { let _ = serde_json::to_string(&handle); }
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnexpandedResourceHandle<B: BindingAddress = RelativeBindingName> {
    structural: UnexpandedStructuralHandle<B>,
    resource_type: ResourceTypePath,
}

impl<B: BindingAddress> UnexpandedResourceHandle<B> {
    pub fn resource_type(&self) -> &ResourceTypePath {
        &self.resource_type
    }
    pub(crate) fn canonical_binding(&self) -> &B {
        self.structural.canonical_binding()
    }
    pub(crate) fn canonical_binding_name(&self) -> &str {
        self.canonical_binding().as_str()
    }
    pub(crate) fn diagnostic_name(&self) -> &str {
        self.structural
            .alias_name()
            .unwrap_or_else(|| self.canonical_binding_name())
    }
    pub(crate) fn into_structural(self) -> UnexpandedStructuralHandle<B> {
        self.structural
    }
    pub(crate) fn structural(&self) -> &UnexpandedStructuralHandle<B> {
        &self.structural
    }
    pub(crate) fn map_bindings<C: BindingAddress>(
        self,
        map: &mut impl FnMut(B) -> C,
    ) -> UnexpandedResourceHandle<C> {
        UnexpandedResourceHandle {
            structural: self.structural.map_bindings(map),
            resource_type: self.resource_type,
        }
    }
}

impl UnexpandedResourceHandle<RelativeBindingName> {
    pub(crate) fn new(name: impl Into<String>, resource_type: ResourceTypePath) -> Self {
        Self {
            structural: UnexpandedStructuralHandle::new(
                UnexpandedStructuralHandleKind::Resource(resource_type.clone()),
                name,
            ),
            resource_type,
        }
    }
    pub(crate) fn resolve_bindings(
        self,
        resolve: &mut impl FnMut(RelativeBindingName) -> AbsoluteBindingAddress,
    ) -> UnexpandedResourceHandle<AbsoluteBindingAddress> {
        self.map_bindings(resolve)
    }
}

impl UnexpandedResourceHandle<AbsoluteBindingAddress> {
    pub(crate) fn map_absolute_bindings(
        &mut self,
        map: &mut impl FnMut(&AbsoluteBindingAddress) -> AbsoluteBindingAddress,
    ) {
        self.structural.map_absolute_bindings(map);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BareStructuralHandle {
    pub(crate) binding: String,
    pub(crate) kind: UnexpandedStructuralHandleKind,
}

impl std::fmt::Display for BareStructuralHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "'{}' is {}, not a value; {}",
            self.binding,
            self.kind.description(),
            self.kind.rewrite(&self.binding),
        )
    }
}

/// Evaluator-internal value. Carries ordinary `Value`s plus parser-only
/// variants whose type information must survive until a deliberate lowering
/// boundary.
#[derive(Debug, Clone)]
pub(crate) enum EvalValue<B: BindingAddress = RelativeBindingName> {
    /// A user-facing value. Anything reachable from `Value` is reachable
    /// here without loss.
    User(PublicValue<ParserPlaceholder, B>),
    InvalidPublic(SecretInPublicPosition),

    /// A structural operand that has not crossed the public `Value` boundary.
    UnexpandedStructuralHandle(UnexpandedStructuralHandle<B>),

    /// A typed value sink reserved by the parser because a bare structural
    /// binding occurred somewhere below it. The owning resource attribute or
    /// module argument consumes this marker instead of manufacturing a public
    /// [`Value`] placeholder.
    PendingValue(PendingValueSlot),

    /// A directory-scoped name whose declaration kind is not known yet.
    /// This is deliberately distinct from `UnexpandedStructuralHandle`: the fixed-point
    /// pass may prove that it names either an ordinary value or a structure.
    ProvisionalReference {
        binding: B,
    },

    /// A computed value whose construction or selection includes one or more
    /// provisional handles. The parallel metadata tree survives parser-local
    /// lets, `for` bindings, and directory seed passes until their kinds are
    /// known.
    ComputedWithUnexpandedStructuralHandles {
        value: PublicValue<ParserPlaceholder, B>,
        metadata: UnexpandedStructuralHandleMetadata<B>,
    },

    /// Deferred-for loop value before the iterable is available. Keeping the
    /// authored binding name on the evaluator axis lets a postfix chain retain
    /// `item.missing` for plan display without resurrecting the removed
    /// path-carrying `ApplyTimeUnknown` variant.
    DeferredForValue {
        binding: String,
        slot: LoopSlot,
    },

    /// A partially applied function. Lives strictly inside the evaluator.
    /// Constructed when `evaluate_builtin_with_config` or a user-function call sees
    /// fewer arguments than the function's arity; consumed by the next
    /// pipe or call that finishes the application.
    Closure {
        /// Original function name.
        name: String,
        /// Arguments already supplied, in order.
        captured_args: Vec<EvalValue<B>>,
        /// How many more arguments the function still needs.
        remaining_arity: usize,
    },
}

/// Returned by `EvalValue::into_value` when an evaluator-only value would
/// otherwise escape into the public [`Value`] model.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ClosureLeak {
    pub name: String,
    pub remaining_arity: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum EvalValueError {
    Secret(SecretInPublicPosition),
    Closure(ClosureLeak),
    BareStructuralHandle(BareStructuralHandle),
    PendingValue(Box<PendingValueSlot>),
}

impl std::fmt::Display for EvalValueError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Secret(error) => error.fmt(f),
            Self::Closure(leak) => write!(
                f,
                "expression evaluates to a closure '{}' (still needs {} arg(s)); finish the \
                 partial application — closures are not valid as data",
                leak.name, leak.remaining_arity,
            ),
            Self::BareStructuralHandle(error) => error.fmt(f),
            Self::PendingValue(_) => {
                f.write_str("a parser pending value escaped its typed attribute or argument sink")
            }
        }
    }
}

/// Result of lowering an expression at a typed resource-attribute or
/// module-argument boundary.
#[derive(Debug, Clone)]
pub(crate) enum ParsedSinkValue<B: BindingAddress = RelativeBindingName> {
    Ready(Value<B>),
    Pending(PendingValueSlot),
    /// A declaration-only pass retains the authored sink; concrete call
    /// arguments are constructed only by the final parse with complete seeds.
    AwaitingProviderArguments,
}

impl<B: BindingAddress> EvalValue<B> {
    /// Admit an ordinary value, retaining only the typed error when the
    /// tree contains a protected value.
    pub(crate) fn from_value(value: Value<B>) -> Self {
        match PublicValue::admit(value) {
            Ok(value) => Self::User(value),
            Err(error) => Self::InvalidPublic(error),
        }
    }

    pub(crate) fn from_expanded_value(value: GenericValue<NoPlaceholder, B>) -> Self {
        Self::from_value(value.into_placeholder_type())
    }

    /// Build a closure value from its parts.
    pub(crate) fn closure(
        name: impl Into<String>,
        captured_args: Vec<EvalValue<B>>,
        remaining_arity: usize,
    ) -> Self {
        Self::Closure {
            name: name.into(),
            captured_args,
            remaining_arity,
        }
    }

    pub(crate) fn structural_handle(handle: UnexpandedStructuralHandle<B>) -> Self {
        Self::UnexpandedStructuralHandle(handle)
    }

    pub(crate) fn pending_value(slot: PendingValueSlot) -> Self {
        Self::PendingValue(slot)
    }

    /// Stamp a neutral module-parameter placeholder with the authored use
    /// site. Other evaluator values pass through unchanged.
    pub(crate) fn with_reference_source(mut self, source: DiagnosticSourceSpan) -> Self {
        if let Self::User(value) = self {
            let mut value = value.into_value();
            if let Value::Deferred(crate::resource::DeferredValue::Placeholder(
                ParserPlaceholder::ModuleArgument { diagnostic, .. },
            )) = &mut value
            {
                diagnostic.stamp_authored_source(source);
            }
            self = Self::from_value(value);
        }
        self
    }

    pub(crate) fn computed(
        value: Value<B>,
        metadata: Option<UnexpandedStructuralHandleMetadata<B>>,
    ) -> Self {
        match PublicValue::admit(value) {
            Ok(value) => match metadata {
                Some(metadata) => Self::ComputedWithUnexpandedStructuralHandles { value, metadata },
                None => Self::User(value),
            },
            Err(error) => Self::InvalidPublic(error),
        }
    }

    pub(crate) fn deferred_for_value(binding: impl Into<String>, slot: LoopSlot) -> Self {
        Self::DeferredForValue {
            binding: binding.into(),
            slot,
        }
    }

    pub(crate) fn structural_handle_ref(&self) -> Option<&UnexpandedStructuralHandle<B>> {
        match self {
            Self::UnexpandedStructuralHandle(handle) => Some(handle),
            _ => None,
        }
    }

    pub(crate) fn provisional_reference_name(&self) -> Option<&str> {
        match self {
            Self::ProvisionalReference { binding } => Some(binding.as_str()),
            _ => None,
        }
    }

    pub(crate) fn structural_handle_metadata(
        &self,
    ) -> Option<&UnexpandedStructuralHandleMetadata<B>> {
        match self {
            Self::ComputedWithUnexpandedStructuralHandles { metadata, .. } => Some(metadata),
            Self::User(_)
            | Self::InvalidPublic(_)
            | Self::UnexpandedStructuralHandle(_)
            | Self::PendingValue(_)
            | Self::ProvisionalReference { .. }
            | Self::DeferredForValue { .. }
            | Self::Closure { .. } => None,
        }
    }

    pub(crate) fn into_collection_element(
        self,
    ) -> Result<(Value<B>, Option<UnexpandedStructuralHandleMetadata<B>>), EvalValueError> {
        match self {
            Self::User(value) => {
                let value = value.into_value();
                let metadata = matches!(
                    value,
                    Value::Deferred(crate::resource::DeferredValue::BindingRef { .. })
                )
                .then(|| UnexpandedStructuralHandleMetadata::Handle {
                    access_base: Some(value.clone()),
                });
                Ok((value, metadata))
            }
            Self::UnexpandedStructuralHandle(handle) => {
                Err(EvalValueError::BareStructuralHandle(handle.bare_error()))
            }
            Self::InvalidPublic(error) => Err(EvalValueError::Secret(error)),
            Self::PendingValue(slot) => Err(EvalValueError::PendingValue(Box::new(slot))),
            Self::ProvisionalReference { binding } => {
                let value = Value::Deferred(crate::resource::DeferredValue::BindingRef { binding });
                Ok((
                    value.clone(),
                    Some(UnexpandedStructuralHandleMetadata::Handle {
                        access_base: Some(value),
                    }),
                ))
            }
            Self::ComputedWithUnexpandedStructuralHandles { value, metadata } => {
                Ok((value.into_value(), Some(metadata)))
            }
            Self::DeferredForValue { slot, .. } => Ok((
                Value::Deferred(crate::resource::DeferredValue::Placeholder(
                    ParserPlaceholder::Loop(slot),
                )),
                None,
            )),
            Self::Closure {
                name,
                remaining_arity,
                ..
            } => Err(EvalValueError::Closure(ClosureLeak {
                name,
                remaining_arity,
            })),
        }
    }

    /// Preserve the typed operand needed when a module parameter is later
    /// accessed inside the module.
    pub(crate) fn module_argument_access_base(&self) -> Option<Value<B>> {
        match self {
            Self::UnexpandedStructuralHandle(handle) => Some(handle.access_base_value()),
            Self::PendingValue(_) => None,
            Self::ProvisionalReference { binding } => Some(Value::Deferred(
                crate::resource::DeferredValue::BindingRef {
                    binding: binding.clone(),
                },
            )),
            Self::User(value)
                if matches!(
                    value.as_value(),
                    Value::Deferred(
                        crate::resource::DeferredValue::BindingRef { .. }
                            | crate::resource::DeferredValue::ResourceRef { .. }
                    )
                ) =>
            {
                Some(value.as_value().clone())
            }
            Self::ComputedWithUnexpandedStructuralHandles { metadata, .. } => {
                metadata.access_base().cloned()
            }
            _ => None,
        }
    }

    pub(crate) fn into_structural_handle(self) -> Option<UnexpandedStructuralHandle<B>> {
        match self {
            Self::UnexpandedStructuralHandle(handle) => Some(handle),
            _ => None,
        }
    }

    pub(crate) fn into_sink_value(self) -> Result<ParsedSinkValue<B>, EvalValueError> {
        match self {
            Self::PendingValue(slot) => Ok(ParsedSinkValue::Pending(slot)),
            other => other.into_value().map(ParsedSinkValue::Ready),
        }
    }

    /// True when this value is a `Closure`.
    pub(crate) fn is_closure(&self) -> bool {
        matches!(self, Self::Closure { .. })
    }

    /// Lower an `EvalValue` to a user-facing `Value`. This is the
    /// boundary where the evaluator hands a result off to a public
    /// consumer (parser-level let-binding storage, resolver output,
    /// builtin handler input, etc.). If a closure is still here, the
    /// caller wrote a partial application that never completed.
    pub(crate) fn into_value(self) -> Result<Value<B>, EvalValueError> {
        match self {
            Self::User(v) => Ok(v.into_value()),
            Self::UnexpandedStructuralHandle(handle) => {
                Err(EvalValueError::BareStructuralHandle(handle.bare_error()))
            }
            Self::InvalidPublic(error) => Err(EvalValueError::Secret(error)),
            Self::PendingValue(slot) => Err(EvalValueError::PendingValue(Box::new(slot))),
            Self::ProvisionalReference { binding } => Ok(Value::Deferred(
                crate::resource::DeferredValue::BindingRef { binding },
            )),
            Self::ComputedWithUnexpandedStructuralHandles { value, .. } => Ok(value.into_value()),
            Self::DeferredForValue { slot, .. } => Ok(Value::Deferred(
                crate::resource::DeferredValue::Placeholder(ParserPlaceholder::Loop(slot)),
            )),
            Self::Closure {
                name,
                remaining_arity,
                ..
            } => Err(EvalValueError::Closure(ClosureLeak {
                name,
                remaining_arity,
            })),
        }
    }

    pub(crate) fn into_public_value(
        self,
    ) -> Result<PublicValue<ParserPlaceholder, B>, EvalValueError> {
        PublicValue::admit(self.into_value()?).map_err(EvalValueError::Secret)
    }

    pub(crate) fn into_expanded_value(self) -> Result<GenericValue<NoPlaceholder, B>, String> {
        self.into_value()
            .map_err(|error| error.to_string())?
            .into_expanded()
            .map_err(|error| error.to_string())
    }
}

impl EvalValue<RelativeBindingName> {
    pub(crate) fn provisional_reference(binding: impl Into<String>) -> Self {
        Self::ProvisionalReference {
            binding: RelativeBindingName::new(binding.into()),
        }
    }
}

impl<B: BindingAddress> From<Value<B>> for EvalValue<B> {
    fn from(value: Value<B>) -> Self {
        Self::from_value(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resource::{AuthoredConcreteValue as ConcreteValue, AuthoredValue as Value};

    #[test]
    fn user_round_trips() {
        let original = Value::Concrete(ConcreteValue::String("hi".into()));
        let eval = EvalValue::from_value(original.clone());
        crate::assert_differ_eq!(eval.into_value().unwrap(), original);
    }

    #[test]
    fn closure_into_value_returns_leak() {
        let eval: EvalValue = EvalValue::closure("join", vec![], 2);
        let err = eval.into_value().unwrap_err();
        let EvalValueError::Closure(leak) = err else {
            panic!("expected closure error");
        };
        assert_eq!(leak.name, "join");
        assert_eq!(leak.remaining_arity, 2);
    }
}
