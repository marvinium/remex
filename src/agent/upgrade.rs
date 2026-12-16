mod background;
mod claim;
mod eligibility;
mod install;
mod release;

pub use background::start_in_background;
pub use eligibility::{
    auto_upgrade_switch, eligibility_asking_login_shell, eligibility_here, Eligibility, Install,
    AUTO_UPGRADE_ENV, CHECK_INTERVAL,
};
pub use install::{upgrade_if_due, Outcome, Source, UPGRADE_DEADLINE};
pub use release::{release_target, Version, REPO_URL};
