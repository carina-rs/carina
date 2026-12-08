//! Resolve declared binding values before checking destination constraints.

use std::borrow::Cow;

use super::{
    BindingResolutionError, LiftedType, RefSink, lift_type_expr, resolve_type_expr, typecheck,
};
use crate::parser::{
    DeclaredScalarError, ProviderContext, TypeExpr, canonicalize_declared_scalar_value,
    resolve_type_expr_from_schemas, schema_enum_declaration,
};
use crate::resource::{BindingAddress, ConcreteValue, EnumValueResolver, ParserPlaceholder, Value};
use crate::schema::{Compiled, SchemaRegistry, TypeIdentity, TypeInSchema};

/// A declared value resolved for a particular sink. Only a matching enum sink
/// receives a canonical scalar; every other sink retains the authored value.
pub(super) struct ResolvedDeclaredSource<'a, B: BindingAddress> {
    ty: LiftedType,
    value: Cow<'a, Value<ParserPlaceholder, B>>,
    sink: RefSink<'a>,
}

impl<'a, B: BindingAddress> ResolvedDeclaredSource<'a, B> {
    pub(super) fn resolve(
        declared_type: &TypeExpr,
        value: &'a Value<ParserPlaceholder, B>,
        sink: RefSink<'a>,
        provider_context: typecheck::TypecheckProviderContext<'_>,
        schemas: &SchemaRegistry,
    ) -> Result<Option<Self>, BindingResolutionError> {
        let config = provider_context.as_provider_context();
        let resolved = resolve_type_expr(declared_type, config)
            .and_then(|resolved| resolve_type_expr_from_schemas(&resolved, schemas, config))
            .map_err(BindingResolutionError::TypeResolution)?;
        let Some(ty) = lift_type_expr(&resolved) else {
            return Ok(None);
        };
        let mut resolved_value = Cow::Borrowed(value);
        if let TypeExpr::SchemaType { owned } = &resolved
            && matches!(
                value,
                Value::Concrete(ConcreteValue::EnumIdentifier(_) | ConcreteValue::CanonicalEnum(_))
            )
            && enum_sink_identity(sink, config, schemas)?
                .is_some_and(|identity| identity.same_type(owned.identity()))
            && let Some(scalar) =
                canonicalize_declared_scalar_value(owned, value, config).map_err(|error| {
                    match error {
                        DeclaredScalarError::Declaration(error) => {
                            BindingResolutionError::CustomType(error)
                        }
                        DeclaredScalarError::Value(error) => BindingResolutionError::Type(*error),
                    }
                })?
        {
            resolved_value = Cow::Owned(scalar);
        }
        Ok(Some(Self {
            ty,
            value: resolved_value,
            sink,
        }))
    }

    pub(super) fn ty(&self) -> TypeInSchema<'_, Compiled> {
        TypeInSchema::schemaless(&self.ty)
    }

    pub(super) fn value(&self) -> &Value<ParserPlaceholder, B> {
        &self.value
    }

    pub(super) fn sink(&self) -> RefSink<'a> {
        self.sink
    }
}

fn enum_sink_identity(
    sink: RefSink<'_>,
    config: &ProviderContext,
    schemas: &SchemaRegistry,
) -> Result<Option<TypeIdentity>, BindingResolutionError> {
    match sink {
        // Resource enum sinks are checked earlier by binding_value_constraints.
        RefSink::EffectiveType { .. } => Ok(None),
        RefSink::TypeExpr(type_expr) => {
            let resolved = resolve_type_expr(type_expr, config)
                .and_then(|resolved| resolve_type_expr_from_schemas(&resolved, schemas, config))
                .map_err(BindingResolutionError::TypeResolution)?;
            match resolved {
                TypeExpr::SchemaType { owned } => schema_enum_declaration(&owned, config)
                    .map(|declaration| {
                        declaration.and_then(|declaration| {
                            EnumValueResolver::new(&declaration).enum_identity()
                        })
                    })
                    .map_err(|error| BindingResolutionError::CustomType(Box::new(error))),
                TypeExpr::Simple(name) => {
                    Ok(EnumValueResolver::new(name.declaration()).enum_identity())
                }
                _ => Ok(None),
            }
        }
        RefSink::Interpolation => Ok(None),
    }
}
