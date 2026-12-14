use midi::Message;
use mlua::{Function, Table};

use crate::{
    engine::effects::{MidiEffect, Param, ParamKind, Timing},
    error::{MTrakError, Result},
    plugins::{message, params, plugin_error, report_error, sandbox::Sandbox},
};

/// A MIDI effect a script defines: its `plugin` table has the `name`, the `params` function lists
/// the settings and `process(message, params, timing)` handles each message.
pub struct EffectPlugin {
    /// The script's path in the plugins folder, with `/` between folders. Projects save this.
    pub id: String,
    pub name: String,
    pub params: &'static [Param],
    source: String,
}
impl EffectPlugin {
    /// Reads the plugin from `info`, the `plugin` table of a script that has been run in `sandbox`.
    pub fn from_script(
        sandbox: &Sandbox,
        info: &Table,
        id: String,
        source: String,
    ) -> std::result::Result<Self, String> {
        let name = match info.get::<Option<String>>("name") {
            Ok(Some(name)) if !name.trim().is_empty() => name,
            Ok(_) => file_stem(&id).to_owned(),
            Err(_) => return Err("`plugin.name` must be a string".to_owned()),
        };
        sandbox
            .lua
            .globals()
            .get::<Function>("process")
            .map_err(|_| "it doesn't define a `process` function".to_owned())?;
        let params = params::load(sandbox)?;
        return Ok(Self {
            id,
            name,
            params: Box::leak(params.into_boxed_slice()),
            source,
        });
    }
}

fn file_stem(id: &str) -> &str {
    let file = id.rsplit('/').next().unwrap_or(id);
    return file.strip_suffix(".lua").unwrap_or(file);
}

/// An effect made from a plugin, with a Lua state of its own.
pub struct LuaEffect {
    plugin: &'static EffectPlugin,
    sandbox: Sandbox,
    process: Function,
    /// What the script gets as `params`: each setting's value under its `params::key`.
    param_values: Table,
    values: Vec<u8>,
    /// Set after an error, from then on messages go through as they came.
    failed: bool,
}
impl LuaEffect {
    pub fn new(plugin: &'static EffectPlugin) -> Result<Self> {
        let fail = |e: mlua::Error| plugin_error(&plugin.id, e);
        let sandbox = Sandbox::new().map_err(fail)?;
        sandbox.run(&plugin.id, &plugin.source).map_err(fail)?;
        let process = sandbox.lua.globals().get("process").map_err(fail)?;
        let param_values = sandbox.lua.create_table().map_err(fail)?;
        let effect = Self {
            plugin,
            sandbox,
            process,
            param_values,
            values: plugin.params.iter().map(|param| param.default).collect(),
            failed: false,
        };
        for index in 0..plugin.params.len() {
            effect.sync_param(index).map_err(fail)?;
        }
        return Ok(effect);
    }

    #[cfg(test)]
    pub fn failed(&self) -> bool {
        return self.failed;
    }

    /// Puts a setting's value in the table the script reads.
    fn sync_param(&self, index: usize) -> mlua::Result<()> {
        let param = &self.plugin.params[index];
        let value = self.values[index];
        let key = params::key(param);
        return match param.kind {
            ParamKind::Toggle => self.param_values.set(key, value != 0),
            ParamKind::SignedNumber { .. } => self.param_values.set(key, value as i8),
            _ => self.param_values.set(key, value),
        };
    }

    /// Runs one message through the script, which can return any number of messages.
    fn run_script(&self, message: Table, timing: Option<Timing>) -> mlua::Result<Vec<Message>> {
        let timing = timing
            .map(|timing| -> mlua::Result<Table> {
                let table = self.sandbox.lua.create_table()?;
                table.set("pulse", timing.pulse)?;
                return Ok(table);
            })
            .transpose()?;
        self.sandbox.reset_budget();
        let result: mlua::Value =
            self.process
                .call((message, self.param_values.clone(), timing))?;
        return match result {
            mlua::Value::Nil | mlua::Value::Boolean(false) => Ok(Vec::new()),
            mlua::Value::Table(table) if table.contains_key("type")? => {
                Ok(vec![message::from_table(&table)?])
            }
            mlua::Value::Table(list) => list
                .sequence_values::<Table>()
                .map(|table| message::from_table(&table?))
                .collect(),
            _ => Err(mlua::Error::runtime(
                "`process` must return a message, a list of messages or nothing",
            )),
        };
    }

    /// Reports the error and turns the effect into a pass-through.
    fn fail(&mut self, error: mlua::Error) {
        self.failed = true;
        let reason = error.to_string();
        let reason = reason.lines().next().unwrap_or_default();
        report_error(MTrakError::Plugin(format!(
            "Plugin {} stopped and now lets everything through: {reason}",
            self.plugin.id
        )));
    }
}
impl MidiEffect for LuaEffect {
    fn params(&self) -> &'static [Param] {
        return self.plugin.params;
    }
    fn param(&self, index: usize) -> u8 {
        return self.values.get(index).copied().unwrap_or(0);
    }
    fn set_param(&mut self, index: usize, value: u8) {
        let Some(slot) = self.values.get_mut(index) else {
            return;
        };
        *slot = value;
        if let Err(error) = self.sync_param(index) {
            self.fail(error);
        }
    }
    fn process(&mut self, message: Message, timing: Option<Timing>, out: &mut Vec<Message>) {
        if self.failed {
            out.push(message);
            return;
        }
        let table = match message::to_table(&self.sandbox.lua, &message) {
            Ok(Some(table)) => table,
            Ok(None) => {
                out.push(message);
                return;
            }
            Err(error) => {
                self.fail(error);
                out.push(message);
                return;
            }
        };
        match self.run_script(table, timing) {
            Ok(messages) => out.extend(messages),
            Err(error) => {
                self.fail(error);
                out.push(message);
            }
        }
    }
}

/// Stands in for a plugin that a project uses but isn't installed: it lets everything through
/// and has no parameters, so the project keeps its settings for when the plugin is back.
pub struct MissingEffect;
impl MidiEffect for MissingEffect {
    fn params(&self) -> &'static [Param] {
        return &[];
    }
    fn param(&self, _index: usize) -> u8 {
        return 0;
    }
    fn set_param(&mut self, _index: usize, _value: u8) {}
    fn process(&mut self, message: Message, _timing: Option<Timing>, out: &mut Vec<Message>) {
        out.push(message);
    }
}
