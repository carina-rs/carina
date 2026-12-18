---
title: "Schemas"
description: "How a Carina provider declares its resource types: the schema builders, input modes, write-only values, validators and type identities, declared validation, the validated schema witness, and effective modes below provider-populated values."
---

A provider describes every resource type it manages with a schema: the attributes, their types, which ones the configuration sets and which ones the provider fills in, and the rules a value must follow. The host uses the schema to check a configuration before anything reaches the provider, to compute plans, to drive the editor's completion and diagnostics, and to store state.

This page shows how to write schemas with the builder API in `carina-plugin-sdk`. The runnable Rust examples and compile-fail checks are covered by SDK doctests. Ignored signature fragments are illustrative. [Your First Provider](/providers/writing/getting-started/) uses the same builders for its complete example.

The schema types live in `carina_core::schema`. The SDK re-exports `carina_core` as `carina_plugin_sdk::core`, so a provider depends only on `carina-plugin-sdk`.

## Secret-returning functions

Declare read-only functions with `CarinaProvider::functions` and handle admitted
positional arguments in `CarinaProvider::call_function`. The SDK admits the
declarations together with resource and configuration schemas before exporting
metadata. This example uses the same witness constructor:

```rust
use carina_plugin_sdk::core::schema::{
    AttributeType, FunctionDeclaration, FunctionParameter,
    ValidatedConfigSchema, ValidatedProviderSchemaWitness,
};
use std::collections::BTreeMap;

let functions = vec![FunctionDeclaration::new("kms.decrypt", AttributeType::string())
    .parameter(FunctionParameter::required("ciphertext", AttributeType::string()))
    .parameter(FunctionParameter::optional("key_id", AttributeType::string()))];
let witness = ValidatedProviderSchemaWitness::new_with_functions(
    Vec::new(), ValidatedConfigSchema::default(), BTreeMap::new(), Vec::new(), functions,
).unwrap();
assert_eq!(witness.functions()[0].name(), "kms.decrypt");
```

Return the declaration vector from `CarinaProvider::functions`. Native factories
use `ValidatedProviderSchemaWitness::new_with_functions` directly.
Function names contain one or two lower snake_case words separated by a dot.
Names must be unique and cannot equal a resource type in the same provider.
Parameter names must be unique, nonempty lower snake_case words; optional
parameters must be trailing. Provider functions must declare a String return
type. Admission rejects other types with an error naming the function and its
declared type. Compiled declarations are
immutable and are produced only by schema admission; `parts()` exposes a
read-only view for transport.

Protocol 30 requires `functions`, including `"functions": []` for providers with
none. An entry has this JSON shape (only `secret` is accepted as the return kind):

```json
{
  "name": "kms.decrypt",
  "params": [
    {"name": "ciphertext", "type": {"type": "String", "identity_layer": {}, "member_layer": {}}, "optional": false},
    {"name": "key_id", "type": {"type": "String", "identity_layer": {}, "member_layer": {}}, "optional": true}
  ],
  "returns": {"kind": "secret", "type": {"type": "String", "identity_layer": {}, "member_layer": {}}}
}
```

The SDK checks the cached declaration before dispatching the handler. Unknown
names and invalid arguments return `invalid-input`, without echoing argument
values. It registers the returned value as protected material before returning
over WIT, so the host masks it in diagnostics. Only the result is secret:
arguments are written in the configuration and are not masked, so they may
appear in errors. Keep the result, and any plaintext derived from it, out of
errors and diagnostics.
Calls use the initialized instance's configuration and credentials. They must be
read-only and deterministic: saved-plan verification calls again and compares
the existing secret hash. See [provider functions](/reference/dsl/built-in-functions/#provider-functions)
for call syntax and execution timing.

## Secret provider configuration

Provider configuration carries a type and secrecy for each attribute:

```rust
use carina_plugin_sdk::core::schema::{AttributeType, SecretRequirement, ValidatedConfigSchema};

let config = ValidatedConfigSchema::builder()
    .attribute("region", AttributeType::string())
    .secret_attribute("api_token", AttributeType::string(), SecretRequirement::Required)
    .secret_attribute("opt_token", AttributeType::string(), SecretRequirement::Optional)
    .build()
    .expect("valid provider configuration schema");
```

Return this witness from `provider_config_attribute_types`. The existing
`ValidatedConfigSchema::validate(map_of_types)` constructor explicitly declares
all entries Public. Public attributes keep their existing omission behavior.
A Required secret must be supplied or have agreed defaults; an Optional secret may
be omitted. Use `credentials: { api_token: ["ACME_TOKEN", "ACME_TOKEN_FALLBACK"] }`
in `export_provider!` to declare ordered default names. Every declared attribute
must exist in this schema and be Secret. The host checks this before validation
callbacks. Without a section entry, Required omission remains an error.

Users supply secret configuration as a direct `env("NAME")`. Literals,
interpolations, references and other calls are rejected at that attribute's
position. `env` needs one plain string literal argument. `secret()`, including provider function payloads, is prohibited in provider configuration.
Validation and LSP never read the variable. Runtime rejects unset or empty
values, retains protected payloads on the host and registers them for host
masking before callbacks. `initialize` receives an ordinary string on the
provider wire. JSON and saved plans keep Public fields and replace secrets
with `SecretEnv` name/hash markers.

## A first schema

A schema starts with `ResourceSchema::new` and the resource type name, without the provider prefix: a provider named `widget` that declares `widget` gets `widget.widget` in the DSL. Each attribute is added with `.attribute(...)`, and the finished draft goes through `.validate()`:

```rust
use carina_plugin_sdk::core::resource::{ConcreteValue, Value};
use carina_plugin_sdk::core::schema::{
    AttributeSchema, AttributeType, ResourceSchema, ValidatedResourceSchema,
};

fn widget_schema() -> ValidatedResourceSchema {
    ResourceSchema::new("widget")
        .with_description("A widget")
        .attribute(
            AttributeSchema::required("name", AttributeType::string())
                .create_only()
                .identity()
                .with_description("The widget's name. Changing it replaces the widget.")
                .build(),
        )
        .attribute(
            AttributeSchema::optional("size", AttributeType::int())
                .with_default(Value::Concrete(ConcreteValue::Int(1)))
                .build(),
        )
        .attribute(
            AttributeSchema::provider_populated("arn", AttributeType::string())
                .with_description("Assigned by the API when the widget is created.")
                .build(),
        )
        .validate()
        .expect("the widget schema is valid")
}

let schema = widget_schema();
assert_eq!(schema.as_schema().resource_type(), "widget");
assert!(schema.effective_attribute("name").unwrap().is_required());
assert!(schema.effective_attribute("arn").unwrap().is_read_only());
```

The provider returns these from `CarinaProvider::schemas`, whose return type is `Vec<ValidatedResourceSchema>`:

```rust ignore
fn schemas(&self) -> Vec<ValidatedResourceSchema> {
    vec![widget_schema()]
}
```

The provider also returns one provider-wide `ReferenceForms` table. Most
providers return an empty table. A provider uses it when one refined String
identity accepts a short name but an API read may return the corresponding
long reference:

```rust
use carina_plugin_sdk::core::schema::{
    ReferenceForm, ReferenceForms, ReferenceTemplate, TypeIdentity,
};

let identity = TypeIdentity::new(Some("widget"), ["widget"], "Name");
let forms = ReferenceForms::from([(
    identity.clone(),
    ReferenceForm::Template {
        long: ReferenceTemplate::new(
            "arn:{partition}:widget:{region}:{account}:widget/{name}",
        )
        .expect("the reference template is valid"),
    },
)]);

assert!(forms.contains_key(&identity));
```

The `{name}` placeholder must occur exactly once. The other supported
placeholders are `{partition}`, `{region}`, and `{account}`; an unknown
placeholder or stray brace is rejected when `ReferenceTemplate` is built or
deserialized. The table key must be the same `TypeIdentity` used by a refined
String in this provider's resource or config schema. The SDK validates
resources, config, and forms together, so an undeclared, Int, or Enum identity
cannot be emitted by `schemas()` JSON. Providers return the table from the
required `CarinaProvider::reference_forms` method rather than constructing
that JSON themselves.

Reference forms become active only when `initialize` returns an available
scope. Construct one with the validated API:

```rust
use carina_plugin_sdk::types::ReferenceScope;

let scope = ReferenceScope::available("aws", "us-east-1", "123456789012")
    .expect("the reference scope is valid");
assert!(scope.available_values().is_some());
```

`ReferenceScope::available(partition, region, account)` returns
`ReferenceScopeError` for an empty value or any value containing `{` or `}`.
If `initialize` instead returns `ReferenceScope::Unavailable`, all declared
reference forms are inert: the host does not expand short names through them.

`{name}` describes the unqualified form: one bare segment containing no `:` or
`/`. During semantic comparison the host expands only that bare form through
the `long` template. A bare name compares equal to its matching long reference
in the available scope; other qualified or path forms compare exactly as
written.

What the attributes declare:

- `create_only` means the API cannot change the value in place, so a change replaces the resource.
- `identity` marks an immutable scalar or enum value as part of the real-world object's natural key. `.identity()` uses required identity mode: omission makes identity incomplete even when the schema input is optional. An optional create-only builder also offers `.identity_when_present()`: omission contributes a dedicated absent marker, while a written value follows the same rules as required identity. If a resource schema declares any identity paths, an anonymous address hashes only those identity values. Written values are schema-canonicalized; references and composite expressions over references and literals are hashed by their deterministic authored expressions. Generated-name literal prefixes and authored prefix expressions have separate hash kinds, and prefix expressions are also hashed by their deterministic authored spelling. A written unknown, unavailable, placeholder, or secret is incomplete rather than absent and requires the user to write stable identity material or bind the resource with `let`. Other create-only values do not move the address. If the schema declares no identity, Carina falls back to hashing configured top-level create-only values.
- `with_default` gives the value the host assumes when the configuration leaves the attribute out.
- `with_description` shows up in the editor and in the generated docs.

## Input modes

Every attribute and every struct field has one input mode, and the constructor picks it:

| Constructor | Mode | The configuration |
| --- | --- | --- |
| `AttributeSchema::optional` | `InputMode::Optional` | may set the value |
| `AttributeSchema::required` | `InputMode::Required` | must set the value |
| `AttributeSchema::provider_populated` | `InputMode::ProviderPopulated` | cannot set the value; the provider returns it |

The mode is chosen once, when the builder is created, and each constructor returns a different builder type that has only the methods that make sense for its mode. A provider-populated builder has no `create_only`, `identity`, `identity_when_present`, `write_only` or `with_default`, because none of them mean anything for a value the user never writes. A user-input builder exposes `identity` only after `create_only`; this makes the rule that identity cannot change in place a compile-time invariant. Required and optional create-only builders both expose `identity`, but only the optional create-only builder exposes `identity_when_present`. Only the optional builder has `with_default`, `removable` and `non_removable`. Invalid combinations therefore do not compile instead of failing at provider load time:

```rust compile_fail
use carina_plugin_sdk::core::schema::{AttributeSchema, AttributeType};

// A provider-populated attribute cannot be write-only.
let _ = AttributeSchema::provider_populated("token", AttributeType::string()).write_only();
```

```rust compile_fail
use carina_plugin_sdk::core::schema::{AttributeSchema, AttributeType};

// Identity is unavailable until the field is known to be create-only.
let _ = AttributeSchema::required("name", AttributeType::string()).identity();
```

```rust compile_fail
use carina_plugin_sdk::core::schema::{AttributeSchema, AttributeType};

// When-present identity is available only for optional create-only input.
let _ = AttributeSchema::required("name", AttributeType::string())
    .create_only()
    .identity_when_present();
```

Provider-populated attributes can still be marked `deferred_populate` when the API fills them in some time after create returns, such as a certificate's status. A downstream resource that reads such a value must then wait for it with a [wait expression](/reference/dsl/expressions/#wait-expression).

## Attribute types

`AttributeType` has a constructor for each shape:

- Scalars: `string()`, `int()`, `float()`, `bool()`, `duration()`.
- Patterns use `PatternSpec::new(regex, PatternMatch::Full)`. A deliberate substring exception requires `PatternMatch::Substring { reason: PatternReason::new(reason)? }` with a reason containing visible text. The mode determines matching; the source regex is preserved.
- Refined scalars carry extra rules: `refined_string(identity, pattern, length, to_dsl)`, `refined_int(identity, range)` and `refined_float(identity, range)`, plus the `_with_validator` forms described in [Validators and type identities](#validators-and-type-identities).
- Protocol 27 separates reusable identity constraints from declaration-local member constraints. `StringIdentityLayer` and `IntIdentityLayer` define the identity; `AttributeType::string_member(identity_layer, StringMemberConstraints::new(pattern, length))` and `AttributeType::int_member(identity_layer, IntMemberConstraints::new(range))` attach the member once. These constructors preserve the complete identity. String layers each carry one optional pattern and character-length interval. Validation stops at the first failure: identity pattern/bounds, member pattern/bounds, then the semantic validator. `RawShape`, `Shape`, and their layer `parts()` expose both records; callbacks must not duplicate structural constraints.
- Collections: `list(inner)`, `unordered_list(inner)` for lists whose order the API does not keep, `map(value)` and `map_with_key(key, value)`.
- Refined lists: `refined_list(element_type, ordered, length, elements)`, with an explicit `ListElements::AllowDuplicates` or `ListElements::Unique` policy.
- Refined maps: `refined_map(key, value, length)`, where `length` bounds the number of entries.
- Enums: `enum_(identity, values, dsl_aliases, validate, to_dsl)`.
- Structs: `struct_(name, fields)`, with fields built from `StructField`.
- Unions: `union(members)`, for a value that may take one of several shapes.
- References: `ref_(name)` points at a definition registered with `ResourceSchema::with_def`, which is how recursive shapes are written.

Use `ListElements::Unique` when the API requires distinct elements. Ordering,
length, and uniqueness are independent: an ordered list can still require
unique elements, and a minimum length can reject an empty list. For example:

```rust
use carina_plugin_sdk::core::schema::{
    AttributeSchema, AttributeType, ListElements, ResourceSchema, TypeIdentity,
};

let claim_key = AttributeType::enum_(
    TypeIdentity::new(Some("github"), ["actions", "OidcSubject"], "ClaimKey"),
    Some(vec!["repo".into(), "context".into()]),
    Vec::new(),
    None,
    None,
);
let schema = ResourceSchema::new("actions.OidcSubject")
    .attribute(AttributeSchema::required(
        "claim_keys",
        AttributeType::refined_list(
            claim_key,
            true,
            Some((Some(1), None)),
            ListElements::Unique,
        ),
    ).build())
    .validate()
    .expect("the subject schema is valid");
```

The shared schema validator enforces this declaration for authored desired
values and provider configuration in `carina validate`, planning, and LSP
diagnostics. It compares canonical values, so `[repo, repo]` and
`[repo, github.actions.OidcSubject.ClaimKey.repo]` both fail. Enum aliases
resolve to the same API value before comparison. Canonicalization preserves
integer versus float spellings and struct block aliases versus canonical field
keys, so those spellings compare as distinct. Strings, integers, and nested
values also support uniqueness.

Elements containing secrets or unresolved values are excluded from duplicate
comparison; known public elements in the same list are still checked.
Environment values are public and participate in duplicate comparison. A
sensitive scalar can use `secret(env('NAME'))` at a literal map/struct field
inside a resource's list element; that containing element is excluded from
duplicate comparison. A call wrapping the whole list or used as a bare list
element is a validation error. Calls are also forbidden in provider
configuration and ordinary expressions; see the
[security function reference](/reference/dsl/built-in-functions/#secret).
Provider read-back, persisted state values, and
wait-condition right-hand sides are not checked for uniqueness. List length
constraints still apply in all these cases. `list()` and `unordered_list()`
allow duplicates.

Since protocol v17, every list schema JSON record must carry `elements` as
`"allow_duplicates"` or `"unique"`, including ordinary lists. There is no
default at decode. Rebuild providers against the current SDK before loading
them with the current host.

Struct fields use the same three constructors as attributes, `StructField::optional`, `StructField::required` and `StructField::provider_populated`:

```rust
use carina_plugin_sdk::core::schema::{
    AttributeSchema, AttributeType, ResourceSchema, StructField, TypeIdentity,
};

let tier = AttributeType::enum_(
    TypeIdentity::new(Some("widget"), ["widget"], "Tier"),
    Some(vec!["standard".to_string(), "premium".to_string()]),
    vec![],
    None,
    None,
);

let schema = ResourceSchema::new("widget")
    .attribute(AttributeSchema::required("name", AttributeType::string()).build())
    .attribute(
        AttributeSchema::optional(
            "settings",
            AttributeType::struct_(
                "Settings",
                vec![
                    StructField::required("tier", tier).build(),
                    StructField::optional("labels", AttributeType::map(AttributeType::string()))
                        .build(),
                ],
            ),
        )
        .build(),
    )
    .validate()
    .expect("the schema is valid");

let settings = schema.effective_attribute("settings").unwrap();
let tier = settings
    .field_candidates()
    .into_iter()
    .find(|field| field.name() == "tier")
    .unwrap();
assert!(tier.is_required());
```

`StructField` has the same `create_only` then `identity` typestate sequence as
a top-level attribute, including `identity_when_present` only on its optional
create-only builder. This is useful when the API's natural key lives inside a
request object:

```rust
use carina_plugin_sdk::core::schema::{
    AttributeSchema, AttributeType, IdentityPathSegment, ResourceSchema, StructField,
};

let schema = ResourceSchema::new("budget")
    .attribute(
        AttributeSchema::required(
            "budget",
            AttributeType::struct_(
                "BudgetData",
                vec![
                    StructField::optional("budget_name", AttributeType::string())
                        .create_only()
                        .identity_when_present()
                        .build(),
                    StructField::required("time_unit", AttributeType::string()).build(),
                ],
            ),
        )
        .build(),
    )
    .validate()
    .expect("the schema is valid");

assert_eq!(
    schema.identity_paths()[0].segments(),
    &[
        IdentityPathSegment::Attribute("budget".to_string()),
        IdentityPathSegment::StructField("budget_name".to_string()),
    ],
);
```

An identity path may cross structs and schema references, but its leaf must be
a scalar or enum. Lists, maps, structs, and unions cannot themselves be
identity leaves, and a path cannot descend through a collection or union: those
shapes do not select one singular value. Schema admission rejects such a
declaration, including one received through WASM schema JSON. A
provider-populated `StructField` exposes neither `create_only`, `identity`, nor
`identity_when_present`.

Every identity component must be declared. For example, a DNS record key needs
the hosted zone, record name, and record type; marking only the name can make
two different real-world records collide. Two anonymous resources of the same
provider resource type with equal complete identity values are rejected, even
when they use different provider instances, because persisted state keys do not
include the provider instance. Give one a stable name with `let` when both
objects are intentional. Identity declarations may be written values,
generated-name literal prefixes, generated-name prefix expressions, references
(including references to provider-populated attributes), or composite
expressions whose leaves are authored references and literals. Carina hashes
references and expressions, including expressions written through
`<attribute>_prefix`, by their deterministic authored spelling rather than by a
value that may resolve later. Literal prefixes, prefix expressions, ordinary
identity expressions, written values, and when-present absence occupy distinct
hash kinds. An absent required-mode identity cannot address an anonymous
resource. An absent when-present identity is complete and cannot collide with
any written value, including `""`. An unknown, unavailable or placeholder value,
including one inside an expression, remains incomplete rather than becoming
absent. A secret-authored scalar is also incomplete; it cannot be used inside
another expression. During address migration, desired when-present absence matches
only a state row where the same attribute or field is absent; it does not match
an empty string or another written value. A concrete module argument can supply
a written identity value.

Enum values in the DSL follow the snake_case convention. When the API spells a value differently, map it with `dsl_aliases` (pairs of API value and DSL spelling) or with a `DslTransform` in `to_dsl`, such as `DslTransform::HyphenToUnderscore` for values like `us-east-1`.

## Write-only values

Some APIs accept a value on create or update but never return it on read, such as a password or a client secret. Mark these with `write_only`, on a top-level attribute or on a nested user-input struct field:

```rust
use carina_plugin_sdk::core::schema::{AttributeSchema, AttributeType, ResourceSchema, StructField};

let schema = ResourceSchema::new("widget")
    .attribute(AttributeSchema::required("name", AttributeType::string()).build())
    .attribute(
        AttributeSchema::optional("api_key", AttributeType::string())
            .write_only()
            .build(),
    )
    .attribute(
        AttributeSchema::optional(
            "webhook",
            AttributeType::struct_(
                "Webhook",
                vec![
                    StructField::required("url", AttributeType::string()).build(),
                    StructField::optional("secret", AttributeType::string())
                        .write_only()
                        .build(),
                ],
            ),
        )
        .build(),
    )
    .validate()
    .expect("the schema is valid");

assert!(schema.effective_attribute("api_key").unwrap().is_write_only());
// `webhook` is not write-only itself, but it carries a write-only field.
assert!(schema.as_schema().write_only_bearing("webhook"));
```

Write-only describes what the read API returns, not whether a value is secret. The host compares a write-only value against the value it recorded in state when the provider accepted it, because the read result never contains it. An unchanged write-only value therefore never causes an update on its own, and a changed one does. When another change causes an update, the host also re-sends unchanged desired, updatable write-only or write-only-bearing attributes as `Reassert` patch operations, unless already patched or wholly ignored, because many APIs drop values a request leaves out. See [Implementing Operations](/providers/writing/implementing-operations/) for how a provider handles `Reassert`.

`validate()` rejects write-only on any path below a provider-populated value and inside a union, where the host could not track which member the value belongs to. For the same projection reason, it rejects create-only fields below union members.

Nested create-only fields inside an unordered list are compared as a multiset.
Element order and changes to mutable sibling fields do not affect that
comparison, so reordering alone never replaces a resource. Adding an element
that has an authored create-only field is a create-only change and does replace
the resource.

## Validators and type identities

A refined type can carry a validator: a function the host runs on each value before planning. A validator always comes with a `TypeIdentity`, the name of the type the validator defines, such as `widget.widget.Color`. There is no constructor for a validator without one:

```rust
use carina_plugin_sdk::core::resource::{ConcreteValue, Value};
use carina_plugin_sdk::core::schema::{
    AttributeSchema, AttributeType, ResourceSchema, TypeError, TypeIdentity, PatternSpec, PatternMatch, validator,
};

fn color() -> AttributeType {
    AttributeType::refined_string_with_validator(
        TypeIdentity::new(Some("widget"), ["widget"], "Color"),
        Some(PatternSpec::new("#[0-9a-f]{6}", PatternMatch::Full)),
        None,
        validator(|value| match value {
            Value::Concrete(ConcreteValue::String(color))
                if color.expose_plaintext() != "#000000" =>
            {
                Ok(())
            }
            _ => Err(TypeError::ValidationFailed {
                message: "color must not be black".into(),
            }),
        }),
        None,
    )
}

let schema = ResourceSchema::new("widget")
    .attribute(AttributeSchema::optional("color", color()).build())
    .validate()
    .expect("the schema is valid");

let color = schema.effective_attribute("color").unwrap();
let black: Value = Value::Concrete(ConcreteValue::String("#000000".into()));
let red: Value = Value::Concrete(ConcreteValue::String("#ff0000".into()));
assert!(color.validate(&black).is_err());
assert!(color.validate(&red).is_ok());
```

`validator` takes a closure that returns a `TypeError`. `legacy_validator` takes one that returns `Result<(), ProviderValidation>` and wraps it in `TypeError::ValidationFailed`. Convert message strings with `.into()`, or use `ProviderDiagnostic::new(source).into()` to retain a typed cause. The custom-type dispatch carrier keeps the complete `TypeError`, including enum and quick-fix data; it becomes an opaque provider error at the validation boundary.

The closure runs inside the provider's WebAssembly component. When the host validates a value, it sends the type identity and the value to the provider, which runs every validator it registered for that identity. The identity is therefore the type's name across the whole provider, not just one attribute: if two schemas declare the same identity with different validators, a value of that type must pass both. Give each distinct type its own identity, reuse one only for types that mean the same thing, and use the same scalar kind for every declaration of it (`validate()` rejects an identity used as both a string and an int). Even without a validator, an identity names the type in diagnostics and in the editor.

## Assignability edges

Implement the required `CarinaProvider::assignability_edges` method to declare
directional assignments between named types. Return `Vec::new()` when the
provider declares no edges. For example, a provider that declares both of these
String identities can admit a legacy name where a current name is expected:

```rust
use carina_plugin_sdk::core::schema::{AssignabilityEdge, TypeIdentity};

let edges = vec![AssignabilityEdge::new(
    TypeIdentity::new(Some("widget"), ["widget"], "LegacyName"),
    TypeIdentity::new(Some("widget"), ["widget"], "Name"),
)
.expect("distinct identities")];
```

Both endpoints must be String, Int, or Float identities declared by the same
provider's resource or config schemas, with the same scalar kind. Built-in,
enum, and reference identities cannot be endpoints. Self edges, duplicate
edges, and cycles are rejected. Transitive assignments use only that provider's
edges; edges from different providers never combine into a path.

The provider that owns the sink attribute decides which edges it accepts,
regardless of the identity's namespace. A type annotation shared by several
owners requires every owner to admit the assignment. Passing through an
annotation or module argument does not make one owner's edge proof for a later
sink. Identified sinks still require length or numeric range containment, and
the sink's value constraints and validators still run on the resolved value.

A native `ProviderFactory::schema_witness` must pass the same edges to
`ValidatedProviderSchemaWitness::new` as `CarinaProvider::assignability_edges`
returns. Have one implementation call the other so native and WebAssembly
providers cannot disagree.

## Declared validation

Some rules involve more than one attribute. A schema declares them as data, because a closure cannot cross the boundary between the provider and the host:

```rust
use carina_plugin_sdk::core::schema::{
    AttributeSchema, AttributeType, FieldGroup, FieldGroupKind, ResourceSchema, StructField,
    ValidatorType,
};

let notification = AttributeType::struct_with_field_groups(
    "Notification",
    vec![
        StructField::optional("email", AttributeType::string()).build(),
        StructField::optional("sms", AttributeType::string()).build(),
        StructField::optional("immediate", AttributeType::bool()).build(),
        StructField::optional("digest", AttributeType::bool()).build(),
    ],
    vec![
        FieldGroup::at_least_one(["email", "sms"]).unwrap(),
        FieldGroup::at_most_one(["immediate", "digest"]).unwrap(),
    ],
);
let schema = ResourceSchema::new("widget")
    .attribute(AttributeSchema::optional("source_url", AttributeType::string()).build())
    .attribute(AttributeSchema::optional("source_file", AttributeType::string()).build())
    .attribute(AttributeSchema::optional("notification", notification).build())
    .attribute(
        AttributeSchema::optional("tags", AttributeType::map(AttributeType::string())).build(),
    )
    // Exactly one of the two must be set.
    .field_group(FieldGroup::exactly_one(["source_url", "source_file"]).unwrap())
    // Reject `tags = { key = ..., value = ... }`, a common mistake for a tag list.
    .with_declared_validators(vec![ValidatorType::TagsKeyValueCheck])
    .validate()
    .expect("the schema is valid");

assert_eq!(
    schema.as_schema().field_groups()[0].kind(),
    FieldGroupKind::ExactlyOne
);
```

The host runs field groups on every configuration before planning. `ExactlyOne`, `AtLeastOne`, and `AtMostOne` count whether each named field was written, even when its value is deferred until apply. A group can constrain top-level resource attributes or fields in any `Struct`, including structs reached through lists, maps, unions, or `Ref` definitions. Each group must contain at least two distinct field names; its constructor rejects smaller groups or repeated names. Group members must be optional user inputs without defaults, and the same kind cannot be declared twice for the same member set, even in a different order. `ValidatorType` lists the other declared checks the host knows how to run.

## Default destruction protection

For a resource type whose deletion is intrinsically dangerous, opt it into
destruction protection at the schema:

```rust
use carina_plugin_sdk::core::schema::ResourceSchema;

let schema = ResourceSchema::new("organizations.Account")
    .default_prevent_destroy()
    .validate()
    .expect("the schema is valid");
```

Ordinary deletion and replacement require the user to set `prevent_destroy`
explicitly to a value that resolves to `false`, for example
`directives { prevent_destroy = false }`. `carina destroy --force` can override
destruction protection. Resource schemas are
unprotected by default, so use this builder only where deletion has unusually
severe consequences. The required boolean is transported in protocol-v21
schema JSON; an older provider that omits it fails during schema loading.

A module argument default that resolves to `false` cannot disable this schema
protection. Validation requires the caller to pass the argument explicitly,
such as `protect = false`. Any contributing default keeps a value defaulted,
including through nested argument expressions, function calls, conditional value
expressions, and coalescing. Loop directives and module-call arguments inherit
the iterable's default origin only when they reference a loop variable.
Combining an explicit value with a defaulted value retains all the contributing
defaults. Diagnostics name every contributing default and identify the calls
that omitted its argument.

Literal `prevent_destroy = false` remains an explicit opt-out inside loops over
defaulted iterables. A structural condition that selects whether a resource or
module call exists does not supply the body's values, so it does not make a
literal opt-out defaulted either. Reading a loop variable from a defaulted list
or map still carries that iterable's default origin.

An argument whose default refers to another argument remains defaulted even if
that other argument was passed explicitly. The caller can replace the dependent
default by passing that argument itself. Types without schema-default protection
and the other boolean directives keep their usual resolved-value behavior.

## The validated schema

`ResourceSchema` is a draft. `validate()` checks the whole draft and returns a `ValidatedResourceSchema`, the only type that `CarinaProvider::schemas` accepts. It reports every problem it finds at once, each with the schema path where it occurred:

```rust
use carina_plugin_sdk::core::schema::{
    AttributeSchema, AttributeType, FieldGroup, ResourceSchema,
};

let error = ResourceSchema::new("widget")
    .attribute(AttributeSchema::optional("name", AttributeType::string()).build())
    .field_group(FieldGroup::exactly_one(["name", "missing"]).unwrap())
    .with_unique_name_attribute("also_missing")
    .validate()
    .unwrap_err();

let messages: Vec<&str> = error.issues().map(|(_path, message)| message).collect();
assert!(messages.iter().any(|message| message.contains("`missing`")));
assert!(messages.iter().any(|message| message.contains("`also_missing`")));
```

Among other things, `validate()` rejects duplicate attribute names, field groups that name unknown, provider-populated, required, or defaulted members at their own resource/struct level, duplicate field-group declarations, missing unique-name attributes, identity without create-only, when-present identity on required or provider-populated input, non-scalar identity leaves, identity under collections or unions, create-only fields below union members, defaults that cannot be sent over the wire, enum shapes the protocol cannot carry, and the write-only placements described above. Struct fields do not have a default API, so the defaulted-member rule currently applies only to resource attributes. Validating the schema while building it means a mistake shows up in the provider's own tests, not when a user loads the provider.

When a `Struct` is reached below a provider-populated attribute, that inherited output-only status does not invalidate field groups declared on the `Struct`. This lets one definition be reused at writable and output-only sites. Admission still rejects malformed groups, unknown members, duplicate groups, and members whose own declared mode is provider-populated or required; the host does not enforce the groups against user input on an output-only path because users cannot set that value.

The provider's configuration (the attributes of the `provider` block) works the same way: `provider_config_attribute_types` returns a `ValidatedConfigSchema`, built with `ValidatedConfigSchema::validate` from a `BTreeMap` of attribute names to types.

Schemas cross the boundary as JSON. The host decodes them and validates them again when it loads the provider, so a schema that somehow bypassed `validate()` still fails at load, not halfway through an apply.

## Effective modes below provider-populated values

A nested field's declared mode is not always the mode it has. Below a provider-populated value, every field is provider-populated too, whatever its declaration says: the user cannot write any part of a value the provider owns. This matters when one struct type is shared between an input attribute and an output attribute:

```rust
use carina_plugin_sdk::core::schema::{
    AttributeSchema, AttributeType, InputMode, ResourceSchema, StructField,
};

fn endpoint() -> AttributeType {
    AttributeType::struct_(
        "Endpoint",
        vec![
            StructField::required("host", AttributeType::string()).build(),
            StructField::optional("port", AttributeType::int()).build(),
        ],
    )
}

let schema = ResourceSchema::new("widget")
    .attribute(AttributeSchema::optional("listen", endpoint()).build())
    .attribute(AttributeSchema::provider_populated("published", endpoint()).build())
    .validate()
    .expect("the schema is valid");

let host_mode = |attribute: &str| {
    schema
        .effective_attribute(attribute)
        .unwrap()
        .field_candidates()
        .into_iter()
        .find(|field| field.name() == "host")
        .unwrap()
        .effective_input_mode()
};

assert_eq!(host_mode("listen"), InputMode::Required);
assert_eq!(host_mode("published"), InputMode::ProviderPopulated);
```

That is why a nested field's mode can only be read through an `EffectiveField`, which you get by walking down from a `ValidatedResourceSchema` (`effective_attribute`, then `field_candidates`). A `StructField` on its own does not know which path it was reached through, so it has no method that returns its mode. The same goes for a field's block name: an alias declared below a provider-populated value does nothing, and `EffectiveField::block_name` returns `None` there.

## Other schema settings

- `as_data_source()` declares a data source instead of a managed resource; the host reads it and never creates, updates or deletes it.
- `AttributeSchema::optional(...).keyed_partial_update("key")` declares a list-of-structs attribute whose API updates only the keyed elements it receives. The named field must exist and have scalar string type. When an authored element is omitted later, Carina records a state-only release and leaves the remote value unchanged; users must write the API's default value explicitly to reset it.
- The replacement settings tell the host what happens when a replacement creates the new resource before deleting the old one (`create_before_destroy`). `with_unique_name_attribute(name)` names the attribute the API requires to be unique. If that value would stay the same, plan rejects the replacement and tells the user to write the attribute as a prefix (for example `name_prefix`), so that each replacement generates a new name. `with_coexisting_replacement()` declares that the two can exist side by side without any change. The default, `with_conflicting_replacement()`, means they cannot, so `create_before_destroy` on that resource type is an error at plan time.
- `with_operation_config(OperationConfig { .. })` sets per-operation timeouts and retry counts for this resource type. Its optional `read_back` field is a typed non-zero-seconds budget for post-create and post-update reads; when absent, the host uses two minutes and always clips it to the operation deadline.
- `with_default_wait_timeout` and `with_default_wait_interval` set the defaults for a `wait` block on this resource type.
