use super::*;

fn matches(
    resources: &[Resource],
    entries: &[AnonymousIdStateInfo],
    matching: InstanceMatching,
) -> Result<OtherInstanceMatches, AnonymousIdentifierReconciliationError> {
    let schemas = make_sso_instance_registry();
    let (_, comparison) = crate::provider::comparison_fixture_for_test(
        &schemas,
        resources.iter().map(|resource| &resource.id),
    );
    let claims = StateBlockClaims::empty();
    let context = crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty());
    let providers = CanonicalizedProviderConfigs::from_configs_for_test(Vec::new());
    OtherInstanceMatches::detect(resources, |resource| {
        let find = |provider: &str, resource_type: &str| {
            claims
                .screen_entries(
                    provider,
                    resource_type,
                    entries.iter().cloned(),
                    AnonymousIdStateInfo::name,
                )
                .exclude_candidates(|entry| {
                    resources.iter().any(|desired| {
                        desired.id.provider == entry.projected_id().provider()
                            && desired.id.resource_type == entry.projected_id().resource_type()
                            && desired.id.identity_str() == Some(entry.name())
                    })
                })
        };
        let evaluation = || IdentityEvaluationContext {
            schemas: &schemas,
            provider_context: &context,
            instance_matching: matching,
        };
        if resource.binding.is_none() {
            super::super::reconcile_anonymous_identifiers(
                std::slice::from_ref(resource),
                &[],
                evaluation(),
                &comparison,
                &find,
                &|_| Vec::new(),
                &claims,
            )
        } else {
            let eligible = HashSet::from([resource.id.clone()]);
            let claimed = AnonymousToNamedClaimedOrigins::default();
            let detection = super::super::detect_anonymous_to_named_renames(
                AnonymousToNamedCandidates::new(resources, &eligible, &claimed),
                evaluation(),
                &comparison,
                AnonymousToNamedStateLookup::new(&find, &|_| Vec::new()),
                &providers,
                &|_| Vec::new(),
                &claims,
            )?;
            Ok(detection.into_protection_candidates())
        }
    })
}

fn desired(bound: bool, instance: Option<&str>) -> Resource {
    let mut resource = Resource::with_provider(
        "awscc",
        "sso.Instance",
        if bound {
            "renamed"
        } else {
            "sso_instance_1111111111111111"
        },
        instance.map(str::to_owned),
    );
    if bound {
        resource.binding = Some(absolute_binding("renamed"));
    }
    resource.set_attr("name", concrete_string("a"));
    resource
}

fn entry(bound: bool, instance: Option<&str>, name: &str) -> AnonymousIdStateInfo {
    anonymous_state_entry(
        &make_sso_instance_registry(),
        "awscc",
        "sso.Instance",
        if bound {
            "old"
        } else {
            "sso_instance_0000000000000000"
        },
        None,
        instance,
        [("name", concrete_string(name))],
    )
}

#[test]
fn any_instance_uses_both_automatic_matching_directions_without_changing_the_route() {
    for bound in [false, true] {
        let resource = desired(bound, Some("east"));
        let row = entry(!bound, None, "a");
        assert!(
            matches(
                std::slice::from_ref(&resource),
                std::slice::from_ref(&row),
                InstanceMatching::Same,
            )
            .unwrap()
            .is_empty()
        );
        let evidence = matches(
            std::slice::from_ref(&resource),
            std::slice::from_ref(&row),
            InstanceMatching::Any,
        )
        .unwrap();
        let declared = ResolvedResourceId::try_new(resource.id).unwrap();
        assert_eq!(
            evidence.get(row.origin_id()),
            Some(std::slice::from_ref(&declared))
        );
        assert_eq!(row.origin_id().provider_instance(), None);
    }
}

#[test]
fn any_instance_does_not_report_same_instance_pairs() {
    for bound in [false, true] {
        for instance in [None, Some("east")] {
            assert!(
                matches(
                    &[desired(bound, instance)],
                    &[entry(!bound, instance, "a")],
                    InstanceMatching::Any
                )
                .unwrap()
                .is_empty()
            );
        }
    }
}

#[test]
fn any_instance_does_not_choose_between_two_equal_candidates() {
    for bound in [false, true] {
        let first = entry(!bound, None, "a");
        let second = anonymous_state_entry(
            &make_sso_instance_registry(),
            "awscc",
            "sso.Instance",
            if bound {
                "sso_instance_2222222222222222"
            } else {
                "another_old"
            },
            None,
            Some("west"),
            [("name", concrete_string("a"))],
        );
        assert!(
            matches(
                &[desired(bound, Some("east"))],
                &[first, second],
                InstanceMatching::Any
            )
            .unwrap()
            .is_empty()
        );
    }
}

#[test]
fn two_declarations_matching_one_row_retain_all_other_instance_evidence() {
    for first_bound in [false, true] {
        for second_bound in [false, true] {
            for second_instance in [None, Some("east")] {
                let first = desired(first_bound, Some("east"));
                let mut second = desired(second_bound, second_instance);
                second.id = ResourceId::with_provider_identity(
                    "awscc",
                    "sso.Instance",
                    "another_2222222222222222",
                    second_instance.map(str::to_owned),
                );
                if second_bound {
                    second.binding = Some(absolute_binding("another"));
                }
                let mut expected = vec![ResolvedResourceId::try_new(first.id.clone()).unwrap()];
                if second_instance.is_some() {
                    expected.push(ResolvedResourceId::try_new(second.id.clone()).unwrap());
                }
                let row = entry(false, None, "a");
                let evidence = matches(
                    &[first, second],
                    std::slice::from_ref(&row),
                    InstanceMatching::Any,
                )
                .unwrap();
                assert_eq!(evidence.get(row.origin_id()), Some(expected.as_slice()));
            }
        }
    }
}

#[test]
fn cross_pass_contests_do_not_produce_protection_evidence() {
    let schemas = make_sso_instance_registry();
    let first = desired(true, None);
    let mut second = desired(true, Some("east"));
    second.id = ResourceId::with_provider_identity(
        "awscc",
        "sso.Instance",
        "another",
        Some("east".to_owned()),
    );
    second.binding = Some(absolute_binding("another"));
    let resources = [first.clone(), second.clone()];
    let (_, comparison) =
        crate::provider::comparison_fixture_for_test(&schemas, resources.iter().map(|r| &r.id));
    let row = entry(false, None, "a");
    let claims = StateBlockClaims::empty();
    let find = |provider: &str, resource_type: &str| {
        claims.screen_entries(
            provider,
            resource_type,
            [row.clone()],
            AnonymousIdStateInfo::name,
        )
    };
    let context = crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty());
    let evaluation = |instance_matching| IdentityEvaluationContext {
        schemas: &schemas,
        provider_context: &context,
        instance_matching,
    };
    let providers = CanonicalizedProviderConfigs::from_configs_for_test(Vec::new());
    let eligible = HashSet::from([first.id.clone()]);
    let unclaimed = AnonymousToNamedClaimedOrigins::default();
    let (earlier, contests) = super::super::detect_anonymous_to_named_renames(
        AnonymousToNamedCandidates::new(&resources, &eligible, &unclaimed),
        evaluation(InstanceMatching::Same),
        &comparison,
        AnonymousToNamedStateLookup::new(&find, &|_| Vec::new()),
        &providers,
        &|_| Vec::new(),
        &claims,
    )
    .unwrap()
    .into_parts();
    assert_eq!(earlier.len(), 1);
    assert!(contests.is_empty());
    let claimed = AnonymousToNamedClaimedOrigins::from_moves(&earlier);
    let eligible = HashSet::from([second.id.clone()]);
    let detection = super::super::detect_anonymous_to_named_renames(
        AnonymousToNamedCandidates::new(&resources, &eligible, &claimed),
        evaluation(InstanceMatching::Any),
        &comparison,
        AnonymousToNamedStateLookup::new(&find, &|_| Vec::new()),
        &providers,
        &|_| Vec::new(),
        &claims,
    )
    .unwrap();
    assert_eq!(detection.cross_pass_contests.len(), 1);
    let mut detection = Some(detection);
    let evidence = OtherInstanceMatches::detect(&[second], |_| {
        Ok::<_, AnonymousIdentifierReconciliationError>(
            detection.take().unwrap().into_protection_candidates(),
        )
    })
    .unwrap();
    assert!(evidence.is_empty());
}

#[test]
fn other_content_and_live_rows_do_not_produce_evidence() {
    for bound in [false, true] {
        let resource = desired(bound, Some("east"));
        assert!(
            matches(
                std::slice::from_ref(&resource),
                &[entry(!bound, None, "different")],
                InstanceMatching::Any
            )
            .unwrap()
            .is_empty()
        );
        let row = entry(!bound, None, "a");
        let live = Resource::from_id(row.projected_id().as_inner().clone());
        assert!(
            matches(&[resource, live], &[row], InstanceMatching::Any)
                .unwrap()
                .is_empty()
        );
    }
}
