PLAN_FIXTURE = cargo run --manifest-path $(CURDIR)/Cargo.toml -p carina-cli --example plan-fixture --quiet --
PLAN_IMAGE_THEME = $(if $(strip $(THEME)),--image-theme "$(THEME)")

plan-image:
	$(if $(strip $(FIXTURE)),,$(error FIXTURE is required, for example FIXTURE=mixed_operations))
	$(if $(strip $(OUT)),,$(error OUT is required, for example OUT=/tmp/plan.png))
	$(PLAN_FIXTURE) $(FIXTURE) --image "$(OUT)" $(PLAN_IMAGE_THEME)

plan-image-inline:
	$(if $(strip $(FIXTURE)),,$(error FIXTURE is required, for example FIXTURE=mixed_operations))
	$(PLAN_FIXTURE) $(FIXTURE) --image-inline $(PLAN_IMAGE_THEME)

plan-all-create:
	$(PLAN_FIXTURE) all_create
plan-reads:
	$(PLAN_FIXTURE) reads_literal
plan-reads-consumers:
	$(PLAN_FIXTURE) reads_consumers
plan-reads-deferred:
	$(PLAN_FIXTURE) reads_deferred
plan-reads-chained:
	$(PLAN_FIXTURE) reads_chained
plan-reads-module:
	$(PLAN_FIXTURE) reads_module
plan-reads-mixed:
	$(PLAN_FIXTURE) reads_mixed
plan-reads-outputs:
	$(PLAN_FIXTURE) reads_outputs
plan-pending-inputs:
	$(PLAN_FIXTURE) pending_inputs
plan-no-changes:
	$(PLAN_FIXTURE) no_changes
plan-state-only-directive-change:
	$(PLAN_FIXTURE) state_only_directive_change
plan-empty-explicit-children-no-changes:
	$(PLAN_FIXTURE) empty_explicit_children_no_changes
plan-mixed:
	$(PLAN_FIXTURE) mixed_operations
plan-image-module-cascade:
	$(PLAN_FIXTURE) plan_image_module_cascade
plan-image-reference-layout:
	$(PLAN_FIXTURE) plan_image_reference_layout
plan-image-anonymous:
	$(PLAN_FIXTURE) plan_image_anonymous
plan-replace-create-only:
	$(PLAN_FIXTURE) replace_create_only
plan-anonymous-create-only-rekey:
	$(PLAN_FIXTURE) anonymous_create_only_rekey
plan-anonymous-old-identity-name-override:
	$(PLAN_FIXTURE) anonymous_old_identity_name_override
plan-anonymous-old-identity-update:
	$(PLAN_FIXTURE) anonymous_old_identity_update
plan-anonymous-loop-insert-before:
	$(PLAN_FIXTURE) anonymous_loop_insert_before
plan-anonymous-loop-reorder:
	$(PLAN_FIXTURE) anonymous_loop_reorder
plan-anonymous-loop-delete-earlier:
	$(PLAN_FIXTURE) anonymous_loop_delete_earlier
plan-anonymous-loop-sibling-files:
	$(PLAN_FIXTURE) anonymous_loop_sibling_files
plan-anonymous-loop-same-tail:
	$(PLAN_FIXTURE) anonymous_loop_same_tail
plan-anonymous-if-legacy:
	$(PLAN_FIXTURE) anonymous_if_legacy
plan-anonymous-loop-deferred-map:
	$(PLAN_FIXTURE) anonymous_loop_deferred_map
plan-anonymous-loop-module-call:
	$(PLAN_FIXTURE) anonymous_loop_module_call
plan-anonymous-loop-claimed-legacy:
	$(PLAN_FIXTURE) anonymous_loop_claimed_legacy
plan-anonymous-loop-new-id-exists:
	$(PLAN_FIXTURE) anonymous_loop_new_id_exists
plan-replace-with-non-forcing-diffs:
	$(PLAN_FIXTURE) replace_with_non_forcing_diffs
plan-delete:
	$(PLAN_FIXTURE) delete_orphan
plan-deposed-delete:
	$(PLAN_FIXTURE) deposed_delete
plan-deposed-delete-update-dependency:
	$(PLAN_FIXTURE) deposed_delete_update_dependency
plan-delete-list-of-maps:
	$(PLAN_FIXTURE) delete_orphan_list_of_maps
plan-state-blocks:
	$(PLAN_FIXTURE) state_blocks
plan-removed-missing-identifier:
	$(PLAN_FIXTURE) removed_missing_identifier
plan-compact:
	$(PLAN_FIXTURE) compact --detail none
plan-map-diff:
	$(PLAN_FIXTURE) map_key_diff
plan-map-added-from-none:
	$(PLAN_FIXTURE) map_added_from_none
plan-map-attribute-removed:
	$(PLAN_FIXTURE) map_attribute_removed
plan-nested-map-diff:
	$(PLAN_FIXTURE) nested_map_diff
plan-list-diff-added-struct:
	$(PLAN_FIXTURE) list_diff_added_struct
plan-list-diff-removed-struct:
	$(PLAN_FIXTURE) list_diff_removed_struct
plan-list-diff-modified-with-unchanged:
	$(PLAN_FIXTURE) list_diff_modified_with_unchanged
plan-list-diff-best-first-mid-insert:
	$(PLAN_FIXTURE) list_diff_best_first_mid_insert
plan-list-diff-modified-with-unchanged-nested:
	$(PLAN_FIXTURE) list_diff_modified_with_unchanged_nested
plan-list-diff-paired-all-unchanged-dropped:
	$(PLAN_FIXTURE) list_diff_paired_all_unchanged_dropped
plan-list-diff-string-list-grew:
	$(PLAN_FIXTURE) list_diff_string_list_grew
plan-map-field-string-list-grew:
	$(PLAN_FIXTURE) map_field_string_list_grew
plan-nested-list-of-maps-all-dropped:
	$(PLAN_FIXTURE) nested_list_of_maps_all_dropped
plan-enum-display:
	$(PLAN_FIXTURE) enum_display
plan-string-dot-suffix:
	$(PLAN_FIXTURE) string_dot_suffix
plan-no-changes-enum:
	$(PLAN_FIXTURE) no_changes_enum
plan-dynamic-enum-az-no-diff:
	$(PLAN_FIXTURE) dynamic_enum_az_no_diff
plan-route53-hosted-zone-name-strip-suffix-no-diff:
	$(PLAN_FIXTURE) route53_hosted_zone_name_strip_suffix_no_diff
plan-destroy-full:
	$(PLAN_FIXTURE) destroy_full --destroy
plan-destroy-orphans:
	$(PLAN_FIXTURE) destroy_orphans --destroy
plan-read-only-attrs:
	$(PLAN_FIXTURE) read_only_attrs
plan-default-values:
	$(PLAN_FIXTURE) default_values
plan-explicit:
	$(PLAN_FIXTURE) explicit --detail explicit
plan-default-tags:
	$(PLAN_FIXTURE) default_tags
plan-default-tags-update-replace:
	$(PLAN_FIXTURE) default_tags_update_replace
plan-depends-on:
	$(PLAN_FIXTURE) depends_on
plan-postfix-access:
	$(PLAN_FIXTURE) postfix_access
plan-resolved-value-constraint-multifile:
	$(PLAN_FIXTURE) resolved_value_constraint_multifile
plan-required-by-resources:
	$(PLAN_FIXTURE) required_by_resources
plan-required-by-deferred:
	$(PLAN_FIXTURE) required_by_deferred
plan-wait-cert:
	$(PLAN_FIXTURE) wait_cert
plan-secret-values:
	$(PLAN_FIXTURE) secret_values
plan-pending-prefix-name:
	$(PLAN_FIXTURE) pending_prefix_name
plan-nested-write-only:
	$(PLAN_FIXTURE) nested_write_only
plan-ignore-changes-readable:
	$(PLAN_FIXTURE) ignore_changes_readable
plan-moved-with-changes:
	$(PLAN_FIXTURE) moved_with_changes
plan-moved-prev-keys:
	$(PLAN_FIXTURE) moved_prev_keys
plan-moved-pure:
	$(PLAN_FIXTURE) moved_pure
plan-moved-let-to-for-bound:
	$(PLAN_FIXTURE) moved_let_to_for_bound
plan-moved-let-to-for-unbound:
	$(PLAN_FIXTURE) moved_let_to_for_unbound
plan-moved-let-to-for-map:
	$(PLAN_FIXTURE) moved_let_to_for_map
plan-moved-let-to-for-unbound-reference:
	$(PLAN_FIXTURE) moved_let_to_for_unbound_reference
plan-moved-let-to-for-read-loop:
	$(PLAN_FIXTURE) moved_let_to_for_read_loop
plan-moved-let-to-for-read-loop-module:
	$(PLAN_FIXTURE) moved_let_to_for_read_loop_module
plan-moved-hint-let-to-for:
	$(PLAN_FIXTURE) moved_hint_let_to_for
plan-moved-hint-read-loop:
	$(PLAN_FIXTURE) moved_hint_read_loop
plan-moved-hint-read-loop-module:
	$(PLAN_FIXTURE) moved_hint_read_loop_module
plan-moved-hint-ambiguous:
	$(PLAN_FIXTURE) moved_hint_ambiguous
plan-moved-claims-precede-heuristics:
	$(PLAN_FIXTURE) moved_claims_precede_heuristics
plan-map-diff-tui:
	$(PLAN_FIXTURE) map_key_diff --tui
plan-all-create-tui:
	$(PLAN_FIXTURE) all_create --tui
plan-mixed-tui:
	$(PLAN_FIXTURE) mixed_operations --tui
plan-delete-tui:
	$(PLAN_FIXTURE) delete_orphan --tui
plan-moved-with-changes-tui:
	$(PLAN_FIXTURE) moved_with_changes --tui
plan-moved-pure-tui:
	$(PLAN_FIXTURE) moved_pure --tui
plan-fixtures:
	@echo "=== all_create ==="
	@$(MAKE) plan-all-create
	@echo ""
	@echo "=== no_changes ==="
	@$(MAKE) plan-no-changes
	@echo ""
	@echo "=== state_only_directive_change ==="
	@$(MAKE) plan-state-only-directive-change
	@echo ""
	@echo "=== mixed_operations ==="
	@$(MAKE) plan-mixed
	@echo ""
	@echo "=== delete_orphan ==="
	@$(MAKE) plan-delete
	@echo ""
	@echo "=== deposed_delete ==="
	@$(MAKE) plan-deposed-delete
	@echo ""
	@echo "=== deposed_delete_update_dependency ==="
	@$(MAKE) plan-deposed-delete-update-dependency
	@echo ""
	@echo "=== delete_orphan_list_of_maps ==="
	@$(MAKE) plan-delete-list-of-maps
	@echo ""
	@echo "=== compact ==="
	@$(MAKE) plan-compact
	@echo ""
	@echo "=== map_key_diff ==="
	@$(MAKE) plan-map-diff
	@echo "---"
	@$(MAKE) plan-map-added-from-none
	@echo "---"
	@$(MAKE) plan-map-attribute-removed
	@echo ""
	@echo "=== nested_map_diff ==="
	@$(MAKE) plan-nested-map-diff
	@echo "---"
	@$(MAKE) plan-list-diff-added-struct
	@echo "---"
	@$(MAKE) plan-list-diff-removed-struct
	@echo "---"
	@$(MAKE) plan-list-diff-modified-with-unchanged
	@echo "---"
	@$(MAKE) plan-list-diff-best-first-mid-insert
	@echo "---"
	@$(MAKE) plan-list-diff-modified-with-unchanged-nested
	@echo "---"
	@$(MAKE) plan-list-diff-paired-all-unchanged-dropped
	@echo "---"
	@$(MAKE) plan-list-diff-string-list-grew
	@echo "---"
	@$(MAKE) plan-map-field-string-list-grew
	@echo "---"
	@$(MAKE) plan-nested-list-of-maps-all-dropped
	@echo ""
	@echo "=== enum_display ==="
	@$(MAKE) plan-enum-display
	@echo ""
	@echo "=== no_changes_enum ==="
	@$(MAKE) plan-no-changes-enum
	@echo ""
	@echo "=== route53_hosted_zone_name_strip_suffix_no_diff ==="
	@$(MAKE) plan-route53-hosted-zone-name-strip-suffix-no-diff
	@echo ""
	@echo "=== destroy_full ==="
	@$(MAKE) plan-destroy-full
	@echo ""
	@echo "=== destroy_orphans ==="
	@$(MAKE) plan-destroy-orphans
	@echo "---"
	@$(MAKE) plan-destroy-list-struct-child-gutter
	@echo ""
	@echo "=== read_only_attrs ==="
	@$(MAKE) plan-read-only-attrs
	@echo ""
	@echo "=== default_values ==="
	@$(MAKE) plan-default-values
	@echo ""
	@echo "=== explicit ==="
	@$(MAKE) plan-explicit
	@echo ""
	@echo "=== default_tags ==="
	@$(MAKE) plan-default-tags
	@echo ""
	@echo "=== default_tags_update_replace ==="
	@$(MAKE) plan-default-tags-update-replace
	@echo ""
	@echo "=== state_blocks ==="
	@$(MAKE) plan-state-blocks
	@echo ""
	@echo "=== secret_values ==="
	@$(MAKE) plan-secret-values
	@echo ""
	@echo "=== pending_prefix_name ==="
	@$(MAKE) plan-pending-prefix-name
	@echo ""
	@echo "=== nested_write_only ==="
	@$(MAKE) plan-nested-write-only
	@echo ""
	@echo "=== moved_with_changes ==="
	@$(MAKE) plan-moved-with-changes
	@echo ""
	@echo "=== moved_prev_keys ==="
	@$(MAKE) plan-moved-prev-keys
	@echo ""
	@echo "=== moved_pure ==="
	@$(MAKE) plan-moved-pure
	@echo ""
	@echo "=== moved_let_to_for_bound ==="
	@$(MAKE) plan-moved-let-to-for-bound
	@echo ""
	@echo "=== moved_let_to_for_unbound ==="
	@$(MAKE) plan-moved-let-to-for-unbound
	@echo ""
	@echo "=== moved_let_to_for_map ==="
	@$(MAKE) plan-moved-let-to-for-map
	@echo ""
	@echo "=== moved_let_to_for_unbound_reference ==="
	@$(MAKE) plan-moved-let-to-for-unbound-reference
	@echo ""
	@echo "=== moved_let_to_for_read_loop ==="
	@$(MAKE) plan-moved-let-to-for-read-loop
	@echo ""
	@echo "=== moved_let_to_for_read_loop_module ==="
	@$(MAKE) plan-moved-let-to-for-read-loop-module
	@echo ""
	@echo "=== moved_hint_let_to_for ==="
	@$(MAKE) plan-moved-hint-let-to-for
	@echo ""
	@echo "=== moved_hint_read_loop ==="
	@$(MAKE) plan-moved-hint-read-loop
	@echo ""
	@echo "=== moved_hint_read_loop_module ==="
	@$(MAKE) plan-moved-hint-read-loop-module
	@echo ""
	@echo "=== moved_hint_ambiguous ==="
	@$(MAKE) plan-moved-hint-ambiguous
	@echo ""
	@echo "=== moved_claims_precede_heuristics ==="
	@$(MAKE) plan-moved-claims-precede-heuristics
	@echo ""
	@echo "=== upstream_state ==="
	@$(MAKE) plan-upstream-state
	@echo "---"
	@$(MAKE) plan-upstream-state-map-subscript
	@echo "---"
	@$(MAKE) plan-upstream-state-map-dot-notation
	@echo "---"
	@$(MAKE) plan-deferred-for-shape-mismatch
	@echo "---"
	@$(MAKE) plan-deferred-for-create-solo
	@echo "---"
	@$(MAKE) plan-deferred-for-anonymous
	@echo "---"
	@$(MAKE) plan-deferred-for-with-paired-destroy
	@echo "---"
	@$(MAKE) plan-deferred-for-with-dependent-wait
	@echo "---"
	@$(MAKE) plan-deferred-for-with-unrelated-delete
	@echo ""
	@echo "=== exports_replaced ==="
	@$(MAKE) plan-exports-replaced
	@echo ""
	@echo "=== policy_pretty ==="
	@$(MAKE) plan-policy-pretty
	@echo "---"
	@$(MAKE) plan-policy-pretty-nested
	@echo "---"
	@$(MAKE) plan-policy-pretty-dynamic-key-list
	@echo "---"
	@$(MAKE) plan-list-struct-child-gutter
	@echo "---"
	@$(MAKE) plan-list-diff-added-struct-child-gutter
	@echo "---"
	@$(MAKE) plan-pretty-long-string-list
	@echo "---"
	@$(MAKE) plan-pretty-short-string-list
	@echo ""
	@echo "=== provider_prefix ==="
	@$(MAKE) plan-provider-prefix
	@echo ""
	@echo "=== module_anonymous_resource ==="
	@$(MAKE) plan-module-anonymous-resource
	@echo ""
	@echo "=== multi_instance_create ==="
	@$(MAKE) plan-multi-instance-create
	@echo ""
	@echo "=== multi_instance_module ==="
	@$(MAKE) plan-multi-instance-module

plan-upstream-state:
	$(PLAN_FIXTURE) upstream_state
plan-upstream-state-map-subscript:
	$(PLAN_FIXTURE) upstream_state_map_subscript
plan-upstream-state-map-dot-notation:
	$(PLAN_FIXTURE) upstream_state_map_dot_notation
plan-deferred-for-shape-mismatch:
	$(PLAN_FIXTURE) deferred_for_shape_mismatch
plan-deferred-for-create-solo:
	$(PLAN_FIXTURE) deferred_for_create_solo
plan-deferred-for-anonymous:
	$(PLAN_FIXTURE) deferred_for_anonymous
plan-deferred-for-with-paired-destroy:
	$(PLAN_FIXTURE) deferred_for_with_paired_destroy
plan-deferred-for-with-dependent-wait:
	$(PLAN_FIXTURE) deferred_for_with_dependent_wait
plan-deferred-for-with-unrelated-delete:
	$(PLAN_FIXTURE) deferred_for_with_unrelated_delete
plan-exports:
	$(PLAN_FIXTURE) exports
plan-exports-replaced:
	$(PLAN_FIXTURE) exports_replaced
plan-exports-multifile:
	$(PLAN_FIXTURE) exports_multifile
plan-exports-multifile-let-literal:
	$(PLAN_FIXTURE) exports_multifile_let_literal
plan-exports-multifile-let-chain:
	$(PLAN_FIXTURE) exports_multifile_let_chain
plan-exports-multifile-let-chain-5hop:
	$(PLAN_FIXTURE) exports_multifile_let_chain_5hop
plan-exports-multifile-resource-attribute-ref:
	$(PLAN_FIXTURE) exports_multifile_resource_attribute_ref
plan-exports-multifile-module-output:
	$(PLAN_FIXTURE) exports_multifile_module_output
plan-exports-multifile-string-let-attr-rejected:
	$(PLAN_FIXTURE) exports_multifile_string_let_attr_access_rejected
plan-policy-pretty:
	$(PLAN_FIXTURE) policy_pretty
plan-policy-pretty-nested:
	$(PLAN_FIXTURE) policy_pretty_nested
plan-policy-pretty-dynamic-key-list:
	$(PLAN_FIXTURE) policy_pretty_dynamic_key_list
plan-list-struct-child-gutter:
	$(PLAN_FIXTURE) list_struct_child_gutter
plan-list-diff-added-struct-child-gutter:
	$(PLAN_FIXTURE) list_diff_added_struct_child_gutter
plan-destroy-list-struct-child-gutter:
	$(PLAN_FIXTURE) destroy_list_struct_child_gutter --destroy
plan-pretty-long-string-list:
	$(PLAN_FIXTURE) pretty_long_string_list
plan-pretty-short-string-list:
	$(PLAN_FIXTURE) pretty_short_string_list
plan-provider-prefix:
	$(PLAN_FIXTURE) provider_prefix
plan-module-anonymous-resource:
	$(PLAN_FIXTURE) module_anonymous_resource
plan-server-added-list-elements-changed:
	$(PLAN_FIXTURE) server_added_list_elements_changed
plan-keyed-partial-update-release:
	$(PLAN_FIXTURE) keyed_partial_update_release
plan-server-default-struct-leaf:
	$(PLAN_FIXTURE) server_default_struct_leaf
plan-multi-instance-create:
	$(PLAN_FIXTURE) multi_instance_create
plan-multi-instance-module:
	$(PLAN_FIXTURE) multi_instance_module
.PHONY: plan-image plan-all-create plan-no-changes plan-state-only-directive-change plan-empty-explicit-children-no-changes plan-no-changes-enum plan-dynamic-enum-az-no-diff plan-route53-hosted-zone-name-strip-suffix-no-diff plan-mixed plan-image-module-cascade plan-image-reference-layout plan-image-anonymous plan-delete plan-deposed-delete plan-deposed-delete-update-dependency plan-delete-list-of-maps plan-compact \
        plan-map-diff plan-replace-create-only plan-anonymous-create-only-rekey \
        plan-anonymous-old-identity-name-override plan-anonymous-old-identity-update \
        plan-anonymous-loop-insert-before plan-anonymous-loop-reorder \
        plan-anonymous-loop-delete-earlier plan-anonymous-loop-sibling-files \
        plan-anonymous-loop-same-tail plan-anonymous-if-legacy \
        plan-anonymous-loop-deferred-map plan-anonymous-loop-module-call \
        plan-anonymous-loop-claimed-legacy plan-anonymous-loop-new-id-exists \
        plan-replace-with-non-forcing-diffs \
        plan-list-diff-added-struct plan-list-diff-removed-struct \
        plan-list-diff-modified-with-unchanged \
        plan-list-diff-modified-with-unchanged-nested \
        plan-enum-display plan-string-dot-suffix plan-destroy-full plan-destroy-orphans plan-read-only-attrs \
        plan-default-values plan-explicit plan-default-tags plan-default-tags-update-replace plan-postfix-access \
        plan-required-by-resources plan-required-by-deferred \
        plan-state-blocks plan-removed-missing-identifier plan-secret-values plan-pending-prefix-name plan-nested-write-only plan-moved-with-changes plan-moved-prev-keys plan-moved-pure \
        plan-moved-let-to-for-bound plan-moved-let-to-for-unbound \
        plan-moved-let-to-for-map plan-moved-let-to-for-unbound-reference \
        plan-moved-let-to-for-read-loop \
        plan-moved-let-to-for-read-loop-module \
        plan-moved-hint-let-to-for plan-moved-hint-read-loop plan-moved-hint-read-loop-module \
        plan-moved-hint-ambiguous \
        plan-moved-claims-precede-heuristics \
        plan-upstream-state \
        plan-upstream-state-map-subscript plan-upstream-state-map-dot-notation \
        plan-deferred-for-shape-mismatch plan-deferred-for-create-solo plan-deferred-for-anonymous \
        plan-deferred-for-with-paired-destroy plan-deferred-for-with-unrelated-delete \
        plan-exports plan-exports-replaced plan-exports-multifile \
        plan-exports-multifile-let-literal plan-exports-multifile-let-chain \
        plan-exports-multifile-let-chain-5hop \
        plan-exports-multifile-resource-attribute-ref \
        plan-exports-multifile-module-output \
        plan-exports-multifile-string-let-attr-rejected \
        plan-policy-pretty \
        plan-policy-pretty-nested plan-policy-pretty-dynamic-key-list \
        plan-list-struct-child-gutter plan-list-diff-added-struct-child-gutter \
        plan-destroy-list-struct-child-gutter \
        plan-pretty-long-string-list plan-pretty-short-string-list plan-provider-prefix \
        plan-module-anonymous-resource plan-server-added-list-elements-changed plan-server-default-struct-leaf \
        plan-multi-instance-create plan-multi-instance-module \
        plan-map-diff-tui plan-all-create-tui plan-mixed-tui plan-delete-tui \
        plan-moved-with-changes-tui plan-moved-pure-tui plan-fixtures

# ---------------------------------------------------------------------------
# Install
# ---------------------------------------------------------------------------
#
# `cargo install --force` has a rebuild-avoidance quirk where it can reuse a
# previously-installed artifact when only a dependency crate changed, leaving
# ~/.cargo/bin with a stale binary even though `cargo install` exits 0.
#
# Always rebuild the release binaries explicitly and copy them into
# $(INSTALL_DIR). Safe to re-run; cheap when nothing changed.
#
# Uses `cargo metadata` to resolve the effective target directory, so this
# works with both the default `target/` and a custom `target-dir` set in
# .cargo/config.toml.

INSTALL_DIR ?= $(HOME)/.cargo/bin
CARGO_TARGET_DIR := $(shell cargo metadata --format-version 1 --no-deps | \
                            sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p')

install: install-cli install-lsp
install-cli:
	cargo build -p carina-cli --release
	install -m 755 "$(CARGO_TARGET_DIR)/release/carina" "$(INSTALL_DIR)/carina"
	@echo "Installed $(INSTALL_DIR)/carina"
install-lsp:
	cargo build -p carina-lsp --release
	install -m 755 "$(CARGO_TARGET_DIR)/release/carina-lsp" "$(INSTALL_DIR)/carina-lsp"
	@echo "Installed $(INSTALL_DIR)/carina-lsp"

.PHONY: install install-cli install-lsp

# ---------------------------------------------------------------------------
# VS Code extension packaging
# ---------------------------------------------------------------------------
#
# `make vscode-package` builds a `.vsix` for the VS Code extension. Install
# the result with: `code --install-extension editors/vscode/carina-X.Y.Z.vsix`.
# Do NOT install by copying the source directory into ~/.vscode/extensions/ —
# that path skips `npm install` and produces the silent activation failure
# described in #2420.

vscode-package:
	cd editors/vscode && npm run package

.PHONY: vscode-package
