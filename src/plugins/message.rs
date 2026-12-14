use midi::{Channel, Message};
use mlua::{Lua, Table};
use num::FromPrimitive;

use crate::data::midi::{BEND_MAX, CC_MAX, PITCH_MAX};

/// A message as a script sees it, or `None` for the ones scripts don't get (system messages,
/// SysEx and RPN or NRPN), which go straight through. Channels are 1 to 16.
pub fn to_table(lua: &Lua, message: &Message) -> mlua::Result<Option<Table>> {
    let (kind, channel, fields): (&str, &Channel, Vec<(&str, u16)>) = match message {
        Message::NoteOn(ch, note, velocity) => (
            "note_on",
            ch,
            vec![("note", *note as u16), ("velocity", *velocity as u16)],
        ),
        Message::NoteOff(ch, note, velocity) => (
            "note_off",
            ch,
            vec![("note", *note as u16), ("velocity", *velocity as u16)],
        ),
        Message::ControlChange(ch, cc, value) => {
            ("cc", ch, vec![("cc", *cc as u16), ("value", *value as u16)])
        }
        Message::ProgramChange(ch, program) => {
            ("program_change", ch, vec![("program", *program as u16)])
        }
        Message::PitchBend(ch, value) => ("pitch_bend", ch, vec![("value", *value)]),
        Message::ChannelPressure(ch, pressure) => {
            ("channel_pressure", ch, vec![("pressure", *pressure as u16)])
        }
        Message::PolyphonicPressure(ch, note, pressure) => (
            "poly_pressure",
            ch,
            vec![("note", *note as u16), ("pressure", *pressure as u16)],
        ),
        _ => return Ok(None),
    };
    let table = lua.create_table()?;
    table.set("type", kind)?;
    table.set("channel", *channel as u8 + 1)?;
    for (key, value) in fields {
        table.set(key, value)?;
    }
    return Ok(Some(table));
}

/// The message a script returned. Numbers are rounded and kept within their range.
pub fn from_table(table: &Table) -> mlua::Result<Message> {
    let kind: String = table.get("type").map_err(|_| invalid("needs a `type`"))?;
    let channel = number(table, "channel", 1, 16)? as u8 - 1;
    let channel = Channel::from_u8(channel).unwrap_or(Channel::Ch1);
    let pitch = |key| number(table, key, 0, PITCH_MAX as u16).map(|n| n as u8);
    let data = |key| number(table, key, 0, CC_MAX as u16).map(|n| n as u8);
    return Ok(match kind.as_str() {
        "note_on" => Message::NoteOn(channel, pitch("note")?, data("velocity")?),
        "note_off" => Message::NoteOff(channel, pitch("note")?, data("velocity")?),
        "cc" => Message::ControlChange(channel, data("cc")?, data("value")?),
        "program_change" => Message::ProgramChange(channel, data("program")?),
        "pitch_bend" => Message::PitchBend(channel, number(table, "value", 0, BEND_MAX)?),
        "channel_pressure" => Message::ChannelPressure(channel, data("pressure")?),
        "poly_pressure" => Message::PolyphonicPressure(channel, pitch("note")?, data("pressure")?),
        other => return Err(invalid(&format!("has an unknown type `{other}`"))),
    });
}

fn number(table: &Table, key: &str, min: u16, max: u16) -> mlua::Result<u16> {
    let value: f64 = table
        .get(key)
        .map_err(|_| invalid(&format!("needs a number `{key}`")))?;
    return Ok((value.round() as i64).clamp(min as i64, max as i64) as u16);
}

fn invalid(what: &str) -> mlua::Error {
    return mlua::Error::runtime(format!("a message returned by `process` {what}"));
}
