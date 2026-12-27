# Changelog

## v0.11.0 - 2026-12-27

### Added

- **Lua plugins.** Write your own MIDI effects and drop them in the `plugins` folder of mTrak's
  config folder. They're loaded at startup and show up in the `Add effect` list next to the
  built-in ones, with their own settings, which can follow CCs like any other effect's. An
  example, `velocity_set.lua`, is put in the folder when mTrak creates it. See
  [PLUGINS.md](PLUGINS.md).
- **MIDI learn.** In an effect's `CC mapping` dialog, move to a setting and press `L`, then
  move a knob or fader on your MIDI controller: the setting follows that CC. Press `L` again
  or close the dialog to cancel.
- **Track names.** `Alt+Shift+T` names the track under the cursor, shown above it as `Kick 01`.
  Every pattern shares the names. They're hidden when track numbers are turned off.
- **Longer patterns.** A pattern can have up to `1000` (hex) rows, up from `100`. `Alt+=`
  doubles the length and `Alt+-` halves it. Row numbers keep two digits and start over at `00`
  after `FF`. The `D` command (pattern break) still only reaches rows up to `FF`.

### Changed

- The project file version is now 7. Older projects open as before, but once saved by this
  version they can't be opened by older versions of mTrak.

## v0.10.0 - 2026-12-14

### Added

- **A track count per pattern, 1 to 16.** Patterns still start with 8 tracks. `Alt+>` adds a
  track to the open pattern and `Alt+<` removes the last one, notes included (undo brings them
  back). The count shows as `TRK` in the pattern info and in the header above the row numbers,
  in hex or decimal like the row numbers. A new pattern starts with the track count of the
  pattern you were on.
- **Scrolling track view.** The pattern editor shows as many tracks as fit the terminal and
  scrolls with the cursor when they don't all fit. `Alt+/` jumps between the first and last
  tracks, and `Alt+Q`-`I` jump to the first eight tracks on screen.
- **Chord mode.** `Alt+Shift+C` turns it on and off, shown as `CHRD MODE` in the status bar.
  While it's on, every note you enter, from the keyboard or a MIDI controller, also moves the
  cursor one track to the right, wrapping from the last track to the first, on top of the line
  add. Set the line add to 0 to put a chord on one row. Held keys are ignored in chord mode, so
  holding a key doesn't fill the row.
- **Docs.** The README is split into an install guide, a user guide and the roadmap in `docs/`,
  and the user guide now ships in the release zips.

### Changed

- Projects can hold patterns with other track counts than 8. They load as before in this
  version, but older versions of mTrak refuse a project that has one.
- The labels in the status bar (play mode, rec, lock) now always have a space between them.

### Fixed

- Removing a track while a note is sounding on it now ends the note instead of leaving it
  hanging.

## v0.9.0 - 2026-11-09

### Added

- **MIDI file export.** `Alt+M` writes the song to a `.mid` file to take into a DAW. It's the
  song as it plays from its first sequence position, with every command, effect, transpose and
  volume applied, and it ends where the song length in the Info dialog does. Each instrument
  that plays something gets its own track, starting with its bank and program, and the
  song's tempo changes are kept.
- **Program change and bank select per instrument.** The instrument dialog (`Ctrl+R`) has
  `Program`, `Bank MSB` and `Bank LSB`. They're sent as bank select (CC 0 and 32) and a program
  change when you change them, when a project loads, when the MIDI output connects and every
  time playback starts, so a project always plays on the right patches. Leave one at `Off` to
  not send it.
- **FT2's pitch commands**, played as pitch bends within the instrument's bend range (see
  [docs/COMMANDS.md](docs/COMMANDS.md)):
  - `0xy` arpeggio: a `0` with a value steps through the note, `x` and `y` semitones up.
  - `1xx` and `2xx` portamento up and down, in 1/16 semitones a tick.
  - `3xx` tone portamento: bends the playing note to the cell's note instead of playing it.
    `E3y` glissando makes it move in whole semitones.
  - `4xy` vibrato, with `E4y` choosing sine, ramp or square.
  - `E1y` and `E2y` fine portamento.
  - A new note on the track starts unbent, and the bends start from wherever `P` or `I` left
    the channel.
- **Chords.** `Qxy` plays the note with notes `x` and `y` semitones up, all at once: `Q47` is a
  major chord. `Xxy` plays chord `x` from a table of 16 (triads, 6ths, 7ths, add9s and more)
  and strums its notes `y` ticks apart.
  ```
  C-4|1|--|Q37   C, D# and G
  C-4|1|--|X92   C major 7, strummed 2 ticks apart
  ```
- **More commands:** `E6y` pattern loop (`E60` marks the start, `E6y` goes back `y` times),
  `8xx` panning on CC 10, and `Zxx` filter cutoff, which sends CC 74 and selects it like `W`
  does the mod wheel.
- **Linear fill.** In edit mode, `Alt+F` ramps the volumes between the nearest ones above and
  below the cursor in a straight line. On the command column it ramps the values between two of
  the same command, e.g. `M00` and `M80`.
- **Keybindings for terminals that take keys.** The
  [keybinds](https://github.com/TheExiledCat/mTrak/tree/main/keybinds) folder has premade
  overrides for Windows Terminal, GNOME Terminal, Konsole, macOS Terminal, tmux and VS Code,
  moving the actions whose keys those terminals keep for themselves.
- Changing the octave with `F1`-`F8` shows it in the notification line.

### Changed

- The Commands screen (`/`) splits the slides into slides to a target (`V`, `J`, `U`, `N`) and
  FT2's slides that move a step every tick, and lists the `X` chord table.
- The pattern info in the header lines up its values and keys, and shows `ADD` when collapsed
  too.
- Projects are saved as file version 6, which adds each instrument's bank and program. Projects
  from older versions open as before, but v0.8.0 can't open projects saved by this version.
- Building from source needs Rust 1.88 or newer.

## v0.8.0 - 2026-10-31

### Added

- **Live recording.** Turn on record mode with `Esc` and start the song or pattern: notes you
  play on the keyboard or a MIDI controller are written into the cursor's track on the row
  closest to when you played them. A note that lands on the next row isn't played twice when
  playback reaches it.
- **Block loop.** `Ctrl+B` loops the rows of the marked block (`-- LOOP BLCK --`); a bracket
  next to the line numbers shows which rows. Press `Ctrl+B` again to let the pattern play on
  past them.
- **Metronome** (`Ctrl+G` in the util list): clicks on every beat, with an accent on the first
  beat of each bar. Choose when it plays (off, while recording or always), which channels it
  clicks on, the notes and velocities of the accent and the other beats, and how many beats a
  bar has. Its settings are saved with the project.
- **Song commands** (see [docs/COMMANDS.md](docs/COMMANDS.md)):
  - `Bxx` jumps to sequence position `xx`, `Dxx` breaks to row `xx` of the next position, and
    both together go to that row of that position.
  - `EEx` holds a row `x` rows longer without replaying its notes.
  - `EF0` stops playback once its row has played, which is how a song ends now that playback
    always loops.
  - `Gxx` sets the global velocity, `Hxy` slides it up by `x` or down by `y` every tick, and
    `Cxx` scales the velocity of every note on its track.
  - The Info dialog's song length follows jumps, breaks, delays and stops.
- **New instrument effects** (see [docs/EFFECTS.md](docs/EFFECTS.md)):
  - **Swing** delays every second line of a 1/4 to 1/32 grid, from straight at 50% to a
    triplet shuffle at about 67%, with an accent for the notes on or off the beat.
  - **Randomizer** moves each note's velocity, pitch or octave by a random amount up or down,
    with a chance.
  - **Scale** keeps notes in one of 13 scales on any root, with a transpose first; notes
    halfway between two scale notes go down, up or either, or are dropped.
  - **Note to CC** sends a CC, pitch bend, aftertouch or program change from each note's pitch
    or velocity, with or without the note.
  - **Probability** plays each note with a chance, or with its velocity as the chance, rolled
    per note or per chord.
- **Echo dry/wet**: fade out the repeats below 50% or the note itself above it. Existing
  projects keep their sound.
- **Rowfall**, a falling block game under `Alt+N` (listed in the util panel). It takes over the
  screen while mTrak keeps playing; `Esc` or `Alt+N` goes back and the game waits. It has a
  hold piece (`Space`), three previews, squares made of four whole pieces for bonus points,
  and a top 10 leaderboard kept in `leaderboard.toml` in the config folder.
- Themes have seven new colors for Rowfall's pieces, `piece_i` to `piece_l`, set in every
  bundled theme. Bundled themes you already have keep their old file: delete it and restart
  mTrak to get the new one.

### Changed

- **Playback always loops.** Enter plays the song (`-- PLAY SONG --`) and `Ctrl+Space` the
  pattern (`-- PLAY PTN --`), both on repeat; the one-shot `REC SONG` and `REC PTN` modes are
  gone. Use `EF0` to end a song.
- **Dropdowns** in dialogs change in place with `Up`/`Down`, and `PgUp`/`PgDn` move a page, or
  an octave in note lists. `Space` opens the whole list, which now has a scrollbar; `Esc`
  closes it without changing anything. `X` ticks items in dropdowns with checkboxes, like the
  metronome's channels.
- CC settings, like an instrument's default CC or an LFO's CC, are dropdowns of named CCs.
- `PgUp`/`PgDn` change number fields in bigger steps.
- The play pattern key works while a dialog is open.
- The project file format is now version 5. Projects from v0.6.0 on still open, and are
  upgraded when saved.

### Fixed

- Dropdown arrows showed as `?` in ASCII mode.

## v0.7.1 - 2026-10-29

### Added

- **Remap** (`Ctrl+K` in the util list) moves notes to another instrument or pitch, in the
  marked block (or the cell under the cursor), the track, the pattern or the whole song. One
  `Ctrl+Z` undoes it, even across the whole song.
  - **Instruments:** gives every cell of one instrument another instrument number, e.g. after
    moving a synth to another MIDI channel. Tick `Copy their settings` to also give the new
    instrument the old one's name, volume, bend range, default CC, transpose and effects; the
    old instrument gets the new one's settings in return.
  - **Pitches:** plays every note of one pitch at another, for one instrument or all of them,
    e.g. to move a drum to another key on a drum kit.
- **Info** (`Ctrl+F` in the util list) shows the project's name, which you can edit there, its
  file and size on disk, its tempo, how long the song plays (following `F` tempo changes), and
  how many patterns, notes, note offs, commands, instruments and effects it uses.

## v0.7.0 - 2026-10-29

### Added

- **Live MIDI effects on every instrument.** Press `Ctrl+R` for the active instrument's dialog
  and choose `Effects` to build a chain of effects that change its notes on the way out, both
  the pattern's and the ones you play live. Notes go through the chain from the top down, and
  effects can be added, removed, moved (`Shift+Up`/`Shift+Down`) and turned off (`X`) while the
  song plays without cutting off what the others are playing. The effects are saved with the
  project. See [docs/EFFECTS.md](docs/EFFECTS.md).
  - **Arp:** plays a held note as a looping sequence of up to 8 steps, with a rate in ticks
    and a gate that overlaps or separates the notes.
  - **Chord:** plays each note as a chord of up to 7 intervals, with inversions and a legato
    that spaces the chord's notes out.
  - **EQ:** makes notes louder or quieter by pitch in three bands, and fades out notes past a
    high and low pass.
  - **LFO:** moves the velocity, the pitch bend or a CC in a sine, triangle, saw, square or
    random wave, following the pattern or restarting with every note.
  - **Envelope:** moves the pitch bend or a CC with an attack, decay, sustain and release
    started by the notes, restarting from rest or continuing from where it is.
  - **Echo:** repeats every note at a rate, each repeat quieter than the one before by the
    feedback, until it fades out.
- **Effect settings can be changed by pattern commands.** In an effect's settings, `CC mapping`
  lets any setting follow a CC. Sending that CC on the instrument's channel, with `M`, a `V` or
  `J` slide, `W`, or an LFO or Envelope above it in the chain, changes the setting instead of
  reaching the synth:

  ```
  ---|1|--|S14   select CC 20, which the Echo's feedback follows
  ---|1|--|V00   slide the feedback from nothing ...
  ---|1|--|MFF   ... to full
  ```

  Settings go back to what the dialog shows when playback stops.
- **Soft thru.** Tick `Soft thru` in the MIDI dialog (`Ctrl+O`) to also play the MIDI input's
  CCs, pitch bend, aftertouch and program changes on the active instrument, like its notes. They
  go through its effects, so a knob on a controller can drive a mapped effect setting. It's
  saved as `soft_thru` in `config.toml`. See [docs/SYNC.md](docs/SYNC.md).
- **Hex or decimal in dialogs.** Untick `Values are hex` in the Config dialog (`hex_values` in
  `config.toml`) to show and type the numbers in dialogs in decimal.
- **Value ranges in dialogs.** Tick `Show value ranges` in the Config dialog
  (`show_value_ranges`) to show each number's range after its name, e.g. `Volume (00-FF)`. It's
  off by default.
- **Numbers say what they mean.** Fields show what their value stands for after it: a CC's name
  in the MIDI spec (`4A Cutoff`), a percentage (`80` is `50%`), a note length for ticks (`06` is
  `1/16`, `08` is `1/8T`) or an interval for semitones (`07` is `5th`, `-0C` is `-oct`).
- **Typing numbers in dropdowns.** Typing a number of two digits or more now picks that option,
  in hex or decimal as `Values are hex` says.
- **The effect list's keys can be rebound** on the keybindings screen (`?`) and in
  `keybinds.toml`, like every other key.

### Changed

- **`Esc` no longer undoes changes in the instrument and Global dialogs.** Changes are made as
  you go, and `Esc` closes these dialogs like `Enter`, as it does the new effect dialogs.
- **Projects saved with v0.6.0 open in this version**, upgraded to the new file format with an
  empty effect chain on every instrument. Projects saved with this version can't be opened by
  v0.6.0. The new format is in [docs/FILE_FORMAT.md](docs/FILE_FORMAT.md).
- **The pattern's effect column is now called the command column**, and effect commands are
  now playback commands, in the shortcuts screen, the commands list (`/`) and
  [docs/COMMANDS.md](docs/COMMANDS.md), so they aren't confused with the instrument effects.
  The commands themselves haven't changed.

## v0.6.0 - 2026-10-27

### Added

- **Projects keep opening in later versions.** From this version on, each project file records
  its format version, and when the format changes, newer versions of mTrak upgrade older
  projects as they open them.
- **The project file format is documented** in [docs/FILE_FORMAT.md](docs/FILE_FORMAT.md), for
  reading or writing projects from other programs. Projects are
  [MessagePack](https://msgpack.org) with named fields, and each pattern's notes are packed into
  bytes, so an empty cell takes one byte.

### Changed

- **Projects saved with v0.5.0 or earlier can't be opened.** The project file format changed to
  MessagePack. Opening an older project says it was made with an older mTrak.

## v0.5.0 - 2026-10-27

### Changed

- **Projects saved with v0.4.3 or earlier can't be opened.** The project file format changed.
  Opening an older project now says it was made with an older mTrak instead of showing a
  read error. Until v1.0.0 mTrak only opens projects saved with the same version.
- **Project files now start with their format version and size.** mTrak reads the version
  before anything else. This lays the groundwork for opening projects from older versions,
  planned for v1.0.0. A damaged or cut-short file is reported as cut short.
- **Uses less memory.** The pattern editor keeps only the open pattern's notes as display
  text instead of every pattern's, and playback shares the patterns with the editor instead
  of keeping its own copy. This matters most in large projects.
- **The pattern editor and header do less work each frame.** The pattern's rows are no longer
  copied on every redraw, and the mTrak title in the header is drawn once instead of every
  frame.

## v0.4.3 - 2026-10-26

### Added

- **Rebindable keys:** on the keybindings screen (`?`), select an action, press `Space`, then
  press the key you want for it (`Esc` keeps the old one). If the key already does something
  else, a warning lists what, and you can bind it anyway. `Del` puts back an action's default
  keys, and `Reset all keys` below the list puts back every default. Keys can also be set in
  `keybinds.toml` in the config folder, which lists every action with its keys: change a line
  to rebind it, e.g. `global.save = "^W"`, or delete it to go back to the default. The piano
  keys, `F1`-`F8`, the hex digits in the pattern, `Alt+Q`-`I` and `Alt+1`-`9` can't be rebound
  yet. See [docs/CONFIG.md](docs/CONFIG.md#keybindings).
- **`I` Interval command:** bends the channel's pitch by whole semitones, worked out from the
  instrument's bend range: `I80` is no bend, `I83` is 3 semitones up and `I7D` 3 down. Handy
  for repitching chopped drum samples. Bends past the bend range stop at a full bend. See
  [docs/COMMANDS.md](docs/COMMANDS.md).
- **Clear by instrument:** the Clear dialog (`Alt+Z`) has an `Instrument` choice, so only the
  cells of one instrument are cleared. It starts on `All`.
- **`line_numbers = "none"`:** hides the row numbers in the pattern editor and gives their
  space to the tracks. Also in the Config dialog.
- **Pick dropdown options by number:** while a dropdown is open, a hex digit picks the option
  at that position, counting from 0, so `5` in the Clear dialog's instrument list picks
  instrument 5.
- **Open config folder:** a button in the Config dialog (`Ctrl+P`) that opens the config folder
  in your file manager.

### Changed

- **The Global (`Ctrl+E`) and Instrument (`Ctrl+R`) dialogs apply changes as you make them,**
  so you can hear them while the song plays. `Esc` puts back the old values, and a project
  that was saved isn't left marked as changed.
- The bend range in the Instrument dialog now takes effect: the new `I` command uses it.
- The keybindings screen lists every action on its own line, with the selected one
  highlighted.
- Projects saved with v0.4.2 open in v0.4.3.

### Fixed

- Typing a note over one that's already there now gives it the current instrument, like a new
  note, instead of keeping the old note's instrument.

## v0.4.2 - 2026-10-26

### Added

- **Theme editor in the Config dialog (`Ctrl+P`):** pick one of the theme's colors with
  `Color`, then change it with the red, green and blue values below it (`Up`/`Down` by 1,
  `Left`/`Right` by 16) or by typing a hex value like `#49688C`. Every change previews straight
  away. `Reset color` and `Reset all` put back the theme's own colors, and `Save theme as` saves
  them under a name. Editing a built-in theme saves it as `custom` unless you name it something
  else.
- **Themes folder:** themes are files in a `themes` folder in the config folder, and every one
  of them can be picked in the Config dialog, with `theme = "dracula"` in `config.toml` or with
  `--color dracula` (`--theme` works too). The example themes are put there for you, and any
  that are missing come back on the next start.
- **Accent color:** a new `accent` theme color for text that stands out: every 4th row number,
  the logo, the channel numbers and the section titles in the help. Each example theme has its
  own; the built-in themes keep white.
- **Pattern editor settings**, in the Config dialog and `config.toml`:
  - `line_numbers`: show the row numbers on the `left`, `right` or `both` sides.
  - `hex_line_numbers`: turn off for decimal row numbers, `00` to `99` and round again, so they
    stay two digits.
  - `show_dashes`: turn off to leave empty instrument and volume columns blank
    (`---| |  |000`).
  - `track_numbers`: turn off to hide the track header and gain two rows.
- **Default MIDI ports:** `Default MIDI in` and `Default MIDI out` in the Config dialog
  (`midi_input` and `midi_output` in `config.toml`). A project that doesn't name its own ports
  connects to these. A default port that isn't plugged in stays in the list as
  `(not connected)`, so it isn't lost when you confirm the dialog.
- **ASCII mode and the update check** can now be set in the Config dialog and `config.toml`
  (`ascii_mode`, `update_check`). `--ascii-mode` and `--no-update-check` still override them
  for one session.
- [docs/CONFIG.md](docs/CONFIG.md) explains every setting and theme color, and is included in
  the release zip.

### Changed

- **The Config dialog previews everything live** and shows the settings in use, including
  command line options. `Esc` puts back what was there. With `Save to config.toml` unticked,
  all the settings are kept for this session only, not just the theme.
- **`theme.toml` is replaced by the themes folder.** An existing `theme.toml` is moved to
  `themes/custom.toml` on startup, so `theme = "custom"` and `--color custom` keep working.
  mTrak no longer creates a default theme file.
- Themes have eleven colors now. A theme file without `accent` takes it from its `base`.
- The example themes describe what each color is used for in a comment above it.
- `config.toml` takes `true` and `false` without quotes.
- Projects saved with v0.4.1 open in v0.4.2.

### Fixed

- After opening a project, the Config dialog showed the theme as `auto` instead of the theme
  in use.

## v0.4.1 - 2026-10-25

### Added

- **Custom themes:** start with `--color custom`, or pick `custom` as your theme, to use the
  colors in `theme.toml` in the config folder. A theme is ten colors, written as hex
  (`"#49688C"`) or ANSI color names (`"DarkGray"`), and the file mTrak creates lists each one
  with what it colors. Colors you leave out come from the palette named by `base` (`"ft2"` or
  `"ansi16"`), so a theme can change just a few. See the Configuration section of the README.
- **Example themes:** the `example_themes` folder has ports of Catppuccin (Latte and Mocha),
  Dracula, Gruvbox Dark, Nord, One Dark, Solarized Dark and Tokyo Night. Copy one to
  `theme.toml` to use it.
- **config.toml:** a settings file in the config folder, for settings that aren't part of a
  project. For now it holds `theme`, the theme to open with: `auto` (picked from what the
  terminal supports, as before), `mono`, `ansi16`, `full` or `custom`. `--color` still
  overrides it for one session.
- **Config dialog (`Ctrl+P`):** pick a theme and it's used straight away. Leave
  `Save to config.toml` ticked to keep it for next time, or untick it to try a theme for this
  session only.
- **Extend (`Ctrl+X`):** collapses the header to four rows, leaving more room for the pattern.
  It keeps the sequence list and its keys, the pattern number and length, and the instruments
  (in two columns, a page at a time). The octave, global velocity and transpose, the timer and
  notifications move into the header's bottom border. The channel grid, MIDI monitor and
  tempo panel are hidden, but their keys keep working. Press `Ctrl+X` again to bring the full
  header back.
- `config.toml` and `theme.toml` are created with their defaults on startup when they're
  missing, so deleting one resets it. An error in either file is shown with its line number,
  and mTrak starts with the defaults.

### Changed

- **The pattern editor is narrower:** the empty column after each track is gone and
  neighbouring tracks share one border, so each track is two columns narrower and you can
  zoom in further before tracks get cut off.
- **The tracks are centered** on screen, with the row numbers to their left.
- The `Ctrl+O` entry in the Util list is now called `Midi` and opens the `MIDI` dialog, the
  same ports and clock settings as before. `Config` is now the new settings dialog
  (`Ctrl+P`). `About` moved to the bottom of the list.
- Panel titles, the current sequence position, the selected file in the file browser and the
  instrument list now follow the theme. In the color themes the selected file uses the grey
  selection bar.
- In the 16-color theme, unavailable key hints (like Undo with nothing to undo) are now dark
  grey, key and label both, so it's clearer they can't be used.
- Projects saved with v0.4.0 open in v0.4.1.

## v0.4.0 - 2026-10-25

### Added

- **MIDI clock sync:** pick a port as `Clock SRC` in the Config dialog (`Ctrl+O`) to follow
  another device's clock. mTrak plays one tick per clock pulse and follows its Start, Stop,
  Continue and song position, and the header shows `SYN` with the measured tempo instead of
  `BPM`. If the clock goes quiet for two beats, playback stops. Your own play and stop keys
  still work while synced, at the last measured tempo. Notes and clock can come in on the same
  port or on two different ones. Details in [docs/SYNC.md](docs/SYNC.md).
- **Panic button (`~`):** stops playback and sends all notes off, all sound off and reset
  controllers on every channel, at any time.
- **Transpose:** a global transpose in the Global dialog (`Ctrl+E`) and a transpose per
  instrument in the Instrument dialog, from `-80` to `+7F` semitones. The status line shows
  the global one as `GLB TRSP`. Notes transposed outside MIDI's range don't play.
- **Default CC per instrument:** set in the Instrument dialog. CC commands on a track without
  an `S` change the instrument's default CC instead of CC 0.
- **New commands** (see [docs/COMMANDS.md](docs/COMMANDS.md)):
  - `Wxx` Mod wheel: sends CC 1 and selects it, so a following `V` glides the mod wheel.
  - `E9x` Retrig note: replays the note every `x` ticks within its row, like FT2's `E9x`.
- **Jumping during playback, as in FT2:** while a pattern plays, changing the pattern carries
  playback on in the new one from the next row. While the song plays, moving through the
  sequence list jumps playback to that position.
- **Number fields** in dialogs (velocity, volume, transpose, default CC, bend range): type hex
  digits over the value or step it with Up and Down. Arrows next to it show which way it can
  still move.
- **About dialog** (`Ctrl+T`).
- Typing a volume on a note replays the note at the new velocity, so you can hear it.
- Pasting a pattern that's shorter than the current one asks whether to trim the pattern to the
  copy's length or keep its length.

### Changed

- **Projects saved with v0.3.0 can't be opened in v0.4.0.**
- **Command letters follow FastTracker 2** where FT2 has the same command, and move off
  letters FT2 uses for something else:

  | Command               | v0.3.0       | v0.4.0       |
  |-----------------------|--------------|--------------|
  | Change CC             | `C`          | `M`          |
  | CC slide              | `G`          | `V`          |
  | CC and velocity slide | `H`          | `J`          |
  | Velocity slide        | `V`          | `U`          |
  | End slide             | `E`          | `N`          |
  | Aftertouch            | `A`          | `T`          |
  | Pitch bend            | `W`          | `P`          |
  | Note delay            | `D1x`        | `EDx`        |
  | Early note delay      | `D0x`        | `E8x`        |
  | Note cut              | `33x`        | `ECx`        |
  | Legato                | `30x`, `31x` | `L0x`, `L1x` |

- **`R` is now Retrig and works like FT2's multi retrig:** the interval carries on across
  rows, an `x` or `y` of `0` reuses the track's last value, a volume on the cell plays every
  repeat at that volume, and without a note it repeats the track's last note.
- **The speed sets how many rows play per beat**, as in FT2: a tick is one MIDI clock pulse,
  so `F03` or SPD 3 plays twice as fast. The speed is now one setting for the whole song (`SPD`
  in the header) instead of per pattern; use `Fxx` to change it partway through.
- Moving through the sequence list switches the editor to that position's pattern, and adding
  a position (`Ctrl+N`) copies the selected position's pattern.
- Dialogs open with nothing focused; Tab goes through the fields and back to none. Text fields
  and the Keybindings and Commands screens still open ready to use.
- Dropdowns in dialogs show only the chosen option until focused, then open their list on top.
  The focused field's label is highlighted.
- Clear and Shrink also work during playback.
- The GLB Velocity dialog is now called Global.

## v0.3.0 - 2026-10-19

### Added

Five new effect commands. Several of them work in ticks: each row is split into as many ticks
as the speed (6 by default). Full details and examples are in
[docs/COMMANDS.md](docs/COMMANDS.md).

- **`Y` Probability:** the note plays `xx` times out of 256, so `Y80` plays about half the
  time. `Y00` never plays and `YFF` always does. A note off with `Y` is also only sent when
  the roll succeeds.
- **`D` Note delay:** moves the note off its row.
  - `D1y` starts it `y` ticks into its row, e.g. `C-4|1|--|D13` starts halfway through the
    row at speed 6.
  - `D0y` starts it `y` ticks *before* its row, during the row before.
  - Note offs can be moved too.
- **`R` Roll:** `Rxy` plays the note, then again every `y` ticks until the row ends. `x`
  changes the velocity of each repeat, using FastTracker 2's multi retrig table (e.g. `R92`
  gets louder by 2 per hit, `R52` quieter by 32).
- **`3` Legato:** glides into the note from the track's previous note. The new note starts
  before the old one is released, so a synth in mono/legato mode with portamento switched on
  glides between them.
  - `30y` starts the note `y` ticks before its row.
  - `31y` starts it on its row and keeps the previous note sounding `y` more ticks.
- **`33y` Note cut:** releases the track's note on tick `y` of the row. `330` releases it
  straight away. On a cell with no note, it cuts the note that's already playing.

### Changed

- The commands screen (`/`) lists each form of a command on its own row, e.g. `F00` and `Fxx`,
  or `30y`, `31y` and `33y`.
- Projects saved with v0.2.0 open in v0.3.0; the project file format didn't change.

## v0.2.0 - 2026-10-19

### Added

- Commands screen: press `/` to see every pattern command with a one line description of
  what it does. `/` is shown in the footer next to `?`. For examples and the details of
  slides, see [docs/COMMANDS.md](docs/COMMANDS.md).
- Clear part of a pattern: press `Alt+Z` to open the Clear dialog. Pick what to clear:
  - **Selection:** `Block` (the marked block, or the cell under the cursor if nothing is
    marked), `Track` (the current track) or `Pattern` (the whole pattern).
  - **Target:** `All`, `Note` (the note and its instrument), `Vel` (the volume column) or
    `Cmd` (the command column).

  Clearing can be undone with `Ctrl+Z`. It only works while playback is stopped; during
  playback mTrak shows "CANT CLR".
- Release downloads now include `COMMANDS.md` next to the mTrak program.

### Changed

- Changing the pattern at a song position (`Alt+,` / `Alt+.`) now also shows that pattern
  in the pattern editor.
- The keys in the list at the top right are lined up in one column.
- Projects saved with v0.1.9 open in v0.2.0; the project file format didn't change.

## v0.1.9 - 2026-10-15

### Added

- Open projects from inside mTrak: press `Alt+O` to open the file browser on your projects
  folder (or the folder of the current project), pick a `.mtrak` file and press `Enter`.
  You no longer have to start mTrak from the command line to open a project.
  - `Enter` opens the highlighted file, or the file you selected with `Space`.
  - If the current project has unsaved changes, mTrak asks before discarding them.
  - Playback stops and the project opens fresh, the same as starting mTrak with it: the
    cursor goes back to the start of the song, undo history is cleared, and the octave, line
    add, active instrument and copy/paste clipboard go back to their defaults.
  - The MIDI input and output saved in the project are reconnected.
  - If the file can't be opened (for example a project saved with another version of
    mTrak), an error is shown and the current project stays open.

### Changed

- Projects saved with v0.1.8 open in v0.1.9; the project file format didn't change.

## v0.1.8 - 2026-10-14

### Added

- MIDI input: connect a MIDI keyboard or controller and play notes with it, like with the
  computer keyboard. Pick the device under **MIDI input** in the Config dialog; mTrak
  remembers it in the project and reconnects when you open the project again.
  - In edit mode, each note you play is written on the cursor row with the active
    instrument, and the cursor moves down by the line add. Outside edit mode, notes are
    just played.
  - Notes keep sounding for as long as you hold the key and stop when you let go.
  - **Record Velocity** (in the Config dialog) writes how hard you played each note into the
    volume column. With it off, the volume column is left as it is and notes play at full
    velocity.
  - Starting and stopping playback from a controller isn't supported yet.
- The MIDI input and MIDI output lists in the Config dialog both start with a **(none)**
  entry, so you can disconnect a port without unplugging anything.

### Changed

- **Projects saved with v0.1.7 or earlier can't be opened.** The project file format changed
  to store the MIDI input settings; until v1.0.0 mTrak only opens projects saved with the
  same version.
- Transposing a single note now plays it back at its own volume instead of always at full
  velocity. A note with volume `00` stays silent.

## v0.1.7 - 2026-10-13

### Added

- Undo and redo: `Ctrl+Z` undoes the last edit and `Ctrl+Y` redoes it. This covers everything
  you do in the pattern editor (entering notes, instruments, volumes and effects, note offs,
  inserting and deleting rows or events, cutting and pasting tracks, patterns and blocks,
  transposing), changing a pattern's speed or length, shrinking and expanding patterns,
  editing the sequence and changing the BPM. Up to 256 steps are kept.
  - Undo and redo take you to what changed: the pattern editor switches to the edited
    pattern and moves the cursor to the edited cell. After a block edit, the cursor is only
    moved if it's outside the edited area. While the editor follows playback, the edit is
    still undone but the cursor stays with the playing row.
  - Undo and Redo show in the key hints at the bottom of the screen, greyed out when there's
    nothing to undo or redo.
  - Undoing back to the point where you last saved counts as saved again, so quitting won't
    warn about unsaved progress.
- Row lock: `Ctrl+L` stops the cursor following the playing row, so you can edit a pattern
  while it plays, which is handy for loops. Turning it on also turns on edit mode, and the
  top of the pattern editor shows `-- LOCK --`. When the playing pattern is the one on screen,
  the playing row is highlighted separately from the cursor row. During row lock, `Space`
  toggles edit mode instead of stopping playback, and `Esc` stops playback.

### Changed

- **Projects saved with v0.1.6 or earlier can't be opened.** The project file format changed;
  until v1.0.0 mTrak only opens projects saved with the same version.
- Shrinking a pattern no longer asks for confirmation, since it can now be undone.
- If you installed mTrak with `cargo install`, the package is now called `mtrak` instead of
  `m_trak`. Run `cargo uninstall m_trak` before installing this version, otherwise cargo
  refuses to install because the `mtrak` binary already exists.

## v0.1.6 - 2026-10-13

### Changed

- Updating on Windows works differently, to make antivirus software less likely to flag
  mTrak as a trojan. The new version is now written straight into the folder mTrak lives in:
  the old `mtrak.exe` is renamed to `mtrak.old.exe` and removed the next time you start mTrak.
  Nothing is written to the temp folder and no helper process is started anymore.
- mTrak is now released under the MIT license.

## v0.1.5 - 2026-10-12

### Added

- The bottom-right corner of the screen shows which version of mTrak you're running, e.g.
  `mTrak v0.1.5`, next to the key hints.

## v0.1.4 - 2026-10-12

### Changed

- The download is about 3.5 MB smaller: the Linux binary is now around 1.6 MB instead of
  5.2 MB. The updater was rewritten to use far fewer libraries and the system's own TLS
  (OpenSSL 3 on Linux, the built-in TLS on macOS and Windows).
- The update download now shows a simple `Downloading...  42%` line.

### Fixed

- On macOS, updating could fail or write the new binary to the wrong place when mTrak was
  started through a relative symlink. The updater now always replaces the real binary behind
  any symlinks and leaves the links alone.

## v0.1.3 - 2026-10-12

### Added

- Automatic updates. When mTrak starts it checks GitHub for a newer release and, if there is
  one for your platform, asks `A new version of mTrak is available: v0.1.3 -> vX.Y.Z. Update
  now? [y/n]`. Answering `y` downloads the new version and replaces the installed `mtrak`;
  start mTrak again afterwards to use it. Answering `n` starts mTrak as usual.
  - If you're offline or the check fails, mTrak just starts.
  - The check is skipped when mTrak isn't run from a terminal.
  - Start with `--no-update-check` to skip it altogether.
  - This release is the first with the updater, so updating to it from an earlier version
    still has to be done by hand.

### Changed

- A sequence entry can now repeat its pattern at most 8 times.

## v0.1.2 - 2026-10-12

### Added

- Shrink and expand patterns, as in FT2. `Alt+-` (SRNK) halves the current pattern by
  removing every odd row, and `Alt+=` (EXPD) doubles it by inserting an empty row after every
  row. Both are shown as buttons in the pattern panel of the header.
  - Shrinking can't be undone, so it asks for confirmation first, and it only works while
    playback is stopped.
  - Expanding works on patterns up to `80` rows long; a `80`-row pattern expands to the full
    `100` rows.
- Transpose notes up or down a semitone, for the current instrument or for all instruments:

  | Area    | Current instrument (down / up) | All instruments (down / up)   |
  |---------|--------------------------------|-------------------------------|
  | Track   | `Alt+G` / `Alt+H`              | `Alt+Shift+G` / `Alt+Shift+H` |
  | Pattern | `Alt+J` / `Alt+K`              | `Alt+Shift+J` / `Alt+Shift+K` |
  | Block   | `Alt+L` / `Alt+;`              | `Alt+Shift+L` / `Alt+:`       |

  With no block marked, the block keys transpose just the note under the cursor and play
  it, so you can tune a single note by ear. Notes stop at `C-0` and `G-9`.
- A play timer under the sequence list shows how long playback has been running
  (`hh:mm:ss`), as in FT2.
- Unsaved work protection: the Save key hint shows `*Save` while the project has unsaved
  changes, and quitting with unsaved changes asks for confirmation first.

### Changed

- Patterns can now be up to `100` (256) rows long, numbered `00`–`FF` like in FT2. Before,
  the maximum was `FF` (255) rows.
- Notifications at the bottom of the Util panel (like `PTN COPY` or `SAVED`) now disappear
  after 5 seconds.
- The instrument list only scrolls when it doesn't fit in the window, and then follows the
  selected instrument. On small terminals it used to show only the first instruments.

### Known issues

- Projects saved with an earlier version that contain a pattern of `FB`–`FF` (251–255) rows
  can't be opened. Projects with shorter patterns open normally.

## v0.1.1 - 2026-10-11

### Changed

- Cut track is now `Shift+F6` and cut pattern is `Ctrl+F6` (they were `Shift+F3` and
  `Ctrl+F3`). Copy (`F4`) and paste (`F5`) keys are unchanged.
- Copy, cut and paste now confirm what they did (e.g. `TRCK CUT`, `PTN PASTE`,
  `BLCK COPY`) at the bottom of the Util panel in the header.

### Fixed

- Cutting a track or pattern did nothing. Most terminals send `Shift+F3` and `Ctrl+F3` in a
  form that is read as a cursor position report instead of a key press, so the keys never
  reached mTrak. They've moved to `F6` (see above).

## v0.1.0 - 2026-10-11

### Added

- Copy, cut and paste in the pattern editor, with FT2's keys for tracks and patterns. These
  work in and out of edit mode, and during playback:
  - Track: `Shift+F3` cut, `Shift+F4` copy, `Shift+F5` paste into the track under the cursor.
  - Pattern: `Ctrl+F3` cut, `Ctrl+F4` copy, `Ctrl+F5` paste over the current pattern.
  - Block: press `Alt+B` to drop a mark at the cursor, then move the cursor to stretch a
    highlighted block from the mark. `Alt+X` cuts it, `Alt+C` copies it, and `Alt+V` pastes
    it with its top-left corner at the cursor. Press `Alt+B` again to clear the mark.
- Pasting a pattern into a shorter one asks whether to lengthen the pattern to fit, cut the
  paste off at the end of the pattern, or cancel.
- A keybindings screen: press `?` to see every key in mTrak, grouped by section (pattern
  editor, edit mode, sequence, pattern, channels, instruments, file browser, dialogs). Scroll
  with `↑`/`↓`, `PgUp`/`PgDn` and `Home`/`End`; `Esc` closes it.
- MIDI clock: tick "Send MIDI clock" in the Config dialog (`Ctrl+O`) to send clock (24 pulses
  per quarter note) to your MIDI output while playing, following the song's tempo, including
  tempo commands. Clock messages aren't shown in the MIDI events panel.
- Projects remember their MIDI output. When you open a project, mTrak reconnects to the
  device it was saved with if it's connected, and leaves the output unset if it isn't.

### Changed

- The footer only shows the main keys now: `?` for the keybindings screen, edit, record,
  note off, delete and insert (in edit mode), save and quit. Everything else is on the `?`
  screen.
- Project files made by earlier versions can't be opened, because the file format changed
  (mTrak shows an error and starts an empty project instead). Until v1.0.0 the format may
  change between releases.
- Smaller download: unused dependencies were removed.

### Fixed

- mTrak no longer fails on startup with a missing music folder error on systems where
  `XDG_MUSIC_DIR` isn't set (common on WSL and minimal Linux installs). It now uses
  `~/Music/mtrak`.
- The pattern-length-down key hint read "LEN UP" instead of "LEN DN".

### Known issues

- Projects can only be opened from the command line (`mtrak song.mtrak`), not from inside
  mTrak yet.
- Long error messages are cut off in the warning dialog.

## v0.0.2 - 2026-10-11

### Added

- Saving projects. `Ctrl+S` opens a file browser the first time; after that, or when you
  started mTrak with a project file, it saves straight to the same file.
- Save As with `Alt+S`, which always opens the file browser so you can save a copy somewhere
  else. On macOS this needs your terminal's "Use Option as Meta key" setting.
- File browser: move with `↑`/`↓`, press `Space` to enter a folder or select a file, and
  `Enter` to save. With a file selected, `Enter` overwrites it; otherwise it asks for a name
  and extension and saves a new file in the current folder. `Ctrl+N` creates a folder and
  `Esc` cancels. Only folders and `.mtrak` files are listed.
- mTrak creates a projects folder (`mtrak` in your music folder, e.g. `~/Music/mtrak`) and a
  config folder on startup. See the Config section of the README for the paths on each
  platform.
- Starting mTrak with a project path that doesn't exist yet (`mtrak new-song.mtrak`) starts an
  empty project that `Ctrl+S` saves to that path.
- Errors such as a file that can't be written or a missing MIDI system are shown in a warning
  dialog instead of crashing mTrak.
- Key hints in dialogs and the file browser scroll when they don't fit, like the main footer.
- On macOS, key hints show `⌃` and `⌥` for Control and Option.

### Changed

- `--color 16` is now `--color ansi16`.
- macOS terminals without truecolor support, such as Terminal.app, now get the 16-color theme
  instead of the monochrome one.
- Opening a file that isn't an mTrak project, is damaged, or was made by a newer mTrak now
  shows an error and starts an empty project instead of crashing.

### Fixed

- The "GLB Velocity" key hint was misspelled.
- Building from source works again on Rust 1.85.

### Known issues

- Projects can only be opened from the command line (`mtrak song.mtrak`), not from inside
  mTrak yet.
- Long error messages are cut off in the warning dialog.
