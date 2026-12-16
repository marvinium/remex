use std::path::Path;

use crate::agent::output::status_snapshot;
use crate::agent::Config;

use super::wiring::wire_agent;

pub(super) async fn run_status(config: &Config, project: &Path, json: bool) -> i32 {
    let wired = wire_agent(project, config, false, []).await;
    let snapshot = status_snapshot(config, config.model(), project, wired.warnings);
    wired.mcp.shutdown().await;
    super::args::emit(&snapshot, json)
}
