use std::sync::{
    Arc,
    atomic::{AtomicU32, Ordering},
};

use mlua::{HookTriggers, Lua, LuaOptions, StdLib, VmState};

const INSTRUCTIONS_PER_CHECK: u32 = 1_000;
/// The checks a script gets per call, about 200 000 instructions. Plugins run on the clock
/// thread, so one that loops forever has to be stopped.
const CHECKS_PER_CALL: u32 = 200;
const MEMORY_LIMIT: usize = 16 * 1024 * 1024;
/// Base functions that reach files or the terminal, or load more code.
const REMOVED_GLOBALS: [&str; 5] = ["dofile", "loadfile", "load", "require", "print"];

fn too_slow() -> mlua::Error {
    return mlua::Error::runtime("took too long");
}

/// A Lua state a plugin runs in. It can't reach files, the OS or other scripts, can't print,
/// and a call that takes too long or too much memory fails.
pub struct Sandbox {
    pub lua: Lua,
    checks: Arc<AtomicU32>,
}
impl Sandbox {
    pub fn new() -> mlua::Result<Self> {
        let libs = StdLib::TABLE | StdLib::STRING | StdLib::MATH | StdLib::UTF8;
        let lua = Lua::new_with(libs, LuaOptions::default())?;
        for name in REMOVED_GLOBALS {
            lua.globals().set(name, mlua::Nil)?;
        }
        lua.set_memory_limit(MEMORY_LIMIT)?;
        let checks = Arc::new(AtomicU32::new(0));
        let counted = checks.clone();
        lua.set_global_hook(
            HookTriggers::new().every_nth_instruction(INSTRUCTIONS_PER_CHECK),
            move |lua, _| {
                if counted.fetch_add(1, Ordering::Relaxed) < CHECKS_PER_CALL {
                    return Ok(VmState::Continue);
                }
                // a pcall can swallow the error, so from here on fail on every instruction. The
                // sandbox is no use after this
                lua.set_global_hook(HookTriggers::new().every_nth_instruction(1), |_, _| {
                    return Err(too_slow());
                })?;
                return Err(too_slow());
            },
        )?;
        return Ok(Self { lua, checks });
    }

    pub fn run(&self, name: &str, source: &str) -> mlua::Result<()> {
        self.reset_budget();
        return self.lua.load(source).set_name(format!("={name}")).exec();
    }

    pub fn reset_budget(&self) {
        self.checks.store(0, Ordering::Relaxed);
    }
}
