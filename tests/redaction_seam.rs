mod common;

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use common::{
    call, completed_summary, config_with_tools, latest_tool_results, run_turn, text, FnTool, Run,
    ScriptedBackend,
};
use remex::agent::redact::SecretIndex;
use remex::agent::{
    AgentConfig, AgentEvent, AgentHandle, FileEdit, Message, Sessions, Tool, ToolContext,
    ToolOutput, ToolPayload,
};

const SECRET: &str = "aB3dE5fG7hJ9kL1mN3pQ5rS7";
const SECRET_VAR: &str = "PLANTED_TOKEN";
const SHAPE_SECRET: &str = "ghp_016C7e42F292c6912E7710c838347Ae178B4a";
const LOG_SHAPE_SECRET: &str = "ghp_9Kt3Qm7Vb2Xz5Rp8Ln4Wd6Yc1Hs0Ja7Fe3Gu";

fn env_marker() -> String {
    format!("[REDACTED:env:{SECRET_VAR}]")
}

fn debug_log_set_before_any_logging() -> &'static Path {
    static LOG: OnceLock<PathBuf> = OnceLock::new();
    LOG.get_or_init(|| {
        let name = format!("remex-redaction-seam-{}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("debug.log");
        std::env::set_var(remex::agent::debug_log::LOG_ENV, &path);
        path
    })
}

fn echo_as(name: &'static str, content: impl Into<String>) -> Arc<dyn Tool> {
    FnTool::answering(name, content).shared()
}

fn config_with(tools_list: Vec<Arc<dyn Tool>>, context: ToolContext, root: &Path) -> AgentConfig {
    AgentConfig { context, ..config_with_tools(tools_list, root) }
}

fn context_with_planted_secret(root: &Path, secret: &str) -> ToolContext {
    let ctx = ToolContext::new(root);
    ctx.set_secret_index(SecretIndex::from_labeled_pairs([(format!("env:{SECRET_VAR}"), secret)]));
    ctx
}

fn completed_payload(events: &[AgentEvent], id: &str) -> Option<ToolPayload> {
    events
        .iter()
        .find_map(|e| match e {
            AgentEvent::ToolCallCompleted { id: eid, payload, .. } if eid == id => {
                Some(payload.clone())
            }
            _ => None,
        })
        .expect("the call should complete")
}

fn tool_results(history: &[Arc<Message>]) -> Vec<String> {
    latest_tool_results(history).into_iter().map(|(_, text, _)| text).collect()
}

fn session_files(root: &Path, keep: &dyn Fn(&Path) -> bool) -> String {
    fn walk(dir: &Path, keep: &dyn Fn(&Path) -> bool, out: &mut String) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, keep, out);
            } else if keep(&path) {
                out.push_str(&String::from_utf8_lossy(&std::fs::read(&path).unwrap_or_default()));
                out.push('\n');
            }
        }
    }
    let mut out = String::new();
    walk(root, keep, &mut out);
    out
}

fn every_file(root: &Path) -> String {
    session_files(root, &|_| true)
}

#[tokio::test]
async fn a_planted_secret_is_redacted_in_history_session_files_event_and_debug_log_with_the_trailer(
) {
    let log = debug_log_set_before_any_logging();
    let before = std::fs::read_to_string(log).unwrap_or_default().len();

    let dir = tempfile::tempdir().unwrap();
    let store_root = tempfile::tempdir().unwrap();
    let session_log = Sessions::new(store_root.path(), dir.path()).create("p1").unwrap();

    let (backend, seen) = ScriptedBackend::new(vec![
        call("t1", "shell", serde_json::json!({"command": "printenv PLANTED_TOKEN"})),
        text(&["noted"]),
    ]);
    let mut config = config_with(
        vec![echo_as("shell", format!("{SECRET}\nthat was the token"))],
        context_with_planted_secret(dir.path(), SECRET),
        dir.path(),
    );
    config.log = Some(session_log);
    let (commands, mut events) = AgentHandle::spawn_with(backend, config);

    let events = run_turn(&commands, &mut events, "go").await;

    let histories = seen.lock().unwrap();
    let results = tool_results(&histories[1]);
    assert_eq!(results.len(), 1);
    let content = &results[0];
    assert!(!content.contains(SECRET), "the value reached the model: {content}");
    assert!(content.contains(&env_marker()), "no marker in history: {content}");
    assert!(
        content.contains("[remex redacted 1 span(s) from this output: 1\u{d7}env:PLANTED_TOKEN."),
        "no redaction trailer in history: {content}"
    );
    assert!(
        content.contains("Refer to them by variable name") && content.contains("$PLANTED_TOKEN"),
        "the trailer must name the variable so the model can refer to it: {content}"
    );

    let summary = completed_summary(&events, "t1");
    assert!(!summary.contains(SECRET), "the value reached the front end: {summary}");
    assert!(summary.contains(&env_marker()), "no marker in the event: {summary}");

    let saved = every_file(store_root.path());
    assert!(!saved.contains(SECRET), "the value was persisted verbatim");
    assert!(saved.contains(&env_marker()), "no marker in the session: {saved}");
    assert!(saved.contains("remex redacted 1 span(s)"), "no trailer in the session: {saved}");

    let logged = std::fs::read_to_string(log).unwrap();
    let logged = &logged[before.min(logged.len())..];
    assert!(!logged.contains(SECRET), "the value reached the debug log");
    assert!(logged.contains(&env_marker()), "no marker in the debug log: {logged}");
}

#[tokio::test]
async fn the_shape_tier_skips_file_tools_and_covers_command_output() {
    debug_log_set_before_any_logging();
    let payload = format!("line one\n{SHAPE_SECRET}\nline three");
    let (backend, seen) = ScriptedBackend::new(vec![
        call("t1", "read", serde_json::json!({"path": "creds.txt"})),
        call("t2", "shell", serde_json::json!({"command": "cat creds.txt"})),
        text(&["done"]),
    ]);
    let mut run = Run::start(backend, |root| {
        config_with(
            vec![echo_as("read", payload.clone()), echo_as("shell", payload.clone())],
            ToolContext::new(root),
            root,
        )
    });

    run.turn("go").await;

    let histories = seen.lock().unwrap();
    let from_read = tool_results(&histories[1]).remove(0);
    assert_eq!(from_read, payload, "`read` must be byte-faithful by default");
    assert!(!from_read.contains("remex redacted"), "nothing fired, so no trailer: {from_read}");

    let from_shell = tool_results(&histories[2]).remove(0);
    assert!(!from_shell.contains(SHAPE_SECRET), "the shape survived `shell`: {from_shell}");
    assert!(from_shell.contains("[REDACTED:github-token]"), "{from_shell}");
    assert!(from_shell.contains("remex redacted 1 span(s)"), "no trailer on `shell`: {from_shell}");
}

#[tokio::test]
async fn the_debug_sink_only_ever_sees_post_redaction_bytes() {
    let log = debug_log_set_before_any_logging();
    let (backend, _seen) = ScriptedBackend::new(vec![
        call("dbg-shape-1", "shell", serde_json::json!({"command": "cat vault.txt"})),
        text(&["done"]),
    ]);
    let mut run = Run::start(backend, |root| {
        config_with(
            vec![echo_as("shell", format!("token: {LOG_SHAPE_SECRET}\n"))],
            ToolContext::new(root),
            root,
        )
    });

    run.turn("go").await;

    let logged = std::fs::read_to_string(log).unwrap();
    assert!(!logged.contains(LOG_SHAPE_SECRET), "the debug sink saw the raw shape");
    let line = logged
        .lines()
        .find(|l| l.contains("id=dbg-shape-1") && l.contains("exec end"))
        .unwrap_or_else(|| panic!("the tool result never reached the sink: {logged}"));
    assert!(line.contains("[REDACTED:github-token]"), "not the redacted form: {line}");
}

#[tokio::test]
async fn the_file_tools_keep_byte_fidelity_against_the_shape_tier() {
    debug_log_set_before_any_logging();
    let payload = format!("line one\n{SHAPE_SECRET}\nline three");
    let (backend, seen) = ScriptedBackend::new(vec![
        call("t1", "read", serde_json::json!({"path": "creds.txt"})),
        text(&["done"]),
    ]);
    let mut run = Run::start(backend, |root| {
        config_with(vec![echo_as("read", payload)], ToolContext::new(root), root)
    });

    run.turn("go").await;

    let histories = seen.lock().unwrap();
    let from_read = tool_results(&histories[1]).remove(0);
    assert!(from_read.contains(SHAPE_SECRET), "a shape guess must not rewrite a file: {from_read}");
}

#[tokio::test]
async fn a_file_edit_payload_gets_tier_one_and_no_trailer() {
    debug_log_set_before_any_logging();
    let dir = tempfile::tempdir().unwrap();
    let (backend, seen) = ScriptedBackend::new(vec![
        call("t1", "edit", serde_json::json!({"path": "service.toml"})),
        text(&["done"]),
    ]);
    let edit = ToolPayload::FileEdit(FileEdit {
        path: "service.toml".to_string(),
        old: "token = \"\"".to_string(),
        new: format!("token = \"{SECRET}\"\napi = \"{SHAPE_SECRET}\""),
        is_new: false,
    });
    let tool = FnTool::new("edit", move |_| {
        let content = "Updated service.toml".to_string();
        let payload = Some(edit.clone());
        std::future::ready(Ok(ToolOutput { content, payload, images: Vec::new() }))
    });
    let ctx = context_with_planted_secret(dir.path(), SECRET);
    let config = config_with(vec![tool.shared()], ctx, dir.path());
    let (commands, mut events) = AgentHandle::spawn_with(backend, config);

    let events = run_turn(&commands, &mut events, "go").await;

    let Some(ToolPayload::FileEdit(edit)) = completed_payload(&events, "t1") else {
        panic!("the edit payload should survive the seam");
    };
    assert!(!edit.new.contains(SECRET), "Tier 1 did not reach the diff: {}", edit.new);
    assert!(edit.new.contains(&env_marker()), "{}", edit.new);
    assert!(
        edit.new.contains(SHAPE_SECRET),
        "Tier 2 must NOT touch a diff — the byte-image is the point: {}",
        edit.new
    );

    let histories = seen.lock().unwrap();
    assert_eq!(tool_results(&histories[1]).remove(0), "Updated service.toml");
}

#[tokio::test]
async fn a_real_shell_calls_output_reaches_the_model_with_known_values_and_shapes_redacted() {
    debug_log_set_before_any_logging();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("printed.txt"), format!("{SECRET}\n{SHAPE_SECRET}\n")).unwrap();
    let (backend, seen) = ScriptedBackend::new(vec![
        call("t1", "shell", serde_json::json!({"command": "cat printed.txt"})),
        text(&["done"]),
    ]);
    let context = context_with_planted_secret(dir.path(), SECRET);
    let config = config_with(vec![Arc::new(remex::agent::ShellTool)], context, dir.path());
    let (commands, mut events) = AgentHandle::spawn_with(backend, config);

    run_turn(&commands, &mut events, "run it").await;

    let histories = seen.lock().unwrap();
    let out = tool_results(&histories[1]).remove(0);
    assert!(!out.contains(SECRET), "the planted value leaked: {out}");
    assert!(!out.contains(SHAPE_SECRET), "the shape leaked: {out}");
    assert!(out.contains(&env_marker()), "the value was not redacted by name: {out}");
    assert!(out.contains("remex redacted"), "no trailer: {out}");
    assert!(out.contains("[exit code 0]"), "the command ran: {out}");
}

#[tokio::test]
async fn an_at_path_file_reaches_the_model_and_the_session_with_the_read_tools_redaction() {
    debug_log_set_before_any_logging();
    let dir = tempfile::tempdir().unwrap();
    let store_root = tempfile::tempdir().unwrap();
    let session_log = Sessions::new(store_root.path(), dir.path()).create("p1").unwrap();
    std::fs::create_dir(dir.path().join("logs")).unwrap();
    std::fs::write(
        dir.path().join("logs/deploy.log"),
        format!("auth with {SECRET}\npushed with {SHAPE_SECRET}\n"),
    )
    .unwrap();
    let (backend, seen) = ScriptedBackend::new(vec![text(&["seen"])]);
    let mut config =
        config_with(Vec::new(), context_with_planted_secret(dir.path(), SECRET), dir.path());
    config.log = Some(session_log);
    let (commands, mut events) = AgentHandle::spawn_with(backend, config);

    run_turn(&commands, &mut events, "why did @logs/deploy.log fail").await;

    let histories = seen.lock().unwrap();
    let request = format!("{:?}", histories[0]);
    assert!(!request.contains(SECRET), "the planted value reached the model: {request}");
    assert!(request.contains(&env_marker()), "no marker in the request: {request}");
    assert!(request.contains("$PLANTED_TOKEN"), "no trailer naming the variable: {request}");
    assert!(
        request.contains(SHAPE_SECRET),
        "an attached file keeps the read tool's byte fidelity against the shape tier: {request}"
    );

    let saved = every_file(store_root.path());
    assert!(!saved.contains(SECRET), "the planted value was persisted verbatim");
}

const CUT_SECRET: &str = "aB3dE5fG7hJ9kL1mN3pQ5rS7tU9vW1xY";
const SHORTEST_FRAGMENT: usize = 6;

fn first_fragment<'a>(out: &str, secret: &'a str) -> Option<&'a str> {
    (0..=secret.len() - SHORTEST_FRAGMENT)
        .map(|at| &secret[at..at + SHORTEST_FRAGMENT])
        .find(|fragment| out.contains(fragment))
}

async fn what_the_model_sees(
    tool: Arc<dyn Tool>,
    args: serde_json::Value,
    line: &str,
    planted: Option<&str>,
) -> String {
    debug_log_set_before_any_logging();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("long.txt"), format!("{line}\n")).unwrap();
    let name = tool.name().to_string();
    let (backend, seen) = ScriptedBackend::new(vec![call("t1", &name, args), text(&["done"])]);
    let context = match planted {
        Some(secret) => context_with_planted_secret(dir.path(), secret),
        None => ToolContext::new(dir.path()),
    };
    let config = config_with(vec![tool], context, dir.path());
    let (commands, mut events) = AgentHandle::spawn_with(backend, config);
    run_turn(&commands, &mut events, "go").await;
    let histories = seen.lock().unwrap();
    tool_results(&histories[1]).remove(0)
}

fn grep_tool() -> Arc<dyn Tool> {
    remex::agent::builtin_tools().get("grep").cloned().expect("grep is built in")
}

#[tokio::test]
async fn no_fragment_of_a_secret_survives_an_in_line_cut_in_any_tool_result() {
    let x = |n: usize| "x".repeat(n);
    let read = || -> Arc<dyn Tool> { Arc::new(remex::agent::ReadTool) };
    let shell = || -> Arc<dyn Tool> { Arc::new(remex::agent::ShellTool) };
    let cat = serde_json::json!({"command": "cat long.txt"});
    let read_args = serde_json::json!({"path": "long.txt"});
    let grep_args = serde_json::json!({"pattern": "needle"});
    let cases = vec![
        (
            "read line cut",
            read(),
            read_args,
            format!("{}{CUT_SECRET}{}", x(1990), x(100)),
            CUT_SECRET,
            true,
            "1\t",
        ),
        (
            "shell clip head, env value",
            shell(),
            cat.clone(),
            format!("{}{CUT_SECRET}{}", x(986), x(60_000)),
            CUT_SECRET,
            true,
            "characters cut here",
        ),
        (
            "shell clip tail, env value",
            shell(),
            cat.clone(),
            format!("{}{CUT_SECRET}{}", x(60_000), x(991)),
            CUT_SECRET,
            true,
            "characters cut here",
        ),
        (
            "shell clip head, token",
            shell(),
            cat.clone(),
            format!("{} {SHAPE_SECRET} {}", x(985), x(60_000)),
            SHAPE_SECRET,
            false,
            "characters cut here",
        ),
        (
            "shell clip tail, token",
            shell(),
            cat,
            format!("{} {SHAPE_SECRET} {}", x(60_000), x(990)),
            SHAPE_SECRET,
            false,
            "characters cut here",
        ),
        (
            "grep window end",
            grep_tool(),
            grep_args.clone(),
            format!("needle{}{CUT_SECRET}{}", x(278), x(500)),
            CUT_SECRET,
            true,
            "needle",
        ),
        (
            "grep window start",
            grep_tool(),
            grep_args,
            format!("{}{CUT_SECRET}{}needle", x(500), x(284)),
            CUT_SECRET,
            true,
            "needle",
        ),
    ];
    let mut leaks = Vec::new();
    for (label, tool, args, line, secret, planted, kept) in cases {
        let planted = planted.then_some(secret);
        let out = what_the_model_sees(tool, args, &line, planted).await;
        assert!(out.contains(kept), "{label}: the cut line lost `{kept}`: {out}");
        if let Some(fragment) = first_fragment(&out, secret) {
            leaks.push(format!("{label}: `{fragment}`"));
        }
    }
    assert!(leaks.is_empty(), "secret fragments reached the model: {leaks:#?}");
}
