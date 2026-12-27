use std::{fmt, str::FromStr};

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use strum::{Display, EnumIter, EnumString, IntoEnumIterator};

use crate::plugins;

/// What a plugin's effect is saved as: this, then the plugin's path in the plugins folder.
const PLUGIN_PREFIX: &str = "plugin:";

/// Every effect an instrument can have. Saved by name, so variants can be reordered.
#[derive(
    Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, EnumIter, Display, EnumString,
)]
pub enum BuiltinEffect {
    Eq,
    Arp,
    Harmonize,
    Lfo,
    Echo,
    Envelope,
    Swing,
    Randomize,
    Scale,
    NoteToCc,
    Probability,
}
impl BuiltinEffect {
    pub fn name(&self) -> &'static str {
        return match self {
            BuiltinEffect::Eq => "EQ",
            BuiltinEffect::Arp => "Arp",
            BuiltinEffect::Harmonize => "Chord",
            BuiltinEffect::Lfo => "LFO",
            BuiltinEffect::Echo => "Echo",
            BuiltinEffect::Envelope => "Envelope",
            BuiltinEffect::Swing => "Swing",
            BuiltinEffect::Randomize => "Randomizer",
            BuiltinEffect::Scale => "Scale",
            BuiltinEffect::NoteToCc => "Note to CC",
            BuiltinEffect::Probability => "Probability",
        };
    }
}

/// Saved as one string, the built-in effect's name or `plugin:` and the plugin's path, so
/// projects without plugins are saved the same as before.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EffectKind {
    Builtin(BuiltinEffect),
    Plugin(String),
}
impl EffectKind {
    pub fn all() -> Vec<EffectKind> {
        let builtin = BuiltinEffect::iter().map(EffectKind::Builtin);
        let plugins = plugins::registry()
            .effects()
            .iter()
            .map(|plugin| EffectKind::Plugin(plugin.id.clone()));
        return builtin.chain(plugins).collect();
    }

    pub fn name(&self) -> String {
        return match self {
            EffectKind::Builtin(kind) => kind.name().to_owned(),
            EffectKind::Plugin(id) => match plugins::registry().effect(id) {
                Some(plugin) => plugin.name.clone(),
                None => format!("Missing: {id}"),
            },
        };
    }
}
impl From<BuiltinEffect> for EffectKind {
    fn from(kind: BuiltinEffect) -> Self {
        return EffectKind::Builtin(kind);
    }
}
impl From<&EffectKind> for EffectKind {
    fn from(effect: &EffectKind) -> Self {
        return effect.clone();
    }
}
#[cfg(test)]
impl PartialEq<BuiltinEffect> for EffectKind {
    fn eq(&self, other: &BuiltinEffect) -> bool {
        return *self == EffectKind::Builtin(*other);
    }
}
impl fmt::Display for EffectKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        return match self {
            EffectKind::Builtin(kind) => write!(f, "{kind}"),
            EffectKind::Plugin(id) => write!(f, "{PLUGIN_PREFIX}{id}"),
        };
    }
}
impl FromStr for EffectKind {
    type Err = strum::ParseError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if let Some(id) = text.strip_prefix(PLUGIN_PREFIX) {
            return Ok(EffectKind::Plugin(id.to_owned()));
        }
        return Ok(EffectKind::Builtin(text.parse()?));
    }
}
impl Serialize for EffectKind {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        return serializer.collect_str(self);
    }
}
impl<'de> Deserialize<'de> for EffectKind {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        return text
            .parse()
            .map_err(|_| de::Error::custom(format!("unknown effect `{text}`")));
    }
}

/// An effect in an instrument's chain as it's saved: its kind and the value of each of its
/// parameters, in the order the effect lists them.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct EffectSettings {
    pub kind: EffectKind,
    pub values: Vec<u8>,
    pub enabled: bool,
    /// The CC that modulates each parameter, in the same order as `values`. Parameters past
    /// the end have none.
    pub param_ccs: Vec<Option<u8>>,
}
impl EffectSettings {
    pub fn new(kind: impl Into<EffectKind>, values: Vec<u8>) -> Self {
        return Self {
            kind: kind.into(),
            values,
            enabled: true,
            param_ccs: Vec::new(),
        };
    }

    pub fn param_cc(&self, param: usize) -> Option<u8> {
        return self.param_ccs.get(param).copied().flatten();
    }
}
