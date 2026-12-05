//! Built-in functions for the Carina DSL
//!
//! Provides a registry of built-in functions that can be called from DSL expressions.
//! Ordinary dispatch accepts and returns admitted public values.
//!
//! ```compile_fail,E0308
//! use carina_core::{builtins::evaluate_builtin_to_value,parser::ProviderContext,resource::Value};
//! fn bypass(raw:Value,config:&ProviderContext){let _=evaluate_builtin_to_value("upper",&[raw],config);}
//! ```
//! ```compile_fail,E0308
//! use carina_core::{builtins::builtin_length,resource::Value};
//! fn bypass(raw:Value){let _=builtin_length(&raw);}
//! ```
//! ```compile_fail,E0308
//! use carina_core::{builtins::builtin_keys,resource::Value};
//! fn bypass(raw:Value){let _=builtin_keys(&raw);}
//! ```
//! ```compile_fail,E0308
//! use carina_core::{builtins::evaluate_builtin_to_value,parser::ProviderContext,resource::knowledge::Classification};
//! fn bypass(raw:Classification,config:&ProviderContext){let _=evaluate_builtin_to_value("upper",&[raw],config);}
//! ```
//! ```compile_fail,E0308
//! use carina_core::{builtins::evaluate_builtin_to_value,parser::ProviderContext,resource::knowledge::ShapeKnown};
//! fn bypass(raw:ShapeKnown,config:&ProviderContext){let _=evaluate_builtin_to_value("upper",&[raw],config);}
//! ```

mod cidr_subnet;
mod concat;
pub mod decrypt;
mod env;
mod flatten;
mod join;
mod keys_values;
mod length;
mod lookup;
mod map;
mod min_max;
mod replace;
mod secret;
mod split;
mod trim;
mod upper_lower;

pub use concat::builtin_concat;
pub use flatten::builtin_flatten;
pub use keys_values::{builtin_keys, builtin_values};
pub use length::builtin_length;
pub use lookup::builtin_lookup;
pub use map::builtin_map;

pub(crate) mod exact_result;

use crate::eval_value::EvalValue;
use crate::parser::ParseErrorLeaf;
use crate::parser::ProviderContext;
use crate::resolver::ResolutionError;
use crate::resource::{BindingAddress, ConcreteValue, DeferredValue, NoPlaceholder, Value};

/// Authored builtin syntax. Secret is an intrinsic value constructor and
/// cannot inhabit the ordinary deferred-call identity (`BuiltinFunction`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Builtin {
    Secret,
    Decrypt,
    Function(BuiltinFunction),
}

impl Builtin {
    pub(crate) fn call<P: crate::resource::ValueKind, B: BindingAddress>(
        self,
        args: Vec<crate::resource::FunctionArgument<P, B>>,
        source_line: crate::resource::DiagnosticSourceLine,
        rejected_positions: impl FnOnce() -> crate::validation::secret_uses::SecretUseReport,
    ) -> Result<Value<P, B>, crate::parser::ParseError> {
        let Self::Function(name) = self else {
            return Err(crate::parser::ParseError::Leaf(
                ParseErrorLeaf::ProtectedFile(
                    crate::parser::ProtectedParseFailure::secret_positions(rejected_positions()),
                ),
            ));
        };
        Ok(Value::Deferred(DeferredValue::FunctionCall {
            name,
            args,
            source_line,
        }))
    }

    pub(crate) fn protect_parse_error(
        self,
        error: crate::parser::ParseError,
        line: usize,
    ) -> crate::parser::ParseError {
        match self {
            Self::Secret | Self::Decrypt => error.inside_secret_at(line),
            Self::Function(_) => error,
        }
    }
}

fn admit_builtin_argument<B: BindingAddress>(
    argument: EvalValue<B>,
) -> Result<crate::resource::PublicValue<NoPlaceholder, B>, ResolutionError> {
    let public = argument.into_public_value().map_err(|error| match error {
        crate::eval_value::EvalValueError::Secret(error) => ResolutionError::from(error),
        other => ResolutionError::from(other.to_string()),
    })?;
    let expanded = public
        .into_value()
        .into_expanded()
        .map_err(|error| ResolutionError::from(error.to_string()))?;
    crate::resource::PublicValue::admit(expanded).map_err(Into::into)
}

fn admit_builtin_result<B: BindingAddress>(
    value: Value<NoPlaceholder, B>,
) -> Result<EvalValue<B>, ResolutionError> {
    let public = crate::resource::PublicValue::admit(value)?;
    Ok(EvalValue::from_expanded_value(public.into_value()))
}

/// Classify public arguments and re-admit the builtin result before installing it.
fn evaluate_public_arguments<B: BindingAddress>(
    args: Vec<crate::resource::PublicValue<NoPlaceholder, B>>,
    handler: impl FnOnce(
        &[crate::resource::knowledge::KnownValue<'_, NoPlaceholder, B>],
    ) -> Result<Value<NoPlaceholder, B>, ResolutionError>,
) -> Result<EvalValue<B>, ResolutionError> {
    (|| {
        let arguments = args
            .iter()
            .map(|value| {
                value
                    .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
                    .map(|proof| proof.into_classification())
                    .map_err(ResolutionError::from)?
                    .into_known()
                    .map_err(|_| {
                        ResolutionError::from("value requires resolution before scalar evaluation")
                    })
            })
            .collect::<Result<Vec<_>, ResolutionError>>()?;
        handler(&arguments)
    })()
    .and_then(admit_builtin_result)
}

/// Builtins whose evaluation consumes classified collection shape.
#[derive(Clone, Copy)]
#[allow(non_camel_case_types)]
enum ShapeBuiltin {
    length,
    keys,
    values,
    concat,
    lookup,
    map,
    flatten,
}
impl ShapeBuiltin {
    fn function(self) -> BuiltinFunction {
        match self {
            Self::length => BuiltinFunction::length,
            Self::keys => BuiltinFunction::keys,
            Self::values => BuiltinFunction::values,
            Self::concat => BuiltinFunction::concat,
            Self::lookup => BuiltinFunction::lookup,
            Self::map => BuiltinFunction::map,
            Self::flatten => BuiltinFunction::flatten,
        }
    }
}

fn evaluate_shape_arguments<B: BindingAddress>(
    name: ShapeBuiltin,
    args: Vec<crate::resource::PublicValue<NoPlaceholder, B>>,
    source_line: crate::resource::DiagnosticSourceLine,
) -> Result<EvalValue<B>, ResolutionError> {
    (|| {
        use crate::resource::knowledge::KnowledgeContext;
        let arity = name.function().arity();
        if args.len() != arity {
            return Err(ResolutionError::from(match name {
                ShapeBuiltin::lookup => format!(
                    "lookup() expects 3 arguments (map, key, default), got {}",
                    args.len()
                ),
                ShapeBuiltin::concat => format!(
                    "concat() expects 2 arguments (items, base_list), got {}",
                    args.len()
                ),
                ShapeBuiltin::map => format!("map() requires 2 arguments, got {}", args.len()),
                _ => format!(
                    "{}() expects {} argument{}, got {}",
                    name.function(),
                    arity,
                    if arity == 1 { "" } else { "s" },
                    args.len()
                ),
            }));
        }
        let knowledge = args
            .iter()
            .map(|value| {
                value
                    .knowledge(&KnowledgeContext::validation())
                    .map(|proof| proof.into_classification())
                    .map_err(ResolutionError::from)
            })
            .collect::<Result<Vec<_>, _>>()?;
        dispatch_shape_knowledge(name, &knowledge, source_line)
    })()
    .and_then(admit_builtin_result)
}

fn dispatch_shape_knowledge<B: BindingAddress>(
    name: ShapeBuiltin,
    knowledge: &[crate::resource::knowledge::Classification<'_, NoPlaceholder, B>],
    source_line: crate::resource::DiagnosticSourceLine,
) -> Result<Value<NoPlaceholder, B>, ResolutionError> {
    use crate::resource::knowledge::{Classification, KnownValue, PlanIterable};
    fn collection<'a, B: BindingAddress>(
        value: &Classification<'a, NoPlaceholder, B>,
        message: &str,
    ) -> Result<PlanIterable<'a, NoPlaceholder, B>, ResolutionError> {
        match value {
            Classification::Known(value) => {
                PlanIterable::from_known(value.clone()).ok_or_else(|| {
                    ResolutionError::from(format!(
                        "{message}{}",
                        value_type_name(&value.to_value())
                    ))
                })
            }
            Classification::ShapeKnown(value) => {
                PlanIterable::from_shape(value.clone()).map_err(ResolutionError::from)
            }
            Classification::Failed(value) => Err(value.error().into()),
            Classification::Pending(_) => {
                Err(format!("{message}{}", value_type_name(&value.to_value())).into())
            }
        }
    }
    fn known<'a, B: BindingAddress>(
        value: &Classification<'a, NoPlaceholder, B>,
        message: &str,
    ) -> Result<KnownValue<'a, NoPlaceholder, B>, ResolutionError> {
        match value {
            Classification::Known(value) => Ok(value.clone()),
            Classification::Failed(value) => Err(value.error().into()),
            Classification::ShapeKnown(_) | Classification::Pending(_) => {
                Err(format!("{message}{}", value_type_name(&value.to_value())).into())
            }
        }
    }
    match name {
        ShapeBuiltin::length => length::builtin_length(&knowledge[0]),
        ShapeBuiltin::keys => keys_values::builtin_keys(&collection(
            &knowledge[0],
            "keys() argument must be a Map, got ",
        )?)
        .map_err(ResolutionError::from),
        ShapeBuiltin::values => keys_values::builtin_values(&collection(
            &knowledge[0],
            "values() argument must be a Map, got ",
        )?)
        .map_err(ResolutionError::from),
        ShapeBuiltin::concat => concat::builtin_concat(
            &collection(
                &knowledge[0],
                "concat() first argument must be a list, got ",
            )?,
            &collection(
                &knowledge[1],
                "concat() second argument must be a list, got ",
            )?,
        )
        .map_err(ResolutionError::from),
        ShapeBuiltin::lookup => lookup::builtin_lookup(
            &collection(&knowledge[0], "lookup() first argument must be a map, got ")?,
            &known(
                &knowledge[1],
                "lookup() second argument must be a string, got ",
            )?,
            &knowledge[2],
        )
        .map_err(ResolutionError::from),
        ShapeBuiltin::map => map::builtin_map(
            &known(
                &knowledge[0],
                "map() first argument must be a field accessor, got ",
            )?,
            &collection(
                &knowledge[1],
                "map() second argument must be a list or map, got ",
            )?,
        ),
        ShapeBuiltin::flatten => flatten::builtin_flatten(
            &collection(&knowledge[0], "flatten() argument must be a List, got ")?,
            source_line,
        ),
    }
}

/// A builtin's result type and the evidence it supplies at an authored sink.
/// Every registry entry must choose a declaration. Judgement, projected type
/// inference, and completion consume it exhaustively.
///
/// Constructed strings use mixed interpolation's admission and value checks:
/// a named string sink checks the result's value, once it is known. Ordinary
/// strings retain their declared-assignment obligation at named sinks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuiltinResultTyping {
    /// Preserves the authored type and construction kind of this argument.
    Argument(usize),
    /// Returns an existing string, without construction evidence.
    String,
    /// Returns a secret external string, without construction evidence.
    SecretString,
    /// Constructs a string, with the same evidence as mixed interpolation.
    ConstructedString,
    /// Returns a `Value::Concrete(ConcreteValue::Int)`.
    Int,
    /// Returns a `Value::Concrete(ConcreteValue::List)` of some element type.
    List,
    /// Returns a list whose elements are statically known to be strings.
    StringList,
    /// Returns a list whose elements each carry string-construction evidence.
    ConstructedStringList,
    /// Returns a `Value::Concrete(ConcreteValue::Map)`.
    Map,
    /// Return shape depends on the arguments (e.g. `lookup`, `min`, `max`,
    /// `map`). Matches any base type the attribute accepts, but still fails
    /// to match `Custom` / `Enum` attributes — the caller has no
    /// evidence the returned value satisfies those semantic constraints.
    Any,
}

/// Metadata for a built-in function, used by the LSP for completion, hover, and validation.
pub struct BuiltinFunctionInfo {
    pub name: &'static str,
    pub signature: &'static str,
    pub description: &'static str,
    /// The sole result-typing declaration — see `BuiltinResultTyping`.
    pub result_typing: BuiltinResultTyping,
}

/// Register built-in functions in a single place.
///
/// Generates both `evaluate_builtin_with_config()` (dispatch) and `builtin_functions()` (metadata)
/// from one definition, ensuring they never get out of sync.
macro_rules! register_builtins {
    (@known length, $handler:expr, $args:expr, $config:expr) => { dispatch_shape_knowledge(ShapeBuiltin::length,&$args.iter().cloned().map(crate::resource::knowledge::Classification::Known).collect::<Vec<_>>(),crate::resource::DiagnosticSourceLine::synthetic()) };
    (@known keys, $handler:expr, $args:expr, $config:expr) => { dispatch_shape_knowledge(ShapeBuiltin::keys,&$args.iter().cloned().map(crate::resource::knowledge::Classification::Known).collect::<Vec<_>>(),crate::resource::DiagnosticSourceLine::synthetic()) };
    (@known values, $handler:expr, $args:expr, $config:expr) => { dispatch_shape_knowledge(ShapeBuiltin::values,&$args.iter().cloned().map(crate::resource::knowledge::Classification::Known).collect::<Vec<_>>(),crate::resource::DiagnosticSourceLine::synthetic()) };
    (@known concat, $handler:expr, $args:expr, $config:expr) => { dispatch_shape_knowledge(ShapeBuiltin::concat,&$args.iter().cloned().map(crate::resource::knowledge::Classification::Known).collect::<Vec<_>>(),crate::resource::DiagnosticSourceLine::synthetic()) };
    (@known lookup, $handler:expr, $args:expr, $config:expr) => { dispatch_shape_knowledge(ShapeBuiltin::lookup,&$args.iter().cloned().map(crate::resource::knowledge::Classification::Known).collect::<Vec<_>>(),crate::resource::DiagnosticSourceLine::synthetic()) };
    (@known map, $handler:expr, $args:expr, $config:expr) => { dispatch_shape_knowledge(ShapeBuiltin::map,&$args.iter().cloned().map(crate::resource::knowledge::Classification::Known).collect::<Vec<_>>(),crate::resource::DiagnosticSourceLine::synthetic()) };
    (@known flatten, $handler:expr, $args:expr, $config:expr) => { dispatch_shape_knowledge(ShapeBuiltin::flatten,&$args.iter().cloned().map(crate::resource::knowledge::Classification::Known).collect::<Vec<_>>(),crate::resource::DiagnosticSourceLine::synthetic()) };
    (@known env, $handler:expr, $args:expr, $config:expr) => { $handler($args,&$config.environment).map_err(ResolutionError::from) };
    (@known $name:ident, $handler:expr, $args:expr, $config:expr) => { $handler($args).map_err(ResolutionError::from) };
    (@evaluate length, $handler:expr, $lowered:expr, $config:expr, $line:expr) => { evaluate_shape_arguments(ShapeBuiltin::length, $lowered, $line) };
    (@evaluate keys, $handler:expr, $lowered:expr, $config:expr, $line:expr) => { evaluate_shape_arguments(ShapeBuiltin::keys, $lowered, $line) };
    (@evaluate values, $handler:expr, $lowered:expr, $config:expr, $line:expr) => { evaluate_shape_arguments(ShapeBuiltin::values, $lowered, $line) };
    (@evaluate concat, $handler:expr, $lowered:expr, $config:expr, $line:expr) => { evaluate_shape_arguments(ShapeBuiltin::concat, $lowered, $line) };
    (@evaluate lookup, $handler:expr, $lowered:expr, $config:expr, $line:expr) => { evaluate_shape_arguments(ShapeBuiltin::lookup, $lowered, $line) };
    (@evaluate map, $handler:expr, $lowered:expr, $config:expr, $line:expr) => { evaluate_shape_arguments(ShapeBuiltin::map, $lowered, $line) };
    (@evaluate flatten, $handler:expr, $lowered:expr, $config:expr, $line:expr) => { evaluate_shape_arguments(ShapeBuiltin::flatten, $lowered, $line) };
    (@evaluate env, $handler:expr, $lowered:expr, $config:expr, $line:expr) => {
        evaluate_public_arguments($lowered, |args| $handler(args, &$config.environment).map_err(ResolutionError::from))
    };
    (@evaluate $name:ident, $handler:expr, $lowered:expr, $config:expr, $line:expr) => {
        evaluate_public_arguments($lowered, |args| $handler(args).map_err(ResolutionError::from))
    };
    (@collect [$($info:tt)*] [$($functions:tt)*]) => {
        register_builtins!(@generate [$($info)*] [$($functions)*]);
    };
    (@collect [$($info:tt)*] [$($functions:tt)*]
        intrinsic $name:ident($variant:ident, arity: $arity:expr) {
            signature: $sig:expr, description: $desc:expr, result_typing: $ret:expr,
        }, $($rest:tt)*
    ) => {
        register_builtins!(@collect [ $($info)* $name { kind: (Builtin::$variant), arity: $arity, signature: $sig, description: $desc, result_typing: $ret, } ] [$($functions)*] $($rest)*);
    };
    (@collect [$($info:tt)*] [$($functions:tt)*]
        $name:ident($handler:expr, arity: $arity:expr) {
            signature: $sig:expr, description: $desc:expr, result_typing: $ret:expr,
        }, $($rest:tt)*
    ) => {
        register_builtins!(@collect [ $($info)* $name { kind: (Builtin::Function(BuiltinFunction::$name)), arity: $arity, signature: $sig, description: $desc, result_typing: $ret, } ] [$($functions)* $name($handler, arity: $arity),] $($rest)*);
    };
    (@generate [$( $info_name:ident { kind: ($($kind:tt)*), arity: $info_arity:expr, signature: $sig:expr, description: $desc:expr, result_typing: $ret:expr, } )*]
        [$( $name:ident($handler:expr, arity: $arity:expr), )*]
    ) => {
        impl Builtin {
            pub fn from_name(name: &str) -> Option<Self> {
                match name { $( stringify!($info_name) => Some($($kind)*), )* _ => None }
            }

            pub const fn arity(self) -> usize {
                match self { $( $($kind)* => $info_arity, )* }
            }

            pub const fn result_typing(self) -> BuiltinResultTyping {
                match self { $( $($kind)* => $ret, )* }
            }
        }
        /// Stable, typed identity for a registered built-in function.
        ///
        /// Deferred built-in calls store this value rather than a free-form
        /// string, so a user-function or unknown name cannot enter the
        /// built-in-only runtime path. Intrinsic constructors such as
        /// `secret(...)` have their own value nodes and cannot be named here.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        #[allow(non_camel_case_types)]
        pub enum BuiltinFunction {
            $( $name, )*
        }

        impl BuiltinFunction {
            pub fn from_name(name: &str) -> Option<Self> {
                match name {
                    $( stringify!($name) => Some(Self::$name), )*
                    _ => None,
                }
            }

            pub const fn as_str(self) -> &'static str {
                match self {
                    $( Self::$name => stringify!($name), )*
                }
            }

            pub const fn arity(self) -> usize {
                match self {
                    $( Self::$name => $arity, )*
                }
            }
        }

        impl std::fmt::Display for BuiltinFunction {
            fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str(self.as_str())
            }
        }

        impl std::ops::Deref for BuiltinFunction {
            type Target = str;

            fn deref(&self) -> &Self::Target {
                self.as_str()
            }
        }

        impl AsRef<str> for BuiltinFunction {
            fn as_ref(&self) -> &str {
                self.as_str()
            }
        }

        impl PartialEq<str> for BuiltinFunction {
            fn eq(&self, other: &str) -> bool {
                self.as_str() == other
            }
        }

        impl PartialEq<&str> for BuiltinFunction {
            fn eq(&self, other: &&str) -> bool {
                self.as_str() == *other
            }
        }

        /// Return metadata for all built-in functions.
        pub fn builtin_functions() -> &'static [BuiltinFunctionInfo] {
            static FUNCTIONS: &[BuiltinFunctionInfo] = &[
                $(
                    BuiltinFunctionInfo {
                        name: stringify!($info_name),
                        signature: $sig,
                        description: $desc,
                        result_typing: $ret,
                    },
                )*
            ];
            FUNCTIONS
        }

        /// Return the expected arity (number of arguments) for a built-in function.
        ///
        /// Returns `None` if the function is unknown.
        pub fn builtin_arity(name: &str) -> Option<usize> {
            match name {
                $( stringify!($info_name) => Some($info_arity), )*
                _ => None,
            }
        }

        /// Evaluate a built-in function using the caller's runtime inputs.
        ///
        /// If fewer arguments than the arity are provided, returns an
        /// `EvalValue::Closure` capturing the partial arguments.
        /// Returns `Err` if the function is unknown, the arguments are
        /// invalid, or one of the supplied arguments is itself a closure.
        pub(crate) fn evaluate_builtin_with_config<B: BindingAddress>(
            name: &str,
            args: &[EvalValue<B>],
            config: &ProviderContext,
            source_line: crate::resource::DiagnosticSourceLine,
        ) -> Result<EvalValue<B>, ResolutionError> {
            let builtin = Builtin::from_name(name).ok_or_else(|| format!("Unknown built-in function: {name}"))?;
            let Builtin::Function(function) = builtin else {
                return Err("secret-position: intrinsic requires a judged attribute position".into());
            };
            let arity = function.arity();
            if !args.is_empty() && args.len() < arity {
                return Ok(EvalValue::closure(name, args.to_vec(), arity - args.len()));
            }
            let lowered = args.iter().cloned().map(admit_builtin_argument)
                .collect::<Result<Vec<_>, _>>()
                .map_err(|error| error.with_context(format!("{name}: ")))?;
            match function {
                $( BuiltinFunction::$name => register_builtins!(@evaluate $name, $handler, lowered, config, source_line), )*
            }
        }

        /// Evaluate an ordinary builtin across public argument/result boundaries.
        pub fn evaluate_builtin_to_value<B: BindingAddress>(
            name: &str,
            args: &[crate::resource::PublicValue<NoPlaceholder, B>],
            config: &ProviderContext,
        ) -> Result<crate::resource::PublicValue<NoPlaceholder, B>, ResolutionError> {
            let eval_args = args.iter().map(|value| EvalValue::from_expanded_value(value.as_value().clone())).collect::<Vec<_>>();
            let result = evaluate_builtin_with_config(name, &eval_args, config, crate::resource::DiagnosticSourceLine::synthetic())?;
            crate::resource::PublicValue::admit(result.into_expanded_value().map_err(ResolutionError::from)?).map_err(Into::into)
        }

    };
    ($($entry:tt)*) => { register_builtins!(@collect [] [] $($entry)*); };
}

register_builtins! {
    cidr_subnet(cidr_subnet::builtin_cidr_subnet, arity: 3) {
        signature: "cidr_subnet(prefix: String, newbits: Int, netnum: Int) -> String",
        description: "Calculates a subnet CIDR block within a given IP network address prefix.",
        result_typing: BuiltinResultTyping::ConstructedString,
    },
    concat(concat::builtin_concat, arity: 2) {
        signature: "concat(items: list, base_list: list) -> list",
        description: "Appends items to a list. Data-last: base_list |> concat(items).",
        result_typing: BuiltinResultTyping::List,
    },
    intrinsic decrypt(Decrypt, arity: 1) {
        signature: "decrypt(ciphertext: String, key?: String) -> Secret",
        description: "Decrypts ciphertext using the configured provider's encryption service (e.g., AWS KMS) and marks the result as secret. Key is optional when embedded in ciphertext.",
        result_typing: BuiltinResultTyping::SecretString,
    },
    env(env::builtin_env, arity: 1) {
        signature: "env(name: String) -> String",
        description: "Reads an environment variable as an ordinary string that can appear in diagnostics and plan output. Use `secret(env('NAME'))` to keep a variable hidden. Errors if the variable is not set.",
        result_typing: BuiltinResultTyping::String,
    },
    flatten(flatten::builtin_flatten, arity: 1) {
        signature: "flatten(list: list) -> list",
        description: "Flattens nested lists by one level.",
        result_typing: BuiltinResultTyping::List,
    },
    join(join::builtin_join, arity: 2) {
        signature: "join(separator: String, list: list) -> String",
        description: "Joins list elements into a string using the separator.",
        result_typing: BuiltinResultTyping::ConstructedString,
    },
    keys(keys_values::builtin_keys, arity: 1) {
        signature: "keys(map: map) -> list",
        description: "Returns the keys of a map as a sorted list.",
        result_typing: BuiltinResultTyping::StringList,
    },
    length(length::builtin_length, arity: 1) {
        signature: "length(value: list | map | String) -> Int",
        description: "Returns the number of elements in a list or map, or characters in a string.",
        result_typing: BuiltinResultTyping::Int,
    },
    lookup(lookup::builtin_lookup, arity: 3) {
        signature: "lookup(map: map, key: String, default: Any) -> Any",
        description: "Looks up a key in a map, returning the default value if the key is not found.",
        result_typing: BuiltinResultTyping::Any,
    },
    lower(upper_lower::builtin_lower, arity: 1) {
        signature: "lower(string: String) -> String",
        description: "Converts a string to lowercase.",
        result_typing: BuiltinResultTyping::ConstructedString,
    },
    map(map::builtin_map, arity: 2) {
        signature: "map(accessor: String, collection: list | map) -> list | map",
        description: "Extracts a field from each element. Use a dot-prefixed accessor (e.g., \".field_name\"). Pipe form: collection |> map(\".field\").",
        result_typing: BuiltinResultTyping::Any,
    },
    max(min_max::builtin_max, arity: 2) {
        signature: "max(a: Number, b: Number) -> Number",
        description: "Returns the maximum of two numbers.",
        result_typing: BuiltinResultTyping::Any,
    },
    min(min_max::builtin_min, arity: 2) {
        signature: "min(a: Number, b: Number) -> Number",
        description: "Returns the minimum of two numbers.",
        result_typing: BuiltinResultTyping::Any,
    },
    replace(replace::builtin_replace, arity: 3) {
        signature: "replace(search: String, replacement: String, string: String) -> String",
        description: "Replaces all occurrences of a search string. Data-last: String |> replace(search, replacement).",
        result_typing: BuiltinResultTyping::ConstructedString,
    },
    intrinsic secret(Secret, arity: 1) {
        signature: "secret(value: Any) -> Secret",
        description: "Marks a value as secret. The value is sent to the provider but stored only as an Argon2id hash in state.",
        result_typing: BuiltinResultTyping::Argument(0),
    },
    split(split::builtin_split, arity: 2) {
        signature: "split(separator: String, string: String) -> list",
        description: "Splits a string into a list using the separator.",
        result_typing: BuiltinResultTyping::ConstructedStringList,
    },
    trim(trim::builtin_trim, arity: 1) {
        signature: "trim(string: String) -> String",
        description: "Removes leading and trailing whitespace from a string.",
        result_typing: BuiltinResultTyping::ConstructedString,
    },
    upper(upper_lower::builtin_upper, arity: 1) {
        signature: "upper(string: String) -> String",
        description: "Converts a string to uppercase.",
        result_typing: BuiltinResultTyping::ConstructedString,
    },
    values(keys_values::builtin_values, arity: 1) {
        signature: "values(map: map) -> list",
        description: "Returns the values of a map as a list, sorted by key.",
        result_typing: BuiltinResultTyping::List,
    },
}

/// Apply additional arguments to a Closure using parser configuration.
///
/// Merges `new_args` into the closure's captured args. If enough arguments
/// are now present, evaluates the underlying built-in function (routing
/// `decrypt` and `env` through the config-aware path). Otherwise returns a new
/// `EvalValue::Closure` with updated captured args and remaining arity.
pub(crate) fn apply_closure_with_config<B: BindingAddress>(
    name: &str,
    captured_args: &[EvalValue<B>],
    remaining_arity: usize,
    new_args: &[EvalValue<B>],
    config: &ProviderContext,
) -> Result<EvalValue<B>, ResolutionError> {
    // Handle composed closures: pipe the argument through each function in sequence
    if name == "__compose__" {
        if new_args.len() != 1 {
            return Err(format!(
                "composed function expects exactly 1 argument, got {}",
                new_args.len(),
            )
            .into());
        }
        let mut result = new_args[0].clone();
        for func in captured_args {
            if let EvalValue::Closure {
                name: fn_name,
                captured_args: fn_captured,
                remaining_arity: fn_remaining,
            } = func
            {
                result = apply_closure_with_config(
                    fn_name,
                    fn_captured,
                    *fn_remaining,
                    &[result],
                    config,
                )?;
            } else {
                return Err("composed function chain contains a non-function value".into());
            }
        }
        return Ok(result);
    }

    if new_args.len() > remaining_arity {
        return Err(format!(
            "{}() closure expects {} more argument{}, got {}",
            name,
            remaining_arity,
            if remaining_arity == 1 { "" } else { "s" },
            new_args.len(),
        )
        .into());
    }
    let mut all_args = captured_args.to_vec();
    all_args.extend_from_slice(new_args);
    let new_remaining = remaining_arity - new_args.len();
    if new_remaining == 0 {
        evaluate_builtin_with_config(
            name,
            &all_args,
            config,
            crate::resource::DiagnosticSourceLine::synthetic(),
        )
    } else {
        Ok(EvalValue::closure(name, all_args, new_remaining))
    }
}

/// Check if a function name is a known built-in function.
pub fn is_known_builtin(name: &str) -> bool {
    Builtin::from_name(name).is_some()
}

/// Test-only helper: dispatch a built-in by lifting `&[Value]` to
/// `&[EvalValue]` and returning the raw `EvalValue` result. Used by the
/// per-builtin test modules so existing assertions like
/// `result.is_closure()` keep working without forcing each test to
/// allocate `EvalValue` arguments by hand.
#[cfg(test)]
pub(crate) fn evaluate_builtin_for_tests<B: BindingAddress>(
    name: &str,
    args: &[Value<NoPlaceholder, B>],
) -> Result<EvalValue<B>, String> {
    let eval_args: Vec<EvalValue<B>> = args
        .iter()
        .cloned()
        .map(EvalValue::from_expanded_value)
        .collect();
    evaluate_builtin_with_config(
        name,
        &eval_args,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        crate::resource::DiagnosticSourceLine::synthetic(),
    )
    .map_err(|error| error.to_string())
}

/// Supply an explicit empty test context for pure-builtin assertions.
#[cfg(test)]
pub(crate) fn evaluate_builtin_to_value_for_tests<B: BindingAddress>(
    name: &str,
    args: &[Value<NoPlaceholder, B>],
) -> Result<Value<NoPlaceholder, B>, String> {
    let arguments = args
        .iter()
        .cloned()
        .map(EvalValue::from_expanded_value)
        .collect::<Vec<_>>();
    evaluate_builtin_with_config(
        name,
        &arguments,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        crate::resource::DiagnosticSourceLine::synthetic(),
    )
    .map_err(|error| error.to_string())?
    .into_expanded_value()
}

/// `evaluate_builtin_with_config`'s `Value`-friendly counterpart for
/// tests. Lifts arguments to `EvalValue`, dispatches, and lowers the
/// result back to `Value` — failing on closure leaks the same way
/// production code does.
#[cfg(test)]
pub(crate) fn evaluate_builtin_with_config_to_value<B: BindingAddress>(
    name: &str,
    args: &[Value<NoPlaceholder, B>],
    config: &ProviderContext,
) -> Result<Value<NoPlaceholder, B>, String> {
    let arguments = args
        .iter()
        .cloned()
        .map(EvalValue::from_expanded_value)
        .collect::<Vec<_>>();
    evaluate_builtin_with_config(
        name,
        &arguments,
        config,
        crate::resource::DiagnosticSourceLine::synthetic(),
    )
    .map_err(|error| error.to_string())?
    .into_expanded_value()
}

/// Return a human-readable type name for a Value
pub(crate) fn value_type_name<B: BindingAddress>(value: &Value<NoPlaceholder, B>) -> &'static str {
    match value {
        Value::Concrete(ConcreteValue::String(_)) => "String",
        Value::Concrete(ConcreteValue::EnumIdentifier(_)) => "EnumIdentifier",
        Value::Concrete(ConcreteValue::CanonicalEnum(_)) => "CanonicalEnum",
        Value::Concrete(ConcreteValue::Int(_)) => "Int",
        Value::Concrete(ConcreteValue::Float(_)) => "Float",
        Value::Concrete(ConcreteValue::Bool(_)) => "Bool",
        Value::Concrete(ConcreteValue::Duration(_)) => "Duration",
        Value::Concrete(ConcreteValue::List(_)) => "List",
        Value::Concrete(ConcreteValue::StringList(_)) => "StringList",
        Value::Concrete(ConcreteValue::Map(_)) => "Map",
        Value::Deferred(DeferredValue::ModuleIf(_)) => "ModuleIf",
        Value::Deferred(DeferredValue::ResourceRef { .. }) => "ResourceRef",
        Value::Deferred(DeferredValue::BindingRef { .. }) => "BindingRef",
        Value::Deferred(DeferredValue::Coalesce { .. }) => "Coalesce",
        Value::Deferred(DeferredValue::IntegerArithmetic(_)) => "Int",
        Value::Deferred(DeferredValue::Interpolation(_)) => "Interpolation",
        Value::Deferred(
            DeferredValue::FunctionCall { .. } | DeferredValue::ResolvedFunctionCall { .. },
        ) => "FunctionCall",
        Value::Deferred(DeferredValue::Unavailable { .. }) => "Unavailable",
        Value::Deferred(DeferredValue::Access(_)) => "Access",
        Value::Deferred(DeferredValue::Secret(_)) => "Secret",

        Value::Deferred(DeferredValue::Unknown(_)) => "Unknown",
        Value::Deferred(DeferredValue::Placeholder(never)) => match *never {},
        crate::resource::Value::Reference(never) | crate::resource::Value::Conversion(never) => {
            match *never {}
        }
    }
}

#[cfg(test)]
mod tests {

    use super::*;

    #[test]
    fn test_registry_and_dispatch_are_in_sync() {
        // Every function listed in builtin_functions() must be accepted by
        // evaluate_builtin_with_config() (i.e. not return "Unknown built-in function").
        let args: Vec<EvalValue> = Vec::new();
        for func in builtin_functions() {
            let result = evaluate_builtin_with_config(
                func.name,
                &args,
                &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
                crate::resource::DiagnosticSourceLine::synthetic(),
            );
            // The call may fail due to wrong arguments, but it must NOT fail
            // with "Unknown built-in function".
            if let Err(ref msg) = result {
                assert!(
                    !msg.to_string().contains("Unknown built-in function"),
                    "builtin_functions() lists '{}' but evaluate_builtin_with_config() does not handle it",
                    func.name,
                );
            }
        }
    }

    #[test]
    fn test_all_builtin_modules_are_registered() {
        let builtins_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/builtins");

        // Count .rs files in builtins/ directory (excluding mod.rs)
        let file_count = std::fs::read_dir(&builtins_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                let name = e.file_name().to_string_lossy().to_string();
                name.ends_with(".rs") && name != "mod.rs"
            })
            .count();

        // Count `mod` declarations in mod.rs
        let mod_rs = std::fs::read_to_string(builtins_dir.join("mod.rs")).unwrap();
        let mod_count = mod_rs
            .lines()
            .filter(|line| {
                let trimmed = line.trim();
                (trimmed.starts_with("mod ") || trimmed.starts_with("pub mod "))
                    && trimmed.ends_with(';')
            })
            .count();

        assert_eq!(
            file_count, mod_count,
            "Number of .rs files in builtins/ ({file_count}) does not match \
             the number of `mod` declarations in mod.rs ({mod_count}). \
             Did you forget to add a `mod` declaration for a new builtin file?"
        );
    }

    #[test]
    fn test_unknown_function_is_rejected() {
        let args: Vec<EvalValue> = Vec::new();
        let result = evaluate_builtin_with_config(
            "nonexistent_function",
            &args,
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
            crate::resource::DiagnosticSourceLine::synthetic(),
        );
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("Unknown built-in function: nonexistent_function")
        );
    }
}
