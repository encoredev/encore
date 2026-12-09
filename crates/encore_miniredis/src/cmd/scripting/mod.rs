// Redis scripting commands (EVAL, EVAL_RO, EVALSHA, EVALSHA_RO, SCRIPT).
//
// The Lua interpreter that actually executes scripts lives in the `lua`
// submodule and is only compiled when the `lua` feature is enabled (it pulls in
// mlua, which vendors and builds the Lua C library). When the feature is
// disabled the commands are still registered so clients get a clear error
// explaining that Lua support was compiled out — rather than an "unknown
// command" reply.

use crate::dispatch::CommandTable;

#[cfg(feature = "lua")]
mod cmsgpack;
#[cfg(feature = "lua")]
mod lua;

/// Register the scripting commands.
pub fn register(table: &mut CommandTable) {
    #[cfg(feature = "lua")]
    lua::register(table);

    #[cfg(not(feature = "lua"))]
    disabled::register(table);
}

#[cfg(not(feature = "lua"))]
mod disabled {
    use std::sync::Arc;

    use crate::connection::ConnCtx;
    use crate::db::SharedState;
    use crate::dispatch::CommandTable;
    use crate::frame::Frame;

    /// Returned by every scripting command when the `lua` feature is disabled.
    const MSG_LUA_DISABLED: &str = "ERR Lua scripting support is not enabled in this encore-miniredis build \
         (compile it with the \"lua\" feature to enable EVAL/EVALSHA/SCRIPT)";

    pub fn register(table: &mut CommandTable) {
        // Arities and flags come from Redis's command table, as for the real
        // implementation, so argument validation behaves identically; only
        // the handler body differs.
        table.add("EVAL", cmd_lua_disabled);
        table.add("EVAL_RO", cmd_lua_disabled);
        table.add("EVALSHA", cmd_lua_disabled);
        table.add("EVALSHA_RO", cmd_lua_disabled);
        table.add("SCRIPT", cmd_lua_disabled);
    }

    fn cmd_lua_disabled(_state: &Arc<SharedState>, _ctx: &mut ConnCtx, _args: &[Vec<u8>]) -> Frame {
        Frame::error(MSG_LUA_DISABLED)
    }
}
