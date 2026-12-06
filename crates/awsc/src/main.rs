//! `awsc` — the CLI entry point.
//!
//! Dispatch is model-driven: `awsc <service> <operation> [--flags]` loads the service
//! model, binds the operation's arguments from its input shape, serializes, signs, sends
//! and formats. Nothing here is specific to any one service.
//!
//! All six AWS wire protocols are dispatched from `dispatch.rs`; `rpcv2Cbor` is
//! recognised and refused explicitly rather than mis-serialized.

use awsc_model::Model;
use std::process::ExitCode;

mod args;
mod catalogue;
mod cloudfront;
mod cloudtrail;
mod cloudtrail_validate;
mod codeartifact;
mod codedeploy;
mod color;
mod client;
mod configure;
mod errorformat;
mod custom;
mod datapipeline;
mod help;
mod ec2instanceconnect;
mod ecs;
mod ecs_express;
mod emr;
mod emr_create;
mod emrcontainers;
mod gamelift;
mod dispatch;
mod logs_tail;
mod paginate;
mod s3;
mod servicecatalog;
mod sessionmanager;
mod sshkey;
mod sso;
mod wait;
mod websocket;
mod yaml;
mod zip;
mod exit;

const USAGE: &str = "\
usage: awsc <command> <subcommand> [parameters]

A Rust port of the AWS CLI. Options:
  --region <region>        region to call
  --profile <name>         credentials profile
  --output <format>        json (default)
  --endpoint-url <url>     override the resolved endpoint
  --debug                  print the signed request to stderr
  --version                print version

  update-models            download the service catalogue this build needs
";

/// The block the reference prints after an argument-parsing failure.
const USAGE_HINT: &str = "\
usage: aws [options] <command> <subcommand> [<subcommand> ...] [parameters]
To see help text, you can run:

  aws help
  aws <command> help
  aws <command> <subcommand> help";

/// An error paired with the exit code the reference would use for it.
#[derive(Debug)]
pub struct Failure {
    message: String,
    code: u8,
    /// Print the message alone, with none of the usual decoration.
    ///
    /// A handful of custom commands *return* an exception object instead of raising it,
    /// so Python's `sys.exit` prints `str(obj)` bare and exits 1 — no leading blank line
    /// and no `aws: [ERROR]:` prefix. `eks get-token` with neither cluster flag is one.
    raw: bool,
    /// Printed before the error line, without decoration.
    ///
    /// argparse writes its usage block *first* and the message after it, which is the
    /// opposite order from every other error the CLI reports.
    preamble: Option<String>,
    /// The service's own error code, when this came from a modelled error response.
    ///
    /// Kept alongside the formatted message because some commands branch on it —
    /// `configservice subscribe` treats a `404` from `HeadBucket` as "create it" and
    /// anything else as "it exists".
    pub service_error_code: Option<String>,
    /// The HTTP status the service replied with, when this came from a response.
    ///
    /// Only `wait` reads it: 40 of botocore's waiters have `status` acceptors, and a
    /// waiter that cannot see the status cannot tell "gone" from "broken".
    pub http_status: Option<u16>,
    /// The service's message, unwrapped from the "An error occurred ... when calling"
    /// line, for the structured error record `--cli-error-format` renders.
    pub service_error_message: Option<String>,
}

impl Failure {
    pub fn new(code: u8, message: impl std::fmt::Display) -> Self {
        Failure {
            message: message.to_string(),
            code,
            raw: false,
            preamble: None,
            service_error_code: None,
            http_status: None,
            service_error_message: None,
        }
    }

    /// The exit code this failure carries.
    pub fn exit_code(&self) -> u8 {
        self.code
    }

    /// The message alone, for the few commands that format their own error line.
    /// A parameter error that argparse prints after its usage block.
    pub fn after_usage(message: impl std::fmt::Display) -> Self {
        let mut failure = Failure::new(exit::PARAM_VALIDATION, message);
        failure.preamble = Some(USAGE_HINT.to_string());
        failure
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    pub fn bare(code: u8, message: impl std::fmt::Display) -> Self {
        Failure {
            message: message.to_string(),
            code,
            raw: true,
            preamble: None,
            service_error_code: None,
            http_status: None,
            service_error_message: None,
        }
    }
}

/// The structured record for a failure, or `None` when the reference would have no
/// handler for it.
///
/// The exit code is what identifies the handler: argparse and the parameter
/// customizations report `ParamValidation` and exit 252, configuration failures report
/// `Configuration` and exit 253, a service error carries the service's own code at 254,
/// and anything left is the general handler -- which supplies no record at all, and so
/// prints the same plain line whatever `--cli-error-format` says.
///
/// One known shortfall: the reference also copies across any field the *error shape*
/// models beyond code and message (`RetryAfterSeconds` and the like), which our error
/// parser does not retain. Those fields are absent here rather than wrong.
fn error_record(f: &Failure) -> Option<serde_json::Map<String, serde_json::Value>> {
    match f.code {
        exit::PARAM_VALIDATION => {
            Some(errorformat::info("ParamValidation", &structured_message(f, "ParamValidation")))
        }
        exit::CONFIGURATION => {
            Some(errorformat::info("Configuration", &structured_message(f, "Configuration")))
        }
        exit::CLIENT_ERROR => {
            let code = f.service_error_code.as_deref()?;
            let message = f.service_error_message.as_deref().unwrap_or(&f.message);
            Some(errorformat::info(code, message))
        }
        _ => None,
    }
}

/// The message as the *record* carries it, which is not the message as the line prints
/// it: the reference stores `str(exception)` and adds the "An error occurred (Code): "
/// wrapper only when writing the plain line. We build the wrapped form up front, so it
/// comes back off here.
///
/// The trailing newline is argparse's: a message that embeds the usage block ends with
/// one, because that is how argparse writes usage, and it is visible in the rendered JSON.
fn structured_message(f: &Failure, code: &str) -> String {
    let prefix = format!("An error occurred ({code}): ");
    let mut message = f.message.strip_prefix(&prefix).unwrap_or(&f.message).to_string();
    if message.contains("\nusage: ") && !message.ends_with('\n') {
        message.push('\n');
    }
    message
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(f) => {
            // The reference prefixes every error with a blank line — verified across
            // service errors, unknown profiles and SSO failures. Cosmetic, but it is a
            // byte difference in stderr and this is a drop-in replacement.
            if let Some(preamble) = &f.preamble {
                eprintln!("\n{preamble}\n");
            }
            if f.raw {
                eprintln!("{}", f.message);
            } else {
                let format = ERROR_FORMAT.get().cloned().unwrap_or_else(|| "enhanced".to_string());
                eprint!("{}", errorformat::render(&format, &f.message, error_record(&f).as_ref()));
            }
            exit::code(f.code)
        }
    }
}

/// The resolved `--cli-error-format`, published as soon as the arguments are known.
///
/// `main` sees only the `Failure`, and resolving the setting there would mean parsing
/// argv a second time; a failure raised before the arguments parse has no format to
/// honour anyway, and falls back to `enhanced` exactly as the reference does.
static ERROR_FORMAT: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Argparse reports a parameter problem after its usage block and exits 252; the one
/// general failure this layer can raise (`Invalid base64`) matches no handler in the
/// reference and so exits 255 with a bare line.
fn input_failure(e: args::InputError) -> Failure {
    if e.general {
        Failure::new(exit::GENERAL_ERROR, e.message)
    } else {
        Failure::after_usage(e.message)
    }
}

fn run() -> Result<ExitCode, Failure> {
    let argv: Vec<String> = std::env::args().skip(1).collect();

    let mut parsed = match args::parse(&argv) {
        Ok(args::Outcome::Run(p)) => p,
        // `help`/`--version` succeed; bare `awsc` prints usage but is a usage error, at
        // 252, matching the reference.
        Ok(args::Outcome::Help(request)) => return help::show(request),
        Ok(args::Outcome::Version) => {
            println!("aws-cli-rs/{}", env!("CARGO_PKG_VERSION"));
            return Ok(exit::code(exit::SUCCESS));
        }
        Ok(args::Outcome::Usage) => {
            eprint!("{USAGE}");
            return Ok(exit::code(exit::PARAM_VALIDATION));
        }
        Err(e) => return Err(Failure::new(exit::PARAM_VALIDATION, e)),
    };

    // Before anything can print a warning or an error, and in particular before the
    // transfer commands start.
    color::configure(parsed.color.as_deref());

    let _ = ERROR_FORMAT.set(errorformat::resolve(
        parsed.error_format.as_deref(),
        parsed.profile.as_deref(),
    ));

    // Custom commands are not modeled operations, so they are dispatched before the model
    // is consulted — `ecr get-login-password` has no `GetLoginPassword` shape to find.
    if let Some(code) = custom::dispatch(&parsed)? {
        return Ok(code);
    }

    // Make sure there IS a catalogue before blaming the user for the service name. A
    // missing one used to surface as `Found invalid choice 'sts'`, which sends someone
    // hunting for a typo in a command that does not exist -- and that is exactly what
    // every `cargo binstall` install would have said, on every command.
    models_dir_or_fetch().map_err(|e| Failure::new(exit::GENERAL_ERROR, e))?;

    // An unknown service is argparse's `argument command`, one level up from `argument
    // operation`; the wording differs only in that word.
    let model = load_model(&parsed.service).map_err(|_| unknown_service(&parsed.service))?;

    // The paginator overlay is keyed by CLI service name, which is not always the
    // name the user typed (aliases) nor the model filename.
    let cli_service =
        model.cli_service_name().map_err(|e| Failure::new(exit::GENERAL_ERROR, e))?;

    // The command table applies every name-level customization: removals, renames and
    // aliases. It is the same derivation the conformance harness uses, so the two cannot
    // disagree about which commands exist.
    let table = awsc_model::command_table::build(
        &model,
        awsc_model::surface_overlays::get(),
        awsc_model::surface_overlays::custom_surface(),
    )
    .map_err(|e| Failure::new(exit::GENERAL_ERROR, e))?;

    // An unknown operation and a removed one are reported identically, since argparse
    // cannot tell the difference between a command that never existed and one v2 deleted.
    // `wait <name>` polls an operation rather than naming one. The waiter's operation is
    // what binds the arguments, so it is resolved here and the loop runs at the end.
    let waiter = if parsed.operation == "wait" {
        let name = parsed.positionals.first().cloned().unwrap_or_default();
        let available = awsc_model::waiters::names(&cli_service);
        if name.is_empty() {
            // Bare `wait` names no waiter. argparse reports the missing positional and
            // the usage block; the list is what the reader actually needs.
            return Err(Failure::after_usage(awsc_runtime::RuntimeError::ParamValidation(
                format!(
                    "the following arguments are required: subcommand\n\nValid choices:\n{}",
                    available
                        .iter()
                        .map(|name| format!("  * {name}"))
                        .collect::<Vec<_>>()
                        .join("\n")
                ),
            )));
        }
        let Some(waiter) = awsc_model::waiters::get(&cli_service, &name) else {
            return Err(invalid_choice("subcommand", &name, available.into_iter()));
        };
        // The name is consumed: it is not a parameter of the polled operation.
        parsed.positionals.remove(0);
        parsed.operation = waiter.operation.clone();
        Some((waiter, name))
    } else {
        None
    };

    let unknown = || unknown_operation(&parsed.operation, &table);
    let wire_name = table.resolve(&parsed.operation).ok_or_else(unknown)?;
    let (op_id, op) = model.operation(wire_name).map_err(|_| unknown())?;
    let input_shape =
        model.operation_input(op).map_err(|e| Failure::new(exit::GENERAL_ERROR, e))?;
    let output_shape =
        model.operation_output(op).map_err(|e| Failure::new(exit::GENERAL_ERROR, e))?;

    // --generate-cli-skeleton short-circuits the API call entirely, exit 0.
    if let Some(mode) = &parsed.generate_skeleton {
        match mode.as_str() {
            "input" => {}
            // `yaml-input` annotates every member with `# [REQUIRED] <docs>`, and
            // `output` runs full parameter validation before stubbing the response.
            // Neither is implemented, and emitting a plausible-but-different document is
            // worse than refusing.
            "yaml-input" => {
                return Err(Failure::new(
                    exit::GENERAL_ERROR,
                    "--generate-cli-skeleton yaml-input is not implemented yet \
                     (it annotates each member with its documentation)",
                ))
            }
            // `output` still validates the real parameters before printing the
            // stubbed response shape, which is what makes it a checking mode.
            "output" => {}
            other => {
                return Err(Failure::new(
                    exit::PARAM_VALIDATION,
                    format!("invalid --generate-cli-skeleton value `{other}`"),
                ))
            }
        }
        if mode == "output" {
            let built = args::build_input_named(
                &model,
                input_shape,
                &parsed.parameters,
                &cli_service,
                &parsed.operation,
                parsed.binary_format,
            )
            .map_err(input_failure)?;
            let validation =
                awsc_protocol::validate::validate(&model, input_shape, built.as_ref());
            if !validation.is_empty() {
                return Err(Failure::new(
                    exit::PARAM_VALIDATION,
                    awsc_runtime::RuntimeError::ParamValidation(validation.report()),
                ));
            }
        }
        let skeleton = match mode.as_str() {
            "output" => args::generate_skeleton(&model, output_shape, true),
            _ => args::generate_skeleton(&model, input_shape, false),
        };
        // The reference stubs this skeleton as the response, and the stubber validates
        // it against the output shape — so a placeholder that violates the shape's own
        // constraints fails. `sts get-caller-identity` is exactly that case: the
        // generated `Arn: "Arn"` is 3 characters against a minimum of 20.
        if mode == "output" {
            let validation =
                awsc_protocol::validate::validate(&model, output_shape, Some(&skeleton));
            if !validation.is_empty() {
                return Err(Failure::new(
                    exit::PARAM_VALIDATION,
                    awsc_runtime::RuntimeError::ParamValidation(validation.report()),
                ));
            }
        }
        match awsc_output::render_named(op_id.name(), &skeleton, parsed.output) {
            Ok(Some(text)) => print!("{text}"),
            Ok(None) => {}
            Err(e) => return Err(Failure::new(exit::GENERAL_ERROR, e)),
        }
        return Ok(exit::code(exit::SUCCESS));
    }

    // `parse` could not tell a list's values from a trailing positional, so hand back the
    // tokens that were not the flag's. This runs before the outfile is read, since the
    // outfile is exactly such a positional.
    let operation = parsed.operation.clone();
    args::rebalance(&model, input_shape, &cli_service, &operation, &mut parsed);

    // Operations whose output is a streaming blob gain a required trailing positional
    // naming the file to write. The reference injects it universally
    // (`customizations/streamingoutputarg.py`), which is why `s3api get-object` and
    // `polly synthesize-speech` take a filename with no flag.
    let streams_output = model.operation_has_streaming_blob_output(op).unwrap_or(false);
    let outfile = if streams_output {
        match parsed.positionals.first() {
            Some(path) => Some(path.clone()),
            None if parsed.generate_skeleton.is_none() => {
                return Err(Failure::new(
                    exit::PARAM_VALIDATION,
                    awsc_runtime::RuntimeError::ParamValidation(
                        "the following arguments are required: outfile".to_string(),
                    ),
                ))
            }
            None => None,
        }
    } else {
        None
    };

    // Required flags are enforced here, before model validation, because the reference
    // reports them with argparse's wording and a usage block rather than as a parameter
    // validation failure.
    let missing =
        args::missing_required_flags(&model, input_shape, &parsed, &cli_service, &parsed.operation);
    // Before blaming the user for a missing argument: if they passed a flag the AWS CLI
    // adds by customization and we have not ported, *that* is what went wrong. Reporting
    // "the following arguments are required: --invalidation-batch" to someone who passed
    // `--paths` sends them to rewrite a command that was already correct.
    if let Some(unported) =
        unported_argument(&cli_service, &parsed.operation, input_shape, &parsed)
    {
        return Err(unported);
    }
    if !missing.is_empty() {
        return Err(Failure::new(
            exit::PARAM_VALIDATION,
            format!(
                "{}\n\n{USAGE_HINT}",
                awsc_runtime::RuntimeError::ParamValidation(format!(
                    "the following arguments are required: {}",
                    missing.join(", ")
                ))
            ),
        ));
    }

    // Unknown flags are rejected here rather than dropped: silently ignoring a parameter
    // the user supplied would send a request they did not ask for.
    let mut input = args::build_input_named(
        &model,
        input_shape,
        &parsed.parameters,
        &cli_service,
        &parsed.operation,
        parsed.binary_format,
    )
    .map_err(input_failure)?;

    // --cli-input-json/yaml fills in top-level keys the command line did not set. The
    // command line wins, and the fill is shallow: a key set by an argument discards the
    // document's value for it wholesale.
    if let Some(raw) = &parsed.cli_input {
        let flag = if parsed.cli_input_yaml { "cli-input-yaml" } else { "cli-input-json" };
        let text = args::expand_paramfile(raw)
            .map_err(|e| Failure::new(exit::PARAM_VALIDATION, e))?;
        // The reference names the flag *without* its dashes when the document will not
        // parse, and *with* them when it parses into the wrong type — `ParamError` is
        // constructed from `self.name` in one place and `self.cli_name` in the other
        // (`customizations/cliinput.py:64-71,130-156`). Two spellings of one flag in two
        // adjacent messages looks like a bug until you read the reference.
        let document: serde_json::Value = if parsed.cli_input_yaml {
            crate::yaml::parse(&text).map_err(|e| match e {
                crate::yaml::Error::Invalid(_) => Failure::new(
                    exit::PARAM_VALIDATION,
                    format!("Error parsing parameter '{flag}': Invalid YAML received."),
                ),
                crate::yaml::Error::Unsupported(detail) => Failure::new(
                    exit::PARAM_VALIDATION,
                    format!("Error parsing parameter '{flag}': {detail}"),
                ),
            })?
        } else {
            serde_json::from_str(&text).map_err(|_| {
                Failure::new(
                    exit::PARAM_VALIDATION,
                    format!("Error parsing parameter '{flag}': Invalid JSON received."),
                )
            })?
        };
        let mut built = input.take().unwrap_or_else(|| serde_json::Value::Object(Default::default()));
        args::merge_cli_input(&mut built, &document).map_err(|e| {
            Failure::new(exit::PARAM_VALIDATION, format!("Error parsing parameter '--{flag}': {e}"))
        })?;
        input = Some(built);
    }

    // The ruleset decides the endpoint, and may supply a signing region that differs
    // from the client region. Credentials and endpoint resolve here, after the skeleton
    // short-circuit, so `--generate-cli-skeleton` still works with no credentials.
    let client = client::Client::for_operation(
        &model,
        &client::Globals::from_parsed(&parsed),
        op,
        input.as_ref(),
    )?;

    // Client-side validation runs before any network work, exactly as the reference
    // does — the error text and exit code both differ from letting the service reject.
    let validation = awsc_protocol::validate::validate(&model, input_shape, input.as_ref());
    if !validation.is_empty() {
        return Err(Failure::new(
            exit::PARAM_VALIDATION,
            awsc_runtime::RuntimeError::ParamValidation(validation.report()),
        ));
    }

    // Kept as a closure so pagination can issue the call repeatedly with a different
    // token injected, without re-resolving credentials or the endpoint.
    let issue = |input: Option<&serde_json::Value>| -> Result<serde_json::Value, Failure> {
        client.call_operation(op_id.name(), op, input_shape, output_shape, input)
    };

    // A streaming download never paginates: the body goes to the file and the headers
    // become the printed document.
    if let Some(path) = &outfile {
        let response = client.call_operation_raw(op_id.name(), op, input_shape, input.as_ref())?;
        std::fs::write(path, response.bytes())
            .map_err(|e| Failure::new(exit::GENERAL_ERROR, format!("{path}: {e}")))?;
        let document = match output_shape {
            Some(shape) => awsc_protocol::http_binding::bind_output_headers(
                &model,
                shape,
                response.headers(),
            ),
            None => serde_json::Value::Object(Default::default()),
        };
        match awsc_output::render_named(op_id.name(), &document, parsed.output) {
            Ok(Some(text)) => print!("{text}"),
            Ok(None) => {}
            Err(e) => return Err(Failure::new(exit::GENERAL_ERROR, e)),
        }
        return Ok(exit::code(exit::SUCCESS));
    }

    // An event-stream output is a sequence of documents that arrive over time, not one
    // document at the end, so it is printed as JSON Lines: one event per line, flushed as
    // it lands. Collecting them into a single array would defeat the point of a stream
    // that may never end — `logs start-live-tail` runs until interrupted.
    if let Some(shape) = output_shape.filter(|s| {
        awsc_protocol::eventstream::stream_member(&model, s).is_some()
    }) {
        use std::io::Write;
        let mut stdout = std::io::stdout();
        let mut stream_error = None;
        let mut emit = |event: awsc_protocol::eventstream::Event| -> Result<(), Failure> {
            use awsc_protocol::eventstream::Event;
            match event {
                Event::Event { name, value } => {
                    let line = serde_json::json!({ name: value });
                    writeln!(stdout, "{line}")
                        .map_err(|e| Failure::new(exit::GENERAL_ERROR, e.to_string()))?;
                    // Per event rather than per buffer: a stream is watched live, and a
                    // line held in a buffer has not been delivered.
                    stdout
                        .flush()
                        .map_err(|e| Failure::new(exit::GENERAL_ERROR, e.to_string()))?;
                }
                // The service ended the stream itself. Recorded rather than returned, so
                // the events already emitted are not discarded by an early exit.
                Event::Exception { code, message, .. } | Event::Error { code, message } => {
                    stream_error = Some(format!(
                        "An error occurred ({code}) when calling the {} operation: {message}",
                        op_id.name()
                    ));
                }
                // Not printed to stdout, which must stay parseable, but not dropped in
                // silence either: a new event type is something the user should see.
                Event::Unknown { message_type, event_type } => {
                    eprintln!(
                        "warning: skipped an unrecognised {message_type} frame{}",
                        event_type.map(|t| format!(" of type {t}")).unwrap_or_default()
                    );
                }
            }
            Ok(())
        };
        // A duplex operation also *sends* events. They come from stdin as JSON Lines, in
        // the same `{"EventName": {...}}` shape the response events print, so the two
        // halves of a conversation are written the same way.
        let duplex = input_shape
            .is_some_and(|s| awsc_protocol::eventstream::stream_member(&model, s).is_some());
        if duplex {
            // `stdin().lock()` yields a guard that cannot cross threads, and `Stdin`
            // itself is not `BufRead`; wrapping it gives both.
            let lines =
                Box::new(std::io::BufRead::lines(std::io::BufReader::new(std::io::stdin())));
            client.call_operation_duplex(
                op_id.name(),
                op,
                input_shape,
                shape,
                input.as_ref(),
                lines,
                &mut emit,
            )?;
        } else {
            client.call_operation_events(
                op_id.name(),
                op,
                input_shape,
                shape,
                input.as_ref(),
                &mut emit,
            )?;
        }
        if let Some(message) = stream_error {
            let mut failure = Failure::new(exit::CLIENT_ERROR, message);
            failure.service_error_code = Some("EventStreamError".to_string());
            return Err(failure);
        }
        return Ok(exit::code(exit::SUCCESS));
    }

    // A waiter polls instead of printing: same client, same bound input, a loop around it.
    if let Some((waiter, waiter_name)) = waiter {
        return wait::run(&client, waiter, &waiter_name, input.as_ref());
    }

    // `ecs execute-command` checks that session-manager-plugin is installed before the
    // API call. A missing plugin must not start a session, and must not print one.
    sessionmanager::before_request(&cli_service, wire_name)?;

    let value = paginate::run(&paginate::Settings {
        service: &cli_service,
        operation: &parsed.operation,
        input: input.clone(),
        no_paginate: parsed.no_paginate,
        max_items: parsed.max_items,
        page_size: parsed.page_size,
        starting_token: parsed.starting_token.clone(),
    }, issue)?;

    // Session operations do not print the response: it carries the stream URL and the
    // session token. The plugin inherits the terminal and its exit code is ours.
    let profile = parsed.profile.as_deref().unwrap_or("");
    if let Some(code) = sessionmanager::after_response(
        &cli_service,
        wire_name,
        input.as_ref(),
        &value,
        &sessionmanager::Handoff {
            region: &client.endpoint.signing_region,
            profile,
            endpoint_url: &client.endpoint.url,
        },
        &mut |operation, body| client.call(operation, body),
    )? {
        return Ok(exit::code(code));
    }

    // --query runs after the pagination merge and after ResponseMetadata removal, so an
    // expression can never see either. Matches the reference's ordering.
    let value = match &parsed.query {
        Some(expression) => awsc_output::query::apply(&value, expression)
            .map_err(|e| Failure::new(exit::PARAM_VALIDATION, e))?,
        None => value,
    };

    // The table titles itself with the API operation name (`GetCallerIdentity`), not the
    // CLI spelling (`get-caller-identity`).
    match awsc_output::render_named(op_id.name(), &value, parsed.output) {
        Ok(Some(text)) => print!("{text}"),
        Ok(None) => {}
        Err(e) => return Err(Failure::new(exit::GENERAL_ERROR, e)),
    }
    Ok(exit::code(exit::SUCCESS))
}

/// argparse's wording for a name that is not one of the choices, with the reference's
/// `Maybe you meant:` block when anything is close enough.
///
/// The suggestions come from Python's `difflib.get_close_matches` at its 0.8 cutoff, so
/// the printed list matches candidate for candidate.
fn invalid_choice<'a>(
    argument: &str,
    typed: &str,
    choices: impl IntoIterator<Item = &'a str>,
) -> Failure {
    let suggestions = awsc_model::close_matches::get_close_matches(typed, choices, 3, 0.8);
    let mut message = format!("argument {argument}: Found invalid choice '{typed}'\n");
    if !suggestions.is_empty() {
        message.push_str("\nMaybe you meant:\n");
        for word in &suggestions {
            message.push_str(&format!("\n  * {word}"));
        }
    }
    Failure::new(
        exit::PARAM_VALIDATION,
        // argparse joins its message parts with newlines and then puts a blank line
        // before the usage block. The first part keeps its own trailing newline, so a
        // message with no suggestions ends up one line further from the usage than one
        // that has them -- which is why this appends only two.
        format!(
            "{}\n\n{USAGE_HINT}",
            awsc_runtime::RuntimeError::ParamValidation(message)
        ),
    )
}

/// `argument command: Found invalid choice`, with suggestions.
pub fn unknown_service(service: &str) -> Failure {
    let services = known_services();
    invalid_choice("command", service, services.iter().map(String::as_str))
}

/// `argument operation: Found invalid choice`, with suggestions — unless the AWS CLI
/// does have this command and we simply have not ported it, which is a different
/// sentence entirely.
pub fn unknown_operation(operation: &str, table: &awsc_model::command_table::Table) -> Failure {
    if let Some(unported) = unported_command(&table.service, operation) {
        return unported;
    }
    invalid_choice("operation", operation, table.names.keys().map(String::as_str))
}

/// The custom commands the reference has for this service, as the surface data records
/// them. The key can be two words (`credential-helper get`).
pub fn custom_commands_for(service: &str) -> Vec<&'static str> {
    awsc_model::surface_overlays::custom_surface()
        .custom_commands
        .get(service)
        .map(|commands| commands.keys().map(String::as_str).collect())
        .unwrap_or_default()
}

/// The arguments the reference declares for one custom command.
pub fn custom_command_flags(service: &str, command: &str) -> Vec<String> {
    awsc_model::surface_overlays::custom_surface()
        .custom_commands
        .get(service)
        .and_then(|commands| commands.get(command))
        .cloned()
        .unwrap_or_default()
}

/// Does this build implement that custom command? A two-word command (`credential-helper
/// get`) is implemented by its first word, which is what `dispatch` matches on.
pub fn is_implemented(service: &str, command: &str) -> bool {
    let head = command.split_whitespace().next().unwrap_or(command);
    custom::summary(service, head).is_some()
}

/// A command the AWS CLI provides and this build does not.
///
/// Reporting these as `Found invalid choice` was actively misleading: it says the command
/// does not exist, so the reader goes looking for a typo in a name that is perfectly
/// correct. This says what is actually true, and points at the two things that do work.
fn unported_command(service: &str, operation: &str) -> Option<Failure> {
    let known = custom_commands_for(service);
    // `codecommit credential-helper get` is stored as two words; the user types the first
    // as the operation.
    let matched = known.iter().find(|name| {
        *name == &operation || name.split_whitespace().next() == Some(operation)
    })?;
    if is_implemented(service, matched) {
        return None;
    }
    Some(Failure::new(
        exit::PARAM_VALIDATION,
        awsc_runtime::RuntimeError::ParamValidation(format!(
            "`{service} {operation}` is a command the AWS CLI provides that awsc {} does \
             not have.\n\n\
             It is not a typo. Commands like this are the ones no service model \
             describes: either hand-written in the AWS CLI, or an API the Smithy models \
             this build derives from no longer carry. Either way it has to be ported \
             rather than derived. Every modelled operation of `{service}` does work — run \
             `awsc {service} help` to see them.\n\n\
             Please report it at https://github.com/DavidLee18/aws_cli/issues if you need it.",
            env!("CARGO_PKG_VERSION"),
        )),
    ))
}

/// A flag the AWS CLI adds to a modelled operation by customization, which this build
/// does not implement.
///
/// The surface data records these (`--paths` on `cloudfront create-invalidation`,
/// `--origin-domain-name` on `create-distribution`, and 200-odd more). Every one of them
/// is currently *inert* here: it parses, binds to no member, and the command then either
/// demands the argument the customization exists to replace, or sends a request without
/// it. Saying so is the only honest answer.
fn unported_argument(
    service: &str,
    operation: &str,
    input_shape: Option<&awsc_model::shape::StructureShape>,
    parsed: &args::Parsed,
) -> Option<Failure> {
    let patch = awsc_model::surface_overlays::custom_surface()
        .modeled_arg_patches
        .get(service)?
        .get(operation)?;
    // A patch entry that happens to name a real member is already handled by the binder;
    // only the ones that bind to nothing are inert, and only those are worth reporting.
    let modelled: std::collections::BTreeSet<String> = input_shape
        .map(|shape| {
            shape
                .members
                .keys()
                .map(|name| args::flag_for_member(service, operation, name))
                .collect()
        })
        .unwrap_or_default();
    let supplied: Vec<&str> = patch
        .add
        .iter()
        .map(String::as_str)
        .filter(|flag| parsed.parameters.contains_key(*flag) && !modelled.contains(*flag))
        .collect();
    if supplied.is_empty() {
        return None;
    }
    Some(Failure::new(
        exit::PARAM_VALIDATION,
        awsc_runtime::RuntimeError::ParamValidation(format!(
            "{} is a convenience argument the AWS CLI adds to `{service} {operation}`, and \
             awsc {} does not implement it yet.\n\n\
             It is not part of the service model, so it has to be ported by hand. The \
             modelled parameters all work — run `awsc {service} {operation} help` to see \
             them, and pass the underlying one instead.\n\n\
             Please report it at https://github.com/DavidLee18/aws_cli/issues if you need it.",
            supplied.join(", "),
            env!("CARGO_PKG_VERSION"),
        )),
    ))
}

/// Every `aws <service>` name we can resolve, for the suggestion list.
pub fn known_services() -> Vec<String> {
    let dir = models_dir();
    // The compiled catalogue first: it is what a normal install has, and it knows every
    // service. The JSON index is only a fallback cache of lookups that missed it, so on
    // most installs it is absent — which used to leave both the suggestion list and the
    // help page's COMMANDS section empty.
    let mut names = Model::container_service_names(&dir);
    if names.is_empty() {
        if let Ok(bytes) = std::fs::read(dir.join(".awsc-model-index.json")) {
            if let Ok(map) =
                serde_json::from_slice::<std::collections::BTreeMap<String, String>>(&bytes)
            {
                names = map.into_keys().collect();
            }
        }
    }
    names.sort_unstable();
    names.dedup();
    names
}

pub fn now_unix() -> i64 {
    // Overridable so conformance tests can pin our clock to the same second as a captured
    // reference run; presigned URLs embed the timestamp, so without this the two outputs
    // can only be compared field by field rather than byte for byte.
    if let Ok(fixed) = std::env::var("AWSC_FIXED_TIME") {
        if let Ok(seconds) = fixed.parse() {
            return seconds;
        }
    }
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock is after 1970")
        .as_secs() as i64
}

/// Locate and load a service model by CLI service name.
///
/// `models/` is named by aws-sdk-rust's conventions, not the CLI's — `logs` lives in
/// `cloudwatch-logs.json` and `s3api` in `s3.json` — so a name that does not match its
/// filename needs a lookup.
///
/// Scanning the directory to find it costs ~9 seconds: 431 models, 200 MB of JSON, every
/// one parsed until the right one turns up. That was being paid on *every* invocation of
/// `s3`, `logs` and `configservice`. The scan result is therefore cached in the models
/// directory and reused, and rebuilt whenever a lookup misses.
pub fn load_model(cli_service: &str) -> Result<Model, String> {
    let dir = models_dir_or_fetch()?;

    // The compiled container: one mapped file, a binary search, and shapes decoded only
    // as the command reaches them. The JSON path below stays as a fallback for a models
    // directory that has not been compiled yet.
    if let Some(model) = Model::from_container(&dir, cli_service) {
        return Ok(model);
    }

    // The obvious filename, which is right for most services.
    let direct = dir.join(format!("{cli_service}.json"));
    if let Some(model) = try_load(&direct, cli_service) {
        return Ok(model);
    }

    // The cached index, which covers the rest without touching the other models.
    if let Some(file) = index_lookup(&dir, cli_service) {
        if let Some(model) = try_load(&dir.join(&file), cli_service) {
            return Ok(model);
        }
    }

    // A miss means the index is absent or stale: rebuild it, then answer from it.
    let index = build_index(&dir)?;
    let found = index.get(cli_service).and_then(|file| try_load(&dir.join(file), cli_service));
    write_index(&dir, &index);
    found.ok_or_else(|| format!("unknown service `{cli_service}`"))
}

/// Load `path` only if it really is the service we want.
fn try_load(path: &std::path::Path, cli_service: &str) -> Option<Model> {
    let bytes = std::fs::read(path).ok()?;
    let model = Model::from_json(&bytes).ok()?;
    model.cli_service_name().is_ok_and(|n| n == cli_service).then_some(model)
}

fn index_path(dir: &std::path::Path) -> std::path::PathBuf {
    dir.join(".awsc-model-index.json")
}

fn index_lookup(dir: &std::path::Path, cli_service: &str) -> Option<String> {
    let bytes = std::fs::read(index_path(dir)).ok()?;
    let map: std::collections::BTreeMap<String, String> = serde_json::from_slice(&bytes).ok()?;
    map.get(cli_service).cloned()
}

/// Parse every model once, recording which file each CLI service name lives in.
fn build_index(
    dir: &std::path::Path,
) -> Result<std::collections::BTreeMap<String, String>, String> {
    let entries = std::fs::read_dir(dir).map_err(|e| {
        format!("cannot read models directory {} ({e}); run scripts/fetch-models.sh", dir.display())
    })?;
    let mut index = std::collections::BTreeMap::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.')) {
            continue;
        }
        if path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else { continue };
        let Ok(model) = Model::from_json(&bytes) else { continue };
        let Ok(name) = model.cli_service_name() else { continue };
        if let Some(file) = path.file_name() {
            index.insert(name, file.to_string_lossy().into_owned());
        }
    }
    Ok(index)
}

/// Best-effort: a read-only models directory just means the scan repeats.
fn write_index(dir: &std::path::Path, index: &std::collections::BTreeMap<String, String>) {
    if let Ok(text) = serde_json::to_string(index) {
        let _ = std::fs::write(index_path(dir), text);
    }
}

/// Where the service models live.
///
/// A released binary is copied away from the tree it was built in, so the build-time
/// source path cannot be the only answer -- on an installed copy it names a directory
/// that does not exist, and every command fails with "cannot read models directory".
/// The installed layouts are tried first, and the source tree remains the fallback so a
/// `cargo run` from a checkout keeps working with no configuration.
fn models_dir() -> std::path::PathBuf {
    if let Ok(dir) = std::env::var("AWSC_MODELS_DIR") {
        return dir.into();
    }
    for candidate in installed_model_dirs() {
        if candidate.join("models.bin").exists() {
            return candidate;
        }
    }
    // Downloaded by a previous run. `cargo binstall` and `cargo install` deliver the
    // binary alone -- neither can carry a 113 MB data file -- so for those installs this
    // is where the catalogue actually lives.
    if let Some(cached) = catalogue::cached() {
        return cached;
    }
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../models")
}

/// The models directory, downloading the catalogue if this install did not come with one.
///
/// Separate from [`models_dir`] because only the paths that are about to *load* a model
/// should trigger a download: a bad flag or an unknown command must fail on its own terms
/// rather than pulling 16 MB first.
///
/// Memoised, and deliberately so: this is consulted once to check the catalogue exists and
/// again to load a model, and without the memo a fresh install downloads the whole
/// catalogue **twice** in a single command.
fn models_dir_or_fetch() -> Result<std::path::PathBuf, String> {
    static RESOLVED: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    if let Some(dir) = RESOLVED.get() {
        return Ok(dir.clone());
    }

    let dir = models_dir();
    if is_populated(&dir) {
        return Ok(RESOLVED.get_or_init(|| dir).clone());
    }
    // Checked before fetching, not only inside `models_dir`: an explicit
    // `AWSC_MODELS_DIR` short-circuits that lookup, so without this a pointer at an empty
    // directory would re-download the catalogue on every single command.
    if let Some(cached) = catalogue::cached() {
        return Ok(RESOLVED.get_or_init(|| cached).clone());
    }

    let fetched = catalogue::fetch(true).map_err(|e| catalogue::unavailable(&e))?;
    Ok(RESOLVED.get_or_init(|| fetched).clone())
}

/// Does this directory actually hold models -- the compiled container, the built index, or
/// the raw JSON a source checkout keeps?
fn is_populated(dir: &std::path::Path) -> bool {
    if dir.join("models.bin").is_file() || dir.join(".awsc-model-index.json").is_file() {
        return true;
    }
    std::fs::read_dir(dir).is_ok_and(|entries| {
        entries.flatten().any(|e| e.path().extension().is_some_and(|x| x == "json"))
    })
}

/// The places a packaged `awsc` may keep its models, in order: beside the executable, as
/// the release tarball lays it out, then the `share` directory of a Unix-style prefix for
/// a binary installed into `<prefix>/bin`.
fn installed_model_dirs() -> Vec<std::path::PathBuf> {
    let Ok(exe) = std::env::current_exe() else {
        return Vec::new();
    };
    // Resolve symlinks: a binary linked into a bin directory must find the models next to
    // its real location, not next to the link.
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    let Some(dir) = exe.parent() else {
        return Vec::new();
    };
    vec![dir.to_path_buf(), dir.join("../share/awsc"), dir.join("../lib/awsc")]
}

#[cfg(test)]
mod model_location_tests {
    /// A released binary is copied away from the tree it was built in. The build-time
    /// source path must therefore not be the first place we look, or every command on an
    /// installed copy fails with "cannot read models directory".
    #[test]
    fn an_installed_binary_looks_for_models_beside_itself() {
        let candidates = super::installed_model_dirs();
        assert!(!candidates.is_empty(), "no installed layout is considered at all");

        let exe = std::fs::canonicalize(std::env::current_exe().expect("current exe"))
            .expect("canonical exe");
        let dir = exe.parent().expect("exe has a parent");
        assert_eq!(candidates[0], dir, "the executable's own directory is not tried first");
        assert!(
            candidates.iter().any(|c| c.ends_with("../share/awsc")),
            "a <prefix>/bin install has no <prefix>/share/awsc to fall back on: {candidates:?}"
        );
    }
}
