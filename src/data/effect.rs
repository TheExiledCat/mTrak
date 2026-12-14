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
pub enum EffectKind {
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
impl EffectKind {
    pub fn name(&self) -> &'static str {
        return match self {
            EffectKind::Eq => "EQ",
            EffectKind::Arp => "Arp",
            EffectKind::Harmonize => "Chord",
            EffectKind::Lfo => "LFO",
            EffectKind::Echo => "Echo",
            EffectKind::Envelope => "Envelope",
            EffectKind::Swing => "Swing",
            EffectKind::Randomize => "Randomizer",
            EffectKind::Scale => "Scale",
            EffectKind::NoteToCc => "Note to CC",
            EffectKind::Probability => "Probability",
        };
    }
}

/// What an effect in an instrument's chain is: one of the built-in effects, or a plugin from the
/// plugins folder, which can have any parameters. It's saved as one string, the built-in
/// effect's name or `plugin:` and the plugin's path, so projects without plugins are saved as
/// before.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EffectType {
    Builtin(EffectKind),
    Plugin(String),
}
impl EffectType {
    /// Every effect that can be added: the built-in ones, then the loaded plugins.
    pub fn all() -> Vec<EffectType> {
        let builtin = EffectKind::iter().map(EffectType::Builtin);
        let plugins = plugins::registry()
            .effects()
            .iter()
            .map(|plugin| EffectType::Plugin(plugin.id.clone()));
        return builtin.chain(plugins).collect();
    }

    pub fn name(&self) -> String {
        return match self {
            EffectType::Builtin(kind) => kind.name().to_owned(),
            EffectType::Plugin(id) => match plugins::registry().effect(id) {
                Some(plugin) => plugin.name.clone(),
                None => format!("Missing: {id}"),
            },
        };
    }
}
impl From<EffectKind> for EffectType {
    fn from(kind: EffectKind) -> Self {
        return EffectType::Builtin(kind);
    }
}
impl From<&EffectType> for EffectType {
    fn from(effect: &EffectType) -> Self {
        return effect.clone();
    }
}
#[cfg(test)]
impl PartialEq<EffectKind> for EffectType {
    fn eq(&self, other: &EffectKind) -> bool {
        return *self == EffectType::Builtin(*other);
    }
}
impl fmt::Display for EffectType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        return match self {
            EffectType::Builtin(kind) => write!(f, "{kind}"),
            EffectType::Plugin(id) => write!(f, "{PLUGIN_PREFIX}{id}"),
        };
    }
}
impl FromStr for EffectType {
    type Err = strum::ParseError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if let Some(id) = text.strip_prefix(PLUGIN_PREFIX) {
            return Ok(EffectType::Plugin(id.to_owned()));
        }
        return Ok(EffectType::Builtin(text.parse()?));
    }
}
impl Serialize for EffectType {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        return serializer.collect_str(self);
    }
}
impl<'de> Deserialize<'de> for EffectType {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        return text
            .parse()
            .map_err(|_| de::Error::custom(format!("unknown effect `{text}`")));
    }
}

/// An effect in an instrument's chain as it's saved: its type and the value of each of its
/// parameters, in the order the effect lists them.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct EffectSettings {
    pub kind: EffectType,
    pub values: Vec<u8>,
    pub enabled: bool,
    /// The CC that modulates each parameter, in the same order as `values`. Parameters past
    /// the end have none.
    pub param_ccs: Vec<Option<u8>>,
}
impl EffectSettings {
    pub fn new(kind: impl Into<EffectType>, values: Vec<u8>) -> Self {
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
