use carina_core::provider_text::ProviderCause;

pub fn matches(cause: ProviderCause<'_>) -> bool {
    cause.matches_for_test::<std::io::Error>(|_| true)
}

// The partial-reason fixture must not grant native plaintext encoding.
pub fn partial_wire(partial: carina_core::provider::PartialReadDiagnostic) {
    let _ = partial.to_wire();
}
pub fn partial_matches(partial: carina_core::provider::PartialReadDiagnostic) -> bool {
    partial.diagnostic().as_cause().matches_for_test::<std::io::Error>(|_| true)
}

pub fn error_round_trip(error: carina_core::provider::ProviderError) {
    let _ = error.round_trip();
}

pub fn move_edge(
    from: carina_core::resource::ResolvedResourceId,
    to: carina_core::resource::ResolvedResourceId,
) {
    let _ = carina_core::effect::MoveEdge::for_test(from, to, None);
}

pub fn resolved_move(
    origin: carina_core::resource::ResolvedResourceId,
    projected_from: carina_core::resource::ResolvedResourceId,
    to: carina_core::resource::ResolvedResourceId,
) {
    let _ = carina_core::effect::ResolvedMove::for_test(origin, projected_from, to);
}

pub fn moved_addresses() {
    let _ = carina_core::parser::MovedAddresses::for_test("mock", "test.resource", "old", "new");
}

pub fn state_row_id(id: carina_core::resource::ResolvedResourceId) {
    let _ = carina_core::state_document::StateRowId::for_test(id);
}

pub fn persisted_move(
    mut current: carina_core::state_document::CurrentInstance,
    authority: carina_core::effect::MoveAuthority<'_>,
) {
    let _ = current.rebind_for_move(&authority);
}
