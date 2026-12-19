---
title: "AWS Credentials"
description: "How the AWS and AWSCC providers read AWS access keys from environment variables, how to export keys from a profile or CI, and what carina init records."
---

The `aws` and `awscc` providers read AWS access keys from three environment variables and nothing else:

- `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY` (both required)
- `AWS_SESSION_TOKEN` (optional, needed for temporary credentials)

The providers do not read `AWS_PROFILE`, `~/.aws/config`, `~/.aws/credentials`, the IAM Identity Center (SSO) token cache, `credential_process`, web identity files, or the ECS and EC2 metadata endpoints. Carina itself does not resolve AWS credentials for providers either. If you normally use a named profile or SSO, export that profile's keys into the environment before running Carina, as shown below.

The [S3 state backend](/guides/state-management/) is different: Carina reads and writes state with its own AWS SDK client, which uses the full AWS default credential chain, including `AWS_PROFILE` and SSO profiles. A command that works for state access can therefore still fail at the provider when the keys are not exported.

## Exporting keys from a profile

With the AWS CLI, export the profile's current credentials into the shell:

```bash
eval "$(aws configure export-credentials --profile development --format env)"
carina plan
carina apply
```

For an IAM Identity Center profile, log in first with `aws sso login --profile development`, then run the same `export-credentials` command. Carina never starts a login itself.

With [aws-vault](https://github.com/99designs/aws-vault), run Carina under `aws-vault exec`, which sets the three variables for the child process:

```bash
aws-vault exec development -- carina plan
aws-vault exec development -- carina apply
```

## CI

In CI, put the keys in the environment of the step that runs Carina. With GitHub Actions and OIDC, `aws-actions/configure-aws-credentials` exchanges the workflow's identity token for a role session and exports `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` and `AWS_SESSION_TOKEN` to later steps:

```yaml
permissions:
  id-token: write
  contents: read

steps:
  - uses: aws-actions/configure-aws-credentials@v4
    with:
      role-to-assume: arn:aws:iam::123456789012:role/carina-plan
      aws-region: ap-northeast-1
  - run: carina init --locked
  - run: carina plan
```

Other CI systems work the same way as long as the three variables are set when Carina starts. Do not copy profile files or credentials into the repository or the provider directory.

## No refresh during a command

Each provider instance reads the keys once, when Carina initializes it at the start of `plan`, `apply`, `destroy` or `state refresh`. Carina does not refresh them while the command runs. Temporary credentials must therefore remain valid until the command finishes; when a long `apply` is expected, request a role session long enough to cover it.

If a provider block sets `assume_role`, the provider uses the exported keys to call STS and manages the assumed-role session itself.

## Region

The providers take the region from the `region` attribute of each provider block, not from `AWS_REGION`, `AWS_DEFAULT_REGION` or the profile. When `region` is omitted, the providers use `ap-northeast-1` without a warning, so set it explicitly (`source` and `version` are omitted from these examples):

```crn
provider aws {
  region = aws.Region.ap_northeast_1
}
```

Use a named instance for resources in another region; each instance uses its own `region` and `assume_role` with the same keys:

```crn
let us = provider aws {
  region = aws.Region.us_east_1
}
```

## When the keys are missing

`plan`, `apply`, `destroy` and `state refresh` stop when the provider initializes, before any AWS API call:

```text
Error: Provider: aws
Error: provider aws: no AWS credentials: AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY are not set.
Error: Providers read keys only from AWS_ACCESS_KEY_ID, AWS_SECRET_ACCESS_KEY and AWS_SESSION_TOKEN; a profile named in AWS_PROFILE is not used by providers, even though the S3 state backend can use it.
Error: Export the keys first, for example:
Error:   eval "$(aws configure export-credentials --profile <profile> --format env)"
Error: or run carina under `aws-vault exec <profile> --`.
Error:   operation: initialize
```

When only one of the two keys is set, the first line names the missing one, for example `AWS_SECRET_ACCESS_KEY is not set (AWS_ACCESS_KEY_ID is set).` The values themselves never appear in the message. A session token alone counts as both keys missing.

`validate` and the LSP do not read the keys, so they work without credentials.

## Consent at `carina init`

The variable names are declared by the provider component, and `carina init` records your consent to them in `carina-providers.lock` before any command may read them. `init` reads only the declaration from the component; it does not read the variables' values.

- A provider installed from the registry, such as `source = 'carina-rs/aws'`, whose verified signature belongs to the `carina-rs` organization, is consented automatically.
- Any other source asks `Allow? [y/N]` on a terminal. This includes a GitHub source such as `github.com/carina-rs/carina-provider-aws`, which is not signature-checked, and a local `file://` build. In a non-interactive run, name the source with `--accept-credentials <SOURCE>` or `CARINA_ACCEPT_CREDENTIALS`:

```bash
carina init --accept-credentials file:///abs/path/carina-provider-aws.wasm \
  --accept-egress file:///abs/path/carina-provider-aws.wasm
```

A local build also needs [egress consent](/reference/cli/init/#provider-egress-consent) for the AWS host names it declares. A provider can use the keys it receives for anything they allow while it runs; see [Provider Sandbox](/guides/provider-sandbox/) for what the sandbox does and does not limit. See [Provider credential consent](/reference/cli/init/#provider-credential-consent) for what the lock records and when consent must be renewed.

To read keys from other variable names, set the provider's credential attributes with `env(...)`. An authored name replaces the default list for that attribute and needs no additional consent:

```crn
provider aws {
  region = aws.Region.ap_northeast_1
  access_key_id = env('PROD_AWS_ACCESS_KEY_ID')
  secret_access_key = env('PROD_AWS_SECRET_ACCESS_KEY')
}
```

## Private network addresses

A provider's requests are refused when the destination host name resolves to a private address (`10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`, `100.64.0.0/10` or `fc00::/7`). This applies to every provider and cannot be configured. In practice it affects networks that use VPC interface endpoints with private DNS enabled, where the AWS API host names resolve to endpoint addresses inside the VPC. Requests then fail with:

```text
provider 'aws' (carina-rs/aws) request to sts.ap-northeast-1.amazonaws.com was denied: the destination host resolved to a private address (10.0.1.25; private ranges: 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16, 100.64.0.0/10, fc00::/7). This happens when a private DNS zone answers for the service's host name, for example a service endpoint inside a private network.
```

Run Carina from a network where the AWS API host names resolve to public addresses.

## KMS reference planning permissions

When a KMS reference differs from the value returned by the service, planning resolves both values to key identities before deciding whether an update or replacement is needed. Key ARNs need no lookup. Key IDs, alias names, and alias ARNs require `kms:DescribeKey`. Identical concrete values and values deferred until apply need no lookup. Validation and LSP diagnostics remain offline.

Grant `kms:DescribeKey` to the effective identity of each routed provider instance, including its assumed role. The KMS key policy must also authorize the lookup. Cross-account references require authorization in the target account's key policy and the caller's IAM policy. Bare key IDs and aliases use the instance's region and credentials; qualified ARNs retain their own region and account.

This permission is required whenever a lookup is needed. Access denials, credential failures, transient failures, and invalid references abort planning with exit code 1 and produce no executable saved plan. A missing desired reference is also an error. A current reference that no longer resolves is shown as a difference so that an update can repair it.

Resolving an AWS-managed alias such as `alias/aws/ecr` uses `DescribeKey` directly. On first use, this call can initialize the service's AWS-managed key during planning. There is no alias precheck or special success for an alias that cannot be found.

Resolved key ARNs are comparison-only. Resource payloads and state retain their raw values. A normal `apply` resolves references again when it re-plans; applying a saved plan uses its raw effects under the existing saved-plan contract.

## Decrypting KMS ciphertext

The `aws` provider declares a `kms.decrypt` function. Call it through a provider instance inside `secret(...)`. With the default instance:

```crn
password = secret(aws.kms.decrypt('AQICAH...'))
```

The call uses that instance's keys, region and `assume_role`, and takes an optional key ID as its second argument:

```crn
password = secret(us.kms.decrypt('AQICAH...', 'alias/app'))
```

The identity needs `kms:Decrypt` on the key. See [Provider functions](/reference/dsl/built-in-functions/#provider-functions) for where calls may appear and when they run.
