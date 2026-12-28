//! Shared run context for the phases.

use crate::config::Config;
use crate::github::Clients;

pub struct Ctx {
    pub cfg: Config,
    pub gh: Clients,
    pub token: String,
    pub gh_user: String,
}
