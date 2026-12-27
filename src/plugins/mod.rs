//! Lua plugins from the plugins folder, see docs/PLUGINS.md.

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

pub use midi_effect::{EffectPlugin, LuaEffect, MissingEffect};
use mlua::Table;
use sandbox::Sandbox;
use strum::EnumString;

use crate::error::{MTrakError, Result};

const SCRIPT_EXTENSION: &str = "lua";
/// The global a script defines to say what it is, e.g. `plugin = { type = "midi_effect" }`.
const PLUGIN_TABLE: &str = "plugin";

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

    /// `id` is the script's path in the plugins folder.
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

/// Only the first call does anything.
pub fn install(registry: PluginRegistry) {
    let _ = REGISTRY.set(registry);
}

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

pub fn take_reported_errors() -> Vec<MTrakError> {
    return match RUNTIME_ERRORS.lock() {
        Ok(mut errors) => std::mem::take(&mut *errors),
        Err(_) => Vec::new(),
    };
}

#[cfg(test)]
mod tests {
    use midi::{Channel, Message};

    use super::*;
    use crate::{
        data::effect::{BuiltinEffect, EffectKind, EffectSettings},
        engine::effects::{MidiEffect, ParamKind, create_effect, default_settings, effect_params},
    };

    const OCTAVER: &str = r#"
    plugin = { type = "midi_effect", name = "Octaver" }

    function params()
      return {
        { name = "Interval", kind = "number", min = 0, max = 24, default = 12 },
        { name = "Keep note", kind = "toggle", default = 1 },
        { name = "Mode", kind = "choice", choices = { "Up", "Down" } },
      }
    end

    function process(msg, params)
      if msg.type ~= "note_on" and msg.type ~= "note_off" then
        return msg
      end
      local out = {}
      if params.keep_note then out[#out + 1] = msg end
      local copy = { type = msg.type, channel = msg.channel, velocity = msg.velocity, note = msg.note }
      if params.mode == 0 then copy.note = msg.note + params.interval else copy.note = msg.note - params.interval end
      out[#out + 1] = copy
      return out
    end
    "#;

    fn registry(source: &str) -> (PluginRegistry, Vec<MTrakError>) {
        let mut registry = PluginRegistry::new();
        let errors = registry
            .add_script("test/effect.lua".to_owned(), source.to_owned())
            .err()
            .into_iter()
            .collect();
        return (registry, errors);
    }

    fn error_of(source: &str) -> String {
        return registry(source).1.remove(0).to_string();
    }

    fn effect(registry: PluginRegistry) -> LuaEffect {
        let plugin: &'static PluginRegistry = Box::leak(Box::new(registry));
        return LuaEffect::new(&plugin.effects()[0]).unwrap();
    }

    fn run(effect: &mut LuaEffect, message: Message) -> Vec<Message> {
        let mut out = vec![];
        effect.process(message, None, &mut out);
        return out;
    }

    fn note_on(note: u8) -> Message {
        return Message::NoteOn(Channel::Ch3, note, 100);
    }

    #[test]
    fn a_script_with_a_midi_effect_type_is_loaded_with_its_parameters() {
        let (registry, errors) = registry(OCTAVER);
        assert!(errors.is_empty());
        let plugin = &registry.effects()[0];
        assert_eq!(
            (plugin.id.as_str(), plugin.name.as_str()),
            ("test/effect.lua", "Octaver")
        );
        let names: Vec<_> = plugin.params.iter().map(|p| p.name).collect();
        assert_eq!(names, ["Interval", "Keep note", "Mode"]);
        assert_eq!(plugin.params[0].kind, ParamKind::Number { min: 0, max: 24 });
        assert_eq!(plugin.params[0].default, 12);
        assert_eq!(plugin.params[2].kind, ParamKind::Choice(&["Up", "Down"]));
    }

    #[test]
    fn messages_go_through_the_script_with_the_parameters() {
        let mut effect = effect(registry(OCTAVER).0);
        assert_eq!(
            run(&mut effect, note_on(60)),
            vec![note_on(60), note_on(72)]
        );
        effect.set_param(1, 0);
        effect.set_param(2, 1);
        assert_eq!(run(&mut effect, note_on(60)), vec![note_on(48)]);
        let bend = Message::PitchBend(Channel::Ch1, 0x2000);
        assert_eq!(run(&mut effect, bend.clone()), vec![bend]);
    }

    #[test]
    fn messages_scripts_dont_get_go_straight_through() {
        let mut effect = effect(registry(OCTAVER).0);
        assert_eq!(run(&mut effect, Message::Start), vec![Message::Start]);
    }

    #[test]
    fn returning_nothing_drops_the_message() {
        let source = "plugin = { type = 'midi_effect' }\nfunction process(msg) end";
        let mut effect = effect(registry(source).0);
        assert!(run(&mut effect, note_on(60)).is_empty());
    }

    #[test]
    fn a_plugin_without_a_name_takes_its_file_name() {
        let source = "plugin = { type = 'midi_effect' }\nfunction process(msg) return msg end";
        assert_eq!(registry(source).0.effects()[0].name, "effect");
    }

    #[test]
    fn a_script_that_errors_lets_everything_through_from_then_on() {
        let source = "plugin = { type = 'midi_effect' }\nfunction process(msg) error('no') end";
        let mut effect = effect(registry(source).0);
        assert_eq!(run(&mut effect, note_on(60)), vec![note_on(60)]);
        assert!(effect.failed());
        assert_eq!(run(&mut effect, note_on(61)), vec![note_on(61)]);
    }

    #[test]
    fn a_script_that_never_ends_is_stopped() {
        let source =
            "plugin = { type = 'midi_effect' }\nfunction process(msg) while true do end end";
        let mut effect = effect(registry(source).0);
        assert_eq!(run(&mut effect, note_on(60)), vec![note_on(60)]);
        assert!(effect.failed());
    }

    #[test]
    fn a_script_cant_reach_files_or_the_os() {
        let source = "plugin = { type = 'midi_effect' }\nassert(io == nil and os == nil and dofile == nil and loadfile == nil and require == nil and package == nil)\nfunction process(msg) return msg end";
        assert!(registry(source).1.is_empty());
    }

    #[test]
    fn scripts_that_cant_be_loaded_say_why() {
        assert!(error_of("function process(msg) return msg end").contains("`plugin` table"));
        assert!(error_of("plugin = { type = 'synth' }").contains("unknown plugin type `synth`"));
        assert!(error_of("plugin = { type = 'midi_effect' }").contains("`process` function"));
        assert!(error_of("this is not lua").contains("test/effect.lua"));
        let bad_param = "plugin = { type = 'midi_effect' }\nfunction process(m) return m end\nfunction params() return { { name = 'x', kind = 'huge' } } end";
        assert!(error_of(bad_param).contains("parameter 1: unknown kind `huge`"));
        let reversed = "plugin = { type = 'midi_effect' }\nfunction process(m) return m end\nfunction params() return { { name = 'x', min = 9, max = 3 } } end";
        assert!(error_of(reversed).contains("min first"));
    }

    #[test]
    fn every_lua_file_in_the_folder_and_its_subfolders_is_loaded() {
        let folder = std::env::temp_dir().join(format!("mtrak-plugins-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir_all(folder.join("more")).unwrap();
        fs::write(folder.join("a.lua"), OCTAVER).unwrap();
        fs::write(folder.join("more/b.lua"), OCTAVER).unwrap();
        fs::write(folder.join("more/broken.lua"), "nope(").unwrap();
        fs::write(folder.join("readme.txt"), "not a plugin").unwrap();
        let (registry, errors) = PluginRegistry::load(&folder);
        let ids: Vec<_> = registry.effects().iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, ["a.lua", "more/b.lua"]);
        assert_eq!(errors.len(), 1);
        assert!(errors[0].to_string().contains("more/broken.lua"));
        fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn effect_types_are_saved_as_text_like_before() {
        let builtin: EffectKind = "Arp".parse().unwrap();
        assert_eq!(builtin, BuiltinEffect::Arp);
        assert_eq!(builtin.to_string(), "Arp");
        let plugin: EffectKind = "plugin:more/b.lua".parse().unwrap();
        assert_eq!(plugin, EffectKind::Plugin("more/b.lua".to_owned()));
        assert_eq!(plugin.to_string(), "plugin:more/b.lua");
        assert!("Nonsense".parse::<EffectKind>().is_err());

        let before = rmp_serde::to_vec_named(&BuiltinEffect::Arp).unwrap();
        assert_eq!(rmp_serde::to_vec_named(&builtin).unwrap(), before);
        let settings = EffectSettings::new(EffectKind::Plugin("a.lua".to_owned()), vec![1, 2]);
        let bytes = rmp_serde::to_vec_named(&settings).unwrap();
        assert_eq!(
            rmp_serde::from_slice::<EffectSettings>(&bytes).unwrap(),
            settings
        );
    }

    #[test]
    fn an_effect_that_isnt_installed_keeps_its_settings_and_lets_messages_through() {
        let settings = EffectSettings::new(EffectKind::Plugin("gone.lua".to_owned()), vec![5, 6]);
        assert_eq!(settings.kind.name(), "Missing: gone.lua");
        assert!(effect_params(&settings.kind).is_empty());
        let mut effect = create_effect(&settings);
        let mut out = vec![];
        effect.process(note_on(60), None, &mut out);
        assert_eq!(out, vec![note_on(60)]);
        assert_eq!(default_settings(&settings.kind).values, Vec::<u8>::new());
    }

    #[test]
    fn the_example_plugin_sets_velocities() {
        let (registry, errors) = registry(include_str!("../../example_plugins/velocity_set.lua"));
        assert!(errors.is_empty());
        assert_eq!(registry.effects()[0].name, "Velocity set");
        let mut effect = effect(registry);
        let velocity = |message: Vec<Message>| match message[..] {
            [Message::NoteOn(_, _, velocity)] => velocity,
            _ => panic!("expected one note on"),
        };
        let note_with = |velocity| Message::NoteOn(Channel::Ch3, 60, velocity);

        assert_eq!(velocity(run(&mut effect, note_with(30))), 127);
        effect.set_param(0, 128);
        assert_eq!(velocity(run(&mut effect, note_with(30))), 64);
        effect.set_param(0, 0);
        assert_eq!(velocity(run(&mut effect, note_with(90))), 1);

        effect.set_param(1, 1);
        effect.set_param(0, 0);
        assert_eq!(velocity(run(&mut effect, note_with(100))), 37);
        effect.set_param(0, 128);
        assert_eq!(velocity(run(&mut effect, note_with(100))), 100);
        effect.set_param(0, 255);
        assert_eq!(velocity(run(&mut effect, note_with(100))), 127);
        effect.set_param(0, 0);
        assert_eq!(velocity(run(&mut effect, note_with(20))), 1);

        let off = Message::NoteOff(Channel::Ch3, 60, 40);
        assert_eq!(run(&mut effect, off.clone()), vec![off]);
        assert_eq!(run(&mut effect, note_with(0)), vec![note_with(0)]);
    }

    #[test]
    fn installed_plugins_can_be_added_to_an_instruments_chain() {
        let mut installed = PluginRegistry::new();
        installed
            .add_script("chain.lua".to_owned(), OCTAVER.to_owned())
            .unwrap();
        install(installed);
        let plugin = EffectKind::Plugin("chain.lua".to_owned());
        assert!(EffectKind::all().contains(&plugin));
        assert_eq!(plugin.name(), "Octaver");

        let mut settings = default_settings(&plugin);
        assert_eq!(settings.values, vec![12, 1, 0]);
        settings.values[0] = 5;
        let mut chain = crate::engine::effects::create_chain(&[settings]);
        let mut out = vec![];
        chain.process(note_on(60), None, &mut out);
        assert_eq!(out, vec![note_on(60), note_on(65)]);
    }

    #[test]
    fn a_script_cant_catch_its_way_out_of_the_limit() {
        let source = "plugin = { type = 'midi_effect' }\nfunction process(msg) while true do pcall(function() while true do end end) end end";
        let mut effect = effect(registry(source).0);
        assert_eq!(run(&mut effect, note_on(60)), vec![note_on(60)]);
        assert!(effect.failed());
    }
}
