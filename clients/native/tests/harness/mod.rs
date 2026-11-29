//! Multi-process interop harness: spawns the REAL `signal-fish-server` binary
//! plus N `signal-fish-reference-native` client binaries and asserts global
//! properties over the clients' JSONL stdout streams.
//!
//! # Infrastructure (mirrors the proven `tests/v3_multiprocess_e2e.rs` patterns)
//!
//! - **Server binary**: taken from the REQUIRED `SIGNAL_FISH_SERVER_BIN` env
//!   var (this crate is standalone, so `CARGO_BIN_EXE_*` only exists for its
//!   own binaries). Missing/invalid values panic with setup instructions.
//! - **Configuration**: each spawn writes a per-test temp config file and
//!   points the child at it via `SIGNAL_FISH_CONFIG_PATH` with the working
//!   directory set to the temp dir; the port is ALSO pinned via
//!   `SIGNAL_FISH__PORT` and every inherited `SIGNAL_FISH*` variable is
//!   scrubbed (env overrides merge last in the server's loader). The config
//!   keeps everything local: in-memory storage, an open app-ID policy, the
//!   per-scenario `session.default_topology`, and generous rate limits. Normal
//!   scenarios disable TURN and use no STUN URLs; the dedicated TURN suite
//!   injects one local coturn URL and exercises the production shared-secret
//!   credential path.
//! - **Ports**: reserved by binding `0.0.0.0:0` and released to the child;
//!   the reserve-release-spawn race is absorbed by up to 3 attempts with
//!   fresh ports.
//! - **Readiness**: `/v2/health` is polled with a hand-rolled HTTP GET over a
//!   plain `TcpStream` (no HTTP client dependency) under a hard deadline,
//!   detecting early child exits via `try_wait`.
//! - **Cleanup**: both server and client guards use `kill_on_drop(true)` plus
//!   explicit `start_kill` on drop, so panicking tests leak no processes.
//! - **Timeouts**: every await is deadline-bounded; timeouts panic with the
//!   child's recent events and captured stderr for diagnosis.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::net::TcpStream;
use tokio::process::{Child, ChildStdout, Command};
use tokio::time::Instant;

const HEALTH_DEADLINE: Duration = Duration::from_secs(15);
const HEALTH_POLL_INTERVAL: Duration = Duration::from_millis(100);
const HEALTH_IO_TIMEOUT: Duration = Duration::from_secs(2);
const SPAWN_ATTEMPTS: usize = 3;
const DIAGNOSTIC_DIR_ENV: &str = "SIGNAL_FISH_INTEROP_ARTIFACT_DIR";

fn redact_diagnostics(mut content: String) -> String {
    for name in [
        "SIGNAL_FISH_TURN_INTEROP_SECRET",
        "SIGNAL_FISH_TURN_INTEROP_BAD_SECRET",
    ] {
        if let Ok(secret) = std::env::var(name) {
            if !secret.is_empty() {
                content = content.replace(&secret, "[REDACTED]");
            }
        }
    }
    content
}

fn persist_diagnostic(name: &str, content: String) {
    let Some(directory) = std::env::var_os(DIAGNOSTIC_DIR_ENV).map(PathBuf::from) else {
        return;
    };
    if let Err(error) = std::fs::create_dir_all(&directory)
        .and_then(|()| std::fs::write(directory.join(name), redact_diagnostics(content)))
    {
        eprintln!("failed to persist interoperability diagnostic {name}: {error}");
    }
}

fn diagnostic_id(spec: &ClientSpec<'_>) -> String {
    let port = spec
        .server_url
        .split(':')
        .nth(2)
        .and_then(|part| part.split('/').next())
        .unwrap_or("unknown-port");
    format!("{port}-{}", spec.name)
}

/// Generous per-event ceiling: a CI scheduling budget, not an expected wait.
pub const EVENT_TIMEOUT: Duration = Duration::from_secs(30);
/// Ceiling for a client process to finish its whole scenario and exit.
pub const CLIENT_EXIT_TIMEOUT: Duration = Duration::from_secs(120);

/// Shared app label every harness-spawned client authenticates with
/// (issue #520): rooms are application-scoped, and the interop scenarios
/// join rooms across client kinds (native ↔ browser), so all clients must
/// present the same tenant.
pub const INTEROP_APP_ID: &str = "reference-interop-app";

/// Resolve the server binary path from the REQUIRED `SIGNAL_FISH_SERVER_BIN`
/// env var, with actionable failure messages.
pub fn server_binary_path() -> PathBuf {
    let Some(raw) = std::env::var_os("SIGNAL_FISH_SERVER_BIN") else {
        panic!(
            "SIGNAL_FISH_SERVER_BIN is not set. The interop tests drive the real server \
             binary: run `cargo build --bin signal-fish-server` at the repository root and \
             set SIGNAL_FISH_SERVER_BIN=<repo>/target/debug/signal-fish-server (or use the \
             runner script scripts/run-webrtc-interop.sh)."
        );
    };
    let path = PathBuf::from(raw);
    assert!(
        path.is_file(),
        "SIGNAL_FISH_SERVER_BIN points at {path:?}, which is not a file. Run \
         `cargo build --bin signal-fish-server` at the repository root first \
         (or use scripts/run-webrtc-interop.sh)."
    );
    path
}

/// Resolve the browser reference client's built CLI bundle from the REQUIRED
/// `SIGNAL_FISH_BROWSER_CLI` env var (browser interop cells only), with
/// actionable failure messages. The bundle is run via `node`.
pub fn browser_cli_path() -> PathBuf {
    let Some(raw) = std::env::var_os("SIGNAL_FISH_BROWSER_CLI") else {
        panic!(
            "SIGNAL_FISH_BROWSER_CLI is not set. The browser interop tests drive the \
             browser reference client via Node: run `npm ci && npm run build` in \
             clients/browser/ and set SIGNAL_FISH_BROWSER_CLI=<repo>/clients/browser/dist/cli.js \
             (or use the runner script scripts/run-browser-interop.sh)."
        );
    };
    let path = PathBuf::from(raw);
    assert!(
        path.is_file(),
        "SIGNAL_FISH_BROWSER_CLI points at {path:?}, which is not a file. Run \
         `npm ci && npm run build` in clients/browser/ first \
         (or use scripts/run-browser-interop.sh)."
    );
    path
}

/// Guard around the spawned server binary. Dropping it kills the child
/// (`start_kill` plus `kill_on_drop(true)` at spawn).
pub struct ServerProcess {
    child: Option<Child>,
    pub port: u16,
    stdout_path: PathBuf,
    stderr_path: PathBuf,
    /// Owns the temp config + captured output + child working directory.
    _workdir: tempfile::TempDir,
}

impl ServerProcess {
    /// `ws://127.0.0.1:PORT/v3/ws` — the endpoint clients connect to.
    pub fn v3_ws_url(&self) -> String {
        format!("ws://127.0.0.1:{}/v3/ws", self.port)
    }

    /// `ws://127.0.0.1:PORT/v2/ws` — the legacy endpoint; a faithful v2
    /// client connects here (it would not know `/v3/ws` exists). Rooms are
    /// shared across both endpoints (same server state).
    pub fn v2_ws_url(&self) -> String {
        format!("ws://127.0.0.1:{}/v2/ws", self.port)
    }

    /// The child's captured stdout/stderr, for spawn-failure diagnostics.
    fn captured_output(&self) -> String {
        let read = |label: &str, path: &PathBuf| {
            let content = std::fs::read_to_string(path)
                .unwrap_or_else(|error| format!("<failed to read {label}: {error}>"));
            format!("--- server {label} ---\n{content}")
        };
        format!(
            "{}\n{}",
            read("stdout", &self.stdout_path),
            read("stderr", &self.stderr_path)
        )
    }

    /// Start the real Unix shutdown drain and wait for its committed barrier.
    #[cfg(unix)]
    pub async fn begin_drain(&mut self) {
        let pid = self
            .child
            .as_ref()
            .and_then(Child::id)
            .expect("live server pid");
        let status = tokio::time::timeout(
            Duration::from_secs(5),
            Command::new("kill")
                .arg("-TERM")
                .arg(pid.to_string())
                .status(),
        )
        .await
        .expect("signal server within deadline")
        .expect("send SIGTERM");
        assert!(status.success(), "SIGTERM failed: {status}");
        tokio::time::timeout(EVENT_TIMEOUT, async {
            loop {
                if self
                    .captured_output()
                    .contains("Server shutdown drain started")
                {
                    break;
                }
                assert!(
                    self.child.as_mut().unwrap().try_wait().unwrap().is_none(),
                    "server exited before drain barrier; {}",
                    self.captured_output()
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("server drain starts within deadline");
    }

    /// Stop and reap the server before its temporary diagnostic directory is
    /// released. Drop remains the panic-path emergency kill.
    pub async fn shutdown(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        if let Err(error) = child.start_kill() {
            eprintln!("failed to stop server process: {error}");
        }
        match tokio::time::timeout(Duration::from_secs(5), child.wait()).await {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => eprintln!("failed to reap server process: {error}"),
            Err(_) => eprintln!("server process did not exit within diagnostic shutdown window"),
        }
    }
}

impl Drop for ServerProcess {
    fn drop(&mut self) {
        if let Some(child) = self.child.as_mut() {
            if let Err(error) = child.start_kill() {
                eprintln!("failed to kill server process on drop: {error}");
            }
        }
        for (label, path) in [("stdout", &self.stdout_path), ("stderr", &self.stderr_path)] {
            persist_diagnostic(
                &format!("server-{}-{label}.log", self.port),
                std::fs::read_to_string(path)
                    .unwrap_or_else(|error| format!("<failed to read server {label}: {error}>")),
            );
        }
    }
}

/// Reserve a currently-free port by binding `0.0.0.0:0` (the address the
/// server binds), reading the assignment, and releasing the listener.
fn reserve_port() -> u16 {
    let probe = std::net::TcpListener::bind(("0.0.0.0", 0)).expect("bind port probe");
    let port = probe.local_addr().expect("port probe local_addr").port();
    drop(probe);
    port
}

/// Spawn the server on a fresh free port with the given default
/// topology, retrying with a NEW port on failure (absorbs the
/// reserve-release-spawn race).
pub async fn spawn_server(default_topology: &str) -> ServerProcess {
    spawn_server_with_config(default_topology, None, &[]).await
}

/// Spawn the server with production TURN credential minting enabled.
pub async fn spawn_server_with_turn(
    default_topology: &str,
    turn_url: &str,
    static_auth_secret: &str,
) -> ServerProcess {
    spawn_server_with_config(default_topology, Some((turn_url, static_auth_secret)), &[]).await
}

/// Spawn the server with additional `SIGNAL_FISH__*` environment overrides
/// applied after the ambient scrub (issue #627: the opt-in protocol knobs —
/// e.g. `SIGNAL_FISH__PROTOCOL__ENABLE_RKYV_GAME_DATA=true` — that no config
/// file in the harness needs to carry).
pub async fn spawn_server_with_extra_env(
    default_topology: &str,
    extra_env: &[(&'static str, String)],
) -> ServerProcess {
    spawn_server_with_config(default_topology, None, extra_env).await
}

async fn spawn_server_with_config(
    default_topology: &str,
    turn: Option<(&str, &str)>,
    extra_env: &[(&'static str, String)],
) -> ServerProcess {
    let mut failures = Vec::new();
    for attempt in 1..=SPAWN_ATTEMPTS {
        let port = reserve_port();
        match try_spawn_server(port, default_topology, turn, extra_env).await {
            Ok(server) => return server,
            Err(failure) => failures.push(format!("attempt {attempt} (port {port}): {failure}")),
        }
    }
    panic!(
        "server binary failed to become healthy after {SPAWN_ATTEMPTS} attempts:\n{}",
        failures.join("\n")
    );
}

/// One spawn attempt: write the temp config, launch the child with a scrubbed
/// environment, and wait for `/v2/health`.
async fn try_spawn_server(
    port: u16,
    default_topology: &str,
    turn: Option<(&str, &str)>,
    extra_env: &[(&'static str, String)],
) -> Result<ServerProcess, String> {
    let workdir = tempfile::tempdir().expect("create temp workdir");
    let config_path = workdir.path().join("server-config.json");
    let turn_config = turn.map_or_else(
        || {
            json!({
                "enabled": false,
                "stun_urls": []
            })
        },
        |(url, secret)| {
            json!({
                "enabled": true,
                "static_auth_secret": secret,
                "urls": [url],
                "stun_urls": [],
                "credential_ttl_secs": 300
            })
        },
    );
    let config = json!({
        "port": port,
        "server": {
            "enable_reconnection": true,
            "reconnection_window": 300
        },
        "security": {
            "enforce_app_id_allowlist": false,
            "require_metrics_auth": false,
            "cors_origins": "*"
        },
        "protocol": {
            "sdk_compatibility": { "enforce": false }
        },
        "session": {
            "default_topology": default_topology,
            "enable_webrtc": true
        },
        // Normal scenarios have no TURN or public STUN and therefore gather
        // host candidates only. The dedicated TURN scenario supplies exactly
        // one local coturn URL through `turn_config`; neither mode consults a
        // public ICE service.
        "turn": turn_config,
        // Generous rate limits: three clients trickle ICE simultaneously.
        "rate_limit": {
            "max_room_creations": 100,
            "time_window": 60,
            "max_join_attempts": 100,
            "max_signals": 100000,
            "max_signal_errors": 1000
        },
        "logging": {
            "enable_file_logging": false
        }
    });
    std::fs::write(
        &config_path,
        serde_json::to_vec_pretty(&config).expect("serialize server config"),
    )
    .expect("write server config");

    let stdout_path = workdir.path().join("server-stdout.log");
    let stderr_path = workdir.path().join("server-stderr.log");
    let stdout_file = std::fs::File::create(&stdout_path).expect("create stdout capture");
    let stderr_file = std::fs::File::create(&stderr_path).expect("create stderr capture");

    let mut command = Command::new(server_binary_path());
    command
        .current_dir(workdir.path())
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file))
        .kill_on_drop(true);
    // Scrub every inherited SIGNAL_FISH* variable: ambient config JSON, config
    // paths, or SIGNAL_FISH__* field overrides would silently override the
    // temp config (env overrides are applied last by the server's loader).
    for (key, _) in std::env::vars_os() {
        if key
            .to_str()
            .is_some_and(|key| key.starts_with("SIGNAL_FISH"))
        {
            command.env_remove(&key);
        }
    }
    command.env("SIGNAL_FISH_CONFIG_PATH", &config_path);
    command.env("SIGNAL_FISH__PORT", port.to_string());
    // Harness-requested overrides come last (the server applies env on top of
    // the config file), after the scrub, so they cannot be shadowed by ambient
    // `SIGNAL_FISH*` variables.
    for (key, value) in extra_env {
        command.env(key, value);
    }

    let child = command.spawn().expect("spawn the server binary");
    let mut server = ServerProcess {
        child: Some(child),
        port,
        stdout_path,
        stderr_path,
        _workdir: workdir,
    };

    match wait_until_healthy(&mut server).await {
        Ok(()) => Ok(server),
        Err(reason) => Err(format!(
            "{reason}; captured child output:\n{}",
            server.captured_output()
        )),
    }
}

/// Poll `/v2/health` until it answers 200 (or the deadline passes / the child
/// exits early). Hand-rolled HTTP GET over a plain TcpStream: the readiness
/// probe needs no HTTP client dependency.
async fn wait_until_healthy(server: &mut ServerProcess) -> Result<(), String> {
    let deadline = Instant::now() + HEALTH_DEADLINE;
    loop {
        let child = server
            .child
            .as_mut()
            .ok_or_else(|| "health poll requires a live child".to_string())?;
        match child.try_wait() {
            Ok(Some(status)) => {
                return Err(format!("server process exited early with {status}"));
            }
            Ok(None) => {}
            Err(error) => return Err(format!("failed to poll server process: {error}")),
        }

        if health_endpoint_answers_ok(server.port).await {
            return Ok(());
        }

        if Instant::now() >= deadline {
            return Err(format!(
                "health endpoint on port {} not ready within {HEALTH_DEADLINE:?}",
                server.port
            ));
        }
        tokio::time::sleep(HEALTH_POLL_INTERVAL).await;
    }
}

/// One bounded `GET /v2/health` probe; any failure means "not ready yet".
async fn health_endpoint_answers_ok(port: u16) -> bool {
    let connect = tokio::time::timeout(HEALTH_IO_TIMEOUT, TcpStream::connect(("127.0.0.1", port)));
    let Ok(Ok(mut stream)) = connect.await else {
        return false;
    };
    let request =
        format!("GET /v2/health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    let write = tokio::time::timeout(HEALTH_IO_TIMEOUT, stream.write_all(request.as_bytes()));
    if !matches!(write.await, Ok(Ok(()))) {
        return false;
    }
    let mut response = Vec::new();
    let read = tokio::time::timeout(HEALTH_IO_TIMEOUT, stream.read_to_end(&mut response));
    if !matches!(read.await, Ok(Ok(_))) {
        return false;
    }
    let response = String::from_utf8_lossy(&response);
    response.starts_with("HTTP/1.1 200") || response.starts_with("HTTP/1.0 200")
}

/// Guard around one spawned reference-client binary; collects every stdout
/// JSONL event it emits into [`ClientProcess::events`].
pub struct ClientProcess {
    pub name: String,
    child: Option<Child>,
    lines: Lines<BufReader<ChildStdout>>,
    /// Every parsed stdout event, in emission order (grows as events are read).
    pub events: Vec<Value>,
    stderr_path: PathBuf,
    diagnostic_id: String,
}

impl Drop for ClientProcess {
    fn drop(&mut self) {
        if let Some(child) = self.child.as_mut() {
            if let Err(error) = child.start_kill() {
                eprintln!("failed to kill client {} on drop: {error}", self.name);
            }
        }
        persist_diagnostic(
            &format!("client-{}-stderr.log", self.diagnostic_id),
            std::fs::read_to_string(&self.stderr_path)
                .unwrap_or_else(|error| format!("<failed to read client stderr: {error}>")),
        );
        let mut events = self
            .events
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        if !events.is_empty() {
            events.push('\n');
        }
        persist_diagnostic(
            &format!("client-{}-events.jsonl", self.diagnostic_id),
            events,
        );
    }
}

/// Builder for one reference-client invocation (keeps scenario code terse).
pub struct ClientSpec<'a> {
    pub name: &'a str,
    pub server_url: &'a str,
    pub game_name: &'a str,
    /// `None` creates the room; `Some(code)` joins by code.
    pub join_code: Option<&'a str>,
    pub peers: usize,
    pub exchange: bool,
    pub relay_payload: Option<&'a str>,
    pub extra_args: &'a [&'a str],
}

/// #1639: the Godot profile's one-millisecond lifetime can abandon an
/// exchange probe before transmission. Every Godot exchange must enable the
/// confirmed-expiry replacement; other profiles keep the ordinary one-shot
/// send.
pub fn godot_exchange_resends_expired_probe(extra_args: &[&str]) -> bool {
    extra_args
        .windows(2)
        .any(|args| args == ["--channel-profile", "godot"])
}

/// Add the exchange flags to a native client command. Kept separate from the
/// spawn path so a test can inspect the exact arguments (#1639).
pub fn configure_exchange_args(command: &mut Command, exchange: bool, extra_args: &[&str]) {
    if !exchange {
        return;
    }
    command.arg("--exchange");
    if godot_exchange_resends_expired_probe(extra_args) {
        command.arg("--interop-resend-expired-probe");
    }
}

/// Spawn one reference-client binary; its stderr goes to a file under
/// `workdir`, stdout is piped for JSONL event reading.
pub fn spawn_client(spec: &ClientSpec<'_>, workdir: &Path) -> ClientProcess {
    spawn_client_with_windows(spec, workdir, 45, 90)
}

/// Spawn a native client with explicit soft and hard deadlines.
///
/// Most scenarios use [`spawn_client`]'s generous CI ceilings. Failure-path
/// regressions use shorter windows so a deliberately unmet criterion remains
/// deterministic without adding tens of seconds to every interop run.
pub fn native_client_command(
    spec: &ClientSpec<'_>,
    workdir: &Path,
    run_for_secs: u64,
    max_runtime_secs: u64,
) -> (Command, PathBuf) {
    let stderr_path = workdir.join(format!("client-{}-stderr.log", spec.name));
    let stderr_file = std::fs::File::create(&stderr_path).expect("create client stderr capture");

    let mut command = Command::new(env!("CARGO_BIN_EXE_signal-fish-reference-native"));
    command
        .arg("--server-url")
        .arg(spec.server_url)
        .arg("--game-name")
        .arg(spec.game_name)
        .arg("--player-name")
        .arg(spec.name)
        // One shared app label for every client kind the harness spawns:
        // rooms are application-scoped (issue #520), and the interop
        // scenarios join rooms across client kinds, so all of them must
        // present the same tenant.
        .arg("--app-id")
        .arg(INTEROP_APP_ID)
        .arg("--peers")
        .arg(spec.peers.to_string())
        // Soft/hard windows sized for slow CI machines; clients exit as soon
        // as their criteria are met, so these are ceilings, not durations.
        .arg("--run-for-secs")
        .arg(run_for_secs.to_string())
        .arg("--max-runtime-secs")
        .arg(max_runtime_secs.to_string());
    match spec.join_code {
        Some(code) => {
            command.arg("--join-code").arg(code);
        }
        None => {
            command.arg("--create-room");
        }
    }
    configure_exchange_args(&mut command, spec.exchange, spec.extra_args);
    if let Some(payload) = spec.relay_payload {
        command.arg("--relay-payload").arg(payload);
    }
    command.args(spec.extra_args);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(stderr_file))
        .env("RUST_LOG", "info")
        .kill_on_drop(true);
    (command, stderr_path)
}

pub fn spawn_client_with_windows(
    spec: &ClientSpec<'_>,
    workdir: &Path,
    run_for_secs: u64,
    max_runtime_secs: u64,
) -> ClientProcess {
    let (mut command, stderr_path) =
        native_client_command(spec, workdir, run_for_secs, max_runtime_secs);
    let mut child = command.spawn().expect("spawn the reference client binary");
    let stdout = child.stdout.take().expect("client stdout is piped");
    ClientProcess {
        name: spec.name.to_string(),
        child: Some(child),
        lines: BufReader::new(stdout).lines(),
        events: Vec::new(),
        stderr_path,
        diagnostic_id: diagnostic_id(spec),
    }
}

/// Spawn one BROWSER reference client (`node <SIGNAL_FISH_BROWSER_CLI> …`);
/// same flag surface, JSONL event contract, and exit codes as the native
/// client, so the resulting [`ClientProcess`] is interchangeable with
/// [`spawn_client`]'s. The Node CLI reaps its Chromium child on every exit
/// path (including this harness's kill-on-drop SIGKILL, via a detached
/// reaper), so dropping the guard leaks no browser processes.
pub fn spawn_browser_client(spec: &ClientSpec<'_>, workdir: &Path) -> ClientProcess {
    let stderr_path = workdir.join(format!("client-{}-stderr.log", spec.name));
    let stderr_file = std::fs::File::create(&stderr_path).expect("create client stderr capture");

    let mut command = Command::new("node");
    command
        .arg(browser_cli_path())
        .arg("--server-url")
        .arg(spec.server_url)
        .arg("--game-name")
        .arg(spec.game_name)
        .arg("--player-name")
        .arg(spec.name)
        // Same shared tenant label as the native spawner above (issue #520).
        .arg("--app-id")
        .arg(INTEROP_APP_ID)
        .arg("--peers")
        .arg(spec.peers.to_string())
        // Same ceilings as the native spawn (Chromium launch eats ~1-2 s of
        // the soft window; clients still exit as soon as criteria are met).
        .arg("--run-for-secs")
        .arg("45")
        .arg("--max-runtime-secs")
        .arg("90");
    match spec.join_code {
        Some(code) => {
            command.arg("--join-code").arg(code);
        }
        None => {
            command.arg("--create-room");
        }
    }
    if spec.exchange {
        command.arg("--exchange");
    }
    if let Some(payload) = spec.relay_payload {
        command.arg("--relay-payload").arg(payload);
    }
    command.args(spec.extra_args);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(stderr_file))
        .kill_on_drop(true);

    let mut child = command
        .spawn()
        .expect("spawn the browser reference client (node)");
    let stdout = child.stdout.take().expect("client stdout is piped");
    ClientProcess {
        name: spec.name.to_string(),
        child: Some(child),
        lines: BufReader::new(stdout).lines(),
        events: Vec::new(),
        stderr_path,
        diagnostic_id: diagnostic_id(spec),
    }
}

impl ClientProcess {
    /// Full captured stderr for scenario-specific diagnostic assertions.
    pub fn stderr_text(&self) -> String {
        std::fs::read_to_string(&self.stderr_path)
            .unwrap_or_else(|error| format!("<failed to read stderr: {error}>"))
    }

    /// OS pid of the still-running client process (panics once reaped).
    pub fn pid(&self) -> u32 {
        self.child
            .as_ref()
            .and_then(Child::id)
            .expect("client process already exited or was reaped")
    }

    /// Assert that the child is still alive without consuming its stdout.
    pub fn assert_running(&mut self, context: &str) {
        let child = self.child.as_mut().expect("client process already reaped");
        match child.try_wait() {
            Ok(None) => {}
            Ok(Some(status)) => panic!(
                "client {} exited early ({status}) {context};\n{}",
                self.name,
                self.diagnostics()
            ),
            Err(error) => panic!(
                "client {} could not be polled {context}: {error};\n{}",
                self.name,
                self.diagnostics()
            ),
        }
    }

    /// Terminate and reap a client to drive real sibling-departure paths.
    pub async fn terminate(&mut self) {
        let mut child = self.child.take().expect("client process already reaped");
        child
            .start_kill()
            .unwrap_or_else(|error| panic!("failed to terminate client {}: {error}", self.name));
        tokio::time::timeout(Duration::from_secs(5), child.wait())
            .await
            .unwrap_or_else(|_| panic!("client {} did not terminate in time", self.name))
            .unwrap_or_else(|error| panic!("failed to reap client {}: {error}", self.name));
    }

    /// Read events until one named `event_name` arrives; panics (with
    /// diagnostics) on timeout, EOF, or a non-JSONL stdout line.
    pub async fn await_event(&mut self, event_name: &str, timeout: Duration) -> Value {
        let deadline = Instant::now() + timeout;
        loop {
            match self
                .next_event_before(deadline, &format!("awaiting `{event_name}`"))
                .await
            {
                Some(event) => {
                    if event.get("event").and_then(Value::as_str) == Some(event_name) {
                        return event;
                    }
                }
                None => panic!(
                    "client {}: stdout ended before `{event_name}`;\n{}",
                    self.name,
                    self.diagnostics()
                ),
            }
        }
    }

    /// Like [`Self::await_event`], but first satisfied by an ALREADY recorded
    /// event. Use when several awaited events have no fixed relative order
    /// (e.g. a pair connecting vs. a sibling departing): plain `await_event`
    /// only scans forward, so awaiting them in the wrong order would wait
    /// forever for an event that was already consumed.
    pub async fn await_event_or_recorded(&mut self, event_name: &str, timeout: Duration) -> Value {
        if let Some(event) = self
            .events
            .iter()
            .find(|event| event.get("event").and_then(Value::as_str) == Some(event_name))
        {
            return event.clone();
        }
        self.await_event(event_name, timeout).await
    }

    /// Read and record the next event line before `deadline`; `None` on EOF.
    async fn next_event_before(&mut self, deadline: Instant, context: &str) -> Option<Value> {
        let read = tokio::time::timeout_at(deadline, self.lines.next_line()).await;
        let line = read
            .unwrap_or_else(|_elapsed| {
                panic!(
                    "client {}: timed out {context};\n{}",
                    self.name,
                    self.diagnostics()
                )
            })
            .unwrap_or_else(|error| {
                panic!(
                    "client {}: stdout read error: {error};\n{}",
                    self.name,
                    self.diagnostics()
                )
            })?;
        let event: Value = serde_json::from_str(&line).unwrap_or_else(|error| {
            panic!(
                "client {}: stdout line is not a JSON event ({error}): {line}",
                self.name
            )
        });
        self.events.push(event.clone());
        Some(event)
    }

    /// Reap without reading stdout to exercise a stalled event consumer.
    pub async fn wait_without_stdout(&mut self, timeout: Duration) -> i32 {
        let mut child = self.child.take().expect("client child already reaped");
        let status = tokio::time::timeout(timeout, child.wait())
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "client did not stop with unread stdout;\n{}",
                    self.diagnostics()
                )
            })
            .expect("reap the client with unread stdout");
        status.code().expect("client exits without a signal")
    }

    /// Drain every remaining event to EOF, reap the child, and return its exit
    /// code. All reads and the reap share one deadline.
    pub async fn drain_to_exit(&mut self, timeout: Duration) -> i32 {
        let deadline = Instant::now() + timeout;
        while let Some(_event) = self
            .next_event_before(deadline, "draining events to process exit")
            .await
        {
            // Every event is recorded by next_event_before; nothing else to do.
        }
        let mut child = self.child.take().expect("client child already reaped");
        let status = tokio::time::timeout_at(deadline, child.wait())
            .await
            .unwrap_or_else(|_elapsed| {
                panic!(
                    "client {}: stdout closed but the process did not exit;\n{}",
                    self.name,
                    self.diagnostics()
                )
            })
            .unwrap_or_else(|error| {
                panic!("client {}: failed to reap process: {error}", self.name)
            });
        status.code().unwrap_or_else(|| {
            panic!(
                "client {}: terminated by signal ({status});\n{}",
                self.name,
                self.diagnostics()
            )
        })
    }

    /// Recent events plus captured stderr, for failure messages.
    pub fn diagnostics(&self) -> String {
        let stderr = self.stderr_text();
        format!(
            "{}\n--- client {} stderr ---\n{}",
            event_diagnostics(&self.events),
            self.name,
            stderr
        )
    }
}

/// Format the captured event evidence used in every client failure message.
pub fn event_diagnostics(events: &[Value]) -> String {
    const EVENT_TAIL: usize = 12;
    let tail_start = events.len().saturating_sub(EVENT_TAIL);
    let recent: Vec<String> = events[tail_start..].iter().map(Value::to_string).collect();
    format!(
        "transport event counts (full captured history):\n{}\nlast {} events:\n{}",
        transport_event_summary(events),
        recent.len(),
        recent.join("\n")
    )
}

/// Keep pair roles, states and per-label progress even after they leave the
/// recent-event tail. Counts include retries; they do not assert delivery.
pub fn transport_event_summary(events: &[Value]) -> String {
    let mut counts = std::collections::BTreeMap::<String, usize>::new();
    for event in events {
        if !matches!(
            event.get("event").and_then(Value::as_str),
            Some(
                "session_plan"
                    | "new_peer"
                    | "pc_state"
                    | "channel_open"
                    | "channel_closed"
                    | "channel_message_sent"
                    | "channel_message"
                    | "p2p_pair_connected"
                    | "p2p_pair_reconnected"
                    | "transport_status_sent"
                    | "peer_transport_status"
                    | "fallback_engaged"
            )
        ) {
            continue;
        }
        let summary: serde_json::Map<String, Value> = [
            "event",
            "peer",
            "peer_id",
            "label",
            "state",
            "you_initiate",
            "topology",
            "transport",
            "host",
            "peers",
            "fallback",
            "connected",
        ]
        .into_iter()
        .filter_map(|field| {
            event
                .get(field)
                .map(|value| (field.to_string(), value.clone()))
        })
        .collect();
        *counts
            .entry(Value::Object(summary).to_string())
            .or_default() += 1;
    }
    if counts.is_empty() {
        return "<none>".to_string();
    }
    counts
        .into_iter()
        .map(|(event, count)| format!("{count} x {event}"))
        .collect::<Vec<_>>()
        .join("\n")
}

// ---------------------------------------------------------------------------
// Event-log query helpers (operate on fully drained `events` vectors).
// ---------------------------------------------------------------------------

/// All events with the given `event` tag.
pub fn events_named<'a>(events: &'a [Value], name: &str) -> Vec<&'a Value> {
    events
        .iter()
        .filter(|event| event.get("event").and_then(Value::as_str) == Some(name))
        .collect()
}

/// Every event tag in emission order, or `<none>`.
///
/// The first question a missing event raises is how far the session actually
/// got, and the filtered match list cannot answer it — a run that never
/// connected and a run that negotiated and then failed both print `[]`. A
/// hosted Windows runner produced exactly that in 2.3s (`expected exactly one
/// selected_candidate_pair event, got 0: []`) with nothing else to go on.
pub fn event_tags(events: &[Value]) -> String {
    if events.is_empty() {
        return "<none>".to_string();
    }
    events
        .iter()
        .map(|event| {
            event
                .get("event")
                .and_then(Value::as_str)
                .unwrap_or("<untagged>")
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Exactly one event with the tag, or panic.
pub fn single_event<'a>(events: &'a [Value], name: &str, who: &str) -> &'a Value {
    let matches = events_named(events, name);
    assert_eq!(
        matches.len(),
        1,
        "{who}: expected exactly one `{name}` event, got {}: {matches:?}\n{who} emitted {} event(s): {}",
        matches.len(),
        events.len(),
        event_tags(events),
    );
    matches[0]
}

/// The required string field of an event, or panic.
pub fn str_field<'a>(event: &'a Value, field: &str) -> &'a str {
    event
        .get(field)
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("event missing string field `{field}`: {event}"))
}

/// The local ICE candidates this client advertised, as `type address:port`
/// strings in emission order.
///
/// The advertised set is the only record of *why* ICE had nothing to pair: a
/// session that gathers no candidate otherwise reports just "no candidate
/// pairs", which is exactly how issue #276 presented. Rendered as strings so a
/// failing assertion prints the whole set (issues #275, #276).
pub fn advertised_candidates(events: &[Value]) -> Vec<String> {
    events_named(events, "local_candidate")
        .into_iter()
        .map(|event| {
            format!(
                "{} {}:{}",
                str_field(event, "candidate_type"),
                str_field(event, "address"),
                event
                    .get("port")
                    .and_then(Value::as_u64)
                    .unwrap_or_else(|| panic!("local_candidate has no `port`: {event}")),
            )
        })
        .collect()
}

/// The address of each advertised local ICE candidate, parsed.
///
/// A candidate whose address is not an IP fails loudly: it would otherwise let
/// a family assertion pass over something it never checked.
pub fn advertised_candidate_addresses(events: &[Value], who: &str) -> Vec<std::net::IpAddr> {
    events_named(events, "local_candidate")
        .into_iter()
        .map(|event| {
            let raw = str_field(event, "address");
            raw.parse().unwrap_or_else(|error| {
                panic!("{who}: advertised candidate address `{raw}` is not an IP ({error})")
            })
        })
        .collect()
}

/// This client's own player id (from its `room_joined` event).
pub fn player_id_of(events: &[Value], who: &str) -> String {
    str_field(single_event(events, "room_joined", who), "player_id").to_string()
}

/// The pre-teardown "scenario window" of a fully drained log: every event
/// before the client's first `player_left`.
///
/// Clients exit as soon as their own success criteria are met, so teardown is
/// staggered; once the first sibling departs, the server may legitimately
/// emit post-scenario traffic — most notably the session-007 host-failover
/// replan, which re-issues `SessionPlan`s with a freshly elected host when a
/// host-topology session's host exits first. Scenario assertions therefore
/// pin the window BEFORE any departure.
///
/// Why the asserted events land inside the window:
///
/// - **Server-enqueued WS events** (plans, `NewPeer`, signals, status
///   fan-outs, GameData): the server→client WebSocket is FIFO, and each such
///   event is enqueued before any sibling can have met its exit criteria
///   (which include receiving that same traffic), hence strictly before any
///   `PlayerLeft` is enqueued. For these the boundary is a true ordering
///   guarantee.
///
/// Data-channel events are deliberately NOT covered by this window. SCTP and
/// the server WebSocket have no cross-transport ordering relationship: a
/// reliable channel message may be received after the server has delivered a
/// sibling's `PlayerLeft`, even when every client met its exchange criteria
/// and exited successfully. Assertions over data-channel traffic must use the
/// complete drained client log.
pub fn scenario_window(events: &[Value]) -> &[Value] {
    let end = events
        .iter()
        .position(|event| event.get("event").and_then(Value::as_str) == Some("player_left"))
        .unwrap_or(events.len());
    &events[..end]
}
