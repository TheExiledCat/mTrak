use mlua::{Table, Value};

use crate::{
    engine::effects::{Param, ParamKind, ValueLabel},
    plugins::sandbox::Sandbox,
};

/// The most parameters a plugin can have, so they fit the dialog.
const MAX_PARAMS: usize = 32;
const MAX_CHOICES: usize = 256;

/// The parameters a script's `params` function lists, none if it has no such function. Each is a
/// table like `{ name = "Interval", kind = "number", min = 0, max = 24, default = 12 }`.
pub fn load(sandbox: &Sandbox) -> Result<Vec<Param>, String> {
    let globals = sandbox.lua.globals();
    let function = match globals.get::<Value>("params").map_err(|e| e.to_string())? {
        Value::Nil => return Ok(Vec::new()),
        Value::Function(function) => function,
        _ => return Err("`params` must be a function".to_owned()),
    };
    sandbox.reset_budget();
    let list: Table = function
        .call(())
        .map_err(|e| format!("`params` failed: {e}"))?;
    let mut params = Vec::new();
    for (index, entry) in list.sequence_values::<Table>().enumerate() {
        if params.len() == MAX_PARAMS {
            return Err(format!("it has more than {MAX_PARAMS} parameters"));
        }
        let number = index + 1;
        let entry = entry.map_err(|_| format!("parameter {number} isn't a table"))?;
        params.push(parse(&entry).map_err(|e| format!("parameter {number}: {e}"))?);
    }
    return Ok(params);
}

/// The key a parameter has in the `params` table a script gets: its name in lower case, with
/// anything but letters and digits turned into `_`.
pub fn key(param: &Param) -> String {
    return param
        .name
        .chars()
        .map(|c| match c.is_alphanumeric() {
            true => c.to_ascii_lowercase(),
            false => '_',
        })
        .collect();
}

fn parse(entry: &Table) -> Result<Param, String> {
    let name: String = entry
        .get("name")
        .map_err(|_| "it needs a `name`".to_owned())?;
    let kind = parse_kind(entry)?;
    let default = match (optional::<i64>(entry, "default")?, kind) {
        (Some(default), ParamKind::SignedNumber { .. }) => default.clamp(-128, 127) as i8 as u8,
        (Some(default), _) => default.clamp(0, 255) as u8,
        (None, ParamKind::Number { min, .. }) => min,
        (None, _) => 0,
    };
    return Ok(Param {
        name: leak(name),
        kind,
        default: kind.clamp(default),
        label: parse_label(entry)?,
    });
}

fn parse_kind(entry: &Table) -> Result<ParamKind, String> {
    let kind = optional::<String>(entry, "kind")?.unwrap_or_else(|| "number".to_owned());
    return Ok(match kind.as_str() {
        "number" => {
            let (min, max) = range(entry, 0, 255)?;
            ParamKind::Number {
                min: min as u8,
                max: max as u8,
            }
        }
        "signed" => {
            let (min, max) = range(entry, -128, 127)?;
            ParamKind::SignedNumber {
                min: min as i8,
                max: max as i8,
            }
        }
        "toggle" => ParamKind::Toggle,
        "pitch" => ParamKind::Pitch,
        "cc" => ParamKind::Cc,
        "choice" => {
            let choices: Table = entry
                .get("choices")
                .map_err(|_| "a choice needs a `choices` list".to_owned())?;
            let names = choices
                .sequence_values::<String>()
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| "`choices` must be a list of strings".to_owned())?;
            if !(1..=MAX_CHOICES).contains(&names.len()) {
                return Err(format!("`choices` needs 1 to {MAX_CHOICES} names"));
            }
            let names: Vec<&'static str> = names.into_iter().map(leak).collect();
            ParamKind::Choice(Box::leak(names.into_boxed_slice()))
        }
        other => return Err(format!("unknown kind `{other}`")),
    });
}

fn parse_label(entry: &Table) -> Result<ValueLabel, String> {
    let label = optional::<String>(entry, "label")?.unwrap_or_default();
    return Ok(match label.as_str() {
        "" => ValueLabel::None,
        "percent" => ValueLabel::Percent,
        "scale" => ValueLabel::Scale,
        "ticks" => ValueLabel::Ticks,
        "semitones" => ValueLabel::Semitones,
        other => return Err(format!("unknown label `{other}`")),
    });
}

/// `min` and `max` of a number, within `lowest` and `highest`.
fn range(entry: &Table, lowest: i64, highest: i64) -> Result<(i64, i64), String> {
    let min = optional::<i64>(entry, "min")?.unwrap_or(lowest);
    let max = optional::<i64>(entry, "max")?.unwrap_or(highest);
    if min < lowest || max > highest || min > max {
        return Err(format!(
            "`min` and `max` must be from {lowest} to {highest}, with min first"
        ));
    }
    return Ok((min, max));
}

fn optional<T: mlua::FromLua>(entry: &Table, key: &str) -> Result<Option<T>, String> {
    return entry
        .get::<Option<T>>(key)
        .map_err(|_| format!("`{key}` has the wrong type"));
}

/// Plugins load once and live as long as mTrak does, so what they name can be borrowed for
/// good, as the built-in effects' parameters do.
fn leak(text: String) -> &'static str {
    return Box::leak(text.into_boxed_str());
}
