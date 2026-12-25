use serde::{Deserialize, Serialize};

use crate::parser::StateBlockAddress;
use crate::resource::{Current, LoopElementOrigin, ResolvedResourceId, ResourceId};

/// A move emitted by address reconciliation or decoded from a saved plan.
///
/// JSON deserialization deliberately remains a way to obtain an edge for saved plans.
/// Otherwise it comes from [`super::ResolvedMove`]. For explicit moves,
/// [`super::AddressedMoves::resolve`] checks a decoded source row against the
/// block and derives its destination with that row's provider instance.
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
pub struct MoveEdge {
    from: ResolvedResourceId,
    to: ResolvedResourceId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    origin: Option<Box<LoopElementOrigin>>,
}

impl MoveEdge {
    pub(super) fn new(
        from: ResolvedResourceId,
        to: ResolvedResourceId,
        origin: Option<LoopElementOrigin>,
    ) -> Self {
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
        MoveAuthority::new(&self.from, &self.to)
    }

    #[cfg(any(test, feature = "test-utils"))]
    #[doc(hidden)]
    pub fn for_test(
        from: ResolvedResourceId,
        to: ResolvedResourceId,
        origin: Option<LoopElementOrigin>,
    ) -> Self {
        Self::new(from, to, origin)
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
}

impl<'a> MoveAuthority<'a> {
    pub(super) fn new(from: &'a ResolvedResourceId, to: &'a ResolvedResourceId) -> Self {
        Self { from, to }
    }

    pub fn from(&self) -> &'a ResourceId {
        self.from.as_inner()
    }

    pub fn to(&self) -> &'a ResourceId {
        self.to.as_inner()
    }

    /// In-flight creates retain the provider instance that issued them.
    pub(crate) fn destination_address(&self) -> StateBlockAddress {
        StateBlockAddress::new(
            self.to.provider().to_string(),
            self.to.resource_type().to_string(),
            self.to.identity().clone(),
        )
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
        };
        self.rebind_for_move(&restoring)
    }
}
