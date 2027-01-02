use serde::{Deserialize, Serialize};
use std::collections::HashMap;

use crate::resource::{
    Current, LoopElementOrigin, ResolvedResourceId, ResourceId, ResourceIdentity,
    StateDependencyKind, StateDestroyDependencies,
};

/// A move emitted by address reconciliation or decoded from a saved plan.
///
/// Both ends share one provider instance. Saved-plan decoding checks this;
/// core construction derives the destination instance from the source.
///
/// Loose IDs cannot construct an edge directly:
///
/// ```compile_fail,E0451
/// use carina_core::{effect::MoveEdge, resource::ResolvedResourceId};
/// fn forge(from: ResolvedResourceId, to: ResolvedResourceId) -> MoveEdge {
///     MoveEdge { from, to, origin: None }
/// }
/// ```
///
/// Effects require the edge, rather than loose IDs:
///
/// ```compile_fail,E0559
/// use carina_core::{effect::Effect, resource::ResolvedResourceId};
/// fn forge(from: ResolvedResourceId, to: ResolvedResourceId) -> Effect {
///     Effect::Move { from, to, origin: None }
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "MoveEdgeWire")]
pub struct MoveEdge {
    from: ResolvedResourceId,
    to: ResolvedResourceId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    origin: Option<Box<LoopElementOrigin>>,
}

#[derive(Deserialize)]
struct MoveEdgeWire {
    from: ResolvedResourceId,
    to: ResolvedResourceId,
    #[serde(default)]
    origin: Option<Box<LoopElementOrigin>>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "move {from} (provider instance {from_instance}) -> {to} (provider instance {to_instance}) crosses provider instances",
    from_instance = .from.provider_instance().unwrap_or("<default>"),
    to_instance = .to.provider_instance().unwrap_or("<default>")
)]
struct MoveEdgeInstanceMismatch {
    from: Box<ResolvedResourceId>,
    to: Box<ResolvedResourceId>,
}

impl TryFrom<MoveEdgeWire> for MoveEdge {
    type Error = MoveEdgeInstanceMismatch;

    fn try_from(wire: MoveEdgeWire) -> Result<Self, Self::Error> {
        if wire.from.provider_instance() != wire.to.provider_instance() {
            return Err(MoveEdgeInstanceMismatch {
                from: Box::new(wire.from),
                to: Box::new(wire.to),
            });
        }
        Ok(Self {
            from: wire.from,
            to: wire.to,
            origin: wire.origin,
        })
    }
}

impl MoveEdge {
    /// Derive the destination instance and preserve its identity verbatim.
    ///
    /// ```compile_fail,E0624
    /// use carina_core::{effect::MoveEdge, resource::{ResolvedResourceId, ResourceIdentity}};
    /// fn forge(from: ResolvedResourceId, identity: ResourceIdentity) -> MoveEdge {
    ///     MoveEdge::new(from, "mock", "test.resource", identity, None)
    /// }
    /// ```
    pub(super) fn new(
        from: ResolvedResourceId,
        provider: impl Into<String>,
        resource_type: impl Into<String>,
        identity: ResourceIdentity,
        origin: Option<LoopElementOrigin>,
    ) -> Self {
        let to = ResolvedResourceId::with_provider_identity(
            provider,
            resource_type,
            identity,
            from.provider_instance().map(str::to_owned),
        );
        Self {
            from,
            to,
            origin: origin.map(Box::new),
        }
    }

    pub fn from(&self) -> &ResolvedResourceId {
        &self.from
    }

    pub fn to(&self) -> &ResolvedResourceId {
        &self.to
    }

    pub fn origin(&self) -> Option<&LoopElementOrigin> {
        self.origin.as_deref()
    }

    pub fn authority(&self) -> MoveAuthority<'_> {
        MoveAuthority {
            from: &self.from,
            to: &self.to,
            cause: MoveCause::Other,
        }
    }

    pub(crate) fn with_origin(mut self, origin: Option<LoopElementOrigin>) -> Self {
        self.origin = origin.map(Box::new);
        self
    }

    #[cfg(any(test, feature = "test-utils"))]
    #[doc(hidden)]
    pub fn for_test(
        from: ResolvedResourceId,
        to: ResolvedResourceId,
        origin: Option<LoopElementOrigin>,
    ) -> Self {
        Self::try_from(MoveEdgeWire {
            from,
            to,
            origin: origin.map(Box::new),
        })
        .unwrap_or_else(|error| panic!("{error}"))
    }
}

/// Capability to rebind current state along one move edge.
///
/// Obtain it through [`MoveEdge::authority`] or [`super::ResolvedMove::authority`].
/// Rebinding checks the record's complete source ID; restoring checks its complete
/// destination ID before changing it.
///
/// ```compile_fail,E0451
/// use carina_core::{effect::MoveAuthority, resource::ResolvedResourceId};
/// fn forge<'a>(from: &'a ResolvedResourceId, to: &'a ResolvedResourceId) -> MoveAuthority<'a> {
///     MoveAuthority { from, to }
/// }
/// ```
///
/// Restoration cannot expose authority for a reversed edge.
///
/// ```compile_fail,E0599
/// use carina_core::effect::MoveAuthority;
/// fn reverse(authority: &MoveAuthority<'_>) {
///     let _ = authority.reversed();
/// }
/// ```
#[derive(Debug, Clone, Copy)]
pub struct MoveAuthority<'a> {
    from: &'a ResolvedResourceId,
    to: &'a ResolvedResourceId,
    cause: MoveCause,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MoveCause {
    MovedBlock,
    Other,
}

impl<'a> MoveAuthority<'a> {
    pub(super) fn from_resolved(resolved: &'a super::ResolvedMove) -> Self {
        Self {
            from: resolved.edge.from(),
            to: resolved.edge.to(),
            cause: resolved.cause,
        }
    }

    pub fn from(&self) -> &'a ResourceId {
        self.from.as_inner()
    }

    pub fn to(&self) -> &'a ResourceId {
        self.to.as_inner()
    }

    pub(crate) fn authored_from(&self) -> Option<&'a ResourceId> {
        match self.cause {
            MoveCause::MovedBlock => Some(self.from()),
            MoveCause::Other => None,
        }
    }
}

/// A scheduling address after the plan's moves, preserving the provider instance.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct ScheduleAddress(ResolvedResourceId);

/// State destroy dependencies projected into scheduling addresses.
pub(crate) struct ScheduleDestroyDependencies(StateDestroyDependencies);

impl ScheduleDestroyDependencies {
    pub(crate) fn kind(&self, id: &ScheduleAddress) -> Option<StateDependencyKind> {
        self.0.kind(&id.0)
    }

    pub(crate) fn contains(&self, id: &ScheduleAddress) -> bool {
        self.0.contains(&id.0)
    }
}

/// Projects pre-move row addresses while preserving each object's provider instance.
/// Construct only from checked move authorities or resolved move edges.
///
/// ```compile_fail,E0277
/// use carina_core::{effect::MoveProjection, resource::ResolvedResourceId};
/// fn forge(from: ResolvedResourceId, to: ResolvedResourceId) -> MoveProjection {
///     [(from, to)].into_iter().collect()
/// }
/// ```
#[derive(Debug, Clone)]
pub struct MoveProjection {
    moves: HashMap<(String, String, ResourceIdentity), ResolvedResourceId>,
}

impl MoveProjection {
    pub(crate) fn address(&self, id: &ResolvedResourceId) -> ScheduleAddress {
        ScheduleAddress(self.project(id))
    }

    pub(crate) fn destroy_dependencies(
        &self,
        dependencies: StateDestroyDependencies,
    ) -> ScheduleDestroyDependencies {
        ScheduleDestroyDependencies(dependencies.map_addresses(|id| self.project(&id)))
    }

    pub fn project(&self, id: &ResolvedResourceId) -> ResolvedResourceId {
        let key = (
            id.provider().to_owned(),
            id.resource_type().to_owned(),
            id.identity().clone(),
        );
        self.moves.get(&key).map_or_else(
            || id.clone(),
            |to| {
                ResolvedResourceId::with_provider_identity(
                    to.provider(),
                    to.resource_type(),
                    to.identity().clone(),
                    id.provider_instance().map(str::to_owned),
                )
            },
        )
    }
}

impl<'a> FromIterator<MoveAuthority<'a>> for MoveProjection {
    fn from_iter<T: IntoIterator<Item = MoveAuthority<'a>>>(iter: T) -> Self {
        Self {
            moves: iter
                .into_iter()
                .map(|authority| {
                    (
                        (
                            authority.from.provider().to_owned(),
                            authority.from.resource_type().to_owned(),
                            authority.from.identity().clone(),
                        ),
                        authority.to.clone(),
                    )
                })
                .collect(),
        }
    }
}

impl From<&[MoveEdge]> for MoveProjection {
    fn from(edges: &[MoveEdge]) -> Self {
        edges.iter().map(MoveEdge::authority).collect()
    }
}

impl From<&super::ResolvedMovePairs> for MoveProjection {
    fn from(pairs: &super::ResolvedMovePairs) -> Self {
        Self::from(pairs.as_slice())
    }
}

impl Current {
    pub(crate) fn restore_move_source(
        &mut self,
        authority: &MoveAuthority<'_>,
    ) -> Result<(), crate::differ::CurrentMoveRoutingMismatch> {
        // The temporary direction is local to restoring this payload and
        // cannot escape as authority for another planned effect.
        let restoring = MoveAuthority {
            from: authority.to,
            to: authority.from,
            cause: MoveCause::Other,
        };
        self.rebind_for_move(&restoring)?;
        self.clear_moved_from();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projection_preserves_each_objects_instance() {
        let from = ResolvedResourceId::with_provider_identity(
            "mock",
            "test.resource",
            "old",
            Some("east".into()),
        );
        let to = ResolvedResourceId::with_provider_identity(
            "other",
            "other.resource",
            "new",
            Some("east".into()),
        );
        let edge = MoveEdge::for_test(from.clone(), to.clone(), None);
        let projection = MoveProjection::from(std::slice::from_ref(&edge));
        assert_eq!(projection.project(&from), to);
        for instance in [None, Some("west")] {
            let old = ResolvedResourceId::with_provider_identity(
                "mock",
                "test.resource",
                "old",
                instance.map(str::to_owned),
            );
            assert_eq!(
                projection.project(&old),
                ResolvedResourceId::with_provider_identity(
                    "other",
                    "other.resource",
                    "new",
                    instance.map(str::to_owned),
                ),
            );
        }
        for unrelated in [
            ResolvedResourceId::with_provider_identity("mock", "test.resource", "unrelated", None),
            ResolvedResourceId::with_provider_identity("mock", "other.resource", "old", None),
            ResolvedResourceId::with_provider_identity("other", "test.resource", "old", None),
        ] {
            assert_eq!(projection.project(&unrelated), unrelated);
        }
        let empty: MoveProjection = std::iter::empty().collect();
        assert_eq!(empty.project(&from), from);
    }

    #[test]
    fn cross_instance_admission_returns_typed_ids_and_message() {
        for (from_instance, to_instance) in [
            (Some("east"), Some("west")),
            (None, Some("west")),
            (Some("east"), None),
        ] {
            let id = |identity, instance: Option<&str>| {
                ResolvedResourceId::with_provider_identity(
                    "mock",
                    "test.resource",
                    identity,
                    instance.map(str::to_owned),
                )
            };
            let from = id("old", from_instance);
            let to = id("new", to_instance);
            let error: MoveEdgeInstanceMismatch = MoveEdge::try_from(MoveEdgeWire {
                from: from.clone(),
                to: to.clone(),
                origin: None,
            })
            .unwrap_err();
            assert_eq!(error.from.as_ref(), &from);
            assert_eq!(error.to.as_ref(), &to);
            assert_eq!(
                error.to_string(),
                format!(
                    "move {from} (provider instance {}) -> {to} (provider instance {}) crosses provider instances",
                    from_instance.unwrap_or("<default>"),
                    to_instance.unwrap_or("<default>"),
                )
            );
        }
    }

    #[test]
    #[should_panic(expected = "crosses provider instances")]
    fn test_constructor_rejects_cross_instance_edges() {
        MoveEdge::for_test(
            ResolvedResourceId::with_provider_identity(
                "mock",
                "test.resource",
                "old",
                Some("east".into()),
            ),
            ResolvedResourceId::with_provider_identity(
                "mock",
                "test.resource",
                "new",
                Some("west".into()),
            ),
            None,
        );
    }
}
