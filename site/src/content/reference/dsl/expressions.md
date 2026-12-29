---
title: Expressions
description: For loops, if/else conditionals, let bindings, wait, pipe and compose operators, and function definitions in the Carina DSL.
---

Expressions in the Carina DSL normally produce values. They can appear as
attribute values, function arguments, or in any context where a value is
expected. `secret()` have a narrower authored-position rule:
they must be the complete resource attribute value or a literal map/struct field
value along that attribute's literal path. Inside a list element, only write-only
fields accept it.
A provider call, such as `secret(aws.kms.decrypt('...'))`, must be the whole payload of `secret()`. It cannot be interpolated or combined with another expression. A bare `decrypt()` call is rejected; `decrypt` is a reserved name. See the
[security function reference](/reference/dsl/built-in-functions/#secret).
Resource and module declarations instead produce structural
handles. A module output can preserve a resource handle; select a resource
attribute from that output before using it as a value.

## For Expression

The `for` expression iterates over a list or map to create multiple resources, data-source reads, or module instances. The body must end in a resource, a `read`, or a module call.

The iterable is a list literal, a binding, a function call, or a parenthesized expression; an inline map literal must be parenthesized (`for k, v in ({ a = 1 }) { ... }`). Use `_` for a loop variable you do not need.

### Iterating Over a List

```crn
let vpcs = for env in ['dev', 'stg'] {
  awscc.ec2.Vpc {
    cidr_block = '10.0.0.0/16'

    tags = {
      Name        = "vpc-${env}"
      Environment = env
    }
  }
}
```

A `let`-bound simple list loop uses distinct, public String values as keys: the example creates `vpcs.dev` and `vpcs.stg`, accessed as `vpcs['dev'].vpc_id`. Positions never determine these addresses. Reordering preserves them; insertion and removal affect only the corresponding keys. Anonymous loops retain their existing schema-derived identity rules.

Non-String concrete elements (including enums), duplicate Strings and diagnostic-sensitive Strings are rejected. Proven non-String element types are rejected even for empty typed lists; String-based refinements are eligible. Unresolved type names are checked when values become available. Key-admission errors identify safe types or element ordinals without printing their values. Use public Strings or `(i, x)` instead. Neither loop form may read a secret-authored attribute or a node containing one; move the public iterable into a `let`.

String keys that do not round-trip through state address canonicalization and decomposition are also rejected. Use `(i, x)` for those elements. This restriction is lifted automatically when [carina#4552](https://github.com/carina-rs/carina/issues/4552) fixes key escaping; map-loop keys keep their existing behavior.

A partial simple list is recorded as deferred. Planning retries plan-time references, but rejects members known to require apply. A wholly pending collection may expand after its producer applies; unknown members then fail expansion. Newly deferred `read` and module-call bodies are rejected with the indexed-form alternative. Deferred keyed child lookup remains unsupported. Managed resource loops whose pending members are only module arguments expand after argument substitution, so their String-keyed children can be referenced inside the module and appear within its plan group.

A loop binding is a structural handle: bare `length(vpcs)` and value exports are invalid. Select an instance attribute or author an explicit value collection. Numeric subscripts on simple list loops receive a diagnostic explaining String subscripts and indexed iteration.

Outside function bodies and parameter defaults, map and `let`-bound simple list loops also accept dot spelling for identifier keys: `vpcs.dev.vpc_id` means `vpcs['dev'].vpc_id`. The key must match `[A-Za-z][A-Za-z0-9_]*`; other keys require String subscripts. Indexed loops require integer subscripts and reject every dot field, including `.0`.

This changes old simple-list addresses from indices to keys. Use explicit `moved` blocks; there is no automatic migration. See [Migrating index-addressed list loops](/guides/state-management/#migrating-index-addressed-list-loops), including deferred children, and regenerate saved plans.

### Indexed Iteration

Use `(index, value)` to opt into index addresses such as `vpcs[0]`. This form also accepts non-String elements and duplicate Strings:

```crn
let vpcs = for (i, env) in ['dev', 'stg'] {
  awscc.ec2.Vpc {
    cidr_block = cidr_subnet('10.0.0.0/8', 8, i)

    tags = {
      Name        = "for-list-test-${env}"
      Environment = env
    }
  }
}
```

### Iterating Over a Map

Use `key, value` to iterate over map entries:

```crn
let cidrs = {
  dev = '10.0.0.0/16'
  stg = '10.1.0.0/16'
}

let vpcs = for name, cidr in cidrs {
  awscc.ec2.Vpc {
    cidr_block = cidr

    tags = {
      Name        = "vpc-${name}"
      Environment = name
    }
  }
}
```

Map loops keep their existing key addresses. Their instance attributes use String subscripts or dot spelling for identifier keys.

### Local Bindings in For Body

`let` bindings can be used inside a `for` body to compute intermediate values:

```crn
let networks = for name, cidr in cidrs {
  let subnet_bits = 8

  network {
    cidr_block  = cidr
    subnet_cidr = cidr_subnet(cidr, subnet_bits, 1)
    az          = 'ap-northeast-1a'
  }
}
```

### For with Module Calls

`for` works with module calls to create multiple instances of a module. See [Modules: Modules with For Expressions](/reference/dsl/modules/#modules-with-for-expressions) for a full example.

## If Expression

The `if` expression conditionally produces a resource or value. Its condition must be a `Bool` known without reading runtime resource attributes. Literal and other fully static conditions are evaluated immediately. In a module template, a `Bool` module argument—or a pure user-defined function of module arguments—is selected separately for each module instance.

### Conditional Resource Creation

```crn
let is_production = true

if is_production {
  awscc.ec2.NatGateway {
    allocation_id = eip.allocation_id
    subnet_id     = subnet.subnet_id
  }
}
```

### If/Else as a Value

`if`/`else` can be used inline to choose between values. An `else` branch is required for every value-producing `if`, including a literal condition in a root file, because otherwise there is no value when the condition is false. Consequently, `let x = if true { 'a' }` is an error; add an `else` branch, such as `let x = if true { 'a' } else { 'b' }`:

```crn
awscc.ec2.Vpc {
  cidr_block = if is_production { '10.0.0.0/16' } else { '172.16.0.0/16' }

  tags = {
    Name = if is_production { 'prod-vpc' } else { 'dev-vpc' }
  }
}
```

### Module Template Conditions

```crn
arguments {
  enabled: Bool
}

fn identity(value: Bool): Bool { value }

attributes {
  label: String = if identity(enabled) { 'enabled' } else { 'disabled' }
}
```

Both branches are parsed and validated with the module. The chosen branch is materialized after the caller's arguments are substituted. A module argument may be forwarded through another module and remains deferred until an outer caller supplies a concrete `Bool`. Conditions that depend on resource references remain invalid.

### Local Bindings in If Body

`let` bindings can be used inside `if` and `else` blocks:

```crn
if is_production {
  let cidr = '10.0.0.0/16'

  awscc.ec2.Vpc {
    cidr_block = cidr
  }
}
```

## Wait Expression

`wait` blocks downstream resources until a target resource reaches a condition. The target must be a managed resource; data sources declared with `read` and module calls are rejected. It is the right-hand side of a `let` binding:

```crn
let cert = aws.acm.Certificate {
  domain_name       = 'registry.example.com'
  validation_method = dns
}

let validation_record = aws.route53.RecordSet {
  hosted_zone_id   = 'Z123EXAMPLE'
  name             = cert.domain_validation_options[0].resource_record.name
  type             = cname
  ttl              = 60
  resource_records = [cert.domain_validation_options[0].resource_record.value]
}

let cert_issued = wait cert {
  until      = cert.status == aws.acm.Certificate.Status.issued
  depends_on = [validation_record]
  timeout    = 75min
}
```

| Field | Required | Meaning |
|-------|----------|---------|
| `until` | yes | Condition polled against the target, in the form `<target>.<attribute> == <value>` |
| `depends_on` | no | Managed-resource handles that must complete before polling starts |
| `timeout` | no | A [duration](/reference/dsl/types-and-values/#duration); defaults to the target schema's wait timeout, or 5 minutes |

The comparison value accepts string literals, integers, floats, booleans,
durations, and enum identifiers.

Strings in a `wait` condition must be literals. Double-quoted interpolation
(`${...}`) is rejected. Single-quoted `${...}` text and escaped `\${...}` in
double quotes remain literal text. As in `require` conditions, string escapes
are compared as authored, without unescaping.

Attributes read through the wait binding (`cert_issued.certificate_arn`) are the target's attributes, but a resource that references them is not created until the wait succeeds. Reference the target directly (`cert.certificate_arn`) to skip the wait. A wait is not stored in state.

A resource that reads through the wait binding depends on the target just as a direct reference does. When the target must be replaced, Carina creates the new target, waits on it, updates the reader, and then deletes the old target, all in one apply. As with a direct reference, this requires the new and old targets to coexist: if the target's unique `name` is fixed, `plan` asks you to write it as `name_prefix` or change it in the same change.

`depends_on` accepts local handles and resource-handle module outputs. For
example, a consumer module can declare
`validation_record: aws.route53.RecordSet` and use
`depends_on = [validation_record]`; its caller may pass
`producer.validation_record` from another module. Carina resolves that operand
to the producer resource's complete, instance-qualified address before
planning. Values, resource attributes, data sources, and a module call itself
are not dependency handles.

A dependency adds ordering, not value flow. If the referenced resource is
unchanged, the wait and its downstream values remain known and unchanged. If
that resource changes, the wait is ordered after its effect.

## Let Binding

`let` binds a name to a value. At the top level, it binds resources or values. Inside blocks, it creates scoped variables.

```crn
# Top-level value binding
let env = 'prod'
let zones = ['ap-northeast-1a', 'ap-northeast-1c']

# Top-level resource binding
let vpc = awscc.ec2.Vpc {
  cidr_block = '10.0.0.0/16'
}

# Module use binding
let network = use { source = './modules/network' }
```

Upstream state is bound with `let <binding> = upstream_state { source = "..." }`. See [Upstream State](/reference/dsl/syntax/#upstream-state) for details.

Use `let _ =` (the discard pattern) when you need to evaluate an expression but do not need to reference the result. See [Syntax: Discard Pattern](/reference/dsl/syntax/#discard-pattern) for details.

### Field and Index Access

Field access (`.field`) and indexing (`[0]` or `["key"]`) can follow any value expression, including a function result, a parenthesized pipe expression, or a computed `let` binding:

```crn
let parts = split(':', queue.arn)
let account_id = parts[4]

let resource_name = split('/', role.arn)[1]
let queue_name = (queue.arn |> split(':'))[5]
```

Access on a value that is already known is evaluated immediately. Access whose base depends on a resource or upstream value is deferred until that value is available.

## Coalesce Operator (`??`)

`ref ?? default` uses the referenced value when it exists and `default` when it is absent. The left side may be a value expression (`up.accounts`, `vpc.tags`, or a literal); both sides are type-checked, so a default of the wrong type is rejected by `validate`. A recursively known value is returned immediately, while unresolved references retain fallback behavior.

```crn
let orgs = upstream_state {
  source = '../organizations'
}

for account_id in (orgs.accounts ?? []) {
  awscc.sso.Assignment {
    target_id = account_id
    # ...
  }
}
```

Which side is used is decided when the reference resolves, not when the file is parsed:

| Left side | Result |
|-----------|--------|
| Exists (an upstream export, or a resource attribute that has a value) | The referenced value |
| Absent (the loaded upstream state does not export it, or the attribute is unset) | `default` |
| Upstream state file missing | Load error in plan and apply, even under `??` |
| Not known yet (a local value computed during apply) | Deferred; resolved at apply time |

The operands of `??` must be public. Reading a secret-authored attribute or a
node containing one is a validation error. To protect the selected scalar,
write the entire coalescing expression inside `secret(...)` at the consuming
resource attribute or literal map/struct field.

An unknown value is not absence. An incomplete read, a wrong collection kind, or a failed computation cannot select the default. A missing upstream state file is a load error in plan and apply, even under `??`. An export absent from a present upstream state selects the default. The default is evaluated only after a definitive missing selection; an unused failing default stays lazy.

A list or map can have known membership while some elements remain pending; that membership can drive managed-resource expansion. During parsing, a concrete left value is selected when its presence is already established. A computed collection can retain `??` until its references are resolved. When the left operand still needs selection, such as a reference, `??` retains its alternatives until presence or definitive absence is established; it evaluates the default only when selected.

Using a missing upstream export outside `??` is a load error in plan and apply, including in loop bodies and unused `let` bindings. `??` chains are right-associative: `a ?? b ?? c` is `a ?? (b ?? c)`.

## Pipe Operator (`|>`)

The pipe operator passes the result of the left expression as the last argument to the function on the right. This enables readable left-to-right data transformations.

```crn
# Without pipe: nested calls are hard to read
let result = join('-', concat(['vpc'], ['prod', 'web']))

# With pipe: reads left to right
let result = ['prod', 'web'] |> concat(['vpc']) |> join('-')
```

The pipe operator works with any built-in function. The piped value becomes the last argument:

```crn
# These are equivalent:
join('-', ['a', 'b', 'c'])
['a', 'b', 'c'] |> join('-')

# These are equivalent:
replace('-', '_', 'hello-world')
'hello-world' |> replace('-', '_')

# These are equivalent:
split(',', 'a,b,c')
'a,b,c' |> split(',')
```

### Chaining Multiple Pipes

Multiple pipe operations can be chained for complex transformations:

```crn
let result = ['prod', 'web']
  |> concat(['vpc'])
  |> join('-')
  |> upper()
```

## Compose Operator (`>>`)

The compose operator (`>>`) combines two partially applied functions into a new function. The result of the first function is passed as input to the second. Both sides of `>>` must be closures (partially applied functions).

```crn
# Compose split and join into a single function
let transform = split(',') >> join('-')

# Apply the composed function via pipe
let result = 'a,b,c' |> transform()
# => 'a-b-c'
```

Compose works with any partially applied built-in function:

```crn
# Extract IDs from a list of maps, then join them
let pipeline = map('.id') >> join(', ')
let result = [{ id = '1' }, { id = '2' }] |> pipeline()
# => '1, 2'
```

Three or more functions can be composed:

```crn
let transform = split(',') >> join('-') >> split('-')
```

The compose operator binds tighter than the pipe operator, so `f >> g |> h` means `(f >> g) |> h`.

## Function Calls

Functions are called with parentheses:

```crn
let len = length(zones)
let subnet = cidr_subnet('10.0.0.0/16', 8, 1)
let name = join('-', ['prod', 'web', 'vpc'])
```

### Partial Application

A built-in with multiple required arguments returns a closure when called with at least one argument but fewer than its required arity. The closure captures the provided arguments and waits for the remaining arguments before executing. Zero-argument calls fail; a pipe such as `value |> upper()` supplies the piped argument.

```crn
# split expects 2 args: split(separator, string)
# Providing only 1 creates a closure
let split_by_comma = split(',')

# The closure can be used with pipe (parentheses are required)
let parts = 'a,b,c' |> split_by_comma()
```

This is particularly useful with the pipe operator:

```crn
let result = 'hello-world' |> replace('-', '_')
# replace(search, replacement, string) gets '-' and '_' captured,
# then 'hello-world' is supplied as the third argument via pipe
```

## User-Defined Functions

Define functions with `fn`. Parameters can have optional type annotations and default values:

```crn
fn tag_name(env: String, service: String): String {
  join('-', [env, service, 'vpc'])
}
```

### Parameters

Function parameters support:
- Type annotations: `name: String`
- Default values: `name: String = "default"`
- No annotation: `name` (any type accepted)

An untyped parameter can receive either a value or a structural handle. The
argument determines which: `f(vpc)` binds the parameter as a handle, while
`f(vpc.vpc_id)` binds it as a value. Select an attribute such as
`parameter.vpc_id` before using a handle-backed parameter as a value; using
the parameter bare is invalid.

```crn
fn make_tags(env: String, service: String, team: String = 'platform') {
  {
    Environment = env
    Service     = service
    Team        = team
  }
}
```

### Local Bindings in Functions

Functions can contain `let` bindings before the return expression:

```crn
fn subnet_name(env: String, az: String): String {
  let short_az = replace('ap-northeast-1', '', az)
  "${env}-subnet-${short_az}"
}
```

### Return Type

The optional return type annotation follows the parameter list with a colon:

```crn
fn cidr_for_env(env: String): String {
  lookup({ dev = '10.0.0.0/16', stg = '10.1.0.0/16' }, env, '10.99.0.0/16')
}
```

See [function type promises](/guides/functions/#type-promises-at-validate) for parameter and return validation.

## Validate Expressions

Validate expressions are boolean expressions used in `arguments` blocks for input validation and in `require` statements. They support comparison and logical operators.

Strings in these conditions must be literals. Double-quoted interpolation
(`${...}`) is rejected, including in function arguments. Single-quoted `${...}`
text and escaped `\${` in double-quoted strings remain literal text. Condition
strings retain their authored escape sequences without unescaping them.
The message following a `require` condition must also be a literal without
interpolation; a message is required.

### Comparison Operators

| Operator | Meaning |
|----------|---------|
| `==` | Equal |
| `!=` | Not equal |
| `>` | Greater than |
| `<` | Less than |
| `>=` | Greater than or equal |
| `<=` | Less than or equal |

### Logical Operators

| Operator | Meaning |
|----------|---------|
| `&&` | Logical AND |
| `\|\|` | Logical OR |
| `!` | Logical NOT |

### Example: Argument Validation

```crn
arguments {
  instance_count: Int {
    description = 'Number of instances to create'
    default     = 1
    validation {
      condition     = instance_count >= 1 && instance_count <= 10
      error_message = 'Instance count must be between 1 and 10'
    }
  }
}
```

Use `length` in validate expressions. Evaluating other direct function calls, including `env`
and user-defined functions, produces an error:

```crn
arguments {
  name: String {
    validation {
      condition     = length(name) > 0
      error_message = 'Name must not be empty'
    }
  }
}
```

The condition in an argument's `validation` block may reference only that
argument. To compare two or more module arguments, use a `require` statement
inside the `arguments` block:

```crn
arguments {
  min_size: Int
  max_size: Int
  require min_size <= max_size, 'min_size must not exceed max_size'
}
```

A requirement sees all module arguments, including later declarations and
arguments in sibling files. Outside an `arguments` block, `require` is a syntax
error. A condition must return a boolean. Collection literals are not part of validate
expressions; field access and indexing require a module argument as their base.

Validate expressions are evaluated when their referenced values become known.
Literal arguments are checked during validation; reference values are checked
during planning or, for values produced by an upstream effect, during apply
before a provider operation consumes the known value. Inputs that remain
unresolved at the end of an otherwise successful apply are reported as an
error. See [Modules: When Constraints Run](/reference/dsl/modules/#when-constraints-run)
for the complete module and resource-schema timing rules.
