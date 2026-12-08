//! Shared run context for the phases.

use crate::config::Config;
use octocrab::Octocrab;

pub struct Ctx {
    pub cfg: Config,
    pub gh: Octocrab,
    pub token: String,
    pub gh_user: String,
}
