# Known divergences

Every divergence the conformance report prints, traced to its cause in the reference CLI.
Regenerate with `cargo run -p awsc-conformance`.

## Current state: ZERO surface divergence, and a deliberate superset

| | |
|---|---|
| Operations compared | 19,452 |
| Argument sets matching exactly | **19,452 (100.00%)** |
| Operations the reference has and we lack | **0** |
| Services fully conformant | **427 of 427 compared** |
| Operations we expose that the reference hides, by design | 22 |
| Excluded models (in aws-sdk-rust, not shipped by the CLI) | 4 |
| Corpus services with no aws-sdk-rust model | 11 |

Nothing the reference offers is missing, and every argument set matches. The 22 extras are
the event-stream operations botocore removes only because it cannot decode
`vnd.amazon.eventstream` — `lambda invoke-with-response-stream`, `kinesis
subscribe-to-shard`, `bedrock-runtime converse-stream` and the rest. We can decode it, so
we keep them; they are listed in `customizations::EVENT_STREAM_OPERATIONS`.

Three gates, and it is worth being clear about what each one does *not* cover:

- `conformance_does_not_regress` counts diverging **argument sets** only
  (`MAX_DIVERGING_OPERATIONS = 0`, `MIN_EXACT_ARG_RATIO = 1.0`).
- `no_operations_are_missing_or_unexpected` covers whole operations, which the first gate
  cannot see: it only compares operations present on both sides, so a command could vanish
  entirely and leave it green. Extras are permitted only where they *equal* the
  event-stream table — a real extra cannot hide inside the exemption, and a table entry
  that stops being derived is caught too.
- The report binary (`cargo run -p awsc-conformance`) prints the extras separately and
  exits zero when nothing else diverges, so it is safe to gate CI on.

New divergence means a regression or upstream drift after refetching; fix or regenerate
the data files rather than raising a gate.

Surface derivation pipeline (all inputs generated from the reference, none hand-edited):

1. Generic model derivation — members via `xform_name`, boolean `--no-` pairs, EC2
   single-bool-struct pull-up, streaming-blob `outfile` + universal-flag suppression,
   universal + pagination injections (`data/paginators.json`)
2. Waiters from botocore's catalogue (`data/custom-surface.json .waiters`) with
   pre-patch args
3. Removals, renames, aliases (`data/customizations.json`), then per-op patches
   (`data/custom-surface.json .modeled_arg_patches`)
4. Custom `BasicCommand`s (`data/custom-surface.json .custom_commands`)

Still unmeasured by this harness: the 8 model-less top-level commands (`s3`, `configure`,
`ddb`, `history`, `login`, `logout`, `update`, `cli-dev`), argument *types*/shorthand
behaviour (needs the `awsc` binary), and `_UNDOCUMENTED` marks (corpus captures names
only). Of those eight, `s3` and `configure` are implemented and verified by direct
comparison against the reference binary instead — see "The `aws configure` tree" below.

---

## Runtime divergences (the `awsc` binary)

Surface conformance says nothing about execution. These are behaviours verified against
the reference while building the STS vertical slice.

### Matched

- **SigV4** — canonical request, string-to-sign and signature reproduce botocore
  byte-for-byte, pinned offline by `tests/golden/sigv4-sts-get-caller-identity.json`.
  Only `content-type`, `host`, `x-amz-date` (and `x-amz-security-token` when present)
  are signed; user-agent and the `amz-sdk-*` retry headers are sent unsigned.
- **Request body** — `Action=GetCallerIdentity&Version=2011-06-15`, byte-identical.
- **Service error format** — `aws: [ERROR]: An error occurred (Code) when calling the
  Op operation: Message`, exit 254.
- **Exit codes** — the taxonomy in `awscli/constants.py:14-17`: 0 success, 252 parameter
  validation, 253 configuration, 254 client/service, 255 general. Note bare `awsc` with
  no arguments is **252**, while an explicit `help` is 0.
- **Missing region** — exit 253 with the reference's exact wording, *and* only for
  services that actually need one (see below).

- **Endpoint resolution** — `smithy.rules#endpointRuleSet` is fully interpreted, and the
  implementation passes **AWS's own conformance suite: 14,112 of 14,112 cases across all
  431 services** (`cargo test -p awsc-runtime --test endpoint_rules`). That covers
  dualstack, FIPS, global endpoints, per-partition DNS suffixes, S3 virtual-host vs
  path-style, and the auth-scheme overrides where the signing region differs from the
  endpoint region.

  Two things the rulesets do *not* encode, both taken from botocore instead:

  - **`aws.partition` data** — vendored from `partitions.json` into `data/partitions.json`.
  - **The no-region fallback.** With no region configured, botocore substitutes a
    service's `partitionEndpoint` from the legacy `endpoints.json` and only raises
    NoRegionError if the service has none (`botocore/regions.py:274-281`). This is why
    `sts get-caller-identity` succeeds with no region — resolving `aws-global` to
    `https://sts.amazonaws.com` while signing `us-east-1` — but `ec2 describe-regions`
    does not. 57 service/partition pairs across 7 partitions; kept per-partition because
    the pseudo-region genuinely differs (`aws-global` vs `aws-cn-global`).

  Not yet wired: service-specific ruleset parameters beyond the four universal builtins
  (S3 path-style/accelerate, `AWS::Auth::AccountIdEndpointMode`, `UseGlobalEndpoint`)
  take their declared defaults, which is what the reference uses absent explicit
  configuration.

- **Credential chain** — implemented: environment variables, static profile keys,
  **SSO** (both the `sso-session` and legacy inline forms), **`credential_process`**,
  **ECS/EKS container roles**, and **IMDSv2**. Verified end to end: a live
  `awsc sts get-caller-identity --profile <credential_process profile>` produces output
  **byte-identical** to the reference.

  Chain order follows botocore's `create_credential_resolver` exactly, including three
  behaviours that are easy to get backwards:

  - An **explicitly-selected profile removes the environment provider entirely**
    (`credentials.py:92` + `:151-171`). Without this, `--profile foo` would silently
    authenticate as whatever `AWS_ACCESS_KEY_ID` happened to be exported.
  - **`role_arn` outranks static keys in the same profile** — assume-role sits at chain
    position 2, ahead of every profile-based provider.
  - Static keys in `~/.aws/credentials` beat `credential_process`, which beats static
    keys in `~/.aws/config` (positions 5/7/8). The two files are therefore kept separate
    rather than merged, since a merged view cannot express that ordering.

  **assume-role** is implemented: `source_profile` (recursive, so role chaining works,
  guarded against cycles), `credential_source` (`Environment`/`EcsContainer`/
  `Ec2InstanceMetadata`, matched case-insensitively), and web identity (unsigned
  `AssumeRoleWithWebIdentity`). Session name defaults to `botocore-session-<epoch>` and is
  excluded from the cache key when generated. Results are cached in `~/.aws/cli/cache`
  using botocore's key — `sha1` over JSON with **Python's** `", "`/`": "` separators —
  so the cache is shared with the reference in both directions.

  **SSO token refresh** is implemented: a token inside the 15-minute window is renewed via
  unsigned `sso-oidc:CreateToken` against `sso_region` and written back to the shared
  cache.

  Both of the reference's distinct SSO failure messages are reproduced verbatim, because
  which one appears depends on the path: a locally-detected expiry gives botocore's
  `TokenRetrievalError` wording, while a portal 401/403 gives `UnauthorizedSSOTokenError`.

  Verified byte-identical to the reference (stdout, stderr and exit code) across five
  paths: assume-role failure, `credential_process` success, expired SSO, unknown profile,
  and rejected static credentials.

  Still outstanding: the initial SSO **login** flow (`aws sso login`; the cache is shared,
  so the reference's login works), `aws login` / `login_session`, and MFA input is not
  hidden the way the reference's `getpass` hides it.

- **`ecs execute-command` and `ssm start-session`** hand a successful response to
  `session-manager-plugin` and do not print it. The session token and stream URL are
  the plugin's arguments (or, for an SSM plugin newer than 1.2.497.0, the
  `AWS_SSM_START_SESSION_RESPONSE` environment variable) and are not written to stdout
  or logged. The parent ignores SIGINT, SIGQUIT and SIGTSTP while the plugin runs.
  A missing plugin exits 255 with the reference's "SessionManagerPlugin is not found"
  message. ECS checks for the plugin before ExecuteCommand; SSM calls TerminateSession
  when the plugin is absent after StartSession.

  Three deliberate differences from the reference: the process exits with the plugin's
  status (the reference raises `CalledProcessError` and exits 255); a plugin killed by
  a signal exits 128 plus the signal number; and a container with no runtime id is an
  error rather than a target ending in `_None`.

### Outstanding

- **Protocols** — all six AWS wire protocols are implemented and verified
  **byte-identical against live AWS**: `awsQuery` (sts), `ec2Query` (ec2),
  `awsJson1_0` (dynamodb), `awsJson1_1` (logs), `restJson1` (lambda), `restXml` (s3api).
  `rpcv2Cbor` is refused by name.

  Three details that would silently corrupt requests if guessed:

  - **Request bodies are rendered with Python's `json.dumps` separators** (`", "` /
    `": "`), not compact JSON. The body is hashed into the SigV4 signature, so a compact
    encoding signs a different request.
  - **`targetPrefix` cannot be derived.** The Smithy models omit it; the service shape
    name matches for 149 of 152 awsJson services but not for `cloudtrail`,
    `codeconnections` or `codestar-connections`, which use a fully-qualified prefix.
    Vendored in `data/protocol-metadata.json`.
  - **S3 requires an explicit `x-amz-content-sha256` header**, unlike every other
    service, which accepts the payload hash appearing only inside the canonical request.

  Reproduced botocore behaviours that differ from the Smithy spec: `awsJson` ignores the
  `X-Amzn-Errortype` header (only `restJson1` reads it); `restXml` sends no
  `Content-Type`; error codes are normalised colon-first then hash-last. Blobs are NOT
  base64-decoded on output, because the CLI replaces botocore's decoder with `identity`.

- **Pagination** ✅ — auto-pagination for the 3,279 operations that need it, verified
  byte-identical live including `--no-paginate`, `--max-items`, `--page-size` and
  `--starting-token`.

  Details that are not guessable:

  - `non_aggregate_keys` come from the **first page only** and are emitted even when
    absent, which is why `s3api list-buckets` prints `"Prefix": null`.
  - Result keys accumulate **by type**: lists concatenate, integers **sum** (dynamodb
    `Count`), strings **concatenate** (rds `LogFileData`), maps and structures keep the
    first page and drop the rest.
  - Only `result_keys[0]` — the primary — counts against `--max-items` or gets truncated;
    secondary keys accumulate in full.
  - `NextToken` is **botocore's own token**, `base64(json.dumps({input_token: value, ...,
    boto_truncate_amount: n}))`, not the raw service token. Verified interoperable in both
    directions: the tokens are byte-identical and each CLI resumes from the other's.
  - `boto_truncate_amount` is how many items of the cut page were already returned; a
    resume skips exactly those, and offsets compose across successive resumes.

- **Argument layer** — implemented: the **shorthand parser** (a port of the
  recursive-descent grammar, including the backtracking that makes `foo=a,b,c=d` split
  into `foo=[a,b]` plus `c=d`), `file://`/`fileb://` expansion **before** shorthand or
  JSON parsing, the JSON short-circuit (a value starting with `[` or `{` disables
  shorthand entirely, with no fallback if the JSON then fails), model-driven scalar
  coercion, `--cli-input-json`/`--cli-input-yaml`, and `--generate-cli-skeleton input`.

  `--cli-input-*` is a **shallow, top-level-key-only, non-clobbering fill**: command-line
  arguments win, and a key an argument set discards the document's value wholesale rather
  than deep-merging.

  **`--cli-input-yaml` reads YAML 1.2, not 1.1** (`crates/awsc/src/yaml.rs`). The
  reference loads it with `ruamel.yaml`'s `YAML(typ='safe', pure=True)`, which is a 1.2
  loader — and almost everything written about YAML in Python describes PyYAML's
  `safe_load`, which is 1.1. The versions disagree about ordinary documents: under 1.1
  `yes`/`no`/`on`/`off` are booleans and `017` is octal 15; under 1.2 they are the strings
  `"yes"`…`"off"` and the number 17. A reader built from the wrong version reads every
  document happily and sends different values than `aws` does, so the rules were not
  transcribed from prose: `scripts/extract-yaml-input-cases.py` runs the reference's own
  loader over a corpus and records its answers as `tests/golden/yaml-input-cases.json`,
  which the reader is tested against. Three rounds of 4,000 randomly generated documents
  were compared the same way; the reader now agrees on all but one, a folded block scalar
  containing a more-indented line followed by a blank one.

  Four behaviours in there are worth knowing because each looked like a bug first:

  - `017` matches the *octal* branch of ruamel's integer regex and is then built by
    Python's `int()`, which reads it as **decimal**. Construction wins over resolution.
  - A block scalar's trailing newline follows the document's: `a: |\n  x` is `"x"`, and
    `a: |\n  x\n` is `"x\n"`.
  - A more-indented line continues a plain scalar even when it looks like structure —
    `a:\n- x\n  - y` is the one-item list `["x - y"]` — but a `: ` on such a line is an
    error, even inside what looks like a flow collection.
  - The loader builds a Python `dict`, where `True == 1`, so a mapping with both `true:`
    and `1:` is a **duplicate key** and refused, though JSON would keep them apart.

  Two divergences remain. A **timestamp stays a string**: ruamel resolves `2020-01-01` to
  a `datetime.date` and JSON has no date, so the source text is kept — which every AWS
  timestamp member accepts, and which only differs for a timestamp handed to a *string*
  member, where the reference errors and we send the text. And constructs the reference
  accepts but this reader does not implement are **named rather than approximated**:
  explicit keys (`? key`), `%YAML` directives (which can switch the document back to 1.1
  and change the meaning of every scalar under it), and the `!!set`/`!!omap` tags. Those
  report what is unsupported instead of the reference's bare `Invalid YAML received.`;
  anchors, aliases, merge keys and the scalar tags are all implemented.

  The two `--cli-input-*` error messages name their flag **differently on purpose**:
  `Error parsing parameter 'cli-input-yaml': Invalid YAML received.` for a document that
  will not parse, and `Error parsing parameter '--cli-input-yaml': Invalid type: expecting
  map, received <class 'list'>` for one that parses to the wrong thing. The reference
  builds the first `ParamError` from `self.name` and the second from `self.cli_name`.

  `--generate-cli-skeleton output` now works too, including the quirk that makes it a
  *checking* mode: the reference stubs the generated skeleton as the response and the
  stubber validates it against the output shape, so a placeholder that violates that
  shape's own constraints fails. `sts get-caller-identity --generate-cli-skeleton output`
  is exactly that — the generated `Arn: "Arn"` is 3 characters against a minimum of 20.

  Refused rather than approximated: `--generate-cli-skeleton yaml-input`, which annotates
  every member with `# [REQUIRED] <documentation>`. The two hardcoded shorthand
  back-compat cases (the `firehose`/`workspaces`/`elb` list-of-single-member expansion,
  and the `{"Value": x}` form) are also not ported.

- **Parameter validation** ✅ — required members, types, and minimum length/range, with
  every error collected rather than just the first.

  Two behaviours worth stating because they are counter-intuitive:

  - **Only `min` is ever checked, never `max`.** botocore's `range_check` tests the lower
    bound and returns; an over-long or over-large value goes to the service.
  - **Required flags are enforced at the argument-parsing layer**, before model
    validation, with argparse's wording (`the following arguments are required:
    --role-arn`) and a usage block — a different message from the model-level "Missing
    required parameter" that would otherwise fire. Suppressed when `--cli-input-*` or
    `--generate-cli-skeleton` is present, since those supply the parameters.

- **Retries** are not implemented (the reference defaults to `standard` mode).



- **Output formats** ✅ — all six (`json`, `text`, `table`, `yaml`, `yaml-stream`, `off`),
  verified byte-identical live across a 20-case format matrix.

  Non-obvious details reproduced:

  - **table**: the title is the **API** operation name (`GetCallerIdentity`), not the CLI
    spelling. The terminal width does not cap the table — it only decides whether a wide
    single-row section is reformatted into two-column `[header, value]` rows; after that
    the table renders at its natural width and can overflow. A dict with exactly one
    scalar key gets that vertical form with no header row.
  - **yaml**: keys sorted, sequence dashes **flush with the parent key** rather than
    indented under it, single quotes (with `''` doubling), timestamp-shaped strings
    quoted so they do not read back as dates, and plain scalars folded at the first space
    **past** column 80 with continuations at the scalar's own indent.

  `text` reproduces the unobvious rules: keys are never printed, scalars are emitted
  **sorted by key name** (not model order), a nested container is labelled with its own
  key **uppercased** with no depth encoding, a dict with no scalar members emits no label
  line at all, and scalars use Python's spellings (`True`/`False`/`None`). Empty
  containers emit nothing, not even a newline.

  **Known divergence:** the reference's text formatter is *unbuffered* — it formats each
  page separately and then formats the resume token as a pseudo-page. With
  `--output text --max-items N --query ...`, `--query` is applied to that pseudo-page too
  and prints a spurious `None` line. We merge pages first and format once, so we omit it.
  Everything else about `text` matches, including with `--query`.

- **`--query`** ✅ — JMESPath via the `jmespath` crate. Applied after the pagination merge
  and after `ResponseMetadata` removal, matching the reference's ordering, and validated
  at parse time so a bad expression fails before any API call.

  One compatibility shim: a JMESPath literal is `` `json` ``, so a string literal is
  strictly `` `"us-east-1"` ``. Python's implementation also accepts the unquoted
  `` `us-east-1` ``, which most published AWS CLI examples use. Literals whose contents
  are not valid JSON are quoted before compiling.

- **Global arguments** ✅ — every one the reference declares is now accepted. `--query`,
  `--no-sign-request`, `--cli-read-timeout`, `--cli-connect-timeout`, `--debug`,
  `--version`, plus `--color`/`--no-cli-pager`/`--no-cli-auto-prompt` accepted as genuine
  no-ops (we neither colour, page, nor prompt).

  Refused rather than ignored, because obeying the flag is the whole point of it:
  `--no-verify-ssl` and `--ca-bundle` (silently verifying when asked not to would
  misrepresent the request), and `--cli-auto-prompt` (answering as though it were absent
  would run a command the user expected to edit first).

- **`--cli-binary-format`** ✅ — and this was a live *correctness* bug, not just an absent
  flag. v2 defaults to `base64`: a blob argument is already base64 and is **decoded** on
  the way in. We were implementing v1's `raw-in-base64-out` unconditionally, so
  `kms encrypt --plaintext <base64>` and `lambda invoke --payload <base64>` both sent the
  base64 of the base64.

  Blob inputs are now normalised to base64 text at the argument layer — the reference's
  `Base64DecodeVisitor`, with the one change that a `serde_json::Value` cannot hold bytes,
  so the canonical form is the encoded text and the protocols that want raw bytes (CBOR,
  and a blob payload) decode it back. Three things fell out of it:

  - `fileb://` no longer corrupts binary. It was read through `String::from_utf8_lossy`,
    which turns every non-UTF-8 byte into U+FFFD; it is base64-encoded from the raw bytes
    now, and skipped by the normalisation exactly as the reference skips it (`fileb://`
    yields `bytes`, and its visitor only touches `str`).
  - A blob value no longer takes the JSON short-circuit. `--payload '{"a":1}'` is not a
    document to parse but a bad base64 string, and the reference says so —
    `Invalid base64: "{"a":1}"`, exit **255**, because that error matches no handler and
    falls through to the general one.
  - Streaming members are untouched: their argument is a path to send from, not a value.

  Verified by capturing the reference's own request bytes: `kms encrypt` in both formats,
  and `lambda invoke --payload` as `fileb://`, as literal base64, and as invalid base64,
  all reproduce byte for byte.

- **`--cli-error-format`** ✅ — all six styles (`legacy`, `json`, `yaml`, `text`, `table`,
  `enhanced`), resolved from the flag, then `AWS_CLI_ERROR_FORMAT`, then the profile's
  `cli_error_format`, then `enhanced`. All six verified byte-identical against the
  reference.

  Two things make it smaller than six styles suggests. The four data formats are the
  ordinary output formatters pointed at stderr with the pseudo-operation name `error`. And
  an error with no structured record — anything reaching the general handler — ignores the
  setting entirely and prints the plain line, which is why `--cli-error-format json` cannot
  swallow a general failure.

  `legacy` is *not* `enhanced` without the extras block: it prints the record's own
  message, where `enhanced` prints it behind the `An error occurred (Code): ` wrapper. The
  two agree only for a service error, where `ClientErrorHandler` overrides the fallback.

  Known shortfall: the reference also copies across fields the *error shape* models beyond
  code and message (`RetryAfterSeconds` and the like), which our error parser does not
  retain. Those fields are absent rather than wrong, and `enhanced`'s "Additional error
  details" block is therefore only ever emitted for records that do carry them.

  This also exposed a gap in the YAML formatter: it folded plain scalars at `best_width`
  but not quoted ones, so a long quoted message ran past column 80. The emitter applies the
  same rule to every quoting style, and it does now too.

Historical note: the six-model sample reported 96.9% — misleadingly high, because its
dominant divergence causes had already been fixed. Divergences cluster in services with
unported customizations, so ratios from partial coverage overstate conformance.

Reference paths below are relative to
`/opt/homebrew/Cellar/awscli/2.36.22/libexec/lib/python3.14/site-packages/awscli/`.

---

## Resolved

### Service command names are not derivable ✅ fixed

The `aws <command>` name is botocore's **data-directory name**
(`clidriver.py:491-500` → `botocore/loaders.py:260-290`), which Smithy models don't carry.
Measured against all 430 services:

| candidate rule | correct |
|---|---|
| `endpointPrefix` | 308/430 (71.6%) |
| `sdkId` lowercased, spaces removed | 273/430 (63.5%) |
| `sdkId` lowercased, spaces → hyphens | 378/430 (87.9%) |

`endpointPrefix` — our original choice — would have renamed `aws cloudwatch` to
`aws monitoring` and been wrong for 122 services. Fixed by generating an
`sdkId` → command mapping from the reference (`scripts/extract-service-names.py` →
`data/service-names.json`). `serviceId` is unique across all 430 services and equals
Smithy's `sdkId`, so the join is exact. This also captured the CLI-layer renames for free.

### `AWS_ENDPOINT_URL` ✅ partly fixed

`--endpoint-url` redirects only the service the user named, which is right — but it left
no way at all to redirect the *second* service a custom command calls (`emr-containers`
asking EKS for a cluster, `dlm` asking IAM). The reference resolves an endpoint from
`AWS_ENDPOINT_URL_<SERVICE>` then `AWS_ENDPOINT_URL`, below `--endpoint-url` and above the
ruleset, and that half is now implemented (`Globals::for_service`). The service key is the
service id upper-cased with every non-alphanumeric character turned into `_`, so
`elastic-beanstalk` reads `AWS_ENDPOINT_URL_ELASTIC_BEANSTALK`.

**Not implemented**: the `services` section of the config file and
`ignore_configured_endpoint_urls`. Those are config-file plumbing rather than a different
answer, so a user who sets neither sees identical behaviour.

### Universal and pagination flags ✅ fixed

`--cli-input-json` / `--cli-input-yaml` (`customizations/cliinput.py:23-41`) and
`--generate-cli-skeleton` (`customizations/generatecliskeleton.py:27-67`) are injected into
every operation — they are **not** global args. Paginated operations additionally get
`--starting-token` / `--max-items` / `--page-size`
(`customizations/paginate.py:78-231`). Now derived from `smithy.api#paginated`.

### `wait` subcommands ✅ fixed — surface AND behaviour

`customizations/waiters.py:25-44` injects a `wait` command per waiter, named
`xform_name(waiter_name, '-')`.

The surface was derived long ago; **the binary implemented none of them until
2026-09-14**, so all 381 waiters across 71 services reported `Found invalid choice
'wait'`. They now run (`crates/awsc/src/wait.rs`).

**The definitions come from botocore, not from Smithy**, even though the vendored models
carry `smithy.waiters#waitable` traits with the same acceptors. Smithy specifies
exponential backoff between `minDelay` and `maxDelay` and **no attempt limit**; botocore
polls `maxAttempts` times at a fixed `delay` and then fails. A waiter derived from the
Smithy trait would look right and never time out, so `scripts/extract-waiters.py` vendors
botocore's `waiters-2.json` into `data/waiters.json`, joined to CLI names through
`metadata.serviceId` — the same key `service-names.json` already uses, because the
directory names disagree (`codedeploy` → `deploy`, `config` → `configservice`).

Four behaviours worth keeping straight:

- The **first attempt is immediate** and the delay is paid *between* attempts, so a
  resource that is already ready returns without waiting.
- **An error is not necessarily a failure.** `error` acceptors are how "not there yet" and
  "it is gone" are spelled; an error that matches no acceptor is what actually fails.
  `"expected": true` on an error matcher means *any* error, and `false` matches a
  successful response.
- **`pathAll` over an empty list is false**, not vacuously true — a fleet with no
  instances is not a fleet of running instances.
- A terminal failure state exits **255**, not 254: botocore raises `WaiterError` rather
  than reporting the service's own error.

Also new: `Failure` now carries the HTTP status, because 40 of these waiters have `status`
acceptors and a waiter that cannot see the status cannot tell "gone" from "broken".

### Resource lifecycle operations ✅ fixed (found by the full sweep)

Smithy resources bind operations through dedicated lifecycle slots (`create`, `put`,
`read`, `update`, `delete`, `list`), not just `operations`/`collectionOperations`. The
loader skipped them, silently losing **2,249 operations** across the catalogue — invisible
in the six-model sample, whose services attach operations directly. Missing operations
dropped 2,356 → 107 when fixed.

### Smithy prelude shapes ✅ fixed (found by the full sweep)

`smithy.api#Unit`, `smithy.api#String`, `smithy.api#Boolean`, etc. are implicit prelude
shapes — referenced ~14,000 times across the catalogue, never defined in any model file.
Unresolved, they broke 32 models outright (`Unit`) and cost ~300 boolean flags their
`--no-` negative forms (`Boolean`/`PrimitiveBoolean`). The loader now injects the prelude
into the shape index; `Unit` is special-cased as "no input/output" instead.

---

## Outstanding — ordered by leverage

Full-catalogue flag-level attribution of the 227 diverging operations:

| cause | flag instances | fix |
|---|---|---|
| Streaming output (`outfile` + suppressed input flags) | 64 + 70×3 | item 2 |
| `argrename.py` families (`--version` 49, `--lorawan`, `--template-version`, …) | ~120 | item 1 |
| Per-service customizations (EC2 secgroup, bundle, `--count`, rekognition `--image-bytes`, …) | remainder | items 5–6 |

### 1. Argument renames — `customizations/argrename.py`

88 entries keyed `<service>.<operation>.<old-cli-arg>` → `<new>`, with `*` wildcards. The
old name is **removed**, not aliased. Accounts for the largest share of remaining
divergences and is pure data — the highest-leverage item on this list.

Observed in our diff:

| operation | we emit | reference | rename rule |
|---|---|---|---|
| `ec2 create-image` | `--no-no-reboot` | `--reboot` | `ec2.create-image.no-no-reboot` |
| `ec2 create-network-acl-entry` | `--no-egress` | `--ingress` | `ec2.*.no-egress` |
| `ec2 modify-instance-attribute` | — | `--no-disable-api-termination` | `ec2.*.no-disable-api-termination` → `enable-api-termination` |

Note the pattern: several rename the **auto-generated negative boolean form**, so renames
must be applied *after* `--no-` expansion.

Also worth porting alongside: `HIDDEN_ALIASES` (`argrename.py:117-122`, 4 entries) where
both names work — e.g. `--source-server-ids` ↔ `--source-server-i-ds`.

### 2. Streaming output ⇒ positional `outfile`, and no input flags

`customizations/streamingoutputarg.py:25-37` adds a **positional** `outfile` for
streaming-output operations. Critically, `cliinput.py:36-41` and
`generatecliskeleton.py:31-38` then *skip* those operations — so streaming ops have
neither `--cli-input-json` nor `--generate-cli-skeleton`.

Explains `lambda invoke` (missing `outfile`, and we wrongly add all three input flags) and
`logs start-live-tail`. Derivable from Smithy's `streaming` trait on the output member.

### 3. ~~Pagination metadata disagrees between botocore and Smithy~~ ✅ fixed

A genuine **model-dialect divergence** — botocore's `paginators-1.json` and Smithy's
`smithy.api#paginated` disagree about which operations paginate (e.g. botocore has no
paginator for `dynamodb list-imports` or `logs get-log-events` despite the Smithy trait,
and does paginate `dynamodb list-backups` where Smithy says nothing). Unresolvable from
Smithy alone; this was the real cost of the Smithy-models decision.

Fixed by vendoring botocore's paginator data as an overlay:
`scripts/extract-paginators.py` → `data/paginators.json` (353 services, 3,279 entries,
3,104 with `limit_key`, keyed by CLI names, configs verbatim). Surface derivation now
consults the overlay only — never `smithy.api#paginated` — and emits `--page-size` iff
the paginator has a `limit_key`. Result: pagination flag divergence went from
349 missing + 1,455 extra to **zero**, and the full paginator configs (`input_token`,
`output_token`, `result_key`, …) are already in place for the pagination runtime.

Extraction gotcha worth remembering: awscli v2 loads its vendored botocore twice
(`awscli.botocore.*` and, via an import hook, top-level `botocore.*`), producing distinct
exception classes — `botocore.exceptions.UnknownServiceError` is *not* an instance of
`awscli.botocore.exceptions.DataNotFoundError`. Catch from the right module instance.

The injection *semantics* behind these flags (types, shadowing, auto-disable rules,
waiter interaction) were verified separately and are specified in
`docs/pagination-runtime.md` for the args/runtime crates.

### 4. Operation removals — `customizations/removals.py:28-124`

31 operations across 16 services are deleted from the command table. Pure data.

Confirmed in our diff: `ec2 import-instance`, `ec2 import-volume` appeared as "extra ops",
exactly matching the table. Also covers `lambda invoke-with-response-stream` and
`logs get-log-object`.

### 5. EC2 structure-of-single-boolean pull-up — `customizations/toplevelbool.py:35-96`

A `structure` with exactly one boolean member named `Value` becomes `--opt` / `--no-opt`.
EC2 only. Explains the missing `--no-disable-api-stop`, `--no-ebs-optimized`,
`--no-ena-support`, `--no-source-dest-check` on `modify-instance-attribute`.

We currently emit `--no-X` only for genuine `boolean` shapes, so these are missed.

### 6. Per-service argument additions

Hand-written, service-specific. Each is small; there are many.

| customization | adds |
|---|---|
| `ec2/secgroupsimplify.py:31-51` | `--protocol --port --cidr --source-group --group-owner` on `authorize-security-group-{ingress,egress}` |
| `ec2/bundleinstance.py:75-98` | `--bucket --prefix --owner-akid --owner-sak --policy` |
| `ec2/decryptpassword.py:45` | `--priv-launch-key` on `get-password-data` |
| `ec2/addcount.py:44-46` | adds `--count`, **deletes** `--min-count`/`--max-count` |
| `awslambda.py:33-93` | hoists `--zip-file` on `create-function` / `publish-layer-version` |

All five appear verbatim in our current diff.

### 7. The `s3` / `s3api` split

`s3api` carries the ~116 modeled operations. The high-level `s3` is a **separate command
tree** with 9 subcommands (`cp ls mb mv presign rb rm sync website`) and no model
operations at all (`customizations/s3/s3.py:46-47`). They are unrelated trees, not two
views of one service. Deferred to the customization phase.

---

## Not yet measured

- **4 model files map to no reference service**: `cloudwatch-events`, `elastic-transcoder`,
  `sagemaker-runtime-http2`, `transcribe-streaming` — services in aws-sdk-rust that the
  CLI does not ship (superseded or streaming-only). They should be excluded, not shipped.
- **~11 corpus services still lack a vendored model** (438 corpus vs 427 compared) —
  services present in botocore but absent from aws-sdk-rust's model set.
- **8 custom top-level commands** have no model and so cannot be checked this way at all:
  `s3`, `configure`, `ddb`, `history`, `login`, `logout`, `update`, `cli-dev`.
- **107 missing / 79 extra operations** — the custom `BasicCommand` additions
  (`ecr get-login-password`, `eks update-kubeconfig`, `logs tail`, `cloudformation
  deploy/package`, …) and the `removals.py` deletions, respectively.
- **`_UNDOCUMENTED` arguments still parse and work.** They are hidden from help, not
  removed, so a drop-in replacement must keep accepting them. The corpus captures them.
- **Argument *types*** — shorthand syntax, `nargs`, blob/file handling. The corpus records
  flag names only; behavioural conformance needs the `awsc` binary.

---

## The trust store

`--ca-bundle` / `AWS_CA_BUNDLE` first, then the system certificate store, then a
**compiled-in copy of the Mozilla root program** (`webpki-roots`, the same roots
`certifi` ships).

The third step exists because without it a host with no `ca-certificates` package cannot
make a single HTTPS call: every request failed with `no native root CA certificates
found`, and because the TLS configuration is built before the scheme is looked at, that
included requests to a plain `http://` endpoint. Minimal Linux containers are the obvious
case. The reference never had this problem — botocore trusts `certifi`, a bundle shipped
inside the package, and does not consult the system store at all.

**The order is a deliberate difference.** Preferring the system store means a corporate
root installed system-wide is trusted here, where the real `aws` would need
`AWS_CA_BUNDLE` pointed at it. That is a difference in the user's favour, and it keeps
existing behaviour unchanged on hosts that do have a store — only the failing case moved.

Two things follow from having one resolution path (`awsc_runtime::roots`):

- `hyper-rustls`'s own `with_native_roots()` shortcut is gone. It served the common case
  and had no fallback, so there were two code paths and a fix could only reach one.
- The WebSocket client for `ec2-instance-connect open-tunnel` resolves its trust store the
  same way as every HTTP request, rather than loading native certificates itself.

Verified on Ubuntu 22.04 with no `ca-certificates` installed: `sts get-caller-identity`
reaches AWS and fails with `InvalidClientTokenId` — the handshake completed and only the
credentials were wrong. Before the change the same call failed on the trust store.

**A second bug came out of checking `--no-verify-ssl` afterwards**, and is worth recording
because it looks harmless: `WebSocket::close` was shutting down the socket's *write* half
after sending its close frame. TLS is duplex, so a later read can need to write — to
finish a handshake message or answer a key update — and on a write-shutdown socket that
fails with `EINVAL`. Closing the tunnel and then waiting for the peer's close frame is
exactly that pattern, so `open-tunnel` would round-trip its data correctly and then report
`Invalid argument (os error 22)` and exit 255. It is a race, which is why the command's
original verification passed. The shutdown is gone: the close frame is the protocol's
signal and the socket closes when the value is dropped.

---

## Custom commands (first tranche)

Forty-five custom commands are now implemented, each verified by byte-diffing our stdout/stderr
and exit code against the reference. `scripts/compare-custom-commands.sh` reproduces the
comparison; it pins our clock to the reference's via `AWSC_FIXED_TIME`, because presigned
URLs embed a timestamp and would otherwise never compare equal.

| Command | Verified against reference |
|---|---|
| `ecr get-login-password` | live call required; logic pinned to `customizations/ecr.py` |
| `ecr-public get-login-password` | as above; response shape differs (structure, not list) |
| `rds generate-db-auth-token` | byte-identical, 6 cases incl. session token |
| `codecommit credential-helper get/store/erase` | byte-identical, 6 cases |
| `eks get-token` | presigned URL byte-identical; document byte-identical in json/text/yaml/query |
| `configservice get-status` | format strings ported from `getstatus.py`; needs a live account to diff |
| `cloudfront sign` | canned and custom policies verified against `openssl dgst -sha1 -verify` |
| `dsql generate-db-connect-auth-token` (+ `-admin-`) | shares the presign path already byte-diffed for `rds`/`eks` |
| `dlm create-default-role` | all four paths driven against an IAM stand-in |
| `gamelift get-game-session-log` | driven against a GameLift stand-in (rpcv2Cbor) plus a file server |
| `datapipeline create-default-roles` | 13-call IAM sequence driven against a stand-in |
| `datapipeline list-runs` | column widths and pagination driven against a stand-in |
| `servicecatalog generate product` / `provisioning-artifact` | upload + create driven against a stand-in |
| `emr-containers update-role-trust-policy` | dry-run, update and already-present paths against a stand-in |
| `emr-containers create-role-associations` / `delete-role-associations` | every association type against a stand-in |
| `ecs deploy` | six calls across ECS and CodeDeploy driven against a stand-in, appspec hash recomputed |
| `codeartifact login` | all six tools dry-run against a stand-in; npm run for real against a fake `npm` |
| `emr create-cluster` | 18 cases covering both EMR eras and every validation; the assembled request checked on the wire against a stand-in |
| `emr terminate-clusters` / `modify-cluster-attributes` | call order and the inverted member against a stand-in |
| `emr add-steps` | all six step types, both cluster generations, against a stand-in |
| `emr install-applications` | both cluster generations and both rejection messages, against a stand-in |
| `emr create-hbase-backup` / `restore-from-hbase-backup` / `schedule-hbase-backup` / `disable-hbase-backups` | all four argument lists against a stand-in |
| `emr create-default-roles` | the 18-call sequence, three trust policies and the config write, against a stand-in |
| `emr ssh` / `socks` / `get` / `put` | every command line, against a stand-in cluster and fake `ssh`/`scp` |
| `cloudtrail validate-logs` | a genuine openssl-signed three-digest chain validated end to end, plus four tamper cases each caught |
| `cloudtrail verify-query-results` | a real openssl-signed export, plus both tamper paths |
| `deploy register` / `deregister` | both call sequences and the 0600 config file, against stand-ins |
| `deploy install` / `uninstall` | both driven end to end on Ubuntu 22.04 as root, in an `ubuntu:22.04` container against an S3 stand-in |
| `deploy push` | the uploaded bundle read back by Python's own `zipfile`, CRCs and all |
| `ec2-instance-connect open-tunnel` | both modes end-to-end against an EC2 stand-in and a TLS WebSocket echo server; frame and handshake vectors from RFC 6455 |
| `ec2-instance-connect ssh` | every connection-type branch and all eight refusals against stand-ins and a fake `ssh`; the generated key read back by `ssh-keygen -y` |
| `lightsail push-container-image` | the plugin's document byte-for-byte, and all three failure paths, against a fake `lightsailctl` |
| `ecs monitor-express-gateway-service` | 28 rendering, combine and diff cases against the reference's own classes; both view modes and both display modes driven against a stand-in |
| `gamelift upload-build` | three calls against a GameLift stand-in; the upload signed with GameLift's own credentials, bundle read back by `zipfile` |

Facts worth recording, because each contradicts a reasonable assumption:

- **`ecr-public` does not pin `us-east-1`.** Its ruleset is purely region-templated; the
  `us-east-1` that appears everywhere comes from the *documentation examples*.
- **`generate-db-auth-token` signs for `rds-db`**, not `rds`, and always appends the port
  to the URL — but omits `:443` from the *signed* host, so those two strings differ.
- **Presigned URLs emit and canonicalize their parameters in different orders.** botocore
  appends the auth parameters in a fixed insertion order, then recomputes the canonical
  query by sorting the encoded pairs — and `X-Amz-Security-Token` sorts before
  `X-Amz-SignedHeaders`. Emitting in canonical order produces a plausible URL that fails
  to authenticate.
- **`cloudfront sign` is SHA-1, and its base64 is not base64url.** CloudFront specifies
  RSA PKCS#1 v1.5 over **SHA-1** — which is why this is the one place in the tree that
  cannot use the aws-lc-rs already linked in under rustls: that library verifies
  PKCS#1-SHA1 but its *signing* encodings stop at SHA-256, so the `rsa` crate is pulled in
  for this command alone. The encoding then substitutes `+`→`-`, `=`→`_` and `/`→`~`,
  which is **not** base64url (`/`→`_`): base64url produces a URL that looks right and
  fails to authenticate. The custom policy's key order is fixed too — `DateLessThan`,
  `IpAddress`, `DateGreaterThan` — because a reordered document is a different signature.
  Both forms were checked by recomputing the policy and verifying the signature with
  `openssl dgst -sha1 -verify`, which is an oracle independent of this code.
- **`dlm create-default-role` prints nothing twice over, and both are success.** It returns
  `None` when the role already exists *and* when the managed policy is absent from the
  partition, and the reference's display step skips `None` — so a second run of a command
  that worked produces no output at all. Reporting either as an error would be a
  divergence; so would printing an empty document.
- **`--iam-endpoint` is not `--endpoint-url`.** `dlm create-default-role` takes its own
  flag because the global one would also redirect the service call. `gamelift
  get-game-session-log` is the opposite case: gamelift *is* the service named, so the
  global `--endpoint-url` applies to it, and the presigned download that follows is
  deliberately unsigned — the URL carries its own signature and attaching credentials
  would leak them to wherever it points.
- **`datapipeline list-runs` prints something different depending on whether `--output`
  was *passed*, not on what it resolved to.** With no `--output` it uses a layout of its
  own (two lines per run, `%-50.50s` columns that truncate as well as pad); with any
  `--output` it uses the ordinary formatter. `--output json` and no flag at all are
  therefore completely different output, and the parser has to remember that the flag was
  given — the resolved default is not enough to tell them apart.
- **`datapipeline list-runs` defaults to the last four days.** With neither `--start-interval`
  nor `--schedule-interval`, the query window is `now-4d .. now`, so an old pipeline looks
  empty rather than erroring. Its `--status` validator also accepts `shutting_down`, which
  its own help text omits.
- **`servicecatalog generate` builds an S3 URL by hand, and it is not the resolved
  endpoint.** Path-style, `https://s3.amazonaws.com/<bucket>/<key>` in `us-east-1` and
  `https://s3-<region>.amazonaws.com/...` elsewhere — the old hyphenated host, not
  `s3.<region>`. The key is the file's **basename**, so two templates of the same name in
  different directories overwrite each other. And the response is printed as
  `json.dumps(indent=2)` with no trailing newline rather than through the formatter, so
  `--output text` does nothing and the indent is two spaces where everything else uses
  four. One divergence: the reference rejects a region absent from
  `get_available_regions('servicecatalog')`, which needs botocore's per-service endpoint
  lists; we let the call itself fail instead.
- **`emr-containers` hangs on a base36 role name, and it is a bignum.** EMR names its
  service accounts `emr-containers-sa-<framework>-<component>-<account>-<base36>`, where
  the base36 is the role name read as one big-endian integer over its **bytes** and
  re-expressed in base 36 — a 64-character role name is a 512-bit number, so this is long
  division over a byte array rather than anything `u128` can hold. A wrong encoding names
  service accounts that will never match the ones EMR presents, and nothing fails loudly.
  The expected values came from running the reference's own `Base36().encode`; arithmetic
  done by hand got the two-character case wrong.
- **`emr-containers` prints JSON at two different indents.** `update-role-trust-policy
  --dry-run` uses `indent=2` and the association commands use `indent=4`. Also note the
  singular in `emr-container-sa-spark-livy`, which is spelled that way in the reference —
  "correcting" it would name an account Livy does not present.
- **`ecs deploy` hashes what it sends, not what it read.** The appspec is re-serialised
  after the task-definition ARN is spliced in, and the revision's `sha256` is over those
  bytes — hashing the original file would fail every deployment. That serialisation is
  `json.dumps` with its **default separators**, which put a space after `,` and `:`;
  serde_json's compact form omits both, so this is one of the few places the port needs a
  Python-shaped JSON writer. The splice itself is by case-insensitive key lookup
  (`resources` / `properties` / `taskDefinition`), and writes back the spelling the file
  used rather than a normalised one.
- **`ecs deploy`'s wait is not the waiter's.** It is the deployment group's
  `waitTimeInMinutes` plus its `terminationWaitTimeInMinutes` plus ten, clamped to
  [30, 360], passed as a `WaiterConfig` override — so a group configured to wait an hour
  is not cut off after the waiter's own default.
- **`codeartifact login` handles a live credential on every path, and the file writes
  matter more than the API calls.** Files are created `0600` *and* `chmod`ed afterwards,
  because the reference does that for a file that already existed with looser permissions.
  A failed subprocess has the token replaced with `******` in both the command line and
  the captured stderr before anything is printed — the token is an argument to half these
  tools. `--dry-run` prints it **unredacted** on purpose, which the flag's own help says.
  Note `pip` puts the token *in the index URL*, so `pip config set` writes a live
  credential into a plainly readable file; that is the reference's behaviour, not a
  choice made here.
- **`codeartifact login --tool nuget` lists before it configures.** The source name is
  `domain/repository` unless a source already points at that URL, in which case its
  existing name is kept and the command becomes `update` instead of `add`. `dotnet` also
  swaps its positional between the two forms (`add source <url> --name <name>` versus
  `update source <name> --source <url>`), and appends `--store-password-in-clear-text`
  everywhere but Windows, where encryption is available.
- **`emr modify-cluster-attributes` makes one request per attribute, and can half-succeed.**
  Four attributes, four Set* operations, sent in a fixed order — so a command that sets two
  and fails on the second leaves the first applied. `--auto-terminate` is the one place the
  flag and the member are **opposites**: it sets `KeepJobFlowAliveWhenNoSteps` to *false*,
  because the flag says "shut down when idle" and the member says "stay alive". Getting
  that backwards keeps a cluster running and costs money quietly.
- **An EMR step is built differently depending on the cluster's generation, so `add-steps`
  has to ask first.** A *release-based* cluster (EMR 4.x+, which has a `ReleaseLabel`) runs
  `command-runner.jar` with a command name — `spark-submit`, `hive-script`; an *AMI-based*
  one (3.x and 2.x) runs a jar fetched from `s3://<region>.elasticmapreduce/...` and has to
  be told `--hive-versions latest` as well. So the command issues a `DescribeCluster`
  before it can build anything. `Impala` is not a missing type on a release-based cluster,
  it genuinely never existed there, and is refused rather than translated.
- **A `--steps` token is one shorthand document, and the tokens must stay apart.**
  `--steps Type=Hive,Args=[a] Type=Pig,Args=[b]` is two documents; joining them with a
  space makes one malformed one, which is why `custom::take_list` reads the values back out
  of `extras` rather than from the space-joined `parameters`.
- **`emr install-applications` is a 2.x/3.x command and says so.** It installs Hive or Pig
  by adding *script steps*, which is how EMR worked before release labels, so a
  release-based cluster is refused outright rather than translated. Its two rejection
  messages differ on purpose: a known application that cannot be added to a running cluster
  ("HBase cannot be installed on a running cluster") is a different problem from one the
  reference has never heard of ("Unknown application: Nope"), and the user's next move is
  different too. The Hive site-configuration step is `CANCEL_AND_WAIT` where the install
  itself is `TERMINATE_CLUSTER` — a missing site config is recoverable, a missing Hive is
  not. **And its `--base-path` is built with no region**, so it points at `us-east-1` even
  on a `eu-west-1` cluster; that is the reference's bug and it is reproduced rather than
  corrected, because a "fixed" path would fetch something the reference never fetches.
- **The four HBase commands are one step each, always `CANCEL_AND_WAIT`.** A backup that
  cannot start should leave the cluster alone rather than terminate it. Three details:
  `restore-from-hbase-backup` sends `--backup-dir`, *not* the `--backup-dir-to-restore`
  the constants also define; `schedule-hbase-backup` names its interval flags after the
  backup **type**, so the same numbers go out as `--full-backup-time-interval` or
  `--incremental-backup-time-interval`; and an absent `--start-time` is the literal string
  `now` rather than an omitted argument. `disable-hbase-backups` shares the schedule
  command's step name, because both modify the same schedule.
- **`emr create-default-roles` derives its service principal from the resolved endpoint.**
  Not from the region name and not hardcoded: it reads the suffix off the EMR endpoint, so
  the role trusts `elasticmapreduce.amazonaws.com` in the commercial regions and
  `elasticmapreduce.amazonaws.com.cn` in China. A wrong suffix creates a role nothing can
  assume, and nothing fails until a cluster refuses to start. Both host spellings are
  accepted (`elasticmapreduce.<region>.<suffix>` and `<region>.elasticmapreduce.<suffix>`),
  as the reference accepts both. Note the trust document also uses `2008-10-17`, and a
  single principal is a bare string where several are a list.
  It then writes `service_role` and `instance_profile` into the profile's `[emr]` block —
  but **only if neither is already set**, so a second run cannot overwrite a deliberate
  choice.
- **`emr ssh`/`socks`/`get`/`put` exit with `ssh`'s status, not their own**, and print the
  command line before running it — which is safe to print because it carries a key *path*
  and no credential. Three behaviours are easy to lose: `put --src /a/b/c.txt` with no
  `--dest` lands at `c.txt` (the **basename**, not the path) in the home directory;
  `StrictHostKeyChecking=accept-new` is the default but needs OpenSSH 7.6+, so the local
  `ssh` is *asked* (`ssh -G -o …`) rather than version-parsed, and falls back to `=no` with
  a warning; and a user-supplied `StrictHostKeyChecking=` **replaces** that default rather
  than being appended after it, because two `-o` flags for one option are not reliably
  last-wins. A cluster that is still starting is waited for with the `cluster-running`
  waiter, which is the second thing the waiter work paid for.
- **`cloudtrail verify-query-results` is two independent checks, and the order is the
  point.** First every exported file is hashed against `result_sign.json`; only then is the
  sign file's own signature verified. A tampered export is caught by the first with a
  message naming the file; only a tampered *sign file* reaches the second. Reversed, a
  changed data file would be reported as "invalid signature", which sends the reader
  looking in the wrong place. The signed document is the file hashes joined by **single
  spaces in the sign file's order** — not sorted, not the order on disk. The key is matched
  by fingerprint among the keys CloudTrail was using in the **twenty days after** the query
  completed, and a key that does not turn up is a hard failure: an unverifiable export is
  not a verified one.
- **`deploy register` prints a long-term secret access key to stdout and writes it to a
  file**, because the key has to reach the instance somehow and this is the only moment it
  exists outside IAM. That is the reference's design, not a choice made here — but it means
  the config file is created `0600` *and* `chmod`ed afterwards, and it means the command's
  output does not belong in a ticket. Both commands narrate each step (`Creating the IAM
  user... DONE`) because each is a separate API call and a failure halfway leaves real
  resources behind; on failure they print what happened, say how to finish by hand, and
  exit **255**. `deregister` tolerates `NoSuchEntity` on every deletion, so a half
  cleaned-up user finishes cleaning up rather than failing on the first thing already gone,
  and it reads the IAM user name from the **ARN's last segment** rather than assuming it
  matches the instance name.
- **`deploy push` needed a ZIP writer** (`crates/awsc/src/zip.rs`), which
  `gamelift upload-build` will reuse. It writes a deflate archive with the sizes in each
  local header — what `zipfile.ZipFile(..., 'w')` produces — and the test that matters is
  that Python's own `zipfile` reads the result back with `testzip()` clean. Two rules
  decide the contents: paths inside the archive are **relative to `--source`**, so the
  bundle has no leading directory, and `appspec.yml` must be at its root, which is checked
  while walking rather than after uploading. Files are added in sorted order so the same
  tree bundles identically twice running; the reference walks in directory order, which is
  not guaranteed to repeat.
  **One divergence**: Python passes `allowZip64=True` and would keep going past 4 GiB
  where this refuses, explicitly and before the upload starts rather than at the far end
  of one.
- **`ec2-instance-connect open-tunnel` needed a WebSocket client**
  (`crates/awsc/src/websocket.rs`). The reference gets one from `awscrt`, an event-driven
  C library; the runtime's HTTP client is async hyper and cannot hand back the raw stream
  a tunnel needs, so this is a synchronous RFC 6455 client: the `Upgrade` handshake with
  the `Sec-WebSocket-Accept` check, **client-to-server masking** (servers close the
  connection over a missing mask), binary and continuation frames, `close`, and `ping`
  answered with `pong`. The handshake proof and the masked-frame layout are pinned to
  RFC 6455's own examples in sections 1.3 and 5.7 — the only way to know they are right
  without a server.

  Three things about the command itself contradict a reasonable assumption:

  - **A fresh URL is signed per connection.** The tunnel URL is a presigned SigV4 URL for
    `ec2-instance-connect` with a 60-second expiry, so a listener that stayed up for an
    hour could not reuse the first one. Verified: two connections to one listener carried
    different `X-Amz-Date` and `X-Amz-Signature` values.
  - **The endpoint is discovered, not configured.** Given only an instance id, the command
    reads the instance's VPC and subnet, lists the endpoints in that VPC, and prefers one
    in the *same subnet* — falling back to any endpoint in the VPC. A same-subnet endpoint
    avoids a cross-AZ hop for every byte.
  - **`--endpoint-url` does not reach the EC2 calls**, and never reaches the tunnel, whose
    host comes from the endpoint record rather than from a ruleset. For the same reason
    `use_fips_endpoint` is read here directly (`AWS_USE_FIPS_ENDPOINT`, then the profile
    key) rather than coming from the endpoint resolver, which does not implement it: the
    FIPS choice is between the record's `DnsName` and its `FipsDnsName`, and asking for
    FIPS where there is no `FipsDnsName` is a configuration error (253), not a silent
    fallback.

  **Two divergences**, both deliberate:
  - The reference builds the tunnel's TLS context from awscrt's defaults and so ignores
    `--no-verify-ssl` and `--ca-bundle`. Ours honours both. It costs nothing and is what
    makes the command testable against a stand-in.
  - **On local EOF this half-closes instead of spinning.** The reference's stdin reader
    sees `b''` at EOF, does not treat it as closed, and sends empty frames in a tight
    loop. Ours sends a close frame and keeps reading until the server closes, so the last
    reply of a session is not truncated.

- **`ec2-instance-connect ssh` generates a throwaway Ed25519 key per invocation** and
  needed OpenSSH's own key formats (`crates/awsc/src/sshkey.rs`): the
  `ssh-ed25519 AAAA...` authorized-keys line and the `openssh-key-v1` private container,
  both of which the reference gets from `awscrt`. The derivation is pinned to RFC 8032's
  first test vector, and the container to **`ssh-keygen -y`**, which reads our private
  file with OpenSSH's own parser and has to derive the public line we emit — nothing
  about the framing can be wrong and still pass that. The key is written `0400` into a
  directory of its own and removed whether `ssh` succeeded or not, because leaving it on
  disk is the only way this command can leave a credential behind. The base64 is one
  line rather than wrapped at 70 characters, which is what the reference produces and
  what OpenSSH's reader accepts.

  Two behaviours that are not guessable:

  - **`--connection-type auto` decides between direct and tunnel by which addresses the
    instance has**: public IPv4 means direct, a private IPv4 alone means a tunnel, IPv6
    alone means direct. The three explicit types have three *different* preference
    orders — under `direct` the IPv6 address is preferred over the private IPv4, under
    `eice` the private IPv4 comes first and the public address is never used — and
    `--eice-options` on its own is enough to ask for a tunnel. The reference's own
    comment says `auto` may change, which is a reason to pass `--connection-type`.
  - **The `ProxyCommand` re-invokes this binary by its own argv[0]**, not `aws` from the
    PATH, so the tunnel is opened by the build that was actually run, and `--region` and
    `--profile` are carried through into it.

  **One asymmetry worth knowing, and it is the reference's:** `ssh` forwards
  `--endpoint-url` to its EC2 calls and `open-tunnel` does not. Below the flag both fall
  back to `AWS_ENDPOINT_URL_EC2`, as botocore does.

- **`lightsail push-container-image` never calls Lightsail.** It builds a JSON document
  and pipes it to `lightsailctl`, a separate plugin the user installs, which does the
  pushing — so the entire behaviour is the shape of that document and how the process is
  run. Two things about it are easy to get wrong:

  - **The `configuration` block carries the argparse values, not the resolved ones.**
    `output`, `readTimeout`, `connectTimeout` and `cliBinaryFormat` appear *only* when
    their flag was actually passed; the config-file and environment fallbacks the rest of
    the CLI applies do not reach the plugin. `profile`, `region` and `caBundle` are the
    three exceptions, where the reference does fall back to the session — and `profile`
    falls back to the environment only, never to the literal `default` the session would
    otherwise supply. Key *order* matters too, since it is `json.dumps` of a dict built
    in a fixed order.
  - **SIGINT, SIGQUIT and SIGTSTP are ignored while the plugin runs.** Ctrl-C reaches the
    whole foreground process group, so without this both processes die and the plugin
    never gets to clean up the partial upload it is in the middle of.

  A missing plugin and a plugin that exits non-zero both exit **255** with the
  reference's own wording — the second one reports
  `Command '['lightsailctl', '--plugin', '--input-stdin']' returned non-zero exit status
  N.`, which is Python's `CalledProcessError` text rather than an exit-code passthrough.

  **One divergence:** `cliVersion` reports this build's own version
  (`aws-cli-rs/<version>`) rather than claiming to be an `awscli` 2.x. The field exists to
  tell the plugin which CLI invoked it, and this is not that CLI; misreporting it would
  hide a real incompatibility rather than avoid one.

- **`ecs monitor-express-gateway-service` was ported against the reference's own
  classes.** `managedresource.py` and `managedresourcegroup.py` are pure Python, so
  `scripts/extract-ecs-express-cases.py` runs them unmodified — against stub `colorama`
  and `dateutil` modules — and records what they render. `tests/golden/ecs-express-cases.json`
  holds 28 cases covering every status colour, nesting shape, combine and set-diff, and
  the Rust is compared against the reference's output rather than against a reading of
  its source. Three things that corpus pinned down, all of which a hand-port would have
  got wrong:

  - **A duplicate key renders twice, both times showing the *last* value.** A group keeps
    a Python `list` of keys alongside a `dict` of resources, so the repeat survives in
    the order while the value is deduped.
  - **Combining two trees regroups the children by resource type**, in order of each
    type's first appearance — it does not preserve the interleaved input order. And where
    a type has both identified and unidentified members the unidentified ones are dropped,
    since those are the placeholder a revision emits before the resource exists.
  - **The DEPLOYMENT diff is asymmetric on purpose.** A type this side has *without* an
    identifier suppresses every key of that type on the other side: an unidentified entry
    means "this type exists but is not resolved yet", so reporting the other side's
    resolved ones as disassociating would be wrong.

  **A reference bug reproduced rather than fixed:** the nested view renders the
  `Last updated at:` line in **local time** under a `Z` suffix, because the reference
  calls `datetime.fromtimestamp()` with no timezone there while the stream view passes
  `tz=timezone.utc` and is correct. The corpus is generated under `TZ=Asia/Seoul` so this
  is visible rather than hidden, and it records the offset it was generated at so the
  test still passes elsewhere.

  **Two divergences**, both deliberate:
  - **The interactive display is ours.** The reference builds it with `prompt_toolkit`;
    this draws the same thing — a framed scrollable viewport with a spinner and status
    line, `up`/`down` to scroll, `q` to quit — directly with ANSI escapes and raw mode.
    The behaviour and the status line's wording match; the exact borders do not, and on a
    non-Unix terminal interactive mode is unavailable and reports the reference's own
    "requires a TTY" message.
  - **An absent timestamp loses a `combine` instead of raising.** The reference tests only
    the *other* side for `None`, so a `None` on this side against a real timestamp raises
    `TypeError`.

  Worth knowing: **monitoring failures exit 1**, not 254 or 255 — the reference *returns*
  1 from `_run_main` for both a bad display mode and a monitoring error.

- **`deploy install` and `uninstall` act on the machine they are running on**, which is
  the one thing that makes them different from every other command here. They write
  `/etc/codedeploy-agent/conf/codedeploy.onpremises.yml`, install Ruby through the
  distribution's package manager, download the installer from S3 and run it — so they
  require root, and they **refuse to run on an EC2 instance**, detected by the instance
  metadata endpoint answering within one second.

  **Both were driven end to end**, on Ubuntu 22.04 as root: the binary was cross-compiled
  for `aarch64-unknown-linux-gnu` with `cargo zigbuild` and run in an `ubuntu:22.04`
  container against an S3 stand-in serving a fake installer. Verified there: the default
  installer location is right (the stand-in logged
  `GET /aws-codedeploy-us-east-1/latest/install`); a `--agent-installer s3://b/releases/install-1.2`
  is fetched from that key and saved under *the key's* file name, not the system default;
  the downloaded file lands mode `755` and is executed as `./install auto` with
  `AWS_REGION` and the credentials in its environment, `AWS_SESSION_TOKEN` present only
  when there is one; a second install without `--override-config` refuses and changes
  nothing; `uninstall` removes the config file; and a non-root user is refused. The RHEL
  paths and the whole of Windows are still untested — no host for either.

  Three things worth knowing:

  - **A reference bug is fixed rather than reproduced.** `Linux._stop_agent` tests
    `params.not_found_msg not in error` where `error` is `bytes` and the message is a
    `str` — which raises `TypeError` in Python 3. So in the reference, stopping an agent
    that is *not installed* crashes rather than being tolerated, and Windows'
    `"Running" not in output` check raises every time. Reproducing a `TypeError` would be
    absurd, so the comparison is done on decoded text, which is what the code means. This
    is not hypothetical: on Ubuntu 22.04 `service codedeploy-agent stop` prints exactly
    `codedeploy-agent: unrecognized service` and exits 1, which is the path in question,
    and `uninstall` completes cleanly here.
  - **The reference's Ubuntu install cannot work on any supported Ubuntu.** It runs
    `apt-get -y install ruby2.0`, and that package has not existed since Ubuntu 16.04 —
    confirmed on 22.04, where apt answers `E: Unable to locate package ruby2.0` and the
    command exits 255. Reproduced rather than modernised: guessing at a replacement
    package would install something the reference never would.
  - **RHEL 8 and later are not recognised**, by the reference or by this. The check is for
    the literal `Red Hat Enterprise Linux Server`, and `/etc/redhat-release` dropped
    `Server` after RHEL 7 — so a modern RHEL host gets the unsupported-system error.
    Reproduced, because changing it would install an agent on a system the reference
    refuses.
  - **EC2 detection is one unauthenticated GET.** Any failure means "not EC2", including
    the HTTP error an IMDSv2-only instance returns, so such an instance is not detected.
    That is the reference's behaviour: it catches `URLError`, and `HTTPError` is a
    subclass of it.

  **One divergence:** the Windows administrator check. The reference calls
  `ctypes.windll.shell32.IsUserAnAdmin()`; there is no equivalent without a Win32 binding,
  so this runs `net session`, which only an administrator can run.

- **`cloudtrail validate-logs` walks a backwards-linked chain, and the link is inside the
  signature.** CloudTrail writes an hourly digest listing the log files it delivered with
  their SHA-256s; each digest is RSA-signed, and the signed string's **last line is the
  previous digest's signature**. So re-signing one digest in the middle is not enough —
  every digest after it would have to be re-signed too. The command walks from the newest
  digest in range backwards via `previousDigestS3Object`.

  Three consequences that shape the code:

  - **A broken link is not the end of the walk.** A digest with no previous means the
    trail was switched off for a while; the traversal drops to the next-oldest digest S3
    still has and reports the gap rather than stopping. Verified: deleting a digest from
    the middle of a chain leaves the walk reporting `INVALID: not found` and then
    continuing to check the remaining logs.
  - **The log hash is of the *inflated* contents**, so re-compressing a log at a different
    level does not look like tampering — but bytes appended *after* the gzip member do,
    and are reported as `unexpected data after end of compressed stream`.
  - **A digest names its own location**, so a copy of it elsewhere in the bucket is caught
    even though its signature would still verify.

  Verified against a stand-in serving a real, **openssl-signed** three-digest chain: the
  chain validates (`3/3 digest files valid`, `3/3 log files valid`, exit 0), and each of
  four tampering attempts is caught with the reference's wording and exit 1 — a changed
  log (`hash value doesn't match`), a changed digest (`signature verification failed`), a
  deleted digest (`not found`), and bytes appended to a log. `tests/golden/cloudtrail-digest-signature.json`
  keeps an openssl signature so the verification path is covered without a server.

  Two notes on scope: the public key is a base64 **PKCS#1** `RSAPublicKey`, not the
  `SubjectPublicKeyInfo` most tools emit, which is why a bad key is reported as "Unable to
  load PKCS #1 key" rather than as a bad signature; and **organization trails are
  implemented but untested** — the `--account-id` requirement and the
  `describe-organization` lookup are ported, but there was no organization to run them
  against.

  **One divergence:** date parsing. The reference uses `dateutil.parser.parse`, which
  accepts a very wide range of formats. This accepts ISO-8601 timestamps and the compact
  `YYYYMMDDTHHMMSSZ` form that digest keys carry, and reports anything else as
  `Unable to parse date value` rather than guessing — the safer direction for a command
  whose answer is "these logs were not tampered with".

- **`emr create-cluster` serves two eras of EMR, and which flag you give changes what the
  others mean.** `--release-label` (emr-5.x and later) puts applications, EMRFS settings
  and step jars into the request as structured fields, run by `command-runner.jar`;
  `--ami-version` (the 2.x/3.x line) has none of that — applications become bootstrap
  actions and install *steps*, EMRFS becomes a bootstrap action, and steps run through a
  `script-runner.jar` fetched from a regional S3 bucket. Exactly one of the two is
  required. That branch is why the command is 900 lines in the reference.

  Behaviours worth knowing, each of which would otherwise build a different cluster than
  asked for:

  - **`--instance-count 3` is one master and two core**, not three of each: the shortcut
    reserves one node for the master and gives the *remainder* to core.
  - **`BidPrice=OnDemandPrice` is not a price.** It means "spot, at the on-demand rate",
    which the API expresses by making the group `SPOT` and omitting `BidPrice` entirely.
  - **`Tags` is always sent**, even when empty — the reference assigns it unconditionally
    while every other optional field is only set when truthy.
  - **Giving neither `--auto-terminate` nor `--no-auto-terminate` means the latter.** A
    cluster that shuts down the moment its steps finish is not what silence implies.
  - **A switch and its negation together are an error**, not a last-one-wins.
  - **`--emrfs` and `--configurations` cannot both configure `emrfs-site`**, and a child
    EMRFS key without its parent feature (`RetryCount` with no `Consistent`) is refused
    rather than ignored.

  **Shorthand is untyped, and that mattered.** `TargetOnDemandCapacity=1` parses as the
  string `"1"`, which EMR rejects. The reference coerces each argument against its
  declared schema; here the whole assembled request is coerced against the **model's**
  input shape instead, which covers every numeric and boolean field in every structured
  flag at once. Verified on the wire against a stand-in, not just in the assembled
  document.

  **One divergence:** the reference collects missing-application names in a `set` and
  joins it, so their order in the error is arbitrary; ours sorts them, which at least
  makes the message repeatable.

- **`gamelift upload-build` uploads with credentials that are not the caller's.**
  `request-upload-credentials` returns temporary credentials *and* a bucket and key that
  belong to GameLift, so the S3 client is built normally and then has its credentials
  replaced — the caller's own credentials have no access to that bucket at all, and the
  signed PUT carries GameLift's `x-amz-security-token`. Two consequences worth knowing:
  `--endpoint-url` reaches the GameLift calls only, never the upload (the reference passes
  it to the GameLift client alone); and a build id exists from the *first* call onward, so
  a failure during the upload leaves an `INITIALIZED` build in the account. The reference
  leaves it too, and deleting it would throw away the id a retry can reuse. The empty or
  missing `--build-root` check therefore runs before anything is created, and it walks the
  tree — a directory of empty directories is as useless as a missing one. Unlike
  `deploy push` nothing is excluded from the bundle: hidden files are part of a build.
  **One divergence**: the reference reports upload progress per chunk from an s3transfer
  callback and never terminates the line, so its success message lands on the same one.
  We have no per-chunk callback, so only the finished `(100.00%)` line is printed — on the
  same line as the success message, as the reference leaves it.
- **`codecommit credential-helper` is not SigV4.** The canonical request uses the literal
  method `GIT`, an empty canonical query, and an *empty payload-hash field* rather than a
  SHA-256; the timestamp inside the string-to-sign carries no trailing `Z`. The `Z` is
  added only when the timestamp is concatenated with the signature.
- **`eks get-token` prints a trailing blank line**, because the command adds a newline on
  top of the formatter's. Its output does go through `--output`/`--query`, unlike the
  other custom commands here.
- **`eks get-token` with neither cluster flag exits 1**, not 252: the reference *returns*
  a `ValueError` instead of raising it, so Python prints it bare with no `aws: [ERROR]:`
  prefix.

### Found while scoping, and dropped

`s3api get-bucket-lifecycle`, `put-bucket-lifecycle`, `get-bucket-notification` and
`put-bucket-notification` are **not custom commands** — they are ordinary modeled
operations marked `deprecated`, which only hides them from help. They already worked.
`customizations/s3endpoint.py` does not exist in v2 at all.

### Still outstanding

`cloudformation deploy/package`, `logs tail`, `eks update-kubeconfig`,
`configservice subscribe`, and the `s3` tree (`cp`/`sync`/`mv`/`rm`/`ls`), which needs a
concurrent transfer manager with multipart support and is a subsystem rather than a
command.

---

## Custom commands (second tranche)

`configservice subscribe` and `logs tail` are implemented.

`logs tail` notes:

- It is the only custom command that streams, and it writes straight to stdout —
  `--output` and `--query` are ignored, matching the reference.
- The three formats render the timestamp three different ways: `short` has no offset and
  no fraction, `detailed` always shows six fractional digits, and `json` drops the
  fraction entirely when the event lands on a whole second.
- The `--follow` dedup map is keyed by raw epoch millis and pruned to only the newest
  timestamp after each response. That is not a cache: `startTime` is advanced to that same
  millisecond and the bound is inclusive, so without it those events repeat forever.
- `rstrip()` runs on the *assembled* line, so a message ending in whitespace loses it,
  while interior newlines survive and multi-line events stay multi-line.

### Known divergence: `--since` with a naive timestamp

The reference sends anything non-relative to `dateutil`, which reads a timestamp with no
UTC offset (`2026-08-01T10:00:00`) in the machine's **local** timezone — while relative
offsets such as `5m` are computed in UTC. We support relative offsets, epoch seconds, and
ISO 8601 *with* an explicit offset, and refuse a naive timestamp with an explanatory
error. Assuming UTC would silently shift the query window by the local offset, which is
worse than refusing. Closing this needs a timezone database the binary does not carry.
Unparseable values match the reference's wording exactly.

---

## `help`, and telling "no such command" apart from "not ported"

`help` is **deliberately not the reference's**. `aws help` renders reStructuredText into a
man page with `groff` and pipes it through the user's pager; reproducing that byte for byte
would mean shipping a roff pipeline for output nobody diffs. `crates/awsc/src/help.rs`
instead prints plain text on stdout at exit 0, at three levels — `awsc help`,
`awsc <service> help`, `awsc <service> <operation> help` — built from the models, which
carry the same documentation the reference renders (as HTML, converted to text here).
`--help` is accepted at each level too; the reference has no such flag, but it is what
everyone types.

Two things about it are worth keeping:

- **Option names are not re-derived.** They come from `args::flag_for_member`, the same
  function the binder uses, so a flag on a help page is by construction one the parser
  accepts. This codebase has already been bitten by two independent derivations of one
  surface (see "Service command names"), and a help page is exactly where the second
  derivation would go unnoticed.
- **`aws ec2 describe-instances help` used to make an API call.** The word was kept as a
  positional and the command ran. Someone asking to read about an operation got a request
  sent instead; `parse` now catches it before dispatch, except in the hand-written trees
  (`s3`, `configure`, `sso`) where a positional `help` could be a real path or key.

**Unknown-command errors now distinguish three cases**, because reporting all of them as
argparse's `Found invalid choice` was actively misleading — it says the command does not
exist, so the reader goes hunting for a typo in a name that is perfectly correct:

| case | what is said |
|---|---|
| the AWS CLI has no such command | `Found invalid choice`, with `Maybe you meant:` — the reference's wording |
| the AWS CLI has it, we have not ported it | named as an unported custom command, pointing at `awsc <service> help` |
| a customization *argument* we have not ported | named as such, rather than demanding the argument the customization replaces |

**A list-valued flag on a custom command was silently truncated until 2026-09-14.**
`take_args` skipped exactly one token after a flag, because every custom command until then
took single-valued flags. `emr terminate-clusters --cluster-ids j-1 j-2` reported
`Unknown options: j-2`, and — worse, because it was silent — `servicecatalog generate
--tags a b` sent only the first tag. `extras` holds flags and their values and nothing
else (positionals are kept apart), so every non-flag token after an accepted flag belongs
to it, which is what it now assumes.

**`custom_commands` in the surface data is not a list of hand-written commands**, which is
easy to assume from the name and wrong in a way that leaks into user-facing text. It holds
four different things (see `scripts/extract-custom-surface.py`): true `BasicCommand` trees
(`deploy push`, `logs tail`, the wizards), model-derived commands under non-model names
(`rds add-option-to-option-group`), botocore-modelled operations **absent from the Smithy
models** (`s3api get-bucket-lifecycle`, the deprecated form of
`get-bucket-lifecycle-configuration`), and operations whose CLI name comes from botocore's
seeded `_xform_cache` (`mturk list-hits-...`, storagegateway's `*-iscsi-*`,
socialmessaging's 30 `*whatsapp*` calls).

Auditing all 103 against the binary (2026-09-13): **12 were implemented here, 37 already
work as ordinary modelled operations, 50 were genuinely missing, and 4 belong to
`agent-toolkit`, a service absent from our catalogue entirely.** Twelve more landed on 2026-09-14 — `dsql`'s two
token commands, `dlm create-default-role`, `gamelift get-game-session-log`,
`datapipeline`'s two, `servicecatalog generate`'s two, `emr-containers`' three and
`ecs deploy`, `codeartifact login` and thirteen of `emr`'s fourteen `cloudtrail verify-query-results` and `deploy`'s `register`, `deregister` and `push` — leaving 24. So the help page filters its "not implemented" list
by whether the name resolves in the command table — without that it told readers that 37
working commands, every WhatsApp call among them, did not work. And the wording of both the
error and the help section says "no service model describes it" rather than "hand-written",
because for the `s3api` four that would be false.

The second and third read from the same `data/custom-surface.json` the conformance harness
uses, so the list cannot drift from the reference's. `custom::IMPLEMENTED` is the other
half — the commands this build actually dispatches — and a `debug_assert` in `dispatch`
fails if an arm is added without its entry. The third case matters more than it looks:
`cloudfront create-invalidation --paths /a` used to report *"the following arguments are
required: --invalidation-batch"*, sending the user to rewrite a command that was already
correct for `aws`.

---

## Deferred, with reasons

These were researched in full and deliberately not attempted, because each rests on a
subsystem that does not exist yet. Building a half-version would be worse than the current
honest "unknown operation".

- **`cloudformation package`** needs a YAML parser *and* emitter that round-trips
  CloudFormation's intrinsic short forms (`!Ref`, `!GetAtt`), applies YAML 1.1 boolean
  quoting, preserves key order and flattens aliases; plus jmespath set-by-path, a
  deterministic zip writer, and multipart S3 upload. Note the S3 key is the MD5 of the
  artifact, so for *directory* artifacts the key is not reproducible across machines
  anyway — zip entries carry mtimes and mode bits.
- **`cloudformation deploy`** additionally needs three botocore waiters
  (`change_set_create_complete`, `stack_create_complete`, `stack_update_complete`), whose
  acceptor definitions are a further data extraction.
- **`eks update-kubeconfig`** needs a general YAML parser, because it *rewrites the user's
  existing `~/.kube/config` in place*, non-atomically and with no backup. A partial parser
  that mis-reads an unusual but valid kubeconfig would destroy a file the user depends on.
  This one should not be attempted until the YAML work above is done and tested.

  There is now a YAML **reader** (`crates/awsc/src/yaml.rs`, for `--cli-input-yaml`),
  which closes part of this — but only part, and the missing part is the dangerous one.
  It reads a document into a value; it does not preserve comments, key order or the
  original formatting, which is exactly what rewriting someone's `~/.kube/config` in
  place requires. It is also a 1.2 reader, while `cloudformation package` needs 1.1
  quoting rules and the `!Ref` short forms. Both commands still need the round-tripping
  work; neither should reuse this reader as though it were that.

---

## The `aws s3` tree

Separate from `s3api`: it has no model of its own, builds its requests by hand, and writes
plain text to stdout. `--output` and `--query` are ignored throughout (the reference says
so in `ls`'s own description).

Implemented: `ls`, `mb`, `rb`, `presign`, `website`. `presign` is byte-identical to the
reference across five cases including a session token, UTF-8 and space in the key, and
path-style fallback; the argument-handling and error paths of all five match across
fourteen cases.

### Two bugs this surfaced in existing code

- **S3 needs virtual-host addressing.** The endpoint ruleset takes `Bucket` as a *named*
  parameter, not a builtin, so we were never supplying it and always resolved the generic
  `https://s3.<region>.amazonaws.com`. The reference produces
  `https://<bucket>.s3.<region>.amazonaws.com` — a different host, and the host is signed.
- **A resolved endpoint can carry a path, and that path is signed.** For a bucket whose
  name contains a dot, no wildcard certificate matches the virtual-host form, so the
  ruleset falls back to putting the bucket in the *path*. We signed only the request path,
  authorising a different resource than the one requested. `Endpoint` now carries
  `path_prefix` and the signer includes it.

Both were invisible until a byte-diff of `presign`, because a wrong signature only shows up
against the live service.

### Notes

- `ls` prints timestamps in the machine's **local** timezone. Rust's standard library
  carries no timezone data, so this asks the C library for the UTC offset rather than
  assuming UTC and being silently wrong by the local offset. That is the one new
  dependency (`libc`, unix only), and it also lets `logs tail --since` accept naive
  timestamps in future.
- `mb` and `rb` are unusual: they catch every error themselves and exit **1** with an
  undecorated `make_bucket failed: ...` on stderr, rather than the usual `aws: [ERROR]:`
  at 254. Reproduced.
- `ls` with a prefix that matches nothing exits **1** silently; with no key at all
  (bare bucket, or no path) an empty result is still 0.
- Integer arguments (`--page-size`, `--expires-in`) are converted with a bare `int()`
  upstream, so a bad value is an uncaught `ValueError` at **255**, not parameter
  validation at 252.
- `--page-size` in this tree is a per-command argument, not the injected pagination
  control, so the global parser no longer consumes it for `s3`. `--no-paginate` and
  `--output` genuinely are accepted-and-ignored there.
- `presign s3://bucket` with no key fails parameter validation: the reference validates
  the underlying `GetObject` parameters and `Key` has a minimum length of 1.

### Still to come

`cp`, `mv`, `rm` and `sync` — the transfer engine. Research is captured: 8 MiB multipart
threshold and chunk size, 10 concurrent requests, the `--exclude`/`--include` chain where
the *last* matching rule wins and `*` crosses `/`, and the sync comparator's asymmetric
time rule (upload skips when `dest >= src`, download skips when `local <= s3`, with no
tolerance). Exit codes there are their own rule: 1 for any failure, 2 for warnings only.

### `cp`, `mv`, `rm`

Verified end to end against a local S3 server (`scripts/fake-s3-server.py`): recursive
upload, download and s3→s3 copy all round-trip with identical SHA-256, including a 25 MiB
object that exercises the multipart and ranged-download paths. Argument handling, filter
semantics and error output match the reference across twenty cases.

**Six deliberate UI departures**, requested and worth stating plainly:

1. **The source is scanned in full before any transfer starts**, so progress totals are
   exact. The reference streams its listing into the transfer and shows `~`-prefixed
   estimates plus `(calculating...)` until listing finishes. Ours costs one extra listing
   pass; it buys a real percentage from the first frame.
2. **Parts of a single large object transfer concurrently.** The reference parallelises
   across files but walks one file's parts in order, so a single big file is slow. Ours
   gives a large object the whole pool.
3. **The progress line is clamped to the terminal width.** The reference pads to the
   previous line's length and relies on `\r`; on a narrow terminal that line wraps, `\r`
   returns to the start of only the last screen row, and the bar smears down the screen
   leaving duplicate rows. Measuring the width (via `ioctl`, then `COLUMNS`, then 80) and
   truncating means exactly one row is rewritten in place.
4. **Up to five in-flight files are listed above the summary**, each with its own
   percentage and ETA, and each dropped from the list the moment that file finishes. With
   more than five going at once the list ends with `… and N more`. The reference shows
   only the aggregate line.
5. **Both the summary and each file row carry an ETA**, from the average rate rather than
   an instantaneous one — on a link that fluctuates, the instantaneous rate produces an
   estimate that jumps around too much to read. Before a rate exists the ETA is
   `--:--:--` rather than a made-up number.
6. **Warnings are yellow and failures are red** on stderr, under the existing global
   `--color on|off|auto`. `auto` means a terminal on stderr, with `NO_COLOR` and
   `TERM=dumb` both vetoing it. Result lines on stdout are never coloured: they are
   routinely piped into another program, and escape sequences would change what that
   program reads.

**The display updates at 5 Hz, and moves within a single part.** Two things were wrong
before, and they compounded: progress advanced only when a whole request finished, and the
screen was only redrawn when progress advanced. On a home uplink an 8 MiB part takes
several seconds, so the bar sat still and then jumped — and a stalled transfer looked
exactly like a slow one.

- Byte counts now come from the body stream itself. `Transport` carries an optional
  `Watcher`, and `SizedStream::poll_frame` reports each 64 KiB chunk as it goes out; the
  response side reports each chunk as it arrives, which covers downloads. An 8 MiB part
  reports about 130 times instead of once.
- A retry has to take those bytes *back*. The watcher is per request and remembers what
  that attempt reported, so `Conn::send_watched` can rewind it before re-sending —
  otherwise a retried part would be counted twice and the total would run past the file
  size.
- A ticker thread redraws every 200 ms regardless of whether anything reported, so a
  stalled transfer is visibly stalled.

**The scan is no longer silent.** It runs before the first byte moves, and on a large tree
that is a pause with nothing on screen, which reads as a hang — the first thing the user
sees is the worst case. Both the local walk and the S3 listing now report a running count
(`Counting files… 15955`), erased when the transfer's own display takes over. The listing
reports per page rather than per shard, so a bucket that is hundreds of round trips shows
movement throughout.

The two mutexes behind the display have an order that must be kept: `screen` before
`active`, never the reverse. Printing a result line holds `screen` across erase, print and
redraw — otherwise the ticker can redraw the bar into the gap and the result line lands on
top of it — and building a frame needs `active` while that is held.

Bugs this work surfaced in code already committed:

- **`object_path` double-counted the endpoint's path prefix.** The transport builds its
  URL from `endpoint.url`, which already contains the path-style bucket, and the signer
  adds the prefix separately — so including it in the request path too sent
  `/bucket/bucket/key`. Objects uploaded fine and then could not be found.
- **Filter patterns are anchored to the source root**, not matched against the relative
  key. `--exclude "sub/*"` excludes only the `sub/` directly beneath the source. Getting
  this wrong silently transferred files the user excluded.
- **`abspath`, not `canonicalize`.** Resolving symlinks rewrites `/tmp` to `/private/tmp`
  on macOS, after which no pattern matched anything, because the scanned paths keep the
  name the user typed.

`rb --force` empties the bucket via `rm --recursive` first and refuses to delete the
bucket if anything failed, matching the reference. Verified on real S3: `mb`, upload,
`rb` failing with `BucketNotEmpty`, then `rb --force` succeeding and the bucket
disappearing.

Known gaps: `--sse-c`, `--grants`, `--metadata`, `--metadata-directive`, `--copy-props`,
`--follow-symlinks`, and the streaming forms (`cp - s3://...`).

### Concurrency: one queue, adaptive workers

Small objects and individual parts of large ones sit in the **same** work queue. An earlier
version ran them in separate phases, which left the pool idle whenever the current phase
was thin — a single large file among small ones got the pool to itself only after every
small file had finished. Now a 40 MiB object's five parts and forty small files are all
just jobs.

The worker count **adapts**. It starts at the reference's fixed ten, samples throughput
every 150 ms, and ramps while throughput is still improving, up to a ceiling derived from
the machine (`available_parallelism × 4`, clamped to 8–64). It never drops below ten
unless the service returns `SlowDown`, which lifts the floor restriction entirely — the
service is the authority. `--concurrency N` pins it and disables the ramp.

Two mistakes worth recording, both caught by measurement rather than reading:

- **The controller first steered on bytes/second.** That is a useless signal for a
  directory of small files: throughput stays near zero however many workers run, so the
  controller concluded it was over-provisioned and ratcheted itself down to a single
  worker — making a 40-file upload *three times slower* than the reference. It now steers
  on completed jobs per second, which rises with concurrency in both regimes.
- **A pool with no floor is a pool that can be worse than a constant.** Adapting has to be
  strictly an improvement on not adapting.

Measured against the local server with 100 ms of injected latency, release build:

| workload | ours | reference |
|---|---|---|
| 40 small files | 0.65 s (peak 24 in flight) | 1.29 s (peak 10) |
| 40 MiB upload, 5 parts | 2.41 s (peak 6) | 2.36 s (peak 5) |
| 40 MiB download | 0.44 s (peak 6) | 2.69 s (peak 1) |

Note the debug build is *not* representative for uploads: SigV4 hashes the payload, and
unoptimised SHA-256 over 40 MiB dominates everything else (7.6 s versus 2.4 s).

### A 9-second bug on every s3 command

`models/` is named by aws-sdk-rust's conventions, so `s3api` lives in `s3.json` and `logs`
in `cloudwatch-logs.json`. When the obvious filename missed, `load_model` scanned the
whole directory — 431 models, 200 MB of JSON, each parsed until the right one appeared.
That cost **9 seconds of CPU on every invocation** of `s3`, `logs` and `configservice`,
and it was invisible while only argument handling was being tested.

The scan result is now cached in `models/.awsc-model-index.json` and rebuilt whenever a
lookup misses, so it is self-healing if models are added or replaced. First call 9 s,
every call after 0.28 s.

---

## What only real AWS could catch

Everything above was verified against a local server that does not check signatures and
resolves one endpoint. Pointing the binary at real S3 immediately found three bugs that
had passed every local test.

### 1. Query values need stricter encoding than paths

SigV4 canonicalises query parameters with `quote(safe='-._~')`, so `/` becomes `%2F`. We
encoded query values with the *path* encoder, which deliberately leaves `/` alone. A
`prefix` of `AWSLogs/`, or `delimiter=/`, was therefore signed one way and sent another:

```
An error occurred (SignatureDoesNotMatch) when calling the ListObjectsV2 operation
```

`ls --recursive` passed throughout, because at a bucket root the prefix is empty and no
delimiter is sent — the failure only appeared with a nested prefix or a non-recursive
listing. `encode_key` (paths, `/` preserved) and `encode_query` (values, `/` escaped) are
now separate, with a test stating the distinction.

### 2. The profile's `region` was never read

`resolve_region` accepted a `profile_region` argument and every caller passed `None`, so
the `region = us-east-1` in `~/.aws/config` was ignored. For most services that would be a
loud `NoRegion` error; for S3 and STS it *silently* resolved the legacy global endpoint —
`bucket.s3.amazonaws.com` where the reference uses `bucket.s3.us-east-1.amazonaws.com`.
Both work, so `ls` output matched and nothing looked wrong until a presigned URL was
compared host by host.

### 3. A failed download left a full-size sparse file

Large downloads preallocate the destination with `set_len` before fetching any range. On
failure — an object in Glacier, say — that left a file of the right size full of zeroes,
looking exactly like a successful download. The reference leaves nothing. The partial file
is now removed.

### Verified against real S3

- `sts get-caller-identity`, `s3 ls` in eight forms, `s3api list-buckets`,
  `ec2 describe-regions`: byte-identical, exit codes included. (The only difference
  anywhere was S3's opaque pagination token, which the service regenerates per call.)
- A 24 MB Standard-tier object downloaded through the ranged path: **identical SHA-256**,
  8.7 s against the reference's 11.4 s.
- A key containing Korean characters resolved correctly — both CLIs returned the same
  `InvalidObjectState` for a Glacier object, which proves the key was encoded right.

### Uploads, verified against real S3

Run against a scratch prefix and cleaned up afterwards:

- Single-object upload, 25 MiB multipart upload, and recursive upload of a tree — all
  round-trip with **identical SHA-256**.
- The strongest check: an object uploaded by *our* multipart path downloads with an
  identical checksum using the **reference CLI**, so the parts were assembled correctly
  server-side rather than merely being self-consistent.
- A listing of our upload matches a listing of the reference's upload of the same tree,
  keys and sizes alike (only the upload timestamps differ).
- `ContentType` is inferred from the extension identically (`application/json` for
  `b.json`).
- `s3 -> s3` recursive copy, `mv` (source correctly deleted), `rm --dryrun` (touches
  nothing) and `rm --recursive` all behave.
- Cleanup verified: the scratch prefix lists zero objects afterwards from both CLIs, and
  the rest of the bucket is untouched.

### `sync`

A sorted merge-join over both listings, keyed on each entry's path relative to its root.
Actions come out in key order, so deletes interleave with transfers rather than forming a
separate phase — which is what the reference does.

Three rules that are easy to get backwards, all covered by tests:

- **The time test is asymmetric.** An upload is skipped when the destination is *at least
  as new* as the source (`dest - src >= 0`); a download is skipped when the local file is
  *no newer* than the object (`dest - src <= 0`). A local file newer than the object
  therefore triggers a download — surprising, but correct.
- **There is no tolerance.** Not a second, not a millisecond.
- **Downloads stamp the local mtime to the object's `LastModified`.** Without it a clean
  download leaves the local file newer than the object and the next sync repeats the whole
  transfer.

`--size-only` replaces the comparison entirely; `--exact-timestamps` tightens *only* the
download case to require equality, leaving uploads alone. When both are given the
reference lets `--exact-timestamps` win, which is reproduced. `--delete` removes objects on
an upload and local *files* on a download, and only for entries that survived the filters.

### A prefix is not a path

`ListObjectsV2` takes a raw string prefix, so `s3://bucket/mut` also matches `mut2/...`.
Every `dir_op` command — `cp --recursive`, `rm --recursive`, and all of `sync` — must
append the separator. Without it a sync of one prefix silently pulled in a sibling's
objects and wrote them into the destination. Found by giving two prefixes names where one
was a prefix of the other; a test corpus of unrelated names would never have shown it.

### Verified against real S3

Both directions, with mutual agreement checked at each step — after our sync the reference
reports nothing to do, and vice versa:

| case | result |
|---|---|
| first sync uploads everything | 3 uploads |
| repeat is a no-op | 0, and the reference agrees |
| one file modified | exactly 1 re-uploaded |
| sibling prefix isolation | 3 files, not 6 |
| download round-trip | trees identical (`diff -r`) |
| `--delete` up / down | object removed / local file removed |
| `--exact-timestamps` | older local file downloads; default does not |
| `--size-only` | mtime change ignored |

The local fake server could not settle these: it returned a fixed `LastModified`, and once
that was fixed the reference's own sync-download no-ops against it. Real S3 was the only
usable oracle.

---

## Removals and argument renames

Two tables that were already extracted into `data/customizations.json` and already applied
by the conformance harness — but never by the binary.

- **Removals.** v2 deletes 37 commands across 16 services. We accepted every one of them:
  `ses delete-verified-email-address` ran for us and is unknown to the reference. A
  drop-in replacement being a *superset* is its own kind of wrong. Now rejected with
  argparse's own wording, `argument operation: Found invalid choice '...'`.
- **Argument renames.** 87 `service.operation.argument` rules. `sns subscribe` takes
  `--notification-endpoint`, `route53 get-traffic-policy` takes
  `--traffic-policy-version`. These now apply in three places that all had to agree:
  binding a flag to a member, the required-flag check, and skeleton generation. The
  required-flag check was the one that would have been missed — it demanded `--version`
  for a command whose flag had been renamed away.

While wiring these up, unknown *services* and unknown *operations* also gained the
reference's exact wording (`argument command:` and `argument operation:` respectively,
each followed by two blank lines and the usage block).

### The overlay was already there

The first attempt wrote a fresh extractor and a second JSON file before noticing
`data/customizations.json` already carried both tables with identical content. Deleted
in favour of embedding the existing file, with a test asserting the embedded copy and the
one the harness loads from disk are the same table — otherwise the binary and the
conformance report could quietly disagree about the surface.

### The harness could not have caught this

`ServiceDiff` computes `operations_unexpected` and `is_clean` checks it, so the surface
comparison was sound. The gap was that the *surface builder* applied removals while the
*binary* did not — two code paths deriving the same thing, only one of them checked. The
`ses` line read `69 ops matched` and was accurate; nothing was comparing what the binary
would actually accept.

Worth remembering: a conformance harness that shares no code with the thing it checks can
only report on what it re-derives.

---

## One command table, two consumers

The binary and the conformance harness were deriving the command surface independently.
Both were individually reasonable and they disagreed, and the harness reported "no
divergences" the whole time — a harness that re-derives the surface can only check its own
derivation.

`awsc_model::command_table` is now that derivation, applying removals, operation
renames, aliases and replacements. The binary resolves commands through it and the surface
builder enumerates through it, so they agree by construction rather than by two
implementations happening to match.

`tests/binary_agrees_with_surface.rs` is the guard: for every vendored model it asserts
that every command the binary would accept is one the reference has. It found a fifth
instance the moment it ran — `rds modify-option-group`, which v2 replaces with
`add-option-to-option-group` and `remove-option-from-option-group`.

Fixed by this:

| command | before | now |
|---|---|---|
| `signin create-oauth2-token-with-iam` | rejected | accepted |
| `signin create-o-auth2-token-with-iam` | accepted | rejected (rename replaces) |
| `cloudwatch get-otel-enrichment` | rejected | accepted, output byte-identical live |
| `cloudwatch get-o-tel-enrichment` | accepted | still accepted (alias keeps both) |
| `rds modify-option-group` | accepted | rejected (replaced) |

### A mistake worth recording

The first version keyed the table to *wire* names, which broke every command in the
binary: `Model::operation` is indexed by the derived CLI name, not the wire name. Caught
immediately by running real commands rather than trusting the unit tests, which had
asserted the wrong thing in the same breath as the code.

### Still outstanding

- `rds add-option-to-option-group` / `remove-option-from-option-group`: the two commands
  that replace `modify-option-group`. They proxy `ModifyOptionGroup` with
  `--options-to-include` / `--options-to-remove` both renamed to `--options`.
- The universal streaming `outfile` positional (`customizations/streamingoutputarg.py`):
  any operation whose output carries a streaming blob gains a required positional naming
  the file to write. `polly synthesize-speech`, `s3api get-object`, `lambda invoke` and
  `kms decrypt` are unusable without it.
  `Model::operation_has_streaming_blob_output` already identifies them.

---

## Streaming output, and the response headers nobody was reading

`customizations/streamingoutputarg.py` gives every operation whose output carries a
streaming blob a **required trailing positional** naming the file to write. That is why
`s3api get-object BUCKET KEY out.bin` and `polly synthesize-speech ... out.mp3` take a
filename with no flag. We rejected it as an unexpected positional, so those commands were
unusable. The body now goes to the file and the headers become the printed document.

Implementing it exposed three bugs underneath, none of them about streaming:

- **`rest*` responses bind members to headers, and we only ever parsed bodies.**
  `head-object` prints nine fields, every one of them from a header, and returns no body
  at all — so we had nothing to parse and failed outright. Header binding now merges with
  the body in *model member order*, since that order is what the CLI prints.
- **ureq transparently gunzips.** Its `gzip` feature is on by default, so a gzip-encoded
  object would have been silently decoded on the way to disk — `s3api get-object` must
  write the stored bytes unchanged. It also made an empty gzip body fail as "unexpected
  end of file", which is what first drew attention to it. Now `default-features = false`.
- **A HEAD response has no body.** It carries the `Content-Length` of the body it
  describes, so reading one waits for bytes that never arrive.

Verified against real S3: `head-object` and `head-bucket` are byte-identical, and
`get-object` writes byte-identical file content with matching metadata.

### Known remaining, all pre-existing and separate

- `get-object` omits `ChecksumCRC64NVME`/`ChecksumType`: the reference sends
  `x-amz-checksum-mode: ENABLED` by default and we do not.

---

## `xmlFlattened` is a member trait

`s3api list-objects-v2` returned `"Contents": []` for a bucket full of objects. The parser
tested `xmlFlattened` on the list *shape*; Smithy puts it on the **member**. S3's
`ListObjectsV2Output$Contents` carries the trait while `ObjectList` does not, so every
flattened list looked absent.

Silently-empty is the worst shape a bug can take here: an error stops a script, an empty
list makes it act. And it was invisible from the high-level `s3` tree, which parses S3's
XML directly rather than through the modelled path — `s3 ls` worked perfectly throughout.

Both spellings are now accepted, since a few models do annotate the shape. Verified live:
`s3api list-objects-v2`, `list-objects`, `route53 list-hosted-zones`, `iam list-users` and
`sqs list-queues` are all byte-identical to the reference.

### Remaining on S3 list operations

Done — see below.

---

## EncodingType, a self-closing root, and the rds proxies

**`EncodingType=url`.** botocore injects it into `ListObjects`, `ListObjectsV2` and
`ListObjectVersions` and percent-decodes `Key`, `Prefix`, `Delimiter`, `KeyMarker`,
`NextKeyMarker` and `StartAfter` coming back. Both halves are now done, and they had to be
done together: the request alone changes the output, and the response alone would decode
text that was never encoded. Without either, a key containing characters XML cannot carry
comes back wrong.

**A self-closing root element was dropped.** `Event::Empty` with nothing open above it is
the whole document, but the parser only ever attached such an element to a parent — so
`get-bucket-location` in us-east-1, which answers `<LocationConstraint/>`, was reported as
having no root at all. A single-member output serialised as the document element itself is
now read as that member, which is how `{"LocationConstraint": null}` appears.

**`rds add-option-to-option-group` / `remove-option-from-option-group`.** Both proxy
`ModifyOptionGroup`. Each exposes one `--options` — renamed from `--options-to-include` or
`--options-to-remove` respectively — and hides the opposite list entirely, so the command
takes one obvious flag rather than two opposites. Verified against real RDS.

`s3api get-bucket-location`, `list-objects`, `list-objects-v2`, `head-object` and both rds
proxies are byte-identical to the reference.

### Still outstanding

- `get-object` omits the checksum fields, since we do not send
  `x-amz-checksum-mode: ENABLED`.

---

## Suggestions, and the `s3` tree's own encoding

**`Maybe you meant:`.** `argparser.py` calls `difflib.get_close_matches(value, choices,
cutoff=0.8)`, leaving `n` at 3. The suggestions are printed, so the similarity measure is
user-visible and an approximation would show a different list. `close_matches.rs` is a
port of difflib's `SequenceMatcher.ratio` — `2*M/T` over the recursively-longest matching
blocks — validated against Python's own output. `rds modify-option-group` now suggests
`copy-option-group`, exactly as the reference does.

Note the two newline counts differ: argparse's first message part keeps its own trailing
newline, so a message *without* suggestions sits one line further from the usage block
than one with them. Both are reproduced.

**Unknown flags** are now reported as `Unknown options: --a, x` after the usage block —
argparse prints its usage first and the message second, the opposite order from every
other error the CLI reports.

**`EncodingType=url` in the `s3` tree.** The high-level tree builds its own listings, so it
needed the treatment separately. Verified with keys containing spaces and non-ASCII:
`s3 ls` matches the reference byte for byte, and `cp --recursive` round-trips them.

Two bugs that only a key with a space could show:

- S3 encodes a space as `+` under `encoding-type=url`, not `%20`. Decoding only percent
  escapes left `a+b.txt`, which then made `rm --recursive` delete nothing and report
  success — it was asking for keys that did not exist. A literal `+` arrives as `%2B`, so
  the substitution cannot lose one.
- The same decode was missing from the modelled path's `Key`/`Prefix` fields.

### A divergence left deliberately

With **three or more** unknown flags the reference emits them in an order that comes out of
argparse's own extras accumulation: `--aa 1 --bb 2 --cc 3` prints
`--aa, --bb, 2, --cc, 3, 1`. One and two unknown flags match exactly; beyond that the same
set appears in a different order. Reproducing it means porting argparse's option-scanning
loop, which is a lot of machinery for the ordering of an error message nobody parses.

---

## S3 region redirects

A bucket lives in one region. Sending `ListObjectsV2` at another region's endpoint comes
back as **301** with `x-amz-bucket-region`, not as an error. Treating that as success
parsed the redirect document as an empty listing, so `s3 ls` printed nothing and exited 0.

The reference's `S3RegionRedirectorv2` resends immediately, signed for the region the
response named, and remembers it for the rest of the process. That is what `s3` and
`s3api` do now: 301/302/307, `PermanentRedirect`, `AuthorizationHeaderMalformed` (the
region is in the body), a HEAD 400 that carries the header, and
`IllegalLocationConstraintException`. `CreateBucket` is not retargeted — following that
one would create the bucket somewhere the user did not ask for. A region that is not a
DNS label is not followed. `--endpoint-url` is kept across the re-resolve, so a stand-in
is not abandoned for the real service.

The HeadBucket fallback the reference uses when a redirect names no region at all is not
implemented. Those responses are returned as they are. Event-stream operations
(`SelectObjectContent` and the rest of that path) are not retargeted either: that path
does not retry, and a redirect would have to replay a stream the caller may already have
started reading.

---

## Idempotency tokens

`CreateSecret`, `PutSecretValue`, `UpdateSecret` and `RotateSecret` take a
`ClientRequestToken`. It is not a required CLI flag: the model marks it
`smithy.api#idempotencyToken`, and the reference fills a UUID when the caller
leaves it out. The service still requires the value on the wire, so omitting it
used to fail at Secrets Manager and the caller had to invent one.

Every top-level member with that trait is now filled the same way, once per
call. A retry resends the document, so it repeats the token. A value the caller
passed is left alone.

---

## The remaining `s3` transfer flags

`--metadata`, `--metadata-directive`, `--cache-control`, `--content-disposition`,
`--content-encoding`, `--content-language`, `--expires`, `--website-redirect`, `--grants`,
`--sse-kms-key-id`, `--sse-c`, `--sse-c-key`, `--follow-symlinks` /
`--no-follow-symlinks`, and the streaming forms `cp - s3://...` and `cp s3://... -`.

Verified against real S3: uploading with `--metadata Key1=v1,Key2=v2 --content-type
text/plain --cache-control max-age=60` produces a `head-object` identical to the
reference's, and the streaming forms round-trip stdin to stdout.

**`--grants`** is verified end to end against a scratch bucket with ACLs enabled: uploading
with `full=id=<canonical-id>` and with `read=uri=.../AllUsers` produces object ACLs
byte-identical to the reference's for both grantee forms.

**`--sse-c`** cannot be verified in this account. SSE-C uploads are blocked by policy at
the *account* level, not per bucket — a freshly created bucket refuses them the same way,
and the reference CLI fails with the identical `AccessDenied`. That identical failure is
itself evidence the request is equivalent, but it is not a round trip, and this is the one
flag whose correctness rests on reading the reference rather than observing it. SSE-C
sends the key base64-encoded with its MD5 alongside, which is how S3 detects a key mangled
in transit.

Implementing it did surface a real gap: the SSE-C headers were only being sent on
**uploads**. `GetObject`, the ranged download and `HeadObject` all need the same customer
key, or an encrypted object cannot be read back at all. Downloads now carry them.

### `DirEntry::metadata` does not follow symlinks

`std::fs::DirEntry::metadata` deliberately does *not* traverse symlinks, unlike
`std::fs::metadata`. Following is the CLI's **default**, so a symlinked file was being
skipped from every recursive upload: the reference copied two files where we copied one.
The link is now resolved explicitly, and a broken link is skipped rather than failing the
whole walk.

This was only visible by counting files against the reference — the transfer succeeded and
reported success either way.

### Still outstanding

- `--sse-c-copy-source` / `--sse-c-copy-source-key` for `s3 -> s3` copies of
  customer-encrypted objects.
- `--request-payer`, `--checksum-algorithm`, `--checksum-mode`, `--expected-size`.

---

## Multipart copy

A `CopyObject` is capped at 5 GiB, and one request for a large object occupies a single
worker for the whole transfer. Objects at or above the 8 MiB threshold are now copied with
`UploadPartCopy`, the parts sharing the pool.

Three things a single `CopyObject` gets for free and this has to do explicitly:

- **Pin the source.** Every part carries `x-amz-copy-source-if-match` with the source's
  ETag, so a source replaced mid-copy fails the transfer instead of silently stitching two
  different objects together. A `PreconditionFailed` is reported as the reference words
  it, naming the object rather than the raw condition.
- **Carry the properties across.** A server-side multipart copy inherits nothing, so
  content type, the content-* headers and `x-amz-meta-*` are read from the source and set
  on `CreateMultipartUpload`. This is what `--copy-props` governs in the reference, whose
  default is to preserve them.
- **Keep the conditionals off the create.** `CreateMultipartUpload` rejects the
  copy-source conditionals, so they go only on the part requests.

Verified against real S3 with a 30 MiB object: content SHA-256 identical, metadata
identical to the reference's own copy of the same object, and the destination ETag is
`...-4` — the same part count and therefore the same part boundaries the reference
produced. Recursive copy and `mv` over the threshold both behave.

### Still outstanding on copies

- `--sse-c-copy-source` / `--sse-c-copy-source-key`, for copying an object encrypted with
  a *different* customer key than the destination.
- Object tags are not carried across a multipart copy. `--copy-props` in its `default` and
  `all` modes fetches them with `GetObjectTagging` and reapplies them; ours preserves
  metadata but not tags.


---

## The `aws configure` tree

`list`, `get`, `set` and `list-profiles` are implemented. **35 invocations verified
identical against the reference** — stdout, stderr, exit code, *and* the resulting
`~/.aws/config` and `~/.aws/credentials` byte for byte.

Not implemented, and refused by name rather than approximated: `sso`, `sso-session`,
`mfa-login`, `wizard`, `import`, `add-model`, `export-credentials`, `agent-toolkit`, and
the bare interactive `aws configure` prompt. Naming them individually matters — an
"invalid choice" error would tell the user they had made a typo.

### The writer is not an INI serialiser

`configure set` edits the file as **lines of text**. Comments, blank lines, unusual spacing
and the order of everything it was not asked to change all survive, because nothing is
re-rendered from a parsed model. A round-tripping parser cannot promise that, and a config
file is something people maintain by hand.

Behaviours that had to be taken from the reference rather than guessed:

- An updated key keeps its position and is rewritten as `key = value`; a *new* key lands
  after the last option line of its section, not at the top and not in the next section.
- A new section is appended with **no blank line** before it — one is added only when the
  file does not already end in a newline.
- Writing a credential variable goes to `~/.aws/credentials`, where the section is the
  bare profile name; that file has no `[profile x]` spelling.
- A newline in a key, value or section name is refused, because it would split one setting
  into two lines and the second could be read back as a section header. The message names
  the key but never echoes the value, which is usually a secret.
- After writing the credentials file, a warning goes to stderr if any group or other
  permission bit is set. This is the one place the CLI puts a long-lived secret on disk.

### Section names are shell-quoted, and that cuts both ways

`aws configure set --profile "my dev"` writes `[profile 'my dev']` — **single** quotes,
from `shlex.quote`. Reading it back is `shlex.split` with a hard requirement of *exactly
two words* (`configloader._parse_section`), which has two consequences a plain whitespace
split gets wrong in opposite directions:

- `[profile 'my dev']` is the profile `my dev`; the quotes are shell quoting, not part of
  the name. We wrote this form correctly but could not read it back — so a profile created
  by our own `configure set` was invisible to every other command.
- `[profile my dev]` is **not a profile at all**. Three words, so botocore drops it, and
  treating it as `my dev` invents a profile the reference cannot see.

Verified in both directions: the reference reads back what we write, and we read back what
it writes.

### Three more things that are not what they look like

- **`configure get` exits 1 with no output** when the value is absent — not an error line.
  Scripts branch on that code.
- **The unqualified path is the only one that validates the profile.** `configure get
  region --profile nosuch` fails with exit 255, while `configure get profile.nosuch.region
  --profile alsonosuch` exits 1: the first resolves through the *scoped* config, which
  raises, and the second reads the whole config and simply finds nothing. An asymmetry in
  the reference, kept because scripts branch on the code.
- **Deep nesting is refused in a sub-section and silently truncated on the profile path.**
  `configure set a.b.c v --services x` errors; `configure set a.b.c v` writes `a = v` and
  drops the rest. Matching that matters more than improving on it — a script that has been
  getting away with `a.b.c` would start failing against a stricter replacement.

`list-profiles` prints in **file order**, not sorted: botocore lists its profile dict in
insertion order, so the config file's order comes first and credentials-only profiles
follow. Sorting looks tidier and is a visible difference.

### Two pre-existing bugs this surfaced

- **The INI parser silently discarded nested sub-keys.** An indented block under `s3 =`
  was skipped entirely, so `configure get s3.endpoint_url --services custom` could never
  have worked, and no profile-level nested setting was readable. They are now kept under a
  dotted name (`s3.endpoint_url`); a flat key never contains a dot, so the two namespaces
  cannot collide.
- **`Credentials` did not record which provider produced it.** `configure list`'s TYPE
  column is the provider name (`shared-credentials-file`, `sso`, `iam-role`, …), never
  where the value was looked up — which is also why its LOCATION column is empty for
  credentials. There is no way to derive that after the fact, so the field is now carried
  through the chain.


---

## `aws sso login` and `aws sso logout`

Custom commands on the modelled `sso` service, so neither is an operation on it and both
are dispatched before the model is consulted. The provider could already *use* a cached
token and refresh one about to lapse; what it could not do was obtain the first one.

**`sso logout` is verified identical** — same stdout, same exit code, and the same files
surviving in both `~/.aws/sso/cache` and `~/.aws/cli/cache`. It sweeps by content, not by
name: a cache entry is a token if it has an `accessToken` and a credential if its
`ProviderType` is `sso`, so a client registration, an assume-role credential and a file
that is not JSON at all are all left alone. Each token is invalidated at the service with
`sso:Logout` *before* the local copy is removed — deleting the file alone leaves the
session alive until it expires on its own.

**`sso login` implements the device authorization grant**: `RegisterClient`,
`StartDeviceAuthorization`, then `CreateToken` polled until the user approves. Its three
"not yet" answers are control signals rather than failures — `authorization_pending` means
keep waiting, `slow_down` adds five seconds to the interval, and `expired_token` means the
user took too long. One `CreateToken` is attempted *before* anything is printed, because a
pre-authorized client needs no code shown.

### Interoperability is the point, so the cache keys are exact

A token this command writes lands in `~/.aws/sso/cache` in botocore's format under
botocore's key, and is picked up by the reference CLI — and vice versa. Nobody should have
to choose which CLI to authenticate with. Two keys have to be reproduced exactly:

- The **token** key is `sha1` of the sso-session name, or of the start URL for the legacy
  inline form.
- The **registration** key is `sha1` over a JSON object with sorted keys and Python's
  `", "` / `": "` separators, including its literal `"tool": "botocore"` entry. A
  different key is not a failure — it is a second client registration for the same
  session, visible in the IAM Identity Center console.

The registration is also named `botocore-client-<session>` for the same reason: renaming
it would show up in that console as an unfamiliar second client.

### Known divergence: which grant is used

The reference uses the **authorization-code grant with PKCE** for a modern `sso-session`,
falling back to the device grant only for a legacy profile or when `--use-device-code` is
given. We always use the device grant. The token that results is identical and cached
identically, so nothing downstream can tell the difference — but the interaction is: the
reference redirects a browser back to a local listener, while we show a code to type.
`--use-device-code` is accepted and selects what we already do.

### Not verified end to end

Everything checkable without a live IAM Identity Center portal has been checked: both cache
keys against pinned digests, the configuration errors byte-for-byte against the reference
(a missing `sso_region`, an sso-session that does not exist, with the extra "run `aws
configure sso`" sentence that only the legacy form gets), and the whole of `sso logout`.
The device flow itself — register, authorize, poll, cache — has not been run against a real
portal, because doing so registers a client in someone's account and needs a human to
approve it in a browser.


---

## `aws configure sso` and `aws configure sso-session`

**`configure sso-session` is verified identical** across six scenarios — a new session, a
blank answer taking the default scope, an existing session with one value changed, custom
scopes, a session name containing whitespace, and all-blank input. In each case the same
`~/.aws/config` is written, the same closing message printed, and the same exit code
returned (including **255** when the required session name is never supplied).

Its prompts are verified too: `SSO session name: `, `SSO start URL [None]: `, `SSO region
[None]: `, `SSO registration scopes [sso:account:access]: `, with the bracketed default
filled from the existing session so re-running changes only what is retyped. `None` is
spelled that way because the reference interpolates Python's `None` into the same slot.

`configure sso` asks the same questions behind `SSO session name (Recommended): `, then
logs in, lists accounts and roles, and writes both the session and the profile — the
session **first**, so a failure choosing an account still leaves something usable behind.

### The interaction differs; the configuration does not

The reference prompts through `prompt_toolkit`: it redraws the terminal, completes against
existing values as you type, and picks an account from a full-screen arrow-key menu. Ours
is line-based, and offers a numbered list. Reproducing that drawing byte for byte is
neither achievable nor useful — and a numbered list is the one form that also works when
stdin is a pipe, which is how `configure sso-session` was verified at all.

### Errors from the login are service errors, not configuration errors

A rejection from `sso-oidc` is reported as
`An error occurred (InvalidRequestException) when calling the StartDeviceAuthorization
operation: ...` and exits **254**, matching the reference. The exception name comes from
`x-amzn-errortype`, which the service sends as `InvalidClientException:http://internal...`
— everything from the first colon is noise — and the human half from the body's
`error_description`. Before this the user saw a raw JSON body, a leaked internal profile
label, and exit 253, which says "your configuration is wrong" when the service had
rejected the request.

The operation named in that line may differ from the reference's for the same input, and
that is the grant-type divergence showing through: the reference's PKCE registration fails
at `RegisterClient` where our device registration succeeds and fails at
`StartDeviceAuthorization` instead.

### Not implemented

- **The legacy format** — declining the session name configures SSO with the settings
  written straight into the profile. Refused with a message pointing at `configure set`,
  rather than approximated.
- **Vanity start-URL resolution.** For a start URL on a domain AWS does not own, the
  reference fetches it to discover the region and only prompts if that fails. We always
  prompt, which is the path it takes when resolution fails.

### Not verified end to end

The account and role listing, the selection, and the profile that gets written from them
are unexercised: they need a token, and getting one registers a client in a real account
and needs a human at a browser. What is checked is the prompt sequence, the service-error
shape and exit code, the legacy-format refusal, and — through `configure sso-session`,
which needs no login — the whole session-writing path they share.


---

## Three bugs in `aws s3 cp --recursive`, found from one report

A user ran `aws s3 cp . s3://bucket/ --recursive --exclude "*" --include "..."` and got
`fatal error: Operation not permitted (os error 1)`. That reproduced immediately, and two
worse bugs sat behind it.

### One unreadable directory aborted the whole transfer

`scan_local` propagated any `read_dir`, `symlink_metadata` or directory-entry error as a
fatal failure, so a single unreadable directory anywhere under the source killed the
command and uploaded nothing. On macOS `read_dir` on a TCC-protected folder — Desktop,
Documents, Downloads — returns exactly `EPERM`, which is `os error 1`.

The reference skips it: `should_ignore_file` calls `is_readable`, which tries `os.listdir`
for a directory and `open` for a file, and on `OSError` emits
`warning: Skipping file <absolute path>. File/Directory is not readable.` to stderr and
carries on. Warnings alone make the exit code **2**.

Now matched, including the parts that are easy to miss: unreadable *files* are skipped too
(a mode-000 file stats fine and fails to open, so testing `metadata` is not enough, and
discovering it mid-transfer would abort work already in flight), special files get the
reference's distinct wording, and **a dry run reports the warning in its exit code** — it
was returning 0 unconditionally.

### `--exclude` and `--include` were silently ignored for any relative source

Far more dangerous, and invisible. Patterns are anchored to `os.path.abspath(src)`, which
we reproduced — but `scan_local` yields paths in the form the *user typed*. With a
relative source the filter compared `./x.mkv` against patterns rooted at `/abs/dir/`, so
**nothing ever matched and every filter was dropped**. `--exclude "*" --include "only.mkv"`
uploaded the entire tree. It worked with an absolute source, which is presumably why it was
not caught.

The reference matches absolute paths throughout, confirmed directly: `--exclude
'/private/tmp/*'` excludes everything from a `.` source while `--exclude './*'` excludes
nothing. Fixed by absolutising the scanned path at the filter site, in both `cp` and
`sync`.

### A character class that did not match fell back to a literal `[`

`glob_match` consulted `match_class` and, when the class parsed but did not match, fell
through to comparing `[` literally — which then matched a literal `[` in the filename. So
`--include "[Erai-raws] One Piece -*.mkv"` selected files actually named
`[Erai-raws] One Piece - 1001.mkv`, where `fnmatch` reads `[Erai-raws]` as a one-character
class and selects **nothing**. A parsed class is now authoritative, and only an
unterminated `[` is a literal; a failed class also backtracks to an earlier `*` correctly.

Verified against the reference: 10 `cp` invocations (upload set, warnings and exit code) and
7 glob patterns, including negation, ranges, `[[]` for a literal bracket, and an
unterminated class.

### Still outstanding, found alongside and not fixed

`aws s3 sync` reports a failed bucket listing as exit **254** where the reference wraps it
as a `fatal error:` line at **1**. Pre-existing — the released 0.3.1 does the same — and
separate from the `cp` path fixed here.


---

## `request timed out` on a slow uplink: the read timeout was a deadline on the upload

Reported after 0.3.2: uploading ten large `.mkv` files, **two succeeded and eight failed
with `network error: request timed out`**. Retrying the same eight with `--concurrency 4`
uploaded all of them, unchanged — which ruled out credentials, the endpoint and the files,
and pointed at something concurrency-dependent.

`send_async` wrapped the whole call in the read timeout:

```rust
tokio::time::timeout(transport.read_timeout(), client.request(request))
```

`client.request` does not resolve until the **request body has been written**, so this
timed the upload rather than the peer's silence. Fifteen lines below, the response side
already reasoned correctly — *"a read timeout means the peer went quiet, not the transfer
must finish within 60 seconds"* — and the request side did the very thing that comment
warns against.

The arithmetic explains the report exactly. An 8 MiB part must average 140 KB/s to finish
inside the default 60 s. A large file is split into 8 MiB parts which share one queue with
every other job, and the pool ramps toward 64 workers; 64 parts sharing a home uplink get
nowhere near 140 KB/s each, so the part times out with the transfer still progressing. All
three retry attempts are starved identically, so retrying cannot help. `--concurrency 4`
gives each part ~16x the share, and it completes. The faster the pool ramps, the more
certain the failure.

**Reproduced deterministically** against a server that reads the body in 32 KiB chunks with
a 50 ms pause — steady progress, never silent for more than 50 ms. With an 8 MiB body and
`--cli-read-timeout 5`, ours failed with `request timed out` where the reference succeeded.

The timeout is now measured from the **last progress the request body made**, not from when
the request started: the body stream touches a shared beacon as each chunk leaves, and a
watchdog fires only when it has been silent for the whole read timeout. Both properties are
tested — a request progressing for longer than the timeout is not killed, and a peer that
accepts and then goes silent still is.

The duplex path keeps a plain deadline, and correctly: there the response headers arrive
long before the request body finishes, so the deadline is not timing an upload.

### Not changed, deliberately

The pool does not treat a timeout as a signal to back off. It backs off on measured
throughput degradation, which is the right control input; with the deadline fixed, an
over-subscribed uplink is a throughput question rather than a failure, and adding an
unmeasured input to the control loop is how ramps get worse. Worth revisiting only with
data from a real slow link.
