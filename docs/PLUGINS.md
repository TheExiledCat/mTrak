# Plugins

Plugins are Lua scripts that add to mTrak. At the moment they can add **MIDI effects**: an
effect written as a plugin shows up in the effect list next to the built-in ones, has settings
of its own in its dialog, and can be placed in an instrument's chain, switched off, moved and
saved with the project like any other.

## Where plugins go

Plugins live in the `plugins` folder of mTrak's config folder (see
[Folders](GUIDE.md#folders)). It can have subfolders, and every `.lua` file in it is a plugin.
The first time mTrak makes the folder it puts an example in it,
[`velocity_set.lua`](https://github.com/TheExiledCat/mTrak/tree/main/example_plugins), to start
from. Delete it if you don't want it, it isn't added again.

Plugins are loaded when mTrak starts, so restart it after you add or change one. A script that
can't be loaded is left out and mTrak says why in a dialog, with the plugin's path and the
line of the error.

## What a plugin is

A script says what it is with a global `plugin` table. Its `type` decides what the rest of the
script has to define, and `name` is what mTrak calls it:

```lua
plugin = { type = "midi_effect", name = "Octave doubler" }
```

Without a `name` the file's name is used. The type is the only kind there is for now,
`"midi_effect"`.

## MIDI effects

A MIDI effect defines two functions. `params` is optional.

```lua
plugin = { type = "midi_effect", name = "Octave doubler" }

function params()
  return {
    { name = "Interval", kind = "number", min = 1, max = 24, default = 12, label = "semitones" },
    { name = "Keep note", kind = "toggle", default = 1 },
  }
end

function process(msg, params, timing)
  if msg.type ~= "note_on" and msg.type ~= "note_off" then
    return msg
  end
  local doubled = { type = msg.type, channel = msg.channel,
                    note = math.min(127, msg.note + params.interval), velocity = msg.velocity }
  if params.keep_note then
    return { msg, doubled }
  end
  return doubled
end
```

### `params()`

Returns a list of the effect's settings, shown in its dialog in this order. mTrak calls it once,
when it loads the script. Every setting has a `name` and a `kind`; the rest depends on the kind:

| `kind`     | Value                                              | Other fields                          |
| ---------- | -------------------------------------------------- | ------------------------------------- |
| `"number"` | A number from `min` to `max`. This is the default kind | `min` (0), `max` (255)            |
| `"signed"` | A number from `min` to `max`, which can be negative | `min` (-128), `max` (127)            |
| `"toggle"` | `true` or `false` in the script                    |                                       |
| `"choice"` | The position in `choices`, from 0                  | `choices`, a list of names            |
| `"pitch"`  | A note, shown as a note name, 0 to 127             |                                       |
| `"cc"`     | A CC number, shown with its name, 0 to 127         |                                       |

Every kind also takes a `default` (the lowest value for a number, 0 for the others) and a
`label` that says what a number stands for next to it: `"percent"`, `"scale"`, `"ticks"` or
`"semitones"`, as in the built-in effects. An effect can have 32 settings at most.

Like the settings of the built-in effects, they can follow a CC so pattern commands change
them, see [EFFECTS.md](EFFECTS.md#modulation).

### `process(msg, params, timing)`

Called for every MIDI message on the instrument's channel, notes played by the pattern and
notes played live, after the previous effect in the chain and before the next one.

- `msg` is the message, a table described below.
- `params` has the current value of each setting, under its name in lower case with every
  character that isn't a letter or digit turned into `_`: `Keep note` is `params.keep_note`.
  Toggles are `true` or `false` and everything else is a number.
- `timing` is `nil` when the song isn't playing, for example for notes you play live. While it
  plays it's a table with `pulse`: the pulses since the pattern's first row, 24 per beat.

What `process` returns is what goes on to the next effect:

- the message, to let it through, changed or not,
- a list of messages, `{ msg, other }`, to send several,
- nothing (or an empty list, or `false`) to drop it.

Messages that scripts don't get, like SysEx and the system messages, go through without
calling `process`.

### Messages

A message is a table with a `type`, the `channel` from 1 to 16 and the fields of its type:

| `type`               | Fields                                   | Values                          |
| -------------------- | ---------------------------------------- | ------------------------------- |
| `"note_on"`          | `note`, `velocity`                       | 0 to 127                        |
| `"note_off"`         | `note`, `velocity`                       | 0 to 127                        |
| `"cc"`               | `cc`, `value`                            | 0 to 127                        |
| `"program_change"`   | `program`                                | 0 to 127                        |
| `"pitch_bend"`       | `value`                                  | 0 to 16383, 8192 is the middle  |
| `"channel_pressure"` | `pressure`                               | 0 to 127                        |
| `"poly_pressure"`    | `note`, `pressure`                       | 0 to 127                        |

Numbers you return are rounded and kept within their range. A message needs its `type`, its
`channel` and all the fields of its type, so the easiest way to change one is to change the
table you were given and return it.

If you send a `note_on`, send its `note_off` too, also when `params` have changed in between.
A note that's only ever started hangs. Keep that in mind if you drop or change notes, and keep
a list of what you've started if you need one.

## What a script can do

Scripts are Lua 5.4 with the base functions, `table`, `string`, `math` and `utf8`. They can't
reach files, the OS or other scripts: there is no `io`, `os`, `require`, `load` or `print`.
Every use of a plugin on an instrument has its own copy of the script, so global variables are
that effect's own memory and can keep state between messages.

Plugins run on the thread that keeps time, so they're held to limits:

- a call of `process` that runs about 200 000 instructions without returning, e.g. a loop that
  never ends, is stopped,
- a script can use 16 MB of memory.

## When a plugin fails

If `process` raises an error, returns something that isn't a message or breaks a limit, mTrak
shows the error in a dialog and from then on that effect lets everything through as if it was
switched off. Fix the script and restart mTrak to use it again.

## Plugins in projects

A project saves which plugin an effect is by the script's path in the plugins folder, such as
`drums/octaver.lua`, along with the effect's settings. Moving or renaming a script makes
projects that use it lose it. A project that uses a plugin you don't have still opens: the
effect is listed as `Missing: path`, lets everything through, and keeps its settings, so it
works again once the script is back in place. Projects that use plugins can't be opened by
versions of mTrak before plugins existed.
