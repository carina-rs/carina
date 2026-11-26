//! Authored secret positions and reads. This analysis never inspects projections,
//! evaluates expressions, or invokes an intrinsic (including the decryptor).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::parser::{
    DeclarationLocation,
    retained::{ExprKind, ExprValue, ExpressionReport, Expressions, NodeId},
};
use crate::resource::{BindingAddress, PathSegment, RelativeBindingName};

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
                "secret() and decrypt() are allowed only as complete attribute or literal field values; their payload cannot be a map or list."
            }
            Self::SecretReference => {
                "Cannot read an attribute or leaf containing secret() or decrypt(); move the public part into a let and use it from there."
            }
        }
    }
}

/// Diagnostics carry only authored locations and a code, never expression values.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SecretUseFinding {
    location: DeclarationLocation,
    code: SecretUseCode,
}

impl SecretUseFinding {
    pub fn location(&self) -> &DeclarationLocation {
        &self.location
    }

    pub fn code(&self) -> &'static str {
        self.code.code()
    }

    pub fn message(&self) -> &'static str {
        self.code.message()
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
struct SecretLeaf<B> {
    binding: Option<B>,
    resource: DeclarationLocation,
    path: Vec<Selector>,
    location: DeclarationLocation,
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
    leaves: Vec<SecretLeaf<B>>,
    reads: Vec<Read<B>>,
    parameters: BTreeMap<B, ParameterReads>,
    defaults: BTreeMap<B, Vec<Option<SelectedPath<B>>>>,
    calls: Vec<Call<B>>,
    aliases: BTreeMap<B, B>,
    // Output selectors occupy a separate namespace from module-local lets.
    module_outputs: BTreeMap<ModuleOutputKey<B>, B>,
}

impl<B: BindingAddress> Default for SecretUses<B> {
    fn default() -> Self {
        Self {
            positions: Vec::new(),
            allowed: Vec::new(),
            payloads: Vec::new(),
            leaves: Vec::new(),
            reads: Vec::new(),
            parameters: BTreeMap::new(),
            defaults: BTreeMap::new(),
            calls: Vec::new(),
            aliases: BTreeMap::new(),
            module_outputs: BTreeMap::new(),
        }
    }
}

impl<B: BindingAddress> SecretUses<B> {
    pub(crate) fn extend(&mut self, other: Self) {
        self.positions.extend(other.positions);
        self.allowed.extend(other.allowed);
        self.payloads.extend(other.payloads);
        self.leaves.extend(other.leaves);
        self.reads.extend(other.reads);
        for (function, reads) in other.parameters {
            self.parameters.entry(function).or_default().extend(reads);
        }
        self.defaults.extend(other.defaults);
        self.calls.extend(other.calls);
        self.aliases.extend(other.aliases);
        self.module_outputs.extend(other.module_outputs);
    }

    pub(crate) fn map_bindings<C: BindingAddress>(
        self,
        map: &mut impl FnMut(B) -> C,
    ) -> SecretUses<C> {
        SecretUses {
            positions: self.positions,
            allowed: self.allowed,
            payloads: self.payloads,
            leaves: self
                .leaves
                .into_iter()
                .map(|leaf| SecretLeaf {
                    binding: leaf.binding.map(&mut *map),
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

    pub(crate) fn judge(&self, types: Option<&ExpressionReport<B>>) -> SecretUseReport {
        let mut summaries = self.parameters.clone();
        // The language rejects recursive functions. Ignore cyclic forwarding
        // edges in recovery inventories too, so malformed syntax cannot grow
        // selectors forever. No evaluation or activation/depth budget is used.
        let cyclic = |caller: &B, callee: &B| {
            let mut pending = vec![self.follow_alias(callee)];
            let mut seen = HashSet::new();
            while let Some(function) = pending.pop() {
                if function == caller {
                    return true;
                }
                if seen.insert(function) {
                    pending.extend(
                        self.calls
                            .iter()
                            .filter(|call| call.caller.as_ref() == Some(function))
                            .map(|call| self.follow_alias(&call.callee)),
                    );
                }
            }
            false
        };
        let edges = self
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
                let Some(callee) = summaries.get(self.follow_alias(&call.callee)).cloned() else {
                    continue;
                };
                for (index, path) in callee {
                    let Some(argument) = self.call_argument(call, index) else {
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
        let mut findings = self.positions.clone();
        if let Some(types) = types {
            let collections = types.collection_node_ids();
            findings.extend(
                self.payloads
                    .iter()
                    .filter(|(id, _)| collections.contains(id))
                    .map(|(_, location)| SecretUseFinding {
                        location: location.clone(),
                        code: SecretUseCode::SecretPosition,
                    }),
            );
        }
        for read in &self.reads {
            self.check_read(&read.selected, &read.location, &mut findings);
        }
        for call in &self.calls {
            let Some(reads) = summaries.get(self.follow_alias(&call.callee)) else {
                continue;
            };
            for (index, path) in reads {
                let Some(mut selected) = self.call_argument(call, *index) else {
                    continue;
                };
                selected.path.extend(path.iter().cloned());
                self.check_read(&selected, &call.location, &mut findings);
            }
        }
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
        SecretUseReport { findings }
    }

    fn check_read(
        &self,
        selected: &SelectedPath<B>,
        location: &DeclarationLocation,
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
        if self
            .leaves
            .iter()
            .any(|leaf| leaf.binding.as_ref() == Some(binding) && paths_overlap(path, &leaf.path))
        {
            findings.push(SecretUseFinding {
                location: location.clone(),
                code: SecretUseCode::SecretReference,
            });
        }
    }

    fn follow_alias<'a>(&'a self, mut binding: &'a B) -> &'a B {
        let mut seen = HashSet::new();
        while seen.insert(binding) {
            let Some(target) = self.aliases.get(binding) else {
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

fn paths_overlap(read: &[Selector], secret: &[Selector]) -> bool {
    read.iter()
        .zip(secret)
        .all(|(a, b)| a == b || matches!(a, Selector::Dynamic) || matches!(b, Selector::Dynamic))
}

#[derive(Clone, Default)]
struct Context {
    position: bool,
    spine: Option<SecretLeaf<RelativeBindingName>>,
    binding: Option<RelativeBindingName>,
    function: Option<RelativeBindingName>,
    selected_operand: bool,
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
                    binding: binding.clone(),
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
                && path.is_empty()
            {
                collector.out.aliases.insert(binding, target);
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
                    ..Default::default()
                };
                match node.authored_kind() {
                    ExprKind::Alias | ExprKind::Parens => {
                        next = context.clone();
                        next.selected_operand = true;
                    }
                    ExprKind::Access(_) | ExprKind::DynamicAccess if index == 0 => {
                        next.selected_operand = true
                    }
                    ExprKind::Resource { .. } if child.authored_attribute_value().is_some() => {
                        next.spine = Some(SecretLeaf {
                            binding: context.binding.clone(),
                            resource: node.location().clone(),
                            path: Vec::new(),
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
                            .push(Selector::Index(index as i64));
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
                                .push(Selector::Key(name.transport_identity().to_string()));
                            next.position = true;
                        }
                    }
                    // Lowered block syntax contains a sequence of locals and a
                    // final literal record. Only that record continues the spine.
                    ExprKind::Sequence
                        if context.spine.is_some() && index + 1 == children.len() =>
                    {
                        next.spine = context.spine.clone()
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
        let intrinsic = matches!(kind, ExprKind::Secret)
            || matches!(kind, ExprKind::Call(name) if name == "decrypt");
        if intrinsic {
            if !context.position {
                self.out.positions.push(SecretUseFinding {
                    location: node.authored_operator_location().clone(),
                    code: SecretUseCode::SecretPosition,
                });
            } else if let Some(mut leaf) = context.spine.clone() {
                // Position authority does not certify the payload's type.
                // Retain the static collection finding while allowing parsing
                // in phases that do not demand resource values yet.
                if child_facts.iter().any(|facts| facts.literal_collection) {
                    self.out.positions.push(SecretUseFinding {
                        location: node.authored_operator_location().clone(),
                        code: SecretUseCode::SecretPosition,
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
        if matches!(kind, ExprKind::ModuleCall)
            && let Some(instance) = &context.binding
        {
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
                    self.out.aliases.insert(
                        RelativeBindingName::new(format!("{}.{name}", instance.as_str())),
                        target.clone(),
                    );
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

#[cfg(test)]
#[path = "secret_uses_tests.rs"]
mod tests;
