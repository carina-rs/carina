//! Schema-leaf evidence is minted only while converting a compiled attribute.
use super::*;

pub(crate) struct Source(TypeExpr);
impl Source {
    pub(crate) fn into_type(self) -> TypeExpr {
        self.0
    }
}
fn exact(ty: TypeExpr) -> SchemaTypeProjection {
    SchemaTypeProjection::schema_leaf(Source(ty))
}

/// Keep main's TypeExpr projection for upstream checks and completion. It is
/// Consumer evidence is exact only for a single scalar with no discarded
/// assignability constraints. Containers and unresolved shapes stay unchecked;
/// every arm submits scalar candidates or explicitly retains a lossy projection.
pub(super) fn project(attr_type: &AttributeType, schema_owner: &str) -> SchemaTypeProjection {
    use crate::schema::RefinementBinding;
    let identified = || TypeExpr::SchemaType {
        owned: crate::parser::ResolvedSchemaType::from_schema_declaration(schema_owner, attr_type)
            .expect("identified scalar declaration"),
    };
    match attr_type.kind() {
        AttrTypeKind::UnloadedSchemaType(unloaded) => {
            SchemaTypeProjection::lossy(TypeExpr::UnloadedSchemaType(unloaded.clone()))
        }
        AttrTypeKind::Reference {
            identity: _,
            pattern: _,
            length: _,
        } => exact(identified()),
        AttrTypeKind::String {
            identity_layer,
            member_layer,
        } => {
            let legacy = match &identity_layer.binding {
                RefinementBinding::Annotation(witness) => TypeExpr::SchemaType {
                    owned: witness.clone(),
                },
                RefinementBinding::MetadataOnly(Some(_)) | RefinementBinding::Validator { .. } => {
                    identified()
                }
                RefinementBinding::MetadataOnly(None) => TypeExpr::String,
            };
            let members_dropped = member_layer.pattern.is_some() || member_layer.length.is_some();
            let identity_preserved = match &identity_layer.binding {
                RefinementBinding::MetadataOnly(Some(_)) | RefinementBinding::Validator { .. } => {
                    true
                }
                RefinementBinding::Annotation(_) | RefinementBinding::MetadataOnly(None) => {
                    identity_layer.pattern.is_none()
                        && identity_layer.length.is_none()
                        && identity_layer.to_dsl.is_none()
                }
            };
            if identity_preserved && !members_dropped {
                exact(legacy)
            } else {
                SchemaTypeProjection::lossy(legacy)
            }
        }
        AttrTypeKind::ResourceHandle {
            provider,
            resource_type,
        } => SchemaTypeProjection::lossy(TypeExpr::Ref(crate::parser::ResourceTypePath::new(
            provider.clone(),
            resource_type.clone(),
        ))),
        AttrTypeKind::StringLiteralSet { values } => {
            SchemaTypeProjection::lossy(match values.as_slice() {
                [value] => TypeExpr::StringLiteral(value.clone()),
                values => TypeExpr::Union(
                    values
                        .iter()
                        .cloned()
                        .map(TypeExpr::StringLiteral)
                        .collect(),
                ),
            })
        }
        AttrTypeKind::Int {
            identity_layer,
            member_layer,
        } => {
            let legacy = match &identity_layer.binding {
                RefinementBinding::Annotation(witness) => TypeExpr::SchemaType {
                    owned: witness.clone(),
                },
                RefinementBinding::MetadataOnly(Some(_)) | RefinementBinding::Validator { .. } => {
                    identified()
                }
                RefinementBinding::MetadataOnly(None) => TypeExpr::Int,
            };
            let identity_preserved = match &identity_layer.binding {
                RefinementBinding::MetadataOnly(Some(_)) | RefinementBinding::Validator { .. } => {
                    true
                }
                RefinementBinding::Annotation(_) | RefinementBinding::MetadataOnly(None) => {
                    identity_layer.range.is_none()
                }
            };
            if identity_preserved && member_layer.range.is_none() {
                exact(legacy)
            } else {
                SchemaTypeProjection::lossy(legacy)
            }
        }
        AttrTypeKind::Float { binding, range } => match binding {
            RefinementBinding::Annotation(witness) => {
                let legacy = TypeExpr::SchemaType {
                    owned: witness.clone(),
                };
                if range.is_none() {
                    exact(legacy)
                } else {
                    SchemaTypeProjection::lossy(legacy)
                }
            }
            RefinementBinding::MetadataOnly(Some(_)) | RefinementBinding::Validator { .. } => {
                exact(identified())
            }
            RefinementBinding::MetadataOnly(None) => {
                if range.is_none() {
                    exact(TypeExpr::Float)
                } else {
                    SchemaTypeProjection::lossy(TypeExpr::Float)
                }
            }
        },
        AttrTypeKind::Bool => exact(TypeExpr::Bool),
        AttrTypeKind::Duration => SchemaTypeProjection::lossy(TypeExpr::Duration),
        AttrTypeKind::Enum {
            values,
            validate,
            to_dsl,
            identity: _,
            base: _,
            dsl_aliases: _,
        } => {
            if values.is_none() && (validate.is_some() || to_dsl.is_some()) {
                exact(TypeExpr::SchemaType {
                    owned: crate::parser::ResolvedSchemaType::from_declaration(
                        schema_owner,
                        crate::parser::IdentifiedCustomTypeDeclaration::new(attr_type)
                            .expect("identified enum declaration"),
                    ),
                })
            } else {
                SchemaTypeProjection::lossy(TypeExpr::String)
            }
        }
        AttrTypeKind::List {
            element_type,
            ordered: _,
            constraints: _,
        } => SchemaTypeProjection::lossy(TypeExpr::List(Box::new(
            attribute_type_to_type_expr(element_type, schema_owner).into_legacy_value(),
        ))),
        AttrTypeKind::Map {
            key: _,
            value,
            constraints: _,
        } => SchemaTypeProjection::lossy(TypeExpr::Map(Box::new(
            attribute_type_to_type_expr(value, schema_owner).into_legacy_value(),
        ))),
        AttrTypeKind::Struct {
            name: _,
            fields,
            field_groups: _,
            input_rules: _,
        } => SchemaTypeProjection::lossy(TypeExpr::Struct {
            fields: fields
                .iter()
                .map(|field| {
                    (
                        field.name.clone(),
                        attribute_type_to_type_expr(&field.field_type, schema_owner)
                            .into_legacy_value(),
                    )
                })
                .collect(),
        }),
        AttrTypeKind::Union(_) => SchemaTypeProjection::lossy(TypeExpr::String),
        AttrTypeKind::Ref(_) => SchemaTypeProjection::lossy(TypeExpr::String),
    }
}
