//! Plan - Collection of Effects
//!
//! A Plan is an ordered list of Effects to be executed.
//! No side effects occur until the Plan is applied.

// Admission and Plan own the only conversion between compiled endpoints and
// their private scheduling projection. Executors cannot detach that projection.
#[path = "replacement.rs"]
pub mod replacement;

use crate::resource::ResolvedDependencies;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::effect::{
    ChangedCreateOnly, DeferredReplaceDelete, DeletedInstanceKey, Effect, EffectGeneration,
    EffectWithSource, MoveAuthority, UnresolvedSavedEffect,
};
use crate::hint::ProjectCommand;
use crate::module_resolver::ModuleConstraintDiagnostic;
use crate::non_empty::NonEmptyVec;
use crate::provider::{
    AppliedIdentifier, InFlightCreate, IssuedNames, Timestamp, UnknownCreateOutcome,
};
use crate::replacement::{CheckedReplacement, ReplacementInputs, ReplacementScheduling};
use crate::resolved_graph::WaitSchedulerId;
#[cfg(test)]
use crate::resource::Directives;
pub use crate::resource::PreventDestroySource;
use crate::resource::{
    AbsoluteBindingAddress, DeposedKey, NoPlaceholder, PlanValueKind, ResolvedResource,
    ResolvedResourceId, ResourceId, SnapshotLeaf, SnapshotValue, UnidentifiedState, Value,
};
pub use crate::resource::{ModuleSource, SavedModuleSource};

const SCHEMA_DEFAULT_PREVENT_DESTROY_OPT_OUT: &str =
    "; to allow this, write `directives { prevent_destroy = false }`";

/// Error detected while constructing a plan.
///
/// Rendering requires the project directory because some variants contain a
/// project-scoped recovery command:
///
/// ```compile_fail,E0599
/// use carina_core::{plan::PlanError, provider::UnknownCreateOutcome};
///
/// fn render_without_project(unknown: &UnknownCreateOutcome) {
///     let error = PlanError::create_outcome_unknown(unknown);
///     let _ = error.to_string();
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanError {
    /// The resource that triggered the error.
    pub resource_id: ResourceId,
    /// Structured reason for the plan-construction failure.
    pub kind: PlanErrorKind,
}

#[derive(Debug, thiserror::Error)]
pub enum PlanAdmissionError {
    #[error(transparent)]
    Replacement(#[from] crate::replacement::ReplacementAdmissionError),
    #[error(transparent)]
    DeleteCycles(#[from] crate::delete_cycle::DeleteCycles),
    #[error(transparent)]
    KeptDeleteCycles(#[from] crate::delete_cycle::KeptDeleteCycles),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AttributeRemovalRestriction {
    CreateOnly,
    NonRemovable,
}

/// One previously authored input whose omission is rejected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RejectedAttributeRemoval {
    attribute: String,
    restriction: AttributeRemovalRestriction,
}

impl RejectedAttributeRemoval {
    pub(crate) fn new(attribute: String, restriction: AttributeRemovalRestriction) -> Self {
        Self {
            attribute,
            restriction,
        }
    }

    pub fn attribute(&self) -> &str {
        &self.attribute
    }

    pub fn restriction(&self) -> AttributeRemovalRestriction {
        self.restriction
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    try_from = "Vec<RejectedAttributeRemoval>",
    into = "Vec<RejectedAttributeRemoval>"
)]
struct RejectedAttributeRemovals(NonEmptyVec<RejectedAttributeRemoval>);

impl RejectedAttributeRemovals {
    fn new(mut removals: Vec<RejectedAttributeRemoval>) -> Option<Self> {
        removals.sort_by(|left, right| left.attribute.cmp(&right.attribute));
        NonEmptyVec::from_vec(removals).map(Self)
    }
}

impl TryFrom<Vec<RejectedAttributeRemoval>> for RejectedAttributeRemovals {
    type Error = &'static str;

    fn try_from(removals: Vec<RejectedAttributeRemoval>) -> Result<Self, Self::Error> {
        Self::new(removals)
            .ok_or("Attribute removal errors require at least one rejected attribute")
    }
}

impl From<RejectedAttributeRemovals> for Vec<RejectedAttributeRemoval> {
    fn from(removals: RejectedAttributeRemovals) -> Self {
        removals.0.into_vec()
    }
}

/// All previously authored top-level inputs that cannot be omitted from an update.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttributeRemovalError {
    resource_id: Box<ResourceId>,
    removals: RejectedAttributeRemovals,
}

impl AttributeRemovalError {
    pub(crate) fn new(
        resource_id: &ResourceId,
        removals: Vec<RejectedAttributeRemoval>,
    ) -> Option<Self> {
        RejectedAttributeRemovals::new(removals).map(|removals| Self {
            resource_id: Box::new(resource_id.clone()),
            removals,
        })
    }

    pub fn resource_id(&self) -> &ResourceId {
        &self.resource_id
    }

    pub fn removals(&self) -> &[RejectedAttributeRemoval] {
        self.removals.0.as_slice()
    }
}

impl std::fmt::Display for AttributeRemovalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut text = crate::provider_text::DiagnosticTextBuilder::default();
        text.push_inline_str(&format!("{}: cannot remove attribute", self.resource_id));
        text.push_str(if self.removals().len() == 1 {
            " "
        } else {
            "s: "
        });
        write!(f, "{}", text.finish())?;
        for (index, removal) in self.removals().iter().enumerate() {
            if index > 0 {
                write!(f, "; ")?;
            }
            let mut text = crate::provider_text::DiagnosticTextBuilder::default();
            text.push_inline_str(&format!("'{}'", removal.attribute));
            text.push_str(match removal.restriction {
                AttributeRemovalRestriction::CreateOnly => {
                    ": it is create-only; put the line back, or the resource must be replaced"
                }
                AttributeRemovalRestriction::NonRemovable => {
                    ": it is non-removable; put the line back"
                }
            });
            write!(f, "{}", text.finish())?;
        }
        Ok(())
    }
}

impl std::error::Error for AttributeRemovalError {}

impl From<AttributeRemovalError> for PlanError {
    fn from(error: AttributeRemovalError) -> Self {
        Self::new(
            error.resource_id().clone(),
            PlanErrorKind::AttributeRemoval(error),
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PreventDestroyAction {
    Replace,
    Delete,
    DeleteRemovedFromConfiguration,
    CascadeReplace,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, Serialize, Deserialize)]
#[error(
    "no schema registered for resource type '{resource_type}'; cannot plan create_before_destroy"
)]
pub struct SchemaNotRegisteredError {
    pub resource_type: String,
    /// The binding name (let-bound) or resolver identity (anonymous)
    /// of the resource that triggered the CBD path. For diagnostics only.
    pub resource_identity: String,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, Serialize, Deserialize)]
#[error(
    "resource type '{resource_type}' does not support create_before_destroy: the replacement cannot coexist with the original"
)]
pub struct ReplacementCannotCoexistError {
    pub resource_type: String,
    /// The binding name (let-bound) or resolver identity (anonymous)
    /// of the resource that triggered the CBD path. For diagnostics only.
    pub resource_identity: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnchangedUniqueNameError {
    pub attribute: String,
    pub value: String,
}

impl std::fmt::Display for UnchangedUniqueNameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut text = crate::provider_text::DiagnosticTextBuilder::default();
        self.push_conflict(&mut text);
        write!(f, "{}", text.finish())
    }
}

impl std::error::Error for UnchangedUniqueNameError {}

/// A consumer still reads a producer's prior value at the provider, but its desired
/// value now comes through waits on that producer. A destroy-before-create
/// replacement cannot both update the consumer before deletion and run its waits
/// after creation, so the consumer change and replacement need separate applies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PriorValueNowThroughWaitError {
    pub resource: ResolvedResourceId,
    pub consumer: ResolvedResourceId,
    pub waits: BTreeSet<AbsoluteBindingAddress>,
}

impl PriorValueNowThroughWaitError {
    fn push_waits(&self, text: &mut crate::provider_text::DiagnosticTextBuilder) {
        for (index, binding) in self.waits.iter().enumerate() {
            if index != 0 {
                text.push_str(if index + 1 == self.waits.len() {
                    " and "
                } else {
                    ", "
                });
            }
            text.push_str("`");
            text.push_inline_str(binding.as_str());
            text.push_str("`");
        }
    }
}

impl std::fmt::Display for PriorValueNowThroughWaitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut text = crate::provider_text::DiagnosticTextBuilder::default();
        let consumer = self.consumer.to_string();
        let resource = self.resource.to_string();
        text.push_inline_str(&consumer);
        text.push_str(" currently reads the value of ");
        text.push_inline_str(&resource);
        text.push_str(", and this change\n  replaces ");
        text.push_inline_str(&resource);
        text.push_str(" (destroy before create) while making ");
        text.push_inline_str(&consumer);
        text.push_str("\n  read ");
        self.push_waits(&mut text);
        text.push_str(if self.waits.len() == 1 {
            ", which waits on "
        } else {
            ", which wait on "
        });
        text.push_inline_str(&resource);
        text.push_str(". These cannot be ordered in one apply:\n  ");
        text.push_inline_str(&consumer);
        text.push_str(" must be updated before the old ");
        text.push_inline_str(&resource);
        text.push_str(" is deleted, but\n  it can read ");
        self.push_waits(&mut text);
        text.push_str(" only after the new ");
        text.push_inline_str(&resource);
        text.push_str(" is created.\n  Apply this in two steps:\n    1. Apply the change to ");
        text.push_inline_str(&consumer);
        text.push_str(" first, without replacing ");
        text.push_inline_str(&resource);
        text.push_str(".\n    2. Then apply the replacement of ");
        text.push_inline_str(&resource);
        text.push_str(".");
        write!(f, "{}", text.finish())
    }
}

impl std::error::Error for PriorValueNowThroughWaitError {}

impl UnchangedUniqueNameError {
    fn push_conflict(&self, text: &mut crate::provider_text::DiagnosticTextBuilder) {
        let prefix = format!("{}-", self.value);
        text.push_str(&format!(
            "its {attribute:?} = {value:?} is unique and the new\n  resource cannot be created with the same name while the old one still exists.\n  Write the name as a prefix so that each replacement gets a new name:\n      {attribute}_prefix = {prefix:?}\n  or change {attribute:?} in this same change.",
            attribute = self.attribute,
            value = self.value,
        ));
    }

    fn fmt_replacement(
        &self,
        f: &mut std::fmt::Formatter<'_>,
        dependents: Option<&crate::replacement::Dependents>,
        project_dir: &Path,
    ) -> std::fmt::Result {
        let mut text = crate::provider_text::DiagnosticTextBuilder::default();
        text.push_str("must be replaced before it is deleted (create before destroy),\n  because ");
        match dependents {
            Some(dependents) => dependents.push_references(&mut text),
            None => text.push_str("create_before_destroy = true is set"),
        }
        text.push_str("; but ");
        self.push_conflict(&mut text);
        if let Some(dependents) = dependents {
            dependents.push_prior_not_recorded_hints(&mut text, project_dir);
        }
        write!(f, "{}", text.finish())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, Serialize, Deserialize)]
pub enum CreateBeforeDestroyError {
    #[error(transparent)]
    UnchangedUniqueName(#[from] UnchangedUniqueNameError),
    #[error(transparent)]
    SchemaNotRegistered(#[from] SchemaNotRegisteredError),
    #[error(transparent)]
    ReplacementCannotCoexist(#[from] ReplacementCannotCoexistError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportDeleteReason {
    OldGeneration,
    NoLongerInConfiguration,
    Replaced,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum PlanErrorKind {
    AttributeRemoval(AttributeRemovalError),
    /// Run-local reader evidence must never enter a saved plan or state file.
    #[serde(skip)]
    RemovedResourceStillUsed(crate::live_readers::RemovedResourceUse),
    #[serde(skip)]
    DeleteCycle(crate::delete_cycle::DeleteCycle),
    #[serde(skip)]
    KeptDeleteCycle(crate::delete_cycle::KeptDeleteCycle),
    #[serde(skip)]
    KeptObjectNameConflict(crate::live_readers::KeptObject, CreateBeforeDestroyError),
    #[serde(skip)]
    SavedObjectStillUsed(crate::live_readers::KeptObject),
    #[serde(skip)]
    ForgottenObjectNoLongerUsed,
    /// Runtime-only rejection of a damaged saved plan; regenerate the plan.
    #[serde(skip)]
    MissingDeleteSnapshot,
    InputRule {
        path: String,
        code: String,
        /// Sanitized, bounded requirement, including its original truncation marker.
        reason: crate::provider_text::DiagnosticText,
        context: crate::input_rules::InputWriteContext,
    },
    PreventDestroy {
        action: PreventDestroyAction,
        source: PreventDestroySource,
    },
    /// Additive protection from a declaration that cannot claim the persisted row.
    DeclaredPreventDestroy(Box<crate::row_protection::DeclaredProtection>),
    SchemaNotRegistered(SchemaNotRegisteredError),
    ReplacementCannotCoexist(ReplacementCannotCoexistError),
    UnchangedUniqueName(UnchangedUniqueNameError),
    /// A referenced producer cannot coexist with its old generation, but a
    /// managed or deferred dependent requires its replacement first.
    CreateBeforeDestroyRequiredByDependent {
        dependents: crate::replacement::Dependents,
        cause: CreateBeforeDestroyError,
    },
    PriorValueNowThroughWait(PriorValueNowThroughWaitError),
    /// An existing state row cannot safely be mutated because it has no
    /// provider identifier.
    MissingProviderIdentifier,
    /// An unfinished create is no longer present in configuration and cannot
    /// be resumed or safely deleted without its request.
    CreateInFlightOrphan,
    /// Destroy cannot delete an unfinished create; apply can try to resume it.
    DestroyCreateInFlight,
    /// The create may have reached the cloud or been recorded but never sent;
    /// its outcome is unknown.
    CreateOutcomeUnknown(UnknownCreateRecovery),
    /// An authored `moved` block re-addressed an unusable stored row.
    #[serde(skip)]
    UnusableMoveSource(UnusableMoveSource),
    /// Desired provider routing no longer matches the route that issued the
    /// persisted create.
    ResumeCreateRoutingMismatch {
        persisted: ResourceId,
    },
    /// An import cannot identify a provider resource with an empty string.
    InvalidImportProviderIdentifier,
    /// An executed import would adopt an object that this same plan destroys.
    #[serde(skip)]
    ImportObjectDeleted {
        identifier: crate::resource::SecretDiagnosticError<AppliedIdentifier>,
        owner: Box<ResolvedResourceId>,
        reason: ImportDeleteReason,
    },
    /// A historical replacement generation cannot be destroyed because its
    /// persisted provider identifier is empty.
    MissingDeposedProviderIdentifier {
        key: DeposedKey,
        /// A healthy current generation that will also leave state when the
        /// `removed` block is applied and therefore needs a subsequent import.
        current_identifier: Option<AppliedIdentifier>,
    },
    WaitTargetMissing {
        wait_binding: String,
        target: String,
    },
    WaitTargetIsDataSource {
        wait_binding: String,
        target: String,
    },
    WaitPredicateInvalid {
        wait_binding: String,
        reason: crate::provider_text::DiagnosticText,
    },
    /// A schema value constraint failed after one or more authored
    /// references became known.
    ResolvedValueConstraint {
        /// Top-level resource attributes implicated by the failure.
        attributes: Vec<String>,
        /// Authored reference paths that supplied the newly known values.
        origins: Vec<String>,
        /// Schema or provider-validator diagnostic.
        message: crate::provider_text::DiagnosticText,
    },
    /// Runtime-only classifier evidence cannot be written into a saved plan.
    #[serde(skip)]
    Knowledge {
        attribute: String,
        error: Box<crate::resource::knowledge::KnowledgeError>,
    },
    /// Resolving a transient constraint candidate must retain typed failures.
    #[serde(skip)]
    ValueResolution {
        attribute: String,
        error: Box<crate::resolver::ResolutionError>,
    },
    /// An update would have to resend an ignored write-only value that the
    /// provider cannot return on read.
    IgnoredWriteOnlyValueUnavailable {
        attribute: String,
        path: String,
    },
    /// A module argument constraint failed after its inputs became known.
    ModuleConstraint(ModuleConstraintDiagnostic),
    UnavailableSecret(crate::resource::UnavailableSecretError),
}

/// Read-only recovery evidence from a row re-addressed by a `moved` block.
#[derive(Debug, Clone, PartialEq)]
pub struct UnusableMoveSource {
    from: Box<ResourceId>,
    to: Box<ResourceId>,
    state: UnusableMoveSourceState,
}

impl UnusableMoveSource {
    pub fn from(&self) -> &ResourceId {
        &self.from
    }

    pub fn to(&self) -> &ResourceId {
        &self.to
    }

    pub fn state(&self) -> &UnusableMoveSourceState {
        &self.state
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum UnusableMoveSourceState {
    MissingIdentifier,
    CreateInFlight,
    CreateOutcomeUnknown(UnknownCreateRecovery),
}

/// Read-only recovery details retained from an outcome-unknown create.
/// Saved plans keep the same resource and issued-name encoding.
///
/// ```compile_fail,E0451
/// use carina_core::{plan::UnknownCreateRecovery, provider::IssuedNames, resource::ResourceId};
/// fn forge(resource: ResourceId) -> UnknownCreateRecovery {
///     UnknownCreateRecovery { resource, issued_names: IssuedNames::NotRecorded }
/// }
/// ```
///
/// ```compile_fail,E0616
/// use carina_core::{plan::UnknownCreateRecovery, provider::IssuedNames};
/// fn replace(recovery: &mut UnknownCreateRecovery) {
///     recovery.issued_names = IssuedNames::NotRecorded;
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UnknownCreateRecovery {
    resource: ResourceId,
    #[serde(
        default = "crate::provider::issued_names_not_recorded",
        skip_serializing_if = "IssuedNames::is_not_recorded"
    )]
    issued_names: IssuedNames,
}

impl UnknownCreateRecovery {
    pub fn resource(&self) -> &ResourceId {
        &self.resource
    }

    pub fn issued_names(&self) -> &IssuedNames {
        &self.issued_names
    }
}

/// The sole resolution seam for a resource that is confirmed absent after an
/// outcome-unknown create.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CreateOutcomeUnknownAbsentResolution {
    StateForget,
}

pub const fn create_outcome_unknown_absent_resolution() -> CreateOutcomeUnknownAbsentResolution {
    CreateOutcomeUnknownAbsentResolution::StateForget
}

impl CreateOutcomeUnknownAbsentResolution {
    fn hint(self, resource: &ResourceId, project_dir: &Path) -> String {
        match self {
            Self::StateForget => {
                let resource_type = resource.display_type().to_string();
                let identity = resource.identity_display().to_string();
                ProjectCommand::new("state forget", project_dir)
                    .with_argument(&resource_type)
                    .with_argument(&identity)
                    .to_string()
            }
        }
    }
}

pub(crate) const REMOVED_OLD_GENERATION_CLEANUP: &str =
    "which also deletes any old generation left by an unfinished replacement";

pub(crate) fn state_block_address(resource: &ResourceId) -> String {
    let identity =
        crate::parser::display_double_quoted_literal_part(&resource.identity_display().to_string());
    format!("{} \"{identity}\"", resource.display_type())
}

fn fmt_issued_names(
    f: &mut std::fmt::Formatter<'_>,
    issued_names: &IssuedNames,
) -> std::fmt::Result {
    if let IssuedNames::Recorded(names) = issued_names {
        let names = names.attributes();
        for key in names.keys() {
            let Some(value) = names.get(key) else {
                continue;
            };
            let rendered = match &value {
                Value::Concrete(crate::resource::ConcreteValue::String(value)) => format!(
                    "\"{}\"",
                    crate::parser::display_double_quoted_literal_part(value.expose_plaintext()),
                ),
                _ => crate::value::render_value(&value).to_string(),
            };
            write!(
                f,
                "; sent {} = {rendered}",
                crate::value::RenderedKey::from_raw(key)
            )?;
        }
    }
    Ok(())
}

fn fmt_released_reader_advice(
    f: &mut std::fmt::Formatter<'_>,
    resource_id: &ResourceId,
    dependents: &crate::replacement::Dependents,
) -> std::fmt::Result {
    for advice in dependents.released_reader_advice() {
        let paths = advice
            .ignored_paths
            .iter()
            .map(|path| format!("`{path}`"))
            .collect::<Vec<_>>()
            .join(", ");
        let (value, reference, verb, check) = if advice.ignored_paths.len() == 1 {
            ("value", "reference", "is", "Check that value first: if it")
        } else {
            (
                "values",
                "references",
                "are",
                "Check those values first: if one",
            )
        };
        let ignored = if advice.ignored_paths.len() == 1 {
            paths.as_str()
        } else {
            "they"
        };
        f.write_str("\n  ")?;
        for sentence in [
            format!(
                "If `{}` no longer uses `{resource_id}`, write the {value} that the real resource has at {paths} \
                 instead of the {reference}, and apply.",
                advice.reader,
            ),
            format!(
                " {check} is still a value of `{resource_id}`, such as its identifier, \
                 even in another spelling, do not write it, because the apply would then delete a resource that is in use."
            ),
            format!(" The {value} {verb} not sent, because {ignored} {verb} in `ignore_changes`."),
            format!(" You can write the {reference} again after the apply."),
        ] {
            let mut text = crate::provider_text::DiagnosticTextBuilder::default();
            text.push_inline_str(&sentence);
            write!(f, "{}", text.finish())?;
        }
    }
    Ok(())
}

fn fmt_removed_resource_use(
    f: &mut std::fmt::Formatter<'_>,
    usage: &crate::live_readers::RemovedResourceUse,
    project_dir: &Path,
) -> std::fmt::Result {
    use crate::live_readers::LiveReaderUsage;
    let removed = &usage.removed;
    let removed_block = state_block_address(removed.as_inner());
    let apply = ProjectCommand::new("apply", project_dir);
    let unfinished = usage
        .readers
        .iter()
        .filter(|reader| matches!(&reader.usage, LiveReaderUsage::UnfinishedCreate))
        .collect::<Vec<_>>();
    if usage.deferred_for {
        write!(
            f,
            "`{removed}` belongs to a `for` whose list is known only during apply, so Carina cannot tell whether this resource will remain; {} cannot be deleted because other resources still use it:",
            if usage.old { "its old object" } else { "it" },
        )?;
    } else if usage.old {
        write!(
            f,
            "the old object of `{removed}` cannot be deleted because other resources still use it, but its definition was removed:"
        )?;
    } else {
        write!(
            f,
            "`{removed}` was removed from the configuration, but other resources still use it, so it cannot be deleted:"
        )?;
    }
    for reader in &usage.readers {
        let id = &reader.resource_id;
        match &reader.usage {
            LiveReaderUsage::UnfinishedCreate => {
                write!(
                    f,
                    "\n  - the create of `{id}` is unfinished and may have used it."
                )?;
            }
            LiveReaderUsage::Ignored { paths } => {
                write!(f, "\n  - `{id}` still uses it through ")?;
                for (index, path) in paths.iter().enumerate() {
                    if index > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "`{}`", path.path)?;
                }
                f.write_str(if paths.len() == 1 {
                    ", which is in `ignore_changes`, so this apply would not change it."
                } else {
                    ", which are in `ignore_changes`, so this apply would not change them."
                })?;
            }
            LiveReaderUsage::KeptObject { .. } => {
                write!(f, "\n  - {}.", reader.reason())?;
            }
        }
    }
    if usage.deferred_for {
        write!(
            f,
            "\nTo continue, do one of these:\n  - restore the previous list of the `for` containing `{removed}`."
        )?;
    } else {
        write!(
            f,
            "\nTo continue, do one of these:\n  - restore the definition of `{removed}`."
        )?;
    }
    if !unfinished.is_empty() {
        let creates = if unfinished.len() == 1 {
            "create until it finishes"
        } else {
            "creates until they finish"
        };
        write!(
            f,
            " Then run `{apply}` to resume the unfinished {creates}, and make this change again."
        )?;
    }
    let mut readable_paths = false;
    let mut write_only_paths = false;
    for reader in &usage.readers {
        if let LiveReaderUsage::Ignored { paths } = &reader.usage {
            for path in paths {
                if path.write_only {
                    write_only_paths = true;
                } else {
                    f.write_str(if readable_paths { ", " } else { "\n  - take " })?;
                    write!(f, "`{}` of `{}`", path.path, reader.resource_id)?;
                    readable_paths = true;
                }
            }
        }
    }
    if readable_paths {
        write!(
            f,
            " out of `ignore_changes` and run `{apply}`. This sets the configured values, or replaces the affected resources, so first check that no other tool manages those values."
        )?;
        if !unfinished.is_empty() || write_only_paths {
            f.write_str(
                " This resolves only these paths; address the other uses listed above too.",
            )?;
        }
    }
    if usage.deferred_for {
        return write!(
            f,
            "\n  - remove the definitions of the resources that use `{removed}` too."
        );
    }
    if unfinished.is_empty() {
        write!(
            f,
            "\n  - add `removed {{ from = {removed_block} }}` to stop managing `{removed}` without deleting it. If it uses other resources whose definitions you also removed, put those definitions back or add `removed` blocks for them too.\n  - remove the definitions of the resources that use `{removed}` too."
        )?;
    }
    for reader in unfinished {
        let id = &reader.resource_id;
        let reader_block = state_block_address(id.as_inner());
        write!(
            f,
            "\n  - if the create of `{id}` cannot finish: keep `{removed}`, replace the definition of `{id}` with `removed {{ from = {reader_block} }}`, run `{apply}`, then remove `{removed}`."
        )?;
        if usage.readers.len() > 1 {
            write!(
                f,
                " This resolves `{id}`; address the other readers listed above too."
            )?;
        }
    }
    Ok(())
}

impl PlanError {
    pub fn new(resource_id: ResourceId, kind: PlanErrorKind) -> Self {
        Self { resource_id, kind }
    }

    pub fn prevent_destroy(
        resource_id: ResourceId,
        action: PreventDestroyAction,
        source: PreventDestroySource,
    ) -> Self {
        Self::new(
            resource_id,
            PlanErrorKind::PreventDestroy { action, source },
        )
    }

    pub fn missing_provider_identifier(unidentified: &UnidentifiedState) -> Self {
        Self::unusable_state(
            &unidentified.state().id,
            unidentified.moved_from(),
            UnusableMoveSourceState::MissingIdentifier,
        )
    }

    pub fn create_in_flight_orphan(pending: &InFlightCreate) -> Self {
        Self::unusable_state(
            pending.id(),
            pending.moved_from(),
            UnusableMoveSourceState::CreateInFlight,
        )
    }

    /// Recovery names must come from the outcome-unknown create itself.
    ///
    /// ```compile_fail,E0061
    /// use carina_core::{plan::PlanError, provider::IssuedNames, resource::ResourceId};
    /// fn forge(id: ResourceId) {
    ///     let _ = PlanError::create_outcome_unknown(id, IssuedNames::NotRecorded);
    /// }
    /// ```
    pub fn create_outcome_unknown(unknown: &UnknownCreateOutcome) -> Self {
        Self::unusable_state(
            unknown.id(),
            unknown.moved_from(),
            UnusableMoveSourceState::CreateOutcomeUnknown(UnknownCreateRecovery {
                resource: unknown.id().clone(),
                issued_names: unknown.issued_names().clone(),
            }),
        )
    }

    fn unusable_state(
        resource_id: &ResourceId,
        moved_from: Option<&ResourceId>,
        state: UnusableMoveSourceState,
    ) -> Self {
        let kind = if let Some(from) = moved_from {
            PlanErrorKind::UnusableMoveSource(UnusableMoveSource {
                from: Box::new(from.clone()),
                to: Box::new(resource_id.clone()),
                state,
            })
        } else {
            match state {
                UnusableMoveSourceState::MissingIdentifier => {
                    PlanErrorKind::MissingProviderIdentifier
                }
                UnusableMoveSourceState::CreateInFlight => PlanErrorKind::CreateInFlightOrphan,
                UnusableMoveSourceState::CreateOutcomeUnknown(recovery) => {
                    PlanErrorKind::CreateOutcomeUnknown(recovery)
                }
            }
        };
        Self::new(moved_from.unwrap_or(resource_id).clone(), kind)
    }

    /// Validate the provider identifier for one deposed generation.
    pub fn require_deposed_provider_identifier(
        resource_id: &ResourceId,
        key: &DeposedKey,
        identifier: &str,
        current_identifier: Option<&str>,
    ) -> Result<AppliedIdentifier, Box<Self>> {
        AppliedIdentifier::new(identifier).map_err(|_error| {
            Box::new(Self::new(
                resource_id.clone(),
                PlanErrorKind::MissingDeposedProviderIdentifier {
                    key: key.clone(),
                    current_identifier: current_identifier
                        .and_then(|identifier| AppliedIdentifier::new(identifier).ok()),
                },
            ))
        })
    }
}

impl From<CreateBeforeDestroyError> for PlanErrorKind {
    fn from(err: CreateBeforeDestroyError) -> Self {
        match err {
            CreateBeforeDestroyError::UnchangedUniqueName(err) => Self::UnchangedUniqueName(err),
            CreateBeforeDestroyError::SchemaNotRegistered(err) => Self::SchemaNotRegistered(err),
            CreateBeforeDestroyError::ReplacementCannotCoexist(err) => {
                Self::ReplacementCannotCoexist(err)
            }
        }
    }
}

impl From<crate::provider::IgnoredWriteOnlyValueError> for PlanErrorKind {
    fn from(error: crate::provider::IgnoredWriteOnlyValueError) -> Self {
        Self::IgnoredWriteOnlyValueUnavailable {
            attribute: error.attribute().to_string(),
            path: error.path().to_string(),
        }
    }
}

impl From<crate::provider::UpdatePatchError> for PlanErrorKind {
    fn from(error: crate::provider::UpdatePatchError) -> Self {
        match error {
            crate::provider::UpdatePatchError::IgnoredWriteOnly(error) => error.into(),
            crate::provider::UpdatePatchError::UnavailableSecret(error) => {
                Self::UnavailableSecret(error)
            }
        }
    }
}

impl PlanErrorKind {
    fn explicit_prevent_destroy_message(action: PreventDestroyAction) -> &'static str {
        match action {
            PreventDestroyAction::Replace => {
                "resource has prevent_destroy set, but the plan would replace it (which requires destroying the old resource)"
            }
            PreventDestroyAction::Delete => {
                "resource has prevent_destroy set, but the plan would delete it"
            }
            PreventDestroyAction::DeleteRemovedFromConfiguration => {
                "resource has prevent_destroy set, but the plan would delete it (resource removed from configuration)"
            }
            PreventDestroyAction::CascadeReplace => {
                "resource has prevent_destroy set, but cascade from a replaced dependency would replace it (which requires destroying the old resource)"
            }
        }
    }

    fn schema_default_prevent_destroy_message_fragment(
        action: PreventDestroyAction,
    ) -> &'static str {
        match action {
            PreventDestroyAction::Replace => {
                "resource type is protected from destruction by default, but the plan would replace it (which requires destroying the old resource)"
            }
            PreventDestroyAction::Delete => {
                "resource type is protected from destruction by default, but the plan would delete it"
            }
            PreventDestroyAction::DeleteRemovedFromConfiguration => {
                "resource type is protected from destruction by default, but the plan would delete it (resource removed from configuration)"
            }
            PreventDestroyAction::CascadeReplace => {
                "resource type is protected from destruction by default, but cascade from a replaced dependency would replace it (which requires destroying the old resource)"
            }
        }
    }
}

impl PlanErrorKind {
    fn fmt_with_project_dir(
        &self,
        f: &mut std::fmt::Formatter<'_>,
        resource_id: &ResourceId,
        project_dir: &Path,
    ) -> std::fmt::Result {
        // Live-reader diagnostics retain every reader and path. Input-rule,
        // removal, delete-cycle, unique-name and dependent-list diagnostics own their budget.
        // Preserve their complete truncation marker rather than budgeting twice.
        if matches!(
            self,
            Self::InputRule { .. }
                | Self::RemovedResourceStillUsed(_)
                | Self::DeleteCycle(_)
                | Self::KeptDeleteCycle(_)
                | Self::KeptObjectNameConflict(..)
                | Self::SavedObjectStillUsed(_)
                | Self::AttributeRemoval(_)
                | Self::UnchangedUniqueName(_)
                | Self::CreateBeforeDestroyRequiredByDependent { .. }
                | Self::PriorValueNowThroughWait(_)
        ) {
            return self.fmt_context(f, resource_id, project_dir);
        }
        struct Context<'a> {
            kind: &'a PlanErrorKind,
            resource_id: &'a ResourceId,
            project_dir: &'a Path,
        }
        impl std::fmt::Display for Context<'_> {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                self.kind.fmt_context(f, self.resource_id, self.project_dir)
            }
        }
        std::fmt::Display::fmt(
            &crate::provider_text::DiagnosticText::new(
                Context {
                    kind: self,
                    resource_id,
                    project_dir,
                }
                .to_string(),
            ),
            f,
        )
    }

    fn fmt_context(
        &self,
        f: &mut std::fmt::Formatter<'_>,
        resource_id: &ResourceId,
        project_dir: &Path,
    ) -> std::fmt::Result {
        match self {
            Self::AttributeRemoval(error) => write!(f, "{error}"),
            Self::RemovedResourceStillUsed(usage) => {
                fmt_removed_resource_use(f, usage, project_dir)
            }
            Self::DeleteCycle(cycle) => cycle.fmt_apply(f, project_dir),
            Self::KeptDeleteCycle(cycle) => cycle.fmt_apply(f, project_dir),
            Self::KeptObjectNameConflict(object, cause) => f.write_str(&object.conflict(cause)),
            Self::SavedObjectStillUsed(object) => write!(
                f,
                "the old object of `{}` is used again since the plan was saved, because {}; create a new plan",
                object.resource_id,
                object.reason(),
            ),
            Self::ForgottenObjectNoLongerUsed => f.write_str(
                "the old object has no current owner and is no longer used by a live reader; forgetting it would lose the last record of the object; create a new plan",
            ),
            Self::MissingDeleteSnapshot => f.write_str(
                "saved plan is missing the previous attributes for a delete; generate a new plan"
            ),
            Self::InputRule { path, code, reason, context } => {
                let operation = match context {
                    crate::input_rules::InputWriteContext::Update => "update",
                    crate::input_rules::InputWriteContext::AuthoredDesired => "write input",
                    crate::input_rules::InputWriteContext::Create
                    | crate::input_rules::InputWriteContext::Replacement { .. }
                    | crate::input_rules::InputWriteContext::ResumeCreate
                    | crate::input_rules::InputWriteContext::DeferredCreate
                    | crate::input_rules::InputWriteContext::DeferredReplacement => "create",
                };
                let mut prefix = crate::provider_text::DiagnosticTextBuilder::default();
                prefix.push_inline_str(&format!("cannot {operation}: {path} [{code}]"));
                write!(f, "{}: {reason}", prefix.finish())
            }
            Self::PreventDestroy { action, source } => match source {
                PreventDestroySource::ExplicitDirective => {
                    f.write_str(Self::explicit_prevent_destroy_message(*action))
                }
                PreventDestroySource::SchemaDefault => {
                    f.write_str(Self::schema_default_prevent_destroy_message_fragment(*action))?;
                    f.write_str(SCHEMA_DEFAULT_PREVENT_DESTROY_OPT_OUT)
                }
            },
            Self::DeclaredPreventDestroy(protection) => f.write_str(&protection.message(crate::row_protection::ProtectionContext::Plan, project_dir)),
            Self::SchemaNotRegistered(err) => write!(f, "{err}"),
            Self::ReplacementCannotCoexist(err) => write!(f, "{err}"),
            Self::UnchangedUniqueName(err) => err.fmt_replacement(f, None, project_dir),
            Self::PriorValueNowThroughWait(error) => write!(f, "{error}"),
            Self::CreateBeforeDestroyRequiredByDependent { dependents, cause } => {
                match cause {
                    CreateBeforeDestroyError::UnchangedUniqueName(err) => {
                        err.fmt_replacement(f, Some(dependents), project_dir)?;
                    }
                    CreateBeforeDestroyError::SchemaNotRegistered(_)
                    | CreateBeforeDestroyError::ReplacementCannotCoexist(_) => {
                        write!(f, "{}", dependents.diagnostic(&format!("{cause}; ")))?;
                    }
                }
                fmt_released_reader_advice(f, resource_id, dependents)
            }
            Self::MissingProviderIdentifier => f.write_str(
                "saved state has no provider identifier; add a `removed` block for this resource and apply it, then add an `import` block with the provider identifier to restore management",
            ),
            Self::CreateInFlightOrphan => write!(
                f,
                "saved state contains an unfinished create, but the resource is absent from configuration; to try to resume it: restore the resource and apply; if it cannot be resumed, or to forget it (its cloud resource may remain): add a `removed` block, {REMOVED_OLD_GENERATION_CLEANUP}, check that plan deletes nothing you still need, and apply; to manage the resource again: if you gave it a new name, keep that definition next to the `removed` block, otherwise put the definition back after that apply, without the `removed` block; in both cases, if the cloud resource that the create requested exists, add an `import` block for it, never for the old generation",
            ),
            Self::DestroyCreateInFlight => f.write_str(
                "saved state contains an unfinished create, which destroy cannot delete; to try to resume it: run apply, then destroy again; if it cannot be resumed: delete the cloud resource yourself if it exists, add a `removed` block for it (the definition can stay), and run destroy again",
            ),
            Self::CreateOutcomeUnknown(UnknownCreateRecovery { resource, issued_names }) => {
                let address = state_block_address(resource);
                let absent =
                    create_outcome_unknown_absent_resolution().hint(resource, project_dir);
                f.write_str("the create may have reached the cloud or been recorded but never sent; its outcome is unknown")?;
                fmt_issued_names(f, issued_names)?;
                write!(f, "; if it exists: import {{ to = {address} id = \"…\" }}; if it doesn't: {absent}")
            }
            Self::UnusableMoveSource(source) => {
                let from = state_block_address(source.from());
                let to = state_block_address(source.to());
                match source.state() {
                    UnusableMoveSourceState::MissingIdentifier => write!(
                        f,
                        "saved state has no provider identifier, so the `moved` block cannot move it to {to}; delete the `moved` block and add removed {{ from = {from} }} and import {{ to = {to} id = \"…\" }} with the provider identifier"
                    ),
                    UnusableMoveSourceState::CreateInFlight => write!(
                        f,
                        "saved state contains an unfinished create, which cannot be resumed through the `moved` block to {to}; to try to resume it: restore the configuration from before the move, without the `moved` block, apply, then make the move again; if it cannot be resumed, or to forget it (the cloud resource may remain): delete the `moved` block and add removed {{ from = {from} }}, {REMOVED_OLD_GENERATION_CLEANUP}, and, if the cloud resource that the create requested exists (never use the old generation), import {{ to = {to} id = \"…\" }}"
                    ),
                    UnusableMoveSourceState::CreateOutcomeUnknown(recovery) => {
                        let absent = create_outcome_unknown_absent_resolution()
                            .hint(source.from(), project_dir);
                        write!(f, "the create may have reached the cloud or been recorded but never sent; its outcome is unknown, so the `moved` block cannot move it to {to}")?;
                        fmt_issued_names(f, recovery.issued_names())?;
                        write!(f, "; if it exists: delete the `moved` block and add removed {{ from = {from} }} and import {{ to = {to} id = \"…\" }}; if it doesn't: {absent}")
                    }
                }
            }
            Self::ResumeCreateRoutingMismatch { persisted } => {
                let route = persisted.provider_instance.as_deref().unwrap_or("default");
                write!(
                    f,
                    "saved create continuation belongs to provider route `{route}` for `{persisted}`, but the desired resource uses a different route; restore the original provider selection or forget the row with a `removed` block"
                )
            }
            Self::InvalidImportProviderIdentifier => f.write_str(
                "import id must be a non-empty provider identifier; set `id` in the `import` block to the identifier used by the provider",
            ),
            Self::ImportObjectDeleted {
                identifier,
                owner,
                reason,
            } => {
                match identifier {
                    crate::resource::SecretDiagnosticError::Public(identifier) => {
                        write!(
                            f,
                            "import id {}",
                            crate::provider_text::quoted_provider_identifier(identifier)
                        )?;
                    }
                    crate::resource::SecretDiagnosticError::InsideSecret => {
                        f.write_str("import id (sensitive)")?;
                    }
                }
                let from = state_block_address(owner.as_inner());
                let to = state_block_address(resource_id);
                match reason {
                    ImportDeleteReason::OldGeneration => write!(
                        f,
                        " is an old generation of {owner} that is waiting to be deleted, so it cannot be imported. Delete the `import` block. Applying without it deletes that object once nothing else depends on it. To keep the object, do not apply"
                    ),
                    ImportDeleteReason::NoLongerInConfiguration => write!(
                        f,
                        " is the object of {owner}, which this plan deletes because it is no longer in the configuration. To keep the object, replace the `import` block with moved {{ from = {from} to = {to} }}, or keep it and add removed {{ from = {from} }}"
                    ),
                    ImportDeleteReason::Replaced => write!(
                        f,
                        " is the object of {owner}, which this plan deletes to replace it. To keep the object as {resource_id}, delete the `import` block, give the new definition of {} another `let` name, and add moved {{ from = {from} to = {to} }}",
                        owner.identity_str(),
                    ),
                }
            }
            Self::MissingDeposedProviderIdentifier {
                key,
                current_identifier,
            } => {
                write!(
                    f,
                    "saved deposed generation `{key}` has no provider identifier and cannot be destroyed; add a `removed` block for this resource and apply it to abandon the unrecoverable generation from state"
                )?;
                if let Some(identifier) = current_identifier {
                    write!(
                        f,
                        ", then add an `import` block with provider identifier `{}` to restore management of the healthy current instance",
                        crate::provider_text::DiagnosticText::new(identifier.as_str())
                    )?;
                }
                Ok(())
            }
            Self::WaitTargetMissing {
                wait_binding,
                target,
            } => write!(
                f,
                "wait `{wait_binding}`: target binding `{target}` is not a known resource"
            ),
            Self::WaitTargetIsDataSource {
                wait_binding,
                target,
            } => write!(
                f,
                "wait `{wait_binding}`: target binding `{target}` is a data source; wait targets must be managed resources"
            ),
            Self::WaitPredicateInvalid {
                wait_binding,
                reason,
            } => write!(f, "wait `{wait_binding}`: {reason}"),
            Self::Knowledge { attribute, error } => write!(f, "{attribute}: {error}"),
            Self::ValueResolution { attribute, error } => write!(f, "{attribute}: {error}"),
            Self::ResolvedValueConstraint {
                attributes,
                origins,
                message,
            } => {
                let attributes = attributes
                    .iter()
                    .map(|attribute| format!("`{attribute}`"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let origins = origins
                    .iter()
                    .map(|origin| format!("`{origin}`"))
                    .collect::<Vec<_>>()
                    .join(", ");
                match (attributes.is_empty(), origins.is_empty()) {
                    (false, false) => write!(
                        f,
                        "resolved value constraint failed for attribute(s) {attributes} from reference(s) {origins}: {message}"
                    ),
                    (false, true) => write!(
                        f,
                        "resolved value constraint failed for attribute(s) {attributes}: {message}"
                    ),
                    (true, false) => write!(
                        f,
                        "resolved value constraint failed for reference(s) {origins}: {message}"
                    ),
                    (true, true) => write!(f, "resolved value constraint failed: {message}"),
                }
            }
            Self::ModuleConstraint(diagnostic) => std::fmt::Display::fmt(diagnostic, f),
            Self::UnavailableSecret(error) => std::fmt::Display::fmt(error, f),
            Self::IgnoredWriteOnlyValueUnavailable { attribute, path } => write!(
                f,
                "cannot send attribute `{attribute}` because ignored write-only path `{path}` must be preserved, but its current value cannot be known"
            ),
        }
    }
}

impl PlanError {
    fn fmt_with_project_dir(
        &self,
        f: &mut std::fmt::Formatter<'_>,
        project_dir: &Path,
    ) -> std::fmt::Result {
        match &self.kind {
            // A module constraint already names its module and authored call.
            // The synthetic `_virtual` id is internal correlation metadata,
            // not a second user-facing resource identity.
            PlanErrorKind::ModuleConstraint(diagnostic) => write!(f, "{diagnostic}"),
            PlanErrorKind::AttributeRemoval(error) => write!(f, "{error}"),
            PlanErrorKind::PriorValueNowThroughWait(error) => write!(f, "{error}"),
            kind @ (PlanErrorKind::RemovedResourceStillUsed(_)
            | PlanErrorKind::DeleteCycle(_)
            | PlanErrorKind::KeptDeleteCycle(_)) => {
                kind.fmt_with_project_dir(f, &self.resource_id, project_dir)
            }
            kind @ PlanErrorKind::DeclaredPreventDestroy(_) => {
                kind.fmt_with_project_dir(f, &self.resource_id, project_dir)
            }
            PlanErrorKind::Knowledge { attribute, error } => {
                write!(f, "{}.{attribute}: {error}", self.resource_id)
            }
            PlanErrorKind::ValueResolution { attribute, error } => {
                write!(f, "{}.{attribute}: {error}", self.resource_id)
            }
            kind @ (PlanErrorKind::UnchangedUniqueName(_)
            | PlanErrorKind::KeptObjectNameConflict(..)) => {
                write!(f, "{} ", self.resource_id)?;
                kind.fmt_with_project_dir(f, &self.resource_id, project_dir)
            }
            kind @ PlanErrorKind::CreateBeforeDestroyRequiredByDependent { cause, .. } => {
                let separator = match cause {
                    CreateBeforeDestroyError::UnchangedUniqueName(_) => " ",
                    CreateBeforeDestroyError::SchemaNotRegistered(_)
                    | CreateBeforeDestroyError::ReplacementCannotCoexist(_) => ": ",
                };
                write!(f, "{}{separator}", self.resource_id)?;
                kind.fmt_with_project_dir(f, &self.resource_id, project_dir)
            }
            kind @ (PlanErrorKind::PreventDestroy { .. }
            | PlanErrorKind::InputRule { .. }
            | PlanErrorKind::SchemaNotRegistered(_)
            | PlanErrorKind::ReplacementCannotCoexist(_)
            | PlanErrorKind::MissingProviderIdentifier
            | PlanErrorKind::MissingDeleteSnapshot
            | PlanErrorKind::SavedObjectStillUsed(_)
            | PlanErrorKind::ForgottenObjectNoLongerUsed
            | PlanErrorKind::CreateInFlightOrphan
            | PlanErrorKind::DestroyCreateInFlight
            | PlanErrorKind::CreateOutcomeUnknown(_)
            | PlanErrorKind::UnusableMoveSource(_)
            | PlanErrorKind::ResumeCreateRoutingMismatch { .. }
            | PlanErrorKind::InvalidImportProviderIdentifier
            | PlanErrorKind::ImportObjectDeleted { .. }
            | PlanErrorKind::MissingDeposedProviderIdentifier { .. }
            | PlanErrorKind::WaitTargetMissing { .. }
            | PlanErrorKind::WaitTargetIsDataSource { .. }
            | PlanErrorKind::WaitPredicateInvalid { .. }
            | PlanErrorKind::UnavailableSecret(_)
            | PlanErrorKind::IgnoredWriteOnlyValueUnavailable { .. }
            | PlanErrorKind::ResolvedValueConstraint { .. }) => {
                write!(f, "{}: ", self.resource_id)?;
                kind.fmt_with_project_dir(f, &self.resource_id, project_dir)
            }
        }
    }

    /// Render this error with project-scoped remediation commands targeting
    /// the project that produced the plan.
    pub fn display_with_project_dir<'a>(
        &'a self,
        project_dir: &'a Path,
    ) -> impl std::fmt::Display + 'a {
        PlanErrorDisplay {
            error: self,
            project_dir,
        }
    }
}

struct PlanErrorDisplay<'a> {
    error: &'a PlanError,
    project_dir: &'a Path,
}

impl std::fmt::Display for PlanErrorDisplay<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.error.fmt_with_project_dir(f, self.project_dir)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ReplaceDisplayMetadata {
    /// Index into `Plan.effects` for the Create half of this replace.
    pub create_idx: usize,
    /// Index into `Plan.effects` for the Delete half of this replace.
    pub delete_idx: usize,
    /// Whether this was a create-before-destroy replacement.
    pub create_before_destroy: bool,
    /// Create-only attributes whose change drove the replacement.
    pub changed_create_only: ChangedCreateOnly,
    /// Hints mapping attribute names to their original ResourceRef
    /// expressions (e.g. `("vpc_id", "vpc.vpc_id")`). Used by display
    /// to show the binding reference instead of the resolved value
    /// for cascade-triggered replacements.
    pub cascade_ref_hints: Vec<(String, String)>,
    /// Pre-replace state values. Used by display and snapshot tests;
    /// may contain secrets (the redaction walker visits this field
    /// in Phase 7).
    pub previous_attributes: BTreeMap<String, SnapshotValue>,
}

impl crate::resource::DifferEq for ReplaceDisplayMetadata {
    fn differ_eq(&self, other: &Self) -> bool {
        let Self {
            create_idx: left_create_idx,
            delete_idx: left_delete_idx,
            create_before_destroy: left_create_before_destroy,
            changed_create_only: left_changed_create_only,
            cascade_ref_hints: left_cascade_ref_hints,
            previous_attributes: left_previous_attributes,
        } = self;
        let Self {
            create_idx: right_create_idx,
            delete_idx: right_delete_idx,
            create_before_destroy: right_create_before_destroy,
            changed_create_only: right_changed_create_only,
            cascade_ref_hints: right_cascade_ref_hints,
            previous_attributes: right_previous_attributes,
        } = other;
        left_create_idx == right_create_idx
            && left_delete_idx == right_delete_idx
            && left_create_before_destroy == right_create_before_destroy
            && left_changed_create_only == right_changed_create_only
            && left_cascade_ref_hints == right_cascade_ref_hints
            && crate::resource::DifferEq::differ_eq(
                left_previous_attributes,
                right_previous_attributes,
            )
    }
}

/// Borrowed public view of replacement display metadata.
///
/// The plan still owns the serializable metadata internally, but display
/// frontends in other crates need enough information to render decomposed
/// replacement Create/Delete pairs as a single replacement row.
#[derive(Debug, Clone, Copy)]
pub struct ReplaceDisplayInfo<'a> {
    /// Index into `Plan.effects` for the Create half of this replace.
    pub create_idx: usize,
    /// Index into `Plan.effects` for the Delete half of this replace.
    pub delete_idx: usize,
    /// Whether this was a create-before-destroy replacement.
    pub create_before_destroy: bool,
    /// Create-only attributes whose change drove the replacement.
    pub changed_create_only: &'a [String],
    /// Hints mapping attribute names to their original ResourceRef expressions.
    pub cascade_ref_hints: &'a [(String, String)],
    /// Pre-replace state values used as the "from" side of display diffs.
    pub(crate) previous_attributes: &'a BTreeMap<String, SnapshotValue>,
}

/// Opaque historical replacement values that may only be converted through
/// the persisted-state writeback encoder.
#[derive(Debug, Clone, Copy)]
pub struct ReplacementPreviousAttributesForStateWriteback<'a> {
    attributes: &'a BTreeMap<String, SnapshotValue>,
}

impl<'a> ReplacementPreviousAttributesForStateWriteback<'a> {
    /// Borrow plan-time provider/history values for the state layer's sealed
    /// writeback selection step.
    pub fn provider_attributes(self) -> &'a BTreeMap<String, SnapshotValue> {
        self.attributes
    }
}

impl<'a> ReplaceDisplayInfo<'a> {
    fn from_metadata(metadata: &'a ReplaceDisplayMetadata) -> Self {
        Self {
            create_idx: metadata.create_idx,
            delete_idx: metadata.delete_idx,
            create_before_destroy: metadata.create_before_destroy,
            changed_create_only: &metadata.changed_create_only,
            cascade_ref_hints: &metadata.cascade_ref_hints,
            previous_attributes: &metadata.previous_attributes,
        }
    }
}

pub(crate) struct ReplacementGroup {
    pub replacement: CheckedReplacement<ResolvedResource>,
    pub changed_create_only: ChangedCreateOnly,
    pub cascade_ref_hints: Vec<(String, String)>,
    pub consumer_updates: ResolvedDependencies,
}

/// A historical generation forgotten without a provider delete.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct AbandonedDeposedGeneration {
    id: ResolvedResourceId,
    key: DeposedKey,
}

/// Display-only count of readable drift hidden by `ignore_changes`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IgnoredChangeSummary {
    resource_id: ResourceId,
    count: usize,
}

/// Completeness of the historical ordering attached to one Delete.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DestroyOrdering {
    Known,
    UnresolvedPersistedDependencies { dependencies: ResolvedDependencies },
}

/// Typed association between a Delete generation and its ordering status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DestroyOrderingNotice {
    id: ResolvedResourceId,
    generation: EffectGeneration,
    ordering: DestroyOrdering,
}

impl DestroyOrderingNotice {
    pub fn id(&self) -> &ResolvedResourceId {
        &self.id
    }

    pub fn generation(&self) -> &EffectGeneration {
        &self.generation
    }

    pub fn ordering(&self) -> &DestroyOrdering {
        &self.ordering
    }
}

impl IgnoredChangeSummary {
    pub fn resource_id(&self) -> &ResourceId {
        &self.resource_id
    }

    pub fn count(&self) -> usize {
        self.count
    }
}

/// A wait that the differ proved satisfied by an unchanged target's cached state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SatisfiedWait {
    scheduler_id: WaitSchedulerId,
}

impl SatisfiedWait {
    pub(crate) fn from_cached_state(
        scheduler_id: WaitSchedulerId,
        _authority: &crate::differ::SatisfiedWaitAuthority,
    ) -> Self {
        Self { scheduler_id }
    }

    pub fn scheduler_id(&self) -> &ResolvedResourceId {
        self.scheduler_id.as_resolved()
    }
}

fn deserialize_satisfied_waits<'de, D>(deserializer: D) -> Result<Vec<SatisfiedWait>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    // Only the unresolved saved-plan boundary can reload recorded evidence.
    #[derive(Deserialize)]
    struct RecordedSatisfiedWait {
        scheduler_id: ResolvedResourceId,
    }

    Vec::<RecordedSatisfiedWait>::deserialize(deserializer)?
        .into_iter()
        .map(|wait| {
            WaitSchedulerId::from_recorded(wait.scheduler_id)
                .map(|scheduler_id| SatisfiedWait { scheduler_id })
                .map_err(serde::de::Error::custom)
        })
        .collect()
}

/// Why S2 keeps an inverse edge from a delete to a prior consumer update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PriorConsumerUpdateBlock {
    DependencyRemoved,
    PriorValue,
    PriorValueNowThroughWait {
        waits: BTreeSet<AbsoluteBindingAddress>,
    },
    /// The desired destroy closure retains this edge, so recording it as
    /// OrderOnlyThroughWait would remove the inverse edge.
    PriorNotRecorded,
}

/// Mutable plan inputs. Rendering and execution require [`AdmittedPlan`].
/// Decode [`UnresolvedSavedPlan`] and resolve it with schemas to load a plan.
///
/// ```compile_fail,E0277
/// use carina_core::plan::SavedPlan;
/// let unchecked: SavedPlan = serde_json::from_str("{}").unwrap();
/// ```
#[derive(Debug, Clone, Serialize)]
#[serde(bound(serialize = "S: Serialize + Clone, V: PlanValueKind"))]
pub struct Plan<S = ModuleSource, V: PlanValueKind = NoPlaceholder> {
    effects: Vec<EffectWithSource<S, V>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    satisfied_waits: Vec<SatisfiedWait>,
    #[serde(skip)]
    pub(crate) observation_identity: std::sync::Arc<()>,
    /// The desired projection belongs to the plan, including unchanged inputs.
    /// Runtime authority never changes the saved-plan wire representation.
    #[serde(skip)]
    pub(crate) observation_desired: std::collections::HashMap<
        ResourceId,
        indexmap::IndexMap<String, crate::value::SecretProtection>,
    >,
    #[serde(skip)]
    replacements: ReplacementScheduling,
    /// Runtime S2 evidence, keyed by deleted resource and blocking consumer.
    #[serde(skip)]
    pub(crate) prior_consumer_update_blocks:
        BTreeMap<(ResolvedResourceId, ResolvedResourceId), PriorConsumerUpdateBlock>,
    #[serde(default, skip_serializing_if = "ReplacementInputs::is_empty")]
    pub(crate) replacement_inputs: Box<ReplacementInputs>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    ignored_change_summaries: Vec<IgnoredChangeSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) replace_display: Vec<ReplaceDisplayMetadata>,
    /// Errors detected during plan generation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    errors: Vec<PlanError>,
    /// Deposed generations forgotten without a provider call.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    abandoned_deposed: Vec<AbandonedDeposedGeneration>,
    /// Display-only evidence that one legacy orphan/deposed Delete could not
    /// recover every historical edge. Known edges stay on the Delete itself.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    destroy_ordering_notices: Vec<DestroyOrderingNotice>,
}

impl<S, V: PlanValueKind> Default for Plan<S, V> {
    fn default() -> Self {
        Self {
            effects: Vec::new(),
            satisfied_waits: Vec::new(),
            observation_identity: std::sync::Arc::new(()),
            observation_desired: HashMap::new(),
            replacements: ReplacementScheduling::default(),
            prior_consumer_update_blocks: BTreeMap::new(),
            replacement_inputs: Box::default(),
            ignored_change_summaries: Vec::new(),
            replace_display: Vec::new(),
            errors: Vec::new(),
            abandoned_deposed: Vec::new(),
            destroy_ordering_notices: Vec::new(),
        }
    }
}

pub type SavedPlan = Plan<SavedModuleSource, SnapshotLeaf>;
pub type SnapshotPlan<S = ModuleSource> = Plan<S, SnapshotLeaf>;

/// An immutable plan whose final effects have passed replacement admission.
/// Transformations operate on its draft view and return a [`Plan`], so their
/// output must cross [`Plan::admit`] before rendering. Execution additionally
/// requires the core-finalized [`crate::input_rules::InputCheckedPlan`] witness.
///
/// A draft cannot enter the display boundary:
///
/// ```compile_fail,E0308
/// use carina_core::{detail_rows::{PlanDisplay, HistoricalDisplayAttributes, DetailComparisons, OtherChanges}, plan::Plan};
/// let draft: Plan = Plan::new();
/// let historical = HistoricalDisplayAttributes::empty();
/// PlanDisplay::unprepared(&draft, &historical, DetailComparisons::RecordedEffects, OtherChanges::Absent);
/// ```
///
/// A draft cannot enter the executor either:
///
/// ```compile_fail,E0308
/// use carina_core::{executor::LiveExecutionInput, plan::Plan};
/// fn bypass<'a>(input: &mut LiveExecutionInput<'a>, draft: &'a Plan) {
///     input.plan = draft;
/// }
/// ```
///
/// Admission cannot survive mutation:
///
/// ```compile_fail,E0596
/// use carina_core::{effect::Effect, plan::AdmittedPlan};
/// fn change(plan: &mut AdmittedPlan, effect: Effect) {
///     plan.add(effect);
/// }
/// ```
///
/// A transformed plan cannot retain the execution capability:
///
/// ```compile_fail,E0308
/// use carina_core::{plan::AdmittedPlan, value::rehydrate_plan_historical_secrets_from_verified_states};
/// use std::collections::HashMap;
/// fn transform(plan: &AdmittedPlan) -> AdmittedPlan {
///     rehydrate_plan_historical_secrets_from_verified_states(plan, &HashMap::new(), &HashMap::new()).unwrap()
/// }
/// ```
#[derive(Debug, Clone, Serialize)]
#[serde(
    transparent,
    bound(serialize = "S: Serialize + Clone, V: PlanValueKind")
)]
pub struct AdmittedPlan<S = ModuleSource, V: PlanValueKind = NoPlaceholder> {
    plan: Plan<S, V>,
    #[serde(skip)]
    writeback: Vec<crate::replacement::ReplacementWriteback>,
}

impl<S, V: PlanValueKind> std::ops::Deref for AdmittedPlan<S, V> {
    type Target = Plan<S, V>;

    fn deref(&self) -> &Self::Target {
        &self.plan
    }
}

impl<S, V: PlanValueKind> AdmittedPlan<S, V> {
    pub fn into_unadmitted(self) -> Plan<S, V> {
        self.plan
    }
}

impl<S: Clone, V: PlanValueKind> AdmittedPlan<S, V> {
    pub(crate) fn admitted_effects(&self) -> crate::replacement::AdmittedReplacementEffects<S, V> {
        crate::replacement::AdmittedReplacementEffects::from_compiled_parts(
            self.effects.clone(),
            self.replacements.clone(),
            self.writeback.clone(),
            self.satisfied_waits.clone(),
        )
    }
}

/// Effects decoded from a user-supplied saved-plan file, before schema resolution.
/// The CLI checks source authenticity, lineage, serial and schema fingerprints.
/// Deserialization alone does not establish those checks.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnresolvedSavedPlan {
    effects: Vec<UnresolvedSavedEffect>,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "deserialize_satisfied_waits"
    )]
    satisfied_waits: Vec<SatisfiedWait>,
    #[serde(default, skip_serializing_if = "ReplacementInputs::is_empty")]
    replacement_inputs: Box<ReplacementInputs>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    ignored_change_summaries: Vec<IgnoredChangeSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    replace_display: Vec<ReplaceDisplayMetadata>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    errors: Vec<PlanError>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    abandoned_deposed: Vec<AbandonedDeposedGeneration>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    destroy_ordering_notices: Vec<DestroyOrderingNotice>,
}

#[cfg(any(test, feature = "test-utils"))]
impl From<SavedPlan> for UnresolvedSavedPlan {
    fn from(plan: SavedPlan) -> Self {
        Self::from_recorded_snapshot(plan)
    }
}

impl UnresolvedSavedPlan {
    pub(crate) fn from_recorded_snapshot(plan: SavedPlan) -> Self {
        let Plan {
            replacements: _replacements,
            prior_consumer_update_blocks: _,
            observation_identity: _,
            observation_desired: _,
            effects,
            ignored_change_summaries,
            replace_display,
            replacement_inputs,
            errors,
            abandoned_deposed,
            destroy_ordering_notices,
            satisfied_waits,
        } = plan;
        Self {
            effects: effects
                .into_iter()
                .map(UnresolvedSavedEffect::from)
                .collect(),
            ignored_change_summaries,
            replace_display,
            replacement_inputs,
            errors,
            abandoned_deposed,
            destroy_ordering_notices,
            satisfied_waits,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ReplacementIntentEndpoints {
    pub create_idx: usize,
    pub delete_idx: usize,
}

impl UnresolvedSavedPlan {
    #[cfg(any(test, feature = "test-utils"))]
    #[doc(hidden)]
    pub fn add_for_test(&mut self, effect: UnresolvedSavedEffect) {
        self.effects.push(effect);
    }

    pub fn effects(&self) -> &[UnresolvedSavedEffect] {
        &self.effects
    }

    pub fn import_identifiers(
        &self,
    ) -> impl Iterator<Item = (&ResolvedResourceId, &SnapshotValue)> {
        self.effects.iter().flat_map(|effect| {
            let ordinary = match effect {
                UnresolvedSavedEffect::Import { id, identifier } => Some((id, identifier)),
                _ => None,
            };
            ordinary
                .into_iter()
                .chain(
                    effect
                        .deferred_child_ops()
                        .iter()
                        .filter_map(|operation| match operation {
                            crate::effect::DeferredChildOp::Import { id, identifier } => {
                                Some((id, identifier))
                            }
                            crate::effect::DeferredChildOp::Move(_) => None,
                        }),
                )
        })
    }

    pub fn has_errors(&self) -> bool {
        !self.errors.is_empty()
    }

    pub fn move_authority(&self, from: &ResourceId, to: &ResourceId) -> Option<MoveAuthority<'_>> {
        self.effects
            .iter()
            .flat_map(|effect| effect.move_authorities())
            .find(|authority| authority.from() == from && authority.to() == to)
    }

    pub fn contains_redacted_secret_placeholders(&self) -> bool {
        self.effects
            .iter()
            .any(crate::value::unresolved_effect_contains_redacted_secret)
            || self.replace_display.iter().any(|metadata| {
                metadata
                    .previous_attributes
                    .values()
                    .any(crate::value::contains_redacted_secret)
            })
            || self
                .replacement_inputs
                .contains_redacted_secret_placeholders()
    }

    /// Endpoint indices are wire intents, without admitted display order.
    pub fn replacement_intents(&self) -> impl Iterator<Item = ReplacementIntentEndpoints> + '_ {
        self.replace_display
            .iter()
            .map(|metadata| ReplacementIntentEndpoints {
                create_idx: metadata.create_idx,
                delete_idx: metadata.delete_idx,
            })
    }

    pub fn abandoned_deposed_generations(
        &self,
    ) -> impl Iterator<Item = (&ResolvedResourceId, &DeposedKey)> {
        self.abandoned_deposed
            .iter()
            .map(|generation| (&generation.id, &generation.key))
    }

    pub fn resolve_with_schemas(
        self,
        schemas: &crate::schema::SchemaRegistry,
    ) -> Result<SavedPlan, crate::resource::ResolvedResourceError> {
        let Self {
            effects,
            ignored_change_summaries,
            replace_display,
            replacement_inputs,
            errors,
            abandoned_deposed,
            destroy_ordering_notices,
            satisfied_waits,
        } = self;
        let effects = effects
            .into_iter()
            .map(|effect| effect.resolve_with_schemas(schemas))
            .collect::<Result<Vec<_>, _>>()?;
        // Historical secret placeholders are still unverified. Preserve the
        // approved targets until final admission after historical restoration.
        Ok(Plan {
            replacements: ReplacementScheduling::default(),
            prior_consumer_update_blocks: BTreeMap::new(),
            observation_identity: std::sync::Arc::new(()),
            observation_desired: HashMap::new(),
            effects,
            ignored_change_summaries,
            replace_display,
            replacement_inputs,
            errors,
            abandoned_deposed,
            destroy_ordering_notices,
            satisfied_waits,
        })
    }
}

impl<V: PlanValueKind> From<Plan<ModuleSource, V>> for Plan<SavedModuleSource, V> {
    fn from(plan: Plan<ModuleSource, V>) -> Self {
        let Plan {
            replacements,
            prior_consumer_update_blocks,
            effects,
            observation_identity,
            observation_desired,
            ignored_change_summaries,
            replace_display,
            replacement_inputs,
            errors,
            abandoned_deposed,
            destroy_ordering_notices,
            satisfied_waits,
        } = plan;
        Self {
            replacements,
            prior_consumer_update_blocks,
            observation_identity,
            observation_desired,
            effects: effects.into_iter().map(EffectWithSource::from).collect(),
            ignored_change_summaries,
            replace_display,
            replacement_inputs,
            errors,
            abandoned_deposed,
            destroy_ordering_notices,
            satisfied_waits,
        }
    }
}

impl Plan {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a token-free resume effect and retain only its non-secret display
    /// timestamp. The provider token is joined from locked state at dispatch.
    pub fn add_resume_create(&mut self, resource: ResolvedResource, started_at: Timestamp) {
        self.add(Effect::ResumeCreate {
            resource,
            started_at,
        });
    }

    pub(crate) fn add_replacement(&mut self, group: ReplacementGroup) {
        self.observation_identity = std::sync::Arc::new(());
        let create_before_destroy = group.replacement.is_create_first();
        let previous_attributes = group.replacement.old_instances()[0]
            .previous_attributes
            .clone();
        for old in group.replacement.old_instances() {
            self.replacement_inputs.record_old(old);
        }
        let offset = self.effects.len();
        let (create_idx, delete_idx) = if create_before_destroy {
            (offset, offset + 1)
        } else {
            (offset + 1, offset)
        };
        self.replacements.extend_effects(
            group.replacement,
            group.consumer_updates,
            &mut self.effects,
        );
        self.replace_display.push(ReplaceDisplayMetadata {
            create_idx,
            delete_idx,
            create_before_destroy,
            changed_create_only: group.changed_create_only,
            cascade_ref_hints: group.cascade_ref_hints,
            previous_attributes,
        });
        self.capture_all_effect_observation_desired();
    }
}

impl<S: Clone> Plan<S> {
    /// Capture an execution plan as historical/display data without redaction.
    pub fn to_snapshot(&self) -> SnapshotPlan<S> {
        let effects = self
            .effects
            .iter()
            .map(|effect| {
                effect.try_map_value_stage(
                        |_, _, value| Ok::<_, std::convert::Infallible>(value.to_snapshot()),
                        |_, value| Ok(value.to_snapshot()),
                        |template| {
                            crate::effect::value_stage::map_template::<
                                S,
                                NoPlaceholder,
                                SnapshotLeaf,
                                _,
                            >(
                                template,
                                |value| Ok(value.to_snapshot()),
                                |_, value| Ok(value.to_snapshot()),
                            )
                        },
                    )
            })
            .collect::<Result<Vec<_>, std::convert::Infallible>>()
            .expect("snapshot capture is infallible");
        self.clone().with_value_stage(effects)
    }
}

impl<S, V: PlanValueKind> Plan<S, V> {
    pub(crate) fn with_value_stage<Q: PlanValueKind>(
        self,
        effects: Vec<Effect<S, Q>>,
    ) -> Plan<S, Q> {
        let Plan {
            replacements: _replacements,
            prior_consumer_update_blocks,
            effects: _,
            observation_identity: _,
            observation_desired,
            ignored_change_summaries,
            replace_display,
            replacement_inputs,
            errors,
            abandoned_deposed,
            destroy_ordering_notices,
            satisfied_waits,
        } = self;
        let mut plan = Plan {
            // The replacement vector was mapped by a caller. Execution must
            // re-admit its prepared endpoints rather than inherit a proof.
            replacements: ReplacementScheduling::default(),
            prior_consumer_update_blocks,
            effects,
            observation_identity: std::sync::Arc::new(()),
            observation_desired,
            ignored_change_summaries,
            replace_display,
            replacement_inputs,
            errors,
            abandoned_deposed,
            destroy_ordering_notices,
            satisfied_waits,
        };
        plan.capture_all_effect_observation_desired();
        plan
    }

    fn capture_effect_observation_desired(
        authority: &mut HashMap<
            ResourceId,
            indexmap::IndexMap<String, crate::value::SecretProtection>,
        >,
        effect: &Effect<S, V>,
    ) {
        match effect {
            Effect::Create(resource)
            | Effect::ResumeCreate { resource, .. }
            | Effect::Update { to: resource, .. } => {
                // Full authored inputs win over effect inputs that may have
                // substituted an ignored observed value.
                authority.entry(resource.id.clone()).or_insert_with(|| {
                    crate::value::SecretProtection::attributes(&resource.attributes)
                });
            }
            Effect::DeferredReplace(payload) => {
                for old in &payload.deletes {
                    if old.generation.is_current() {
                        authority
                            .entry(old.id.as_inner().clone())
                            .or_insert_with(|| {
                                crate::value::SecretProtection::attributes(
                                    payload.template.template_resource().attributes(),
                                )
                            });
                    }
                }
            }
            _ => {}
        }
    }
    fn capture_all_effect_observation_desired(&mut self) {
        for effect in &self.effects {
            Self::capture_effect_observation_desired(&mut self.observation_desired, effect);
        }
    }
    pub fn add(&mut self, effect: Effect<S, V>) {
        self.observation_identity = std::sync::Arc::new(());
        Self::capture_effect_observation_desired(&mut self.observation_desired, &effect);
        self.effects.push(effect);
    }

    #[cfg(any(test, feature = "test-utils"))]
    #[doc(hidden)]
    pub fn retain_observation_desired_for_test<'a, P: crate::resource::ValueKind + 'a>(
        &mut self,
        resources: impl IntoIterator<
            Item = (
                &'a ResourceId,
                &'a indexmap::IndexMap<String, crate::resource::Value<P>>,
            ),
        >,
    ) {
        self.retain_observation_desired(resources);
    }

    pub(crate) fn retain_observation_desired<'a, P: crate::resource::ValueKind + 'a>(
        &mut self,
        resources: impl IntoIterator<
            Item = (
                &'a ResourceId,
                &'a indexmap::IndexMap<String, crate::resource::Value<P>>,
            ),
        >,
    ) {
        self.observation_identity = std::sync::Arc::new(());
        for (id, attributes) in resources {
            self.observation_desired.insert(
                id.clone(),
                crate::value::SecretProtection::attributes(attributes),
            );
        }
    }

    /// Retain the generation's own snapshot alongside its delete endpoint.
    /// The snapshot is replacement input even when no display row exists yet.
    pub(crate) fn add_delete(&mut self, old: DeferredReplaceDelete) {
        self.replacement_inputs.record_old(&old);
        self.add(old.to_delete_effect());
    }

    pub(crate) fn previous_delete_attributes(
        &self,
        instance: &DeletedInstanceKey,
    ) -> Option<BTreeMap<String, SnapshotValue>> {
        self.replacement_inputs.previous(instance)
    }

    /// Re-admit replacement requests after mapping plan values. This refreshes
    /// prepared endpoints, scheduling, and display previews as one operation.
    pub fn prepare_replacements(
        &mut self,
        schemas: &crate::schema::SchemaRegistry,
    ) -> Result<(), crate::replacement::ReplacementAdmissionError>
    where
        S: Clone,
    {
        self.own_deferred_child_ops();
        let admitted = self.admit_replacement_effects(schemas)?;
        self.install_admission(admitted);
        Ok(())
    }

    /// Admit the final draft and seal it against further mutation.
    pub fn admit(
        self,
        schemas: &crate::schema::SchemaRegistry,
    ) -> Result<AdmittedPlan<S, V>, PlanAdmissionError>
    where
        S: Clone,
    {
        self.admit_with_kept(
            schemas,
            &crate::live_readers::UsedObjects::default(),
            crate::delete_cycle::AdmissionPolicy::Apply,
        )
    }

    pub(crate) fn admit_with_kept(
        mut self,
        schemas: &crate::schema::SchemaRegistry,
        kept: &crate::live_readers::UsedObjects,
        policy: crate::delete_cycle::AdmissionPolicy<'_>,
    ) -> Result<AdmittedPlan<S, V>, PlanAdmissionError>
    where
        S: Clone,
    {
        self.own_deferred_child_ops();
        let admitted = self.admit_replacement_effects_with_kept(schemas, kept)?;
        let writeback = admitted.writeback().to_vec();
        if !kept.is_empty() {
            if matches!(&policy, crate::delete_cycle::AdmissionPolicy::Apply) {
                self.check_kept_delete_cycles(kept)?;
            }
            self.retain(|effect| kept.retains(effect));
        }
        Self::check_delete_cycles(&admitted, policy)?;
        self.install_admission(admitted);
        Ok(AdmittedPlan {
            plan: self,
            writeback,
        })
    }

    /// Judge cycles among kept deletes before retention removes their graph nodes.
    /// Project only these graph copies through moves to match kept-object addresses;
    /// #5019 tracks the ordering of the other deletes.
    fn check_kept_delete_cycles(
        &self,
        kept: &crate::live_readers::UsedObjects,
    ) -> Result<(), crate::delete_cycle::KeptDeleteCycles>
    where
        S: Clone,
    {
        let project = |id: &ResolvedResourceId| crate::live_readers::projected_id(id, self);
        let (effects, objects): (Vec<_>, Vec<_>) = self
            .effects
            .iter()
            .filter(|effect| matches!(effect, Effect::Delete { .. }))
            .filter_map(|effect| {
                let keys = effect.deleted_resource_attribute_keys();
                kept.iter()
                    .find(|(key, object)| {
                        object.disposition == crate::live_readers::KeptObjectDisposition::Kept
                            && keys.contains(key)
                    })
                    .map(|(_, object)| {
                        let mut effect = effect.clone();
                        if let Effect::Delete {
                            id,
                            generation,
                            dependencies,
                            explicit_dependencies,
                            blocked_by_updates,
                            ..
                        } = &mut effect
                        {
                            // Current deletes already carry the destination address.
                            if !generation.is_current() {
                                *id = project(id);
                            }
                            *dependencies = std::mem::take(dependencies)
                                .into_state()
                                .try_map_addresses::<crate::resource::NotAManagedRow>(|id| {
                                    Ok(project(&id))
                                })
                                .expect("moves preserve managed-row addresses")
                                .into();
                            *explicit_dependencies =
                                explicit_dependencies.iter().map(project).collect();
                            *blocked_by_updates = blocked_by_updates.iter().map(project).collect();
                        }
                        (effect, object)
                    })
            })
            .unzip();
        let kept_deletes = crate::replacement::AdmittedReplacementEffects::from_compiled_parts(
            effects,
            Default::default(),
            Vec::new(),
            Vec::new(),
        );
        let members = kept_deletes
            .effects()
            .iter()
            .map(|effect| {
                crate::delete_cycle::DeleteCycleMember::from_effect(effect)
                    .expect("only kept deletes were collected")
            })
            .collect::<Vec<_>>();
        let edges =
            crate::effect::deps::build_effect_graph_ordering_dependencies(&kept_deletes.graph());
        crate::delete_cycle::judge_kept(&members, &edges, &objects)
    }

    fn check_delete_cycles(
        admitted: &crate::replacement::AdmittedReplacementEffects<S, V>,
        policy: crate::delete_cycle::AdmissionPolicy<'_>,
    ) -> Result<(), crate::delete_cycle::DeleteCycles>
    where
        S: Clone,
    {
        let expanded = (matches!(&policy, crate::delete_cycle::AdmissionPolicy::Apply)
            && admitted
                .effects()
                .iter()
                .any(|effect| matches!(effect, Effect::DeferredReplace(_))))
        .then(|| admitted.clone().expand_deferred_replacements());
        let no_teardowns = HashSet::new();
        let (admitted, teardowns) = match &expanded {
            Some((expanded, teardowns, _)) => (expanded, teardowns),
            None => (admitted, &no_teardowns),
        };
        let effects = admitted.effects();
        if !effects
            .iter()
            .any(|effect| matches!(effect, Effect::Delete { .. }))
        {
            return Ok(());
        }
        // Only Delete nodes are judged; cycles through the DeferredReplace node itself (#4985)
        // remain outside this check.
        let members = effects
            .iter()
            .map(crate::delete_cycle::DeleteCycleMember::from_effect)
            .collect::<Vec<_>>();
        let edges = match &policy {
            crate::delete_cycle::AdmissionPolicy::Apply => Some(
                crate::effect::deps::build_effect_graph_ordering_dependencies(&admitted.graph()),
            ),
            crate::delete_cycle::AdmissionPolicy::Destroy {
                aliases,
                kept_targets,
            } => crate::effect::deps::build_effect_dependency_analysis(
                effects,
                std::iter::empty(),
                crate::effect::deps::ScheduleInputs::Destroy {
                    aliases,
                    kept_targets,
                },
            )
            .ok()
            .map(|analysis| crate::executor::delete_dependencies(&analysis, effects.len())),
        };
        // A failed destroy analysis is still reported by DeleteScheduler.
        // Judge only the admitted graph, after live readers have kept objects.
        if let Some(edges) = edges {
            crate::delete_cycle::judge(&members, &edges, &policy, teardowns)?;
        }
        Ok(())
    }

    fn install_admission(&mut self, admitted: crate::replacement::AdmittedReplacementEffects<S, V>)
    where
        S: Clone,
    {
        let (effects, replacements, satisfied_waits) = admitted.into_parts();
        self.effects = effects;
        self.replacements = replacements;
        self.satisfied_waits = satisfied_waits;
        for display in &mut self.replace_display {
            display.create_before_destroy = self
                .effects
                .get(display.create_idx)
                .is_some_and(|effect| self.replacements.is_create_first(effect.resource_id()));
        }
    }

    pub(crate) fn admit_replacement_effects(
        &self,
        registry: &crate::schema::SchemaRegistry,
    ) -> Result<
        crate::replacement::AdmittedReplacementEffects<S, V>,
        crate::replacement::ReplacementAdmissionError,
    >
    where
        S: Clone,
    {
        self.admit_replacement_effects_with_kept(
            registry,
            &crate::live_readers::UsedObjects::default(),
        )
    }

    fn admit_replacement_effects_with_kept(
        &self,
        registry: &crate::schema::SchemaRegistry,
        kept: &crate::live_readers::UsedObjects,
    ) -> Result<
        crate::replacement::AdmittedReplacementEffects<S, V>,
        crate::replacement::ReplacementAdmissionError,
    >
    where
        S: Clone,
    {
        // These indices associate intent endpoints; their order and serialized
        // display bool grant no admission authority.
        let mut effects = self.effects.clone();
        let mut associations: HashMap<ResolvedResourceId, HashSet<ResolvedResourceId>> =
            HashMap::new();
        for group in &self.replace_display {
            if let (
                Some(Effect::Create(target)),
                Some(Effect::Delete {
                    id,
                    generation: EffectGeneration::Current,
                    ..
                }),
            ) = (
                self.effects.get(group.create_idx),
                self.effects.get(group.delete_idx),
            ) {
                associations
                    .entry(target.resolved_id())
                    .or_default()
                    .insert(id.clone());
                if group.create_before_destroy {
                    // A saved order is a request, never a capability. It must
                    // still be admitted against this target's current schema.
                    if let Some(Effect::Create(target)) = effects.get_mut(group.create_idx) {
                        let mut resource = target.as_resource().clone();
                        resource.directives.create_before_destroy = true;
                        *target = target.replace_inner(resource);
                    }
                }
            }
        }
        crate::replacement::AdmittedReplacementEffects::resolve_with_associations(
            &effects,
            registry,
            |instance| {
                self.replacement_inputs
                    .previous(instance)
                    .unwrap_or_default()
            },
            &associations,
            &self.satisfied_waits,
            kept,
        )
        .map_err(|mut error| {
            if let Some(dependents) = &mut error.required_by {
                let target = ResolvedResourceId::new((*error.resource_id).clone());
                for ((resource, consumer), cause) in &self.prior_consumer_update_blocks {
                    if (resource == &target
                        || associations
                            .get(&target)
                            .is_some_and(|sources| sources.contains(resource)))
                        && effects.iter().any(|effect| {
                            matches!(effect,
                            Effect::Delete { id, blocked_by_updates, .. }
                                if id == resource && blocked_by_updates.contains(consumer))
                        })
                    {
                        match cause {
                            PriorConsumerUpdateBlock::PriorNotRecorded
                                if dependents
                                    .iter()
                                    .any(|dependent| dependent.resource_id() == consumer) =>
                            {
                                dependents
                                    .record_prior_not_recorded(consumer.clone(), resource.clone());
                            }
                            PriorConsumerUpdateBlock::PriorValueNowThroughWait { waits } => {
                                dependents.record_prior_value_now_through_wait(
                                    consumer.clone(),
                                    resource.clone(),
                                    waits.clone(),
                                );
                            }
                            _ => {}
                        }
                    }
                }
            }
            error
        })
    }

    pub fn satisfied_waits(&self) -> &[SatisfiedWait] {
        &self.satisfied_waits
    }

    pub(crate) fn record_satisfied_wait(
        &mut self,
        wait: SatisfiedWait,
        _authority: &crate::differ::SatisfiedWaitAuthority,
    ) {
        self.satisfied_waits.push(wait);
    }

    pub fn effects(&self) -> &[Effect<S, V>] {
        &self.effects
    }

    pub fn deferred_child_ops(&self) -> impl Iterator<Item = &crate::effect::DeferredChildOp<V>> {
        self.effects.iter().flat_map(Effect::deferred_child_ops)
    }

    pub fn import_identifiers(&self) -> impl Iterator<Item = (&ResolvedResourceId, &Value<V>)> {
        self.effects.iter().flat_map(|effect| {
            let ordinary = match effect {
                Effect::Import { id, identifier } => Some((id, identifier)),
                _ => None,
            };
            ordinary
                .into_iter()
                .chain(
                    effect
                        .deferred_child_ops()
                        .iter()
                        .filter_map(|operation| match operation {
                            crate::effect::DeferredChildOp::Import { id, identifier } => {
                                Some((id, identifier))
                            }
                            crate::effect::DeferredChildOp::Move(_) => None,
                        }),
                )
        })
    }

    pub fn move_authorities(&self) -> impl Iterator<Item = crate::effect::MoveAuthority<'_>> {
        self.effects.iter().flat_map(Effect::move_authorities)
    }

    /// Seal child state operations into their template once all declarations
    /// are known. The address index avoids searching the plan for each operation.
    pub(crate) fn own_deferred_child_ops(&mut self) {
        use crate::effect::DeferredChildOp;
        let owners = self
            .effects
            .iter()
            .filter_map(|effect| {
                let template = match effect {
                    Effect::DeferredCreate(payload) => payload.template.as_ref(),
                    Effect::DeferredReplace(payload) => payload.template.as_ref(),
                    _ => return None,
                };
                let binding = template.target().bound_binding_address()?;
                let id = template.template_resource_id();
                Some((
                    (
                        id.provider.clone(),
                        id.resource_type.clone(),
                        id.provider_instance.clone(),
                        binding.to_string(),
                    ),
                    template,
                ))
            })
            .collect::<HashMap<_, _>>();
        let mut owned = HashMap::<_, Vec<DeferredChildOp<V>>>::new();
        let mut remove = HashSet::new();
        for (index, effect) in self.effects.iter().enumerate() {
            let target = match effect {
                Effect::Move(move_edge) => move_edge.to(),
                Effect::Import { id, .. } => id,
                _ => continue,
            };
            let binding = target.binding_address();
            let Some(address) = crate::resource::decompose_binding_address(binding.as_str()) else {
                continue;
            };
            let Some(parent) = address.candidate_ancestors().last() else {
                continue;
            };
            let key = (
                target.provider.clone(),
                target.resource_type.clone(),
                target.provider_instance.clone(),
                parent.to_owned(),
            );
            let Some(template) = owners
                .get(&key)
                .filter(|template| template.contains_managed_member(target))
            else {
                continue;
            };
            let operation = match effect {
                Effect::Move(edge) => DeferredChildOp::Move(edge.clone()),
                Effect::Import { id, identifier } => DeferredChildOp::Import {
                    id: id.clone(),
                    identifier: identifier.clone(),
                },
                _ => unreachable!("only state operations were selected"),
            };
            owned
                .entry(template.deferred_effect_id().clone())
                .or_default()
                .push(operation);
            remove.insert(index);
        }
        if remove.is_empty() {
            return;
        }
        let mut index = 0;
        self.retain(|_| {
            let keep = !remove.contains(&index);
            index += 1;
            keep
        });
        for effect in &mut self.effects {
            match effect {
                Effect::DeferredCreate(payload) => {
                    let takeovers = owned.remove(payload.id()).unwrap_or_default();
                    payload.takeovers.extend(takeovers);
                }
                Effect::DeferredReplace(payload) => {
                    let takeovers = owned.remove(payload.id()).unwrap_or_default();
                    payload.takeovers.extend(takeovers);
                }
                _ => {}
            }
        }
    }

    pub fn move_effects(&self) -> crate::effect::SavedMoveEffects<'_, S, V> {
        crate::effect::SavedMoveEffects::from_effects(&self.effects)
    }

    pub fn ignored_change_summaries(&self) -> &[IgnoredChangeSummary] {
        &self.ignored_change_summaries
    }

    pub fn record_unresolvable_destroy_dependencies(
        &mut self,
        id: ResolvedResourceId,
        generation: EffectGeneration,
        dependencies: ResolvedDependencies,
    ) {
        if dependencies.is_empty() {
            return;
        }
        self.destroy_ordering_notices.push(DestroyOrderingNotice {
            id,
            generation,
            ordering: DestroyOrdering::UnresolvedPersistedDependencies { dependencies },
        });
    }

    pub fn record_unresolved_delete_ordering_analysis(
        &mut self,
        analysis: &crate::effect::deps::DependencyAnalysis,
    ) {
        let mut notices: Vec<(ResolvedResourceId, EffectGeneration, ResolvedDependencies)> =
            Vec::new();
        for warning in analysis.unresolved_delete_ordering() {
            if let Some((_, _, dependencies)) =
                notices
                    .iter_mut()
                    .find(|(notice_id, notice_generation, _)| {
                        notice_id == warning.delete_id()
                            && notice_generation == warning.generation()
                    })
            {
                dependencies.insert(warning.dependency().clone());
            } else {
                notices.push((
                    warning.delete_id().clone(),
                    warning.generation().clone(),
                    std::iter::once(warning.dependency().clone()).collect(),
                ));
            }
        }
        for (id, generation, dependencies) in notices {
            self.record_unresolvable_destroy_dependencies(id, generation, dependencies);
        }
    }

    pub fn destroy_ordering_notices(&self) -> &[DestroyOrderingNotice] {
        &self.destroy_ordering_notices
    }

    /// Refresh update inputs for ignored paths from the apply-time read.
    ///
    /// Other updates keep their plan-time source after drift verification;
    /// ignored updates must use the fresh source so a value changed between
    /// plan and apply is never written back accidentally.
    pub fn rebase_ignored_update_sources<P: crate::resource::StateValueLeaf>(
        &mut self,
        actual_states: &HashMap<ResourceId, crate::resource::State<P>>,
    ) {
        for effect in &mut self.effects {
            if let Effect::Update { from, to, .. } = effect
                && !to.ignore_changes().is_empty()
                && let Some(actual) = actual_states.get(&to.id)
            {
                **from = actual.to_snapshot();
            }
        }
    }

    pub(crate) fn record_ignored_readable_differences(
        &mut self,
        resource_id: ResourceId,
        count: usize,
    ) {
        if count == 0 {
            return;
        }
        if let Some(summary) = self
            .ignored_change_summaries
            .iter_mut()
            .find(|summary| summary.resource_id == resource_id)
        {
            summary.count = count;
        } else {
            self.ignored_change_summaries
                .push(IgnoredChangeSummary { resource_id, count });
        }
    }

    /// Return the move capability for an exact route pair present in this
    /// plan.
    pub fn move_authority(&self, from: &ResourceId, to: &ResourceId) -> Option<MoveAuthority<'_>> {
        self.effects
            .iter()
            .flat_map(|effect| effect.move_authorities())
            .find(|authority| authority.from() == from && authority.to() == to)
    }

    /// Whether any typed value-bearing field contains a saved-plan secret
    /// placeholder.
    ///
    /// The owned plan and its replacement metadata are destructured
    /// exhaustively so a newly added field cannot silently escape the saved
    /// plan's verification gate.
    pub fn contains_redacted_secret_placeholders(&self) -> bool {
        let Plan {
            replacements: _replacements,
            prior_consumer_update_blocks: _,
            observation_identity: _,
            observation_desired: _,
            effects,
            ignored_change_summaries: _ignored_change_summaries,
            replace_display,
            replacement_inputs,
            errors: _errors,
            abandoned_deposed: _abandoned_deposed,
            destroy_ordering_notices: _destroy_ordering_notices,
            satisfied_waits: _satisfied_waits,
        } = self;

        effects
            .iter()
            .any(crate::value::effect_contains_redacted_secret)
            || replace_display.iter().any(|metadata| {
                let ReplaceDisplayMetadata {
                    create_idx: _create_idx,
                    delete_idx: _delete_idx,
                    create_before_destroy: _create_before_destroy,
                    changed_create_only: _changed_create_only,
                    cascade_ref_hints: _cascade_ref_hints,
                    previous_attributes,
                } = metadata;
                previous_attributes
                    .values()
                    .any(crate::value::contains_redacted_secret)
            })
            || replacement_inputs.contains_redacted_secret_placeholders()
    }

    /// Replacement display metadata for decomposed Create/Delete replacement pairs.
    pub fn replace_display_info(&self) -> impl Iterator<Item = ReplaceDisplayInfo<'_>> {
        self.replace_display
            .iter()
            .map(ReplaceDisplayInfo::from_metadata)
    }

    /// Historical replacement values used when state writeback must preserve
    /// an old generation after the provider result no longer carries it.
    pub fn replacement_previous_attributes_for_state_writeback(
        &self,
        delete_idx: usize,
    ) -> Option<ReplacementPreviousAttributesForStateWriteback<'_>> {
        self.replace_display
            .iter()
            .find(|metadata| metadata.delete_idx == delete_idx)
            .map(|metadata| ReplacementPreviousAttributesForStateWriteback {
                attributes: &metadata.previous_attributes,
            })
    }

    pub(crate) fn replace_display_mut(&mut self) -> &mut Vec<ReplaceDisplayMetadata> {
        &mut self.replace_display
    }

    pub(crate) fn effects_mut(&mut self) -> &mut Vec<Effect<S, V>> {
        self.observation_identity = std::sync::Arc::new(());
        self.replacements = ReplacementScheduling::default();
        &mut self.effects
    }

    // No `Plan::is_empty()`: it ambiguously straddled "no effects at
    // all" (display semantics) and "nothing to apply" (routing
    // semantics). Read/Wait effects are non-mutating but non-empty,
    // and routing on `is_empty()` mis-routed export-only configs
    // through the resource-apply pipeline (carina#3270, carina#3275).
    // Call sites must say what they mean:
    //   - display "no action changes" → `ClassifiedPlan::has_action_changes()`
    //   - routing "nothing to apply"   → `!plan.has_mutations()`

    /// Add a plan-construction error.
    pub fn add_error(&mut self, error: PlanError) {
        self.errors.push(error);
    }

    pub(crate) fn add_replacement_errors(
        &mut self,
        admission: crate::replacement::ReplacementAdmissionError,
    ) {
        for error in admission.into_plan_errors() {
            // Early promotion already reports the full ordinary dependent set.
            // Final admission adds wait diagnostics without repeating that error.
            let reported = self.errors.iter().any(|existing| {
                existing == &error
                    || (existing.resource_id == error.resource_id
                        && matches!(
                            (&existing.kind, &error.kind),
                            (
                                PlanErrorKind::CreateBeforeDestroyRequiredByDependent { .. },
                                PlanErrorKind::CreateBeforeDestroyRequiredByDependent { .. },
                            )
                        ))
            });
            if !reported {
                self.add_error(error);
            }
        }
    }

    /// Returns plan-construction errors.
    pub fn errors(&self) -> &[PlanError] {
        &self.errors
    }

    /// Returns true if there are plan-construction errors.
    pub fn has_errors(&self) -> bool {
        !self.errors.is_empty()
    }

    /// Remove plan-construction errors that don't satisfy the predicate.
    pub fn retain_errors<F>(&mut self, f: F)
    where
        F: FnMut(&PlanError) -> bool,
    {
        self.errors.retain(f);
    }

    pub(crate) fn retain_errors_mut<F>(&mut self, f: F)
    where
        F: FnMut(&mut PlanError) -> bool,
    {
        self.errors.retain_mut(f);
    }

    /// Record one deposed generation to forget without a provider delete.
    pub fn abandon_deposed_generation(&mut self, id: ResolvedResourceId, key: DeposedKey) {
        let generation = AbandonedDeposedGeneration { id, key };
        if !self.abandoned_deposed.contains(&generation) {
            self.abandoned_deposed.push(generation);
        }
    }

    /// Deposed generations that state writeback must forget without treating
    /// them as successful provider deletes.
    pub fn abandoned_deposed_generations(
        &self,
    ) -> impl Iterator<Item = (&ResolvedResourceId, &DeposedKey)> {
        self.abandoned_deposed
            .iter()
            .map(|generation| (&generation.id, &generation.key))
    }

    /// Generations not already counted and displayed under a whole-row Remove.
    pub fn standalone_abandoned_deposed_generations(
        &self,
    ) -> impl Iterator<Item = (&ResolvedResourceId, &DeposedKey)> {
        self.abandoned_deposed_generations().filter(|(id, _)| {
            !self.effects.iter().any(|effect| {
                matches!(effect, Effect::Remove { id: removed }
                    if crate::replacement::same_state_row(removed, id))
            })
        })
    }

    pub fn abandoned_deposed_generations_for_row<'a>(
        &'a self,
        id: &'a ResolvedResourceId,
    ) -> impl Iterator<Item = &'a DeposedKey> {
        self.abandoned_deposed_generations()
            .filter(move |(abandoned, _)| crate::replacement::same_state_row(abandoned, id))
            .map(|(_, key)| key)
    }

    /// Remove effects that don't satisfy the predicate
    pub fn retain<F>(&mut self, f: F)
    where
        F: FnMut(&Effect<S, V>) -> bool,
    {
        let mut keep = f;
        let mut old_to_new = vec![None; self.effects.len()];
        let mut retained = Vec::with_capacity(self.effects.len());

        for (old_idx, effect) in self.effects.drain(..).enumerate() {
            if keep(&effect) {
                old_to_new[old_idx] = Some(retained.len());
                retained.push(effect);
            }
        }

        self.effects = retained;
        self.replacements.remap(&old_to_new);
        let old_instances: HashSet<_> = self
            .effects
            .iter()
            .flat_map(Effect::deleted_resource_attribute_keys)
            .collect();
        self.replacement_inputs
            .old_instances
            .retain(|old| old_instances.contains(&old.instance));
        self.replace_display = self
            .replace_display
            .drain(..)
            .filter_map(|mut metadata| {
                let create_idx = old_to_new.get(metadata.create_idx).copied().flatten()?;
                let delete_idx = old_to_new.get(metadata.delete_idx).copied().flatten()?;
                metadata.create_idx = create_idx;
                metadata.delete_idx = delete_idx;
                Some(metadata)
            })
            .collect();
        self.destroy_ordering_notices.retain(|notice| {
            self.effects.iter().any(|effect| {
                matches!(effect, Effect::Delete { id, generation, .. }
                    if id == notice.id() && generation == notice.generation())
            })
        });
    }

    /// Suppress current-instance deletes managed by state-only operations.
    ///
    /// State-block adjustments run in [`crate::differ::PendingCascadePlan::try_finish`]
    /// before deferred targets absorb surviving deletes. Suppression therefore
    /// sees prior children as standalone deletes and preserves deposed cleanup.
    pub fn suppress_current_deletes(&mut self, ids: &HashSet<ResourceId>) {
        if ids.is_empty() {
            return;
        }
        self.retain(|effect| {
            !matches!(effect,
                Effect::Delete { id, generation: EffectGeneration::Current, .. }
                    if ids.contains(id.as_inner())
            )
        });
    }

    /// Number of provider and state mutations.
    pub fn mutation_count(&self) -> usize {
        self.effects.iter().filter(|e| e.is_mutating()).count()
            + self.deferred_child_ops().count()
            + self.standalone_abandoned_deposed_generations().count()
    }

    /// True iff the plan contains at least one provider or state mutation.
    ///
    /// This is the **only** correct routing predicate for "does this
    /// plan need the resource-apply pipeline?". `Read`/`Wait` effects
    /// do not mutate infrastructure, so a plan that holds only those
    /// must take the export-only fast path (`persist_exports_only`)
    /// or short-circuit with "no changes". A predicate built on
    /// `effects().is_empty()` mis-routes any plan that carries a
    /// data-source read — every config with `let x = read aws.*`
    /// produces one (carina#3270 source-driven apply, carina#3275
    /// saved-plan apply).
    pub fn has_mutations(&self) -> bool {
        self.effects.iter().any(|e| e.is_mutating()) || !self.abandoned_deposed.is_empty()
    }

    /// Internal structural counts. Human-facing counts are available through
    /// `ClassifiedPlan`, after completed reads have left the action view.
    pub(crate) fn summary(&self) -> PlanSummary {
        let mut summary = PlanSummary {
            remove: self.standalone_abandoned_deposed_generations().count(),
            ..Default::default()
        };
        let deferred_summary = crate::plan_tree::deferred_summary_for_plan(self);
        let replacement_create_indices: HashSet<usize> = self
            .replace_display
            .iter()
            .map(|metadata| metadata.create_idx)
            .collect();
        let replacement_delete_indices: HashSet<usize> = self
            .replace_display
            .iter()
            .map(|metadata| metadata.delete_idx)
            .collect();

        summary.replace += self.replace_display.len();

        for (idx, effect) in self.effects.iter().enumerate() {
            match effect {
                Effect::Read { .. } => summary.read += 1,
                Effect::Create(_) => {
                    if !replacement_create_indices.contains(&idx) {
                        summary.create += 1;
                    }
                }
                Effect::ResumeCreate { .. } => summary.create += 1,
                Effect::Update { .. } => summary.update += 1,
                Effect::Delete { .. } => {
                    if !replacement_delete_indices.contains(&idx) {
                        summary.delete += 1;
                    }
                }
                Effect::DeferredReplace(_) => {}
                Effect::Import { .. } => summary.import += 1,
                Effect::Remove { .. } => summary.remove += 1,
                Effect::Move(_) => summary.moved += 1,
                Effect::ReleaseListKeys { keys, .. } => summary.release += keys.len(),
                Effect::Wait { .. } => summary.wait += 1,
                Effect::DeferredCreate(_) => {}
            }
        }
        for operation in self.deferred_child_ops() {
            match operation {
                crate::effect::DeferredChildOp::Move(_) => summary.moved += 1,
                crate::effect::DeferredChildOp::Import { .. } => summary.import += 1,
            }
        }
        summary.deferred = deferred_summary.entries;
        summary
    }
}

#[derive(Debug, Default)]
pub struct PlanSummary {
    pub read: usize,
    pub create: usize,
    pub update: usize,
    pub replace: usize,
    pub delete: usize,
    pub deferred: Vec<DeferredSummaryEntry>,
    pub import: usize,
    pub remove: usize,
    pub moved: usize,
    /// Number of keyed list entries released from authored state.
    pub release: usize,
    pub wait: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeferredSummaryEntry {
    pub upstream_binding: String,
    pub verb: String,
    pub action: DeferredSummaryAction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeferredSummaryAction {
    Add,
    Replace,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanSummaryPart {
    Read { count: usize },
    Import { count: usize },
    Create { count: usize },
    Update { count: usize },
    Replace { count: usize },
    Delete { count: usize },
    Remove { count: usize },
    Move { count: usize },
    Release { count: usize },
    Wait { count: usize },
}

impl PlanSummary {
    pub fn parts(&self) -> Vec<PlanSummaryPart> {
        let mut parts = Vec::new();
        if self.read > 0 {
            parts.push(PlanSummaryPart::Read { count: self.read });
        }
        if self.import > 0 {
            parts.push(PlanSummaryPart::Import { count: self.import });
        }
        parts.push(PlanSummaryPart::Create { count: self.create });
        parts.push(PlanSummaryPart::Update { count: self.update });
        if self.replace > 0 {
            parts.push(PlanSummaryPart::Replace {
                count: self.replace,
            });
        }
        parts.push(PlanSummaryPart::Delete { count: self.delete });
        if self.remove > 0 {
            parts.push(PlanSummaryPart::Remove { count: self.remove });
        }
        if self.moved > 0 {
            parts.push(PlanSummaryPart::Move { count: self.moved });
        }
        if self.release > 0 {
            parts.push(PlanSummaryPart::Release {
                count: self.release,
            });
        }
        if self.wait > 0 {
            parts.push(PlanSummaryPart::Wait { count: self.wait });
        }
        parts
    }

    pub fn render_line(&self) -> String {
        format!("Plan: {}", self.render_body())
    }

    pub fn render_body(&self) -> String {
        self.parts()
            .into_iter()
            .map(|part| match part {
                PlanSummaryPart::Read { count } => format!("{count} to read"),
                PlanSummaryPart::Import { count } => format!("{count} to import"),
                PlanSummaryPart::Create { count } => format!("{count} to create"),
                PlanSummaryPart::Update { count } => format!("{count} to update"),
                PlanSummaryPart::Replace { count } => format!("{count} to replace"),
                PlanSummaryPart::Delete { count } => format!("{count} to delete"),
                PlanSummaryPart::Remove { count } => format!("{count} to remove from state"),
                PlanSummaryPart::Move { count } => format!("{count} to move"),
                PlanSummaryPart::Release { count } => format!("{count} to release"),
                PlanSummaryPart::Wait { count } => format!("{count} to wait"),
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    pub fn deferred_lines(&self) -> Vec<String> {
        self.deferred
            .iter()
            .map(|entry| {
                let action = match entry.action {
                    DeferredSummaryAction::Add => "add",
                    DeferredSummaryAction::Replace => "replace",
                };
                format!(
                    "N to {action} after {} {}.",
                    entry.upstream_binding, entry.verb
                )
            })
            .collect()
    }
}

impl std::fmt::Display for PlanSummary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.render_line())
    }
}

impl<S: Clone, V: PlanValueKind> Plan<S, V> {
    pub(crate) fn scheduling_effects(&self) -> crate::replacement::EffectGraph<'_, S, V> {
        crate::replacement::EffectGraph::new(
            &self.effects,
            &self.replacements,
            &self.satisfied_waits,
        )
    }
}
impl<S: Clone> Plan<S> {
    pub fn dependency_analysis<'a>(
        &self,
        unresolved: impl IntoIterator<Item = &'a ResolvedResourceId>,
        apply_inputs: &crate::effect::deps::ApplyGraphInputs,
    ) -> Result<
        crate::effect::deps::DependencyAnalysis,
        crate::effect::deps::DependencyAnalysisFailure,
    > {
        self.scheduling_effects()
            .dependency_analysis(unresolved, apply_inputs)
    }

    #[cfg(test)]
    pub(crate) fn dependency_analysis_for_test<'a>(
        &self,
        unresolved: impl IntoIterator<Item = &'a ResolvedResourceId>,
    ) -> Result<
        crate::effect::deps::DependencyAnalysis,
        crate::effect::deps::DependencyAnalysisFailure,
    > {
        self.dependency_analysis(
            unresolved,
            &crate::effect::deps::ApplyGraphInputs::before_reads(),
        )
    }
}

#[cfg(test)]
impl<S> Plan<S> {
    /// Core executor fixtures retain their whole input plan here.
    pub(crate) fn provider_plan(&self) -> crate::provider::ProviderPlan {
        let mut plan = crate::provider::ProviderPlan::state_only();
        for effect in self.effects() {
            match effect.as_resource_ref() {
                Some(crate::parser::ResourceRef::Resource(resource)) => {
                    plan.include(&resource.id, resource.attributes.iter())
                }
                Some(crate::parser::ResourceRef::DataSource(source)) => {
                    plan.include(&source.id, source.attributes.iter())
                }
                _ => {}
            }
        }
        plan
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::resource::{
        DataSource, RelativeBindingName, ResolvedDataSource, ResolvedResource, Resource, RootScope,
        Value,
    };

    fn render_plan_error_kind(kind: PlanErrorKind) -> String {
        let error = PlanError::new(
            ResourceId::with_provider_identity("test", "Resource", "fixture", None),
            kind,
        );
        let prefix = format!("{}: ", error.resource_id);
        error
            .display_with_project_dir(Path::new("."))
            .to_string()
            .strip_prefix(&prefix)
            .expect("ordinary plan errors include their resource address")
            .to_string()
    }

    #[test]
    fn kept_object_errors_use_their_resource_address_separators() {
        let id = ResourceId::with_provider_identity("mock", "test.resource", "r", None);
        let object = crate::live_readers::KeptObject {
            resource_id: ResolvedResourceId::new(id.clone()),
            readers: vec![crate::live_readers::LiveReader {
                resource_id: ResolvedResourceId::with_provider_identity(
                    "mock",
                    "test.resource",
                    "e",
                    None,
                ),
                usage: crate::live_readers::LiveReaderUsage::UnfinishedCreate,
            }],
            disposition: crate::live_readers::KeptObjectDisposition::Kept,
        };
        for (kind, separator) in [
            (
                PlanErrorKind::KeptObjectNameConflict(
                    object.clone(),
                    UnchangedUniqueNameError {
                        attribute: "name".into(),
                        value: "r".into(),
                    }
                    .into(),
                ),
                " ",
            ),
            (PlanErrorKind::SavedObjectStillUsed(object), ": "),
            (PlanErrorKind::ForgottenObjectNoLongerUsed, ": "),
        ] {
            let error = PlanError::new(id.clone(), kind);
            let rendered = error.display_with_project_dir(Path::new(".")).to_string();
            assert!(
                rendered.starts_with(&format!("{id}{separator}")),
                "{rendered}"
            );
        }
    }

    fn unique_name_error_with_dependents(dependents: crate::replacement::Dependents) -> PlanError {
        PlanError::new(
            ResourceId::with_provider_identity("mock", "test.resource", "v", None),
            PlanErrorKind::CreateBeforeDestroyRequiredByDependent {
                dependents,
                cause: UnchangedUniqueNameError {
                    attribute: "name".into(),
                    value: "v".into(),
                }
                .into(),
            },
        )
    }

    #[test]
    fn released_reader_advice_keeps_every_warning_with_many_readers() {
        let readers = (0..40)
            .map(|index| {
                ResolvedResourceId::with_provider_identity(
                    "mock",
                    "test.resource",
                    crate::resource::ResourceIdentity::new(format!("e{index:02}")),
                    None,
                )
            })
            .collect::<Vec<_>>();
        let mut dependents = crate::replacement::Dependents::try_from_iter(
            readers
                .iter()
                .cloned()
                .map(crate::replacement::Dependent::new),
        )
        .unwrap();
        dependents.set_released_reader_advice(
            readers
                .iter()
                .map(|reader| crate::live_readers::ReleasedReaderAdvice {
                    reader: reader.clone(),
                    ignored_paths: vec!["comment".into()],
                })
                .collect(),
        );
        let error = unique_name_error_with_dependents(dependents);
        let rendered = error.display_with_project_dir(Path::new(".")).to_string();
        let groups = rendered
            .lines()
            .filter(|line| line.starts_with("  If `"))
            .collect::<Vec<_>>();
        assert_eq!(groups.len(), readers.len(), "{rendered}");
        for (group, reader) in groups.iter().zip(&readers) {
            assert!(
                group.starts_with(&format!("  If `{reader}` no longer uses ")),
                "{group}"
            );
            assert!(
                group.contains(
                    "Check that value first: if it is still a value of `mock.test.resource.v`, such as its identifier, \
                     even in another spelling, do not write it, because the apply would then delete a resource that is in use."
                ),
                "{group}"
            );
        }
    }

    #[test]
    fn released_reader_advice_keeps_every_warning_with_many_ignored_paths() {
        let reader = ResolvedResourceId::with_provider_identity("mock", "test.resource", "e", None);
        let ignored_paths = (0..300)
            .map(|index| format!("ignored_attribute_path_{index:03}_value"))
            .collect::<Vec<_>>();
        let mut dependents = crate::replacement::Dependents::from(
            crate::replacement::Dependent::new(reader.clone()),
        );
        dependents.set_released_reader_advice(vec![crate::live_readers::ReleasedReaderAdvice {
            reader,
            ignored_paths: ignored_paths.clone(),
        }]);
        let error = unique_name_error_with_dependents(dependents);
        let rendered = error.display_with_project_dir(Path::new(".")).to_string();
        assert!(
            rendered.contains(
                "Check those values first: if one is still a value of `mock.test.resource.v`, such as its identifier, \
                 even in another spelling, do not write it, because the apply would then delete a resource that is in use."
            ),
            "{rendered}"
        );
        let before_warning = rendered.split_once("Check those values first:").unwrap().0;
        assert!(
            before_warning.contains(
                "write the values that the real resource has at `ignored_attribute_path_000_value`, \
                 `ignored_attribute_path_001_value`"
            ),
            "{rendered}"
        );
        assert!(before_warning.contains("truncated"), "{rendered}");
        assert!(
            rendered.contains("The values are not sent, because they are in `ignore_changes`."),
            "{rendered}"
        );
    }

    #[test]
    fn unique_name_error_with_dependents_without_not_recorded_has_no_refresh_hint() {
        let dependents = crate::replacement::Dependent::new(
            ResolvedResourceId::with_provider_identity("mock", "test.resource", "e", None),
        )
        .into();
        let error = unique_name_error_with_dependents(dependents);
        let rendered = error.display_with_project_dir(Path::new(".")).to_string();
        assert!(
            rendered.contains("because mock.test.resource.e refers to it"),
            "{rendered}"
        );
        assert!(!rendered.contains("state refresh"), "{rendered}");
    }

    #[test]
    fn plan_error_prior_value_now_through_wait_has_only_addresses_and_bindings() {
        let resource =
            ResolvedResourceId::with_provider_identity("mock", "test.resource", "v", None);
        let consumer =
            ResolvedResourceId::with_provider_identity("mock", "test.resource", "e", None);
        let cause = PriorValueNowThroughWaitError {
            resource: resource.clone(),
            consumer: consumer.clone(),
            waits: [crate::resource::absolute_binding_address_for_test(
                "module.ready",
            )]
            .into_iter()
            .collect(),
        };
        let error = PlanError::new(
            resource.as_inner().clone(),
            PlanErrorKind::PriorValueNowThroughWait(cause.clone()),
        );
        let wire = serde_json::to_value(&error).unwrap();
        assert_eq!(
            wire["kind"]["PriorValueNowThroughWait"],
            serde_json::json!({
                "resource": resource, "consumer": consumer, "waits": ["module.ready"]
            })
        );
        let restored: PlanError = serde_json::from_value(wire).unwrap();
        assert_eq!(restored, error);
        assert_eq!(
            error.display_with_project_dir(Path::new(".")).to_string(),
            cause.to_string(),
        );
        let rendered = cause.to_string();
        assert!(
            rendered.contains("read `module.ready`, which waits on mock.test.resource.v."),
            "{rendered}"
        );
        assert!(!rendered.contains("name_prefix"), "{rendered}");
        assert!(!rendered.contains("create before destroy"), "{rendered}");
    }

    #[test]
    fn unique_name_refresh_hint_keeps_project_dir_without_changing_saved_dependents() {
        let consumer =
            ResolvedResourceId::with_provider_identity("mock", "test.resource", "e", None);
        let resource =
            ResolvedResourceId::with_provider_identity("mock", "test.resource", "v", None);
        let mut dependents = crate::replacement::Dependents::from(
            crate::replacement::Dependent::new(consumer.clone()),
        );
        let wire = serde_json::to_value(&dependents).unwrap();
        dependents.record_prior_not_recorded(consumer, resource);
        assert_eq!(serde_json::to_value(&dependents).unwrap(), wire);
        let error = unique_name_error_with_dependents(dependents);
        let rendered = error
            .display_with_project_dir(Path::new("infra/production project"))
            .to_string();
        assert_eq!(
            rendered.lines().last().unwrap(),
            "  The dependency of mock.test.resource.e on mock.test.resource.v was recorded before dependency kinds existed; run `carina state refresh 'infra/production project'` to record them, then plan again."
        );
    }

    #[test]
    fn review_4327_input_rule_plan_reason_sanitizes_construction() {
        let kind = PlanErrorKind::InputRule {
            path: "name".into(),
            code: "test.rule".into(),
            reason: "\x1b[2J".into(),
            context: crate::input_rules::InputWriteContext::Create,
        };
        assert_eq!(
            render_plan_error_kind(kind),
            r"cannot create: name [test.rule]: \u{1b}[2J"
        );
    }

    #[test]
    fn review_4327_input_rule_plan_reason_sanitizes_deserialization() {
        let kind: PlanErrorKind = serde_json::from_value(serde_json::json!({
            "InputRule": {
                "path": "name",
                "code": "test.rule",
                "reason": "\x1b[2J",
                "context": "Create",
            }
        }))
        .unwrap();
        assert_eq!(
            serde_json::to_value(&kind).unwrap()["InputRule"]["reason"],
            r"\u{1b}[2J"
        );
        assert_eq!(
            render_plan_error_kind(kind),
            r"cannot create: name [test.rule]: \u{1b}[2J"
        );
    }

    #[test]
    fn review_4327_input_rule_plan_reason_bounds_construction_and_deserialization() {
        use crate::provider_text::{DiagnosticText, MAX_PROVIDER_TEXT_BYTES};

        let raw = format!("\x1b[2J{}", "é".repeat(MAX_PROVIDER_TEXT_BYTES));
        let expected = DiagnosticText::new(&raw);
        assert!(expected.contains("… (truncated, "));
        let constructed = PlanErrorKind::InputRule {
            path: "name".into(),
            code: "test.rule".into(),
            reason: raw.clone().into(),
            context: crate::input_rules::InputWriteContext::Create,
        };
        let decoded: PlanErrorKind = serde_json::from_value(serde_json::json!({
            "InputRule": {
                "path": "name",
                "code": "test.rule",
                "reason": raw,
                "context": "Create",
            }
        }))
        .unwrap();
        for kind in [constructed, decoded] {
            let PlanErrorKind::InputRule { reason, .. } = &kind else {
                panic!("expected an input-rule error");
            };
            assert!(reason.len() <= MAX_PROVIDER_TEXT_BYTES);
            assert_eq!(reason.as_str(), expected.as_str());
            let encoded = serde_json::to_value(&kind).unwrap();
            assert_eq!(encoded["InputRule"]["reason"], expected.as_str());
            let round_trip: PlanErrorKind = serde_json::from_value(encoded).unwrap();
            assert_eq!(
                round_trip, kind,
                "the original truncation marker must survive"
            );
            assert_eq!(
                render_plan_error_kind(kind),
                format!("cannot create: name [test.rule]: {expected}")
            );
        }
    }

    #[test]
    fn provider_text_plan_constraint_projection_sanitizes_metadata_labels() {
        let raw = format!("field\x1b[2J\u{9b}{}", "x".repeat(20 * 1024));
        let kind = PlanErrorKind::ResolvedValueConstraint {
            attributes: vec![raw.clone()],
            origins: vec![],
            message: "invalid value".into(),
        };
        let rendered = render_plan_error_kind(kind);
        assert!(!rendered.contains(['\x1b', '\u{9b}']));
        assert!(rendered.len() <= crate::provider_text::MAX_PROVIDER_TEXT_BYTES);
        assert!(rendered.contains("truncated,"));
    }

    #[test]
    fn provider_text_recovery_hint_preserves_raw_current_identifier() {
        let raw = "\x1b]52;c;ZXZpbA==\x07\x1b[2J";
        let id = ResourceId::with_identity("test.Resource", "example");
        let error = PlanError::require_deposed_provider_identifier(
            &id,
            &DeposedKey::new_unique(),
            "",
            Some(raw),
        )
        .unwrap_err();
        let rendered = error.display_with_project_dir(Path::new(".")).to_string();
        assert!(!rendered.contains(['\x1b', '\x07']));
        assert!(rendered.contains("provider identifier `\\u{1b}]52;c;ZXZpbA==\\u{7}\\u{1b}[2J`"));
        assert!(
            matches!(&error.kind, PlanErrorKind::MissingDeposedProviderIdentifier { key: _, current_identifier: Some(identifier) } if identifier.as_str() == raw)
        );
    }

    fn resolved(resource: Resource) -> ResolvedResource {
        ResolvedResource::new(resource.with_dependency_phase(()))
    }

    fn resolved_data_source(resource: DataSource) -> ResolvedDataSource {
        ResolvedDataSource::new(resource.with_dependency_phase(()))
    }

    fn absolute(binding: &str) -> crate::resource::AbsoluteBindingAddress {
        RootScope::new().resolve(RelativeBindingName::new(binding))
    }

    fn deserialize_plan(json: &str) -> SavedPlan {
        deserialize_plan_value(serde_json::from_str(json).unwrap())
    }

    fn replacement_fixture_registry() -> crate::schema::SchemaRegistry {
        let mut registry = crate::schema::SchemaRegistry::new();
        registry.insert(
            "",
            crate::schema::PatternResourceSchema::new("ec2.Vpc")
                .attribute(
                    crate::schema::PatternAttributeSchema::optional(
                        "name",
                        crate::schema::PatternAttributeType::string(),
                    )
                    .create_only()
                    .build(),
                )
                .with_unique_name_attribute("name")
                .validate()
                .unwrap(),
        );
        registry
    }

    fn deserialize_plan_value(value: serde_json::Value) -> SavedPlan {
        serde_json::from_value::<UnresolvedSavedPlan>(value)
            .unwrap()
            .resolve_with_schemas(&replacement_fixture_registry())
            .unwrap()
    }

    fn changed_create_only() -> ChangedCreateOnly {
        ChangedCreateOnly::new(vec!["cidr_block".to_string()]).unwrap()
    }

    fn cascade_ref_hints() -> Vec<(String, String)> {
        vec![("vpc_id".to_string(), "vpc.vpc_id".to_string())]
    }

    fn admitted_fixture() -> &'static CheckedReplacement<ResolvedResource> {
        static FIXTURE: std::sync::LazyLock<CheckedReplacement<ResolvedResource>> =
            std::sync::LazyLock::new(|| {
                let create = resolved(
                    Resource::new("ec2.Vpc", "vpc")
                        .with_root_binding("vpc")
                        .with_attribute(
                            "name",
                            Value::Concrete(crate::resource::ConcreteValue::String("main".into())),
                        ),
                );
                let mut target = create.as_resource().clone();
                target.directives.create_before_destroy = true;
                let gateway = ResolvedResourceId::with_provider_identity(
                    "mock",
                    "ec2.InternetGateway",
                    "internet_gateway",
                    None,
                );
                let old = crate::effect::DeferredReplaceDelete {
                    generation: crate::effect::EffectGeneration::Current,
                    id: ResolvedResourceId::with_identity("ec2.Vpc", "vpc-old"),
                    identifier: crate::effect::fixture_applied_identifier("vpc-123"),
                    directives: Directives::default(),
                    binding: Some(absolute("vpc")),
                    dependencies: crate::test_support::persisted([gateway.clone()]).into(),
                    explicit_dependencies: std::iter::once(gateway).collect(),
                    blocked_by_updates: Default::default(),
                    previous_attributes: previous_attributes(),
                };
                crate::replacement::resolve_replacement(
                    crate::replacement::ReplacementRequest::new(
                        create.replace_inner(target),
                        crate::effect::NonEmptyDeletes::try_new(vec![old]).unwrap(),
                    ),
                    &replacement_fixture_registry(),
                )
                .unwrap()
            });
        &FIXTURE
    }

    fn previous_attributes() -> BTreeMap<String, SnapshotValue> {
        std::collections::BTreeMap::from([(
            "cidr_block".to_string(),
            Value::Concrete(crate::resource::ConcreteValue::String("10.0.0.0/16".into())),
        )])
    }

    fn replacement_group(consumer_updates: ResolvedDependencies) -> ReplacementGroup {
        ReplacementGroup {
            replacement: admitted_fixture().clone(),
            changed_create_only: changed_create_only(),
            cascade_ref_hints: cascade_ref_hints(),
            consumer_updates,
        }
    }

    #[test]
    fn empty_plan() {
        let plan = Plan::new();
        assert!(plan.effects().is_empty());
        assert_eq!(plan.mutation_count(), 0);
        assert!(!plan.has_mutations());
    }

    /// carina#3270: a plan that holds only `Read` effects (data-source
    /// reads, with no managed-resource mutation) must report
    /// `has_mutations() == false`. The export-only apply path
    /// (`persist_exports_only`) gates on this; the old `is_empty()`
    /// check returned false for the same plan and mis-routed the
    /// run through the full resource-apply pipeline.
    #[test]
    fn read_only_plan_has_no_mutations() {
        let mut plan = Plan::new();
        plan.add(Effect::Read {
            resource: resolved_data_source(DataSource::with_provider(
                "aws",
                "iam.Roles",
                "admin_access_roles",
                None,
            )),
        });
        // `effects().is_empty()` is false — Read counts as a present effect.
        assert!(!plan.effects().is_empty());
        // But there is no mutation, so the export-only fast path
        // must take this plan.
        assert!(!plan.has_mutations());
        assert_eq!(plan.mutation_count(), 0);
    }

    #[test]
    fn plan_with_create_has_mutations() {
        let mut plan = Plan::new();
        plan.add(Effect::Create(resolved(Resource::new(
            "acm.Certificate",
            "cert",
        ))));
        assert!(plan.has_mutations());
        assert_eq!(plan.mutation_count(), 1);
    }

    #[test]
    fn abandoned_generations_are_state_mutations_without_double_counting_remove() {
        let mut plan = Plan::new();
        let row = ResolvedResourceId::with_provider_identity("mock", "test.resource", "a", None);
        let old_route = ResolvedResourceId::with_provider_identity(
            "mock",
            "test.resource",
            "a",
            Some("old".to_string()),
        );
        let first = DeposedKey::new_unique();
        plan.abandon_deposed_generation(old_route.clone(), first.clone());
        plan.abandon_deposed_generation(old_route.clone(), first);
        plan.abandon_deposed_generation(old_route, DeposedKey::new_unique());
        assert!(plan.effects().is_empty());
        assert!(plan.has_mutations());
        assert_eq!(plan.mutation_count(), 2);
        let classified = crate::classified_plan::ClassifiedPlan::for_test_plan(&plan);
        assert!(classified.has_action_changes());
        assert_eq!(classified.summary().remove, 2);
        assert_eq!(classified.summary().delete, 0);

        plan.add(Effect::Remove { id: row.clone() });
        assert!(plan.has_mutations());
        assert_eq!(plan.mutation_count(), 1);
        assert_eq!(plan.abandoned_deposed_generations_for_row(&row).count(), 2);
        let classified = crate::classified_plan::ClassifiedPlan::for_test_plan(&plan);
        assert!(classified.has_action_changes());
        assert_eq!(classified.summary().remove, 1);
        assert_eq!(
            classified
                .standalone_abandoned_deposed_generations()
                .count(),
            0
        );
    }

    #[test]
    fn plan_summary_counts_wait() {
        use crate::wait::predicate::{AttrPath, WaitPredicate};
        use std::time::Duration;

        let mut plan = Plan::new();
        plan.add(Effect::Create(resolved(Resource::new(
            "acm.Certificate",
            "cert",
        ))));
        plan.add(Effect::Wait {
            id: crate::resource::ResolvedResourceId::with_identity("__wait", "cert_issued"),
            target_id: crate::wait::ManagedWaitTarget::new(&resolved(Resource::new(
                "acm.Certificate",
                "cert",
            ))),
            until: WaitPredicate::equals(
                AttrPath::single("status"),
                serde_json::from_value::<crate::wait::WaitRhs>(
                    serde_json::json!({"String": "'ISSUED'"}),
                )
                .unwrap(),
            )
            .unwrap(),
            until_surface: "cert.status == ISSUED".to_string(),
            timeout: Duration::from_secs(60),
            interval: Duration::from_secs(5),
            explicit_dependencies: Default::default(),
        });
        let summary = plan.summary();
        assert_eq!(summary.create, 1);
        assert_eq!(summary.wait, 1);
    }

    #[test]
    fn plan_summary() {
        let mut plan = Plan::new();
        plan.add(Effect::Create(resolved(Resource::new("s3.Bucket", "a"))));
        plan.add(Effect::Create(resolved(Resource::new("s3.Bucket", "b"))));
        plan.add(Effect::Delete {
            id: crate::resource::ResolvedResourceId::new(
                crate::resource::ResourceId::with_identity("s3.Bucket", "c"),
            ),
            identifier: crate::effect::fixture_applied_identifier("c"),
            generation: crate::effect::EffectGeneration::Current,
            directives: crate::resource::Directives::default(),
            binding: None,
            dependencies: Default::default(),
            explicit_dependencies: Default::default(),
            blocked_by_updates: Default::default(),
        });

        let summary = plan.summary();
        assert_eq!(summary.create, 2);
        assert_eq!(summary.delete, 1);
    }

    #[test]
    fn plan_summary_counts_decomposed_replacement_as_replace() {
        let mut plan = Plan::new();
        plan.add(Effect::Create(resolved(Resource::new(
            "ec2.Subnet",
            "subnet",
        ))));
        plan.add_replacement(replacement_group(Default::default()));

        let summary = plan.summary();
        assert_eq!(summary.create, 1);
        assert_eq!(summary.replace, 1);
        assert_eq!(summary.delete, 0);
    }

    #[test]
    fn plan_summary_records_deferred_adds() {
        use crate::parser::ForBinding;
        let template_resource = Resource::new("aws.route53.RecordSet", "ignored");
        let deferred = crate::parser::DeferredForExpression::new(
            None,
            1,
            "for (_, opt) in cert.domain_validation_options".to_string(),
            crate::parser::DeferredForTarget::bound(
                crate::resource::absolute_binding_address_for_test("validation_records"),
            )
            .expect("fixture binding is valid"),
            Value::root_resource_ref("cert", "domain_validation_options", Vec::new()),
            ForBinding::Indexed("_".into(), "opt".to_string()),
            template_resource,
        );
        let mut plan = Plan::new();
        plan.add(Effect::Create(resolved(
            Resource::new("acm.Certificate", "cert").with_root_binding("cert"),
        )));
        plan.add(Effect::DeferredCreate(crate::test_support::compiled_loop(
            Box::new(deferred),
        )));

        let summary = plan.summary();
        assert_eq!(summary.create, 1);
        assert_eq!(summary.deferred.len(), 1);
        assert_eq!(summary.deferred[0].upstream_binding, "cert");
        assert_eq!(summary.deferred[0].action, DeferredSummaryAction::Add);
        assert!(summary.to_string().contains("1 to create"));
        assert_eq!(
            summary.deferred_lines(),
            vec!["N to add after cert applies."]
        );
    }

    #[test]
    fn plan_summary_excludes_deferred_replace_from_totals() {
        use crate::effect::{DeferredReplaceDelete, NonEmptyDeletes};
        use crate::parser::{ExpandedDeferredForExpression as DeferredForExpression, ForBinding};
        use crate::resource::{Directives, ResourceId};
        let template_resource = Resource::new("aws.route53.RecordSet", "ignored");
        let template = DeferredForExpression::new(
            None,
            1,
            "for (_, opt) in cert.domain_validation_options".to_string(),
            crate::parser::DeferredForTarget::bound(
                crate::resource::absolute_binding_address_for_test("validation_records"),
            )
            .expect("fixture binding is valid"),
            Value::root_resource_ref("cert", "domain_validation_options", Vec::new()),
            ForBinding::Indexed("_".into(), "opt".to_string()),
            template_resource,
        );
        let deletes = (0..3)
            .map(|idx| DeferredReplaceDelete {
                generation: crate::effect::EffectGeneration::Current,
                previous_attributes: Default::default(),
                id: crate::resource::ResolvedResourceId::new(ResourceId::with_identity(
                    "route53.RecordSet",
                    crate::resource::ResourceIdentity::try_from(format!(
                        "validation_records[{idx}]"
                    ))
                    .unwrap(),
                )),
                identifier: crate::effect::fixture_applied_identifier(format!("record-{idx}")),
                directives: Directives::default(),
                binding: Some(absolute(&format!("validation_records[{idx}]"))),
                dependencies: Default::default(),
                explicit_dependencies: Default::default(),
                blocked_by_updates: Default::default(),
            })
            .collect();

        let mut plan = Plan::new();
        plan.add(Effect::DeferredReplace(Box::new(
            crate::test_support::compiled_replace(
                NonEmptyDeletes::try_new(deletes).expect("fixture has deletes"),
                Box::new(template),
            ),
        )));

        let summary = plan.summary();
        assert_eq!(summary.replace, 0);
        assert_eq!(summary.delete, 0);
        assert_eq!(summary.deferred.len(), 1);
        assert_eq!(summary.deferred[0].upstream_binding, "cert");
        assert_eq!(summary.deferred[0].action, DeferredSummaryAction::Replace);
        assert_eq!(
            summary.deferred_lines(),
            vec!["N to replace after cert resolves."]
        );
    }

    #[test]
    fn plan_add_replacement_registers_create_delete_and_display_atomically() {
        let consumer_updates: ResolvedDependencies = std::iter::once(
            ResolvedResourceId::with_identity("ec2.Subnet", "subnet_update"),
        )
        .collect();
        let group = replacement_group(consumer_updates.clone());
        let expected_changed_create_only = group.changed_create_only.clone();
        let expected_cascade_ref_hints = group.cascade_ref_hints.clone();
        let expected_previous_attributes = group.replacement.old_instances()[0]
            .previous_attributes
            .clone();

        let mut plan = Plan::new();
        plan.add_replacement(group);

        assert_eq!(plan.effects().len(), 2);
        assert!(matches!(plan.effects()[0], Effect::Create(_)));
        match &plan.effects()[1] {
            Effect::Delete {
                blocked_by_updates, ..
            } => assert_eq!(blocked_by_updates, &consumer_updates),
            other => panic!("expected Delete effect, got {other:?}"),
        }

        assert_eq!(plan.replace_display.len(), 1);
        let metadata = &plan.replace_display[0];
        assert_eq!(metadata.create_idx, 0);
        assert_eq!(metadata.delete_idx, 1);
        assert!(metadata.create_before_destroy);
        assert_eq!(metadata.changed_create_only, expected_changed_create_only);
        assert_eq!(metadata.cascade_ref_hints, expected_cascade_ref_hints);
        crate::assert_differ_eq!(metadata.previous_attributes, expected_previous_attributes);
    }

    #[test]
    fn replace_display_info_exposes_display_fields_without_metadata_visibility() {
        let mut plan = Plan::new();
        plan.add_replacement(replacement_group(Default::default()));

        let info = plan
            .replace_display_info()
            .next()
            .expect("replacement display info");
        let expected_changed = changed_create_only();
        let expected_hints = cascade_ref_hints();
        let expected_previous_attributes = previous_attributes();

        assert_eq!(info.create_idx, 0);
        assert_eq!(info.delete_idx, 1);
        assert!(info.create_before_destroy);
        assert_eq!(info.changed_create_only, &*expected_changed);
        assert_eq!(info.cascade_ref_hints, expected_hints.as_slice());
        crate::assert_differ_eq!(info.previous_attributes, &expected_previous_attributes);
    }

    #[test]
    fn plan_add_replacement_preserves_existing_effects_indices() {
        let mut plan = Plan::new();
        plan.add(Effect::Create(resolved(Resource::new(
            "ec2.Subnet",
            "subnet-a",
        ))));
        plan.add(Effect::Create(resolved(Resource::new(
            "ec2.Subnet",
            "subnet-b",
        ))));

        plan.add_replacement(replacement_group(Default::default()));

        assert_eq!(plan.effects().len(), 4);
        assert_eq!(plan.replace_display.len(), 1);
        assert_eq!(plan.replace_display[0].create_idx, 2);
        assert_eq!(plan.replace_display[0].delete_idx, 3);
    }

    #[test]
    fn plan_retain_remaps_replace_display_after_preceding_effect_removed() {
        let mut plan = Plan::new();
        plan.add(Effect::Create(resolved(Resource::new(
            "ec2.Subnet",
            "subnet-a",
        ))));
        plan.add_replacement(replacement_group(Default::default()));

        plan.retain(|effect| {
            !matches!(
                effect,
                Effect::Create(resource) if resource.id.resource_type == "ec2.Subnet"
            )
        });

        assert_eq!(plan.effects().len(), 2);
        assert_eq!(plan.replace_display.len(), 1);
        assert_eq!(plan.replace_display[0].create_idx, 0);
        assert_eq!(plan.replace_display[0].delete_idx, 1);
        assert!(matches!(plan.effects()[0], Effect::Create(_)));
        assert!(matches!(plan.effects()[1], Effect::Delete { .. }));
    }

    #[test]
    fn plan_retain_drops_replace_display_when_one_half_removed() {
        let mut plan = Plan::new();
        plan.add_replacement(replacement_group(Default::default()));

        plan.retain(|effect| !matches!(effect, Effect::Delete { .. }));

        assert_eq!(plan.effects().len(), 1);
        assert!(matches!(plan.effects()[0], Effect::Create(_)));
        assert!(plan.replace_display.is_empty());
    }

    #[test]
    fn plan_replace_display_round_trips_through_serde() {
        let mut plan = Plan::new();
        plan.add_replacement(replacement_group(
            std::iter::once(ResolvedResourceId::with_identity(
                "ec2.Subnet",
                "subnet_update",
            ))
            .collect(),
        ));
        let expected_replace_display = plan.replace_display.clone();

        let json = serde_json::to_string(&plan).unwrap();
        let deserialized = deserialize_plan(&json);

        assert_eq!(deserialized.effects().len(), 2);
        crate::assert_differ_eq!(deserialized.replace_display, expected_replace_display);
    }

    #[test]
    fn plan_admission_rejects_unchanged_plain_unique_name_on_cbd() {
        let mut plan = Plan::new();
        plan.add_replacement(replacement_group(Default::default()));
        plan.replacement_inputs.old_instances[0].attributes.insert(
            "name".into(),
            Value::Concrete(crate::resource::ConcreteValue::String("main".into())),
        );
        let error = plan
            .prepare_replacements(&replacement_fixture_registry())
            .unwrap_err();
        assert!(
            matches!(error.cause, CreateBeforeDestroyError::UnchangedUniqueName(ref cause) if cause.attribute == "name" && cause.value == "main")
        );
    }

    #[test]
    fn plan_admission_preserves_plain_unique_name_on_dbc() {
        let mut group = replacement_group(Default::default());
        let request = group.replacement.into_request();
        let mut target = request.target().as_resource().clone();
        target.directives.create_before_destroy = false;
        group.replacement = crate::replacement::resolve_replacement(
            request.map_target(|resource| resource.replace_inner(target)),
            &crate::schema::SchemaRegistry::new(),
        )
        .unwrap();

        let mut plan = Plan::new();
        plan.add_replacement(group);
        plan.prepare_replacements(&replacement_fixture_registry())
            .unwrap();

        let created = plan
            .effects()
            .iter()
            .find_map(|effect| match effect {
                Effect::Create(resource) => Some(resource),
                _ => None,
            })
            .expect("replacement keeps its create endpoint");
        crate::assert_differ_eq!(
            created.get_attr("name"),
            Some(&Value::Concrete(crate::resource::ConcreteValue::String(
                "main".into()
            )))
        );
        assert!(
            !plan
                .replace_display_info()
                .next()
                .unwrap()
                .create_before_destroy
        );
    }

    #[test]
    fn plan_error_kind_display_pins_prevent_destroy_actions() {
        let cases = [
            (
                PreventDestroyAction::Replace,
                "resource has prevent_destroy set, but the plan would replace it (which requires destroying the old resource)",
            ),
            (
                PreventDestroyAction::Delete,
                "resource has prevent_destroy set, but the plan would delete it",
            ),
            (
                PreventDestroyAction::DeleteRemovedFromConfiguration,
                "resource has prevent_destroy set, but the plan would delete it (resource removed from configuration)",
            ),
            (
                PreventDestroyAction::CascadeReplace,
                "resource has prevent_destroy set, but cascade from a replaced dependency would replace it (which requires destroying the old resource)",
            ),
        ];

        for (action, expected) in cases {
            assert_eq!(
                render_plan_error_kind(PlanErrorKind::PreventDestroy {
                    action,
                    source: PreventDestroySource::ExplicitDirective,
                }),
                expected
            );
        }
    }

    #[test]
    fn plan_error_kind_display_pins_schema_default_prevent_destroy_actions() {
        let opt_out = "to allow this, write `directives { prevent_destroy = false }`";
        let cases = [
            (
                PreventDestroyAction::Replace,
                "resource type is protected from destruction by default, but the plan would replace it (which requires destroying the old resource)",
            ),
            (
                PreventDestroyAction::Delete,
                "resource type is protected from destruction by default, but the plan would delete it",
            ),
            (
                PreventDestroyAction::DeleteRemovedFromConfiguration,
                "resource type is protected from destruction by default, but the plan would delete it (resource removed from configuration)",
            ),
            (
                PreventDestroyAction::CascadeReplace,
                "resource type is protected from destruction by default, but cascade from a replaced dependency would replace it (which requires destroying the old resource)",
            ),
        ];

        for (action, prefix) in cases {
            assert_eq!(
                render_plan_error_kind(PlanErrorKind::PreventDestroy {
                    action,
                    source: PreventDestroySource::SchemaDefault,
                }),
                format!("{prefix}; {opt_out}")
            );
        }
    }

    #[test]
    fn plan_error_kind_display_delegates_schema_not_registered_error() {
        let error = SchemaNotRegisteredError {
            resource_type: "ec2.Vpc".to_string(),
            resource_identity: "vpc".to_string(),
        };
        let expected = error.to_string();

        assert_eq!(
            render_plan_error_kind(PlanErrorKind::SchemaNotRegistered(error)),
            expected
        );
        assert_eq!(
            expected,
            "no schema registered for resource type 'ec2.Vpc'; cannot plan create_before_destroy"
        );
    }

    #[test]
    fn plan_error_kind_display_delegates_replacement_cannot_coexist_error() {
        let error = ReplacementCannotCoexistError {
            resource_type: "ec2.Vpc".to_string(),
            resource_identity: "vpc".to_string(),
        };
        let expected = error.to_string();

        assert_eq!(
            render_plan_error_kind(PlanErrorKind::ReplacementCannotCoexist(error)),
            expected
        );
        assert_eq!(
            expected,
            "resource type 'ec2.Vpc' does not support create_before_destroy: the replacement cannot coexist with the original"
        );
    }

    #[test]
    fn create_outcome_unknown_error_has_parseable_import_and_forget_hint() {
        let resource = ResourceId::with_provider_identity(
            "awscc",
            "ec2.Vpc",
            "main-vpc",
            Some("management".to_string()),
        );
        let failure = crate::provider::CreateAttempt::new(resource)
            .0
            .outcome_unknown(
                crate::provider::EgressSent::for_test(),
                crate::provider::ProviderError::api_error("guest trapped"),
            );
        let crate::provider::CreateFailureKind::OutcomeUnknown { unknown, .. } =
            failure.into_kind()
        else {
            panic!("fixture must retain the unknown create outcome");
        };
        let error = PlanError::create_outcome_unknown(&unknown);
        let rendered = error.display_with_project_dir(Path::new(".")).to_string();

        assert_eq!(
            rendered,
            "awscc.ec2.Vpc.main-vpc: the create may have reached the cloud or been recorded but never sent; its outcome is unknown; if it exists: import { to = awscc.ec2.Vpc \"main-vpc\" id = \"…\" }; if it doesn't: carina state forget awscc.ec2.Vpc main-vpc"
        );
        let import = rendered
            .split_once("if it exists: ")
            .and_then(|(_prefix, resolutions)| resolutions.split_once("; if it doesn't:"))
            .map(|(import, _forget)| import)
            .expect("the rendered hint must contain both resolution branches");

        crate::parser::parse(
            import,
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("the rendered single-line import form must parse");
    }

    #[test]
    fn create_outcome_unknown_hint_renders_issued_names_and_redacts_secret_hashes() {
        let secret = "secret-prefix-issued12";
        let hash = crate::resource::RedactedSecretHash::generate(secret.as_bytes());
        for (issued_names, sent) in [
            (None, ""),
            (Some(serde_json::json!({})), ""),
            (
                Some(serde_json::json!({"name": "a-804a0f92"})),
                "; sent name = \"a-804a0f92\"",
            ),
            (
                Some(serde_json::json!({
                    "name": {"$secret": hash.encoded_digest()}
                })),
                "; sent name = (secret)",
            ),
        ] {
            let mut current = serde_json::json!({
                "kind": "create_outcome_unknown",
                "started_at": "2026-10-23T08:00:00Z",
            });
            if let Some(names) = &issued_names {
                current["issued_names"] = names.clone();
            }
            let unknown = serde_json::from_value::<crate::state_document::DecodedResourceState>(
                serde_json::json!({
                    "provider": "mock",
                    "resource_type": "test.resource",
                    "identity": "r",
                    "current": current,
                }),
            )
            .unwrap();
            let crate::state_document::CurrentInstance::CreateOutcomeUnknown { unknown } =
                unknown.current()
            else {
                panic!("unknown fixture")
            };
            let error = PlanError::create_outcome_unknown(unknown);
            let rendered = error.display_with_project_dir(Path::new(".")).to_string();
            assert_eq!(
                rendered,
                format!(
                    "mock.test.resource.r: the create may have reached the cloud or been recorded but never sent; its outcome is unknown{sent}; if it exists: import {{ to = mock.test.resource \"r\" id = \"…\" }}; if it doesn't: carina state forget mock.test.resource r"
                )
            );
            assert!(!rendered.contains(&hash.encoded_digest()));
            assert!(!rendered.contains(secret));

            // Changing the Rust variant shape must preserve saved-plan JSON,
            // including omission of legacy missing issued-name records.
            let mut expected =
                serde_json::json!({"CreateOutcomeUnknown": {"resource": unknown.id()}});
            if let Some(names) = issued_names {
                expected["CreateOutcomeUnknown"]["issued_names"] = names;
            }
            assert_eq!(serde_json::to_value(&error.kind).unwrap(), expected);
            let round_trip: PlanErrorKind = serde_json::from_value(expected).unwrap();
            assert_eq!(round_trip, error.kind);
        }
    }

    #[test]
    fn create_outcome_unknown_error_keeps_outcome_address_and_issued_names() {
        let unknown = serde_json::from_value::<crate::state_document::DecodedResourceState>(
            serde_json::json!({
                "provider": "mock",
                "resource_type": "test.resource",
                "identity": "original",
                "current": {
                    "kind": "create_outcome_unknown",
                    "started_at": "2026-10-23T08:00:00Z",
                    "issued_names": {"name": "a-issued12"},
                },
            }),
        )
        .unwrap();
        let crate::state_document::CurrentInstance::CreateOutcomeUnknown { unknown } =
            unknown.current()
        else {
            panic!("unknown fixture")
        };
        let error = PlanError::create_outcome_unknown(unknown);
        assert_eq!(&error.resource_id, unknown.id());
        let PlanErrorKind::CreateOutcomeUnknown(recovery) = &error.kind else {
            panic!("recovery must retain the outcome-unknown classification");
        };
        assert_eq!(recovery.resource(), unknown.id());
        assert_eq!(recovery.issued_names(), unknown.issued_names());
        let rendered = error.display_with_project_dir(Path::new(".")).to_string();
        assert!(
            rendered.contains("sent name = \"a-issued12\""),
            "{rendered}"
        );
        assert!(
            rendered.contains("import { to = mock.test.resource \"original\""),
            "{rendered}"
        );
    }

    fn unusable_current(identity: &str, kind: &str) -> crate::resource::Current {
        let current = match kind {
            "missing_identifier" => serde_json::json!({
                "kind": kind, "attributes": {}, "nested_write_only": {},
            }),
            "create_in_flight" => serde_json::json!({
                "kind": kind, "started_at": "2026-10-23T08:00:00Z",
                "envelope": {
                    "token": "pending", "identifier": "issued-id",
                    "write_only": {}, "secrets": {}, "issued_names": {},
                },
            }),
            "create_outcome_unknown" => serde_json::json!({
                "kind": kind, "started_at": "2026-10-23T08:00:00Z",
                "issued_names": {"name": "a-issued12"},
            }),
            _ => panic!("fixture must be unusable"),
        };
        let row: crate::state_document::DecodedResourceState =
            serde_json::from_value(serde_json::json!({
                "provider": "mock", "resource_type": "test.resource", "identity": identity,
                "current": current,
            }))
            .unwrap();
        crate::state_document::current_from_state_row(
            &row.id(),
            row.current(),
            &crate::resource::StateDestroyDependencies::default(),
        )
    }

    fn unusable_error(current: &crate::resource::Current) -> PlanError {
        match current {
            crate::resource::Current::MissingIdentifier(row) => {
                PlanError::missing_provider_identifier(row)
            }
            crate::resource::Current::CreateInFlight(row) => {
                PlanError::create_in_flight_orphan(row)
            }
            crate::resource::Current::CreateOutcomeUnknown(row) => {
                PlanError::create_outcome_unknown(row)
            }
            _ => panic!("fixture must be unusable"),
        }
    }

    fn authored_move(from: &ResourceId, to: &str) -> crate::effect::ResolvedMove {
        crate::effect::ResolvedMove::from_moved_block(
            &crate::parser::MovedAddresses::new(
                from.provider.clone(),
                from.resource_type.clone(),
                from.identity().unwrap().clone(),
                crate::resource::ResourceIdentity::new(to),
            ),
            &crate::state_document::StateRowId::for_test(ResolvedResourceId::new(from.clone())),
        )
        .unwrap()
    }

    #[test]
    fn unusable_move_sources_retain_only_authored_diagnostic_evidence() {
        use crate::effect::{MoveEdge, ResolvedMove};
        use crate::resource::{Current, DifferEq};

        for kind in [
            "missing_identifier",
            "create_in_flight",
            "create_outcome_unknown",
        ] {
            let original = unusable_current("old", kind);
            let authored = authored_move(original.id(), "new");
            let plain = authored.clone().into_edge();
            let replay: MoveEdge =
                serde_json::from_value(serde_json::to_value(&plain).unwrap()).unwrap();
            let detected = ResolvedMove::from_detected_rename(
                MoveEdge::for_test(authored.from().clone(), authored.from().clone(), None),
                "new".into(),
            );
            let expected = unusable_error(&unusable_current("new", kind));
            assert!(matches!(
                (kind, &expected.kind),
                (
                    "missing_identifier",
                    PlanErrorKind::MissingProviderIdentifier
                ) | ("create_in_flight", PlanErrorKind::CreateInFlightOrphan)
                    | (
                        "create_outcome_unknown",
                        PlanErrorKind::CreateOutcomeUnknown(_)
                    )
            ));
            for authority in [plain.authority(), replay.authority(), detected.authority()] {
                let mut row = original.clone();
                row.rebind_for_move(&authority).unwrap();
                assert_eq!(unusable_error(&row), expected);
            }

            let mut live = original.clone();
            live.rebind_for_move(&authored.authority()).unwrap();
            let error = unusable_error(&live);
            assert_eq!(&error.resource_id, original.id());
            let PlanErrorKind::UnusableMoveSource(source) = &error.kind else {
                panic!("authored moves must retain their stored source");
            };
            assert_eq!(source.from(), original.id());
            assert_eq!(source.to(), live.id());
            assert!(serde_json::to_value(&error.kind).is_err());

            let mut replayed = original.clone();
            replayed.rebind_for_move(&replay.authority()).unwrap();
            assert!(live.differ_eq(&replayed));
            match (&live, &replayed) {
                (Current::CreateInFlight(left), Current::CreateInFlight(right)) => {
                    assert_eq!(
                        left.clone().into_provider_record_for_test(),
                        right.clone().into_provider_record_for_test()
                    );
                    assert_eq!(
                        serde_json::to_value(left).unwrap(),
                        serde_json::to_value(right).unwrap()
                    );
                }
                (Current::CreateOutcomeUnknown(left), Current::CreateOutcomeUnknown(right)) => {
                    assert_eq!(left, right);
                    assert_eq!(
                        serde_json::to_value(left).unwrap(),
                        serde_json::to_value(right).unwrap()
                    );
                }
                (Current::MissingIdentifier(left), Current::MissingIdentifier(right)) => {
                    assert_eq!(
                        serde_json::to_value(left.state()).unwrap(),
                        serde_json::to_value(right.state()).unwrap()
                    );
                }
                _ => panic!("rebinding must preserve the current variant"),
            }

            let mut restored = live.clone();
            restored.restore_move_source(&authored.authority()).unwrap();
            assert_eq!(unusable_error(&restored), unusable_error(&original));

            let detected = ResolvedMove::from_detected_rename(plain, "final".into());
            live.rebind_for_move(&detected.authority()).unwrap();
            let error = unusable_error(&live);
            assert_eq!(&error.resource_id, original.id());
            let PlanErrorKind::UnusableMoveSource(source) = &error.kind else {
                panic!("detected renames must retain earlier authored evidence");
            };
            assert_eq!(source.from(), original.id());
            assert_eq!(source.to(), live.id());

            live.restore_move_source(&detected.authority()).unwrap();
            assert_eq!(unusable_error(&live), expected);
        }
    }

    #[test]
    fn unusable_move_outcome_unknown_quotes_addresses_and_retains_sent_names() {
        let mut current = unusable_current("old \"bucket\"", "create_outcome_unknown");
        let authored = authored_move(current.id(), "new \"bucket\"");
        current.rebind_for_move(&authored.authority()).unwrap();
        let error = unusable_error(&current);
        assert_eq!(
            error
                .display_with_project_dir(Path::new("infra/production project"))
                .to_string(),
            r#"mock.test.resource.old "bucket": the create may have reached the cloud or been recorded but never sent; its outcome is unknown, so the `moved` block cannot move it to mock.test.resource "new \"bucket\""; sent name = "a-issued12"; if it exists: delete the `moved` block and add removed { from = mock.test.resource "old \"bucket\"" } and import { to = mock.test.resource "new \"bucket\"" id = "…" }; if it doesn't: carina state forget mock.test.resource 'old "bucket"' 'infra/production project'"#,
        );
    }

    #[test]
    fn create_outcome_unknown_forget_hint_keeps_the_project_dir() {
        let resource = ResourceId::with_provider_identity(
            "awscc",
            "ec2.Vpc",
            "main vpc",
            Some("management".to_string()),
        );
        let failure = crate::provider::CreateAttempt::new(resource)
            .0
            .outcome_unknown(
                crate::provider::EgressSent::for_test(),
                crate::provider::ProviderError::api_error("guest trapped"),
            );
        let crate::provider::CreateFailureKind::OutcomeUnknown { unknown, .. } =
            failure.into_kind()
        else {
            panic!("fixture must retain the unknown create outcome");
        };
        let error = PlanError::create_outcome_unknown(&unknown);

        assert!(
            error
                .display_with_project_dir(std::path::Path::new("infra/production project"))
                .to_string()
                .ends_with(
                    "if it doesn't: carina state forget awscc.ec2.Vpc 'main vpc' 'infra/production project'"
                )
        );
    }

    #[test]
    fn plan_error_kind_display_pins_wait_errors() {
        assert_eq!(
            render_plan_error_kind(PlanErrorKind::WaitTargetMissing {
                wait_binding: "cert_issued".to_string(),
                target: "cert".to_string(),
            }),
            "wait `cert_issued`: target binding `cert` is not a known resource"
        );
        assert_eq!(
            render_plan_error_kind(PlanErrorKind::WaitTargetIsDataSource {
                wait_binding: "roles_ready".to_string(),
                target: "roles".to_string(),
            }),
            "wait `roles_ready`: target binding `roles` is a data source; wait targets must be managed resources"
        );
        assert_eq!(
            render_plan_error_kind(PlanErrorKind::WaitPredicateInvalid {
                wait_binding: "cert_issued".to_string(),
                reason: "invalid predicate attribute path: empty attribute path".into(),
            }),
            "wait `cert_issued`: invalid predicate attribute path: empty attribute path"
        );
    }

    #[test]
    fn saved_plan_rejects_non_wait_satisfied_wait_scheduler_ids() {
        let wait_id = crate::resolved_graph::wait_scheduler_id(&absolute("ready"));
        for scheduler_id in [
            ResolvedResourceId::with_provider_identity("mock", "test.resource", "r", None),
            ResolvedResourceId::with_identity("test.resource", "r"),
            ResolvedResourceId::with_identity("__lookup", "ready"),
            ResolvedResourceId::with_provider_identity("mock", "__wait", "ready", None),
            ResolvedResourceId::with_provider_identity(
                "",
                "__wait",
                "ready",
                Some("instance".into()),
            ),
        ] {
            let error = serde_json::from_value::<UnresolvedSavedPlan>(serde_json::json!({
                "effects": [],
                "satisfied_waits": [
                    { "scheduler_id": wait_id },
                    { "scheduler_id": scheduler_id },
                ],
            }))
            .expect_err("a non-wait scheduler id must be rejected during saved-plan decoding");

            assert!(
                error
                    .to_string()
                    .contains("satisfied wait scheduler_id must be a wait scheduler id"),
                "{scheduler_id}: {error}",
            );
        }
    }

    #[test]
    fn saved_plan_decodes_wait_satisfied_wait_scheduler_id() {
        let scheduler_id = crate::resolved_graph::wait_scheduler_id(&absolute("ready"));
        let plan = serde_json::from_value::<UnresolvedSavedPlan>(serde_json::json!({
            "effects": [],
            "satisfied_waits": [{ "scheduler_id": scheduler_id }],
        }))
        .expect("a wait scheduler id must decode successfully");

        assert_eq!(plan.satisfied_waits.len(), 1);
        assert_eq!(
            plan.satisfied_waits[0].scheduler_id(),
            scheduler_id.as_resolved()
        );
    }

    #[test]
    fn plan_without_replace_display_field_deserializes_to_empty() {
        let mut plan = Plan::new();
        plan.add(Effect::Create(resolved(Resource::new(
            "s3.Bucket",
            "bucket",
        ))));
        plan.add_error(PlanError::new(
            ResourceId::with_identity("s3.Bucket", "bucket"),
            PlanErrorKind::WaitTargetMissing {
                wait_binding: "wait_bucket".to_string(),
                target: "bucket".to_string(),
            },
        ));

        let mut json = serde_json::to_value(&plan).unwrap();
        let object = json.as_object_mut().unwrap();
        object.remove("replace_display");
        assert!(!object.contains_key("replace_display"));

        let deserialized = deserialize_plan_value(json);
        assert!(deserialized.replace_display.is_empty());
        assert_eq!(deserialized.effects().len(), 1);
        assert_eq!(deserialized.errors().len(), 1);
    }

    #[test]
    fn plan_serde_round_trip() {
        use crate::resource::ResourceId;

        let mut plan = Plan::new();
        plan.add(Effect::Create(resolved(Resource::new("s3.Bucket", "a"))));
        plan.add(Effect::Delete {
            id: crate::resource::ResolvedResourceId::new(ResourceId::with_identity(
                "s3.Bucket",
                "b",
            )),
            identifier: crate::effect::fixture_applied_identifier("b-id"),
            generation: crate::effect::EffectGeneration::Current,
            directives: crate::resource::Directives::default(),
            binding: None,
            dependencies: Default::default(),
            explicit_dependencies: Default::default(),
            blocked_by_updates: Default::default(),
        });

        let json = serde_json::to_string(&plan).unwrap();
        let deserialized = deserialize_plan(&json);
        assert_eq!(plan.effects().len(), deserialized.effects().len());
        let saved = SavedPlan::from(crate::test_support::snapshot_plan(&plan));
        crate::assert_differ_eq!(saved.effects(), deserialized.effects());
    }
}
