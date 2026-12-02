//! Consumer assignment policy for every upstream-export read.

use crate::parser::TypeExpr;
use crate::resource::{PathSegment, Subscript};
use crate::schema::{AssignmentSink, AttrTypeKind, Compiled, MismatchTypeNames, TypeAssignability};
use crate::static_type::{UpstreamExportRead, UpstreamUncheckedReason, UpstreamValueOrigin};
use crate::upstream_exports::UpstreamExportType;

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct UpstreamAssignmentSource {
    export_type: UpstreamExportType,
    binding: String,
    export: String,
    segments: Vec<UpstreamSelection>,
}

#[derive(Debug, Clone, PartialEq)]
enum UpstreamSelection {
    Access(PathSegment),
    Element,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum UpstreamAssignmentFinding {
    Mismatch {
        source: String,
        types: MismatchTypeNames,
    },
    AnnotationRequired {
        source: String,
        expected: String,
        reason: AnnotationReason,
        advice: Box<UpstreamAssignmentAdvice>,
    },
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AnnotationReason {
    InferredString,
    NonInferableBinding,
    SchemaUnavailable,
    CustomTypeSchemaUnavailable,
    UnnameableInConsumer,
    InferenceNotRun,
    ValueDependent,
    InferenceFailed,
    MissingValue,
    NoProjection,
    ProhibitedSecret,
}
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum UpstreamAssignmentAdvice {
    AnnotateEnumExport {
        export: String,
        identity: crate::schema::TypeIdentity,
        variant: String,
    },
    AnnotateExport {
        export: String,
        annotation: String,
    },
    AnnotateReexport {
        export: String,
        annotation: String,
    },
    ConvertAtUse {
        attribute: String,
        source: String,
        target: String,
    },
}
#[derive(Debug, Clone, Copy)]
#[doc(hidden)]
pub enum UpstreamAssignmentSite<'a> {
    Boundary,
    ResourceAttribute(&'a str),
}

impl std::fmt::Display for UpstreamAssignmentFinding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use crate::provider_text::DiagnosticText;
        match self {
            Self::Mismatch { source, types } => write!(
                f,
                "Type mismatch: {types} (from {})",
                DiagnosticText::new(source)
            ),
            Self::AnnotationRequired {
                source,
                expected,
                reason,
                advice,
            } => {
                let source = DiagnosticText::new(source);
                let expected = DiagnosticText::new(expected);
                match reason {
                    AnnotationReason::InferredString => write!(
                        f,
                        "upstream_state `{source}` has inferred type String, expected {expected}; "
                    )?,
                    AnnotationReason::NonInferableBinding
                    | AnnotationReason::SchemaUnavailable
                    | AnnotationReason::CustomTypeSchemaUnavailable
                    | AnnotationReason::UnnameableInConsumer
                    | AnnotationReason::InferenceNotRun
                    | AnnotationReason::ValueDependent
                    | AnnotationReason::InferenceFailed
                    | AnnotationReason::MissingValue
                    | AnnotationReason::NoProjection
                    | AnnotationReason::ProhibitedSecret => write!(
                        f,
                        "upstream_state `{source}` cannot be checked against {expected}; "
                    )?,
                }
                match advice.as_ref() {
                    UpstreamAssignmentAdvice::AnnotateEnumExport {
                        export,
                        identity,
                        variant,
                    } => write!(
                        f,
                        "annotate the upstream export and use its enum value: `{export}: {identity} = {identity}.{variant}`",
                        export = DiagnosticText::new(export),
                        identity = DiagnosticText::new(identity.to_string()),
                        variant = DiagnosticText::new(variant),
                    ),
                    UpstreamAssignmentAdvice::AnnotateExport { export, annotation } => write!(
                        f,
                        "annotate the upstream export: `{export}: {annotation} = ...`",
                        export = DiagnosticText::new(export),
                        annotation = DiagnosticText::new(annotation),
                    ),
                    UpstreamAssignmentAdvice::AnnotateReexport { export, annotation } => write!(
                        f,
                        "annotate the re-exporting export: `{export}: {annotation} = ...`",
                        export = DiagnosticText::new(export),
                        annotation = DiagnosticText::new(annotation),
                    ),
                    UpstreamAssignmentAdvice::ConvertAtUse {
                        attribute,
                        source,
                        target,
                    } => write!(
                        f,
                        "use an explicit conversion at the use site: `{attribute} = {source} as {target}`",
                        attribute = DiagnosticText::new(attribute),
                        source = DiagnosticText::new(source),
                        target = DiagnosticText::new(target),
                    ),
                }
            }
        }
    }
}
impl std::error::Error for UpstreamAssignmentFinding {}

impl UpstreamAssignmentSource {
    pub(crate) fn new(
        export_type: &UpstreamExportType,
        binding: String,
        export: String,
        segments: Vec<PathSegment>,
    ) -> Self {
        Self {
            export_type: export_type.clone(),
            binding,
            export,
            segments: segments
                .into_iter()
                .map(UpstreamSelection::Access)
                .collect(),
        }
    }
    pub(crate) fn extend(&mut self, segments: &[PathSegment]) {
        self.segments
            .extend(segments.iter().cloned().map(UpstreamSelection::Access));
    }
    fn path(&self) -> String {
        let mut path = format!("{}.{}", self.binding, self.export);
        for segment in &self.segments {
            match segment {
                UpstreamSelection::Access(segment) => segment.append_to_dot_string(&mut path),
                UpstreamSelection::Element => {}
            }
        }
        path
    }
    pub(crate) fn iterable_element(&self) -> Self {
        let mut element = self.clone();
        element.segments.push(UpstreamSelection::Element);
        element
    }
    fn effective_segments(&self, root: &TypeExpr) -> Option<Vec<PathSegment>> {
        let mut ty = root.clone();
        let mut segments = Vec::new();
        for selection in &self.segments {
            let segment = match selection {
                UpstreamSelection::Access(segment) => segment.clone(),
                UpstreamSelection::Element => match ty {
                    TypeExpr::List(_) => PathSegment::Subscript {
                        index: Subscript::Int { index: 0 },
                    },
                    TypeExpr::Map(_) => PathSegment::Subscript {
                        index: Subscript::Str {
                            key: "__element__".into(),
                        },
                    },
                    TypeExpr::String
                    | TypeExpr::Bool
                    | TypeExpr::Int
                    | TypeExpr::Float
                    | TypeExpr::Duration
                    | TypeExpr::Simple(_)
                    | TypeExpr::UnloadedSchemaType(_)
                    | TypeExpr::SchemaType { .. }
                    | TypeExpr::Ref(_)
                    | TypeExpr::DottedUnresolved(_)
                    | TypeExpr::Struct { .. }
                    | TypeExpr::StringLiteral(_)
                    | TypeExpr::Union(_) => return None,
                },
            };
            ty = super::narrow_type_expr(&ty, std::slice::from_ref(&segment), None)?;
            segments.push(segment);
        }
        Some(segments)
    }
    pub(crate) fn display_type(&self) -> String {
        match self.export_type.read_type() {
            UpstreamExportRead::Declared { ty } | UpstreamExportRead::Inferred { ty, .. } => self
                .effective_segments(ty.type_expr())
                .and_then(|segments| super::narrow_type_expr(ty.type_expr(), &segments, None))
                .map_or_else(|| "unavailable upstream type".into(), |ty| ty.to_string()),
            UpstreamExportRead::ValueDependent { .. } | UpstreamExportRead::Unchecked { .. } => {
                "unavailable upstream type".into()
            }
        }
    }
    pub(crate) fn check(
        &self,
        sink: AssignmentSink<'_, Compiled>,
        site: UpstreamAssignmentSite<'_>,
    ) -> Result<(), UpstreamAssignmentFinding> {
        let source = self.path();
        let expected = sink.resolved_type_name();
        let annotation = || annotation_spelling(*sink);
        let finding = |reason, advice| UpstreamAssignmentFinding::AnnotationRequired {
            source: source.clone(),
            expected: expected.clone(),
            reason,
            advice: Box::new(advice),
        };
        let annotate = |reason, annotation| {
            finding(
                reason,
                UpstreamAssignmentAdvice::AnnotateExport {
                    export: self.export.clone(),
                    annotation,
                },
            )
        };
        let convert = |reason| match (site, named_scalar(sink)) {
            (UpstreamAssignmentSite::ResourceAttribute(attribute), Some(target)) => Some(finding(
                reason,
                UpstreamAssignmentAdvice::ConvertAtUse {
                    attribute: attribute.to_string(),
                    source: source.clone(),
                    target,
                },
            )),
            (UpstreamAssignmentSite::Boundary, Some(_))
            | (UpstreamAssignmentSite::ResourceAttribute(_), None)
            | (UpstreamAssignmentSite::Boundary, None) => None,
        };
        match self.export_type.read_type() {
            UpstreamExportRead::Declared { ty } => self.known_assignment(ty.type_expr(), sink),
            UpstreamExportRead::Inferred { ty, origin } => {
                let Some(segments) = self.effective_segments(ty.type_expr()) else {
                    return Ok(());
                };
                let Some(selected) = super::narrow_type_expr(ty.type_expr(), &segments, None)
                else {
                    return Ok(());
                };
                if matches!(selected, TypeExpr::String) && named_scalar(sink).is_some() {
                    let advice = match origin.selected(&segments) {
                        UpstreamValueOrigin::ConstructedString(value) => {
                            match enum_value(*sink, value) {
                                Some((identity, variant)) => Some(finding(
                                    AnnotationReason::InferredString,
                                    UpstreamAssignmentAdvice::AnnotateEnumExport {
                                        export: self.export.clone(),
                                        identity,
                                        variant,
                                    },
                                )),
                                None if enum_sink(*sink) => None,
                                None => annotation().map(|leaf| {
                                    annotate(
                                        AnnotationReason::InferredString,
                                        container_annotation(ty.type_expr(), &segments, leaf),
                                    )
                                }),
                            }
                        }
                        UpstreamValueOrigin::Constructed if enum_sink(*sink) => None,
                        UpstreamValueOrigin::Constructed => annotation().map(|leaf| {
                            annotate(
                                AnnotationReason::InferredString,
                                container_annotation(ty.type_expr(), &segments, leaf),
                            )
                        }),
                        UpstreamValueOrigin::ForwardedAttribute => {
                            convert(AnnotationReason::InferredString)
                        }
                        UpstreamValueOrigin::List(_)
                        | UpstreamValueOrigin::Map(_)
                        | UpstreamValueOrigin::Unavailable => None,
                    };
                    return advice.map_or_else(|| self.known_assignment(ty.type_expr(), sink), Err);
                }
                self.known_assignment(ty.type_expr(), sink)
            }
            UpstreamExportRead::ValueDependent { reason: _ } => {
                self.unchecked_assignment(sink, site, AnnotationReason::ValueDependent)
            }
            UpstreamExportRead::Unchecked { reason } => {
                let reason = match reason {
                    UpstreamUncheckedReason::NonInferableBinding { .. } => {
                        AnnotationReason::NonInferableBinding
                    }
                    UpstreamUncheckedReason::SchemaUnavailable { .. } => {
                        AnnotationReason::SchemaUnavailable
                    }
                    UpstreamUncheckedReason::CustomTypeSchemaUnavailable { .. } => {
                        AnnotationReason::CustomTypeSchemaUnavailable
                    }
                    UpstreamUncheckedReason::UnnameableInConsumer { .. } => {
                        AnnotationReason::UnnameableInConsumer
                    }
                    UpstreamUncheckedReason::InferenceNotRun => AnnotationReason::InferenceNotRun,
                    UpstreamUncheckedReason::InferenceFailed(_) => {
                        AnnotationReason::InferenceFailed
                    }
                    UpstreamUncheckedReason::MissingValue => AnnotationReason::MissingValue,
                    UpstreamUncheckedReason::NoProjection => AnnotationReason::NoProjection,
                    UpstreamUncheckedReason::ProhibitedSecret => AnnotationReason::ProhibitedSecret,
                };
                self.unchecked_assignment(sink, site, reason)
            }
        }
    }
    fn unchecked_assignment(
        &self,
        sink: AssignmentSink<'_, Compiled>,
        site: UpstreamAssignmentSite<'_>,
        reason: AnnotationReason,
    ) -> Result<(), UpstreamAssignmentFinding> {
        if sink.writable_type_name().as_deref() == Some("String") {
            return Ok(());
        }
        let source = self.path();
        let conversion = match reason {
            AnnotationReason::NonInferableBinding
            | AnnotationReason::SchemaUnavailable
            | AnnotationReason::CustomTypeSchemaUnavailable
            | AnnotationReason::UnnameableInConsumer => match (site, named_scalar(sink)) {
                (UpstreamAssignmentSite::ResourceAttribute(attribute), Some(target)) => {
                    Some(UpstreamAssignmentAdvice::ConvertAtUse {
                        attribute: attribute.to_string(),
                        source: source.clone(),
                        target,
                    })
                }
                (UpstreamAssignmentSite::Boundary, Some(_))
                | (UpstreamAssignmentSite::ResourceAttribute(_), None)
                | (UpstreamAssignmentSite::Boundary, None) => None,
            },
            AnnotationReason::InferredString
            | AnnotationReason::InferenceNotRun
            | AnnotationReason::ValueDependent
            | AnnotationReason::InferenceFailed
            | AnnotationReason::MissingValue
            | AnnotationReason::NoProjection
            | AnnotationReason::ProhibitedSecret => None,
        };
        let advice = conversion.unwrap_or_else(|| {
            let mut annotation = core_annotation_type(*sink, 64);
            for selection in self.segments.iter().rev() {
                annotation = match selection {
                    UpstreamSelection::Element
                    | UpstreamSelection::Access(PathSegment::Subscript {
                        index: Subscript::Int { .. },
                    }) => TypeExpr::List(Box::new(annotation)),
                    UpstreamSelection::Access(PathSegment::Subscript {
                        index: Subscript::Str { .. },
                    }) => TypeExpr::Map(Box::new(annotation)),
                    UpstreamSelection::Access(PathSegment::Field { name }) => TypeExpr::Struct {
                        fields: vec![(name.clone(), annotation)],
                    },
                };
            }
            let export = self.export.clone();
            let annotation = annotation.to_string();
            match reason {
                AnnotationReason::NonInferableBinding => {
                    UpstreamAssignmentAdvice::AnnotateReexport { export, annotation }
                }
                AnnotationReason::InferredString
                | AnnotationReason::SchemaUnavailable
                | AnnotationReason::CustomTypeSchemaUnavailable
                | AnnotationReason::UnnameableInConsumer
                | AnnotationReason::InferenceNotRun
                | AnnotationReason::ValueDependent
                | AnnotationReason::InferenceFailed
                | AnnotationReason::MissingValue
                | AnnotationReason::NoProjection
                | AnnotationReason::ProhibitedSecret => {
                    UpstreamAssignmentAdvice::AnnotateExport { export, annotation }
                }
            }
        });
        Err(UpstreamAssignmentFinding::AnnotationRequired {
            source,
            expected: sink.resolved_type_name(),
            reason,
            advice: Box::new(advice),
        })
    }
    fn known_assignment(
        &self,
        root: &TypeExpr,
        sink: AssignmentSink<'_, Compiled>,
    ) -> Result<(), UpstreamAssignmentFinding> {
        let Some(segments) = self.effective_segments(root) else {
            return Ok(());
        };
        let Some(selected) = super::narrow_type_expr(root, &segments, None) else {
            return Ok(());
        };
        let Some(source) = super::lift_type_expr(&selected) else {
            return Ok(());
        };
        match crate::schema::TypeInSchema::schemaless(&source).assignment_to(sink) {
            TypeAssignability::Mismatch => Err(UpstreamAssignmentFinding::Mismatch {
                source: self.path(),
                types: MismatchTypeNames::for_types(
                    *sink,
                    crate::schema::TypeInSchema::schemaless(&source),
                ),
            }),
            TypeAssignability::Assignable | TypeAssignability::Unchecked(_) => Ok(()),
        }
    }
}

fn core_annotation_type(ty: crate::schema::TypeInSchema<'_, Compiled>, depth: usize) -> TypeExpr {
    let Some(depth) = depth.checked_sub(1) else {
        return TypeExpr::String;
    };
    let Ok(resolved) = ty.resolve() else {
        return TypeExpr::String;
    };
    match resolved.as_attr().kind() {
        AttrTypeKind::String { .. }
        | AttrTypeKind::Reference { .. }
        | AttrTypeKind::Enum { .. }
        | AttrTypeKind::StringLiteralSet { .. } => TypeExpr::String,
        AttrTypeKind::Int { .. } => TypeExpr::Int,
        AttrTypeKind::Float { .. } => TypeExpr::Float,
        AttrTypeKind::Bool => TypeExpr::Bool,
        AttrTypeKind::Duration => TypeExpr::Duration,
        AttrTypeKind::List { element_type, .. } => TypeExpr::List(Box::new(core_annotation_type(
            element_type.in_schema(ty.definitions()),
            depth,
        ))),
        AttrTypeKind::Map { value, .. } => TypeExpr::Map(Box::new(core_annotation_type(
            value.in_schema(ty.definitions()),
            depth,
        ))),
        AttrTypeKind::Struct { fields, .. } => TypeExpr::Struct {
            fields: fields
                .iter()
                .map(|field| {
                    (
                        field.name.clone(),
                        core_annotation_type(field.field_type.in_schema(ty.definitions()), depth),
                    )
                })
                .collect(),
        },
        AttrTypeKind::Union(_members) => {
            let mut core = Vec::new();
            let members =
                crate::schema::union_members_with_defs(resolved.as_attr(), ty.definitions())
                    .expect("resolved union has members");
            for member in members.iter() {
                let member = member.map_or(TypeExpr::String, |member| {
                    core_annotation_type(member.as_attr().in_schema(ty.definitions()), depth)
                });
                if !core.contains(&member) {
                    core.push(member);
                }
            }
            if core.len() == 1 {
                core.pop().expect("one core union member")
            } else {
                TypeExpr::Union(core)
            }
        }
        AttrTypeKind::UnloadedSchemaType(_)
        | AttrTypeKind::ResourceHandle { .. }
        | AttrTypeKind::Ref(_) => TypeExpr::String,
    }
}

fn named_scalar(sink: AssignmentSink<'_, Compiled>) -> Option<String> {
    let resolved = sink.resolve().ok()?;
    let attr = resolved.as_attr();
    let target = match attr.kind() {
        AttrTypeKind::String { identity_layer, .. } => {
            identity_layer.parts().identity.map(ToString::to_string)
        }
        AttrTypeKind::Reference { identity, .. } | AttrTypeKind::Enum { identity, .. } => {
            Some(identity.to_string())
        }
        AttrTypeKind::Int { identity_layer, .. } => {
            identity_layer.parts().identity.map(ToString::to_string)
        }
        AttrTypeKind::Float { binding, .. } => binding.identity().map(ToString::to_string),
        AttrTypeKind::UnloadedSchemaType(_)
        | AttrTypeKind::ResourceHandle { .. }
        | AttrTypeKind::StringLiteralSet { .. }
        | AttrTypeKind::Bool
        | AttrTypeKind::Duration
        | AttrTypeKind::List { .. }
        | AttrTypeKind::Map { .. }
        | AttrTypeKind::Struct { .. }
        | AttrTypeKind::Union(_)
        | AttrTypeKind::Ref(_) => None,
    }?;
    crate::parser::retained::conversion::diagnostic::resolve_target_from_catalog(
        &crate::parser::retained::conversion::diagnostic::ConversionTypePath::new(target.clone()),
        sink.custom_type_catalog(),
    )
    .ok()?;
    Some(target)
}
fn annotation_spelling(ty: crate::schema::TypeInSchema<'_, Compiled>) -> Option<String> {
    if let Some(spelling) = ty.writable_type_name() {
        return Some(spelling);
    }
    let resolved = ty.resolve().ok()?;
    match resolved.as_attr().kind() {
        AttrTypeKind::Struct { fields, .. } => Some(format!(
            "struct {{ {} }}",
            fields
                .iter()
                .map(|field| Some(format!(
                    "{}: {}",
                    field.name,
                    annotation_spelling(field.field_type.in_schema(ty.definitions()))?
                )))
                .collect::<Option<Vec<_>>>()?
                .join(", ")
        )),
        AttrTypeKind::UnloadedSchemaType(_)
        | AttrTypeKind::Reference { .. }
        | AttrTypeKind::String { .. }
        | AttrTypeKind::ResourceHandle { .. }
        | AttrTypeKind::StringLiteralSet { .. }
        | AttrTypeKind::Int { .. }
        | AttrTypeKind::Float { .. }
        | AttrTypeKind::Bool
        | AttrTypeKind::Duration
        | AttrTypeKind::Enum { .. }
        | AttrTypeKind::List { .. }
        | AttrTypeKind::Map { .. }
        | AttrTypeKind::Union(_)
        | AttrTypeKind::Ref(_) => None,
    }
}
fn container_annotation(root: &TypeExpr, segments: &[PathSegment], leaf: String) -> String {
    let Some((segment, rest)) = segments.split_first() else {
        return leaf;
    };
    match (root, segment) {
        (
            TypeExpr::List(inner),
            PathSegment::Subscript {
                index: Subscript::Int { .. },
            },
        ) => format!("list({})", container_annotation(inner, rest, leaf)),
        (
            TypeExpr::Map(inner),
            PathSegment::Field { .. }
            | PathSegment::Subscript {
                index: Subscript::Str { .. },
            },
        ) => format!("map({})", container_annotation(inner, rest, leaf)),
        (TypeExpr::Struct { fields }, PathSegment::Field { name }) => format!(
            "struct {{ {} }}",
            fields
                .iter()
                .map(|(field, ty)| format!(
                    "{field}: {}",
                    if field == name {
                        container_annotation(ty, rest, leaf.clone())
                    } else {
                        ty.to_string()
                    }
                ))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        (
            TypeExpr::String
            | TypeExpr::Bool
            | TypeExpr::Int
            | TypeExpr::Float
            | TypeExpr::Duration
            | TypeExpr::Simple(_)
            | TypeExpr::UnloadedSchemaType(_)
            | TypeExpr::SchemaType { .. }
            | TypeExpr::Ref(_)
            | TypeExpr::DottedUnresolved(_)
            | TypeExpr::StringLiteral(_)
            | TypeExpr::Union(_),
            PathSegment::Field { .. } | PathSegment::Subscript { .. },
        )
        | (
            TypeExpr::List(_),
            PathSegment::Field { .. }
            | PathSegment::Subscript {
                index: Subscript::Str { .. },
            },
        )
        | (
            TypeExpr::Map(_),
            PathSegment::Subscript {
                index: Subscript::Int { .. },
            },
        )
        | (TypeExpr::Struct { .. }, PathSegment::Subscript { .. }) => leaf,
    }
}

fn enum_value(
    ty: crate::schema::TypeInSchema<'_, Compiled>,
    value: &str,
) -> Option<(crate::schema::TypeIdentity, String)> {
    let resolved = ty.resolve().ok()?;
    let (identity, values, _aliases, _validate, spelling) = resolved.as_attr().enum_parts()?;
    if !values?.iter().any(|candidate| candidate == value) {
        return None;
    }
    let variant = spelling.dsl_for(value).into_owned();
    let mut chars = variant.chars();
    if !chars
        .next()
        .is_some_and(|ch| ch.is_ascii_alphabetic() || ch == '_')
        || !chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
    {
        return None;
    }
    Some((identity.clone(), variant))
}

fn enum_sink(ty: crate::schema::TypeInSchema<'_, Compiled>) -> bool {
    ty.resolve()
        .is_ok_and(|resolved| resolved.as_attr().enum_parts().is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issue_4377_every_unavailable_reason_rejects_every_non_string_sink() {
        use crate::static_type::{
            ConsumerExportStaticType, ConsumerInferredUncheckedReason, InferenceError,
            NotInferableReason, StaticType, StaticTypeResolutionError, UnnameableInConsumer,
        };
        let unavailable = UnnameableInConsumer::new(
            TypeExpr::DottedUnresolved(crate::parser::ResourceTypePath::new("other", "Id")),
            StaticTypeResolutionError::UnknownCustomType {
                name: "other.Id".into(),
            },
        );
        let mut exports = vec![
            UpstreamExportType::inference_not_run(),
            UpstreamExportType::from_static(ConsumerExportStaticType::Declared(
                StaticType::Unchecked(unavailable.clone()),
            )),
        ];
        for reason in [
            ConsumerInferredUncheckedReason::NotInferable(
                NotInferableReason::NonInferableBinding {
                    binding: "base".into(),
                },
            ),
            ConsumerInferredUncheckedReason::NotInferable(NotInferableReason::SchemaUnavailable {
                binding: "r".into(),
            }),
            ConsumerInferredUncheckedReason::NotInferable(
                NotInferableReason::CustomTypeSchemaUnavailable {
                    identity: crate::schema::TypeIdentity::bare("Id"),
                },
            ),
            ConsumerInferredUncheckedReason::UnnameableInConsumer(unavailable),
            ConsumerInferredUncheckedReason::NotInferable(NotInferableReason::ValueDependent {
                reason: "value needed".into(),
            }),
            ConsumerInferredUncheckedReason::NotInferable(NotInferableReason::MissingValue),
            ConsumerInferredUncheckedReason::InferenceFailed(InferenceError::UnknownBinding {
                binding: "missing".into(),
            }),
            ConsumerInferredUncheckedReason::NoProjection,
            ConsumerInferredUncheckedReason::ProhibitedSecret,
        ] {
            exports.push(UpstreamExportType::from_static(
                ConsumerExportStaticType::Inferred(StaticType::Unchecked(reason)),
            ));
        }
        let catalog = crate::parser::ProviderCustomTypes::default();
        for export in exports {
            let source = UpstreamAssignmentSource::new(&export, "up".into(), "x".into(), vec![]);
            for ty in [
                TypeExpr::String,
                TypeExpr::Int,
                TypeExpr::Float,
                TypeExpr::Bool,
                TypeExpr::Duration,
                TypeExpr::List(Box::new(TypeExpr::String)),
                TypeExpr::Map(Box::new(TypeExpr::String)),
                TypeExpr::Struct {
                    fields: vec![("a".into(), TypeExpr::String)],
                },
                TypeExpr::StringLiteral("dev".into()),
            ] {
                let lifted = crate::validation::lift_type_expr(&ty).unwrap();
                let result = source.check(
                    lifted.assignment_sink(&catalog),
                    UpstreamAssignmentSite::Boundary,
                );
                if ty == TypeExpr::String {
                    assert!(result.is_ok(), "{export:?}: {result:?}");
                } else {
                    assert!(
                        matches!(
                            result,
                            Err(UpstreamAssignmentFinding::AnnotationRequired { .. })
                        ),
                        "{export:?} into {ty}: {result:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn issue_4377_advice_keeps_provider_control_text_out_of_diagnostics() {
        let name = format!("Code\x1b[2J{}", "x".repeat(20 * 1024));
        let finding = UpstreamAssignmentFinding::AnnotationRequired {
            source: "up.x".into(),
            expected: name.clone(),
            reason: AnnotationReason::InferredString,
            advice: Box::new(UpstreamAssignmentAdvice::AnnotateExport {
                export: "x".into(),
                annotation: name,
            }),
        };
        let text = finding.to_string();
        assert!(!text.contains('\x1b'));
        assert!(text.contains("truncated,"));
    }
}
