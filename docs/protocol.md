# Provider protocol versions

The current protocol and minimum supported provider protocol are both **30**.

Carina v0.21.0 is the first release with protocol 30 (WIT
`carina:provider@0.5.0`), and v0.22.0, v0.23.0, v0.23.1, v0.24.0, v0.25.0,
v0.26.0, v0.27.0 and v0.28.0 keep it. Providers built for protocol 29 or
earlier must rebuild. Carina v0.20.0 is the first release with protocol 29 (WIT
`carina:provider@0.4.0`).

Protocol 28 adds typed provider error retryability after protocol 27's
refinement layers and protocol 26's conditional input rules. Carina v0.14.0 is
the first release with protocol 28, and v0.14.1, v0.15.0, v0.16.0, v0.17.0,
v0.18.0 and v0.19.0 keep it; protocols 25 through 27 were unreleased development
snapshots. Carina v0.13.1 speaks protocol **24**, with minimum provider protocol
**24**.

| Protocol version | Minimum provider protocol | Change |
|------------------|---------------------------|--------|
| 30 | 30 | WIT `carina:provider@0.5.0`; generic provider function calls; removed host-expanded reference templates; removed AWS credential interfaces/material and plan permission declarations. |
| 29 | 29 | Required configuration type/secrecy records; protected explicit environment values and SecretEnv saved-plan markers. Requires WIT `carina:provider@0.4.0`; WIT 0.3.0 components are rejected. |
| 28 | 28 | WIT 0.3.0 required exclusive provider error retryability; removed the redundant reference-error variant. |
| 27 | 27 | Required separate String/Int identity and member records, strict layer decoding and reusable within-provider identities. |
| 26 | 26 | Required typed input-rule conditions, Struct-local rules, and CreateOnly authoring previews; fingerprint encoding v13. |
| 25 | 25 | WIT 0.2.0 typed diagnostics and credential registration; guest stdout/stderr discarded. |
| 24 | 24 | Required typed pattern specifications with explicit Full or justified Substring matching. |
| 23 | 23 | Required scoped desired-input rules on every resource schema. |
| 22 | 22 | Optional entry-count bound on `Map` attribute types. |
| 21 | 21 | Required provider-wide identity assignability declarations in the schema envelope. |
| 20 | 20 | Create-outcome names describe cloud knowledge; identifier-bearing payloads are `create-identified` and `resume-identified`. |
| 19 | 19 | Per-leaf desired normalization with scoped, exactly-once deferred handles. |
| 18 | 18 | Typed reference schema leaves and batched plan-time reference resolution. |
| 17 | 17 | Required list element policy; portable canonical-value uniqueness validation. |
| 16 | 16 | Required identity mode field; declared identity hashing and nested create-only diffing. |
| 15 | 15 | Create-progress variants, poll finality, and separate read-back budgets. |
| 14 | 14 | Host-resolved AWS credentials through the typed AWS world. |

## Version 30

Protocol 30 requires WIT `carina:provider@0.5.0`. It removes the
`aws-credentials` interface, the `carina-provider-aws` world, the `aws-session`
protected material, `plan-op`, and `required-permissions`.

The SDK removes `AwsSessionSource`, `AwsSessionMaterial`, `AwsSessionFuture`,
`AwsSdkParts`, and its cloud-specific HTTP adapter. Providers build their own
adapters on the public
`wasi_http::send_unregistered(diagnostics, request, RequestTimeouts)` entry point
for externally signed, fully buffered HTTP requests. It shares the transport
and HTTP diagnostics with `send_request(RegisteredRequest)` but checks no secret
registration. Providers configure their SDK's credential source from their
declared credential attributes and must call `register_secret` before sending
for any credential derived in the guest, such as a session token returned by a
token service, so it remains masked in diagnostics.
This SDK API change does not alter the wire protocol.

The provider interface adds
`call-function(name, args) -> result<value, provider-error>`, and every schema
envelope carries a required `functions` list (no serde default; `[]` when the
provider declares none). A declared function must return a String; schema
admission rejects any other return type. The host calls `call-function` only
after initialize succeeds, during plan, live apply and saved-plan verification,
with positional arguments, and registers the result as protected material. Only
the result is secret: arguments come from the configuration and are not
registered, so they may appear in diagnostics. Errors must not contain the result
or plaintext derived from it, and unknown names must return `invalid-input`.

Protocol 30 also removes host-expanded reference templates: `initialize`
returns `result<_, provider-error>` without `initialize-result` or
`reference-scope`, the provider-schema envelope no longer carries
`reference_forms`, and short and long reference forms are matched only through
the provider's `resolve-references` export. Saved-plan format 55 no longer
records provider reference scopes, and the schema fingerprint encoding is
`carina-resource-schema-semantic-v14`.

Saved-plan format 56 has the same contents as format 55. The number changed
because a `moved` or `import` to an undeclared destination, and two `import`
blocks for one destination, are rejected when a plan is created, not when it is
applied (carina#4839). A format-55 plan made before that check can still carry
them, so format 55 and older plans fail the version gate before payload decoding
and must be regenerated with `carina plan --out` (carina#4905). The provider
protocol is unchanged.

## Version 29

Each provider configuration attribute is a record with `attr_type` and a
mandatory `secrecy`: `"Public"`, `{"Secret":"Required"}` or
`{"Secret":"Optional"}`. Missing secrecy is a decoding error. The core's
exhaustive conversion retains both fields through compilation and provider
schema witnesses. Existing `ValidatedConfigSchema::validate(map_of_types)`
explicitly declares Public attributes.

A secret attribute accepts only a direct `env("NAME")` at its authored
position. Required omission without declared defaults is a validation error;
Optional omission without defaults leaves no attribute. Validation and LSP do
not read the variable and withhold secret attributes from `validate_config`.
Runtime resolution reads the command's
immutable environment snapshot, rejects unset and empty values, and seals the
value directly into a `SecretPayload`. The host derives diagnostic masking
from that payload before validation and initialization callbacks; guest
registration is unnecessary for configuration-secret masking.

Saved-plan format 54 records secret provider values as
`{"SecretEnv":{"variable":"NAME","hash":"$argon2id$..."}}`, using the
existing Argon2id secret hash. Public fields remain in JSON and saved plans.
Replay resolves current checked authored recipes and consented defaults, then verifies both the
selected name and hash before provider construction. A saved marker grants no
authority to read an environment variable. Destroy, state refresh and bucket
deletion use the same protected resolution. Provider configuration stays out
of human plan displays and state documents.

Protocol 28 providers must rebuild for version 29. Its WIT package is
`carina:provider@0.4.0`; older packages are rejected before guest execution.
WIT 0.4.0 replaces `github-token(string)` with generic `secret(string)`.
The SDK exposes `SecretMaterial`, `register_secret`, and opaque `RegisteredSecret`
handles. Only acknowledged registration can authorize a `RegisteredRequest`,
using `authorize_bearer` or `authorize_header` for a raw API-key header.
Registration remains available for provider-created secrets and is idempotent
when the host has already inventoried a configuration secret.

There is no GitHub runtime trust class or credential environment partition.
New services receive credentials through protected config and optional consented
defaults. Verified official carina-rs sources retain signed egress and credential
consent without a prompt. AWS material, worlds, credential imports and egress
restrictions are unchanged in version 29, which uses provider lock 6, saved-plan 54
and state 22.

## Declared credential defaults

A component may embed one `carina:credentials` custom section:

```json
{"version":1,"attributes":{"api_token":{"env":["ACME_TOKEN","ACME_TOKEN_FALLBACK"]}}}
```

The SDK's `credentials: { api_token: ["ACME_TOKEN", "ACME_TOKEN_FALLBACK"] }`
argument embeds this metadata for any provider world. Attribute keys are stable;
candidate order is significant. Empty lists, empty names, duplicate names within
a list, `=` and NUL are rejected. Missing sections declare no defaults.

Init reads retained component bytes without executing guest code or reading values.
Runtime and schema loaders agree the declaration against the validated config schema
before `validate_config`: each declared attribute must exist and be Secret.
Validation and LSP accept an omitted Required secret with agreed defaults without
reading them. A secret may have no default entry.

Consent belongs to the canonical source and exact ordered declaration. Lock format 6
stores only the consent kind and attribute-to-name lists under `[provider.credentials]`.
Init prompts, accepts `--accept-credentials` / `CARINA_ACCEPT_CREDENTIALS`, or records
verified carina-rs signature evidence. Credential and egress consent are independent.
Provider lock formats older than 6 are rejected (carina#4741). Init writes format 6.
Carina v0.21.0 is the last release that reads format 5. Run its init to rewrite
the lock as format 6, then upgrade. It rewrites the lock when the project declares
a provider that init resolves. If the project declares no provider to install,
v0.21.0 leaves the file unchanged: a file with nothing but the `version` line may be
deleted; otherwise keep its records by declaring one provider temporarily, running
v0.21.0 init, then removing the declaration (the temporary provider's entry stays in
the lock). Formats 1–4 must first be rewritten
with Carina v0.15.0 init as format 5, then with Carina v0.21.0 init as format 6.

Resolver/CLI retain concrete source-bound consent witnesses. Only the resolver's
`read_declared_secret` can read declared defaults; it selects the first nonempty
candidate and seals it through `SecretPayload::from_provider_env`. Core receives
an explicit `PreReadProviderSecrets` batch of protected values with selected-name
provenance. It merges only omitted declared-secret slots and rejects a missing
Required entry before constructing a provider. Explicit `env("NAME")` never falls
back, and needs no additional credential consent for the authored name. Saved
apply verifies both name and value even when a fallback contains the same value.

## Secret input-rule predicate

The predicate's record exists at protocol 28, but providers must not declare it
until the next protocol version bump; a host that predates the predicate rejects
such a schema with a decode error.

Input-rule predicates add `{"kind":"secret"}`. A provider can require it on a
scalar String `value` target, including refined Strings and String definition
references. List, Map, other scalar shapes, and `map_keys` targets are rejected
at schema admission. For example:

```json
{
  "scope": "every_write",
  "target": {"kind": "value", "path": "value"},
  "code": "value.secret",
  "condition": {
    "kind": "equals",
    "value": {
      "path": "type",
      "literal": {"kind": "string", "value": "secure_string"}
    }
  },
  "predicate": {"kind": "secret"}
}
```

The schema rule owns this requirement. Evaluation checks failure, then
protection scope, then knownness without inspecting plaintext. A Secret node
satisfies the predicate even with a pending payload. A known Public node
violates it; a pending Public value and every withheld target remain pending
for plan and dispatch rechecks. An absent optional target is proven. Validate
and LSP diagnostics report known violations and leave pending inputs for plan.

An unknown predicate kind fails schema JSON decoding; the host does not admit
the schema with that rule omitted.

Schemas still travel as JSON, so WIT is unchanged. Secret uses the next free
fingerprint predicate tag, 15; existing fingerprints, encoding v13, and saved-plan
format 45 remain unchanged.

## Version 28

WIT package `carina:provider@0.3.0` adds required `error-detail.retryability`.
Every protocol `ProviderError` record also requires a `retryability` field with
one of `unclassified`, `transient`, or `dependency_blocked` (WIT:
`dependency-blocked`). Missing and unknown classes fail decoding. `Transient`
includes throttling; `DependencyBlocked` means deletion must wait for a dependent
resource to go away. Message, cause and code remain diagnostic metadata and do
not change the class. Context errors inherit their typed cause's retryability;
providers may explicitly replace it with `with_retryability`, including
`Unclassified`. The nearest Carina error that authors a verdict in the cause
chain decides the class; an explicit `Unclassified` is final. Foreign frames
and Carina pass-through wrappers are skipped. Structural validation wrappers
inherit from their child; validation alternatives keep a class only when every
arm agrees, otherwise they are `Unclassified`.

Reference errors now have only `AccessDenied` and `InvalidReference` variants
(WIT: `access-denied` and `invalid-reference`). The `Transient` reference-error
variant is removed; its JSON tag is rejected. Temporary resolution failures use
`InvalidReference` with the inner error's `retryability` set to `transient`
(`with_retryability(Retryability::Transient)` in provider code). Both variants
abort a plan-time comparison on either side. The host renders
`reference resolution temporarily failed` when an `InvalidReference` error's
typed class is `Transient`, preserving the former variant's message.

Version 28 set the minimum supported protocol to 28. It required providers
built for protocol 27 or earlier to rebuild. WIT 0.1.0 and 0.2.0 components
are rejected before linking or executing guest code.

## Version 27

Refined `String` and `Int` declarations carry two required records:
`identity_layer` and `member_layer`. The new String/Int layer records use `deny_unknown_fields`, so unknown keys
are rejected. Empty layers are explicit `{}` records;
missing records are rejected. A String identity owns its nominal identity,
optional pattern and character-length interval, semantic validator binding and
DSL transform. Its member record adds an optional pattern and length interval.
An Int identity owns its nominal identity and range; its member adds a range. Enum bases
are definitions rather than destination slots: schema admission rejects any
String/Int member constraints inside an Enum base with a typed
`EnumBaseMemberLayerError`.
Float and typed Reference schemas retain their existing shapes.

A legacy `Custom` wrapper has no member layer. A non-empty String/Int member
layer on its base is incompatible metadata and fails with a typed decode error;
it is neither discarded nor conjoined. Outer-over-inner precedence applies only
to identity-layer metadata. Named List bases remain rejected as before.

Validation keeps first-failure semantics: identity pattern, identity length or
range, member pattern, member length or range, then the semantic callback.
Structural constraints remain schema metadata and are never delegated to a
callback. Every pattern retains its authored regex, explicit match mode and
substring reason. Identity consistency and built-in admission compare only a
typed identity projection; full declaration fingerprints include both layers.
A core Email identity with a member length is valid, while changing Email's
identity definition remains a built-in collision.

Provider migration requirement: within one provider's aggregate resource and
configuration schemas, a String/Int/Float identity has one reusable identity-layer
definition, including its Float range.
Different definitions fail with `ConflictingIdentityDeclarations`; move
resource-specific restrictions into the member layer. Across different schema
owners, such as AWS and AWSCC, annotations conjoin the owners' identity
constraints, so a value must satisfy every owner. Different identity constraints
across owners are allowed. Enum definition and canonical-spelling disagreement
remain typed errors. Authored annotations name an identity: their retained
constraint payload has no member layer. The static type of a value read from an
attribute or field is identity-only too. Typed value projections retain enum
values, reference kind, semantic callbacks and an identity-only fingerprint,
and have no member pattern, length or range fields. Either value-evidence origin
rejects member fields during decoding, including empty member records.
Native annotations have
distinct single-owner and checked multi-owner forms; the latter maps at least
two `SchemaTypeOwner`s to their identity constraints. Single-owner retained
annotations omit `owner_layers`. Multi-owner records key exactly one identity
layer by each schema owner's provider name; missing, extra, or duplicate owners
are invalid. Owner sets derive from layer keys. Retained records accept empty
same-owner bounds as well as empty cross-owner intersections: after normalizing
Float bounds, decoding verifies the exact conjunction of the owner layers and
recomputes the `empty_intersection` marker. Exact projection records reject
unknown constraint fields. Annotation pattern conjunctions retain a sorted,
deduplicated set of every pattern, including same-owner repeats. Structural
scalar reads use the same canonical evidence as identity annotations: equal
identity-level types compare and serialize equally. Callbacks, transforms, enums
and references retain exact projection provenance, excluding slot members.

Member constraints belong to the destination slot, and are enforced when writing
resource/config attributes, nested fields and annotated sinks through identity
admission and the existing deferred destination obligation. Different-identity widening requires source identity
bounds to be contained by destination identity bounds. Member constraints defer
unless source identity bounds are provably disjoint from effective destination
bounds. Anonymous String/Int declarations retain both layers as structural
evidence, using both patterns and intersecting bounds.

Unannotated collections, conditionals and coalesce retain main's equality-only
rule: all alternatives must infer identical `TypeExpr`s. Slot reads differing
only in member layers therefore compare equal. An explicit compatible annotation
accepts otherwise mixed declarations; inference does not widen their types.

Schema fingerprint encoding is v13. Saved-plan format 51 supersedes 50.
Replacement `required_by` and `required_children` values are non-empty ordered
sets of resource or deferred-effect identities. Decoding rejects empty lists.
The format retains quoted validation string literals, checked for interpolation on decode.
Saved module `pending_constraints` contain value expressions (`ValidateExpr`), not retained type records. Saved-plan
replay reloads identity/member constraints from fingerprint-checked provider
schemas. Upstream state and required
exports must resolve during loading; apply-time managed-resource reads remain
deferred. Format 50 records consumer attributes and their reference hints under
`value_dependency_reads[].references`, preserving module output provenance for
replacement cascades. Empty reference maps are omitted. It also stores child
moves and imports in their deferred template’s `takeovers` payload, rather than
as independently executable effects.
The plan records `satisfied_waits` as wait scheduler identities when an unchanged
target’s cached state satisfies `until` and the wait gates a pending consumer
change. Replay retains this evidence through scheduling; an absent wait without
recorded satisfaction remains a missing dependency.
Format 53 records value dependency routes in `value_dependency_reads[].route`
so plan display can place consumers under their wait while retaining the target
dependency for scheduling. `ThroughWait` is explicit; `Direct` is omitted and
restored on decoding. Format-52 and older plans must be regenerated; their
version gate fails before payload decoding or fingerprint verification.
Format 52 removes generated replacement names from display metadata, saved
replacement inputs, and plan override records. An unfixed prefix name is encoded as
`{"Unknown":{"PendingPrefixName":{"prefix":"a-"}}}` with its prefix provenance.
Plans display `(known after apply)` and retain consumer references. Saving or
decoding a plan allocates no name. Final write preparation generates the name
once and retains the concrete request and writeback together. Create-first
replacement rotates only the schema's unique-name attribute when it has prefix
provenance; same-prefix delete-first replacement reuses the stored name.
An unchanged plain unique name is rejected when it would collide with the old
instance. An in-memory prepared request retains its issued name for retries and
continuations. ID-less in-flight persistence does not retain ordinary public
request attributes, so a resend after a process restart prepares a new prefix
name; format 52 adds no durable name reservation.

Every typed destination uses one String/Int identity rule: same identity
or an allowed structural/provider widening. This includes binding/export
annotations, map/list element annotations, module arguments, and user-function
parameters and returns. Destination member constraints remain resolved-value
obligations; every assignment destination kind supports the existing `NeedsLocal`
path. Provider and backend configuration validate concrete values at their own
field boundary and cannot hold a pending obligation.
Same-identity value admission, including admission with a declared source,
defers overlapping identity bounds through `NeedsLocal`; provably disjoint bounds
reject statically. Different-identity widening retains String length / Int range
containment checks. Strict declaration compatibility retains main's containment
checks. General declaration compatibility is distinct from value admission.
Only the admission-facing reference relation produces `NeedsLocal`; callers need
reference evidence, and the result cannot convert to a general type-compatibility
result. Admission registers its existing `LocalPath` under the actual destination
contract. On resolution, `PendingAdmission::discharge` re-enters `admit_apply` and
validates against the complete destination declaration, including both layers.
Known binding values use that destination's ordinary value check too. String
pattern/length errors retain their structured category and identify member failures
as the slot's member constraint; identity failures still run first.
Unproven pattern containment defers (#4349). Int-to-Float widening uses identity
bound containment too. Float retains main's strict range containment and
same-identity reference deferral, also retained for Enum/unloaded leaves. Annotated
sink mismatches render the differing constraints or scalar kinds when the nominal
names alone would be identical.

At version 27, both `PROTOCOL_VERSION` and `MIN_SUPPORTED_PROTOCOL_VERSION`
were 27. Protocol-26 providers had to rebuild against the protocol-27 SDK before
they could load. Version 27 kept WIT
`carina:provider@0.2.0`: schemas already cross the boundary as JSON, and
`validate-custom-type` continues to identify semantic checks by type identity. This is the next unreleased protocol after the conditional input rules in version 26.

## Version 26

### Conditional input rules (#4263)

Providers targeting this unreleased host must use the matching SDK. The host
checks the version before decoding schemas, including schema-only loading.
These input-rule additions travel in the existing schema JSON; they add no
further WIT changes or provider CRUD request fields.

Every `InputRule` requires `condition`, alongside `scope`, `target`, `code` and
`predicate`. There is no decoding default. Unconditional rules send
`{"kind":"always"}` explicitly. The four condition forms are:

```json
{"kind":"always"}
```

```json
{"kind":"present","value":"recovery_period_in_days"}
```

```json
{"kind":"equals","value":{"path":"fifo_queue","literal":{"kind":"bool","value":true}}}
```

```json
{"kind":"not","value":{"kind":"present","value":"recovery_period_in_days"}}
```

Literals use tagged `kind`/`value` records: `bool`, `int`, finite `float`,
`string`, or `enum`. An enum's `value` contains `identity` (the structured
`TypeIdentity`) and `api_value` (a declared canonical API value). Admission
checks literal type and scalar refinements, enum identity and membership,
canonical writable guard and target paths, duplicate target/code pairs and a
maximum condition depth of 16. DSL aliases compare equal to their canonical
API spelling for the same enum identity.

Every Struct declaration requires its own `input_rules` array, including `[]`
when empty. This applies to nested Structs and declarations in `defs`. Struct
rules reuse `InputRule`; their paths are relative to the declaring object and
run for each existing instance, including list elements and map values.
Diagnostics include concrete instance paths and indices. Unselected union
branches do not supply rules.

The existing predicate family also includes `{"kind":"present"}`,
`{"kind":"absent"}` and `{"kind":"equals","value":<literal>}`. These
predicates target values; map-key targets accept only string predicates.
`present` and `equals` fail on proven absence even for optional inputs.
Existing string predicates retain their omitted-optional behavior.

One evaluator checks the condition first: true evaluates the target predicate,
false skips it, and unknown retains a Pending obligation. Equality on proven
absence is false; negation preserves Pending. A known key with a pending
payload is present, but unknown parent membership stays Pending. Attempted
failures remain failures, including under negation. Pending produces neither a
finding nor an established pass.

In `validate` and LSP diagnostics, EveryWrite violations are errors. CreateOnly
violations are warnings with the core-rendered suffix
`(rejected if this resource is created)`. During planning, CreateOnly violations
are errors only for Create, replacement create, unissued ResumeCreate,
DeferredCreate and DeferredReplacement. Import, adoption, Update, Move and
Remove do not error on CreateOnly rules. The same evaluator verdict feeds both
stages; scope and write context determine the finding kind and severity.

EveryWrite update rules become active when their target or any guard changes,
including removal. Guard evidence comes from admitted desired inputs overlaid
with the exact patch, refreshed from resolved desired inputs at dispatch.
Unsent omissions at every depth and ignored inputs remain Pending. Both guards
and targets consume the same immutable stage input; neither reads observed state. Dispatch rejects a remaining unresolved
obligation.

Schema fingerprint encoding is **v13**. It includes each rule's condition and
literal payload, scope, target, code and predicate, plus Struct-local rules.
Saved-plan format remains 43; plans carrying older schema fingerprints require
replanning. Checked plans and pending input obligations are not serialized.

## Version 25

WIT package 0.2.0 of `carina:provider` introduced the `diagnostics` and
`protected-material` imports in every provider world. The host discards guest
stdout and stderr from metadata loading through teardown. Provider errors,
warnings, panic payloads, value diagnostics and HTTP traces use typed events
bound by the same host redaction kernel as returned provider errors.

Only long-lived AWS session credentials and GitHub tokens are registered.
Registration is idempotent by credential value and keeps older generations for
later redaction. Per-request signing fields are masked structurally by the host;
ordinary query values do not enter the credential inventory. Value origin is
advisory and cannot weaken host schema or secret classification.

The paired AWS credential/HTTP API described below is superseded by Version 30.
AWS providers enable the SDK's `aws` feature and implement `AwsSessionSource`.
Each source returns `AwsSessionMaterial::new(credentials)` with the complete AWS
SDK `Credentials` value. Registration reads its key, secret and token; the same
credentials are returned after acknowledgement, preserving expiry, account ID,
provider name and all feature/custom properties. Material Debug is opaque.
The public AWS credential/configuration entry points are `AwsSessionMaterial`,
`AwsSessionSource`, `AwsSessionFuture` and `AwsSdkParts`. Credential registration
and acknowledged snapshots stay internal; snapshots cannot be installed as
credentials providers or used to prepare unsigned requests.
`AwsSdkParts::new(source, diagnostics).apply(builder)` installs the HTTP client
and its registering credentials provider together on one AWS SDK config builder.
Each credentials lookup fetches the current generation, registers it before
returning signing credentials, and preserves its optional expiry. Registration
failure returns a typed credentials error. Later changes through AWS config APIs
remain under caller control; the SDK exposes neither paired component alone.

`CARINA_WASI_HTTP_TRACE=1` is a host-only option and is never forwarded to guests.
Each request the transport accepts emits one completed typed HTTP event,
including early transport failures. Both `send_request` and `send_unregistered`
take owned `Vec<u8>` bodies. An adapter wrapping a streaming SDK body type must
reject unbuffered or already-taken bodies before calling `send_unregistered`; it must never
send them as empty bodies (carina-rs/carina#4342). Rejected bodies do not enter
the transport and produce no HTTP event.
The default sink admits Debug/Trace only with that option; Error/Warn/Info remain
visible. Native calls and WASM exports share per-call event budgets, separate trace
quotas and a fixed host-authored suppression notice. Only the first panic per call
is exempt from count/rate limits, with a finite 256 KiB input cap.

Legacy `0.1.0` WIT providers are rejected with a typed incompatibility before
linking or executing guest code. Older packages require rebuilding the provider
against the current Carina protocol; newer packages require upgrading Carina.
For this protocol generation, both version numbers were 25. Providers built for
protocol 24 or earlier had to rebuild against the protocol-25 SDK.

## Version 24

Every present pattern is a specification with required `regex` and `mode` fields:

```json
{"regex":"abc", "mode":{"kind":"full"}}
```

Full matches the entire value using absolute boundaries internally. The regex
source remains exactly as authored. A substring exception requires a reason
containing visible text:

```json
{"regex":"abc", "mode":{"kind":"substring", "reason":"The upstream API explicitly permits surrounding text"}}
```

These specifications are required on String, Reference, and legacy Custom
schema records, including nested fields and provider configuration, and on
`matches`/`not_matches` input predicates. Bare strings, missing or unknown modes,
and substring reasons without visible text are rejected. Version 24 required
providers to rebuild against protocol 24 and removed the protocol-12 schema-only
migration admission window. WIT is unchanged: schema specifications travel inside JSON exports.

Version 24 advanced schema fingerprint encoding to v12 and saved-plan format
to 43, so older formats fail with the typed unsupported-format error before
schema-fingerprint verification.

## Version 23

Every resource schema requires an `input_rules` array, including `[]` when
no rules are declared. Each rule requires a `scope`, a typed `target`, a stable
lowercase dotted diagnostic `code`, and a tagged `predicate`. Current protocol-30
examples also include the required `condition`:

```json
{
  "scope": "create_only",
  "target": {"kind": "value", "path": "name"},
  "code": "s3.name.length",
  "condition": {"kind": "always"},
  "predicate": {"kind": "length", "value": {"min": 3, "max": 63}}
}
```

The scopes are `create_only` and `every_write`. Create-only rules participate in
Create, every replacement create half, deferred creates/replacements, and
ResumeCreate without a known identifier. Every-write rules additionally check
Update's desired resource. Issued resumes, reads, import/adoption, moves and
removals are excluded. Rules never inspect read-back, current, refresh or loaded
state values. Current validation and LSP diagnostics report known every-write
violations as errors and create-only violations as warnings, with
`(rejected if this resource is created)`. Pending inputs produce no finding.

For the string predicates introduced in version 23, a target is either
`{"kind":"value","path":"name"}` for a writable String-based leaf or `{"kind":"map_keys","path":"tags"}` for the keys of a
writable map with String-based keys. Paths are canonical dotted attributes or
struct fields without collection indices, wildcards or block aliases. Schema
admission checks the target type and inherited provider-populated mode.

Version 23 introduced `length`, `allowed_chars`, `first_char`, `last_char`,
`no_substring`, `no_prefix`, `forbidden_prefix`, `no_suffix`, `no_adjacent`,
`not_ipv4`, `matches`, and `not_matches`. A reserved tag-key declaration is:

```json
{
  "scope": "every_write",
  "target": {"kind": "map_keys", "path": "tags"},
  "code": "tags.reserved_prefix",
  "condition": {"kind": "always"},
  "predicate": {
    "kind": "forbidden_prefix",
    "value": {"prefix": "aws:", "ignore_ascii_case": true}
  }
}
```

ASCII case folding affects only ASCII letters. Character sets contain inclusive
Unicode scalar ranges as `{"ranges":[{"start":97,"end":122}]}`. Hosts validate
endpoints and canonicalize sets by sorting and coalescing ranges. Length counts
Unicode scalar values. Endpoint rules reject an empty string; allowed-character
and adjacency rules accept it. IPv4 form means four decimal octets in 0–255
with no leading zeroes on multi-digit octets. Regexes use the existing
schema-pattern dialect and are compiled once at schema admission.

Admission rejects unknown or provider-populated paths, incorrect target types,
duplicate target/code declarations, invalid diagnostic codes, empty
character sets or forbidden tokens, and missing or inverted length bounds.
Rules are conjunctive. String predicates exempt an absent optional input when
no value is sent; version-26 presence and equality predicates do not.
Schema attribute defaults are currently authoring metadata: the host does not
insert them into requests. Values materialized by normalization are checked.
Unknown desired inputs retain pending obligations, including on Updates; live
apply discharges them against resolved desired inputs and the exact provider
request, rejecting any obligation that remains unresolved.

Finalized plans expose only classified desired write sites. Predicate evaluation
requires an applicable rule bound to such a site; arbitrary strings and state
values cannot invoke it. Replacement checks see authored name inputs, including
pending prefix intent; final dispatch checks the generated concrete name.
Plan normalization and dispatch share the host default-tag merge, and authored
validation reuses that same merge before checking desired inputs. Diagnostics
name only the attribute, code and reason, including for secret values.

The semantic schema fingerprint includes each rule's scope, target and complete
predicate payload; protocol 26 also includes conditions and Struct rules, and
the current encoding is v13. Checked plans and pending obligations are not
serialized. Saved plans are re-admitted under the apply lock, and dispatch
discharges pending rules against resolved desired inputs and exact requests.

Version 23 introduced the required `input_rules`, `scope` and `target` fields.
For Carina v0.14.0, v0.14.1, v0.15.0, v0.16.0, v0.17.0, v0.18.0 and v0.19.0, the
version-28 requirements include explicit pattern modes, conditions, Struct rule
arrays, String/Int refinement layers, and typed error retryability. Older
providers are rejected before schema decoding. The v12 migration adapter has
been removed. The SDK's schema JSON export carries these input rules without
adding WIT functions or CRUD request fields; the diagnostic imports are
separate. AWS, AWSCC, and GitHub providers must rebuild against protocol 28 to
load in Carina v0.14.0, v0.14.1, v0.15.0, v0.16.0, v0.17.0, v0.18.0 and v0.19.0.
Carina v0.20.0 requires protocol 29 and WIT 0.4.0 (see Version 29), so AWS,
AWSCC, and GitHub providers must rebuild again to load in it.
Carina v0.21.0, v0.22.0, v0.23.0, v0.23.1, v0.24.0, v0.25.0, v0.26.0,
v0.27.0 and v0.28.0 require protocol 30 and WIT 0.5.0 (see Version 30), so AWS,
AWSCC, and GitHub providers built for protocol 29 or earlier must rebuild
again to load in them.

## Version 22

Protocol v22 adds an optional `length` field to the `map` attribute type, with
the same `[min, max]` shape and serde rules as the `list` type's `length`. An
unbounded endpoint is written as `null`, for example `[null, 10]` or `[2, null]`.
A missing `length` means the map has no entry-count bound.

Hosts enforce the bound during validation, planning, and LSP diagnostics, the
same way they enforce a list's item-count bound. The bound counts entries. Type
assignability does not compare collection count bounds for either lists or maps
(carina-rs/carina#4264).

`PROTOCOL_VERSION` and `MIN_SUPPORTED_PROTOCOL_VERSION` are both 22. A version-21
host would ignore the new field and silently drop the bound, so hosts and
providers must rebuild together.

Later within version 22, the Rust protocol types carry floats as
`FiniteF64`, whose only constructor rejects NaN and infinities
(carina-rs/carina#4257). This covers `Value::Float`, `PersistedValue::Float`,
normalization values, and float range bounds in schema records. The WIT
`float-val(f64)` layout and the JSON numbers are unchanged, and a finite float
always meant the same thing on the wire. Only receiving-side admission is
stricter: the host and SDK guest now reject a non-finite `float-val` or JSON
number with a typed decode error instead of letting it through. The SDK
already refused to encode non-finite floats, so a compliant provider never
sent one, and the protocol version stays 22. Providers must update their Rust
source when they move to this SDK revision.

## Version 21

Protocol v21 requires `assignability_edges` in `ProviderSchemaEnvelope`, including
an empty array when no edges are declared. Each entry has dotted `source` and
`sink` identities and declares a directional relation owned by that provider.
The SDK's `CarinaProvider::assignability_edges` method is required; return an
empty vector when the provider declares none.

The aggregate schema witness admits both endpoints only when its resource or
config schemas declare them as scalar String, Int, or Float identities with the
same scalar kind. Enum, Reference, and core built-in identities cannot be
endpoints. Self edges, duplicate edges, and cycles are rejected. Transitive
closure is computed separately per provider; paths never combine different
providers' declarations.

Assignment first checks structural identity. When identities differ, a provider
attribute uses its sink owner's edges. Type annotations and module boundaries
require a path declared by every owner of the sink identity. Edges permit the
identity conversion; the existing length and range checks still apply, and sink
validators still run on values during validation, planning, and apply.

Version 21 introduced this required edge array. Hosts and providers must rebuild
together; the current minimum is stated above, while released v0.13.1 requires
24. Protocol-12 metadata is rejected, including on read-only schema loading
paths.

## Version 20

Protocol v20 renames create, poll, and resume verdicts to state what is known
about the resource in the cloud. The WIT cases are `not-created`,
`identifier-reported`, `no-resource`, `unchanged`, `in-flight`, and `resent`
(where applicable); identifier-bearing records are `create-identified` and
`resume-identified`. A reported identifier does not establish resource existence:
read-back may find the resource, return not found, or fail. `unchanged` preserves
the previous continuation and any known identifier.

`not-created` is produced from an unissued attempt and means nothing was created:
no request left the provider, or the cloud rejected it without creating anything.
An unissued attempt has no reported identifier; a request may already have been
sent. `no-resource` means no cloud resource remains, even if one existed earlier.

This is a rename with revised failure messages. Verdict handling, state and
saved-plan tags, and state and plan versions are unchanged. Hosts and providers
had to use protocol v20 for that snapshot; earlier providers required a rebuild.

## Version 19

Protocol v19 replaces top-level deferred-name metadata with structural desired
value trees. `PROTOCOL_VERSION` and `MIN_SUPPORTED_PROTOCOL_VERSION` are both
19; providers built for earlier protocols must be rebuilt.

`normalize-desired` receives and returns `list<desired-resource>`. Each record
has an `id` and `attributes: list<tuple<string, desired-value>>`. The separate
`desired-value` WIT variant contains scalars, JSON-backed lists/maps, and
`deferred-val(u32)`. Ordinary `value` and `persisted-value` have no handle arm.
Concrete containers stay visible even when they contain opaque leaves, so a
normalizer can canonicalize known SANs and remove a known apex, add defaults
inside known replication rules, or trim a known alias DNS name beside a secret
or reference.

The host replaces every deferred core leaf with a per-call slot number. This
includes secrets, resource references, unknowns and other unresolved
expressions. A secret wrapping a complete container remains one opaque leaf;
its inner values are never exposed. Providers cannot inspect or fabricate
leaves through the SDK view. Every issued slot must occur **exactly once** in
the result, in its original resource and top-level attribute. Reordering within
that attribute is allowed; dropping, duplicating, inventing or moving a handle
across resources or attributes is an error. Resources correspond by list
position, including pending or duplicate ids. The returned count must match, and
each returned id must equal the id sent at that position.

Within normalization `list-val`/`map-val` JSON, a handle is the singleton object
`{"$carina_deferred": 0}` with an unsigned 32-bit slot. User object keys beginning
with `$` gain one leading `$`: a literal `$carina_deferred` key is transported as
`$$carina_deferred`. The decoder unescapes user keys once and does not reinterpret
the resulting literal map as a handle. Duplicate object/attribute keys and
malformed handle objects are rejected rather than silently collapsed.

This escaping and handle interpretation apply **only** to desired normalization
input/output. CRUD, configuration and persisted-state payloads/decoders remain
unchanged. Create/update still receive actual secret values: top-level secrets
use ordinary `secret-val`, and nested secrets use their operational JSON values.
The ordinary protocol value type cannot contain a normalization handle.

Core checks complete provider inputs after desired normalization, default-tag
merging and other host rewrites. `WireReady<T>` owns the input and its checked
wire projection; resources, data sources, final update patches and provider
configuration all use this constructor. Every attribute is checked, including
attributes a provider validator does not read. Durations must fit signed
64-bit integer seconds and floats must be finite. Update patches are checked
after substituting observed `ignore_changes` leaves. Current state continues
to use the separate persisted-state codec.

Native and WASM routes pass the same provider-input wire check. The WASM host
adapts the cached projection to WIT without another desired-value rejection policy.
Configuration is checked before provider semantic validation and initialization.
Wire failures are terminal diagnostics containing the resource or configuration,
attribute, nested path and conversion reason exactly once, without the value.
`ProviderWireError::conversion_error()` retains the typed conversion reason.

Native create validators use the infallible
`DesiredInputs::from_provider_ready(request.resource())`. Update receives current
state, directives and the checked patch, with no desired resource or validation
view, per #2559. Both routes expose desired update values only through that patch.
Normalization callers query `DesiredView::inputs()` or
`NativeDesiredNormalization::inputs()`. These views use protocol map key order;
there is no public raw-resource `DesiredInputs` constructor.

The host validates and decodes the entire result before writing any changes.
It restores original deferred values at their returned positions and preserves
resource identity and host metadata. Unchanged known leaves keep their original
core scalar metadata at the same path, reserving those originals before any
other matches. A moved leaf may reuse an unclaimed equal wire projection within
its top-level attribute only when the paths have the same keys in the same
positions; list index values may differ. Each original is consumed at most once.
Thus list reordering preserves nested enum kinds and sensitivity without moving
metadata between different fields. Renamed or edited known fields become plain
values unless they match an unchanged original at the same path.
Missing, duplicate, unknown, foreign or malformed handles, duplicate keys,
resource-id mismatches and resource-count mismatches produce typed
errors with resource/attribute/path context. Conversion errors preserve their
typed source chains; secret payloads are never included in diagnostics.

## Version 18

Protocol v18 adds string-valued reference schema leaves and the initialized
provider's `resolve-references` export. Requests carry a structured type
identity and raw string; positional outcomes are a resolved canonical string,
NotFound, or a typed reference-resolution failure. The current failure variants
and their retryability classes are described in [Version 28](#version-28).
Core rejects batch length mismatches and empty resolved values for every
provider, native or WASM. Guests
validate their canonical value shapes. Reference validation remains offline;
resolution runs only when preparing a planning comparison.

The v18 development snapshot set both protocol constants to 18 and rejected
older providers before schema or WIT decoding. Providers had to use the
SDK-owned bindings for the updated WIT world.

## Version 17

Protocol v17 adds a required `elements` field to every list schema JSON record.
Its closed values are `allow_duplicates` and `unique`; neither decoding nor
encoding may omit the field. The core API exposes the same policy as
`ListElements::{AllowDuplicates, Unique}` and requires callers of
`AttributeType::refined_list(element_type, ordered, length, elements)` to choose
explicitly. The `list` and `unordered_list` constructors allow duplicates.

The shared schema validator checks uniqueness for authored desired values and
provider configuration, including collect-all diagnostics and purpose-aware
value fitting. Comparison uses canonical values, including resolved enum API
values, so bare identifiers, qualified identifiers, and accepted enum aliases
compare equally. Integer versus float spellings and struct block aliases versus
canonical field keys remain distinct because canonicalization preserves them.
Nested unordered lists inside an element compare in order.

Elements containing secrets or unresolved values are excluded from duplicate
comparison; known public elements in the same list are still checked.
Environment values participate unless wrapped in `secret(env('NAME'))`.
A secret wrapping the whole list is also excluded. Read-side values (provider
read-back and persisted state) and wait-condition right-hand sides are not
checked for uniqueness.
List length constraints remain enforced in every case. Duplicate errors carry
the value, duplicate index, first index, and attribute context through CLI and
LSP diagnostics. Semantic schema fingerprints use encoding v8 to include this
constraint.

The v17 development snapshot set `PROTOCOL_VERSION` and
`MIN_SUPPORTED_PROTOCOL_VERSION` to 17. A v17 host rejected v16 providers before
decoding schemas and required providers to rebuild against that core/SDK.
The WIT world was unchanged in v17.

## Version 16

The historical v16 development snapshot made declared anonymous identity a
closed schema mode and changed its address semantics. That snapshot set both
protocol constants to 16 and rejected v15 providers before schema decoding.
This was required because the v15 top-level `identity` boolean
meant “add this value to the configured create-only hash inputs” and earlier
providers could set it on mutable attributes. Interpreting that boolean with
v16 semantics would silently change addresses or produce a misleading schema
decode error.

Every top-level `AttributeSchema` and nested `StructField` schema JSON record
now carries a required `identity` value from the closed enum `none`, `required`,
or `when_present`; the field has no serde default. Nested fields also carry the
required `create_only` boolean introduced with nested identity. The host
rebuilds decoded records through the same input-mode and create-only builders
used by native schemas. Both identity modes require create-only scalar or enum
leaves. Identity is rejected on provider-populated values, on a collection or
struct value itself, below lists, maps, or unions, and below a
provider-populated ancestor. `when_present` is additionally valid only for
optional input. These declarations participate in semantic schema fingerprint
encoding v7.

For anonymous resources, one or more declared identity paths select the
identity-only address encoding; other create-only values are excluded. If no
identity path is declared, the host retains the create-only fallback. Nested
paths are represented as typed attribute/struct-field segments in the host and
are never transported as a dotted string. A `required` identity must be
written, even when its schema input is optional. An omitted `when_present`
identity instead contributes a dedicated typed absence value. Once written,
either mode has the same rules: a stable written value or authored expression
is required at plan time. Written values are schema-canonicalized. References
and composite expressions whose leaves are references or literals are hashed
by their deterministic authored spelling, and generated names hash their
authored prefix as a separate typed value. A written `Unknown` or
`Unavailable` value, placeholder, secret, or expression containing such a leaf
is incomplete identity rather than absence; the user can give the resource a
name with `let` when no stable identity material exists.

The declared-identity hash encoding is typed and length-prefixed. It contains
the length-prefixed domain `carina-anonymous-identity-v1`; the sorted
provider-identity entry count and each length-prefixed key and value; then the
identity-path count. Each path has its segment count followed by segments
tagged `0` for an attribute or `1` for a struct field and a length-prefixed
name. Its value then has a kind tag: `0` for `Written`, `1` for
`ReferenceExpression`, `2` for `Prefix`, `3` for `PrefixExpression`, or `4`
for `Absent`. Tags 0 through 3 retain their existing spelling payload; tag 4
has no payload. Counts and lengths are unsigned 64-bit little-endian integers.
The address suffix is the first 32 bits of the SHA-256 digest, interpreted in
big-endian byte order. Consequently absence cannot collide with any written
value, including the empty string.

During anonymous-address reconciliation, an absent desired `when_present`
identity matches only a candidate state row whose corresponding attribute or
field is also absent. It does not match an empty string or any other written
value. This lets migration to the declared-identity address select the same
real-world object without conflating omission with an unresolved value.

Nested create-only leaves in an unordered list are compared as a multiset,
independent of element order and mutable sibling fields. Reordering alone is
not a create-only change. Adding an element with an authored create-only leaf
is a create-only change and therefore replaces the resource.

The WIT world is unchanged in v16; the incompatible representation is in the
schema JSON records. These requirements remain in protocol v21.

## Version 15

Protocol v15 separates an asynchronous mutation from its post-mutation
read-back. Create and resume continuations carry a single `create-progress`
variant: `operating(option<string>)` while the mutation is in progress, or
`reading-back(string)` once the mutation completed and its identifier is
required. `pending-create` and `resume-pending` have no separate identifier or
phase, so read-back without an identifier cannot be represented on the wire.
Update uses `pending-update` with a `pending-phase` of `operation` or
`read-back`; its request always supplies the identifier. These continuations
share the phase-less `pending-operation` record for the token and poll interval.
`poll-create`, `resume-create`, and `poll-update` receive a `poll-request`
whose `finality` is `continue` or `final-attempt`.

The guest SDK requires create and update tokens to implement `PhasedToken`.
Identifier-bearing `IssuedCreate` and `ResumedCreate` handles derive both
`pending` and `preserve` progress from the token's phase. Identifier-less
create handles take `T::Operation`, the associated operation-phase payload;
unissued poll and resume arms carry that payload directly. `from_operation`
wraps it infallibly, while only SDK dispatch uses `into_operation` to narrow a
decoded host token. `PhasedToken::phase()` derives its default from the borrowed
`operation()` view (`Some` for operation, `None` for read-back), avoiding a
separate phase match in provider implementations.
Update continuations use `Pending::new(token, poll_after_secs)` and compute
`Pending::phase()` from the token, without storing a separate mutable phase.
The SDK does not serialize `Pending<T>` itself; guest glue serializes its token
into the protocol's pending record.

Guest decoding keeps the host's `create-progress` variant intact through
create poll and resume dispatch. Phase validation rejects only the backward
pairing: host progress is `reading-back`, but the token is in operation phase.
Create poll and resume return `unchanged` for that pairing, preserving the
previous host continuation; update decoding rejects the same backward pairing.
Operation progress with a read-back token is accepted when an identifier is
available. The guest receives the identifier-bearing handle, and its next
pending or preserved result reports read-back progress from the token.
An identifier-less read-back token is permanently invalid: dispatch returns
terminal `not-created` with code `READ_BACK_WITHOUT_IDENTIFIER` before calling
the provider. These SDK guarantees use the existing WIT variants and do not
change the protocol version.

The host starts the operation's existing deadline before the initial call.
The read-back deadline starts only when the first `read-back` pending result
arrives and is the earlier of that time plus the resource's read-back budget
and the operation deadline. The schema may set a typed, non-zero
`operation_config.read_back.timeout_secs`; otherwise the host uses two
minutes. The read-back budget is clipped to the operation budget in effect,
including any resource-specific override; it never extends that budget.
Poll delays remain clamped to 1–300 seconds against the
active deadline.

At the active deadline the host sends exactly one `final-attempt`. The phase of
the continuation that receives that request determines the result of another
pending response. A final attempt sent to an `operation` continuation may
return pending in either phase; the host reports that the operation exceeded
its budget. For create, the host preserves the returned continuation and any
known identifier. For update, it preserves the pre-update state row, which the
next plan refreshes from the cloud. A final attempt sent to a `read-back`
continuation must finish with success, partial success, or an error; pending in
either phase is a protocol violation.
Returning from `read-back` to `operation` at any point is also a protocol
violation. Providers should return partial success when the mutation is known
to have completed but the final read still lacks attributes. Core records the
partial-read marker, publishes returned attributes while keeping only the
reported missing attributes unknown, and retries the read on the next apply or
refresh.

`resume-create` receives the same `poll-request` finality as `poll-create`; the
host never fabricates the `sent` values that are absent from a persisted
`resume-pending`. Persisted state retains the resume token and identifier, but
not scheduling metadata. The current host sends `operating` with the persisted
optional identifier on the first resume call. This placeholder is not evidence
of a phase regression: a saved read-back token with an identifier can resume
directly into read-back, including from a fresh provider instance. A returned
pending or preserved result establishes the phase used by subsequent polls.
Delete continuations use the phase-less `pending-delete` record because delete
has no post-apply read-back phase.

`OperationConfig.read_back` participates in semantic schema fingerprint
encoding v6. Provider protocol and minimum supported protocol are both 15;
v14 providers are rejected because they cannot receive poll finality or
distinguish operation pending from read-back pending.

## Version 14

Protocol v14 adds the `carina-provider-aws` world for AWS-kind providers. It
imports both `wasi:http/outgoing-handler` and the new `aws-credentials`
interface, then exports the same provider interface as the existing worlds.

The `aws-credentials` interface defines an `aws-credentials` record containing
`access-key-id`, `secret-access-key`, an optional `session-token`, and an
optional `expires-at` Unix timestamp in seconds. Its `aws-credential-error`
variant distinguishes `not-found(string)` from `provider-failed(string)`, and
`current-credentials` returns either the current record or one of those typed,
host-rendered errors. The host owns default-chain lookup, caching, and refresh;
credential secrets do not cross the component boundary except through this
typed call.

An AWS-kind runtime load must import `aws-credentials`. GitHub-kind and
untrusted runtime loads must not import it, so changing only the trust kind
cannot give a non-AWS component access to credentials. Schema-only loading
links the interface without resolving credentials, while an attempted call
during schema loading fails with `provider-failed`.

AWS credential environment variables are no longer passed to AWS guests.
Cloud metadata addresses are also withheld from guest networking, preventing
guest access to ECS or EC2 metadata credentials. The host may still use those
environment variables, profiles, SSO, ECS, or EC2 metadata as part of its own
AWS SDK credential chain.

Hosts and providers must both use protocol v14. The minimum supported protocol
version is 14.

## Version 13

Protocol v13 makes initialized reference scope, provider-declared reference
forms, and recoverable create failures explicit transport data.

Version 13 introduced top-level deferred-name metadata for `normalize-desired`.
Version 19 replaces that record shape with structural, exactly-once handles;
the old deferred-name boundary is no longer accepted.

`initialize` now returns an `initialize-result` containing a closed
`reference-scope`: either the provider instance's `partition`, `region`, and
`account`, or `unavailable`. The scope belongs to the initialized instance, so
two named instances of one provider kind may report different values.

The `schemas` JSON is now a provider-schema envelope containing `resources`
and `reference_forms`. Reference forms are a sorted list of `{identity, form}`
records on the wire and a map in validated Rust witnesses. The `identity` is
the same dotted string used by attribute-type identities and follows the same
decode path. A form is currently the closed `template` variant, whose `long`
value must contain `{name}` exactly once and may otherwise contain only
`{partition}`, `{region}`, and `{account}` placeholders. Stray braces and
unknown placeholders fail typed validation.

At comparison time, `{name}` is the unqualified reference form and denotes one
bare segment containing neither `:` nor `/`. Only such a bare value is expanded
through `long`. A value containing `:` or `/` is already a qualified or path
form, so it compares exactly as written and never compares equal to a bare name
through reference-form expansion.

The host admits resources, provider config, and forms as one provider-wide
witness. Every form identity must be declared by that provider as a refined
String; duplicate records, dangling identities, Int identities, and Enum
identities are rejected while decoding. The registry retains one table per
schema owner rather than one global identity table. Owner forms also contribute
to semantic schema fingerprint encoding v5.

Every resource schema JSON record also carries the required boolean
`default_prevent_destroy`. Providers use it for resource kinds whose deletion
is intrinsically dangerous. There is no serde default: a provider that omits
the field fails to load instead of silently disabling protection. This is a
JSON schema-record change only; the WIT world and protocol version remain 13.

State format 20 adds `create_outcome_unknown`, a token-less current instance
containing the create's UTC `started_at` timestamp and any recorded issued names.
Before sending an initial create to the provider, the executor adds this record
to its cumulative result and waits for acknowledgement that state containing
the matching row was written. A row left after termination can therefore mean
that the create was recorded but never sent, or that its outcome is unknown.
Plan, apply, and destroy block on the row. Refresh carries it forward unchanged
without a provider read. Recovery is explicit: an `import` block followed by
`carina apply` replaces it when the resource exists, while `carina state forget`
clears only the current instance after the
operator confirms the resource is absent; any deposed generations remain
tracked for deletion.

State format 21 stores `prevent_destroy` as a tri-state directive.
Unspecified state rows inherit
the resource schema default; an explicit false is the only persisted opt-out.

Saved-plan format 31 persists authored `ignore_changes` paths for schema-time
re-resolution. Format 30 was never emitted; provider protocol v13 uses format
32.

Saved-plan format 32 records the `reference-scope` of every loaded provider
instance next to its provider artifact evidence. Saved-plan apply initializes
those same provider instances and refuses a missing or different scope before
drift reads, secret evaluation, or provider effects. The evidence is keyed by
provider instance, not provider kind, so named instances in different regions
or accounts remain distinct. The format also records an outcome-unknown marker
and its `started_at` timestamp, never an identifier or continuation token.
Apply reloads that marker under the state lock and rejects any lifecycle or
timestamp change before provider effects run.

Saved-plan format 33 adds typed keyed-list release effects. Saved-plan format
34 adds the structural `IntegerArithmetic` deferred value so an Int expression
whose operands become known during apply is preserved without lowering to a
builtin or string. Older plans are rejected with the standard replan guidance;
the state format is unchanged.

Saved-plan format 35 stores the same tri-state directive shape and the exact
state-only directive change set shown during planning. The set contains only
desired resources that have no managed mutation in the execution plan; a
resource handled by create, update, replace, move, or another mutating effect
persists its directives through normal state writeback instead. Each entry
carries the full routed resource ID and typed per-field `from`/`to` values.
Saved-plan apply recomputes the set against locked state and compares those
typed identities and values, refusing a mismatch with re-plan guidance before
provider effects run. Format 34 plans cannot distinguish explicit false from
an unspecified value and must be regenerated.

Saved-plan format 36 adds typed deferred-for templates and stage-specific
placeholder values. Deferred template attributes are serialized only through
their `template_resource`. Older plans are rejected with the same replan
guidance; the state format remains unchanged.

Saved-plan format 37 requires `file` (a relative path or null) and `line` on
each deferred-for template so apply-time failures retain their source location.
Absolute diagnostic paths are not persisted. Format 36 and older plans must
be regenerated; there is no saved-plan backward compatibility.

Saved-plan format 39 supersedes main format 38 and retains its resolved
lifecycle directives and per-element loop expressions. It stores complete
resolved dependency addresses and
graph-projected managed-row destroy dependencies.
Deferred effects carry compiled dependency templates; live module handles are
consumed before saved compositions are encoded. Older plans must be regenerated
with `carina plan --out`.

Saved-plan format 40 adds the required canonical source identity to format 39.
The source locator is stored as an absolute path without resolving its symlinks,
so apply can reload the source from another working directory and reject
symlinks retargeted since planning. Format 39 and older plans must be regenerated.

Saved-plan format 41 represents `secret(...)` only with a typed `Secret` node.
Format 40 plans from v0.11.0 may contain ordinary `FunctionCall` nodes named
`secret`. Format 40 and older plans fail the version gate before payload
decoding and must be regenerated with `carina plan --out`.

Saved-plan format 42 introduced replacement history (`previous_attributes`) and
create-first dependency requirements (`required_by`, `required_children`). These
are requests: loading a plan revalidates replacement order against the target's
schema. `replacement_inputs` retains each old instance's snapshot by full resource
address, generation and provider identifier. At that version, it also retained
prepared replacement names independently of display metadata; format 51 removes
that naming metadata. Format 42 and older plans fail the
version gate before payload decoding and must be regenerated with `carina plan --out`.

State format 22 separates authored `explicit` fields from unconfirmed
`pending_removals`, stored as field paths without list indices. Reading v21
replaces every `whole-value` authoring node with `leaf` and moves its prefixed
pending paths into `pending_removals`. The conversion keeps lineage and serial
and does not change the saved-plan format (53), so a current-format plan made
against v21 state can still apply after conversion.

State format 23 records prefix-generated names sent by an in-flight create in
`envelope.issued_names` and by an outcome-unknown create in `issued_names`, using
the persisted-attribute encoding. Both failed and cancelled creates retain the
names from the prepared request. Outcome-unknown recovery hints show recorded
names with their attribute keys and redact secret values. Prefix
reconciliation reuses a recorded name only while its recorded prefix matches
the configured prefix. A missing record in v21, v22, or v23 state remains explicitly
not recorded, so a resend retains the earlier name-generation behavior and an
outcome-unknown recovery hint retains its earlier text. This does not change
the saved-plan format or provider protocol.

The same state format 23 records a per-edge dependency kind (`Value`,
`OrderOnlyThroughWait`, or `NotRecorded`) in current and deposed
`dependency_bindings`. Reading v21/v22 upgrades these edges to `NotRecorded`;
v23 entries without a kind also decode as `NotRecorded`. Unknown kind strings
are rejected, and current writes always include a kind. Persisted
`directives.depends_on` and saved plans retain addresses only. A live apply
records graph-derived kinds, and `carina state refresh` rewrites them even
without remote drift. A no-op apply writes nothing and does not migrate state.

State format 21 stores current and deposed dependencies and persisted
`depends_on` directives as complete managed resource addresses. Full-state reads
accept v21 through v23 and upgrade older readable versions on read; see [State format upgrades](../site/src/content/guides/state-management.md#state-format-upgrades)
for rewriting older state. Saved plans from earlier formats must be regenerated.
Exports-only reads check `exports_version` without inspecting the state body
version, so v17 and later bodies, including future versions, remain readable
when their exports encoding is supported. Exports-only reads always require
`exports_version`.

Create, poll, and resume verdicts gain an `in-flight` arm. It carries the new
continuation together with the error that stopped the current step. The host
validates and preserves that continuation through the same typestate path as
an ordinary `pending` result, including any identifier learned during the
call. Provider-facing SDK handles use `preserve`; `unchanged` remains a wire
classification used by guest glue when it cannot decode the request or token
and therefore has no newer continuation.

Hosts and providers must both use protocol v13. The minimum supported protocol
version is 13. Rejecting v12 at provider load is intentional because v12 has no
way to carry either initialized scope or an error-bearing replacement
continuation.

## Version 12

Protocol v12 adds the required `write_only` boolean to every nested
`StructField` in schema JSON. It has no serde default: schema JSON emitted by
an older provider fails to decode instead of silently treating an
unobservable nested member as readable. Host conversions carry the field into
the core schema, where write-only members are incompatible with read-only
(provider-populated) members but may be either required or optional. The WIT
world does not change.

The host rejects schema JSON at decode time when any of these combinations
would make nested write-only provenance ambiguous or contradictory:

- a top-level `write_only` attribute also contains write-only members;
- a union member contains write-only members; or
- one nested field is both `read_only` and `write_only`.

The host uses nested write-only typing both to reassert the containing
top-level attribute during an otherwise necessary update and to compare the
unobservable leaves against accepted-request provenance. State format v22
requires that typed per-instance leaf record on applied and missing-identifier rows.

Version 12 hosts and providers required an exact v12 match. Rejecting v11 at
provider load was intentional: either direction of host/provider skew would
otherwise discard the nested `write_only` marker and silently restore the
non-converging and incomplete-update behavior.

## Version 11

In protocol v11 an update patch op is a sum type, so its shape enforces its own
invariants. WIT `patch-op` is a variant:

- `add`, `replace` and `reassert` carry a `patch-value { key, value }`.
- `remove` carries only the key.

The `patch-op-kind` enum and the optional `value` field are removed. As a
result, an op that sends a value can no longer omit it, and a removal can no
longer carry one. Core and protocol `PatchOp` have the same four variants, with
`key()` and `sent_value()` accessors.

`reassert` is a desired, updatable write-only key: write-only in the schema and
not create-only. Core re-sends it because the backend cannot read it back. It
is never a user change. Core emits it only when another key already causes an
Update, so a difference in write-only values alone still plans no Update.

`UpdateRequest` cannot be built without the managed resource schema. An update
whose resource has no registered managed schema fails provider preparation
before the provider is called. The host records `reassert` keys as sent in the
accepted-request provenance, and state writeback treats them like `replace`.

Nested `writeOnlyProperties` are not represented yet; see carina#3984.

Hosts and providers must both use protocol v11. The minimum supported protocol
version is 11.

## Version 10

Protocol v10's SDK and native core adapters make create recovery an explicit
typestate protocol. Initial create, poll, and resume calls receive different,
opaque attempt handles. Once a provider calls `issued`, that handle has been
consumed and the remaining API cannot report `not-created`. That verdict means
nothing was created: no request left the provider, or the cloud rejected it
without creating anything. An unissued attempt has no reported identifier; it
may already have sent a request.
There is deliberately no `From<ProviderError>` into an SDK or core create
verdict, so provider code must classify every failure as `not-created`, `identifier-reported`,
`no-resource`, `unchanged`, or still pending. The protocol crate itself contains
only plain wire records and enums; it does not claim those typestate guarantees.

Create steps carry a redacted `PendingToken`, an optional non-empty provider
identifier, and `Sent`, which names the top-level attributes actually sent in
the accepted request. `Sent::Only` must be a subset of the checked create
request. A provider can canonicalize an issued identifier only while finishing
the create. Polling and resumption cannot drop an issued identifier or change
the accepted request's `Sent` set.

The driver keeps provider verdicts separate from call failures and returns the
last pending record on poll failure or budget exhaustion. WIT adds
`poll-create` and `resume-create` steps and verdicts. A guest-side request or
token decode failure is `unchanged`, so upgrading a provider cannot erase a
continuation it no longer understands. The original v10 guest-side encoding
failures were classified by call phase and by what the provider established: an initial
unissued pending token is `not-created`; an initial issued pending token is
`identifier-reported` with a failed read; a pending-token failure during either an issued
or unissued poll is `unchanged`, preserving the previous continuation; and a
pending-token failure during resume is likewise `unchanged`, preserving the
starting envelope. If the attributes of a successful or partially successful
result cannot be encoded, the result is `identifier-reported` with a failed read because
the provider already reported its identifier. The SDK's JSON-RPC/native-binary
transport has been removed; v10 providers use the component-model export.
Current initial-create encoding failures are classified from host-recorded
egress; an unissued attempt alone does not establish `not-created`.

State format 15 stores managed current instances as one tagged value:
`none`, `applied`, `create_in_flight`, or `missing_identifier`. An in-flight
instance contains its opaque envelope and the UTC `started_at` timestamp, and
cannot simultaneously contain applied attributes or an applied identifier.
An unfinished create is
planned as token-free `ResumeCreate`; the token is joined from locked state
immediately before dispatch. Only a terminal provider verdict may clear that
row.

Saved-plan format 21 records the address and in-flight marker, never the
provider token. Apply reloads the envelope from locked state and rejects the
saved plan if any address changed in-flight status in either direction.

Saved-plan format 23 binds every managed-resource and data-source type
referenced by the plan to the provider schema used during planning. Each entry
is either `Present`, with the schema's canonical semantic fingerprint (encoded
as `{"present":"..."}`), or `Absent` (encoded as `"absent"`) when a
state-only type is no longer exposed by the provider. Apply captures the plan's
complete type inventory before locked-state reload consumes its current-state
snapshots, then compares the saved entries with the schemas exposed by the
current provider binary. A changed presence or fingerprint rejects the saved
plan before normalizer construction, secret evaluation, or CRUD-capable
provider construction.

Saved-plan format 24 removes `target_schema_kind` from serialized
`Effect::Wait` values. Wait targets are always managed resources, so their
schema kind is always `Resource`; data sources are rejected as wait targets
(carina#3916).

Saved-plan format 25 persists exactly one typed phase-2 outcome for every
configured data source: either its read state, its apply-time deferral reasons,
or a structured-plan-error blocker. Apply validates that this outcome set
matches the saved plan's data-source set exactly and restores it directly; it
does not reclassify reads from a partial dependency view. Read state lives only
in this outcome field; `current_states` contains managed resources only, so
secret verification cannot observe a second, divergent copy (carina#3993).

Saved-plan format 26 records the artifact loaded for every provider kind.
Built-in providers are recorded as `built_in`; WASM providers record the SHA256
of the exact bytes handed to the loader and, for lock-installed artifacts, the
lock-resolved source and resolved version, revision SHA, or registry revision
and version.
`file://` artifacts record only their SHA256. This identity is minted only from
the resolver's verified load. Apply compares the saved identities with the
artifacts actually loaded before normalizer construction, secret evaluation,
or provider effects, and providers execute from that same single load. The
user-authored version constraint and download coordinates (release tag, asset
id, and artifact id) are not part of the identity because the SHA256 already
pins the exact bytes. Apply fails with re-plan guidance on any difference, and
older saved-plan formats are rejected (carina#4045).

Hosts and providers must both use protocol v10. The minimum supported protocol
version is 10.

## Version 9

Protocol v9 separates successful create and update observations from generic
read state. Create outcomes now carry `applied-state`, and update outcomes carry
`applied-persisted-state`. Both records require a non-empty `identifier` and do
not have an `exists` flag. Managed `read` also requires a non-empty identifier
input and returns `read-outcome`: `not-found`, or `found(applied-state)`. Thus an
existing read observation cannot cross either the process or WIT boundary
without a provider identifier. Generic `state`/`persisted-state` remain in the
data-source, normalization, and hydration APIs; the WASM host applies only
normalizer-returned attributes and preserves host-owned existence and
identifier metadata.

The JSON-RPC/process representations retain a resource `id` so read and
mutation outcomes remain self-describing. WIT omits that field: the guest SDK
drops the protocol-side `id` while encoding each outcome, and the WASM host
reconstructs it from the request resource ID while decoding the result. Both
the protocol `AppliedIdentifier` decoder and the host WIT decoder reject an
empty string.

This change prevents new invalid mutation outcomes; it does not infer or repair
provider identifiers in legacy managed rows. Once configuration is parsed, the
state load boundary removes pre-#3181 data-source artifacts only when their
complete address matches a typed `read` declaration and the historical row has
no provider identifier. Address alone never removes an identifier-bearing
managed orphan, and identifier absence alone never classifies a row as a data
source. An identifier-less managed row that
reaches ordinary resource planning or destroy is retained as an explicit
invalid condition instead of being treated as absent. A matching `removed`
block is the explicit exception: it abandons the broken row without a provider
mutation. Recover a current instance by applying that block, then adding an
`import` block with the real provider identifier to restore management. Import
IDs are validated as non-empty during planning. If the provider's subsequent
import read cannot produce a non-empty identifier, that read fails at the
provider-response boundary and no row is written; it is not reported later as
corruption of the saved state.

The pre-#3181 data-source cleanup requires both the identifier-less legacy row
shape and a matching typed `read` declaration. If that declaration has already
been removed, its legacy row is indistinguishable from a managed orphan, so
planning hard-fails on the missing identifier. Add and apply a matching
`removed` block to discard that legacy row.

A deposed generation with an empty identifier cannot be imported. Applying a
matching `removed` block explicitly abandons that generation from state, and
the plan displays its deposed key under the resource's Remove effect. If the
row also has a healthy current instance, the diagnostic additionally directs
the operator to import that current identifier after removal so it remains
managed.

A deposed generation that is the same provider object as the current object of
any state row is forgotten without a provider delete, because that row keeps
recording the object. Two objects are the same when provider, resource type,
provider instance and identifier are equal. The plan records the generation with
the existing abandoned-generation entry and shows it as removed from state.

Before a saved plan is applied, its deletes and forgotten generations are
compared with the locked state. Apply stops before any provider call unless the
row of each object to delete (or the source row of its move) still records that
object. It also stops when a deposed generation to delete or forget is no longer
recorded, when another row now holds a deposed object to delete, when a
generation to forget has no row left that holds its object, or when the plan
imports an object that it also deletes. The plan must then be created again.
This includes a saved plan that was already applied in part: once a delete or
the create of a create-before-destroy replacement has changed what those rows
record, the same plan is refused. Saved-plan and state formats
are unchanged.

The only legitimate persisted managed row without a current identifier is an
empty deposed-only shell: it has no current attributes, binding, or other
current-instance metadata, but retains historical generations awaiting delete.
Data-source results are transient and are not written to managed-resource rows.

Saved-plan format 20 explicitly tags each current-state entry as managed or
data-source state and tags every managed row as absent, present, or missing its
identifier. Present rows are reclassified from their serialized state during
decode, so the stored tag cannot bypass provider-identifier validation. The
format also records validated mutation identifiers directly and records the key
(but not the known-invalid empty identifier) of every malformed deposed
generation explicitly abandoned by a `removed` block. Format 19 and older plans
are rejected with re-plan guidance.

Protocol v9 required a v9 host and provider. It is no longer accepted by a v10
host.
