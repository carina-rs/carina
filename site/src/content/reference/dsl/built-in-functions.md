---
title: Built-in Functions
description: Complete reference for all built-in functions available in the Carina DSL.
---

Carina provides built-in functions for string manipulation, list operations, map operations, networking, and security. Built-ins with multiple required arguments support [partial application](/reference/dsl/expressions/#partial-application) when called with at least one argument but fewer than their required arity.

## String Functions

### `upper`

Converts a string to uppercase.

```
upper(string: String) -> String
```

```crn
upper('hello')        # => 'HELLO'
upper('Hello World')  # => 'HELLO WORLD'
```

### `lower`

Converts a string to lowercase.

```
lower(string: String) -> String
```

```crn
lower('HELLO')        # => 'hello'
lower('Hello World')  # => 'hello world'
```

### `trim`

Removes leading and trailing whitespace from a string.

```
trim(string: String) -> String
```

```crn
trim('  hello  ')   # => 'hello'
trim("\n hello \t")  # => 'hello'
```

### `replace`

Replaces all occurrences of a search string. Data-last argument order for pipe compatibility.

```
replace(search: String, replacement: String, string: String) -> String
```

```crn
replace('-', '_', 'hello-world')      # => 'hello_world'
'hello-world' |> replace('-', '_')    # => 'hello_world' (pipe form)
replace('::', '.', 'foo::bar::baz')   # => 'foo.bar.baz'
```

### `split`

Splits a string into a list using a separator.

```
split(separator: String, string: String) -> list(String)
```

```crn
split('-', 'a-b-c')      # => ['a', 'b', 'c']
'a-b-c' |> split('-')    # => ['a', 'b', 'c'] (pipe form)
split('::', 'a::b::c')   # => ['a', 'b', 'c']
```

### `join`

Joins public scalar list elements (strings, numbers, bools, enum values, or durations) into a string using a separator. To protect the resulting resource attribute, write `secret(join(...))` at that attribute's value.

```
join(separator: String, list: list(Any)) -> String
```

```crn
join('-', ['a', 'b', 'c'])    # => 'a-b-c'
['a', 'b', 'c'] |> join('-') # => 'a-b-c' (pipe form)
join(', ', ['hello', 42])     # => 'hello, 42'
```

Collection membership and element values can become available separately. `length` and `keys` can compute from known membership even when elements or values still await apply. Collection-producing functions preserve those pending leaves and their dependency selectors; `flatten` additionally needs each inner shape at the level being flattened. `join` requires known scalar elements.

## List Functions

### `concat`

Appends items to a list. Data-last argument order for pipe compatibility. The result is `base_list` followed by `items`.

```
concat(items: list(Any), base_list: list(Any)) -> list(Any)
```

```crn
concat([3, 4], [1, 2])          # => [1, 2, 3, 4]
[1, 2] |> concat([3, 4])        # => [1, 2, 3, 4] (pipe form)
concat(['c'], ['a', 'b'])        # => ['a', 'b', 'c']
```

### `flatten`

Flattens nested lists by one level. Non-list elements are kept as-is.

```
flatten(list: list(Any)) -> list(Any)
```

```crn
flatten([[1, 2], [3, 4]])     # => [1, 2, 3, 4]
flatten([['a', 'b'], ['c']])  # => ['a', 'b', 'c']
flatten([[1, 2], 3, [4]])     # => [1, 2, 3, 4]
```

Only one level of nesting is removed:

```crn
flatten([[1, [2, 3]]])  # => [1, [2, 3]]
```

### `length`

Returns the number of elements in a list or map, or the length of a string in bytes (UTF-8).

A resource loop binding is a structural handle, so `length(rs)` is invalid. Select attributes into an explicitly authored value collection instead. Counting a list with pending members does not make those members eligible as value keys: a simple bound loop needs distinct public Strings; use `(i, x)` for index addresses. String keys must also round-trip through state address canonicalization and decomposition; use `(i, x)` for keys rejected until [carina#4552](https://github.com/carina-rs/carina/issues/4552) fixes escaping.

```
length(value: list(Any) | map(Any) | String) -> Int
```

```crn
length([1, 2, 3])       # => 3
length({a = 1, b = 2})  # => 2
length('hello')         # => 5
length([])              # => 0
```

### `map`

Extracts a field from each element of a collection. The accessor must be a dot-prefixed string.

```
map(accessor: String, collection: list(Any) | map(Any)) -> list(Any) | map(Any)
```

When applied to a list of maps, returns a list of the extracted values:

```crn
let subnets = [
  { name = 'a', subnet_id = 'id-1' },
  { name = 'b', subnet_id = 'id-2' },
]

map('.subnet_id', subnets)       # => ['id-1', 'id-2']
subnets |> map('.subnet_id')     # => ['id-1', 'id-2'] (pipe form)
```

When applied to a map of maps, returns a map with the same keys and extracted values:

```crn
let envs = {
  dev = { cidr = '10.0.0.0/16', name = 'development' }
  stg = { cidr = '10.1.0.0/16', name = 'staging' }
}

envs |> map('.cidr')  # => { dev = '10.0.0.0/16', stg = '10.1.0.0/16' }
```

## Map Functions

### `keys`

Returns the keys of a map as a sorted list of strings. It accepts a map value, not a resource-loop handle; `keys(rs)` is invalid for a bound loop. Simple list and map loop instances use String subscripts when selecting attributes.

```
keys(map: map(Any)) -> list(String)
```

```crn
keys({ b = 2, a = 1, c = 3 })  # => ['a', 'b', 'c']
keys({})                         # => []
```

### `values`

Returns the values of a map as a list, ordered by sorted keys.

```
values(map: map(Any)) -> list(Any)
```

```crn
values({ b = 2, a = 1, c = 3 })  # => [1, 2, 3]
values({})                         # => []
```

### `lookup`

Looks up a key in a map, returning a default value if the key is not found.

```
lookup(map: map(Any), key: String, default: Any) -> Any
```

```crn
lookup({ a = 'one', b = 'two' }, 'a', 'default')  # => 'one'
lookup({ a = 'one', b = 'two' }, 'c', 'default')  # => 'default'
```

## Numeric Functions

### `min`

Returns the smaller of two numbers, comparing their exact values without rounding integers. If both are integers, returns an integer. If either is a float, returns a float; if the selected integer cannot be represented exactly as a float, returns an error.

```
min(a: Number, b: Number) -> Number
```

```crn
min(3, 5)      # => 3
min(2.5, 1.0)  # => 1.0
min(1, 2.5)    # => 1.0
```

### `max`

Returns the larger of two numbers, comparing their exact values without rounding integers. If both are integers, returns an integer. If either is a float, returns a float; if the selected integer cannot be represented exactly as a float, returns an error.

```
max(a: Number, b: Number) -> Number
```

```crn
max(3, 5)      # => 5
max(2.5, 1.0)  # => 2.5
max(1, 2.5)    # => 2.5
```

## Networking Functions

### `cidr_subnet`

Calculates a subnet CIDR block within a given IP network address prefix.

```
cidr_subnet(prefix: String, newbits: Int, netnum: Int) -> String
```

- `prefix`: base CIDR string (e.g., `"10.0.0.0/16"`)
- `newbits`: number of additional bits for the subnet mask
- `netnum`: subnet number within the new address space

```crn
cidr_subnet('10.0.0.0/16', 8, 0)    # => '10.0.0.0/24'
cidr_subnet('10.0.0.0/16', 8, 1)    # => '10.0.1.0/24'
cidr_subnet('10.0.0.0/16', 8, 255)  # => '10.0.255.0/24'
cidr_subnet('10.0.0.0/8', 8, 10)    # => '10.10.0.0/16'
```

This is commonly used with `for` expressions to allocate subnets:

```crn
let vpcs = for (i, env) in ['dev', 'stg'] {
  awscc.ec2.Vpc {
    cidr_block = cidr_subnet('10.0.0.0/8', 8, i)
  }
}
```

## Environment Functions

### `env`

Reads an environment variable. Returns an error if the variable is not set.

`env()` returns an ordinary string that can appear in diagnostics and plan output
and is stored as plaintext in state. An environment variable that must stay hidden
is written `secret(env('NAME'))` directly at a resource attribute or literal
map/struct field value; this masks the value and hashes it in state.

```
env(name: String) -> String
```

```crn
let home = env('HOME')
let db_host = env('DB_HOST')

mock.test.resource {
  name = 'database'
  password = secret(env('DB_PASSWORD'))
}
```

## Security Functions

### `secret`

Protects one scalar resource input. The provider receives its plaintext, plan
output displays `(secret)`, and state stores an Argon2id hash.

`secret()` may appear only as the complete value of a resource
attribute, or of a literal map/struct field reached through that attribute's
literal maps and structs. Nothing inside a list element may use it, blocks such
as `rule { ... }` included, except a write-only field, which the provider never
returns from a read. A provider can return list elements in a different order,
so Carina could not tell which returned element holds the secret. An intervening
function call, conditional, interpolation or other expression ends that literal
path.

The argument inside `secret()` may be an ordinary expression, such as
`upper(env('DOC_SECRET'))` or `upper(producer.identifier)`. It cannot itself
contain another `secret()` or read a secret-authored attribute. A provider function call may instead be the whole payload, as described below.

The examples in this section use `provider mock {}` in `providers.crn` and an
environment variable named `DOC_SECRET`. Rejected examples are independent
`main.crn` files. Their error comments quote messages from actual
`carina validate .` runs; source locations are omitted.

Allowed attribute values and literal fields:

```crn
let public_part = "public-label"
mock.test.resource {
  name = "example"
  comment = secret(upper(env("DOC_SECRET")))
  password = env("DOC_SECRET") |> secret()
  tags = { private = secret(env("DOC_SECRET")) public = public_part }
  lifecycle_configuration = {
    transition = { storage_class = secret(env("DOC_SECRET")) }
    transitions = [{ storage_class = "public" }]
  }
}
```

State keeps a secret hash inside a list only at a write-only field for which the
provider has accepted a value. Until an apply sends the first value, for example
after an import, the field is left out of the list.

State written by an earlier Carina version may hold other hashes in a list.
Carina then treats the whole list as secret: it shows `(secret)`, public fields
included, and an `exports` value that reads the list is an error that says the
whole list is protected. The list becomes public again only when the provider
returns exactly the configured list, write-only fields aside. To clear it:

1. If the configuration still has `secret()` in the list outside a write-only
   field, remove it. Until then every command that validates the configuration
   stops, `carina state refresh` and `carina destroy` included.
2. Run `carina apply`, then `carina state refresh`. An apply that has nothing to
   change does not write the state, so the refresh is needed.
3. If the list is still protected, the provider returns something that the
   configuration does not have. Write the fields it filled in and the elements
   it added into the configuration, then run both commands again. If it still
   returns a former secret that you removed, delete that at the provider instead
   of writing it down. Until then the list stays secret, and when whole elements
   differ, every plan shows an update.
4. If `ignore_changes` covers the list, no apply writes it. Remove that entry,
   apply, refresh the state, then restore it.

Pipe positions are judged after expansion. The `password` pipe above expands to
`secret(env("DOC_SECRET"))`; adding another stage makes it a function argument
and is rejected:

```crn
mock.test.resource {
  name = "example"
  comment = env("DOC_SECRET") |> secret() |> upper()
}
# carina validate: Invalid expression
```

Literal fields inside a function argument are outside the attribute's literal
path as well:

```crn
mock.test.resource {
  name = "example"
  tags = merge({ private = secret(env("DOC_SECRET")) }, {})
}
# carina validate: Invalid expression
```

Calls defining an ordinary `let` value, or inside a function argument or body,
are rejected even when the binding or function is unused. A resource bound with
`let` may still author calls at its own attribute values:

```crn
let password = secret(env("DOC_SECRET"))
mock.test.resource {
  name = "example"
  comment = password
}
# carina validate: Invalid expression
```

```crn
mock.test.resource {
  name = "example"
  comment = upper(secret(env("DOC_SECRET")))
}
# carina validate: Invalid expression
```

```crn
fn protect(x: String): String { secret(x) }
mock.test.resource {
  name = "example"
  comment = protect(env("DOC_SECRET"))
}
# carina validate: Invalid expression
```

A call inside a conditional is also rejected, including an unselected branch.
Put the entire public computation inside the attribute's `secret()` instead:

```crn
mock.test.resource {
  name = "example"
  comment = if true { secret(env("DOC_SECRET")) } else { "public" }
}
# carina validate: Invalid expression
```

```crn
mock.test.resource {
  name = "example"
  comment = secret(if true { upper(env("DOC_SECRET")) } else { "public" })
}
```

Nested secrets are rejected. `secret(secret(...))` and a `secret(...)` inside a provider function's arguments are errors:

```crn
mock.test.resource {
  name = "example"
  comment = secret(secret(env("DOC_SECRET")))
}
# carina validate: Invalid expression
```

The payload must be a scalar. Maps and lists, including empty ones and aliases
or function results of those types, fail validation when their type is known.
If the type is unresolved, planning checks it when it becomes available and
rejects a map/list before any provider mutation in live or saved-plan apply.

```crn
mock.test.resource {
  name = "example"
  tags = secret({ private = env("DOC_SECRET") })
}
# carina validate: secret() payload cannot be a map or list.
```

```crn
mock.test.resource {
  name = "example"
  domain_validation_options = secret([env("DOC_SECRET")])
}
# carina validate: secret() payload cannot be a map or list.
```

A scalar list element is not a literal field value:

```crn
mock.test.resource {
  name = "example"
  domain_validation_options = [secret(env("DOC_SECRET"))]
}
# carina validate: Invalid expression
```

Reading a secret-authored attribute or any node containing one is an error.
This includes copying a map, iterating over it, and passing it to `keys()` or
`values()`. Wrapping the read in another `secret()` does not permit it:

```crn
let source = mock.test.resource {
  name = "source"
  comment = secret(env("DOC_SECRET"))
}
mock.test.resource {
  name = "consumer"
  comment = source.comment
}
# carina validate: Invalid expression at line 7: secret-reference: a protected value cannot be used in a public expression
```

```crn
let source = mock.test.resource {
  name = "source"
  tags = { private = secret(env("DOC_SECRET")) public = "public" }
}
mock.test.resource {
  name = "consumer"
  tags = source.tags
}
# carina validate: Invalid expression at line 7: secret-reference: a protected value cannot be used in a public expression
```

Move the reusable public part into a `let`. Selecting a public sibling directly
is also allowed:

```crn
let public_part = "public"
let source = mock.test.resource {
  name = "source"
  tags = { private = secret(env("DOC_SECRET")) public = public_part }
}
mock.test.resource {
  name = "consumer"
  comment = source.tags["public"]
  tags = { public = public_part }
}
```

Module arguments, module outputs and exports accept public expressions; see
[Secrets in modules and exports](/reference/dsl/modules/#secrets-in-modules-and-exports).
Provider and backend configuration are also outside resource attribute positions:

```crn
provider mock {
  default_tags = { private = secret(env("DOC_SECRET")) }
}
# carina validate: Invalid expression
```

```crn
backend local { path = secret(env("DOC_SECRET")) }
# carina validate: Invalid expression
```

`carina plan --out` also stores only an Argon2id hash in a typed secret
placeholder. `carina apply <plan.json>` re-evaluates the source configuration,
verifies that the secret is unchanged, and only then restores the plaintext
for the provider. Change a secret by creating a new saved plan; an existing
saved plan will refuse to apply it.

### Provider functions

A default instance call is written as `secret(aws.kms.decrypt('...'))`.
A named instance selects that instance's configuration and credentials.

Provider functions use an instance name followed by one or two function words.
A provider call must be the whole payload of `secret()` at a complete resource
attribute value or a value inside a literal map. Carina does not recognize
function names itself; providers declare them in their required schema
`functions` table.

```crn
provider aws { region = aws.Region.ap_northeast_1 }
let us = provider aws { region = aws.Region.us_east_1 }

# Configure the resource provider in providers.crn as usual.
awscc.ec2.Vpc {
  cidr_block = '10.0.0.0/16'
  tags = {
    B = secret(us.kms.decrypt('AQICAH...', 'alias/example'))
  }
}
```

A provider may use a one-word function name, for example
`secret(acme.decrypt('AQID'))`. The first word must name a default provider
instance or a `let name = provider kind { ... }` alias declared in the directory.
A plain `let` binding cannot shadow the default instance used by a call.
Modules use the same provider-instance routing as their resources.

Arguments must be public and known at validate time. Literals, public `let`
values, `env(...)`, interpolation, static conditionals, and built-in or user
functions of those values are allowed. Resource outputs known only after apply
(including resources made by `for` or `if`), data-source attributes,
upstream-state exports, module arguments and module outputs, loop variables and
function parameters are rejected, including through a `let` and even when a
data-source or upstream value is already available:

```text
mock.kms.decrypt(): arguments must be known at plan time; src.identifier is known only after apply
mock.kms.decrypt(): arguments must be known at plan time; v is a module argument, which is not known at validate
```

Checked conversions (`value as Type`) are unsupported in provider function
arguments and report `conversion is not supported at this position`.

Calls cannot be unwrapped, interpolated, transformed, coalesced or used in a
conditional inside `secret()`. Encrypt the complete value instead. Nested
provider calls, secrets in arguments, and the provider-call pipe form are
also rejected. Function calls cannot be used in provider/backend configuration,
ordinary value bindings, exports, module arguments or user function bodies.

Validation checks names, positional argument counts and types when the schema is
available, and defers those checks if that provider cannot be loaded. It never
calls a provider function. Plan and live apply call the authored instance after
initialization, including through aliases and modules. Saved-plan apply calls
again during secret-hash verification and fails before changes if the result
changed. Destroy, state refresh and state bucket deletion never call functions.
`carina state refresh` therefore does not read a data source whose input calls a
provider function; it prints a warning, refreshes everything else and exits 0:

```text
Warning: skipped refreshing data source mock.iam.Roles.roles because its inputs depend on missing or deferred state bindings: unknown(provider function call)
```

Plan and apply call the function and then read the data source.

Results appear as `(secret)` in text and as the existing secret hash in saved
plans and state. The plaintext is registered for masking before host consumers
receive it. Only the result is masked: arguments are configuration text and
appear as written in diagnostics, for example in a provider error that quotes a
key alias. Providers must declare String returns; other return types fail
schema admission. A result outside the declared return type is a provider error.

For an anonymous resource's address, a provider call contributes a fixed label
based on the instance and function name. Arguments and the returned value do
not contribute, so re-encrypting the same value keeps the address. Two anonymous
resources that differ only in a call's arguments collide; use `let` bindings to
give them distinct names.

With a provider declaring `kms.decrypt(ciphertext: String, key_id?: String)`,
declaration errors include:

```text
provider mock declares no function kms.decryptt (did you mean kms.decrypt?)
mock.kms.decrypt() expects 1 to 2 arguments, got 0
mock.kms.decrypt(): argument ciphertext expects String, got Int
mock.test.resource is a resource type, not a function; write it as mock.test.resource { ... }
mock.kms.decrypt is a function, not a resource type; write it as secret(mock.kms.decrypt(...)) in an attribute value
```

Messages use the authored alias when one is present. A provider declaring no
functions reports `provider <instance> declares no function kms.decrypt`.

`decrypt` is a reserved name. A bare `decrypt(...)` call is rejected in every
position, including pipes and calls inside `secret(...)`, and it cannot be
defined with `fn`. Write `secret(aws.kms.decrypt('...'))` using the instance
whose configuration and credentials should be used.
