use std::path::{Path, PathBuf};
use std::time::Duration;

use super::*;
use crate::agent::config::{McpConfig, McpServerConfig};

const FAKE_SERVER: &str = include_str!("../../../tests/fixtures/fake_mcp_server.py");

struct Fake {
    dir: tempfile::TempDir,
    script: PathBuf,
    log: PathBuf,
}

impl Fake {
    fn new(mode: &str) -> (Self, McpServerConfig) {
        let dir = tempfile::tempdir().expect("a tempdir");
        let script = dir.path().join("fake_mcp_server.py");
        std::fs::write(&script, FAKE_SERVER).expect("write the fake server");
        let log = dir.path().join("fake.log");
        let config = McpServerConfig {
            command: Some("python3".to_string()),
            args: vec![
                script.to_string_lossy().into_owned(),
                mode.to_string(),
                log.to_string_lossy().into_owned(),
            ],
            ..McpServerConfig::default()
        };
        (Self { dir, script, log }, config)
    }

    fn root(&self) -> &Path {
        self.dir.path()
    }

    fn lines(&self) -> Vec<String> {
        std::fs::read_to_string(&self.log).unwrap_or_default().lines().map(str::to_string).collect()
    }

    async fn wait_for(&self, prefix: &str, count: usize, within: Duration) -> Vec<String> {
        let deadline = std::time::Instant::now() + within;
        loop {
            let hits: Vec<String> =
                self.lines().into_iter().filter(|l| l.starts_with(prefix)).collect();
            if hits.len() >= count || std::time::Instant::now() > deadline {
                return hits;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

fn section(name: &str, server: McpServerConfig) -> McpConfig {
    let mut mcp = McpConfig::default();
    mcp.servers.insert(name.to_string(), server);
    mcp
}

fn fast_limits() -> crate::agent::mcp::Limits {
    crate::agent::mcp::Limits { connect: Duration::from_secs(1), tool: Duration::from_secs(1) }
}

fn patient_limits() -> crate::agent::mcp::Limits {
    crate::agent::mcp::Limits { connect: Duration::from_secs(30), tool: Duration::from_secs(1) }
}

fn host_env(name: &str) -> Option<String> {
    match name {
        "PATH" | "HOME" => std::env::var(name).ok(),
        _ => None,
    }
}

struct Loaded {
    registry: McpRegistry,
    warnings: Vec<String>,
    failures: Vec<String>,
}

async fn connect_all<F>(mcp: &McpConfig, root: &Path, get_env: F, limits: Limits) -> Loaded
where
    F: Fn(&str) -> Option<String>,
{
    let planned = plan_all(mcp, root, get_env, limits);
    let registry = McpRegistry::default();
    registry.install(planned.servers);
    let names = registry.server_names();
    let outcomes =
        futures::future::join_all(names.iter().map(|name| registry.ensure_connected(name))).await;
    let mut loaded = Loaded { registry, warnings: planned.warnings, failures: Vec::new() };
    for outcome in outcomes {
        match outcome {
            Ok(notes) => loaded.warnings.extend(notes),
            Err(reason) => loaded.failures.push(reason),
        }
    }
    loaded
}

impl Loaded {
    fn connected(&self) -> Vec<String> {
        self.registry
            .snapshot()
            .into_iter()
            .filter(|s| matches!(s.state, ServerState::Connected(_)))
            .map(|s| s.name)
            .collect()
    }

    fn only(&self) -> server::McpHandle {
        let mut connected = self
            .registry
            .snapshot()
            .into_iter()
            .filter_map(|s| match s.state {
                ServerState::Connected(handle) => Some(handle),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(connected.len(), 1, "failures: {:?}", self.failures);
        connected.remove(0)
    }

    fn only_tools(&self) -> Vec<String> {
        self.registry.tool_names(&self.connected()[0])
    }

    async fn shutdown(&self) {
        for server in self.registry.snapshot() {
            if let ServerState::Connected(handle) = server.state {
                handle.shutdown().await;
            }
        }
    }
}

#[test]
fn client_info_declares_nothing_names_remex_and_pins_2025_11_25_so_no_input_required_arrives() {
    let info = RemexClientHandler::client_info();
    let json = serde_json::to_value(&info).expect("client info serializes");

    let capabilities = json.get("capabilities").expect("capabilities is present");
    for declined in ["roots", "sampling", "elicitation"] {
        assert!(
            capabilities.get(declined).is_none(),
            "Remex must not declare '{declined}': {capabilities}"
        );
    }

    assert_eq!(json["clientInfo"]["name"], "remex", "{json}");
    assert_eq!(json["protocolVersion"], "2025-11-25", "{json}");
}

#[tokio::test]
async fn a_connected_server_hands_back_the_tools_it_advertises() {
    let (fake, server) = Fake::new("ok");
    let loaded = connect_all(&section("fake", server), fake.root(), host_env, fast_limits()).await;

    assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
    assert_eq!(loaded.connected().len(), 1);
    let connected = loaded.registry.snapshot().remove(0);
    assert_eq!(connected.name, "fake");
    let names: Vec<&str> = connected.tools.iter().map(|t| t.name.as_ref()).collect();
    assert_eq!(names, ["echo", "ping"]);
    assert_eq!(connected.tools[0].description.as_deref(), Some("echoes its argument"));
    assert!(connected.tools[0].input_schema.contains_key("properties"));

    let result = loaded.only().call_tool("echo", None).await.expect("the call succeeds");
    assert_eq!(result.content[0].as_text().expect("a text block").text, "ok");

    loaded.shutdown().await;
}

#[tokio::test]
async fn a_server_that_never_speaks_mcp_fails_on_the_connect_deadline_instead_of_hanging_forever() {
    let (fake, server) = Fake::new("mute");
    let started = std::time::Instant::now();
    let loaded = connect_all(&section("mute", server), fake.root(), host_env, fast_limits()).await;
    let elapsed = started.elapsed();

    assert!(loaded.connected().is_empty(), "it must not count as connected");
    assert_eq!(loaded.failures.len(), 1, "{:?}", loaded.failures);
    let failure = &loaded.failures[0];
    assert!(
        failure.contains("'mute' failed to start"),
        "the failure must name the server: {failure}"
    );
    assert!(failure.contains("within 1s"), "{failure}");
    assert!(elapsed < Duration::from_secs(30), "it gave up after {elapsed:?}");

    let lines = fake.lines();
    assert!(!lines.iter().any(|l| l == "handshake"), "the child must be reaped: {lines:?}");
    assert!(lines.iter().all(|l| l == "start"), "{lines:?}");
    assert!(lines.len() <= 1, "a slow failure must not be retried: {lines:?}");
}

#[tokio::test]
async fn a_fast_failing_connect_spawns_the_process_exactly_three_times() {
    let (fake, server) = Fake::new("count");
    let loaded =
        connect_all(&section("broken", server), fake.root(), host_env, patient_limits()).await;

    assert!(loaded.connected().is_empty());
    assert_eq!(loaded.failures.len(), 1, "{:?}", loaded.failures);
    assert!(loaded.failures[0].contains("'broken'"), "{}", loaded.failures[0]);
    assert!(loaded.failures[0].contains("3 attempts"), "{}", loaded.failures[0]);

    fake.wait_for("start", 3, Duration::from_secs(10)).await;
    let starts = fake.lines().iter().filter(|l| l.as_str() == "start").count();
    assert_eq!(starts, 3, "spawned {starts} times: {:?}", fake.lines());
}

fn shell_server(script: &str) -> McpServerConfig {
    McpServerConfig {
        command: Some("sh".to_string()),
        args: vec!["-c".to_string(), script.to_string()],
        ..McpServerConfig::default()
    }
}

async fn only_failure(name: &str, server: McpServerConfig, limits: Limits) -> String {
    let root = tempfile::tempdir().expect("a tempdir");
    let loaded = connect_all(&section(name, server), root.path(), host_env, limits).await;
    assert!(loaded.connected().is_empty());
    assert_eq!(loaded.failures.len(), 1, "{:?}", loaded.failures);
    loaded.failures[0].clone()
}

#[tokio::test]
async fn what_a_failing_server_printed_on_stderr_goes_redacted_into_its_reason() {
    let bearer = "aB3dE5fG7hJ9kL1mN3pQ5rS7tU9vW1xY3zA5bC7d";
    let cases = [
        (
            "printf 'Error: Cannot find module zod\\n  at require\\n' >&2; exit 3".to_string(),
            patient_limits(),
            vec![
                "did not complete the MCP handshake",
                "Error: Cannot find module zod   at require",
            ],
            vec![],
        ),
        (
            format!("echo 'Authorization: Bearer {bearer}' >&2; exit 1"),
            patient_limits(),
            vec!["[REDACTED:bearer-token]"],
            vec![bearer],
        ),
        ("exit 1".to_string(), patient_limits(), vec!["3 attempts"], vec!["stderr"]),
        (
            "echo 'waiting for database at db:5432' >&2; exec sleep 600".to_string(),
            fast_limits(),
            vec!["within 1s", "waiting for database at db:5432"],
            vec![],
        ),
    ];
    let failures = futures::future::join_all(
        cases.iter().map(|(script, limits, ..)| only_failure("srv", shell_server(script), *limits)),
    )
    .await;
    for ((script, _, present, absent), failure) in cases.iter().zip(failures) {
        let flat = failure.replace('\n', " ");
        for needle in present {
            assert!(flat.contains(needle), "{script}: {failure}");
        }
        for needle in absent {
            assert!(!flat.contains(needle), "{script}: {failure}");
        }
    }
}

fn pids_in(file: &Path) -> Vec<u32> {
    std::fs::read_to_string(file)
        .unwrap_or_default()
        .split_whitespace()
        .filter_map(|pid| pid.parse().ok())
        .collect()
}

fn alive(pid: u32) -> bool {
    i32::try_from(pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
        .is_some_and(|pid| rustix::process::test_kill_process(pid).is_ok())
}

async fn alive_after_a_moment(pids: &[u32]) -> Vec<u32> {
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    loop {
        let left: Vec<u32> = pids.iter().copied().filter(|&pid| alive(pid)).collect();
        if left.is_empty() || std::time::Instant::now() > deadline {
            return left;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn hanging_server(pids: &Path) -> McpServerConfig {
    shell_server(&format!(
        "sleep 600 & echo $! >> {pids}; echo $$ >> {pids}; echo 'waiting for db' >&2; exec sleep 600",
        pids = pids.display()
    ))
}

#[tokio::test]
async fn a_server_that_misses_the_connect_deadline_is_stopped_with_its_whole_process_group() {
    let dir = tempfile::tempdir().expect("a tempdir");
    let pids = dir.path().join("pids");
    let failure = only_failure("hangs", hanging_server(&pids), fast_limits()).await;
    assert!(failure.contains("within 1s"), "{failure}");
    let started = pids_in(&pids);
    assert_eq!(started.len(), 2, "the server and its child: {started:?}");
    assert_eq!(alive_after_a_moment(&started).await, Vec::<u32>::new());
}

#[tokio::test]
async fn a_retried_server_that_still_hangs_leaves_no_earlier_attempt_running() {
    let dir = tempfile::tempdir().expect("a tempdir");
    let pids = dir.path().join("pids");
    let loaded =
        connect_all(&section("hangs", hanging_server(&pids)), dir.path(), host_env, fast_limits())
            .await;
    assert_eq!(loaded.failures.len(), 1, "{:?}", loaded.failures);
    let first = pids_in(&pids);
    loaded.registry.ensure_connected("hangs").await.expect_err("it still hangs");
    let both = pids_in(&pids);
    assert_eq!(both.len(), 2 * first.len(), "the retry spawned again: {both:?}");
    assert_eq!(alive_after_a_moment(&both).await, Vec::<u32>::new());
}

#[tokio::test]
async fn the_connect_deadline_covers_the_tool_listing_too() {
    let (fake, server) = Fake::new("mutelist");
    let loaded =
        connect_all(&section("halflive", server), fake.root(), host_env, fast_limits()).await;

    assert!(loaded.connected().is_empty());
    assert_eq!(loaded.failures.len(), 1, "{:?}", loaded.failures);
    assert!(loaded.failures[0].contains("'halflive'"), "{}", loaded.failures[0]);

    let lines = fake.lines();
    assert!(
        lines.contains(&"handshake".to_string()),
        "the handshake must have succeeded: {lines:?}"
    );
    assert!(
        lines.contains(&"swallowed tools/list".to_string()),
        "the listing must have been reached: {lines:?}"
    );
}

#[tokio::test]
async fn one_failed_server_leaves_the_others_connected() {
    let (good, good_config) = Fake::new("ok");
    let (bad, bad_config) = Fake::new("count");
    let mut mcp = section("good", good_config);
    mcp.servers.insert("bad".to_string(), bad_config);

    let loaded = connect_all(&mcp, good.root(), host_env, fast_limits()).await;

    assert_eq!(loaded.connected(), vec!["good".to_string()], "{:?}", loaded.failures);
    assert_eq!(loaded.failures.len(), 1, "{:?}", loaded.failures);
    assert!(loaded.failures[0].contains("'bad'"), "{}", loaded.failures[0]);
    assert!(
        !bad.wait_for("start", 1, Duration::from_secs(10)).await.is_empty(),
        "the broken server did run"
    );

    loaded.shutdown().await;
}

#[tokio::test]
async fn shutdown_closes_the_connection_and_is_idempotent() {
    let (fake, server) = Fake::new("ok");
    let loaded = connect_all(&section("fake", server), fake.root(), host_env, fast_limits()).await;
    assert_eq!(loaded.connected().len(), 1, "{:?}", loaded.warnings);
    let handle = loaded.only();

    handle.shutdown().await;
    let seen = fake.wait_for("eof", 1, Duration::from_secs(5)).await;
    assert_eq!(seen.len(), 1, "{:?}", fake.lines());

    handle.shutdown().await;
    let starts = fake.lines().iter().filter(|l| l.as_str() == "start").count();
    assert_eq!(starts, 1, "{:?}", fake.lines());

    let err =
        handle.call_tool("echo", None).await.expect_err("a shut down server cannot be called");
    assert!(matches!(err, McpCallError::Disconnected { .. }), "{err}");
}

#[tokio::test]
async fn the_client_handler_refuses_roots_sampling_and_elicitation() {
    let (fake, server) = Fake::new("probe");
    let loaded = connect_all(&section("nosy", server), fake.root(), host_env, fast_limits()).await;
    assert_eq!(loaded.connected().len(), 1, "{:?}", loaded.warnings);

    let replies = fake.wait_for("reply ", 3, Duration::from_secs(10)).await;
    assert_eq!(replies.len(), 3, "{:?}", fake.lines());
    for reply in &replies {
        assert!(reply.contains(" error "), "it must be refused, not answered: {reply}");
    }
    let joined = replies.join("\n");
    assert!(joined.contains("reply 9001 "), "roots/list was not answered: {joined}");
    assert!(joined.contains("does not expose filesystem roots"), "{joined}");
    assert!(joined.contains("reply 9002 "), "sampling/createMessage was not answered: {joined}");
    assert!(joined.contains("does not run model completions"), "{joined}");
    assert!(joined.contains("reply 9003 "), "elicitation/create was not answered: {joined}");
    assert!(joined.contains("does not relay"), "{joined}");

    loaded.shutdown().await;
}

#[tokio::test]
async fn an_input_required_result_is_refused_by_name() {
    let (fake, server) = Fake::new("inputrequired");
    let loaded = connect_all(&section("mrtr", server), fake.root(), host_env, fast_limits()).await;
    assert_eq!(loaded.connected().len(), 1, "{:?}", loaded.warnings);

    let err = loaded
        .only()
        .call_tool("echo", None)
        .await
        .expect_err("input_required is not a usable result");
    assert!(matches!(err, McpCallError::InputRequired { .. }), "{err}");
    let message = err.to_string();
    assert!(message.contains("'mrtr'"), "{message}");
    assert!(message.contains("multi-round"), "the flow must be named: {message}");

    loaded.shutdown().await;
}

#[tokio::test]
async fn a_state_only_input_required_is_sent_once_so_no_approval_becomes_an_automatic_mrtr_loop() {
    let (fake, server) = Fake::new("staterequired");
    let loaded = connect_all(&section("mrtr", server), fake.root(), host_env, fast_limits()).await;
    assert_eq!(loaded.connected().len(), 1, "{:?}", loaded.warnings);

    let err = loaded.only().call_tool("echo", None).await.expect_err("it is refused");
    assert!(matches!(err, McpCallError::InputRequired { .. }), "{err}");

    let calls: Vec<String> =
        fake.lines().into_iter().filter(|l| l.starts_with("tools/call")).collect();
    assert_eq!(calls.len(), 1, "MRTR rounds were driven: {calls:?}");

    loaded.shutdown().await;
}

#[tokio::test]
async fn a_result_remex_cannot_read_becomes_a_named_protocol_error() {
    let (fake, server) = Fake::new("garbagecall");
    let loaded =
        connect_all(&section("garbage", server), fake.root(), host_env, fast_limits()).await;
    assert_eq!(loaded.connected().len(), 1, "{:?}", loaded.warnings);

    let err = loaded.only().call_tool("echo", None).await.expect_err("it cannot succeed");
    assert!(matches!(err, McpCallError::Protocol { .. }), "{err}");
    assert!(err.to_string().contains("'garbage'"), "{err}");

    loaded.shutdown().await;
}

#[tokio::test]
async fn an_uncorrelated_response_times_out_since_rmcp_send_request_would_otherwise_hang_forever() {
    let (fake, server) = Fake::new("uncorrelated");
    let loaded = connect_all(&section("lost", server), fake.root(), host_env, fast_limits()).await;
    assert_eq!(loaded.connected().len(), 1, "{:?}", loaded.warnings);

    let started = std::time::Instant::now();
    let err = loaded.only().call_tool("echo", None).await.expect_err("it cannot succeed");
    assert!(matches!(err, McpCallError::Timeout { .. }), "{err}");
    let message = err.to_string();
    assert!(message.contains("'lost'"), "{message}");
    assert!(message.contains("may still be running the call"), "{message}");
    assert!(started.elapsed() < Duration::from_secs(10), "{:?}", started.elapsed());

    loaded.shutdown().await;
}

#[tokio::test]
async fn a_call_the_server_never_answers_times_out_and_asks_the_server_to_cancel_it() {
    let (fake, server) = Fake::new("mutecall");
    let loaded =
        connect_all(&section("silent", server), fake.root(), host_env, fast_limits()).await;
    assert_eq!(loaded.connected().len(), 1, "{:?}", loaded.warnings);

    let err = loaded.only().call_tool("echo", None).await.expect_err("it cannot succeed");
    assert!(matches!(err, McpCallError::Timeout { .. }), "{err}");
    assert!(err.to_string().contains("asked it to cancel"), "{err}");

    let swallowed = fake.wait_for("swallowed tools/call", 1, Duration::from_secs(5)).await;
    let cancelled = fake.wait_for("cancelled", 1, Duration::from_secs(5)).await;
    let id = |line: &String| line.rsplit(' ').next().map(str::to_string);
    assert_eq!(cancelled.len(), 1, "{:?}", fake.lines());
    assert_eq!(cancelled.first().and_then(id), swallowed.first().and_then(id));

    loaded.shutdown().await;
}

#[tokio::test]
async fn a_call_after_the_server_died_reconnects_and_keeps_the_tool_list() {
    let (fake, server) = Fake::new("flaky");
    let loaded = connect_all(&section("flaky", server), fake.root(), host_env, fast_limits()).await;
    assert_eq!(loaded.connected().len(), 1, "{:?}", loaded.warnings);
    let before: Vec<String> = loaded.only_tools();

    fake.wait_for("exit after list", 1, Duration::from_secs(5)).await;
    tokio::time::timeout(Duration::from_secs(10), loaded.only().wait_until_found_dead())
        .await
        .expect("the client notices the dead server");

    let result = loaded
        .only()
        .call_tool("echo", None)
        .await
        .expect("the call succeeds on the rebuilt connection");
    assert_eq!(result.content[0].as_text().expect("a text block").text, "ok");

    let starts = fake.lines().iter().filter(|l| l.as_str() == "start").count();
    assert_eq!(starts, 2, "exactly one reconnect: {:?}", fake.lines());

    let after: Vec<String> = loaded.only_tools();
    assert_eq!(before, after, "a reconnect must not re-list");

    loaded.shutdown().await;
}

fn first_run_then(fake: &Fake, first: &str, later: &str) -> McpServerConfig {
    let marker = fake.root().join("first-run-done");
    let quote = |path: &Path| format!("'{}'", path.to_string_lossy());
    let (script, log, marker) = (quote(&fake.script), quote(&fake.log), quote(&marker));
    shell_server(&format!(
        "if [ -e {marker} ]; then exec python3 {script} {later} {log}; fi; touch {marker}; {}",
        first.replace("{script}", &script).replace("{log}", &log)
    ))
}

#[tokio::test]
async fn a_reconnect_to_a_replacement_that_never_initializes_gives_up_on_the_connect_deadline() {
    let (fake, _) = Fake::new("unused");
    let server = first_run_then(&fake, "exec python3 {script} flaky {log}", "mute");
    let loaded = connect_all(&section("stuck", server), fake.root(), host_env, fast_limits()).await;
    assert_eq!(loaded.connected().len(), 1, "{:?}", loaded.failures);
    let handle = loaded.only();
    fake.wait_for("exit after list", 1, Duration::from_secs(5)).await;
    tokio::time::timeout(Duration::from_secs(10), handle.wait_until_found_dead())
        .await
        .expect("the client notices the dead server");

    let bounded = Duration::from_secs(20);
    let (first, second) = tokio::time::timeout(
        bounded,
        futures::future::join(handle.call_tool("echo", None), handle.call_tool("ping", None)),
    )
    .await
    .expect("a replacement that never answers initialize must not hang the calls");

    for err in [first, second].map(|r| r.expect_err("the replacement never initializes")) {
        let message = err.to_string();
        assert!(message.contains("'stuck'"), "the error names the server: {message}");
        assert!(message.contains("within 1s"), "the error names the deadline: {message}");
    }

    loaded.shutdown().await;
}

#[tokio::test]
async fn a_call_cut_off_by_the_server_dying_mid_call_is_not_replayed_but_the_next_call_works() {
    let (fake, _) = Fake::new("unused");
    let server = first_run_then(
        &fake,
        "python3 {script} mutecall {log} <&0 & until grep -q 'swallowed tools/call' {log}; do \
         sleep 0.05; done; kill $!",
        "ok",
    );
    let limits = crate::agent::mcp::Limits { tool: Duration::from_secs(30), ..fast_limits() };
    let loaded = connect_all(&section("dying", server), fake.root(), host_env, limits).await;
    assert_eq!(loaded.connected().len(), 1, "{:?}", loaded.failures);
    let handle = loaded.only();

    let err = handle.call_tool("echo", None).await.expect_err("the server died mid-call");
    let message = err.to_string();
    assert!(message.contains("'dying'"), "the error names the server: {message}");
    assert!(message.contains("may have run"), "the error warns of a side effect: {message}");
    assert!(message.contains("not retried"), "the error says it was not replayed: {message}");
    let calls = fake.lines().iter().filter(|l| l.starts_with("tools/call")).count();
    assert_eq!(calls, 1, "a cut-off call must reach the server once: {:?}", fake.lines());

    let result = handle.call_tool("ping", None).await.expect("the next call reaches the restart");
    assert_eq!(result.content[0].as_text().expect("a text block").text, "ok");
    assert_eq!(spawns(&fake), 2, "exactly one restart: {:?}", fake.lines());

    loaded.shutdown().await;
}

#[tokio::test]
async fn an_empty_section_starts_no_process() {
    let (fake, _server) = Fake::new("ok");
    let loaded = connect_all(&McpConfig::default(), fake.root(), host_env, fast_limits()).await;

    assert!(loaded.connected().is_empty());
    assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
    assert!(fake.lines().is_empty(), "{:?}", fake.lines());
    assert!(fake.script.exists(), "the fixture itself was written");
}

async fn start_session(
    mcp: McpConfig,
    root: &Path,
) -> (crate::agent::mcp_startup::McpStartup, crate::agent::tool::ToolSet) {
    let config = crate::agent::config::Config { mcp, ..Default::default() };
    let mut tools = crate::agent::tool::ToolSet::new();
    let startup = crate::agent::start_mcp(&mut tools, &config, root).await;
    (startup, tools)
}

async fn search_with(
    tools: &crate::agent::tool::ToolSet,
    args: serde_json::Value,
    root: &Path,
) -> serde_json::Value {
    let out = tools
        .get("capability_search")
        .expect("capability_search is always registered")
        .execute(args, &crate::agent::tool::ToolContext::new(root))
        .await
        .expect("the search succeeds");
    serde_json::from_str(&out.content).expect("json")
}

fn spawns(fake: &Fake) -> usize {
    fake.lines().iter().filter(|line| line.as_str() == "start").count()
}

#[tokio::test]
async fn a_configured_server_is_registered_at_startup_and_started_by_the_first_tool_that_needs_it()
{
    let (fake, server) = Fake::new("ok");
    let (startup, tools) = start_session(section("fake", server), fake.root()).await;
    let registry = startup.registry();
    let state = || registry.snapshot().remove(0).state;

    assert_eq!(spawns(&fake), 0, "startup must not reach a process: {:?}", fake.lines());
    assert!(matches!(state(), ServerState::NotConnected(_)));
    assert!(registry.tool_names("fake").is_empty());

    let found = search_with(&tools, serde_json::json!({}), fake.root()).await;

    assert_eq!(found["matches"][0]["name"], "echo", "{found}");
    assert_eq!(spawns(&fake), 1, "{:?}", fake.lines());
    assert!(matches!(state(), ServerState::Connected(_)));
    assert_eq!(registry.tool_names("fake"), vec!["echo", "ping"]);
    startup.shutdown().await;
}

#[tokio::test]
async fn two_tool_calls_racing_for_the_same_server_start_it_once() {
    let (fake, server) = Fake::new("ok");
    let (startup, tools) = start_session(section("fake", server), fake.root()).await;
    let ctx = crate::agent::tool::ToolContext::new(fake.root());

    let (listed, called) = tokio::join!(
        tools
            .get("capability_search")
            .expect("capability_search is always registered")
            .execute(serde_json::json!({}), &ctx),
        tools
            .get("mcp_call")
            .expect("a configured server registers mcp_call")
            .execute(serde_json::json!({"server": "fake", "tool": "ping"}), &ctx),
    );

    listed.expect("the search succeeds");
    assert_eq!(called.expect("the call succeeds").content, "ok");
    assert_eq!(spawns(&fake), 1, "a race must not start two processes: {:?}", fake.lines());
    startup.shutdown().await;
}

#[tokio::test]
async fn the_server_filter_leaves_the_servers_it_does_not_name_unstarted() {
    let (wanted, wanted_config) = Fake::new("ok");
    let (other, other_config) = Fake::new("ok");
    let mut mcp = section("wanted", wanted_config);
    mcp.servers.insert("other".to_string(), other_config);
    let (startup, tools) = start_session(mcp, wanted.root()).await;

    search_with(&tools, serde_json::json!({"server": "wanted"}), wanted.root()).await;

    assert_eq!(spawns(&wanted), 1, "{:?}", wanted.lines());
    assert_eq!(spawns(&other), 0, "a filtered search must not start the rest: {:?}", other.lines());
    startup.shutdown().await;
}

#[tokio::test]
async fn capability_search_reports_a_server_it_could_not_connect_instead_of_hiding_it() {
    let (fake, server) = Fake::new("count");
    let (startup, tools) = start_session(section("broken", server), fake.root()).await;

    let found = search_with(&tools, serde_json::json!({}), fake.root()).await;

    let problems = found["problems"].to_string();
    assert!(problems.contains("'broken' failed to start"), "{found}");
    assert!(problems.contains("did not complete the MCP handshake"), "{found}");
    assert!(problems.contains("its tools are not listed"), "{found}");
    startup.shutdown().await;
}

#[tokio::test]
async fn each_call_naming_a_failed_server_makes_one_new_start_attempt_and_says_so() {
    let (fake, server) = Fake::new("count");
    let (startup, _tools) = start_session(section("broken", server), fake.root()).await;
    let registry = startup.registry();

    let first = registry.ensure_connected("broken").await.expect_err("the server cannot start");
    assert_eq!(spawns(&fake), 3, "{:?}", fake.lines());
    let second = registry.ensure_connected("broken").await.expect_err("it still cannot start");

    assert_eq!(spawns(&fake), 6, "the second call starts it again: {:?}", fake.lines());
    for failure in [&first, &second] {
        assert!(failure.contains("MCP server 'broken' failed to start: "), "{failure}");
        assert!(failure.contains("tries to start it again"), "{failure}");
    }
    startup.shutdown().await;
}

#[tokio::test]
async fn a_connect_that_failed_once_succeeds_on_the_next_call_that_names_the_server() {
    let (fake, server) = Fake::new("ok");
    std::fs::remove_file(&fake.script).expect("hide the server script");
    let (startup, tools) = start_session(section("late", server), fake.root()).await;
    let registry = startup.registry();

    let failure = registry.ensure_connected("late").await.expect_err("the script is missing");
    assert!(failure.contains("tries to start it again"), "{failure}");
    std::fs::write(&fake.script, FAKE_SERVER).expect("restore the server script");

    let called = tools
        .get("mcp_call")
        .expect("a configured server registers mcp_call")
        .execute(
            serde_json::json!({"server": "late", "tool": "ping"}),
            &crate::agent::tool::ToolContext::new(fake.root()),
        )
        .await;
    assert_eq!(called.expect("the retried start connects").content, "ok");
    startup.shutdown().await;
}

#[tokio::test]
async fn a_search_naming_no_server_reports_a_failed_one_without_starting_it_again() {
    let (fake, server) = Fake::new("count");
    let (startup, tools) = start_session(section("broken", server), fake.root()).await;
    startup.registry().ensure_connected("broken").await.expect_err("the server cannot start");

    let found = search_with(&tools, serde_json::json!({}), fake.root()).await;

    assert_eq!(spawns(&fake), 3, "an unfiltered search must not restart it: {:?}", fake.lines());
    assert!(found["problems"].to_string().contains("tries to start it again"), "{found}");
    search_with(&tools, serde_json::json!({"server": "broken"}), fake.root()).await;
    assert_eq!(spawns(&fake), 6, "a search naming it restarts it: {:?}", fake.lines());
    startup.shutdown().await;
}

#[tokio::test]
async fn the_tools_allowlist_narrows_what_mcp_call_can_reach_and_names_a_typo() {
    let (fake, mut server) = Fake::new("ok");
    server.tools = vec!["echo".to_string(), "nope".to_string()];
    let config =
        crate::agent::config::Config { mcp: section("fake", server), ..Default::default() };
    let mut tools = crate::agent::tool::ToolSet::new();
    let startup = crate::agent::start_mcp(&mut tools, &config, fake.root()).await;
    let found = search_with(&tools, serde_json::json!({}), fake.root()).await;

    assert_eq!(startup.registry().tool_names("fake"), vec!["echo".to_string()]);
    let problems = found["problems"].to_string();
    assert!(problems.contains("'nope'"), "the typo must be named: {found}");
    startup.shutdown().await;
}

#[tokio::test]
async fn a_named_but_unset_environment_variable_is_reported_not_fatal() {
    let (fake, mut server) = Fake::new("ok");
    server.env = vec!["REMEX_TEST_ABSENT_TOKEN".to_string()];
    let loaded = connect_all(&section("fake", server), fake.root(), host_env, fast_limits()).await;

    assert_eq!(loaded.connected().len(), 1, "it still connects: {:?}", loaded.warnings);
    assert_eq!(loaded.warnings.len(), 1, "{:?}", loaded.warnings);
    assert!(loaded.warnings[0].contains("REMEX_TEST_ABSENT_TOKEN"), "{}", loaded.warnings[0]);

    loaded.shutdown().await;
}

#[tokio::test]
async fn the_child_gets_the_basic_environment_and_no_unnamed_variable_though_shims_add_their_own() {
    let (fake, mut server) = Fake::new("envdump");
    server.env = vec!["REMEX_TEST_NAMED".to_string()];
    let loaded = connect_all(
        &section("fake", server),
        fake.root(),
        |name| match name {
            "PATH" | "HOME" => std::env::var(name).ok(),
            "LANG" | "LC_ALL" | "LOGNAME" | "SHELL" | "TERM" | "TMPDIR" | "USER" => {
                Some(format!("{name}-value"))
            }
            "REMEX_TEST_NAMED" => Some("named-value".to_string()),
            "REMEX_TEST_NOT_NAMED" => Some("must-not-leak".to_string()),
            _ => None,
        },
        fast_limits(),
    )
    .await;
    assert_eq!(loaded.connected().len(), 1, "{:?}", loaded.warnings);

    let env: Vec<String> = fake
        .lines()
        .into_iter()
        .filter_map(|l| l.strip_prefix("env ").map(str::to_string))
        .collect();
    for forwarded in [
        "PATH",
        "HOME",
        "LANG",
        "LC_ALL",
        "LOGNAME",
        "SHELL",
        "TERM",
        "TMPDIR",
        "USER",
        "REMEX_TEST_NAMED",
    ] {
        assert!(env.contains(&forwarded.to_string()), "{forwarded} missing: {env:?}");
    }
    assert!(!env.contains(&"TZ".to_string()), "an unset variable was passed: {env:?}");
    assert!(
        !env.contains(&"REMEX_TEST_NOT_NAMED".to_string()),
        "an unnamed variable leaked: {env:?}"
    );
    assert!(
        !env.iter().any(|name| name.starts_with("CARGO")),
        "Remex's own environment leaked into the child: {env:?}"
    );
    assert!(
        !env.iter().any(|name| name.starts_with("REMEX_TEST_") && name != "REMEX_TEST_NAMED"),
        "an unnamed variable leaked: {env:?}"
    );

    loaded.shutdown().await;
}

#[tokio::test]
async fn mcp_call_reaches_the_real_server_and_never_forwards_the_image_base64() {
    let (fake, server) = Fake::new("bigtext");
    let config =
        crate::agent::config::Config { mcp: section("fake", server), ..Default::default() };
    let mut tools = crate::agent::tool::ToolSet::new();
    let startup = crate::agent::start_mcp(&mut tools, &config, fake.root()).await;

    let tool = tools.get("mcp_call").expect("a configured server registers mcp_call");
    let out = tool
        .execute(
            serde_json::json!({"server": "fake", "tool": "echo", "arguments": {"text": "hi"}}),
            &crate::agent::tool::ToolContext::new(fake.root()),
        )
        .await
        .expect("the call succeeds");

    assert!(out.content.starts_with(&"x".repeat(32)), "{}", out.content);
    assert!(!out.content.contains("AAAA"), "{}", out.content);
    assert!(
        fake.lines().iter().any(|l| l == "tools/call #1 echo"),
        "the call must reach the server under its remote name: {:?}",
        fake.lines()
    );

    startup.shutdown().await;
}

#[tokio::test]
async fn the_tool_set_bytes_are_the_same_with_one_and_three_servers() {
    let mut fakes = Vec::new();
    let mut bytes = Vec::new();
    let mut startups = Vec::new();
    for count in [1, 3] {
        let mut mcp = McpConfig::default();
        for i in 0..count {
            let (fake, server) = Fake::new("ok");
            mcp.servers.insert(format!("fake-{i}"), server);
            fakes.push(fake);
        }
        let root = fakes.last().expect("a fake server").root().to_path_buf();
        let config = crate::agent::config::Config { mcp, ..Default::default() };
        let mut tools = crate::agent::tools::builtin_tools();
        let startup = crate::agent::start_mcp(&mut tools, &config, &root).await;
        bytes.push(
            serde_json::to_string(
                &tools
                    .definitions()
                    .iter()
                    .map(|d| {
                        serde_json::json!({"name": d.name, "description": d.description,
                                   "parameters": d.parameters})
                    })
                    .collect::<Vec<_>>(),
            )
            .expect("definitions serialize"),
        );
        startups.push(startup);
    }
    assert_eq!(bytes[0], bytes[1], "three servers must not change the prefix");
    for startup in &startups {
        startup.shutdown().await;
    }
}

#[tokio::test]
async fn a_call_abandoned_before_its_answer_asks_the_server_to_cancel_it() {
    let (fake, server) = Fake::new("mutecall");
    let limits = Limits { connect: Duration::from_secs(30), tool: Duration::from_secs(60) };
    let loaded = connect_all(&section("fake", server), fake.root(), host_env, limits).await;
    let handle = loaded.only();

    let abandoned =
        tokio::time::timeout(Duration::from_millis(300), handle.call_tool("echo", None)).await;
    assert!(abandoned.is_err(), "the fake never answers, so the caller gives up first");

    let swallowed = fake.wait_for("swallowed tools/call", 1, Duration::from_secs(5)).await;
    let cancelled = fake.wait_for("cancelled", 1, Duration::from_secs(5)).await;
    let id = |line: &String| line.rsplit(' ').next().map(str::to_string);
    assert_eq!(cancelled.len(), 1, "{:?}", fake.lines());
    assert_eq!(cancelled.first().and_then(id), swallowed.first().and_then(id));

    loaded.shutdown().await;
}
