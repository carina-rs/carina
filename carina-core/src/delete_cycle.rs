//! Delete-cycle judgement at the final plan admission boundary.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;
use std::path::Path;

use crate::effect::deps::{DestroyWaitAlias, KeptDestroyTargets};
use crate::effect::{Effect, EffectGeneration};
use crate::executor::dependency_cycle_components;
use crate::hint::ProjectCommand;
use crate::live_readers::{KeptObject, LiveReader, LiveReaderUsage};
use crate::non_empty::NonEmptyVec;
use crate::plan::{PlanError, PlanErrorKind, state_block_address};
use crate::resource::{PlanValueKind, ResourceId};

const REMOVED_RESOURCE_GUIDANCE: &str = "to stop managing that resource without deleting it. The real resource remains, and the provider may refuse to delete the others while it uses them or they use it.";

/// The graph and its rejection policy must be selected together.
pub(crate) enum AdmissionPolicy<'a> {
    Apply,
    Destroy {
        aliases: &'a [DestroyWaitAlias],
        kept_targets: &'a KeptDestroyTargets,
    },
}

/// A delete endpoint without observed values or provider identifiers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeleteCycleMember {
    resource_id: ResourceId,
    display_label: String,
    generation: EffectGeneration,
}

impl DeleteCycleMember {
    fn generation_word(&self) -> &'static str {
        if self.generation.is_current() {
            "current"
        } else {
            "old"
        }
    }

    pub(crate) fn from_effect<S, V: PlanValueKind>(effect: &Effect<S, V>) -> Option<Self> {
        let Effect::Delete { id, generation, .. } = effect else {
            return None;
        };
        Some(Self {
            resource_id: id.as_inner().clone(),
            display_label: effect
                .binding_address()
                .map(|binding| binding.to_string())
                .unwrap_or_else(|| id.identity_display().to_string()),
            generation: generation.clone(),
        })
    }
}

impl fmt::Display for DeleteCycleMember {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if !self.generation.is_current() {
            f.write_str("the old object of ")?;
        }
        write!(f, "`{}`", self.resource_id)
    }
}

/// One closed delete path and, when present, a cycle of old objects inside its SCC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeleteCycle {
    members: NonEmptyVec<DeleteCycleMember>,
    old_cycle: Option<NonEmptyVec<DeleteCycleMember>>,
    removed_resource: Option<ResourceId>,
}

impl DeleteCycle {
    pub(crate) fn fmt_apply(&self, f: &mut fmt::Formatter<'_>, project_dir: &Path) -> fmt::Result {
        let apply = ProjectCommand::new("apply", project_dir);
        f.write_str("these resources cannot be deleted, because each of them must wait until another is deleted: ")?;
        for (index, member) in self.members.iter().enumerate() {
            if index > 0 {
                f.write_str(" -> ")?;
            }
            write!(f, "{member}")?;
        }
        write!(
            f,
            ".\nTo continue, do one of these, and then make this change again:\n  \
             - if one of them uses another through an attribute in `ignore_changes`: put its definition back if you removed it, take that attribute out of `ignore_changes`, and run `{apply}`. This sets the configured value, or replaces the resource, so first check that no other tool manages that value.\n  \
             - if an earlier apply failed partway: put the previous configuration back and run `{apply}` until it succeeds.\n  \
             - put the definitions back, change them so that one of these resources no longer uses another, including through `depends_on`, and run `{apply}`.\n\
             If that `{apply}` reports no changes, the recorded dependencies stay as they are: change one attribute of any resource and run `{apply}` again."
        )?;
        if let Some(resource_id) = &self.removed_resource {
            let address = state_block_address(resource_id);
            write!(
                f,
                "\nOr add `removed {{ from = {address} }}` in place of its definition, and take out every reference to it, {REMOVED_RESOURCE_GUIDANCE}"
            )?;
        }
        f.write_str("\nIf this error comes back after one of these, try another.")
    }

    fn fmt_destroy(&self, f: &mut fmt::Formatter<'_>, project_dir: &Path) -> fmt::Result {
        f.write_str("Circular dependency detected: ")?;
        for (index, member) in self.members.iter().enumerate() {
            if index > 0 {
                f.write_str(" -> ")?;
            }
            f.write_str(&member.display_label)?;
        }
        f.write_str(
            "\nThe recorded state and the current configuration together make these resources \
             depend on each other, so destroy cannot decide which one to delete first. \
             Nothing was deleted. This can happen after a failed apply. ",
        )?;
        let apply = ProjectCommand::new("apply", project_dir);
        let destroy = ProjectCommand::new("destroy", project_dir);
        if let Some(old_cycle) = &self.old_cycle {
            let refresh = ProjectCommand::new("state refresh", project_dir);
            write!(
                f,
                "These are old objects that replacements left behind, and no change of the configuration can release them. To continue: delete one of them outside Carina, run `{refresh}`, run `{apply}` with the definitions of these resources in place, then run `{destroy}`. The state records their identifiers.\nOld objects: "
            )?;
            // The closed path repeats its first member; list each object once.
            for (index, member) in old_cycle.as_slice()[..old_cycle.as_slice().len() - 1]
                .iter()
                .enumerate()
            {
                if index > 0 {
                    f.write_str(", ")?;
                }
                write!(f, "{member}")?;
            }
            return f.write_str(".");
        }
        write!(
            f,
            "To continue, do one of:\n  \
             - run `{apply}` until it succeeds, then run `{destroy}`\n  \
             - restore the previous configuration, run `{apply}`, then run `{destroy}`\n  \
             - if one of them uses another through an attribute in `ignore_changes`, \
             take that attribute out of `ignore_changes`, run `{apply}`, then run `{destroy}`; \
             this sets the configured value or replaces the resource\n\
             If that `{apply}` reports no changes, the recorded dependencies stay as they are: \
             change one attribute of any resource, run `{apply}`, then run `{destroy}`. \
             This does not release a value held through `ignore_changes`: \
             only taking that attribute out, or removing the use, does."
        )?;
        if let Some(resource_id) = &self.removed_resource {
            let address = state_block_address(resource_id);
            write!(
                f,
                "\nOr add `removed {{ from = {address} }}` (its definition can stay for `destroy`) and run `{destroy}`, {REMOVED_RESOURCE_GUIDANCE} Note its identifier from the state first, and delete it yourself outside Carina."
            )?;
        }
        f.write_str("\nIf this error comes back for the same resources, try another of these. If it names other resources, follow the new error as well.")
    }
}

/// Admission failures always contain at least one delete cycle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeleteCycles {
    cycles: NonEmptyVec<DeleteCycle>,
}

impl fmt::Display for DeleteCycles {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, cycle) in self.cycles.iter().enumerate() {
            if index > 0 {
                f.write_str("\n")?;
            }
            cycle.fmt_apply(f, Path::new("."))?;
        }
        Ok(())
    }
}

impl std::error::Error for DeleteCycles {}

impl DeleteCycles {
    pub fn into_plan_errors(self) -> Vec<PlanError> {
        self.cycles
            .into_vec()
            .into_iter()
            .map(|cycle| {
                PlanError::new(
                    cycle.members.as_slice()[0].resource_id.clone(),
                    PlanErrorKind::DeleteCycle(cycle),
                )
            })
            .collect()
    }

    /// Destroy historically reports the first cycle reached by its DFS.
    pub fn display_destroy_with_project_dir<'a>(
        &'a self,
        project_dir: &'a Path,
    ) -> impl fmt::Display + 'a {
        struct Display<'a>(&'a DeleteCycle, &'a Path);
        impl fmt::Display for Display<'_> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt_destroy(f, self.1)
            }
        }
        Display(&self.cycles.as_slice()[0], project_dir)
    }
}

/// A kept delete component that this plan would newly make irreleasable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeptDeleteCycle {
    members: NonEmptyVec<DeleteCycleMember>,
    kept: Vec<(DeleteCycleMember, Vec<LiveReader>)>,
}

impl KeptDeleteCycle {
    pub(crate) fn fmt_apply(&self, f: &mut fmt::Formatter<'_>, project_dir: &Path) -> fmt::Result {
        let apply = ProjectCommand::new("apply", project_dir);
        f.write_str("this change would leave old objects that Carina can never delete, because each of them must wait until another is deleted: ")?;
        for (index, member) in self.members.iter().enumerate() {
            if index > 0 {
                f.write_str(" -> ")?;
            }
            write!(
                f,
                "the {} object of `{}`",
                member.generation_word(),
                member.resource_id,
            )?;
        }
        f.write_str(".")?;
        for (member, readers) in &self.kept {
            write!(
                f,
                "\nThe {} object of `{}` would be kept, because {}.",
                member.generation_word(),
                member.resource_id,
                readers
                    .iter()
                    .map(LiveReader::reason)
                    .collect::<Vec<_>>()
                    .join("; "),
            )?;
        }
        write!(
            f,
            "\nTo continue, put the previous definitions back, do one of these in a separate `{apply}`, and then make this change again:\n  \
             - if one of them uses another through an attribute in `ignore_changes`: take that attribute out of `ignore_changes`. This sets the configured value, or replaces the resource, so first check that no other tool manages that value.\n  \
             - change one of them so that it no longer uses the other.\n  \
             - make each resource named above as still using one of them stop using it: take the attribute out of its `ignore_changes`, or let its unfinished create finish.\n\
             Doing both in one `{apply}` does not help, because the old objects keep the values they have.\n\
             If this error, or another one about objects that wait for each other, comes up after one of these, do another as well."
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeptDeleteCycles {
    cycles: NonEmptyVec<KeptDeleteCycle>,
}

impl fmt::Display for KeptDeleteCycles {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, cycle) in self.cycles.iter().enumerate() {
            if index > 0 {
                f.write_str("\n")?;
            }
            cycle.fmt_apply(f, Path::new("."))?;
        }
        Ok(())
    }
}

impl std::error::Error for KeptDeleteCycles {}

impl KeptDeleteCycles {
    pub fn into_plan_errors(self) -> Vec<PlanError> {
        self.cycles
            .into_vec()
            .into_iter()
            .map(|cycle| {
                PlanError::new(
                    cycle.members.as_slice()[0].resource_id.clone(),
                    PlanErrorKind::KeptDeleteCycle(cycle),
                )
            })
            .collect()
    }
}

pub(crate) fn judge_kept(
    members: &[DeleteCycleMember],
    edges: &HashMap<usize, BTreeSet<usize>>,
    objects: &[&KeptObject],
) -> Result<(), KeptDeleteCycles> {
    let deletes = (0..members.len()).collect();
    let direct_readers = |object: &KeptObject| {
        object
            .readers
            .iter()
            .filter(|reader| !matches!(reader.usage, LiveReaderUsage::KeptObject { .. }))
            .cloned()
            .collect::<Vec<_>>()
    };
    let cycles = dependency_cycle_components(edges, &deletes)
        .into_iter()
        .filter_map(|component| {
            let root = component
                .iter()
                .copied()
                .find(|&index| members[index].generation.is_current())?;
            let allowed = component.iter().copied().collect();
            let (_, path) = cycle_paths(
                &allowed,
                edges,
                std::slice::from_ref(&component),
                Some(root),
            )
            .pop()
            .expect("a cyclic component has a closed path through every member");
            let mut explained = HashSet::new();
            let mut kept = Vec::new();
            for &index in &component {
                if !members[index].generation.is_current() {
                    continue;
                }
                let direct = direct_readers(objects[index]);
                let (target, readers) = if !direct.is_empty() {
                    (index, direct)
                } else {
                    let mut target = &objects[index].resource_id;
                    let mut reader = &objects[index].readers[0];
                    while let LiveReaderUsage::KeptObject { because, .. } = &reader.usage {
                        target = &reader.resource_id;
                        reader = because;
                    }
                    match component.iter().copied().find(|&candidate| {
                        &objects[candidate].resource_id == target
                            && objects[candidate].readers.contains(reader)
                    }) {
                        Some(target) => (target, direct_readers(objects[target])),
                        None => (index, objects[index].readers.clone()),
                    }
                };
                if explained.insert(target) {
                    kept.push((members[target].clone(), readers));
                }
            }
            Some(KeptDeleteCycle {
                members: NonEmptyVec::from_vec(
                    path.into_iter()
                        .map(|index| members[index].clone())
                        .collect(),
                )
                .expect("a cycle path is closed and non-empty"),
                kept,
            })
        })
        .collect();
    match NonEmptyVec::from_vec(cycles) {
        Some(cycles) => Err(KeptDeleteCycles { cycles }),
        None => Ok(()),
    }
}

/// Judge only the supplied members and edges, independent of plan ownership.
pub(crate) fn judge(
    members: &[Option<DeleteCycleMember>],
    edges: &HashMap<usize, BTreeSet<usize>>,
    policy: &AdmissionPolicy<'_>,
    deferred_replace_teardowns: &HashSet<usize>,
) -> Result<(), DeleteCycles> {
    let deletes: HashSet<_> = members
        .iter()
        .enumerate()
        .filter_map(|(index, member)| member.as_ref().map(|_| index))
        .collect();
    let components = dependency_cycle_components(edges, &deletes);
    if components.is_empty() {
        return Ok(());
    }
    let old: HashSet<_> = deletes
        .iter()
        .copied()
        .filter(|&index| !members[index].as_ref().unwrap().generation.is_current())
        .collect();
    let old_components = dependency_cycle_components(edges, &old);
    let old_paths: HashMap<_, _> = cycle_paths(&old, edges, &old_components, None)
        .into_iter()
        .map(|(_, path)| (path[0], path))
        .collect();
    let member_path = |path: Vec<usize>| {
        NonEmptyVec::from_vec(
            path.into_iter()
                .map(|index| members[index].clone().unwrap())
                .collect(),
        )
        .expect("a cycle path is closed and non-empty")
    };
    let cycles = cycle_paths(&deletes, edges, &components, None)
        .into_iter()
        .filter_map(|(component, path)| {
            let old_path = components[component]
                .iter()
                .find_map(|member| old_paths.get(member));
            if old_path.is_some() && matches!(policy, AdmissionPolicy::Apply) {
                return None;
            }
            let removed_resource = components[component].iter().find_map(|&index| {
                let member = members[index].as_ref().unwrap();
                if !member.generation.is_current() || deferred_replace_teardowns.contains(&index) {
                    return None;
                }
                // A removed block spares only this current object, not its old objects.
                let remaining = components[component]
                    .iter()
                    .copied()
                    .filter(|&other| other != index)
                    .collect();
                dependency_cycle_components(edges, &remaining)
                    .is_empty()
                    .then(|| member.resource_id.clone())
            });
            Some(DeleteCycle {
                members: member_path(path),
                old_cycle: old_path.map(|path| member_path(path.clone())),
                removed_resource,
            })
        })
        .collect();
    match NonEmptyVec::from_vec(cycles) {
        Some(cycles) => Err(DeleteCycles { cycles }),
        None => Ok(()),
    }
}

/// Iterative form of destroy's DFS, preserving root, neighbor and member order.
/// Keep the first closed path per component, in discovery order.
/// With `through`, start there and close only through that member.
fn cycle_paths(
    allowed: &HashSet<usize>,
    edges: &HashMap<usize, BTreeSet<usize>>,
    components: &[Vec<usize>],
    through: Option<usize>,
) -> Vec<(usize, Vec<usize>)> {
    let component_of: HashMap<_, _> = components
        .iter()
        .enumerate()
        .flat_map(|(component, members)| members.iter().map(move |&node| (node, component)))
        .collect();
    let mut nodes: Vec<_> = match through {
        Some(root) => vec![root],
        None => allowed.iter().copied().collect(),
    };
    nodes.sort_unstable();
    let mut visited = HashSet::new();
    let mut active = HashMap::new();
    let mut path = Vec::new();
    let mut reported = HashSet::new();
    let mut paths = Vec::new();
    for root in nodes {
        let mut pending = vec![(root, false)];
        while let Some((node, exiting)) = pending.pop() {
            if exiting {
                active.remove(&node);
                path.pop();
            } else if let Some(&start) = active.get(&node) {
                if through.is_some_and(|root| node != root) {
                    continue;
                }
                let component = component_of[&node];
                if reported.insert(component) {
                    let mut closed = path[start..].to_vec();
                    closed.push(node);
                    paths.push((component, closed));
                }
            } else if visited.insert(node) {
                active.insert(node, path.len());
                path.push(node);
                pending.push((node, true));
                pending.extend(
                    edges
                        .get(&node)
                        .into_iter()
                        .flatten()
                        .rev()
                        .filter(|neighbor| allowed.contains(neighbor))
                        .map(|&neighbor| (neighbor, false)),
                );
            }
        }
    }
    paths
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live_readers::{KeptObjectDisposition, LiveReaderPath, UsedObjects};
    use crate::plan::{Plan, PlanAdmissionError};
    use crate::provider::AppliedIdentifier;
    use crate::resource::{
        DeposedKey, ResolvedResource, ResolvedResourceId, Resource, ResourceIdentity,
        StateDestroyDependencies, absolute_binding_address_for_test,
    };
    use crate::schema::SchemaRegistry;

    fn delete(name: &str, old: bool) -> Effect {
        Effect::Delete {
            id: ResolvedResourceId::with_provider_identity(
                "mock",
                "test.resource",
                ResourceIdentity::new(name),
                None,
            ),
            identifier: AppliedIdentifier::new(format!("private-provider-identifier-{name}"))
                .unwrap(),
            generation: if old {
                EffectGeneration::Deposed(DeposedKey::new_unique())
            } else {
                EffectGeneration::Current
            },
            directives: Default::default(),
            binding: Some(absolute_binding_address_for_test(name)),
            dependencies: Default::default(),
            explicit_dependencies: Default::default(),
            blocked_by_updates: Default::default(),
        }
    }

    fn edges(pairs: &[(usize, usize)]) -> HashMap<usize, BTreeSet<usize>> {
        let mut edges = HashMap::<_, BTreeSet<_>>::new();
        for &(from, to) in pairs {
            edges.entry(from).or_default().insert(to);
        }
        edges
    }

    fn check(
        effects: &[Effect],
        edges: &HashMap<usize, BTreeSet<usize>>,
        policy: AdmissionPolicy<'_>,
    ) -> Result<(), DeleteCycles> {
        let members = effects
            .iter()
            .map(DeleteCycleMember::from_effect)
            .collect::<Vec<_>>();
        judge(&members, edges, &policy, &HashSet::new())
    }

    fn kept_delete(name: &str, old: bool, uses: &[&str]) -> Effect {
        let mut effect = delete(name, old);
        if let Effect::Delete { dependencies, .. } = &mut effect {
            *dependencies =
                StateDestroyDependencies::from_test_dependencies(uses.iter().map(|name| {
                    ResolvedResourceId::with_provider_identity(
                        "mock",
                        "test.resource",
                        ResourceIdentity::new(*name),
                        None,
                    )
                }))
                .into();
        }
        effect
    }

    fn reader(name: &str) -> LiveReader {
        LiveReader {
            resource_id: ResolvedResourceId::with_provider_identity(
                "mock",
                "test.resource",
                ResourceIdentity::new(name),
                None,
            ),
            usage: LiveReaderUsage::Ignored {
                paths: vec![LiveReaderPath {
                    path: "comment".into(),
                    write_only: false,
                }],
            },
        }
    }

    fn through(name: &str, because: LiveReader) -> LiveReader {
        let mut reader = reader(name);
        let LiveReaderUsage::Ignored { paths } = reader.usage else {
            unreachable!()
        };
        reader.usage = LiveReaderUsage::KeptObject {
            paths,
            because: Box::new(because),
        };
        reader
    }

    fn admit_kept(
        effects: &[Effect],
        readers: Vec<Vec<LiveReader>>,
        forgotten: &[usize],
    ) -> Result<(), PlanAdmissionError> {
        let mut plan = Plan::new();
        let mut objects = Vec::new();
        for (index, (effect, readers)) in effects.iter().zip(readers).enumerate() {
            let Effect::Delete { dependencies, .. } = effect else {
                panic!("expected delete")
            };
            plan.add(effect.clone());
            objects.push((
                effect.deleted_resource_attribute_keys().pop().unwrap(),
                KeptObject {
                    resource_id: ResolvedResourceId::new(effect.resource_id().clone()),
                    readers,
                    disposition: if forgotten.contains(&index) {
                        KeptObjectDisposition::Forgotten
                    } else {
                        KeptObjectDisposition::Kept
                    },
                },
                dependencies.clone().into_state(),
            ));
        }
        plan.admit_with_kept(
            &SchemaRegistry::new(),
            &UsedObjects::from_test_objects(objects),
            AdmissionPolicy::Apply,
        )
        .map(|_| ())
    }

    #[test]
    fn kept_cycle_requires_a_current_member_and_excludes_forgotten_objects() {
        for old in [true, false] {
            let effects = [
                kept_delete("a", old, &["d"]),
                kept_delete("d", true, &["a"]),
            ];
            let readers = vec![vec![reader("e")], vec![through("a", reader("e"))]];
            let result = admit_kept(&effects, readers.clone(), &[]);
            if old {
                result.unwrap();
            } else {
                assert!(matches!(
                    result,
                    Err(PlanAdmissionError::KeptDeleteCycles(_))
                ));
            }
            for forgotten in [0, 1] {
                admit_kept(&effects, readers.clone(), &[forgotten]).unwrap();
            }
        }
    }

    #[test]
    fn kept_cycle_edges_connect_only_the_recorded_provider_instance() {
        let id = |name, instance: &str| {
            ResolvedResourceId::with_provider_identity(
                "mock",
                "test.resource",
                ResourceIdentity::new(name),
                Some(instance.into()),
            )
        };
        for recorded_instance in ["primary", "secondary"] {
            let effects = [
                ("a", true, "secondary", None),
                ("a", false, "primary", Some(("d", "primary"))),
                ("d", false, "primary", Some(("a", recorded_instance))),
            ]
            .map(|(name, old, instance, dependency)| {
                let mut effect = delete(name, old);
                if let Effect::Delete {
                    id: target,
                    dependencies,
                    ..
                } = &mut effect
                {
                    *target = id(name, instance);
                    *dependencies = StateDestroyDependencies::from_graph_projection(
                        dependency.map(|(name, instance)| id(name, instance)),
                        crate::resource::StateDependencyKind::Value,
                    )
                    .into();
                }
                effect
            });
            let result = admit_kept(
                &effects,
                effects.iter().map(|_| vec![reader("e")]).collect(),
                &[],
            );
            if recorded_instance == "primary" {
                assert!(matches!(
                    result,
                    Err(PlanAdmissionError::KeptDeleteCycles(_))
                ));
            } else {
                result.unwrap();
            }
        }
    }

    #[test]
    fn kept_cycle_path_uses_the_current_member_instead_of_an_old_subcycle() {
        let effects = [
            kept_delete("a", true, &["d"]),
            kept_delete("d", true, &["a"]),
            kept_delete("a", false, &["d"]),
        ];
        let error = admit_kept(
            &effects,
            vec![
                vec![reader("e")],
                vec![through("a", reader("e"))],
                vec![reader("f"), through("d", through("a", reader("e")))],
            ],
            &[],
        )
        .unwrap_err();
        assert!(!format!("{error:?}").contains("private-provider-identifier"));
        let PlanAdmissionError::KeptDeleteCycles(cycles) = error else {
            panic!("expected kept cycle")
        };
        let errors = cycles.into_plan_errors();
        assert_eq!(errors.len(), 1);
        assert!(serde_json::to_value(&errors[0].kind).is_err());
        let text = errors[0]
            .display_with_project_dir(Path::new("infra dir"))
            .to_string();
        assert!(text.contains(concat!(
            "the current object of `mock.test.resource.a` -> the old object of `mock.test.resource.d` -> ",
            "the current object of `mock.test.resource.a`.\n",
            "The current object of `mock.test.resource.a` would be kept, because `mock.test.resource.f`",
        )), "{text}");
        assert!(!text.contains("`mock.test.resource.e`"), "{text}");
        assert!(!text.contains("private-provider-identifier"), "{text}");
        assert!(
            text.contains("separate `carina apply 'infra dir'`"),
            "{text}"
        );
        assert!(
            text.contains("\n  - change one of them so that it no longer uses the other.\n"),
            "{text}"
        );
        assert!(
            text.ends_with(concat!(
                "If this error, or another one about objects that wait for each other, ",
                "comes up after one of these, do another as well.",
            )),
            "{text}"
        );
    }

    #[test]
    fn kept_cycle_explains_its_directly_used_old_member_once_with_all_direct_readers() {
        let effects = [
            kept_delete("a", true, &["d"]),
            kept_delete("d", false, &["a", "f"]),
            kept_delete("f", false, &["d"]),
        ];
        let PlanAdmissionError::KeptDeleteCycles(cycles) = admit_kept(
            &effects,
            vec![
                vec![reader("e"), reader("z")],
                vec![through("a", reader("e"))],
                vec![through("d", through("a", reader("e")))],
            ],
            &[],
        )
        .unwrap_err() else {
            panic!("expected kept cycle")
        };
        let text = cycles.to_string();
        assert_eq!(text.matches("would be kept").count(), 1, "{text}");
        assert!(
            text.contains(concat!(
                "The old object of `mock.test.resource.a` would be kept, because ",
                "`mock.test.resource.e` still uses it through \"comment\" (in ignore_changes); ",
                "`mock.test.resource.z` still uses it through \"comment\" (in ignore_changes).",
            )),
            "{text}"
        );
    }

    #[test]
    fn kept_cycle_preserves_the_reason_chain_when_its_root_object_is_outside_the_component() {
        let effects = [
            kept_delete("a", true, &[]),
            kept_delete("d", false, &["f"]),
            kept_delete("f", true, &["d"]),
        ];
        let chained = through("a", reader("e"));
        let PlanAdmissionError::KeptDeleteCycles(cycles) = admit_kept(
            &effects,
            vec![
                vec![reader("e")],
                vec![chained.clone()],
                vec![through("d", chained.clone())],
            ],
            &[],
        )
        .unwrap_err() else {
            panic!("expected kept cycle")
        };
        let text = cycles.to_string();
        assert_eq!(text.matches("would be kept").count(), 1, "{text}");
        assert!(
            text.contains(&format!(
                "The current object of `mock.test.resource.d` would be kept, because {}.",
                chained.reason(),
            )),
            "{text}"
        );
    }

    #[test]
    fn kept_cycles_report_each_new_component_and_skip_an_old_component() {
        let effects = [
            kept_delete("a", true, &["d"]),
            kept_delete("d", true, &["a"]),
            kept_delete("b", false, &["c"]),
            kept_delete("c", true, &["b"]),
            kept_delete("x", false, &["y"]),
            kept_delete("y", false, &["x"]),
        ];
        let readers = effects.iter().map(|_| vec![reader("e")]).collect();
        let PlanAdmissionError::KeptDeleteCycles(cycles) =
            admit_kept(&effects, readers, &[]).unwrap_err()
        else {
            panic!("expected kept cycles")
        };
        let errors = cycles.into_plan_errors();
        assert_eq!(errors.len(), 2);
        assert_eq!(errors[0].resource_id, *effects[2].resource_id());
        assert_eq!(errors[1].resource_id, *effects[4].resource_id());
    }

    #[test]
    fn acyclic_deletes_are_admitted() {
        let effects = [delete("a", false), delete("d", false)];
        let edges = edges(&[(0, 1)]);
        check(&effects, &edges, AdmissionPolicy::Apply).unwrap();
        check(
            &effects,
            &edges,
            AdmissionPolicy::Destroy {
                aliases: &[],
                kept_targets: &Default::default(),
            },
        )
        .unwrap();
    }

    #[test]
    fn single_current_object_with_a_self_edge_is_rejected() {
        let effects = [delete("a", false)];
        for policy in [
            AdmissionPolicy::Apply,
            AdmissionPolicy::Destroy {
                aliases: &[],
                kept_targets: &Default::default(),
            },
        ] {
            let cycles = check(&effects, &edges(&[(0, 0)]), policy).unwrap_err();
            assert_eq!(cycles.cycles.as_slice().len(), 1);
            let members = cycles.cycles.as_slice()[0].members.as_slice();
            assert_eq!(members.len(), 2);
            assert_eq!(members[0], members[1]);
        }
    }

    #[test]
    fn two_current_objects_are_rejected_with_a_closed_path() {
        let effects = [delete("a", false), delete("b", false)];
        let cycles =
            check(&effects, &edges(&[(0, 1), (1, 0)]), AdmissionPolicy::Apply).unwrap_err();
        let cycle = &cycles.cycles.as_slice()[0];
        assert_eq!(cycle.members.as_slice().len(), 3);
        assert_eq!(cycle.members.as_slice()[0], cycle.members.as_slice()[2]);
        assert_eq!(cycle.members.as_slice()[0].display_label, "a");
        assert_eq!(cycle.members.as_slice()[1].display_label, "b");
        assert!(cycle.old_cycle.is_none());
        let cycles = check(
            &effects,
            &edges(&[(0, 1), (1, 0)]),
            AdmissionPolicy::Destroy {
                aliases: &[],
                kept_targets: &Default::default(),
            },
        )
        .unwrap_err();
        assert_eq!(
            cycles
                .display_destroy_with_project_dir(Path::new("."))
                .to_string()
                .lines()
                .next(),
            Some("Circular dependency detected: a -> b -> a"),
        );
    }

    #[test]
    fn apply_guidance_keeps_its_own_budget_and_project_commands() {
        let effects = [delete("a", false), delete("d", false)];
        let cycles =
            check(&effects, &edges(&[(0, 1), (1, 0)]), AdmissionPolicy::Apply).unwrap_err();
        let errors = cycles.into_plan_errors();
        let text = errors[0]
            .display_with_project_dir(Path::new("infra dir"))
            .to_string();
        for expected in [
            "To continue, do one of these, and then make this change again:",
            "take that attribute out of `ignore_changes`, and run `carina apply 'infra dir'`",
            "if an earlier apply failed partway: put the previous configuration back",
            "including through `depends_on`",
            "If that `carina apply 'infra dir'` reports no changes",
            "Or add `removed { from = mock.test.resource \"a\" }` in place of its definition, and take out every reference to it, to stop managing that resource without deleting it. The real resource remains, and the provider may refuse to delete the others while it uses them or they use it.",
        ] {
            assert!(text.contains(expected), "missing {expected:?}\n{text}");
        }
        assert!(
            text.ends_with(concat!(
                "while it uses them or they use it.\n",
                "If this error comes back after one of these, try another.",
            )),
            "{text}"
        );
        assert!(!text.contains("[truncated]"), "{text}");
    }

    #[test]
    fn cycle_guidance_preserves_relative_project_directory() {
        let effects = [delete("a", false), delete("d", false)];
        let cycles =
            check(&effects, &edges(&[(0, 1), (1, 0)]), AdmissionPolicy::Apply).unwrap_err();
        let project_dir = Path::new("infra/x");
        let destroy = cycles
            .display_destroy_with_project_dir(project_dir)
            .to_string();
        assert!(destroy.contains("`carina destroy infra/x`"), "{destroy}");
        let errors = cycles.into_plan_errors();
        let apply = errors[0].display_with_project_dir(project_dir).to_string();
        for text in [apply, destroy] {
            assert!(text.contains("`carina apply infra/x`"), "{text}");
        }
    }

    #[test]
    fn current_and_old_cycle_is_rejected() {
        let effects = [delete("a", true), delete("d", false)];
        let cycles =
            check(&effects, &edges(&[(0, 1), (1, 0)]), AdmissionPolicy::Apply).unwrap_err();
        let errors = cycles.into_plan_errors();
        let text = errors[0]
            .display_with_project_dir(Path::new("."))
            .to_string();
        assert!(text.starts_with(concat!(
            "these resources cannot be deleted, because each of them must wait until another is deleted: ",
            "the old object of `mock.test.resource.a` -> `mock.test.resource.d` -> ",
            "the old object of `mock.test.resource.a`.\n",
        )), "{text}");
        assert!(
            text.contains("removed { from = mock.test.resource \"d\" }"),
            "{text}"
        );
        assert!(!text.contains("private-provider-identifier"), "{text}");
        assert!(serde_json::to_value(&errors[0].kind).is_err());
    }

    #[test]
    fn removed_guidance_keeps_old_objects_when_choosing_a_resource() {
        let effects = [delete("a", false), delete("a", true), delete("d", false)];
        let kept_targets = Default::default();
        for policy in [
            AdmissionPolicy::Apply,
            AdmissionPolicy::Destroy {
                aliases: &[],
                kept_targets: &kept_targets,
            },
        ] {
            let destroy = matches!(policy, AdmissionPolicy::Destroy { .. });
            let cycles =
                check(&effects, &edges(&[(0, 2), (1, 2), (2, 0), (2, 1)]), policy).unwrap_err();
            let project_dir = Path::new("infra dir");
            let text = if destroy {
                cycles
                    .display_destroy_with_project_dir(project_dir)
                    .to_string()
            } else {
                cycles.into_plan_errors()[0]
                    .display_with_project_dir(project_dir)
                    .to_string()
            };
            let instruction = if destroy {
                " (its definition can stay for `destroy`) and run `carina destroy 'infra dir'`, "
            } else {
                " in place of its definition, and take out every reference to it, "
            };
            let cleanup = if destroy {
                " Note its identifier from the state first, and delete it yourself outside Carina."
            } else {
                ""
            };
            assert!(
                text.contains(&format!(
                    "\nOr add `removed {{ from = mock.test.resource \"d\" }}`{instruction}\
                     to stop managing that resource without deleting it. The real resource remains, \
                     and the provider may refuse to delete the others while it uses them or they use it.{cleanup}"
                )),
                "{text}"
            );
            assert!(
                !text.contains("removed { from = mock.test.resource \"a\" }"),
                "{text}"
            );
        }
    }

    #[test]
    fn removed_guidance_is_omitted_when_no_single_member_breaks_all_cycles() {
        let effects = [delete("a", false), delete("b", false), delete("c", false)];
        let kept_targets = Default::default();
        for policy in [
            AdmissionPolicy::Apply,
            AdmissionPolicy::Destroy {
                aliases: &[],
                kept_targets: &kept_targets,
            },
        ] {
            let destroy = matches!(policy, AdmissionPolicy::Destroy { .. });
            let cycles = check(
                &effects,
                &edges(&[(0, 1), (1, 0), (1, 2), (2, 1), (2, 0), (0, 2)]),
                policy,
            )
            .unwrap_err();
            let text = if destroy {
                cycles
                    .display_destroy_with_project_dir(Path::new("."))
                    .to_string()
            } else {
                cycles.into_plan_errors()[0]
                    .display_with_project_dir(Path::new("."))
                    .to_string()
            };
            assert!(!text.contains("removed {"), "{text}");
            let ending = if destroy {
                concat!(
                    "only taking that attribute out, or removing the use, does.\n",
                    "If this error comes back for the same resources, try another of these. ",
                    "If it names other resources, follow the new error as well.",
                )
            } else {
                concat!(
                    "If that `carina apply` reports no changes, the recorded dependencies stay as they are: ",
                    "change one attribute of any resource and run `carina apply` again.\n",
                    "If this error comes back after one of these, try another.",
                )
            };
            assert!(text.ends_with(ending), "{text}");
        }
    }

    #[test]
    fn removed_guidance_excludes_deferred_teardowns() {
        let effects = [delete("a", false), delete("d", false)];
        let members: Vec<_> = effects.iter().map(DeleteCycleMember::from_effect).collect();
        for (teardowns, expected) in [
            (HashSet::from([0]), Some(effects[1].resource_id().clone())),
            (HashSet::from([0, 1]), None),
        ] {
            let cycles = judge(
                &members,
                &edges(&[(0, 1), (1, 0)]),
                &AdmissionPolicy::Apply,
                &teardowns,
            )
            .unwrap_err();
            assert_eq!(cycles.cycles.as_slice()[0].removed_resource, expected);
        }
    }

    #[test]
    fn old_only_cycle_is_allowed_by_apply_and_flagged_by_destroy() {
        let effects = [delete("a", true), delete("d", true)];
        let edges = edges(&[(0, 1), (1, 0)]);
        check(&effects, &edges, AdmissionPolicy::Apply).unwrap();
        let cycles = check(
            &effects,
            &edges,
            AdmissionPolicy::Destroy {
                aliases: &[],
                kept_targets: &Default::default(),
            },
        )
        .unwrap_err();
        assert_eq!(cycles.cycles.as_slice().len(), 1);
        let cycle = &cycles.cycles.as_slice()[0];
        assert!(cycle.old_cycle.is_some());
        assert!(
            cycle
                .old_cycle
                .as_ref()
                .unwrap()
                .iter()
                .all(|member| !member.generation.is_current())
        );
        let text = cycles
            .display_destroy_with_project_dir(Path::new("infra dir"))
            .to_string();
        assert!(
            text.contains("These are old objects that replacements left behind"),
            "{text}"
        );
        assert!(
            text.contains(
                "the old object of `mock.test.resource.a`, the old object of `mock.test.resource.d`"
            ),
            "{text}"
        );
        assert!(
            text.contains("run `carina state refresh 'infra dir'`, run `carina apply 'infra dir'` with the definitions of these resources in place, then run `carina destroy 'infra dir'`"),
            "{text}"
        );
        assert!(!text.contains("To continue, do one of:"), "{text}");
        assert!(!text.contains("removed {"), "{text}");
        assert!(
            !text.contains("If this error comes back for the same resources"),
            "{text}"
        );
    }

    #[test]
    fn old_subcycle_allows_the_entire_component_even_with_a_current_object() {
        let effects = [delete("a", false), delete("a", true), delete("d", true)];
        let edges = edges(&[(0, 1), (1, 0), (1, 2), (2, 1)]);
        check(&effects, &edges, AdmissionPolicy::Apply).unwrap();
        let cycles = check(
            &effects,
            &edges,
            AdmissionPolicy::Destroy {
                aliases: &[],
                kept_targets: &Default::default(),
            },
        )
        .unwrap_err();
        let cycle = &cycles.cycles.as_slice()[0];
        // Destroy's first path can include the current object. The separate
        // old-only path must still name exactly the irreleasable objects.
        assert!(
            cycle
                .members
                .as_slice()
                .iter()
                .any(|member| member.generation.is_current())
        );
        assert!(cycle.old_cycle.is_some());
        let old = cycle.old_cycle.as_ref().unwrap().as_slice();
        assert_eq!(old.len(), 3);
        assert!(old.iter().all(|member| !member.generation.is_current()));
    }

    #[test]
    fn two_separate_cycles_produce_two_errors() {
        let effects = [
            delete("a", false),
            delete("b", false),
            delete("c", false),
            delete("d", false),
        ];
        let cycles = check(
            &effects,
            &edges(&[(0, 1), (1, 0), (2, 3), (3, 2)]),
            AdmissionPolicy::Apply,
        )
        .unwrap_err();
        assert_eq!(cycles.cycles.as_slice().len(), 2);
        let error: &dyn std::error::Error = &cycles;
        let text = error.to_string();
        assert!(
            text.contains(
                "`mock.test.resource.a` -> `mock.test.resource.b` -> `mock.test.resource.a`"
            ),
            "{text}"
        );
        assert!(
            text.contains(
                "`mock.test.resource.c` -> `mock.test.resource.d` -> `mock.test.resource.c`"
            ),
            "{text}"
        );
        assert_eq!(
            PlanAdmissionError::DeleteCycles(cycles.clone()).to_string(),
            text
        );
        let errors = cycles.into_plan_errors();
        assert_eq!(errors.len(), 2);
        assert_eq!(
            text,
            errors
                .iter()
                .map(|error| error.display_with_project_dir(Path::new(".")).to_string())
                .collect::<Vec<_>>()
                .join("\n"),
        );
    }

    #[test]
    fn cycle_through_a_non_delete_effect_is_ignored() {
        let create = Effect::Create(ResolvedResource::from_resolved_parts(
            Resource::with_provider("mock", "test.resource", "b", None).with_dependency_phase(()),
            Default::default(),
            Default::default(),
        ));
        let effects = [delete("a", false), create, delete("d", false)];
        check(
            &effects,
            &edges(&[(0, 1), (1, 2), (2, 0)]),
            AdmissionPolicy::Apply,
        )
        .unwrap();
    }

    #[test]
    fn cycle_closing_only_through_a_deferred_replace_is_ignored() {
        use crate::effect::{DeferredReplacePayload, NonEmptyDeletes};
        use crate::parser::{DeferredForExpression, DeferredForTarget, ForBinding};
        use crate::resource::{ConcreteValue, LoopSlot, Value};

        let template = DeferredForExpression::new(
            None,
            1,
            "for value in []".into(),
            DeferredForTarget::bound(absolute_binding_address_for_test("cs")).unwrap(),
            Value::Concrete(ConcreteValue::List(Vec::new())),
            ForBinding::Simple("value".into()),
            Resource::<_, LoopSlot>::with_provider("mock", "test.resource", "cs", None),
        )
        .into_compiled(&SchemaRegistry::new())
        .unwrap();
        let child = delete("cs[0]", false)
            .to_delete_payload(|_| Default::default())
            .unwrap();
        let gate = Effect::DeferredReplace(Box::new(DeferredReplacePayload::new(
            NonEmptyDeletes::try_new(vec![child]).unwrap(),
            Box::new(template),
            Default::default(),
        )));
        let effects = [delete("a", false), gate, delete("d", false)];
        check(
            &effects,
            &edges(&[(0, 1), (1, 2), (2, 0)]),
            AdmissionPolicy::Apply,
        )
        .unwrap();
    }

    #[test]
    fn deep_delete_chain_and_cycle_do_not_recurse() {
        let effects: Vec<_> = (0..20_000)
            .map(|index| delete(&format!("r{index}"), false))
            .collect();
        let mut edges = edges(
            &(0..effects.len() - 1)
                .map(|index| (index, index + 1))
                .collect::<Vec<_>>(),
        );
        check(&effects, &edges, AdmissionPolicy::Apply).unwrap();
        edges.entry(effects.len() - 1).or_default().insert(0);
        let cycles = check(&effects, &edges, AdmissionPolicy::Apply).unwrap_err();
        assert_eq!(
            cycles.cycles.as_slice()[0].members.as_slice().len(),
            effects.len() + 1
        );
    }

    #[test]
    fn judgement_does_not_depend_on_effect_positions() {
        let effects = [
            delete("a", false),
            delete("a", true),
            delete("d", true),
            delete("z", false),
        ];
        let pairs = [(0, 1), (1, 0), (1, 2), (2, 1), (3, 3)];
        for order in [[0, 1, 2, 3], [3, 2, 1, 0], [1, 3, 0, 2], [2, 0, 3, 1]] {
            let reordered: Vec<_> = order.iter().map(|&index| effects[index].clone()).collect();
            let position = |index| order.iter().position(|&old| old == index).unwrap();
            let remapped = edges(&pairs.map(|(from, to)| (position(from), position(to))));
            let apply = check(&reordered, &remapped, AdmissionPolicy::Apply).unwrap_err();
            assert_eq!(apply.cycles.as_slice().len(), 1);
            assert_eq!(
                apply.cycles.as_slice()[0].members.as_slice()[0].display_label,
                "z"
            );
            let destroy = check(
                &reordered,
                &remapped,
                AdmissionPolicy::Destroy {
                    aliases: &[],
                    kept_targets: &Default::default(),
                },
            )
            .unwrap_err();
            assert_eq!(destroy.cycles.as_slice().len(), 2);
            assert_eq!(
                destroy
                    .cycles
                    .as_slice()
                    .iter()
                    .filter(|cycle| cycle.old_cycle.is_some())
                    .count(),
                1
            );
        }
    }

    #[test]
    fn destroy_preserves_its_dfs_path_and_complete_ordinary_message() {
        // Enter the cycle from d, even though a has the lower effect index.
        let effects = [delete("z", false), delete("a", false), delete("d", false)];
        let cycles = check(
            &effects,
            &edges(&[(0, 2), (1, 2), (2, 1)]),
            AdmissionPolicy::Destroy {
                aliases: &[],
                kept_targets: &Default::default(),
            },
        )
        .unwrap_err();
        assert_eq!(
            cycles
                .display_destroy_with_project_dir(Path::new("."))
                .to_string(),
            concat!(
                "Circular dependency detected: d -> a -> d\n",
                "The recorded state and the current configuration together make these resources ",
                "depend on each other, so destroy cannot decide which one to delete first. ",
                "Nothing was deleted. This can happen after a failed apply. To continue, do one of:\n  ",
                "- run `carina apply` until it succeeds, then run `carina destroy`\n  ",
                "- restore the previous configuration, run `carina apply`, then run `carina destroy`\n  ",
                "- if one of them uses another through an attribute in `ignore_changes`, ",
                "take that attribute out of `ignore_changes`, run `carina apply`, then run `carina destroy`; ",
                "this sets the configured value or replaces the resource\n",
                "If that `carina apply` reports no changes, the recorded dependencies stay as they are: ",
                "change one attribute of any resource, run `carina apply`, then run `carina destroy`. ",
                "This does not release a value held through `ignore_changes`: ",
                "only taking that attribute out, or removing the use, does.\n",
                "Or add `removed { from = mock.test.resource \"a\" }` (its definition can stay for `destroy`) ",
                "and run `carina destroy`, to stop managing that resource without deleting it. ",
                "The real resource remains, and the provider may refuse to delete the others ",
                "while it uses them or they use it. ",
                "Note its identifier from the state first, and delete it yourself outside Carina.\n",
                "If this error comes back for the same resources, try another of these. ",
                "If it names other resources, follow the new error as well.",
            )
        );
    }

    #[test]
    fn final_admission_rejects_a_cycle_but_preparation_does_not() {
        let mut plan = Plan::new();
        for (name, dependency) in [("a", "d"), ("d", "a")] {
            let mut effect = delete(name, false);
            if let Effect::Delete { dependencies, .. } = &mut effect {
                *dependencies = StateDestroyDependencies::from_test_dependencies([
                    ResolvedResourceId::with_provider_identity(
                        "mock",
                        "test.resource",
                        dependency,
                        None,
                    ),
                ])
                .into();
            }
            plan.add(effect);
        }
        let schemas = SchemaRegistry::new();
        plan.prepare_replacements(&schemas).unwrap();
        assert!(matches!(
            plan.admit(&schemas),
            Err(PlanAdmissionError::DeleteCycles(_))
        ));
    }

    #[test]
    fn destroy_admission_projects_wait_aliases_onto_deletes() {
        let mut a = delete("a", false);
        let mut d = delete("d", false);
        let a_id = a.scheduler_id();
        let d_id = d.scheduler_id();
        let wait_id =
            crate::resolved_graph::wait_scheduler_id(&absolute_binding_address_for_test("ready"))
                .as_resolved()
                .clone();
        if let Effect::Delete { dependencies, .. } = &mut a {
            *dependencies = StateDestroyDependencies::from_test_dependencies([d_id.clone()]).into();
        }
        if let Effect::Delete { dependencies, .. } = &mut d {
            *dependencies =
                StateDestroyDependencies::from_test_dependencies([wait_id.clone()]).into();
        }
        let alias = DestroyWaitAlias::new(wait_id, a_id, Default::default(), vec![d_id]).unwrap();
        let mut plan = Plan::new();
        plan.add(a);
        plan.add(d);
        let schemas = SchemaRegistry::new();
        plan.clone().admit(&schemas).unwrap();
        let error = plan
            .admit_with_kept(
                &schemas,
                &Default::default(),
                AdmissionPolicy::Destroy {
                    aliases: &[alias],
                    kept_targets: &Default::default(),
                },
            )
            .unwrap_err();
        let PlanAdmissionError::DeleteCycles(cycles) = error else {
            panic!("expected delete-cycle rejection, got {error:?}");
        };
        assert_eq!(cycles.cycles.as_slice().len(), 1);
        assert_eq!(cycles.cycles.as_slice()[0].members.as_slice().len(), 3);
        assert_eq!(
            cycles.cycles.as_slice()[0].members.as_slice()[0].display_label,
            "a"
        );
        assert_eq!(
            cycles.cycles.as_slice()[0].members.as_slice()[1].display_label,
            "d"
        );
    }

    #[test]
    fn failed_destroy_analysis_is_left_to_the_delete_scheduler() {
        let mut plan = Plan::new();
        for (name, dependency) in [("a", "d"), ("d", "a")] {
            let mut effect = delete(name, false);
            if let Effect::Delete { dependencies, .. } = &mut effect {
                *dependencies = StateDestroyDependencies::from_test_dependencies([
                    ResolvedResourceId::with_provider_identity(
                        "mock",
                        "test.resource",
                        dependency,
                        None,
                    ),
                ])
                .into();
            }
            plan.add(effect);
        }
        let aliases = vec![
            DestroyWaitAlias::new(
                crate::resolved_graph::wait_scheduler_id(&absolute_binding_address_for_test(
                    "ready",
                ))
                .as_resolved()
                .clone(),
                ResolvedResourceId::with_provider_identity(
                    "mock",
                    "test.resource",
                    "missing",
                    None,
                ),
                Default::default(),
                vec![ResolvedResourceId::with_provider_identity(
                    "mock",
                    "test.resource",
                    "a",
                    None,
                )],
            )
            .unwrap(),
        ];
        let kept_targets = KeptDestroyTargets::default();
        let admitted = plan
            .admit_with_kept(
                &SchemaRegistry::new(),
                &Default::default(),
                AdmissionPolicy::Destroy {
                    aliases: &aliases,
                    kept_targets: &kept_targets,
                },
            )
            .expect("a failed destroy analysis must not judge its partial cycle graph");
        let destroy = crate::planning_state::DestroyPlan {
            admitted,
            aliases,
            kept_targets,
        };
        assert!(matches!(
            crate::executor::DeleteScheduler::for_destroy(&destroy),
            Err(crate::executor::DeleteScheduleError::Dependencies(_)),
        ));
    }
}
