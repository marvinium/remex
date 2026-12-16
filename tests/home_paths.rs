mod common;

use common::{collect_until_idle, text, ScriptedBackend};
use remex::agent::{
    builtin_tools, AgentCommand, AgentConfig, AgentHandle, ReadTool, Tool, ToolContext,
};

const SSH_SECRET: &str = "SSH-PRIVATE-KEY-BODY";

const AWS_SECRET: &str = "aws_secret_access_key=AKIAHOMEPATHTEST";

const HOME_NOTES: &str = "notes kept in the home directory";

fn home_with_credentials() -> tempfile::TempDir {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join(".ssh")).unwrap();
    std::fs::create_dir_all(home.path().join(".aws")).unwrap();
    std::fs::write(home.path().join(".ssh/id_rsa"), SSH_SECRET).unwrap();
    std::fs::write(home.path().join(".aws/credentials"), AWS_SECRET).unwrap();
    std::fs::write(home.path().join("notes.txt"), HOME_NOTES).unwrap();
    home
}

fn leaks(shown: &str) -> bool {
    shown.contains(SSH_SECRET) || shown.contains(AWS_SECRET)
}

#[tokio::test]
async fn credential_files_under_the_home_directory_stay_refused_however_a_path_names_home() {
    let home = home_with_credentials();
    std::env::set_var("HOME", home.path());
    let project = tempfile::tempdir().unwrap();
    let ctx = ToolContext::new(project.path());
    let home_path = |rest: &str| home.path().join(rest).display().to_string();

    for path in [home_path(".ssh/id_rsa"), home_path(".aws/credentials")] {
        let err = ReadTool
            .execute(serde_json::json!({ "path": path }), &ctx)
            .await
            .expect_err("a credential file is never read")
            .to_string();
        assert!(err.contains("secret/credential"), "{path}: {err}");
        assert!(!leaks(&err), "{path}: {err}");
    }
    for path in ["~/.ssh/id_rsa", "~/.aws/credentials"] {
        let shown =
            format!("{:?}", ReadTool.execute(serde_json::json!({ "path": path }), &ctx).await);
        assert!(!leaks(&shown), "{path}: {shown}");
    }

    let grep = builtin_tools().get("grep").cloned().expect("grep is built in");
    let found = grep
        .execute(
            serde_json::json!({ "pattern": "SSH-PRIVATE|aws_secret", "path": home_path("") }),
            &ctx,
        )
        .await;
    let found = format!("{found:?}");
    assert!(!leaks(&found), "{found}");

    let (backend, seen) = ScriptedBackend::new(vec![text(&["ok"])]);
    let config = AgentConfig { tools: Default::default(), ..AgentConfig::new(project.path()) };
    let (commands, mut events) = AgentHandle::spawn_with(backend, config);
    let message = "look @~/.ssh/id_rsa @~/.aws/credentials @~/notes.txt";
    commands.send(AgentCommand::UserMessage(message.into())).unwrap();
    collect_until_idle(&mut events).await;

    let sent = format!("{:?}", seen.lock().unwrap()[0]);
    assert!(!leaks(&sent), "{sent}");
    assert!(sent.contains(HOME_NOTES), "a plain file under ~ is attached: {sent}");
    for refused in ["/.ssh/id_rsa is not attached", "/.aws/credentials is not attached"] {
        assert!(sent.contains(refused), "{refused}: {sent}");
    }
    assert_eq!(sent.matches("secret/credential").count(), 2, "{sent}");
}
