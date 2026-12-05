//! Only the registry's scalar return declaration supplies fresh builtin evidence.
use super::{Builtin, BuiltinResultTyping};
use crate::{parser::TypeExpr, static_type::SchemaTypeProjection};

pub(crate) struct Source(TypeExpr);
impl Source {
    pub(crate) fn into_type(self) -> TypeExpr {
        self.0
    }
}

pub(crate) fn project(builtin: Builtin) -> Option<SchemaTypeProjection> {
    let ty = match builtin.result_typing() {
        BuiltinResultTyping::String
        | BuiltinResultTyping::SecretString
        | BuiltinResultTyping::ConstructedString => TypeExpr::String,
        BuiltinResultTyping::Int => TypeExpr::Int,
        BuiltinResultTyping::Argument(_)
        | BuiltinResultTyping::List
        | BuiltinResultTyping::StringList
        | BuiltinResultTyping::ConstructedStringList
        | BuiltinResultTyping::Map
        | BuiltinResultTyping::Any => return None,
    };
    Some(SchemaTypeProjection::builtin_result(Source(ty)))
}
