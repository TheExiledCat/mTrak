use std::{iter::repeat_n, ops::Range};

use ratatui::{
    buffer::Buffer,
    crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    layout::{Constraint, Layout, Rect},
    style::Style,
    symbols::line,
    text::{Line, Span},
    widgets::{Block, Borders, Padding, Paragraph, Widget},
};

use crate::{
    data::{
        commands::Command,
        config::LineNumbers,
        midi::{MIDI_CHANNEL_MAX, VELOCITY_MAX, VOLUME_MAX},
        note::{Note, NoteKind, NotePitch},
        pattern::{self, ClearOption, ClearTarget, PatternId, Remap, RemapScope},
    },
    engine::engine::{PlayMode, velocity},
    error::{MTrakError, Result},
    tui::{
        app::{AppState, CursorJump, TrackCache, column_index_to_note_string_index},
        constants::{self, NOTE_OFF_KEY},
        framework::{
            dialog::{Dialog, Label, Select, TextPrompt},
            keymap::{
                ALT_SYMBOL, ASCII_ALT_SYMBOL, Action, HelpSection, Key, KeyActions, KeyHint,
                Keymap, snake_case,
            },
            widget::MtrakWidget,
        },
        glyphs,
    },
    util::strings::split_keep_delim,
};

const TRACK_PADDING_TOP: u16 = 1;
/// The track header and the padding below it.
const TRACK_HEADER_HEIGHT: u16 = 1 + TRACK_PADDING_TOP;

/// How far below the top of the tracks the rows start.
fn rows_top_offset(state: &AppState) -> u16 {
    return if state.config.track_numbers {
        TRACK_HEADER_HEIGHT
    } else {
        0
    };
}

/// A row number as the settings show it: two hex digits, or decimal ones that start over at
/// 100.
fn line_number(state: &AppState, row: u16) -> String {
    return if state.config.hex_line_numbers {
        format!("{row:02X}")
    } else {
        format!("{:02}", row % 100)
    };
}

fn line_numbers_width(state: &AppState, row_count: u16) -> u16 {
    return if state.config.hex_line_numbers && row_count > 0x100 {
        3
    } else {
        2
    };
}

/// A cell's text with the dashes of an empty instrument and volume blanked out.
fn without_dashes(cell: &str) -> String {
    return cell
        .split('|')
        .enumerate()
        .map(|(column, text)| match (column, text) {
            (1, "-") => " ",
            (2, "--") => "  ",
            _ => text,
        })
        .collect::<Vec<&str>>()
        .join("|");
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TimelineAction {
    RowUp,
    RowDown,
    PrevTrack,
    NextTrack,
    /// Jumps between the first and last tracks when the terminal can't show them all.
    TogglePage,
    PrevColumn,
    NextColumn,
    ToggleEdit,
    ToggleRecord,
    Jump16Down,
    Jump16Up,
    JumpToFirstRow,
    JumpToLastRow,
    /// FT2's F9..F12: jump to one of the fixed rows in `JUMP_ROWS`.
    JumpToMarker(u8),
    NoteOff,
    /// Clears the volume when the cursor is on the volume column, otherwise the note.
    DeleteAtCursor,
    DeleteAll,
    /// Clears the volume and command. Named after the old name of the command column, as
    /// action names are the ids in keybinds.toml.
    DeleteVolumeAndEffect,
    /// Clears the command, see `DeleteVolumeAndEffect` for the name.
    DeleteEffect,
    /// Removes the event above the cursor, pulling the rest of the track up.
    DeletePreviousNote,
    /// Removes the row above the cursor, pulling every track up.
    DeletePreviousLine,
    /// Pushes the track down from the cursor, leaving an empty event.
    InsertNote,
    /// Pushes every track down from the cursor, leaving an empty row.
    InsertLine,
    CutTrack,
    CopyTrack,
    PasteTrack,
    CutPattern,
    CopyPattern,
    PastePattern,
    ToggleBlockMark,
    CutBlock,
    CopyBlock,
    PasteBlock,

    Transpose {
        area: TransposeArea,
        all_instruments: bool,
        delta: i8,
    },

    RowLock,
    /// Entering a note moves the cursor one track to the right as well as down by the line add.
    ChordMode,
    RenameTrack,
    LoopBlock,
    /// Command values on the command column, volumes anywhere else.
    Fill,
}

impl Action for TimelineAction {
    fn id(self) -> String {
        return match self {
            TimelineAction::JumpToMarker(marker) => format!("jump_to_marker_{}", marker + 1),
            TimelineAction::Transpose {
                area,
                all_instruments,
                delta,
            } => {
                let area = format!("{area:?}").to_lowercase();
                let all = if all_instruments {
                    "_all_instruments"
                } else {
                    ""
                };
                let direction = if delta < 0 { "down" } else { "up" };
                format!("transpose_{area}{all}_{direction}")
            }
            _ => snake_case(&format!("{self:?}")),
        };
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TransposeArea {
    Track,
    Pattern,
    Block,
}

/// Rows F9..F12 jump to, as in FT2. Clamped to the last row for shorter patterns.
const JUMP_ROWS: [u16; 4] = [0, 16, 32, 48];

/// Cursor movement shared by both modes. As in FT2, left/right move between columns and
/// run over into the neighbouring track, while Tab/Shift+Tab move a whole track.
fn movement_keys(keymap: Keymap<TimelineAction>) -> Keymap<TimelineAction> {
    use TimelineAction::*;
    let keymap = keymap
        .bind(Key::plain(KeyCode::Up), RowUp, "ROW")
        .bind(Key::plain(KeyCode::Down), RowDown, "ROW")
        .bind(Key::plain(KeyCode::Left), PrevColumn, "COL")
        .bind(Key::plain(KeyCode::Right), NextColumn, "COL")
        .bind(Key::plain(KeyCode::Tab), NextTrack, "TRCK")
        .bind(Key::alt('/'), TogglePage, "PAGE")
        .bind(
            Key::new(KeyCode::Tab, KeyModifiers::SHIFT),
            PrevTrack,
            "TRCK",
        )
        .bind(
            Key::plain(KeyCode::PageUp),
            Jump16Up,
            glyphs::pick("±16", "+-16"),
        )
        .bind(
            Key::plain(KeyCode::PageDown),
            Jump16Down,
            glyphs::pick("±16", "+-16"),
        )
        .bind(Key::plain(KeyCode::Home), JumpToFirstRow, "Top")
        .bind(Key::plain(KeyCode::End), JumpToLastRow, "End");
    return (0..JUMP_ROWS.len() as u8).fold(keymap, |keymap, i| {
        keymap.bind(Key::plain(KeyCode::F(9 + i)), JumpToMarker(i), "JMP")
    });
}

const TRANSPOSE_KEYS: [(TransposeArea, bool, char, char); 6] = [
    (TransposeArea::Track, false, 'g', 'h'),
    (TransposeArea::Pattern, false, 'j', 'k'),
    (TransposeArea::Block, false, 'l', ';'),
    (TransposeArea::Track, true, 'G', 'H'),
    (TransposeArea::Pattern, true, 'J', 'K'),
    (TransposeArea::Block, true, 'L', ':'),
];

fn transpose_keys(keymap: Keymap<TimelineAction>) -> Keymap<TimelineAction> {
    return TRANSPOSE_KEYS
        .iter()
        .fold(keymap, |keymap, &(area, all_instruments, down, up)| {
            let transpose = |delta| TimelineAction::Transpose {
                area,
                all_instruments,
                delta,
            };
            keymap
                .bind(Key::alt(down), transpose(-1), "Transpose down")
                .bind(Key::alt(up), transpose(1), "Transpose up")
        });
}
fn clipboard_keys(keymap: Keymap<TimelineAction>) -> Keymap<TimelineAction> {
    use TimelineAction::*;
    return keymap
        .bind(
            Key::new(KeyCode::Char('b'), KeyModifiers::ALT),
            ToggleBlockMark,
            "Mark",
        )
        .bind(
            Key::new(KeyCode::F(4), KeyModifiers::SHIFT),
            CopyTrack,
            "Copy",
        )
        .bind(
            Key::new(KeyCode::F(4), KeyModifiers::CONTROL),
            CopyPattern,
            "Copy",
        )
        .bind(
            Key::new(KeyCode::Char('c'), KeyModifiers::ALT),
            CopyBlock,
            "Copy",
        )
        .bind(
            Key::new(KeyCode::F(6), KeyModifiers::SHIFT),
            CutTrack,
            "Cut",
        )
        .bind(
            Key::new(KeyCode::F(6), KeyModifiers::CONTROL),
            CutPattern,
            "Cut",
        )
        .bind(
            Key::new(KeyCode::Char('x'), KeyModifiers::ALT),
            CutBlock,
            "Cut",
        )
        .bind(
            Key::new(KeyCode::F(5), KeyModifiers::SHIFT),
            PasteTrack,
            "Paste",
        )
        .bind(
            Key::new(KeyCode::F(5), KeyModifiers::CONTROL),
            PastePattern,
            "Paste",
        )
        .bind(
            Key::new(KeyCode::Char('v'), KeyModifiers::ALT),
            PasteBlock,
            "Paste",
        );
}

fn normal_keymap() -> Keymap<TimelineAction> {
    use TimelineAction::*;
    return transpose_keys(clipboard_keys(movement_keys(
        Keymap::new("pattern")
            .bind(Key::char(' '), ToggleEdit, "Edit")
            .bind(Key::ctrl('l'), RowLock, "Lock")
            .bind(Key::alt('C'), ChordMode, "Chord")
            .bind(Key::alt('T'), RenameTrack, "Name")
            .bind(Key::ctrl('b'), LoopBlock, "Loop")
            .bind(Key::plain(KeyCode::Esc), ToggleRecord, "Rec")
            .bind(Key::char(NOTE_OFF_KEY), NoteOff, "Off"),
    )));
}

fn edit_keymap() -> Keymap<TimelineAction> {
    use TimelineAction::*;
    return transpose_keys(clipboard_keys(movement_keys(
        Keymap::new("pattern")
            .bind(Key::char(' '), ToggleEdit, "Edit")
            .bind(Key::ctrl('l'), RowLock, "Lock")
            .bind(Key::alt('C'), ChordMode, "Chord")
            .bind(Key::alt('T'), RenameTrack, "Name")
            .bind(Key::ctrl('b'), LoopBlock, "Loop")
            .bind(Key::plain(KeyCode::Esc), ToggleRecord, "Rec")
            .bind(Key::char(NOTE_OFF_KEY), NoteOff, "Off")
            .bind(Key::plain(KeyCode::Delete), DeleteAtCursor, "Del")
            .bind(Key::plain(KeyCode::Backspace), DeletePreviousNote, "Del")
            .bind(
                Key::new(KeyCode::Delete, KeyModifiers::SHIFT),
                DeleteAll,
                "Del",
            )
            .bind(
                Key::new(KeyCode::Backspace, KeyModifiers::ALT),
                DeletePreviousLine,
                "Del",
            )
            .bind(
                Key::new(KeyCode::Delete, KeyModifiers::CONTROL),
                DeleteVolumeAndEffect,
                "Del",
            )
            .bind(
                Key::new(KeyCode::Delete, KeyModifiers::ALT),
                DeleteEffect,
                "Del",
            )
            .bind(Key::alt('f'), Fill, "Fill")
            .bind(Key::plain(KeyCode::Insert), InsertNote, "Ins")
            .bind(
                Key::new(KeyCode::Insert, KeyModifiers::ALT),
                InsertLine,
                "Ins",
            ),
    )));
}

/// Asks whether a pasted pattern of another length changes this one's length.
fn open_paste_length_dialog(state: &mut AppState, row_count: u16, copied_length: u16) {
    let (text, options) = if copied_length > row_count {
        (
            format!(
                "The copied pattern is {:02X} rows longer than this one.",
                copied_length - row_count
            ),
            vec![
                format!("Resize pattern to {:02X} rows", copied_length),
                format!("Truncate to {:02X} rows", row_count),
                "Cancel".to_owned(),
            ],
        )
    } else {
        (
            format!(
                "The copied pattern is {:02X} rows shorter than this one.",
                row_count - copied_length
            ),
            vec![
                format!("Trim pattern to {:02X} rows", copied_length),
                format!("Keep {:02X} rows, clearing the rest", row_count),
                "Cancel".to_owned(),
            ],
        )
    };
    let mut dialog = Dialog::new("Paste pattern").with(Label::new(text));
    let action = dialog.add_field(Select::new(options));
    let dialog = dialog
        .focus_first()
        .width(60)
        .on_submit(move |state, result| {
            let set_length = match *result.get(action) {
                0 => true,
                1 => false,
                _ => return Ok(()),
            };
            state.edit_pattern(|buffers, pattern| {
                if set_length {
                    pattern.set_length(copied_length);
                }
                buffers.paste_pattern_keeping_length(pattern);
            });
            state.notify("PTN PASTE");
            return Ok(());
        });
    state.open_dialog(dialog);
}

fn open_rename_track_dialog(state: &mut AppState, track: u8) {
    let mut dialog = Dialog::new(format!("Track {:02}", track + 1));
    let current = &state.project().track_names[track as usize];
    let name = dialog.add_field(TextPrompt::new("Name").initial(current));
    let dialog = dialog.focus_first().on_submit(move |state, result| {
        let text: &String = result.get(name);
        state.set_track_name(track, text);
        return Ok(());
    });
    state.open_dialog(dialog);
}

fn rows_from(state: &AppState, track: u8, width: u8, row: u16) -> pattern::Block {
    return pattern::Block {
        track,
        width,
        row,
        height: state.active_pattern().row_count() - row,
    };
}

fn all_tracks_from(state: &AppState, row: u16) -> pattern::Block {
    return rows_from(state, 0, state.active_pattern().track_count, row);
}

/// The track an Alt+letter press jumps to, if it is one of `TRACK_JUMP_KEYS`.
fn track_jump(key: &KeyEvent) -> Option<u8> {
    if key.modifiers != KeyModifiers::ALT {
        return None;
    }
    let KeyCode::Char(c) = key.code else {
        return None;
    };
    return Some(constants::TRACK_JUMP_KEYS.iter().position(|&k| k == c)? as u8);
}

/// The first track to draw: `start`, moved just far enough to keep the cursor in view.
fn window_start(track_count: u8, capacity: u8, cursor: u8, start: u8) -> u8 {
    let capacity = capacity.clamp(1, track_count.max(1));
    let start = start.min(track_count.saturating_sub(capacity));
    if cursor < start {
        return cursor;
    }
    if cursor >= start + capacity {
        return cursor + 1 - capacity;
    }
    return start;
}

fn wrap_step(index: u16, step: i32, count: u16) -> u16 {
    if count == 0 {
        return 0;
    }
    return (index as i32 + step).rem_euclid(count as i32) as u16;
}

/// Index of the line the selected row is pinned to in a view `height` rows tall.
/// For even heights this is the upper of the two middle lines, so the pattern start line
/// above it and the rows below it split the view evenly.
fn middle_line(height: u16) -> usize {
    return (height.saturating_sub(1) / 2) as usize;
}

/// The rows that fit on screen with `selected` in the middle of a view `height` rows tall.
/// Only these are drawn, as patterns can be thousands of rows long.
fn rows_on_screen(selected: u16, row_count: u16, height: u16) -> Range<u16> {
    let middle = middle_line(height) as u16;
    let first = selected.saturating_sub(middle);
    let end = selected.saturating_add(height - middle).min(row_count);
    return first..end.max(first);
}

/// Lays out the lines of `rows_on_screen` so line `selected` sits in the middle. The first rows
/// get blank lines above them to reach it, which keeps the highlight fixed while the rows
/// scroll past.
fn scrolled_to_middle<'a>(lines: Vec<Line<'a>>, selected: u16, height: u16) -> Paragraph<'a> {
    let blank = middle_line(height).saturating_sub(selected as usize);
    let padded: Vec<Line> = repeat_n(Line::default(), blank).chain(lines).collect();
    return Paragraph::new(padded);
}
#[derive(PartialEq)]
enum TimelineColumnLocation {
    Note,
    Instrument,
    Volume,
    Command,
}
impl TimelineColumnLocation {
    pub fn from_column_index(index: u8) -> Self {
        match index {
            0 => TimelineColumnLocation::Note,
            1 => TimelineColumnLocation::Instrument,
            2 | 3 => TimelineColumnLocation::Volume,
            4..=6 => TimelineColumnLocation::Command,
            _ => panic!(),
        }
    }
}
pub struct TimeLineView {
    /// the active pattern's cells as text, so rendering doesn't format every note each frame
    track_cache: TrackCache,
    row_index: u16,
    column_index: u8,
    track_index: u8,
    /// The first track on screen and how many fit, as of the last render.
    view_start: u8,
    capacity: u8,
    is_editing: bool,
    block_anchor: Option<(PatternId, u8, u16)>,
    normal_keys: Keymap<TimelineAction>,
    edit_keys: Keymap<TimelineAction>,
    row_lock: bool,
    chord_mode: bool,
}
impl TimeLineView {
    pub fn new() -> Self {
        return Self {
            track_cache: TrackCache::new(),
            row_index: 0,
            track_index: 0,
            view_start: 0,
            capacity: constants::MAX_TRACKS,
            column_index: 0,
            is_editing: false,
            block_anchor: None,
            normal_keys: normal_keymap(),
            edit_keys: edit_keymap(),
            row_lock: false,
            chord_mode: false,
        };
    }

    fn jump_to(&mut self, jump: CursorJump) {
        let block = jump.block;
        self.row_index = self
            .row_index
            .clamp(block.row, block.row + block.height.saturating_sub(1));
        self.track_index = self
            .track_index
            .clamp(block.track, block.track + block.width.saturating_sub(1));
        if let Some(column) = jump.column
            && TimelineColumnLocation::from_column_index(self.column_index)
                != TimelineColumnLocation::from_column_index(column)
        {
            self.column_index = column;
        }
    }

    fn transpose(
        &mut self,
        state: &mut AppState,
        area: TransposeArea,
        all_instruments: bool,
        delta: i8,
    ) {
        let pattern = state.active_pattern();
        let marked_block = self.marked_block(state);
        let cell_only = matches!(area, TransposeArea::Block) && marked_block.is_none();
        let block = match area {
            TransposeArea::Track => pattern.track_block(self.track_index),
            TransposeArea::Pattern => pattern.block(),
            TransposeArea::Block => marked_block.unwrap_or(self.cursor_block()),
        };
        let instrument = (!all_instruments).then_some(state.active_instrument);
        state.edit_block(block, |_, pattern| {
            pattern.transpose(block, instrument, delta)
        });
        if cell_only {
            self.play_cell(state, instrument);
        }
    }
    fn play_cell(&self, state: &AppState, instrument: Option<u8>) {
        let track = self.track_index as usize;
        let cell = state
            .active_pattern()
            .get_event(self.row_index as usize, track);
        if let Some(Note {
            kind: NoteKind::On(pitch),
            instrument_id: Some(channel),
            velocity: volume,
            ..
        }) = cell
            && instrument.is_none_or(|i| i == *channel)
            && let Some(velocity) = velocity(*volume, None)
        {
            state.engine.play_note(track, *channel, *pitch, velocity);
        }
    }

    fn handle_midi_input(&mut self, state: &mut AppState, midi_input: Vec<midi::Message>) {
        for message in midi_input {
            match message {
                midi::Message::NoteOn(_, note, vel) if vel > 0 => {
                    let vel = if state.project().record_input_velocity {
                        Some(vel)
                    } else {
                        None
                    };
                    state.play_note(
                        self.track_index as usize,
                        state.active_instrument,
                        NotePitch::new(note),
                        vel.unwrap_or(VELOCITY_MAX),
                    );
                    if state.is_live_recording() {
                        state.record_note(self.track_index as usize, NotePitch::new(note), vel);
                    } else if self.is_editing {
                        state.enter_note(
                            state.active_instrument,
                            self.track_index as usize,
                            self.row_index as usize,
                            NotePitch::new(note),
                            vel,
                        );
                        self.advance_after_note(state);
                    }
                }
                midi::Message::NoteOff(_, note, _) | midi::Message::NoteOn(_, note, 0) => {
                    state
                        .engine
                        .release_pitch(self.track_index as usize, NotePitch::new(note));
                }
                message => state.play_thru(message),
            }
        }
    }
}
impl KeyActions for TimeLineView {
    type Action = TimelineAction;

    fn keymap(&self) -> &Keymap<TimelineAction> {
        if self.is_editing {
            return &self.edit_keys;
        }
        return &self.normal_keys;
    }

    fn perform(&mut self, action: TimelineAction, state: &mut AppState) -> Result<()> {
        match action {
            TimelineAction::RowUp => {
                let row_count = state.active_pattern().row_count();
                self.row_index = wrap_step(self.row_index, -1, row_count);
            }
            TimelineAction::RowDown => {
                let row_count = state.active_pattern().row_count();
                self.row_index = wrap_step(self.row_index, 1, row_count);
            }
            TimelineAction::PrevTrack => {
                let count = state.active_pattern().track_count;
                self.track_index = wrap_step(self.track_index.into(), -1, count.into()) as u8;
                self.column_index = 0;
            }
            TimelineAction::NextTrack => {
                let count = state.active_pattern().track_count;
                self.track_index = wrap_step(self.track_index.into(), 1, count.into()) as u8;
                self.column_index = 0;
            }
            TimelineAction::TogglePage => {
                let count = state.active_pattern().track_count;
                let capacity = self.capacity.min(count);
                if capacity < count {
                    let offset = self.track_index.saturating_sub(self.view_start);
                    self.view_start = if self.view_start == 0 {
                        count - capacity
                    } else {
                        0
                    };
                    self.track_index = (self.view_start + offset).min(count - 1);
                } else {
                    state.notify(format!("{count} TRACKS"));
                }
            }
            TimelineAction::PrevColumn => {
                if self.column_index > 0 {
                    self.column_index -= 1;
                } else {
                    let count = state.active_pattern().track_count;
                    self.track_index = wrap_step(self.track_index.into(), -1, count.into()) as u8;
                    self.column_index = constants::TRACK_COLUMN_COUNT - 1;
                }
            }
            TimelineAction::NextColumn => {
                if self.column_index + 1 < constants::TRACK_COLUMN_COUNT {
                    self.column_index += 1;
                } else {
                    let count = state.active_pattern().track_count;
                    self.track_index = wrap_step(self.track_index.into(), 1, count.into()) as u8;
                    self.column_index = 0;
                }
            }
            TimelineAction::ToggleEdit => {
                if self.row_lock || state.engine.status().play_mode() == PlayMode::Paused {
                    self.is_editing = !self.is_editing;
                } else {
                    state.engine.stop();
                }
            }
            TimelineAction::ToggleRecord => {
                if self.row_lock && state.engine.status().play_mode() != PlayMode::Paused {
                    state.engine.stop();
                } else {
                    state.toggle_recording();
                }
            }
            TimelineAction::Jump16Down => {
                let last_row = state.active_pattern().last_row();
                self.row_index = self.row_index.saturating_add(16).min(last_row);
            }
            TimelineAction::Jump16Up => {
                self.row_index = self.row_index.saturating_sub(16);
            }
            TimelineAction::JumpToFirstRow => {
                self.row_index = 0;
            }
            TimelineAction::JumpToLastRow => {
                self.row_index = state.active_pattern().last_row();
            }
            TimelineAction::JumpToMarker(i) => {
                let last_row = state.active_pattern().last_row();
                self.row_index = JUMP_ROWS[i as usize].min(last_row);
            }
            TimelineAction::NoteOff => {
                if !self.is_editing {
                    state.engine.release_note(self.track_index as usize);
                    return Ok(());
                }
                self.edit_and_advance(state, |note| note.kind = NoteKind::Off);
            }
            TimelineAction::DeleteAtCursor => {
                let on_volume = matches!(
                    TimelineColumnLocation::from_column_index(self.column_index),
                    TimelineColumnLocation::Volume
                );
                self.edit_and_advance(state, |note| {
                    if on_volume {
                        note.clear_volume();
                    } else {
                        note.clear_note();
                    }
                });
            }
            TimelineAction::DeleteAll => {
                self.edit_and_advance(state, |note| *note = Note::empty());
            }
            TimelineAction::DeleteVolumeAndEffect => {
                self.edit_and_advance(state, |note| {
                    note.clear_volume();
                    note.clear_command();
                });
            }
            TimelineAction::Fill => {
                let (row, track) = (self.row_index as usize, self.track_index as usize);
                let commands = TimelineColumnLocation::from_column_index(self.column_index)
                    == TimelineColumnLocation::Command;
                let filled = state.edit_pattern(|_, pattern| match commands {
                    true => pattern.fill_command_values(row, track),
                    false => pattern.fill_volumes(row, track),
                });
                state.notify(match (filled, commands) {
                    (false, _) => "NO FILL",
                    (true, true) => "CMD FILL",
                    (true, false) => "VOL FILL",
                });
            }
            TimelineAction::DeleteEffect => {
                self.edit_and_advance(state, Note::clear_command);
            }
            TimelineAction::DeletePreviousNote => {
                let Some(row) = self.row_index.checked_sub(1) else {
                    return Ok(());
                };
                let track = self.track_index;
                state.edit_block(rows_from(state, track, 1, row), |_, pattern| {
                    pattern.delete_event(row as usize, track as usize)
                });
                self.row_index = row;
            }
            TimelineAction::DeletePreviousLine => {
                let Some(row) = self.row_index.checked_sub(1) else {
                    return Ok(());
                };
                state.edit_block(all_tracks_from(state, row), |_, pattern| {
                    pattern.delete_line(row as usize)
                });
                self.row_index = row;
            }
            TimelineAction::InsertNote => {
                let (row, track) = (self.row_index, self.track_index);
                state.edit_block(rows_from(state, track, 1, row), |_, pattern| {
                    pattern.insert_event(row as usize, track as usize)
                });
            }
            TimelineAction::InsertLine => {
                let row = self.row_index;
                state.edit_block(all_tracks_from(state, row), |_, pattern| {
                    pattern.insert_line(row as usize)
                });
            }
            TimelineAction::CutTrack => {
                let track = self.track_index;
                let block = state.active_pattern().track_block(track);
                state.edit_block(block, |buffers, pattern| buffers.cut_track(pattern, track));
                state.notify("TRCK CUT");
            }
            TimelineAction::CopyTrack => {
                let (buffers, pattern) = state.copy_buffers_and_active_pattern();
                buffers.copy_track(pattern, self.track_index);
                state.notify("TRCK COPY");
            }
            TimelineAction::PasteTrack => {
                let track = self.track_index;
                let block = state.active_pattern().track_block(track);
                state.edit_block(block, |buffers, pattern| {
                    buffers.paste_track(pattern, track)
                });
                state.notify("TRCK PASTE");
            }
            TimelineAction::CutPattern => {
                let block = state.active_pattern().block();
                state.edit_block(block, |buffers, pattern| buffers.cut_pattern(pattern));
                state.notify("PTN CUT");
            }
            TimelineAction::CopyPattern => {
                let (buffers, pattern) = state.copy_buffers_and_active_pattern();
                buffers.copy_pattern(pattern);
                state.notify("PTN COPY");
            }
            TimelineAction::PastePattern => {
                let block = state.active_pattern().block();
                let row_count = block.height;
                match state.edit_block(block, |buffers, pattern| buffers.paste_pattern(pattern)) {
                    Err(MTrakError::PatternPasteLength { copied_length }) => {
                        open_paste_length_dialog(state, row_count, copied_length);
                    }
                    result => {
                        state.notify("PTN PASTE");
                        result?;
                    }
                }
            }
            TimelineAction::ToggleBlockMark => {
                self.block_anchor = match self.block_anchor {
                    Some((pattern, ..)) if pattern == state.active_pattern => None,
                    _ => Some((state.active_pattern, self.track_index, self.row_index)),
                };
            }
            TimelineAction::CutBlock => {
                let Some(block) = self.marked_block(state) else {
                    return Ok(());
                };
                state.edit_block(block, |buffers, pattern| buffers.cut_block(pattern, block));
                self.block_anchor = None;

                state.notify("BLCK CUT");
            }
            TimelineAction::CopyBlock => {
                let Some(block) = self.marked_block(state) else {
                    return Ok(());
                };
                let (buffers, pattern) = state.copy_buffers_and_active_pattern();
                buffers.copy_block(pattern, block);
                state.notify("BLCK COPY");
            }
            TimelineAction::PasteBlock => {
                let (track, row) = (self.track_index, self.row_index);
                let width = state.active_pattern().track_count - track;
                state.edit_block(rows_from(state, track, width, row), |buffers, pattern| {
                    buffers.paste_block(pattern, track, row)
                });
                self.block_anchor = None;
                state.notify("BLCK PASTE");
            }
            TimelineAction::Transpose {
                area,
                all_instruments,
                delta,
            } => self.transpose(state, area, all_instruments, delta),
            TimelineAction::LoopBlock => {
                if state.engine.status().play_mode() == PlayMode::Block {
                    state.engine.end_block_loop();
                    return Ok(());
                }
                let Some(block) = self.marked_block(state) else {
                    state.notify("NO BLCK");
                    return Ok(());
                };
                let first_row = block.row as usize;
                state.play_block(first_row, first_row + block.height as usize - 1);
            }
            TimelineAction::RenameTrack => open_rename_track_dialog(state, self.track_index),
            TimelineAction::ChordMode => self.chord_mode = !self.chord_mode,
            TimelineAction::RowLock => {
                self.row_lock = !self.row_lock;
                if self.row_lock {
                    self.is_editing = true;
                }
            }
        }
        return Ok(());
    }

    fn describe(action: TimelineAction) -> &'static str {
        use TimelineAction::*;
        return match action {
            RowUp => "Move up a row",
            RowDown => "Move down a row",
            TogglePage => "Jump between the first and last tracks when they don't all fit",
            PrevTrack => "Previous track",
            NextTrack => "Next track",
            PrevColumn => "Move left a column",
            NextColumn => "Move right a column",
            ToggleEdit => "Toggle edit mode, or stop playback outside of row lock",
            ToggleRecord => "Toggle record mode, or stop playback during row lock",
            LoopBlock => "Loop the rows of the marked block, or play on past them while looping",
            Jump16Down => "Jump 16 rows down",
            Jump16Up => "Jump 16 rows up",
            JumpToFirstRow => "Jump to the first row",
            JumpToLastRow => "Jump to the last row",
            JumpToMarker(_) => "Jump to row 00/10/20/30",
            NoteOff => "Note off",
            DeleteAtCursor => "Clear the note, or the volume on the volume column",
            DeleteAll => "Clear note, volume and command",
            DeleteVolumeAndEffect => "Clear volume and command",
            DeleteEffect => "Clear command",
            Fill => "Fill the volumes (or command values) between the ones above and below",
            DeletePreviousNote => "Delete the note above, pulling the track up",
            DeletePreviousLine => "Delete the row above, pulling every track up",
            InsertNote => "Insert an empty note, pushing the track down",
            InsertLine => "Insert an empty row, pushing every track down",
            CutTrack => "Cut track",
            CopyTrack => "Copy track",
            PasteTrack => "Paste track",
            CutPattern => "Cut pattern",
            CopyPattern => "Copy pattern",
            PastePattern => "Paste pattern",
            ToggleBlockMark => "Start or clear a block mark at the cursor",
            CutBlock => "Cut the marked block",
            CopyBlock => "Copy the marked block",
            PasteBlock => "Paste block at the cursor",
            RowLock => "Enable row lock",
            ChordMode => "Toggle chord mode, where entering a note moves to the next track",
            RenameTrack => "Name the current track",
            Transpose {
                area,
                all_instruments,
                delta,
            } => match (area, all_instruments, delta > 0) {
                (TransposeArea::Track, false, true) => "Transpose INST in TRCK up",
                (TransposeArea::Track, false, false) => "Transpose INST in TRCK down",
                (TransposeArea::Pattern, false, true) => "Transpose INST in PTN up",
                (TransposeArea::Pattern, false, false) => "Transpose INST in PTN down",
                (TransposeArea::Block, false, true) => "Transpose INST in BLCK up",
                (TransposeArea::Block, false, false) => "Transpose INST in BLCK down",
                (TransposeArea::Track, true, true) => "Transpose ALL INST in TRCK up",
                (TransposeArea::Track, true, false) => "Transpose ALL INST in TRCK down",
                (TransposeArea::Pattern, true, true) => "Transpose ALL INST in PTN up",
                (TransposeArea::Pattern, true, false) => "Transpose ALL INST in PTN down",
                (TransposeArea::Block, true, true) => "Transpose ALL INST in BLCK up",
                (TransposeArea::Block, true, false) => "Transpose ALL INST in BLCK down",
            },
        };
    }
}
impl TimeLineView {
    fn cursor_block(&self) -> pattern::Block {
        return pattern::Block {
            track: self.track_index,
            width: 1,
            row: self.row_index,
            height: 1,
        };
    }
    fn clear(
        &mut self,
        state: &mut AppState,
        option: ClearOption,
        target: ClearTarget,
        instrument: Option<u8>,
    ) {
        let pattern = state.active_pattern();
        let marked_block = self.marked_block(state);
        let block = match option {
            ClearOption::Block => marked_block.unwrap_or(self.cursor_block()),
            ClearOption::Track => pattern.track_block(self.track_index),
            ClearOption::Pattern => pattern.block(),
        };
        state.edit_block(block, |_, pattern| {
            pattern.clear_instrument(block, target, instrument)
        });
        if matches!(option, ClearOption::Block) && marked_block.is_some() {
            self.block_anchor = None;
        }
    }
    fn remap(&mut self, state: &mut AppState, scope: RemapScope, remap: Remap, swap: bool) {
        let pattern = state.active_pattern();
        let block = match scope {
            RemapScope::Block => Some(self.marked_block(state).unwrap_or(self.cursor_block())),
            RemapScope::Track => Some(pattern.track_block(self.track_index)),
            RemapScope::Pattern => Some(pattern.block()),
            RemapScope::Song => None,
        };
        let changed = state.remap(block, remap, swap);
        state.notify(remapped(changed, remap, swap));
    }
    //returns the marked block area, if any
    fn marked_block(&self, state: &AppState) -> Option<pattern::Block> {
        let (pattern, anchor_track, anchor_row) = self.block_anchor?;
        if pattern != state.active_pattern {
            return None;
        }
        let last_row = state.active_pattern().last_row();
        let anchor_row = anchor_row.min(last_row);
        let cursor_row = self.row_index.min(last_row);
        return Some(pattern::Block {
            track: anchor_track.min(self.track_index),
            width: anchor_track.abs_diff(self.track_index) + 1,
            row: anchor_row.min(cursor_row),
            height: anchor_row.abs_diff(cursor_row) + 1,
        });
    }
    fn advance(&mut self, state: &AppState) {
        let row_count = state.active_pattern().row_count();
        self.row_index = wrap_step(self.row_index, state.line_add as i32, row_count);
    }
    /// Moves on after a note was entered: down by the line add and, in chord mode, one track
    /// to the right.
    fn advance_after_note(&mut self, state: &AppState) {
        self.advance(state);
        if self.chord_mode {
            let track_count = state.active_pattern().track_count;
            self.track_index = wrap_step(self.track_index.into(), 1, track_count.into()) as u8;
        }
    }
    /// Edits the event under the cursor, then moves down by the line add like entering a note.
    fn edit_and_advance(&mut self, state: &mut AppState, edit: impl FnOnce(&mut Note)) {
        let row = self.row_index as usize;
        state.edit_event(row, self.track_index as usize, edit);
        self.advance(state);
    }

    fn enter_note(&mut self, state: &mut AppState, key: KeyEvent) -> bool {
        // a held key would fill the whole row of tracks
        if self.chord_mode && key.kind == KeyEventKind::Repeat {
            return state.play_key(self.track_index as usize, key).is_some();
        }
        let row = self.row_index as usize;
        if state
            .enter_key(self.track_index as usize, row, key)
            .is_none()
        {
            return false;
        }
        self.advance_after_note(state);
        return true;
    }
    fn enter_instrument(&mut self, state: &mut AppState, instrument: u8) -> bool {
        if instrument > MIDI_CHANNEL_MAX {
            return false;
        }
        state.enter_instrument(
            self.track_index as usize,
            self.row_index as usize,
            instrument,
        );
        self.advance(state);
        return true;
    }
    fn enter_volume(&mut self, state: &mut AppState, digits: [char; 2]) -> bool {
        let digits: String = digits
            .iter()
            .map(|&c| if c == '-' { '0' } else { c })
            .collect();
        let Ok(volume) = u8::from_str_radix(&digits, 16) else {
            return false;
        };
        let (track, row) = (self.track_index as usize, self.row_index as usize);
        state.enter_volume(track, row, volume.min(VOLUME_MAX));
        self.preview_cell(state, track, row);
        self.advance(state);
        return true;
    }
    /// Plays the cell's note at its volume, unless playback is running.
    fn preview_cell(&self, state: &AppState, track: usize, row: usize) {
        if state.engine.status().play_mode() != PlayMode::Paused {
            return;
        }
        let Some(&cell) = state.active_pattern().get_event(row, track) else {
            return;
        };
        let NoteKind::On(pitch) = cell.kind else {
            return;
        };
        let velocity = cell.velocity.map_or(VELOCITY_MAX, |v| v.min(VELOCITY_MAX));
        if velocity == 0 {
            state.engine.release_note(track);
            return;
        }
        let instrument = cell.instrument_id.unwrap_or(state.active_instrument);
        state.play_note(track, instrument, pitch, velocity);
    }
    fn enter_command(&mut self, state: &mut AppState, digits: [char; 3]) -> bool {
        let Ok(command) = digits.iter().collect::<String>().parse::<Command>() else {
            return false;
        };

        state.enter_command(self.track_index as usize, self.row_index as usize, command);
        self.advance(state);
        return true;
    }
    /// In edit mode, a hex digit replaces the column under the cursor in the selected cell.
    fn enter_note_digit(&mut self, state: &mut AppState, digit: char) -> bool {
        let line = state
            .active_pattern()
            .get_event(self.row_index as usize, self.track_index as usize)
            .copied()
            .unwrap_or_else(Note::empty)
            .to_string();
        let digit = digit.to_ascii_uppercase();
        let char_index = column_index_to_note_string_index(self.column_index as usize);
        let mut chars: Vec<char> = line.chars().map(|c| c.to_ascii_uppercase()).collect();
        chars[char_index.unwrap()] = digit;

        let location = TimelineColumnLocation::from_column_index(self.column_index);
        return match location {
            TimelineColumnLocation::Note => self.enter_note(
                state,
                KeyEvent::new(KeyCode::Char(digit), KeyModifiers::NONE),
            ),
            TimelineColumnLocation::Instrument => {
                let instrument: u8 = if let Ok(i) = u8::from_str_radix(&digit.to_string(), 16) {
                    i
                } else {
                    return false;
                };
                self.enter_instrument(state, instrument)
            }
            TimelineColumnLocation::Volume => {
                let high = column_index_to_note_string_index(2).unwrap();
                let low = column_index_to_note_string_index(3).unwrap();
                self.enter_volume(state, [chars[high], chars[low]])
            }
            TimelineColumnLocation::Command => {
                let kind = column_index_to_note_string_index(4).unwrap();
                let val_high = column_index_to_note_string_index(5).unwrap();
                let val_low = column_index_to_note_string_index(6).unwrap();
                self.enter_command(state, [chars[kind], chars[val_high], chars[val_low]])
            }
        };
    }

    /// The screen row just above row 00, or `None` when it has scrolled out of view.
    fn pattern_start_y(&self, rows_top: u16, rows_height: u16) -> Option<u16> {
        let middle = middle_line(rows_height);
        let offset = middle.checked_sub(self.row_index as usize + 1)?;
        return Some(rows_top + offset as u16);
    }

    /// The screen row just below the last row, or `None` when it has scrolled out of view.
    fn pattern_end_y(&self, row_count: u16, rows_top: u16, rows_height: u16) -> Option<u16> {
        let middle = middle_line(rows_height);
        let offset = middle + (row_count - self.row_index) as usize;
        return (offset < rows_height as usize).then(|| rows_top + offset as u16);
    }

    /// Brackets the rows of a playing block loop next to the line numbers.
    fn render_loop_bracket(
        &self,
        state: &AppState,
        x: u16,
        (single, top, side, bottom): (&str, &str, &str, &str),
        rows_top: u16,
        rows_height: u16,
        buf: &mut Buffer,
    ) {
        let Some((pattern, first, last)) = state.loop_block else {
            return;
        };
        if state.engine.status().play_mode() != PlayMode::Block || pattern != state.active_pattern {
            return;
        }
        let middle = middle_line(rows_height) as i32;
        for row in first..=last {
            let offset = middle + row as i32 - self.row_index as i32;
            if !(0..rows_height as i32).contains(&offset) {
                continue;
            }
            let edge = match row {
                row if row == first && row == last => single,
                row if row == first => top,
                row if row == last => bottom,
                _ => side,
            };
            let y = rows_top + offset as u16;
            buf.set_string(x, y, edge, state.theme.highlight_secondary);
        }
    }

    /// Draws a horizontal line across the line numbers and tracks at `y`, joining the
    /// track borders, to mark where the pattern begins or ends.
    fn render_pattern_boundary_line(&self, state: &AppState, width: u16, y: u16, buf: &mut Buffer) {
        let style = state.theme.border;
        Line::raw(repeat_n(line::HORIZONTAL, width as usize).collect::<String>())
            .style(style)
            .render(Rect::new(0, y, width, 1), buf);
    }

    fn render_mode_indicator(&self, state: &AppState, area: Rect, buf: &mut Buffer) {
        let recording = state.theme.danger;
        let mut spans = match state.engine.status().play_mode() {
            PlayMode::Song => vec![Span::raw("-- PLAY SONG --")],
            PlayMode::Pattern => vec![Span::raw("-- PLAY PTN --")],
            PlayMode::Block => vec![Span::raw("-- LOOP BLCK --")],
            PlayMode::Paused if self.is_editing => vec![Span::raw("-- EDIT MODE --")],
            PlayMode::Paused => vec![],
        };
        if state.recording {
            spans.push(Span::styled("-- REC MODE --", recording));
        }
        if self.row_lock {
            spans.push(Span::styled("-- LOCK --", recording));
        }
        if self.chord_mode {
            spans.push(Span::raw("-- CHRD MODE --"));
        }
        let mut line = Line::default().centered();
        for (i, span) in spans.into_iter().enumerate() {
            if i > 0 {
                line.push_span(" ");
            }
            line.push_span(span);
        }
        line.render(area, buf);
    }

    fn render_line_numbers(
        &self,
        state: &AppState,
        row_count: u16,
        rows_height: u16,
        area: Rect,
        buf: &mut Buffer,
    ) {
        let rows_top = rows_top_offset(state);
        let playback_row = self.locked_playback_row(state);
        let lines = rows_on_screen(self.row_index, row_count, rows_height)
            .map(|i| {
                let mut style = state.theme.gutter;
                if i % 4 == 0 {
                    style = style.patch(state.theme.heading);
                }
                if Some(i) == playback_row {
                    style = style.patch(state.theme.highlight_secondary);
                }
                if i == self.row_index {
                    style = style.patch(state.theme.selection);
                }
                Line::raw(line_number(state, i)).style(style)
            })
            .collect::<Vec<Line>>();
        scrolled_to_middle(lines, self.row_index, rows_height)
            .block(Block::new().padding(Padding::top(rows_top)))
            .right_aligned()
            .render(area, buf);
        if state.config.track_numbers {
            let count = state.active_pattern().track_count as u16;
            let count = if state.config.hex_line_numbers {
                format!("{count:02X}")
            } else {
                format!("{count:02}")
            };
            Paragraph::new(count).right_aligned().render(area, buf);
        }
    }

    fn render_track(
        &self,
        state: &AppState,
        track_index: u8,
        rows_height: u16,
        area: Rect,
        buf: &mut Buffer,
    ) {
        // no bottom margin, so the rows run to the bottom of the area like the line numbers
        let track_layout = Layout::vertical([
            Constraint::Length(rows_top_offset(state)),
            Constraint::Fill(1),
        ])
        .horizontal_margin(1)
        .split(area);
        if state.config.track_numbers {
            let number = track_index + 1;
            let name = &state.project().track_names[track_index as usize];
            let title = if name.is_empty() {
                format!("Track {number:02}")
            } else {
                format!("{number:02} {name}")
            };
            let width = track_layout[0].width as usize;
            Line::raw(title.chars().take(width).collect::<String>())
                .centered()
                .render(track_layout[0], buf);
        }

        let row_count = state.active_pattern().row_count();
        let window = rows_on_screen(self.row_index, row_count, rows_height);
        let mut rows = self.track_cache.track_lines(
            track_index as usize,
            window.start as usize..window.end as usize,
        );
        if !state.config.show_dashes {
            for row in rows.iter_mut() {
                *row = Line::from(without_dashes(&row.to_string()));
            }
        }
        if let Some(block) = self.marked_block(state)
            && block.tracks().contains(&(track_index as usize))
        {
            let marked = block.rows();
            for (row, line) in window.clone().zip(&mut rows) {
                if marked.contains(&(row as usize)) {
                    *line = line.clone().patch_style(state.theme.selection_subtle);
                }
            }
        }
        let highlights = [
            (
                self.locked_playback_row(state),
                state.theme.highlight_secondary,
            ),
            (Some(self.row_index), state.theme.highlight),
        ];
        for (row, style) in highlights {
            let Some(row) = row.filter(|row| window.contains(row)) else {
                continue;
            };
            let index = (row - window.start) as usize;
            rows[index] = self.highlight_row(state, track_index, row, rows[index].clone(), style);
        }
        scrolled_to_middle(rows, self.row_index, rows_height).render(track_layout[1], buf);

        Block::bordered()
            .borders(Borders::LEFT | Borders::RIGHT)
            .border_style(state.theme.border_subtle)
            .render(area, buf);
    }

    fn locked_playback_row(&self, state: &AppState) -> Option<u16> {
        let status = state.engine.status();
        if !self.row_lock
            || status.play_mode() == PlayMode::Paused
            || PatternId(status.pattern() as u8) != state.active_pattern
        {
            return None;
        }
        return Some((status.row() as u16).min(state.active_pattern().last_row()));
    }

    fn highlight_row<'a>(
        &self,
        state: &AppState,
        track_index: u8,
        row_index: u16,
        row: Line<'a>,
        style: Style,
    ) -> Line<'a> {
        if track_index != self.track_index || row_index != self.row_index {
            return row.centered().style(style);
        }
        let cell_style = if self.is_editing {
            state.theme.danger
        } else {
            state.theme.selection
        };
        let cell = row.clone().centered().style(cell_style);
        return cell.spans(self.cursor_spans(state, &row));
    }

    /// Splits a note string into one span per editable column so the column under the
    /// cursor can be styled on its own.
    fn cursor_spans(&self, state: &AppState, row: &Line) -> Vec<Span<'static>> {
        let note_string = String::from(row.spans[0].content.clone());
        let mut columns: Vec<String> = Vec::new();
        for (i, part) in split_keep_delim(&note_string, "|").iter().enumerate() {
            if i == 0 {
                columns.push((*part).to_owned());
                continue;
            }
            for char in part.chars() {
                columns.push(char.to_string());
            }
        }

        let mut column_number = 0;
        return columns
            .into_iter()
            .map(|s| {
                if s != "|" {
                    column_number += 1;
                }
                if column_number - 1 == self.column_index && s != "|" {
                    return Span::styled(s, state.theme.cursor);
                }
                return Span::from(s);
            })
            .collect();
    }
}
impl MtrakWidget for TimeLineView {
    fn update(&mut self, state: &mut AppState) {
        let midi_input = state.drain_midi_input();
        if !midi_input.is_empty() {
            self.handle_midi_input(state, midi_input);
        }
        if let Some((option, target, instrument)) = state.take_clear_request() {
            self.clear(state, option, target, instrument);
        }
        if let Some((scope, remap, swap)) = state.take_remap_request() {
            self.remap(state, scope, remap, swap);
        }
        let jump = state.take_cursor_jump();
        let status = state.engine.status();
        let mode = status.play_mode();
        if self.row_lock || mode == PlayMode::Paused {
            if let Some(jump) = jump {
                self.jump_to(jump);
            }
            return;
        }
        self.is_editing = false;
        let (sequence_index, pattern, row) =
            (status.sequence_index(), status.pattern(), status.row());
        state.active_pattern = PatternId(pattern as u8);
        if mode == PlayMode::Song {
            state.active_sequence_index = sequence_index;
        }
        self.row_index = row as u16;
    }
    fn handle_event(&mut self, state: &mut AppState, event: &Event) -> bool {
        if self.dispatch(state, event) {
            return true;
        }
        let Event::Key(key) = event else {
            return false;
        };
        if let Some(nth) = track_jump(key) {
            let count = state.active_pattern().track_count;
            let last_shown = (self.view_start + self.capacity).min(count) - 1;
            self.track_index = (self.view_start + nth).min(last_shown);
            return true;
        }
        if let KeyCode::F(mut f) = key.code
            && key.modifiers.is_empty()
        {
            f = f.clamp(0, 8);
            state.set_octave(f - 1);
        };
        if state.is_live_recording() && (!self.is_editing || self.column_index == 0) {
            let track = self.track_index as usize;
            let Some(pitch) = state.play_key(track, *key) else {
                return false;
            };
            if key.kind != KeyEventKind::Repeat {
                state.record_note(track, pitch, None);
            }
            return true;
        }
        if !self.is_editing {
            return state.play_key(self.track_index as usize, *key).is_some();
        }
        if self.column_index == 0 {
            return self.enter_note(state, *key);
        }

        // enter_note_digit validates per column; '+' is rejected because from_str_radix accepts it as a sign
        if let KeyCode::Char(digit) = key.code
            && digit != '+'
            && !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return self.enter_note_digit(state, digit);
        }
        return false;
    }

    fn help(&self, sections: &mut Vec<HelpSection>) {
        let alt = glyphs::pick(ALT_SYMBOL, ASCII_ALT_SYMBOL);
        let normal = self.normal_keys.help_entries(Self::describe);
        let edit_only = self
            .edit_keys
            .help_entries(Self::describe)
            .into_iter()
            .filter(|e| {
                !normal
                    .iter()
                    .any(|n| n.key == e.key && n.description == e.description)
            })
            .collect();
        sections.push(
            HelpSection::new("Pattern editor")
                .entries(normal)
                .entry(format!("{alt}Q-I"), "Jump to the 1st-8th track on screen")
                .entry("Fn1-8", "Set octave")
                .entry("Z-, / Q-I", "Play a note on the current track"),
        );
        sections.push(
            HelpSection::new("Pattern editor (edit mode)")
                .entries(edit_only)
                .entry("Z-, / Q-I", "Enter a note on the note column")
                .entry("0-9 / A-F", "Enter a hex digit on the other columns"),
        );
    }

    fn key_hints(&self, _state: &AppState, hints: &mut Vec<KeyHint>) {
        use TimelineAction::*;
        for action in [
            ToggleEdit,
            ToggleRecord,
            NoteOff,
            DeleteAtCursor,
            InsertNote,
        ] {
            hints.extend(self.keymap().hint_for(action));
        }
    }

    fn render(&mut self, state: &AppState, area: Rect, buf: &mut Buffer) {
        let pattern_store = &state.project().patterns;
        let pattern = pattern_store
            .get_pattern_by_id(state.active_pattern)
            .unwrap();
        self.track_cache.sync(state.active_pattern, pattern);
        self.row_index = self.row_index.min(pattern.last_row());
        self.track_index = self.track_index.min(pattern.track_count - 1);
        buf.set_style(area, state.theme.surface);
        let top_bottom = Layout::vertical([Constraint::Length(1), Constraint::Fill(1)]).split(area);
        self.render_mode_indicator(state, top_bottom[0], buf);

        let track_width = constants::TRACK_WIDTH as u16;
        // neighbouring tracks overlap by one column so they share a single border
        let number_width = line_numbers_width(state, pattern.row_count());
        let numbers_width = if state.config.line_numbers == LineNumbers::None {
            0
        } else {
            2 * number_width
        };
        let fitting = top_bottom[1].width.saturating_sub(2 + numbers_width + 1) / (track_width - 1);
        self.capacity = fitting.min(pattern.track_count as u16).max(1) as u8;
        self.view_start = window_start(
            pattern.track_count,
            self.capacity,
            self.track_index,
            self.view_start,
        );
        let visible = self.view_start..self.view_start + self.capacity;
        let tracks_width = (track_width - 1) * visible.len() as u16 + 1;
        // mirror the line numbers on the other side so the tracks stay centered, unless
        // there are none
        let spacer_width = top_bottom[1]
            .width
            .saturating_sub(2 + 2 * number_width + tracks_width)
            .min(number_width);
        let sides = state.config.line_numbers;
        let side_width = |numbered: bool| {
            return if numbered {
                number_width
            } else if sides == LineNumbers::None {
                0
            } else {
                spacer_width
            };
        };
        let layout = Layout::horizontal([
            Constraint::Fill(1),
            Constraint::Length(side_width(sides.on_left())),
            Constraint::Length(tracks_width),
            Constraint::Length(side_width(sides.on_right())),
            Constraint::Fill(1),
        ])
        .horizontal_margin(1)
        .split(top_bottom[1]);
        let track_areas =
            Layout::horizontal(visible.clone().map(|_| Constraint::Length(track_width)))
                .spacing(-1)
                .split(layout[2]);
        let rows_top = layout[0].y + rows_top_offset(state);
        let rows_height = layout[0].height.saturating_sub(rows_top_offset(state));

        if sides.on_left() {
            self.render_line_numbers(state, pattern.row_count(), rows_height, layout[1], buf);
        }
        if sides.on_right() {
            self.render_line_numbers(state, pattern.row_count(), rows_height, layout[3], buf);
        }
        for (area_index, track_index) in visible.enumerate() {
            self.render_track(
                state,
                track_index,
                rows_height,
                track_areas[area_index],
                buf,
            );
        }
        if let Some(y) = self.pattern_start_y(rows_top, rows_height) {
            self.render_pattern_boundary_line(state, area.width, y, buf);
        }
        if layout[0].width > 0 {
            let edges = ("[", line::TOP_LEFT, line::VERTICAL, line::BOTTOM_LEFT);
            self.render_loop_bracket(state, layout[1].x - 1, edges, rows_top, rows_height, buf);
        }
        if layout[4].width > 0 {
            let edges = ("]", line::TOP_RIGHT, line::VERTICAL, line::BOTTOM_RIGHT);
            self.render_loop_bracket(state, layout[3].right(), edges, rows_top, rows_height, buf);
        }
        if let Some(y) = self.pattern_end_y(pattern.row_count(), rows_top, rows_height) {
            self.render_pattern_boundary_line(state, area.width, y, buf);
        }
    }
}

fn remapped(cells: usize, remap: Remap, swap: bool) -> String {
    let (from, to, what) = match remap {
        Remap::Instrument { from, to } => (format!("{from:X}"), format!("{to:X}"), "cell"),
        Remap::Pitch { from, to, .. } => (from.to_string(), to.to_string(), "note"),
    };
    let swapped = if swap { ", settings copied" } else { "" };
    return match cells {
        0 => format!("Nothing to remap from {from}{swapped}"),
        1 => format!("Remapped 1 {what} from {from} to {to}{swapped}"),
        n => format!("Remapped {n} {what}s from {from} to {to}{swapped}"),
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        data::{pattern::MAX_ROWS, project::Project},
        tui::theme::Theme,
    };

    fn editor() -> (AppState, TimeLineView) {
        let state = AppState::new(Project::empty(), Theme::monochrome()).unwrap();
        let mut view = TimeLineView::new();
        view.is_editing = true;
        return (state, view);
    }

    fn press(state: &mut AppState, view: &mut TimeLineView, c: char) {
        let key = KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
        view.handle_event(state, &Event::Key(key));
        view.update(state);
    }

    fn undo(state: &mut AppState, view: &mut TimeLineView) {
        assert!(state.undo());
        view.update(state);
    }

    fn redo(state: &mut AppState, view: &mut TimeLineView) {
        assert!(state.redo());
        view.update(state);
    }

    fn has_note(state: &AppState, row: usize, track: usize) -> bool {
        let note = state.active_pattern().get_event(row, track).unwrap();
        return matches!(note.kind, NoteKind::On(_));
    }

    #[test]
    fn entering_notes_advances_by_line_add() {
        let (mut state, mut view) = editor();
        press(&mut state, &mut view, 'z');
        assert_eq!(view.row_index, 1);
        press(&mut state, &mut view, 'z');
        assert_eq!(view.row_index, 2);
        assert!(has_note(&state, 0, 0));
        assert!(has_note(&state, 1, 0));

        state.line_add = 4;
        press(&mut state, &mut view, 'z');
        assert_eq!(view.row_index, 6);
        assert!(has_note(&state, 2, 0));
    }

    #[test]
    fn chord_mode_moves_right_after_each_note_and_still_follows_line_add() {
        let (mut state, mut view) = editor();
        view.perform(TimelineAction::ChordMode, &mut state).unwrap();
        state.line_add = 0;
        for c in ['z', 'c', 'g'] {
            press(&mut state, &mut view, c);
        }
        assert_eq!((view.row_index, view.track_index), (0, 3));
        assert!(has_note(&state, 0, 0) && has_note(&state, 0, 1) && has_note(&state, 0, 2));

        state.line_add = 2;
        press(&mut state, &mut view, 'z');
        assert_eq!((view.row_index, view.track_index), (2, 4));

        view.track_index = 7;
        press(&mut state, &mut view, 'z');
        assert_eq!(view.track_index, 0);

        view.perform(TimelineAction::ChordMode, &mut state).unwrap();
        press(&mut state, &mut view, 'z');
        assert_eq!(view.track_index, 0);
    }

    #[test]
    fn chord_mode_ignores_held_keys() {
        let (mut state, mut view) = editor();
        view.perform(TimelineAction::ChordMode, &mut state).unwrap();
        state.line_add = 0;
        let mut key = KeyEvent::new(KeyCode::Char('z'), KeyModifiers::NONE);
        view.handle_event(&mut state, &Event::Key(key));
        key.kind = KeyEventKind::Repeat;
        for _ in 0..3 {
            assert!(view.handle_event(&mut state, &Event::Key(key)));
        }
        assert_eq!(view.track_index, 1);
        assert!(!has_note(&state, 0, 1));

        view.perform(TimelineAction::ChordMode, &mut state).unwrap();
        view.handle_event(&mut state, &Event::Key(key));
        assert!(has_note(&state, 0, 1));
    }

    #[test]
    fn fill_ramps_the_volumes_around_the_cursor_and_undoes_in_one_go() {
        let (mut state, mut view) = editor();
        state.enter_volume(0, 0, 0x00);
        state.enter_volume(0, 4, 0x40);
        (view.row_index, view.column_index) = (2, 2);
        view.perform(TimelineAction::Fill, &mut state).unwrap();
        let volume =
            |state: &AppState, row| state.active_pattern().get_event(row, 0).unwrap().velocity;
        assert_eq!(volume(&state, 2), Some(0x20));
        assert_eq!(state.notification.as_deref(), Some("VOL FILL"));
        undo(&mut state, &mut view);
        assert_eq!(
            (1..4).map(|row| volume(&state, row)).collect::<Vec<_>>(),
            [None; 3]
        );
        assert_eq!(volume(&state, 4), Some(0x40));
    }

    #[test]
    fn fill_needs_the_same_command_at_both_ends() {
        let (mut state, mut view) = editor();
        state.enter_command(0, 0, "M00".parse().unwrap());
        state.enter_command(0, 2, "S10".parse().unwrap());
        (view.row_index, view.column_index) = (1, 5);
        view.perform(TimelineAction::Fill, &mut state).unwrap();
        assert_eq!(state.notification.as_deref(), Some("NO FILL"));
        let cell = state.active_pattern().get_event(1, 0).unwrap();
        assert_eq!(cell.command, Default::default());
    }

    #[test]
    fn undo_and_redo_jump_to_the_edited_cell() {
        let (mut state, mut view) = editor();
        view.track_index = 2;
        press(&mut state, &mut view, 'z');
        view.row_index = 10;
        view.track_index = 5;
        view.column_index = 4;

        undo(&mut state, &mut view);
        assert!(!has_note(&state, 0, 2));
        assert_eq!(
            (view.row_index, view.track_index, view.column_index),
            (0, 2, 0)
        );

        view.row_index = 10;
        view.track_index = 5;
        redo(&mut state, &mut view);
        assert!(has_note(&state, 0, 2));
        assert_eq!((view.row_index, view.track_index), (0, 2));
    }

    #[test]
    fn undo_keeps_the_column_within_the_edited_field() {
        let (mut state, mut view) = editor();
        state.enter_volume(0, 3, 0x40);
        view.column_index = 3;
        undo(&mut state, &mut view);
        assert_eq!((view.row_index, view.column_index), (3, 3));

        redo(&mut state, &mut view);
        view.column_index = 0;
        undo(&mut state, &mut view);
        assert_eq!(view.column_index, 2);
    }

    #[test]
    fn block_undo_only_moves_the_cursor_into_the_block() {
        let (mut state, mut view) = editor();
        press(&mut state, &mut view, 'z');
        let block = state.active_pattern().track_block(0);
        state.edit_block(block, |_, pattern| {
            pattern.transpose(block, None, 1);
        });

        view.row_index = 5;
        view.track_index = 0;
        undo(&mut state, &mut view);
        assert_eq!((view.row_index, view.track_index), (5, 0));

        view.track_index = 3;
        redo(&mut state, &mut view);
        assert_eq!((view.row_index, view.track_index), (5, 0));
    }

    #[test]
    fn undo_and_redo_availability_follows_the_history() {
        let (mut state, mut view) = editor();
        assert!(!state.can_undo() && !state.can_redo());
        press(&mut state, &mut view, 'z');
        assert!(state.can_undo() && !state.can_redo());
        undo(&mut state, &mut view);
        assert!(!state.can_undo() && state.can_redo());
        redo(&mut state, &mut view);
        press(&mut state, &mut view, 'z');
        undo(&mut state, &mut view);
        press(&mut state, &mut view, 'x');
        assert!(state.can_undo() && !state.can_redo());
    }

    #[test]
    fn pattern_edits_survive_repeated_undo_and_redo() {
        let (mut state, mut view) = editor();
        press(&mut state, &mut view, 'z');
        state.edit_pattern(|_, pattern| pattern.set_length(32));
        for _ in 0..2 {
            undo(&mut state, &mut view);
            assert_eq!(state.active_pattern().row_count(), 64);
            assert!(has_note(&state, 0, 0));
            redo(&mut state, &mut view);
            assert_eq!(state.active_pattern().row_count(), 32);
            assert!(has_note(&state, 0, 0));
        }
    }

    #[test]
    fn undoing_back_to_the_saved_point_counts_as_saved() {
        let (mut state, mut view) = editor();
        assert!(state.is_saved());
        press(&mut state, &mut view, 'z');
        assert!(!state.is_saved());
        undo(&mut state, &mut view);
        assert!(state.is_saved());
        redo(&mut state, &mut view);
        assert!(!state.is_saved());
    }

    #[test]
    fn changes_outside_the_history_stay_unsaved_after_undo() {
        let (mut state, mut view) = editor();
        press(&mut state, &mut view, 'z');
        state.active_pattern_mut().channel_mutes[0] = true;
        undo(&mut state, &mut view);
        assert!(!state.is_saved());
    }

    #[test]
    fn editing_without_undo_leaves_the_cursor_alone() {
        let (mut state, mut view) = editor();
        state.enter_volume(1, 7, 0x40);
        view.update(&mut state);
        assert_eq!(
            (view.row_index, view.track_index, view.column_index),
            (0, 0, 0)
        );
    }

    #[test]
    fn entering_a_note_over_another_uses_the_active_instrument() {
        let (mut state, _) = editor();
        state.enter_note(1, 0, 0, NotePitch::new(60), None);
        state.enter_note(3, 0, 0, NotePitch::new(62), None);
        let note = state.active_pattern().get_event(0, 0).unwrap();
        assert_eq!(note.instrument_id, Some(3));
        assert_eq!(note.kind, NoteKind::On(NotePitch::new(62)));
    }

    #[test]
    fn hidden_dashes_keep_the_columns_lined_up() {
        assert_eq!(without_dashes("---|-|--|000"), "---| |  |000");
        assert_eq!(without_dashes("C-4|1|7F|000"), "C-4|1|7F|000");
        assert_eq!(without_dashes("C-4|-|40|---"), "C-4| |40|---");
    }

    #[test]
    fn decimal_line_numbers_start_over_at_100() {
        let (mut state, _) = editor();
        assert_eq!(line_number(&state, 0xAB), "AB");
        state.config.hex_line_numbers = false;
        assert_eq!(line_number(&state, 0xAB), "71");
        assert_eq!(line_number(&state, 99), "99");
        assert_eq!(line_number(&state, 100), "00");
    }

    fn screen(state: &AppState, view: &mut TimeLineView) -> Vec<String> {
        let area = Rect::new(0, 0, 80, 20);
        let mut buf = Buffer::empty(area);
        view.render(state, area, &mut buf);
        return buf
            .content()
            .chunks(area.width as usize)
            .map(|line| line.iter().map(|cell| cell.symbol()).collect())
            .collect();
    }

    #[test]
    fn long_patterns_scroll_to_their_last_row_with_wider_line_numbers() {
        let (mut state, mut view) = editor();
        state.edit_pattern(|_, pattern| pattern.set_length(MAX_ROWS));
        view.perform(TimelineAction::JumpToLastRow, &mut state)
            .unwrap();
        assert_eq!(view.row_index, 0xFFF);
        let lines = screen(&state, &mut view);
        assert!(lines.iter().any(|line| line.contains("FFF")));
        assert!(lines.iter().any(|line| line.contains("FF8")));
    }

    #[test]
    fn a_named_track_shows_its_name_and_number() {
        let (mut state, mut view) = editor();
        state.set_track_name(1, "  Kick drum and more  ");
        let header = screen(&state, &mut view).join("\n");
        assert!(header.contains("Track 01"));
        assert!(header.contains("02 Kick drum"));
        assert!(!header.contains("Track 02"));
        state.set_track_name(1, "");
        assert!(screen(&state, &mut view).join("\n").contains("Track 02"));
    }

    #[test]
    fn alt_letters_jump_to_tracks() {
        let alt = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::ALT);
        assert_eq!(track_jump(&alt('q')), Some(0));
        assert_eq!(track_jump(&alt('i')), Some(7));
        assert_eq!(track_jump(&alt('a')), None);
        assert_eq!(track_jump(&alt('z')), None);
        assert_eq!(
            track_jump(&KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE)),
            None
        );
    }

    #[test]
    fn the_window_scrolls_only_as_far_as_the_cursor_needs() {
        assert_eq!(window_start(16, 16, 15, 0), 0);
        assert_eq!(window_start(16, 8, 3, 0), 0);
        assert_eq!(window_start(16, 8, 8, 0), 1);
        assert_eq!(window_start(16, 8, 15, 1), 8);
        assert_eq!(window_start(16, 8, 2, 8), 2);
        assert_eq!(window_start(10, 8, 5, 6), 2);
    }

    #[test]
    fn the_page_key_jumps_between_the_ends_when_the_tracks_dont_fit() {
        let (mut state, mut view) = editor();
        state.edit_pattern(|_, pattern| pattern.set_track_count(16));
        view.capacity = 8;
        let toggle = KeyEvent::new(KeyCode::Char('/'), KeyModifiers::ALT);
        assert!(view.handle_event(&mut state, &Event::Key(toggle)));
        assert_eq!((view.view_start, view.track_index), (8, 8));
        assert!(view.handle_event(&mut state, &Event::Key(toggle)));
        assert_eq!((view.view_start, view.track_index), (0, 0));
        view.capacity = 16;
        view.handle_event(&mut state, &Event::Key(toggle));
        assert_eq!(view.view_start, 0);
    }
}
