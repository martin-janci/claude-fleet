//! MCP tool: automatic account switching, the caller's own answer
//! (`service::account_switch`). A person's tool: a per-host token speaks
//! for no person and is not served it.

use super::*;
use crate::ipc_error::lock;
use crate::service::account_switch::{self, AutoSwitchArgs};

#[tool_router(router = account_switch_router, vis = "pub(super)")]
impl FleetTools {
    #[tool(description = "Your own answer to automatic account switching: \
        when one of your sessions' Claude account runs out, resume it under \
        the login on its host with the most headroom. Pass enabled to turn \
        it on or off for your sessions; leave it out to read it. \
        continue_after: also type 'Continue where you left off.' into a \
        switched session whose turn the limit cut off (off by default). It \
        only acts while the fleet's accounts.auto_switch is on too. Returns \
        { enabled, continue_after, fleet_enabled }.")]
    pub(super) async fn auto_switch_account(
        &self,
        Extension(caller): Extension<Caller>,
        Parameters(args): Parameters<AutoSwitchArgs>,
    ) -> Result<CallToolResult, McpError> {
        audit(
            "auto_switch_account",
            &format!(
                "enabled={:?} continue_after={:?}",
                args.enabled, args.continue_after
            ),
        );
        // Control's client is bound to the owner, so its write would land
        // on the owner's own answer: sessions resumed under other logins and
        // typed into, with no card at any position. It may read it, as
        // `env_vars` lets it read and never write the owner's settings.
        if caller.is_operator() && (args.enabled.is_some() || args.continue_after.is_some()) {
            return Err(mcp_err(
                codes::E_FORBIDDEN,
                "a person turns automatic account switching on or off, from the desktop or \
                 the phone; the operator may only read it",
                None,
            ));
        }
        let s = lock(&self.store).map_err(to_mcp_err)?;
        let person = super::fleet::owner_for(&caller, &s);
        let view = account_switch::my_auto_switch(&s, person, &args).map_err(to_mcp_err)?;
        ok_json_compact(&view)
    }
}
