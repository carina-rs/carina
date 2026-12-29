//! Authored secret positions and reads. This analysis never inspects projections,
//! evaluates expressions, or invokes a provider function.

mod provider_functions;
pub(crate) use provider_functions::{
    KnownProviderArgumentSyntax, KnownProviderArguments, ProviderArgumentJudgements,
};

pub const OLD_DECRYPT_MESSAGE: &str = "decrypt() is no longer a built-in function. Use the provider's function through the instance whose credentials should be used, for example secret(<provider>.kms.decrypt(ciphertext)).";
pub const RESERVED_DECRYPT_MESSAGE: &str = "function name 'decrypt' is reserved: decrypt() is no longer a built-in function; choose another name";

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::parser::{
    DeclarationLocation, ModuleCallId,
    retained::{ExprKind, ExprValue, ExpressionReport, Expressions, NodeId},
};
use crate::resource::{BindingAddress, PathSegment, RelativeBindingName};
use crate::schema::{
    BlockFields, CompiledAttributeType, CompiledResourceSchema, FieldAncestry, RawShape,
    SchemaKind, SchemaRegistry,
};

/// Permission to evaluate one intrinsic at its judged attribute position.
///
/// ```compile_fail
/// use carina_core::validation::secret_uses::AllowedSecretPosition;
/// use carina_core::parser::DeclarationLocation;
/// fn forge(location: DeclarationLocation) -> AllowedSecretPosition {
///     AllowedSecretPosition { location }
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AllowedSecretPosition {
    location: DeclarationLocation,
}

impl AllowedSecretPosition {
    pub fn location(&self) -> &DeclarationLocation {
        &self.location
    }
}

/// A module output belongs to an instance, independently of its spelling.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct ModuleOutputKey<B> {
    instance: Option<B>,
    name: String,
}

/// Argument names and instance identities never share a string namespace.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct ModuleArgumentKey<B> {
    instance: B,
    name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingModuleArgument<B> {
    call: ModuleCallId,
    name: String,
    target: B,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SecretUseCode {
    SecretPosition,
    SecretReference,
}

impl SecretUseCode {
    pub fn code(self) -> &'static str {
        match self {
            Self::SecretPosition => "secret-position",
            Self::SecretReference => "secret-reference",
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            Self::SecretPosition => {
                "secret() is allowed only as a complete attribute value or a value inside a map literal."
            }
            Self::SecretReference => {
                "Cannot read an attribute or leaf containing secret(); move the public part into a let and use it from there."
            }
        }
    }
}

/// The authored context of a rejected intrinsic, independent of its payload.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum SecretPositionKind {
    #[default]
    Expression,
    ConfigurationAttribute,
    CollectionPayload,
    ListElement,
}

impl SecretPositionKind {
    pub fn message(self) -> &'static str {
        match self {
            Self::Expression => SecretUseCode::SecretPosition.message(),
            Self::CollectionPayload => "secret() payload cannot be a map or list.",
            Self::ListElement => "secret() cannot be used inside a list element",
            Self::ConfigurationAttribute => {
                "secret() cannot be used in provider or backend configuration."
            }
        }
    }
}

/// A finding has exactly one reason; reference findings cannot carry a position.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SecretUseKind {
    Position(SecretPositionKind),
    Reference,
    ProviderFunction,
    LegacyDecrypt,
    ReservedDecrypt,
}

impl SecretUseKind {
    pub fn code(self) -> &'static str {
        match self {
            Self::Position(_) => SecretUseCode::SecretPosition.code(),
            Self::Reference => SecretUseCode::SecretReference.code(),
            Self::ProviderFunction => "provider-function",
            Self::LegacyDecrypt => "removed-builtin",
            Self::ReservedDecrypt => "reserved-function",
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            Self::Position(kind) => kind.message(),
            Self::Reference => SecretUseCode::SecretReference.message(),
            Self::ProviderFunction => "invalid provider function call",
            Self::LegacyDecrypt => OLD_DECRYPT_MESSAGE,
            Self::ReservedDecrypt => RESERVED_DECRYPT_MESSAGE,
        }
    }
}

/// Diagnostics carry authored locations and typed reasons, never expression values.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SecretUseFinding {
    location: DeclarationLocation,
    kind: SecretUseKind,
    detail: Option<String>,
}

impl SecretUseFinding {
    pub fn location(&self) -> &DeclarationLocation {
        &self.location
    }

    pub fn code(&self) -> &'static str {
        self.kind.code()
    }

    pub fn message(&self) -> &str {
        self.detail
            .as_deref()
            .unwrap_or_else(|| self.kind.message())
    }

    pub fn position_kind(&self) -> Option<SecretPositionKind> {
        match self.kind {
            SecretUseKind::Position(kind) => Some(kind),
            SecretUseKind::Reference
            | SecretUseKind::ProviderFunction
            | SecretUseKind::LegacyDecrypt
            | SecretUseKind::ReservedDecrypt => None,
        }
    }

    pub fn kind(&self) -> SecretUseKind {
        self.kind
    }
}

impl std::fmt::Display for SecretUseFinding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}:{}:{}: {}",
            self.location.file().path().display(),
            self.location.span().start_line(),
            self.location.span().start_column(),
            self.message()
        )
    }
}

impl std::error::Error for SecretUseFinding {}

#[derive(Debug, Clone, Default)]
pub struct SecretUseReport {
    findings: Vec<SecretUseFinding>,
}

impl SecretUseReport {
    pub fn findings(&self) -> &[SecretUseFinding] {
        &self.findings
    }

    pub(crate) fn within(&self, location: &DeclarationLocation) -> Self {
        Self::from_findings(
            self.findings
                .iter()
                .filter(|finding| contains_location(location, finding.location()))
                .cloned()
                .collect(),
        )
    }

    fn from_findings(mut findings: Vec<SecretUseFinding>) -> Self {
        let mut seen = HashSet::new();
        findings.retain(|finding| seen.insert(finding.clone()));
        findings.sort_by(|a, b| {
            let a_span = a.location.span();
            let b_span = b.location.span();
            (
                a.location.file().path(),
                a_span.start_line(),
                a_span.start_column(),
                a.code(),
            )
                .cmp(&(
                    b.location.file().path(),
                    b_span.start_line(),
                    b_span.start_column(),
                    b.code(),
                ))
        });
        Self { findings }
    }
}

fn contains_location(outer: &DeclarationLocation, inner: &DeclarationLocation) -> bool {
    outer.file() == inner.file() && outer.span().contains(inner.span())
}

/// Judge only configuration declarations and the complete syntactic backend
/// closure. Unselected branches/defaults remain in that closure; no payload is
/// evaluated and unrelated declarations cannot contribute findings.
pub(crate) fn judge_init_secret_positions<'a>(
    inventories: impl IntoIterator<Item = &'a crate::parser::SyntaxInventory>,
    configuration: &[DeclarationLocation],
    backend_closure: &[DeclarationLocation],
) -> SecretUseReport {
    SecretUseReport::from_findings(
        inventories
            .into_iter()
            .flat_map(|inventory| &inventory.secret_uses().positions)
            .filter(|finding| {
                configuration
                    .iter()
                    .chain(backend_closure)
                    .any(|location| contains_location(location, finding.location()))
            })
            .cloned()
            .collect(),
    )
}

impl std::fmt::Display for SecretUseReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (index, finding) in self.findings.iter().enumerate() {
            if index > 0 {
                writeln!(f)?;
            }
            write!(
                f,
                "{}:{}:{}: [{}] {}",
                finding.location().file().path().display(),
                finding.location().span().start_line(),
                finding.location().span().start_column(),
                finding.code(),
                finding.message()
            )?;
        }
        Ok(())
    }
}

/// The caller must state which schemas own a secret-use judgement.
/// Missing resource schemas retain conservative, unknown block-alias selectors.
#[derive(Clone, Copy)]
pub enum SecretUseSchemaSource<'a> {
    Available(&'a SchemaRegistry),
    Unavailable,
}

impl<B: BindingAddress> crate::parser::SyntaxInventory<B> {
    /// Recover only authored-position findings after semantic parsing fails.
    /// No schema or evaluated read can be established by a failed file.
    pub fn judge_failed_parse(&self) -> SecretUseReport {
        SecretUseReport::from_findings(self.secret_uses().positions.clone())
    }

    /// New provider calls and removed spellings must be rejected before their
    /// arguments are lowered. Existing ordinary expressions keep their demand
    /// and shadowing rules; all findings still come from the same collector.
    pub(crate) fn judge_before_evaluation(&self) -> SecretUseReport {
        let uses = self.secret_uses();
        if uses.contains_provider_calls
            || uses.positions.iter().any(|finding| {
                matches!(
                    finding.kind,
                    SecretUseKind::LegacyDecrypt | SecretUseKind::ReservedDecrypt
                )
            })
        {
            self.judge_failed_parse()
        } else {
            SecretUseReport::default()
        }
    }

    /// A typed public-admission failure can establish a rejected secret read
    /// even when semantic lowering cannot produce a complete file. Keep its
    /// authored reference finding, without treating unrelated parse failures
    /// as evidence that any read occurred.
    pub(crate) fn judge_failed_public_evaluation(&self) -> SecretUseReport {
        let mut report = self.judge_with_schemas(None, SecretUseSchemaSource::Unavailable);
        report
            .findings
            .retain(|finding| finding.kind == SecretUseKind::Reference);
        report
    }

    /// Judge authored positions and reads without evaluating expressions.
    /// CLI and editor analysis consume this through `JudgedFile::secret_uses`;
    /// failed-file recovery uses `judge_failed_parse` instead.
    pub fn judge_with_schemas(
        &self,
        types: Option<&ExpressionReport<B>>,
        schemas: SecretUseSchemaSource<'_>,
    ) -> SecretUseReport {
        let uses = self.secret_uses();
        let mut findings = self.judge_failed_parse().findings;
        let leaves = uses
            .leaves
            .iter()
            .map(|leaf| {
                let (path, list_path) = leaf.path.resolve(schemas);
                if let Some(path) = list_path {
                    findings.push(SecretUseFinding {
                        location: leaf.location.clone(),
                        kind: SecretUseKind::Position(SecretPositionKind::ListElement),
                        detail: Some(format!("secret() cannot be used inside a list element ('{path}'): a provider can return list elements in a different order, and the value could then be shown. Use secret() on an attribute, map value or struct field outside a list; inside a list only write-only fields accept it.")),
                    });
                }
                SecretLeaf {
                    owner: leaf.owner.clone(),
                    resource: leaf.resource.clone(),
                    path,
                    location: leaf.location.clone(),
                }
            })
            .collect::<Vec<_>>();
        let mut summaries = uses.parameters.clone();
        // The language rejects recursive functions. Ignore cyclic forwarding
        // edges in recovery inventories too, so malformed syntax cannot grow
        // selectors forever. No evaluation or activation/depth budget is used.
        let cyclic = |caller: &B, callee: &B| {
            let mut pending = vec![uses.follow_alias(callee)];
            let mut seen = HashSet::new();
            while let Some(function) = pending.pop() {
                if function == caller {
                    return true;
                }
                if seen.insert(function) {
                    pending.extend(
                        uses.calls
                            .iter()
                            .filter(|call| call.caller.as_ref() == Some(function))
                            .map(|call| uses.follow_alias(&call.callee)),
                    );
                }
            }
            false
        };
        let edges = uses
            .calls
            .iter()
            .filter(|call| {
                call.caller
                    .as_ref()
                    .is_some_and(|caller| !cyclic(caller, &call.callee))
            })
            .collect::<Vec<_>>();
        loop {
            let mut changed = false;
            for call in &edges {
                let Some(callee) = summaries.get(uses.follow_alias(&call.callee)).cloned() else {
                    continue;
                };
                for (index, path) in callee {
                    let Some(argument) = uses.call_argument(call, index) else {
                        continue;
                    };
                    if let ReadRoot::Parameter(parameter) = argument.root {
                        let mut selected = argument.path.clone();
                        selected.extend(path);
                        changed |= summaries
                            .entry(call.caller.clone().expect("forwarding edge"))
                            .or_default()
                            .insert((parameter, selected));
                    }
                }
            }
            if !changed {
                break;
            }
        }
        findings.extend(self.judge_provider_functions());
        if let SecretUseSchemaSource::Available(schemas) = schemas {
            findings.extend(self.judge_provider_declarations(types, schemas));
        }
        if let Some(types) = types {
            let collections = types.collection_node_ids();
            findings.extend(
                uses.payloads
                    .iter()
                    .filter(|(id, _)| collections.contains(id))
                    .map(|(_, location)| SecretUseFinding {
                        location: location.clone(),
                        kind: SecretUseKind::Position(SecretPositionKind::CollectionPayload),
                        detail: None,
                    }),
            );
        }
        for read in &uses.reads {
            uses.check_read(&read.selected, &read.location, &leaves, &mut findings);
        }
        for call in &uses.calls {
            let Some(reads) = summaries.get(uses.follow_alias(&call.callee)) else {
                continue;
            };
            for (index, path) in reads {
                let Some(mut selected) = uses.call_argument(call, *index) else {
                    continue;
                };
                selected.path.extend(path.iter().cloned());
                uses.check_read(&selected, &call.location, &leaves, &mut findings);
            }
        }
        SecretUseReport::from_findings(findings)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Selector {
    Key(String),
    Index(i64),
    Dynamic,
}

impl Selector {
    fn from_segment(segment: &PathSegment) -> Self {
        match segment {
            PathSegment::Field { name } => Self::Key(name.clone()),
            PathSegment::Subscript {
                index: crate::resource::Subscript::Int { index },
            } => Self::Index(*index),
            PathSegment::Subscript {
                index: crate::resource::Subscript::Str { key },
            } => Self::Key(key.expose_plaintext().to_string()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum ReadRoot<B> {
    Binding(B),
    Parameter(usize),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct SelectedPath<B> {
    root: ReadRoot<B>,
    path: Vec<Selector>,
}

impl<B> SelectedPath<B> {
    fn map_bindings<C>(self, map: &mut impl FnMut(B) -> C) -> SelectedPath<C> {
        SelectedPath {
            root: match self.root {
                ReadRoot::Binding(binding) => ReadRoot::Binding(map(binding)),
                ReadRoot::Parameter(index) => ReadRoot::Parameter(index),
            },
            path: self.path,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Read<B> {
    selected: SelectedPath<B>,
    location: DeclarationLocation,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ResourceOwner<B> {
    Binding(B),
    LoopElement(B),
}

impl<B> ResourceOwner<B> {
    fn map_bindings<C>(self, map: &mut impl FnMut(B) -> C) -> ResourceOwner<C> {
        match self {
            Self::Binding(binding) => ResourceOwner::Binding(map(binding)),
            Self::LoopElement(binding) => ResourceOwner::LoopElement(map(binding)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SecretLeaf<B, P = AuthoredSecretPath> {
    owner: Option<ResourceOwner<B>>,
    resource: DeclarationLocation,
    path: P,
    location: DeclarationLocation,
}

/// Authored fields cannot participate in overlap checks. Only schema resolution
/// can produce the canonical path accepted by that comparison.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AuthoredSecretPath {
    provider: String,
    resource_type: String,
    kind: SchemaKind,
    segments: Vec<AuthoredSelector>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AuthoredSelector {
    Field { name: String, is_list: bool },
    Index(i64),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CanonicalSecretPath(Vec<Selector>);

enum PathSchema<'a> {
    Resource(&'a CompiledResourceSchema),
    Value(&'a CompiledAttributeType, FieldAncestry),
    Unavailable,
}

impl AuthoredSecretPath {
    fn resolve(&self, schemas: SecretUseSchemaSource<'_>) -> (CanonicalSecretPath, Option<String>) {
        let schema = match schemas {
            SecretUseSchemaSource::Available(schemas) => schemas
                .get(&self.provider, &self.resource_type, self.kind)
                .map(|bound| bound.schema().as_schema()),
            SecretUseSchemaSource::Unavailable => None,
        };
        let empty_defs = BTreeMap::new();
        let defs = schema.map_or(&empty_defs, CompiledResourceSchema::defs);
        let mut cursor = schema.map_or(PathSchema::Unavailable, PathSchema::Resource);
        let mut path = Vec::with_capacity(self.segments.len());
        let mut field_names = Vec::new();
        let mut inside_list = false;
        let mut write_only = false;
        for segment in &self.segments {
            let fields = match cursor {
                PathSchema::Resource(schema) => Some(BlockFields::for_resource(schema)),
                PathSchema::Value(ty, ancestry) => {
                    match ty.resolve_refs_with_defs(defs).as_attr().raw_shape() {
                        RawShape::Struct { fields, .. } => {
                            Some(BlockFields::for_struct(fields, ancestry))
                        }
                        _ => None,
                    }
                }
                PathSchema::Unavailable => None,
            };
            let (selector, next) = match segment {
                AuthoredSelector::Field { name, is_list } => {
                    if let Some(field) = fields
                        .as_ref()
                        .and_then(|fields| fields.selected_field(name, *is_list, defs))
                    {
                        write_only |= field.write_only;
                        field_names.push(field.name.to_string());
                        (
                            Selector::Key(field.name.to_string()),
                            PathSchema::Value(field.field_type, field.child_ancestry),
                        )
                    } else if let PathSchema::Value(ty, ancestry) = cursor
                        && let RawShape::Map { value, .. } =
                            ty.resolve_refs_with_defs(defs).as_attr().raw_shape()
                    {
                        field_names.push(name.clone());
                        (
                            Selector::Key(name.clone()),
                            PathSchema::Value(value, ancestry),
                        )
                    } else {
                        // Without a field schema, any list-valued authored key
                        // could be a block alias. Keep its canonical identity
                        // unknown rather than comparing the authored spelling.
                        field_names.push(name.clone());
                        let key = if *is_list {
                            Selector::Dynamic
                        } else {
                            Selector::Key(name.clone())
                        };
                        (key, PathSchema::Unavailable)
                    }
                }
                AuthoredSelector::Index(index) => {
                    let next = match cursor {
                        PathSchema::Value(ty, ancestry) => {
                            match ty.resolve_refs_with_defs(defs).as_attr().raw_shape() {
                                RawShape::List { element_type, .. } => {
                                    inside_list = true;
                                    PathSchema::Value(element_type, ancestry)
                                }
                                RawShape::Union(_)
                                | RawShape::Ref(_)
                                | RawShape::UnloadedSchemaType(_) => {
                                    inside_list = true;
                                    PathSchema::Unavailable
                                }
                                // Schema validation reports this non-list type error.
                                RawShape::Struct { .. }
                                | RawShape::Map { .. }
                                | RawShape::String { .. }
                                | RawShape::Int { .. }
                                | RawShape::Float { .. }
                                | RawShape::Bool
                                | RawShape::Duration
                                | RawShape::Enum { .. }
                                | RawShape::Reference { .. } => PathSchema::Value(ty, ancestry),
                            }
                        }
                        _ => {
                            inside_list = true;
                            PathSchema::Unavailable
                        }
                    };
                    (Selector::Index(*index), next)
                }
            };
            path.push(selector);
            cursor = next;
        }
        let rejected =
            (schema.is_some() && inside_list && !write_only).then(|| field_names.join("."));
        (CanonicalSecretPath(path), rejected)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Call<B> {
    caller: Option<B>,
    callee: B,
    arguments: Vec<Option<SelectedPath<B>>>,
    location: DeclarationLocation,
}

/// Sets contain only a formal parameter index and its complete access path.
type ParameterReads = BTreeSet<(usize, Vec<Selector>)>;

/// Collected once per inventory, then transported with ordinary binding identities.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SecretUses<B: BindingAddress = RelativeBindingName> {
    positions: Vec<SecretUseFinding>,
    allowed: Vec<AllowedSecretPosition>,
    payloads: Vec<(NodeId, DeclarationLocation)>,
    provider_calls: HashSet<NodeId>,
    contains_provider_calls: bool,
    leaves: Vec<SecretLeaf<B>>,
    reads: Vec<Read<B>>,
    parameters: BTreeMap<B, ParameterReads>,
    defaults: BTreeMap<B, Vec<Option<SelectedPath<B>>>>,
    calls: Vec<Call<B>>,
    aliases: BTreeMap<B, B>,
    // One-selector aliases name handles only when their target owns loop elements.
    child_aliases: BTreeMap<B, B>,
    // Output selectors occupy a separate namespace from module-local lets.
    module_outputs: BTreeMap<ModuleOutputKey<B>, B>,
    pending_module_arguments: Vec<PendingModuleArgument<B>>,
    module_arguments: BTreeMap<ModuleArgumentKey<B>, B>,
    module_parameters: BTreeMap<B, ModuleArgumentKey<B>>,
}

impl<B: BindingAddress> Default for SecretUses<B> {
    fn default() -> Self {
        Self {
            positions: Vec::new(),
            allowed: Vec::new(),
            payloads: Vec::new(),
            provider_calls: HashSet::new(),
            contains_provider_calls: false,
            leaves: Vec::new(),
            reads: Vec::new(),
            parameters: BTreeMap::new(),
            defaults: BTreeMap::new(),
            calls: Vec::new(),
            aliases: BTreeMap::new(),
            child_aliases: BTreeMap::new(),
            module_outputs: BTreeMap::new(),
            pending_module_arguments: Vec::new(),
            module_arguments: BTreeMap::new(),
            module_parameters: BTreeMap::new(),
        }
    }
}

impl<B: BindingAddress> SecretUses<B> {
    pub(crate) fn extend(&mut self, other: Self) {
        self.positions.extend(other.positions);
        self.allowed.extend(other.allowed);
        self.payloads.extend(other.payloads);
        self.provider_calls.extend(other.provider_calls);
        self.contains_provider_calls |= other.contains_provider_calls;
        self.leaves.extend(other.leaves);
        self.reads.extend(other.reads);
        for (function, reads) in other.parameters {
            self.parameters.entry(function).or_default().extend(reads);
        }
        self.defaults.extend(other.defaults);
        self.calls.extend(other.calls);
        self.aliases.extend(other.aliases);
        self.child_aliases.extend(other.child_aliases);
        self.module_outputs.extend(other.module_outputs);
        self.pending_module_arguments
            .extend(other.pending_module_arguments);
        self.module_arguments.extend(other.module_arguments);
        self.module_parameters.extend(other.module_parameters);
    }

    pub(crate) fn map_bindings<C: BindingAddress>(
        self,
        map: &mut impl FnMut(B) -> C,
    ) -> SecretUses<C> {
        SecretUses {
            positions: self.positions,
            allowed: self.allowed,
            payloads: self.payloads,
            provider_calls: self.provider_calls,
            contains_provider_calls: self.contains_provider_calls,
            leaves: self
                .leaves
                .into_iter()
                .map(|leaf| SecretLeaf {
                    owner: leaf.owner.map(|owner| owner.map_bindings(map)),
                    resource: leaf.resource,
                    path: leaf.path,
                    location: leaf.location,
                })
                .collect(),
            reads: self
                .reads
                .into_iter()
                .map(|read| Read {
                    selected: read.selected.map_bindings(map),
                    location: read.location,
                })
                .collect(),
            parameters: self
                .parameters
                .into_iter()
                .map(|(name, reads)| (map(name), reads))
                .collect(),
            defaults: self
                .defaults
                .into_iter()
                .map(|(name, defaults)| {
                    (
                        map(name),
                        defaults
                            .into_iter()
                            .map(|default| default.map(|path| path.map_bindings(map)))
                            .collect(),
                    )
                })
                .collect(),
            calls: self
                .calls
                .into_iter()
                .map(|call| Call {
                    caller: call.caller.map(&mut *map),
                    callee: map(call.callee),
                    arguments: call
                        .arguments
                        .into_iter()
                        .map(|argument| argument.map(|path| path.map_bindings(map)))
                        .collect(),
                    location: call.location,
                })
                .collect(),
            aliases: self
                .aliases
                .into_iter()
                .map(|(name, target)| (map(name), map(target)))
                .collect(),
            child_aliases: self
                .child_aliases
                .into_iter()
                .map(|(name, target)| (map(name), map(target)))
                .collect(),
            module_outputs: self
                .module_outputs
                .into_iter()
                .map(|(key, target)| {
                    (
                        ModuleOutputKey {
                            instance: key.instance.map(&mut *map),
                            name: key.name,
                        },
                        map(target),
                    )
                })
                .collect(),
            pending_module_arguments: self
                .pending_module_arguments
                .into_iter()
                .map(|argument| PendingModuleArgument {
                    call: argument.call,
                    name: argument.name,
                    target: map(argument.target),
                })
                .collect(),
            module_arguments: self
                .module_arguments
                .into_iter()
                .map(|(key, target)| {
                    (
                        ModuleArgumentKey {
                            instance: map(key.instance),
                            name: key.name,
                        },
                        map(target),
                    )
                })
                .collect(),
            module_parameters: self
                .module_parameters
                .into_iter()
                .map(|(binding, key)| {
                    (
                        map(binding),
                        ModuleArgumentKey {
                            instance: map(key.instance),
                            name: key.name,
                        },
                    )
                })
                .collect(),
        }
    }

    pub(crate) fn allowed_positions(&self) -> &[AllowedSecretPosition] {
        &self.allowed
    }

    pub(crate) fn instantiate_outputs(&mut self, instance: B) {
        self.module_outputs = std::mem::take(&mut self.module_outputs)
            .into_iter()
            .map(|(key, target)| {
                (
                    ModuleOutputKey {
                        instance: key.instance.or_else(|| Some(instance.clone())),
                        name: key.name,
                    },
                    target,
                )
            })
            .collect();
    }

    pub(crate) fn instantiate_arguments(
        &mut self,
        caller: &Self,
        call: &ModuleCallId,
        instance: B,
        parameters: impl IntoIterator<Item = (String, B)>,
    ) {
        for (name, binding) in parameters {
            let key = ModuleArgumentKey {
                instance: instance.clone(),
                name,
            };
            if let Some(argument) = caller
                .pending_module_arguments
                .iter()
                .find(|argument| &argument.call == call && argument.name == key.name)
            {
                self.module_arguments
                    .insert(key.clone(), argument.target.clone());
            }
            self.module_parameters.insert(binding, key);
        }
    }

    fn check_read(
        &self,
        selected: &SelectedPath<B>,
        location: &DeclarationLocation,
        leaves: &[SecretLeaf<B, CanonicalSecretPath>],
        findings: &mut Vec<SecretUseFinding>,
    ) {
        let ReadRoot::Binding(binding) = &selected.root else {
            return;
        };
        let mut binding = self.follow_alias(binding);
        let mut path = selected.path.as_slice();
        // Select the complete module-output path before checking its resource
        // leaf. Each link consumes a selector, so no evaluation/depth limit is
        // involved, including for nested module handle outputs.
        while let Some(Selector::Key(name)) = path.first() {
            let Some(target) = self.module_outputs.get(&ModuleOutputKey {
                instance: Some(binding.clone()),
                name: name.clone(),
            }) else {
                break;
            };
            binding = self.follow_alias(target);
            path = &path[1..];
        }
        // A bare handle passed to a function is not an attribute read.
        if path.is_empty() {
            return;
        }
        let child_alias = self
            .child_aliases
            .get(binding)
            .map(|target| self.follow_alias(target));
        if leaves.iter().any(|leaf| {
            let path = match &leaf.owner {
                Some(ResourceOwner::Binding(owner)) if owner == binding => path,
                Some(ResourceOwner::LoopElement(owner)) if Some(owner) == child_alias => path,
                Some(ResourceOwner::LoopElement(owner)) if owner == binding => &path[1..],
                _ => return false,
            };
            !path.is_empty() && paths_overlap(path, &leaf.path)
        }) {
            findings.push(SecretUseFinding {
                location: location.clone(),
                kind: SecretUseKind::Reference,
                detail: None,
            });
        }
    }

    fn follow_alias<'a>(&'a self, mut binding: &'a B) -> &'a B {
        let mut seen = HashSet::new();
        while seen.insert(binding) {
            let Some(target) = self.aliases.get(binding).or_else(|| {
                self.module_parameters
                    .get(binding)
                    .and_then(|key| self.module_arguments.get(key))
            }) else {
                break;
            };
            binding = target;
        }
        binding
    }

    fn call_argument(&self, call: &Call<B>, mut index: usize) -> Option<SelectedPath<B>> {
        let mut suffix = Vec::new();
        let mut seen = HashSet::new();
        while seen.insert(index) {
            if let Some(argument) = call.arguments.get(index) {
                let mut selected = argument.clone()?;
                selected.path.extend(suffix);
                return Some(selected);
            }
            let defaults = self.defaults.get(self.follow_alias(&call.callee))?;
            let mut selected = defaults.get(index)?.clone()?;
            selected.path.extend(suffix);
            match selected.root {
                ReadRoot::Binding(_) => return Some(selected),
                ReadRoot::Parameter(previous) => {
                    index = previous;
                    suffix = selected.path;
                }
            }
        }
        None
    }
}

fn paths_overlap(read: &[Selector], secret: &CanonicalSecretPath) -> bool {
    read.iter()
        .zip(&secret.0)
        .all(|(a, b)| a == b || matches!(a, Selector::Dynamic) || matches!(b, Selector::Dynamic))
}

#[derive(Clone, Default)]
struct Context {
    position: bool,
    position_kind: SecretPositionKind,
    spine: Option<SecretLeaf<RelativeBindingName>>,
    owner: Option<ResourceOwner<RelativeBindingName>>,
    function: Option<RelativeBindingName>,
    selected_operand: bool,
    secret_payload: bool,
    provider_payload: bool,
    authorized_provider_payload: bool,
}

#[derive(Clone, Default)]
struct Facts {
    selected: Option<SelectedPath<RelativeBindingName>>,
    literal_collection: bool,
}

struct Collector {
    out: SecretUses,
    facts: HashMap<NodeId, Facts>,
}

impl SecretUses {
    pub(crate) fn collect(expressions: &Expressions) -> Self {
        let mut collector = Collector {
            out: Self::default(),
            facts: HashMap::new(),
        };
        let bindings = expressions
            .authored_definitions()
            .map(|(binding, expression)| (expression.node_id(), binding.clone()))
            .collect::<HashMap<_, _>>();
        for root in expressions.roots() {
            let binding = bindings.get(&root.node_id()).cloned();
            let facts = collector.walk(
                root,
                Context {
                    owner: binding.clone().map(ResourceOwner::Binding),
                    ..Default::default()
                },
            );
            if let (
                Some(binding),
                Some(SelectedPath {
                    root: ReadRoot::Binding(target),
                    path,
                }),
            ) = (binding, facts.selected)
            {
                match path.len() {
                    0 => {
                        collector.out.aliases.insert(binding, target);
                    }
                    1 => {
                        collector.out.child_aliases.insert(binding, target);
                    }
                    _ => {}
                }
            }
        }
        collector.out
    }
}

impl Collector {
    fn walk(&mut self, root: &ExprValue, context: Context) -> Facts {
        // Retained grammar wrappers can be very deep. Ownership traversal uses
        // an explicit postorder stack rather than the Rust call stack.
        let mut pending = vec![(root, context, false)];
        while let Some((node, context, finish)) = pending.pop() {
            if finish {
                let facts = self.finish(node, &context);
                self.facts.insert(node.node_id(), facts);
                continue;
            }
            if self.facts.contains_key(&node.node_id()) {
                continue;
            }
            let children = node.authored_children();
            if matches!(node.authored_kind(), ExprKind::ProviderCall { .. }) {
                self.out.contains_provider_calls = true;
            }
            if matches!(node.authored_kind(), ExprKind::Call(name) if name == "decrypt") {
                self.out.positions.push(SecretUseFinding {
                    location: node.authored_operator_location().clone(),
                    kind: SecretUseKind::LegacyDecrypt,
                    detail: None,
                });
                self.facts.insert(node.node_id(), Facts::default());
                continue;
            }
            if matches!(node.authored_kind(), ExprKind::Function { name, .. } if name == "decrypt")
            {
                self.out.positions.push(SecretUseFinding {
                    location: node.authored_operator_location().clone(),
                    kind: SecretUseKind::ReservedDecrypt,
                    detail: None,
                });
            }
            if matches!(node.authored_kind(), ExprKind::Definition)
                && node.node_id() != root.node_id()
            {
                // Nested Definitions are declaration links. The inventory's
                // discard-let root instead owns its RHS and must be walked.
                let mut facts = children
                    .first()
                    .and_then(|child| self.facts.get(&child.node_id()))
                    .cloned()
                    .unwrap_or_default();
                // A declaration link preserves a handle identity, not literal
                // spelling at the use site. Payload types are checked after judgement.
                facts.literal_collection = false;
                self.record_read(&facts, node, &context);
                self.facts.insert(node.node_id(), facts);
                continue;
            }
            pending.push((node, context.clone(), true));
            if let ExprKind::Function { name, signature } = node.authored_kind() {
                let function = RelativeBindingName::new(name.as_str());
                self.out.parameters.entry(function.clone()).or_default();
                for (index, id) in signature.parameter_nodes.iter().enumerate() {
                    self.facts.insert(
                        *id,
                        Facts {
                            selected: Some(SelectedPath {
                                root: ReadRoot::Parameter(index),
                                path: Vec::new(),
                            }),
                            literal_collection: false,
                        },
                    );
                }
                pending.extend(children.iter().rev().map(|child| {
                    (
                        child,
                        Context {
                            function: Some(function.clone()),
                            position_kind: context.position_kind,
                            ..Default::default()
                        },
                        false,
                    )
                }));
                continue;
            }
            for (index, child) in children.iter().enumerate().rev() {
                let mut next = Context {
                    function: context.function.clone(),
                    position_kind: context.position_kind,
                    secret_payload: context.secret_payload,
                    ..Default::default()
                };
                match node.authored_kind() {
                    ExprKind::Secret => {
                        next.secret_payload = !node.authored_pipe_call();
                        next.provider_payload = children.len() == 1 && !node.authored_pipe_call();
                        next.authorized_provider_payload = context.position;
                    }
                    ExprKind::ProviderCall { .. } => next.secret_payload = false,
                    ExprKind::ConfigurationDeclaration => {
                        next.position_kind = SecretPositionKind::ConfigurationAttribute;
                    }
                    ExprKind::Alias | ExprKind::Parens => {
                        next = context.clone();
                        next.selected_operand = true;
                        if matches!(node.authored_kind(), ExprKind::Parens) {
                            next.provider_payload = false;
                        }
                    }
                    ExprKind::Access(_) | ExprKind::DynamicAccess if index == 0 => {
                        next.selected_operand = true
                    }
                    ExprKind::For { .. } if index == 1 => {
                        if let Some(ResourceOwner::Binding(binding)) = &context.owner {
                            next.owner = Some(ResourceOwner::LoopElement(binding.clone()));
                        }
                    }
                    ExprKind::Resource {
                        provider,
                        resource_type,
                        read,
                    } if child.authored_attribute_value().is_some() => {
                        next.spine = Some(SecretLeaf {
                            owner: context.owner.clone(),
                            resource: node.location().clone(),
                            path: AuthoredSecretPath {
                                provider: provider.clone(),
                                resource_type: resource_type.clone(),
                                kind: if *read {
                                    SchemaKind::DataSource
                                } else {
                                    SchemaKind::Resource
                                },
                                segments: Vec::new(),
                            },
                            location: node.location().clone(),
                        });
                    }
                    ExprKind::Map(_) if context.spine.is_some() => {
                        next.spine = context.spine.clone()
                    }
                    ExprKind::List if context.spine.is_some() => {
                        next.spine = context.spine.clone();
                        next.spine
                            .as_mut()
                            .expect("literal spine")
                            .path
                            .segments
                            .push(AuthoredSelector::Index(index as i64));
                    }
                    ExprKind::Sink { name } if context.spine.is_some() => {
                        if node
                            .authored_attribute_value()
                            .is_some_and(|value| value.node_id() == child.node_id())
                        {
                            next.spine = context.spine.clone();
                            next.spine
                                .as_mut()
                                .expect("literal spine")
                                .path
                                .segments
                                .push(AuthoredSelector::Field {
                                    name: name.transport_identity().to_string(),
                                    is_list: literal_list(child),
                                });
                            next.position = true;
                        }
                    }
                    // Only the final child continues the resource path and binding.
                    ExprKind::Sequence if index + 1 == children.len() => {
                        next.spine = context.spine.clone();
                        next.owner = context.owner.clone();
                    }
                    _ => {}
                }
                pending.push((child, next, false));
            }
        }
        self.facts.get(&root.node_id()).cloned().unwrap_or_default()
    }

    fn finish(&mut self, node: &ExprValue, context: &Context) -> Facts {
        let kind = node.authored_kind();
        let children = node.authored_children();
        let child_facts = children
            .iter()
            .map(|child| {
                self.facts
                    .get(&child.node_id())
                    .cloned()
                    .unwrap_or_default()
            })
            .collect::<Vec<_>>();
        let transparent = matches!(kind, ExprKind::Alias | ExprKind::Parens);
        let mut facts = Facts::default();
        if let ExprKind::Function { name, signature } = kind {
            let defaults = signature
                .default_nodes
                .iter()
                .map(|id| {
                    id.and_then(|id| self.facts.get(&id))
                        .and_then(|facts| facts.selected.clone())
                })
                .collect();
            self.out
                .defaults
                .insert(RelativeBindingName::new(name.as_str()), defaults);
        }
        match kind {
            ExprKind::Binding { binding, .. } => {
                facts.selected = Some(SelectedPath {
                    root: ReadRoot::Binding(binding.clone()),
                    path: Vec::new(),
                })
            }
            ExprKind::Reference {
                binding,
                attribute,
                segments,
                ..
            } => {
                let mut path = vec![Selector::Key(attribute.clone())];
                path.extend(segments.iter().map(Selector::from_segment));
                facts.selected = Some(SelectedPath {
                    root: ReadRoot::Binding(binding.clone()),
                    path,
                });
            }
            ExprKind::Access(segment) => {
                facts.selected = child_facts.first().and_then(|fact| fact.selected.clone());
                if let Some(selected) = &mut facts.selected {
                    selected.path.push(Selector::from_segment(segment));
                }
            }
            ExprKind::DynamicAccess => {
                facts.selected = child_facts.first().and_then(|fact| fact.selected.clone());
                if let Some(selected) = &mut facts.selected {
                    selected.path.push(Selector::Dynamic);
                }
            }
            ExprKind::Wait => {
                // A wait retains its target handle. Its authored conditions
                // are checked normally; no condition is evaluated here.
                facts.selected = child_facts.first().and_then(|fact| fact.selected.clone());
            }
            ExprKind::Map(_) | ExprKind::List => facts.literal_collection = true,
            _ if transparent => facts = child_facts.first().cloned().unwrap_or_default(),
            ExprKind::Declaration if children.len() == 1 => {
                facts.selected = child_facts[0].selected.clone()
            }
            _ => {}
        }
        if let ExprKind::ProviderCall { instance, function } = kind {
            let name = format!("{instance}.{function}");
            if !context.provider_payload {
                let message = if context.secret_payload {
                    format!(
                        "secret() must contain {name}(...) as its whole value; the decrypted value cannot be combined with other expressions. Encrypt the complete value instead."
                    )
                } else {
                    format!("{name}() returns a secret value; write it as secret({name}(...))")
                };
                self.out.positions.push(SecretUseFinding::provider_function(
                    node.location().clone(),
                    message,
                ));
            } else if context.authorized_provider_payload {
                self.out.provider_calls.insert(node.node_id());
            }
        }
        let intrinsic = matches!(kind, ExprKind::Secret);
        if intrinsic {
            if !context.position {
                self.out.positions.push(SecretUseFinding {
                    location: node.authored_operator_location().clone(),
                    kind: SecretUseKind::Position(context.position_kind),
                    detail: None,
                });
            } else if let Some(mut leaf) = context.spine.clone() {
                // Position authority does not certify the payload's type.
                // Retain the static collection finding while allowing parsing
                // in phases that do not demand resource values yet.
                if child_facts.iter().any(|facts| facts.literal_collection) {
                    self.out.positions.push(SecretUseFinding {
                        location: node.authored_operator_location().clone(),
                        kind: SecretUseKind::Position(SecretPositionKind::CollectionPayload),
                        detail: None,
                    });
                }
                if let Some(payload) = children.first() {
                    self.out
                        .payloads
                        .push((payload.node_id(), node.authored_operator_location().clone()));
                }
                self.out.allowed.push(AllowedSecretPosition {
                    location: node.location().clone(),
                });
                leaf.location = node.authored_operator_location().clone();
                self.out.leaves.push(leaf);
            }
        } else if let ExprKind::Call(name) = kind {
            self.out.calls.push(Call {
                caller: context.function.clone(),
                callee: RelativeBindingName::new(name.as_str()),
                arguments: child_facts
                    .iter()
                    .map(|facts| facts.selected.clone())
                    .collect(),
                location: node.location().clone(),
            });
        }
        if let ExprKind::ModuleCall { call } = kind {
            for (name, id) in node.authored_module_arguments() {
                if let Some(Facts {
                    selected:
                        Some(SelectedPath {
                            root: ReadRoot::Binding(target),
                            path,
                        }),
                    ..
                }) = self.facts.get(id)
                    && path.is_empty()
                {
                    self.out
                        .pending_module_arguments
                        .push(PendingModuleArgument {
                            call: call.as_ref().clone(),
                            name: name.clone(),
                            target: target.clone(),
                        });
                }
            }
        }
        if let Some(name) = node.authored_module_output()
            && let Some(SelectedPath {
                root: ReadRoot::Binding(target),
                path,
            }) = &facts.selected
            && path.is_empty()
        {
            self.out.module_outputs.insert(
                ModuleOutputKey {
                    instance: None,
                    name: name.to_string(),
                },
                target.clone(),
            );
        }
        if !matches!(kind, ExprKind::Declaration) {
            self.record_read(&facts, node, context);
        }
        facts
    }

    fn record_read(&mut self, facts: &Facts, node: &ExprValue, context: &Context) {
        if context.selected_operand {
            return;
        }
        let Some(selected) = &facts.selected else {
            return;
        };
        match &selected.root {
            ReadRoot::Binding(_) => self.out.reads.push(Read {
                selected: selected.clone(),
                location: node.location().clone(),
            }),
            ReadRoot::Parameter(index) => {
                if let Some(function) = &context.function {
                    self.out
                        .parameters
                        .entry(function.clone())
                        .or_default()
                        .insert((*index, selected.path.clone()));
                }
            }
        }
    }
}

fn literal_list(mut node: &ExprValue) -> bool {
    while matches!(node.authored_kind(), ExprKind::Alias | ExprKind::Parens)
        && let Some(child) = node.authored_children().first()
    {
        node = child;
    }
    matches!(node.authored_kind(), ExprKind::List)
}

#[cfg(test)]
#[path = "secret_uses_tests.rs"]
mod tests;
