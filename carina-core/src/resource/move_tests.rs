use super::*;
use crate::differ::{Orphan, Orphans};
use crate::effect::Effect;
use crate::state_document::{CurrentInstance, DecodedResourceState, current_from_state_row};

fn fixture(kind: &str) -> (ResolvedResourceId, CurrentInstance) {
    let mut current = serde_json::json!({
        "kind": kind, "started_at": "2026-10-23T08:00:00Z"
    });
    if kind == "create_in_flight" {
        current["envelope"] = serde_json::json!({
            "token": "pending", "identifier": "issued-id",
            "write_only": {"password": "sent"}, "secrets": {},
            "issued_names": {"name": "issued-source"}
        });
    } else {
        current["issued_names"] = serde_json::json!({"name": "issued-source"});
    }
    let row: DecodedResourceState = serde_json::from_value(serde_json::json!({
        "provider": "mock", "resource_type": "test.resource", "identity": "source",
        "directives": {"provider_instance": "source-route"},
        "prefixes": {"name": "issued-"}, "current": current,
    }))
    .unwrap();
    (row.id(), row.current().clone())
}

fn unrelated_move(id: &ResolvedResourceId) -> Effect {
    Effect::Move(crate::effect::MoveEdge::for_test(
        ResolvedResourceId::with_provider_identity(
            id.provider.clone(),
            id.resource_type.clone(),
            "unrelated",
            id.provider_instance.clone(),
        ),
        ResolvedResourceId::with_provider_identity(
            id.provider.clone(),
            id.resource_type.clone(),
            "destination",
            id.provider_instance.clone(),
        ),
        None,
    ))
}

fn reject_current(kind: &str, restore: bool) {
    let (id, stored) = fixture(kind);
    let mut current = current_from_state_row(&id, &stored, &Default::default());
    let before = current.clone();
    let effect = unrelated_move(&id);
    let authority = effect.move_authority().unwrap();
    let result = if restore {
        current.restore_move_source(&authority)
    } else {
        current.rebind_for_move(&authority)
    };
    assert_eq!(
        current.id(),
        before.id(),
        "a mismatched move must preserve the complete record ID"
    );
    crate::assert_differ_eq!(&current, &before);
    assert!(
        result.is_err(),
        "a mismatched move must be rejected: {result:?}"
    );
}

fn reject_instance(kind: &str) {
    let (id, mut stored) = fixture(kind);
    let before = serde_json::to_value(&stored).unwrap();
    let effect = unrelated_move(&id);
    let result = stored.rebind_for_move(&effect.move_authority().unwrap());
    let after = current_from_state_row(&id, &stored, &Default::default());
    assert_eq!(
        after.id(),
        id.as_inner(),
        "a mismatched move must preserve the create record's own ID"
    );
    assert_eq!(serde_json::to_value(&stored).unwrap(), before);
    assert!(
        result.is_err(),
        "a mismatched persisted move must be rejected: {result:?}"
    );
}

fn reject_orphan(kind: &str, take: bool) {
    let (id, stored) = fixture(kind);
    let current = current_from_state_row(&id, &stored, &Default::default());
    let orphan = match current {
        Current::CreateInFlight(pending) => {
            Orphan::create_in_flight(pending, None, PersistedDirectives::default())
        }
        Current::CreateOutcomeUnknown(unknown) => {
            Orphan::create_outcome_unknown(unknown, None, PersistedDirectives::default())
        }
        other => panic!("expected create record: {other:?}"),
    };
    let effect = unrelated_move(&id);
    let authority = effect.move_authority().unwrap();
    let key = ResolvedResourceId::new(authority.from().clone());
    let mut orphans = Orphans::from([(key, orphan)]);
    let before = format!("{orphans:?}");
    let result = if take {
        orphans.take_rebound(&authority).map(|_| ())
    } else {
        orphans.rekey(&authority).map(|_| ())
    };
    assert_eq!(
        format!("{orphans:?}"),
        before,
        "a mismatched move must retain the unchanged orphan"
    );
    assert!(
        result.is_err(),
        "a mismatched orphan move must be rejected: {result:?}"
    );
}

#[test]
fn move_authority_rejects_current_create_in_flight() {
    reject_current("create_in_flight", false);
}
#[test]
fn move_authority_rejects_current_create_outcome_unknown() {
    reject_current("create_outcome_unknown", false);
}
#[test]
fn move_authority_rejects_restore_create_in_flight() {
    reject_current("create_in_flight", true);
}
#[test]
fn move_authority_rejects_restore_create_outcome_unknown() {
    reject_current("create_outcome_unknown", true);
}
#[test]
fn move_authority_rejects_instance_create_in_flight() {
    reject_instance("create_in_flight");
}
#[test]
fn move_authority_rejects_instance_create_outcome_unknown() {
    reject_instance("create_outcome_unknown");
}
#[test]
fn move_authority_rejects_orphan_rekey_create_in_flight() {
    reject_orphan("create_in_flight", false);
}
#[test]
fn move_authority_rejects_orphan_rekey_create_outcome_unknown() {
    reject_orphan("create_outcome_unknown", false);
}
#[test]
fn move_authority_rejects_orphan_take_rebound_create_in_flight() {
    reject_orphan("create_in_flight", true);
}
#[test]
fn move_authority_rejects_orphan_take_rebound_create_outcome_unknown() {
    reject_orphan("create_outcome_unknown", true);
}
