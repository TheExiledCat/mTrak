use std::{
    collections::{HashSet, VecDeque},
    fmt::Write,
    fs,
    ops::Range,
    path::{Path, PathBuf},
    sync::{
        Arc,
        mpsc::{self, Receiver, Sender},
    },
    time::{Duration, Instant},
};

use midi::{Channel, Message};
use midir::{MidiInput, MidiInputConnection, MidiInputPort, MidiOutput, MidiOutputPort};
use num::FromPrimitive;
use ratatui::{
    DefaultTerminal,
    crossterm::event::{self, Event, KeyCode, KeyCode::Char, KeyEvent, KeyEventKind},
    text::Line,
    widgets::Padding,
};

use crate::{
    data::{
        commands::CommandKind,
        config::{Config, TITLE},
        effect::EffectKind,
        instrument::Patch,
        metronome::Metronome,
        midi::{
            CC_MAX, MAX_SPEED, MIDI_CHANNEL_MAX, MidiEvent, VELOCITY_MAX, VOLUME_MAX,
            bytes_to_message, non_note_on_channel,
        },
        midi_file::{self, ChannelTrack},
        note::{Note, NoteKind, NotePitch},
        pattern::{
            self, Block, ClearOption, ClearTarget, Pattern, PatternId, PatternRow, Remap,
            RemapScope,
        },
        project::{Project, SequenceRow},
    },
    engine::{
        effects::{create_chain, default_settings, effect_params, set_saved_param},
        engine::{PlayMode, render_song},
        handle::{ClockSource, EngineCommand, EngineHandle},
    },
    error::{MTrakError, Result},
    plugins,
    tui::{
        constants,
        copy_buffers::CopyBuffers,
        files,
        framework::{
            core_extensions::Boxed,
            dialog::{Dialog, InfoLevel},
            keymap::{HelpSection, Keymap},
            widget::MtrakWidget,
            widgets::container::Container,
        },
        glyphs,
        theme::Theme,
        undo::{UndoAction, UndoStack},
        views::{
            file_browser::{FileBrowser, Submit},
            header::util::{UtilListAction, util_keymap},
            keybindings,
            main_view::{MainAction, MainView, global_keymap},
            rowfall::RowfallView,
        },
    },
};

pub fn column_index_to_note_string_index(column_index: usize) -> Option<usize> {
    if column_index == 0 {
        return Some(0);
    }
    let note_end = constants::EMPTY_NOTE.find('|')?;
    return constants::EMPTY_NOTE
        .char_indices()
        .skip(note_end)
        .filter(|&(_, c)| c != '|')
        .nth(column_index - 1)
        .map(|(i, _)| i);
}

pub struct App {
    pub state: AppState,
    pub terminal: DefaultTerminal,
    pub fps: u16,
    pub root: Container,
    pub dialogs: Vec<Dialog>,
    pub file_browser: FileBrowser,
    rowfall: RowfallView,

    global_keys: Keymap<MainAction>,
    util_keys: Keymap<UtilListAction>,
    held_keys: HashSet<KeyCode>,
    reports_releases: bool,
}

impl App {
    pub fn new(
        terminal: DefaultTerminal,
        fps: u16,
        theme: Theme,
        project: Project,
    ) -> Result<Self> {
        let state = AppState::new(project, theme)?;
        return Ok(Self {
            terminal,
            fps,
            root: Container::new(MainView::new().boxed(), Padding::ZERO),
            dialogs: Vec::new(),
            file_browser: FileBrowser::new(),
            rowfall: RowfallView::new(),
            global_keys: global_keymap(),
            util_keys: util_keymap(),
            held_keys: HashSet::new(),
            reports_releases: false,
            state,
        });
    }
    pub fn run(&mut self) -> Result<bool> {
        let frame_time = Duration::from_secs_f64(1.0 / self.fps as f64);

        let mut timeout = frame_time;
        while event::poll(timeout)? {
            let mut event = event::read()?;
            timeout = Duration::ZERO;
            if let Event::Key(key) = &mut event {
                self.mark_repeat(key);
                if key.kind == KeyEventKind::Release {
                    continue;
                }
            }
            if self.plays_pattern_over_dialog(&event) {
                self.state.play_pattern(self.state.active_pattern);
                continue;
            }
            match self.dialogs.last_mut() {
                Some(dialog) => dialog.handle_event(&mut self.state, &event),
                None if self.rowfall.is_open() => {
                    match matches!(&event, Event::Key(key) if self.util_keys.lookup(key) == Some(UtilListAction::Rowfall))
                    {
                        true => self.rowfall.toggle(&mut self.state),
                        false => {
                            self.rowfall.handle_event(&mut self.state, &event);
                        }
                    }
                    true
                }
                None => {
                    self.file_browser.handle_event(&mut self.state, &event)
                        || self.root.handle_event(&mut self.state, &event)
                }
            };
            self.sync_dialogs();
        }
        if let Some(path) = self.state.project_load_request.take() {
            self.load_project(path)?;
        }
        if std::mem::take(&mut self.state.rowfall_requested) {
            self.rowfall.toggle(&mut self.state);
        }
        self.state.update();
        if self.file_browser.is_open() {
            self.file_browser.update(&mut self.state);
        } else {
            self.root.update(&mut self.state);
        }
        self.rowfall.update(&mut self.state);
        for dialog in &mut self.dialogs {
            dialog.update(&mut self.state);
        }
        self.sync_dialogs();
        self.state.send_changes_to_engine();
        self.terminal.draw(|f| {
            let area = f.area();
            let buf = f.buffer_mut();
            buf.set_style(area, self.state.theme.background);
            let file_browser = &mut self.file_browser;
            if self.rowfall.is_open() {
                self.rowfall.render(&self.state, area, buf);
            } else if file_browser.is_open() {
                file_browser.render(&self.state, area, buf);
            } else {
                self.root.render(&self.state, area, buf);
            }
            if let Some((top, covered)) = self.dialogs.split_last_mut() {
                for dialog in covered {
                    dialog.render_covered(&self.state, area, buf);
                }
                top.render(&self.state, area, buf);
            }
            if glyphs::ascii_mode() {
                glyphs::asciify(f.buffer_mut());
            }
        })?;
        return Ok(!self.state.exit_requested);
    }
    /// Help for every keymap, used by the keybindings screen and keybinds.toml.
    pub fn help_sections(&self) -> Vec<HelpSection> {
        let mut sections = Vec::new();
        self.root.help(&mut sections);
        self.file_browser.help(&mut sections);
        self.rowfall.help(&mut sections);
        Dialog::help(&mut sections);
        sections.push(keybindings::help_section());
        return sections;
    }

    fn load_project(&mut self, path: PathBuf) -> Result<()> {
        let project = match Project::load(path.clone()) {
            Ok(project) => project,
            Err(e) => {
                self.state.report_error(e);
                return Ok(());
            }
        };
        let theme = std::mem::replace(&mut self.state.theme, Theme::monochrome());
        let config = self.state.config.clone();
        self.state.shut_down();
        self.state = AppState::new(project, theme)?;
        self.state.apply_config(config);
        self.state.project_path = Some(path.clone());
        self.root = Container::new(MainView::new().boxed(), Padding::ZERO);
        self.terminal.clear()?;
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        self.state.open_dialog(Dialog::popup(
            InfoLevel::Info,
            "Opened",
            format!("Opened {}", name),
        ));
        return Ok(());
    }
    fn table_dialog_height(&self) -> u8 {
        let terminal_height = self.terminal.size().map(|s| s.height).unwrap_or(24);
        return (terminal_height * 3 / 5)
            .saturating_sub(4)
            .min(u8::MAX as u16) as u8;
    }
    fn plays_pattern_over_dialog(&self, event: &Event) -> bool {
        let (Event::Key(key), Some(dialog)) = (event, self.dialogs.last()) else {
            return false;
        };
        return !dialog.takes_all_keys()
            && self.global_keys.lookup(key) == Some(MainAction::PlayPattern);
    }

    /// Marks presses of keys that are still held as repeats.
    fn mark_repeat(&mut self, key: &mut KeyEvent) {
        match key.kind {
            KeyEventKind::Release => {
                self.reports_releases = true;
                self.held_keys.remove(&key.code);
            }
            KeyEventKind::Press if self.reports_releases => {
                if !self.held_keys.insert(key.code) {
                    key.kind = KeyEventKind::Repeat;
                }
            }
            _ => {}
        }
    }

    fn sync_dialogs(&mut self) {
        self.dialogs.retain(|d| !d.is_closed());
        self.dialogs.extend(self.state.take_pending_dialogs());
        self.state.errors.extend(plugins::take_reported_errors());
        for error in self.state.errors.drain(..) {
            self.dialogs.push(Dialog::popup(
                InfoLevel::Warning,
                error.title(),
                error.to_string(),
            ));
        }
        if std::mem::take(&mut self.state.help_requested) {
            self.dialogs.push(keybindings::keybindings_dialog(
                self.help_sections(),
                self.table_dialog_height(),
            ));
        }
        if std::mem::take(&mut self.state.commands_requested) {
            self.dialogs
                .push(keybindings::commands_dialog(self.table_dialog_height()));
        }
        if let Some(on_submit) = self.state.save_file_request.take() {
            self.file_browser
                .save_file(on_submit.0, on_submit.1, on_submit.2, on_submit.3);
        } else if let Some(on_submit) = self.state.open_file_request.take() {
            self.file_browser
                .open_file(on_submit.0, on_submit.1, on_submit.2, on_submit.3);
        }
    }
}
const EVENT_HISTORY_MAX: usize = 256;
const NOTIFICATION_DURATION: Duration = Duration::from_secs(5);

#[derive(Clone, Copy)]
pub struct ChannelHit {
    pub at: Instant,
    pub velocity: u8,
}

#[derive(Clone, Copy)]
pub struct CursorJump {
    pub block: Block,
    pub column: Option<u8>,
}
fn edited_column(previous: &Note, new: &Note) -> u8 {
    if previous.kind != new.kind {
        return 0;
    }
    if previous.instrument_id != new.instrument_id {
        return 1;
    }
    if previous.velocity != new.velocity {
        return 2;
    }
    return 4;
}

enum AppStateAction {
    EditCell {
        pattern: PatternId,
        row: usize,
        track: usize,
        previous_cell: Note,
        new_cell: Note,
    },
    EditBlock {
        pattern: PatternId,
        block: Block,
        other_cells: Vec<PatternRow>,
    },
    EditPattern {
        pattern: PatternId,
        other: Pattern,
    },
    EditSequence {
        previous: Vec<SequenceRow>,
        new: Vec<SequenceRow>,
    },
    SetSpeed {
        previous: u8,
        new: u8,
    },
    ChangeLength {
        pattern: PatternId,
        previous: u16,
        new: u16,
        removed_rows: Vec<PatternRow>,
    },
    SetBpm {
        previous: u8,
        new: u8,
    },
    SwapInstruments {
        a: u8,
        b: u8,
    },
    /// Several actions that undo and redo as one, staying on the pattern that's open.
    Group(Vec<AppStateAction>),
}
impl AppStateAction {
    fn apply(&mut self, state: &mut AppState, undo: bool) {
        match self {
            AppStateAction::EditCell {
                pattern,
                row,
                track,
                previous_cell,
                new_cell,
            } => {
                let cell = if undo { previous_cell } else { new_cell };
                state.active_pattern = *pattern;
                state.pattern_mut(*pattern).set_event(*row, *track, *cell);
            }
            AppStateAction::EditBlock {
                pattern,
                block,
                other_cells,
            } => {
                state.active_pattern = *pattern;
                state.pattern_mut(*pattern).swap_block(*block, other_cells);
            }
            AppStateAction::EditPattern { pattern, other } => {
                state.active_pattern = *pattern;
                state.pattern_mut(*pattern).swap_content(other);
            }
            AppStateAction::EditSequence { previous, new } => {
                let (previous, new) = (&*previous, &*new);
                let sequence = if undo { previous } else { new };
                state.sequence_changed = true;
                state.project.sequence = sequence.clone();
                let changed = previous
                    .iter()
                    .zip(new)
                    .position(|(a, b)| a != b)
                    .unwrap_or(previous.len().min(new.len()));
                state.active_sequence_index = changed.min(sequence.len() - 1);
            }
            AppStateAction::SetSpeed { previous, new } => {
                let speed = if undo { *previous } else { *new };
                state.project.speed = speed;
                state.engine.set_speed(speed);
            }
            AppStateAction::ChangeLength {
                pattern,
                previous,
                new,
                removed_rows,
            } => {
                state.active_pattern = *pattern;
                let target = state.pattern_mut(*pattern);
                if !undo {
                    target.set_length(*new);
                    return;
                }
                target.set_length(*previous);
                for (row, removed) in target.rows.iter_mut().skip(*new as usize).zip(removed_rows) {
                    row.tracks = removed.tracks.clone();
                }
            }
            AppStateAction::SetBpm { previous, new } => {
                let bpm = if undo { *previous } else { *new };
                state.project.bpm = bpm;
                state.engine.set_bpm(bpm);
            }
            AppStateAction::SwapInstruments { a, b } => {
                state.project.instruments.swap(*a as usize, *b as usize);
                state.send_instrument(*a);
                state.send_instrument(*b);
            }
            AppStateAction::Group(actions) => {
                let active = state.active_pattern;
                if undo {
                    actions.iter_mut().rev().for_each(|a| a.apply(state, true));
                } else {
                    actions.iter_mut().for_each(|a| a.apply(state, false));
                }
                state.active_pattern = active;
            }
        }
    }
    fn cursor_jump(&self) -> Option<CursorJump> {
        return match self {
            AppStateAction::EditCell {
                row,
                track,
                previous_cell,
                new_cell,
                ..
            } => Some(CursorJump {
                block: Block {
                    track: *track as u8,
                    width: 1,
                    row: *row as u16,
                    height: 1,
                },
                column: Some(edited_column(previous_cell, new_cell)),
            }),
            AppStateAction::EditBlock { block, .. } => Some(CursorJump {
                block: *block,
                column: None,
            }),
            AppStateAction::Group(actions) => actions.iter().find_map(|a| a.cursor_jump()),
            _ => None,
        };
    }
}
impl UndoAction for AppStateAction {
    type State = AppState;

    fn do_action(&mut self, state: &mut Self::State) {
        self.apply(state, false);
    }

    fn undo_action(&mut self, state: &mut Self::State) {
        self.apply(state, true);
    }
}
/// Where a MIDI input connection sends what it receives.
struct InputRoute {
    notes: Option<Sender<Message>>,
    clock: Option<Sender<EngineCommand>>,
}
pub struct AppState {
    /// The settings this session uses: config.toml with the command line options applied, and
    /// any changes from the Config dialog.
    pub config: Config,
    project: Project,
    pub engine: EngineHandle,
    pub midi_in_client: Option<MidiInput>,
    pub midi_out_client: Option<MidiOutput>,
    pub theme: Theme,
    pub exit_requested: bool,

    pub active_sequence_index: usize,
    pub active_pattern: PatternId,
    pub active_in_port: Option<MidiInputPort>,
    pub active_clock_port: Option<MidiInputPort>,
    pub active_out_port: Option<MidiOutputPort>,
    pub line_add: u8,
    pub active_instrument: u8,
    pub event_history: VecDeque<MidiEvent>,
    pub channel_hits: [Option<ChannelHit>; MIDI_CHANNEL_MAX as usize + 1],
    pub current_octave: u8,
    pub recording: bool,
    /// The pattern and first and last row of the block loop playing, or last played.
    pub loop_block: Option<(PatternId, usize, usize)>,
    pub header_collapsed: bool,
    /// Where the project was last loaded from or saved to, so saving again skips the browser.
    pub project_path: Option<PathBuf>,
    pub copy_buffers: CopyBuffers,
    pub notification: Option<String>,
    midi_in_connections: Vec<MidiInputConnection<InputRoute>>,
    midi_in_sender: Sender<Message>,
    midi_in_receiver: Receiver<Message>,
    pending_midi_input: Vec<Message>,
    learning: Option<LearnTarget>,
    undo_stack: UndoStack<AppStateAction>,
    cursor_jump: Option<CursorJump>,
    has_changes: bool,
    saved_position: u64,
    notified_at: Instant,
    time: Duration,
    pending_dialogs: Vec<Dialog>,
    help_requested: bool,
    commands_requested: bool,
    rowfall_requested: bool,
    clear_request: Option<(ClearOption, ClearTarget, Option<u8>)>,
    remap_request: Option<(RemapScope, Remap, bool)>,
    project_load_request: Option<PathBuf>,
    open_file_request: Option<(Box<Submit>, PathBuf, String, Vec<String>)>, //starting directory, title, extension filters
    save_file_request: Option<(Box<Submit>, PathBuf, String, Vec<String>)>, //starting directory, title, extension filters
    changed_patterns: HashSet<PatternId>,
    sequence_changed: bool,
    errors: Vec<MTrakError>,
    playback_start_time: Option<Instant>,
}
impl AppState {
    pub fn new(project: Project, theme: Theme) -> Result<Self> {
        let mut errors = Vec::new();
        let midi_in_client = match MidiInput::new(TITLE) {
            Ok(client) => Some(client),
            Err(e) => {
                errors.push(e.into());
                None
            }
        };
        let midi_out_client = match MidiOutput::new(TITLE) {
            Ok(client) => Some(client),
            Err(e) => {
                errors.push(e.into());
                None
            }
        };
        let (midi_in_sender, midi_in_receiver) = mpsc::channel();
        let changed_patterns = (0..project.patterns.get_patterns().len() as u8)
            .map(PatternId)
            .collect();
        let mut state = Self {
            config: Config::default(),
            project,
            engine: EngineHandle::spawn()?,
            notification: None,
            notified_at: Instant::now(),
            theme,
            has_changes: false,
            saved_position: 0,
            exit_requested: false,
            active_sequence_index: 0,
            active_in_port: None,
            active_clock_port: None,
            active_out_port: None,
            midi_in_client,
            midi_in_connections: Vec::new(),
            midi_in_sender,
            midi_in_receiver,
            pending_midi_input: vec![],
            learning: None,
            midi_out_client,
            time: Duration::ZERO,
            playback_start_time: None,
            active_instrument: 0,
            active_pattern: PatternId(0),
            current_octave: 4,
            recording: false,
            loop_block: None,
            header_collapsed: false,
            project_path: None,
            line_add: 1,
            pending_dialogs: Vec::new(),
            changed_patterns,
            event_history: VecDeque::new(),
            channel_hits: [None; MIDI_CHANNEL_MAX as usize + 1],
            sequence_changed: true,
            open_file_request: None,
            save_file_request: None,
            errors,
            copy_buffers: CopyBuffers::new(),
            undo_stack: UndoStack::new(),
            cursor_jump: None,
            help_requested: false,
            commands_requested: false,
            rowfall_requested: false,
            clear_request: None,
            remap_request: None,
            project_load_request: None,
        };
        for channel in 0..state.project.instruments.len() {
            state.send_instrument(channel as u8);
        }
        state.engine.set_transpose(state.project.transpose);
        state.engine.set_bpm(state.project.bpm);
        state.engine.set_speed(state.project.speed);
        state
            .engine
            .set_global_velocity(state.project.global_velocity);
        state.engine.set_midi_clock(state.project.send_midi_clock);
        state.engine.set_metronome(state.project.metronome);
        state.restore_midi_output();
        state.restore_midi_input();
        state.restore_clock_input();
        return Ok(state);
    }
    pub fn update(&mut self) {
        let now = Instant::now();
        if let Some(p) = self.playback_start_time
            && self.engine.status().play_mode() != PlayMode::Paused
        {
            let time = p.elapsed();
            self.time = time;
        }
        if self.notified_at.elapsed() >= NOTIFICATION_DURATION {
            self.notification = None;
        }
        let events: Vec<MidiEvent> = self.engine.drain_events().collect();
        for event in events {
            //ignore midi clock messages to avoid UI clutter
            if matches!(event, MidiEvent::Message(Message::TimingClock)) {
                continue;
            }
            self.record_hits(&event, now);
            if self.event_history.len() == EVENT_HISTORY_MAX {
                self.event_history.pop_front();
            }
            self.event_history.push_back(event);
        }
        self.pending_midi_input = self.midi_in_receiver.try_iter().collect();
        self.learn_cc();

        let status = self.engine.status();
        if status.play_mode() == PlayMode::Paused {
            return;
        }

        if status.pattern() as u8 != self.active_pattern.0 {
            self.active_pattern.0 = status.pattern() as u8;
        }
    }
    /// The input port for a choice in a port list that starts with a "none" entry.
    pub fn input_port_for_choice(&self, choice: usize) -> Option<MidiInputPort> {
        let index = choice.checked_sub(1)?;
        return self.midi_in_client.as_ref()?.ports().get(index).cloned();
    }
    /// Takes on the settings this session uses, connecting the default ports if the project
    /// has none. The theme is built separately, since building it can fail.
    pub fn apply_config(&mut self, config: Config) {
        glyphs::set_ascii_mode(config.ascii_mode);
        self.config = config;
        self.use_default_ports();
    }

    /// Connects the default ports from config.toml for a project that doesn't name its own.
    pub fn use_default_ports(&mut self) {
        if self.project.midi_output.is_none()
            && let Some(name) = self.config.midi_output.clone()
        {
            self.project.midi_output = Some(name);
            self.restore_midi_output();
        }
        if self.project.midi_input.is_none()
            && let Some(name) = self.config.midi_input.clone()
        {
            self.project.midi_input = Some(name);
            self.restore_midi_input();
        }
    }
    pub fn set_midi_input(&mut self, port: Option<MidiInputPort>) -> Result<()> {
        let name = self
            .midi_in_client
            .as_ref()
            .map(|client| port.as_ref().and_then(|p| client.port_name(p).ok()));
        if let Some(name) = name
            && name != self.project.midi_input
        {
            self.project_mut().midi_input = name;
        }
        if port == self.active_in_port {
            return Ok(());
        }
        self.active_in_port = port;
        return self.reconnect_inputs();
    }
    pub fn set_midi_output(&mut self, port: Option<MidiOutputPort>) {
        let name = self
            .midi_out_client
            .as_ref()
            .map(|client| port.as_ref().and_then(|p| client.port_name(p).ok()));
        if let Some(name) = name
            && name != self.project.midi_output
        {
            self.project_mut().midi_output = name;
        }
        self.engine.set_output_port(port.clone());
        self.active_out_port = port;
    }
    /// Picks the clock input: `0` is internal, otherwise an input port index plus one.
    pub fn set_midi_sync(&mut self, choice: usize) -> Result<()> {
        let port = self.input_port_for_choice(choice);
        return self.set_clock_input(port);
    }
    pub fn active_clock_name(&self) -> Option<String> {
        let port = self.active_clock_port.as_ref()?;
        return self.midi_in_client.as_ref()?.port_name(port).ok();
    }
    pub fn set_midi_clock(&mut self, enabled: bool) {
        self.project_mut().send_midi_clock = enabled;
        self.engine.set_midi_clock(enabled);
    }
    pub fn set_midi_velocity_record(&mut self, enabled: bool) {
        self.project_mut().record_input_velocity = enabled;
    }
    /// Turns soft thru on or off, for this session and in config.toml.
    pub fn set_soft_thru(&mut self, enabled: bool) -> Result<()> {
        if self.config.soft_thru == enabled {
            return Ok(());
        }
        self.config.soft_thru = enabled;
        let path = files::get_config_file_path()?;
        let mut saved = Config::load(&path)?;
        saved.soft_thru = enabled;
        return saved.save(&path);
    }
    /// Sends a CC, bend, aftertouch or program change from the MIDI input to the active
    /// instrument, while soft thru is on.
    pub fn play_thru(&self, message: Message) {
        if !self.config.soft_thru {
            return;
        }
        let channel = Channel::from_u8(self.active_instrument).unwrap();
        if let Some(message) = non_note_on_channel(message, channel) {
            self.engine.send_event(MidiEvent::Message(message));
        }
    }
    pub fn get_midi_in_port_names(&self) -> Vec<String> {
        let Some(client) = &self.midi_in_client else {
            return vec![];
        };
        return client
            .ports()
            .iter()
            .map(|p| client.port_name(p).unwrap_or(p.id()))
            .collect::<Vec<String>>();
    }
    pub fn get_midi_out_port_names(&self) -> Vec<String> {
        let Some(client) = &self.midi_out_client else {
            return vec![];
        };
        return client
            .ports()
            .iter()
            .map(|p| client.port_name(p).unwrap_or(p.id()))
            .collect::<Vec<String>>();
    }

    pub fn project(&self) -> &Project {
        return &self.project;
    }
    pub fn project_mut(&mut self) -> &mut Project {
        self.has_changes = true;
        return &mut self.project;
    }
    pub fn active_pattern(&self) -> &Pattern {
        return self
            .project
            .patterns
            .get_pattern_by_id(self.active_pattern)
            .unwrap();
    }
    pub fn active_pattern_mut(&mut self) -> &mut Pattern {
        self.has_changes = true;
        return self.pattern_mut(self.active_pattern);
    }
    pub fn copy_buffers_and_active_pattern(&mut self) -> (&mut CopyBuffers, &Pattern) {
        let pattern = self
            .project
            .patterns
            .get_pattern_by_id(self.active_pattern)
            .unwrap();
        return (&mut self.copy_buffers, pattern);
    }
    pub fn can_undo(&self) -> bool {
        return self.undo_stack.can_undo();
    }
    pub fn can_redo(&self) -> bool {
        return self.undo_stack.can_redo();
    }
    pub fn undo(&mut self) -> bool {
        let undone = self
            .with_history(|history, state| history.undo(state).map(AppStateAction::cursor_jump));
        let Some(jump) = undone else {
            return false;
        };
        self.cursor_jump = jump;
        return true;
    }
    pub fn redo(&mut self) -> bool {
        let redone = self
            .with_history(|history, state| history.redo(state).map(AppStateAction::cursor_jump));
        let Some(jump) = redone else {
            return false;
        };
        self.cursor_jump = jump;
        return true;
    }
    pub fn take_cursor_jump(&mut self) -> Option<CursorJump> {
        return self.cursor_jump.take();
    }
    /// `block` has to cover every cell `edit` changes, or undo won't restore the rest.
    pub fn edit_block<R>(
        &mut self,
        block: Block,
        edit: impl FnOnce(&mut CopyBuffers, &mut Pattern) -> R,
    ) -> R {
        let (buffers, pattern) = self.copy_buffers_and_active_pattern_mut();
        let previous_cells = pattern.read_block(block);
        let result = edit(buffers, pattern);
        let new_cells = pattern.read_block(block);
        if !pattern::same_cells(&previous_cells, &new_cells) {
            self.track(AppStateAction::EditBlock {
                pattern: self.active_pattern,
                block,
                other_cells: previous_cells,
            });
        }
        return result;
    }
    pub fn edit_pattern<R>(&mut self, edit: impl FnOnce(&mut CopyBuffers, &mut Pattern) -> R) -> R {
        let (buffers, pattern) = self.copy_buffers_and_active_pattern_mut();
        let previous = pattern.clone();
        let result = edit(buffers, pattern);
        if !previous.same_content(pattern) {
            self.track(AppStateAction::EditPattern {
                pattern: self.active_pattern,
                other: previous,
            });
        }
        return result;
    }
    pub fn change_speed(&mut self, increase: bool) {
        let previous = self.project.speed;
        let new = if increase {
            previous.saturating_add(1).min(MAX_SPEED)
        } else {
            previous.saturating_sub(1).max(1)
        };
        if new != previous {
            self.track_and_do(AppStateAction::SetSpeed { previous, new });
        }
    }
    pub fn change_length(&mut self, increase: bool) {
        let (_, pattern) = self.copy_buffers_and_active_pattern_mut();
        let previous = pattern.row_count();
        let removed_rows = if increase {
            pattern.increase_length();
            Vec::new()
        } else {
            pattern.decrease_length()
        };
        let new = pattern.row_count();
        if new != previous {
            self.track(AppStateAction::ChangeLength {
                pattern: self.active_pattern,
                previous,
                new,
                removed_rows,
            });
        }
    }
    pub fn set_track_name(&mut self, track: u8, name: &str) {
        let name = name.trim();
        if self.project.track_names[track as usize] != name {
            self.project_mut().track_names[track as usize] = name.to_owned();
        }
    }
    pub fn open_dialog(&mut self, dialog: Dialog) {
        self.pending_dialogs.push(dialog);
    }
    /// The dialogs opened since the last call, in the order they were opened.
    pub fn take_pending_dialogs(&mut self) -> Vec<Dialog> {
        return std::mem::take(&mut self.pending_dialogs);
    }
    pub fn notify(&mut self, notification: impl Into<String>) {
        self.notification = Some(notification.into());
        self.notified_at = Instant::now();
    }
    pub fn time(&self) -> Duration {
        return self.time;
    }
    pub fn request_open_file(
        &mut self,
        on_submit: impl FnOnce(&mut AppState, PathBuf) -> Result<()> + 'static,
        start_directory: PathBuf,
        title: impl Into<String>,
        extensions: Vec<String>,
    ) {
        self.open_file_request = Some((
            Box::new(on_submit),
            start_directory,
            title.into(),
            extensions,
        ));
    }
    pub fn request_save_file(
        &mut self,
        on_submit: impl FnOnce(&mut AppState, PathBuf) -> Result<()> + 'static,
        start_directory: PathBuf,
        title: impl Into<String>,
        extensions: Vec<String>,
    ) {
        self.save_file_request = Some((
            Box::new(on_submit),
            start_directory,
            title.into(),
            extensions,
        ));
    }
    /// Channels that send nothing get no track.
    pub fn export_midi_file(&self, path: &Path) -> Result<()> {
        let song = render_song(&self.project);
        let channels: Vec<ChannelTrack> = song
            .messages
            .into_iter()
            .enumerate()
            .filter(|(_, messages)| !messages.is_empty())
            .map(|(channel, messages)| {
                let name = &self.project.instruments[channel].name;
                ChannelTrack {
                    name: match name.is_empty() {
                        true => format!("Instrument {channel:X}"),
                        false => format!("{channel:X} {name}"),
                    },
                    messages,
                }
            })
            .collect();
        let name = self.project.name.as_deref().unwrap_or(TITLE);
        fs::write(path, midi_file::write(name, &song.tempos, &channels))?;
        return Ok(());
    }

    pub fn save_project(&mut self, path: PathBuf) -> Result<()> {
        self.project.save(path.clone())?;
        self.has_changes = false;
        self.saved_position = self.undo_stack.position();
        self.project_path = Some(path);
        self.notify("SAVED");
        return Ok(());
    }
    pub fn request_project_load(&mut self, path: PathBuf) {
        self.project_load_request = Some(path);
    }
    /// Hands an error to the app, which shows it in a warning dialog.
    pub fn report_error(&mut self, error: MTrakError) {
        self.errors.push(error);
    }
    pub fn request_help(&mut self) {
        self.help_requested = true;
    }
    pub fn request_commands(&mut self) {
        self.commands_requested = true;
    }
    pub fn request_rowfall(&mut self) {
        self.rowfall_requested = true;
    }
    pub fn request_exit(&mut self) {
        self.exit_requested = true;
    }

    pub fn next_instrument(&mut self) -> u8 {
        self.active_instrument = self
            .active_instrument
            .saturating_add(1)
            .clamp(0, MIDI_CHANNEL_MAX);
        return self.active_instrument;
    }
    pub fn prev_instrument(&mut self) -> u8 {
        self.active_instrument = self.active_instrument.saturating_sub(1);
        return self.active_instrument;
    }
    pub fn increase_line_add(&mut self) {
        self.line_add = self.line_add.saturating_add(1);
    }

    pub fn decrease_line_add(&mut self) {
        self.line_add = self.line_add.saturating_sub(1);
    }
    pub fn request_clear(
        &mut self,
        option: ClearOption,
        target: ClearTarget,
        instrument: Option<u8>,
    ) {
        self.clear_request = Some((option, target, instrument));
    }
    pub fn take_clear_request(&mut self) -> Option<(ClearOption, ClearTarget, Option<u8>)> {
        return self.clear_request.take();
    }
    /// Asks the pattern editor to remap the cells in `scope`, as it knows the cursor and the
    /// marked block. `swap_settings` also swaps the settings of the two instruments.
    pub fn request_remap(&mut self, scope: RemapScope, remap: Remap, swap_settings: bool) {
        self.remap_request = Some((scope, remap, swap_settings));
    }
    pub fn take_remap_request(&mut self) -> Option<(RemapScope, Remap, bool)> {
        return self.remap_request.take();
    }
    /// Remaps `block` of the open pattern, or every pattern if `None`, and swaps the settings of
    /// an instrument remap's two instruments if asked, all as one undo step. Returns how many
    /// cells changed.
    pub fn remap(&mut self, block: Option<Block>, remap: Remap, swap_settings: bool) -> usize {
        let mut changed = 0;
        let mut actions = Vec::new();
        match block {
            Some(block) => {
                let pattern = self.active_pattern;
                let previous = self.active_pattern().read_block(block);
                let cells = remap.apply(self.pattern_mut(pattern), block);
                if cells > 0 {
                    changed += cells;
                    actions.push(AppStateAction::EditBlock {
                        pattern,
                        block,
                        other_cells: previous,
                    });
                }
            }
            None => {
                for id in 0..self.project.patterns.get_patterns().len() {
                    let id = PatternId(id as u8);
                    let Some(pattern) = self.project.patterns.get_pattern_by_id(id) else {
                        continue;
                    };
                    let mut remapped = pattern.clone();
                    let cells = remap.apply(&mut remapped, pattern.block());
                    if cells == 0 {
                        continue;
                    }
                    changed += cells;
                    let previous = std::mem::replace(self.pattern_mut(id), remapped);
                    actions.push(AppStateAction::EditPattern {
                        pattern: id,
                        other: previous,
                    });
                }
            }
        }
        if let Remap::Instrument { from, to } = remap
            && swap_settings
            && from != to
        {
            let mut swap = AppStateAction::SwapInstruments { a: from, b: to };
            swap.apply(self, false);
            actions.push(swap);
        }
        match actions.len() {
            0 => {}
            1 => self.track(actions.remove(0)),
            _ => self.track(AppStateAction::Group(actions)),
        }
        return changed;
    }
    pub fn next_pattern(&mut self) {
        let track_count = self.active_pattern().track_count;
        self.active_pattern.0 = self.active_pattern.0.saturating_add(1);
        self.ensure_pattern(self.active_pattern, track_count);
        self.switch_playing_pattern();
    }

    pub fn prev_pattern(&mut self) {
        let track_count = self.active_pattern().track_count;
        self.active_pattern.0 = self.active_pattern.0.saturating_sub(1);
        self.ensure_pattern(self.active_pattern, track_count);
        self.switch_playing_pattern();
    }

    /// Moves the sequence cursor and shows the pattern at that position.
    pub fn show_sequence(&mut self, index: usize) {
        let Some(row) = self.project.sequence.get(index) else {
            return;
        };
        self.active_pattern = row.pattern_id;
        self.active_sequence_index = index;
    }
    /// Moves the sequence cursor, jumping playback there while the song plays.
    pub fn select_sequence(&mut self, index: usize) {
        if self.project.sequence.get(index).is_none() {
            return;
        }
        self.show_sequence(index);
        if matches!(self.engine.status().play_mode(), PlayMode::Song) {
            self.send_changes_to_engine();
            self.engine.jump_to_sequence(index);
        }
    }
    pub fn change_sequence_pattern(&mut self, index: usize, increase: bool) {
        let id = self.edit_sequence(|project| {
            let row = &mut project.sequence[index];
            if increase {
                row.increase_pattern()
            } else {
                row.decrease_pattern()
            }
        });
        let track_count = self.active_pattern().track_count;
        self.ensure_pattern(id, track_count);
        self.active_pattern = id;
    }
    pub fn change_sequence_repeats(&mut self, index: usize, increase: bool) {
        self.edit_sequence(|project| {
            let row = &mut project.sequence[index];
            if increase {
                row.increase_repeats();
            } else {
                row.decrease_repeats();
            }
        });
    }

    pub fn insert_sequence(&mut self, index: usize, pattern_id: PatternId) {
        self.edit_sequence(|project| project.insert_sequence(index, pattern_id));
    }
    pub fn delete_sequence(&mut self, index: usize) -> usize {
        return self.edit_sequence(|project| project.delete_sequence(index));
    }

    pub fn play_song(&mut self, sequence_index: usize) {
        self.send_all_to_engine();
        self.engine.play_song(sequence_index);
        self.playback_start_time = Some(Instant::now());
    }

    pub fn play_pattern(&mut self, id: PatternId) {
        self.send_all_to_engine();
        self.engine.play_pattern(id);
        self.playback_start_time = Some(Instant::now());
    }

    pub fn play_block(&mut self, first_row: usize, last_row: usize) {
        self.send_all_to_engine();
        self.engine
            .play_block(self.active_pattern, first_row, last_row);
        self.loop_block = Some((self.active_pattern, first_row, last_row));
        self.playback_start_time = Some(Instant::now());
    }
    pub fn set_octave(&mut self, octave: u8) {
        self.current_octave = octave.clamp(0, 7);
        self.notify(format!("OCT {}", self.current_octave));
    }
    pub fn enter_key(&mut self, track: usize, row: usize, key: KeyEvent) -> Option<NotePitch> {
        let pitch = self.play_key(track, key)?;
        let instrument = self.active_instrument;
        self.enter_note(instrument, track, row, pitch, None);
        return Some(pitch);
    }
    pub fn enter_note(
        &mut self,
        instrument: u8,
        track: usize,
        row: usize,
        pitch: NotePitch,
        vel: Option<u8>,
    ) {
        self.edit_event(row, track, |note| {
            note.kind = NoteKind::On(pitch);
            note.instrument_id = Some(instrument);
            note.velocity = vel.or(note.velocity);
        });
    }
    pub fn is_live_recording(&self) -> bool {
        return self.recording && self.engine.status().play_mode() != PlayMode::Paused;
    }
    pub fn record_note(&mut self, track: usize, pitch: NotePitch, vel: Option<u8>) {
        let (pattern, row) = self.engine.status().record_position();
        let pattern = PatternId(pattern as u8);
        let instrument = self.active_instrument;
        self.edit_event_in(pattern, row, track, |note| {
            note.kind = NoteKind::On(pitch);
            note.instrument_id = Some(instrument);
            note.velocity = vel.or(note.velocity);
        });
        self.engine.skip_recorded_note(pattern, row, track);
    }
    pub fn play_key(&self, track: usize, key: KeyEvent) -> Option<NotePitch> {
        if !key.modifiers.is_empty() {
            return None;
        }
        let Char(c) = key.code else {
            return None;
        };
        let note = self.key_to_note_pitch(c)?;

        if key.kind != KeyEventKind::Repeat {
            self.play_note(track, self.active_instrument, note, VELOCITY_MAX);
        }
        return Some(note);
    }
    pub fn play_note(&self, track: usize, instrument: u8, pitch: NotePitch, velocity: u8) {
        self.engine.play_note(track, instrument, pitch, velocity);
    }

    /// Applies `edit` to the event at `row` in `track` of the active pattern.
    pub fn edit_event(&mut self, row: usize, track: usize, edit: impl FnOnce(&mut Note)) {
        self.edit_event_in(self.active_pattern, row, track, edit);
    }

    pub fn edit_event_in(
        &mut self,
        pattern: PatternId,
        row: usize,
        track: usize,
        edit: impl FnOnce(&mut Note),
    ) {
        let Some(&previous_cell) = self
            .project
            .patterns
            .get_pattern_by_id(pattern)
            .and_then(|p| p.get_event(row, track))
        else {
            return;
        };
        let mut new_cell = previous_cell;
        edit(&mut new_cell);
        if new_cell == previous_cell {
            return;
        }
        self.track_and_do(AppStateAction::EditCell {
            pattern,
            row,
            track,
            previous_cell,
            new_cell,
        });
    }

    pub fn enter_instrument(&mut self, track_index: usize, row_index: usize, instrument: u8) {
        if instrument > MIDI_CHANNEL_MAX {
            return;
        };
        self.edit_event(row_index, track_index, |note| {
            note.instrument_id = Some(instrument)
        });
    }

    pub fn enter_volume(&mut self, track_index: usize, row_index: usize, volume: u8) {
        if volume > VOLUME_MAX {
            return;
        };
        self.edit_event(row_index, track_index, |note| note.velocity = Some(volume));
    }

    pub fn enter_command(
        &mut self,
        track_index: usize,
        row_index: usize,
        command: crate::data::commands::Command,
    ) {
        let instrument = self.active_instrument;
        self.edit_event(row_index, track_index, |note| {
            note.command = command;
            if note.command.kind != CommandKind::None {
                note.instrument_id = Some(instrument);
            }
        });
    }

    pub fn increase_bpm(&mut self) {
        self.set_bpm(self.project.bpm.saturating_add(1));
    }

    pub fn decrease_bpm(&mut self) {
        self.set_bpm(self.project.bpm.saturating_sub(1).max(1));
    }

    pub fn set_metronome(&mut self, metronome: Metronome) {
        self.project_mut().metronome = metronome;
        self.engine.set_metronome(metronome);
    }

    pub fn toggle_recording(&mut self) {
        self.recording = !self.recording;
        self.engine.set_recording(self.recording);
    }

    pub fn set_global_velocity(&mut self, velocity: u8) {
        self.project_mut().global_velocity = velocity;
        self.engine.set_global_velocity(velocity);
    }

    pub fn set_global_volume(&mut self, channel: u8, vol: u8) {
        self.project_mut().instruments[channel as usize].volume = vol;
        self.engine.set_global_volume(channel, vol);
    }
    pub fn set_transpose(&mut self, transpose: i8) {
        self.project_mut().transpose = transpose;
        self.engine.set_transpose(transpose);
    }
    pub fn set_instrument_transpose(&mut self, channel: u8, transpose: i8) {
        self.project_mut().instruments[channel as usize].transpose = transpose;
        self.engine.set_channel_transpose(channel, transpose);
    }
    pub fn set_default_cc(&mut self, channel: u8, control: u8) {
        self.project_mut().instruments[channel as usize].default_cc = control;
        self.engine.set_default_cc(channel, control);
    }
    pub fn set_bend_range(&mut self, channel: u8, range: u8) {
        self.project_mut().instruments[channel as usize].pitch_wheel_range = range;
        self.engine.set_bend_range(channel, range);
    }
    pub fn set_patch(&mut self, channel: u8, patch: Patch) {
        self.project_mut().instruments[channel as usize].patch = patch;
        self.engine.set_patch(channel, patch);
    }
    pub fn add_effect(&mut self, channel: u8, kind: impl Into<EffectKind>) {
        let settings = default_settings(kind);
        self.project_mut().instruments[channel as usize]
            .effects
            .push(settings.clone());
        self.engine.add_effect(channel, settings);
    }
    pub fn remove_effect(&mut self, channel: u8, effect: usize) {
        if effect >= self.project.instruments[channel as usize].effects.len() {
            return;
        }
        self.project_mut().instruments[channel as usize]
            .effects
            .remove(effect);
        self.engine.remove_effect(channel, effect);
    }
    pub fn move_effect(&mut self, channel: u8, from: usize, to: usize) {
        let count = self.project.instruments[channel as usize].effects.len();
        if from >= count || to >= count || from == to {
            return;
        }
        let effects = &mut self.project_mut().instruments[channel as usize].effects;
        let settings = effects.remove(from);
        effects.insert(to, settings);
        self.engine.move_effect(channel, from, to);
    }
    pub fn set_effect_enabled(&mut self, channel: u8, effect: usize, enabled: bool) {
        let Some(settings) = self.project.instruments[channel as usize]
            .effects
            .get(effect)
        else {
            return;
        };
        if settings.enabled == enabled {
            return;
        }
        self.project_mut().instruments[channel as usize].effects[effect].enabled = enabled;
        self.engine.set_effect_enabled(channel, effect, enabled);
    }
    /// Changes one parameter of an effect without rebuilding the chain, so the effect keeps
    /// what it's playing.
    pub fn set_effect_param(&mut self, channel: u8, effect: usize, param: usize, value: u8) {
        let Some(settings) = self.project.instruments[channel as usize]
            .effects
            .get(effect)
        else {
            return;
        };
        let mut settings = settings.clone();
        let Some(value) = set_saved_param(&mut settings, param, value) else {
            return;
        };
        self.project_mut().instruments[channel as usize].effects[effect] = settings;
        self.engine.set_effect_param(channel, effect, param, value);
    }
    pub fn set_effect_param_cc(
        &mut self,
        channel: u8,
        effect: usize,
        param: usize,
        cc: Option<u8>,
    ) {
        let Some(settings) = self.project.instruments[channel as usize]
            .effects
            .get(effect)
        else {
            return;
        };
        if param >= effect_params(&settings.kind).len() || settings.param_cc(param) == cc {
            return;
        }
        let cc = cc.map(|cc| cc.min(CC_MAX));
        let ccs = &mut self.project_mut().instruments[channel as usize].effects[effect].param_ccs;
        if ccs.len() <= param {
            ccs.resize(param + 1, None);
        }
        ccs[param] = cc;
        self.engine.set_effect_param_cc(channel, effect, param, cc);
    }
    pub fn is_saved(&self) -> bool {
        return !self.has_changes && self.saved_position == self.undo_stack.position();
    }

    pub fn learning(&self) -> Option<LearnTarget> {
        return self.learning;
    }
    pub fn start_learning(&mut self, target: LearnTarget) {
        self.learning = Some(target);
    }
    pub fn stop_learning(&mut self) {
        self.learning = None;
    }
    /// The learnt CC is taken out of the input, so it doesn't reach the instrument.
    fn learn_cc(&mut self) {
        let Some(target) = self.learning else {
            return;
        };
        let Some(cc) = self
            .pending_midi_input
            .iter()
            .find_map(|message| match message {
                Message::ControlChange(_, cc, _) => Some(*cc),
                _ => None,
            })
        else {
            return;
        };
        self.pending_midi_input.retain(
            |message| !matches!(message, Message::ControlChange(_, number, _) if *number == cc),
        );
        self.learning = None;
        self.set_effect_param_cc(target.instrument, target.effect, target.param, Some(cc));
        let number = match self.config.hex_values {
            true => format!("{cc:02X}"),
            false => cc.to_string(),
        };
        self.notify(format!("CC {number} MAPPED"));
    }
    pub fn drain_midi_input(&mut self) -> Vec<Message> {
        return std::mem::take(&mut self.pending_midi_input);
    }
    fn record_hits(&mut self, event: &MidiEvent, at: Instant) {
        match event {
            MidiEvent::Message(Message::NoteOn(channel, _, velocity)) if *velocity > 0 => {
                self.channel_hits[*channel as usize] = Some(ChannelHit {
                    at,
                    velocity: *velocity,
                });
            }
            MidiEvent::Aggregate(events) => {
                for event in events {
                    self.record_hits(event, at);
                }
            }
            _ => {}
        }
    }
    fn input_port_by_name(&self, name: &str) -> Option<MidiInputPort> {
        let client = self.midi_in_client.as_ref()?;
        return client
            .ports()
            .into_iter()
            .find(|p| client.port_name(p).is_ok_and(|n| n == name));
    }

    fn send_instrument(&self, channel: u8) {
        let instrument = &self.project.instruments[channel as usize];
        self.engine.set_global_volume(channel, instrument.volume);
        self.engine.set_default_cc(channel, instrument.default_cc);
        self.engine
            .set_bend_range(channel, instrument.pitch_wheel_range);
        self.engine.set_patch(channel, instrument.patch);
        self.engine
            .set_channel_transpose(channel, instrument.transpose);
        self.send_effect_chain(channel);
    }
    fn send_effect_chain(&self, channel: u8) {
        let effects = &self.project.instruments[channel as usize].effects;
        self.engine.set_effect_chain(channel, create_chain(effects));
    }
    fn restore_midi_input(&mut self) {
        let Some(name) = self.project.midi_input.clone() else {
            return;
        };
        let port = self.input_port_by_name(&name);
        if port.is_none() {
            self.project.midi_input = None;
        }
        if let Err(e) = self.set_midi_input(port) {
            self.report_error(e);
        }
    }
    fn restore_clock_input(&mut self) {
        let Some(name) = self.project.clock_input.clone() else {
            return;
        };
        let port = self.input_port_by_name(&name);
        if port.is_none() {
            self.project.clock_input = None;
        }
        if let Err(e) = self.set_clock_input(port) {
            self.report_error(e);
        }
    }
    fn restore_midi_output(&mut self) {
        let Some(name) = self.project.midi_output.clone() else {
            return;
        };
        let port = self.midi_out_client.as_ref().and_then(|client| {
            client
                .ports()
                .into_iter()
                .find(|p| client.port_name(p).is_ok_and(|n| n == name))
        });
        if port.is_none() {
            self.project.midi_output = None;
        }
        self.set_midi_output(port);
    }
    fn set_clock_input(&mut self, port: Option<MidiInputPort>) -> Result<()> {
        let name = self
            .midi_in_client
            .as_ref()
            .map(|client| port.as_ref().and_then(|p| client.port_name(p).ok()));
        if let Some(name) = name
            && name != self.project.clock_input
        {
            self.project_mut().clock_input = name;
        }
        self.engine.set_clock_source(match port {
            Some(_) => ClockSource::External,
            None => ClockSource::Internal,
        });
        if port == self.active_clock_port {
            return Ok(());
        }
        self.active_clock_port = port;
        return self.reconnect_inputs();
    }
    /// Reopens the input connections, sharing one when notes and clock use the same port.
    fn reconnect_inputs(&mut self) -> Result<()> {
        for connection in self.midi_in_connections.drain(..) {
            connection.close();
        }
        let shared = self.active_in_port.is_some() && self.active_in_port == self.active_clock_port;
        let mut ports = Vec::new();
        if let Some(port) = &self.active_in_port {
            ports.push((port.clone(), true, shared));
        }
        if let Some(port) = &self.active_clock_port
            && !shared
        {
            ports.push((port.clone(), false, true));
        }
        let mut result = Ok(());
        for (port, notes, clock) in ports {
            let route = InputRoute {
                notes: notes.then(|| self.midi_in_sender.clone()),
                clock: clock.then(|| self.engine.clock_sender()).flatten(),
            };
            match self.connect_input_port(&port, route) {
                Ok(connection) => self.midi_in_connections.push(connection),
                Err(e) => {
                    if notes {
                        self.active_in_port = None;
                        self.project_mut().midi_input = None;
                    }
                    if clock {
                        self.active_clock_port = None;
                        self.project_mut().clock_input = None;
                        self.engine.set_clock_source(ClockSource::Internal);
                    }
                    result = Err(e);
                }
            }
        }
        return result;
    }
    /// Connects to an input port; notes go to the UI, clock and transport to the engine.
    fn connect_input_port(
        &self,
        port: &MidiInputPort,
        route: InputRoute,
    ) -> Result<MidiInputConnection<InputRoute>> {
        return MidiInput::new(TITLE)?
            .connect(
                port,
                TITLE,
                |timestamp, bytes, route| {
                    let command = match *bytes {
                        [0xF8, ..] => EngineCommand::ExternalClock(timestamp),
                        [0xFA, ..] => EngineCommand::ExternalStart,
                        [0xFB, ..] => EngineCommand::ExternalContinue,
                        [0xFC, ..] => EngineCommand::ExternalStop,
                        [0xF2, lsb, msb, ..] => {
                            EngineCommand::ExternalSongPosition(lsb as u16 | (msb as u16) << 7)
                        }
                        [0xF2, ..] | [0xF9..=0xFF, ..] => return,
                        _ => {
                            if let Some(notes) = &route.notes
                                && let Some(message) = bytes_to_message(bytes)
                            {
                                let _ = notes.send(message);
                            }
                            return;
                        }
                    };
                    if let Some(clock) = &route.clock {
                        let _ = clock.send(command);
                    }
                },
                route,
            )
            .map_err(|e| MTrakError::Midi(e.to_string()));
    }
    fn pattern_mut(&mut self, id: PatternId) -> &mut Pattern {
        self.changed_patterns.insert(id);
        return self.project.patterns.get_pattern_by_id_mut(id).unwrap();
    }
    fn copy_buffers_and_active_pattern_mut(&mut self) -> (&mut CopyBuffers, &mut Pattern) {
        self.changed_patterns.insert(self.active_pattern);
        let pattern = self
            .project
            .patterns
            .get_pattern_by_id_mut(self.active_pattern)
            .unwrap();
        return (&mut self.copy_buffers, pattern);
    }
    fn with_history<R>(
        &mut self,
        f: impl FnOnce(&mut UndoStack<AppStateAction>, &mut Self) -> R,
    ) -> R {
        let mut history = std::mem::take(&mut self.undo_stack);
        let result = f(&mut history, self);
        self.undo_stack = history;
        return result;
    }
    fn track_and_do(&mut self, action: AppStateAction) {
        self.with_history(|history, state| history.track_and_do(state, action));
    }
    fn track(&mut self, action: AppStateAction) {
        self.undo_stack.track(action);
    }
    fn edit_sequence<R>(&mut self, edit: impl FnOnce(&mut Project) -> R) -> R {
        let previous = self.project.sequence.clone();
        let result = edit(&mut self.project);
        if self.project.sequence != previous {
            self.sequence_changed = true;
            let new = self.project.sequence.clone();
            self.track(AppStateAction::EditSequence { previous, new });
        }
        return result;
    }
    fn shut_down(&mut self) {
        // the clock input holds an engine sender, so it closes first
        for connection in self.midi_in_connections.drain(..) {
            connection.close();
        }
        self.engine.stop();
        self.engine.shut_down();
    }

    /// While a pattern plays, carries playback on in the active pattern, as in FT2.
    fn switch_playing_pattern(&mut self) {
        if matches!(self.engine.status().play_mode(), PlayMode::Pattern) {
            self.send_changes_to_engine();
            self.engine.switch_pattern(self.active_pattern);
        }
    }

    /// A pattern that doesn't exist yet is made with `track_count` tracks, the count of the
    /// pattern being left.
    fn ensure_pattern(&mut self, id: PatternId, track_count: u8) {
        self.project_mut()
            .patterns
            .create_pattern_id_if_not_exists(id, track_count);
        self.changed_patterns.insert(id);
    }
    fn key_to_note_pitch(&self, key: char) -> Option<NotePitch> {
        let note = constants::PIANO_KEYS_LOWER
            .iter()
            .position(|p| *p == key)
            .or_else(|| {
                constants::PIANO_KEYS_UPPER
                    .iter()
                    .position(|p| *p == key)
                    .map(|n| n + 12)
            })? as u8;
        return Some(NotePitch::new(note + 12 * (self.current_octave + 1)));
    }
    fn send_all_to_engine(&mut self) {
        self.changed_patterns.clear();
        self.sequence_changed = false;
        for (i, pattern) in self.project.patterns.get_patterns().iter().enumerate() {
            self.engine
                .set_pattern(PatternId(i as u8), Arc::clone(pattern));
        }
        self.engine.set_sequence(self.project.sequence.clone());
    }

    fn send_changes_to_engine(&mut self) {
        for id in self.changed_patterns.drain() {
            if let Some(pattern) = self.project.patterns.get_shared_pattern(id) {
                self.engine.set_pattern(id, pattern);
            }
        }
        if self.sequence_changed {
            self.sequence_changed = false;
            self.engine.set_sequence(self.project.sequence.clone());
        }
    }

    fn set_bpm(&mut self, bpm: u8) {
        if bpm == self.project.bpm {
            return;
        }
        self.track_and_do(AppStateAction::SetBpm {
            previous: self.project.bpm,
            new: bpm,
        });
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LearnTarget {
    pub instrument: u8,
    pub effect: usize,
    pub param: usize,
}

/// The active pattern's cells as text, so rendering doesn't format every note each frame.
/// Each cell keeps the note it was formatted from and is only reformatted when that changes.
pub struct TrackCache {
    pattern: Option<PatternId>,
    rows: Vec<TrackCacheRow>,
}

struct TrackCacheRow {
    notes: [Note; constants::MAX_TRACKS as usize],
    tracks: [String; constants::MAX_TRACKS as usize],
}
impl TrackCacheRow {
    fn new(row: &PatternRow) -> Self {
        let notes = std::array::from_fn(|track| cell_note(row, track));
        return Self {
            notes,
            tracks: notes.map(|note| note.to_string()),
        };
    }
    fn sync(&mut self, row: &PatternRow) {
        for (track, (cached, text)) in self.notes.iter_mut().zip(&mut self.tracks).enumerate() {
            let note = cell_note(row, track);
            if *cached != note {
                *cached = note;
                text.clear();
                write!(text, "{note}").unwrap();
            }
        }
    }
}
fn cell_note(row: &PatternRow, track: usize) -> Note {
    return row.tracks.get(track).copied().unwrap_or_else(Note::empty);
}

impl TrackCache {
    pub fn new() -> Self {
        return Self {
            pattern: None,
            rows: Vec::new(),
        };
    }
    /// Brings the cache up to date with the pattern, reformatting only the cells that changed.
    pub fn sync(&mut self, id: PatternId, pattern: &Pattern) {
        if self.pattern != Some(id) {
            self.pattern = Some(id);
            self.rows.clear();
        }
        self.rows.truncate(pattern.rows.len());
        for (index, row) in pattern.rows.iter().enumerate() {
            match self.rows.get_mut(index) {
                Some(cached) => cached.sync(row),
                None => self.rows.push(TrackCacheRow::new(row)),
            }
        }
    }
    pub fn track_lines(&self, track: usize, rows: Range<usize>) -> Vec<Line<'_>> {
        return self.rows[rows]
            .iter()
            .map(|row| Line::raw(row.tracks[track].as_str()))
            .collect();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::effect::BuiltinEffect;

    fn effect_state() -> AppState {
        return AppState::new(Project::empty(), Theme::monochrome()).unwrap();
    }

    fn effect_kinds(state: &AppState) -> Vec<EffectKind> {
        return state.project().instruments[1]
            .effects
            .iter()
            .map(|settings| settings.kind.clone())
            .collect();
    }

    #[test]
    fn effects_are_added_moved_and_removed() {
        let mut state = effect_state();
        state.add_effect(1, BuiltinEffect::Eq);
        state.add_effect(1, BuiltinEffect::Arp);
        state.add_effect(1, BuiltinEffect::Harmonize);
        assert!(state.project().instruments[0].effects.is_empty());
        state.move_effect(1, 2, 0);
        assert_eq!(
            effect_kinds(&state),
            vec![
                BuiltinEffect::Harmonize,
                BuiltinEffect::Eq,
                BuiltinEffect::Arp
            ]
        );
        state.move_effect(1, 0, 3);
        state.remove_effect(1, 3);
        state.remove_effect(1, 1);
        assert_eq!(
            effect_kinds(&state),
            vec![BuiltinEffect::Harmonize, BuiltinEffect::Arp]
        );
    }

    #[test]
    fn effects_are_turned_off_and_on_keeping_their_settings() {
        let mut state = effect_state();
        state.add_effect(1, BuiltinEffect::Arp);
        state.set_effect_param(1, 0, 0, 7);
        state.set_effect_enabled(1, 0, false);
        let settings = &state.project().instruments[1].effects[0];
        assert!(!settings.enabled);
        assert_eq!(settings.values[0], 7);
        state.set_effect_enabled(1, 0, true);
        state.set_effect_enabled(1, 5, false);
        assert!(state.project().instruments[1].effects[0].enabled);
    }

    #[test]
    fn effect_params_are_saved_clamped() {
        let mut state = effect_state();
        state.add_effect(1, BuiltinEffect::Arp);
        state.set_effect_param(1, 0, 9, 0);
        state.set_effect_param(1, 0, 99, 1);
        state.set_effect_param(1, 4, 0, 1);
        let settings = &state.project().instruments[1].effects[0];
        assert_eq!(settings.values[9], 1, "the rate is at least 1");
        assert_eq!(settings.values.len(), 11);
        assert!(state.has_changes);
    }

    #[test]
    fn soft_thru_plays_the_mod_wheel_on_the_active_instrument() {
        let mut state = effect_state();
        state.active_instrument = 3;
        state.play_thru(Message::ControlChange(Channel::Ch1, 1, 64));
        state.config.soft_thru = true;
        state.play_thru(Message::ControlChange(Channel::Ch1, 1, 100));
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut seen = vec![];
        while seen.is_empty() && Instant::now() < deadline {
            seen.extend(
                state
                    .engine
                    .drain_events()
                    .flat_map(MidiEvent::into_messages),
            );
        }
        assert_eq!(seen, vec![Message::ControlChange(Channel::Ch4, 1, 100)]);
    }

    #[test]
    fn effect_params_follow_ccs() {
        let mut state = effect_state();
        state.add_effect(1, BuiltinEffect::Echo);
        state.set_effect_param_cc(1, 0, 1, Some(0x4A));
        state.set_effect_param_cc(1, 0, 9, Some(0x10));
        state.set_effect_param_cc(1, 3, 0, Some(0x10));
        let settings = &state.project().instruments[1].effects[0];
        assert_eq!(settings.param_ccs, vec![None, Some(0x4A)]);
        state.set_effect_param_cc(1, 0, 1, None);
        assert_eq!(state.project().instruments[1].effects[0].param_cc(1), None);
        assert!(state.has_changes);
    }

    fn learning_state() -> (AppState, LearnTarget) {
        let mut state = effect_state();
        state.add_effect(1, BuiltinEffect::Echo);
        let target = LearnTarget {
            instrument: 1,
            effect: 0,
            param: 1,
        };
        state.start_learning(target);
        return (state, target);
    }

    fn cc(number: u8) -> Message {
        return Message::ControlChange(Channel::Ch1, number, 64);
    }

    #[test]
    fn learning_maps_the_parameter_to_the_first_cc_and_keeps_it_from_the_instrument() {
        let (mut state, _) = learning_state();
        let note = Message::NoteOn(Channel::Ch1, 60, 100);
        state.pending_midi_input = vec![note.clone(), cc(0x4A), cc(0x10), cc(0x4A)];
        state.learn_cc();
        let settings = &state.project().instruments[1].effects[0];
        assert_eq!(settings.param_cc(1), Some(0x4A));
        assert_eq!(state.learning(), None);
        assert_eq!(state.drain_midi_input(), vec![note, cc(0x10)]);
        assert!(state.has_changes);
    }

    #[test]
    fn learning_waits_for_a_cc_and_can_be_cancelled() {
        let (mut state, target) = learning_state();
        state.pending_midi_input = vec![Message::NoteOn(Channel::Ch1, 60, 100)];
        state.learn_cc();
        assert_eq!(state.learning(), Some(target));
        assert_eq!(state.project().instruments[1].effects[0].param_cc(1), None);
        assert_eq!(state.drain_midi_input().len(), 1);

        state.stop_learning();
        state.pending_midi_input = vec![cc(0x4A)];
        state.learn_cc();
        assert_eq!(state.project().instruments[1].effects[0].param_cc(1), None);
        assert_eq!(state.drain_midi_input(), vec![cc(0x4A)]);
    }

    #[test]
    fn remapping_the_song_undoes_in_one_step_and_keeps_the_open_pattern() {
        let mut state = effect_state();
        let mut note = Note::new(
            NoteKind::On(NotePitch(60)),
            Some(1),
            None,
            Default::default(),
        );
        for id in [0, 2] {
            state
                .project
                .patterns
                .create_pattern_id_if_not_exists(PatternId(id), 8);
            state.pattern_mut(PatternId(id)).set_event(0, 0, note);
        }
        state.active_pattern = PatternId(1);
        let remap = |from, to| Remap::Instrument { from, to };
        assert_eq!(state.remap(None, remap(1, 3), false), 2);
        note.instrument_id = Some(3);
        let cell = |state: &AppState, id| {
            *state
                .project
                .patterns
                .get_pattern_by_id(PatternId(id))
                .unwrap()
                .get_event(0, 0)
                .unwrap()
        };
        assert_eq!((cell(&state, 0), cell(&state, 2)), (note, note));
        assert!(state.undo());
        assert_eq!(cell(&state, 0).instrument_id, Some(1));
        assert_eq!(cell(&state, 2).instrument_id, Some(1));
        assert!(state.active_pattern == PatternId(1));
        assert!(state.redo());
        assert_eq!(cell(&state, 2), note);
        assert_eq!(state.remap(None, remap(9, 4), false), 0);
    }

    #[test]
    fn swapping_settings_goes_with_the_remap_and_undoes_with_it() {
        let mut state = effect_state();
        state.project_mut().instruments[1].name = "Bass".into();
        state.add_effect(1, BuiltinEffect::Echo);
        state.project_mut().instruments[3].name = "Lead".into();
        let note = Note::new(
            NoteKind::On(NotePitch(60)),
            Some(1),
            None,
            Default::default(),
        );
        let pattern = state.active_pattern;
        state.pattern_mut(pattern).set_event(0, 0, note);
        let block = state.active_pattern().block();
        let remap = Remap::Instrument { from: 1, to: 3 };
        assert_eq!(state.remap(Some(block), remap, true), 1);
        let names = |state: &AppState| {
            let instruments = &state.project().instruments;
            (instruments[1].name.clone(), instruments[3].name.clone())
        };
        assert_eq!(names(&state), ("Lead".into(), "Bass".into()));
        assert_eq!(state.project().instruments[3].effects.len(), 1);
        assert!(state.undo());
        let jump = state
            .take_cursor_jump()
            .expect("the undo jumps to the remapped block");
        assert_eq!(
            (jump.block.row, jump.block.height),
            (block.row, block.height)
        );
        assert_eq!(names(&state), ("Bass".into(), "Lead".into()));
        assert_eq!(state.active_pattern().get_event(0, 0), Some(&note));
        assert!(!state.undo(), "the swap and the remap were one step");
    }

    #[test]
    fn settings_can_be_swapped_without_notes_to_remap() {
        let mut state = effect_state();
        state.project_mut().instruments[2].name = "Pad".into();
        let remap = Remap::Instrument { from: 2, to: 5 };
        assert_eq!(state.remap(None, remap, true), 0);
        assert_eq!(state.project().instruments[5].name, "Pad");
    }

    #[test]
    fn every_column_maps_into_the_note_string() {
        for column in 0..constants::TRACK_COLUMN_COUNT as usize {
            assert!(column_index_to_note_string_index(column).is_some());
        }
        assert_eq!(
            column_index_to_note_string_index(constants::TRACK_COLUMN_COUNT as usize),
            None
        );
    }

    #[test]
    fn columns_skip_separators() {
        let indices: Vec<usize> = (0..constants::TRACK_COLUMN_COUNT as usize)
            .filter_map(column_index_to_note_string_index)
            .collect();
        assert_eq!(indices, vec![0, 4, 6, 7, 9, 10, 11]);
    }

    #[test]
    fn track_cache_follows_pattern_edits_and_switches() {
        let mut pattern = Pattern::new(4);
        let mut cache = TrackCache::new();
        cache.sync(PatternId(0), &pattern);
        assert_eq!(
            cache.track_lines(1, 0..3)[2].to_string(),
            constants::EMPTY_NOTE
        );

        let note = Note::new(NoteKind::Off, None, None, Default::default());
        pattern.set_event(2, 1, note);
        cache.sync(PatternId(0), &pattern);
        assert_eq!(cache.track_lines(1, 0..3)[2].to_string(), note.to_string());

        pattern.set_length(2);
        cache.sync(PatternId(0), &pattern);
        assert_eq!(cache.track_lines(0, 0..2).len(), 2);

        cache.sync(PatternId(1), &Pattern::new(8));
        assert_eq!(cache.track_lines(0, 0..8).len(), 8);
    }
}
