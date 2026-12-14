//! Plugins: Lua scripts from the plugins folder that add to mTrak. What kind of plugin a script
//! is comes from the `plugin` table it defines, see [`PluginKind`]. Only MIDI effects exist for
//! now, and docs/PLUGINS.md is their guide.
//!
//! Every script is loaded once, when mTrak starts, into the registry. An effect in a project
//! refers to its plugin by the script's path in the plugins folder, and each use of it gets a
//! Lua state of its own.

mod message;
mod midi_effect;
mod params;
mod sandbox;

use std::{
    fmt::Display,
    fs,
    path::Path,
    sync::{Mutex, OnceLock},
};

use mlua::Table;
use strum::EnumString;

pub use midi_effect::{EffectPlugin, LuaEffect, MissingEffect};
use sandbox::Sandbox;

use crate::error::{MTrakError, Result};

const SCRIPT_EXTENSION: &str = "lua";
/// The global a script defines to say what it is, e.g. `plugin = { type = "midi_effect" }`.
const PLUGIN_TABLE: &str = "plugin";

/// What a plugin script is, from the `type` of its `plugin` table.
#[derive(EnumString)]
#[strum(serialize_all = "snake_case")]
enum PluginKind {
    MidiEffect,
}

fn plugin_error(id: &str, reason: impl Display) -> MTrakError {
    return MTrakError::Plugin(format!("Plugin {id}: {reason}"));
}

#[derive(Default)]
pub struct PluginRegistry {
    effects: Vec<EffectPlugin>,
}
impl PluginRegistry {
    pub const fn new() -> Self {
        return Self {
            effects: Vec::new(),
        };
    }

    /// Loads every `.lua` file under `folder`, subfolders included. A script that can't be
    /// loaded is left out and has its error returned.
    pub fn load(folder: &Path) -> (Self, Vec<MTrakError>) {
        let mut errors = Vec::new();
        let mut ids = find_scripts(folder, folder, &mut errors);
        ids.sort();
        let mut registry = Self::new();
        for id in ids {
            let loaded = fs::read_to_string(folder.join(&id))
                .map_err(|e| plugin_error(&id, e))
                .and_then(|source| registry.add_script(id, source));
            errors.extend(loaded.err());
        }
        return (registry, errors);
    }

    /// Runs a script and adds the plugin it defines. `id` is what the script is known by.
    pub fn add_script(&mut self, id: String, source: String) -> Result<()> {
        let fail = |reason: String| plugin_error(&id, reason);
        let sandbox = Sandbox::new().map_err(|e| fail(e.to_string()))?;
        sandbox.run(&id, &source).map_err(|e| fail(e.to_string()))?;
        let info: Table = sandbox.lua.globals().get(PLUGIN_TABLE).map_err(|_| {
            fail(format!(
                "it doesn't define a `{PLUGIN_TABLE}` table, e.g. {PLUGIN_TABLE} = {{ type = \"midi_effect\" }}"
            ))
        })?;
        let kind: String = info
            .get("type")
            .map_err(|_| fail(format!("`{PLUGIN_TABLE}.type` must be a string")))?;
        match kind.parse() {
            Ok(PluginKind::MidiEffect) => {
                let plugin =
                    EffectPlugin::from_script(&sandbox, &info, id.clone(), source).map_err(fail)?;
                self.effects.push(plugin);
            }
            Err(_) => return Err(fail(format!("unknown plugin type `{kind}`"))),
        }
        return Ok(());
    }

    pub fn effects(&self) -> &[EffectPlugin] {
        return &self.effects;
    }

    pub fn effect(&self, id: &str) -> Option<&EffectPlugin> {
        return self.effects.iter().find(|plugin| plugin.id == id);
    }
}

/// The ids of the scripts in `folder` and below, their paths from `root` with `/` between folders.
fn find_scripts(root: &Path, folder: &Path, errors: &mut Vec<MTrakError>) -> Vec<String> {
    let entries = match fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(e) => {
            errors.push(e.into());
            return Vec::new();
        }
    };
    let mut ids = Vec::new();
    for path in entries.filter_map(|entry| Some(entry.ok()?.path())) {
        if path.is_dir() {
            ids.extend(find_scripts(root, &path, errors));
        } else if path.extension().is_some_and(|e| e == SCRIPT_EXTENSION)
            && let Ok(relative) = path.strip_prefix(root)
        {
            let parts: Vec<_> = relative.iter().map(|part| part.to_string_lossy()).collect();
            ids.push(parts.join("/"));
        }
    }
    return ids;
}

static REGISTRY: OnceLock<PluginRegistry> = OnceLock::new();
static EMPTY_REGISTRY: PluginRegistry = PluginRegistry::new();

/// Makes `registry` the plugins every effect is made from. Only the first call does anything.
pub fn install(registry: PluginRegistry) {
    let _ = REGISTRY.set(registry);
}

/// The installed plugins, none before `install`.
pub fn registry() -> &'static PluginRegistry {
    return REGISTRY.get().unwrap_or(&EMPTY_REGISTRY);
}

static RUNTIME_ERRORS: Mutex<Vec<MTrakError>> = Mutex::new(Vec::new());

/// Plugins run on the engine's thread, so their errors wait here for the app to show them.
pub fn report_error(error: MTrakError) {
    if let Ok(mut errors) = RUNTIME_ERRORS.lock() {
        errors.push(error);
    }
}

/// The errors reported since the last call.
pub fn take_reported_errors() -> Vec<MTrakError> {
    return match RUNTIME_ERRORS.lock() {
        Ok(mut errors) => std::mem::take(&mut *errors),
        Err(_) => Vec::new(),
    };
}

#[cfg(test)]
mod tests;
