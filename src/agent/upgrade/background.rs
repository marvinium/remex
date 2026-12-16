use std::time::SystemTime;

use super::eligibility::{auto_upgrade_switch, eligibility_here, install_here};
use super::install::{upgrade_if_due, Source};
use super::release::{release_target, Version, REPO_URL};

fn source_here() -> Option<Source> {
    Some(Source {
        repo_url: REPO_URL.to_string(),
        target: release_target(std::env::consts::OS, std::env::consts::ARCH)?.to_string(),
        current: Version::current()?,
    })
}

pub fn start_in_background() {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else { return };
    runtime.spawn(async {
        if !eligibility_here().is_on() {
            return;
        }
        let (Some(install), Some(source)) = (install_here(), source_here()) else { return };
        let outcome =
            upgrade_if_due(&install, &source, SystemTime::now(), auto_upgrade_switch).await;
        crate::dbglog!("upgrade", "{outcome:?}");
    });
}
