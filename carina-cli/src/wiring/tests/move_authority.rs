use super::*;

struct Project {
    directory: tempfile::TempDir,
}

impl Project {
    fn automatic(destination_instance: Option<&str>, with_same_instance_row: bool) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        std::fs::write(
            root.join("providers.crn"),
            "provider mock {}\nlet second = provider mock {}\nlet third = provider mock {}\n",
        )
        .unwrap();
        let directive = destination_instance.map_or(String::new(), |instance| {
            format!("directives {{ provider = {instance} }}")
        });
        std::fs::write(
            root.join("main.crn"),
            format!("let b = mock.test.resource {{ name = 'thing' {directive} }}\n"),
        )
        .unwrap();
        let mut state = StateFile::new();
        for (name, instance) in std::iter::once(("mock_test_resource_11111111", Some("second")))
            .chain(
                with_same_instance_row
                    .then_some(("mock_test_resource_22222222", destination_instance)),
            )
        {
            state
                .upsert_resource(
                    carina_state::ResourceState::try_applied(
                        "test.resource",
                        name,
                        "mock",
                        "thing",
                    )
                    .unwrap()
                    .with_provider_instance_for_test(instance.map(str::to_owned))
                    .with_attribute("name", serde_json::json!("thing")),
                )
                .unwrap();
        }
        std::fs::write(
            root.join("carina.state.json"),
            serde_json::to_vec(&state).unwrap(),
        )
        .unwrap();
        crate::commands::ensure_backend_lock(
            &ResolvedPath::new(root).unwrap(),
            None::<&carina_core::parser::ExpandedBackendConfig>,
        )
        .unwrap();
        Self { directory }
    }

    fn new(route: Option<&str>, in_module: bool, declared: bool) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        std::fs::write(
            root.join("providers.crn"),
            "provider mock {}\nlet first = provider mock {}\nlet second = provider mock {}\n",
        )
        .unwrap();
        let directive = route.map_or(String::new(), |route| {
            format!("directives {{ provider = {route} }}")
        });
        let resource =
            format!("let target = mock.test.resource {{ name = 'thing' {directive} }}\n");
        let (declaration, target) = if in_module {
            std::fs::create_dir(root.join("child")).unwrap();
            std::fs::write(
                root.join("child/main.crn"),
                format!("{resource}attributes {{ target = target }}\n"),
            )
            .unwrap();
            (
                "let child_module = use { source = './child' }\nlet child = child_module {}\n"
                    .to_string(),
                "child.target",
            )
        } else {
            (if declared { resource } else { String::new() }, "target")
        };
        std::fs::write(
            root.join("main.crn"),
            format!(
                "{declaration}moved {{ from = mock.test.resource 'old' to = mock.test.resource '{target}' }}\n"
            ),
        )
        .unwrap();
        let mut state = StateFile::new();
        state
            .upsert_resource(
                carina_state::ResourceState::try_applied("test.resource", "old", "mock", "thing")
                    .unwrap()
                    .with_provider_instance_for_test(Some("first".into()))
                    .with_attribute("name", serde_json::json!("thing")),
            )
            .unwrap();
        std::fs::write(
            root.join("carina.state.json"),
            serde_json::to_vec(&state).unwrap(),
        )
        .unwrap();
        crate::commands::ensure_backend_lock(
            &ResolvedPath::new(root).unwrap(),
            None::<&carina_core::parser::ExpandedBackendConfig>,
        )
        .unwrap();
        Self { directory }
    }

    fn cross_instance_with_separate_moved_file() -> Self {
        let project = Self::new(Some("second"), false, true);
        let root = project.directory.path();
        std::fs::write(
            root.join("main.crn"),
            "let target = mock.test.resource { name = 'thing' directives { provider = second } }\n",
        )
        .unwrap();
        std::fs::write(
            root.join("moved.crn"),
            concat!(
                "\n",
                "moved {\n",
                "    from = mock.test.resource 'old'\n",
                "    to = mock.test.resource 'target'\n",
                "}\n",
            ),
        )
        .unwrap();
        project
    }

    async fn plan(&self) -> Result<crate::commands::plan::PlanFile, AppError> {
        let output = self.directory.path().join("saved-plan.json");
        crate::commands::plan::run_plan(
            &crate::test_support::TestCommandRuntime::new(),
            self.directory.path(),
            Some(&output),
            None,
            None,
            crate::DetailLevel::None,
            false,
            false,
            false,
            &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .await?;
        Ok(serde_json::from_slice(&std::fs::read(output).unwrap()).unwrap())
    }

    fn configuration(&self) -> ExpandedInferredFile {
        let loaded = carina_core::config_loader::load_configuration_with_config(
            &ResolvedPath::new(self.directory.path()).unwrap(),
            &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            &SchemaRegistry::new(),
        )
        .unwrap();
        resolve_file_for_test(loaded.parsed.into_parsed())
            .into_expanded(
                &SchemaRegistry::new(),
                &carina_core::parser::ProviderContext::new(
                    carina_core::EnvironmentSnapshot::empty(),
                ),
            )
            .unwrap()
    }
}

fn automatic_effect_counts(plan: &crate::commands::plan::PlanFile) -> (usize, usize, usize) {
    use carina_core::effect::UnresolvedSavedEffect;
    let effects = plan.plan.effects();
    (
        effects
            .iter()
            .filter(|effect| matches!(effect, UnresolvedSavedEffect::Create(_)))
            .count(),
        effects
            .iter()
            .filter(|effect| matches!(effect, UnresolvedSavedEffect::Delete { .. }))
            .count(),
        effects
            .iter()
            .filter(|effect| matches!(effect, UnresolvedSavedEffect::Move(_)))
            .count(),
    )
}

#[tokio::test]
async fn anonymous_move_plan_another_named_instance_is_delete_and_create() {
    let plan = Project::automatic(Some("third"), false)
        .plan()
        .await
        .unwrap();
    assert_eq!(automatic_effect_counts(&plan), (1, 1, 0));
}

#[tokio::test]
async fn anonymous_move_plan_default_instance_is_delete_and_create() {
    let plan = Project::automatic(None, false).plan().await.unwrap();
    assert_eq!(automatic_effect_counts(&plan), (1, 1, 0));
}

#[tokio::test]
async fn anonymous_move_plan_same_instance_still_moves() {
    let plan = Project::automatic(Some("second"), false)
        .plan()
        .await
        .unwrap();
    assert_eq!(automatic_effect_counts(&plan), (0, 0, 1));
    assert!(plan.plan.effects().iter().any(|effect| matches!(
        effect,
        carina_core::effect::UnresolvedSavedEffect::Move(edge)
            if edge.from().provider_instance() == Some("second")
                && edge.to().provider_instance() == Some("second")
    )));
}

#[tokio::test]
async fn anonymous_move_plan_foreign_row_does_not_make_same_instance_match_ambiguous() {
    for instance in [Some("third"), None] {
        let plan = Project::automatic(instance, true).plan().await.unwrap();
        assert_eq!(automatic_effect_counts(&plan), (0, 1, 1));
        assert!(plan.plan.effects().iter().any(|effect| matches!(
            effect,
            carina_core::effect::UnresolvedSavedEffect::Move(edge)
                if edge.from().identity_str() == "mock_test_resource_22222222"
                    && edge.from().provider_instance() == instance
                    && edge.to().provider_instance() == instance
        )));
    }
}

#[tokio::test]
async fn moved_plan_cross_instance_error_names_the_moved_block_location() {
    let project = Project::cross_instance_with_separate_moved_file();
    let error = project
        .plan()
        .await
        .expect_err("cross-instance moved block must fail plan");
    let message = error.to_string();
    assert!(
        message.contains("moved.crn:4:10:"),
        "expected moved destination address location moved.crn:4:10: in error: {message}"
    );
    assert!(
        message
            .contains("the destination provider instance must be able to read the existing object"),
        "{message}"
    );
}

#[tokio::test]
async fn moved_plan_rejects_another_named_provider_instance() {
    let result = Project::new(Some("second"), false, true).plan().await;
    let error = result.expect_err("cross-instance moved block must fail plan");
    let message = error.to_string();
    assert!(
        message.contains("cannot move a resource between provider instances"),
        "{message}"
    );
    for text in ["old", "target", "first", "second", "removed", "import"] {
        assert!(message.contains(text), "{message}");
    }
    let AppError::ResolvedMove(carina_core::effect::ResolvedMoveMismatch::ProviderInstance {
        from,
        to,
        ..
    }) = error
    else {
        panic!("expected typed provider-instance mismatch: {message}");
    };
    assert_eq!(from.identity_str(), "old");
    assert_eq!(to.identity_str(), "target");
    assert_eq!(from.provider_instance(), Some("first"));
    assert_eq!(to.provider_instance(), Some("second"));
}

#[tokio::test]
async fn moved_plan_rejects_named_to_default_provider_instance() {
    let result = Project::new(None, false, true).plan().await;
    let error = result.expect_err("named-to-default moved block must fail plan");
    let message = error.to_string();
    assert!(
        message.contains("cannot move a resource between provider instances"),
        "{message}"
    );
    for text in ["old", "target", "first", "default", "removed", "import"] {
        assert!(message.contains(text), "{message}");
    }
    let AppError::ResolvedMove(carina_core::effect::ResolvedMoveMismatch::ProviderInstance {
        from,
        to,
        ..
    }) = error
    else {
        panic!("expected typed provider-instance mismatch: {message}");
    };
    assert_eq!(from.provider_instance(), Some("first"));
    assert_eq!(to.provider_instance(), None);
}

async fn assert_move(project: Project, target: &str) {
    let plan = project
        .plan()
        .await
        .unwrap_or_else(|error| panic!("move plan succeeds: {error}"));
    let edge = plan
        .plan
        .effects()
        .iter()
        .find_map(|effect| match effect {
            carina_core::effect::UnresolvedSavedEffect::Move(edge) => Some(edge),
            _ => None,
        })
        .expect("plan records the move edge");
    assert_eq!(edge.from().identity_str(), "old");
    assert_eq!(edge.to().identity_str(), target);
    assert_eq!(edge.from().provider_instance(), Some("first"));
    assert_eq!(edge.to().provider_instance(), Some("first"));
}

#[tokio::test]
async fn moved_plan_same_provider_instance() {
    assert_move(Project::new(Some("first"), false, true), "target").await;
}

#[tokio::test]
async fn moved_plan_into_module_same_provider_instance() {
    assert_move(Project::new(Some("first"), true, true), "child.target").await;
}

#[tokio::test]
async fn moved_plan_rejects_undeclared_destination() {
    let project = Project::new(None, false, false);
    let before = std::fs::read(project.directory.path().join("carina.state.json")).unwrap();
    let error = project
        .plan()
        .await
        .expect_err("an undeclared target cannot authorize a plan");
    let message = crate::error::format_error_with_source_chain(&error);
    assert!(
        message.contains("Undeclared")
            && message.contains("moved.to")
            && message.contains("target"),
        "{message}"
    );
    assert_eq!(
        std::fs::read(project.directory.path().join("carina.state.json")).unwrap(),
        before
    );
}

#[tokio::test]
async fn explicit_move_reports_provider_mismatch_before_a_declared_source_collision() {
    let project = Project::cross_instance_with_separate_moved_file();
    std::fs::write(
        project.directory.path().join("old.crn"),
        "let old = mock.test.resource { name = 'thing' directives { provider = first } }\n",
    )
    .unwrap();
    let before = std::fs::read(project.directory.path().join("carina.state.json")).unwrap();
    let error = project
        .plan()
        .await
        .expect_err("cross-instance move must fail before pair collisions");
    let AppError::ResolvedMove(carina_core::effect::ResolvedMoveMismatch::ProviderInstance {
        location: Some(location),
        from,
        to,
    }) = error
    else {
        panic!("expected the located provider-instance mismatch: {error}");
    };
    assert_eq!(from.provider_instance(), Some("first"));
    assert_eq!(to.provider_instance(), Some("second"));
    assert!(location.file().path().ends_with("moved.crn"));
    assert_eq!(location.span().start_line(), 4);
    assert_eq!(location.span().start_column(), 10);
    assert_eq!(
        std::fs::read(project.directory.path().join("carina.state.json")).unwrap(),
        before
    );
}

#[test]
fn moved_present_row_without_loaded_token_is_an_error() {
    let project = Project::new(None, false, false);
    let parsed = project.configuration();
    let mut state = StateFile::new();
    state
        .upsert_resource(carina_state::ResourceState::new(
            "test.resource",
            "old",
            "mock",
        ))
        .unwrap();
    let mut warnings = Vec::new();
    let Err(error) = resolve_explicit_moved_blocks(
        &parsed.state_blocks,
        &Some(state),
        |_| None,
        &mut |warning| warnings.push(warning),
    ) else {
        panic!("a present in-memory row cannot authorize a move");
    };
    assert!(
        error.to_string().contains("not read from a state document"),
        "{error}"
    );
    assert!(matches!(error, AppError::MoveStateRow(_)));
    assert!(warnings.is_empty());
}

#[test]
fn anonymous_present_row_without_loaded_token_is_an_error() {
    let project = Project::new(None, false, false);
    let parsed = project.configuration();
    let mut state = carina_state::load_state(
        &std::fs::read_to_string(project.directory.path().join("carina.state.json")).unwrap(),
    )
    .unwrap();
    state
        .upsert_resource(carina_state::ResourceState::new(
            "test.resource",
            "memory",
            "mock",
        ))
        .unwrap();
    let ctx = WiringContext::new_for_test(
        &crate::test_support::TestCommandRuntime::new(),
        Vec::new(),
        &[],
    );
    let result = AnonymousReconciliationStateView::new(
        &ctx,
        &state,
        &ResolvedMovePairs::from_addressed_moves(AddressedMoves::preserve_addresses(&[])),
        AnonymousIdentityDeclarations {
            managed: &parsed.resources,
            data_sources: &parsed.data_sources,
        },
    );
    let error = result
        .err()
        .expect("a new in-memory row has no decode evidence");
    let AppError::MoveStateRow(error) = error else {
        panic!("expected typed missing-row evidence")
    };
    assert_eq!(error.id().identity_str(), "memory");
}
