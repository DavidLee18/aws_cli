//! Hand `ecs execute-command` and `ssm start-session` to `session-manager-plugin`.
//!
//! Both operations succeed by returning a session id, a stream URL and a token. The
//! reference does not print that document. It execs `session-manager-plugin`, which owns
//! the terminal from then on. Printing the document would put the token on stdout, so
//! this path never formats the response and never logs it.
//!
//! The argv shape is the reference's (`executecommand.py`, `sessionmanager.py`):
//!
//! ```text
//! session-manager-plugin <response> <region> StartSession <profile> <parameters> <endpoint>
//! ```
//!
//! For ECS, `<response>` is `json.dumps` of the `session` member and `<parameters>` is
//! `{"Target": "ecs:<cluster>_<taskId>_<runtimeId>"}`. `cluster` and `taskId` are the last
//! slash-separated piece of the ARNs in the ExecuteCommand response, and `runtimeId`
//! comes from DescribeTasks for the named container. For SSM, `<response>` is a
//! `SessionId` / `TokenValue` / `StreamUrl` object (or, on a plugin newer than 1.2.497.0,
//! the name of an environment variable that holds it) and `<parameters>` is the
//! StartSession request itself.
//!
//! Two places we do not copy the reference's process handling: a non-zero plugin status
//! is this process's exit code, because that is what an interactive session should
//! report, and a container with no runtime id is an error rather than the target
//! `ecs:<cluster>_<task>_None` the reference builds by stringifying Python's `None`.

use crate::exit;
use crate::Failure;
use serde_json::{json, Value};
use std::cmp::Ordering;
use std::process::Command;
use std::process::Stdio;

const PLUGIN: &str = "session-manager-plugin";

/// `sessionmanager.py` / `executecommand.py`, joined with no separator.
const PLUGIN_NOT_FOUND: &str = "SessionManagerPlugin is not found. \
Please refer to SessionManager Documentation here: \
http://docs.aws.amazon.com/console/systems-manager/session-manager-plugin-not-found";

const TASK_NOT_FOUND: &str = "The task provided in the request was not found.";

/// The last plugin that cannot take the start-session response through the environment.
/// A version *equal* to this still receives the JSON on argv; only a newer one uses the
/// variable. `VersionRequirement.meets_requirement` is strict unless `inclusive` is set.
const LAST_PLUGIN_VERSION_WITHOUT_ENV_VAR: &str = "1.2.497.0";
const RECOMMENDED_MINIMUM_PLUGIN_VERSION: &str = "1.2.764.0";
const SSM_RESPONSE_ENV: &str = "AWS_SSM_START_SESSION_RESPONSE";

/// Printed to stderr, verbatim, when the plugin is older than the recommended minimum.
/// A version string that does not parse produces no warning — the reference only logs
/// that at debug, and debug output must not grow a copy of the session.
const OUTDATED_PLUGIN_VERSION_MESSAGE: &str = concat!(
    "\n",
    "WARNING: An outdated SessionManagerPlugin version detected. ",
    "Please upgrade it to the latest version. \n",
    "For more information, refer:\n",
    "  https://docs.aws.amazon.com/systems-manager/latest/userguide/session-manager-working-with-install-plugin.html\n",
    "\n",
);

/// A follow-up call on the same client: DescribeTasks, or TerminateSession.
type FollowUp<'a> = &'a mut dyn FnMut(&str, Option<&Value>) -> Result<Value, Failure>;

/// What the plugin is told about *this* invocation, apart from the API payload.
pub(crate) struct Handoff<'a> {
    pub region: &'a str,
    /// `--profile`, or `""` when the flag was absent. The reference does not substitute
    /// `AWS_PROFILE` here; the child inherits the environment and reads that itself.
    pub profile: &'a str,
    /// Resolved endpoint, trailing slash stripped when the URL is only an authority.
    /// botocore's `client.meta.endpoint_url` has no trailing slash; ours is stored with
    /// one so request paths can be joined onto it.
    pub endpoint_url: &'a str,
}

/// `ecs execute-command` refuses to call the API when the plugin is not installed.
///
/// The reference's first `check_call(["session-manager-plugin"])` is only an existence
/// check: the plugin exits 0 and prints a one-line confirmation when given no arguments.
/// SSM does not do this. It calls StartSession first and terminates the session if the
/// plugin is missing afterwards.
pub(crate) fn before_request(service: &str, operation: &str) -> Result<(), Failure> {
    if service == "ecs" && operation == "execute-command" {
        ensure_installed()?;
    }
    Ok(())
}

/// Run the plugin for a session operation, or `Ok(None)` when this response should be
/// printed the ordinary way.
///
/// `call` issues a follow-up on the same client: DescribeTasks for ECS, TerminateSession
/// for SSM when the plugin is absent. The returned code is the plugin's, not a wrapped
/// general error.
pub(crate) fn after_response(
    service: &str,
    operation: &str,
    request: Option<&Value>,
    response: &Value,
    handoff: &Handoff<'_>,
    call: FollowUp<'_>,
) -> Result<Option<u8>, Failure> {
    match (service, operation) {
        ("ecs", "execute-command") => Ok(Some(start_ecs_session(response, handoff, call)?)),
        ("ssm", "start-session") => Ok(Some(start_ssm_session(request, response, handoff, call)?)),
        _ => Ok(None),
    }
}

fn start_ecs_session(
    response: &Value,
    handoff: &Handoff<'_>,
    call: FollowUp<'_>,
) -> Result<u8, Failure> {
    let session = response
        .get("session")
        .filter(|value| value.is_object())
        .ok_or_else(|| {
            Failure::new(
                exit::GENERAL_ERROR,
                "execute-command response did not include a session",
            )
        })?;
    let cluster = last_segment(required_str(
        response,
        "clusterArn",
        "execute-command response",
    )?);
    let task = last_segment(required_str(
        response,
        "taskArn",
        "execute-command response",
    )?);
    let container = required_str(response, "containerName", "execute-command response")?;

    let described = call(
        "describe-tasks",
        Some(&json!({
            "cluster": cluster,
            "tasks": [task],
        })),
    )?;
    let runtime_id = container_runtime_id(&described, container)?;
    // Owned before the plugin runs: `cluster` and `task` borrow `response`, and the
    // format string below needs them after that borrow would otherwise end.
    let target = format!("ecs:{cluster}_{task}_{runtime_id}");
    let args = plugin_args(
        &awsc_protocol::json::to_python_json(session),
        handoff,
        &target_parameters(&target),
    );
    match run_plugin(&args, None) {
        Ok(code) => Ok(code),
        Err(RunError::NotFound) => Err(plugin_not_found()),
        Err(RunError::Io(error)) => Err(Failure::new(exit::GENERAL_ERROR, error)),
    }
}

fn start_ssm_session(
    request: Option<&Value>,
    response: &Value,
    handoff: &Handoff<'_>,
    call: FollowUp<'_>,
) -> Result<u8, Failure> {
    let session_id = required_str(response, "SessionId", "start-session response")?.to_string();
    let response_json = ssm_response_json(response)?;
    let parameters = match request {
        Some(value @ Value::Object(_)) => awsc_protocol::json::to_python_json(value),
        _ => "{}".to_string(),
    };

    let version = match read_plugin_version() {
        Ok(version) => version,
        Err(RunError::NotFound) => {
            terminate_session(call, &session_id)?;
            return Err(plugin_not_found());
        }
        Err(RunError::Io(error)) => return Err(Failure::new(exit::GENERAL_ERROR, error)),
    };
    warn_if_outdated(&version);

    let (payload, response_env) = if passes_response_via_environment(&version) {
        (SSM_RESPONSE_ENV.to_string(), Some(response_json))
    } else {
        (response_json, None)
    };
    let args = plugin_args(&payload, handoff, &parameters);
    match run_plugin(&args, response_env.as_deref()) {
        Ok(code) => Ok(code),
        Err(RunError::NotFound) => {
            terminate_session(call, &session_id)?;
            Err(plugin_not_found())
        }
        Err(RunError::Io(error)) => Err(Failure::new(exit::GENERAL_ERROR, error)),
    }
}

fn terminate_session(call: FollowUp<'_>, session_id: &str) -> Result<(), Failure> {
    call(
        "terminate-session",
        Some(&json!({ "SessionId": session_id })),
    )?;
    Ok(())
}

/// `{"Target": "ecs:<cluster>_<taskId>_<runtimeId>"}`, with Python's default separators.
fn target_parameters(target: &str) -> String {
    let mut object = serde_json::Map::new();
    object.insert("Target".to_string(), Value::String(target.to_string()));
    awsc_protocol::json::to_python_json(&Value::Object(object))
}

/// The six arguments after the program name, in the reference's order.
fn plugin_args(payload: &str, handoff: &Handoff<'_>, parameters: &str) -> Vec<String> {
    vec![
        payload.to_string(),
        handoff.region.to_string(),
        "StartSession".to_string(),
        handoff.profile.to_string(),
        parameters.to_string(),
        plugin_endpoint(handoff.endpoint_url).to_string(),
    ]
}

fn ssm_response_json(response: &Value) -> Result<String, Failure> {
    // Insertion order is the reference's dict order, which is not the output-shape order
    // (`SessionId`, `TokenValue`, `StreamUrl` — TokenValue before StreamUrl).
    let mut object = serde_json::Map::new();
    for key in ["SessionId", "TokenValue", "StreamUrl"] {
        let value = required_str(response, key, "start-session response")?;
        object.insert(key.to_string(), Value::String(value.to_string()));
    }
    Ok(awsc_protocol::json::to_python_json(&Value::Object(object)))
}

fn container_runtime_id(described: &Value, container_name: &str) -> Result<String, Failure> {
    let tasks = described.get("tasks").and_then(Value::as_array);
    let Some(task) = tasks.and_then(|tasks| tasks.first()) else {
        return Err(Failure::new(exit::GENERAL_ERROR, TASK_NOT_FOUND));
    };
    let Some(containers) = task.get("containers").and_then(Value::as_array) else {
        return Err(Failure::new(
            exit::GENERAL_ERROR,
            format!("describe-tasks did not include containers for '{container_name}'"),
        ));
    };
    for container in containers {
        if container.get("name").and_then(Value::as_str) != Some(container_name) {
            continue;
        }
        let Some(runtime_id) = container.get("runtimeId").and_then(Value::as_str) else {
            return Err(Failure::new(
                exit::GENERAL_ERROR,
                format!("container '{container_name}' has no runtime id"),
            ));
        };
        return Ok(runtime_id.to_string());
    }
    Err(Failure::new(
        exit::GENERAL_ERROR,
        format!("container '{container_name}' was not found on the task"),
    ))
}

fn required_str<'a>(value: &'a Value, key: &str, what: &str) -> Result<&'a str, Failure> {
    value.get(key).and_then(Value::as_str).ok_or_else(|| {
        // The value is not interpolated: a missing field is the only case we report,
        // and a present one may be the token.
        Failure::new(exit::GENERAL_ERROR, format!("{what} did not include {key}"))
    })
}

/// The last `/`-separated piece, matching `arn.split('/')[-1]`.
fn last_segment(value: &str) -> &str {
    match value.rsplit_once('/') {
        Some((_, tail)) => tail,
        None => value,
    }
}

fn plugin_endpoint(url: &str) -> &str {
    match url.strip_suffix('/') {
        Some(stripped) => {
            let rest = stripped
                .split_once("://")
                .map(|(_, rest)| rest)
                .unwrap_or(stripped);
            if rest.contains('/') {
                url
            } else {
                stripped
            }
        }
        None => url,
    }
}

fn ensure_installed() -> Result<(), Failure> {
    match Command::new(PLUGIN).status() {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(Failure::new(
            exit::GENERAL_ERROR,
            format!(
                "Command '['session-manager-plugin']' returned non-zero exit status {}.",
                exit_code_of(status)
            ),
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Err(plugin_not_found()),
        Err(error) => Err(Failure::new(exit::GENERAL_ERROR, error)),
    }
}

fn read_plugin_version() -> Result<String, RunError> {
    let mut command = Command::new(PLUGIN);
    command.arg("--version");
    command.stdin(Stdio::inherit());
    command.stdout(Stdio::piped());
    command.stderr(Stdio::inherit());
    let child = command.spawn().map_err(RunError::from_io)?;
    let output = child.wait_with_output().map_err(RunError::Io)?;
    if !output.status.success() {
        return Err(RunError::Io(std::io::Error::other(format!(
            "Command '['session-manager-plugin', '--version']' returned non-zero exit status {}.",
            exit_code_of(output.status)
        ))));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

enum RunError {
    NotFound,
    Io(std::io::Error),
}

impl RunError {
    fn from_io(error: std::io::Error) -> RunError {
        if error.kind() == std::io::ErrorKind::NotFound {
            RunError::NotFound
        } else {
            RunError::Io(error)
        }
    }
}

/// Inherit stdin, stdout and stderr. Ignore the signals the reference ignores so Ctrl-C
/// is delivered to the plugin and not also to us.
fn run_plugin(args: &[String], response_env: Option<&str>) -> Result<u8, RunError> {
    let mut command = Command::new(PLUGIN);
    command.args(args);
    if let Some(value) = response_env {
        command.env(SSM_RESPONSE_ENV, value);
    }
    let _ignored = IgnoredSignals::install();
    let mut child = command.spawn().map_err(RunError::from_io)?;
    let status = child.wait().map_err(RunError::Io)?;
    Ok(exit_code_of(status))
}

fn exit_code_of(status: std::process::ExitStatus) -> u8 {
    if let Some(code) = status.code() {
        if (0..=255).contains(&code) {
            return code as u8;
        }
        return exit::GENERAL_ERROR;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return 128u8.saturating_add(signal as u8);
        }
    }
    exit::GENERAL_ERROR
}

fn plugin_not_found() -> Failure {
    Failure::new(exit::GENERAL_ERROR, PLUGIN_NOT_FOUND)
}

fn warn_if_outdated(version: &str) {
    if !plugin_version_is_outdated(version) {
        return;
    }
    // Write the descriptor directly. `eprint!` is the same bytes in a normal run, but
    // the test harness intercepts the Rust stderr handle, and a redirected fd 2 would
    // then not see the warning the user sees.
    let bytes = OUTDATED_PLUGIN_VERSION_MESSAGE.as_bytes();
    #[cfg(unix)]
    {
        // SAFETY: `write` to stderr with a valid buffer. A short write or `EBADF` is
        // ignored: the warning is advisory, and the session must still start.
        let _ = unsafe {
            libc::write(
                libc::STDERR_FILENO,
                bytes.as_ptr().cast::<libc::c_void>(),
                bytes.len(),
            )
        };
    }
    #[cfg(not(unix))]
    {
        eprint!("{OUTDATED_PLUGIN_VERSION_MESSAGE}");
    }
}

fn plugin_version_is_outdated(version: &str) -> bool {
    parse_version(version).is_some()
        && !version_at_least(version, RECOMMENDED_MINIMUM_PLUGIN_VERSION)
}

fn passes_response_via_environment(version: &str) -> bool {
    version_above(version, LAST_PLUGIN_VERSION_WITHOUT_ENV_VAR)
}

fn version_above(version: &str, minimum: &str) -> bool {
    match (parse_version(version), parse_version(minimum)) {
        (Some(version), Some(minimum)) => compare_versions(&version, &minimum) == Ordering::Greater,
        _ => false,
    }
}

fn version_at_least(version: &str, minimum: &str) -> bool {
    match (parse_version(version), parse_version(minimum)) {
        (Some(version), Some(minimum)) => compare_versions(&version, &minimum) != Ordering::Less,
        _ => false,
    }
}

/// `^\d+(\.\d+){0,3}$` after every whitespace character is removed.
fn parse_version(raw: &str) -> Option<Vec<u64>> {
    let sanitized: String = raw.chars().filter(|c| !c.is_whitespace()).collect();
    if sanitized.is_empty() {
        return None;
    }
    let parts: Vec<&str> = sanitized.split('.').collect();
    if parts.is_empty() || parts.len() > 4 {
        return None;
    }
    let mut numbers = Vec::with_capacity(parts.len());
    for part in parts {
        if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        numbers.push(part.parse().ok()?);
    }
    Some(numbers)
}

fn compare_versions(left: &[u64], right: &[u64]) -> Ordering {
    let width = left.len().max(right.len());
    for index in 0..width {
        let a = left.get(index).copied().unwrap_or(0);
        let b = right.get(index).copied().unwrap_or(0);
        match a.cmp(&b) {
            Ordering::Equal => {}
            other => return other,
        }
    }
    Ordering::Equal
}

/// SIGINT, SIGQUIT and SIGTSTP ignored for as long as this value lives.
///
/// Ctrl-C is delivered to every process in the foreground group. The reference ignores
/// it in the parent (`ignore_user_entered_signals`) so the plugin, which is the process
/// that can wind the session down, is the one that receives it.
struct IgnoredSignals {
    #[cfg(unix)]
    previous: [(libc::c_int, libc::sighandler_t); 3],
}

impl IgnoredSignals {
    #[cfg(unix)]
    fn install() -> IgnoredSignals {
        let mut previous = [(0, 0); 3];
        for (slot, signal) in previous
            .iter_mut()
            .zip([libc::SIGINT, libc::SIGQUIT, libc::SIGTSTP])
        {
            // SAFETY: `signal` only replaces this process's disposition for one signal,
            // and the previous one is kept so it can be put back.
            *slot = (signal, unsafe { libc::signal(signal, libc::SIG_IGN) });
        }
        IgnoredSignals { previous }
    }

    #[cfg(not(unix))]
    fn install() -> IgnoredSignals {
        IgnoredSignals {}
    }
}

impl Drop for IgnoredSignals {
    fn drop(&mut self) {
        #[cfg(unix)]
        for (signal, handler) in self.previous {
            // SAFETY: restoring the disposition this value replaced.
            unsafe { libc::signal(signal, handler) };
        }
    }
}

#[cfg(test)]
mod version_tests {
    use super::*;

    #[test]
    fn version_gates_match_the_reference() {
        assert!(!passes_response_via_environment("1.2.497.0"));
        assert!(passes_response_via_environment("1.2.497.1"));
        assert!(passes_response_via_environment("1.2.764.0\n"));
        assert!(passes_response_via_environment(" 1.2.700.0 "));
        assert!(!passes_response_via_environment("not-a-version"));
        assert!(!passes_response_via_environment("1.2.3.4.5"));

        assert!(plugin_version_is_outdated("1.2.497.0"));
        assert!(plugin_version_is_outdated("1.2.763.9"));
        assert!(!plugin_version_is_outdated("1.2.764.0"));
        assert!(!plugin_version_is_outdated("not-a-version"));
    }

    #[test]
    fn arn_tails_and_endpoint_urls_match_the_reference() {
        assert_eq!(
            last_segment("arn:aws:ecs:us-west-2:123456789012:task/my-cluster/abc123"),
            "abc123"
        );
        assert_eq!(last_segment("abc123"), "abc123");
        assert_eq!(
            last_segment("arn:aws:ecs:us-west-2:123456789012:cluster/my-cluster"),
            "my-cluster"
        );
        assert_eq!(
            plugin_endpoint("https://ecs.us-west-2.amazonaws.com/"),
            "https://ecs.us-west-2.amazonaws.com"
        );
        assert_eq!(
            plugin_endpoint("https://ecs.us-west-2.amazonaws.com"),
            "https://ecs.us-west-2.amazonaws.com"
        );
        assert_eq!(
            plugin_endpoint("http://127.0.0.1:9/path/"),
            "http://127.0.0.1:9/path/"
        );
    }
}

#[cfg(all(test, unix))]
mod plugin_tests {
    use super::*;
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
    use std::sync::{Mutex, MutexGuard};

    const TOKEN: &str = "token-value-do-not-print";
    const STREAM: &str = "wss://streams.example.test/session";

    /// Records argv and the session environment variable. Prints a marker that is not
    /// either secret, so a test can tell "the plugin ran" from "the parent printed the
    /// ExecuteCommand document".
    const PLUGIN_SCRIPT: &str = "\
#!/usr/bin/env python3
import json
import os
import sys

args = sys.argv[1:]
if args == ['--version']:
    sys.stdout.write(os.environ.get('AWSC_PLUGIN_VERSION', '1.2.764.0') + '\\n')
    sys.stdout.flush()
    raise SystemExit(0)
if not args:
    raise SystemExit(0)
log = os.environ.get('AWSC_PLUGIN_LOG')
if log:
    with open(log, 'w', encoding='utf-8') as handle:
        json.dump({
            'argv': args,
            'response_env': os.environ.get('AWS_SSM_START_SESSION_RESPONSE'),
        }, handle)
sys.stdout.write('plugin-ran\\n')
sys.stdout.flush()
raise SystemExit(int(os.environ.get('AWSC_PLUGIN_EXIT', '0')))
";

    static PLUGIN_TESTS: Mutex<()> = Mutex::new(());

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> TempDir {
            static N: AtomicU64 = AtomicU64::new(0);
            let n = N.fetch_add(1, AtomicOrdering::Relaxed);
            let path = std::env::temp_dir().join(format!("awsc-smp-{}-{n}", std::process::id()));
            std::fs::create_dir_all(&path).unwrap();
            TempDir(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct PathGuard(Option<std::ffi::OsString>);

    impl PathGuard {
        fn set(path: std::ffi::OsString) -> PathGuard {
            let previous = std::env::var_os("PATH");
            std::env::set_var("PATH", path);
            PathGuard(previous)
        }
    }

    impl Drop for PathGuard {
        fn drop(&mut self) {
            match &self.0 {
                Some(value) => std::env::set_var("PATH", value),
                None => std::env::remove_var("PATH"),
            }
        }
    }

    struct EnvGuard(Vec<(String, Option<std::ffi::OsString>)>);

    impl EnvGuard {
        fn apply(updates: &[(&str, Option<&str>)]) -> EnvGuard {
            let saved = updates
                .iter()
                .map(|(key, value)| {
                    let previous = std::env::var_os(key);
                    match value {
                        Some(value) => std::env::set_var(key, value),
                        None => std::env::remove_var(key),
                    }
                    ((*key).to_string(), previous)
                })
                .collect();
            EnvGuard(saved)
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (key, previous) in &self.0 {
                match previous {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }

    /// Holds the process-wide PATH and plugin environment for one test.
    struct PluginSetup {
        _lock: MutexGuard<'static, ()>,
        dir: TempDir,
        _path: PathGuard,
        _env: EnvGuard,
        log: PathBuf,
    }

    impl PluginSetup {
        fn new(present: bool, exit_code: &str, version: Option<&str>) -> PluginSetup {
            let _lock = PLUGIN_TESTS
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let dir = TempDir::new();
            if present {
                let program = dir.0.join("session-manager-plugin");
                std::fs::write(&program, PLUGIN_SCRIPT).unwrap();
                std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            let log = dir.0.join("invocation.json");
            let path = if present {
                path_with_plugin(&dir.0)
            } else {
                path_without_plugin()
            };
            let _path = PathGuard::set(path);
            let log_text = std::str::from_utf8(log.as_os_str().as_bytes()).unwrap();
            let _env = EnvGuard::apply(&[
                ("AWSC_PLUGIN_LOG", Some(log_text)),
                ("AWSC_PLUGIN_EXIT", Some(exit_code)),
                ("AWSC_PLUGIN_VERSION", version),
                ("AWS_SSM_START_SESSION_RESPONSE", None),
                ("PYTHONUNBUFFERED", Some("1")),
            ]);
            PluginSetup {
                _lock,
                dir,
                _path,
                _env,
                log,
            }
        }
    }

    fn path_with_plugin(dir: &Path) -> std::ffi::OsString {
        let mut parts = vec![dir.to_path_buf()];
        if let Some(original) = std::env::var_os("PATH") {
            parts.extend(
                std::env::split_paths(&original)
                    .filter(|entry| !entry.join("session-manager-plugin").exists()),
            );
        }
        std::env::join_paths(parts).unwrap()
    }

    fn path_without_plugin() -> std::ffi::OsString {
        let original = std::env::var_os("PATH").unwrap_or_default();
        let parts: Vec<_> = std::env::split_paths(&original)
            .filter(|entry| !entry.join("session-manager-plugin").exists())
            .collect();
        std::env::join_paths(parts).unwrap_or(original)
    }

    /// Redirect the process's stdout and stderr, then run `f` on another thread.
    ///
    /// libtest captures `print!` on the test thread only. The worker's prints, and the
    /// plugin's inherited descriptors, both land in the files.
    fn capture<T: Send>(dir: &Path, f: impl FnOnce() -> T + Send) -> (T, String, String) {
        let stdout_path = dir.join("stdout.txt");
        let stderr_path = dir.join("stderr.txt");
        let stdout_redirect = Redirect::new(libc::STDOUT_FILENO, &stdout_path);
        let stderr_redirect = Redirect::new(libc::STDERR_FILENO, &stderr_path);
        let value = std::thread::scope(|scope| {
            scope
                .spawn(f)
                .join()
                .unwrap_or_else(|payload| std::panic::resume_unwind(payload))
        });
        let _ = std::io::stdout().flush();
        let _ = std::io::stderr().flush();
        drop(stdout_redirect);
        drop(stderr_redirect);
        let stdout = std::fs::read_to_string(&stdout_path).unwrap_or_default();
        let stderr = std::fs::read_to_string(&stderr_path).unwrap_or_default();
        (value, stdout, stderr)
    }

    struct Redirect {
        target: libc::c_int,
        saved: libc::c_int,
        _file: std::fs::File,
    }

    impl Redirect {
        fn new(target: libc::c_int, path: &Path) -> Redirect {
            let file = std::fs::File::create(path).unwrap();
            let saved = unsafe { libc::dup(target) };
            assert!(saved >= 0, "dup failed");
            let rc = unsafe { libc::dup2(file.as_raw_fd(), target) };
            assert_eq!(rc, target, "dup2 failed");
            Redirect {
                target,
                saved,
                _file: file,
            }
        }
    }

    impl Drop for Redirect {
        fn drop(&mut self) {
            unsafe {
                libc::dup2(self.saved, self.target);
                libc::close(self.saved);
            }
        }
    }

    fn assert_no_secrets(stdout: &str, stderr: &str) {
        for secret in [TOKEN, STREAM] {
            assert!(
                !stdout.contains(secret),
                "stdout contained the session secret: {stdout:?}"
            );
            assert!(
                !stderr.contains(secret),
                "stderr contained the session secret: {stderr:?}"
            );
        }
    }

    /// The process descriptors are shared with the test harness, which writes a status
    /// line per finished test. Assert the plugin's own marker and the absence of the
    /// session secrets, and ignore that harness noise.
    fn assert_session_stdio(stdout: &str, stderr: &str, plugin_ran: bool) {
        assert_eq!(
            stdout.contains("plugin-ran\n"),
            plugin_ran,
            "plugin marker, stdout={stdout:?}"
        );
        assert_no_secrets(stdout, stderr);
    }

    fn read_invocation(path: &Path) -> (Vec<String>, Option<String>) {
        let text = std::fs::read_to_string(path)
            .unwrap_or_else(|error| panic!("plugin did not record its argv ({error})"));
        let value: Value = serde_json::from_str(&text).unwrap();
        let argv = value["argv"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item.as_str().unwrap().to_string())
            .collect();
        let response_env = value["response_env"].as_str().map(str::to_string);
        (argv, response_env)
    }

    fn ecs_response() -> Value {
        json!({
            "clusterArn": "arn:aws:ecs:us-west-2:123456789012:cluster/my-cluster",
            "containerArn": "arn:aws:ecs:us-west-2:123456789012:container/my-cluster/abc123/web",
            "containerName": "web",
            "interactive": true,
            "session": {
                "sessionId": "ecs-session-1",
                "streamUrl": STREAM,
                "tokenValue": TOKEN,
            },
            "taskArn": "arn:aws:ecs:us-west-2:123456789012:task/my-cluster/abc123",
        })
    }

    fn describe_tasks() -> Value {
        json!({
            "tasks": [{
                "containers": [
                    {"name": "sidecar", "runtimeId": "not-this"},
                    {"name": "web", "runtimeId": "runtime-9"}
                ]
            }]
        })
    }

    fn handoff<'a>(profile: &'a str, endpoint: &'a str) -> Handoff<'a> {
        Handoff {
            region: "us-west-2",
            profile,
            endpoint_url: endpoint,
        }
    }

    #[test]
    fn execute_command_invokes_the_plugin_with_the_v2_argv() {
        let setup = PluginSetup::new(true, "0", None);
        let response = ecs_response();
        let seen = Mutex::new(Vec::new());
        let (result, stdout, stderr) = capture(&setup.dir.0, || {
            before_request("ecs", "execute-command").unwrap();
            let mut seen = seen.lock().unwrap();
            after_response(
                "ecs",
                "execute-command",
                None,
                &response,
                &handoff("", "https://ecs.us-west-2.amazonaws.com/"),
                &mut |operation, input| {
                    seen.push((operation.to_string(), input.cloned()));
                    Ok(describe_tasks())
                },
            )
        });

        assert_eq!(result.unwrap(), Some(0));
        assert_session_stdio(&stdout, &stderr, true);

        let calls = seen.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "describe-tasks");
        let body = calls[0].1.as_ref().unwrap();
        assert_eq!(body["cluster"], "my-cluster");
        assert_eq!(body["tasks"], json!(["abc123"]));
        assert!(!body.to_string().contains(TOKEN));

        let (argv, response_env) = read_invocation(&setup.log);
        assert_eq!(
            argv,
            vec![
                "{\"sessionId\": \"ecs-session-1\", \"streamUrl\": \"wss://streams.example.test/session\", \"tokenValue\": \"token-value-do-not-print\"}".to_string(),
                "us-west-2".to_string(),
                "StartSession".to_string(),
                String::new(),
                "{\"Target\": \"ecs:my-cluster_abc123_runtime-9\"}".to_string(),
                "https://ecs.us-west-2.amazonaws.com".to_string(),
            ]
        );
        // ECS always passes the session on argv. It does not also export it.
        assert_eq!(response_env, None);
    }

    #[test]
    fn the_plugin_exit_code_is_returned() {
        let setup = PluginSetup::new(true, "17", None);
        let response = ecs_response();
        let (result, stdout, stderr) = capture(&setup.dir.0, || {
            after_response(
                "ecs",
                "execute-command",
                None,
                &response,
                &handoff("", "https://ecs.us-west-2.amazonaws.com/"),
                &mut |_operation, _input| Ok(describe_tasks()),
            )
        });
        assert_eq!(result.unwrap(), Some(17));
        assert_session_stdio(&stdout, &stderr, true);
    }

    #[test]
    fn a_missing_plugin_is_an_error_and_prints_nothing() {
        let setup = PluginSetup::new(false, "0", None);
        let response = ecs_response();
        let (before, before_out, before_err) =
            capture(&setup.dir.0, || before_request("ecs", "execute-command"));
        let before = before.unwrap_err();
        assert_eq!(before.exit_code(), exit::GENERAL_ERROR);
        assert_eq!(before.message(), PLUGIN_NOT_FOUND);
        assert_session_stdio(&before_out, &before_err, false);

        let (after, stdout, stderr) = capture(&setup.dir.0, || {
            after_response(
                "ecs",
                "execute-command",
                None,
                &response,
                &handoff("", "https://ecs.us-west-2.amazonaws.com/"),
                &mut |_operation, _input| Ok(describe_tasks()),
            )
        });
        let after = after.unwrap_err();
        assert_eq!(after.exit_code(), exit::GENERAL_ERROR);
        assert_eq!(after.message(), PLUGIN_NOT_FOUND);
        assert!(!after.message().contains(TOKEN));
        assert!(!after.message().contains(STREAM));
        assert_session_stdio(&stdout, &stderr, false);
        // Unrelated commands are not gated on the plugin.
        assert!(before_request("ssm", "start-session").is_ok());
        assert!(before_request("ecs", "describe-tasks").is_ok());
    }

    #[test]
    fn other_operations_do_not_start_a_session() {
        let setup = PluginSetup::new(true, "0", None);
        let (result, stdout, stderr) = capture(&setup.dir.0, || {
            after_response(
                "ecs",
                "describe-tasks",
                None,
                &json!({"tasks": [], "tokenValue": TOKEN, "streamUrl": STREAM}),
                &handoff("", "https://ecs.us-west-2.amazonaws.com/"),
                &mut |_operation, _input| panic!("a non-session operation must not call AWS again"),
            )
        });
        assert_eq!(result.unwrap(), None);
        assert_session_stdio(&stdout, &stderr, false);
    }

    #[test]
    fn start_session_passes_a_current_plugin_the_response_in_the_environment() {
        let setup = PluginSetup::new(true, "0", Some("1.2.764.0"));
        // Deliberately not the order the plugin must receive. The reference builds a
        // fresh dict — SessionId, TokenValue, StreamUrl — rather than dumping the
        // response.
        let response = json!({
            "StreamUrl": STREAM,
            "SessionId": "ssm-session-1",
            "TokenValue": TOKEN,
        });
        let request = json!({
            "Target": "i-abc123",
            "DocumentName": "AWS-StartSSHSession",
        });
        let calls = Mutex::new(0u32);
        let (result, stdout, stderr) = capture(&setup.dir.0, || {
            let mut calls = calls.lock().unwrap();
            after_response(
                "ssm",
                "start-session",
                Some(&request),
                &response,
                &handoff("ops", "https://ssm.us-west-2.amazonaws.com/"),
                &mut |_operation, _input| {
                    *calls += 1;
                    Ok(Value::Null)
                },
            )
        });
        assert_eq!(result.unwrap(), Some(0));
        assert_eq!(
            *calls.lock().unwrap(),
            0,
            "a found plugin must not terminate the session"
        );
        assert_session_stdio(&stdout, &stderr, true);
        assert!(
            !stderr.contains("outdated"),
            "a current plugin was warned: stderr={stderr:?}"
        );

        let (argv, response_env) = read_invocation(&setup.log);
        let session = "{\"SessionId\": \"ssm-session-1\", \"TokenValue\": \"token-value-do-not-print\", \"StreamUrl\": \"wss://streams.example.test/session\"}";
        assert_eq!(
            argv,
            vec![
                "AWS_SSM_START_SESSION_RESPONSE".to_string(),
                "us-west-2".to_string(),
                "StartSession".to_string(),
                "ops".to_string(),
                "{\"Target\": \"i-abc123\", \"DocumentName\": \"AWS-StartSSHSession\"}".to_string(),
                "https://ssm.us-west-2.amazonaws.com".to_string(),
            ]
        );
        assert_eq!(response_env.as_deref(), Some(session));
        assert!(argv
            .iter()
            .all(|arg| !arg.contains(TOKEN) && !arg.contains(STREAM)));
    }

    #[test]
    fn start_session_passes_an_old_plugin_the_response_on_argv() {
        let setup = PluginSetup::new(true, "0", Some("1.2.497.0"));
        let response = json!({
            "SessionId": "ssm-session-1",
            "TokenValue": TOKEN,
            "StreamUrl": STREAM,
        });
        let (result, stdout, stderr) = capture(&setup.dir.0, || {
            after_response(
                "ssm",
                "start-session",
                Some(&json!({"Target": "i-abc123"})),
                &response,
                &handoff("", "https://ssm.us-west-2.amazonaws.com"),
                &mut |_operation, _input| Ok(Value::Null),
            )
        });
        assert_eq!(result.unwrap(), Some(0));
        assert_session_stdio(&stdout, &stderr, true);
        assert!(
            stderr.contains("An outdated SessionManagerPlugin version detected"),
            "stderr={stderr:?}"
        );
        assert!(!stderr.contains(TOKEN) && !stderr.contains(STREAM));

        let (argv, response_env) = read_invocation(&setup.log);
        assert_eq!(
            argv[0],
            "{\"SessionId\": \"ssm-session-1\", \"TokenValue\": \"token-value-do-not-print\", \"StreamUrl\": \"wss://streams.example.test/session\"}"
        );
        assert_eq!(response_env, None);
        assert_eq!(argv[3], "");
        assert_eq!(argv[4], "{\"Target\": \"i-abc123\"}");
    }

    #[test]
    fn a_missing_start_session_plugin_terminates_the_session() {
        let setup = PluginSetup::new(false, "0", None);
        let response = json!({
            "SessionId": "ssm-session-1",
            "TokenValue": TOKEN,
            "StreamUrl": STREAM,
        });
        let seen = Mutex::new(Vec::new());
        let (result, stdout, stderr) = capture(&setup.dir.0, || {
            let mut seen = seen.lock().unwrap();
            after_response(
                "ssm",
                "start-session",
                Some(&json!({"Target": "i-abc123"})),
                &response,
                &handoff("", "https://ssm.us-west-2.amazonaws.com/"),
                &mut |operation, input| {
                    seen.push((operation.to_string(), input.cloned()));
                    Ok(json!({}))
                },
            )
        });
        let error = result.unwrap_err();
        assert_eq!(error.exit_code(), exit::GENERAL_ERROR);
        assert_eq!(error.message(), PLUGIN_NOT_FOUND);
        assert_session_stdio(&stdout, &stderr, false);
        let calls = seen.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "terminate-session");
        let body = calls[0].1.as_ref().unwrap();
        assert_eq!(body["SessionId"], "ssm-session-1");
        assert!(body.get("TokenValue").is_none());
        assert!(body.get("StreamUrl").is_none());
        assert!(!body.to_string().contains(TOKEN));
    }

    #[test]
    fn a_task_with_no_containers_does_not_start_the_plugin() {
        let setup = PluginSetup::new(true, "0", None);
        let (result, stdout, stderr) = capture(&setup.dir.0, || {
            after_response(
                "ecs",
                "execute-command",
                None,
                &ecs_response(),
                &handoff("", "https://ecs.us-west-2.amazonaws.com/"),
                &mut |_operation, _input| Ok(json!({"tasks": []})),
            )
        });
        let error = result.unwrap_err();
        assert_eq!(error.message(), TASK_NOT_FOUND);
        assert_session_stdio(&stdout, &stderr, false);
    }
}
