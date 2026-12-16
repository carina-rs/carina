//! Dependency graph utilities for resource ordering and failure propagation

use std::collections::{HashMap, HashSet};

use crate::resource::{AbsoluteBindingAddress, BindingAddress, Resource, Value};

/// Extract binding names that a resource depends on.
///
/// Collects dependencies from two sources and merges them:
/// 1. `ResourceRef` values found in attributes
/// 2. Typed `Resource::dependency_bindings` metadata (saved by
///    `resolve_refs_with_state` before ResourceRef values were resolved to
///    plain strings)
///
/// Both sources are always merged because partial resolution can cause
/// ResourceRef bindings to differ from the original direct dependencies.
pub fn get_resource_dependencies<S, P: crate::resource::ValueKind, B: BindingAddress>(
    resource: &Resource<S, P, B>,
) -> HashSet<B> {
    let mut deps = HashSet::new();
    for value in resource.attributes.values() {
        collect_dependencies(value, &mut deps);
    }
    // Always merge pre-computed dependency bindings.
    // After resolve_refs_with_state(), some ResourceRef values may have been
    // partially resolved: e.g., `tgw_attach.transit_gateway_id` becomes
    // `ResourceRef { binding: "tgw", attr: "id" }` because tgw_attach's
    // transit_gateway_id is itself `tgw.id`. In this case, collect_dependencies
    // finds "tgw" but misses "tgw_attach". The typed dependency_bindings field
    // (saved before resolution) correctly records the original direct dependency.
    for name in &resource.dependencies.value_bindings {
        deps.insert(name.clone());
    }
    for name in &resource.dependencies.depends_on {
        deps.insert(name.binding_reference());
    }
    deps
}

/// Dependency-binding collection for a [`LiveComposition`](crate::resource::LiveComposition).
///
/// `LiveComposition` has no `directives` field — synthetic IR nodes
/// never carry `depends_on`. The collection therefore reduces to
/// "attributes' ResourceRefs ∪ `dependency_bindings`", which is the
/// same first-two-thirds of [`get_resource_dependencies`].
pub fn get_composition_dependencies(
    virt: &crate::resource::LiveComposition,
) -> HashSet<AbsoluteBindingAddress> {
    get_composition_runtime_dependencies(crate::resource::CompositionRuntimeRef::Live(virt))
}

pub(crate) fn get_composition_runtime_dependencies(
    composition: crate::resource::CompositionRuntimeRef<'_>,
) -> HashSet<AbsoluteBindingAddress> {
    let mut deps = HashSet::new();
    for (_name, value) in composition.attributes() {
        // The Forwarded/Derived split (#3294) is a typed
        // classification; dependency collection still walks the
        // underlying `Value` shape, so reify and recurse.
        collect_dependencies(&value, &mut deps);
    }
    for name in composition.dependency_bindings() {
        deps.insert(name.clone());
    }
    deps
}

/// Dependency-binding collection for a [`DataSource`](crate::resource::DataSource).
///
/// A `DataSource` carries `directives` (so `depends_on` applies), but
/// no `prefixes`. The collection is "attributes' `ResourceRef`s ∪
/// `dependency_bindings` ∪ `directives.depends_on`" — structurally the
/// same union [`get_resource_dependencies`] computes for a managed
/// resource.
pub fn get_data_source_dependencies<S, P: crate::resource::PlaceholderKind, B: BindingAddress>(
    data_source: &crate::resource::DataSource<S, P, B>,
) -> HashSet<B> {
    let mut deps = HashSet::new();
    for value in data_source.attributes.values() {
        collect_dependencies(value, &mut deps);
    }
    for name in &data_source.dependencies.value_bindings {
        deps.insert(name.clone());
    }
    for name in &data_source.dependencies.depends_on {
        deps.insert(name.binding_reference());
    }
    deps
}

/// Recursively collect resource reference dependencies from a value.
///
/// Both attribute references (`vpc.vpc_id`) and bare-binding refs
/// (`vpc_id` standing alone) record the same dependency edge: the
/// resource depends on the named binding. The two parse to different
/// `Value` variants since #2847 (`ResourceRef` vs. `BindingRef`), so
/// the walker visits both forms here.
pub(crate) fn collect_dependencies<P: crate::resource::ValueKind, B: BindingAddress>(
    value: &Value<P, B>,
    deps: &mut HashSet<B>,
) {
    value.visit_resource_refs(&mut |path, _usage| {
        path.binding_key().record_graph_key(deps);
    });
    value.visit_binding_refs(&mut |binding| {
        binding.record_graph_key(deps);
    });
}

/// Like [`get_resource_dependencies`], but excludes `directives.depends_on`.
///
/// The parser/resolver snapshots this into `Resource.dependency_bindings`
/// before reference resolution. Keeping the depends_on edges out of that
/// snapshot is what lets the validation pass tell a redundant edge apart
/// from a depends_on-only edge.
///
/// Takes a [`ResourceRef`](crate::parser::ResourceRef) so the resolver
/// can compute the snapshot for any node kind ([`Resource`],
/// [`DataSource`], [`LiveComposition`](crate::resource::LiveComposition))
/// uniformly (carina#3181 / #3308).
pub fn get_resource_value_ref_dependencies<
    S,
    P: crate::resource::PlaceholderKind,
    D,
    B: BindingAddress,
>(
    resource: crate::parser::ResourceRef<'_, S, P, P, D, B>,
) -> HashSet<B>
where
    D: crate::parser::DeferredForPhaseTraversal<P, P, B>,
{
    let mut deps = HashSet::new();
    let attrs = resource.attributes();
    for value in attrs.values() {
        collect_dependencies(value, &mut deps);
    }
    for name in resource.dependency_bindings() {
        deps.insert(name.clone());
    }
    deps
}

/// Sort resources topologically based on dependencies.
///
/// Resources are ordered so that dependencies come before dependents (creation order).
/// The DFS traversal respects the input order for resources at the same level,
/// preserving the declaration order from the .crn file.
///
/// Returns an error if a circular dependency is detected, with a message
/// showing the cycle path (e.g., "Circular dependency detected: a -> b -> c -> a").
pub fn sort_resources_by_dependencies<
    S: Clone,
    P: crate::resource::PlaceholderKind,
    B: BindingAddress,
>(
    resources: &[Resource<S, P, B>],
) -> Result<Vec<Resource<S, P, B>>, String> {
    topological_sort(resources)
}

/// Internal topological sort for creation ordering.
fn topological_sort<S: Clone, P: crate::resource::PlaceholderKind, B: BindingAddress>(
    resources: &[Resource<S, P, B>],
) -> Result<Vec<Resource<S, P, B>>, String> {
    let bindings: Vec<_> = resources
        .iter()
        .map(|resource| resource.binding.as_ref())
        .collect();
    match dependency_order(&bindings, |index| {
        get_resource_dependencies(&resources[index])
    }) {
        Ok(order) => Ok(order
            .into_iter()
            .map(|index| resources[index].clone())
            .collect()),
        Err(cycle) => {
            let labels = cycle
                .into_iter()
                .map(|index| {
                    let resource = &resources[index];
                    resource
                        .binding
                        .as_ref()
                        .map(ToString::to_string)
                        .unwrap_or_else(|| resource.id.to_string())
                })
                .collect::<Vec<_>>();
            Err(format!(
                "Circular dependency detected: {}",
                labels.join(" -> ")
            ))
        }
    }
}

/// The shared DFS for ordering and located validation. Return the first ring,
/// including its closing node, in the same order as the ordering error.
pub(crate) fn dependency_order<B: BindingAddress>(
    bindings: &[Option<&B>],
    mut dependencies: impl FnMut(usize) -> HashSet<B>,
) -> Result<Vec<usize>, Vec<usize>> {
    let binding_to_index: HashMap<_, _> = bindings
        .iter()
        .enumerate()
        .filter_map(|(index, binding)| binding.map(|binding| (binding, index)))
        .collect();
    let mut sorted = Vec::new();
    let mut visited = vec![false; bindings.len()];
    let mut visiting = Vec::new();
    let mut positions = vec![None; bindings.len()];

    enum Work {
        Enter(usize),
        Finish(usize),
    }
    // The same graph is checked by validate and editor diagnostics before
    // publishing secret-use findings. A long acyclic reference chain must not
    // exhaust the stack here either. Preserve DFS order and cycle spelling.
    let mut work = Vec::new();
    let mut dependency_indices = Vec::new();
    for index in 0..bindings.len() {
        work.push(Work::Enter(index));
        while let Some(item) = work.pop() {
            match item {
                Work::Enter(index) => {
                    if visited[index] {
                        continue;
                    }
                    if let Some(pos) = positions[index] {
                        return Err(visiting[pos..]
                            .iter()
                            .copied()
                            .chain(std::iter::once(index))
                            .collect());
                    }
                    positions[index] = Some(visiting.len());
                    visiting.push(index);
                    dependency_indices.clear();
                    dependency_indices.extend(
                        dependencies(index)
                            .iter()
                            .filter_map(|dependency| binding_to_index.get(dependency).copied()),
                    );
                    dependency_indices.sort_unstable();
                    dependency_indices.dedup();
                    work.push(Work::Finish(index));
                    work.extend(dependency_indices.iter().rev().copied().map(Work::Enter));
                }
                Work::Finish(index) => {
                    visiting.pop();
                    positions[index] = None;
                    visited[index] = true;
                    sorted.push(index);
                }
            }
        }
    }
    Ok(sorted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::effect::{Effect, SchedulerKey};
    use crate::resource::{
        AbsoluteBindingAddress, ExpandedConcreteValue as ConcreteValue,
        ExpandedDeferredValue as DeferredValue, ExpandedResource as Resource,
        ExpandedValue as Value, RelativeBindingName, ResourceId, RootScope,
    };
    use crate::wait::predicate::{AttrPath, WaitPredicate};

    fn absolute_binding(binding: &str) -> AbsoluteBindingAddress {
        RootScope::new().resolve(RelativeBindingName::new(binding))
    }

    fn wait_effect_with_explicit_dependency(binding: Option<&str>) -> Effect {
        Effect::Wait {
            id: crate::resource::ResolvedResourceId::with_identity("__wait", "cert_issued"),
            target_id: crate::wait::ManagedWaitTarget::new(
                &crate::resource::ResolvedResource::new(
                    Resource::new("acm.Certificate", "cert").with_dependency_phase(()),
                ),
            ),
            until: WaitPredicate::equals(
                AttrPath::single("status"),
                serde_json::from_value::<crate::wait::WaitRhs>(
                    serde_json::json!({"String": "'ISSUED'"}),
                )
                .unwrap(),
            )
            .unwrap(),
            until_surface: "cert.status == ISSUED".to_string(),
            timeout: std::time::Duration::from_secs(60),
            interval: std::time::Duration::from_millis(1),
            explicit_dependencies: binding
                .into_iter()
                .map(|binding| {
                    crate::resource::ResolvedResourceId::with_identity(
                        "test",
                        crate::resource::ResourceIdentity::new(binding),
                    )
                })
                .collect(),
        }
    }

    fn make_resource(binding: &'static str, deps: &[&str]) -> Resource {
        let mut r = Resource::new("test", binding);
        r.binding = Some(absolute_binding(binding));
        for dep in deps {
            r.set_attr(
                format!("ref_{}", dep),
                Value::root_resource_ref(dep.to_string(), "id", vec![]),
            );
        }
        r
    }

    #[test]
    fn deep_dependency_chains_preserve_order_and_cycle_path_without_recursion() {
        for last in [127, 128, 256, 5000] {
            // A consumer-first directory merge starts DFS at the deepest node.
            let names = (0..=last)
                .rev()
                .map(|index| absolute_binding(&format!("r{index}")))
                .collect::<Vec<_>>();
            let bindings = names.iter().map(Some).collect::<Vec<_>>();
            let order = dependency_order(&bindings, |index| {
                names.get(index + 1).cloned().into_iter().collect()
            })
            .unwrap();
            assert_eq!(order, (0..=last).rev().collect::<Vec<_>>());
            let cycle = dependency_order(&bindings, |index| {
                std::iter::once(names[(index + 1) % names.len()].clone()).collect()
            })
            .unwrap_err();
            assert_eq!(
                cycle,
                (0..=last).chain(std::iter::once(0)).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn test_get_resource_dependencies() {
        let resource = make_resource("a", &["b", "c"]);
        let deps = get_resource_dependencies(&resource);
        assert!(deps.contains(&absolute_binding("b")));
        assert!(deps.contains(&absolute_binding("c")));
        assert_eq!(deps.len(), 2);
    }

    #[test]
    fn test_get_composition_dependencies_collects_attrs_and_deps() {
        use crate::resource::{
            ExpandedLiveComposition as LiveComposition,
            ExpandedLiveCompositionSignature as LiveCompositionSignature,
        };
        use indexmap::IndexMap;
        use std::collections::BTreeSet;

        // Build a composition whose attributes carry a ResourceRef and
        // whose `dependency_bindings` carries a separate entry.
        // Both must end up in the merged set.
        let mut attributes: IndexMap<String, crate::resource::ExpandedLiveCompositionAttribute> =
            IndexMap::new();
        attributes.insert(
            "role_arn".to_string(),
            crate::resource::ExpandedLiveCompositionAttribute::from_value(
                crate::resource::PublicValue::admit(Value::root_resource_ref(
                    "role".to_string(),
                    "arn",
                    vec![],
                ))
                .unwrap(),
                None,
            ),
        );
        let mut dep_bindings = BTreeSet::new();
        dep_bindings.insert(absolute_binding("explicit_dep"));
        let virt = LiveComposition {
            id: crate::resource::ResolvedResourceId::new(ResourceId::with_identity(
                "_virtual.module",
                "v",
            )),
            signature: LiveCompositionSignature {
                arguments: IndexMap::new(),
                attributes,
                pending_constraints: Vec::new(),
            },
            binding: Some(absolute_binding("v")),
            dependency_bindings: dep_bindings,
            module_name: "m".to_string(),
            instance: "v".to_string(),
            call_path: Default::default(),
            quoted_string_attrs: Default::default(),
            declaration: Default::default(),
        };

        let deps = get_composition_dependencies(&virt);
        assert!(
            deps.contains(&absolute_binding("role")),
            "expected attribute ResourceRef binding `role`, got {deps:?}",
        );
        assert!(
            deps.contains(&absolute_binding("explicit_dep")),
            "expected pre-recorded dependency `explicit_dep`, got {deps:?}",
        );
        assert_eq!(deps.len(), 2);
    }

    #[test]
    fn collect_dependencies_recurses_into_secret_inner_value() {
        // `Deferred(Secret(_))` is reachable after resolution wraps a value
        // (for example in parser/resolve.rs), so pin this walker arm directly.
        let value = Value::Deferred(DeferredValue::Secret(
            crate::resource::SecretPayload::from_observation(Value::root_resource_ref(
                "role",
                "arn",
                vec![],
            )),
        ));
        let mut deps = HashSet::new();

        collect_dependencies(&value, &mut deps);

        assert_eq!(
            deps.into_iter()
                .map(|binding| binding.to_string())
                .collect::<HashSet<_>>(),
            HashSet::from(["role".to_string()]),
        );
    }

    #[test]
    fn collect_dependencies_recurses_into_postfix_access_base() {
        use crate::resource::{PathSegment, Subscript};

        let value = crate::resource::apply_postfix_access(
            Value::Deferred(DeferredValue::FunctionCall {
                name: crate::builtins::BuiltinFunction::split,
                args: vec![
                    Value::Concrete(ConcreteValue::String("/".into()))
                        .try_into()
                        .unwrap(),
                    Value::root_resource_ref("role", "arn", vec![])
                        .try_into()
                        .unwrap(),
                ],
                source_line: (0).into(),
            }),
            PathSegment::Subscript {
                index: Subscript::Int { index: 1 },
            },
            0,
            crate::resource::AccessMissPolicy::Error,
        )
        .unwrap();
        let mut deps = HashSet::new();

        collect_dependencies(&value, &mut deps);

        assert_eq!(
            deps.into_iter()
                .map(|binding| binding.to_string())
                .collect::<HashSet<_>>(),
            HashSet::from(["role".to_string()]),
        );
    }

    // Closure-in-attribute regression test deleted: `Value::Closure` no
    // longer exists, so a closure can never reach `Resource.attributes`.
    // The original concern (refs inside captured args getting silently
    // dropped from dependency walks) is now type-impossible.

    /// Regression test for #1078: when resolve_refs_with_state partially resolves
    /// a transitive reference (e.g., `tgw_attach.transit_gateway_id` resolves to
    /// `ResourceRef { binding: "tgw", attr: "id" }` because tgw_attach's
    /// transit_gateway_id is itself `tgw.id`), the resolved resource has a
    /// ResourceRef pointing to "tgw" instead of "tgw_attach".
    ///
    /// `Resource::dependency_bindings` correctly records the original dependency
    /// ("tgw_attach"); it must be unioned even when the resolved ResourceRef set is
    /// already non-empty.
    #[test]
    fn test_dependency_bindings_merged_when_resourceref_partially_resolved() {
        let mut resource: Resource = Resource::new("ec2.route", "my-route");
        // After partial resolution: transit_gateway_id resolved to a ResourceRef
        // pointing at "tgw" (the transitive target), not "tgw_attach" (the direct dep)
        resource.set_attr(
            "transit_gateway_id".to_string(),
            Value::root_resource_ref("tgw", "id", vec![]),
        );
        // route_table_id resolved to a ResourceRef pointing at "rt"
        resource.set_attr(
            "route_table_id".to_string(),
            Value::root_resource_ref("rt", "route_table_id", vec![]),
        );
        // dependency_bindings was saved before resolution with the CORRECT deps
        resource.dependencies.value_bindings = std::collections::BTreeSet::from([
            absolute_binding("rt"),
            absolute_binding("tgw_attach"),
        ]);

        let deps = get_resource_dependencies(&resource);
        // Must include "tgw_attach" from dependency_bindings
        assert!(
            deps.contains(&absolute_binding("tgw_attach")),
            "Expected deps to contain 'tgw_attach' but got: {:?}",
            deps
        );
        // Must also include "rt" and "tgw"
        assert!(deps.contains(&absolute_binding("rt")));
        assert!(deps.contains(&absolute_binding("tgw")));
    }

    #[test]
    fn test_get_resource_dependencies_no_deps() {
        let resource = make_resource("a", &[]);
        let deps = get_resource_dependencies(&resource);
        assert!(deps.is_empty());
    }

    #[test]
    fn test_sort_resources_by_dependencies() {
        // b depends on a
        let a = make_resource("a", &[]);
        let b = make_resource("b", &["a"]);

        // Even if b comes first in the input, a should come first in the output
        let sorted = sort_resources_by_dependencies(&[b, a]).unwrap();
        let binding_order: Vec<_> = sorted
            .iter()
            .filter_map(|resource| {
                resource
                    .binding
                    .as_ref()
                    .map(AbsoluteBindingAddress::as_str)
            })
            .collect();
        assert_eq!(binding_order, vec!["a", "b"]);
    }

    #[test]
    fn dependencies_at_the_same_level_keep_declaration_order() {
        let consumer = make_resource("consumer", &["second", "first"]);
        let first = make_resource("first", &[]);
        let second = make_resource("second", &[]);

        let sorted =
            sort_resources_by_dependencies(&[consumer, first.clone(), second.clone()]).unwrap();

        crate::assert_differ_eq!(
            sorted,
            vec![
                first,
                second,
                make_resource("consumer", &["second", "first"])
            ]
        );
    }

    #[test]
    fn pending_anonymous_resources_of_the_same_type_survive_in_declaration_order() {
        let mut alpha: Resource = Resource::pending("test.resource");
        alpha.set_attr(
            "name",
            Value::Concrete(ConcreteValue::String("alpha".into())),
        );
        let mut beta: Resource = Resource::pending("test.resource");
        beta.set_attr(
            "name",
            Value::Concrete(ConcreteValue::String("beta".into())),
        );

        let sorted = sort_resources_by_dependencies(&[alpha.clone(), beta.clone()]).unwrap();

        crate::assert_differ_eq!(sorted, vec![alpha, beta]);
    }

    #[test]
    fn wait_blocking_dependencies_include_target_and_explicit_dependencies() {
        let effect = wait_effect_with_explicit_dependency(Some("other_failed"));
        assert_eq!(
            effect.blocking_keys(),
            crate::resource::ResolvedDependencies::from_iter([
                SchedulerKey::with_identity("acm.Certificate", "cert"),
                SchedulerKey::with_identity("test", "other_failed")
            ])
        );
    }

    #[test]
    fn test_sort_resources_direct_circular_dependency() {
        // A depends on itself
        let a = make_resource("a", &["a"]);
        let result = sort_resources_by_dependencies(&[a]);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert_eq!(err, "Circular dependency detected: a -> a");
    }

    #[test]
    fn test_sort_resources_transitive_circular_dependency() {
        // A depends on C, B depends on A, C depends on B
        let a = make_resource("a", &["c"]);
        let b = make_resource("b", &["a"]);
        let c = make_resource("c", &["b"]);
        let result = sort_resources_by_dependencies(&[a, b, c]);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            err.starts_with("Circular dependency detected:"),
            "Expected circular dependency error, got: {}",
            err
        );
    }

    /// Regression test for #1071: depth-based pre-sorting must not change
    /// creation (apply) order for resources with explicit dependencies.
    ///
    /// Models igw.crn (parsed from DSL, including anonymous resource):
    ///   vpc (no deps)
    ///   igw (no deps)
    ///   igw_attachment -> vpc, igw
    ///   rt -> vpc
    ///   route (anonymous) -> rt, igw_attachment
    ///
    /// The route must always come AFTER igw_attachment in creation order.
    #[test]
    fn test_apply_order_route_after_gateway_attachment() {
        use crate::parser::{ProviderContext, parse};

        let input = r#"
            provider awscc {
              region = awscc.Region.ap_northeast_1
            }

            let vpc = awscc.ec2.Vpc {
              cidr_block = "10.0.0.0/16"
            }

            let igw = awscc.ec2.internet_gateway {}

            let igw_attachment = awscc.ec2.vpc_gateway_attachment {
              vpc_id              = vpc.vpc_id
              internet_gateway_id = igw.internet_gateway_id
            }

            let rt = awscc.ec2.RouteTable {
              vpc_id = vpc.vpc_id
            }

            awscc.ec2.route {
              route_table_id         = rt.route_table_id
              destination_cidr_block = "0.0.0.0/0"
              gateway_id             = igw_attachment.internet_gateway_id
            }
        "#;

        let parsed = parse(
            input,
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .unwrap();
        let sorted = sort_resources_by_dependencies(&parsed.resources).unwrap();
        let creation_order: Vec<String> = sorted
            .iter()
            .map(|r| {
                r.binding
                    .as_ref()
                    .map(ToString::to_string)
                    .unwrap_or_else(|| {
                        format!("{}:{}", r.id.resource_type, r.id.identity_display())
                    })
            })
            .collect();

        let route_pos = creation_order
            .iter()
            .position(|b| b.contains("route") && !b.contains("route_table"))
            .unwrap();
        let attachment_pos = creation_order
            .iter()
            .position(|b| b == "igw_attachment")
            .unwrap();
        let rt_pos = creation_order.iter().position(|b| b == "rt").unwrap();

        assert!(
            route_pos > attachment_pos,
            "route (pos {}) must come AFTER igw_attachment (pos {}) in creation order. Order: {:?}",
            route_pos,
            attachment_pos,
            creation_order
        );
        assert!(
            route_pos > rt_pos,
            "route (pos {}) must come AFTER rt (pos {}) in creation order. Order: {:?}",
            route_pos,
            rt_pos,
            creation_order
        );
    }

    /// Regression test for #1071: models transit_gateway.crn
    ///   vpc (no deps)
    ///   subnet -> vpc
    ///   tgw (no deps)
    ///   tgw_attach -> tgw, vpc, subnet
    ///   rt -> vpc
    ///   route (anonymous) -> rt, tgw_attach
    #[test]
    fn test_apply_order_route_after_tgw_attachment() {
        use crate::parser::{ProviderContext, parse};

        let input = r#"
            provider awscc {
              region = awscc.Region.ap_northeast_1
            }

            let vpc = awscc.ec2.Vpc {
              cidr_block = "10.0.0.0/16"
            }

            let subnet = awscc.ec2.Subnet {
              vpc_id            = vpc.vpc_id
              cidr_block        = "10.0.1.0/24"
              availability_zone = "ap-northeast-1a"
            }

            let tgw = awscc.ec2.transit_gateway {
              description = "Transit Gateway for route test"
            }

            let tgw_attach = awscc.ec2.transit_gateway_attachment {
              transit_gateway_id = tgw.id
              vpc_id             = vpc.vpc_id
              subnet_ids         = [subnet.subnet_id]
            }

            let rt = awscc.ec2.RouteTable {
              vpc_id = vpc.vpc_id
            }

            awscc.ec2.route {
              route_table_id         = rt.route_table_id
              destination_cidr_block = "10.1.0.0/16"
              transit_gateway_id     = tgw_attach.transit_gateway_id
            }
        "#;

        let parsed = parse(
            input,
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .unwrap();
        let sorted = sort_resources_by_dependencies(&parsed.resources).unwrap();
        let creation_order: Vec<String> = sorted
            .iter()
            .map(|r| {
                r.binding
                    .as_ref()
                    .map(ToString::to_string)
                    .unwrap_or_else(|| {
                        format!("{}:{}", r.id.resource_type, r.id.identity_display())
                    })
            })
            .collect();

        let route_pos = creation_order
            .iter()
            .position(|b| b.contains("route") && !b.contains("route_table"))
            .unwrap();
        let attach_pos = creation_order
            .iter()
            .position(|b| b == "tgw_attach")
            .unwrap();

        assert!(
            route_pos > attach_pos,
            "route (pos {}) must come AFTER tgw_attach (pos {}) in creation order. Order: {:?}",
            route_pos,
            attach_pos,
            creation_order
        );
    }

    #[test]
    fn directives_depends_on_is_unioned_into_resource_dependencies() {
        let mut bucket: Resource = Resource::new("s3.Bucket", "bucket");
        bucket.dependencies.depends_on = vec![absolute_binding("role")].into();

        let deps = get_resource_dependencies(&bucket);
        assert!(
            deps.contains(&absolute_binding("role")),
            "expected directives.depends_on entry to surface in get_resource_dependencies, got {:?}",
            deps
        );
    }

    #[test]
    fn directives_depends_on_unions_with_value_refs() {
        let mut bucket: Resource = Resource::new("s3.Bucket", "bucket");
        bucket.set_attr(
            "encryption_key".to_string(),
            Value::root_resource_ref("key", "arn", vec![]),
        );
        bucket.dependencies.depends_on = vec![absolute_binding("role")].into();

        let deps = get_resource_dependencies(&bucket);
        assert!(
            deps.contains(&absolute_binding("key")),
            "value-ref dep missing"
        );
        assert!(
            deps.contains(&absolute_binding("role")),
            "directives.depends_on dep missing"
        );
    }
}
