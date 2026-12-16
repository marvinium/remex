use std::path::Path;
use std::time::Duration;

use crate::agent::tool::{Tool, ToolContext};

pub(crate) const PIPE: &str = "pipe";
pub(crate) const LINK_TO_PIPE: &str = "link";

pub(crate) fn make_pipe_and_link(dir: &Path) {
    let fifo = dir.join(PIPE);
    let made = std::process::Command::new("mkfifo").arg(&fifo).status().unwrap();
    assert!(made.success(), "mkfifo {} exited with {made}", fifo.display());
    std::os::unix::fs::symlink(&fifo, dir.join(LINK_TO_PIPE)).unwrap();
}

pub(crate) fn returns_promptly<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(work());
    });
    rx.recv_timeout(Duration::from_secs(5)).expect("returned instead of blocking on a named pipe")
}

pub(crate) fn execute_promptly(
    tool: impl Tool + 'static,
    args: serde_json::Value,
    root: &Path,
) -> Result<String, String> {
    let root = root.to_path_buf();
    returns_promptly(move || {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let ctx = ToolContext::new(&root);
        runtime.block_on(tool.execute(args, &ctx)).map(|out| out.content).map_err(|e| e.to_string())
    })
}
