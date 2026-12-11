//! The existing source-type admission, parameterized by its judgement owner.
use super::*;
use crate::schema::{CompiledAttributeType, EffectiveType, ShapeWalkBudget};

pub(super) enum StaticSourceData<'a> {
    Borrowed(&'a JudgedExprData),
    Converted(InferredExpr),
    WalkOwned,
}
impl StaticSourceData<'_> {
    pub(super) fn data(&self) -> Option<&JudgedExprData> {
        match self {
            Self::Borrowed(data) => Some(data),
            Self::Converted(data) => Some(&data.data),
            Self::WalkOwned => None,
        }
    }
}
#[derive(Clone, Copy)]
pub(super) enum StaticChild<'a> {
    Union(usize),
    List,
    Map,
    Field(&'a str),
}

/// The declaration and its definitions travel together at every resource child.
/// A projected TypeExpr alone cannot distinguish a real String sink from the
/// String sentinel at a recursive schema cutoff.
#[derive(Clone)]
pub(super) struct ResourceDestination<'d>(EffectiveType<'d>);

pub(super) enum StructFieldMatching<'a, 'd> {
    Canonical,
    Authored(&'a ResourceDestination<'d>),
}

pub(super) trait SourceFields: Copy + Default {
    fn select<'a, 'd>(
        destination: Option<&'a ResourceDestination<'d>>,
    ) -> Result<StructFieldMatching<'a, 'd>, MissingEvidence>;
}

/// Ordinary admission keeps the canonical traversal and its diagnostic owner.
#[derive(Clone, Copy, Default)]
pub(super) struct CanonicalFields;
impl SourceFields for CanonicalFields {
    fn select<'a, 'd>(
        _destination: Option<&'a ResourceDestination<'d>>,
    ) -> Result<StructFieldMatching<'a, 'd>, MissingEvidence> {
        Ok(StructFieldMatching::Canonical)
    }
}

/// Body probes need the authored field correspondence, including block aliases.
#[derive(Clone, Copy, Default)]
struct BodyFields;
impl SourceFields for BodyFields {
    fn select<'a, 'd>(
        destination: Option<&'a ResourceDestination<'d>>,
    ) -> Result<StructFieldMatching<'a, 'd>, MissingEvidence> {
        destination
            .map(StructFieldMatching::Authored)
            .ok_or_else(|| MissingEvidence::new("body source struct destination"))
    }
}

impl<'d> ResourceDestination<'d> {
    pub(super) fn declaration(&self) -> &'d CompiledAttributeType {
        self.0.as_type()
    }

    pub(super) fn effective_type(&self) -> &EffectiveType<'d> {
        &self.0
    }

    fn child(&self, child: StaticChild<'_>) -> Result<Self, InferenceError> {
        crate::schema::value_validation::resolve_assignment_declaration(
            self.declaration(),
            self.0.defs(),
        )
        .map_err(|error| InferenceError::SchemaResolution {
            error: Box::new(error),
        })?;
        let selected = match child {
            StaticChild::Union(index) => self.0.union_members().get(index).cloned(),
            StaticChild::List => self.0.list_element(),
            StaticChild::Map => self.0.map_value(),
            StaticChild::Field(name) => self
                .0
                .find_field_by_canonical_name_with_budget(name, &mut ShapeWalkBudget::new(64))
                .map(|field| field.value_type()),
        };
        selected
            .map(Self)
            .ok_or_else(|| MissingEvidence::new("static source destination child").into())
    }
}

pub(super) trait StaticSourceMode<'d>: Sized {
    type Fields: SourceFields;
    type Error: From<InferenceError> + From<MissingEvidence>;
    fn owner(&self) -> SourceAdmissionOwner {
        SourceAdmissionOwner::AuthoredSink
    }
    fn inference_failure(
        &mut self,
        expression: &JudgedExprData,
        error: &InferenceError,
        sink: &TypeExpr,
        context: AdmissionContext,
        config: &super::super::super::ProviderContext,
        destination: Option<ResourceDestination<'d>>,
    ) -> Self::Error;
    fn assignment_error(&self, expression: &JudgedExprData, sink: &TypeExpr) -> Self::Error {
        assignment_error(expression, sink).into()
    }
    fn typed_shape(
        &self,
        expression: &JudgedExprData,
        _actual: &TypeExpr,
        sink: &TypeExpr,
        _config: &super::super::super::ProviderContext,
    ) -> Result<ExpressionAdmission, Self::Error> {
        Err(self.assignment_error(expression, sink))
    }
    fn enter<'a>(
        &mut self,
        data: &'a JudgedExprData,
        sink: &TypeExpr,
        context: AdmissionContext,
        declaration: Option<&CompiledAttributeType>,
        config: &super::super::super::ProviderContext,
    ) -> Result<StaticSourceData<'a>, Self::Error>;
    fn child(
        &self,
        destination: Option<ResourceDestination<'d>>,
        child: StaticChild<'_>,
    ) -> Result<Option<ResourceDestination<'d>>, Self::Error>;
    fn value_check(&self) -> ExpressionAdmission;
    /// Missing field coverage is never a body type proof. The ordinary
    /// source pass retains its existing schema-walk allowance explicitly.
    fn unmatched_struct(
        &self,
        expression: &JudgedExprData,
        sink: &TypeExpr,
    ) -> Result<ExpressionAdmission, Self::Error> {
        Err(self.assignment_error(expression, sink))
    }
    fn probe(&self) -> Self;
    fn commit(&mut self, probe: Self);
    fn failed_union(
        &mut self,
        probes: Vec<(Self, Self::Error)>,
        fallback: InferenceError,
    ) -> Self::Error;
}
pub(super) struct OrdinarySourceMode<F = CanonicalFields>(
    pub(super) NoConversion,
    pub(super) F,
    pub(super) SourceAdmissionOwner,
);
impl<'d, F: SourceFields> StaticSourceMode<'d> for OrdinarySourceMode<F> {
    type Fields = F;
    type Error = InferenceError;
    fn owner(&self) -> SourceAdmissionOwner {
        self.2
    }
    fn inference_failure(
        &mut self,
        _expression: &JudgedExprData,
        error: &InferenceError,
        _sink: &TypeExpr,
        _context: AdmissionContext,
        _config: &super::super::super::ProviderContext,
        _destination: Option<ResourceDestination<'d>>,
    ) -> Self::Error {
        error.clone()
    }
    fn enter<'a>(
        &mut self,
        data: &'a JudgedExprData,
        _sink: &TypeExpr,
        _context: AdmissionContext,
        _declaration: Option<&CompiledAttributeType>,
        _config: &super::super::super::ProviderContext,
    ) -> Result<StaticSourceData<'a>, Self::Error> {
        Ok(StaticSourceData::Borrowed(data))
    }
    fn child(
        &self,
        destination: Option<ResourceDestination<'d>>,
        child: StaticChild<'_>,
    ) -> Result<Option<ResourceDestination<'d>>, Self::Error> {
        destination
            .map(|destination| destination.child(child))
            .transpose()
    }
    fn value_check(&self) -> ExpressionAdmission {
        ordinary_value_check(self.0)
    }
    fn unmatched_struct(
        &self,
        _expression: &JudgedExprData,
        _sink: &TypeExpr,
    ) -> Result<ExpressionAdmission, Self::Error> {
        Ok(ExpressionAdmission::UnprovenValueCheck)
    }
    fn probe(&self) -> Self {
        Self(self.0, self.1, self.2)
    }
    fn commit(&mut self, _probe: Self) {}
    fn failed_union(
        &mut self,
        _probes: Vec<(Self, Self::Error)>,
        fallback: InferenceError,
    ) -> Self::Error {
        fallback
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(super) enum JudgeSourceError {
    Ordinary(InferenceError),
    ReferenceOwned(Box<InferredUpstreamKindError>),
    Conversion,
}
impl From<InferenceError> for JudgeSourceError {
    fn from(error: InferenceError) -> Self {
        match error {
            InferenceError::InferredUpstreamKind { error } => Self::ReferenceOwned(error),
            error => Self::Ordinary(error),
        }
    }
}
impl From<MissingEvidence> for JudgeSourceError {
    fn from(error: MissingEvidence) -> Self {
        Self::Ordinary(error.into())
    }
}
struct JudgeSourceMode<'d> {
    defs: &'d std::collections::BTreeMap<String, CompiledAttributeType>,
    records: Vec<(
        Arc<conversion::ConversionTypeJudgement>,
        conversion::StaticVerdict,
    )>,
}
impl<'d> StaticSourceMode<'d> for JudgeSourceMode<'d> {
    type Fields = CanonicalFields;
    type Error = JudgeSourceError;
    fn inference_failure(
        &mut self,
        _expression: &JudgedExprData,
        error: &InferenceError,
        _sink: &TypeExpr,
        _context: AdmissionContext,
        _config: &super::super::super::ProviderContext,
        _destination: Option<ResourceDestination<'d>>,
    ) -> Self::Error {
        error.clone().into()
    }
    fn enter<'a>(
        &mut self,
        data: &'a JudgedExprData,
        sink: &TypeExpr,
        context: AdmissionContext,
        declaration: Option<&CompiledAttributeType>,
        config: &super::super::super::ProviderContext,
    ) -> Result<StaticSourceData<'a>, Self::Error> {
        let Some(converted) = &data.converted else {
            return Ok(StaticSourceData::Borrowed(data));
        };
        let declaration = declaration
            .ok_or_else(|| MissingEvidence::new("static conversion destination declaration"))?;
        // This use owns target/destination legality even when its source's
        // ordinary twin delegates to the value walk (including read-only runs).
        let mut verdict = converted.compute_destination(declaration, self.defs, config);
        if verdict.outcome().is_err() {
            self.records.push((converted.clone(), verdict));
            return Err(JudgeSourceError::Conversion);
        }
        let twin = converted.source().for_sink(sink, config);
        let context = if converted.is_bare() {
            AdmissionContext::Assignment
        } else {
            context
        };
        // Match main's precheck: an unavailable or still value-dependent
        // source supplies no static source type. Its destination walk owns it.
        let awaiting_source = match &twin.judgement {
            ExprJudgement::ValueDependent { shape: None, .. }
            | ExprJudgement::AuthorityUnavailable(_) => true,
            ExprJudgement::ValueDependent { shape: Some(_), .. }
            | ExprJudgement::Failed { .. }
            | ExprJudgement::Rejected { .. }
            | ExprJudgement::Typed { .. }
            | ExprJudgement::Declaration => false,
        };
        if awaiting_source
            || converted.source().structural_source
            || (context == AdmissionContext::Resource
                && matches!(twin.kind(), Some(InferredKind::Reference(_)))
                && twin.expression.check_owner() == ExpressionCheckOwner::BindingIndex)
            || (context == AdmissionContext::StructValue
                && twin.concrete()
                && !twin.requires_declared_assignment())
        {
            self.records.push((converted.clone(), verdict));
            // A handle still needs precisely the twin's ordinary type and
            // bare-handle diagnostics. Only conversion source checking abstains.
            return Ok(if converted.source().structural_source {
                StaticSourceData::Borrowed(&converted.source().data)
            } else {
                StaticSourceData::WalkOwned
            });
        }
        verdict = verdict.with_source(
            converted.source(),
            &conversion::ConversionContext {
                catalog: config,
                reference: crate::validation::admission::ReferenceSource::Unchecked,
            },
            conversion::SourceKnowledge::StaticOnly,
        );
        let outcome = verdict.outcome();
        let walk_owned = verdict.source_is_walk_owned();
        self.records.push((converted.clone(), verdict));
        match outcome {
            Ok(_) if walk_owned => Ok(StaticSourceData::WalkOwned),
            Ok(ty) => {
                let mut projected = declared(Ok(ty), data.concrete());
                projected.data_mut().diagnostic_scope = data.diagnostic_scope;
                projected.data_mut().authority = data.authority.clone();
                Ok(StaticSourceData::Converted(projected))
            }
            Err(_error) => Err(JudgeSourceError::Conversion),
        }
    }
    fn child(
        &self,
        destination: Option<ResourceDestination<'d>>,
        child: StaticChild<'_>,
    ) -> Result<Option<ResourceDestination<'d>>, Self::Error> {
        let destination =
            destination.ok_or_else(|| MissingEvidence::new("static source child destination"))?;
        destination.child(child).map(Some).map_err(Into::into)
    }
    // This is a static source-type check, not permission for an ordinary value
    // callback: the authored value still carries its conversion at the cursor.
    fn value_check(&self) -> ExpressionAdmission {
        ExpressionAdmission::ValueCheck
    }
    fn unmatched_struct(
        &self,
        _expression: &JudgedExprData,
        _sink: &TypeExpr,
    ) -> Result<ExpressionAdmission, Self::Error> {
        Ok(ExpressionAdmission::UnprovenValueCheck)
    }
    fn probe(&self) -> Self {
        Self {
            defs: self.defs,
            records: Vec::new(),
        }
    }
    fn commit(&mut self, probe: Self) {
        self.records.extend(probe.records);
    }
    fn failed_union(
        &mut self,
        probes: Vec<(Self, Self::Error)>,
        fallback: InferenceError,
    ) -> Self::Error {
        for (probe, error) in probes {
            match error {
                JudgeSourceError::Conversion => {
                    self.commit(probe);
                    return JudgeSourceError::Conversion;
                }
                JudgeSourceError::Ordinary(_) | JudgeSourceError::ReferenceOwned(_) => {}
            }
        }
        JudgeSourceError::Ordinary(fallback)
    }
}

pub(super) enum ResourceSourceAdmission {
    Ordinary(Result<ExpressionAdmission, InferenceError>),
    WalkOwned(Result<ExpressionAdmission, InferenceError>),
    JudgedStatically(Result<ExpressionAdmission, JudgeSourceError>),
}

pub(super) enum ResourceSourceCandidates {
    Ordinary(JudgedExpr),
    WithUpstreamElements {
        ordinary: JudgedExpr,
        slot: JudgedExpr,
    },
    ForBody {
        ordinary: JudgedExpr,
        slot: Option<JudgedExpr>,
    },
}

pub(super) enum ResourceSourceCheck {
    Existing {
        source: JudgedExpr,
        admission: ResourceSourceAdmission,
    },
    UpstreamBody(UpstreamBodyMismatch),
}

/// Only the additional assignment probe can mint this finding. Existing
/// source failures and conversion failures cannot enter the body batch.
pub(super) struct UpstreamBodyMismatch {
    source: JudgedExpr,
    error: InferenceError,
}

impl UpstreamBodyMismatch {
    pub(super) fn at_attribute(self, name: &str) -> (JudgedExpr, InferenceError) {
        let error = match self.error {
            InferenceError::UnknownType { reason } => InferenceError::UnknownType {
                reason: format!("attribute '{name}': {reason}"),
            },
            error => error,
        };
        (self.source, error)
    }
}

enum BodySourceError {
    Existing,
    Assignment(InferenceError),
}

impl From<InferenceError> for BodySourceError {
    fn from(_error: InferenceError) -> Self {
        Self::Existing
    }
}
impl From<MissingEvidence> for BodySourceError {
    fn from(_error: MissingEvidence) -> Self {
        Self::Existing
    }
}

#[derive(Clone, Copy)]
enum BodySourceMode {
    Assignment,
    CollectionInference,
}
impl<'d> StaticSourceMode<'d> for BodySourceMode {
    type Fields = BodyFields;
    type Error = BodySourceError;
    fn inference_failure(
        &mut self,
        expression: &JudgedExprData,
        _error: &InferenceError,
        sink: &TypeExpr,
        context: AdmissionContext,
        config: &super::super::super::ProviderContext,
        destination: Option<ResourceDestination<'d>>,
    ) -> Self::Error {
        // A list can retain every element even when no common element type
        // exists. Check those elements at the destination, with the same
        // upstream-origin authority as an otherwise inferable list.
        // Ordinary admission has already succeeded. This probe can only add
        // an assignment failure proved by the upstream element declaration.
        let Ok(TypeExpr::List(inner)) = crate::validation::resolve_type_expr(sink, config) else {
            return BodySourceError::Existing;
        };
        let Ok(child_destination) = self.child(destination, StaticChild::List) else {
            return BodySourceError::Existing;
        };
        for child in expression.elements() {
            if let Err(error) = admit_source_data(
                child,
                &inner,
                context,
                config,
                &mut Self::CollectionInference,
                child_destination.clone(),
            ) {
                return error;
            }
        }
        BodySourceError::Existing
    }
    fn typed_shape(
        &self,
        expression: &JudgedExprData,
        actual: &TypeExpr,
        sink: &TypeExpr,
        config: &super::super::super::ProviderContext,
    ) -> Result<ExpressionAdmission, Self::Error> {
        admit_inferred_assignment(expression, actual, sink, config, self)
    }
    fn assignment_error(&self, expression: &JudgedExprData, sink: &TypeExpr) -> Self::Error {
        match expression.slot_type_origin {
            SlotTypeOrigin::Ordinary => BodySourceError::Existing,
            SlotTypeOrigin::UpstreamElement => {
                let error = match (self, expression.static_type()) {
                    (Self::CollectionInference, Ok(actual)) => InferenceError::SchemaResolution {
                        error: Box::new(crate::schema::TypeError::TypeMismatch {
                            types: crate::schema::MismatchTypeNames::for_type_exprs(sink, actual),
                        }),
                    },
                    (Self::Assignment, _) | (Self::CollectionInference, Err(_)) => {
                        assignment_error(expression, sink)
                    }
                };
                BodySourceError::Assignment(error)
            }
        }
    }
    fn enter<'a>(
        &mut self,
        data: &'a JudgedExprData,
        _sink: &TypeExpr,
        _context: AdmissionContext,
        _declaration: Option<&CompiledAttributeType>,
        _config: &super::super::super::ProviderContext,
    ) -> Result<StaticSourceData<'a>, Self::Error> {
        // The ordinary pass already owns each conversion. Extra element
        // evidence grants no new authority over its operand or destination.
        Ok(if data.converted.is_some() {
            StaticSourceData::WalkOwned
        } else {
            StaticSourceData::Borrowed(data)
        })
    }
    fn child(
        &self,
        destination: Option<ResourceDestination<'d>>,
        child: StaticChild<'_>,
    ) -> Result<Option<ResourceDestination<'d>>, Self::Error> {
        let destination =
            destination.ok_or_else(|| MissingEvidence::new("body source child destination"))?;
        destination.child(child).map(Some).map_err(Into::into)
    }
    fn value_check(&self) -> ExpressionAdmission {
        ExpressionAdmission::ValueCheck
    }
    fn probe(&self) -> Self {
        *self
    }
    fn commit(&mut self, _probe: Self) {}
    fn failed_union(
        &mut self,
        probes: Vec<(Self, Self::Error)>,
        fallback: InferenceError,
    ) -> Self::Error {
        for (_, error) in probes {
            match error {
                BodySourceError::Assignment(_) => return BodySourceError::Assignment(fallback),
                BodySourceError::Existing => {}
            }
        }
        BodySourceError::Existing
    }
}

pub(super) fn admit_resource_sources(
    candidates: ResourceSourceCandidates,
    sink: &TypeExpr,
    destination: EffectiveType<'_>,
    config: &super::super::super::ProviderContext,
    findings: &mut conversion::flow::PlacementFindings,
    bare: bool,
) -> ResourceSourceCheck {
    let admission = match &candidates {
        ResourceSourceCandidates::Ordinary(source)
        | ResourceSourceCandidates::WithUpstreamElements {
            ordinary: source, ..
        } => admit_judged_resource_source::<CanonicalFields>(
            source,
            sink,
            destination.clone(),
            config,
            findings,
            bare,
        ),
        ResourceSourceCandidates::ForBody { ordinary, .. } => {
            admit_judged_resource_source::<BodyFields>(
                ordinary,
                sink,
                destination.clone(),
                config,
                findings,
                bare,
            )
        }
    };
    let (source, slot) = match candidates {
        ResourceSourceCandidates::Ordinary(source) => (source, None),
        ResourceSourceCandidates::WithUpstreamElements { ordinary, slot } => (ordinary, Some(slot)),
        ResourceSourceCandidates::ForBody { ordinary, slot } => (ordinary, slot),
    };
    let destination = Some(ResourceDestination(destination));
    // Keep every ordinary failure and its owner. Additional element evidence
    // may only reject a slot that the ordinary source check admitted.
    let admitted = match &admission {
        ResourceSourceAdmission::Ordinary(result) | ResourceSourceAdmission::WalkOwned(result) => {
            result.is_ok()
        }
        ResourceSourceAdmission::JudgedStatically(result) => result.is_ok(),
    };
    if admitted && let Some(slot) = slot {
        match admit_source_data(
            &slot.data,
            sink,
            AdmissionContext::Resource,
            config,
            &mut BodySourceMode::Assignment,
            destination,
        ) {
            Err(BodySourceError::Assignment(error)) => {
                return ResourceSourceCheck::UpstreamBody(UpstreamBodyMismatch {
                    source: slot,
                    error,
                });
            }
            Ok(_) | Err(BodySourceError::Existing) => {}
        }
    }
    ResourceSourceCheck::Existing { source, admission }
}

fn admit_judged_resource_source<F: SourceFields>(
    expression: &JudgedExpr,
    sink: &TypeExpr,
    destination: EffectiveType<'_>,
    config: &super::super::super::ProviderContext,
    findings: &mut conversion::flow::PlacementFindings,
    bare: bool,
) -> ResourceSourceAdmission {
    if let Some(proof) = expression.no_conversion() {
        return ResourceSourceAdmission::Ordinary(admit_source_data(
            &expression.data,
            sink,
            AdmissionContext::Resource,
            config,
            &mut OrdinarySourceMode(proof, F::default(), SourceAdmissionOwner::AuthoredSink),
            Some(ResourceDestination(destination)),
        ));
    }
    // Conversion ownership stays canonical. Body matching requires the
    // NoConversion proof consumed by the ordinary branch above.
    let mut mode = JudgeSourceMode {
        defs: destination.defs(),
        records: Vec::new(),
    };
    let result = admit_source_data(
        &expression.data,
        sink,
        if bare {
            AdmissionContext::Assignment
        } else {
            AdmissionContext::Resource
        },
        config,
        &mut mode,
        Some(ResourceDestination(destination)),
    );
    let mut checked_source = false;
    for (source, verdict) in mode.records {
        checked_source |= !verdict.source_is_walk_owned() || verdict.outcome().is_err();
        findings.append_static(source.record(verdict));
    }
    if checked_source {
        ResourceSourceAdmission::JudgedStatically(result)
    } else {
        ResourceSourceAdmission::WalkOwned(match result {
            Ok(admission) => Ok(admission),
            Err(JudgeSourceError::Ordinary(error)) => Err(error),
            Err(JudgeSourceError::ReferenceOwned(error)) => {
                Err(InferenceError::InferredUpstreamKind { error })
            }
            Err(JudgeSourceError::Conversion) => {
                Err(MissingEvidence::new("static conversion verdict evidence").into())
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error;

    #[test]
    fn r16_static_sink_resolution_keeps_the_typed_error_source() {
        let expression = JudgedExpr::build(
            declared(
                Ok(TypeExpr::DottedUnresolved(
                    crate::parser::ResourceTypePath::new("absent", "Type"),
                )),
                true,
            )
            .data,
            conversion::flow::JudgementEdges::Leaf,
        );
        let mut config = crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty());
        config.custom_types =
            crate::parser::ProviderCustomTypes::loaded(Default::default(), Box::new(|_, _| Ok(())));
        let error = admit_ordinary_with_context(
            expression.ordinary().unwrap(),
            &TypeExpr::String,
            AdmissionContext::Assignment,
            &config,
        )
        .unwrap_err();
        let InferenceError::TypeResolution { error: cause } = &error else {
            panic!("expected typed type-resolution cause: {error:?}");
        };
        assert!(
            matches!(cause, crate::static_type::StaticTypeResolutionError::UnknownCustomType { name } if name == "absent.Type")
        );
        assert_eq!(error.to_string(), cause.to_string());
        // Transparent adapters keep the typed payload and forward its source
        // chain; they add no context or duplicate terminal cause layer.
        assert!(error.source().is_none());
    }

    #[test]
    fn r16_static_child_resolution_keeps_the_typed_error_source() {
        let defs = Default::default();
        let mode = JudgeSourceMode {
            defs: &defs,
            records: Vec::new(),
        };
        let declaration = crate::schema::CompiledAttributeType::ref_("absent");
        let destination = ResourceDestination(EffectiveType::for_value_walk(&declaration, &defs));
        let Err(error) = mode.child(Some(destination), StaticChild::List) else {
            panic!("missing schema definition must reject the child");
        };
        match error {
            JudgeSourceError::Ordinary(error) => {
                let InferenceError::SchemaResolution { error: cause } = &error else {
                    panic!("expected typed schema-resolution cause: {error:?}");
                };
                assert_eq!(error.to_string(), cause.to_string());
                assert!(error.source().is_none());
            }
            JudgeSourceError::Conversion => {
                panic!("ordinary schema lookup must not be conversion finding")
            }
            JudgeSourceError::ReferenceOwned(_) => {
                panic!("ordinary schema lookup must not own an upstream reference")
            }
        }
    }
}
