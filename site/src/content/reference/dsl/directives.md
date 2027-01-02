---
title: Directives
description: Carina-side lifecycle, ordering, routing, and change-ownership controls for resources.
---

A `directives` block controls how Carina manages a resource. Directives are not
resource attributes. In provider protocol 22, only delete requests carry the
resolved provider-visible directives; other request resource records do not
transport authored directives.

```crn
cloud.storage.Bucket {
  name = 'artifacts'

  directives {
    prevent_destroy = true
  }
}
```

| Directive | Default | Effect |
|-----------|---------|--------|
| `force_delete` | `false` | Ask the provider to delete a resource even when it contains dependent data |
| `create_before_destroy` | `false` | Create a replacement before destroying the existing resource |
| `prevent_destroy` | resource schema (normally `false`) | Reject a plan that would destroy the resource |
| `depends_on` | `[]` | Add ordering dependencies on managed-resource handles |
| `provider` | provider-kind default | Route the resource to a [named provider instance](/reference/dsl/syntax/#named-provider-instances) |
| `ignore_changes` | `[]` | Leave selected, authored attribute paths under another system's control after creation |

## `depends_on`

Use `depends_on` when a provider attribute reference does not express all of
the ordering a resource needs. Each list item must be a managed-resource
handle, either a local binding or a resource-handle output from a module:

```crn
let record = aws.route53.RecordSet {
  # ...
}

let records = use { source = './modules/records' }
let producer = records {}

aws.acm.CertificateValidation {
  # ...

  directives {
    depends_on = [record, producer.validation_record]
  }
}
```

Carina resolves every operand to the target resource's complete,
instance-qualified address before planning. A literal, resource attribute,
value output, data source, provider, wait binding, or module call is not a
valid dependency handle. Missing or wrong-kind targets are errors; Carina does
not silently drop an edge.

Dependencies are resource-specific and affect ordering only. Depending on a
module call as a whole is not supported: that would wait for unrelated module
resources, reduce parallelism, and create false cycles. If the selected
resource is unchanged, the dependent resource remains unchanged and its
values do not become “known after apply.” When the selected resource changes,
the dependent effect is ordered after it.

## `create_before_destroy`

When a resource must be replaced, Carina normally deletes the old resource and
then creates the new one. With `create_before_destroy = true`, it creates the
new resource first and deletes the old one afterwards. Carina also replaces a
resource this way without the directive when another resource still refers to
it, so the dependent never points at a deleted resource.

Some resource types require a unique name, such as an IAM role's `role_name`.
The old and new resources exist at the same time during a create-first
replacement, so they cannot share that name. Carina does not rename resources
for you: a create-first replacement that keeps the same name is a plan error.

```text
Error: mock.test.resource.r must be replaced before it is deleted (create before destroy),
  because mock.test.resource.d refers to it; but its "name" = "a" is unique and the new
  resource cannot be created with the same name while the old one still exists.
  Write the name as a prefix so that each replacement gets a new name:
      name_prefix = "a-"
  or change "name" in this same change.
```

Either change the name in the same change, or write the name as a prefix so
that Carina generates a new name for each new resource:

```crn
mock.test.resource {
  name_prefix = "app-"
  directives {
    create_before_destroy = true
  }
}
```

A name generated from a prefix is chosen once, when apply creates the
resource, and `carina plan` shows it as `(known after apply)` until then.
Consumers of the name receive the generated value. A replacement that deletes
first keeps the existing generated name. A create-first replacement generates
a new one for the unique name only.

Resource types whose resources can share a name are unaffected. Resource types
that cannot coexist with their replacement at all still reject
`create_before_destroy`.

## `prevent_destroy`

A provider can mark a dangerous resource type as protected by default. When it
does, omitting `prevent_destroy` keeps the protection enabled. To opt out, set
`prevent_destroy` to a value that resolves to `false`:

```crn
directives {
  prevent_destroy = false
}
```

To remove an existing resource that is protected by the schema default, opt
out in two separate applies:

1. Add `prevent_destroy = false` to the existing resource and apply that
   state-only directive change.
2. After the first apply succeeds, remove the resource block and apply the
   resulting destroy plan.

Do not add the opt-out and remove the resource block in the same change: once
the block is gone, Carina cannot read its new directive. Schema-default
protection for a removed resource also requires that resource's provider
schema to be available. If the schema is unavailable, an unspecified removed
resource is not protected by the schema default.

### Changing the provider instance

`prevent_destroy` protects the existing resource even when the declaration now
names another provider instance. `carina plan`, `carina apply` and
`carina destroy` stop without deleting anything. To move the resource on purpose:

1. Remove `prevent_destroy` and apply. This deletes the existing resource and
   creates a new one on the other instance.
2. Add `prevent_destroy` again and apply.

If `prevent_destroy` was already applied, first change the provider instance
back, remove `prevent_destroy` and apply. Then follow the two steps above.

This also holds when the same change adds or removes `let`. Carina looks for the
existing resource in the same way as when only `let` changes, by comparing
attributes, and stops if it finds one. To keep the resource, change the provider
instance back and apply: Carina then moves the resource to its new name. If the
resource is a different one that you removed on purpose, follow the steps above
to allow the deletion.

Carina cannot always find the existing resource. If two resources match equally
well, or the change also edits the attributes that identify it, the old resource
is deleted. To avoid this, change `let` and the provider instance in separate
applies.

### Inside a `for` whose list is not known

When the list of a `for` is known only at apply, `carina destroy` cannot expand
the loop. With `let`, Carina recognizes the children by name (`cs[0]`):

```crn
let cs = for (_, x) in g.generated_strings {
  mock.test.resource {
    name = x
    directives { prevent_destroy = true }
  }
}
```

Without `let`, `carina destroy` stops if state has a resource the loop may have
created: one in the same module, of the same type, that no other declaration
stands for. This can include a resource the loop did not create. In a nested
module, every resource without `let` under the same outermost module call counts
as the same module. You can:

- run `carina apply` first. A resource the loop created is then recorded as
  protected and stays. One that nothing declares any more is deleted by that
  apply;
- put `let` on the `for` and apply, with the same effect;
- if another `for` without `let` created the resource, put `let` on that `for`
  and apply;
- remove `prevent_destroy` to allow the deletion.

A `for` with `let` stops in the same way for resources that still have the name
they got before you added the `let`. Run `carina apply` to move them to the new
name.

`carina plan` and `carina apply` stop under the same conditions when the change
leaves the list unknown: it replaces the resource the list comes from, or adds
that resource and the `for` together. To keep the resource, undo that change. To
allow the deletion, remove `prevent_destroy`.

If the `for` also names another provider instance than the resource, change the
instance back before you follow any of these steps.

If the value of `prevent_destroy` also comes from the list, for example
`prevent_destroy = x.protect`, Carina does not know whether the child is
protected and stops as well. Run `carina apply` first, so that the resolved
value is recorded in state, or write `prevent_destroy = false` directly.
`carina destroy --force` overrides all of these checks. If you replace a literal
`false` that was already applied with such an expression, the new value takes
effect with the next apply.

Changing the `let` name without a `moved` block does not carry protection over:
the resource under the old name is deleted unless its protection was applied
before.

### Values

The three boolean directives (`prevent_destroy`, `create_before_destroy`, and
`force_delete`) accept expressions that resolve to a boolean,
including local `let` values, `Bool` module arguments, and loop variables.
Carina resolves module arguments after substitution and loop variables for
each element when the loop expands:

```crn
arguments { flags: list(Bool) }

for (index, flag) in flags {
  mock.test.resource {
    name = "resource-${index}"
    directives { prevent_destroy = flag }
  }
}
```

A resolved `false` explicitly disables
`prevent_destroy`, including schema-default protection; an absent setting
continues to use the schema default. A resolved `true` enables protection.

For a type protected by its schema, a module argument's default cannot opt out
of that protection. If `protect: Bool = false` supplies `prevent_destroy` and
the caller omits `protect`, validation fails. The caller must pass the value
explicitly, for example `module { protect = false }`.

A value remains defaulted if **any** argument default contributes to it.
Carina combines contributors through nested calls, conditional value expressions,
coalescing, and user functions. A defaulted loop iterable contributes only to
values that reference a loop variable, including arguments passed to another
module. An explicit contributor does not erase another contributor's default
origin. Diagnostics list every contributing default argument and point to the
calls that omitted those arguments.

A literal `prevent_destroy = false` stays explicit inside a loop, even when the
iterable comes from a default. By contrast, `prevent_destroy = flag` over a
defaulted list containing `false` requires an explicit caller value. A condition
that selects whether a resource or module call exists does not contribute its
origin to values inside that body; a literal opt-out there also stays explicit.

An argument whose default refers to another argument still uses its own default.
For example, with `first: Bool = false` and `protect: Bool = first`, passing only
`first = false` leaves `protect` defaulted. Passing `protect = false` replaces
that default expression explicitly. A literal `false` passed to an inner module
is explicit when no other default contributes to the value.

This restriction applies only to `prevent_destroy` on schema-protected types.

Standalone module validation accepts a bare `Bool` argument or a bare loop
variable over a `list(Bool)` or `map(Bool)` argument. Computed expressions that
merely mention a Bool argument do not qualify for that exemption. Loop directive
expressions must depend only on the current element and local values; resource,
binding, upstream, unknown, coalesce, and value-level `if` dependencies are validation errors.

Non-boolean values and expressions that remain deferred or unknown, such as
resource output references, are validation errors. The error names the
directive and its source location; Carina never substitutes a default for an
unresolved expression. A value computed from the current element of a `for`
is the exception: when the list is known only at apply, the value is resolved
when the loop expands. Until then `prevent_destroy` counts as protecting; see
[Inside a `for` whose list is not known](#inside-a-for-whose-list-is-not-known).

## `ignore_changes`

Use `ignore_changes` when Carina creates a resource but another deployment
tool owns selected values afterward. The value is a list of attribute paths,
not a list of strings:

```crn
let api = cloud.function.Function {
  name = 'api'

  code = {
    image = 'registry.example.com/api:bootstrap'
  }

  memory_mb = 512

  directives {
    ignore_changes = [code.image]
  }
}

cloud.function.Alias {
  function_name = api.name
  name          = 'live'
  version       = '1'

  directives {
    ignore_changes = [version]
  }
}
```

An external deploy tool can publish a new image and move the `live` alias to a
new function version. A later Carina change to `memory_mb` will not resend the
bootstrap image or move the alias back to version `1`.

### Path syntax and validation

Paths use the authored snake-case names from the resource block. Use `.` for
struct fields and a quoted bracket key for a map entry:

```crn
directives {
  ignore_changes = [code.image, labels["Owner"]]
}
```

A struct-typed attribute may be authored with block syntax and traversed in
the same way. Lists are different: v1 does not support selecting a list index
or passing through a list at all. For example, neither `rules[0].action` nor
`rules.action` is valid. Position-based ownership would become incorrect if a
provider reordered the list.

Carina validates every path against the managed resource schema and the same
resource block. Validation reports an error when a path:

- does not exist in the schema;
- reaches a read-only or provider-populated node;
- contains a list index;
- passes through a list;
- passes through a union;
- targets a value that was not written in the resource block; or
- duplicates another `ignore_changes` entry.

### Create, update, and display behavior

Creation always sends the complete configured resource, including ignored
paths. Ignoring starts with later plans. A difference at an ignored path does
not cause an update or replacement, even when the schema marks that path as
create-only.

Readable ignored differences are omitted from normal change rows. The plan
instead displays `# N ignored attribute(s) differ` for the resource. If an
unrelated sibling change requires Carina to send the same struct or map,
Carina fills each readable ignored leaf from the latest provider read. This
prevents the update from writing the configured stale value over the value
owned by the external system.

Ignoring one map key protects that key only. A key that exists only on the
real object, for example a tag added outside Carina, is not covered: an update
that sends the map still removes it, and the plan shows the removal. See
[Map keys added outside Carina](/reference/cli/plan/#map-keys-added-outside-carina).
To keep such keys, ignore the whole map:

```crn
directives {
  ignore_changes = [labels]
}
```

Updates then never send the map. Later changes to the map in the configuration,
including changes to the provider's `default_tags`, no longer reach that
resource unless it is replaced. A map the resource block does not write, such as `tags`
filled only by `default_tags`, cannot be ignored.

Managed-resource observations retain their configured secret sensitivity in text
plans, JSON and saved plans, destroy and orphan rows, saved-apply drift text,
apply diagnostics and provider free text, including when the provider returns
different text or a different container shape. This output protection does not
apply to data-source read values. It does not permit expressions to read a
secret-authored attribute or any node containing one; reuse the public part
from a `let` instead. Provider free-text substitution enrolls strings
classified secret in the actual sent patch. A change of value
kind on a path to a configured secret, or a length change in a secret-bearing
list, hides the observed subtree at the first divergence on these output surfaces. `StringList` and `List` are treated as the same kind. Maps match
keys one to one: missing keys (including write-only secrets) and extra observed
keys never widen protection. Matching keys retain their secret leaf or descendant
protection; unmatched observed keys remain ordinary values. Public siblings outside
the hidden subtree remain visible. Ordinary ignored change rows are still omitted.

Providers cannot return write-only values, so Carina cannot refill an ignored
write-only leaf from a read. During an unrelated update, Carina skips
reasserting a wholly ignored write-only attribute, or a containing attribute
whose write-only leaves are all ignored. If a non-ignored sibling requires the
same parent value to be sent, planning fails and identifies the resource,
parent attribute, and ignored path. Sending that parent would risk overwriting
an externally owned value that Carina cannot reconstruct. The accepted
create-time write-only record remains in state; a later configured value does
not replace it for an ignored leaf.

If another change replaces the resource, the replacement is a new create.
Carina therefore sends the currently configured values for every path,
including paths listed in `ignore_changes`.

### Removing a resource that an ignored path still uses

An ignored path may refer to another resource. Carina sends the value when it
creates the resource and does not change it later, so the value can outlive the
definition it came from:

```crn
let old_key = cloud.crypto.Key {
  name = 'old'
}

cloud.function.Function {
  name    = 'api'
  key_arn = old_key.arn

  directives {
    ignore_changes = [key_arn]
  }
}
```

If you remove the definition of `old_key` and refer to a new key instead, the
function still uses the old one, so Carina does not delete it. `plan` and
`apply` stop with an error that names the resources and the ignored paths, and
nothing changes. The same happens when the resource belongs to a `for` whose
list is no longer known before apply, because Carina cannot tell whether it will
remain. To continue, do one of these:

- Put the definition of the removed resource back.
- Take the path out of `ignore_changes` and apply. This sends the configured
  value, or replaces the resource if the value cannot be changed in place, so
  first check that no other tool manages it. You can add the path to
  `ignore_changes` again afterward.
- Add a `removed` block for the resource to stop managing it without deleting
  it. This is not possible for a resource of a `for` whose list is not known.
- Remove the definitions of the resources that use it too.

If another tool has already changed the value to something else, nothing uses
the old resource and Carina deletes it as usual.

Two resources can also use each other. Here the real function still holds the
ARN of `old_key`, because the path is ignored, and `old_key` now refers to the
function:

```crn
let old_key = cloud.crypto.Key {
  name        = 'old'
  description = api.arn
}

let new_key = cloud.crypto.Key {
  name = 'new'
}

let api = cloud.function.Function {
  name    = 'api'
  key_arn = new_key.arn     // the real function still holds the ARN of 'old'

  directives {
    ignore_changes = [key_arn]
  }
}
```

If you remove both definitions, neither resource can be deleted first, so `plan`
and `apply` stop with an error that lists them, and nothing changes. `destroy`
stops too. Keep the definitions, take the path out of `ignore_changes`, and
apply. Then remove both. If that apply reports no changes, the record of the old
use stays, even when another tool has already changed the value: change one
attribute of any resource and apply again. `plan` also stops when you replace
both resources at once and no other resource still uses one of them.

If the error of a stopped `destroy` suggests a `removed` block, you can also add
that block and run `destroy` again. Carina then stops managing the resource in
the block without deleting it. Note its identifier from the state first, because
you have to delete the real resource yourself. If `destroy` then reports another
cycle, do the same for that one.

Carina compares the value that the provider returns with the values that
identify the removed resource: its identifier, the values the provider decides,
such as an ARN, and the attribute that the resource type declares as its unique
name. It also finds the identifier, or an ARN that contains the identifier or
the unique name, inside a longer value. For a write-only path it uses the last
value it sent, because the provider does not return it. Carina cannot find a use
in these cases, and deletes the resource:

- The value was changed on the way, for example with `upper(...)`.
- The value contains a name that you chose, as in `"role/${old.name}"`.
- The value was written with `secret(...)` and the plan does not read it from
  the provider, as with `--refresh=false`.
- The value is a setting of the removed resource that does not identify it,
  such as a tag, or the name of a type that does not declare a unique name:

  ```crn
  let old = cloud.queue.Queue {
    name = 'old'      // the type does not declare `name` as unique
  }

  cloud.function.Function {
    description = old.name

    directives {
      ignore_changes = [description]
    }
  }
  ```

- The value came through another resource. Here the function holds the ID that
  `proxy` once got from `old`, but it refers only to `proxy`:

  ```crn
  let proxy = cloud.crypto.Alias {
    key_id = old.id
  }

  cloud.function.Function {
    key_id = proxy.key_id

    directives {
      ignore_changes = [key_id]
    }
  }
  ```

- The value is an optional setting that you left out and the provider filled in:

  ```crn
  let old = cloud.crypto.Key {
    name = 'old'      // `alias` is left out; the provider chooses one
  }

  cloud.function.Function {
    key_alias = old.alias

    directives {
      ignore_changes = [key_alias]
    }
  }
  ```

The check can also stop when nothing needs the resource. This happens when the
provider decides the same value for several resources, such as an account
number. Here the definition of `old`, which the function referred to before, was
replaced by `new`. Both keys have the same owner, but `new` does not exist yet,
so Carina sees only that the function holds the owner of `old`:

```crn
let new = cloud.crypto.Key {
  name = 'new'
}

cloud.function.Function {
  owner_id = new.owner_id

  directives {
    ignore_changes = [owner_id]
  }
}
```

Use one of the ways above to continue.

The same rule applies to a resource whose creation did not finish. It may
already exist with a value of the removed resource, so `plan` stops until the
creation is resolved.

### Replacing a resource that an ignored path still uses

If a resource is replaced while an ignored path of another resource still holds
a value of the old one, Carina creates the new object and keeps the old one:

```crn
let key = cloud.crypto.Key {
  name = 'key-2'   // was 'key-1'; the name cannot be changed in place
}

cloud.function.Function {
  name    = 'api'
  key_arn = key.arn     // the real function still holds the ARN of 'key-1'

  directives {
    ignore_changes = [key_arn]
  }
}
```

`plan` shows the creation, and a line that says which resource still uses the
old object and through which path. The old object stays in state as an old
generation and may cost money. Every later `plan` shows the line until nothing
uses the object. Then the next `apply` deletes it. To release it, take the path
out of `ignore_changes` and apply, or change the value with the tool that
manages it.

Carina finds a use in the same way as for a removed resource, with the same
limits. If the provider decides the same value for the old and the new object,
such as an owner account number, a path that holds this value keeps every old
object.

`plan` stops in these cases:

- The new object needs the same unique name as the old one. Give it another name
  or use `name_prefix`. To keep the name, first set the path to a value that does
  not come from the resource, take it out of `ignore_changes`, and apply. Then
  replace the resource. With the same name, `plan` also stops after another tool
  has changed the value, as long as the configuration refers to the resource.
  If the real resource no longer uses the old object, write the value that it
  has now at the ignored path instead of the reference, and apply. The value is
  not sent, because the path is ignored, and the old object is deleted before
  the new one is created. You can write the reference again after the apply.
  Check the real value yourself first. If it is still a value of the old object,
  even in another spelling, the object is in use, and this would delete it.
- Objects of its type cannot exist at the same time. The ways above that keep the
  name apply.
- You remove the definition while an old object is still used.
- You remove the definition of another resource that the old object uses.
- The change would leave old objects that use each other, for example when you
  replace two resources at once, each uses the other, and a third resource still
  uses one of them. Carina could never delete these old objects, because each of
  them must wait until another is deleted. Put the previous definitions back,
  release one of the uses in a separate `apply`, and then replace the resources.
  The error lists the ways. Old objects that already wait for each other do not
  stop a `plan`.

A `removed` block stops managing the resource. An old object that is still used
is then not deleted either, and you have to delete it yourself later. An old
object that nothing uses is deleted.

The old object is also kept while the creation of a resource that may use it is
not finished.

A resource that an `import` block brings in counts only after the import is
applied, because its values are read during `apply`. Here the old key is
deleted, even though the real function still uses it:

```crn
import {
  to = cloud.function.Function 'api'
  id = 'api'
}

let key = cloud.crypto.Key {
  name = 'key-2'   // was 'key-1', changed together with the import
}

let api = cloud.function.Function {
  name    = 'api'
  key_arn = key.arn

  directives {
    ignore_changes = [key_arn]
  }
}
```

Apply the `import` alone first, while the name is still `key-1`. Then change
the name and apply again. The old key is then kept.
